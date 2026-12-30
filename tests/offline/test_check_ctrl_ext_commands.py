#!/usr/bin/env python3
"""Offline tests for the control-batch uniqueness gate."""

from __future__ import annotations

import contextlib
import io
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]

with mock.patch.object(sys, "path", [str(ROOT / "tools"), *sys.path]):
    import check_ctrl_ext_commands as gate

TESTS_FILE = "use super::*;\n\n#[test]\nfn dispatches() {}\n"


def _capture_gate() -> tuple[int, str, str]:
    """Run the gate; return its exit code, stdout and stderr."""
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = gate.main()
    return code, out.getvalue(), err.getvalue()


class CheckCtrlExtCommandsTests(unittest.TestCase):
    def run_gate(self, files: dict[str, str]) -> tuple[int, str, str]:
        """Run the gate over `files` instead of the repository's batches."""
        with tempfile.TemporaryDirectory() as directory:
            for name, text in files.items():
                (Path(directory) / name).write_text(text, encoding="utf-8")
            with mock.patch.object(gate, "RMAPI", Path(directory)):
                return _capture_gate()

    def test_repository_batches_pass(self) -> None:
        code, _, err = _capture_gate()
        self.assertEqual((code, err), (0, ""))

    def test_unit_test_files_are_not_batches(self) -> None:
        code, out, err = self.run_gate(
            {
                "ctrl_ext.rs": "pub const CMD_A: u32 = 0x2080_0001;\n",
                "ctrl_ext3.rs": "const CMD_B: u32 = 0x2080_0002;\n",
                "ctrl_ext3_tests.rs": TESTS_FILE,
            }
        )
        self.assertEqual((code, err), (0, ""))
        self.assertEqual(out, "2 command IDs across 2 batches, all unique\n")

    def test_batch_without_commands_fails(self) -> None:
        code, _, err = self.run_gate(
            {
                "ctrl_ext.rs": "const CMD_A: u32 = 1;\n",
                "ctrl_ext11.rs": TESTS_FILE,
            }
        )
        self.assertEqual(code, 1)
        self.assertIn("ctrl_ext11.rs: no CMD_* declarations found", err)

    def test_only_unit_test_files_fails(self) -> None:
        code, _, err = self.run_gate({"ctrl_ext3_tests.rs": TESTS_FILE})
        self.assertEqual(code, 1)
        self.assertIn("no ctrl_ext*.rs batches", err)

    def test_duplicate_value_across_batches_fails(self) -> None:
        code, _, err = self.run_gate(
            {
                "ctrl_ext.rs": "const CMD_A: u32 = 0x10;\n",
                "ctrl_ext2.rs": "const CMD_B: u32 = 16;\n",
            }
        )
        self.assertEqual(code, 1)
        self.assertIn("duplicate command value 0x00000010", err)

    def test_duplicate_name_across_batches_fails(self) -> None:
        code, _, err = self.run_gate(
            {
                "ctrl_ext.rs": "const CMD_A: u32 = 1;\n",
                "ctrl_ext2.rs": "const CMD_A: u32 = 2;\n",
            }
        )
        self.assertEqual(code, 1)
        self.assertIn("duplicate command name CMD_A", err)

    def test_unsupported_declaration_fails(self) -> None:
        for declaration in (
            "const CMD_A: u32 = BASE | 1;\n",
            "const CMD_A: u64 = 1;\n",
            "const CMD_A: u32 = 0x1_0000_0000;\n",
        ):
            with self.subTest(declaration=declaration):
                code, _, err = self.run_gate({"ctrl_ext.rs": declaration})
                self.assertEqual(code, 1)
                self.assertIn("ctrl_ext.rs:1: CMD_A", err)


if __name__ == "__main__":
    unittest.main()
