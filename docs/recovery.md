# Recovery after a review fix

Run `diffslice recover` before making another write. It inspects your Git status, detached HEAD, conflicts, managed tips and the last operation's undo preconditions without changing refs. It cannot restore uncommitted edits you discarded. For automation use `diffslice --json recover`.

## Returning from absorb

Start with a clean checkout. Write down your original branch using `git branch --show-current` and the current commit using `git rev-parse HEAD`. The walkthrough below assumes you started on `feature/invoice`, detached at the top of the stack and have already run `absorb`.

```sh
git status --short
git diff
git diff --cached slice/invoice/03-api
diffslice stack dashboard --prefix slice/invoice
```

Use the actual top branch. The second diff compares the index with the updated tip. It omits unstaged and untracked files.

- **Both diffs empty, no untracked files, and no independent detached commits** — switch to the updated tip with `git switch slice/invoice/03-api`. Confirm `git status --short` is empty. Then use `git switch feature/invoice`. Stop if either switch refuses. Do not force it.
- **Unexpected differences or detached commits** — keep the checkout intact. Protect the detached commit with `git switch -c rescue/invoice` using an unused name. A branch alone does not save uncommitted edits. Review each path, explicitly stage only the changes you intend to preserve and make a local rescue commit. Preserve untracked work separately before leaving.
- **Unmerged entries** — inspect `git status` for an ongoing Git operation. Resolve it using that operation's instructions before resuming DiffSlice.

## Inspecting a failed operation

| Symptom | First safe check |
| --- | --- |
| A managed tip moved | Compare `diffslice stack status` with `git log --oneline --decorate -10`. Preserve independent commits. |
| Branch is checked out | Use `git worktree list` to locate the checkout. Inspect and preserve local edits there first. |
| Provider failed after local creation | Run the [dashboard](first-stack.md#check-against-github) before any retry. |
| Base changed | Preview `diffslice restack --prefix slice/invoice --onto main --dry-run`. |
| Unexpected local branch changes | Check `diffslice stack history`, then `diffslice undo --dry-run`. |

Undo targets the last local transaction across stacks. Review every affected branch before using `diffslice undo`. Coordinate remote corrections separately. If a saved snapshot is unavailable, rebuild the plan from the original source and compare its target before writing.
