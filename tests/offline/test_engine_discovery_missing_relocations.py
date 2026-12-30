import hashlib
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import generate_engine_discovery_tables as generator  # noqa: E402


class MissingRelocationsTests(unittest.TestCase):
    def test_missing_table_relocations_prevent_publication(self):
        names = {".rodata": 0, ".symtab": 1, ".rela.text": 2, ".rela.rodata": 3}
        symbols = [(".rodata", 0, 0, 0), ("_nv027854rm", 4, 10, 4),
                   ("_nv031279rm", 4, 20, 4), ("_nv031280rm", 4, 30, 4)]
        relocations = [(10, 0, 0, 0), (20, 0, 0, 384), (30, 0, 0, 512)]
        sections = [(None, [0] * 10)]
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            obj = root / "synthetic.o"
            obj.touch()
            for count, reason in (
                (0, "expected 1 .rodata relocation in _nv027854rm, found 0"),
                (1, "expected 1 .rodata relocation in _nv031279rm, found 0"),
                (2, "no .rodata relocations found in _nv031280rm"),
            ):
                with (
                    self.subTest(count=count),
                    patch.multiple(generator, R=root, EXPECTED_SHA256=hashlib.sha256(b"").hexdigest(),
                                   find_rm_object=lambda: obj, parse_elf64=lambda _: (sections, names),
                                   load_symbols=lambda *_: symbols,
                                   load_relas=lambda _, __, index: relocations[:count] if index == 2 else []),
                    self.assertRaisesRegex(SystemExit, reason),
                ):
                    generator.main([])
                self.assertEqual(list(root.iterdir()), [obj])
