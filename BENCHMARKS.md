# Measuring DiffSlice

The test corpus is defined in [scripts/corpus.json](scripts/corpus.json). Full commit IDs identify the input pairs. A row in this manifest describes a test case, not a passing result. The historical tables cover earlier versions.

| Case | Revision pair | Prepared checkout | Independent check |
|---|---|---|---|
| diffslice | v0.1.0 → v0.2.0 | This repository with full history and cached Cargo dependencies | `cargo check --offline --all-targets` |
| zod | v3.22.3 → v3.22.4 | [Zod](https://github.com/colinhacks/zod), matching local dependencies, project compiler on PATH | `tsc --noEmit --pretty false -p configs/tsconfig.cjs.json` |
| fastapi | 0.111.0 → 0.111.1 | [FastAPI](https://github.com/fastapi/fastapi), Python environment with matching test dependencies | `python -m pytest -q tests/test_application.py tests/test_annotated.py` |
| gh | v2.57.0 → v2.58.0 | [GitHub CLI](https://github.com/cli/cli), Go toolchain and module cache populated | `go test -run=^$ <10 changed packages>` |

## 0.6.0 Windows field checks

One smoke run per profile on Windows 11 x64 using Git 2.56.1. Other tests ran concurrently. Durations in seconds describe this run only. Use the repeated-run protocol below to compare speed. The count in the final column applies independently to both checked profiles. Static runs checked the final tree only.

| Project | Tool | Static layers | Static (s) | Checks, cache off (s) | Checks, cache on (s) | Independently checked layers |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| byd3n1z/diffslice | cargo 1.96.1 | 6 | 6.23 | 68.75 | 58.66 | 5/5 |
| colinhacks/zod | Version 4.5.5 | 5 | 7.20 | 48.81 | 37.82 | 5/5 |
| fastapi/fastapi | pytest 7.4.4 | 6 | 4.39 | 87.39 | 152.14 | 6/6 |
| cli/cli | go version go1.22.6 windows/amd64 | 5 | 4.61 | 276.29 | 263.39 | 4/4 |

Windows executable SHA-256: 9003322bdca1ae6b23fdaeedcc53dffbf60d4ee51109d4a6a3d61c232ac62115. Both checked modes produced the same ordered tree IDs on every project.

## Run a trusted checkout

Only use projects and both revisions you trust. A compiler or test runner can execute project code. Use an isolated environment without credentials. Prepare dependencies separately. The runner does not clone repositories or provision environments. Zod uses the CommonJS build, excluding tests. Independent validation copies the prepared node_modules once per run. FastAPI runs two test modules. The Go check compiles all ten changed packages including their tests, without running test cases. Cargo and Go network fetches are disabled. Record your operating system, tool versions, environment lock and dependency preparation with any published result.

```sh
cargo build --locked --release
python3 scripts/field_bench.py --case diffslice --repo . --bin target/release/diffslice --out warm.json --runs 10
python3 scripts/field_bench.py --case diffslice --repo . --bin target/release/diffslice --out cold.json --runs 5 --cold
```

For a correctness pass, add `--smoke`. This skips warm-up, shares Go build artifacts across profiles, and still independently checks every verified tree. Do not use it to estimate performance. The TypeScript fixture uses TypeScript 4.5.5, @types/node 14.18.63, @types/benchmark 2.1.2, @types/lodash 4.14.191 and benchmark 2.1.4. The Python fixture uses Python 3.12 with pytest 7.4.4, httpx 0.27.0, pydantic 2.11.10, starlette 0.37.2, dirty-equals 0.6.0, trio 0.25.1, python-multipart 0.0.12, email-validator 2.2.0 and anyio 3.7.1. Use Go 1.22.6 and download the module dependencies at both revisions before switching offline.

Use Python 3.11 or newer. On Windows use the .exe path. To run another case, supply the matching case name and checkout path. Choose a fresh output file. The script refuses to overwrite previous results. A missing object, dependency, unsuccessful check, differing checked partition, or failed tree comparison makes the entire run incomplete. Do not include incomplete rows in performance claims.

The runner measures elapsed time outside the process in three profiles (static, verification without cache and verification with cache). Warm runs start with one unmeasured invocation. Cold runs use fresh Go and Cargo build directories, without resetting OS caches. Each checked slice must carry matching clean evidence. Its tree is checked out via a disposable index to a fresh directory and validated independently outside the timer. Raw samples include the tree IDs, counts, execution evidence and binary digest. Report medians and ranges. Use at least 20 warm runs for p95.

Compare on the same machine. Investigate static median regressions over 15% against v0.4.0 and checked regressions over 20% against the correct uncached profile. A fast false success is never a usable baseline. Use `python3 scripts/bench_scale.py <binary> [other-binary]` for generated scaling tests.

## Reading the older table

Only the first row below uses real repository history. The TypeScript and Python cases use generated fixtures with custom checks. The last case uses timed Node processes that return success to model scheduling. Older counts are historical totals and were not independently checked. The original timing columns mixed external static wall time and internal verification time. Compare only measurements made with the new protocol.

## Historical Windows results from v0.4.0

Every number in this report was measured directly on the compiled release binary (`diffslice 0.4.0`, `10,178,048` bytes / ~9.71 MiB, including the interactive Ratatui TUI and built-in MCP server) using [`scripts/run_benchmarks.ps1`](scripts/run_benchmarks.ps1).

## Test Environment

- **Binary:** `diffslice 0.4.0` (`cargo build --release --locked`, pure Rust, zero C FFI, zero LLM calls)
- **Toolchain:** `rustc 1.96.1`, `cargo 1.96.1`, `git 2.56.1.windows.2`, `node v22.23.5`, Python launcher (`py`)
- **Platform:** Windows (`x86_64-pc-windows-msvc`)

> Note: On Windows, each subprocess invocation incurs OS process-creation overhead, so wall-clock timings on Linux and macOS are typically even lower.

---

## Summary Results (`v0.4.0` vs. `v0.3.0`)

| Scenario | Files / Units / Edges | Static Time (`v0.3.0` -> `v0.4.0`) | Verified Slices | Oracle Runs / Cache Hits | Verified Time (`v0.3.0` -> `v0.4.0`) | Lossless Proof |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| **Rust Real-World Dogfood** (`diffslice v0.1.0..v0.2.0`, +5,513/-1,029 LOC) | 31 / 48 / 430 | `11.34s` -> **`1.82s` (6.2x faster)** | **4 / 4** | 6 runs · 1 hit | **19.99s** warm *(46.5s cold)* | Exact (`8078a24a2c99`) |
| **TypeScript Monorepo** (`@acme/core` + barrel + `ImportLedger`) | 9 / 10 / 11 | `5.12s` -> **`1.85s` (2.8x faster)** | **6 / 6** | 6 runs · 0 retries | `4.37s` -> **`2.58s`** | Exact |
| **Python Backend** (Alembic revision chain + `ImportLedger`) | 7 / 8 / 6 | `3.38s` -> **`1.90s` (1.8x faster)** | **6 / 6** | 6 runs · 0 retries | `5.00s` -> **`3.80s`** | Exact |
| **Polyglot Monorepo** (TS + Python + Go + Docs, `--jobs 4`) | 8 / 8 / 3 | `3.46s` -> **`1.59s` (2.2x faster)** | **5 / 5** | 7 runs · **8 hits (-53.3%)** | `3.13s` -> **`2.00s`** | Exact |

---

## What Changed in `v0.4.0` Plumbing (`GitBatchSession`)

In `v0.3.0`, extracting blobs and writing prefix trees spawned individual `git cat-file blob` and `git hash-object -w` processes per file across every slice (`~240+` spawns on the 31-file dogfood diff). `v0.4.0` replaces per-blob forks with:

1. A persistent `git cat-file --batch` pipe shared across diff extraction, `GitOverlayFs` virtual tree queries, and unchanged barrel lookups.
2. Content-addressed cross-slice blob SHA memoization seeded with `diff-tree` blob SHAs, eliminating redundant `git hash-object` writes for full-target and repeated intermediate blobs.

On the 31-file Windows dogfood diff (`v0.1.0..v0.2.0`), static `--no-verify` planning dropped from **`11,338 ms` to `1,818 ms` (6.24x speedup)** while preserving byte-exact lossless verification (`8078a24a2c99`).

---

## Deep Dive: Real-World Self-Dogfooding (`v0.1.0..v0.2.0`)

Running `diffslice plan v0.1.0..v0.2.0 --max-loc 800 --verbose` on DiffSlice's own 31-file (+5,513 / -1,029 LOC, 430 resolved Rust `mod` + `use crate::` edges) release diff:

1. **Static AST/DAG Pass (`1.82s`):** Partitions the 31 files into 6 clean architectural slices across 48 units.
2. **Live `RustOracle` Verification (`cargo check --all-targets`):**
   - **Slice 1 (`Cargo.toml` + `Cargo.lock`)** compiles cleanly.
   - **Slice 2 (`src/analysis/*` + `src/git/mod.rs`)** catches two genuine breaking function-signature arity changes (`error[E0061]` in `src/emit/commits.rs` and `src/main.rs`) that pure import graphs cannot detect statically, repairs the boundary automatically, and re-verifies cleanly.
   - **Slice 3 (`tests/integration_tests.rs`, +586 LOC)** compiles cleanly on its own.
   - **Slice 4 (`README.md` + `SECURITY.md`)** triggers a **scoped oracle cache hit** (`0 ms`).
3. **Byte-Exact Lossless Proof:** `tree(Slice_4) == tree(v0.2.0)` (`8078a24a2c99`).

---

## Historical runner (PowerShell on Windows)

```powershell
cargo build --release --locked
powershell -ExecutionPolicy Bypass -File scripts/run_benchmarks.ps1
```
