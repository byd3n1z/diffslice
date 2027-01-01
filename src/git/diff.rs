use imara_diff::{Algorithm, Diff, InternedInput};
use serde::{Deserialize, Serialize};

use crate::error::{DiffSliceError, Result};
use crate::git::GitRepo;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Added,
    Deleted,
    Modified,
    Renamed { old_path: String },
    Copied { old_path: String },
    TypeChanged,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LineHunk {
    /// 0-indexed line range in `before` (V0)
    pub before_start: usize,
    pub before_end: usize,
    /// 0-indexed line range in `after` (V*)
    pub after_start: usize,
    pub after_end: usize,
}

impl LineHunk {
    pub fn added_lines(&self) -> usize {
        self.after_end.saturating_sub(self.after_start)
    }

    pub fn removed_lines(&self) -> usize {
        self.before_end.saturating_sub(self.before_start)
    }

    pub fn churn(&self) -> usize {
        self.added_lines() + self.removed_lines()
    }
}

/// Complete, lossless representation of a single changed path between `V0` and `V*`.
#[derive(Debug, Clone)]
pub struct FileDiff {
    pub path: String,
    pub status: FileStatus,
    pub old_mode: String,
    pub new_mode: String,
    pub old_sha: String,
    pub new_sha: String,
    pub old_bytes: Option<Vec<u8>>,
    pub new_bytes: Option<Vec<u8>>,
    pub is_binary: bool,
    pub is_gitlink: bool,
    pub hunks: Vec<LineHunk>,
    pub added_lines: usize,
    pub removed_lines: usize,
}

impl FileDiff {
    pub fn churn(&self) -> usize {
        (self.added_lines + self.removed_lines).max(1)
    }

    pub fn old_text(&self) -> Option<&str> {
        if self.is_binary || self.is_gitlink {
            return None;
        }
        self.old_bytes
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok())
    }

    pub fn new_text(&self) -> Option<&str> {
        if self.is_binary || self.is_gitlink {
            return None;
        }
        self.new_bytes
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok())
    }
}

pub fn extract_file_diffs(
    repo: &GitRepo,
    base_tree: &str,
    target_tree: &str,
) -> Result<Vec<FileDiff>> {
    if base_tree == target_tree {
        return Err(DiffSliceError::EmptyDiff(
            "base and target trees are identical".to_string(),
        ));
    }

    let raw = repo.git_readonly_bytes(&[
        "diff-tree",
        "-r",
        "-M",
        "--raw",
        "-z",
        "--no-abbrev",
        base_tree,
        target_tree,
    ])?;

    let entries = parse_raw_diff_tree_z(&raw)?;
    if entries.is_empty() {
        return Err(DiffSliceError::EmptyDiff(
            "no file changes detected between base and target".to_string(),
        ));
    }

    let mut diffs = Vec::with_capacity(entries.len());
    for entry in entries {
        let is_old_gitlink = entry.old_mode == "160000";
        let is_new_gitlink = entry.new_mode == "160000";
        let is_gitlink = is_old_gitlink || is_new_gitlink;

        let old_bytes = if is_null_sha(&entry.old_sha) || is_old_gitlink {
            None
        } else {
            Some(repo.read_blob_by_sha(&entry.old_sha)?)
        };
        let new_bytes = if is_null_sha(&entry.new_sha) || is_new_gitlink {
            None
        } else {
            Some(repo.read_blob_by_sha(&entry.new_sha)?)
        };

        let is_binary = is_gitlink
            || old_bytes.as_deref().is_some_and(looks_binary)
            || new_bytes.as_deref().is_some_and(looks_binary)
            || old_bytes
                .as_deref()
                .is_some_and(|b| std::str::from_utf8(b).is_err())
            || new_bytes
                .as_deref()
                .is_some_and(|b| std::str::from_utf8(b).is_err())
            || entry.old_mode == "120000"
            || entry.new_mode == "120000";

        let (hunks, added_lines, removed_lines) = if is_binary {
            (Vec::new(), 0, 0)
        } else {
            let before = old_bytes
                .as_deref()
                .and_then(|b| std::str::from_utf8(b).ok())
                .unwrap_or("");
            let after = new_bytes
                .as_deref()
                .and_then(|b| std::str::from_utf8(b).ok())
                .unwrap_or("");
            compute_line_hunks(before, after)
        };

        diffs.push(FileDiff {
            path: entry.path,
            status: entry.status,
            old_mode: entry.old_mode,
            new_mode: entry.new_mode,
            old_sha: entry.old_sha,
            new_sha: entry.new_sha,
            old_bytes,
            new_bytes,
            is_binary,
            is_gitlink,
            hunks,
            added_lines,
            removed_lines,
        });
    }

    Ok(diffs)
}

pub fn compute_line_hunks(before: &str, after: &str) -> (Vec<LineHunk>, usize, usize) {
    if before == after {
        return (Vec::new(), 0, 0);
    }
    let input = InternedInput::new(before, after);
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);

    let mut hunks = Vec::new();
    let mut added = 0usize;
    let mut removed = 0usize;
    for hunk in diff.hunks() {
        let lh = LineHunk {
            before_start: hunk.before.start as usize,
            before_end: hunk.before.end as usize,
            after_start: hunk.after.start as usize,
            after_end: hunk.after.end as usize,
        };
        added += lh.added_lines();
        removed += lh.removed_lines();
        hunks.push(lh);
    }
    (hunks, added, removed)
}

/// Split text into exact line slices, preserving CRLF/LF and presence/absence of trailing newline.
pub fn split_lines_exact(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split_inclusive('\n').collect()
}

