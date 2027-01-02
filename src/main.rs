mod experience;
use diffslice::cli::{ReportFormat, StackCommand};
use diffslice::{
    engine::{self, PlanSession},
    insights, stack,
};
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{CommandFactory, Parser};

use diffslice::analysis::graph::DependencyGraph;
use diffslice::cli::{
    AbsorbArgs, ApplyArgs, Cli, Commands, ExplainArgs, PlanFormat, RestackArgs, TuiArgs, VerifyArgs,
};
use diffslice::config::{RepoConfig, RuntimeConfig};
use diffslice::emit::commits::emit_commits;
use diffslice::emit::forges::{emit_bitbucket, emit_gerrit, emit_graphite, emit_jj};
use diffslice::emit::gh_stack::emit_gh_stack;
use diffslice::emit::git_stack::emit_git_stack;
use diffslice::emit::glab_stack::emit_glab_stack;
use diffslice::emit::narrative::render_github_pr_comment;
use diffslice::emit::restack::{RestackOptions, run_restack};
use diffslice::emit::skill::{skill_markdown, write_agent_skills};
use diffslice::emit::{EmitMode, EmitOptions, clean_selected, run_undo_preview};
use diffslice::error::{DiffSliceError, Result};
use diffslice::explain::{
    ExplainFormat, build_explain_report, render_explain_dot, render_explain_mermaid,
    render_explain_text,
};
use diffslice::git::diff::extract_file_diffs;

use diffslice::git::worktree::{check_interrupted, install_ctrlc_handler};
use diffslice::git::{GitRepo, RangeOptions};
use diffslice::mcp::run_mcp_stdio_server;
use diffslice::oracle::{Severity, count_error_signatures, run_on_commit, select_stack_oracles};
use diffslice::output::{
    PlanOutput, VerifyLayerStatus, VerifyOutput, print_absorb_human, print_clean_human,
    print_plan_human, print_restack_human, print_undo_human, print_verify_human,
};
use diffslice::planner::absorb::{AbsorbOptions, run_absorb};

use diffslice::planner::partition::initial_partition_with_owners;

fn print_json(value: &impl serde::Serialize) -> Result<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(value)
            .map_err(|e| DiffSliceError::Environment(e.to_string()))?
    );
    Ok(())
}

