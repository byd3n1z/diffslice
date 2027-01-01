//! Shared planning and replay. A saved report is never proof for a new write.
use crate::analysis::graph::DependencyGraph;
use crate::config::{RuntimeConfig, Strategy};
use crate::error::{DiffSliceError, Result};
use crate::git::{
    GitRepo, ResolvedRange,
    diff::{FileDiff, extract_file_diffs},
};
use crate::output::SavedPlan;
use crate::planner::converge::{
    ConvergeRequest, ConvergenceReport, converge_and_verify, verify_fixed_plan,
};
use crate::planner::partition::{
    PlannedSlice, finalize_slices, initial_partition_with_owners, validate_ownership,
};
use petgraph::algo::tarjan_scc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tiny_keccak::{Hasher, Sha3};

fn invalid(s: impl Into<String>) -> DiffSliceError {
    DiffSliceError::Config(s.into())
}

fn digest(value: impl Serialize) -> Result<String> {
    let mut h = Sha3::v256();
    h.update(&serde_json::to_vec(&value).map_err(|e| invalid(e.to_string()))?);
    let mut out = [0; 32];
    h.finalize(&mut out);
    Ok(out.iter().map(|v| format!("{v:02x}")).collect())
}

/// Ordered dictionary: numeric unit IDs only have meaning against this exact list.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlanIdentity {
    contract: u32,
    max_loc: usize,
    split_new_files: bool,
    #[serde(default)]
    base_owners: bool,
    options_id: String,
    source_id: String,
    graph_id: String,
    unit_keys: Vec<String>,
}
impl PlanIdentity {
    fn build(
        range: &ResolvedRange,
        files: &[FileDiff],
        dag: &DependencyGraph,
        cfg: &RuntimeConfig,
    ) -> Result<Self> {
        let mut keys = Vec::new();
        for u in &dag.units {
            let f = &files[u.file_idx];
            let hunks = u
                .hunk_indices
                .iter()
                .map(|&n| f.hunks.get(n))
                .collect::<Vec<_>>();
            let blocks = u
                .added_block_indices
                .iter()
                .map(|&n| {
                    dag.analyses[u.file_idx]
                        .blocks
                        .get(n)
                        .map(|b| (b.start_line, b.end_line))
                })
                .collect::<Vec<_>>();
            keys.push(digest((
                &u.path,
                &f.status,
                &f.old_mode,
                &f.new_mode,
                &f.old_sha,
                &f.new_sha,
                hunks,
                blocks,
                u.layer,
                u.uses_import_ledger,
                &u.defined_symbols,
            ))?);
        }
        if keys.iter().collect::<BTreeSet<_>>().len() != keys.len() {
            return Err(invalid(
                "ambiguous unit identity; re-plan without intra-file splitting",
            ));
        }
        let edges = dag
            .graph
            .raw_edges()
            .iter()
            .map(|e| {
                (
                    dag.graph[e.source()],
                    dag.graph[e.target()],
                    e.weight.label(),
                )
            })
            .collect::<BTreeSet<_>>();
        Ok(Self {
            contract: 2,
            max_loc: cfg.max_loc,
            split_new_files: cfg.split_new_files,
            base_owners: cfg.base_owners,
            options_id: digest((
                &cfg.rules,
                &cfg.python_roots,
                cfg.colocate_tests,
                &cfg.codegen,
                &cfg.exclude_from_loc,
            ))?,
            source_id: digest((
                &range.base_commit,
                &range.base_tree,
                &range.target_commit,
                &range.raw_target_tree,
                &range.target_tree,
                range.is_staged,
                range.is_uncommitted,
                &range.excludes,
                &range.object_format,
            ))?,
            graph_id: digest(edges)?,
            unit_keys: keys,
        })
    }
    fn id(&self, slices: &[PlannedSlice]) -> Result<String> {
        digest((self, slices.iter().map(|s| &s.unit_ids).collect::<Vec<_>>()))
    }
}

