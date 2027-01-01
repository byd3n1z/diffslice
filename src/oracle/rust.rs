use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use regex::Regex;
use serde_json::Value;

use crate::analysis::rust_resolver::discover_cargo_crates;
use crate::error::Result;
use crate::oracle::{
    Diagnostic, Oracle, OracleContext, OracleOutcome, OracleScope, Severity,
    find_executable_in_path, normalize_diag_path, run_command_with_timeout, snippet,
};

/// Native auto-detected Rust oracle executing `cargo check --all-targets --message-format=json`
/// with an isolated, warm shared target directory (avoiding IDE `rust-analyzer` lock contention
/// while keeping incremental slice checks fast).
pub struct RustOracle {
    cargo_bin: PathBuf,
    affected_packages: Vec<String>,
    label: String,
    scope: OracleScope,
}

impl RustOracle {
    pub fn detect(repo_root: &Path, changed_paths: &[String]) -> (Option<Self>, Vec<String>) {
        let mut notes = Vec::new();
        if !repo_root.join("Cargo.toml").is_file() {
            return (None, notes);
        }
        let Some(cargo_bin) = find_executable_in_path("cargo") else {
            notes.push(
                "Rust files detected with `Cargo.toml`, but `cargo` was not found on PATH."
                    .to_string(),
            );
            return (None, notes);
        };

        let crates = discover_cargo_crates(repo_root);
        let mut affected = BTreeSet::new();
        if crates.len() > 1 {
            for rel in changed_paths {
                let mut best: Option<&crate::analysis::rust_resolver::RustCrateRoot> = None;
                for c in &crates {
                    let matches = c.manifest_dir.is_empty()
                        || rel.starts_with(&format!("{}/", c.manifest_dir));
                    if matches && best.is_none_or(|b| c.manifest_dir.len() > b.manifest_dir.len()) {
                        best = Some(c);
                    }
                }
                if let Some(c) = best {
                    affected.insert(c.package_name.clone());
                }
            }
        }

        let affected_packages: Vec<String> = affected.into_iter().collect();
        let label = if affected_packages.is_empty() {
            "cargo check --all-targets".to_string()
        } else {
            format!("cargo check -p {}", affected_packages.join(","))
        };

        let scope = OracleScope {
            extensions: vec!["rs".into(), "toml".into()],
            manifest_names: vec!["cargo.toml".into(), "cargo.lock".into()],
            path_prefixes: Vec::new(),
        };

        (
            Some(Self {
                cargo_bin,
                affected_packages,
                label,
                scope,
            }),
            notes,
        )
    }
}

impl Oracle for RustOracle {
    fn name(&self) -> String {
        self.label.clone()
    }

    fn scope(&self) -> Option<&OracleScope> {
        Some(&self.scope)
    }

    fn run(&self, ctx: &OracleContext<'_>) -> Result<OracleOutcome> {
        let mut cmd = Command::new(&self.cargo_bin);
        cmd.current_dir(ctx.worktree_root).args([
            "check",
            "--all-targets",
            "--message-format=json",
        ]);
        for pkg in &self.affected_packages {
            cmd.args(["-p", pkg]);
        }

        // Use an isolated warm target dir under `.git/diffslice/cargo-target` so incremental
        // builds stay fast without contending with the developer's main `target/` or IDE lock.
        if std::env::var_os("CARGO_TARGET_DIR").is_none() {
            let target_dir = if let Ok(v) = std::env::var("DIFFSLICE_CARGO_TARGET_DIR") {
                PathBuf::from(v)
            } else {
                ctx.cargo_target_dir.to_path_buf()
            };
            let _ = std::fs::create_dir_all(&target_dir);
            cmd.env("CARGO_TARGET_DIR", target_dir);
        }

        let (exit_code, stdout, stderr, duration_ms) =
            run_command_with_timeout(cmd, ctx.timeout_secs, &self.label)?;
        let diagnostics = parse_cargo_json_diagnostics(&stdout, ctx.worktree_root);
        let raw_snippet = if stderr.trim().is_empty() {
            snippet(&stdout, 12)
        } else {
            snippet(&stderr, 12)
        };

        Ok(OracleOutcome {
            oracle_name: self.name(),
            exit_code,
            diagnostics,
            duration_ms,
            raw_output_snippet: raw_snippet,
        })
    }
}

