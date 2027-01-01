use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::analysis::ast::analyze_source;
use crate::config::RuntimeConfig;
use crate::emit::restack::{
    RestackLayerOutcome, observed_tips, record_rewrite, replay_tree_via_merge_tree, rewrite_commit,
    verify_rebased_commits,
};
use crate::error::{DiffSliceError, Result};
use crate::git::diff::{
    FileDiff, FileStatus, LineHunk, extract_file_diffs, split_lines_exact, synthesize_partial_text,
};
use crate::git::synth::{FileSnapshot, PrefixState, verify_lossless_tree, write_prefix_tree};
use crate::git::worktree::check_interrupted;
use crate::git::{GitRepo, RangeOptions};
use crate::stack;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbsorbAssignment {
    pub path: String,
    /// One-based hunk ordinal within the file.
    pub hunk_index: usize,
    /// Zero-based half-open line interval in the original stack tip.
    pub before_lines: Option<[usize; 2]>,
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
    pub signing_requested: bool,
    pub baseline_commit: String,
}

pub struct AbsorbOptions<'a> {
    pub prefix: Option<&'a str>,
    pub explicit_layers: &'a [String],
    pub staged: bool,
    pub no_untracked: bool,
    pub excludes: &'a [String],
    pub assign: &'a [String],
    pub dry_run: bool,
    pub gpg_sign: Option<bool>,
    pub cfg: &'a RuntimeConfig,
}

/// A line edited by more than one layer has no safe automatic destination.
/// Replay each layer's hunks to keep provenance in *top* line coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    Base,
    Single(usize),
    Ambiguous,
}

impl Owner {
    fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Base, x) | (x, Self::Base) => x,
            (a, b) if a == b => a,
            _ => Self::Ambiguous,
        }
    }
}

fn advance_ownership(lines: &mut Vec<Owner>, fd: &FileDiff, layer: usize) -> Result<()> {
    let before = fd.old_text().map_or(0, |s| split_lines_exact(s).len());
    let after = fd.new_text().map_or(0, |s| split_lines_exact(s).len());
    if fd.is_binary || !matches!(fd.status, FileStatus::Modified | FileStatus::Added) {
        *lines = vec![Owner::Ambiguous; after];
        return Ok(());
    }
    if lines.is_empty() {
        lines.resize(before, Owner::Base);
    }
    if before != lines.len() {
        return Err(DiffSliceError::Git(format!(
            "unexpected old line count for {}",
            fd.path
        )));
    }
    for h in fd.hunks.iter().rev() {
        let span = h.before_start..h.before_end;
        let owner = lines[span.clone()]
            .iter()
            .copied()
            .fold(Owner::Single(layer), Owner::combine);
        lines.splice(span, std::iter::repeat_n(owner, h.added_lines()));
    }
    if lines.len() != after {
        return Err(DiffSliceError::Git(format!(
            "unexpected new line count for {}",
            fd.path
        )));
    }
    Ok(())
}

fn infer_destination(fd: &FileDiff, h: &LineHunk, owners: &[Owner]) -> Option<(usize, String)> {
    if h.removed_lines() == 0 {
        return None;
    }
    let selected = owners.get(h.before_start..h.before_end)?;
    let owner = selected.iter().copied().fold(Owner::Base, Owner::combine);
    match owner {
        Owner::Single(i) if !selected.contains(&Owner::Base) => Some((
            i,
            format!(
                "original lines {}–{} belong to layer {}",
                h.before_start + 1,
                h.before_end,
                i + 1
            ),
        )),
        Owner::Ambiguous => None,
        _ => {
            // Falling back to the enclosing definition is safe only if it
            // contains evidence from a single layer, with no contested lines.
            let analysis = analyze_source(&fd.path, fd.old_text()?);
            let block = analysis.blocks.iter().find(|b| {
                !b.defined_symbols.is_empty()
                    && b.start_line <= h.before_start
                    && h.before_end <= b.end_line
            })?;
            let enclosing = owners.get(block.start_line..block.end_line)?;
            if let Owner::Single(i) = enclosing.iter().copied().fold(Owner::Base, Owner::combine) {
                Some((
                    i,
                    format!(
                        "only layer {} touched definition {}",
                        i + 1,
                        block.defined_symbols.join(", ")
                    ),
                ))
            } else {
                None
            }
        }
    }
}

fn splits_by_hunk(fd: &FileDiff) -> bool {
    fd.status == FileStatus::Modified
        && fd.old_mode == fd.new_mode
        && !fd.is_binary
        && !fd.hunks.is_empty()
}

