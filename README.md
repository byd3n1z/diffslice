<div align="center">

```text
    .___.__  _____  _____        .__  .__
  __| _/|__|/ ____\/ ____\_______|  | |__| ____  ____
 / __ | |  \   __\\   __\/  ___/ |  | |  |/ ___\/ __ \
/ /_/ | |  ||  |   |  |  \___ \  |  |_|  \  \__\  ___/
\____ | |__||__|   |__| /____  > |____/__|\___  >___  >
     \/                      \/               \/    \/
```

# diffslice

**Turn monolithic diffs into compiling, byte-for-byte lossless stacked PRs — then maintain them through every review.**

*100% Pure Rust · Zero C FFI · Zero LLM Calls · Real Compiler Verification · Built-in TUI & MCP Server*

[![CI](https://github.com/byd3n1z/diffslice/actions/workflows/ci.yml/badge.svg)](https://github.com/byd3n1z/diffslice/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/byd3n1z/diffslice?style=flat-square&color=0969da)](https://github.com/byd3n1z/diffslice/releases)
[![Rust 1.96+](https://img.shields.io/badge/Rust-1.96%2B-dea584?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Zero LLM](https://img.shields.io/badge/Architecture-Pure%20Rust%20%C2%B7%20Zero%20LLM-2ea44f?style=flat-square)](#formal-invariants--safety-guarantees)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-555555?style=flat-square)](#security-benchmarks--license)

<p>
  <a href="#before-vs-after">Before vs. After</a> •
  <a href="#why-not-just-ask-your-ai-agent-to-split-the-pr">Why Not an LLM?</a> •
  <a href="#formal-invariants--safety-guarantees">Invariants</a> •
  <a href="#see-it-in-action">Live Demo &amp; TUI</a> •
  <a href="#measured-benchmarks-v040">Benchmarks</a> •
  <a href="#system-architecture">Architecture</a> •
  <a href="#choose-your-quickstart">Quickstart</a> •
  <a href="#ecosystem--mcp">Ecosystem &amp; MCP</a> •
  <a href="#cli--configuration">Reference</a>
</p>

```bash
curl -fsSL https://raw.githubusercontent.com/byd3n1z/diffslice/main/scripts/install.sh | bash
```

</div>

---

## Before vs. After

AI coding agents and large refactors routinely produce 1,500–5,000-line multi-file diffs. Splitting them manually breaks intermediate commits; asking an LLM to split them burns tokens, cannot guarantee byte-exact reconstruction, and fails silently on breaking signatures. `diffslice` is the deterministic compiler-backed tool both **humans** (`tui`, `absorb`, `restack`) and **AI agents** (`mcp`, `SKILL.md`) invoke when a diff needs to become a clean stack.

<table>
  <tbody>
    <tr valign="top">
      <td width="50%">
        <h3>Before: Monolithic PR or LLM Guesswork</h3>
        <ul>
          <li><strong>31 files, +5,513 / -1,029 LOC</strong> dumped into a single review queue.</li>
          <li>LLM splitters spend tens of thousands of tokens, vary across runs, and risk dropping hunks or breaking <code>"use client"</code> / <code>#![...]</code> preambles.</li>
          <li>Import-graph-only splitters miss function-signature arity changes, leaving red intermediate branches in CI.</li>
          <li>Cross-team <code>CODEOWNERS</code> block merges waiting on 4 different groups.</li>
          <li>Review comments force painful manual interactive rebases.</li>
        </ul>
      </td>
      <td width="50%">
        <h3>After: <code>diffslice apply</code></h3>
        <ul>
          <li><strong>Clean dependency-ordered layers:</strong> <code>config → migrations → types → core → api → tests → docs</code>.</li>
          <li><strong>Every intermediate layer compiles</strong> against your real toolchain (<code>cargo</code>, <code>tsc</code>, <code>ty</code>/<code>pyright</code>, <code>go</code>, <code>gradle</code>, <code>dotnet</code>).</li>
          <li><strong>Zero-LLM AST narratives</strong> with Conventional Commits, symbol diffs, <code>CODEOWNERS</code>, and risk badges.</li>
          <li><strong>Mathematical proof:</strong> <code>tree(Slice_N) == tree(target)</code> verified bit-for-bit before touching any Git ref.</li>
          <li><strong>Day-2 ready:</strong> <code>diffslice absorb</code> &amp; <code>diffslice restack</code> handle review fixes cleanly.</li>
        </ul>
      </td>
    </tr>
  </tbody>
</table>

---

## Why Not Just Ask Your AI Agent to Split the PR?

> **Short answer:** Saving tokens is just a side effect. The real point is giving both humans and coding agents a **deterministic, compiler-verified power tool** where probabilistic LLMs are fundamentally unreliable.

Think of it this way: Claude Code, Codex, and Cursor can write code, yet they do not format whitespace in their head — they invoke **`prettier` / `rustfmt`**. They do not read every file to search a repo — they invoke **`ripgrep`**. They do not guess whether code compiles — they invoke **`cargo check` / `tsc`**. **`diffslice` is that same deterministic power tool for splitting large diffs into compiling stacked PRs.**

Asking an LLM directly to *"split this 2,500-line diff into 5 compiling PRs"* fails in four predictable ways:

1. **Silent Dropped Lines & Lossy Patches:** Coding agents cannot use interactive `git add -p`; they rewrite files or craft manual patches, risking silently dropping a line, comment, CRLF ending, executable bit (`+x`), or edge case. `diffslice` proves **`tree(Slice_N) == tree(target)`** at the Git SHA-1 level and halts with exit code `3` on even a single-byte mismatch.
2. **Red Intermediate Branches (Broken CI):** Guessing slices from filenames misses semantic couplings. Even when dogfooding `diffslice` on its own `v0.1.0..v0.2.0` diff, static import graphs alone could not see two breaking `E0061` function-arity changes — live `cargo check` caught and repaired both automatically. Having an agent manually spin up 5 temp worktrees, run compilers, and bisect failures takes 15–20 turns and pollutes `git status`.
3. **Token Burn, Latency & Non-Determinism:** Stuffing 30 modified files into an LLM context burns tens of thousands of tokens, takes minutes, and produces a different partition every run. `diffslice` runs in **0 tokens**, **1.82s** static analysis + real compiler verification, with **100% deterministic output**.
4. **Built for Three Workflows — Not Just AI Agents:**
   - **AI Coding Agents (`diffslice mcp` & `SKILL.md`):** After implementing a large feature, the agent invokes `diffslice` instead of improvising lossy Git surgery.
   - **Human Developers (`diffslice tui`, `absorb`, `restack`, `explain`):** Visually arrange large refactors within safe DAG bounds and route PR review fixes straight into the owning stack layer.
   - **Engineering Teams & CI (`action.yml` & `CODEOWNERS`):** Automatically post sticky PR split plans with risk badges and team-aligned slice boundaries on oversized pull requests.

---

## Formal Invariants & Safety Guarantees

Every `diffslice` run enforces four verifiable engineering guarantees — **0 LLM tokens, 0 C/C++ FFI, 0 telemetry**:

1. **Byte-Exact Lossless Proof (`tree(Slice_N) == tree(target)`):**
   Trees are synthesized directly from Git blobs and exact line slices into a temporary `GIT_INDEX_FILE` (`BTreeMap`-ordered, never `git apply`). CRLF/LF, missing trailing newlines, executable bits (`100755`), symlinks (`120000`), submodules (`160000`), renames+adds, deletions, and binaries round-trip bit-for-bit. Any mismatch halts with exit code `3` before mutating refs. Validated continuously by 600+ `proptest` fuzz cases.
2. **Monotonic Compiler Convergence (Zero New Diagnostics):**
   Using a sound baseline diagnostic-diff model, every intermediate slice `1..N` is verified in an isolated OS temp-dir worktree. Pre-existing target errors are tolerated; any *new* error or opaque non-zero exit triggers a terminating 4-stage repair loop:
   - **Move 1 (Pull Provider):** Pulls missing symbol/module providers (plus transitive DAG dependencies) into slice `k`.
   - **Move 2 (Push Consumer):** Pushes failing consumer units forward into slice `k + 1`.
   - **Move 2.5 (`O(log U)` Delta-Debug Bisection):** On opaque/unstructured failures when slice `k + 1` has `>= 4` units, isolates the minimal DAG-closed subset of slice `k + 1` needed to restore compilation instead of collapsing the whole slice.
   - **Move 3 (Coalesce Fallback):** Merges slice `k + 1` into slice `k`, guaranteeing finite termination.
3. **Preamble-Safe Partial Synthesis (`ImportLedger` + `LexCursor`):**
   Modified files split even when top-of-file imports are added: `ImportLedger` splices only hunk-referenced imports *strictly below* mandatory preambles (`"use client"`/`"use server"`, Rust `#![...]`, Python shebangs/docstrings/`from __future__`, Go `//go:build` + `package`, Java/Kotlin `package`, C# `#nullable`). Mixed import+body hunks preserve body lines cleanly, and `Slice_N` always emits exact raw `new_bytes`.
4. **Strict Virtual-Tree & Atomic Ref Isolation:**
   `GitOverlayFs` resolves `tsconfig.json` `paths`/`extends` and unchanged 1-hop barrels directly from Git tree objects (`target_tree` / `base_tree`), restricting host disk fallback strictly to `node_modules/` and `link_paths` so dirty working trees never leak into unchecked-out branch plans. All ref updates (`apply`, `restack`, `absorb`, `clean`, `undo`) execute atomically via `git update-ref --stdin` and hard-refuse checked-out branches.

---

## See It in Action

### 1. Real-World Self-Dogfooding (`diffslice v0.1.0..v0.2.0` — 31 Files, +5,513 / -1,029 LOC)

```text
$ diffslice plan v0.1.0..v0.2.0 --max-loc 800

diffslice  v0.1.0..v0.2.0  (31 files, 48 units, 430 dependency edges)
  oracles: cargo check --all-targets (6 run(s), 1 cache hit(s), 19990 ms)
  [converge] slice #2: coalesce — merged slice #3 (+19 unit(s)) into slice #2 to restore compilation
             (trigger: src/emit/commits.rs: error[E0061]: this method takes 4 arguments but 3 arguments were supplied)
  [converge] slice #2: coalesce — merged slice #3 (+1 unit(s)) into slice #2 to restore compilation
             (trigger: src/main.rs: error[E0061]: this method takes 1 argument but 2 arguments were supplied)

  #  SLICE                    LAYER       FILES  CHURN       RISK    STATUS
  ------------------------------------------------------------------------------
  1  01-config                config      2      +70/-5      low     VERIFIED
  2  02-emit                  core        26     +4718/-968  high    VERIFIED
  3  03-tests                 tests       1      +586/-0     medium  VERIFIED
  4  04-docs                  docs        2      +119/-61    low     VERIFIED  (0 ms cached)

  [ok] Lossless proof verified: tree(Slice_4) == tree(v0.2.0) (8078a24a2c99)
```

> Static AST analysis split the 31-file diff into 6 layers in **1.82s** (`GitBatchSession`). Live `cargo check --all-targets` then caught **two genuine breaking function-signature arity changes (`E0061`)** that no import graph can see, repaired Slice #2 automatically, **cache-skipped** Slice #4 (`0 ms`), and proved `tree(Slice_4) == tree(v0.2.0)`.

### 2. Interactive Terminal Studio (`diffslice tui` / `plan -i`)

```text
┌─ Stack Studio ── 4 slice(s) | 10 unit(s) ───────────────────────────────────────────────────────┐
├─ Slices ──────────────────────┬─ Units in Selected Slice ───────────────────────────────────────┤
│   [OK] 1. 01-types (+42/-0)   │ * u2: src/billing/tax.ts (+38/-4)     [valid: S2..S3]           │
│ > [OK] 2. 02-billing (+148/-8)│   u3: src/billing/export.ts (+92/-4)  [valid: S2..S3]           │
│   [OK] 3. 03-api (+96/-6)     ├─────────────────────────────────────────────────────────────────┤
│   [OK] 4. 04-tests (+210/-0)  │ Path: src/billing/tax.ts | Layer: core | +38/-4 LOC             │
│                               │ Symbols: computeTax, TaxBreakdown                               │
│                               │ ---                                                             │
│                               │ import { Currency } from "../types/money";                      │
│                               │ export function computeTax(amt: Currency) { ... }               │
└───────────────────────────────┴─────────────────────────────────────────────────────────────────┘
 Keys: Up/Down slice | j/k unit | [ / ] move unit | m merge | s split | r rename | v verify | Enter apply | q quit
```

---

## `v0.4.0` Highlights

<table>
  <tbody>
    <tr valign="top">
      <td width="33%">
        <h4>Preamble-Safe <code>ImportLedger</code> &amp; 6.2x Plumbing</h4>
        Splits modified files cleanly without breaking Next.js <code>"use client"</code>, Rust <code>#![...]</code>, Python <code>__future__</code>, or Go <code>//go:build</code>. Persistent <code>GitBatchSession</code> cuts 31-file Windows static planning from <code>11.34s</code> to <strong><code>1.82s</code></strong>.
      </td>
      <td width="33%">
        <h4>Day-2 Lifecycle (<code>absorb</code> &amp; <code>restack</code>)</h4>
        Route working-tree or staged review fixes straight into the owning slice with <code>diffslice absorb</code>, and replay stacks onto updated <code>main</code> with oracle-verified <code>diffslice restack</code> + atomic <code>diffslice undo</code>.
      </td>
      <td width="33%">
        <h4>Interactive TUI Studio (<code>diffslice tui</code>)</h4>
        Pure-Rust <code>ratatui</code> 3-pane editor (optional <code>tui</code> feature, on by default): inspect hunks, move units within safe DAG bounds <code>[S_min..S_max]</code>, rename commits inline, and hit <code>v</code> to re-verify live.
      </td>
    </tr>
    <tr valign="top">
      <td width="33%">
        <h4>Built-In MCP Server (<code>diffslice mcp</code>)</h4>
        Zero-dependency synchronous stdio JSON-RPC 2.0 server exposing 6 safety-gated tools natively inside Cursor, VS Code, Zed, and Claude Desktop (<code>init-skill --target cursor,vscode</code>).
      </td>
      <td width="33%">
        <h4>8 Forge &amp; VCS Emitters</h4>
        Emit chained local branches (<code>git-stack</code>), linear <code>commits</code>, GitHub (<code>gh-stack</code>), GitLab (<code>glab-stack</code>), <strong>Graphite (<code>gt</code>)</strong>, <strong>Jujutsu (<code>jj</code>)</strong>, <strong>Gerrit (<code>Change-Id</code>)</strong>, or <strong>Bitbucket</strong>.
      </td>
      <td width="33%">
        <h4><code>CODEOWNERS</code> &amp; Blast-Radius Risk</h4>
        Parses <code>.github/CODEOWNERS</code> to keep unrelated teams separated (<code>--respect-codeowners</code>) and tags slices <code>low</code> / <code>medium</code> / <code>high</code> risk based on DDL, security paths, removed symbols, and fan-in.
      </td>
    </tr>
  </tbody>
</table>

---

## Measured Benchmarks (`v0.4.0`)

Measured directly on the compiled `diffslice 0.4.0` release binary (`10,178,048` bytes / ~9.71 MiB, `rustc 1.96.1`, `git 2.56.1`, `node v22.23.5`, Windows `x86_64-pc-windows-msvc`). Reproduce via [`scripts/run_benchmarks.ps1`](scripts/run_benchmarks.ps1) — full methodology in [`BENCHMARKS.md`](BENCHMARKS.md).

| Scenario | Files / Units / Edges | Static Time (`v0.3.0` → `v0.4.0`) | Verified Slices | Oracle Runs / Cache Hits | Verified Time (`v0.3.0` → `v0.4.0`) | Lossless Proof |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| **Rust Real-World Dogfood** (`v0.1.0..v0.2.0`) | 31 / 48 / 430 | `11.34s` → **`1.82s` (6.2x)** | **4 / 4** | 6 runs · 1 hit | **19.99s** warm *(46.5s cold)* | Exact (`8078a24a`) |
| **TypeScript Monorepo** (`@acme/core` + barrel + `ImportLedger`) | 9 / 10 / 11 | `5.12s` → **`1.85s` (2.8x)** | **6 / 6** | 6 runs · 0 retries | `4.37s` → **`2.58s`** | Exact |
| **Python Backend** (Alembic chain + `ImportLedger`) | 7 / 8 / 6 | `3.38s` → **`1.90s` (1.8x)** | **6 / 6** | 6 runs · 0 retries | `5.00s` → **`3.80s`** | Exact |
| **Polyglot Monorepo** (TS + Py + Go + Docs, `--jobs 4`) | 8 / 8 / 3 | `3.46s` → **`1.59s` (2.2x)** | **5 / 5** | 7 runs · **8 hits (-53.3%)** | `3.13s` → **`2.00s`** | Exact |

```text
GitBatchSession Speedup (31-file Windows static plan):
  v0.3.0  ████████████████████████████████  11.34s (~240 git spawns)
  v0.4.0  █████                              1.82s (6.2x faster · persistent cat-file --batch + blob SHA cache)

Scoped Oracle Cache (3-language polyglot stack):
  Uncached ███████████████  15 runs
  v0.4.0   ███████           7 runs (8 skipped · -53.3% compiler invocations)
```

---

## System Architecture

```mermaid
flowchart LR
    subgraph Ingest["1. Git Ingestion (GitBatchSession)"]
        G1["git diff-tree / staged / uncommitted"]
        G2["Persistent cat-file --batch + imara-diff"]
    end

    subgraph Analyze["2. Pure-Rust Static Graph"]
        A1["AST + LexCursor (TS, Py, Go, Rust, JVM, .NET)"]
        A2["Strict GitOverlayFs + WorkspaceMap + SchemaCodegen"]
        A3["Preamble-Safe ImportLedger + Mixed-Hunk Split"]
        A4["Tarjan SCC DAG + CODEOWNERS & Risk Scorer"]
    end

    subgraph Verify["3. Oracle Turbo Fixpoint"]
        V1["Isolated Temp Worktree + Warm Cargo Cache"]
        V2["Scoped Fingerprints + Parallel --jobs Oracles"]
        V3["4-Move Repair (Pull -> Push -> O(log U) Bisect -> Coalesce)"]
    end

    subgraph Emit["4. Proof, Emit & Day-2"]
        E1["2-Pass BTreeMap Tree Proof: Slice_N == target"]
        E2["AST Narratives + Atomic git update-ref --stdin"]
        E3["8 Emitters + tui + absorb + restack + stdio mcp"]
    end

    G1 --> G2 --> A1 --> A2 --> A3 --> A4 --> V1 --> V2
    V2 -- "new errors" --> V3 --> V1
    V2 -- "0 new errors" --> E1 --> E2 --> E3
```

---

## Choose Your Quickstart

<table>
  <tbody>
    <tr valign="top">
      <td width="33%">
        <h4>1. Local CLI &amp; TUI</h4>
        <p>Plan, inspect, tune, emit, and maintain stacks without touching <code>git status</code>.</p>
<pre><code>diffslice plan main..HEAD
diffslice tui main..HEAD
diffslice apply main..HEAD \
  --emit git-stack \
  --prefix slice/billing
diffslice absorb --prefix slice/billing
diffslice restack --onto main</code></pre>
      </td>
      <td width="33%">
        <h4>2. GitHub Action (PR Comment)</h4>
        <p>Post an auto-updating stack plan with AST symbols, risk badges, and Mermaid DAG.</p>
<pre><code>- uses: actions/checkout@v4
  with: { fetch-depth: 0 }
- uses: byd3n1z/diffslice@v0.4.0
  with:
    max_loc: 300
    no_verify: true</code></pre>
      </td>
      <td width="33%">
        <h4>3. Native IDE MCP Server</h4>
        <p>Give Cursor, VS Code, Zed, or Claude Desktop deterministic PR stacking tools.</p>
<pre><code>diffslice init-skill \
  --target cursor,vscode,claude,codex

# Or add manually to mcp.json:
# "command": "diffslice",
# "args": ["mcp"]</code></pre>
      </td>
    </tr>
  </tbody>
</table>

---

## Ecosystem & MCP

All analyzers are **100% pure Rust** (zero `tree-sitter` C FFI) for single-command `cargo build --locked` portability across Linux, macOS, and Windows.

| Ecosystem | Pure-Rust Static Analysis & Resolution | Auto-Detected Compiler Oracle |
| :--- | :--- | :--- |
| **TypeScript / JavaScript** | `oxc_parser`, preamble-safe `ImportLedger`, strict `GitOverlayFs` (`oxc_resolver`), `WorkspaceMap` (`dist/` → `src/`, 1-hop barrel bridge) | `tsc -b --noEmit`, composite-safe `tsc -p`, or `tsc --noEmit` |
| **Python** | `rustpython-parser` (`if TYPE_CHECKING:`, `__future__`/docstring preambles), Alembic & Django chains, PEP 420 & `conftest.py` | `ty` → `pyright` → `basedpyright` → `mypy` → `ruff` + `--python-extra-cmd` |
| **Go** | `LexCursor` (`//go:build` preambles, backtick-safe), `ImportLedger`, `go.mod`/`go.work`, same-package coupling, `/cmd/` layer | `go test -run=^$ ./...` per affected module |
| **Rust** | `LexCursor` (`#![...]` preambles, `r#"..."#` raw strings, `mod`, `#[path]`, nested `use crate::{...}`, Cargo workspaces, `E0583` ordering) | `cargo check --all-targets --message-format=json` (isolated `.git/diffslice/cargo-target`) |
| **Java / Kotlin (JVM)** | `LexCursor` (`package`, `import`, static/wildcard imports, same-package peers), Gradle & Maven multi-module resolution | `./gradlew compileJava compileKotlin` or `mvn test-compile` |
| **C# / .NET** | `LexCursor` (`namespace`, `using`/`global using`, `@"..."`), `.csproj` `<ProjectReference>` dependency graph | `dotnet build --no-restore` (`CS0246`/`CS0103`/`CS0234`) |
| **Cross-Language Schemas** | `.proto` imports, `schema.prisma`, `.graphql` → `EdgeKind::SchemaCodegen` edges to generated client imports | Verified via downstream language oracles |
| **Any Other Language** | Layer heuristics + declarative `.diffslice.toml` `[[rules]]` + lossless synthesis | `--verify-cmd "<cmd>"` + Move 2.5 delta-debug bisection |

### Built-In MCP Tools (`diffslice mcp`) & 8 Forge Emitters

- **Emitters (`--emit`):** `git-stack` · `commits` · `gh-stack` · `glab-stack` · `graphite` (`gt track`/`gt submit`) · `jj` (`jj git import`) · `gerrit` (deterministic `Change-Id: I<40-hex>` + `refs/for/<base>`) · `bitbucket` (`bkt pr create`).
- **MCP Safety Contract:** `diffslice_plan` and `diffslice_explain` are strictly read-only; mutating tools (`diffslice_apply`, `diffslice_restack`, `diffslice_absorb`, `diffslice_undo`) reject calls unless `dry_run: true` or explicit `confirm: true` is passed.

---

## CLI & Configuration

<details>
<summary><strong>Installation Methods (Linux, macOS, Windows, Cargo, Homebrew, Completions)</strong></summary>

```bash
# Linux / macOS (SHA-256 verified)
curl -fsSL https://raw.githubusercontent.com/byd3n1z/diffslice/main/scripts/install.sh | bash

# Prebuilt binary via cargo-binstall
cargo binstall --git https://github.com/byd3n1z/diffslice diffslice

# Build from source (Rust 1.96+; pass --no-default-features for minimal headless build without TUI)
cargo install --git https://github.com/byd3n1z/diffslice --locked

# Shell completions (bash / zsh / fish / powershell / elvish)
diffslice completions zsh > ~/.zfunc/_diffslice
```

```powershell
# Windows PowerShell (SHA-256 verified)
irm https://raw.githubusercontent.com/byd3n1z/diffslice/main/scripts/install.ps1 | iex
diffslice completions powershell | Out-String | Invoke-Expression
```

Prebuilt archives (`x86_64` Linux/Windows, `arm64`/`x86_64` macOS), `SHA256SUMS.txt`, and `diffslice.rb` (Homebrew) are attached to every [GitHub Release](https://github.com/byd3n1z/diffslice/releases).

</details>

<details>
<summary><strong>Full Command Reference &amp; Deterministic Exit Codes</strong></summary>

| Command | Description |
| :--- | :--- |
| `diffslice plan [RANGE]` | Analyze, verify with compiler oracles, and output plan (`--format text\|json\|github-comment`, `--save-plan`, `-i`). |
| `diffslice apply [RANGE]` | Emit stack via `--emit git-stack\|commits\|gh-stack\|glab-stack\|graphite\|jj\|gerrit\|bitbucket` (`--from-plan`, `--submit`, `--signoff`). |
| `diffslice tui [RANGE]` | Interactive 3-pane `ratatui` stack studio (`[`/`]` move, `m`/`s` merge/split, `r` rename, `v` verify, `Enter` apply). |
| `diffslice absorb` | Route uncommitted or `--staged` review fixes into the owning stack layer, rebase upper slices, and verify (`--prefix`, `--dry-run`). |
| `diffslice restack` | Replay active stack onto `--onto <BASE>` or amended lower layer, verify every layer, and update refs atomically (`--dry-run`). |
| `diffslice mcp` | Run the pure-Rust stdio JSON-RPC 2.0 MCP server (`diffslice_plan`, `diffslice_explain`, `diffslice_apply`, `diffslice_restack`, `diffslice_absorb`, `diffslice_undo`). |
| `diffslice explain [RANGE]` | Inspect dependency rationale, surface Tarjan SCC cycles, and export `text`, `mermaid`, `dot`, or `json`. |
| `diffslice verify <BASE> <LAYERS>...` | Enforce linear Git ancestry and compiler checks across an existing stack (`--strict`). |
| `diffslice undo` | Atomically revert the last `apply`, `restack`, or `absorb` ref transaction (`--force`). |
| `diffslice clean` | Safely delete stale or merged `<prefix>/*` branches (`--merged`, `--base`, `--dry-run`). |
| `diffslice init-skill` | Install agent `SKILL.md` runbooks and IDE MCP configs (`--target claude,codex,cursor,vscode,zed,claude-desktop`). |

**Exit Codes:** `0` success · `2` oracle failure / empty diff · `3` lossless proof violation (`tree(Slice_N) != tree(target)`) · `4` Git / I/O / config error.

</details>

<details>
<summary><strong>Full <code>.diffslice.toml</code> Schema &amp; Sample Generated Commit Message</strong></summary>

```toml
max_loc = 300
max_slices = 6
branch_prefix = "slice"
commit_style = "conventional" # "conventional" | "slice"
colocate_tests = false
split_new_files = false
respect_codeowners = true
jobs = 4
oracle_timeout_secs = 120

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

```text
feat(billing): add computeTax

Symbol changes:
- Added: computeTax

Dependency rationale:
- Depends on Slice #1 (`01-types`) — imports `../types/invoice` -> src/types/invoice.ts (1 edge(s))

Layer: core (compiler-verified, +2/-0 LOC)
Risk: medium (touches public API)
Owners: @acme/billing

Stack (base: main):
- 1/2: 01-types (+2/-0)
- 2/2: 02-billing (+2/-0) <- current
```

</details>

---

<div align="center">

## Security, Benchmarks & License

[Benchmarks](BENCHMARKS.md) · [Changelog](CHANGELOG.md) · [Security Model](SECURITY.md) · [Contributing Guide](CONTRIBUTING.md)

Dual-licensed under either the **[MIT License](LICENSE-MIT)** or **[Apache License 2.0](LICENSE-APACHE)**, at your option.

</div>
