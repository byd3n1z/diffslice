use std::path::Path;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::analysis::graph::Layer;
use crate::error::{DiffSliceError, Result};

/// Declarative `.diffslice.toml` rule (`[[rules]]`) for pinning layers or grouping related files.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SliceRule {
    pub name: String,
    /// Path prefixes, exact paths, or simple `*` suffix/prefix patterns (e.g. `prisma/**`, `*.graphql`).
    pub paths: Vec<String>,
    /// Bind all matched units into the same Tarjan SCC so they always land in the same slice.
    #[serde(default)]
    pub group_together: bool,
    /// Override architectural layer classification for matched paths.
    pub layer: Option<Layer>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommitStyle {
    /// Conventional Commits subjects (`feat(billing): ...`, `test(billing): ...`, `chore(config): ...`).
    #[default]
    Conventional,
    /// Legacy numbered slice subjects (`slice(1/5): 01-config`).
    Slice,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfiguredOracle {
    pub name: String,
    pub cmd: String,
    /// Optional repo-relative working directory (e.g. `services/api`).
    pub cwd: Option<String>,
    /// Optional language filter (e.g. `["python"]`, `["typescript"]`, `["go"]`).
    pub languages: Option<Vec<String>>,
    /// Optional path prefix filter (e.g. `["services/api/"]`); oracle runs only if matching paths changed.
    pub path_prefixes: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Strategy {
    #[default]
    Balanced,
    Review,
    Compact,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodegenRule {
    pub source: String,
    pub outputs: Vec<String>,
}

/// Repository-level `.diffslice.toml` configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoConfig {
    pub strategy: Strategy,
    pub base_owners: bool,
    pub strict_owners: bool,
    pub codegen: Vec<CodegenRule>,
    pub policy: crate::insights::Policy,
    pub cache: Option<bool>,
    /// Soft line-of-code target per slice (default: 350).
    pub max_loc: Option<usize>,
    /// Maximum number of slices to emit (default: 6).
    pub max_slices: Option<usize>,
    /// Custom verification command overriding auto-detected language oracles.
    pub verify_cmd: Option<String>,
    /// Keep test files colocated with the source slice they test instead of final test layer.
    pub colocate_tests: Option<bool>,
    /// Default branch prefix for `--emit git-stack` / `gh-stack` / `glab-stack`.
    pub branch_prefix: Option<String>,
    /// Additional verification command for Python (e.g., `pytest --collect-only`).
    pub python_extra_cmd: Option<String>,
    /// Preferred Python static checker (`ty`, `pyright`, `basedpyright`, `mypy`, `ruff`).
    pub python_checker: Option<String>,
    /// Extra Python import root directories (e.g. `["services/billing/src"]`).
    pub python_roots: Option<Vec<String>>,
    /// Extra repo-relative gitignored paths to link into the scratch worktree (e.g. `.next/types`, Prisma client).
    pub link_paths: Option<Vec<String>>,
    /// File name/suffix patterns excluded from `max_loc` and layer churn weighting (e.g. lockfiles, generated code).
    pub exclude_from_loc: Option<Vec<String>>,
    /// Disable automatic oracle verification unless explicitly enabled.
    pub no_verify: Option<bool>,
    /// Maximum oracle convergence moves per failing slice before coalescing.
    pub max_moves_per_slice: Option<usize>,
    /// Timeout in seconds per individual oracle invocation (0 = disabled, default: 120).
    pub oracle_timeout_secs: Option<u64>,
    /// Commit message style (`conventional` or `slice`).
    pub commit_style: Option<CommitStyle>,
    /// Optional prefix prepended to every commit/PR title (e.g. `[PROJ-123]`).
    pub title_prefix: Option<String>,
    /// Append `Signed-off-by` trailer to emitted commits.
    pub signoff: Option<bool>,
    /// Override GPG/SSH commit signing (`None` respects `git config commit.gpgsign`).
    pub gpg_sign: Option<bool>,
    /// Structured per-service/per-language oracle definitions for monorepos.
    pub oracles: Option<Vec<ConfiguredOracle>>,
    /// Declarative grouping and layer-pinning rules (`[[rules]]`).
    pub rules: Option<Vec<SliceRule>>,
    /// Enable AST splitting of brand-new (`Added`) files exceeding `max_loc` (default: false).
    pub split_new_files: Option<bool>,
    /// Max parallel oracle threads per slice (default: 4; `1` disables parallel execution).
    pub jobs: Option<usize>,
    /// Softly group slices by `.github/CODEOWNERS` ownership when packing (default: false).
    pub respect_codeowners: Option<bool>,
}

/// Resolved runtime settings after merging `.diffslice.toml` and CLI flags.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeConfig {
    pub strategy: Strategy,
    pub base_owners: bool,
    pub strict_owners: bool,
    pub codegen: Vec<CodegenRule>,
    pub policy: crate::insights::Policy,
    pub cache: bool,
    pub max_loc: usize,
    pub max_slices: usize,
    pub verify_cmd: Option<String>,
    pub colocate_tests: bool,
    pub branch_prefix: String,
    pub python_extra_cmd: Option<String>,
    pub python_checker: Option<String>,
    pub python_roots: Vec<String>,
    pub link_paths: Vec<String>,
    pub exclude_from_loc: Vec<String>,
    pub no_verify: bool,
    pub max_moves_per_slice: usize,
    pub oracle_timeout_secs: u64,
    pub commit_style: CommitStyle,
    pub title_prefix: Option<String>,
    pub signoff: bool,
    pub gpg_sign: Option<bool>,
    pub trailers: Vec<String>,
    pub verbose: bool,
    pub oracles: Vec<ConfiguredOracle>,
    pub rules: Vec<SliceRule>,
    pub split_new_files: bool,
    pub jobs: usize,
    pub respect_codeowners: bool,
}

pub fn default_exclude_from_loc() -> Vec<String> {
    vec![
        "package-lock.json".to_string(),
        "pnpm-lock.yaml".to_string(),
        "yarn.lock".to_string(),
        "bun.lock".to_string(),
        "bun.lockb".to_string(),
        "uv.lock".to_string(),
        "poetry.lock".to_string(),
        "Cargo.lock".to_string(),
        "go.sum".to_string(),
        ".pb.go".to_string(),
        "_gen.go".to_string(),
    ]
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            strategy: Strategy::Balanced,
            strict_owners: false,
            codegen: vec![],
            policy: Default::default(),
            cache: true,
            max_loc: 350,
            max_slices: 6,
            verify_cmd: None,
            colocate_tests: false,
            branch_prefix: "slice".to_string(),
            python_extra_cmd: None,
            python_checker: None,
            python_roots: Vec::new(),
            link_paths: Vec::new(),
            exclude_from_loc: default_exclude_from_loc(),
            no_verify: false,
            max_moves_per_slice: 3,
            oracle_timeout_secs: 120,
            commit_style: CommitStyle::Conventional,
            title_prefix: None,
            signoff: false,
            gpg_sign: None,
            trailers: Vec::new(),
            verbose: false,
            oracles: Vec::new(),
            rules: Vec::new(),
            split_new_files: false,
            jobs: 4,
            base_owners: false,
            respect_codeowners: false,
        }
    }
}

