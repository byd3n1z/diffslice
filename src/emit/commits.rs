use crate::analysis::graph::DependencyGraph;
use crate::emit::narrative::build_rich_commit_message;
use crate::emit::{
    EmitMode, EmitOptions, EmitResult, EmittedLayer, build_stack_markdown, prepare_ref_updates,
    shell_quote,
};
use crate::error::{DiffSliceError, Result};
use crate::git::{GitRepo, ResolvedRange};
use crate::planner::partition::PlannedSlice;

/// Emit a single branch containing one compiling, lossless commit per slice (ideal for external
/// fork PR contributors who cannot use same-repo `gh stack`).
pub fn emit_commits(
    repo: &GitRepo,
    range: &ResolvedRange,
    dag: Option<&DependencyGraph>,
    slices: &[PlannedSlice],
    branch_name: &str,
    opts: &EmitOptions,
) -> Result<EmitResult> {
    emit_commits_mode(
        repo,
        range,
        dag,
        slices,
        branch_name,
        opts,
        EmitMode::Commits,
    )
}

pub fn emit_commits_mode(
    repo: &GitRepo,
    range: &ResolvedRange,
    dag: Option<&DependencyGraph>,
    slices: &[PlannedSlice],
    branch_name: &str,
    opts: &EmitOptions,
    mode: EmitMode,
) -> Result<EmitResult> {
    let mut parent_commit = range.base_commit.clone();
    let mut parent_label = range.base_label.clone();
    let mut layers = Vec::with_capacity(slices.len());

    let Some(last) = slices.last() else {
        return Err(DiffSliceError::Git("cannot apply an empty stack".into()));
    };
    let target = [(
        branch_name.to_string(),
        format!("dry-run-{:02}", last.index),
    )];
    let original = crate::stack::prepare(repo, branch_name, mode, &range.base_commit)?;
    let (mut updates, _, warnings) = prepare_ref_updates(repo, &target, None, opts.force, false)?;

    for (slice_idx, slice) in slices.iter().enumerate() {
        let tree_sha = slice.tree_sha.clone().ok_or_else(|| {
            DiffSliceError::Git(format!(
                "missing synthesized tree SHA for slice {}",
                slice.index
            ))
        })?;
        let msg = build_rich_commit_message(repo, dag, slices, slice_idx, &range.base_label, opts);
        let title = msg.lines().next().unwrap_or(&slice.slug).to_string();

        let commit_sha = if opts.dry_run {
            format!("dry-run-{:02}", slice.index)
        } else {
            repo.commit_tree(&tree_sha, &parent_commit, &msg, opts.gpg_sign)?
        };

        layers.push(EmittedLayer {
            index: slice.index,
            slug: slice.slug.clone(),
            branch: Some(branch_name.to_string()),
            commit_sha: commit_sha.clone(),
            tree_sha,
            parent_ref: parent_label.clone(),
            title,
        });

        parent_commit = commit_sha.clone();
        parent_label = commit_sha[..commit_sha.len().min(8)].to_string();
    }

    updates[0].new_sha = Some(parent_commit);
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
    let next_steps = vec![
        format!(
            "git log --oneline {}..{}",
            shell_quote(&range.base_label),
            shell_quote(branch_name)
        ),
        format!("git push -u origin {}", shell_quote(branch_name)),
    ];

    Ok(EmitResult {
        ref_plan,
        mode,
        publication: None,
        dry_run: opts.dry_run,
        layers,
        stack_markdown,
        warnings,
        next_steps,
        pruned_branches: Vec::new(),
    })
}
