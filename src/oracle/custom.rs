#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use regex::Regex;

use crate::error::{DiffSliceError, Result};
use crate::oracle::{Diagnostic, Oracle, OracleOutcome, normalize_diag_path, snippet};

/// Universal `--verify-cmd` oracle that runs any user-supplied compiler/build/check command
/// inside the isolated scratch worktree.
pub struct CustomOracle {
    label: String,
    command: String,
}

impl CustomOracle {
    pub fn new(label: impl Into<String>, command: String) -> Self {
        Self {
            label: label.into(),
            command,
        }
    }
}

impl Oracle for CustomOracle {
    fn name(&self) -> String {
        format!("{}: `{}`", self.label, self.command)
    }

    fn run(&self, worktree_root: &Path, root_venv: Option<&Path>) -> Result<OracleOutcome> {
        let start = Instant::now();
        let mut cmd = build_shell_command(&self.command);

        cmd.current_dir(worktree_root)
            .env("PYTHONDONTWRITEBYTECODE", "1");
        if let Some(venv) = root_venv {
            cmd.env("VIRTUAL_ENV", venv);
        }

        let out = cmd.output().map_err(|e| {
            DiffSliceError::Oracle(format!(
                "failed to execute custom verify command `{}`: {e}",
                self.command
            ))
        })?;

        let duration_ms = start.elapsed().as_millis();
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let exit_code = out.status.code().unwrap_or(1);
        let diagnostics = if exit_code == 0 {
            Vec::new()
        } else {
            parse_generic_diagnostics(&combined, worktree_root)
        };

        Ok(OracleOutcome {
            oracle_name: self.name(),
            exit_code,
            diagnostics,
            duration_ms,
            raw_output_snippet: snippet(&combined, 12),
        })
    }
}

/// Extract generic `file:line(:col): message` diagnostics from Go, Rust, Python, GCC/Clang, or
/// custom scripts so Move 2 (Push Consumer) works even with `--verify-cmd`.
pub fn parse_generic_diagnostics(output: &str, worktree_root: &Path) -> Vec<Diagnostic> {
    let generic_re =
        Regex::new(r"^\s*(?:\./)?([A-Za-z0-9_./\\-]+\.[A-Za-z0-9]+):(\d+)(?::(\d+))?:\s+(.+)$")
            .expect("valid regex");
    let sym_re = Regex::new(
        r"(?:undefined|cannot find|not found|unresolved)[:\s]+[`']?([A-Za-z_][A-Za-z0-9_]*)[`']?",
    )
    .expect("valid regex");

    let mut diags = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(cap) = generic_re.captures(trimmed) {
            let file = normalize_diag_path(&cap[1], worktree_root);
            let msg = cap[4].trim().to_string();
            let missing_symbol = sym_re
                .captures(&msg)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().to_string());
            let signature = format!("{file}|custom|{msg}");
            diags.push(Diagnostic {
                file: Some(file),
                code: None,
                missing_symbol,
                signature,
                raw_line: trimmed.to_string(),
            });
        }
    }
    diags
}

#[cfg(windows)]
fn build_shell_command(command: &str) -> Command {
    let mut c = Command::new("cmd");
    // Use `raw_arg` on Windows so Rust's MSVC quoting does not mangle inner double quotes
    // inside user-provided `--verify-cmd` shell strings.
    c.arg("/C").raw_arg(command);
    c
}

#[cfg(not(windows))]
fn build_shell_command(command: &str) -> Command {
    let mut c = Command::new("sh");
    c.args(["-c", command]);
    c
}
