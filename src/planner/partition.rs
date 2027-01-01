use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};
use std::path::Path;

use petgraph::algo::tarjan_scc;
use serde::{Deserialize, Serialize};

use crate::analysis::codeowners::{CodeOwnersMap, SliceRisk, score_slice_risk};
use crate::analysis::graph::{DependencyGraph, Layer, workspace_root_prefix};
use crate::config::{RuntimeConfig, path_excluded_from_loc};

/// A single planned PR / branch layer in the output stack.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedSlice {
    pub index: usize,
    pub slug: String,
    pub layer: Layer,
    pub unit_ids: Vec<usize>,
    pub files: Vec<String>,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub verified: bool,
    pub tree_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_body: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owners: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<SliceRisk>,
}

/// Build an initial dependency-respecting, layer-aware slice partition using Tarjan SCC cycle
/// collapsing and deterministic priority topological packing.
pub fn initial_partition(dag: &DependencyGraph, cfg: &RuntimeConfig) -> Vec<PlannedSlice> {
    initial_partition_inner(None, dag, cfg)
}

/// Like `initial_partition`, additionally loading `.github/CODEOWNERS` when
/// `cfg.respect_codeowners` is enabled so unrelated owning teams stay cleanly separated.
pub fn initial_partition_with_owners(
    repo_root: &Path,
    dag: &DependencyGraph,
    cfg: &RuntimeConfig,
) -> Vec<PlannedSlice> {
    let co = if cfg.respect_codeowners {
        let map = CodeOwnersMap::load(repo_root);
        (!map.is_empty()).then_some(map)
    } else {
        None
    };
    initial_partition_inner(co.as_ref(), dag, cfg)
}

