use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use petgraph::graph::{DiGraph, NodeIndex};
use serde::{Deserialize, Serialize};

use crate::analysis::ast::{
    FileAnalysis, Language, analyze_source, group_hunks_import_aware, split_added_file_blocks,
};
use crate::analysis::enterprise_resolvers::{DotnetResolver, JvmResolver, SchemaResolver};
use crate::analysis::go_resolver::GoResolver;
use crate::analysis::imports::extract_referenced_identifiers;
use crate::analysis::py_resolver::PyResolver;
use crate::analysis::rust_resolver::RustResolver;
use crate::analysis::ts_resolver::TsResolver;
use crate::analysis::workspace::WorkspaceMap;
use crate::config::{RuntimeConfig, path_matches_rule_pattern};
use crate::git::diff::{FileDiff, FileStatus, split_lines_exact};
use crate::git::{GitRepo, ResolvedRange};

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
    BarrelBridge,
    RustModDecl,
    ConfigFirst,
    MigrationOrder,
    DeleteOrder,
    RenameLink,
    InFileOrder,
    InFileSymbol,
    SamePackage,
    TestTarget,
    ConftestFixture,
    RuleGroup,
    SchemaCodegen,
    ProjectRef,
}

impl EdgeKind {
    pub fn is_hard(self) -> bool {
        !matches!(
            self,
            Self::ConfigFirst | Self::TestTarget | Self::ConftestFixture | Self::SchemaCodegen
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::BarrelBridge => "barrel-reexport",
            Self::RustModDecl => "rust-mod",
            Self::ConfigFirst => "config-manifest",
            Self::MigrationOrder => "migration-chain",
            Self::DeleteOrder => "delete-order",
            Self::RenameLink => "rename-link",
            Self::InFileOrder => "in-file-order",
            Self::InFileSymbol => "in-file-symbol",
            Self::SamePackage => "same-go-package",
            Self::TestTarget => "test-target",
            Self::ConftestFixture => "conftest-fixture",
            Self::RuleGroup => "config-rule",
            Self::SchemaCodegen => "schema-codegen",
            Self::ProjectRef => "project-ref",
        }
    }
}

/// Atomic schedulable unit of change (usually a file, an AST-isolated block group inside a
/// modified file, or a progressive AST chunk of a newly added file under `--split-new-files`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangeUnit {
    pub id: usize,
    pub file_idx: usize,
    pub path: String,
    pub language: Language,
    pub layer: Layer,
    pub hunk_indices: Vec<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added_block_indices: Vec<usize>,
    #[serde(default)]
    pub uses_import_ledger: bool,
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
    pub codeowners: super::codeowners::CodeOwnersMap,
    pub warnings: Vec<String>,
    pub units: Vec<ChangeUnit>,
    pub analyses: Vec<FileAnalysis>,
    pub old_analyses: Vec<Option<FileAnalysis>>,
    pub graph: DiGraph<usize, EdgeKind>,
    pub node_map: Vec<NodeIndex>,
    pub edge_reasons: BTreeMap<(usize, usize), String>,
    pub edge_count: usize,
    pub detected_languages: BTreeSet<Language>,
}

