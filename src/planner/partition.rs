use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};

use petgraph::algo::tarjan_scc;
use serde::{Deserialize, Serialize};

use crate::analysis::graph::{DependencyGraph, Layer};
use crate::config::RuntimeConfig;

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
}

/// Build an initial dependency-respecting, layer-aware slice partition using Tarjan SCC cycle
/// collapsing and deterministic priority topological packing.
pub fn initial_partition(dag: &DependencyGraph, cfg: &RuntimeConfig) -> Vec<PlannedSlice> {
    if dag.units.is_empty() {
        return Vec::new();
    }

    // 1. Collapse cycles into SCC super-nodes.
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

    // Compute sort key for each SCC: (min_layer, earliest_path, scc_id).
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

    let scc_key = |sid: usize| -> (Layer, String, usize) {
        let path = scc_units[sid]
            .iter()
            .map(|&u| dag.units[u].path.clone())
            .min()
            .unwrap_or_default();
        (scc_layer[sid], path, sid)
    };

    // 2. Deterministic priority Kahn topological sort.
    let mut heap: BinaryHeap<Reverse<(Layer, String, usize)>> = BinaryHeap::new();
    for (sid, &deg) in in_degree.iter().enumerate() {
        if deg == 0 {
            heap.push(Reverse(scc_key(sid)));
        }
    }

    let mut topo_sccs = Vec::with_capacity(num_sccs);
    while let Some(Reverse((_, _, sid))) = heap.pop() {
        topo_sccs.push(sid);
        for &next in &scc_adj[sid] {
            in_degree[next] -= 1;
            if in_degree[next] == 0 {
                heap.push(Reverse(scc_key(next)));
            }
        }
    }

    // 3. Pack topologically ordered SCCs into slices respecting layer transitions and `--max-loc`.
    let mut raw_slices: Vec<Vec<usize>> = Vec::new();
    let mut current_units: Vec<usize> = Vec::new();
    let mut current_loc: usize = 0;
    let mut current_layer: Option<Layer> = None;

    for sid in topo_sccs {
        let members = &scc_units[sid];
        let scc_loc: usize = members.iter().map(|&u| dag.units[u].churn()).sum();
        let layer = scc_layer[sid];

        let should_flush = !current_units.is_empty()
            && (current_layer.is_some_and(|cl| cl != layer) || current_loc + scc_loc > cfg.max_loc);

        if should_flush {
            raw_slices.push(std::mem::take(&mut current_units));
            current_loc = 0;
        }

        current_units.extend_from_slice(members);
        current_loc += scc_loc;
        current_layer = Some(layer);
    }

    if !current_units.is_empty() {
        raw_slices.push(current_units);
    }

    // 4. Enforce `--max-slices` by merging the smallest adjacent slice pair (preserving DAG order).
    while raw_slices.len() > cfg.max_slices && raw_slices.len() > 1 {
        let mut best_idx = 0usize;
        let mut best_score = usize::MAX;

        for i in 0..(raw_slices.len() - 1) {
            let loc_a: usize = raw_slices[i].iter().map(|&u| dag.units[u].churn()).sum();
            let loc_b: usize = raw_slices[i + 1]
                .iter()
                .map(|&u| dag.units[u].churn())
                .sum();
            let layer_a = dominant_layer(dag, &raw_slices[i]);
            let layer_b = dominant_layer(dag, &raw_slices[i + 1]);
            // Strongly prefer merging adjacent slices of the same layer first.
            let layer_penalty = if layer_a == layer_b { 0 } else { 10_000 };
            let score = layer_penalty + loc_a + loc_b;
            if score < best_score {
                best_score = score;
                best_idx = i;
            }
        }

        let merged = raw_slices.remove(best_idx + 1);
        raw_slices[best_idx].extend(merged);
    }

    finalize_slices(dag, raw_slices)
}

/// Rebuild `PlannedSlice` metadata (clean slugs, file lists, LOC totals) after any unit movement
/// or slice coalescing.
pub fn finalize_slices(dag: &DependencyGraph, raw_slices: Vec<Vec<usize>>) -> Vec<PlannedSlice> {
    let non_empty: Vec<Vec<usize>> = raw_slices.into_iter().filter(|s| !s.is_empty()).collect();

    let mut slug_counts: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::with_capacity(non_empty.len());

    for (idx, mut unit_ids) in non_empty.into_iter().enumerate() {
        unit_ids.sort_unstable();
        unit_ids.dedup();

        let layer = dominant_layer(dag, &unit_ids);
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
        });
    }

    out
}

pub fn dominant_layer(dag: &DependencyGraph, unit_ids: &[usize]) -> Layer {
    let mut counts: HashMap<Layer, usize> = HashMap::new();
    for &uid in unit_ids {
        *counts.entry(dag.units[uid].layer).or_insert(0) += dag.units[uid].churn();
    }
    counts
        .into_iter()
        .max_by_key(|(layer, weight)| (*weight, Reverse(*layer)))
        .map(|(layer, _)| layer)
        .unwrap_or(Layer::Core)
}

fn infer_slice_slug(layer: Layer, files: &[String]) -> String {
    if layer != Layer::Core {
        return layer.slug().to_string();
    }
    // Try to derive a meaningful directory slug (e.g. `src/billing/invoice.ts` -> `billing`).
    let mut dir_counts: HashMap<String, usize> = HashMap::new();
    for f in files {
        let parts: Vec<&str> = f.split('/').collect();
        for seg in parts.iter().take(parts.len().saturating_sub(1)) {
            let clean = seg.to_ascii_lowercase();
            if !matches!(
                clean.as_str(),
                "src" | "lib" | "app" | "pkg" | "packages" | "internal" | "."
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
