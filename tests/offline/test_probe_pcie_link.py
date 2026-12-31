"""Offline R580 BUS_GET_INFO_V2 tests with synthetic PCI and RM responses."""
import contextlib
import io
import json
from pathlib import Path
import struct
import subprocess
import sys
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import probe_pcie_link as probe
import probe_fb_stats as rm


FAST = b"00454d03\n11030140\n"
IDLE = b"00453d03\n11010140\n"


class LinkTests(unittest.TestCase):
    def setUp(self):
        self.events = []
        self.pci = self.patch(subprocess, "run", side_effect=self.read_config)
        self.sleep = self.patch(probe.time, "sleep", side_effect=lambda n: self.events.append(n))
        self.control = self.patch(rm, "control", side_effect=self.control_reply)
        self.opens = self.patch(rm.os, "open", side_effect=[10, 11])
        self.close = self.patch(rm.os, "close")
        self.patch(rm, "device_minor", return_value=0)
        self.patch(rm, "alloc", side_effect=[(77, 0), (88, 0), (99, 0)])
        self.patch(rm, "ioctl", side_effect=self.ioctl)
        self.sysfs = self.patch(Path, "read_text", side_effect=["0x10de\n", "0x1e30\n"])
        self.bus = 1
        self.cleanup = 0
        self.registers = iter([FAST] * 4 + [IDLE] * 4)
        self.fault = None
        self.commands = []

    def patch(self, obj, name, **kwargs):
        patcher = mock.patch.object(obj, name, **kwargs)
        self.addCleanup(patcher.stop)
        return patcher.start()

    def read_config(self, args, **options):
        self.assertEqual(args, ("/usr/bin/setpci", "-s", "0000:01:00.0", "CAP_EXP+0c.L", "CAP_EXP+10.L"))
        self.assertEqual(options, dict(capture_output=True, timeout=2, check=True))
        self.events.append("read")
        self.raw = next(self.registers)
        return subprocess.CompletedProcess(args, 0, self.raw, b"")

    def ioctl(self, fd, op, data):
        if op == rm.ESC_CHECK_VERSION:
            return struct.pack("<II64s", 0, 1, b"580.178.04")
        if op == rm.ESC_REGISTER_FD:
            return data
        self.assertEqual(op, rm.ESC_FREE)
        self.events.append("free")
        return data[:12] + struct.pack("<I", self.cleanup)

    def control_reply(self, ctl, client, obj, cmd, size, init=b""):
        self.commands.append(cmd)
        if cmd in (0x20801320, 0x20801303):
            return 0, bytes(size)
        if cmd == 0x214:
            return 0, struct.pack("<I", 123).ljust(size, b"\xff")
        if cmd == 0x21B:
            return 0, struct.pack("<IIHH", 123, 0, self.bus, 0)
        if cmd in (0x215, 0x205):
            return 0, bytes(size)
        self.assertEqual((ctl, client, obj, cmd, size), (10, 77, 99, 0x20801823, 420))
        count = struct.unpack_from("<I", init)[0]
        self.events.append(count)
        indices = (0, 2, 3, 6, 7, 11, 15, 16, 44, 45) if count == 10 else (
            3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 22, 23, 50
        )
        expected = struct.pack("<I", len(indices)) + b"".join(struct.pack("<II", i, 0) for i in indices)
        self.assertEqual(init, expected.ljust(420, b"\0"))
        reply = bytearray(init)
        caps, status = (int(s, 16) for s in self.raw.splitlines())
        for pos, index in enumerate(indices):
            value = caps if index in (3, 5, 22) else status if index in (7, 9, 23) else int(index == 15)
            if index == 45 and self.fault != "generation":
                value = (((status >> 16) & 15) - 1) << 16
            if self.fault == "alias" and index == 22:
                value ^= 0x7000
            struct.pack_into("<I", reply, 8 + pos * 8, value)
        if self.fault in ("count", "order", "tail"):
            reply[{"count": 0, "order": 4, "tail": -1}[self.fault]] ^= 1
        return (31 if self.fault == "status" else 0), reply[:-1] if self.fault == "short" else reply

    def cli(self, args=("--capture", "tu102"), success=True):
        output = io.StringIO()
        with contextlib.redirect_stdout(output), contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(probe.main(args), 0 if success else 1)
        if success:
            return json.loads(output.getvalue())
        self.assertEqual(output.getvalue(), "")

    def test_stable_changes_across_phases(self):
        result = self.cli()
        self.assertEqual(set(result), {"rm_api_version", "immediate", "settled"})
        phase = ["read", 10, "read", "read", 14, "read"]
        self.assertEqual(self.events, phase + [3] + phase + ["free"])
        for key, gen, latency in [("immediate", 3, 4), ("settled", 1, 3)]:
            mixed, host = result[key]
            self.assertTrue(mixed["location_matches"])
            self.assertEqual(mixed["rm_gen"], gen)
            self.assertTrue(mixed["generation_matches"])
            self.assertTrue({"0xf", "0x10", "0x2c"}.isdisjoint(mixed["values"]))
            for row in (mixed, host):
                self.assertEqual(row["comparison"], "match")
                self.assertEqual(row["before"]["gen"], gen)
                self.assertEqual(row["before"]["l0s_exit_code"], latency)

    def test_ad102_changed_bracket_and_stable_mismatch_are_distinct(self):
        self.sysfs.side_effect = ["0x10de", "0x2684"]
        self.registers = iter([b"00457904\n11040140\n"] + [b"00456904\n11010140\n"] * 7)
        self.fault = "alias"
        mixed, host = self.cli(("--capture", "ad102"))["immediate"]
        self.assertEqual(mixed["comparison"], "unstable")
        self.assertEqual(host["comparison"], "mismatch")

    def test_generation_only_mismatch(self):
        self.fault = "generation"
        mixed, host = self.cli()["immediate"]
        self.assertEqual(mixed["rm_gen"], 1)
        self.assertFalse(mixed["generation_matches"])
        self.assertEqual(mixed["comparison"], "mismatch")
        self.assertEqual(host["comparison"], "match")

    def test_fb_open_and_close_failures_leave_stdout_empty(self):
        with mock.patch.object(sys, "argv", ["probe_fb_stats.py"]), mock.patch("builtins.open", side_effect=OSError):
            for failure in ("open", "close"):
                with self.subTest(failure=failure), contextlib.redirect_stdout(io.StringIO()) as output:
                    self.commands.clear()
                    self.opens.side_effect = OSError if failure == "open" else [10, 11]
                    self.close.side_effect = OSError
                    with self.assertRaises(OSError):
                        rm.main()
                    self.assertEqual(output.getvalue(), "")
                    if failure == "close":
                        # both framebuffer queries completed before the cleanup failure replaced the output
                        self.assertEqual(self.commands[-2:], [0x20801320, 0x20801303])

    def test_requires_opt_in(self):
        with self.assertRaises(SystemExit):
            self.cli(())
        self.sysfs.assert_not_called()
        self.opens.assert_not_called()

    def test_wrong_model_before_open(self):
        self.cli(("--capture", "ad102"), success=False)
        self.opens.assert_not_called()
        self.pci.assert_not_called()

    def test_wrong_pci_address_before_gpu_open(self):
        self.bus = 2
        self.cli(success=False)
        self.opens.assert_called_once_with("/dev/nvidiactl", rm.os.O_RDWR)
        self.assertEqual(self.events, ["free"])

    def test_cleanup_failure_suppresses_output(self):
        self.cleanup = 31
        self.cli(success=False)
        self.assertEqual(self.close.call_count, 2)

    def test_bad_config_or_timeout_stops_before_bus_request(self):
        for raw in [b"", b"no device\n", b"00000000\n00000000\n", b"FFFFFFFF\nFFFFFFFF\n"]:
            self.registers = iter([raw])
            with self.subTest(raw=raw), self.assertRaises(RuntimeError):
                probe.sample(10, 77, 99, probe.MIXED)
        self.pci.side_effect = subprocess.TimeoutExpired("setpci", 2)
        self.cli(success=False)
        self.assertEqual(self.events, ["read"] * 4 + ["free"])
        self.sleep.assert_not_called()

    def test_invalid_rm_reply_stops_before_next_access(self):
        for self.fault in ("status", "short", "count", "order", "tail"):
            self.events.clear()
            with self.subTest(fault=self.fault), self.assertRaises(RuntimeError):
                probe.sample(10, 77, 99, probe.MIXED)
            self.assertEqual(self.events, ["read", 10])


if __name__ == "__main__":
    unittest.main()
