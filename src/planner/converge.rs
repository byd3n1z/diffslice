use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::time::Instant;

use petgraph::algo::tarjan_scc;
use petgraph::graph::DiGraph;
use serde::{Deserialize, Serialize};

use crate::analysis::graph::DependencyGraph;
use crate::config::RuntimeConfig;
use crate::error::{DiffSliceError, Result};
use crate::git::diff::FileDiff;
use crate::git::synth::{FileSnapshot, PrefixState, verify_lossless_tree, write_prefix_tree};
use crate::git::worktree::{ScratchWorktree, check_interrupted};
use crate::git::{GitRepo, ResolvedRange};
use crate::oracle::{
    Diagnostic, Oracle, OracleContext, OracleOutcome, OracleScope, Severity, count_error_signatures,
};
use crate::planner::partition::{
    PlannedSlice, annotate_slices_with_owners_and_risk, finalize_slices,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConvergenceEvent {
    pub slice_index: usize,
    pub action: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConvergenceReport {
    pub slices: Vec<PlannedSlice>,
    pub oracles_used: Vec<String>,
    pub notes: Vec<String>,
    pub baseline_preexisting_errors: usize,
    pub oracle_runs: usize,
    #[serde(default)]
    pub oracle_cache_hits: usize,
    pub events: Vec<ConvergenceEvent>,
    pub lossless_verified: bool,
    pub target_tree_sha: String,
    pub duration_ms: u128,
}

pub struct ConvergeRequest<'a> {
    pub repo: &'a GitRepo,
    pub range: &'a ResolvedRange,
    pub file_diffs: &'a [FileDiff],
    pub dag: &'a DependencyGraph,
    pub initial_slices: Vec<PlannedSlice>,
    pub oracles: &'a [Box<dyn Oracle>],
    pub notes: Vec<String>,
    pub cfg: &'a RuntimeConfig,
}

type ScopedFingerprint = Vec<(String, u8, u64, u64, usize)>;

struct EvalOutcome {
    new_diags: Vec<Diagnostic>,
    opaque_failure: bool,
    sample_failure_msg: Option<String>,
}

/// Run the Compiler-Oracle Fixpoint Convergence loop (with scoped fingerprint memoization,
/// parallel multi-oracle execution, Moves 1 & 2, Move 2.5 delta-debug bisection, and Move 3
/// coalesce fallback) and prove the final tree SHA matches `range.target_tree` byte-for-byte.
pub fn converge_and_verify(req: ConvergeRequest<'_>) -> Result<ConvergenceReport> {
    let ConvergeRequest {
        repo,
        range,
        file_diffs,
        dag,
        initial_slices,
        oracles,
        mut notes,
        cfg,
    } = req;

    let start = Instant::now();
    let oracles_used: Vec<String> = oracles.iter().map(|o| o.name()).collect();
    let mut events = Vec::new();
    let mut oracle_runs = 0usize;
    let mut oracle_cache_hits = 0usize;
    let mut baseline_preexisting_errors = 0usize;
    let mut oracles_actually_verified = false;

    let mut raw_slices: Vec<Vec<usize>> = initial_slices
        .into_iter()
        .map(|s| s.unit_ids)
        .filter(|u| !u.is_empty())
        .collect();

    if !oracles.is_empty() && !raw_slices.is_empty() {
        let mut wt = ScratchWorktree::create(repo, &range.base_commit, &cfg.link_paths)?;
        let root_venv = wt.root_venv_dir();
        let pycache_dir = wt.pycache_dir().to_path_buf();
        let cargo_target_dir = repo.git_dir.join("diffslice").join("cargo-target");

        // 1. Baseline oracle snapshot on full target (`HEAD` / `WORKTREE` / `INDEX`).
        //    Runs even when `raw_slices.len() == 1` so `VERIFIED` is never stamped without running!
        let all_unit_ids: Vec<usize> = (0..dag.units.len()).collect();
        let full_state = PrefixState::build(
            file_diffs,
            &dag.units,
            &dag.analyses,
            &dag.old_analyses,
            &all_unit_ids,
        );
        wt.materialize(&full_state)?;

        let mut baseline_counts: HashMap<String, usize> = HashMap::new();
        let mut baseline_exit_codes: HashMap<String, i32> = HashMap::new();
        // Content-addressed cache of `(oracle_name, scoped_fingerprint)` known to introduce 0 new
        // errors relative to `baseline_counts`.
        let mut passing_cache: HashSet<(String, ScopedFingerprint)> = HashSet::new();

        let base_ctx = OracleContext {
            worktree_root: &wt.path,
            repo_root: &repo.root,
            root_venv: root_venv.as_deref(),
            pycache_dir: &pycache_dir,
            cargo_target_dir: &cargo_target_dir,
            timeout_secs: cfg.oracle_timeout_secs,
        };
        let baseline_indices: Vec<usize> = (0..oracles.len()).collect();
        let baseline_outcomes = run_oracles_batch(oracles, &baseline_indices, &base_ctx, cfg.jobs)?;
        oracle_runs += baseline_outcomes.len();

        for (idx, outcome) in baseline_outcomes.into_iter().enumerate() {
            let err_count = outcome.error_diagnostics().count();
            if outcome.exit_code != 0 && err_count == 0 {
                return Err(DiffSliceError::Oracle(format!(
                    "Target `{}` fails oracle `{}` (exit {}) with no structured error diagnostics. Fix target first or pass `--no-verify`.\n{}",
                    range.target_label,
                    outcome.oracle_name,
                    outcome.exit_code,
                    outcome.raw_output_snippet
                )));
            }
            baseline_exit_codes.insert(outcome.oracle_name.clone(), outcome.exit_code);
            for (sig, cnt) in count_error_signatures(&outcome.oracle_name, &outcome.diagnostics) {
                *baseline_counts.entry(sig).or_insert(0) += cnt;
            }
            // Seed the cache with `full_state`: once all changes for an oracle's scope have
            // landed in an earlier slice, later unrelated slices (e.g. docs/tests/other langs)
            // match `full_state` and skip re-running that oracle!
            if let Some(scope) = oracles[idx].scope() {
                passing_cache.insert((
                    outcome.oracle_name.clone(),
                    scoped_state_fingerprint(&full_state, scope),
                ));
            }
        }

        // Purge any build artifacts created while checking HEAD before verifying Slice 1.
        wt.purge_generated_artifacts();

        baseline_preexisting_errors = baseline_counts.values().sum();
        if baseline_preexisting_errors > 0 {
            notes.push(format!(
                "Baseline Diagnostic-Diff mode active: target `{}` has {baseline_preexisting_errors} pre-existing error(s); intermediate slices must introduce 0 new errors.",
                range.target_label
            ));
        }

        // 2. Verify intermediate prefixes 0..(m - 1) using the convergence loop.
        let mut k = 0usize;
        let mut moves_on_k = 0usize;
        let mut visited_states: HashSet<Vec<Vec<usize>>> = HashSet::new();

        while k + 1 < raw_slices.len() {
            check_interrupted()?;
            visited_states.insert(canonical_partition(&raw_slices));

            let prefix_units: Vec<usize> = raw_slices[..=k]
                .iter()
                .flat_map(|s| s.iter().copied())
                .collect();
            let prefix_state = PrefixState::build(
                file_diffs,
                &dag.units,
                &dag.analyses,
                &dag.old_analyses,
                &prefix_units,
            );

            let eval = evaluate_prefix_state(
                &mut wt,
                &prefix_state,
                oracles,
                &repo.root,
                root_venv.as_deref(),
                &pycache_dir,
                &cargo_target_dir,
                cfg,
                &baseline_counts,
                &baseline_exit_codes,
                &mut passing_cache,
                &mut oracle_runs,
                &mut oracle_cache_hits,
            )?;

            if eval.new_diags.is_empty() && !eval.opaque_failure {
                if cfg.verbose {
                    eprintln!(
                        "  [ok] slice #{}/{} verified cleanly",
                        k + 1,
                        raw_slices.len()
                    );
                }
                k += 1;
                moves_on_k = 0;
                continue;
            }

            if cfg.verbose
                && let Some(ref msg) = eval.sample_failure_msg
            {
                eprintln!(
                    "  [retry] slice #{}/{} failed: {msg}",
                    k + 1,
                    raw_slices.len()
                );
            }

            // Try Move 1 (Pull Provider) and Move 2 (Push Consumer) within the move budget.
            let mut progressed = false;

            if moves_on_k < cfg.max_moves_per_slice && !eval.new_diags.is_empty() {
                if let Some((candidate, desc)) =
                    try_pull_provider(&raw_slices, k, dag, &eval.new_diags)
                    && !visited_states.contains(&canonical_partition(&candidate))
                {
                    events.push(ConvergenceEvent {
                        slice_index: k + 1,
                        action: "pull_provider".to_string(),
                        detail: desc,
                    });
                    raw_slices = candidate;
                    moves_on_k += 1;
                    progressed = true;
                }

                if !progressed
                    && let Some((candidate, desc)) =
                        try_push_consumer(&raw_slices, k, dag, &eval.new_diags)
                    && !visited_states.contains(&canonical_partition(&candidate))
                {
                    events.push(ConvergenceEvent {
                        slice_index: k + 1,
                        action: "push_consumer".to_string(),
                        detail: desc,
                    });
                    raw_slices = candidate;
                    moves_on_k += 1;
                    progressed = true;
                }
            }

            // Move 2.5 — O(log U) DAG-closed Delta-Debug Bisection before giving up and coalescing
            // the entire next slice! Saves slices when diagnostics are opaque or ambiguous.
            if !progressed
                && raw_slices[k + 1].len() >= 4
                && let Some((pulled, probes)) = try_bisect_pull_from_next(
                    &mut wt,
                    &prefix_units,
                    &raw_slices[k + 1],
                    file_diffs,
                    dag,
                    oracles,
                    &repo.root,
                    root_venv.as_deref(),
                    &pycache_dir,
                    &cargo_target_dir,
                    cfg,
                    &baseline_counts,
                    &baseline_exit_codes,
                    &mut passing_cache,
                    &mut oracle_runs,
                    &mut oracle_cache_hits,
                )?
            {
                let total_next = raw_slices[k + 1].len();
                let pulled_count = pulled.len();
                raw_slices[k].extend(pulled.iter().copied());
                raw_slices[k + 1].retain(|u| !pulled.contains(u));
                raw_slices.retain(|s| !s.is_empty());
                events.push(ConvergenceEvent {
                    slice_index: k + 1,
                    action: "bisect_pull".to_string(),
                    detail: format!(
                        "delta-debug bisection pulled {pulled_count}/{total_next} unit(s) from slice #{} into slice #{} ({probes} probe(s))",
                        k + 2,
                        k + 1
                    ),
                });
                // The bisected prefix was just verified clean, so advance immediately!
                k += 1;
                moves_on_k = 0;
                progressed = true;
            }

            if !progressed {
                // Move 3 (Coalesce Fallback): strictly decreases slice count -> guaranteed termination.
                let next = raw_slices.remove(k + 1);
                let count = next.len();
                raw_slices[k].extend(next);
                let reason = eval
                    .sample_failure_msg
                    .as_deref()
                    .map(|m| format!(" (trigger: {m})"))
                    .unwrap_or_default();
                events.push(ConvergenceEvent {
                    slice_index: k + 1,
                    action: "coalesce".to_string(),
                    detail: format!(
                        "merged slice #{} (+{count} unit(s)) into slice #{} to restore compilation{reason}",
                        k + 2,
                        k + 1
                    ),
                });
                moves_on_k = 0;
            }
        }

        oracles_actually_verified = oracle_runs > 0;
        wt.cleanup()?;
    }

    // 3. Finalize slice metadata, materialize every prefix tree SHA, and prove losslessness.
    let mut slices = finalize_slices(dag, raw_slices, &cfg.exclude_from_loc);
    annotate_slices_with_owners_and_risk(&repo.root, dag, &mut slices);
    let mut cumulative: Vec<usize> = Vec::new();
    let mut last_tree_sha = range.base_tree.clone();

    for slice in &mut slices {
        cumulative.extend_from_slice(&slice.unit_ids);
        let state = PrefixState::build(
            file_diffs,
            &dag.units,
            &dag.analyses,
            &dag.old_analyses,
            &cumulative,
        );
        let tree_sha = write_prefix_tree(repo, &range.base_tree, &state)?;
        slice.tree_sha = Some(tree_sha.clone());
        slice.verified = oracles_actually_verified;
        last_tree_sha = tree_sha;
    }

    verify_lossless_tree(&last_tree_sha, &range.target_tree)?;

    Ok(ConvergenceReport {
        slices,
        oracles_used,
        notes,
        baseline_preexisting_errors,
        oracle_runs,
        oracle_cache_hits,
        events,
        lossless_verified: true,
        target_tree_sha: range.target_tree.clone(),
        duration_ms: start.elapsed().as_millis(),
    })
}

#[allow(clippy::too_many_arguments)]
fn evaluate_prefix_state(
    wt: &mut ScratchWorktree,
    prefix_state: &PrefixState,
    oracles: &[Box<dyn Oracle>],
    repo_root: &Path,
    root_venv: Option<&Path>,
    pycache_dir: &Path,
    cargo_target_dir: &Path,
    cfg: &RuntimeConfig,
    baseline_counts: &HashMap<String, usize>,
    baseline_exit_codes: &HashMap<String, i32>,
    passing_cache: &mut HashSet<(String, ScopedFingerprint)>,
    oracle_runs: &mut usize,
    oracle_cache_hits: &mut usize,
) -> Result<EvalOutcome> {
    let mut active_indices = Vec::new();
    let mut fingerprints: Vec<Option<(String, ScopedFingerprint)>> =
        Vec::with_capacity(oracles.len());

    for (idx, oracle) in oracles.iter().enumerate() {
        let name = oracle.name();
        if let Some(scope) = oracle.scope() {
            let fp = scoped_state_fingerprint(prefix_state, scope);
            if passing_cache.contains(&(name.clone(), fp.clone())) {
                *oracle_cache_hits += 1;
                fingerprints.push(None);
                continue;
            }
            fingerprints.push(Some((name, fp)));
        } else {
            fingerprints.push(None);
        }
        active_indices.push(idx);
    }

    if active_indices.is_empty() {
        return Ok(EvalOutcome {
            new_diags: Vec::new(),
            opaque_failure: false,
            sample_failure_msg: None,
        });
    }

    wt.materialize(prefix_state)?;

    let ctx = OracleContext {
        worktree_root: &wt.path,
        repo_root,
        root_venv,
        pycache_dir,
        cargo_target_dir,
        timeout_secs: cfg.oracle_timeout_secs,
    };

    let outcomes = run_oracles_batch(oracles, &active_indices, &ctx, cfg.jobs)?;
    *oracle_runs += outcomes.len();

    let mut new_diags: Vec<Diagnostic> = Vec::new();
    let mut opaque_failure = false;
    let mut sample_failure_msg: Option<String> = None;

    for (oracle_idx, outcome) in active_indices.into_iter().zip(outcomes) {
        let mut seen_this_run: HashMap<String, usize> = HashMap::new();
        let mut added_here = 0usize;
        let mut total_errors_here = 0usize;

        for diag in outcome.diagnostics {
            if diag.severity != Severity::Error {
                continue;
            }
            total_errors_here += 1;
            let key = format!("{}::{}", outcome.oracle_name, diag.signature);
            let seen = seen_this_run.entry(key.clone()).or_insert(0);
            *seen += 1;
            let allowed = baseline_counts.get(&key).copied().unwrap_or(0);
            if *seen > allowed {
                if sample_failure_msg.is_none() {
                    sample_failure_msg = Some(diag.raw_line.clone());
                }
                new_diags.push(diag);
                added_here += 1;
            }
        }

        let baseline_exit = baseline_exit_codes
            .get(&outcome.oracle_name)
            .copied()
            .unwrap_or(0);
        let oracle_opaque = outcome.exit_code != 0
            && (total_errors_here == 0 || (baseline_exit == 0 && added_here == 0));

        if oracle_opaque {
            opaque_failure = true;
            if sample_failure_msg.is_none() {
                sample_failure_msg = Some(
                    outcome
                        .raw_output_snippet
                        .lines()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("non-zero oracle exit")
                        .to_string(),
                );
            }
        } else if added_here == 0
            && let Some(cache_key) = fingerprints[oracle_idx].take()
        {
            passing_cache.insert(cache_key);
        }
    }

    wt.purge_generated_artifacts();

    Ok(EvalOutcome {
        new_diags,
        opaque_failure,
        sample_failure_msg,
    })
}

/// Run the selected oracles against the already-materialized worktree, using bounded parallel
/// worker threads (`std::thread::scope`) when multiple independent oracles are active and `jobs > 1`.
fn run_oracles_batch(
    oracles: &[Box<dyn Oracle>],
    indices: &[usize],
    ctx: &OracleContext<'_>,
    jobs: usize,
) -> Result<Vec<OracleOutcome>> {
    check_interrupted()?;
    let concurrency = jobs.max(1);
    if indices.len() <= 1 || concurrency <= 1 {
        let mut out = Vec::with_capacity(indices.len());
        for &idx in indices {
            check_interrupted()?;
            out.push(oracles[idx].run(ctx)?);
        }
        return Ok(out);
    }

    let mut out = Vec::with_capacity(indices.len());
    for chunk in indices.chunks(concurrency) {
        check_interrupted()?;
        let chunk_results: Vec<Result<OracleOutcome>> = std::thread::scope(|scope| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|&idx| {
                    let oracle = &oracles[idx];
                    scope.spawn(move || oracle.run(ctx))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        Err(DiffSliceError::Oracle(
                            "oracle worker thread panicked".to_string(),
                        ))
                    })
                })
                .collect()
        });
        for res in chunk_results {
            out.push(res?);
        }
    }
    Ok(out)
}

