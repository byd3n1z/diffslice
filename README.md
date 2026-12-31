<div align="center">

# diffslice

**Split large diffs into compiling, lossless Git or `gh-stack` PR layers — pure Rust, zero LLM calls.**

[![CI](https://github.com/byd3n1z/diffslice/actions/workflows/ci.yml/badge.svg)](https://github.com/byd3n1z/diffslice/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
[![Rust 1.96+](https://img.shields.io/badge/rust-1.96%2B-orange.svg)](https://www.rust-lang.org/)
[![Pure Rust · Zero LLM](https://img.shields.io/badge/architecture-pure%20rust%20%C2%B7%20zero%20llm-2ea44f.svg)](#core-guarantees)

</div>

---

`diffslice` takes a large feature branch or uncommitted working-tree diff and partitions it into a clean stack of smaller, dependency-ordered layers (`config -> types -> core -> api -> tests -> docs`). Every intermediate layer is verified against your repository's real compiler or type-checker (`tsc`, `ty`, `ruff`, `pyright`, `go build`, or any `--verify-cmd`), and the final layer is mathematically proved byte-for-byte identical to `HEAD` (`tree(Slice_N) == tree(HEAD)`).

```text
$ diffslice apply main..HEAD --emit git-stack --prefix slice/billing --max-loc 50 --verify-cmd "node check.mjs"

diffslice  main..HEAD  (6 files, 6 units, 7 dependency edges)
  oracles: custom: `node check.mjs` (5 run(s), 2792 ms)

  #  SLICE                    LAYER    FILES  CHURN       STATUS
  --------------------------------------------------------------------
  1  01-config                config   1      +1/-1       VERIFIED
       - package.json
  2  02-types                 types    1      +11/-0      VERIFIED
       - src/types/billing.ts
  3  03-billing               core     2      +10/-0      VERIFIED
       - src/billing/calculator.ts
       - src/billing/exporter.ts
  4  04-api                   api      1      +5/-0       VERIFIED
       - src/api/routes.ts
  5  05-tests                 tests    1      +2/-0       VERIFIED
       - tests/exporter.test.ts

  [ok] Lossless proof verified: tree(Slice_5) == tree(HEAD) (c5246d7129f8)

  Emitted stack (GitStack):
    01. slice/billing/01-config  (ae47c78b)  <- main
    02. slice/billing/02-types  (9126fd04)  <- slice/billing/01-config
    03. slice/billing/03-billing  (6bb9f36c)  <- slice/billing/02-types
    04. slice/billing/04-api  (ce2f117e)  <- slice/billing/03-billing
    05. slice/billing/05-tests  (fddfdfdc)  <- slice/billing/04-api
```

---

## Why DiffSlice?

AI coding agents and large refactors routinely produce 500–3,000-line multi-file diffs. Reviewing a monolithic PR is slow and error-prone, yet splitting it afterward is painful:

- **Manual `git add -p` / interactive rebase** is tedious and easy to break on intermediate commits.
- **LLM-based PR splitters** consume tokens, leak proprietary diffs to external APIs, vary across runs, and risk dropping hunks or hallucinating edits.
- **Naive file or hunk splitters** ignore module import graphs and compiler errors, producing red intermediate branches that fail CI.

| Capability | `diffslice` | Manual Stacking | LLM PR Splitters | Naive Hunk Splitters |
| :--- | :---: | :---: | :---: | :---: |
| Deterministic output | Yes | No | No | Yes |
| Zero LLM tokens / fully local | Yes | Yes | No | Yes |
| AST & module-graph ordering | Yes | Manual | Best-effort | No |
| Compiler-oracle verified layers | Yes | Manual | Rarely | No |
| Byte-exact `tree(Slice_N) == tree(HEAD)` proof | Yes | Manual | No | Partial (`git apply`) |
| Leaves working tree & index untouched | Yes | No | Often no | Often no |

---

## How It Works

```mermaid
flowchart TD
    A["Git Range or --uncommitted Snapshot (git diff-tree -r -M -z + imara-diff)"]
    B["Pure-Rust AST & Module Resolution (oxc_parser, oxc_resolver, rustpython-parser)"]
    C["Dependency DAG & Tarjan SCC Partition (petgraph, layers, --max-loc / --max-slices)"]
    D["Isolated Scratch Worktree + Baseline Diff (.git/diffslice/worktree)"]
    E["Run Compiler Oracles (tsc, ty/ruff/pyright, go build, or --verify-cmd)"]
    F{"New diagnostics vs. target baseline?"}
    G["3-Move Fixpoint Convergence: 1. Pull Provider -> 2. Push Consumer -> 3. Coalesce"]
    H["Lossless Git Tree Synthesis (hash-object + temp GIT_INDEX_FILE + write-tree)"]
    I["Strict Tree SHA Proof: tree(Slice_N) == tree(target)"]
    J["Emit Stack (git-stack | commits | gh-stack | glab-stack)"]

    A --> B --> C --> D --> E --> F
    F -- "Yes" --> G --> D
    F -- "No (all layers pass)" --> H --> I --> J
```

1. **Diff & AST Extraction:** Computes exact line hunks with `imara-diff` (Histogram) and parses TypeScript/JavaScript (`oxc_parser` + `oxc_resolver`), Python (`rustpython-parser` + `PyResolver`), and Go imports/declarations directly in Rust. Safe, non-overlapping top-level AST blocks inside a modified file can be split into separate `ChangeUnit`s when they are disjoint and do not touch imports.
2. **DAG & Layer Partitioning:** Builds a `petgraph` dependency DAG capturing `Import`, `ConfigFirst`, `DeleteOrder`, `RenameLink`, `InFileOrder`, and `TestTarget` edges. Cycles collapse via Tarjan SCC (`tarjan_scc`), then a deterministic priority Kahn topological sort packs units by architectural layer (`config` -> `types` -> `core` -> `api` -> `tests` -> `docs`) under `--max-loc` and `--max-slices`.
3. **3-Move Compiler-Oracle Fixpoint Convergence:** Materializes each cumulative prefix incrementally inside an isolated detached worktree and verifies it against your real compiler/type-checker. Any layer that introduces a new error is repaired automatically before advancing:
   - **Move 1 — Pull Provider:** Parses missing symbol/module names from compiler diagnostics and pulls the defining provider unit (plus its transitive dependencies) earlier into slice `k`.
   - **Move 2 — Push Consumer:** Pushes failing consumer unit(s) (and their in-slice dependents) from slice `k` forward into slice `k + 1`, preserving slice count.
   - **Move 3 — Coalesce Fallback:** After `max_moves_per_slice` (default `3`) or opaque compiler failures, merges slice `k + 1` into slice `k`, strictly reducing slice count and guaranteeing termination.
4. **Lossless Tree Synthesis & Proof:** Materializes every prefix directly into Git's object database (`git hash-object -w --stdin`, temporary `GIT_INDEX_FILE`, `git update-index -z --index-info`, `git write-tree`) without ever running `git apply`. Asserts `tree(Slice_N) == tree(target)` before writing any branch refs via `git commit-tree` and `git update-ref`.

---

## Core Guarantees

- **100% Pure Rust, Single Binary (~7.4 MB), Zero LLM Calls:** Powered by `oxc_parser`, `oxc_resolver`, `rustpython-parser`, `imara-diff`, and `petgraph`. No C/C++ FFI, no API keys, no network calls, and no source code leaves your machine.
- **Mathematical Lossless Proof (`tree(Slice_N) == tree(HEAD)`):** Because intermediate trees are synthesized directly from Git blobs and exact line slices (`split_inclusive('\n')`) rather than unified-diff patching, CRLF/LF line endings, missing trailing newlines, file modes, renames, deletions, and binary blobs round-trip byte-for-byte. Any mismatch halts immediately with exit code `3` before mutating refs.
- **Baseline Diagnostic-Diff Mode:** Runs your compiler/type-checker on the full target (`HEAD` or `WORKTREE`) first to capture pre-existing diagnostic signatures. Repositories with legacy errors still slice cleanly as long as intermediate slices introduce **zero new diagnostics**.
- **Cross-Platform Dependency Safety (Windows, macOS, Linux):**
  - Links root and monorepo (`packages/*`, `apps/*`) `node_modules` into `.git/diffslice/worktree` using **unprivileged NTFS junctions on Windows** (no admin or Developer Mode required) and symlinks on Unix, unlinking every link in `Drop` before removing the scratch worktree.
  - Never symlinks Python `.venv` (which would corrupt `pyvenv.cfg`); instead injects `VIRTUAL_ENV`, `--python` / `--pythonpath`, and `PYTHONDONTWRITEBYTECODE=1`.
- **Non-Destructive Uncommitted Slicing (`--uncommitted`):** Snapshots tracked and non-ignored untracked files via a temporary `GIT_INDEX_FILE`, leaving your real Git index and working tree untouched.

---

## Installation

### Requirements

- **Git** installed and available on `PATH`
- **Rust 1.96+** (only required when building from source)

### Prebuilt Binaries (GitHub Releases)

Tagged releases (`v*`) publish prebuilt archives and `SHA256SUMS.txt` on the [Releases](https://github.com/byd3n1z/diffslice/releases) page for:

- Linux: `x86_64-unknown-linux-gnu` (`.tar.gz`)
- macOS: `aarch64-apple-darwin` & `x86_64-apple-darwin` (`.tar.gz`)
- Windows: `x86_64-pc-windows-msvc` (`.zip`)

### Build from Source

```bash
git clone https://github.com/byd3n1z/diffslice.git
cd diffslice
cargo install --path . --locked
```

> Publishing to `crates.io` (`cargo install diffslice`) is planned for the initial tagged release.

---

## Quick Start

### 1. Preview a compiler-verified split plan (read-only)

```bash
# Auto-detects main/master if range is omitted
diffslice plan main..HEAD

# Tighter slice budget with a custom compiler/check command
diffslice plan main..HEAD --max-loc 250 --verify-cmd "cargo check --all-targets"
```

### 2. Materialize local stacked Git branches (works offline and on every forge)

```bash
diffslice apply main..HEAD --emit git-stack --prefix slice/billing
```

### 3. Slice uncommitted working-tree changes without touching `git status`

```bash
diffslice apply --uncommitted --emit git-stack --prefix slice/wip
```

### 4. Materialize atomic compiling commits on a single branch (ideal for fork PRs)

```bash
diffslice apply main..HEAD --emit commits --branch feat/clean-stack
```

### 5. Register a native GitHub stack with `gh stack`

```bash
# Creates local chained branches and runs `gh stack init` (does not push remotely)
diffslice apply main..HEAD --emit gh-stack --prefix slice/billing

# Also submit the stack as Draft PRs (`gh stack submit --auto`)
diffslice apply main..HEAD --emit gh-stack --prefix slice/billing --submit

# Submit and mark PRs ready for review (`gh stack submit --auto --open`)
diffslice apply main..HEAD --emit gh-stack --prefix slice/billing --submit --open
```

> If `origin` and `upstream` point to different remotes (a fork), `diffslice` warns about GitHub's cross-fork `gh stack` limitation (`github/gh-stack#46`) and recommends `--emit commits`.

### 6. Verify an existing branch stack in CI

```bash
diffslice verify main slice/billing/01-config slice/billing/02-types slice/billing/03-billing
```

---

## CLI Reference

### Global Options

| Flag | Description |
| :--- | :--- |
| `--repo <PATH>` | Path inside the target Git repository (defaults to current working directory). |
| `--json` | Emit machine-readable JSON output for CI pipelines and AI agent harnesses. |
| `-h, --help` | Print command help. |
| `-V, --version` | Print `diffslice` version. |

### `diffslice plan [RANGE] [OPTIONS]`

Analyze a commit range (or uncommitted working tree), run compiler-oracle convergence, verify the lossless tree invariant, and print the slice plan without creating or updating Git refs.

| Argument / Flag | Default | Description |
| :--- | :--- | :--- |
| `[RANGE]` | Auto (`main` / `master` / `HEAD~1`..`HEAD`) | Commit range (`main..HEAD`, `main...HEAD`, or base ref `main`). |
| `--uncommitted` | `false` | Slice uncommitted working-tree changes (tracked + untracked) relative to `HEAD` (or specified base). |
| `--max-loc <N>` | `350` | Soft line-of-code target per slice. |
| `--max-slices <N>` | `6` | Maximum number of slices to produce. |
| `--verify-cmd <CMD>` | Auto-detected | Shell command overriding auto-detected language oracles. |
| `--python-extra-cmd <CMD>` | None | Additional verification command for Python (e.g., `pytest --collect-only`). |
| `--no-verify` | `false` | Skip compiler-oracle verification and emit the fast static AST/graph partition only. |
| `--colocate-tests` | `false` | Keep test files in the same slice as the source module they test instead of a later `tests` layer. |

### `diffslice apply [RANGE] [OPTIONS]`

Accepts all `plan` arguments and options, plus:

| Flag | Default | Description |
| :--- | :--- | :--- |
| `--emit <MODE>` | `git-stack` | Output backend: `git-stack`, `commits`, `gh-stack`, or `glab-stack`. |
| `--prefix <PREFIX>` | `slice` | Branch prefix for `git-stack`, `gh-stack`, and `glab-stack` (e.g. `slice/feature`). |
| `--branch <BRANCH>` | `<prefix>/stacked` | Target branch name when using `--emit commits`. |
| `--dry-run` | `false` | Compute and verify the full plan without creating or updating any Git refs. |
| `--submit` | `false` | With `--emit gh-stack`: run `gh stack submit --auto` (creates Draft PRs by default). |
| `--open` | `false` | Combine with `--submit` to mark submitted PRs ready for review (`--open`). |

#### Emit Modes

| Mode | Output | Best For |
| :--- | :--- | :--- |
| `git-stack` | Chained local branches (`<prefix>/<slug>`) + Markdown stack map | Default; offline use and any Git host |
| `commits` | Single branch with one compiling, lossless commit per slice | External fork PRs and linear commit histories |
| `gh-stack` | Chained local branches wired into `gh stack init` (optional `--submit`) | Native GitHub stacked PR workflows |
| `glab-stack` | Chained local branches + ready-to-run `glab mr create` commands | GitLab stacked merge requests |

### `diffslice verify <BASE> <LAYERS>... [OPTIONS]`

Checks out each layer inside an isolated scratch worktree and verifies that every layer introduces zero new compiler/type-checker errors relative to the top layer baseline.

| Argument / Flag | Description |
| :--- | :--- |
| `<BASE>` | Base commit or branch (e.g., `main`). |
| `<LAYERS>...` | Ordered stack branches or commits from bottom layer to top layer (at least one required). |
| `--verify-cmd <CMD>` | Custom verification command overriding auto-detected language oracles. |

### `diffslice init-skill [OPTIONS]`

Installs ready-to-use `SKILL.md` agent workflow instructions into your repository.

| Flag | Default | Description |
| :--- | :--- | :--- |
| `--target <TARGETS>` | `claude,codex` | Comma-separated agent targets (`claude` -> `.claude/skills/diffslice/SKILL.md`, `codex` -> `.agents/skills/diffslice/SKILL.md`, `<other>` -> `.<other>/skills/diffslice/SKILL.md`). |

---

## Configuration (`.diffslice.toml`)

Place an optional `.diffslice.toml` at your repository root to share slicing defaults across your team. Explicit CLI flags always override `.diffslice.toml`, which overrides built-in defaults.

```toml
# Soft line-of-code budget per slice (default: 350)
max_loc = 300

# Maximum number of slices to emit (default: 6)
max_slices = 6

# Default branch prefix for `--emit git-stack`, `gh-stack`, and `glab-stack` (default: "slice")
branch_prefix = "slice"

# Keep test files colocated with their matching source slice (default: false)
colocate_tests = false

# Override auto-detected language oracles with a custom shell command (optional)
# verify_cmd = "pnpm typecheck"

# Extra verification command executed alongside Python oracles (optional)
# python_extra_cmd = "pytest --collect-only"

# Skip compiler-oracle verification by default (default: false)
no_verify = false

# Maximum Move 1 / Move 2 convergence repairs per failing slice before Move 3 coalescing (default: 3)
max_moves_per_slice = 3
```

---

## Supported Languages & Compiler Oracles

| Language | Extensions | Pure-Rust Analysis & Resolution | Auto-Detected Oracle |
| :--- | :--- | :--- | :--- |
| **TypeScript / JavaScript** | `.ts`, `.tsx`, `.mts`, `.cts`, `.js`, `.jsx`, `.mjs`, `.cjs` | `oxc_parser` AST + `oxc_resolver` (`tsconfig.json` `paths`, `extends`, barrel `index.*`, ESM `.js` -> `.ts`, in-memory new-file fallback) | `tsc --noEmit --pretty false --incremental false` when `tsconfig.json` exists (prefers local `node_modules/.bin/tsc`, falls back to `PATH`) |
| **Python** | `.py`, `.pyi` | `rustpython-parser` AST + `PyResolver` (relative imports, `__init__.py` packages, `src/` & `app/` layouts, `from pkg import submod`) | Priority chain: `ty check` -> `ruff check --select F821,F401` -> `pyright` (checks `.venv`/`venv` before `PATH`), plus optional `--python-extra-cmd` |
| **Go** | `.go` | Import and top-level declaration extraction | `go build ./...` when `go.mod` exists and `go` is on `PATH` |
| **Rust & Any Other Language** | `.rs`, any | Layer classification (`config`, `types`, `core`, `api`, `tests`, `docs`) + exact lossless blob/hunk synthesis | Universal `--verify-cmd "<cmd>"` (e.g., `cargo check --all-targets`) with generic `file:line(:col): message` diagnostic parsing |

---

## Exit Codes & CI / Agent Automation

`diffslice` returns deterministic exit codes and structured `--json` output for CI gates and coding-agent harnesses:

| Exit Code | Meaning |
| :---: | :--- |
| `0` | Success: plan converged, lossless tree SHA proof verified, and stack materialized (for `apply`). |
| `2` | Oracle verification failure, failing target precondition, or empty diff. |
| `3` | Lossless invariant violation (`tree(Slice_N) != tree(target)`) — critical safety halt before ref updates. |
| `4` | Git, environment, I/O, or `.diffslice.toml` configuration error. |

---

## AI Agent Integration

Install native `SKILL.md` workflow files for **Claude Code** and **Codex CLI** in one command:

```bash
diffslice init-skill
```

This creates:
- `.claude/skills/diffslice/SKILL.md`
- `.agents/skills/diffslice/SKILL.md`

Agents can then run `diffslice plan --uncommitted --json` or `diffslice apply main..HEAD --emit git-stack --json` directly at the end of a large implementation task without spending LLM tokens on diff splitting.

---

## Security & Contributing

- **Security:** `diffslice` runs strictly locally and never transmits code or telemetry. When inspecting untrusted repositories, pass `--no-verify` so no external compiler oracles or `--verify-cmd` commands execute. See [SECURITY.md](SECURITY.md) for the full security model and vulnerability reporting instructions.
- **Contributing:** See [CONTRIBUTING.md](CONTRIBUTING.md) for design principles and the local check suite (`cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --all-targets`).

---

## License

Dual-licensed under either:

- **MIT License** ([LICENSE-MIT](LICENSE-MIT))
- **Apache License, Version 2.0** ([LICENSE-APACHE](LICENSE-APACHE))

at your option.
