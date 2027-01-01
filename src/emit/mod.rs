pub mod commits;
pub mod forges;
pub mod gh_stack;
pub mod git_stack;
pub mod glab_stack;
pub mod narrative;
pub mod restack;
pub mod skill;

use std::collections::BTreeSet;
use std::path::Path;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::analysis::graph::Layer;
use crate::config::CommitStyle;
use crate::error::{DiffSliceError, Result};
use crate::git::{GitRepo, RefUpdate};
use crate::planner::partition::PlannedSlice;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EmitMode {
    /// Local chained Git branches + Markdown stack map (works offline and on every forge).
    GitStack,
    /// Single branch with one compiling atomic commit per slice (ideal for fork PRs).
    Commits,
    /// Local chained branches registered via GitHub `gh stack init` (optional `--submit`).
    GhStack,
    /// Local chained branches + GitLab `glab mr` stack creation (optional `--submit`).
    GlabStack,
    /// Local chained branches tracked via Graphite (`gt track`, optional `--submit`).
    Graphite,
    /// Local branches imported into a colocated Jujutsu (`jj`) repo via `jj git import`.
    Jj,
    /// Single branch with deterministic Gerrit `Change-Id` trailers (`refs/for/<base>`).
    Gerrit,
    /// Local chained branches + Bitbucket PR creation commands (`bkt`).
    Bitbucket,
}

#[derive(Debug, Clone)]
pub struct EmitOptions {
    pub prefix: String,
    pub branch: Option<String>,
    pub dry_run: bool,
    pub force: bool,
    pub prune_prefix: bool,
    pub submit: bool,
    pub open_ready: bool,
    pub commit_style: CommitStyle,
    pub title_prefix: Option<String>,
    pub signoff: bool,
    pub gpg_sign: Option<bool>,
    pub trailers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmittedLayer {
    pub index: usize,
    pub slug: String,
    pub branch: Option<String>,
    pub commit_sha: String,
    pub tree_sha: String,
    pub parent_ref: String,
    pub title: String,
}

/// Planned local changes. New commit OIDs are deliberately omitted until
/// the actual commit has been created (its signature and date can vary).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum RefPlan {
    Create {
        reference: String,
        new_oid: Option<String>,
    },
    Update {
        reference: String,
        expected_oid: String,
        new_oid: Option<String>,
    },
    Delete {
        reference: String,
        expected_oid: String,
    },
}

