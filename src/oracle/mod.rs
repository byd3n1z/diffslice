pub mod custom;
pub mod enterprise;
pub mod python;
pub mod rust;
pub mod typescript;

use crate::analysis::tree_view::TreeView;
use crate::git::GitRepo;
use crate::git::worktree::{ScratchWorktree, check_interrupted};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
mod process;
pub use process::run_command_with_timeout;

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

/// Select checks for changed files. A matching scope is never a cache identity.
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
    fn cache_identity(&self) -> Option<String> {
        None
    }
    fn scope(&self) -> Option<&OracleScope> {
        None
    }
    fn run(&self, ctx: &OracleContext<'_>) -> Result<OracleOutcome>;
}

pub type OracleSelection = (Vec<Box<dyn Oracle>>, Vec<String>);

pub fn run_on_commit(
    repo: &GitRepo,
    commit: &str,
    oracle: &dyn Oracle,
    cfg: &RuntimeConfig,
) -> Result<OracleOutcome> {
    let mut outcome = run_in_isolation(repo, commit, None, oracle, cfg)?;
    // Only allowlisted fields can reach verify's status and error envelopes.
    outcome.raw_output_snippet = format!(
        "{} exited with status {}",
        outcome.oracle_name, outcome.exit_code
    );
    for d in &mut outcome.diagnostics {
        d.raw_line = format!("{} reported a diagnostic", outcome.oracle_name);
    }
    Ok(outcome)
}

/// Never reuse a checker’s dirty disk state, even in serial mode.
pub(crate) fn run_in_isolation(
    repo: &GitRepo,
    commit: &str,
    tree: Option<&str>,
    oracle: &dyn Oracle,
    cfg: &RuntimeConfig,
) -> Result<OracleOutcome> {
    check_interrupted()?;
    let wt = ScratchWorktree::checkout(repo, commit, tree, &cfg.link_paths)?;
    let result = oracle.run(&OracleContext {
        worktree_root: &wt.path,
        repo_root: &repo.root,
        root_venv: wt.root_venv_dir().as_deref(),
        pycache_dir: wt.pycache_dir(),
        cargo_target_dir: &repo.git_dir.join("diffslice").join("cargo-target"),
        timeout_secs: cfg.oracle_timeout_secs,
    });
    wt.cleanup()?;
    check_interrupted()?;
    result
}

pub fn select_stack_oracles(
    repo: &GitRepo,
    base_commit: &str,
    layer_commits: &[String],
    cfg: &RuntimeConfig,
) -> Result<OracleSelection> {
    let mut changed = BTreeSet::new();
    let mut previous = base_commit;
    for current in layer_commits {
        let paths = repo.git_readonly_bytes(&[
            "diff-tree",
            "-r",
            "--name-only",
            "--no-renames",
            "-z",
            previous,
            current,
        ])?;
        for path in paths.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            changed.insert(
                std::str::from_utf8(path)
                    .map_err(|_| DiffSliceError::Git("non-UTF-8 path in layer diff".into()))?
                    .to_owned(),
            );
        }
        previous = current;
    }
    let langs = changed
        .iter()
        .map(|p| Language::from_path(p))
        .filter(|l| *l != Language::Other)
        .collect();
    let tree = repo.rev_parse(&format!("{previous}^{{tree}}"))?;
    let paths = changed.into_iter().collect::<Vec<_>>();
    let (oracles, notes) = select_tree_oracles(repo, &tree, &langs, &paths, cfg)?;
    if !cfg.no_verify
        && let Some(path) = paths
            .iter()
            .find(|p| Language::from_path(p) != Language::Other && !covers(&oracles, p))
    {
        return Err(DiffSliceError::Oracle(format!(
            "No compiler oracle covers {path} in this stack. Configure a matching check or pass --verify-cmd."
        )));
    }
    Ok((oracles, notes))
}

pub(crate) fn covers(oracles: &[Box<dyn Oracle>], path: &str) -> bool {
    oracles
        .iter()
        .any(|o| o.scope().is_none_or(|scope| scope.matches_path(path)))
}

