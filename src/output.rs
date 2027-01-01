use serde::{Deserialize, Serialize};

use crate::emit::restack::RestackResult;
use crate::emit::{CleanResult, EmitResult, UndoResult};
use crate::git::ResolvedRange;
use crate::planner::absorb::AbsorbResult;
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

/// Self-contained editable plan file written by `plan --save-plan` and consumed by `apply --from-plan`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedPlan {
    #[serde(default)]
    pub plan_id: String,
    #[serde(default)]
    pub analysis: Option<crate::engine::PlanIdentity>,
    #[serde(default)]
    pub explanation: Option<crate::explain::ExplainReport>,
    pub schema_version: u32,
    pub range: ResolvedRange,
    pub total_files: usize,
    pub total_units: usize,
    pub graph_edges: usize,
    pub report: ConvergenceReport,
}

#[derive(Debug, Serialize)]
pub struct VerifyLayerStatus {
    pub rev: String,
    pub commit_sha: String,
    pub ancestry_ok: bool,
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
    pub strict: bool,
    pub all_passed: bool,
    pub layers: Vec<VerifyLayerStatus>,
}

pub fn print_plan_human(out: &PlanOutput<'_>, print_stack_md: bool) {
    println!(
        "diffslice  {}..{}  ({} files, {} units, {} dependency edges)",
        out.range.base_label,
        out.range.target_label,
        out.total_files,
        out.total_units,
        out.graph_edges
    );

    if !out.range.excluded_paths.is_empty() {
        println!(
            "  filtered target {} → {} (excluded: {})",
            out.range.raw_target_tree,
            out.range.target_tree,
            out.range.excluded_paths.join(", ")
        );
    }
    if let Some(warn) = &out.range.dirty_warning {
        println!("  [warn] {warn}");
    }

    if !out.range.untracked_included.is_empty() {
        println!(
            "  [warn] {} untracked file(s) included in working-tree snapshot: {}",
            out.range.untracked_included.len(),
            out.range
                .untracked_included
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    if !out.report.oracles_used.is_empty() {
        let cache_note = if out.report.oracle_cache_hits > 0 {
            format!(", {} cache hit(s)", out.report.oracle_cache_hits)
        } else {
            String::new()
        };
        println!(
            "  oracles: {} ({} run(s){cache_note}, {} ms)",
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
    println!("  #  SLICE                    LAYER       FILES  CHURN       RISK    STATUS");
    println!("  ------------------------------------------------------------------------------");
    for s in &out.report.slices {
        let churn = format!("+{}/-{}", s.added_lines, s.removed_lines);
        let status = out
            .report
            .evidence
            .iter()
            .find(|e| e.index == s.index)
            .map(|e| e.result.to_ascii_uppercase())
            .unwrap_or("STATIC".into());
        let risk = s.risk.as_ref().map(|r| r.level.label()).unwrap_or("low");
        println!(
            "  {:<2} {:<24} {:<11} {:<6} {:<11} {:<7} {}",
            s.index,
            truncate(&s.slug, 24),
            s.layer.slug(),
            s.files.len(),
            churn,
            risk,
            status
        );
        if !s.owners.is_empty() {
            println!("       owners: {}", s.owners.join(", "));
        }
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
                "    {:02}. {}  ({})  <- {}   \"{}\"",
                l.index, br, short_sha, l.parent_ref, l.title
            );
        }
        if !emit.pruned_branches.is_empty() {
            println!("  [pruned] {}", emit.pruned_branches.join(", "));
        }
        for w in &emit.warnings {
            println!("  [warn] {w}");
        }
        if print_stack_md {
            println!();
            println!("{}", emit.stack_markdown);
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
        let anc = if l.ancestry_ok {
            "ancestry=ok"
        } else {
            "ancestry=BROKEN"
        };
        let short = &l.commit_sha[..l.commit_sha.len().min(8)];
        println!(
            "  [{mark}] {} ({short})  {anc}  new_errors={}  ({} ms)",
            l.rev, l.new_error_count, l.duration_ms
        );
        if let Some(err) = &l.sample_error {
            println!("         {err}");
        }
    }
}

pub fn print_undo_human(res: &UndoResult) {
    println!(
        "diffslice undo ({})",
        if res.dry_run { "preview" } else { "complete" }
    );
    for r in &res.reverted_refs {
        println!("  [reverted] {r}");
    }
    for d in &res.deleted_refs {
        println!("  [deleted]  {d}");
    }
}

pub fn print_clean_human(res: &CleanResult) {
    let mode = if res.dry_run { "dry-run" } else { "complete" };
    println!(
        "diffslice clean ({mode})  prefix=`{}/*`  merged_only={}",
        res.prefix, res.merged_only
    );
    for b in &res.unmanaged {
        println!("  [unmanaged] {b}");
    }
    if res.unmanaged.is_empty()
        && res.deleted_branches.is_empty()
        && res.skipped_checked_out.is_empty()
        && res.kept_unmerged.is_empty()
    {
        println!("  (no branches matched prefix)");
        return;
    }
    let del_tag = if res.dry_run {
        "would-delete"
    } else {
        "deleted"
    };
    for b in &res.deleted_branches {
        println!("  [{del_tag}] {b}");
    }
    for b in &res.skipped_checked_out {
        println!("  [skipped-checked-out] {b}");
    }
    for b in &res.kept_unmerged {
        println!("  [kept-unmerged] {b}");
    }
}

pub fn print_restack_human(res: &RestackResult) {
    let mode = if res.dry_run { "dry-run" } else { "complete" };
    let short_base = &res.base_commit[..res.base_commit.len().min(8)];
    println!(
        "diffslice restack ({mode})  onto={short_base}  verified={}  signing_requested={}",
        res.verified, res.signing_requested
    );
    for l in &res.layers {
        let old_s = &l.old_commit[..l.old_commit.len().min(8)];
        let new_s = &l.new_commit[..l.new_commit.len().min(8)];
        println!(
            "  {:02}. {}  {} -> {}  [{}]",
            l.index, l.branch, old_s, new_s, l.status
        );
    }
}

pub fn print_absorb_human(res: &AbsorbResult) {
    let mode = if res.dry_run { "dry-run" } else { "complete" };
    println!(
        "diffslice absorb ({mode})  routed={} hunk(s)  verified={}  lossless={}  signing_requested={}",
        res.assignments.len(),
        res.verified,
        res.lossless_verified,
        res.signing_requested
    );
    for a in &res.assignments {
        println!(
            "  [route] {}#{} -> #{} `{}` ({})",
            a.path, a.hunk_index, a.target_layer_index, a.target_branch, a.reason
        );
    }
    println!();
    for l in &res.layers {
        let old_s = &l.old_commit[..l.old_commit.len().min(8)];
        let new_s = &l.new_commit[..l.new_commit.len().min(8)];
        println!(
            "  {:02}. {}  {} -> {}  [{}]",
            l.index, l.branch, old_s, new_s, l.status
        );
    }
}

/// UTF-8 safe string truncation by Unicode scalar count (never panics on multi-byte characters).
fn truncate(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else if max_chars <= 3 {
        s.chars().take(max_chars).collect()
    } else {
        let head: String = s.chars().take(max_chars - 3).collect();
        format!("{head}...")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_handles_multibyte_utf8_safely() {
        let s = "çğışöü-çğışöü-uzun-dal-adı-test";
        let t = truncate(s, 12);
        assert_eq!(t.chars().count(), 12);
        assert!(t.ends_with("..."));
    }
}
