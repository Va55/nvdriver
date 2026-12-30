#!/usr/bin/env python3
"""Fixture tests for tools/check_silent_errors.py.

Each fixture marks the lines that must be reported with an `expect Rn` comment;
every other line must stay quiet.
"""
import importlib.util
import json
import pathlib
import re
import subprocess
import sys
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parents[1]
TOOL = ROOT / "tools" / "check_silent_errors.py"
FIXTURES = HERE / "fixtures"

spec = importlib.util.spec_from_file_location("check_silent_errors", TOOL)
cse = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cse)


def expected(path):
    return sorted((i, m.group(1)) for i, line in enumerate(path.read_text().split("\n"), 1)
                  for m in re.finditer(r"expect (R\d)", line))


def found(path):
    return sorted((line, rule) for _, line, rule, _, _ in cse.scan([str(path)]))


def run(*args):
    return subprocess.run([sys.executable, str(TOOL), *args], capture_output=True, text=True, check=False, timeout=60)


class FixtureTests(unittest.TestCase):
    def check(self, name, nonempty):
        path = FIXTURES / name
        want = expected(path)
        self.assertEqual(bool(want), nonempty, f"{name}: fixture markers")
        self.assertEqual(found(path), want)

    def test_r1_pass(self):
        self.check("r1_pass.c", False)

    def test_r1_fail(self):
        self.check("r1_fail.c", True)

    def test_r1_timeout_after_long_comment(self):
        comment = "/* " + "explanation " * 8 + "*/"
        for prefix, suffix in (("return", ";"), ("ret =", ";"), ("if (ret ==", ") return 0;")):
            with self.subTest(prefix=prefix):
                source = f"int f(int ret) {{ {prefix} {comment}\n(-ETIMEDOUT){suffix} }}"
                expected = [] if prefix.startswith("if") else [(2, "R1")]
                self.assertEqual([(line, rule) for line, rule, _ in cse.scan_c(source)], expected)

    def test_r2_pass(self):
        self.check("r2_pass.c", False)

    def test_r2_fail(self):
        self.check("r2_fail.c", True)

    def test_r3_pass(self):
        self.check("r3_pass.c", False)

    def test_r3_fail_reports_wrapper_once(self):
        self.check("r3_fail.c", True)

    def test_silent_ok(self):
        self.check("silent_ok.c", True)


class CliTests(unittest.TestCase):
    def test_exit_codes(self):
        self.assertEqual(run(str(FIXTURES / "r1_pass.c")).returncode, 0)
        r = run(str(FIXTURES / "r2_fail.c"))
        self.assertEqual(r.returncode, 1)
        self.assertRegex(r.stdout, r"r2_fail\.c:3: R2 ")
        self.assertIn("R1=0, R2=6, R3=0; 6 fatal", r.stdout)

    def test_complementary_split_headers_parse(self):
        self.assertEqual(run(str(FIXTURES / "r1_pass.c")).returncode, 0)

    def test_unbalanced_is_parse_error(self):
        with tempfile.TemporaryDirectory() as d:
            bad = pathlib.Path(d) / "bad.c"
            bad.write_text("static void f(void)\n{\n")
            self.assertEqual(run(str(bad)).returncode, 2)
            warned = run("--warn-only", str(bad))
            self.assertEqual(warned.returncode, 0)
            self.assertIn("not checked", warned.stderr)

    def test_too_deep_nesting_is_parse_error(self):
        with tempfile.TemporaryDirectory() as d:
            deep = pathlib.Path(d) / "deep.c"
            deep.write_text("".join(f"#if defined(M{i})\n" for i in range(24)) + "#else\n#endif\n" * 24)
            r = run(str(deep))
            self.assertEqual(r.returncode, 2, r.stdout)
            self.assertIn("#if nesting needs", r.stderr)

    def test_one_macro_at_two_depths_parses(self):
        with tempfile.TemporaryDirectory() as d:
            src = pathlib.Path(d) / "two_depths.c"
            src.write_text("#if 1\n#if defined(X)\nint f(void) {\n#else\nint f(void);\n#endif\n#endif\n"
                           "#if defined(X)\n\treturn -ETIMEDOUT; /* expect R1 */\n}\n#else\n#endif\n")
            self.assertEqual(found(src), expected(src))

    def check_source(self, text):
        with tempfile.TemporaryDirectory() as d:
            src = pathlib.Path(d) / "guards.c"
            src.write_text(text)
            self.assertTrue(expected(src))
            self.assertEqual(found(src), expected(src))

    def test_groups_with_different_elifs_are_independent(self):
        self.check_source("int f(void)\n{\n#if defined(A)\n\t;\n#elif defined(B)\n\tpr_warn(\"reported\");\n#else\n\t;\n"
                          "#endif\n#if defined(A)\n\t;\n#elif defined(C)\n\treturn -ETIMEDOUT; /* expect R1 */\n#else\n"
                          "\t;\n#endif\n\treturn 0;\n}\n")

    def test_three_guards_meet_in_every_combination(self):
        self.check_source("int f(void)\n{\n#if defined(A)\n\treturn -ETIMEDOUT; /* expect R1 */\n#else\n\t;\n#endif\n"
                          "#if defined(B)\n\tpr_warn(\"b\");\n#else\n\t;\n#endif\n#if defined(C)\n"
                          "\tpr_warn(\"c\");\n#else\n\t;\n#endif\n\treturn 0;\n}\n")

    def test_a_line_only_an_unbalanced_variant_keeps_is_parse_error(self):
        with tempfile.TemporaryDirectory() as d:
            bad = pathlib.Path(d) / "bad.c"
            bad.write_text("#if defined(A)\nint f(void);\n#else\nint f(void) {\n#endif\n")
            r = run(str(bad))
            self.assertEqual(r.returncode, 2, r.stdout)
            self.assertIn("unclosed", r.stderr)

    def test_warn_only_reports_and_exits_0(self):
        r = run("--warn-only", str(FIXTURES / "r2_fail.c"))
        self.assertEqual(r.returncode, 0)
        self.assertIn("; 6 fatal", r.stdout)

    def test_baseline_is_a_multiset(self):
        with tempfile.TemporaryDirectory() as d:
            base = pathlib.Path(d) / "base.json"
            src = pathlib.Path(d) / "dup.c"
            src.write_text("void f(void)\n{\n\t(void)kms_rm_alloc(1);\n\t(void)kms_rm_alloc(1);\n}\n")
            self.assertEqual(run("--write-baseline", str(base), str(src)).returncode, 0)
            entries = json.loads(base.read_text())
            self.assertEqual(len(entries), 2)
            self.assertEqual(entries[0]["text"], "(void)kms_rm_alloc(1);")
            self.assertEqual(run("--baseline", str(base), str(src)).returncode, 0)
            src.write_text(src.read_text().replace("}\n", "\t(void)kms_rm_alloc(1);\n}\n"))
            r = run("--baseline", str(base), str(src))
            self.assertEqual(r.returncode, 1)
            self.assertIn("2 baselined", r.stdout)


if __name__ == "__main__":
    unittest.main()