/// Move 2.5: O(log U) DAG-closed Delta-Debug Bisection over `next_slice`.
/// Attempts to isolate a strict subset of `next_slice` (closed under intra-`next_slice` DAG
/// dependencies) that restores compilation of `prefix_units`, avoiding full-slice coalescing.
#[allow(clippy::too_many_arguments)]
fn try_bisect_pull_from_next(
    wt: &mut ScratchWorktree,
    prefix_units: &[usize],
    next_slice: &[usize],
    file_diffs: &[FileDiff],
    dag: &DependencyGraph,
    oracles: &[Box<dyn Oracle>],
    repo_root: &Path,
    root_venv: Option<&Path>,
    pycache_dir: &Path,
    cargo_target_dir: &Path,
    cfg: &RuntimeConfig,
    baseline_counts: &HashMap<String, usize>,
    baseline_exit_codes: &HashMap<String, i32>,
    passing_cache: &mut HashSet<(String, ScopedFingerprint)>,
    oracle_runs: &mut usize,
    oracle_cache_hits: &mut usize,
) -> Result<Option<(BTreeSet<usize>, usize)>> {
    let blocks = topo_scc_blocks_for_subset(next_slice, dag);
    if blocks.len() < 2 {
        return Ok(None);
    }

    let next_set: BTreeSet<usize> = next_slice.iter().copied().collect();
    let total_units = next_set.len();
    let mut active_blocks: Vec<Vec<usize>> = blocks;
    let mut best_subset: Option<BTreeSet<usize>> = None;
    let mut probes = 0usize;
    const MAX_PROBES: usize = 6;

    while active_blocks.len() >= 2 && probes < MAX_PROBES {
        let mid = active_blocks.len() / 2;
        let left_blocks: Vec<Vec<usize>> = active_blocks[..mid].to_vec();
        let right_blocks: Vec<Vec<usize>> = active_blocks[mid..].to_vec();

        let left_closure = dag_closure_in_subset(&left_blocks, &next_set, dag);
        let mut narrowed = false;

        if !left_closure.is_empty() && left_closure.len() < total_units {
            probes += 1;
            if probe_subset_passes(
                wt,
                prefix_units,
                &left_closure,
                file_diffs,
                dag,
                oracles,
                repo_root,
                root_venv,
                pycache_dir,
                cargo_target_dir,
                cfg,
                baseline_counts,
                baseline_exit_codes,
                passing_cache,
                oracle_runs,
                oracle_cache_hits,
            )? {
                best_subset = Some(left_closure);
                active_blocks = left_blocks;
                narrowed = true;
            }
        }

        if !narrowed && probes < MAX_PROBES {
            let right_closure = dag_closure_in_subset(&right_blocks, &next_set, dag);
            if !right_closure.is_empty()
                && right_closure.len() < total_units
                && best_subset
                    .as_ref()
                    .is_none_or(|b| right_closure.len() < b.len())
            {
                probes += 1;
                if probe_subset_passes(
                    wt,
                    prefix_units,
                    &right_closure,
                    file_diffs,
                    dag,
                    oracles,
                    repo_root,
                    root_venv,
                    pycache_dir,
                    cargo_target_dir,
                    cfg,
                    baseline_counts,
                    baseline_exit_codes,
                    passing_cache,
                    oracle_runs,
                    oracle_cache_hits,
                )? {
                    best_subset = Some(right_closure);
                    active_blocks = right_blocks;
                    narrowed = true;
                }
            }
        }

        if !narrowed {
            break;
        }
    }

    Ok(best_subset
        .filter(|s| !s.is_empty() && s.len() < total_units)
        .map(|s| (s, probes)))
}

