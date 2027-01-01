//! Read-only view of one resolved tree. The private metadata mirror lets path-based
//! manifest readers work without checking out branches, following links, or copying sources.
use crate::error::{DiffSliceError, Result};
use crate::git::GitRepo;
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Component, Path};
use tempfile::TempDir;

pub struct TreeView {
    dir: TempDir,
    pub paths: HashSet<String>,
}

/// Guard joins from workspace patterns and go.work as well as raw Git paths.
pub(crate) fn safe_relative(name: &str) -> bool {
    !name.contains([':', '\\'])
        && (!cfg!(windows)
            || name
                .split('/')
                .all(|component| component == "." || !component.ends_with([' ', '.'])))
        && Path::new(name)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

impl TreeView {
    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    pub(crate) fn empty() -> Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("diffslice-meta-")
            .tempdir()?;
        Ok(Self {
            dir,
            paths: HashSet::new(),
        })
    }

    pub fn open(repo: &GitRepo, tree: &str) -> Result<Self> {
        let Self { dir, mut paths } = Self::empty()?;
        let list = repo.git_readonly_bytes(&["ls-tree", "-rz", "--full-tree", tree])?;
        let mut blobs: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
        for entry in list.split(|b| *b == 0).filter(|x| !x.is_empty()) {
            let Some((meta, path)) = std::str::from_utf8(entry)
                .ok()
                .and_then(|s| s.split_once('\t'))
            else {
                continue;
            };
            if !meta.starts_with("100") || !safe_relative(path) {
                continue;
            }
            let name = path.rsplit('/').next().unwrap_or(path);
            let marker = matches!(name, "gradlew" | "gradlew.bat" | "mvnw" | "mvnw.cmd");
            let metadata = matches!(
                name,
                "package.json"
                    | "Cargo.toml"
                    | "pnpm-workspace.yaml"
                    | "go.work"
                    | "go.mod"
                    | "pyproject.toml"
                    | "CODEOWNERS"
                    | "pom.xml"
                    | "build.gradle"
                    | "build.gradle.kts"
                    | "settings.gradle"
                    | "settings.gradle.kts"
                    | "jsconfig.json"
                    | "pyrightconfig.json"
                    | "mypy.ini"
                    | "ruff.toml"
                    | ".ruff.toml"
            ) || (name.starts_with("tsconfig") && name.ends_with(".json"))
                || name.ends_with(".csproj")
                || name.ends_with(".sln");
            if marker || metadata {
                let oid = meta
                    .split_ascii_whitespace()
                    .nth(2)
                    .ok_or_else(|| DiffSliceError::Git("invalid tree entry".into()))?;
                let dest = dir.path().join(path);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                // Never overwrite an existing mirror entry (e.g. case aliases on Windows).
                // Wrapper markers are intentionally empty and are never executed.
                let mut output = std::fs::File::create_new(dest)?;
                if !marker {
                    use std::collections::btree_map::Entry;
                    let bytes = match blobs.entry(oid) {
                        Entry::Vacant(v) => v.insert(repo.read_blob_by_sha(oid)?),
                        Entry::Occupied(o) => o.into_mut(),
                    };
                    output.write_all(bytes)?;
                }
            }
            paths.insert(path.to_owned());
        }
        Ok(Self { dir, paths })
    }
}
