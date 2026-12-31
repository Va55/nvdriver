import contextlib
import io
import json
from pathlib import Path
import runpy
import subprocess
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch


SCRIPT = Path(__file__).resolve().parents[2] / "tools" / "bench_control_lookup.py"


class ControlLookupAffinityTests(unittest.TestCase):
    def run_report(self, affinity, *options):
        main = runpy.run_path(str(SCRIPT))["main"]
        stdout = io.StringIO()

        def fake_output(command, **kwargs):
            if command[:2] == ["git", "show"]:
                return b"fixture"
            if command[0] in ("git", "rustc"):
                return "synthetic"
            if pin := kwargs["preexec_fn"]:
                try:
                    pin()
                except (OSError, AttributeError) as error:
                    raise subprocess.SubprocessError("preexec_fn failed") from error
            cases = "first early_7 early_15 early_31 middle last miss mixed".split()
            return "".join(f"{case},{pair},10,12,42\n" for case in cases for pair in range(9))

        with (
            patch.object(sys, "argv", [str(SCRIPT), "synthetic", *options]),
            patch("subprocess.check_output", side_effect=fake_output),
            patch("pathlib.Path.read_bytes", return_value=b"fixture"),
            patch.dict(main.__globals__, os=affinity, linear_baseline=lambda _: True,
                       run_in_process_group=lambda *args, **kwargs: None, cpu_model=lambda: "synthetic"),
            contextlib.redirect_stdout(stdout),
        ):
            try:
                main()
            except subprocess.SubprocessError:
                self.assertEqual(stdout.getvalue(), "")
                raise
        return json.loads(stdout.getvalue())

    def test_explicit_opt_out_does_not_query_affinity(self):
        get_mask = Mock(side_effect=PermissionError("affinity query denied"))
        set_mask = Mock()
        affinity = SimpleNamespace(sched_getaffinity=get_mask, sched_setaffinity=set_mask)
        self.assertIsNone(self.run_report(affinity, "--no-affinity")["cpu_affinity"])
        get_mask.assert_not_called()
        set_mask.assert_not_called()

    def test_setter_failure_does_not_publish_a_report(self):
        for attrs in ({}, {"sched_setaffinity": Mock(side_effect=PermissionError)}):
            with self.subTest(setter_available=bool(attrs)):
                affinity = SimpleNamespace(sched_getaffinity=lambda _: {2}, **attrs)
                with self.assertRaises(subprocess.SubprocessError):
                    self.run_report(affinity, "--cpu", "2")

    def test_platform_without_affinity_reports_no_pin(self):
        self.assertIsNone(self.run_report(SimpleNamespace())["cpu_affinity"])


if __name__ == "__main__":
    unittest.main()
