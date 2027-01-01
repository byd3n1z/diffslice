//! DS-18 through DS-20. These repositories have no remote and use real Git
//! objects for exercising merges, provenance and layer membership.
use serde_json::Value;
use std::{fs, path::Path, process::Command};
use tempfile::TempDir;

fn git(root: &Path, args: &[&str]) -> String {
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

fn ds(root: &Path, args: &[&str], pass: bool) -> Value {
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

fn fixture() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    git(root, &["init", "-b", "main"]);
    for (key, value) in [
        ("user.name", "Old Author"),
        ("user.email", "old@example.invalid"),
        ("commit.gpgsign", "false"),
        ("core.autocrlf", "false"),
    ] {
        git(root, &["config", key, value]);
    }
    fs::write(root.join("README.md"), "base\n").unwrap();
    commit(root, "base");
    git(root, &["checkout", "-b", "demo/one"]);
    fs::write(
        root.join("utils.ts"),
        "export const first = 1;\n// left\n// middle\n// right\n",
    )
    .unwrap();
    commit(
        root,
        "first definition\n\nSigned-off-by: Old Author <old@example.invalid>",
    );
    git(root, &["checkout", "-b", "demo/two"]);
    fs::write(
        root.join("utils.ts"),
        "export const first = 1;\n// left\n// middle\n// right\nexport const second = 2;\n",
    )
    .unwrap();
    commit(root, "second definition");
    git(root, &["checkout", "-b", "demo/three"]);
    fs::write(root.join("README.md"), "updated\n").unwrap();
    commit(root, "document");
    git(root, &["checkout", "--detach", "HEAD"]);
    git(root, &["config", "user.name", "New Committer"]);
    git(root, &["config", "user.email", "new@example.invalid"]);
    tmp
}

fn refs(root: &Path) -> String {
    git(root, &["for-each-ref", "--format=%(refname) %(objectname)"])
}

const LAYERS: [&str; 3] = ["demo/one", "demo/two", "demo/three"];

#[test]
fn two_review_hunks_in_one_file_are_projected_onto_their_own_layers() {
    let tmp = fixture();
    let root = tmp.path();
    let first = git(root, &["show", "-s", "--format=%an %ae %ai %B", LAYERS[0]]);
    let fix = "export const first = 10;\n// left\n// middle\n// right\nexport const second = 20;\n";
    fs::write(root.join("utils.ts"), fix).unwrap();
    git(root, &["add", "utils.ts"]);
    fs::write(root.join("README.md"), "not staged\n").unwrap();
    let index = git(root, &["write-tree"]);
    let before = refs(root);
    let mut args = vec!["absorb", "--staged", "--no-verify"];
    args.extend(LAYERS);
    args.push("--dry-run");
    let preview = ds(root, &args, true);
    assert_eq!(refs(root), before);
    assert_eq!(preview["assignments"][0]["target_layer_index"], 1);
    assert_eq!(preview["assignments"][1]["target_layer_index"], 2);
    args.pop();
    let done = ds(root, &args, true);
    assert_eq!(done["lossless_verified"], true);
    assert_eq!(
        git(root, &["show", "demo/one:utils.ts"]),
        "export const first = 10;\n// left\n// middle\n// right"
    );
    assert_eq!(git(root, &["show", "demo/two:utils.ts"]), fix.trim());
    assert_eq!(git(root, &["rev-parse", "demo/three^{tree}"]), index);
    assert_eq!(
        git(root, &["show", "-s", "--format=%an %ae %ai %B", LAYERS[0]]),
        first
    );
    assert_eq!(git(root, &["write-tree"]), index);
    assert_eq!(
        fs::read_to_string(root.join("README.md")).unwrap(),
        "not staged\n"
    );
}

#[test]
fn r04_only_one_tip_changes_restack_still_sees_three_layers() {
    let tmp = fixture();
    let root = tmp.path();
    fs::write(root.join("README.md"), "review\n").unwrap();
    let mut args = vec!["absorb", "--no-verify"];
    args.extend(LAYERS);
    let out = ds(root, &args, true);
    assert_eq!(out["assignments"][0]["target_layer_index"], 3);
    assert_eq!(
        out["layers"][0]["old_commit"],
        out["layers"][0]["new_commit"]
    );
    let status = ds(
        root,
        &["restack", "--prefix", "demo", "--no-verify", "--dry-run"],
        true,
    );
    assert_eq!(status["layers"].as_array().unwrap().len(), 3);
}

#[test]
fn r14_unrelated_head_never_writes_and_bad_layer_order_is_rejected() {
    let tmp = fixture();
    let root = tmp.path();
    git(root, &["checkout", "main"]);
    fs::write(root.join("README.md"), "local\n").unwrap();
    let original = refs(root);
    let mut args = vec!["absorb", "--no-verify"];
    args.extend(LAYERS);
    let err = ds(root, &args, false);
    assert!(err.to_string().contains("HEAD"));
    for layers in [
        ["demo/two", "demo/one"],
        ["demo/one", "demo/one"],
        ["demo/one", "demo/three"],
    ] {
        ds(
            root,
            &["restack", "--no-verify", layers[0], layers[1]],
            false,
        );
    }
    assert_eq!(refs(root), original);
}

#[test]
fn explicit_hunk_selection_required_on_insertion_or_unknown_path() {
    let tmp = fixture();
    let root = tmp.path();
    fs::write(root.join("new.txt"), "new\n").unwrap();
    let original = refs(root);
    let mut args = vec!["absorb", "--no-verify"];
    args.extend(LAYERS);
    let err = ds(root, &args, false);
    assert!(err.to_string().contains("--assign"));
    assert_eq!(refs(root), original);
    args.extend(["--assign", "new.txt#1=3"]);
    let out = ds(root, &args, true);
    assert_eq!(out["lossless_verified"], true);
    assert_eq!(git(root, &["show", "demo/three:new.txt"]), "new");
}
#[test]
fn amended_lower_layer_replays_the_complete_registered_chain() {
    let tmp = fixture();
    let root = tmp.path();
    let mut args = vec!["stack", "adopt", "--prefix", "demo"];
    args.extend(LAYERS);
    ds(root, &args, true);
    let old_tip = git(root, &["rev-parse", LAYERS[2]]);
    git(root, &["checkout", LAYERS[0]]);
    fs::write(root.join("amend.txt"), "lower edit\n").unwrap();
    git(root, &["add", "amend.txt"]);
    git(root, &["commit", "--amend", "--no-edit"]);
    git(root, &["checkout", "--detach", &old_tip]);
    let out = ds(root, &["restack", "--prefix", "demo", "--no-verify"], true);
    assert_eq!(out["baseline_commit"], old_tip);
    assert_eq!(out["layers"][0]["status"], "amended");
    assert_eq!(out["layers"][1]["status"], "rebased");
    for pair in LAYERS.windows(2) {
        assert_eq!(
            git(root, &["rev-parse", pair[0]]),
            git(root, &["rev-parse", &format!("{}^", pair[1])])
        );
    }
    assert_eq!(git(root, &["show", "demo/three:amend.txt"]), "lower edit");
    assert_eq!(git(root, &["rev-parse", "HEAD"]), old_tip);
}

#[test]
fn repeated_edit_to_same_line_requires_owner_decision() {
    let tmp = fixture();
    let root = tmp.path();
    git(root, &["checkout", "-b", "demo/four"]);
    let original = fs::read_to_string(root.join("utils.ts")).unwrap();
    fs::write(root.join("utils.ts"), original.replace("= 1;", "= 11;")).unwrap();
    commit(root, "override first");
    git(root, &["checkout", "--detach", "HEAD"]);
    fs::write(root.join("utils.ts"), original.replace("= 1;", "= 111;")).unwrap();
    let mut args = vec!["absorb", "--no-verify"];
    args.extend(LAYERS);
    args.push("demo/four");
    let before = refs(root);
    let err = ds(root, &args, false);
    assert!(err.to_string().contains("utils.ts#1"));
    assert_eq!(refs(root), before);
    args.extend(["--assign", "utils.ts#1=4"]);
    let out = ds(root, &args, true);
    assert_eq!(out["assignments"][0]["target_layer_index"], 4);
    assert!(git(root, &["show", "demo/four:utils.ts"]).contains("first = 111;"));
}
