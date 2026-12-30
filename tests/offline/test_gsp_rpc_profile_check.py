import argparse
import ast
from pathlib import Path
import json
import subprocess
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch


class RpcProfileCheckTests(unittest.TestCase):
    def test_missing_and_stale_base_are_rejected_without_writes(self):
        source = Path(__file__).resolve().parents[2] / "tools/gsp_rpc_profile.py"
        with patch("subprocess.Popen", side_effect=AssertionError("external process forbidden")):
            main = next(node for node in ast.parse(source.read_text()).body
                        if isinstance(node, ast.FunctionDef) and node.name == "main")
            output = Mock()
            output.relative_to.return_value = Path("base.rs")
            inputs = Mock()
            inputs.read_text.return_value = "{}"
            namespace = dict(argparse=argparse, json=json, BASE_JSON=inputs, BASE_RS=output,
                             ROOT=Path("."), render_base=lambda _: "candidate", die=sys.exit)
            exec(compile(ast.Module(body=[main], type_ignores=[]), str(source), "exec"), namespace)
            for exists, formatted in ((False, ""), (True, "candidate")):
                with self.subTest(exists=exists), patch.object(sys, "argv", [source.name, "--base", "--check"]), \
                        patch.object(subprocess, "run", return_value=SimpleNamespace(returncode=0, stdout=formatted)):
                    output.is_file.return_value = exists
                    output.read_text.return_value = "stale"
                    with self.assertRaisesRegex(SystemExit, "is not current"):
                        namespace["main"]()
            output.write_text.assert_not_called()
            output.mkdir.assert_not_called()
