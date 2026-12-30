import contextlib
import io
import json
from pathlib import Path
import runpy
from types import SimpleNamespace
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[2] / "tools/read_gpu_registers.py"
main = runpy.run_path(str(SCRIPT))["main"]


class RegisterFormatTests(unittest.TestCase):
    def test_inventory_formats_unsigned_words_as_eight_hex_digits(self):
        class FakeBar(bytearray):
            def close(self):
                pass

        bar = FakeBar(bytes.fromhex("ef cd ab 80 2a 00 00 00"))
        scope = main.__globals__
        out = io.StringIO()
        with (
            patch.dict(scope, INVENTORY=((0, 2),), read_driver=lambda _: "mock",
                       read_power_state=lambda _: "mock"),
            patch.multiple(scope["os"], open=lambda *_: 42, close=lambda _: None,
                           fstat=lambda _: SimpleNamespace(st_size=scope["MIN_BAR0_SIZE"]),
                           uname=lambda: SimpleNamespace(release="mock")),
            patch.object(scope["mmap"], "mmap", return_value=bar),
            contextlib.redirect_stdout(out),
        ):
            self.assertEqual(main(["--pci", "0000:01:00.0"]), 0)
        self.assertEqual(json.loads(out.getvalue())["inventory"], {
            "000000": "80abcdef",
            "000004": "0000002a",
        })
