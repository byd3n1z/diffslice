use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use oxc_resolver::{ResolveOptions, Resolver, TsconfigDiscovery};

/// Pure-Rust TypeScript/JavaScript module resolver backed by `oxc_resolver` with an
/// in-memory fallback for newly created files present only in the target commit tree.
pub struct TsResolver {
    repo_root: PathBuf,
    resolver: Resolver,
    known_paths: HashSet<String>,
}

impl TsResolver {
    pub fn new(repo_root: &Path, known_paths: HashSet<String>) -> Self {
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
                "types".into(),
                "import".into(),
                "require".into(),
                "node".into(),
                "default".into(),
            ],
            main_files: vec!["index".into()],
            ..ResolveOptions::default()
        };

        Self {
            repo_root: repo_root.to_path_buf(),
            resolver: Resolver::new(options),
            known_paths,
        }
    }

    /// Resolve an import specifier from `from_rel_path` to a repo-relative POSIX path if it
    /// points to a local repository file.
    pub fn resolve(&self, from_rel_path: &str, specifier: &str) -> Option<String> {
        // 1. Try oxc_resolver directly against the repository filesystem (handles tsconfig.paths,
        //    extends, workspace aliases, barrel index.ts, ESM .js -> .ts remapping).
        let from_abs = self.repo_root.join(from_rel_path);
        if let Some(parent_dir) = from_abs.parent()
            && parent_dir.exists()
            && let Ok(res) = self.resolver.resolve(parent_dir, specifier)
            && let Ok(rel) = res.path().strip_prefix(&self.repo_root)
        {
            let norm = normalize_posix(rel);
            if !norm.starts_with("node_modules/") {
                return Some(norm);
            }
        }

        // 2. Pure in-memory relative resolution fallback (essential when newly added files exist
        //    only in the target Git tree or are being resolved across branches).
        if specifier.starts_with('.') {
            return self.resolve_relative_in_memory(from_rel_path, specifier);
        }

        None
    }

    fn resolve_relative_in_memory(&self, from_rel_path: &str, specifier: &str) -> Option<String> {
        let base_dir = Path::new(from_rel_path).parent().unwrap_or(Path::new(""));
        let joined = clean_relative_path(&base_dir.join(specifier));
        let joined_str = normalize_posix(&joined);

        let mut candidates = vec![joined_str.clone()];

        // Handle ESM `.js` -> `.ts`/`.tsx` alias in memory.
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

        // Extensionless file and barrel index candidates.
        for ext in [".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"] {
            candidates.push(format!("{joined_str}{ext}"));
        }
        for idx in [
            "/index.ts",
            "/index.tsx",
            "/index.js",
            "/index.jsx",
            "/index.mts",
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
