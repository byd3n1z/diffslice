use std::process::Command;

use crate::analysis::graph::DependencyGraph;
use crate::emit::git_stack::emit_git_stack;
use crate::emit::{EmitMode, EmitOptions, EmitResult, shell_quote, strip_remote_prefix};
use crate::error::{DiffSliceError, Result};
use crate::git::{GitRepo, ResolvedRange};
use crate::oracle::executable_exists;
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
    if opts.submit && !opts.dry_run && !executable_exists("glab") {
        return Err(DiffSliceError::Environment(
            "`glab` CLI was not found on PATH. Install GitLab CLI (`glab`) or omit `--submit`."
                .to_string(),
        ));
    }

    let mut res = emit_git_stack(repo, range, dag, slices, opts, EmitMode::GlabStack)?;
    let clean_base = strip_remote_prefix(&range.base_label);
    let branches: Vec<String> = res.layers.iter().filter_map(|l| l.branch.clone()).collect();
    let quoted_branches: Vec<String> = branches.iter().map(|b| shell_quote(b)).collect();

    if clean_base.contains('~') || clean_base.contains('^') || clean_base == "HEAD" {
        res.warnings.push(format!(
            "Base ref `{}` is not a branch name; set `--target-branch` explicitly when opening GitLab MRs.",
            range.base_label
        ));
    }

    if opts.submit && !opts.dry_run {
        // 1. Push all stack branches first.
        let mut push_args = vec!["push", "-u", "origin"];
        for b in &branches {
            push_args.push(b.as_str());
        }
        repo.git_stdout_text(&push_args)?;

        // 2. Open stacked MRs bottom-to-top via `glab mr create --yes`.
        for layer in &res.layers {
            let Some(br) = &layer.branch else {
                continue;
            };
            let target = if layer.index == 1 {
                clean_base.clone()
            } else {
                layer.parent_ref.clone()
            };
            let mut args = vec![
                "mr",
                "create",
                "--yes",
                "--source-branch",
                br.as_str(),
                "--target-branch",
                target.as_str(),
                "--title",
                layer.title.as_str(),
                "--description",
                res.stack_markdown.as_str(),
            ];
            if !opts.open_ready {
                args.push("--draft");
            }
            let out = Command::new("glab")
                .current_dir(&repo.root)
                .args(&args)
                .output()
                .map_err(|e| {
                    DiffSliceError::Environment(format!("failed to invoke `glab mr create`: {e}"))
                })?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Err(DiffSliceError::Environment(format!(
                    "`glab mr create` failed for branch `{br}`: {}",
                    stderr.trim()
                )));
            }
        }
        res.next_steps = vec!["glab mr list --author=@me".to_string()];
    } else {
        let mut cmds = Vec::new();
        if !quoted_branches.is_empty() {
            cmds.push(format!("git push -u origin {}", quoted_branches.join(" ")));
            for layer in &res.layers {
                if let Some(br) = &layer.branch {
                    let target = if layer.index == 1 {
                        clean_base.clone()
                    } else {
                        layer.parent_ref.clone()
                    };
                    let draft_flag = if opts.open_ready { "" } else { " --draft" };
                    cmds.push(format!(
                        "glab mr create --yes{draft_flag} --source-branch {} --target-branch {} --title {}",
                        shell_quote(br),
                        shell_quote(&target),
                        shell_quote(&layer.title)
                    ));
                }
            }
        }
        res.next_steps = cmds;
    }

    Ok(res)
}
