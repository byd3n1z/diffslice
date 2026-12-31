use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use petgraph::graph::{DiGraph, NodeIndex};
use serde::{Deserialize, Serialize};

use crate::analysis::ast::{FileAnalysis, Language, analyze_source, group_hunks_safely};
use crate::analysis::go_resolver::GoResolver;
use crate::analysis::py_resolver::PyResolver;
use crate::analysis::ts_resolver::TsResolver;
use crate::config::RuntimeConfig;
use crate::git::diff::{FileDiff, FileStatus};

/// Architectural layer used for clean, human-readable slice ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
    Config = 0,
    Migrations = 1,
    Types = 2,
    Core = 3,
    Api = 4,
    Tests = 5,
    Docs = 6,
}

impl Layer {
    pub fn slug(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Migrations => "migrations",
            Self::Types => "types",
            Self::Core => "core",
            Self::Api => "api",
            Self::Tests => "tests",
            Self::Docs => "docs",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    Import,
    ConfigFirst,
    MigrationOrder,
    DeleteOrder,
    RenameLink,
    InFileOrder,
    SamePackage,
    TestTarget,
    ConftestFixture,
}

/// Atomic schedulable unit of change (usually a file, or an AST-isolated block group inside a
/// modified file).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangeUnit {
    pub id: usize,
    pub file_idx: usize,
    pub path: String,
    pub language: Language,
    pub layer: Layer,
    pub hunk_indices: Vec<usize>,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub defined_symbols: BTreeSet<String>,
    pub is_delete: bool,
}

impl ChangeUnit {
    pub fn churn(&self) -> usize {
        (self.added_lines + self.removed_lines).max(1)
    }
}

/// Dependency DAG over `ChangeUnit`s.
///
/// Edge direction: `A -> B` means **`A` must land in the same or an earlier slice than `B`**
/// (i.e., `B` depends on `A`).
pub struct DependencyGraph {
    pub units: Vec<ChangeUnit>,
    pub graph: DiGraph<usize, EdgeKind>,
    pub node_map: Vec<NodeIndex>,
    pub edge_count: usize,
    pub detected_languages: BTreeSet<Language>,
}

