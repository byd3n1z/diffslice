use std::collections::{HashSet, VecDeque};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::analysis::graph::DependencyGraph;
use crate::config::RuntimeConfig;
use crate::error::{DiffSliceError, Result};
use crate::git::diff::FileDiff;
use crate::git::synth::{PrefixState, verify_lossless_tree, write_prefix_tree};
use crate::git::worktree::ScratchWorktree;
use crate::git::{GitRepo, ResolvedRange};
use crate::oracle::{Diagnostic, Oracle};
use crate::planner::partition::{PlannedSlice, finalize_slices};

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

/// Run the 3-move Compiler-Oracle Fixpoint Convergence loop and prove the final tree SHA matches
/// `range.target_tree` byte-for-byte.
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
    let mut baseline_preexisting_errors = 0usize;

    let mut raw_slices: Vec<Vec<usize>> = initial_slices
        .into_iter()
        .map(|s| s.unit_ids)
        .filter(|u| !u.is_empty())
        .collect();

    if !oracles.is_empty() && raw_slices.len() > 1 {
        let mut wt = ScratchWorktree::create(repo, &range.base_commit)?;
        let root_venv = wt.root_venv_dir();

        // 1. Baseline oracle snapshot on HEAD (full cumulative state).
        let all_unit_ids: Vec<usize> = (0..dag.units.len()).collect();
        let full_state = PrefixState::build(file_diffs, &dag.units, &all_unit_ids);
        wt.materialize(&full_state)?;

        let mut baseline_sigs: HashSet<String> = HashSet::new();
        for oracle in oracles {
            oracle_runs += 1;
            let outcome = oracle.run(&wt.path, root_venv.as_deref())?;
            if outcome.exit_code != 0 && outcome.diagnostics.is_empty() {
                return Err(DiffSliceError::Oracle(format!(
                    "Target `{}` fails oracle `{}` (exit {}) with no structured diagnostics. Fix target first or pass `--no-verify`.\n{}",
                    range.target_label,
                    outcome.oracle_name,
                    outcome.exit_code,
                    outcome.raw_output_snippet
                )));
            }
            for diag in outcome.diagnostics {
                baseline_sigs.insert(diag.signature);
            }
        }

        baseline_preexisting_errors = baseline_sigs.len();
        if baseline_preexisting_errors > 0 {
            notes.push(format!(
                "Baseline Diagnostic-Diff mode active: target `{}` has {baseline_preexisting_errors} pre-existing diagnostic(s); intermediate slices must introduce 0 new errors.",
                range.target_label
            ));
        }

        // 2. Verify intermediate prefixes 0..(m - 1) using the 3-move convergence loop.
        let mut k = 0usize;
        let mut moves_on_k = 0usize;
        let mut visited_states: HashSet<Vec<Vec<usize>>> = HashSet::new();

        while k + 1 < raw_slices.len() {
            visited_states.insert(canonical_partition(&raw_slices));

            let prefix_units: Vec<usize> = raw_slices[..=k]
                .iter()
                .flat_map(|s| s.iter().copied())
                .collect();
            let prefix_state = PrefixState::build(file_diffs, &dag.units, &prefix_units);
            wt.materialize(&prefix_state)?;

            let mut new_diags: Vec<Diagnostic> = Vec::new();
            let mut opaque_failure = false;

            for oracle in oracles {
                oracle_runs += 1;
                let outcome = oracle.run(&wt.path, root_venv.as_deref())?;
                let mut added_here = 0usize;
                for diag in outcome.diagnostics {
                    if !baseline_sigs.contains(&diag.signature) {
                        new_diags.push(diag);
                        added_here += 1;
                    }
                }
                if outcome.exit_code != 0 && added_here == 0 && baseline_sigs.is_empty() {
                    opaque_failure = true;
                }
            }

            if new_diags.is_empty() && !opaque_failure {
                // Intermediate slice k compiles cleanly!
                k += 1;
                moves_on_k = 0;
                continue;
            }

            // Try Move 1 (Pull Provider) and Move 2 (Push Consumer) within the move budget.
            let mut progressed = false;

            if moves_on_k < cfg.max_moves_per_slice && !new_diags.is_empty() {
                if let Some((candidate, desc)) = try_pull_provider(&raw_slices, k, dag, &new_diags)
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
                        try_push_consumer(&raw_slices, k, dag, &new_diags)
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

            if !progressed {
                // Move 3 (Coalesce Fallback): strictly decreases slice count -> guaranteed termination.
                let next = raw_slices.remove(k + 1);
                let count = next.len();
                raw_slices[k].extend(next);
                events.push(ConvergenceEvent {
                    slice_index: k + 1,
                    action: "coalesce".to_string(),
                    detail: format!(
                        "merged slice #{} (+{count} unit(s)) into slice #{} to restore compilation",
                        k + 2,
                        k + 1
                    ),
                });
                moves_on_k = 0;
            }
        }

        wt.cleanup()?;
    }

    // 3. Finalize slice metadata, materialize every prefix tree SHA, and prove losslessness.
    let mut slices = finalize_slices(dag, raw_slices);
    let mut cumulative: Vec<usize> = Vec::new();
    let mut last_tree_sha = range.base_tree.clone();

    for slice in &mut slices {
        cumulative.extend_from_slice(&slice.unit_ids);
        let state = PrefixState::build(file_diffs, &dag.units, &cumulative);
        let tree_sha = write_prefix_tree(repo, &range.base_tree, &state)?;
        slice.tree_sha = Some(tree_sha.clone());
        slice.verified = !oracles.is_empty();
        last_tree_sha = tree_sha;
    }

    verify_lossless_tree(&last_tree_sha, &range.target_tree)?;

    Ok(ConvergenceReport {
        slices,
        oracles_used,
        notes,
        baseline_preexisting_errors,
        oracle_runs,
        events,
        lossless_verified: true,
        target_tree_sha: range.target_tree.clone(),
        duration_ms: start.elapsed().as_millis(),
    })
}

