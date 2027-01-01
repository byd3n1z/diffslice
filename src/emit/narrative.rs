use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use petgraph::algo::tarjan_scc;

use crate::analysis::graph::{DependencyGraph, Layer};
use crate::config::CommitStyle;
use crate::emit::EmitOptions;
use crate::git::GitRepo;
use crate::output::PlanOutput;
use crate::planner::partition::PlannedSlice;

/// Deterministic symbol-level delta computed strictly from pure-Rust AST analyses (zero LLM).
#[derive(Debug, Clone, Default)]
pub struct SymbolDelta {
    pub added: BTreeSet<String>,
    pub modified: BTreeSet<String>,
    pub removed: BTreeSet<String>,
}

impl SymbolDelta {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.removed.is_empty()
    }
}

/// Compute the symbols added, modified, and removed by a single planned slice.
pub fn compute_slice_symbol_delta(dag: &DependencyGraph, slice: &PlannedSlice) -> SymbolDelta {
    let mut delta = SymbolDelta::default();
    let slice_unit_set: BTreeSet<usize> = slice.unit_ids.iter().copied().collect();

    // Group slice units by file_idx so we know when all units of a file belong to this slice.
    let mut units_by_file: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &uid in &slice.unit_ids {
        if let Some(u) = dag.units.get(uid) {
            units_by_file.entry(u.file_idx).or_default().push(uid);
        }
    }

    for (file_idx, uids) in units_by_file {
        let Some(new_a) = dag.analyses.get(file_idx) else {
            continue;
        };
        let old_a = dag.old_analyses.get(file_idx).and_then(|o| o.as_ref());
        let all_deleted = uids.iter().all(|&uid| dag.units[uid].is_delete);

        if all_deleted {
            if let Some(oa) = old_a {
                for sym in &oa.defined_symbols {
                    delta.removed.insert(sym.clone());
                }
            }
            continue;
        }

        let mut unit_syms: BTreeSet<String> = BTreeSet::new();
        for &uid in &uids {
            unit_syms.extend(dag.units[uid].defined_symbols.iter().cloned());
        }

        match old_a {
            None => {
                // Brand-new file: symbols in this unit are added.
                if unit_syms.is_empty() {
                    for sym in &new_a.defined_symbols {
                        delta.added.insert(sym.clone());
                    }
                } else {
                    for sym in unit_syms {
                        delta.added.insert(sym);
                    }
                }
            }
            Some(oa) => {
                for sym in unit_syms {
                    if oa.defined_symbols.contains(&sym) {
                        delta.modified.insert(sym);
                    } else {
                        delta.added.insert(sym);
                    }
                }
                // Record removed symbols on the final unit of a modified file.
                let last_uid_for_file = dag
                    .units
                    .iter()
                    .filter(|u| u.file_idx == file_idx)
                    .map(|u| u.id)
                    .max();
                if let Some(last_uid) = last_uid_for_file
                    && slice_unit_set.contains(&last_uid)
                {
                    for sym in &oa.defined_symbols {
                        if !new_a.defined_symbols.contains(sym) {
                            delta.removed.insert(sym.clone());
                        }
                    }
                }
            }
        }
    }

    delta
}

