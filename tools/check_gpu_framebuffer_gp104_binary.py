#!/usr/bin/env python3
"""Unicorn binary oracle for GP104 physical framebuffer topology.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for:
  - `_nv030402rm`: active FBIO mask reader (`0x2243c` max_fbios,
    `OBJFUSE+0x118` fuse `0xff000033` / `0xc14`, cached in `[gpu+0xe18]`,
    early-out when `[gpu+0x916] != 0` or `[gpu+0xe18] != 0`).
  - `_nv044748rm`: active FBP mask reader (`0x22438 & 0x1f` max_fbps and
    `OBJFUSE+0x118` fuse `0xff000035` / `0xd38`, plus `[gpu+0x4de4] != 0`
    branch reading `0x120074 & 0x1f` and asserting `max_fbps >= fbp_count`).
  - `_nv044800rm` / `_nv044799rm`: bus-width calculation (half-width
    32-bit channel path via `[fb+0x7c8]`/`[fb+0x7d8]`, full-width tail-call
    to `_nv044799rm` with `ram_type` 14/15 HBM `<< 7` vs `<< 5`).
  - `_nv044942rm`: L2 cache size calculation in 32-bit registers from
    `[unit+0x50]` offset `0x58c` (`0x14058c` on unit 0) and `[fb+0xb10]`
    (`ltc_count`), with `[fb+0x437c] == 7` halving.
  - `_nv041632rm` / `_nv044827rm`: static framebuffer configuration copy
    (flags, `[fb+0x9b0]` u32 zero-extended to u64, `1 << [fb+0xed8](fb)` via `_nv044827rm`,
    `ram_type`, `ltc_count`, and `[fb+0xb28](gpu, fb, 0xffffffff)`).

Note: `_nv041602rm` is the higher-level 2,538-byte framebuffer info
dispatcher; this oracle executes the underlying geometry helpers directly.
Unlike `src/nvidia/src/gpu/gp104_framebuffer.rs`, which wraps BAR0 reads in
`CheckedRegisterIo` (`read32_checked`) to reject `0xbad0_xxxx`/`0xffff_ffff`
PRI-fault words with `INVALID_STATE`, stock `_nv030402rm` returns the fuse
error status while `_nv044748rm` and `_nv044942rm` emit diagnostic asserts
(`0x302`, `0xc79`) and return `0`.

Fixture-supplied (hooked): diagnostics (`_nv047869rm`, `_nv046745rm`,
`_nv046747rm`), `_nv053907rm` (BAR0 32-bit read), `_nv045274rm` (lazy FB
init), `_nv045002rm` (LTC unit lookup), `OBJFUSE+0x118`, `[fb+0x748]`,
`[fb+0x7c8]`, `[fb+0x7d8]`, `[fb+0x9b0]`, `[fb+0xb10]`, `[fb+0xb28]`,
`[fb+0xed8]`, and `[unit+0x50]->vtable+0x28` (unit register read).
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

REG_MAX_FBPS = 0x22438
REG_MAX_FBIOS = 0x2243C
REG_FBP_COUNT = 0x120074
REG_LTC_CACHE_OFF = 0x58C

FUSE_ID_DISABLED_FBIOS = 0xFF000033
FUSE_ID_DISABLED_FBPS = 0xFF000035

STATUS_OK = 0x00
STATUS_INVALID_ARGUMENT = 0x1F
STATUS_INVALID_STATE = 0x40
STATUS_NOT_SUPPORTED = 0x56

TEXT, RODATA, DATA, STACK, STOP, OTHER = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000,
)
GPU, OBJFUSE, FB, UNIT, UNIT_REG, UNIT_VTABLE = (
    DATA, DATA + 0x9000, DATA + 0xA000, DATA + 0x13000, DATA + 0x13100, DATA + 0x13200,
)
OUT_CFG, OUT_U32 = DATA + 0x14000, DATA + 0x14100

INDIRECT = STOP + 0x100
FUSE_118 = STOP + 0x200
FB_748 = STOP + 0x220
FB_7C8 = STOP + 0x240
FB_7D8 = STOP + 0x260
FB_9B0 = STOP + 0x280
FB_B10 = STOP + 0x2A0
FB_B28 = STOP + 0x2C0
FB_ED8 = STOP + 0x2E0
UNIT_READ32 = STOP + 0x300

ROOTS = (
    "_nv030402rm",
    "_nv044748rm",
    "_nv044800rm",
    "_nv044799rm",
    "_nv044942rm",
    "_nv041632rm",
    "_nv044827rm",
)
HOOKED = (
    "_nv047869rm",
    "_nv046745rm",
    "_nv046747rm",
    "_nv053907rm",
    "_nv045274rm",
    "_nv045002rm",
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
            (DATA, 0x20000),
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
            (FUSE_118, "FUSE_118"),
            (FB_748, "FB_748"),
            (FB_7C8, "FB_7C8"),
            (FB_7D8, "FB_7D8"),
            (FB_9B0, "FB_9B0"),
            (FB_B10, "FB_B10"),
            (FB_B28, "FB_B28"),
            (FB_ED8, "FB_ED8"),
            (UNIT_READ32, "UNIT_READ32"),
        ):
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(label), begin=addr, end=addr)

    def reset_state(self) -> None:
        self.state = {
            "bar0": {},
            "bar0_reads": [],
            "fuses": {},
            "fuse_calls": [],
            "fuse_err": None,
            "unit_reads": [],
            "unit_regs": {REG_LTC_CACHE_OFF: 0x0002_0080},
            "unit_lookup_err": STATUS_OK,
            "diagnostics": [],
            "calls": [],
            "active_fbios": 4,
            "has_half_fbio": False,
            "half_channels": 0,
            "half_err": STATUS_OK,
            "fb_9b0_val": 0x2000_0000,
            "fb_b10_ltc_count": 8,
            "fb_b28_lts_count": 16,
            "fb_b28_arg": None,
            "fb_ed8_shift": 3,
        }
        self.cpu.mem_write(DATA, bytes(0x15000))
        self.q(GPU + 0x1E78, OBJFUSE)
        self.q(GPU + 0x1EC0, FB)
        self.q(OBJFUSE + 0x118, FUSE_118)
        self.q(FB + 0x748, FB_748)
        self.q(FB + 0x7C8, FB_7C8)
        self.q(FB + 0x7D8, FB_7D8)
        self.q(FB + 0x9B0, FB_9B0)
        self.q(FB + 0xB10, FB_B10)
        self.q(FB + 0xB28, FB_B28)
        self.q(FB + 0xED8, FB_ED8)
        self.d(FB + 0x1348, 2)
        self.d(FB + 0x4384, 8)
        self.cpu.mem_write(FB + 0x8CB7, b"\x01")
        self.q(UNIT + 0x50, UNIT_REG)
        self.q(UNIT_REG, UNIT_VTABLE)
        self.q(UNIT_VTABLE + 0x28, UNIT_READ32)

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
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
            elif name == "_nv053907rm":
                offset = args[3] & 0xFFFFFFFF
                self.state["bar0_reads"].append(offset)
                ret = self.state["bar0"].get(offset, 0) & 0xFFFFFFFF
            elif name == "_nv045274rm":
                self.state["calls"].append("_nv045274rm")
                self.cpu.mem_write(FB + 0x8CB7, b"\x01")
            elif name == "_nv045002rm":
                self.state["calls"].append("_nv045002rm")
                ret = self.state["unit_lookup_err"]
                if ret == STATUS_OK:
                    self.q(args[3], UNIT)
            elif name == "FUSE_118":
                fuse_id = args[2] & 0xFFFFFFFF
                self.state["fuse_calls"].append(fuse_id)
                if self.state["fuse_err"] is not None:
                    ret = self.state["fuse_err"]
                else:
                    self.d(args[3], self.state["fuses"].get(fuse_id, 0))
                    ret = STATUS_OK
            elif name == "FB_748":
                self.state["calls"].append("FB_748")
                self.d(args[2], self.state["active_fbios"])
                ret = STATUS_OK
            elif name == "FB_7C8":
                self.state["calls"].append("FB_7C8")
                ret = 1 if self.state["has_half_fbio"] else 0
            elif name == "FB_7D8":
                self.state["calls"].append("FB_7D8")
                ret = self.state["half_err"]
                if ret == STATUS_OK:
                    self.d(args[2], self.state["half_channels"])
            elif name == "FB_9B0":
                ret = self.state["fb_9b0_val"] & 0xFFFFFFFF
            elif name == "FB_B10":
                ret = self.state["fb_b10_ltc_count"] & 0xFFFFFFFF
            elif name == "FB_B28":
                self.state["fb_b28_arg"] = args[2] & 0xFFFFFFFF
                ret = self.state["fb_b28_lts_count"] & 0xFFFFFFFF
            elif name == "FB_ED8":
                ret = self.state["fb_ed8_shift"] & 0xFFFFFFFF
            elif name == "UNIT_READ32":
                reg = args[1] & 0xFFFFFFFF
                self.state["unit_reads"].append(reg)
                ret = self.state["unit_regs"].get(reg, 0) & 0xFFFFFFFF
            else:
                raise RuntimeError(f"unexpected hook: {name}")
            self._leave(emu, ret)

        return run

    def call(self, name: str, *arguments: int) -> int:
        for i, reg in enumerate(self.arg_regs):
            self.cpu.reg_write(reg, arguments[i] if i < len(arguments) else 0)
        rsp = STACK + 0xFFC8
        self.cpu.reg_write(self._rsp, rsp)
        self.cpu.reg_write(self._rbp, STACK + 0x8000)
        self.cpu.mem_write(rsp, struct.pack("<Q", STOP))
        self.cpu.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=400000)
        if self.cpu.reg_read(self._rip) != STOP:
            raise RuntimeError(f"{name} did not return to STOP")
        return self.cpu.reg_read(self._rax) & 0xFFFFFFFF

    def d(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def q(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))

    def u8(self, addr: int) -> int:
        return self.cpu.mem_read(addr, 1)[0]

    def u32(self, addr: int) -> int:
        return struct.unpack("<I", self.cpu.mem_read(addr, 4))[0]

    def u64(self, addr: int) -> int:
        return struct.unpack("<Q", self.cpu.mem_read(addr, 8))[0]


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def check(label: str, cond: bool, detail: str = "") -> None:
        nonlocal passed
        if not cond:
            raise RuntimeError(f"FAIL [{label}]: {detail}")
        passed += 1

    # 1. _nv030402rm: active FBIO mask from 0x2243c and fuse 0xff000033 (0xc14)
    for label, max_fbios, disabled, expected in (
        ("p4_full", 4, 0, 0xF),
        ("disabled_some", 4, 0b1_0101, 0b1010),
        ("all_disabled", 4, 0xFFFF, 0),
        ("zero_max", 0, 0, 0),
        ("zero_max_with_disabled", 0, 0x1234, 0),
        ("max_31", 31, 0b10, 0x7FFFFFFD),
        ("max_32", 32, 0xFFFE, 0xFFFF0001),
        ("max_64", 64, 0x00FF, 0xFFFFFF00),
        ("max_65", 65, 0x000F, 0xFFFFFFF0),
    ):
        h.reset_state()
        h.state["bar0"][REG_MAX_FBIOS] = max_fbios
        h.state["fuses"][FUSE_ID_DISABLED_FBIOS] = disabled
        rc = h.call("_nv030402rm", GPU)
        got = h.u64(GPU + 0xE18)
        check(
            f"fbio_mask_{label}",
            rc == (expected & 0xFFFFFFFF)
            and got == expected
            and h.state["bar0_reads"] == [REG_MAX_FBIOS]
            and h.state["fuse_calls"] == [FUSE_ID_DISABLED_FBIOS],
            f"rc={rc:#x} got={got:#x} expected={expected:#x}",
        )

    h.reset_state()
    h.cpu.mem_write(GPU + 0x916, b"\x01")
    rc = h.call("_nv030402rm", GPU)
    check("fbio_mask_bypass_flag_916", rc == 0 and not h.state["bar0_reads"] and not h.state["fuse_calls"])

    h.reset_state()
    h.q(GPU + 0xE18, 0x5)
    rc = h.call("_nv030402rm", GPU)
    check("fbio_mask_cached_skips_read", rc == 0x5 and h.u64(GPU + 0xE18) == 0x5 and not h.state["bar0_reads"])

    h.reset_state()
    h.state["bar0"][REG_MAX_FBIOS] = 4
    h.state["fuse_err"] = STATUS_NOT_SUPPORTED
    rc = h.call("_nv030402rm", GPU)
    check(
        "fbio_mask_fuse_error",
        rc == STATUS_NOT_SUPPORTED
        and h.u64(GPU + 0xE18) == 0
        and ("assert_status", STATUS_NOT_SUPPORTED, 0x180) in h.state["diagnostics"],
        f"rc={rc:#x} diag={h.state['diagnostics']}",
    )

    # 2. _nv044748rm: active FBP mask from 0x22438 & 0x1f and fuse 0xff000035 (0xd38)
    for label, max_fbps, disabled, expected in (
        ("p4_full", 4, 0, 0xF),
        ("disabled_one", 4, 0b0100, 0b1011),
        ("disabled_all", 4, 0xFFFF, 0),
        ("zero_max", 0, 0, 0),
        ("max_31", 31, 0b10, 0x7FFFFFFD),
        ("max_32_wraps_5bit", 32, 0, 0),
        ("max_36_wraps_to_4", 36, 0b0010, 0b1101),
    ):
        h.reset_state()
        h.state["bar0"][REG_MAX_FBPS] = max_fbps
        h.state["fuses"][FUSE_ID_DISABLED_FBPS] = disabled
        got = h.call("_nv044748rm", GPU)
        check(
            f"fbp_mask_{label}",
            got == expected
            and h.state["bar0_reads"] == [REG_MAX_FBPS]
            and h.state["fuse_calls"] == [FUSE_ID_DISABLED_FBPS],
            f"got={got:#x} expected={expected:#x}",
        )

    h.reset_state()
    h.state["bar0"][REG_MAX_FBPS] = 4
    h.state["fuse_err"] = STATUS_INVALID_STATE
    got = h.call("_nv044748rm", GPU)
    check(
        "fbp_mask_fuse_error",
        got == 0 and ("assert", 0x302) in h.state["diagnostics"],
        f"got={got:#x} diag={h.state['diagnostics']}",
    )

    # Branch with [gpu+0x4de4] != 0 reads 0x120074 & 0x1f and checks max_fbps >= fbp_count
    h.reset_state()
    h.cpu.mem_write(GPU + 0x4DE4, b"\x01")
    h.state["bar0"][REG_FBP_COUNT] = 4
    h.state["bar0"][REG_MAX_FBPS] = 4
    got = h.call("_nv044748rm", GPU)
    check(
        "fbp_mask_alt_branch_ok",
        got == 0xF
        and h.state["bar0_reads"] == [REG_FBP_COUNT, REG_MAX_FBPS]
        and not h.state["diagnostics"],
    )

    h.reset_state()
    h.cpu.mem_write(GPU + 0x4DE4, b"\x01")
    h.state["bar0"][REG_FBP_COUNT] = 5
    h.state["bar0"][REG_MAX_FBPS] = 4
    got = h.call("_nv044748rm", GPU)
    check("fbp_mask_alt_branch_assert_2f3", got == 0x1F and ("assert", 0x2F3) in h.state["diagnostics"])

    # 3. _nv044800rm -> _nv044799rm: bus width (full-width and half-width paths)
    for label, active, ram_type, expected_bits in (
        ("gddr5_p4", 4, 8, 256),
        ("ram_type_0", 4, 0, 256),
        ("ram_type_13", 4, 13, 256),
        ("hbm_14", 4, 14, 1024),
        ("hbm2_15", 4, 15, 1024),
        ("ram_type_16", 4, 16, 256),
        ("zero_active", 0, 8, 0),
    ):
        h.reset_state()
        h.d(OUT_U32, 0xDEADBEEF)
        h.state["active_fbios"] = active
        h.d(FB + 0x4384, ram_type)
        rc = h.call("_nv044800rm", GPU, FB, OUT_U32)
        check(
            f"bus_width_full_{label}",
            rc == STATUS_OK
            and h.u32(OUT_U32) == expected_bits
            and h.state["calls"] == ["FB_7C8", "FB_748"],
            f"rc={rc:#x} bits={h.u32(OUT_U32)} expected={expected_bits}",
        )

    h.reset_state()
    h.cpu.mem_write(FB + 0x8CB7, b"\x00")
    h.state["active_fbios"] = 4
    h.d(FB + 0x4384, 8)
    rc = h.call("_nv044799rm", GPU, FB, OUT_U32)
    check(
        "bus_width_lazy_init_triggered",
        rc == STATUS_OK and h.u32(OUT_U32) == 256 and "_nv045274rm" in h.state["calls"],
    )

    h.reset_state()
    h.state["has_half_fbio"] = True
    h.state["half_channels"] = 2 * 3 - 2  # 3 active, 2 half-width -> 4 channels -> 128 bits
    h.d(FB + 0x4384, 15)  # half-width overrides HBM multiplier
    rc = h.call("_nv044800rm", GPU, FB, OUT_U32)
    check(
        "bus_width_half_width_overrides_hbm",
        rc == STATUS_OK
        and h.u32(OUT_U32) == 128
        and h.state["calls"] == ["FB_7C8", "FB_7D8"],
    )

    h.reset_state()
    h.state["has_half_fbio"] = True
    h.state["half_channels"] = 0
    rc = h.call("_nv044800rm", GPU, FB, OUT_U32)
    check(
        "bus_width_half_zero_asserts",
        rc == STATUS_OK and h.u32(OUT_U32) == 0 and ("assert", 0x443) in h.state["diagnostics"],
    )

    h.reset_state()
    h.d(OUT_U32, 0xCAFEBABE)
    h.state["has_half_fbio"] = True
    h.state["half_err"] = STATUS_INVALID_STATE
    rc = h.call("_nv044800rm", GPU, FB, OUT_U32)
    check(
        "bus_width_half_error_propagates",
        rc == STATUS_INVALID_STATE and h.u32(OUT_U32) == 0xCAFEBABE,
    )

    h.reset_state()
    rc_full_null = h.call("_nv044800rm", GPU, FB, 0)
    h.reset_state()
    h.state["has_half_fbio"] = True
    rc_half_null = h.call("_nv044800rm", GPU, FB, 0)
    check(
        "bus_width_null_out_rejected",
        rc_full_null == STATUS_INVALID_ARGUMENT and rc_half_null == STATUS_INVALID_ARGUMENT,
    )

    # 4. _nv044942rm: 32-bit L2 cache bytes from unit reg 0x58c and ltc_count
    for label, cache_reg, ltc_count, mode_437c, expected_l2 in (
        ("p4_2mib", 0x0002_0080, 8, 0, 2 << 20),
        ("upper_bits_ignored", 0xFFE2_0080, 8, 0, 2 << 20),
        ("zero_ltc", 0x0002_0080, 0, 0, 0),
        ("zero_slice_size", 0x0002_0000, 8, 0, 0),
        ("wrap_32bit", 0x001F_FFFF, 31, 0, ((0xFFFF * 31 * 31) << 10) & 0xFFFFFFFF),
        ("mode_7_halved", 0x0002_0080, 8, 7, 1 << 20),
    ):
        h.reset_state()
        h.state["unit_regs"][REG_LTC_CACHE_OFF] = cache_reg
        h.state["fb_b10_ltc_count"] = ltc_count
        h.d(FB + 0x437C, mode_437c)
        got = h.call("_nv044942rm", GPU, FB)
        check(
            f"l2_bytes_{label}",
            got == expected_l2 and h.state["unit_reads"] == [REG_LTC_CACHE_OFF],
            f"got={got:#x} expected={expected_l2:#x}",
        )

    h.reset_state()
    h.cpu.mem_write(FB + 0x8CB7, b"\x00")
    got = h.call("_nv044942rm", GPU, FB)
    check("l2_bytes_lazy_init", got == (2 << 20) and "_nv045274rm" in h.state["calls"])

    h.reset_state()
    h.state["unit_lookup_err"] = STATUS_INVALID_STATE
    got = h.call("_nv044942rm", GPU, FB)
    check(
        "l2_bytes_unit_lookup_error",
        got == 0 and ("assert_status", STATUS_INVALID_STATE, 0xC79) in h.state["diagnostics"],
    )

    # 5. _nv041632rm -> _nv044827rm: static FB configuration copy
    h.reset_state()
    for off, val in (
        (0x8CDE, 0x11), (0x8CC8, 0x22), (0x8CC9, 0x33), (0x8CEF, 0x44),
        (0x8CF3, 0x55), (0x8CF2, 0x66), (0x8CF0, 0x77), (0x8CD7, 0x88),
    ):
        h.cpu.mem_write(FB + off, bytes([val]))
    h.d(FB + 0x4384, 8)
    h.state["fb_9b0_val"] = 0xCAFE_1234
    h.state["fb_ed8_shift"] = 4
    h.state["fb_b10_ltc_count"] = 8
    h.state["fb_b28_lts_count"] = 16
    rc = h.call("_nv041632rm", GPU, 0, OUT_CFG)
    check(
        "static_cfg_layout",
        rc == STATUS_OK
        and [h.u8(OUT_CFG + i) for i in range(7)] == [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77]
        and h.u64(OUT_CFG + 0x08) == 0xCAFE_1234
        and h.u8(OUT_CFG + 0x10) == 0x88
        and h.u32(OUT_CFG + 0x14) == (1 << 4)
        and h.u32(OUT_CFG + 0x18) == 4
        and h.u32(OUT_CFG + 0x1C) == 8
        and h.u32(OUT_CFG + 0x20) == 8
        and h.u32(OUT_CFG + 0x24) == 16
        and h.state["fb_b28_arg"] == 0xFFFFFFFF,
        f"rc={rc:#x} bytes={[hex(h.u8(OUT_CFG + i)) for i in range(7)]}",
    )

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
    print(f"OK: {passed} GP104 framebuffer Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
