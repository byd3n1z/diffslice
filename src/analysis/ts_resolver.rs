use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};

use oxc_resolver::{
    FileMetadata, FileSystem, ResolveError, ResolveOptions, ResolverGeneric, TsconfigDiscovery,
};

use crate::analysis::workspace::WorkspaceMap;
use crate::git::GitRepo;
use crate::git::batch::GitObjectKind;

#[derive(Debug, Clone)]
enum CachedGitEntry {
    Missing,
    Dir,
    File(Vec<u8>),
}

/// Virtual filesystem overlay backed by a specific Git tree (`base_tree` or `target_tree`) +
/// in-memory `FileDiff` blobs, strictly restricting host-disk fallback to `node_modules/` and
/// configured `link_paths` so unchecked-out branch resolution never leaks dirty working-tree files.
pub struct GitOverlayFs {
    repo_root: PathBuf,
    repo: Option<GitRepo>,
    tree_sha: Option<String>,
    /// Exact repo-relative POSIX path -> `Some(bytes)` (present in overlay) or `None` (deleted).
    overlays: HashMap<String, Option<Vec<u8>>>,
    /// Directories guaranteed to exist in the virtual overlay.
    virtual_dirs: HashSet<String>,
    /// Extra gitignored codegen/dependency paths allowed to read from host disk.
    link_paths: Vec<String>,
    /// Lazy cache backed by the repo's persistent `git cat-file --batch` session.
    git_cache: Arc<RwLock<HashMap<String, CachedGitEntry>>>,
    external: Arc<RwLock<BTreeSet<String>>>,
}

impl GitOverlayFs {
    pub fn from_tree(
        repo: &GitRepo,
        tree_sha: &str,
        overlays: HashMap<String, Option<Vec<u8>>>,
        link_paths: Vec<String>,
    ) -> Self {
        let mut virtual_dirs = HashSet::new();
        for (rel, content) in &overlays {
            if content.is_some() {
                let mut cur = Path::new(rel).parent();
                while let Some(d) = cur {
                    if d.as_os_str().is_empty() {
                        break;
                    }
                    virtual_dirs.insert(normalize_posix(d));
                    cur = d.parent();
                }
            }
        }
        Self {
            repo_root: repo.root.clone(),
            repo: Some(repo.clone()),
            tree_sha: Some(tree_sha.to_string()),
            overlays,
            virtual_dirs,
            link_paths,
            git_cache: Arc::new(RwLock::new(HashMap::new())),
            external: Default::default(),
        }
    }

    fn rel_posix(&self, path: &Path) -> Option<String> {
        let rel = path.strip_prefix(&self.repo_root).ok()?;
        if rel
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return None;
        }
        Some(normalize_posix(rel))
    }

    fn allow_host_disk_fallback(&self, rel: &str) -> bool {
        if rel == "node_modules"
            || rel.starts_with("node_modules/")
            || rel.contains("/node_modules/")
        {
            return true;
        }
        self.link_paths.iter().any(|lp| {
            let clean = lp.trim_start_matches("./").trim_end_matches('/');
            !clean.is_empty() && (rel == clean || rel.starts_with(&format!("{clean}/")))
        })
    }

    fn record_host_read(&self, path: &Path) {
        if let Some(rel) = self.rel_posix(path)
            && let Ok(mut sources) = self.external.write()
        {
            sources.insert(rel);
        }
    }

    fn lookup_git_tree(&self, rel: &str) -> CachedGitEntry {
        if rel.is_empty() {
            return CachedGitEntry::Dir;
        }
        if let Ok(guard) = self.git_cache.read()
            && let Some(cached) = guard.get(rel)
        {
            return cached.clone();
        }
        let (Some(repo), Some(tree)) = (&self.repo, &self.tree_sha) else {
            return CachedGitEntry::Missing;
        };
        let entry = match repo.read_tree_object(tree, rel) {
            Ok(Some((GitObjectKind::Blob, bytes))) => CachedGitEntry::File(bytes),
            Ok(Some((GitObjectKind::Tree, _))) => CachedGitEntry::Dir,
            _ => CachedGitEntry::Missing,
        };
        if let Ok(mut guard) = self.git_cache.write() {
            guard.insert(rel.to_string(), entry.clone());
        }
        entry
    }
}

