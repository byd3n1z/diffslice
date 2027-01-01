use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::analysis::ast::{Language, analyze_source};
use crate::analysis::imports::extract_referenced_identifiers;
use crate::config::RuntimeConfig;
use crate::emit::restack::{
    RestackLayerOutcome, discover_stack_branches, replay_tree_via_merge_tree,
    verify_rebased_commits,
};
use crate::emit::{EmitMode, save_undo_manifest};
use crate::error::{DiffSliceError, Result};
use crate::git::diff::{FileDiff, FileStatus, extract_file_diffs};
use crate::git::synth::{FileSnapshot, PrefixState, verify_lossless_tree, write_prefix_tree};
use crate::git::{GitRepo, RangeOptions, RefUpdate};
use crate::oracle::select_oracles;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbsorbAssignment {
    pub path: String,
    pub target_layer_index: usize,
    pub target_branch: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbsorbResult {
    pub dry_run: bool,
    pub verified: bool,
    pub lossless_verified: bool,
    pub oracles_used: Vec<String>,
    pub assignments: Vec<AbsorbAssignment>,
    pub layers: Vec<RestackLayerOutcome>,
}

pub struct AbsorbOptions<'a> {
    pub prefix: Option<&'a str>,
    pub explicit_layers: &'a [String],
    pub staged: bool,
    pub no_untracked: bool,
    pub excludes: &'a [String],
    pub dry_run: bool,
    pub gpg_sign: Option<bool>,
    pub cfg: &'a RuntimeConfig,
}