/// Build an AST-informed commit/PR message (Conventional Commit title + symbol summary +
/// dependency rationale + stack table + trailers) when the dependency graph is available.
pub fn build_rich_commit_message(
    repo: &GitRepo,
    dag: Option<&DependencyGraph>,
    slices: &[PlannedSlice],
    slice_idx: usize,
    base_label: &str,
    opts: &EmitOptions,
) -> String {
    let slice = &slices[slice_idx];
    let total = slices.len();

    let raw_title = if let Some(custom) = &slice.custom_title {
        custom.trim().to_string()
    } else {
        match opts.commit_style {
            CommitStyle::Slice => format!("slice({}/{total}): {}", slice.index, slice.slug),
            CommitStyle::Conventional => format_semantic_conventional_title(dag, slice),
        }
    };

    let title = match &opts.title_prefix {
        Some(pref) if !pref.trim().is_empty() => format!("{} {raw_title}", pref.trim()),
        _ => raw_title,
    };

    let mut body = if let Some(custom_body) = &slice.custom_body {
        format!("{title}\n\n{}\n", custom_body.trim())
    } else {
        let mut s = format!("{title}\n\n");

        if let Some(dag) = dag {
            let delta = compute_slice_symbol_delta(dag, slice);
            if !delta.is_empty() {
                s.push_str("Symbol changes:\n");
                if !delta.added.is_empty() {
                    s.push_str(&format!(
                        "- Added: {}\n",
                        format_symbol_list(&delta.added, 8)
                    ));
                }
                if !delta.modified.is_empty() {
                    s.push_str(&format!(
                        "- Updated: {}\n",
                        format_symbol_list(&delta.modified, 8)
                    ));
                }
                if !delta.removed.is_empty() {
                    s.push_str(&format!(
                        "- Removed: {}\n",
                        format_symbol_list(&delta.removed, 8)
                    ));
                }
                s.push('\n');
            }

            let (depends_on, required_by) = slice_dependency_rationale(dag, slices, slice_idx);
            if !depends_on.is_empty() || !required_by.is_empty() {
                s.push_str("Dependency rationale:\n");
                for line in depends_on {
                    s.push_str(&format!("- Depends on {line}\n"));
                }
                for line in required_by {
                    s.push_str(&format!("- Required by {line}\n"));
                }
                s.push('\n');
            }
        }

        let status = if slice.verified {
            "compiler-verified"
        } else {
            "static AST/DAG"
        };
        s.push_str(&format!(
            "Layer: {} ({}, +{}/-{} LOC)\n",
            slice.layer.slug(),
            status,
            slice.added_lines,
            slice.removed_lines
        ));
        if let Some(risk) = &slice.risk
            && !risk.reasons.is_empty()
        {
            s.push_str(&format!(
                "Risk: {} ({})\n",
                risk.level.label(),
                risk.reasons.join("; ")
            ));
        }
        if !slice.owners.is_empty() {
            s.push_str(&format!("Owners: {}\n", slice.owners.join(", ")));
        }

        s.push_str(&format!("\nFiles ({}):\n", slice.files.len()));
        for f in slice.files.iter().take(25) {
            s.push_str(&format!("- {f}\n"));
        }
        if slice.files.len() > 25 {
            s.push_str(&format!("- ... and {} more\n", slice.files.len() - 25));
        }

        if slices.len() > 1 {
            s.push_str(&format!("\nStack (base: {base_label}):\n"));
            for (idx, sl) in slices.iter().enumerate() {
                let marker = if idx == slice_idx { " <- current" } else { "" };
                s.push_str(&format!(
                    "- {}/{total}: {} (+{}/-{}){marker}\n",
                    sl.index, sl.slug, sl.added_lines, sl.removed_lines
                ));
            }
        }

        s
    };

    append_trailers(repo, opts, &mut body);
    body
}

pub fn format_semantic_conventional_title(
    dag: Option<&DependencyGraph>,
    slice: &PlannedSlice,
) -> String {
    let scope_from_slug = slice
        .slug
        .split_once('-')
        .map(|(_, rest)| rest)
        .unwrap_or(&slice.slug);

    let (kind, scope_str) = match slice.layer {
        Layer::Config => ("chore", "config"),
        Layer::Migrations => ("chore", "migrations"),
        Layer::Types => ("feat", "types"),
        Layer::Core => ("feat", scope_from_slug),
        Layer::Api => ("feat", "api"),
        Layer::Tests => ("test", scope_from_slug),
        Layer::Docs => ("docs", ""),
    };

    // Migration-specific subject line using Alembic/Django/SQL revision chain metadata.
    if slice.layer == Layer::Migrations
        && let Some(dag) = dag
        && let Some(mig_desc) = summarize_migrations(dag, slice)
    {
        return format!("{kind}({scope_str}): {mig_desc}");
    }

    let summary = if let Some(dag) = dag {
        let delta = compute_slice_symbol_delta(dag, slice);
        if !delta.is_empty() {
            summarize_symbol_delta(&delta, slice.layer)
        } else {
            format!("update {}", summarize_files(&slice.files))
        }
    } else {
        format!("update {}", summarize_files(&slice.files))
    };

    let raw = if scope_str.is_empty() {
        format!("{kind}: {summary}")
    } else {
        format!("{kind}({scope_str}): {summary}")
    };
    truncate_subject(&raw, 72)
}

