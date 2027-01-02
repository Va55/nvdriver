#!/usr/bin/env python3
"""Unicorn characterization of 11 stock 580.178.04 InfoROM-locate helper functions.

Executes original `nv-kernel.o_binary` machine code under Unicorn (read-only) with
external callees, vtable/HAL slots, and `nv_printf` replaced by stubs, checking
return values, struct mutations, function-pointer stores, and unified ordered
call traces. It does not read, compile, or execute any Rust source code.

Covered symbols (all 11 uncovered stock symbols in src/nvidia/src/gpu/inforom_locate.rs):
  - _nv000055rm (0x24e560, 199 B): read & store DCB header version (+0x510/+0x17c), 0x41 flag
  - _nv000059rm (0x24e6a0, 430 B): DCB version >0x3f gate, _nv000071rm/_nv000057rm/_nv000058rm
  - _nv037150rm (0x7732c0,  69 B): set inforom+0x670 = 1 or return 0x1f on NULL
  - _nv037356rm (0x7733c0, 379 B): OBJINFOROM PreInitLocked cache (+0x660) & rollback
  - _nv049679rm (0xd614d0,   7 B): OS fallback returning 0
  - _nv049706rm (0xd6cf00, 355 B): GPU-lost PCI ID mismatch check & notification sequence
  - _nv051519rm (0x9c1b80, 152 B): SPI device constructor dispatch (type 1 vs non-1)
  - _nv057303rm (0x9c3f10, 596 B): SPI read path (PMU fast path, reset flags, PMGR/SPI sequence)
  - _nv057316rm (0x9c1980, 357 B): SPI child init (_nv017924rm/_nv017916rm/_nv016119rm/_nv017929rm)
  - _nv059935rm (0x25fb70, 877 B): adapter InfoROM/SPI bring-up (incl. _nv059935rm.cold)
  - _nv059940rm (0x25b740, 256 B): DCB table offset lookup, _nv000059rm, OR of +0x188..+0x200

Deferred: none (all 11 target symbols are covered).

Key [A] observations vs src/nvidia/src/gpu/inforom_locate.rs:
  - _nv049706rm checks gpu+0x915 and compares *(*(r12+0x108)+0x20) with *(*r12+8) without a
    cached-zero guard; it delegates setting gpu+0x91d=1 to _nv031166rm and always returns 0.
    Its NULL-gpu branch skips +0x9d8 load but still dereferences 0x915(%rbx) at +0x29.
  - _nv057303rm skips reset flags (+0x917/+0x918/+0x926) on its PMU fast path (_nv057344rm,
    which receives all 6 args including offset), ignores gpu+0x91d on its normal path, and
    proceeds if pmgr+0x218 returns 0x56.
  - _nv057316rm writes .rodata+0x4d4f860 (relocated to _nv016119rm) into arg2+0x20 (spi+0x1e8
    when _nv059935rm passes spi+0x1c8); _nv059935rm then dispatches slot 0 of that table
    (defensively checking spi+0x1e8 == NULL at 0x25fcbf, cold path 0x25fe80).
  - _nv000059rm does not return early for DCB version <=0x3f: it clears +0x510/+0x17c,
    updates gpu+0x6a58, calls _nv000058rm, and tail-calls _nv000282rm when gpu+0x1f70 != 0.

Every check runs identically under `python3`, `python3 -O`, and `python3 -OO`
(no bare `assert`). No hardware is touched.
"""
from __future__ import annotations

import argparse
import bisect
import struct
import sys
from pathlib import Path
from typing import Callable

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

from _binary_path import REFERENCE_580_SHA256, resolve_580_binary, verify_580_binary  # noqa: E402

TEXT, RODATA, DATA, STACK, STOP, STUBS = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x70000000,
)
DATA_MAP_SIZE, STACK_MAP_SIZE = 0x20000, 0x10000

GPU, OBJ, VBIOS, DCB, INFOROM, INFOROM_HAL, PMGR = (
    DATA, DATA + 0x7000, DATA + 0x7600, DATA + 0x7C00,
    DATA + 0x8000, DATA + 0x8800, DATA + 0x8A00,
)
SPI, PMU, PMU_SUB, PMU_SUB2, DEV, DEV_NEW, DEV_18024 = (
    DATA + 0x9000, DATA + 0x9400, DATA + 0xA400, DATA + 0xA600,
    DATA + 0xB000, DATA + 0xB400, DATA + 0xB800,
)
OBJ_1F70, OBJ_2058, OBJ_20E8, R12_NODE, R12_INNER = (
    DATA + 0xBC00, DATA + 0xD600, DATA + 0xDE00, DATA + 0xE200, DATA + 0xE400,
)
R12_108, R12_108_20, SERIAL_OBJ, SERIAL_1FA0, BUF, DESC = (
    DATA + 0xE500, DATA + 0xE700, DATA + 0xE900, DATA + 0xEB00,
    DATA + 0xED00, DATA + 0xF000,
)
FAKE_VBIOS_PTR, FAKE_SPI_DEV, ARG3_OBJ = DATA + 0xF400, DATA + 0xF600, DATA + 0xF800

INDIRECT_RAX = STUBS
STUB_NAMES = (
    "INFOROM_100", "INFOROM_HAL_18", "INFOROM_HAL_48", "INFOROM_HAL_50",
    "DCB_100", "PMGR_218", "PMGR_220", "PMGR_270", "SPI_1F8", "nv_printf",
)
STUB_ADDRS = {name: STUBS + 0x10 * (i + 1) for i, name in enumerate(STUB_NAMES)}

EXPECTED_SYMBOLS = {
    "_nv000055rm": (0x24E560, 199), "_nv000059rm": (0x24E6A0, 430),
    "_nv037150rm": (0x7732C0, 69),  "_nv037356rm": (0x7733C0, 379),
    "_nv049679rm": (0xD614D0, 7),   "_nv049706rm": (0xD6CF00, 355),
    "_nv051519rm": (0x9C1B80, 152), "_nv057303rm": (0x9C3F10, 596),
    "_nv057316rm": (0x9C1980, 357), "_nv059935rm": (0x25FB70, 877),
    "_nv059940rm": (0x25B740, 256),
}
ROOTS = tuple(EXPECTED_SYMBOLS.keys())
COLD_PATCHED = {"_nv059935rm.cold": (0x25FB40, 46)}

HOOKED_SYMS = (
    "_nv000056rm", "_nv000057rm", "_nv000058rm", "_nv000063rm", "_nv000071rm",
    "_nv000282rm", "_nv000802rm", "_nv005245rm", "_nv016119rm", "_nv017916rm",
    "_nv017924rm", "_nv017929rm", "_nv017931rm", "_nv018024rm", "_nv018074rm",
    "_nv020542rm", "_nv031021rm", "_nv031166rm", "_nv036784rm", "_nv036925rm",
    "_nv041410rm", "_nv046744rm", "_nv046745rm", "_nv046747rm", "_nv046764rm",
    "_nv047869rm", "_nv049086rm", "_nv052626rm", "_nv052705rm", "_nv057309rm",
    "_nv057310rm", "_nv057338rm", "_nv057339rm", "_nv057341rm", "_nv057344rm",
    "_nv060134rm", "_nv060179rm", "_nv060181rm",
)
DATA_PTR_SYMS, RODATA_SYMS = ("_nv057307rm",), ("_nv003109rm",)
SPI_VTBL_RODATA_OFF = 0x4D4F860

STATUS_GPU_LOST, STATUS_INVALID_ARG, STATUS_INVALID_STATE = 0x10, 0x1F, 0x40
STATUS_NOT_SUPPORTED, STATUS_TIMEOUT = 0x56, 0x65
CALLEE_SAVED_SENTINELS = (
    0x1122334455667788, 0x2233445566778899, 0x33445566778899AA,
    0x445566778899AABB, 0x5566778899AABBCC,
)


def fail_check(cond: bool, msg: str) -> None:
    if not cond:
        raise RuntimeError(f"oracle check failed: {msg}")


