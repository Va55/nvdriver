#!/usr/bin/env python3
"""Check the GV100 clock preparation vectors and reject protocol mutations."""
import copy
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))

import check_gpu_pmu_clock_prepare_binary as oracle
from _gpu_pmu_oracle_check import write_or_check_json


class ClockPrepareOracleTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.report = json.loads(oracle.REPORT.read_text())

    def test_checked_in_frames_and_statuses(self):
        self.assertEqual(set(self.report["functions"]), set(oracle.FUNCTIONS))
        self.assertEqual(self.report["transport_words"], [32, 0, 0, 1])
        for name, (offset, selector, control) in oracle.FUNCTIONS.items():
            with self.subTest(function=name):
                row = self.report["functions"][name]
                self.assertEqual(int(row["text_offset"], 16), offset)
                oracle.check_request(bytes.fromhex(row["request_hex"]), selector, control)
                self.assertEqual(row["return_status"], {"not_ready": 0, "success": 0, "transport_error": 0x65})

    def test_each_request_byte_is_checked(self):
        for name, (_, selector, control) in oracle.FUNCTIONS.items():
            original = bytes.fromhex(self.report["functions"][name]["request_hex"])
            for offset in range(len(original)):
                with self.subTest(function=name, offset=offset):
                    changed = bytearray(original)
                    changed[offset] ^= 1
                    with self.assertRaisesRegex(AssertionError, "unexpected request"):
                        oracle.check_request(changed, selector, control)

    def test_check_mode_rejects_tampered_selector_without_writing(self):
        report = copy.deepcopy(self.report)
        row = report["functions"]["_nv020697rm"]
        changed = bytearray.fromhex(row["request_hex"])
        changed[0x10] = 1
        row["request_hex"] = changed.hex()
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "oracle.json"
            write_or_check_json(path, report, check=False)
            with (
                patch.object(oracle, "REPORT", path),
                patch.object(oracle, "capture", return_value=self.report),
                self.assertRaisesRegex(SystemExit, "report drift detected"),
            ):
                oracle.main(["--check"])
            self.assertEqual(json.loads(path.read_text()), report)


if __name__ == "__main__":
    unittest.main()