#[allow(clippy::too_many_arguments)]
fn probe_subset_passes(
    wt: &mut ScratchWorktree,
    prefix_units: &[usize],
    extra: &BTreeSet<usize>,
    file_diffs: &[FileDiff],
    dag: &DependencyGraph,
    oracles: &[Box<dyn Oracle>],
    repo_root: &Path,
    root_venv: Option<&Path>,
    pycache_dir: &Path,
    cargo_target_dir: &Path,
    cfg: &RuntimeConfig,
    baseline_counts: &HashMap<String, usize>,
    baseline_exit_codes: &HashMap<String, i32>,
    passing_cache: &mut HashSet<(String, ScopedFingerprint)>,
    oracle_runs: &mut usize,
    oracle_cache_hits: &mut usize,
) -> Result<bool> {
    let mut combined = Vec::with_capacity(prefix_units.len() + extra.len());
    combined.extend_from_slice(prefix_units);
    combined.extend(extra.iter().copied());
    let state = PrefixState::build(
        file_diffs,
        &dag.units,
        &dag.analyses,
        &dag.old_analyses,
        &combined,
    );
    let eval = evaluate_prefix_state(
        wt,
        &state,
        oracles,
        repo_root,
        root_venv,
        pycache_dir,
        cargo_target_dir,
        cfg,
        baseline_counts,
        baseline_exit_codes,
        passing_cache,
        oracle_runs,
        oracle_cache_hits,
    )?;
    Ok(eval.new_diags.is_empty() && !eval.opaque_failure)
}