class InforomLocateOracle:
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64, Uc
        from unicorn.x86_const import (
            UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_R12, UC_X86_REG_R13,
            UC_X86_REG_R14, UC_X86_REG_R15, UC_X86_REG_RAX, UC_X86_REG_RBP,
            UC_X86_REG_RBX, UC_X86_REG_RCX, UC_X86_REG_RDI, UC_X86_REG_RDX,
            UC_X86_REG_RIP, UC_X86_REG_RSI, UC_X86_REG_RSP,
        )

        self._rax, self._rbp, self._rip, self._rsp = (
            UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RIP, UC_X86_REG_RSP,
        )
        self.callee_saved = (UC_X86_REG_RBX, UC_X86_REG_R12, UC_X86_REG_R13, UC_X86_REG_R14, UC_X86_REG_R15)
        self.arg_regs = (UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX, UC_X86_REG_RCX, UC_X86_REG_R8, UC_X86_REG_R9)
        self.checks = 0
        self.trace: list[tuple] = []
        self.state: dict[str, object] = {}

        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            secs = [elf.get_section_by_name(n) for n in (".symtab", ".text", ".rodata", ".rela.text", ".rela.rodata")]
            if any(s is None for s in secs):
                raise RuntimeError("missing required ELF section")
            symtab, text_sec, rodata_sec, rela_sec, rela_ro_sec = secs
            all_syms = list(symtab.iter_symbols())
            text, rodata_buf = bytearray(text_sec.data()), bytearray(rodata_sec.data())
            text_idx, rodata_idx = elf.get_section_index(".text"), elf.get_section_index(".rodata")
            relas = sorted((r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"]) for r in rela_sec.iter_relocations())
            ro_relas = [
                (r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in rela_ro_sec.iter_relocations()
                if r["r_offset"] == SPI_VTBL_RODATA_OFF
            ]

        grouped: dict[str, list] = {}
        entries: dict[int, str] = {}
        for sym in all_syms:
            if sym.name:
                grouped.setdefault(sym.name, []).append(sym)
                if sym["st_shndx"] == text_idx and sym["st_size"]:
                    entries.setdefault(sym["st_value"], sym.name)

        self.by_name: dict[str, object] = {}
        for name, expected_idx in [(n, text_idx) for n in ROOTS + tuple(COLD_PATCHED) + HOOKED_SYMS + DATA_PTR_SYMS] + [(n, rodata_idx) for n in RODATA_SYMS]:
            matches = grouped.get(name, [])
            if len(matches) != 1 or matches[0]["st_shndx"] != expected_idx:
                raise RuntimeError(f"expected unique symbol {name} in section {expected_idx}, found {len(matches)}")
            self.by_name[name] = matches[0]
        self.data_ptr_addrs = {n: TEXT + self.by_name[n]["st_value"] for n in DATA_PTR_SYMS}
        for name, (exp_off, exp_size) in {**EXPECTED_SYMBOLS, **COLD_PATCHED}.items():
            sym = self.by_name[name]
            if (sym["st_value"], sym["st_size"]) != (exp_off, exp_size):
                raise RuntimeError(f"{name} mismatch: (0x{sym['st_value']:x}, {sym['st_size']}) != (0x{exp_off:x}, {exp_size})")

        allowed_callees = set(ROOTS) | set(COLD_PATCHED) | set(HOOKED_SYMS) | {"nv_printf"}
        rela_offs, patched = [r[0] for r in relas], 0
        for name in ROOTS + tuple(COLD_PATCHED):
            start, size = self.by_name[name]["st_value"], self.by_name[name]["st_size"]
            for off, kind, sym_idx, addend in relas[bisect.bisect_left(rela_offs, start):bisect.bisect_left(rela_offs, start + size)]:
                target = all_syms[sym_idx]
                sh = target["st_shndx"]
                if target.name == "__x86_indirect_thunk_rax":
                    addr = INDIRECT_RAX
                elif target.name == "nv_printf" and sh == "SHN_UNDEF":
                    addr = STUB_ADDRS["nv_printf"]
                elif sh == "SHN_UNDEF":
                    raise RuntimeError(f"unexpected SHN_UNDEF {target.name!r} in {name}+0x{off - start:x}")
                elif sh == rodata_idx:
                    addr = RODATA + target["st_value"]
                elif sh == text_idx:
                    addr = TEXT + target["st_value"]
                    if kind in (2, 4) and off > 0 and text[off - 1] in (0xE8, 0xE9):
                        callee = entries.get(target["st_value"] + addend + 4)
                        if callee is None or callee not in allowed_callees:
                            raise RuntimeError(f"unexpected callee {callee!r} from {name}+0x{off - start:x}")
                    elif kind == 11 and target.name not in DATA_PTR_SYMS:
                        raise RuntimeError(f"unexpected text data ref {target.name!r} from {name}+0x{off - start:x}")
                else:
                    raise RuntimeError(f"unexpected section {sh!r} for {target.name!r} in {name}+0x{off - start:x}")
                value = addr + addend - (TEXT + off if kind in (2, 4) else 0)
                if kind not in (2, 4, 11) or not (-(1 << 31) <= value < (1 << 31)):
                    raise RuntimeError(f"bad reloc (kind={kind}, val={value:#x}) in {name}+0x{off - start:x}")
                struct.pack_into("<i", text, off, value)
                patched += 1

        if len(ro_relas) != 1:
            raise RuntimeError(f"expected unique .rela.rodata entry at {SPI_VTBL_RODATA_OFF:#x}, found {len(ro_relas)}")
        ro_kind, ro_sym_idx, ro_addend = ro_relas[0]
        ro_target = all_syms[ro_sym_idx]
        if ro_kind != 1 or ro_target["st_shndx"] != text_idx or ro_target["st_value"] + ro_addend != self.by_name["_nv016119rm"]["st_value"]:
            raise RuntimeError(f"unexpected .rela.rodata target at {SPI_VTBL_RODATA_OFF:#x}")
        struct.pack_into("<Q", rodata_buf, SPI_VTBL_RODATA_OFF, TEXT + self.by_name["_nv016119rm"]["st_value"])
        self.rodata = bytes(rodata_buf)
        if patched == 0:
            raise RuntimeError("no relocations were patched")

        self.uc = Uc(UC_ARCH_X86, UC_MODE_64)
        for base, size in ((TEXT, (len(text) + 4095) & ~4095), (RODATA, (len(self.rodata) + 4095) & ~4095), (DATA, DATA_MAP_SIZE), (STACK, STACK_MAP_SIZE), (STOP, 0x1000), (STUBS, 0x1000)):
            self.uc.mem_map(base, size)
        self.uc.mem_write(TEXT, bytes(text))
        self.uc.mem_write(RODATA, self.rodata)
        self.uc.hook_add(UC_HOOK_CODE, lambda e, _a, _s, _u: e.reg_write(self._rip, e.reg_read(self._rax)), begin=INDIRECT_RAX, end=INDIRECT_RAX)
        for sym_name in HOOKED_SYMS:
            e = TEXT + self.by_name[sym_name]["st_value"]
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(sym_name), begin=e, end=e)
        for stub_name, addr in STUB_ADDRS.items():
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(stub_name), begin=addr, end=addr)

    def check(self, cond: bool, msg: str) -> None:
        fail_check(cond, msg)
        self.checks += 1

    def wb(self, a: int, v: int) -> None: self.uc.mem_write(a, struct.pack("<B", v & 0xFF))
    def ww(self, a: int, v: int) -> None: self.uc.mem_write(a, struct.pack("<H", v & 0xFFFF))
    def wd(self, a: int, v: int) -> None: self.uc.mem_write(a, struct.pack("<I", v & 0xFFFFFFFF))
    def wq(self, a: int, v: int) -> None: self.uc.mem_write(a, struct.pack("<Q", v & 0xFFFFFFFFFFFFFFFF))
    def rb(self, a: int) -> int: return struct.unpack("<B", self.uc.mem_read(a, 1))[0]
    def rd(self, a: int) -> int: return struct.unpack("<I", self.uc.mem_read(a, 4))[0]
    def rq(self, a: int) -> int: return struct.unpack("<Q", self.uc.mem_read(a, 8))[0]

    def rcstr(self, addr: int) -> str:
        if RODATA <= addr < RODATA + len(self.rodata):
            off = addr - RODATA
            end = self.rodata.find(b"\x00", off)
            return self.rodata[off:end if end >= 0 else off + 128].decode("ascii", "replace")
        if DATA <= addr < DATA + DATA_MAP_SIZE:
            raw = bytes(self.uc.mem_read(addr, 64))
            return raw[:raw.find(b"\x00") if b"\x00" in raw else 64].decode("ascii", "replace")
        return ""

    def reset(self) -> None:
        self.uc.mem_write(DATA, b"\x00" * DATA_MAP_SIZE)
        self.uc.mem_write(STACK, b"\x00" * STACK_MAP_SIZE)
        self.trace.clear()
        self.state.clear()

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        ret = struct.unpack("<Q", emu.mem_read(rsp, 8))[0]
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, ret)

    def _make_hook(self, name: str) -> Callable:
        def hook(emu, _addr: int, _size: int, _user: object) -> None:
            args = [emu.reg_read(r) for r in self.arg_regs]
            self._leave(emu, self._dispatch(name, emu, args, emu.reg_read(self._rsp)))
        return hook

    def _dispatch(self, name: str, emu, args: list[int], rsp: int) -> int:
        st, a = self.state, args
        simple = {
            "_nv000063rm": ((name, a[0], a[1] & 0xFFFFFFFF), "nv63_ret"),
            "_nv000071rm": ((name, a[0], a[1] & 0xFFFFFFFF), "_nv000071rm_ret"),
            "_nv000057rm": ((name, a[0], a[1] & 0xFFFFFFFF), "_nv000057rm_ret"),
            "_nv000058rm": ((name, a[0]), "_nv000058rm_ret"),
            "_nv000282rm": ((name, a[0], a[1]), "_nv000282rm_ret"),
            "_nv060181rm": ((name, a[0], a[1]), "_nv060181rm_ret"),
            "_nv020542rm": ((name, a[0], a[1]), "_nv020542rm_ret"),
            "_nv046745rm": (("diag", name, a[0] & 0xFFFFFFFF), "nv46745_ret"),
            "_nv046744rm": (("diag", name, a[0] & 0xFFFFFFFF), None),
            "_nv046747rm": (("diag", name, a[0] & 0xFFFFFFFF, a[1] & 0xFFFFFFFF), None),
            "_nv036925rm": ((name, a[0], a[1]), "nv36925_ret"),
            "INFOROM_HAL_18": ((name, a[0], a[1], a[2], a[3] & 0xFFFFFFFF), "hal18_ret"),
            "INFOROM_HAL_48": ((name, a[0], a[1], a[2]), None),
            "INFOROM_HAL_50": ((name, a[0], a[1], a[2]), None),
            "_nv052626rm": ((name, a[0], a[1], a[2] & 0xFFFFFFFF), None),
            "INFOROM_100": ((name, a[0], a[1]), "inforom100_ret"),
            "_nv046764rm": ((name, a[0], a[1] & 0xFFFFFFFF, self.rcstr(a[2])), None),
            "_nv031021rm": ((name, a[0], a[1] & 0xFFFFFFFF, a[2] & 0xFFFFFFFF, a[3] & 0xFFFFFFFF, a[4] & 0xFFFFFFFF, a[5] & 0xFFFFFFFF), None),
            "_nv031166rm": ((name, a[0]), None),
            "_nv000802rm": ((name, a[0]), None),
            "_nv041410rm": ((name, a[0], a[1], a[2] & 0xFFFFFFFF, a[3] & 0xFFFFFFFF), None),
            "_nv057309rm": ((name, a[0], a[1], a[2]), "nv57309_ret"),
            "_nv017924rm": ((name, a[0]), "nv17924_ret"),
            "_nv057344rm": ((name, a[0], a[1], a[2], a[3] & 0xFFFFFFFF, a[4], a[5] & 0xFFFFFFFF), "nv57344_ret"),
            "PMGR_218": ((name, a[0], a[1], a[2] & 0xFFFFFFFF), "pmgr218_ret"),
            "_nv057339rm": ((name, a[0], a[1], a[2] & 0xFFFFFFFF), None),
            "_nv049086rm": ((name, a[0], a[1] & 0xFFFFFFFF), "nv49086_ret"),
            "_nv005245rm": ((name, a[0], a[1]), "nv5245_ret"),
            "_nv036784rm": ((name, a[0], a[1] & 0xFFFFFFFF, a[2] & 0xFFFFFFFF), None),
            "_nv060134rm": ((name, a[0], a[1] & 0xFFFFFFFF, a[2] & 0xFFFFFFFF, a[3] & 0xFFFFFFFF), None),
            "PMGR_270": ((name, a[0], a[1]), "pmgr270_ret"),
            "_nv018024rm": ((name, a[0]), "nv18024_ret"),
            "SPI_1F8": ((name, a[0], a[1], a[2] & 0xFFFFFFFF), None),
        }
        if name in simple:
            ev, key = simple[name]
            self.trace.append(ev)
            default = GPU if name == "_nv005245rm" else 0
            return int(st.get(key, default)) if key else 0
        if name == "_nv047869rm":
            tag = a[1] & 0xFFFFFFFF
            nargs = sum(1 for shift in (12, 8, 4, 0) if (tag >> shift) & 0xF)
            self.trace.append(("diag", name, a[0] & 0xFFFFFFFF, tag) + tuple(a[2 + i] & 0xFFFFFFFF for i in range(nargs)))
            return 0
        if name in ("_nv000056rm", "_nv018074rm"):
            out_k, ret_k = ("nv56_out", "nv56_ret") if name == "_nv000056rm" else ("nv18074_out", "nv18074_ret")
            self.trace.append((name, a[0], a[1]) if name == "_nv000056rm" else (name, a[0], a[1], a[2] & 0xFFFFFFFF, a[3]))
            if a[1] and out_k in st:
                self.wq(a[1], int(st[out_k]))
            return int(st.get(ret_k, 0))
        if name in ("DCB_100", "PMGR_220"):
            out_k, ret_k = ("dcb100_out", "dcb100_ret") if name == "DCB_100" else ("pmgr220_out", "pmgr220_ret")
            self.trace.append((name, a[0], a[1], a[2] if name == "DCB_100" else (self.rd(a[2]) if a[2] else 0)))
            if a[2] and out_k in st:
                self.wd(a[2], int(st[out_k]))
            return int(st.get(ret_k, 0))
        if name == "nv_printf":
            fmt = self.rcstr(a[1])
            tail = (self.rcstr(struct.unpack("<Q", emu.mem_read(rsp + 8, 8))[0]),) if "%s" in fmt else ()
            self.trace.append((name, a[0] & 0xFFFFFFFF, fmt, a[2] & 0xFFFFFFFF, a[3] & 0xFFFFFFFF, a[4] & 0xFFFFFFFF, a[5] & 0xFFFFFFFF) + tail)
            return 0
        if name == "_nv057310rm":
            self.trace.append((name, a[0], a[1], a[2] & 0xFFFFFFFF, a[3], self.rb(a[3]), self.rd(a[3] + 0x58), self.rd(a[3] + 0x60), self.rb(a[3] + 0x64), self.rb(a[3] + 0x65)))
            if a[1] and "nv57310_out" in st:
                self.wq(a[1], int(st["nv57310_out"]))
            return int(st.get("nv57310_ret", 0))
        if name == "_nv017916rm":
            self.trace.append((name, a[0], bytes(emu.mem_read(a[1], 3)) if a[1] else b"", a[2]))
            return int(st.get("nv17916_ret", 0))
        if name == "_nv016119rm":
            self.trace.append((name, a[0], a[1] & 0xFFFFFFFF))
            seq = st.get("nv16119_rets")
            return int(seq.pop(0)) if isinstance(seq, list) and seq else int(st.get("nv16119_ret", 0))
        if name == "_nv017929rm":
            self.trace.append((name, a[0]))
            if st.get("clear_spi_1e8_after_init"):
                self.wq(SPI + 0x1E8, 0)  # exercise _nv059935rm's defensive spi+0x1e8==NULL check
            return int(st.get("nv17929_ret", 0))
        if name == "_nv057338rm":
            s0 = struct.unpack("<Q", emu.mem_read(rsp + 8, 8))[0]
            self.trace.append((name, a[0], a[1], a[2] & 0xFFFFFFFF, a[3] & 0xFF, a[4] & 0xFF, a[5] & 0xFFFFFFFF, s0 & 0xFFFFFFFF))
            return int(st.get("nv57338_ret", 0))
        if name == "_nv057341rm":
            s0 = struct.unpack("<I", emu.mem_read(rsp + 8, 4))[0]
            self.trace.append((name, a[0], a[1], a[2] & 0xFFFFFFFF, a[3] & 0xFFFFFFFF, a[4] & 0xFFFFFFFF, a[5], s0))
            return int(st.get("nv57341_ret", 0))
        if name == "_nv060179rm":
            self.trace.append((name, a[0], a[2] & 0xFFFFFFFF, a[3] & 0xFFFFFFFF, self.rcstr(a[4])))
            if a[1] and "nv60179_val" in st:
                self.wd(a[1] + 0x10, int(st["nv60179_val"]))
            return int(st.get("nv60179_ret", 0))
        if name == "_nv052705rm":
            self.trace.append((name, a[1] & 0xFF, a[2] & 0xFFFFFFFF))
            if a[0] and a[2]:
                self.uc.mem_write(a[0], bytes([a[1] & 0xFF]) * (a[2] & 0xFFFFFFFF))
            return 0
        if name == "_nv017931rm":
            s0, s1 = struct.unpack("<QQ", emu.mem_read(rsp + 8, 16))
            self.trace.append((name, a[0], a[1], a[2], a[3] & 0xFFFFFFFF, a[4] & 0xFFFFFFFF, a[5] & 0xFFFFFFFF, s0 & 0xFFFFFFFF, s1 & 0xFFFFFFFF))
            return int(st.get("nv17931_ret", 0))
        raise RuntimeError(f"unhandled hook {name}")

    def call(
        self, name: str, *args: int, stack_args: tuple[int, ...] = (),
        rax_init: int = 0xDEADBEEFCAFEBABE,
        expect_fault: tuple[int, str] | None = None,
        full_rax: bool = False,
    ) -> int:
        from unicorn import UcError

        entry, rsp0, rbp0 = TEXT + self.by_name[name]["st_value"], STACK + STACK_MAP_SIZE - 0x2000, STACK + STACK_MAP_SIZE - 0x1000
        for idx, val in enumerate(stack_args):
            self.wq(rsp0 + 8 * (idx + 1), val)
        self.wq(rsp0, STOP)
        self.uc.reg_write(self._rsp, rsp0)
        self.uc.reg_write(self._rbp, rbp0)
        self.uc.reg_write(self._rax, rax_init)
        for reg, val in zip(self.callee_saved, CALLEE_SAVED_SENTINELS):
            self.uc.reg_write(reg, val)
        for reg in self.arg_regs:
            self.uc.reg_write(reg, 0)
        for reg, val in zip(self.arg_regs, args):
            self.uc.reg_write(reg, val & 0xFFFFFFFFFFFFFFFF)
        if expect_fault is not None:
            exp_rip, exp_kind = expect_fault
            try:
                self.uc.emu_start(entry, STOP, count=20000)
            except UcError as exc:
                self.check(self.uc.reg_read(self._rip) == exp_rip and exp_kind in str(exc), f"{name} fault: {exc} rip={self.uc.reg_read(self._rip):#x}")
                return 0
            raise RuntimeError(f"{name} unexpectedly returned without faulting at {exp_rip:#x}")
        self.uc.emu_start(entry, STOP, count=20000)
        self.check(self.uc.reg_read(self._rip) == STOP, f"{name} did not reach STOP")
        self.check(self.uc.reg_read(self._rsp) == rsp0 + 8, f"{name} RSP imbalance")
        self.check(self.uc.reg_read(self._rbp) == rbp0, f"{name} RBP imbalance")
        for reg, sentinel in zip(self.callee_saved, CALLEE_SAVED_SENTINELS):
            self.check(self.uc.reg_read(reg) == sentinel, f"{name} clobbered callee-saved reg")
        rax = self.uc.reg_read(self._rax)
        return rax if full_rax else (rax & 0xFFFFFFFF)

    def run_all(self) -> int:
        for fn in (
            self._test_self_probe, self._test_nv049679rm, self._test_nv037150rm,
            self._test_nv037356rm, self._test_nv000055rm, self._test_nv000059rm,
            self._test_nv059940rm, self._test_nv051519rm, self._test_nv057316rm,
            self._test_nv057303rm, self._test_nv049706rm, self._test_nv059935rm,
        ):
            fn()
        return self.checks

    def _test_self_probe(self) -> None:
        raised = False
        try:
            fail_check(False, "self-probe")
        except RuntimeError:
            raised = True
        self.check(raised, "fail_check must raise even under -O/-OO")

    def _test_nv049679rm(self) -> None:
        self.reset()
        self.check(self.call("_nv049679rm", GPU, 0x1234, 0x5678, rax_init=0xFFFFFFFFDEADBEEF) == 0 and self.trace == [], "_nv049679rm")

    def _test_nv037150rm(self) -> None:
        self.reset(); self.wb(INFOROM + 0x66F, 0xAA); self.wb(INFOROM + 0x671, 0xBB)
        self.check(self.call("_nv037150rm", GPU, INFOROM, rax_init=0x7777) == 0 and self.rb(INFOROM + 0x670) == 1 and self.rb(INFOROM + 0x66F) == 0xAA and self.rb(INFOROM + 0x671) == 0xBB and self.trace == [], "_nv037150rm ok")
        self.reset()
        self.check(self.call("_nv037150rm", GPU, 0) == STATUS_INVALID_ARG and self.trace == [("diag", "_nv047869rm", 0x0E2C7CD5, 0x026B0000), ("diag", "_nv046745rm", 0x026B)], "_nv037150rm NULL")

    def _test_nv037356rm(self) -> None:
        for g, i, tag, code in ((0, INFOROM, 0x03260000, 0x0326), (GPU, 0, 0x03270000, 0x0327)):
            self.reset()
            self.check(self.call("_nv037356rm", g, i) == STATUS_INVALID_ARG and self.trace == [("diag", "_nv047869rm", 0x0E2C7CD5, tag), ("diag", "_nv046745rm", code)], f"_nv037356rm NULL {code:#x}")
        self.reset(); self.wq(INFOROM + 0x660, INFOROM_HAL)
        self.check(self.call("_nv037356rm", GPU, INFOROM) == 0 and self.trace == [], "cached +0x660")
        self.reset()
        self.check(self.call("_nv037356rm", GPU, INFOROM) == STATUS_NOT_SUPPORTED and self.rq(INFOROM + 0x660) == 0 and self.trace == [("_nv036925rm", GPU, INFOROM)], "hal NULL")

        def setup_hal(with_pmu: bool = True) -> None:
            self.reset()
            for off, stn in ((0x18, "INFOROM_HAL_18"), (0x48, "INFOROM_HAL_48"), (0x50, "INFOROM_HAL_50")):
                self.wq(INFOROM_HAL + off, STUB_ADDRS[stn])
            self.wq(INFOROM + 0x100, STUB_ADDRS["INFOROM_100"])
            self.wq(GPU + 0x2120, PMU if with_pmu else 0)
            self.state["nv36925_ret"] = INFOROM_HAL

        for with_pmu in (True, False):
            setup_hal(with_pmu)
            exp = [("_nv036925rm", GPU, INFOROM), ("INFOROM_HAL_18", GPU, INFOROM, INFOROM_HAL, 1)]
            if with_pmu:
                exp.append(("_nv052626rm", GPU, PMU + 0xE88, 0x0E163900))
            exp.append(("INFOROM_100", GPU, INFOROM))
            self.check(self.call("_nv037356rm", GPU, INFOROM) == 0 and self.rq(INFOROM + 0x660) == INFOROM_HAL and self.trace == exp, f"happy pmu={with_pmu}")
        for key, status, has_log, reached_100 in (
            ("hal18_ret", STATUS_INVALID_STATE, True, False), ("hal18_ret", STATUS_NOT_SUPPORTED, False, False),
            ("inforom100_ret", STATUS_TIMEOUT, True, True), ("inforom100_ret", STATUS_NOT_SUPPORTED, False, True),
        ):
            setup_hal(True); self.state[key] = status
            exp = [("_nv036925rm", GPU, INFOROM), ("INFOROM_HAL_18", GPU, INFOROM, INFOROM_HAL, 1)]
            if reached_100:
                exp.extend([("_nv052626rm", GPU, PMU + 0xE88, 0x0E163900), ("INFOROM_100", GPU, INFOROM)])
            if has_log:
                exp.append(("diag", "_nv047869rm", 0x0E2C7CD5, 0x035E1000, status))
            exp.extend([("INFOROM_HAL_48", GPU, INFOROM, INFOROM_HAL), ("INFOROM_HAL_50", GPU, INFOROM, INFOROM_HAL)])
            self.check(self.call("_nv037356rm", GPU, INFOROM) == status and self.rq(INFOROM + 0x660) == 0 and self.trace == exp, f"rollback {key}={status:#x}")

    def _test_nv000055rm(self) -> None:
        def setup(has_v2e8: bool = True, has_dcb: bool = True, has_1f70: bool = True) -> None:
            self.reset()
            self.wq(GPU + 0x20C8, VBIOS); self.wq(VBIOS + 0x2E8, FAKE_VBIOS_PTR if has_v2e8 else 0)
            self.wd(VBIOS + 0x510, 0xDEADBEEF); self.wq(GPU + 0x20D0, DCB if has_dcb else 0)
            self.wd(DCB + 0x17C, 0xCAFEBABE); self.wq(GPU + 0x1F70, OBJ_1F70 if has_1f70 else 0)

        setup(); self.state.update({"nv56_out": FAKE_VBIOS_PTR, "nv63_ret": 0x12340041})
        self.call("_nv000055rm", GPU, 0x4321)
        self.check(self.rd(VBIOS + 0x510) == 0x41 and self.rd(DCB + 0x17C) == 0x41 and self.rb(OBJ_1F70 + 0x1916) == 1 and self.trace[1] == ("_nv000063rm", FAKE_VBIOS_PTR, 0x4321), "_nv000055rm 0x41")
        for cfg, exp_v, exp_d, exp_f in (
            ({}, 0x40, 0x40, 0), ({"has_1f70": False}, 0x41, 0x41, 0),
            ({"has_v2e8": False}, 0xDEADBEEF, 0x40, 0), ({"has_dcb": False}, 0x40, 0xCAFEBABE, 0),
        ):
            setup(**cfg); self.state.update({"nv56_out": FAKE_VBIOS_PTR, "nv63_ret": exp_d if exp_d != 0xCAFEBABE else exp_v})
            self.call("_nv000055rm", GPU, 0x100)
            self.check(self.rd(VBIOS + 0x510) == exp_v and self.rd(DCB + 0x17C) == exp_d and self.rb(OBJ_1F70 + 0x1916) == exp_f, f"_nv000055rm {cfg}")
        for st_cfg in ({"nv56_ret": 0x56, "nv56_out": FAKE_VBIOS_PTR}, {"nv56_ret": 0, "nv56_out": 0}):
            setup(); self.state.update(st_cfg); self.call("_nv000055rm", GPU, 0x100)
            self.check(self.rd(VBIOS + 0x510) == 0 and self.rd(DCB + 0x17C) == 0 and self.rb(OBJ_1F70 + 0x1916) == 0 and not any(t[0] == "_nv000063rm" for t in self.trace), f"_nv000055rm zero {st_cfg}")

    def _test_nv000059rm(self) -> None:
        self.reset(); self.wq(GPU + 0x20C8, VBIOS); self.wq(VBIOS + 0x2E8, FAKE_VBIOS_PTR)
        self.wq(GPU + 0x20D0, DCB); self.wq(GPU + 0x1F70, OBJ_1F70); self.wb(GPU + 0x90F, 1); self.wb(GPU + 0x98B, 1)
        self.state.update({"nv56_out": FAKE_VBIOS_PTR, "nv63_ret": 0x40}); self.call("_nv000059rm", GPU, 0x555)
        self.check(self.rb(GPU + 0x6A58) == 1 and [t[0] for t in self.trace] == ["_nv000056rm", "_nv000063rm", "_nv000071rm", "_nv000057rm", "_nv000282rm"], "_nv000059rm 0x40")

        self.reset(); self.wq(GPU + 0x20C8, VBIOS); self.wq(VBIOS + 0x2E8, FAKE_VBIOS_PTR)
        self.wq(GPU + 0x20D0, DCB); self.wb(GPU + 0x90F, 1); self.wb(GPU + 0x98B, 0); self.wb(GPU + 0x6A58, 1)
        self.wd(VBIOS + 0x510, 0xDEADBEEF); self.wd(DCB + 0x17C, 0xCAFEBABE)
        self.state.update({"nv56_out": FAKE_VBIOS_PTR, "nv63_ret": 0x3F}); self.call("_nv000059rm", GPU, 0x555)
        self.check(self.rd(VBIOS + 0x510) == 0 and self.rd(DCB + 0x17C) == 0 and self.rb(GPU + 0x6A58) == 0 and [t[0] for t in self.trace] == ["_nv000056rm", "_nv000063rm", "_nv000058rm"], "_nv000059rm 0x3f")

        self.reset(); self.wq(GPU + 0x20D0, DCB); self.wq(GPU + 0x1F70, OBJ_1F70)
        self.state.update({"nv56_out": FAKE_VBIOS_PTR, "nv63_ret": 0x41}); self.call("_nv000059rm", GPU, 0x777)
        self.check(self.rd(DCB + 0x17C) == 0x41 and self.rb(OBJ_1F70 + 0x1916) == 1 and [t[0] for t in self.trace] == ["_nv000056rm", "_nv000063rm", "_nv000071rm", "_nv000057rm", "_nv000282rm"], "_nv000059rm dcb")

        self.reset(); self.wq(GPU + 0x1F70, OBJ_1F70)
        self.state.update({"nv56_out": FAKE_VBIOS_PTR, "nv63_ret": 0x41}); self.call("_nv000059rm", GPU, 0x888)
        self.check(
            self.trace[0][0] == "_nv000056rm" and STACK <= self.trace[0][2] < STACK + STACK_MAP_SIZE
            and self.trace == [
                ("_nv000056rm", GPU, self.trace[0][2]), ("_nv000063rm", FAKE_VBIOS_PTR, 0x888),
                ("diag", "_nv047869rm", 0x0E5A9EFE, 0x02840000), ("diag", "_nv047869rm", 0x0E5A9EFE, 0x02840000),
                ("_nv000058rm", GPU), ("_nv000282rm", GPU, OBJ_1F70),
            ],
            f"_nv000059rm both missing: {self.trace}",
        )

    def _test_nv059940rm(self) -> None:
        self.reset(); self.wq(GPU + 0x2058, OBJ_2058); self.wq(GPU + 0x20D0, DCB)
        self.wq(VBIOS + 0x2E8, FAKE_VBIOS_PTR); self.wq(DCB + 0x100, STUB_ADDRS["DCB_100"])
        self.wd(DCB + 0x184, 0xFFFFFFFF); self.wd(DCB + 0x188, 0x00010002); self.wd(DCB + 0x200, 0x00400080)
        self.wd(DCB + 0x204, 0x88888888); self.wd(DCB + 0x208, 0x11110000)
        self.state.update({"dcb100_out": 0x1234, "nv56_out": FAKE_VBIOS_PTR, "nv63_ret": 0x3F})
        self.call("_nv059940rm", GPU, VBIOS)
        self.check(
            self.rd(DCB + 0x180) == 0x1234 and self.rd(DCB + 0x204) == 0x00410082
            and [t[0] for t in self.trace] == ["_nv060181rm", "DCB_100", "_nv000056rm", "_nv000063rm", "_nv000058rm", "_nv020542rm"]
            and self.trace[3] == ("_nv000063rm", FAKE_VBIOS_PTR, 0x1234),
            f"_nv059940rm full: {self.trace}",
        )

        # DCB+0x100 is skipped only when BOTH dcb+0x12d!=0 and vbios+0x518!=0.
        for d12d, v518, skips in ((1, 1, True), (1, 0, False), (0, 1, False)):
            self.reset(); self.wq(GPU + 0x2058, OBJ_2058); self.wb(OBJ_2058 + 0x7E6, 1)
            self.wq(GPU + 0x20D0, DCB); self.wq(DCB + 0x100, STUB_ADDRS["DCB_100"])
            self.wb(DCB + 0x12D, d12d); self.wb(VBIOS + 0x518, v518)
            self.wd(VBIOS + 0x514, 0x9ABC); self.wd(DCB + 0x180, 0x5555AAAA)
            self.state.update({"dcb100_out": 0x2345, "nv56_out": FAKE_VBIOS_PTR, "nv63_ret": 0x3F})
            self.call("_nv059940rm", GPU, VBIOS)
            exp_off = 0x9ABC if skips else 0x2345
            self.check(
                self.rd(DCB + 0x180) == (0x5555AAAA if skips else 0x2345)
                and any(t[0] == "DCB_100" for t in self.trace) == (not skips)
                and ("_nv000063rm", FAKE_VBIOS_PTR, exp_off) in self.trace
                and not any(t[0] in ("_nv060181rm", "_nv020542rm") for t in self.trace),
                f"_nv059940rm skip ({d12d},{v518}): {self.trace}",
            )

        self.reset(); self.wq(GPU + 0x20D0, DCB); self.wq(DCB + 0x100, STUB_ADDRS["DCB_100"])
        self.wd(DCB + 0x180, 0xAAAAAAAA); self.wd(DCB + 0x204, 0xBBBBBBBB)
        self.state.update({"dcb100_ret": 0x56, "nv46745_ret": 0x1234})
        self.check(self.call("_nv059940rm", GPU, VBIOS) == 0x1234 and self.rd(DCB + 0x180) == 0xAAAAAAAA and self.rd(DCB + 0x204) == 0xBBBBBBBB and self.trace == [("DCB_100", GPU, DCB, VBIOS + 0x514), ("diag", "_nv047869rm", 0x0EDF7895, 0x0BD60000), ("diag", "_nv046745rm", 0x0BD6)], "_nv059940rm fail")

    def _test_nv051519rm(self) -> None:
        for ret in (0, 0x33):
            self.reset(); self.wb(DESC, 1); self.state.update({"nv57310_out": FAKE_SPI_DEV, "nv57310_ret": ret})
            rc = self.call("_nv051519rm", GPU, PMGR, DESC, full_rax=True)
            exp = [("_nv057310rm", GPU, self.trace[0][2], 0xA0, DESC, 1, 0, 0, 0, 0)] + ([("diag", "_nv047869rm", 0x0E543D9E, 0x01391000, 1)] if ret else [])
            self.check(rc == FAKE_SPI_DEV and self.trace[0][0] == "_nv057310rm" and STACK <= self.trace[0][2] < STACK + STACK_MAP_SIZE and self.trace == exp, f"_nv051519rm t1 {ret}")
        for st_cfg, exp_rc, exp_names in (
            ({"nv18074_out": FAKE_SPI_DEV, "nv18074_ret": 0, "nv57309_ret": 0}, FAKE_SPI_DEV, ["_nv018074rm", "_nv057309rm"]),
            ({"nv18074_out": 0, "nv18074_ret": 0x11}, 0, ["_nv018074rm", "diag"]),
            ({"nv18074_out": FAKE_SPI_DEV, "nv18074_ret": 0, "nv57309_ret": 0x22}, FAKE_SPI_DEV, ["_nv018074rm", "_nv057309rm", "diag"]),
        ):
            self.reset(); self.wb(DESC, 2); self.state.update(st_cfg)
            self.check(self.call("_nv051519rm", GPU, PMGR, DESC, full_rax=True) == exp_rc and [t[0] for t in self.trace] == exp_names, f"_nv051519rm t2 {st_cfg}")
            if "diag" in exp_names:
                self.check(self.trace[-1] == ("diag", "_nv047869rm", 0x0E543D9E, 0x01391000, 2), "_nv051519rm t2 diag")
        high_ptr = FAKE_SPI_DEV | (1 << 32)
        for desc_type, key in ((1, "nv57310_out"), (2, "nv18074_out")):
            self.reset(); self.wb(DESC, desc_type); self.state[key] = high_ptr
            rc = self.call("_nv051519rm", GPU, PMGR, DESC, full_rax=True)
            self.check(rc == high_ptr and rc != FAKE_SPI_DEV, f"_nv051519rm t{desc_type} high-bit ptr")

    def _test_nv057316rm(self) -> None:
        self.reset(); self.state["nv16119_ret"] = DEV
        rc = self.call("_nv057316rm", GPU, SPI)
        self.check(rc == 0 and self.rq(SPI + 0x20) == RODATA + SPI_VTBL_RODATA_OFF and self.trace[1][0] == "_nv017916rm" and STACK <= self.trace[1][3] < STACK + STACK_MAP_SIZE and self.trace == [("_nv017924rm", SPI), ("_nv017916rm", SPI + 0x170, b"p\x01\x00", self.trace[1][3]), ("_nv016119rm", SPI, 1), ("_nv017929rm", DEV)], "_nv057316rm ok")
        for overrides, exp_rc, exp_v20, exp_names, exp_diag in (
            ({"nv17924_ret": 0x11}, 0x11, 0, ["_nv017924rm"], [("diag", "_nv047869rm", 0x0E543D9E, 0x00691000, 0x11), ("diag", "_nv046747rm", 0x11, 0x69)]),
            ({"nv17916_ret": 0x22}, 0x22, 0, ["_nv017924rm", "_nv017916rm"], [("diag", "_nv047869rm", 0x0E543D9E, 0x006D1000, 0x22), ("diag", "_nv046747rm", 0x22, 0x6D)]),
            ({"nv16119_ret": 0}, 0x40, RODATA + SPI_VTBL_RODATA_OFF, ["_nv017924rm", "_nv017916rm", "_nv016119rm"], [("diag", "_nv046744rm", 0x2D3), ("diag", "_nv047869rm", 0x0E543D9E, 0x00761000, 0x40), ("diag", "_nv046747rm", 0x40, 0x76)]),
            ({"nv16119_ret": DEV, "nv17929_ret": 0x33}, 0x33, RODATA + SPI_VTBL_RODATA_OFF, ["_nv017924rm", "_nv017916rm", "_nv016119rm", "_nv017929rm"], [("diag", "_nv047869rm", 0x0E543D9E, 0x007C1000, 0x33), ("diag", "_nv046747rm", 0x33, 0x7C)]),
        ):
            self.reset(); self.state.update(overrides)
            rc = self.call("_nv057316rm", GPU, SPI)
            self.check(
                rc == exp_rc and self.rq(SPI + 0x20) == exp_v20
                and [t[0] for t in self.trace[:len(exp_names)]] == exp_names
                and self.trace[len(exp_names):] == exp_diag,
                f"_nv057316rm err {overrides}: {self.trace}",
            )

    def _test_nv057303rm(self) -> None:
        def setup_spi(fast: bool = False) -> None:
            self.reset()
            self.wq(PMGR + 0x218, STUB_ADDRS["PMGR_218"]); self.wq(PMGR + 0x220, STUB_ADDRS["PMGR_220"])
            self.wd(DEV + 0x58, 7); self.wd(DEV + 0x5C, 9); self.wd(DEV + 0x60, 0x1000)
            self.wb(DEV + 0x64, 1); self.wb(DEV + 0x65, 2)
            if fast:
                self.wq(GPU + 0x2120, PMU); self.wq(PMU + 0xB08, PMU_SUB); self.wq(PMU_SUB + 0x50, PMU_SUB2)
                self.wb(PMU_SUB2 + 0x583, 1); self.wb(PMU_SUB + 0x48, 0); self.wb(DEV + 0x66, 1); self.wb(SPI + 0x1A0, 1)

        for f_ret in (0, 0x44):
            setup_spi(True); self.wb(GPU + 0x917, 1); self.ww(GPU + 0x918, 1); self.wb(GPU + 0x926, 1)
            self.state["nv57344_ret"] = f_ret
            exp = [("_nv057344rm", GPU, SPI, DEV, 0x200, BUF, 0x80)] + ([("diag", "_nv047869rm", 0x0EE13BE7, 0x01B31110, 9, 0x200, f_ret)] if f_ret else [])
            self.check(self.call("_nv057303rm", GPU, SPI, PMGR, DEV, 0x200, BUF, stack_args=(0x80,)) == f_ret and self.trace == exp, f"_nv057303rm fast {f_ret}")
        for off, val, is_w in ((0x917, 1, False), (0x918, 0x0100, True), (0x926, 1, False)):
            setup_spi(False); (self.ww if is_w else self.wb)(GPU + off, val)
            self.check(self.call("_nv057303rm", GPU, SPI, PMGR, DEV, 0x200, BUF, stack_args=(0x80,)) == STATUS_GPU_LOST and self.trace == [], f"_nv057303rm reset {off:#x}")
        for st_cfg, exp_trace in (
            ({"pmgr220_out": 0x5000}, [("PMGR_218", GPU, PMGR, 0), ("PMGR_220", GPU, PMGR, 0x200), ("_nv057338rm", GPU, SPI, 7, 1, 2, 0x1000, 0), ("_nv057341rm", GPU, SPI, 7, 9, 0x5000, BUF, 0x80), ("PMGR_218", GPU, PMGR, 1), ("_nv057339rm", GPU, SPI, 7)]),
            ({"pmgr218_ret": STATUS_NOT_SUPPORTED}, [("PMGR_218", GPU, PMGR, 0), ("_nv057338rm", GPU, SPI, 7, 1, 2, 0x1000, 0), ("_nv057341rm", GPU, SPI, 7, 9, 0x200, BUF, 0x80), ("PMGR_218", GPU, PMGR, 1), ("_nv057339rm", GPU, SPI, 7)]),
        ):
            setup_spi(False); self.wb(GPU + 0x91D, 1); self.state.update(st_cfg)
            self.check(self.call("_nv057303rm", GPU, SPI, PMGR, DEV, 0x200, BUF, stack_args=(0x80,)) == 0 and self.trace == exp_trace, f"_nv057303rm {st_cfg}")
        for overrides, exp_rc, exp_prefix, exp_diag in (
            ({"pmgr218_ret": 0x55}, 0x55, [("PMGR_218", GPU, PMGR, 0)], ("diag", "_nv047869rm", 0x0EE13BE7, 0x07AF1000, 0x55)),
            ({"pmgr220_ret": 0x40}, 0x40, [("PMGR_218", GPU, PMGR, 0), ("PMGR_220", GPU, PMGR, 0x200)], ("diag", "_nv047869rm", 0x0EE13BE7, 0x07B91100, 0x200, 0x40)),
            ({"nv57338_ret": 0x31}, 0x31, [("PMGR_218", GPU, PMGR, 0), ("PMGR_220", GPU, PMGR, 0x200), ("_nv057338rm", GPU, SPI, 7, 1, 2, 0x1000, 0)], ("diag", "_nv047869rm", 0x0EE13BE7, 0x07C71100, 7, 0x31)),
            ({"nv57341_ret": 0x32}, 0x32, [("PMGR_218", GPU, PMGR, 0), ("PMGR_220", GPU, PMGR, 0x200), ("_nv057338rm", GPU, SPI, 7, 1, 2, 0x1000, 0), ("_nv057341rm", GPU, SPI, 7, 9, 0x200, BUF, 0x80)], ("diag", "_nv047869rm", 0x0EE13BE7, 0x07D11100, 9, 0x32)),
        ):
            setup_spi(False); self.state.update(overrides)
            self.check(
                self.call("_nv057303rm", GPU, SPI, PMGR, DEV, 0x200, BUF, stack_args=(0x80,)) == exp_rc
                and self.trace == exp_prefix + [exp_diag, ("PMGR_218", GPU, PMGR, 1), ("_nv057339rm", GPU, SPI, 7)],
                f"_nv057303rm err {overrides}: {self.trace}",
            )

    def _test_nv049706rm(self) -> None:
        self.reset()
        self.call("_nv049706rm", 0, expect_fault=(TEXT + 0xD6CF29, "UC_ERR_READ_UNMAPPED"))
        self.check(self.trace == [], "_nv049706rm NULL trace")

        def setup_lost(active: int, cached: int, live: int, serial: bytes = b"", e01: int = 0, f94d: int = 0) -> None:
            self.reset()
            self.wq(GPU + 0x9D8, R12_NODE); self.wq(R12_NODE, R12_INNER); self.wd(R12_INNER + 0x8, cached)
            self.wd(R12_NODE + 0x10, 0x0042); self.wd(R12_NODE + 0x14, 0x0003)
            self.wb(R12_NODE + 0x18, 0xB3); self.wb(R12_NODE + 0x19, 0x07); self.wb(R12_NODE + 0x1A, 0x02)
            self.wq(R12_NODE + 0x108, R12_108); self.wq(R12_108 + 0x20, R12_108_20); self.wd(R12_108_20, live)
            self.wb(GPU + 0x915, active); self.wb(GPU + 0xE01, e01); self.wb(GPU + 0x94D, f94d)
            if serial:
                self.wq(GPU + 0x4360, SERIAL_OBJ); self.uc.mem_write(SERIAL_OBJ + 0x1C, serial + b"\x00")
            self.wq(GPU + 0x1FA0, SERIAL_1FA0)

        for active, cached, live in ((0, 0x1DB410DE, 0xFFFFFFFF), (1, 0x1DB410DE, 0x1DB410DE)):
            setup_lost(active, cached, live)
            self.check(self.call("_nv049706rm", GPU) == 0 and self.trace == [], f"_nv049706rm noop {active}")
        setup_lost(1, 0x1DB410DE, 0xFFFFFFFF, serial=b"SN123456", e01=1, f94d=1)
        self.check(
            self.call("_nv049706rm", GPU, rax_init=0x12345) == 0 and self.rd(R12_NODE + 0x10) == 0x8042
            and self.trace == [
                ("_nv046764rm", GPU, 0x4F, "GPU has fallen off the bus."),
                ("_nv031021rm", GPU, 0xBF, 0, 0, 0x4F, 0),
                ("nv_printf", 4, "NVRM: GPU %04x:%02x:%02x.%x: GPU has fallen off the bus.\n", 3, 0xB3, 7, 2),
                ("nv_printf", 4, "NVRM: GPU %04x:%02x:%02x.%x: GPU serial number is %s.\n", 3, 0xB3, 7, 2, "SN123456"),
                ("_nv031166rm", GPU), ("_nv041410rm", GPU, SERIAL_1FA0, 0x4F, 0), ("_nv000802rm", GPU),
            ],
            f"_nv049706rm full: {self.trace}",
        )
        setup_lost(1, 0, 0x1DB410DE)
        self.check(self.call("_nv049706rm", GPU) == 0 and self.rd(R12_NODE + 0x10) == 0x0042 and [t[0] for t in self.trace] == ["_nv046764rm", "_nv031021rm", "nv_printf", "_nv031166rm", "_nv000802rm"], "_nv049706rm cached=0")

    def _test_nv059935rm(self) -> None:
        def setup_init(has_pmgr: bool = True, has_spi: bool = True, has_inforom: bool = True) -> None:
            self.reset()
            self.wq(GPU + 0x20E8, OBJ_20E8); self.wq(GPU + 0x22E8, PMGR if has_pmgr else 0)
            self.wq(GPU + 0x20F0, SPI if has_spi else 0); self.wq(GPU + 0x22E0, INFOROM if has_inforom else 0)
            self.wq(PMGR + 0x270, STUB_ADDRS["PMGR_270"]); self.wq(SPI + 0x1F8, STUB_ADDRS["SPI_1F8"])
            self.wd(ARG3_OBJ + 0x10, 0x25)
            self.wb(DEV_NEW + 0xA3, 0xAA); self.wb(DEV_18024 + 0x3, 0xBB); self.wb(INFOROM + 0x670, 0x55)
            self.state.update({"nv49086_ret": OBJ, "nv5245_ret": GPU, "nv16119_rets": [DEV, DEV_NEW], "nv18024_ret": DEV_18024, "nv57310_out": FAKE_SPI_DEV})

        setup_init(); rc = self.call("_nv059935rm", OBJ, 0x11, 0x22, ARG3_OBJ, 0)
        self.check(
            rc == 0 and self.rq(SPI + 0x1E8) == RODATA + SPI_VTBL_RODATA_OFF
            and self.rq(DEV_NEW + 0x118) == self.data_ptr_addrs["_nv057307rm"]
            and self.rb(DEV_NEW + 0xA0) == 0x0C and self.rb(DEV_NEW + 0xA3) == 0 and self.rb(DEV_18024 + 0x3) == 0 and self.rb(INFOROM + 0x670) == 1
            and [t[0] for t in self.trace] == [
                "_nv049086rm", "_nv049086rm", "_nv005245rm", "_nv049086rm", "_nv049086rm", "_nv005245rm",
                "_nv052705rm", "_nv017924rm", "_nv017916rm", "_nv016119rm", "_nv017929rm",
                "_nv016119rm", "_nv018024rm", "_nv017931rm", "_nv057310rm", "SPI_1F8",
            ]
            and ("_nv017931rm", GPU, DEV_NEW, DEV_NEW + 0xA8, 0x10, 0x20, 0x410, 0x43A60, 0) == self.trace[13]
            and STACK <= self.trace[14][2] < STACK + STACK_MAP_SIZE and STACK <= self.trace[14][4] < STACK + STACK_MAP_SIZE
            and self.trace[14] == ("_nv057310rm", GPU, self.trace[14][2], 0xA0, self.trace[14][4], 1, 0, 0x32, 0, 0)
            and self.trace[15] == ("SPI_1F8", SPI + 0x1C8, FAKE_SPI_DEV, 0),
            f"_nv059935rm happy: {self.trace}",
        )
        setup_init()
        self.check(self.call("_nv059935rm", OBJ, 0x11, 0x22, ARG3_OBJ, 0x40) == 0 and ("_nv036784rm", OBJ_20E8, 5, 2) in self.trace and ("_nv060134rm", OBJ, 0x22, 5, 2) in self.trace and ("PMGR_270", GPU, PMGR) in self.trace, "r8=0x40")
        setup_init(); self.state["nv60179_val"] = 0x0709
        self.check(self.call("_nv059935rm", OBJ, 0x11, 0x22, ARG3_OBJ, 0x41) == 0 and ("_nv060179rm", OBJ, 0x11, 0, "4b1w") in self.trace and ("_nv036784rm", OBJ_20E8, 9, 7) in self.trace and ("_nv060134rm", OBJ, 0x22, 9, 7) in self.trace, "r8=0x41")
        setup_init(); self.state["nv60179_ret"] = 0x40
        self.check(self.call("_nv059935rm", OBJ, 0x11, 0x22, ARG3_OBJ, 0x41) == 0xFFFF and ("diag", "_nv047869rm", 0x0EDF7895, 0x1B500000) in self.trace, "60179 fail")
        setup_init(); self.state["pmgr270_ret"] = 0x55
        self.check(self.call("_nv059935rm", OBJ, 0x11, 0x22, ARG3_OBJ, 0x40) == 0x55 and self.trace[-2:] == [("diag", "_nv047869rm", 0x0EDF7895, 0x1B851000, 0x55), ("diag", "_nv046747rm", 0x55, 0x1B85)], "pmgr270 fail")
        for has_pmgr, has_spi in ((False, True), (True, False)):
            setup_init(has_pmgr=has_pmgr, has_spi=has_spi)
            self.check(self.call("_nv059935rm", OBJ, 0x11, 0x22, ARG3_OBJ, 0) == 0 and not any(t[0] == "_nv052705rm" for t in self.trace), f"missing {has_pmgr}/{has_spi}")
        prefix = ["_nv049086rm", "_nv049086rm", "_nv005245rm", "_nv049086rm", "_nv049086rm", "_nv005245rm", "_nv052705rm"]
        for overrides, exp_mid, exp_tail in (
            ({"nv17924_ret": 0x11}, ["_nv017924rm"], [("diag", "_nv047869rm", 0x0E543D9E, 0x00691000, 0x11), ("diag", "_nv046747rm", 0x11, 0x69), ("diag", "_nv047869rm", 0x0EDF7895, 0x192A1000, 0x11)]),
            ({"clear_spi_1e8_after_init": True}, ["_nv017924rm", "_nv017916rm", "_nv016119rm", "_nv017929rm"], [("diag", "_nv046744rm", 0x213), ("diag", "_nv046744rm", 0x2D3), ("diag", "_nv047869rm", 0x0EDF7895, 0x19310000), ("diag", "_nv046745rm", 0x1931)]),
            ({"nv16119_rets": [DEV, 0]}, ["_nv017924rm", "_nv017916rm", "_nv016119rm", "_nv017929rm", "_nv016119rm"], [("diag", "_nv046744rm", 0x2D3), ("diag", "_nv047869rm", 0x0EDF7895, 0x19310000), ("diag", "_nv046745rm", 0x1931)]),
            ({"nv17931_ret": 0x22}, ["_nv017924rm", "_nv017916rm", "_nv016119rm", "_nv017929rm", "_nv016119rm", "_nv018024rm", "_nv017931rm"], [("diag", "_nv047869rm", 0x0EDF7895, 0x19431000, 0x22)]),
        ):
            setup_init(); self.state.update(overrides)
            self.check(
                self.call("_nv059935rm", OBJ, 0x11, 0x22, ARG3_OBJ, 0) == 0
                and self.rb(INFOROM + 0x670) == 0x55
                and [t[0] for t in self.trace[:len(prefix) + len(exp_mid)]] == prefix + exp_mid
                and self.trace[len(prefix) + len(exp_mid):] == exp_tail,
                f"init err {overrides}: {self.trace}",
            )
        setup_init(has_inforom=False); self.state.update({"nv57310_out": 0, "nv57310_ret": 0x33})
        self.check(self.call("_nv059935rm", OBJ, 0x11, 0x22, ARG3_OBJ, 0) == 0 and self.rb(INFOROM + 0x670) == 0x55 and not any(t[0] == "SPI_1F8" for t in self.trace), "no inforom/dev")
        setup_init(); self.state["nv18024_ret"] = 0
        self.call("_nv059935rm", OBJ, 0x11, 0x22, ARG3_OBJ, 0, expect_fault=(TEXT + 0x25FB64, "UC_ERR_WRITE_UNMAPPED"))
        self.check(self.rb(DEV_NEW + 0xA3) == 0 and self.rb(DEV_NEW + 0xA0) == 0x0C and self.trace[-2:] == [("diag", "_nv046744rm", 0x1E9), ("diag", "_nv046744rm", 0x299)], "_nv059935rm.cold")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=None, help="Path to 580.178.04 nv-kernel.o_binary")
    parser.add_argument("--no-verify", action="store_true", help="Skip SHA-256 verification")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 if nv-kernel.o_binary is absent")
    args = parser.parse_args()
    binary = args.binary if args.binary is not None else resolve_580_binary()
    if not binary.is_file():
        if args.skip_if_missing:
            print(f"SKIP: reference 580.178.04 binary not found: {binary}")
            return 0
        raise SystemExit(f"reference 580.178.04 binary not found: {binary}")
    if not args.no_verify:
        verify_580_binary(binary, REFERENCE_580_SHA256)
    total = InforomLocateOracle(binary).run_all()
    print(f"OK: {total} inforom_locate helper binary oracle checks passed ({len(ROOTS)} functions)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
