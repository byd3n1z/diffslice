//! Disposable Git fixture and independent state snapshots. Never touches a remote.
use serde_json::Value;
use std::{fs, path::Path, process::Command};
use tempfile::TempDir;

pub fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
}

pub fn ds(root: &Path, args: &[&str], pass: bool) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_diffslice"))
        .current_dir(root)
        .arg("--json")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(
        out.status.success(),
        pass,
        "{args:?}: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn commit(root: &Path, msg: &str) {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", msg]);
}

pub fn small_repo() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    git(root, &["init", "-b", "main"]);
    for (key, value) in [
        ("user.name", "Local Test"),
        ("user.email", "test@example.invalid"),
        ("commit.gpgsign", "false"),
        ("core.autocrlf", "false"),
    ] {
        git(root, &["config", key, value]);
    }
    fs::write(root.join("README.md"), "base\n").unwrap();
    commit(root, "base");
    git(root, &["checkout", "-b", "demo/one"]);
    for (name, source) in [
        ("alpha.ts", "export const a = 1;\n"),
        ("beta.ts", "export const b = 2;\n"),
        (
            "sum.ts",
            "import {a} from './alpha';\nimport {b} from './beta';\nexport const sum = a + b;\n",
        ),
        ("README.md", "docs\n"),
    ] {
        fs::write(root.join(name), source).unwrap();
    }
    commit(root, "add sum");
    git(root, &["checkout", "--detach", "HEAD"]);
    tmp
}

pub fn snapshot(root: &Path) -> (String, Vec<u8>, String) {
    (
        git(root, &["for-each-ref", "--format=%(refname) %(objectname)"]),
        fs::read(root.join(".git/index")).unwrap(),
        git(root, &["rev-parse", "HEAD"]),
    )
}
