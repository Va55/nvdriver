#!/usr/bin/env python3
"""Unicorn binary oracle for GP100 Pascal CILP helper routines.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for:
  - `_nv006052rm`: maps `(arch, impl)` to chip index (`(0x13, 0)` -> `0x1d`
    for GP100, plus neighboring Maxwell/Pascal/Volta entries).
  - `_nv005887rm`: GP100 Graphics binder installing slot `+0xdf8`
    (`_nv033514rm`) and slot `+0xe08` (`_nv033715rm`).
  - `_nv005888rm`: GP100 Graphics binder installing slot `+0x10f0`
    (`_nv033192rm`) and slot `+0x1120` (`_nv032894rm`).
  - `_nv033192rm`: zeroes MAIN image save counters `+0xd0`, `+0xd4`, `+0xd8`,
    `+0xdc` after calling `_nv033191rm`.
  - `_nv032894rm`: reads MAIN image counters (`+0xf4`, `+0xf8`, `+0xd0`,
    `+0xd4`, `+0xd8`, `+0xdc`) into output (`+0x08`, `+0x0c`, `+0x10`, `+0x14`,
    `+0x1c`, `+0x18` -- note `+0xd8 -> +0x1c` and `+0xdc -> +0x18`) and
    zeroes `+0xd0..=0xdc` when `flag & 1 != 0`.
  - `_nv033715rm`: writes per-context graphics (`+0x80`, downgrading `2 -> 1`
    and programming buffer words `+0x00`, `+0xe8`, `+0xc8`, `+0xcc`) and
    compute (`+0x84`) preemption modes; rejects values `> 2` with `0x40`.
  - `_nv032475rm`: reads `FECS_HOST_INT_STATUS` (`0x409c18`), clears bit `0x1`
    (when handler returns non-zero) and bit `0x2` (`CTXSW_INTR1`) by writing
    `FECS_HOST_INT_CLEAR` (`0x409c20`), sets `gr_data+0x181 = 1` on bit `0x2`,
    and tail-calls `_nv032474rm`.

Out of scope for this compact harness (many unrelated callees): `_nv032696rm`
(27 callees; `0x400100` bit `0x80000` check) and `_nv033514rm` (31 callees;
`0x20801210` control wrapper around slot `+0xe08`).

Fixture-supplied (hooked): diagnostics (`_nv047869rm`, `_nv046745rm`,
`_nv046747rm`, `_nv046752rm`, `_nv046764rm`), resource lookup/lock helpers,
BAR0 read/write vtable slots on `gr+0x17a8`, and object vtable slots.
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

MAIN_COMPUTE_PREEMPT_OFFSET = 0x84
MAIN_GRAPHICS_PREEMPT_OFFSET = 0x80
MAIN_SAVE_OP_COUNTERS = (0xD0, 0xD4, 0xD8, 0xDC)

FECS_HOST_INT_STATUS = 0x409C18
FECS_HOST_INT_CLEAR = 0x409C20
FECS_HOST_INT_BIT0 = 1 << 0
FECS_HOST_INT_CTXSW_INTR1 = 1 << 1

STATUS_OK = 0x00
STATUS_OBJECT_NOT_FOUND = 0x1A
STATUS_INVALID_STATE = 0x40

TEXT, RODATA, DATA, STACK, STOP, OTHER = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000,
)
GPU = DATA
GR = DATA + 0x2000
GR_DATA = DATA + 0x4000
BAR0_OBJ = DATA + 0x5000
BAR0_VT = DATA + 0x5100
MAIN_IMG = DATA + 0x6000
OUT_BUF = DATA + 0x7000
CTX_OBJ = DATA + 0x8000
CHAN_OBJ = DATA + 0x9000
CHAN_GROUP = DATA + 0xA000
MODE_OBJ = DATA + 0xB000
CHIP_INFO = DATA + 0xC000
CHIP_OUT = DATA + 0xC020
GR_BIND_OBJ = DATA + 0xD000
CTX_DESC = DATA + 0x10000
INTR_OUT = DATA + 0x10100
INTR_DESC = DATA + 0x10200
DATA_MAP_SIZE = 0x12000
DATA_RESET_SIZE = 0x11000

INDIRECT = STOP + 0x100
STUB_NAMES = (
    "BAR0_READ", "BAR0_WRITE", "GR_140", "GR_1F0",
    "GR_14A8", "GR_11F8", "GR_D38", "GR_1308",
)
STUBS = {name: STOP + 0x200 + 0x10 * i for i, name in enumerate(STUB_NAMES)}

ROOTS = (
    "_nv006052rm", "_nv005887rm", "_nv005888rm",
    "_nv033192rm", "_nv032894rm", "_nv032475rm", "_nv033715rm",
)
HOOKED = (
    "_nv033191rm",
    "_nv000103rm", "_nv019349rm", "_nv039860rm", "_nv043739rm", "_nv043773rm",
    "_nv046752rm", "_nv047869rm",
    "_nv027609rm", "_nv032474rm", "_nv046745rm", "_nv046764rm", "_nv056699rm",
    "_nv019350rm", "_nv029329rm", "_nv031390rm", "_nv033774rm", "_nv033790rm",
    "_nv033798rm", "_nv033802rm", "_nv033803rm", "_nv033833rm", "_nv041124rm",
    "_nv046747rm", "_nv059830rm",
)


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
            symbols = list(elf.get_section_by_name(".symtab").iter_symbols())
            self.by_name = {s.name: s for s in symbols if s.name}
            text = bytearray(elf.get_section_by_name(".text").data())
            rodata = elf.get_section_by_name(".rodata").data()
            text_shndx = elf.get_section_index(".text")
            rodata_shndx = elf.get_section_index(".rodata")
            starts = sorted(
                (s["st_value"], s["st_size"], s.name)
                for s in symbols
                if s["st_shndx"] == text_shndx and s["st_size"]
            )
            relocations = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in elf.get_section_by_name(".rela.text").iter_relocations()
            )

        offsets = [r[0] for r in relocations]
        entries = {start: name for start, _, name in starts}

        def other_addr(sym) -> int:
            sec = sym["st_shndx"]
            return OTHER + ((sec if isinstance(sec, int) else 0xFF) << 24) + sym["st_value"]

        executed: set[str] = set()
        pending = list(ROOTS)
        while pending:
            name = pending.pop()
            if name in executed or name in HOOKED:
                continue
            executed.add(name)
            sym = self.by_name[name]
            start, size = sym["st_value"], sym["st_size"]
            for off, kind, idx, addend in relocations[
                bisect.bisect_left(offsets, start) : bisect.bisect_left(offsets, start + size)
            ]:
                target = symbols[idx]
                if target.name == "__x86_indirect_thunk_rax":
                    address = INDIRECT
                elif target["st_shndx"] == rodata_shndx:
                    address = RODATA + target["st_value"]
                elif target["st_shndx"] != text_shndx:
                    address = other_addr(target)
                else:
                    address = TEXT + target["st_value"]
                    if off > 0 and kind in (2, 4) and text[off - 1] in (0xE8, 0xE9):
                        callee = entries.get(target["st_value"] + addend + 4)
                        if callee and callee not in HOOKED:
                            pending.append(callee)
                value = address + addend
                if kind in (2, 4):
                    value -= TEXT + off
                elif kind != 11:
                    raise RuntimeError(f"unsupported relocation kind {kind} in {name}+{off - start:#x}")
                if not (-0x80000000 <= value <= 0x7FFFFFFF):
                    raise RuntimeError(
                        f"relocation value {value:#x} out of int32 range in {name}+{off - start:#x} (sym={target.name})"
                    )
                struct.pack_into("<i", text, off, value)

        self.cpu = Uc(UC_ARCH_X86, UC_MODE_64)
        for addr, size in (
            (TEXT, (len(text) + 4095) & ~4095),
            (RODATA, (len(rodata) + 4095) & ~4095),
            (DATA, DATA_MAP_SIZE),
            (STACK, 0x10000),
            (STOP, 0x1000),
        ):
            self.cpu.mem_map(addr, size)
        self.cpu.mem_write(TEXT, bytes(text))
        self.cpu.mem_write(RODATA, rodata)
        self.state: dict = {}
        self.reset_state()

        self.cpu.hook_add(
            UC_HOOK_CODE,
            lambda emu, _a, _s, _u: emu.reg_write(self._rip, emu.reg_read(self._rax)),
            begin=INDIRECT, end=INDIRECT,
        )
        for name in HOOKED:
            entry = TEXT + self.by_name[name]["st_value"]
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=entry, end=entry)
        for label, addr in STUBS.items():
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(label), begin=addr, end=addr)

    def sym_addr(self, name: str) -> int:
        return TEXT + self.by_name[name]["st_value"]

    def reset_state(self) -> None:
        self.state = {
            "bar0": {}, "bar0_reads": [], "bar0_writes": [],
            "diagnostics": [], "calls": [],
            "rc_0103": 0, "rc_39860": 0, "main_ptr": MAIN_IMG,
            "gr_1f0_ret": 0, "gr_140_ret": 0, "gr_140_obj": INTR_DESC,
            "nv056699_ret": 0, "nv031390_ret": 0,
        }
        self.cpu.mem_write(DATA, bytes(DATA_RESET_SIZE))

        # Graphics + BAR0 + FECS interrupt fixture
        self.q(GPU + 0x2300, GR_DATA)
        self.q(GR + 0x17A8, BAR0_OBJ)
        self.q(GR + 0x1F0, STUBS["GR_1F0"])
        self.q(GR + 0x14A8, STUBS["GR_14A8"])
        self.q(GR + 0x11F8, STUBS["GR_11F8"])
        self.q(GR + 0xD38, STUBS["GR_D38"])
        self.q(GR + 0x1308, STUBS["GR_1308"])
        self.q(GR_DATA + 0x140, STUBS["GR_140"])
        self.q(BAR0_OBJ, BAR0_VT)
        self.q(BAR0_VT + 0x28, STUBS["BAR0_READ"])
        self.q(BAR0_VT + 0x40, STUBS["BAR0_WRITE"])

        # Preemption mode fixture (_nv033715rm)
        self.q(CTX_OBJ + 0x470, CHAN_GROUP)
        self.d(CHAN_GROUP + 0x3A4, 7)
        self.q(CTX_DESC + 0x398, MODE_OBJ)

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value)
        emu.reg_write(self._rip, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])

    def _make_hook(self, name: str):
        def run(emu, _address, _size, _unused) -> None:
            args = [emu.reg_read(r) for r in self.arg_regs]
            ret = 0
            if name == "_nv047869rm":
                self.state["diagnostics"].append(("log", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv046745rm":
                self.state["diagnostics"].append(("assert", args[0] & 0xFFFFFFFF))
            elif name == "_nv046747rm":
                self.state["diagnostics"].append(("assert_status", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv046752rm":
                self.state["diagnostics"].append(("assert_52", args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF))
            elif name == "_nv046764rm":
                self.state["calls"].append("_nv046764rm")
            elif name == "_nv033191rm":
                self.state["calls"].append("_nv033191rm")
            elif name == "_nv000103rm":
                self.state["calls"].append("_nv000103rm")
                ret = self.state["rc_0103"]
                if ret == 0:
                    self.q(args[2], CTX_DESC)
            elif name == "_nv039860rm":
                self.state["calls"].append("_nv039860rm")
                ret = self.state["rc_39860"]
                if ret == 0:
                    self.q(args[2], MODE_OBJ)
            elif name == "_nv043739rm":
                self.state["calls"].append("_nv043739rm")
                ret = self.state["main_ptr"]
            elif name == "_nv043773rm":
                self.state["calls"].append("_nv043773rm")
            elif name == "_nv019349rm":
                self.state["calls"].append("_nv019349rm")
                ret = 0xCAFE
            elif name == "_nv033798rm":
                self.q(args[1], CHAN_OBJ)
            elif name == "_nv041124rm":
                self.q(args[2], CHAN_GROUP)
            elif name == "_nv033790rm":
                self.q(args[1], CTX_DESC)
            elif name == "_nv033803rm":
                self.q(args[2], MODE_OBJ)
            elif name == "_nv031390rm":
                ret = self.state["nv031390_ret"]
            elif name == "_nv059830rm":
                self.state["calls"].append("_nv059830rm")
            elif name == "BAR0_READ":
                off = args[1] & 0xFFFFFFFF
                self.state["bar0_reads"].append(off)
                ret = self.state["bar0"].get(off, 0) & 0xFFFFFFFF
            elif name == "BAR0_WRITE":
                off, val = args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF
                self.state["bar0_writes"].append((off, val))
                self.state["bar0"][off] = val
            elif name == "GR_1F0":
                self.state["calls"].append("GR_1F0")
                ret = self.state["gr_1f0_ret"]
            elif name == "GR_140":
                self.state["calls"].append("GR_140")
                self.q(args[3], self.state["gr_140_obj"])
                ret = self.state["gr_140_ret"]
            elif name == "_nv056699rm":
                self.state["calls"].append("_nv056699rm")
                ret = self.state["nv056699_ret"]
            elif name == "_nv027609rm":
                self.state["calls"].append("_nv027609rm")
            elif name == "_nv032474rm":
                self.state["calls"].append("_nv032474rm")
                ret = STATUS_OK
            elif name in (
                "_nv019350rm", "_nv029329rm", "_nv033774rm", "_nv033802rm",
                "_nv033833rm", "GR_14A8", "GR_11F8", "GR_D38", "GR_1308",
            ):
                pass
            else:
                raise RuntimeError(f"unexpected hook: {name}")
            self._leave(emu, ret)

        return run

    def call(self, name: str, *arguments: int) -> int:
        for reg, val in zip(self.arg_regs, arguments, strict=False):
            self.cpu.reg_write(reg, val)
        rsp = STACK + 0xFFC8
        self.cpu.reg_write(self._rsp, rsp)
        self.cpu.reg_write(self._rbp, STACK + 0x8000)
        self.cpu.mem_write(rsp, struct.pack("<Q", STOP))
        self.cpu.emu_start(self.sym_addr(name), STOP, count=400000)
        if self.cpu.reg_read(self._rip) != STOP:
            raise RuntimeError(f"{name} did not return to STOP sentinel")
        return self.cpu.reg_read(self._rax) & 0xFFFFFFFF

    def b(self, addr: int) -> int: return self.cpu.mem_read(addr, 1)[0]
    def d(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))
    def q(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<Q", val))
    def h(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<H", val & 0xFFFF))
    def u16(self, addr: int) -> int: return struct.unpack("<H", self.cpu.mem_read(addr, 2))[0]
    def u32(self, addr: int) -> int: return struct.unpack("<I", self.cpu.mem_read(addr, 4))[0]
    def u64(self, addr: int) -> int: return struct.unpack("<Q", self.cpu.mem_read(addr, 8))[0]


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def check(label: str, cond: bool, detail: str = "") -> None:
        nonlocal passed
        if not cond:
            raise AssertionError(f"FAIL [{label}]: {detail}")
        passed += 1

    # 1. _nv006052rm: (arch, impl) -> chip index (GP100 = (0x13, 0) -> 0x1d)
    for arch, impl, exp in (
        (0x11, 0x7, 0x18), (0x11, 0x8, 0x19),
        (0x12, 0x0, 0x1A), (0x12, 0x4, 0x1B), (0x12, 0x6, 0x1C),
        (0x13, 0x0, 0x1D), (0x13, 0x2, 0x1E), (0x13, 0x4, 0x1F), (0x13, 0x6, 0x20),
        (0x13, 0x7, 0x21), (0x13, 0x8, 0x22),
        (0x14, 0x0, 0x23),
    ):
        h.reset_state()
        h.h(CHIP_OUT, 0xFFFF)
        h.call("_nv006052rm", CHIP_OUT, arch, impl)
        got = h.u16(CHIP_OUT)
        check(f"chip_idx_{arch:#x}_{impl:#x}", got == exp, f"got={got:#x} exp={exp:#x}")

    # 2. _nv005887rm / _nv005888rm: GP100 (0x1d) Graphics slot bindings
    h.reset_state()
    h.h(CHIP_INFO + 0x10, 0x1D)
    h.call("_nv005887rm", GR_BIND_OBJ, CHIP_INFO)
    check("bind_5887_gp100_df8", h.u64(GR_BIND_OBJ + 0xDF8) == h.sym_addr("_nv033514rm"),
          f"got={h.u64(GR_BIND_OBJ + 0xDF8):#x} exp={h.sym_addr('_nv033514rm'):#x}")
    check("bind_5887_gp100_e08", h.u64(GR_BIND_OBJ + 0xE08) == h.sym_addr("_nv033715rm"),
          f"got={h.u64(GR_BIND_OBJ + 0xE08):#x} exp={h.sym_addr('_nv033715rm'):#x}")
    h.reset_state()
    h.h(CHIP_INFO + 0x10, 0x1D)
    h.call("_nv005888rm", GR_BIND_OBJ, CHIP_INFO)
    check("bind_5888_gp100_10f0", h.u64(GR_BIND_OBJ + 0x10F0) == h.sym_addr("_nv033192rm"),
          f"got={h.u64(GR_BIND_OBJ + 0x10F0):#x} exp={h.sym_addr('_nv033192rm'):#x}")
    check("bind_5888_gp100_1120", h.u64(GR_BIND_OBJ + 0x1120) == h.sym_addr("_nv032894rm"),
          f"got={h.u64(GR_BIND_OBJ + 0x1120):#x} exp={h.sym_addr('_nv032894rm'):#x}")

    # 3. _nv033192rm: zeroes MAIN +0xd0..=0xdc, leaving neighbors untouched
    h.reset_state()
    h.d(MAIN_IMG + 0xCC, 0xAAAAAAAA)
    for off in MAIN_SAVE_OP_COUNTERS:
        h.d(MAIN_IMG + off, 0x12340000 | off)
    h.d(MAIN_IMG + 0xE0, 0xBBBBBBBB)
    rc = h.call("_nv033192rm", GPU, GR, MAIN_IMG)
    check(
        "zero_counters_ok",
        rc == STATUS_OK
        and h.state["calls"] == ["_nv033191rm"]
        and all(h.u32(MAIN_IMG + off) == 0 for off in MAIN_SAVE_OP_COUNTERS)
        and h.u32(MAIN_IMG + 0xCC) == 0xAAAAAAAA
        and h.u32(MAIN_IMG + 0xE0) == 0xBBBBBBBB,
        f"rc={rc:#x} calls={h.state['calls']} vals={[hex(h.u32(MAIN_IMG + o)) for o in (0xCC, *MAIN_SAVE_OP_COUNTERS, 0xE0)]}",
    )

    # 4. _nv032894rm: reads +0xf4/+0xf8/+0xd0..=0xdc (note +0xd8->+0x1c, +0xdc->+0x18)
    for clear_flag in (0, 1):
        h.reset_state()
        h.d(MAIN_IMG + 0xF4, 0x1111)
        h.d(MAIN_IMG + 0xF8, 0x2222)
        h.d(MAIN_IMG + 0xD0, 0x3333)
        h.d(MAIN_IMG + 0xD4, 0x4444)
        h.d(MAIN_IMG + 0xD8, 0x5555)
        h.d(MAIN_IMG + 0xDC, 0x6666)
        h.d(OUT_BUF + 0x04, clear_flag)
        rc = h.call("_nv032894rm", GPU, GR, 0x100, OUT_BUF)
        exp_counters = (0, 0, 0, 0) if clear_flag else (0x3333, 0x4444, 0x5555, 0x6666)
        check(
            f"read_counters_clear_{clear_flag}",
            rc == STATUS_OK
            and h.u32(OUT_BUF + 0x08) == 0x1111
            and h.u32(OUT_BUF + 0x0C) == 0x2222
            and h.u32(OUT_BUF + 0x10) == 0x3333
            and h.u32(OUT_BUF + 0x14) == 0x4444
            and h.u32(OUT_BUF + 0x1C) == 0x5555
            and h.u32(OUT_BUF + 0x18) == 0x6666
            and tuple(h.u32(MAIN_IMG + off) for off in MAIN_SAVE_OP_COUNTERS) == exp_counters
            and h.u32(MAIN_IMG + 0xF4) == 0x1111
            and h.u32(MAIN_IMG + 0xF8) == 0x2222,
            f"rc={rc:#x} out={[hex(h.u32(OUT_BUF + o)) for o in (0x08, 0x0C, 0x10, 0x14, 0x18, 0x1C)]}",
        )

    # Error paths in _nv032894rm
    h.reset_state()
    h.state["rc_0103"] = 0x1F
    rc = h.call("_nv032894rm", GPU, GR, 0x100, OUT_BUF)
    check("read_counters_err_0103", rc == 0x1F and ("assert_52", 0x1F, 0x8CE) in h.state["diagnostics"],
          f"rc={rc:#x} diags={h.state['diagnostics']}")
    h.reset_state()
    h.state["rc_39860"] = 0x1F
    rc = h.call("_nv032894rm", GPU, GR, 0x100, OUT_BUF)
    check("read_counters_err_39860", rc == STATUS_INVALID_STATE and "_nv019349rm" in h.state["calls"],
          f"rc={rc:#x} calls={h.state['calls']}")
    h.reset_state()
    h.state["main_ptr"] = 0
    rc = h.call("_nv032894rm", GPU, GR, 0x100, OUT_BUF)
    check("read_counters_err_null_main", rc == STATUS_OBJECT_NOT_FOUND, f"rc={rc:#x}")

    # 5. _nv033715rm: preemption mode validation & MAIN +0x80/+0x84 writes
    for gfx, cmp_mode, exp_gfx, exp_cmp in (
        (0, 0, 0, 0),
        (0, 1, 0, 1),
        (0, 2, 0, 2),
        (1, 2, 1, 2),
        (2, 2, 1, 2),  # stock downgrades gfx mode 2 -> 1 at 0x66d790
    ):
        h.reset_state()
        h.d(MAIN_IMG + MAIN_GRAPHICS_PREEMPT_OFFSET, 0xA5A5A5A5)
        h.d(MAIN_IMG + MAIN_COMPUTE_PREEMPT_OFFSET, 0x5A5A5A5A)
        h.d(MODE_OBJ + 0x20, gfx)
        h.d(MODE_OBJ + 0x24, cmp_mode)
        h.q(MODE_OBJ + 0x10, 0x11223344_55667788)
        h.q(MODE_OBJ + 0x18, 0xAABBCCDD_EEFF0011)
        rc = h.call("_nv033715rm", GPU, GR, CTX_OBJ, MAIN_IMG)
        buf_ok = (
            gfx != 2
            or (
                h.u32(MAIN_IMG + 0x00) == 0x55667788
                and h.u32(MAIN_IMG + 0xE8) == 0x11223344
                and h.u32(MAIN_IMG + 0xC8) == 0xEEFF0011
                and h.u32(MAIN_IMG + 0xCC) == 0xAABBCCDD
            )
        )
        check(
            f"set_preempt_gfx{gfx}_cmp{cmp_mode}",
            rc == STATUS_OK
            and h.u32(MAIN_IMG + MAIN_GRAPHICS_PREEMPT_OFFSET) == exp_gfx
            and h.u32(MAIN_IMG + MAIN_COMPUTE_PREEMPT_OFFSET) == exp_cmp
            and buf_ok,
            f"rc={rc:#x} gfx={h.u32(MAIN_IMG + 0x80)} cmp={h.u32(MAIN_IMG + 0x84)} buf_ok={buf_ok}",
        )

    for label, gfx, cmp_mode, exp_assert in (
        ("bad_cmp_3", 0, 3, 0x13A),
        ("bad_cmp_max", 0, 0xFFFFFFFF, 0x13A),
        ("bad_gfx_3", 3, 0, 0x15A),
        ("bad_gfx_max", 0xFFFFFFFF, 2, 0x15A),
    ):
        h.reset_state()
        h.d(MAIN_IMG + MAIN_GRAPHICS_PREEMPT_OFFSET, 0xDEADBEEF)
        h.d(MAIN_IMG + MAIN_COMPUTE_PREEMPT_OFFSET, 0xCAFEBABE)
        h.d(MODE_OBJ + 0x20, gfx)
        h.d(MODE_OBJ + 0x24, cmp_mode)
        rc = h.call("_nv033715rm", GPU, GR, CTX_OBJ, MAIN_IMG)
        check(
            f"set_preempt_{label}",
            rc == STATUS_INVALID_STATE
            and ("assert", exp_assert) in h.state["diagnostics"]
            and h.u32(MAIN_IMG + MAIN_GRAPHICS_PREEMPT_OFFSET) == 0xDEADBEEF
            and h.u32(MAIN_IMG + MAIN_COMPUTE_PREEMPT_OFFSET) == 0xCAFEBABE,
            f"rc={rc:#x} diags={h.state['diagnostics']}",
        )

    # 6. _nv032475rm: FECS_HOST_INT_STATUS (0x409c18) -> FECS_HOST_INT_CLEAR (0x409c20)
    h.reset_state()
    h.state["bar0"] = {FECS_HOST_INT_STATUS: 0}
    rc = h.call("_nv032475rm", GPU, GR, INTR_OUT)
    check("fecs_intr_idle",
          rc == STATUS_OK and h.state["bar0_reads"] == [FECS_HOST_INT_STATUS]
          and not h.state["bar0_writes"] and h.state["calls"] == ["_nv032474rm"],
          f"rc={rc:#x} reads={h.state['bar0_reads']} writes={h.state['bar0_writes']} calls={h.state['calls']}")

    h.reset_state()
    h.state["bar0"] = {FECS_HOST_INT_STATUS: FECS_HOST_INT_CTXSW_INTR1}
    h.d(INTR_DESC + 0x270, 0x12)
    h.d(INTR_DESC + 0x274, 0x34)
    h.q(INTR_DESC + 0x260, 0x11223344_55667788)
    rc = h.call("_nv032475rm", GPU, GR, INTR_OUT)
    check("fecs_intr_ctxsw_intr1",
          rc == STATUS_OK and h.state["bar0_reads"] == [FECS_HOST_INT_STATUS]
          and h.state["bar0_writes"] == [(FECS_HOST_INT_CLEAR, FECS_HOST_INT_CTXSW_INTR1)]
          and h.b(GR_DATA + 0x181) == 1 and h.u32(INTR_OUT + 0x10) == 0x12000034
          and h.u64(INTR_OUT + 0x08) == 0x11223344_55667788 and h.u32(INTR_OUT + 0x44) == 0x10
          and h.state["calls"] == ["GR_140", "_nv056699rm", "_nv032474rm"],
          f"rc={rc:#x} writes={h.state['bar0_writes']} calls={h.state['calls']}")

    h.reset_state()
    h.state["gr_1f0_ret"] = 1
    h.state["bar0"] = {FECS_HOST_INT_STATUS: FECS_HOST_INT_BIT0 | FECS_HOST_INT_CTXSW_INTR1}
    h.q(INTR_DESC + 0x260, 0x55)
    rc = h.call("_nv032475rm", GPU, GR, INTR_OUT)
    check("fecs_intr_bit0_then_intr1",
          rc == STATUS_OK
          and h.state["bar0_writes"] == [(FECS_HOST_INT_CLEAR, FECS_HOST_INT_BIT0),
                                         (FECS_HOST_INT_CLEAR, FECS_HOST_INT_CTXSW_INTR1)]
          and h.state["calls"] == ["GR_1F0", "_nv046764rm", "_nv027609rm", "GR_140", "_nv056699rm", "_nv032474rm"],
          f"rc={rc:#x} writes={h.state['bar0_writes']} calls={h.state['calls']}")

    h.reset_state()
    h.state["gr_1f0_ret"] = 0
    h.state["bar0"] = {FECS_HOST_INT_STATUS: FECS_HOST_INT_BIT0}
    rc = h.call("_nv032475rm", GPU, GR, INTR_OUT)
    check("fecs_intr_bit0_no_clear",
          rc == STATUS_OK and not h.state["bar0_writes"] and h.state["calls"] == ["GR_1F0", "_nv032474rm"],
          f"rc={rc:#x} writes={h.state['bar0_writes']} calls={h.state['calls']}")

    h.reset_state()
    h.state["gr_140_obj"] = 0
    h.state["bar0"] = {FECS_HOST_INT_STATUS: FECS_HOST_INT_CTXSW_INTR1}
    rc = h.call("_nv032475rm", GPU, GR, INTR_OUT)
    check("fecs_intr_intr1_null_obj",
          rc == STATUS_INVALID_STATE and ("assert", 0x715) in h.state["diagnostics"]
          and h.u32(INTR_OUT + 0x10) == 0xFFFFFFFF and h.u64(INTR_OUT + 0x08) == 0,
          f"rc={rc:#x} diags={h.state['diagnostics']}")

    return passed


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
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
    print(f"OK: {passed} GP100 Pascal CILP Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
