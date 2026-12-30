import ast
from contextlib import redirect_stdout
import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

SOURCE = Path(__file__).resolve().parents[2] / "tools/mock_gv100_diff.py"


class OracleReportTests(unittest.TestCase):
    def test_incomplete_or_invalid_subprocess_report_fails(self):
        tree = ast.parse(SOURCE.read_text())
        function = next(node for node in tree.body if isinstance(node, ast.FunctionDef)
                        and node.name == "check_rm_multistate_subprocess")
        ns = dict(__file__=str(SOURCE), ORACLE_SUBPROCESS_TIMEOUT=300,
                  json=json, subprocess=subprocess, sys=sys, Path=Path)
        exec(compile(ast.Module(body=[function], type_ignores=[]), str(SOURCE), "exec"), ns)
        coverage = {"name": "rm_controls_multistate_unicorn_coverage", "passed": True}
        parity = {"name": "rm_controls_multistate_rust_parity", "passed": True}
        for output in ("", "[", "{}", "[]", json.dumps([coverage]),
                       json.dumps([coverage, coverage]),
                       json.dumps([coverage, {"name": parity["name"]}])):
            with self.subTest(output=output), patch.object(
                    subprocess, "run", return_value=subprocess.CompletedProcess([], 0, output, "")):
                self.assertIs(ns[function.name]()[0]["passed"], False)
        with patch.object(subprocess, "run", return_value=subprocess.CompletedProcess(
                [], 0, json.dumps([coverage, parity]), "")):
            self.assertEqual(ns[function.name](), [coverage, parity])

    def test_timeout_keeps_completed_checks_and_writes_report(self):
        # Run the real report path with synthetic checks: this must not run a stock oracle.
        tree = ast.parse(SOURCE.read_text())
        functions = [node for node in tree.body if isinstance(node, ast.FunctionDef)
                     and node.name in {"main", "check_rm_multistate_subprocess"}]
        main = next(node for node in functions if node.name == "main")
        done = {"name": "completed", "passed": True}
        names = {node.id for node in ast.walk(main) if isinstance(node, ast.Name)
                 and node.id.startswith("check_") and node.id != "check_rm_multistate_subprocess"}
        with tempfile.TemporaryDirectory() as tmp:
            report = Path(tmp) / "report.json"
            ns = dict.fromkeys(names, lambda *_: done)
            ns.update(__file__=str(SOURCE), MockGv100Card=SimpleNamespace(
                from_trace=lambda _: SimpleNamespace(regs={})), TRACE_BAR0=None,
                REPORT_OUT=report, ORACLE_SUBPROCESS_TIMEOUT=300,
                json=json, subprocess=subprocess, sys=sys, Path=Path)
            exec(compile(ast.Module(body=functions, type_ignores=[]), str(SOURCE), "exec"), ns)
            with patch("importlib.import_module", return_value=SimpleNamespace(run_checks=lambda: [])), \
                    patch.object(subprocess, "run", side_effect=subprocess.TimeoutExpired("oracle", 300)), \
                    redirect_stdout(io.StringIO()):
                self.assertEqual(ns["main"](), 1)
            contents = json.loads(report.read_text())
        self.assertIn(done, contents["checks"])
        self.assertFalse(contents["passed"])
        failure = contents["checks"][-1]
        self.assertEqual(failure["name"], "oracle_rm_multistate_subprocess")
        self.assertFalse(failure["passed"])
        self.assertIn("timed out", failure["stderr"])
