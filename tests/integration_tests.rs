use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;
use tempfile::TempDir;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_diffslice")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git command should run");
    assert!(
        out.status.success(),
        "git {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_repo() -> TempDir {
    let dir = TempDir::new().expect("temp dir");
    git(dir.path(), &["init", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "Test User"]);
    git(dir.path(), &["config", "user.email", "test@example.com"]);
    // Disable autocrlf so exact CRLF roundtrip tests are deterministic across OSes.
    git(dir.path(), &["config", "core.autocrlf", "false"]);
    dir
}

fn write_file(root: &Path, rel: &str, content: &[u8]) {
    let abs = root.join(rel);
    if let Some(parent) = abs.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(&abs, content).expect("write file");
}

fn run_diffslice(repo: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(bin())
        .arg("--repo")
        .arg(repo)
        .args(args)
        .output()
        .expect("diffslice binary should execute");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[test]
fn typescript_layered_mega_pr_splits_and_proves_lossless_tree() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(
        root,
        "tsconfig.json",
        br#"{
  "compilerOptions": {
    "baseUrl": ".",
    "paths": { "@app/*": ["src/*"] }
  }
}
"#,
    );
    write_file(
        root,
        "package.json",
        b"{\"name\":\"demo\",\"version\":\"1.0.0\"}\n",
    );
    write_file(root, "src/index.ts", b"export const version = 1;\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "init"]);

    git(root, &["checkout", "-b", "feat/billing"]);
    write_file(
        root,
        "package.json",
        b"{\"name\":\"demo\",\"version\":\"1.1.0\",\"dependencies\":{\"decimal\":\"1.0.0\"}}\n",
    );
    write_file(
        root,
        "src/types/billing.ts",
        b"export interface Invoice {\n  id: string;\n  subtotal: number;\n}\n\nexport interface BillingResult {\n  total: number;\n}\n",
    );
    write_file(
        root,
        "src/billing/calculator.ts",
        b"import { Invoice, BillingResult } from \"@app/types/billing\";\n\nexport function computeTotal(inv: Invoice): BillingResult {\n  return { total: inv.subtotal * 1.2 };\n}\n",
    );
    write_file(
        root,
        "src/api/routes.ts",
        b"import { computeTotal } from \"../billing/calculator.js\";\nimport { Invoice } from \"@app/types/billing\";\n\nexport function handleBilling(inv: Invoice) {\n  return computeTotal(inv);\n}\n",
    );
    write_file(
        root,
        "src/billing/calculator.test.ts",
        b"import { computeTotal } from \"./calculator\";\n\nexport const ok = computeTotal({ id: \"1\", subtotal: 10 }).total === 12;\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "mega AI billing feature"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "80",
            "--emit",
            "git-stack",
            "--prefix",
            "slice/billing",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");

    let v: Value = serde_json::from_str(&stdout).expect("valid json");
    assert_eq!(v["report"]["lossless_verified"], true);
    let slices = v["report"]["slices"].as_array().expect("slices array");
    assert!(
        slices.len() >= 4,
        "expected >=4 layered slices, got {}: {stdout}",
        slices.len()
    );

    // Find slice index for each file and assert strict topological dependency order.
    let slice_of = |target: &str| -> usize {
        slices
            .iter()
            .position(|s| {
                s["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f.as_str() == Some(target))
            })
            .unwrap_or_else(|| panic!("missing file {target} in slices"))
    };

    assert!(slice_of("package.json") <= slice_of("src/types/billing.ts"));
    assert!(slice_of("src/types/billing.ts") <= slice_of("src/billing/calculator.ts"));
    assert!(slice_of("src/billing/calculator.ts") <= slice_of("src/api/routes.ts"));
    assert!(slice_of("src/billing/calculator.ts") <= slice_of("src/billing/calculator.test.ts"));

    // Verify Git tree SHA of the last emitted branch matches HEAD^{tree} identically.
    let layers = v["emit"]["layers"].as_array().expect("emitted layers");
    let top_branch = layers.last().unwrap()["branch"].as_str().unwrap();
    let expected_tree = git(root, &["rev-parse", "HEAD^{tree}"]);
    let actual_tree = git(root, &["rev-parse", &format!("{top_branch}^{{tree}}")]);
    assert_eq!(actual_tree, expected_tree);
}

#[test]
fn python_relative_imports_and_delete_order() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "app/__init__.py", b"");
    write_file(root, "app/legacy.py", b"def old_fn():\n    return 1\n");
    write_file(
        root,
        "app/service.py",
        b"from .legacy import old_fn\n\ndef run():\n    return old_fn()\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/py-refactor"]);
    write_file(
        root,
        "app/models.py",
        b"class Invoice:\n    total: int = 10\n",
    );
    write_file(
        root,
        "app/billing.py",
        b"from .models import Invoice\n\ndef calc():\n    return Invoice().total\n",
    );
    write_file(
        root,
        "app/service.py",
        b"from .billing import calc\n\ndef run():\n    return calc()\n",
    );
    fs::remove_file(root.join("app/legacy.py")).unwrap();
    write_file(
        root,
        "tests/test_billing.py",
        b"from app.billing import calc\n\ndef test_calc():\n    assert calc() == 10\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "refactor legacy to billing"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "plan",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "20",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    let slices = v["report"]["slices"].as_array().unwrap();
    let slice_of = |target: &str| -> usize {
        slices
            .iter()
            .position(|s| {
                s["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f.as_str() == Some(target))
            })
            .unwrap()
    };

    assert!(slice_of("app/models.py") <= slice_of("app/billing.py"));
    assert!(slice_of("app/billing.py") <= slice_of("app/service.py"));
    // Removing reference in service.py must precede or coincide with deleting legacy.py!
    assert!(slice_of("app/service.py") <= slice_of("app/legacy.py"));
    assert!(slice_of("app/billing.py") <= slice_of("tests/test_billing.py"));
    assert_eq!(v["report"]["lossless_verified"], true);
}

#[test]
fn compiler_oracle_convergence_fixes_hidden_dependency_and_verify_passes() {
    let tmp = init_repo();
    let root = tmp.path();

    // A real Node.js verifier that checks `alpha.txt` requires `zeta.txt` to exist.
    // Because there are NO static imports between `.txt` files, static partitioning puts
    // `alpha.txt` in an earlier slice than `zeta.txt`, forcing the oracle convergence loop
    // to catch and repair the broken intermediate slice!
    write_file(
        root,
        "verify.mjs",
        br#"import fs from "node:fs";
if (fs.existsSync("src/alpha.txt") && !fs.existsSync("src/zeta.txt")) {
  console.error("src/alpha.txt:1:1: error: cannot find 'zeta'");
  process.exit(1);
}
process.exit(0);
"#,
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/hidden-dep"]);
    write_file(
        root,
        "src/alpha.txt",
        b"consumer depending on hidden zeta\n",
    );
    write_file(root, "src/beta.txt", b"independent core module\n");
    write_file(root, "src/zeta.txt", b"hidden provider\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add hidden dep files"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "main..HEAD",
            "--max-loc",
            "1",
            "--verify-cmd",
            "node verify.mjs",
            "--emit",
            "git-stack",
            "--prefix",
            "slice/conv",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["report"]["lossless_verified"], true);
    let events = v["report"]["events"].as_array().unwrap();
    assert!(
        !events.is_empty(),
        "expected convergence event to repair hidden dependency: {stdout}"
    );

    // Now run `diffslice verify` across all emitted branches to independently confirm every layer passes!
    let branches: Vec<String> = v["emit"]["layers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["branch"].as_str().unwrap().to_string())
        .collect();
    let mut verify_args: Vec<&str> = vec!["--json", "verify", "main"];
    for b in &branches {
        verify_args.push(b.as_str());
    }
    verify_args.push("--verify-cmd");
    verify_args.push("node verify.mjs");

    let (vcode, vout, verr) = run_diffslice(root, &verify_args);
    assert_eq!(vcode, 0, "verify failed: {verr}\n{vout}");
    let vv: Value = serde_json::from_str(&vout).unwrap();
    assert_eq!(vv["all_passed"], true);
}

#[test]
fn baseline_diagnostic_diff_mode_tolerates_preexisting_head_errors() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(
        root,
        "check_preexisting.mjs",
        br#"import fs from "node:fs";
// Always emit a pre-existing legacy error on HEAD as well as slices.
console.error("src/legacy.ts:1:1: preexisting legacy warning");
if (fs.existsSync("src/a.txt") && !fs.existsSync("src/b.txt")) {
  console.error("src/a.txt:1:1: cannot find 'b'");
}
process.exit(1);
"#,
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/preexisting"]);
    write_file(root, "src/a.txt", b"a\n");
    write_file(root, "src/b.txt", b"b\n");
    write_file(root, "docs/readme.md", b"# doc\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "changes"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "plan",
            "main..HEAD",
            "--max-loc",
            "1",
            "--verify-cmd",
            "node check_preexisting.mjs",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["report"]["baseline_preexisting_errors"], 1);
    assert_eq!(v["report"]["lossless_verified"], true);
}

#[test]
fn crlf_binary_rename_and_delete_roundtrip_is_byte_exact() {
    let tmp = init_repo();
    let root = tmp.path();

    let orig_crlf = b"export function one() {\r\n  return 1;\r\n}\r\n\r\n\r\n\r\n\r\nexport function two() {\r\n  return 2;\r\n}";
    write_file(root, "src/crlf.ts", orig_crlf);
    write_file(root, "src/old_name.ts", b"export const x = 1;\n");
    write_file(root, "src/obsolete.ts", b"export const gone = true;\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/edge-cases"]);
    let mod_crlf = b"export function one() {\r\n  return 10;\r\n}\r\n\r\n\r\n\r\n\r\nexport function two() {\r\n  return 20;\r\n}";
    write_file(root, "src/crlf.ts", mod_crlf);
    fs::remove_file(root.join("src/old_name.ts")).unwrap();
    write_file(root, "src/new_name.ts", b"export const x = 2;\n");
    fs::remove_file(root.join("src/obsolete.ts")).unwrap();
    write_file(root, "assets/logo.bin", &[0u8, 1, 2, 0, 255, 42, 0, 9]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "edge cases"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "2",
            "--emit",
            "commits",
            "--branch",
            "feat/clean-commits",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["report"]["lossless_verified"], true);

    // Byte-for-byte check of HEAD tree vs emitted branch tree!
    let expected_tree = git(root, &["rev-parse", "HEAD^{tree}"]);
    let actual_tree = git(root, &["rev-parse", "feat/clean-commits^{tree}"]);
    assert_eq!(actual_tree, expected_tree);

    // Verify exact CRLF bytes preserved without trailing newline.
    let crlf_out = Command::new("git")
        .current_dir(root)
        .args(["cat-file", "-p", "feat/clean-commits:src/crlf.ts"])
        .output()
        .unwrap();
    assert_eq!(crlf_out.stdout, mod_crlf);

    // Verify exact binary bytes preserved.
    let bin_out = Command::new("git")
        .current_dir(root)
        .args(["cat-file", "-p", "feat/clean-commits:assets/logo.bin"])
        .output()
        .unwrap();
    assert_eq!(bin_out.stdout, vec![0u8, 1, 2, 0, 255, 42, 0, 9]);
}

#[test]
fn uncommitted_dirty_working_tree_slicing_leaves_index_untouched() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "src/base.ts", b"export const a = 1;\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "init"]);

    // Modify a tracked file and add an untracked file without staging/committing.
    write_file(root, "src/base.ts", b"export const a = 2;\n");
    write_file(
        root,
        "src/new_feature.ts",
        b"import { a } from \"./base\";\nexport const b = a + 1;\n",
    );

    let status_before = git(root, &["status", "--porcelain"]);
    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "--uncommitted",
            "--no-verify",
            "--max-loc",
            "2",
            "--emit",
            "git-stack",
            "--prefix",
            "slice/wip",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["range"]["is_uncommitted"], true);
    assert_eq!(v["report"]["lossless_verified"], true);

    // User's real working tree & index must remain untouched!
    let status_after = git(root, &["status", "--porcelain"]);
    assert_eq!(status_before, status_after);
}

