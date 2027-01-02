#!/usr/bin/env python3
"""Unicorn binary oracle for 12 uncovered stock MemorySystem ZBC helpers.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code in
Unicorn against Python expectations (with stubbed vtable callbacks and helper
callees). It does NOT compile or execute Rust source code.

Pinned stock ELF functions verified against `.symtab` (in `.text`):
  - `_nv045159rm` (0x47e6a0, 0x000a bytes): MemorySystem+0xff0 table-size
    getter, returning 0x10 (16 entries per ZBC table).
  - `_nv045406rm` (0x470bd0, 0x001d bytes): colour-mask bit test using a
    32-bit shift `1u32 << (index & 31)` against the 64-bit mask at
    `memsys + 0x1410 + 0x20 * table_idx`.
  - `_nv045032rm` (0x470b50, 0x0071 bytes): lowest free colour index
    (`tzcnt`); when the mask is zero, logs `(0xe143622, 0x6070000)`, calls
    `_nv046751rm(4, 0x607)`, and tail-calls `memsys+0xff0`.
  - `_nv045027rm` (0x470ac0, 0x0081 bytes): highest free colour index
    (`63 - (bsr ^ 63)`); when the mask is zero, logs `(0xe143622, 0x5f40000)`,
    calls `_nv046751rm(4, 0x5f4)`, and tail-calls `memsys+0xff0`.
  - `_nv046052rm` (0x47e7e0, 0x006b bytes): depth duplicate lookup scanning
    `1..=depth_last` (`+0x16b0`) against request value `+0x20` and format
    `+0x34`; increments `references` (wrapping 32-bit) and returns 1 on match.
  - `_nv046054rm` (0x493c70, 0x006b bytes): stencil duplicate lookup scanning
    `1..=stencil_last` (`+0x16b8`) against request value `+0x24` and format
    `+0x34`; increments `references` (wrapping 32-bit) and returns 1 on match.
  - `_nv046051rm` (0x47e6b0, 0x0125 bytes): colour duplicate lookup
    (MemorySystem+0x1030) calling native `_nv045406rm`, checking
    `index <= default_colours (+0x16a8)` (shared across `table_idx`) or free
    mask bit, comparing graphics `+0x10`, format `+0x20` vs `req+0x34`, and
    LTC `+0x00`; logs `(0xeeac1f7, 0x105e0000)` and immediately returns 0 on
    LTC mismatch without scanning later entries.
  - `_nv044704rm` (0x48f150, 0x00a6 bytes): clear depth entries
    (MemorySystem+0xfe0) for `default_depths+1..=(0xf if byte(clear_all) else
    depth_last)`, zeroing each 12-byte entry before calling `memsys+0xfc8` and
    `_nv013332rm(gpu, idx, 1, 0)`, then unconditionally setting
    `depth_last = default_depths` and returning 0.
  - `_nv044706rm` (0x493bc0, 0x00a6 bytes): clear stencil entries
    (MemorySystem+0x1028), mirror of `_nv044704rm` using `0x15e8`,
    `+0x16b4`/`+0x16b8`, `memsys+0x1018`, and `_nv013330rm(gpu, idx, 1, 0)`.
  - `_nv045850rm` (0x489070, 0x0108 bytes): void LTC depth write
    (MemorySystem+0xfc8); calls `_nv045002rm(gpu, memsys, -1, &reg)` BEFORE
    checking `index > 0xf` (logs `0x1a20000` / `_nv046745rm(0x1a2)` and
    continues masking `index & 0xf`), then RMWs `0x338` and writes `0x34c`.
  - `_nv045854rm` (0x493d60, 0x0120 bytes): void LTC stencil write
    (MemorySystem+0x1018); checks `index > 0xf` (`0x1410000` /
    `_nv046745rm(0x141)`) BEFORE calling `_nv045002rm`, then RMWs `0x338` and
    writes full 32-bit `value` to `0x204` (no 0xff truncation).
  - `_nv045607rm` (0x47ca40, 0x012a bytes): LTC table clear
    (MemorySystem+0xfb0) calling native `_nv045406rm`; returns 0 immediately if
    `OBJMC+0x1ba != 0`, clears free colour entries above `default_colours` up
    to `memsys+0xff0()` via `memsys+0xfc0` and `GR+0x1440` with 16 zero bytes
    and count 4, then clears depth and stencil indices `1..15` (hardcoded
    `< 0x10`) via `memsys+0xfc8` and `memsys+0x1018`.

Fixture-hooked (not executed as native code):
  - `_nv047869rm`, `_nv046745rm`, `_nv046747rm`, `_nv046751rm` (diagnostics),
  - `_nv052694rm` (memory comparison; fails harness on NULL ptrs),
  - `_nv045002rm` (LTC broadcast register-object selector),
  - `_nv000333rm` (Graphics engine lookup),
  - `_nv013332rm`, `_nv013330rm` (GR depth/stencil format helpers),
  - `memsys+0xfc0`, `+0xfc8`, `+0xff0`, `+0x1018`, `GR+0x1440`, and
    register-object read/write vtable slots (`+0x28`, `+0x40`).

No hardware is touched.
"""

from __future__ import annotations

import argparse
import bisect
import struct
import sys
from pathlib import Path

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

from _binary_path import REFERENCE_580_SHA256, resolve_580_binary, verify_580_binary  # noqa: E402

DESCRIPTION = "Unicorn binary oracle for 12 uncovered stock MemorySystem ZBC helpers."
STATUS_OK, STATUS_OBJECT_NOT_FOUND, ENTRIES = 0x00, 0x57, 16
POISON_PTR = 0xDEADDEADDEADDEAD

