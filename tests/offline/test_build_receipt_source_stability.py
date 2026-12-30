import ast
from pathlib import Path
import re
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch


class BuildReceiptSourceStabilityTests(unittest.TestCase):
    def test_capture_rejects_checkout_change_with_the_same_kernel_release(self):
        source = Path(__file__).resolve().parents[2] / "tools/capture_build_receipt.py"
        repo = Path("/fixture/repo")
        path = SimpleNamespace(resolve=lambda *, strict: repo)
        old_commit, new_commit = "a" * 40, "b" * 40
        read_git = Mock(side_effect=[
            str(repo), "", old_commit, "c" * 40,
            str(repo), "", new_commit, "d" * 40,
        ])
        validate = Mock()
        with patch("subprocess.Popen", side_effect=AssertionError("external process forbidden")):
            nodes = [
                node for node in ast.parse(source.read_text()).body
                if (isinstance(node, ast.FunctionDef) and node.name in {"capture", "require"})
                or (isinstance(node, ast.Assign) and isinstance(node.targets[0], ast.Name)
                    and node.targets[0].id == "COMMIT")
            ]
            namespace = dict(re=re, subprocess=SimpleNamespace(check_output=read_git),
                             validate=validate, pin=lambda *_: {"sha256": "e" * 64})
            exec(compile(ast.Module(body=nodes, type_ignores=[]), str(source), "exec"), namespace)
            with self.assertRaisesRegex(ValueError, "checkout changed during capture"):
                namespace["capture"](path, path, old_commit, "fixture", {"module": "module.ko"})
        validate.assert_called_once()
