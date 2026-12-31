use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use regex::Regex;

use crate::error::{DiffSliceError, Result};
use crate::oracle::{
    Diagnostic, Oracle, OracleOutcome, executable_exists, normalize_diag_path, snippet,
};

#[derive(Debug, Clone, Copy)]
enum PythonCheckerKind {
    Ty,
    Ruff,
    Pyright,
}

pub struct PythonOracle {
    kind: PythonCheckerKind,
    bin: PathBuf,
}

impl PythonOracle {
    /// Priority chain: Astral `ty` -> `ruff` (`F821,F401`) -> `pyright`.
    pub fn detect(repo_root: &Path) -> Option<Self> {
        let venv_bins: Vec<PathBuf> = [".venv", "venv"]
            .into_iter()
            .map(|v| {
                if cfg!(windows) {
                    repo_root.join(v).join("Scripts")
                } else {
                    repo_root.join(v).join("bin")
                }
            })
            .collect();

        let candidates = [
            (PythonCheckerKind::Ty, "ty"),
            (PythonCheckerKind::Ruff, "ruff"),
            (PythonCheckerKind::Pyright, "pyright"),
        ];

        for (kind, name) in candidates {
            let exe_name = if cfg!(windows) {
                format!("{name}.exe")
            } else {
                name.to_string()
            };
            for vbin in &venv_bins {
                let p = vbin.join(&exe_name);
                if p.is_file() {
                    return Some(Self { kind, bin: p });
                }
            }
            if executable_exists(name) {
                return Some(Self {
                    kind,
                    bin: PathBuf::from(name),
                });
            }
        }
        None
    }
}

impl Oracle for PythonOracle {
    fn name(&self) -> String {
        match self.kind {
            PythonCheckerKind::Ty => "ty check".to_string(),
            PythonCheckerKind::Ruff => "ruff check (F821,F401)".to_string(),
            PythonCheckerKind::Pyright => "pyright".to_string(),
        }
    }

    fn run(&self, worktree_root: &Path, root_venv: Option<&Path>) -> Result<OracleOutcome> {
        let start = Instant::now();
        let mut cmd = Command::new(&self.bin);
        cmd.current_dir(worktree_root)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env(
                "PYTHONPYCACHEPREFIX",
                worktree_root.join(".diffslice-pycache"),
            );

        if let Some(venv) = root_venv {
            cmd.env("VIRTUAL_ENV", venv);
        }

        match self.kind {
            PythonCheckerKind::Ty => {
                cmd.args(["check", "--output-format", "concise"]);
                if let Some(venv) = root_venv {
                    cmd.arg("--python").arg(venv);
                }
            }
            PythonCheckerKind::Ruff => {
                cmd.args([
                    "check",
                    "--select",
                    "F821,F401",
                    "--output-format",
                    "concise",
                    "--no-cache",
                ]);
            }
            PythonCheckerKind::Pyright => {
                if let Some(venv) = root_venv {
                    let py_exe = if cfg!(windows) {
                        venv.join("Scripts").join("python.exe")
                    } else {
                        venv.join("bin").join("python")
                    };
                    if py_exe.is_file() {
                        cmd.arg("--pythonpath").arg(py_exe);
                    }
                }
            }
        }

        let out = cmd.output().map_err(|e| {
            DiffSliceError::Oracle(format!("failed to execute {}: {e}", self.bin.display()))
        })?;

        let duration_ms = start.elapsed().as_millis();
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let diagnostics = parse_python_diagnostics(&combined, worktree_root);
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

pub fn parse_python_diagnostics(output: &str, worktree_root: &Path) -> Vec<Diagnostic> {
    // Matches `path.py:12:5: error[unresolved-reference] ...` (ty) and `path.py:12:5: F821 Undefined name ...` (ruff)
    let concise_re = Regex::new(
        r"^(.+?\.pyi?):(\d+):(\d+):\s+(?:(?:error|warning)\[([^\]]+)\]|([A-Z]\d+))\s+(.+)$",
    )
    .expect("valid regex");
    // Matches pyright output `  /path/file.py:12:5 - error: ... (reportUndefinedVariable)`
    let pyright_re =
        Regex::new(r"^\s*(.+?\.pyi?):(\d+):(\d+)\s+-\s+error:\s+(.+?)(?:\s+\(([^)]+)\))?$")
            .expect("valid regex");
    let sym_patterns = [
        Regex::new(r"Undefined name [`']([^`']+)[`']").expect("valid regex"),
        Regex::new(r"Unresolved import [`']([^`']+)[`']").expect("valid regex"),
        Regex::new(r"Name [`']([^`']+)[`'] is not defined").expect("valid regex"),
        Regex::new(r#"cannot import name ["']([^"']+)["']"#).expect("valid regex"),
        Regex::new(r#"has no attribute [`'"]([^`'"]+)[`'"]"#).expect("valid regex"),
        Regex::new(r#""([^"]+)" is not defined"#).expect("valid regex"),
    ];

    let mut diags = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(cap) = concise_re.captures(trimmed) {
            let file = normalize_diag_path(&cap[1], worktree_root);
            let code = cap
                .get(4)
                .or_else(|| cap.get(5))
                .map(|m| m.as_str().to_string())
                .unwrap_or_else(|| "py-error".to_string());
            let message = cap[6].trim().to_string();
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
        } else if let Some(cap) = pyright_re.captures(trimmed) {
            let file = normalize_diag_path(&cap[1], worktree_root);
            let message = cap[4].trim().to_string();
            let code = cap
                .get(5)
                .map(|m| m.as_str().to_string())
                .unwrap_or_else(|| "pyright".to_string());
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
    fn parses_ty_and_ruff_concise_errors() {
        let sample = "\
app/routes.py:14:9: error[unresolved-reference] Name `Invoice` is not defined
app/service.py:3:1: F821 Undefined name `compute_tax`
";
        let diags = parse_python_diagnostics(sample, Path::new("/repo"));
        assert_eq!(diags.len(), 2);
        assert_eq!(diags[0].file.as_deref(), Some("app/routes.py"));
        assert_eq!(diags[0].missing_symbol.as_deref(), Some("Invoice"));
        assert_eq!(diags[1].file.as_deref(), Some("app/service.py"));
        assert_eq!(diags[1].missing_symbol.as_deref(), Some("compute_tax"));
    }
}