pub fn validate(dag: &DependencyGraph, slices: &[PlannedSlice], cfg: &RuntimeConfig) -> Result<()> {
    let mut layer = vec![usize::MAX; dag.units.len()];
    if slices.is_empty() {
        return Err(invalid("empty plan"));
    }
    for (idx, s) in slices.iter().enumerate() {
        if s.unit_ids.is_empty() {
            return Err(invalid("empty slice in plan"));
        }
        if s.custom_title
            .as_ref()
            .is_some_and(|v| v.trim().is_empty() || v.chars().any(char::is_control))
        {
            return Err(invalid("a custom title must be a nonempty single line"));
        }
        for &id in &s.unit_ids {
            let dest = layer
                .get_mut(id)
                .ok_or_else(|| invalid(format!("unknown unit {id}")))?;
            if *dest != usize::MAX {
                return Err(invalid(format!("duplicate unit {id}")));
            }
            *dest = idx;
        }
    }
    if layer.contains(&usize::MAX) {
        return Err(invalid("missing units in plan"));
    }
    for component in tarjan_scc(&dag.graph) {
        if component
            .iter()
            .any(|&n| layer[dag.graph[n]] != layer[dag.graph[component[0]]])
        {
            return Err(invalid("cannot split a dependency cycle across slices"));
        }
    }
    for e in dag.graph.raw_edges() {
        let (from, to) = (dag.graph[e.source()], dag.graph[e.target()]);
        if e.weight.is_hard() && layer[from] > layer[to] {
            return Err(invalid(format!(
                "{} must precede {} ({})",
                dag.units[from].path,
                dag.units[to].path,
                e.weight.label()
            )));
        }
    }
    validate_ownership(dag, slices, cfg)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanMetrics {
    initial_slice_count: usize,
    slice_count: usize,
    largest_churn: usize,
    mixed_owners: usize,
    oversized: usize,
}
impl PlanMetrics {
    fn for_slices(initial_slice_count: usize, slices: &[PlannedSlice], max_loc: usize) -> Self {
        let churn = slices.iter().map(|s| s.added_lines + s.removed_lines);
        Self {
            initial_slice_count,
            slice_count: slices.len(),
            largest_churn: churn.clone().max().unwrap_or_default(),
            mixed_owners: slices.iter().filter(|s| s.owners.len() > 1).count(),
            oversized: churn.filter(|n| *n > max_loc).count(),
        }
    }
}

pub struct PlanSession<'a> {
    pub repo: &'a GitRepo,
    pub range: &'a ResolvedRange,
    pub cfg: &'a RuntimeConfig,
    pub files: Vec<FileDiff>,
    pub dag: DependencyGraph,
}
impl<'a> PlanSession<'a> {
    pub fn open(
        repo: &'a GitRepo,
        range: &'a ResolvedRange,
        cfg: &'a RuntimeConfig,
    ) -> Result<Self> {
        let files = extract_file_diffs(repo, &range.base_tree, &range.target_tree)?;
        let dag = DependencyGraph::build(repo, range, &files, cfg)?;
        Ok(Self {
            repo,
            range,
            cfg,
            files,
            dag,
        })
    }
    pub fn initial(&self) -> Vec<PlannedSlice> {
        initial_partition_with_owners(&self.repo.root, &self.dag, self.cfg)
    }
    pub fn checks(&self) -> Result<crate::oracle::OracleSelection> {
        let changed = self
            .files
            .iter()
            .map(|f| f.path.clone())
            .collect::<Vec<_>>();
        crate::oracle::select_tree_oracles(
            self.repo,
            &self.range.target_tree,
            &self.dag.detected_languages,
            &changed,
            self.cfg,
        )
    }
    pub fn evaluate(&self, fixed: Option<Vec<PlannedSlice>>) -> Result<ConvergenceReport> {
        let is_fixed = fixed.is_some();
        let initial_slices = fixed.unwrap_or_else(|| self.initial());
        validate(&self.dag, &initial_slices, self.cfg)?;
        let (oracles, mut notes) = self.checks()?;
        notes.extend(self.dag.warnings.iter().cloned());
        let initial_count = initial_slices.len();
        let request = ConvergeRequest {
            repo: self.repo,
            range: self.range,
            file_diffs: &self.files,
            dag: &self.dag,
            initial_slices,
            oracles: &oracles,
            notes,
            cfg: self.cfg,
        };
        let mut report = if is_fixed {
            verify_fixed_plan(request)?
        } else {
            converge_and_verify(request)?
        };
        validate(&self.dag, &report.slices, self.cfg)?;
        let mut position = vec![0; self.dag.units.len()];
        for (index, slice) in report.slices.iter().enumerate() {
            for &unit in &slice.unit_ids {
                position[unit] = index;
            }
        }
        for edge in self
            .dag
            .graph
            .raw_edges()
            .iter()
            .filter(|e| !e.weight.is_hard())
        {
            let (from, to) = (self.dag.graph[edge.source()], self.dag.graph[edge.target()]);
            if position[from] > position[to] {
                report.notes.push(format!(
                    "Advisory {} order reversed: {} (slice {}) after {} (slice {})",
                    edge.weight.label(),
                    self.dag.units[from].path,
                    position[from] + 1,
                    self.dag.units[to].path,
                    position[to] + 1
                ));
            }
        }
        report.plan_id =
            PlanIdentity::build(self.range, &self.files, &self.dag, self.cfg)?.id(&report.slices)?;
        report.metrics = Some(PlanMetrics::for_slices(
            initial_count,
            &report.slices,
            self.cfg.max_loc,
        ));
        Ok(report)
    }
    pub fn save(&self, path: &Path, report: &ConvergenceReport) -> Result<()> {
        let analysis = PlanIdentity::build(self.range, &self.files, &self.dag, self.cfg)?;
        let saved = SavedPlan {
            schema_version: 2,
            plan_id: analysis.id(&report.slices)?,
            analysis: Some(analysis),
            explanation: Some(crate::explain::recorded_explanation(
                &self.dag, report, self.cfg,
            )),
            range: self.range.clone(),
            total_files: self.files.len(),
            total_units: self.dag.units.len(),
            graph_edges: self.dag.edge_count,
            report: report.clone(),
        };
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(
            path,
            serde_json::to_vec_pretty(&saved).map_err(|e| invalid(e.to_string()))?,
        )?;
        Ok(())
    }