/// Move 1: Pull a missing symbol/file provider (plus its transitive dependencies in slices > k)
/// earlier into slice `k`.
fn try_pull_provider(
    raw_slices: &[Vec<usize>],
    k: usize,
    dag: &DependencyGraph,
    new_diags: &[Diagnostic],
) -> Option<(Vec<Vec<usize>>, String)> {
    let mut later_units: HashSet<usize> = HashSet::new();
    for s in &raw_slices[(k + 1)..] {
        later_units.extend(s.iter().copied());
    }

    let mut target_providers: Vec<usize> = Vec::new();
    let mut matched_label = String::new();

    for diag in new_diags {
        let Some(sym) = &diag.missing_symbol else {
            continue;
        };
        let sym_tail = sym
            .rsplit('/')
            .next()
            .unwrap_or(sym)
            .trim_end_matches(".js")
            .trim_end_matches(".ts")
            .trim_end_matches(".py");

        let mut matches: Vec<usize> = Vec::new();
        for &uid in &later_units {
            let u = &dag.units[uid];
            let defines_sym = u.defined_symbols.contains(sym)
                || (!sym_tail.is_empty() && u.path.contains(sym_tail));
            if defines_sym {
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
    let mut to_pull: HashSet<usize> = HashSet::new();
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

    // Avoid collapsing all remaining slices via a single pull (let Move 2 or Move 3 decide).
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

/// Move 2: Push failing consumer units inside slice `k` that have no in-slice dependents forward
/// to slice `k + 1`, preserving the total number of slices.
fn try_push_consumer(
    raw_slices: &[Vec<usize>],
    k: usize,
    dag: &DependencyGraph,
    new_diags: &[Diagnostic],
) -> Option<(Vec<Vec<usize>>, String)> {
    let slice_k_set: HashSet<usize> = raw_slices[k].iter().copied().collect();
    let failing_files: HashSet<&str> = new_diags.iter().filter_map(|d| d.file.as_deref()).collect();
    if failing_files.is_empty() {
        return None;
    }

    let mut to_push: HashSet<usize> = HashSet::new();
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

    // Also include any in-slice successors of pushed units so DAG order stays intact.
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

    // Only push if at least 1 unit remains in slice `k` (otherwise pushing empties slice `k`).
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
