use std::collections::HashMap;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;

use crate::error::{DiffSliceError, Result};

/// Git object kind returned by `git cat-file --batch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitObjectKind {
    Blob,
    Tree,
    Commit,
    Tag,
    Other,
}

struct CatFileChild {
    child: Child,
    stdin: Option<BufWriter<ChildStdin>>,
    stdout: BufReader<ChildStdout>,
}

impl CatFileChild {
    fn spawn(repo_root: &Path) -> Result<Self> {
        let mut child = Command::new("git")
            .current_dir(repo_root)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .arg("-c")
            .arg("core.quotepath=false")
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                DiffSliceError::Git(format!("failed to spawn git cat-file --batch: {e}"))
            })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| DiffSliceError::Git("cat-file --batch missing stdin pipe".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| DiffSliceError::Git("cat-file --batch missing stdout pipe".into()))?;

        Ok(Self {
            child,
            stdin: Some(BufWriter::new(stdin)),
            stdout: BufReader::new(stdout),
        })
    }

    fn query(&mut self, object_spec: &str) -> Result<Option<(GitObjectKind, Vec<u8>)>> {
        // Object specs must not contain newlines in `--batch` line-delimited mode.
        if object_spec.contains('\n') || object_spec.contains('\r') {
            return Ok(None);
        }
        let Some(ref mut writer) = self.stdin else {
            return Err(DiffSliceError::Git("cat-file --batch stdin closed".into()));
        };
        writer.write_all(object_spec.as_bytes())?;
        writer.write_all(b"\n")?;
        writer.flush()?;

        let mut header = String::new();
        let n = self.stdout.read_line(&mut header)?;
        if n == 0 {
            return Err(DiffSliceError::Git(
                "cat-file --batch closed stdout unexpectedly".into(),
            ));
        }

        let trimmed = header.trim_end_matches(['\r', '\n']);
        if trimmed.ends_with(" missing")
            || trimmed.ends_with(" ambiguous")
            || trimmed.ends_with(" excluded")
        {
            return Ok(None);
        }

        // Standard header format: `<sha> <type> <size>`
        let mut parts = trimmed.split_whitespace();
        let _sha = parts.next();
        let kind_str = parts.next().unwrap_or("");
        let size_str = parts.next().unwrap_or("0");
        let size: usize = size_str.parse().map_err(|e| {
            DiffSliceError::Git(format!("invalid cat-file --batch header `{trimmed}`: {e}"))
        })?;

        let kind = match kind_str {
            "blob" => GitObjectKind::Blob,
            "tree" => GitObjectKind::Tree,
            "commit" => GitObjectKind::Commit,
            "tag" => GitObjectKind::Tag,
            _ => GitObjectKind::Other,
        };

        let mut buf = vec![0u8; size];
        self.stdout.read_exact(&mut buf)?;
        // Consume the single trailing LF emitted after every object payload by `--batch`.
        let mut trail = [0u8; 1];
        self.stdout.read_exact(&mut trail)?;

        Ok(Some((kind, buf)))
    }
}

impl Drop for CatFileChild {
    fn drop(&mut self) {
        // Close stdin first so `git cat-file --batch` receives EOF and exits cleanly.
        let _ = self.stdin.take();
        let _ = self.child.wait();
    }
}

/// Content fingerprint used to deduplicate identical blobs written across slice trees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlobKey {
    len: usize,
    fnv1a: u64,
    djb2: u64,
    head: u64,
    tail: u64,
}

impl BlobKey {
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut fnv: u64 = 0xcbf29ce484222325;
        let mut djb: u64 = 5381;
        for &b in bytes {
            fnv ^= u64::from(b);
            fnv = fnv.wrapping_mul(0x100000001b3);
            djb = djb.wrapping_mul(33).wrapping_add(u64::from(b));
        }
        let mut head = 0u64;
        for &b in bytes.iter().take(8) {
            head = (head << 8) | u64::from(b);
        }
        let mut tail = 0u64;
        for &b in bytes.iter().rev().take(8) {
            tail = (tail << 8) | u64::from(b);
        }
        Self {
            len: bytes.len(),
            fnv1a: fnv,
            djb2: djb,
            head,
            tail,
        }
    }
}

/// Shared persistent Git plumbing session holding:
/// 1. A lazy, long-lived `git cat-file --batch` pipe (reads hundreds of blobs in milliseconds).
/// 2. A content-addressed blob SHA cache preventing redundant `git hash-object -w` spawns across
///    slices (especially for unchanged/full-target blobs already in Git's ODB).
pub struct GitBatchSession {
    repo_root: PathBuf,
    cat_file: Mutex<Option<CatFileChild>>,
    known_blobs: Mutex<HashMap<BlobKey, String>>,
}

impl std::fmt::Debug for GitBatchSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitBatchSession")
            .field("repo_root", &self.repo_root)
            .finish()
    }
}

impl GitBatchSession {
    pub fn new(repo_root: PathBuf) -> Self {
        Self {
            repo_root,
            cat_file: Mutex::new(None),
            known_blobs: Mutex::new(HashMap::new()),
        }
    }

    /// Query any Git object spec (e.g. `<blob_sha>` or `<tree_sha>:<rel_path>`) over the
    /// persistent `git cat-file --batch` pipe, automatically respawning once if broken.
    pub fn read_object(&self, spec: &str) -> Result<Option<(GitObjectKind, Vec<u8>)>> {
        let mut guard = self
            .cat_file
            .lock()
            .map_err(|_| DiffSliceError::Git("cat-file batch mutex poisoned".into()))?;

        if guard.is_none() {
            *guard = Some(CatFileChild::spawn(&self.repo_root)?);
        }
        if let Some(proc) = guard.as_mut() {
            match proc.query(spec) {
                Ok(res) => return Ok(res),
                Err(_) => {
                    // Respawn once on transient broken pipe.
                    *guard = Some(CatFileChild::spawn(&self.repo_root)?);
                }
            }
        }
        guard.as_mut().expect("respawned cat-file").query(spec)
    }

    pub fn read_blob(&self, spec: &str) -> Result<Option<Vec<u8>>> {
        match self.read_object(spec)? {
            Some((GitObjectKind::Blob, bytes)) => Ok(Some(bytes)),
            _ => Ok(None),
        }
    }

    /// Record an already-persisted blob SHA (e.g. `fd.old_sha` / `fd.new_sha` from `diff-tree`)
    /// so `write_prefix_tree` reuses it directly with 0 `git hash-object` calls!
    pub fn remember_blob_sha(&self, bytes: &[u8], sha: &str) {
        if sha.len() == 40
            && !sha.bytes().all(|b| b == b'0')
            && let Ok(mut map) = self.known_blobs.lock()
        {
            map.insert(BlobKey::from_bytes(bytes), sha.to_string());
        }
    }

    pub fn lookup_blob_sha(&self, bytes: &[u8]) -> Option<String> {
        self.known_blobs
            .lock()
            .ok()
            .and_then(|map| map.get(&BlobKey::from_bytes(bytes)).cloned())
    }
}
