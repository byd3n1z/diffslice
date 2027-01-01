use std::collections::{BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::analysis::ast::Language;
use crate::config::RuntimeConfig;
use crate::emit::{EmitMode, UndoManifest, save_undo_manifest};
use crate::error::{DiffSliceError, Result};
use crate::git::diff::extract_file_diffs;
use crate::git::worktree::{ScratchWorktree, check_interrupted};
use crate::git::{GitRepo, RefUpdate};
use crate::oracle::{OracleContext, Severity, count_error_signatures, select_oracles};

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
}

pub struct RestackOptions<'a> {
    pub prefix: Option<&'a str>,
    pub explicit_layers: &'a [String],
    pub onto: Option<&'a str>,
    pub dry_run: bool,
    pub gpg_sign: Option<bool>,
    pub cfg: &'a RuntimeConfig,
}

/// Discover ordered stack branch names from explicit args, `.git/diffslice/last-apply.json`,
/// or lexicographically sorted `<prefix>/*` branches (`01-...`, `02-...`, ...).
pub fn discover_stack_branches(
    repo: &GitRepo,
    prefix: Option<&str>,
    explicit_layers: &[String],
) -> Result<Vec<String>> {
    if !explicit_layers.is_empty() {
        return Ok(explicit_layers.to_vec());
    }

    let clean_prefix = prefix.map(|p| p.trim_end_matches('/'));
    let manifest_path = repo.git_dir.join("diffslice").join("last-apply.json");
    if manifest_path.is_file()
        && let Ok(raw) = std::fs::read_to_string(&manifest_path)
        && let Ok(manifest) = serde_json::from_str::<UndoManifest>(&raw)
    {
        let mut from_manifest = Vec::new();
        for u in &manifest.updates {
            if u.new_sha.is_none() {
                continue;
            }
            let Some(short) = u.full_ref.strip_prefix("refs/heads/") else {
                continue;
            };
            let prefix_ok =
                clean_prefix.is_none_or(|p| short.starts_with(&format!("{p}/")) || short == p);
            if prefix_ok && repo.ref_sha(&u.full_ref).is_some() {
                from_manifest.push(short.to_string());
            }
        }
        if !from_manifest.is_empty() {
            return Ok(from_manifest);
        }
    }

    let pref = clean_prefix.unwrap_or("slice");
    let mut branches = repo.list_branches_with_prefix(pref)?;
    branches.sort();
    if branches.is_empty() {
        return Err(DiffSliceError::Git(format!(
            "no stack branches found under `{pref}/*` (pass `--prefix <PREFIX>` or explicit branch names)"
        )));
    }
    Ok(branches)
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
    if tree_sha.len() != 40 {
        return Err(DiffSliceError::Git(format!(
            "unexpected tree SHA from `git merge-tree` for `{label}`: `{tree_sha}`"
        )));
    }
    Ok(tree_sha)
}

/// Rebase all layers of an existing stack onto `--onto` (or onto an edited lower layer),
/// optionally verify every rebased layer with compiler oracles in an isolated scratch worktree,
/// and update all refs atomically with `diffslice undo` support.
pub fn run_restack(repo: &GitRepo, opts: RestackOptions<'_>) -> Result<RestackResult> {
    let branches = discover_stack_branches(repo, opts.prefix, opts.explicit_layers)?;
    let checked_out = repo.checked_out_branches()?;

    if !opts.dry_run {
        for b in &branches {
            if checked_out.contains(b) {
                return Err(DiffSliceError::Git(format!(
                    "refusing to restack branch `{b}` because it is currently checked out; switch to another branch first"
                )));
            }
        }
    }

    let mut old_commits = Vec::with_capacity(branches.len());
    let mut old_parents = Vec::with_capacity(branches.len());
    let mut messages = Vec::with_capacity(branches.len());

    for b in &branches {
        let sha = repo.rev_parse(&format!("refs/heads/{b}"))?;
        let parent = repo.rev_parse(&format!("{sha}^"))?;
        let msg = repo.git_readonly_text(&["log", "-1", "--format=%B", &sha])?;
        old_commits.push(sha);
        old_parents.push(parent);
        messages.push(msg);
    }

    let base_commit = match opts.onto {
        Some(r) => repo.rev_parse(r)?,
        None => old_parents[0].clone(),
    };

    let mut cur_parent = base_commit.clone();
    let mut planned_layers = Vec::with_capacity(branches.len());
    let mut ref_updates = Vec::with_capacity(branches.len());

    for i in 0..branches.len() {
        let branch = &branches[i];
        let old_sha = &old_commits[i];
        let old_parent = &old_parents[i];

        let (new_sha, tree_sha, status) = if *old_parent == cur_parent {
            let tree = repo.rev_parse(&format!("{old_sha}^{{tree}}"))?;
            (old_sha.clone(), tree, "up_to_date".to_string())
        } else {
            let tree = replay_tree_via_merge_tree(repo, old_parent, &cur_parent, old_sha, branch)?;
            let commit = repo.commit_tree(&tree, &cur_parent, &messages[i], opts.gpg_sign)?;
            (commit, tree, "rebased".to_string())
        };

        if new_sha != *old_sha {
            ref_updates.push(RefUpdate {
                full_ref: format!("refs/heads/{branch}"),
                new_sha: Some(new_sha.clone()),
                old_sha: Some(old_sha.clone()),
            });
        }

        planned_layers.push(RestackLayerOutcome {
            index: i + 1,
            branch: branch.clone(),
            old_commit: old_sha.clone(),
            new_commit: new_sha.clone(),
            tree_sha,
            status,
            verified: false,
        });
        cur_parent = new_sha;
    }

    // Optional compiler-oracle verification across every rebased layer BEFORE mutating refs.
    let mut oracles_used = Vec::new();
    let mut all_verified = false;
    if !opts.cfg.no_verify && !planned_layers.is_empty() {
        let base_tree = repo.rev_parse(&format!("{base_commit}^{{tree}}"))?;
        let top_tree = planned_layers.last().unwrap().tree_sha.clone();
        if base_tree != top_tree {
            let diffs = extract_file_diffs(repo, &base_tree, &top_tree)?;
            let changed_paths: Vec<String> = diffs.iter().map(|d| d.path.clone()).collect();
            let mut langs = BTreeSet::new();
            for d in &diffs {
                let l = Language::from_path(&d.path);
                if l != Language::Other {
                    langs.insert(l);
                }
            }
            let (oracles, _) = select_oracles(&repo.root, &langs, &changed_paths, opts.cfg);
            if !oracles.is_empty() {
                oracles_used = oracles.iter().map(|o| o.name()).collect();
                verify_rebased_commits(repo, &planned_layers, &oracles, opts.cfg)?;
                all_verified = true;
                for l in &mut planned_layers {
                    l.verified = true;
                }
            }
        }
    }

    if !opts.dry_run && !ref_updates.is_empty() {
        repo.apply_ref_updates_atomic(&ref_updates, "diffslice: restack")?;
        save_undo_manifest(repo, EmitMode::GitStack, &ref_updates)?;
    }

    Ok(RestackResult {
        base_commit,
        dry_run: opts.dry_run,
        verified: all_verified,
        oracles_used,
        layers: planned_layers,
    })
}