fn summarize_migrations(dag: &DependencyGraph, slice: &PlannedSlice) -> Option<String> {
    let mut revs: Vec<(String, Option<String>)> = Vec::new();
    let mut seen = BTreeSet::new();
    for &uid in &slice.unit_ids {
        let fidx = dag.units[uid].file_idx;
        let meta = &dag.analyses[fidx].migration;
        if let Some(rev) = &meta.alembic_revision
            && seen.insert(rev.clone())
        {
            revs.push((rev.clone(), meta.alembic_down_revisions.first().cloned()));
        }
    }
    if revs.is_empty() {
        return None;
    }
    if revs.len() == 1 {
        let (rev, down) = &revs[0];
        return Some(match down {
            Some(prev) => format!("apply {rev} after {prev}"),
            None => format!("apply {rev}"),
        });
    }
    Some(format!(
        "apply {} and {} (+{} more)",
        revs[0].0,
        revs[1].0,
        revs.len().saturating_sub(2)
    ))
}

fn summarize_symbol_delta(delta: &SymbolDelta, layer: Layer) -> String {
    let add_verb = match layer {
        Layer::Types => "define",
        Layer::Tests => "cover",
        _ => "add",
    };

    if !delta.added.is_empty() && delta.modified.is_empty() && delta.removed.is_empty() {
        format!("{add_verb} {}", format_symbol_list(&delta.added, 3))
    } else if !delta.added.is_empty() && !delta.modified.is_empty() {
        format!(
            "{add_verb} {} and update {}",
            format_symbol_list(&delta.added, 2),
            format_symbol_list(&delta.modified, 2)
        )
    } else if !delta.modified.is_empty() {
        format!("update {}", format_symbol_list(&delta.modified, 3))
    } else {
        format!("remove {}", format_symbol_list(&delta.removed, 3))
    }
}

fn format_symbol_list(syms: &BTreeSet<String>, max_show: usize) -> String {
    let items: Vec<&String> = syms.iter().take(max_show).collect();
    match (syms.len(), items.len()) {
        (0, _) => String::new(),
        (1, _) => items[0].to_string(),
        (2, 2) => format!("{} and {}", items[0], items[1]),
        (n, shown) if n <= max_show => {
            let head = items[..shown - 1]
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!("{head} and {}", items[shown - 1])
        }
        (n, _) => {
            let head = items
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!("{head} (+{} more)", n - max_show)
        }
    }
}

fn summarize_files(files: &[String]) -> String {
    let names: Vec<String> = files
        .iter()
        .take(2)
        .map(|f| {
            Path::new(f)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(f.as_str())
                .to_string()
        })
        .collect();
    match files.len() {
        0 => "changes".to_string(),
        1 => names[0].clone(),
        2 => format!("{} and {}", names[0], names[1]),
        n => format!("{}, {} (+{} more)", names[0], names[1], n - 2),
    }
}

fn truncate_subject(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_chars.saturating_sub(3)).collect();
        format!("{head}...")
    }
}

