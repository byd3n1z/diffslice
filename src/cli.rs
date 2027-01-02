use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;

use crate::config::{CommitStyle, RuntimeConfig};
use crate::emit::EmitMode;
use crate::explain::ExplainFormat;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "kebab-case")]
pub enum PlanFormat {
    Text,
    Json,
    GithubComment,
}

#[derive(Debug, Parser)]
#[command(
    name = "diffslice",
    version,
    about = "Split large AI diffs into compiling, lossless Git, GitHub (`gh stack`), or GitLab PR layers (pure Rust, zero LLM)."
)]
pub struct Cli {
    /// Path inside the target Git repository (defaults to current working directory).
    #[arg(long, global = true)]
    pub repo: Option<PathBuf>,

    /// Emit machine-readable JSON output (including structured JSON errors) for CI and AI agents.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Plan a real change in a temporary Git repository, without a compiler or network.
    Demo {
        /// Save a self-contained review page. Never replaces an existing file.
        #[arg(long)]
        html: Option<PathBuf>,
    },
    /// Create .diffslice.toml without overwriting an existing configuration.
    Init {
        #[arg(long, value_enum)]
        strategy: Option<crate::config::Strategy>,
        #[arg(long)]
        max_loc: Option<std::num::NonZeroUsize>,
        #[arg(long)]
        max_slices: Option<std::num::NonZeroUsize>,
        /// Accept defaults for omitted values without prompting.
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Inspect local recovery options without modifying any refs or files.
    Recover,
    /// Describe the local repository, tool availability and configuration.
    Doctor,
    /// Evaluate a freshly computed plan against [policy] in .diffslice.toml.
    Check(SharedSliceArgs),
    /// Render an offline review from a saved plan without executing checks.
    Report {
        #[arg(long)]
        from_plan: PathBuf,
        #[arg(long,value_enum,default_value_t=ReportFormat::Markdown)]
        format: ReportFormat,
        #[arg(long, short)]
        output: Option<PathBuf>,
    },
    /// Inspect managed stacks or adopt existing branches.
    #[command(subcommand)]
    Stack(StackCommand),
    /// Analyze a diff, verify each intermediate slice with compiler oracles, and print the plan.
    Plan(PlanArgs),

    /// Plan, verify, and materialize stacked branches or atomic compiling commits.
    Apply(ApplyArgs),

    /// Verify that an existing sequence of Git branches/commits descends linearly and compiles at every layer.
    Verify(VerifyArgs),

    /// Atomically undo the last `diffslice apply`, `restack`, or `absorb` ref changes from the local operation journal.
    Undo(UndoArgs),

    /// Rebase an active stack onto an updated base or amended lower branch, verifying every layer with compiler oracles.
    Restack(RestackArgs),

    /// Route uncommitted or staged working-tree review fixes into the exact owning stack layer and rebase upper slices cleanly.
    Absorb(AbsorbArgs),

    /// Launch the interactive Ratatui terminal studio to inspect diffs, move units within DAG bounds, rename commits, verify, and apply.
    Tui(TuiArgs),

    /// Run DiffSlice's built-in stdio JSON-RPC 2.0 Model Context Protocol (MCP) server for Cursor, VS Code, Zed, and Claude Desktop.
    Mcp,

    /// Inspect why files/units were grouped or ordered together, detect dependency cycles, and export Mermaid/DOT graphs.
    Explain(ExplainArgs),

    /// Safely remove stale or already-merged local `<prefix>/*` stack branches (never touches checked-out branches).
    Clean(CleanArgs),

    /// Generate shell completion scripts for bash, zsh, fish, powershell, or elvish.
    Completions(CompletionsArgs),

    /// Install a `SKILL.md` runbook or IDE MCP config (`claude`, `codex`, `cursor`, `vscode`, `zed`, `claude-desktop`).
    InitSkill(InitSkillArgs),
}

#[derive(Debug, Clone, Args)]
pub struct SharedSliceArgs {
    /// Choose a partitioning objective.
    #[arg(long, value_enum)]
    pub strategy: Option<crate::config::Strategy>,
    /// Control verification reuse within this invocation.
    #[arg(long, value_enum)]
    pub cache: Option<CacheMode>,
    /// Resolve CODEOWNERS against the trusted base instead of the proposed target.
    #[arg(long)]
    pub base_owners: bool,
    /// Require exclusive owner boundaries or treat them as preferences.
    #[arg(long, value_enum, conflicts_with = "no_respect_codeowners")]
    pub owner_policy: Option<OwnerPolicy>,
    /// Git commit range (e.g. `main..HEAD`). Auto-detects CI base / `origin/HEAD` / `main` if omitted.
    pub range: Option<String>,