    pub fn compare(&self) -> Result<serde_json::Value> {
        let mut groups: BTreeMap<Vec<Vec<usize>>, Vec<Strategy>> = BTreeMap::new();
        let mut candidates = Vec::new();
        for strategy in [Strategy::Balanced, Strategy::Review, Strategy::Compact] {
            let cfg = RuntimeConfig {
                strategy,
                ..self.cfg.clone()
            };
            let s = initial_partition_with_owners(&self.repo.root, &self.dag, &cfg);
            if let Err(e) = validate(&self.dag, &s, &cfg) {
                candidates
                    .push(serde_json::json!({"strategies":[strategy],"rejected":e.to_string()}));
                continue;
            }
            groups
                .entry(s.into_iter().map(|s| s.unit_ids).collect())
                .or_default()
                .push(strategy);
        }
        let distinct = groups.len();
        for (ids, strategies) in groups {
            let mut slices = finalize_slices(&self.dag, ids, &self.cfg.exclude_from_loc);
            crate::planner::partition::annotate_slices_with_owners_and_risk(
                &self.repo.root,
                &self.dag,
                &mut slices,
            );
            candidates.push(
                serde_json::json!({"strategies":strategies,"slice_count":slices.len(),
                "metrics":PlanMetrics::for_slices(slices.len(), &slices, self.cfg.max_loc),
                "largest_churn":slices.iter().map(|s|s.added_lines+s.removed_lines).max(),
                "mixed_owners":slices.iter().filter(|s|s.owners.len()>1).count(),"slices":slices}),
            );
        }
        let note = match distinct {
            0 => "No strategy meets the current constraints. Inspect the rejection reasons.",
            1 => {
                "Only one distinct valid grouping remains. Strategies sharing a boundary are shown together."
            }
            _ => "Choose one strategy with --strategy to verify its final slices.",
        };
        Ok(
            serde_json::json!({"result":"static","candidates":candidates,"target_tree":self.range.target_tree,"distinct":distinct,"note":note}),
        )
    }
}

pub type PlanResult = (usize, DependencyGraph, ConvergenceReport);
pub fn plan(repo: &GitRepo, range: &ResolvedRange, cfg: &RuntimeConfig) -> Result<PlanResult> {
    let s = PlanSession::open(repo, range, cfg)?;
    let report = s.evaluate(None)?;
    Ok((s.files.len(), s.dag, report))
}
pub fn write_allowed(report: &ConvergenceReport, explicit_static: bool) -> Result<()> {
    if !report.lossless_verified
        || report.slices.last().and_then(|s| s.tree_sha.as_ref()) != Some(&report.target_tree_sha)
    {
        return Err(invalid("cannot emit without final tree verification"));
    }
    if explicit_static && report.oracles_used.is_empty() {
        return Ok(());
    }
    if report.evidence.len() != report.slices.len()
        || report.evidence.iter().zip(&report.slices).any(|(e, s)| {
            !((matches!(e.result.as_str(), "clean" | "baseline")
                && e.coverage == "full"
                && !e.checks.is_empty()
                && e.checks == report.oracles_used
                && e.uncovered_paths.is_empty())
                || (e.result == "static"
                    && e.coverage == "not_required"
                    && report.oracles_used.is_empty()))
                || s.tree_sha.as_ref() != Some(&e.tree_sha)
                || e.index != s.index
        })
    {
        return Err(DiffSliceError::Oracle("incomplete verification; configure checks or explicitly request a static local apply with --no-verify".into()));
    }
    Ok(())
}

