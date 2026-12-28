"""Offline tests for tools/generate_kepler_ce_push_oracle.py."""
from __future__ import annotations

import importlib.util
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]


def _load():
    path = ROOT / "tools/generate_kepler_ce_push_oracle.py"
    spec = importlib.util.spec_from_file_location("generate_kepler_ce_push_oracle", path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class TestGenerateKeplerCePushOracle(unittest.TestCase):
    def test_gcc_calls_have_timeouts_and_timeout_exits_without_writing(self):
        mod = _load()
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            uvm_dir = root / "nvidia-uvm"
            uvm_dir.mkdir()
            (uvm_dir / "uvm_kepler_ce.c").write_text("", encoding="utf-8")
            (uvm_dir / "uvm_kepler_host.c").write_text("", encoding="utf-8")
            output = root / "vectors.rs"
            calls = []

            def fake_run(argv, **kwargs):
                calls.append((argv, kwargs))
                if len(calls) < 3:
                    return subprocess.CompletedProcess(argv, 0, stdout="", stderr="")
                raise subprocess.TimeoutExpired(argv, kwargs.get("timeout", 0))

            with (
                mock.patch.object(mod, "OUTPUT_PATH", output),
                mock.patch.object(mod, "locate_uvm_dir", return_value=uvm_dir),
                mock.patch.object(mod, "build_prefix", return_value=""),
                mock.patch.object(mod, "extract_function", return_value=("", 1, 1)),
                mock.patch.object(mod.Path, "exists", lambda self: str(self) == "/usr/bin/gcc"),
                mock.patch.object(mod.subprocess, "run", side_effect=fake_run),
            ):
                rc = mod.main(["--uvm-dir", str(uvm_dir)])

            self.assertEqual(rc, 1)
            self.assertEqual(len(calls), 3)
            self.assertEqual([kwargs.get("timeout") for _, kwargs in calls], [120, 120, 120])
            self.assertFalse(output.exists())

    def test_render_rust_rejects_mismatched_case_and_result_lengths(self):
        mod = _load()
        ranges = {name: (1, 2) for name in mod.CE_FUNCTIONS}
        with self.assertRaisesRegex(ValueError, "length mismatch"):
            mod.render_rust([{"label": "x"}], [], ranges, Path("."))


if __name__ == "__main__":
    unittest.main()