#[test]
fn scratch_worktree_link_cleanup_preserves_root_node_modules() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "src/a.txt", b"base\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    // Untracked node_modules directory in repo root.
    write_file(
        root,
        "node_modules/sentinel/index.js",
        b"module.exports = 42;\n",
    );
    write_file(root, ".gitignore", b"node_modules/\n");
    git(root, &["add", ".gitignore"]);
    git(root, &["commit", "-m", "ignore node_modules"]);

    git(root, &["checkout", "-b", "feat/nm"]);
    write_file(root, "src/a.txt", b"mod a\n");
    write_file(root, "src/b.txt", b"new b\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "two files"]);

    let (code, _stdout, stderr) = run_diffslice(
        root,
        &[
            "plan",
            "main..HEAD",
            "--max-loc",
            "1",
            "--verify-cmd",
            "node -e \"const fs=require('fs'); if(!fs.existsSync('node_modules/sentinel/index.js')) process.exit(1)\"",
        ],
    );
    assert_eq!(
        code, 0,
        "oracle should see linked node_modules; stderr: {stderr}"
    );

    // Scratch worktree must be removed AND root node_modules must remain intact!
    assert!(!root.join(".git/diffslice/worktree").exists());
    assert_eq!(
        fs::read_to_string(root.join("node_modules/sentinel/index.js")).unwrap(),
        "module.exports = 42;\n"
    );
}

