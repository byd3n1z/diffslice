use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::analysis::graph::DependencyGraph;
use crate::config::RepoConfig;
use crate::emit::commits::emit_commits;
use crate::emit::git_stack::emit_git_stack;
use crate::emit::restack::{RestackOptions, run_restack};
use crate::emit::{EmitMode, EmitOptions, run_undo};
use crate::error::{DiffSliceError, Result};
use crate::explain::{
    ExplainFormat, build_explain_report, render_explain_dot, render_explain_mermaid,
    render_explain_text,
};
use crate::git::diff::extract_file_diffs;
use crate::git::{GitRepo, RangeOptions};
use crate::oracle::select_oracles;
use crate::output::PlanOutput;
use crate::planner::absorb::{AbsorbOptions, run_absorb};
use crate::planner::converge::{ConvergeRequest, converge_and_verify};
use crate::planner::partition::initial_partition;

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

        if let Some(resp) = handle_jsonrpc_message(&req) {
            writeln!(writer, "{resp}")?;
            writer.flush()?;
        }
    }
    Ok(())
}

pub fn handle_jsonrpc_message(req: &Value) -> Option<Value> {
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
            let result = match dispatch_tool(name, &args) {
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

pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "diffslice_plan",
            "description": "Read-only: analyze a Git commit range, staged index, or uncommitted working tree, verify every slice against compiler oracles, and return the lossless stacked PR plan as JSON.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Path inside target Git repository (defaults to cwd)." },
                    "range": { "type": "string", "description": "Git range (e.g. main..HEAD)." },
                    "uncommitted": { "type": "boolean" },
                    "staged": { "type": "boolean" },
                    "no_untracked": { "type": "boolean" },
                    "max_loc": { "type": "integer" },
                    "max_slices": { "type": "integer" },
                    "verify_cmd": { "type": "string" },
                    "no_verify": { "type": "boolean" },
                    "split_new_files": { "type": "boolean" }
                }
            }
        },
        {
            "name": "diffslice_explain",
            "description": "Read-only: inspect why files/units were grouped or ordered together, detect Tarjan SCC dependency cycles, and export text, Mermaid, DOT, or JSON graphs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "range": { "type": "string" },
                    "uncommitted": { "type": "boolean" },
                    "staged": { "type": "boolean" },
                    "path": { "type": "string", "description": "Filter explanation to matching file path." },
                    "format": { "type": "string", "enum": ["json", "text", "mermaid", "dot"] }
                }
            }
        },
        {
            "name": "diffslice_apply",
            "description": "Materialize a verified, lossless PR stack into local Git branches or atomic commits. Requires confirm=true when dry_run is false (safety gate).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "range": { "type": "string" },
                    "uncommitted": { "type": "boolean" },
                    "staged": { "type": "boolean" },
                    "emit": { "type": "string", "enum": ["git-stack", "commits"] },
                    "prefix": { "type": "string" },
                    "branch": { "type": "string" },
                    "max_loc": { "type": "integer" },
                    "verify_cmd": { "type": "string" },
                    "no_verify": { "type": "boolean" },
                    "dry_run": { "type": "boolean" },
                    "force": { "type": "boolean" },
                    "confirm": { "type": "boolean", "description": "Must be true to write local Git refs (prevents accidental branch mutation)." }
                }
            }
        },
        {
            "name": "diffslice_restack",
            "description": "Rebase an active diffslice branch stack onto an updated base or amended lower slice, verifying every rebased layer with compiler oracles.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "prefix": { "type": "string" },
                    "onto": { "type": "string" },
                    "no_verify": { "type": "boolean" },
                    "dry_run": { "type": "boolean" },
                    "confirm": { "type": "boolean" }
                }
            }
        },
        {
            "name": "diffslice_absorb",
            "description": "Route uncommitted or staged review fixes into the exact earliest active stack layer that owns each file/symbol, rebasing and verifying upper layers.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "prefix": { "type": "string" },
                    "staged": { "type": "boolean" },
                    "no_verify": { "type": "boolean" },
                    "dry_run": { "type": "boolean" },
                    "confirm": { "type": "boolean" }
                }
            }
        },
        {
            "name": "diffslice_undo",
            "description": "Atomically undo the last diffslice apply/restack/absorb ref transaction recorded in .git/diffslice/last-apply.json.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "force": { "type": "boolean" },
                    "confirm": { "type": "boolean" }
                }
            }
        }
    ])
}

fn open_repo(args: &Value) -> Result<GitRepo> {
    let dir = match args.get("repo").and_then(Value::as_str) {
        Some(p) if !p.trim().is_empty() => PathBuf::from(p),
        _ => std::env::current_dir()?,
    };
    GitRepo::discover(&dir)
}

