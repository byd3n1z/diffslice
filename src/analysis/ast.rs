use std::collections::BTreeSet;
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BindingPattern, Declaration, ExportDefaultDeclarationKind, ModuleExportName, Statement,
    TSModuleReference,
};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use regex::Regex;
use rustpython_parser::ast::Ranged;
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

/// Optional database migration chain metadata extracted from Alembic or Django migration files.
#[derive(Debug, Clone, Default)]
pub struct MigrationMeta {
    pub alembic_revision: Option<String>,
    pub alembic_down_revisions: Vec<String>,
    pub django_dependencies: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct FileAnalysis {
    pub language: Option<Language>,
    pub blocks: Vec<AstBlock>,
    pub imports: Vec<ImportRef>,
    pub defined_symbols: BTreeSet<String>,
    pub exported_symbols: BTreeSet<String>,
    pub is_mostly_types: bool,
    pub migration: MigrationMeta,
}

/// Analyze a source file using 100% pure-Rust parsers (`oxc_parser` for TS/JS,
/// `rustpython-parser` for Python, structured pure-Rust parser for Go).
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
    let mut seen_specifiers: BTreeSet<String> = BTreeSet::new();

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
                let spec = decl.source.value.to_string();
                seen_specifiers.insert(spec.clone());
                analysis.imports.push(ImportRef {
                    specifier: spec,
                    py_level: 0,
                    symbols: syms,
                    is_reexport: false,
                });
            }
            Statement::TSImportEqualsDeclaration(decl) => {
                is_import = true;
                if let TSModuleReference::ExternalModuleReference(ext) = &decl.module_reference {
                    let spec = ext.expression.value.to_string();
                    seen_specifiers.insert(spec.clone());
                    analysis.imports.push(ImportRef {
                        specifier: spec,
                        py_level: 0,
                        symbols: vec![decl.id.name.to_string()],
                        is_reexport: false,
                    });
                }
            }
            Statement::ExportAllDeclaration(decl) => {
                is_export = true;
                let spec = decl.source.value.to_string();
                seen_specifiers.insert(spec.clone());
                analysis.imports.push(ImportRef {
                    specifier: spec,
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
                let spec = decl.source.value.to_string();
                seen_specifiers.insert(spec.clone());
                analysis.imports.push(ImportRef {
                    specifier: spec,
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
                // Non-ambient TypeScript enums emit runtime JS objects, so treat as value decl.
                is_type_only = false;
                value_decl_count += 1;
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

    // Also capture dynamic `import("...")` and `require("...")` references for lazy routes/chunks.
    let dyn_re =
        Regex::new(r#"(?:\bimport|\brequire)\s*\(\s*['"]([^'"]+)['"]\s*\)"#).expect("valid regex");
    for cap in dyn_re.captures_iter(text) {
        let spec = cap[1].to_string();
        if seen_specifiers.insert(spec.clone()) {
            analysis.imports.push(ImportRef {
                specifier: spec,
                py_level: 0,
                symbols: Vec::new(),
                is_reexport: false,
            });
        }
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
            false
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
                record_py_import(imp, &mut analysis);
            }
            py_ast::Stmt::ImportFrom(imp) => {
                is_import = true;
                record_py_import_from(path, imp, &mut analysis);
            }
            py_ast::Stmt::FunctionDef(f) => {
                func_count += 1;
                let name = f.name.to_string();
                analysis.defined_symbols.insert(name.clone());
                analysis.exported_symbols.insert(name.clone());
                block_syms.push(name);
                collect_nested_py_imports(path, &f.body, &mut analysis);
            }
            py_ast::Stmt::AsyncFunctionDef(f) => {
                func_count += 1;
                let name = f.name.to_string();
                analysis.defined_symbols.insert(name.clone());
                analysis.exported_symbols.insert(name.clone());
                block_syms.push(name);
                collect_nested_py_imports(path, &f.body, &mut analysis);
            }
            py_ast::Stmt::ClassDef(c) => {
                class_count += 1;
                let name = c.name.to_string();
                analysis.defined_symbols.insert(name.clone());
                analysis.exported_symbols.insert(name.clone());
                block_syms.push(name);
                if c.name.as_str() == "Migration" {
                    extract_django_migration_deps(&c.body, &mut analysis.migration);
                }
                collect_nested_py_imports(path, &c.body, &mut analysis);
            }
            py_ast::Stmt::Assign(a) => {
                for target in &a.targets {
                    if let py_ast::Expr::Name(n) = target {
                        let name = n.id.to_string();
                        extract_alembic_assignment(&name, &a.value, &mut analysis.migration);
                        analysis.defined_symbols.insert(name.clone());
                        block_syms.push(name);
                    }
                }
            }
            py_ast::Stmt::AnnAssign(a) => {
                if let py_ast::Expr::Name(n) = a.target.as_ref() {
                    let name = n.id.to_string();
                    if let Some(val) = &a.value {
                        extract_alembic_assignment(&name, val, &mut analysis.migration);
                    }
                    analysis.defined_symbols.insert(name.clone());
                    block_syms.push(name);
                }
            }
            py_ast::Stmt::If(if_stmt) => {
                // Captures `if TYPE_CHECKING: from ... import ...` and conditional imports!
                let before_cnt = analysis.imports.len();
                collect_nested_py_imports(path, &if_stmt.body, &mut analysis);
                collect_nested_py_imports(path, &if_stmt.orelse, &mut analysis);
                if analysis.imports.len() > before_cnt {
                    is_import = true;
                }
            }
            py_ast::Stmt::Try(try_stmt) => {
                let before_cnt = analysis.imports.len();
                collect_nested_py_imports(path, &try_stmt.body, &mut analysis);
                for h in &try_stmt.handlers {
                    let py_ast::ExceptHandler::ExceptHandler(eh) = h;
                    collect_nested_py_imports(path, &eh.body, &mut analysis);
                }
                collect_nested_py_imports(path, &try_stmt.orelse, &mut analysis);
                collect_nested_py_imports(path, &try_stmt.finalbody, &mut analysis);
                if analysis.imports.len() > before_cnt {
                    is_import = true;
                }
            }
            py_ast::Stmt::With(w) => {
                collect_nested_py_imports(path, &w.body, &mut analysis);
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
        && (func_count == 0
            || path.contains("model")
            || path.contains("schema")
            || path.contains("serializer")
            || path.contains("types"));
    analysis
}

fn record_py_import(imp: &py_ast::StmtImport, analysis: &mut FileAnalysis) {
    for alias in &imp.names {
        analysis.imports.push(ImportRef {
            specifier: alias.name.to_string(),
            py_level: 0,
            symbols: Vec::new(),
            is_reexport: false,
        });
    }
}

fn record_py_import_from(path: &str, imp: &py_ast::StmtImportFrom, analysis: &mut FileAnalysis) {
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

fn collect_nested_py_imports(path: &str, stmts: &[py_ast::Stmt], analysis: &mut FileAnalysis) {
    for stmt in stmts {
        match stmt {
            py_ast::Stmt::Import(imp) => record_py_import(imp, analysis),
            py_ast::Stmt::ImportFrom(imp) => record_py_import_from(path, imp, analysis),
            py_ast::Stmt::If(s) => {
                collect_nested_py_imports(path, &s.body, analysis);
                collect_nested_py_imports(path, &s.orelse, analysis);
            }
            py_ast::Stmt::Try(s) => {
                collect_nested_py_imports(path, &s.body, analysis);
                for h in &s.handlers {
                    let py_ast::ExceptHandler::ExceptHandler(eh) = h;
                    collect_nested_py_imports(path, &eh.body, analysis);
                }
                collect_nested_py_imports(path, &s.orelse, analysis);
                collect_nested_py_imports(path, &s.finalbody, analysis);
            }
            py_ast::Stmt::FunctionDef(f) => collect_nested_py_imports(path, &f.body, analysis),
            py_ast::Stmt::AsyncFunctionDef(f) => collect_nested_py_imports(path, &f.body, analysis),
            py_ast::Stmt::ClassDef(c) => collect_nested_py_imports(path, &c.body, analysis),
            py_ast::Stmt::With(w) => collect_nested_py_imports(path, &w.body, analysis),
            py_ast::Stmt::For(f) => {
                collect_nested_py_imports(path, &f.body, analysis);
                collect_nested_py_imports(path, &f.orelse, analysis);
            }
            py_ast::Stmt::While(w) => {
                collect_nested_py_imports(path, &w.body, analysis);
                collect_nested_py_imports(path, &w.orelse, analysis);
            }
            _ => {}
        }
    }
}

fn extract_py_str(expr: &py_ast::Expr) -> Option<String> {
    if let py_ast::Expr::Constant(c) = expr
        && let py_ast::Constant::Str(s) = &c.value
    {
        return Some(s.clone());
    }
    None
}

fn extract_alembic_assignment(name: &str, value: &py_ast::Expr, meta: &mut MigrationMeta) {
    if name == "revision" {
        if let Some(rev) = extract_py_str(value) {
            meta.alembic_revision = Some(rev);
        }
    } else if name == "down_revision" {
        if let Some(rev) = extract_py_str(value) {
            meta.alembic_down_revisions.push(rev);
        } else if let py_ast::Expr::Tuple(t) = value {
            for elt in &t.elts {
                if let Some(rev) = extract_py_str(elt) {
                    meta.alembic_down_revisions.push(rev);
                }
            }
        } else if let py_ast::Expr::List(l) = value {
            for elt in &l.elts {
                if let Some(rev) = extract_py_str(elt) {
                    meta.alembic_down_revisions.push(rev);
                }
            }
        }
    }
}

fn extract_django_migration_deps(body: &[py_ast::Stmt], meta: &mut MigrationMeta) {
    for stmt in body {
        let value = match stmt {
            py_ast::Stmt::Assign(a)
                if a.targets.iter().any(
                    |t| matches!(t, py_ast::Expr::Name(n) if n.id.as_str() == "dependencies"),
                ) =>
            {
                Some(a.value.as_ref())
            }
            py_ast::Stmt::AnnAssign(a) if matches!(a.target.as_ref(), py_ast::Expr::Name(n) if n.id.as_str() == "dependencies") => {
                a.value.as_deref()
            }
            _ => None,
        };
        if let Some(py_ast::Expr::List(list)) = value {
            for elt in &list.elts {
                if let py_ast::Expr::Tuple(t) = elt
                    && t.elts.len() == 2
                    && let (Some(app), Some(mig)) =
                        (extract_py_str(&t.elts[0]), extract_py_str(&t.elts[1]))
                {
                    meta.django_dependencies.push((app, mig));
                }
            }
        }
    }
}

/// Structured pure-Rust Go parser handling single and grouped `import (...)`, aliased/blank/dot
/// imports, trailing comments, grouped `type/var/const (...)`, and top-level `AstBlock` spans.
fn analyze_go(text: &str) -> FileAnalysis {
    let mut analysis = FileAnalysis::default();
    let import_spec_re =
        Regex::new(r#"^(?:(?:[A-Za-z_][A-Za-z0-9_]*|\.)\s+)?"([^"]+)""#).expect("valid regex");
    let single_decl_re =
        Regex::new(r#"^(func(?:\s*\([^)]*\))?|type|var|const)\s+([A-Za-z_][A-Za-z0-9_]*)"#)
            .expect("valid regex");
    let grouped_member_re = Regex::new(r#"^\s*([A-Za-z_][A-Za-z0-9_]*)\b"#).expect("valid regex");

    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0usize;
    let mut type_decls = 0usize;
    let mut value_decls = 0usize;

    while i < lines.len() {
        let stripped = strip_go_line_comment(lines[i]).trim();
        if stripped.is_empty() || stripped.starts_with("package ") {
            i += 1;
            continue;
        }

        // Grouped `import ( ... )`
        if stripped.starts_with("import") && stripped.contains('(') {
            let start = i;
            let mut end = i + 1;
            if !stripped.contains(')') {
                while end < lines.len() {
                    let inner = strip_go_line_comment(lines[end]).trim();
                    if inner == ")" || inner.starts_with(')') {
                        end += 1;
                        break;
                    }
                    if let Some(cap) = import_spec_re.captures(inner) {
                        analysis.imports.push(ImportRef {
                            specifier: cap[1].to_string(),
                            py_level: 0,
                            symbols: Vec::new(),
                            is_reexport: false,
                        });
                    }
                    end += 1;
                }
            }
            analysis.blocks.push(AstBlock {
                start_line: start,
                end_line: end,
                is_import: true,
                is_export: false,
                is_type_only: false,
                defined_symbols: Vec::new(),
            });
            i = end;
            continue;
        }

        // Single-line `import [alias|_|\.] "pkg"`
        if let Some(rest) = stripped.strip_prefix("import")
            && rest.starts_with(char::is_whitespace)
        {
            if let Some(cap) = import_spec_re.captures(rest.trim()) {
                analysis.imports.push(ImportRef {
                    specifier: cap[1].to_string(),
                    py_level: 0,
                    symbols: Vec::new(),
                    is_reexport: false,
                });
            }
            analysis.blocks.push(AstBlock {
                start_line: i,
                end_line: i + 1,
                is_import: true,
                is_export: false,
                is_type_only: false,
                defined_symbols: Vec::new(),
            });
            i += 1;
            continue;
        }

        // Grouped `type ( ... )`, `var ( ... )`, `const ( ... )`
        if (stripped.starts_with("type ")
            || stripped.starts_with("var ")
            || stripped.starts_with("const "))
            && stripped.contains('(')
            && !stripped.contains(')')
        {
            let is_type_group = stripped.starts_with("type ");
            let start = i;
            let mut end = i + 1;
            let mut paren_depth: i32 = 1;
            let mut brace_depth: i32 = 0;
            let mut block_syms = Vec::new();
            while end < lines.len() && paren_depth > 0 {
                let inner = strip_go_line_comment(lines[end]);
                if brace_depth == 0
                    && paren_depth == 1
                    && let Some(cap) = grouped_member_re.captures(inner)
                {
                    let sym = cap[1].to_string();
                    if !matches!(
                        sym.as_str(),
                        "struct" | "interface" | "func" | "map" | "chan"
                    ) {
                        analysis.defined_symbols.insert(sym.clone());
                        if sym.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                            analysis.exported_symbols.insert(sym.clone());
                        }
                        block_syms.push(sym);
                    }
                }
                for ch in inner.chars() {
                    match ch {
                        '(' => paren_depth += 1,
                        ')' => paren_depth -= 1,
                        '{' => brace_depth += 1,
                        '}' => brace_depth -= 1,
                        _ => {}
                    }
                }
                end += 1;
            }
            if is_type_group {
                type_decls += block_syms.len().max(1);
            } else {
                value_decls += block_syms.len().max(1);
            }
            analysis.blocks.push(AstBlock {
                start_line: start,
                end_line: end,
                is_import: false,
                is_export: block_syms
                    .iter()
                    .any(|s| s.chars().next().is_some_and(|c| c.is_ascii_uppercase())),
                is_type_only: is_type_group,
                defined_symbols: block_syms,
            });
            i = end;
            continue;
        }

        // Top-level `func`, `type`, `var`, `const`
        if let Some(cap) = single_decl_re.captures(stripped) {
            let kind = &cap[1];
            let sym = cap[2].to_string();
            let is_ty = kind == "type";
            if is_ty {
                type_decls += 1;
            } else {
                value_decls += 1;
            }
            analysis.defined_symbols.insert(sym.clone());
            let exported = sym.chars().next().is_some_and(|c| c.is_ascii_uppercase());
            if exported {
                analysis.exported_symbols.insert(sym.clone());
            }

            let start = i;
            let mut end = i + 1;
            let mut brace_depth: i32 =
                stripped.matches('{').count() as i32 - stripped.matches('}').count() as i32;
            while brace_depth > 0 && end < lines.len() {
                let inner = strip_go_line_comment(lines[end]);
                brace_depth +=
                    inner.matches('{').count() as i32 - inner.matches('}').count() as i32;
                end += 1;
            }
            analysis.blocks.push(AstBlock {
                start_line: start,
                end_line: end,
                is_import: false,
                is_export: exported,
                is_type_only: is_ty,
                defined_symbols: vec![sym],
            });
            i = end;
            continue;
        }

        i += 1;
    }

    analysis.is_mostly_types = type_decls > 0 && value_decls == 0;
    analysis
}

fn strip_go_line_comment(line: &str) -> &str {
    let mut in_str = false;
    let mut escaped = false;
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else if b == b'"' {
            in_str = true;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            return &line[..i];
        }
        i += 1;
    }
    line
}

/// Group file hunks into safe, non-overlapping AST-aligned clusters.
///
/// Inspects BOTH `old_analysis` (before lines, catching deleted imports!) and `new_analysis`
/// (after lines, catching added/edited imports!) so import mutations are never split away from
/// code that depends on them.
pub fn group_hunks_safely(
    hunks: &[LineHunk],
    new_analysis: &FileAnalysis,
    old_analysis: Option<&FileAnalysis>,
) -> Vec<Vec<usize>> {
    if hunks.is_empty() {
        return Vec::new();
    }
    if hunks.len() == 1 || new_analysis.blocks.len() < 2 {
        return vec![(0..hunks.len()).collect()];
    }

    for h in hunks {
        let after_end = h.after_end.max(h.after_start + 1);
        for blk in &new_analysis.blocks {
            if blk.is_import
                && ranges_overlap(h.after_start, after_end, blk.start_line, blk.end_line)
            {
                return vec![(0..hunks.len()).collect()];
            }
        }
        if let Some(old_a) = old_analysis {
            let before_end = h.before_end.max(h.before_start + 1);
            for blk in &old_a.blocks {
                if blk.is_import
                    && ranges_overlap(h.before_start, before_end, blk.start_line, blk.end_line)
                {
                    return vec![(0..hunks.len()).collect()];
                }
            }
        }
    }

    let mut groups: Vec<(usize, usize, usize, usize, Vec<usize>)> = Vec::new();
    for (idx, h) in hunks.iter().enumerate() {
        let h_after_end = h.after_end.max(h.after_start + 1);
        let (mut blk_start, mut blk_end) = (h.after_start, h_after_end);
        for blk in &new_analysis.blocks {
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
    fn parses_typescript_imports_exports_and_dynamic_imports() {
        let code = r#"
import { User } from "./models/user.js";
export interface BillingSummary {
  total: number;
}
export async function computeTotal(u: User): Promise<BillingSummary> {
  const mod = await import("./tax/calc.js");
  return { total: mod.rate(u) };
}
"#;
        let analysis = analyze_source("src/billing.ts", code);
        assert_eq!(analysis.imports.len(), 2);
        assert!(
            analysis
                .imports
                .iter()
                .any(|i| i.specifier == "./tax/calc.js")
        );
        assert!(analysis.defined_symbols.contains("BillingSummary"));
        assert!(analysis.defined_symbols.contains("computeTotal"));
    }

    #[test]
    fn parses_python_type_checking_lazy_imports_and_alembic_revisions() {
        let code = r#"
from typing import TYPE_CHECKING
revision = "09f8e7"
down_revision = "a1b2c3"
if TYPE_CHECKING:
    from .models import Invoice

def helper():
    from .tax import rate
    return rate()
"#;
        let analysis = analyze_source("alembic/versions/09f8e7_add_fk.py", code);
        assert_eq!(
            analysis.migration.alembic_revision.as_deref(),
            Some("09f8e7")
        );
        assert_eq!(analysis.migration.alembic_down_revisions, vec!["a1b2c3"]);
        assert!(
            analysis
                .imports
                .iter()
                .any(|i| i.specifier == "models" && i.py_level == 1)
        );
        assert!(
            analysis
                .imports
                .iter()
                .any(|i| i.specifier == "tax" && i.py_level == 1)
        );
    }

    #[test]
    fn parses_go_aliased_grouped_imports_and_decls() {
        let code = r#"
package billing

import (
    "context"
    pb "acme.dev/repo/gen/pb" // generated proto
    _ "github.com/lib/pq"
)

type (
    Invoice struct {
        ID string
    }
    TaxRate float64
)

func ComputeTax(ctx context.Context, inv Invoice) TaxRate {
    return 0.2
}
"#;
        let analysis = analyze_source("internal/billing/tax.go", code);
        assert!(
            analysis
                .imports
                .iter()
                .any(|i| i.specifier == "acme.dev/repo/gen/pb")
        );
        assert!(
            analysis
                .imports
                .iter()
                .any(|i| i.specifier == "github.com/lib/pq")
        );
        assert!(analysis.defined_symbols.contains("Invoice"));
        assert!(analysis.defined_symbols.contains("TaxRate"));
        assert!(analysis.defined_symbols.contains("ComputeTax"));
        assert!(analysis.blocks.len() >= 3);
    }
}
