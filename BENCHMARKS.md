# DiffSlice Field Benchmarks (`v0.4.0`)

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

## Reproduce Locally

```powershell
cargo build --release --locked
powershell -ExecutionPolicy Bypass -File scripts/run_benchmarks.ps1
```
