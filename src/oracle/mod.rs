pub mod custom;
pub mod python;
pub mod typescript;

use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::analysis::ast::Language;
use crate::config::RuntimeConfig;
use crate::error::{DiffSliceError, Result};
use crate::oracle::custom::CustomOracle;
use crate::oracle::python::PythonOracle;
use crate::oracle::typescript::TypeScriptOracle;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Diagnostic {
    pub file: Option<String>,
    pub code: Option<String>,
    pub severity: Severity,
    pub missing_symbol: Option<String>,
    /// True only when this diagnostic represents an unresolved import/module path (safe for
    /// file-stem matching in Move 1; false for property/attribute errors like `TS2339`).
    pub is_module_error: bool,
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
    pub fn error_diagnostics(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
    }
}

pub struct OracleContext<'a> {
    pub worktree_root: &'a Path,
    pub repo_root: &'a Path,
    pub root_venv: Option<&'a Path>,
    pub pycache_dir: &'a Path,
    pub timeout_secs: u64,
}

pub trait Oracle: Send + Sync {
    fn name(&self) -> String;
    fn run(&self, ctx: &OracleContext<'_>) -> Result<OracleOutcome>;
}

/// Auto-detect and assemble the compiler/type-checker oracles applicable to this repository.
pub fn select_oracles(
    repo_root: &Path,
    detected_languages: &BTreeSet<Language>,
    changed_paths: &[String],
    cfg: &RuntimeConfig,
) -> (Vec<Box<dyn Oracle>>, Vec<String>) {
    let mut oracles: Vec<Box<dyn Oracle>> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    if cfg.no_verify {
        notes.push("Oracle verification disabled (`--no-verify`).".to_string());
        return (oracles, notes);
    }

    if let Some(cmd) = &cfg.verify_cmd {
        oracles.push(Box::new(CustomOracle::new("custom", cmd.clone(), None)));
        return (oracles, notes);
    }

    // Structured per-service / per-language `[[oracles]]` configured in `.diffslice.toml`.
    if !cfg.oracles.is_empty() {
        for co in &cfg.oracles {
            if configured_oracle_matches(co, detected_languages, changed_paths) {
                oracles.push(Box::new(CustomOracle::new(
                    co.name.clone(),
                    co.cmd.clone(),
                    co.cwd.clone(),
                )));
            }
        }
        if !oracles.is_empty() {
            return (oracles, notes);
        }
    }

    // Infer manifest languages when a diff only touches config/schema files (e.g. `pyproject.toml`).
    let mut effective_langs = detected_languages.clone();
    if effective_langs.is_empty() {
        if repo_root.join("tsconfig.json").exists() {
            effective_langs.insert(Language::TypeScript);
        }
        if repo_root.join("pyproject.toml").exists() {
            effective_langs.insert(Language::Python);
        }
        if repo_root.join("go.mod").exists() || repo_root.join("go.work").exists() {
            effective_langs.insert(Language::Go);
        }
    }

    if effective_langs.contains(&Language::TypeScript)
        || effective_langs.contains(&Language::JavaScript)
    {
        let (ts_oracles, ts_notes) = TypeScriptOracle::detect(repo_root, changed_paths);
        for o in ts_oracles {
            oracles.push(Box::new(o));
        }
        notes.extend(ts_notes);
    }

    if effective_langs.contains(&Language::Python) {
        match PythonOracle::detect(repo_root, cfg.python_checker.as_deref()) {
            Ok((Some(py), py_notes)) => {
                oracles.push(Box::new(py));
                notes.extend(py_notes);
            }
            Ok((None, py_notes)) => {
                notes.extend(py_notes);
            }
            Err(msg) => {
                notes.push(msg);
            }
        }
        if let Some(extra) = &cfg.python_extra_cmd {
            oracles.push(Box::new(CustomOracle::new(
                "python-extra",
                extra.clone(),
                None,
            )));
        }
    }

    if effective_langs.contains(&Language::Go) {
        let go_dirs = discover_affected_go_module_dirs(repo_root, changed_paths);
        if go_dirs.is_empty() {
            notes.push(
                "Go files detected, but no `go.mod` or `go.work` was found for affected packages."
                    .to_string(),
            );
        } else if !executable_exists("go") {
            notes.push(
                "Go files detected with `go.mod`, but `go` executable was not found on PATH."
                    .to_string(),
            );
        } else {
            for rel_dir in go_dirs {
                let label = if rel_dir.is_none() {
                    "go-test-compile".to_string()
                } else {
                    format!("go-test-compile ({})", rel_dir.as_deref().unwrap_or("."))
                };
                // `go test -run=^$ ./...` compiles BOTH production packages AND `*_test.go` files
                // without executing tests!
                oracles.push(Box::new(CustomOracle::new(
                    label,
                    "go test -run=^$ ./...".to_string(),
                    rel_dir,
                )));
            }
        }
    }

    if oracles.is_empty() {
        notes.push(
            "No external compiler/type-checker oracle detected; slices will be verified by pure-Rust AST & lossless tree checks (`STATIC`). Pass `--verify-cmd \"<cmd>\"` for full compiler gating."
                .to_string(),
        );
    }

    (oracles, notes)
}

fn configured_oracle_matches(
    co: &crate::config::ConfiguredOracle,
    langs: &BTreeSet<Language>,
    changed_paths: &[String],
) -> bool {
    if let Some(lang_filter) = &co.languages {
        let matched = lang_filter.iter().any(|l| {
            let low = l.to_ascii_lowercase();
            langs.iter().any(|dl| match dl {
                Language::TypeScript => low == "ts" || low == "typescript",
                Language::JavaScript => low == "js" || low == "javascript",
                Language::Python => low == "py" || low == "python",
                Language::Go => low == "go" || low == "golang",
                Language::Rust => low == "rs" || low == "rust",
                Language::Other => false,
            })
        });
        if !matched {
            return false;
        }
    }
    if let Some(prefixes) = &co.path_prefixes {
        let matched = changed_paths.iter().any(|p| {
            prefixes.iter().any(|pref| {
                let norm = pref.trim_start_matches("./");
                p.starts_with(norm)
            })
        });
        if !matched {
            return false;
        }
    }
    true
}

fn discover_affected_go_module_dirs(
    repo_root: &Path,
    changed_paths: &[String],
) -> Vec<Option<String>> {
    let mut dirs: BTreeSet<Option<String>> = BTreeSet::new();
    for path in changed_paths {
        if !path.ends_with(".go") && !path.ends_with("go.mod") && !path.ends_with("go.sum") {
            continue;
        }
        let mut cur = Path::new(path).parent();
        while let Some(d) = cur {
            let abs = if d.as_os_str().is_empty() {
                repo_root.to_path_buf()
            } else {
                repo_root.join(d)
            };
            if abs.join("go.mod").is_file() {
                let rel = d.to_string_lossy().replace('\\', "/");
                if rel.is_empty() {
                    dirs.insert(None);
                } else {
                    dirs.insert(Some(rel));
                }
                break;
            }
            if d.as_os_str().is_empty() {
                break;
            }
            cur = d.parent();
        }
    }
    if dirs.is_empty()
        && (repo_root.join("go.mod").is_file() || repo_root.join("go.work").is_file())
    {
        dirs.insert(None);
    }
    dirs.into_iter().collect()
}

/// Pure-Rust executable lookup on `PATH` (does not depend on external `which` / `where.exe`).
pub fn executable_exists(bin: &str) -> bool {
    find_executable_in_path(bin).is_some()
}

pub fn find_executable_in_path(bin: &str) -> Option<PathBuf> {
    let p = Path::new(bin);
    if p.components().count() > 1 {
        return is_executable_file(p).then(|| p.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
            .split(';')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect()
    } else {
        vec![String::new()]
    };

    for dir in std::env::split_paths(&path_var) {
        if cfg!(windows) {
            let direct = dir.join(bin);
            if direct.is_file() {
                return Some(direct);
            }
            for ext in &exts {
                let cand = dir.join(format!("{bin}{ext}"));
                if cand.is_file() {
                    return Some(cand);
                }
                let cand_lower = dir.join(format!("{bin}{}", ext.to_ascii_lowercase()));
                if cand_lower.is_file() {
                    return Some(cand_lower);
                }
            }
        } else {
            let cand = dir.join(bin);
            if is_executable_file(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

/// Spawn `cmd` and capture stdout/stderr with an optional wall-clock timeout.
pub fn run_command_with_timeout(
    mut cmd: Command,
    timeout_secs: u64,
    label: &str,
) -> Result<(i32, String, String, u128)> {
    let start = Instant::now();
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| DiffSliceError::Oracle(format!("failed to execute `{label}`: {e}")))?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });

    let status = if timeout_secs == 0 {
        child.wait()?
    } else {
        let deadline = Duration::from_secs(timeout_secs);
        loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if start.elapsed() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(DiffSliceError::Oracle(format!(
                    "oracle `{label}` timed out after {timeout_secs}s (adjust with `--oracle-timeout`)"
                )));
            }
            thread::sleep(Duration::from_millis(25));
        }
    };

    let stdout_bytes = out_handle.join().unwrap_or_default();
    let stderr_bytes = err_handle.join().unwrap_or_default();
    let duration_ms = start.elapsed().as_millis();

    Ok((
        status.code().unwrap_or(1),
        String::from_utf8_lossy(&stdout_bytes).to_string(),
        String::from_utf8_lossy(&stderr_bytes).to_string(),
        duration_ms,
    ))
}

/// Count error diagnostics by `(oracle_name, signature)` for multiset baseline diffing.
pub fn count_error_signatures(
    oracle_name: &str,
    diagnostics: &[Diagnostic],
) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for d in diagnostics {
        if d.severity == Severity::Error {
            let key = format!("{oracle_name}::{}", d.signature);
            *counts.entry(key).or_insert(0) += 1;
        }
    }
    counts
}

/// Strip ANSI escape sequences so wrapped runners (Turbo, pnpm, Cargo, Ruff) parse cleanly.
pub fn strip_ansi(input: &str) -> String {
    let re = Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]").expect("valid regex");
    re.replace_all(input, "").into_owned()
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
