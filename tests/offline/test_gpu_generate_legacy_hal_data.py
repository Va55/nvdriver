import hashlib
import json
from pathlib import Path
import struct
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import gpu_generate_legacy_hal_data as generator


class LegacyHalOrderTests(unittest.TestCase):
    def test_relocation_order_preserves_slots_or_rejects_an_ambiguous_slot(self):
        setup = 0x0113B3F0 - 0x0111D660
        interface = 0x01137F20 - 0x0111D660
        rows = [(setup, 0, 5), (interface + 8, 0, 9)]
        for duplicate in (False, True):
            entries = rows + [(setup, 0, 7)] if duplicate else rows
            for order in (entries, entries[::-1]):
                with self.subTest(duplicate=duplicate, order=order), tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    rodata = bytearray(setup + 16)
                    struct.pack_into("<Q", rodata, interface, 123)
                    symbol = struct.pack("<IBBHQQ", 0, 0, 0, 3, 0, 0)
                    relocations = b"".join(struct.pack("<QQq", *row) for row in order)
                    raw = rodata + symbol + relocations
                    obj = root / "synthetic.o"
                    obj.write_bytes(raw)
                    names = {name: index for index, name in enumerate(
                        (".rodata", ".symtab", ".rela.rodata", ".text", ".data", ".bss"))}
                    sections = [(None, [0, 0, 0, 0, offset, length, 0, 0, 0, 24])
                                for offset, length in ((0, len(rodata)), (len(rodata), len(symbol)),
                                                       (len(rodata) + len(symbol), len(relocations)))]
                    report_path = root / "reports/gpu-legacy-hal-data.json"
                    with patch.multiple(generator, R=root, EXPECTED_SHA256=hashlib.sha256(raw).hexdigest(),
                                        find_rm_object=lambda: obj, parse_elf64=lambda _: (sections, names)):
                        if duplicate:
                            with self.assertRaisesRegex(SystemExit, "duplicate HAL relocation"):
                                generator.main([])
                            self.assertFalse(report_path.exists())
                        else:
                            generator.main([])
                            report = json.loads(report_path.read_text())
                            self.assertEqual(report["setup"], [0x0616F815, 0])
                            self.assertEqual(report["interfaces"], [123, 0x0616F819] + [0] * 203)
