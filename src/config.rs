use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{DiffSliceError, Result};

/// Repository-level `.diffslice.toml` configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoConfig {
    /// Soft line-of-code target per slice (default: 350).
    pub max_loc: Option<usize>,
    /// Maximum number of slices to emit (default: 6).
    pub max_slices: Option<usize>,
    /// Custom verification command overriding auto-detected language oracles.
    pub verify_cmd: Option<String>,
    /// Keep test files colocated with the source slice they test instead of final test layer.
    pub colocate_tests: Option<bool>,
    /// Default branch prefix for `--emit git-stack` / `gh-stack`.
    pub branch_prefix: Option<String>,
    /// Additional verification command for Python (e.g., `pytest --collect-only`).
    pub python_extra_cmd: Option<String>,
    /// Disable automatic oracle verification unless explicitly enabled.
    pub no_verify: Option<bool>,
    /// Maximum oracle convergence moves per failing slice before coalescing.
    pub max_moves_per_slice: Option<usize>,
}

/// Resolved runtime settings after merging `.diffslice.toml` and CLI flags.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeConfig {
    pub max_loc: usize,
    pub max_slices: usize,
    pub verify_cmd: Option<String>,
    pub colocate_tests: bool,
    pub branch_prefix: String,
    pub python_extra_cmd: Option<String>,
    pub no_verify: bool,
    pub max_moves_per_slice: usize,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            max_loc: 350,
            max_slices: 6,
            verify_cmd: None,
            colocate_tests: false,
            branch_prefix: "slice".to_string(),
            python_extra_cmd: None,
            no_verify: false,
            max_moves_per_slice: 3,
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
            max_loc: self.max_loc.unwrap_or(defaults.max_loc).max(1),
            max_slices: self.max_slices.unwrap_or(defaults.max_slices).max(1),
            verify_cmd: self.verify_cmd,
            colocate_tests: self.colocate_tests.unwrap_or(defaults.colocate_tests),
            branch_prefix: self.branch_prefix.unwrap_or(defaults.branch_prefix),
            python_extra_cmd: self.python_extra_cmd,
            no_verify: self.no_verify.unwrap_or(defaults.no_verify),
            max_moves_per_slice: self
                .max_moves_per_slice
                .unwrap_or(defaults.max_moves_per_slice),
        }
    }
}
