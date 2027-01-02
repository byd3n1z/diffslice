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
    /// Snapshot before --exclude. All subsequent synthesis uses target_tree.
    #[serde(default)]
    pub raw_target_tree: String,
    pub target_tree: String,
    #[serde(default)]
    pub object_format: String,
    #[serde(default)]
    pub excludes: Vec<String>,
    #[serde(default)]
    pub excluded_paths: Vec<String>,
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
    pub object_format: String,
}

impl GitRepo {
    pub fn discover(start: &Path) -> Result<Self> {
        // Resolve both absolute paths from the same starting directory, including
        // linked worktrees. Reject ambiguous lines instead of trimming path bytes.
        let metadata = run_git_text(
            start,
            &[
                "rev-parse",
                "--show-toplevel",
                "--absolute-git-dir",
                "--show-object-format",
            ],
        )?;
        let mut lines = metadata.lines();
        let (Some(top), Some(dir), Some(format), None) =
            (lines.next(), lines.next(), lines.next(), lines.next())
        else {
            return Err(DiffSliceError::Git(
                "ambiguous repository paths or missing object format".into(),
            ));
        };
        let root = PathBuf::from(top);
        let git_dir = PathBuf::from(dir);
        if !matches!(format, "sha1" | "sha256") {
            return Err(DiffSliceError::Git(format!(
                "unsupported Git object format: {format}"
            )));
        }
        let batch = Arc::new(GitBatchSession::new(root.clone()));
        Ok(Self {
            root,
            git_dir,
            batch,
            object_format: format.to_string(),
        })
    }