    /// Slice uncommitted working-tree changes relative to HEAD (or `merge-base(base, HEAD)`).
    #[arg(long, conflicts_with = "staged")]
    pub uncommitted: bool,

    /// Slice only staged changes currently in the Git index (never sweeps untracked files).
    #[arg(long, conflicts_with = "uncommitted")]
    pub staged: bool,

    /// With `--uncommitted`: exclude untracked files (`git add -u` instead of `git add -A`).
    #[arg(long, requires = "uncommitted")]
    pub no_untracked: bool,

    /// Exclude matching paths or suffixes (e.g. `--exclude .env --exclude *.log`). Repeatable.
    #[arg(long = "exclude")]
    pub excludes: Vec<String>,

    /// Soft line-of-code target per slice (default: 350).
    #[arg(long)]
    pub max_loc: Option<usize>,

    /// Maximum number of slices to produce (default: 6).
    #[arg(long)]
    pub max_slices: Option<usize>,

    /// Custom shell verification command overriding auto-detected language oracles.
    #[arg(long, conflicts_with = "no_verify")]
    pub verify_cmd: Option<String>,

    /// Optional extra verification command for Python (e.g. `pytest --collect-only`).
    #[arg(long)]
    pub python_extra_cmd: Option<String>,

    /// Skip compiler-oracle verification and emit the fast static AST/graph partition only.
    #[arg(long, conflicts_with = "verify")]
    pub no_verify: bool,

    /// Explicitly enable compiler-oracle verification (overrides `no_verify = true` in `.diffslice.toml`).
    #[arg(long)]
    pub verify: bool,

    /// Keep test files colocated in the same slice as the source module they test.
    #[arg(long, overrides_with = "no_colocate_tests")]
    pub colocate_tests: bool,

    /// Keep tests in a dedicated final layer (overrides `colocate_tests = true` in `.diffslice.toml`).
    #[arg(long, overrides_with = "colocate_tests")]
    pub no_colocate_tests: bool,

    /// Progressively split large newly added source files along AST declaration boundaries.
    #[arg(long, overrides_with = "no_split_new_files")]
    pub split_new_files: bool,

    /// Keep newly added files atomic (overrides `split_new_files = true` in `.diffslice.toml`).
    #[arg(long, overrides_with = "split_new_files")]
    pub no_split_new_files: bool,

    /// Maximum concurrent oracle processes when multiple independent oracles run on a slice (default: 4).
    #[arg(long)]
    pub jobs: Option<usize>,

    /// Softly separate slices by `.github/CODEOWNERS` ownership to avoid mixing unrelated review teams.
    #[arg(long, overrides_with = "no_respect_codeowners")]
    pub respect_codeowners: bool,

    /// Disable CODEOWNERS tie-breaking (overrides `respect_codeowners = true` in `.diffslice.toml`).
    #[arg(long, overrides_with = "respect_codeowners")]
    pub no_respect_codeowners: bool,

    /// Wall-clock timeout in seconds per oracle invocation (`0` disables timeout; default: 120).
    #[arg(long)]
    pub oracle_timeout: Option<u64>,