fn require_confirm(tool: &str, args: &Value, dry_run: bool) -> Result<()> {
    if dry_run {
        return Ok(());
    }
    let confirmed = args
        .get("confirm")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !confirmed {
        return Err(DiffSliceError::Config(format!(
            "`{tool}` modifies local Git refs. Present a read-only preview first (or pass `dry_run: true`), get user approval, then re-invoke with `confirm: true`."
        )));
    }
    Ok(())
}

fn dispatch_tool(name: &str, args: &Value) -> Result<String> {
    match name {
        "diffslice_plan" => {
            let repo = open_repo(args)?;
            let mut cfg = RepoConfig::load_from_repo(&repo.root)?.into_runtime();
            apply_json_cfg(args, &mut cfg);
            let range = repo.resolve_range(&RangeOptions {
                range: args.get("range").and_then(Value::as_str),
                uncommitted: args
                    .get("uncommitted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                staged: args.get("staged").and_then(Value::as_bool).unwrap_or(false),
                no_untracked: args
                    .get("no_untracked")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                excludes: &[],
            })?;
            let file_diffs = extract_file_diffs(&repo, &range.base_tree, &range.target_tree)?;
            let changed_paths: Vec<String> = file_diffs.iter().map(|f| f.path.clone()).collect();
            let dag = DependencyGraph::build(&repo, &range, &file_diffs, &cfg);
            let initial = initial_partition(&dag, &cfg);
            let (oracles, notes) =
                select_oracles(&repo.root, &dag.detected_languages, &changed_paths, &cfg);
            let report = converge_and_verify(ConvergeRequest {
                repo: &repo,
                range: &range,
                file_diffs: &file_diffs,
                dag: &dag,
                initial_slices: initial,
                oracles: &oracles,
                notes,
                cfg: &cfg,
            })?;
            let out = PlanOutput {
                range: &range,
                total_files: file_diffs.len(),
                total_units: dag.units.len(),
                graph_edges: dag.edge_count,
                report: &report,
                emit: None,
            };
            serde_json::to_string_pretty(&out)
                .map_err(|e| DiffSliceError::Environment(e.to_string()))
        }
        "diffslice_explain" => {
            let repo = open_repo(args)?;
            let mut cfg = RepoConfig::load_from_repo(&repo.root)?.into_runtime();
            apply_json_cfg(args, &mut cfg);
            let range = repo.resolve_range(&RangeOptions {
                range: args.get("range").and_then(Value::as_str),
                uncommitted: args
                    .get("uncommitted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                staged: args.get("staged").and_then(Value::as_bool).unwrap_or(false),
                no_untracked: false,
                excludes: &[],
            })?;
            let file_diffs = extract_file_diffs(&repo, &range.base_tree, &range.target_tree)?;
            let dag = DependencyGraph::build(&repo, &range, &file_diffs, &cfg);
            let slices = initial_partition(&dag, &cfg);
            let filter_path = args.get("path").and_then(Value::as_str);
            let fmt = match args.get("format").and_then(Value::as_str).unwrap_or("json") {
                "text" => ExplainFormat::Text,
                "mermaid" => ExplainFormat::Mermaid,
                "dot" => ExplainFormat::Dot,
                _ => ExplainFormat::Json,
            };
            match fmt {
                ExplainFormat::Json => {
                    let rep = build_explain_report(&dag, &slices, filter_path);
                    serde_json::to_string_pretty(&rep)
                        .map_err(|e| DiffSliceError::Environment(e.to_string()))
                }
                ExplainFormat::Text => {
                    let rep = build_explain_report(&dag, &slices, filter_path);
                    Ok(render_explain_text(&rep))
                }
                ExplainFormat::Mermaid => Ok(render_explain_mermaid(&dag, &slices, filter_path)),
                ExplainFormat::Dot => Ok(render_explain_dot(&dag, &slices, filter_path)),
            }
        }
        "diffslice_apply" => {
            let dry_run = args
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            require_confirm("diffslice_apply", args, dry_run)?;
            let repo = open_repo(args)?;
            let mut cfg = RepoConfig::load_from_repo(&repo.root)?.into_runtime();
            apply_json_cfg(args, &mut cfg);
            let range = repo.resolve_range(&RangeOptions {
                range: args.get("range").and_then(Value::as_str),
                uncommitted: args
                    .get("uncommitted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                staged: args.get("staged").and_then(Value::as_bool).unwrap_or(false),
                no_untracked: args
                    .get("no_untracked")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                excludes: &[],
            })?;
            let file_diffs = extract_file_diffs(&repo, &range.base_tree, &range.target_tree)?;
            let changed_paths: Vec<String> = file_diffs.iter().map(|f| f.path.clone()).collect();
            let dag = DependencyGraph::build(&repo, &range, &file_diffs, &cfg);
            let initial = initial_partition(&dag, &cfg);
            let (oracles, notes) =
                select_oracles(&repo.root, &dag.detected_languages, &changed_paths, &cfg);
            let report = converge_and_verify(ConvergeRequest {
                repo: &repo,
                range: &range,
                file_diffs: &file_diffs,
                dag: &dag,
                initial_slices: initial,
                oracles: &oracles,
                notes,
                cfg: &cfg,
            })?;
            let prefix = args
                .get("prefix")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| cfg.branch_prefix.clone());
            let emit_opts = EmitOptions {
                prefix: prefix.clone(),
                branch: args
                    .get("branch")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                dry_run,
                force: args.get("force").and_then(Value::as_bool).unwrap_or(false),
                prune_prefix: false,
                submit: false,
                open_ready: false,
                commit_style: cfg.commit_style,
                title_prefix: cfg.title_prefix.clone(),
                signoff: cfg.signoff,
                gpg_sign: cfg.gpg_sign,
                trailers: cfg.trailers.clone(),
            };
            let emit_res = match args
                .get("emit")
                .and_then(Value::as_str)
                .unwrap_or("git-stack")
            {
                "commits" => {
                    let br = emit_opts
                        .branch
                        .clone()
                        .unwrap_or_else(|| format!("{}/stacked", prefix.trim_end_matches('/')));
                    emit_commits(&repo, &range, Some(&dag), &report.slices, &br, &emit_opts)?
                }
                _ => emit_git_stack(
                    &repo,
                    &range,
                    Some(&dag),
                    &report.slices,
                    &emit_opts,
                    EmitMode::GitStack,
                )?,
            };
            let out = PlanOutput {
                range: &range,
                total_files: file_diffs.len(),
                total_units: dag.units.len(),
                graph_edges: dag.edge_count,
                report: &report,
                emit: Some(&emit_res),
            };
            serde_json::to_string_pretty(&out)
                .map_err(|e| DiffSliceError::Environment(e.to_string()))
        }
        "diffslice_restack" => {
            let dry_run = args
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            require_confirm("diffslice_restack", args, dry_run)?;
            let repo = open_repo(args)?;
            let mut cfg = RepoConfig::load_from_repo(&repo.root)?.into_runtime();
            apply_json_cfg(args, &mut cfg);
            let res = run_restack(
                &repo,
                RestackOptions {
                    prefix: args.get("prefix").and_then(Value::as_str),
                    explicit_layers: &[],
                    onto: args.get("onto").and_then(Value::as_str),
                    dry_run,
                    gpg_sign: cfg.gpg_sign,
                    cfg: &cfg,
                },
            )?;
            serde_json::to_string_pretty(&res)
                .map_err(|e| DiffSliceError::Environment(e.to_string()))
        }
        "diffslice_absorb" => {
            let dry_run = args
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            require_confirm("diffslice_absorb", args, dry_run)?;
            let repo = open_repo(args)?;
            let mut cfg = RepoConfig::load_from_repo(&repo.root)?.into_runtime();
            apply_json_cfg(args, &mut cfg);
            let res = run_absorb(
                &repo,
                AbsorbOptions {
                    prefix: args.get("prefix").and_then(Value::as_str),
                    explicit_layers: &[],
                    staged: args.get("staged").and_then(Value::as_bool).unwrap_or(false),
                    no_untracked: true,
                    excludes: &[],
                    dry_run,
                    gpg_sign: cfg.gpg_sign,
                    cfg: &cfg,
                },
            )?;
            serde_json::to_string_pretty(&res)
                .map_err(|e| DiffSliceError::Environment(e.to_string()))
        }
        "diffslice_undo" => {
            require_confirm("diffslice_undo", args, false)?;
            let repo = open_repo(args)?;
            let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
            let res = run_undo(&repo, force)?;
            serde_json::to_string_pretty(&res)
                .map_err(|e| DiffSliceError::Environment(e.to_string()))
        }
        other => Err(DiffSliceError::Config(format!(
            "unknown MCP tool `{other}`"
        ))),
    }
}

fn apply_json_cfg(args: &Value, cfg: &mut crate::config::RuntimeConfig) {
    if let Some(v) = args.get("max_loc").and_then(Value::as_u64) {
        cfg.max_loc = (v as usize).max(1);
    }
    if let Some(v) = args.get("max_slices").and_then(Value::as_u64) {
        cfg.max_slices = (v as usize).max(1);
    }
    if let Some(v) = args.get("verify_cmd").and_then(Value::as_str) {
        cfg.verify_cmd = Some(v.to_string());
    }
    if let Some(v) = args.get("no_verify").and_then(Value::as_bool) {
        cfg.no_verify = v;
    }
    if let Some(v) = args.get("split_new_files").and_then(Value::as_bool) {
        cfg.split_new_files = v;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
