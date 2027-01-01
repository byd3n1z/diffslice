use diffslice::{
    analysis::{
        ast::{Language, analyze_source},
        codeowners::CodeOwnersMap,
        enterprise_resolvers::SchemaResolver,
        graph::DependencyGraph,
        imports::{extract_import_bindings, extract_referenced_identifiers},
        tree_view::TreeView,
    },
    config::{CodegenRule, RuntimeConfig},
    git::{GitRepo, RangeOptions, diff::extract_file_diffs},
    planner::partition::{initial_partition, validate_ownership},
};
use std::{fs, path::Path, process::Command};

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn put(dir: &Path, name: &str, data: &str) {
    let path = dir.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

fn fixture(before: &[(&str, &str)], after: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "Test"]);
    git(
        dir.path(),
        &["config", "user.email", "test@example.invalid"],
    );
    git(dir.path(), &["config", "core.autocrlf", "false"]);
    for (branch, files) in [("main", before), ("feat", after)] {
        if branch == "feat" {
            git(dir.path(), &["checkout", "-qb", branch]);
        }
        for &(name, text) in files {
            put(dir.path(), name, text);
        }
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "--allow-empty", "-qm", branch]);
    }
    git(dir.path(), &["checkout", "-q", "main"]);
    dir
}

fn plan(dir: &Path, cfg: &RuntimeConfig) -> DependencyGraph {
    let repo = GitRepo::discover(dir).unwrap();
    let range = repo
        .resolve_range(&RangeOptions {
            range: Some("main..feat"),
            uncommitted: false,
            staged: false,
            no_untracked: false,
            excludes: &[],
        })
        .unwrap();
    let files = extract_file_diffs(&repo, &range.base_tree, &range.target_tree).unwrap();
    DependencyGraph::build(&repo, &range, &files, cfg).unwrap()
}

#[test]
fn manifests_and_owners_come_from_the_selected_tree() {
    let paths = [
        "Cargo.toml",
        "tsconfig.json",
        "pyproject.toml",
        "go.mod",
        "pom.xml",
        "App/App.csproj",
    ];
    let files: Vec<_> = paths.iter().map(|&p| (p, "target")).collect();
    let dir = fixture(&[], &files);
    let repo = GitRepo::discover(dir.path()).unwrap();
    for path in paths {
        put(dir.path(), path, "dirty");
    }
    let tree = TreeView::open(&repo, &repo.rev_parse("feat^{tree}").unwrap()).unwrap();
    for path in paths {
        assert_eq!(
            fs::read_to_string(tree.root().join(path)).unwrap(),
            "target"
        );
    }
}

#[test]
fn ownership_survives_unowned_units_and_budget_merges() {
    let dir = fixture(
        &[("CODEOWNERS", "/a.txt @a\n/c.txt @b\n/d.txt @c\n")],
        &[
            ("a.txt", "a\n"),
            ("b.txt", "b\n"),
            ("c.txt", "c\n"),
            ("d.txt", "d\n"),
        ],
    );
    put(dir.path(), "CODEOWNERS", "* @dirty\n");
    let mut cfg = RuntimeConfig {
        strict_owners: true,
        max_slices: 3,
        ..Default::default()
    };
    let dag = plan(dir.path(), &cfg);
    let slices = initial_partition(&dag, &cfg);
    assert_eq!(slices.len(), 3);
    validate_ownership(&dag, &slices, &cfg).unwrap();
    cfg.max_slices = 2;
    let squeezed = initial_partition(&dag, &cfg);
    let problem = validate_ownership(&dag, &squeezed, &cfg)
        .unwrap_err()
        .to_string();
    assert!(problem.contains("At least 3"), "{problem}");
}

#[test]
fn owner_patterns_match_directories_root_exceptions_and_recursive_globs() {
    let map = CodeOwnersMap::parse(
        "* @all\n/docs/ @docs\n**/gen/**/*.rs @b @a\n/docs/open/\n!ignore @invalid\n",
    );
    assert_eq!(map.owners_for_path("docs/a"), ["@docs"]);
    assert_eq!(map.owners_for_path("x/docs/a"), ["@all"]);
    assert_eq!(map.owners_for_path("gen/a.rs"), ["@a", "@b"]);
    assert_eq!(map.owners_for_path("x/gen/s/a.rs"), ["@a", "@b"]);
    assert!(map.owners_for_path("docs/open/a").is_empty());
    assert!(map.warnings[0].contains("CODEOWNERS:5"));
}