impl DependencyGraph {
    pub fn build(
        repo: &GitRepo,
        range: &ResolvedRange,
        file_diffs: &[FileDiff],
        cfg: &RuntimeConfig,
    ) -> crate::error::Result<Self> {
        use super::tree_view::TreeView;
        let target = TreeView::open(repo, &range.target_tree)?;
        // A pure addition has no old imports or deleted paths to resolve.
        // Trusted base ownership still needs the actual base manifests.
        let base = if cfg.base_owners
            || file_diffs
                .iter()
                .any(|fd| !matches!(fd.status, FileStatus::Added))
        {
            TreeView::open(repo, &range.base_tree)?
        } else {
            TreeView::empty()?
        };
        let owners_root = if cfg.base_owners {
            base.root()
        } else {
            target.root()
        };
        let mut codeowners = super::codeowners::CodeOwnersMap::load(owners_root);
        if !cfg.base_owners
            && file_diffs
                .iter()
                .any(|fd| matches!(fd.status, FileStatus::Deleted))
        {
            let old = super::codeowners::CodeOwnersMap::load(base.root());
            for fd in file_diffs
                .iter()
                .filter(|fd| matches!(fd.status, FileStatus::Deleted))
            {
                codeowners.deleted_path(&old, &fd.path);
            }
            for warning in old.warnings {
                if !codeowners.warnings.contains(&warning) {
                    codeowners.warnings.push(format!("base tree: {warning}"));
                }
            }
        }
        let mut warnings = codeowners.warnings.clone();
        let target_ts_resolver = TsResolver::new(
            repo,
            &range.target_tree,
            HashMap::new(),
            target.paths.clone(),
            WorkspaceMap::discover(target.root()),
            cfg.link_paths.clone(),
        );
        let base_ts_resolver = TsResolver::new(
            repo,
            &range.base_tree,
            HashMap::new(),
            base.paths.clone(),
            WorkspaceMap::discover(base.root()),
            cfg.link_paths.clone(),
        );
        let python_paths = |tree: &TreeView| {
            tree.paths
                .iter()
                .filter(|path| {
                    path.ends_with(".py")
                        || path.ends_with(".pyi")
                        || path.ends_with("pyproject.toml")
                })
                .cloned()
                .collect()
        };
        let rust_paths = |tree: &TreeView| {
            tree.paths
                .iter()
                .filter(|path| path.ends_with(".rs"))
                .cloned()
                .collect()
        };
        let py_resolver = PyResolver::new(target.root(), python_paths(&target), &cfg.python_roots);
        let go_resolver = GoResolver::new(target.root(), &target.paths);
        let rust_resolver = RustResolver::new(target.root(), rust_paths(&target));
        let base_py = PyResolver::new(base.root(), python_paths(&base), &cfg.python_roots);
        let base_go = GoResolver::new(base.root(), &base.paths);
        let base_rust = RustResolver::new(base.root(), rust_paths(&base));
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

            let old_a = if !matches!(fd.status, FileStatus::Added) {
                fd.old_text().map(|t| analyze_source(&fd.path, t))
            } else {
                None
            };
            if let Some(reason) = analyses
                .last()
                .and_then(|a| a.fallback_reason)
                .or_else(|| old_a.as_ref().and_then(|a| a.fallback_reason))
            {
                warnings.push(format!("{}: {reason}, kept as one unit", fd.path));
            }
            old_analyses.push(old_a);
        }

        let paths_and_analyses: Vec<(&str, &FileAnalysis)> = file_diffs
            .iter()
            .zip(analyses.iter())
            .map(|(fd, a)| (fd.path.as_str(), a))
            .collect();
        let jvm_resolver = JvmResolver::build(&paths_and_analyses);
        let dotnet_resolver = DotnetResolver::build(target.root(), &paths_and_analyses);
        let schema_resolver = SchemaResolver::build(
            target
                .paths
                .iter()
                .filter(|p| p.ends_with(".proto"))
                .cloned()
                .collect(),
            &paths_and_analyses,
        );

        // 1. Construct ChangeUnits (import-aware intra-file splitting + optional `--split-new-files`).
        let mut units = Vec::new();
        let mut path_to_units: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut old_path_to_units: HashMap<String, Vec<usize>> = HashMap::new();
        let mut unit_referenced_idents: Vec<BTreeSet<String>> = Vec::new();

