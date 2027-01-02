# DiffSlice roadmap

## 0.6 · First review

- [x] Try an isolated example with Git alone and explore an offline HTML report.
- [x] Create configuration interactively or in automation without replacing files.
- [x] Carry the chosen input through planning, review and application.
- [x] Compare the local stack with GitHub PRs and link related open PRs in the Action.
- [x] Explain the state left after a review edit and preview local recovery.

## Future work

These are proposals. Each needs evidence from real review workflows before release.

- **Visual editing** — compare alternative grouping strategies side by side and inspect source hunks on demand.
- **Provider synchronization** — preview changes after a lower PR merges, detect head drift and require explicit confirmation before any remote update.
- **Broader distribution** — maintain package manager listings and validate installation and rollback on clean machines.
- **Editor integration** — expose the same review and confirmation model in an editor.
- **Stable interfaces** — document compatibility guarantees for saved plans, configuration, CLI output and automation.

[Suggest a workflow](https://github.com/byd3n1z/diffslice/issues/new/choose) · [First stack guide](docs/first-stack.md)
