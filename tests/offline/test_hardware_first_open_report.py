import ast
from contextlib import redirect_stdout
from io import StringIO
import json
from pathlib import Path
import re
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch


class FirstOpenReportTests(unittest.TestCase):
    def test_dmesg_timeout_preserves_earlier_failure_in_saved_report(self):
        # Skip the hardware setup and run only the final dmesg and report path.
        source = Path(__file__).resolve().parents[2] / "tools/run_hardware_first_open.py"
        text = source.read_text()
        tree = ast.parse(text)
        probe = next(node for node in tree.body
                     if isinstance(node, ast.FunctionDef) and node.name == "kernel_log")
        # Python 3.10 unparses the tuple target with parentheses.
        assignment = ast.parse("dmesg_status, dmesg_error, lines = kernel_log()").body[0]
        matches = []
        for i, node in enumerate(tree.body):
            statement = node.body[0] if isinstance(node, ast.Try) else node
            if isinstance(statement, ast.Assign) and ast.dump(statement) == ast.dump(assignment):
                matches.append(i)
        self.assertEqual(len(matches), 1, "expected one final kernel_log() assignment")
        finish = matches[0]
        code = compile(ast.Module(body=[probe, *tree.body[finish:]], type_ignores=[]), str(source), "exec")
        timeout = subprocess.TimeoutExpired(["dmesg"], 30)
        steps = [{"command": ["restore"], "exit_code": 0}]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "reports").mkdir()
            ns = dict(subprocess=subprocess, PROBE_TIMEOUT=30, re=re, json=json,
                      ROOT=root, failure="earlier failure", report={"steps": steps},
                      bdf="0000:01:00.0", arguments=SimpleNamespace(bringup=0, label="fake", bringup_bar1=False),
                      driver=lambda: "nvidia", Path=lambda _: root / "not-loaded")
            with patch.object(subprocess, "run", side_effect=timeout) as run, \
                    redirect_stdout(StringIO()), self.assertRaises(SystemExit):
                exec(code, ns)
            report = json.loads((root / "reports/hardware-first-open-fake.json").read_text())
        self.assertEqual(report["error"], "earlier failure")
        self.assertEqual(report["steps"], steps)
        self.assertIn("timed out", report["kernel_log_error"])
        self.assertEqual(report["kernel_log"], [])
        self.assertEqual(run.call_args.kwargs["timeout"], 30)