fn topo_scc_blocks_for_subset(subset: &[usize], dag: &DependencyGraph) -> Vec<Vec<usize>> {
    let mut members: Vec<usize> = subset.to_vec();
    members.sort_unstable();
    members.dedup();
    let idx_map: HashMap<usize, usize> = members.iter().enumerate().map(|(i, &u)| (u, i)).collect();

    let mut sub_g: DiGraph<usize, ()> = DiGraph::new();
    let nodes: Vec<_> = members.iter().map(|&u| sub_g.add_node(u)).collect();
    for (i, &u) in members.iter().enumerate() {
        for succ in dag.successors(u) {
            if let Some(&j) = idx_map.get(&succ)
                && i != j
            {
                sub_g.add_edge(nodes[i], nodes[j], ());
            }
        }
    }

    // `tarjan_scc` returns SCCs in reverse topological order (sinks first), so reverse to get
    // dependency-first order.
    let mut sccs: Vec<Vec<usize>> = tarjan_scc(&sub_g)
        .into_iter()
        .map(|comp| {
            let mut v: Vec<usize> = comp.into_iter().map(|n| sub_g[n]).collect();
            v.sort_unstable();
            v
        })
        .collect();
    sccs.reverse();
    sccs
}

fn dag_closure_in_subset(
    seed_blocks: &[Vec<usize>],
    allowed_subset: &BTreeSet<usize>,
    dag: &DependencyGraph,
) -> BTreeSet<usize> {
    let mut closed = BTreeSet::new();
    let mut queue = VecDeque::new();
    for blk in seed_blocks {
        for &u in blk {
            if allowed_subset.contains(&u) && closed.insert(u) {
                queue.push_back(u);
            }
        }
    }
    while let Some(u) = queue.pop_front() {
        for pred in dag.predecessors(u) {
            if allowed_subset.contains(&pred) && closed.insert(pred) {
                queue.push_back(pred);
            }
        }
    }
    closed
}

