#!/usr/bin/env python3
"""tools/run_hardware_first_open.py: a refused release, and the verdict on Maxwell and Pascal.

That verdict follows the driver's own notes. The kernel log lines are those of runs on real
cards (GP100: `000a00` 130a1000 and the notes of the pre-GSP start). Device and process I/O is
the fixture of tests/first-open-verdict.
"""
import ast
import errno
import importlib.util
import json
from pathlib import Path
import re
import subprocess
import unittest

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location(
    "first_open_verdict_runner", ROOT / "tests/first-open-verdict/test_runner.py")
RUNNER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(RUNNER)

GP100 = "130a1000"
LEVEL_0 = ("4c470001 0000001d", "4c470002 00000001")
LEVEL_1 = LEVEL_0 + ("4c470005 0000000a", "4c470003 0010a000", "4c470006 00000300",
                     "4c470004 00180000", "4c470002 00000002")


def first_open(boot42, notes, bringup=0, **arguments):
    prefix = "nvidia_rs 0000:ee:00.0: "
    log = "".join(f"{prefix}{line}\n" for line in (
        f"inventory 000a00 {boot42}", *(f"bringup note {note}" for note in notes)))
    arguments.setdefault("open_errno", errno.EOPNOTSUPP)
    return RUNNER.FirstOpenVerdict().exercise(bringup=bringup, log=log, **arguments)


class PreGspFirstOpen(unittest.TestCase):
    def test_a_p100_passes_levels_0_and_1(self):
        report = first_open(GP100, LEVEL_0)
        self.assertTrue(report["passed"], report["error"])
        self.assertEqual(report["pre_gsp_start"], {"hal_index": "0000001d", "stage": "00000001"})
        report = first_open(GP100, LEVEL_1, bringup=1)
        self.assertTrue(report["passed"], report["error"])
        self.assertEqual(report["pre_gsp_start"], {
            "hal_index": "0000001d", "stage": "00000002", "firmware_records": "0000000a",
            "acr_falcon": "0010a000", "acr_mailbox0": "00000300", "fecs_context_size": "00180000"})

    def test_a_level_above_1_is_not_a_pass(self):
        for level in range(2, 10):
            with self.subTest(level=level):
                report = first_open(GP100, LEVEL_1, bringup=level)
                self.assertFalse(report["passed"])
                self.assertIn(f"level {level} does not exist on this chip", report["error"])

    def test_a_start_that_did_not_get_there_is_not_a_pass(self):
        for notes, bringup, reason in (
                ((), 0, "HAL index None"),
                (("4c470001 0000001e", "4c470002 00000001"), 0, "not this chip's 0000001d"),
                (LEVEL_0[:1], 0, "the last stage is None"),
                (LEVEL_0, 1, "the last stage is 00000001, not 00000002"),
                (LEVEL_1, 0, "the last stage is 00000002, not 00000001")):
            with self.subTest(notes=notes, bringup=bringup):
                report = first_open(GP100, notes, bringup=bringup)
                self.assertFalse(report["passed"])
                self.assertIn(reason, report["error"])

    def test_runtime_mode_has_no_stage_to_end_at(self):
        notes = LEVEL_1 + ("4c470002 00000003",)
        self.assertTrue(first_open(GP100, notes, runtime=True, open_errno=None)["passed"])
        self.assertFalse(first_open(GP100, (), runtime=True, open_errno=None)["passed"])

    def test_other_cards_with_a_recorded_level_0(self):
        for boot42, hal_index in (("117a2030", "00000018"), ("132a1000", "0000001e")):  # GM107, GP102
            with self.subTest(boot42=boot42):
                notes = (f"4c470001 {hal_index}", "4c470002 00000001")
                self.assertTrue(first_open(boot42, notes)["passed"])

    def test_a_v100_is_judged_as_before(self):
        for level in range(8):
            with self.subTest(level=level):
                report = first_open("140000a1", (), bringup=level)
                self.assertTrue(report["passed"], report["error"])
                self.assertNotIn("pre_gsp_start", report)

    def test_the_table_is_the_drivers_own(self):
        source = (ROOT / "src/nvidia/src/gpu/legacy_hal_data.rs").read_text()
        table = source.split("pub const MAXWELL_PASCAL_PROFILES", 1)[1].split("\n];", 1)[0]
        rows = re.findall(r"hal_index: (0x\w+),\s*arch: (0x\w+),\s*impl_id: (0x\w+),", table)
        driver = {(int(arch, 16), int(impl, 16)): int(hal, 16) for hal, arch, impl in rows}
        self.assertEqual(len(driver), 11)
        tool = (ROOT / "tools/run_hardware_first_open.py").read_text()
        literal = re.search(r"^PRE_GSP_HAL = (\{.*?\})", tool, re.S | re.M)[1]
        self.assertEqual(ast.literal_eval(literal), driver)


