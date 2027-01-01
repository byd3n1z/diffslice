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
    #[serde(default)]
    pub reasons: Vec<String>,
    /// One-based diff hunk numbers for the referenced unit, if hunk-based.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_hunks: Vec<usize>,
    /// Whether this edge must be preserved, as opposed to a grouping preference.
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplainUnit {
    pub unit_id: usize,
    pub path: String,
    pub slice_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_slice_index: Option<usize>,
    #[serde(default)]
    pub analysis_coverage: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    pub layer: String,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub uses_import_ledger: bool,
    pub defined_symbols: Vec<String>,
    #[serde(default)]
    pub declaration_lines: Vec<usize>,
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
    #[serde(default)]
    pub rationale: Vec<String>,
    #[serde(default)]
    pub symbols: Vec<String>,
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
        let reference = |unit_id: usize| ExplainEdge {
            unit_id,
            path: dag.units[unit_id].path.clone(),
            source_hunks: dag.units[unit_id]
                .hunk_indices
                .iter()
                .map(|h| h + 1)
                .collect(),
            kind: kind.clone(),
            reasons: reason.split("; ").map(str::to_owned).collect(),
            reason: reason.clone(),
            required: edge.weight.is_hard(),
        };
        incoming.entry(u_to).or_default().push(reference(u_from));
        outgoing.entry(u_from).or_default().push(reference(u_to));
    }

    for edges in incoming.values_mut().chain(outgoing.values_mut()) {
        edges.sort_by_key(|e| e.unit_id);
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
        let analysis = if u.is_delete {
            dag.old_analyses.get(u.file_idx).and_then(Option::as_ref)
        } else {
            dag.analyses.get(u.file_idx)
        };
        let declaration_lines = analysis
            .into_iter()
            .flat_map(|a| &a.blocks)
            .filter(|b| {
                b.defined_symbols
                    .iter()
                    .any(|s| u.defined_symbols.contains(s))
            })
            .map(|b| b.start_line + 1)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        units.push(ExplainUnit {
            unit_id: u.id,
            path: u.path.clone(),
            slice_index: unit_to_slice.get(&u.id).copied().unwrap_or(1),
            initial_slice_index: None,
            analysis_coverage: analysis.map_or("unavailable", |a| a.coverage()).into(),
            fallback_reason: analysis.and_then(|a| a.fallback_reason).map(str::to_owned),
            layer: u.layer.slug().to_string(),
            added_lines: u.added_lines,
            removed_lines: u.removed_lines,
            uses_import_ledger: u.uses_import_ledger,
            defined_symbols: u.defined_symbols.iter().cloned().collect(),
            declaration_lines,
            depends_on: incoming.remove(&u.id).unwrap_or_default(),
            required_by: outgoing.remove(&u.id).unwrap_or_default(),
        });
    }

    let slice_summaries = slices
        .iter()
        .map(|s| {
            let delta = crate::emit::narrative::compute_slice_symbol_delta(dag, s);
            let mut rationale = Vec::new();
            if cycles.iter().any(|c| c.slice_index == s.index) {
                rationale.push("Dependency cycle keeps related units together".to_string());
            }
            if !s.owners.is_empty() {
                rationale.push(format!("Owners: {}", s.owners.join(", ")));
            }
            ExplainSliceSummary {
                index: s.index,
                slug: s.slug.clone(),
                layer: s.layer.slug().to_string(),
                unit_count: s.unit_ids.len(),
                files: s.files.clone(),
                symbols: delta
                    .added
                    .iter()
                    .map(|v| format!("+{v}"))
                    .chain(delta.modified.iter().map(|v| format!("~{v}")))
                    .chain(delta.removed.iter().map(|v| format!("-{v}")))
                    .collect(),
                rationale,
            }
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

    for slice in &report.slices {
        out.push_str(&format!("\nSlice #{}  {}\n", slice.index, slice.slug));
        for line in &slice.rationale {
            out.push_str(&format!("  {line}\n"));
        }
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
        if let Some(reason) = &u.fallback_reason {
            out.push_str(&format!("       analysis fallback: {reason}\n"));
        }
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
        if !u.declaration_lines.is_empty() {
            out.push_str(&format!(
                "       declaration lines: {:?}\n",
                u.declaration_lines
            ));
        }
        for dep in &u.depends_on {
            out.push_str(&format!(
                "       <- depends on u{} ({}) [{}, {}]: {}\n",
                dep.unit_id,
                dep.path,
                dep.kind,
                if dep.required {
                    "required"
                } else {
                    "preference"
                },
                dep.reason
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

/// Reuse the same renderer for a graph built in-process and one recorded in a plan.
pub fn render_recorded_graph(report: &ExplainReport, dot: bool) -> String {
    let mut out = if dot {
        String::from("digraph diffslice {\n  rankdir=TB;\n  node [shape=box];\n")
    } else {
        String::from("flowchart TD\n")
    };
    let visible: BTreeSet<_> = report.units.iter().map(|u| u.unit_id).collect();
    let mut by_slice: BTreeMap<usize, Vec<&ExplainUnit>> = BTreeMap::new();
    for u in &report.units {
        by_slice.entry(u.slice_index).or_default().push(u);
    }
    for sl in &report.slices {
        let Some(nodes) = by_slice.get(&sl.index) else {
            continue;
        };
        let title = diagram_label(&format!("Slice {}: {} ({})", sl.index, sl.slug, sl.layer));
        if dot {
            out.push_str(&format!(
                "  subgraph cluster_slice_{} {{\n    label=\"{}\";\n",
                sl.index, title
            ));
        } else {
            out.push_str(&format!("  subgraph slice_{}[\"{}\"]\n", sl.index, title));
        }
        for u in nodes {
            let label = diagram_label(&format!(
                "u{}: {} (+{}/-{})",
                u.unit_id, u.path, u.added_lines, u.removed_lines
            ));
            if dot {
                out.push_str(&format!("    u{} [label=\"{}\"];\n", u.unit_id, label));
            } else {
                out.push_str(&format!("    u{}[\"{}\"]\n", u.unit_id, label));
            }
        }
        out.push_str(if dot { "  }\n" } else { "  end\n" });
    }
    for u in &report.units {
        for e in &u.depends_on {
            if !visible.contains(&e.unit_id) {
                continue;
            }
            let label = diagram_label(&e.kind);
            if dot {
                out.push_str(&format!(
                    "  u{} -> u{} [label=\"{}\"];\n",
                    e.unit_id, u.unit_id, label
                ));
            } else {
                out.push_str(&format!(
                    "  u{} -->|\"{}\"| u{}\n",
                    e.unit_id, label, u.unit_id
                ));
            }
        }
    }
    if dot {
        out.push_str("}\n");
    }
    out
}

pub(crate) fn diagram_label(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || " ._-/():+".contains(c) {
                c
            } else {
                ' '
            }
        })
        .collect()
}

fn live_graph(
    dag: &DependencyGraph,
    slices: &[PlannedSlice],
    filter_path: Option<&str>,
    dot: bool,
) -> String {
    let mut report = build_explain_report(dag, slices, None);
    if let Some(filter) = filter_path {
        let keep = filtered_unit_set(dag, Some(filter));
        report.units.retain(|u| keep.contains(&u.unit_id));
    }
    render_recorded_graph(&report, dot)
}

pub fn render_explain_mermaid(
    dag: &DependencyGraph,
    slices: &[PlannedSlice],
    filter_path: Option<&str>,
) -> String {
    live_graph(dag, slices, filter_path, false)
}

pub fn render_explain_dot(
    dag: &DependencyGraph,
    slices: &[PlannedSlice],
    filter_path: Option<&str>,
) -> String {
    live_graph(dag, slices, filter_path, true)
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

/// Keep the graph facts and decision trace in the saved artifact. Never copy raw
/// compiler diagnostics here: they can contain paths, command lines and source.
pub fn recorded_explanation(
    dag: &DependencyGraph,
    report: &crate::planner::converge::ConvergenceReport,
    cfg: &crate::config::RuntimeConfig,
) -> ExplainReport {
    let mut snapshot = build_explain_report(dag, &report.slices, None);
    let initial = crate::planner::partition::initial_partition(dag, cfg);
    // Reproduce the pre-limit groups only when the limit might have merged them.
    // Ownership and ordering inputs are held in the same graph as the final plan.
    let mut merged_by_limit = BTreeSet::new();
    if initial.len() == cfg.max_slices && dag.units.len() > cfg.max_slices {
        let mut unrestricted = cfg.clone();
        unrestricted.max_slices = usize::MAX;
        let groups = crate::planner::partition::initial_partition(dag, &unrestricted);
        if groups.len() > cfg.max_slices {
            let membership: BTreeMap<_, _> = groups
                .iter()
                .flat_map(|s| s.unit_ids.iter().map(move |&u| (u, s.index)))
                .collect();
            for s in &initial {
                if s.unit_ids
                    .windows(2)
                    .any(|pair| membership[&pair[0]] != membership[&pair[1]])
                {
                    merged_by_limit.insert(s.index);
                }
            }
        }
    }
    let positions: BTreeMap<_, _> = initial
        .iter()
        .flat_map(|s| s.unit_ids.iter().map(move |&u| (u, s.index)))
        .collect();
    for u in &mut snapshot.units {
        u.initial_slice_index = positions.get(&u.unit_id).copied();
    }
    let final_pos: BTreeMap<_, _> = snapshot
        .units
        .iter()
        .map(|u| (u.unit_id, u.slice_index))
        .collect();
    let mut previous: Option<&PlannedSlice> = None;
    for (summary, s) in snapshot.slices.iter_mut().zip(&report.slices) {
        let original: BTreeSet<_> = s.unit_ids.iter().filter_map(|u| positions.get(u)).collect();
        if original.iter().any(|&i| merged_by_limit.contains(i)) {
            summary.rationale.push(format!(
                "Initial groups were combined to respect the {} slice limit",
                cfg.max_slices
            ));
        }
        let owners = crate::planner::partition::owner_groups(dag, &s.unit_ids);
        if owners.len() > 1 {
            summary.rationale.push(format!(
                "{} ownership groups share this slice",
                owners.len()
            ));
        }
        let trace = s
            .unit_ids
            .iter()
            .filter_map(|u| positions.get(u).map(|i| format!("u{u} from #{i}")))
            .collect::<Vec<_>>();
        if original.len() > 1 || original.first().is_some_and(|n| **n != s.index) {
            summary
                .rationale
                .push(format!("Initial grouping: {}", trace.join(", ")));
        }
        let mut providers = BTreeSet::new();
        for &uid in &s.unit_ids {
            for provider in dag.predecessors(uid) {
                if let Some(&idx) = final_pos.get(&provider)
                    && idx != s.index
                {
                    providers.insert(idx);
                }
            }
        }
        if !providers.is_empty() {
            summary.rationale.push(format!(
                "Depends on slices {}",
                providers
                    .iter()
                    .map(|i| format!("#{i}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let cost = |sl: &PlannedSlice| {
            sl.unit_ids
                .iter()
                .map(|&id| {
                    let u = &dag.units[id];
                    if crate::config::path_excluded_from_loc(&u.path, &cfg.exclude_from_loc) {
                        1
                    } else {
                        u.churn()
                    }
                })
                .sum::<usize>()
        };
        let size = cost(s);
        summary.rationale.push(format!(
            "Size budget: {size} / {} weighted lines",
            cfg.max_loc
        ));
        if size > cfg.max_loc {
            summary.rationale.push(
                "Soft size budget exceeded. Check cycle, slice limit and verification events"
                    .into(),
            );
        }
        if let Some(before) = previous {
            if before.layer != s.layer {
                summary.rationale.push(format!(
                    "Layer boundary: {} to {}",
                    before.layer.slug(),
                    s.layer.slug()
                ));
            }
            if (cfg.respect_codeowners
                || cfg.strict_owners
                || cfg.strategy == crate::config::Strategy::Review)
                && !s.owners.is_empty()
                && !before.owners.is_empty()
                && before.owners != s.owners
            {
                summary
                    .rationale
                    .push("Owner boundary between neighboring groups".into());
            }
            if cost(before).saturating_add(size) > cfg.max_loc {
                summary
                    .rationale
                    .push("Joining the previous slice would exceed the size budget".into());
            }
        }
        for event in report.events.iter().filter(|e| e.slice_index == s.index) {
            let reason = match event.action.as_str() {
                "coalesce" => "merged the next group after a failed check",
                "pull_provider" => "moved a missing provider earlier",
                "push_consumer" => "delayed a failing consumer",
                "bisect_pull" => "moved a verified subset of the next group earlier",
                _ => "changed the candidate grouping",
            };
            summary.rationale.push(format!(
                "Verification at step #{}: {reason}",
                event.slice_index
            ));
        }
        let status = report
            .evidence
            .iter()
            .find(|e| e.index == s.index && s.tree_sha.as_ref() == Some(&e.tree_sha));
        if let Some(e) = status {
            summary.rationale.push(format!(
                "Recorded checks: {}. Coverage: {}. Execution: {}.",
                e.result, e.coverage, e.execution
            ));
            if !e.uncovered_paths.is_empty() {
                summary.rationale.push(format!(
                    "Outside coverage: {}",
                    e.uncovered_paths.join(", ")
                ));
            }
            if e.execution == "skipped" {
                let reason = if cfg.no_verify {
                    "Verification was disabled"
                } else if e.coverage == "not_required" {
                    "No supported source code in this prefix"
                } else {
                    "No applicable verifier was selected"
                };
                summary.rationale.push(reason.into());
            }
        } else {
            summary
                .rationale
                .push("No recorded verification evidence for this tree".into());
        }
        previous = Some(s);
    }
    snapshot
}
