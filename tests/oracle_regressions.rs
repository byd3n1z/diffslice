//! Real repositories and real processes for diagnostics, isolation and cache regressions.
use serde_json::Value;
use std::{fs, path::Path, process::Command};
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn init() -> TempDir {
    let t = TempDir::new().unwrap();
    for args in [
        &["init", "-b", "main"],
        &["config", "user.name", "Oracle Tests"],
        &["config", "user.email", "oracle@example.invalid"],
        &["config", "core.autocrlf", "false"],
    ] {
        git(t.path(), args);
    }
    fs::create_dir(t.path().join("src")).unwrap();
    fs::write(t.path().join("src/lib.rs"), "pub fn foo() {}\n").unwrap();
    fs::write(
        t.path().join("Cargo.toml"),
        "[package]\nname=\"docs_test\"\nversion=\"0.1.0\"\nedition=\"2021\"\n",
    )
    .unwrap();
    git(t.path(), &["add", "-A"]);
    git(t.path(), &["commit", "-m", "base"]);
    git(t.path(), &["checkout", "-b", "feature"]);
    fs::write(
        t.path().join("src/lib.rs"),
        "pub const DOC:&str=include_str!(\"../README.md\");\n",
    )
    .unwrap();
    fs::write(t.path().join("README.md"), "Important docs\n").unwrap();
    git(t.path(), &["add", "-A"]);
    git(t.path(), &["commit", "-m", "embed docs"]);
    t
}

fn plan(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_diffslice"))
        .current_dir(dir)
        .env("CARGO_NET_OFFLINE", "true")
        .args(["--json", "plan", "main..HEAD", "--max-loc", "1"])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn r02_every_verified_tree_includes_compile_time_inputs() {
    let t = init();
    let root = t.path();
    let mut reference = None;
    for mode in ["on", "off"] {
        let out = plan(root, &["--cache", mode]);
        assert!(
            out.status.success(),
            "{} {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        let report = &v["report"];
        let slices = report["slices"].as_array().unwrap();
        let evidence = report["evidence"].as_array().unwrap();
        assert!(!slices.is_empty());
        assert_eq!(slices.len(), evidence.len());
        for (slice, proof) in slices.iter().zip(evidence) {
            assert_eq!(proof["result"], "clean");
            assert_eq!(proof["tree_sha"], slice["tree_sha"]);
            assert_eq!(slice["verified"], true);
            let tree = slice["tree_sha"].as_str().unwrap();
            if git(root, &["show", &format!("{tree}:src/lib.rs")]).contains("include_str!") {
                assert_eq!(
                    git(root, &["show", &format!("{tree}:README.md")]),
                    "Important docs"
                );
            }
        }
        assert_eq!(report["oracle_cache_hits"], 0);
        if let Some(previous) = reference.replace(slices.clone()) {
            assert_eq!(previous, *slices);
        }
        assert_eq!(
            git(root, &["worktree", "list", "--porcelain"])
                .matches("worktree ")
                .count(),
            1
        );
    }
}

#[test]
fn r13_opaque_error_hides_command_and_stderr() {
    let t = init();
    let out = plan(
        t.path(),
        &[
            "--verify-cmd",
            "echo DIFFSLICE_PRIVATE_MARKER 1>&2 && exit 7",
        ],
    );
    assert_eq!(out.status.code(), Some(2));
    let data = format!(
        "{} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!data.contains("DIFFSLICE_PRIVATE_MARKER"), "{data}");
    assert!(data.contains("custom"), "{data}");
}

#[test]
fn oracles_do_not_share_tracked_or_generated_writes() {
    let t = init();
    fs::write(t.path().join(".diffslice.toml"),r#"[[oracles]]
name = "a"
cmd = "node -e \"const f=require('fs');if(f.existsSync('scratch')||!f.existsSync('README.md'))process.exit(7);f.writeFileSync('scratch','a');f.unlinkSync('README.md')\""

[[oracles]]
name = "b"
cmd = "node -e \"const f=require('fs');if(f.existsSync('scratch')||!f.existsSync('README.md'))process.exit(7);f.writeFileSync('scratch','b');f.unlinkSync('README.md')\""
"#).unwrap();
    for jobs in ["1", "4"] {
        let out = plan(t.path(), &["--jobs", jobs]);
        assert!(
            out.status.success(),
            "{} {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["report"]["oracles_used"].as_array().unwrap().len(), 2);
        assert!(!t.path().join("scratch").exists());
        assert!(t.path().join("README.md").exists());
    }
}

#[test]
fn temporary_language_in_an_intermediate_commit_is_selected() {
    use diffslice::config::{ConfiguredOracle, RuntimeConfig};
    use diffslice::git::GitRepo;
    use diffslice::oracle::select_stack_oracles;
    let t = init();
    let root = t.path();
    let base = git(root, &["rev-parse", "HEAD"]);
    fs::write(root.join("temporary.py"), "print('temporary')\n").unwrap();
    git(root, &["add", "temporary.py"]);
    git(root, &["commit", "-m", "temporary"]);
    let first = git(root, &["rev-parse", "HEAD"]);
    git(root, &["rm", "temporary.py"]);
    git(root, &["commit", "-m", "gone"]);
    let second = git(root, &["rev-parse", "HEAD"]);
    let cfg = RuntimeConfig {
        oracles: vec![ConfiguredOracle {
            name: "Python-layer".into(),
            cmd: "exit 0".into(),
            cwd: None,
            languages: Some(vec!["py".into()]),
            path_prefixes: None,
        }],
        ..Default::default()
    };
    let repo = GitRepo::discover(root).unwrap();
    let (oracles, _) = select_stack_oracles(&repo, &base, &[first, second], &cfg).unwrap();
    assert_eq!(oracles.len(), 1);
    assert_eq!(oracles[0].name(), "Python-layer");
}
