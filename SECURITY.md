# Security Policy

## Supported Versions

| Version | Supported |
| :--- | :---: |
| `0.1.x` | Yes |

## Security Model

DiffSlice operates locally on Git repositories:
- It never sends source code, diffs, or telemetry to any remote API or LLM service.
- `--verify-cmd` and auto-detected compiler oracles (`tsc`, `ty`, `ruff`, `pyright`, `go`) execute locally inside an isolated detached Git worktree (`.git/diffslice/worktree`). Only run `diffslice` on repositories you trust when oracle verification is enabled, or pass `--no-verify` for static read-only planning on untrusted repositories.
- Directory links (`node_modules`) are unlinked prior to scratch worktree deletion so repository dependencies are never modified or deleted.

## Reporting a Vulnerability

Please report security issues privately via GitHub Security Advisories rather than opening a public issue. Include reproduction steps and affected OS/Git versions.
