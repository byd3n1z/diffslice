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
    assert_eq!(
        git(root, &["worktree", "list", "--porcelain"])
            .lines()
            .filter(|s| s.starts_with("worktree "))
            .count(),
        1
    );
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
            "--no-verify",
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

#[test]
fn import_ledger_splits_modified_ts_file_with_added_imports() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "src/a.ts", b"export const alpha = () => 1;\n");
    write_file(root, "src/b.ts", b"export const beta = () => 2;\n");
    let mut base_svc = String::from("export const VERSION = 1;\n\n");
    for i in 1..=12 {
        base_svc.push_str(&format!(
            "export function existing{i}() {{ return {i}; }}\n"
        ));
    }
    write_file(root, "src/service.ts", base_svc.as_bytes());
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/import-ledger-ts"]);
    let mut new_svc = String::from(
        "import { alpha } from \"./a\";\nimport { beta } from \"./b\";\n\nexport const VERSION = 1;\n\n",
    );
    new_svc.push_str("export function runAlpha() {\n  return alpha() + 10;\n}\n\n");
    for i in 1..=12 {
        new_svc.push_str(&format!(
            "export function existing{i}() {{ return {i}; }}\n"
        ));
    }
    new_svc.push_str("\nexport function runBeta() {\n  return beta() + 20;\n}\n");
    write_file(root, "src/service.ts", new_svc.as_bytes());
    git(root, &["add", "-A"]);
    git(
        root,
        &[
            "commit",
            "-m",
            "add two independent functions with new imports",
        ],
    );

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "5",
            "--prefix",
            "slice/ledger-ts",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["report"]["lossless_verified"], true);
    assert!(
        v["total_units"].as_u64().unwrap() >= 2,
        "expected ImportLedger to split modified TS file into >= 2 units: {stdout}"
    );
    let layers = v["emit"]["layers"].as_array().unwrap();
    assert!(layers.len() >= 2, "expected >= 2 slices: {stdout}");

    let first_branch = layers[0]["branch"].as_str().unwrap();
    let mid_src = git(root, &["show", &format!("{first_branch}:src/service.ts")]);
    assert!(
        mid_src.contains("import { alpha } from \"./a\";"),
        "slice 1 should include only alpha's import:\n{mid_src}"
    );
    assert!(
        mid_src.contains("runAlpha"),
        "slice 1 should include runAlpha"
    );
    assert!(
        !mid_src.contains("import { beta }"),
        "slice 1 must NOT splice unused beta import:\n{mid_src}"
    );
    assert!(
        !mid_src.contains("runBeta"),
        "slice 1 should not include runBeta"
    );

    let last_branch = layers.last().unwrap()["branch"].as_str().unwrap();
    assert_eq!(
        git(root, &["rev-parse", &format!("{last_branch}^{{tree}}")]),
        git(root, &["rev-parse", "HEAD^{tree}"])
    );
}

#[test]
fn import_ledger_splits_modified_python_file_with_added_imports() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "app/__init__.py", b"");
    write_file(root, "app/a.py", b"def calc_a() -> int:\n    return 1\n");
    write_file(root, "app/b.py", b"def calc_b() -> int:\n    return 2\n");
    let mut base_py = String::from("VERSION = 1\n\n");
    for i in 1..=12 {
        base_py.push_str(&format!("def keep_{i}() -> int:\n    return {i}\n\n"));
    }
    write_file(root, "app/service.py", base_py.as_bytes());
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/import-ledger-py"]);
    let mut new_py =
        String::from("from app.a import calc_a\nfrom app.b import calc_b\n\nVERSION = 1\n\n");
    new_py.push_str("def run_a() -> int:\n    return calc_a() + 10\n\n");
    for i in 1..=12 {
        new_py.push_str(&format!("def keep_{i}() -> int:\n    return {i}\n\n"));
    }
    new_py.push_str("def run_b() -> int:\n    return calc_b() + 20\n");
    write_file(root, "app/service.py", new_py.as_bytes());
    git(root, &["add", "-A"]);
    git(
        root,
        &["commit", "-m", "add two python functions with new imports"],
    );

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "3",
            "--prefix",
            "slice/ledger-py",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["report"]["lossless_verified"], true);
    let layers = v["emit"]["layers"].as_array().unwrap();
    assert!(layers.len() >= 2, "expected >= 2 slices: {stdout}");

    let first_branch = layers[0]["branch"].as_str().unwrap();
    let mid_src = git(root, &["show", &format!("{first_branch}:app/service.py")]);
    assert!(
        mid_src.contains("from app.a import calc_a"),
        "slice 1 should include calc_a import:\n{mid_src}"
    );
    assert!(
        !mid_src.contains("from app.b import calc_b"),
        "slice 1 must NOT include unused calc_b import:\n{mid_src}"
    );

    let last_branch = layers.last().unwrap()["branch"].as_str().unwrap();
    assert_eq!(
        git(root, &["rev-parse", &format!("{last_branch}^{{tree}}")]),
        git(root, &["rev-parse", "HEAD^{tree}"])
    );
}

#[test]
fn split_new_files_splits_large_added_ts_file_losslessly() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "src/index.ts", b"export const ok = true;\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/new-big"]);
    let big_file = r#"export interface Config {
  rate: number;
  label: string;
}

export function normalizeRate(cfg: Config): number {
  const clamped = Math.max(0, cfg.rate);
  return Math.round(clamped * 100) / 100;
}

export function formatSummary(cfg: Config): string {
  const rate = normalizeRate(cfg);
  return `${cfg.label}: ${rate}%`;
}

