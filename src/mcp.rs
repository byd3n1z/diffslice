use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::analysis::graph::DependencyGraph;
use crate::config::{RepoConfig, RuntimeConfig, Strategy};
use crate::emit::commits::emit_commits;
use crate::emit::git_stack::emit_git_stack;
use crate::emit::restack::{RestackOptions, run_restack};
use crate::emit::{EmitMode, EmitOptions, run_undo_preview};
use crate::error::{DiffSliceError, Result};
use crate::explain::{
    build_explain_report, render_explain_dot, render_explain_mermaid, render_explain_text,
};
use crate::git::diff::extract_file_diffs;
use crate::git::{GitRepo, RangeOptions};

use crate::output::PlanOutput;
use crate::planner::absorb::{AbsorbOptions, run_absorb};

use crate::planner::partition::initial_partition_with_owners;

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Run the built-in pure-Rust Model Context Protocol (MCP) JSON-RPC 2.0 server over stdio.
/// Never writes non-protocol output to stdout; compatible with Cursor, VS Code Copilot, Zed,
/// Windsurf, Claude Desktop, Cline, and Roo Code.
pub fn run_mcp_stdio_server() -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    run_mcp_loop(&mut reader, &mut writer)
}

/// Testable protocol loop accepting arbitrary `BufRead` / `Write` streams.
pub fn run_mcp_loop<R: BufRead, W: Write>(reader: &mut R, writer: &mut W) -> Result<()> {
    let mut session = Session::default();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                writeln!(writer, "{err_resp}")?;
                writer.flush()?;
                continue;
            }
        };

        if let Some(resp) = respond(&mut session, &req) {
            writeln!(writer, "{resp}")?;
            writer.flush()?;
        }
    }
    Ok(())
}

pub fn handle_jsonrpc_message(req: &Value) -> Option<Value> {
    respond(&mut Session::default(), req)
}
fn respond(session: &mut Session, req: &Value) -> Option<Value> {
    // Notifications (no `id`) must not receive a JSON-RPC response.
    let id = req.get("id").cloned()?;
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "diffslice",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        })),
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": tool_definitions() }
        })),
        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or(Value::Null);
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let result = match dispatch_tool(session, name, &args) {
                Ok(text) => json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                }),
                Err(err) => json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&err.to_json_envelope())
                            .unwrap_or_else(|_| err.to_string())
                    }],
                    "isError": true
                }),
            };
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            }))
        }
        _ => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {method}")
            }
        })),
    }
}

/// Keep exactly one pending preview, scoped to this connection. Never persist approvals.
#[derive(Default)]
struct Session {
    pending: Option<Preview>,
    sequence: u64,
    ids: std::hash::RandomState,
}

struct Preview {
    id: String,
    at: std::time::Instant,
    inputs: Inputs,
    result: Value,
}

#[derive(PartialEq)]
struct Inputs {
    name: String,
    args: Value,
    root: PathBuf,
    head: String,
    branch: Vec<u8>,
    refs: Vec<u8>,
    index: Vec<u8>,
    config: Option<Vec<u8>>,
    git_policy: Vec<u8>,
    tracked_worktree: Option<String>,
}

fn invalid(message: impl Into<String>) -> DiffSliceError {
    DiffSliceError::Config(message.into())
}

const TTL: std::time::Duration = std::time::Duration::from_secs(120);