impl RefPlan {
    pub(crate) fn from_updates(updates: &[RefUpdate], dry_run: bool) -> Result<Vec<Self>> {
        updates
            .iter()
            .map(|u| {
                let reference = u.full_ref.clone();
                let new_oid = u.new_sha.clone().filter(|_| !dry_run);
                Ok(match (&u.old_sha, &u.new_sha) {
                    (None, Some(_)) => Self::Create { reference, new_oid },
                    (Some(old), Some(_)) => Self::Update {
                        reference,
                        expected_oid: old.clone(),
                        new_oid,
                    },
                    (Some(old), None) => Self::Delete {
                        reference,
                        expected_oid: old.clone(),
                    },
                    (None, None) => {
                        return Err(DiffSliceError::Git(
                            "delete requires an expected old OID".into(),
                        ));
                    }
                })
            })
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmitResult {
    #[serde(default)]
    pub ref_plan: Vec<RefPlan>,
    pub mode: EmitMode,
    pub dry_run: bool,
    pub layers: Vec<EmittedLayer>,
    pub stack_markdown: String,
    pub warnings: Vec<String>,
    pub next_steps: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pruned_branches: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<forges::PublishPlan>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoResult {
    #[serde(default)]
    pub ref_plan: Vec<RefPlan>,
    pub dry_run: bool,
    pub reverted_refs: Vec<String>,
    pub deleted_refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanResult {
    #[serde(default)]
    pub ref_plan: Vec<RefPlan>,
    pub unmanaged: Vec<String>,
    pub prefix: String,
    pub dry_run: bool,
    pub merged_only: bool,
    pub deleted_branches: Vec<String>,
    pub skipped_checked_out: Vec<String>,
    pub kept_unmerged: Vec<String>,
}

pub fn build_commit_message(
    repo: &GitRepo,
    slice: &PlannedSlice,
    total: usize,
    opts: &EmitOptions,
) -> String {
    let raw_title = if let Some(custom) = &slice.custom_title {
        custom.trim().to_string()
    } else {
        match opts.commit_style {
            CommitStyle::Slice => format!("slice({}/{total}): {}", slice.index, slice.slug),
            CommitStyle::Conventional => format_conventional_title(slice),
        }
    };

    let title = match &opts.title_prefix {
        Some(pref) if !pref.trim().is_empty() => format!("{} {raw_title}", pref.trim()),
        _ => raw_title,
    };

    let mut body = if let Some(custom_body) = &slice.custom_body {
        format!("{title}\n\n{}\n", custom_body.trim())
    } else {
        let mut s = format!("{title}\n\nFiles ({}):\n", slice.files.len());
        for f in slice.files.iter().take(25) {
            s.push_str(&format!("- {f}\n"));
        }
        if slice.files.len() > 25 {
            s.push_str(&format!("- ... and {} more\n", slice.files.len() - 25));
        }
        s
    };

    let mut trailer_lines = Vec::new();
    if opts.signoff {
        let (name, email) = repo.resolve_identity();
        let n = name.unwrap_or_else(|| "DiffSlice".to_string());
        let e = email.unwrap_or_else(|| "diffslice@local".to_string());
        trailer_lines.push(format!("Signed-off-by: {n} <{e}>"));
    }
    for t in &opts.trailers {
        let clean = t.trim();
        if !clean.is_empty() {
            trailer_lines.push(clean.to_string());
        }
    }
    if !trailer_lines.is_empty() {
        body.push('\n');
        for line in trailer_lines {
            body.push_str(&line);
            body.push('\n');
        }
    }

    body
}

fn format_conventional_title(slice: &PlannedSlice) -> String {
    let scope = slice
        .slug
        .split_once('-')
        .map(|(_, rest)| rest)
        .unwrap_or(&slice.slug);

    let (kind, scope_str) = match slice.layer {
        Layer::Config => ("chore", "config"),
        Layer::Migrations => ("chore", "migrations"),
        Layer::Types => ("feat", "types"),
        Layer::Core => ("feat", scope),
        Layer::Api => ("feat", "api"),
        Layer::Tests => ("test", scope),
        Layer::Docs => ("docs", ""),
    };

    let summary = summarize_files(&slice.files);
    if scope_str.is_empty() {
        format!("{kind}: update {summary}")
    } else {
        format!("{kind}({scope_str}): update {summary}")
    }
}

fn summarize_files(files: &[String]) -> String {
    let names: Vec<String> = files
        .iter()
        .take(2)
        .map(|f| {
            Path::new(f)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(f.as_str())
                .to_string()
        })
        .collect();
    match files.len() {
        0 => "changes".to_string(),
        1 => names[0].clone(),
        2 => format!("{} and {}", names[0], names[1]),
        n => format!("{}, {} (+{} more)", names[0], names[1], n - 2),
    }
}

/// Validate target branches, enforce checked-out branch & `--force` safety guards, and prepare
/// an atomic `RefUpdate` batch (including optional stale `<prefix>/*` pruning).
pub fn prepare_ref_updates(
    repo: &GitRepo,
    target_commits: &[(String, String)],
    prefix_for_prune: Option<&str>,
    force: bool,
    prune_prefix: bool,
) -> Result<(Vec<RefUpdate>, Vec<String>, Vec<String>)> {
    let checked_out = repo.checked_out_branches()?;
    let mut updates = Vec::new();
    let mut warnings = Vec::new();
    let mut target_set = BTreeSet::new();
    let names =
        repo.git_readonly_text(&["for-each-ref", "--format=%(refname:strip=2)", "refs/heads"])?;
    let mut occupied: BTreeSet<_> = names.lines().collect();

    for (branch, new_sha) in target_commits {
        repo.validate_branch_name(branch)?;
        // Git cannot hold both "a" and "a/b". Reject that namespace
        // collision on dry runs too, even for two newly generated names.
        let directory = format!("{branch}/");
        if branch
            .match_indices('/')
            .any(|(i, _)| occupied.contains(&branch[..i]))
            || occupied
                .range(directory.as_str()..)
                .next()
                .is_some_and(|b| b.starts_with(&directory))
        {
            return Err(DiffSliceError::Git(format!(
                "branch namespace collision for {branch}"
            )));
        }
        occupied.insert(branch.as_str());
        if checked_out.contains(branch) {
            return Err(DiffSliceError::Git(format!(
                "refusing to overwrite branch `{branch}` because it is currently checked out in a worktree. Switch branches or pick a different `--prefix` / `--branch`."
            )));
        }
        let full_ref = format!("refs/heads/{branch}");
        let old_sha = repo.ref_sha(&full_ref);
        if old_sha.is_some() && !force {
            return Err(DiffSliceError::Git(format!(
                "branch `{branch}` already exists. Pass `--force` to overwrite existing branches or choose a new `--prefix` / `--branch`."
            )));
        }
        if !target_set.insert(branch.clone()) {
            return Err(DiffSliceError::Git(format!(
                "duplicate branch target: {branch}"
            )));
        }
        updates.push(RefUpdate {
            full_ref,
            new_sha: Some(new_sha.clone()),
            old_sha,
        });
    }

    let mut pruned_branches = Vec::new();
    if let Some(prefix) = prefix_for_prune
        && let Some(state) = crate::stack::managed(repo, prefix)?
    {
        for layer in state.layers {
            let b = layer.branch;
            if target_set.contains(&b) {
                continue;
            }
            if !prune_prefix {
                warnings.push(format!(
                    "Kept previous branch {b} outside the replacement stack."
                ));
                continue;
            }
            if checked_out.contains(&b) {
                return Err(DiffSliceError::Git(format!(
                    "cannot prune checked out branch {b}"
                )));
            }
            let full_ref = format!("refs/heads/{b}");
            if repo.ref_sha(&full_ref).as_ref() != Some(&layer.tip) {
                return Err(DiffSliceError::Git(format!(
                    "cannot prune moved or missing branch {b}"
                )));
            }
            updates.push(RefUpdate {
                full_ref,
                new_sha: None,
                old_sha: Some(layer.tip),
            });
            pruned_branches.push(b);
        }
    }
    Ok((updates, pruned_branches, warnings))
}

pub fn run_undo(repo: &GitRepo, force: bool) -> Result<UndoResult> {
    run_undo_preview(repo, force, false)
}

/// Even --force cannot overwrite a branch that advanced after the recorded operation.
pub fn run_undo_preview(repo: &GitRepo, _force: bool, dry_run: bool) -> Result<UndoResult> {
    crate::stack::undo(repo, dry_run)
}

pub fn run_clean(
    repo: &GitRepo,
    prefix: &str,
    _merged_only: bool,
    base_override: Option<&str>,
    dry_run: bool,
) -> Result<CleanResult> {
    clean_selected(repo, prefix, base_override, dry_run, &[])
}

/// Prefix matching alone never establishes ownership. By default remove only
/// merged managed layers. Explicit branch names can opt in to unmerged cleanup.
pub fn clean_selected(
    repo: &GitRepo,
    prefix: &str,
    base_override: Option<&str>,
    dry_run: bool,
    explicit_unmerged: &[String],
) -> Result<CleanResult> {
    let prefix = prefix.trim_end_matches('/');
    let Some(before) = crate::stack::managed(repo, prefix)? else {
        return Err(DiffSliceError::Git(format!(
            "no managed stack under {prefix}; use stack list or stack adopt"
        )));
    };
    let base = match base_override {
        Some(s) => s.to_string(),
        None => repo.default_base_ref()?,
    };
    let base_sha = repo.rev_parse(&base)?;
    let checked = repo.checked_out_branches()?;
    let mut picked: BTreeSet<_> = explicit_unmerged.iter().cloned().collect();
    let mut report = CleanResult {
        ref_plan: vec![],
        prefix: prefix.to_owned(),
        dry_run,
        merged_only: picked.is_empty(),
        deleted_branches: vec![],
        kept_unmerged: vec![],
        skipped_checked_out: vec![],
        unmanaged: repo
            .list_branches_with_prefix(prefix)?
            .into_iter()
            .filter(|b| !before.layers.iter().any(|l| &l.branch == b))
            .collect(),
    };
    let mut after = before.clone();
    after.layers.clear();
    let mut updates = Vec::new();
    for layer in &before.layers {
        let name = &layer.branch;
        let full_ref = format!("refs/heads/{name}");
        let tip = repo.ref_sha(&full_ref);
        if tip.as_ref() != Some(&layer.tip) {
            return Err(DiffSliceError::Git(format!(
                "missing or moved branch {name}; review stack status first"
            )));
        }
        let selected = picked.remove(name);
        if checked.contains(name) {
            report.skipped_checked_out.push(name.clone());
        } else if !selected && !repo.is_ancestor(&layer.tip, &base_sha) {
            report.kept_unmerged.push(name.clone());
        } else {
            report.deleted_branches.push(name.clone());
            updates.push(RefUpdate {
                full_ref,
                old_sha: tip,
                new_sha: None,
            });
            continue;
        }
        after.layers.push(layer.clone());
    }
    if !picked.is_empty() {
        return Err(DiffSliceError::Git(
            "explicit deletion requires managed branch names".into(),
        ));
    }
    if !updates.is_empty() {
        if after.layers.windows(2).any(|p| p[0].tip != p[1].parent) {
            return Err(DiffSliceError::Git(
                "cleanup would leave a gap in the stack".into(),
            ));
        }
        if let Some(first) = after.layers.first() {
            after.base_commit = first.parent.clone()
        }
        let remaining = (!after.layers.is_empty()).then_some(&after);
        report.ref_plan = RefPlan::from_updates(&updates, dry_run)?;
        crate::stack::publish(repo, Some(&before), remaining, "clean", &updates, dry_run)?;
    }
    Ok(report)
}

pub fn strip_remote_prefix(base_label: &str) -> String {
    for prefix in ["origin/", "upstream/"] {
        if let Some(rest) = base_label.strip_prefix(prefix) {
            return rest.to_string();
        }
    }
    base_label.to_string()
}

pub fn shell_quote(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '@'))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

pub fn build_stack_markdown(base_label: &str, layers: &[EmittedLayer]) -> String {
    let mut md = String::new();
    md.push_str("### Stacked PR Plan (generated by `diffslice`)\n\n");
    md.push_str("| # | Layer | Base | Title | Commit | Tree |\n");
    md.push_str("| :-: | :--- | :--- | :--- | :--- | :--- |\n");
    for layer in layers {
        let name = layer.branch.as_deref().unwrap_or(&layer.slug);
        let parent = if layer.index == 1 {
            base_label
        } else {
            &layer.parent_ref
        };
        let short_commit = &layer.commit_sha[..layer.commit_sha.len().min(8)];
        let short_tree = &layer.tree_sha[..layer.tree_sha.len().min(8)];
        md.push_str(&format!(
            "| {} | `{}` | `{}` | {} | `{}` | `{}` |\n",
            layer.index, name, parent, layer.title, short_commit, short_tree
        ));
    }
    md
}
