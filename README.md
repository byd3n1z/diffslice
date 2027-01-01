<div align="center">

# diffslice

**Split large diffs into compiling, lossless Git, GitHub (`gh stack`), or GitLab PR layers — pure Rust, zero LLM calls.**

[![CI](https://github.com/byd3n1z/diffslice/actions/workflows/ci.yml/badge.svg)](https://github.com/byd3n1z/diffslice/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/byd3n1z/diffslice)](https://github.com/byd3n1z/diffslice/releases)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
[![Rust 1.96+](https://img.shields.io/badge/rust-1.96%2B-orange.svg)](https://www.rust-lang.org/)
[![Pure Rust · Zero LLM](https://img.shields.io/badge/architecture-pure%20rust%20%C2%B7%20zero%20llm-2ea44f.svg)](#core-guarantees)

[Quick Start](#quick-start) · [How It Works](#how-it-works) · [Benchmarks](BENCHMARKS.md) · [GitHub Action](#github-action-sticky-pr-stack-plan) · [CLI Reference](#cli-reference) · [Changelog](CHANGELOG.md)

</div>

---

`diffslice` takes a large feature branch, staged index, or uncommitted working-tree diff and partitions it into a clean stack of smaller, dependency-ordered layers (`config -> migrations -> types -> core -> api -> tests -> docs`) across **TypeScript/JavaScript, Python, Go, and Rust**. Every intermediate layer is verified against your repository's real compiler or type-checker (`tsc`, `ty`, `pyright`, `mypy`, `go test -run=^$ ./...`, `cargo check --all-targets`, or any `--verify-cmd`), and the final layer is mathematically proved byte-for-byte identical to target (`tree(Slice_N) == tree(target)`).

### Dogfooding Live: Splitting DiffSlice's Own `v0.1.0..v0.2.0` Release (31 Files, +5,513 / -1,029 LOC)

```text
$ diffslice plan v0.1.0..v0.2.0 --max-loc 800

diffslice  v0.1.0..v0.2.0  (31 files, 48 units, 430 dependency edges)
  oracles: cargo check --all-targets (6 run(s), 1 cache hit(s), 19930 ms)
  [converge] slice #2: coalesce — merged slice #3 (+19 unit(s)) into slice #2 to restore compilation (trigger: src/emit/commits.rs: error[E0061]: this method takes 4 arguments but 3 arguments were supplied)
  [converge] slice #2: coalesce — merged slice #3 (+1 unit(s)) into slice #2 to restore compilation (trigger: src/main.rs: error[E0061]: this method takes 1 argument but 2 arguments were supplied)

  #  SLICE                    LAYER       FILES  CHURN       STATUS
  -----------------------------------------------------------------------
  1  01-config                config      2      +70/-5      VERIFIED
       - Cargo.lock
       - Cargo.toml
  2  02-emit                  core        26     +4718/-968  VERIFIED
       - src/analysis/ast.rs
       - src/analysis/go_resolver.rs
       - src/analysis/graph.rs
       - ... (+23 more)
  3  03-tests                 tests       1      +586/-0     VERIFIED
       - tests/integration_tests.rs
  4  04-docs                  docs        2      +119/-61    VERIFIED
       - README.md
       - SECURITY.md

  [ok] Lossless proof verified: tree(Slice_4) == tree(v0.2.0) (8078a24a2c99)
```

> Notice what happened automatically above: static import analysis split `v0.1.0..v0.2.0` into 6 slices, then native `cargo check --all-targets` caught **two genuine breaking function-signature arity changes (`E0061`)** that no pure import graph can infer statically, converged the boundary automatically, **cache-skipped** the final docs slice (`0 ms`), and proved `tree(Slice_4) == tree(v0.2.0)`.

---

## Measured Field Benchmarks

Full reproduction scripts and methodology live in [`BENCHMARKS.md`](BENCHMARKS.md).

| Scenario | Scope | Verified Slices | Oracle Runs / Cache Hits | Verified Time | Lossless Proof |
| :--- | :--- | :---: | :---: | :---: | :---: |
| **Rust Real-World Dogfood** (`diffslice v0.1.0..v0.2.0`) | 31 files · 48 units · 430 edges | **4 / 4** | 6 runs · 1 hit | **19.9s** warm | Exact (`8078a24a`) |
| **TypeScript Monorepo** (`@acme/core` + barrel + `ImportLedger`) | 9 files · 10 units · 11 edges | **6 / 6** | 6 runs · 0 retries | **4.37s** | Exact |
| **Python Backend** (Alembic chain + `ImportLedger` + `importlib`) | 7 files · 8 units · 6 edges | **6 / 6** | 6 runs · 0 retries | **5.00s** | Exact |
| **Polyglot Monorepo** (TS + Py + Go + Docs, `--jobs 4`) | 8 files · 8 units · 3 edges | **5 / 5** | 7 runs · **8 hits (-53.3%)** | **3.13s** | Exact |

---

## Highlights in `v0.3.0`

- **Import-Aware Intra-File Splitting (`ImportLedger`):** Modified TS/JS, Python, Go, and Rust files split cleanly even when top-of-file imports are added — each intermediate slice receives only the exact imports referenced by its hunks. Add `--split-new-files` to progressively split oversized newly created files along AST declaration boundaries.
- **First-Class Rust Support (`RustResolver` + `RustOracle`):** Pure-Rust AST parsing for `mod`, `#[path]`, nested `use crate::{...}`, and Cargo workspace crates, `E0583`-safe ordering, and auto-detected `cargo check --all-targets --message-format=json` using an isolated warm target dir (`.git/diffslice/cargo-target`) with zero `rust-analyzer` lock contention.
- **Virtual Git-Tree Resolver (`GitOverlayFs`) & Monorepo `WorkspaceMap`:** `oxc_resolver` resolves `tsconfig.json` `paths`/`extends` directly from Git trees even on unchecked-out branches; `WorkspaceMap` parses `package.json#workspaces` / `pnpm-workspace.yaml`, maps `dist/` -> `src/`, and bridges unchanged barrel files (`index.ts`, `__init__.py`, `mod.rs`) in 1 hop.
- **Oracle Turbo Engine:** Scoped content-addressed oracle caching (`oracle_cache_hits`), parallel multi-oracle execution (`--jobs`), and **Move 2.5 `O(log U)` DAG-closed delta-debug bisection** on opaque failures.
- **Deterministic AST Symbol-Diff Commit Narratives:** Generates review-ready Conventional Commit titles (`feat(types): define Currency and Invoice`, `chore(migrations): apply 09f8e7 after a1b2c3`), dependency rationale, stack tables, and `--format github-comment` sticky PR comments — with zero LLM tokens.
- **New Ergonomics & Distribution:** `diffslice explain` (cycle diagnosis + Mermaid/DOT/JSON export), `diffslice clean` (`--merged`, `--dry-run`, active-branch safe), `diffslice completions <shell>`, declarative `.diffslice.toml` `[[rules]]`, official GitHub Action (`byd3n1z/diffslice@v0.3.0`), SHA-256 installers, `cargo-binstall`, and Homebrew `diffslice.rb`.

---

## Why DiffSlice?

AI coding agents and large refactors routinely produce 500–5,000-line multi-file diffs. Reviewing a monolithic PR is slow and error-prone, yet splitting it afterward is painful:

- **Manual `git add -p` / interactive rebase** is tedious and easy to break on intermediate commits.
- **LLM-based PR splitters** burn tokens, send proprietary code to external APIs, vary across runs, and risk dropping hunks or hallucinating edits.
- **Naive file or hunk splitters** ignore module import graphs, barrel files, breaking function signatures, and compiler errors — producing red intermediate branches that fail CI.

| Capability | `diffslice` | Manual Stacking | LLM PR Splitters | Naive Hunk Splitters |
| :--- | :---: | :---: | :---: | :---: |
| Deterministic output | Yes | No | No | Yes |
| Zero LLM tokens / 100% local | Yes | Yes | No | Yes |
| AST, virtual Git FS & monorepo barrel graph | Yes | Manual | Best-effort | No |
| Import-aware intra-file splitting (`ImportLedger`) | Yes | Manual | Unreliable | No |
| Real compiler-oracle verification + delta-debug repair | Yes | Manual | Rarely | No |
| Byte-exact `tree(Slice_N) == tree(target)` proof | Yes | Manual | No | Partial (`git apply`) |
| Leaves working tree & index untouched | Yes | No | Often no | Often no |

---

## How It Works

```mermaid
flowchart TD
    A["Git Range, --staged, or --uncommitted Snapshot (git diff-tree + imara-diff)"]
    B["Pure-Rust AST & Virtual Git-Tree Resolver (oxc_parser, GitOverlayFs, WorkspaceMap, rustpython-parser, Go, Rust)"]
    C["ImportLedger Intra-File Splitting & Tarjan SCC DAG (petgraph, layers, [[rules]], --split-new-files)"]
    D["Isolated Temp-Dir Scratch Worktree + Warm Cargo Target Dir (Ctrl+C safe)"]
    E["Oracle Turbo Engine: Scoped Cache + Parallel --jobs (tsc, ty/pyright/mypy, go test, cargo check, --verify-cmd)"]
    F{"New error diagnostics vs. target baseline?"}
    G["Fixpoint Repair: Move 1 Pull Provider -> Move 2 Push Consumer -> Move 2.5 O(log U) Bisect -> Move 3 Coalesce"]
    H["Lossless 2-Pass Git Tree Synthesis (BTreeMap + ImportLedger + temp GIT_INDEX_FILE)"]
    I["Strict Tree SHA Proof + AST Symbol-Diff Narratives + Atomic Ref Transaction"]
    J["Emit Stack (git-stack | commits | gh-stack | glab-stack) + explain / clean / undo"]

    A --> B --> C --> D --> E --> F
    F -- "Yes" --> G --> D
    F -- "No (all layers pass)" --> H --> I --> J
```

1. **Diff, AST & Import-Aware Splitting (`ImportLedger`):** Computes exact line hunks with `imara-diff` (Histogram) and parses TypeScript/JavaScript (`oxc_parser`), Python (`rustpython-parser` including `if TYPE_CHECKING:` and Alembic/Django migrations), Go, and Rust (`mod`, `#[path]`, nested `use crate::{...}`, workspace crates). Modified files split cleanly even when top-of-file imports are added — `ImportLedger` splices only the minimal imports referenced by each slice, while the final slice emits the exact raw `new_bytes`. Opt-in `--split-new-files` splits oversized newly created files along top-level AST declarations.
2. **Virtual Git-Tree Resolution & Monorepo Graph:** `GitOverlayFs` feeds `oxc_resolver` directly from Git tree objects (`target_tree` & `base_tree`), so `tsconfig.json` `paths`/`extends` resolve accurately even for unchecked-out branches or deleted files. `WorkspaceMap` parses `package.json#workspaces` / `pnpm-workspace.yaml`, maps `dist/`/`.d.ts` back to `src/`, and bridges 1-hop unchanged barrel files (`index.ts`, `__init__.py`, `mod.rs`). `.diffslice.toml` `[[rules]]` customize grouping and layers.
3. **Oracle Turbo Convergence Loop:** Runs auto-detected or custom compilers in an isolated OS temp-dir worktree (with warm `.git/diffslice/cargo-target` for Rust) using **Scoped Content-Addressed Memoization** (skipping unchanged-language slices), **Parallel Multi-Oracle Execution (`--jobs`)**, and **4-Stage Fixpoint Repair**:
   - **Move 1 — Pull Provider:** Pulls missing symbol/module provider units (plus transitive dependencies) into slice `k`.
   - **Move 2 — Push Consumer:** Pushes failing consumer units forward into slice `k + 1`.
   - **Move 2.5 — `O(log U)` Delta-Debug Bisection:** On opaque/unstructured failures when slice `k + 1` has 4+ units, isolates the minimal DAG-closed subset of slice `k + 1` needed to restore compilation instead of collapsing the whole slice.
   - **Move 3 — Coalesce Fallback:** Merges slice `k + 1` into slice `k`, guaranteeing termination.
4. **AST Symbol-Diff Narratives, Lossless Proof & Atomic Refs:** Synthesizes deterministic Conventional Commit titles and bodies directly from AST symbol deltas, dependency rationale, and stack tables. Proves `tree(Slice_N) == tree(target)` before atomically writing refs via `git update-ref --stdin` (with `diffslice undo` and `diffslice clean`).

---

## Core Guarantees

- **100% Pure Rust, Single Binary (~8.8 MiB), Zero LLM Calls:** No C/C++ FFI, no API keys, no network calls, and no code leaves your machine.
- **Mathematical Lossless Proof (`tree(Slice_N) == tree(target)`):** Synthesizes trees directly from Git blobs and exact line slices without `git apply`. CRLF/LF, missing trailing newlines, file modes (`100755`), symlinks (`120000`), submodules (`160000`), renames+adds, deletions, and binaries round-trip byte-for-byte. Any mismatch halts with exit code `3`.
- **Atomic Ref Safety, Undo & Safe Clean:** Refuses to overwrite existing branches without `--force`, hard-refuses any branch checked out in any worktree, writes all refs atomically, and supports `diffslice undo` and `diffslice clean --merged`.
- **Sound Baseline Diagnostic-Diff Mode:** Tolerates pre-existing target errors as long as intermediate slices introduce **zero new errors**, while catching opaque non-zero crashes.
- **Cross-Platform Temp-Dir Worktree Isolation (Windows, macOS, Linux):** Uses unique OS temp directories with `Ctrl+C` cleanup, unprivileged NTFS junctions on Windows (symlinks on Unix) with verified unlinking, `VIRTUAL_ENV`/`PYTHONPYCACHEPREFIX` injection for Python, and isolated warm `.git/diffslice/cargo-target` for Rust.

---

## Installation

### Quick Install Scripts (SHA-256 Verified)

**Linux / macOS:**
```bash
curl -fsSL https://raw.githubusercontent.com/byd3n1z/diffslice/main/scripts/install.sh | bash
```

**Windows (PowerShell):**
```powershell
irm https://raw.githubusercontent.com/byd3n1z/diffslice/main/scripts/install.ps1 | iex
```

### Cargo / `cargo-binstall`

```bash
# Prebuilt binary via cargo-binstall (from GitHub Releases)
cargo binstall --git https://github.com/byd3n1z/diffslice diffslice

# Or build from source (Rust 1.96+)
cargo install --git https://github.com/byd3n1z/diffslice --locked
```

### Prebuilt Archives & Homebrew Formula

Every tagged release (`v*`) publishes archives, `SHA256SUMS.txt`, and a generated Homebrew formula (`diffslice.rb`) on the [Releases](https://github.com/byd3n1z/diffslice/releases) page for Linux (`x86_64`), macOS (`arm64` & `x86_64`), and Windows (`x86_64`).

### Shell Completions

```bash
# bash / zsh / fish / powershell / elvish
diffslice completions zsh > ~/.zfunc/_diffslice
diffslice completions powershell | Out-String | Invoke-Expression
```

---

## GitHub Action (Sticky PR Stack Plan)

Drop the official composite Action into `.github/workflows/diffslice.yml` to automatically post and update a sticky stack plan comment (with slice table, key AST symbols, and Mermaid DAG) on every Pull Request:

```yaml
name: DiffSlice PR Plan
on:
  pull_request:
    types: [opened, synchronize, reopened]

permissions:
  contents: read
  pull-requests: write

jobs:
  stack-plan:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
      - uses: byd3n1z/diffslice@v0.3.0
        with:
          max_loc: 300
          no_verify: true # or pass verify_cmd: "cargo check --all-targets"
```

---

## Quick Start

```bash
# 1. Preview a compiler-verified split plan (auto-detects TS, Python, Go, Rust)
diffslice plan main..HEAD

# 2. Debug why two files stayed together, find cycles, or export a Mermaid/DOT DAG
diffslice explain main..HEAD --format mermaid
diffslice explain main..HEAD --path src/api/routes.ts

# 3. Materialize local chained branches (with AST symbol-diff Conventional Commits)
diffslice apply main..HEAD --emit git-stack --prefix slice/billing

# 4. Also split oversized newly created files progressively
diffslice apply main..HEAD --split-new-files --emit git-stack --prefix slice/new-module

# 5. Slice uncommitted or staged edits safely without touching `git status`
diffslice apply --uncommitted --no-untracked --emit git-stack --prefix slice/wip
diffslice apply --staged --emit git-stack --prefix slice/staged

# 6. Save, edit titles/grouping, and apply without re-running cold compilers
diffslice plan main..HEAD --save-plan plan.json
diffslice apply --from-plan plan.json --emit git-stack --prefix slice/billing --signoff

# 7. Emit atomic commits (fork PRs), GitHub `gh stack`, or GitLab `glab` Draft MRs
diffslice apply main..HEAD --emit commits --branch feat/clean-stack
diffslice apply main..HEAD --emit gh-stack --prefix slice/billing --submit
diffslice apply main..HEAD --emit glab-stack --prefix slice/billing --submit

# 8. Verify an existing stack in CI, undo the last apply, or clean merged stack branches
diffslice verify main slice/billing/01-types slice/billing/02-core --strict
diffslice undo
diffslice clean --prefix slice/billing --merged --dry-run
```

### Example: Zero-LLM AST Commit Message Generated by `diffslice apply`

```text
feat(billing): add computeTax

Symbol changes:
- Added: computeTax

Dependency rationale:
- Depends on Slice #1 (`01-types`) — imports `../types/invoice` -> src/types/invoice.ts (1 edge(s))

Layer: core (compiler-verified, +2/-0 LOC)

Files (1):
- src/billing/tax.ts

Stack (base: main):
- 1/2: 01-types (+2/-0)
- 2/2: 02-billing (+2/-0) <- current
```

---

## CLI Reference

### Global Options

| Flag | Description |
| :--- | :--- |
| `--repo <PATH>` | Path inside the target Git repository (defaults to current working directory). |
| `--json` | Emit machine-readable JSON output (including structured JSON errors) for CI and AI agents. |
| `-h, --help` / `-V, --version` | Print help or version. |

### Commands Overview

| Command | Purpose |
| :--- | :--- |
| `diffslice plan [RANGE]` | Analyze, verify with compiler oracles, and print plan (`--format text\|json\|github-comment`, `--save-plan`). |
| `diffslice apply [RANGE]` | Plan (or load `--from-plan`), verify, and emit `git-stack`, `commits`, `gh-stack`, or `glab-stack`. |
| `diffslice explain [RANGE]` | Inspect dependency rationale, detect Tarjan SCC cycles, and export `text`, `mermaid`, `dot`, or `json`. |
| `diffslice verify <BASE> <LAYERS>...` | Enforce linear Git ancestry and compiler verification across an existing stack (`--strict`). |
| `diffslice undo` | Atomically revert the last `diffslice apply` ref transaction (`--force`). |
| `diffslice clean` | Safely delete stale or already-merged `<prefix>/*` branches (`--merged`, `--base`, `--dry-run`). |
| `diffslice completions <SHELL>` | Generate `bash`, `zsh`, `fish`, `powershell`, or `elvish` shell completions. |
| `diffslice init-skill` | Install or print the operational `SKILL.md` agent runbook (`--target claude,codex`, `--global`, `--print`). |

### Key Shared Slicing Flags (`plan`, `apply`, `explain`)

| Flag | Default | Description |
| :--- | :--- | :--- |
| `--uncommitted` / `--staged` | Committed range | Slice working tree (`--no-untracked`, `--exclude <PAT>`) or staged index only. |
| `--max-loc <N>` / `--max-slices <N>` | `350` / `6` | Soft LOC budget per slice (excluding lockfiles) and max slice count. |
| `--split-new-files` / `--no-split-new-files` | `false` | Progressively split oversized brand-new files along top-level AST declarations. |
| `--verify-cmd <CMD>` / `--no-verify` | Auto-detected | Override compiler oracle or run fast static AST/DAG planning only. |
| `--jobs <N>` / `--oracle-timeout <SECS>` | `4` / `120` | Parallel multi-oracle concurrency and per-oracle timeout (`0` disables timeout). |
| `--colocate-tests` / `--no-colocate-tests` | `false` | Keep test files in the same slice as their matching source module. |
| `--python-extra-cmd <CMD>` | None | Extra Python check (e.g., `pytest --collect-only`). |
| `-v, --verbose` | `false` | Stream live per-slice verification progress and failing diagnostics to stderr. |

---

## Configuration (`.diffslice.toml`)

```toml
max_loc = 300
max_slices = 6
branch_prefix = "slice"
commit_style = "conventional" # or "slice"
colocate_tests = false
split_new_files = false
jobs = 4
oracle_timeout_secs = 120

# Declarative path grouping and architectural layer overrides
[[rules]]
name = "protobuf-schemas"
paths = ["proto/**", "*.proto"]
layer = "types"
group_together = true

# Optional scoped per-service / per-language monorepo oracles
# [[oracles]]
# name = "api-python"
# cmd = "uv run ty check && uv run pytest --collect-only"
# cwd = "services/api"
# languages = ["python"]
# path_prefixes = ["services/api/"]
```

---

## Supported Languages & Compiler Oracles

| Language | Pure-Rust Analysis & Resolution | Auto-Detected Oracle |
| :--- | :--- | :--- |
| **TypeScript / JavaScript** | `oxc_parser` AST + `ImportLedger` + `GitOverlayFs` (`oxc_resolver` over Git trees, `tsconfig.json` `paths`/`extends`) + `WorkspaceMap` (`dist/` -> `src/`, unchanged barrel bridge) | Root or workspace `tsconfig.json`: `tsc -b --noEmit`, composite-safe `tsc -p`, or `tsc --noEmit` (scoped cache) |
| **Python** | `rustpython-parser` AST (`if TYPE_CHECKING:`, lazy imports) + `ImportLedger` + Alembic/Django migration chains + `PyResolver` (PEP 420, `conftest.py`) | `ty check` -> `pyright` -> `basedpyright` -> `mypy` -> `ruff` (warned fallback) + `--python-extra-cmd` (scoped cache) |
| **Go** | Pure-Rust Go parser + `ImportLedger` + `GoResolver` (`go.mod`/`go.work`, internal packages, same-package coupling, `/cmd/` layer) | `go test -run=^$ ./...` per affected `go.mod` module (scoped cache) |
| **Rust** | Pure-Rust AST parser (`mod`, `#[path]`, nested `use crate::{...}`, `#[cfg(test)]`) + `ImportLedger` + `RustResolver` (Cargo workspaces, `E0583` `mod` ordering) | `cargo check --all-targets --message-format=json` (workspace `-p` scoped, isolated `.git/diffslice/cargo-target`, scoped cache) |
| **Any Other Language** | Layer classification + declarative `[[rules]]` + lossless blob/hunk synthesis | Universal `--verify-cmd "<cmd>"` with ANSI-stripped multi-format parser + Move 2.5 delta-debug bisection |

---

## Exit Codes & AI Agent Integration

| Exit Code | Meaning |
| :---: | :--- |
| `0` | Success: plan converged, lossless tree SHA proof verified, and stack materialized. |
| `2` | Oracle verification failure, failing target precondition, or empty diff. |
| `3` | Lossless invariant violation (`tree(Slice_N) != tree(target)`) — critical safety halt. |
| `4` | Git, environment, I/O, or `.diffslice.toml` configuration error. |

Install ready-to-use `SKILL.md` workflow files for **Claude Code** and **Codex CLI**:

```bash
diffslice init-skill
```

---

## Security, Benchmarks & Contributing

- **Benchmarks:** See [BENCHMARKS.md](BENCHMARKS.md) for measured real-world timings and reproduction scripts.
- **Security:** See [SECURITY.md](SECURITY.md) for the local-only security model, SHA-256 verification, and reporting policy.
- **Changelog:** See [CHANGELOG.md](CHANGELOG.md) for full release notes.
- **Contributing:** See [CONTRIBUTING.md](CONTRIBUTING.md) for design principles and the local check suite (`cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --all-targets --locked`).

---

## License

Dual-licensed under either:

- **MIT License** ([LICENSE-MIT](LICENSE-MIT))
- **Apache License, Version 2.0** ([LICENSE-APACHE](LICENSE-APACHE))

at your option.
