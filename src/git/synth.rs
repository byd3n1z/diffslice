use std::collections::{BTreeMap, HashMap};

use crate::analysis::graph::ChangeUnit;
use crate::error::{DiffSliceError, Result};
use crate::git::GitRepo;
use crate::git::diff::{FileDiff, FileStatus, LineHunk, synthesize_partial_text};

/// Exact file state for one path in a synthesized intermediate slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileSnapshot {
    Present { mode: String, bytes: Vec<u8> },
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
    pub fn build(
        file_diffs: &[FileDiff],
        units: &[ChangeUnit],
        included_unit_ids: &[usize],
    ) -> Self {
        let mut by_file: HashMap<usize, Vec<&ChangeUnit>> = HashMap::new();
        for &uid in included_unit_ids {
            let unit = &units[uid];
            by_file.entry(unit.file_idx).or_default().push(unit);
        }

        let mut files = BTreeMap::new();

        for (file_idx, selected_units) in by_file {
            let fd = &file_diffs[file_idx];
            let total_units_for_file = units.iter().filter(|u| u.file_idx == file_idx).count();
            let all_units_selected = selected_units.len() >= total_units_for_file;

            match &fd.status {
                FileStatus::Deleted => {
                    files.insert(fd.path.clone(), FileSnapshot::Deleted);
                }
                FileStatus::Added => {
                    let bytes = fd.new_bytes.clone().unwrap_or_default();
                    files.insert(
                        fd.path.clone(),
                        FileSnapshot::Present {
                            mode: fd.new_mode.clone(),
                            bytes,
                        },
                    );
                }
                FileStatus::Renamed { old_path } => {
                    // Remove old path and materialize new path.
                    files.insert(old_path.clone(), FileSnapshot::Deleted);
                    let bytes = if all_units_selected || fd.is_binary {
                        fd.new_bytes.clone().unwrap_or_default()
                    } else {
                        synthesize_selected_hunks(fd, &selected_units)
                    };
                    files.insert(
                        fd.path.clone(),
                        FileSnapshot::Present {
                            mode: fd.new_mode.clone(),
                            bytes,
                        },
                    );
                }
                FileStatus::Copied { .. } | FileStatus::TypeChanged => {
                    let bytes = fd.new_bytes.clone().unwrap_or_default();
                    files.insert(
                        fd.path.clone(),
                        FileSnapshot::Present {
                            mode: fd.new_mode.clone(),
                            bytes,
                        },
                    );
                }
                FileStatus::Modified => {
                    let bytes = if all_units_selected || fd.is_binary {
                        fd.new_bytes.clone().unwrap_or_default()
                    } else {
                        synthesize_selected_hunks(fd, &selected_units)
                    };
                    let mode = if all_units_selected {
                        fd.new_mode.clone()
                    } else {
                        fd.old_mode.clone()
                    };
                    files.insert(fd.path.clone(), FileSnapshot::Present { mode, bytes });
                }
            }
        }

        Self { files }
    }
}

fn synthesize_selected_hunks(fd: &FileDiff, selected_units: &[&ChangeUnit]) -> Vec<u8> {
    let before = fd.old_text().unwrap_or("");
    let after = fd.new_text().unwrap_or("");
    let mut hunks: Vec<LineHunk> = Vec::new();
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
    synthesize_partial_text(before, after, &hunks)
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
            match snapshot {
                FileSnapshot::Present { mode, bytes } => {
                    let blob_sha = repo.hash_object_blob(bytes)?;
                    index_info.extend_from_slice(format!("{mode} {blob_sha}\t{path}\0").as_bytes());
                }
                FileSnapshot::Deleted => {
                    index_info.extend_from_slice(
                        format!("0 0000000000000000000000000000000000000000\t{path}\0").as_bytes(),
                    );
                }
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
