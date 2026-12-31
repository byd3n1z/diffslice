use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use regex::Regex;

use crate::error::{DiffSliceError, Result};
use crate::oracle::{
    Diagnostic, Oracle, OracleOutcome, executable_exists, normalize_diag_path, snippet,
};

pub struct TypeScriptOracle {
    tsc_bin: PathBuf,
    label: String,
}

impl TypeScriptOracle {
    pub fn detect(repo_root: &Path) -> Option<Self> {
        if !repo_root.join("tsconfig.json").exists() {
            return None;
        }

        // Prefer project-local TypeScript (`node_modules/.bin/tsc`), which automatically picks up
        // TypeScript 7.x or 6.x configured by the repository.
        let local_name = if cfg!(windows) { "tsc.cmd" } else { "tsc" };
        let local_bin = repo_root.join("node_modules").join(".bin").join(local_name);
        if local_bin.is_file() {
            return Some(Self {
                tsc_bin: local_bin,
                label: "tsc (local)".to_string(),
            });
        }

        if executable_exists("tsc") {
            return Some(Self {
                tsc_bin: PathBuf::from(if cfg!(windows) { "tsc.cmd" } else { "tsc" }),
                label: "tsc (PATH)".to_string(),
            });
        }

        None
    }
}

impl Oracle for TypeScriptOracle {
    fn name(&self) -> String {
        self.label.clone()
    }

    fn run(&self, worktree_root: &Path, _root_venv: Option<&Path>) -> Result<OracleOutcome> {
        let start = Instant::now();
        let out = Command::new(&self.tsc_bin)
            .current_dir(worktree_root)
            .args(["--noEmit", "--pretty", "false", "--incremental", "false"])
            .output()
            .map_err(|e| {
                DiffSliceError::Oracle(format!("failed to execute {}: {e}", self.tsc_bin.display()))
            })?;

        let duration_ms = start.elapsed().as_millis();
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let diagnostics = parse_tsc_diagnostics(&combined, worktree_root);
        let exit_code = out.status.code().unwrap_or(1);

        Ok(OracleOutcome {
            oracle_name: self.name(),
            exit_code,
            diagnostics,
            duration_ms,
            raw_output_snippet: snippet(&combined, 12),
        })
    }
}

pub fn parse_tsc_diagnostics(output: &str, worktree_root: &Path) -> Vec<Diagnostic> {
    let line_re =
        Regex::new(r"^(.+?)\((\d+),(\d+)\):\s+error\s+(TS\d+):\s+(.+)$").expect("valid regex");
    let sym_patterns = [
        Regex::new(r"Cannot find name '([^']+)'").expect("valid regex"),
        Regex::new(r"has no exported member '([^']+)'").expect("valid regex"),
        Regex::new(r"Property '([^']+)' does not exist").expect("valid regex"),
        Regex::new(r"Cannot find module '([^']+)'").expect("valid regex"),
        Regex::new(r"Module '[^']+' declares '([^']+)' locally").expect("valid regex"),
    ];

    let mut diags = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(cap) = line_re.captures(trimmed) {
            let file = normalize_diag_path(&cap[1], worktree_root);
            let code = cap[4].to_string();
            let message = cap[5].trim().to_string();

            let missing_symbol = sym_patterns.iter().find_map(|re| {
                re.captures(&message)
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str().to_string())
            });

            let signature = format!("{file}|{code}|{message}");
            diags.push(Diagnostic {
                file: Some(file),
                code: Some(code),
                missing_symbol,
                signature,
                raw_line: trimmed.to_string(),
            });
        }
    }
    diags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tsc_missing_symbol_and_module_errors() {
        let sample = "\
src/api/routes.ts(14,22): error TS2304: Cannot find name 'InvoiceTotal'.
src/api/routes.ts(2,10): error TS2305: Module '\"../billing\"' has no exported member 'computeTax'.
src/api/routes.ts(3,20): error TS2307: Cannot find module '../models/invoice' or its corresponding type declarations.
";
        let diags = parse_tsc_diagnostics(sample, Path::new("/repo"));
        assert_eq!(diags.len(), 3);
        assert_eq!(diags[0].file.as_deref(), Some("src/api/routes.ts"));
        assert_eq!(diags[0].code.as_deref(), Some("TS2304"));
        assert_eq!(diags[0].missing_symbol.as_deref(), Some("InvoiceTotal"));
        assert_eq!(diags[1].missing_symbol.as_deref(), Some("computeTax"));
        assert_eq!(
            diags[2].missing_symbol.as_deref(),
            Some("../models/invoice")
        );
    }
}
