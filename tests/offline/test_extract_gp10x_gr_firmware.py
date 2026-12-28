#!/usr/bin/env python3
"""Offline tests for tools/extract_gp10x_gr_firmware.py.

The tests that read the stock object skip when the 580.178.04 nv-kernel.o_binary is not installed.
"""
import hashlib
import importlib.util
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
import zlib

ROOT = Path(__file__).resolve().parents[2]
TOOL = ROOT / "tools/extract_gp10x_gr_firmware.py"
if str(ROOT / "tools") not in sys.path:
    sys.path.insert(0, str(ROOT / "tools"))

from _binary_path import resolve_580_binary  # noqa: E402

# NV_RS_580_BINARY and the other overrides of tools/_binary_path.py apply here too.
STOCK_OBJ = resolve_580_binary()
EXPECTED_FILES = sorted(
    f"{name}.bin" for name in (
        "fecs_bl", "fecs_inst", "fecs_data", "fecs_sig", "gpccs_bl", "gpccs_inst", "gpccs_data",
        "gpccs_sig", "sw_ctx", "sw_nonctx", "sw_bundle_init", "sw_method_init",
    )
)


def _load():
    spec = importlib.util.spec_from_file_location("extract_gp10x_gr_firmware", TOOL)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def _run(*arguments):
    return subprocess.run([sys.executable, str(TOOL), *arguments], capture_output=True, text=True, check=False, timeout=60)


class ContainerFormatTest(unittest.TestCase):
    """No stock bytes: synthetic records only."""

    @classmethod
    def setUpClass(cls):
        cls.tool = _load()

    def test_pins_cover_every_selected_record_and_file(self):
        tool = self.tool
        wanted = {address for chip in tool.CHIPS.values() for address in chip.values()}
        wanted |= {address for pair in tool.BOOTLOADERS.values() for address in pair}
        self.assertEqual(wanted, set(tool.RECORD_SHA256))
        for chip in tool.CHIPS:
            self.assertEqual(sorted(f"{n}.bin" for n in tool.OUTPUT_SHA256[chip]), EXPECTED_FILES)

    def test_bootloader_file_layout_matches_the_loader(self):
        descriptor = struct.pack("<6I", 0x5E, 0, 0, 0x100, 0x100, 0x100)
        payload = bytes(range(256)) * 2
        data = self.tool.bootloader_file(descriptor, payload)
        self.assertEqual(len(data), 576)
        # gp107_wpr.rs graphics(): descriptor offset at +12, image start at +16, size at +20.
        magic, _version, _size, descriptor_at, image_at, image_size = struct.unpack_from("<6I", data)
        self.assertEqual((magic, descriptor_at, image_at, image_size), (0x3B1D14F0, 32, 64, 512))
        self.assertEqual(data[descriptor_at:descriptor_at + 24], descriptor)
        self.assertEqual(data[image_at:image_at + image_size], payload)
        with self.assertRaises(self.tool.ExtractError):
            self.tool.bootloader_file(descriptor, payload[:-1])

    def test_netlist_regions_need_each_of_0_to_7_once(self):
        def netlist(ids):
            blobs = [bytes([i]) * 8 for i in ids]
            start = 8 + 12 * len(ids)
            table = b"".join(struct.pack("<III", i, 8, start + 8 * n) for n, i in enumerate(ids))
            return struct.pack("<II", 0, len(ids)) + table + b"".join(blobs)

        regions = self.tool.netlist_regions(netlist([*range(8), 20]))
        self.assertEqual(sorted(regions), list(range(8)))
        self.assertEqual(regions[5], bytes([5]) * 8)
        for broken in (netlist(range(7)), netlist([*range(8), 3])):
            with self.assertRaises(self.tool.ExtractError):
                self.tool.netlist_regions(broken)

    def test_signature_and_table_checks(self):
        signature = bytearray(192)
        struct.pack_into("<4I", signature, 72, 2, 1, 2, 0)
        self.tool.check_signature("fecs", bytes(signature))
        for name, bad in (("gpccs", bytes(signature)), ("fecs", bytes(signature[:-1]))):
            with self.assertRaises(self.tool.ExtractError):
                self.tool.check_signature(name, bad)
        self.tool.check_table("sw_ctx", bytes(12 * 4096))
        for size in (0, 8, 12 * 4097):
            with self.assertRaises(self.tool.ExtractError):
                self.tool.check_table("sw_ctx", bytes(size))

    def test_missing_and_wrong_object_are_status_3(self):
        with tempfile.TemporaryDirectory() as tmp:
            missing = _run("--chip", "gp106", "--rm-object", f"{tmp}/none", "--out", f"{tmp}/out")
            self.assertEqual(missing.returncode, 3)
            self.assertIn("kernel object not found", missing.stderr)
            wrong = Path(tmp) / "wrong.o"
            wrong.write_bytes(b"not the driver")
            proc = _run("--chip", "gp106", "--rm-object", str(wrong), "--out", f"{tmp}/out")
            self.assertEqual(proc.returncode, 3)
            self.assertIn("not the 580.178.04 build", proc.stderr)
            self.assertFalse((Path(tmp) / "out").exists())
            self.assertNotIn("Traceback", proc.stderr)