fn initial_partition_inner(
    codeowners: Option<&CodeOwnersMap>,
    dag: &DependencyGraph,
    cfg: &RuntimeConfig,
) -> Vec<PlannedSlice> {
    if dag.units.is_empty() {
        return Vec::new();
    }

    let sccs = tarjan_scc(&dag.graph);
    let mut unit_to_scc: HashMap<usize, usize> = HashMap::new();
    let mut scc_units: Vec<Vec<usize>> = Vec::with_capacity(sccs.len());

    for (scc_id, nodes) in sccs.into_iter().enumerate() {
        let mut members: Vec<usize> = nodes.into_iter().map(|n| dag.graph[n]).collect();
        members.sort_unstable();
        for &u in &members {
            unit_to_scc.insert(u, scc_id);
        }
        scc_units.push(members);
    }

    let num_sccs = scc_units.len();
    let mut scc_adj: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); num_sccs];
    let mut in_degree: Vec<usize> = vec![0; num_sccs];

    for edge in dag.graph.raw_edges() {
        let u_from = dag.graph[edge.source()];
        let u_to = dag.graph[edge.target()];
        let s_from = unit_to_scc[&u_from];
        let s_to = unit_to_scc[&u_to];
        if s_from != s_to && scc_adj[s_from].insert(s_to) {
            in_degree[s_to] += 1;
        }
    }

    let scc_layer: Vec<Layer> = scc_units
        .iter()
        .map(|members| {
            members
                .iter()
                .map(|&u| dag.units[u].layer)
                .min()
                .unwrap_or(Layer::Core)
        })
        .collect();

    let scc_owner: Vec<String> = scc_units
        .iter()
        .map(|members| {
            codeowners
                .and_then(|co| {
                    members
                        .iter()
                        .map(|&u| co.primary_owner_key(&dag.units[u].path))
                        .find(|o| !o.is_empty())
                })
                .unwrap_or_default()
        })
        .collect();

    let scc_key = |sid: usize| -> (Layer, String, String, usize) {
        let path = scc_units[sid]
            .iter()
            .map(|&u| dag.units[u].path.clone())
            .min()
            .unwrap_or_default();
        (scc_layer[sid], scc_owner[sid].clone(), path, sid)
    };

    let mut heap: BinaryHeap<Reverse<(Layer, String, String, usize)>> = BinaryHeap::new();
    for (sid, &deg) in in_degree.iter().enumerate() {
        if deg == 0 {
            heap.push(Reverse(scc_key(sid)));
        }
    }

    let mut topo_sccs = Vec::with_capacity(num_sccs);
    while let Some(Reverse((_, _, _, sid))) = heap.pop() {
        topo_sccs.push(sid);
        for &next in &scc_adj[sid] {
            in_degree[next] -= 1;
            if in_degree[next] == 0 {
                heap.push(Reverse(scc_key(next)));
            }
        }
    }

    let mut raw_slices: Vec<Vec<usize>> = Vec::new();
    let mut current_units: Vec<usize> = Vec::new();
    let mut current_loc: usize = 0;
    let mut current_layer: Option<Layer> = None;
    let mut current_owner: Option<String> = None;

    for sid in topo_sccs {
        let members = &scc_units[sid];
        let scc_loc: usize = members
            .iter()
            .map(|&u| effective_loc(dag, u, &cfg.exclude_from_loc))
            .sum();
        let layer = scc_layer[sid];
        let owner = &scc_owner[sid];
        let owner_split = codeowners.is_some()
            && !owner.is_empty()
            && current_owner
                .as_deref()
                .is_some_and(|co| !co.is_empty() && co != owner.as_str());

        let should_flush = !current_units.is_empty()
            && (current_layer.is_some_and(|cl| cl != layer)
                || owner_split
                || current_loc + scc_loc > cfg.max_loc);

        if should_flush {
            raw_slices.push(std::mem::take(&mut current_units));
            current_loc = 0;
        }

        current_units.extend_from_slice(members);
        current_loc += scc_loc;
        current_layer = Some(layer);
        current_owner = Some(owner.clone());
    }

    if !current_units.is_empty() {
        raw_slices.push(current_units);
    }

    // Enforce `--max-slices` by merging adjacent slices with lowest (layer + workspace + LOC) penalty.
    while raw_slices.len() > cfg.max_slices && raw_slices.len() > 1 {
        let mut best_idx = 0usize;
        let mut best_score = usize::MAX;

        for i in 0..(raw_slices.len() - 1) {
            let loc_a: usize = raw_slices[i]
                .iter()
                .map(|&u| effective_loc(dag, u, &cfg.exclude_from_loc))
                .sum();
            let loc_b: usize = raw_slices[i + 1]
                .iter()
                .map(|&u| effective_loc(dag, u, &cfg.exclude_from_loc))
                .sum();
            let layer_a = dominant_layer(dag, &raw_slices[i], &cfg.exclude_from_loc);
            let layer_b = dominant_layer(dag, &raw_slices[i + 1], &cfg.exclude_from_loc);
            let ws_a = dominant_workspace(dag, &raw_slices[i]);
            let ws_b = dominant_workspace(dag, &raw_slices[i + 1]);

            let layer_penalty = if layer_a == layer_b { 0 } else { 20_000 };
            let ws_penalty = if ws_a == ws_b || ws_a.is_empty() || ws_b.is_empty() {
                0
            } else {
                5_000
            };
            let score = layer_penalty + ws_penalty + loc_a + loc_b;
            if score < best_score {
                best_score = score;
                best_idx = i;
            }
        }

        let merged = raw_slices.remove(best_idx + 1);
        raw_slices[best_idx].extend(merged);
    }

    finalize_slices(dag, raw_slices, &cfg.exclude_from_loc)
}