fn main() -> ExitCode {
    install_ctrlc_handler();
    let args = std::env::args_os().collect::<Vec<_>>();
    let json_mode = args.iter().any(|a| a == "--json" || a == "--format=json")
        || args
            .windows(2)
            .any(|a| a[0] == "--format" && a[1] == "json");
    let cli = match Cli::try_parse_from(args) {
        Ok(v) => v,
        Err(e) if json_mode && e.use_stderr() => {
            let err = DiffSliceError::Config(e.to_string());
            let _ = print_json(&err.to_json_envelope());
            return ExitCode::from(4);
        }
        Err(e) => e.exit(),
    };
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
    // Commands that work outside any Git repository.
    if matches!(cli.command, Commands::Mcp) {
        return run_mcp_stdio_server();
    }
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
    match &cli.command {
        Commands::Demo { html } => return experience::demo(html.as_deref(), cli.json),
        Commands::Doctor => return print_json(&insights::doctor(&start_dir)),
        Commands::Report {
            from_plan,
            format,
            output,
        } => {
            let saved = engine::read_recorded(from_plan)?;
            let rendered = insights::report(&saved, *format == ReportFormat::Html)?;
            if let Some(path) = output {
                if path.exists() && path.canonicalize()? == from_plan.canonicalize()? {
                    return Err(DiffSliceError::Config(
                        "report output cannot replace the saved plan".into(),
                    ));
                }
                std::fs::write(path, rendered)?;
            } else {
                print!("{rendered}");
            }
            return Ok(());
        }
        Commands::Explain(args) if args.from_plan.is_some() => {
            let saved = engine::read_recorded(args.from_plan.as_ref().unwrap())?;
            let format = if cli.json {
                ExplainFormat::Json
            } else {
                args.format
            };
            print!(
                "{}",
                insights::explain_saved(&saved, format, args.slice, args.path.as_deref())?
            );
            return Ok(());
        }
        _ => {}
    }
    let repo = GitRepo::discover(&start_dir)?;
    match cli.command {
        Commands::Init {
            strategy,
            max_loc,
            max_slices,
            yes,
            dry_run,
        } => {
            return experience::init(
                &repo,
                strategy,
                max_loc,
                max_slices,
                yes || cli.json || dry_run,
                dry_run,
                cli.json,
            );
        }
        Commands::Recover => return experience::recover(&repo, cli.json),
        Commands::Stack(StackCommand::Dashboard {
            prefix,
            github,
            base,
        }) => {
            return experience::dashboard(
                &repo,
                &prefix,
                github.as_deref(),
                base.as_deref(),
                cli.json,
            );
        }
        _ => {}
    }
    let repo_cfg = RepoConfig::load_from_repo(&repo.root)?;

    match cli.command {
        Commands::Report { .. }
        | Commands::Doctor
        | Commands::Demo { .. }
        | Commands::Recover
        | Commands::Init { .. } => unreachable!(),
        Commands::Stack(command) => {
            let value = match command {
                StackCommand::Dashboard { .. } => unreachable!(),
                StackCommand::List => stack::list(&repo)?,
                StackCommand::Status { prefix } => stack::status(&repo, prefix.as_deref())?,
                StackCommand::Adopt {
                    prefix,
                    layers,
                    dry_run,
                } => stack::adopt(&repo, &prefix, &layers, dry_run)?,
                StackCommand::History => stack::history(&repo)?,
            };
            print_json(&value)
        }
        Commands::Check(args) => {
            let mut cfg = repo_cfg.into_runtime();
            cfg.policy.validate()?;
            args.apply_overrides(&mut cfg);
            let range = repo.resolve_range(&args.source())?;
            let (total_files, dag, report) = engine::plan(&repo, &range, &cfg)?;
            let result = insights::check(
                &PlanOutput {
                    range: &range,
                    total_files,
                    total_units: dag.units.len(),
                    graph_edges: dag.edge_count,
                    report: &report,
                    emit: None,
                },
                &cfg.policy,
                &dag,
            )?;
            print_json(&result)?;
            if result["passed"] != true {
                return Err(DiffSliceError::VerificationReportedFailure);
            }
            Ok(())
        }
        Commands::Plan(args) => {
            let mut cfg = repo_cfg.into_runtime();
            args.shared.apply_overrides(&mut cfg);

            let range = repo.resolve_range(&args.shared.source())?;
            let session = PlanSession::open(&repo, &range, &cfg)?;
            if args.compare {
                return print_json(&session.compare()?);
            }
            let mut report = session.evaluate(None)?;
            if args.interactive {
                let Some(edited) = run_tui_session(&session, report.slices, None)? else {
                    return Ok(());
                };
                report = session.evaluate(Some(edited))?;
            }
            if let Some(path) = &args.save_plan {
                session.save(path, &report)?;
            }
            let file_diffs = &session.files;
            let dag = session.dag;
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
            let res = run_undo_preview(&repo, args.force, args.dry_run)?;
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

        Commands::Restack(args) => run_restack_cmd(&repo, repo_cfg.into_runtime(), args, cli.json),

        Commands::Absorb(args) => run_absorb_cmd(&repo, repo_cfg.into_runtime(), args, cli.json),

        Commands::Tui(args) => run_tui_cmd(&repo, repo_cfg.into_runtime(), args, cli.json),

        Commands::Explain(args) => run_explain(&repo, repo_cfg.into_runtime(), args, cli.json),

        Commands::Clean(args) => {
            let cfg = repo_cfg.into_runtime();
            let prefix = args.prefix.unwrap_or(cfg.branch_prefix);
            let res = clean_selected(
                &repo,
                &prefix,
                args.base.as_deref(),
                args.dry_run,
                &args.include_unmerged,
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

        Commands::Mcp | Commands::Completions(_) => unreachable!("handled prior to repo discovery"),

        Commands::InitSkill(args) => {
            let targets = parse_targets(&args.target);
            let paths = write_agent_skills(&repo.root, &targets, args.force, false)?;
            emit_init_skill_output(&paths, cli.json)
        }
    }
}

fn run_tui_session(
    session: &PlanSession<'_>,
    slices: Vec<diffslice::planner::partition::PlannedSlice>,
    emit: Option<EmitMode>,
) -> Result<Option<Vec<diffslice::planner::partition::PlannedSlice>>> {
    #[cfg(feature = "tui")]
    {
        let (oracles, _) = session.checks()?;
        let (outcome, edited) = diffslice::tui::run_interactive_tui(
            session.repo,
            session.range,
            &session.files,
            &session.dag,
            slices,
            &oracles,
            session.cfg,
            emit,
        )?;
        Ok((outcome != diffslice::tui::TuiOutcome::Cancelled).then_some(edited))
    }
    #[cfg(not(feature = "tui"))]
    {
        let _ = (session, slices, emit);
        Err(DiffSliceError::Environment(
            "this binary was compiled without the tui feature".into(),
        ))
    }
}

fn run_tui_cmd(
    repo: &GitRepo,
    mut cfg: RuntimeConfig,
    args: TuiArgs,
    json_out: bool,
) -> Result<()> {
    args.shared.apply_overrides(&mut cfg);
    let range = repo.resolve_range(&args.shared.source())?;
    if let Some(prefix) = args.prefix {
        cfg.branch_prefix = prefix;
    }
    let prefix = cfg.branch_prefix.clone();
    let session = PlanSession::open(repo, &range, &cfg)?;
    let Some(edited) = run_tui_session(&session, session.initial(), Some(args.emit))? else {
        return Ok(());
    };
    let report = session.evaluate(Some(edited))?;
    engine::write_allowed(&report, args.shared.no_verify)?;
    if let Some(path) = args.save_plan {
        session.save(&path, &report)?;
    }
    let file_diffs = session.files;
    let dag = session.dag;
    {
        let emit_opts = EmitOptions {
            prefix: prefix.clone(),
            branch: None,
            dry_run: false,
            force: false,
            prune_prefix: false,
            submit: false,
            open_ready: false,
            commit_style: cfg.commit_style,
            title_prefix: cfg.title_prefix.clone(),
            signoff: cfg.signoff,
            gpg_sign: cfg.gpg_sign,
            trailers: cfg.trailers.clone(),
        };
        let emit_res = dispatch_emit(
            args.emit,
            repo,
            &range,
            &dag,
            &report.slices,
            &prefix,
            None,
            &emit_opts,
        )?;
        let out = PlanOutput {
            range: &range,
            total_files: file_diffs.len(),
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
            print_plan_human(&out, false);
        }
    }
    Ok(())
}

fn run_restack_cmd(
    repo: &GitRepo,
    mut cfg: RuntimeConfig,
    args: RestackArgs,
    json_out: bool,
) -> Result<()> {
    if let Some(cmd) = args.verify_cmd {
        cfg.no_verify = false;
        cfg.verify_cmd = Some(cmd);
    }
    if args.no_verify {
        cfg.no_verify = true;
    }
    let gpg_sign = if args.gpg_sign {
        Some(true)
    } else if args.no_gpg_sign {
        Some(false)
    } else {
        cfg.gpg_sign
    };
    let res = run_restack(
        repo,
        RestackOptions {
            prefix: args.prefix.as_deref(),
            explicit_layers: &args.layers,
            onto: args.onto.as_deref(),
            dry_run: args.dry_run,
            gpg_sign,
            cfg: &cfg,
        },
    )?;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&res)
                .map_err(|e| DiffSliceError::Environment(e.to_string()))?
        );
    } else {
        print_restack_human(&res);
    }
    Ok(())
}

