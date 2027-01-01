use std::collections::BTreeMap;

use crate::analysis::ast::FileAnalysis;
use crate::analysis::graph::ChangeUnit;
use crate::analysis::imports::{synthesize_added_file_blocks, synthesize_modified_with_imports};
use crate::error::{DiffSliceError, Result};
use crate::git::GitRepo;
use crate::git::diff::{FileDiff, FileStatus, LineHunk, synthesize_partial_text};

/// Exact file state for one path in a synthesized intermediate slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileSnapshot {
    /// Full files are already stored in the target tree. Reuse their object
    /// identities directly instead of copying and re-hashing every prefix.
    Existing {
        mode: String,
        blob_sha: String,
    },
    Present {
        mode: String,
        bytes: Vec<u8>,
    },
    /// Submodule gitlink (`160000`) pointing directly to a commit SHA.
    Gitlink {
        commit_sha: String,
    },
    Deleted,
}

/// Complete prefix state for slice `k` (containing all units from slices `0..=k`).
#[derive(Debug, Clone)]
pub struct PrefixState {
    /// Only paths touched relative to `base_tree` are stored here.
    pub files: BTreeMap<String, FileSnapshot>,
}

impl PrefixState {
    /// Synthesize the exact file states for the given cumulative set of `ChangeUnit` indices.
    ///
    /// Uses deterministic `BTreeMap` ordering, strict two-pass merge (deletions first,
    /// creations/modifications second), `ImportLedger` minimal import splicing for split modified
    /// files, progressive AST block synthesis for `--split-new-files`, and exact target blob IDs
    /// whenever all units of a file are included (guaranteeing `tree(Slice_N) == tree(target)`).
    pub fn build(
        file_diffs: &[FileDiff],
        units: &[ChangeUnit],
        analyses: &[FileAnalysis],
        old_analyses: &[Option<FileAnalysis>],
        included_unit_ids: &[usize],
    ) -> Self {
        let mut by_file: BTreeMap<usize, Vec<&ChangeUnit>> = BTreeMap::new();
        let mut counts = vec![0usize; file_diffs.len()];
        for unit in units {
            counts[unit.file_idx] += 1;
        }
        let mut seen = vec![false; units.len()];
        for &uid in included_unit_ids {
            if std::mem::replace(&mut seen[uid], true) {
                continue;
            }
            let unit = &units[uid];
            by_file.entry(unit.file_idx).or_default().push(unit);
        }

        let mut deletions: Vec<String> = Vec::new();
        let mut presents: Vec<(String, FileSnapshot)> = Vec::new();

        for (file_idx, selected_units) in by_file {
            let fd = &file_diffs[file_idx];
            // This is set equality: all selected indices are unique, and were
            // assigned to the file directly from the canonical unit table.
            let all_units_selected = selected_units.len() == counts[file_idx];
            let new_analysis = analyses.get(file_idx);
            let old_analysis = old_analyses.get(file_idx).and_then(|o| o.as_ref());

            if let FileStatus::Renamed { old_path } = &fd.status {
                deletions.push(old_path.clone());
            }
            if matches!(fd.status, FileStatus::Deleted) {
                deletions.push(fd.path.clone());
            } else if all_units_selected
                || fd.is_binary
                || fd.new_mode == "160000"
                || matches!(
                    fd.status,
                    FileStatus::Copied { .. } | FileStatus::TypeChanged
                )
            {
                presents.push((fd.path.clone(), full_target_snapshot(fd)));
            } else {
                let bytes = if matches!(fd.status, FileStatus::Added) {
                    synthesize_selected_added_blocks(fd, &selected_units, new_analysis)
                } else {
                    synthesize_selected_hunks(fd, &selected_units, old_analysis, new_analysis)
                };
                let mode = if matches!(fd.status, FileStatus::Modified) {
                    fd.old_mode.clone()
                } else {
                    fd.new_mode.clone()
                };
                presents.push((fd.path.clone(), FileSnapshot::Present { mode, bytes }));
            }
        }
        let mut files = BTreeMap::new();
        for path in deletions {
            files.insert(path, FileSnapshot::Deleted);
        }
        for (path, snap) in presents {
            files.insert(path, snap);
        }

        Self { files }
    }
}

fn full_target_snapshot(fd: &FileDiff) -> FileSnapshot {
    if fd.new_mode == "160000" {
        FileSnapshot::Gitlink {
            commit_sha: fd.new_sha.clone(),
        }
    } else {
        FileSnapshot::Existing {
            mode: fd.new_mode.clone(),
            blob_sha: fd.new_sha.clone(),
        }
    }
}