/// Synthesize intermediate file bytes by applying a sorted, non-overlapping subset of `LineHunk`s
/// onto `before` (`V0`) using lines from `after` (`V*`).
///
/// When all hunks are selected, the output is byte-for-byte identical to `after`.
pub fn synthesize_partial_text(before: &str, after: &str, selected_hunks: &[LineHunk]) -> Vec<u8> {
    let before_lines = split_lines_exact(before);
    let after_lines = split_lines_exact(after);

    let mut sorted: Vec<&LineHunk> = selected_hunks.iter().collect();
    sorted.sort_by_key(|h| (h.before_start, h.before_end, h.after_start));

    let mut out = String::with_capacity(before.len().max(after.len()));
    let mut cursor = 0usize;

    for hunk in sorted {
        let b_start = hunk.before_start.min(before_lines.len());
        let b_end = hunk.before_end.min(before_lines.len());
        let a_start = hunk.after_start.min(after_lines.len());
        let a_end = hunk.after_end.min(after_lines.len());

        if b_start > cursor {
            for line in &before_lines[cursor..b_start] {
                out.push_str(line);
            }
        }
        for line in &after_lines[a_start..a_end] {
            out.push_str(line);
        }
        cursor = cursor.max(b_end);
    }

    if cursor < before_lines.len() {
        for line in &before_lines[cursor..] {
            out.push_str(line);
        }
    }

    out.into_bytes()
}

pub(super) struct RawDiffEntry {
    old_mode: String,
    new_mode: String,
    old_sha: String,
    new_sha: String,
    pub(super) status: FileStatus,
    pub(super) path: String,
}

pub(super) fn parse_raw_diff_tree_z(raw: &[u8]) -> Result<Vec<RawDiffEntry>> {
    let parts: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
    let mut entries = Vec::new();
    let mut i = 0usize;

    while i < parts.len() {
        let header_bytes = parts[i];
        if header_bytes.is_empty() {
            i += 1;
            continue;
        }
        let header = std::str::from_utf8(header_bytes)
            .map_err(|e| DiffSliceError::Git(format!("non-utf8 diff-tree header: {e}")))?;
        let header = header.trim_start_matches('\n');
        if !header.starts_with(':') {
            i += 1;
            continue;
        }

        let fields: Vec<&str> = header[1..].split_whitespace().collect();
        if fields.len() < 5 {
            return Err(DiffSliceError::Git(format!(
                "unexpected git diff-tree header: {header}"
            )));
        }
        let old_mode = fields[0].to_string();
        let new_mode = fields[1].to_string();
        let old_sha = fields[2].to_string();
        let new_sha = fields[3].to_string();
        let status_code = fields[4];

        let first_char = status_code.chars().next().unwrap_or('M');
        match first_char {
            'R' | 'C' => {
                if i + 2 >= parts.len() {
                    return Err(DiffSliceError::Git(
                        "truncated rename/copy entry in git diff-tree".to_string(),
                    ));
                }
                let old_path = std::str::from_utf8(parts[i + 1])
                    .map_err(|e| {
                        DiffSliceError::Git(format!("non-utf8 renamed source path in diff: {e}"))
                    })?
                    .to_string();
                let new_path = std::str::from_utf8(parts[i + 2])
                    .map_err(|e| {
                        DiffSliceError::Git(format!("non-utf8 renamed target path in diff: {e}"))
                    })?
                    .to_string();
                let status = if first_char == 'R' {
                    FileStatus::Renamed { old_path }
                } else {
                    FileStatus::Copied { old_path }
                };
                entries.push(RawDiffEntry {
                    old_mode,
                    new_mode,
                    old_sha,
                    new_sha,
                    status,
                    path: new_path,
                });
                i += 3;
            }
            _ => {
                if i + 1 >= parts.len() {
                    return Err(DiffSliceError::Git(
                        "truncated path entry in git diff-tree".to_string(),
                    ));
                }
                let path = std::str::from_utf8(parts[i + 1])
                    .map_err(|e| DiffSliceError::Git(format!("non-utf8 file path in diff: {e}")))?
                    .to_string();
                let status = match first_char {
                    'A' => FileStatus::Added,
                    'D' => FileStatus::Deleted,
                    'T' => FileStatus::TypeChanged,
                    _ => FileStatus::Modified,
                };
                entries.push(RawDiffEntry {
                    old_mode,
                    new_mode,
                    old_sha,
                    new_sha,
                    status,
                    path,
                });
                i += 2;
            }
        }
    }

    Ok(entries)
}

fn is_null_sha(sha: &str) -> bool {
    sha.is_empty() || sha.bytes().all(|b| b == b'0')
}

fn looks_binary(bytes: &[u8]) -> bool {
    let check_len = bytes.len().min(8192);
    bytes[..check_len].contains(&0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_synthesis_reconstructs_exact_crlf_and_no_trailing_newline() {
        let before = "line1\r\nline2\r\nline3\r\nline4\r\nline5";
        let after = "line1\r\nline2_mod\r\nline3\r\nline4_mod\r\nline5";
        let (hunks, added, removed) = compute_line_hunks(before, after);
        assert_eq!(hunks.len(), 2);
        assert_eq!(added, 2);
        assert_eq!(removed, 2);

        let mid = synthesize_partial_text(before, after, &hunks[..1]);
        assert_eq!(
            String::from_utf8(mid).unwrap(),
            "line1\r\nline2_mod\r\nline3\r\nline4\r\nline5"
        );

        let full = synthesize_partial_text(before, after, &hunks);
        assert_eq!(full, after.as_bytes());
    }
}
