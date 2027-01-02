#!/usr/bin/env python3
"""Unicorn binary oracle for GP102 nonstall helpers (`gp102_nonstall.rs`).

Executes stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for 6 of the
7 `_nv*rm` functions referenced by `src/nvidia/src/gpu/gp102_nonstall.rs`:
  - `_nv027812rm`: leaf extractor `(entry >> 26) & 0xf` (ignores bit 30).
  - `_nv028098rm`: checks bit 30 == 0 (`0x7a0000`/tag `0x7a`/`0x40`), then
    bit 2 != 0 (`0x7b0000`/tag `0x7b`/`0x40`), stores `(entry >> 3) & 0x7f` at
    `[out+0x10]`, returns `0`.
  - `_nv028142rm`: resolves `pKernelFifo` via `_nv030608rm(pGpu)`, calls
    `vtable[0x1b8](pGpu, kfifo, 2, engine_id, 1, &runlist_id)`; writes `0` to
    `0x2a30 + runlist_id * 4` on `0`, else logs `0xe48c8c4/0x1a261000`, tags
    `(status, 0x1a26)`, skips BAR0 write, and returns `status`.
    [A] Cited with `NV_PTOP_DEVICE_INFO` (`0x22700`), but stock is runlist preempt.
  - `_nv031677rm`: GR software-method dispatcher over `.rodata` class table
    (`0x4ce56e0..0x4ce5920`: 24 classes, 221 entries, 21 unique handlers).
    Calls `_nv059509rm(pGr+0x1e08, &timer, [pKernelGr+0x162c], 0)`, waits via
    `_nv033728rm` only on match, stores handler `u32` return at `[exc+0x40]`,
    and logs `0xecde107/0x4e61000` only if handler returns `0x30`. Unmatched
    pairs store `0x30` directly with no wait and no log.
  - `_nv040684rm` / `_nv040696rm`: Pascal fault-IRQ disable (`0x180 = 0x200`)
    and enable (`0x160 = 0x200`) for `queue == 1`; early-return `0` regardless
    of `queue` if `gpu+0xe00 != 0 && gpu+0x4de7 == 0`; else log `0xe84891e`
    (`0x1680000`/`0x17a0000`), assert `0x168`/`0x17a`, return `0x1f`.
    [A] Cited for `0x140`/`0x144`/`0x160`/`0x164`/`0x180`/`0x184`, but stock
    writes only `0x160`/`0x180` = `0x200`.

Excluded (1 of 7; pinned for `.symtab` identity):
  - `_nv032696rm` (3,952 B @ `0x65c280`, 27 unique code callees; also excluded
    by `tools/check_gpu_pascal_cilp_binary.py`).

Hooked fixtures: `_nv030608rm`, `_nv033728rm`, `_nv046745rm`, `_nv046747rm`,
`_nv047869rm`, `_nv053912rm`, `_nv059509rm`, `FIFO_1B8`, and the 21 GR
software-method handlers (`_nv013591rm`..`_nv013612rm`). No hardware is touched.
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

STATUS_OK, STATUS_INVALID_ARG, STATUS_NOT_SUPPORTED, STATUS_INVALID_DATA = 0x00, 0x1F, 0x30, 0x40
POISON_U32, POISON_EXC, TIMER_MARKER = 0xAABBCCDD, 0xDEADBEEF, 0x54494D45
PMC_INTR_EN_SET_0, PMC_INTR_EN_CLEAR_0, PMC_FAULT_BIT = 0x160, 0x180, 0x200
PFIFO_RUNLIST_PREEMPT_BASE = 0x2A30

SW_TABLE_START, SW_TABLE_END, SW_TABLE_SENTINEL = 0x4CE56E0, 0x4CE5920, 0x4CE5928
SW_TABLE_STRIDE, SW_ENTRY_COUNT, SW_SUB_COUNT = 0x18, 24, 221

TEXT, RODATA, DATA, STACK, STOP = 0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000
GPU, FIFO, KERNEL_FIFO, OUT_BUF = DATA, DATA + 0x5000, DATA + 0x6000, DATA + 0x7000
GR_OBJ, KERNEL_GR, EXC_DATA, DATA_MAP_SIZE = DATA + 0x8000, DATA + 0xB000, DATA + 0xD000, 0xE000
RBP_INIT, INDIRECT, FIFO_1B8 = STACK + 0x8000, STOP + 0x100, STOP + 0x200

# (st_value, st_size, st_type, st_bind, section_name)
PINNED_SYMBOLS: dict[str, tuple[int, int, str, str, str]] = {
    "_nv027812rm": (0x554290, 13, "STT_FUNC", "STB_LOCAL", ".text"),
    "_nv028098rm": (0x554EE0, 114, "STT_FUNC", "STB_LOCAL", ".text"),
    "_nv028142rm": (0x54CBE0, 167, "STT_FUNC", "STB_LOCAL", ".text"),
    "_nv031677rm": (0x615C10, 278, "STT_FUNC", "STB_LOCAL", ".text"),
    "_nv040684rm": (0x5B0880, 114, "STT_FUNC", "STB_LOCAL", ".text"),
    "_nv040696rm": (0x5B0900, 114, "STT_FUNC", "STB_LOCAL", ".text"),
    "_nv030608rm": (0x5D5CB0, 70, "STT_FUNC", "STB_LOCAL", ".text"),
    "_nv033728rm": (0x633660, 564, "STT_FUNC", "STB_LOCAL", ".text"),
    "_nv046745rm": (0xB03420, 13, "STT_FUNC", "STB_LOCAL", ".text"),
    "_nv046747rm": (0xB03430, 13, "STT_FUNC", "STB_LOCAL", ".text"),
    "_nv047869rm": (0x195B0, 70, "STT_FUNC", "STB_LOCAL", ".text"),
    "_nv053912rm": (0x5DE7B0, 433, "STT_FUNC", "STB_LOCAL", ".text"),
    "_nv059509rm": (0x5E4F90, 440, "STT_FUNC", "STB_LOCAL", ".text"),
    "_nv032696rm": (0x65C280, 3952, "STT_FUNC", "STB_LOCAL", ".text"),
}
ROOTS = ("_nv027812rm", "_nv028098rm", "_nv028142rm", "_nv031677rm", "_nv040684rm", "_nv040696rm")
HOOKED = ("_nv030608rm", "_nv033728rm", "_nv046745rm", "_nv046747rm", "_nv047869rm", "_nv053912rm", "_nv059509rm")
SW_HANDLERS: dict[str, int] = {
    "_nv013591rm": 0x6155F0, "_nv013592rm": 0x6156F0, "_nv013594rm": 0x6157F0,
    "_nv013595rm": 0x615B10, "_nv013596rm": 0x615730, "_nv013597rm": 0x6156D0,
    "_nv013598rm": 0x615A70, "_nv013599rm": 0x6155D0, "_nv013600rm": 0x615720,
    "_nv013601rm": 0x615A80, "_nv013602rm": 0x6155B0, "_nv013603rm": 0x615590,
    "_nv013604rm": 0x6156B0, "_nv013605rm": 0x615570, "_nv013606rm": 0x615550,
    "_nv013607rm": 0x615650, "_nv013608rm": 0x615530, "_nv013609rm": 0x615630,
    "_nv013610rm": 0x615670, "_nv013611rm": 0x615610, "_nv013612rm": 0x615690,
}


def check(cond: bool, msg: str) -> None:
    if not cond:
        raise AssertionError(msg)


def _sym_shndx(elf, shndx, sym_idx: int, shndx_table: list[int] | None) -> int | None:
    """Resolve `st_shndx`, handling extended section numbering and reserved values."""
    if isinstance(shndx, int):
        if shndx == 0 or shndx >= 0xFF00:
            return None
        check(shndx < elf.num_sections(), f"sym[{sym_idx}] invalid shndx {shndx}")
        return shndx
    if shndx == "SHN_XINDEX":
        check(shndx_table is not None and sym_idx < len(shndx_table), f"sym[{sym_idx}] missing .symtab_shndx")
        real = shndx_table[sym_idx]
        check(0 < real < elf.num_sections(), f"sym[{sym_idx}] invalid extended shndx {real}")
        return real
    return None


def _pack_reloc(buf: bytearray, off: int, kind: int, val: int, pc_base: int, ctx: str) -> None:
    if kind in (1, 10, 11):
        width = 8 if kind == 1 else 4
        check(0 <= off and off + width <= len(buf), f"reloc out of bounds in {ctx}: {off:#x}")
        if kind == 1:
            check(0 <= val <= 0xFFFFFFFFFFFFFFFF, f"R_X86_64_64 overflow in {ctx}: {val:#x}")
            struct.pack_into("<Q", buf, off, val)
        elif kind == 10:
            check(0 <= val <= 0xFFFFFFFF, f"R_X86_64_32 overflow in {ctx}: {val:#x}")
            struct.pack_into("<I", buf, off, val)
        else:
            check(-0x80000000 <= val < 0x80000000, f"R_X86_64_32S overflow in {ctx}: {val:#x}")
            struct.pack_into("<i", buf, off, val)
    elif kind in (2, 4):
        check(0 <= off and off + 4 <= len(buf), f"reloc out of bounds in {ctx}: {off:#x}")
        disp = val - (pc_base + off)
        check(-0x80000000 <= disp < 0x80000000, f"PC32/PLT32 overflow in {ctx}: {disp:#x}")
        struct.pack_into("<i", buf, off, disp)
    else:
        raise RuntimeError(f"unsupported reloc type {kind} in {ctx}")


class OracleHarness:
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64, Uc
        from unicorn.x86_const import (
            UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_RAX, UC_X86_REG_RBP,
            UC_X86_REG_RCX, UC_X86_REG_RDI, UC_X86_REG_RDX, UC_X86_REG_RIP,
            UC_X86_REG_RSI, UC_X86_REG_RSP,
        )

        self._rax, self._rbp, self._rip, self._rsp = (
            UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RIP, UC_X86_REG_RSP,
        )
        self.arg_regs = (
            UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX,
            UC_X86_REG_RCX, UC_X86_REG_R8, UC_X86_REG_R9,
        )

        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            symtab_shndx = elf.get_section_index(".symtab")
            symtab = elf.get_section(symtab_shndx) if symtab_shndx is not None else None
            check(symtab is not None, "missing .symtab")
            symbols = list(symtab.iter_symbols())
            shndx_sec = elf.get_section_by_name(".symtab_shndx")
            shndx_table = None
            if shndx_sec is not None:
                sdata = shndx_sec.data()
                check(shndx_sec["sh_type"] == "SHT_SYMTAB_SHNDX" and shndx_sec["sh_link"] == symtab_shndx, "bad .symtab_shndx")
                check(len(sdata) % 4 == 0 and len(sdata) // 4 == len(symbols), "bad .symtab_shndx length")
                shndx_table = list(struct.unpack(f"<{len(sdata) // 4}I", sdata))
            text_shndx = elf.get_section_index(".text")
            rodata_shndx = elf.get_section_index(".rodata")
            rela_text_sec = elf.get_section_by_name(".rela.text")
            rela_ro_sec = elf.get_section_by_name(".rela.rodata")
            check(text_shndx is not None and rodata_shndx is not None, "missing .text/.rodata")
            check(rela_text_sec is not None and rela_ro_sec is not None, "missing .rela.text/.rela.rodata")
            text = bytearray(elf.get_section(text_shndx).data())
            rodata = bytearray(elf.get_section(rodata_shndx).data())

            counts: dict[str, int] = {}
            self.by_name: dict[str, tuple[int, object]] = {}
            self.entries: dict[int, set[str]] = {}
            for idx, sym in enumerate(symbols):
                if sym.name:
                    counts[sym.name] = counts.get(sym.name, 0) + 1
                    self.by_name[sym.name] = (idx, sym)
                if _sym_shndx(elf, sym["st_shndx"], idx, shndx_table) == text_shndx and sym["st_size"] and sym.name:
                    self.entries.setdefault(sym["st_value"], set()).add(sym.name)

            for name, (addr, size, stype, sbind, sec_name) in PINNED_SYMBOLS.items():
                check(counts.get(name, 0) == 1, f"symbol {name} not unique: {counts.get(name, 0)}")
                idx, sym = self.by_name[name]
                sec_idx = _sym_shndx(elf, sym["st_shndx"], idx, shndx_table)
                check(sec_idx is not None and elf.get_section(sec_idx).name == sec_name, f"{name} section mismatch")
                check(sym["st_value"] == addr and sym["st_size"] == size, f"{name} addr/size mismatch")
                check(sym["st_info"]["type"] == stype and sym["st_info"]["bind"] == sbind, f"{name} info mismatch")
                if sec_name == ".text" and size > 0:
                    check(addr + size <= len(text), f"{name} exceeds .text bounds")
                    check(self.entries.get(addr) == {name}, f"ambiguous entry at {addr:#x}: {self.entries.get(addr)}")

            for name, addr in SW_HANDLERS.items():
                check(counts.get(name, 0) == 1, f"handler {name} not unique: {counts.get(name, 0)}")
                idx, sym = self.by_name[name]
                check(_sym_shndx(elf, sym["st_shndx"], idx, shndx_table) == text_shndx, f"handler {name} not .text")
                check(sym["st_value"] == addr and sym["st_size"] > 0 and sym["st_info"]["type"] == "STT_FUNC", f"handler {name} mismatch")
                check(addr + sym["st_size"] <= len(text), f"handler {name} exceeds .text")
                check(self.entries.get(addr) == {name}, f"ambiguous entry at {addr:#x}: {self.entries.get(addr)}")

            text_relocs = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in rela_text_sec.iter_relocations()
            )
            ro_relocs: dict[int, tuple[int, int, int]] = {}
            for r in rela_ro_sec.iter_relocations():
                r_off = r["r_offset"]
                check(r_off not in ro_relocs, f"duplicate .rela.rodata offset {r_off:#x}")
                ro_relocs[r_off] = (r["r_info_type"], r["r_info_sym"], r["r_addend"])

            t_offsets = [r[0] for r in text_relocs]
            for name in ROOTS:
                _, sym = self.by_name[name]
                start, size = sym["st_value"], sym["st_size"]
                prev_end = start
                lo = bisect.bisect_left(t_offsets, start)
                if lo > 0:
                    poff, pkind = text_relocs[lo - 1][:2]
                    check(poff + (8 if pkind == 1 else 4) <= start, f"prior reloc bleeds into {name}: {poff:#x}")
                for off, kind, sym_idx, addend in text_relocs[lo:bisect.bisect_left(t_offsets, start + size)]:
                    check(off >= prev_end, f"overlapping reloc in {name}: {off:#x}")
                    check(0 <= sym_idx < len(symbols), f"bad sym_idx {sym_idx} in {name}")
                    target = symbols[sym_idx]
                    t_shndx = _sym_shndx(elf, target["st_shndx"], sym_idx, shndx_table)
                    if target.name == "__x86_indirect_thunk_rax":
                        base = INDIRECT
                    elif t_shndx == text_shndx:
                        check(0 <= target["st_value"] < len(text), f"target out of .text in {name}")
                        base = TEXT + target["st_value"]
                    elif t_shndx == rodata_shndx:
                        check(0 <= target["st_value"] < len(rodata), f"target out of .rodata in {name}")
                        base = RODATA + target["st_value"]
                    else:
                        raise RuntimeError(f"unsupported reloc section in {name}: {target['st_shndx']}")
                    end = off + (8 if kind == 1 else 4)
                    check(end <= start + size, f"reloc crosses end of {name}: {off:#x}")
                    prev_end = end
                    _pack_reloc(text, off, kind, base + addend, TEXT, name)

            self.sw_table = self._relocate_sw_table(elf, symbols, shndx_table, text_shndx, rodata_shndx, rodata, ro_relocs)

        self.uc = Uc(UC_ARCH_X86, UC_MODE_64)
        self.uc.mem_map(TEXT, (len(text) + 0xFFF) & ~0xFFF)
        self.uc.mem_map(RODATA, (len(rodata) + 0xFFF) & ~0xFFF)
        self.uc.mem_map(DATA, DATA_MAP_SIZE)
        self.uc.mem_map(STACK, 0x10000)
        self.uc.mem_map(STOP, 0x1000)
        self.uc.mem_write(TEXT, bytes(text))
        self.uc.mem_write(RODATA, bytes(rodata))

        self.events: list[tuple] = []
        self.state: dict = {}
        self.uc.hook_add(
            UC_HOOK_CODE,
            lambda emu, _a, _s, _u: emu.reg_write(self._rip, emu.reg_read(self._rax)),
            begin=INDIRECT, end=INDIRECT,
        )
        for name in HOOKED:
            entry = TEXT + self.by_name[name][1]["st_value"]
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=entry, end=entry)
        self.uc.hook_add(UC_HOOK_CODE, self._make_hook("FIFO_1B8"), begin=FIFO_1B8, end=FIFO_1B8)
        for name, addr in SW_HANDLERS.items():
            entry = TEXT + addr
            self.uc.hook_add(UC_HOOK_CODE, self._make_handler_hook(name), begin=entry, end=entry)

    def _relocate_sw_table(
        self, elf, symbols, shndx_table, text_shndx, rodata_shndx, rodata: bytearray, ro_relocs: dict,
    ) -> dict[int, list[tuple[int, str]]]:
        check(SW_TABLE_SENTINEL <= len(rodata), "rodata shorter than _nv031677rm dispatch table")
        check(SW_TABLE_START + 8 + SW_ENTRY_COUNT * SW_TABLE_STRIDE == SW_TABLE_SENTINEL, "table sentinel mismatch")
        ro_offsets = sorted(ro_relocs)
        check(
            bisect.bisect_left(ro_offsets, SW_TABLE_END) - bisect.bisect_left(ro_offsets, SW_TABLE_START) == SW_ENTRY_COUNT,
            "unexpected reloc count in sw table",
        )
        claimed: list[tuple[int, int]] = [(SW_TABLE_START, SW_TABLE_END)]
        sw_table: dict[int, list[tuple[int, str]]] = {}
        seen_sub, seen_handlers = 0, set()
        for off in range(SW_TABLE_START, SW_TABLE_END, SW_TABLE_STRIDE):
            class_id = struct.unpack_from("<I", rodata, off)[0]
            count = struct.unpack_from("<I", rodata, off + 0x10)[0]
            check(class_id not in sw_table and count > 0, f"invalid sw table entry for class {class_id:#x}")
            rel = ro_relocs.get(off + 0x08)
            check(rel is not None and rel[0] == 1 and 0 <= rel[1] < len(symbols), f"bad reloc at {off + 0x08:#x}")
            target = symbols[rel[1]]
            check(_sym_shndx(elf, target["st_shndx"], rel[1], shndx_table) == rodata_shndx, "subtable not in .rodata")
            check(rel[2] >= 0, f"negative subtable addend at {off + 0x08:#x}")
            sub_off = target["st_value"] + rel[2]
            sub_end = sub_off + count * 16
            check(0 <= sub_off and sub_end <= len(rodata), f"subtable OOB: {sub_off:#x}")
            if target["st_size"]:
                check(rel[2] + count * 16 <= target["st_size"], f"subtable exceeds symbol: {sub_off:#x}")
            check(all(sub_end <= lo or sub_off >= hi for lo, hi in claimed), f"overlapping subtable: {sub_off:#x}")
            claimed.append((sub_off, sub_end))
            check(
                bisect.bisect_left(ro_offsets, sub_end) - bisect.bisect_left(ro_offsets, sub_off) == count,
                f"stray reloc in subtable for class {class_id:#x}",
            )
            _pack_reloc(rodata, off + 0x08, 1, RODATA + sub_off, RODATA, f"sw_table[{class_id:#x}]")

            methods, seen_methods = [], set()
            for j in range(count):
                eo = sub_off + j * 16
                method_id = struct.unpack_from("<I", rodata, eo)[0]
                check(method_id not in seen_methods, f"duplicate method {method_id:#x} in class {class_id:#x}")
                seen_methods.add(method_id)
                hrel = ro_relocs.get(eo + 8)
                check(hrel is not None and hrel[0] == 1 and 0 <= hrel[1] < len(symbols), f"bad handler reloc @{eo + 8:#x}")
                htarget = symbols[hrel[1]]
                check(_sym_shndx(elf, htarget["st_shndx"], hrel[1], shndx_table) == text_shndx, "handler not in .text")
                htype = htarget["st_info"]["type"]
                check(
                    (htype == "STT_SECTION" and htarget["st_value"] == 0 and hrel[2] >= 0)
                    or (htype == "STT_FUNC" and hrel[2] == 0),
                    f"unexpected handler reloc form at {eo + 8:#x}",
                )
                haddr = htarget["st_value"] + hrel[2]
                hnames = self.entries.get(haddr, set())
                check(len(hnames) == 1, f"ambiguous handler at {haddr:#x}: {sorted(hnames)}")
                hname = next(iter(hnames))
                check(SW_HANDLERS.get(hname) == haddr, f"unexpected handler {hname}@{haddr:#x}")
                _pack_reloc(rodata, eo + 8, 1, TEXT + haddr, RODATA, f"sw_handler[{class_id:#x}:{method_id:#x}]")
                methods.append((method_id, hname))
                seen_handlers.add(hname)
                seen_sub += 1
            sw_table[class_id] = methods

        check(len(sw_table) == SW_ENTRY_COUNT and seen_sub == SW_SUB_COUNT, "sw table count mismatch")
        check(seen_handlers == set(SW_HANDLERS), "sw handler set mismatch")
        return sw_table

    def _ret(self, emu, value: int) -> None:
        rsp = emu.reg_read(self._rsp)
        ret_addr = struct.unpack("<Q", emu.mem_read(rsp, 8))[0]
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, ret_addr)

    def _make_hook(self, name: str):
        def hook(emu, _addr, _size, _user):
            args = [emu.reg_read(r) for r in self.arg_regs]
            ret = 0
            if name == "_nv047869rm":
                self.events.append(("log", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF))
            elif name == "_nv046745rm":
                self.events.append(("assert_tag", args[0] & 0xFFFFFFFF))
            elif name == "_nv046747rm":
                self.events.append(("status_tag", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv053912rm":
                self.events.append(("wr32", args[0], args[3] & 0xFFFFFFFF, args[4] & 0xFFFFFFFF, args[1], args[2], args[5]))
            elif name == "_nv030608rm":
                self.events.append(("get_kfifo", args[0]))
                ret = self.state.get("kfifo", KERNEL_FIFO)
            elif name == "FIFO_1B8":
                out_ptr = args[5]
                status = self.state.get("fifo_1b8_status", STATUS_OK)
                self.events.append(("fifo_1b8", args[0], args[1], args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF, args[4] & 0xFFFFFFFF, out_ptr))
                if status == STATUS_OK and out_ptr:
                    emu.mem_write(out_ptr, struct.pack("<I", self.state.get("runlist_id", 0)))
                ret = status
            elif name == "_nv059509rm":
                self.events.append(("timer_init", args[0], args[1], args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF))
                if args[1]:
                    emu.mem_write(args[1], struct.pack("<I", TIMER_MARKER))
            elif name == "_nv033728rm":
                marker = struct.unpack("<I", emu.mem_read(args[3], 4))[0] if args[3] else 0
                self.events.append(("wait_idle", args[0], args[1], args[2] & 0xFFFFFFFF, args[3], marker))
            self._ret(emu, ret)
        return hook

    def _make_handler_hook(self, name: str):
        def hook(emu, _addr, _size, _user):
            args = [emu.reg_read(r) for r in self.arg_regs]
            self.events.append(("handler", name, args[0], args[1], args[2]))
            self._ret(emu, self.state.get("handler_ret", 0x1337))
        return hook

    def reset(self) -> None:
        self.uc.mem_write(DATA, b"\x00" * DATA_MAP_SIZE)
        self.events.clear()
        self.state.clear()

    def call(self, name: str, *args: int, rax_seed: int = 0) -> int:
        check(len(args) <= len(self.arg_regs), f"{name} too many args: {len(args)}")
        addr = TEXT + self.by_name[name][1]["st_value"]
        for reg in self.arg_regs:
            self.uc.reg_write(reg, 0)
        for reg, val in zip(self.arg_regs, args, strict=False):
            self.uc.reg_write(reg, val & 0xFFFFFFFFFFFFFFFF)
        self.uc.reg_write(self._rax, rax_seed & 0xFFFFFFFFFFFFFFFF)
        rsp = STACK + 0xF800
        self.uc.reg_write(self._rsp, rsp)
        self.uc.reg_write(self._rbp, RBP_INIT)
        self.uc.mem_write(rsp, struct.pack("<Q", STOP))
        self.uc.emu_start(addr, STOP, count=200000)
        rip = self.uc.reg_read(self._rip)
        check(rip == STOP, f"{name} did not stop cleanly: rip={rip:#x}")
        check(self.uc.reg_read(self._rsp) == rsp + 8, f"{name} unbalanced rsp")
        rbp = self.uc.reg_read(self._rbp)
        check(rbp == RBP_INIT, f"{name} unbalanced rbp: {rbp:#x} != {RBP_INIT:#x}")
        return self.uc.reg_read(self._rax)

    def read_u32(self, addr: int) -> int:
        return struct.unpack("<I", self.uc.mem_read(addr, 4))[0]

    def write_u8(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<B", val))

    def write_u32(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<I", val))

    def write_u64(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<Q", val))


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def ok(cond: bool, msg: str) -> None:
        nonlocal passed
        check(cond, msg)
        passed += 1

    # 1. _nv027812rm: leaf INST_ID extractor (entry >> 26) & 0xf.
    for entry, expected in (
        (0x00000000, 0x0), (0x04000000, 0x1), (0x16000000, 0x5), (0x2A55AA55, 0xA),
        (0x3C000000, 0xF), (0x40000000, 0x0), (0xC0000000, 0x0), (0xFFFFFFFF, 0xF),
    ):
        h.reset()
        got = h.call("_nv027812rm", GPU, FIFO, entry, rax_seed=0x5A5A5A5A) & 0xFFFFFFFF
        ok(got == expected and h.events == [], f"_nv027812rm({entry:#x}) got={got:#x} events={h.events}")

    # 2. _nv028098rm: bit 30 == 0, bit 2 == 1, writes (entry >> 3) & 0x7f to [out+0x10].
    for entry, expected in (
        (0x00000004, 0x00), (0x0000015C, 0x2B), (0x000003FC, 0x7F),
        (0x3FFFFC04, 0x00), (0x8000002C, 0x05),
    ):
        h.reset()
        for off in (0x0C, 0x10, 0x14):
            h.write_u32(OUT_BUF + off, POISON_U32)
        st = h.call("_nv028098rm", GPU, FIFO, entry, OUT_BUF, rax_seed=0x7F) & 0xFFFFFFFF
        ok(st == STATUS_OK and h.read_u32(OUT_BUF + 0x10) == expected, f"_nv028098rm({entry:#x}) st={st:#x}")
        ok(
            h.read_u32(OUT_BUF + 0x0C) == POISON_U32 and h.read_u32(OUT_BUF + 0x14) == POISON_U32 and not h.events,
            f"_nv028098rm({entry:#x}) clobbered neighbors or emitted events: {h.events}",
        )

    for entry, err_code, tag in (
        (0x40000004, 0x7A0000, 0x7A), (0x400003FC, 0x7A0000, 0x7A),
        (0x40000000, 0x7A0000, 0x7A),  # bit 30 checked before bit 2
        (0x00000000, 0x7B0000, 0x7B), (0x000003F8, 0x7B0000, 0x7B), (0x3FFFFFFB, 0x7B0000, 0x7B),
    ):
        h.reset()
        h.write_u32(OUT_BUF + 0x10, POISON_U32)
        st = h.call("_nv028098rm", GPU, FIFO, entry, OUT_BUF, rax_seed=0x7F) & 0xFFFFFFFF
        ok(st == STATUS_INVALID_DATA and h.read_u32(OUT_BUF + 0x10) == POISON_U32, f"_nv028098rm({entry:#x}) err mismatch")
        ok(
            h.events == [("log", 0xE1B64AE, err_code, entry), ("assert_tag", tag)],
            f"_nv028098rm({entry:#x}) events={h.events}",
        )

    # 3. _nv028142rm: runlist preempt (vtable[0x1b8] -> BAR0 0x2a30 + runlist_id * 4 = 0).
    for engine_id, runlist_id in ((0x00, 0), (0x01, 1), (0x13, 7)):
        h.reset()
        h.write_u64(KERNEL_FIFO + 0x1B8, FIFO_1B8)
        h.state.update(kfifo=KERNEL_FIFO, fifo_1b8_status=STATUS_OK, runlist_id=runlist_id)
        st = h.call("_nv028142rm", GPU, FIFO, engine_id, rax_seed=0x5A) & 0xFFFFFFFF
        reg = PFIFO_RUNLIST_PREEMPT_BASE + runlist_id * 4
        ok(st == STATUS_OK and len(h.events) == 3, f"_nv028142rm(eng={engine_id:#x}) st={st:#x} ev={h.events}")
        ok(
            h.events[0] == ("get_kfifo", GPU)
            and h.events[1][:6] == ("fifo_1b8", GPU, KERNEL_FIFO, 2, engine_id, 1)
            and h.events[2] == ("wr32", GPU + 0x4120, reg, 0, 0, 0, 0),
            f"_nv028142rm(eng={engine_id:#x}) bad events: {h.events}",
        )

    for sentinel in (0x57, 0x1F, 0x65):
        h.reset()
        h.write_u64(KERNEL_FIFO + 0x1B8, FIFO_1B8)
        h.state.update(kfifo=KERNEL_FIFO, fifo_1b8_status=sentinel)
        st = h.call("_nv028142rm", GPU, FIFO, 0x05, rax_seed=0x7F) & 0xFFFFFFFF
        ok(st == sentinel and len(h.events) == 4, f"_nv028142rm fail st={st:#x} ev={h.events}")
        ok(
            h.events[0] == ("get_kfifo", GPU)
            and h.events[1][:6] == ("fifo_1b8", GPU, KERNEL_FIFO, 2, 0x05, 1)
            and h.events[2:] == [("log", 0xE48C8C4, 0x1A261000, sentinel), ("status_tag", sentinel, 0x1A26)],
            f"_nv028142rm bad fail events: {h.events}",
        )

    # 4. _nv040696rm (enable 0x160=0x200) and _nv040684rm (disable 0x180=0x200).
    for fn, reg, err_code, tag in (
        ("_nv040696rm", PMC_INTR_EN_SET_0, 0x17A0000, 0x17A),
        ("_nv040684rm", PMC_INTR_EN_CLEAR_0, 0x1680000, 0x168),
    ):
        for flag_e00, flag_4de7, queue, exp_st, exp_wr in (
            (0, 0, 1, STATUS_OK, True), (1, 0, 1, STATUS_OK, False),
            (1, 0, 0, STATUS_OK, False), (1, 1, 1, STATUS_OK, True),
            (0, 0, 0, STATUS_INVALID_ARG, False), (0, 0, 2, STATUS_INVALID_ARG, False),
            (1, 1, 0, STATUS_INVALID_ARG, False),
        ):
            h.reset()
            h.write_u8(GPU + 0xE00, flag_e00)
            h.write_u8(GPU + 0x4DE7, flag_4de7)
            st = h.call(fn, GPU, 0, queue, rax_seed=0x5A) & 0xFFFFFFFF
            ok(st == exp_st, f"{fn}({flag_e00},{flag_4de7},q={queue}) st={st:#x} != {exp_st:#x}")
            exp_ev = (
                [("wr32", GPU + 0x4120, reg, PMC_FAULT_BIT, 0, 0, 0)] if exp_wr
                else ([("log", 0xE84891E, err_code, queue), ("assert_tag", tag)] if exp_st == STATUS_INVALID_ARG else [])
            )
            ok(h.events == exp_ev, f"{fn}({flag_e00},{flag_4de7},q={queue}) ev={h.events} != {exp_ev}")

    # 5. _nv031677rm: GR software-method dispatcher over .rodata class table.
    ok(len(h.sw_table) == SW_ENTRY_COUNT and sum(len(v) for v in h.sw_table.values()) == SW_SUB_COUNT, "sw table size mismatch")
    for class_id, method_id, expected_handler, ret_sentinel, timeout_val in (
        (0xB097, 0x0128, "_nv013595rm", 0x42, 0x1111),   # first entry
        (0xC097, 0x1028, "_nv013603rm", 0x2A, 0x2222),   # Pascal 3D-only
        (0xC197, 0x1528, "_nv013608rm", 0x1337, 0x3333), # GP102/GP10x 3D
        (0xC1C0, 0x0220, "_nv013600rm", 0x55, 0x4444),   # GP102/GP10x compute
        (0xCEC0, 0x0254, "_nv013604rm", 0x77, 0x5555),   # last entry
        (0xC197, 0x10B0, "_nv013602rm", STATUS_NOT_SUPPORTED, 0x9999), # logs 0xecde107
    ):
        h.reset()
        h.write_u32(KERNEL_GR + 0x162C, timeout_val)
        h.write_u32(EXC_DATA + 0x20, class_id)
        h.write_u32(EXC_DATA + 0x2C, method_id)
        h.write_u32(EXC_DATA + 0x40, POISON_EXC)
        h.state["handler_ret"] = ret_sentinel
        h.call("_nv031677rm", GR_OBJ, KERNEL_GR, EXC_DATA)
        exp_len = 4 if ret_sentinel == STATUS_NOT_SUPPORTED else 3
        ok(h.read_u32(EXC_DATA + 0x40) == ret_sentinel and len(h.events) == exp_len, f"_nv031677rm({class_id:#x},{method_id:#x}) mismatch")
        ev0, ev1, ev2 = h.events[:3]
        tail_ok = h.events[3] == ("log", 0xECDE107, 0x4E61000, method_id) if exp_len == 4 else True
        ok(
            ev0[0] == "timer_init" and ev0[1] == GR_OBJ + 0x1E08 and ev0[3:] == (timeout_val, 0)
            and ev1 == ("wait_idle", GR_OBJ, KERNEL_GR, 0, ev0[2], TIMER_MARKER)
            and ev2 == ("handler", expected_handler, GR_OBJ, KERNEL_GR, EXC_DATA)
            and tail_ok,
            f"_nv031677rm({class_id:#x},{method_id:#x}) bad events: {h.events}",
        )

    for class_id, method_id, label in (
        (0xDEAD, 0x1528, "unknown class"), (0xC197, 0x9999, "unknown method"),
        (0xC197, 0x1028, "c097-only method on c197"),
    ):
        h.reset()
        h.write_u32(KERNEL_GR + 0x162C, 0x7777)
        h.write_u32(EXC_DATA + 0x20, class_id)
        h.write_u32(EXC_DATA + 0x2C, method_id)
        h.write_u32(EXC_DATA + 0x40, POISON_EXC)
        h.call("_nv031677rm", GR_OBJ, KERNEL_GR, EXC_DATA)
        ok(
            h.read_u32(EXC_DATA + 0x40) == STATUS_NOT_SUPPORTED and len(h.events) == 1
            and h.events[0][0] == "timer_init" and h.events[0][1] == GR_OBJ + 0x1E08
            and h.events[0][3:] == (0x7777, 0),
            f"_nv031677rm {label} mismatch: {h.events}",
        )

    return passed


def main() -> int:
    desc = __doc__.splitlines()[0] if __doc__ else "Unicorn binary oracle for gp102_nonstall helpers."
    parser = argparse.ArgumentParser(description=desc)
    parser.add_argument("--binary", type=Path, help="Path to stock 580.178.04 nv-kernel.o_binary.")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 if binary is absent.")
    args = parser.parse_args()

    binary = args.binary if args.binary is not None else resolve_580_binary()
    if not binary.exists():
        if args.skip_if_missing:
            print(f"SKIP: stock binary not found at {binary}")
            return 0
        print(f"ERROR: stock binary not found at {binary}", file=sys.stderr)
        return 1

    verify_580_binary(binary, REFERENCE_580_SHA256)
    passed = run_checks(OracleHarness(binary))
    print(f"PASS: {passed} gp102_nonstall Unicorn binary oracle checks")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
