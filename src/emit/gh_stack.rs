use crate::analysis::graph::DependencyGraph;
use crate::emit::git_stack::emit_git_stack;
use crate::emit::{EmitMode, EmitOptions, EmitResult, forges::PublishPlan};
use crate::error::Result;
use crate::git::{GitRepo, ResolvedRange};
use crate::planner::partition::PlannedSlice;

/// Emit chained local branches and wire them into GitHub's native `gh stack` CLI.
///
/// Safety guards:
/// - Verifies `gh` and `gh stack` prerequisites BEFORE mutating local Git refs (unless `--dry-run`).
/// - Warns if the repo appears to be a fork (`github/gh-stack#46` cross-fork limitation).
/// - Fails with non-zero exit code if `gh stack init` or `gh stack submit` fails.
/// - Never pushes or opens remote PRs unless `--submit` is explicitly passed; defaults `--submit`
///   to Draft PRs (`gh stack submit --auto`) unless `--open` is also set.
pub fn emit_gh_stack(
    repo: &GitRepo,
    range: &ResolvedRange,
    dag: Option<&DependencyGraph>,
    slices: &[PlannedSlice],
    opts: &EmitOptions,
) -> Result<EmitResult> {
    if !opts.dry_run {
        let mut commands = vec![&["stack", "init"][..]];
        if opts.submit {
            commands.push(&["stack", "submit"]);
        }
        super::forges::require_tool(repo, "gh", &commands)?;
    }

    let mut res = emit_git_stack(repo, range, dag, slices, opts, EmitMode::GhStack)?;

    if repo.looks_like_fork() {
        res.warnings.push(
            "Repository appears to be a fork (`origin` != `upstream`). GitHub `gh stack` currently requires same-repo branches (github/gh-stack#46); consider `--emit commits` for cross-fork PRs."
                .to_string(),
        );
    }

    PublishPlan::finish(repo, range, opts, res)
}
