"""Exercise relocation-backed row selection with synthetic table bytes."""
import hashlib
import json
import struct
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import gpu_error_policy_table as policy


class GpuErrorPolicyTableTests(unittest.TestCase):
    def test_table_must_fit_at_the_relocated_offset(self):
        table = b"".join(struct.pack("<6I", group, 0, 8, 3, 0, 0) for group in range(32))
        for offset, data, valid in (
            (8, b"\0" * 8 + table, True),
            (-len(table), table, False),
            (0, table[:-1], False),
        ):
            with self.subTest(offset=offset, size=len(data)), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                source = root / "synthetic.o"
                relocation = struct.pack("<QQq", 0x15a, 1 << 32, offset)
                raw = relocation + data
                source.write_bytes(raw)
                sections = [
                    (".symtab", (0,) * 10),
                    (".rela.text", (0, 0, 0, 0, 0, len(relocation), 0, 0, 0, 24)),
                    (".data", (0, 0, 0, 0, len(relocation), len(data))),
                ]
                names = {name: index for index, (name, _) in enumerate(sections)}
                symbols = [("_nv031134rm", 0, 0x100, 0, 0), (".data", 2, 0, 0, 0)]
                report_path = root / "reports/gpu-gv100-error-policy-table.json"
                with (
                    mock.patch.object(policy, "ROOT", root),
                    mock.patch.object(policy, "EXPECTED_SHA256", hashlib.sha256(raw).hexdigest()),
                    mock.patch.object(policy, "find_rm_object", return_value=source),
                    mock.patch.object(policy, "parse_elf64", return_value=(sections, names)),
                    mock.patch.object(policy, "load_symbols", return_value=symbols),
                ):
                    if valid:
                        policy.main([])
                        report = json.loads(report_path.read_text())
                        self.assertEqual(report["table_offset"], hex(offset))
                        self.assertEqual(report["selected_row"], [10, 0, 8, 3, 0, 0])
                        self.assertEqual([row[0] for row in report["rows"]], list(range(32)))
                    else:
                        with self.assertRaisesRegex(SystemExit, "does not fit in .data"):
                            policy.main([])
                        self.assertFalse(report_path.exists())
