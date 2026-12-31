use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use crate::analysis::ts_resolver::normalize_posix;

#[derive(Debug, Clone)]
struct GoModule {
    module_path: String,
    /// Repo-relative directory containing `go.mod` (empty string for repo root).
    rel_dir: String,
}

/// Pure-Rust Go module & package resolver reading `go.mod` and `go.work` to map internal Go
/// package imports (e.g. `acme.dev/repo/internal/billing`) to the `.go` files in that directory.
pub struct GoResolver {
    modules: Vec<GoModule>,
    pkg_dir_to_files: BTreeMap<String, Vec<String>>,
}

impl GoResolver {
    pub fn new(repo_root: &Path, known_paths: &HashSet<String>) -> Self {
        let mut pkg_dir_to_files: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut candidate_mod_dirs: HashSet<String> = HashSet::new();
        candidate_mod_dirs.insert(String::new());

        for p in known_paths {
            if p.ends_with(".go") && !p.ends_with("_test.go") {
                let dir = Path::new(p)
                    .parent()
                    .map(normalize_posix)
                    .unwrap_or_default();
                pkg_dir_to_files
                    .entry(dir.clone())
                    .or_default()
                    .push(p.clone());
            }
            if p.ends_with("go.mod") {
                let dir = Path::new(p)
                    .parent()
                    .map(normalize_posix)
                    .unwrap_or_default();
                candidate_mod_dirs.insert(dir);
            }
            if p.ends_with(".go") {
                let mut cur = Path::new(p).parent();
                while let Some(d) = cur {
                    let rel = normalize_posix(d);
                    if repo_root.join(d).join("go.mod").is_file() {
                        candidate_mod_dirs.insert(rel);
                        break;
                    }
                    if d.as_os_str().is_empty() {
                        break;
                    }
                    cur = d.parent();
                }
            }
        }

        // Also inspect `go.work` if present at repo root.
        let go_work = repo_root.join("go.work");
        if let Ok(raw) = std::fs::read_to_string(&go_work) {
            for dir in parse_go_work_dirs(&raw) {
                candidate_mod_dirs.insert(dir);
            }
        }

        for files in pkg_dir_to_files.values_mut() {
            files.sort();
        }

        let mut modules = Vec::new();
        for rel_dir in candidate_mod_dirs {
            let mod_file = if rel_dir.is_empty() {
                repo_root.join("go.mod")
            } else {
                repo_root.join(&rel_dir).join("go.mod")
            };
            if let Ok(raw) = std::fs::read_to_string(&mod_file)
                && let Some(module_path) = parse_go_mod_module_path(&raw)
            {
                modules.push(GoModule {
                    module_path,
                    rel_dir,
                });
            }
        }
        // Longest module path prefix first so nested submodules match before parent module.
        modules.sort_by_key(|b| std::cmp::Reverse(b.module_path.len()));

        Self {
            modules,
            pkg_dir_to_files,
        }
    }

    pub fn resolve(&self, specifier: &str) -> Vec<String> {
        for m in &self.modules {
            if specifier == m.module_path {
                return self
                    .pkg_dir_to_files
                    .get(&m.rel_dir)
                    .cloned()
                    .unwrap_or_default();
            }
            if let Some(sub) = specifier.strip_prefix(&format!("{}/", m.module_path)) {
                let target_dir = if m.rel_dir.is_empty() {
                    sub.to_string()
                } else {
                    format!("{}/{sub}", m.rel_dir)
                };
                if let Some(files) = self.pkg_dir_to_files.get(&target_dir) {
                    return files.clone();
                }
            }
        }
        Vec::new()
    }

    /// Return all non-test `.go` files grouped by package directory so files in the same Go
    /// package stay cleanly linked in the DAG.
    pub fn package_groups(&self) -> impl Iterator<Item = &Vec<String>> {
        self.pkg_dir_to_files.values().filter(|v| v.len() > 1)
    }
}

fn parse_go_mod_module_path(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let trimmed = line.split("//").next().unwrap_or("").trim();
        if let Some(rest) = trimmed.strip_prefix("module")
            && rest.starts_with(char::is_whitespace)
        {
            let mod_path = rest.trim().trim_matches('"');
            if !mod_path.is_empty() {
                return Some(mod_path.to_string());
            }
        }
    }
    None
}

fn parse_go_work_dirs(raw: &str) -> Vec<String> {
    let mut dirs = Vec::new();
    let mut in_use_block = false;
    for line in raw.lines() {
        let trimmed = line.split("//").next().unwrap_or("").trim();
        if trimmed.starts_with("use") && trimmed.contains('(') {
            in_use_block = true;
            continue;
        }
        if in_use_block {
            if trimmed.starts_with(')') {
                in_use_block = false;
                continue;
            }
            let d = trimmed.trim_matches('"').trim_start_matches("./");
            if !d.is_empty() && d != "." {
                dirs.push(d.to_string());
            }
        } else if let Some(rest) = trimmed.strip_prefix("use")
            && rest.starts_with(char::is_whitespace)
        {
            let d = rest.trim().trim_matches('"').trim_start_matches("./");
            if !d.is_empty() && d != "." {
                dirs.push(d.to_string());
            }
        }
    }
    dirs
}
