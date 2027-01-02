#!/usr/bin/env python3
"""Offline CLI tests for tools/check_gpu_gr_load_helpers_binary.py."""
from __future__ import annotations

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools" / "check_gpu_gr_load_helpers_binary.py"
OVERRIDE_VARS = (
    "NV_RS_580_BINARY",
    "NV_RS_ORIGINAL_BINARY",
    "NV_RS_ORIGINAL",
    "NV_RS_ANALYSIS_ROOT",
)


class CheckGpuGrLoadHelpersBinaryCliTests(unittest.TestCase):
    def _run_cli(
        self,
        args: list[str],
        env_overrides: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        env = os.environ.copy()
        for key in OVERRIDE_VARS:
            env.pop(key, None)
        if env_overrides:
            env.update(env_overrides)
        return subprocess.run(
            [sys.executable, str(SCRIPT), *args],
            capture_output=True,
            text=True,
            env=env,
            check=False,
        )

    def _assert_missing_skip(self, proc: subprocess.CompletedProcess[str], missing: Path) -> None:
        self.assertEqual(proc.returncode, 0, f"stdout={proc.stdout!r} stderr={proc.stderr!r}")
        self.assertEqual(proc.stderr, "")
        self.assertTrue(proc.stdout.startswith("SKIP:"), f"stdout={proc.stdout!r}")
        self.assertIn(str(missing), proc.stdout)

    def _assert_missing_error(self, proc: subprocess.CompletedProcess[str], missing: Path) -> None:
        self.assertEqual(proc.returncode, 1, f"stdout={proc.stdout!r} stderr={proc.stderr!r}")
        self.assertEqual(proc.stdout, "")
        self.assertTrue(proc.stderr.startswith("ERROR:"), f"stderr={proc.stderr!r}")
        self.assertIn(str(missing), proc.stderr)

    def test_explicit_binary_missing_with_skip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            missing = Path(tmp) / "nv-kernel.o_binary"
            self.assertFalse(missing.exists())
            proc = self._run_cli(["--binary", str(missing), "--skip-if-missing"])
            self._assert_missing_skip(proc, missing)

    def test_explicit_binary_missing_without_skip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            missing = Path(tmp) / "nv-kernel.o_binary"
            self.assertFalse(missing.exists())
            proc = self._run_cli(["--binary", str(missing)])
            self._assert_missing_error(proc, missing)

    def test_resolved_binary_missing_with_skip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            missing = Path(tmp) / "nv-kernel.o_binary"
            self.assertFalse(missing.exists())
            proc = self._run_cli(["--skip-if-missing"], {"NV_RS_580_BINARY": str(missing)})
            self._assert_missing_skip(proc, missing)

    def test_resolved_binary_missing_without_skip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            missing = Path(tmp) / "nv-kernel.o_binary"
            self.assertFalse(missing.exists())
            proc = self._run_cli([], {"NV_RS_580_BINARY": str(missing)})
            self._assert_missing_error(proc, missing)


if __name__ == "__main__":
    unittest.main()
