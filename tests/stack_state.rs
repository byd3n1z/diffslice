//! Regression coverage for complete stack discovery, mutation preflight and recovery.
use diffslice::{
    emit,
    git::{GitRepo, RefUpdate},
    stack,
};
use std::{fs, path::Path, process::Command};
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let r = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        r.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&r.stderr)
    );
    String::from_utf8(r.stdout).unwrap().trim().to_string()
}

fn fixture() -> (TempDir, GitRepo, Vec<String>) {
    let tmp = TempDir::new().unwrap();
    let p = tmp.path();
    git(p, &["init", "-b", "main"]);
    git(p, &["config", "user.name", "Stack Test"]);
    git(p, &["config", "user.email", "test@example.invalid"]);
    git(p, &["config", "commit.gpgsign", "false"]);
    git(p, &["commit", "--allow-empty", "-m", "base"]);
    git(p, &["checkout", "-b", "dev"]);
    let mut branches = vec![];
    for i in 1..=3 {
        let name = format!("review/{i}");
        fs::write(p.join("value"), i.to_string()).unwrap();
        git(p, &["add", "value"]);
        git(p, &["commit", "-m", &name]);
        git(p, &["branch", &name]);
        branches.push(name);
    }
    let repo = GitRepo::discover(p).unwrap();
    (tmp, repo, branches)
}

fn all(repo: &GitRepo) -> String {
    git(&repo.root, &["show-ref"])
}

#[test]
fn r05_preview_matches_apply_for_pruning_and_collisions() {
    let (tmp, r, names) = fixture();
    stack::adopt(&r, "review", &names, false).unwrap();
    git(tmp.path(), &["branch", "review/personal", "review/1"]);
    let before = all(&r);
    let original_heads = git(tmp.path(), &["show-ref", "--heads"]);
    let apply = |preview| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_diffslice"));
        cmd.current_dir(tmp.path()).args([
            "--json",
            "apply",
            "main..HEAD",
            "--no-verify",
            "--prefix",
            "review",
            "--prune-prefix",
        ]);
        if preview {
            cmd.arg("--dry-run");
        }
        cmd.output().unwrap()
    };
    let success = |out: std::process::Output| {
        assert!(
            out.status.success(),
            "{} {}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        json["emit"].clone()
    };
    let preview = success(apply(true));
    assert_eq!(all(&r), before);
    let applied = success(apply(false));
    assert_eq!(applied["pruned_branches"], serde_json::json!(names));
    assert_eq!(preview["pruned_branches"], applied["pruned_branches"]);
    assert!(preview["ref_plan"][0]["new_oid"].is_null());
    assert!(applied["ref_plan"][0]["new_oid"].is_string());
    let target = applied["layers"][0]["branch"].as_str().unwrap();
    let current = all(&r);
    for dry_run in [true, false] {
        let result = apply(dry_run);
        let msg = format!(
            "{} {}",
            String::from_utf8_lossy(&result.stderr),
            String::from_utf8_lossy(&result.stdout)
        );
        assert_eq!(result.status.code(), Some(4), "{msg}");
        assert!(
            msg.contains(target) && msg.contains("already exists"),
            "{msg}"
        );
        assert_eq!(all(&r), current);
    }
    emit::run_undo(&r, false).unwrap();
    assert_eq!(original_heads, git(tmp.path(), &["show-ref", "--heads"]));
}

#[test]
fn partial_legacy_manifest_does_not_establish_ownership() {
    let (tmp, r, names) = fixture();
    let dir = r.git_dir.join("diffslice");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("last-apply.json"),
        r#"{"updates":[{"full_ref":"refs/heads/review/1"}]}"#,
    )
    .unwrap();
    assert!(stack::discover(&r, None, &[]).is_err());
    assert!(emit::run_undo(&r, false).is_err());
    stack::adopt(&r, "review", &names, false).unwrap();
    git(tmp.path(), &["branch", "-m", "review/1", "review/new"]);
    git(tmp.path(), &["branch", "-D", "review/2"]);
    git(tmp.path(), &["branch", "-f", "review/3", "main"]);
    let status = stack::status(&r, Some("review")).unwrap();
    let layers = &status["stacks"][0]["layers"];
    assert_eq!(layers[0]["status"], "possible_rename");
    assert_eq!(layers[1]["status"], "missing");
    assert_eq!(layers[2]["status"], "moved");
}

#[test]
fn adoption_preview_and_invalid_chains_never_write() {
    let (_tmp, r, names) = fixture();
    let start = all(&r);
    assert!(stack::discover(&r, Some("review"), &[]).is_err());
    assert!(stack::adopt(&r, "review", &[names[0].clone(), names[0].clone()], false).is_err());
    assert!(stack::adopt(&r, "review", &[names[0].clone(), names[2].clone()], false).is_err());
    stack::adopt(&r, "review", &names, true).unwrap();
    assert_eq!(start, all(&r));
}