impl DependencyGraph {
    pub fn build(repo_root: &Path, file_diffs: &[FileDiff], cfg: &RuntimeConfig) -> Self {
        let mut known_paths: HashSet<String> = HashSet::new();
        for fd in file_diffs {
            known_paths.insert(fd.path.clone());
            if let FileStatus::Renamed { old_path } | FileStatus::Copied { old_path } = &fd.status {
                known_paths.insert(old_path.clone());
            }
        }

        let ts_resolver = TsResolver::new(repo_root, known_paths.clone());
        let py_resolver = PyResolver::new(repo_root, known_paths.clone(), &cfg.python_roots);
        let go_resolver = GoResolver::new(repo_root, &known_paths);

        let mut analyses: Vec<FileAnalysis> = Vec::with_capacity(file_diffs.len());
        let mut old_analyses: Vec<Option<FileAnalysis>> = Vec::with_capacity(file_diffs.len());
        let mut detected_languages = BTreeSet::new();

        for fd in file_diffs {
            let lang = Language::from_path(&fd.path);
            if lang != Language::Other {
                detected_languages.insert(lang);
            }
            let text = fd.new_text().or_else(|| fd.old_text()).unwrap_or("");
            analyses.push(analyze_source(&fd.path, text));

            let old_a = if matches!(fd.status, FileStatus::Modified) {
                fd.old_text().map(|t| analyze_source(&fd.path, t))
            } else {
                None
            };
            old_analyses.push(old_a);
        }

        // 1. Construct ChangeUnits (file-level or safe AST-isolated multi-unit for modified files).
        let mut units = Vec::new();
        let mut path_to_units: HashMap<String, Vec<usize>> = HashMap::new();
        let mut old_path_to_units: HashMap<String, Vec<usize>> = HashMap::new();

        for (file_idx, fd) in file_diffs.iter().enumerate() {
            let lang = Language::from_path(&fd.path);
            let analysis = &analyses[file_idx];
            let layer = classify_layer(&fd.path, analysis);
            let is_delete = matches!(fd.status, FileStatus::Deleted);

            let groups = if matches!(fd.status, FileStatus::Modified) && !fd.is_binary {
                group_hunks_safely(&fd.hunks, analysis, old_analyses[file_idx].as_ref())
            } else {
                vec![(0..fd.hunks.len()).collect()]
            };

            let groups = if groups.is_empty() {
                vec![Vec::new()]
            } else {
                groups
            };

            let multi_unit = groups.len() > 1;
            let mut file_unit_ids = Vec::new();

            for hunk_indices in groups {
                let (added_lines, removed_lines) = if !multi_unit {
                    (fd.added_lines, fd.removed_lines)
                } else {
                    let mut a = 0usize;
                    let mut r = 0usize;
                    for &hi in &hunk_indices {
                        if let Some(h) = fd.hunks.get(hi) {
                            a += h.added_lines();
                            r += h.removed_lines();
                        }
                    }
                    (a, r)
                };

                let defined_symbols = if !multi_unit {
                    analysis.defined_symbols.clone()
                } else {
                    collect_symbols_for_hunks(fd, &hunk_indices, analysis)
                };

                let id = units.len();
                units.push(ChangeUnit {
                    id,
                    file_idx,
                    path: fd.path.clone(),
                    language: lang,
                    layer,
                    hunk_indices,
                    added_lines,
                    removed_lines,
                    defined_symbols,
                    is_delete,
                });
                file_unit_ids.push(id);
            }

            path_to_units.insert(fd.path.clone(), file_unit_ids.clone());
            if let FileStatus::Renamed { old_path } = &fd.status {
                old_path_to_units.insert(old_path.clone(), file_unit_ids);
            }
        }

        // 2. Build petgraph DAG.
        let mut graph = DiGraph::<usize, EdgeKind>::with_capacity(units.len(), units.len() * 2);
        let node_map: Vec<NodeIndex> = (0..units.len()).map(|id| graph.add_node(id)).collect();
        let mut seen_edges: HashSet<(usize, usize)> = HashSet::new();

        let mut add_edge = |from: usize, to: usize, kind: EdgeKind| {
            if from != to && seen_edges.insert((from, to)) {
                graph.add_edge(node_map[from], node_map[to], kind);
            }
        };

        // 2a. Import & re-export dependency edges (`provider -> importer`) for TS/JS, Python, Go.
        for (file_idx, fd) in file_diffs.iter().enumerate() {
            let Some(importer_units) = path_to_units.get(&fd.path) else {
                continue;
            };
            let lang = Language::from_path(&fd.path);
            let analysis = &analyses[file_idx];

            for imp in &analysis.imports {
                let target_paths: Vec<String> = match lang {
                    Language::TypeScript | Language::JavaScript => ts_resolver
                        .resolve(&fd.path, &imp.specifier)
                        .into_iter()
                        .collect(),
                    Language::Python => py_resolver.resolve(&fd.path, imp),
                    Language::Go => go_resolver.resolve(&imp.specifier),
                    _ => Vec::new(),
                };

                for target_path in target_paths {
                    if let Some(provider_units) = path_to_units.get(&target_path) {
                        for &prov in provider_units {
                            for &imp_u in importer_units {
                                if units[prov].is_delete {
                                    add_edge(imp_u, prov, EdgeKind::DeleteOrder);
                                } else {
                                    add_edge(prov, imp_u, EdgeKind::Import);
                                }
                            }
                        }
                    }
                }
            }

            if let Some(old_text) = fd.old_text()
                && !matches!(fd.status, FileStatus::Deleted)
            {
                let old_analysis = old_analyses[file_idx]
                    .clone()
                    .unwrap_or_else(|| analyze_source(&fd.path, old_text));
                for imp in &old_analysis.imports {
                    let old_targets: Vec<String> = match lang {
                        Language::TypeScript | Language::JavaScript => ts_resolver
                            .resolve(&fd.path, &imp.specifier)
                            .into_iter()
                            .collect(),
                        Language::Python => py_resolver.resolve(&fd.path, imp),
                        Language::Go => go_resolver.resolve(&imp.specifier),
                        _ => Vec::new(),
                    };
                    for target in old_targets {
                        if let Some(del_units) = path_to_units.get(&target) {
                            for &du in del_units {
                                if units[du].is_delete {
                                    for &imp_u in importer_units {
                                        add_edge(imp_u, du, EdgeKind::DeleteOrder);
                                    }
                                }
                            }
                        }
                        if let Some(ren_units) = old_path_to_units.get(&target) {
                            for &ru in ren_units {
                                for &imp_u in importer_units {
                                    add_edge(ru, imp_u, EdgeKind::RenameLink);
                                }
                            }
                        }
                    }
                }
            }
        }

        // 2b. Go intra-package coupling: sibling `.go` files in the same package directory compile
        //     together and share unexported symbols; bind them so they don't split mid-package.
        for pkg_files in go_resolver.package_groups() {
            let pkg_unit_ids: Vec<usize> = pkg_files
                .iter()
                .filter_map(|p| path_to_units.get(p))
                .flatten()
                .copied()
                .collect();
            for pair in pkg_unit_ids.windows(2) {
                add_edge(pair[0], pair[1], EdgeKind::SamePackage);
                add_edge(pair[1], pair[0], EdgeKind::SamePackage);
            }
        }

        // 2c. Alembic & Django database migration chains (`parent_migration -> child_migration`),
        //     plus ordering migrations before ORM models/core queries.
        let mut alembic_rev_to_units: HashMap<String, Vec<usize>> = HashMap::new();
        let mut django_mig_to_units: HashMap<(String, String), Vec<usize>> = HashMap::new();
        for (file_idx, fd) in file_diffs.iter().enumerate() {
            let Some(u_ids) = path_to_units.get(&fd.path) else {
                continue;
            };
            if let Some(rev) = &analyses[file_idx].migration.alembic_revision {
                alembic_rev_to_units
                    .entry(rev.clone())
                    .or_default()
                    .extend(u_ids.iter().copied());
            }
            if let Some((app, mig_name)) = django_migration_key(&fd.path) {
                django_mig_to_units
                    .entry((app, mig_name))
                    .or_default()
                    .extend(u_ids.iter().copied());
            }
        }
        for (file_idx, fd) in file_diffs.iter().enumerate() {
            let Some(child_ids) = path_to_units.get(&fd.path) else {
                continue;
            };
            for down in &analyses[file_idx].migration.alembic_down_revisions {
                if let Some(parent_ids) = alembic_rev_to_units.get(down) {
                    for &p in parent_ids {
                        for &c in child_ids {
                            add_edge(p, c, EdgeKind::MigrationOrder);
                        }
                    }
                }
            }
            for dep in &analyses[file_idx].migration.django_dependencies {
                if let Some(parent_ids) = django_mig_to_units.get(dep) {
                    for &p in parent_ids {
                        for &c in child_ids {
                            add_edge(p, c, EdgeKind::MigrationOrder);
                        }
                    }
                }
            }
        }

        // 2d. Strict `ConfigFirst` ONLY for true build/dependency/compiler manifests (not Helm,
        //     OpenAPI, CI workflows, i18n JSON, or `testdata/`!).
        let manifest_units: Vec<usize> = units
            .iter()
            .filter(|u| u.layer == Layer::Config && is_build_manifest(&u.path))
            .map(|u| u.id)
            .collect();
        if !manifest_units.is_empty() {
            for u in &units {
                if u.layer != Layer::Config && u.layer != Layer::Docs {
                    for &cfg_u in &manifest_units {
                        if shares_workspace_scope(&units[cfg_u].path, &u.path) {
                            add_edge(cfg_u, u.id, EdgeKind::ConfigFirst);
                        }
                    }
                }
            }
        }

        // 2e. `conftest.py` -> all `test_*.py` / `*_test.py` in its directory subtree.
        let conftest_units: Vec<(usize, String)> = units
            .iter()
            .filter(|u| {
                Path::new(&u.path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case("conftest.py"))
            })
            .map(|u| {
                let dir = Path::new(&u.path)
                    .parent()
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                (u.id, dir)
            })
            .collect();
        for (cf_id, cf_dir) in &conftest_units {
            for u in &units {
                if u.id != *cf_id && u.layer == Layer::Tests && u.language == Language::Python {
                    let under_subtree =
                        cf_dir.is_empty() || u.path.starts_with(&format!("{cf_dir}/"));
                    if under_subtree {
                        add_edge(*cf_id, u.id, EdgeKind::ConftestFixture);
                    }
                }
            }
        }

        // 2f. Scoped test-to-source matching (same directory, sibling `__tests__/`, or matching
        //     relative package path — NEVER bare basename matching across unrelated workspaces!).
        for u in &units {
            if u.layer == Layer::Tests
                && let Some(stem) = test_target_stem(&u.path)
            {
                for cand in &units {
                    if cand.layer != Layer::Tests
                        && !cand.is_delete
                        && test_matches_source_scoped(&u.path, &cand.path, &stem)
                    {
                        add_edge(cand.id, u.id, EdgeKind::TestTarget);
                        if cfg.colocate_tests {
                            add_edge(u.id, cand.id, EdgeKind::TestTarget);
                        }
                    }
                }
            }
        }

        // 2g. Preserve top-to-bottom declaration order for split units inside the same file.
        for file_units in path_to_units.values() {
            if file_units.len() > 1 {
                for pair in file_units.windows(2) {
                    add_edge(pair[0], pair[1], EdgeKind::InFileOrder);
                }
            }
        }

        let edge_count = graph.edge_count();
        Self {
            units,
            graph,
            node_map,
            edge_count,
            detected_languages,
        }
    }

