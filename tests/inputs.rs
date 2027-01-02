//! DS-06 / DS-21. Verify actual Git objects, not just rendered summaries.
use std::{fs, path::Path, process::Command};

use diffslice::git::{GitRepo, RangeOptions, RefUpdate};
use tempfile::TempDir;

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
}

fn init(format: &str) -> (TempDir, GitRepo) {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    git(
        p,
        &["init", "-b", "main", &format!("--object-format={format}")],
    );
    git(p, &["config", "user.name", "Fixture"]);
    git(p, &["config", "user.email", "fixture@example.invalid"]);
    git(p, &["config", "commit.gpgsign", "false"]);
    git(p, &["config", "core.autocrlf", "false"]);
    fs::write(p.join("old name.md"), "moves\n").unwrap();
    fs::write(p.join("gone.txt"), "gone\n").unwrap();
    git(p, &["add", "-A"]);
    git(p, &["commit", "-m", "base"]);
    git(p, &["checkout", "-b", "feature"]);
    let repo = GitRepo::discover(p).unwrap();
    (dir, repo)
}

fn paths(root: &Path, tree: &str) -> Vec<String> {
    git(root, &["ls-tree", "-r", "--name-only", tree])
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn r07_commit_range_filters_rename_both_ways_and_preserves_raw_target() {
    let (dir, repo) = init("sha1");
    let p = dir.path();
    fs::create_dir(p.join("docs")).unwrap();
    fs::rename(p.join("old name.md"), p.join("docs/new.md")).unwrap();
    fs::write(p.join("docs/other.md"), "different\n").unwrap();
    fs::write(p.join("keep"), "include\n").unwrap();
    fs::remove_file(p.join("gone.txt")).unwrap();
    git(p, &["add", "-A"]);
    git(p, &["commit", "-m", "target"]);
    let original = fs::read(p.join(".git/index")).unwrap();
    for (exclude, expected) in [
        ("docs", vec!["keep", "old name.md"]),
        ("docs/**", vec!["keep", "old name.md"]),
        ("old name.md", vec!["docs/other.md", "keep", "old name.md"]),
        (
            "gone.txt",
            vec!["docs/new.md", "docs/other.md", "gone.txt", "keep"],
        ),
    ] {
        let range = repo
            .resolve_range(&RangeOptions {
                range: Some("main..feature"),
                excludes: &[exclude.to_string()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            range.raw_target_tree,
            git(p, &["rev-parse", "feature^{tree}"])
        );
        assert_ne!(range.raw_target_tree, range.target_tree);
        assert_eq!(paths(p, &range.target_tree), expected);
        if exclude != "gone.txt" {
            assert!(range.excluded_paths.contains(&"docs/new.md".to_owned()));
            assert!(range.excluded_paths.contains(&"old name.md".to_owned()));
        }
        assert_eq!(fs::read(p.join(".git/index")).unwrap(), original);
    }
    assert!(
        repo.resolve_range(&RangeOptions {
            excludes: &["docs/[a-z]*".to_owned()],
            ..Default::default()
        })
        .is_err()
    );
}

#[test]
fn snapshot_preserves_gits_racy_index_check_for_same_size_edits() {
    let (dir, repo) = init("sha1");
    let root = dir.path();
    git(root, &["config", "core.trustctime", "false"]);
    git(root, &["config", "core.checkStat", "minimal"]);
    let file = root.join("gone.txt");
    let index = root.join(".git/index");
    let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let touch = |path: &Path| {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
    };
    fs::write(&file, "111").unwrap();
    touch(&file);
    git(root, &["add", "gone.txt"]);
    touch(&index);
    fs::write(&file, "222").unwrap();
    touch(&file);
    let original = fs::read(&index).unwrap();
    for no_untracked in [false, true] {
        let snapshot = repo
            .resolve_range(&RangeOptions {
                uncommitted: true,
                no_untracked,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            git(
                root,
                &["show", &format!("{}:gone.txt", snapshot.target_tree)]
            ),
            "222"
        );
    }
    assert_eq!(fs::read(&index).unwrap(), original);
    assert_eq!(fs::metadata(index).unwrap().modified().unwrap(), stamp);
    assert_eq!(git(root, &["show", ":gone.txt"]), "111");
}

#[test]
fn r08_private_index_sees_staged_additions_and_respects_untracking() {
    let (dir, repo) = init("sha1");
    let p = dir.path();
    fs::write(p.join("staged.txt"), "staged\n").unwrap();
    git(p, &["add", "staged.txt"]);
    git(p, &["rm", "--cached", "gone.txt"]);
    fs::write(p.join("staged.txt"), "working\n").unwrap();
    fs::write(p.join("untracked.txt"), "other\n").unwrap();
    let before = fs::read(p.join(".git/index")).unwrap();
    let staged = repo
        .resolve_range(&RangeOptions {
            staged: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        git(p, &["show", &format!("{}:staged.txt", staged.target_tree)]),
        "staged"
    );
    let tracked = repo
        .resolve_range(&RangeOptions {
            uncommitted: true,
            no_untracked: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        git(p, &["show", &format!("{}:staged.txt", tracked.target_tree)]),
        "working"
    );
    assert_eq!(
        paths(p, &tracked.target_tree),
        ["old name.md", "staged.txt"]
    );
    assert!(tracked.untracked_included.is_empty());
    let included = repo
        .resolve_range(&RangeOptions {
            uncommitted: true,
            excludes: &["untracked.txt".into()],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(included.untracked_included, ["gone.txt"]);
    assert_eq!(
        paths(p, &included.target_tree),
        ["gone.txt", "old name.md", "staged.txt"]
    );
    assert_eq!(fs::read(p.join(".git/index")).unwrap(), before);
}

#[test]
fn dirty_snapshots_never_resolve_a_conflicted_index() {
    let (dir, repo) = init("sha1");
    let p = dir.path();
    fs::write(p.join("gone.txt"), "feature edit\n").unwrap();
    git(p, &["commit", "-am", "feature change"]);
    git(p, &["checkout", "main"]);
    fs::write(p.join("gone.txt"), "main edit\n").unwrap();
    git(p, &["commit", "-am", "main change"]);
    git(p, &["checkout", "feature"]);
    let output = Command::new("git")
        .args(["merge", "main"])
        .current_dir(p)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let before = fs::read(p.join(".git/index")).unwrap();
    for staged in [true, false] {
        let error = repo
            .resolve_range(&RangeOptions {
                staged,
                uncommitted: !staged,
                ..Default::default()
            })
            .unwrap_err();
        assert!(error.to_string().contains("conflicts"), "{error}");
        assert_eq!(fs::read(p.join(".git/index")).unwrap(), before);
    }
}

#[test]
fn reject_invalid_oid_width_and_unconditional_ref_deletion() {
    let (dir, repo) = init("sha1");
    let original = git(dir.path(), &["rev-parse", "main"]);
    for old_sha in [None, Some("1".repeat(64)), Some(repo.null_oid().into())] {
        let op = RefUpdate {
            full_ref: "refs/heads/main".into(),
            new_sha: None,
            old_sha,
        };
        assert!(
            repo.apply_ref_updates_atomic(&[op], "invalid deletion")
                .is_err()
        );
        assert_eq!(git(dir.path(), &["rev-parse", "main"]), original);
    }
}

#[test]
fn sha256_synthesis_filters_deletions_and_roundtrips_refs() {
    let probe = tempfile::tempdir().unwrap();
    let out = Command::new("git")
        .current_dir(probe.path())
        .args(["init", "--object-format=sha256"])
        .output()
        .unwrap();
    if !out.status.success() {
        eprintln!(
            "Git lacks SHA-256 support: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    let (dir, repo) = init("sha256");
    let p = dir.path();
    assert_eq!(repo.object_format, "sha256");
    assert!(!repo.is_oid(&"a".repeat(40)));
    fs::write(p.join("skip.txt"), "ignore").unwrap();
    fs::remove_file(p.join("gone.txt")).unwrap();
    fs::write(p.join("keep.md"), "keep\n").unwrap();
    git(p, &["add", "-A"]);
    git(p, &["commit", "-m", "target"]);
    let mut layers = Vec::new();
    let mut original_tips = Vec::new();
    for args in [
        vec![
            "apply",
            "main..feature",
            "--prefix",
            "stack256",
            "--no-verify",
            "--exclude",
            "skip.txt",
        ],
        vec![
            "restack",
            "--prefix",
            "stack256",
            "--onto",
            "main",
            "--no-verify",
        ],
        vec!["undo"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_diffslice"))
            .current_dir(p)
            .arg("--json")
            .args(&args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?} {} {}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        if args[0] == "apply" {
            let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            for l in result["emit"]["layers"].as_array().unwrap() {
                let branch = l["branch"].as_str().unwrap();
                original_tips.push(git(p, &["rev-parse", branch]));
                layers.push(branch.to_string());
            }
            let tip = layers.last().unwrap();
            assert_eq!(paths(p, tip), ["keep.md", "old name.md"]);
            assert_eq!(
                git(p, &["rev-parse", &format!("{tip}^{{tree}}")]),
                result["range"]["target_tree"].as_str().unwrap()
            );
            git(p, &["checkout", "main"]);
            fs::write(p.join("upstream.md"), "new upstream\n").unwrap();
            git(p, &["add", "upstream.md"]);
            git(p, &["commit", "-m", "advance main"]);
            git(p, &["checkout", "feature"]);
        } else if args[0] == "restack" {
            let tip = layers.last().unwrap();
            assert_eq!(paths(p, tip), ["keep.md", "old name.md", "upstream.md"]);
            assert_eq!(
                git(p, &["merge-base", "main", tip]),
                git(p, &["rev-parse", "main"])
            );
        }
    }
    assert!(!layers.is_empty());
    for (branch, expected) in layers.iter().zip(original_tips) {
        assert_eq!(git(p, &["rev-parse", branch]), expected);
    }
}
