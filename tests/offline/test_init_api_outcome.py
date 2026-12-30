"""Summarize synthetic saved API events without a live capture."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[2] / "tools" / "summarize_original_live_init.py"
SUBPROCESS_TIMEOUT = 60
ENTER = {"kind": "cuda_enter", "tid": 1, "name": "cuInit"}
LEAVE = {"kind": "cuda_leave", "tid": 1, "name": "cuInit", "result": 0}


def _run_script(root: Path, *args: str, check: bool = False) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(SCRIPT), str(root), *args],
        capture_output=True,
        text=True,
        check=check,
        timeout=SUBPROCESS_TIMEOUT,
    )


class InitApiOutcomeTests(unittest.TestCase):
    def test_select_a_specific_status_snapshot_in_a_shared_bundle(self):
        def snapshot(evidence_id, events):
            return {"operation": "frida_session_status", "evidence_id": evidence_id,
                    "normalized_result": {"messages_truncated": False,
                                          "messages": [{"payload": event} for event in events]}}

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "overflow-aware-init-calls.txt").touch()
            bundle = {"records": [snapshot("early", [ENTER]), snapshot("final", [ENTER, LEAVE])]}
            (root / "rea-evidence-bundle.json").write_text(json.dumps(bundle))
            ambiguous = _run_script(root)
            self.assertNotEqual(ambiguous.returncode, 0)
            self.assertIn("--frida-evidence-id", ambiguous.stderr)
            self.assertFalse((root / "live-initialization-timeline.json").exists())
            wrong = _run_script(root, "--frida-evidence-id", "missing")
            self.assertNotEqual(wrong.returncode, 0)
            self.assertIn("missing", wrong.stderr)
            _run_script(root, "--frida-evidence-id", "final", check=True)
            timeline = json.loads((root / "live-initialization-timeline.json").read_text())
            self.assertIs(timeline["api_success"], True)
            self.assertEqual(timeline["rea_evidence"][0], "final")

    def outcome(self, events, *, truncated=False):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            messages = [{"payload": event} for event in events]
            (root / "rea-evidence-bundle.json").write_text(json.dumps({
                "records": [{
                    "operation": "frida_session_status",
                    "evidence_id": "synthetic-evidence",
                    "normalized_result": {
                        "messages": messages,
                        "messages_truncated": truncated,
                    },
                }],
            }))
            (root / "overflow-aware-init-calls.txt").touch()
            result = _run_script(root)
            self.assertEqual(result.returncode, 0, result.stderr)
            return json.loads((root / "live-initialization-timeline.json").read_text())["api_success"]

    def test_unknown_without_completed_calls(self):
        self.assertIsNone(self.outcome([ENTER]))

    def test_unknown_with_a_truncated_capture(self):
        self.assertIsNone(self.outcome([ENTER, LEAVE], truncated=True))

    def test_unknown_when_a_return_cannot_be_paired(self):
        self.assertIsNone(self.outcome([ENTER, {**LEAVE, "tid": 2}]))

    def test_observed_failure_survives_incomplete_capture(self):
        self.assertIs(self.outcome([ENTER, {**LEAVE, "result": 7}], truncated=True), False)

    def test_invalid_call_identity_cannot_supply_a_status(self):
        for identity in ({"tid": None}, {"tid": True}, {"name": ""}, {"name": []}):
            with self.subTest(identity=identity):
                self.assertIsNone(self.outcome([ENTER, LEAVE, {**LEAVE, **identity, "result": 999}]))
                self.assertIsNone(self.outcome([{**ENTER, **identity}, {**LEAVE, **identity}]))

    def test_complete_success(self):
        self.assertIs(self.outcome([ENTER, LEAVE]), True)


if __name__ == "__main__":
    unittest.main()
