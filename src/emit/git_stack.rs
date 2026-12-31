use crate::emit::{EmitMode, EmitResult, EmittedLayer, build_commit_message, build_stack_markdown};
use crate::error::{DiffSliceError, Result};
use crate::git::{GitRepo, ResolvedRange};
use crate::planner::partition::PlannedSlice;

/// Emit chained local Git branches (`<prefix>/<slug>`) without touching the user's working tree.
pub fn emit_git_stack(
    repo: &GitRepo,
    range: &ResolvedRange,
    slices: &[PlannedSlice],
    prefix: &str,
    dry_run: bool,
    mode: EmitMode,
) -> Result<EmitResult> {
    let clean_prefix = prefix.trim_end_matches('/');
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
        let branch = if clean_prefix.is_empty() {
            slice.slug.clone()
        } else {
            format!("{clean_prefix}/{}", slice.slug)
        };
        let msg = build_commit_message(slice.index, total, &slice.slug, &slice.files);
        let title = msg.lines().next().unwrap_or(&slice.slug).to_string();

        let commit_sha = if dry_run {
            format!("dry-run-{:02}", slice.index)
        } else {
            let c = repo.commit_tree(&tree_sha, &parent_commit, &msg)?;
            repo.update_branch_ref(&branch, &c)?;
            c
        };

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

    let stack_markdown = build_stack_markdown(&range.base_label, &layers);
    let mut next_steps = Vec::new();
    if mode == EmitMode::GlabStack {
        let branch_list: Vec<&str> = layers.iter().filter_map(|l| l.branch.as_deref()).collect();
        if !branch_list.is_empty() {
            next_steps.push(format!("git push -u origin {}", branch_list.join(" ")));
            for l in &layers {
                if let Some(br) = &l.branch {
                    next_steps.push(format!(
                        "glab mr create --source-branch {br} --target-branch {} --title \"{}\"",
                        l.parent_ref, l.title
                    ));
                }
            }
        }
    } else if !layers.is_empty() {
        let branch_list: Vec<&str> = layers.iter().filter_map(|l| l.branch.as_deref()).collect();
        next_steps.push(format!(
            "Inspect stack: git log --oneline --decorate {}..{}",
            range.base_label,
            branch_list.last().copied().unwrap_or("HEAD")
        ));
        next_steps.push(format!(
            "Push stack:    git push -u origin {}",
            branch_list.join(" ")
        ));
    }

    Ok(EmitResult {
        mode,
        dry_run,
        layers,
        stack_markdown,
        warnings: Vec::new(),
        next_steps,
    })
}