    /// Direct dependencies of `unit_id` (units that must precede or co-locate with `unit_id`).
    pub fn predecessors(&self, unit_id: usize) -> Vec<usize> {
        self.graph
            .neighbors_directed(self.node_map[unit_id], petgraph::Direction::Incoming)
            .map(|n| self.graph[n])
            .collect()
    }

    /// Direct dependents of `unit_id` (units that depend on `unit_id`).
    pub fn successors(&self, unit_id: usize) -> Vec<usize> {
        self.graph
            .neighbors_directed(self.node_map[unit_id], petgraph::Direction::Outgoing)
            .map(|n| self.graph[n])
            .collect()
    }
}

fn collect_symbols_for_hunks(
    fd: &FileDiff,
    hunk_indices: &[usize],
    analysis: &FileAnalysis,
) -> BTreeSet<String> {
    let mut syms = BTreeSet::new();
    for &hi in hunk_indices {
        if let Some(h) = fd.hunks.get(hi) {
            let h_end = h.after_end.max(h.after_start + 1);
            for blk in &analysis.blocks {
                if h.after_start < blk.end_line && blk.start_line < h_end {
                    for s in &blk.defined_symbols {
                        syms.insert(s.clone());
                    }
                }
            }
        }
    }
    syms
}

pub fn is_build_manifest(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let file_name = Path::new(&lower)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    matches!(
        file_name,
        "package.json"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "pnpm-workspace.yaml"
            | "yarn.lock"
            | "bun.lock"
            | "bun.lockb"
            | "pyproject.toml"
            | "uv.lock"
            | "poetry.lock"
            | "requirements.txt"
            | "cargo.toml"
            | "cargo.lock"
            | "go.mod"
            | "go.sum"
            | "go.work"
            | "tsconfig.json"
            | "jsconfig.json"
            | "turbo.json"
    ) || file_name.starts_with("tsconfig.")
}