fn run_absorb_cmd(
    repo: &GitRepo,
    mut cfg: RuntimeConfig,
    args: AbsorbArgs,
    json_out: bool,
) -> Result<()> {
    if let Some(cmd) = args.verify_cmd {
        cfg.no_verify = false;
        cfg.verify_cmd = Some(cmd);
    }
    if args.no_verify {
        cfg.no_verify = true;
    }
    let gpg_sign = if args.gpg_sign {
        Some(true)
    } else if args.no_gpg_sign {
        Some(false)
    } else {
        cfg.gpg_sign
    };
    let res = run_absorb(
        repo,
        AbsorbOptions {
            prefix: args.prefix.as_deref(),
            explicit_layers: &args.layers,
            assign: &args.assign,
            staged: args.staged,
            no_untracked: args.no_untracked,
            excludes: &args.excludes,
            dry_run: args.dry_run,
            gpg_sign,
            cfg: &cfg,
        },
    )?;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&res)
                .map_err(|e| DiffSliceError::Environment(e.to_string()))?
        );
    } else {
        print_absorb_human(&res);
    }
    Ok(())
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
    let dag = DependencyGraph::build(repo, &range, &file_diffs, &cfg)?;
    let slices = initial_partition_with_owners(&repo.root, &dag, &cfg);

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

