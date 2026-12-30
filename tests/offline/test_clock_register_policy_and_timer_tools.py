#!/usr/bin/env python3
"""Offline tests for gpu_generate_clock_object_metadata,
gpu_generate_register_policy_oracle, gen_engine_set_tables,
timer-timeout-vgx-evidence, and timer-alarm-context-os-evidence.
"""
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import struct
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]


def _build_elf64_fixture(
    funcs: list[tuple[str, int, int, bool]],
    relocs: list[tuple[int, int, int, int]],
    modinfo: bytes = b"version=580.178.04\x00",
    undef_syms: list[str] = (),
    include_rela: bool = True,
    include_text_section_sym: bool = False,
) -> bytes:
    """Build a minimal valid 64-bit LE ELF with .text, .strtab, .symtab,
    .symtab_shndx (SHT_SYMTAB_SHNDX=18), optional .rela.text, .modinfo, and .shstrtab.

    `funcs` is [(name, offset, size, use_xindex), ...]; symbol 0 is STN_UNDEF.
    `relocs` is [(r_offset, sym_idx, r_type, r_addend), ...].
    """
    text_len = max((off + sz for _, off, sz, _ in funcs), default=32)
    text_bytes = bytes((i & 0xFF) for i in range(max(text_len, 32)))

    shstr = b"\x00.text\x00.strtab\x00.symtab\x00.symtab_shndx\x00.rela.text\x00.modinfo\x00.shstrtab\x00"
    strtab = bytearray(b"\x00")
    syms = [struct.pack("<IBBHQQ", 0, 0, 0, 0, 0, 0)]
    shndx_ext = [0]
    for name, off, sz, use_xindex in funcs:
        name_off = len(strtab)
        strtab.extend(name.encode("utf-8") + b"\x00")
        shndx = 0xFFFF if use_xindex else 1
        syms.append(struct.pack("<IBBHQQ", name_off, (1 << 4) | 2, 0, shndx, off, sz))
        shndx_ext.append(1 if use_xindex else 0)
    for name in undef_syms:
        name_off = len(strtab)
        strtab.extend(name.encode("utf-8") + b"\x00")
        syms.append(struct.pack("<IBBHQQ", name_off, (1 << 4) | 0, 0, 0, 0, 0))
        shndx_ext.append(0)
    if include_text_section_sym:
        # STT_SECTION (3) for .text (shndx=1)
        syms.append(struct.pack("<IBBHQQ", 0, 3, 0, 1, 0, 0))
        shndx_ext.append(0)
    symtab = b"".join(syms)
    symtab_shndx = struct.pack(f"<{len(shndx_ext)}I", *shndx_ext)
    rela_text = b"".join(
        struct.pack("<QQq", r_off, (sym_idx << 32) | r_type, r_addend)
        for r_off, sym_idx, r_type, r_addend in relocs
    )

    off_text = 64
    off_strtab = off_text + len(text_bytes)
    off_symtab = off_strtab + len(strtab)
    off_shndx = off_symtab + len(symtab)
    off_rela = off_shndx + len(symtab_shndx)
    off_modinfo = off_rela + (len(rela_text) if include_rela else 0)
    off_shstr = off_modinfo + len(modinfo)
    off_shdrs = off_shstr + len(shstr)

    def shdr(name_off, sh_type, flags, addr, offset, size, link, info, align, entsize):
        return struct.pack("<IIQQQQIIQQ", name_off, sh_type, flags, addr, offset, size, link, info, align, entsize)

    def _name_off(sec_name: bytes) -> int:
        return shstr.index(b"\x00" + sec_name + b"\x00") + 1

    shdr_list = [
        shdr(0, 0, 0, 0, 0, 0, 0, 0, 0, 0),
        shdr(_name_off(b".text"), 1, 6, 0, off_text, len(text_bytes), 0, 0, 16, 0),
        shdr(_name_off(b".strtab"), 3, 0, 0, off_strtab, len(strtab), 0, 0, 1, 0),
        shdr(_name_off(b".symtab"), 2, 0, 0, off_symtab, len(symtab), 2, 1, 8, 24),
        shdr(_name_off(b".symtab_shndx"), 18, 0, 0, off_shndx, len(symtab_shndx), 3, 0, 4, 4),
    ]
    if include_rela:
        shdr_list.append(shdr(_name_off(b".rela.text"), 4, 0, 0, off_rela, len(rela_text), 3, 1, 8, 24))
    shdr_list.append(shdr(_name_off(b".modinfo"), 1, 0, 0, off_modinfo, len(modinfo), 0, 0, 1, 0))
    shstr_idx = len(shdr_list)
    shdr_list.append(shdr(_name_off(b".shstrtab"), 3, 0, 0, off_shstr, len(shstr), 0, 0, 1, 0))

    ehdr = bytearray(64)
    ehdr[0:16] = b"\x7fELF\x02\x01\x01" + b"\x00" * 9
    struct.pack_into("<HHIQQQIHHHHHH", ehdr, 16, 1, 62, 1, 0, 0, off_shdrs, 0, 64, 0, 0, 64, len(shdr_list), shstr_idx)

    body = bytes(ehdr) + text_bytes + bytes(strtab) + symtab + symtab_shndx
    if include_rela:
        body += rela_text
    return body + modinfo + shstr + b"".join(shdr_list)


