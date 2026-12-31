use std::process::Command;

use crate::emit::git_stack::emit_git_stack;
use crate::emit::{EmitMode, EmitResult};
use crate::error::{DiffSliceError, Result};
use crate::git::{GitRepo, ResolvedRange};
use crate::oracle::executable_exists;
use crate::planner::partition::PlannedSlice;

/// Emit chained local branches and wire them into GitHub's native `gh stack` CLI.
///
/// Safety guards:
/// - Warns if the repo looks like a fork (`github/gh-stack#46` cross-fork limitation).
/// - Never pushes or opens remote PRs unless `--submit` is explicitly passed.
/// - Defaults `--submit` to Draft PRs (`gh stack submit --auto`) unless `--open` is also set.
pub fn emit_gh_stack(
    repo: &GitRepo,
    range: &ResolvedRange,
    slices: &[PlannedSlice],
    prefix: &str,
    dry_run: bool,
    submit: bool,
    open_ready: bool,
) -> Result<EmitResult> {
    let mut res = emit_git_stack(repo, range, slices, prefix, dry_run, EmitMode::GhStack)?;

    if repo.looks_like_fork() {
        res.warnings.push(
            "Repository appears to be a fork (`origin` != `upstream`). GitHub `gh stack` currently requires same-repo branches (github/gh-stack#46); consider `--emit commits` for cross-fork PRs."
                .to_string(),
        );
    }

    let branches: Vec<String> = res.layers.iter().filter_map(|l| l.branch.clone()).collect();

    if dry_run {
        res.next_steps = vec![
            format!("gh stack init {}", branches.join(" ")),
            if open_ready {
                "gh stack submit --auto --open".to_string()
            } else {
                "gh stack submit --auto".to_string()
            },
        ];
        return Ok(res);
    }

    if !executable_exists("gh") {
        res.warnings.push(
            "`gh` CLI was not found on PATH. Local chained branches were created; install GitHub CLI >= 2.90 and `gh extension install github/gh-stack` to register the stack."
                .to_string(),
        );
        res.next_steps = vec![
            format!("gh stack init {}", branches.join(" ")),
            "gh stack submit --auto".to_string(),
        ];
        return Ok(res);
    }

    // Check if `gh stack` subcommand is installed.
    let probe = Command::new("gh")
        .current_dir(&repo.root)
        .args(["stack", "--help"])
        .output();
    let has_gh_stack = probe.map(|o| o.status.success()).unwrap_or(false);
    if !has_gh_stack {
        res.warnings.push(
            "`gh stack` extension is not installed. Local branches were created; run `gh extension install github/gh-stack` then initialize the stack."
                .to_string(),
        );
        res.next_steps = vec![
            "gh extension install github/gh-stack".to_string(),
            format!("gh stack init {}", branches.join(" ")),
        ];
        return Ok(res);
    }

    // Register branches bottom-to-top using `gh stack init <branches...>`.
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
        res.warnings.push(format!(
            "`gh stack init` returned non-zero (local branches are intact): {}",
            stderr.trim()
        ));
        res.next_steps = vec![format!(
            "Fallback: gh stack link --base {} {}",
            range.base_label,
            branches.join(" ")
        )];
        return Ok(res);
    }

    if submit {
        let mut submit_args = vec!["stack", "submit", "--auto"];
        if open_ready {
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
