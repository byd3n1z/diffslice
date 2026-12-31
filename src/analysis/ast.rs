use std::collections::BTreeSet;
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BindingPattern, Declaration, ExportDefaultDeclarationKind, ModuleExportName, Statement,
};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use py_ast::Ranged;
use regex::Regex;
use rustpython_parser::{Parse, ast as py_ast};
use serde::{Deserialize, Serialize};

use crate::git::diff::LineHunk;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    TypeScript,
    JavaScript,
    Python,
    Go,
    Rust,
    Other,
}

impl Language {
    pub fn from_path(path: &str) -> Self {
        let ext = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "ts" | "tsx" | "mts" | "cts" => Self::TypeScript,
            "js" | "jsx" | "mjs" | "cjs" => Self::JavaScript,
            "py" | "pyi" => Self::Python,
            "go" => Self::Go,
            "rs" => Self::Rust,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportRef {
    pub specifier: String,
    /// Relative import level for Python (`from ..foo import bar` => `2`, absolute => `0`).
    pub py_level: usize,
    pub symbols: Vec<String>,
    pub is_reexport: bool,
}

#[derive(Debug, Clone)]
pub struct AstBlock {
    pub start_line: usize,
    pub end_line: usize,
    pub is_import: bool,
    pub is_export: bool,
    pub is_type_only: bool,
    pub defined_symbols: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FileAnalysis {
    pub language: Option<Language>,
    pub blocks: Vec<AstBlock>,
    pub imports: Vec<ImportRef>,
    pub defined_symbols: BTreeSet<String>,
    pub exported_symbols: BTreeSet<String>,
    pub is_mostly_types: bool,
}

/// Analyze a source file using 100% pure-Rust parsers (`oxc_parser` for TS/JS,
/// `rustpython-parser` for Python, structured lexer/regex for Go).
pub fn analyze_source(path: &str, text: &str) -> FileAnalysis {
    let lang = Language::from_path(path);
    let mut analysis = match lang {
        Language::TypeScript | Language::JavaScript => analyze_ts_js(path, text),
        Language::Python => analyze_python(path, text),
        Language::Go => analyze_go(text),
        Language::Rust | Language::Other => FileAnalysis::default(),
    };
    analysis.language = Some(lang);
    analysis
}

fn analyze_ts_js(path: &str, text: &str) -> FileAnalysis {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());
    let ret = Parser::new(&allocator, text, source_type).parse();

    let line_starts = compute_line_starts(text);
    let mut analysis = FileAnalysis::default();
    let mut type_decl_count = 0usize;
    let mut value_decl_count = 0usize;

    for stmt in &ret.program.body {
        let span = stmt.span();
        let start_line = byte_to_line(&line_starts, span.start as usize);
        let end_line = byte_to_line(&line_starts, span.end.saturating_sub(1) as usize) + 1;

        let mut is_import = false;
        let mut is_export = false;
        let mut is_type_only = false;
        let mut block_syms = Vec::new();

        match stmt {
            Statement::ImportDeclaration(decl) => {
                is_import = true;
                let mut syms = Vec::new();
                if let Some(specs) = &decl.specifiers {
                    for s in specs {
                        syms.push(s.name().to_string());
                    }
                }
                analysis.imports.push(ImportRef {
                    specifier: decl.source.value.to_string(),
                    py_level: 0,
                    symbols: syms,
                    is_reexport: false,
                });
            }
            Statement::ExportAllDeclaration(decl) => {
                is_export = true;
                analysis.imports.push(ImportRef {
                    specifier: decl.source.value.to_string(),
                    py_level: 0,
                    symbols: decl
                        .exported
                        .as_ref()
                        .map(|e| vec![export_name_to_string(e)])
                        .unwrap_or_default(),
                    is_reexport: true,
                });
            }
            Statement::ExportFromDeclaration(decl) => {
                is_export = true;
                let syms: Vec<String> = decl
                    .specifiers
                    .iter()
                    .map(|s| export_name_to_string(&s.exported))
                    .collect();
                for sym in &syms {
                    analysis.exported_symbols.insert(sym.clone());
                    analysis.defined_symbols.insert(sym.clone());
                }
                analysis.imports.push(ImportRef {
                    specifier: decl.source.value.to_string(),
                    py_level: 0,
                    symbols: syms.clone(),
                    is_reexport: true,
                });
                block_syms.extend(syms);
            }
            Statement::ExportNamedDeclaration(decl) => {
                is_export = true;
                for s in &decl.specifiers {
                    let name = export_name_to_string(&s.exported);
                    analysis.exported_symbols.insert(name.clone());
                    block_syms.push(name);
                }
            }
            Statement::ExportDeclaration(decl) => {
                is_export = true;
                let (syms, is_ty) = extract_ts_declaration(&decl.declaration);
                is_type_only = is_ty;
                if is_ty {
                    type_decl_count += 1;
                } else {
                    value_decl_count += 1;
                }
                for sym in syms {
                    analysis.defined_symbols.insert(sym.clone());
                    analysis.exported_symbols.insert(sym.clone());
                    block_syms.push(sym);
                }
            }
            Statement::ExportDefaultDeclaration(decl) => {
                is_export = true;
                value_decl_count += 1;
                analysis.exported_symbols.insert("default".to_string());
                if let ExportDefaultDeclarationKind::FunctionDeclaration(f) = &decl.declaration {
                    if let Some(id) = &f.id {
                        let name = id.name.to_string();
                        analysis.defined_symbols.insert(name.clone());
                        block_syms.push(name);
                    }
                } else if let ExportDefaultDeclarationKind::ClassDeclaration(c) = &decl.declaration
                    && let Some(id) = &c.id
                {
                    let name = id.name.to_string();
                    analysis.defined_symbols.insert(name.clone());
                    block_syms.push(name);
                }
            }
            Statement::FunctionDeclaration(f) => {
                value_decl_count += 1;
                if let Some(id) = &f.id {
                    let name = id.name.to_string();
                    analysis.defined_symbols.insert(name.clone());
                    block_syms.push(name);
                }
            }
            Statement::ClassDeclaration(c) => {
                value_decl_count += 1;
                if let Some(id) = &c.id {
                    let name = id.name.to_string();
                    analysis.defined_symbols.insert(name.clone());
                    block_syms.push(name);
                }
            }
            Statement::VariableDeclaration(v) => {
                value_decl_count += 1;
                for d in &v.declarations {
                    collect_binding_names(&d.id, &mut block_syms);
                }
                for sym in &block_syms {
                    analysis.defined_symbols.insert(sym.clone());
                }
            }
            Statement::TSInterfaceDeclaration(i) => {
                is_type_only = true;
                type_decl_count += 1;
                let name = i.id.name.to_string();
                analysis.defined_symbols.insert(name.clone());
                block_syms.push(name);
            }
            Statement::TSTypeAliasDeclaration(t) => {
                is_type_only = true;
                type_decl_count += 1;
                let name = t.id.name.to_string();
                analysis.defined_symbols.insert(name.clone());
                block_syms.push(name);
            }
            Statement::TSEnumDeclaration(e) => {
                is_type_only = true;
                type_decl_count += 1;
                let name = e.id.name.to_string();
                analysis.defined_symbols.insert(name.clone());
                block_syms.push(name);
            }
            _ => {}
        }

        analysis.blocks.push(AstBlock {
            start_line,
            end_line,
            is_import,
            is_export,
            is_type_only,
            defined_symbols: block_syms,
        });
    }

    analysis.is_mostly_types = type_decl_count > 0 && value_decl_count == 0;
    analysis
}

fn extract_ts_declaration(decl: &Declaration<'_>) -> (Vec<String>, bool) {
    let mut syms = Vec::new();
    let is_ty = match decl {
        Declaration::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                syms.push(id.name.to_string());
            }
            false
        }
        Declaration::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                syms.push(id.name.to_string());
            }
            false
        }
        Declaration::VariableDeclaration(v) => {
            for d in &v.declarations {
                collect_binding_names(&d.id, &mut syms);
            }
            false
        }
        Declaration::TSInterfaceDeclaration(i) => {
            syms.push(i.id.name.to_string());
            true
        }
        Declaration::TSTypeAliasDeclaration(t) => {
            syms.push(t.id.name.to_string());
            true
        }
        Declaration::TSEnumDeclaration(e) => {
            syms.push(e.id.name.to_string());
            true
        }
        _ => false,
    };
    (syms, is_ty)
}