fn overrides(
    specs: &[String],
    diffs: &[FileDiff],
    layers: usize,
) -> Result<BTreeMap<(usize, usize), usize>> {
    let mut out = BTreeMap::new();
    for spec in specs {
        let invalid = || {
            DiffSliceError::Config(format!(
                "invalid --assign `{spec}`: use PATH[#HUNK]=LAYER with one-based indices"
            ))
        };
        let (key, value) = spec.rsplit_once('=').ok_or_else(invalid)?;
        let layer = value.parse::<usize>().map_err(|_| invalid())?;
        if !(1..=layers).contains(&layer) {
            return Err(invalid());
        }
        let (path, ordinal) = if diffs.iter().any(|d| d.path == key) {
            (key, None)
        } else {
            let (path, number) = key.rsplit_once('#').ok_or_else(invalid)?;
            (path, Some(number.parse::<usize>().map_err(|_| invalid())?))
        };
        let index = diffs
            .iter()
            .position(|d| d.path == path)
            .ok_or_else(invalid)?;
        let fd = &diffs[index];
        let count = if splits_by_hunk(fd) {
            fd.hunks.len()
        } else {
            1
        };
        if ordinal.is_some_and(|n| !(1..=count).contains(&n)) {
            return Err(invalid());
        }
        for h in 1..=count {
            if ordinal.is_none_or(|n| n == h) && out.insert((index, h), layer - 1).is_some() {
                return Err(DiffSliceError::Config(format!(
                    "duplicate assignment for {path}#{h}"
                )));
            }
        }
    }
    Ok(out)
}

fn route(
    repo: &GitRepo,
    state: &stack::StackState,
    wip: &[FileDiff],
    assign: &[String],
) -> Result<Vec<AbsorbAssignment>> {
    let forced = overrides(assign, wip, state.layers.len())?;
    let wanted: BTreeSet<_> = wip
        .iter()
        .filter(|d| splits_by_hunk(d))
        .map(|d| d.path.as_str())
        .collect();
    let mut ownership: BTreeMap<String, Vec<Owner>> = BTreeMap::new();
    let mut parent_tree = repo.rev_parse(&format!("{}^{{tree}}", state.base_commit))?;
    for (i, layer) in state.layers.iter().enumerate() {
        if parent_tree != layer.tree {
            for fd in extract_file_diffs(repo, &parent_tree, &layer.tree)? {
                if wanted.contains(fd.path.as_str()) {
                    advance_ownership(ownership.entry(fd.path.clone()).or_default(), &fd, i)?;
                }
            }
        }
        parent_tree = layer.tree.clone();
    }
    let mut result = Vec::new();
    for (fi, fd) in wip.iter().enumerate() {
        let split = splits_by_hunk(fd);
        let count = if split { fd.hunks.len() } else { 1 };
        for n in 1..=count {
            let h = split.then(|| &fd.hunks[n - 1]);
            let (i, reason) = if let Some(&dest) = forced.get(&(fi, n)) {
                (dest, "explicit --assign".to_owned())
            } else {
                let path = &fd.path;
                h.and_then(|h| infer_destination(fd, h, ownership.get(path)?))
                    .ok_or_else(|| {
                        DiffSliceError::Config(format!(
                            "cannot safely infer the owning layer of {path}#{n}. Review stack status and pass --assign '{path}#{n}=LAYER' (1..={})",
                            state.layers.len()
                        ))
                    })?
            };
            result.push(AbsorbAssignment {
                path: fd.path.clone(),
                hunk_index: n,
                before_lines: h.map(|x| [x.before_start, x.before_end]),
                target_layer_index: i + 1,
                target_branch: state.layers[i].branch.clone(),
                reason,
            });
        }
    }
    Ok(result)
}

/// Construct just this layer's review delta relative to the original tip.
/// Replaying that delta with a three-way merge preserves later work on the
/// same path. Overwriting the earlier layer with the entire WIP file would not.
fn review_patch(diffs: &[FileDiff], assignments: &[AbsorbAssignment], layer: usize) -> PrefixState {
    let mut files = BTreeMap::new();
    let mut deletions = BTreeSet::new();
    for fd in diffs {
        let selected: Vec<_> = assignments
            .iter()
            .filter(|a| a.path == fd.path && a.target_layer_index == layer)
            .collect();
        if selected.is_empty() {
            continue;
        }
        match &fd.status {
            FileStatus::Deleted => {
                deletions.insert(fd.path.clone());
                continue;
            }
            FileStatus::Renamed { old_path } => {
                deletions.insert(old_path.clone());
            }
            _ => {}
        }
        let snapshot = if fd.new_mode == "160000" {
            FileSnapshot::Gitlink {
                commit_sha: fd.new_sha.clone(),
            }
        } else {
            let bytes = if splits_by_hunk(fd) && selected.len() != fd.hunks.len() {
                let hs = selected
                    .iter()
                    .map(|a| fd.hunks[a.hunk_index - 1].clone())
                    .collect::<Vec<_>>();
                synthesize_partial_text(fd.old_text().unwrap(), fd.new_text().unwrap(), &hs)
            } else {
                fd.new_bytes.clone().unwrap_or_default()
            };
            FileSnapshot::Present {
                mode: fd.new_mode.clone(),
                bytes,
            }
        };
        files.insert(fd.path.clone(), snapshot);
    }
    for path in deletions {
        files.entry(path).or_insert(FileSnapshot::Deleted);
    }
    PrefixState { files }
}

