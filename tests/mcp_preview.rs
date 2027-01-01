use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

#[test]
fn preview_is_tied_to_repo_args_index_and_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.name", "Demo"]);
    git(&["config", "user.email", "demo@example.invalid"]);
    git(&["config", "commit.gpgsign", "false"]);
    std::fs::write(root.join("base.md"), "content").unwrap();
    git(&["add", "base.md"]);
    git(&["commit", "-m", "base"]);
    git(&["checkout", "-b", "feature"]);
    std::fs::write(root.join("test.ts"), "export const value=42;\n").unwrap();
    git(&["add", "test.ts"]);
    git(&["commit", "-m", "target"]);
    let mut child = Command::new(env!("CARGO_BIN_EXE_diffslice"))
        .arg("mcp")
        .current_dir(root)
        .env_remove("DIFFSLICE_MCP_TRUSTED_REPO")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    {
        let mut rpc = |tool: &str, args: &Value, failure: bool| {
            let q = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":tool,"arguments":args}});
            writeln!(input, "{q}").unwrap();
            input.flush().unwrap();
            let mut line = String::new();
            output.read_line(&mut line).unwrap();
            let response: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(response["result"]["isError"], failure, "{line}");
            serde_json::from_str::<Value>(
                response["result"]["content"][0]["text"].as_str().unwrap(),
            )
            .unwrap()
        };
        let apply = "diffslice_apply";
        let mut preview = json!({
            "range":"main..HEAD","dry_run":true,"no_verify":true,"prefix":"review",
            "base_owners":true, "owner_policy":"soft", "strategy":"review",
            "split_new_files":true, "exclude":["ignored/**"]
        });
        let original = git(&["branch", "--list"]);
        for bad in [
            json!({"emit":"unknown"}),
            json!({"branch":"wrong"}),
            json!({"max_loc":"1"}),
            json!({"extra":true}),
            json!({"no_verify":false}),
        ] {
            let mut args = preview.clone();
            args.as_object_mut()
                .unwrap()
                .extend(bad.as_object().unwrap().clone());
            rpc(apply, &args, true);
        }
        let mut write = preview.clone();
        write["confirm"] = json!(true);
        write["dry_run"] = json!(false);
        rpc(apply, &write, true);
        write["preview_id"] = rpc(apply, &preview, false)["preview_id"].clone();
        write["prefix"] = json!("changed");
        rpc(apply, &write, true);
        write["prefix"] = json!("review");
        let cli = Command::new(env!("CARGO_BIN_EXE_diffslice"))
            .current_dir(root)
            .args([
                "--json",
                "plan",
                "main..HEAD",
                "--no-verify",
                "--base-owners",
                "--owner-policy",
                "soft",
                "--strategy",
                "review",
                "--split-new-files",
                "--exclude",
                "ignored/**",
            ])
            .output()
            .unwrap();
        assert!(
            cli.status.success(),
            "{}",
            String::from_utf8_lossy(&cli.stderr)
        );
        let plan: Value = serde_json::from_slice(&cli.stdout).unwrap();
        let shown = rpc(apply, &preview, false);
        for key in [
            "plan_id",
            "slices",
            "target_tree_sha",
            "evidence",
            "metrics",
        ] {
            assert!(!plan["report"][key].is_null(), "{key}");
            assert_eq!(plan["report"][key], shown["report"][key], "{key}");
        }
        write["preview_id"] = shown["preview_id"].clone();
        std::fs::write(root.join(".diffslice.toml"), "max_loc = 99\n").unwrap();
        rpc(apply, &write, true);
        write["preview_id"] = rpc(apply, &preview, false)["preview_id"].clone();
        std::fs::write(root.join("staged"), "now staged").unwrap();
        git(&["add", "staged"]);
        rpc(apply, &write, true);
        assert_eq!(original, git(&["branch", "--list"]));
        write["preview_id"] = rpc(apply, &preview, false)["preview_id"].clone();
        let value = rpc(apply, &write, false);
        assert_eq!(value["emit"]["dry_run"], false);
        assert!(git(&["branch", "--list"]).contains("review/"));
        rpc(apply, &write, true);
        preview = json!({"dry_run":true});
        let undo = rpc("diffslice_undo", &preview, false);
        rpc(
            "diffslice_undo",
            &json!({"confirm":true,"preview_id":undo["preview_id"]}),
            false,
        );
        assert_eq!(original, git(&["branch", "--list"]));
    }
    drop(input);
    assert!(child.wait().unwrap().success());
}