impl FileSystem for GitOverlayFs {
    fn new() -> Self {
        Self {
            repo_root: PathBuf::new(),
            repo: None,
            tree_sha: None,
            overlays: HashMap::new(),
            virtual_dirs: HashSet::new(),
            link_paths: Vec::new(),
            git_cache: Arc::new(RwLock::new(HashMap::new())),
            external: Default::default(),
        }
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        if let Some(rel) = self.rel_posix(path) {
            if let Some(ov) = self.overlays.get(&rel) {
                return ov
                    .clone()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "deleted in overlay"));
            }
            match self.lookup_git_tree(&rel) {
                CachedGitEntry::File(bytes) => return Ok(bytes),
                CachedGitEntry::Dir => {
                    return Err(io::Error::new(io::ErrorKind::IsADirectory, "git tree dir"));
                }
                CachedGitEntry::Missing => {
                    if !self.allow_host_disk_fallback(&rel) {
                        return Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            "absent from virtual git tree",
                        ));
                    }
                }
            }
        } else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "outside Git tree"));
        }
        std::fs::read(path).inspect(|_| self.record_host_read(path))
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        let bytes = self.read(path)?;
        String::from_utf8(bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
    }

    fn metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        if let Some(rel) = self.rel_posix(path) {
            if let Some(ov) = self.overlays.get(&rel) {
                return match ov {
                    Some(_) => Ok(FileMetadata::new(true, false, false)),
                    None => Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "deleted in overlay",
                    )),
                };
            }
            if self.virtual_dirs.contains(&rel) {
                return Ok(FileMetadata::new(false, true, false));
            }
            match self.lookup_git_tree(&rel) {
                CachedGitEntry::File(_) => return Ok(FileMetadata::new(true, false, false)),
                CachedGitEntry::Dir => return Ok(FileMetadata::new(false, true, false)),
                CachedGitEntry::Missing => {
                    if !self.allow_host_disk_fallback(&rel) {
                        return Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            "absent from virtual git tree",
                        ));
                    }
                }
            }
        } else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "outside Git tree"));
        }
        std::fs::metadata(path)
            .inspect(|_| self.record_host_read(path))
            .map(FileMetadata::from)
    }

    fn symlink_metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        if let Some(rel) = self.rel_posix(path) {
            if let Some(ov) = self.overlays.get(&rel) {
                return match ov {
                    Some(_) => Ok(FileMetadata::new(true, false, false)),
                    None => Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "deleted in overlay",
                    )),
                };
            }
            if self.virtual_dirs.contains(&rel) {
                return Ok(FileMetadata::new(false, true, false));
            }
            match self.lookup_git_tree(&rel) {
                CachedGitEntry::File(_) => return Ok(FileMetadata::new(true, false, false)),
                CachedGitEntry::Dir => return Ok(FileMetadata::new(false, true, false)),
                CachedGitEntry::Missing => {
                    if !self.allow_host_disk_fallback(&rel) {
                        return Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            "absent from virtual git tree",
                        ));
                    }
                }
            }
        } else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "outside Git tree"));
        }
        std::fs::symlink_metadata(path)
            .inspect(|_| self.record_host_read(path))
            .map(FileMetadata::from)
    }

    fn read_link(&self, path: &Path) -> Result<PathBuf, ResolveError> {
        if self
            .rel_posix(path)
            .is_some_and(|rel| self.allow_host_disk_fallback(&rel))
        {
            return std::fs::read_link(path)
                .inspect(|_| self.record_host_read(path))
                .map_err(ResolveError::from);
        }
        Err(ResolveError::from(io::Error::new(
            io::ErrorKind::NotFound,
            "not an external dependency",
        )))
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        let rel = self
            .rel_posix(path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "outside Git tree"))?;
        if self.allow_host_disk_fallback(&rel)
            && matches!(self.lookup_git_tree(&rel), CachedGitEntry::Missing)
        {
            return std::fs::canonicalize(path).inspect(|_| self.record_host_read(path));
        }
        Ok(path.to_path_buf())
    }
}

/// Pure-Rust TypeScript/JavaScript module resolver backed by `oxc_resolver::ResolverGeneric`
/// running over a virtual Git-tree overlay + monorepo `WorkspaceMap` (`dist/` -> `src/`).
pub struct TsResolver {
    repo_root: PathBuf,
    resolver: ResolverGeneric<GitOverlayFs>,
    known_paths: HashSet<String>,
    workspace_map: WorkspaceMap,
    external: Arc<RwLock<BTreeSet<String>>>,
}

