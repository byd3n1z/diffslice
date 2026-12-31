use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::config::RuntimeConfig;
use crate::emit::EmitMode;

#[derive(Debug, Parser)]
#[command(
    name = "diffslice",
    version,
    about = "Split large AI diffs into compiling, lossless Git or gh-stack PR layers (pure Rust, zero LLM)."
)]
pub struct Cli {
    /// Path inside the target Git repository (defaults to current working directory).
    #[arg(long, global = true)]
    pub repo: Option<PathBuf>,

    /// Emit machine-readable JSON output for CI pipelines and AI agent harnesses.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Analyze a diff, verify each intermediate slice with compiler oracles, and print the plan.
    Plan(PlanArgs),

    /// Plan, verify, and materialize stacked branches or atomic compiling commits.
    Apply(ApplyArgs),

    /// Verify that an existing sequence of Git branches/commits compiles at every layer.
    Verify(VerifyArgs),

    /// Install a `SKILL.md` definition for Claude Code and/or Codex CLI.
    InitSkill(InitSkillArgs),
}

#[derive(Debug, Clone, Args)]
pub struct SharedSliceArgs {
    /// Git commit range (e.g. `main..HEAD`). Auto-detects `main`/`master` if omitted.
    pub range: Option<String>,

    /// Slice uncommitted working-tree changes (tracked + untracked) relative to HEAD/base.
    #[arg(long)]
    pub uncommitted: bool,

    /// Soft line-of-code target per slice (default: 350).
    #[arg(long)]
    pub max_loc: Option<usize>,

    /// Maximum number of slices to produce (default: 6).
    #[arg(long)]
    pub max_slices: Option<usize>,

    /// Custom shell verification command overriding auto-detected language oracles.
    #[arg(long)]
    pub verify_cmd: Option<String>,

    /// Optional extra verification command for Python (e.g. `pytest --collect-only`).
    #[arg(long)]
    pub python_extra_cmd: Option<String>,

    /// Skip compiler-oracle verification and emit the fast static AST/graph partition only.
    #[arg(long)]
    pub no_verify: bool,

    /// Keep test files colocated in the same slice as the source module they test.
    #[arg(long)]
    pub colocate_tests: bool,
}

impl SharedSliceArgs {
    pub fn apply_overrides(&self, cfg: &mut RuntimeConfig) {
        if let Some(v) = self.max_loc {
            cfg.max_loc = v.max(1);
        }
        if let Some(v) = self.max_slices {
            cfg.max_slices = v.max(1);
        }
        if let Some(v) = &self.verify_cmd {
            cfg.verify_cmd = Some(v.clone());
        }
        if let Some(v) = &self.python_extra_cmd {
            cfg.python_extra_cmd = Some(v.clone());
        }
        if self.no_verify {
            cfg.no_verify = true;
        }
        if self.colocate_tests {
            cfg.colocate_tests = true;
        }
    }
}

#[derive(Debug, Args)]
pub struct PlanArgs {
    #[command(flatten)]
    pub shared: SharedSliceArgs,
}

#[derive(Debug, Args)]
pub struct ApplyArgs {
    #[command(flatten)]
    pub shared: SharedSliceArgs,

    /// Output stack backend.
    #[arg(long, value_enum, default_value_t = EmitMode::GitStack)]
    pub emit: EmitMode,

    /// Branch prefix for `git-stack`, `gh-stack`, and `glab-stack` (default: `slice`).
    #[arg(long)]
    pub prefix: Option<String>,

    /// Target branch name for `--emit commits` (default: `<prefix>/stacked`).
    #[arg(long)]
    pub branch: Option<String>,

    /// Compute and verify the full plan without creating or updating any Git refs.
    #[arg(long)]
    pub dry_run: bool,

    /// For `--emit gh-stack`: also run `gh stack submit --auto` (creates Draft PRs by default).
    #[arg(long)]
    pub submit: bool,

    /// Combine with `--submit` to mark submitted PRs ready for review (`--open`).
    #[arg(long)]
    pub open: bool,
}

#[derive(Debug, Args)]
pub struct VerifyArgs {
    /// Base commit/branch (e.g. `main`).
    pub base: String,

    /// Ordered stack branches/commits from bottom layer to top layer.
    #[arg(required = true)]
    pub layers: Vec<String>,

    /// Custom verification command overriding auto-detected language oracles.
    #[arg(long)]
    pub verify_cmd: Option<String>,
}

#[derive(Debug, Args)]
pub struct InitSkillArgs {
    /// Comma-separated agent targets (default: `claude,codex`).
    #[arg(long, default_value = "claude,codex")]
    pub target: String,
}
