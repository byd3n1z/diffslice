# Changelog

All notable changes to `diffslice` are documented in this file.

## [0.3.0] - 2026-12-31

### Added
- **Import-Aware Intra-File Splitting (`ImportLedger`):** Splits large modified TypeScript, JavaScript, Python, Go, and Rust files even when top-of-file imports are added, splicing only the minimal imports actually referenced by each intermediate slice while preserving exact `fd.new_bytes` on the final slice.
- **Opt-In Brand-New File Splitting (`--split-new-files`):** Progressively splits oversized newly added files along top-level AST declarations while respecting intra-file symbol dependencies (`InFileSymbol` edges).
- **First-Class Rust Support (`RustResolver` + `RustOracle`):**
  - Pure-Rust AST parser for `mod foo;`, `#[path = "..."] mod foo;`, nested `use crate::{...}`, `super::`, `self::`, and Cargo workspace cross-crate imports.
  - Automatic `mod` declaration ordering preventing `E0583` (`file not found for module`) on intermediate slices.
  - Auto-detected native `cargo check --all-targets --message-format=json` oracle using an isolated warm target directory (`.git/diffslice/cargo-target`) with zero `rust-analyzer` lock contention.
- **Virtual Git-Tree Resolver (`GitOverlayFs`) & Monorepo `WorkspaceMap`:**
  - Resolves `tsconfig.json` `paths`, `extends`, and ESM extensions directly from Git trees (`target_tree` & `base_tree`) even on unchecked-out branches or deleted files.
  - Parses `package.json#workspaces` and `pnpm-workspace.yaml`, maps compiled `dist/`/`build/`/`.d.ts` targets back to modified `src/` files, and performs 1-hop unchanged barrel bridging (`index.ts`, `__init__.py`, `mod.rs`).
- **Oracle Turbo Engine:**
  - Scoped content-addressed oracle memoization skipping unchanged-language slices automatically (`oracle_cache_hits`).
  - Bounded parallel multi-oracle execution (`--jobs <N>`).
  - Move 2.5 `O(log U)` DAG-closed delta-debug bisection (`bisect_pull`) to isolate hidden dependencies on opaque oracle failures before falling back to coalescing.
- **Deterministic AST Symbol-Diff Commit & PR Narratives:** Conventional Commit titles and commit bodies automatically summarize added/updated/removed symbols, Alembic migration chains, cross-slice dependency rationale, and stack progress (`<- current`).
- **New CLI Commands & Formats:**
  - `diffslice explain [RANGE] [--path <FILE>] [--format text|mermaid|dot|json]` — diagnose why files were grouped or ordered, highlight Tarjan SCC cycles, and export Mermaid or Graphviz DOT graphs.
  - `diffslice clean [--prefix <PREFIX>] [--merged] [--base <REF>] [--dry-run]` — safely remove stale or already-merged local stack branches (never touches checked-out branches).
  - `diffslice completions <bash|zsh|fish|powershell|elvish>` — zero-dependency shell completion scripts.
  - `diffslice plan --format github-comment` — sticky Markdown PR comment with slice table, symbol summary, and Mermaid DAG.
- **Declarative `.diffslice.toml` `[[rules]]`:** Group arbitrary path globs (`group_together = true`) and override architectural layers (`layer = "types"`, `"docs"`, etc.).
- **CI & Zero-Friction Distribution:** Official composite GitHub Action (`action.yml`), SHA-256 verified installers (`scripts/install.sh`, `scripts/install.ps1`), `[package.metadata.binstall]` for `cargo-binstall`, and automated Homebrew `diffslice.rb` formula generation in release workflows.
- **Field Benchmarks (`BENCHMARKS.md`):** Reproducible 4-scenario live benchmark suite including self-dogfooding on `diffslice v0.1.0..v0.2.0`.

## [0.2.0] - 2026-12-31

### Added
- Go language support (pure-Rust parser, `go.mod`/`go.work` resolver, `go test -run=^$ ./...` oracle).
- Python upgrades (`if TYPE_CHECKING:` / lazy imports, Alembic & Django migration chains, `ty -> pyright -> basedpyright -> mypy -> ruff` priority chain, `--python-extra-cmd`).
- Monorepo TypeScript support (workspace `tsconfig.json` detection, `tsc -b` solution references, dynamic `link_paths`, structured `[[oracles]]`).
- Git safety upgrades (`--staged`, `--no-untracked`, `--exclude`, atomic `git update-ref --stdin`, branch overwrite & checked-out protection, `diffslice undo`, `--save-plan` / `--from-plan`, Conventional Commits, `--signoff`, `--gpg-sign`, `--trailer`, `--emit glab-stack`, `diffslice verify` ancestry enforcement).

## [0.1.0] - 2026-12-31

### Added
- Initial pure-Rust, zero-LLM PR stack splitter for TypeScript/JavaScript and Python with 3-move compiler-oracle convergence, lossless `tree(Slice_N) == tree(target)` proof, `git-stack`/`commits`/`gh-stack` emitters, and `init-skill`.
