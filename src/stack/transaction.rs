//! Publish application refs, private stack state, and rollback history in a
//! single compare-and-swap transaction. There is no post-commit file write.
use super::{StackState, branch_ref, catalog, decode, ensure_exclusive, fail, state_ref};
use crate::emit::UndoResult;
use crate::error::Result;
use crate::git::{GitRepo, RefUpdate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) const HISTORY: &str = "refs/diffslice/history";

#[derive(Serialize, Deserialize)]
struct Operation {
    version: u8,
    action: String,
    timestamp: u64,
    previous: Option<String>,
    before: Option<StackState>,
    after: Option<StackState>,
    updates: Vec<RefUpdate>,
}

fn encode<T: Serialize>(repo: &GitRepo, value: &T) -> Result<String> {
    let data = serde_json::to_vec(value)
        .map_err(|e| fail(format!("cannot serialize stack record: {e}")))?;
    let out = repo.git_with_stdin(&["hash-object", "-w", "--stdin"], &data)?;
    let oid = String::from_utf8_lossy(&out).trim().to_string();
    if !repo.is_oid(&oid) {
        return Err(fail("could not write stack record"));
    }
    Ok(oid)
}

pub fn history(repo: &GitRepo) -> Result<Value> {
    let mut cursor = repo.ref_sha(HISTORY);
    let mut records = Vec::new();
    let mut visited = BTreeSet::new();
    while let Some(oid) = cursor {
        if !visited.insert(oid.clone()) {
            return Err(fail("cycle in operation history"));
        }
        let op: Operation = decode(repo, &oid)?;
        if op.version != 1 {
            return Err(fail("unsupported history version"));
        }
        let stack = op
            .after
            .as_ref()
            .or(op.before.as_ref())
            .ok_or_else(|| fail("missing stack in history"))?;
        records.push(
            json!({"id":oid,"stack_id":stack.stack_id,"prefix":stack.prefix,"action":op.action,
            "timestamp":op.timestamp,"updates":op.updates}),
        );
        cursor = op.previous;
    }
    let retained = repo.git_readonly_text(&[
        "for-each-ref",
        "--format=%(objectname)",
        "refs/diffslice/retain",
    ])?;
    let bytes = repo.git_readonly_text(&[
        "for-each-ref",
        "--format=%(objectsize:disk)",
        "refs/diffslice/operations",
    ])?;
    let record_bytes = bytes
        .lines()
        .filter_map(|l| l.parse::<u64>().ok())
        .sum::<u64>();
    Ok(
        json!({"operations":records,"retained_commits":retained.lines().count(),"history_object_bytes":record_bytes,"retention":"indefinite (local)"}),
    )
}

fn validate_refs(
    repo: &GitRepo,
    updates: &[RefUpdate],
    before: Option<&StackState>,
    after: Option<&StackState>,
    undo: bool,
    dry_run: bool,
) -> Result<BTreeMap<String, String>> {
    let checked = repo.checked_out_branches()?;
    let mut changing = BTreeMap::new();
    for u in updates {
        let branch = u
            .full_ref
            .strip_prefix("refs/heads/")
            .ok_or_else(|| fail("expected a branch ref"))?;
        repo.validate_branch_name(branch)?;
        if !before
            .iter()
            .chain(after.iter())
            .flat_map(|s| &s.layers)
            .any(|l| l.branch == branch)
        {
            return Err(fail("operation contains a branch outside its stack"));
        }
        if checked.contains(branch) {
            return Err(fail(format!(
                "branch {branch} is checked out in a worktree"
            )));
        }
        if changing.insert(&u.full_ref, &u.new_sha).is_some() {
            return Err(fail("duplicate branch in transaction"));
        }
        if u.old_sha.is_none() && u.new_sha.is_none() {
            return Err(fail("delete requires an expected old object id"));
        }
        for oid in u.old_sha.iter().chain(u.new_sha.iter()) {
            if !(repo.is_oid(oid) || (dry_run && oid.starts_with("dry-run-"))) {
                return Err(fail("invalid object id in branch transaction"));
            }
        }
        if repo.ref_sha(&u.full_ref) != u.old_sha {
            return Err(fail(format!(
                "branch {branch} changed; preview the operation again"
            )));
        }
    }
    let mut verify = BTreeMap::new();
    // A restack can observe a locally amended branch without writing it. An
    // undo must verify that observed tip, preserving the user's amendment
    // while restoring the old registry (status will again show "moved").
    let mut expected = BTreeMap::new();
    for layer in after.iter().flat_map(|s| &s.layers) {
        expected.insert(&layer.branch, &layer.tip);
    }
    if undo {
        for layer in before.iter().flat_map(|s| &s.layers) {
            if !changing.contains_key(&branch_ref(&layer.branch)) {
                expected.insert(&layer.branch, &layer.tip);
            }
        }
    }
    for (branch, tip) in expected {
        let name = branch_ref(branch);
        if let Some(new) = changing.get(&name) {
            if !undo && new.as_ref() != Some(tip) {
                return Err(fail("resulting stack disagrees with branch transaction"));
            }
        } else {
            repo.validate_branch_name(branch)?;
            if !repo.is_oid(tip) || repo.ref_sha(&name).as_ref() != Some(tip) {
                return Err(fail(format!(
                    "unchanged stack layer {branch} has moved; run stack status"
                )));
            }
            verify.insert(name, tip.clone());
        }
    }
    Ok(verify)
}

