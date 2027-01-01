use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

use crate::config::RuntimeConfig;
use crate::error::{DiffSliceError, Result};
use crate::git::worktree::check_interrupted;
use crate::git::{GitRepo, RefUpdate};
use crate::oracle::{count_error_signatures, run_on_commit, select_stack_oracles};
use crate::stack::{self, StackState};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestackLayerOutcome {
    pub index: usize,
    pub branch: String,
    pub old_commit: String,
    pub new_commit: String,
    pub tree_sha: String,
    pub status: String,
    pub verified: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestackResult {
    pub base_commit: String,
    pub dry_run: bool,
    pub verified: bool,
    pub oracles_used: Vec<String>,
    pub layers: Vec<RestackLayerOutcome>,
    pub signing_requested: bool,
    pub baseline_commit: String,
}

pub struct RestackOptions<'a> {
    pub prefix: Option<&'a str>,
    pub explicit_layers: &'a [String],
    pub onto: Option<&'a str>,
    pub dry_run: bool,
    pub gpg_sign: Option<bool>,
    pub cfg: &'a RuntimeConfig,
}

/// Validate the *stored* boundary of every layer. An amended tip is accepted
/// only for restack and only when it still has the one recorded parent.
pub(crate) fn observed_tips(
    repo: &GitRepo,
    state: &StackState,
    allow_amends: bool,
) -> Result<Vec<String>> {
    if state.layers.is_empty() {
        return Err(DiffSliceError::Config("the stack has no layers".into()));
    }
    if !repo.is_oid(&state.base_commit) {
        return Err(DiffSliceError::Git("invalid recorded stack base".into()));
    }
    let checked_out = repo.checked_out_branches()?;
    let mut tips = Vec::new();
    let mut seen = BTreeSet::new();
    let mut names = BTreeSet::new();
    let mut prev = &state.base_commit;
    for layer in &state.layers {
        let name = &layer.branch;
        repo.validate_branch_name(name)?;
        if !names.insert(name) || !repo.is_oid(&layer.tip) || !repo.is_oid(&layer.tree) {
            return Err(DiffSliceError::Git(format!(
                "invalid or duplicate recorded layer `{name}`"
            )));
        }
        if checked_out.contains(name) {
            return Err(DiffSliceError::Git(format!(
                "stack branch `{name}` is checked out. Switch to a detached HEAD in the corresponding worktree first"
            )));
        }
        let tip = repo.rev_parse(&format!("refs/heads/{name}"))?;
        let recorded = repo.git_readonly_text(&["show", "-s", "--format=%T %P", &layer.tip])?;
        if recorded.trim() != format!("{} {}", layer.tree, layer.parent) {
            return Err(DiffSliceError::Git(format!(
                "recorded parent or tree does not match layer `{name}`"
            )));
        }
        let parents = if tip == layer.tip {
            layer.parent.clone()
        } else {
            repo.git_readonly_text(&["show", "-s", "--format=%P", &tip])?
        };
        if &layer.parent != prev || parents.trim() != prev || !seen.insert(tip.clone()) {
            return Err(DiffSliceError::Git(format!(
                "invalid stack boundary at `{name}`: expected one unique commit with parent {prev}, got {tip} with parents [{}]. Check stack status before rewriting",
                parents.trim()
            )));
        }
        if !allow_amends && tip != layer.tip {
            return Err(DiffSliceError::Git(format!(
                "branch `{name}` moved since the stack was recorded. Review stack status and restack before absorbing"
            )));
        }
        tips.push(tip);
        prev = &layer.tip;
    }
    Ok(tips)
}

