//! First-run commands. No provider mutation or implicit check execution.
use super::{DiffSliceError, GitRepo, Result, engine, insights, print_json, stack};
use diffslice::config::{RuntimeConfig, Strategy};
use serde_json::{Value, json};
use std::{
    io::{self, IsTerminal, Write},
    num::NonZeroUsize,
    path::Path,
    process::Command,
};

fn config(msg: impl Into<String>) -> DiffSliceError {
    DiffSliceError::Config(msg.into())
}
fn save_new(path: &Path, text: &str) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?;
    tmp.write_all(text.as_bytes())?;
    tmp.flush()?;
    tmp.persist_noclobber(path).map_err(|e| {
        config(format!(
            "Cannot create {} without overwriting: {}",
            path.display(),
            e.error
        ))
    })?;
    Ok(())
}

fn ask<T: std::str::FromStr + std::fmt::Display>(label: &str, default: T) -> Result<T> {
    print!("{label} [{default}] ");
    io::stdout().flush()?;
    let mut line = String::new();
    if io::stdin().read_line(&mut line)? == 0 {
        return Err(config("Input cancelled"));
    }
    if line.trim().is_empty() {
        Ok(default)
    } else {
        line.trim()
            .parse()
            .map_err(|_| config(format!("Invalid value for {label}")))
    }
}

pub fn init(
    repo: &GitRepo,
    strategy: Option<Strategy>,
    loc: Option<NonZeroUsize>,
    count: Option<NonZeroUsize>,
    yes: bool,
    dry: bool,
    json_mode: bool,
) -> Result<()> {
    let path = repo.root.join(".diffslice.toml");
    if !dry && path.symlink_metadata().is_ok() {
        return Err(config(
            ".diffslice.toml already exists. Use init --dry-run to compare defaults.",
        ));
    }
    if !yes && !io::stdin().is_terminal() {
        return Err(config("Use init --yes for noninteractive setup"));
    }
    let defaults = RuntimeConfig::default();
    let ask_limit = |value: Option<NonZeroUsize>, fallback: usize, label: &str| -> Result<usize> {
        if let Some(v) = value {
            Ok(v.get())
        } else if yes {
            Ok(fallback)
        } else {
            Ok(ask(label, NonZeroUsize::new(fallback).unwrap())?.get())
        }
    };
    let strategy = if strategy.is_none() && !yes {
        let name = ask(
            "Strategy (balanced, review, compact)",
            String::from("balanced"),
        )?;
        <Strategy as clap::ValueEnum>::from_str(&name, true).map_err(config)?
    } else {
        strategy.unwrap_or_default()
    };
    let loc = ask_limit(loc, defaults.max_loc, "Lines per slice (soft target)")?;
    let count = ask_limit(count, defaults.max_slices, "Maximum slices")?;
    let body = format!(
        "# DiffSlice planning preferences\nstrategy = {}\nmax_loc = {loc}\nmax_slices = {count}\n",
        json!(strategy)
    );
    if !dry {
        save_new(&path, &body)?
    }
    if json_mode {
        print_json(&json!({"path":path,"written":!dry,"config":body}))
    } else {
        if dry {
            print!("{body}")
        } else {
            println!(
                "Created {}\nNext: diffslice plan --staged --no-verify",
                path.display()
            )
        }
        Ok(())
    }
}