/// Deterministic content fingerprint of `state` restricted to files matching `scope`.
fn scoped_state_fingerprint(state: &PrefixState, scope: &OracleScope) -> ScopedFingerprint {
    let mut out = Vec::new();
    for (path, snap) in &state.files {
        if !scope.matches_path(path) {
            continue;
        }
        match snap {
            FileSnapshot::Deleted => out.push((path.clone(), 0u8, 0u64, 0u64, 0usize)),
            FileSnapshot::Gitlink { commit_sha } => {
                let b = commit_sha.as_bytes();
                out.push((path.clone(), 1u8, fnv1a_64(b), djb2_64(b), b.len()));
            }
            FileSnapshot::Present { mode, bytes } => {
                let h1 = fnv1a_64_pair(mode.as_bytes(), bytes);
                let h2 = djb2_64_pair(mode.as_bytes(), bytes);
                out.push((path.clone(), 2u8, h1, h2, bytes.len()));
            }
        }
    }
    out
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn fnv1a_64_pair(a: &[u8], b: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &x in a.iter().chain([0xffu8].iter()).chain(b.iter()) {
        h ^= u64::from(x);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn djb2_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 5381;
    for &b in bytes {
        h = h.wrapping_mul(33).wrapping_add(u64::from(b));
    }
    h
}

fn djb2_64_pair(a: &[u8], b: &[u8]) -> u64 {
    let mut h: u64 = 5381;
    for &x in a.iter().chain([0xffu8].iter()).chain(b.iter()) {
        h = h.wrapping_mul(33).wrapping_add(u64::from(x));
    }
    h
}

/// Move 1: Pull a missing symbol/module provider (plus its transitive dependencies in slices > k)
/// earlier into slice `k`. Uses deterministic `BTreeSet` ordering and NEVER performs loose
/// substring path matching on property names like `"id"`.
fn try_pull_provider(
    raw_slices: &[Vec<usize>],
    k: usize,
    dag: &DependencyGraph,
    new_diags: &[Diagnostic],
) -> Option<(Vec<Vec<usize>>, String)> {
    let mut later_units: BTreeSet<usize> = BTreeSet::new();
    for s in &raw_slices[(k + 1)..] {
        later_units.extend(s.iter().copied());
    }

    let mut target_providers: Vec<usize> = Vec::new();
    let mut matched_label = String::new();

    for diag in new_diags {
        let Some(sym) = &diag.missing_symbol else {
            continue;
        };

        let mut matches: Vec<usize> = Vec::new();
        for &uid in &later_units {
            let u = &dag.units[uid];
            let defines_sym = u.defined_symbols.contains(sym);
            let matches_mod_path =
                diag.is_module_error && module_specifier_matches_path(sym, &u.path);
            if defines_sym || matches_mod_path {
                matches.push(uid);
            }
        }

        if !matches.is_empty() && matches.len() <= 3 {
            matched_label = sym.clone();
            target_providers = matches;
            break;
        }
    }

    if target_providers.is_empty() {
        return None;
    }

    // Include transitive predecessors of the providers that also live in later slices.
    let mut to_pull: BTreeSet<usize> = BTreeSet::new();
    let mut queue: VecDeque<usize> = target_providers.into_iter().collect();
    while let Some(uid) = queue.pop_front() {
        if !later_units.contains(&uid) || !to_pull.insert(uid) {
            continue;
        }
        for pred in dag.predecessors(uid) {
            if later_units.contains(&pred) && !to_pull.contains(&pred) {
                queue.push_back(pred);
            }
        }
    }

    if to_pull.is_empty() || to_pull.len() >= later_units.len() {
        return None;
    }

    let mut next_slices: Vec<Vec<usize>> = raw_slices.to_vec();
    for s in &mut next_slices[(k + 1)..] {
        s.retain(|u| !to_pull.contains(u));
    }
    next_slices[k].extend(to_pull.iter().copied());
    next_slices.retain(|s| !s.is_empty());

    Some((
        next_slices,
        format!(
            "pulled {} provider unit(s) for `{matched_label}` into slice #{}",
            to_pull.len(),
            k + 1
        ),
    ))
}

fn module_specifier_matches_path(specifier: &str, path: &str) -> bool {
    let norm_spec = specifier
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .replace("::", "/")
        .replace(['.', '\\'], "/");
    let clean = norm_spec
        .trim_start_matches("crate/")
        .trim_start_matches("super/")
        .trim_start_matches("self/")
        .trim_start_matches("./")
        .trim_start_matches("../")
        .trim_end_matches(".js")
        .trim_end_matches(".ts")
        .trim_end_matches(".tsx")
        .trim_end_matches(".mts")
        .trim_end_matches(".py")
        .trim_end_matches(".rs");
    if clean.is_empty() {
        return false;
    }

    let p_no_ext = strip_known_ext(path);
    if p_no_ext == clean || p_no_ext.ends_with(&format!("/{clean}")) {
        return true;
    }
    if let Some(dir) = p_no_ext
        .strip_suffix("/index")
        .or_else(|| p_no_ext.strip_suffix("/__init__"))
        .or_else(|| p_no_ext.strip_suffix("/mod"))
        && (dir == clean || dir.ends_with(&format!("/{clean}")))
    {
        return true;
    }

    // Exact file-stem match only when the specifier itself is a single path segment (e.g. `models`).
    if !clean.contains('/') {
        let stem = Path::new(path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if stem == clean {
            return true;
        }
    }
    false
}

fn strip_known_ext(path: &str) -> &str {
    for ext in [
        ".d.ts", ".tsx", ".ts", ".mts", ".cts", ".jsx", ".js", ".mjs", ".cjs", ".pyi", ".py",
        ".go", ".rs",
    ] {
        if let Some(s) = path.strip_suffix(ext) {
            return s;
        }
    }
    path
}

/// Move 2: Push failing consumer units inside slice `k` that have no in-slice dependents forward
/// to slice `k + 1`, preserving the total number of slices.
fn try_push_consumer(
    raw_slices: &[Vec<usize>],
    k: usize,
    dag: &DependencyGraph,
    new_diags: &[Diagnostic],
) -> Option<(Vec<Vec<usize>>, String)> {
    let slice_k_set: BTreeSet<usize> = raw_slices[k].iter().copied().collect();
    let failing_files: BTreeSet<&str> =
        new_diags.iter().filter_map(|d| d.file.as_deref()).collect();
    if failing_files.is_empty() {
        return None;
    }

    let mut to_push: BTreeSet<usize> = BTreeSet::new();
    let mut queue: VecDeque<usize> = VecDeque::new();

    for &uid in &raw_slices[k] {
        let u_path = dag.units[uid].path.as_str();
        let matches_file = failing_files
            .iter()
            .any(|f| *f == u_path || u_path.ends_with(f) || f.ends_with(u_path));
        if matches_file {
            queue.push_back(uid);
        }
    }

    while let Some(uid) = queue.pop_front() {
        if !slice_k_set.contains(&uid) || !to_push.insert(uid) {
            continue;
        }
        for succ in dag.successors(uid) {
            if slice_k_set.contains(&succ) && !to_push.contains(&succ) {
                queue.push_back(succ);
            }
        }
    }

    if to_push.is_empty() || to_push.len() >= raw_slices[k].len() {
        return None;
    }

    let mut next_slices = raw_slices.to_vec();
    next_slices[k].retain(|u| !to_push.contains(u));
    next_slices[k + 1].extend(to_push.iter().copied());

    let sample_file = to_push
        .iter()
        .next()
        .map(|&u| dag.units[u].path.clone())
        .unwrap_or_default();
    Some((
        next_slices,
        format!(
            "pushed {} failing consumer unit(s) (e.g. `{sample_file}`) from slice #{} to slice #{}",
            to_push.len(),
            k + 1,
            k + 2
        ),
    ))
}

fn canonical_partition(raw_slices: &[Vec<usize>]) -> Vec<Vec<usize>> {
    raw_slices
        .iter()
        .map(|s| {
            let mut sorted = s.clone();
            sorted.sort_unstable();
            sorted
        })
        .collect()
}