#[test]
fn init_skill_and_gh_stack_fork_warning() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "src/a.ts", b"export const a = 1;\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "init"]);
    git(
        root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/user/demo.git",
        ],
    );
    git(
        root,
        &[
            "remote",
            "add",
            "upstream",
            "https://github.com/org/demo.git",
        ],
    );

    git(root, &["checkout", "-b", "feat/fork"]);
    write_file(root, "src/b.ts", b"export const b = 2;\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add b"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "main..HEAD",
            "--no-verify",
            "--emit",
            "gh-stack",
            "--dry-run",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["emit"]["dry_run"], true);
    let warnings = v["emit"]["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("gh-stack#46")),
        "expected cross-fork warning: {stdout}"
    );

    let (scode, _sout, serr) = run_diffslice(root, &["init-skill", "--target", "claude,codex"]);
    assert_eq!(scode, 0, "init-skill failed: {serr}");
    assert!(root.join(".claude/skills/diffslice/SKILL.md").is_file());
    assert!(root.join(".agents/skills/diffslice/SKILL.md").is_file());
}

#[test]
fn in_file_ast_block_splitting_without_git_apply() {
    let tmp = init_repo();
    let root = tmp.path();

    let base_src = "\
export function alpha(): number {
  return 1;
}

const pad1 = 1;
const pad2 = 2;
const pad3 = 3;
const pad4 = 4;
const pad5 = 5;

