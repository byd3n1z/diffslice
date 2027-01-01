use std::process::Command;

use crate::analysis::graph::DependencyGraph;
use crate::emit::git_stack::emit_git_stack;
use crate::emit::{EmitMode, EmitOptions, EmitResult, shell_quote, strip_remote_prefix};
use crate::error::{DiffSliceError, Result};
use crate::git::{GitRepo, ResolvedRange};
use crate::oracle::executable_exists;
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
        if !executable_exists("gh") {
            return Err(DiffSliceError::Environment(
                "`gh` CLI was not found on PATH. Install GitHub CLI >= 2.90 and `gh extension install github/gh-stack`, or use `--emit git-stack`."
                    .to_string(),
            ));
        }
        let probe = Command::new("gh")
            .current_dir(&repo.root)
            .args(["stack", "--help"])
            .output();
        let has_gh_stack = probe.map(|o| o.status.success()).unwrap_or(false);
        if !has_gh_stack {
            return Err(DiffSliceError::Environment(
                "`gh stack` extension is not installed. Run `gh extension install github/gh-stack` first, or use `--emit git-stack`."
                    .to_string(),
            ));
        }
    }

    let mut res = emit_git_stack(repo, range, dag, slices, opts, EmitMode::GhStack)?;

    if repo.looks_like_fork() {
        res.warnings.push(
            "Repository appears to be a fork (`origin` != `upstream`). GitHub `gh stack` currently requires same-repo branches (github/gh-stack#46); consider `--emit commits` for cross-fork PRs."
                .to_string(),
        );
    }

    let branches: Vec<String> = res.layers.iter().filter_map(|l| l.branch.clone()).collect();
    let quoted_branches: Vec<String> = branches.iter().map(|b| shell_quote(b)).collect();
    let clean_base = strip_remote_prefix(&range.base_label);

    if opts.dry_run {
        res.next_steps = vec![
            format!("gh stack init {}", quoted_branches.join(" ")),
            format!(
                "gh stack link --base {} {}",
                shell_quote(&clean_base),
                quoted_branches.join(" ")
            ),
            if opts.open_ready {
                "gh stack submit --auto --open".to_string()
            } else {
                "gh stack submit --auto".to_string()
            },
        ];
        return Ok(res);
    }

    let mut init_args = vec!["stack", "init"];
    for b in &branches {
        init_args.push(b.as_str());
    }
    let init_out = Command::new("gh")
        .current_dir(&repo.root)
        .args(&init_args)
        .output()
        .map_err(|e| {
            DiffSliceError::Environment(format!("failed to invoke `gh stack init`: {e}"))
        })?;

    if !init_out.status.success() {
        let stderr = String::from_utf8_lossy(&init_out.stderr);
        return Err(DiffSliceError::Environment(format!(
            "`gh stack init` failed (local branches were created; run `diffslice undo` to revert or link manually with `gh stack link --base {} {}`): {}",
            shell_quote(&clean_base),
            quoted_branches.join(" "),
            stderr.trim()
        )));
    }

    if opts.submit {
        let mut submit_args = vec!["stack", "submit", "--auto"];
        if opts.open_ready {
            submit_args.push("--open");
        }
        let sub_out = Command::new("gh")
            .current_dir(&repo.root)
            .args(&submit_args)
            .output()
            .map_err(|e| {
                DiffSliceError::Environment(format!("failed to invoke `gh stack submit`: {e}"))
            })?;
        if !sub_out.status.success() {
            let stderr = String::from_utf8_lossy(&sub_out.stderr);
            return Err(DiffSliceError::Environment(format!(
                "`gh stack submit` failed: {}",
                stderr.trim()
            )));
        }
        res.next_steps = vec!["gh stack view".to_string()];
    } else {
        res.next_steps = vec![
            "gh stack view".to_string(),
            "gh stack submit --auto   # pushes stack as Draft PRs (add --open to mark ready)"
                .to_string(),
        ];
    }

    Ok(res)
}