impl TsResolver {
    pub fn new(
        repo: &GitRepo,
        tree_sha: &str,
        overlays: HashMap<String, Option<Vec<u8>>>,
        known_paths: HashSet<String>,
        workspace_map: WorkspaceMap,
        link_paths: Vec<String>,
    ) -> Self {
        let options = ResolveOptions {
            tsconfig: Some(TsconfigDiscovery::Auto),
            extensions: vec![
                ".ts".into(),
                ".tsx".into(),
                ".mts".into(),
                ".cts".into(),
                ".d.ts".into(),
                ".js".into(),
                ".jsx".into(),
                ".mjs".into(),
                ".cjs".into(),
                ".json".into(),
            ],
            extension_alias: vec![
                (
                    ".js".into(),
                    vec![".ts".into(), ".tsx".into(), ".d.ts".into(), ".js".into()],
                ),
                (
                    ".jsx".into(),
                    vec![".tsx".into(), ".ts".into(), ".jsx".into()],
                ),
                (".mjs".into(), vec![".mts".into(), ".mjs".into()]),
                (".cjs".into(), vec![".cts".into(), ".cjs".into()]),
            ],
            condition_names: vec![
                "source".into(),
                "development".into(),
                "types".into(),
                "import".into(),
                "require".into(),
                "node".into(),
                "default".into(),
            ],
            main_files: vec!["index".into()],
            ..ResolveOptions::default()
        };

        let fs = GitOverlayFs::from_tree(repo, tree_sha, overlays, link_paths);
        Self {
            repo_root: repo.root.clone(),
            external: fs.external.clone(),
            resolver: ResolverGeneric::new_with_file_system(fs, options),
            known_paths,
            workspace_map,
        }
    }

    pub fn external_paths(&self) -> BTreeSet<String> {
        self.external
            .read()
            .map(|sources| sources.clone())
            .unwrap_or_default()
    }

    /// Resolve an import specifier from `from_rel_path` to one or more repo-relative POSIX paths
    /// (supporting cross-branch virtual trees, `@/*` tsconfig aliases, workspace `@acme/*`
    /// packages, `dist/` -> `src/` reverse mapping, and Vite/Next `?raw`/`?url` query suffixes).
    pub fn resolve(&self, from_rel_path: &str, raw_specifier: &str) -> Vec<String> {
        let specifier = raw_specifier.split('?').next().unwrap_or(raw_specifier);
        if specifier.is_empty() {
            return Vec::new();
        }

        // 1. Virtual Git-tree `oxc_resolver` resolution (`tsconfig.paths`, `extends`, barrels, ESM `.js` -> `.ts`).
        let from_abs = self.repo_root.join(from_rel_path);
        if let Some(parent_dir) = from_abs.parent()
            && let Ok(res) = self.resolver.resolve(parent_dir, specifier)
            && let Ok(rel) = res.path().strip_prefix(&self.repo_root)
        {
            let norm = normalize_posix(rel);
            if !norm.starts_with("node_modules/") {
                let mapped = self
                    .workspace_map
                    .map_dist_to_source(&norm, &self.known_paths);
                if !mapped.is_empty() {
                    return mapped;
                }
                return vec![norm];
            }
        }

        // 2. Monorepo workspace bare package fallback (`@acme/db` -> `packages/db/src/...`).
        if !specifier.starts_with('.') {
            let ws_hits = self.workspace_map.resolve_package_specifier(
                &self.repo_root,
                specifier,
                &self.known_paths,
            );
            if !ws_hits.is_empty() {
                return ws_hits;
            }
        }

        // 3. Pure in-memory relative fallback.
        if specifier.starts_with('.')
            && let Some(hit) = self.resolve_relative_in_memory(from_rel_path, specifier)
        {
            return vec![hit];
        }

        Vec::new()
    }

    fn resolve_relative_in_memory(&self, from_rel_path: &str, specifier: &str) -> Option<String> {
        let base_dir = Path::new(from_rel_path).parent().unwrap_or(Path::new(""));
        let joined = clean_relative_path(&base_dir.join(specifier));
        let joined_str = normalize_posix(&joined);

        let mut candidates = vec![joined_str.clone()];

        for (from_ext, to_exts) in [
            (".js", &[".ts", ".tsx", ".d.ts"][..]),
            (".jsx", &[".tsx", ".ts"][..]),
            (".mjs", &[".mts"][..]),
            (".cjs", &[".cts"][..]),
        ] {
            if let Some(stem) = joined_str.strip_suffix(from_ext) {
                for ext in to_exts {
                    candidates.push(format!("{stem}{ext}"));
                }
            }
        }

        for ext in [
            ".ts", ".tsx", ".mts", ".cts", ".d.ts", ".js", ".jsx", ".mjs", ".cjs", ".json",
        ] {
            candidates.push(format!("{joined_str}{ext}"));
        }
        for idx in [
            "/index.ts",
            "/index.tsx",
            "/index.d.ts",
            "/index.mts",
            "/index.cts",
            "/index.js",
            "/index.jsx",
            "/index.mjs",
            "/index.cjs",
        ] {
            candidates.push(format!("{joined_str}{idx}"));
        }

        candidates
            .into_iter()
            .find(|cand| self.known_paths.contains(cand))
    }
}

fn clean_relative_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(p) => out.push(p),
            Component::RootDir | Component::Prefix(_) => {}
        }
    }
    out
}

pub fn normalize_posix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}
