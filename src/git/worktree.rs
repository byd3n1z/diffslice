use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use crate::error::{DiffSliceError, Result};
use crate::git::GitRepo;
use crate::git::synth::{FileSnapshot, PrefixState};

/// Reusable ephemeral Git worktree for fast incremental compiler-oracle verification.
///
/// Key safety properties:
/// - Links `node_modules` using NTFS junctions on Windows (no admin/Developer Mode required)
///   and symlinks on Unix.
/// - Never symlinks Python `.venv` (avoids corrupting `pyvenv.cfg`); instead exposes the root
///   `.venv` path for `VIRTUAL_ENV` / `--python` injection.
/// - Always unlinks junctions/symlinks BEFORE removing the worktree directory on `Drop`.
pub struct ScratchWorktree {
    repo: GitRepo,
    pub path: PathBuf,
    linked_dirs: Vec<PathBuf>,
    base_bytes: HashMap<String, Option<Vec<u8>>>,
    current_overlay: BTreeMap<String, FileSnapshot>,
}

impl ScratchWorktree {
    pub fn create(repo: &GitRepo, base_commit: &str) -> Result<Self> {
        let base_dir = repo.git_dir.join("diffslice");
        std::fs::create_dir_all(&base_dir)?;

        // Clean any stale worktree left behind by a previously killed run.
        let wt_path = base_dir.join("worktree");
        cleanup_existing_worktree(repo, &wt_path);

        let wt_str = wt_path.to_string_lossy().to_string();
        repo.git_stdout_text(&[
            "worktree",
            "add",
            "--detach",
            "--force",
            &wt_str,
            base_commit,
        ])?;

        let mut linked_dirs = Vec::new();
        link_node_modules(&repo.root, &wt_path, &mut linked_dirs);

        Ok(Self {
            repo: repo.clone(),
            path: wt_path,
            linked_dirs,
            base_bytes: HashMap::new(),
            current_overlay: BTreeMap::new(),
        })
    }

    /// Detect a Python virtualenv in the main repository root (if any).
    pub fn root_venv_dir(&self) -> Option<PathBuf> {
        for candidate in [".venv", "venv"] {
            let p = self.repo.root.join(candidate);
            if p.is_dir() {
                return Some(p);
            }
        }
        None
    }

    /// Incrementally materialize `state` onto the scratch worktree, touching only files that
    /// changed relative to the previously materialized slice.
    pub fn materialize(&mut self, state: &PrefixState) -> Result<()> {
        // 1. Revert any paths that were overlaid previously but are no longer in `state`.
        let prev_keys: Vec<String> = self.current_overlay.keys().cloned().collect();
        for rel_path in prev_keys {
            if !state.files.contains_key(&rel_path) {
                self.restore_base_file(&rel_path)?;
                self.current_overlay.remove(&rel_path);
            }
        }

        // 2. Apply paths that are new or changed in `state`.
        for (rel_path, snapshot) in &state.files {
            if self.current_overlay.get(rel_path) == Some(snapshot) {
                continue;
            }
            self.snapshot_base_if_needed(rel_path)?;
            let abs = self.path.join(rel_path);
            match snapshot {
                FileSnapshot::Present { bytes, .. } => {
                    if let Some(parent) = abs.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(&abs, bytes)?;
                }
                FileSnapshot::Deleted => {
                    if abs.exists() {
                        std::fs::remove_file(&abs)?;
                    }
                }
            }
            self.current_overlay
                .insert(rel_path.clone(), snapshot.clone());
        }

        Ok(())
    }

    fn snapshot_base_if_needed(&mut self, rel_path: &str) -> Result<()> {
        if self.base_bytes.contains_key(rel_path) {
            return Ok(());
        }
        let abs = self.path.join(rel_path);
        let original = if abs.is_file() {
            Some(std::fs::read(&abs)?)
        } else {
            None
        };
        self.base_bytes.insert(rel_path.to_string(), original);
        Ok(())
    }

    fn restore_base_file(&self, rel_path: &str) -> Result<()> {
        let abs = self.path.join(rel_path);
        match self.base_bytes.get(rel_path) {
            Some(Some(bytes)) => {
                if let Some(parent) = abs.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&abs, bytes)?;
            }
            Some(None) | None => {
                if abs.exists() {
                    std::fs::remove_file(&abs)?;
                }
            }
        }
        Ok(())
    }

    pub fn cleanup(mut self) -> Result<()> {
        self.cleanup_inner();
        Ok(())
    }

    fn cleanup_inner(&mut self) {
        // CRITICAL: Always remove directory links/junctions BEFORE deleting the worktree!
        for link in self.linked_dirs.drain(..) {
            remove_dir_link(&link);
        }
        cleanup_existing_worktree(&self.repo, &self.path);
    }
}

impl Drop for ScratchWorktree {
    fn drop(&mut self) {
        self.cleanup_inner();
    }
}

fn link_node_modules(repo_root: &Path, wt_root: &Path, linked_dirs: &mut Vec<PathBuf>) {
    let root_nm = repo_root.join("node_modules");
    let wt_nm = wt_root.join("node_modules");
    if root_nm.is_dir() && !wt_nm.exists() && create_dir_link(&root_nm, &wt_nm).is_ok() {
        linked_dirs.push(wt_nm);
    }

    // Also link common monorepo package node_modules directories if present.
    for container in ["packages", "apps"] {
        let dir = repo_root.join(container);
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let pkg_nm = entry.path().join("node_modules");
                if pkg_nm.is_dir()
                    && let Ok(rel) = pkg_nm.strip_prefix(repo_root)
                {
                    let target = wt_root.join(rel);
                    if !target.exists()
                        && target.parent().is_some_and(|p| p.exists())
                        && create_dir_link(&pkg_nm, &target).is_ok()
                    {
                        linked_dirs.push(target);
                    }
                }
            }
        }
    }
}

#[cfg(windows)]
fn create_dir_link(original: &Path, link: &Path) -> Result<()> {
    junction::create(original, link).map_err(|e| {
        DiffSliceError::Environment(format!(
            "failed to create NTFS junction {} -> {}: {e}",
            link.display(),
            original.display()
        ))
    })
}

#[cfg(unix)]
fn create_dir_link(original: &Path, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(original, link).map_err(DiffSliceError::Io)
}

#[cfg(windows)]
fn remove_dir_link(link: &Path) {
    if junction::exists(link).unwrap_or(false) {
        let _ = junction::delete(link);
    }
    if link.exists() {
        let _ = std::fs::remove_dir(link);
    }
}

#[cfg(unix)]
fn remove_dir_link(link: &Path) {
    let _ = std::fs::remove_file(link);
}

fn cleanup_existing_worktree(repo: &GitRepo, wt_path: &Path) {
    if wt_path.exists() {
        // Safely unlink any lingering root/package node_modules links before worktree removal.
        remove_dir_link(&wt_path.join("node_modules"));
        for container in ["packages", "apps"] {
            let dir = wt_path.join(container);
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    remove_dir_link(&entry.path().join("node_modules"));
                }
            }
        }

        let wt_str = wt_path.to_string_lossy().to_string();
        let _ = repo.git(&["worktree", "remove", "--force", &wt_str]);
        if wt_path.exists() {
            let _ = std::fs::remove_dir_all(wt_path);
        }
    }
    let _ = repo.git(&["worktree", "prune"]);
}
