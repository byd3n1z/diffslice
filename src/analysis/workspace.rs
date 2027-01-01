use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::analysis::ts_resolver::normalize_posix;

#[derive(Debug, Clone)]
pub struct WorkspacePackage {
    pub name: String,
    pub rel_dir: String,
}

/// Maps JS/TS monorepo workspace packages (`package.json` `workspaces` & `pnpm-workspace.yaml`)
/// so cross-package imports (including compiled `dist/` or `build/` entrypoints) resolve cleanly
/// back to modified source files under `packages/<pkg>/src/`.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceMap {
    pub packages: Vec<WorkspacePackage>,
    name_to_dir: HashMap<String, String>,
}

impl WorkspaceMap {
    pub fn discover(repo_root: &Path) -> Self {
        let mut dir_set: BTreeMap<String, PathBuf> = BTreeMap::new();

        // 1. Scan common workspace container dirs + patterns from package.json / pnpm-workspace.yaml.
        let mut globs = vec![
            "packages/*".to_string(),
            "apps/*".to_string(),
            "services/*".to_string(),
            "libs/*".to_string(),
        ];

        if let Ok(raw) = std::fs::read_to_string(repo_root.join("package.json"))
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
        {
            if let Some(arr) = val.get("workspaces").and_then(Value::as_array) {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        globs.push(s.to_string());
                    }
                }
            } else if let Some(arr) = val
                .get("workspaces")
                .and_then(|w| w.get("packages"))
                .and_then(Value::as_array)
            {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        globs.push(s.to_string());
                    }
                }
            }
        }

        if let Ok(raw) = std::fs::read_to_string(repo_root.join("pnpm-workspace.yaml")) {
            for line in raw.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix('-') {
                    let pat = rest.trim().trim_matches(['"', '\'']);
                    if !pat.is_empty() && !pat.starts_with('!') {
                        globs.push(pat.to_string());
                    }
                }
            }
        }

        for pat in globs {
            for rel_dir in expand_workspace_glob(repo_root, &pat) {
                let norm = normalize_posix(&rel_dir);
                if !norm.is_empty() {
                    dir_set.insert(norm, repo_root.join(&rel_dir));
                }
            }
        }

        let mut packages = Vec::new();
        let mut name_to_dir = HashMap::new();
        for (rel_dir, abs_dir) in dir_set {
            let pkg_json = abs_dir.join("package.json");
            if let Ok(raw) = std::fs::read_to_string(&pkg_json)
                && let Ok(val) = serde_json::from_str::<Value>(&raw)
                && let Some(name) = val.get("name").and_then(Value::as_str)
            {
                name_to_dir.insert(name.to_string(), rel_dir.clone());
                packages.push(WorkspacePackage {
                    name: name.to_string(),
                    rel_dir,
                });
            }
        }

        Self {
            packages,
            name_to_dir,
        }
    }

    /// Resolve a bare package specifier like `@acme/db` or `@acme/db/invoice` to matching modified
    /// source files or an existing workspace barrel entrypoint (`src/index.ts`).
    pub fn resolve_package_specifier(
        &self,
        repo_root: &Path,
        specifier: &str,
        known_paths: &std::collections::HashSet<String>,
    ) -> Vec<String> {
        let (pkg_name, subpath) = split_package_specifier(specifier);
        let Some(pkg_dir) = self.name_to_dir.get(pkg_name) else {
            return Vec::new();
        };

        if let Some(sub) = subpath {
            let sub_clean = sub.trim_start_matches("./").trim_end_matches(".js");
            let mut hits = Vec::new();
            for ext in [
                "",
                ".ts",
                ".tsx",
                ".js",
                ".jsx",
                "/index.ts",
                "/index.tsx",
                "/index.js",
            ] {
                let c1 = format!("{pkg_dir}/src/{sub_clean}{ext}");
                if known_paths.contains(&c1) {
                    hits.push(c1);
                }
                let c2 = format!("{pkg_dir}/{sub_clean}{ext}");
                if known_paths.contains(&c2) && !hits.contains(&c2) {
                    hits.push(c2);
                }
            }
            if !hits.is_empty() {
                return hits;
            }
        }

        // Default package barrel entrypoint (prefer modified, then unchanged existing barrel so
        // the graph builder can perform a precise 1-hop barrel bridge instead of welding all files).
        let entrypoints = [
            format!("{pkg_dir}/src/index.ts"),
            format!("{pkg_dir}/src/index.tsx"),
            format!("{pkg_dir}/src/index.js"),
            format!("{pkg_dir}/index.ts"),
            format!("{pkg_dir}/index.js"),
        ];
        for entry in &entrypoints {
            if known_paths.contains(entry) {
                return vec![entry.clone()];
            }
        }
        for entry in &entrypoints {
            if repo_root.join(entry).is_file() {
                return vec![entry.clone()];
            }
        }

        let src_prefix = format!("{pkg_dir}/src/");
        let mut fallback: Vec<String> = known_paths
            .iter()
            .filter(|p| {
                p.starts_with(&src_prefix)
                    && !p.contains(".test.")
                    && !p.contains(".spec.")
                    && !p.contains("/__tests__/")
            })
            .cloned()
            .collect();
        fallback.sort();
        fallback
    }

    /// Map a resolved compiled artifact path (e.g. `packages/db/dist/invoice.d.ts`) back to its
    /// corresponding modified source file (`packages/db/src/invoice.ts`) when present in the diff.
    pub fn map_dist_to_source(
        &self,
        resolved_path: &str,
        known_paths: &std::collections::HashSet<String>,
    ) -> Vec<String> {
        if known_paths.contains(resolved_path) {
            return vec![resolved_path.to_string()];
        }
        for pkg in &self.packages {
            for build_dir in ["dist", "build", "lib", "out"] {
                let prefix = format!("{}/{build_dir}/", pkg.rel_dir);
                if let Some(rest) = resolved_path.strip_prefix(&prefix) {
                    let stem = rest
                        .trim_end_matches(".d.ts")
                        .trim_end_matches(".d.mts")
                        .trim_end_matches(".js")
                        .trim_end_matches(".mjs")
                        .trim_end_matches(".cjs");
                    for ext in [".ts", ".tsx", ".mts", ".js", ".jsx"] {
                        let cand = format!("{}/src/{stem}{ext}", pkg.rel_dir);
                        if known_paths.contains(&cand) {
                            return vec![cand];
                        }
                    }
                    // Fall back to all modified src files inside this workspace package.
                    let src_prefix = format!("{}/src/", pkg.rel_dir);
                    let mut all: Vec<String> = known_paths
                        .iter()
                        .filter(|p| {
                            p.starts_with(&src_prefix)
                                && !p.contains(".test.")
                                && !p.contains(".spec.")
                        })
                        .cloned()
                        .collect();
                    all.sort();
                    if !all.is_empty() {
                        return all;
                    }
                }
            }
        }
        Vec::new()
    }
}

