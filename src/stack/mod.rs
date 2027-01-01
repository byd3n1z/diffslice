//! Complete stack snapshots are independent of operation deltas. Both are Git
//! objects in the common ref store, so all linked worktrees observe the same state.
mod transaction;

use crate::emit::{EmitMode, EmittedLayer};
use crate::error::{DiffSliceError, Result};
use crate::git::{GitRepo, RefUpdate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
pub use transaction::history;
pub(crate) use transaction::{publish, undo};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StackState {
    pub version: u8,
    pub stack_id: String,
    pub prefix: String,
    pub base_commit: String,
    pub mode: EmitMode,
    pub layers: Vec<LayerState>,
    #[serde(skip)]
    snapshot: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LayerState {
    pub layer_id: String,
    pub branch: String,
    pub tip: String,
    pub tree: String,
    pub parent: String,
}

fn fail(msg: impl Into<String>) -> DiffSliceError {
    DiffSliceError::Git(msg.into())
}

fn branch_ref(name: &str) -> String {
    format!("refs/heads/{name}")
}

fn state_ref(id: &str) -> String {
    format!("refs/diffslice/stacks/{id}/state")
}

fn decode<T: serde::de::DeserializeOwned>(repo: &GitRepo, oid: &str) -> Result<T> {
    if !repo.is_oid(oid) {
        return Err(fail("invalid stack record object id"));
    }
    let data = repo.git_readonly_bytes(&["cat-file", "blob", oid])?;
    serde_json::from_slice(&data).map_err(|e| fail(format!("invalid stack record: {e}")))
}

fn catalog(repo: &GitRepo) -> Result<Vec<StackState>> {
    let mut states = Vec::new();
    let listing = repo.git_readonly_text(&[
        "for-each-ref",
        "--format=%(objectname) %(refname)",
        "refs/diffslice/stacks/*/state",
    ])?;
    for row in listing.lines() {
        let (oid, name) = row
            .split_once(' ')
            .ok_or_else(|| fail("invalid stack reference"))?;
        let mut state: StackState = decode(repo, oid)?;
        if state.version != 1
            || !repo.is_oid(&state.stack_id)
            || name != state_ref(&state.stack_id)
            || state.layers.is_empty()
        {
            return Err(fail("unsupported or incomplete stack record"));
        }
        state.snapshot = Some(oid.to_owned());
        states.push(state);
    }
    states.sort_by(|a, b| a.prefix.cmp(&b.prefix));
    Ok(states)
}

fn is_multibranch(s: &StackState) -> bool {
    !matches!(s.mode, EmitMode::Commits | EmitMode::Gerrit)
}

fn heads(repo: &GitRepo) -> Result<BTreeMap<String, String>> {
    let text = repo.git_readonly_text(&[
        "for-each-ref",
        "--format=%(objectname) %(refname:strip=2)",
        "refs/heads",
    ])?;
    Ok(text
        .lines()
        .filter_map(|r| r.split_once(' '))
        .map(|(oid, branch)| (branch.to_string(), oid.to_string()))
        .collect())
}

pub fn list(repo: &GitRepo) -> Result<Value> {
    let states = catalog(repo)?;
    Ok(
        json!({"stacks":states.iter().map(|s| json!({"stack_id":s.stack_id,"prefix":s.prefix,"mode":s.mode,"layers":s.layers.len(),"base_commit":s.base_commit})).collect::<Vec<_>>()}),
    )
}

pub fn status(repo: &GitRepo, prefix: Option<&str>) -> Result<Value> {
    let current = heads(repo)?;
    let checked = repo.checked_out_branches()?;
    let mut results = Vec::new();
    for state in catalog(repo)?
        .iter()
        .filter(|s| prefix.is_none_or(|p| s.prefix == p.trim_end_matches('/')))
    {
        let layers = state
            .layers
            .iter()
            .enumerate()
            .map(|(i, l)| {
                let actual = current.get(&l.branch);
                // A matching tip is a hint, never a basis for transferring ownership.
                let candidates: Vec<_> = current
                    .iter()
                    .filter(|(_, oid)| actual.is_none() && *oid == &l.tip)
                    .map(|(name, _)| name)
                    .collect();
                let status = match actual {
                    None if candidates.len() == 1 => "possible_rename",
                    None => "missing",
                    Some(tip) if tip == &l.tip => "current",
                    _ => "moved",
                };
                json!({
                    "layer_id": l.layer_id, "index": i + 1, "branch": l.branch,
                    "tip": l.tip, "current_tip": actual, "parent": l.parent,
                    "tree": l.tree, "status": status, "rename_candidates": candidates,
                    "checked_out": checked.contains(&l.branch)
                })
            })
            .collect::<Vec<_>>();
        results.push(json!({"prefix":state.prefix,"stack_id":state.stack_id,"mode":state.mode,"base_commit":state.base_commit,"layers":layers}));
    }
    if prefix.is_some() && results.is_empty() {
        return Err(fail(
            "no managed stack for this prefix; use stack list or stack adopt",
        ));
    }
    Ok(json!({"stacks":results}))
}

fn check_prefix(repo: &GitRepo, prefix: &str) -> Result<()> {
    if prefix.is_empty() {
        return Err(fail("a non-empty stack prefix is required"));
    }
    repo.validate_branch_name(prefix)
}

// A new stack generation is unique even after removing and recreating the same prefix.
fn fresh(repo: &GitRepo, prefix: &str, mode: EmitMode, base: &str) -> Result<StackState> {
    check_prefix(repo, prefix)?;
    let head = repo.ref_sha(transaction::HISTORY).unwrap_or_default();
    let bytes = format!("diffslice-stack-v1\n{mode:?}\n{prefix}\n{base}\n{head}");
    let stack_id = String::from_utf8_lossy(
        &repo.git_with_stdin(&["hash-object", "--stdin"], bytes.as_bytes())?,
    )
    .trim()
    .to_string();
    Ok(StackState {
        version: 1,
        stack_id,
        prefix: prefix.to_string(),
        base_commit: base.to_string(),
        mode,
        layers: vec![],
        snapshot: None,
    })
}

fn ensure_exclusive(registry: &[StackState], state: &StackState) -> Result<()> {
    for other in registry.iter().filter(|s| s.stack_id != state.stack_id) {
        if state.prefix == other.prefix
            || state
                .layers
                .iter()
                .any(|l| other.layers.iter().any(|o| o.branch == l.branch))
        {
            return Err(fail(format!(
                "branch or prefix belongs to another stack: {}",
                other.prefix
            )));
        }
    }
    Ok(())
}

fn read_layer(repo: &GitRepo, branch: &str, tip: &str, id: String) -> Result<LayerState> {
    repo.validate_branch_name(branch)?;
    if !repo.is_oid(tip) {
        return Err(fail("invalid layer object id"));
    }
    let row = repo.git_readonly_text(&["show", "-s", "--format=%T %P", tip])?;
    let parts: Vec<_> = row.split_whitespace().collect();
    if parts.len() != 2 {
        return Err(fail(format!(
            "layer {branch} must be a single-parent commit"
        )));
    }
    Ok(LayerState {
        layer_id: id,
        branch: branch.to_string(),
        tip: tip.to_string(),
        tree: parts[0].to_string(),
        parent: parts[1].to_string(),
    })
}

fn explicit(repo: &GitRepo, prefix: &str, branches: &[String]) -> Result<StackState> {
    if branches.is_empty() {
        return Err(fail("supply the complete ordered list of layer branches"));
    }
    let mut seen = BTreeSet::new();
    let mut layers: Vec<LayerState> = Vec::new();
    for branch in branches {
        if !seen.insert(branch) {
            return Err(fail("duplicate layer in stack"));
        }
        repo.validate_branch_name(branch)?;
        let tip = repo.rev_parse(&branch_ref(branch))?;
        let layer = read_layer(repo, branch, &tip, String::new())?;
        if let Some(prev) = layers.last()
            && prev.tip != layer.parent
        {
            return Err(fail(format!(
                "nonlinear stack at {branch}; supply each branch in direct parent order"
            )));
        }
        layers.push(layer);
    }
    let mut state = fresh(repo, prefix, EmitMode::GitStack, &layers[0].parent)?;
    for (index, layer) in layers.iter_mut().enumerate() {
        layer.layer_id = format!("{}-{}", state.stack_id, index + 1);
    }
    state.layers = layers;
    Ok(state)
}

/// Never infer ownership from a prefix or the v0.4 last-write manifest.
pub fn discover(repo: &GitRepo, prefix: Option<&str>, layers: &[String]) -> Result<StackState> {
    let prefix = prefix.map(|s| s.trim_end_matches('/'));
    let registry = catalog(repo)?;
    let mut matched = registry.iter().filter(|s| {
        is_multibranch(s)
            && prefix.is_none_or(|p| s.prefix == p)
            && (layers.is_empty() || s.layers.iter().map(|l| &l.branch).eq(layers.iter()))
    });
    if let Some(state) = matched.next() {
        if matched.next().is_some() {
            return Err(fail("multiple stacks found; pass --prefix"));
        }
        return Ok(state.clone());
    }
    if layers.is_empty() {
        return Err(fail(
            "no complete managed branch stack found; use stack adopt --prefix <prefix> <layers...> or supply an explicit ordered list",
        ));
    }
    let suggested = layers[0]
        .rsplit_once('/')
        .map(|(p, _)| p)
        .unwrap_or(&layers[0]);
    let state = explicit(repo, prefix.unwrap_or(suggested), layers)?;
    ensure_exclusive(&registry, &state)?;
    Ok(state)
}

pub fn adopt(repo: &GitRepo, prefix: &str, layers: &[String], dry_run: bool) -> Result<Value> {
    let state = explicit(repo, prefix.trim_end_matches('/'), layers)?;
    ensure_exclusive(&catalog(repo)?, &state)?;
    publish(repo, None, Some(&state), "adopt", &[], dry_run)?;
    Ok(json!({"dry_run":dry_run,"stack":state}))
}

/// Rewrites always supply the whole resulting stack, even for a one-ref delta.
pub fn rewrite(
    repo: &GitRepo,
    before: &StackState,
    operation: &str,
    base_commit: &str,
    tips: &[(String, String)],
    updates: &[RefUpdate],
    dry_run: bool,
) -> Result<()> {
    if !tips
        .iter()
        .map(|(b, _)| b)
        .eq(before.layers.iter().map(|l| &l.branch))
    {
        return Err(fail("refusing partial or reordered stack rewrite"));
    }
    let mut after = before.clone();
    after.base_commit = base_commit.to_string();
    let mut expected = base_commit;
    for (l, (branch, tip)) in after.layers.iter_mut().zip(tips) {
        *l = read_layer(repo, branch, tip, l.layer_id.clone())?;
        if l.parent != expected {
            return Err(fail(format!(
                "rewritten layer {branch} has unexpected parent"
            )));
        }
        expected = tip;
    }
    if !updates.is_empty() || before != &after || before.snapshot.is_none() {
        publish(
            repo,
            before.snapshot.as_ref().map(|_| before),
            Some(&after),
            operation,
            updates,
            dry_run,
        )?;
    }
    Ok(())
}

/// Freeze registry membership before planning refs or signing any commits.
/// Publication compares this snapshot with the current Git state again.
pub(crate) fn prepare(
    repo: &GitRepo,
    prefix: &str,
    mode: EmitMode,
    base: &str,
) -> Result<StackState> {
    if let Some(state) = catalog(repo)?.into_iter().find(|s| s.prefix == prefix) {
        return Ok(state);
    }
    fresh(repo, prefix, mode, base)
}

/// Validate the same ownership and branch set for preview and execution.
pub(crate) fn apply(
    repo: &GitRepo,
    original: &StackState,
    mode: EmitMode,
    base: &str,
    layers: &[EmittedLayer],
    updates: &[RefUpdate],
    dry_run: bool,
) -> Result<()> {
    let prior = original.snapshot.as_ref().map(|_| original);
    let mut state = original.clone();
    state.mode = mode;
    state.base_commit = base.to_string();
    state.layers.clear();
    let mut parent = base.to_string();
    // Commits/Gerrit have a single managed ref whose parent may be an
    // intermediate commit rather than the original base.
    let mut layers = layers;
    if !is_multibranch(&state) && layers.len() > 1 {
        parent.clone_from(&layers[layers.len() - 2].commit_sha);
        layers = &layers[layers.len() - 1..];
    }
    for l in layers {
        let name = l
            .branch
            .as_ref()
            .ok_or_else(|| fail("missing emitted branch"))?;
        let id = prior
            .and_then(|s| s.layers.iter().find(|x| x.branch == *name))
            .map(|x| x.layer_id.clone())
            .unwrap_or_else(|| format!("{}-{}", state.stack_id, name));
        state.layers.push(LayerState {
            layer_id: id,
            branch: name.clone(),
            tip: l.commit_sha.clone(),
            tree: l.tree_sha.clone(),
            parent: parent.clone(),
        });
        parent = l.commit_sha.clone();
    }
    if let Some(old) = prior {
        for u in updates.iter().filter(|u| u.new_sha.is_none()) {
            if !old
                .layers
                .iter()
                .any(|l| branch_ref(&l.branch) == u.full_ref && Some(&l.tip) == u.old_sha.as_ref())
            {
                return Err(fail("stale ownership when pruning; retry the preview"));
            }
        }
    } else if updates.iter().any(|u| u.new_sha.is_none()) {
        return Err(fail("cannot prune a stack without an ownership record"));
    }
    publish(repo, prior, Some(&state), "apply", updates, dry_run)
}

pub(crate) fn managed(repo: &GitRepo, prefix: &str) -> Result<Option<StackState>> {
    check_prefix(repo, prefix)?;
    Ok(catalog(repo)?
        .into_iter()
        .find(|s| s.prefix == prefix && is_multibranch(s)))
}

pub fn identity(repo: &GitRepo, prefix: &str, mode: EmitMode, base: &str) -> Result<String> {
    if let Some(state) = catalog(repo)?.iter().find(|s| s.prefix == prefix) {
        return Ok(state.stack_id.clone());
    }
    Ok(fresh(repo, prefix, mode, base)?.stack_id)
}
