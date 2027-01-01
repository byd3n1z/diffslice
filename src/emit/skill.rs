use std::path::{Path, PathBuf};

use crate::error::{DiffSliceError, Result};

const SKILL_CONTENT: &str = r#"---
name: diffslice
description: Split large AI-generated PRs, branches, or working-tree diffs into smaller compiling, lossless Git, GitHub (`gh stack`), or GitLab (`glab`) PR stacks using deterministic pure-Rust AST + compiler-oracle verification (zero LLM tokens). Use when asked to "split PR", "break up large diff", "stack changes", "create stacked PRs", or clean up a multi-file branch before review.
---

# DiffSlice Operational Agent Runbook

`diffslice` deterministically splits large diffs into compiling, byte-for-byte lossless (`tree(Slice_N) == tree(target)`) Git stacks with zero LLM calls.

## When NOT to Use
- Small, single-concern diffs (< ~150 LOC) or changes already structured into clean atomic commits.
- Purely binary/asset updates or single-file rewrites where splitting adds review overhead.

## Mandatory Safety & Security Rules
1. **Prerequisite Check:** Verify `diffslice --version` is installed before running commands. Do not silently install binaries without user permission.
2. **Untrusted Repository Check:** Because compiler oracles and `.diffslice.toml` (`verify_cmd` / `[[oracles]]`) execute local shell commands, inspect `.diffslice.toml` first in unfamiliar repositories (or run with `--no-verify` for read-only static inspection).
3. **Two-Step Human Approval Gate:** ALWAYS run read-only `diffslice plan ... --json` first. Present the slice table, oracle verification status, warnings, and exact proposed branch names to the user and **wait for explicit approval** before running `apply`, `git push`, or `--submit` / `--open`.
4. **Never Silently Bypass Verification:** NEVER append `--no-verify` to make a failing command exit 0 unless the user explicitly asks for a static unverified split.
5. **Never Clobber Active or Existing Branches:** Detect the real base branch (`git symbolic-ref --short refs/remotes/origin/HEAD` or ask the user) instead of blindly assuming `main`. Always pick a task-specific prefix (`--prefix slice/<topic>`, NOT a reused `slice/feature`), never pass `--force` without asking, and never target the currently checked-out branch.
6. **Untracked-File Guardrail for `--uncommitted`:** Run `git status --short` BEFORE using `--uncommitted`. If untracked scratch files, logs, or `.env` files exist, pass `--no-untracked`, `--staged`, or `--exclude <path>` so secrets never leak into commits. Never run `git reset --hard` on the user's working tree after slicing.

## MCP preview and approval

- Use `diffslice_plan` or `diffslice_explain` to inspect. MCP defaults to static planning. A server operator can trust one repository by setting `DIFFSLICE_MCP_TRUSTED_REPO` to its exact root before starting the server. Only then use `no_verify: false` for checks from trusted local configuration. Never supply arbitrary shell commands as tool inputs.
- Before a local change, send the specific mutation tool `dry_run: true` with the intended arguments, including explicit `no_verify: true` for intentionally static operations or `no_verify: false` for checked operations. The undo tool needs no verification argument.
- Show the complete preview and obtain approval. In the same connection, repeat that tool with identical arguments, `dry_run: false`, `confirm: true` and the returned `preview_id`. A preview expires after 120 seconds and can be consumed only once. A new preview replaces the previous one.
- A stale, rejected or changed operation needs fresh preview and approval. No MCP tool submits to a remote forge.

## Standard Workflow

### Step 1 — Plan & Inspect JSON Output (Read-Only)
```bash
# Committed feature branch (always pass --json so you can verify fields programmatically)
diffslice plan <base>..HEAD --max-loc 300 --json

# Uncommitted working-tree edits (after checking `git status --short`)
diffslice plan --uncommitted --no-untracked --json
# Or only staged changes:
diffslice plan --staged --json
```

