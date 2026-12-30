"""Exercise the parser's display callback with four software NV12 surfaces."""
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

_VM_TESTS = str(Path(__file__).resolve().parents[2] / "tests/vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd  # noqa: E402


SUBPROCESS_TIMEOUT = 60


class MediaFrameOrderTests(unittest.TestCase):
    def test_only_the_expected_frame_sequence_passes(self):
        with tempfile.TemporaryDirectory() as directory:
            probe = Path(directory) / "frames"
            source = Path(__file__).with_name("media_frame_order.c")
            subprocess.run([*cc_cmd(), "-O2", "-Wall", "-Wextra", "-Werror", str(source),
                            "-ldl", "-o", str(probe)], check=True, timeout=SUBPROCESS_TIMEOUT)
            valid = ("original", "lossy")
            damaged = {
                "dark": "Y", "bright": "Y", "muted-y": "Y",
                "high-u": "U", "low-u": "U", "tie-u": "U",
                "high-v": "V", "low-v": "V",
            }
            invalid = ("repeat", "swap", "flat", "stale-u", "stale-v", "gray", "muted-u", "swap-uv", *damaged)
            for mode in valid + invalid:
                with self.subTest(mode=mode):
                    result = subprocess.run(
                        [str(probe), mode],
                        capture_output=True,
                        text=True,
                        check=False,
                        timeout=SUBPROCESS_TIMEOUT,
                    )
                    self.assertEqual(result.returncode, int(mode in invalid), result.stderr)
                    if mode in damaged:
                        self.assertIn(f"slot 2 does not match input {damaged[mode]}", result.stderr)