PINNED_SYMBOLS = {
    "_nv045159rm": (0x47E6A0, 0x000A),
    "_nv045406rm": (0x470BD0, 0x001D),
    "_nv045032rm": (0x470B50, 0x0071),
    "_nv045027rm": (0x470AC0, 0x0081),
    "_nv046052rm": (0x47E7E0, 0x006B),
    "_nv046054rm": (0x493C70, 0x006B),
    "_nv046051rm": (0x47E6B0, 0x0125),
    "_nv044704rm": (0x48F150, 0x00A6),
    "_nv044706rm": (0x493BC0, 0x00A6),
    "_nv045850rm": (0x489070, 0x0108),
    "_nv045854rm": (0x493D60, 0x0120),
    "_nv045607rm": (0x47CA40, 0x012A),
}
ROOTS = tuple(PINNED_SYMBOLS.keys())
HOOKED = (
    "_nv047869rm", "_nv046745rm", "_nv046747rm", "_nv046751rm",
    "_nv052694rm", "_nv045002rm", "_nv000333rm", "_nv013332rm", "_nv013330rm",
)

TEXT, DATA, DATA_SIZE, STACK, STACK_SIZE, STOP = 0x10000000, 0x30000000, 0x20000, 0x40000000, 0x10000, 0x50000000
GPU, OBJMC, GR, MEMSYS = DATA, DATA + 0x2000, DATA + 0x3000, DATA + 0x4000
COLOUR_TBLS = (DATA + 0xE000, DATA + 0xE400)
REG_OBJ, REG_CTX, REG_VT, REQ_BUF = DATA + 0xF000, DATA + 0xF200, DATA + 0xF400, DATA + 0xF800
SENTINEL, INDIRECT = STOP, STOP + 0x100
STUB_NAMES = ("MEMSYS_FF0", "MEMSYS_FC0", "MEMSYS_FC8", "MEMSYS_1018", "GR_1440", "REG_READ", "REG_WRITE")
STUBS = {name: STOP + 0x200 + 0x10 * idx for idx, name in enumerate(STUB_NAMES)}

OFF_MEMSYS_FC0, OFF_MEMSYS_FC8, OFF_MEMSYS_FF0, OFF_MEMSYS_1018 = 0xFC0, 0xFC8, 0xFF0, 0x1018
OFF_COLOUR_PTR, OFF_COLOUR_MASK, OFF_COLOUR_LAST, OFF_TABLE_STRIDE = 0x1408, 0x1410, 0x1418, 0x20
OFF_DEPTH_TBL, OFF_STENCIL_TBL = 0x1528, 0x15E8
OFF_DEF_COL, OFF_DEF_DEPTH, OFF_DEPTH_LAST, OFF_DEF_STENCIL, OFF_STENCIL_LAST = 0x16A8, 0x16AC, 0x16B0, 0x16B4, 0x16B8
OFF_GPU_OBJMC, OFF_OBJMC_RESUME, OFF_GR_1440 = 0x1EA0, 0x1BA, 0x1440
OFF_REG_CTX, OFF_REG_VT_READ, OFF_REG_VT_WRITE, OFF_REQ_FORMAT = 0x50, 0x28, 0x40, 0x34
REG_LTC_IDX, REG_LTC_DEPTH, REG_LTC_STENCIL = 0x338, 0x34C, 0x204
TAG_LOW_HIGH, TAG_DUP_COLOUR, TAG_LTC_DEPTH, TAG_LTC_STENCIL = 0x0E143622, 0x0EEAC1F7, 0x0E461CE3, 0x0EE51FA0
R_X86_64_PC32, R_X86_64_PLT32, R_X86_64_32S = 2, 4, 11


def check(name: str, condition: bool, detail: str = "") -> None:
    if not condition:
        raise AssertionError(f"FAIL {name}" + (f" ({detail})" if detail else ""))


