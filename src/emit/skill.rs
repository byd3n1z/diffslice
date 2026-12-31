use std::path::{Path, PathBuf};

use crate::error::Result;

const SKILL_CONTENT: &str = r#"---
name: diffslice
description: Split large AI-generated diffs or branches into compiling, lossless Git or gh-stack PR layers using deterministic AST + compiler-oracle verification (zero LLM tokens).
---

# DiffSlice Workflow

Use `diffslice` whenever a feature branch or uncommitted AI change exceeds ~300 lines across multiple files and should be reviewed as a clean stack of smaller compiling PRs.

## Commands

1. **Preview a compiler-verified split plan (read-only):**
   ```bash
   diffslice plan main..HEAD --max-loc 300 --json
   ```
   For uncommitted changes in the working tree:
   ```bash
   diffslice plan --uncommitted --json
   ```

2. **Materialize local stacked Git branches (default, works everywhere):**
   ```bash
   diffslice apply main..HEAD --emit git-stack --prefix slice/feature
   ```

3. **Materialize atomic compiling commits on a single branch (fork PRs):**
   ```bash
   diffslice apply main..HEAD --emit commits --branch feat/clean-stack
   ```

4. **Materialize and register a native GitHub stack (`gh stack`):**
   ```bash
   diffslice apply main..HEAD --emit gh-stack --prefix slice/feature
   ```

## Guarantees
- Zero LLM calls: 100% deterministic pure-Rust AST & module graph analysis.
- Every intermediate slice is verified against the project's compiler/type-checker (`tsc`, `ty`, `ruff`, `pyright`, `go build`, or custom `--verify-cmd`).
- Lossless invariant: final slice Git tree SHA is strictly proved equal to target `HEAD`.
"#;

/// Install ready-to-use agent skill definitions for Claude Code and/or Codex CLI.
pub fn write_agent_skills(repo_root: &Path, targets: &[String]) -> Result<Vec<PathBuf>> {
    let mut written = Vec::new();
    for target in targets {
        let rel = match target.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => PathBuf::from(".claude/skills/diffslice/SKILL.md"),
            "codex" | "agents" => PathBuf::from(".agents/skills/diffslice/SKILL.md"),
            other => PathBuf::from(format!(".{other}/skills/diffslice/SKILL.md")),
        };
        let abs = repo_root.join(rel);
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&abs, SKILL_CONTENT)?;
        written.push(abs);
    }
    Ok(written)
}