impl Inputs {
    fn capture(repo: &GitRepo, name: &str, args: &Value) -> Result<Self> {
        let mut args = args.clone();
        for k in ["dry_run", "preview_id", "confirm"] {
            args.as_object_mut().unwrap().remove(k);
        }
        let config = match std::fs::read(repo.root.join(".diffslice.toml")) {
            Ok(v) => Some(v),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        // In addition to exact plan trees, detect staged changes even when HEAD is unchanged.
        let head = repo.rev_parse("HEAD")?;
        // Signing and author identity can change the proposed commits independently
        // of .diffslice.toml. Keep only the relevant settings, never credentials.
        let policy = repo.git_readonly(&[
            "config", "--null", "--get-regexp",
            r"^(user\.(name|email|signingkey)|commit\.gpgsign|gpg\..*|core\.(hookspath|attributesfile|autocrlf|filemode))$",
        ])?;
        if !policy.status.success() && policy.status.code() != Some(1) {
            return Err(invalid("Cannot inspect Git identity and signing policy."));
        }
        let tracked_worktree = if args["uncommitted"] == true
            || (name == "diffslice_absorb" && args["staged"] != true)
        {
            let tree = repo.rev_parse("HEAD^{tree}")?;
            Some(
                repo.snapshot_working_tree(&tree, args["no_untracked"] == true, &[])?
                    .0,
            )
        } else {
            None
        };
        Ok(Self {
            root: repo.root.canonicalize()?,
            name: name.to_string(),
            args,
            head,
            tracked_worktree,
            config,
            git_policy: policy.stdout,
            branch: repo.git_readonly_bytes(&["rev-parse", "--abbrev-ref", "HEAD"])?,
            refs: repo
                .git_readonly_bytes(&["for-each-ref", "--format=%(refname) %(objectname)"])?,
            index: repo.git_readonly_bytes(&["ls-files", "--stage", "-z"])?,
        })
    }
}

impl Session {
    fn consume(&mut self, id: &Value) -> Result<Preview> {
        self.pending
            .take()
            .filter(|p| id.as_str() == Some(&p.id) && p.at.elapsed() < TTL)
            .ok_or_else(|| invalid("Missing, expired or already consumed preview_id. Preview again with dry_run: true."))
    }