def _load(name: str, rel: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / rel)
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


class ClockRegisterPolicyAndTimerToolsTest(unittest.TestCase):
    def test_all_five_scripts_are_import_safe(self):
        for rel in (
            "tools/gpu_generate_clock_object_metadata.py",
            "tools/gpu_generate_register_policy_oracle.py",
            "tools/gen_engine_set_tables.py",
            "tools/timer-timeout-vgx-evidence.py",
            "tools/timer-alarm-context-os-evidence.py",
        ):
            mod = _load(Path(rel).stem.replace("-", "_"), rel)
            self.assertTrue(callable(mod.main))

    def test_gen_engine_set_tables_cli_and_rustfmt_and_number_under_O(self):
        mod = _load("gen_engine_set_tables", "tools/gen_engine_set_tables.py")
        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as ctx:
                mod.main(["--unknown"])
            self.assertEqual(ctx.exception.code, 2)
        with self.assertRaisesRegex(SystemExit, "unexpected symbol name"):
            mod.number("bad_symbol")
        with mock.patch.dict(os.environ, {"RUSTFMT": "/custom/rustfmt"}, clear=True):
            self.assertEqual(mod.find_rustfmt(), "/custom/rustfmt")
        with tempfile.TemporaryDirectory() as tmp:
            fake = Path(tmp) / "bin/rustfmt"
            fake.parent.mkdir(parents=True)
            fake.write_text("", encoding="utf-8")
            with (
                mock.patch.dict(os.environ, {"CARGO_HOME": tmp}, clear=True),
                mock.patch.object(shutil, "which", return_value=None),
            ):
                self.assertEqual(mod.find_rustfmt(), str(fake))

    def test_rm_object_sha256_rejection_under_O(self):
        for rel in (
            "tools/gpu_generate_clock_object_metadata.py",
            "tools/gpu_generate_register_policy_oracle.py",
        ):
            mod = _load(Path(rel).stem, rel)
            with tempfile.TemporaryDirectory() as tmp:
                fake = Path(tmp) / "nv-kernel.o_binary"
                fake.write_bytes(b"corrupt")
                with mock.patch.dict(os.environ, {"NV_RS_RM_OBJECT": str(fake)}, clear=True):
                    self.assertEqual(mod.find_rm_object(), fake)
                    with self.assertRaisesRegex(SystemExit, "sha256 mismatch"):
                        mod.main(["--check"])

    def test_alarm_cli_missing_explicit_module_produces_no_output(self):
        alarm = _load("timer_alarm_context_os_evidence", "tools/timer-alarm-context-os-evidence.py")
        missing = Path("/synthetic/missing.ko")
        fallback = Path("/synthetic/fallback.ko")
        stdout = io.StringIO()
        with (
            mock.patch.dict(os.environ, {"NV_RS_NVIDIA_KO": str(fallback)}, clear=True),
            mock.patch.object(Path, "is_file", autospec=True, side_effect=lambda path: path == fallback),
            mock.patch.object(Path, "read_bytes", autospec=True) as read_module,
            mock.patch.object(Path, "write_text", autospec=True) as write_report,
            contextlib.redirect_stdout(stdout),
        ):
            with self.assertRaisesRegex(SystemExit, "Explicit --nvidia-ko not found"):
                alarm.main(["--nvidia-ko", str(missing)])

        self.assertEqual(stdout.getvalue(), "")
        read_module.assert_not_called()
        write_report.assert_not_called()

    def test_timer_evidence_portable_nvidia_ko_discovery(self):
        vgx = _load("timer_timeout_vgx_evidence", "tools/timer-timeout-vgx-evidence.py")
        alarm = _load("timer_alarm_context_os_evidence", "tools/timer-alarm-context-os-evidence.py")
        clk = _load("gpu_generate_clock_object_metadata", "tools/gpu_generate_clock_object_metadata.py")
        reg = _load("gpu_generate_register_policy_oracle", "tools/gpu_generate_register_policy_oracle.py")
        with tempfile.TemporaryDirectory() as tmp:
            fake_ko = Path(tmp) / "nvidia.ko"
            fake_ko.write_bytes(b"not-elf")
            missing = Path(tmp) / "missing.ko"
            with mock.patch.dict(os.environ, {"NV_RS_NVIDIA_KO": str(fake_ko), "NV_RS_RM_OBJECT": str(fake_ko)}, clear=True):
                self.assertEqual(vgx.find_nvidia_ko(), fake_ko)
                self.assertEqual(alarm.find_nvidia_ko(), fake_ko)
                with self.assertRaisesRegex(SystemExit, "Explicit --nvidia-ko not found"):
                    vgx.find_nvidia_ko(missing)
                with self.assertRaisesRegex(SystemExit, "Explicit --rm-object not found"):
                    vgx.find_rm_object(missing)
                with self.assertRaisesRegex(SystemExit, "Explicit --nvidia-ko not found"):
                    alarm.find_nvidia_ko(missing)
                with self.assertRaisesRegex(SystemExit, "not a valid 64-bit"):
                    alarm.main([])
            with mock.patch.dict(os.environ, {"NV_RS_NVIDIA_KO": str(missing), "NV_RS_RM_OBJECT": str(missing)}, clear=True):
                with self.assertRaisesRegex(SystemExit, "NV_RS_NVIDIA_KO not found"):
                    vgx.find_nvidia_ko()
                with self.assertRaisesRegex(SystemExit, "NV_RS_RM_OBJECT not found"):
                    vgx.find_rm_object()
                with self.assertRaisesRegex(SystemExit, "NV_RS_NVIDIA_KO not found"):
                    alarm.find_nvidia_ko()
                with self.assertRaisesRegex(SystemExit, "NV_RS_RM_OBJECT not found"):
                    clk.find_rm_object()
                with self.assertRaisesRegex(SystemExit, "NV_RS_RM_OBJECT not found"):
                    reg.find_rm_object()

    def test_valid_elf64_readers_sections_xindex_and_relocations(self):
        clk = _load("gpu_generate_clock_object_metadata", "tools/gpu_generate_clock_object_metadata.py")
        reg = _load("gpu_generate_register_policy_oracle", "tools/gpu_generate_register_policy_oracle.py")
        vgx = _load("timer_timeout_vgx_evidence", "tools/timer-timeout-vgx-evidence.py")
        alarm = _load("timer_alarm_context_os_evidence", "tools/timer-alarm-context-os-evidence.py")

        # Symbol 1 uses standard shndx=1; symbol 2 uses SHN_XINDEX (0xFFFF) resolved via SHT_SYMTAB_SHNDX -> 1.
        # Include an alias at os_execute_work_item's offset (0x60) plus a .text STT_SECTION symbol (idx 6)
        # to verify section-relative relocations prefer WANTED names over trailing aliases.
        raw = _build_elf64_fixture(
            funcs=[
                ("nv_create_nano_timer", 0x00, 0x20, False),
                ("nv_jiffy_timer_callback_typed_data", 0x20, 0x20, True),
                ("os_queue_work_item", 0x40, 0x20, False),
                ("os_execute_work_item", 0x60, 0x20, True),
                ("os_execute_work_item_alias", 0x60, 0x20, False),
            ],
            relocs=[
                (0x08, 2, 11, 0),    # nv_create_nano_timer -> nv_jiffy_timer_callback_typed_data
                (0x48, 6, 11, 0x60), # os_queue_work_item -> .text+0x60 (must resolve to os_execute_work_item)
            ],
            include_text_section_sym=True,
        )

        # Verify all 4 ELF readers parse sections and resolve SHN_XINDEX -> section 1 (.text).
        for _mod, parse_fn, sym_fn in (
            (clk, clk.parse_elf64, clk.load_symbols),
            (vgx, vgx._parse_elf64, vgx._load_symbols),
            (alarm, alarm._parse_elf64, alarm._load_symbols),
        ):
            sections, by_name = parse_fn(raw)
            self.assertIn(".text", by_name)
            self.assertIn(".rela.text", by_name)
            syms = sym_fn(raw, sections, by_name[".symtab"])
            by_sym = {s[0]: s for s in syms}
            self.assertEqual(by_sym["nv_jiffy_timer_callback_typed_data"][1], by_name[".text"])
            self.assertEqual(by_sym["os_execute_work_item"][1], by_name[".text"])

        sections, by_name = reg.parse_elf64(raw)
        reg_syms = reg.load_symbols(raw, sections, by_name[".symtab"])
        self.assertEqual(reg_syms[2], (by_name[".text"], 0x20))
        self.assertEqual(reg_syms[4], (by_name[".text"], 0x60))

        # Verify timer-timeout-vgx-evidence.symbol() reads relocations on the valid ELF.
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            ko_full = t / "nvidia_full.ko"
            ko_full.write_bytes(raw)
            info = vgx.symbol(ko_full, "nv_create_nano_timer")
            self.assertEqual(info["section"], ".text")
            self.assertEqual(
                [r["target"] for r in info["relocations"]],
                ["nv_jiffy_timer_callback_typed_data"],
            )

            # Verify timer-alarm-context-os-evidence confirms claim when evidence is present...
            with mock.patch.object(alarm, "ROOT", t), contextlib.redirect_stdout(io.StringIO()):
                alarm.main(["--nvidia-ko", str(ko_full)])
            rep_full = json.loads((t / "reports/timer-alarm-context-os-evidence.json").read_text())
            self.assertTrue(rep_full["jiffy_branch_confirmed"])
            self.assertTrue(rep_full["rm_work_queue_confirmed"])
            self.assertIn("confirms jiffy timer branch", rep_full["claim"])

            # ...and does NOT overstate the claim when wanted symbols are absent, SHN_UNDEF,
            # or when the ELF omits .rela.text altogether.
            ko_empty = t / "nvidia_empty.ko"
            ko_empty.write_bytes(
                _build_elf64_fixture(
                    funcs=[("unrelated_fn", 0x0, 0x20, False)],
                    relocs=[],
                    undef_syms=["nv_create_nano_timer", "os_queue_work_item"],
                    include_rela=False,
                )
            )
            with mock.patch.object(alarm, "ROOT", t), contextlib.redirect_stdout(io.StringIO()):
                alarm.main(["--nvidia-ko", str(ko_empty)])
            rep_empty = json.loads((t / "reports/timer-alarm-context-os-evidence.json").read_text())
            self.assertFalse(rep_empty["functions"]["nv_create_nano_timer"]["present"])
            self.assertFalse(rep_empty["jiffy_branch_confirmed"])
            self.assertFalse(rep_empty["rm_work_queue_confirmed"])
            self.assertIn("incomplete", rep_empty["claim"])


if __name__ == "__main__":
    unittest.main()
