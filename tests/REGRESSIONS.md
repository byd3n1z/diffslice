# Regression fixtures for the 0.5 series

The baseline is DiffSlice 0.4.0 at `b0defe9` on Windows. These are observations from local throwaway repositories. No remote provider received a request. The right column names the executable contract in this checkout. Run `cargo test --locked --all-targets` with Git, Node and Cargo on PATH. Run again with `--no-default-features`.

| Case | Observed on 0.4.0 | Required outcome and test |
| --- | --- | --- |
| R01 | A reordered saved plan kept two verified labels even though the first tree failed an independent check. | Reject invalid dependency order and discard historical results. See `integration_tests::r01_r03`. |
| R02 | A README embedded by Rust was missing. One cache hit hid a compiler exit of 101. | Every clean tree containing the macro has the file, with cache on and off. See `oracle_regressions::r02`. |
| R03 | Unknown schema, empty slice, repeated IDs and edited counters survived import. | Reject invalid sets and source identities before ref updates. Reconstruct unambiguous legacy trees in `invariants_v05::v1_import` and `integration_tests::r01_r03`. |
| R04 | Rewriting only the tip lost two lower layers from discovery. | Discover all three, including across worktrees. See `stack_state::r04` and `lifecycle::r04`. |
| R05 | Preview succeeded and apply refused a branch collision. | Both paths reject the collision and agree on pruning. See `stack_state::r05`. |
| R06 | A personal branch appeared in a prefix cleanup preview. | Leave unmanaged branches alone. Undo recovers managed tips. See `stack_state::r06`. |
| R07 | A committed document survived exclusion. | Keep raw and effective targets, handle both sides of a rename. See `inputs::r07`. |
| R08 | Excluding untracked files also lost a staged addition. | Preserve staged additions, working edits and the original index bytes. See `inputs::r08`. |
| R09 | Editing checkout ownership changed three slices for the same commits. | Resolve metadata from the chosen tree. See `analysis_v05::manifests_and_owners` and `trusted_base_ownership`. |
| R10 | Repeating the same commit passed ancestry verification. | Reject duplicate layers. See `integration_tests::r10_r11_r12`. |
| R11 | One JSON spelling returned empty stdout for empty input. | All JSON spellings return one empty-diff envelope and exit 2. See `integration_tests::r10_r11_r12`. |
| R12 | An explicit check failed to override disabled verification. | Select the command supplied for this invocation. See `integration_tests::r10_r11_r12`. |
| R13 | A marker in a shell command appeared in a proposed PR comment. | Keep commands and opaque output private. See `oracle_regressions::r13`, `insights::historical_reports` and `scripts/test_action.py`. |
| R14 | An unrelated checkout yielded assignments despite a failed equality check. | Reject the unrelated HEAD without moving any refs. See `lifecycle::r14`. |

Use `cargo test --locked --test oracle_regressions r02` for a focused run. The names after `::` are test filters. [Shared fixtures](support/mod.rs) record refs, HEAD and the index. Thirty independent invocations compare the full ordered slices and their canonical plan ID. Generated graph tests replay seed `0xd1ff0500`. The field runner in [BENCHMARKS.md](../BENCHMARKS.md) additionally exports each checked Git tree through an independent index and runs the repository check in a separate directory.

After building, run `python scripts/test_transactions.py --bin target/debug/diffslice` in a terminal. The test interrupts a running check with SIGINT or a targeted Windows Ctrl+Break event, compares the complete ref and index snapshot, and races two writers for one stack. The Windows signal requires an interactive console. CI runs this script on Linux and macOS.
