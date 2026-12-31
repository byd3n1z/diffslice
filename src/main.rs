use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

use diffslice::analysis::ast::Language;
use diffslice::analysis::graph::DependencyGraph;
use diffslice::cli::{Cli, Commands, VerifyArgs};
use diffslice::config::{RepoConfig, RuntimeConfig};
use diffslice::emit::EmitMode;
use diffslice::emit::commits::emit_commits;
use diffslice::emit::gh_stack::emit_gh_stack;
use diffslice::emit::git_stack::emit_git_stack;
use diffslice::emit::skill::write_agent_skills;
use diffslice::error::{DiffSliceError, Result};
use diffslice::git::GitRepo;
use diffslice::git::diff::extract_file_diffs;
use diffslice::git::worktree::ScratchWorktree;
use diffslice::oracle::select_oracles;
use diffslice::output::{
    PlanOutput, VerifyLayerStatus, VerifyOutput, print_plan_human, print_verify_human,
};
use diffslice::planner::converge::{ConvergeRequest, converge_and_verify};
use diffslice::planner::partition::initial_partition;

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(err.exit_code() as u8)
        }
    }
}

fn run(cli: Cli) -> Result<()> {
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

            let range =
                repo.resolve_range(args.shared.range.as_deref(), args.shared.uncommitted)?;
            let file_diffs = extract_file_diffs(&repo, &range.base_tree, &range.target_tree)?;
            let dag = DependencyGraph::build(&repo.root, &file_diffs, cfg.colocate_tests);
            let initial = initial_partition(&dag, &cfg);
            let (oracles, notes) = select_oracles(&repo.root, &dag.detected_languages, &cfg);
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

            let out = PlanOutput {
                range: &range,
                total_files: file_diffs.len(),
                total_units: dag.units.len(),
                graph_edges: dag.edge_count,
                report: &report,
                emit: None,
            };
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&out)
                        .map_err(|e| DiffSliceError::Environment(e.to_string()))?
                );
            } else {
                print_plan_human(&out);
            }
            Ok(())
        }

        Commands::Apply(args) => {
            let mut cfg = repo_cfg.into_runtime();
            args.shared.apply_overrides(&mut cfg);
            let prefix = args
                .prefix
                .clone()
                .unwrap_or_else(|| cfg.branch_prefix.clone());

            let range =
                repo.resolve_range(args.shared.range.as_deref(), args.shared.uncommitted)?;
            let file_diffs = extract_file_diffs(&repo, &range.base_tree, &range.target_tree)?;
            let dag = DependencyGraph::build(&repo.root, &file_diffs, cfg.colocate_tests);
            let initial = initial_partition(&dag, &cfg);
            let (oracles, notes) = select_oracles(&repo.root, &dag.detected_languages, &cfg);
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

            let emit_res = match args.emit {
                EmitMode::GitStack => emit_git_stack(
                    &repo,
                    &range,
                    &report.slices,
                    &prefix,
                    args.dry_run,
                    EmitMode::GitStack,
                )?,
                EmitMode::GlabStack => emit_git_stack(
                    &repo,
                    &range,
                    &report.slices,
                    &prefix,
                    args.dry_run,
                    EmitMode::GlabStack,
                )?,
                EmitMode::Commits => {
                    let branch = args
                        .branch
                        .clone()
                        .unwrap_or_else(|| format!("{}/stacked", prefix.trim_end_matches('/')));
                    emit_commits(&repo, &range, &report.slices, &branch, args.dry_run)?
                }
                EmitMode::GhStack => emit_gh_stack(
                    &repo,
                    &range,
                    &report.slices,
                    &prefix,
                    args.dry_run,
                    args.submit,
                    args.open,
                )?,
            };

            let out = PlanOutput {
                range: &range,
                total_files: file_diffs.len(),
                total_units: dag.units.len(),
                graph_edges: dag.edge_count,
                report: &report,
                emit: Some(&emit_res),
            };
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&out)
                        .map_err(|e| DiffSliceError::Environment(e.to_string()))?
                );
            } else {
                print_plan_human(&out);
            }
            Ok(())
        }

        Commands::Verify(args) => run_verify(&repo, repo_cfg.into_runtime(), args, cli.json),

        Commands::InitSkill(args) => {
            let targets: Vec<String> = args
                .target
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let paths = write_agent_skills(&repo.root, &targets)?;
            if cli.json {
                let strs: Vec<PathBuf> = paths;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&strs)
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
    }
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

    let base_commit = repo.rev_parse(&args.base)?;
    let top_rev = args
        .layers
        .last()
        .ok_or_else(|| DiffSliceError::Config("at least one layer ref is required".to_string()))?;
    let top_commit = repo.rev_parse(top_rev)?;

    let base_tree = repo.rev_parse(&format!("{base_commit}^{{tree}}"))?;
    let top_tree = repo.rev_parse(&format!("{top_commit}^{{tree}}"))?;
    let diffs = extract_file_diffs(repo, &base_tree, &top_tree)?;
    let mut langs = BTreeSet::new();
    for fd in &diffs {
        let l = Language::from_path(&fd.path);
        if l != Language::Other {
            langs.insert(l);
        }
    }

    let (oracles, _notes) = select_oracles(&repo.root, &langs, &cfg);
    if oracles.is_empty() {
        return Err(DiffSliceError::Oracle(
            "no compiler oracle detected; pass `--verify-cmd \"<cmd>\"`".to_string(),
        ));
    }

    let wt = ScratchWorktree::create(repo, &top_commit)?;
    let root_venv = wt.root_venv_dir();

    // Baseline on top layer.
    let mut baseline_sigs: HashSet<String> = HashSet::new();
    for oracle in &oracles {
        let outcome = oracle.run(&wt.path, root_venv.as_deref())?;
        for d in outcome.diagnostics {
            baseline_sigs.insert(d.signature);
        }
    }

    let mut statuses = Vec::with_capacity(args.layers.len());
    let mut all_passed = true;

    for rev in &args.layers {
        let commit_sha = repo.rev_parse(rev)?;
        // Checkout layer inside scratch worktree (main working tree untouched).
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
        let mut sample_error = None;
        let mut total_ms = 0u128;

        for oracle in &oracles {
            let outcome = oracle.run(&wt.path, root_venv.as_deref())?;
            total_ms += outcome.duration_ms;
            let mut layer_new = 0usize;
            for d in outcome.diagnostics {
                if !baseline_sigs.contains(&d.signature) {
                    layer_new += 1;
                    if sample_error.is_none() {
                        sample_error = Some(d.raw_line);
                    }
                }
            }
            new_errors += layer_new;
            if outcome.exit_code != 0 && layer_new == 0 && baseline_sigs.is_empty() {
                opaque_fail = true;
                if sample_error.is_none() {
                    sample_error = Some(outcome.raw_output_snippet);
                }
            }
        }

        let passed = new_errors == 0 && !opaque_fail;
        if !passed {
            all_passed = false;
        }
        statuses.push(VerifyLayerStatus {
            rev: rev.clone(),
            commit_sha,
            passed,
            new_error_count: new_errors,
            sample_error,
            duration_ms: total_ms,
        });
    }

    wt.cleanup()?;

    let verify_out = VerifyOutput {
        base: args.base,
        oracles_used: oracles.iter().map(|o| o.name()).collect(),
        baseline_preexisting_errors: baseline_sigs.len(),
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
        return Err(DiffSliceError::Oracle(
            "one or more stack layers failed verification".to_string(),
        ));
    }
    Ok(())
}
