# Security and local state

Report suspected vulnerabilities privately through GitHub Security Advisories. Include your DiffSlice and Git versions, operating system and a minimal reproduction with sensitive data removed. For pre-release testing report the exact commit and use a disposable repository.

## Trusted execution

DiffSlice's local planner does not call an LLM or upload your source. Toolchains, hooks, Git filters, package managers and custom verification commands are separate programs. A temporary worktree isolates files but does not sandbox an executable. Directory links such as node_modules can expose shared dependencies. Only enable checks or run repository commands for code you trust, using an isolated environment with minimal privileges. Use `plan --no-verify` for static inspection.

A clean result applies to the recorded checks and that particular tree. A byte-exact final tree does not prove intermediate compilation, runtime correctness or safety. An edited or imported plan is input, never authorization. Review the effective target, excluded paths, coverage, destination refs and tool configuration before applying.

## Git state and MCP

- Save work before updating a stack. Inspect `stack status`, use `--dry-run`, and keep backups. `undo` restores recorded local ref updates only. It cannot reverse remote publication, custom commands or arbitrary file edits.
- Check all worktrees before writing. A partial legacy record is not a complete stack. Migrate with an explicit ordered branch list and a preview. Do not run older cleanup or undo commands over a v0.5 stack.
- Keep local `refs/diffslice/` metadata private. Review mirror pushes carefully. A ref that retains an older commit also keeps its contents reachable.
- MCP uses local stdio. Restrict the server to intended repositories. Review each operation and confirm the exact preview. If the source or destination changes, generate a new preview.
- Inspect logs, stack reports and names before sharing. Even a source-free report may reveal private filenames, project structure, email addresses or ownership.

## Pull requests

Use `pull_request`, a read-only checkout with full history and `persist-credentials: false`. Pin the Action to a trusted revision from outside the proposed change. The composite Action uses the PR event's base and head commits, requires both to be available and rejects `pull_request_target`. Forks always use static analysis and the job summary. The Action defaults to `no_verify: true` and `post_comment: false` for all PRs.

Only enable checks on trusted same-repository changes. In particular, do not grant a write token to code that runs untrusted checks. If comments are necessary, run a separate static job with the minimum permission required and the GitHub Actions bot token. Use concurrency keyed by PR number to serialize updates. If a comment cannot be identified, read the job summary instead. Inputs supplied by the workflow must be trusted.

## Distribution

Release installers check each archive against its SHA256SUMS entry and verify the unpacked binary version before replacing the destination. Checksums detect corruption but cannot establish provenance independently of the release source. Download only from a trusted release or a trusted local package directory.
