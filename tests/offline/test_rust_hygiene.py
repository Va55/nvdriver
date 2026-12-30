#!/usr/bin/env python3
"""Offline unit tests for tools/check_rust_hygiene.py."""
from __future__ import annotations

import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

try:
    from git_isolation import isolate_git_env
except ImportError:
    from tests.offline.git_isolation import isolate_git_env

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location(
    "check_rust_hygiene", ROOT / "tools/check_rust_hygiene.py"
)
assert SPEC and SPEC.loader
hygiene = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = hygiene
SPEC.loader.exec_module(hygiene)


class RustHygieneTests(unittest.TestCase):
    @staticmethod
    def _init_base_repo(path: Path) -> None:
        path.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "init", "-q"], cwd=path, check=True)
        subprocess.run(["git", "config", "user.name", "Test"], cwd=path, check=True)
        subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=path, check=True)
        src_dir = path / "src/nvidia/src"
        src_dir.mkdir(parents=True)
        (src_dir / "lib.rs").write_text("pub fn ok() {}\n", encoding="utf-8")
        subprocess.run(["git", "add", "."], cwd=path, check=True)
        subprocess.run(["git", "commit", "-q", "-m", "base"], cwd=path, check=True)

    def setUp(self):
        isolate_git_env(self)  # a hook-exported GIT_DIR must not redirect fixture repos

    def test_comments_strings_raw_strings_and_lifetimes_ignored(self):
        src = (
            "pub fn f<'a>(s: &'a str, ch: char) -> bool {\n"
            "    // copy_from_slice clone_from_slice unsafe {\n"
            "    /* outer /* copy_from_slice */ from_le_bytes */\n"
            '    let _a = "copy_from_slice to_le_bytes unsafe {";\n'
            '    let _b = r#"starts_with ends_with black_box"#;\n'
            "    let _c = b\"clone_from_slice\";\n"
            "    let _d = br#\"from_le_bytes\"#;\n"
            "    let _e = if ch == '\\'' { s.len() > 0 } else { false };\n"
            "    let _f = 'x';\n"
            "    _e && _f == 'x'\n"
            "}\n"
        )
        self.assertEqual(hygiene.scan_source("src/nvidia/src/a.rs", src), [])

    def test_production_path_filter_and_cfg_test_exclusion(self):
        self.assertTrue(hygiene.is_production_rust_path("src/nvidia/src/le.rs"))
        self.assertTrue(hygiene.is_production_rust_path("src/nvidia/kernel/gpu.rs"))
        self.assertFalse(hygiene.is_production_rust_path("src/nvidia/src/gpu_tests.rs"))
        self.assertFalse(hygiene.is_production_rust_path("src/tools/nvdriver-tune/src/main.rs"))

        src = (
            "pub fn clean(dst: &mut [u8], src: &[u8]) {\n"
            "    le::idx::copy(dst, 0, src);\n"
            "}\n"
            "\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            "    fn t() {\n"
            "        let mut a = [0u8; 4];\n"
            "        a.copy_from_slice(&[1, 2, 3, 4]);\n"
            "        unsafe { core::ptr::read_volatile(&a[0]); }\n"
            "        if true { let _ = { \"x\" == \"y\" }; }\n"
            "    }\n"
            "}\n"
        )
        self.assertEqual(hygiene.scan_source("src/nvidia/src/a.rs", src), [])

        inner_cfg_test = (
            "mod tests {\n"
            "    #![cfg(test)]\n"
            "    fn bad() { let mut a = [0u8; 1]; a.fill(1); }\n"
            "}\n"
            "pub fn prod(a: &mut [u8]) { a.fill(0); }\n"
        )
        inner_findings = hygiene.scan_source("src/nvidia/src/a.rs", inner_cfg_test)
        self.assertEqual([(f.line, f.check) for f in inner_findings], [(5, "fill")])

        field_cfg_test = (
            "pub struct S {\n"
            "    #[cfg(test)]\n"
            "    pub debug_tag: u32,\n"
            "    pub x: u32,\n"
            "}\n"
            "pub fn prod_after(a: &mut [u8]) { a.fill(0); }\n"
        )
        field_findings = hygiene.scan_source("src/nvidia/src/a.rs", field_cfg_test)
        self.assertEqual([(f.line, f.check) for f in field_findings], [(6, "fill")])

        generic_cfg_test = (
            "#[cfg(test)]\n"
            "fn helper<T, U>(a: &mut [u8]) where T: Copy, U: Copy {\n"
            "    a.fill(0);\n"
            "}\n"
            "pub struct Foo<A, B> { _a: A, _b: B }\n"
            "pub struct S {\n"
            "    #[cfg(test)]\n"
            "    pub field: Foo<u32, u64>,\n"
            "    pub ok: u32,\n"
            "}\n"
            "#[cfg(test)]\n"
            "const X: bool = 1 < 2;\n"
            "pub fn prod(p: *const u32) -> u32 { unsafe { *p } }\n"
        )
        generic_findings = hygiene.scan_source("src/nvidia/src/a.rs", generic_cfg_test)
        self.assertEqual([(f.line, f.check) for f in generic_findings], [(13, "missing_safety_comment")])

        match_guard_cfg_test = (
            "pub fn f(x: i32, a: i32, b: i32, p: *const u32) -> u32 {\n"
            "    match x {\n"
            "        #[cfg(test)]\n"
            "        _ if a < b => 1,\n"
            "        _ => unsafe { *p },\n"
            "    }\n"
            "}\n"
        )
        mg_findings = hygiene.scan_source("src/nvidia/src/a.rs", match_guard_cfg_test)
        self.assertEqual([(f.line, f.check) for f in mg_findings], [(5, "missing_safety_comment")])

        const_generic_cfg_test = (
            "#[cfg(test)]\n"
            "struct T<const N: usize = { 1 + 1 }> {\n"
            "    bad: [u8; u32::from_le_bytes([0; 4]) as usize],\n"
            "}\n"
            "pub fn prod() {\n"
            "    let _ = u32::from_le_bytes([0; 4]);\n"
            "}\n"
        )
        cg_findings = hygiene.scan_source("src/nvidia/src/a.rs", const_generic_cfg_test)
        self.assertEqual([(f.line, f.check) for f in cg_findings], [(6, "from_le_bytes")])

        cfg_test_if = (
            "pub fn f(a: i32, b: i32) {\n"
            "    #[cfg(test)]\n"
            "    if a < b {\n"
            "        let _ = u32::from_le_bytes([0; 4]);\n"
            "    }\n"
            "    let _ = u32::from_le_bytes([0; 4]);\n"
            "}\n"
        )
        if_findings = hygiene.scan_source("src/nvidia/src/a.rs", cfg_test_if)
        self.assertEqual([(f.line, f.check) for f in if_findings], [(6, "from_le_bytes")])

        cfg_test_labeled_while = (
            "pub fn f(a: i32, b: i32) {\n"
            "    #[cfg(test)]\n"
            "    'outer: while a < b {\n"
            "        break 'outer;\n"
            "    }\n"
            "    let _ = u32::from_le_bytes([0; 4]);\n"
            "}\n"
        )
        lw_findings = hygiene.scan_source("src/nvidia/src/a.rs", cfg_test_labeled_while)
        self.assertEqual([(f.line, f.check) for f in lw_findings], [(6, "from_le_bytes")])

        cfg_test_unicode_labeled_while = (
            "pub fn f(a: i32, b: i32) {\n"
            "    #[cfg(test)]\n"
            "    'é: while a < b {\n"
            "        break 'é;\n"
            "    }\n"
            "    let _ = u32::from_le_bytes([0; 4]);\n"
            "}\n"
        )
        ulw_findings = hygiene.scan_source("src/nvidia/src/a.rs", cfg_test_unicode_labeled_while)
        self.assertEqual([(f.line, f.check) for f in ulw_findings], [(6, "from_le_bytes")])

        cfg_test_nfd_labeled_while = (
            "pub fn f(a: i32, b: i32) {\n"
            "    #[cfg(test)]\n"
            "    'e\u0301: while a < b {\n"
            "        break 'e\u0301;\n"
            "    }\n"
            "    let _ = u32::from_le_bytes([0; 4]);\n"
            "}\n"
        )
        nfd_findings = hygiene.scan_source("src/nvidia/src/a.rs", cfg_test_nfd_labeled_while)
        self.assertEqual([(f.line, f.check) for f in nfd_findings], [(6, "from_le_bytes")])

        cfg_test_ff_labeled_while = (
            "pub fn f(a: i32, b: i32) {\n"
            "    #[cfg(test)]\n"
            "    'outer\f:\fwhile a < b {\n"
            "        break 'outer;\n"
            "    }\n"
            "    let _ = u32::from_le_bytes([0; 4]);\n"
            "}\n"
        )
        ff_findings = hygiene.scan_source("src/nvidia/src/a.rs", cfg_test_ff_labeled_while)
        self.assertEqual([(f.line, f.check) for f in ff_findings], [(6, "from_le_bytes")])

    def test_banned_patterns_and_suppressions(self):
        bad_src = (
            "fn f(a: &mut [u8], b: &[u8], s: &str) {\n"
            "    a.copy_from_slice(b);\n"
            "    a.clone_from_slice(b);\n"
            "    a.fill(0);\n"
            "    let _ = u32::from_le_bytes([0; 4]);\n"
            "    let _ = 1u32.to_le_bytes();\n"
            "    let _ = core::hint::black_box(1);\n"
            "    let _ = b.starts_with(&[1]);\n"
            "    let _ = b.ends_with(&[2]);\n"
            '    let _ = s == "foo";\n'
            '    match s { "bar" => {}, _ => {} }\n'
            "}\n"
        )
        findings = hygiene.scan_source("src/nvidia/src/a.rs", bad_src, rule="banned")
        checks = {f.check for f in findings}
        self.assertEqual(
            checks,
            {
                "copy_from_slice",
                "clone_from_slice",
                "fill",
                "from_le_bytes",
                "to_le_bytes",
                "black_box",
                "starts_with",
                "ends_with",
                "str_eq",
                "str_match",
            },
        )

        # Suppressions: valid reason and SD-<id> (including lowercase-suffixed PR IDs) work;
        # empty reason, uppercase suffixes, and leading-zero IDs do not.
        suppressed = (
            "fn g(a: &mut [u8], b: &[u8]) {\n"
            "    // hygiene-allow: host-only vector table helper\n"
            "    a.copy_from_slice(b);\n"
            "    a.fill(0); // stock divergence SD-12\n"
            "    a.fill(1); // stock divergence SD-2875b\n"
            "    a.fill(2); // stock divergence SD-2875B\n"
            "    a.fill(3); // stock divergence SD-012\n"
            "    // hygiene-allow:\n"
            "    a.clone_from_slice(b);\n"
            "}\n"
        )
        sup_findings = hygiene.scan_source("src/nvidia/src/a.rs", suppressed, rule="banned")
        self.assertEqual(
            [(f.line, f.check) for f in sup_findings],
            [(6, "fill"), (7, "fill"), (9, "clone_from_slice")],
        )

    def test_repeated_extern_c_blocks(self):
        one = 'unsafe extern "C" { fn foo(); }\n'
        self.assertEqual(hygiene.scan_source("src/nvidia/kernel/a.rs", one, rule="banned"), [])

        separate_mods = (
            'mod a {\n    unsafe extern "C" { fn foo(); }\n}\n'
            'mod b {\n    unsafe extern "C" { fn bar(); }\n}\n'
        )
        self.assertEqual(
            hygiene.scan_source("src/nvidia/kernel/a.rs", separate_mods, rule="banned"), []
        )

        two_in_mod = (
            'mod a {\n    unsafe extern "C" { fn foo(); }\n'
            "    pub fn f() {}\n"
            '    unsafe extern "C" { fn bar(); }\n}\n'
        )
        findings = hygiene.scan_source("src/nvidia/kernel/a.rs", two_in_mod, rule="banned")
        self.assertEqual([(f.line, f.check) for f in findings], [(4, "repeated_extern_c")])

    def test_safety_comment_rules(self):
        src = (
            "pub unsafe fn api() {}\n"
            "pub unsafe trait T {}\n"
            "unsafe impl T for u32 {}\n"
            "pub fn ok(p: *const u32) -> u32 {\n"
            "    // SAFETY: caller guarantees p is valid and aligned.\n"
            "    // Additional detail line.\n"
            "    #[allow(clippy::undocumented_unsafe_blocks)]\n"
            "    unsafe { *p }\n"
            "}\n"
            "pub fn ok_inline(p: *const u32) -> u32 {\n"
            "    /* SAFETY: valid pointer */ unsafe { *p }\n"
            "}\n"
            "pub fn ok_inline_multi(p: *const u32) -> u32 {\n"
            "    /* SAFETY: valid pointer */ /* extra note */ unsafe { *p }\n"
            "}\n"
            "pub fn bad_inline_gap(p: *const u32) -> u32 {\n"
            "    /* SAFETY: stale */ let _x = 1; unsafe { *p }\n"
            "}\n"
            "pub fn bad_empty(p: *const u32) -> u32 {\n"
            "    // SAFETY:\n"
            "    unsafe { *p }\n"
            "}\n"
            "pub fn bad_separated(p: *const u32) -> u32 {\n"
            "    // SAFETY: stale comment\n"
            "    let _x = 1;\n"
            "    unsafe { *p }\n"
            "}\n"
            "pub fn bad_missing(p: *const u32) -> u32 {\n"
            "    unsafe\n"
            "    { *p }\n"
            "}\n"
        )
        findings = hygiene.scan_source("src/nvidia/src/a.rs", src, rule="safety")
        self.assertEqual(
            [(f.line, f.check) for f in findings],
            [
                (17, "missing_safety_comment"),
                (21, "missing_safety_comment"),
                (26, "missing_safety_comment"),
                (29, "missing_safety_comment"),
            ],
        )

    def test_same_line_safety_prefix_and_form_feed_alignment(self):
        src = (
            "pub fn f(p: *const u32, q: *const u32) -> u32 {\n"
            "    // SAFETY: p is valid\n"
            "    let x = unsafe { *p }; unsafe { *q }\n"
            "}\n"
            "pub fn g(p: *const u32, q: *const u32) -> u32 {\n"
            "    let x = /* SAFETY: p */ unsafe { *p }; unsafe { *q }\n"
            "}\n"
            "pub fn h(p: *const u32) -> u32 {\n"
            "    // SAFETY: p is valid\n"
            "    #[allow(unused)] unsafe { *p }\n"
            "}\n"
            "pub fn m(p: *const u32) -> u32 {\n"
            "    // SAFETY: p is valid and aligned.\n"
            "    #[cfg_attr(\n"
            '        feature = "strict",\n'
            "        allow(clippy::undocumented_unsafe_blocks)\n"
            "    )] unsafe { *p }\n"
            "}\n"
            "pub fn inline_attr(p: *const u32) -> u32 {\n"
            "    /* SAFETY: p is valid */ #[allow(unused)] unsafe { *p }\n"
            "}\n"
            "pub fn ff(p: *const u32) -> u32 {\n"
            "    let _ = 1;\flet _ = 2;\n"
            "    // SAFETY: valid\n"
            "    unsafe { *p }\n"
            "}\n"
            "pub fn init_only(p: *const u32) -> u32 {\n"
            "    // SAFETY: p is valid\n"
            "    let val = unsafe { *p };\n"
            "    val\n"
            "}\n"
            "pub fn stale(p: *const u32) -> u32 {\n"
            "    // SAFETY: stale\n"
            "    foo(); unsafe { *p }\n"
            "}\n"
            "pub fn array_init(p: *const u32) -> [u32; 1] {\n"
            "    // SAFETY: p is valid\n"
            "    let buf: [u32; 1] = unsafe { [*p] };\n"
            "    buf\n"
            "}\n"
            "pub fn block_init(p: *const u32) -> u32 {\n"
            "    // SAFETY: p is valid\n"
            "    let x = { unsafe { *p } };\n"
            "    x\n"
            "}\n"
            "// SAFETY: p is valid\n"
            "fn header_leak(p: *const u8) { unsafe { *p }; }\n"
            "pub fn fn_ptr_init(p: *const u32) -> fn() -> u32 {\n"
            "    // SAFETY: p is valid\n"
            "    let cb: fn() -> u32 = { unsafe { core::mem::transmute(p) } };\n"
            "    cb\n"
            "}\n"
            "pub fn nested_fn_leak(cond: bool, p: *const u8) {\n"
            "    // SAFETY: stale\n"
            "    if cond { fn inner(p: *const u8) { unsafe { *p }; } }\n"
            "}\n"
        )
        findings = hygiene.scan_source("src/nvidia/src/a.rs", src, rule="safety")
        self.assertEqual(
            [(f.line, f.check) for f in findings],
            [
                (3, "missing_safety_comment"),
                (6, "missing_safety_comment"),
                (34, "missing_safety_comment"),
                (47, "missing_safety_comment"),
                (55, "missing_safety_comment"),
            ],
        )

    def test_parenthesized_str_eq_and_guarded_str_match(self):
        src = (
            "pub fn f(s: &str, enabled: bool, n: u32) {\n"
            '    let _ = s == ("foo");\n'
            '    let _ = ("foo") == s;\n'
            '    let _ = s != (r#"foo"#);\n'
            '    let _ = if ("foo") == s { 1 } else { 0 };\n'
            '    let _ = loop { break ("foo") == s; };\n'
            "    let _ = 'out: loop { break 'out (\"foo\") == s; };\n"
            "    let _ = 'out: loop { break'out (\"foo\") == s; };\n"
            "    let _ = 'r#out: loop { break 'r#out (\"foo\") == s; };\n"
            '    let _ = match n { _ => ("foo") == s };\n'
            '    let _ = foo("bar") == 1;\n'
            '    let _ = foo(("bar")) == 1;\n'
            '    let _ = foo(1, ("bar")) == 1;\n'
            '    let _ = foo ("bar") == 1;\n'
            '    let _ = foo/*c*/("bar") == 1;\n'
            '    let _ = size::<&str>("foo") == 3;\n'
            '    let _ = (get_fn())("foo") == 1;\n'
            '    let _ = arr[0]("foo") == 1;\n'
            '    let _ = r#break("foo") == 3;\n'
            '    let _ = obj.r#break("foo") == 3;\n'
            '    let _ = foo::r#break("foo") == 3;\n'
            "    match s {\n"
            '        "foo" if enabled => {},\n'
            '        "bar" if check(1, 2) => {},\n'
            '        "baz" if { enabled } => {},\n'
            '        "qux" if parse::<u32, u64>(n) => {},\n'
            '        "quux"if enabled => {},\n'
            "        _ => {},\n"
            "    }\n"
            "    match n {\n"
            '        n if label_ok("foo") => { let _ = n; }\n'
            "        _ => {},\n"
            "    }\n"
            "}\n"
            "pub fn inner_attr(s: &str) -> bool {\n"
            "    #![allow(unused_parens)]\n"
            '    ("foo") == s\n'
            "}\n"
        )
        findings = hygiene.scan_source("src/nvidia/src/a.rs", src, rule="banned")
        self.assertEqual(
            [(f.line, f.check) for f in findings],
            [
                (2, "str_eq"),
                (3, "str_eq"),
                (4, "str_eq"),
                (5, "str_eq"),
                (6, "str_eq"),
                (7, "str_eq"),
                (8, "str_eq"),
                (9, "str_eq"),
                (10, "str_eq"),
                (23, "str_match"),
                (24, "str_match"),
                (25, "str_match"),
                (26, "str_match"),
                (27, "str_match"),
                (37, "str_eq"),
            ],
        )

    def test_unsafe_multiline_body_edit_flagged(self):
        src = (
            "pub fn f(p: *const u32, q: *const u32) -> u32 {\n"
            "    unsafe {\n"
            "        let a = *p;\n"
            "        a + *q\n"
            "    }\n"
            "}\n"
        )
        # Body-only edit inside undocumented multiline unsafe block flags line 2.
        findings = hygiene.scan_source("src/nvidia/src/a.rs", src, rule="safety", only_lines={4})
        self.assertEqual([(f.line, f.check) for f in findings], [(2, "missing_safety_comment")])
        # Edit outside the block does not flag it.
        self.assertEqual(
            hygiene.scan_source("src/nvidia/src/a.rs", src, rule="safety", only_lines={1}),
            [],
        )
        # Documented multiline unsafe block stays clean on body-only edits.
        doc = "    // SAFETY: p and q are valid.\n"
        self.assertEqual(
            hygiene.scan_source("src/nvidia/src/a.rs", src.replace("    unsafe {", doc + "    unsafe {"), rule="safety", only_lines={5}),
            [],
        )
        # Verify end-to-end with --staged.
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
            target = repo / "src/nvidia/src/sample.rs"
            target.parent.mkdir(parents=True)
            target.write_text(src, encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "base"], cwd=repo, check=True)
            target.write_text(src.replace("a + *q", "a + *q + 1"), encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            buf = io.StringIO()
            with mock.patch("sys.stdout", buf):
                rc = hygiene.main(["--repo-root", str(repo), "--staged", "--json"])
            self.assertEqual(rc, 1)
            self.assertEqual(
                [(item["line"], item["check"]) for item in json.loads(buf.getvalue())],
                [(2, "missing_safety_comment")],
            )

    def test_git_staged_and_diff_base_modes(self):
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
            target = repo / "src/nvidia/src/sample.rs"
            target.parent.mkdir(parents=True)
            # Legacy violation committed in base.
            target.write_text(
                "pub fn legacy(a: &mut [u8], b: &[u8]) {\n"
                "    a.copy_from_slice(b);\n"
                "}\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "base"], cwd=repo, check=True)

            # Add clean code -> diff-base HEAD passes despite legacy line.
            target.write_text(
                "pub fn legacy(a: &mut [u8], b: &[u8]) {\n"
                "    a.copy_from_slice(b);\n"
                "}\n"
                "pub fn added(p: *const u32) -> u32 {\n"
                "    // SAFETY: pointer is valid in this fixture.\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--diff-base", "HEAD"]), 0
            )

            # Stage a new bad unsafe block -> --staged flags only the new line.
            target.write_text(
                "pub fn legacy(a: &mut [u8], b: &[u8]) {\n"
                "    a.copy_from_slice(b);\n"
                "}\n"
                "pub fn added(p: *const u32) -> u32 {\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            buf = io.StringIO()
            with mock.patch("sys.stdout", buf):
                rc = hygiene.main(["--repo-root", str(repo), "--staged", "--json"])
            self.assertEqual(rc, 1)
            data = json.loads(buf.getvalue())
            self.assertEqual(len(data), 1)
            self.assertEqual(data[0]["line"], 5)
            self.assertEqual(data[0]["check"], "missing_safety_comment")

    def test_raw_c_string_and_fake_directives_in_strings(self):
        src = (
            "pub fn cstr_and_fake(p: *const u32, a: &mut [u8], b: &[u8]) -> u32 {\n"
            '    let _c = cr#"embedded "quote" copy_from_slice"#;\n'
            '    let _fake = "// hygiene-allow: nope";\n'
            "    a.copy_from_slice(b);\n"
            '    let _s = "/* SAFETY: fake */"; unsafe { *p }\n'
            "}\n"
        )
        findings = hygiene.scan_source("src/nvidia/src/a.rs", src)
        self.assertEqual(
            [(f.line, f.check) for f in findings],
            [(4, "copy_from_slice"), (5, "missing_safety_comment")],
        )

    def test_code_and_comment_line_does_not_inherit_stale_safety(self):
        src = (
            "pub fn f(p: *const u32) -> u32 {\n"
            "    // SAFETY: stale comment for another op\n"
            "    let _x = 1; // unrelated note\n"
            "    unsafe { *p }\n"
            "}\n"
            "pub fn g(p: *const u32) -> u32 {\n"
            "    let _x = 1; // SAFETY: wrong line\n"
            "    unsafe { *p }\n"
            "}\n"
            "pub fn h(p: *const u32) -> u32 {\n"
            "    /*\n"
            "     * SAFETY: multiline doc-style comment\n"
            "     */\n"
            "    unsafe { *p }\n"
            "}\n"
        )
        findings = hygiene.scan_source("src/nvidia/src/a.rs", src, rule="safety")
        self.assertEqual(
            [(f.line, f.check) for f in findings],
            [(4, "missing_safety_comment"), (8, "missing_safety_comment")],
        )

    def test_raw_and_byte_string_eq_and_match_arms(self):
        src = (
            "pub fn f(s: &str, b: &[u8]) {\n"
            '    let _a = s == r#"foo"#;\n'
            '    let _b = b == b"bar";\n'
            '    match s { r#"baz"# => {}, _ => {} }\n'
            "}\n"
        )
        findings = hygiene.scan_source("src/nvidia/src/a.rs", src, rule="banned")
        self.assertEqual(
            [(f.line, f.check) for f in findings],
            [(2, "str_eq"), (3, "str_eq"), (4, "str_match")],
        )

    def test_diff_base_rejects_leading_dash(self):
        self.assertEqual(hygiene.main(["--diff-base=--stat"]), 2)
        with self.assertRaises(SystemExit) as ctx:
            hygiene.main(["--diff-base", "--stat"])
        self.assertEqual(ctx.exception.code, 2)

    def test_multiline_banned_and_git_quoted_paths(self):
        src = (
            "pub fn f(value: &str) {\n"
            "    let _ = value ==\n"
            '        "name";\n'
            '    match value {\n'
            '        "foo"\n'
            "        => {},\n"
            "        _ => {},\n"
            "    }\n"
            "}\n"
        )
        findings = hygiene.scan_source("src/nvidia/src/a.rs", src, rule="banned")
        self.assertEqual(
            [(f.line, f.check) for f in findings],
            [(2, "str_eq"), (5, "str_match")],
        )
        # Adding only the second line in a diff still catches the multiline match.
        line3_only = hygiene.scan_source("src/nvidia/src/a.rs", src, rule="banned", only_lines={3})
        self.assertEqual([(f.line, f.check) for f in line3_only], [(2, "str_eq")])

        quoted_diff = (
            '+++ "b/src/nvidia/src/\\303\\251.rs"\n'
            "@@ -0,0 +1,2 @@\n"
            "+line1\n"
            "+line2\n"
        )
        self.assertEqual(
            hygiene.parse_git_diff_added_lines(quoted_diff),
            {"src/nvidia/src/é.rs": {1, 2}},
        )

    def test_staged_reads_index_not_worktree_and_missing_explicit_paths(self):
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
            target = repo / "src/nvidia/src/sample.rs"
            target.parent.mkdir(parents=True)
            target.write_text("pub fn init() {}\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "base"], cwd=repo, check=True)

            # (a) Stage bad unsafe block, then fix it only in worktree -> --staged must still fail.
            target.write_text(
                "pub fn bad(p: *const u32) -> u32 {\n    unsafe { *p }\n}\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            target.write_text(
                "pub fn bad(p: *const u32) -> u32 {\n"
                "    // SAFETY: fixed only in worktree.\n"
                "    unsafe { *p }\n}\n",
                encoding="utf-8",
            )
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged"]), 1
            )

            # (c) Delete the file from worktree while bad version remains staged -> still fails
            # both with an explicit file path and with `.`.
            target.unlink()
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged", "src/nvidia/src/sample.rs"]), 1
            )
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged", "."]), 1
            )

            # (b) Stage clean version, then add bad version only in worktree -> --staged passes.
            target.write_text("pub fn clean() {}\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            target.write_text(
                "pub fn clean(p: *const u32) -> u32 {\n    unsafe { *p }\n}\n",
                encoding="utf-8",
            )
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged"]), 0
            )

            # Missing explicit file and mistyped directory in non-staged mode exit 2.
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "src/nvidia/src/nonexistent.rs"]), 2
            )
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "src/nvidia/srx"]), 2
            )

    def test_nested_generics_in_cfg_test_field(self):
        nested_src = (
            "pub struct S {\n"
            "    #[cfg(test)]\n"
            "    test: Option<Option<u32>>,\n"
            "    prod: [u8; u32::from_le_bytes([0; 4]) as usize],\n"
            "}\n"
            "pub struct S3 {\n"
            "    #[cfg(test)]\n"
            "    test: Option<Option<Option<u32>>>,\n"
            "    prod: [u8; u32::from_le_bytes([0; 4]) as usize],\n"
            "}\n"
        )
        findings = hygiene.scan_source("src/nvidia/src/a.rs", nested_src, rule="banned")
        self.assertEqual(
            [(f.line, f.check) for f in findings],
            [(4, "from_le_bytes"), (9, "from_le_bytes")],
        )

    def test_git_diff_ignores_mnemonic_and_noprefix_config(self):
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
            target = repo / "src/nvidia/src/sample.rs"
            target.parent.mkdir(parents=True)
            target.write_text("pub fn ok() {}\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "base"], cwd=repo, check=True)

            target.write_text(
                "pub fn ok() {}\n"
                "pub fn bad(p: *const u32) -> u32 { unsafe { *p } }\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)

            for key in ("diff.mnemonicPrefix", "diff.noprefix"):
                subprocess.run(["git", "config", key, "true"], cwd=repo, check=True)
                self.assertEqual(
                    hygiene.main(["--repo-root", str(repo), "--staged"]), 1
                )
                self.assertEqual(
                    hygiene.main(["--repo-root", str(repo), "--diff-base", "HEAD"]), 1
                )
                subprocess.run(["git", "config", "--unset", key], cwd=repo, check=True)

    def test_staged_utf8_source_under_c_locale(self):
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
            target = repo / "src/nvidia/src/utf8.rs"
            target.parent.mkdir(parents=True)
            target.write_text(
                "// café à\n"
                "pub fn bad(p: *const u32) -> u32 { unsafe { *p } }\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)

            # Direct helper returns decoded UTF-8 cleanly.
            self.assertIn(
                "café à", hygiene._git_read_revision(repo, "", "src/nvidia/src/utf8.rs")
            )

            # Subprocess under LC_ALL=C and PYTHONUTF8=0 must scan cleanly (exit 1), not crash (exit 2).
            env = dict(os.environ)
            env["LC_ALL"] = "C"
            env["PYTHONUTF8"] = "0"
            proc = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / "tools/check_rust_hygiene.py"),
                    "--repo-root",
                    str(repo),
                    "--staged",
                ],
                env=env,
                capture_output=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 1, proc.stderr.decode("utf-8", errors="replace"))
            self.assertIn(b"missing_safety_comment", proc.stdout)

    def test_staged_relative_explicit_path_canonicalization(self):
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td) / "repo"
            repo.mkdir()
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
            target = repo / "src/nvidia/src/a.rs"
            target.parent.mkdir(parents=True)
            target.write_text(
                "pub fn bad(p: *const u32) -> u32 { unsafe { *p } }\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)

            traversing = f"../{repo.name}/src/nvidia/src/a.rs"
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged", traversing]), 1
            )
            # Still matches when deleted from worktree after staging.
            target.unlink()
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged", traversing]), 1
            )
            # Escaping repo root fails cleanly with exit 2.
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged", "../outside.rs"]), 2
            )

    def test_staged_symlink_preserves_index_identity(self):
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td) / "repo"
            repo.mkdir()
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
            bad = repo / "src/nvidia/src/a.rs"
            clean = repo / "src/nvidia/src/b.rs"
            bad.parent.mkdir(parents=True)
            bad.write_text("pub fn bad(p: *const u32) -> u32 { unsafe { *p } }\n", encoding="utf-8")
            clean.write_text("pub fn ok() {}\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)

            # Replace worktree a.rs with a symlink to clean b.rs; --staged must still check indexed a.rs.
            bad.unlink()
            bad.symlink_to(clean)
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged", "src/nvidia/src/a.rs"]), 1
            )
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged", str(bad)]), 1
            )

            # Symlinked repo_root alias works for absolute staged paths.
            link_root = Path(td) / "repo_link"
            link_root.symlink_to(repo)
            self.assertEqual(
                hygiene.main(["--repo-root", str(link_root), "--staged", str(link_root / "src/nvidia/src/a.rs")]),
                1,
            )

            # Symlink directory followed by `..` resolves parent rather than collapsing lexically.
            outside_sub = Path(td) / "outside/sub"
            outside_sub.mkdir(parents=True)
            dir_link = repo / "src/nvidia/src/link"
            dir_link.symlink_to(outside_sub)
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged", "src/nvidia/src/link/../a.rs"]),
                2,
            )

            # Directory alias without trailing slash resolves to indexed descendants.
            src_alias = repo / "src_alias"
            src_alias.symlink_to(repo / "src/nvidia/src")
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged", "src_alias"]),
                1,
            )
            # Symlinked repo_root passed without trailing slash finds staged violations.
            self.assertEqual(
                hygiene.main(["--repo-root", str(link_root), "--staged", str(link_root)]),
                1,
            )
            # Out-of-repo directory alias without trailing slash exits 2.
            outside_alias = repo / "outside_alias"
            outside_alias.symlink_to(outside_sub)
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged", "outside_alias"]),
                2,
            )
            # Replacing staged file a.rs with a symlink to a directory preserves a.rs index identity.
            bad.unlink()
            bad.symlink_to(outside_sub)
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged", "src/nvidia/src/a.rs"]),
                1,
            )
            # Trailing slash on a regular staged file fails cleanly with exit 2.
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged", "src/nvidia/src/b.rs/"]),
                2,
            )
            # Replacing a directory containing indexed files with a symlink preserves index identity.
            sub_dir = repo / "src/nvidia/src/sub"
            sub_dir.mkdir()
            (sub_dir / "nested.rs").write_text(
                "pub fn bad(p: *const u32) -> u32 { unsafe { *p } }\n", encoding="utf-8"
            )
            subprocess.run(["git", "add", "src/nvidia/src/sub/nested.rs"], cwd=repo, check=True)
            (sub_dir / "nested.rs").unlink()
            sub_dir.rmdir()
            sub_dir.symlink_to(outside_sub)
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged", "src/nvidia/src/sub"]),
                1,
            )
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged", "src/nvidia/src/sub/"]),
                1,
            )

            # Child path through a replaced indexed directory (A -> B) still selects indexed A/mod.rs.
            dir_a = repo / "src/nvidia/src/A"
            dir_b = repo / "src/nvidia/src/B"
            dir_a.mkdir()
            dir_b.mkdir()
            (dir_a / "mod.rs").write_text(
                "pub fn bad(p: *const u32) -> u32 { unsafe { *p } }\n", encoding="utf-8"
            )
            (dir_b / "mod.rs").write_text("pub fn clean() {}\n", encoding="utf-8")
            subprocess.run(
                ["git", "add", "src/nvidia/src/A/mod.rs", "src/nvidia/src/B/mod.rs"],
                cwd=repo,
                check=True,
            )
            (dir_a / "mod.rs").unlink()
            dir_a.rmdir()
            dir_a.symlink_to(dir_b)
            buf = io.StringIO()
            with mock.patch("sys.stdout", buf):
                rc = hygiene.main(
                    ["--repo-root", str(repo), "--staged", "--json", "src/nvidia/src/A/mod.rs"]
                )
            self.assertEqual(rc, 1)
            self.assertEqual(
                [item["path"] for item in json.loads(buf.getvalue())],
                ["src/nvidia/src/A/mod.rs"],
            )
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged", "src/nvidia/src/B/mod.rs"]),
                0,
            )
            alias_a = repo / "L"
            alias_a.symlink_to(dir_a)
            buf = io.StringIO()
            with mock.patch("sys.stdout", buf):
                rc = hygiene.main(
                    ["--repo-root", str(repo), "--staged", "--json", "L/mod.rs"]
                )
            self.assertEqual(rc, 1)
            self.assertEqual(
                [item["path"] for item in json.loads(buf.getvalue())],
                ["src/nvidia/src/A/mod.rs"],
            )
            # Symlinked repo_root combined with replaced indexed directory A -> B.
            buf = io.StringIO()
            with mock.patch("sys.stdout", buf):
                rc = hygiene.main(
                    [
                        "--repo-root",
                        str(link_root),
                        "--staged",
                        "--json",
                        str(link_root / "src/nvidia/src/A/mod.rs"),
                    ]
                )
            self.assertEqual(rc, 1)
            self.assertEqual(
                [item["path"] for item in json.loads(buf.getvalue())],
                ["src/nvidia/src/A/mod.rs"],
            )
            # Relative symlink inside a replaced indexed directory resolves against real target dir.
            esc_dir = repo / "src/nvidia/src/E"
            esc_dir.mkdir()
            (esc_dir / "mod.rs").write_text("pub fn ok() {}\n", encoding="utf-8")
            subprocess.run(["git", "add", "src/nvidia/src/E/mod.rs"], cwd=repo, check=True)
            (esc_dir / "mod.rs").unlink()
            esc_dir.rmdir()
            esc_dir.symlink_to(outside_sub)
            (outside_sub / "escape.rs").symlink_to("../real.rs")
            err_buf = io.StringIO()
            with mock.patch("sys.stderr", err_buf):
                rc = hygiene.main(
                    ["--repo-root", str(repo), "--staged", "src/nvidia/src/E/escape.rs"]
                )
            self.assertEqual(rc, 2)
            self.assertNotIn("explicit path not found", err_buf.getvalue())
            self.assertIn("is not in the subpath", err_buf.getvalue())
            # Double-slash absolute POSIX path still normalizes to the repo root
            # both for explicit arguments (p.anchor) and symlink targets (target.anchor).
            if os.name == "posix":
                buf = io.StringIO()
                with mock.patch("sys.stdout", buf):
                    rc = hygiene.main(
                        [
                            "--repo-root",
                            str(repo),
                            "--staged",
                            "--json",
                            f"/{repo}/src/nvidia/src/a.rs",
                        ]
                    )
                self.assertEqual(rc, 1)
                self.assertEqual(
                    [item["path"] for item in json.loads(buf.getvalue())],
                    ["src/nvidia/src/a.rs"],
                )
                dbl_link = repo / "dbl_target_link"
                dbl_link.symlink_to(f"/{repo}/src/nvidia/src/a.rs")
                buf = io.StringIO()
                with mock.patch("sys.stdout", buf):
                    rc = hygiene.main(
                        ["--repo-root", str(repo), "--staged", "--json", "dbl_target_link"]
                    )
                self.assertEqual(rc, 1)
                self.assertEqual(
                    [item["path"] for item in json.loads(buf.getvalue())],
                    ["src/nvidia/src/a.rs"],
                )
            # Symlink loop fails cleanly with exit 2 instead of hanging.
            loop_a = repo / "loop_a"
            loop_b = repo / "loop_b"
            loop_a.symlink_to(loop_b)
            loop_b.symlink_to(loop_a)
            self.assertEqual(
                hygiene.main(["--repo-root", str(repo), "--staged", "loop_a"]),
                2,
            )

    def test_staged_parent_traversal_after_replaced_indexed_dir(self):
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td) / "repo"
            repo.mkdir()
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
            src_root = repo / "src/nvidia/src"
            dir_a = src_root / "A"
            dir_b = src_root / "B"
            dir_b_sub = dir_b / "sub"
            dir_a.mkdir(parents=True)
            dir_b_sub.mkdir(parents=True)
            (src_root / "a.rs").write_text("pub fn clean() {}\n", encoding="utf-8")
            (dir_b / "a.rs").write_text(
                "pub fn bad() { let _ = u32::from_le_bytes([0; 4]); }\n",
                encoding="utf-8",
            )
            (dir_a / "mod.rs").write_text("pub fn ok() {}\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            (dir_a / "mod.rs").unlink()
            dir_a.rmdir()
            dir_a.symlink_to(dir_b_sub)

            buf = io.StringIO()
            with mock.patch("sys.stdout", buf):
                rc = hygiene.main(
                    ["--repo-root", str(repo), "--staged", "--json", "src/nvidia/src/A/../a.rs"]
                )
            self.assertEqual(rc, 1)
            self.assertEqual(
                [item["path"] for item in json.loads(buf.getvalue())],
                ["src/nvidia/src/B/a.rs"],
            )

            # Replacing indexed A with a symlink loop, dangling symlink, or file symlink
            # must fail with exit 2 instead of silently traversing into sibling a.rs.
            for target_path, expected_errs in (
                (dir_a, ("Too many levels of symbolic links", "Symlink loop from")),
                (dir_b / "missing_dir", ("No such file or directory",)),
                (dir_b / "a.rs", ("not a directory",)),
            ):
                dir_a.unlink()
                dir_a.symlink_to(target_path)
                err_buf = io.StringIO()
                with mock.patch("sys.stderr", err_buf):
                    rc = hygiene.main(
                        ["--repo-root", str(repo), "--staged", "src/nvidia/src/A/../a.rs"]
                    )
                self.assertEqual(rc, 2)
                stderr = err_buf.getvalue()
                self.assertTrue(
                    any(expected in stderr for expected in expected_errs),
                    f"expected one of {expected_errs!r} in {stderr!r}",
                )

    def test_non_ascii_filename_under_ascii_stdout(self):
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
            target = repo / "src/nvidia/src/café.rs"
            target.parent.mkdir(parents=True)
            target.write_text("pub fn bad(p: *const u32) -> u32 { unsafe { *p } }\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)

            env = dict(os.environ)
            env["LC_ALL"] = "C"
            env["PYTHONIOENCODING"] = "ascii"
            proc = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / "tools/check_rust_hygiene.py"),
                    "--repo-root",
                    str(repo),
                    "--staged",
                ],
                env=env,
                capture_output=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 1, proc.stderr.decode("utf-8", errors="replace"))
            self.assertEqual(proc.stderr, b"")
            self.assertIn(b"caf\\xe9.rs", proc.stdout)
            self.assertIn(b"missing_safety_comment", proc.stdout)

    def test_deletion_only_hunks_flag_removed_safety_comment(self):
        diff = (
            "+++ b/src/nvidia/src/a.rs\n"
            "@@ -2 +1,0 @@\n"
            "-    // SAFETY: valid\n"
            "+++ b/src/nvidia/src/allow.rs\n"
            "@@ -2 +1,0 @@\n"
            "-    // hygiene-allow: legacy\n"
            "+++ b/src/nvidia/src/cfg.rs\n"
            "@@ -1 +0,0 @@\n"
            "-#[cfg(test)]\n"
            "+++ b/src/nvidia/src/cfg_comb.rs\n"
            "@@ -1,2 +1 @@\n"
            "-#[cfg(test)]\n"
            "-pub fn exposed() {\n"
            "+pub fn helper() {\n"
            "+++ b/src/nvidia/src/cfg_inner.rs\n"
            "@@ -2 +1,0 @@\n"
            "-    #![cfg(test)]\n"
            "+++ b/src/nvidia/src/sd.rs\n"
            "@@ -2 +1,0 @@\n"
            "-    // stock divergence SD-12\n"
            "+++ b/src/nvidia/src/prose.rs\n"
            "@@ -2 +1,0 @@\n"
            "-    // notes on stock divergence\n"
            "+++ b/src/nvidia/src/top.rs\n"
            "@@ -1 +0,0 @@\n"
            "-// unrelated note\n"
        )
        self.assertEqual(
            hygiene.parse_git_diff_added_lines(diff),
            {"src/nvidia/src/cfg_comb.rs": {1}},
        )
        changes = hygiene.parse_git_diff_changes(diff)
        self.assertEqual(changes["src/nvidia/src/a.rs"].added_lines, set())
        self.assertEqual(changes["src/nvidia/src/a.rs"].deletion_anchors, {2})
        self.assertEqual(changes["src/nvidia/src/cfg_comb.rs"].added_lines, {1})
        self.assertEqual(changes["src/nvidia/src/cfg_comb.rs"].deletion_anchors, {2})
        self.assertEqual(changes["src/nvidia/src/cfg_comb.rs"].hunks, [(1, 2, 1, 1)])
        self.assertIsNone(
            hygiene._map_new_to_old_line(1, changes["src/nvidia/src/cfg_comb.rs"].hunks)
        )
        self.assertEqual(
            hygiene._map_new_to_old_line(2, changes["src/nvidia/src/cfg_comb.rs"].hunks),
            3,
        )
        self.assertEqual(
            hygiene._map_new_to_old_line(3, changes["src/nvidia/src/a.rs"].hunks),
            4,
        )

        # Added hunk line beginning with `++ ` (emitted as `+++ ...`) must not hijack header parsing.
        spoof_diff = (
            "diff --git a/src/nvidia/src/a.rs b/src/nvidia/src/a.rs\n"
            "--- a/src/nvidia/src/a.rs\n"
            "+++ b/src/nvidia/src/a.rs\n"
            "@@ -2,0 +3,1 @@\n"
            "+++ b/src/nvidia/src/other.rs\n"
            "@@ -4,0 +6,1 @@\n"
            "+    unsafe { *r }\n"
        )
        spoof_changes = hygiene.parse_git_diff_changes(spoof_diff)
        self.assertEqual(set(spoof_changes.keys()), {"src/nvidia/src/a.rs"})
        self.assertEqual(spoof_changes["src/nvidia/src/a.rs"].added_lines, {3, 6})
        self.assertEqual(
            spoof_changes["src/nvidia/src/a.rs"].hunks,
            [(2, 0, 3, 1), (4, 0, 6, 1)],
        )
        self.assertIsNone(
            hygiene._map_new_to_old_line(6, spoof_changes["src/nvidia/src/a.rs"].hunks)
        )
        self.assertEqual(
            hygiene._map_new_to_old_line(7, spoof_changes["src/nvidia/src/a.rs"].hunks),
            5,
        )

        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
            direct = repo / "src/nvidia/src/direct.rs"
            direct.parent.mkdir(parents=True)
            direct.write_text(
                "pub fn f(p: *const u32) -> u32 {\n"
                "    // SAFETY: valid\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            attr = repo / "src/nvidia/src/attr.rs"
            attr.write_text(
                "pub fn g(p: *const u32) -> u32 {\n"
                "    // SAFETY: valid\n"
                "    #[allow(unused)]\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            unrelated = repo / "src/nvidia/src/unrelated.rs"
            unrelated.write_text(
                "pub fn h(p: *const u32, a: &mut [u8]) -> u32 {\n"
                "    // unrelated comment\n"
                "    a.fill(0);\n"
                "    unsafe { *p }\n"
                "    // remove me\n"
                "}\n",
                encoding="utf-8",
            )
            allow_file = repo / "src/nvidia/src/allow_removed.rs"
            allow_file.write_text(
                "pub fn keep(a: &mut [u8]) {\n"
                "    // hygiene-allow: legacy fill\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            cfg_file = repo / "src/nvidia/src/cfg_removed.rs"
            cfg_file.write_text(
                "#[cfg(test)]\n"
                "pub fn exposed(a: &mut [u8], p: *const u32) -> u32 {\n"
                "    a.fill(0);\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            renamed_src = repo / "src/nvidia/src/moved_tests.rs"
            renamed_src.write_text(
                "pub fn moved(a: &mut [u8]) {\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "base"], cwd=repo, check=True)

            # Delete SAFETY comments, an allow comment, standalone #[cfg(test)],
            # unrelated comments, and rename an excluded *_tests.rs file to production.
            direct.write_text(
                "pub fn f(p: *const u32) -> u32 {\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            attr.write_text(
                "pub fn g(p: *const u32) -> u32 {\n"
                "    #[allow(unused)]\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            unrelated.write_text(
                "pub fn h(p: *const u32, a: &mut [u8]) -> u32 {\n"
                "    a.fill(0);\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            allow_file.write_text(
                "pub fn keep(a: &mut [u8]) {\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            cfg_file.write_text(
                "pub fn exposed(a: &mut [u8], p: *const u32) -> u32 {\n"
                "    a.fill(0);\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            renamed_dst = repo / "src/nvidia/src/moved.rs"
            subprocess.run(
                ["git", "mv", str(renamed_src), str(renamed_dst)],
                cwd=repo,
                check=True,
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)

            expected = [
                ("src/nvidia/src/allow_removed.rs", 2, "fill"),
                ("src/nvidia/src/attr.rs", 3, "missing_safety_comment"),
                ("src/nvidia/src/cfg_removed.rs", 2, "fill"),
                ("src/nvidia/src/cfg_removed.rs", 3, "missing_safety_comment"),
                ("src/nvidia/src/direct.rs", 2, "missing_safety_comment"),
                ("src/nvidia/src/moved.rs", 2, "fill"),
            ]
            for args in (
                ["--repo-root", str(repo), "--staged", "--json"],
                ["--repo-root", str(repo), "--diff-base", "HEAD", "--json"],
            ):
                buf = io.StringIO()
                with mock.patch("sys.stdout", buf):
                    rc = hygiene.main(args)
                self.assertEqual(rc, 1)
                self.assertEqual(
                    [(item["path"], item["line"], item["check"]) for item in json.loads(buf.getvalue())],
                    expected,
                )

    def test_trailing_allow_comment_does_not_leak_to_next_line(self):
        src = (
            "pub fn f(a: &mut [u8], b: &[u8]) {\n"
            "    a.copy_from_slice(b); // hygiene-allow: legacy copy\n"
            "    a.fill(0);\n"
            "    // hygiene-allow: intentional fill\n"
            "    a.fill(1);\n"
            "    let _ = 1; /* hygiene-allow: trailing block\n"
            "     */\n"
            "    a.fill(2);\n"
            "    /* hygiene-allow: standalone block\n"
            "     */\n"
            "    a.fill(3);\n"
            "}\n"
        )
        findings = hygiene.scan_source("src/nvidia/src/a.rs", src, rule="banned")
        self.assertEqual([(f.line, f.check) for f in findings], [(3, "fill"), (8, "fill")])

    def test_unicode_identifiers_labels_headers_and_modules(self):
        # Unicode label with combining mark in labeled break (`str_eq`), plus
        # Unicode function names called before `==` (not `str_eq`).
        src_eq = (
            "pub fn f(s: &str) {\n"
            "    let _ = 'e\u0301x: loop { break 'e\u0301x (\"foo\") == s; };\n"
            "    let _ = 'e\u0301: loop { break 'e\u0301 (\"foo\") == s; };\n"
            '    let _ = é("foo") == 3;\n'
            '    let _ = e\u0301("foo") == 3;\n'
            "}\n"
        )
        self.assertEqual(
            [(f.line, f.check) for f in hygiene.scan_source("src/nvidia/src/a.rs", src_eq, rule="banned")],
            [(2, "str_eq"), (3, "str_eq")],
        )

        # Unicode function names must not inherit SAFETY across the function header.
        src_safety = (
            "// SAFETY: p is valid\n"
            "pub fn é(p: *const u8) { unsafe { *p }; }\n"
            "// SAFETY: p is valid\n"
            "pub fn e\u0301(p: *const u8) { unsafe { *p }; }\n"
        )
        self.assertEqual(
            [(f.line, f.check) for f in hygiene.scan_source("src/nvidia/src/a.rs", src_safety, rule="safety")],
            [(2, "missing_safety_comment"), (4, "missing_safety_comment")],
        )

        # Sibling Unicode modules with one extern "C" block each must stay clean.
        src_mods = (
            "mod é {\n"
            '    unsafe extern "C" { fn a(); }\n'
            "}\n"
            "mod e\u0301 {\n"
            '    unsafe extern "C" { fn b(); }\n'
            "}\n"
        )
        self.assertEqual(hygiene.scan_source("src/nvidia/src/a.rs", src_mods, rule="banned"), [])

    def test_non_directive_deletions_detached_allow_and_inner_cfg_test_scope(self):
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
            src_dir = repo / "src/nvidia/src"
            src_dir.mkdir(parents=True)

            unsafe_body = src_dir / "unsafe_body.rs"
            unsafe_body.write_text(
                "pub fn f(p: *const u32, q: *const u32) -> u32 {\n"
                "    unsafe {\n"
                "        let a = *p;\n"
                "        let _b = *q;\n"
                "        a\n"
                "    }\n"
                "}\n",
                encoding="utf-8",
            )
            ml_safety = src_dir / "ml_safety.rs"
            ml_safety.write_text(
                "pub fn f(p: *const u32) -> u32 {\n"
                "    /* SAFETY:\n"
                "     * p is valid\n"
                "     */\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            ml_allow = src_dir / "ml_allow.rs"
            ml_allow.write_text(
                "pub fn f(a: &mut [u8]) {\n"
                "    /* hygiene-allow:\n"
                "     * legacy fill\n"
                "     */\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            detach = src_dir / "detach.rs"
            detach.write_text(
                "pub fn f(a: &mut [u8]) {\n"
                "    // hygiene-allow: legacy fill\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            inner_rename = src_dir / "inner_rename.rs"
            inner_rename.write_text(
                "pub fn legacy(a: &mut [u8]) { a.fill(0); }\n"
                "fn f(a: &mut [u8]) {\n"
                "    #![cfg(test)]\n"
                "    a.fill(1);\n"
                "}\n",
                encoding="utf-8",
            )
            crate_inner = src_dir / "crate_inner.rs"
            crate_inner.write_text(
                "#![cfg(test)]\n"
                "pub fn exposed(a: &mut [u8]) {\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            mod_rename = src_dir / "mod_rename.rs"
            mod_rename.write_text(
                "pub fn legacy(a: &mut [u8]) { a.fill(0); }\n"
                "mod m {\n"
                "    #![cfg(test)]\n"
                "    fn inner(a: &mut [u8]) {\n"
                "        a.fill(1);\n"
                "    }\n"
                "    fn sibling(a: &mut [u8]) { a.fill(2); }\n"
                "}\n",
                encoding="utf-8",
            )
            crate_comment_brace = src_dir / "crate_comment_brace.rs"
            crate_comment_brace.write_text(
                "// header note {\n"
                "#![cfg(test)]\n"
                "pub fn hidden(a: &mut [u8]) { a.fill(0); }\n",
                encoding="utf-8",
            )
            allow_rewrite = src_dir / "allow_rewrite.rs"
            allow_rewrite.write_text(
                "pub fn f(a: &mut [u8]) {\n"
                "    /* hygiene-allow:\n"
                "     * legacy fill\n"
                "     */\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            allow_close_edit = src_dir / "allow_close_edit.rs"
            allow_close_edit.write_text(
                "pub fn f(a: &mut [u8]) {\n"
                "    /* hygiene-allow:\n"
                "     * legacy fill\n"
                "     */\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            balanced_mod = src_dir / "balanced_mod.rs"
            balanced_mod.write_text(
                "pub fn legacy(a: &mut [u8]) { a.fill(0); }\n"
                "mod tests {\n"
                "    #![cfg(test)]\n"
                "    fn t(a: &mut [u8]) { a.fill(1); }\n"
                "}\n",
                encoding="utf-8",
            )
            trailing_ml = src_dir / "trailing_ml.rs"
            trailing_ml.write_text(
                "pub fn f(a: &mut [u8]) {\n"
                "    let _ = 1; /* hygiene-allow: unrelated statement\n"
                "     * reason text\n"
                "     */\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            prose_mention = src_dir / "prose_mention.rs"
            prose_mention.write_text(
                "pub fn f(a: &mut [u8]) {\n"
                "    /* Notes:\n"
                "     * hygiene-allow: describes the annotation syntax\n"
                "     * ordinary prose\n"
                "     */\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            split_cfg = src_dir / "split_cfg.rs"
            split_cfg.write_text(
                "#[cfg(\n"
                "    test\n"
                ")]\n"
                "pub fn newly_prod(p: *const u32) -> u32 {\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            split_cfg_attr = src_dir / "split_cfg_attr.rs"
            split_cfg_attr.write_text(
                "#[cfg(\n"
                "    test\n"
                ")]\n"
                "pub fn f(a: &mut [u8]) { a.fill(0); }\n",
                encoding="utf-8",
            )
            reindent_prod_cfg = src_dir / "reindent_prod_cfg.rs"
            reindent_prod_cfg.write_text(
                "#[cfg(\n"
                '    feature = "gpu"\n'
                ")]\n"
                "pub fn f(a: &mut [u8]) {\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            closing_line_allow = src_dir / "closing_line_allow.rs"
            closing_line_allow.write_text(
                "pub fn f(a: &mut [u8]) {\n"
                "    /* hygiene-allow:\n"
                "       reviewed fill\n"
                "     */ a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            closing_line_safety = src_dir / "closing_line_safety.rs"
            closing_line_safety.write_text(
                "pub fn g(p: *const u8) -> u8 {\n"
                "    /* SAFETY:\n"
                "       p is valid\n"
                "     */ unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "base"], cwd=repo, check=True)

            # 1. Delete statement inside undocumented unsafe block.
            unsafe_body.write_text(
                "pub fn f(p: *const u32, q: *const u32) -> u32 {\n"
                "    unsafe {\n"
                "        let a = *p;\n"
                "        a\n"
                "    }\n"
                "}\n",
                encoding="utf-8",
            )
            # 2. Delete only reason line inside multiline SAFETY comment.
            ml_safety.write_text(
                "pub fn f(p: *const u32) -> u32 {\n"
                "    /* SAFETY:\n"
                "     */\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            # 3. Delete only reason line inside multiline hygiene-allow comment.
            ml_allow.write_text(
                "pub fn f(a: &mut [u8]) {\n"
                "    /* hygiene-allow:\n"
                "     */\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            # 4. Insert intervening line detaching previous-line hygiene-allow comment.
            detach.write_text(
                "pub fn f(a: &mut [u8]) {\n"
                "    // hygiene-allow: legacy fill\n"
                "    let _ = 1;\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            # 5. Combined hunk renaming fn header while removing #![cfg(test)] stays scoped to fn g.
            inner_rename.write_text(
                "pub fn legacy(a: &mut [u8]) { a.fill(0); }\n"
                "fn g(a: &mut [u8]) {\n"
                "    a.fill(1);\n"
                "}\n",
                encoding="utf-8",
            )
            # 6. Crate-level #![cfg(test)] removal still expands to the whole file.
            crate_inner.write_text(
                "pub fn exposed(a: &mut [u8]) {\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            # 7. Nested module + inner fn rewrite removing #![cfg(test)] flags sibling too, not legacy.
            mod_rename.write_text(
                "pub fn legacy(a: &mut [u8]) { a.fill(0); }\n"
                "pub mod m {\n"
                "    pub fn inner(a: &mut [u8]) {\n"
                "        a.fill(1);\n"
                "    }\n"
                "    fn sibling(a: &mut [u8]) { a.fill(2); }\n"
                "}\n",
                encoding="utf-8",
            )
            # 8. Deleted comment containing `{` above crate-level #![cfg(test)] must still scan file.
            crate_comment_brace.write_text(
                "pub fn added() {}\n"
                "pub fn hidden(a: &mut [u8]) { a.fill(0); }\n",
                encoding="utf-8",
            )
            # 9. Rewriting `/* hygiene-allow:` to `/* note:` must still re-check a.fill(0).
            allow_rewrite.write_text(
                "pub fn f(a: &mut [u8]) {\n"
                "    /* note:\n"
                "     * legacy fill\n"
                "     */\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            # 10. Deleting reason line together with editing closing `*/` must still re-check a.fill(0).
            allow_close_edit.write_text(
                "pub fn f(a: &mut [u8]) {\n"
                "    /* hygiene-allow:\n"
                "*/\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            # 11. Replacing a self-contained #![cfg(test)] module with `mod tests {}` ignores legacy.
            balanced_mod.write_text(
                "pub fn legacy(a: &mut [u8]) { a.fill(0); }\n"
                "mod tests {}\n",
                encoding="utf-8",
            )
            # 12. Editing reason text inside a trailing block comment must not flag following legacy fill.
            trailing_ml.write_text(
                "pub fn f(a: &mut [u8]) {\n"
                "    let _ = 1; /* hygiene-allow: unrelated statement\n"
                "     * updated reason\n"
                "     */\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            # 13. Deleting prose mentioning `hygiene-allow:` must not flag following legacy fill.
            prose_mention.write_text(
                "pub fn f(a: &mut [u8]) {\n"
                "    /* Notes:\n"
                "     * ordinary prose\n"
                "     */\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            # 14. Editing only the middle line of a split #[cfg(\n    test\n)] expands to the fn body.
            split_cfg.write_text(
                "#[cfg(\n"
                '    feature = "gpu"\n'
                ")]\n"
                "pub fn newly_prod(p: *const u32) -> u32 {\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            # 15. Rewriting split #[cfg(\n    test -> #[cfg_attr(\n    test, allow(dead_code) rescans body.
            split_cfg_attr.write_text(
                "#[cfg_attr(\n"
                "    test, allow(dead_code)\n"
                ")]\n"
                "pub fn f(a: &mut [u8]) { a.fill(0); }\n",
                encoding="utf-8",
            )
            # 16. Reindenting predicate inside production #[cfg(...)] must not flag untouched fill.
            reindent_prod_cfg.write_text(
                "#[cfg(\n"
                '        feature = "gpu"\n'
                ")]\n"
                "pub fn f(a: &mut [u8]) {\n"
                "    a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            # 17. Deleting reason inside multiline allow comment whose closing line holds consumer.
            closing_line_allow.write_text(
                "pub fn f(a: &mut [u8]) {\n"
                "    /* hygiene-allow:\n"
                "     */ a.fill(0);\n"
                "}\n",
                encoding="utf-8",
            )
            # 18. Deleting reason inside multiline SAFETY comment whose closing line holds consumer.
            closing_line_safety.write_text(
                "pub fn g(p: *const u8) -> u8 {\n"
                "    /* SAFETY:\n"
                "     */ unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)

            expected = [
                ("src/nvidia/src/allow_close_edit.rs", 4, "fill"),
                ("src/nvidia/src/allow_rewrite.rs", 5, "fill"),
                ("src/nvidia/src/closing_line_allow.rs", 3, "fill"),
                ("src/nvidia/src/closing_line_safety.rs", 3, "missing_safety_comment"),
                ("src/nvidia/src/crate_comment_brace.rs", 2, "fill"),
                ("src/nvidia/src/crate_inner.rs", 2, "fill"),
                ("src/nvidia/src/detach.rs", 4, "fill"),
                ("src/nvidia/src/inner_rename.rs", 3, "fill"),
                ("src/nvidia/src/ml_allow.rs", 4, "fill"),
                ("src/nvidia/src/ml_safety.rs", 4, "missing_safety_comment"),
                ("src/nvidia/src/mod_rename.rs", 4, "fill"),
                ("src/nvidia/src/mod_rename.rs", 6, "fill"),
                ("src/nvidia/src/split_cfg.rs", 5, "missing_safety_comment"),
                ("src/nvidia/src/split_cfg_attr.rs", 4, "fill"),
                ("src/nvidia/src/unsafe_body.rs", 2, "missing_safety_comment"),
            ]
            for args in (
                ["--repo-root", str(repo), "--staged", "--json"],
                ["--repo-root", str(repo), "--diff-base", "HEAD", "--json"],
            ):
                buf = io.StringIO()
                with mock.patch("sys.stdout", buf):
                    rc = hygiene.main(args)
                self.assertEqual(rc, 1)
                self.assertEqual(
                    [(item["path"], item["line"], item["check"]) for item in json.loads(buf.getvalue())],
                    expected,
                )

    def test_first_extern_same_line_banned_and_inter_hunk_context(self):
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
            subprocess.run(["git", "config", "diff.interHunkContext", "3"], cwd=repo, check=True)
            src_dir = repo / "src/nvidia/src"
            src_dir.mkdir(parents=True)

            # 1. First extern block inserted before an allowed existing block.
            ext_before = src_dir / "ext_before.rs"
            ext_before.write_text(
                "// hygiene-allow: existing declaration\n"
                'unsafe extern "C" { fn old(); }\n',
                encoding="utf-8",
            )
            # 2. Second extern block added below an untouched first block.
            ext_after = src_dir / "ext_after.rs"
            ext_after.write_text(
                'unsafe extern "C" { fn first(); }\n',
                encoding="utf-8",
            )
            # 3. Same-line dual str_eq where only second multiline comparison changes.
            same_line_edit = src_dir / "same_line_edit.rs"
            same_line_edit.write_text(
                "pub fn f(s: &str) {\n"
                '    let _ = (s == "a") || s ==\n'
                '        "b";\n'
                "}\n",
                encoding="utf-8",
            )
            # 4. Same-line dual str_eq untouched while unrelated line changes.
            same_line_untouched = src_dir / "same_line_untouched.rs"
            same_line_untouched.write_text(
                "pub fn f(s: &str) {\n"
                '    let _ = (s == "a") || s ==\n'
                '        "b";\n'
                "    let _y = 1;\n"
                "}\n",
                encoding="utf-8",
            )
            # 5. Nearby edits around untouched legacy unsafe with diff.interHunkContext=3.
            inter_hunk = src_dir / "inter_hunk.rs"
            inter_hunk.write_text(
                "pub fn f(p: *const u32) -> u32 {\n"
                "    let _a = 1;\n"
                "    let v = unsafe { *p };\n"
                "    let _b = 2;\n"
                "    let _c = 3;\n"
                "    v\n"
                "}\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "base"], cwd=repo, check=True)

            ext_before.write_text(
                'unsafe extern "C" { fn new(); }\n'
                "// hygiene-allow: existing declaration\n"
                'unsafe extern "C" { fn old(); }\n',
                encoding="utf-8",
            )
            ext_after.write_text(
                'unsafe extern "C" { fn first(); }\n'
                'unsafe extern "C" { fn second(); }\n',
                encoding="utf-8",
            )
            same_line_edit.write_text(
                "pub fn f(s: &str) {\n"
                '    let _ = (s == "a") || s ==\n'
                '        "c";\n'
                "}\n",
                encoding="utf-8",
            )
            same_line_untouched.write_text(
                "pub fn f(s: &str) {\n"
                '    let _ = (s == "a") || s ==\n'
                '        "b";\n'
                "    let _y = 2;\n"
                "}\n",
                encoding="utf-8",
            )
            inter_hunk.write_text(
                "pub fn f(p: *const u32) -> u32 {\n"
                "    let _a = 10;\n"
                "    let v = unsafe { *p };\n"
                "    let _b = 2;\n"
                "    let _c = 30;\n"
                "    v\n"
                "}\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)

            expected = [
                ("src/nvidia/src/ext_after.rs", 2, "repeated_extern_c"),
                ("src/nvidia/src/ext_before.rs", 1, "repeated_extern_c"),
                ("src/nvidia/src/same_line_edit.rs", 2, "str_eq"),
            ]
            for args in (
                ["--repo-root", str(repo), "--staged", "--json"],
                ["--repo-root", str(repo), "--diff-base", "HEAD", "--json"],
            ):
                buf = io.StringIO()
                with mock.patch("sys.stdout", buf):
                    rc = hygiene.main(args)
                self.assertEqual(rc, 1)
                self.assertEqual(
                    [(item["path"], item["line"], item["check"]) for item in json.loads(buf.getvalue())],
                    expected,
                )

    def test_cfg_test_if_else_multiline_attr_safety_same_line_extern_and_raw_git_diff(self):
        # 1. #[cfg(test)] if ... else if ... else ... excludes all branches, not following code.
        src_if = (
            "pub fn f(a: &mut [u8], cond: bool) {\n"
            "    #[cfg(test)]\n"
            "    if true {} else if cond { a.fill(0); } else { a.fill(1); }\n"
            "    a.fill(2);\n"
            "}\n"
        )
        self.assertEqual(
            [(f.line, f.check) for f in hygiene.scan_source("src/nvidia/src/a.rs", src_if, rule="banned")],
            [(4, "fill")],
        )

        # 2. Inline SAFETY comment before a multiline attribute covers `unsafe {`, while code gap rejects.
        src_attr = (
            "pub fn ok(p: *const u8) -> u8 {\n"
            "    /* SAFETY: p is valid */ #[allow(\n"
            "        unused\n"
            "    )] unsafe { *p }\n"
            "}\n"
            "pub fn bad(p: *const u8) -> u8 {\n"
            "    /* SAFETY: stale */ foo(); #[allow(\n"
            "        unused\n"
            "    )] unsafe { *p }\n"
            "}\n"
        )
        self.assertEqual(
            [(f.line, f.check) for f in hygiene.scan_source("src/nvidia/src/a.rs", src_attr, rule="safety")],
            [(9, "missing_safety_comment")],
        )

        # 3 & 4. Two extern blocks on one line after removing #[cfg(test)], plus
        # diff.external=true / core.bigFileThreshold=1 must not suppress textual diffs.
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
            subprocess.run(["git", "config", "diff.external", "true"], cwd=repo, check=True)
            subprocess.run(["git", "config", "core.bigFileThreshold", "1"], cwd=repo, check=True)
            src_dir = repo / "src/nvidia/src"
            src_dir.mkdir(parents=True)

            bindings = src_dir / "bindings.rs"
            bindings.write_text(
                "#[cfg(test)]\n"
                "mod bindings {\n"
                '    unsafe extern "C" { fn a(); } unsafe extern "C" { fn b(); }\n'
                "}\n",
                encoding="utf-8",
            )
            new_unsafe = src_dir / "new_unsafe.rs"
            new_unsafe.write_text("pub fn clean() {}\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "base"], cwd=repo, check=True)

            bindings.write_text(
                "mod bindings {\n"
                '    unsafe extern "C" { fn a(); } unsafe extern "C" { fn b(); }\n'
                "}\n",
                encoding="utf-8",
            )
            new_unsafe.write_text(
                "pub fn bad(p: *const u32) -> u32 {\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)

            expected = [
                ("src/nvidia/src/bindings.rs", 2, "repeated_extern_c"),
                ("src/nvidia/src/new_unsafe.rs", 2, "missing_safety_comment"),
            ]
            for args in (
                ["--repo-root", str(repo), "--staged", "--json"],
                ["--repo-root", str(repo), "--diff-base", "HEAD", "--json"],
            ):
                buf = io.StringIO()
                with mock.patch("sys.stdout", buf):
                    rc = hygiene.main(args)
                self.assertEqual(rc, 1)
                self.assertEqual(
                    [(item["path"], item["line"], item["check"]) for item in json.loads(buf.getvalue())],
                    expected,
                )

    def test_cfg_test_if_else_accepts_form_feed_and_vertical_tab(self):
        src = (
            "#[cfg(test)]\n"
            "if true {}\f else\v{ a.fill(0); }\n"
            "a.fill(1);\n"
        )
        findings = hygiene.scan_source("src/nvidia/src/a.rs", src, rule="banned")
        self.assertEqual([(f.line, f.check) for f in findings], [(3, "fill")])

    def test_git_repo_env_isolation_and_same_repo_index_preservation(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            other_repo = root / "other"
            target_repo = root / "target"
            self._init_base_repo(other_repo)
            self._init_base_repo(target_repo)

            src_dir = target_repo / "src/nvidia/src"
            (src_dir / "a.rs").write_text(
                "pub fn bad(p: *const u32) -> u32 {\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "src/nvidia/src/a.rs"], cwd=target_repo, check=True)

            # Foreign GIT_DIR / GIT_WORK_TREE / GIT_INDEX_FILE must not redirect --repo-root.
            buf = io.StringIO()
            with mock.patch.dict(
                os.environ,
                {
                    "GIT_DIR": str(other_repo / ".git"),
                    "GIT_WORK_TREE": str(other_repo),
                    "GIT_INDEX_FILE": str(other_repo / ".git/index"),
                },
            ):
                with mock.patch("sys.stdout", buf):
                    rc = hygiene.main(["--repo-root", str(target_repo), "--staged", "--json"])
            self.assertEqual(rc, 1)
            self.assertEqual(
                [(item["path"], item["line"], item["check"]) for item in json.loads(buf.getvalue())],
                [("src/nvidia/src/a.rs", 2, "missing_safety_comment")],
            )

            # Same-repo alternate GIT_INDEX_FILE (e.g. partial commit hook) must be honored.
            alt_index = target_repo / ".git/alt-index"
            alt_env = dict(os.environ, GIT_INDEX_FILE=str(alt_index))
            subprocess.run(["git", "read-tree", "HEAD"], cwd=target_repo, env=alt_env, check=True)
            (src_dir / "alt.rs").write_text(
                "pub fn alt(p: *const u32) -> u32 {\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "src/nvidia/src/alt.rs"], cwd=target_repo, env=alt_env, check=True)

            buf = io.StringIO()
            with mock.patch.dict(
                os.environ,
                {
                    "GIT_DIR": str(target_repo / ".git"),
                    "GIT_INDEX_FILE": str(alt_index),
                },
            ):
                with mock.patch("sys.stdout", buf):
                    rc = hygiene.main(["--repo-root", str(target_repo), "--staged", "--json"])
            self.assertEqual(rc, 1)
            self.assertEqual(
                [(item["path"], item["line"], item["check"]) for item in json.loads(buf.getvalue())],
                [("src/nvidia/src/alt.rs", 2, "missing_safety_comment")],
            )

            # Relative GIT_INDEX_FILE=.git/index from another repo (with no GIT_DIR /
            # GIT_WORK_TREE / GIT_COMMON_DIR) must not redirect --repo-root to caller's index.
            prev_cwd = os.getcwd()
            try:
                os.chdir(other_repo)
                buf = io.StringIO()
                with mock.patch.dict(os.environ, {"GIT_INDEX_FILE": ".git/index"}):
                    with mock.patch("sys.stdout", buf):
                        rc = hygiene.main(["--repo-root", str(target_repo), "--staged", "--json"])
                self.assertEqual(rc, 1)
                self.assertEqual(
                    [(item["path"], item["line"], item["check"]) for item in json.loads(buf.getvalue())],
                    [("src/nvidia/src/a.rs", 2, "missing_safety_comment")],
                )

                # External index from a nested repo inside target_repo (no GIT_DIR)
                # must also be dropped.
                nested_repo = target_repo / "nested"
                self._init_base_repo(nested_repo)
                nested_index = root / "nested-index"
                nested_env = dict(os.environ, GIT_INDEX_FILE=str(nested_index))
                subprocess.run(["git", "read-tree", "HEAD"], cwd=nested_repo, env=nested_env, check=True)
                os.chdir(nested_repo)
                buf = io.StringIO()
                with mock.patch.dict(os.environ, {"GIT_INDEX_FILE": str(nested_index)}):
                    with mock.patch("sys.stdout", buf):
                        rc = hygiene.main(["--repo-root", str(target_repo), "--staged", "--json"])
                self.assertEqual(rc, 1)
                self.assertEqual(
                    [(item["path"], item["line"], item["check"]) for item in json.loads(buf.getvalue())],
                    [("src/nvidia/src/a.rs", 2, "missing_safety_comment")],
                )

                # Same-repo caller with an external alternate GIT_INDEX_FILE (no GIT_DIR)
                # must keep honoring that alternate index.
                outside_index = root / "target-alt-index"
                outside_env = dict(os.environ, GIT_INDEX_FILE=str(outside_index))
                subprocess.run(["git", "read-tree", "HEAD"], cwd=target_repo, env=outside_env, check=True)
                subprocess.run(["git", "add", "src/nvidia/src/alt.rs"], cwd=target_repo, env=outside_env, check=True)
                os.chdir(target_repo)
                buf = io.StringIO()
                with mock.patch.dict(os.environ, {"GIT_INDEX_FILE": str(outside_index)}):
                    with mock.patch("sys.stdout", buf):
                        rc = hygiene.main(["--repo-root", str(target_repo), "--staged", "--json"])
                self.assertEqual(rc, 1)
                self.assertEqual(
                    [(item["path"], item["line"], item["check"]) for item in json.loads(buf.getvalue())],
                    [("src/nvidia/src/alt.rs", 2, "missing_safety_comment")],
                )
            finally:
                os.chdir(prev_cwd)

    def test_git_worktree_index_isolation_and_newline_repo_path(self):
        def run_staged(repo_root: Path, env_overrides: dict[str, str]) -> tuple[int, list[tuple[str, int, str]]]:
            buf = io.StringIO()
            with mock.patch.dict(os.environ, env_overrides):
                with mock.patch("sys.stdout", buf):
                    rc = hygiene.main(["--repo-root", str(repo_root), "--staged", "--json"])
            raw = buf.getvalue().strip()
            findings = (
                [(item["path"], item["line"], item["check"]) for item in json.loads(raw)]
                if raw
                else []
            )
            return rc, findings

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            main_repo = root / "main"
            wt = root / "wt"
            self._init_base_repo(main_repo)
            subprocess.run(
                ["git", "worktree", "add", "-q", "-b", "wt-branch", str(wt), "HEAD"],
                cwd=main_repo,
                check=True,
            )

            # Stage an undocumented unsafe block in main_repo's default index.
            (main_repo / "src/nvidia/src/main_bad.rs").write_text(
                "pub fn main_bad(p: *const u32) -> u32 {\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "src/nvidia/src/main_bad.rs"], cwd=main_repo, check=True)

            wt_git_dir_raw = subprocess.check_output(
                ["git", "rev-parse", "--git-dir"], cwd=wt
            ).decode("utf-8").rstrip("\n")
            wt_git_dir = (wt / wt_git_dir_raw).resolve()
            wt_index = wt_git_dir / "index"
            wt_alt_index = wt_git_dir / "alt-index"

            # Populate wt's alternate index with wt_alt.rs.
            wt_alt_env = dict(os.environ, GIT_INDEX_FILE=str(wt_alt_index))
            subprocess.run(["git", "read-tree", "HEAD"], cwd=wt, env=wt_alt_env, check=True)
            (wt / "src/nvidia/src/wt_alt.rs").write_text(
                "pub fn wt_alt(p: *const u32) -> u32 {\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "src/nvidia/src/wt_alt.rs"], cwd=wt, env=wt_alt_env, check=True)

            prev_cwd = os.getcwd()
            try:
                # 1a. Main repo rejects linked worktree index WITHOUT GIT_DIR.
                os.chdir(main_repo)
                rc, findings = run_staged(main_repo, {"GIT_INDEX_FILE": str(wt_index)})
                self.assertEqual(rc, 1)
                self.assertEqual(findings, [("src/nvidia/src/main_bad.rs", 2, "missing_safety_comment")])

                # 1b. Main repo rejects linked worktree index WITH GIT_DIR set to main_repo/.git.
                rc, findings = run_staged(
                    main_repo,
                    {
                        "GIT_DIR": str(main_repo / ".git"),
                        "GIT_INDEX_FILE": str(wt_index),
                    },
                )
                self.assertEqual(rc, 1)
                self.assertEqual(findings, [("src/nvidia/src/main_bad.rs", 2, "missing_safety_comment")])

                # 1c. Linked worktree preserves its OWN alternate index.
                os.chdir(wt)
                rc, findings = run_staged(wt, {"GIT_INDEX_FILE": str(wt_alt_index)})
                self.assertEqual(rc, 1)
                self.assertEqual(findings, [("src/nvidia/src/wt_alt.rs", 2, "missing_safety_comment")])

                # 1c-ii. Linked worktree preserves a custom alternate index in target_common_dir.
                wt_common_alt = main_repo / ".git/wt-review-index"
                wt_common_alt_env = dict(os.environ, GIT_INDEX_FILE=str(wt_common_alt))
                subprocess.run(["git", "read-tree", "HEAD"], cwd=wt, env=wt_common_alt_env, check=True)
                subprocess.run(["git", "add", "src/nvidia/src/wt_alt.rs"], cwd=wt, env=wt_common_alt_env, check=True)
                rc, findings = run_staged(wt, {"GIT_INDEX_FILE": str(wt_common_alt)})
                self.assertEqual(rc, 1)
                self.assertEqual(findings, [("src/nvidia/src/wt_alt.rs", 2, "missing_safety_comment")])

                # 1d. Linked worktree rejects main repo index even WITH GIT_DIR set to wt_git_dir.
                (wt / "src/nvidia/src/wt_bad.rs").write_text(
                    "pub fn wt_bad(p: *const u32) -> u32 {\n"
                    "    unsafe { *p }\n"
                    "}\n",
                    encoding="utf-8",
                )
                subprocess.run(["git", "add", "src/nvidia/src/wt_bad.rs"], cwd=wt, check=True)
                rc, findings = run_staged(
                    wt,
                    {
                        "GIT_DIR": str(wt_git_dir),
                        "GIT_INDEX_FILE": str(main_repo / ".git/index"),
                    },
                )
                self.assertEqual(rc, 1)
                self.assertEqual(findings, [("src/nvidia/src/wt_bad.rs", 2, "missing_safety_comment")])

                # 2. Repository path containing a newline preserves valid alternate indexes.
                if os.name == "posix":
                    nl_repo = root / "line\nbreak"
                    self._init_base_repo(nl_repo)
                    nl_alt_index = nl_repo / ".git/alt-index"
                    nl_ext_index = root / "nl-ext-index"
                    (nl_repo / "src/nvidia/src/nl_bad.rs").write_text(
                        "pub fn nl_bad(p: *const u32) -> u32 {\n"
                        "    unsafe { *p }\n"
                        "}\n",
                        encoding="utf-8",
                    )
                    for idx_path in (nl_alt_index, nl_ext_index):
                        idx_env = dict(os.environ, GIT_INDEX_FILE=str(idx_path))
                        subprocess.run(["git", "read-tree", "HEAD"], cwd=nl_repo, env=idx_env, check=True)
                        subprocess.run(
                            ["git", "add", "src/nvidia/src/nl_bad.rs"],
                            cwd=nl_repo,
                            env=idx_env,
                            check=True,
                        )
                    rc, findings = run_staged(nl_repo, {"GIT_INDEX_FILE": str(nl_alt_index)})
                    self.assertEqual(rc, 1)
                    self.assertEqual(findings, [("src/nvidia/src/nl_bad.rs", 2, "missing_safety_comment")])

                    os.chdir(nl_repo)
                    rc, findings = run_staged(nl_repo, {"GIT_INDEX_FILE": str(nl_ext_index)})
                    self.assertEqual(rc, 1)
                    self.assertEqual(findings, [("src/nvidia/src/nl_bad.rs", 2, "missing_safety_comment")])

                    # 2b. POSIX repo directory ending in literal CR preserves matching
                    # GIT_WORK_TREE and same-repo alternate GIT_INDEX_FILE.
                    cr_repo = root / "repo\r"
                    self._init_base_repo(cr_repo)
                    cr_alt_index = root / "cr-alt-index"
                    (cr_repo / "src/nvidia/src/cr_bad.rs").write_text(
                        "pub fn cr_bad(p: *const u32) -> u32 {\n"
                        "    unsafe { *p }\n"
                        "}\n",
                        encoding="utf-8",
                    )
                    cr_env = dict(os.environ, GIT_INDEX_FILE=str(cr_alt_index))
                    subprocess.run(["git", "read-tree", "HEAD"], cwd=cr_repo, env=cr_env, check=True)
                    subprocess.run(["git", "add", "src/nvidia/src/cr_bad.rs"], cwd=cr_repo, env=cr_env, check=True)
                    rc, findings = run_staged(
                        cr_repo,
                        {
                            "GIT_WORK_TREE": str(cr_repo),
                            "GIT_INDEX_FILE": str(cr_alt_index),
                        },
                    )
                    self.assertEqual(rc, 1)
                    self.assertEqual(findings, [("src/nvidia/src/cr_bad.rs", 2, "missing_safety_comment")])

                # 3. Fail closed when --repo-root is not a git repo and GIT_INDEX_FILE is set.
                non_git_dir = root / "not-a-repo"
                non_git_dir.mkdir()
                err_buf = io.StringIO()
                with mock.patch("sys.stderr", err_buf):
                    rc, findings = run_staged(
                        non_git_dir,
                        {"GIT_INDEX_FILE": str(main_repo / ".git/index")},
                    )
                self.assertEqual(rc, 2)
                self.assertEqual(findings, [])
                self.assertIn("git rev-parse --git-dir failed", err_buf.getvalue())

                # 4. Fail closed when external GIT_INDEX_FILE has no repo-location
                # vars and caller cwd is outside any git repository.
                ext_index = root / "ambiguous-ext-index"
                ext_env = dict(os.environ, GIT_INDEX_FILE=str(ext_index))
                subprocess.run(["git", "read-tree", "HEAD"], cwd=main_repo, env=ext_env, check=True)
                subprocess.run(
                    ["git", "add", "src/nvidia/src/main_bad.rs"],
                    cwd=main_repo,
                    env=ext_env,
                    check=True,
                )
                os.chdir(non_git_dir)
                err_buf = io.StringIO()
                with mock.patch("sys.stderr", err_buf):
                    rc, findings = run_staged(
                        main_repo,
                        {"GIT_INDEX_FILE": str(ext_index)},
                    )
                self.assertEqual(rc, 2)
                self.assertEqual(findings, [])
                self.assertIn("git rev-parse --git-dir failed", err_buf.getvalue())
            finally:
                os.chdir(prev_cwd)

    def test_diff_base_scans_explicit_untracked_production_file(self):
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
            src_dir = repo / "src/nvidia/src"
            src_dir.mkdir(parents=True)

            legacy = src_dir / "legacy.rs"
            legacy.write_text(
                "pub fn legacy(p: *const u32) -> u32 {\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "src/nvidia/src/legacy.rs"], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "base"], cwd=repo, check=True)

            (src_dir / "untracked_bad.rs").write_text(
                "pub fn bad(p: *const u32) -> u32 {\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            (src_dir / "untracked_clean.rs").write_text(
                "pub fn clean() -> u32 {\n"
                "    1\n"
                "}\n",
                encoding="utf-8",
            )

            cases = [
                (["src/nvidia/src/untracked_bad.rs"], 1, [("src/nvidia/src/untracked_bad.rs", 2, "missing_safety_comment")]),
                (["src/nvidia/src/untracked_clean.rs"], 0, []),
                (["src/nvidia/src/legacy.rs"], 0, []),
                (
                    ["src/nvidia/src/legacy.rs", "src/nvidia/src/untracked_bad.rs"],
                    1,
                    [("src/nvidia/src/untracked_bad.rs", 2, "missing_safety_comment")],
                ),
            ]
            for paths, expected_rc, expected_findings in cases:
                buf = io.StringIO()
                with mock.patch("sys.stdout", buf):
                    rc = hygiene.main(["--repo-root", str(repo), "--diff-base", "HEAD", "--json", *paths])
                self.assertEqual(rc, expected_rc)
                self.assertEqual(
                    [(item["path"], item["line"], item["check"]) for item in json.loads(buf.getvalue())],
                    expected_findings,
                )

    def test_diff_base_symlink_to_regular_conversion_and_unchanged_symlink(self):
        def run_cli(repo: Path, args: list[str]) -> tuple[int, list[tuple[str, int, str]]]:
            buf = io.StringIO()
            with mock.patch("sys.stdout", buf):
                rc = hygiene.main(["--repo-root", str(repo), "--json", *args])
            return rc, [(item["path"], item["line"], item["check"]) for item in json.loads(buf.getvalue())]

        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
            src_dir = repo / "src/nvidia/src"
            src_dir.mkdir(parents=True)

            legacy = src_dir / "legacy.rs"
            legacy.write_text(
                "pub fn legacy(p: *const u32) -> u32 {\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            regular_to_link = src_dir / "regular_to_link.rs"
            regular_to_link.write_text("pub fn r() {}\n", encoding="utf-8")
            (src_dir / "kept_link.rs").symlink_to("legacy.rs")
            retargeted_link = src_dir / "retargeted_link.rs"
            retargeted_link.symlink_to("regular_to_link.rs")
            converted = src_dir / "converted.rs"
            converted.symlink_to("legacy.rs")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "base"], cwd=repo, check=True)

            # 1. Unchanged tracked symlink resolving to tracked legacy.rs remains excluded.
            self.assertEqual(run_cli(repo, ["--diff-base", "HEAD", "src/nvidia/src/kept_link.rs"]), (0, []))

            # 2. Unstaged symlink -> regular conversion is flagged in --diff-base both with and without explicit paths.
            converted.unlink()
            converted.write_text(
                "pub fn converted(p: *const u32) -> u32 {\n"
                "    unsafe { *p }\n"
                "}\n",
                encoding="utf-8",
            )
            expected_converted = [("src/nvidia/src/converted.rs", 2, "missing_safety_comment")]
            self.assertEqual(run_cli(repo, ["--diff-base", "HEAD"]), (1, expected_converted))
            self.assertEqual(run_cli(repo, ["--diff-base", "HEAD", "src/nvidia/src/converted.rs"]), (1, expected_converted))

            # 3. Regular -> symlink and modified symlink target stay excluded in --diff-base and --staged.
            regular_to_link.unlink()
            regular_to_link.symlink_to("legacy.rs")
            retargeted_link.unlink()
            retargeted_link.symlink_to("legacy.rs")
            self.assertEqual(run_cli(repo, ["--diff-base", "HEAD"]), (1, expected_converted))
            self.assertEqual(
                run_cli(repo, ["--diff-base", "HEAD", "src/nvidia/src/regular_to_link.rs", "src/nvidia/src/retargeted_link.rs"]),
                (0, []),
            )

            # 4. Staged conversion is flagged in --staged with and without explicit paths,
            #    and reads from the index even after the worktree file becomes clean.
            subprocess.run(["git", "add", "src/nvidia/src/converted.rs", "src/nvidia/src/regular_to_link.rs", "src/nvidia/src/retargeted_link.rs"], cwd=repo, check=True)
            converted.write_text("pub fn clean() -> u32 { 0 }\n", encoding="utf-8")
            self.assertEqual(run_cli(repo, ["--staged"]), (1, expected_converted))
            self.assertEqual(
                run_cli(repo, ["--staged", "src/nvidia/src/kept_link.rs", "src/nvidia/src/converted.rs"]),
                (1, expected_converted),
            )
            self.assertEqual(
                run_cli(repo, ["--staged", "src/nvidia/src/regular_to_link.rs", "src/nvidia/src/retargeted_link.rs"]),
                (0, []),
            )

            # 5. Staged `git rm` of a base symlink followed by recreating it as an
            #    untracked regular file is still scanned in explicit --diff-base mode.
            subprocess.run(["git", "rm", "-q", "-f", "src/nvidia/src/converted.rs"], cwd=repo, check=True)
            converted.write_text("fn f() { unsafe {} }\n", encoding="utf-8")
            self.assertEqual(
                run_cli(repo, ["--diff-base", "HEAD", "src/nvidia/src/converted.rs"]),
                (1, [("src/nvidia/src/converted.rs", 1, "missing_safety_comment")]),
            )

            # 6. Staged `git rm` of a base regular file recreated unchanged stays clean,
            #    while recreating it with a new undocumented unsafe flags only the new line.
            orig_legacy = legacy.read_text(encoding="utf-8")
            subprocess.run(["git", "rm", "-q", "-f", "src/nvidia/src/legacy.rs"], cwd=repo, check=True)
            legacy.write_text(orig_legacy, encoding="utf-8")
            self.assertEqual(run_cli(repo, ["--diff-base", "HEAD", "src/nvidia/src/legacy.rs"]), (0, []))
            legacy.write_text(orig_legacy + "fn extra() { unsafe {} }\n", encoding="utf-8")
            self.assertEqual(
                run_cli(repo, ["--diff-base", "HEAD", "src/nvidia/src/legacy.rs"]),
                (1, [("src/nvidia/src/legacy.rs", 4, "missing_safety_comment")]),
            )

    def test_raw_identifier_r_unsafe_not_flagged(self):
        safe_src = (
            "struct r#unsafe { value: u32 }\n"
            "fn f() { let _ = r#unsafe { value: 1 }; }\n"
            "fn g(p: *const u8) -> u8 {\n"
            "    // SAFETY: valid ptr\n"
            "    let r#unsafe = unsafe { *p };\n"
            "    r#unsafe\n"
            "}\n"
        )
        self.assertEqual(hygiene.scan_source("src/nvidia/src/a.rs", safe_src, rule="safety"), [])

        bad_src = (
            "fn h(p: *const u8) -> u8 {\n"
            "    let r#unsafe = unsafe { *p };\n"
            "    r#unsafe\n"
            "}\n"
        )
        findings = hygiene.scan_source("src/nvidia/src/a.rs", bad_src, rule="safety")
        self.assertEqual([(f.line, f.check) for f in findings], [(2, "missing_safety_comment")])

    def test_posix_backslash_filename_outside_production_roots_ignored(self):
        if os.name != "posix":
            self.skipTest("literal backslashes in filenames require POSIX")
        fake_name = r"src\nvidia\src\fake.rs"
        self.assertFalse(hygiene.is_production_rust_path(fake_name))
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
            (repo / "README.md").write_text("base\n", encoding="utf-8")
            subprocess.run(["git", "add", "README.md"], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "base"], cwd=repo, check=True)
            (repo / fake_name).write_text("pub fn bad() { unsafe {} }\n", encoding="utf-8")
            for args in (
                ["--repo-root", str(repo), "--json", fake_name],
                ["--repo-root", str(repo), "--diff-base", "HEAD", "--json", fake_name],
            ):
                buf = io.StringIO()
                with mock.patch("sys.stdout", buf):
                    rc = hygiene.main(args)
                self.assertEqual(rc, 0)
                self.assertEqual(json.loads(buf.getvalue()), [])

    def test_cfg_test_control_flow_braced_patterns_and_condition_blocks(self):
        cases = [
            ("#[cfg(test)]\nif let Flag { enabled: true } = flag {\n    a.fill(0);\n}\na.fill(1);\n", 6),
            ("#[cfg(test)]\nwhile let Flag { enabled: true } = get() {\n    a.fill(0);\n}\na.fill(1);\n", 6),
            ("#[cfg(test)]\nfor Flag { enabled, .. } in items {\n    a.fill(0);\n}\na.fill(1);\n", 6),
            ("#[cfg(test)]\nif cond && let Flag { enabled: true } = flag {\n    a.fill(0);\n}\na.fill(1);\n", 6),
            ("#[cfg(test)]\nif let A { x } | B { x } = v {\n    a.fill(0);\n}\na.fill(1);\n", 6),
            ("#[cfg(test)]\nif { check() } {\n    a.fill(0);\n}\n{\n    a.fill(1);\n}\n", 7),
            ("#[cfg(test)]\nif true {\n    a.fill(0);\n}\n{\n    a.fill(1);\n}\n", 7),
            ("#[cfg(test)]\nfor x in 0.. {\n    a.fill(0);\n}\na.fill(1);\n", 6),
            ("#[cfg(test)]\nif x == 1 {\n    a.fill(0);\n}\na.fill(1);\n", 6),
            ("#[cfg(test)]\nif r#let {\n    a.fill(0);\n}\na.fill(1);\n", 6),
            ("#[cfg(test)]\nmatch None::<u8> { Some(_) => {}, None => {} }\na.fill(1);\n", 4),
            ("#[cfg(test)]\nmatch None::<Option<u8>> { Some(_) => {}, None => {} }\na.fill(1);\n", 4),
            ("#[cfg(test)]\nif x > { 1 } {\n    a.fill(0);\n}\na.fill(1);\n", 6),
            ("#[cfg(test)]\nif a < b && c > { 1 } {\n    a.fill(0);\n}\na.fill(1);\n", 6),
            ("#[cfg(test)]\nif foo::<{ 1 + 1 }>() {\n    a.fill(0);\n}\na.fill(1);\n", 6),
            ("#[cfg(test)]\nif let None::<u8>=x && let true = enabled {}\na.fill(1);\n", 4),
            ("#[cfg(test)]\nif let None::<Option<u8>>=x && let true = enabled {}\na.fill(1);\n", 4),
            ("#[cfg(test)]\nif x >= y {\n    a.fill(0);\n}\na.fill(1);\n", 6),
        ]
        for idx, (body, expected_line) in enumerate(cases):
            with self.subTest(case=idx):
                src = "fn f(a: &mut [u8]) {\n" + body + "}\n"
                findings = hygiene.scan_source("src/nvidia/src/a.rs", src, rule="banned")
                self.assertEqual([(f.line, f.check) for f in findings], [(expected_line, "fill")])

        safety_cases = [
            (
                "fn f(p: *const u8) {\n"
                "#[cfg(test)]\n"
                "match None::<u8> { Some(_) => {}, None => {} }\n"
                "unsafe { *p }\n"
                "}\n",
                [(4, "missing_safety_comment")],
            ),
            (
                "fn f(x: Option<u8>, enabled: bool, p: *const u8) {\n"
                "#[cfg(test)]\n"
                "if let None::<u8>=x && let true = enabled {}\n"
                "unsafe { let _ = *p; }\n"
                "}\n",
                [(4, "missing_safety_comment")],
            ),
        ]
        for idx, (safety_src, expected) in enumerate(safety_cases):
            with self.subTest(safety_case=idx):
                safety_findings = hygiene.scan_source("src/nvidia/src/a.rs", safety_src, rule="safety")
                self.assertEqual([(f.line, f.check) for f in safety_findings], expected)

    def test_diff_change_from_sources_scales_on_large_file(self):
        lines = [f"let x_{i % 7} = {i % 13};\n" for i in range(4000)]
        old_src = "".join(lines)
        new_src = old_src + "pub fn extra() { unsafe {} }\n"
        t0 = time.monotonic()
        change = hygiene._diff_change_from_sources("src/nvidia/src/big.rs", old_src, new_src)
        elapsed = time.monotonic() - t0
        self.assertEqual(change.old_path, "src/nvidia/src/big.rs")
        self.assertEqual(change.added_lines, {4001})
        self.assertLess(elapsed, 3.0)

    def test_cfg_test_generic_param_and_delimiter_boundaries(self):
        safety_cases = [
            ("fn f<#[cfg(test)] T>(p: *const u8) -> u8 { unsafe { *p } }\n", [(1, "missing_safety_comment")]),
            (
                "fn f<#[cfg(test)] T: Trait<U>>(p: *const u8) -> u8 { unsafe { *p } }\n",
                [(1, "missing_safety_comment")],
            ),
            (
                "fn f<#[cfg(test)] const N: usize = { 1 + 1 }>(p: *const u8) -> u8 { unsafe { *p } }\n",
                [(1, "missing_safety_comment")],
            ),
            (
                "impl<#[cfg(test)] T> S<T> { fn g(p: *const u8) -> u8 { unsafe { *p } } }\n",
                [(1, "missing_safety_comment")],
            ),
            (
                "fn f(#[cfg(test)] x: u8, p: *const u8) -> u8 { unsafe { *p } }\n",
                [(1, "missing_safety_comment")],
            ),
            ("fn f(#[cfg(test)] x: u8) { unsafe { *p } }\n", [(1, "missing_safety_comment")]),
            (
                "fn f(p: *const u8) { match [#[cfg(test)] 1] { _ => unsafe { *p } } }\n",
                [(1, "missing_safety_comment")],
            ),
        ]
        for idx, (src, expected) in enumerate(safety_cases):
            with self.subTest(safety_case=idx):
                findings = hygiene.scan_source("src/nvidia/src/a.rs", src, rule="safety")
                self.assertEqual([(f.line, f.check) for f in findings], expected)

        neg_src = (
            "fn f(a: &mut [u8], x: u32, y: u32) {\n"
            "    #[cfg(test)] let _ok = x > y && { a.fill(0); true };\n"
            "}\n"
        )
        self.assertEqual(hygiene.scan_source("src/nvidia/src/a.rs", neg_src, rule="banned"), [])

        fn_ptr_cases = [
            (
                "struct S(\n"
                "    #[cfg(test)] fn(),\n"
                "    [u8; u32::from_le_bytes([1, 0, 0, 0]) as usize],\n"
                ");\n",
                [(3, "from_le_bytes")],
            ),
            (
                "struct S(\n"
                '    #[cfg(test)] unsafe extern "C" fn(),\n'
                "    [u8; u32::from_le_bytes([1, 0, 0, 0]) as usize],\n"
                ");\n",
                [(3, "from_le_bytes")],
            ),
            (
                "struct S(\n"
                "    #[cfg(test)] for<'a> fn(&'a u8),\n"
                "    [u8; u32::from_le_bytes([1, 0, 0, 0]) as usize],\n"
                ");\n",
                [(3, "from_le_bytes")],
            ),
            (
                "struct S(\n"
                "    #[cfg(test)] for<> fn(),\n"
                "    [u8; u32::from_le_bytes([1, 0, 0, 0]) as usize],\n"
                ");\n",
                [(3, "from_le_bytes")],
            ),
            (
                "struct S(\n"
                "    #[cfg(test)] for<#[cfg(test)] 'a> fn(&'a u8),\n"
                "    [u8; u32::from_le_bytes([1, 0, 0, 0]) as usize],\n"
                ");\n",
                [(3, "from_le_bytes")],
            ),
            (
                "struct S(\n"
                "    for<#[cfg(test)] 'a> fn(&'a u8),\n"
                "    [u8; u32::from_le_bytes([1, 0, 0, 0]) as usize],\n"
                ");\n",
                [(3, "from_le_bytes")],
            ),
        ]
        for idx, (src, expected) in enumerate(fn_ptr_cases):
            with self.subTest(fn_ptr_case=idx):
                findings = hygiene.scan_source("src/nvidia/src/a.rs", src, rule="banned")
                self.assertEqual([(f.line, f.check) for f in findings], expected)

        extern_fn_src = (
            "#[cfg(test)]\n"
            'unsafe extern "C" fn helper(a: &mut [u8]) { a.fill(0); }\n'
        )
        self.assertEqual(hygiene.scan_source("src/nvidia/src/a.rs", extern_fn_src, rule="banned"), [])

    def test_cfg_test_generic_scope_tracking_scales_linearly(self):
        top_level_src = (
            "".join(f"#[cfg(test)] fn t{i}() {{}}\n" for i in range(1000))
            + "pub fn prod(p: *const u8) -> u8 { unsafe { *p } }\n"
        )
        generic_params = ", ".join(f"#[cfg(test)] T{i}" for i in range(400))
        generic_src = f"pub fn f<{generic_params}>(p: *const u8) -> u8 {{ unsafe {{ *p }} }}\n"

        t0 = time.monotonic()
        top_findings = hygiene.scan_source("src/nvidia/src/a.rs", top_level_src, rule="safety")
        gen_findings = hygiene.scan_source("src/nvidia/src/a.rs", generic_src, rule="safety")
        elapsed = time.monotonic() - t0

        self.assertEqual([(f.line, f.check) for f in top_findings], [(1001, "missing_safety_comment")])
        self.assertEqual([(f.line, f.check) for f in gen_findings], [(1, "missing_safety_comment")])
        self.assertLess(elapsed, 1.5)

    def test_rhs_str_eq_ignores_method_calls_and_indexing(self):
        neg_src = (
            "pub fn f(n: usize, b: u8, x: u32, addr: usize, ptr: *const str) {\n"
            '    let _ = n == "abc".len();\n'
            '    let _ = n == ("abc").len();\n'
            '    let _ = n == ("abc".len());\n'
            '    let _ = b == b"abc"[0];\n'
            '    let _ = b == (b"abc")[0];\n'
            '    let _ = n == r#"abc"#.len();\n'
            '    let _ = n == "abc"\n'
            "        .len();\n"
            '    let _ = x == ("abc", 1).1;\n'
            '    let _ = addr == "abc" as *const str as *const u8 as usize;\n'
            '    let _ = ptr == "abc" as *const str;\n'
            '    let _ = addr == ("abc") as *const str as *const u8 as usize;\n'
            '    let _ = addr == "abc" as *const str as *const u8 as usize & 0xff;\n'
            '    let _ = n == ("abc" as &str).len();\n'
            '    let _ = b == (b"abc" as &[u8])[0];\n'
            '    let _ = addr == ("abc" as *const str as *const u8 as usize);\n'
            '    let _ = addr == (("abc" as *const str) as *const u8) as usize;\n'
            "}\n"
        )
        self.assertEqual(hygiene.scan_source("src/nvidia/src/a.rs", neg_src, rule="banned"), [])

        pos_src = (
            "pub fn f(s: &str, bs: &[u8]) {\n"
            '    let _ = (s == "abc").then_some(1);\n'
            '    let _ = (s == ("abc")).then_some(1);\n'
            '    let _ = s == "abc";\n'
            '    let _ = s != ("abc");\n'
            '    let _ = s == "abc"..false;\n'
            '    let _ = s == "abc"..=false;\n'
            '    let _ = s == ("abc")..false;\n'
            '    let _ = s == "abc" as &str;\n'
            '    let _ = s == "abc" as &\'static str;\n'
            '    let _ = bs == b"abc" as &[u8];\n'
            '    let _ = (s == "abc" as &str) as u8;\n'
            '    let _ = (s == ("abc" as &str)) as u8;\n'
            '    let _ = s == ("abc" as &str);\n'
            '    let _ = bs == (b"abc" as &[u8]);\n'
            '    let _ = s == (("abc" as &str) as &\'static str);\n'
            "}\n"
        )
        findings = hygiene.scan_source("src/nvidia/src/a.rs", pos_src, rule="banned")
        self.assertEqual(
            [(f.line, f.check) for f in findings],
            [(ln, "str_eq") for ln in range(2, 17)],
        )

        # Control-flow body braces must not extend the cast span (diff-mode baseline).
        for idx, (old_src, new_src, body_line) in enumerate([
            (
                'fn f(s: &str) {\n    if s == "abc" as &str {\n        let _ = 1;\n    }\n}\n',
                'fn f(s: &str) {\n    if s == "abc" as &str {\n        let _ = 2;\n    }\n}\n',
                3,
            ),
            (
                'fn f(s: &str) {\n    if s == "abc" as &str\n    {\n        let _ = 1;\n    }\n}\n',
                'fn f(s: &str) {\n    if s == "abc" as &str\n    {\n        let _ = 2;\n    }\n}\n',
                4,
            ),
            (
                'fn f(bs: &[u8; 3]) {\n    if bs == b"abc" as &[u8; { 1 + 2 }] {\n        let _ = 1;\n    }\n}\n',
                'fn f(bs: &[u8; 3]) {\n    if bs == b"abc" as &[u8; { 1 + 2 }] {\n        let _ = 2;\n    }\n}\n',
                3,
            ),
        ]):
            with self.subTest(body_case=idx):
                self.assertEqual(
                    [(f.line, f.check) for f in hygiene.scan_source("src/nvidia/src/a.rs", new_src, rule="banned")],
                    [(2, "str_eq")],
                )
                self.assertEqual(
                    hygiene.scan_source("src/nvidia/src/a.rs", new_src, rule="banned", only_lines={body_line}),
                    [],
                )
                change = hygiene._diff_change_from_sources("src/nvidia/src/a.rs", old_src, new_src)
                self.assertEqual(
                    hygiene._scan_diff_entry("src/nvidia/src/a.rs", new_src, old_src, change, "banned"),
                    [],
                )

    def test_multiline_block_safety_preceded_by_code_rejected(self):
        bad_cases = [
            (
                "pub fn f(p: *const u8) -> u8 {\n"
                "    let x = 1; /* SAFETY: unrelated\n"
                "     */\n"
                "    unsafe { *p }\n"
                "}\n",
                [(4, "missing_safety_comment")],
            ),
            (
                "pub fn f(p: *const u8) -> u8 {\n"
                "    // SAFETY: stale\n"
                "    let x = 1; /* note\n"
                "     */\n"
                "    unsafe { *p }\n"
                "}\n",
                [(5, "missing_safety_comment")],
            ),
        ]
        for idx, (src, expected) in enumerate(bad_cases):
            with self.subTest(bad_case=idx):
                findings = hygiene.scan_source("src/nvidia/src/a.rs", src, rule="safety")
                self.assertEqual([(f.line, f.check) for f in findings], expected)

        ok_src = (
            "pub fn f(p: *const u8) -> u8 {\n"
            "    /* SAFETY:\n"
            "     * valid pointer\n"
            "     */\n"
            "    unsafe { *p }\n"
            "}\n"
        )
        self.assertEqual(hygiene.scan_source("src/nvidia/src/a.rs", ok_src, rule="safety"), [])

    def test_compound_cfg_test_predicates(self):
        # Compound test-only attributes must be masked just like #[cfg(test)].
        skipped_cases = [
            '#[cfg(all(test, not(nv_rs_edu_guest)))]\nfn t(a: &mut [u8]) { a.fill(0); }\n',
            '#[cfg(all(not(nv_rs_edu_guest), feature = "host", test))]\nfn t(a: &mut [u8]) { a.fill(0); }\n',
            '#[cfg(all(test, feature = "a,b",))]\nfn t(a: &mut [u8]) { a.fill(0); }\n',
            '#[cfg(any(all(test, feature = "a"), all(test, feature = "b")))]\nfn t(a: &mut [u8]) { a.fill(0); }\n',
            'mod t {\n    #![cfg(all(test, not(nv_rs_edu_guest)))]\n    fn h(a: &mut [u8]) { a.fill(0); }\n}\n',
            '#[cfg(all(test, feature = r#"host"#))]\nfn t(a: &mut [u8]) { a.fill(0); }\n',
            '#[cfg(all(test, r#custom_cfg))]\nfn t(a: &mut [u8]) { a.fill(0); }\n',
            '#[cfg(all(test, a\u00b7b))]\nfn t(a: &mut [u8]) { a.fill(0); }\n',
            '#[cfg(test,)]\nfn t(a: &mut [u8]) { a.fill(0); }\n',
            '#[cfg(all(test, feature = "host",),)]\nfn t(a: &mut [u8]) { a.fill(0); }\n',
            'mod t {\n    #![cfg(test,)]\n    fn h(a: &mut [u8]) { a.fill(0); }\n}\n',
            '#[cfg(\n    all(\n        test,\n        not(nv_rs_edu_guest),\n    )\n)]\nfn t(a: &mut [u8]) { a.fill(0); }\n',
        ]
        for idx, src in enumerate(skipped_cases):
            with self.subTest(skipped_case=idx):
                self.assertEqual(hygiene.scan_source("src/nvidia/kernel/a.rs", src, rule="banned"), [])

        # Predicates that can compile outside #[cfg(test)] (or malformed ones) must still be checked.
        checked_cases = [
            ('#[cfg(any(test, feature = "host"))]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(not(test))]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(all(not(test), feature = "host"))]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(all())]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(any())]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(test,,)]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(,test)]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(test, feature = "host")]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(all(test,,feature = "host"))]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(all(test, any(test,,feature = "host")))]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(all(any(test,,feature = "host"), test))]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(all(test, not()))]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(all(test, not(a, b)))]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(all(test, =))]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(all(test, "x"))]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(all(test, feature =))]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(all(test, feature = bar))]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(all(te st, feature = "host"))]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(all(test, feature name = "host"))]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(al l(test, feature = "host"))]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg(all(test, r# foo))]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
            ('#[cfg_attr(all(test, feature = "host"), allow(dead_code))]\nfn f(a: &mut [u8]) { a.fill(0); }\n', 2),
        ]
        deep_cfg = "all(" * 200 + "test" + ")" * 200
        checked_cases.append((f"#[cfg({deep_cfg})]\nfn f(a: &mut [u8]) {{ a.fill(0); }}\n", 2))
        for idx, (src, line) in enumerate(checked_cases):
            with self.subTest(checked_case=idx):
                findings = hygiene.scan_source("src/nvidia/kernel/a.rs", src, rule="banned")
                self.assertEqual([(f.line, f.check) for f in findings], [(line, "fill")])

        # Diff mode must flag weakening #[cfg(all(test, not(nv_rs_edu_guest)))] to production.
        old_src = (
            "#[cfg(all(test, not(nv_rs_edu_guest)))]\n"
            "fn helper(a: &mut [u8]) {\n"
            "    a.fill(0);\n"
            "}\n"
        )
        new_src = (
            "#[cfg(not(nv_rs_edu_guest))]\n"
            "fn helper(a: &mut [u8]) {\n"
            "    a.fill(0);\n"
            "}\n"
        )
        change = hygiene._diff_change_from_sources("src/nvidia/kernel/a.rs", old_src, new_src)
        findings = hygiene._scan_diff_entry("src/nvidia/kernel/a.rs", new_src, old_src, change, "banned")
        self.assertEqual([(f.line, f.check) for f in findings], [(3, "fill")])


if __name__ == "__main__":
    unittest.main()
