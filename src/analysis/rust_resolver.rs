use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use crate::analysis::ast::RustModDecl;
use crate::analysis::ts_resolver::normalize_posix;

#[derive(Debug, Clone)]
pub struct RustCrateRoot {
    /// Normalized Rust crate identifier (`my-core` -> `my_core`).
    pub crate_ident: String,
    /// Original Cargo package name (`my-core`).
    pub package_name: String,
    /// Repo-relative directory containing `Cargo.toml` (empty string for repo root).
    pub manifest_dir: String,
    /// Repo-relative source root (`src` or `crates/core/src`).
    pub src_dir: String,
}

/// Pure-Rust Cargo workspace and Rust module (`mod`, `use crate::`, `use super::`, cross-crate
/// workspace `use`) resolver.
pub struct RustResolver {
    crates: Vec<RustCrateRoot>,
    known_paths: HashSet<String>,
}

impl RustResolver {
    pub fn new(repo_root: &Path, known_paths: HashSet<String>) -> Self {
        let crates = discover_cargo_crates(repo_root);
        Self {
            crates,
            known_paths,
        }
    }

    pub fn crates(&self) -> &[RustCrateRoot] {
        &self.crates
    }

    /// Resolve a `mod foo;` (or `#[path = "..."] mod foo;`) declaration inside `from_rel_path`
    /// to its target `.rs` file if present in the diff.
    pub fn resolve_mod_decl(&self, from_rel_path: &str, decl: &RustModDecl) -> Option<String> {
        let from_path = Path::new(from_rel_path);
        let parent_dir = from_path.parent().unwrap_or(Path::new(""));
        let stem = from_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");

        if let Some(explicit) = &decl.explicit_path {
            let cand = normalize_posix(&parent_dir.join(explicit));
            if self.known_paths.contains(&cand) {
                return Some(cand);
            }
        }

        // Rust module file search rules:
        // - In `lib.rs`, `main.rs`, or `mod.rs`: sibling `<name>.rs` or `<name>/mod.rs`.
        // - In `foo.rs` (Rust 2018+): `foo/<name>.rs` or `foo/<name>/mod.rs`.
        let search_dir: PathBuf = if matches!(stem, "lib" | "main" | "mod") {
            parent_dir.to_path_buf()
        } else {
            parent_dir.join(stem)
        };

        let candidates = [
            normalize_posix(&search_dir.join(format!("{}.rs", decl.name))),
            normalize_posix(&search_dir.join(&decl.name).join("mod.rs")),
        ];
        candidates
            .into_iter()
            .find(|c| self.known_paths.contains(c))
    }

    /// Resolve a `use` path (`crate::git::synth::PrefixState`, `super::diff`, `my_core::types`)
    /// to the most specific matching `.rs` file in `known_paths`.
    pub fn resolve_use(&self, from_rel_path: &str, use_path: &str) -> Option<String> {
        let segments: Vec<&str> = use_path
            .split("::")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if segments.is_empty() {
            return None;
        }

        let (base_dir, rest): (PathBuf, &[&str]) = match segments[0] {
            "crate" => {
                let c = self.crate_for_file(from_rel_path)?;
                (PathBuf::from(&c.src_dir), &segments[1..])
            }
            "self" => {
                let dir = module_child_dir(from_rel_path);
                (dir, &segments[1..])
            }
            "super" => {
                let mut cur = module_parent_dir(from_rel_path);
                let mut idx = 1usize;
                while idx < segments.len() && segments[idx] == "super" {
                    cur.pop();
                    idx += 1;
                }
                (cur, &segments[idx..])
            }
            first => {
                if let Some(c) = self.crates.iter().find(|c| c.crate_ident == first) {
                    (PathBuf::from(&c.src_dir), &segments[1..])
                } else {
                    return None;
                }
            }
        };

        // Match the longest prefix of `rest` that corresponds to a `.rs` module file (since the
        // final segment is often a type/function name rather than a module).
        for take_len in (1..=rest.len()).rev() {
            let mut p = base_dir.clone();
            for seg in &rest[..take_len] {
                p.push(seg);
            }
            let base = normalize_posix(&p);
            for cand in [format!("{base}.rs"), format!("{base}/mod.rs")] {
                if self.known_paths.contains(&cand) && cand != from_rel_path {
                    return Some(cand);
                }
            }
        }

        // Cross-crate root `use my_core::TopLevelSymbol` -> `crates/my-core/src/lib.rs`.
        let lib_rs = normalize_posix(&base_dir.join("lib.rs"));
        if self.known_paths.contains(&lib_rs) && lib_rs != from_rel_path {
            return Some(lib_rs);
        }

        None
    }