        for (file_idx, fd) in file_diffs.iter().enumerate() {
            let lang = Language::from_path(&fd.path);
            let analysis = &analyses[file_idx];
            let mut layer = classify_layer(&fd.path, analysis);
            // Honor declarative `.diffslice.toml` `[[rules]]` layer overrides.
            for rule in &cfg.rules {
                if let Some(override_layer) = rule.layer
                    && rule
                        .paths
                        .iter()
                        .any(|pat| path_matches_rule_pattern(&fd.path, pat))
                {
                    layer = override_layer;
                    break;
                }
            }
            let is_delete = matches!(fd.status, FileStatus::Deleted);
            let mut file_unit_ids = Vec::new();

            if cfg.split_new_files
                && analysis.fallback_reason.is_none()
                && matches!(fd.status, FileStatus::Added)
                && !fd.is_binary
                && let Some(new_text) = fd.new_text()
            {
                let lines = split_lines_exact(new_text);
                let added_groups =
                    split_added_file_blocks(lang, analysis, lines.len(), cfg.max_loc);
                if added_groups.len() > 1 {
                    for blk_indices in added_groups {
                        let mut added = 0usize;
                        let mut syms = BTreeSet::new();
                        let mut chunk_text = String::new();
                        for &bi in &blk_indices {
                            if let Some(b) = analysis.blocks.get(bi) {
                                let s = b.start_line.min(lines.len());
                                let e = b.end_line.min(lines.len());
                                added += e.saturating_sub(s);
                                for line in &lines[s..e] {
                                    chunk_text.push_str(line);
                                }
                                for sym in &b.defined_symbols {
                                    syms.insert(sym.clone());
                                }
                            }
                        }
                        let refs = extract_referenced_identifiers(lang, &chunk_text);
                        let id = units.len();
                        units.push(ChangeUnit {
                            id,
                            file_idx,
                            path: fd.path.clone(),
                            language: lang,
                            layer,
                            hunk_indices: Vec::new(),
                            added_block_indices: blk_indices,
                            uses_import_ledger: true,
                            added_lines: added.max(1),
                            removed_lines: 0,
                            defined_symbols: syms,
                            is_delete: false,
                        });
                        unit_referenced_idents.push(refs);
                        file_unit_ids.push(id);
                    }
                    path_to_units.insert(fd.path.clone(), file_unit_ids);
                    continue;
                }
            }

            let grouping = if matches!(fd.status, FileStatus::Modified)
                && !fd.is_binary
                && analysis.fallback_reason.is_none()
                && old_analyses[file_idx]
                    .as_ref()
                    .is_none_or(|a| a.fallback_reason.is_none())
            {
                group_hunks_import_aware(lang, &fd.hunks, analysis, old_analyses[file_idx].as_ref())
            } else {
                crate::analysis::ast::HunkGrouping {
                    groups: vec![(0..fd.hunks.len()).collect()],
                    uses_import_ledger: false,
                }
            };

            let groups = if grouping.groups.is_empty() {
                vec![Vec::new()]
            } else {
                grouping.groups
            };
            let multi_unit = groups.len() > 1;
            let new_lines = fd.new_text().map(split_lines_exact).unwrap_or_default();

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

                let refs = if multi_unit {
                    let mut snippet = String::new();
                    for &hi in &hunk_indices {
                        if let Some(h) = fd.hunks.get(hi) {
                            let s = h.after_start.min(new_lines.len());
                            let e = h.after_end.min(new_lines.len());
                            for line in &new_lines[s..e] {
                                snippet.push_str(line);
                            }
                        }
                    }
                    extract_referenced_identifiers(lang, &snippet)
                } else {
                    BTreeSet::new()
                };

                let id = units.len();
                units.push(ChangeUnit {
                    id,
                    file_idx,
                    path: fd.path.clone(),
                    language: lang,
                    layer,
                    hunk_indices,
                    added_block_indices: Vec::new(),
                    uses_import_ledger: multi_unit && grouping.uses_import_ledger,
                    added_lines,
                    removed_lines,
                    defined_symbols,
                    is_delete,
                });
                unit_referenced_idents.push(refs);
                file_unit_ids.push(id);
            }

