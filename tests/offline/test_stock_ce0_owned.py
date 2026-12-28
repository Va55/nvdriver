"""Use observed stock slot metadata and synthetic pushbuffer operands."""
import struct
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
from stock_ce0_owned import capture, decode_segment


STOCK_END = {
    "target": 6, "pb_header": 0x20140248, "hdr_shadow": 0x20038090,
    "gp_base": 0x01200000, "gp_base_hi": 0x000a0002,
    "gp_get": 91, "gp_fetch": 91, "gp_put": 91,
    "get": 0x04201ab8, "get_hi": 2, "pb_fetch": 0x04201ab8, "pb_fetch_hi": 0x202,
}
GP_SLOT = 0x2012002d0
PB_START = 0x204201a6c
ENTRY = struct.pack("<II", 0x04201a6c, 0x4e02)
CE_WORDS = (0x20018000, 0xc0b5, 0x20038090, 2, 0x05c0ff70, 0x586, 0x200180c0, 0x14)
# Two real groups and a header-shaped operand that must not be a third group.
WORDS = CE_WORDS + (0x20038090, 2, 0x05c0ff70, 0x182, 0x20028400, 0x20038090,
                   0xdeadbeef, 0, 0, 0, 0)


class LateStockCaptureTests(unittest.TestCase):
    def test_reads_all_76_owned_bytes_and_lists_both_groups(self):
        reads = []

        def read(address, size):
            reads.append((address, size))
            return {(GP_SLOT, 8): ENTRY,
                    (PB_START, 76): struct.pack("<19I", *WORDS)}[address, size]

        result = capture(STOCK_END, read)
        self.assertNotIn("unavailable", result)
        self.assertEqual(reads, [(GP_SLOT, 8), (PB_START, 76), (GP_SLOT, 8)])
        self.assertEqual((result["get_delta"], result["fetch_delta"]), (76, 76))
        self.assertEqual(len(result["push_words"]), 19)
        self.assertFalse(result["packet_matches"])
        self.assertFalse(result["packet_shape_matches"])
        self.assertNotIn("decode_error", result)
        self.assertEqual([x["offset"] for x in result["semaphore_groups"]], [8, 32])
        self.assertEqual([x["operands"][-1] for x in result["semaphore_groups"]], ["0x586", "0x182"])

    def test_refuses_unmatched_end_and_pending_fetch_before_cpu_push_read(self):
        for state in (dict(STOCK_END, get=STOCK_END["get"] - 4),
                      dict(STOCK_END, pb_fetch=STOCK_END["pb_fetch"] + 4),
                      dict(STOCK_END, pb_fetch_hi=STOCK_END["pb_fetch_hi"] | 0x800)):
            with self.subTest(state=state):
                with patch("stock_ce0_owned.read_owned") as fake:
                    fake.return_value = ENTRY
                    result = capture(state, fake)
                    fake.assert_called_once_with(GP_SLOT, 8)
                self.assertIn("unavailable", result)

    def test_late_segment_bound_and_unchanged_early_length_gate(self):
        for size in (128, 132):
            state = dict(STOCK_END, get=0x04201a6c+size, pb_fetch=0x04201a6c+size)
            entry = struct.pack("<II", 0x04201a6c, 0x202 | ((size // 4) << 10))
            with self.subTest(size=size):
                with patch("stock_ce0_owned.read_owned") as fake:
                    fake.side_effect = lambda addr, n, _entry=entry: _entry if addr == GP_SLOT else bytes(n)
                    result = capture(state, fake)
                    self.assertEqual(fake.call_count, 3 if size == 128 else 1)
                self.assertEqual("unavailable" in result, size > 128)
        early = dict(STOCK_END, pb_header=0x20540000, hdr_shadow=0x20018000, get=0x04201a74)
        with patch("stock_ce0_owned.read_owned", return_value=ENTRY) as fake:
            self.assertIn("unavailable", capture(early, fake))
            fake.assert_called_once_with(GP_SLOT, 8)

    def test_decoder_does_not_resync_after_unknown_or_truncated_header(self):
        for header in (0xc0000000, 0x200f8400):
            result = decode_segment((header, 0x20038090, 2, 3, 4))
            self.assertEqual(result["semaphore_groups"], [])
            self.assertIn("decode_error", result)


if __name__ == "__main__":
    unittest.main()