export function beta(): number {
  return 2;
}
";
    let mod_src = "\
export function alpha(): number {
  return 100;
}

const pad1 = 1;
const pad2 = 2;
const pad3 = 3;
const pad4 = 4;
const pad5 = 5;

export function beta(): number {
  return 200;
}
";
    write_file(root, "src/math.ts", base_src.as_bytes());
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/split-same-file"]);
    write_file(root, "src/math.ts", mod_src.as_bytes());
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "modify two independent functions"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "2",
            "--emit",
            "git-stack",
            "--prefix",
            "slice/math",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["total_files"], 1);
    assert_eq!(v["total_units"], 2);
    assert_eq!(v["report"]["slices"].as_array().unwrap().len(), 2);
    assert_eq!(v["report"]["lossless_verified"], true);

    // Check slice 1 only updated `alpha` while keeping `beta` at 2!
    let first_branch = v["emit"]["layers"][0]["branch"].as_str().unwrap();
    let mid_src = git(root, &["show", &format!("{first_branch}:src/math.ts")]);
    assert!(mid_src.contains("return 100;"));
    assert!(mid_src.contains("return 2;"));
    assert!(!mid_src.contains("return 200;"));

    // Check final slice equals HEAD byte-for-byte.
    let second_branch = v["emit"]["layers"][1]["branch"].as_str().unwrap();
    let expected_tree = git(root, &["rev-parse", "HEAD^{tree}"]);
    let actual_tree = git(root, &["rev-parse", &format!("{second_branch}^{{tree}}")]);
    assert_eq!(actual_tree, expected_tree);
}

