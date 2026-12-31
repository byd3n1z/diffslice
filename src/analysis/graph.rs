use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use petgraph::graph::{DiGraph, NodeIndex};
use serde::{Deserialize, Serialize};

use crate::analysis::ast::{FileAnalysis, Language, analyze_source, group_hunks_safely};
use crate::analysis::py_resolver::PyResolver;
use crate::analysis::ts_resolver::TsResolver;
use crate::git::diff::{FileDiff, FileStatus};

/// Architectural layer used for clean, human-readable slice ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
    Config = 0,
    Types = 1,
    Core = 2,
    Api = 3,
    Tests = 4,
    Docs = 5,
}

impl Layer {
    pub fn slug(self) -> &'static str {
        match self {
            Self::Config => "config",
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
    DeleteOrder,
    RenameLink,
    InFileOrder,
    TestTarget,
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
    pub fn build(repo_root: &Path, file_diffs: &[FileDiff], colocate_tests: bool) -> Self {
        let mut known_paths: HashSet<String> = HashSet::new();
        for fd in file_diffs {
            known_paths.insert(fd.path.clone());
            if let FileStatus::Renamed { old_path } | FileStatus::Copied { old_path } = &fd.status {
                known_paths.insert(old_path.clone());
            }
        }

        let ts_resolver = TsResolver::new(repo_root, known_paths.clone());
        let py_resolver = PyResolver::new(known_paths);

        let mut analyses: Vec<FileAnalysis> = Vec::with_capacity(file_diffs.len());
        let mut detected_languages = BTreeSet::new();

        for fd in file_diffs {
            let lang = Language::from_path(&fd.path);
            if lang != Language::Other {
                detected_languages.insert(lang);
            }
            let text = fd.new_text().or_else(|| fd.old_text()).unwrap_or("");
            analyses.push(analyze_source(&fd.path, text));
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
                group_hunks_safely(&fd.hunks, analysis)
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

        // 2a. Import & re-export dependency edges (`provider -> importer`).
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
                    _ => Vec::new(),
                };

                for target_path in target_paths {
                    if let Some(provider_units) = path_to_units.get(&target_path) {
                        for &prov in provider_units {
                            for &imp_u in importer_units {
                                if units[prov].is_delete {
                                    // Removing references must land before deleting the target file.
                                    add_edge(imp_u, prov, EdgeKind::DeleteOrder);
                                } else {
                                    add_edge(prov, imp_u, EdgeKind::Import);
                                }
                            }
                        }
                    }
                }
            }

            // Check deleted-file importers (if a file previously imported a now-deleted or renamed
            // file, ensure its cleanup lands before deletion or alongside rename).
            if let Some(old_text) = fd.old_text()
                && !matches!(fd.status, FileStatus::Deleted)
            {
                let old_analysis = analyze_source(&fd.path, old_text);
                for imp in &old_analysis.imports {
                    let old_targets: Vec<String> = match lang {
                        Language::TypeScript | Language::JavaScript => ts_resolver
                            .resolve(&fd.path, &imp.specifier)
                            .into_iter()
                            .collect(),
                        Language::Python => py_resolver.resolve(&fd.path, imp),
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

        // 2b. Config / lockfile priority: config units precede non-config code units.
        let config_units: Vec<usize> = units
            .iter()
            .filter(|u| u.layer == Layer::Config)
            .map(|u| u.id)
            .collect();
        if !config_units.is_empty() {
            for u in &units {
                if u.layer != Layer::Config && u.layer != Layer::Docs {
                    for &cfg in &config_units {
                        add_edge(cfg, u.id, EdgeKind::ConfigFirst);
                    }
                }
            }
        }

        // 2c. Test-to-source heuristic matching (`foo.test.ts` -> `foo.ts`, `test_foo.py` -> `foo.py`).
        for u in &units {
            if u.layer == Layer::Tests
                && let Some(stem) = test_target_stem(&u.path)
            {
                for cand in &units {
                    if cand.layer != Layer::Tests
                        && !cand.is_delete
                        && file_matches_stem(&cand.path, &stem)
                    {
                        add_edge(cand.id, u.id, EdgeKind::TestTarget);
                        if colocate_tests {
                            // Bidirectional edge binds test to source SCC when `--colocate-tests` is active.
                            add_edge(u.id, cand.id, EdgeKind::TestTarget);
                        }
                    }
                }
            }
        }

        // 2d. Preserve top-to-bottom declaration order for split units inside the same file
        //     so earlier definitions in a file are available to later declarations.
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

pub fn classify_layer(path: &str, analysis: &FileAnalysis) -> Layer {
    let lower = path.to_ascii_lowercase();
    let file_name = Path::new(&lower)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");

    // Config & lockfiles
    if matches!(
        file_name,
        "package.json"
            | "package-lock.json"
            | "pnpm-lock.yaml"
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
            | "tsconfig.json"
            | "jsconfig.json"
    ) || file_name.starts_with("tsconfig.")
        || lower.ends_with(".toml")
        || lower.ends_with(".yaml")
        || lower.ends_with(".yml")
        || lower.ends_with(".json") && !lower.contains("fixture") && !lower.contains("mock")
    {
        return Layer::Config;
    }

    // Docs
    if lower.ends_with(".md")
        || lower.ends_with(".mdx")
        || lower.ends_with(".rst")
        || lower.starts_with("docs/")
    {
        return Layer::Docs;
    }

    // Tests
    if lower.starts_with("tests/")
        || lower.starts_with("test/")
        || lower.contains("/tests/")
        || lower.contains("/__tests__/")
        || file_name.starts_with("test_")
        || file_name.contains(".test.")
        || file_name.contains(".spec.")
        || file_name.ends_with("_test.py")
        || file_name.ends_with("_test.go")
        || file_name == "conftest.py"
    {
        return Layer::Tests;
    }

    // Types / schemas / models
    if analysis.is_mostly_types
        || lower.ends_with(".d.ts")
        || lower.contains("/types/")
        || lower.contains("/models/")
        || lower.contains("/schema")
        || file_name.starts_with("types.")
        || file_name.starts_with("models.")
        || file_name.starts_with("schema.")
        || file_name.starts_with("interfaces.")
    {
        return Layer::Types;
    }

    // API / UI / CLI / Entrypoints
    if lower.contains("/api/")
        || lower.contains("/routes/")
        || lower.contains("/controllers/")
        || lower.contains("/handlers/")
        || lower.contains("/endpoints/")
        || lower.contains("/components/")
        || lower.contains("/pages/")
        || lower.contains("/views/")
        || lower.contains("/cli/")
        || file_name.starts_with("route")
        || file_name.starts_with("handler")
        || file_name.starts_with("controller")
        || file_name == "main.ts"
        || file_name == "main.py"
        || file_name == "index.ts"
        || file_name == "server.ts"
        || file_name == "app.py"
    {
        return Layer::Api;
    }

    Layer::Core
}

fn test_target_stem(path: &str) -> Option<String> {
    let name = Path::new(path).file_name()?.to_str()?;
    for suffix in [
        ".test.ts",
        ".test.tsx",
        ".spec.ts",
        ".spec.tsx",
        ".test.js",
        ".spec.js",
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

fn file_matches_stem(path: &str, stem: &str) -> bool {
    Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase() == stem)
        .unwrap_or(false)
}
