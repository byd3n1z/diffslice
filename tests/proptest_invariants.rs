use proptest::prelude::*;

use diffslice::analysis::ast::{Language, analyze_source, group_hunks_import_aware};
use diffslice::analysis::imports::{
    synthesize_added_file_blocks, synthesize_modified_with_imports,
};
use diffslice::git::diff::{compute_line_hunks, synthesize_partial_text};

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]

    /// Invariant 1: Applying ALL computed line hunks via `synthesize_partial_text` MUST reconstruct
    /// `after` byte-for-byte across arbitrary CRLF/LF line endings and missing trailing newlines.
    #[test]
    fn partial_text_synthesis_is_byte_exact_for_all_hunks(
        before_lines in prop::collection::vec("[a-z0-9 _=:;(){}'\"]{0,40}", 0..25),
        after_lines in prop::collection::vec("[a-z0-9 _=:;(){}'\"]{0,40}", 0..25),
        crlf in any::<bool>(),
        trailing_nl in any::<bool>(),
    ) {
        let sep = if crlf { "\r\n" } else { "\n" };
        let mut before = before_lines.join(sep);
        let mut after = after_lines.join(sep);
        if trailing_nl && !before.is_empty() {
            before.push_str(sep);
        }
        if trailing_nl && !after.is_empty() {
            after.push_str(sep);
        }

        let (hunks, _, _) = compute_line_hunks(&before, &after);
        let rebuilt = synthesize_partial_text(&before, &after, &hunks);
        prop_assert_eq!(rebuilt, after.as_bytes());
    }

    /// Invariant 2: Next.js `"use client";` directive MUST always stay strictly above any
    /// synthesized imports when `ImportLedger` splits a modified TS/TSX file.
    #[test]
    fn import_ledger_always_preserves_use_client_preamble(
        use_single_quotes in any::<bool>(),
        pad_count in 4usize..10,
    ) {
        let directive = if use_single_quotes { "'use client';" } else { "\"use client\";" };
        let mut before = format!("{directive}\n\nimport {{ Base }} from './base';\n\nexport const keep = () => Base;\n\n");
        for i in 0..pad_count {
            before.push_str(&format!("const pad{i} = {i};\n"));
        }
        before.push_str("\nexport function fnA() {\n  return 1;\n}\n\n");
        for i in 0..pad_count {
            before.push_str(&format!("const gap{i} = {i};\n"));
        }
        before.push_str("\nexport function fnB() {\n  return 2;\n}\n");

        let mut after = format!("{directive}\n\nimport {{ Base }} from './base';\nimport {{ HelperA }} from './a';\nimport {{ HelperB }} from './b';\n\nexport const keep = () => Base;\n\n");
        for i in 0..pad_count {
            after.push_str(&format!("const pad{i} = {i};\n"));
        }
        after.push_str("\nexport function fnA() {\n  return HelperA();\n}\n\n");
        for i in 0..pad_count {
            after.push_str(&format!("const gap{i} = {i};\n"));
        }
        after.push_str("\nexport function fnB() {\n  return HelperB();\n}\n");

        let old_a = analyze_source("src/page.tsx", &before);
        let new_a = analyze_source("src/page.tsx", &after);
        let (hunks, _, _) = compute_line_hunks(&before, &after);
        let grouping = group_hunks_import_aware(Language::TypeScript, &hunks, &new_a, Some(&old_a));
        prop_assert!(grouping.uses_import_ledger);
        prop_assert_eq!(grouping.groups.len(), 2);

        let first_hunks: Vec<_> = grouping.groups[0].iter().map(|&idx| hunks[idx].clone()).collect();
        let mid = String::from_utf8(synthesize_modified_with_imports(
            Language::TypeScript,
            &before,
            &after,
            &first_hunks,
            &old_a,
            &new_a,
            true,
        )).unwrap();

        let dir_pos = mid.find(directive).expect("directive preserved");
        let imp_pos = mid.find("import ").expect("import present");
        prop_assert!(dir_pos < imp_pos, "directive must appear BEFORE imports:\n{mid}");
        prop_assert!(mid.contains("HelperA"));
        prop_assert!(!mid.contains("HelperB"));
    }
}

