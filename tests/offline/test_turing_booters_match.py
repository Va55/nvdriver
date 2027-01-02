"""Content-based Turing Booter gate: OGKM images match a bundled set byte for byte, or are refused.

The OGKM checkouts come from the environment (the `NV_RS_OGKM_<major>` convention of `tools/oracle_rm_controls_620.py`):
`NV_RS_OGKM_620` (a 620.73.04 tree) and `NV_RS_OGKM_615` (a 615.71.09 tree); a test whose variable is unset is skipped,
one whose variable names no directory fails.
"""
from __future__ import annotations

import importlib.util
import os
import pathlib
import sys
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parents[2]
TOOLS = ROOT / "tools"


def _load():
    path = TOOLS / "extract_gsp_bindata.py"
    spec = importlib.util.spec_from_file_location("extract_gsp_bindata", path)
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


class TuringBootersMatch(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.e = _load()

    @staticmethod
    def _ogkm(env: str) -> pathlib.Path:
        root = os.environ.get(env)
        if not root:
            raise unittest.SkipTest(f"{env} not set (path to the matching open-gpu-kernel-modules checkout)")
        path = pathlib.Path(root)
        if not path.is_dir():
            raise AssertionError(f"{env}={root} is not a directory")
        return path

    def test_620_73_matches_580_196(self):
        self.assertEqual(self.e.turing_booters_match(self._ogkm("NV_RS_OGKM_620")), "580.196.07")

    def test_615_matches_580_178(self):
        self.assertEqual(self.e.turing_booters_match(self._ogkm("NV_RS_OGKM_615")), "580.178.04")

    def test_synthetic_unmatched_booters_refused(self):
        """A Booter set that equals no bundled directory must not match (synthetic)."""
        files = {
            name: bytes([i & 0xFF]) * 64 for i, name in enumerate(self.e.TURING_BOOTERS)
        }
        for ver, bundled in self.e.bundled_turing_booter_sets():
            self.assertNotEqual(bundled, files, f"synthetic set must not equal bundled {ver}")
        with mock.patch.object(self.e, "ogkm_turing_booters", return_value=files):
            self.assertIsNone(self.e.turing_booters_match("unused"))


if __name__ == "__main__":
    unittest.main()