fn synthesize_selected_hunks(
    fd: &FileDiff,
    selected_units: &[&ChangeUnit],
    old_analysis: Option<&FileAnalysis>,
    new_analysis: Option<&FileAnalysis>,
) -> Vec<u8> {
    let before = fd.old_text().unwrap_or("");
    let after = fd.new_text().unwrap_or("");
    let mut hunks: Vec<LineHunk> = Vec::new();
    let uses_ledger = selected_units.iter().any(|u| u.uses_import_ledger);
    for unit in selected_units {
        for &hunk_idx in &unit.hunk_indices {
            if let Some(h) = fd.hunks.get(hunk_idx) {
                hunks.push(h.clone());
            }
        }
    }
    if hunks.is_empty() {
        return fd.new_bytes.clone().unwrap_or_default();
    }
    if uses_ledger && let (Some(old_a), Some(new_a)) = (old_analysis, new_analysis) {
        let lang = selected_units
            .first()
            .map(|u| u.language)
            .unwrap_or(crate::analysis::ast::Language::Other);
        return synthesize_modified_with_imports(lang, before, after, &hunks, old_a, new_a, true);
    }
    synthesize_partial_text(before, after, &hunks)
}

fn synthesize_selected_added_blocks(
    fd: &FileDiff,
    selected_units: &[&ChangeUnit],
    new_analysis: Option<&FileAnalysis>,
) -> Vec<u8> {
    let after = fd.new_text().unwrap_or("");
    let Some(new_a) = new_analysis else {
        return fd.new_bytes.clone().unwrap_or_default();
    };
    let mut block_indices = Vec::new();
    for unit in selected_units {
        block_indices.extend_from_slice(&unit.added_block_indices);
    }
    if block_indices.is_empty() {
        return fd.new_bytes.clone().unwrap_or_default();
    }
    let lang = selected_units
        .first()
        .map(|u| u.language)
        .unwrap_or(crate::analysis::ast::Language::Other);
    synthesize_added_file_blocks(lang, after, &block_indices, new_a)
}

/// Materialize a `PrefixState` directly into a Git tree SHA using a temporary `GIT_INDEX_FILE`
/// and `git update-index -z --index-info` (no `git apply`, no working tree mutation).
pub fn write_prefix_tree(repo: &GitRepo, base_tree: &str, state: &PrefixState) -> Result<String> {
    let tmp_index = repo.temp_index_path("synth");
    if let Some(parent) = tmp_index.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let idx_str = tmp_index.to_string_lossy().to_string();
    let env = [("GIT_INDEX_FILE", idx_str.as_str())];

    let result = (|| -> Result<String> {
        repo.git_with_env_and_stdin(&["read-tree", base_tree], &env, &[])?;

        let mut index_info = Vec::new();
        for (path, snapshot) in &state.files {
            if matches!(snapshot, FileSnapshot::Deleted) {
                index_info.extend_from_slice(format!("0 {}\t{path}\0", repo.null_oid()).as_bytes());
            }
        }
        for (path, snapshot) in &state.files {
            match snapshot {
                FileSnapshot::Existing { mode, blob_sha } => {
                    if !repo.is_oid(blob_sha) {
                        return Err(DiffSliceError::Git("unexpected blob ID format".into()));
                    }
                    index_info.extend_from_slice(format!("{mode} {blob_sha}\t{path}\0").as_bytes());
                }
                FileSnapshot::Present { mode, bytes } => {
                    let blob_sha = repo.hash_object_blob(bytes)?;
                    index_info.extend_from_slice(format!("{mode} {blob_sha}\t{path}\0").as_bytes());
                }
                FileSnapshot::Gitlink { commit_sha } => {
                    if !repo.is_oid(commit_sha) {
                        return Err(DiffSliceError::Git("unexpected gitlink ID format".into()));
                    }
                    index_info
                        .extend_from_slice(format!("160000 {commit_sha}\t{path}\0").as_bytes());
                }
                FileSnapshot::Deleted => {}
            }
        }

        if !index_info.is_empty() {
            repo.git_with_env_and_stdin(
                &["update-index", "-z", "--index-info"],
                &env,
                &index_info,
            )?;
        }

        let out = repo.git_with_env_and_stdin(&["write-tree"], &env, &[])?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    })();

    let _ = std::fs::remove_file(&tmp_index);
    result
}

/// Strictly prove that the final cumulative slice produces the exact same Git tree SHA as target.
pub fn verify_lossless_tree(actual_tree: &str, expected_tree: &str) -> Result<()> {
    if actual_tree != expected_tree {
        return Err(DiffSliceError::LosslessMismatch {
            expected: expected_tree.to_string(),
            actual: actual_tree.to_string(),
        });
    }
    Ok(())
}
