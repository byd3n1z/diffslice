use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use regex::Regex;

use crate::analysis::ast::{FileAnalysis, Language};

/// Pure-Rust Java & Kotlin module/package resolver mapping `import com.acme.billing.Invoice`
/// and wildcard `import com.acme.billing.*` across Gradle/Maven multi-module repos.
pub struct JvmResolver {
    fqn_to_paths: HashMap<String, Vec<String>>,
    pkg_to_paths: HashMap<String, Vec<String>>,
}

impl JvmResolver {
    pub fn build(paths_and_analyses: &[(&str, &FileAnalysis)]) -> Self {
        let mut fqn_to_paths: HashMap<String, Vec<String>> = HashMap::new();
        let mut pkg_to_paths: HashMap<String, Vec<String>> = HashMap::new();

        for &(path, analysis) in paths_and_analyses {
            let lang = Language::from_path(path);
            if !matches!(lang, Language::Java | Language::Kotlin) {
                continue;
            }
            let Some(pkg) = analysis.package_name.as_deref() else {
                continue;
            };
            pkg_to_paths
                .entry(pkg.to_string())
                .or_default()
                .push(path.to_string());
            for sym in &analysis.defined_symbols {
                let fqn = format!("{pkg}.{sym}");
                fqn_to_paths.entry(fqn).or_default().push(path.to_string());
            }
            if let Some(stem) = Path::new(path).file_stem().and_then(|s| s.to_str()) {
                let fqn = format!("{pkg}.{stem}");
                let entry = fqn_to_paths.entry(fqn).or_default();
                if !entry.iter().any(|p| p == path) {
                    entry.push(path.to_string());
                }
            }
        }

        Self {
            fqn_to_paths,
            pkg_to_paths,
        }
    }

    pub fn resolve(&self, from_path: &str, import_spec: &str) -> Vec<String> {
        let clean = import_spec
            .trim()
            .trim_start_matches("static ")
            .trim_end_matches(';')
            .trim();
        let mut hits = Vec::new();
        if let Some(pkg) = clean.strip_suffix(".*") {
            if let Some(ps) = self.pkg_to_paths.get(pkg) {
                for p in ps {
                    if p != from_path && !hits.contains(p) {
                        hits.push(p.clone());
                    }
                }
            }
            return hits;
        }
        if let Some(ps) = self.fqn_to_paths.get(clean) {
            for p in ps {
                if p != from_path && !hits.contains(p) {
                    hits.push(p.clone());
                }
            }
        }
        // Static member import: `com.acme.billing.Tax.RATE` -> look up parent class `com.acme.billing.Tax`
        if hits.is_empty()
            && let Some((parent, _)) = clean.rsplit_once('.')
            && let Some(ps) = self.fqn_to_paths.get(parent)
        {
            for p in ps {
                if p != from_path && !hits.contains(p) {
                    hits.push(p.clone());
                }
            }
        }
        hits
    }