impl RepoConfig {
    pub fn load_from_repo(repo_root: &Path) -> Result<Self> {
        let cfg_path = repo_root.join(".diffslice.toml");
        if !cfg_path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(&cfg_path)?;
        toml::from_str(&raw).map_err(|err| {
            DiffSliceError::Config(format!("failed to parse {}: {err}", cfg_path.display()))
        })
    }

    pub fn into_runtime(self) -> RuntimeConfig {
        let defaults = RuntimeConfig::default();
        RuntimeConfig {
            strategy: self.strategy,
            strict_owners: self.strict_owners,
            codegen: self.codegen,
            policy: self.policy,
            cache: self.cache.unwrap_or(true),
            max_loc: self.max_loc.unwrap_or(defaults.max_loc).max(1),
            max_slices: self.max_slices.unwrap_or(defaults.max_slices).max(1),
            verify_cmd: self.verify_cmd,
            colocate_tests: self.colocate_tests.unwrap_or(defaults.colocate_tests),
            branch_prefix: self.branch_prefix.unwrap_or(defaults.branch_prefix),
            python_extra_cmd: self.python_extra_cmd,
            python_checker: self.python_checker,
            python_roots: self.python_roots.unwrap_or_default(),
            link_paths: self.link_paths.unwrap_or_default(),
            exclude_from_loc: self.exclude_from_loc.unwrap_or(defaults.exclude_from_loc),
            no_verify: self.no_verify.unwrap_or(defaults.no_verify),
            max_moves_per_slice: self
                .max_moves_per_slice
                .unwrap_or(defaults.max_moves_per_slice),
            oracle_timeout_secs: self
                .oracle_timeout_secs
                .unwrap_or(defaults.oracle_timeout_secs),
            commit_style: self.commit_style.unwrap_or(defaults.commit_style),
            title_prefix: self.title_prefix,
            signoff: self.signoff.unwrap_or(defaults.signoff),
            gpg_sign: self.gpg_sign,
            trailers: Vec::new(),
            verbose: false,
            oracles: self.oracles.unwrap_or_default(),
            rules: self.rules.unwrap_or_default(),
            split_new_files: self.split_new_files.unwrap_or(defaults.split_new_files),
            jobs: self.jobs.unwrap_or(defaults.jobs).max(1),
            base_owners: self.base_owners,
            respect_codeowners: self.strict_owners
                || self
                    .respect_codeowners
                    .unwrap_or(defaults.respect_codeowners),
        }
    }
}