            path_to_units.insert(fd.path.clone(), file_unit_ids.clone());
            if let FileStatus::Renamed { old_path } = &fd.status {
                old_path_to_units.insert(old_path.clone(), file_unit_ids);
            }
        }

        // 2. Build petgraph DAG + human-readable edge reasons (for `explain` & PR narratives).
        let mut graph = DiGraph::<usize, EdgeKind>::with_capacity(units.len(), units.len() * 2);
        let node_map: Vec<NodeIndex> = (0..units.len()).map(|id| graph.add_node(id)).collect();
        let mut seen_edges: HashSet<(usize, usize)> = HashSet::new();
        let mut edge_reasons: BTreeMap<(usize, usize), String> = BTreeMap::new();

        let mut add_edge = |from: usize, to: usize, kind: EdgeKind, reason: String| {
            if from != to && seen_edges.insert((from, to)) {
                graph.add_edge(node_map[from], node_map[to], kind);
                edge_reasons.insert((from, to), reason);
            } else if from != to {
                // A soft packing hint may coincide with a real dependency.
                if kind.is_hard()
                    && let Some(e) = graph.find_edge(node_map[from], node_map[to])
                    && !graph[e].is_hard()
                {
                    graph[e] = kind;
                }
                if let Some(prior) = edge_reasons.get_mut(&(from, to))
                    && !prior.split("; ").any(|existing| existing == reason)
                {
                    prior.push_str("; ");
                    prior.push_str(&reason);
                }
            }
        };

        let include_re = regex::Regex::new(r#"\binclude_(?:str|bytes)!\s*\(\s*"([^"]+)""#)
            .expect("valid include regex");
        // Lazy cache for unchanged barrel files (`index.ts`, `__init__.py`, `mod.rs`).
        let mut barrel_cache: HashMap<(bool, String), Vec<String>> = HashMap::new();
        let has_deleted = file_diffs
            .iter()
            .any(|fd| matches!(fd.status, FileStatus::Deleted));
        let base_dotnet =
            has_deleted.then(|| DotnetResolver::build(base.root(), &paths_and_analyses));
        let base_schema = has_deleted.then(|| {
            SchemaResolver::build(
                base.paths
                    .iter()
                    .filter(|path| path.ends_with(".proto"))
                    .cloned()
                    .collect(),
                &paths_and_analyses,
            )
        });

        // 2a. Import, re-export, Rust `mod`, and unchanged barrel bridge edges.
        for (file_idx, fd) in file_diffs.iter().enumerate() {
            let Some(importer_units) = path_to_units.get(&fd.path) else {
                continue;
            };
            let lang = Language::from_path(&fd.path);
            let analysis = &analyses[file_idx];

            let deleted = matches!(fd.status, FileStatus::Deleted);
            let (tree, ts, py, go, rust, dotnet, schema) = if deleted {
                (
                    &range.base_tree,
                    &base_ts_resolver,
                    &base_py,
                    &base_go,
                    &base_rust,
                    base_dotnet.as_ref().unwrap_or(&dotnet_resolver),
                    base_schema.as_ref().unwrap_or(&schema_resolver),
                )
            } else {
                (
                    &range.target_tree,
                    &target_ts_resolver,
                    &py_resolver,
                    &go_resolver,
                    &rust_resolver,
                    &dotnet_resolver,
                    &schema_resolver,
                )
            };

            // Rust `mod child;` declarations: `child.rs` MUST exist when `mod child;` is added!
            if lang == Language::Rust {
                for cap in include_re.captures_iter(fd.new_text().unwrap_or("")) {
                    let parent = Path::new(&fd.path).parent().unwrap_or(Path::new(""));
                    let Some(path) = resolve_include_path(parent, &cap[1]) else {
                        continue;
                    };
                    if let Some(ids) = path_to_units.get(&path) {
                        for &input in ids {
                            for &user in importer_units {
                                if !units[input].is_delete {
                                    add_edge(
                                        input,
                                        user,
                                        EdgeKind::Import,
                                        format!("Rust embeds file {path}"),
                                    );
                                }
                            }
                        }
                    }
                }
                for decl in &analysis.rust_mod_decls {
                    if let Some(child_path) = rust.resolve_mod_decl(&fd.path, decl)
                        && let Some(child_units) = path_to_units.get(&child_path)
                    {
                        for &cu in child_units {
                            for &pu in importer_units {
                                if units[cu].is_delete {
                                    add_edge(
                                        pu,
                                        cu,
                                        EdgeKind::DeleteOrder,
                                        format!(
                                            "remove `mod {};` before deleting {child_path}",
                                            decl.name
                                        ),
                                    );
                                } else {
                                    add_edge(
                                        cu,
                                        pu,
                                        EdgeKind::RustModDecl,
                                        format!("`mod {};` declares {child_path}", decl.name),
                                    );
                                }
                            }
                        }
                    }
                }
            }

            for imp in &analysis.imports {
                let target_paths: Vec<String> = match lang {
                    Language::TypeScript | Language::JavaScript => {
                        ts.resolve(&fd.path, &imp.specifier)
                    }
                    Language::Python => py.resolve(&fd.path, imp),
                    Language::Go => go.resolve(&imp.specifier),
                    Language::Rust => rust
                        .resolve_use(&fd.path, &imp.specifier)
                        .into_iter()
                        .collect(),
                    Language::Java | Language::Kotlin => {
                        jvm_resolver.resolve(&fd.path, &imp.specifier)
                    }
                    Language::CSharp => dotnet.resolve_using(&fd.path, &imp.specifier),
                    Language::Schema => {
                        let matches = schema.resolve_proto_import(&fd.path, &imp.specifier);
                        if matches.len() > 1 {
                            warnings.push(format!(
                                "{}: ambiguous proto import {} ({}), retaining all candidates",
                                fd.path,
                                imp.specifier,
                                matches.join(", ")
                            ));
                        }
                        matches
                    }
                    _ => Vec::new(),
                };

                for target_path in target_paths {
                    if let Some(provider_units) = path_to_units.get(&target_path) {
                        for &prov in provider_units {
                            for &imp_u in importer_units {
                                if units[prov].is_delete {
                                    add_edge(
                                        imp_u,
                                        prov,
                                        EdgeKind::DeleteOrder,
                                        format!(
                                            "cleanup import `{}` before deleting {target_path}",
                                            imp.specifier
                                        ),
                                    );
                                } else {
                                    add_edge(
                                        prov,
                                        imp_u,
                                        EdgeKind::Import,
                                        format!("imports `{}` -> {target_path}", imp.specifier),
                                    );
                                }
                            }
                        }
                    } else if is_barrel_filename(&target_path)
                        || matches!(lang, Language::JavaScript | Language::TypeScript)
                    {
                        // Follow re-exports, including multi-hop barrels. Read `target_path` from `target_tree`
                        // once and bridge any modified re-exported target into this importer!
                        let bridged = barrel_cache
                            .entry((deleted, target_path.clone()))
                            .or_insert_with(|| {
                                resolve_unchanged_barrel_targets(
                                    repo,
                                    tree,
                                    &target_path,
                                    ts,
                                    py,
                                    rust,
                                    &mut warnings,
                                )
                            })
                            .clone();
                        for b_target in bridged {
                            if let Some(provider_units) = path_to_units.get(&b_target) {
                                for &prov in provider_units {
                                    for &imp_u in importer_units {
                                        if !units[prov].is_delete {
                                            add_edge(
                                                prov,
                                                imp_u,
                                                EdgeKind::BarrelBridge,
                                                format!(
                                                    "imports `{}` via barrel {target_path} -> {b_target}",
                                                    imp.specifier
                                                ),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // Cross-language schema codegen edges (`.proto`, `schema.prisma`, `.graphql` -> clients).
            if lang != Language::Schema {
                for schema_path in
                    schema.matching_schemas_for_code_file(&fd.path, analysis, &cfg.codegen)
                {
                    if let Some(schema_units) = path_to_units.get(&schema_path) {
                        for &su in schema_units {
                            for &cu in importer_units {
                                if !units[su].is_delete {
                                    add_edge(
                                        su,
                                        cu,
                                        EdgeKind::SchemaCodegen,
                                        format!(
                                            "consumes generated client from schema {schema_path}"
                                        ),
                                    );
                                }
                            }
                        }
                    }
                }
            }

            // Java/Kotlin same-package peer edges (no explicit import needed inside one package).
            if matches!(lang, Language::Java | Language::Kotlin)
                && let Some(pkg) = analysis.package_name.as_deref()
            {
                let peers = jvm_resolver.same_package_peers(&fd.path, pkg);
                if !peers.is_empty() {
                    let body_idents =
                        extract_referenced_identifiers(lang, fd.new_text().unwrap_or(""));
                    for peer in peers {
                        if let Some(peer_units) = path_to_units.get(&peer) {
                            for &pu in peer_units {
                                let uses_peer = units[pu]
                                    .defined_symbols
                                    .iter()
                                    .any(|s| body_idents.contains(s));
                                if uses_peer && !units[pu].is_delete {
                                    for &iu in importer_units {
                                        add_edge(
                                            pu,
                                            iu,
                                            EdgeKind::Import,
                                            format!("same JVM package `{pkg}` references {peer}"),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // C# `.csproj` `<ProjectReference>` dependency edges across sibling projects.
            if lang == Language::CSharp {
                let mut cur_dir = Path::new(&fd.path).parent();
                while let Some(d) = cur_dir {
                    let rel_dir = d.to_string_lossy().replace('\\', "/");
                    let dep_dirs = dotnet.project_dependencies_for_dir(&rel_dir);
                    if !dep_dirs.is_empty() {
                        for dep_dir in dep_dirs {
                            for (cand_path, cand_units) in &path_to_units {
                                if cand_path.starts_with(&format!("{dep_dir}/"))
                                    && cand_path.ends_with(".cs")
                                {
                                    for &du in cand_units {
                                        if !units[du].is_delete {
                                            for &iu in importer_units {
                                                add_edge(
                                                    du,
                                                    iu,
                                                    EdgeKind::ProjectRef,
                                                    format!(
                                                        "`.csproj` ProjectReference `{rel_dir}` -> `{dep_dir}`"
                                                    ),
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        break;
                    }
                    if d.as_os_str().is_empty() {
                        break;
                    }
                    cur_dir = d.parent();
                }
            }

            // Old imports (deleted or renamed targets resolved against `base_tree`!).
            if let Some(old_analysis) = &old_analyses[file_idx] {
                let old_source = if let FileStatus::Renamed { old_path } = &fd.status {
                    old_path
                } else {
                    &fd.path
                };
                if lang == Language::Rust {
                    let parent = Path::new(old_source).parent().unwrap_or(Path::new(""));
                    for cap in include_re.captures_iter(fd.old_text().unwrap_or("")) {
                        if let Some(resource) = resolve_include_path(parent, &cap[1])
                            && let Some(inputs) = path_to_units.get(&resource)
                        {
                            for &input in inputs.iter().filter(|&&id| units[id].is_delete) {
                                for &user in importer_units {
                                    add_edge(
                                        user,
                                        input,
                                        EdgeKind::DeleteOrder,
                                        format!(
                                            "remove compile-time resource reference before deleting {resource}"
                                        ),
                                    );
                                }
                            }
                        }
                    }
                    for decl in &old_analysis.rust_mod_decls {
                        if let Some(child_path) = base_rust.resolve_mod_decl(old_source, decl)
                            && let Some(del_units) = path_to_units.get(&child_path)
                        {
                            for &du in del_units {
                                if units[du].is_delete {
                                    for &pu in importer_units {
                                        add_edge(
                                            pu,
                                            du,
                                            EdgeKind::DeleteOrder,
                                            format!(
                                                "removed `mod {};` before deleting {child_path}",
                                                decl.name
                                            ),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }

                for imp in &old_analysis.imports {
                    let old_targets: Vec<String> = match lang {
                        Language::TypeScript | Language::JavaScript => {
                            base_ts_resolver.resolve(old_source, &imp.specifier)
                        }
                        Language::Python => base_py.resolve(old_source, imp),
                        Language::Go => base_go.resolve(&imp.specifier),
                        Language::Rust => base_rust
                            .resolve_use(old_source, &imp.specifier)
                            .into_iter()
                            .collect(),
                        _ => Vec::new(),
                    };
                    for target in old_targets {
                        if let Some(del_units) = path_to_units.get(&target) {
                            for &du in del_units {
                                if units[du].is_delete {
                                    for &imp_u in importer_units {
                                        add_edge(
                                            imp_u,
                                            du,
                                            EdgeKind::DeleteOrder,
                                            format!(
                                                "removed old import `{}` before deleting {target}",
                                                imp.specifier
                                            ),
                                        );
                                    }
                                }
                            }
                        }
                        if let Some(ren_units) = old_path_to_units.get(&target) {
                            for &ru in ren_units {
                                for &imp_u in importer_units {
                                    add_edge(
                                        ru,
                                        imp_u,
                                        EdgeKind::RenameLink,
                                        format!(
                                            "renamed {target} referenced by `{}`",
                                            imp.specifier
                                        ),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        // 2b. Go intra-package coupling.
        for pkg_files in go_resolver.package_groups() {
            let pkg_unit_ids: Vec<usize> = pkg_files
                .iter()
                .filter_map(|p| path_to_units.get(p))
                .flatten()
                .copied()
                .collect();
            for pair in pkg_unit_ids.windows(2) {
                add_edge(
                    pair[0],
                    pair[1],
                    EdgeKind::SamePackage,
                    "sibling Go package files".to_string(),
                );
                add_edge(
                    pair[1],
                    pair[0],
                    EdgeKind::SamePackage,
                    "sibling Go package files".to_string(),
                );
            }
        }

        // 2c. Alembic & Django database migration chains.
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
                            add_edge(
                                p,
                                c,
                                EdgeKind::MigrationOrder,
                                format!("Alembic `down_revision = '{down}'`"),
                            );
                        }
                    }
                }
            }
            for dep in &analyses[file_idx].migration.django_dependencies {
                if let Some(parent_ids) = django_mig_to_units.get(dep) {
                    for &p in parent_ids {
                        for &c in child_ids {
                            add_edge(
                                p,
                                c,
                                EdgeKind::MigrationOrder,
                                format!("Django migration dependency ({}, {})", dep.0, dep.1),
                            );
                        }
                    }
                }
            }
        }

        // 2d. Strict `ConfigFirst` ONLY for true build/dependency/compiler manifests.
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
                            add_edge(
                                cfg_u,
                                u.id,
                                EdgeKind::ConfigFirst,
                                format!("build manifest {}", units[cfg_u].path),
                            );
                        }
                    }
                }
            }
        }

        // 2e. `conftest.py` -> subtree Python tests.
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
                        add_edge(
                            *cf_id,
                            u.id,
                            EdgeKind::ConftestFixture,
                            format!("pytest fixture provider {}", units[*cf_id].path),
                        );
                    }
                }
            }
        }

        // 2f. Scoped test-to-source matching.
        for u in &units {
            if u.layer == Layer::Tests
                && let Some(stem) = test_target_stem(&u.path)
            {
                for cand in &units {
                    if cand.layer != Layer::Tests
                        && !cand.is_delete
                        && test_matches_source_scoped(&u.path, &cand.path, &stem)
                    {
                        add_edge(
                            cand.id,
                            u.id,
                            EdgeKind::TestTarget,
                            format!("tests source module {}", cand.path),
                        );
                        if cfg.colocate_tests {
                            add_edge(
                                u.id,
                                cand.id,
                                EdgeKind::TestTarget,
                                format!("colocated test {}", u.path),
                            );
                        }
                    }
                }
            }
        }

        // 2g. Intra-file ordering & intra-file symbol edges (`InFileSymbol` / `InFileOrder`).
        for file_units in path_to_units.values() {
            if file_units.len() > 1 {
                for pair in file_units.windows(2) {
                    add_edge(
                        pair[0],
                        pair[1],
                        EdgeKind::InFileOrder,
                        "declaration order within file".to_string(),
                    );
                }
                // Check cross-unit symbol references inside the same split file.
                for &u_a in file_units {
                    for &u_b in file_units {
                        if u_a != u_b {
                            let refs_b = &unit_referenced_idents[u_b];
                            if let Some(shared_sym) = units[u_a]
                                .defined_symbols
                                .iter()
                                .find(|sym| refs_b.contains(*sym))
                            {
                                add_edge(
                                    u_a,
                                    u_b,
                                    EdgeKind::InFileSymbol,
                                    format!("references in-file symbol `{shared_sym}`"),
                                );
                            }
                        }
                    }
                }
            }
        }

        // 2h. Declarative `.diffslice.toml` `[[rules]]` grouping edges (`group_together = true`).
        for rule in &cfg.rules {
            if !rule.group_together {
                continue;
            }
            let matched: Vec<usize> = units
                .iter()
                .filter(|u| {
                    rule.paths
                        .iter()
                        .any(|pat| path_matches_rule_pattern(&u.path, pat))
                })
                .map(|u| u.id)
                .collect();
            for pair in matched.windows(2) {
                add_edge(
                    pair[0],
                    pair[1],
                    EdgeKind::RuleGroup,
                    format!("rule `{}` (group_together)", rule.name),
                );
                add_edge(
                    pair[1],
                    pair[0],
                    EdgeKind::RuleGroup,
                    format!("rule `{}` (group_together)", rule.name),
                );
            }
        }

        for (tree, resolver) in [("base", &base_ts_resolver), ("target", &target_ts_resolver)] {
            let external = resolver.external_paths();
            if !external.is_empty() {
                warnings.push(format!(
                    "{tree} TypeScript resolver used external paths: {external:?}"
                ));
            }
        }
        let edge_count = graph.edge_count();
        Ok(Self {
            warnings,
            codeowners,
            units,
            analyses,
            old_analyses,
            graph,
            node_map,
            edge_reasons,
            edge_count,
            detected_languages,
        })
    }

    pub fn predecessors(&self, unit_id: usize) -> Vec<usize> {
        self.graph
            .neighbors_directed(self.node_map[unit_id], petgraph::Direction::Incoming)
            .map(|n| self.graph[n])
            .collect()
    }

    pub fn successors(&self, unit_id: usize) -> Vec<usize> {
        self.graph
            .neighbors_directed(self.node_map[unit_id], petgraph::Direction::Outgoing)
            .map(|n| self.graph[n])
            .collect()
    }

    pub fn edge_kind_between(&self, from: usize, to: usize) -> Option<EdgeKind> {
        self.graph
            .find_edge(self.node_map[from], self.node_map[to])
            .map(|e| self.graph[e])
    }
}

fn is_barrel_filename(path: &str) -> bool {
    let name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    matches!(
        name,
        "index.ts"
            | "index.tsx"
            | "index.js"
            | "index.jsx"
            | "index.mts"
            | "__init__.py"
            | "mod.rs"
            | "lib.rs"
    )
}

fn resolve_unchanged_barrel_targets(
    repo: &GitRepo,
    tree_sha: &str,
    barrel_path: &str,
    ts_resolver: &TsResolver,
    py_resolver: &PyResolver,
    rust_resolver: &RustResolver,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    let mut todo = vec![(barrel_path.to_string(), 0)];
    let mut seen = BTreeSet::new();
    let mut out = BTreeSet::new();
    while let Some((path, depth)) = todo.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        if seen.len() > 128 || depth > 8 {
            warnings.push(format!(
                "barrel traversal limit at {barrel_path}; static analysis partial"
            ));
            break;
        }
        for child in direct_reexports(
            repo,
            tree_sha,
            &path,
            ts_resolver,
            py_resolver,
            rust_resolver,
        ) {
            if !seen.contains(&child) {
                todo.push((child.clone(), depth + 1));
            }
            out.insert(child);
        }
    }
    out.into_iter().collect()
}

fn resolve_include_path(parent: &Path, raw: &str) -> Option<String> {
    use std::path::Component;
    let mut path = parent.to_path_buf();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(part) => path.push(part),
            Component::ParentDir if path.pop() => {}
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(super::ts_resolver::normalize_posix(&path))
}

fn direct_reexports(
    repo: &GitRepo,
    tree_sha: &str,
    barrel_path: &str,
    ts_resolver: &TsResolver,
    py_resolver: &PyResolver,
    rust_resolver: &RustResolver,
) -> Vec<String> {
    let Ok(Some((crate::git::batch::GitObjectKind::Blob, raw_bytes))) =
        repo.read_tree_object(tree_sha, barrel_path)
    else {
        return Vec::new();
    };
    let Ok(text) = std::str::from_utf8(&raw_bytes) else {
        return Vec::new();
    };
    let analysis = analyze_source(barrel_path, text);
    let lang = Language::from_path(barrel_path);
    let mut targets = Vec::new();
    for imp in &analysis.imports {
        if !imp.is_reexport {
            continue;
        }
        let resolved: Vec<String> = match lang {
            Language::TypeScript | Language::JavaScript => {
                ts_resolver.resolve(barrel_path, &imp.specifier)
            }
            Language::Python => py_resolver.resolve(barrel_path, imp),
            Language::Rust => rust_resolver
                .resolve_use(barrel_path, &imp.specifier)
                .into_iter()
                .collect(),
            _ => Vec::new(),
        };
        for r in resolved {
            if !targets.contains(&r) {
                targets.push(r);
            }
        }
    }
    targets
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
            | "pom.xml"
            | "build.gradle"
            | "build.gradle.kts"
            | "settings.gradle"
            | "settings.gradle.kts"
            | "directory.build.props"
    ) || file_name.starts_with("tsconfig.")
        || lower.ends_with(".csproj")
        || lower.ends_with(".sln")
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

    if is_build_manifest(path) {
        return Layer::Config;
    }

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
        || file_name.ends_with("test.java")
        || file_name.ends_with("tests.java")
        || file_name.ends_with("test.kt")
        || file_name.ends_with("tests.cs")
        || file_name == "conftest.py"
    {
        return Layer::Tests;
    }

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
                | "main.rs"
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

    if test_dir == src_dir {
        return true;
    }
    if test_dir.strip_suffix("/__tests__") == Some(src_dir.as_str())
        || test_dir.strip_suffix("/tests") == Some(src_dir.as_str())
    {
        return true;
    }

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
