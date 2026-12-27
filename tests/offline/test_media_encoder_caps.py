"""Exercise the NVENC capability report with a software provider."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


class EncoderCapsTests(unittest.TestCase):
    def test_only_advertised_encoders_are_queried_and_query_errors_fail(self):
        with tempfile.TemporaryDirectory() as directory:
            probe = Path(directory) / "caps"
            fixture = Path(__file__).with_name("media_encoder_caps.c")
            subprocess.run([os.environ.get("CC", "cc"), "-O2", "-Wall", "-Wextra", "-Werror",
                            str(fixture), "-o", str(probe)], check=True)
            for case, success, h264, hevc in (
                ("both", True, 6, 6), ("h264-only", True, 6, 0), ("hevc-only", True, 0, 6),
                ("h264-error", False, 6, 6), ("hevc-error", False, 6, 6),
                ("neither", False, 0, 0), ("count-error", False, 0, 0), ("list-error", False, 0, 0),
                ("empty", False, 0, 0), ("oversize", False, 0, 0), ("short", False, 0, 0), ("overrun", False, 0, 0),
            ):
                with self.subTest(case=case):
                    result = subprocess.run([str(probe)], env={"CAPS_TEST": case}, capture_output=True,
                                            text=True, timeout=5)
                    report = json.loads(result.stdout)
                    self.assertEqual(result.returncode, int(not success))
                    self.assertEqual(report["passed"], success)
                    self.assertEqual(result.stderr.count("destroy\n"), 1)
                    enc = report["nvenc"]
                    if case in ("count-error", "list-error", "empty", "oversize", "short", "overrun"):
                        self.assertEqual(enc["guids"], [])
                    else:
                        self.assertEqual(len(enc["guids"]), 2)
                    for codec, count in (("h264", h264), ("hevc", hevc)):
                        self.assertEqual(result.stderr.count(codec + ":"), count)
                        caps = enc[codec + "_caps"]
                        self.assertEqual(caps["ten_bit"], [0, 0] if count else [999, -1])
                    if case == "h264-error":
                        self.assertEqual(enc["h264_caps"]["max_w"], [8, -1])
                    if case == "hevc-error":
                        self.assertEqual(enc["hevc_caps"]["min_h"], [20, -1])