export function standaloneBanner(name: string): string {
  const upper = name.trim().toUpperCase();
  return `[${upper}]`;
}
"#;
    write_file(root, "src/big.ts", big_file.as_bytes());
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add large new file"]);

    // Default (without --split-new-files): stays 1 atomic unit.
    let (c_def, out_def, err_def) = run_diffslice(
        root,
        &[
            "--json",
            "plan",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "6",
        ],
    );
    assert_eq!(c_def, 0, "stderr: {err_def}");
    let v_def: Value = serde_json::from_str(&out_def).unwrap();
    assert_eq!(v_def["total_units"], 1);

    // With --split-new-files: splits into multiple progressive AST chunks & stays byte-exact!
    let (c_sp, out_sp, err_sp) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "main..HEAD",
            "--no-verify",
            "--split-new-files",
            "--max-loc",
            "6",
            "--prefix",
            "slice/new-big",
        ],
    );
    assert_eq!(c_sp, 0, "stderr: {err_sp}");
    let v_sp: Value = serde_json::from_str(&out_sp).unwrap();
    assert_eq!(v_sp["report"]["lossless_verified"], true);
    assert!(
        v_sp["total_units"].as_u64().unwrap() >= 3,
        "expected >= 3 units with --split-new-files: {out_sp}"
    );
    let layers = v_sp["emit"]["layers"].as_array().unwrap();
    assert!(
        layers.len() >= 2,
        "expected >= 2 progressive slices: {out_sp}"
    );

    // First slice must define `Config` before any function that consumes `Config`.
    let first_branch = layers[0]["branch"].as_str().unwrap();
    let mid_src = git(root, &["show", &format!("{first_branch}:src/big.ts")]);
    assert!(mid_src.contains("interface Config"), "mid:\n{mid_src}");

    let last_branch = layers.last().unwrap()["branch"].as_str().unwrap();
    assert_eq!(
        git(root, &["rev-parse", &format!("{last_branch}^{{tree}}")]),
        git(root, &["rev-parse", "HEAD^{tree}"])
    );
}

#[test]
fn rust_mod_decl_and_use_crate_ordering_and_live_cargo_check() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(
        root,
        "Cargo.toml",
        b"[package]\nname = \"demo_rust\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(root, "src/lib.rs", b"pub fn base_ok() -> i32 { 1 }\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base rust crate"]);

    git(root, &["checkout", "-b", "feat/rust-billing"]);
    write_file(
        root,
        "src/types.rs",
        b"#[derive(Debug, Clone, Copy)]\npub struct Invoice {\n    pub subtotal: i64,\n}\n",
    );
    write_file(
        root,
        "src/billing.rs",
        b"use crate::types::Invoice;\n\npub fn compute_total(inv: Invoice) -> i64 {\n    inv.subtotal + inv.subtotal / 10\n}\n",
    );
    write_file(
        root,
        "src/lib.rs",
        b"pub mod billing;\npub mod types;\n\npub fn base_ok() -> i32 { 1 }\n",
    );
    write_file(
        root,
        "tests/billing_test.rs",
        b"use demo_rust::billing::compute_total;\nuse demo_rust::types::Invoice;\n\n#[test]\nfn computes_tax() {\n    assert_eq!(compute_total(Invoice { subtotal: 100 }), 110);\n}\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add rust billing stack"]);

    // Auto-detects native `RustOracle` (`cargo check --all-targets`) with NO `--verify-cmd`!
    let (code, stdout, stderr) =
        run_diffslice(root, &["--json", "plan", "main..HEAD", "--max-loc", "6"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["report"]["lossless_verified"], true);
    let oracles = v["report"]["oracles_used"].as_array().unwrap();
    assert!(
        oracles
            .iter()
            .any(|o| o.as_str().unwrap_or("").contains("cargo check")),
        "expected auto-detected RustOracle: {stdout}"
    );
    let slices = v["report"]["slices"].as_array().unwrap();
    assert!(
        slices.len() >= 2,
        "expected >= 2 verified Rust slices: {stdout}"
    );
    assert!(
        slices.iter().all(|s| s["verified"] == true),
        "every Rust slice must be compiler-verified: {stdout}"
    );
}

#[test]
fn rust_workspace_cross_crate_dependency_ordering() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(
        root,
        "Cargo.toml",
        b"[workspace]\nmembers = [\"crates/demo-core\", \"crates/demo-cli\"]\nresolver = \"2\"\n",
    );
    write_file(
        root,
        "crates/demo-core/Cargo.toml",
        b"[package]\nname = \"demo-core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(root, "crates/demo-core/src/lib.rs", b"pub fn init() {}\n");
    write_file(
        root,
        "crates/demo-cli/Cargo.toml",
        b"[package]\nname = \"demo-cli\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndemo-core = { path = \"../demo-core\" }\n",
    );
    write_file(
        root,
        "crates/demo-cli/src/lib.rs",
        b"pub fn run() { demo_core::init(); }\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base workspace"]);

    git(root, &["checkout", "-b", "feat/ws"]);
    write_file(
        root,
        "crates/demo-core/src/lib.rs",
        b"pub fn init() {}\npub fn compute_fee(x: u64) -> u64 { x * 2 }\n",
    );
    write_file(
        root,
        "crates/demo-cli/src/lib.rs",
        b"use demo_core::compute_fee;\npub fn run() { demo_core::init(); let _ = compute_fee(5); }\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "cross-crate feature"]);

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
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        v["graph_edges"].as_u64().unwrap() >= 1,
        "expected cross-crate Rust edge: {stdout}"
    );
    let slices = v["report"]["slices"].as_array().unwrap();
    let slice_of = |p: &str| {
        slices
            .iter()
            .position(|s| {
                s["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f.as_str() == Some(p))
            })
            .unwrap()
    };
    assert!(slice_of("crates/demo-core/src/lib.rs") <= slice_of("crates/demo-cli/src/lib.rs"));
}

#[test]
fn git_overlay_fs_resolves_tsconfig_aliases_on_unchecked_out_branch() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "README.md", b"# repo\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/alias-overlay"]);
    write_file(
        root,
        "tsconfig.json",
        br#"{
  "compilerOptions": {
    "baseUrl": ".",
    "paths": {
      "@core/*": ["src/core/*"]
    }
  }
}
"#,
    );
    write_file(
        root,
        "src/core/tax.ts",
        b"export function calcTax(v: number) { return v * 0.2; }\n",
    );
    write_file(
        root,
        "src/api/endpoint.ts",
        b"import { calcTax } from \"@core/tax\";\nexport const handle = () => calcTax(50);\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add tsconfig path alias"]);

    // Switch BACK to `main` so neither `tsconfig.json` nor `src/core/tax.ts` exists on disk!
    git(root, &["checkout", "main"]);
    assert!(!root.join("tsconfig.json").exists());

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "plan",
            "main..feat/alias-overlay",
            "--no-verify",
            "--max-loc",
            "4",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        v["graph_edges"].as_u64().unwrap() >= 1,
        "GitOverlayFs must resolve @core/tax from target Git tree even when unchecked out: {stdout}"
    );
    let slices = v["report"]["slices"].as_array().unwrap();
    let slice_of = |p: &str| {
        slices
            .iter()
            .position(|s| {
                s["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f.as_str() == Some(p))
            })
            .unwrap()
    };
    assert!(slice_of("src/core/tax.ts") <= slice_of("src/api/endpoint.ts"));
}