#[test]
fn move_1_pull_provider_preserves_slice_count() {
    let tmp = init_repo();
    let root = tmp.path();

    // Custom verifier reports structured error with missing symbol `SecretHelper`, which lives in
    // `src/z_provider.ts` (placed later alphabetically than `src/a_consumer.ts` & `src/m_other.ts`).
    write_file(
        root,
        "check_sym.mjs",
        br#"import fs from "node:fs";
if (fs.existsSync("src/a_consumer.ts") && !fs.existsSync("src/z_provider.ts")) {
  console.error("src/a_consumer.ts:1:1: cannot find 'SecretHelper'");
  process.exit(1);
}
process.exit(0);
"#,
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/pull-provider"]);
    write_file(root, "src/a_consumer.ts", b"export const a = 1;\n");
    write_file(root, "src/m_other.ts", b"export const m = 2;\n");
    write_file(
        root,
        "src/z_provider.ts",
        b"export function SecretHelper() { return 42; }\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add three files"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "plan",
            "main..HEAD",
            "--max-loc",
            "1",
            "--verify-cmd",
            "node check_sym.mjs",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["report"]["lossless_verified"], true);
    let events = v["report"]["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e["action"].as_str() == Some("pull_provider")),
        "expected pull_provider event: {stdout}"
    );
    // Should still keep 2 slices ({a_consumer, z_provider} and {m_other}) instead of collapsing to 1!
    assert_eq!(v["report"]["slices"].as_array().unwrap().len(), 2);
}

#[test]
fn branch_overwrite_guard_checked_out_protection_and_undo() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "src/a.ts", b"export const a = 1;\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "init"]);

    git(root, &["checkout", "-b", "feat/guard"]);
    write_file(root, "src/types/t.ts", b"export type T = number;\n");
    write_file(
        root,
        "src/core/c.ts",
        b"import { T } from \"../types/t\";\nexport const c: T = 1;\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add files"]);

    // 1. First apply creates branches cleanly.
    let (c1, out1, err1) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "1",
            "--prefix",
            "slice/guard",
        ],
    );
    assert_eq!(c1, 0, "stderr: {err1}");
    let v1: Value = serde_json::from_str(&out1).unwrap();
    let b1 = v1["emit"]["layers"][0]["branch"]
        .as_str()
        .unwrap()
        .to_string();

    // 2. Second apply without `--force` MUST refuse to overwrite existing branches (exit 4).
    let (c2, out2, _err2) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "1",
            "--prefix",
            "slice/guard",
        ],
    );
    assert_eq!(c2, 4, "expected collision refusal, got stdout: {out2}");
    let err_json: Value = serde_json::from_str(&out2).expect("structured JSON error");
    assert_eq!(err_json["error"]["kind"], "git");

    // 3. Passing currently checked-out branch `--branch feat/guard --force` MUST STILL refuse!
    let (c3, _out3, err3) = run_diffslice(
        root,
        &[
            "apply",
            "main..HEAD",
            "--no-verify",
            "--emit",
            "commits",
            "--branch",
            "feat/guard",
            "--force",
        ],
    );
    assert_eq!(c3, 4, "must refuse checked-out branch; stderr: {err3}");
    assert!(err3.contains("checked out"), "stderr: {err3}");

    // 4. `diffslice undo` atomically deletes the created stack branches!
    let (cu, outu, erru) = run_diffslice(root, &["--json", "undo"]);
    assert_eq!(cu, 0, "undo failed: {erru}");
    let vu: Value = serde_json::from_str(&outu).unwrap();
    assert!(
        vu["deleted_refs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r.as_str() == Some(b1.as_str()))
    );
    let check_branch = Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "--verify", &b1])
        .output()
        .unwrap();
    assert!(
        !check_branch.status.success(),
        "branch should be deleted after undo"
    );
}