pub fn path_excluded_from_loc(path: &str, patterns: &[String]) -> bool {
    let lower = path.to_ascii_lowercase();
    let file_name = Path::new(&lower)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    patterns.iter().any(|pat| {
        let p = pat.to_ascii_lowercase();
        let trimmed = p.trim_start_matches('*');
        if p.starts_with('*') {
            lower.ends_with(trimmed) || file_name.ends_with(trimmed)
        } else {
            file_name == p || lower.ends_with(&format!("/{p}")) || lower == p
        }
    })
}

/// Glob/prefix matcher used by `.diffslice.toml` `[[rules]]` (supports `**`, `*`, `?`, and exact paths).
pub fn path_matches_rule_pattern(path: &str, pattern: &str) -> bool {
    let norm = path.replace('\\', "/");
    let pat = pattern.trim().replace('\\', "/");
    if pat.is_empty() {
        return false;
    }
    if let Some(dir) = pat.strip_suffix("/**") {
        let d = dir.trim_end_matches('/');
        return norm == d || norm.starts_with(&format!("{d}/"));
    }
    if pat.contains('*') || pat.contains('?') {
        return glob_match_posix(&pat, &norm);
    }
    norm == pat || norm.ends_with(&format!("/{pat}"))
}

fn glob_match_posix(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_match_rec(&p, &t)
}

fn glob_match_rec(p: &[char], t: &[char]) -> bool {
    if p.is_empty() {
        return t.is_empty();
    }
    if p.len() >= 2 && p[0] == '*' && p[1] == '*' {
        let rest_p = if p.len() >= 3 && p[2] == '/' {
            &p[3..]
        } else {
            &p[2..]
        };
        if glob_match_rec(rest_p, t) {
            return true;
        }
        return !t.is_empty() && glob_match_rec(p, &t[1..]);
    }
    match p[0] {
        '*' => {
            if glob_match_rec(&p[1..], t) {
                return true;
            }
            !t.is_empty() && t[0] != '/' && glob_match_rec(p, &t[1..])
        }
        '?' => !t.is_empty() && t[0] != '/' && glob_match_rec(&p[1..], &t[1..]),
        ch => !t.is_empty() && t[0] == ch && glob_match_rec(&p[1..], &t[1..]),
    }
}