**Mandatory JSON Checks Before Presenting the Plan:**
- `report.oracles_used` & `report.oracle_runs`: **NEVER claim slices are compiler-verified if `oracles_used` is empty (`STATIC`) or `oracle_runs == 0`**, or if `report.notes` warns about `ruff`-only fallback. Discover the repo's real check command and re-run with `--verify-cmd`.
- `report.slices[].verified` & `report.lossless_verified`: Confirm every slice is `true`.
- `report.slices.len()`: If the diff collapsed to `1` slice, inspect `report.events` (cycles, missing oracle parser, tight dependency coupling) and explain why instead of silently emitting a 1-slice stack.
- `range.dirty_warning`, `range.untracked_included`, and `report.notes`: Surface every warning to the user.

### Language & Monorepo Oracle Recipes
- **TypeScript / Turborepo Monorepo:** Run codegen (`prisma generate`, `graphql-codegen`) first if required; if root `tsconfig.json` is absent or uses custom scripts, pass `--verify-cmd "pnpm turbo typecheck"` (or configure `link_paths` in `.diffslice.toml`).
- **Python (FastAPI / Django / `uv`):** Prefer `ty`, `pyright`, or `mypy`. Add `--python-extra-cmd "pytest --collect-only"` (or `--verify-cmd "uv run ty check && uv run pytest --collect-only"`) to validate imports and fixtures. If Alembic/Django/SQL migrations are present, verify in the plan that migrations land before ORM models/queries and `down_revision` chains are intact.
- **Go:** Default oracle runs `go test -run=^$ ./...` (compiles both packages and `*_test.go`). For custom builds or tags, pass `--verify-cmd "go test -tags=... -run=^$ ./..."`.
- **Rust:** Auto-detected natively (`cargo check --all-targets --message-format=json`, using an isolated warm target dir under `.git/diffslice/cargo-target`, with AST `mod` / `use crate::` / workspace dependency awareness).
- **Java / Kotlin & C# / .NET:** Auto-detected via Gradle/Maven (`gradlew`/`mvn`) and `dotnet build --no-restore`, plus cross-language `.proto` / `schema.prisma` / `.graphql` dependency edges.
- **Large Newly Added Files:** Pass `--split-new-files` to progressively split oversized newly created files along AST declaration boundaries.
- **Day-2 Stack Lifecycle (`absorb` & `restack`):** Preview `diffslice absorb --prefix slice/<topic> --dry-run` from detached HEAD at the current stack tip to route working-tree review fixes directly into the owning stack layer and rebase upper slices cleanly, or `diffslice restack --onto main --dry-run` after upstream merges.
- **Interactive TUI & MCP Server:** Launch `diffslice tui` (`plan -i`) for visual slice editing, or configure `diffslice mcp` in Cursor / VS Code / Zed / Claude Desktop for native MCP tool calls.
- **Debugging Couplings & Cycles:** Run `diffslice explain <base>..HEAD` (or `--path <file> --format mermaid`) whenever files stay glued together or collapse into fewer slices than expected.
- **Cleaning Merged Stack Branches:** Run `diffslice clean --prefix slice/<topic> --merged --dry-run` before removing merged branches.

### Step 2 — Optional Plan-Edit-Apply & Materialization (After User Approval)
To customize commit titles, save a plan. The loader validates it and reruns checks. Historical verification is not authorization to write.
```bash
diffslice plan <base>..HEAD --save-plan /tmp/diffslice-plan.json --json
# (Optionally edit `custom_title` / `custom_body` in the JSON file to match repo conventions)
diffslice apply --from-plan /tmp/diffslice-plan.json --emit git-stack --prefix slice/<topic> --json
```

Choose the right `--emit` backend:
- **Default / Offline / Any Forge:** `--emit git-stack --prefix slice/<topic>`
- **External Fork PRs (`origin != upstream`):** `--emit commits --branch feat/<topic>-clean` (avoids `github/gh-stack#46`)
- **Same-Repo GitHub Teams (`gh stack`):** `--emit gh-stack --prefix slice/<topic>` (only add `--submit` / `--open` with explicit user consent)
- **GitLab Teams (`glab`):** `--emit glab-stack --prefix slice/<topic>` (only add `--submit` with explicit user consent; defaults to `--draft`)

