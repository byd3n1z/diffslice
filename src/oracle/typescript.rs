use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use regex::Regex;

use crate::error::Result;
use crate::oracle::{
    Diagnostic, Oracle, OracleContext, OracleOutcome, OracleScope, Severity,
    find_executable_in_path, normalize_diag_path, run_command_with_timeout, snippet, strip_ansi,
};

#[derive(Debug, Clone, Copy)]
enum TsConfigMode {
    Standard,
    SolutionReferences,
    Composite,
}

pub struct TypeScriptOracle {
    tsc_bin: PathBuf,
    tsconfig_rel: PathBuf,
    mode: TsConfigMode,
    label: String,
    scope: OracleScope,
}

impl TypeScriptOracle {
    /// Detect root or affected workspace `tsconfig.json` files and determine whether to invoke
    /// `tsc --noEmit` or `tsc -b --noEmit` (for solution-style `"references"` configs).
    pub fn detect(repo_root: &Path, changed_paths: &[String]) -> (Vec<Self>, Vec<String>) {
        Self::detect_in(repo_root, repo_root, changed_paths)
    }
    pub(super) fn detect_in(
        repo_root: &Path,
        tools: &Path,
        changed_paths: &[String],
    ) -> (Vec<Self>, Vec<String>) {
        let mut notes = Vec::new();
        let Some((tsc_bin, bin_origin)) = find_tsc_binary(tools) else {
            if repo_root.join("tsconfig.json").exists()
                || has_any_affected_tsconfig(repo_root, changed_paths)
            {
                notes.push(
                    "TypeScript files detected with tsconfig.json, but `tsc` was not found in node_modules/.bin or PATH."
                        .to_string(),
                );
            }
            return (Vec::new(), notes);
        };

        // 1. Check workspace-level `tsconfig.json` files nearest to changed TS/JS paths.
        let mut affected_configs: BTreeSet<PathBuf> = BTreeSet::new();
        for rel in changed_paths {
            let lower = rel.to_ascii_lowercase();
            if !(lower.ends_with(".ts")
                || lower.ends_with(".tsx")
                || lower.ends_with(".mts")
                || lower.ends_with(".cts")
                || lower.ends_with(".js")
                || lower.ends_with(".jsx")
                || lower.ends_with("tsconfig.json"))
            {
                continue;
            }
            let mut cur = Path::new(rel).parent();
            while let Some(d) = cur {
                let abs = if d.as_os_str().is_empty() {
                    repo_root.to_path_buf()
                } else {
                    repo_root.join(d)
                };
                if abs.join("tsconfig.json").is_file() {
                    affected_configs.insert(d.join("tsconfig.json"));
                    break;
                }
                if d.as_os_str().is_empty() {
                    break;
                }
                cur = d.parent();
            }
        }

        if affected_configs.is_empty() && repo_root.join("tsconfig.json").is_file() {
            affected_configs.insert(PathBuf::from("tsconfig.json"));
        }

        let mut oracles = Vec::new();
        for tsconfig_rel in affected_configs {
            let abs = repo_root.join(&tsconfig_rel);
            let mode = inspect_tsconfig_mode(&abs);
            let rel_str = tsconfig_rel.to_string_lossy().replace('\\', "/");
            let mode_tag = match mode {
                TsConfigMode::SolutionReferences => " -b",
                TsConfigMode::Composite => " composite",
                TsConfigMode::Standard => "",
            };
            let label = if rel_str == "tsconfig.json" {
                format!("tsc{mode_tag} ({bin_origin})")
            } else {
                format!("tsc{mode_tag} ({rel_str})")
            };
            oracles.push(Self {
                tsc_bin: tsc_bin.clone(),
                tsconfig_rel: tsconfig_rel.clone(),
                mode,
                label,
                scope: OracleScope {
                    extensions: vec![
                        "ts".into(),
                        "tsx".into(),
                        "mts".into(),
                        "cts".into(),
                        "js".into(),
                        "jsx".into(),
                        "mjs".into(),
                        "cjs".into(),
                        "json".into(),
                    ],
                    manifest_names: vec!["tsconfig.json".into(), "package.json".into()],
                    path_prefixes: tsconfig_rel
                        .parent()
                        .map(|d| d.to_string_lossy().replace('\\', "/"))
                        .into_iter()
                        .collect(),
                },
            });
        }

        (oracles, notes)
    }
}

