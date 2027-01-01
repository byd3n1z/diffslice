use std::path::{Path, PathBuf};
use std::process::Command;

use regex::Regex;

use crate::error::Result;
use crate::oracle::{
    Diagnostic, Oracle, OracleContext, OracleOutcome, OracleScope, Severity,
    find_executable_in_path, normalize_diag_path, run_command_with_timeout, snippet, strip_ansi,
};

#[derive(Debug, Clone, Copy)]
enum JvmBuildTool {
    GradleWrapper,
    Gradle,
    Maven,
}

/// Auto-detected Java/Kotlin compiler oracle invoking Gradle (`compileJava compileTestJava`) or
/// Maven (`test-compile`) with structured `javac`/`kotlinc` diagnostic extraction.
pub struct JvmOracle {
    tool: JvmBuildTool,
    bin: PathBuf,
    has_kotlin: bool,
    label: String,
    scope: OracleScope,
}

impl JvmOracle {
    pub fn detect(repo_root: &Path, changed_paths: &[String]) -> (Option<Self>, Vec<String>) {
        let mut notes = Vec::new();
        let has_gradle = repo_root.join("build.gradle").is_file()
            || repo_root.join("build.gradle.kts").is_file()
            || repo_root.join("settings.gradle").is_file()
            || repo_root.join("settings.gradle.kts").is_file();
        let has_maven = repo_root.join("pom.xml").is_file();
        if !has_gradle && !has_maven {
            return (None, notes);
        }

        let has_kotlin = changed_paths
            .iter()
            .any(|p| p.ends_with(".kt") || p.ends_with(".kts"));

        let scope = OracleScope {
            extensions: vec!["java".into(), "kt".into(), "kts".into()],
            manifest_names: vec![
                "build.gradle".into(),
                "build.gradle.kts".into(),
                "settings.gradle".into(),
                "settings.gradle.kts".into(),
                "pom.xml".into(),
            ],
            path_prefixes: Vec::new(),
        };

        if has_gradle {
            let wrapper_name = if cfg!(windows) {
                "gradlew.bat"
            } else {
                "gradlew"
            };
            let wrapper = repo_root.join(wrapper_name);
            if wrapper.is_file() {
                return (
                    Some(Self {
                        tool: JvmBuildTool::GradleWrapper,
                        bin: wrapper,
                        has_kotlin,
                        label: if has_kotlin {
                            "gradlew compileKotlin compileJava".into()
                        } else {
                            "gradlew compileJava compileTestJava".into()
                        },
                        scope,
                    }),
                    notes,
                );
            }
            if let Some(bin) = find_executable_in_path("gradle") {
                return (
                    Some(Self {
                        tool: JvmBuildTool::Gradle,
                        bin,
                        has_kotlin,
                        label: "gradle compileJava".into(),
                        scope,
                    }),
                    notes,
                );
            }
            notes.push(
                "Gradle build detected, but neither `./gradlew` nor `gradle` was found on PATH."
                    .into(),
            );
        }

        if has_maven {
            if let Some(bin) = find_executable_in_path("mvn") {
                return (
                    Some(Self {
                        tool: JvmBuildTool::Maven,
                        bin,
                        has_kotlin,
                        label: "mvn test-compile".into(),
                        scope,
                    }),
                    notes,
                );
            }
            notes.push("Maven `pom.xml` detected, but `mvn` was not found on PATH.".into());
        }

        (None, notes)
    }
}

impl Oracle for JvmOracle {
    fn name(&self) -> String {
        self.label.clone()
    }

    fn scope(&self) -> Option<&OracleScope> {
        Some(&self.scope)
    }

