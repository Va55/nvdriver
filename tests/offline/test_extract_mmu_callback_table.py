"""Verify callback slots with synthetic symbols and relocations."""
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import extract_mmu_callback_table as extractor


class MmuCallbackTableTests(unittest.TestCase):
    def test_requires_exact_callback_slots_and_symbol_order(self):
        names = ["_nv013506rm", "_nv013507rm", "_nv013511rm", "_nv013512rm", "_nv013503rm", "_nv013500rm"]
        slots = [0x4C5DA80 + 8 * index for index in range(len(names))]
        relocations = [(offset, 0, 0, 16 * index) for index, offset in enumerate(slots)]
        elf = mock.Mock()
        elf.symbols.return_value = [
            {"st_value": 16 * index, "st_shndx": 1, "st_type": extractor.STT_FUNC, "name": name}
            for index, name in enumerate(names)
        ]
        elf.section_name.return_value = ".text"
        for entries, error in (
            (relocations[::-1], None),
            ([relocations[0], (slots[0], *relocations[1][1:]), *relocations[2:]], "duplicate callback"),
            (relocations[:-1], "unexpected .* offsets"),
            ([(slots[0] + 1, *relocations[0][1:]), *relocations[1:]], "unexpected .* offsets"),
            ([(slots[0], *relocations[1][1:]), *relocations[1:]], "unexpected .* sequence"),
        ):
            with self.subTest(entries=entries), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                report_path = root / "reports/mmu-callback-relocations.json"
                elf.relocations.return_value = entries
                with (
                    mock.patch.object(extractor, "ROOT", root),
                    mock.patch.object(extractor, "find_rm_object", return_value=root / "synthetic.o"),
                    mock.patch.object(extractor, "verify_rm_object_sha256", return_value="synthetic"),
                    mock.patch.object(extractor.Elf64Relocatable, "from_path", return_value=elf),
                ):
                    if error:
                        with self.assertRaisesRegex(SystemExit, error):
                            extractor.main()
                        self.assertFalse(report_path.exists())
                    else:
                        extractor.main()
                        report = json.loads(report_path.read_text())
                        self.assertEqual(
                            [(row["offset"], row["symbol"]) for row in report["relocations"]],
                            list(zip(map(hex, slots), names, strict=True)),
                        )
