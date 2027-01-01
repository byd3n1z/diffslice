pub mod batch;
pub mod diff;
pub mod synth;
pub mod worktree;

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::{DiffSliceError, Result};
use crate::git::batch::{GitBatchSession, GitObjectKind};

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
    pub is_staged: bool,
    pub dirty_warning: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub untracked_included: Vec<String>,
}

/// A single ref transition inside an atomic `git update-ref --stdin` transaction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefUpdate {
    pub full_ref: String,
    /// `None` deletes the ref.
    pub new_sha: Option<String>,
    /// Previous SHA recorded for CAS verification and `diffslice undo`.
    pub old_sha: Option<String>,
}

/// Options controlling range resolution for `--uncommitted` / `--staged`.
#[derive(Debug, Clone, Default)]
pub struct RangeOptions<'a> {
    pub range: Option<&'a str>,
    pub uncommitted: bool,
    pub staged: bool,
    pub no_untracked: bool,
    pub excludes: &'a [String],
}

/// Thin, pure-Rust Git plumbing wrapper backed by the system `git` executable + a shared
/// persistent `git cat-file --batch` session and blob-SHA deduplication cache.
#[derive(Debug, Clone)]
pub struct GitRepo {
    pub root: PathBuf,
    pub git_dir: PathBuf,
    pub batch: Arc<GitBatchSession>,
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
        let batch = Arc::new(GitBatchSession::new(root.clone()));
        Ok(Self {
            root,
            git_dir,
            batch,
        })
    }

    /// Read a Git object (`blob` or `tree`) via the persistent `git cat-file --batch` pipe.
    pub fn read_tree_object(
        &self,
        tree_sha: &str,
        rel_path: &str,
    ) -> Result<Option<(GitObjectKind, Vec<u8>)>> {
        let spec = format!("{tree_sha}:{rel_path}");
        self.batch.read_object(&spec)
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

    /// Read-only git invocation that sets `GIT_OPTIONAL_LOCKS=0` so read commands never mutate
    /// `.git/index` stat caches or contend with parallel git operations.
    pub fn git_readonly(&self, args: &[&str]) -> Result<Output> {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.root)
            .env("GIT_OPTIONAL_LOCKS", "0")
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

    pub fn git_readonly_text(&self, args: &[&str]) -> Result<String> {
        let out = self.git_readonly(args)?;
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

    pub fn git_readonly_bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        let out = self.git_readonly(args)?;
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
            .git_readonly_text(&["rev-parse", "--verify", rev])?
            .trim()
            .to_string())
    }

    pub fn ref_sha(&self, full_ref: &str) -> Option<String> {
        self.git_readonly(&["rev-parse", "--verify", "--quiet", full_ref])
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
    }

    pub fn rev_exists(&self, rev: &str) -> bool {
        self.git_readonly(&["rev-parse", "--verify", "--quiet", rev])
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> bool {
        self.git_readonly(&["merge-base", "--is-ancestor", ancestor, descendant])
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    pub fn validate_branch_name(&self, branch: &str) -> Result<()> {
        let out = self.git_readonly(&["check-ref-format", "--branch", branch])?;
        if !out.status.success() {
            return Err(DiffSliceError::Git(format!(
                "invalid Git branch name `{branch}`"
            )));
        }
        Ok(())
    }

    /// Return all local branch short-names currently checked out in ANY worktree of this repo.
    pub fn checked_out_branches(&self) -> Result<BTreeSet<String>> {
        let mut out = BTreeSet::new();
        let text = self.git_readonly_text(&["worktree", "list", "--porcelain"])?;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("branch refs/heads/") {
                out.insert(rest.trim().to_string());
            }
        }
        if let Some(cur) = self.current_branch()? {
            out.insert(cur);
        }
        Ok(out)
    }

    pub fn current_branch(&self) -> Result<Option<String>> {
        let out = self.git_readonly(&["symbolic-ref", "--quiet", "--short", "HEAD"])?;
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
        let out = self.git_readonly_text(&["status", "--porcelain", "--untracked-files=normal"])?;
        Ok(!out.trim().is_empty())
    }

    pub fn list_untracked_files(&self) -> Result<Vec<String>> {
        let raw = self.git_readonly_bytes(&["ls-files", "--others", "--exclude-standard", "-z"])?;
        let mut files = Vec::new();
        for chunk in raw.split(|&b| b == 0) {
            if chunk.is_empty() {
                continue;
            }
            let s = std::str::from_utf8(chunk)
                .map_err(|e| DiffSliceError::Git(format!("non-utf8 untracked path: {e}")))?;
            files.push(s.to_string());
        }
        files.sort();
        Ok(files)
    }

    pub fn default_base_ref(&self) -> Result<String> {
        let current = self.current_branch().ok().flatten();

        // 1. Respect CI environment hints first (GitHub Actions, GitLab CI).
        for env_key in ["GITHUB_BASE_REF", "CI_MERGE_REQUEST_TARGET_BRANCH_NAME"] {
            if let Ok(val) = std::env::var(env_key) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    for cand in [trimmed.to_string(), format!("origin/{trimmed}")] {
                        if self.rev_exists(&cand) && current.as_deref() != Some(cand.as_str()) {
                            return Ok(cand);
                        }
                    }
                }
            }
        }

        // 2. Respect `origin/HEAD` symbolic ref if present.
        if let Ok(sym) = self.git_readonly_text(&[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ]) {
            let trimmed = sym.trim();
            if !trimmed.is_empty() && self.rev_exists(trimmed) {
                let short = trimmed.strip_prefix("origin/").unwrap_or(trimmed);
                if current.as_deref() != Some(short) {
                    return Ok(if self.rev_exists(short) {
                        short.to_string()
                    } else {
                        trimmed.to_string()
                    });
                }
            }
        }

        for candidate in ["main", "master", "origin/main", "origin/master"] {
            if self.rev_exists(candidate) && current.as_deref() != Some(candidate) {
                return Ok(candidate.to_string());
            }
        }
        if self.rev_exists("HEAD~1") {
            return Ok("HEAD~1".to_string());
        }
        Err(DiffSliceError::Git(
            "could not infer a base ref; pass an explicit range such as `main..HEAD`".to_string(),
        ))
    }

    fn compute_merge_base(&self, base_ref: &str, head_ref: &str) -> Result<String> {
        let out = self.git_readonly(&["merge-base", base_ref, head_ref])?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(DiffSliceError::Git(format!(
                "git merge-base {base_ref} {head_ref} failed: {} (hint: in CI shallow clones, fetch full history with `fetch-depth: 0` or `git fetch --unshallow`)",
                stderr.trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Resolve base commit and target tree for committed ranges, `--uncommitted`, or `--staged`.
    pub fn resolve_range(&self, opts: &RangeOptions<'_>) -> Result<ResolvedRange> {
        if opts.uncommitted && opts.staged {
            return Err(DiffSliceError::Config(
                "`--uncommitted` and `--staged` cannot be combined".to_string(),
            ));
        }

        let dirty = self.is_dirty()?;

        if opts.staged {
            let base_label = extract_left_ref(opts.range).unwrap_or_else(|| "HEAD".to_string());
            let base_commit = if base_label == "HEAD" {
                self.rev_parse("HEAD")?
            } else {
                self.compute_merge_base(&base_label, "HEAD")?
            };
            let base_tree = self.rev_parse(&format!("{base_commit}^{{tree}}"))?;
            let target_tree = self.snapshot_staged_tree(&base_tree, opts.excludes)?;
            return Ok(ResolvedRange {
                base_commit,
                base_tree,
                target_commit: None,
                target_tree,
                base_label,
                target_label: "INDEX".to_string(),
                is_uncommitted: false,
                is_staged: true,
                dirty_warning: None,
                untracked_included: Vec::new(),
            });
        }

        if opts.uncommitted {
            let base_label = extract_left_ref(opts.range).unwrap_or_else(|| "HEAD".to_string());
            // Always use `merge-base <base> HEAD` when `<base>` != `HEAD` so diverged commits on
            // `main` are NEVER silently reverted by a working-tree snapshot!
            let base_commit = if base_label == "HEAD" {
                self.rev_parse("HEAD")?
            } else {
                self.compute_merge_base(&base_label, "HEAD")?
            };
            let base_tree = self.rev_parse(&format!("{base_commit}^{{tree}}"))?;
            let (target_tree, untracked_included) =
                self.snapshot_working_tree(&base_tree, opts.no_untracked, opts.excludes)?;
            return Ok(ResolvedRange {
                base_commit,
                base_tree,
                target_commit: None,
                target_tree,
                base_label,
                target_label: "WORKTREE".to_string(),
                is_uncommitted: true,
                is_staged: false,
                dirty_warning: None,
                untracked_included,
            });
        }

        let (base_ref, head_ref) = match opts.range {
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

        let merge_base = self.compute_merge_base(&base_ref, &head_ref)?;
        let base_tree = self.rev_parse(&format!("{merge_base}^{{tree}}"))?;
        let target_commit = self.rev_parse(&head_ref)?;
        let target_tree = self.rev_parse(&format!("{target_commit}^{{tree}}"))?;

        let dirty_warning = if dirty {
            Some(
                "Working tree has uncommitted changes that are NOT included in this range. Pass `--uncommitted` or `--staged` to include them."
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
            is_staged: false,
            dirty_warning,
            untracked_included: Vec::new(),
        })
    }

    fn snapshot_staged_tree(&self, base_tree: &str, excludes: &[String]) -> Result<String> {
        let raw_tree = self.git_readonly_text(&["write-tree"])?.trim().to_string();
        if excludes.is_empty() {
            return Ok(raw_tree);
        }
        self.apply_tree_excludes(base_tree, &raw_tree, excludes)
    }

    /// Snapshot the current working tree into a Git tree object using a temporary `GIT_INDEX_FILE`
    /// so the user's real Git index is never modified.
    pub fn snapshot_working_tree(
        &self,
        base_tree: &str,
        no_untracked: bool,
        excludes: &[String],
    ) -> Result<(String, Vec<String>)> {
        let untracked_included = if no_untracked {
            Vec::new()
        } else {
            self.list_untracked_files()?
                .into_iter()
                .filter(|p| !matches_any_exclude(p, excludes))
                .collect()
        };

        let tmp_index = self.temp_index_path("snapshot");
        if let Some(parent) = tmp_index.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let idx_str = tmp_index.to_string_lossy().to_string();
        let env = [("GIT_INDEX_FILE", idx_str.as_str())];

        let result = (|| -> Result<String> {
            // Seed temporary index from HEAD (the working tree's true base) rather than a diverged
            // remote base, then stage tracked or all working-tree changes.
            let head_tree = self.rev_parse("HEAD^{tree}")?;
            self.git_with_env_and_stdin(&["read-tree", &head_tree], &env, &[])?;
            if no_untracked {
                self.git_with_env_and_stdin(&["add", "-u"], &env, &[])?;
            } else {
                self.git_with_env_and_stdin(&["add", "-A"], &env, &[])?;
            }
            let tree_out = self.git_with_env_and_stdin(&["write-tree"], &env, &[])?;
            Ok(String::from_utf8_lossy(&tree_out).trim().to_string())
        })();

        let _ = std::fs::remove_file(&tmp_index);
        let raw_tree = result?;
        let final_tree = if excludes.is_empty() {
            raw_tree
        } else {
            self.apply_tree_excludes(base_tree, &raw_tree, excludes)?
        };
        Ok((final_tree, untracked_included))
    }

    fn apply_tree_excludes(
        &self,
        base_tree: &str,
        target_tree: &str,
        excludes: &[String],
    ) -> Result<String> {
        let raw_diff = self.git_readonly_bytes(&[
            "diff-tree",
            "-r",
            "--name-only",
            "-z",
            base_tree,
            target_tree,
        ])?;
        let mut to_reset = Vec::new();
        for chunk in raw_diff.split(|&b| b == 0) {
            if chunk.is_empty() {
                continue;
            }
            let path = std::str::from_utf8(chunk)
                .map_err(|e| DiffSliceError::Git(format!("non-utf8 path in diff-tree: {e}")))?;
            if matches_any_exclude(path, excludes) {
                to_reset.push(path.to_string());
            }
        }
        if to_reset.is_empty() {
            return Ok(target_tree.to_string());
        }

        let tmp_index = self.temp_index_path("exclude");
        if let Some(parent) = tmp_index.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let idx_str = tmp_index.to_string_lossy().to_string();
        let env = [("GIT_INDEX_FILE", idx_str.as_str())];

        let result = (|| -> Result<String> {
            self.git_with_env_and_stdin(&["read-tree", target_tree], &env, &[])?;
            let mut info = Vec::new();
            for p in &to_reset {
                // Restore base_tree entry if it existed, otherwise remove from tree.
                let base_ls = self.git_readonly(&["ls-tree", "-z", base_tree, "--", p])?;
                let stdout = String::from_utf8_lossy(&base_ls.stdout);
                if let Some(entry) = stdout.split('\0').next().filter(|s| !s.is_empty())
                    && let Some((meta, path_part)) = entry.split_once('\t')
                {
                    let fields: Vec<&str> = meta.split_whitespace().collect();
                    if fields.len() >= 3 {
                        info.extend_from_slice(
                            format!("{} {}\t{}\0", fields[0], fields[2], path_part).as_bytes(),
                        );
                        continue;
                    }
                }
                info.extend_from_slice(
                    format!("0 0000000000000000000000000000000000000000\t{p}\0").as_bytes(),
                );
            }
            if !info.is_empty() {
                self.git_with_env_and_stdin(&["update-index", "-z", "--index-info"], &env, &info)?;
            }
            let out = self.git_with_env_and_stdin(&["write-tree"], &env, &[])?;
            Ok(String::from_utf8_lossy(&out).trim().to_string())
        })();

        let _ = std::fs::remove_file(&tmp_index);
        result
    }

    pub fn read_blob_by_sha(&self, sha: &str) -> Result<Vec<u8>> {
        if let Some(bytes) = self.batch.read_blob(sha)? {
            self.batch.remember_blob_sha(&bytes, sha);
            return Ok(bytes);
        }
        let bytes = self.git_readonly_bytes(&["cat-file", "blob", sha])?;
        self.batch.remember_blob_sha(&bytes, sha);
        Ok(bytes)
    }

    pub fn hash_object_blob(&self, bytes: &[u8]) -> Result<String> {
        if let Some(cached) = self.batch.lookup_blob_sha(bytes) {
            return Ok(cached);
        }
        let out = self.git_with_stdin(&["hash-object", "-w", "--stdin"], bytes)?;
        let sha = String::from_utf8_lossy(&out).trim().to_string();
        self.batch.remember_blob_sha(bytes, &sha);
        Ok(sha)
    }

    pub fn resolve_identity(&self) -> (Option<String>, Option<String>) {
        let name = std::env::var("GIT_AUTHOR_NAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.git_config_value("user.name"));
        let email = std::env::var("GIT_AUTHOR_EMAIL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.git_config_value("user.email"));
        (name, email)
    }

    pub fn git_config_value(&self, key: &str) -> Option<String> {
        self.git_readonly(&["config", "--get", key])
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
    }

    pub fn git_config_bool(&self, key: &str) -> Option<bool> {
        self.git_readonly(&["config", "--type=bool", "--get", key])
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| match String::from_utf8_lossy(&o.stdout).trim() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            })
    }

    /// Create a commit object while preserving real `GIT_AUTHOR_*` / `GIT_COMMITTER_*` env vars
    /// and honoring `commit.gpgsign` / `--gpg-sign` / `--no-gpg-sign`.
    pub fn commit_tree(
        &self,
        tree_sha: &str,
        parent_commit: &str,
        message: &str,
        gpg_sign_override: Option<bool>,
    ) -> Result<String> {
        let mut envs: Vec<(&str, &str)> = Vec::new();
        let has_author_name = std::env::var_os("GIT_AUTHOR_NAME").is_some()
            || self.git_config_value("user.name").is_some();
        let has_committer_name = std::env::var_os("GIT_COMMITTER_NAME").is_some()
            || self.git_config_value("user.name").is_some();
        let has_author_email = std::env::var_os("GIT_AUTHOR_EMAIL").is_some()
            || self.git_config_value("user.email").is_some();
        let has_committer_email = std::env::var_os("GIT_COMMITTER_EMAIL").is_some()
            || self.git_config_value("user.email").is_some();

        if !has_author_name {
            envs.push(("GIT_AUTHOR_NAME", "DiffSlice"));
        }
        if !has_committer_name {
            envs.push(("GIT_COMMITTER_NAME", "DiffSlice"));
        }
        if !has_author_email {
            envs.push(("GIT_AUTHOR_EMAIL", "diffslice@local"));
        }
        if !has_committer_email {
            envs.push(("GIT_COMMITTER_EMAIL", "diffslice@local"));
        }

        let should_sign = gpg_sign_override
            .unwrap_or_else(|| self.git_config_bool("commit.gpgsign").unwrap_or(false));
        let signing_key = if should_sign {
            self.git_config_value("user.signingkey")
        } else {
            None
        };

        let mut args: Vec<String> = vec![
            "commit-tree".to_string(),
            tree_sha.to_string(),
            "-p".to_string(),
            parent_commit.to_string(),
        ];
        if should_sign {
            if let Some(key) = signing_key {
                args.push(format!("-S{key}"));
            } else {
                args.push("-S".to_string());
            }
        }
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();

        let out = self.git_with_env_and_stdin(&arg_refs, &envs, message.as_bytes())?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    /// Execute a batch of ref creations/updates/deletions atomically using a single
    /// `git update-ref --stdin` transaction with CAS (`old_sha`) verification.
    pub fn apply_ref_updates_atomic(&self, updates: &[RefUpdate], reflog_msg: &str) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut script = String::from("start\n");
        for u in updates {
            match (&u.new_sha, &u.old_sha) {
                (Some(new_s), Some(old_s)) => {
                    script.push_str(&format!("update {} {} {}\n", u.full_ref, new_s, old_s));
                }
                (Some(new_s), None) => {
                    script.push_str(&format!("create {} {}\n", u.full_ref, new_s));
                }
                (None, Some(old_s)) => {
                    script.push_str(&format!("delete {} {}\n", u.full_ref, old_s));
                }
                (None, None) => {
                    script.push_str(&format!("delete {}\n", u.full_ref));
                }
            }
        }
        script.push_str("prepare\ncommit\n");

        self.git_with_stdin(
            &["update-ref", "--stdin", "-m", reflog_msg],
            script.as_bytes(),
        )?;
        Ok(())
    }

    pub fn list_branches_with_prefix(&self, prefix: &str) -> Result<Vec<String>> {
        let pattern = format!("refs/heads/{}/*", prefix.trim_end_matches('/'));
        let out =
            self.git_readonly_text(&["for-each-ref", "--format=%(refname:short)", &pattern])?;
        Ok(out
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect())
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

    /// Detect whether `origin` appears to be a fork (`upstream` exists with a different URL).
    pub fn looks_like_fork(&self) -> bool {
        let origin = self
            .git_readonly(&["remote", "get-url", "origin"])
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        let upstream = self
            .git_readonly(&["remote", "get-url", "upstream"])
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        match (origin, upstream) {
            (Some(o), Some(u)) => !o.is_empty() && !u.is_empty() && o != u,
            _ => false,
        }
    }
}

fn extract_left_ref(range: Option<&str>) -> Option<String> {
    let r = range?;
    if let Some((left, _)) = r.split_once("...") {
        Some(left.to_string())
    } else if let Some((left, _)) = r.split_once("..") {
        Some(left.to_string())
    } else {
        Some(r.to_string())
    }
}

fn matches_any_exclude(path: &str, excludes: &[String]) -> bool {
    let norm = path.replace('\\', "/");
    excludes.iter().any(|pat| {
        let p = pat.trim().replace('\\', "/");
        if p.is_empty() {
            return false;
        }
        if let Some(suffix) = p.strip_prefix('*') {
            norm.ends_with(suffix)
        } else if let Some(prefix) = p.strip_suffix('*') {
            norm.starts_with(prefix)
        } else {
            norm == p || norm.starts_with(&format!("{p}/")) || norm.ends_with(&format!("/{p}"))
        }
    })
}

fn run_git_text(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .current_dir(cwd)
        .env("GIT_OPTIONAL_LOCKS", "0")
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