#[test]
fn monorepo_workspace_dist_to_src_and_unchanged_barrel_bridge() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(
        root,
        "package.json",
        br#"{"name": "mono", "private": true, "workspaces": ["packages/*"]}"#,
    );
    write_file(
        root,
        "packages/core/package.json",
        br#"{"name": "@acme/core", "main": "./dist/index.js", "types": "./dist/index.d.ts"}"#,
    );
    // Unchanged barrel file re-exporting from `./tax`!
    write_file(
        root,
        "packages/core/src/index.ts",
        b"export * from \"./tax\";\n",
    );
    write_file(
        root,
        "packages/core/src/tax.ts",
        b"export function calcTax(v: number) { return v * 0.1; }\n",
    );
    write_file(
        root,
        "packages/app/package.json",
        br#"{"name": "@acme/app"}"#,
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base monorepo"]);

    git(root, &["checkout", "-b", "feat/barrel-bridge"]);
    // Modify `tax.ts` WITHOUT touching `packages/core/src/index.ts`!
    write_file(
        root,
        "packages/core/src/tax.ts",
        b"export function calcTax(v: number) { return v * 0.1; }\nexport function calcVat(v: number) { return v * 0.2; }\n",
    );
    write_file(
        root,
        "packages/app/src/route.ts",
        b"import { calcVat } from \"@acme/core\";\nexport const vat = () => calcVat(100);\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "consume via workspace barrel"]);

    let (code, stdout, stderr) =
        run_diffslice(root, &["--json", "explain", "main..HEAD", "--max-loc", "2"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        v["total_edges"].as_u64().unwrap() >= 1,
        "expected barrel-reexport edge across @acme/core workspace: {stdout}"
    );
    let route_unit = v["units"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["path"].as_str() == Some("packages/app/src/route.ts"))
        .unwrap();
    assert!(
        route_unit["depends_on"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["path"].as_str() == Some("packages/core/src/tax.ts")
                && d["kind"].as_str() == Some("barrel-reexport")),
        "expected barrel-reexport dependency on tax.ts: {stdout}"
    );
}

#[test]
fn custom_oracles_never_skip_scoped_slices_and_parallel_jobs_work() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(
        root,
        ".diffslice.toml",
        br#"[[oracles]]
name = "ts-check"
cmd = "node -e \"process.exit(0)\""
languages = ["ts"]

[[oracles]]
name = "py-check"
cmd = "node -e \"process.exit(0)\""
languages = ["py"]
"#,
    );
    write_file(root, "README.md", b"# init\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/polyglot-cache"]);
    write_file(
        root,
        "src/types/model.ts",
        b"export interface M { id: number; }\n",
    );
    write_file(
        root,
        "src/core/logic.ts",
        b"import { M } from '../types/model';\nexport const f = (m: M) => m.id;\n",
    );
    write_file(
        root,
        "app/api/handler.py",
        b"def handle() -> int:\n    return 200\n",
    );
    write_file(root, "README.md", b"# init\n\nUpdated docs.\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "polyglot changes"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "plan",
            "main..HEAD",
            "--max-loc",
            "2",
            "--jobs",
            "2",
        ],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["report"]["lossless_verified"], true);
    let slices = v["report"]["slices"].as_array().unwrap().len();
    assert!(slices >= 3, "expected >= 3 slices: {stdout}");
    assert_eq!(
        git(root, &["worktree", "list", "--porcelain"])
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count(),
        1
    );
    let cache_hits = v["report"]["oracle_cache_hits"].as_u64().unwrap();
    assert_eq!(cache_hits, 0);
    assert_eq!(v["report"]["oracle_runs"].as_u64(), Some(slices as u64 * 2));
}

#[test]
fn move_2_5_delta_debug_bisection_preserves_slices_on_opaque_failure() {
    let tmp = init_repo();
    let root = tmp.path();

    // Opaque failure (no file:line diagnostics!) whenever `src/types/a.ts` exists without `src/core/c4.ts`.
    write_file(
        root,
        "check_bisect.mjs",
        br#"import fs from "node:fs";
if (fs.existsSync("src/types/a.ts") && !fs.existsSync("src/core/c4.ts")) {
  console.error("OPAQUE BUILD FAILURE: runtime registry mismatch");
  process.exit(1);
}
process.exit(0);
"#,
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/bisect"]);
    write_file(root, "src/types/a.ts", b"export type A = string;\n");
    write_file(root, "src/core/c1.ts", b"export const c1 = 1;\n");
    write_file(root, "src/core/c2.ts", b"export const c2 = 2;\n");
    write_file(root, "src/core/c3.ts", b"export const c3 = 3;\n");
    write_file(root, "src/core/c4.ts", b"export const c4 = 4;\n");
    write_file(root, "src/core/c5.ts", b"export const c5 = 5;\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "types + 5 core files"]);

    // With max-loc 20, slice 1 is `{types/a.ts}` and slice 2 is `{c1..c5}` (5 units >= 4).
    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "plan",
            "main..HEAD",
            "--max-loc",
            "20",
            "--verify-cmd",
            "node check_bisect.mjs",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["report"]["lossless_verified"], true);
    let events = v["report"]["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e["action"].as_str() == Some("bisect_pull")),
        "expected Move 2.5 bisect_pull event: {stdout}"
    );
    // Must preserve 2 slices ({a, c4} and {c1, c2, c3, c5}) instead of coalescing all 6 files into 1!
    let slices = v["report"]["slices"].as_array().unwrap();
    assert_eq!(slices.len(), 2, "bisection should keep 2 slices: {stdout}");
    let s1_files: Vec<&str> = slices[0]["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|x| x.as_str())
        .collect();
    assert!(s1_files.contains(&"src/types/a.ts"));
    assert!(s1_files.contains(&"src/core/c4.ts"));
    assert_eq!(
        s1_files.len(),
        2,
        "bisection should pull ONLY c4.ts into slice 1: {s1_files:?}"
    );
}

#[test]
fn ast_symbol_diff_generates_semantic_conventional_commit_title_and_body() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "README.md", b"demo\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "init"]);

    git(root, &["checkout", "-b", "feat/narrative"]);
    write_file(
        root,
        "src/types/invoice.ts",
        b"export type Currency = 'USD' | 'EUR';\nexport interface Invoice { total: number; currency: Currency; }\n",
    );
    write_file(
        root,
        "src/billing/tax.ts",
        b"import { Invoice } from '../types/invoice';\nexport function computeTax(inv: Invoice) { return inv.total * 0.2; }\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add invoice and tax"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "4",
            "--prefix",
            "slice/narr",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    let layers = v["emit"]["layers"].as_array().unwrap();
    assert_eq!(layers.len(), 2);

    let b1 = layers[0]["branch"].as_str().unwrap();
    let b2 = layers[1]["branch"].as_str().unwrap();
    let msg1 = git(root, &["log", "-1", "--pretty=%B", b1]);
    let msg2 = git(root, &["log", "-1", "--pretty=%B", b2]);

    assert!(
        msg1.contains("feat(types): define Currency and Invoice"),
        "expected semantic symbol title on slice 1:\n{msg1}"
    );
    assert!(
        msg2.contains("feat(billing): add computeTax"),
        "expected semantic symbol title on slice 2:\n{msg2}"
    );
    assert!(msg2.contains("Symbol changes:"), "msg2:\n{msg2}");
    assert!(msg2.contains("Dependency rationale:"), "msg2:\n{msg2}");
    assert!(msg2.contains("<- current"), "msg2:\n{msg2}");
}

#[test]
fn alembic_semantic_commit_title_includes_revision_chain() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "app/__init__.py", b"");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "init"]);

    git(root, &["checkout", "-b", "feat/mig-title"]);
    write_file(
        root,
        "alembic/versions/09f8e7_add_fk.py",
        b"revision = '09f8e7'\ndown_revision = 'a1b2c3'\ndef upgrade():\n    pass\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add migration"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "main..HEAD",
            "--no-verify",
            "--prefix",
            "slice/mig",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    let title = v["emit"]["layers"][0]["title"].as_str().unwrap();
    assert_eq!(title, "chore(migrations): apply 09f8e7 after a1b2c3");
}

