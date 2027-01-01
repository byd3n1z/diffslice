use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use crate::analysis::ast::ImportRef;
use crate::analysis::ts_resolver::normalize_posix;

/// Pure-Rust Python module import resolver supporting:
/// - Relative imports (`from ..models import Invoice`)
/// - Auto-discovered monorepo roots (`pyproject.toml` ancestors, `src/`, `app/`, configured `python_roots`)
/// - `__init__.py` packages AND PEP 420 namespace packages
/// - `from pkg import submod` submodule resolution
pub struct PyResolver {
    known_paths: HashSet<String>,
    known_dirs: HashSet<String>,
    extra_roots: Vec<PathBuf>,
}

impl PyResolver {
    pub fn new(
        _repo_root: &Path,
        known_paths: HashSet<String>,
        configured_roots: &[String],
    ) -> Self {
        let mut known_dirs = HashSet::new();
        for p in &known_paths {
            let mut cur = Path::new(p).parent();
            while let Some(d) = cur {
                if d.as_os_str().is_empty() {
                    break;
                }
                known_dirs.insert(normalize_posix(d));
                cur = d.parent();
            }
        }

        let mut roots_set: BTreeSet<PathBuf> = BTreeSet::new();
        roots_set.insert(PathBuf::new());
        roots_set.insert(PathBuf::from("src"));
        roots_set.insert(PathBuf::from("app"));
        for r in configured_roots {
            let clean = r.trim().trim_start_matches("./").trim_start_matches('/');
            if !clean.is_empty() {
                roots_set.insert(PathBuf::from(clean));
            }
        }

        // Auto-discover monorepo service roots containing `pyproject.toml` above changed Python files.
        for p in &known_paths {
            if !p.ends_with(".py") && !p.ends_with(".pyi") {
                continue;
            }
            let mut cur = Path::new(p).parent();
            while let Some(d) = cur {
                if d.as_os_str().is_empty() {
                    break;
                }
                if known_paths.contains(&normalize_posix(&d.join("pyproject.toml"))) {
                    roots_set.insert(d.to_path_buf());
                    if known_dirs.contains(&normalize_posix(&d.join("src"))) {
                        roots_set.insert(d.join("src"));
                    }
                    break;
                }
                cur = d.parent();
            }
        }

        Self {
            known_paths,
            known_dirs,
            extra_roots: roots_set.into_iter().collect(),
        }
    }

    pub fn resolve(&self, from_rel_path: &str, imp: &ImportRef) -> Vec<String> {
        let mut resolved = Vec::new();
        let base_dirs: Vec<PathBuf> = if imp.py_level > 0 {
            let mut dir = Path::new(from_rel_path)
                .parent()
                .unwrap_or(Path::new(""))
                .to_path_buf();
            for _ in 1..imp.py_level {
                dir.pop();
            }
            vec![dir]
        } else {
            self.extra_roots.clone()
        };

        let mod_parts: Vec<&str> = if imp.specifier.is_empty() {
            Vec::new()
        } else {
            imp.specifier.split('.').collect()
        };

        for root in &base_dirs {
            let mut mod_path = root.clone();
            for part in &mod_parts {
                mod_path.push(part);
            }

            if !mod_parts.is_empty()
                && let Some(hits) = self.match_module_path(&mod_path)
            {
                for hit in hits {
                    push_unique(&mut resolved, hit);
                }
            }

            for sym in &imp.symbols {
                if sym == "*" {
                    continue;
                }
                let sub_path = mod_path.join(sym);
                if let Some(hits) = self.match_module_path(&sub_path) {
                    for hit in hits {
                        push_unique(&mut resolved, hit);
                    }
                }
            }
        }

        resolved
    }

    fn match_module_path(&self, mod_path: &Path) -> Option<Vec<String>> {
        let base = normalize_posix(mod_path);
        let direct = [
            format!("{base}.py"),
            format!("{base}.pyi"),
            format!("{base}/__init__.py"),
            format!("{base}/__init__.pyi"),
        ];
        if let Some(hit) = direct.into_iter().find(|c| self.known_paths.contains(c)) {
            return Some(vec![hit]);
        }

        // PEP 420 namespace package fallback: directory has changed `.py` files without `__init__.py`.
        if self.known_dirs.contains(&base) {
            let prefix = format!("{base}/");
            let mut members: Vec<String> = self
                .known_paths
                .iter()
                .filter(|p| {
                    p.starts_with(&prefix)
                        && !p[prefix.len()..].contains('/')
                        && (p.ends_with(".py") || p.ends_with(".pyi"))
                })
                .cloned()
                .collect();
            members.sort();
            if !members.is_empty() {
                return Some(members);
            }
        }
        None
    }
}

fn push_unique(vec: &mut Vec<String>, item: String) {
    if !vec.contains(&item) {
        vec.push(item);
    }
}
