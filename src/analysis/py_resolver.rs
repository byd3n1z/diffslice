use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::analysis::ast::ImportRef;
use crate::analysis::ts_resolver::normalize_posix;

/// Pure-Rust Python module import resolver (supports relative imports, `__init__.py` packages,
/// `src/` layout, and `from pkg import submodule` resolution).
pub struct PyResolver {
    known_paths: HashSet<String>,
}

impl PyResolver {
    pub fn new(known_paths: HashSet<String>) -> Self {
        Self { known_paths }
    }

    pub fn resolve(&self, from_rel_path: &str, imp: &ImportRef) -> Vec<String> {
        let mut resolved = Vec::new();
        let base_dirs = if imp.py_level > 0 {
            let mut dir = Path::new(from_rel_path)
                .parent()
                .unwrap_or(Path::new(""))
                .to_path_buf();
            // level 1 = same package dir; level 2 = parent dir, etc.
            for _ in 1..imp.py_level {
                dir.pop();
            }
            vec![dir]
        } else {
            vec![PathBuf::new(), PathBuf::from("src"), PathBuf::from("app")]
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
                && let Some(hit) = self.match_module_path(&mod_path)
            {
                push_unique(&mut resolved, hit);
            }

            // `from pkg import submod` where `submod` is itself a file/package inside `pkg/`.
            for sym in &imp.symbols {
                if sym == "*" {
                    continue;
                }
                let sub_path = mod_path.join(sym);
                if let Some(hit) = self.match_module_path(&sub_path) {
                    push_unique(&mut resolved, hit);
                }
            }
        }

        resolved
    }

    fn match_module_path(&self, mod_path: &Path) -> Option<String> {
        let base = normalize_posix(mod_path);
        let candidates = [
            format!("{base}.py"),
            format!("{base}.pyi"),
            format!("{base}/__init__.py"),
            format!("{base}/__init__.pyi"),
        ];
        candidates
            .into_iter()
            .find(|cand| self.known_paths.contains(cand))
    }
}

fn push_unique(vec: &mut Vec<String>, item: String) {
    if !vec.contains(&item) {
        vec.push(item);
    }
}