fn slice_dependency_rationale(
    dag: &DependencyGraph,
    slices: &[PlannedSlice],
    slice_idx: usize,
) -> (Vec<String>, Vec<String>) {
    let mut unit_to_slice: HashMap<usize, usize> = HashMap::new();
    for (sidx, sl) in slices.iter().enumerate() {
        for &uid in &sl.unit_ids {
            unit_to_slice.insert(uid, sidx);
        }
    }

    let mut incoming: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    let mut outgoing: BTreeMap<usize, Vec<String>> = BTreeMap::new();

    for edge in dag.graph.raw_edges() {
        let u_from = dag.graph[edge.source()];
        let u_to = dag.graph[edge.target()];
        let Some(&s_from) = unit_to_slice.get(&u_from) else {
            continue;
        };
        let Some(&s_to) = unit_to_slice.get(&u_to) else {
            continue;
        };
        if s_from == s_to {
            continue;
        }
        let reason = dag
            .edge_reasons
            .get(&(u_from, u_to))
            .cloned()
            .unwrap_or_else(|| edge.weight.label().to_string());
        if s_to == slice_idx {
            incoming.entry(s_from).or_default().push(reason);
        } else if s_from == slice_idx {
            outgoing.entry(s_to).or_default().push(reason);
        }
    }

    let depends_on = incoming
        .into_iter()
        .map(|(sidx, reasons)| {
            let sl = &slices[sidx];
            format!(
                "Slice #{} (`{}`) — {} ({} edge(s))",
                sl.index,
                sl.slug,
                reasons[0],
                reasons.len()
            )
        })
        .collect();

    let required_by = outgoing
        .into_iter()
        .map(|(sidx, reasons)| {
            let sl = &slices[sidx];
            format!(
                "Slice #{} (`{}`) — {} ({} edge(s))",
                sl.index,
                sl.slug,
                reasons[0],
                reasons.len()
            )
        })
        .collect();

    (depends_on, required_by)
}

fn append_trailers(repo: &GitRepo, opts: &EmitOptions, body: &mut String) {
    let mut trailer_lines = Vec::new();
    if opts.signoff {
        let (name, email) = repo.resolve_identity();
        let n = name.unwrap_or_else(|| "DiffSlice".to_string());
        let e = email.unwrap_or_else(|| "diffslice@local".to_string());
        trailer_lines.push(format!("Signed-off-by: {n} <{e}>"));
    }
    for t in &opts.trailers {
        let clean = t.trim();
        if !clean.is_empty() {
            trailer_lines.push(clean.to_string());
        }
    }
    if !trailer_lines.is_empty() {
        body.push('\n');
        for line in trailer_lines {
            body.push_str(&line);
            body.push('\n');
        }
    }
}

