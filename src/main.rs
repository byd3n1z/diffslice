use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{CommandFactory, Parser};

use diffslice::analysis::ast::Language;
use diffslice::analysis::graph::DependencyGraph;
use diffslice::cli::{ApplyArgs, Cli, Commands, ExplainArgs, PlanFormat, VerifyArgs};
use diffslice::config::{RepoConfig, RuntimeConfig};
use diffslice::emit::commits::emit_commits;
use diffslice::emit::gh_stack::emit_gh_stack;
use diffslice::emit::git_stack::emit_git_stack;
use diffslice::emit::glab_stack::emit_glab_stack;
use diffslice::emit::narrative::render_github_pr_comment;
use diffslice::emit::skill::{skill_markdown, write_agent_skills};
use diffslice::emit::{EmitMode, EmitOptions, run_clean, run_undo};
use diffslice::error::{DiffSliceError, Result};
use diffslice::explain::{
    ExplainFormat, build_explain_report, render_explain_dot, render_explain_mermaid,
    render_explain_text,
};
use diffslice::git::diff::extract_file_diffs;
use diffslice::git::synth::{PrefixState, verify_lossless_tree, write_prefix_tree};
use diffslice::git::worktree::{ScratchWorktree, check_interrupted, install_ctrlc_handler};
use diffslice::git::{GitRepo, RangeOptions};
use diffslice::oracle::{OracleContext, Severity, count_error_signatures, select_oracles};
use diffslice::output::{
    PlanOutput, SavedPlan, VerifyLayerStatus, VerifyOutput, print_clean_human, print_plan_human,
    print_undo_human, print_verify_human,
};
use diffslice::planner::converge::{ConvergeRequest, converge_and_verify};
use diffslice::planner::partition::initial_partition;

fn main() -> ExitCode {
    install_ctrlc_handler();
    let cli = Cli::parse();
    let json_mode = cli.json;
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(DiffSliceError::VerificationReportedFailure) => ExitCode::from(2),
        Err(err) => {
            if json_mode {
                if let Ok(payload) = serde_json::to_string_pretty(&err.to_json_envelope()) {
                    println!("{payload}");
                } else {
                    eprintln!("error: {err}");
                }
            } else {
                eprintln!("error: {err}");
            }
            ExitCode::from(err.exit_code() as u8)
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    // Allow `completions`, `init-skill --print`, and `init-skill --global` to work outside a Git repo.
    if let Commands::Completions(ref args) = cli.command {
        let mut cmd = Cli::command();
        clap_complete::generate(args.shell, &mut cmd, "diffslice", &mut io::stdout());
        return Ok(());
    }
    if let Commands::InitSkill(ref args) = cli.command {
        if args.print {
            print!("{}", skill_markdown());
            return Ok(());
        }
        if args.global {
            let targets = parse_targets(&args.target);
            let dummy = std::env::current_dir()?;
            let paths = write_agent_skills(&dummy, &targets, args.force, true)?;
            emit_init_skill_output(&paths, cli.json)?;
            return Ok(());
        }
    }

    let start_dir = match cli.repo {
        Some(p) => p,
        None => std::env::current_dir()?,
    };
    let repo = GitRepo::discover(&start_dir)?;
    let repo_cfg = RepoConfig::load_from_repo(&repo.root)?;

    match cli.command {
        Commands::Plan(args) => {
            let mut cfg = repo_cfg.into_runtime();
            args.shared.apply_overrides(&mut cfg);

            let range = repo.resolve_range(&RangeOptions {
                range: args.shared.range.as_deref(),
                uncommitted: args.shared.uncommitted,
                staged: args.shared.staged,
                no_untracked: args.shared.no_untracked,
                excludes: &args.shared.excludes,
            })?;
            let file_diffs = extract_file_diffs(&repo, &range.base_tree, &range.target_tree)?;
            let changed_paths: Vec<String> = file_diffs.iter().map(|f| f.path.clone()).collect();
            let dag = DependencyGraph::build(&repo, &range, &file_diffs, &cfg);
            let initial = initial_partition(&dag, &cfg);
            let (oracles, notes) =
                select_oracles(&repo.root, &dag.detected_languages, &changed_paths, &cfg);
            let report = converge_and_verify(ConvergeRequest {
                repo: &repo,
                range: &range,
                file_diffs: &file_diffs,
                dag: &dag,
                initial_slices: initial,
                oracles: &oracles,
                notes,
                cfg: &cfg,
            })?;

            if let Some(save_path) = &args.save_plan {
                let saved = SavedPlan {
                    schema_version: 1,
                    range: range.clone(),
                    total_files: file_diffs.len(),
                    total_units: dag.units.len(),
                    graph_edges: dag.edge_count,
                    report: report.clone(),
                };
                if let Some(parent) = save_path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    std::fs::create_dir_all(parent)?;
                }
                let raw = serde_json::to_string_pretty(&saved)
                    .map_err(|e| DiffSliceError::Environment(e.to_string()))?;
                std::fs::write(save_path, raw)?;
            }

            let out = PlanOutput {
                range: &range,
                total_files: file_diffs.len(),
                total_units: dag.units.len(),
                graph_edges: dag.edge_count,
                report: &report,
                emit: None,
            };

            let effective_fmt = if cli.json {
                PlanFormat::Json
            } else {
                args.format.unwrap_or(PlanFormat::Text)
            };

            match effective_fmt {
                PlanFormat::Json => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&out)
                            .map_err(|e| DiffSliceError::Environment(e.to_string()))?
                    );
                }
                PlanFormat::GithubComment => {
                    print!("{}", render_github_pr_comment(&out, &dag));
                }
                PlanFormat::Text => {
                    print_plan_human(&out, false);
                }
            }
            Ok(())
        }

        Commands::Apply(args) => run_apply(&repo, repo_cfg.into_runtime(), args, cli.json),

        Commands::Verify(args) => run_verify(&repo, repo_cfg.into_runtime(), args, cli.json),

        Commands::Undo(args) => {
            let res = run_undo(&repo, args.force)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| DiffSliceError::Environment(e.to_string()))?
                );
            } else {
                print_undo_human(&res);
            }
            Ok(())
        }

        Commands::Explain(args) => run_explain(&repo, repo_cfg.into_runtime(), args, cli.json),

        Commands::Clean(args) => {
            let cfg = repo_cfg.into_runtime();
            let prefix = args.prefix.unwrap_or(cfg.branch_prefix);
            let res = run_clean(
                &repo,
                &prefix,
                args.merged,
                args.base.as_deref(),
                args.dry_run,
            )?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| DiffSliceError::Environment(e.to_string()))?
                );
            } else {
                print_clean_human(&res);
            }
            Ok(())
        }

        Commands::Completions(_) => unreachable!("handled prior to repo discovery"),

        Commands::InitSkill(args) => {
            let targets = parse_targets(&args.target);
            let paths = write_agent_skills(&repo.root, &targets, args.force, false)?;
            emit_init_skill_output(&paths, cli.json)
        }
    }
}

