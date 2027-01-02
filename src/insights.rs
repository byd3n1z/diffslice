//! Read-only diagnostics, local review artifacts, and fresh-plan CI decisions.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::RepoConfig;
use crate::error::{DiffSliceError, Result};
use crate::explain::{ExplainFormat, ExplainReport, render_explain_text, render_recorded_graph};
use crate::git::GitRepo;
use crate::oracle::executable_exists;
use crate::output::{PlanOutput, SavedPlan};

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Enforcement {
    Off,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub static_code: Enforcement,
    pub mixed_owners: Enforcement,
    pub oversized: Enforcement,
    pub max_loc: usize,
    pub required_oracles: Vec<String>,
    pub missing_oracle: Enforcement,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            static_code: Enforcement::Fail,
            mixed_owners: Enforcement::Warn,
            oversized: Enforcement::Warn,
            max_loc: 350,
            required_oracles: vec![],
            missing_oracle: Enforcement::Fail,
        }
    }
}

impl Policy {
    pub fn validate(&self) -> Result<()> {
        if self.max_loc == 0 {
            return Err(DiffSliceError::Config(
                "policy.max_loc must be positive".into(),
            ));
        }
        if self.missing_oracle == Enforcement::Off && !self.required_oracles.is_empty() {
            return Err(DiffSliceError::Config(
                "policy.required_oracles conflicts with missing_oracle = 'off'".into(),
            ));
        }
        let mut ids = BTreeSet::new();
        for id in &self.required_oracles {
            if id.is_empty()
                || id.trim() != id
                || id.chars().any(char::is_control)
                || !ids.insert(id)
            {
                return Err(DiffSliceError::Config(
                    "policy.required_oracles needs unique non-empty control names".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Probe metadata and executables on PATH. Do not execute project-supplied tools or print
/// the user's environment, paths, or configured shell commands.
pub fn doctor(cwd: &Path) -> Value {
    let mut recommendations = Vec::new();
    let repo = GitRepo::discover(cwd).ok();
    let read = |args: &[&str]| {
        repo.as_ref()?
            .git_readonly_text(args)
            .ok()
            .map(|s| s.trim().to_string())
    };
    let tools: BTreeMap<_, _> = [
        "git", "cargo", "go", "tsc", "ty", "pyright", "mypy", "ruff", "gradle", "mvn", "dotnet",
        "gh", "glab",
    ]
    .into_iter()
    .map(|tool| (tool, executable_exists(tool)))
    .collect();
    let base = repo.as_ref().and_then(|g| g.default_base_ref().ok());
    let shallow = read(&["rev-parse", "--is-shallow-repository"]).map(|s| s == "true");
    let mut config = "none";
    let mut coverage_gaps = Vec::new();
    if !tools["git"] {
        recommendations.push("Install Git and add it to PATH".to_string());
    } else if let Some(g) = &repo {
        if shallow == Some(true) {
            recommendations.push("Fetch full history before comparing branches".to_string());
        }
        if base.is_none() {
            recommendations
                .push("Specify an explicit BASE..HEAD range with a common ancestor".to_string());
        }
        config = if g.root.join(".diffslice.toml").is_file() {
            ".diffslice.toml"
        } else {
            "defaults"
        };
        match RepoConfig::load_from_repo(&g.root) {
            Ok(c) if c.policy.validate().is_ok() => {
                if c.no_verify == Some(true) {
                    recommendations.push("Verification disabled by local settings. Review the trust policy before enabling checks".to_string());
                }
            }
            _ => recommendations
                .push("Fix invalid .diffslice.toml settings before planning".to_string()),
        }
        for (file, tools_needed) in [
            ("Cargo.toml", &["cargo"][..]),
            ("tsconfig.json", &["tsc"]),
            ("go.mod", &["go"]),
            ("pyproject.toml", &["ty", "pyright", "mypy", "ruff"]),
            ("pom.xml", &["mvn"]),
            ("build.gradle", &["gradle"]),
            ("build.gradle.kts", &["gradle"]),
        ] {
            if g.root.join(file).is_file() && !tools_needed.iter().any(|t| tools[*t]) {
                coverage_gaps.push(json!({"manifest":file,"missing_on_path":tools_needed}));
                recommendations.push(format!(
                    "Check for a project-local tool or install {} for {file}",
                    tools_needed.join(" or ")
                ));
            }
        }
    } else {
        recommendations.push("Run inside a Git working tree or specify --repo".to_string());
    }
    let merge_tree = repo
        .as_ref()
        .and_then(|g| g.git_readonly(&["merge-tree", "-h"]).ok())
        .map(|o| {
            [o.stderr, o.stdout]
                .iter()
                .any(|v| String::from_utf8_lossy(v).contains("--write-tree"))
        });
    json!({"schema_version":1,"version":env!("CARGO_PKG_VERSION"),"tui":cfg!(feature="tui"),
        "repository":repo.is_some(),"base":base,"git":{"available":tools["git"],"version":read(&["--version"]),
        "object_format":read(&["rev-parse","--show-object-format"]),"shallow":shallow,"merge_tree_write_tree":merge_tree},
        "config":config,"tools":tools,"coverage_gaps":coverage_gaps,"recommendations":recommendations})
}

fn documentation(path: &str) -> bool {
    matches!(
        Path::new(path)
            .extension()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("md" | "rst" | "adoc")
    )
}

/// This entry point only accepts a freshly built in-memory plan. An archived report is
/// a review artifact, never a substitute for running today's policy checks.
pub fn check(
    out: &PlanOutput<'_>,
    policy: &Policy,
    dag: &crate::analysis::graph::DependencyGraph,
) -> Result<Value> {
    policy.validate()?;
    let mut findings = Vec::new();
    let mut passed = true;
    let mut issue = |severity: Enforcement,
                     rule: &str,
                     slice: Option<usize>,
                     files: &[String],
                     remedy: String| {
        if severity != Enforcement::Off {
            passed &= severity != Enforcement::Fail;
            findings.push(json!({"rule":rule,"severity":severity,"slice":slice,"files":files,"remedy":remedy}));
        }
    };
    let report = out.report;
    if !report.lossless_verified
        || report.target_tree_sha != out.range.target_tree
        || report.slices.last().and_then(|s| s.tree_sha.as_ref()) != Some(&out.range.target_tree)
    {
        return Err(DiffSliceError::LosslessMismatch {
            expected: out.range.target_tree.clone(),
            actual: report
                .slices
                .last()
                .and_then(|s| s.tree_sha.clone())
                .unwrap_or_default(),
        });
    }
    for s in &report.slices {
        let proof = report
            .evidence
            .iter()
            .find(|e| e.index == s.index && Some(&e.tree_sha) == s.tree_sha.as_ref());
        let production: Vec<_> = s
            .files
            .iter()
            .filter(|p| !documentation(p))
            .cloned()
            .collect();
        if !production.is_empty() {
            if !proof.is_some_and(|e| {
                e.coverage == "full" && matches!(e.result.as_str(), "clean" | "baseline")
            }) {
                issue(
                    policy.static_code,
                    "static_code",
                    Some(s.index),
                    &production,
                    "Enable the missing language checks or configure a trusted verifier".into(),
                );
            }
            for name in &policy.required_oracles {
                if !proof.is_some_and(|e| e.checks.contains(name)) {
                    issue(
                        policy.missing_oracle,
                        "required_oracles",
                        Some(s.index),
                        &production,
                        format!("Run the required check {name} on this layer"),
                    );
                }
            }
        }
        if crate::planner::partition::owner_groups(dag, &s.unit_ids).len() > 1 {
            issue(
                policy.mixed_owners,
                "mixed_owners",
                Some(s.index),
                &s.files,
                "Review the shared ownership or split by team with --respect-codeowners".into(),
            );
        }
        let churn = s.added_lines.saturating_add(s.removed_lines);
        if churn > policy.max_loc {
            issue(
                policy.oversized,
                "oversized",
                Some(s.index),
                &s.files,
                format!(
                    "Review {churn} changed lines against the {} line limit or lower --max-loc",
                    policy.max_loc
                ),
            );
        }
    }
    Ok(
        json!({"schema_version":1,"passed":passed,"target_tree":out.range.target_tree,
        "slices":report.slices.len(),"findings":findings}),
    )
}

/// Archive views never rediscover a repository or invoke its configured tools.
fn archive(plan: &SavedPlan) -> Result<&ExplainReport> {
    if plan.schema_version != 2 {
        return Err(DiffSliceError::Config(
            "Review requires a v2 plan. Run plan --save-plan again".into(),
        ));
    }
    let snapshot = plan
        .explanation
        .as_ref()
        .ok_or_else(|| DiffSliceError::Config("No recorded graph. Save a fresh plan".into()))?;
    let stale = || {
        DiffSliceError::Config("The saved grouping differs from its recorded explanation. Regenerate the plan before sharing it".into())
    };
    if snapshot.units.len() != plan.total_units
        || snapshot.slices.len() != plan.report.slices.len()
        || snapshot.slices.is_empty()
        || plan.report.target_tree_sha != plan.range.target_tree
    {
        return Err(stale());
    }
    let mut seen = BTreeSet::new();
    for (idx, (s, summary)) in plan.report.slices.iter().zip(&snapshot.slices).enumerate() {
        if s.index != idx + 1
            || summary.index != s.index
            || s.files != summary.files
            || s.unit_ids.is_empty()
            || s.unit_ids.len() != summary.unit_count
            || !s.unit_ids.iter().all(|id| {
                seen.insert(*id)
                    && snapshot
                        .units
                        .get(*id)
                        .is_some_and(|u| u.unit_id == *id && u.slice_index == s.index)
            })
        {
            return Err(stale());
        }
    }
    if seen.len() != plan.total_units {
        return Err(stale());
    }
    Ok(snapshot)
}

const HISTORY: &str =
    "Saved snapshot. Checks were not rerun. Revalidate the plan before applying it.";

pub fn explain_saved(
    plan: &SavedPlan,
    format: ExplainFormat,
    slice: Option<usize>,
    path: Option<&str>,
) -> Result<String> {
    let mut snapshot = archive(plan)?.clone();
    if let Some(index) = slice {
        snapshot.slices.retain(|s| s.index == index);
        if snapshot.slices.is_empty() {
            return Err(DiffSliceError::Config(
                "Select an existing slice number, starting at 1".into(),
            ));
        }
        snapshot.units.retain(|u| u.slice_index == index);
        snapshot.cycles.retain(|c| c.slice_index == index);
    }
    if let Some(file) = path {
        let normalized = file.replace('\\', "/");
        let filter = normalized.trim_start_matches("./");
        snapshot.units.retain(|u| u.path.contains(filter));
        snapshot
            .cycles
            .retain(|c| c.paths.iter().any(|p| p.contains(filter)));
        snapshot
            .slices
            .retain(|s| s.files.iter().any(|p| p.contains(filter)));
        snapshot.filter_path = Some(filter.to_string());
    }
    match format {
        ExplainFormat::Json => {
            let mut doc = json!(snapshot);
            doc["plan_id"] = json!(plan.plan_id);
            doc["verification_source"] = json!("historical");
            doc["target_tree"] = json!(plan.range.target_tree);
            Ok(format!("{doc:#}\n"))
        }
        ExplainFormat::Text => Ok(format!("{HISTORY}\n{}", render_explain_text(&snapshot))),
        ExplainFormat::Dot => Ok(format!(
            "{}// {HISTORY}\n",
            render_recorded_graph(&snapshot, true)
        )),
        ExplainFormat::Mermaid => Ok(format!(
            "{}%% {HISTORY}\n",
            render_recorded_graph(&snapshot, false)
        )),
    }
}

fn escape(text: &str, markdown: bool) -> String {
    let mut dst = String::new();
    for c in text.chars() {
        match c {
            '&' => dst.push_str("&amp;"),
            '<' => dst.push_str("&lt;"),
            '>' => dst.push_str("&gt;"),
            '"' => dst.push_str("&quot;"),
            c if c.is_control() => dst.push(' '),
            c if markdown && r"\|`@!*_[]()#~".contains(c) => {
                dst.push_str(&format!("&#{};", u32::from(c)))
            }
            _ => dst.push(c),
        }
    }
    dst
}
pub(crate) fn markdown(text: &str) -> String {
    escape(text, true)
}

fn public_path(path: &str) -> &str {
    if path.starts_with(['/', '\\', '~'])
        || path.as_bytes().get(1) == Some(&b':')
        || path.split(['/', '\\']).any(|p| p == "..")
    {
        "[outside repository]"
    } else {
        path
    }
}
fn path_list(values: &[String]) -> String {
    if values.is_empty() {
        "None".into()
    } else {
        values
            .iter()
            .map(|s| public_path(s))
            .collect::<Vec<_>>()
            .join(", ")
    }
}
fn list(values: &[String]) -> String {
    if values.is_empty() {
        "None".into()
    } else {
        values.join(", ")
    }
}

const HTML_HEAD: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'">
<title>DiffSlice · Stack review</title>
<style>
*{box-sizing:border-box} body{font:16px/1.5 system-ui,sans-serif;margin:0;color:#173633;background:#f5f8f7;overflow-wrap:anywhere}
main{max-width:900px;margin:auto;padding:30px 18px} header{background:#103637;color:#f0fff8;padding:24px;border-radius:10px}
header p{color:#c6efe2}h1,h2{margin:0 0 12px;line-height:1.25}h1{font-size:1.9em}h2{font-size:1.2em}section{padding:20px;margin-top:16px;background:white;border:1px solid #ceddd6;border-radius:10px}
dl{margin:0;display:grid;grid-template-columns:9em 1fr;gap:8px}dt{font-weight:600;color:#00635a}dd{margin:0}
nav{display:flex;gap:5px;flex-wrap:wrap;margin-top:20px}a{color:#065c56;background:#d8efe6;padding:6px 10px;border-radius:5px;text-decoration:none}a:focus,a:hover{text-decoration:underline}
@media(max-width:570px){dl{grid-template-columns:1fr;gap:2px}dd{margin-bottom:10px}}@media print{section{break-inside:avoid}header,header p{color:black}nav{display:none}}
section:target{outline:3px solid #07816d} .map{display:grid;gap:10px}
.layer{display:flex;flex-wrap:wrap;align-items:center;gap:8px;border-top:1px solid #dae5e3;padding-top:10px}
.layer strong{flex:1 1 180px}.risk{padding:3px 8px;border-radius:6px;background:#eef3f2}
.risk[data-level="high"]{background:#ffe4dd;color:#902810}.risk[data-level="medium"]{background:#fff0cc;color:#754405}
meter{width:90px}summary{cursor:pointer;color:#00635a;font-weight:600}
</style></head><body><main><header id="top"><h1>DiffSlice · Stack review</h1>"#;

/// Export a deliberately narrow projection. Never include source text, diagnostic
/// snippets, custom command lines, .git paths, private notes, or full repository config.
pub fn report(plan: &SavedPlan, html: bool) -> Result<String> {
    let snapshot = archive(plan)?;
    let source = if plan.range.is_staged {
        "Staged changes"
    } else if plan.range.is_uncommitted {
        "Working tree snapshot"
    } else {
        "Commit range"
    };
    let meta = format!(
        "{source} · Plan {} · Base {} · Target {} · Effective tree {}",
        plan.plan_id,
        plan.range.base_commit,
        plan.range
            .target_commit
            .as_deref()
            .unwrap_or("local snapshot"),
        plan.range.target_tree
    );
    let lead = "Start at slice 1. Read providers before consumers. Check the risk notes and any gaps in coverage before approving a layer.";
    let exclusions = format!("Excluded paths: {}", path_list(&plan.range.excluded_paths));
    let integrity = if plan.report.lossless_verified
        && plan.report.slices.last().and_then(|s| s.tree_sha.as_ref())
            == Some(&plan.range.target_tree)
    {
        "Recorded final tree matched the effective target."
    } else {
        "No final tree proof recorded."
    };
    let mut buf = if html {
        HTML_HEAD.to_string()
    } else {
        "# DiffSlice · Stack review\n\n".into()
    };
    for paragraph in [HISTORY, &meta, lead, integrity, &exclusions] {
        if html {
            buf.push_str(&format!("<p>{}</p>", escape(paragraph, false)))
        } else {
            buf.push_str(&format!("{}\n\n", markdown(paragraph)))
        }
    }
    if html {
        buf.push_str("</header><nav aria-label=\"Slices\">");
        for s in &snapshot.slices {
            buf.push_str(&format!("<a href=\"#s{}\">Slice {}</a>", s.index, s.index));
        }
        buf.push_str("</nav>");
    }
    let mut dependencies: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for unit in &snapshot.units {
        for edge in &unit.depends_on {
            if let Some(dep) = snapshot.units.get(edge.unit_id)
                && dep.slice_index != unit.slice_index
            {
                dependencies
                    .entry(unit.slice_index)
                    .or_default()
                    .insert(dep.slice_index);
            }
        }
    }
    if html {
        let churn = |s: &crate::planner::partition::PlannedSlice| {
            s.added_lines.saturating_add(s.removed_lines)
        };
        let peak = plan
            .report
            .slices
            .iter()
            .map(churn)
            .max()
            .unwrap_or(1)
            .max(1);
        buf.push_str("<section class=\"map\"><h2>Dependency map</h2><p>Bars compare changed lines with the largest slice. Follow the links to inspect prerequisites.</p>");
        for s in &plan.report.slices {
            let risk = s.risk.as_ref().map_or("unscored", |r| r.level.label());
            let n = churn(s);
            buf.push_str(&format!(
                "<div class=\"layer\"><a href=\"#s{}\">#{}</a><strong>{}</strong><meter min=\"0\" max=\"{peak}\" value=\"{n}\" aria-label=\"Changed lines\"></meter>{n} lines <span class=\"risk\" data-level=\"{risk}\">{risk}</span>",
                s.index, s.index, escape(s.custom_title.as_deref().unwrap_or(&s.slug),false)));
            if let Some(deps) = dependencies.get(&s.index) {
                buf.push_str(" Needs ");
                for id in deps {
                    buf.push_str(&format!("<a href=\"#s{id}\">#{id}</a>"));
                }
            }
            buf.push_str("</div>");
        }
        buf.push_str("</section>");
    }
    for (s, record) in plan.report.slices.iter().zip(&snapshot.slices) {
        let title = format!(
            "{} · {}",
            s.index,
            s.custom_title.as_deref().unwrap_or(&s.slug)
        );
        let status = plan
            .report
            .evidence
            .iter()
            .find(|e| e.index == s.index && Some(&e.tree_sha) == s.tree_sha.as_ref());
        let recorded = status
            .map(|e| {
                format!(
                    "{} · {} coverage · {} · {} check(s)",
                    e.result.to_uppercase(),
                    e.coverage,
                    e.execution,
                    e.checks.len()
                )
            })
            .unwrap_or_else(|| "No matching tree evidence".into());
        let gaps = status
            .map(|e| path_list(&e.uncovered_paths))
            .unwrap_or_else(|| "Unknown".into());
        let needs = dependencies
            .get(&s.index)
            .map(|deps| {
                deps.iter()
                    .map(|d| format!("Slice {d}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_else(|| "No earlier provider in this plan".into());
        let risk = s
            .risk
            .as_ref()
            .map(|r| {
                if r.reasons.is_empty() {
                    r.level.label().into()
                } else {
                    format!("{} · {}", r.level.label(), r.reasons.join(", "))
                }
            })
            .unwrap_or_else(|| "Unscored".into());
        let rows = [
            ("Read after", needs),
            (
                "Changes",
                format!(
                    "{} files · +{} / −{}",
                    s.files.len(),
                    s.added_lines,
                    s.removed_lines
                ),
            ),
            ("Files", path_list(&s.files)),
            ("Symbols", list(&record.symbols)),
            ("Owners", list(&s.owners)),
            ("Risk", risk),
            ("Recorded result", recorded),
            ("Uncovered", gaps),
        ];
        if html {
            buf.push_str(&format!(
                "<section id=\"s{}\"><h2>{}</h2><dl>",
                s.index,
                escape(&title, false)
            ));
            for (key, value) in rows {
                buf.push_str(&format!("<dt>{key}</dt><dd>{}</dd>", escape(&value, false)));
            }
            buf.push_str("</dl><p><a href=\"#top\">Back to overview</a></p></section>");
        } else {
            buf.push_str(&format!("## {}\n\n", markdown(&title)));
            for (key, value) in rows {
                buf.push_str(&format!("- **{key}** — {}\n", markdown(&value)));
            }
            buf.push('\n');
        }
    }
    if html {
        buf.push_str("</main></body></html>\n");
    }
    Ok(buf)
}