#[test]
fn explain_detects_cycles_and_exports_mermaid_dot_and_json() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "README.md", b"init\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "init"]);

    git(root, &["checkout", "-b", "feat/cycle"]);
    write_file(
        root,
        "src/a.ts",
        b"import { bVal } from './b';\nexport const aVal = () => bVal() + 1;\n",
    );
    write_file(
        root,
        "src/b.ts",
        b"import { aVal } from './a';\nexport const bVal = () => aVal() - 1;\n",
    );
    write_file(
        root,
        "src/c.ts",
        b"import { aVal } from './a';\nexport const cVal = () => aVal();\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "circular a<->b and consumer c"]);

    let (cj, outj, errj) = run_diffslice(root, &["--json", "explain", "main..HEAD"]);
    assert_eq!(cj, 0, "stderr: {errj}");
    let vj: Value = serde_json::from_str(&outj).unwrap();
    let cycles = vj["cycles"].as_array().unwrap();
    assert_eq!(cycles.len(), 1, "expected exactly 1 SCC cycle: {outj}");
    let cyc_paths: Vec<&str> = cycles[0]["paths"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p.as_str())
        .collect();
    assert!(cyc_paths.contains(&"src/a.ts") && cyc_paths.contains(&"src/b.ts"));

    let (cm, outm, errm) = run_diffslice(root, &["explain", "main..HEAD", "--format", "mermaid"]);
    assert_eq!(cm, 0, "stderr: {errm}");
    assert!(outm.starts_with("flowchart TD\n"), "mermaid:\n{outm}");
    assert!(outm.contains("subgraph slice_"), "mermaid:\n{outm}");
    assert!(outm.contains("-->|\"import\"|"), "mermaid:\n{outm}");

    let (cd, outd, errd) = run_diffslice(root, &["explain", "main..HEAD", "--format", "dot"]);
    assert_eq!(cd, 0, "stderr: {errd}");
    assert!(outd.starts_with("digraph diffslice {"), "dot:\n{outd}");
    assert!(outd.contains("subgraph cluster_slice_"), "dot:\n{outd}");

    let (cf, outf, errf) = run_diffslice(root, &["explain", "main..HEAD", "--path", "src/c.ts"]);
    assert_eq!(cf, 0, "stderr: {errf}");
    assert!(outf.contains("src/c.ts"), "filtered text:\n{outf}");
    assert!(outf.contains("depends on"), "filtered text:\n{outf}");
}

#[test]
fn declarative_config_rules_group_together_and_override_layer() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(
        root,
        ".diffslice.toml",
        br#"[[rules]]
name = "protobuf-schemas"
paths = ["proto/**"]
layer = "types"
group_together = true

[[rules]]
name = "internal-notes"
paths = ["notes/*.txt"]
layer = "docs"
"#,
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base with rules"]);

    git(root, &["checkout", "-b", "feat/rules"]);
    write_file(
        root,
        "proto/a.proto",
        b"syntax = \"proto3\";\nmessage A {}\n",
    );
    write_file(
        root,
        "proto/b.proto",
        b"syntax = \"proto3\";\nmessage B {}\n",
    );
    write_file(root, "notes/design.txt", b"architecture notes\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add proto and notes"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "plan",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "1",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    let slices = v["report"]["slices"].as_array().unwrap();
    let proto_slice = slices
        .iter()
        .find(|s| {
            s["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f.as_str() == Some("proto/a.proto"))
        })
        .unwrap();
    assert_eq!(proto_slice["layer"], "types");
    assert!(
        proto_slice["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f.as_str() == Some("proto/b.proto")),
        "group_together rule must glue proto/a.proto and proto/b.proto into one slice: {stdout}"
    );
    let notes_slice = slices
        .iter()
        .find(|s| {
            s["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f.as_str() == Some("notes/design.txt"))
        })
        .unwrap();
    assert_eq!(notes_slice["layer"], "docs");
}

#[test]
fn clean_removes_stale_and_merged_prefix_branches_safely() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "README.md", b"init\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "init"]);

    git(root, &["checkout", "-b", "feat/clean-demo"]);
    write_file(root, "src/types/t.ts", b"export type T = number;\n");
    write_file(
        root,
        "src/core/c.ts",
        b"import { T } from '../types/t';\nexport const c: T = 1;\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add stack"]);

    let (ca, outa, erra) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "1",
            "--prefix",
            "slice/cleanup",
        ],
    );
    assert_eq!(ca, 0, "stderr: {erra}");
    let va: Value = serde_json::from_str(&outa).unwrap();
    let b1 = va["emit"]["layers"][0]["branch"]
        .as_str()
        .unwrap()
        .to_string();
    let b2 = va["emit"]["layers"][1]["branch"]
        .as_str()
        .unwrap()
        .to_string();

    // Merge ONLY `b1` into `main`!
    git(root, &["checkout", "main"]);
    git(root, &["merge", "--ff-only", &b1]);

    // 1. `--merged --dry-run` previews deleting b1 and keeping unmerged b2.
    let (cd, outd, errd) = run_diffslice(
        root,
        &[
            "--json",
            "clean",
            "--prefix",
            "slice/cleanup",
            "--merged",
            "--base",
            "main",
            "--dry-run",
        ],
    );
    assert_eq!(cd, 0, "stderr: {errd}");
    let vd: Value = serde_json::from_str(&outd).unwrap();
    assert_eq!(vd["deleted_branches"], serde_json::json!([b1]));
    assert_eq!(vd["kept_unmerged"], serde_json::json!([b2]));

    // 2. Real `--merged` deletes ONLY b1.
    let (cm, outm, errm) = run_diffslice(
        root,
        &[
            "--json",
            "clean",
            "--prefix",
            "slice/cleanup",
            "--merged",
            "--base",
            "main",
        ],
    );
    assert_eq!(cm, 0, "stderr: {errm}");
    let vm: Value = serde_json::from_str(&outm).unwrap();
    assert_eq!(vm["deleted_branches"], serde_json::json!([b1]));
    assert!(
        !Command::new("git")
            .current_dir(root)
            .args(["rev-parse", "--verify", &b1])
            .output()
            .unwrap()
            .status
            .success()
    );

    // 3. Check out b2: `clean` MUST skip checked-out branch!
    git(root, &["checkout", &b2]);
    let (cc, outc, errc) = run_diffslice(root, &["--json", "clean", "--prefix", "slice/cleanup"]);
    assert_eq!(cc, 0, "stderr: {errc}");
    let vc: Value = serde_json::from_str(&outc).unwrap();
    assert_eq!(vc["skipped_checked_out"], serde_json::json!([b2]));
    assert!(vc["deleted_branches"].as_array().unwrap().is_empty());

    // 4. Switch back to main and delete remaining b2 cleanly.
    git(root, &["checkout", "main"]);
    let (cf, outf, errf) = run_diffslice(
        root,
        &[
            "--json",
            "clean",
            "--prefix",
            "slice/cleanup",
            "--include-unmerged",
            &b2,
        ],
    );
    assert_eq!(cf, 0, "stderr: {errf}");
    let vf: Value = serde_json::from_str(&outf).unwrap();
    assert_eq!(vf["deleted_branches"], serde_json::json!([b2]));
}