    fn save(&mut self, inputs: Inputs, result: Value) -> Value {
        use std::hash::BuildHasher;
        self.sequence += 1;
        let id = format!(
            "pv-{:016x}-{}",
            self.ids.hash_one(self.sequence),
            self.sequence
        );
        let mut visible = result.clone();
        visible["preview_id"] = json!(id);
        visible["expires_in_sec"] = json!(TTL.as_secs());
        self.pending = Some(Preview {
            id,
            at: std::time::Instant::now(),
            inputs,
            result: decision(&result),
        });
        visible
    }
}

// Compare the reviewed actions and trees; real commit IDs and timings can vary between calls.
fn decision(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(decision).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "duration_ms" | "elapsed_ms" | "new_commit"))
                .map(|(k, v)| (k.clone(), decision(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn definition(name: &str, description: &str, fields: &str) -> Value {
    let mut props = json!({"repo":{"type":"string"}});
    for key in fields.split_ascii_whitespace() {
        props[key] = match key {
            "dry_run" | "confirm" | "force" | "staged" | "uncommitted" | "no_untracked"
            | "split_new_files" | "respect_codeowners" | "base_owners" | "colocate_tests" => {
                json!({"type":"boolean"})
            }
            "no_verify" => {
                json!({"type":"boolean","default":true,"description":"Static by default. Set false only for a trusted repo configured by the server operator."})
            }
            "exclude" | "layers" | "assign" => json!({"type":"array","items":{"type":"string"}}),
            "max_loc" | "max_slices" | "jobs" => json!({"type":"integer","minimum":1}),
            "emit" => json!({"type":"string","enum":["git-stack","commits"]}),
            "format" => json!({"type":"string","enum":["json","text","dot","mermaid"]}),
            "strategy" => json!({"type":"string","enum":["balanced","review","compact"]}),
            "owner_policy" => json!({"type":"string","enum":["soft","strict"]}),
            _ => json!({"type":"string"}),
        };
    }
    let mut description = description.to_string();
    if !props["confirm"].is_null() {
        description.push_str(" First use dry_run:true. After approval send identical inputs with dry_run:false, confirm:true and the single-use preview_id within 120s.");
        if !props["no_verify"].is_null() {
            description.push_str(" Explicit no_verify:true is required for static writes.");
        }
    }
    json!({"name":name,"description":description,"inputSchema":{"type":"object","additionalProperties":false,"properties":props}})
}

pub fn tool_definitions() -> Value {
    let plan = "range uncommitted staged no_untracked exclude max_loc max_slices split_new_files respect_codeowners base_owners colocate_tests strategy owner_policy";
    let write = "dry_run confirm preview_id";
    Value::Array(vec![
        definition(
            "diffslice_plan",
            "Analyze a Git range, index or working tree and report slice integrity and verification.",
            &format!("{plan} no_verify jobs"),
        ),
        definition(
            "diffslice_explain",
            "Explain the static dependency graph, ordering and groups.",
            &format!("{plan} path format"),
        ),
        definition(
            "diffslice_apply",
            "Create local branches or commits.",
            &format!("{plan} no_verify jobs emit prefix branch force {write}"),
        ),
        definition(
            "diffslice_absorb",
            "Route review changes into the owning layers.",
            &format!("prefix layers staged no_untracked exclude assign no_verify {write}"),
        ),
        definition(
            "diffslice_restack",
            "Replay local stack layers.",
            &format!("prefix layers onto no_verify {write}"),
        ),
        definition(
            "diffslice_undo",
            "Undo the latest local stack operation.",
            &format!("force {write}"),
        ),
    ])
}

// Validate against the same narrow schema advertised by tools/list.
fn validate_arguments(name: &str, args: &Value) -> Result<()> {
    let defs = tool_definitions();
    let def = defs
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == name)
        .ok_or_else(|| invalid("unknown MCP tool"))?;
    let props = &def["inputSchema"]["properties"];
    for (k, v) in args
        .as_object()
        .ok_or_else(|| invalid("expected a JSON object"))?
    {
        let field = &props[k];
        let valid = match field["type"].as_str() {
            Some("string") => v.as_str().is_some_and(|s| {
                !s.trim().is_empty()
                    && !s.contains('\0')
                    && field["enum"].as_array().is_none_or(|a| a.contains(v))
            }),
            Some("boolean") => v.is_boolean(),
            Some("integer") => v
                .as_u64()
                .is_some_and(|u| u > 0 && usize::try_from(u).is_ok()),
            Some("array") => v.as_array().is_some_and(|a| {
                a.iter().all(|v| {
                    v.as_str()
                        .is_some_and(|s| !s.trim().is_empty() && !s.contains('\0'))
                })
            }),
            _ => false,
        };
        if !valid {
            return Err(invalid(format!("invalid or unsupported argument: {k}")));
        }
    }
    if args["staged"] == true && args["uncommitted"] == true {
        return Err(invalid("cannot combine staged and uncommitted"));
    }
    if args["respect_codeowners"] == false && !args["owner_policy"].is_null() {
        return Err(invalid("owner_policy requires CODEOWNERS processing"));
    }
    if args["no_untracked"] == true
        && args["uncommitted"] != true
        && (name != "diffslice_absorb" || args["staged"] == true)
    {
        return Err(invalid("no_untracked requires working-tree mode"));
    }
    if !args["branch"].is_null() && args["emit"] != "commits" {
        return Err(invalid("branch requires emit=commits"));
    }
    if args["dry_run"] == true && (args["confirm"] == true || !args["preview_id"].is_null()) {
        return Err(invalid("preview does not accept confirmation"));
    }
    Ok(())
}

fn array(args: &Value, key: &str) -> Vec<String> {
    args[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn configure(repo: &GitRepo, args: &Value) -> Result<RuntimeConfig> {
    let mut cfg = RepoConfig::load_from_repo(&repo.root)?.into_runtime();
    cfg.no_verify = args["no_verify"] != false;
    let trusted = std::env::var_os("DIFFSLICE_MCP_TRUSTED_REPO")
        .and_then(|s| PathBuf::from(s).canonicalize().ok())
        .is_some_and(|p| repo.root.canonicalize().is_ok_and(|r| p == r));
    if !cfg.no_verify && !trusted {
        return Err(invalid(
            "verification requires DIFFSLICE_MCP_TRUSTED_REPO set to the exact repository root by the server operator",
        ));
    }
    if !trusted {
        cfg.link_paths.clear();
    }
    if let Some(v) = args["max_loc"].as_u64() {
        cfg.max_loc = v as usize
    }
    if let Some(v) = args["max_slices"].as_u64() {
        cfg.max_slices = v as usize
    }
    if let Some(v) = args["jobs"].as_u64() {
        cfg.jobs = v as usize
    }
    if let Some(v) = args["respect_codeowners"].as_bool() {
        cfg.respect_codeowners = v;
        if !v {
            cfg.strict_owners = false;
        }
    }
    if let Some(v) = args["split_new_files"].as_bool() {
        cfg.split_new_files = v
    }
    if let Some(v) = args["colocate_tests"].as_bool() {
        cfg.colocate_tests = v
    }
    if let Some(v) = args["owner_policy"].as_str() {
        cfg.strict_owners = v == "strict";
        cfg.respect_codeowners = true;
    }
    if let Some(v) = args["base_owners"].as_bool() {
        cfg.base_owners = v;
    }
    if let Some(v) = args["strategy"].as_str() {
        cfg.strategy = match v {
            "review" => Strategy::Review,
            "compact" => Strategy::Compact,
            _ => Strategy::Balanced,
        };
    }
    Ok(cfg)
}
fn open_repo(args: &Value) -> Result<GitRepo> {
    let dir = match args.get("repo").and_then(Value::as_str) {
        Some(p) if !p.trim().is_empty() => PathBuf::from(p),
        _ => std::env::current_dir()?,
    };
    GitRepo::discover(&dir)
}

fn serialize(data: impl serde::Serialize) -> Result<Value> {
    serde_json::to_value(data).map_err(|e| DiffSliceError::Environment(e.to_string()))
}

fn dispatch_tool(session: &mut Session, name: &str, args: &Value) -> Result<String> {
    validate_arguments(name, args)?;
    let writes = !matches!(name, "diffslice_plan" | "diffslice_explain");
    let dry_run = args["dry_run"] == true;
    let pending = if writes && !dry_run {
        if args["confirm"] != true {
            return Err(invalid(
                "Preview with dry_run: true, obtain approval, then provide confirm: true and the returned preview_id.",
            ));
        }
        let p = session.consume(&args["preview_id"])?;
        if name != "diffslice_undo" && args["no_verify"].is_null() {
            return Err(invalid(
                "Static writes require explicit no_verify: true on both preview and confirmation.",
            ));
        }
        Some(p)
    } else {
        if writes {
            session.pending = None;
        }
        None
    };
    let repo = open_repo(args)?;
    let inputs = if writes {
        Some(Inputs::capture(&repo, name, args)?)
    } else {
        None
    };
    if pending
        .as_ref()
        .is_some_and(|p| Some(&p.inputs) != inputs.as_ref())
    {
        return Err(invalid(
            "Stale preview: repository, source, refs, configuration or arguments changed. Preview again.",
        ));
    }
    let cfg = configure(&repo, args)?;
    let exclude = array(args, "exclude");
    let layers = array(args, "layers");
    let assign = array(args, "assign");
    let prefix = args["prefix"].as_str();
    let force = args["force"] == true;
    let mut stage = |dry_run| match name {
        "diffslice_restack" => serialize(run_restack(
            &repo,
            RestackOptions {
                prefix,
                explicit_layers: &layers,
                onto: args["onto"].as_str(),
                dry_run,
                gpg_sign: cfg.gpg_sign,
                cfg: &cfg,
            },
        )?),
        "diffslice_absorb" => serialize(run_absorb(
            &repo,
            AbsorbOptions {
                prefix,
                explicit_layers: &layers,
                assign: &assign,
                staged: args["staged"] == true,
                no_untracked: args["no_untracked"] == true,
                excludes: &exclude,
                dry_run,
                gpg_sign: cfg.gpg_sign,
                cfg: &cfg,
            },
        )?),
        "diffslice_undo" => serialize(run_undo_preview(&repo, force, dry_run)?),
        _ => Err(invalid("unsupported stack operation")),
    };

    let authorize = |action: &mut dyn FnMut(bool) -> Result<Value>| -> Result<String> {
        let preview = action(true)?;
        let inputs = inputs.ok_or_else(|| invalid("expected a mutating operation"))?;
        if inputs != Inputs::capture(&repo, name, args)? {
            return Err(invalid("Repository changed during preview. Preview again."));
        }
        if let Some(p) = pending {
            if p.at.elapsed() >= TTL || decision(&preview) != p.result {
                return Err(invalid(
                    "The preview expired or the planned result changed. Preview again.",
                ));
            }
            Ok(action(false)?.to_string())
        } else {
            Ok(session.save(inputs, preview).to_string())
        }
    };
    if !matches!(
        name,
        "diffslice_plan" | "diffslice_explain" | "diffslice_apply"
    ) {
        return authorize(&mut stage);
    }
    let range = repo.resolve_range(&RangeOptions {
        range: args["range"].as_str(),
        uncommitted: args["uncommitted"] == true,
        staged: args["staged"] == true,
        no_untracked: args["no_untracked"] == true,
        excludes: &exclude,
    })?;
    if name == "diffslice_explain" {
        let file_diffs = extract_file_diffs(&repo, &range.base_tree, &range.target_tree)?;
        let dag = DependencyGraph::build(&repo, &range, &file_diffs, &cfg)?;
        let slices = initial_partition_with_owners(&repo.root, &dag, &cfg);
        let path = args["path"].as_str();
        return Ok(match args["format"].as_str() {
            Some("text") => render_explain_text(&build_explain_report(&dag, &slices, path)),
            Some("mermaid") => render_explain_mermaid(&dag, &slices, path),
            Some("dot") => render_explain_dot(&dag, &slices, path),
            _ => serialize(build_explain_report(&dag, &slices, path))?.to_string(),
        });
    }
    let (total_files, dag, report) = crate::engine::plan(&repo, &range, &cfg)?;
    let output = |emit: Option<&crate::emit::EmitResult>| {
        serialize(PlanOutput {
            range: &range,
            total_files,
            total_units: dag.units.len(),
            graph_edges: dag.edge_count,
            report: &report,
            emit,
        })
    };
    if name == "diffslice_plan" {
        return Ok(output(None)?.to_string());
    }
    let prefix = prefix.unwrap_or(&cfg.branch_prefix);
    authorize(&mut |dry_run| {
        if !dry_run {
            crate::engine::write_allowed(&report, args["no_verify"] == true)?;
        }
        let opts = EmitOptions {
            prefix: prefix.to_string(),
            branch: args["branch"].as_str().map(str::to_owned),
            dry_run,
            force,
            prune_prefix: false,
            submit: false,
            open_ready: false,
            commit_style: cfg.commit_style,
            title_prefix: cfg.title_prefix.clone(),
            signoff: cfg.signoff,
            gpg_sign: cfg.gpg_sign,
            trailers: cfg.trailers.clone(),
        };
        let res = if args["emit"] == "commits" {
            let branch = opts
                .branch
                .clone()
                .unwrap_or_else(|| format!("{}/stacked", prefix.trim_end_matches('/')));
            emit_commits(&repo, &range, Some(&dag), &report.slices, &branch, &opts)?
        } else {
            emit_git_stack(
                &repo,
                &range,
                Some(&dag),
                &report.slices,
                &opts,
                EmitMode::GitStack,
            )?
        };
        output(Some(&res))
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_expire_and_cannot_cross_sessions() {
        let inputs = Inputs {
            name: "diffslice_undo".into(),
            args: json!({}),
            root: PathBuf::new(),
            head: String::new(),
            branch: vec![],
            refs: vec![],
            index: vec![],
            config: None,
            git_policy: vec![],
            tracked_worktree: None,
        };
        let mut session = Session::default();
        let preview = session.save(inputs, json!({}));
        let id = &preview["preview_id"];
        assert!(Session::default().consume(id).is_err());
        session.pending.as_mut().unwrap().at -= TTL;
        assert!(session.consume(id).is_err());
        assert!(session.pending.is_none());
    }

    #[test]
    fn mcp_initialize_tools_list_and_confirm_guard() {
        let input = "\
{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n\
{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n\
{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n\
{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"diffslice_apply\",\"arguments\":{\"dry_run\":false}}}\n";
        let mut reader = io::Cursor::new(input.as_bytes());
        let mut out = Vec::new();
        run_mcp_loop(&mut reader, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        // Notification must not emit a response -> 3 responses for IDs 1, 2, 3.
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "diffslice");
        assert!(lines[1]["result"]["tools"].as_array().unwrap().len() >= 6);
        assert_eq!(lines[2]["result"]["isError"], true);
        assert!(
            lines[2]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("confirm: true")
        );
    }
}
