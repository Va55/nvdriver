import ast
from contextlib import redirect_stdout
from io import StringIO
import json
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
from unittest import mock


SCRIPT = Path(__file__).resolve().parents[2] / "tools/vm/run_desktop_drm_guest.py"


class DesktopGuestResultTests(unittest.TestCase):
    def test_successful_exit_cannot_hide_incomplete_smoke_results(self):
        tree = ast.parse(SCRIPT.read_text(), filename=str(SCRIPT))
        helpers = [node for node in tree.body if isinstance(node, ast.FunctionDef)
                   and node.name in ("guest_console_text", "validate_desktop_serial",
                                     "read_smoke_result", "read_connector_probes")]
        main = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == "main")
        # Exercise the actual exit/report path without executing guest setup.
        start = next(index for index, node in enumerate(main.body)
                     if isinstance(node, ast.AnnAssign)
                     and isinstance(node.target, ast.Name) and node.target.id == "errors")
        main.body = main.body[start:]
        code = compile(ast.Module(body=[*helpers, main], type_ignores=[]), str(SCRIPT), "exec")
        markers = "\n".join((
            "NV_RS_DESKTOP_VM_START", "NV_RS_DESKTOP_MODULES_LOADED",
            "NV_RS_DESKTOP_SMOKE_OK", "NV_RS_DESKTOP_CLEAN_UNLOAD", "",
        ))
        for payload, expected in (
            ("", "expected exactly one desktop smoke result, found 0"),
            ('NV_RS_DESKTOP_JSON {"passed":', "invalid desktop smoke JSON"),
            ('NV_RS_DESKTOP_JSON {"passed":true,"checks":{"atomic_modeset_vblank":true}}',
             "expected 1 connectors, got None"),
        ):
            with self.subTest(payload=payload), tempfile.TemporaryDirectory() as tmp:
                guest = mock.Mock()
                guest.run.return_value = subprocess.CompletedProcess([], 0, markers + payload, "")
                scope = {"subprocess": guest, "ROOT": Path(tmp), "args": [], "virtual_heads": 1,
                         "json": json, "re": re}
                exec(code, scope)
                output = StringIO()
                with redirect_stdout(output):
                    self.assertEqual(scope["main"](), 1)
                guest.run.assert_called_once()
                report = json.loads(output.getvalue())
                self.assertEqual(report["exit_code"], 0)
                self.assertFalse(report["passed"])
                self.assertIn(expected, report["errors"])
