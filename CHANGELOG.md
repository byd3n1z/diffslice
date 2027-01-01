# Changelog

All notable changes to `diffslice` are documented in this file.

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
