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

use crate::analysis::lexer::{LexMode, LexState};
use crate::git::diff::LineHunk;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    TypeScript,
    JavaScript,
    Python,
    Go,
    Rust,
    Java,
    Kotlin,
    CSharp,
    Schema,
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
            "java" => Self::Java,
            "kt" | "kts" => Self::Kotlin,
            "cs" => Self::CSharp,
            "proto" | "prisma" | "graphql" | "gql" => Self::Schema,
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

/// Rust `mod foo;` (or `#[path = "..."] mod foo;`) submodule declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustModDecl {
    pub name: String,
    pub explicit_path: Option<String>,
    pub is_cfg_test: bool,
}

#[derive(Debug, Clone, Default)]
pub struct FileAnalysis {
    pub language: Option<Language>,
    pub fallback_reason: Option<&'static str>,
    pub package_name: Option<String>,
    pub blocks: Vec<AstBlock>,
    pub imports: Vec<ImportRef>,
    pub defined_symbols: BTreeSet<String>,
    pub exported_symbols: BTreeSet<String>,
    pub is_mostly_types: bool,
    pub migration: MigrationMeta,
    pub rust_mod_decls: Vec<RustModDecl>,
}

impl FileAnalysis {
    /// Parser coverage, distinct from type checking and compiler verification.
    pub fn coverage(&self) -> &'static str {
        if self.fallback_reason.is_some() {
            "fallback"
        } else if matches!(
            self.language,
            Some(Language::TypeScript | Language::JavaScript | Language::Python)
        ) {
            "complete"
        } else {
            "partial"
        }
    }
}

/// Analyze a source file using 100% pure-Rust parsers (`oxc_parser` for TS/JS,
/// `rustpython-parser` for Python, and LexState-backed structured parsers for Go, Rust,
/// Java/Kotlin, C#/.NET, and Protobuf/Prisma/GraphQL schemas).
pub fn analyze_source(path: &str, text: &str) -> FileAnalysis {
    let lang = Language::from_path(path);
    let mut analysis = match lang {
        Language::TypeScript | Language::JavaScript => analyze_ts_js(path, text),
        Language::Python => analyze_python(path, text),
        Language::Go => analyze_go(text),
        Language::Rust => analyze_rust(text),
        Language::Java => analyze_jvm(text, false),
        Language::Kotlin => analyze_jvm(text, true),
        Language::CSharp => analyze_csharp(text),
        Language::Schema => analyze_schema(path, text),
        Language::Other => FileAnalysis::default(),
    };
    analysis.language = Some(lang);
    if analysis
        .blocks
        .windows(2)
        .any(|w| (w[0].is_import || w[1].is_import) && w[0].end_line > w[1].start_line)
    {
        analysis.fallback_reason = Some("multiple statements on an import line");
    }
    analysis
}