    /// Print per-slice verification progress and failing diagnostics to stderr.
    #[arg(short, long)]
    pub verbose: bool,
}

impl SharedSliceArgs {
    pub fn source(&self) -> crate::git::RangeOptions<'_> {
        crate::git::RangeOptions {
            range: self.range.as_deref(),
            staged: self.staged,
            uncommitted: self.uncommitted,
            no_untracked: self.no_untracked,
            excludes: &self.excludes,
        }
    }
    pub fn apply_overrides(&self, cfg: &mut RuntimeConfig) {
        if let Some(v) = self.strategy {
            cfg.strategy = v;
        }
        if let Some(v) = self.cache {
            cfg.cache = v == CacheMode::On;
        }
        cfg.base_owners |= self.base_owners;
        if let Some(v) = self.owner_policy {
            cfg.strict_owners = v == OwnerPolicy::Strict;
            cfg.respect_codeowners = true;
        }
        if self.no_respect_codeowners {
            cfg.strict_owners = false;
        }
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
        } else if self.verify || self.verify_cmd.is_some() {
            cfg.no_verify = false;
        }
        if self.colocate_tests {
            cfg.colocate_tests = true;
        } else if self.no_colocate_tests {
            cfg.colocate_tests = false;
        }
        if self.split_new_files {
            cfg.split_new_files = true;
        } else if self.no_split_new_files {
            cfg.split_new_files = false;
        }
        if let Some(j) = self.jobs {
            cfg.jobs = j.max(1);
        }
        if self.respect_codeowners {
            cfg.respect_codeowners = true;
        } else if self.no_respect_codeowners {
            cfg.respect_codeowners = false;
        }
        if let Some(t) = self.oracle_timeout {
            cfg.oracle_timeout_secs = t;
        }
        if self.verbose {
            cfg.verbose = true;
        }
    }
}

#[derive(Debug, Args)]
pub struct PlanArgs {
    /// Compare deduplicated static candidates. Does not run compilers or write a plan.
    #[arg(long, conflicts_with_all=["save_plan","interactive","verify_cmd","verify","strategy"])]
    pub compare: bool,
    #[command(flatten)]
    pub shared: SharedSliceArgs,

    /// Output presentation format (`text`, `json`, or `github-comment` for sticky PR comments).
    #[arg(long, value_enum)]
    pub format: Option<PlanFormat>,

    /// Open the interactive Ratatui TUI studio to inspect/reorder slices before saving or exiting.
    #[arg(short, long)]
    pub interactive: bool,

