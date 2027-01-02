use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;

fn git(root: &Path, args: &[&str]) {
    let result = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn run(root: &Path, args: &[&str], code: i32) -> String {
    let result = Command::new(env!("CARGO_BIN_EXE_diffslice"))
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert_eq!(
        result.status.code(),
        Some(code),
        "{args:?}: {} {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap()
}

fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-b", "main"]);
    git(root, &["config", "user.name", "Fixture"]);
    git(root, &["config", "user.email", "fixture@example.invalid"]);
    git(root, &["config", "commit.gpgsign", "false"]);
    fs::write(root.join("README.md"), "base\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "base"]);
    git(root, &["checkout", "-b", "feature"]);
    fs::write(
        root.join("contract.ts"),
        "export interface Contract { key: string }\n",
    )
    .unwrap();
    fs::write(
        root.join("service.ts"),
        "import { Contract } from './contract';\nexport function fetchKey(v: Contract) { return v.key }\n",
    )
    .unwrap();
    fs::write(root.join("Özet.md"), "review\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "target"]);
    tmp
}

#[test]
fn doctor_does_not_need_a_git_repo() {
    let empty = tempfile::tempdir().unwrap();
    let output = run(empty.path(), &["--json", "doctor"], 0);
    let report: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(report["repository"], false);
    assert_eq!(report["tui"], cfg!(feature = "tui"));
    assert!(!report["recommendations"].as_array().unwrap().is_empty());
    assert!(!output.contains(empty.path().to_str().unwrap()));
}

#[test]
fn historical_reports_need_no_repository_and_never_replay_commands() {
    let tmp = fixture();
    let offline = tempfile::tempdir().unwrap();
    let out = offline.path();
    let plan = out.join("plan.json");
    run(
        tmp.path(),
        &[
            "plan",
            "main..HEAD",
            "--max-loc",
            "1",
            "--no-verify",
            "--save-plan",
            plan.to_str().unwrap(),
        ],
        0,
    );
    let mut archive: Value = serde_json::from_slice(&fs::read(&plan).unwrap()).unwrap();
    archive["report"]["notes"] = serde_json::json!(["DS_TEST_MARKER"]);
    archive["report"]["oracles_used"] = serde_json::json!(["custom: DS_TEST_MARKER"]);
    archive["report"]["slices"][0]["custom_title"] =
        serde_json::json!("Özet | <script>alert(1)</script>");
    fs::write(&plan, serde_json::to_vec(&archive).unwrap()).unwrap();
    drop(tmp);
    let html = run(
        out,
        &["report", "--from-plan", "plan.json", "--format", "html"],
        0,
    );
    assert!(html.contains("&lt;script&gt;") && html.contains("Özet.md"));
    assert!(html.contains("Slice 1") && html.contains("fetchKey"));
    assert!(!html.contains("<script>") && !html.contains("DS_TEST_MARKER"));
    let md = run(out, &["report", "--from-plan", "plan.json"], 0);
    assert!(md.contains("Saved snapshot") && md.contains("&#124;"));
    assert!(md.contains("STATIC") && !md.contains("DS_TEST_MARKER"));
    let json = run(
        out,
        &[
            "--json",
            "explain",
            "--from-plan",
            "plan.json",
            "--slice",
            "2",
        ],
        0,
    );
    let v: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["verification_source"], "historical");
    assert_eq!(v["slices"].as_array().unwrap().len(), 1);
    assert_eq!(v["slices"][0]["index"], 2);
    assert!(
        v["slices"][0]["rationale"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r.as_str().unwrap().contains("Size budget"))
    );
    let graph = run(
        out,
        &["explain", "--from-plan", "plan.json", "--format", "mermaid"],
        0,
    );
    assert!(graph.contains("slice_1") && graph.contains("slice_2") && graph.contains("import"));
    run(
        out,
        &["explain", "--from-plan", "plan.json", "--slice", "20"],
        4,
    );
    archive["report"]["slices"]
        .as_array_mut()
        .unwrap()
        .reverse();
    fs::write(&plan, serde_json::to_vec(&archive).unwrap()).unwrap();
    run(out, &["report", "--from-plan", "plan.json"], 4);
}

#[test]
fn check_applies_fresh_policy_and_distinguishes_docs() {
    let tmp = fixture();
    let root = tmp.path();
    let policy = root.join(".diffslice.toml");
    let args = ["--json", "check", "main..HEAD", "--no-verify"];
    fs::write(&policy, "[policy]\nstatic_code = 'warn'\nmax_loc = 1\n").unwrap();
    let result = run(root, &args, 0);
    let report: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(report["passed"], true);
    assert!(result.contains("static_code"));
    fs::write(
        &policy,
        "[policy]\nstatic_code = 'warn'\nrequired_oracles = ['must-run']\n",
    )
    .unwrap();
    let result = run(root, &args, 2);
    assert!(result.contains("required_oracles") && result.contains("must-run"));
    fs::write(
        &policy,
        "[policy]\nstatic_code = 'warn'\nrequired_oracles = ['must-run']\nmissing_oracle = 'off'\n",
    )
    .unwrap();
    run(root, &args, 4);
    fs::write(&policy, "[policy]\nrequired_oracles = ['must-run']\n").unwrap();
    fs::write(root.join("Özet.md"), "more\n").unwrap();
    git(root, &["add", "Özet.md"]);
    git(root, &["commit", "-m", "docs"]);
    let result = run(root, &["--json", "check", "HEAD~1..HEAD", "--no-verify"], 0);
    assert!(!result.contains("required_oracles"));
    fs::write(&policy, "[policy]\nunknown_rule = 'fail'\n").unwrap();
    run(root, &args, 4);
}

#[test]
fn owner_limit_is_explained_and_enforced() {
    let tmp = fixture();
    let root = tmp.path();
    fs::create_dir(root.join(".github")).unwrap();
    fs::write(
        root.join(".github/CODEOWNERS"),
        "/contract.ts @api\n/service.ts @service\n",
    )
    .unwrap();
    git(root, &["add", ".github/CODEOWNERS"]);
    git(root, &["commit", "-m", "two teams"]);
    fs::write(
        root.join(".diffslice.toml"),
        "[policy]\nstatic_code = 'off'\nmixed_owners = 'fail'\n",
    )
    .unwrap();
    let common = [
        "main..HEAD",
        "--respect-codeowners",
        "--max-slices",
        "1",
        "--no-verify",
    ];
    let args = [&["plan"][..], &common, &["--save-plan", "owners.json"]].concat();
    run(root, &args, 0);
    let text = run(root, &["explain", "--from-plan", "owners.json"], 0);
    assert!(
        text.contains("slice limit") && text.contains("2 ownership groups"),
        "{text}"
    );
    let result = run(root, &[&["--json", "check"][..], &common].concat(), 2);
    assert!(result.contains("mixed_owners"), "{result}");
}

#[test]
fn pr_summary_contains_no_shell_command() {
    let tmp = fixture();
    let result = run(
        tmp.path(),
        &[
            "plan",
            "main..HEAD",
            "--format",
            "github-comment",
            "--verify-cmd",
            "git -c diffslice.test=DS_TEST_MARKER --version",
        ],
        0,
    );
    assert!(result.contains("<!-- diffslice-plan -->"));
    assert!(result.contains("--from-plan plan.json --dry-run"));
    assert!(!result.contains("DS_TEST_MARKER") && !result.contains("diffslice.test"));
}

#[test]
fn demo_is_isolated_and_never_overwrites_reports() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let args = ["--json", "demo", "--html", "demo.html"];
    let result: Value = serde_json::from_str(&run(dir, &args, 0)).unwrap();
    assert_eq!(result["verification"], "static");
    assert_eq!(result["lossless_verified"], true);
    let path = dir.join("demo.html");
    let html = fs::read_to_string(&path).unwrap();
    assert!(html.contains("Dependency map") && html.contains("<meter") && html.contains(" Needs "));
    assert!(!html.contains("<script"));
    fs::write(&path, "previous").unwrap();
    run(dir, &args, 4);
    assert_eq!(fs::read_to_string(path).unwrap(), "previous");
    assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
}

#[test]
fn init_and_recovery_do_not_replace_local_changes() {
    let tmp = fixture();
    let root = tmp.path();
    let config = root.join(".diffslice.toml");
    run(root, &["init", "--dry-run"], 0);
    assert!(!config.exists());
    run(root, &["init", "--yes", "--max-loc", "0"], 2);
    run(
        root,
        &["init", "--yes", "--strategy", "review", "--max-loc", "97"],
        0,
    );
    let content = fs::read_to_string(&config).unwrap();
    let parsed: diffslice::config::RepoConfig = toml::from_str(&content).unwrap();
    assert_eq!(parsed.max_loc, Some(97));
    assert_eq!(parsed.strategy, diffslice::config::Strategy::Review);
    run(root, &["init", "--yes"], 4);
    assert_eq!(fs::read_to_string(&config).unwrap(), content);
    git(root, &["checkout", "--detach", "HEAD"]);
    fs::write(&config, "malformed = [").unwrap();
    let view: Value = serde_json::from_str(&run(root, &["--json", "recover"], 0)).unwrap();
    assert_eq!(view["dirty"], true);
    assert_eq!(view["detached"], true);
    assert!(view["last_operation"].is_null());
    assert_eq!(fs::read_to_string(config).unwrap(), "malformed = [");
}

#[test]
fn offline_dashboard_follows_the_recorded_branch_order() {
    let tmp = fixture();
    let root = tmp.path();
    run(
        root,
        &[
            "apply",
            "main..HEAD",
            "--no-verify",
            "--prefix",
            "review",
            "--max-loc",
            "1",
        ],
        0,
    );
    let view: Value = serde_json::from_str(&run(
        root,
        &[
            "--json",
            "stack",
            "dashboard",
            "--prefix",
            "review",
            "--base",
            "main",
        ],
        0,
    ))
    .unwrap();
    assert_eq!(view["rows"][0]["base"], "main");
    assert!(view["rows"][0]["pull_request"].is_null());
    for pair in view["rows"].as_array().unwrap().windows(2) {
        assert_eq!(pair[1]["base"], pair[0]["layer"]["branch"]);
    }
    run(
        root,
        &[
            "stack",
            "dashboard",
            "--prefix",
            "review",
            "--github",
            "--invalid",
        ],
        2,
    );
    run(
        root,
        &[
            "stack",
            "dashboard",
            "--prefix",
            "review",
            "--github",
            "bad/owner/path",
        ],
        4,
    );
    run(root, &["recover"], 0);
    run(root, &["undo", "--dry-run"], 0);
}

#[test]
fn quickstart_replay_keeps_all_four_sources_distinct() {
    use std::collections::BTreeSet;
    let tmp = fixture();
    let root = tmp.path();
    fs::write(root.join("service.ts"), "export const value = 1;\n").unwrap();
    git(root, &["add", "service.ts"]);
    fs::write(root.join("service.ts"), "export const value = 2;\n").unwrap();
    fs::write(root.join("local.md"), "untracked\n").unwrap();
    let index = fs::read(root.join(".git/index")).unwrap();
    let out = tempfile::tempdir().unwrap();
    let mut targets = BTreeSet::new();
    for (n, source) in [
        &["main..HEAD"][..],
        &["--staged"],
        &["--uncommitted"],
        &["--uncommitted", "--no-untracked"],
    ]
    .iter()
    .enumerate()
    {
        let plan = out.path().join(format!("plan-{n}.json"));
        let path = plan.to_str().unwrap();
        let mut args = vec!["plan"];
        args.extend_from_slice(source);
        args.extend(["--strategy", "review", "--no-verify", "--save-plan", path]);
        run(root, &args, 0);
        let saved: Value = serde_json::from_slice(&fs::read(&plan).unwrap()).unwrap();
        let output = run(
            root,
            &[
                "--json",
                "apply",
                "--from-plan",
                path,
                "--dry-run",
                "--no-verify",
            ],
            0,
        );
        let preview: Value = serde_json::from_str(&output).unwrap();
        let target = &saved["range"]["target_tree"];
        assert!(
            targets.insert(target.as_str().unwrap().to_owned()),
            "{source:?}"
        );
        let layers = preview["report"]["slices"].as_array().unwrap();
        assert_eq!(&layers.last().unwrap()["tree_sha"], target);
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
        assert_eq!(
            fs::read_to_string(root.join("service.ts")).unwrap(),
            "export const value = 2;\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("local.md")).unwrap(),
            "untracked\n"
        );
    }
}