pub fn demo(html: Option<&Path>, json_mode: bool) -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let root = scratch.path();
    let run = |program: &Path, args: &[&str]| -> Result<Vec<u8>> {
        let mut cmd = Command::new(program);
        for (key, _) in std::env::vars_os() {
            if key
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("GIT_")
            {
                cmd.env_remove(key);
            }
        }
        let out = cmd
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("empty-global-config"))
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(args)
            .output()?;
        if !out.status.success() {
            return Err(DiffSliceError::Environment(format!(
                "Demo {} failed: {} {}",
                args[0],
                String::from_utf8_lossy(&out.stderr),
                String::from_utf8_lossy(&out.stdout)
            )));
        }
        Ok(out.stdout)
    };
    let git = |args: &[&str]| run(Path::new("git"), args);
    git(&["init", "-q", "-b", "main", "--template="])?;
    git(&["config", "user.name", "DiffSlice Demo"])?;
    git(&["config", "user.email", "demo@example.invalid"])?;
    git(&["commit", "-qm", "Initial state", "--allow-empty"])?;
    git(&["checkout", "-qb", "feature"])?;
    for (path, text) in [
        (
            "src/types/invoice.ts",
            "export interface Invoice { amount: number }\n",
        ),
        (
            "src/core/calc.ts",
            "import { Invoice } from '../types/invoice';\nexport const total = (i: Invoice) => i.amount;\n",
        ),
        ("docs/invoice.md", "Invoice totals\n"),
    ] {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap())?;
        std::fs::write(file, text)?;
    }
    git(&["add", "src", "docs"])?;
    git(&["commit", "-qm", "Invoice totals"])?;
    let exe = std::env::current_exe()?;
    let plan = run(
        &exe,
        &[
            "plan",
            "main..feature",
            "--max-loc",
            "1",
            "--no-verify",
            "--save-plan",
            "invoice.json",
        ],
    )?;
    let saved = engine::read_recorded(&root.join("invoice.json"))?;
    if !saved.report.lossless_verified || saved.report.slices.len() < 2 {
        return Err(config("Expected multiple slices with matching final tree"));
    }
    if let Some(path) = html {
        save_new(path, &insights::report(&saved, true)?)?
    }
    if json_mode {
        print_json(
            &json!({"slices":saved.report.slices.len(),"tree":saved.range.target_tree,"lossless_verified":true,"verification":"static","html":html}),
        )
    } else {
        println!(
            "Invoice demo · isolated Git history · static analysis\n{}",
            String::from_utf8_lossy(&plan)
        );
        if let Some(path) = html {
            println!("Open {} to explore the dependencies.", path.display())
        }
        println!("Try your own branch: diffslice plan main..HEAD --no-verify");
        Ok(())
    }
}

pub fn recover(repo: &GitRepo, json_mode: bool) -> Result<()> {
    let dirty = !repo
        .git_readonly_text(&["status", "--porcelain=v1", "--untracked-files=normal"])?
        .is_empty();
    let branch = repo.git_readonly_text(&["branch", "--show-current"])?;
    let detached = branch.trim().is_empty();
    let conflicts = !repo.git_readonly_text(&["ls-files", "-u"])?.is_empty();
    let stacks = stack::status(repo, None)?;
    let history = stack::history(repo)?;
    let last = &history["operations"][0];
    let undo = if last.is_null() {
        None
    } else {
        Some(diffslice::emit::run_undo_preview(repo, false, true))
    };
    let mut steps = Vec::new();
    if conflicts {
        steps.push("Resolve unmerged files first. Inspect git status.")
    }
    if dirty {
        steps.push("Preserve changes before switching. Inspect git diff and git diff --cached.")
    }
    if detached {
        steps.push("Detached HEAD. Protect any local commits with a new branch before switching.")
    }
    for s in stacks["stacks"].as_array().into_iter().flatten() {
        if s["layers"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|l| l["status"] != "current")
        {
            steps.push("Stack tips differ from the registry. Inspect diffslice stack status before changing refs.");
            break;
        }
    }
    let message=match undo {
        None=>"No recorded local operation.".to_owned(),
        Some(Ok(_))=>"Preview the last local operation with diffslice undo --dry-run. Remote changes are unaffected.".to_owned(),
        Some(Err(e))=>format!("Undo blocked: {e}"),
    };
    if json_mode {
        print_json(
            &json!({"branch":branch.trim(),"detached":detached,"dirty":dirty,"conflicts":conflicts,"stacks":stacks["stacks"],"last_operation":last,"steps":steps,"undo":message}),
        )
    } else {
        println!(
            "Recovery inspection · no changes made\nCheckout: {} · {} managed stack(s)",
            if detached {
                "detached HEAD"
            } else {
                branch.trim()
            },
            stacks["stacks"].as_array().map_or(0, Vec::len)
        );
        for s in steps {
            println!("- {s}")
        }
        println!("{message}");
        Ok(())
    }
}

