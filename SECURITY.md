# Security Policy

## Supported Versions

| Version | Supported |
| :--- | :---: |
| `0.2.x` | Yes |
| `0.1.x` | Security fixes only |

## Security Model

DiffSlice operates locally on Git repositories:
- It never sends source code, diffs, or telemetry to any remote API or LLM service.
- `--verify-cmd`, `[[oracles]]`, and auto-detected compiler oracles (`tsc`, `ty`, `pyright`, `mypy`, `go test -run=^$`) execute locally inside an isolated OS temp-directory Git worktree. Only run `diffslice` on repositories you trust when oracle verification is enabled, or pass `--no-verify` for static read-only planning on untrusted repositories.
- Directory links (`node_modules`, configured `link_paths`) are verified as unlinked before removing the scratch worktree; if unlinking fails, directory deletion is aborted to protect repository dependencies.

## Reporting a Vulnerability

Please report security issues privately via GitHub Security Advisories rather than opening a public issue. Include reproduction steps and affected OS/Git versions.
