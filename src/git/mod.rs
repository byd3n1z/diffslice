pub mod diff;
pub mod synth;
pub mod worktree;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde::{Deserialize, Serialize};

use crate::error::{DiffSliceError, Result};

/// Resolved base and target snapshots for a slicing operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedRange {
    pub base_commit: String,
    pub base_tree: String,
    pub target_commit: Option<String>,
    pub target_tree: String,
    pub base_label: String,
    pub target_label: String,
    pub is_uncommitted: bool,
    pub dirty_warning: Option<String>,
}

/// Thin, pure-Rust Git plumbing wrapper backed by the system `git` executable.
#[derive(Debug, Clone)]
pub struct GitRepo {
    pub root: PathBuf,
    pub git_dir: PathBuf,
}

impl GitRepo {
    pub fn discover(start: &Path) -> Result<Self> {
        let root_str = run_git_text(start, &["rev-parse", "--show-toplevel"])?;
        let root = PathBuf::from(root_str.trim());
        let git_dir_raw = run_git_text(&root, &["rev-parse", "--git-dir"])?;
        let git_dir_path = PathBuf::from(git_dir_raw.trim());
        let git_dir = if git_dir_path.is_absolute() {
            git_dir_path
        } else {
            root.join(git_dir_path)
        };
        Ok(Self { root, git_dir })
    }

