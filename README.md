<div align="center">

# diffslice

**Split large diffs into compiling, lossless Git or `gh-stack` PR layers — pure Rust, zero LLM calls.**

[![CI](https://github.com/byd3n1z/diffslice/actions/workflows/ci.yml/badge.svg)](https://github.com/byd3n1z/diffslice/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
[![Rust 1.96+](https://img.shields.io/badge/rust-1.96%2B-orange.svg)](https://www.rust-lang.org/)
[![Pure Rust · Zero LLM](https://img.shields.io/badge/architecture-pure%20rust%20%C2%B7%20zero%20llm-2ea44f.svg)](#core-guarantees)

</div>

---

`diffslice` takes a large feature branch, staged index, or uncommitted working-tree diff and partitions it into a clean stack of smaller, dependency-ordered layers (`config -> migrations -> types -> core -> api -> tests -> docs`). Every intermediate layer is verified against your repository's real compiler or type-checker (`tsc`, `ty`, `pyright`, `mypy`, `go test -run=^$ ./...`, or any `--verify-cmd`), and the final layer is mathematically proved byte-for-byte identical to target (`tree(Slice_N) == tree(target)`).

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
    D["Isolated Temp-Dir Scratch Worktree + Baseline Diff (OS temp dir, Ctrl+C safe)"]
    E["Run Compiler Oracles (tsc, ty/pyright/mypy, go test -run=^$, or --verify-cmd)"]
    F{"New error diagnostics vs. target baseline?"}
    G["3-Move Fixpoint Convergence: 1. Pull Provider -> 2. Push Consumer -> 3. Coalesce"]
    H["Lossless Git Tree Synthesis (2-pass BTreeMap + temp GIT_INDEX_FILE + write-tree)"]
    I["Strict Tree SHA Proof + Atomic Ref Transaction (git update-ref --stdin)"]
    J["Emit Stack (git-stack | commits | gh-stack | glab-stack) + diffslice undo"]

    A --> B --> C --> D --> E --> F
    F -- "Yes" --> G --> D
    F -- "No (all layers pass)" --> H --> I --> J
```

1. **Diff & AST Extraction:** Computes exact line hunks with `imara-diff` (Histogram) and parses TypeScript/JavaScript (`oxc_parser` + `oxc_resolver` + dynamic imports), Python (`rustpython-parser` including `if TYPE_CHECKING:`/lazy imports, Alembic/Django migrations, `PyResolver` with PEP 420 & `pyproject.toml` roots), and Go (structured pure-Rust Go parser + `go.mod`/`go.work` `GoResolver`) directly in Rust. Safe, non-overlapping top-level AST blocks inside a modified file split into separate `ChangeUnit`s when they do not touch old or new import statements.
2. **DAG & Layer Partitioning:** Builds a `petgraph` dependency DAG capturing `Import`, `ConfigFirst` (build manifests only), `MigrationOrder` (Alembic `down_revision` & Django `dependencies`), `DeleteOrder`, `RenameLink`, `SamePackage` (Go), `ConftestFixture`, `InFileOrder`, and scoped `TestTarget` edges. Cycles collapse via Tarjan SCC (`tarjan_scc`), then a deterministic priority Kahn topological sort packs units by architectural layer (`config` -> `migrations` -> `types` -> `core` -> `api` -> `tests` -> `docs`) under `--max-loc` (excluding lockfiles/generated files) and `--max-slices`.
3. **3-Move Compiler-Oracle Fixpoint Convergence:** Materializes each cumulative prefix incrementally inside an isolated OS temp-dir detached worktree (purging generated build artifacts between layers) and verifies it against your real compiler/type-checker using multiset Baseline Diagnostic-Diff matching. Any layer that introduces a new error is repaired automatically before advancing:
   - **Move 1 — Pull Provider:** Parses missing symbol/module names from compiler diagnostics and pulls the defining provider unit (plus its transitive dependencies) earlier into slice `k`.
   - **Move 2 — Push Consumer:** Pushes failing consumer unit(s) (and their in-slice dependents) from slice `k` forward into slice `k + 1`, preserving slice count.
   - **Move 3 — Coalesce Fallback:** After `max_moves_per_slice` (default `3`) or opaque compiler failures, merges slice `k + 1` into slice `k`, strictly reducing slice count and guaranteeing termination.
4. **Lossless Tree Synthesis, Atomic Refs & Undo:** Materializes every prefix directly into Git's object database via deterministic 2-pass `BTreeMap` synthesis (handling rename+add, submodules `160000`, symlinks `120000`, and executable modes `100755`) without ever running `git apply`. Asserts `tree(Slice_N) == tree(target)`, respects `commit.gpgsign` and `GIT_AUTHOR_*`, commits all branch updates atomically in a single `git update-ref --stdin` transaction (refusing to overwrite existing or checked-out branches without `--force`), and records `.git/diffslice/last-apply.json` for `diffslice undo`.

---

## Core Guarantees

- **100% Pure Rust, Single Binary (~7.4 MB), Zero LLM Calls:** Powered by `oxc_parser`, `oxc_resolver`, `rustpython-parser`, `imara-diff`, and `petgraph`. No C/C++ FFI, no API keys, no network calls, and no source code leaves your machine.
- **Mathematical Lossless Proof (`tree(Slice_N) == tree(HEAD)`):** Because intermediate trees are synthesized directly from Git blobs and exact line slices (`split_inclusive('\n')`) rather than unified-diff patching, CRLF/LF line endings, missing trailing newlines, file modes (`100755`), symlinks (`120000`), submodules (`160000`), renames+adds, deletions, and binary blobs round-trip byte-for-byte. Any mismatch halts immediately with exit code `3` before mutating refs.
- **Atomic Ref Safety & One-Command Undo:** Refuses to overwrite existing branches without `--force`, hard-refuses any branch checked out in any worktree, writes all refs in one atomic `git update-ref --stdin` transaction, and supports instant rollback via `diffslice undo`.
- **Sound Baseline Diagnostic-Diff Mode:** Runs your compiler/type-checker on the full target first to capture per-oracle multiset diagnostic counts. Repositories with legacy errors still slice cleanly as long as intermediate slices introduce **zero new errors**, while opaque non-zero crashes are never silently passed.
- **Cross-Platform Temp-Dir Worktree Safety (Windows, macOS, Linux):**
  - Runs each scratch worktree in a unique OS temp directory outside `<repo>/.git/` (preventing concurrent collisions, `/.git/` ignore skips, and ancestor-config leakage) with `Ctrl+C` signal cleanup.
  - Dynamically discovers root and workspace `node_modules` (plus custom `link_paths` for Prisma/GraphQL/`.next/types`), linking via **unprivileged NTFS junctions on Windows** and symlinks on Unix, verifying every link is unlinked before removing the worktree.
  - Never symlinks Python `.venv`; injects `VIRTUAL_ENV`, prepends `<venv>/bin` (or `Scripts`) onto `PATH`, and keeps `PYTHONPYCACHEPREFIX` outside the worktree.
- **Non-Destructive Uncommitted & Staged Slicing (`--uncommitted`, `--staged`):** Uses `merge-base(base, HEAD)` so diverged commits on `main` are never reverted, supports `--no-untracked` / `--exclude` to avoid sweeping secrets, and never modifies your real Git index or working tree.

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

### 3. Slice uncommitted or staged changes safely without touching `git status`

```bash
# Tracked uncommitted edits only (never sweeps untracked secrets)
diffslice apply --uncommitted --no-untracked --emit git-stack --prefix slice/wip

# Or slice only what is currently staged in the Git index
diffslice apply --staged --emit git-stack --prefix slice/staged
```

### 4. Save, edit, and apply a plan (skip redundant cold typechecks & customize titles)

```bash
diffslice plan main..HEAD --save-plan plan.json
# Optionally edit `custom_title` / `custom_body` or slice grouping in plan.json
diffslice apply --from-plan plan.json --emit git-stack --prefix slice/billing --signoff
```

### 5. Materialize atomic compiling commits on a single branch (ideal for fork PRs)

```bash
diffslice apply main..HEAD --emit commits --branch feat/clean-stack
```

### 6. Register a native GitHub stack (`gh stack`) or GitLab stack (`glab`)

```bash
# GitHub: creates local chained branches and runs `gh stack init` (does not push remotely)
diffslice apply main..HEAD --emit gh-stack --prefix slice/billing

# GitHub: also submit as Draft PRs (`--open` marks ready for review)
diffslice apply main..HEAD --emit gh-stack --prefix slice/billing --submit

# GitLab: emit local branches and optionally push + open Draft MRs via `glab mr create --yes`
diffslice apply main..HEAD --emit glab-stack --prefix slice/billing --submit
```

> If `origin` and `upstream` point to different remotes (a fork), `diffslice` warns about GitHub's cross-fork `gh stack` limitation (`github/gh-stack#46`) and recommends `--emit commits`.

### 7. Verify an existing branch stack in CI (or undo the last `apply`)

```bash
diffslice verify main slice/billing/01-config slice/billing/02-types slice/billing/03-billing --strict
diffslice undo
```

---

## CLI Reference

### Global Options

| Flag | Description |
| :--- | :--- |
| `--repo <PATH>` | Path inside the target Git repository (defaults to current working directory). |
| `--json` | Emit machine-readable JSON output (including structured JSON errors) for CI and AI agents. |
| `-h, --help` | Print command help. |
| `-V, --version` | Print `diffslice` version. |

### `diffslice plan [RANGE] [OPTIONS]`

Analyze a commit range, staged index, or uncommitted working tree, run compiler-oracle convergence, verify the lossless tree invariant, and print the slice plan without creating or updating Git refs.

| Argument / Flag | Default | Description |
| :--- | :--- | :--- |
| `[RANGE]` | Auto (CI base / `origin/HEAD` / `main`) | Commit range (`main..HEAD`, `main...HEAD`, or base ref `main`). |
| `--uncommitted` | `false` | Slice uncommitted working-tree changes relative to `HEAD` (or `merge-base(base, HEAD)`). |
| `--staged` | `false` | Slice only staged changes in the Git index (conflicts with `--uncommitted`). |
| `--no-untracked` | `false` | With `--uncommitted`: stage tracked modifications only (`git add -u`). |
| `--exclude <PAT>` | None | Exclude matching paths or suffixes (e.g. `--exclude .env --exclude *.log`). Repeatable. |
| `--max-loc <N>` | `350` | Soft line-of-code target per slice (lockfiles/generated files excluded from weighting). |
| `--max-slices <N>` | `6` | Maximum number of slices to produce. |
| `--verify-cmd <CMD>` | Auto-detected | Shell command overriding auto-detected language oracles. |
| `--python-extra-cmd <CMD>` | None | Additional verification command for Python (e.g., `pytest --collect-only`). |
| `--no-verify` / `--verify` | `verify` | Disable or explicitly re-enable compiler-oracle verification (overrides `.diffslice.toml`). |
| `--colocate-tests` / `--no-colocate-tests` | `false` | Keep test files in the same slice as their matching source module (scoped by directory/workspace). |
| `--oracle-timeout <SECS>` | `120` | Wall-clock timeout per oracle invocation (`0` disables timeout). |
| `-v, --verbose` | `false` | Print live per-slice verification progress and failing diagnostics to stderr. |
| `--save-plan <FILE>` | None | Save the verified plan to an editable JSON file for `apply --from-plan`. |

### `diffslice apply [RANGE] [OPTIONS]`

Accepts all `plan` shared arguments and options, plus:

| Flag | Default | Description |
| :--- | :--- | :--- |
| `--from-plan <FILE>` | None | Materialize a previously saved (and optionally edited) JSON plan without re-running cold oracles. |
| `--emit <MODE>` | `git-stack` | Output backend: `git-stack`, `commits`, `gh-stack`, or `glab-stack`. |
| `--prefix <PREFIX>` | `slice` | Branch prefix for `git-stack`, `gh-stack`, and `glab-stack` (e.g. `slice/billing`). |
| `--branch <BRANCH>` | `<prefix>/stacked` | Target branch name when using `--emit commits`. |
| `--dry-run` | `false` | Compute and verify the full plan without creating or updating any Git refs. |
| `-f, --force` | `false` | Allow overwriting existing local branches (never overwrites checked-out branches). |
| `--prune-prefix` | `false` | Atomically remove stale `<prefix>/*` branches left over from a previous stack run. |
| `--commit-style <STYLE>` | `conventional` | Commit subject style: `conventional` (`feat(billing): ...`) or `slice` (`slice(1/5): ...`). |
| `--title-prefix <PREFIX>` | None | Optional prefix prepended to every commit/PR subject (e.g. `[PROJ-123]`). |
| `-s, --signoff` | `false` | Append `Signed-off-by` DCO trailer to every emitted commit. |
| `-S, --gpg-sign` / `--no-gpg-sign` | Respects `commit.gpgsign` | Force or disable GPG/SSH commit signing on `commit-tree`. |
| `--trailer <LINE>` | None | Additional commit trailer lines (e.g. `--trailer "Ticket: PROJ-123"`). Repeatable. |
| `--print-stack-md` | `false` | Print the Markdown PR/MR stack navigation table in human output mode. |
| `--submit` | `false` | With `gh-stack` / `glab-stack`: push and open Draft PRs/MRs automatically. |
| `--open` | `false` | Combine with `--submit` to mark submitted PRs/MRs ready for review (non-draft). |

#### Emit Modes

| Mode | Output | Best For |
| :--- | :--- | :--- |
| `git-stack` | Atomic chained local branches (`<prefix>/<slug>`) + Markdown stack map | Default; offline use and any Git host |
| `commits` | Single branch with one compiling, lossless commit per slice | External fork PRs and linear commit histories |
| `gh-stack` | Pre-checked `gh stack` registration + atomic local branches (optional `--submit`) | Native GitHub stacked PR workflows |
| `glab-stack` | Atomic local branches + `glab mr create --yes --draft` automation (optional `--submit`) | GitLab stacked merge requests |

### `diffslice verify <BASE> <LAYERS>... [OPTIONS]`

Verifies linear parent-child Git ancestry (`merge-base --is-ancestor`) and checks out each layer inside an isolated temp-dir worktree to verify zero new compiler/type-checker errors relative to the top layer baseline.

| Argument / Flag | Description |
| :--- | :--- |
| `<BASE>` | Base commit or branch (e.g., `main`). |
| `<LAYERS>...` | Ordered stack branches or commits from bottom layer to top layer (at least one required). |
| `--verify-cmd <CMD>` | Custom verification command overriding auto-detected language oracles. |
| `--python-extra-cmd <CMD>` | Additional verification command for Python (e.g., `pytest --collect-only`). |
| `--strict` | Fail if the top layer has any pre-existing compiler errors. |
| `--oracle-timeout <SECS>` | Wall-clock timeout per oracle invocation (`0` disables timeout; default: `120`). |

### `diffslice undo [OPTIONS]`

Atomically reverts the last `diffslice apply` operation recorded in `.git/diffslice/last-apply.json` (restoring previous SHAs and deleting newly created stack branches).

| Flag | Description |
| :--- | :--- |
| `-f, --force` | Revert even if emitted branches were moved manually after `diffslice apply`. |

### `diffslice init-skill [OPTIONS]`

Installs the operational `SKILL.md` agent runbook (with human-approval gates, JSON inspection rules, exit-code recovery, and language recipes).

| Flag | Default | Description |
| :--- | :--- | :--- |
| `--target <TARGETS>` | `claude,codex` | Comma-separated ASCII targets (`claude`, `codex`, etc.; path traversal blocked). |
| `-f, --force` | `false` | Overwrite existing `SKILL.md` files (refuses to overwrite by default). |
| `--global` | `false` | Install under `~/.claude/skills/diffslice/` or `~/.agents/skills/diffslice/`. |
| `--print` | `false` | Print the generated `SKILL.md` to stdout without writing files. |

---

## Configuration (`.diffslice.toml`)

Place an optional `.diffslice.toml` at your repository root to share slicing defaults across your team. Explicit CLI flags always override `.diffslice.toml`.

```toml
# Soft line-of-code budget per slice (default: 350)
max_loc = 300

# Maximum number of slices to emit (default: 6)
max_slices = 6

# Default branch prefix (default: "slice")
branch_prefix = "slice"

# Commit message style: "conventional" (default) or "slice"
commit_style = "conventional"
# title_prefix = "[PROJ-123]"
# signoff = true
# gpg_sign = true

# Keep test files colocated with their matching source slice (default: false)
colocate_tests = false

# Preferred Python static type-checker: "ty", "pyright", "basedpyright", "mypy", or "ruff"
# python_checker = "ty"
# python_extra_cmd = "pytest --collect-only"
# python_roots = ["services/billing/src"]

# Extra gitignored codegen paths to link into the scratch worktree (Prisma, GraphQL, Next.js)
# link_paths = [".next/types", "packages/db/generated"]

# Timeout per oracle invocation in seconds (0 = disabled, default: 120)
oracle_timeout_secs = 120

# Structured per-service/per-language monorepo oracles (optional)
# [[oracles]]
# name = "api-python"
# cmd = "uv run ty check && uv run pytest --collect-only"
# cwd = "services/api"
# languages = ["python"]
# path_prefixes = ["services/api/"]
```

---

## Supported Languages & Compiler Oracles

| Language | Extensions | Pure-Rust Analysis & Resolution | Auto-Detected Oracle |
| :--- | :--- | :--- | :--- |
| **TypeScript / JavaScript** | `.ts`, `.tsx`, `.mts`, `.cts`, `.js`, `.jsx`, `.mjs`, `.cjs` | `oxc_parser` AST + dynamic `import()`/`require()` + `oxc_resolver` (`tsconfig.json` `paths`, `extends`, barrel `index.*`, ESM `.js` -> `.ts`, in-memory new-file fallback) | Root or affected workspace `tsconfig.json`: `tsc -b --noEmit` (solution `"references"`), composite-safe `tsc -p`, or `tsc --noEmit` |
| **Python** | `.py`, `.pyi` | `rustpython-parser` AST (including `if TYPE_CHECKING:` & lazy imports) + Alembic/Django migration chains + `PyResolver` (`pyproject.toml` roots, PEP 420 namespaces, `conftest.py` edges) | Priority chain: `ty check` -> `pyright` -> `basedpyright` -> `mypy` -> `ruff` (warned fallback), distinguishing warnings vs. errors + optional `--python-extra-cmd` |
| **Go** | `.go` | Pure-Rust Go parser (grouped/aliased imports & decls) + `GoResolver` (`go.mod` / `go.work`, internal packages, intra-package coupling, `/cmd/` layer) | `go test -run=^$ ./...` per affected `go.mod` module (compiles both production code and `*_test.go`) |
| **Rust & Any Other Language** | `.rs`, `.sql`, `.prisma`, any | Layer classification (`config`, `migrations`, `types`, `core`, `api`, `tests`, `docs`) + exact lossless blob/hunk synthesis | Universal `--verify-cmd "<cmd>"` (e.g., `cargo check --all-targets`, `pnpm turbo typecheck`) with ANSI-stripped TS, Python, Cargo (`-->`), Go, and generic parsers + `CARGO_TARGET_DIR` reuse |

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
