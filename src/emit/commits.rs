use crate::emit::{EmitMode, EmitResult, EmittedLayer, build_commit_message, build_stack_markdown};
use crate::error::{DiffSliceError, Result};
use crate::git::{GitRepo, ResolvedRange};
use crate::planner::partition::PlannedSlice;

/// Emit a single branch containing one compiling, lossless commit per slice (ideal for external
/// fork PR contributors who cannot use same-repo `gh stack`).
pub fn emit_commits(
    repo: &GitRepo,
    range: &ResolvedRange,
    slices: &[PlannedSlice],
    branch_name: &str,
    dry_run: bool,
) -> Result<EmitResult> {
    let mut parent_commit = range.base_commit.clone();
    let mut parent_label = range.base_label.clone();
    let mut layers = Vec::with_capacity(slices.len());
    let total = slices.len();

    for slice in slices {
        let tree_sha = slice.tree_sha.clone().ok_or_else(|| {
            DiffSliceError::Git(format!(
                "missing synthesized tree SHA for slice {}",
                slice.index
            ))
        })?;
        let msg = build_commit_message(slice.index, total, &slice.slug, &slice.files);
        let title = msg.lines().next().unwrap_or(&slice.slug).to_string();

        let commit_sha = if dry_run {
            format!("dry-run-{:02}", slice.index)
        } else {
            repo.commit_tree(&tree_sha, &parent_commit, &msg)?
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

    if !dry_run && !layers.is_empty() {
        repo.update_branch_ref(branch_name, &parent_commit)?;
    }

    let stack_markdown = build_stack_markdown(&range.base_label, &layers);
    let next_steps = vec![
        format!("git log --oneline {}..{branch_name}", range.base_label),
        format!("git push -u origin {branch_name}"),
    ];

    Ok(EmitResult {
        mode: EmitMode::Commits,
        dry_run,
        layers,
        stack_markdown,
        warnings: Vec::new(),
        next_steps,
    })
}