    pub fn crate_for_file(&self, rel_path: &str) -> Option<&RustCrateRoot> {
        let mut best: Option<&RustCrateRoot> = None;
        for c in &self.crates {
            let matches =
                c.manifest_dir.is_empty() || rel_path.starts_with(&format!("{}/", c.manifest_dir));
            if matches && best.is_none_or(|b| c.manifest_dir.len() > b.manifest_dir.len()) {
                best = Some(c);
            }
        }
        best
    }
}

fn module_child_dir(from_rel_path: &str) -> PathBuf {
    let p = Path::new(from_rel_path);
    let parent = p.parent().unwrap_or(Path::new(""));
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    if matches!(stem, "lib" | "main" | "mod") {
        parent.to_path_buf()
    } else {
        parent.join(stem)
    }
}

fn module_parent_dir(from_rel_path: &str) -> PathBuf {
    let p = Path::new(from_rel_path);
    let parent = p.parent().unwrap_or(Path::new(""));
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    if stem == "mod" {
        parent.parent().unwrap_or(Path::new("")).to_path_buf()
    } else {
        parent.to_path_buf()
    }
}

/// Discover root and workspace Cargo crates from `Cargo.toml`.
pub fn discover_cargo_crates(repo_root: &Path) -> Vec<RustCrateRoot> {
    let mut by_dir: BTreeMap<String, RustCrateRoot> = BTreeMap::new();
    let root_manifest = repo_root.join("Cargo.toml");
    let Ok(raw) = std::fs::read_to_string(&root_manifest) else {
        return Vec::new();
    };
    let Ok(val) = toml::from_str::<toml::Value>(&raw) else {
        return Vec::new();
    };

    if let Some(pkg) = parse_package_entry(&val, "") {
        by_dir.insert(String::new(), pkg);
    }

    if let Some(members) = val
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(|m| m.as_array())
    {
        for member in members {
            let Some(pattern) = member.as_str() else {
                continue;
            };
            for member_dir in expand_simple_workspace_glob(repo_root, pattern) {
                let manifest = repo_root.join(&member_dir).join("Cargo.toml");
                if let Ok(m_raw) = std::fs::read_to_string(&manifest)
                    && let Ok(m_val) = toml::from_str::<toml::Value>(&m_raw)
                {
                    let rel_dir = normalize_posix(&member_dir);
                    if let Some(pkg) = parse_package_entry(&m_val, &rel_dir) {
                        by_dir.insert(rel_dir, pkg);
                    }
                }
            }
        }
    }

    by_dir.into_values().collect()
}

fn parse_package_entry(val: &toml::Value, manifest_dir: &str) -> Option<RustCrateRoot> {
    let name = val.get("package")?.get("name")?.as_str()?.to_string();
    let crate_ident = name.replace('-', "_");
    let lib_src_dir = val
        .get("lib")
        .and_then(|l| l.get("path"))
        .and_then(|p| p.as_str())
        .and_then(|p| Path::new(p).parent())
        .map(normalize_posix)
        .unwrap_or_else(|| "src".to_string());
    let src_dir = if manifest_dir.is_empty() {
        lib_src_dir
    } else {
        format!("{manifest_dir}/{lib_src_dir}")
    };
    Some(RustCrateRoot {
        crate_ident,
        package_name: name,
        manifest_dir: manifest_dir.to_string(),
        src_dir,
    })
}

fn expand_simple_workspace_glob(repo_root: &Path, pattern: &str) -> Vec<PathBuf> {
    let clean = pattern.trim().trim_start_matches("./").replace('\\', "/");
    if let Some(prefix) = clean.strip_suffix("/*") {
        let base = repo_root.join(prefix);
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&base) {
            for entry in entries.flatten() {
                if entry.path().is_dir()
                    && entry.path().join("Cargo.toml").is_file()
                    && let Ok(rel) = entry.path().strip_prefix(repo_root)
                {
                    out.push(rel.to_path_buf());
                }
            }
        }
        out.sort();
        out
    } else {
        vec![PathBuf::from(clean)]
    }
}
