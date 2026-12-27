"""Exercise the recorded trace CLI using synthetic files only."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[2] / "tools" / "analyze_mmiotrace.py"
SUBPROCESS_TIMEOUT = 30


class RecordedResourceTests(unittest.TestCase):
    def test_kernel_loss_marker_breaks_sequences_without_changing_phase(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            resources = root / "resource"
            resources.write_text("0x1000 0x1fff 0x200\n")
            trace = root / "trace"
            trace.write_text(
                "MARK 1.0 start\n"
                "R 4 1.1 1 0x1004 0x7 0x0 1\n"
                "MARK 0.000000 Lost 12 events.\n"
                "W 4 1.2 1 0x1008 0x9 0x0 1\n"
                "R 4 1.3 1 0x1004 0x7 0x0 1\n"
                "W 4 1.4 1 0x1008 0x9 0x0 1\n"
                "MARK 0.000000 Lost 3 events.\n"
            )
            cmd = [sys.executable, str(SCRIPT), str(trace), "--pci", "0000:00:00.0",
                   "--resource-file", str(resources)]
            summary = json.loads(subprocess.check_output(cmd, timeout=SUBPROCESS_TIMEOUT))
            hits = json.loads(
                subprocess.check_output(cmd + ["--find", "r:4 w:8:9"], timeout=SUBPROCESS_TIMEOUT)
            )["hits"]
            with self.subTest("sequence"):
                self.assertEqual([hit["bar0_access_index"] for hit in hits], [2])
            with self.subTest("phase"):
                self.assertEqual(list(summary["phases"]), ["start"])
                self.assertEqual(summary["phases"]["start"]["writes"], {"PMC": 2})
            with self.subTest("lost events"):
                self.assertEqual(summary["reported_lost_events"], 15)

    def test_summarize_and_find_use_the_supplied_resource_map(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            resources = root / "resource"
            resources.write_text("0x1000 0x1fff 0x200\n")
            trace = root / "trace"
            trace.write_text(
                "MARK 1.0 synthetic-phase\n"
                "R 4 1.1 1 0x1004 0x7 0x0 1\n"
                "W 4 1.2 1 0x1008 0x9 0x0 1\n"
            )
            command = [
                sys.executable, str(SCRIPT), str(trace), "--pci", "0000:00:00.0",
                "--resource-file", str(resources),
            ]
            summary = subprocess.run(
                command, capture_output=True, text=True, check=False, timeout=SUBPROCESS_TIMEOUT
            )
            self.assertEqual(summary.returncode, 0, summary.stderr)
            output = json.loads(summary.stdout)
            self.assertEqual(output["bars"], ["BAR0 0x1000-0x1fff"])
            phase = output["phases"]["synthetic-phase"]
            self.assertEqual(phase["reads"], {"PMC": 1})
            self.assertEqual(phase["first_writes"], {"PMC": ["000008=00000009"]})
            matches = subprocess.run(
                command + ["--find", "r:4 w:8:9"],
                capture_output=True,
                text=True,
                check=False,
                timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(matches.returncode, 0, matches.stderr)
            hits = json.loads(matches.stdout)["hits"]
            self.assertEqual(hits, [{
                "bar0_access_index": 0, "phase": "synthetic-phase",
                "values": ["00000007", "00000009"],
            }])


if __name__ == "__main__":
    unittest.main()