pub fn select_tree_oracles(
    repo: &GitRepo,
    tree: &str,
    langs: &BTreeSet<Language>,
    changed: &[String],
    cfg: &RuntimeConfig,
) -> Result<OracleSelection> {
    if cfg.no_verify || cfg.verify_cmd.is_some() {
        return Ok(select_oracles(&repo.root, langs, changed, cfg));
    }
    let view = TreeView::open(repo, tree)?;
    Ok(select_in(view.root(), &repo.root, langs, changed, cfg))
}

/// Auto-detect and assemble the compiler/type-checker oracles applicable to this repository.
pub fn select_oracles(
    repo_root: &Path,
    detected_languages: &BTreeSet<Language>,
    changed_paths: &[String],
    cfg: &RuntimeConfig,
) -> (Vec<Box<dyn Oracle>>, Vec<String>) {
    select_in(repo_root, repo_root, detected_languages, changed_paths, cfg)
}

fn select_in(
    repo_root: &Path,
    tools: &Path,
    detected_languages: &BTreeSet<Language>,
    changed_paths: &[String],
    cfg: &RuntimeConfig,
) -> OracleSelection {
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
            if changed_paths.iter().any(|path| {
                configured_oracle_matches(
                    co,
                    &BTreeSet::from([Language::from_path(path)]),
                    std::slice::from_ref(path),
                )
            }) {
                let scope = scope_for_configured_oracle(co);
                oracles.push(Box::new(CustomOracle::with_scope(
                    co.name.clone(),
                    co.cmd.clone(),
                    co.cwd.clone(),
                    scope,
                )));
            }
        }
        // Keep auto-detection for language groups not covered by configured checks.
    }

    // Infer manifest languages when a diff only touches config/schema files (e.g. `pyproject.toml`).
    let mut effective_langs = detected_languages.clone();
    if !oracles.is_empty() {
        effective_langs.retain(|lang| {
            changed_paths.iter().any(|p| {
                Language::from_path(p) == *lang
                    && !oracles
                        .iter()
                        .any(|o| o.scope().is_none_or(|scope| scope.matches_path(p)))
            })
        });
        if effective_langs.is_empty() {
            return (oracles, notes);
        }
    }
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
        let (ts_oracles, ts_notes) = TypeScriptOracle::detect_in(repo_root, tools, changed_paths);
        for o in ts_oracles {
            oracles.push(Box::new(o));
        }
        notes.extend(ts_notes);
    }

    if effective_langs.contains(&Language::Python) {
        match PythonOracle::detect(tools, cfg.python_checker.as_deref()) {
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
            oracles.push(Box::new(CustomOracle::with_scope(
                "python-extra",
                extra.clone(),
                None,
                Some(OracleScope {
                    extensions: vec!["py".into(), "pyi".into()],
                    manifest_names: vec!["pyproject.toml".into()],
                    path_prefixes: Vec::new(),
                }),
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
                    rel_dir.clone(),
                    Some(OracleScope {
                        extensions: vec!["go".into()],
                        manifest_names: vec!["go.mod".into(), "go.sum".into(), "go.work".into()],
                        path_prefixes: rel_dir.into_iter().collect(),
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
                let norm = pref.trim_start_matches("./").trim_end_matches('/');
                norm.is_empty() || p == norm || p.starts_with(&format!("{norm}/"))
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
                        if matches!(l.to_ascii_lowercase().as_str(), "js" | "javascript") {
                            ["js", "jsx", "mjs", "cjs"]
                        } else {
                            ["ts", "tsx", "mts", "cts"]
                        }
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
                "java" => extensions.push("java".into()),
                "kt" | "kotlin" => extensions.extend(["kt", "kts"].map(String::from)),
                "jvm" => extensions.extend(["kt", "kts", "java"].map(String::from)),
                "cs" | "csharp" | "dotnet" => {
                    extensions.extend(["cs", "csproj", "sln"].map(String::from))
                }
                "schema" | "prisma" | "proto" | "graphql" => {
                    extensions.extend(["proto", "prisma", "graphql", "gql"].map(String::from))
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