class OracleHarness:
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_HOOK_MEM_UNMAPPED, UC_MODE_64, Uc
        from unicorn.x86_const import (
            UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_RAX, UC_X86_REG_RBP,
            UC_X86_REG_RCX, UC_X86_REG_RDI, UC_X86_REG_RDX, UC_X86_REG_RIP,
            UC_X86_REG_RSI, UC_X86_REG_RSP,
        )

        self._regs = {"rax": UC_X86_REG_RAX, "rbp": UC_X86_REG_RBP, "rip": UC_X86_REG_RIP, "rsp": UC_X86_REG_RSP}
        self._arg_regs = (UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX, UC_X86_REG_RCX, UC_X86_REG_R8, UC_X86_REG_R9)
        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            symbols = list(elf.get_section_by_name(".symtab").iter_symbols())
            text = bytearray(elf.get_section_by_name(".text").data())
            text_shndx = elf.get_section_index(".text")
            relocations = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in elf.get_section_by_name(".rela.text").iter_relocations()
            )
            self.by_name = {}
            dups = set()
            for sym in symbols:
                if sym.name:
                    if sym.name in self.by_name:
                        dups.add(sym.name)
                    self.by_name[sym.name] = sym
            for sym_name, (exp_addr, exp_size) in PINNED_SYMBOLS.items():
                check(f"sym_unique_{sym_name}", sym_name not in dups)
                sym = self.by_name.get(sym_name)
                check(f"sym_present_{sym_name}", sym is not None and sym["st_shndx"] == text_shndx)
                check(
                    f"sym_pin_{sym_name}",
                    sym["st_value"] == exp_addr and sym["st_size"] == exp_size,
                    f"got ({sym['st_value']:#x}, {sym['st_size']:#x}), expected ({exp_addr:#x}, {exp_size:#x})",
                )
            for sym_name in HOOKED:
                check(f"hook_unique_{sym_name}", sym_name not in dups and sym_name in self.by_name)

        reloc_offsets = [r[0] for r in relocations]
        for sym_name in ROOTS:
            start, size = self.by_name[sym_name]["st_value"], self.by_name[sym_name]["st_size"]
            lo, hi = bisect.bisect_left(reloc_offsets, start), bisect.bisect_left(reloc_offsets, start + size)
            for off, kind, idx, addend in relocations[lo:hi]:
                target = symbols[idx]
                if target.name == "__x86_indirect_thunk_rax":
                    address = INDIRECT
                elif target["st_shndx"] == text_shndx:
                    address = TEXT + target["st_value"]
                else:
                    raise RuntimeError(f"unexpected non-.text reloc in {sym_name}@{off:#x}: {target.name!r}")
                if kind not in (R_X86_64_PC32, R_X86_64_PLT32, R_X86_64_32S):
                    raise RuntimeError(f"unsupported reloc type {kind} in {sym_name}@{off:#x}")
                value = address + addend - (TEXT + off if kind in (R_X86_64_PC32, R_X86_64_PLT32) else 0)
                if not (-0x80000000 <= value <= 0x7FFFFFFF):
                    raise RuntimeError(f"reloc overflow {value:#x} in {sym_name}@{off:#x}")
                struct.pack_into("<i", text, off, value)

        self.cpu = Uc(UC_ARCH_X86, UC_MODE_64)
        for addr, size in ((TEXT, (len(text) + 0xFFF) & ~0xFFF), (DATA, DATA_SIZE), (STACK, STACK_SIZE), (STOP, 0x1000)):
            self.cpu.mem_map(addr, size)
        self.cpu.mem_write(TEXT, bytes(text))
        self.cpu.mem_write(STOP, b"\x90" * 0x1000)
        self.handlers = {TEXT + self.by_name[name]["st_value"]: name for name in HOOKED}
        self.stubs = {addr: name for name, addr in STUBS.items()}
        self.cpu.hook_add(UC_HOOK_CODE, self._on_code, begin=TEXT, end=TEXT + len(text))
        self.cpu.hook_add(UC_HOOK_CODE, self._on_code, begin=STOP, end=STOP + 0x1000)
        self.cpu.hook_add(UC_HOOK_MEM_UNMAPPED, self._on_unmapped)
        self.reset()

    def _on_unmapped(self, uc, access: int, address: int, size: int, value: int, _user_data) -> bool:
        self.state["errors"].append(f"unmapped access={access} addr={address:#x} size={size} value={value:#x}")
        uc.emu_stop()
        return False

    def reset(self) -> None:
        self.cpu.mem_write(DATA, b"\x00" * DATA_SIZE)
        self.cpu.mem_write(STACK, b"\x00" * STACK_SIZE)
        self.state = {
            "events": [], "logs": [], "trace": [], "errors": [], "entries_ret": ENTRIES,
            "fc0_ret": 0, "fc8_ret": 0, "f1018_ret": 0, "gr1440_ret": 0,
            "reg_reads": {REG_LTC_IDX: 0xABCD123F}, "sel_status": STATUS_OK,
            "sel_obj": REG_OBJ, "gr_ptr": GR,
            "zeroed_before_fc8": [], "zeroed_before_1018": [],
        }
        for off, stub in (
            (OFF_MEMSYS_FF0, "MEMSYS_FF0"), (OFF_MEMSYS_FC0, "MEMSYS_FC0"),
            (OFF_MEMSYS_FC8, "MEMSYS_FC8"), (OFF_MEMSYS_1018, "MEMSYS_1018"),
        ):
            self.wq(MEMSYS + off, STUBS[stub])
        for idx, base in enumerate(COLOUR_TBLS):
            self.wq(MEMSYS + OFF_COLOUR_PTR + idx * OFF_TABLE_STRIDE, base)
        self.wq(GR + OFF_GR_1440, STUBS["GR_1440"])
        self.wq(REG_OBJ + OFF_REG_CTX, REG_CTX)
        self.wq(REG_CTX, REG_VT)
        self.wq(REG_VT + OFF_REG_VT_READ, STUBS["REG_READ"])
        self.wq(REG_VT + OFF_REG_VT_WRITE, STUBS["REG_WRITE"])

    def wb(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<B", val & 0xFF))

    def wd(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def wq(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))

    def rd(self, addr: int) -> int:
        return struct.unpack("<I", self.cpu.mem_read(addr, 4))[0]

    def set_colour(self, tbl: int, idx: int, ltc: tuple[int, ...], gr: tuple[int, ...], fmt: int, refs: int) -> None:
        self.cpu.mem_write(COLOUR_TBLS[tbl] + 0x28 * idx, struct.pack("<4I4III", *ltc, *gr, fmt, refs))

    def get_colour_refs(self, tbl: int, idx: int) -> int:
        return self.rd(COLOUR_TBLS[tbl] + 0x28 * idx + 0x24)

    def set_scalar(self, tbl_off: int, idx: int, value: int, fmt: int, refs: int) -> None:
        self.cpu.mem_write(MEMSYS + tbl_off + 0xC * idx, struct.pack("<III", value, fmt, refs))

    def get_scalar(self, tbl_off: int, idx: int) -> tuple[int, int, int]:
        return struct.unpack("<III", self.cpu.mem_read(MEMSYS + tbl_off + 0xC * idx, 12))

    def set_req(self, ltc=(0, 0, 0, 0), gr=(0, 0, 0, 0), depth_val=0, stencil_val=0, fmt=0) -> None:
        self.cpu.mem_write(REQ_BUF, b"\x00" * 0x40)
        self.cpu.mem_write(REQ_BUF, struct.pack("<4I4III", *ltc, *gr, depth_val, stencil_val))
        self.wd(REQ_BUF + OFF_REQ_FORMAT, fmt)

    def _ret(self, uc, value: int = 0) -> None:
        sp = uc.reg_read(self._regs["rsp"])
        target = struct.unpack("<Q", uc.mem_read(sp, 8))[0]
        uc.reg_write(self._regs["rax"], value & 0xFFFFFFFFFFFFFFFF)
        uc.reg_write(self._regs["rsp"], sp + 8)
        uc.reg_write(self._regs["rip"], target)

    def _on_code(self, uc, address: int, _size: int, _user_data) -> None:
        if address == INDIRECT:
            uc.reg_write(self._regs["rip"], uc.reg_read(self._regs["rax"]))
            return
        ev, errs = self.state["events"], self.state["errors"]
        if address in self.stubs:
            name = self.stubs[address]
            a0, a1, a2, a3, a4, a5 = (uc.reg_read(r) for r in self._arg_regs)
            if name == "MEMSYS_FF0":
                ev.append(("memsys_ff0", a0, a1))
                self._ret(uc, self.state["entries_ret"])
            elif name in ("MEMSYS_FC0", "GR_1440"):
                if a4 == 0:
                    errs.append(f"{name}: null data ptr")
                    words = ()
                else:
                    words = struct.unpack("<4I", uc.mem_read(a4, 16))
                if name == "MEMSYS_FC0":
                    ev.append(("memsys_fc0", a2, a3, words, a5))
                    self._ret(uc, self.state["fc0_ret"])
                else:
                    ev.append(("gr_1440", a1, a2, a3, words, a5))
                    self._ret(uc, self.state["gr1440_ret"])
            elif name in ("MEMSYS_FC8", "MEMSYS_1018"):
                off, key = (OFF_DEPTH_TBL, "zeroed_before_fc8") if name == "MEMSYS_FC8" else (OFF_STENCIL_TBL, "zeroed_before_1018")
                self.state[key].append(self.get_scalar(off, a2) if 0 <= a2 < ENTRIES else ("oob", a2))
                ev.append((name.lower(), a2, a3))
                self._ret(uc, self.state["fc8_ret" if name == "MEMSYS_FC8" else "f1018_ret"])
            elif name == "REG_READ":
                if a1 not in self.state["reg_reads"]:
                    errs.append(f"unexpected reg read {a1:#x}")
                val = self.state["reg_reads"].get(a1, 0)
                ev.append(("reg_r", a0, a1, val))
                self.state["trace"].append(("reg_r", a0, a1, val))
                self._ret(uc, val)
            elif name == "REG_WRITE":
                ev.append(("reg_w", a0, a1, a2))
                self.state["trace"].append(("reg_w", a0, a1, a2))
                self._ret(uc, 0)
            return

        name = self.handlers.get(address)
        if not name:
            return
        a0, a1, a2, a3, _a4, _a5 = (uc.reg_read(r) for r in self._arg_regs)
        if name == "_nv046745rm":
            entry = (name, a0)
            self.state["logs"].append(entry)
            self.state["trace"].append(entry)
            self._ret(uc, 0)
        elif name in ("_nv047869rm", "_nv046747rm", "_nv046751rm"):
            entry = (name, a0, a1)
            self.state["logs"].append(entry)
            self.state["trace"].append(entry)
            self._ret(uc, 0)
        elif name == "_nv052694rm":
            if a0 == 0 or a1 == 0:
                errs.append(f"_nv052694rm: null ptr ({a0:#x}, {a1:#x}, len={a2})")
                self._ret(uc, 0xFFFFFFFF)
            elif a2 == 0:
                self._ret(uc, 0)
            else:
                left, right = bytes(uc.mem_read(a0, a2)), bytes(uc.mem_read(a1, a2))
                self._ret(uc, 0 if left == right else (1 if left > right else 0xFFFFFFFF))
        elif name == "_nv045002rm":
            entry = ("select_ltc", a0, a1, a2 & 0xFFFFFFFF)
            ev.append(entry)
            self.state["trace"].append(entry)
            st = self.state["sel_status"]
            self.wq(a3, self.state["sel_obj"] if st == STATUS_OK else POISON_PTR)
            self._ret(uc, st)
        elif name == "_nv000333rm":
            ev.append(("get_gr", a0))
            self._ret(uc, self.state["gr_ptr"])
        elif name in ("_nv013332rm", "_nv013330rm"):
            ev.append(("gr_depth_fmt" if name == "_nv013332rm" else "gr_stencil_fmt", a0, a1, a2, a3))
            self._ret(uc, 0)
        else:
            errs.append(f"unhandled hook {name}")
            self._ret(uc, 0)

    def call(self, sym_name: str, *args: int) -> int:
        check(f"call_arity_{sym_name}", len(args) <= len(self._arg_regs))
        rsp_init, rbp_init = STACK + 0x7FF8, STACK + 0xE000
        self.wq(rsp_init, SENTINEL)
        self.cpu.reg_write(self._regs["rsp"], rsp_init)
        self.cpu.reg_write(self._regs["rbp"], rbp_init)
        for reg, val in zip(self._arg_regs, args):
            self.cpu.reg_write(reg, val & 0xFFFFFFFFFFFFFFFF)
        for reg in self._arg_regs[len(args):]:
            self.cpu.reg_write(reg, 0)
        self.cpu.emu_start(TEXT + self.by_name[sym_name]["st_value"], SENTINEL, count=200000)
        check(f"no_errors_{sym_name}", not self.state["errors"], repr(self.state["errors"]))
        rip = self.cpu.reg_read(self._regs["rip"])
        check(f"terminated_{sym_name}", rip == SENTINEL, f"rip={rip:#x}")
        check(f"rsp_balanced_{sym_name}", self.cpu.reg_read(self._regs["rsp"]) == rsp_init + 8)
        check(f"rbp_balanced_{sym_name}", self.cpu.reg_read(self._regs["rbp"]) == rbp_init)
        return self.cpu.reg_read(self._regs["rax"])


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def ok(name: str, condition: bool, detail: str = "") -> None:
        nonlocal passed
        check(name, condition, detail)
        passed += 1

    def ds_pairs(lo: int = 1, hi: int = 15) -> list[tuple]:
        return [ev for i in range(lo, hi + 1) for ev in (("memsys_fc8", i, 0), ("memsys_1018", i, 0))]

    def ltc_rmw(idx: int, reg: int, val: int) -> list[tuple]:
        return [
            ("select_ltc", GPU, MEMSYS, 0xFFFFFFFF),
            ("reg_r", REG_CTX, REG_LTC_IDX, 0xABCD123F),
            ("reg_w", REG_CTX, REG_LTC_IDX, 0xABCD1230 | (idx & 0xF)),
            ("reg_w", REG_CTX, reg, val),
        ]

    # Negative self-probe: ensure check() raises even under python3 -O / -OO.
    raised = False
    try:
        check("negative_self_probe", False, "expected")
    except AssertionError:
        raised = True
    ok("check_helper_not_stripped", raised)

    # 1. _nv045159rm returns 16 (ENTRIES).
    h.reset()
    ok("entries_returns_16", (h.call("_nv045159rm", GPU, MEMSYS) & 0xFFFFFFFF) == 16 and not h.state["events"] and not h.state["logs"])

    # 2. _nv045406rm bit tests, 32-bit shift wrapping, and table_idx stride 0x20.
    h.reset()
    h.wq(MEMSYS + OFF_COLOUR_MASK, (1 << 32) | 0x0002)
    h.wq(MEMSYS + OFF_COLOUR_MASK + OFF_TABLE_STRIDE, 0x0010)
    ok("free_bit1_set", (h.call("_nv045406rm", GPU, MEMSYS, 0, 1) & 0xFF) == 1)
    ok("free_bit2_clear", (h.call("_nv045406rm", GPU, MEMSYS, 0, 2) & 0xFF) == 0)
    ok("free_idx32_ignores_bit32", (h.call("_nv045406rm", GPU, MEMSYS, 0, 32) & 0xFF) == 0)
    ok("free_idx33_wraps_to_bit1", (h.call("_nv045406rm", GPU, MEMSYS, 0, 33) & 0xFF) == 1)
    ok("free_tbl1_stride_bit4", (h.call("_nv045406rm", GPU, MEMSYS, 1, 4) & 0xFF) == 1)
    ok("free_tbl1_stride_bit1_clear", (h.call("_nv045406rm", GPU, MEMSYS, 1, 1) & 0xFF) == 0)
    ok("free_tbl1_idx36_wraps_to_bit4", (h.call("_nv045406rm", GPU, MEMSYS, 1, 36) & 0xFF) == 1)
    h.wq(MEMSYS + OFF_COLOUR_MASK, 0x0001)
    ok("free_idx32_wraps_to_bit0", (h.call("_nv045406rm", GPU, MEMSYS, 0, 32) & 0xFF) == 1 and not h.state["events"] and not h.state["logs"])

    # 3-4. _nv045032rm (lowest) & _nv045027rm (highest) + zero-mask table isolation.
    for sym, exp0, tag, ret_val in (
        ("_nv045032rm", 7, 0x607, 0x22),
        ("_nv045027rm", 8, 0x5F4, 0x23),
    ):
        h.reset()
        h.wq(MEMSYS + OFF_COLOUR_MASK, 0x0180)
        h.wq(MEMSYS + OFF_COLOUR_MASK + OFF_TABLE_STRIDE, 1 << 63)
        ok(f"{sym}_nonzero_tbl0", (h.call(sym, GPU, MEMSYS, 0) & 0xFFFFFFFF) == exp0)
        ok(f"{sym}_nonzero_tbl1_bit63", (h.call(sym, GPU, MEMSYS, 1) & 0xFFFFFFFF) == 63 and not h.state["logs"] and not h.state["events"])
        for tbl in (0, 1):
            h.reset()
            h.wq(MEMSYS + OFF_COLOUR_MASK + (1 - tbl) * OFF_TABLE_STRIDE, 0xFF)  # opposite table non-zero
            h.state["entries_ret"] = ret_val + tbl
            rc = h.call(sym, GPU, MEMSYS, tbl) & 0xFFFFFFFF
            ok(
                f"{sym}_zero_tbl{tbl}_tailcalls_ff0",
                rc == ret_val + tbl
                and h.state["events"] == [("memsys_ff0", GPU, MEMSYS)]
                and h.state["logs"] == [("_nv047869rm", TAG_LOW_HIGH, tag << 16), ("_nv046751rm", 4, tag)],
                f"rc={rc:#x} logs={h.state['logs']}",
            )

    # 5-6. _nv046052rm (depth, req+0x20) & _nv046054rm (stencil, req+0x24) incl. wraparound.
    for sym, tbl_off, last_off, match_val, other_val, is_depth in (
        ("_nv046052rm", OFF_DEPTH_TBL, OFF_DEPTH_LAST, 0x3F800000, 0xDEADBEEF, True),
        ("_nv046054rm", OFF_STENCIL_TBL, OFF_STENCIL_LAST, 0x55, 0xDEADBEEF, False),
    ):
        h.reset()
        h.wd(MEMSYS + last_off, 3)
        h.set_scalar(tbl_off, 0, match_val, 1, 6)           # idx 0 ignored
        h.set_scalar(tbl_off, 1, match_val, 1, 0)           # zero refs skipped
        h.set_scalar(tbl_off, 2, match_val, 2, 5)           # format mismatch skipped
        h.set_scalar(tbl_off, 3, match_val, 1, 0xFFFFFFFF)  # match -> wraps to 0
        h.set_scalar(tbl_off, 4, match_val, 1, 7)           # beyond last -> never scanned
        h.set_req(depth_val=match_val if is_depth else other_val, stencil_val=other_val if is_depth else match_val, fmt=1)
        ok(f"{sym}_match_and_wrap", (h.call(sym, GPU, MEMSYS, REQ_BUF) & 0xFF) == 1)
        ok(
            f"{sym}_full_tuples_and_sentinels",
            h.get_scalar(tbl_off, 0) == (match_val, 1, 6)
            and h.get_scalar(tbl_off, 1) == (match_val, 1, 0)
            and h.get_scalar(tbl_off, 2) == (match_val, 2, 5)
            and h.get_scalar(tbl_off, 3) == (match_val, 1, 0)
            and h.get_scalar(tbl_off, 4) == (match_val, 1, 7),
        )
        # Restore entry 3 to a live ref count before swapping depth/stencil fields in request,
        # so the scan reaches a live matching-format entry and must miss on the value comparison.
        h.set_scalar(tbl_off, 3, match_val, 1, 9)
        h.set_req(depth_val=0xAA if is_depth else match_val, stencil_val=match_val if is_depth else 0xAA, fmt=1)
        ok(
            f"{sym}_miss_checks_own_req_field",
            (h.call(sym, GPU, MEMSYS, REQ_BUF) & 0xFF) == 0
            and h.get_scalar(tbl_off, 0) == (match_val, 1, 6)
            and h.get_scalar(tbl_off, 1) == (match_val, 1, 0)
            and h.get_scalar(tbl_off, 2) == (match_val, 2, 5)
            and h.get_scalar(tbl_off, 3) == (match_val, 1, 9)
            and h.get_scalar(tbl_off, 4) == (match_val, 1, 7),
        )

    # 7. _nv046051rm colour duplicate lookup (native _nv045406rm + LTC mismatch stop + table isolation).
    ltc_a, ltc_b = (0x11111111, 0x22222222, 0x33333333, 0x44444444), (0x11111111, 0x22222222, 0x33333333, 0x44444445)
    gr_a = (0xAAAA0001, 0xAAAA0002, 0xAAAA0003, 0xAAAA0004)
    h.reset()
    h.wd(MEMSYS + OFF_DEF_COL, 2)
    h.wd(MEMSYS + OFF_COLOUR_LAST, 5)
    h.wq(MEMSYS + OFF_COLOUR_MASK, 1 << 4)
    h.set_colour(0, 2, ltc_a, gr_a, 4, 1)  # default (unmasked, still matched)
    h.set_colour(0, 3, ltc_a, gr_a, 4, 1)  # client masked off (skipped)
    h.set_colour(0, 4, ltc_a, gr_a, 4, 2)  # client free
    h.set_req(ltc=ltc_a, gr=gr_a, fmt=4)
    ok("colour_dup_matches_unmasked_default", (h.call("_nv046051rm", GPU, MEMSYS, 0, REQ_BUF) & 0xFF) == 1 and h.get_colour_refs(0, 2) == 2 and h.get_colour_refs(0, 3) == 1)
    h.set_colour(0, 2, ltc_a, gr_a, 4, 0)
    ok("colour_dup_skips_unmasked_client_matches_idx4", (h.call("_nv046051rm", GPU, MEMSYS, 0, REQ_BUF) & 0xFF) == 1 and h.get_colour_refs(0, 3) == 1 and h.get_colour_refs(0, 4) == 3)
    h.wq(MEMSYS + OFF_COLOUR_MASK, (1 << 4) | (1 << 5))
    h.set_colour(0, 4, ltc_b, gr_a, 4, 3)
    h.set_colour(0, 5, ltc_a, gr_a, 4, 8)
    rc = h.call("_nv046051rm", GPU, MEMSYS, 0, REQ_BUF) & 0xFF
    ok("colour_dup_ltc_mismatch_stops_early", rc == 0 and h.get_colour_refs(0, 5) == 8 and h.state["logs"] == [("_nv047869rm", TAG_DUP_COLOUR, 0x105E0000)])
    h.state["logs"].clear()
    h.set_req(ltc=ltc_a, gr=(gr_a[0], gr_a[1], gr_a[2], gr_a[3] ^ 1), fmt=4)
    ok("colour_dup_gr_byte_miss_no_log", (h.call("_nv046051rm", GPU, MEMSYS, 0, REQ_BUF) & 0xFF) == 0 and not h.state["logs"] and h.get_colour_refs(0, 4) == 3 and h.get_colour_refs(0, 5) == 8)
    h.set_req(ltc=ltc_a, gr=gr_a, fmt=5)
    ok("colour_dup_fmt_miss_no_log", (h.call("_nv046051rm", GPU, MEMSYS, 0, REQ_BUF) & 0xFF) == 0 and not h.state["logs"] and h.get_colour_refs(0, 4) == 3 and h.get_colour_refs(0, 5) == 8)
    # table_idx=1 client entry (> default_colours) with conflicting mask[0]/mask[1] & last[0]/last[1].
    h.reset()
    h.wd(MEMSYS + OFF_DEF_COL, 1)
    h.wd(MEMSYS + OFF_COLOUR_LAST, 5)
    h.wd(MEMSYS + OFF_COLOUR_LAST + OFF_TABLE_STRIDE, 2)
    h.wq(MEMSYS + OFF_COLOUR_MASK, 0)
    h.wq(MEMSYS + OFF_COLOUR_MASK + OFF_TABLE_STRIDE, 1 << 2)
    h.set_colour(0, 2, ltc_a, gr_a, 4, 9)
    h.set_colour(1, 2, ltc_a, gr_a, 4, 3)
    h.set_req(ltc=ltc_a, gr=gr_a, fmt=4)
    ok("colour_dup_tbl1_client_mask_isolated", (h.call("_nv046051rm", GPU, MEMSYS, 1, REQ_BUF) & 0xFF) == 1 and h.get_colour_refs(0, 2) == 9 and h.get_colour_refs(1, 2) == 4)
    h.wq(MEMSYS + OFF_COLOUR_MASK, 1 << 2)
    h.wq(MEMSYS + OFF_COLOUR_MASK + OFF_TABLE_STRIDE, 0)
    ok("colour_dup_tbl1_ignores_tbl0_mask", (h.call("_nv046051rm", GPU, MEMSYS, 1, REQ_BUF) & 0xFF) == 0 and h.get_colour_refs(0, 2) == 9 and h.get_colour_refs(1, 2) == 4)

    # 8-9. _nv044704rm (depth) & _nv044706rm (stencil) clear helpers.
    for sym, off_def, off_last, off_tbl, stub_ev, gr_ev, zero_key in (
        ("_nv044704rm", OFF_DEF_DEPTH, OFF_DEPTH_LAST, OFF_DEPTH_TBL, "memsys_fc8", "gr_depth_fmt", "zeroed_before_fc8"),
        ("_nv044706rm", OFF_DEF_STENCIL, OFF_STENCIL_LAST, OFF_STENCIL_TBL, "memsys_1018", "gr_stencil_fmt", "zeroed_before_1018"),
    ):
        h.reset()
        h.wd(MEMSYS + off_def, 2)
        h.wd(MEMSYS + off_last, 4)
        for idx in range(1, 7):
            h.set_scalar(off_tbl, idx, 0x100 + idx, 1, 10 + idx)
        rc = h.call(sym, GPU, MEMSYS, 0x100) & 0xFFFFFFFF  # low byte 0 -> behaves as false
        ok(
            f"{sym}_byte_flag_clears_3_4_only",
            rc == 0
            and h.get_scalar(off_tbl, 1) == (0x101, 1, 11)
            and h.get_scalar(off_tbl, 2) == (0x102, 1, 12)
            and h.get_scalar(off_tbl, 3) == (0, 0, 0)
            and h.get_scalar(off_tbl, 4) == (0, 0, 0)
            and h.get_scalar(off_tbl, 5) == (0x105, 1, 15)
            and h.get_scalar(off_tbl, 6) == (0x106, 1, 16)
            and h.rd(MEMSYS + off_last) == 2
            and h.state[zero_key] == [(0, 0, 0), (0, 0, 0)]
            and h.state["events"] == [(stub_ev, 3, 0), (gr_ev, GPU, 3, 1, 0), (stub_ev, 4, 0), (gr_ev, GPU, 4, 1, 0)],
        )
        h.reset()
        h.wd(MEMSYS + off_def, 13)
        h.wd(MEMSYS + off_last, 10)  # distinct from default so update to 13 is verified
        for idx in (1, 13, 14, 15):
            h.set_scalar(off_tbl, idx, 0xD00 + idx, 1, idx)
        rc = h.call(sym, GPU, MEMSYS, 1) & 0xFFFFFFFF
        ok(
            f"{sym}_all_clears_to_15_and_updates_last",
            rc == 0
            and h.get_scalar(off_tbl, 1) == (0xD01, 1, 1)
            and h.get_scalar(off_tbl, 13) == (0xD0D, 1, 13)
            and h.get_scalar(off_tbl, 14) == (0, 0, 0)
            and h.get_scalar(off_tbl, 15) == (0, 0, 0)
            and h.rd(MEMSYS + off_last) == 13
            and h.state[zero_key] == [(0, 0, 0), (0, 0, 0)]
            and h.state["events"] == [(stub_ev, 14, 0), (gr_ev, GPU, 14, 1, 0), (stub_ev, 15, 0), (gr_ev, GPU, 15, 1, 0)],
        )
        h.reset()
        h.wd(MEMSYS + off_def, 5)
        h.wd(MEMSYS + off_last, 2)
        rc = h.call(sym, GPU, MEMSYS, 0) & 0xFFFFFFFF
        ok(f"{sym}_empty_still_sets_last", rc == 0 and not h.state["events"] and h.rd(MEMSYS + off_last) == 5)

    # 10-11. _nv045850rm (depth, select-before-assert) & _nv045854rm (stencil, assert-before-select).
    for sym, reg, val, tag, sel_err, oob_err, assert_first in (
        ("_nv045850rm", REG_LTC_DEPTH, 0x3F800000, TAG_LTC_DEPTH, 0x19F, 0x1A2, False),
        ("_nv045854rm", REG_LTC_STENCIL, 0xDEAD5678, TAG_LTC_STENCIL, 0x143, 0x141, True),
    ):
        h.reset()
        h.call(sym, GPU, MEMSYS, 5, val)
        ok(f"{sym}_valid_rmw_full_u32", not h.state["logs"] and h.state["events"] == ltc_rmw(5, reg, val))
        h.reset()
        h.call(sym, GPU, MEMSYS, 0xF, val)
        ok(f"{sym}_idx_f_no_assert", not h.state["logs"] and h.state["events"] == ltc_rmw(0xF, reg, val))
        oob_logs = [("_nv047869rm", tag, oob_err << 16), ("_nv046745rm", oob_err)]
        sel_logs = [("_nv047869rm", tag, (sel_err << 16) | 0x1000), ("_nv046747rm", STATUS_OBJECT_NOT_FOUND, sel_err)]
        sel_ev = ("select_ltc", GPU, MEMSYS, 0xFFFFFFFF)
        rmw_evs = ltc_rmw(3, reg, val)
        h.reset()
        h.call(sym, GPU, MEMSYS, 0x13, val)
        exp_oob_trace = (oob_logs + rmw_evs) if assert_first else ([sel_ev] + oob_logs + rmw_evs[1:])
        ok(
            f"{sym}_oob_ok_asserts_and_masks_to_3",
            h.state["trace"] == exp_oob_trace,
            f"trace={h.state['trace']}",
        )
        h.reset()
        h.state["sel_status"] = STATUS_OBJECT_NOT_FOUND
        h.call(sym, GPU, MEMSYS, 0x13, val)
        exp_sel_trace = (oob_logs + [sel_ev] + sel_logs) if assert_first else ([sel_ev] + sel_logs)
        ok(
            f"{sym}_select_fail_ordering",
            h.state["trace"] == exp_sel_trace,
            f"trace={h.state['trace']}",
        )

    # 12. _nv045607rm clear_ltc: OBJMC+0x1ba guard, NULL OBJMC, table isolation, hardcoded 1..15 D/S.
    h.reset()
    h.wq(GPU + OFF_GPU_OBJMC, OBJMC)
    h.wb(OBJMC + OFF_OBJMC_RESUME, 1)
    ok("clear_ltc_objmc_resume_bails", (h.call("_nv045607rm", GPU, MEMSYS, 0) & 0xFFFFFFFF) == 0 and not h.state["events"] and not h.state["logs"])
    h.reset()
    h.state["entries_ret"] = 1
    rc = h.call("_nv045607rm", GPU, MEMSYS, 0) & 0xFFFFFFFF
    ok("clear_ltc_null_objmc_clears_15_ds", rc == 0 and not h.state["logs"] and h.state["events"] == [("memsys_ff0", GPU, MEMSYS)] + ds_pairs())
    h.reset()
    h.wq(GPU + OFF_GPU_OBJMC, OBJMC)
    h.wb(OBJMC + OFF_OBJMC_RESUME, 0)
    h.wd(MEMSYS + OFF_DEF_COL, 1)
    h.wq(MEMSYS + OFF_COLOUR_MASK, 1 << 2)  # conflicting mask on table 0 must be ignored
    h.wq(MEMSYS + OFF_COLOUR_MASK + OFF_TABLE_STRIDE, (1 << 1) | (1 << 3))
    h.state.update(entries_ret=4, fc0_ret=0x11, gr1440_ret=0x22, fc8_ret=0x33, f1018_ret=0x44)
    rc = h.call("_nv045607rm", GPU, MEMSYS, 1) & 0xFFFFFFFF
    expected_events = [
        ("memsys_ff0", GPU, MEMSYS),
        ("memsys_ff0", GPU, MEMSYS),
        ("memsys_ff0", GPU, MEMSYS),
        ("memsys_fc0", 1, 3, (0, 0, 0, 0), 4),
        ("get_gr", GPU),
        ("gr_1440", GR, 1, 3, (0, 0, 0, 0), 4),
        ("memsys_ff0", GPU, MEMSYS),
    ] + ds_pairs()
    ok("clear_ltc_selective_colour_and_hardcoded_15_ds", rc == 0 and not h.state["logs"] and h.state["events"] == expected_events)
    return passed


def main() -> int:
    parser = argparse.ArgumentParser(description=DESCRIPTION)
    parser.add_argument("--binary", type=Path, default=None, help="Path to stock 580.178.04 nv-kernel.o_binary.")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 if nv-kernel.o_binary is absent.")
    args = parser.parse_args()
    binary = args.binary if args.binary is not None else resolve_580_binary()
    if not binary.is_file():
        msg = f"reference 580.178.04 binary not found: {binary}"
        if args.skip_if_missing and args.binary is None:
            print(f"SKIP: {msg}")
            return 0
        print(f"ERROR: {msg}", file=sys.stderr)
        return 1
    verify_580_binary(binary, REFERENCE_580_SHA256)
    passed = run_checks(OracleHarness(binary))
    print(f"OK: {passed} MemorySystem ZBC helper Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
