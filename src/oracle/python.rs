use std::path::{Path, PathBuf};
use std::process::Command;

use regex::Regex;

use crate::error::Result;
use crate::oracle::{
    Diagnostic, Oracle, OracleContext, OracleOutcome, OracleScope, Severity,
    find_executable_in_path, normalize_diag_path, run_command_with_timeout, snippet, strip_ansi,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PythonCheckerKind {
    Ty,
    Pyright,
    BasedPyright,
    Mypy,
    Ruff,
}

impl PythonCheckerKind {
    fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "ty" => Some(Self::Ty),
            "pyright" => Some(Self::Pyright),
            "basedpyright" => Some(Self::BasedPyright),
            "mypy" => Some(Self::Mypy),
            "ruff" => Some(Self::Ruff),
            _ => None,
        }
    }

    fn bin_name(self) -> &'static str {
        match self {
            Self::Ty => "ty",
            Self::Pyright => "pyright",
            Self::BasedPyright => "basedpyright",
            Self::Mypy => "mypy",
            Self::Ruff => "ruff",
        }
    }
}

pub struct PythonOracle {
    kind: PythonCheckerKind,
    bin: PathBuf,
    scope: OracleScope,
}

impl PythonOracle {
    /// Priority chain puts real static type-checkers BEFORE lint-only fallback:
    /// `ty` -> `pyright` -> `basedpyright` -> `mypy` -> `ruff` (with explicit warning).
    pub fn detect(
        repo_root: &Path,
        preferred: Option<&str>,
    ) -> std::result::Result<(Option<Self>, Vec<String>), String> {
        let mut notes = Vec::new();
        let mut venv_bins: Vec<PathBuf> = Vec::new();
        for env_key in ["VIRTUAL_ENV", "UV_PROJECT_ENVIRONMENT"] {
            if let Ok(val) = std::env::var(env_key) {
                let root = PathBuf::from(val.trim());
                venv_bins.push(if cfg!(windows) {
                    root.join("Scripts")
                } else {
                    root.join("bin")
                });
            }
        }
        for v in [".venv", "venv"] {
            venv_bins.push(if cfg!(windows) {
                repo_root.join(v).join("Scripts")
            } else {
                repo_root.join(v).join("bin")
            });
        }

        let order: Vec<PythonCheckerKind> = if let Some(pref) = preferred {
            if let Some(kind) = PythonCheckerKind::from_name(pref) {
                vec![kind]
            } else {
                return Err(format!(
                    "Unknown `python_checker = \"{pref}\"` in .diffslice.toml (expected: ty, pyright, basedpyright, mypy, ruff)."
                ));
            }
        } else {
            vec![
                PythonCheckerKind::Ty,
                PythonCheckerKind::Pyright,
                PythonCheckerKind::BasedPyright,
                PythonCheckerKind::Mypy,
                PythonCheckerKind::Ruff,
            ]
        };

        for kind in order {
            let name = kind.bin_name();
            if let Some(bin) = find_python_tool(&venv_bins, name) {
                if kind == PythonCheckerKind::Ruff {
                    notes.push(
                        "Python oracle fell back to `ruff` (lint-only F821/F401), which does NOT verify missing module imports. Install `ty`, `pyright`, or `mypy`, or pass `--python-extra-cmd \"pytest --collect-only\"`."
                            .to_string(),
                    );
                }
                let scope = OracleScope {
                    extensions: vec!["py".into(), "pyi".into()],
                    manifest_names: vec![
                        "pyproject.toml".into(),
                        "setup.py".into(),
                        "setup.cfg".into(),
                        "pyrightconfig.json".into(),
                        "mypy.ini".into(),
                        "ruff.toml".into(),
                    ],
                    path_prefixes: Vec::new(),
                };
                return Ok((Some(Self { kind, bin, scope }), notes));
            }
        }

        notes.push(
            "Python files detected, but none of `ty`, `pyright`, `basedpyright`, `mypy`, or `ruff` were found in venv or PATH."
                .to_string(),
        );
        Ok((None, notes))
    }
}

fn find_python_tool(venv_bins: &[PathBuf], name: &str) -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    for vbin in venv_bins {
        let p = vbin.join(&exe_name);
        if p.is_file() {
            return Some(p);
        }
        if cfg!(windows) {
            let cmd_p = vbin.join(format!("{name}.cmd"));
            if cmd_p.is_file() {
                return Some(cmd_p);
            }
        }
    }
    find_executable_in_path(name)
}

