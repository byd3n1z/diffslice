# Contributing to DiffSlice

Thank you for your interest in contributing to **DiffSlice**!

## Design Principles

1. **100% Pure Rust, Zero LLM Calls:** Keep core parsing, resolution, planning, and Git plumbing deterministic, fast, and free of external C toolchains or AI API calls.
2. **Lossless Proof First:** Every slicing change MUST preserve the invariant `tree(Slice_N) == tree(HEAD)` byte-for-byte (including CRLF/LF line endings, trailing newlines, file modes, renames, deletions, and binary files).
3. **Cross-Platform Safety:** All scratch worktree linking and cleanup must work on Linux, macOS, and Windows without administrator privileges.

## Local Development

```bash
# Format, lint, and run the full unit + integration test suite
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

## Pull Request Checklist

- Add unit or integration tests under `tests/integration_tests.rs` covering any new behavior or bug fix.
- Verify `cargo clippy --all-targets -- -D warnings` passes cleanly.
- Keep PRs focused (or use `diffslice` itself to split larger changes!).

## Licensing

By contributing to DiffSlice, you agree that your contributions will be dual-licensed under the [MIT License](LICENSE-MIT) and the [Apache License, Version 2.0](LICENSE-APACHE).