class FailedRelease(unittest.TestCase):
    # Far more than the 4000 characters of a step's output that the report keeps.
    MANY = "in use: " + ", ".join(f"{pid}, /opt/worker/bin/python3" for pid in range(1000, 1300))

    def run_with(self, output, **options):
        """The report and the actions of gpu_binding.py when its release fails with `output`."""
        report = RUNNER.FirstOpenVerdict().exercise(failed_release=output, **options)
        self.assertFalse(report["passed"])
        return report, [step["command"][2] for step in report["steps"]]

    def test_a_refusal_is_not_followed_by_a_restore(self):
        # The restore clears a driver_override, also on a GPU that never left the original driver.
        for reason in ("held open by nvtop (pid 7)", self.MANY):
            with self.subTest(length=len(reason)):
                report, actions = self.run_with(json.dumps({"error": reason, "passed": False}))
                self.assertEqual(actions, ["release"])
                self.assertEqual(report["error"], f"release refused, nothing was changed: {reason}")
                self.assertNotIn("stdout", report["steps"][0])  # the report has all of it

    def test_a_release_that_failed_after_its_first_write_is_followed_by_a_restore(self):
        for reason in ("unexpected bindings", self.MANY):
            with self.subTest(length=len(reason)):
                report, actions = self.run_with(json.dumps({"released": {}, "error": reason}))
                self.assertEqual(actions, ["release", "restore"])
                self.assertEqual(report["error"], "release failed")
                # The unbind itself failed: nothing to restore, and exercise() checks that no mark stays.
                report, actions = self.run_with(json.dumps({"released": {}, "error": reason}), unbind_failed=True)
                self.assertEqual((actions, report["error"], report["driver_final"]), (["release"], "release failed", "nvidia"))

    def assert_left_to_the_operator(self, report):
        self.assertIn("NOT RESTORED", report["error"])
        self.assertIn("0000:ee:00.0 is bound to nvidia now", report["error"])
        self.assertIn("Do not bind it to the original driver before a reboot", report["error"])  # its mark stays
        self.assertNotIn("gpu_binding.py restore", report["error"])
        self.assertNotIn("nothing was changed", report["error"])

    def test_a_release_without_a_readable_report_is_left_to_the_operator(self):
        for output in ("", "Traceback", json.dumps({"error": self.MANY})[:-1]):
            with self.subTest(output=output[:20]):
                report, actions = self.run_with(output)
                self.assertEqual(actions, ["release"])
                self.assertEqual(report["steps"][0]["stdout"], output[-4000:])
                self.assertTrue(report["error"].startswith("release failed without a readable report; "))
                self.assert_left_to_the_operator(report)

    def test_a_release_that_timed_out_is_left_to_the_operator(self):
        report, actions = self.run_with(subprocess.TimeoutExpired("gpu_binding.py", 300), unbind_failed=True)
        self.assertEqual(actions, [])
        self.assertIn("timed out", report["error"])
        self.assert_left_to_the_operator(report)


if __name__ == "__main__":
    unittest.main()
