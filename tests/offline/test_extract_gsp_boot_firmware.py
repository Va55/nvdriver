#!/usr/bin/env python3
"""Offline unit tests for tools/extract_gsp_boot_firmware.py."""

from __future__ import annotations

import hashlib
import io
import os
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
import zlib
from contextlib import redirect_stdout
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))

import extract_gsp_boot_firmware as extractor  # noqa: E402


def _raw_deflate(payload: bytes) -> bytes:
    comp = zlib.compressobj(wbits=-zlib.MAX_WBITS)
    return comp.compress(payload) + comp.flush()


def _make_bindata_pvt_elf64(chip_key: str) -> tuple[bytes, dict[int, bytes]]:
    """Build an ET_REL ELF64 object using `g_bindata_pvt[]` + `.rela.data`."""
    _chip_id, chip_upper = extractor.CHIPS[chip_key]
    boot_chip = "TU102" if chip_key == "tu116" else chip_upper

    payloads: list[tuple[int, str, bytes, bytes, int]] = []
    for kind, archive, label in extractor.SECTION_SPECS:
        target = boot_chip if archive == "GspRmBoot" else chip_upper
        sym = f"kgspBinArchive{archive}_{target}_BINDATA_LABEL_{label}_data"
        # SIG_DBG & patch scalars are stored uncompressed (`flags = 0x08` / `0`), while
        # images and headers carry `BINDATA_FLAG_COMPRESSED = 0x01`.
        uncompressed = label in ("SIG_DBG", "PATCH_LOC", "PATCH_META", "PATCH_SIG", "NUM_SIGS")
        plain = bytes([(kind + i) & 0xff for i in range(64 if "SIG" in label else 16)])
        if uncompressed:
            stored = plain
            flags = 0x08 if label == "SIG_DBG" else 0
        else:
            stored = _raw_deflate(plain)
            flags = 0x01 | 0x08
        payloads.append((kind, sym, plain, stored, flags))

    bl_desc = struct.pack("<6I", 0xfd, 0, 0, 0x200, 0x200, 0x100)
    bl_img = bytes(range(128))
    # Put kind 30 (24-byte RM_FLCN_BL_DESC) before compressed kind 31 and keep an
    # uncompressed non-8-byte-aligned scalar (`NUM_SIGS`, 4 bytes padded to 8 in
    # .rodata) last so STT_SECTION + addend relocation loss causes a metadata/length
    # mismatch instead of silent fallback.
    payloads.append(
        (
            30,
            "ksec2BinArchiveBlUcode_TU102_BINDATA_LABEL_UCODE_DESC_data",
            bl_desc,
            bl_desc,
            0,
        )
    )
    payloads.append(
        (
            31,
            "ksec2BinArchiveBlUcode_TU102_BINDATA_LABEL_UCODE_IMAGE_data",
            bl_img,
            _raw_deflate(bl_img),
            0x01 | 0x08,
        )
    )
    # Move kind 29 (BooterUnloadUcode NUM_SIGS, 4 bytes padded to 8 in .rodata) to
    # the end so the STT_SECTION + addend relocation below exercises exact size trimming.
    num_sigs_idx = next(i for i, p in enumerate(payloads) if p[0] == 29)
    k29, sym29, _plain29, _stored29, flags29 = payloads.pop(num_sigs_idx)
    plain29 = struct.pack("<I", 1)
    payloads.append((k29, sym29, plain29, plain29, flags29))

    rodata = bytearray()
    pvt = bytearray(24)  # index 0 dummy entry
    sym_specs: list[tuple[str, int, int, int]] = []
    relas: list[tuple[int, int, int]] = []

    strtab = bytearray(b"\x00")
    symtab = bytearray(24)  # STN_UNDEF
    rodata_shndx = 1
    pvt_shndx = 2

    # First reserve all payload symbols in .rodata and record relocs into g_bindata_pvt[].
    for _idx, (_kind, sym, plain, stored, flags) in enumerate(payloads, start=1):
        data_off = len(rodata)
        # Pad array to 8-byte alignment to verify compressedSize truncation works.
        padded = stored + b"\x00" * ((-len(stored)) & 7)
        rodata.extend(padded)
        sym_idx = len(symtab) // 24
        name_off = len(strtab)
        strtab.extend(sym.encode("ascii") + b"\x00")
        symtab.extend(struct.pack("<IBBHQQ", name_off, 0, 0, rodata_shndx, data_off, len(padded)))
        sym_specs.append((sym, data_off, len(padded), sym_idx))

        pvt_entry_off = len(pvt)
        pvt.extend(struct.pack("<IIQII", len(plain), len(stored), 0, flags, 0))
        # R_X86_64_64 = 1, pData sits at +8 inside BINDATA_STORAGE_PVT.
        relas.append((pvt_entry_off + 8, (sym_idx << 32) | 1, 0))

    # Also test STT_SECTION + addend relocation style on the last payload!
    sec_sym_idx = len(symtab) // 24
    sec_name_off = len(strtab)
    strtab.extend(b".rodata\x00")
    symtab.extend(struct.pack("<IBBHQQ", sec_name_off, 3, 0, rodata_shndx, 0, 0))
    last_off = sym_specs[-1][1]
    last_r_off, _r_info, _r_add = relas[-1]
    relas[-1] = (last_r_off, (sec_sym_idx << 32) | 1, last_off)

    pvt_name_off = len(strtab)
    strtab.extend(b"g_bindata_pvt\x00")
    symtab.extend(struct.pack("<IBBHQQ", pvt_name_off, 0x11, 0, pvt_shndx, 0, len(pvt)))

    rela_bytes = b"".join(struct.pack("<QQq", ro, ri, ra) for ro, ri, ra in relas)

    shstrtab = bytearray(b"\x00")

    def add_sh(s: str) -> int:
        pos = len(shstrtab)
        shstrtab.extend(s.encode("ascii") + b"\x00")
        return pos

    sh_rodata = add_sh(".rodata")
    sh_pvt = add_sh(".data.rel.ro")
    sh_rela = add_sh(".rela.data.rel.ro")
    sh_symtab = add_sh(".symtab")
    sh_strtab = add_sh(".strtab")
    sh_shstrtab = add_sh(".shstrtab")

    body = bytearray(64)
    rodata_off = len(body)
    body.extend(rodata)
    pvt_off = len(body)
    body.extend(pvt)
    rela_off = len(body)
    body.extend(rela_bytes)
    symtab_off = len(body)
    body.extend(symtab)
    strtab_off = len(body)
    body.extend(strtab)
    shstrtab_off = len(body)
    body.extend(shstrtab)
    shoff = len(body)

    def shdr(name: int, stype: int, off: int, size: int, link: int = 0, info: int = 0, entsz: int = 0) -> bytes:
        return struct.pack("<IIQQQQIIQQ", name, stype, 0, 0, off, size, link, info, 1, entsz)

    shdrs = [
        shdr(0, 0, 0, 0),
        shdr(sh_rodata, 1, rodata_off, len(rodata)),
        shdr(sh_pvt, 1, pvt_off, len(pvt)),
        shdr(sh_rela, 4, rela_off, len(rela_bytes), link=4, info=pvt_shndx, entsz=24),
        shdr(sh_symtab, 2, symtab_off, len(symtab), link=5, entsz=24),
        shdr(sh_strtab, 3, strtab_off, len(strtab)),
        shdr(sh_shstrtab, 3, shstrtab_off, len(shstrtab)),
    ]
    for s in shdrs:
        body.extend(s)

    body[:64] = struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01" + b"\x00" * 9,
        1,
        62,
        1,
        0,
        0,
        shoff,
        0,
        64,
        0,
        0,
        64,
        len(shdrs),
        6,
    )
    expected = {kind: plain for kind, _sym, plain, _stored, _flags in payloads}
    return bytes(body), expected