    pub fn git(&self, args: &[&str]) -> Result<Output> {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.root)
            .arg("-c")
            .arg("core.quotepath=false")
            .args(args);
        cmd.output()
            .map_err(|e| DiffSliceError::Git(format!("failed to invoke git: {e}")))
    }

    pub fn git_stdout_text(&self, args: &[&str]) -> Result<String> {
        let out = self.git(args)?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(DiffSliceError::Git(format!(
                "git {} failed: {}",
                args.join(" "),
                stderr.trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }

    pub fn git_stdout_bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        let out = self.git(args)?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(DiffSliceError::Git(format!(
                "git {} failed: {}",
                args.join(" "),
                stderr.trim()
            )));
        }
        Ok(out.stdout)
    }

    pub fn git_with_stdin(&self, args: &[&str], stdin_bytes: &[u8]) -> Result<Vec<u8>> {
        self.git_with_env_and_stdin(args, &[], stdin_bytes)
    }

    pub fn git_with_env_and_stdin(
        &self,
        args: &[&str],
        envs: &[(&str, &str)],
        stdin_bytes: &[u8],
    ) -> Result<Vec<u8>> {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.root)
            .arg("-c")
            .arg("core.quotepath=false")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| DiffSliceError::Git(format!("failed to spawn git: {e}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(stdin_bytes)?;
        }
        let out = child.wait_with_output()?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(DiffSliceError::Git(format!(
                "git {} failed: {}",
                args.join(" "),
                stderr.trim()
            )));
        }
        Ok(out.stdout)
    }

    pub fn rev_parse(&self, rev: &str) -> Result<String> {
        Ok(self
            .git_stdout_text(&["rev-parse", "--verify", rev])?
            .trim()
            .to_string())
    }

    pub fn rev_exists(&self, rev: &str) -> bool {
        self.git(&["rev-parse", "--verify", "--quiet", rev])
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    pub fn current_branch(&self) -> Result<Option<String>> {
        let out = self.git(&["symbolic-ref", "--quiet", "--short", "HEAD"])?;
        if out.status.success() {
            let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if name.is_empty() {
                Ok(None)
            } else {
                Ok(Some(name))
            }
        } else {
            Ok(None)
        }
    }

    pub fn is_dirty(&self) -> Result<bool> {
        let out = self.git_stdout_text(&["status", "--porcelain"])?;
        Ok(!out.trim().is_empty())
    }

    pub fn default_base_ref(&self) -> Result<String> {
        for candidate in ["main", "master", "origin/main", "origin/master"] {
            if self.rev_exists(candidate) {
                let current = self.current_branch().ok().flatten();
                if current.as_deref() != Some(candidate) {
                    return Ok(candidate.to_string());
                }
            }
        }
        if self.rev_exists("HEAD~1") {
            return Ok("HEAD~1".to_string());
        }
        Err(DiffSliceError::Git(
            "could not infer a base ref; pass an explicit range such as `main..HEAD`".to_string(),
        ))
    }

    /// Resolve base commit and target tree for either a commit range or `--uncommitted`.
    pub fn resolve_range(&self, range: Option<&str>, uncommitted: bool) -> Result<ResolvedRange> {
        let dirty = self.is_dirty()?;

        if uncommitted {
            let base_label = match range {
                Some(r) => {
                    if let Some((left, _)) = r.split_once("..") {
                        left.to_string()
                    } else {
                        r.to_string()
                    }
                }
                None => "HEAD".to_string(),
            };
            let base_commit = self.rev_parse(&base_label)?;
            let base_tree = self.rev_parse(&format!("{base_commit}^{{tree}}"))?;
            let target_tree = self.snapshot_working_tree(&base_tree)?;
            return Ok(ResolvedRange {
                base_commit,
                base_tree,
                target_commit: None,
                target_tree,
                base_label,
                target_label: "WORKTREE".to_string(),
                is_uncommitted: true,
                dirty_warning: None,
            });
        }

        let (base_ref, head_ref) = match range {
            Some(spec) => {
                if let Some((left, right)) = spec.split_once("...") {
                    let right = if right.is_empty() { "HEAD" } else { right };
                    (left.to_string(), right.to_string())
                } else if let Some((left, right)) = spec.split_once("..") {
                    let right = if right.is_empty() { "HEAD" } else { right };
                    (left.to_string(), right.to_string())
                } else {
                    (spec.to_string(), "HEAD".to_string())
                }
            }
            None => (self.default_base_ref()?, "HEAD".to_string()),
        };

        let merge_base = self
            .git_stdout_text(&["merge-base", &base_ref, &head_ref])?
            .trim()
            .to_string();
        let base_tree = self.rev_parse(&format!("{merge_base}^{{tree}}"))?;
        let target_commit = self.rev_parse(&head_ref)?;
        let target_tree = self.rev_parse(&format!("{target_commit}^{{tree}}"))?;

        let dirty_warning = if dirty {
            Some(
                "Working tree has uncommitted changes that are NOT included in this range. Pass `--uncommitted` to slice uncommitted changes."
                    .to_string(),
            )
        } else {
            None
        };

        Ok(ResolvedRange {
            base_commit: merge_base,
            base_tree,
            target_commit: Some(target_commit),
            target_tree,
            base_label: base_ref,
            target_label: head_ref,
            is_uncommitted: false,
            dirty_warning,
        })
    }

    /// Snapshot the current working tree (tracked + non-ignored untracked files) into a Git tree
    /// object using a temporary `GIT_INDEX_FILE` so the user's real index is never modified.
    pub fn snapshot_working_tree(&self, base_tree: &str) -> Result<String> {
        let tmp_index = self.temp_index_path("snapshot");
        if let Some(parent) = tmp_index.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let idx_str = tmp_index.to_string_lossy().to_string();
        let env = [("GIT_INDEX_FILE", idx_str.as_str())];

        let result = (|| -> Result<String> {
            self.git_with_env_and_stdin(&["read-tree", base_tree], &env, &[])?;
            self.git_with_env_and_stdin(&["add", "-A"], &env, &[])?;
            let tree_out = self.git_with_env_and_stdin(&["write-tree"], &env, &[])?;
            Ok(String::from_utf8_lossy(&tree_out).trim().to_string())
        })();

        let _ = std::fs::remove_file(&tmp_index);
        result
    }

    pub fn read_blob_by_sha(&self, sha: &str) -> Result<Vec<u8>> {
        self.git_stdout_bytes(&["cat-file", "blob", sha])
    }

    pub fn hash_object_blob(&self, bytes: &[u8]) -> Result<String> {
        let out = self.git_with_stdin(&["hash-object", "-w", "--stdin"], bytes)?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    pub fn commit_tree(
        &self,
        tree_sha: &str,
        parent_commit: &str,
        message: &str,
    ) -> Result<String> {
        let has_name = self
            .git(&["config", "user.name"])
            .map(|o| o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty())
            .unwrap_or(false);
        let has_email = self
            .git(&["config", "user.email"])
            .map(|o| o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty())
            .unwrap_or(false);

        let mut envs: Vec<(&str, &str)> = Vec::new();
        if !has_name {
            envs.push(("GIT_AUTHOR_NAME", "DiffSlice"));
            envs.push(("GIT_COMMITTER_NAME", "DiffSlice"));
        }
        if !has_email {
            envs.push(("GIT_AUTHOR_EMAIL", "diffslice@local"));
            envs.push(("GIT_COMMITTER_EMAIL", "diffslice@local"));
        }

        let out = self.git_with_env_and_stdin(
            &["commit-tree", tree_sha, "-p", parent_commit],
            &envs,
            message.as_bytes(),
        )?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    pub fn update_branch_ref(&self, branch: &str, commit_sha: &str) -> Result<()> {
        let full_ref = format!("refs/heads/{branch}");
        self.git_stdout_text(&["update-ref", &full_ref, commit_sha])?;
        Ok(())
    }

    pub fn temp_index_path(&self, tag: &str) -> PathBuf {
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        self.git_dir
            .join("diffslice")
            .join(format!("index-{tag}-{pid}-{nanos}"))
    }

    /// Detect whether `origin` appears to be a fork (i.e., an `upstream` remote exists
    /// with a different URL than `origin`).
    pub fn looks_like_fork(&self) -> bool {
        let origin = self
            .git(&["remote", "get-url", "origin"])
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        let upstream = self
            .git(&["remote", "get-url", "upstream"])
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        match (origin, upstream) {
            (Some(o), Some(u)) => !o.is_empty() && !u.is_empty() && o != u,
            _ => false,
        }
    }
}

fn run_git_text(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .current_dir(cwd)
        .arg("-c")
        .arg("core.quotepath=false")
        .args(args)
        .output()
        .map_err(|e| DiffSliceError::Git(format!("failed to invoke git: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(DiffSliceError::Git(format!(
            "git {} failed: {}",
            args.join(" "),
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}