fn find_tsc_binary(repo_root: &Path) -> Option<(PathBuf, &'static str)> {
    let local_name = if cfg!(windows) { "tsc.cmd" } else { "tsc" };
    let local_bin = repo_root.join("node_modules").join(".bin").join(local_name);
    if local_bin.is_file() {
        return Some((local_bin, "local"));
    }
    find_executable_in_path("tsc").map(|p| (p, "PATH"))
}

fn has_any_affected_tsconfig(repo_root: &Path, changed_paths: &[String]) -> bool {
    changed_paths.iter().any(|rel| {
        let mut cur = Path::new(rel).parent();
        while let Some(d) = cur {
            let abs = if d.as_os_str().is_empty() {
                repo_root.to_path_buf()
            } else {
                repo_root.join(d)
            };
            if abs.join("tsconfig.json").is_file() {
                return true;
            }
            if d.as_os_str().is_empty() {
                break;
            }
            cur = d.parent();
        }
        false
    })
}

fn inspect_tsconfig_mode(tsconfig_path: &Path) -> TsConfigMode {
    let Ok(raw) = std::fs::read_to_string(tsconfig_path) else {
        return TsConfigMode::Standard;
    };
    let has_references = raw.contains("\"references\"") && raw.contains('[');
    let has_empty_files = Regex::new(r#""files"\s*:\s*\[\s*\]"#)
        .map(|re| re.is_match(&raw))
        .unwrap_or(false);
    let is_composite = Regex::new(r#""composite"\s*:\s*true"#)
        .map(|re| re.is_match(&raw))
        .unwrap_or(false);

    if has_references && has_empty_files {
        TsConfigMode::SolutionReferences
    } else if is_composite {
        TsConfigMode::Composite
    } else {
        TsConfigMode::Standard
    }
}

impl Oracle for TypeScriptOracle {
    fn name(&self) -> String {
        self.label.clone()
    }

    fn scope(&self) -> Option<&OracleScope> {
        Some(&self.scope)
    }

    fn run(&self, ctx: &OracleContext<'_>) -> Result<OracleOutcome> {
        let mut cmd = Command::new(&self.tsc_bin);
        cmd.current_dir(ctx.worktree_root);

        let cfg_arg = self.tsconfig_rel.to_string_lossy().replace('\\', "/");
        match self.mode {
            TsConfigMode::SolutionReferences => {
                // Solution-style tsconfig with `"files": [], "references": [...]` requires `-b`.
                cmd.args(["-b", &cfg_arg, "--noEmit", "--pretty", "false"]);
            }
            TsConfigMode::Composite => {
                // `"composite": true` rejects `--incremental false` with TS6379; omit it so
                // build info writes inside the scratch worktree (cleaned between slices).
                cmd.args(["-p", &cfg_arg, "--noEmit", "--pretty", "false"]);
            }
            TsConfigMode::Standard => {
                cmd.args([
                    "-p",
                    &cfg_arg,
                    "--noEmit",
                    "--pretty",
                    "false",
                    "--incremental",
                    "false",
                ]);
            }
        }

        let (exit_code, stdout, stderr, duration_ms) =
            run_command_with_timeout(cmd, ctx.timeout_secs, &self.label)?;
        let combined = strip_ansi(&format!("{stdout}\n{stderr}"));
        let diagnostics = parse_tsc_diagnostics(&combined, ctx.worktree_root);

        Ok(OracleOutcome {
            oracle_name: self.name(),
            exit_code,
            diagnostics,
            duration_ms,
            raw_output_snippet: snippet(&combined, 12),
        })
    }
}

pub fn parse_tsc_diagnostics(output: &str, worktree_root: &Path) -> Vec<Diagnostic> {
    // Handles optional monorepo runner prefix (e.g. `@acme/web:typecheck: src/foo.ts(1,2): error TS...`)
    let file_line_re =
        Regex::new(r"^(?:[^:\s]+:[^:\s]+:\s+)?(.+?)\((\d+),(\d+)\):\s+error\s+(TS\d+):\s+(.+)$")
            .expect("valid regex");
    let global_re =
        Regex::new(r"^(?:[^:\s]+:[^:\s]+:\s+)?error\s+(TS\d+):\s+(.+)$").expect("valid regex");

    let sym_patterns = [
        (
            Regex::new(r"Cannot find name '([^']+)'").expect("valid regex"),
            false,
        ),
        (
            Regex::new(r"has no exported member '([^']+)'").expect("valid regex"),
            true,
        ),
        (
            Regex::new(r"Cannot find module '([^']+)'").expect("valid regex"),
            true,
        ),
        (
            Regex::new(r"Module '([^']+)' has no default export").expect("valid regex"),
            true,
        ),
        (
            Regex::new(r"Module '[^']+' declares '([^']+)' locally").expect("valid regex"),
            false,
        ),
        (
            Regex::new(r"Property '([^']+)' does not exist").expect("valid regex"),
            false,
        ),
        (
            Regex::new(
                r"Object literal may only specify known properties, and '([^']+)' does not exist",
            )
            .expect("valid regex"),
            false,
        ),
        (
            Regex::new(r"Property '([^']+)' is missing in type").expect("valid regex"),
            false,
        ),
    ];

    let mut diags = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(cap) = file_line_re.captures(trimmed) {
            let file = normalize_diag_path(&cap[1], worktree_root);
            let code = cap[4].to_string();
            let message = cap[5].trim().to_string();

            let (missing_symbol, is_mod) = sym_patterns
                .iter()
                .find_map(|(re, is_m)| {
                    re.captures(&message)
                        .and_then(|c| c.get(1))
                        .map(|m| (Some(m.as_str().to_string()), *is_m))
                })
                .unwrap_or((None, false));

            let is_module_error = is_mod || code == "TS2307" || code == "TS1192";
            let signature = format!("{file}|{code}|{message}");
            diags.push(Diagnostic {
                file: Some(file),
                code: Some(code),
                severity: Severity::Error,
                missing_symbol,
                is_module_error,
                signature,
                raw_line: trimmed.to_string(),
            });
        } else if let Some(cap) = global_re.captures(trimmed) {
            let code = cap[1].to_string();
            let message = cap[2].trim().to_string();
            let signature = format!("<global>|{code}|{message}");
            diags.push(Diagnostic {
                file: None,
                code: Some(code),
                severity: Severity::Error,
                missing_symbol: None,
                is_module_error: false,
                signature,
                raw_line: trimmed.to_string(),
            });
        }
    }
    diags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tsc_and_prefixed_monorepo_errors() {
        let sample = "\
@acme/web:typecheck: src/api/routes.ts(14,22): error TS2304: Cannot find name 'InvoiceTotal'.
src/api/routes.ts(2,10): error TS2305: Module '\"../billing\"' has no exported member 'computeTax'.
src/api/routes.ts(3,20): error TS2307: Cannot find module '../models/invoice' or its corresponding type declarations.
src/api/routes.ts(9,5): error TS2339: Property 'id' does not exist on type 'Invoice'.
error TS6379: Composite projects may not disable incremental compilation.
";
        let diags = parse_tsc_diagnostics(sample, Path::new("/repo"));
        assert_eq!(diags.len(), 5);
        assert_eq!(diags[0].file.as_deref(), Some("src/api/routes.ts"));
        assert_eq!(diags[0].missing_symbol.as_deref(), Some("InvoiceTotal"));
        assert!(!diags[0].is_module_error);
        assert!(diags[1].is_module_error);
        assert!(diags[2].is_module_error);
        assert!(!diags[3].is_module_error);
        assert_eq!(diags[4].code.as_deref(), Some("TS6379"));
    }
}
