"""The saved-workload checks must hold under normal and optimized Python."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[2] / "tools" / "summarize_native_hello.py"
EXPECTED = [
    "cuInit", "cuDeviceGetByPCIBusId", "cuCtxCreate_v2", "cuModuleLoad",
    "cuMemAlloc_v2", "cuMemsetD8_v2", "cuLaunchKernel", "cuCtxSynchronize",
    "cuMemcpyDtoH_v2", "cuMemFree_v2", "cuModuleUnload", "cuCtxDestroy_v2",
]


class NativeHelloOptimizedTests(unittest.TestCase):
    def summarize(self, *, truncated=False, workload_passed=True, ioctl_events=(), edit_cuda=None):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            capture, output = root / "capture.json", root / "output.json"
            events = [
                {"kind": kind, "name": name, "tid": 42, "result": 0}
                for name in EXPECTED
                for kind in ("cuda_enter", "cuda_leave")
            ]
            if edit_cuda is not None:
                edit_cuda(events)
            events += [{"kind": "stdout", "text": json.dumps({
                "passed": workload_passed, "verified_words": 64, "context_destroyed": True,
            })}]
            events.extend(ioctl_events)
            capture.write_text(json.dumps({
                "evidence_id": "fixture",
                "normalized_result": {
                    "state": "detached", "cleanup_error": None, "messages_truncated": truncated,
                    "source_sha256": "fixture", "messages": [
                        {"type": "send", "payload": event} for event in events
                    ],
                },
            }))
            result = subprocess.run([
                sys.executable, "-O", str(SCRIPT), str(capture), str(output),
            ], capture_output=True, text=True, check=False, timeout=60)
            return result, output.read_text() if output.exists() else None

    def test_optimized_python_rejects_bad_captures(self):
        for options, reason in (
            ({"truncated": True}, "messages were truncated"),
            ({"workload_passed": False}, "CUDA workload did not verify all 64 words"),
        ):
            with self.subTest(options=options):
                result, output = self.summarize(**options)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(reason, result.stderr)
                self.assertIsNone(output)

    def test_optimized_python_accepts_complete_capture(self):
        result, output = self.summarize()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(json.loads(output)["captured_workload_passed"])

    def test_rejects_incomplete_or_mixed_cuda_events(self):
        for edit in (
            lambda events: events.pop(0),
            lambda events: events.append(events[0].copy()),
            lambda events: events[1].update(tid=43),
            lambda events: [event.update(tid=43) for event in events[2:4]],
        ):
            with self.subTest(edit=edit):
                result, output = self.summarize(edit_cuda=edit)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("CUDA entry/exit", result.stderr)
                self.assertIsNone(output)

    def test_rm_status_is_distinct_from_the_ioctl_result(self):
        for request, size, key_offset, status_offset, collection in (
            (0xc030462b, 48, 12, 40, "resource_classes"),
            (0xc020462a, 32, 8, 28, "control_commands"),
        ):
            with self.subTest(collection=collection):
                wrapper = bytearray(size)
                wrapper[key_offset] = 0x80
                call = {"request": request, "result": 0, "before": wrapper.hex(), "after": wrapper.hex()}
                wrapper[status_offset] = 0x56
                result, output = self.summarize(ioctl_events=[
                    call, dict(call, after=wrapper.hex()), dict(call, result=-1), dict(call, after=None),
                ])
                self.assertEqual(result.returncode, 0, result.stderr)
                outcomes = json.loads(output)[collection][0]["outcomes"]
                self.assertEqual({(v["ioctl_result"], v["rm_status"]): v["count"] for v in outcomes},
                                 {(0, "0x0"): 1, (0, "0x56"): 1, (-1, None): 1, (0, None): 1})


if __name__ == "__main__":
    unittest.main()