fn collect_binding_names(pat: &BindingPattern<'_>, out: &mut Vec<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.to_string()),
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_binding_names(&prop.value, out);
            }
            if let Some(rest) = &obj.rest {
                collect_binding_names(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for elem in arr.elements.iter().flatten() {
                collect_binding_names(elem, out);
            }
            if let Some(rest) = &arr.rest {
                collect_binding_names(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(assign) => {
            collect_binding_names(&assign.left, out);
        }
    }
}

fn export_name_to_string(name: &ModuleExportName<'_>) -> String {
    match name {
        ModuleExportName::IdentifierName(id) => id.name.to_string(),
        ModuleExportName::IdentifierReference(id) => id.name.to_string(),
        ModuleExportName::StringLiteral(s) => s.value.to_string(),
    }
}

fn analyze_python(path: &str, text: &str) -> FileAnalysis {
    let mut analysis = FileAnalysis::default();
    let Ok(suite) = py_ast::Suite::parse(text, path) else {
        return analysis;
    };

    let line_starts = compute_line_starts(text);
    let mut class_count = 0usize;
    let mut func_count = 0usize;

    for stmt in &suite {
        let range = stmt.range();
        let start_byte: usize = range.start().into();
        let end_byte: usize = range.end().into();
        let start_line = byte_to_line(&line_starts, start_byte);
        let end_line = byte_to_line(&line_starts, end_byte.saturating_sub(1)) + 1;

        let mut is_import = false;
        let mut block_syms = Vec::new();

        match stmt {
            py_ast::Stmt::Import(imp) => {
                is_import = true;
                for alias in &imp.names {
                    analysis.imports.push(ImportRef {
                        specifier: alias.name.to_string(),
                        py_level: 0,
                        symbols: Vec::new(),
                        is_reexport: false,
                    });
                }
            }
            py_ast::Stmt::ImportFrom(imp) => {
                is_import = true;
                let level = imp.level.as_ref().map(|l| l.to_u32() as usize).unwrap_or(0);
                let module = imp
                    .module
                    .as_ref()
                    .map(|m| m.to_string())
                    .unwrap_or_default();
                let syms: Vec<String> = imp.names.iter().map(|a| a.name.to_string()).collect();
                analysis.imports.push(ImportRef {
                    specifier: module,
                    py_level: level,
                    symbols: syms,
                    is_reexport: path.ends_with("__init__.py"),
                });
            }
            py_ast::Stmt::FunctionDef(f) => {
                func_count += 1;
                let name = f.name.to_string();
                analysis.defined_symbols.insert(name.clone());
                analysis.exported_symbols.insert(name.clone());
                block_syms.push(name);
            }
            py_ast::Stmt::AsyncFunctionDef(f) => {
                func_count += 1;
                let name = f.name.to_string();
                analysis.defined_symbols.insert(name.clone());
                analysis.exported_symbols.insert(name.clone());
                block_syms.push(name);
            }
            py_ast::Stmt::ClassDef(c) => {
                class_count += 1;
                let name = c.name.to_string();
                analysis.defined_symbols.insert(name.clone());
                analysis.exported_symbols.insert(name.clone());
                block_syms.push(name);
            }
            py_ast::Stmt::Assign(a) => {
                for target in &a.targets {
                    if let py_ast::Expr::Name(n) = target {
                        let name = n.id.to_string();
                        analysis.defined_symbols.insert(name.clone());
                        block_syms.push(name);
                    }
                }
            }
            py_ast::Stmt::AnnAssign(a) => {
                if let py_ast::Expr::Name(n) = a.target.as_ref() {
                    let name = n.id.to_string();
                    analysis.defined_symbols.insert(name.clone());
                    block_syms.push(name);
                }
            }
            _ => {}
        }

        analysis.blocks.push(AstBlock {
            start_line,
            end_line,
            is_import,
            is_export: !block_syms.is_empty(),
            is_type_only: false,
            defined_symbols: block_syms,
        });
    }

    analysis.is_mostly_types = class_count > 0
        && func_count == 0
        && (path.contains("model") || path.contains("schema") || path.contains("types"));
    analysis
}

fn analyze_go(text: &str) -> FileAnalysis {
    let mut analysis = FileAnalysis::default();
    let import_re = Regex::new(r#"(?m)^\s*(?:import\s+)?"([^"]+)"\s*$"#).expect("valid regex");
    let decl_re =
        Regex::new(r#"(?m)^(?:func(?:\s*\([^)]*\))?|type|var|const)\s+([A-Za-z_][A-Za-z0-9_]*)"#)
            .expect("valid regex");

    for cap in import_re.captures_iter(text) {
        if let Some(m) = cap.get(1) {
            analysis.imports.push(ImportRef {
                specifier: m.as_str().to_string(),
                py_level: 0,
                symbols: Vec::new(),
                is_reexport: false,
            });
        }
    }
    for cap in decl_re.captures_iter(text) {
        if let Some(m) = cap.get(1) {
            let sym = m.as_str().to_string();
            analysis.defined_symbols.insert(sym.clone());
            if sym.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                analysis.exported_symbols.insert(sym);
            }
        }
    }
    analysis
}

/// Group file hunks into safe, non-overlapping AST-aligned clusters.
///
/// Safety rule:
/// - Only splits a single modified file into multiple groups if:
///   1. The file has at least 2 top-level AST blocks,
///   2. None of the hunks edit import statements (which couple the whole file),
///   3. Separate groups are >3 lines apart in both `before` and `after` line spaces and map to
///      disjoint top-level AST blocks.
/// - Otherwise returns a single cluster containing all hunks so partial synthesis never breaks
///   syntax or import headers.
pub fn group_hunks_safely(hunks: &[LineHunk], analysis: &FileAnalysis) -> Vec<Vec<usize>> {
    if hunks.is_empty() {
        return Vec::new();
    }
    if hunks.len() == 1 || analysis.blocks.len() < 2 {
        return vec![(0..hunks.len()).collect()];
    }

    // If any hunk touches an import block, keep the whole file atomic in v0.1 to guarantee
    // syntactically and semantically clean slices.
    for h in hunks {
        for blk in &analysis.blocks {
            if blk.is_import
                && ranges_overlap(
                    h.after_start,
                    h.after_end.max(h.after_start + 1),
                    blk.start_line,
                    blk.end_line,
                )
            {
                return vec![(0..hunks.len()).collect()];
            }
        }
    }

    // Map each hunk to the range of top-level AST blocks it intersects.
    let mut groups: Vec<(usize, usize, usize, usize, Vec<usize>)> = Vec::new();
    for (idx, h) in hunks.iter().enumerate() {
        let h_after_end = h.after_end.max(h.after_start + 1);
        let (mut blk_start, mut blk_end) = (h.after_start, h_after_end);
        for blk in &analysis.blocks {
            if ranges_overlap(h.after_start, h_after_end, blk.start_line, blk.end_line) {
                blk_start = blk_start.min(blk.start_line);
                blk_end = blk_end.max(blk.end_line);
            }
        }

        if let Some(last) = groups.last_mut() {
            let before_gap = h.before_start.saturating_sub(last.1);
            let after_gap = blk_start.saturating_sub(last.3);
            let overlaps_block = blk_start < last.3;
            if overlaps_block || before_gap <= 3 || after_gap <= 3 {
                last.1 = last.1.max(h.before_end);
                last.2 = last.2.min(blk_start);
                last.3 = last.3.max(blk_end);
                last.4.push(idx);
                continue;
            }
        }

        groups.push((h.before_start, h.before_end, blk_start, blk_end, vec![idx]));
    }

    groups.into_iter().map(|g| g.4).collect()
}

fn ranges_overlap(a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> bool {
    a_start < b_end && b_start < a_end
}

fn compute_line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn byte_to_line(line_starts: &[usize], byte_offset: usize) -> usize {
    match line_starts.binary_search(&byte_offset) {
        Ok(line) => line,
        Err(next_line) => next_line.saturating_sub(1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_typescript_imports_and_exports() {
        let code = r#"
import { User } from "./models/user.js";
export interface BillingSummary {
  total: number;
}
export function computeTotal(u: User): BillingSummary {
  return { total: 42 };
}
"#;
        let analysis = analyze_source("src/billing.ts", code);
        assert_eq!(analysis.imports.len(), 1);
        assert_eq!(analysis.imports[0].specifier, "./models/user.js");
        assert!(analysis.defined_symbols.contains("BillingSummary"));
        assert!(analysis.defined_symbols.contains("computeTotal"));
        assert!(analysis.exported_symbols.contains("computeTotal"));
    }

    #[test]
    fn parses_python_imports_and_defs() {
        let code = r#"
from .models import Invoice
import utils.math

class BillingService:
    def run(self):
        return Invoice()

def helper():
    return 1
"#;
        let analysis = analyze_source("app/billing.py", code);
        assert_eq!(analysis.imports.len(), 2);
        assert_eq!(analysis.imports[0].py_level, 1);
        assert_eq!(analysis.imports[0].specifier, "models");
        assert!(analysis.defined_symbols.contains("BillingService"));
        assert!(analysis.defined_symbols.contains("helper"));
    }
}