fn shares_workspace_scope(manifest_path: &str, target_path: &str) -> bool {
    let manifest_dir = Path::new(manifest_path)
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    manifest_dir.is_empty() || target_path.starts_with(&format!("{manifest_dir}/"))
}

pub fn classify_layer(path: &str, analysis: &FileAnalysis) -> Layer {
    let lower = path.to_ascii_lowercase();
    let file_name = Path::new(&lower)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");

    // 1. True build/dependency/compiler manifests -> Config
    if is_build_manifest(path) {
        return Layer::Config;
    }

    // 2. Database migrations & schema files -> Migrations (ordered before Types/Core!)
    if lower.contains("alembic/versions/")
        || lower.contains("/migrations/")
        || lower.starts_with("migrations/")
        || lower.ends_with(".sql")
        || lower.ends_with(".prisma")
        || analysis.migration.alembic_revision.is_some()
        || !analysis.migration.django_dependencies.is_empty()
    {
        return Layer::Migrations;
    }

    // 3. Docs, CI workflows, Helm/K8s/OpenAPI specs -> Docs (late layer, NOT blocking Slice 1!)
    if lower.ends_with(".md")
        || lower.ends_with(".mdx")
        || lower.ends_with(".rst")
        || lower.starts_with("docs/")
        || lower.starts_with(".github/")
        || file_name == ".gitlab-ci.yml"
        || lower.starts_with("deploy/")
        || lower.starts_with("helm/")
        || lower.starts_with("k8s/")
        || file_name.contains("openapi")
    {
        return Layer::Docs;
    }

    // 4. Tests & test fixtures (`testdata/`, `*_fixtures/`, `.stories.*`)
    if lower.starts_with("tests/")
        || lower.starts_with("test/")
        || lower.contains("/tests/")
        || lower.contains("/__tests__/")
        || lower.contains("/testdata/")
        || lower.starts_with("testdata/")
        || lower.contains("_fixtures/")
        || lower.contains("/fixtures/")
        || file_name.starts_with("test_")
        || file_name.contains(".test.")
        || file_name.contains(".spec.")
        || file_name.contains(".stories.")
        || file_name.ends_with("_test.py")
        || file_name.ends_with("_test.go")
        || file_name == "conftest.py"
    {
        return Layer::Tests;
    }

    // 5. Types, schemas, models, GraphQL, serializers
    if analysis.is_mostly_types
        || lower.ends_with(".d.ts")
        || lower.ends_with(".graphql")
        || lower.ends_with(".gql")
        || lower.contains("/types/")
        || lower.contains("/models/")
        || lower.contains("/schemas/")
        || lower.contains("/schema")
        || file_name.starts_with("types.")
        || file_name.starts_with("models.")
        || file_name.starts_with("schema.")
        || file_name.starts_with("schemas.")
        || file_name.starts_with("serializers.")
        || file_name.starts_with("dto.")
        || file_name.starts_with("entities.")
        || file_name.starts_with("interfaces.")
    {
        return Layer::Types;
    }

    // 6. API, routers, Next.js App Router, CLI entrypoints (`index.ts` is NOT blindly Api!)
    if lower.contains("/api/")
        || lower.contains("/routes/")
        || lower.contains("/routers/")
        || lower.contains("/controllers/")
        || lower.contains("/handlers/")
        || lower.contains("/endpoints/")
        || lower.contains("/components/")
        || lower.contains("/pages/")
        || lower.contains("/views/")
        || lower.contains("/cli/")
        || lower.contains("/cmd/")
        || lower.starts_with("cmd/")
        || file_name.starts_with("route.")
        || file_name.starts_with("routes.")
        || file_name.starts_with("router.")
        || file_name.starts_with("handler")
        || file_name.starts_with("controller")
        || matches!(
            file_name,
            "main.ts"
                | "main.py"
                | "main.go"
                | "server.ts"
                | "server.go"
                | "app.py"
                | "urls.py"
                | "asgi.py"
                | "wsgi.py"
                | "page.tsx"
                | "page.ts"
                | "layout.tsx"
                | "layout.ts"
                | "actions.ts"
        )
    {
        return Layer::Api;
    }

    Layer::Core
}

