import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/summarize_original_live_init.py"


class LiveInitSummaryTest(unittest.TestCase):
    def test_repeated_trace_errors_survive_a_retry_and_incomplete_api_call(self):
        enter = {"kind": "cuda_enter", "tid": 1, "name": "cuInit"}
        leave = {**enter, "kind": "cuda_leave", "result": 0}
        trace_error = "instruction trace error code 9: synthetic overflow\n"
        marker = "fixture 12.345678: call 10 _nv000001rm+0x1 ([kernel]) => 20 callee+0x0\n"

        for first_result, expected in ((7, False), (0, None)):
            with self.subTest(first_result=first_result), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                events = [enter, {**leave, "result": first_result}, enter, leave, enter]
                (root / "rea-evidence-bundle.json").write_text(json.dumps({"records": [{
                    "operation": "frida_session_status",
                    "normalized_result": {
                        "messages": [{"payload": event} for event in events],
                        "messages_truncated": False,
                    },
                }]}))
                (root / "overflow-aware-init-calls.txt").write_text(
                    trace_error + marker + trace_error + marker + trace_error
                )
                subprocess.run([sys.executable, str(SCRIPT), str(root)],
                               check=True, capture_output=True, timeout=10)
                timeline = json.loads((root / "live-initialization-timeline.json").read_text())

                self.assertIs(timeline["api_success"], expected)
                self.assertEqual(timeline["errors"], {"code 9: synthetic overflow": 3})
                self.assertEqual([event["overflow_barriers_before"] for event in timeline["events"]], [1, 2])
                self.assertEqual([marker["observed_source_callsites"] for marker in timeline["markers"]], [2])
