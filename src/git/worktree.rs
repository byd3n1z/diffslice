use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use tempfile::TempDir;

use crate::error::{DiffSliceError, Result};
use crate::git::GitRepo;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
// Only serialize changes to Git's shared worktree registry. Checkouts and
// verification commands run outside this lock, even with multiple workers.
static WORKTREE_REGISTRY: Mutex<()> = Mutex::new(());

pub fn install_ctrlc_handler() {
    let _ = ctrlc::set_handler(|| {
        INTERRUPTED.store(true, Ordering::SeqCst);
    });
}

pub fn check_interrupted() -> Result<()> {
    if INTERRUPTED.load(Ordering::SeqCst) {
        return Err(DiffSliceError::Environment(
            "interrupted by signal (Ctrl+C)".to_string(),
        ));
    }
    Ok(())
}

/// One isolated worktree per oracle invocation. A check may write arbitrary build
/// outputs, including tracked files. Never hand its filesystem to another check.
pub struct ScratchWorktree {
    repo: GitRepo,
    container: Option<TempDir>,
    pub path: PathBuf,
    pycache_dir: PathBuf,
    linked_dirs: BTreeSet<PathBuf>,
}

impl ScratchWorktree {
    pub fn create(repo: &GitRepo, base_commit: &str, link_paths: &[String]) -> Result<Self> {
        Self::checkout(repo, base_commit, None, link_paths)
    }

    pub fn checkout(
        repo: &GitRepo,
        base_commit: &str,
        tree: Option<&str>,
        link_paths: &[String],
    ) -> Result<Self> {
        let container = tempfile::Builder::new().prefix("diffslice-wt-").tempdir()?;
        // Git derives the registry entry from the last path component.
        let path = container.path().join(container.path().file_name().unwrap());
        let pycache_dir = container.path().join("pycache");
        std::fs::create_dir_all(&pycache_dir)?;
        let mut args = vec!["worktree", "add", "--detach", "--force"];
        if tree.is_some() {
            args.push("--no-checkout");
        }
        let dest = path.to_string_lossy();
        args.extend([&dest, base_commit]);
        {
            let _guard = WORKTREE_REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
            repo.git_stdout_text(&args)?;
        }
        let mut wt = Self {
            repo: repo.clone(),
            container: Some(container),
            path,
            pycache_dir,
            linked_dirs: BTreeSet::new(),
        };
        if let Some(tree) = tree {
            let output = Command::new("git")
                .current_dir(&wt.path)
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .args(["read-tree", "--reset", "-u", tree])
                .output()?;
            if !output.status.success() {
                return Err(DiffSliceError::Git(format!(
                    "cannot check out oracle tree {tree}"
                )));
            }
        }
        wt.ensure_links(link_paths)?;
        Ok(wt)
    }

    /// Directory outside the worktree root suitable for `PYTHONPYCACHEPREFIX`.
    pub fn pycache_dir(&self) -> &Path {
        &self.pycache_dir
    }

    /// Detect a Python virtualenv (respecting `$VIRTUAL_ENV`, `$UV_PROJECT_ENVIRONMENT`, and repo
    /// `.venv` / `venv` directories).
    pub fn root_venv_dir(&self) -> Option<PathBuf> {
        for env_key in ["VIRTUAL_ENV", "UV_PROJECT_ENVIRONMENT"] {
            if let Ok(val) = std::env::var(env_key) {
                let p = PathBuf::from(val.trim());
                if p.is_dir() {
                    return Some(p);
                }
            }
        }
        for candidate in [".venv", "venv"] {
            let p = self.repo.root.join(candidate);
            if p.is_dir() {
                return Some(p);
            }
        }
        None
    }

    fn ensure_links(&mut self, extra: &[String]) -> Result<()> {
        let mut candidates = discover_node_modules_rel_paths(&self.repo.root);
        for rel in extra {
            let path = PathBuf::from(rel);
            if !path
                .components()
                .any(|c| matches!(c, std::path::Component::Normal(_)))
                || path.components().any(|part| {
                    !matches!(
                        part,
                        std::path::Component::Normal(_) | std::path::Component::CurDir
                    )
                })
            {
                return Err(DiffSliceError::Config(
                    "link_paths must be relative, nonempty repository paths".into(),
                ));
            }
            candidates.push(path);
        }
        let root = self.path.canonicalize()?;
        for rel in candidates {
            let src = self.repo.root.join(&rel);
            let dst = self.path.join(&rel);
            if !src.is_dir() || dst.symlink_metadata().is_ok() {
                continue;
            }
            let Some(parent) = dst.parent().filter(|p| p.is_dir()) else {
                continue;
            };
            if !parent.canonicalize()?.starts_with(&root) {
                return Err(DiffSliceError::Environment(
                    "scratch link parent outside worktree".into(),
                ));
            }
            create_dir_link(&src, &dst)?;
            self.linked_dirs.insert(dst);
        }
        Ok(())
    }