#[test]
fn uncommitted_with_diverged_main_does_not_revert_teammate_commits_and_staged_works() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "src/base.ts", b"export const base = 1;\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    // Feature branch forks here.
    git(root, &["checkout", "-b", "feat/work"]);
    write_file(root, "src/feat.ts", b"export const feat = 1;\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "feat commit"]);

    // Advance `main` with a teammate's commit!
    git(root, &["checkout", "main"]);
    write_file(root, "src/teammate.ts", b"export const team = 99;\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "teammate work on main"]);

    // Back to feature branch with uncommitted edit + untracked secret file.
    git(root, &["checkout", "feat/work"]);
    write_file(root, "src/feat.ts", b"export const feat = 2;\n");
    write_file(root, ".env.secret", b"SECRET=hunter2\n");

    // `main --uncommitted --no-untracked` must use merge-base(main, HEAD), so `src/teammate.ts`
    // is NOT touched/deleted and `.env.secret` is NOT included!
    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "plan",
            "main",
            "--uncommitted",
            "--no-untracked",
            "--no-verify",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    let all_files: Vec<&str> = v["report"]["slices"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| {
            s["files"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|f| f.as_str())
        })
        .collect();
    assert!(all_files.contains(&"src/feat.ts"));
    assert!(
        !all_files.contains(&"src/teammate.ts"),
        "must NOT revert teammate.ts!"
    );
    assert!(
        !all_files.contains(&".env.secret"),
        "must NOT include untracked secret!"
    );

    // Test `--staged`: stage only `src/feat.ts`, ensure `.env.secret` is never included.
    git(root, &["add", "src/feat.ts"]);
    let (scode, sout, serr) = run_diffslice(root, &["--json", "plan", "--staged", "--no-verify"]);
    assert_eq!(scode, 0, "stderr: {serr}");
    let sv: Value = serde_json::from_str(&sout).unwrap();
    assert_eq!(sv["range"]["is_staged"], true);
    assert_eq!(sv["total_files"], 1);
}

#[test]
fn rename_plus_add_same_path_is_deterministic_and_lossless() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(
        root,
        "src/billing.ts",
        b"export function compute(x: number) {\n  return x * 2;\n}\nexport const TAG = 'v1';\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/rename-add"]);
    // Rename `src/billing.ts` -> `src/legacy_billing.ts` and add a brand-new `src/billing.ts` shim!
    fs::rename(
        root.join("src/billing.ts"),
        root.join("src/legacy_billing.ts"),
    )
    .unwrap();
    write_file(
        root,
        "src/billing.ts",
        b"export { compute, TAG } from './legacy_billing.js';\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "rename and add re-export shim"]);

    for _ in 0..5 {
        let (code, stdout, stderr) = run_diffslice(
            root,
            &[
                "--json",
                "plan",
                "main..HEAD",
                "--no-verify",
                "--max-loc",
                "2",
            ],
        );
        assert_eq!(code, 0, "rename+add must never fail; stderr: {stderr}");
        let v: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(v["report"]["lossless_verified"], true);
    }
}