#[test]
fn r04_single_layer_delta_keeps_the_entire_stack_across_worktrees() {
    let (tmp, r, names) = fixture();
    stack::adopt(&r, "review", &names, false).unwrap();
    let before = stack::discover(&r, None, &[]).unwrap();
    git(tmp.path(), &["commit", "--amend", "-m", "amended"]);
    let tip = r.rev_parse("HEAD").unwrap();
    let mut tips = before
        .layers
        .iter()
        .map(|l| (l.branch.clone(), l.tip.clone()))
        .collect::<Vec<_>>();
    tips[2].1 = tip.clone();
    let refs = [RefUpdate {
        full_ref: "refs/heads/review/3".into(),
        old_sha: Some(before.layers[2].tip.clone()),
        new_sha: Some(tip.clone()),
    }];
    stack::rewrite(
        &r,
        &before,
        "absorb",
        &before.base_commit,
        &tips,
        &refs,
        false,
    )
    .unwrap();
    let path = tmp.path().join("wt");
    git(
        tmp.path(),
        &[
            "worktree",
            "add",
            "--detach",
            path.to_str().unwrap(),
            "main",
        ],
    );
    let linked = GitRepo::discover(&path).unwrap();
    let after = stack::discover(&linked, Some("review"), &[]).unwrap();
    assert_eq!(after.layers.len(), 3);
    assert_eq!(after.layers[2].tip, tip);
    assert_eq!(after.layers[2].layer_id, before.layers[2].layer_id);
    assert!(stack::discover(&r, None, &names[1..]).is_err());
    let current = all(&r);
    assert!(
        stack::rewrite(
            &r,
            &before,
            "restack",
            &before.base_commit,
            &tips,
            &refs,
            false
        )
        .is_err()
    );
    assert_eq!(current, all(&r));
    emit::run_undo(&linked, false).unwrap();
    assert_eq!(stack::discover(&r, None, &[]).unwrap(), before);
    assert_eq!(r.rev_parse("review/3").unwrap(), before.layers[2].tip);
    assert_eq!(
        stack::history(&r).unwrap()["operations"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn r06_clean_only_managed_merged_layers_and_recover_all_tips() {
    let (tmp, r, names) = fixture();
    git(tmp.path(), &["branch", "review/personal", "review/1"]);
    stack::adopt(&r, "review", &names, false).unwrap();
    let before = all(&r);
    let preview = emit::run_clean(&r, "review", false, Some("review/2"), true).unwrap();
    assert_eq!(preview.deleted_branches, &names[..2]);
    assert_eq!(preview.kept_unmerged, &names[2..]);
    assert_eq!(preview.unmanaged, ["review/personal"]);
    assert_eq!(before, all(&r));
    let clean = emit::run_clean(&r, "review", false, Some("review/2"), false).unwrap();
    assert_eq!(clean.deleted_branches, preview.deleted_branches);
    let remaining = stack::discover(&r, None, &[]).unwrap();
    assert_eq!(remaining.layers.len(), 1);
    assert_eq!(remaining.layers[0].parent, remaining.base_commit);
    assert!(r.rev_exists("review/personal"));
    let changed = all(&r);
    let undo = emit::run_undo_preview(&r, false, true).unwrap();
    assert_eq!(undo.reverted_refs.len(), 2);
    assert_eq!(changed, all(&r));
    emit::run_undo(&r, false).unwrap();
    assert_eq!(stack::discover(&r, None, &[]).unwrap().layers.len(), 3);
    assert_eq!(
        r.rev_parse("review/2").unwrap(),
        r.rev_parse("review/3^").unwrap()
    );
}

#[test]
fn locked_ref_and_stale_undo_leave_no_partial_updates() {
    let (_tmp, r, names) = fixture();
    stack::adopt(&r, "review", &names, false).unwrap();
    let before = all(&r);
    let lock = r.git_dir.join("refs/heads/review/3.lock");
    fs::write(&lock, "").unwrap();
    assert!(emit::run_clean(&r, "review", false, Some("dev"), false).is_err());
    assert_eq!(before, all(&r));
    fs::remove_file(lock).unwrap();
    emit::run_clean(&r, "review", false, Some("dev"), false).unwrap();
    git(&r.root, &["branch", "review/1", "dev"]);
    let changed = all(&r);
    assert!(emit::run_undo(&r, true).is_err());
    assert_eq!(changed, all(&r));
}