pub(crate) fn publish(
    repo: &GitRepo,
    before: Option<&StackState>,
    after: Option<&StackState>,
    action: &str,
    updates: &[RefUpdate],
    dry_run: bool,
) -> Result<()> {
    let head = repo.ref_sha(HISTORY);
    commit(repo, before, after, action, updates, dry_run, head)
}

fn commit(
    repo: &GitRepo,
    before: Option<&StackState>,
    after: Option<&StackState>,
    action: &str,
    updates: &[RefUpdate],
    dry_run: bool,
    head: Option<String>,
) -> Result<()> {
    let state = after
        .or(before)
        .ok_or_else(|| fail("empty stack operation"))?;
    if !repo.is_oid(&state.stack_id) {
        return Err(fail("invalid stack ID"));
    }
    let registry = catalog(repo)?;
    if let Some(s) = after {
        ensure_exclusive(&registry, s)?
    }
    let current = registry.iter().find(|s| s.stack_id == state.stack_id);
    // Snapshots serialized inside history have no transient ref metadata.
    let mut expected = before.cloned();
    if let Some(s) = expected.as_mut()
        && s.snapshot.is_none()
    {
        s.snapshot = current.and_then(|c| c.snapshot.clone());
    }
    if current != expected.as_ref() {
        return Err(fail("stack changed since preview; run stack status"));
    }
    let mut verify = validate_refs(repo, updates, before, after, action == "undo", dry_run)?;
    if dry_run {
        return Ok(());
    }

    let op = Operation {
        version: 1,
        action: action.to_owned(),
        timestamp: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        previous: head.clone(),
        before: before.cloned(),
        after: after.cloned(),
        updates: updates.to_vec(),
    };
    let oid = encode(repo, &op)?;
    let new_state = after.map(|s| encode(repo, s)).transpose()?;
    let mut batch = updates.to_vec();
    let old_state = current.and_then(|s| s.snapshot.clone());
    if new_state != old_state {
        batch.push(RefUpdate {
            full_ref: state_ref(&state.stack_id),
            new_sha: new_state,
            old_sha: old_state,
        });
    } else if let Some(unchanged) = old_state {
        verify.insert(state_ref(&state.stack_id), unchanged);
    }
    batch.push(RefUpdate {
        full_ref: HISTORY.into(),
        old_sha: head,
        new_sha: Some(oid.clone()),
    });
    batch.push(RefUpdate {
        full_ref: format!("refs/diffslice/operations/{oid}"),
        old_sha: None,
        new_sha: Some(oid),
    });

    // JSON in blobs doesn't establish reachability. Keep old tips directly
    // referenced so a later Git GC cannot invalidate a rollback.
    let retained: BTreeSet<_> = updates.iter().filter_map(|u| u.old_sha.as_ref()).collect();
    for tip in retained {
        let name = format!("refs/diffslice/retain/{tip}");
        if let Some(actual) = repo.ref_sha(&name) {
            if &actual != tip {
                return Err(fail("invalid retained commit ref"));
            }
            verify.insert(name, actual);
        } else {
            batch.push(RefUpdate {
                full_ref: name,
                old_sha: None,
                new_sha: Some(tip.clone()),
            });
        }
    }

    // The shared HISTORY old OID serializes concurrent writers across all
    // worktrees, including concurrent initial creates. Unchanged layers are
    // explicit verifies, so they cannot move during publication either.
    crate::git::worktree::check_interrupted()?;
    repo.apply_ref_updates_verified(&batch, &verify, &format!("diffslice: {action}"))
}

pub(crate) fn undo(repo: &GitRepo, dry_run: bool) -> Result<UndoResult> {
    let head = repo.ref_sha(HISTORY).ok_or_else(|| {
        fail("no atomic operation to undo; v0.4 manifests must be reviewed separately")
    })?;
    let op: Operation = decode(repo, &head)?;
    if op.version != 1 {
        return Err(fail("unsupported operation version"));
    }
    let mut reverse = Vec::new();
    let mut reverted_refs = Vec::new();
    let mut deleted_refs = Vec::new();
    for u in op.updates.into_iter().rev() {
        let branch = u
            .full_ref
            .strip_prefix("refs/heads/")
            .ok_or_else(|| fail("non-branch in undo record"))?
            .to_string();
        if u.old_sha.is_some() {
            reverted_refs.push(branch)
        } else {
            deleted_refs.push(branch)
        }
        reverse.push(RefUpdate {
            full_ref: u.full_ref,
            old_sha: u.new_sha,
            new_sha: u.old_sha,
        });
    }
    // Undo restores already known objects, so even the preview can report
    // the exact target OID.
    let ref_plan = crate::emit::RefPlan::from_updates(&reverse, false)?;
    commit(
        repo,
        op.after.as_ref(),
        op.before.as_ref(),
        "undo",
        &reverse,
        dry_run,
        Some(head),
    )?;
    Ok(UndoResult {
        ref_plan,
        reverted_refs,
        deleted_refs,
        dry_run,
    })
}
