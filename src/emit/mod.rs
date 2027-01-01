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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmitResult {
    pub mode: EmitMode,
    pub dry_run: bool,
    pub layers: Vec<EmittedLayer>,
    pub stack_markdown: String,
    pub warnings: Vec<String>,
    pub next_steps: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pruned_branches: Vec<String>,
}

/// Persisted manifest in `.git/diffslice/last-apply.json` powering `diffslice undo`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoManifest {
    pub mode: EmitMode,
    pub updates: Vec<RefUpdate>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoResult {
    pub reverted_refs: Vec<String>,
    pub deleted_refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanResult {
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

    for (branch, new_sha) in target_commits {
        repo.validate_branch_name(branch)?;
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
        target_set.insert(branch.clone());
        updates.push(RefUpdate {
            full_ref,
            new_sha: Some(new_sha.clone()),
            old_sha,
        });
    }

    let mut pruned_branches = Vec::new();
    if let Some(prefix) = prefix_for_prune {
        let existing_under_prefix = repo.list_branches_with_prefix(prefix)?;
        let stale: Vec<String> = existing_under_prefix
            .into_iter()
            .filter(|b| !target_set.contains(b))
            .collect();
        if !stale.is_empty() {
            if prune_prefix {
                for b in stale {
                    if checked_out.contains(&b) {
                        warnings.push(format!(
                            "Skipped pruning stale branch `{b}` because it is checked out."
                        ));
                        continue;
                    }
                    let full_ref = format!("refs/heads/{b}");
                    let old_sha = repo.ref_sha(&full_ref);
                    updates.push(RefUpdate {
                        full_ref,
                        new_sha: None,
                        old_sha,
                    });
                    pruned_branches.push(b);
                }
            } else {
                warnings.push(format!(
                    "Found {} stale branch(es) under `{prefix}/*` from an earlier run ({}). Pass `--prune-prefix` to remove them automatically.",
                    stale.len(),
                    stale.join(", ")
                ));
            }
        }
    }

    Ok((updates, pruned_branches, warnings))
}

pub fn save_undo_manifest(repo: &GitRepo, mode: EmitMode, updates: &[RefUpdate]) -> Result<()> {
    let dir = repo.git_dir.join("diffslice");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("last-apply.json");
    let manifest = UndoManifest {
        mode,
        updates: updates.to_vec(),
    };
    let json = serde_json::to_string_pretty(&manifest)
        .map_err(|e| DiffSliceError::Environment(e.to_string()))?;
    std::fs::write(path, json)?;
    Ok(())
}

/// Atomically revert the last `diffslice apply` operation recorded in `.git/diffslice/last-apply.json`.
pub fn run_undo(repo: &GitRepo, force: bool) -> Result<UndoResult> {
    let path = repo.git_dir.join("diffslice").join("last-apply.json");
    if !path.is_file() {
        return Err(DiffSliceError::Git(
            "no previous `diffslice apply` manifest found to undo".to_string(),
        ));
    }
    let raw = std::fs::read_to_string(&path)?;
    let manifest: UndoManifest = serde_json::from_str(&raw)
        .map_err(|e| DiffSliceError::Config(format!("invalid undo manifest: {e}")))?;

    let checked_out = repo.checked_out_branches()?;
    let mut reverse_updates = Vec::new();
    let mut reverted_refs = Vec::new();
    let mut deleted_refs = Vec::new();

    for u in manifest.updates.iter().rev() {
        let short = u
            .full_ref
            .strip_prefix("refs/heads/")
            .unwrap_or(&u.full_ref)
            .to_string();
        if checked_out.contains(&short) {
            return Err(DiffSliceError::Git(format!(
                "cannot undo `{short}` because it is currently checked out; switch branches first"
            )));
        }

        let current_sha = repo.ref_sha(&u.full_ref);
        if !force && current_sha != u.new_sha {
            return Err(DiffSliceError::Git(format!(
                "branch `{short}` has moved since `diffslice apply`; pass `--force` to undo anyway"
            )));
        }

        match &u.old_sha {
            Some(prev) => {
                reverted_refs.push(short);
                reverse_updates.push(RefUpdate {
                    full_ref: u.full_ref.clone(),
                    new_sha: Some(prev.clone()),
                    old_sha: current_sha,
                });
            }
            None => {
                if current_sha.is_some() {
                    deleted_refs.push(short);
                    reverse_updates.push(RefUpdate {
                        full_ref: u.full_ref.clone(),
                        new_sha: None,
                        old_sha: current_sha,
                    });
                }
            }
        }
    }

    repo.apply_ref_updates_atomic(&reverse_updates, "diffslice: undo last apply")?;
    let _ = std::fs::remove_file(&path);

    Ok(UndoResult {
        reverted_refs,
        deleted_refs,
    })
}

/// Safely delete stale or merged local stack branches under `<prefix>/*` using atomic ref updates,
/// never deleting any currently checked-out branch.
pub fn run_clean(
    repo: &GitRepo,
    prefix: &str,
    merged_only: bool,
    base_override: Option<&str>,
    dry_run: bool,
) -> Result<CleanResult> {
    let clean_prefix = prefix.trim_end_matches('/');
    if clean_prefix.is_empty() {
        return Err(DiffSliceError::Config(
            "`--prefix` must not be empty when running `diffslice clean`".to_string(),
        ));
    }

    let branches = repo.list_branches_with_prefix(clean_prefix)?;
    let checked_out = repo.checked_out_branches()?;

    let base_commit = if merged_only {
        let base_ref = match base_override {
            Some(b) => b.to_string(),
            None => repo.default_base_ref()?,
        };
        Some(repo.rev_parse(&base_ref)?)
    } else {
        None
    };

    let mut updates = Vec::new();
    let mut deleted_branches = Vec::new();
    let mut skipped_checked_out = Vec::new();
    let mut kept_unmerged = Vec::new();

    for branch in branches {
        if checked_out.contains(&branch) {
            skipped_checked_out.push(branch);
            continue;
        }
        let full_ref = format!("refs/heads/{branch}");
        let Some(old_sha) = repo.ref_sha(&full_ref) else {
            continue;
        };
        if let Some(ref base_sha) = base_commit
            && !repo.is_ancestor(&old_sha, base_sha)
        {
            kept_unmerged.push(branch);
            continue;
        }
        deleted_branches.push(branch);
        updates.push(RefUpdate {
            full_ref,
            new_sha: None,
            old_sha: Some(old_sha),
        });
    }

    if !dry_run && !updates.is_empty() {
        repo.apply_ref_updates_atomic(&updates, "diffslice: clean stack branches")?;
    }

    Ok(CleanResult {
        prefix: clean_prefix.to_string(),
        dry_run,
        merged_only,
        deleted_branches,
        skipped_checked_out,
        kept_unmerged,
    })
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