#[test]
fn import_ledger_preserves_rust_inner_attrs_python_future_and_go_build_tags() {
    // 1. Rust `#![allow(dead_code)]` must stay above synthesized `use` lines.
    let rs_before = "#![allow(dead_code)]\n\nfn keep1() {}\nfn keep2() {}\nfn keep3() {}\nfn keep4() {}\nfn keep5() {}\n\nfn a() -> i32 { 1 }\n\nfn gap1() {}\nfn gap2() {}\nfn gap3() {}\nfn gap4() {}\nfn gap5() {}\n\nfn b() -> i32 { 2 }\n";
    let rs_after = "#![allow(dead_code)]\n\nuse crate::x::Alpha;\nuse crate::y::Beta;\n\nfn keep1() {}\nfn keep2() {}\nfn keep3() {}\nfn keep4() {}\nfn keep5() {}\n\nfn a() -> i32 { Alpha::val() }\n\nfn gap1() {}\nfn gap2() {}\nfn gap3() {}\nfn gap4() {}\nfn gap5() {}\n\nfn b() -> i32 { Beta::val() }\n";
    let old_rs = analyze_source("src/lib.rs", rs_before);
    let new_rs = analyze_source("src/lib.rs", rs_after);
    let (hunks_rs, _, _) = compute_line_hunks(rs_before, rs_after);
    let g_rs = group_hunks_import_aware(Language::Rust, &hunks_rs, &new_rs, Some(&old_rs));
    assert!(g_rs.uses_import_ledger);
    assert_eq!(g_rs.groups.len(), 2);
    let first_rs: Vec<_> = g_rs.groups[0]
        .iter()
        .map(|&i| hunks_rs[i].clone())
        .collect();
    let mid_rs = String::from_utf8(synthesize_modified_with_imports(
        Language::Rust,
        rs_before,
        rs_after,
        &first_rs,
        &old_rs,
        &new_rs,
        true,
    ))
    .unwrap();
    assert!(
        mid_rs.find("#![allow(dead_code)]").unwrap() < mid_rs.find("use crate::x::Alpha;").unwrap(),
        "Rust inner attr must precede `use`:\n{mid_rs}"
    );
    assert!(!mid_rs.contains("Beta"));

    // 2. Python module docstring + `from __future__ import annotations` must precede normal imports.
    let py_before = "\"\"\"Billing module.\"\"\"\nfrom __future__ import annotations\n\ndef k1(): pass\ndef k2(): pass\ndef k3(): pass\ndef k4(): pass\ndef k5(): pass\n\ndef a(): return 1\n\ndef g1(): pass\ndef g2(): pass\ndef g3(): pass\ndef g4(): pass\ndef g5(): pass\n\ndef b(): return 2\n";
    let py_after = "\"\"\"Billing module.\"\"\"\nfrom __future__ import annotations\n\nfrom app.x import Alpha\nfrom app.y import Beta\n\ndef k1(): pass\ndef k2(): pass\ndef k3(): pass\ndef k4(): pass\ndef k5(): pass\n\ndef a(): return Alpha()\n\ndef g1(): pass\ndef g2(): pass\ndef g3(): pass\ndef g4(): pass\ndef g5(): pass\n\ndef b(): return Beta()\n";
    let old_py = analyze_source("app/billing.py", py_before);
    let new_py = analyze_source("app/billing.py", py_after);
    let (hunks_py, _, _) = compute_line_hunks(py_before, py_after);
    let g_py = group_hunks_import_aware(Language::Python, &hunks_py, &new_py, Some(&old_py));
    assert!(g_py.uses_import_ledger);
    let first_py: Vec<_> = g_py.groups[0]
        .iter()
        .map(|&i| hunks_py[i].clone())
        .collect();
    let mid_py = String::from_utf8(synthesize_modified_with_imports(
        Language::Python,
        py_before,
        py_after,
        &first_py,
        &old_py,
        &new_py,
        true,
    ))
    .unwrap();
    let future_pos = mid_py.find("from __future__ import annotations").unwrap();
    let alpha_pos = mid_py.find("from app.x import Alpha").unwrap();
    assert!(
        future_pos < alpha_pos,
        "__future__ must precede normal Python imports:\n{mid_py}"
    );
    assert_eq!(
        mid_py.matches("from __future__ import annotations").count(),
        1,
        "must not duplicate __future__ import:\n{mid_py}"
    );

    // 3. Go `//go:build linux` + `package` must be preserved in `synthesize_added_file_blocks`.
    let go_src = "//go:build linux\n\npackage sys\n\nimport \"fmt\"\n\nfunc One() {\n\tfmt.Println(\"{\")\n}\n\nfunc Two() int {\n\treturn 2\n}\n";
    let go_a = analyze_source("pkg/sys_linux.go", go_src);
    let body_idx = go_a
        .blocks
        .iter()
        .position(|b| !b.is_import && b.defined_symbols.iter().any(|s| s == "One"))
        .expect("One block parsed despite string brace");
    let mid_go = String::from_utf8(synthesize_added_file_blocks(
        Language::Go,
        go_src,
        &[body_idx],
        &go_a,
    ))
    .unwrap();
    assert!(
        mid_go.find("//go:build linux").unwrap() < mid_go.find("package sys").unwrap(),
        "Go build tag must stay above package:\n{mid_go}"
    );
    assert!(
        mid_go.find("package sys").unwrap() < mid_go.find("import \"fmt\"").unwrap(),
        "Go package must stay above import:\n{mid_go}"
    );
}
