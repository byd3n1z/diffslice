pub mod custom;
pub mod python;
pub mod typescript;

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::analysis::ast::Language;
use crate::config::RuntimeConfig;
use crate::error::Result;
use crate::oracle::custom::CustomOracle;
use crate::oracle::python::PythonOracle;
use crate::oracle::typescript::TypeScriptOracle;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Diagnostic {
    pub file: Option<String>,
    pub code: Option<String>,
    pub missing_symbol: Option<String>,
    pub signature: String,
    pub raw_line: String,
}

#[derive(Debug, Clone)]
pub struct OracleOutcome {
    pub oracle_name: String,
    pub exit_code: i32,
    pub diagnostics: Vec<Diagnostic>,
    pub duration_ms: u128,
    pub raw_output_snippet: String,
}

impl OracleOutcome {
    pub fn passed_strict(&self) -> bool {
        self.exit_code == 0 && self.diagnostics.is_empty()
    }
}

pub trait Oracle: Send + Sync {
    fn name(&self) -> String;
    fn run(&self, worktree_root: &Path, root_venv: Option<&Path>) -> Result<OracleOutcome>;
}

/// Auto-detect and assemble the compiler/type-checker oracles applicable to this repository.
pub fn select_oracles(
    repo_root: &Path,
    detected_languages: &BTreeSet<Language>,
    cfg: &RuntimeConfig,
) -> (Vec<Box<dyn Oracle>>, Vec<String>) {
    let mut oracles: Vec<Box<dyn Oracle>> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    if cfg.no_verify {
        notes.push("Oracle verification disabled (`--no-verify`).".to_string());
        return (oracles, notes);
    }

    if let Some(cmd) = &cfg.verify_cmd {
        oracles.push(Box::new(CustomOracle::new("custom", cmd.clone())));
        return (oracles, notes);
    }

    if detected_languages.contains(&Language::TypeScript)
        || detected_languages.contains(&Language::JavaScript)
    {
        if let Some(ts) = TypeScriptOracle::detect(repo_root) {
            oracles.push(Box::new(ts));
        } else if repo_root.join("tsconfig.json").exists() {
            notes.push(
                "TypeScript files detected with tsconfig.json, but `tsc` was not found in node_modules/.bin or PATH."
                    .to_string(),
            );
        }
    }

    if detected_languages.contains(&Language::Python) {
        if let Some(py) = PythonOracle::detect(repo_root) {
            oracles.push(Box::new(py));
        } else {
            notes.push(
                "Python files detected, but none of `ty`, `ruff`, or `pyright` were found on PATH."
                    .to_string(),
            );
        }
        if let Some(extra) = &cfg.python_extra_cmd {
            oracles.push(Box::new(CustomOracle::new("python-extra", extra.clone())));
        }
    }

    if detected_languages.contains(&Language::Go)
        && repo_root.join("go.mod").exists()
        && executable_exists("go")
    {
        oracles.push(Box::new(CustomOracle::new(
            "go-build",
            "go build ./...".to_string(),
        )));
    }

    if oracles.is_empty() {
        notes.push(
            "No external compiler/type-checker oracle detected; slices will be verified by pure-Rust AST & lossless tree checks. Pass `--verify-cmd \"<cmd>\"` for full compiler gating."
                .to_string(),
        );
    }

    (oracles, notes)
}

pub fn executable_exists(bin: &str) -> bool {
    let probe = if cfg!(windows) { "where.exe" } else { "which" };
    Command::new(probe)
        .arg(bin)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn normalize_diag_path(raw: &str, worktree_root: &Path) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    let wt_norm = worktree_root.to_string_lossy().replace('\\', "/");
    let stripped = trimmed
        .strip_prefix(&wt_norm)
        .map(|s| s.trim_start_matches('/'))
        .unwrap_or(&trimmed);
    stripped.trim_start_matches("./").to_string()
}

pub fn snippet(text: &str, max_lines: usize) -> String {
    text.lines().take(max_lines).collect::<Vec<_>>().join("\n")
}
