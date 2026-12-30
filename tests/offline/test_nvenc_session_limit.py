"""Run tools/nvenc_session_limit.c against software CUDA, NVENC and NVML providers."""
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

MIB = 1 << 20


class NvencSessionLimitTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        directory = tempfile.TemporaryDirectory()
        cls.addClassCleanup(directory.cleanup)
        cls.probe = Path(directory.name) / "limit"
        subprocess.run([*cc_cmd(), "-O2", "-Wall", "-Wextra", "-Werror",
                        str(Path(__file__).with_name("nvenc_session_limit_stub.c")), "-ldl", "-o", str(cls.probe)],
                       check=True, timeout=60)

    def run_probe(self, *args, **env):
        return subprocess.run([str(self.probe), *args], env=env, capture_output=True, text=True, timeout=10,
                              check=False)

    def measure(self, *args, **env):
        result = self.run_probe("--pci-bdf", "0000:01:00.0", "--size", "1280x720", *args, **env)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        measurement, teardown = map(json.loads, result.stdout.splitlines())
        self.assertEqual(teardown, {"teardown_errors": 0})
        self.assertEqual(len(measurement["samples"]), measurement["initialised"] + 1)
        return measurement

    def test_all_requested_encoders(self):
        report = self.measure("--max", "20")
        self.assertEqual((report["initialised"], report["stopped_at"]), (20, None))
        self.assertEqual(report["samples"][0], [0, 0, 0])
        self.assertEqual(report["samples"][-1], [20, 160 * MIB, 160 * MIB])

    def test_first_failure_names_the_step_and_the_memory(self):
        # The failing encoder of "open" has no handle, so no error text and no memory of its own.
        for step, at, buffers, initialised, live in (
            ("open", 13, 4, 13, 13), ("initialize", 13, 4, 13, 14),
            ("input_buffer", 54, 4, 13, 14), ("bitstream_buffer", 54, 4, 13, 14),
        ):
            with self.subTest(step=step):
                report = self.measure("--buffers", str(buffers), LIMIT_STEP=step, LIMIT_AT=str(at))
                stop = report["stopped_at"]
                self.assertEqual(report["initialised"], initialised)
                self.assertEqual((stop["step"], stop["status"], stop["alloc_after_rc"]), (step, 10, 0))
                self.assertEqual((stop["fb_used"], stop["bar1_used"]), (live * 8 * MIB, live * 8 * MIB))
                self.assertEqual(stop["text"], None if step == "open" else 'no "memory"\n')
                self.assertLessEqual(stop["uptime"][0], stop["uptime"][1])

    def test_ballast_is_held_before_the_first_encoder(self):
        report = self.measure("--ballast-mib", "300", "--max", "1", "--buffers", "0")
        self.assertEqual(report["samples"], [[0, 300 * MIB, 0], [1, 308 * MIB, 8 * MIB]])

    def test_exhausted_video_memory_is_reported(self):
        report = self.measure(STUB="vram-full", LIMIT_STEP="initialize", LIMIT_AT="2")
        self.assertEqual(report["stopped_at"]["alloc_after_rc"], 2)

    def test_missing_telemetry_is_null(self):
        self.assertEqual(self.measure("--max", "1", STUB="no-nvml")["samples"], [[0, None, None], [1, None, None]])
        self.assertEqual(self.measure("--max", "1", STUB="no-bar1")["samples"], [[0, 0, None], [1, 8 * MIB, None]])

    def test_setup_errors_fail(self):
        for stub, error in (("instance-error", "nvenc_instance"), ("other-device", "cuda_device"),
                            ("vram-full", "ballast")):
            with self.subTest(stub=stub):
                result = self.run_probe("--pci-bdf", "0000:01:00.0", "--ballast-mib", "1", STUB=stub)
                self.assertEqual(result.returncode, 1)
                self.assertEqual(json.loads(result.stdout)["error"], error)

    def test_bad_arguments(self):
        target = ("--pci-bdf", "0000:01:00.0")
        for args in ((), ("--pci-bdf", "1:0.0"), (*target, "--max"), (*target, "--max", "0"), (*target, "--max", "257"),
                     (*target, "--buffers", "65"), (*target, "--size", "720"), (*target, "--size", "720x"),
                     (*target, "--size", "720x576x"), (*target, "--ballast-mib", "-1"), (*target, "--other", "1")):
            with self.subTest(args=args):
                self.assertEqual(self.run_probe(*args).returncode, 2)


if __name__ == "__main__":
    unittest.main()
