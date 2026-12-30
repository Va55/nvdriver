"""Synthetic CLI coverage for architecture evidence in saved inventories."""

import io
import json
import sys
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

from tools import arch_gate


class TestArchGateEvidence(unittest.TestCase):
    def test_cli_rejects_matching_evidence_in_the_wrong_register(self):
        cases = (
            ("--expect-arch", "0x10", "000a00", "000000", "10800000", "140100a1",
             "arch 14 is not the expected 10"),
            ("--expect-boot0-chip", "0x108", "000000", "000a00", "108120a1", "117120a1",
             "PMC_BOOT_0 chipset 0x117 differs from 0x108"),
        )
        for flag, expected, key, wrong_key, matching, mismatched, reason in cases:
            for inventory, diagnostic in (
                ({wrong_key: matching}, f"the inventory has no {key}"),
                ({wrong_key: matching, key: mismatched}, reason),
            ):
                with self.subTest(flag=flag, inventory=inventory):
                    output = io.StringIO()
                    argv = ["arch_gate.py", "mock.json", flag, expected]
                    report = json.dumps({"inventory": inventory})
                    with patch.object(Path, "read_text", return_value=report), \
                            patch.object(sys, "argv", argv), redirect_stdout(output):
                        with self.assertRaises(SystemExit) as exit_status:
                            arch_gate.main()
                    self.assertEqual(exit_status.exception.code, 1)
                    verdict = json.loads(output.getvalue())
                    self.assertIs(verdict["passed"], False)
                    self.assertIn(diagnostic, verdict["reason"])