fn split_package_specifier(spec: &str) -> (&str, Option<&str>) {
    if spec.starts_with('@') {
        let mut parts = spec.splitn(3, '/');
        let scope = parts.next().unwrap_or("");
        let name = parts.next().unwrap_or("");
        if name.is_empty() {
            return (spec, None);
        }
        let pkg_len = scope.len() + 1 + name.len();
        let rest = parts.next();
        (&spec[..pkg_len], rest)
    } else if let Some((pkg, rest)) = spec.split_once('/') {
        (pkg, Some(rest))
    } else {
        (spec, None)
    }
}

fn expand_workspace_glob(repo_root: &Path, pattern: &str) -> Vec<PathBuf> {
    let clean = pattern
        .trim()
        .trim_start_matches("./")
        .trim_end_matches('/')
        .replace('\\', "/");
    if let Some(prefix) = clean.strip_suffix("/*") {
        let base = repo_root.join(prefix);
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&base) {
            for entry in entries.flatten() {
                if entry.path().is_dir()
                    && entry.path().join("package.json").is_file()
                    && let Ok(rel) = entry.path().strip_prefix(repo_root)
                {
                    out.push(rel.to_path_buf());
                }
            }
        }
        out.sort();
        out
    } else if !clean.contains('*') && repo_root.join(&clean).join("package.json").is_file() {
        vec![PathBuf::from(clean)]
    } else {
        Vec::new()
    }
}