def _raw_deflate(payload: bytes) -> bytes:
    packer = zlib.compressobj(wbits=-zlib.MAX_WBITS)
    return packer.compress(payload) + packer.flush()


def _synthetic_object(records, *, symbol_value=8, symbol_section=1, relocate=True):
    """A small ELF64 relocatable with `.rodata`, one symbol and `.rela.rodata`.

    `records` is a list of dicts: `stored` (the bytes kept in the object), `size` (the decoded size the descriptor
    declares), `flags`, and optionally `stored_size` (the stored length the descriptor declares). The descriptors
    come first, 24 bytes each, then the stored bytes. Each descriptor's pointer is a relocation against the symbol,
    which sits at `symbol_value` in `.rodata`, so the addend is the stored offset minus `symbol_value`.
    Returns the object bytes and the canonical address of each descriptor.
    """
    rodata = bytearray(24 * len(records))
    relocations = bytearray()
    for index, record in enumerate(records):
        stored_at = len(rodata)
        rodata += record["stored"]
        struct.pack_into("<IIQI", rodata, 24 * index, record["size"],
                         record.get("stored_size", len(record["stored"])), 0, record["flags"])
        if relocate:
            relocations += struct.pack("<QQq", 24 * index + 8, (1 << 32) | 1, stored_at - symbol_value)
    strtab = b"\x00blob\x00"
    symtab = bytes(24) + struct.pack("<IBBHQQ", 1, 0, 0, symbol_section, symbol_value, 0)
    names = b"\x00.rodata\x00.symtab\x00.strtab\x00.shstrtab\x00.rela.rodata\x00"
    body = bytearray(64)
    sections = [(0, 0, 0, 0, 0)]
    for name, kind, content, link in (
        (b".rodata", 1, bytes(rodata), 0), (b".symtab", 2, symtab, 3), (b".strtab", 3, strtab, 0),
        (b".shstrtab", 3, names, 0), (b".rela.rodata", 4, bytes(relocations), 2),
    ):
        sections.append((names.index(name), kind, len(body), len(content), link))
        body += content
    section_table = len(body)
    for name, kind, offset, size, link in sections:
        body += struct.pack("<IIQQQQIIQQ", name, kind, 0, 0, offset, size, link, 0, 1, 0)
    body[:64] = struct.pack("<16sHHIQQQIHHHHHH", b"\x7fELF\x02\x01\x01" + bytes(9), 1, 62, 1, 0, 0,
                            section_table, 0, 64, 0, 0, 64, len(sections), 4)
    return bytes(body), [0x0111D660 + 24 * index for index in range(len(records))]