/// Render a sticky GitHub PR comment (`diffslice plan --format github-comment`) containing the
/// slice plan table, key AST symbols, a Mermaid slice DAG, and cycle warnings.
pub fn render_github_pr_comment(out: &PlanOutput<'_>, dag: &DependencyGraph) -> String {
    let mut md = String::new();
    md.push_str("<!-- diffslice-plan -->\n");
    md.push_str("## DiffSlice Stack Plan\n\n");

    // Do not forward user-supplied shell commands or raw diagnostics to a PR.
    let oracle_summary = if out.report.oracle_runs == 0 {
        "static AST/DAG".to_owned()
    } else {
        format!(
            "{} run(s), {} cache hit(s)",
            out.report.oracle_runs, out.report.oracle_cache_hits
        )
    };
    let base = out.range.base_commit.chars().take(12).collect::<String>();
    let head = out
        .range
        .target_commit
        .as_deref()
        .unwrap_or("local snapshot")
        .chars()
        .take(14)
        .collect::<String>();
    md.push_str(&format!(
        "Analyzed `{}..{}`: **{} file(s)**, **{} unit(s)**, **{} slice(s)** — verification: **{}** (`{} ms`).\n\n",
        base,
        head,
        out.total_files,
        out.total_units,
        out.report.slices.len(),
        oracle_summary,
        out.report.duration_ms
    ));

    md.push_str("| # | Slice | Layer | Files | Churn | Key Symbols | Risk | Owners | Status |\n");
    md.push_str("| :-: | :--- | :--- | :-: | :--- | :--- | :-: | :--- | :-: |\n");
    for sl in &out.report.slices {
        let delta = compute_slice_symbol_delta(dag, sl);
        let mut sym_preview = BTreeSet::new();
        sym_preview.extend(delta.added);
        sym_preview.extend(delta.modified);
        let sym_col = if sym_preview.is_empty() {
            "-".to_string()
        } else {
            crate::insights::markdown(&format_symbol_list(&sym_preview, 3))
        };
        let risk_col = sl
            .risk
            .as_ref()
            .map(|r| r.level.label().to_ascii_uppercase())
            .unwrap_or_else(|| "LOW".to_string());
        let owner_col = if sl.owners.is_empty() {
            "-".to_string()
        } else {
            sl.owners
                .iter()
                .take(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        };
        let status = out
            .report
            .evidence
            .iter()
            .find(|e| e.index == sl.index && Some(&e.tree_sha) == sl.tree_sha.as_ref())
            .map(|e| e.result.to_ascii_uppercase())
            .unwrap_or_else(|| "STATIC".into());
        md.push_str(&format!(
            "| {} | `{}` | `{}` | {} | `+{}/-{}` | {} | `{}` | {} | {} |\n",
            sl.index,
            crate::explain::diagram_label(&sl.slug),
            sl.layer.slug(),
            sl.files.len(),
            sl.added_lines,
            sl.removed_lines,
            sym_col,
            risk_col,
            crate::insights::markdown(&owner_col),
            status
        ));
    }

    if out.report.lossless_verified {
        let short_tree = out
            .report
            .target_tree_sha
            .chars()
            .take(12)
            .collect::<String>();
        md.push_str(&format!(
            "\n> Lossless proof verified: tree of slice {} matches the effective target (`{short_tree}`). {} excluded path(s).\n",
            out.report.slices.len(),
            out.range.excluded_paths.len()
        ));
    }
    // Compact slice-level Mermaid DAG when more than one slice exists.
    if out.report.slices.len() > 1 {
        let mut unit_to_slice: HashMap<usize, usize> = HashMap::new();
        for (i, sl) in out.report.slices.iter().enumerate() {
            for &uid in &sl.unit_ids {
                unit_to_slice.insert(uid, i);
            }
        }
        let mut slice_edges: BTreeSet<(usize, usize)> = BTreeSet::new();
        for edge in dag.graph.raw_edges() {
            let u_from = dag.graph[edge.source()];
            let u_to = dag.graph[edge.target()];
            if let (Some(&sf), Some(&st)) = (unit_to_slice.get(&u_from), unit_to_slice.get(&u_to))
                && sf != st
            {
                slice_edges.insert((sf, st));
            }
        }
        md.push_str("\n```mermaid\nflowchart LR\n");
        for sl in &out.report.slices {
            md.push_str(&format!(
                "  S{}[\"{}. {} (+{}/-{})\"]\n",
                sl.index,
                sl.index,
                crate::explain::diagram_label(&sl.slug),
                sl.added_lines,
                sl.removed_lines
            ));
        }
        for (sf, st) in slice_edges {
            md.push_str(&format!(
                "  S{} --> S{}\n",
                out.report.slices[sf].index, out.report.slices[st].index
            ));
        }
        md.push_str("```\n");
    }

    let cycles: Vec<Vec<usize>> = tarjan_scc(&dag.graph)
        .into_iter()
        .filter(|c| c.len() > 1)
        .map(|c| c.into_iter().map(|n| dag.graph[n]).collect())
        .collect();
    if !cycles.is_empty() {
        md.push_str(&format!(
            "\n> **Dependency cycle note:** detected {} strongly connected component cycle(s) that kept coupled files together. Run `diffslice explain` locally to inspect the exact cycle edges.\n",
            cycles.len()
        ));
    }

    md.push_str(
        "\nReview the exact source revision and exclusions locally. Regenerate and inspect the plan, then preview with `diffslice apply --from-plan plan.json --dry-run` before changing branches.\n",
    );
    md
}
