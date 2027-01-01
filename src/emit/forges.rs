use std::process::Command;

use crate::analysis::graph::DependencyGraph;
use crate::emit::commits::emit_commits;
use crate::emit::git_stack::emit_git_stack;
use crate::emit::{EmitMode, EmitOptions, EmitResult, shell_quote, strip_remote_prefix};
use crate::error::{DiffSliceError, Result};
use crate::git::{GitRepo, ResolvedRange};
use crate::oracle::executable_exists;
use crate::planner::partition::PlannedSlice;

/// Emit chained local branches and register parent-child tracking metadata with Graphite (`gt`),
/// optionally submitting Draft PRs via `gt submit --draft --no-interactive`.
pub fn emit_graphite(
    repo: &GitRepo,
    range: &ResolvedRange,
    dag: Option<&DependencyGraph>,
    slices: &[PlannedSlice],
    opts: &EmitOptions,
) -> Result<EmitResult> {
    if !opts.dry_run && !executable_exists("gt") {
        return Err(DiffSliceError::Environment(
            "`gt` (Graphite CLI) was not found on PATH. Install Graphite CLI or use `--emit git-stack`."
                .to_string(),
        ));
    }

    let mut res = emit_git_stack(repo, range, dag, slices, opts, EmitMode::Graphite)?;
    let clean_base = strip_remote_prefix(&range.base_label);

    if opts.dry_run {
        let mut cmds = Vec::new();
        for layer in &res.layers {
            if let Some(br) = &layer.branch {
                let parent = if layer.index == 1 {
                    clean_base.as_str()
                } else {
                    layer.parent_ref.as_str()
                };
                cmds.push(format!(
                    "gt track --branch {} --parent {} --no-interactive",
                    shell_quote(br),
                    shell_quote(parent)
                ));
            }
        }
        cmds.push(if opts.open_ready {
            "gt submit --stack --publish --no-interactive".to_string()
        } else {
            "gt submit --stack --draft --no-interactive".to_string()
        });
        res.next_steps = cmds;
        return Ok(res);
    }

    for layer in &res.layers {
        let Some(br) = &layer.branch else {
            continue;
        };
        let parent = if layer.index == 1 {
            clean_base.as_str()
        } else {
            layer.parent_ref.as_str()
        };
        let out = Command::new("gt")
            .current_dir(&repo.root)
            .args([
                "track",
                "--branch",
                br.as_str(),
                "--parent",
                parent,
                "--no-interactive",
            ])
            .output()
            .map_err(|e| {
                DiffSliceError::Environment(format!("failed to invoke `gt track`: {e}"))
            })?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(DiffSliceError::Environment(format!(
                "`gt track` failed for branch `{br}` (local branches were created; run `diffslice undo` to revert): {}",
                stderr.trim()
            )));
        }
    }

    if opts.submit {
        let mut args = vec!["submit", "--stack", "--no-interactive"];
        if opts.open_ready {
            args.push("--publish");
        } else {
            args.push("--draft");
        }
        let sub = Command::new("gt")
            .current_dir(&repo.root)
            .args(&args)
            .output()
            .map_err(|e| {
                DiffSliceError::Environment(format!("failed to invoke `gt submit`: {e}"))
            })?;
        if !sub.status.success() {
            let stderr = String::from_utf8_lossy(&sub.stderr);
            return Err(DiffSliceError::Environment(format!(
                "`gt submit` failed: {}",
                stderr.trim()
            )));
        }
        res.next_steps = vec!["gt log short".to_string()];
    } else {
        res.next_steps = vec![
            "gt log short".to_string(),
            "gt submit --stack --draft --no-interactive".to_string(),
        ];
    }

    Ok(res)
}

/// Emit stacked commits as Git refs and synchronize them into a colocated Jujutsu (`jj`)
/// repository via `jj git import` without disturbing `@` (Jujutsu's working-copy revision).
pub fn emit_jj(
    repo: &GitRepo,
    range: &ResolvedRange,
    dag: Option<&DependencyGraph>,
    slices: &[PlannedSlice],
    opts: &EmitOptions,
) -> Result<EmitResult> {
    if !opts.dry_run && !executable_exists("jj") {
        return Err(DiffSliceError::Environment(
            "`jj` (Jujutsu CLI) was not found on PATH. Install Jujutsu or use `--emit git-stack`."
                .to_string(),
        ));
    }
    if !repo.root.join(".jj").is_dir() && !opts.dry_run {
        return Err(DiffSliceError::Environment(
            "no `.jj/` directory found at repository root; initialize a colocated Jujutsu repo (`jj git init --colocate`) or use `--emit git-stack`."
                .to_string(),
        ));
    }

    let mut res = emit_git_stack(repo, range, dag, slices, opts, EmitMode::Jj)?;
    if opts.dry_run {
        res.next_steps = vec![
            "jj git import".to_string(),
            "jj log -r 'bookmarks()'".to_string(),
        ];
        return Ok(res);
    }

    let import_out = Command::new("jj")
        .current_dir(&repo.root)
        .args(["git", "import"])
        .output()
        .map_err(|e| {
            DiffSliceError::Environment(format!("failed to invoke `jj git import`: {e}"))
        })?;
    if !import_out.status.success() {
        let stderr = String::from_utf8_lossy(&import_out.stderr);
        res.warnings.push(format!(
            "`jj git import` returned warning/error: {}",
            stderr.trim()
        ));
    }

    let bookmarks: Vec<String> = res
        .layers
        .iter()
        .filter_map(|l| l.branch.as_deref().map(shell_quote))
        .collect();
    res.next_steps = vec![
        "jj log -r 'bookmarks()'".to_string(),
        format!("jj git push --bookmark {}", bookmarks.join(" --bookmark ")),
    ];
    Ok(res)
}