class ExtractGspBootFirmwareTests(unittest.TestCase):
    def test_rm_object_resolves_g_bindata_pvt_for_uncompressed_sig_dbg_and_compressed_images(self) -> None:
        blob, expected = _make_bindata_pvt_elf64("ga102")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            obj = root / "nv-kernel.o_binary"
            out = root / "ga102_boot.fw"
            obj.write_bytes(blob)
            buf = io.StringIO()
            with mock.patch.object(sys, "argv", ["extract_gsp_boot_firmware.py", "--rm-object", str(obj), "--chip", "ga102", "-o", str(out)]):
                with redirect_stdout(buf):
                    rc = extractor.main()
            self.assertEqual(rc, 0)
            pack = out.read_bytes()
            magic, ver, chip_id, count, _flags = struct.unpack_from("<8sIIII", pack, 0)
            self.assertEqual(magic, b"NVRSGB01")
            self.assertEqual(ver, 1)
            self.assertEqual(chip_id, 4)
            self.assertEqual(count, len(expected))
            self.assertEqual(pack[0x18:0x38], hashlib.sha256(blob).digest())
            seen_kinds: set[int] = set()
            for i in range(count):
                kind, off, size, _rsv = struct.unpack_from("<IIII", pack, 0x38 + i * 16)
                self.assertNotIn(kind, seen_kinds)
                seen_kinds.add(kind)
                self.assertEqual(pack[off : off + size], expected[kind])
            self.assertEqual(seen_kinds, set(expected.keys()))
            parsed_syms = extractor._parse_elf_symbols(blob)
            self.assertIn(
                "ksec2BinArchiveBlUcode_TU102_BINDATA_LABEL_UCODE_DESC_storage_pvt",
                parsed_syms,
            )

    def test_truncated_elf64_section_table_exits_cleanly(self) -> None:
        blob, _ = _make_bindata_pvt_elf64("ga102")
        # Truncate partway through the section header table after a valid 64-byte ELF header.
        truncated = blob[:-16]
        with self.assertRaises(SystemExit) as ctx:
            extractor._parse_elf_symbols(truncated)
        self.assertIn("section header table", str(ctx.exception))

    def test_explicit_rm_object_overrides_nv_rs_620_src_and_env_only_fallback_works(self) -> None:
        blob, expected = _make_bindata_pvt_elf64("ga102")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            obj = root / "nv-kernel.o_binary"
            out = root / "ga102_boot.fw"
            obj.write_bytes(blob)
            bogus_620 = str(root / "nonexistent-620-src")

            # Explicit --rm-object must win even when NV_RS_620_SRC is set to a bad path.
            buf = io.StringIO()
            with mock.patch.dict(
                "os.environ",
                {"NV_RS_620_SRC": bogus_620, "NV_RS_ORIGINAL_BINARY": str(root / "unused")},
                clear=False,
            ):
                with mock.patch.object(
                    sys,
                    "argv",
                    ["extract_gsp_boot_firmware.py", "--rm-object", str(obj), "--chip", "ga102", "-o", str(out)],
                ):
                    with redirect_stdout(buf):
                        rc = extractor.main()
            self.assertEqual(rc, 0)
            pack = out.read_bytes()
            self.assertEqual(pack[0x18:0x38], hashlib.sha256(blob).digest())

            # Without explicit CLI flags, NV_RS_ORIGINAL_BINARY env-only mode still works.
            out_env = root / "ga102_env_boot.fw"
            buf2 = io.StringIO()
            with mock.patch.dict(
                "os.environ",
                {"NV_RS_ORIGINAL_BINARY": str(obj)},
                clear=False,
            ):
                with mock.patch.dict("os.environ", {}, clear=False) as env:
                    env.pop("NV_RS_620_SRC", None)
                    with mock.patch.object(
                        sys,
                        "argv",
                        ["extract_gsp_boot_firmware.py", "--chip", "ga102", "-o", str(out_env)],
                    ):
                        with redirect_stdout(buf2):
                            rc2 = extractor.main()
            self.assertEqual(rc2, 0)
            self.assertEqual(out_env.read_bytes(), pack)
            seen_kinds_env: set[int] = set()
            for i in range(len(expected)):
                kind, off, size, _rsv = struct.unpack_from("<IIII", pack, 0x38 + i * 16)
                self.assertNotIn(kind, seen_kinds_env)
                seen_kinds_env.add(kind)
                self.assertEqual(pack[off : off + size], expected[kind])
            self.assertEqual(seen_kinds_env, set(expected.keys()))

    def test_ga106_alias_produces_shared_ga102_pack_and_atomic_write_preserves_existing(self) -> None:
        blob, _expected = _make_bindata_pvt_elf64("ga102")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            obj = root / "nv-kernel.o_binary"
            out_ga102 = root / "ga102_boot.fw"
            out_ga106 = root / "ga106_boot.fw"
            obj.write_bytes(blob)

            with redirect_stdout(io.StringIO()):
                with mock.patch.object(
                    sys,
                    "argv",
                    ["extract_gsp_boot_firmware.py", "--rm-object", str(obj), "--chip", "ga102", "-o", str(out_ga102)],
                ):
                    self.assertEqual(extractor.main(), 0)
                with mock.patch.object(
                    sys,
                    "argv",
                    ["extract_gsp_boot_firmware.py", "--rm-object", str(obj), "--chip", "ga106", "-o", str(out_ga106)],
                ):
                    self.assertEqual(extractor.main(), 0)

            self.assertEqual(out_ga106.read_bytes(), out_ga102.read_bytes())
            self.assertEqual(extractor.resolve_chip_key("ga106"), "ga102")

            # Simulated failure during write must leave the existing output pack intact.
            prev = out_ga106.read_bytes()
            with mock.patch.object(extractor.os, "replace", side_effect=OSError("disk full")):
                with self.assertRaises(OSError):
                    extractor._atomic_write_bytes(out_ga106, b"corrupt")
            self.assertEqual(out_ga106.read_bytes(), prev)
            self.assertEqual(list(root.glob("*.tmp")), [])

    def test_rm_object_rejects_missing_sec2_bootloader_symbols(self) -> None:
        blob, _expected = _make_bindata_pvt_elf64("ga102")
        syms = extractor._parse_elf_symbols(blob)
        for missing_sym in (
            "ksec2BinArchiveBlUcode_TU102_BINDATA_LABEL_UCODE_DESC_data",
            "ksec2BinArchiveBlUcode_TU102_BINDATA_LABEL_UCODE_IMAGE_data",
        ):
            incomplete = dict(syms)
            incomplete.pop(missing_sym)
            with self.assertRaises(SystemExit) as ctx:
                extractor.build_pack_from_object(blob, incomplete, "ga102")
            self.assertIn("Sec2GenericBl", str(ctx.exception))

    def test_rm_object_rejects_out_of_file_sec2_descriptor_without_replacing_existing_pack(self) -> None:
        blob, _expected = _make_bindata_pvt_elf64("ga102")
        # Corrupt the .rodata section header so sh_offset + st_val + st_size extends past EOF,
        # while st_val + st_size remains within declared sh_size.
        corrupt = bytearray(blob)
        (e_shoff,) = struct.unpack_from("<Q", corrupt, 40)
        e_shentsize, _e_shnum, _e_shstrndx = struct.unpack_from("<HHH", corrupt, 58)
        rodata_sh_off = e_shoff + 1 * e_shentsize
        # sh_offset is at +24 inside Elf64_Shdr (<IIQQQQIIQQ)
        struct.pack_into("<Q", corrupt, rodata_sh_off + 24, len(corrupt) - 4)

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            good_obj = root / "good.o"
            bad_obj = root / "bad.o"
            out = root / "ga102_boot.fw"
            good_obj.write_bytes(blob)
            bad_obj.write_bytes(bytes(corrupt))

            with redirect_stdout(io.StringIO()):
                with mock.patch.object(
                    sys,
                    "argv",
                    ["extract_gsp_boot_firmware.py", "--rm-object", str(good_obj), "--chip", "ga102", "-o", str(out)],
                ):
                    self.assertEqual(extractor.main(), 0)
            original_pack = out.read_bytes()

            with self.assertRaises(SystemExit) as ctx:
                with mock.patch.object(
                    sys,
                    "argv",
                    ["extract_gsp_boot_firmware.py", "--rm-object", str(bad_obj), "--chip", "ga102", "-o", str(out)],
                ):
                    extractor.main()
            self.assertIn("truncated ELF64 payload", str(ctx.exception))
            self.assertEqual(out.read_bytes(), original_pack)

    def test_rm_object_rejects_invalid_sec2_descriptor_size(self) -> None:
        blob, _expected = _make_bindata_pvt_elf64("ga102")
        syms = extractor._parse_elf_symbols(blob)
        bl_desc_sym = "ksec2BinArchiveBlUcode_TU102_BINDATA_LABEL_UCODE_DESC_data"
        bl_desc_stor = bl_desc_sym[:-5] + "_storage_pvt"

        # 1. Raw symbol without storage metadata: truncated (< 24B) or oversized (> 24B).
        for bad_desc in (b"\x00" * 16, b"\x00" * 28):
            bad_syms = dict(syms)
            bad_syms.pop(bl_desc_stor, None)
            bad_syms[bl_desc_sym] = bad_desc
            with self.assertRaises(SystemExit) as ctx:
                extractor.build_pack_from_object(blob, bad_syms, "ga102")
            self.assertIn("Sec2GenericBl descriptor size", str(ctx.exception))

        # 2. Storage metadata present declaring an incomplete 16-byte descriptor.
        bad_stor_syms = dict(syms)
        bad_stor_syms[bl_desc_sym] = b"\x00" * 16
        bad_stor_syms[bl_desc_stor] = struct.pack("<IIQII", 16, 16, 0, 0, 0)
        with self.assertRaises(SystemExit) as ctx:
            extractor.build_pack_from_object(blob, bad_stor_syms, "ga102")
        self.assertIn("Sec2GenericBl descriptor size", str(ctx.exception))

    def test_rejects_empty_sec2_image_input_overwrite_and_distinguishes_stdout_error(self) -> None:
        blob, _expected = _make_bindata_pvt_elf64("ga102")
        syms = extractor._parse_elf_symbols(blob)
        bl_img_sym = "ksec2BinArchiveBlUcode_TU102_BINDATA_LABEL_UCODE_IMAGE_data"
        bl_img_stor = bl_img_sym[:-5] + "_storage_pvt"

        # 1. Empty uncompressed SEC2 bootloader image (declared actualSize=0) must be rejected.
        empty_img_syms = dict(syms)
        empty_img_syms[bl_img_sym] = b"\x00" * 8
        empty_img_syms[bl_img_stor] = struct.pack("<IIQII", 0, 0, 0, 0, 0)
        with self.assertRaises(SystemExit) as ctx:
            extractor.build_pack_from_object(blob, empty_img_syms, "ga102")
        self.assertIn("empty Sec2GenericBl image", str(ctx.exception))

        # 1b. Empty required GSP production image (kind=2, actualSize=0) must also be rejected.
        gsp_img_sym = "kgspBinArchiveGspRmBoot_GA102_BINDATA_LABEL_UCODE_IMAGE_PROD_data"
        gsp_img_stor = gsp_img_sym[:-5] + "_storage_pvt"
        empty_gsp_syms = dict(syms)
        empty_gsp_syms[gsp_img_sym] = b"\x00" * 8
        empty_gsp_syms[gsp_img_stor] = struct.pack("<IIQII", 0, 0, 0, 0, 0)
        with self.assertRaises(SystemExit) as ctx_gsp:
            extractor.build_pack_from_object(blob, empty_gsp_syms, "ga102")
        self.assertIn("empty required section kind=2", str(ctx_gsp.exception))

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            obj = root / "nv-kernel.o_binary"
            obj.write_bytes(blob)

            # 2a. Destination pointing at the --rm-object input must be rejected before overwrite.
            with self.assertRaises(SystemExit) as ctx_ow:
                with mock.patch.object(
                    sys,
                    "argv",
                    ["extract_gsp_boot_firmware.py", "--rm-object", str(obj), "--chip", "ga102", "-o", str(obj)],
                ):
                    extractor.main()
            self.assertIn("refusing to overwrite input", str(ctx_ow.exception))
            self.assertEqual(obj.read_bytes(), blob)

            # 2b. Destination pointing at a consumed --620-src bindata file must be rejected.
            src_root = root / "open-620"
            gen_dir = src_root / "src/nvidia/generated"
            gen_dir.mkdir(parents=True)
            consumed_bindata = gen_dir / "g_bindata_ksec2GetBinArchiveBlUcode_TU102.c"
            consumed_bindata.write_text("/* original bindata */\n")
            with self.assertRaises(SystemExit) as ctx_ow_src:
                with mock.patch.object(
                    sys,
                    "argv",
                    [
                        "extract_gsp_boot_firmware.py",
                        "--620-src",
                        str(src_root),
                        "--chip",
                        "ga102",
                        "-o",
                        str(consumed_bindata),
                    ],
                ):
                    extractor.main()
            self.assertIn("refusing to overwrite input", str(ctx_ow_src.exception))
            self.assertEqual(consumed_bindata.read_text(), "/* original bindata */\n")

            # 3. A stdout OSError after atomic commit returns EXIT_REPORT_ERROR_AFTER_WRITE (3)
            #    while leaving the committed pack intact on disk.
            out = root / "ga102_boot.fw"

            class _BrokenStdout:
                def write(self, _s: str) -> int:
                    raise BrokenPipeError("broken pipe")

                def flush(self) -> None:
                    pass

            err_buf = io.StringIO()
            with mock.patch.object(
                sys,
                "argv",
                ["extract_gsp_boot_firmware.py", "--rm-object", str(obj), "--chip", "ga102", "-o", str(out)],
            ), mock.patch.object(sys, "stdout", _BrokenStdout()), mock.patch.object(sys, "stderr", err_buf):
                rc = extractor.main()
            self.assertEqual(rc, extractor.EXIT_REPORT_ERROR_AFTER_WRITE)
            self.assertTrue(out.read_bytes().startswith(b"NVRSGB01"))
            self.assertIn("atomically committed", err_buf.getvalue())

            # 4. Real subprocess with a closed stdout pipe must exit with status 3 (not 120)
            #    and emit the full committed pack_sha256 on stderr.
            out_pipe = root / "ga102_pipe_boot.fw"
            r_fd, w_fd = os.pipe()
            os.close(r_fd)
            try:
                proc = subprocess.run(
                    [
                        sys.executable,
                        str(ROOT / "tools/extract_gsp_boot_firmware.py"),
                        "--rm-object",
                        str(obj),
                        "--chip",
                        "ga102",
                        "-o",
                        str(out_pipe),
                    ],
                    stdout=w_fd,
                    stderr=subprocess.PIPE,
                    text=True,
                    check=False,
                    timeout=60,
                )
            finally:
                os.close(w_fd)
            self.assertEqual(proc.returncode, extractor.EXIT_REPORT_ERROR_AFTER_WRITE)
            committed = out_pipe.read_bytes()
            self.assertTrue(committed.startswith(b"NVRSGB01"))
            self.assertIn(f"pack_sha256={hashlib.sha256(committed).hexdigest()}", proc.stderr)


if __name__ == "__main__":
    unittest.main()
