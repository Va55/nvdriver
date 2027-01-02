#!/usr/bin/env python3
"""Unicorn characterization of uncovered stock 580.178.04 GR global-buffer symbols.

Executes the original `nv-kernel.o_binary` machine code
(`5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b`) under Unicorn
for 8 symbols cited by `src/nvidia/src/gpu/gr_global_buffers.rs` not covered by
`tools/check_gpu_gr_boot_gp104_binary.py` (which covers
`_nv030622rm`, `_nv030768rm`, `_nv031673rm`, `_nv031641rm`, `_nv031620rm`,
`_nv033010rm`, `_nv033724rm`, `_nv031652rm`, `_nv031653rm`, and `_nv031654rm`):

  - `_nv030619rm`: GPU+420 GM107/GM108 chip limits table (`.rodata+0x4c5ffa0`).
  - `_nv033723rm`: GR+d80 GM107/GM108 buffer clamp (`0xffff / id_1e`, `& ~3`, logs).
  - `_nv031651rm`: GR+d88 GM107/GM108 attribute CB size calculation & caching.
  - `_nv041187rm`: context-buffer index gate (0..=9; without 3D admits 6..=9).
  - `_nv032931rm`: gated GR context buffer dispatcher (NULL guards, `_nv041187rm`).
  - `_nv032909rm`: engine context properties dispatcher (IDs 0x00..=0x19, errors).
  - `_nv058191rm`: `NV2080_CTRL_CMD_INTERNAL_STATIC_KGR_GET_CONTEXT_BUFFERS_INFO`.
  - `_nv057935rm`: internal handler (lock guards, 0x680 clear, 26-ID loop, MIG err).

This script does not read or execute Rust source and touches no hardware.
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

STATUS_OK, STATUS_INVALID_ARGUMENT, STATUS_INVALID_LOCK_STATE = 0x00, 0x1F, 0x2F
STATUS_INVALID_STATE, STATUS_NOT_SUPPORTED, STATUS_GENERIC = 0x40, 0x56, 0x59
STATUS_SENTINEL, UNINIT_U32, CANARY_U32 = 0xDEAD0001, 0xFFFFFFFF, 0xA5A55A5A
CTRL_CMD_STATIC_KGR_CTX_BUFFERS, PARAMS_BYTES = 0x20800A33, 0x680

TEXT, RODATA, DATA, STACK, STOP, OTHER, STUBS = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000, 0x70000000,
)
GPU, GR, GRINFO, KGR, KGR_VTBL, SUBDEV, MGR = (
    DATA, DATA + 0x4000, DATA + 0x6000, DATA + 0x7000, DATA + 0x7400, DATA + 0x7800, DATA + 0x7C00,
)
OUT_SIZE, OUT_ALIGN, PARAMS = DATA + 0x8000, DATA + 0x8010, DATA + 0x9000
INDIRECT, GR_C78, GR_C90, GR_D20, GR_DC8, GR_DD0, GR_1158, KGR_CTRL = (
    STUBS + 0x10 * i for i in range(8)
)

ROOTS = (
    "_nv030619rm", "_nv033723rm", "_nv031651rm", "_nv041187rm",
    "_nv032931rm", "_nv032909rm", "_nv058191rm", "_nv057935rm",
)
HOOKED = (
    "_nv029329rm", "_nv047869rm", "_nv046745rm", "_nv046747rm", "_nv046752rm",
    "_nv032884rm", "_nv033034rm", "_nv033155rm",
    "_nv054248rm", "_nv054113rm", "_nv052705rm", "_nv041838rm", "_nv000333rm",
    "_nv041776rm", "_nv017887rm", "_nv017890rm", "_nv017898rm",
    "_nv034063rm", "_nv033983rm", "_nv034062rm", "_nv017885rm",
)
GM10X_TABLE = {
    0x14: 1, 0x15: 2, 0x16: 4, 0x17: 5, 0x18: 1, 0x19: 4, 0x1A: 0, 0x1B: 2,
    0x1C: 2, 0x1D: 0, 0x1E: 3, 0x1F: 1, 0x20: 0, 0x21: 0, 0x22: 0, 0x23: 0,
    0x24: 0, 0x25: 2, 0x26: 0, 0x27: 0, 0x28: 0, 0x29: 0, 0x2A: 8,
}
# Engine-id -> GR+dd0 index mapping in `_nv032909rm` (note 0x0d->6, 0x0e->5 swap).
DD0_MAP = {0x0B: 3, 0x0C: 4, 0x0D: 6, 0x0E: 5, 0x0F: 7, 0x19: 9}
FIXED_ALIGN_HELPERS = {0x00: ("_nv032884rm", 0x8840), 0x08: ("_nv033155rm", 0x1550), 0x09: ("_nv033034rm", 0x0340)}
FIXED_BY_NAME = {name: base for name, base in FIXED_ALIGN_HELPERS.values()}


def require(cond: bool, msg: str) -> None:
    if not cond:
        raise AssertionError(msg)


class GrGlobalBuffersOracle:
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64, Uc
        from unicorn.x86_const import (
            UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_RAX, UC_X86_REG_RBP,
            UC_X86_REG_RCX, UC_X86_REG_RDI, UC_X86_REG_RDX, UC_X86_REG_RIP,
            UC_X86_REG_RSI, UC_X86_REG_RSP,
        )

        self._rax, self._rbp, self._rip, self._rsp = UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RIP, UC_X86_REG_RSP
        self._arg_regs = (UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX, UC_X86_REG_RCX, UC_X86_REG_R8, UC_X86_REG_R9)
        self.checks = 0
        self.state: dict = {}

        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            symbols = list(elf.get_section_by_name(".symtab").iter_symbols())
            self.by_name = {s.name: s for s in symbols if s.name}
            for name in ROOTS + HOOKED:
                require(sum(s.name == name for s in symbols) == 1, f"expected unique symbol {name}")
            text = bytearray(elf.get_section_by_name(".text").data())
            rodata = elf.get_section_by_name(".rodata").data()
            text_shndx = elf.get_section_index(".text")
            rodata_shndx = elf.get_section_index(".rodata")
            starts = sorted((s["st_value"], s["st_size"], s.name) for s in symbols if s["st_shndx"] == text_shndx and s["st_size"])
            relas = sorted((r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"]) for r in elf.get_section_by_name(".rela.text").iter_relocations())

        rela_offs = [r[0] for r in relas]
        entries = {start: name for start, _, name in starts}
        patched = 0
        for name in ROOTS:
            sym = self.by_name[name]
            start, size = sym["st_value"], sym["st_size"]
            for off, kind, sym_idx, addend in relas[bisect.bisect_left(rela_offs, start) : bisect.bisect_left(rela_offs, start + size)]:
                target = symbols[sym_idx]
                sh = target["st_shndx"]
                if target.name == "__x86_indirect_thunk_rax":
                    addr = INDIRECT
                elif sh == rodata_shndx:
                    addr = RODATA + target["st_value"]
                elif sh != text_shndx:
                    addr = OTHER + ((sh if isinstance(sh, int) else 0xFF) << 24) + target["st_value"]
                else:
                    addr = TEXT + target["st_value"]
                    if kind in (2, 4) and off > 0 and text[off - 1] in (0xE8, 0xE9):
                        callee = entries.get(target["st_value"] + addend + 4)
                        require(callee in ROOTS or callee in HOOKED, f"unhooked callee {callee} from {name}+{off - start:#x}")
                val = addr + addend
                if kind in (2, 4):
                    val -= TEXT + off
                elif kind != 11:
                    raise RuntimeError(f"unsupported reloc kind {kind} in {name}+{off - start:#x}")
                require(-0x80000000 <= val <= 0x7FFFFFFF, f"reloc out of range in {name}+{off - start:#x}")
                struct.pack_into("<i", text, off, val)
                patched += 1
        require(patched > 0, "no relocations patched")

        self.uc = Uc(UC_ARCH_X86, UC_MODE_64)
        for base, size in (
            (TEXT, (len(text) + 4095) & ~4095), (RODATA, (len(rodata) + 4095) & ~4095),
            (DATA, 0x10000), (STACK, 0x10000), (STOP, 0x1000), (STUBS, 0x1000),
        ):
            self.uc.mem_map(base, size)
        self.uc.mem_write(TEXT, bytes(text))
        self.uc.mem_write(RODATA, rodata)

        self.uc.hook_add(UC_HOOK_CODE, lambda emu, _a, _s, _u: emu.reg_write(self._rip, emu.reg_read(self._rax)), begin=INDIRECT, end=INDIRECT)
        for name in HOOKED:
            entry = TEXT + self.by_name[name]["st_value"]
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=entry, end=entry)
        for label, addr in (
            ("GR_C78", GR_C78), ("GR_C90", GR_C90), ("GR_D20", GR_D20),
            ("GR_DC8", GR_DC8), ("GR_DD0", GR_DD0), ("GR_1158", GR_1158), ("KGR_CTRL", KGR_CTRL),
        ):
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(label), begin=addr, end=addr)
        chip_entry = TEXT + self.by_name["_nv030619rm"]["st_value"]
        self.uc.hook_add(UC_HOOK_CODE, self._chip_override_hook, begin=chip_entry, end=chip_entry)
        self.reset()

    def expect(self, cond: bool, msg: str) -> None:
        require(cond, msg)
        self.checks += 1

    def reset(self) -> None:
        self.state = {
            "diags": [], "calls": [], "chip_override": None, "tpcs": 5, "gpc_seq": [1], "gpc_idx": 0,
            "lock_a": 1, "lock_b": 1, "virt_enabled": False, "mig_rc": STATUS_OK,
            "fixed_rc": {}, "dc8_rc": STATUS_OK, "dd0_rc": {}, "d20_rc": {},
            "kgr_ctrl_rc": STATUS_SENTINEL, "kgr_ctrl_args": None,
        }
        self.uc.mem_write(DATA, bytes(0x10000))
        self.q(GPU + 0x420, TEXT + self.by_name["_nv030619rm"]["st_value"])
        self.q(GPU + 0x1FC8, 0)
        for off, target in (
            (0xC78, GR_C78), (0xC90, GR_C90), (0xD20, GR_D20),
            (0xD80, TEXT + self.by_name["_nv033723rm"]["st_value"]),
            (0xD88, TEXT + self.by_name["_nv031651rm"]["st_value"]),
            (0xDC8, GR_DC8), (0xDD0, GR_DD0), (0x1158, GR_1158), (0x15F8, GRINFO),
        ):
            self.q(GR + off, target)
        self.uc.mem_write(GR + 0x15C0, b"\x00")
        self.uc.mem_write(GR + 0x160C, b"\x01")
        for off, val in ((0x08, UNINIT_U32), (0x0C, 0xFF0), (0x14, 0xAA0), (0x18, 0x1800), (0x1C, 0x1000), (0x20, CANARY_U32), (0x28, CANARY_U32 ^ 0xFFFF)):
            self.d(GRINFO + off, val)
        self.q(KGR + 0x00, KGR_VTBL)
        self.q(KGR_VTBL + 0x318, KGR_CTRL)
        self.q(KGR + 0x158, SUBDEV)
        self.q(SUBDEV + 0xE0, GPU)

    def _chip_override_hook(self, emu, _addr: int, _size: int, _user: object) -> None:
        if self.state["chip_override"] is not None:
            self._leave(emu, self.state["chip_override"].get(emu.reg_read(self._arg_regs[1]) & 0xFFFFFFFF, 0))

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        ret = struct.unpack("<Q", emu.mem_read(rsp, 8))[0]
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, ret)

    def _make_hook(self, name: str) -> Callable:
        def run(emu, _addr: int, _size: int, _user: object) -> None:
            a = [emu.reg_read(r) for r in self._arg_regs]
            ret = 0
            if name == "_nv029329rm":
                self.state["calls"].append(("_nv029329rm", a[0], a[1] & 0xFFFFFFFF))
                ret = GRINFO
            elif name == "_nv047869rm":
                self.state["diags"].append(("log", a[0] & 0xFFFFFFFF, a[1] & 0xFFFFFFFF))
                ret = STATUS_SENTINEL
            elif name == "_nv046745rm":
                self.state["diags"].append(("assert", a[0] & 0xFFFFFFFF))
                ret = STATUS_SENTINEL
            elif name == "_nv046747rm":
                self.state["diags"].append(("status_assert", a[0] & 0xFFFFFFFF, a[1] & 0xFFFFFFFF))
                ret = STATUS_SENTINEL
            elif name == "_nv046752rm":
                self.state["diags"].append(("level_assert", a[0] & 0xFFFFFFFF, a[1] & 0xFFFFFFFF, a[2] & 0xFFFFFFFF))
                ret = STATUS_SENTINEL
            elif name == "GR_C78":
                seq = self.state["gpc_seq"]
                ret = seq[min(self.state["gpc_idx"], len(seq) - 1)]
                self.state["gpc_idx"] += 1
                self.state["calls"].append(("GR_C78", ret))
            elif name == "GR_C90":
                ret = self.state["tpcs"]
                self.state["calls"].append(("GR_C90", ret))
            elif name == "GR_D20":
                idx = a[2] & 0xFFFFFFFF
                self.state["calls"].append(("GR_D20", idx, a[3], a[4]))
                ret = self.state["d20_rc"].get(idx, STATUS_OK)
                if ret == STATUS_OK:
                    self.d(a[3], 0xD20000 + idx * 0x100)
                    self.d(a[4], 0x1000 if idx >= 2 else 0x100)
            elif name == "GR_DC8":
                self.state["calls"].append(("GR_DC8", a[2], a[3]))
                ret = self.state["dc8_rc"]
                if ret == STATUS_OK:
                    self.d(a[2], 0xDC800)
                    self.d(a[3], 0x200)
            elif name == "GR_DD0":
                idx = a[2] & 0xFFFFFFFF
                self.state["calls"].append(("GR_DD0", idx, a[3], a[4]))
                ret = self.state["dd0_rc"].get(idx, STATUS_OK)
                if ret == STATUS_OK:
                    self.d(a[3], 0xDD0000 + idx * 0x10)
                    self.d(a[4], 0x400 + idx * 0x10)
            elif name == "GR_1158":
                self.state["calls"].append(("GR_1158",))
                ret = 0x11580
            elif name in FIXED_BY_NAME:
                self.state["calls"].append((name, a[2]))
                ret = self.state["fixed_rc"].get(name, STATUS_OK)
                if ret == STATUS_OK:
                    self.d(a[2], FIXED_BY_NAME[name])
            elif name == "_nv054248rm":
                ret = self.state["lock_a"]
            elif name == "_nv054113rm":
                ret = self.state["lock_b"]
            elif name == "_nv052705rm":
                self.state["calls"].append(("_nv052705rm", a[0], a[1] & 0xFF, a[2]))
                self.uc.mem_write(a[0], bytes([a[1] & 0xFF]) * a[2])
                ret = a[0]
            elif name == "_nv041838rm":
                self.state["calls"].append(("_nv041838rm", a[0], a[1]))
                ret = int(bool(self.state["virt_enabled"]))
            elif name == "_nv000333rm":
                self.state["calls"].append(("_nv000333rm", a[0]))
                ret = GR
            elif name == "_nv041776rm":
                self.state["calls"].append(("_nv041776rm", a[0], a[1], a[2], a[3]))
                ret = self.state["mig_rc"]
            elif name == "KGR_CTRL":
                self.state["kgr_ctrl_args"] = (a[0], a[1] & 0xFFFFFFFF, a[2], a[3] & 0xFFFFFFFF)
                ret = self.state["kgr_ctrl_rc"]
            else:
                raise RuntimeError(f"unexpected hook {name}")
            self._leave(emu, ret)

        return run

    def call(self, name: str, *args: int) -> int:
        for reg, val in zip(self._arg_regs, args, strict=False):
            self.uc.reg_write(reg, val)
        rsp = STACK + 0xFFC8
        self.uc.reg_write(self._rsp, rsp)
        self.uc.reg_write(self._rbp, STACK + 0x8000)
        self.uc.mem_write(rsp, struct.pack("<Q", STOP))
        self.uc.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=200000)
        require(self.uc.reg_read(self._rip) == STOP, f"{name} did not reach STOP")
        return self.uc.reg_read(self._rax) & 0xFFFFFFFF

    def d(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def q(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<Q", val))

    def u32(self, addr: int) -> int:
        return struct.unpack("<I", self.uc.mem_read(addr, 4))[0]


def verify_chip_table(o: GrGlobalBuffersOracle) -> None:
    o.reset()
    for idx, exp in GM10X_TABLE.items():
        got = o.call("_nv030619rm", GPU, idx)
        o.expect(got == exp, f"_nv030619rm({idx:#x}) = {got:#x}, expected {exp:#x}")
    for idx in (0x00, 0x13, 0x2B, 0x2F, 0xFFFFFFFF):
        got = o.call("_nv030619rm", GPU, idx)
        o.expect(got == 0, f"_nv030619rm({idx:#x}) = {got:#x}, expected 0")


def verify_maxwell1_clamp(o: GrGlobalBuffersOracle) -> None:
    o.reset()
    o.call("_nv033723rm", GPU, GR)
    o.expect(o.state["diags"] == [], f"unexpected GM10X clamp diags: {o.state['diags']}")
    o.expect(tuple(o.u32(GRINFO + x) for x in (0x0C, 0x14, 0x18, 0x1C)) == (0xFF0, 0xAA0, 0x1800, 0x1000), "default mutated")
    o.expect((o.u32(GRINFO + 0x20), o.u32(GRINFO + 0x28)) == (CANARY_U32, CANARY_U32 ^ 0xFFFF), "GRinfo+0x20/+0x28 touched")

    # id_1e == 0 logs and asserts without dividing or modifying GRinfo.
    o.reset()
    o.state["chip_override"] = {0x1E: 0}
    o.call("_nv033723rm", GPU, GR)
    o.expect(o.state["diags"] == [("log", 0xE474F82, 0x29CD0000), ("assert", 0x29CD)], "id_1e==0 diags mismatch")
    o.expect(tuple(o.u32(GRINFO + x) for x in (0x0C, 0x14, 0x18, 0x1C)) == (0xFF0, 0xAA0, 0x1800, 0x1000), "id_1e==0 mutated")
    o.expect((o.u32(GRINFO + 0x20), o.u32(GRINFO + 0x28)) == (CANARY_U32, CANARY_U32 ^ 0xFFFF), "id_1e==0 +0x20/+0x28")

    # All four clamps trigger; alpha limit rounds down to multiple of 4; +0x20/+0x28 untouched.
    o.reset()
    for off, val in ((0x0C, 0x6000), (0x14, 0x5800), (0x18, 0x6000), (0x1C, 0x5555)):
        o.d(GRINFO + off, val)
    o.call("_nv033723rm", GPU, GR)
    o.expect(tuple(o.u32(GRINFO + x) for x in (0x0C, 0x14, 0x18, 0x1C)) == (0x5555, 0x5555, 0x5554, 0x5554), "all-four clamp")
    o.expect(o.state["diags"] == [("log", 0xE474F82, c) for c in (0x29D31100, 0x29DB1100, 0x29E31100, 0x29EB1100)], "all-four logs")
    o.expect((o.u32(GRINFO + 0x20), o.u32(GRINFO + 0x28)) == (CANARY_U32, CANARY_U32 ^ 0xFFFF), "clamped +0x20/+0x28 touched")

    # Cross-field only clamps without exceeding 0xffff / id_1e.
    o.reset()
    for off, val in ((0x0C, 0x1000), (0x14, 0x1200), (0x18, 0x1000), (0x1C, 0x1100)):
        o.d(GRINFO + off, val)
    o.call("_nv033723rm", GPU, GR)
    o.expect(tuple(o.u32(GRINFO + x) for x in (0x0C, 0x14, 0x18, 0x1C)) == (0x1000, 0x1000, 0x1000, 0x1000), "cross-field clamp")
    o.expect(o.state["diags"] == [("log", 0xE474F82, c) for c in (0x29DB1100, 0x29EB1100)], "cross-field logs")


def verify_maxwell1_attribute(o: GrGlobalBuffersOracle) -> None:
    for tpcs in range(1, 6):
        o.reset()
        o.state["tpcs"] = tpcs
        o.d(OUT_SIZE, CANARY_U32)
        rc = o.call("_nv031651rm", GPU, GR, OUT_SIZE)
        exp = tpcs * 0x4FE00
        o.expect(rc == STATUS_OK and o.u32(OUT_SIZE) == exp and o.u32(GRINFO + 0x08) == exp, f"tpcs={tpcs} mismatch")

    # Cache hit returns GRinfo+0x08 without querying TPC or GPC counts.
    o.reset()
    o.d(GRINFO + 0x08, 0x123400)
    o.d(OUT_SIZE, CANARY_U32)
    rc = o.call("_nv031651rm", GPU, GR, OUT_SIZE)
    o.expect(rc == STATUS_OK and o.u32(OUT_SIZE) == 0x123400, "cache hit mismatch")
    o.expect(all(c[0] not in ("GR_C90", "GR_C78") for c in o.state["calls"]), "cache hit queried TPC/GPC")

    # gr_15c0=1 with PES capacity 6 > 5 TPCs calls GR+c78 twice and uses the 2nd return (2 -> 12).
    o.reset()
    o.uc.mem_write(GR + 0x15C0, b"\x01")
    o.state["tpcs"], o.state["gpc_seq"] = 5, [1, 2]
    rc = o.call("_nv031651rm", GPU, GR, OUT_SIZE)
    exp_pes = (12 * 0xFF0 + 5 * 0x1800) * 0x20
    o.expect(rc == STATUS_OK and o.u32(OUT_SIZE) == exp_pes and o.u32(GRINFO + 0x08) == exp_pes, "gr_15c0 cap>tpcs")
    o.expect([c for c in o.state["calls"] if c[0] == "GR_C78"] == [("GR_C78", 1), ("GR_C78", 2)], "2 GR_C78 calls")

    # gr_15c0=1 with PES capacity 6 <= 7 TPCs calls GR+c78 once and uses tpcs=7 for beta.
    o.reset()
    o.uc.mem_write(GR + 0x15C0, b"\x01")
    o.state["tpcs"], o.state["gpc_seq"] = 7, [1]
    rc = o.call("_nv031651rm", GPU, GR, OUT_SIZE)
    o.expect(rc == STATUS_OK and o.u32(OUT_SIZE) == 7 * 0x4FE00 and o.u32(GRINFO + 0x08) == 7 * 0x4FE00, "cap<=tpcs")
    o.expect(sum(1 for c in o.state["calls"] if c[0] == "GR_C78") == 1, "expected 1 GR_C78 call")

    # No 0x80 rounding; real stock clamp runs inside _nv031651rm; 32-bit wrap matches stock.
    o.reset()
    o.state["tpcs"] = 1
    o.d(GRINFO + 0x18, 0x1801)
    rc = o.call("_nv031651rm", GPU, GR, OUT_SIZE)
    exp_unrounded = (0xFF0 + 0x1801) * 0x20
    o.expect(rc == STATUS_OK and o.u32(OUT_SIZE) == exp_unrounded and o.u32(GRINFO + 0x08) == exp_unrounded, "unrounded")

    o.reset()
    o.state["tpcs"] = 1
    o.d(GRINFO + 0x0C, 0x6000)
    o.d(GRINFO + 0x18, 0x6000)
    rc = o.call("_nv031651rm", GPU, GR, OUT_SIZE)
    exp_clamped = (0x5555 + 0x5554) * 0x20
    o.expect(rc == STATUS_OK and o.u32(OUT_SIZE) == exp_clamped and o.u32(GRINFO + 0x08) == exp_clamped, "clamped attr")

    o.reset()
    o.state["tpcs"] = 0xFFFFFFFF
    rc = o.call("_nv031651rm", GPU, GR, OUT_SIZE)
    wrap_exp = (((0xFFFFFFFF * (0xFF0 + 0x1800)) & 0xFFFFFFFF) << 5) & 0xFFFFFFFF
    o.expect(rc == STATUS_OK and o.u32(OUT_SIZE) == wrap_exp and o.u32(GRINFO + 0x08) == wrap_exp, "32-bit wrap")


def verify_admission_gate(o: GrGlobalBuffersOracle) -> None:
    for has_3d in (0, 1):
        for idx in (*range(12), 0xFFFFFFFF):
            o.reset()
            got = o.call("_nv041187rm", idx, has_3d) & 0xFF
            if idx > 9:
                o.expect(got == 0 and o.state["diags"] == [("log", 0xE0C0D66, 0x1350000), ("assert", 0x135)], f"idx={idx} oob")
            else:
                # Without 3D, stock admits 6..=9 INCLUSIVE (not Rust doc comment `6..9`).
                exp = 1 if (has_3d or 6 <= idx <= 9) else 0
                o.expect(got == exp and o.state["diags"] == [], f"_nv041187rm({idx}, {has_3d}) expected {exp}, got {got}")


def verify_gated_dispatcher(o: GrGlobalBuffersOracle) -> None:
    for null_arg, exp_log, exp_assert, untouched in (
        ("size", 0x12B40000, 0x12B4, OUT_ALIGN), ("align", 0x12B50000, 0x12B5, OUT_SIZE),
    ):
        o.reset()
        o.d(OUT_SIZE, CANARY_U32)
        o.d(OUT_ALIGN, CANARY_U32)
        rc = o.call("_nv032931rm", GPU, GR, 0, 0 if null_arg == "size" else OUT_SIZE, 0 if null_arg == "align" else OUT_ALIGN)
        o.expect(rc == STATUS_INVALID_ARGUMENT and o.u32(untouched) == CANARY_U32, f"NULL {null_arg} guard")
        o.expect(o.state["diags"] == [("log", 0xE3B5D95, exp_log), ("assert", exp_assert)], f"NULL {null_arg} diags")

    for idx in range(11):
        o.reset()
        o.uc.mem_write(GR + 0x160C, b"\x00")
        o.d(OUT_SIZE, CANARY_U32)
        o.d(OUT_ALIGN, CANARY_U32 ^ 0x1111)
        rc = o.call("_nv032931rm", GPU, GR, idx, OUT_SIZE, OUT_ALIGN)
        d20_calls = [c for c in o.state["calls"] if c[0] == "GR_D20"]
        if 6 <= idx <= 9:
            o.expect(rc == STATUS_OK and d20_calls == [("GR_D20", idx, OUT_SIZE, OUT_ALIGN)], f"has_3d=0 idx={idx} admit")
            o.expect((o.u32(OUT_SIZE), o.u32(OUT_ALIGN)) == (0xD20000 + idx * 0x100, 0x1000), f"idx={idx} pair")
            o.expect(o.state["diags"] == [], f"idx={idx} unexpected diags")
        else:
            exp_diags = [("log", 0xE0C0D66, 0x1350000), ("assert", 0x135)] if idx > 9 else []
            o.expect(rc == STATUS_OK and not d20_calls and (o.u32(OUT_SIZE), o.u32(OUT_ALIGN)) == (0, 0), f"idx={idx} deny")
            o.expect(o.state["diags"] == exp_diags, f"idx={idx} diags mismatch")

    for idx in (8, 9):
        o.reset()
        o.d(OUT_SIZE, CANARY_U32)
        o.d(OUT_ALIGN, CANARY_U32 ^ 0x1111)
        rc = o.call("_nv032931rm", GPU, GR, idx, OUT_SIZE, OUT_ALIGN)
        o.expect(rc == STATUS_OK and (o.u32(OUT_SIZE), o.u32(OUT_ALIGN)) == (0xD20000 + idx * 0x100, 0x1000), f"3d idx={idx}")

    for idx, err in ((3, STATUS_INVALID_ARGUMENT), (7, STATUS_GENERIC)):
        o.reset()
        o.state["d20_rc"] = {idx: err}
        o.d(OUT_SIZE, CANARY_U32)
        o.d(OUT_ALIGN, CANARY_U32 ^ 0x1111)
        rc = o.call("_nv032931rm", GPU, GR, idx, OUT_SIZE, OUT_ALIGN)
        o.expect(rc == err and (o.u32(OUT_SIZE), o.u32(OUT_ALIGN)) == (0, 0), f"err idx={idx} rc={rc:#x}")
        o.expect(o.state["diags"] == [], f"err idx={idx} unexpected diags")


def expected_eid_pair(eid: int) -> tuple[int, int] | None:
    if eid in FIXED_ALIGN_HELPERS:
        return (FIXED_ALIGN_HELPERS[eid][1], 0x1000)
    if eid == 0x0A:
        return (0xDC800, 0x200)
    if eid in DD0_MAP:
        idx = DD0_MAP[eid]
        return (0xDD0000 + idx * 0x10, 0x400 + idx * 0x10)
    if eid == 0x10:
        return (0x11580, 0x1000)
    if 0x11 <= eid <= 0x18:
        idx = eid - 0x11
        return (0xD20000 + idx * 0x100, 0x1000 if idx >= 2 else 0x100)
    return None


def verify_engine_ctx_props(o: GrGlobalBuffersOracle) -> None:
    for eid in (*range(0x1C), 0xFFFFFFFF):
        o.reset()
        o.d(OUT_SIZE, CANARY_U32)
        o.d(OUT_ALIGN, CANARY_U32 ^ 0x1111)
        rc = o.call("_nv032909rm", GPU, GR, eid, OUT_SIZE, OUT_ALIGN)
        exp = expected_eid_pair(eid)
        if exp is not None:
            o.expect(rc == STATUS_OK and (o.u32(OUT_SIZE), o.u32(OUT_ALIGN)) == exp, f"eid {eid:#x} mismatch")
        elif 0x01 <= eid <= 0x07:
            o.expect(rc == STATUS_NOT_SUPPORTED and (o.u32(OUT_SIZE), o.u32(OUT_ALIGN)) == (CANARY_U32, CANARY_U32 ^ 0x1111), f"eid {eid:#x} 0x56")
            o.expect(o.state["diags"] == [], f"eid {eid:#x} unexpected diags")
        else:
            o.expect(rc == STATUS_INVALID_ARGUMENT and (o.u32(OUT_SIZE), o.u32(OUT_ALIGN)) == (CANARY_U32, CANARY_U32 ^ 0x1111), f"eid {eid:#x} 0x1f")
            o.expect(o.state["diags"] == [("log", 0xE3B5D95, 0x18311000)], f"eid {eid:#x} invalid log")

    # Without 3D, engine IDs 0x11..=0x16 return (0, 0) without calling GR+d20; 0x17..=0x18 call GR+d20.
    for eid in range(0x11, 0x19):
        o.reset()
        o.uc.mem_write(GR + 0x160C, b"\x00")
        o.d(OUT_SIZE, CANARY_U32)
        o.d(OUT_ALIGN, CANARY_U32)
        rc = o.call("_nv032909rm", GPU, GR, eid, OUT_SIZE, OUT_ALIGN)
        d20_calls = [c for c in o.state["calls"] if c[0] == "GR_D20"]
        if eid in (0x17, 0x18):
            o.expect(rc == STATUS_OK and len(d20_calls) == 1 and (o.u32(OUT_SIZE), o.u32(OUT_ALIGN)) == expected_eid_pair(eid), f"no-3d eid {eid:#x}")
        else:
            o.expect(rc == STATUS_OK and not d20_calls and (o.u32(OUT_SIZE), o.u32(OUT_ALIGN)) == (0, 0), f"no-3d eid {eid:#x}")

    for eid in (0x00, 0x0A, 0x0D, 0x13):
        o.reset()
        o.state["fixed_rc"] = {"_nv032884rm": STATUS_GENERIC}
        o.state["dc8_rc"] = STATUS_GENERIC
        o.state["dd0_rc"] = {6: STATUS_GENERIC}
        o.state["d20_rc"] = {2: STATUS_GENERIC}
        o.d(OUT_SIZE, CANARY_U32)
        o.d(OUT_ALIGN, CANARY_U32 ^ 0x1111)
        rc = o.call("_nv032909rm", GPU, GR, eid, OUT_SIZE, OUT_ALIGN)
        o.expect(rc == STATUS_GENERIC and (o.u32(OUT_SIZE), o.u32(OUT_ALIGN)) == (CANARY_U32, CANARY_U32 ^ 0x1111), f"eid {eid:#x} err")
        o.expect(o.state["diags"] == [], f"eid {eid:#x} err unexpected diags")


def verify_static_ctrl_chain(o: GrGlobalBuffersOracle) -> None:
    o.reset()
    rc = o.call("_nv058191rm", KGR, PARAMS)
    o.expect(rc == STATUS_SENTINEL and o.state["kgr_ctrl_args"] == (KGR, CTRL_CMD_STATIC_KGR_CTX_BUFFERS, PARAMS, PARAMS_BYTES), "_nv058191rm")

    for lock_key in ("lock_a", "lock_b"):
        o.reset()
        o.uc.mem_write(PARAMS, b"\xAA" * PARAMS_BYTES)
        o.state[lock_key] = 0
        rc = o.call("_nv057935rm", KGR, PARAMS)
        o.expect(rc == STATUS_INVALID_LOCK_STATE and bytes(o.uc.mem_read(PARAMS, PARAMS_BYTES)) == b"\xAA" * PARAMS_BYTES, f"{lock_key}=0")
        o.expect(o.state["diags"] == [("log", 0xE3B5D95, 0xE540000), ("assert", 0xE54)] and o.state["calls"] == [], f"{lock_key}=0 diags")

    # Non-virt loop over all 26 IDs: tolerates 0x56 (0x01..=0x07) and 0x1f (d20 idx 3..=6), keeping 0xffffffff.
    o.reset()
    o.uc.mem_write(PARAMS, b"\xAA" * PARAMS_BYTES)
    o.state["d20_rc"] = {i: STATUS_INVALID_ARGUMENT for i in range(3, 7)}
    o.expect(o.call("_nv057935rm", KGR, PARAMS) == STATUS_OK, "_nv057935rm rc")
    for eid in range(0x1A):
        got = (o.u32(PARAMS + eid * 8), o.u32(PARAMS + eid * 8 + 4))
        exp = (UNINIT_U32, UNINIT_U32) if (0x01 <= eid <= 0x07 or 0x14 <= eid <= 0x17) else expected_eid_pair(eid)
        o.expect(got == exp, f"params[{eid:#x}] = {got}, expected {exp}")
    o.expect(all(b == 0 for b in o.uc.mem_read(PARAMS + 0x1A * 8, PARAMS_BYTES - 0x1A * 8)), "tail not cleared")

    # Unexpected error aborts immediately and leaves remaining entries zeroed from _nv052705rm.
    o.reset()
    o.uc.mem_write(PARAMS, b"\xAA" * PARAMS_BYTES)
    o.state["d20_rc"] = {0: STATUS_GENERIC}
    o.expect(o.call("_nv057935rm", KGR, PARAMS) == STATUS_GENERIC, "abort rc")
    for eid in range(0x11):
        got = (o.u32(PARAMS + eid * 8), o.u32(PARAMS + eid * 8 + 4))
        exp = (UNINIT_U32, UNINIT_U32) if 0x01 <= eid <= 0x07 else expected_eid_pair(eid)
        o.expect(got == exp, f"pre-abort params[{eid:#x}] = {got}, expected {exp}")
    o.expect(all(b == 0 for b in o.uc.mem_read(PARAMS + 0x11 * 8, PARAMS_BYTES - 0x11 * 8)), "post-abort not cleared")

    # MIG/virt error path calls _nv041776rm, logs 0xe5e1000, calls _nv046752rm, returns status.
    o.reset()
    o.uc.mem_write(PARAMS, b"\xAA" * PARAMS_BYTES)
    o.q(GPU + 0x1FC8, MGR)
    o.q(SUBDEV + 0xE8, 0x12345678)
    o.state["virt_enabled"], o.state["mig_rc"] = True, STATUS_INVALID_STATE
    o.expect(o.call("_nv057935rm", KGR, PARAMS) == STATUS_INVALID_STATE, "MIG err rc")
    mig_calls = [c for c in o.state["calls"] if c[0] == "_nv041776rm"]
    o.expect(len(mig_calls) == 1 and mig_calls[0][:3] == ("_nv041776rm", GPU, MGR) and mig_calls[0][3] == 0x12345678, "MIG args")
    o.expect(all(b == 0 for b in o.uc.mem_read(PARAMS, PARAMS_BYTES)), "MIG err did not clear params")
    o.expect(o.state["diags"] == [("log", 0xE3B5D95, 0xE5E1000), ("level_assert", 4, STATUS_INVALID_STATE, 0xE5E)], "MIG err diags")


def main() -> int:
    parser = argparse.ArgumentParser(description="Unicorn oracle for uncovered gr_global_buffers.rs symbols.")
    parser.add_argument("--binary", type=Path, help="Override path to stock 580.178.04 nv-kernel.o_binary.")
    args = parser.parse_args()
    binary = args.binary if args.binary is not None else resolve_580_binary()
    verify_580_binary(binary)
    oracle = GrGlobalBuffersOracle(binary)
    for fn in (
        verify_chip_table, verify_maxwell1_clamp, verify_maxwell1_attribute,
        verify_admission_gate, verify_gated_dispatcher, verify_engine_ctx_props, verify_static_ctrl_chain,
    ):
        fn(oracle)
    print(f"PASS: {oracle.checks} checks across {len(ROOTS)} stock 580.178.04 symbols (sha256 {REFERENCE_580_SHA256[:12]}...)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