#[allow(clippy::too_many_arguments)]
fn dispatch_emit(
    mode: EmitMode,
    repo: &GitRepo,
    range: &diffslice::git::ResolvedRange,
    dag: &DependencyGraph,
    slices: &[diffslice::planner::partition::PlannedSlice],
    prefix: &str,
    branch_arg: Option<&str>,
    opts: &EmitOptions,
) -> Result<diffslice::emit::EmitResult> {
    match mode {
        EmitMode::GitStack => {
            emit_git_stack(repo, range, Some(dag), slices, opts, EmitMode::GitStack)
        }
        EmitMode::GlabStack => emit_glab_stack(repo, range, Some(dag), slices, opts),
        EmitMode::GhStack => emit_gh_stack(repo, range, Some(dag), slices, opts),
        EmitMode::Graphite => emit_graphite(repo, range, Some(dag), slices, opts),
        EmitMode::Jj => emit_jj(repo, range, Some(dag), slices, opts),
        EmitMode::Bitbucket => emit_bitbucket(repo, range, Some(dag), slices, opts),
        EmitMode::Commits => {
            let branch = branch_arg
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("{}/stacked", prefix.trim_end_matches('/')));
            emit_commits(repo, range, Some(dag), slices, &branch, opts)
        }
        EmitMode::Gerrit => {
            let branch = branch_arg
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("{}/gerrit", prefix.trim_end_matches('/')));
            emit_gerrit(repo, range, Some(dag), slices, &branch, opts)
        }
    }
}

fn run_apply(
    repo: &GitRepo,
    mut cfg: RuntimeConfig,
    args: ApplyArgs,
    json_out: bool,
) -> Result<()> {
    validate_apply_flags(&args)?;
    args.shared.apply_overrides(&mut cfg);
    if args.submit && cfg.no_verify {
        return Err(DiffSliceError::Config(
            "remote submission requires verification".into(),
        ));
    }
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
        if args.shared.range.is_some()
            || args.shared.staged
            || args.shared.uncommitted
            || !args.shared.excludes.is_empty()
        {
            return Err(DiffSliceError::Config(
                "saved source cannot be combined with other source options".into(),
            ));
        }
        engine::replay(repo, plan_path, &mut cfg, &args.shared)?
    } else {
        let range = repo.resolve_range(&args.shared.source())?;
        let (total, dag, report) = engine::plan(repo, &range, &cfg)?;
        (range, total, dag, report)
    };
    if !args.dry_run {
        engine::write_allowed(&report, args.shared.no_verify)?;
    }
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

    let emit_res = dispatch_emit(
        args.emit,
        repo,
        &range,
        &dag,
        &report.slices,
        &prefix,
        args.branch.as_deref(),
        &emit_opts,
    )?;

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