fn django_migration_key(path: &str) -> Option<(String, String)> {
    let lower = path.replace('\\', "/");
    let parts: Vec<&str> = lower.split('/').collect();
    let mig_pos = parts.iter().position(|&p| p == "migrations")?;
    if mig_pos == 0 || mig_pos + 1 >= parts.len() {
        return None;
    }
    let app = parts[mig_pos - 1].to_string();
    let file_stem = Path::new(parts[mig_pos + 1])
        .file_stem()?
        .to_str()?
        .to_string();
    if file_stem == "__init__" {
        return None;
    }
    Some((app, file_stem))
}

fn test_target_stem(path: &str) -> Option<String> {
    let name = Path::new(path).file_name()?.to_str()?;
    for suffix in [
        ".test.ts",
        ".test.tsx",
        ".test.mts",
        ".spec.ts",
        ".spec.tsx",
        ".spec.mts",
        ".test.js",
        ".test.jsx",
        ".spec.js",
        ".spec.jsx",
        "_test.py",
        "_test.go",
    ] {
        if let Some(stem) = name.strip_suffix(suffix) {
            return Some(stem.to_ascii_lowercase());
        }
    }
    if let Some(rest) = name.strip_prefix("test_")
        && let Some(stem) = rest.strip_suffix(".py")
    {
        return Some(stem.to_ascii_lowercase());
    }
    None
}