fn run_explain(
    repo: &GitRepo,
    mut cfg: RuntimeConfig,
    args: ExplainArgs,
    json_out: bool,
) -> Result<()> {
    args.shared.apply_overrides(&mut cfg);
    let range = repo.resolve_range(&RangeOptions {
        range: args.shared.range.as_deref(),
        uncommitted: args.shared.uncommitted,
        staged: args.shared.staged,
        no_untracked: args.shared.no_untracked,
        excludes: &args.shared.excludes,
    })?;
    let file_diffs = extract_file_diffs(repo, &range.base_tree, &range.target_tree)?;
    let dag = DependencyGraph::build(repo, &range, &file_diffs, &cfg);
    let slices = initial_partition(&dag, &cfg);

    let effective_fmt = if json_out {
        ExplainFormat::Json
    } else {
        args.format
    };

    match effective_fmt {
        ExplainFormat::Json => {
            let report = build_explain_report(&dag, &slices, args.path.as_deref());
            println!(
                "{}",
                serde_json::to_string_pretty(&report)
                    .map_err(|e| DiffSliceError::Environment(e.to_string()))?
            );
        }
        ExplainFormat::Text => {
            let report = build_explain_report(&dag, &slices, args.path.as_deref());
            print!("{}", render_explain_text(&report));
        }
        ExplainFormat::Mermaid => {
            print!(
                "{}",
                render_explain_mermaid(&dag, &slices, args.path.as_deref())
            );
        }
        ExplainFormat::Dot => {
            print!(
                "{}",
                render_explain_dot(&dag, &slices, args.path.as_deref())
            );
        }
    }
    Ok(())
}

