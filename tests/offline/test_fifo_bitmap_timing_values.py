import contextlib
import io
import json
from pathlib import Path
import runpy
import subprocess
import sys
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[2] / "tools/bench_fifo_bitmap.py"
main = runpy.run_path(str(SCRIPT))["main"]


class FifoBitmapTimingTests(unittest.TestCase):
    def test_timing_values_match_the_unsigned_harness_clock(self):
        parse = main.__globals__["parse_timing_samples"]
        for value in ("-1", "nan", "inf", "-inf"):
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, "finite and nonnegative"):
                parse(f"{value}\n" * 11, "candidate")
        self.assertEqual(parse("0\n" * 11, "candidate"), [0.0] * 11)

    def test_require_complete_output_in_each_role_and_case(self):
        occupancy = [0, 1, 8, 64, 512, 1024, 2047]
        for missing in (None, ("baseline", 0), ("candidate", 2047)):
            with self.subTest(missing=missing):
                self.check_report(occupancy, missing)

    def check_report(self, occupancy, missing):
        def fake_output(command, **kwargs):
            if command[:2] == ["git", "show"]:
                return b"baseline"
            if command[0] in ("git", "rustc"):
                return "fixture"
            role = Path(command[0]).parent.name
            occupied = int(command[1])
            sample = 2 if role == "baseline" else 3
            return f"{sample}\n" * (10 if (role, occupied) == missing else 11)

        stdout = io.StringIO()
        with (patch.dict(main.__globals__, run_in_process_group=lambda *args, **kwargs: None),
              patch.object(sys, "argv", [str(SCRIPT), "base", "--pairs", "1"]),
              patch.object(subprocess, "check_output", side_effect=fake_output),
              patch.object(Path, "read_bytes", return_value=b"fixture"),
              patch("os.sched_getaffinity", return_value={0}, create=True),
              patch("os.sched_setaffinity", create=True),
              patch("platform.platform", return_value="fake host"),
              contextlib.redirect_stdout(stdout)):
            if missing:
                role, occupied = missing
                with self.assertRaisesRegex(ValueError, f"{role} occupied={occupied}.*got 10"):
                    main()
                self.assertEqual(stdout.getvalue(), "")
                return
            main()

        cases = json.loads(stdout.getvalue())["cases"]
        self.assertEqual([case["occupied"] for case in cases], occupancy)
        for case in cases:
            self.assertEqual(case["pairs"], [{"baseline": [2.0] * 11, "candidate": [3.0] * 11}])
