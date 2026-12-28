"""Exercise the NVENC capability report with a software provider."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

_VM_TESTS = str(Path(__file__).resolve().parents[2] / "tests/vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd  # noqa: E402


class EncoderCapsTests(unittest.TestCase):
    def test_only_advertised_encoders_are_queried_and_query_errors_fail(self):
        with tempfile.TemporaryDirectory() as directory:
            probe = Path(directory) / "caps"
            fixture = Path(__file__).with_name("media_encoder_caps.c")
            subprocess.run([*cc_cmd(), "-O2", "-Wall", "-Wextra", "-Werror",
                            str(fixture), "-o", str(probe)], check=True, timeout=60)
            for case, success, h264, hevc in (
                ("both", True, 6, 6), ("h264-only", True, 6, 0), ("hevc-only", True, 0, 6),
                ("h264-error", False, 6, 6), ("hevc-error", False, 6, 6),
                ("neither", False, 0, 0), ("count-error", False, 0, 0), ("list-error", False, 0, 0),
                ("empty", False, 0, 0), ("oversize", False, 0, 0), ("short", False, 0, 0), ("overrun", False, 0, 0),
                ("lock-destroy-error", False, 6, 6), ("rm-free-error", False, 6, 6), ("ctx-destroy-error", False, 6, 6),
            ):
                with self.subTest(case=case):
                    result = subprocess.run([str(probe)], env={"CAPS_TEST": case}, capture_output=True,
                                            text=True, timeout=5, check=False)
                    report = json.loads(result.stdout)
                    self.assertEqual(result.returncode, int(not success))
                    self.assertEqual(report["passed"], success)
                    self.assertEqual(result.stderr.count("destroy\n"), 1)
                    self.assertEqual(result.stderr.count("rm_free\n"), 3)
                    self.assertEqual(report["nvdec"]["lock_destroy_rc"], 700 if case == "lock-destroy-error" else 0)
                    self.assertEqual(report["rm_free_rc"], 0x57 if case == "rm-free-error" else 0)
                    self.assertEqual(report["ctx_destroy_rc"], 700 if case == "ctx-destroy-error" else 0)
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

            name_res = subprocess.run([str(probe)], env={"CAPS_TEST": "name-error"}, capture_output=True,
                                      text=True, timeout=5, check=False)
            name_report = json.loads(name_res.stdout)
            self.assertEqual(name_res.returncode, 1)
            self.assertFalse(name_report["passed"])
            self.assertEqual(name_report["error"], "cuda_init_failed")
            self.assertEqual(name_report["cu_rc"], 101)