    /// Save the verified plan to a JSON file that can be edited and passed to `apply --from-plan`.
    #[arg(long)]
    pub save_plan: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct ApplyArgs {
    #[command(flatten)]
    pub shared: SharedSliceArgs,

    /// Apply a previously saved (and optionally customized) JSON plan file after validation and fresh verification.
    #[arg(long)]
    pub from_plan: Option<PathBuf>,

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

    /// Allow overwriting existing local branches (never overwrites currently checked-out branches).
    #[arg(short, long)]
    pub force: bool,

    /// Also remove stale branches under `<prefix>/*` left over from an earlier stack run.
    #[arg(long)]
    pub prune_prefix: bool,

    /// Commit subject format (`conventional` or `slice`).
    #[arg(long, value_enum)]
    pub commit_style: Option<CommitStyle>,

    /// Optional prefix prepended to every emitted commit/PR subject (e.g. `[PROJ-123]`).
    #[arg(long)]
    pub title_prefix: Option<String>,

    /// Append a DCO `Signed-off-by` trailer to every emitted commit.
    #[arg(short = 's', long)]
    pub signoff: bool,

    /// GPG/SSH-sign every emitted commit (`-S`), overriding `commit.gpgsign`.
    #[arg(short = 'S', long, overrides_with = "no_gpg_sign")]
    pub gpg_sign: bool,

    /// Disable GPG/SSH commit signing even if `commit.gpgsign = true`.
    #[arg(long, overrides_with = "gpg_sign")]
    pub no_gpg_sign: bool,

    /// Additional commit trailer lines (e.g. `--trailer "Ticket: PROJ-123"`). Repeatable.
    #[arg(long = "trailer")]
    pub trailers: Vec<String>,

    /// Print the Markdown PR/MR stack navigation table to stdout in human mode.
    #[arg(long)]
    pub print_stack_md: bool,

    /// For `--emit gh-stack` / `--emit glab-stack`: push and open Draft PRs/MRs automatically.
    #[arg(long)]
    pub submit: bool,

    /// Combine with `--submit` to mark submitted PRs/MRs ready for review (non-draft).
    #[arg(long, requires = "submit")]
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

    /// Optional extra verification command for Python (e.g. `pytest --collect-only`).
    #[arg(long)]
    pub python_extra_cmd: Option<String>,

    /// Fail if the top layer has any pre-existing compiler errors (disables Baseline Diagnostic-Diff leniency).
    #[arg(long)]
    pub strict: bool,

    /// Wall-clock timeout in seconds per oracle invocation (`0` disables timeout; default: 120).
    #[arg(long)]
    pub oracle_timeout: Option<u64>,
}

#[derive(Debug, Args)]
pub struct UndoArgs {
    #[arg(long)]
    pub dry_run: bool,
    /// Revert even if emitted branches were moved manually after `diffslice apply`.
    #[arg(short, long)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct RestackArgs {
    /// Explicit ordered stack branches to restack (auto-discovers from stack state / `--prefix` if omitted).
    pub layers: Vec<String>,

    /// Branch prefix to discover stack branches (defaults to `.diffslice.toml` `branch_prefix` or `slice`).
    #[arg(long)]
    pub prefix: Option<String>,

    /// New base commit/branch to replay the stack onto (defaults to layer 1's current parent).
    #[arg(long)]
    pub onto: Option<String>,

    /// Custom verification command overriding auto-detected language oracles.
    #[arg(long, conflicts_with = "no_verify")]
    pub verify_cmd: Option<String>,

    /// Skip compiler-oracle verification of rebased layers.
    #[arg(long)]
    pub no_verify: bool,

    /// Preview rebased commit SHAs without updating any local branch refs.
    #[arg(long)]
    pub dry_run: bool,

    /// GPG/SSH-sign rebased commits (`-S`).
    #[arg(short = 'S', long, overrides_with = "no_gpg_sign")]
    pub gpg_sign: bool,

    /// Disable GPG/SSH signing even if `commit.gpgsign = true`.
    #[arg(long, overrides_with = "gpg_sign")]
    pub no_gpg_sign: bool,
}

#[derive(Debug, Args)]
pub struct AbsorbArgs {
    /// Resolve ambiguous ownership explicitly (one-based).
    #[arg(long, value_name = "PATH[#HUNK]=LAYER")]
    pub assign: Vec<String>,
    /// Explicit ordered stack branches to absorb into (auto-discovers from stack state / `--prefix` if omitted).
    pub layers: Vec<String>,

    /// Branch prefix to discover active stack branches.
    #[arg(long)]
    pub prefix: Option<String>,

    /// Absorb only staged changes currently in the Git index.
    #[arg(long)]
    pub staged: bool,

    /// Exclude untracked files when absorbing uncommitted changes.
    #[arg(long)]
    pub no_untracked: bool,

    /// Exclude matching paths or suffixes. Repeatable.
    #[arg(long = "exclude")]
    pub excludes: Vec<String>,

    /// Custom verification command overriding auto-detected language oracles.
    #[arg(long, conflicts_with = "no_verify")]
    pub verify_cmd: Option<String>,

    /// Skip compiler-oracle verification of absorbed layers.
    #[arg(long)]
    pub no_verify: bool,

    /// Preview routing assignments and new commit SHAs without modifying refs.
    #[arg(long)]
    pub dry_run: bool,