/// Create only the replacement commit, preserving raw message bytes (including
/// trailers) and original author + date. Signatures cannot be copied across
/// rebases. A dry run never invokes signing software.
pub(crate) fn rewrite_commit(
    repo: &GitRepo,
    original: &str,
    tree: &str,
    parent: &str,
    sign: bool,
) -> Result<String> {
    let raw = repo.git_readonly_bytes(&["cat-file", "commit", original])?;
    let malformed = || DiffSliceError::Git(format!("cannot preserve author of commit {original}"));
    let end = raw
        .windows(2)
        .position(|w| w == b"\n\n")
        .ok_or_else(malformed)?;
    let author = raw[..end]
        .split(|b| *b == b'\n')
        .find_map(|l| l.strip_prefix(b"author "))
        .ok_or_else(malformed)?;
    let author = std::str::from_utf8(author).map_err(|_| malformed())?;
    let (ident, date) = author.rsplit_once("> ").ok_or_else(malformed)?;
    let (name, email) = ident.rsplit_once(" <").ok_or_else(malformed)?;
    let mut vars = vec![
        ("GIT_AUTHOR_NAME", name),
        ("GIT_AUTHOR_EMAIL", email),
        ("GIT_AUTHOR_DATE", date),
    ];
    if std::env::var_os("GIT_COMMITTER_NAME").is_none()
        && repo.git_config_value("user.name").is_none()
    {
        vars.push(("GIT_COMMITTER_NAME", "DiffSlice"));
    }
    if std::env::var_os("GIT_COMMITTER_EMAIL").is_none()
        && repo.git_config_value("user.email").is_none()
    {
        vars.push(("GIT_COMMITTER_EMAIL", "diffslice@local"));
    }
    let mut args = vec!["commit-tree", tree, "-p", parent];
    let signing;
    if sign {
        signing = format!(
            "-S{}",
            repo.git_config_value("user.signingkey").unwrap_or_default()
        );
        args.push(&signing);
    }
    let out = repo.git_with_env_and_stdin(&args, &vars, &raw[end + 2..])?;
    Ok(String::from_utf8_lossy(&out).trim().to_owned())
}

pub(crate) fn record_rewrite(
    repo: &GitRepo,
    state: &StackState,
    operation: &str,
    base: &str,
    layers: &[RestackLayerOutcome],
    dry_run: bool,
) -> Result<()> {
    let tips = layers
        .iter()
        .map(|l| (l.branch.clone(), l.new_commit.clone()))
        .collect::<Vec<_>>();
    let updates = layers
        .iter()
        .filter(|l| l.new_commit != l.old_commit)
        .map(|l| RefUpdate {
            full_ref: format!("refs/heads/{}", l.branch),
            old_sha: Some(l.old_commit.clone()),
            new_sha: Some(l.new_commit.clone()),
        })
        .collect::<Vec<_>>();
    check_interrupted()?;
    if updates.is_empty()
        && state
            .layers
            .iter()
            .zip(layers)
            .all(|(a, b)| a.tip == b.new_commit)
    {
        return Ok(());
    }
    stack::rewrite(repo, state, operation, base, &tips, &updates, dry_run)
}
/// Replay a tree delta `(old_parent -> old_commit)` onto `new_parent` purely inside Git's object
/// database via `git merge-tree --write-tree --merge-base=<old_parent> <new_parent> <old_commit>`,
/// leaving the user's working tree and index completely untouched.
pub fn replay_tree_via_merge_tree(
    repo: &GitRepo,
    old_parent: &str,
    new_parent: &str,
    old_commit: &str,
    label: &str,
) -> Result<String> {
    if old_parent == new_parent {
        return repo.rev_parse(&format!("{old_commit}^{{tree}}"));
    }
    let merge_base_arg = format!("--merge-base={old_parent}");
    let out = repo.git(&[
        "merge-tree",
        "--write-tree",
        &merge_base_arg,
        new_parent,
        old_commit,
    ])?;
    if !out.status.success() {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = if !stdout.trim().is_empty() {
            stdout.lines().take(8).collect::<Vec<_>>().join("\n")
        } else {
            stderr.trim().to_string()
        };
        return Err(DiffSliceError::Git(format!(
            "merge conflict while restacking `{label}` onto `{}` (no refs were modified):\n{detail}",
            &new_parent[..new_parent.len().min(8)]
        )));
    }
    let tree_sha = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if !repo.is_oid(&tree_sha) {
        return Err(DiffSliceError::Git(format!(
            "unexpected tree SHA from `git merge-tree` for `{label}`: `{tree_sha}`"
        )));
    }
    Ok(tree_sha)
}

