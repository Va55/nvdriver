import ast
from contextlib import redirect_stdout
from io import StringIO
import contextlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import ANY, patch


class FirstOpenReportTests(unittest.TestCase):
    def test_dmesg_timeout_preserves_earlier_failure_in_saved_report(self):
        # Skip the hardware setup and run only the final dmesg and report path.
        source = Path(__file__).resolve().parents[2] / "tools/run_hardware_first_open.py"
        text = source.read_text()
        tree = ast.parse(text)
        functions = [node for node in tree.body
                     if isinstance(node, ast.FunctionDef) and node.name in ("kernel_log", "write_report", "fail_report")]
        self.assertEqual(len(functions), 3)
        # Python 3.10 unparses the tuple target with parentheses.
        assignment = ast.parse("dmesg_status, dmesg_error, lines = kernel_log()").body[0]
        matches = []
        for i, node in enumerate(tree.body):
            statement = node.body[0] if isinstance(node, ast.Try) else node
            if isinstance(statement, ast.Assign) and ast.dump(statement) == ast.dump(assignment):
                matches.append(i)
        self.assertEqual(len(matches), 1, "expected one final kernel_log() assignment")
        finish = matches[0]
        code = compile(ast.Module(body=[*functions, *tree.body[finish:]], type_ignores=[]), str(source), "exec")
        timeout = subprocess.TimeoutExpired(["dmesg"], 30)
        steps = [{"command": ["restore"], "exit_code": 0}]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "reports").mkdir()
            ns = dict(subprocess=subprocess, PROBE_TIMEOUT=30, re=re, json=json, os=os, stat=stat, contextlib=contextlib, tempfile=tempfile,
                      ROOT=root, out=root / "reports/hardware-first-open-fake.json", failure="earlier failure", report={"steps": steps},
                      bdf="0000:01:00.0", arguments=SimpleNamespace(bringup=0, label="fake", bringup_bar1=False),
                      driver=lambda: "nvidia", Path=lambda _: root / "not-loaded")
            with patch.object(subprocess, "run", side_effect=timeout) as run, \
                    redirect_stdout(StringIO()), self.assertRaises(SystemExit):
                exec(code, ns)
            report = json.loads((root / "reports/hardware-first-open-fake.json").read_text())
            self.assertEqual(len(list((root / "reports").iterdir())), 1)  # nothing is left beside it
            # Whatever has the name of the new file already is not ours, also a link.
            out, victim = ns["out"], root / "victim"
            victim.write_text("victim")
            (out.parent / ".first-open-taken").symlink_to(victim)
            (out.parent / ".first-open-other").write_text("other")
            before = out.read_text()
            for content, names in (({"new": 1}, ["taken", "other", "free"]), ({"no JSON": object()}, ["taken", "free"])):
                with patch.object(tempfile, "_get_candidate_names", return_value=iter(names)):
                    if "new" in content:
                        ns["write_report"](content)
                        self.assertEqual(json.loads(out.read_text()), content)
                        out.write_text(before)
                    else:
                        self.assertRaises(TypeError, ns["write_report"], content)
                        self.assertEqual(out.read_text(), before)
                self.assertEqual((victim.read_text(), (out.parent / ".first-open-other").read_text()), ("victim", "other"))
                self.assertEqual({path.name for path in out.parent.iterdir()}, {out.name, ".first-open-taken", ".first-open-other"})
            # The owner and the permissions are those of the report from before, or as for any new file.
            self.addCleanup(os.umask, os.umask(0o022))
            for before, umask, mode in ((None, 0o022, 0o644), (None, 0o077, 0o600), (0o600, 0o022, 0o600), (0o664, 0o077, 0o664),
                                        ("link", 0o022, 0o644)):
                with self.subTest(before=before, umask=umask):
                    out.unlink(missing_ok=True)
                    if before == "link":
                        out.symlink_to(victim)
                    elif before is not None:
                        out.touch()
                        out.chmod(before)
                    os.umask(umask)
                    ns["write_report"]({"new": 2})
                    self.assertEqual((stat.S_IFMT(out.lstat().st_mode), out.lstat().st_mode & 0o777), (stat.S_IFREG, mode))
                    self.assertEqual((json.loads(out.read_text()), victim.read_text(), os.umask(umask)), ({"new": 2}, "victim", umask))
            # A group that is not the one from before gets nothing that was only for that one.
            for refused, before, mode in ((None, 0o640, 0o640), (PermissionError(), 0o640, 0o600), (PermissionError(), 0o664, 0o644),
                                          (PermissionError(), 0o604, 0o604), (PermissionError(), 0o600, 0o600)):
                with (self.subTest(refused=refused, before=before), patch.object(os, "fchown", side_effect=refused) as own,
                      patch.object(os, "lstat", return_value=SimpleNamespace(st_mode=stat.S_IFREG | before, st_uid=4321, st_gid=8765))):
                    ns["write_report"]({"new": 3})
                own.assert_called_once_with(ANY, 4321, 8765)
                self.assertEqual((json.loads(out.read_text()), out.stat().st_mode & 0o777), ({"new": 3}, mode))
            ns["out"] = out.with_name(f"hardware-first-open-{'x' * 230}.json")  # 255 bytes, the longest name
            ns["write_report"]({"new": 4})
            self.assertEqual(json.loads(ns["out"].read_text()), {"new": 4})
        self.assertEqual(report["error"], "earlier failure")
        self.assertEqual(report["steps"], steps)
        self.assertIn("timed out", report["kernel_log_error"])
        self.assertEqual(report["kernel_log"], [])
        self.assertEqual(run.call_args.kwargs["timeout"], 30)
