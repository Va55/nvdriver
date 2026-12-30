#!/usr/bin/env python3
"""Offline tests for tools/decode_gsp_logs.py."""

from __future__ import annotations

from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from pathlib import Path
import struct
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))

import decode_gsp_logs as dec  # noqa: E402


class FakeResolver:
    def __init__(self, strings: dict[int, str]) -> None:
        self.strings = strings

    def cstr(self, ptr: int):
        return self.strings.get(ptr)


class DecodeGspLogsTests(unittest.TestCase):
    def test_overlapping_elf_regions_share_the_firmware(self) -> None:
        elf = bytearray(256)
        elf[:6] = b"\x7fELF\x02\x01"
        struct.pack_into("<QQ", elf, 0x20, 64, 120)
        struct.pack_into("<HHHH", elf, 0x36, 56, 1, 64, 1)
        struct.pack_into("<IIQQQQ", elf, 64, 1, 0, 192, 0x1000, 0, 64)
        struct.pack_into("<IIQQQQ", elf, 120, 0, 1, 0, 0x2000, 192, 64)
        elf[192:195] = b"ok\0"
        regions, _ = dec.parse_elf(elf, "fw")
        self.assertEqual(len(regions), 2)
        self.assertTrue(all(r.data.obj is elf for r in regions))
        res = dec.Resolver(regions)
        for addr in [0x1000, 0x2000]:
            self.assertEqual(res.cstr(addr), "ok")
            self.assertEqual(res.read(addr, 2), b"ok")
        elf[192:195] = b"\x1bX\0"
        self.assertNotIn("\x1b", "".join(dec.parse_elf(elf, "fw")[1]))

    def test_nested_elf_headers_share_one_limit(self) -> None:
        elf = bytearray(128)
        elf[:6] = b"\x7fELF\x02\x01"
        struct.pack_into("<Q", elf, 0x28, 64)
        struct.pack_into("<HH", elf, 0x3A, 64, 1)
        struct.pack_into("<IIQQQQ", elf, 64, 0, 1, 0, 0x1000, 0, len(elf))
        with patch.object(dec, "MAX_ELF_HEADERS", 2), self.assertRaisesRegex(ValueError, "ELF headers"):
            dec.parse_elf(elf, "fw")

    def test_bad_elf_table_strides_are_refused(self) -> None:
        for kind, offset_fmt, offset_pos, size_pos in [(1, "<II", 0x1C, 0x2A), (2, "<QQ", 0x20, 0x36)]:
            for counts in [(1, 1, 0, 0), (0, 0, 1, 1)]:
                elf = bytearray(80)
                elf[:6] = b"\x7fELF" + bytes([kind, 1])
                struct.pack_into(offset_fmt, elf, offset_pos, 79, 79)
                struct.pack_into("<HHHH", elf, size_pos, *counts)
                self.assertEqual(dec.parse_elf(elf, "bad")[0], [])

    def test_limits_format_width_and_precision(self) -> None:
        for fmt, args in [("%4097d", [3]), ("%.*u", [4097, 4]), ("%*s", [4097, 0]), ("%*u", [0x80000000, 1])]:
            self.assertTrue(dec.render(fmt, args, FakeResolver({})).startswith(fmt + "  args="))

    def test_dynamic_fields_are_signed_c_ints(self) -> None:
        res = FakeResolver({7: "hello"})
        self.assertEqual(dec.render("%*u", [0xFFFFFFFC, 7], res), "7   ")
        self.assertEqual(dec.render("%*.*s", [0x100000006, 0xFFFFFFFFFFFFFFFF, 7], res), " hello")
        self.assertEqual(dec.render("%.*s", [0x100000000, 7], res), "")

    def test_pointers_and_strings_keep_all_64_bits(self) -> None:
        high = 0x0000_0001_2345_6780
        res = FakeResolver({high: "gr"})
        self.assertEqual(dec.render("%s at %p", [high, high], res), "gr at 0x123456780")

    def test_empty_c_string_renders_empty_not_missing(self) -> None:
        base = 0x2000
        res = dec.Resolver([dec.Region("fw", ".logging", base, b"\0abc\0")])
        self.assertEqual(res.cstr(base), "")
        self.assertEqual(dec.render("[%s]", [base], res), "[]")
        # Metadata still requires a non-empty format string.
        meta = bytearray(0x40)
        struct.pack_into("<QQIBB", meta, 0x10, base + 1, base, 10, 0, 1)
        res2 = dec.Resolver([dec.Region("fw", ".logging", base, b"\0f\0" + bytes(meta[3:]))])
        self.assertIsNone(res2.metadata(base + 0x10))

    def test_integer_width_modifiers(self) -> None:
        res = FakeResolver({})
        self.assertEqual(
            dec.render("%d %u %x", [0xFFFF_FFFF_FFFF_FFFF, 0x1_0000_0002, 0x1_0000_00AB], res),
            "-1 2 ab",
        )
        self.assertEqual(
            dec.render("%llx %lld", [0x1_0000_00AB, 0xFFFF_FFFF_FFFF_FFFE], res),
            "1000000ab -2",
        )
        self.assertEqual(
            dec.render("%hhx %hhd %hx %hd", [0x1234, 0xFF, 0x12345, 0xFFFF], res),
            "34 -1 2345 -1",
        )

    def test_parse_dmesg_rings_preserves_missing_slots_as_none(self) -> None:
        sample = """
[  12.345678] nvidia_rs 0000:01:00.0: ga10x: libos log (index, put) 0 9 0 0
[  12.345679] nvidia_rs 0000:01:00.0: ga10x: libos q (log<<32|pos, q0, q1, q2) 0 1000 11 22
[  12.345681] nvidia_rs 0000:01:00.0: ga10x: libos q (log<<32|pos, q0, q1, q2) 6 2000 33 44
"""
        rings = dec.parse_dmesg_rings(sample)
        self.assertEqual(
            rings[0],
            dec.DmesgRing(9, [0x1000, 0x11, 0x22, None, None, None, 0x2000, 0x33, 0x44]),
        )

    def test_headerless_capture_is_bounded_by_the_producer(self) -> None:
        line = "libos q (log<<32|pos, q0, q1, q2) "
        rings = dec.parse_dmesg_rings(line + "2fd 0 1 2\n" + line + "300 3 4 5")
        self.assertEqual(rings[0], dec.DmesgRing(None, [None] * 765 + [0, 1, 2]))
        self.assertEqual(dec.parse_dmesg_rings(line + "301 0 1 2"), {})

    def test_truncated_dmesg_triple_leaves_gap(self) -> None:
        line = "libos q (log<<32|pos, q0, q1, q2) "
        rings = dec.parse_dmesg_rings([
            "libos log (index, put) 0 5 0 0",
            line + "0 1 2",
            line + "3 4 5 0",
        ])
        self.assertEqual(rings[0], dec.DmesgRing(5, [None, None, None, 4, 5]))

    def test_only_the_eight_producer_slots_can_allocate_rings(self) -> None:
        headers = [f"libos log (index, put) {i:x} 300 0 0" for i in range(32)]
        words = [f"libos q (log<<32|pos, q0, q1, q2) {i << 32:x} 1 2 3" for i in range(32, 64)]
        rings = dec.parse_dmesg_rings("\n".join(headers + words))
        self.assertEqual(list(rings), list(range(8)))

    def test_conflicts_warn_and_the_latest_header_wins(self) -> None:
        header = "libos log (index, put) 0 6 0 0"
        line = "libos q (log<<32|pos, q0, q1, q2) "
        a, b = "0000:01:00.0: ga10x: ", "0000:02:00.0: ga10x: "
        sample = [a + header, a + line + "0 1 2 3", b + header, b + line + "0 4 5 6", a + line + "3 7 8 9"]
        with redirect_stderr(StringIO()) as err:
            rings = dec.parse_dmesg_rings("\n".join(sample))
        self.assertEqual(rings[0], dec.DmesgRing(6, [4, 5, 6, None, None, None]))
        self.assertIn("new header", err.getvalue())
        self.assertIn("device", err.getvalue())
        with redirect_stderr(StringIO()) as err:
            dec.parse_dmesg_rings(line + "0 1 2 3\n" + line + "0 1 2 4")
        self.assertIn("position 2", err.getvalue())

    def test_torn_capture_is_marked_until_the_next_header(self) -> None:
        header = "0000:01:00.0: libos log (index, put) 1 a 0 0"
        changed = "0000:01:00.0: libos log advanced during dump (index, put_before, put_after) 1 a 10 0"
        with redirect_stderr(StringIO()) as err:
            ring = dec.parse_dmesg_rings([header, changed])[1]
        self.assertIn("ring 1", err.getvalue())
        self.assertIn("10 -> 16", err.getvalue())
        self.assertEqual(ring.put, 10)
        with redirect_stdout(StringIO()) as out:
            dec.decode_words("intr", ring.put, ring.words, FakeResolver({}), False, advanced=ring.advanced)
        self.assertIn("possibly torn", out.getvalue())
        self.assertIn("10 -> 16", out.getvalue())
        with redirect_stderr(StringIO()):
            self.assertIsNone(dec.parse_dmesg_rings([header, changed, header])[1].advanced)
            self.assertIsNone(dec.parse_dmesg_rings([header, changed.replace("01:", "02:")])[1].advanced)

    def test_headerless_packed_tail_keeps_zero_timestamp(self) -> None:
        data = bytearray(96)
        data[:8] = b"f.c\0ok!\0"
        struct.pack_into("<QQIBB", data, 64, 0, 4, 10, 0, 1)
        res = dec.Resolver([dec.Region("fw", ".logging", 0, data)])
        meta = (2 << 48) | 64
        for ts in (0, 0x1234):
            for count, words in [(1, [meta, ts, 0]), (2, [meta, 5, meta, ts, 0, 0]), (3, [meta, 5, meta, 6, meta, ts])]:
                with redirect_stdout(StringIO()) as output:
                    self.assertEqual(dec.decode_words("init", None, words, res, False, "packed"), count)
                self.assertIn("put=unknown", output.getvalue())
                self.assertIn(f"ts={ts} f.c:10: ok!", output.getvalue())
        with redirect_stdout(StringIO()):
            self.assertEqual(dec.decode_words("init", 3, [meta, 5, 0], res, False, "packed"), 0)

    def test_resolve_ring_names_libos2_vs_libos3(self) -> None:
        self.assertEqual(
            dec.resolve_ring_names([0, 1], Path("gsp_tu10x.bin")),
            {0: "init", 1: "rm"},
        )
        self.assertEqual(
            dec.resolve_ring_names([0, 1], Path("gsp_ga10x.bin")),
            {0: "init", 1: "intr"},
        )
        self.assertEqual(
            dec.resolve_ring_names([0, 1], Path("gsp_ga10x.bin"), "libos2"),
            {0: "init", 1: "rm"},
        )
        self.assertEqual(
            dec.resolve_ring_names([0, 1, 2], Path("gsp_ga10x.bin")),
            {0: "init", 1: "intr", 2: "rm"},
        )

    def test_ring_words_unwraps_circular_buffer(self) -> None:
        blob = struct.pack("<5Q", 6, 0xA0, 0xA1, 0xA2, 0xA3)
        put, words = dec.ring_words(blob)
        self.assertEqual(put, 6)
        self.assertEqual(words, [0xA2, 0xA3, 0xA0, 0xA1])

    def test_raw_dump_limit_includes_put_counter(self) -> None:
        blob = struct.pack("<QQ", 1, 42).ljust(65536, b"\0")
        self.assertEqual(dec.ring_words(blob), (1, [42]))
        with self.assertRaisesRegex(ValueError, "65536"):
            dec.ring_words(blob + b"\0")
        with tempfile.TemporaryDirectory() as tmp:
            for name in ("gsplog_init.bin", "nvwin_gsplog_intr.bin"):
                path = Path(tmp, name)
                path.write_bytes(blob + b"\0")
                with patch.object(sys, "argv", ["decode", "--fw", str(path), "--logs-dir", tmp]), \
                        patch.object(dec, "parse_elf", return_value=([dec.Region("fw", "", 0, b"x")], [])), \
                        redirect_stderr(StringIO()) as err, redirect_stdout(StringIO()):
                    self.assertEqual(dec.main(), 1)
                self.assertIn(name, err.getvalue())
                path.unlink()

    def test_raw_ring_rejects_partial_qword(self) -> None:
        blob = struct.pack("<5Q", 6, 0xA0, 0xA1, 0xA2, 0xA3)
        for size in (7, len(blob) - 1):
            with self.subTest(size=size), self.assertRaisesRegex(ValueError, "partial qword"):
                dec.ring_words(blob[:size])

    def test_pointer_decoder_skips_unknown_word_and_reports_truncated_record(self) -> None:
        data = bytearray(64)
        data[:8] = b"f.c\0%u!\0"
        struct.pack_into("<QQIBB", data, 32, 0, 4, 10, 1, 1)
        res = dec.Resolver([dec.Region("fw", ".logging", 0, data)])
        with redirect_stdout(StringIO()) as output:
            self.assertEqual(dec.decode_words("rm", 4, [0xDEAD, 32, 42, 32], res, True, "pointer"), 1)
        self.assertIn("?? 0x000000000000dead", output.getvalue())
        self.assertIn("f.c:10: 42!", output.getvalue())
        self.assertIn("(truncated/missing args)", output.getvalue())

    def test_packed_trailer_decoding_matches_libos_log_cursor(self) -> None:
        base = 0x1_0000_0000
        fname = b"gsp/init.c\0"
        fmt = b"stage=%s rc=0x%x\0"
        arg_str = b"boot\0"
        meta_off = 0x40
        buf = bytearray(0x80)
        buf[0 : len(fname)] = fname
        buf[0x10 : 0x10 + len(fmt)] = fmt
        buf[0x30 : 0x30 + len(arg_str)] = arg_str
        struct.pack_into("<QQIBB", buf, meta_off, base, base + 0x10, 42, 2, 3)

        res = dec.Resolver([dec.Region("fw", ".logging", base, bytes(buf))])
        # 580 LibosLogCursor layout: [arg0, arg1, (task<<56)|(entry_qwords<<48)|meta_ptr, ts]
        meta_word = (5 << 56) | (4 << 48) | (base + meta_off)
        words: list[int | None] = [base + 0x30, 0x56, meta_word, 9999]
        recs, rem = dec.decode_packed_records(words, res)
        self.assertEqual(rem, 0)
        self.assertEqual(recs, [(0, 4, 5, 9999, "init.c", 42, 3, "stage=boot rc=0x56")])
        self.assertEqual(dec.decode_packed_records(words + [None] * 3, res), (recs, 0))
        self.assertEqual(dec.decode_packed_records(words[:-1] + [None], res), ([], 3))
        self.assertEqual(dec.decode_packed_records([None, *words[1:]], res), ([], 4))

        for gap in range(8, 12):
            damaged = words * 4
            damaged[gap] = None
            with redirect_stdout(StringIO()) as output:
                self.assertEqual(dec.decode_words("rm", 16, damaged, res, True, "packed"), 3)
            self.assertIn("4 unresolved", output.getvalue())
            self.assertIn(f"[{gap:5d}] ?? <missing>", output.getvalue())
            self.assertEqual([r[0] for r in dec.decode_packed_records(damaged, res)[0]], [0, 4, 12])
        # A word that looks like a trailer but has the wrong argument count cannot resynchronize the walk.
        bad = [*words, (2 << 48) | (base + meta_off), 10, None, *words]
        self.assertEqual([r[0] for r in dec.decode_packed_records(bad, res)[0]], [0, 7])
        self.assertEqual(dec.decode_packed_records([*words, 1, 2], res), ([], 6))


if __name__ == "__main__":
    unittest.main()