/// Rebase one commit per layer. Validate and verify the complete chain before publishing any refs.
pub fn run_restack(repo: &GitRepo, opts: RestackOptions<'_>) -> Result<RestackResult> {
    let state = stack::discover(repo, opts.prefix, opts.explicit_layers)?;
    let tips = observed_tips(repo, &state, true)?;
    let base_commit = match opts.onto {
        Some(r) => repo.rev_parse(&format!("{r}^{{commit}}"))?,
        None => state.base_commit.clone(),
    };
    if tips.contains(&base_commit) || state.layers.iter().any(|l| l.tip == base_commit) {
        return Err(DiffSliceError::Config(
            "cannot restack onto a member of the same stack".into(),
        ));
    }
    let signing_requested = opts
        .gpg_sign
        .unwrap_or_else(|| repo.git_config_bool("commit.gpgsign").unwrap_or(false));
    let mut parent = base_commit.clone();
    let mut layers = Vec::with_capacity(state.layers.len());
    for (i, (layer, old)) in state.layers.iter().zip(&tips).enumerate() {
        check_interrupted()?;
        let tree_sha =
            replay_tree_via_merge_tree(repo, &layer.parent, &parent, old, &layer.branch)?;
        let (new_commit, status) = if layer.parent == parent {
            (
                old.clone(),
                if old != &layer.tip {
                    "amended"
                } else {
                    "up_to_date"
                },
            )
        } else {
            (
                rewrite_commit(
                    repo,
                    old,
                    &tree_sha,
                    &parent,
                    signing_requested && !opts.dry_run,
                )?,
                "rebased",
            )
        };
        parent = new_commit.clone();
        layers.push(RestackLayerOutcome {
            index: i + 1,
            branch: layer.branch.clone(),
            old_commit: old.clone(),
            new_commit,
            tree_sha,
            status: status.into(),
            verified: false,
        });
    }
    let baseline_commit = state
        .layers
        .last()
        .expect("validated nonempty stack")
        .tip
        .clone();
    let (oracles_used, verified) =
        verify_rebased_commits(repo, &base_commit, &baseline_commit, &mut layers, opts.cfg)?;
    record_rewrite(repo, &state, "restack", &base_commit, &layers, opts.dry_run)?;
    Ok(RestackResult {
        base_commit,
        dry_run: opts.dry_run,
        verified,
        oracles_used,
        layers,
        signing_requested,
        baseline_commit,
    })
}

/// Use the pre-operation stack as the comparison point. A new failure on the
/// *new* top must never grant itself a baseline exception.
pub(crate) fn verify_rebased_commits(
    repo: &GitRepo,
    base: &str,
    baseline: &str,
    layers: &mut [RestackLayerOutcome],
    cfg: &RuntimeConfig,
) -> Result<(Vec<String>, bool)> {
    if cfg.no_verify {
        return Ok((vec![], false));
    }
    let commits = layers
        .iter()
        .map(|l| l.new_commit.clone())
        .collect::<Vec<_>>();
    let (oracles, _) = select_stack_oracles(repo, base, &commits, cfg)?;
    for layer in layers.iter_mut() {
        layer.verified = !oracles.is_empty();
    }
    for oracle in &oracles {
        check_interrupted()?;
        let previous = run_on_commit(repo, baseline, oracle.as_ref(), cfg)?;
        let counts = count_error_signatures(&previous.oracle_name, &previous.diagnostics);
        if previous.exit_code != 0 && counts.is_empty() {
            return Err(DiffSliceError::Oracle(format!(
                "previous stack top {baseline} failed {} without comparable diagnostics (exit {})",
                previous.oracle_name, previous.exit_code
            )));
        }
        for l in layers.iter_mut() {
            check_interrupted()?;
            let result = run_on_commit(repo, &l.new_commit, oracle.as_ref(), cfg)?;
            let errors = count_error_signatures(&result.oracle_name, &result.diagnostics);
            let opaque = result.exit_code != 0
                && (errors.is_empty() || result.exit_code != previous.exit_code);
            if opaque
                || errors
                    .iter()
                    .any(|(sig, n)| *n > counts.get(sig).copied().unwrap_or(0))
            {
                return Err(DiffSliceError::Oracle(format!(
                    "rewritten layer `{}` failed {} relative to prior stack top {baseline} (exit {}, no refs were modified)",
                    l.branch, result.oracle_name, result.exit_code
                )));
            }
            l.verified &= result.exit_code == 0 && errors.is_empty();
        }
    }
    Ok((
        oracles.iter().map(|o| o.name()).collect(),
        layers.iter().all(|l| l.verified),
    ))
}