    pub fn null_oid(&self) -> &'static str {
        if self.object_format == "sha256" {
            "0000000000000000000000000000000000000000000000000000000000000000"
        } else {
            "0000000000000000000000000000000000000000"
        }
    }

    /// Exactly one full object name in the storage format of this repository.
    pub fn is_oid(&self, oid: &str) -> bool {
        oid.len() == self.null_oid().len()
            && oid != self.null_oid()
            && oid.bytes().all(|b| b.is_ascii_hexdigit())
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
            .git_readonly_text(&["rev-parse", "--verify", "--end-of-options", rev])?
            .trim()
            .to_string())
    }

    pub fn ref_sha(&self, full_ref: &str) -> Option<String> {
        self.git_readonly(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            full_ref,
        ])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
    }

    pub fn rev_exists(&self, rev: &str) -> bool {
        self.git_readonly(&["rev-parse", "--verify", "--quiet", "--end-of-options", rev])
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
        let out = self.git_readonly(&["merge-base", "--", base_ref, head_ref])?;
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

        validate_excludes(opts.excludes)?;
        let local = opts.staged || opts.uncommitted;
        let (base_label, target_label) = if local {
            (
                extract_left_ref(opts.range).unwrap_or_else(|| "HEAD".into()),
                if opts.staged { "INDEX" } else { "WORKTREE" }.to_owned(),
            )
        } else if let Some(spec) = opts.range {
            let (left, right) = spec
                .split_once("...")
                .or_else(|| spec.split_once(".."))
                .unwrap_or((spec, ""));
            (
                left.to_owned(),
                if right.is_empty() { "HEAD" } else { right }.to_owned(),
            )
        } else {
            (self.default_base_ref()?, "HEAD".into())
        };
        // Resolve the selected head once so the merge base and target cannot
        // silently refer to two revisions when a branch moves during planning.
        let head = if local { "HEAD" } else { &target_label };
        let head_commit = self.rev_parse(&format!("{head}^{{commit}}"))?;
        let base_commit = if local && base_label == "HEAD" {
            head_commit.clone()
        } else {
            self.compute_merge_base(&base_label, &head_commit)?
        };
        let (base_tree, raw_target_tree) = if local {
            (
                self.rev_parse(&format!("{base_commit}^{{tree}}"))?,
                self.snapshot_local(opts.staged, opts.no_untracked)?,
            )
        } else {
            // Both commit IDs were pinned above. A missing revision must not
            // shift the other tree into the wrong slot.
            let output = self.git_readonly_text(&[
                "rev-parse",
                "--revs-only",
                "--end-of-options",
                &format!("{base_commit}^{{tree}}"),
                &format!("{head_commit}^{{tree}}"),
            ])?;
            let mut trees = output.lines();
            match (trees.next(), trees.next(), trees.next()) {
                (Some(a), Some(b), None) if self.is_oid(a) && self.is_oid(b) => {
                    (a.to_owned(), b.to_owned())
                }
                _ => {
                    return Err(DiffSliceError::Git(
                        "cannot resolve both range trees".into(),
                    ));
                }
            }
        };
        let dirty_warning = if !local && self.is_dirty()? {
            Some("Working tree has uncommitted changes that are NOT included in this range. Pass `--uncommitted` or `--staged` to include them.".into())
        } else {
            None
        };
        let (target_tree, excluded_paths) =
            self.apply_tree_excludes(&base_tree, &raw_target_tree, opts.excludes)?;
        let untracked_included = if opts.uncommitted && !opts.no_untracked {
            self.list_untracked_files()?
                .into_iter()
                .filter(|p| excluded_paths.binary_search(p).is_err())
                .collect()
        } else {
            Vec::new()
        };
        Ok(ResolvedRange {
            base_commit,
            base_tree,
            target_commit: (!local).then_some(head_commit),
            raw_target_tree,
            target_tree,
            object_format: self.object_format.clone(),
            excludes: opts.excludes.to_vec(),
            excluded_paths,
            base_label,
            target_label,
            is_uncommitted: opts.uncommitted,
            is_staged: opts.staged,
            dirty_warning,
            untracked_included,
        })
    }

    /// Keep the public snapshot entry point consistent with resolve_range.
    pub fn snapshot_working_tree(
        &self,
        base_tree: &str,
        no_untracked: bool,
        excludes: &[String],
    ) -> Result<(String, Vec<String>)> {
        validate_excludes(excludes)?;
        let raw = self.snapshot_local(false, no_untracked)?;
        let (tree, removed) = self.apply_tree_excludes(base_tree, &raw, excludes)?;
        let untracked = if no_untracked {
            Vec::new()
        } else {
            self.list_untracked_files()?
                .into_iter()
                .filter(|p| removed.binary_search(p).is_err())
                .collect()
        };
        Ok((tree, untracked))
    }

    /// Copy the actual index, including staged additions and deletions. Even
    /// write-tree may refresh its cache, so run it only on this private copy.
    fn snapshot_local(&self, staged: bool, no_untracked: bool) -> Result<String> {
        let index = self.git_readonly_text(&[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "index",
        ])?;
        let index = Path::new(index.trim_end_matches(['\r', '\n']));
        let tmp = self.temp_index_path("snapshot");
        std::fs::create_dir_all(tmp.parent().expect("temp index parent"))?;
        let path = tmp.to_string_lossy();
        let env = [("GIT_INDEX_FILE", path.as_ref())];
        let result = (|| {
            if index.try_exists()? {
                // Git compares each entry's mtime with the index timestamp to
                // decide whether a same-size write needs a content check.
                // A newer copy can silently hide a racy edit. Read both the
                // timestamp and bytes from the same open index generation.
                let mut original = std::fs::File::open(index)?;
                let modified = original.metadata()?.modified()?;
                let mut private = std::fs::File::create_new(&tmp)?;
                std::io::copy(&mut original, &mut private)?;
                private.set_modified(modified)?;
            }
            if !self
                .git_with_env_and_stdin(&["ls-files", "-u", "-z"], &env, &[])?
                .is_empty()
            {
                return Err(DiffSliceError::Git(
                    "index contains unresolved conflicts".into(),
                ));
            }
            if !staged {
                let mode = if no_untracked { "-u" } else { "-A" };
                self.git_with_env_and_stdin(&["add", mode], &env, &[])?;
            }
            let tree = self.git_with_env_and_stdin(&["write-tree"], &env, &[])?;
            Ok(String::from_utf8_lossy(&tree).trim().to_owned())
        })();
        let _ = std::fs::remove_file(&tmp);
        result
    }

    /// Restore omitted paths from the base as a single literal, NUL-delimited
    /// pathspec. A rename is one change: matching either side excludes both.
    pub fn apply_tree_excludes(
        &self,
        base_tree: &str,
        target_tree: &str,
        excludes: &[String],
    ) -> Result<(String, Vec<String>)> {
        if !self.is_oid(base_tree) || !self.is_oid(target_tree) {
            return Err(DiffSliceError::Config(
                "invalid tree ID for repository object format".into(),
            ));
        }
        validate_excludes(excludes)?;
        if excludes.is_empty() {
            return Ok((target_tree.to_owned(), Vec::new()));
        }
        let raw = self.git_readonly_bytes(&[
            "diff-tree",
            "-r",
            "-M",
            "--raw",
            "-z",
            "--no-abbrev",
            base_tree,
            target_tree,
        ])?;
        let mut excluded = BTreeSet::new();
        for entry in diff::parse_raw_diff_tree_z(&raw)? {
            let renamed = match entry.status {
                diff::FileStatus::Renamed { old_path } => Some(old_path),
                _ => None,
            };
            if matches_any_exclude(&entry.path, excludes)
                || renamed
                    .as_ref()
                    .is_some_and(|p| matches_any_exclude(p, excludes))
            {
                excluded.insert(entry.path);
                excluded.extend(renamed);
            }
        }
        if excluded.is_empty() {
            return Ok((target_tree.to_owned(), Vec::new()));
        }

        let tmp = self.temp_index_path("exclude");
        std::fs::create_dir_all(tmp.parent().expect("temp index parent"))?;
        let path = tmp.to_string_lossy();
        let env = [("GIT_INDEX_FILE", path.as_ref())];
        let result = (|| {
            self.git_with_env_and_stdin(&["read-tree", target_tree], &env, &[])?;
            let mut pathspec = Vec::new();
            for p in &excluded {
                pathspec.extend_from_slice(p.as_bytes());
                pathspec.push(0);
            }
            self.git_with_env_and_stdin(
                &[
                    "--literal-pathspecs",
                    "restore",
                    "--staged",
                    "--source",
                    base_tree,
                    "--pathspec-from-file=-",
                    "--pathspec-file-nul",
                ],
                &env,
                &pathspec,
            )?;
            let tree = self.git_with_env_and_stdin(&["write-tree"], &env, &[])?;
            Ok((
                String::from_utf8_lossy(&tree).trim().to_owned(),
                excluded.into_iter().collect(),
            ))
        })();
        let _ = std::fs::remove_file(&tmp);
        result
    }

    pub fn read_blob_by_sha(&self, sha: &str) -> Result<Vec<u8>> {
        if let Some(bytes) = self.batch.read_blob(sha)? {
            return Ok(bytes);
        }
        self.git_readonly_bytes(&["cat-file", "blob", sha])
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
        self.apply_ref_updates_verified(updates, &std::collections::BTreeMap::new(), reflog_msg)
    }

    /// Lock unchanged branches in the same transaction as changed tips and
    /// DiffSlice metadata, so a concurrent writer cannot invalidate the stack.
    pub fn apply_ref_updates_verified(
        &self,
        updates: &[RefUpdate],
        verify: &std::collections::BTreeMap<String, String>,
        reflog_msg: &str,
    ) -> Result<()> {
        if updates.is_empty() && verify.is_empty() {
            return Ok(());
        }
        let valid_ref = |name: &str| {
            (name.starts_with("refs/heads/") || name.starts_with("refs/diffslice/"))
                && !name
                    .bytes()
                    .any(|c| c.is_ascii_control() || c.is_ascii_whitespace())
        };
        let mut script = String::from("start\n");
        for (name, tip) in verify {
            if !valid_ref(name) || !self.is_oid(tip) {
                return Err(DiffSliceError::Git(
                    "invalid reference or expected tip".into(),
                ));
            }
            script.push_str(&format!("option no-deref\nverify {name} {tip}\n"));
        }
        for u in updates {
            if !valid_ref(&u.full_ref)
                || u.new_sha
                    .iter()
                    .chain(&u.old_sha)
                    .any(|oid| !self.is_oid(oid))
            {
                return Err(DiffSliceError::Git(
                    "invalid ref or mismatched object format".into(),
                ));
            }
            script.push_str("option no-deref\n");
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
                    return Err(DiffSliceError::Git(format!(
                        "refusing to delete {} without an expected old object ID",
                        u.full_ref
                    )));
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

fn validate_excludes(excludes: &[String]) -> Result<()> {
    for pat in excludes {
        let p = pat.trim().replace('\\', "/");
        let stars = p.matches('*').count();
        let simple = stars == 0 || (stars == 1 && (p.starts_with('*') || p.ends_with('*')));
        let directory = stars == 2 && p.ends_with("/**");
        if p.trim_matches('/').is_empty()
            || p.contains(['?', '[', ']', '{', '}', '\0'])
            || !(simple || directory)
        {
            return Err(DiffSliceError::Config(format!(
                "unsupported --exclude pattern {pat:?}; use a path, *.suffix, prefix*, or dir/**"
            )));
        }
    }
    Ok(())
}

fn matches_any_exclude(path: &str, excludes: &[String]) -> bool {
    let norm = path.replace('\\', "/");
    excludes.iter().any(|pat| {
        let p = pat.trim().replace('\\', "/");
        let anchored = p.starts_with('/') || p.starts_with("./");
        let p = p.trim_start_matches("./").trim_matches('/');
        if let Some(dir) = p.strip_suffix("/**") {
            return norm == dir || norm.starts_with(&format!("{dir}/"));
        }
        if let Some(suffix) = p.strip_prefix('*') {
            norm.ends_with(suffix)
        } else if let Some(prefix) = p.strip_suffix('*') {
            norm.starts_with(prefix)
        } else {
            norm == p
                || norm.starts_with(&format!("{p}/"))
                || (!anchored && norm.ends_with(&format!("/{p}")))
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