pub(crate) fn verify_rebased_commits(
    repo: &GitRepo,
    layers: &[RestackLayerOutcome],
    oracles: &[Box<dyn crate::oracle::Oracle>],
    cfg: &RuntimeConfig,
) -> Result<()> {
    let top_commit = &layers.last().unwrap().new_commit;
    let wt = ScratchWorktree::create(repo, top_commit, &cfg.link_paths)?;
    let root_venv = wt.root_venv_dir();
    let pycache_dir = wt.pycache_dir().to_path_buf();
    let cargo_target_dir = repo.git_dir.join("diffslice").join("cargo-target");

    let mut baseline_counts: HashMap<String, usize> = HashMap::new();
    let mut baseline_exit_codes: HashMap<String, i32> = HashMap::new();

    for oracle in oracles {
        check_interrupted()?;
        let ctx = OracleContext {
            worktree_root: &wt.path,
            repo_root: &repo.root,
            root_venv: root_venv.as_deref(),
            pycache_dir: &pycache_dir,
            cargo_target_dir: &cargo_target_dir,
            timeout_secs: cfg.oracle_timeout_secs,
        };
        let outcome = oracle.run(&ctx)?;
        let err_count = outcome.error_diagnostics().count();
        if outcome.exit_code != 0 && err_count == 0 {
            let _ = wt.cleanup();
            return Err(DiffSliceError::Oracle(format!(
                "Rebased top layer fails oracle `{}` (exit {}):\n{}",
                outcome.oracle_name, outcome.exit_code, outcome.raw_output_snippet
            )));
        }
        baseline_exit_codes.insert(outcome.oracle_name.clone(), outcome.exit_code);
        for (sig, cnt) in count_error_signatures(&outcome.oracle_name, &outcome.diagnostics) {
            *baseline_counts.entry(sig).or_insert(0) += cnt;
        }
    }
    wt.purge_generated_artifacts();

    for layer in layers {
        check_interrupted()?;
        let out = std::process::Command::new("git")
            .current_dir(&wt.path)
            .args(["checkout", "--force", "--detach", &layer.new_commit])
            .output()
            .map_err(|e| DiffSliceError::Git(format!("scratch checkout failed: {e}")))?;
        if !out.status.success() {
            let _ = wt.cleanup();
            return Err(DiffSliceError::Git(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ));
        }

        for oracle in oracles {
            check_interrupted()?;
            let ctx = OracleContext {
                worktree_root: &wt.path,
                repo_root: &repo.root,
                root_venv: root_venv.as_deref(),
                pycache_dir: &pycache_dir,
                cargo_target_dir: &cargo_target_dir,
                timeout_secs: cfg.oracle_timeout_secs,
            };
            let outcome = oracle.run(&ctx)?;
            let mut seen: HashMap<String, usize> = HashMap::new();
            let mut added = 0usize;
            let mut total_errs = 0usize;
            let mut sample = None;
            for d in outcome.diagnostics {
                if d.severity != Severity::Error {
                    continue;
                }
                total_errs += 1;
                let key = format!("{}::{}", outcome.oracle_name, d.signature);
                let c = seen.entry(key.clone()).or_insert(0);
                *c += 1;
                if *c > baseline_counts.get(&key).copied().unwrap_or(0) {
                    added += 1;
                    if sample.is_none() {
                        sample = Some(d.raw_line);
                    }
                }
            }
            let base_exit = baseline_exit_codes
                .get(&outcome.oracle_name)
                .copied()
                .unwrap_or(0);
            let opaque =
                outcome.exit_code != 0 && (total_errs == 0 || (base_exit == 0 && added == 0));
            if added > 0 || opaque {
                let _ = wt.cleanup();
                return Err(DiffSliceError::Oracle(format!(
                    "restacked layer `{}` failed oracle `{}` (no refs were modified): {}",
                    layer.branch,
                    outcome.oracle_name,
                    sample.unwrap_or(outcome.raw_output_snippet)
                )));
            }
        }
        wt.purge_generated_artifacts();
    }

    wt.cleanup()?;
    Ok(())
}
