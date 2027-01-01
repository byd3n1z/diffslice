//! DS-41. Exercise the planner across process boundaries and generated graphs.
//! Every repository is local and disposable.
use diffslice::{
    analysis::{
        ast::Language,
        graph::{ChangeUnit, DependencyGraph, EdgeKind, Layer},
    },
    config::{RuntimeConfig, Strategy},
    planner::partition::initial_partition,
};
use petgraph::graph::DiGraph;
use proptest::{prelude::*, test_runner::RngSeed};
mod support;
use support::{ds, git, small_repo, snapshot};

#[test]
fn corrupt_registered_state_cannot_fall_back_to_manual_rewrite() {
    let tmp = small_repo();
    let root = tmp.path();
    let blob = git(root, &["rev-parse", "HEAD:README.md"]);
    let state = format!("refs/diffslice/stacks/{blob}/state");
    git(root, &["update-ref", &state, &blob]);
    let before = snapshot(root);
    let error = ds(root, &["restack", "--no-verify", "demo/one"], false);
    assert!(error.to_string().contains("stack record"), "{error}");
    assert_eq!(snapshot(root), before);
}

#[test]
fn thirty_processes_agree_on_dependency_partition_without_moving_refs() {
    let tmp = small_repo();
    let root = tmp.path();
    let before = snapshot(root);
    let plan = || {
        let output = ds(
            root,
            &["plan", "main..HEAD", "--max-loc", "1", "--no-verify"],
            true,
        );
        let slices = output["report"]["slices"]
            .as_array()
            .expect("planned slices");
        assert!(slices.len() > 1);
        let id = output["report"]["plan_id"].as_str().expect("plan id");
        assert_eq!(id.len(), 64);
        (id.to_owned(), slices.clone())
    };
    let expected = plan();
    for attempt in 2..=30 {
        assert_eq!(plan(), expected, "process {attempt}");
    }
    assert_eq!(snapshot(root), before);
}

fn synthetic_graph(n: usize, links: &[(usize, usize)]) -> DependencyGraph {
    let mut graph = DiGraph::new();
    let node_map: Vec<_> = (0..n).map(|id| graph.add_node(id)).collect();
    for &(a, b) in links {
        let (from, to) = (a % n, b % n);
        if from != to {
            graph.update_edge(node_map[from], node_map[to], EdgeKind::Import);
        }
    }
    let units = (0..n)
        .map(|id| ChangeUnit {
            id,
            file_idx: id,
            path: format!("src/m{id}.ts"),
            language: Language::TypeScript,
            layer: Layer::Core,
            hunk_indices: vec![],
            added_block_indices: vec![],
            uses_import_ledger: false,
            added_lines: 1,
            removed_lines: 0,
            defined_symbols: Default::default(),
            is_delete: false,
        })
        .collect();
    DependencyGraph {
        codeowners: Default::default(),
        warnings: vec![],
        units,
        analyses: vec![],
        old_analyses: vec![],
        edge_count: graph.edge_count(),
        graph,
        node_map,
        edge_reasons: Default::default(),
        detected_languages: Default::default(),
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 96, rng_seed: RngSeed::Fixed(0xd1ff_0500),
        ..ProptestConfig::default()
    })]
    #[test]
    fn partition_covers_every_unit_once_and_respects_cycles_and_edges(
        n in 2usize..25, max_slices in 1usize..10, max_loc in 1usize..6,
        links in prop::collection::vec((0usize..24,0usize..24),0..60)
    ) {
        let dag=synthetic_graph(n,&links);
        for strategy in [Strategy::Balanced,Strategy::Review,Strategy::Compact] {
            let cfg=RuntimeConfig{strategy,max_slices,max_loc,..Default::default()};
            let slices=initial_partition(&dag,&cfg);
            prop_assert!(slices.len() <= max_slices);
            let mut placement=vec![None;n];
            for (idx,slice) in slices.iter().enumerate() {
                prop_assert_eq!(slice.index,idx+1);
                prop_assert!(!slice.unit_ids.is_empty());
                for &u in &slice.unit_ids {prop_assert!(placement[u].replace(idx).is_none());}
            }
            prop_assert!(placement.iter().all(Option::is_some));
            for edge in dag.graph.raw_edges() {
                prop_assert!(placement[dag.graph[edge.source()]] <= placement[dag.graph[edge.target()]]);
            }
        }
    }
}

#[test]
fn v1_import_rechecks_original_trees_and_preserves_titles() {
    let root = small_repo();
    let dir = root.path();
    let path = dir.join("transfer.json");
    let filename = path.to_str().unwrap();
    let before = snapshot(dir);
    let current = ds(
        dir,
        &["plan", "main..HEAD", "--no-verify", "--save-plan", filename],
        true,
    );
    let mut saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(current["report"]["plan_id"], saved["plan_id"]);
    saved["schema_version"] = 1.into();
    for key in ["analysis", "plan_id", "explanation"] {
        saved.as_object_mut().unwrap().remove(key);
    }
    saved["report"]["slices"][0]["custom_title"] = "Keep this title".into();
    saved["report"]["slices"][0]["verified"] = true.into();
    std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
    let args = ["apply", "--from-plan", filename, "--no-verify", "--dry-run"];
    let replay = ds(dir, &args, true);
    assert_eq!(
        replay["report"]["slices"][0]["custom_title"],
        "Keep this title"
    );
    assert_eq!(replay["report"]["slices"][0]["verified"], false);
    assert_eq!(replay["report"]["plan_id"], current["report"]["plan_id"]);
    saved["report"]["slices"][0]["tree_sha"] = git(dir, &["rev-parse", "main^{tree}"]).into();
    std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
    ds(dir, &args, false);
    assert_eq!(snapshot(dir), before);
}

#[cfg(not(feature = "tui"))]
#[test]
fn disabled_tui_has_one_machine_readable_error_and_never_writes() {
    let tmp = small_repo();
    let before = snapshot(tmp.path());
    let error = ds(tmp.path(), &["tui", "main..HEAD", "--no-verify"], false);
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("tui feature")
    );
    assert_eq!(before, snapshot(tmp.path()));
}