fn run_apply(
    repo: &GitRepo,
    mut cfg: RuntimeConfig,
    args: ApplyArgs,
    json_out: bool,
) -> Result<()> {
    validate_apply_flags(&args)?;
    args.shared.apply_overrides(&mut cfg);

    let prefix = args
        .prefix
        .clone()
        .unwrap_or_else(|| cfg.branch_prefix.clone());
    let commit_style = args.commit_style.unwrap_or(cfg.commit_style);
    let title_prefix = args.title_prefix.clone().or(cfg.title_prefix.clone());
    let signoff = args.signoff || cfg.signoff;
    let gpg_sign = if args.gpg_sign {
        Some(true)
    } else if args.no_gpg_sign {
        Some(false)
    } else {
        cfg.gpg_sign
    };
    let mut trailers = cfg.trailers.clone();
    trailers.extend(args.trailers.clone());

    let (range, total_files, dag, report) = if let Some(plan_path) = &args.from_plan {
        load_and_resynthesize_plan(repo, plan_path, &cfg)?
    } else {
        let range = repo.resolve_range(&RangeOptions {
            range: args.shared.range.as_deref(),
            uncommitted: args.shared.uncommitted,
            staged: args.shared.staged,
            no_untracked: args.shared.no_untracked,
            excludes: &args.shared.excludes,
        })?;
        let file_diffs = extract_file_diffs(repo, &range.base_tree, &range.target_tree)?;
        let changed_paths: Vec<String> = file_diffs.iter().map(|f| f.path.clone()).collect();
        let dag = DependencyGraph::build(repo, &range, &file_diffs, &cfg);
        let initial = initial_partition(&dag, &cfg);
        let (oracles, notes) =
            select_oracles(&repo.root, &dag.detected_languages, &changed_paths, &cfg);
        let report = converge_and_verify(ConvergeRequest {
            repo,
            range: &range,
            file_diffs: &file_diffs,
            dag: &dag,
            initial_slices: initial,
            oracles: &oracles,
            notes,
            cfg: &cfg,
        })?;
        (range, file_diffs.len(), dag, report)
    };

    let emit_opts = EmitOptions {
        prefix: prefix.clone(),
        branch: args.branch.clone(),
        dry_run: args.dry_run,
        force: args.force,
        prune_prefix: args.prune_prefix,
        submit: args.submit,
        open_ready: args.open,
        commit_style,
        title_prefix,
        signoff,
        gpg_sign,
        trailers,
    };

    let emit_res = match args.emit {
        EmitMode::GitStack => emit_git_stack(
            repo,
            &range,
            Some(&dag),
            &report.slices,
            &emit_opts,
            EmitMode::GitStack,
        )?,
        EmitMode::GlabStack => {
            emit_glab_stack(repo, &range, Some(&dag), &report.slices, &emit_opts)?
        }
        EmitMode::Commits => {
            let branch = args
                .branch
                .clone()
                .unwrap_or_else(|| format!("{}/stacked", prefix.trim_end_matches('/')));
            emit_commits(
                repo,
                &range,
                Some(&dag),
                &report.slices,
                &branch,
                &emit_opts,
            )?
        }
        EmitMode::GhStack => emit_gh_stack(repo, &range, Some(&dag), &report.slices, &emit_opts)?,
    };

    let out = PlanOutput {
        range: &range,
        total_files,
        total_units: dag.units.len(),
        graph_edges: dag.edge_count,
        report: &report,
        emit: Some(&emit_res),
    };
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&out)
                .map_err(|e| DiffSliceError::Environment(e.to_string()))?
        );
    } else {
        print_plan_human(&out, args.print_stack_md);
    }
    Ok(())
}

/// Load a saved plan JSON, verify its `base_tree` & `target_tree` still exist, re-synthesize all
/// prefix trees from the (potentially edited) slice grouping, and strictly enforce the lossless
/// `tree(Slice_N) == tree(target)` invariant before emitting.
fn load_and_resynthesize_plan(
    repo: &GitRepo,
    plan_path: &PathBuf,
    cfg: &RuntimeConfig,
) -> Result<(
    diffslice::git::ResolvedRange,
    usize,
    DependencyGraph,
    diffslice::planner::converge::ConvergenceReport,
)> {
    let raw = std::fs::read_to_string(plan_path)?;
    let mut saved: SavedPlan = serde_json::from_str(&raw).map_err(|e| {
        DiffSliceError::Config(format!(
            "failed to parse saved plan `{}`: {e}",
            plan_path.display()
        ))
    })?;

    // Re-extract diffs & DAG so even if the user edited unit assignments or titles in the plan
    // JSON, every prefix tree SHA is freshly computed and strictly verified lossless!
    let file_diffs = extract_file_diffs(repo, &saved.range.base_tree, &saved.range.target_tree)?;
    let dag = DependencyGraph::build(repo, &saved.range, &file_diffs, cfg);

    let mut cumulative = Vec::new();
    let mut last_tree = saved.range.base_tree.clone();
    for (idx, slice) in saved.report.slices.iter_mut().enumerate() {
        slice.index = idx + 1;
        for &uid in &slice.unit_ids {
            if uid >= dag.units.len() {
                return Err(DiffSliceError::Config(format!(
                    "saved plan references out-of-range unit id {uid} (repo diff has {} units)",
                    dag.units.len()
                )));
            }
        }
        cumulative.extend_from_slice(&slice.unit_ids);
        let state = PrefixState::build(
            &file_diffs,
            &dag.units,
            &dag.analyses,
            &dag.old_analyses,
            &cumulative,
        );
        let tree_sha = write_prefix_tree(repo, &saved.range.base_tree, &state)?;
        slice.tree_sha = Some(tree_sha.clone());
        last_tree = tree_sha;
    }

    verify_lossless_tree(&last_tree, &saved.range.target_tree)?;
    saved.report.lossless_verified = true;

    Ok((saved.range, file_diffs.len(), dag, saved.report))
}