#[test]
fn plan_format_github_comment_includes_sticky_marker_table_and_mermaid() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "README.md", b"init\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "init"]);

    git(root, &["checkout", "-b", "feat/pr-comment"]);
    write_file(
        root,
        "src/types/user.ts",
        b"export interface User { id: string; }\n",
    );
    write_file(
        root,
        "src/core/auth.ts",
        b"import { User } from '../types/user';\nexport const greet = (u: User) => u.id;\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add user and auth"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "plan",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "2",
            "--format",
            "github-comment",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.contains("<!-- diffslice-plan -->"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("## DiffSlice Stack Plan"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("| # | Slice | Layer |"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("```mermaid\nflowchart LR"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("diffslice apply"), "stdout:\n{stdout}");
}

#[test]
fn completions_generates_scripts_outside_git_repo() {
    let tmp = TempDir::new().unwrap();
    for shell in ["bash", "zsh", "fish", "powershell"] {
        let (code, stdout, stderr) = run_diffslice(tmp.path(), &["completions", shell]);
        assert_eq!(code, 0, "shell={shell} stderr: {stderr}");
        assert!(
            stdout.contains("diffslice"),
            "shell={shell} output missing diffslice"
        );
    }
}

#[test]
fn rust_import_ledger_splits_modified_rust_file_cleanly() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "src/a.rs", b"pub fn alpha() -> i32 { 1 }\n");
    write_file(root, "src/b.rs", b"pub fn beta() -> i32 { 2 }\n");
    let mut base_ops = String::from("pub const VERSION: u32 = 1;\n\n");
    for i in 1..=12 {
        base_ops.push_str(&format!("pub fn keep_{i}() -> i32 {{ {i} }}\n"));
    }
    write_file(root, "src/ops.rs", base_ops.as_bytes());
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base rust ops"]);

    git(root, &["checkout", "-b", "feat/rust-ledger"]);
    let mut new_ops = String::from(
        "use crate::a::alpha;\nuse crate::b::beta;\n\npub const VERSION: u32 = 1;\n\n",
    );
    new_ops.push_str("pub fn run_alpha() -> i32 {\n    alpha() + 10\n}\n\n");
    for i in 1..=12 {
        new_ops.push_str(&format!("pub fn keep_{i}() -> i32 {{ {i} }}\n"));
    }
    new_ops.push_str("\npub fn run_beta() -> i32 {\n    beta() + 20\n}\n");
    write_file(root, "src/ops.rs", new_ops.as_bytes());
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "modify rust ops with two imports"]);

    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "5",
            "--prefix",
            "slice/rs-ledger",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["report"]["lossless_verified"], true);
    let layers = v["emit"]["layers"].as_array().unwrap();
    assert!(layers.len() >= 2, "expected >= 2 slices: {stdout}");

    let first_branch = layers[0]["branch"].as_str().unwrap();
    let mid_src = git(root, &["show", &format!("{first_branch}:src/ops.rs")]);
    assert!(mid_src.contains("use crate::a::alpha;"), "mid:\n{mid_src}");
    assert!(!mid_src.contains("use crate::b::beta;"), "mid:\n{mid_src}");

    let last_branch = layers.last().unwrap()["branch"].as_str().unwrap();
    assert_eq!(
        git(root, &["rev-parse", &format!("{last_branch}^{{tree}}")]),
        git(root, &["rev-parse", "HEAD^{tree}"])
    );
}