/// Parse structured `--message-format=json` lines emitted by `cargo check` / `rustc`.
pub fn parse_cargo_json_diagnostics(stdout: &str, worktree_root: &Path) -> Vec<Diagnostic> {
    let sym_patterns = [
        (
            Regex::new(r"unresolved import [`']([^`']+)[`']").expect("valid regex"),
            true,
        ),
        (
            Regex::new(r"file not found for module [`']([^`']+)[`']").expect("valid regex"),
            true,
        ),
        (
            Regex::new(r"failed to resolve: use of (?:undeclared|unresolved) (?:crate or )?module [`']([^`']+)[`']")
                .expect("valid regex"),
            true,
        ),
        (
            Regex::new(r"cannot find (?:value|type|function|struct|enum|trait|macro|module) [`']([^`']+)[`']")
                .expect("valid regex"),
            false,
        ),
        (
            Regex::new(r"no (?:method|function or associated item) named [`']([^`']+)[`']")
                .expect("valid regex"),
            false,
        ),
    ];

    let mut diags = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if val.get("reason").and_then(Value::as_str) != Some("compiler-message") {
            continue;
        }
        let Some(msg_obj) = val.get("message") else {
            continue;
        };
        let level = msg_obj.get("level").and_then(Value::as_str).unwrap_or("");
        let severity = match level {
            "error" => Severity::Error,
            "warning" => Severity::Warning,
            _ => continue,
        };
        let message = msg_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if message.starts_with("aborting due to") || message.is_empty() {
            continue;
        }

        let code = msg_obj
            .get("code")
            .and_then(|c| c.get("code"))
            .and_then(Value::as_str)
            .map(ToString::to_string);

        let file = msg_obj
            .get("spans")
            .and_then(Value::as_array)
            .and_then(|spans| {
                spans
                    .iter()
                    .find(|s| s.get("is_primary").and_then(Value::as_bool) == Some(true))
                    .or_else(|| spans.first())
            })
            .and_then(|s| s.get("file_name"))
            .and_then(Value::as_str)
            .map(|f| normalize_diag_path(f, worktree_root));

        let (missing_symbol, is_mod) = sym_patterns
            .iter()
            .find_map(|(re, is_m)| {
                re.captures(&message).and_then(|c| c.get(1)).map(|m| {
                    let raw = m.as_str();
                    let sym = if *is_m {
                        raw.to_string()
                    } else {
                        raw.rsplit("::").next().unwrap_or(raw).to_string()
                    };
                    (Some(sym), *is_m)
                })
            })
            .unwrap_or((None, false));

        let is_module_error =
            is_mod || matches!(code.as_deref(), Some("E0432" | "E0433" | "E0583"));
        let sig_file = file.as_deref().unwrap_or("<cargo>");
        let sig_code = code.as_deref().unwrap_or("rustc");
        let signature = format!("{sig_file}|{sig_code}|{message}");
        let raw_line = format!("{sig_file}: {level}[{sig_code}]: {message}");

        diags.push(Diagnostic {
            file,
            code,
            severity,
            missing_symbol,
            is_module_error,
            signature,
            raw_line,
        });
    }

    diags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rustc_json_error_and_warning_messages() {
        let sample = r#"
{"reason":"compiler-message","message":{"message":"file not found for module `billing`","code":{"code":"E0583"},"level":"error","spans":[{"file_name":"src/lib.rs","is_primary":true}]}}
{"reason":"compiler-message","message":{"message":"unused variable: `x`","code":{"code":"unused_variables"},"level":"warning","spans":[{"file_name":"src/lib.rs","is_primary":true}]}}
{"reason":"compiler-message","message":{"message":"cannot find function `compute_tax` in this scope","code":{"code":"E0425"},"level":"error","spans":[{"file_name":"src/api.rs","is_primary":true}]}}
"#;
        let diags = parse_cargo_json_diagnostics(sample, Path::new("/repo"));
        assert_eq!(diags.len(), 3);
        assert_eq!(diags[0].severity, Severity::Error);
        assert!(diags[0].is_module_error);
        assert_eq!(diags[0].missing_symbol.as_deref(), Some("billing"));
        assert_eq!(diags[1].severity, Severity::Warning);
        assert_eq!(diags[2].missing_symbol.as_deref(), Some("compute_tax"));
        assert!(!diags[2].is_module_error);
    }
}
