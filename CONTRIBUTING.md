# Contributing to DiffSlice

Thank you for your interest in contributing to **DiffSlice**!

## Design Principles

1. **100% Pure Rust, Zero LLM Calls:** Keep core parsing, resolution, planning, and Git plumbing deterministic, fast, and free of external C toolchains or AI API calls.
2. **Lossless Proof First:** Every slicing change MUST preserve the invariant `tree(Slice_N) == tree(effective_target)` byte-for-byte (including CRLF/LF line endings, trailing newlines, file modes, renames, deletions, and binary files).
3. **Cross-Platform Safety:** All scratch worktree linking and cleanup must work on Linux, macOS, and Windows without administrator privileges.

## Local Development

```bash
# Format, lint, and run the full unit + integration test suite
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo test --locked --no-default-features --all-targets
python3 -m unittest discover -s scripts -p "test_*.py"
```

## Pull Request Checklist

- Add unit or integration tests under `tests/integration_tests.rs` covering any new behavior or bug fix.
- Verify `cargo clippy --locked --all-targets -- -D warnings` passes cleanly.
- Keep PRs focused (or use `diffslice` itself to split larger changes!).

## Local candidate checks

Run `cargo build --locked --release` with the desired toolchain. Use a separate target directory for each version. Test the version displayed by the packaged binary. These commands only use local inputs.

```sh
python3 scripts/test_package.py --binary target/release/diffslice
python3 scripts/demo.py --bin target/release/diffslice --pause
```

Use Python 3.11+ and append .exe on Windows. The demo creates a disposable Git repository, a small invoice stack, one review fix and an independent base change. It checks file dependencies with Python rather than invoking a TypeScript compiler. The script checks the final tree, rebases the whole stack and verifies that undo restores each previous tip. Omit --pause for the short uninterrupted demo.

To test a release archive, put the original archive and SHA256SUMS.txt in a directory, set DIFFSLICE_ARCHIVE_DIR to it, DIFFSLICE_VERSION to the explicit tag and DIFFSLICE_INSTALL_DIR to a new destination containing spaces. Run scripts/install.sh on Linux x64 or macOS x64/arm64. Use scripts/install.ps1 on Windows x64. The composite PR Action supports the Unix targets only. In local mode neither installer fetches the archive. Windows PATH changes require DIFFSLICE_ADD_TO_PATH=1.

CI uses the tagged commit for the test matrix and for all four packages. Run the [field protocol](BENCHMARKS.md) before claiming speed or coverage improvements. Keep the raw results with the candidate's review. A failing or incomplete field run blocks that claim. Verify the upgrade instructions against a legacy plan and a partial manifest before publishing. Release publication requires separate authorization.

## Licensing

By contributing to DiffSlice, you agree that your contributions will be dual-licensed under the [MIT License](LICENSE-MIT) and the [Apache License, Version 2.0](LICENSE-APACHE).