class SyntheticObjectTest(unittest.TestCase):
    """Relocation and record decoding on an object built here: no stock bytes, never skipped."""

    @classmethod
    def setUpClass(cls):
        cls.tool = _load()

    def test_records_decode_through_the_relocation_addend(self):
        plain = bytes(range(200))
        packed_source = b"netlist row " * 40
        raw, (first, second) = _synthetic_object([
            {"stored": plain, "size": len(plain), "flags": 0},
            {"stored": _raw_deflate(packed_source), "size": len(packed_source), "flags": 1},
        ])
        self.assertEqual(self.tool.RODATA_BASE, 0x0111D660)
        rodata = self.tool.Rodata(raw)
        self.assertEqual(rodata.record(first), plain)
        self.assertEqual(rodata.record(second), packed_source)
        # The same object with the symbol elsewhere: only symbol value plus addend gives the stored bytes.
        moved, (first, second) = _synthetic_object([
            {"stored": plain, "size": len(plain), "flags": 0},
            {"stored": _raw_deflate(packed_source), "size": len(packed_source), "flags": 1},
        ], symbol_value=40)
        self.assertEqual(self.tool.Rodata(moved).record(second), packed_source)

    def test_truncated_and_wrongly_sized_records_are_refused(self):
        source = bytes(range(256)) * 4
        packed = _raw_deflate(source)
        raw, (cut, short, long_plain) = _synthetic_object([
            {"stored": packed[:-4], "size": len(source), "flags": 1},
            {"stored": packed, "size": len(source) - 1, "flags": 1},
            {"stored": b"abcd", "size": 5, "flags": 0},
        ])
        rodata = self.tool.Rodata(raw)
        for address, text in ((cut, "does not end inside its stored bytes"),
                              (short, "decodes to 1024 bytes, not 1023"),
                              (long_plain, "decodes to 4 bytes, not 5")):
            with self.assertRaisesRegex(self.tool.ExtractError, text):
                rodata.record(address)

    def test_out_of_bounds_and_unrelocated_records_are_refused(self):
        raw, (address,) = _synthetic_object([{"stored": b"abcd", "size": 4, "flags": 0, "stored_size": 4096}])
        rodata = self.tool.Rodata(raw)
        with self.assertRaisesRegex(self.tool.ExtractError, "is outside .rodata"):
            rodata.record(address)
        for outside in (self.tool.RODATA_BASE - 8, address + 4096):
            with self.assertRaisesRegex(self.tool.ExtractError, "is outside .rodata"):
                rodata.record(outside)
        raw, (address,) = _synthetic_object([{"stored": b"abcd", "size": 4, "flags": 0}], relocate=False)
        with self.assertRaisesRegex(self.tool.ExtractError, "no relocation at"):
            self.tool.Rodata(raw).record(address)
        raw, (address,) = _synthetic_object([{"stored": b"abcd", "size": 4, "flags": 0}], symbol_section=3)
        with self.assertRaisesRegex(self.tool.ExtractError, "does not point into .rodata"):
            self.tool.Rodata(raw).record(address)

    def test_a_pinned_digest_must_match_the_decoded_record(self):
        payload = b"signature record"
        raw, (address,) = _synthetic_object([{"stored": payload, "size": len(payload), "flags": 0}])
        rodata = self.tool.Rodata(raw)
        with mock.patch.dict(self.tool.RECORD_SHA256, {address: hashlib.sha256(payload).hexdigest()}):
            self.assertEqual(rodata.record(address), payload)
        with mock.patch.dict(self.tool.RECORD_SHA256, {address: hashlib.sha256(b"other").hexdigest()}):
            with self.assertRaisesRegex(self.tool.ExtractError, "does not match its pinned digest"):
                rodata.record(address)

    def test_the_object_is_read_once_so_the_checked_bytes_are_the_parsed_bytes(self):
        raw, _ = _synthetic_object([{"stored": b"abcd", "size": 4, "flags": 0}])
        with tempfile.TemporaryDirectory() as tmp:
            source = (Path(tmp) / "object.o").resolve()
            source.write_bytes(raw)
            reads = []
            real_read = Path.read_bytes

            def counting_read(path):
                if path == source:
                    reads.append(path)
                    if len(reads) > 1:
                        return b"replaced after the digest check"
                return real_read(path)

            with mock.patch.object(self.tool, "REFERENCE_580_SHA256", hashlib.sha256(raw).hexdigest()), \
                    mock.patch.object(Path, "read_bytes", counting_read):
                status = self.tool.main(["--chip", "gp106", "--rm-object", str(source), "--out", f"{tmp}/out"])
            # The synthetic object passes the digest check and then lacks the chip's records: status 3 from the
            # parsed bytes, which must be the bytes that were checked.
            self.assertEqual(status, 3)
            self.assertEqual(len(reads), 1)
            self.assertFalse((Path(tmp) / "out").exists())


class StockObjectTest(unittest.TestCase):
    def setUp(self):
        if not STOCK_OBJ.is_file():
            self.skipTest("580.178.04 nv-kernel.o_binary not present on host")

    def test_each_chip_writes_the_pinned_files_and_check_mode_agrees(self):
        tool = _load()
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "out"
            proc = _run("--chip", "all", "--rm-object", str(STOCK_OBJ), "--out", str(out))
            self.assertEqual(proc.returncode, 0, proc.stderr)
            for chip in tool.CHIPS:
                directory = out / "nvidia" / chip / "gr"
                self.assertEqual(sorted(p.name for p in directory.iterdir()), EXPECTED_FILES)
                for name, digest in tool.OUTPUT_SHA256[chip].items():
                    self.assertEqual(hashlib.sha256((directory / f"{name}.bin").read_bytes()).hexdigest(), digest)
            checked = _run("--chip", "gp106", "--check", "--rm-object", str(STOCK_OBJ), "--out", str(out))
            self.assertEqual(checked.returncode, 0, checked.stderr)
            (out / "nvidia/gp106/gr/fecs_sig.bin").write_bytes(b"x")
            stale = _run("--chip", "gp106", "--check", "--rm-object", str(STOCK_OBJ), "--out", str(out))
            self.assertNotEqual(stale.returncode, 0)
            self.assertIn("stale or missing", stale.stderr)


if __name__ == "__main__":
    unittest.main()
