"""Verify that late shutdown failures invalidate an otherwise successful desktop smoke."""

from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/vm"))
from run_desktop_drm_guest import validate_desktop_serial


class DesktopGuestShutdownTests(unittest.TestCase):
    def test_kernel_console_record_can_interrupt_a_guest_marker(self):
        serial = (
            "NV_RS_DESKTOP_VM[    0.901338]     TERM=linux\n_START\n"
            "NV_RS_DESKTOP_MODULES_LOADED\nNV_RS_DESKTOP_SMOKE_OK\nNV_RS_DESKTOP_CLEAN_UNLOAD\n"
        )
        self.assertEqual(validate_desktop_serial(serial), [])
        self.assertEqual(validate_desktop_serial(serial.replace("\n", "\r\n")), [])
        self.assertTrue(validate_desktop_serial(serial.replace("_START\n", "_STOP\n")))
        self.assertTrue(validate_desktop_serial(serial.replace("TERM=linux", "Kernel panic")))
        self.assertTrue(validate_desktop_serial(serial + "NV_RS_DESKTOP_POW[    1.234567] message\nEROFF_FAIL\n"))

    def test_required_markers_must_be_standalone_records(self):
        markers = (
            "NV_RS_DESKTOP_VM_START",
            "NV_RS_DESKTOP_MODULES_LOADED",
            "NV_RS_DESKTOP_SMOKE_OK",
            "NV_RS_DESKTOP_CLEAN_UNLOAD",
        )
        for marker in markers:
            for foreign_line in (f"driver: {marker}", f"{marker} extra", f"[    1.234567] {marker}"):
                with self.subTest(line=foreign_line):
                    serial = "\r\n".join(foreign_line if line == marker else line for line in markers)
                    self.assertEqual(validate_desktop_serial(serial), [f"missing marker: {marker}"])

    def test_shutdown_after_a_successful_smoke(self):
        serial = "\n".join((
            "NV_RS_DESKTOP_VM_START",
            "NV_RS_DESKTOP_MODULES_LOADED",
            'NV_RS_DESKTOP_JSON {"passed":true,"checks":{"atomic_modeset_vblank":true}}',
            "NV_RS_DESKTOP_SMOKE_OK",
            "NV_RS_DESKTOP_CLEAN_UNLOAD",
        ))
        self.assertEqual(validate_desktop_serial(serial + "\nreboot: Power down"), [])
        for failure in ("Kernel panic - not syncing: Attempted to kill init!", "NV_RS_DESKTOP_POWEROFF_FAIL"):
            with self.subTest(failure=failure):
                self.assertTrue(validate_desktop_serial(serial + "\n" + failure))
        for caller in ("[    T1]", "[    C0]"):
            with self.subTest(caller=caller):
                failure = f"NV_RS_DESKTOP_POW[    1.234567]{caller} message\nEROFF_FAIL"
                self.assertIn("found error pattern: NV_RS_DESKTOP_POWEROFF_FAIL",
                              validate_desktop_serial(serial + "\n" + failure))


if __name__ == "__main__":
    unittest.main()