/// Emit a linear Gerrit patchset chain on a single branch where every commit receives a
/// deterministic, idempotent `Change-Id: I<40-hex>` trailer derived from
/// `(base_commit, slice.index, slice.slug)`, ready for `git push origin <branch>:refs/for/<base>`.
pub fn emit_gerrit(
    repo: &GitRepo,
    range: &ResolvedRange,
    dag: Option<&DependencyGraph>,
    slices: &[PlannedSlice],
    branch_name: &str,
    opts: &EmitOptions,
) -> Result<EmitResult> {
    let mut gerrit_slices = slices.to_vec();
    for sl in &mut gerrit_slices {
        let change_id = deterministic_gerrit_change_id(&range.base_commit, sl.index, &sl.slug);
        let trailer = format!("Change-Id: {change_id}");
        if let Some(ref mut body) = sl.custom_body {
            if !body.contains("Change-Id:") {
                body.push_str(&format!("\n\n{trailer}"));
            }
        } else {
            // Let `build_rich_commit_message` generate the rich body while appending Change-Id
            // cleanly via per-slice message post-processing below if needed; here we pass a custom
            // body built from `build_rich_commit_message` with `Change-Id` injected!
            let base_msg = crate::emit::narrative::build_rich_commit_message(
                repo,
                dag,
                slices,
                sl.index.saturating_sub(1),
                &range.base_label,
                opts,
            );
            let mut lines = base_msg.lines();
            let first_title = lines.next().unwrap_or(&sl.slug).to_string();
            let rest = lines.collect::<Vec<_>>().join("\n").trim().to_string();
            sl.custom_title = Some(first_title);
            sl.custom_body = Some(if rest.is_empty() {
                trailer
            } else {
                format!("{rest}\n\n{trailer}")
            });
        }
    }

    // Avoid duplicating signoff/trailers since `build_rich_commit_message` already included them.
    let mut gerrit_opts = opts.clone();
    gerrit_opts.signoff = false;
    gerrit_opts.trailers.clear();
    gerrit_opts.title_prefix = None;

    let mut res = emit_commits(repo, range, dag, &gerrit_slices, branch_name, &gerrit_opts)?;
    res.mode = EmitMode::Gerrit;

    let clean_base = strip_remote_prefix(&range.base_label);
    let push_spec = format!("{branch_name}:refs/for/{clean_base}");

    if opts.submit && !opts.dry_run {
        repo.git_stdout_text(&["push", "origin", &push_spec])?;
        res.next_steps = vec![format!("Pushed Gerrit relation chain via `{push_spec}`")];
    } else {
        res.next_steps = vec![
            format!(
                "git log --format='%h %s%n%(trailers:key=Change-Id,valueonly)' {}..{}",
                shell_quote(&range.base_label),
                shell_quote(branch_name)
            ),
            format!("git push origin {}", shell_quote(&push_spec)),
        ];
    }
    Ok(res)
}

/// Emit chained local branches for Bitbucket Cloud/Server with ready-to-run push and PR creation
/// commands targeting each parent layer branch.
pub fn emit_bitbucket(
    repo: &GitRepo,
    range: &ResolvedRange,
    dag: Option<&DependencyGraph>,
    slices: &[PlannedSlice],
    opts: &EmitOptions,
) -> Result<EmitResult> {
    let mut res = emit_git_stack(repo, range, dag, slices, opts, EmitMode::Bitbucket)?;
    let clean_base = strip_remote_prefix(&range.base_label);
    let quoted_branches: Vec<String> = res
        .layers
        .iter()
        .filter_map(|l| l.branch.as_deref().map(shell_quote))
        .collect();

    let mut cmds = Vec::new();
    if !quoted_branches.is_empty() {
        cmds.push(format!("git push -u origin {}", quoted_branches.join(" ")));
        for layer in &res.layers {
            if let Some(br) = &layer.branch {
                let target = if layer.index == 1 {
                    clean_base.as_str()
                } else {
                    layer.parent_ref.as_str()
                };
                cmds.push(format!(
                    "bkt pr create --source {} --destination {} --title {}",
                    shell_quote(br),
                    shell_quote(target),
                    shell_quote(&layer.title)
                ));
            }
        }
    }
    res.next_steps = cmds;
    Ok(res)
}

/// Compute a deterministic, Gerrit-compliant `I<40-hex>` Change-Id from stable stack identity.
pub fn deterministic_gerrit_change_id(base_commit: &str, slice_index: usize, slug: &str) -> String {
    let seed = format!("diffslice-gerrit-v1:{base_commit}:{slice_index}:{slug}");
    let mut state = [
        0x6a09e667f3bcc908u64,
        0xbb67ae8584caa73bu64,
        0x3c6ef372fe94f82bu64,
    ];
    for (idx, &b) in seed.as_bytes().iter().enumerate() {
        let lane = idx % 3;
        state[lane] ^= u64::from(b).wrapping_mul(0x9e3779b97f4a7c15);
        state[lane] = state[lane].rotate_left(13).wrapping_mul(0x100000001b3);
        state[(lane + 1) % 3] = state[(lane + 1) % 3].wrapping_add(state[lane]);
    }
    let hex = format!("{:016x}{:016x}{:016x}", state[0], state[1], state[2]);
    format!("I{}", &hex[..40])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gerrit_change_id_is_41_chars_hex_and_deterministic() {
        let a = deterministic_gerrit_change_id("abc123", 1, "01-types");
        let b = deterministic_gerrit_change_id("abc123", 1, "01-types");
        let c = deterministic_gerrit_change_id("abc123", 2, "02-core");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 41);
        assert!(a.starts_with('I'));
        assert!(a[1..].chars().all(|ch| ch.is_ascii_hexdigit()));
    }
}