#[test]
fn baseline_mode_catches_opaque_nonzero_failure_on_intermediate_slice() {
    let tmp = init_repo();
    let root = tmp.path();

    // HEAD emits 1 pre-existing structured error, while an intermediate slice with `a.txt` but no
    // `b.txt` crashes with exit 1 and ZERO structured error lines (opaque failure!).
    write_file(
        root,
        "check_opaque.mjs",
        br#"import fs from "node:fs";
if (fs.existsSync("src/a.txt") && !fs.existsSync("src/b.txt")) {
  console.error("FATAL: unexpected crash without file:line format");
  process.exit(1);
}
console.error("src/legacy.ts:1:1: preexisting legacy issue");
process.exit(1);
"#,
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/opaque"]);
    write_file(root, "src/a.txt", b"a\n");
    write_file(root, "src/b.txt", b"b\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "two files"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "plan",
            "main..HEAD",
            "--max-loc",
            "1",
            "--verify-cmd",
            "node check_opaque.mjs",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    // Because Slice 1 suffered an opaque crash, convergence MUST have coalesced {a, b} into 1 slice!
    assert_eq!(v["report"]["slices"].as_array().unwrap().len(), 1);
    assert!(!v["report"]["events"].as_array().unwrap().is_empty());
}

#[test]
fn alembic_migration_chain_orders_parent_before_child_and_before_models() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "app/__init__.py", b"");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/alembic"]);
    // Notice child filename `09f8e7_...` sorts lexicographically BEFORE parent `a1b2c3_...`!
    write_file(
        root,
        "alembic/versions/a1b2c3_add_tax_table.py",
        b"revision = 'a1b2c3'\ndown_revision = None\ndef upgrade():\n    pass\n",
    );
    write_file(
        root,
        "alembic/versions/09f8e7_add_tax_fk.py",
        b"revision = '09f8e7'\ndown_revision = 'a1b2c3'\ndef upgrade():\n    pass\n",
    );
    write_file(
        root,
        "app/models/tax.py",
        b"class TaxModel:\n    rate: float = 0.2\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add migrations and orm model"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "plan",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "4",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    let slices = v["report"]["slices"].as_array().unwrap();
    let slice_of = |target: &str| -> usize {
        slices
            .iter()
            .position(|s| {
                s["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f.as_str() == Some(target))
            })
            .unwrap()
    };

    assert!(
        slice_of("alembic/versions/a1b2c3_add_tax_table.py")
            <= slice_of("alembic/versions/09f8e7_add_tax_fk.py"),
        "parent Alembic revision must precede child revision! slices: {stdout}"
    );
    assert!(
        slice_of("alembic/versions/09f8e7_add_tax_fk.py") <= slice_of("app/models/tax.py"),
        "migrations must precede ORM models! slices: {stdout}"
    );
}

#[test]
fn go_internal_package_graph_and_cmd_layer() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "go.mod", b"module acme.dev/demo\n\ngo 1.24\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "init go module"]);

    git(root, &["checkout", "-b", "feat/go-billing"]);
    write_file(
        root,
        "internal/models/invoice.go",
        b"package models\n\ntype Invoice struct {\n\tTotal int\n}\n",
    );
    write_file(
        root,
        "internal/billing/tax.go",
        b"package billing\n\nimport (\n\tm \"acme.dev/demo/internal/models\"\n)\n\nfunc Compute(inv m.Invoice) int {\n\treturn inv.Total * 2\n}\n",
    );
    write_file(
        root,
        "cmd/api/main.go",
        b"package main\n\nimport (\n\t\"acme.dev/demo/internal/billing\"\n\t\"acme.dev/demo/internal/models\"\n)\n\nfunc main() {\n\t_ = billing.Compute(models.Invoice{Total: 10})\n}\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add go layers"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "plan",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "10",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        v["graph_edges"].as_u64().unwrap() >= 2,
        "expected Go import edges: {stdout}"
    );
    let slices = v["report"]["slices"].as_array().unwrap();
    let slice_of = |target: &str| -> usize {
        slices
            .iter()
            .position(|s| {
                s["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f.as_str() == Some(target))
            })
            .unwrap()
    };

    assert!(slice_of("internal/models/invoice.go") <= slice_of("internal/billing/tax.go"));
    assert!(slice_of("internal/billing/tax.go") <= slice_of("cmd/api/main.go"));
}

#[test]
fn plan_save_edit_and_apply_from_plan_with_custom_title_and_signoff() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "src/a.ts", b"export const a = 1;\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/plan-edit"]);
    write_file(
        root,
        "src/types/inv.ts",
        b"export interface Inv { id: string; }\n",
    );
    write_file(
        root,
        "src/core/calc.ts",
        b"import { Inv } from '../types/inv';\nexport const run = (i: Inv) => i.id;\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add inv"]);

    let plan_file = root.join(".diffslice-tmp-plan.json");
    let plan_str = plan_file.to_string_lossy().to_string();
    let (pcode, _pout, perr) = run_diffslice(
        root,
        &[
            "plan",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "1",
            "--save-plan",
            &plan_str,
        ],
    );
    assert_eq!(pcode, 0, "plan save failed: {perr}");

    // Customize the first slice's title in the saved JSON plan.
    let mut saved: Value = serde_json::from_str(&fs::read_to_string(&plan_file).unwrap()).unwrap();
    saved["report"]["slices"][0]["custom_title"] =
        Value::String("feat(types): introduce Inv contract".to_string());
    fs::write(&plan_file, serde_json::to_string_pretty(&saved).unwrap()).unwrap();

    let (acode, aout, aerr) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "--from-plan",
            &plan_str,
            "--signoff",
            "--emit",
            "git-stack",
            "--prefix",
            "slice/edited",
        ],
    );
    assert_eq!(acode, 0, "apply from-plan failed: {aerr}");
    let av: Value = serde_json::from_str(&aout).unwrap();
    let first_branch = av["emit"]["layers"][0]["branch"].as_str().unwrap();
    let msg = git(root, &["log", "-1", "--pretty=%B", first_branch]);
    assert!(
        msg.contains("feat(types): introduce Inv contract"),
        "msg: {msg}"
    );
    assert!(
        msg.contains("Signed-off-by: Test User <test@example.com>"),
        "msg: {msg}"
    );
}

