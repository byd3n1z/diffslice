#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;

use regex::Regex;

use crate::error::Result;
use crate::oracle::python::parse_python_diagnostics;
use crate::oracle::typescript::parse_tsc_diagnostics;
use crate::oracle::{
    Diagnostic, Oracle, OracleContext, OracleOutcome, OracleScope, Severity, normalize_diag_path,
    run_command_with_timeout, strip_ansi,
};

/// Universal `--verify-cmd` / `[[oracles]]` oracle that runs any compiler/build/check command
/// inside the isolated scratch worktree, automatically prepending venv `bin`/`Scripts` onto `PATH`
/// and parsing TypeScript, Python, Rust/Cargo, Go, and generic diagnostics.
pub struct CustomOracle {
    label: String,
    command: String,
    cwd_rel: Option<String>,
    scope: Option<OracleScope>,
}

impl CustomOracle {
    pub fn new(label: impl Into<String>, command: String, cwd_rel: Option<String>) -> Self {
        Self::with_scope(label, command, cwd_rel, None)
    }

    pub fn with_scope(
        label: impl Into<String>,
        command: String,
        cwd_rel: Option<String>,
        scope: Option<OracleScope>,
    ) -> Self {
        Self {
            label: label.into(),
            command,
            cwd_rel,
            scope,
        }
    }
}

impl Oracle for CustomOracle {
    fn name(&self) -> String {
        self.label
            .chars()
            .take(80)
            .map(|c| {
                if c.is_alphanumeric() || "-_. ()".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    }

    fn scope(&self) -> Option<&OracleScope> {
        self.scope.as_ref()
    }

    fn run(&self, ctx: &OracleContext<'_>) -> Result<OracleOutcome> {
        let mut cmd = build_shell_command(&self.command);
        let run_dir = match &self.cwd_rel {
            Some(rel) => ctx.worktree_root.join(rel),
            None => ctx.worktree_root.to_path_buf(),
        };
        if !run_dir
            .canonicalize()?
            .starts_with(ctx.worktree_root.canonicalize()?)
        {
            return Err(crate::error::DiffSliceError::Config(
                "oracle cwd must be in the scratch worktree".into(),
            ));
        }
        cmd.current_dir(&run_dir)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PYTHONPYCACHEPREFIX", ctx.pycache_dir);

        // Prepend resolved Python venv `bin` / `Scripts` onto PATH so `pytest`, `ty`, `mypy`, etc.
        // resolve even in unactivated shells!
        if let Some(venv) = ctx.root_venv {
            cmd.env("VIRTUAL_ENV", venv);
            let bin_dir = if cfg!(windows) {
                venv.join("Scripts")
            } else {
                venv.join("bin")
            };
            if bin_dir.is_dir() {
                let mut paths = vec![bin_dir];
                if let Some(existing) = std::env::var_os("PATH") {
                    paths.extend(std::env::split_paths(&existing));
                }
                if let Ok(joined) = std::env::join_paths(paths) {
                    cmd.env("PATH", joined);
                }
            }
        }

        // Reuse an isolated warm Cargo target dir for Cargo commands unless user already set one.
        if self.command.trim_start().starts_with("cargo ")
            && std::env::var_os("CARGO_TARGET_DIR").is_none()
            && ctx.repo_root.join("Cargo.toml").is_file()
        {
            let target_dir = std::env::var("DIFFSLICE_CARGO_TARGET_DIR")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|_| ctx.cargo_target_dir.to_path_buf());
            let _ = std::fs::create_dir_all(&target_dir);
            cmd.env("CARGO_TARGET_DIR", target_dir);
        }

        let oracle_name = self.name();
        let (exit_code, stdout, stderr, duration_ms) =
            run_command_with_timeout(cmd, ctx.timeout_secs, &oracle_name)?;
        let combined = strip_ansi(&format!("{stdout}\n{stderr}"));

        let mut diagnostics = if exit_code == 0 {
            Vec::new()
        } else {
            parse_multi_format_diagnostics(&combined, ctx.worktree_root, self.cwd_rel.as_deref())
        };

        for d in &mut diagnostics {
            // Raw tool output can contain the full command or environment.
            d.raw_line = format!("{} reported a diagnostic", oracle_name);
        }
        Ok(OracleOutcome {
            oracle_name,
            exit_code,
            diagnostics,
            duration_ms,
            raw_output_snippet: format!("custom check exited with status {exit_code}"),
        })
    }
}

/// Parse TypeScript (`file(line,col):` / Turbo prefixes), Python, Rust/Cargo (`--> file:line:col`),
/// Go (`undefined: pkg.Sym`), and generic `file:line(:col): msg` diagnostics.
pub fn parse_multi_format_diagnostics(
    output: &str,
    worktree_root: &Path,
    cwd_rel: Option<&str>,
) -> Vec<Diagnostic> {
    let mut diags = Vec::new();
    let mut parsed = std::collections::HashSet::new();

    let mut push_diag = |mut d: Diagnostic| {
        if let Some(prefix) = cwd_rel
            && let Some(ref mut f) = d.file
            && !f.starts_with(prefix)
            && !Path::new(f).is_absolute()
        {
            *f = format!("{}/{}", prefix.trim_end_matches('/'), f);
            d.signature = format!("{prefix}/{}", d.signature);
        }
        diags.push(d);
    };

    // Deduplicate across parsers only. Distinct occurrences within a parser
    // are separate errors even when the normalized signatures are identical.
    for group in [
        parse_tsc_diagnostics(output, worktree_root),
        parse_python_diagnostics(output, worktree_root),
        parse_cargo_diagnostics(output, worktree_root),
        parse_generic_diagnostics(output, worktree_root),
    ] {
        let mut this_parser = Vec::new();
        for d in group {
            if !parsed.contains(&d.raw_line) {
                this_parser.push(d.raw_line.clone());
                push_diag(d);
            }
        }
        parsed.extend(this_parser);
    }

    diags
}

/// Parse Rust `cargo check` / `rustc` multi-line blocks:
/// `error[E0432]: unresolved import ...` followed by ` --> src/foo.rs:12:5`.
pub fn parse_cargo_diagnostics(output: &str, worktree_root: &Path) -> Vec<Diagnostic> {
    let err_re = Regex::new(r"^error(?:\[(E\d+)\])?:\s+(.+)$").expect("valid regex");
    let arrow_re = Regex::new(r"^\s*-->\s+(.+?):(\d+):(\d+)\s*$").expect("valid regex");
    let sym_re = Regex::new(
        r"(?:unresolved import|cannot find (?:value|type|function|struct|module)) [`']([^`']+)[`']",
    )
    .expect("valid regex");

    let mut diags = Vec::new();
    let lines: Vec<&str> = output.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if let Some(cap) = err_re.captures(trimmed) {
            let code = cap.get(1).map(|m| m.as_str().to_string());
            let msg = cap[2].trim().to_string();
            // Skip Cargo summary lines like `error: could not compile ...`
            if msg.starts_with("could not compile") || msg.starts_with("aborting due to") {
                i += 1;
                continue;
            }
            let mut file = None;
            for lookahead in lines.iter().skip(i + 1).take(4) {
                if let Some(acap) = arrow_re.captures(lookahead) {
                    file = Some(normalize_diag_path(&acap[1], worktree_root));
                    break;
                }
            }
            let missing_symbol = sym_re
                .captures(&msg)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().to_string());
            let is_module_error = msg.contains("unresolved import") || msg.contains("module");
            let signature = format!(
                "{}|{}|{msg}",
                file.as_deref().unwrap_or("<cargo>"),
                code.as_deref().unwrap_or("rustc")
            );
            diags.push(Diagnostic {
                file,
                code,
                severity: Severity::Error,
                missing_symbol,
                is_module_error,
                signature,
                raw_line: trimmed.to_string(),
            });
        }
        i += 1;
    }
    diags
}

