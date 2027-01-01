# Security Policy

## Supported Versions

| Version | Supported |
| :--- | :---: |
| `0.4.x` | Yes |
| `0.3.x` | Security fixes only |
| `0.2.x` | No |
| `0.1.x` | No |

## Security Model

DiffSlice operates locally on Git repositories:
- It never sends source code, diffs, or telemetry to any remote API or LLM service.
- `--verify-cmd`, `[[oracles]]`, and auto-detected compiler oracles (`tsc`, `ty`, `pyright`, `mypy`, `go test -run=^$`, `cargo check`, `gradlew`/`mvn`, `dotnet build`) execute locally inside an isolated OS temp-directory Git worktree (with Rust compilation artifacts isolated under `.git/diffslice/cargo-target`). Only run `diffslice` on repositories you trust when oracle verification is enabled, or pass `--no-verify` for static read-only planning on untrusted repositories.
- Built-in MCP server (`diffslice mcp`) runs strictly over local stdio JSON-RPC and blocks mutating tools (`diffslice_apply`, `diffslice_restack`, `diffslice_absorb`, `diffslice_undo`) unless `confirm: true` is explicitly supplied.
- All branch mutations (`apply`, `restack`, `absorb`, `clean`, `undo`) execute atomically via `git update-ref --stdin`, refuse to overwrite checked-out branches, and record an undo manifest.
- Directory links (`node_modules`, configured `link_paths`) are verified as unlinked before removing the scratch worktree; if unlinking fails, directory deletion is aborted to protect repository dependencies.
- Release installers (`scripts/install.sh`, `scripts/install.ps1`) and the GitHub Action (`action.yml`) verify `SHA256SUMS.txt` checksums before extracting downloaded archives.

## Reporting a Vulnerability

Please report security issues privately via GitHub Security Advisories rather than opening a public issue. Include reproduction steps and affected OS/Git versions.
