import ast
from contextlib import redirect_stderr
import hashlib
import io
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch


class RpcReviewEvidenceTests(unittest.TestCase):
    def test_changed_rpc_number_reopens_the_same_comparison_item(self):
        source = Path(__file__).resolve().parents[2] / "tools/driver_profile.py"
        base, release = "620.73.04", "620.85.02"
        function = "GSP_RM_CONTROL"
        profiles = {
            version: {"functions": {function: number}, "events": {}, "dispatch": []}
            for version, number in ((base, 76), (release, 77))
        }
        names = {"rpc_items", "item", "evidence_digest", "review_closes"}
        with patch("subprocess.Popen", side_effect=AssertionError("external process forbidden")):
            nodes = [node for node in ast.parse(source.read_text()).body
                     if isinstance(node, ast.FunctionDef) and node.name in names]
            with tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                reviewed = root / release / "reviewed.json"
                reviewed.parent.mkdir()
                namespace = dict(json=json, hashlib=hashlib, sys=sys, DATA=root,
                                 load_rpc=profiles.__getitem__, gsp_event_lists=lambda: None,
                                 fixed_functions=lambda: {function})
                exec(compile(ast.Module(body=nodes, type_ignores=[]), str(source), "exec"), namespace)
                [old] = namespace["rpc_items"](release, base)
                reviewed.write_text(json.dumps({old["id"]: {"evidence": old["evidence"]}}))
                self.assertTrue(old["blocking"])
                self.assertTrue(namespace["review_closes"](release, old))

                profiles[release]["functions"][function] = 78
                [changed] = namespace["rpc_items"](release, base)
                self.assertEqual(changed["id"], old["id"])
                self.assertTrue(changed["blocking"])
                with redirect_stderr(io.StringIO()):
                    self.assertFalse(namespace["review_closes"](release, changed))
