# Changelog

All notable changes to `diffslice` are documented in this file.

## [0.6.0] – 2027-01-02

- Working-tree snapshots preserve the Git index timestamp so that rapid same-size edits can be detected even when file timestamps coincide.

### First review

- Run `diffslice demo --html invoice.html` with Git alone. Explore the dependencies, relative churn and risk of each slice offline.
- Write a new project configuration with `init`, preview defaults with `init --dry-run` or use `init --yes` in automation.
- Follow separate [planning examples](docs/first-stack.md) for commits, the index and working tree snapshots. Reports identify the selected source.

### Reviewing a stack

- Inspect the local branch chain with `stack dashboard --prefix PREFIX`. Add `--github OWNER/REPO --base main` to compare open PRs, review state, base branches and tips.
- Inspect detached HEAD, local edits, conflicts and undo preconditions with `recover`. It makes no repairs automatically.
- Set the optional `stack_prefix` Action input for links between related open PRs in the same repository. Existing workflows keep their previous permissions.

### Distribution

- The release workflow generates a Scoop manifest for the tested Windows archive. Packaged binaries also run the isolated demo during installation checks.

## [0.5.1] – 2027-01-02

This is the first packaged release of the 0.5 series. See the 0.5.0 notes below for features and upgrade instructions.

- The review demo writes UTF-8 output even when a Windows runner redirects stdout using CP1252.
- Parallel checks use distinct Git worktree names and coordinate registry updates. Failure logs include the underlying Git error and JSON diagnostics.
- CI and release workflows use Node.js 24 versions of the checkout, Python, artifact and release actions.

## [0.5.0] – 2027-01-01 (source tag only)

### Planning and verification

- Saved plans now carry a versioned unit dictionary and a reproducible plan ID. Applying an edited plan reconstructs every prefix, rejects duplicate or missing units, preserves dependency cycles and rechecks the requested order.
- The planner reads manifests and ownership from selected Git trees. Use `--base-owners` for trusted PR ownership and `--owner-policy strict` to enforce team boundaries. Compare the balanced, review and compact strategies without starting a compiler.
- Commit exclusions now affect the effective target. Working-tree snapshots preserve staged additions with `--no-untracked`. Native Git object IDs support both SHA-1 and SHA-256 repositories.
- Every layer records its tree, check names, coverage and outcome. Static planning, partial coverage and accepted baseline diagnostics no longer count as clean compiler results. Reuse is limited to eligible Rust checks of the same full tree within a single run.
- Each check runs in its own scratch worktree. Timeouts and cancellation stop child processes. A cleanup failure retains the affected directory for inspection. Excess output fails the check if the diagnostic stream cannot be read completely.

### Stack operations

- Branch updates, stack metadata and undo history use a single Git ref transaction. The registry is shared across worktrees. Preview reports branch collisions, checked-out branches and pruning decisions before publishing local refs.
- `absorb` can route two changes from one file to different layers. It requires a matching checkout and explicit assignments for ambiguous changes. `restack` validates the chain and retains author information.
- Local undo checks expected tips. It cannot reverse a push or delete a PR. Review provider steps before requesting submission. Manual steps stay explicit.

### Review and automation

- Use `explain --from-plan` for the recorded final grouping and `report` for offline Markdown or HTML. Use `check` for a machine-readable policy decision.
- Interactive edits invalidate stale verification. MCP writes require a matching, unexpired single-use preview in the same session.
- The release workflow builds packages only after testing the same commit. The [regression index](tests/REGRESSIONS.md) and [field protocol](BENCHMARKS.md) describe the checks and their scope.

### Upgrade from 0.4.x

- Keep the original plan file. Rebuild it with `plan --save-plan` if its source tree, split options or units cannot be reconstructed. Treat saved checks as historical. Recheck edited groups before writing branches.
- Inspect `stack status` first. A previous undo manifest may describe only the last changed branch. For an existing chain preview `stack adopt --prefix slice --dry-run slice/01-types slice/02-core`, substituting all actual branches in order. Inspect the chain before omitting `--dry-run`.
- Preview `clean --dry-run` before updating cleanup scripts. Prefix matching alone no longer establishes ownership. Use `stack history` and `undo --dry-run` with the same version that created the operation. An older binary cannot interpret the new state.
- Check the effective source tree when using `--exclude` on commit ranges. Static analysis never implies verified compilation. Consult the per-slice evidence and the coverage of required checks.
- Update MCP clients to preview changes before confirming them. Recreate expired previews and review any changed source or destination.
- The GitHub Action now defaults to static analysis and a job summary. Opt in separately to checks and comments for trusted same-repository PRs. See [the security model](SECURITY.md).
- Windows installation no longer changes the user's PATH by default. Set `DIFFSLICE_ADD_TO_PATH=1` to opt in.

### Review workflow

Use `doctor` for environment diagnostics, `plan --compare` for static alternatives and `report --from-plan plan.json` to share a review. Try the [local demo](scripts/demo.py) in a disposable repository.

## [0.4.0] - 2027-01-01

