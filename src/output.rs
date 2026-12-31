use serde::Serialize;

use crate::emit::EmitResult;
use crate::git::ResolvedRange;
use crate::planner::converge::ConvergenceReport;

#[derive(Debug, Serialize)]
pub struct PlanOutput<'a> {
    pub range: &'a ResolvedRange,
    pub total_files: usize,
    pub total_units: usize,
    pub graph_edges: usize,
    pub report: &'a ConvergenceReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emit: Option<&'a EmitResult>,
}

#[derive(Debug, Serialize)]
pub struct VerifyLayerStatus {
    pub rev: String,
    pub commit_sha: String,
    pub passed: bool,
    pub new_error_count: usize,
    pub sample_error: Option<String>,
    pub duration_ms: u128,
}

#[derive(Debug, Serialize)]
pub struct VerifyOutput {
    pub base: String,
    pub oracles_used: Vec<String>,
    pub baseline_preexisting_errors: usize,
    pub all_passed: bool,
    pub layers: Vec<VerifyLayerStatus>,
}

pub fn print_plan_human(out: &PlanOutput<'_>) {
    println!(
        "diffslice  {}..{}  ({} files, {} units, {} dependency edges)",
        out.range.base_label,
        out.range.target_label,
        out.total_files,
        out.total_units,
        out.graph_edges
    );

    if let Some(warn) = &out.range.dirty_warning {
        println!("  [warn] {warn}");
    }

    if !out.report.oracles_used.is_empty() {
        println!(
            "  oracles: {} ({} run(s), {} ms)",
            out.report.oracles_used.join(", "),
            out.report.oracle_runs,
            out.report.duration_ms
        );
    }

    for note in &out.report.notes {
        println!("  [note] {note}");
    }

    for ev in &out.report.events {
        println!(
            "  [converge] slice #{}: {} — {}",
            ev.slice_index, ev.action, ev.detail
        );
    }

    println!();
    println!("  #  SLICE                    LAYER    FILES  CHURN       STATUS");
    println!("  --------------------------------------------------------------------");
    for s in &out.report.slices {
        let churn = format!("+{}/-{}", s.added_lines, s.removed_lines);
        let status = if s.verified { "VERIFIED" } else { "STATIC" };
        println!(
            "  {:<2} {:<24} {:<8} {:<6} {:<11} {}",
            s.index,
            truncate(&s.slug, 24),
            s.layer.slug(),
            s.files.len(),
            churn,
            status
        );
        for f in s.files.iter().take(6) {
            println!("       - {f}");
        }
        if s.files.len() > 6 {
            println!("       - ... (+{} more)", s.files.len() - 6);
        }
    }

    let short_tree = &out.report.target_tree_sha[..out.report.target_tree_sha.len().min(12)];
    println!();
    println!(
        "  [ok] Lossless proof verified: tree(Slice_{}) == tree({}) ({short_tree})",
        out.report.slices.len(),
        out.range.target_label
    );

    if let Some(emit) = out.emit {
        println!();
        let mode_label = format!("{:?}", emit.mode);
        let prefix = if emit.dry_run { "Dry-run" } else { "Emitted" };
        println!("  {prefix} stack ({mode_label}):");
        for l in &emit.layers {
            let br = l.branch.as_deref().unwrap_or(&l.slug);
            let short_sha = &l.commit_sha[..l.commit_sha.len().min(8)];
            println!(
                "    {:02}. {}  ({})  <- {}",
                l.index, br, short_sha, l.parent_ref
            );
        }
        for w in &emit.warnings {
            println!("  [warn] {w}");
        }
        if !emit.next_steps.is_empty() {
            println!();
            println!("  Next steps:");
            for step in &emit.next_steps {
                println!("    $ {step}");
            }
        }
    }
}

pub fn print_verify_human(out: &VerifyOutput) {
    println!(
        "diffslice verify  base={}  oracles=[{}]",
        out.base,
        out.oracles_used.join(", ")
    );
    if out.baseline_preexisting_errors > 0 {
        println!(
            "  [note] Baseline Diagnostic-Diff mode: top layer has {} pre-existing error(s).",
            out.baseline_preexisting_errors
        );
    }
    println!();
    for l in &out.layers {
        let mark = if l.passed { "PASS" } else { "FAIL" };
        let short = &l.commit_sha[..l.commit_sha.len().min(8)];
        println!(
            "  [{mark}] {} ({short})  new_errors={}  ({} ms)",
            l.rev, l.new_error_count, l.duration_ms
        );
        if let Some(err) = &l.sample_error {
            println!("         {err}");
        }
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}...", &s[..max.saturating_sub(3)])
    }
}