fn analyze_ts_js(path: &str, text: &str) -> FileAnalysis {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());
    let ret = Parser::new(&allocator, text, source_type).parse();

    if !ret.diagnostics.is_empty() {
        return FileAnalysis {
            fallback_reason: Some("TypeScript / JavaScript parse error"),
            ..Default::default()
        };
    }
    let line_starts = compute_line_starts(text);
    let mut analysis = FileAnalysis::default();
    let mut type_decl_count = 0usize;
    let mut value_decl_count = 0usize;
    let mut seen_specifiers: BTreeSet<String> = BTreeSet::new();

    // The import ledger works at file scope. Keep the complete source when an
    // inner binding could be mistaken for an imported reference in a partial body.
    let mut locals = Vec::new();
    for stmt in &ret.program.body {
        match stmt {
            Statement::FunctionDeclaration(f) => ts_local_names(f, &mut locals),
            Statement::ExportDeclaration(d) => {
                if let Declaration::FunctionDeclaration(f) = &d.declaration {
                    ts_local_names(f, &mut locals);
                }
            }
            Statement::ExportDefaultDeclaration(d) => {
                if let ExportDefaultDeclarationKind::FunctionDeclaration(f) = &d.declaration {
                    ts_local_names(f, &mut locals);
                }
            }
            _ => {}
        }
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

    if !locals.is_empty()
        && analysis
            .imports
            .iter()
            .filter(|i| !i.is_reexport)
            .flat_map(|i| &i.symbols)
            .any(|name| locals.contains(name))
    {
        analysis.fallback_reason = Some("local binding shadows an import");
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

fn ts_local_names(function: &oxc_ast::ast::Function<'_>, names: &mut Vec<String>) {
    for p in &function.params.items {
        collect_binding_names(&p.pattern, names);
    }
    if let Some(p) = &function.params.rest {
        collect_binding_names(&p.rest.argument, names);
    }
    if let Some(body) = &function.body {
        for stmt in &body.statements {
            if let Statement::VariableDeclaration(decl) = stmt {
                for v in &decl.declarations {
                    collect_binding_names(&v.id, names);
                }
            }
        }
    }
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
        analysis.fallback_reason = Some("Python parse error");
        return analysis;
    };

    let line_starts = compute_line_starts(text);
    let mut class_count = 0usize;
    let mut func_count = 0usize;

    let mut locals = BTreeSet::new();
    let mut imported = BTreeSet::new();
    for stmt in &suite {
        match stmt {
            py_ast::Stmt::FunctionDef(f) => py_local_names(&f.args, &f.body, &mut locals),
            py_ast::Stmt::AsyncFunctionDef(f) => py_local_names(&f.args, &f.body, &mut locals),
            py_ast::Stmt::Import(i) => py_alias_names(&i.names, &mut imported),
            py_ast::Stmt::ImportFrom(i) => py_alias_names(&i.names, &mut imported),
            _ => {}
        }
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

    if !locals.is_disjoint(&imported) || !analysis.defined_symbols.is_disjoint(&imported) {
        analysis.fallback_reason = Some("local binding shadows an import");
    }
    analysis.is_mostly_types = class_count > 0
        && (func_count == 0
            || path.contains("model")
            || path.contains("schema")
            || path.contains("serializer")
            || path.contains("types"));
    analysis
}

fn py_alias_names(aliases: &[py_ast::Alias], out: &mut BTreeSet<String>) {
    for alias in aliases {
        let name = alias
            .asname
            .as_ref()
            .map(|n| n.as_str())
            .unwrap_or_else(|| alias.name.as_str().split('.').next().unwrap_or_default());
        out.insert(name.to_string());
    }
}

fn py_local_names(args: &py_ast::Arguments, body: &[py_ast::Stmt], out: &mut BTreeSet<String>) {
    for arg in args
        .posonlyargs
        .iter()
        .chain(&args.args)
        .chain(&args.kwonlyargs)
    {
        out.insert(arg.def.arg.to_string());
    }
    for arg in args.vararg.iter().chain(&args.kwarg) {
        out.insert(arg.arg.to_string());
    }
    for stmt in body {
        match stmt {
            py_ast::Stmt::Import(i) => py_alias_names(&i.names, out),
            py_ast::Stmt::ImportFrom(i) => py_alias_names(&i.names, out),
            py_ast::Stmt::Assign(a) => {
                for name in &a.targets {
                    if let py_ast::Expr::Name(n) = name {
                        out.insert(n.id.to_string());
                    }
                }
            }
            _ => {}
        }
    }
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
            let mut lex = LexState::new(LexMode::Go);
            let (mut brace_depth, _) = lex.scan_line(lines[i]);
            while (brace_depth > 0 || !lex.is_normal()) && end < lines.len() {
                let (d, _) = lex.scan_line(lines[end]);
                brace_depth += d;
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

/// Structured pure-Rust analyzer for Rust (`.rs`) files: extracts `mod foo;` declarations
/// (including `#[path = "..."]` and `#[cfg(test)]`), expands nested `use crate::{a, b::C};` trees,
/// and records brace-balanced top-level `AstBlock` spans.
fn analyze_rust(text: &str) -> FileAnalysis {
    let mut analysis = FileAnalysis::default();
    let mod_decl_re = Regex::new(r#"^(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;"#)
        .expect("valid regex");
    let path_attr_re = Regex::new(r#"#\[\s*path\s*=\s*"([^"]+)"\s*\]"#).expect("valid regex");
    let item_re = Regex::new(
        r#"^(?:pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?(?:async\s+)?(?:const\s+)?(fn|struct|enum|trait|type|const|static|mod|impl|macro_rules!)\s*(?:<[^>]*>\s*)?([A-Za-z_][A-Za-z0-9_]*)?"#,
    )
    .expect("valid regex");

    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0usize;
    let mut pending_cfg_test = false;
    let mut pending_path_attr: Option<String> = None;
    let mut pending_attr_start: Option<usize> = None;
    let mut type_decls = 0usize;
    let mut value_decls = 0usize;

    while i < lines.len() {
        let stripped = strip_go_line_comment(lines[i]).trim();
        if stripped.is_empty() {
            i += 1;
            continue;
        }

        // Inner crate attributes `#![...]`
        if stripped.starts_with("#![") {
            i += 1;
            continue;
        }

        // Outer attributes `#[...]`
        if stripped.starts_with("#[") {
            if pending_attr_start.is_none() {
                pending_attr_start = Some(i);
            }
            if stripped.contains("cfg(test)") {
                pending_cfg_test = true;
            }
            if let Some(cap) = path_attr_re.captures(stripped) {
                pending_path_attr = Some(cap[1].to_string());
            }
            i += 1;
            continue;
        }

        let block_start = pending_attr_start.take().unwrap_or(i);
        let is_cfg_test = std::mem::take(&mut pending_cfg_test);
        let explicit_path = pending_path_attr.take();

        // `use ...;` (single or multi-line brace groups)
        if stripped.starts_with("use ")
            || (stripped.starts_with("pub") && stripped.contains(" use "))
        {
            let is_reexport = stripped.starts_with("pub");
            let mut end = i + 1;
            let mut full = stripped.to_string();
            while !full.contains(';') && end < lines.len() {
                full.push(' ');
                full.push_str(strip_go_line_comment(lines[end]).trim());
                end += 1;
            }
            for expanded in expand_rust_use_statement(&full) {
                analysis.imports.push(ImportRef {
                    specifier: expanded,
                    py_level: 0,
                    symbols: Vec::new(),
                    is_reexport,
                });
            }
            analysis.blocks.push(AstBlock {
                start_line: block_start,
                end_line: end,
                is_import: true,
                is_export: is_reexport,
                is_type_only: false,
                defined_symbols: Vec::new(),
            });
            i = end;
            continue;
        }

        // External file module declaration: `mod foo;`
        if let Some(cap) = mod_decl_re.captures(stripped) {
            let name = cap[1].to_string();
            analysis.rust_mod_decls.push(RustModDecl {
                name: name.clone(),
                explicit_path,
                is_cfg_test,
            });
            analysis.defined_symbols.insert(name.clone());
            if stripped.starts_with("pub") {
                analysis.exported_symbols.insert(name.clone());
            }
            analysis.blocks.push(AstBlock {
                start_line: block_start,
                end_line: i + 1,
                is_import: false,
                is_export: stripped.starts_with("pub"),
                is_type_only: false,
                defined_symbols: vec![name],
            });
            i += 1;
            continue;
        }

        // Top-level Rust items (`fn`, `struct`, `enum`, `trait`, `type`, `impl`, inline `mod`, etc.)
        if let Some(cap) = item_re.captures(stripped) {
            let kind = &cap[1];
            let sym = cap.get(2).map(|m| m.as_str().to_string());
            let is_pub = stripped.starts_with("pub");
            let is_ty = matches!(kind, "struct" | "enum" | "trait" | "type");
            if is_ty {
                type_decls += 1;
            } else if kind != "mod" || !is_cfg_test {
                value_decls += 1;
            }

            let mut block_syms = Vec::new();
            if let Some(name) = sym
                && kind != "impl"
            {
                analysis.defined_symbols.insert(name.clone());
                if is_pub {
                    analysis.exported_symbols.insert(name.clone());
                }
                block_syms.push(name);
            }

            let mut end = i + 1;
            let mut lex = LexState::new(LexMode::Rust);
            let (mut brace_depth, first_code) = lex.scan_line(lines[i]);
            let mut ended_with_semi =
                brace_depth == 0 && lex.is_normal() && first_code.trim().ends_with(';');
            while !ended_with_semi && end < lines.len() {
                if brace_depth == 0 && lex.is_normal() && first_code.contains('}') && end == i + 1 {
                    break;
                }
                let (d, code) = lex.scan_line(lines[end]);
                brace_depth += d;
                if brace_depth <= 0
                    && lex.is_normal()
                    && (code.contains('}') || code.trim().ends_with(';'))
                {
                    end += 1;
                    break;
                }
                end += 1;
                if brace_depth == 0 && lex.is_normal() && code.trim().ends_with(';') {
                    ended_with_semi = true;
                }
            }

            analysis.blocks.push(AstBlock {
                start_line: block_start,
                end_line: end,
                is_import: false,
                is_export: is_pub,
                is_type_only: is_ty,
                defined_symbols: block_syms,
            });
            i = end;
            continue;
        }

        i += 1;
    }

    analysis.is_mostly_types = type_decls > 0 && value_decls == 0;
    analysis
}

/// Expand a Rust `use` statement (including nested brace trees like
/// `use crate::git::{GitRepo, diff::FileDiff};`) into individual module/item paths.
fn expand_rust_use_statement(stmt: &str) -> Vec<String> {
    let Some(use_pos) = stmt.find("use ") else {
        return Vec::new();
    };
    let body = stmt[(use_pos + 4)..].trim().trim_end_matches(';').trim();
    let mut out = Vec::new();
    expand_rust_use_tree("", body, &mut out);
    out
}

fn expand_rust_use_tree(prefix: &str, expr: &str, out: &mut Vec<String>) {
    let trimmed = expr.trim();
    if trimmed.is_empty() || trimmed == "*" {
        if !prefix.is_empty() {
            out.push(prefix.to_string());
        }
        return;
    }
    if let Some(brace_start) = trimmed.find('{')
        && let Some(brace_end) = trimmed.rfind('}')
    {
        let head = trimmed[..brace_start].trim().trim_end_matches("::");
        let new_prefix = if prefix.is_empty() {
            head.to_string()
        } else if head.is_empty() {
            prefix.to_string()
        } else {
            format!("{prefix}::{head}")
        };
        let inner = &trimmed[(brace_start + 1)..brace_end];
        for item in split_top_level_commas(inner) {
            expand_rust_use_tree(&new_prefix, item, out);
        }
        return;
    }

    let without_alias = trimmed
        .split_once(" as ")
        .map(|(left, _)| left.trim())
        .unwrap_or(trimmed);
    let full = if without_alias == "self" {
        prefix.to_string()
    } else if prefix.is_empty() {
        without_alias.to_string()
    } else {
        format!("{prefix}::{without_alias}")
    };
    if !full.is_empty() {
        out.push(full);
    }
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&s[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

/// Structured pure-Rust analyzer for Java and Kotlin files.
fn analyze_jvm(text: &str, is_kotlin: bool) -> FileAnalysis {
    let mut analysis = FileAnalysis::default();
    let pkg_re = Regex::new(r"^package\s+([A-Za-z0-9_.]+)\s*;?").expect("valid regex");
    let imp_re = Regex::new(
        r"^import\s+(static\s+)?([A-Za-z0-9_.*]+)(?:\s+as\s+([A-Za-z_][A-Za-z0-9_]*))?\s*;?",
    )
    .expect("valid regex");
    let decl_re = Regex::new(
        r"^(?:(?:public|private|protected|internal|abstract|final|sealed|open|data|value|enum|static|suspend|inline)\s+)*(class|interface|enum|record|object|fun|typealias)\s+(?:<[^>]*>\s*)?([A-Za-z_][A-Za-z0-9_]*)",
    )
    .expect("valid regex");

    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0usize;
    let mut type_decls = 0usize;
    let mut value_decls = 0usize;
    let mut lex = LexState::new(LexMode::CFamily);

    while i < lines.len() {
        let (delta, code) = lex.scan_line(lines[i]);
        let trimmed = code.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        if let Some(cap) = pkg_re.captures(trimmed) {
            analysis.package_name = Some(cap[1].to_string());
            i += 1;
            continue;
        }
        if let Some(cap) = imp_re.captures(trimmed) {
            let spec = cap[2].to_string();
            let leaf = cap
                .get(3)
                .map(|m| m.as_str().to_string())
                .unwrap_or_else(|| spec.rsplit('.').next().unwrap_or(&spec).to_string());
            analysis.imports.push(ImportRef {
                specifier: spec,
                py_level: 0,
                symbols: if leaf == "*" { Vec::new() } else { vec![leaf] },
                is_reexport: false,
            });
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
        if let Some(cap) = decl_re.captures(trimmed) {
            let kind = &cap[1];
            let sym = cap[2].to_string();
            let is_ty = matches!(kind, "interface" | "enum" | "record" | "typealias")
                || (is_kotlin && trimmed.contains("data class"));
            if is_ty {
                type_decls += 1;
            } else {
                value_decls += 1;
            }
            let is_pub = !trimmed.contains("private ");
            analysis.defined_symbols.insert(sym.clone());
            if is_pub {
                analysis.exported_symbols.insert(sym.clone());
            }
            let start = i;
            let mut end = i + 1;
            let mut brace_depth = delta;
            while (brace_depth > 0 || !lex.is_normal()) && end < lines.len() {
                let (d, _) = lex.scan_line(lines[end]);
                brace_depth += d;
                end += 1;
            }
            analysis.blocks.push(AstBlock {
                start_line: start,
                end_line: end,
                is_import: false,
                is_export: is_pub,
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

/// Structured pure-Rust analyzer for C# / .NET source files.
fn analyze_csharp(text: &str) -> FileAnalysis {
    let mut analysis = FileAnalysis::default();
    let ns_re = Regex::new(r"^namespace\s+([A-Za-z0-9_.]+)").expect("valid regex");
    let using_re =
        Regex::new(r"^(?:global\s+)?using\s+(?:static\s+)?(?:[A-Za-z_][A-Za-z0-9_]*\s*=\s*)?([A-Za-z0-9_.]+)\s*;")
            .expect("valid regex");
    let decl_re = Regex::new(
        r"^(?:(?:public|private|protected|internal|abstract|sealed|static|partial|readonly|ref)\s+)*(class|record|struct|interface|enum)\s+(?:class\s+|struct\s+)?([A-Za-z_][A-Za-z0-9_]*)",
    )
    .expect("valid regex");

    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0usize;
    let mut type_decls = 0usize;
    let mut value_decls = 0usize;
    let mut lex = LexState::new(LexMode::CFamily);

    while i < lines.len() {
        let (delta, code) = lex.scan_line(lines[i]);
        let trimmed = code.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        if let Some(cap) = ns_re.captures(trimmed) {
            analysis.package_name = Some(cap[1].to_string());
            i += 1;
            continue;
        }
        if let Some(cap) = using_re.captures(trimmed) {
            analysis.imports.push(ImportRef {
                specifier: cap[1].to_string(),
                py_level: 0,
                symbols: Vec::new(),
                is_reexport: false,
            });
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
        if let Some(cap) = decl_re.captures(trimmed) {
            let kind = &cap[1];
            let sym = cap[2].to_string();
            let is_ty = matches!(kind, "interface" | "enum" | "record" | "struct");
            if is_ty {
                type_decls += 1;
            } else {
                value_decls += 1;
            }
            let is_pub = trimmed.starts_with("public ") || trimmed.contains(" public ");
            analysis.defined_symbols.insert(sym.clone());
            if is_pub {
                analysis.exported_symbols.insert(sym.clone());
            }
            let start = i;
            let mut end = i + 1;
            let mut brace_depth = delta;
            while (brace_depth > 0 || !lex.is_normal()) && end < lines.len() {
                let (d, _) = lex.scan_line(lines[end]);
                brace_depth += d;
                end += 1;
            }
            analysis.blocks.push(AstBlock {
                start_line: start,
                end_line: end,
                is_import: false,
                is_export: is_pub,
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

/// Pure-Rust analyzer for cross-language schema definitions (`.proto`, `.prisma`, `.graphql`/`.gql`).
fn analyze_schema(path: &str, text: &str) -> FileAnalysis {
    let mut analysis = FileAnalysis {
        is_mostly_types: true,
        ..FileAnalysis::default()
    };
    let lower = path.to_ascii_lowercase();
    let proto_imp_re =
        Regex::new(r#"^import\s+(?:public\s+|weak\s+)?"([^"]+)""#).expect("valid regex");
    let decl_re = Regex::new(
        r"^(?:message|service|enum|model|type|interface|input|union|scalar)\s+([A-Za-z_][A-Za-z0-9_]*)",
    )
    .expect("valid regex");

    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if lower.ends_with(".proto")
            && let Some(cap) = proto_imp_re.captures(trimmed)
        {
            analysis.imports.push(ImportRef {
                specifier: cap[1].to_string(),
                py_level: 0,
                symbols: Vec::new(),
                is_reexport: trimmed.contains(" public "),
            });
            analysis.blocks.push(AstBlock {
                start_line: idx,
                end_line: idx + 1,
                is_import: true,
                is_export: false,
                is_type_only: true,
                defined_symbols: Vec::new(),
            });
            continue;
        }
        if let Some(cap) = decl_re.captures(trimmed) {
            let sym = cap[1].to_string();
            analysis.defined_symbols.insert(sym.clone());
            analysis.exported_symbols.insert(sym.clone());
            analysis.blocks.push(AstBlock {
                start_line: idx,
                end_line: idx + 1,
                is_import: false,
                is_export: true,
                is_type_only: true,
                defined_symbols: vec![sym],
            });
        }
    }
    analysis
}

/// Result of grouping modified file hunks into AST-aligned change units.
#[derive(Debug, Clone)]
pub struct HunkGrouping {
    pub groups: Vec<Vec<usize>>,
    /// True when import hunks were separated so `ImportLedger` synthesizes per-slice minimal
    /// imports on intermediate slices (final slice still uses exact raw `new_bytes`).
    pub uses_import_ledger: bool,
}

/// Group file hunks into safe, non-overlapping AST-aligned clusters.
///
/// Unlike `v0.2.0` (which aborted splitting whenever any hunk touched an import line), this
/// function isolates import hunks from body hunks and activates `ImportLedger` when 2+ disjoint
/// top-level body AST blocks are modified — unlocking intra-file splitting on real-world PRs!
pub fn group_hunks_import_aware(
    lang: Language,
    hunks: &[LineHunk],
    new_analysis: &FileAnalysis,
    old_analysis: Option<&FileAnalysis>,
) -> HunkGrouping {
    if hunks.is_empty() {
        return HunkGrouping {
            groups: Vec::new(),
            uses_import_ledger: false,
        };
    }
    if hunks.len() == 1 || new_analysis.blocks.len() < 2 {
        return HunkGrouping {
            groups: vec![(0..hunks.len()).collect()],
            uses_import_ledger: false,
        };
    }

    let supports_ledger = matches!(
        lang,
        Language::TypeScript
            | Language::JavaScript
            | Language::Python
            | Language::Go
            | Language::Rust
            | Language::Java
            | Language::Kotlin
            | Language::CSharp
    );

    let mut import_hunks = Vec::new();
    let mut body_hunks = Vec::new();
    let mut has_import_changes = false;

    for (idx, h) in hunks.iter().enumerate() {
        let has_new_lines = h.after_end > h.after_start;
        let has_old_lines = h.before_end > h.before_start;

        let touches_new_import = has_new_lines
            && new_analysis.blocks.iter().any(|blk| {
                blk.is_import
                    && ranges_overlap(h.after_start, h.after_end, blk.start_line, blk.end_line)
            });
        let touches_old_import = has_old_lines
            && old_analysis.is_some_and(|old_a| {
                old_a.blocks.iter().any(|blk| {
                    blk.is_import
                        && ranges_overlap(
                            h.before_start,
                            h.before_end,
                            blk.start_line,
                            blk.end_line,
                        )
                })
            });
        if touches_new_import || touches_old_import {
            has_import_changes = true;
            // Check whether this hunk ALSO modifies a non-import body declaration (mixed hunk).
            // Keeping mixed hunks in `body_hunks` ensures `ImportLedger` rebuilds the import header
            // cleanly while NEVER dropping the attached body lines on intermediate slices!
            let touches_new_body = has_new_lines
                && new_analysis.blocks.iter().any(|blk| {
                    !blk.is_import
                        && ranges_overlap(h.after_start, h.after_end, blk.start_line, blk.end_line)
                });
            let touches_old_body = has_old_lines
                && old_analysis.is_some_and(|old_a| {
                    old_a.blocks.iter().any(|blk| {
                        !blk.is_import
                            && ranges_overlap(
                                h.before_start,
                                h.before_end,
                                blk.start_line,
                                blk.end_line,
                            )
                    })
                });
            if touches_new_body || touches_old_body {
                body_hunks.push(idx);
            } else {
                import_hunks.push(idx);
            }
        } else {
            body_hunks.push(idx);
        }
    }

    if has_import_changes && (!supports_ledger || body_hunks.len() < 2) {
        return HunkGrouping {
            groups: vec![(0..hunks.len()).collect()],
            uses_import_ledger: false,
        };
    }

    let target_indices: &[usize] = &body_hunks;

    let mut groups: Vec<(usize, usize, usize, usize, Vec<usize>)> = Vec::new();
    for &idx in target_indices {
        let h = &hunks[idx];
        let h_after_end = h.after_end.max(h.after_start + 1);
        let (mut blk_start, mut blk_end) = (h.after_start, h_after_end);
        for blk in &new_analysis.blocks {
            if !blk.is_import
                && ranges_overlap(h.after_start, h_after_end, blk.start_line, blk.end_line)
            {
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

    if groups.len() < 2 {
        return HunkGrouping {
            groups: vec![(0..hunks.len()).collect()],
            uses_import_ledger: false,
        };
    }

    HunkGrouping {
        groups: groups.into_iter().map(|g| g.4).collect(),
        uses_import_ledger: has_import_changes || !import_hunks.is_empty(),
    }
}

/// Partition a newly added (`FileStatus::Added`) source file exceeding `max_loc` into progressive
/// groups of top-level non-import AST block indices (used when `--split-new-files` is active).
pub fn split_added_file_blocks(
    lang: Language,
    analysis: &FileAnalysis,
    total_lines: usize,
    max_loc: usize,
) -> Vec<Vec<usize>> {
    if !matches!(
        lang,
        Language::TypeScript
            | Language::JavaScript
            | Language::Python
            | Language::Go
            | Language::Rust
    ) || total_lines <= max_loc
    {
        return Vec::new();
    }

    let body_blocks: Vec<(usize, usize)> = analysis
        .blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| !b.is_import)
        .map(|(idx, b)| (idx, b.end_line.saturating_sub(b.start_line).max(1)))
        .collect();
    if body_blocks.len() < 2 {
        return Vec::new();
    }

    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut cur: Vec<usize> = Vec::new();
    let mut cur_lines = 0usize;
    let target_chunk = (max_loc / 2).max(1).min(max_loc);

    for (blk_idx, lines) in body_blocks {
        if !cur.is_empty() && cur_lines + lines > target_chunk {
            groups.push(std::mem::take(&mut cur));
            cur_lines = 0;
        }
        cur.push(blk_idx);
        cur_lines += lines;
    }
    if !cur.is_empty() {
        groups.push(cur);
    }

    if groups.len() < 2 { Vec::new() } else { groups }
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