fn validate_apply_flags(args: &ApplyArgs) -> Result<()> {
    if args.submit
        && !matches!(
            args.emit,
            EmitMode::GhStack | EmitMode::GlabStack | EmitMode::Graphite | EmitMode::Gerrit
        )
    {
        return Err(DiffSliceError::Config(
            "`--submit` is only supported with `--emit gh-stack`, `glab-stack`, `graphite`, or `gerrit`"
                .to_string(),
        ));
    }
    if args.branch.is_some() && !matches!(args.emit, EmitMode::Commits | EmitMode::Gerrit) {
        return Err(DiffSliceError::Config(
            "`--branch` is only supported with `--emit commits` or `--emit gerrit` (use `--prefix` for stacked branch modes)"
                .to_string(),
        ));
    }
    if args.prune_prefix && matches!(args.emit, EmitMode::Commits | EmitMode::Gerrit) {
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
        cfg.no_verify = false;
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

    cfg.no_verify = false;
    let commits = args
        .layers
        .iter()
        .map(|r| repo.rev_parse(r))
        .collect::<Result<Vec<_>>>()?;
    if commits
        .iter()
        .collect::<std::collections::BTreeSet<_>>()
        .len()
        != commits.len()
        || commits.contains(&base_commit)
    {
        return Err(DiffSliceError::Config(
            "duplicate layer or base in stack".into(),
        ));
    }
    let (oracles, _notes) = select_stack_oracles(repo, &base_commit, &commits, &cfg)?;
    if oracles.is_empty() {
        return Err(DiffSliceError::Oracle(
            "no compiler oracle detected; pass `--verify-cmd \"<cmd>\"`".to_string(),
        ));
    }

    let mut baseline_counts: HashMap<String, usize> = HashMap::new();
    let mut baseline_exit_codes: HashMap<String, i32> = HashMap::new();

    for oracle in &oracles {
        check_interrupted()?;
        let outcome = run_on_commit(repo, &top_commit, oracle.as_ref(), &cfg)?;
        let err_count = outcome.error_diagnostics().count();
        if outcome.exit_code != 0 && (err_count == 0 || args.strict) {
            return Err(DiffSliceError::Oracle(format!(
                "Top layer `{top_rev}` fails oracle `{}` (exit {})",
                outcome.oracle_name, outcome.exit_code
            )));
        }
        baseline_exit_codes.insert(outcome.oracle_name.clone(), outcome.exit_code);
        if !args.strict {
            for (sig, cnt) in count_error_signatures(&outcome.oracle_name, &outcome.diagnostics) {
                *baseline_counts.entry(sig).or_insert(0) += cnt;
            }
        }
    }

    let mut statuses = Vec::with_capacity(args.layers.len());
    let mut all_passed = true;
    let mut prev_commit = base_commit.clone();

    for (rev, commit_sha) in args.layers.iter().zip(commits) {
        check_interrupted()?;
        let parent = repo.git_readonly_text(&["show", "-s", "--format=%P", &commit_sha])?;
        let ancestry_ok = parent.trim() == prev_commit;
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
            let outcome = run_on_commit(repo, &commit_sha, oracle.as_ref(), &cfg)?;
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
                        sample_error =
                            Some(format!("{} reported a new diagnostic", outcome.oracle_name));
                    }
                }
            }

            new_errors += layer_new;
            let baseline_exit = baseline_exit_codes
                .get(&outcome.oracle_name)
                .copied()
                .unwrap_or(0);
            if outcome.exit_code != 0
                && (total_errors_here == 0 || outcome.exit_code != baseline_exit)
            {
                opaque_fail = true;
                if sample_error.is_none() {
                    sample_error = Some(format!(
                        "{} exited with code {}",
                        outcome.oracle_name, outcome.exit_code
                    ));
                }
            }
        }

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
        println!("Installed diffslice agent skill / MCP config(s):");
        for p in paths {
            println!("  - {}", p.display());
        }
    }
    Ok(())
}
