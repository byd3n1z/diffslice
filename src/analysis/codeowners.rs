use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::analysis::graph::{DependencyGraph, Layer};
use crate::config::path_matches_rule_pattern;
use crate::emit::narrative::compute_slice_symbol_delta;
use crate::planner::partition::PlannedSlice;

#[derive(Debug, Clone)]
struct CodeOwnerRule {
    pattern: String,
    owners: Vec<String>,
}

/// Pure-Rust GitHub/GitLab `CODEOWNERS` parser honoring last-match-wins precedence.
#[derive(Debug, Clone, Default)]
pub struct CodeOwnersMap {
    rules: Vec<CodeOwnerRule>,
}

impl CodeOwnersMap {
    pub fn load(repo_root: &Path) -> Self {
        for rel in [".github/CODEOWNERS", "CODEOWNERS", "docs/CODEOWNERS"] {
            let abs = repo_root.join(rel);
            if abs.is_file()
                && let Ok(text) = std::fs::read_to_string(&abs)
            {
                return Self::parse(&text);
            }
        }
        Self::default()
    }

    pub fn parse(text: &str) -> Self {
        let mut rules = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('[') {
                continue;
            }
            // Strip inline comments after `#`
            let clean = trimmed.split('#').next().unwrap_or("").trim();
            let mut parts = clean.split_whitespace();
            let Some(raw_pat) = parts.next() else {
                continue;
            };
            let owners: Vec<String> = parts.map(ToString::to_string).collect();
            if !owners.is_empty() {
                rules.push(CodeOwnerRule {
                    pattern: raw_pat.to_string(),
                    owners,
                });
            }
        }
        Self { rules }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Resolve the owning teams/handles for `path` (last matching rule wins, per CODEOWNERS spec).
    pub fn owners_for_path(&self, path: &str) -> Vec<String> {
        let norm = path.replace('\\', "/").trim_start_matches('/').to_string();
        let mut matched: Option<&[String]> = None;
        for rule in &self.rules {
            if codeowners_pattern_matches(&rule.pattern, &norm) {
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

fn codeowners_pattern_matches(raw_pat: &str, norm_path: &str) -> bool {
    if raw_pat == "*" {
        return true;
    }
    let anchored = raw_pat.starts_with('/');
    let mut pat = raw_pat.trim_start_matches('/').to_string();
    if pat.ends_with('/') {
        pat.push_str("**");
    }
    if anchored {
        path_matches_rule_pattern(norm_path, &pat)
    } else if pat.contains('/') {
        path_matches_rule_pattern(norm_path, &pat)
            || path_matches_rule_pattern(norm_path, &format!("**/{pat}"))
    } else {
        // Unanchored basename/glob like `*.rs` or `Cargo.toml` matches anywhere in the tree.
        let file_name = Path::new(norm_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(norm_path);
        path_matches_rule_pattern(file_name, &pat) || path_matches_rule_pattern(norm_path, &pat)
    }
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
