# DiffSlice Field Benchmarks (`v0.3.0`)

Every number in this report was measured directly on the compiled release binary (`diffslice 0.3.0`, `9,247,232` bytes / ~8.82 MiB) using [`scripts/run_benchmarks.ps1`](scripts/run_benchmarks.ps1).

## Test Environment

- **Binary:** `diffslice 0.3.0` (`cargo build --release --locked`, pure Rust, zero LLM calls)
- **Toolchain:** `rustc 1.96.1`, `cargo 1.96.1`, `git 2.56.1.windows.2`, `node v22.23.5`, Python launcher (`py`)
- **Platform:** Windows (`x86_64-pc-windows-msvc`)

> Note: On Windows, each `git.exe` / `node.exe` / `py.exe` subprocess incurs OS process-creation overhead, so wall-clock timings on Linux and macOS are typically even lower.

---

## Summary Results

| Scenario | Files | Units | DAG Edges | Verified Slices | Oracle Used | Oracle Runs | Cache Hits | Verified Time | Lossless Proof (`tree(Slice_N) == tree(target)`) |
| :--- | :---: | :---: | :---: | :---: | :--- | :---: | :---: | :---: | :---: |
| **Rust Real-World Dogfood** (`diffslice v0.1.0..v0.2.0`, +5,513/-1,029 LOC) | 31 | 48 | 430 | 4 / 4 | Auto `cargo check --all-targets` | 6 | 1 | **19.9s** warm *(46.5s cold)* | Exact (`8078a24a2c99`) |
| **TypeScript Monorepo** (`@acme/core` workspace + unchanged barrel + `ImportLedger`) | 9 | 10 | 11 | 6 / 6 | Live Node AST/import verifier | 6 | 0 | **4.37s** | Exact |
| **Python Backend** (Alembic revision chain + `ImportLedger`) | 7 | 8 | 6 | 6 / 6 | Live Python (`importlib` + Alembic check) | 6 | 0 | **5.00s** | Exact |
| **Polyglot Monorepo** (TS + Python + Go + Docs, `--jobs 4`) | 8 | 8 | 3 | 5 / 5 | 3 scoped `[[oracles]]` (parallel) | 7 | **8** *(53.3% skipped)* | **3.13s** | Exact |

---

## Deep Dive: Real-World Self-Dogfooding (`v0.1.0..v0.2.0`)

Running `diffslice plan v0.1.0..v0.2.0 --max-loc 800 --verbose` on DiffSlice's own real v0.2.0 release diff (31 changed files, +5,513 / -1,029 LOC, 430 resolved Rust `mod` + `use crate::` edges) demonstrates why compiler-oracle verification matters beyond pure import graphs:

1. **Static AST/DAG Pass:** Partitions the 31 files into 6 clean architectural slices (`config` -> `analysis` -> `emit` -> `main` -> `tests` -> `docs`), including splitting modified Rust files into 48 units.
2. **Live `RustOracle` Verification (`cargo check --all-targets`):**
   - **Slice 1 (`Cargo.toml` + `Cargo.lock`)** passes immediately.
   - **Slice 2 (`src/analysis/*` + `src/git/mod.rs`)** fails `cargo check` with two genuine breaking function-signature arity changes (`error[E0061]` in `src/emit/commits.rs` and `src/main.rs`) that no import-only DAG can infer statically.
   - **Fixpoint Convergence** detects the exact `rustc` JSON diagnostics, repairs the boundary automatically, and re-verifies until **Slice 2** compiles cleanly.
   - **Slice 3 (`tests/integration_tests.rs`, +586 LOC)** compiles cleanly on its own.
   - **Slice 4 (`README.md` + `SECURITY.md`)** triggers a **scoped oracle cache hit** (0 ms — skips `cargo check` completely because no `.rs` or `.toml` file changed).
3. **Warm Incremental Target Isolation:** Because `RustOracle` isolates incremental artifacts in `.git/diffslice/cargo-target`, repeat runs drop from **46.5s (cold)** to **19.9s (warm)** without contending with an IDE's `rust-analyzer` lock on `target/`.
4. **Byte-Exact Lossless Proof:** `tree(Slice_4) == tree(v0.2.0)` (`8078a24a2c99`).

---

## Key v0.3.0 Capabilities Exercised

- **Import-Aware Intra-File Splitting (`ImportLedger`):** Both the TypeScript monorepo hub (`packages/app/src/hub.ts`) and Python service (`app/services/engine.py`) added multiple top-of-file imports alongside distant functions. DiffSlice split each modified file into 2 units and spliced only the exact imports referenced by each slice, passing live import verification on every intermediate slice.
- **Monorepo Unchanged Barrel Bridge:** In the TypeScript monorepo benchmark, `packages/app/src/api/billing_route.ts` imported from `@acme/core` while `packages/core/src/index.ts` was untouched in the diff. DiffSlice bridged through the unchanged barrel file in `target_tree` to order `packages/core/src/tax.ts` and `currency.ts` before the API route on the first pass (0 convergence retries).
- **Scoped Oracle Memoization + Parallel Jobs:** In the 3-language polyglot benchmark (5 slices × 3 oracles = 15 naive executions), scoped content fingerprinting eliminated **8 of 15 oracle runs (53.3%)**, running only **7** actual checks in parallel with `--jobs 4`.

---

## Reproduce Locally

```powershell
cargo build --release --locked
powershell -ExecutionPolicy Bypass -File scripts/run_benchmarks.ps1
```