/// Automatically route uncommitted (or `--staged`) working-tree review fixes into the exact
/// earliest active stack layer that owns each modified file/symbol, rebase all upper layers,
/// verify every affected layer with compiler oracles, and update refs atomically!
pub fn run_absorb(repo: &GitRepo, opts: AbsorbOptions<'_>) -> Result<AbsorbResult> {
    let branches = discover_stack_branches(repo, opts.prefix, opts.explicit_layers)?;
    let checked_out = repo.checked_out_branches()?;

    if !opts.dry_run {
        for b in &branches {
            if checked_out.contains(b) {
                return Err(DiffSliceError::Git(format!(
                    "refusing to absorb into branch `{b}` while it is checked out; switch to a detached HEAD or another branch (or use `--dry-run`)"
                )));
            }
        }
    }

    // 1. Capture uncommitted/staged edits relative to current HEAD.
    let head_commit = repo.rev_parse("HEAD")?;
    let range = repo.resolve_range(&RangeOptions {
        range: Some(&head_commit),
        uncommitted: !opts.staged,
        staged: opts.staged,
        no_untracked: opts.no_untracked,
        excludes: opts.excludes,
    })?;
    let wip_diffs = extract_file_diffs(repo, &range.base_tree, &range.target_tree)?;

    // 2. Inspect each existing stack layer's changed paths and defined symbols.
    let mut old_commits = Vec::with_capacity(branches.len());
    let mut old_parents = Vec::with_capacity(branches.len());
    let mut messages = Vec::with_capacity(branches.len());
    let mut layer_touched_files: Vec<BTreeSet<String>> = Vec::with_capacity(branches.len());
    let mut layer_file_symbols: Vec<BTreeMap<String, BTreeSet<String>>> =
        Vec::with_capacity(branches.len());

    for b in &branches {
        let sha = repo.rev_parse(&format!("refs/heads/{b}"))?;
        let parent = repo.rev_parse(&format!("{sha}^"))?;
        let msg = repo.git_readonly_text(&["log", "-1", "--format=%B", &sha])?;
        let p_tree = repo.rev_parse(&format!("{parent}^{{tree}}"))?;
        let c_tree = repo.rev_parse(&format!("{sha}^{{tree}}"))?;
        let mut touched = BTreeSet::new();
        let mut sym_map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        if p_tree != c_tree
            && let Ok(layer_diffs) = extract_file_diffs(repo, &p_tree, &c_tree)
        {
            for ld in layer_diffs {
                touched.insert(ld.path.clone());
                if let Some(txt) = ld.new_text() {
                    let a = analyze_source(&ld.path, txt);
                    sym_map.insert(ld.path, a.defined_symbols);
                }
            }
        }
        old_commits.push(sha);
        old_parents.push(parent);
        messages.push(msg);
        layer_touched_files.push(touched);
        layer_file_symbols.push(sym_map);
    }

    // 3. Assign every WIP FileDiff to its exact target stack layer!
    let mut assignments = Vec::with_capacity(wip_diffs.len());
    let mut wip_by_layer: BTreeMap<usize, Vec<&FileDiff>> = BTreeMap::new();

    for fd in &wip_diffs {
        let (target_idx, reason) =
            route_wip_diff_to_layer(fd, &branches, &layer_touched_files, &layer_file_symbols);
        assignments.push(AbsorbAssignment {
            path: fd.path.clone(),
            target_layer_index: target_idx + 1,
            target_branch: branches[target_idx].clone(),
            reason,
        });
        wip_by_layer.entry(target_idx).or_default().push(fd);
    }

    // 4. Replay layers 0..m, splicing assigned WIP changes into their target layer and
    //    propagating them upward cleanly via `git merge-tree`.
    let base_commit = old_parents[0].clone();
    let mut cur_parent = base_commit.clone();
    let mut planned_layers = Vec::with_capacity(branches.len());
    let mut ref_updates = Vec::new();

    for i in 0..branches.len() {
        let branch = &branches[i];
        let old_sha = &old_commits[i];
        let old_parent = &old_parents[i];
        let assigned_here = wip_by_layer.get(&i);

        let rebased_tree = if *old_parent == cur_parent {
            repo.rev_parse(&format!("{old_sha}^{{tree}}"))?
        } else {
            replay_tree_via_merge_tree(repo, old_parent, &cur_parent, old_sha, branch)?
        };

        let (final_tree, status) = if let Some(fds) = assigned_here {
            let patch_state = file_diffs_to_prefix_state(fds);
            let patched = write_prefix_tree(repo, &rebased_tree, &patch_state)?;
            (patched, "absorbed".to_string())
        } else if *old_parent == cur_parent {
            (rebased_tree, "up_to_date".to_string())
        } else {
            (rebased_tree, "rebased".to_string())
        };

        let new_commit = if status == "up_to_date" {
            old_sha.clone()
        } else {
            repo.commit_tree(&final_tree, &cur_parent, &messages[i], opts.gpg_sign)?
        };

        if new_commit != *old_sha {
            ref_updates.push(RefUpdate {
                full_ref: format!("refs/heads/{branch}"),
                new_sha: Some(new_commit.clone()),
                old_sha: Some(old_sha.clone()),
            });
        }

        planned_layers.push(RestackLayerOutcome {
            index: i + 1,
            branch: branch.clone(),
            old_commit: old_sha.clone(),
            new_commit: new_commit.clone(),
            tree_sha: final_tree,
            status,
            verified: false,
        });
        cur_parent = new_commit;
    }

    // 5. Lossless check: if HEAD was at the stack's previous top commit, verify the absorbed top
    //    tree equals the exact WIP snapshot tree byte-for-byte!
    let mut lossless_verified = false;
    if let (Some(prev_top), Some(new_top)) = (old_commits.last(), planned_layers.last())
        && *prev_top == head_commit
    {
        verify_lossless_tree(&new_top.tree_sha, &range.target_tree)?;
        lossless_verified = true;
    }

    // 6. Optional compiler-oracle verification across every layer BEFORE mutating refs.
    let mut oracles_used = Vec::new();
    let mut verified = false;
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
                verified = true;
                for l in &mut planned_layers {
                    l.verified = true;
                }
            }
        }
    }

    if !opts.dry_run && !ref_updates.is_empty() {
        repo.apply_ref_updates_atomic(&ref_updates, "diffslice: absorb")?;
        save_undo_manifest(repo, EmitMode::GitStack, &ref_updates)?;
    }

    Ok(AbsorbResult {
        dry_run: opts.dry_run,
        verified,
        lossless_verified,
        oracles_used,
        assignments,
        layers: planned_layers,
    })
}

