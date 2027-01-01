use std::collections::{BTreeMap, BTreeSet, HashMap};

use clap::ValueEnum;
use petgraph::algo::tarjan_scc;
use serde::{Deserialize, Serialize};

use crate::analysis::graph::DependencyGraph;
use crate::planner::partition::PlannedSlice;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExplainFormat {
    Text,
    Mermaid,
    Dot,
    Json,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplainEdge {
    pub unit_id: usize,
    pub path: String,
    pub kind: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplainUnit {
    pub unit_id: usize,
    pub path: String,
    pub slice_index: usize,
    pub layer: String,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub uses_import_ledger: bool,
    pub defined_symbols: Vec<String>,
    pub depends_on: Vec<ExplainEdge>,
    pub required_by: Vec<ExplainEdge>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplainCycleEdge {
    pub from_unit: usize,
    pub from_path: String,
    pub to_unit: usize,
    pub to_path: String,
    pub kind: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplainCycle {
    pub slice_index: usize,
    pub unit_ids: Vec<usize>,
    pub paths: Vec<String>,
    pub edges: Vec<ExplainCycleEdge>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplainSliceSummary {
    pub index: usize,
    pub slug: String,
    pub layer: String,
    pub unit_count: usize,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplainReport {
    pub total_units: usize,
    pub total_edges: usize,
    pub filter_path: Option<String>,
    pub slices: Vec<ExplainSliceSummary>,
    pub cycles: Vec<ExplainCycle>,
    pub units: Vec<ExplainUnit>,
}

pub fn build_explain_report(
    dag: &DependencyGraph,
    slices: &[PlannedSlice],
    filter_path: Option<&str>,
) -> ExplainReport {
    let mut unit_to_slice: HashMap<usize, usize> = HashMap::new();
    for sl in slices {
        for &uid in &sl.unit_ids {
            unit_to_slice.insert(uid, sl.index);
        }
    }

    let mut incoming: BTreeMap<usize, Vec<ExplainEdge>> = BTreeMap::new();
    let mut outgoing: BTreeMap<usize, Vec<ExplainEdge>> = BTreeMap::new();

    for edge in dag.graph.raw_edges() {
        let u_from = dag.graph[edge.source()];
        let u_to = dag.graph[edge.target()];
        let kind = edge.weight.label().to_string();
        let reason = dag
            .edge_reasons
            .get(&(u_from, u_to))
            .cloned()
            .unwrap_or_else(|| kind.clone());
        incoming.entry(u_to).or_default().push(ExplainEdge {
            unit_id: u_from,
            path: dag.units[u_from].path.clone(),
            kind: kind.clone(),
            reason: reason.clone(),
        });
        outgoing.entry(u_from).or_default().push(ExplainEdge {
            unit_id: u_to,
            path: dag.units[u_to].path.clone(),
            kind,
            reason,
        });
    }

    // Detect multi-unit strongly connected components (cycles) that forced units to stay together.
    let mut cycles = Vec::new();
    for scc in tarjan_scc(&dag.graph) {
        if scc.len() <= 1 {
            continue;
        }
        let mut members: Vec<usize> = scc.into_iter().map(|n| dag.graph[n]).collect();
        members.sort_unstable();
        let member_set: BTreeSet<usize> = members.iter().copied().collect();
        let paths: Vec<String> = members
            .iter()
            .map(|&u| dag.units[u].path.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let slice_index = members
            .first()
            .and_then(|u| unit_to_slice.get(u).copied())
            .unwrap_or(1);

        let mut edges = Vec::new();
        for edge in dag.graph.raw_edges() {
            let u_from = dag.graph[edge.source()];
            let u_to = dag.graph[edge.target()];
            if member_set.contains(&u_from) && member_set.contains(&u_to) {
                let kind = edge.weight.label().to_string();
                let reason = dag
                    .edge_reasons
                    .get(&(u_from, u_to))
                    .cloned()
                    .unwrap_or_else(|| kind.clone());
                edges.push(ExplainCycleEdge {
                    from_unit: u_from,
                    from_path: dag.units[u_from].path.clone(),
                    to_unit: u_to,
                    to_path: dag.units[u_to].path.clone(),
                    kind,
                    reason,
                });
            }
        }
        cycles.push(ExplainCycle {
            slice_index,
            unit_ids: members,
            paths,
            edges,
        });
    }

    let norm_filter =
        filter_path.map(|p| p.replace('\\', "/").trim_start_matches("./").to_string());

    let mut units = Vec::new();
    for u in &dag.units {
        if let Some(ref f) = norm_filter
            && !(u.path == *f || u.path.ends_with(f) || u.path.contains(f))
        {
            continue;
        }
        units.push(ExplainUnit {
            unit_id: u.id,
            path: u.path.clone(),
            slice_index: unit_to_slice.get(&u.id).copied().unwrap_or(1),
            layer: u.layer.slug().to_string(),
            added_lines: u.added_lines,
            removed_lines: u.removed_lines,
            uses_import_ledger: u.uses_import_ledger,
            defined_symbols: u.defined_symbols.iter().cloned().collect(),
            depends_on: incoming.remove(&u.id).unwrap_or_default(),
            required_by: outgoing.remove(&u.id).unwrap_or_default(),
        });
    }

    let slice_summaries = slices
        .iter()
        .map(|s| ExplainSliceSummary {
            index: s.index,
            slug: s.slug.clone(),
            layer: s.layer.slug().to_string(),
            unit_count: s.unit_ids.len(),
            files: s.files.clone(),
        })
        .collect();

    ExplainReport {
        total_units: dag.units.len(),
        total_edges: dag.edge_count,
        filter_path: norm_filter,
        slices: slice_summaries,
        cycles,
        units,
    }
}

pub fn render_explain_text(report: &ExplainReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "diffslice explain  ({} unit(s), {} edge(s), {} slice(s))\n",
        report.total_units,
        report.total_edges,
        report.slices.len()
    ));

    if !report.cycles.is_empty() {
        out.push_str(&format!(
            "\nDependency Cycles ({} strongly connected component(s) glued together):\n",
            report.cycles.len()
        ));
        for (idx, cyc) in report.cycles.iter().enumerate() {
            out.push_str(&format!(
                "  Cycle #{} (Slice #{}, {} unit(s)): {}\n",
                idx + 1,
                cyc.slice_index,
                cyc.unit_ids.len(),
                cyc.paths.join(" <-> ")
            ));
            for e in &cyc.edges {
                out.push_str(&format!(
                    "    u{} ({}) --[{}]--> u{} ({})  ({})\n",
                    e.from_unit, e.from_path, e.kind, e.to_unit, e.to_path, e.reason
                ));
            }
        }
    } else {
        out.push_str("\nDependency Cycles: none (pure acyclic DAG)\n");
    }

    out.push_str("\nUnits & Edge Rationale:\n");
    if report.units.is_empty() {
        out.push_str("  (no units matched filter)\n");
    }
    for u in &report.units {
        let ledger = if u.uses_import_ledger {
            " [import-ledger]"
        } else {
            ""
        };
        out.push_str(&format!(
            "  u{:<3} Slice #{:<2} {:<10} {} (+{}/-{}){ledger}\n",
            u.unit_id, u.slice_index, u.layer, u.path, u.added_lines, u.removed_lines
        ));
        if !u.defined_symbols.is_empty() {
            out.push_str(&format!(
                "       symbols: {}\n",
                u.defined_symbols
                    .iter()
                    .take(8)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        for dep in &u.depends_on {
            out.push_str(&format!(
                "       <- depends on u{} ({}) [{}]: {}\n",
                dep.unit_id, dep.path, dep.kind, dep.reason
            ));
        }
        for req in &u.required_by {
            out.push_str(&format!(
                "       -> required by u{} ({}) [{}]: {}\n",
                req.unit_id, req.path, req.kind, req.reason
            ));
        }
    }

    out
}

pub fn render_explain_mermaid(
    dag: &DependencyGraph,
    slices: &[PlannedSlice],
    filter_path: Option<&str>,
) -> String {
    let keep = filtered_unit_set(dag, filter_path);
    let mut out = String::from("flowchart TD\n");

    for sl in slices {
        let slice_nodes: Vec<usize> = sl
            .unit_ids
            .iter()
            .copied()
            .filter(|uid| keep.contains(uid))
            .collect();
        if slice_nodes.is_empty() {
            continue;
        }
        out.push_str(&format!(
            "  subgraph slice_{}[\"Slice {}: {} ({})\"]\n",
            sl.index,
            sl.index,
            escape_quotes(&sl.slug),
            sl.layer.slug()
        ));
        for uid in slice_nodes {
            let u = &dag.units[uid];
            out.push_str(&format!(
                "    u{}[\"u{}: {} (+{}/-{})\"]\n",
                uid,
                uid,
                escape_quotes(&u.path),
                u.added_lines,
                u.removed_lines
            ));
        }
        out.push_str("  end\n");
    }

    for edge in dag.graph.raw_edges() {
        let u_from = dag.graph[edge.source()];
        let u_to = dag.graph[edge.target()];
        if keep.contains(&u_from) && keep.contains(&u_to) {
            out.push_str(&format!(
                "  u{} -->|\"{}\"| u{}\n",
                u_from,
                edge.weight.label(),
                u_to
            ));
        }
    }

    out
}

pub fn render_explain_dot(
    dag: &DependencyGraph,
    slices: &[PlannedSlice],
    filter_path: Option<&str>,
) -> String {
    let keep = filtered_unit_set(dag, filter_path);
    let mut out = String::from("digraph diffslice {\n  rankdir=TB;\n  node [shape=box];\n");

    for sl in slices {
        let slice_nodes: Vec<usize> = sl
            .unit_ids
            .iter()
            .copied()
            .filter(|uid| keep.contains(uid))
            .collect();
        if slice_nodes.is_empty() {
            continue;
        }
        out.push_str(&format!(
            "  subgraph cluster_slice_{} {{\n    label=\"Slice {}: {} ({})\";\n",
            sl.index,
            sl.index,
            escape_quotes(&sl.slug),
            sl.layer.slug()
        ));
        for uid in slice_nodes {
            let u = &dag.units[uid];
            out.push_str(&format!(
                "    u{} [label=\"u{}: {}\\n+{}/-{}\"];\n",
                uid,
                uid,
                escape_quotes(&u.path),
                u.added_lines,
                u.removed_lines
            ));
        }
        out.push_str("  }\n");
    }

    for edge in dag.graph.raw_edges() {
        let u_from = dag.graph[edge.source()];
        let u_to = dag.graph[edge.target()];
        if keep.contains(&u_from) && keep.contains(&u_to) {
            out.push_str(&format!(
                "  u{} -> u{} [label=\"{}\"];\n",
                u_from,
                u_to,
                edge.weight.label()
            ));
        }
    }

    out.push_str("}\n");
    out
}

fn filtered_unit_set(dag: &DependencyGraph, filter_path: Option<&str>) -> BTreeSet<usize> {
    let Some(raw) = filter_path else {
        return (0..dag.units.len()).collect();
    };
    let norm = raw.replace('\\', "/").trim_start_matches("./").to_string();
    let mut matching: BTreeSet<usize> = dag
        .units
        .iter()
        .filter(|u| u.path == norm || u.path.ends_with(&norm) || u.path.contains(&norm))
        .map(|u| u.id)
        .collect();
    // Include 1-hop neighbors so the filtered graph explains WHY the file is connected.
    let seeds: Vec<usize> = matching.iter().copied().collect();
    for uid in seeds {
        for p in dag.predecessors(uid) {
            matching.insert(p);
        }
        for s in dag.successors(uid) {
            matching.insert(s);
        }
    }
    matching
}

fn escape_quotes(s: &str) -> String {
    s.replace('"', "'")
}
