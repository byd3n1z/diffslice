use crate::analysis::graph::DependencyGraph;
use crate::emit::git_stack::emit_git_stack;
use crate::emit::{EmitMode, EmitOptions, EmitResult, forges::PublishPlan, strip_remote_prefix};
use crate::error::{DiffSliceError, Result};
use crate::git::{GitRepo, ResolvedRange};
use crate::planner::partition::PlannedSlice;

/// Emit chained local branches for GitLab and optionally submit stacked Merge Requests via `glab`
/// (defaulting to Draft MRs with `--yes` and embedded stack navigation table).
pub fn emit_glab_stack(
    repo: &GitRepo,
    range: &ResolvedRange,
    dag: Option<&DependencyGraph>,
    slices: &[PlannedSlice],
    opts: &EmitOptions,
) -> Result<EmitResult> {
    if opts.submit && !opts.dry_run {
        super::forges::require_tool(repo, "glab", &[&["mr", "create"]])?;
    }

    let base = strip_remote_prefix(&range.base_label);
    if opts.submit && (base == "HEAD" || base.contains(['~', '^'])) {
        return Err(DiffSliceError::Config(
            "GitLab submissions require a named base branch".into(),
        ));
    }
    let res = emit_git_stack(repo, range, dag, slices, opts, EmitMode::GlabStack)?;
    PublishPlan::finish(repo, range, opts, res)
}