/// Rebuild `PlannedSlice` metadata (clean slugs, file lists, LOC totals) after any unit movement
/// or slice coalescing.
pub fn finalize_slices(
    dag: &DependencyGraph,
    raw_slices: Vec<Vec<usize>>,
    exclude_from_loc: &[String],
) -> Vec<PlannedSlice> {
    let non_empty: Vec<Vec<usize>> = raw_slices.into_iter().filter(|s| !s.is_empty()).collect();

    let mut slug_counts: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::with_capacity(non_empty.len());

    for (idx, mut unit_ids) in non_empty.into_iter().enumerate() {
        unit_ids.sort_unstable();
        unit_ids.dedup();

        let layer = dominant_layer(dag, &unit_ids, exclude_from_loc);
        let mut files: Vec<String> = Vec::new();
        let mut seen_files: HashSet<&str> = HashSet::new();
        let mut added = 0usize;
        let mut removed = 0usize;

        for &uid in &unit_ids {
            let u = &dag.units[uid];
            if seen_files.insert(u.path.as_str()) {
                files.push(u.path.clone());
            }
            added += u.added_lines;
            removed += u.removed_lines;
        }
        files.sort();

        let base_slug = infer_slice_slug(layer, &files);
        let count = slug_counts.entry(base_slug.clone()).or_insert(0);
        *count += 1;
        let unique_slug = if *count == 1 {
            format!("{:02}-{base_slug}", idx + 1)
        } else {
            format!("{:02}-{base_slug}-{}", idx + 1, *count)
        };

        out.push(PlannedSlice {
            index: idx + 1,
            slug: unique_slug,
            layer,
            unit_ids,
            files,
            added_lines: added,
            removed_lines: removed,
            verified: false,
            tree_sha: None,
            custom_title: None,
            custom_body: None,
            owners: Vec::new(),
            risk: None,
        });
    }

    out
}

/// Populate deterministic `CODEOWNERS` ownership lists and review risk scores on every slice.
pub fn annotate_slices_with_owners_and_risk(
    repo_root: &Path,
    dag: &DependencyGraph,
    slices: &mut [PlannedSlice],
) {
    let co = CodeOwnersMap::load(repo_root);
    for slice in slices {
        if !co.is_empty() {
            slice.owners = co.owners_for_files(&slice.files);
        }
        slice.risk = Some(score_slice_risk(dag, slice));
    }
}

fn effective_loc(dag: &DependencyGraph, unit_id: usize, exclude_from_loc: &[String]) -> usize {
    let u = &dag.units[unit_id];
    if path_excluded_from_loc(&u.path, exclude_from_loc) {
        1
    } else {
        u.churn()
    }
}

pub fn dominant_layer(
    dag: &DependencyGraph,
    unit_ids: &[usize],
    exclude_from_loc: &[String],
) -> Layer {
    let mut counts: HashMap<Layer, usize> = HashMap::new();
    for &uid in unit_ids {
        let w = effective_loc(dag, uid, exclude_from_loc);
        *counts.entry(dag.units[uid].layer).or_insert(0) += w;
    }
    counts
        .into_iter()
        .max_by_key(|(layer, weight)| (*weight, Reverse(*layer)))
        .map(|(layer, _)| layer)
        .unwrap_or(Layer::Core)
}

fn dominant_workspace(dag: &DependencyGraph, unit_ids: &[usize]) -> String {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for &uid in unit_ids {
        let ws = workspace_root_prefix(&dag.units[uid].path);
        if !ws.is_empty() {
            *counts.entry(ws).or_insert(0) += 1;
        }
    }
    counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        .map(|(ws, _)| ws)
        .unwrap_or_default()
}

fn infer_slice_slug(layer: Layer, files: &[String]) -> String {
    if layer != Layer::Core {
        return layer.slug().to_string();
    }
    let mut dir_counts: HashMap<String, usize> = HashMap::new();
    for f in files {
        let parts: Vec<&str> = f.split('/').collect();
        for seg in parts.iter().take(parts.len().saturating_sub(1)) {
            let clean = seg.to_ascii_lowercase();
            if !matches!(
                clean.as_str(),
                "src"
                    | "lib"
                    | "libs"
                    | "app"
                    | "apps"
                    | "pkg"
                    | "packages"
                    | "services"
                    | "crates"
                    | "cmd"
                    | "modules"
                    | "tooling"
                    | "internal"
                    | "."
            ) {
                *dir_counts.entry(sanitize_slug(&clean)).or_insert(0) += 1;
                break;
            }
        }
    }
    dir_counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        .map(|(slug, _)| slug)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "core".to_string())
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if (ch == '-' || ch == '_') && !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}