pub fn run_absorb(repo: &GitRepo, opts: AbsorbOptions<'_>) -> Result<AbsorbResult> {
    let state = stack::discover(repo, opts.prefix, opts.explicit_layers)?;
    let tips = observed_tips(repo, &state, false)?;
    let top = tips.last().expect("validated nonempty stack");
    let head = repo.rev_parse("HEAD")?;
    if &head != top {
        return Err(DiffSliceError::Git(format!(
            "absorb requires HEAD at stack tip {top}, found {head}. Preserve your edits, check stack status and move to the detached tip before retrying. No refs were modified."
        )));
    }
    let snapshot = || {
        let range = repo.resolve_range(&RangeOptions {
            range: Some(&head),
            uncommitted: !opts.staged,
            staged: opts.staged,
            no_untracked: opts.no_untracked,
            excludes: opts.excludes,
        })?;
        if range.base_commit != head {
            return Err(DiffSliceError::Git(
                "stack tip changed while reading review changes. Preview again before applying"
                    .into(),
            ));
        }
        Ok(range)
    };
    let range = snapshot()?;
    let wip = extract_file_diffs(repo, &range.base_tree, &range.target_tree)?;
    let assignments = route(repo, &state, &wip, opts.assign)?;
    let signing_requested = opts
        .gpg_sign
        .unwrap_or_else(|| repo.git_config_bool("commit.gpgsign").unwrap_or(false));
    let mut parent = state.base_commit.clone();
    let mut layers = Vec::new();
    for (i, layer) in state.layers.iter().enumerate() {
        check_interrupted()?;
        let rebased =
            replay_tree_via_merge_tree(repo, &layer.parent, &parent, &layer.tip, &layer.branch)?;
        let patch = review_patch(&wip, &assignments, i + 1);
        let (tree_sha, status) = if patch.files.is_empty() {
            (
                rebased,
                if layer.parent == parent {
                    "up_to_date"
                } else {
                    "rebased"
                },
            )
        } else {
            let patch_tree = write_prefix_tree(repo, &range.base_tree, &patch)?;
            let base = if layer.parent == parent {
                layer.tip.clone()
            } else {
                repo.commit_tree(&rebased, &parent, "Absorb: rebased layer", Some(false))?
            };
            let patch_commit = repo.commit_tree(
                &patch_tree,
                top,
                "Absorb: selected review changes",
                Some(false),
            )?;
            let patched =
                replay_tree_via_merge_tree(repo, top, &base, &patch_commit, &layer.branch)?;
            (patched, "absorbed")
        };
        let new_commit = if layer.parent == parent && tree_sha == layer.tree {
            layer.tip.clone()
        } else {
            rewrite_commit(
                repo,
                &layer.tip,
                &tree_sha,
                &parent,
                signing_requested && !opts.dry_run,
            )?
        };
        parent = new_commit.clone();
        layers.push(RestackLayerOutcome {
            index: i + 1,
            branch: layer.branch.clone(),
            old_commit: layer.tip.clone(),
            new_commit,
            tree_sha,
            status: status.into(),
            verified: false,
        });
    }

    // The expected tree was captured independently of ownership decisions.
    verify_lossless_tree(&layers.last().unwrap().tree_sha, &range.target_tree)?;
    let (oracles_used, verified) =
        verify_rebased_commits(repo, &state.base_commit, top, &mut layers, opts.cfg)?;
    if repo.rev_parse("HEAD")? != head || snapshot()?.target_tree != range.target_tree {
        return Err(DiffSliceError::Git(
            "HEAD or review changes moved during absorb. Preview again before applying".into(),
        ));
    }
    record_rewrite(
        repo,
        &state,
        "absorb",
        &state.base_commit,
        &layers,
        opts.dry_run,
    )?;
    Ok(AbsorbResult {
        dry_run: opts.dry_run,
        verified,
        lossless_verified: true,
        oracles_used,
        assignments,
        layers,
        signing_requested,
        baseline_commit: top.clone(),
    })
}
