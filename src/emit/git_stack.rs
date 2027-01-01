use crate::analysis::graph::DependencyGraph;
use crate::emit::narrative::build_rich_commit_message;
use crate::emit::{
    EmitMode, EmitOptions, EmitResult, EmittedLayer, build_stack_markdown, prepare_ref_updates,
    shell_quote,
};
use crate::error::{DiffSliceError, Result};
use crate::git::{GitRepo, ResolvedRange};
use crate::planner::partition::PlannedSlice;

/// Emit chained local Git branches (`<prefix>/<slug>`) atomically without touching the user's
/// working tree, enforcing branch-collision and checked-out worktree safety guards.
pub fn emit_git_stack(
    repo: &GitRepo,
    range: &ResolvedRange,
    dag: Option<&DependencyGraph>,
    slices: &[PlannedSlice],
    opts: &EmitOptions,
    mode: EmitMode,
) -> Result<EmitResult> {
    let clean_prefix = opts.prefix.trim_end_matches('/');
    let mut parent_commit = range.base_commit.clone();
    let mut parent_label = range.base_label.clone();
    let mut layers = Vec::with_capacity(slices.len());
    if slices.is_empty() {
        return Err(DiffSliceError::Git("cannot apply an empty stack".into()));
    }
    let targets: Vec<_> = slices
        .iter()
        .map(|s| {
            (
                format!("{clean_prefix}/{}", s.slug),
                format!("dry-run-{:02}", s.index),
            )
        })
        .collect();
    let original = crate::stack::prepare(repo, clean_prefix, mode, &range.base_commit)?;
    let (mut updates, pruned_branches, warnings) = prepare_ref_updates(
        repo,
        &targets,
        Some(clean_prefix),
        opts.force,
        opts.prune_prefix,
    )?;

    for (slice_idx, slice) in slices.iter().enumerate() {
        let tree_sha = slice.tree_sha.clone().ok_or_else(|| {
            DiffSliceError::Git(format!(
                "missing synthesized tree SHA for slice {}",
                slice.index
            ))
        })?;
        let branch = targets[slice_idx].0.clone();
        let msg = build_rich_commit_message(repo, dag, slices, slice_idx, &range.base_label, opts);
        let title = msg.lines().next().unwrap_or(&slice.slug).to_string();

        let commit_sha = if opts.dry_run {
            format!("dry-run-{:02}", slice.index)
        } else {
            repo.commit_tree(&tree_sha, &parent_commit, &msg, opts.gpg_sign)?
        };

        updates[slice_idx].new_sha = Some(commit_sha.clone());
        layers.push(EmittedLayer {
            index: slice.index,
            slug: slice.slug.clone(),
            branch: Some(branch.clone()),
            commit_sha: commit_sha.clone(),
            tree_sha,
            parent_ref: parent_label.clone(),
            title,
        });

        parent_commit = commit_sha;
        parent_label = branch;
    }

    let ref_plan = super::RefPlan::from_updates(&updates, opts.dry_run)?;
    crate::stack::apply(
        repo,
        &original,
        mode,
        &range.base_commit,
        &layers,
        &updates,
        opts.dry_run,
    )?;

    let stack_markdown = build_stack_markdown(&range.base_label, &layers);
    let mut next_steps = Vec::new();
    if !layers.is_empty() {
        let branch_list: Vec<String> = layers
            .iter()
            .filter_map(|l| l.branch.as_deref().map(shell_quote))
            .collect();
        next_steps.push(format!(
            "git log --oneline --decorate {}..{}",
            shell_quote(&range.base_label),
            branch_list.last().map(String::as_str).unwrap_or("HEAD")
        ));
        next_steps.push(format!("git push -u origin {}", branch_list.join(" ")));
    }

    Ok(EmitResult {
        ref_plan,
        mode,
        publication: None,
        dry_run: opts.dry_run,
        layers,
        stack_markdown,
        warnings,
        next_steps,
        pruned_branches,
    })
}
