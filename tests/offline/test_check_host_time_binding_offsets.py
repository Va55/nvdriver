"""Verify the half-open relocation range of a synthetic host-time thunk."""
import hashlib
from pathlib import Path
import runpy
import unittest
from unittest import mock


TOOL = Path(__file__).resolve().parents[2] / "tools/check_host_time_bindings.py"
extract = runpy.run_path(str(TOOL))["extract_thunk_bindings"]


class HostTimeBindingOffsetTests(unittest.TestCase):
    def test_includes_thunk_start_and_excludes_thunk_end(self):
        raw = b"synthetic object"
        fixture = mock.Mock(spec=Path)
        fixture.is_file.return_value = True
        fixture.read_bytes.return_value = raw
        symbols = [("thunk", 0, 1, 8, 8), ("target", 0, 0, 0, 0)]
        relocation_info = (1 << 32) | 4
        relocations = [(offset, relocation_info, -4) for offset in (8, 16)]
        with mock.patch.dict(
            extract.__globals__,
            DIGEST=hashlib.sha256(raw).hexdigest(),
            THUNK_TARGETS={"thunk": "target"},
            _parse_elf64=mock.Mock(return_value=(bytes(24), symbols, relocations)),
        ):
            _, _, _, links, _ = extract(fixture)
        self.assertEqual([(link["function"], link["callee"]) for link in links],
                         [("thunk", "target")])