#[test]
fn restack_rebases_upper_layers_onto_updated_main_and_supports_undo() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "README.md", b"# base\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/restack"]);
    write_file(root, "src/types/model.ts", b"export type Id = string;\n");
    write_file(
        root,
        "src/core/calc.ts",
        b"import { Id } from '../types/model';\nexport const fmt = (i: Id) => i;\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add stack"]);

    let (ca, outa, erra) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "2",
            "--prefix",
            "slice/rs",
        ],
    );
    assert_eq!(ca, 0, "stderr: {erra}");
    let va: Value = serde_json::from_str(&outa).unwrap();
    let b1 = va["emit"]["layers"][0]["branch"]
        .as_str()
        .unwrap()
        .to_string();
    let b2 = va["emit"]["layers"][1]["branch"]
        .as_str()
        .unwrap()
        .to_string();
    let old_b2_sha = git(root, &["rev-parse", &b2]);

    // Advance `main` with a non-conflicting upstream commit!
    git(root, &["checkout", "main"]);
    write_file(root, "UPSTREAM.md", b"teammate commit\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "upstream advance"]);
    let new_main_sha = git(root, &["rev-parse", "main"]);

    // Restack onto updated `main`!
    let (cr, outr, errr) = run_diffslice(
        root,
        &[
            "--json",
            "restack",
            "--prefix",
            "slice/rs",
            "--onto",
            "main",
            "--no-verify",
        ],
    );
    assert_eq!(cr, 0, "restack stderr: {errr}");
    let vr: Value = serde_json::from_str(&outr).unwrap();
    assert_eq!(vr["layers"][0]["status"], "rebased");
    assert_eq!(vr["layers"][1]["status"], "rebased");

    // Verify rebased b1 descends from new main and contains UPSTREAM.md + model.ts!
    assert_eq!(git(root, &["rev-parse", &format!("{b1}^")]), new_main_sha);
    assert!(git(root, &["show", &format!("{b2}:UPSTREAM.md")]).contains("teammate"));

    // `diffslice undo` atomically restores old_b2_sha!
    let (cu, _, erru) = run_diffslice(root, &["undo"]);
    assert_eq!(cu, 0, "undo stderr: {erru}");
    assert_eq!(git(root, &["rev-parse", &b2]), old_b2_sha);
}

#[test]
fn absorb_routes_uncommitted_review_fix_into_owning_slice_and_verifies_losslessly() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "README.md", b"# base\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/absorb"]);
    write_file(
        root,
        "src/types/invoice.ts",
        b"export interface Invoice { total: number; }\n",
    );
    write_file(
        root,
        "src/core/calc.ts",
        b"import { Invoice } from '../types/invoice';\nexport const tax = (i: Invoice) => i.total * 0.1;\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add invoice stack"]);

    let (ca, outa, erra) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "2",
            "--prefix",
            "slice/abs",
        ],
    );
    assert_eq!(ca, 0, "stderr: {erra}");
    let va: Value = serde_json::from_str(&outa).unwrap();
    let b1 = va["emit"]["layers"][0]["branch"]
        .as_str()
        .unwrap()
        .to_string();
    let b2 = va["emit"]["layers"][1]["branch"]
        .as_str()
        .unwrap()
        .to_string();
    let b2_sha = git(root, &["rev-parse", &b2]);

    // Detach at top stack commit and make a review fix to `src/types/invoice.ts` (owned by b1!).
    git(root, &["checkout", "--detach", &b2_sha]);
    write_file(
        root,
        "src/types/invoice.ts",
        b"export interface Invoice { total: number; currency: string; }\n",
    );

    let (cb, outb, errb) = run_diffslice(
        root,
        &["--json", "absorb", "--prefix", "slice/abs", "--no-verify"],
    );
    assert_eq!(cb, 0, "absorb stderr: {errb}");
    let vb: Value = serde_json::from_str(&outb).unwrap();
    assert_eq!(vb["lossless_verified"], true);
    assert_eq!(vb["assignments"][0]["target_branch"], b1);
    assert_eq!(vb["layers"][0]["status"], "absorbed");
    assert_eq!(vb["layers"][1]["status"], "rebased");

    let b1_src = git(root, &["show", &format!("{b1}:src/types/invoice.ts")]);
    assert!(
        b1_src.contains("currency: string"),
        "fix must land in slice #1:\n{b1_src}"
    );
    let b2_src = git(root, &["show", &format!("{b2}:src/types/invoice.ts")]);
    assert!(
        b2_src.contains("currency: string"),
        "slice #2 must inherit fix:\n{b2_src}"
    );
}

#[test]
fn mcp_stdio_end_to_end_initialize_plan_and_confirm_guard() {
    use std::io::Write;
    use std::process::Stdio;

    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "README.md", b"# mcp\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/mcp"]);
    write_file(
        root,
        "src/types/u.ts",
        b"export interface U { id: number; }\n",
    );
    write_file(
        root,
        "src/core/use_u.ts",
        b"import { U } from '../types/u';\nexport const getId = (u: U) => u.id;\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add u"]);

    let repo_json = serde_json::to_string(&root.to_string_lossy().to_string()).unwrap();
    let requests = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{}}}}\n\
         {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}}\n\
         {{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{{\"name\":\"diffslice_plan\",\"arguments\":{{\"repo\":{repo_json},\"range\":\"main..HEAD\",\"no_verify\":true,\"max_loc\":2}}}}}}\n\
         {{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{{\"name\":\"diffslice_apply\",\"arguments\":{{\"repo\":{repo_json},\"range\":\"main..HEAD\",\"no_verify\":true}}}}}}\n"
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_diffslice"))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn diffslice mcp");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(requests.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "mcp stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let responses: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid JSON-RPC line"))
        .collect();
    assert_eq!(responses.len(), 3);
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "diffslice");
    assert_eq!(responses[1]["result"]["isError"], false);
    let plan_text = responses[1]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let plan_v: Value = serde_json::from_str(plan_text).unwrap();
    assert_eq!(plan_v["report"]["lossless_verified"], true);
    assert_eq!(plan_v["report"]["slices"].as_array().unwrap().len(), 2);
    // Applying without `confirm: true` must be blocked cleanly!
    assert_eq!(responses[2]["result"]["isError"], true);
}

#[test]
fn gerrit_change_id_and_graphite_jj_bitbucket_dry_run_emitters() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "README.md", b"# forges\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/forges"]);
    write_file(root, "src/types/a.ts", b"export type A = number;\n");
    write_file(
        root,
        "src/core/b.ts",
        b"import { A } from '../types/a';\nexport const b: A = 2;\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add stack"]);

    // 1. Gerrit emits deterministic Change-Id trailers on every commit!
    let (cg, outg, errg) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "2",
            "--emit",
            "gerrit",
            "--branch",
            "feat/gerrit-chain",
        ],
    );
    assert_eq!(cg, 0, "gerrit stderr: {errg}");
    let vg: Value = serde_json::from_str(&outg).unwrap();
    assert_eq!(vg["emit"]["mode"], "gerrit");
    let log_msg = git(root, &["log", "-1", "--pretty=%B", "feat/gerrit-chain"]);
    assert!(
        log_msg.contains("Change-Id: I"),
        "missing Change-Id:\n{log_msg}"
    );

    // 2. Dry-run checks for graphite, jj, and bitbucket emitters.
    for (mode, expected_cmd) in [
        ("graphite", "gt track"),
        ("jj", "jj git import"),
        ("bitbucket", "bkt pr create"),
    ] {
        let (c, out, err) = run_diffslice(
            root,
            &[
                "--json",
                "apply",
                "main..HEAD",
                "--no-verify",
                "--max-loc",
                "2",
                "--emit",
                mode,
                "--dry-run",
            ],
        );
        assert_eq!(c, 0, "mode={mode} stderr: {err}");
        let v: Value = serde_json::from_str(&out).unwrap();
        let steps = v["emit"]["next_steps"].as_array().unwrap();
        assert!(
            steps
                .iter()
                .any(|s| s.as_str().unwrap_or("").contains(expected_cmd)),
            "mode={mode} missing `{expected_cmd}` in {out}"
        );
    }
}

