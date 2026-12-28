#!/usr/bin/env python3
"""Unit tests for tools/oracle_coverage.py."""
from __future__ import annotations

import sys
import types
import unittest
from unittest.mock import patch
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))

import oracle_coverage as oc  # noqa: E402


SAMPLE_OBJDUMP = """
0000000000001000 <_nv012345rm>:
    1000:	85 ff                	test   %edi,%edi
    1002:	74 08                	je     100c <_nv012345rm+0xc>
    1004:	b8 01 00 00 00       	mov    $0x1,%eax
    1009:	c3                   	ret
    100c:	b8 56 00 00 00       	mov    $0x56,%eax
    1011:	c3                   	ret
"""


class OracleCoverageTests(unittest.TestCase):
    def test_executed_functions_keeps_overlaps_but_excludes_end_addresses(self) -> None:
        functions = [(30, 2, "gap"), (10, 10, "outer"), (12, 4, "inner"), (20, 0, "point")]
        self.assertEqual(oc.executed_functions(functions, {13, 20, 32}), ["inner", "outer", "point"])
        self.assertEqual(oc.executed_functions(functions, set()), [])

    def test_parse_and_compute_basic_block_coverage(self) -> None:
        fns = oc.parse_objdump_functions(SAMPLE_OBJDUMP, base_addr=0x10000000)
        self.assertIn("_nv012345rm", fns)
        insns = fns["_nv012345rm"]
        self.assertEqual(len(insns), 6)

        blocks = oc.build_basic_blocks(insns)
        # 3 blocks: [1000..1002], [1004..1009], [100c..1011]
        self.assertEqual(len(blocks), 3)

        # Simulate executing only the non-zero path (skipping 0x1000100c..0x10001011).
        executed = {0x10001000, 0x10001002, 0x10001004, 0x10001009}
        cov = oc.compute_function_coverage("_nv012345rm", insns, executed)
        self.assertEqual(cov["total_insns"], 6)
        self.assertEqual(cov["covered_insns"], 4)
        self.assertEqual(cov["total_bbs"], 3)
        self.assertEqual(cov["covered_bbs"], 2)
        self.assertEqual(len(cov["uncovered_blocks"]), 1)
        self.assertEqual(cov["uncovered_blocks"][0]["start"], "0x1000100c")

    def test_wrapped_bytes_excluded_and_shared_tail_split_with_base_addr(self) -> None:
        asm = """
0000000000001000 <f>:
    1000:\t48 b8 01 02 03 04 05 \tmovabs $0x807060504030201,%rax
    1007:\t06 07 08
    1002:\t74 03                \tje     1007 <f+0x7>
    1004:\t83 c0 01             \tadd    $0x1,%eax
    1007:\tc3                   \tret
"""
        fns = oc.parse_objdump_functions(asm, base_addr=0x10000000)
        insns = fns["f"]
        # Wrapped byte line at 1007 (no instruction column) must not be counted.
        self.assertEqual(len(insns), 4)
        blocks = oc.build_basic_blocks(insns)
        # [1000..1002], [1004], [1007]
        self.assertEqual(len(blocks), 3)
        cov = oc.compute_function_coverage("f", insns, {0x10001000, 0x10001002, 0x10001007})
        self.assertEqual(cov["bb_coverage_pct"], 66.67)
        self.assertEqual(len(cov["uncovered_blocks"]), 1)
        self.assertEqual(cov["uncovered_blocks"][0]["start"], "0x10001004")

    def test_profiling_failure_restores_hooks_and_preserves_oracle_error(self) -> None:
        class Emulator:
            def __init__(self):
                self.coverage = False

            def enable_coverage(self):
                self.coverage = True

            def call(self):
                return self.coverage

            def reset(self):
                pass

            def executed_addresses(self):
                raise ValueError("coverage read failed")

        hooks = (Emulator.__init__, Emulator.reset, Emulator.call)
        argv = sys.argv
        for fail_script in (False, True):
            with self.subTest(fail_script=fail_script):
                def run(*args, _fail_script=fail_script, **kwargs):
                    self.assertTrue(Emulator().call())
                    if _fail_script:
                        raise RuntimeError("oracle failed")

                rbe = types.SimpleNamespace(Emulator=Emulator)
                expected = (RuntimeError, "oracle failed") if fail_script else (ValueError, "coverage read failed")
                with (
                    patch.dict(sys.modules, {"rmapi_binary_emulator": rbe}),
                    patch.object(oc.runpy, "run_path", side_effect=run),
                    self.assertRaisesRegex(*expected),
                ):
                    oc.profile_oracle_script(Path("oracle.py"))
                self.assertEqual((Emulator.__init__, Emulator.reset, Emulator.call), hooks)
                self.assertIs(sys.argv, argv)
                self.assertFalse(Emulator().call())

    def test_nonzero_system_exit_and_no_emulator_error_propagate(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            script = Path(tmp) / "fail_oracle.py"
            script.write_text("import sys; sys.exit(2)\n")
            # Exercise two calls in the same interpreter. Replacing sys.modules
            # during the first Unicorn import breaks ctypes on Python 3.14.
            rc = oc.main([str(script)])
            self.assertEqual(rc, 2)

            noop_script = Path(tmp) / "noop_oracle.py"
            noop_script.write_text("pass\n")
            rc2 = oc.main([str(noop_script)])
            self.assertEqual(rc2, 1)


if __name__ == "__main__":
    unittest.main()