/// Scoped test-to-source matching preventing cross-workspace false positives (e.g. `billing/views.py`
/// vs `orders/views.py` or `apps/web/.../page.tsx` vs `apps/admin/.../page.tsx`).
fn test_matches_source_scoped(test_path: &str, src_path: &str, stem: &str) -> bool {
    let src_stem = Path::new(src_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if src_stem != stem {
        return false;
    }

    let test_dir = Path::new(test_path)
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let src_dir = Path::new(src_path)
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();

    // 1. Same directory (e.g., Go `foo_test.go` & `foo.go`, TS `foo.test.ts` & `foo.ts`).
    if test_dir == src_dir {
        return true;
    }

    // 2. Sibling `__tests__` or `tests` subdirectory inside the source directory.
    if test_dir.strip_suffix("/__tests__") == Some(src_dir.as_str())
        || test_dir.strip_suffix("/tests") == Some(src_dir.as_str())
    {
        return true;
    }

    // 3. Top-level `tests/...` mirroring `src/...` or `app/...`: require same workspace prefix
    //    (e.g., `packages/a/tests/...` only matches `packages/a/...`) and avoid ambiguous generic
    //    names like `index`, `page`, `views`, `handler`, `main` when directories don't match.
    let is_ambiguous_stem = matches!(
        stem,
        "index" | "page" | "layout" | "views" | "models" | "routes" | "handler" | "main" | "app"
    );
    if is_ambiguous_stem {
        return false;
    }

    workspace_root_prefix(test_path) == workspace_root_prefix(src_path)
}

pub fn workspace_root_prefix(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() >= 2
        && matches!(
            parts[0],
            "packages" | "apps" | "services" | "libs" | "crates" | "modules"
        )
    {
        format!("{}/{}", parts[0], parts[1])
    } else {
        String::new()
    }
}