### Fixed
- **Preamble-Safe `ImportLedger` Synthesis:** Preserves mandatory top-of-file preambles strictly above synthesized imports on intermediate slices — fixing Next.js `"use client"` / `"use server"` / `"use strict"`, Rust `#![...]` inner attributes & `//!` doc comments, Python shebangs / encodings / module docstrings / `from __future__ import ...`, Go `//go:build` + `package`, Java/Kotlin `package`, and C# `#nullable` pragmas.
- **Mixed Import+Body Hunk Splitting:** Pure-insertion import hunks no longer falsely overlap adjacent body declarations, and boundary-straddling import+body hunks preserve attached body declarations on intermediate slices.
- **Token-Accurate Stateful `LexCursor`:** Replaced naive brace counting in Go and Rust AST scanners with a stateful lexer properly handling multi-line Go backtick strings, Rust `r#"..."#` raw strings, `'{'` char literals vs. `'a` lifetimes, and nested Rust `/* ... */` block comments.
- **Strict `GitOverlayFs` Virtual Tree Isolation:** Host filesystem fallback is now strictly scoped to `node_modules/` and configured `link_paths`, preventing dirty working-tree files from leaking into unchecked-out branch plans.

### Performance
- **Persistent `GitBatchSession` & Blob SHA Deduplication:** Shared long-lived `git cat-file --batch` pipe + cross-slice content-hash blob cache cuts Windows static planning on the 31-file `v0.1.0..v0.2.0` dogfood diff from **`11.34s` to `1.82s` (6.2x faster)** and speeds up TS/Python/Polyglot plans across the board.

### Added
- **Day-2 Stack Lifecycle (`diffslice restack` & `diffslice absorb`):**
  - `diffslice restack`: Conflict-checked pure-ODB rebase (`git merge-tree --write-tree`) onto `--onto` or edited lower layers, optional compiler-oracle verification across every rebased layer, atomic ref updates, and `diffslice undo` rollback.
  - `diffslice absorb`: Routes uncommitted or `--staged` review fixes directly into the exact owning stack layer (by path & AST symbol overlap), rebases upper layers, verifies losslessness + compilation, and updates refs atomically.
- **Built-In Pure-Rust MCP Server (`diffslice mcp`):** Stdio JSON-RPC 2.0 server exposing `diffslice_plan`, `diffslice_explain`, `diffslice_apply` (guarded by `confirm: true`), `diffslice_restack`, `diffslice_absorb`, and `diffslice_undo` — plus `diffslice init-skill --target cursor,vscode,zed,claude-desktop` for instant IDE MCP configuration.
- **Interactive Ratatui TUI (`diffslice tui` / `plan -i`):** 3-pane terminal studio (behind default-enabled `tui` Cargo feature) showing slices, valid DAG move bounds `[S_min..S_max]`, diff preview, inline commit title renaming (`r`), DAG-safe unit moves (`[`/`]`), merge (`m`), split (`s`), and live compiler verification (`v`).
- **Forge & VCS Interoperability:** `--emit graphite` (`gt track`/`gt submit`), `--emit jj` (`jj git import`), `--emit gerrit` (deterministic 41-char `Change-Id` trailers for `refs/for/<base>`), and `--emit bitbucket` (`bkt pr create`).
- **`CODEOWNERS` Routing & Blast-Radius Risk Scoring:** Pure-Rust `.github/CODEOWNERS` parser (`--respect-codeowners`) + deterministic `low`/`medium`/`high` risk badges in CLI, JSON, PR comments, and TUI.
- **Enterprise Languages & Cross-Language Schema Graph:** Pure-Rust AST analyzers, resolvers, and auto-detected compiler oracles for **Java/Kotlin** (`gradlew`/`mvn`), **C#/.NET** (`.csproj` `<ProjectReference>` + `dotnet build`), and **Schema Codegen** (`.proto`, `schema.prisma`, `.graphql` -> generated client edges).
- **Property-Based Fuzzing (`proptest`):** 600+ randomized cases proving byte-exact hunk synthesis and preamble-safe `ImportLedger` invariants (`67` total passing tests).

## [0.3.0] - 2026-12-31

### Added
- Import-aware intra-file splitting (`ImportLedger`) and opt-in `--split-new-files`.
- First-class Rust support (`RustResolver` + isolated `RustOracle` using `cargo check --all-targets --message-format=json`).
- Virtual Git-tree `GitOverlayFs` + monorepo `WorkspaceMap` (`dist/` -> `src/` & 1-hop unchanged barrel bridge).
- Oracle Turbo Engine (scoped oracle caching, parallel `--jobs`, Move 2.5 `O(log U)` delta-debug bisection).
- Deterministic AST symbol-diff Conventional Commits, `diffslice explain`, `diffslice clean`, `diffslice completions`, `--format github-comment`, `.diffslice.toml` `[[rules]]`, official GitHub Action (`action.yml`), SHA-256 installers, and Homebrew `diffslice.rb`.

## [0.2.0] - 2026-12-31

### Added
- Go language support, Python `TYPE_CHECKING` / Alembic / Django upgrades, monorepo TypeScript `tsc -b` & `[[oracles]]`, `--staged`, `--no-untracked`, `--exclude`, atomic `git update-ref --stdin`, `diffslice undo`, `--save-plan`/`--from-plan`, `--emit glab-stack`, and `diffslice verify` ancestry enforcement.

## [0.1.0] - 2026-12-31

### Added
- Initial pure-Rust, zero-LLM PR stack splitter for TypeScript/JavaScript and Python with 3-move compiler-oracle convergence, lossless `tree(Slice_N) == tree(target)` proof, `git-stack`/`commits`/`gh-stack` emitters, and `init-skill`.
