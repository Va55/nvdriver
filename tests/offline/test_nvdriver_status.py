"""Offline tests: fake sysfs plus a mocked read-only kmod query."""

import importlib.util
import io
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

SOURCE = Path(__file__).resolve().parents[2] / "tools/nvdriver_status.py"
SPEC = importlib.util.spec_from_file_location("nvdriver_status", SOURCE)
status = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(status)


class NvdriverStatusTests(unittest.TestCase):
    def test_loaded_differs_from_configured_and_kmod_order_is_preserved(self):
        with tempfile.TemporaryDirectory() as root:
            module = Path(root) / "module"
            params = module / "parameters"
            params.mkdir(parents=True)
            (params / "driver_version").write_text("615.71.09\n")
            (params / "gsp_abi").write_text("(null)\n")
            (params / "ga10x_gsp_rm").write_text("615.71.09\n")
            config = """
options unrelated ga10x_gsp_rm=123456 # not nvdriver
options nvidia-rs ga10x-gsp ga10x-gsp-rm=580.178.04 driver-version="580.178.04" # older file
options nvidia_rs rm_api=620 ga10x_gsp_rm=620.85.02 driver_version=620.85.02 private_key=never-print
"""
            out = io.StringIO()
            with patch.dict(status.os.environ, {"MODPROBE_OPTIONS": "-C /private/path"}), \
                 patch.object(status.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, config)) as run:
                status.show_status(module, run, out)
            self.assertEqual(run.call_args.args[0], ["modprobe", "-c"])
            self.assertNotIn("MODPROBE_OPTIONS", run.call_args.kwargs["env"])
            self.assertEqual(out.getvalue().splitlines(), [
                "nvidia_rs: loaded",
                "  loaded driver_version=615.71.09",
                "  loaded gsp_abi=(module default)",
                "  loaded ga10x_gsp=(unavailable)",
                "  loaded ga10x_gsp_rm=615.71.09",
                "Version options reported by kmod (not resolved): ga10x_gsp, ga10x_gsp_rm=580.178.04, "
                "driver_version=580.178.04, ga10x_gsp_rm=620.85.02, driver_version=620.85.02",
            ])

    def test_missing_module_and_no_key_values(self):
        with tempfile.TemporaryDirectory() as root:
            out = io.StringIO()

            def runner(*args, **kwargs):
                return subprocess.CompletedProcess([], 0, "")

            status.show_status(Path(root) / "missing-module", runner, out)
            self.assertEqual(out.getvalue(), "nvidia_rs: not loaded\nVersion options reported by kmod (not resolved): (none reported)\n")

    def test_mid_line_hash_and_empty_driver_version_are_preserved(self):
        config = (
            'options nvidia_rs foo=a#b driver_version="" ga10x_gsp_rm=620.85.02\n'
        )
        self.assertEqual(
            list(status.module_options(config)),
            [("driver_version", ""), ("ga10x_gsp_rm", "620.85.02")],
        )
        with tempfile.TemporaryDirectory() as root:
            out = io.StringIO()
            with patch.object(status.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, config)) as run:
                status.show_status(Path(root) / "missing-module", run, out)
            self.assertIn(
                "Version options reported by kmod (not resolved): driver_version=, ga10x_gsp_rm=620.85.02",
                out.getvalue(),
            )

    def test_malformed_nvdriver_lines_fail_without_disclosing_values(self):
        for line in ("options nvidia_rs driver_version", "options nvidia_rs ga10x_gsp_rm='private/path"):
            with self.subTest(line=line):
                with self.assertRaisesRegex(ValueError, r"line 1$") as error:
                    list(status.module_options(line))
                self.assertNotIn("private", str(error.exception))
        self.assertEqual(list(status.module_options("options another_module other='ignored")), [])

    def test_unavailable_kmod_is_not_reported_as_empty_configuration(self):
        with tempfile.TemporaryDirectory() as root:
            out = io.StringIO()
            with patch.object(status.subprocess, "run", side_effect=FileNotFoundError) as run:
                with self.assertRaises(FileNotFoundError):
                    status.show_status(Path(root) / "missing", run, out)
            self.assertNotIn("(none reported)", out.getvalue())

    def test_cli_usage_is_hardware_independent(self):
        result = subprocess.run([sys.executable, str(SOURCE), "--help"], check=True, text=True,
                                capture_output=True, timeout=5)
        self.assertIn("without loading a module", result.stdout)


if __name__ == "__main__":
    unittest.main()
