pub mod custom;
pub mod enterprise;
pub mod python;
pub mod rust;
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
use crate::oracle::enterprise::{DotnetOracle, JvmOracle};
use crate::oracle::python::PythonOracle;
use crate::oracle::rust::RustOracle;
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

/// File-path scope watched by an oracle, enabling content-addressed memoization when
/// consecutive slices do not change any files relevant to that oracle.
#[derive(Debug, Clone, Default)]
pub struct OracleScope {
    pub extensions: Vec<String>,
    pub manifest_names: Vec<String>,
    pub path_prefixes: Vec<String>,
}

impl OracleScope {
    pub fn matches_path(&self, path: &str) -> bool {
        let norm = path.replace('\\', "/");
        let lower = norm.to_ascii_lowercase();
        if !self.path_prefixes.is_empty()
            && !self.path_prefixes.iter().any(|pref| {
                let p = pref.trim_start_matches("./").trim_end_matches('/');
                p.is_empty() || norm == p || norm.starts_with(&format!("{p}/"))
            })
        {
            return false;
        }
        if self.extensions.is_empty() && self.manifest_names.is_empty() {
            return true;
        }
        let file_name = Path::new(&lower)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if self.manifest_names.iter().any(|m| m == file_name) {
            return true;
        }
        if let Some(ext) = Path::new(&lower).extension().and_then(|s| s.to_str())
            && self.extensions.iter().any(|e| e == ext)
        {
            return true;
        }
        false
    }
}

pub struct OracleContext<'a> {
    pub worktree_root: &'a Path,
    pub repo_root: &'a Path,
    pub root_venv: Option<&'a Path>,
    pub pycache_dir: &'a Path,
    pub cargo_target_dir: &'a Path,
    pub timeout_secs: u64,
}

pub trait Oracle: Send + Sync {
    fn name(&self) -> String;
    fn scope(&self) -> Option<&OracleScope> {
        None
    }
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
                let scope = scope_for_configured_oracle(co);
                oracles.push(Box::new(CustomOracle::with_scope(
                    co.name.clone(),
                    co.cmd.clone(),
                    co.cwd.clone(),
                    scope,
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
        if repo_root.join("Cargo.toml").exists() {
            effective_langs.insert(Language::Rust);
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
                oracles.push(Box::new(CustomOracle::with_scope(
                    label,
                    "go test -run=^$ ./...".to_string(),
                    rel_dir,
                    Some(OracleScope {
                        extensions: vec!["go".into()],
                        manifest_names: vec!["go.mod".into(), "go.sum".into(), "go.work".into()],
                        path_prefixes: Vec::new(),
                    }),
                )));
            }
        }
    }

    if effective_langs.contains(&Language::Rust) {
        let (rust_oracle, rust_notes) = RustOracle::detect(repo_root, changed_paths);
        if let Some(ro) = rust_oracle {
            oracles.push(Box::new(ro));
        }
        notes.extend(rust_notes);
    }

    if effective_langs.contains(&Language::Java) || effective_langs.contains(&Language::Kotlin) {
        let (jvm_oracle, jvm_notes) = JvmOracle::detect(repo_root, changed_paths);
        if let Some(jo) = jvm_oracle {
            oracles.push(Box::new(jo));
        }
        notes.extend(jvm_notes);
    }

    if effective_langs.contains(&Language::CSharp) {
        let (dotnet_oracle, dotnet_notes) = DotnetOracle::detect(repo_root);
        if let Some(dn) = dotnet_oracle {
            oracles.push(Box::new(dn));
        }
        notes.extend(dotnet_notes);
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
                Language::Java => low == "java" || low == "jvm",
                Language::Kotlin => low == "kt" || low == "kotlin" || low == "jvm",
                Language::CSharp => low == "cs" || low == "csharp" || low == "dotnet",
                Language::Schema => {
                    low == "proto" || low == "prisma" || low == "graphql" || low == "schema"
                }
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

fn scope_for_configured_oracle(co: &crate::config::ConfiguredOracle) -> Option<OracleScope> {
    if co.languages.is_none() && co.path_prefixes.is_none() {
        return None;
    }
    let mut extensions = Vec::new();
    let mut manifest_names = Vec::new();
    if let Some(langs) = &co.languages {
        for l in langs {
            match l.to_ascii_lowercase().as_str() {
                "ts" | "typescript" | "js" | "javascript" => {
                    extensions.extend(
                        ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "json"]
                            .into_iter()
                            .map(String::from),
                    );
                    manifest_names.extend(
                        ["tsconfig.json", "package.json"]
                            .into_iter()
                            .map(String::from),
                    );
                }
                "py" | "python" => {
                    extensions.extend(["py", "pyi"].into_iter().map(String::from));
                    manifest_names.extend(
                        [
                            "pyproject.toml",
                            "setup.py",
                            "setup.cfg",
                            "pyrightconfig.json",
                        ]
                        .into_iter()
                        .map(String::from),
                    );
                }
                "go" | "golang" => {
                    extensions.push("go".into());
                    manifest_names.extend(
                        ["go.mod", "go.sum", "go.work"]
                            .into_iter()
                            .map(String::from),
                    );
                }
                "rs" | "rust" => {
                    extensions.extend(["rs", "toml"].into_iter().map(String::from));
                    manifest_names
                        .extend(["cargo.toml", "cargo.lock"].into_iter().map(String::from));
                }
                _ => {}
            }
        }
    }
    let path_prefixes = co.path_prefixes.clone().unwrap_or_default();
    Some(OracleScope {
        extensions,
        manifest_names,
        path_prefixes,
    })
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