#[test]
fn parser_failures_are_reported_and_rust_resources_are_prerequisites() {
    let dir = fixture(
        &[],
        &[
            (
                "src/lib.rs",
                "const DOC: &str = include_str!(\"../guide.txt\");\nconst BIN: &[u8] = include_bytes!(\"asset.dat\");\n",
            ),
            ("guide.txt", "note\n"),
            ("src/asset.dat", "data\n"),
            ("a.ts", "export function malformed( {\n"),
            ("b.py", "def fail(:\n"),
        ],
    );
    let cfg = RuntimeConfig {
        split_new_files: true,
        ..Default::default()
    };
    let dag = plan(dir.path(), &cfg);
    for path in ["a.ts", "b.py"] {
        assert_eq!(dag.units.iter().filter(|u| u.path == path).count(), 1);
        assert!(
            dag.warnings
                .iter()
                .any(|s| s.contains(path) && s.contains("parse error"))
        );
    }
    for path in ["guide.txt", "src/asset.dat"] {
        let id = dag.units.iter().position(|u| u.path == path).unwrap();
        assert!(
            dag.successors(id)
                .iter()
                .any(|&uid| dag.units[uid].path == "src/lib.rs"),
            "{path}"
        );
    }
}

#[test]
fn expressions_use_the_imported_alias_but_text_does_not() {
    for (lang, code) in [
        (Language::TypeScript, "const s = `literal ${çağrı(value)}`;"),
        (Language::Python, "out = f'{{literal}} {çağrı(value)}'"),
    ] {
        let refs = extract_referenced_identifiers(lang, code);
        assert!(refs.contains("çağrı") && refs.contains("value"), "{refs:?}");
        assert!(!refs.contains("literal"));
    }
    let src = "import './setup';\nimport type {Result as R} from './api';\nconst x: R = 1;\n";
    let analysis = analyze_source("a.ts", src);
    let bindings = extract_import_bindings(Language::TypeScript, src, &analysis);
    assert!(bindings.iter().any(|x| x.is_side_effect));
    assert!(
        bindings
            .iter()
            .any(|x| x.local_name == "R" && x.statement.contains("type"))
    );
}

#[test]
fn ambiguous_protos_and_explicit_schema_outputs_are_deterministic() {
    let a = "packages/a/schema.prisma";
    let b = "packages/b/schema.prisma";
    let files = [a, b, "x/t.proto", "z/t.proto"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let schema = analyze_source(a, "model Foo {}");
    let index = SchemaResolver::build(files, &[(a, &schema), (b, &schema)]);
    assert_eq!(
        index.resolve_proto_import("y/file.proto", "t.proto"),
        ["x/t.proto", "z/t.proto"]
    );
    let client = analyze_source("a.ts", "import { PrismaClient } from '@prisma/client';");
    assert_eq!(
        index.matching_schemas_for_code_file("packages/a/client.ts", &client, &[]),
        [a]
    );
    let rules = [CodegenRule {
        source: a.into(),
        outputs: vec!["packages/c/generated.ts".into()],
    }];
    assert_eq!(
        index.matching_schemas_for_code_file("packages/c/generated.ts", &client, &rules),
        [a]
    );
}

#[test]
fn shadowing_imports_falls_back_to_the_whole_file() {
    for (path, src) in [
        (
            "x.ts",
            "import { x as y } from './x';\nexport function foo(y: number) { return y; }\n",
        ),
        ("x.py", "from x import x as y\ndef foo(y):\n    return y\n"),
    ] {
        let analysis = analyze_source(path, src);
        assert_eq!(analysis.coverage(), "fallback", "{path}");
        assert!(analysis.fallback_reason.unwrap().contains("shadows"));
    }
}

#[test]
fn cross_package_reexports_follow_named_barrels_and_cycles_only_once() {
    let dir = fixture(
        &[
            ("packages/shared/index.ts", "export * from './bridge';\n"),
            (
                "packages/shared/bridge.ts",
                "export * from './index';\nexport * from './leaf';\n",
            ),
        ],
        &[
            ("packages/shared/leaf.ts", "export const value=1;\n"),
            (
                "packages/app/main.ts",
                "import { value } from '../shared';\nconsole.log(value);\n",
            ),
        ],
    );
    let dag = plan(dir.path(), &RuntimeConfig::default());
    let leaf = dag
        .units
        .iter()
        .position(|u| u.path.ends_with("leaf.ts"))
        .unwrap();
    let app = dag
        .units
        .iter()
        .position(|u| u.path.ends_with("main.ts"))
        .unwrap();
    assert_eq!(dag.successors(leaf), [app]);
    assert!(dag.warnings.is_empty(), "{:?}", dag.warnings);
}

#[test]
fn trusted_base_ownership_ignores_changes_in_the_proposed_branch() {
    let dir = fixture(
        &[(".github/CODEOWNERS", "/src/ @base\n")],
        &[
            (".github/CODEOWNERS", "/src/ @candidate\n"),
            ("src/new.txt", "new\n"),
        ],
    );
    let mut cfg = RuntimeConfig::default();
    let dag = plan(dir.path(), &cfg);
    assert_eq!(
        dag.codeowners.owners_for_path("src/new.txt"),
        ["@candidate"]
    );
    cfg.base_owners = true;
    let dag = plan(dir.path(), &cfg);
    assert_eq!(dag.codeowners.owners_for_path("src/new.txt"), ["@base"]);
}