    pub fn cleanup(mut self) -> Result<()> {
        self.cleanup_inner()
    }

    fn cleanup_inner(&mut self) -> Result<()> {
        let Some(container) = self.container.take() else {
            return Ok(());
        };
        // Quarantine before unlinking. Neither an error nor Drop can inadvertently
        // traverse links that could not be removed.
        let retained = container.keep();
        self.linked_dirs
            .retain(|path| !remove_dir_link_checked(path));
        if !self.linked_dirs.is_empty() {
            return Err(DiffSliceError::Environment(format!(
                "could not detach linked directories; retained {} for manual inspection. Detach links before removing the scratch worktree",
                retained.display()
            )));
        }
        let path = self.path.to_string_lossy();
        {
            let _guard = WORKTREE_REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
            self.repo
                .git_stdout_text(&["worktree", "remove", "--force", &path])
                .map_err(|err| {
                    DiffSliceError::Environment(format!(
                        "scratch worktree removal failed: {err}; inspect links in {} then run git worktree remove on {}",
                        retained.display(), path
                    ))
                })?;
        }
        std::fs::remove_dir_all(&retained).map_err(|err| {
            DiffSliceError::Environment(format!(
                "cannot remove scratch container {}: {err}",
                retained.display()
            ))
        })?;
        Ok(())
    }
}

impl Drop for ScratchWorktree {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup_inner() {
            eprintln!("warning: {error}");
        }
    }
}

/// Discover root and workspace `node_modules` directories up to 3 levels deep without descending
/// into `node_modules`, `.git`, `target`, or `.venv`.
fn discover_node_modules_rel_paths(repo_root: &Path) -> Vec<PathBuf> {
    let mut found = BTreeSet::new();
    walk_for_node_modules(repo_root, repo_root, 0, 3, &mut found);
    found.into_iter().collect()
}

fn walk_for_node_modules(
    repo_root: &Path,
    dir: &Path,
    depth: usize,
    max_depth: usize,
    out: &mut BTreeSet<PathBuf>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let path = entry.path();
        if name_str == "node_modules" && path.is_dir() {
            if let Ok(rel) = path.strip_prefix(repo_root) {
                out.insert(rel.to_path_buf());
            }
            continue;
        }
        if depth < max_depth
            && !matches!(
                name_str.as_ref(),
                ".git" | "target" | ".venv" | "venv" | "dist" | "build" | ".next" | ".turbo"
            )
            && path.is_dir()
            && !std::fs::symlink_metadata(&path)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
        {
            walk_for_node_modules(repo_root, &path, depth + 1, max_depth, out);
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

fn remove_dir_link_checked(link: &Path) -> bool {
    let missing = || {
        link.symlink_metadata()
            .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
    };
    if missing() {
        return true;
    }
    #[cfg(windows)]
    // junction::delete only removes the reparse point. Remove the remaining
    // empty directory non-recursively. A replacement with content is retained.
    let removed = junction::get_target(link).is_ok()
        && junction::delete(link).is_ok()
        && (missing() || std::fs::remove_dir(link).is_ok());
    #[cfg(unix)]
    let removed = link.is_symlink() && std::fs::remove_file(link).is_ok();
    removed && missing()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_unlink_and_failed_git_remove_both_disable_automatic_cleanup() {
        let parent = TempDir::new().unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(parent.path())
                .status()
                .unwrap()
                .success()
        );
        let repo = GitRepo::discover(parent.path()).unwrap();
        let source = parent.path().join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("sentinel"), "original").unwrap();
        for unlink_failure in [true, false] {
            let container = TempDir::new_in(parent.path()).unwrap();
            // Unregistered worktree simulates git remove failure. A real directory
            // in place of a tracked link simulates unlink failure without OS mocks.
            let path = container.path().join("worktree");
            let link = path.join("link");
            std::fs::create_dir_all(&link).unwrap();
            std::fs::write(link.join("sentinel"), "retained").unwrap();
            let mut wt = ScratchWorktree {
                repo: repo.clone(),
                container: Some(container),
                path,
                pycache_dir: PathBuf::new(),
                linked_dirs: if unlink_failure {
                    BTreeSet::from([link.clone()])
                } else {
                    BTreeSet::new()
                },
            };
            let error = wt.cleanup_inner().unwrap_err().to_string();
            assert!(
                error.contains(if unlink_failure {
                    "detach linked"
                } else {
                    "worktree removal failed"
                }),
                "{error}"
            );
            assert_eq!(wt.linked_dirs.contains(&link), unlink_failure);
            assert!(wt.container.is_none());
            drop(wt);
            assert_eq!(
                std::fs::read_to_string(link.join("sentinel")).unwrap(),
                "retained"
            );
            assert_eq!(
                std::fs::read_to_string(source.join("sentinel")).unwrap(),
                "original"
            );
        }
    }
}
