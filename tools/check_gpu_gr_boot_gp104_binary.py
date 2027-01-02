#!/usr/bin/env python3
"""Unicorn binary oracle for GP104 GR boot global context buffers and limits.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for:
  - `_nv030622rm`: GPU+420 GP102/GP104 chip limits table (`.rodata+0x4c67b40`,
    ids `0x14..=0x2a`, out-of-range returns `0`).
  - `_nv030768rm`: GPU+878 priv access map size (`0x80000`).
  - `_nv031673rm`: GR+b00 buffer defaults (`grinfo_14 = 0x320`, `grinfo_1c = 0x800`).
  - `_nv031641rm`: GR+ba0 bundle CB default (`grinfo_34 = 0x30`, `0x900`, `0x900`).
  - `_nv031620rm`: GR+10d8 extended buffer defaults (`grinfo_20 = grinfo_24 = 0xba8`,
    `grinfo_28 = 0xba8`, `grinfo_2c = 0xde0`, `grinfo_30 = 0x100`, `grinfo_40 = grinfo_44 = 0x200`).
  - `_nv033010rm`: GR+c90 TPC count before `InitLocked` (`id_14 * id_17`) and
    after `InitLocked` (`grinfo+0x550` when `grinfo+0x530 != 0`).
  - `_nv033724rm`: GR+d80 buffer clamp (`0x3fffff / id_1e`, `(0xffff / id_1e) & ~3`,
    cross-field invariants, `id_1e == 0` diagnostic/assert).
  - `_nv031652rm`: GR+d88 attribute CB size calculation and caching (`grinfo+0x08`,
    `gr_15c0`, `gr_15c1`, `kgr_1a8`, 128-byte round-up).
  - `_nv031653rm`: shared context buffer size dispatcher (bundle CB, pagepool with
    and without `gpu+0x52fc`, attribute CB, priv access maps, invalid indexes,
    and NULL pointer guards).
  - `_nv031654rm`: GR+d20 GP102/GP104/GV100 context buffer size dispatcher (GFXP
    pool/ctrl, FECS event `0x10000`, tail-call to `_nv031653rm`, error and NULL guards).

Fixture-supplied (hooked): `_nv029329rm` (GRinfo lookup), `_nv041838rm` (virtualization
gate), `_nv047869rm` / `_nv046745rm` / `_nv046747rm` (diagnostics), `GR+1210` (GFXP
pool count callback), `GR+1218` (GFXP control block callback), and `GR+c78` (GPC count).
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

STATUS_OK = 0x00
STATUS_INVALID_ARGUMENT = 0x1F
STATUS_GENERIC = 0x59

TEXT, RODATA, DATA, STACK, STOP, OTHER = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000,
)
GPU, GR, GRINFO, KGR = DATA, DATA + 0x6000, DATA + 0x8000, DATA + 0x9000
OUT_A, OUT_B, OUT_C = DATA + 0xA000, DATA + 0xA010, DATA + 0xA020
INDIRECT, GR_C78, GR_1210, GR_1218 = STOP + 0x100, STOP + 0x200, STOP + 0x300, STOP + 0x400

ROOTS = (
    "_nv030622rm",
    "_nv030768rm",
    "_nv031673rm",
    "_nv031641rm",
    "_nv031620rm",
    "_nv033010rm",
    "_nv033724rm",
    "_nv031652rm",
    "_nv031653rm",
    "_nv031654rm",
)
HOOKED = ("_nv029329rm", "_nv041838rm", "_nv047869rm", "_nv046745rm", "_nv046747rm")

# GP104_FAMILY constants from src/nvidia/src/gpu/gr_global_buffers.rs.
GP104_EXPECTED_IDS = {0x14: 6, 0x17: 5, 0x1C: 3, 0x1E: 2, 0x25: 12, 0x2F: 0}
GP104_BUNDLE_CB_BYTES = 0x3000
GP104_PAGEPOOL_BYTES = 0x20000
GP104_ATTRIB_CB_BYTES = 0x627400
GP106_ATTRIB_CB_BYTES = 0x207C00
PRIV_ACCESS_MAP_BYTES = 0x80000
FECS_EVENT_BYTES = 0x10000

# GP106_FAMILY constants from src/nvidia/src/gpu/gr_global_buffers.rs.
GP106_CHIP = {0x14: 2, 0x17: 5, 0x1C: 2, 0x1E: 3, 0x25: 2}
GP106_BUFFERS = {
    0x0C: 0xBA8, 0x14: 0x4B0, 0x18: 0xC00, 0x1C: 0x800,
    0x20: 0xBA8, 0x28: 0x320, 0x2C: 0, 0x40: 0x200,
}


def require(cond: bool, message: str) -> None:
    if not cond:
        raise RuntimeError(message)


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
                        f"relocation value {value:#x} out of int32 range in {name}+{off - start:#x}"
                    )
                struct.pack_into("<i", text, off, value)

        self.cpu = Uc(UC_ARCH_X86, UC_MODE_64)
        for addr, size in (
            (TEXT, (len(text) + 4095) & ~4095),
            (RODATA, (len(rodata) + 4095) & ~4095),
            (DATA, 0x10000),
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
        for addr, label in (
            (GR_C78, "GR_C78"),
            (GR_1210, "GR_1210"),
            (GR_1218, "GR_1218"),
        ):
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(label), begin=addr, end=addr)

    def reset_state(self) -> None:
        self.state = {
            "diagnostics": [],
            "calls": [],
            "chip_override": None,
            "gpc_count": 6,
            "virt_enabled": False,
            "gfxp_count": 4,
            "gfxp_rc": STATUS_OK,
            "gfxp_ctrl_size": 0x4000,
            "gfxp_ctrl_align": 0x1000,
            "gfxp_ctrl_rc": STATUS_OK,
        }
        self.cpu.mem_write(DATA, bytes(0xB000))
        # Wire GPU+420 to stock _nv030622rm by default.
        self.q(GPU + 0x420, TEXT + self.by_name["_nv030622rm"]["st_value"])
        self.d(GPU + 0x4110, PRIV_ACCESS_MAP_BYTES)
        self.q(GPU + 0x2018, KGR)
        self.cpu.mem_write(KGR + 0x1A8, b"\x01")
        # Wire GR object HAL slots to real stock 580.178.04 functions.
        self.q(GR + 0xC78, GR_C78)
        self.q(GR + 0xC90, TEXT + self.by_name["_nv033010rm"]["st_value"])
        self.q(GR + 0xD20, TEXT + self.by_name["_nv031654rm"]["st_value"])
        self.q(GR + 0xD80, TEXT + self.by_name["_nv033724rm"]["st_value"])
        self.q(GR + 0xD88, TEXT + self.by_name["_nv031652rm"]["st_value"])
        self.q(GR + 0x1210, GR_1210)
        self.q(GR + 0x1218, GR_1218)
        self.q(GR + 0x15F8, GRINFO)
        self.d(GR + 0x1600, 0)
        self.cpu.mem_write(GR + 0x15C0, b"\x01\x01")
        # Default GP104 GRinfo words (uncached 0xffffffff sentinel at +0x08).
        self.d(GRINFO + 0x08, 0xFFFFFFFF)
        self.d(GRINFO + 0x0C, 0x4B0)
        self.d(GRINFO + 0x14, 0x320)
        self.d(GRINFO + 0x18, 0xC00)
        self.d(GRINFO + 0x1C, 0x800)
        self.d(GRINFO + 0x20, 0xBA8)
        self.d(GRINFO + 0x28, 0xBA8)
        self.d(GRINFO + 0x2C, 0xDE0)
        self.d(GRINFO + 0x34, 0x30)
        self.d(GRINFO + 0x40, 0x200)
        self.d(GRINFO + 0x58, 0x2000)

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value)
        emu.reg_write(self._rip, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])

    def _make_hook(self, name: str):
        def run(emu, _address, _size, _unused) -> None:
            args = [emu.reg_read(r) for r in self.arg_regs]
            ret = 0
            if name == "_nv029329rm":
                ret = GRINFO
            elif name == "_nv041838rm":
                ret = 1 if self.state["virt_enabled"] else 0
            elif name == "_nv047869rm":
                self.state["diagnostics"].append(("log", args[1] & 0xFFFFFFFF))
            elif name == "_nv046745rm":
                self.state["diagnostics"].append(("assert", args[0] & 0xFFFFFFFF))
            elif name == "_nv046747rm":
                self.state["diagnostics"].append(("status_assert", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "GR_C78":
                self.state["calls"].append("GR_C78")
                ret = self.state["gpc_count"]
            elif name == "GR_1210":
                self.state["calls"].append("GR_1210")
                ret = self.state["gfxp_rc"]
                if ret == STATUS_OK:
                    self.d(args[2], self.state["gfxp_count"])
                    self.d(args[3], 0x1000)
            elif name == "GR_1218":
                self.state["calls"].append("GR_1218")
                ret = self.state["gfxp_ctrl_rc"]
                if ret == STATUS_OK:
                    self.d(args[2], self.state["gfxp_ctrl_size"])
                    self.d(args[3], self.state["gfxp_ctrl_align"])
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
        self.cpu.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=200000)
        require(self.cpu.reg_read(self._rip) == STOP, f"{name} did not return")
        return self.cpu.reg_read(self._rax) & 0xFFFFFFFF

    def d(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def q(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<Q", val))

    def u32(self, addr: int) -> int:
        return struct.unpack("<I", self.cpu.mem_read(addr, 4))[0]


def install_chip_override_hook(h: OracleHarness) -> int:
    from unicorn import UC_HOOK_CODE

    def chip_hook(emu, _address, _size, _unused) -> None:
        if h.state["chip_override"] is None:
            return
        idx = emu.reg_read(h.arg_regs[1]) & 0xFFFFFFFF
        h._leave(emu, h.state["chip_override"].get(idx, 0))

    entry = TEXT + h.by_name["_nv030622rm"]["st_value"]
    return h.cpu.hook_add(UC_HOOK_CODE, chip_hook, begin=entry, end=entry)


def run_checks(h: OracleHarness) -> int:
    passed = 0
    hook_handle = install_chip_override_hook(h)

    def check(label: str, cond: bool, detail: str = "") -> None:
        nonlocal passed
        if not cond:
            raise RuntimeError(f"FAIL [{label}]: {detail}")
        passed += 1

    try:
        return _run_check_suite(h, check, lambda: passed)
    finally:
        h.cpu.hook_del(hook_handle)


def _run_check_suite(h: OracleHarness, check, get_passed) -> int:
    # 1. _nv030622rm (GP102/GP104 chip limits table)
    h.reset_state()
    for id_code, expected in GP104_EXPECTED_IDS.items():
        got = h.call("_nv030622rm", GPU, id_code)
        check(f"chip_id_{id_code:#x}", got == expected, f"got={got} expected={expected}")
    check("chip_id_upper_inclusive_0x2a", h.call("_nv030622rm", GPU, 0x2A) == 8)
    for oob in (0x00, 0x13, 0x2B, 0xFF):
        got = h.call("_nv030622rm", GPU, oob)
        check(f"chip_id_oob_{oob:#x}", got == 0, f"got={got}")

    # 2. _nv030768rm (priv access map bytes)
    h.reset_state()
    check("priv_access_map_bytes", h.call("_nv030768rm", GPU) == PRIV_ACCESS_MAP_BYTES)

    # 3. _nv031673rm (GR+b00 defaults + NULL guards)
    h.reset_state()
    h.d(OUT_A, 0xDEAD)
    h.d(OUT_B, 0xBEEF)
    rc = h.call("_nv031673rm", GPU, GR, OUT_A, OUT_B)
    check("gr_b00_both", rc == STATUS_OK and h.u32(OUT_A) == 0x320 and h.u32(OUT_B) == 0x800)
    h.d(OUT_A, 0x1111)
    h.d(OUT_B, 0x3333)
    rc = h.call("_nv031673rm", GPU, GR, 0, OUT_B)
    check("gr_b00_null_first", rc == STATUS_OK and h.u32(OUT_A) == 0x1111 and h.u32(OUT_B) == 0x800)
    h.d(OUT_B, 0x2222)
    rc = h.call("_nv031673rm", GPU, GR, OUT_A, 0)
    check("gr_b00_null_second", rc == STATUS_OK and h.u32(OUT_A) == 0x320 and h.u32(OUT_B) == 0x2222)

    # 4. _nv031641rm (GR+ba0 defaults + NULL guards)
    h.reset_state()
    rc = h.call("_nv031641rm", GPU, GR, OUT_A, OUT_B, OUT_C)
    check(
        "gr_ba0_all",
        rc == STATUS_OK and h.u32(OUT_A) == 0x30 and h.u32(OUT_B) == 0x900 and h.u32(OUT_C) == 0x900,
    )
    rc = h.call("_nv031641rm", GPU, GR, 0, 0, 0)
    check("gr_ba0_all_null", rc == STATUS_OK)

    # 5. _nv031620rm (GR+10d8 extended defaults)
    h.reset_state()
    h.cpu.mem_write(GRINFO, bytes(0x60))
    rc = h.call("_nv031620rm", GPU, GR)
    check(
        "gr_10d8_defaults",
        rc == STATUS_OK
        and h.u32(GRINFO + 0x20) == 0xBA8
        and h.u32(GRINFO + 0x24) == 0xBA8
        and h.u32(GRINFO + 0x28) == 0xBA8
        and h.u32(GRINFO + 0x2C) == 0xDE0
        and h.u32(GRINFO + 0x30) == 0x100
        and h.u32(GRINFO + 0x40) == 0x200
        and h.u32(GRINFO + 0x44) == 0x200,
    )

    # 6. _nv033010rm (TPC count before/after InitLocked & virtualization gate)
    h.reset_state()
    check("tpc_before_init_gp104", h.call("_nv033010rm", GPU, GR) == 30)
    h.cpu.mem_write(GRINFO + 0x530, b"\x01")
    h.d(GRINFO + 0x550, 20)
    check("tpc_after_init_measured", h.call("_nv033010rm", GPU, GR) == 20)
    h.reset_state()
    h.q(GPU + 0x1FC8, DATA + 0x2000)
    h.state["virt_enabled"] = True
    check("tpc_virt_returns_zero", h.call("_nv033010rm", GPU, GR) == 0)

    # 7. _nv033724rm (buffer clamp & id_1e == 0 assert)
    h.reset_state()
    # Unclamped GP104 defaults remain unchanged.
    h.call("_nv033724rm", GPU, GR)
    check(
        "clamp_gp104_passthrough",
        h.u32(GRINFO + 0x0C) == 0x4B0
        and h.u32(GRINFO + 0x14) == 0x320
        and h.u32(GRINFO + 0x18) == 0xC00
        and h.u32(GRINFO + 0x1C) == 0x800
        and h.u32(GRINFO + 0x20) == 0xBA8
        and h.u32(GRINFO + 0x28) == 0xBA8
        and not h.state["diagnostics"],
    )

    # Overflowing limits get clamped, beta_default > beta_max clamped, alpha_max aligned down by 4.
    h.reset_state()
    h.state["chip_override"] = {0x1E: 3}
    lim_beta = 0x3FFFFF // 3
    lim_alpha = (0xFFFF // 3) & ~3
    h.d(GRINFO + 0x0C, lim_beta + 10)
    h.d(GRINFO + 0x14, lim_beta + 20)
    h.d(GRINFO + 0x20, lim_beta + 30)
    h.d(GRINFO + 0x28, lim_beta + 40)
    h.d(GRINFO + 0x18, lim_alpha + 7)
    h.d(GRINFO + 0x1C, lim_alpha + 9)
    h.call("_nv033724rm", GPU, GR)
    check(
        "clamp_overflow_all",
        h.u32(GRINFO + 0x0C) == lim_beta
        and h.u32(GRINFO + 0x14) == lim_beta
        and h.u32(GRINFO + 0x20) == lim_beta
        and h.u32(GRINFO + 0x28) == lim_beta
        and h.u32(GRINFO + 0x18) == lim_alpha
        and h.u32(GRINFO + 0x1C) == lim_alpha,
    )

    # Cross-clamps below the chip limits: +0x14>+0x0c, +0x28>+0x20, +0x1c>+0x18, and +0x14>+0x28.
    for label, setup, target_off, expected in (
        ("14_to_0c", {0x0C: 0x400, 0x14: 0x600, 0x20: 0x800, 0x28: 0x800}, 0x14, 0x400),
        ("28_to_20", {0x0C: 0x400, 0x14: 0x300, 0x20: 0x500, 0x28: 0x700}, 0x28, 0x500),
        ("1c_to_18", {0x18: 0x600, 0x1C: 0x900}, 0x1C, 0x600),
        ("14_to_28", {0x0C: 0x1000, 0x14: 0x900, 0x20: 0x800, 0x28: 0x500}, 0x14, 0x500),
    ):
        h.reset_state()
        for off, val in setup.items():
            h.d(GRINFO + off, val)
        h.call("_nv033724rm", GPU, GR)
        check(f"clamp_cross_{label}", h.u32(GRINFO + target_off) == expected)

    # Zero id_1e triggers diagnostic and assertion 0x194 without touching GRinfo.
    h.reset_state()
    clamp_offsets = (0x0C, 0x14, 0x18, 0x1C, 0x20, 0x28)
    before = {off: h.u32(GRINFO + off) for off in clamp_offsets}
    h.state["chip_override"] = {0x1E: 0}
    h.call("_nv033724rm", GPU, GR)
    after = {off: h.u32(GRINFO + off) for off in clamp_offsets}
    check(
        "clamp_zero_id_1e_assert",
        ("assert", 0x194) in h.state["diagnostics"] and before == after,
    )

    # 8. _nv031652rm (GP104 & GP106 attribute CB size + caching + flag combinations)
    h.reset_state()
    rc = h.call("_nv031652rm", GPU, GR, OUT_A)
    check(
        "attrib_gp104_exact",
        rc == STATUS_OK
        and h.u32(OUT_A) == GP104_ATTRIB_CB_BYTES
        and h.u32(GRINFO + 0x08) == GP104_ATTRIB_CB_BYTES,
        f"got={h.u32(OUT_A):#x} expected={GP104_ATTRIB_CB_BYTES:#x}",
    )

    # Cached value short-circuits recomputation (does not call GR_C78 again).
    h.state["calls"].clear()
    h.d(GRINFO + 0x18, 0x100)
    h.d(OUT_A, 0xDEAD)
    rc = h.call("_nv031652rm", GPU, GR, OUT_A)
    check(
        "attrib_cache_hit",
        rc == STATUS_OK and h.u32(OUT_A) == GP104_ATTRIB_CB_BYTES and not h.state["calls"],
    )

    # GP106_FAMILY exact match: gr_15c0=true, gr_15c1=false, kgr_1a8=false -> 0x207c00.
    h.reset_state()
    h.state["chip_override"] = GP106_CHIP
    h.state["gpc_count"] = 2
    for off, val in GP106_BUFFERS.items():
        h.d(GRINFO + off, val)
    h.cpu.mem_write(GR + 0x15C0, b"\x01\x00")
    h.cpu.mem_write(KGR + 0x1A8, b"\x00")
    rc = h.call("_nv031652rm", GPU, GR, OUT_A)
    check(
        "attrib_gp106_exact",
        rc == STATUS_OK and h.u32(OUT_A) == GP106_ATTRIB_CB_BYTES,
        f"got={h.u32(OUT_A):#x} expected={GP106_ATTRIB_CB_BYTES:#x}",
    )

    # gr_15c0=false uses tpcs (30) instead of PES capacity (36) for beta units.
    h.reset_state()
    h.cpu.mem_write(GR + 0x15C0, b"\x00\x01")
    expected_no_15c0 = (((30 * 0xBA8 + 30 * 0xC00) * 0x20 + 0x10000) + 0x7F) & ~0x7F
    rc = h.call("_nv031652rm", GPU, GR, OUT_A)
    check(
        "attrib_no_15c0",
        rc == STATUS_OK and h.u32(OUT_A) == expected_no_15c0,
        f"got={h.u32(OUT_A):#x} expected={expected_no_15c0:#x}",
    )

    # kgr_1a8=false omits the +0x10000 term.
    h.reset_state()
    h.cpu.mem_write(KGR + 0x1A8, b"\x00")
    rc = h.call("_nv031652rm", GPU, GR, OUT_A)
    check("attrib_no_kgr_1a8", rc == STATUS_OK and h.u32(OUT_A) == GP104_ATTRIB_CB_BYTES - 0x10000)

    # 9. _nv031653rm (direct dispatcher checks & NULL guards)
    h.reset_state()
    rc = h.call("_nv031653rm", GPU, GR, 0, OUT_A, OUT_B)
    check("disp53_bundle_cb", rc == STATUS_OK and h.u32(OUT_A) == GP104_BUNDLE_CB_BYTES and h.u32(OUT_B) == 0x100)

    h.reset_state()
    rc = h.call("_nv031653rm", GPU, GR, 1, OUT_A, OUT_B)
    check("disp53_pagepool_default", rc == STATUS_OK and h.u32(OUT_A) == GP104_PAGEPOOL_BYTES and h.u32(OUT_B) == 0x100)

    h.reset_state()
    h.cpu.mem_write(GPU + 0x52FC, b"\x01")
    rc = h.call("_nv031653rm", GPU, GR, 1, OUT_A, OUT_B)
    check("disp53_pagepool_52fc", rc == STATUS_OK and h.u32(OUT_A) == 0x1000 and h.u32(OUT_B) == 0x100)

    h.reset_state()
    rc = h.call("_nv031653rm", GPU, GR, 2, OUT_A, OUT_B)
    check("disp53_attrib_cb", rc == STATUS_OK and h.u32(OUT_A) == GP104_ATTRIB_CB_BYTES and h.u32(OUT_B) == 0x1000)

    for idx in (7, 8):
        h.reset_state()
        rc = h.call("_nv031653rm", GPU, GR, idx, OUT_A, OUT_B)
        check(
            f"disp53_priv_map_{idx}",
            rc == STATUS_OK and h.u32(OUT_A) == PRIV_ACCESS_MAP_BYTES and h.u32(OUT_B) == 0x1000,
        )

    for bad_idx in (3, 4, 5, 6, 9):
        h.reset_state()
        rc = h.call("_nv031653rm", GPU, GR, bad_idx, OUT_A, OUT_B)
        check(
            f"disp53_invalid_idx_{bad_idx}",
            rc == STATUS_INVALID_ARGUMENT and h.u32(OUT_A) == 0 and h.u32(OUT_B) == 0,
        )

    h.reset_state()
    rc = h.call("_nv031653rm", GPU, GR, 0, 0, OUT_B)
    check("disp53_null_size_ptr", rc == STATUS_INVALID_ARGUMENT and ("assert", 0x1CD6) in h.state["diagnostics"])
    h.reset_state()
    rc = h.call("_nv031653rm", GPU, GR, 0, OUT_A, 0)
    check("disp53_null_align_ptr", rc == STATUS_INVALID_ARGUMENT and ("assert", 0x1CD7) in h.state["diagnostics"])

    # 10. _nv031654rm (GP102/GP104/GV100 dispatcher: GFXP, FECS event, tail-call to _nv031653rm)
    h.reset_state()
    rc = h.call("_nv031654rm", GPU, GR, 4, OUT_A, OUT_B)
    check(
        "disp54_gfxp_pool_ok",
        rc == STATUS_OK and h.u32(OUT_A) == 0x2000 * 4 and h.u32(OUT_B) == 0x1000 and "GR_1210" in h.state["calls"],
    )

    h.reset_state()
    h.state["gfxp_rc"] = STATUS_GENERIC
    rc = h.call("_nv031654rm", GPU, GR, 4, OUT_A, OUT_B)
    check(
        "disp54_gfxp_pool_err",
        rc == STATUS_GENERIC and ("status_assert", STATUS_GENERIC, 0xA0D) in h.state["diagnostics"],
    )

    h.reset_state()
    rc = h.call("_nv031654rm", GPU, GR, 5, OUT_A, OUT_B)
    check(
        "disp54_gfxp_ctrl_ok",
        rc == STATUS_OK and h.u32(OUT_A) == 0x4000 and h.u32(OUT_B) == 0x1000 and "GR_1218" in h.state["calls"],
    )

    h.reset_state()
    h.state["gfxp_ctrl_rc"] = STATUS_INVALID_ARGUMENT
    rc = h.call("_nv031654rm", GPU, GR, 5, OUT_A, OUT_B)
    check("disp54_gfxp_ctrl_err", rc == STATUS_INVALID_ARGUMENT)

    h.reset_state()
    rc = h.call("_nv031654rm", GPU, GR, 6, OUT_A, OUT_B)
    check("disp54_fecs_event", rc == STATUS_OK and h.u32(OUT_A) == FECS_EVENT_BYTES and h.u32(OUT_B) == 0x1000)

    # Tail-call delegation to _nv031653rm for indexes 0, 1, 2, 3, 7, 8, 9.
    for idx, exp_sz, exp_al, exp_rc in (
        (0, GP104_BUNDLE_CB_BYTES, 0x100, STATUS_OK),
        (1, GP104_PAGEPOOL_BYTES, 0x100, STATUS_OK),
        (2, GP104_ATTRIB_CB_BYTES, 0x1000, STATUS_OK),
        (3, 0, 0, STATUS_INVALID_ARGUMENT),
        (7, PRIV_ACCESS_MAP_BYTES, 0x1000, STATUS_OK),
        (8, PRIV_ACCESS_MAP_BYTES, 0x1000, STATUS_OK),
        (9, 0, 0, STATUS_INVALID_ARGUMENT),
    ):
        h.reset_state()
        rc = h.call("_nv031654rm", GPU, GR, idx, OUT_A, OUT_B)
        check(
            f"disp54_delegate_{idx}",
            rc == exp_rc and h.u32(OUT_A) == exp_sz and h.u32(OUT_B) == exp_al,
            f"rc={rc:#x} sz={h.u32(OUT_A):#x} al={h.u32(OUT_B):#x}",
        )

    h.reset_state()
    rc = h.call("_nv031654rm", GPU, GR, 0, 0, OUT_B)
    check("disp54_null_size_ptr", rc == STATUS_INVALID_ARGUMENT and ("assert", 0xA03) in h.state["diagnostics"])
    h.reset_state()
    rc = h.call("_nv031654rm", GPU, GR, 0, OUT_A, 0)
    check("disp54_null_align_ptr", rc == STATUS_INVALID_ARGUMENT and ("assert", 0xA04) in h.state["diagnostics"])

    return get_passed()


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
    print(f"OK: {passed} GP104 GR boot Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