fn route_wip_diff_to_layer(
    fd: &FileDiff,
    branches: &[String],
    layer_touched_files: &[BTreeSet<String>],
    layer_file_symbols: &[BTreeMap<String, BTreeSet<String>>],
) -> (usize, String) {
    // 1. Collect all stack layers that previously touched this path.
    let touching: Vec<usize> = layer_touched_files
        .iter()
        .enumerate()
        .filter_map(|(i, set)| set.contains(&fd.path).then_some(i))
        .collect();

    if touching.len() == 1 {
        let idx = touching[0];
        return (
            idx,
            format!(
                "exclusively modified by layer #{} (`{}`)",
                idx + 1,
                branches[idx]
            ),
        );
    }

    if touching.len() > 1 {
        // Multiple layers touched this file (e.g. ImportLedger split): match by symbol overlap
        // inside changed hunks, breaking ties toward the most recent touching layer.
        let lang = Language::from_path(&fd.path);
        let changed_idents = fd
            .new_text()
            .map(|t| extract_referenced_identifiers(lang, t))
            .unwrap_or_default();
        let mut best_idx = *touching.last().unwrap();
        let mut best_score = 0usize;
        for &idx in &touching {
            let score = layer_file_symbols[idx]
                .get(&fd.path)
                .map(|syms| syms.iter().filter(|s| changed_idents.contains(*s)).count())
                .unwrap_or(0);
            if score >= best_score {
                best_score = score;
                best_idx = idx;
            }
        }
        return (
            best_idx,
            format!(
                "matched file + {best_score} symbol(s) in layer #{} (`{}`)",
                best_idx + 1,
                branches[best_idx]
            ),
        );
    }

    // 2. New file not touched by any existing layer: route by matching directory prefix, or top layer.
    let dir = std::path::Path::new(&fd.path)
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    if !dir.is_empty() {
        for idx in (0..branches.len()).rev() {
            if layer_touched_files[idx]
                .iter()
                .any(|p| p.starts_with(&format!("{dir}/")))
            {
                return (
                    idx,
                    format!(
                        "sibling directory `{dir}/` owned by layer #{} (`{}`)",
                        idx + 1,
                        branches[idx]
                    ),
                );
            }
        }
    }

    let top = branches.len().saturating_sub(1);
    (
        top,
        format!(
            "defaulted new path to top layer #{} (`{}`)",
            top + 1,
            branches[top]
        ),
    )
}

fn file_diffs_to_prefix_state(fds: &[&FileDiff]) -> PrefixState {
    let mut files = BTreeMap::new();
    for fd in fds {
        match &fd.status {
            FileStatus::Deleted => {
                files.insert(fd.path.clone(), FileSnapshot::Deleted);
            }
            FileStatus::Renamed { old_path } => {
                files.insert(old_path.clone(), FileSnapshot::Deleted);
                files.insert(fd.path.clone(), full_snapshot(fd));
            }
            _ => {
                files.insert(fd.path.clone(), full_snapshot(fd));
            }
        }
    }
    PrefixState { files }
}

fn full_snapshot(fd: &FileDiff) -> FileSnapshot {
    if fd.new_mode == "160000" {
        FileSnapshot::Gitlink {
            commit_sha: fd.new_sha.clone(),
        }
    } else {
        FileSnapshot::Present {
            mode: fd.new_mode.clone(),
            bytes: fd.new_bytes.clone().unwrap_or_default(),
        }
    }
}