/// Extract generic `file:line(:col): message` diagnostics (Go, GCC/Clang, custom Node/Python scripts).
pub fn parse_generic_diagnostics(output: &str, worktree_root: &Path) -> Vec<Diagnostic> {
    let generic_re = Regex::new(
        r"^\s*(?:[^:\s]+:[^:\s]+:\s+)?(?:\./)?([A-Za-z0-9_./\\-]+\.[A-Za-z0-9]+):(\d+)(?::(\d+))?:\s+(.+)$",
    )
    .expect("valid regex");
    let sym_re = Regex::new(
        r"(?:undefined|cannot find|not found|unresolved)[:\s]+[`']?([A-Za-z_][A-Za-z0-9_.]*)[`']?",
    )
    .expect("valid regex");

    let mut diags = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(cap) = generic_re.captures(trimmed) {
            let file = normalize_diag_path(&cap[1], worktree_root);
            let msg = cap[4].trim().to_string();
            let raw_sym = sym_re
                .captures(&msg)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().to_string());
            let missing_symbol = raw_sym.map(|s| {
                // For Go qualified symbols like `billing.ComputeTax`, keep leaf symbol name.
                s.rsplit('.').next().unwrap_or(&s).to_string()
            });
            let is_module_error = msg.contains("cannot find package")
                || msg.contains("no required module")
                || msg.contains("cannot find module");
            let signature = format!("{file}|custom|{msg}");
            diags.push(Diagnostic {
                file: Some(file),
                code: None,
                severity: Severity::Error,
                missing_symbol,
                is_module_error,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_identical_errors_are_not_collapsed() {
        let d = parse_multi_format_diagnostics(
            "a.go:1: undefined: Foo\na.go:9: undefined: Foo\n",
            Path::new("/repo"),
            None,
        );
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].signature, d[1].signature);
    }
    #[test]
    fn parses_cargo_and_go_and_turbo_tsc_in_custom_oracle() {
        let sample = "\
\x1b[31merror[E0432]\x1b[0m: unresolved import `crate::billing`
  --> src/api.rs:3:5
@acme/web:typecheck: src/app.ts(10,4): error TS2304: Cannot find name 'Invoice'
./internal/api/handler.go:18:12: undefined: billing.ComputeTax
";
        let clean = strip_ansi(sample);
        let diags = parse_multi_format_diagnostics(&clean, Path::new("/repo"), None);
        assert!(
            diags
                .iter()
                .any(|d| d.file.as_deref() == Some("src/api.rs")
                    && d.code.as_deref() == Some("E0432"))
        );
        assert!(diags.iter().any(|d| d.file.as_deref() == Some("src/app.ts")
            && d.missing_symbol.as_deref() == Some("Invoice")));
        assert!(
            diags
                .iter()
                .any(|d| d.file.as_deref() == Some("internal/api/handler.go")
                    && d.missing_symbol.as_deref() == Some("ComputeTax"))
        );
    }
}
