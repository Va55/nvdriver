"""Verify binding checks from synthetic relocation records without executing code."""

import hashlib
import importlib.util
from pathlib import Path
import tempfile
import unittest
from unittest import mock


TOOL = Path(__file__).resolve().parents[2] / "tools/check_host_time_bindings.py"
SPEC = importlib.util.spec_from_file_location("check_host_time_bindings", TOOL)
BINDINGS = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(BINDINGS)


class HostTimeBindingsTests(unittest.TestCase):
    def test_requires_exactly_one_relocation_for_each_thunk(self):
        names = list(BINDINGS.THUNK_TARGETS.items())
        symbols = [(name, 0, 1, i * 8, 8) for i, (name, _) in enumerate(names)]
        symbols += [(target, 0, 0, 0, 0) for _, target in names]
        relocations = [(1, (2 << 32) | 4, -4), (9, (3 << 32) | 4, -4)]
        raw = b"synthetic object"
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "fixture.o"
            path.write_bytes(raw)
            with mock.patch.object(BINDINGS, "DIGEST", hashlib.sha256(raw).hexdigest()), \
                    mock.patch.object(BINDINGS, "_parse_elf64") as parse:
                parse.return_value = (bytes(16), symbols, relocations)
                _, _, _, links, _ = BINDINGS.extract_thunk_bindings(path)
                self.assertEqual([(link["function"], link["callee"]) for link in links], names)

                for i, (_, target) in enumerate(names):
                    for entries in (relocations[:i] + relocations[i + 1:], relocations + [relocations[i]]):
                        with self.subTest(target=target, count=len(entries)):
                            parse.return_value = (bytes(16), symbols, entries)
                            with self.assertRaisesRegex(SystemExit, rf"Expected single relocation \[{target}\]"):
                                BINDINGS.extract_thunk_bindings(path)