#[test]
fn verify_rejects_broken_ancestry_chain() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "src/a.txt", b"base\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    // Create two independent sibling branches (NOT parent -> child!).
    git(root, &["checkout", "-b", "branch-1"]);
    write_file(root, "src/b1.txt", b"1\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "b1"]);

    git(root, &["checkout", "main"]);
    git(root, &["checkout", "-b", "branch-2"]);
    write_file(root, "src/b2.txt", b"2\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "b2"]);

    let (code, stdout, _stderr) = run_diffslice(
        root,
        &[
            "--json",
            "verify",
            "main",
            "branch-1",
            "branch-2",
            "--verify-cmd",
            "node -e \"process.exit(0)\"",
        ],
    );
    assert_eq!(code, 2, "must fail broken ancestry; stdout: {stdout}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["all_passed"], false);
    assert_eq!(v["layers"][0]["ancestry_ok"], true);
    assert_eq!(v["layers"][1]["ancestry_ok"], false);
}

#[test]
fn init_skill_blocks_path_traversal_and_overwrite_without_force() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "a.txt", b"a\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "init"]);

    // Path traversal target must be rejected with exit code 4.
    let (c_bad, _out, err) = run_diffslice(root, &["init-skill", "--target", "../evil"]);
    assert_eq!(c_bad, 4, "expected rejection; stderr: {err}");

    // First install succeeds; second without --force fails; third with --force succeeds.
    let (c1, _, e1) = run_diffslice(root, &["init-skill", "--target", "claude"]);
    assert_eq!(c1, 0, "stderr: {e1}");
    let (c2, _, _) = run_diffslice(root, &["init-skill", "--target", "claude"]);
    assert_eq!(
        c2, 4,
        "must refuse overwriting existing SKILL.md without --force"
    );
    let (c3, _, e3) = run_diffslice(root, &["init-skill", "--target", "claude", "--force"]);
    assert_eq!(c3, 0, "stderr: {e3}");

    // `--print` prints the v2 runbook with mandatory safety sections.
    let (cp, pout, _) = run_diffslice(root, &["init-skill", "--print"]);
    assert_eq!(cp, 0);
    assert!(pout.contains("Two-Step Human Approval Gate"));
    assert!(pout.contains("Deterministic Exit Codes"));
}

#[test]
fn scoped_test_matching_does_not_weld_unrelated_workspaces() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "README.md", b"mono\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "init"]);

    git(root, &["checkout", "-b", "feat/monorepo"]);
    write_file(
        root,
        "packages/billing/views.ts",
        b"export const billingView = 1;\n",
    );
    write_file(
        root,
        "packages/billing/views.test.ts",
        b"import { billingView } from './views';\nexport const t = billingView;\n",
    );
    write_file(
        root,
        "packages/orders/views.ts",
        b"export const ordersView = 2;\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "two packages"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "plan",
            "main..HEAD",
            "--no-verify",
            "--colocate-tests",
            "--max-loc",
            "2",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    let slices = v["report"]["slices"].as_array().unwrap();
    // `packages/orders/views.ts` must NOT be welded into the same slice as `packages/billing/views.test.ts`!
    assert!(
        slices.len() >= 2,
        "unrelated workspace views.ts should remain separate: {stdout}"
    );
}
