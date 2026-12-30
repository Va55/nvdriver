"""Verify the structured result from the desktop guest smoke executable."""
import json
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/vm"))
from run_desktop_drm_guest import read_smoke_result


class DesktopSmokeResultTests(unittest.TestCase):
    def test_printk_can_interrupt_the_result_prefix_or_payload(self):
        serial = (
            'NV_RS_DESK[    0.901338]     TERM=linux\n'
            'TOP_JSON {"passed":tr[    1.153489] fb0: switching to drm\nue}\n'
        )
        errors = []
        self.assertEqual(read_smoke_result(serial, errors), {"passed": True})
        self.assertEqual(errors, [])
        for invalid in (
            serial.replace("ue}", "e}"),
            'NV_RS_DESKTOP_JSON {"passed":false}\n' + serial,
            '[    1.153489] driver: NV_RS_DESKTOP_JSON {"passed":true}\n',
        ):
            with self.subTest(invalid=invalid):
                errors = []
                self.assertIsNone(read_smoke_result(invalid, errors))
                self.assertTrue(errors)

    def test_skipped_nvkms_cannot_be_a_full_smoke_pass(self):
        for fields, expected in (
            ({"passed": True, "nvkms_skipped": True}, ["desktop smoke result cannot pass with nvkms_skipped=true"]),
            ({"passed": True, "nvkms_skipped": False}, []),
            ({"passed": True}, []),
            ({"passed": False, "nvkms_skipped": True}, []),
        ):
            with self.subTest(fields=fields):
                result = {**fields, "checks": {"atomic_modeset_vblank": True}}
                serial = "NV_RS_DESKTOP_JSON " + json.dumps(result)
                errors = []
                self.assertEqual(read_smoke_result(serial, errors), result)
                self.assertEqual(errors, expected)

    def test_requires_one_object_with_a_boolean_passed_field(self):
        for payload in ('{"passed":"false"}', '{"passed":1}', '{}', '[1]', 'null',
                        'invalid', '{"passed":false}\nNV_RS_DESKTOP_JSON {"passed":true}'):
            with self.subTest(payload=payload):
                errors = []
                read_smoke_result(f"NV_RS_DESKTOP_JSON {payload}\n", errors)
                self.assertTrue(errors)
        errors = []
        self.assertIsNone(read_smoke_result("no result\n", errors))
        self.assertTrue(errors)

    def test_one_smoke_result_cannot_cover_a_second_guest_boot(self):
        boot = "NV_RS_DESKTOP_VM_START\nNV_RS_DESKTOP_MODULES_LOADED\n"
        result = (
            'NV_RS_DESKTOP_JSON {"passed":true,"checks":{"atomic_modeset_vblank":true},'
            '"counts":{"crtcs":1,"encoders":1,"connectors":1}}\n'
            "NV_RS_DESKTOP_SMOKE_OK\nNV_RS_DESKTOP_OUTPUT card0-DP-1 connected 1920x1080\n"
            "NV_RS_DESKTOP_CLEAN_UNLOAD\n"
        )
        complete = boot + result
        interrupted = boot.replace("VM_START", "VM[    1.234567] message\n_START")
        for serial in (complete + boot, complete + interrupted + "NV_RS_DESKTOP_JSON ",
                       boot + complete, result + boot):
            with self.subTest(serial=serial):
                errors = []
                self.assertIsNone(read_smoke_result(serial, errors, expected_heads=1))
                self.assertTrue(errors)
        for preamble in ("", "driver: NV_RS_DESKTOP_VM_START", "NV_RS_DESKTOP_VM_START_PENDING",
                         "NV_RS_DESKTOP_VM_START pending", "NV_RS_DESKTOP_DIAGNOSTIC ready"):
            with self.subTest(preamble=preamble):
                errors = []
                serial = preamble + "\n" + interrupted + result
                self.assertTrue(read_smoke_result(serial, errors, expected_heads=1)["passed"])
                self.assertEqual(errors, [])

    @staticmethod
    def route(index, rc=3, **changes):
        name = f"DP-{index}"
        report = {"passed": False, "nvkms_skipped": True, "connector_name": name, "dpy_id": 1 << (index - 1),
                  "checks": {"atomic_modeset_vblank": True}}
        report.update(changes)
        return f"NV_RS_DESKTOP_ROUTE {name} {rc} {json.dumps(report)}\n"

    def test_each_connected_output_must_pass_its_own_drm_probe(self):
        result = {"passed": True, "counts": {"crtcs": 2, "encoders": 2, "connectors": 2}}
        serial = "NV_RS_DESKTOP_JSON " + json.dumps(result) + "\n"
        serial += "NV_RS_DESKTOP_OUTPUT card0-DP-1 connected 1920x1080\n"
        serial += "NV_RS_DESKTOP_OUTPUT card0-DP-2 connected 1920x1080\n"
        serial += self.route(1)
        for last in ("", self.route(1), self.route(3), self.route(2, rc=1), self.route(2, rc=0),
                     self.route(2, dpy_id=1), self.route(2, dpy_id=True), self.route(2, connector_name="DP-1"),
                     self.route(2, checks={"atomic_modeset_vblank": False}), self.route(2, nvkms_skipped=False),
                     self.route(2, passed=True), self.route(2) * 2, "NV_RS_DESKTOP_ROUTE DP-2 3 broken"):
            with self.subTest(last=last):
                errors = []
                read_smoke_result(serial + last, errors, expected_heads=2)
                self.assertTrue(errors)
        errors = []
        last = self.route(2).replace("atomic_mode", "atomic_mo[    1.254000] printk\nde")
        report = read_smoke_result(serial + last, errors, expected_heads=2)
        self.assertEqual(errors, [])
        self.assertEqual(set(report["per_connector_drm"]), {"DP-1", "DP-2"})

    def test_every_virtual_connector_must_be_connected_with_a_mode(self):
        # The bare probe modesets only the first usable connector. All three DRM
        # resource counts still match if another connector is disconnected.
        result = {"passed": True, "counts": {"crtcs": 3, "encoders": 3, "connectors": 3}}
        serial = "NV_RS_DESKTOP_JSON " + json.dumps(result) + "\n"
        serial += "NV_RS_DESKTOP_OUTPUT card0-DP-1 connected 1920x1080\n"
        serial += "NV_RS_DESKTOP_OUTPUT card0-DP-2 connected 1920x1080\n"
        serial += "".join(self.route(i) for i in range(1, 4))
        for last, valid in (
            ("card0-DP-3 connected 1920x1080", True),
            ("card0-DP-3 con[    1.254000] printk\nnected 1920x1080", True),
            ("card0-DP-3 disconnected none", False),
            ("card0-DP-3 connected none", False),
            ("card0-DP-3 connected", False),
            ("card0-DP-2 connected 1920x1080", False),
            ("", False),
        ):
            with self.subTest(last=last):
                errors = []
                record = f"NV_RS_DESKTOP_OUTPUT {last}\n" if last else ""
                read_smoke_result(serial + record, errors, expected_heads=3)
                self.assertEqual(not errors, valid, errors)

    def test_virtual_topology_requires_each_requested_drm_resource(self):
        for counts, valid in (
            ({"crtcs": 3, "encoders": 3, "connectors": 3}, True),
            ({"crtcs": 1, "encoders": 1, "connectors": 1}, False),
            ({"crtcs": 3, "encoders": 2, "connectors": 3}, False),
            ({"crtcs": 3, "encoders": 3}, False),
        ):
            with self.subTest(counts=counts):
                serial = "NV_RS_DESKTOP_JSON " + json.dumps({"passed": True, "counts": counts})
                errors = []
                for index in range(1, 4):
                    serial += f"\nNV_RS_DESKTOP_OUTPUT card0-DP-{index} connected 1920x1080"
                serial += "\n" + "".join(self.route(i) for i in range(1, 4))
                read_smoke_result(serial, errors, expected_heads=3)
                self.assertEqual(not errors, valid)

    def test_preserves_a_well_formed_result(self):
        for passed in ("true", "false"):
            with self.subTest(passed=passed):
                errors = []
                result = read_smoke_result(f'NV_RS_DESKTOP_JSON {{"passed":{passed},"checks":19}}\n', errors)
                self.assertEqual(errors, [])
                self.assertIs(result["passed"], passed == "true")
                self.assertEqual(result["checks"], 19)


if __name__ == "__main__":
    unittest.main()
