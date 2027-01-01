use std::collections::BTreeSet;

use regex::Regex;

use crate::analysis::ast::{FileAnalysis, Language};
use crate::git::diff::{LineHunk, split_lines_exact};

/// A single atomic imported binding extracted from a source file's import header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportBinding {
    /// Local identifier introduced into scope (`Invoice`, `Tax`, `billing`, etc.). Empty for
    /// pure side-effect imports.
    pub local_name: String,
    /// Exact single-statement line to emit if this binding is needed by an intermediate slice.
    pub statement: String,
    /// True for side-effect imports (`import "./polyfill";`, Go `_ "pkg"`, `from __future__ import ...`).
    pub is_side_effect: bool,
}

/// Extract lexical identifier tokens referenced anywhere in `code`, safely skipping string
/// literals and comments so import-binding attribution works cleanly across TS/JS, Python, Go,
/// and Rust.
pub fn extract_referenced_identifiers(lang: Language, code: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    // Each frame stores the enclosing quote, delimiter width and brace depth.
    // Iterative scanning handles templates nested in expressions without recursion.
    let mut frames: Vec<(u8, usize, usize)> = Vec::new();
    let mut literal = false;
    let ts = matches!(lang, Language::TypeScript | Language::JavaScript);
    while i < len {
        let b = bytes[i];
        if let Some((q, width, depth)) = frames.last_mut() {
            if literal {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == *q
                    && bytes
                        .get(i..i + *width)
                        .is_some_and(|s| s.iter().all(|ch| ch == q))
                {
                    i += *width;
                    frames.pop();
                    literal = false;
                    continue;
                }
                if !ts && bytes[i..].starts_with(b"{{") {
                    i += 2;
                    continue;
                }
                if (ts && bytes[i..].starts_with(b"${")) || (!ts && b == b'{') {
                    *depth = 1;
                    literal = false;
                    i += if ts { 2 } else { 1 };
                    continue;
                }
                i += 1;
                continue;
            }
            if b == b'{' {
                *depth += 1;
            }
            if b == b'}' {
                *depth -= 1;
                if *depth == 0 {
                    literal = true;
                }
                i += 1;
                continue;
            }
        }
        let prefix = if lang == Language::Python && matches!(b, b'\'' | b'"') {
            let start = (0..i)
                .rev()
                .find(|&n| !is_ident_continue(bytes[n]))
                .map_or(0, |n| n + 1);
            &bytes[start..i]
        } else {
            &[]
        };
        if (ts && b == b'`')
            || [b"f".as_slice(), b"fr", b"rf"]
                .iter()
                .any(|s| prefix.eq_ignore_ascii_case(s))
        {
            let width = if !ts && bytes[i..].starts_with(&[b, b, b]) {
                3
            } else {
                1
            };
            frames.push((b, width, 0));
            i += width;
            literal = true;
            continue;
        }

        // Skip line comments (`//` for C-like, `#` for Python).
        if matches!(
            lang,
            Language::TypeScript
                | Language::JavaScript
                | Language::Go
                | Language::Rust
                | Language::Java
                | Language::Kotlin
                | Language::CSharp
        ) && b == b'/'
            && i + 1 < len
            && bytes[i + 1] == b'/'
        {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if lang == Language::Python && b == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Skip block comments `/* ... */`.
        if matches!(
            lang,
            Language::TypeScript
                | Language::JavaScript
                | Language::Go
                | Language::Rust
                | Language::Java
                | Language::Kotlin
                | Language::CSharp
        ) && b == b'/'
            && i + 1 < len
            && bytes[i + 1] == b'*'
        {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }

        // Skip triple-quoted Python strings.
        if lang == Language::Python
            && i + 2 < len
            && ((b == b'"' && bytes[i + 1] == b'"' && bytes[i + 2] == b'"')
                || (b == b'\'' && bytes[i + 1] == b'\'' && bytes[i + 2] == b'\''))
        {
            let q = b;
            i += 3;
            while i + 2 < len {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == q && bytes[i + 1] == q && bytes[i + 2] == q {
                    i += 3;
                    break;
                }
                i += 1;
            }
            continue;
        }

        // Skip quoted strings (`"`, `'`, `` ` ``). Note: in Rust, single quote can be a lifetime
        // `'a` rather than a char literal `'x'`, so only skip `'x'` / `'\n'`.
        if b == b'"' || (b == b'`' && lang != Language::Python) {
            let q = b;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && q != b'`' {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b == b'\'' {
            if lang == Language::Rust {
                if i + 2 < len && bytes[i + 1] != b'\\' && bytes[i + 2] == b'\'' {
                    i += 3;
                    continue;
                }
                if i + 3 < len && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                    i += 4;
                    continue;
                }
                i += 1;
                continue;
            }
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\'' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }

        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            if let Ok(ident) = std::str::from_utf8(&bytes[start..i]) {
                let f_prefix = lang == Language::Python
                    && bytes.get(i).is_some_and(|ch| matches!(*ch, b'\'' | b'"'))
                    && matches!(ident.to_ascii_lowercase().as_str(), "f" | "fr" | "rf");
                if !f_prefix {
                    out.insert(ident.to_string());
                }
            }
            continue;
        }

        i += 1;
    }

    out
}

fn is_ident_start(b: u8) -> bool {
    !b.is_ascii() || b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_ident_continue(b: u8) -> bool {
    !b.is_ascii() || b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// Extract atomic `ImportBinding`s from the import blocks of a parsed source file.
pub fn extract_import_bindings(
    lang: Language,
    text: &str,
    analysis: &FileAnalysis,
) -> Vec<ImportBinding> {
    let lines = split_lines_exact(text);
    let mut bindings = Vec::new();

    for blk in &analysis.blocks {
        if !blk.is_import {
            continue;
        }
        let s = blk.start_line.min(lines.len());
        let e = blk.end_line.min(lines.len());
        if s >= e {
            continue;
        }
        let block_text: String = lines[s..e].concat();
        let trimmed = block_text.trim();
        if trimmed.is_empty() {
            continue;
        }

        match lang {
            Language::TypeScript | Language::JavaScript => {
                parse_ts_import_bindings(trimmed, &mut bindings);
            }
            Language::Python => {
                parse_py_import_bindings(trimmed, &mut bindings);
            }
            Language::Rust => {
                parse_rust_use_bindings(trimmed, &mut bindings);
            }
            Language::Go => {
                parse_go_import_bindings(trimmed, &mut bindings);
            }
            Language::Java | Language::Kotlin => {
                parse_jvm_import_bindings(trimmed, &mut bindings);
            }
            Language::CSharp => {
                parse_csharp_using_bindings(trimmed, &mut bindings);
            }
            Language::Schema | Language::Other => {}
        }
    }

    bindings
}

fn parse_ts_import_bindings(stmt: &str, out: &mut Vec<ImportBinding>) {
    let collapsed: String = stmt.split_whitespace().collect::<Vec<_>>().join(" ");
    // Side-effect import: `import "./polyfill";`
    let side_re = Regex::new(r#"^import\s+['"]([^'"]+)['"]\s*;?$"#).expect("valid regex");
    if side_re.is_match(&collapsed) {
        out.push(ImportBinding {
            local_name: String::new(),
            statement: stmt.to_string(),
            is_side_effect: true,
        });
        return;
    }

    // Extract `from "..."` source clause.
    let from_re = Regex::new(r#"from\s+(['"][^'"]+['"])\s*;?$"#).expect("valid regex");
    let Some(from_cap) = from_re.captures(&collapsed) else {
        out.push(ImportBinding {
            local_name: String::new(),
            statement: stmt.to_string(),
            is_side_effect: true,
        });
        return;
    };
    let source_lit = &from_cap[1];
    let is_import_type = collapsed.starts_with("import type ");
    let head = collapsed
        .strip_prefix("import type ")
        .or_else(|| collapsed.strip_prefix("import "))
        .unwrap_or(&collapsed);
    let head = head[..head.rfind("from ").unwrap_or(head.len())].trim();

    // Handle default + named (`import Foo, { A, B } from "./x"`), namespace (`* as ns`), or named `{ A, B as C }`.
    if let Some(brace_start) = head.find('{')
        && let Some(brace_end) = head.rfind('}')
    {
        let before_brace = head[..brace_start].trim().trim_end_matches(',').trim();
        if !before_brace.is_empty() {
            let type_kw = if is_import_type { "type " } else { "" };
            out.push(ImportBinding {
                local_name: before_brace.to_string(),
                statement: format!("import {type_kw}{before_brace} from {source_lit};"),
                is_side_effect: false,
            });
        }
        let inner = &head[(brace_start + 1)..brace_end];
        for raw_item in inner.split(',') {
            let item = raw_item.trim();
            if item.is_empty() {
                continue;
            }
            let (item_type, rest) = if let Some(r) = item.strip_prefix("type ") {
                (true, r.trim())
            } else {
                (is_import_type, item)
            };
            let local_name = rest
                .split_once(" as ")
                .map(|(_, alias)| alias.trim())
                .unwrap_or(rest)
                .to_string();
            let kw = if item_type { "type " } else { "" };
            out.push(ImportBinding {
                local_name,
                statement: format!("import {kw}{{ {rest} }} from {source_lit};"),
                is_side_effect: false,
            });
        }
        return;
    }

    // Namespace import: `* as foo`
    if let Some((_, alias)) = head.split_once(" as ") {
        let local = alias.trim().to_string();
        let kw = if is_import_type { "type " } else { "" };
        out.push(ImportBinding {
            local_name: local,
            statement: format!("import {kw}{head} from {source_lit};"),
            is_side_effect: false,
        });
        return;
    }

    // Default import: `import Foo from "./x"`
    let local = head.trim().to_string();
    if !local.is_empty() {
        let kw = if is_import_type { "type " } else { "" };
        out.push(ImportBinding {
            local_name: local,
            statement: format!("import {kw}{head} from {source_lit};"),
            is_side_effect: false,
        });
    }
}

fn parse_py_import_bindings(stmt: &str, out: &mut Vec<ImportBinding>) {
    let collapsed: String = stmt
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ")
        .replace(['(', ')'], " ");
    let collapsed: String = collapsed.split_whitespace().collect::<Vec<_>>().join(" ");

    if collapsed.starts_with("from __future__ import") {
        out.push(ImportBinding {
            local_name: String::new(),
            statement: stmt.to_string(),
            is_side_effect: true,
        });
        return;
    }

    if let Some(rest) = collapsed.strip_prefix("from ")
        && let Some((module_part, names_part)) = rest.split_once(" import ")
    {
        let module_part = module_part.trim();
        for raw_item in names_part.split(',') {
            let item = raw_item.trim();
            if item.is_empty() {
                continue;
            }
            if item == "*" {
                out.push(ImportBinding {
                    local_name: String::new(),
                    statement: format!("from {module_part} import *"),
                    is_side_effect: true,
                });
                continue;
            }
            let local = item
                .split_once(" as ")
                .map(|(_, a)| a.trim())
                .unwrap_or(item)
                .to_string();
            out.push(ImportBinding {
                local_name: local,
                statement: format!("from {module_part} import {item}"),
                is_side_effect: false,
            });
        }
        return;
    }

    if let Some(rest) = collapsed.strip_prefix("import ") {
        for raw_item in rest.split(',') {
            let item = raw_item.trim();
            if item.is_empty() {
                continue;
            }
            let local = item
                .split_once(" as ")
                .map(|(_, a)| a.trim())
                .unwrap_or_else(|| item.split('.').next().unwrap_or(item))
                .to_string();
            out.push(ImportBinding {
                local_name: local,
                statement: format!("import {item}"),
                is_side_effect: false,
            });
        }
        return;
    }

    // Preserve conditional blocks (`if TYPE_CHECKING:`) atomically as side-effect header.
    out.push(ImportBinding {
        local_name: String::new(),
        statement: stmt.to_string(),
        is_side_effect: true,
    });
}

fn parse_rust_use_bindings(stmt: &str, out: &mut Vec<ImportBinding>) {
    // Keep `use ...;` lines tied to their leaf identifiers; glob/trait imports stay side-effect.
    let trimmed = stmt.trim();
    if trimmed.contains("::*") || trimmed.starts_with("pub use ") {
        out.push(ImportBinding {
            local_name: String::new(),
            statement: trimmed.to_string(),
            is_side_effect: true,
        });
        return;
    }
    let no_semi = trimmed.trim_end_matches(';').trim();
    if let Some((prefix, rest)) = no_semi.split_once('{')
        && let Some(inner) = rest.strip_suffix('}')
        && !inner.contains('{')
    {
        let mut added = false;
        for part in inner.split(',') {
            let item = part.trim();
            if item.is_empty() || item == "self" {
                continue;
            }
            let local = item
                .split_once(" as ")
                .map(|(_, a)| a.trim())
                .unwrap_or_else(|| item.rsplit("::").next().unwrap_or(item))
                .to_string();
            out.push(ImportBinding {
                local_name: local,
                statement: format!("{prefix}{item};"),
                is_side_effect: false,
            });
            added = true;
        }
        if added {
            return;
        }
    }

    let leaf = no_semi.rsplit("::").next().map(str::trim).unwrap_or("");
    if !leaf.contains('{') && !leaf.is_empty() {
        let local = leaf
            .split_once(" as ")
            .map(|(_, a)| a.trim())
            .unwrap_or(leaf)
            .to_string();
        out.push(ImportBinding {
            local_name: local,
            statement: trimmed.to_string(),
            is_side_effect: false,
        });
    } else {
        out.push(ImportBinding {
            local_name: String::new(),
            statement: trimmed.to_string(),
            is_side_effect: true,
        });
    }
}

fn parse_go_import_bindings(stmt: &str, out: &mut Vec<ImportBinding>) {
    let spec_re =
        Regex::new(r#"^(?:([A-Za-z_][A-Za-z0-9_]*|\.)\s+)?"([^"]+)""#).expect("valid regex");
    for line in stmt.lines() {
        let clean = line.split("//").next().unwrap_or("").trim();
        let clean = clean
            .strip_prefix("import ")
            .unwrap_or(clean)
            .trim()
            .trim_matches(['(', ')'])
            .trim();
        if let Some(cap) = spec_re.captures(clean) {
            let alias = cap.get(1).map(|m| m.as_str());
            let pkg = &cap[2];
            if alias == Some("_") || alias == Some(".") {
                out.push(ImportBinding {
                    local_name: String::new(),
                    statement: format!("import {} \"{pkg}\"", alias.unwrap()),
                    is_side_effect: true,
                });
            } else {
                let local = alias
                    .map(ToString::to_string)
                    .unwrap_or_else(|| pkg.rsplit('/').next().unwrap_or(pkg).to_string());
                let stmt_str = match alias {
                    Some(a) => format!("import {a} \"{pkg}\""),
                    None => format!("import \"{pkg}\""),
                };
                out.push(ImportBinding {
                    local_name: local,
                    statement: stmt_str,
                    is_side_effect: false,
                });
            }
        }
    }
}

fn parse_jvm_import_bindings(stmt: &str, out: &mut Vec<ImportBinding>) {
    let trimmed = stmt.trim();
    if trimmed.contains(".*") {
        out.push(ImportBinding {
            local_name: String::new(),
            statement: trimmed.to_string(),
            is_side_effect: true,
        });
        return;
    }
    let clean = trimmed.trim_end_matches(';').trim();
    let local = clean
        .split_once(" as ")
        .map(|(_, a)| a.trim())
        .unwrap_or_else(|| clean.rsplit('.').next().unwrap_or(clean))
        .to_string();
    out.push(ImportBinding {
        local_name: local,
        statement: trimmed.to_string(),
        is_side_effect: false,
    });
}

fn parse_csharp_using_bindings(stmt: &str, out: &mut Vec<ImportBinding>) {
    // C# namespace `using Foo.Bar;` brings all types in that namespace into scope, so treat as
    // side-effect header unless aliased (`using Alias = Foo.Bar;`).
    let trimmed = stmt.trim();
    let no_semi = trimmed.trim_end_matches(';').trim();
    if let Some(after_using) = no_semi
        .strip_prefix("global using ")
        .or_else(|| no_semi.strip_prefix("using "))
        && let Some((alias, _)) = after_using.split_once('=')
    {
        out.push(ImportBinding {
            local_name: alias.trim().to_string(),
            statement: trimmed.to_string(),
            is_side_effect: false,
        });
        return;
    }
    out.push(ImportBinding {
        local_name: String::new(),
        statement: trimmed.to_string(),
        is_side_effect: true,
    });
}

/// Detect dominant line ending (`\r\n` vs `\n`) of a text file.
pub fn detect_eol(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

/// Return the exclusive line index marking the end of mandatory top-of-file preambles that MUST
/// remain strictly above synthesized imports/uses:
/// - TS/JS: shebang (`#!`), `"use client"`, `"use server"`, `"use strict"`, `@ts-check` / `@jsxImportSource`
/// - Python: shebang, `# -*- coding -*-`, module docstring, and `from __future__ import ...`
/// - Rust: `//!` inner doc comments and `#![...]` inner crate attributes
/// - Go: `//go:build` / `// +build` build constraints and `package <name>` declaration
pub fn extract_file_preamble_end(lang: Language, lines: &[&str]) -> usize {
    match lang {
        Language::TypeScript | Language::JavaScript => {
            let mut last_preamble = 0usize;
            let mut i = 0usize;
            let mut in_block_comment = false;
            while i < lines.len() {
                let t = lines[i].trim();
                if in_block_comment {
                    if t.contains("*/") {
                        in_block_comment = false;
                    }
                    i += 1;
                    continue;
                }
                if t.is_empty() {
                    i += 1;
                    continue;
                }
                if i == 0 && t.starts_with("#!") {
                    last_preamble = i + 1;
                    i += 1;
                    continue;
                }
                if t.starts_with("//") {
                    if t.contains("@ts-") || t.contains("@jsx") {
                        last_preamble = i + 1;
                    }
                    i += 1;
                    continue;
                }
                if t.starts_with("/*") {
                    let has_pragma = t.contains("@jsx") || t.contains("@ts-");
                    if !t.contains("*/") {
                        in_block_comment = true;
                        let mut j = i + 1;
                        let mut pragma_found = has_pragma;
                        while j < lines.len() {
                            if lines[j].contains("@jsx") || lines[j].contains("@ts-") {
                                pragma_found = true;
                            }
                            if lines[j].contains("*/") {
                                if pragma_found {
                                    last_preamble = j + 1;
                                }
                                in_block_comment = false;
                                i = j + 1;
                                break;
                            }
                            j += 1;
                        }
                        if in_block_comment {
                            break;
                        }
                        continue;
                    } else if has_pragma {
                        last_preamble = i + 1;
                    }
                    i += 1;
                    continue;
                }
                let directive = t.trim_end_matches(';').trim();
                if matches!(
                    directive,
                    "\"use client\""
                        | "'use client'"
                        | "\"use server\""
                        | "'use server'"
                        | "\"use strict\""
                        | "'use strict'"
                ) {
                    last_preamble = i + 1;
                    i += 1;
                    continue;
                }
                break;
            }
            last_preamble
        }
        Language::Rust => {
            let mut last_preamble = 0usize;
            let mut i = 0usize;
            let mut attr_bracket_depth = 0i32;
            while i < lines.len() {
                let t = lines[i].trim();
                if attr_bracket_depth > 0 {
                    attr_bracket_depth +=
                        t.matches('[').count() as i32 - t.matches(']').count() as i32;
                    last_preamble = i + 1;
                    i += 1;
                    continue;
                }
                if t.is_empty() || t.starts_with("//") {
                    if t.starts_with("//!") {
                        last_preamble = i + 1;
                    }
                    i += 1;
                    continue;
                }
                if t.starts_with("#![") {
                    attr_bracket_depth =
                        t.matches('[').count() as i32 - t.matches(']').count() as i32;
                    last_preamble = i + 1;
                    i += 1;
                    continue;
                }
                break;
            }
            last_preamble
        }
        Language::Python => {
            let mut last_preamble = 0usize;
            let mut i = 0usize;
            let mut seen_docstring = false;
            while i < lines.len() {
                let t = lines[i].trim();
                if t.is_empty() {
                    i += 1;
                    continue;
                }
                if i == 0 && t.starts_with("#!") {
                    last_preamble = i + 1;
                    i += 1;
                    continue;
                }
                if t.starts_with('#') {
                    if t.contains("coding:") || t.contains("coding=") {
                        last_preamble = i + 1;
                    }
                    i += 1;
                    continue;
                }
                if !seen_docstring && (t.starts_with("\"\"\"") || t.starts_with("'''")) {
                    let delim = &t[..3];
                    seen_docstring = true;
                    let rest = &t[3..];
                    if rest.contains(delim) {
                        last_preamble = i + 1;
                        i += 1;
                    } else {
                        i += 1;
                        while i < lines.len() {
                            if lines[i].contains(delim) {
                                last_preamble = i + 1;
                                i += 1;
                                break;
                            }
                            i += 1;
                        }
                    }
                    continue;
                }
                if t.starts_with("from __future__ import") {
                    let mut paren = t.matches('(').count() as i32 - t.matches(')').count() as i32;
                    last_preamble = i + 1;
                    i += 1;
                    while paren > 0 && i < lines.len() {
                        paren += lines[i].matches('(').count() as i32
                            - lines[i].matches(')').count() as i32;
                        last_preamble = i + 1;
                        i += 1;
                    }
                    continue;
                }
                break;
            }
            last_preamble
        }
        Language::Go | Language::Java | Language::Kotlin => {
            let mut i = 0usize;
            while i < lines.len() {
                let t = lines[i].trim();
                if t.starts_with("package ") {
                    return i + 1;
                }
                i += 1;
            }
            0
        }
        Language::CSharp => {
            let mut last = 0usize;
            for (i, line) in lines.iter().enumerate() {
                let t = line.trim();
                if t.is_empty() || t.starts_with("//") {
                    continue;
                }
                if t.starts_with("#nullable") || t.starts_with("#pragma") {
                    last = i + 1;
                    continue;
                }
                break;
            }
            last
        }
        Language::Schema | Language::Other => 0,
    }
}

/// Synthesize an intermediate modified file when import hunks coexist with split body hunks:
/// preserves mandatory file preambles (`"use client"`, `#![...]`, `from __future__`, `//go:build` +
/// `package`), applies only selected non-import hunks to the body, and splices the minimal subset
/// of old + new `ImportBinding`s referenced by the resulting body!
pub fn synthesize_modified_with_imports(
    lang: Language,
    before: &str,
    after: &str,
    selected_hunks: &[LineHunk],
    old_analysis: &FileAnalysis,
    new_analysis: &FileAnalysis,
    include_side_effects: bool,
) -> Vec<u8> {
    let eol = detect_eol(after);
    let before_lines = split_lines_exact(before);
    let after_lines = split_lines_exact(after);

    let old_preamble_end = extract_file_preamble_end(lang, &before_lines);
    let new_preamble_end = extract_file_preamble_end(lang, &after_lines);
    let preamble_lines = if new_preamble_end > 0 {
        &after_lines[..new_preamble_end]
    } else {
        &before_lines[..old_preamble_end]
    };
    let preamble: String = preamble_lines.concat();

    let old_import_ranges: Vec<(usize, usize)> = old_analysis
        .blocks
        .iter()
        .filter(|b| b.is_import)
        .map(|b| (b.start_line, b.end_line))
        .collect();
    let new_import_ranges: Vec<(usize, usize)> = new_analysis
        .blocks
        .iter()
        .filter(|b| b.is_import)
        .map(|b| (b.start_line, b.end_line))
        .collect();

    let skip_old_line = |ln: usize| {
        ln < old_preamble_end || old_import_ranges.iter().any(|&(s, e)| ln >= s && ln < e)
    };
    let skip_new_line = |ln: usize| {
        ln < new_preamble_end || new_import_ranges.iter().any(|&(s, e)| ln >= s && ln < e)
    };

    // Synthesize the non-import body by applying only selected non-import hunks onto `before`,
    // stripping preamble & old import lines (they are reconstructed cleanly above the body).
    let mut sorted: Vec<&LineHunk> = selected_hunks.iter().collect();
    sorted.sort_by_key(|h| (h.before_start, h.before_end, h.after_start));

    let mut body = String::with_capacity(before.len().max(after.len()));
    let mut cursor = 0usize;
    for hunk in sorted {
        let b_start = hunk.before_start.min(before_lines.len());
        let b_end = hunk.before_end.min(before_lines.len());
        let a_start = hunk.after_start.min(after_lines.len());
        let a_end = hunk.after_end.min(after_lines.len());

        for (ln, line) in before_lines.iter().enumerate().take(b_start).skip(cursor) {
            if !skip_old_line(ln) {
                body.push_str(line);
            }
        }
        for (ln, line) in after_lines.iter().enumerate().take(a_end).skip(a_start) {
            if !skip_new_line(ln) {
                body.push_str(line);
            }
        }
        cursor = cursor.max(b_end);
    }
    for (ln, line) in before_lines.iter().enumerate().skip(cursor) {
        if !skip_old_line(ln) {
            body.push_str(line);
        }
    }

    let body_refs = extract_referenced_identifiers(lang, &body);
    let old_bindings = extract_import_bindings(lang, before, old_analysis);
    let new_bindings = extract_import_bindings(lang, after, new_analysis);

    let header = build_minimal_import_header(
        lang,
        &old_bindings,
        &new_bindings,
        &body_refs,
        include_side_effects,
        &preamble,
        eol,
    );

    assemble_preamble_header_body(&preamble, &header, &body, eol).into_bytes()
}

/// Synthesize a progressive intermediate slice for a newly added (`FileStatus::Added`) file when
/// `--split-new-files` partitions its top-level AST declarations into multiple units.
pub fn synthesize_added_file_blocks(
    lang: Language,
    after: &str,
    selected_block_indices: &[usize],
    new_analysis: &FileAnalysis,
) -> Vec<u8> {
    let eol = detect_eol(after);
    let after_lines = split_lines_exact(after);
    let preamble_end = extract_file_preamble_end(lang, &after_lines);
    let preamble: String = after_lines[..preamble_end].concat();

    let mut body = String::new();
    let mut sorted_blocks: Vec<usize> = selected_block_indices.to_vec();
    sorted_blocks.sort_unstable();
    sorted_blocks.dedup();

    for &bi in &sorted_blocks {
        if let Some(blk) = new_analysis.blocks.get(bi) {
            let s = blk.start_line.max(preamble_end).min(after_lines.len());
            let e = blk.end_line.min(after_lines.len());
            if s >= e {
                continue;
            }
            for line in &after_lines[s..e] {
                body.push_str(line);
            }
            if !body.ends_with('\n') {
                body.push_str(eol);
            }
            body.push_str(eol);
        }
    }

    let body_refs = extract_referenced_identifiers(lang, &body);
    let new_bindings = extract_import_bindings(lang, after, new_analysis);
    let header =
        build_minimal_import_header(lang, &[], &new_bindings, &body_refs, true, &preamble, eol);

    assemble_preamble_header_body(&preamble, &header, &body, eol).into_bytes()
}

fn assemble_preamble_header_body(preamble: &str, header: &str, body: &str, eol: &str) -> String {
    let mut out = String::with_capacity(preamble.len() + header.len() + body.len() + 16);
    if !preamble.is_empty() {
        out.push_str(preamble);
        if !preamble.ends_with('\n') {
            out.push_str(eol);
        }
        if !header.is_empty() || !body.trim().is_empty() {
            out.push_str(eol);
        }
    }
    if !header.is_empty() {
        out.push_str(header);
        if !header.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(eol);
    }
    let body_trimmed = if preamble.is_empty() && header.is_empty() {
        body
    } else {
        body.trim_start_matches(['\r', '\n'])
    };
    out.push_str(body_trimmed);
    out
}

fn build_minimal_import_header(
    _lang: Language,
    old_bindings: &[ImportBinding],
    new_bindings: &[ImportBinding],
    body_refs: &BTreeSet<String>,
    include_side_effects: bool,
    preamble: &str,
    eol: &str,
) -> String {
    let mut emitted_locals: BTreeSet<String> = BTreeSet::new();
    let mut emitted_stmts: BTreeSet<String> = BTreeSet::new();
    let mut lines: Vec<String> = Vec::new();

    // Prefer new bindings first for any identifier referenced in the synthesized body.
    for b in new_bindings {
        // Avoid duplicating `from __future__ import ...` already preserved inside `preamble`.
        if b.statement
            .trim_start()
            .starts_with("from __future__ import")
            && preamble.contains(b.statement.trim())
        {
            continue;
        }
        let needed = (b.is_side_effect && include_side_effects)
            || (!b.local_name.is_empty() && body_refs.contains(&b.local_name));
        if needed && emitted_stmts.insert(b.statement.clone()) {
            if !b.local_name.is_empty() {
                emitted_locals.insert(b.local_name.clone());
            }
            lines.push(b.statement.clone());
        }
    }

    // Retain any old bindings still referenced by untouched V0 blocks unless shadowed by a new one.
    for b in old_bindings {
        if b.statement
            .trim_start()
            .starts_with("from __future__ import")
            && preamble.contains(b.statement.trim())
        {
            continue;
        }
        if !b.local_name.is_empty() && emitted_locals.contains(&b.local_name) {
            continue;
        }
        let needed =
            b.is_side_effect || (!b.local_name.is_empty() && body_refs.contains(&b.local_name));
        if needed && emitted_stmts.insert(b.statement.clone()) {
            if !b.local_name.is_empty() {
                emitted_locals.insert(b.local_name.clone());
            }
            lines.push(b.statement.clone());
        }
    }

    if lines.is_empty() {
        String::new()
    } else {
        format!("{}{eol}", lines.join(eol))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::ast::analyze_source;
    use crate::git::diff::compute_line_hunks;

    #[test]
    fn synthesizes_minimal_ts_imports_per_split_body_hunk() {
        let before = "\
import { Existing } from './existing';

export function keepOld(): Existing {
  return 1 as unknown as Existing;
}

const p1 = 1;
const p2 = 2;
const p3 = 3;
const p4 = 4;

export function alpha() {
  return 1;
}

const q1 = 1;
const q2 = 2;
const q3 = 3;
const q4 = 4;

export function beta() {
  return 2;
}
";
        let after = "\
import { Existing } from './existing';
import { AlphaHelper, BetaHelper } from './helpers';

export function keepOld(): Existing {
  return 1 as unknown as Existing;
}

const p1 = 1;
const p2 = 2;
const p3 = 3;
const p4 = 4;

export function alpha() {
  return AlphaHelper();
}

const q1 = 1;
const q2 = 2;
const q3 = 3;
const q4 = 4;

export function beta() {
  return BetaHelper();
}
";
        let old_a = analyze_source("src/service.ts", before);
        let new_a = analyze_source("src/service.ts", after);
        let (hunks, _, _) = compute_line_hunks(before, after);
        assert_eq!(hunks.len(), 3); // import hunk + alpha hunk + beta hunk

        // Select ONLY the alpha body hunk (hunks[1])!
        let mid_bytes = synthesize_modified_with_imports(
            Language::TypeScript,
            before,
            after,
            &hunks[1..2],
            &old_a,
            &new_a,
            true,
        );
        let mid = String::from_utf8(mid_bytes).unwrap();
        assert!(
            mid.contains("Existing"),
            "must keep untouched V0 import: {mid}"
        );
        assert!(
            mid.contains("AlphaHelper"),
            "must include AlphaHelper import: {mid}"
        );
        assert!(
            !mid.contains("BetaHelper"),
            "must NOT leak unused BetaHelper import into slice 1: {mid}"
        );
        assert!(mid.contains("return AlphaHelper();"));
        assert!(mid.contains("return 2;"));
    }
}
