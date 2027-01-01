use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::analysis::graph::{DependencyGraph, Layer};
use crate::emit::narrative::compute_slice_symbol_delta;
use crate::planner::partition::PlannedSlice;
use regex::Regex;

#[derive(Debug, Clone)]
struct CodeOwnerRule {
    pattern: Regex,
    owners: Vec<String>,
}

/// Pure-Rust GitHub/GitLab `CODEOWNERS` parser honoring last-match-wins precedence.
#[derive(Debug, Clone, Default)]
pub struct CodeOwnersMap {
    rules: Vec<CodeOwnerRule>,
    deleted: BTreeMap<String, Vec<String>>,
    pub warnings: Vec<String>,
}

impl CodeOwnersMap {
    pub fn load(repo_root: &Path) -> Self {
        for rel in [".github/CODEOWNERS", "CODEOWNERS", "docs/CODEOWNERS"] {
            let abs = repo_root.join(rel);
            if abs.is_file()
                && let Ok(text) = std::fs::read_to_string(&abs)
            {
                return Self::parse_from(&text, rel);
            }
        }
        Self::default()
    }

    pub fn parse(text: &str) -> Self {
        Self::parse_from(text, "CODEOWNERS")
    }

    fn parse_from(text: &str, source: &str) -> Self {
        let mut result = Self::default();
        for (index, line) in text.lines().enumerate() {
            let mut tokens = line.split('#').next().unwrap_or("").split_whitespace();
            let Some(pattern) = tokens.next() else {
                continue;
            };
            let Some(pattern) = compile_pattern(pattern) else {
                result.warnings.push(format!(
                    "{}:{} unsupported CODEOWNERS pattern",
                    source,
                    index + 1
                ));
                continue;
            };
            // Keep empty owner sets. Later exceptions can deliberately clear a match.
            let owners = tokens
                .map(str::to_string)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            result.rules.push(CodeOwnerRule { pattern, owners });
        }
        result
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty() && self.deleted.is_empty()
    }

    pub(crate) fn deleted_path(&mut self, base: &Self, path: &str) {
        self.deleted
            .insert(path.to_owned(), base.owners_for_path(path));
    }

    /// Resolve the owning teams/handles for `path` (last matching rule wins, per CODEOWNERS spec).
    pub fn owners_for_path(&self, path: &str) -> Vec<String> {
        let norm = path.replace('\\', "/").trim_start_matches('/').to_string();
        if let Some(owners) = self.deleted.get(&norm) {
            return owners.clone();
        }
        let mut matched: Option<&[String]> = None;
        for rule in &self.rules {
            if rule.pattern.is_match(&norm) {
                matched = Some(&rule.owners);
            }
        }
        matched.map(|s| s.to_vec()).unwrap_or_default()
    }

    pub fn owners_for_files(&self, files: &[String]) -> Vec<String> {
        let mut out = BTreeSet::new();
        for f in files {
            for o in self.owners_for_path(f) {
                out.insert(o);
            }
        }
        out.into_iter().collect()
    }

    /// Stable primary owner key used for tie-breaking when `--respect-codeowners` is active.
    pub fn primary_owner_key(&self, path: &str) -> String {
        let owners = self.owners_for_path(path);
        owners.join(",")
    }
}

fn compile_pattern(raw: &str) -> Option<Regex> {
    if raw.starts_with('!') || raw.contains(['[', ']', '\\']) {
        return None;
    }
    let pat = raw.trim_end_matches('/');
    if pat.is_empty() {
        return None;
    }
    let anchored = pat.contains('/');
    let mut expr = String::from(if anchored { "^" } else { "(?:^|/)" });
    let mut chars = pat.trim_start_matches('/').chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '*' if chars.next_if_eq(&'*').is_some() => {
                if chars.next_if_eq(&'/').is_some() {
                    expr.push_str("(?:.*/)?")
                } else {
                    expr.push_str(".*")
                }
            }
            '*' => expr.push_str("[^/]*"),
            '?' => expr.push_str("[^/]"),
            _ => expr.push_str(&regex::escape(&ch.to_string())),
        }
    }
    expr.push_str(if raw.ends_with('/') {
        "/"
    } else if !pat.ends_with('*') || !anchored {
        "(?:/|$)"
    } else {
        "$"
    });
    Regex::new(&expr).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Low,
    Medium,
    High,
}

impl RiskLevel {
    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SliceRisk {
    pub level: RiskLevel,
    pub score: usize,
    pub reasons: Vec<String>,
}

/// Deterministically score a slice's review risk & blast radius using zero LLM calls:
/// DDL migrations, security/auth paths, removed/modified public API symbols, downstream fan-in,
/// and total churn.
pub fn score_slice_risk(dag: &DependencyGraph, slice: &PlannedSlice) -> SliceRisk {
    let mut score = 0usize;
    let mut reasons = Vec::new();

    if slice.layer == Layer::Migrations {
        score += 2;
        reasons.push("database migration / DDL schema change".to_string());
    }

    let sensitive_files: Vec<&String> = slice
        .files
        .iter()
        .filter(|f| {
            let low = f.to_ascii_lowercase();
            low.contains("auth")
                || low.contains("crypto")
                || low.contains("security")
                || low.contains("permission")
                || low.contains("rbac")
                || low.contains("oauth")
                || low.contains("session")
                || low.contains("secret")
        })
        .collect();
    if !sensitive_files.is_empty() {
        score += 2;
        reasons.push(format!(
            "touches security-sensitive path ({})",
            sensitive_files[0]
        ));
    }

    let delta = compute_slice_symbol_delta(dag, slice);
    if !delta.removed.is_empty() {
        score += 2;
        reasons.push(format!("removes {} symbol(s)", delta.removed.len()));
    } else if delta.modified.len() >= 4 {
        score += 1;
        reasons.push(format!(
            "modifies {} existing symbols",
            delta.modified.len()
        ));
    }

    let slice_set: BTreeSet<usize> = slice.unit_ids.iter().copied().collect();
    let mut external_dependents = BTreeSet::new();
    for &uid in &slice.unit_ids {
        for succ in dag.successors(uid) {
            if !slice_set.contains(&succ) {
                external_dependents.insert(succ);
            }
        }
    }
    if external_dependents.len() >= 4 {
        score += 1;
        reasons.push(format!(
            "high blast radius ({} downstream dependent units)",
            external_dependents.len()
        ));
    }

    let churn = slice.added_lines + slice.removed_lines;
    if churn >= 400 {
        score += 1;
        reasons.push(format!("large review surface ({churn} LOC churn)"));
    }

    let level = if score >= 3 {
        RiskLevel::High
    } else if score >= 1 {
        RiskLevel::Medium
    } else {
        RiskLevel::Low
    };

    SliceRisk {
        level,
        score,
        reasons,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codeowners_last_match_wins_and_handles_dirs_and_globs() {
        let raw = "\
# Default owner
* @acme/core
/packages/billing/ @acme/billing @acme/finance
*.proto @acme/platform
";
        let map = CodeOwnersMap::parse(raw);
        assert_eq!(map.owners_for_path("src/app.ts"), vec!["@acme/core"]);
        assert_eq!(
            map.owners_for_path("packages/billing/tax.ts"),
            vec!["@acme/billing", "@acme/finance"]
        );
        assert_eq!(
            map.owners_for_path("packages/billing/schema.proto"),
            vec!["@acme/platform"]
        );
    }
}
