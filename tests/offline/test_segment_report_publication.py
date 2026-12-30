"""Check segment attribution and report publication using synthetic inputs."""
import importlib.util
import io
from contextlib import redirect_stderr, redirect_stdout
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

SCRIPT = Path(__file__).resolve().parents[2] / "tools" / "map_trace_segments.py"
SPEC = importlib.util.spec_from_file_location("map_trace_segments", SCRIPT)
TOOL = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(TOOL)


class SegmentReportPublicationTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.report = self.root / "segments.json"
        self.report.write_text('{"segments": [], "problems": []}\n')

    def run_tool(self, fresh, *args):
        stdout, stderr = io.StringIO(), io.StringIO()
        with (
            patch.object(TOOL, "build", side_effect=fresh if callable(fresh) else None, return_value=fresh),
            patch.object(TOOL, "ROOT", self.root),
            patch.object(TOOL, "REPORT", self.report),
            patch.object(sys, "argv", [str(SCRIPT), *args]),
            redirect_stdout(stdout),
            redirect_stderr(stderr),
        ):
            return TOOL.main(), stdout.getvalue(), stderr.getvalue()

    def test_bad_input_keeps_existing_report(self):
        old = self.report.read_bytes()
        status, stdout, stderr = self.run_tool({"segments": [], "problems": ["anchor mismatch"]})
        self.assertEqual(status, 1)
        self.assertIn("anchor mismatch", stderr)
        self.assertNotIn("wrote", stdout)
        self.assertEqual(self.report.read_bytes(), old)

    def test_check_does_not_call_bad_report_up_to_date(self):
        bad = {"segments": [], "problems": ["anchor mismatch"]}
        self.report.write_text(json.dumps(bad))
        status, stdout, stderr = self.run_tool(bad, "--check")
        self.assertEqual(status, 1)
        self.assertIn("anchor mismatch", stderr)
        self.assertNotIn("up to date", stdout)

    def test_full_trace_timeout_keeps_existing_report(self):
        trace = self.root / "full.trace"
        trace.touch()
        old = self.report.read_bytes()

        def build():
            return {"segments": [], "problems": [], "bars": TOOL.other_bars()}

        def timeout(command, **kwargs):
            raise subprocess.TimeoutExpired(command, kwargs["timeout"])

        with (
            patch.object(TOOL, "FULL_TRACE", trace),
            patch.object(TOOL.subprocess, "run", side_effect=timeout),
        ):
            status, stdout, stderr = self.run_tool(build)
        self.assertEqual(status, 1)
        self.assertIn(str(trace), stderr)
        self.assertNotIn("wrote", stdout)
        self.assertEqual(self.report.read_bytes(), old)

    def test_valid_input_publishes_and_verifies_report(self):
        fresh = {"segments": [{"id": 1}], "problems": []}
        status, _, _ = self.run_tool(fresh)
        self.assertEqual(status, 0)
        self.assertEqual(json.loads(self.report.read_text()), fresh)
        status, stdout, _ = self.run_tool(fresh, "--check")
        self.assertEqual(status, 0)
        self.assertIn("up to date", stdout)

    def build_segments(self, first_segment_end, last_line="W 200 1 3.0"):
        trace = self.root / "bar0.txt"
        trace.write_text(f"W 200 1 {first_segment_end}\nMARK 0 Lost 1\n{last_line}\n")
        segments = [TOOL.seg(line, "stage", "engine", "description", TOOL.I, "fixture")
                    for line in (1, 2)]
        accesses = [(time, "BAR2", kind, 0, 4, 0) for time, kind in ((2.5, "R"), (3.0, "W"))]
        with (
            patch.multiple(TOOL, ROOT=self.root, TRACE=trace, FIRST_LINE=1, SEGMENTS=segments,
                           ANCHORS=[], SYMBOLS=self.root / "missing", PACK=self.root / "missing"),
            patch.object(TOOL, "other_bars", return_value=accesses),
        ):
            return TOOL.build()

    def test_bar_boundary_is_inclusive_only_in_the_following_segment(self):
        first, second = self.build_segments(2.0)["segments"]
        self.assertEqual(first["last_line"], 1)
        self.assertEqual(second["lost_markers"], [{"line": 2, "text": "Lost 1"}])
        self.assertEqual(first["other_bars"]["counts"], {"BAR2 R": 1})
        self.assertEqual(second["other_bars"]["counts"], {"BAR2 W": 1})

    def test_equal_or_reversed_bar_boundary_is_reported_as_ambiguous(self):
        for timestamp in (3.0, 3.5):
            with self.subTest(timestamp=timestamp):
                problems = self.build_segments(timestamp)["problems"]
                self.assertIn("ambiguous BAR1/BAR2 timestamps between segments 1 and 2", problems)

    def test_trailing_segment_without_timed_access_is_reported(self):
        problems = self.build_segments(2.0, last_line="MARK 0 Lost 1")["problems"]
        self.assertIn("segment at 2 has no accesses", problems)
        self.assertIn("BAR2 page-table fill is missing from the BAR0 transcript", problems)

    def test_empty_transcript_is_reported(self):
        trace = self.root / "empty.txt"
        trace.touch()
        with patch.object(TOOL, "TRACE", trace):
            self.assertEqual(TOOL.build()["problems"], ["BAR0 transcript is empty"])


if __name__ == "__main__":
    unittest.main()
