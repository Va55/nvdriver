from pathlib import Path
import runpy
import struct
import unittest


load_symbols = runpy.run_path(str(
    Path(__file__).resolve().parents[2] / "tools/gpu_generate_register_policy_oracle.py"
))["load_symbols"]


class RegisterPolicySymbolsTests(unittest.TestCase):
    def test_unnamed_symbols_keep_their_indices(self):
        raw = struct.pack("<IBBHQQ", 0, 0, 0, 0, 0, 0)
        raw += struct.pack("<IBBHQQ", 0, 0, 0, 3, 42, 0)
        sections = [(None, [0, 0, 0, 0, 0, len(raw), 0, 0, 0, 24])]
        self.assertEqual(load_symbols(raw, sections, 0), [(0, 0), (3, 42)])

    def test_partial_symbol_is_not_silently_discarded(self):
        for raw_size, declared_size in ((25, 25), (47, 48)):
            with self.subTest(raw_size=raw_size, declared_size=declared_size):
                sections = [(None, [0, 0, 0, 0, 0, declared_size, 0, 0, 0, 24])]
                with self.assertRaisesRegex(ValueError, "ELF symbol table"):
                    load_symbols(bytes(raw_size), sections, 0)