#[test]
fn codeowners_respect_separates_teams_and_scores_high_risk_slices() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(
        root,
        ".github/CODEOWNERS",
        b"/src/billing/ @acme/billing\n/src/orders/ @acme/orders\n/src/auth/ @acme/security\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base with codeowners"]);

    git(root, &["checkout", "-b", "feat/owners"]);
    write_file(
        root,
        "src/billing/calc.ts",
        b"export const calc = () => 1;\n",
    );
    write_file(
        root,
        "src/orders/ship.ts",
        b"export const ship = () => 2;\n",
    );
    write_file(
        root,
        "src/auth/token.ts",
        b"export const verifyJwt = (s: string) => s.length > 0;\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "three team-owned modules"]);

    // Generous `--max-loc 500`, yet `--respect-codeowners` must separate the 3 owning teams!
    let (code, stdout, stderr) = run_diffslice(
        root,
        &[
            "--json",
            "plan",
            "main..HEAD",
            "--no-verify",
            "--max-loc",
            "500",
            "--respect-codeowners",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    let slices = v["report"]["slices"].as_array().unwrap();
    assert_eq!(
        slices.len(),
        3,
        "CODEOWNERS separation should produce 3 team slices: {stdout}"
    );
    let auth_slice = slices
        .iter()
        .find(|s| {
            s["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f.as_str() == Some("src/auth/token.ts"))
        })
        .unwrap();
    assert_eq!(auth_slice["owners"], serde_json::json!(["@acme/security"]));
    assert_ne!(
        auth_slice["risk"]["level"], "low",
        "auth path must elevate risk score: {auth_slice}"
    );
}

#[test]
fn java_and_kotlin_package_import_graph_orders_models_before_service() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "README.md", b"# jvm\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/jvm"]);
    write_file(
        root,
        "src/main/java/com/acme/models/Invoice.java",
        b"package com.acme.models;\n\npublic record Invoice(long subtotalCents) {}\n",
    );
    write_file(
        root,
        "src/main/java/com/acme/billing/TaxService.java",
        b"package com.acme.billing;\n\nimport com.acme.models.Invoice;\n\npublic class TaxService {\n    public long compute(Invoice inv) { return inv.subtotalCents() / 5; }\n}\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add java model and service"]);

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
    assert!(
        v["graph_edges"].as_u64().unwrap() >= 1,
        "expected JVM import edge: {stdout}"
    );
    let slices = v["report"]["slices"].as_array().unwrap();
    let pos = |p: &str| {
        slices
            .iter()
            .position(|s| {
                s["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f.as_str() == Some(p))
            })
            .unwrap()
    };
    assert!(
        pos("src/main/java/com/acme/models/Invoice.java")
            <= pos("src/main/java/com/acme/billing/TaxService.java")
    );
}

#[test]
fn csharp_csproj_project_reference_and_using_graph() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(
        root,
        "Core/Core.csproj",
        b"<Project Sdk=\"Microsoft.NET.Sdk\"></Project>\n",
    );
    write_file(
        root,
        "Api/Api.csproj",
        b"<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><ProjectReference Include=\"../Core/Core.csproj\" /></ItemGroup></Project>\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base dotnet"]);

    git(root, &["checkout", "-b", "feat/dotnet"]);
    write_file(
        root,
        "Core/Invoice.cs",
        b"namespace Acme.Core;\n\npublic record Invoice(decimal Total);\n",
    );
    write_file(
        root,
        "Api/BillingController.cs",
        b"using Acme.Core;\n\nnamespace Acme.Api;\n\npublic class BillingController {\n    public decimal Tax(Invoice inv) => inv.Total * 0.2m;\n}\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add csharp stack"]);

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
    assert!(
        v["graph_edges"].as_u64().unwrap() >= 1,
        "expected C# using/csproj edge: {stdout}"
    );
    let slices = v["report"]["slices"].as_array().unwrap();
    let pos = |p: &str| {
        slices
            .iter()
            .position(|s| {
                s["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f.as_str() == Some(p))
            })
            .unwrap()
    };
    assert!(pos("Core/Invoice.cs") <= pos("Api/BillingController.cs"));
}

#[test]
fn schema_prisma_and_proto_codegen_edges_order_schemas_first() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "README.md", b"# schemas\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/schemas"]);
    write_file(
        root,
        "prisma/schema.prisma",
        b"model Invoice {\n  id String @id\n}\n",
    );
    write_file(
        root,
        "src/db/repo.ts",
        b"import { PrismaClient } from '@prisma/client';\nexport const db = new PrismaClient();\n",
    );
    write_file(
        root,
        "proto/money.proto",
        b"syntax = \"proto3\";\nmessage Money { int64 cents = 1; }\n",
    );
    write_file(
        root,
        "proto/billing.proto",
        b"syntax = \"proto3\";\nimport \"money.proto\";\nmessage Bill { Money total = 1; }\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "add prisma + proto schemas"]);

    let (code, stdout, stderr) =
        run_diffslice(root, &["--json", "explain", "main..HEAD", "--max-loc", "4"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        v["total_edges"].as_u64().unwrap() >= 2,
        "expected schema edges: {stdout}"
    );
    let repo_unit = v["units"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["path"].as_str() == Some("src/db/repo.ts"))
        .unwrap();
    assert!(
        repo_unit["depends_on"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["kind"].as_str() == Some("schema-codegen")),
        "expected schema-codegen edge from schema.prisma: {stdout}"
    );
}

#[test]
fn init_skill_generates_cursor_and_vscode_mcp_configs() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "README.md", b"# ide\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    let (code, _out, err) = run_diffslice(root, &["init-skill", "--target", "cursor,vscode"]);
    assert_eq!(code, 0, "stderr: {err}");
    let cursor_cfg = fs::read_to_string(root.join(".cursor/mcp.json")).unwrap();
    let vscode_cfg = fs::read_to_string(root.join(".vscode/mcp.json")).unwrap();
    assert!(cursor_cfg.contains("\"mcpServers\"") && cursor_cfg.contains("\"mcp\""));
    assert!(vscode_cfg.contains("\"servers\"") && vscode_cfg.contains("\"mcp\""));
}