    fn run(&self, ctx: &OracleContext<'_>) -> Result<OracleOutcome> {
        let mut cmd = match self.tool {
            JvmBuildTool::GradleWrapper => {
                let wt_wrapper = ctx.worktree_root.join(
                    self.bin
                        .file_name()
                        .unwrap_or_else(|| std::ffi::OsStr::new("gradlew")),
                );
                let mut c = if wt_wrapper.is_file() {
                    Command::new(wt_wrapper)
                } else {
                    Command::new(&self.bin)
                };
                if self.has_kotlin {
                    c.args([
                        "compileKotlin",
                        "compileJava",
                        "compileTestJava",
                        "--console=plain",
                    ]);
                } else {
                    c.args(["compileJava", "compileTestJava", "--console=plain"]);
                }
                c
            }
            JvmBuildTool::Gradle => {
                let mut c = Command::new(&self.bin);
                if self.has_kotlin {
                    c.args([
                        "compileKotlin",
                        "compileJava",
                        "compileTestJava",
                        "--console=plain",
                    ]);
                } else {
                    c.args(["compileJava", "compileTestJava", "--console=plain"]);
                }
                c
            }
            JvmBuildTool::Maven => {
                let mut c = Command::new(&self.bin);
                c.args(["-q", "test-compile"]);
                c
            }
        };
        cmd.current_dir(ctx.worktree_root);

        let (exit_code, stdout, stderr, duration_ms) =
            run_command_with_timeout(cmd, ctx.timeout_secs, &self.label)?;
        let combined = strip_ansi(&format!("{stdout}\n{stderr}"));
        let diagnostics = parse_jvm_diagnostics(&combined, ctx.worktree_root);

        Ok(OracleOutcome {
            oracle_name: self.name(),
            exit_code,
            diagnostics,
            duration_ms,
            raw_output_snippet: snippet(&combined, 12),
        })
    }
}

pub fn parse_jvm_diagnostics(output: &str, worktree_root: &Path) -> Vec<Diagnostic> {
    // javac: `src/main/java/App.java:12: error: cannot find symbol`
    // kotlinc: `e: file:///repo/src/Main.kt:14:9 Unresolved reference: Invoice`
    let javac_re =
        Regex::new(r"^(?:e:\s+)?(?:file://)?(.+?\.(?:java|kts?)):(\d+)(?::(\d+))?:?\s*(?:(error|warning):\s*)?(.+)$")
            .expect("valid regex");
    let sym_patterns = [
        (
            Regex::new(r"Unresolved reference:\s*([A-Za-z_][A-Za-z0-9_]*)").expect("valid regex"),
            false,
        ),
        (
            Regex::new(r"package ([A-Za-z0-9_.]+) does not exist").expect("valid regex"),
            true,
        ),
        (
            Regex::new(r"cannot find symbol.*?\b([A-Z][A-Za-z0-9_]*)\b").expect("valid regex"),
            false,
        ),
    ];

    let mut diags = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        let is_kt_err = trimmed.starts_with("e:");
        if let Some(cap) = javac_re.captures(trimmed) {
            let sev_word = cap.get(4).map(|m| m.as_str()).unwrap_or("");
            if sev_word == "warning" {
                continue;
            }
            if !is_kt_err && sev_word != "error" {
                continue;
            }
            let file = normalize_diag_path(&cap[1], worktree_root);
            let msg = cap[5].trim().to_string();
            let (missing_symbol, is_mod) = sym_patterns
                .iter()
                .find_map(|(re, is_m)| {
                    re.captures(&msg)
                        .and_then(|c| c.get(1))
                        .map(|m| (Some(m.as_str().to_string()), *is_m))
                })
                .unwrap_or((None, false));
            let signature = format!("{file}|jvm|{msg}");
            diags.push(Diagnostic {
                file: Some(file),
                code: Some("jvm".into()),
                severity: Severity::Error,
                missing_symbol,
                is_module_error: is_mod,
                signature,
                raw_line: trimmed.to_string(),
            });
        }
    }
    diags
}

/// Auto-detected C# / .NET oracle executing `dotnet build --no-restore` with MSBuild `CSxxxx`
/// diagnostic extraction.
pub struct DotnetOracle {
    dotnet_bin: PathBuf,
    label: String,
    scope: OracleScope,
}

impl DotnetOracle {
    pub fn detect(repo_root: &Path) -> (Option<Self>, Vec<String>) {
        let mut notes = Vec::new();
        let has_dotnet_project =
            has_file_with_ext(repo_root, ".sln") || has_file_with_ext(repo_root, ".csproj");
        if !has_dotnet_project {
            return (None, notes);
        }
        let Some(dotnet_bin) = find_executable_in_path("dotnet") else {
            notes
                .push("C# / .NET project detected, but `dotnet` CLI was not found on PATH.".into());
            return (None, notes);
        };
        let scope = OracleScope {
            extensions: vec!["cs".into(), "csproj".into(), "sln".into()],
            manifest_names: vec!["directory.build.props".into()],
            path_prefixes: Vec::new(),
        };
        (
            Some(Self {
                dotnet_bin,
                label: "dotnet build --no-restore".into(),
                scope,
            }),
            notes,
        )
    }
}