impl Oracle for PythonOracle {
    fn name(&self) -> String {
        match self.kind {
            PythonCheckerKind::Ty => "ty check".to_string(),
            PythonCheckerKind::Pyright => "pyright".to_string(),
            PythonCheckerKind::BasedPyright => "basedpyright".to_string(),
            PythonCheckerKind::Mypy => "mypy".to_string(),
            PythonCheckerKind::Ruff => "ruff check (F821,F401)".to_string(),
        }
    }

    fn scope(&self) -> Option<&OracleScope> {
        Some(&self.scope)
    }

    fn run(&self, ctx: &OracleContext<'_>) -> Result<OracleOutcome> {
        let mut cmd = Command::new(&self.bin);
        cmd.current_dir(ctx.worktree_root)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            // Keep pycache OUTSIDE the worktree so tests/tools inspecting the tree stay clean!
            .env("PYTHONPYCACHEPREFIX", ctx.pycache_dir);

        if let Some(venv) = ctx.root_venv {
            cmd.env("VIRTUAL_ENV", venv);
        }

        match self.kind {
            PythonCheckerKind::Ty => {
                cmd.args(["check", "--output-format", "concise"]);
                if let Some(venv) = ctx.root_venv {
                    cmd.arg("--python").arg(venv);
                }
            }
            PythonCheckerKind::Pyright | PythonCheckerKind::BasedPyright => {
                if let Some(venv) = ctx.root_venv {
                    let py_exe = venv_python_exe(venv);
                    if py_exe.is_file() {
                        cmd.arg("--pythonpath").arg(py_exe);
                    }
                }
            }
            PythonCheckerKind::Mypy => {
                cmd.args([
                    "--no-error-summary",
                    "--show-error-codes",
                    "--no-incremental",
                    ".",
                ]);
                if let Some(venv) = ctx.root_venv {
                    let py_exe = venv_python_exe(venv);
                    if py_exe.is_file() {
                        cmd.arg("--python-executable").arg(py_exe);
                    }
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
        }

        let label = self.name();
        let (exit_code, stdout, stderr, duration_ms) =
            run_command_with_timeout(cmd, ctx.timeout_secs, &label)?;
        let combined = strip_ansi(&format!("{stdout}\n{stderr}"));
        let diagnostics = parse_python_diagnostics(&combined, ctx.worktree_root);

        Ok(OracleOutcome {
            oracle_name: label,
            exit_code,
            diagnostics,
            duration_ms,
            raw_output_snippet: snippet(&combined, 12),
        })
    }
}

fn venv_python_exe(venv: &Path) -> PathBuf {
    if cfg!(windows) {
        venv.join("Scripts").join("python.exe")
    } else {
        venv.join("bin").join("python")
    }
}

pub fn parse_python_diagnostics(output: &str, worktree_root: &Path) -> Vec<Diagnostic> {
    // Matches `ty` (`path.py:12:5: error[code] msg` / `warning[code] msg`) and `ruff` (`path.py:12:5: F821 msg`)
    let concise_re = Regex::new(
        r"^(.+?\.pyi?):(\d+):(\d+):\s+(?:(error|warning)\[([^\]]+)\]|([A-Z]\d+))\s+(.+)$",
    )
    .expect("valid regex");
    // Matches pyright/basedpyright (`path.py:12:5 - error: msg (reportMissingImports)`)
    let pyright_re = Regex::new(
        r"^\s*(.+?\.pyi?):(\d+):(\d+)\s+-\s+(error|warning):\s+(.+?)(?:\s+\(([^)]+)\))?$",
    )
    .expect("valid regex");
    // Matches mypy (`path.py:12: error: msg  [import-not-found]`)
    let mypy_re =
        Regex::new(r"^(.+?\.pyi?):(\d+)(?::\d+)?:\s+(error|warning):\s+(.+?)(?:\s+\[([^\]]+)\])?$")
            .expect("valid regex");

    let sym_patterns = [
        (
            Regex::new(r"Undefined name [`']([^`']+)[`']").expect("valid regex"),
            false,
        ),
        (
            Regex::new(r"Unresolved import [`']([^`']+)[`']").expect("valid regex"),
            true,
        ),
        (
            Regex::new(r"Cannot resolve imported module [`']([^`']+)[`']").expect("valid regex"),
            true,
        ),
        (
            Regex::new(r#"Import ["']([^"']+)["'] could not be resolved"#).expect("valid regex"),
            true,
        ),
        (
            Regex::new(r#"["']([^"']+)["'] is unknown import symbol"#).expect("valid regex"),
            false,
        ),
        (
            Regex::new(
                r#"Cannot find implementation or library stub for module named ["']([^"']+)["']"#,
            )
            .expect("valid regex"),
            true,
        ),
        (
            Regex::new(r#"ModuleNotFoundError: No module named ['"]([^'"]+)['"]"#)
                .expect("valid regex"),
            true,
        ),
        (
            Regex::new(r"Name [`']([^`']+)[`'] is not defined").expect("valid regex"),
            false,
        ),
        (
            Regex::new(r#"cannot import name ["']([^"']+)["']"#).expect("valid regex"),
            false,
        ),
        (
            Regex::new(r#"has no attribute [`'"]([^`'"]+)[`'"]"#).expect("valid regex"),
            false,
        ),
        (
            Regex::new(r#""([^"]+)" is not defined"#).expect("valid regex"),
            false,
        ),
    ];

    let extract_sym = |message: &str, code: &str| -> (Option<String>, bool) {
        let (sym, is_m) = sym_patterns
            .iter()
            .find_map(|(re, is_m)| {
                re.captures(message)
                    .and_then(|c| c.get(1))
                    .map(|m| (Some(m.as_str().to_string()), *is_m))
            })
            .unwrap_or((None, false));
        let is_mod = is_m
            || code.contains("import")
            || code.contains("MissingImports")
            || code.contains("unresolved-import");
        (sym, is_mod)
    };

    let mut diags = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(cap) = concise_re.captures(trimmed) {
            let file = normalize_diag_path(&cap[1], worktree_root);
            let severity = match cap.get(4).map(|m| m.as_str()) {
                Some("warning") => Severity::Warning,
                _ => Severity::Error,
            };
            let code = cap
                .get(5)
                .or_else(|| cap.get(6))
                .map(|m| m.as_str().to_string())
                .unwrap_or_else(|| "py-error".to_string());
            let message = cap[7].trim().to_string();
            let (missing_symbol, is_module_error) = extract_sym(&message, &code);
            let signature = format!("{file}|{code}|{message}");
            diags.push(Diagnostic {
                file: Some(file),
                code: Some(code),
                severity,
                missing_symbol,
                is_module_error,
                signature,
                raw_line: trimmed.to_string(),
            });
        } else if let Some(cap) = pyright_re.captures(trimmed) {
            let file = normalize_diag_path(&cap[1], worktree_root);
            let severity = if &cap[4] == "warning" {
                Severity::Warning
            } else {
                Severity::Error
            };
            let message = cap[5].trim().to_string();
            let code = cap
                .get(6)
                .map(|m| m.as_str().to_string())
                .unwrap_or_else(|| "pyright".to_string());
            let (missing_symbol, is_module_error) = extract_sym(&message, &code);
            let signature = format!("{file}|{code}|{message}");
            diags.push(Diagnostic {
                file: Some(file),
                code: Some(code),
                severity,
                missing_symbol,
                is_module_error,
                signature,
                raw_line: trimmed.to_string(),
            });
        } else if let Some(cap) = mypy_re.captures(trimmed) {
            let file = normalize_diag_path(&cap[1], worktree_root);
            let severity = if &cap[3] == "warning" {
                Severity::Warning
            } else {
                Severity::Error
            };
            let message = cap[4].trim().to_string();
            let code = cap
                .get(5)
                .map(|m| m.as_str().to_string())
                .unwrap_or_else(|| "mypy".to_string());
            let (missing_symbol, is_module_error) = extract_sym(&message, &code);
            let signature = format!("{file}|{code}|{message}");
            diags.push(Diagnostic {
                file: Some(file),
                code: Some(code),
                severity,
                missing_symbol,
                is_module_error,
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
    fn distinguishes_ty_warnings_from_errors_and_parses_mypy_pyright() {
        let sample = "\
app/routes.py:14:9: error[unresolved-reference] Name `Invoice` is not defined
app/routes.py:20:1: warning[unused-variable] Variable `tmp` is unused
app/service.py:3:1: error: Cannot find implementation or library stub for module named \"app.missing\"  [import-not-found]
  /repo/app/api.py:5:8 - error: Import \"app.models\" could not be resolved (reportMissingImports)
";
        let diags = parse_python_diagnostics(sample, Path::new("/repo"));
        assert_eq!(diags.len(), 4);
        assert_eq!(diags[0].severity, Severity::Error);
        assert_eq!(diags[0].missing_symbol.as_deref(), Some("Invoice"));
        assert_eq!(diags[1].severity, Severity::Warning);
        assert_eq!(diags[2].severity, Severity::Error);
        assert!(diags[2].is_module_error);
        assert_eq!(diags[2].missing_symbol.as_deref(), Some("app.missing"));
        assert_eq!(diags[3].file.as_deref(), Some("app/api.py"));
        assert!(diags[3].is_module_error);
    }
}
