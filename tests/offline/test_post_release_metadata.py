import ast
import json
from pathlib import Path
import re
import unittest
from unittest.mock import Mock, patch


class ReleaseMetadataTests(unittest.TestCase):
    def test_stable_release_marked_as_prerelease_stops_before_download(self):
        source = Path(__file__).resolve().parents[2] / "tools/post_release_check.py"
        tag = "v0.3.2"
        response = json.dumps({
            "tagName": tag,
            "isPrerelease": True,
            "assets": [{"name": name} for name in (
                "nvdriver-dkms-0.3.2.tar.gz", "SHA256SUMS", "core.cdx.json",
            )],
        })
        run = Mock(side_effect=[response])
        with patch("subprocess.Popen", side_effect=AssertionError("external process forbidden")):
            nodes = [
                node for node in ast.parse(source.read_text()).body
                if (isinstance(node, ast.FunctionDef) and node.name == "check")
                or (isinstance(node, ast.Assign) and isinstance(node.targets[0], ast.Name)
                    and node.targets[0].id in {"REPO", "TAG", "ASSET"})
            ]
            namespace = dict(json=json, re=re, run=run)
            exec(compile(ast.Module(body=nodes, type_ignores=[]), str(source), "exec"), namespace)
            with self.assertRaisesRegex(ValueError, "release tag or prerelease flag mismatch"):
                namespace["check"](tag)
        run.assert_called_once_with(
            "gh", "release", "view", tag, "-R", "nvdriver/nvdriver",
            "--json", "tagName,isPrerelease,assets",
        )