impl Oracle for DotnetOracle {
    fn name(&self) -> String {
        self.label.clone()
    }

    fn scope(&self) -> Option<&OracleScope> {
        Some(&self.scope)
    }

    fn run(&self, ctx: &OracleContext<'_>) -> Result<OracleOutcome> {
        let mut cmd = Command::new(&self.dotnet_bin);
        cmd.current_dir(ctx.worktree_root).args([
            "build",
            "--no-restore",
            "/clp:NoSummary",
            "/nologo",
        ]);

        let (exit_code, stdout, stderr, duration_ms) =
            run_command_with_timeout(cmd, ctx.timeout_secs, &self.label)?;
        let combined = strip_ansi(&format!("{stdout}\n{stderr}"));
        let diagnostics = parse_dotnet_diagnostics(&combined, ctx.worktree_root);

        Ok(OracleOutcome {
            oracle_name: self.name(),
            exit_code,
            diagnostics,
            duration_ms,
            raw_output_snippet: snippet(&combined, 12),
        })
    }
}

pub fn parse_dotnet_diagnostics(output: &str, worktree_root: &Path) -> Vec<Diagnostic> {
    // MSBuild format: `src/Api/Billing.cs(14,9): error CS0246: The type or namespace name 'Invoice' could not be found`
    let msbuild_re = Regex::new(r"^(.+?\.cs)\((\d+),(\d+)\):\s+(error|warning)\s+(CS\d+):\s+(.+)$")
        .expect("valid regex");
    let sym_re = Regex::new(r"(?:type or namespace name|name) '([^']+)'").expect("valid regex");

    let mut diags = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(cap) = msbuild_re.captures(trimmed) {
            let severity = if &cap[4] == "warning" {
                Severity::Warning
            } else {
                Severity::Error
            };
            let file = normalize_diag_path(&cap[1], worktree_root);
            let code = cap[5].to_string();
            let msg = cap[6].trim().to_string();
            let missing_symbol = sym_re
                .captures(&msg)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().to_string());
            let is_module_error = matches!(code.as_str(), "CS0234" | "CS0246");
            let signature = format!("{file}|{code}|{msg}");
            diags.push(Diagnostic {
                file: Some(file),
                code: Some(code),
                severity,
                missing_symbol,
                is_module_error,
                signature,
                raw_line: trimmed.to_string(),
            });
        }
    }
    diags
}

fn has_file_with_ext(dir: &Path, suffix: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries
        .flatten()
        .any(|e| e.file_name().to_string_lossy().ends_with(suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_javac_kotlinc_and_msbuild_diagnostics() {
        let jvm_out = "\
src/main/java/com/acme/Api.java:14: error: package com.acme.billing does not exist
e: file:///repo/src/main/kotlin/App.kt:8:12 Unresolved reference: Invoice
";
        let jd = parse_jvm_diagnostics(jvm_out, Path::new("/repo"));
        assert_eq!(jd.len(), 2);
        assert!(jd[0].is_module_error);
        assert_eq!(jd[0].missing_symbol.as_deref(), Some("com.acme.billing"));
        assert_eq!(jd[1].missing_symbol.as_deref(), Some("Invoice"));

        let cs_out = "\
src/Api/Billing.cs(14,9): error CS0246: The type or namespace name 'Invoice' could not be found [C:\\repo\\Api.csproj]
src/Api/Billing.cs(20,1): warning CS0168: The variable 'x' is declared but never used
";
        let cd = parse_dotnet_diagnostics(cs_out, Path::new("/repo"));
        assert_eq!(cd.len(), 2);
        assert_eq!(cd[0].severity, Severity::Error);
        assert_eq!(cd[0].code.as_deref(), Some("CS0246"));
        assert_eq!(cd[0].missing_symbol.as_deref(), Some("Invoice"));
        assert_eq!(cd[1].severity, Severity::Warning);
    }
}
