import ast
from contextlib import redirect_stdout
from io import StringIO
import json
from pathlib import Path
import subprocess
import unittest
from unittest import mock


SCRIPT = Path(__file__).resolve().parents[2] / "tools/vm/run_desktop_drm_guest.py"


class DesktopGuestLogTests(unittest.TestCase):
    def test_log_write_failure_preserves_guest_result(self):
        tree = ast.parse(SCRIPT.read_text(), filename=str(SCRIPT))
        main = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == "main")
        # Exercise only reporting, without guest setup.
        start = next(index for index, node in enumerate(main.body)
                     if isinstance(node, ast.AnnAssign) and getattr(node.target, "id", None) == "errors")
        main.body = main.body[start:]
        code = compile(ast.Module(body=[main], type_ignores=[]), str(SCRIPT), "exec")
        guest = mock.Mock()
        guest.run.return_value = subprocess.CompletedProcess([], 0, "serial output", "")
        smoke = {"passed": True}
        scope = {"subprocess": guest, "ROOT": Path("/fixture"), "args": [], "virtual_heads": 1,
                 "json": json, "validate_desktop_serial": mock.Mock(return_value=[]),
                 "read_smoke_result": mock.Mock(return_value=smoke)}
        exec(code, scope)
        output = StringIO()
        with (mock.patch.object(Path, "mkdir"),
              mock.patch.object(Path, "write_text", side_effect=OSError("disk full")) as write,
              redirect_stdout(output)):
            self.assertEqual(scope["main"](), 1)
        write.assert_called_once_with("serial output", encoding="utf-8")
        report = json.loads(output.getvalue())
        self.assertFalse(report["passed"])
        self.assertEqual(report["exit_code"], 0)
        self.assertEqual(report["smoke_result"], smoke)
        self.assertIn("cannot write serial log /fixture/reports/vm-desktop-drm-serial.log: disk full",
                      report["errors"])


if __name__ == "__main__":
    unittest.main()