pub fn read_saved(path: &Path) -> Result<SavedPlan> {
    let saved: SavedPlan = serde_json::from_slice(&std::fs::read(path)?)
        .map_err(|e| invalid(format!("invalid saved plan: {e}")))?;
    match saved.schema_version {
        1 => {}
        2 if saved.analysis.is_some() => {}
        _ => {
            return Err(invalid(
                "unsupported or incomplete plan schema; generate a new plan",
            ));
        }
    }
    Ok(saved)
}

pub fn read_recorded(path: &Path) -> Result<SavedPlan> {
    let saved = read_saved(path)?;
    if let Some(ref a) = saved.analysis
        && a.id(&saved.report.slices)? != saved.plan_id
    {
        return Err(invalid(
            "the saved grouping changed; historical evidence is stale",
        ));
    }
    Ok(saved)
}

pub fn replay(
    repo: &GitRepo,
    path: &Path,
    cfg: &mut RuntimeConfig,
    args: &crate::cli::SharedSliceArgs,
) -> Result<(ResolvedRange, usize, DependencyGraph, ConvergenceReport)> {
    let mut saved = read_saved(path)?;
    let range = &mut saved.range;
    if range.is_staged && range.is_uncommitted
        || range.target_commit.is_some() == (range.is_staged || range.is_uncommitted)
    {
        return Err(invalid("inconsistent plan source kind"));
    }
    if saved.schema_version == 1 {
        range.raw_target_tree = range.target_tree.clone();
        range.object_format = repo.object_format.clone();
        saved.analysis = None;
    }
    if range.object_format != repo.object_format
        || [
            &range.base_commit,
            &range.base_tree,
            &range.raw_target_tree,
            &range.target_tree,
        ]
        .iter()
        .any(|s| !repo.is_oid(s))
        || range
            .target_commit
            .as_ref()
            .is_some_and(|s| !repo.is_oid(s))
    {
        return Err(invalid("invalid object IDs in saved plan"));
    }
    for (commit, tree) in std::iter::once((&range.base_commit, &range.base_tree)).chain(
        range
            .target_commit
            .as_ref()
            .map(|c| (c, &range.raw_target_tree)),
    ) {
        if repo.rev_parse(&format!("{commit}^{{commit}}"))? != *commit
            || repo.rev_parse(&format!("{commit}^{{tree}}"))? != *tree
        {
            return Err(invalid("commit and tree in saved plan do not match"));
        }
    }
    if repo.rev_parse(&format!("{}^{{tree}}", range.raw_target_tree))? != range.raw_target_tree {
        return Err(invalid("saved target is not a tree"));
    }
    let (target, excluded) =
        repo.apply_tree_excludes(&range.base_tree, &range.raw_target_tree, &range.excludes)?;
    if target != range.target_tree {
        return Err(invalid("filtered target does not match saved source"));
    }
    range.excluded_paths = excluded;
    if let Some(a) = &saved.analysis {
        cfg.base_owners |= a.base_owners;
        if args.max_loc.is_none() {
            cfg.max_loc = a.max_loc.max(1);
        }
        if !args.split_new_files && !args.no_split_new_files {
            cfg.split_new_files = a.split_new_files;
        }
    }
    let s = PlanSession::open(repo, range, cfg)?;
    if let Some(a) = saved.analysis {
        if a != PlanIdentity::build(range, &s.files, &s.dag, cfg)? {
            return Err(invalid(
                "plan inputs, options or unit boundaries changed; re-plan",
            ));
        }
    } else if s.files.len() != s.dag.units.len() || saved.total_units != s.dag.units.len() {
        return Err(invalid("ambiguous v1 mapping; re-plan with version 0.5"));
    }
    let original = saved.report.slices;
    validate(&s.dag, &original, cfg)?;
    let mut slices = finalize_slices(
        &s.dag,
        original.iter().map(|x| x.unit_ids.clone()).collect(),
        &cfg.exclude_from_loc,
    );
    for (edited, old) in slices.iter_mut().zip(&original) {
        if saved.schema_version == 1 && edited.files != old.files {
            return Err(invalid("v1 paths changed; re-plan"));
        }
        edited.custom_title = old.custom_title.clone();
    }
    let report = s.evaluate(Some(slices))?;
    if saved.schema_version == 1
        && report
            .slices
            .iter()
            .zip(&original)
            .any(|(a, b)| a.tree_sha != b.tree_sha)
    {
        return Err(invalid(
            "v1 trees cannot be reconstructed uniquely; re-plan",
        ));
    }
    Ok((range.clone(), s.files.len(), s.dag, report))
}
