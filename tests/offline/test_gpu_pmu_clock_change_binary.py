#!/usr/bin/env python3
"""Check the GV100 PMU clock-change request vectors and reject protocol mutations."""
import ast
import contextlib
import copy
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from struct import unpack_from
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))

import check_gpu_pmu_clock_change_binary as oracle
from _gpu_pmu_oracle_check import write_or_check_json


class ClockChangeOracleTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.report = json.loads(oracle.REPORT.read_text())

    def test_no_elidable_asserts(self):
        tree = ast.parse(Path(oracle.__file__).read_text())
        self.assertEqual([n.lineno for n in ast.walk(tree) if isinstance(n, ast.Assert)], [])

    def test_checked_in_frames_callbacks_and_statuses(self):
        self.assertEqual((self.report["chip_hal"], self.report["rm_hal"], int(self.report["falcon_ready_offset"], 16), len(bytes.fromhex(self.report["original_sha256"]))), ("0x23", 2, oracle.READY_OFFSET, 32))
        self.assertEqual((set(self.report["functions"]), self.report["transport"], self.report["queue_post"], self.report["transport_tail"]), (set(oracle.OFFSETS), oracle.TRANSPORT, oracle.QUEUE_POST, [0, 0, 1]))
        for name, offset in oracle.OFFSETS.items():
            self.assertEqual(int(self.report["functions"][name]["text_offset"], 16), offset)
        pause, commit = self.report["functions"]["_nv020700rm"], self.report["functions"]["_nv020896rm"]
        self.assertEqual((pause["rpc_bytes"], set(pause["requests_hex"])), (0x20, set(oracle.PAUSE_REQUESTS)))
        for label, (resume, hold_bit) in oracle.PAUSE_REQUESTS.items():
            oracle.check_pause_request(bytes.fromhex(pause["requests_hex"][label]), resume, hold_bit)
        self.assertEqual(pause["return_status"], {"not_ready": 0, "controllers_disabled": 0, "success": 0, "transport_error": 0x65})
        raw = bytes.fromhex(commit["request_hex"])
        oracle.check_commit_request(raw)
        self.assertEqual((commit["rpc_bytes"], raw[0x10], unpack_from("<III", raw, 0x14), unpack_from("<III", raw, 0x20), raw[0xA4], unpack_from("<III", raw, 0xA8), unpack_from("<III", raw, 0xC0)), (0xD8, 2, (0x1, 1_380_000, 0), (0x100000, 1_312_500, 0), 2, (0, 806_250, 750_000), (1, 850_000, 850_000)))
        self.assertEqual(commit["queued_callback"], {"not_ready": "_nv020872rm", "no_queued_clocks": "_nv020879rm", "success": "_nv020879rm", "transport_error": "_nv020872rm"})
        self.assertEqual(commit["return_status"], {"not_ready": 0x55, "no_queued_clocks": 0, "success": 0, "transport_error": 0x65})

    def test_each_request_byte_is_checked(self):
        pause = self.report["functions"]["_nv020700rm"]["requests_hex"]
        cases = [(f"_nv020700rm:{k}", pause[k], oracle.check_pause_request, v) for k, v in oracle.PAUSE_REQUESTS.items()]
        cases.append(("_nv020896rm", self.report["functions"]["_nv020896rm"]["request_hex"], oracle.check_commit_request, ()))
        for label, hex_frame, checker, args in cases:
            original = bytes.fromhex(hex_frame)
            for offset in range(len(original)):
                with self.subTest(case=label, offset=offset):
                    changed = bytearray(original)
                    changed[offset] ^= 1
                    with self.assertRaisesRegex(AssertionError, "unexpected"):
                        checker(bytes(changed), *args)

    def test_cli_modes_and_help_without_capture(self):
        with contextlib.redirect_stdout(io.StringIO()), patch.object(oracle, "capture", side_effect=AssertionError("capture called")), self.assertRaises(SystemExit) as help_exit:
            oracle.main(["--help"])
        self.assertEqual(help_exit.exception.code, 0)
        tampered = copy.deepcopy(self.report)
        tampered["functions"]["_nv020896rm"]["request_hex"] = "ff" + tampered["functions"]["_nv020896rm"]["request_hex"][2:]
        with tempfile.TemporaryDirectory() as temp, contextlib.redirect_stdout(io.StringIO()) as out:
            path = Path(temp) / "oracle.json"
            write_or_check_json(path, tampered, check=False)
            with patch.object(oracle, "REPORT", path), patch.object(oracle, "capture", return_value=self.report):
                with self.assertRaisesRegex(SystemExit, "report drift detected"):
                    oracle.main(["--check"])
                self.assertEqual(json.loads(path.read_text()), tampered)
                oracle.main(["--write"])
                oracle.main(["--check"])
            self.assertEqual(json.loads(path.read_text()), self.report)
            self.assertIn("Verified 2 stock", out.getvalue())


if __name__ == "__main__":
    unittest.main()
