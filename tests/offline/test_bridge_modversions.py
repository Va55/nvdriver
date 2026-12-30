from pathlib import Path
import runpy
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/bridge_modversions.py"
parse_symvers = runpy.run_path(str(SCRIPT))["parse_symvers"]


class SymversTests(unittest.TestCase):
    def test_duplicate_symbol_uses_last_row_regardless_of_module(self):
        rows = (
            "0x12345678\tshared_symbol\tmodule_alpha\tEXPORT_SYMBOL\n",
            "0xabcdef01\tshared_symbol\tmodule_beta\tEXPORT_SYMBOL\n",
        )
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "Module.symvers"
            for entries, crc in ((rows, "0xabcdef01"), (rows[::-1], "0x12345678")):
                with self.subTest(last=entries[-1]):
                    path.write_text("".join(entries), encoding="utf-8")
                    self.assertEqual(parse_symvers(path), {"shared_symbol": crc})