#[test]
fn git_overlay_fs_does_not_leak_dirty_host_files_on_unchecked_out_branch() {
    let tmp = init_repo();
    let root = tmp.path();

    write_file(root, "README.md", b"# iso\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);

    git(root, &["checkout", "-b", "feat/clean-branch"]);
    write_file(
        root,
        "src/app.ts",
        b"import { ghost } from './ghost';\nexport const x = ghost;\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "branch without ghost"]);

    // Switch back to `main` and create an untracked `src/ghost.ts` on disk ONLY!
    git(root, &["checkout", "main"]);
    write_file(root, "src/ghost.ts", b"export const ghost = 1;\n");

    let (code, stdout, stderr) =
        run_diffslice(root, &["--json", "explain", "main..feat/clean-branch"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        v["total_edges"], 0,
        "dirty host working tree must not leak edges into unchecked-out branch: {stdout}"
    );
}

fn replay_fixture() -> (TempDir, std::path::PathBuf, Value) {
    let dir = init_repo();
    let root = dir.path();
    write_file(root,"check.cjs",b"const f=require('fs'); if(f.existsSync('src/core/a.ts')&&!f.existsSync('src/types/inv.ts'))process.exit(1)");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);
    git(root, &["checkout", "-b", "feature"]);
    write_file(
        root,
        "src/types/inv.ts",
        b"export interface Inv { id: string }\n",
    );
    write_file(
        root,
        "src/core/a.ts",
        b"import {Inv} from '../types/inv';\nexport const get=(i:Inv)=>i.id;\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "target"]);
    let path = root.join("saved.json");
    let (rc, stdout, err) = run_diffslice(
        root,
        &[
            "--json",
            "plan",
            "main..feature",
            "--max-loc",
            "1",
            "--verify-cmd",
            "node check.cjs",
            "--save-plan",
            path.to_str().unwrap(),
        ],
    );
    assert_eq!(rc, 0, "{stdout} {err}");
    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["schema_version"], 2);
    assert_eq!(saved["report"]["slices"].as_array().unwrap().len(), 2);
    (dir, path, saved)
}

#[test]
fn r01_r03_reject_invalid_saved_boundaries_and_discard_history() {
    let (dir, path, original) = replay_fixture();
    let root = dir.path();
    let refs = git(root, &["show-ref"]);
    let index = git(root, &["write-tree"]);
    for mutation in [
        "reverse",
        "version",
        "repeat",
        "empty",
        "missing",
        "mismatch",
        "dictionary",
        "title",
    ] {
        let mut plan = original.clone();
        let slices = plan["report"]["slices"].as_array_mut().unwrap();
        match mutation {
            "reverse" => slices.reverse(),
            "version" => plan["schema_version"] = 123.into(),
            "repeat" => {
                let id = slices[0]["unit_ids"][0].clone();
                slices[1]["unit_ids"].as_array_mut().unwrap().push(id);
            }
            "empty" => slices[0]["unit_ids"] = serde_json::json!([]),
            "missing" => {
                slices.pop();
            }
            "mismatch" => plan["range"]["base_tree"] = plan["range"]["target_tree"].clone(),
            "dictionary" => plan["analysis"]["unit_keys"][0] = "stale".into(),
            "title" => slices[0]["custom_title"] = "a\nb".into(),
            _ => unreachable!(),
        }
        fs::write(&path, serde_json::to_vec(&plan).unwrap()).unwrap();
        let (rc, out, err) = run_diffslice(
            root,
            &[
                "--json",
                "apply",
                "--from-plan",
                path.to_str().unwrap(),
                "--no-verify",
            ],
        );
        assert_eq!(rc, 4, "{mutation}: {out} {err}");
        assert_eq!(git(root, &["show-ref"]), refs);
        assert_eq!(git(root, &["write-tree"]), index);
    }
    let mut stale = original.clone();
    stale["report"]["oracle_runs"] = 135.into();
    stale["report"]["slices"][0]["custom_title"] = "feat: invoice".into();
    fs::write(&path, serde_json::to_vec(&stale).unwrap()).unwrap();
    let (rc, out, err) = run_diffslice(
        root,
        &[
            "--json",
            "apply",
            "--from-plan",
            path.to_str().unwrap(),
            "--no-verify",
            "--dry-run",
        ],
    );
    assert_eq!(rc, 0, "{err} {out}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["report"]["oracle_runs"], 0);
    assert_eq!(v["report"]["slices"][0]["verified"], false);
    assert_eq!(v["report"]["slices"][0]["custom_title"], "feat: invoice");
    let (rc, _, _) = run_diffslice(
        root,
        &[
            "apply",
            "--from-plan",
            path.to_str().unwrap(),
            "--verify-cmd",
            "node -e \"process.exit(1)\"",
        ],
    );
    assert_eq!(rc, 2);
    assert_eq!(git(root, &["show-ref"]), refs);
}

#[test]
fn r10_r11_r12_verify_cli_precedence_and_static_comparison() {
    let (dir, _, _) = replay_fixture();
    let root = dir.path();
    write_file(
        root,
        ".diffslice.toml",
        b"no_verify = true\nverify_cmd = 'node -e \"process.exit(1)\"'\n",
    );
    for args in [
        &["--json", "plan", "HEAD..HEAD"][..],
        &["plan", "HEAD..HEAD", "--format", "json"],
        &["plan", "HEAD..HEAD", "--format=json"],
    ] {
        let (rc, out, err) = run_diffslice(root, args);
        assert_eq!(rc, 2, "{out} {err}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["error"]["kind"], "empty_diff");
    }
    let (rc, out, err) = run_diffslice(
        root,
        &[
            "verify",
            "main",
            "feature",
            "--verify-cmd",
            "node check.cjs",
        ],
    );
    assert_eq!(rc, 0, "{out} {err}");
    let (rc, _, _) = run_diffslice(
        root,
        &[
            "verify",
            "main",
            "feature",
            "feature",
            "--strict",
            "--verify-cmd",
            "node check.cjs",
        ],
    );
    assert_ne!(rc, 0);
    let (rc, out, err) = run_diffslice(root, &["plan", "main..feature", "--compare", "--json"]);
    assert_eq!(rc, 0, "{out} {err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["result"], "static");
    assert_eq!(
        v["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["strategies"].as_array().unwrap().len())
            .sum::<usize>(),
        3
    );
}
