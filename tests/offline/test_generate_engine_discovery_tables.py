import hashlib
import json
from pathlib import Path
import struct
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import generate_engine_discovery_tables as generator


class EngineDiscoveryTests(unittest.TestCase):
    def test_synthetic_tables(self):
        for duplicate in (None, "metadata", "RM types"):
            with self.subTest(duplicate=duplicate), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                raw = bytearray(2048)
                struct.pack_into("<23I", raw, 384, *range(100, 123))
                raw[1600:1604] = b"eng\0"
                for i in range(15):
                    desc = 0 if duplicate == "metadata" and i == 1 else i
                    struct.pack_into("<4I", raw, i * 24, desc, i + 20, i + 40, 0)
                for i in range(57):
                    instance = 0 if duplicate == "RM types" and i == 1 else i
                    struct.pack_into("<4I", raw, 512 + i * 16, i + 60, 0xD334DF, instance, 0)
                obj = root / "synthetic.o"
                obj.write_bytes(raw)
                names = {".rodata": 0, ".symtab": 1, ".rela.text": 2, ".rela.rodata": 3}
                symbols = [(".rodata", 0, 0, 0), ("_nv027854rm", 4, 10, 4),
                           ("_nv031279rm", 4, 20, 4), ("_nv031280rm", 4, 30, 4)]
                text = [(10, 0, 0, 0), (20, 0, 0, 384), (30, 0, 0, 512)]
                rodata = [(i * 24 + 16, 0, 0, 1600) for i in range(15)]
                with patch.multiple(generator, R=root, EXPECTED_SHA256=hashlib.sha256(raw).hexdigest(),
                                    find_rm_object=lambda: obj,
                                    parse_elf64=lambda _: ([(None, [0, 0, 0, 0, 0, len(raw)])], names),
                                    load_symbols=lambda *_: symbols,
                                    load_relas=lambda _, __, index: text if index == 2 else rodata):
                    if duplicate:
                        with self.assertRaisesRegex(SystemExit, f"duplicate descriptor .* in {duplicate}"):
                            generator.main([])
                        self.assertFalse((root / "reports").exists())
                        continue
                    generator.main([])
                    report_path = root / "reports/engine-discovery-data.json"
                    code_path = root / "src/nvidia/src/mmu/engine_discovery_data.rs"
                    report = json.loads(report_path.read_bytes())
                    self.assertEqual(report["device_classes"], list(range(100, 123)))
                    self.assertEqual(report["metadata"], [[i, i + 20, i + 40, "eng"] for i in range(15)])
                    self.assertEqual(report["RM_engine_types"], [[0xD334DF00 + i, i + 60] for i in range(57)])
                    before = (report_path.read_bytes(), code_path.read_bytes())
                    text.reverse()
                    rodata.reverse()
                    generator.main([])
                    self.assertEqual((report_path.read_bytes(), code_path.read_bytes()), before)