fn pull_request(repo: &GitRepo, slug: &str, branch: &str) -> Result<Value> {
    let mut parts = slug.split('/');
    if parts.clone().count() != 2
        || !parts.all(|s| {
            !s.is_empty()
                && s != "."
                && s != ".."
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
    {
        return Err(config("--github requires OWNER/REPO"));
    }
    let fields = "number,isCrossRepository,headRefName,headRefOid,baseRefName,state,isDraft,reviewDecision,url";
    let output = Command::new("gh")
        .current_dir(&repo.root)
        .env("GH_PROMPT_DISABLED", "1")
        .args([
            "pr", "list", "--repo", slug, "--state", "all", "--head", branch, "--limit", "100",
            "--json", fields,
        ])
        .output()
        .map_err(|err| {
            DiffSliceError::Environment(format!(
                "Cannot run gh for PR lookup: {err}. Omit --github for local mode."
            ))
        })?;
    if !output.status.success() {
        return Err(DiffSliceError::Environment(
            "Could not read PRs. Check gh auth status and repository access.".into(),
        ));
    }
    let values: Vec<Value> = serde_json::from_slice(&output.stdout)
        .map_err(|_| config("Invalid gh pr list response"))?;
    matching_pr(values, branch)
}

fn matching_pr(values: Vec<Value>, branch: &str) -> Result<Value> {
    let matches = values
        .into_iter()
        .filter(|v| v["isCrossRepository"] == false && v["headRefName"] == branch)
        .collect::<Vec<_>>();
    let mut open = matches.iter().filter(|v| v["state"] == "OPEN");
    if let Some(pr) = open.next() {
        if open.next().is_some() {
            return Err(config(format!(
                "Multiple open PRs for {branch}. Inspect their base branches."
            )));
        }
        return Ok(pr.clone());
    }
    Ok(matches
        .into_iter()
        .max_by_key(|pr| pr["number"].as_u64())
        .unwrap_or(Value::Null))
}

fn review_state(pr: &Value, base: Option<&str>, tip: &Value) -> String {
    if pr.is_null() {
        return "no matching PR".into();
    }
    let mut info = format!("#{} {}", pr["number"], pr["state"].as_str().unwrap_or("?"));
    if pr["isDraft"] == true {
        info.push_str(" draft")
    }
    if let Some(decision) = pr["reviewDecision"].as_str().filter(|s| !s.is_empty()) {
        info.push(' ');
        info.push_str(decision)
    }
    if base.is_some_and(|b| pr["baseRefName"] != b) {
        info.push_str(" [base differs]")
    }
    if tip.is_null() || &pr["headRefOid"] != tip {
        info.push_str(" [tip differs]")
    }
    info
}

pub fn dashboard(
    repo: &GitRepo,
    prefix: &str,
    github: Option<&str>,
    base: Option<&str>,
    json_mode: bool,
) -> Result<()> {
    if let Some(name) = base {
        repo.validate_branch_name(name)?
    }
    let data = stack::status(repo, Some(prefix))?;
    let state = &data["stacks"][0];
    let mut parent = base;
    let mut rows = Vec::new();
    for layer in state["layers"]
        .as_array()
        .ok_or_else(|| config("Missing layers"))?
    {
        let branch = layer["branch"]
            .as_str()
            .ok_or_else(|| config("Missing branch"))?;
        let pr = github
            .map(|slug| pull_request(repo, slug, branch))
            .transpose()?;
        let review = pr
            .as_ref()
            .map(|p| review_state(p, parent, &layer["current_tip"]));
        rows.push(json!({"layer":layer,"base":parent,"review":review,"pull_request":pr}));
        parent = Some(branch);
    }
    if json_mode {
        return print_json(
            &json!({"prefix":prefix,"base_commit":state["base_commit"],"github":github,"rows":rows}),
        );
    }
    println!("Stack {prefix} · bottom to top");
    for row in rows {
        let l = &row["layer"];
        println!(
            "{}  {} → {}  [{}] {}",
            l["index"],
            l["branch"].as_str().unwrap_or("?"),
            row["base"].as_str().unwrap_or(
                &state["base_commit"]
                    .as_str()
                    .unwrap_or("?")
                    .chars()
                    .take(12)
                    .collect::<String>()
            ),
            l["status"].as_str().unwrap_or("?"),
            row["review"].as_str().unwrap_or("")
        );
        if let Some(url) = row["pull_request"]["url"].as_str() {
            println!("   {url}")
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn github_matching_ignores_forks_and_prefers_one_open_pr() {
        let closed =
            json!({"headRefName":"feature","isCrossRepository":false,"state":"CLOSED","number":12});
        let open =
            json!({"headRefName":"feature","isCrossRepository":false,"state":"OPEN","number":9});
        let fork =
            json!({"headRefName":"feature","isCrossRepository":true,"state":"OPEN","number":14});
        assert_eq!(
            matching_pr(vec![fork, closed, open.clone()], "feature").unwrap(),
            open
        );
        assert!(matching_pr(vec![open.clone(), open], "feature").is_err());
    }
    #[test]
    fn dashboard_flags_stale_pr_and_wrong_base() {
        let pr = json!({"number":42,"headRefOid":"old","state":"OPEN","baseRefName":"main","isDraft":true});
        assert_eq!(
            review_state(&pr, Some("layer1"), &json!("new")),
            "#42 OPEN draft [base differs] [tip differs]"
        );
        assert_eq!(review_state(&pr, None, &json!("old")), "#42 OPEN draft");
        assert_eq!(
            review_state(&Value::Null, None, &Value::Null),
            "no matching PR"
        );
    }
}
