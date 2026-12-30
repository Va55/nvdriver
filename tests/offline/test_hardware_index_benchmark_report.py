import contextlib
import io
import json
from pathlib import Path
import runpy
import sys
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[2] / "tools" / "bench_hardware_index.py"


class HardwareIndexBenchmarkReportTests(unittest.TestCase):
    def run_report(self, candidate_sample, stdout):
        bench = runpy.run_path(str(SCRIPT))["main"]
        calls = []
        samples = {
            "baseline": ("11", "13"),
            "candidate": (candidate_sample, "23"),
        }

        def fake_output(command, **kwargs):
            if command[0] == "git":
                return "synthetic-revision" if command[1] == "rev-parse" else b"fixture"
            if command[0] == "rustc":
                return "synthetic rustc"
            side = Path(command[0]).parent.name
            mode, case = command[1:]
            calls.append((side, mode, case))
            second_pair = len(calls) % 4 in (3, 0)
            return (samples[side][second_pair] + "\n") * 11

        with contextlib.ExitStack() as stack:
            stack.enter_context(patch.object(sys, "argv", [str(SCRIPT), "synthetic", "--pairs", "2"]))
            stack.enter_context(patch("subprocess.check_output", side_effect=fake_output))
            stack.enter_context(patch("platform.platform", return_value="synthetic host"))
            stack.enter_context(patch("pathlib.Path.read_bytes", return_value=b"fixture"))
            stack.enter_context(patch("os.sched_getaffinity", return_value={0}, create=True))
            stack.enter_context(patch("os.sched_setaffinity", create=True))
            stack.enter_context(patch.dict(bench.__globals__, {"run_in_process_group": lambda *a, **k: None}))
            stack.enter_context(contextlib.redirect_stdout(stdout))
            bench()
        return calls

    def test_alternating_execution_keeps_each_sides_samples(self):
        stdout = io.StringIO()
        calls = self.run_report("21", stdout)
        cases = json.loads(stdout.getvalue())["cases"]
        self.assertEqual(len(cases), 12)
        for case in cases:
            self.assertEqual(case["pairs"], [
                {"baseline": [11.0] * 11, "candidate": [21.0] * 11},
                {"baseline": [13.0] * 11, "candidate": [23.0] * 11},
            ])
            self.assertEqual(case["summary"], {
                "baseline": {"median_ns": 12.0, "p99_batch_mean_ns": 13.0},
                "candidate": {"median_ns": 22.0, "p99_batch_mean_ns": 23.0},
            })
        self.assertEqual([side for side, _, _ in calls], [
            "baseline", "candidate", "candidate", "baseline",
        ] * 12)

    def test_report_does_not_emit_nonfinite_json(self):
        for sample in ("nan", "inf", "-inf"):
            with self.subTest(sample=sample):
                stdout = io.StringIO()
                with self.assertRaisesRegex(ValueError, "Out of range float"):
                    self.run_report(sample, stdout)
                self.assertEqual(stdout.getvalue(), "")


if __name__ == "__main__":
    unittest.main()