    /// GPG/SSH-sign amended/rebased commits (`-S`).
    #[arg(short = 'S', long, overrides_with = "no_gpg_sign")]
    pub gpg_sign: bool,

    /// Disable GPG/SSH signing.
    #[arg(long, overrides_with = "gpg_sign")]
    pub no_gpg_sign: bool,
}

#[derive(Debug, Args)]
pub struct TuiArgs {
    #[command(flatten)]
    pub shared: SharedSliceArgs,

    /// Enter previews the selected mode, y confirms, q discards edits.
    #[arg(long, value_enum, default_value_t = EmitMode::GitStack)]
    pub emit: EmitMode,

    /// Branch prefix when applying from the TUI.
    #[arg(long)]
    pub prefix: Option<String>,

    /// Save the edited TUI plan to a JSON file on exit/confirm.
    #[arg(long)]
    pub save_plan: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct ExplainArgs {
    /// Explain recorded final boundaries without running compilers.
    #[arg(long,conflicts_with_all=["range","staged","uncommitted"])]
    pub from_plan: Option<PathBuf>,
    #[arg(long, requires = "from_plan")]
    pub slice: Option<usize>,
    #[command(flatten)]
    pub shared: SharedSliceArgs,

    /// Filter explanation to units matching this path (or substring) and their 1-hop dependencies.
    #[arg(long)]
    pub path: Option<String>,

    /// Output format (`text`, `mermaid`, `dot`, or `json`).
    #[arg(long, value_enum, default_value_t = ExplainFormat::Text)]
    pub format: ExplainFormat,
}

#[derive(Debug, Args)]
pub struct CleanArgs {
    /// Explicitly select an unmerged managed branch. Repeat as needed.
    #[arg(long, conflicts_with = "merged")]
    pub include_unmerged: Vec<String>,
    /// Branch prefix to clean (defaults to `.diffslice.toml` `branch_prefix` or `slice`).
    #[arg(long)]
    pub prefix: Option<String>,

    /// Only delete branches whose tip is already an ancestor of `--base` (or the default base branch).
    #[arg(long)]
    pub merged: bool,

    /// Base branch/commit used with `--merged` (auto-detected if omitted).
    #[arg(long)]
    pub base: Option<String>,

    /// Preview which branches would be deleted without modifying any Git refs.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct CompletionsArgs {
    /// Target shell (`bash`, `zsh`, `fish`, `powershell`, or `elvish`).
    #[arg(value_enum)]
    pub shell: Shell,
}

#[derive(Debug, Args)]
pub struct InitSkillArgs {
    /// Comma-separated agent targets (default: `claude,codex`).
    #[arg(long, default_value = "claude,codex")]
    pub target: String,

    /// Overwrite existing `SKILL.md` files.
    #[arg(short, long)]
    pub force: bool,

    /// Install under the user's home directory (`~/.claude/...`, `~/.agents/...`) instead of the repo.
    #[arg(long)]
    pub global: bool,

    /// Print the generated `SKILL.md` to stdout without writing any files.
    #[arg(long)]
    pub print: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ReportFormat {
    Markdown,
    Html,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CacheMode {
    On,
    Off,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OwnerPolicy {
    Soft,
    Strict,
}
#[derive(Debug, Subcommand)]
pub enum StackCommand {
    /// Display the review chain. Optionally read GitHub PRs using gh.
    Dashboard {
        #[arg(long)]
        prefix: String,
        /// Read PRs from an explicit OWNER/REPO using the authenticated gh CLI.
        #[arg(long)]
        github: Option<String>,
        /// Expected base of the first PR.
        #[arg(long)]
        base: Option<String>,
    },
    List,
    Status {
        #[arg(long)]
        prefix: Option<String>,
    },
    History,
    Adopt {
        #[arg(long)]
        prefix: String,
        #[arg(required = true)]
        layers: Vec<String>,
        #[arg(long)]
        dry_run: bool,
    },
}