    /// Return sibling modified files in the same Java/Kotlin package (same-package visibility
    /// requires no explicit `import` statement!).
    pub fn same_package_peers(&self, from_path: &str, pkg: &str) -> Vec<String> {
        self.pkg_to_paths
            .get(pkg)
            .map(|ps| {
                ps.iter()
                    .filter(|p| p.as_str() != from_path)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Pure-Rust C# / .NET resolver mapping `using Acme.Billing;` namespaces and `.csproj`
/// `<ProjectReference>` links across modified `.cs` files.
pub struct DotnetResolver {
    ns_to_paths: HashMap<String, Vec<String>>,
    /// Map `<project_dir>` -> referenced `<dep_project_dir>`s from `.csproj` `<ProjectReference>`.
    csproj_deps: BTreeMap<String, BTreeSet<String>>,
}

impl DotnetResolver {
    pub fn build(repo_root: &Path, paths_and_analyses: &[(&str, &FileAnalysis)]) -> Self {
        let mut ns_to_paths: HashMap<String, Vec<String>> = HashMap::new();
        for &(path, analysis) in paths_and_analyses {
            if Language::from_path(path) != Language::CSharp {
                continue;
            }
            if let Some(ns) = analysis.package_name.as_deref() {
                ns_to_paths
                    .entry(ns.to_string())
                    .or_default()
                    .push(path.to_string());
            }
        }
        let csproj_deps = discover_csproj_references(repo_root);
        Self {
            ns_to_paths,
            csproj_deps,
        }
    }

    pub fn resolve_using(&self, from_path: &str, using_spec: &str) -> Vec<String> {
        let clean = using_spec
            .trim()
            .trim_start_matches("static ")
            .trim_end_matches(';')
            .trim();
        let mut hits = Vec::new();
        if let Some(ps) = self.ns_to_paths.get(clean) {
            for p in ps {
                if p != from_path && !hits.contains(p) {
                    hits.push(p.clone());
                }
            }
        }
        hits
    }

    pub fn project_dependencies_for_dir(&self, dir: &str) -> Vec<String> {
        self.csproj_deps
            .get(dir)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }
}

fn discover_csproj_references(repo_root: &Path) -> BTreeMap<String, BTreeSet<String>> {
    let mut deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let ref_re =
        Regex::new(r#"<ProjectReference\s+[^>]*Include\s*=\s*"([^"]+)""#).expect("valid regex");
    let mut stack = vec![repo_root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for ent in entries.flatten() {
            let p = ent.path();
            let name = ent.file_name();
            let name_str = name.to_string_lossy();
            if p.is_dir() {
                if !matches!(
                    name_str.as_ref(),
                    ".git" | "bin" | "obj" | "node_modules" | "target" | ".venv"
                ) {
                    stack.push(p);
                }
            } else if name_str.ends_with(".csproj")
                && let Ok(xml) = std::fs::read_to_string(&p)
            {
                let proj_dir = p
                    .parent()
                    .and_then(|d| d.strip_prefix(repo_root).ok())
                    .map(|d| d.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                for cap in ref_re.captures_iter(&xml) {
                    let raw_rel = cap[1].replace('\\', "/");
                    let target = p.parent().unwrap_or(repo_root).join(&raw_rel);
                    if let Some(target_dir) = target.parent() {
                        let norm_target = normalize_clean_rel(repo_root, target_dir);
                        if !norm_target.is_empty() && norm_target != proj_dir {
                            deps.entry(proj_dir.clone())
                                .or_default()
                                .insert(norm_target);
                        }
                    }
                }
            }
        }
    }
    deps
}

fn normalize_clean_rel(repo_root: &Path, path: &Path) -> String {
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            std::path::Component::ParentDir => {
                parts.pop();
            }
            std::path::Component::CurDir => {}
            other => parts.push(other),
        }
    }
    let clean: std::path::PathBuf = parts.iter().collect();
    clean
        .strip_prefix(repo_root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default()
}

/// Cross-language schema resolver linking `.proto`, `schema.prisma`, and `.graphql` files to:
/// 1. Other modified `.proto` schemas (`import "common/money.proto"`).
/// 2. Downstream TS/Python/Go/Rust/JVM/C# files importing generated client packages (`@prisma/client`,
///    `proto`, `pb`, `__generated__`, or referencing schema-defined model/message symbols).
pub struct SchemaResolver {
    known_paths: HashSet<String>,
    schema_files: Vec<(String, BTreeSet<String>)>,
}

impl SchemaResolver {
    pub fn build(
        known_paths: HashSet<String>,
        paths_and_analyses: &[(&str, &FileAnalysis)],
    ) -> Self {
        let mut schema_files = Vec::new();
        for &(path, analysis) in paths_and_analyses {
            if Language::from_path(path) == Language::Schema {
                schema_files.push((path.to_string(), analysis.defined_symbols.clone()));
            }
        }
        Self {
            known_paths,
            schema_files,
        }
    }

    pub fn resolve_proto_import(&self, from_path: &str, import_spec: &str) -> Vec<String> {
        let clean = import_spec.trim().trim_matches('"').replace('\\', "/");
        if self.known_paths.contains(&clean) && clean != from_path {
            return vec![clean];
        }
        let mut matches: Vec<_> = self
            .known_paths
            .iter()
            .filter(|p| *p != from_path && p.ends_with(&format!("/{clean}")))
            .cloned()
            .collect();
        matches.sort();
        matches
    }

    /// Return modified schema files that a non-schema code file appears to consume via generated
    /// code imports (e.g. `@prisma/client`, `.../pb`, `.../proto`, `.../__generated__`).
    pub fn matching_schemas_for_code_file(
        &self,
        consumer: &str,
        analysis: &FileAnalysis,
        rules: &[crate::config::CodegenRule],
    ) -> Vec<String> {
        if self.schema_files.is_empty() {
            return Vec::new();
        }
        let mut hits = Vec::new();
        for (schema_path, _syms) in &self.schema_files {
            let mappings: Vec<_> = rules
                .iter()
                .filter(|rule| crate::config::path_matches_rule_pattern(schema_path, &rule.source))
                .collect();
            if !mappings.is_empty() {
                if mappings.iter().any(|rule| {
                    rule.outputs
                        .iter()
                        .any(|output| crate::config::path_matches_rule_pattern(consumer, output))
                }) {
                    hits.push(schema_path.clone());
                }
                continue;
            }
            let scope = super::graph::workspace_root_prefix(schema_path);
            let dest = super::graph::workspace_root_prefix(consumer);
            if !scope.is_empty() && !dest.is_empty() && scope != dest {
                continue;
            }
            let lower = schema_path.to_ascii_lowercase();
            let stem = Path::new(&lower)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let matched = analysis.imports.iter().any(|imp| {
                let s = imp.specifier.to_ascii_lowercase();
                if lower.ends_with(".prisma") {
                    s.contains("@prisma/client") || s.contains("prisma")
                } else if lower.ends_with(".proto") {
                    s.contains("/pb")
                        || s.contains("proto")
                        || (!stem.is_empty() && s.contains(stem))
                } else if lower.ends_with(".graphql") || lower.ends_with(".gql") {
                    s.contains("generated")
                        || s.contains("graphql")
                        || (!stem.is_empty() && s.contains(stem))
                } else {
                    false
                }
            });
            if matched && !hits.contains(schema_path) {
                hits.push(schema_path.clone());
            }
        }
        hits
    }
}
