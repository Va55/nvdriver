import json
from pathlib import Path
import runpy
import tempfile
import unittest

from test_summarize_native_hello_optimized import EXPECTED, SCRIPT


class CudaStatusTests(unittest.TestCase):
    def test_failed_cuda_call_overrides_successful_workload_stdout(self):
        main = runpy.run_path(str(SCRIPT))["main"]
        events = [
            {"kind": kind, "name": name, "tid": 42,
             "result": int(kind == "cuda_leave" and name == "cuCtxSynchronize")}
            for name in EXPECTED for kind in ("cuda_enter", "cuda_leave")
        ]
        events.append({"kind": "stdout", "text": json.dumps({
            "passed": True, "verified_words": 64, "context_destroyed": True,
        })})
        with tempfile.TemporaryDirectory() as tmp:
            capture = Path(tmp) / "capture.json"
            output = Path(tmp) / "summary.json"
            capture.write_text(json.dumps({
                "evidence_id": "synthetic",
                "normalized_result": {
                    "state": "detached", "cleanup_error": None, "messages_truncated": False,
                    "messages": [{"type": "send", "payload": event} for event in events],
                },
            }))
            with self.assertRaisesRegex(SystemExit, "a CUDA call failed"):
                main([str(capture), str(output)])
            self.assertFalse(output.exists())