fn validate_apply_flags(args: &ApplyArgs) -> Result<()> {
    if args.submit && !matches!(args.emit, EmitMode::GhStack | EmitMode::GlabStack) {
        return Err(DiffSliceError::Config(
            "`--submit` is only supported with `--emit gh-stack` or `--emit glab-stack`"
                .to_string(),
        ));
    }
    if args.branch.is_some() && args.emit != EmitMode::Commits {
        return Err(DiffSliceError::Config(
            "`--branch` is only supported with `--emit commits` (use `--prefix` for stacked branch modes)"
                .to_string(),
        ));
    }
    if args.prune_prefix && args.emit == EmitMode::Commits {
        return Err(DiffSliceError::Config(
            "`--prune-prefix` is only supported with branch-stack emit modes".to_string(),
        ));
    }
    Ok(())
}

fn run_verify(
    repo: &GitRepo,
    mut cfg: RuntimeConfig,
    args: VerifyArgs,
    json_out: bool,
) -> Result<()> {
    if let Some(cmd) = args.verify_cmd {
        cfg.verify_cmd = Some(cmd);
    }
    if let Some(extra) = args.python_extra_cmd {
        cfg.python_extra_cmd = Some(extra);
    }
    if let Some(t) = args.oracle_timeout {
        cfg.oracle_timeout_secs = t;
    }

    let base_commit = repo.rev_parse(&args.base)?;
    let top_rev = args
        .layers
        .last()
        .ok_or_else(|| DiffSliceError::Config("at least one layer ref is required".to_string()))?;
    let top_commit = repo.rev_parse(top_rev)?;

    let base_tree = repo.rev_parse(&format!("{base_commit}^{{tree}}"))?;
    let top_tree = repo.rev_parse(&format!("{top_commit}^{{tree}}"))?;
    let diffs = extract_file_diffs(repo, &base_tree, &top_tree)?;
    let changed_paths: Vec<String> = diffs.iter().map(|f| f.path.clone()).collect();
    let mut langs = BTreeSet::new();
    for fd in &diffs {
        let l = Language::from_path(&fd.path);
        if l != Language::Other {
            langs.insert(l);
        }
    }

    let (oracles, _notes) = select_oracles(&repo.root, &langs, &changed_paths, &cfg);
    if oracles.is_empty() {
        return Err(DiffSliceError::Oracle(
            "no compiler oracle detected; pass `--verify-cmd \"<cmd>\"`".to_string(),
        ));
    }

    let wt = ScratchWorktree::create(repo, &top_commit, &cfg.link_paths)?;
    let root_venv = wt.root_venv_dir();
    let pycache_dir = wt.pycache_dir().to_path_buf();
    let cargo_target_dir = repo.git_dir.join("diffslice").join("cargo-target");

    // Baseline on top layer.
    let mut baseline_counts: HashMap<String, usize> = HashMap::new();
    let mut baseline_exit_codes: HashMap<String, i32> = HashMap::new();

    for oracle in &oracles {
        check_interrupted()?;
        let ctx = OracleContext {
            worktree_root: &wt.path,
            repo_root: &repo.root,
            root_venv: root_venv.as_deref(),
            pycache_dir: &pycache_dir,
            cargo_target_dir: &cargo_target_dir,
            timeout_secs: cfg.oracle_timeout_secs,
        };
        let outcome = oracle.run(&ctx)?;
        let err_count = outcome.error_diagnostics().count();
        if outcome.exit_code != 0 && (err_count == 0 || args.strict) {
            return Err(DiffSliceError::Oracle(format!(
                "Top layer `{top_rev}` fails oracle `{}` (exit {}):\n{}",
                outcome.oracle_name, outcome.exit_code, outcome.raw_output_snippet
            )));
        }
        baseline_exit_codes.insert(outcome.oracle_name.clone(), outcome.exit_code);
        if !args.strict {
            for (sig, cnt) in count_error_signatures(&outcome.oracle_name, &outcome.diagnostics) {
                *baseline_counts.entry(sig).or_insert(0) += cnt;
            }
        }
    }
    wt.purge_generated_artifacts();

    let mut statuses = Vec::with_capacity(args.layers.len());
    let mut all_passed = true;
    let mut prev_commit = base_commit.clone();

    for rev in &args.layers {
        check_interrupted()?;
        let commit_sha = repo.rev_parse(rev)?;
        let ancestry_ok = repo.is_ancestor(&prev_commit, &commit_sha);

        let out = std::process::Command::new("git")
            .current_dir(&wt.path)
            .args(["checkout", "--force", "--detach", &commit_sha])
            .output()
            .map_err(|e| DiffSliceError::Git(format!("scratch checkout failed: {e}")))?;
        if !out.status.success() {
            return Err(DiffSliceError::Git(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ));
        }

        let mut new_errors = 0usize;
        let mut opaque_fail = false;
        let mut sample_error = if !ancestry_ok {
            Some(format!(
                "`{rev}` is not a linear descendant of previous layer `{prev_commit}`"
            ))
        } else {
            None
        };
        let mut total_ms = 0u128;

        for oracle in &oracles {
            check_interrupted()?;
            let ctx = OracleContext {
                worktree_root: &wt.path,
                repo_root: &repo.root,
                root_venv: root_venv.as_deref(),
                pycache_dir: &pycache_dir,
                cargo_target_dir: &cargo_target_dir,
                timeout_secs: cfg.oracle_timeout_secs,
            };
            let outcome = oracle.run(&ctx)?;
            total_ms += outcome.duration_ms;

            let mut seen_this_run: HashMap<String, usize> = HashMap::new();
            let mut layer_new = 0usize;
            let mut total_errors_here = 0usize;

            for d in outcome.diagnostics {
                if d.severity != Severity::Error {
                    continue;
                }
                total_errors_here += 1;
                let key = format!("{}::{}", outcome.oracle_name, d.signature);
                let seen = seen_this_run.entry(key.clone()).or_insert(0);
                *seen += 1;
                let allowed = baseline_counts.get(&key).copied().unwrap_or(0);
                if *seen > allowed {
                    layer_new += 1;
                    if sample_error.is_none() {
                        sample_error = Some(d.raw_line);
                    }
                }
            }

            new_errors += layer_new;
            let baseline_exit = baseline_exit_codes
                .get(&outcome.oracle_name)
                .copied()
                .unwrap_or(0);
            if outcome.exit_code != 0
                && (total_errors_here == 0 || (baseline_exit == 0 && layer_new == 0))
            {
                opaque_fail = true;
                if sample_error.is_none() {
                    sample_error = Some(outcome.raw_output_snippet);
                }
            }
        }

        wt.purge_generated_artifacts();

        let passed = ancestry_ok && new_errors == 0 && !opaque_fail;
        if !passed {
            all_passed = false;
        }
        statuses.push(VerifyLayerStatus {
            rev: rev.clone(),
            commit_sha: commit_sha.clone(),
            ancestry_ok,
            passed,
            new_error_count: new_errors,
            sample_error,
            duration_ms: total_ms,
        });
        prev_commit = commit_sha;
    }

    wt.cleanup()?;

    let verify_out = VerifyOutput {
        base: args.base,
        oracles_used: oracles.iter().map(|o| o.name()).collect(),
        baseline_preexisting_errors: baseline_counts.values().sum(),
        strict: args.strict,
        all_passed,
        layers: statuses,
    };

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&verify_out)
                .map_err(|e| DiffSliceError::Environment(e.to_string()))?
        );
    } else {
        print_verify_human(&verify_out);
    }

    if !all_passed {
        if json_out {
            return Err(DiffSliceError::VerificationReportedFailure);
        }
        return Err(DiffSliceError::Oracle(
            "one or more stack layers failed verification or ancestry checks".to_string(),
        ));
    }
    Ok(())
}

fn parse_targets(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn emit_init_skill_output(paths: &[PathBuf], json: bool) -> Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(paths)
                .map_err(|e| DiffSliceError::Environment(e.to_string()))?
        );
    } else {
        println!("Installed diffslice agent skill(s):");
        for p in paths {
            println!("  - {}", p.display());
        }
    }
    Ok(())
}