### Step 3 — Post-Apply Verification & Undo
- Validate any existing stack before pushing (or in CI):
  ```bash
  diffslice verify <base> <branch-1> <branch-2> ... --json
  ```
- Undo the last `diffslice apply` atomically if needed:
  ```bash
  diffslice undo
  ```
- **Commit / PR Polish:** `diffslice` defaults to Conventional Commits (`--commit-style conventional`). Embed `emit.stack_markdown` into PR/MR descriptions, and if the repo requires GPG signing or DCO, `diffslice` honors `commit.gpgsign` and supports `--signoff` / `--gpg-sign`.

## Deterministic Exit Codes & Recovery Playbook
- `0` — Success.
- `2` — Oracle failure or empty diff: fix target compilation errors first (check `range.dirty_warning` if empty diff). Never silently add `--no-verify`.
- `3` — Lossless tree SHA mismatch (`tree(Slice_N) != tree(target)`): **HARD STOP immediately** and report the bug. Never force-emit.
- `4` — Git, environment, branch-collision, or config error: inspect JSON `error.message`; check checked-out branches, `.diffslice.toml`, or missing CLI tools (`gh`, `glab`, `git`).
"#;

pub fn validate_skill_target(target: &str) -> Result<String> {
    let trimmed = target.trim().to_ascii_lowercase();
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(DiffSliceError::Config(format!(
            "invalid `--target` value `{target}`: only ASCII letters, digits, `-`, and `_` are allowed"
        )));
    }
    Ok(trimmed)
}

pub fn skill_markdown() -> &'static str {
    SKILL_CONTENT
}

/// Install ready-to-use agent skill definitions for Claude Code and/or Codex CLI.
pub fn write_agent_skills(
    repo_root: &Path,
    targets: &[String],
    force: bool,
    global: bool,
) -> Result<Vec<PathBuf>> {
    let base_root = if global {
        user_home_dir().ok_or_else(|| {
            DiffSliceError::Environment(
                "could not resolve user home directory for `--global`".to_string(),
            )
        })?
    } else {
        repo_root.to_path_buf()
    };

    let mut destinations: Vec<(PathBuf, String)> = Vec::new();
    for raw_target in targets {
        let target = validate_skill_target(raw_target)?;
        let (rel, content) = match target.as_str() {
            "claude" | "claude-code" => (
                PathBuf::from(".claude/skills/diffslice/SKILL.md"),
                SKILL_CONTENT.to_string(),
            ),
            "codex" | "agents" => (
                PathBuf::from(".agents/skills/diffslice/SKILL.md"),
                SKILL_CONTENT.to_string(),
            ),
            "cursor" => (
                PathBuf::from(".cursor/mcp.json"),
                mcp_config_json("mcpServers"),
            ),
            "vscode" | "copilot" => (
                PathBuf::from(".vscode/mcp.json"),
                mcp_config_json("servers"),
            ),
            "zed" => (
                PathBuf::from(".zed/settings.json"),
                mcp_config_json("context_servers"),
            ),
            "claude-desktop" => (
                PathBuf::from("claude_desktop_config.json"),
                mcp_config_json("mcpServers"),
            ),
            other => (
                PathBuf::from(format!(".{other}/skills/diffslice/SKILL.md")),
                SKILL_CONTENT.to_string(),
            ),
        };
        let abs = base_root.join(rel);
        if abs.exists() && !force {
            return Err(DiffSliceError::Config(format!(
                "refusing to overwrite existing skill/MCP config `{}` (pass `--force` to overwrite or `--print` to preview)",
                abs.display()
            )));
        }
        destinations.push((abs, content));
    }

    let mut written = Vec::with_capacity(destinations.len());
    for (abs, content) in destinations {
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&abs, content)?;
        written.push(abs);
    }
    Ok(written)
}

fn mcp_config_json(root_key: &str) -> String {
    format!(
        "{{\n  \"{root_key}\": {{\n    \"diffslice\": {{\n      \"command\": \"diffslice\",\n      \"args\": [\"mcp\"]\n    }}\n  }}\n}}\n"
    )
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}
