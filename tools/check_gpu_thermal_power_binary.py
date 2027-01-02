#!/usr/bin/env python3
"""Unicorn characterization of 14 stock 580.178.04 thermal_power helper functions.

Executes original `nv-kernel.o_binary` machine code under Unicorn (read-only) by
subclassing `tools/_stock_oracle.StockOracle` with external callees, vtable/HAL
slots, and `nv_printf` replaced by stubs, checking return values, struct
mutations, BAR0/register reads, callee-saved/RBP/RSP/sentinel preservation, and
exact call traces. It does not read, compile, or execute any Rust source code.

Covered symbols (14 of 16 stock symbols referenced in src/nvidia/src/gpu/thermal_power.rs):
  - _nv058425rm (0x85b8d0, 227 B): 0x20802069 utilization domain mapping & <=100 clamp
  - _nv058506rm (0x86aa40, 127 B): 0x20802069 perf counter lookup (idx 0..=4, >4 -> 0x1f)
  - _nv058570rm (0x94e740, 329 B): 0x20802608 fan control mode decode (+0x2a08 & HAL)
  - _nv058605rm (0x9ca200, 165 B): 0x20802609 power policy 0x38-byte status serializer
  - _nv058606rm (0x9ca2b0, 352 B): 0x20802620 power policy update & 16-byte PMU RPC pack
  - _nv058684rm (0x9c61e0, 327 B): 0x20802607 single-bit domain validation & callback
  - _nv058972rm (0xa8bb30,  10 B): GV100 TSENSE sensor count (returns 10)
  - _nv059099rm (0xa624b0, 262 B): temperature read loop, u8 truncation, 0x40->0x65 timeout
  - _nv059299rm (0xca5240,  10 B): no-sensor stub (returns 0x56)
  - _nv059300rm (0xa8d480, 325 B): Turing+/GSP 0x20460/0x203b8 TSENSE (bit-30 validity)
  - _nv059301rm (0xa89550, 174 B): Maxwell 0x200f8 single-sensor TSENSE (bits 30:29)
  - _nv059302rm (0xa89eb0, 244 B): Pascal/GV100 0x20460 TSENSE (state-2 log for all idx)
  - _nv059303rm (0xa8b750, 244 B): Turing/GA100 0x20460 TSENSE (state-2 log for idx<=3)
  - _nv060790rm (0x9c9ea0, 534 B): PMGR power policy packet apply, masks & sync hooks

Deferred symbols (2 of 16, exceeding size/callee thresholds):
  - _nv006048rm (0xca55d0, 11407 B, 422 relocations, 183 unique named targets):
    thermal HAL constructor (>1,500 B). Its +0x1b0 slot stores per chip index are
    already characterized by tools/generate_therm_sensor_oracle.py.
  - _nv033729rm (0x6306b0, 871 B, 15 direct callees + 4 indirect call sites):
    GR idle wait gate (>10 external callees: _nv031478rm, _nv030927rm, _nv031424rm,
    _nv026836rm, _nv027871rm, _nv049819rm, _nv059505rm, _nv033180rm, _nv031482rm,
    _nv031395rm, _nv031426rm, _nv031390rm, _nv047869rm, _nv046747rm, _nv032687rm).
    Already hooked by check_gpu_graphics_zbc_binary.py and
    check_gpu_gr_golden_helpers_binary.py.

Key [A] observations vs src/nvidia/src/gpu/thermal_power.rs:
  - _nv058506rm reads perf+(idx+0x11b46)*8+0xc into param+4 and immediately
    overwrites param+4 with +0x10; ClockPerfTable::get_perf_counter models a flat
    [u32; 5] slice rather than the two-word slot at perf+0x8da30.
  - _nv058606rm mutates pmgr+0xaec..0xb18 and calls _nv060802rm BEFORE validating
    policy_type (param+0x2c), and calls _nv060790rm natively with pkt[0]=9 (which
    stores the 16-byte packet at pmgr+0xb18+9*0x10=pmgr+0xba8, explaining why
    _nv058605rm reads +0xbb0/+0xbb1/+0xbb4); PowerPolicyState::apply_control_0x38
    validates policy_type before mutating state.
  - _nv058684rm skips domain==0 and leaves earlier valid entries updated if a later
    entry fails with 0x1f; only domain==1 invokes rdx+0x8d8 to populate entry+4.
  - _nv059301rm reads BAR0 0x200f8 unconditionally BEFORE returning 0x56 for
    sensor_idx != 0; NvTemp::decode_tsense_0x200f8 checks sensor_idx first.
  - _nv059302rm logs 0xee1000 on validity bits == 2 for every sensor index, while
    _nv059303rm logs 0x1611000 on validity bits == 2 only when sensor_idx <= 3.
  - _nv059099rm truncates both provider and sensor arguments to u8, returns 0x3d
    (not 0x1f) on NULL output pointer, and retries on 0x40 until _nv059505rm
    returns 0x65.

Every check runs identically under `python3`, `python3 -O`, and `python3 -OO`
(no bare `assert`). No hardware is touched.
"""
from __future__ import annotations

import argparse
import struct
import sys
from pathlib import Path

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

from _binary_path import resolve_580_binary, verify_580_binary  # noqa: E402
from _stock_oracle import DATA, STACK, STOP, TEXT, StockOracle  # noqa: E402

# High 64-bit mappings (unmapped in low 32 bits) catch any pointer truncation.
PERF_BASE = 0x160000000
PERF_MAP_SIZE = 0x90000
RDX_OBJ_BASE = 0x160090000
RDX_OBJ_MAP_SIZE = 0x1000

SUBDEV = DATA + 0x0000
HOLDER = DATA + 0x0400
GPU = DATA + 0x0800
CLK = DATA + 0x5C00
OBJ_2120 = DATA + 0x6000
OBJ_1FC8 = DATA + 0x6400
FAN = DATA + 0x6800
PMGR = DATA + 0x9800
THERM = DATA + 0xA800
PARAM = DATA + 0xB000
ENTRIES = DATA + 0xB400
OUT_WORD = DATA + 0xB800
PKT = DATA + 0xBC00

STUBS = 0x70000000
STUB_NAMES = (
    "FAN_1D8", "FAN_2B8", "PMGR_198", "RDX_8D8",
    "THERM_1B0", "THERM_260", "THERM_278",
)
STUB_ADDRS = {name: STUBS + 0x10 * (i + 1) for i, name in enumerate(STUB_NAMES)}

EXPECTED_SYMBOLS = {
    "_nv058425rm": (0x85B8D0, 227),
    "_nv058506rm": (0x86AA40, 127),
    "_nv058570rm": (0x94E740, 329),
    "_nv058605rm": (0x9CA200, 165),
    "_nv058606rm": (0x9CA2B0, 352),
    "_nv058684rm": (0x9C61E0, 327),
    "_nv058972rm": (0xA8BB30, 10),
    "_nv059099rm": (0xA624B0, 262),
    "_nv059299rm": (0xCA5240, 10),
    "_nv059300rm": (0xA8D480, 325),
    "_nv059301rm": (0xA89550, 174),
    "_nv059302rm": (0xA89EB0, 244),
    "_nv059303rm": (0xA8B750, 244),
    "_nv060790rm": (0x9C9EA0, 534),
}
ROOTS = tuple(EXPECTED_SYMBOLS.keys())

EXPECTED_HOOKED_SYMBOLS = {
    "_nv041837rm": (0x6E0D60, 26),
    "_nv046745rm": (0xB03420, 13),
    "_nv046751rm": (0xB03440, 5),
    "_nv046752rm": (0xB03450, 5),
    "_nv047869rm": (0x195B0, 70),
    "_nv049819rm": (0xD5FDA0, 5),
    "_nv050797rm": (0x867BA0, 85),
    "_nv050825rm": (0x8677B0, 170),
    "_nv050961rm": (0x866560, 313),
    "_nv052705rm": (0xAF84A0, 43),
    "_nv053907rm": (0x5DEE90, 94),
    "_nv059505rm": (0x5E5150, 353),
    "_nv059509rm": (0x5E4F90, 440),
    "_nv060793rm": (0x9C9CC0, 468),
    "_nv060802rm": (0x9CA0C0, 312),
    "_nv060920rm": (0x9C7A70, 165),
}
HOOKED_SYMS = tuple(EXPECTED_HOOKED_SYMBOLS.keys())

STATUS_OK = 0x00
STATUS_INVALID_ARG = 0x1F
STATUS_BUSY = 0x2F
STATUS_INVALID_PTR = 0x3D
STATUS_INVALID_STATE = 0x40
STATUS_NOT_SUPPORTED = 0x56
STATUS_TIMEOUT = 0x65

SENTINEL_U32 = 0xDEADBEEF
CALLEE_SAVED_SENTINELS = (
    0x1122334455667788,
    0x2233445566778899,
    0x33445566778899AA,
    0x445566778899AABB,
    0x5566778899AABBCC,
)
ARG_POISON_BASE = 0xDEAD000000000000
CALLER_SAVED_POISON = (
    0xDEAD10000000000A,
    0xDEAD100000000010,
    0xDEAD100000000011,
)
INIT_RSP = STACK + 0xFFC8
INIT_RBP = STACK + 0x8000


def _enc_tsense(c_32nds: int, vbits: int) -> int:
    return (vbits << 29) | ((c_32nds & 0x3FFF) << 3)


def _validate_elf_symbols(binary_path: Path) -> None:
    """Require .symtab, unique entries, exact text section, and pinned (val, size)."""
    from elftools.elf.elffile import ELFFile

    with binary_path.open("rb") as stream:
        elf = ELFFile(stream)
        symtab = elf.get_section_by_name(".symtab")
        if symtab is None:
            raise RuntimeError("stock binary missing .symtab section")
        if elf.get_section_by_name(".text") is None:
            raise RuntimeError("stock binary missing .text section")
        text_shndx = elf.get_section_index(".text")
        grouped: dict[str, list] = {}
        for sym in symtab.iter_symbols():
            if sym.name:
                grouped.setdefault(sym.name, []).append(sym)

    pinned = {**EXPECTED_SYMBOLS, **EXPECTED_HOOKED_SYMBOLS}
    for name, (exp_val, exp_size) in pinned.items():
        matches = grouped.get(name, [])
        if len(matches) != 1:
            raise RuntimeError(f"expected unique symbol {name}, found {len(matches)}")
        sym = matches[0]
        if sym["st_shndx"] != text_shndx:
            raise RuntimeError(f"symbol {name} not in .text (shndx={sym['st_shndx']!r})")
        if sym["st_value"] != exp_val or sym["st_size"] != exp_size:
            raise RuntimeError(
                f"{name} mismatch: got ({sym['st_value']:#x}, {sym['st_size']}), "
                f"expected ({exp_val:#x}, {exp_size})"
            )


def _pop_seq(state: dict, key: str) -> int:
    seq = state.get(key)
    if not isinstance(seq, list) or not seq:
        raise RuntimeError(f"mock sequence {key!r} missing or exhausted")
    return seq.pop(0)


class ThermalPowerOracle(StockOracle):
    def __init__(self, binary_path: Path) -> None:
        _validate_elf_symbols(binary_path)
        self.checks = 0
        self.trace: list[tuple] = []
        self.entry_counts: dict[str, int] = {name: 0 for name in ROOTS}
        self._hook_errors: list[Exception] = []
        self._mem_reads: list[int] = []
        self._mem_writes: list[tuple[int, int, int]] = []
        self._pmgr_on_60802: list[bytes] = []
        hook_points = tuple((addr, name) for name, addr in STUB_ADDRS.items())
        super().__init__(binary_path, ROOTS, HOOKED_SYMS, hook_points)

        from unicorn import UC_HOOK_CODE
        from unicorn.x86_const import (
            UC_X86_REG_R10, UC_X86_REG_R11, UC_X86_REG_R12,
            UC_X86_REG_R13, UC_X86_REG_R14, UC_X86_REG_R15, UC_X86_REG_RBX,
        )

        self._caller_saved = (self._rax, UC_X86_REG_R10, UC_X86_REG_R11)
        self._callee_saved = (
            UC_X86_REG_RBX, UC_X86_REG_R12, UC_X86_REG_R13,
            UC_X86_REG_R14, UC_X86_REG_R15,
        )
        self.cpu.mem_map(PERF_BASE, PERF_MAP_SIZE)
        self.cpu.mem_map(RDX_OBJ_BASE, RDX_OBJ_MAP_SIZE)
        self.cpu.mem_map(STUBS, 0x1000)

        for name in ROOTS:
            entry = TEXT + self.by_name[name]["st_value"]
            self.cpu.hook_add(UC_HOOK_CODE, self._make_entry_hook(name), begin=entry, end=entry)

    def _make_entry_hook(self, name: str):
        def _cb(emu, _addr, _size, _ud):
            try:
                self.entry_counts[name] += 1
            except Exception as exc:
                self._hook_errors.append(exc)
                emu.emu_stop()

        return _cb

    def _read_bar0(self, offset: int) -> int:
        """Fail closed on unconfigured BAR0 offsets."""
        offset &= 0xFFFFFFFF
        bar0 = self.state["bar0"]
        if offset not in bar0:
            raise RuntimeError(f"unexpected BAR0 read at {offset:#x}")
        self.state["bar0_reads"].append(offset)
        return bar0[offset] & 0xFFFFFFFF

    def check(self, cond: bool, msg: str) -> None:
        if not cond:
            raise RuntimeError(f"oracle check failed: {msg}")
        self.checks += 1

    def b(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, bytes((val & 0xFF,)))

    def u64(self, addr: int) -> int:
        return struct.unpack("<Q", self.cpu.mem_read(addr, 8))[0]

    def rbytes(self, addr: int, length: int) -> bytes:
        return bytes(self.cpu.mem_read(addr, length))

    def reset_state(self) -> None:
        self.trace = []
        self._mem_reads = []
        self._mem_writes = []
        self._pmgr_on_60802 = []
        self.state = {"bar0": {}, "bar0_reads": []}

    def reset(self) -> None:
        self.reset_state()
        self.cpu.mem_write(DATA, b"\x00" * 0x10000)
        self.cpu.mem_write(PERF_BASE, b"\x00" * PERF_MAP_SIZE)
        self.cpu.mem_write(RDX_OBJ_BASE, b"\x00" * RDX_OBJ_MAP_SIZE)
        self.q(SUBDEV + 0x158, HOLDER)
        self.q(HOLDER + 0xE0, GPU)
        self.q(GPU + 0x2058, CLK)
        self.q(GPU + 0x2068, PERF_BASE)
        self.q(GPU + 0x20E0, PMGR)
        self.q(GPU + 0x2120, OBJ_2120)
        self.q(GPU + 0x22E8, FAN)
        self.b(PERF_BASE + 0x8E100, 0x80)
        self.q(FAN + 0x1D8, STUB_ADDRS["FAN_1D8"])
        self.q(FAN + 0x2B8, STUB_ADDRS["FAN_2B8"])
        self.q(PMGR + 0x198, STUB_ADDRS["PMGR_198"])
        self.q(RDX_OBJ_BASE + 0x8D8, STUB_ADDRS["RDX_8D8"])
        self.q(THERM + 0x1B0, STUB_ADDRS["THERM_1B0"])
        self.q(THERM + 0x260, STUB_ADDRS["THERM_260"])
        self.q(THERM + 0x278, STUB_ADDRS["THERM_278"])

    def _assert_drained(self, name: str) -> None:
        for key, val in self.state.items():
            if isinstance(val, list) and key != "bar0_reads":
                self.check(len(val) == 0, f"{name} left unconsumed mock entries in {key}: {val}")

    def call_checked(self, name: str, *arguments: int) -> int:
        self._hook_errors.clear()
        for idx, reg in enumerate(self.arg_regs):
            val = arguments[idx] if idx < len(arguments) else (ARG_POISON_BASE | idx)
            self.cpu.reg_write(reg, val)
        for reg, val in zip(self._caller_saved, CALLER_SAVED_POISON, strict=True):
            self.cpu.reg_write(reg, val)
        for reg, val in zip(self._callee_saved, CALLEE_SAVED_SENTINELS, strict=True):
            self.cpu.reg_write(reg, val)
        self.cpu.reg_write(self._rsp, INIT_RSP)
        self.cpu.reg_write(self._rbp, INIT_RBP)
        self.cpu.mem_write(INIT_RSP, struct.pack("<Q", STOP))
        self.cpu.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=400000)
        if self._hook_errors:
            raise self._hook_errors[0]
        if self.cpu.reg_read(self._rip) != STOP:
            raise RuntimeError(f"{name} did not return to STOP (rip={self.cpu.reg_read(self._rip):#x})")
        for reg, exp in zip(self._callee_saved, CALLEE_SAVED_SENTINELS, strict=True):
            got = self.cpu.reg_read(reg)
            self.check(got == exp, f"{name} callee-saved reg clobbered: {got:#x} != {exp:#x}")
        self.check(self.cpu.reg_read(self._rbp) == INIT_RBP, f"{name} rbp not restored")
        self.check(self.cpu.reg_read(self._rsp) == INIT_RSP + 8, f"{name} rsp not restored")
        self._assert_drained(name)
        return self.cpu.reg_read(self._rax)

    def _make_hook(self, name: str):
        def _cb(emu, _addr, _size, _ud):
            try:
                args = [emu.reg_read(r) for r in self.arg_regs]
                st = self.state
                if name == "_nv041837rm":
                    self.trace.append((name, args[0], args[1]))
                    self._leave(emu, _pop_seq(st, "nv041837_ret"))
                elif name == "_nv050961rm":
                    dom = self.u32(args[2])
                    self.trace.append((name, dom, args[3] & 0xFFFFFFFF))
                    self.d(args[2] + 4, _pop_seq(st, "nv050961_pct"))
                    self._leave(emu, 0)
                elif name == "_nv047869rm":
                    edi, esi = args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF
                    if esi == 0x1B21100:
                        self.trace.append((name, edi, esi, args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF))
                    elif esi & 0x1000:
                        self.trace.append((name, edi, esi, args[2] & 0xFFFFFFFF))
                    else:
                        self.trace.append((name, edi, esi))
                    self._leave(emu, 0)
                elif name == "_nv046745rm":
                    self.trace.append((name, args[0] & 0xFFFFFFFF))
                    self._leave(emu, 0)
                elif name == "_nv046751rm":
                    self.trace.append((name, args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
                    self._leave(emu, 0)
                elif name == "_nv046752rm":
                    self.trace.append((name, args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF))
                    self._leave(emu, 0)
                elif name == "_nv052705rm":
                    length = args[2]
                    fill = args[1] & 0xFF
                    self.trace.append((name, args[0], fill, length))
                    emu.mem_write(args[0], bytes((fill,)) * length)
                    self._leave(emu, args[0])
                elif name == "_nv053907rm":
                    off = args[3] & 0xFFFFFFFF
                    val = self._read_bar0(off)
                    self.trace.append((name, off, val))
                    self._leave(emu, val)
                elif name == "_nv049819rm":
                    self.trace.append((name,))
                    self._leave(emu, 0)
                elif name == "_nv059509rm":
                    self.trace.append((name, args[0], args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF))
                    self._leave(emu, 0)
                elif name == "_nv059505rm":
                    self.trace.append((name, args[0], args[2] & 0xFFFFFFFF))
                    self._leave(emu, _pop_seq(st, "nv059505_ret"))
                elif name in ("_nv060802rm", "_nv060793rm"):
                    key = f"{name[1:-2]}_ret"
                    if name == "_nv060802rm":
                        self._pmgr_on_60802.append(self.rbytes(PMGR + 0xAEC, 0x2C))
                    self.trace.append((name, args[0], args[1], args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF))
                    self._leave(emu, _pop_seq(st, key))
                elif name == "_nv060920rm":
                    self.trace.append((name, args[0], args[1], args[2] & 0xFF))
                    self._leave(emu, _pop_seq(st, "nv060920_ret"))
                elif name in ("_nv050825rm", "_nv050797rm"):
                    self.trace.append((name, args[0], args[1]))
                    self._leave(emu, 0)
                elif name in ("FAN_1D8", "FAN_2B8"):
                    key_prefix = name.lower()
                    writer = self.d if name == "FAN_1D8" else self.b
                    self.trace.append((name, args[0], args[1]))
                    ret = _pop_seq(st, f"{key_prefix}_ret")
                    if ret == 0:
                        writer(args[2], _pop_seq(st, f"{key_prefix}_val"))
                    self._leave(emu, ret)
                elif name == "PMGR_198":
                    self.trace.append((name, args[0], args[1] & 0xFFFFFFFF))
                    self._leave(emu, _pop_seq(st, "pmgr_198_ptr"))
                elif name == "RDX_8D8":
                    self.trace.append((name, args[0], args[1]))
                    self._leave(emu, _pop_seq(st, "rdx_8d8_val"))
                elif name == "THERM_1B0":
                    self.trace.append((name, args[0], args[1], args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF, args[4]))
                    ret = _pop_seq(st, "therm_1b0_ret")
                    if ret == 0:
                        self.d(args[4], _pop_seq(st, "therm_1b0_val"))
                    self._leave(emu, ret)
                elif name in ("THERM_260", "THERM_278"):
                    self.trace.append((name, args[0], args[1]))
                    self._leave(emu, _pop_seq(st, f"{name.lower()}_cnt"))
                else:
                    raise RuntimeError(f"unexpected hook {name}")
            except Exception as exc:
                self._hook_errors.append(exc)
                emu.emu_stop()

        return _cb

    def _assert_entered(self) -> None:
        for name in ROOTS:
            self.check(self.entry_counts[name] > 0, f"root {name} was never entered")

    # ── Scenarios ────────────────────────────────────────────────────────────

    def _v_nv058425(self) -> None:
        self.reset(); self.q(GPU + 0x1FC8, OBJ_1FC8); self.d(PARAM, 1); self.d(PARAM + 4, SENTINEL_U32)
        self.state["nv041837_ret"] = [1]
        self.check((self.call_checked("_nv058425rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_NOT_SUPPORTED, "41837!=0 -> 0x56")
        self.check(self.u32(PARAM + 4) == SENTINEL_U32, "41837!=0 preserves out")
        self.check(self.trace == [("_nv041837rm", GPU, OBJ_1FC8)], "41837!=0 exact trace")

        self.reset(); self.q(GPU + 0x1FC8, OBJ_1FC8); self.d(PARAM, 1)
        self.state["nv041837_ret"] = [0]; self.state["nv050961_pct"] = [42]
        self.check((self.call_checked("_nv058425rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_OK, "dom1 ok")
        self.check(self.u32(PARAM + 4) == 42, "dom1 pct 42")
        self.check(self.trace == [("_nv041837rm", GPU, OBJ_1FC8), ("_nv050961rm", 1, 1)], "dom1 exact trace")

        for raw, exp in ((100, 100), (101, 100), (0, 0)):
            self.reset(); self.d(PARAM, 2); self.state["nv050961_pct"] = [raw]
            self.check((self.call_checked("_nv058425rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_OK, f"dom2 {raw}")
            self.check(self.u32(PARAM + 4) == exp, f"dom2 clamp {raw}->{exp}")
            self.check(self.trace == [("_nv050961rm", 0x100000, 1)], f"dom2 {raw} skips 41837")

        for bad_dom in (0, 3):
            self.reset(); self.d(PARAM, bad_dom); self.d(PARAM + 4, SENTINEL_U32)
            self.check((self.call_checked("_nv058425rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_NOT_SUPPORTED, f"dom{bad_dom} -> 0x56")
            self.check(self.u32(PARAM + 4) == SENTINEL_U32 and self.trace == [], f"dom{bad_dom} preserves out & no call")

        for label, mutate in (
            ("no_perf", lambda: self.q(GPU + 0x2068, 0)),
            ("no_clk", lambda: self.q(GPU + 0x2058, 0)),
            ("no_2120", lambda: self.q(GPU + 0x2120, 0)),
            ("no_cap", lambda: self.b(PERF_BASE + 0x8E100, 0x7F)),
        ):
            self.reset(); self.d(PARAM, 1); self.d(PARAM + 4, SENTINEL_U32); mutate()
            self.check((self.call_checked("_nv058425rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_NOT_SUPPORTED, f"{label} -> 0x56")
            self.check(self.u32(PARAM + 4) == SENTINEL_U32 and self.trace == [], f"{label} preserves out & no call")

    def _v_nv058506(self) -> None:
        from unicorn import UC_HOOK_MEM_READ, UC_HOOK_MEM_WRITE

        def _rd_cb(emu, _access, addr, _size, _val, _ud):
            try:
                self._mem_reads.append(addr)
            except Exception as exc:
                self._hook_errors.append(exc)
                emu.emu_stop()

        def _wr_cb(emu, _access, addr, size, val, _ud):
            try:
                mask = (1 << (size * 8)) - 1
                self._mem_writes.append((addr, size, val & mask))
            except Exception as exc:
                self._hook_errors.append(exc)
                emu.emu_stop()

        slot_hook = self.cpu.hook_add(
            UC_HOOK_MEM_READ, _rd_cb,
            begin=PERF_BASE + 0x8DA30, end=PERF_BASE + 0x8DA70,
        )
        out_hook = self.cpu.hook_add(
            UC_HOOK_MEM_WRITE, _wr_cb,
            begin=PARAM + 4, end=PARAM + 7,
        )
        try:
            self.reset(); self.q(GPU + 0x2068, 0); self.d(PARAM, 0); self.d(PARAM + 4, SENTINEL_U32)
            self._mem_writes = []
            self.check((self.call_checked("_nv058506rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_NOT_SUPPORTED, "no perf -> 0x56")
            self.check(self.u32(PARAM + 4) == SENTINEL_U32 and self.trace == [], "no perf preserves out")
            self.check(self._mem_writes == [], "no perf does not write param+4")

            for idx in range(5):
                self.reset(); self.d(PARAM, idx)
                slot = PERF_BASE + (idx + 0x11B46) * 8
                self.d(slot + 0x0C, 0x11110000 + idx)
                self.d(slot + 0x10, 0x22220000 + idx)
                self._mem_writes = []
                self.check((self.call_checked("_nv058506rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_OK, f"idx {idx} ok")
                self.check(self.u32(PARAM + 4) == 0x22220000 + idx, f"idx {idx} uses +0x10")
                self.check(self._mem_reads == [slot + 0x0C, slot + 0x10], f"idx {idx} reads +0xc then +0x10")
                self.check(
                    self._mem_writes == [(PARAM + 4, 4, 0x11110000 + idx), (PARAM + 4, 4, 0x22220000 + idx)],
                    f"idx {idx} writes +0xc then +0x10 to param+4",
                )
        finally:
            self.cpu.hook_del(slot_hook)
            self.cpu.hook_del(out_hook)

        for bad_idx in (5, 0xFFFFFFFF):
            self.reset(); self.d(PARAM, bad_idx); self.d(PARAM + 4, SENTINEL_U32)
            self.check((self.call_checked("_nv058506rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_INVALID_ARG, f"idx {bad_idx:#x} -> 0x1f")
            self.check(self.u32(PARAM + 4) == SENTINEL_U32, f"idx {bad_idx:#x} preserves out")
            self.check(
                self.trace == [("_nv047869rm", 0xEBBD96B, 0x3450000), ("_nv046751rm", 4, 0x345)],
                f"idx {bad_idx:#x} exact log",
            )

    def _v_nv058570(self) -> None:
        self.reset(); self.q(GPU + 0x22E8, 0); self.d(PARAM, SENTINEL_U32); self.b(PARAM + 4, 0xAA)
        self.check((self.call_checked("_nv058570rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_NOT_SUPPORTED, "no fan -> 0x56")
        self.check(
            self.trace == [("_nv047869rm", 0xE8D0C80, 0x17B0000), ("_nv046751rm", 4, 0x17B)],
            "no fan exact log",
        )
        self.check((self.u32(PARAM), self.u8(PARAM + 4)) == (SENTINEL_U32, 0xAA), "no fan preserves out")

        self.reset(); self.d(PARAM, SENTINEL_U32); self.b(PARAM + 4, 0xAA)
        self.state["fan_1d8_ret"] = [STATUS_BUSY]
        self.check((self.call_checked("_nv058570rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_BUSY, "1d8 fail prop")
        self.check(
            self.trace == [
                ("FAN_1D8", GPU, FAN),
                ("_nv047869rm", 0xE8D0C80, 0x17D1000, STATUS_BUSY),
                ("_nv046752rm", 4, STATUS_BUSY, 0x17D),
            ],
            "1d8 fail exact trace",
        )
        self.check((self.u32(PARAM), self.u8(PARAM + 4)) == (SENTINEL_U32, 0xAA), "1d8 fail preserves out")

        for ovr, exp_mode in ((1, 1), (2, 0)):
            self.reset(); self.b(FAN + 0x2A08, ovr); self.b(PARAM + 4, 0xAA)
            self.state.update({"fan_1d8_ret": [0], "fan_1d8_val": [0x1234]})
            self.check((self.call_checked("_nv058570rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_OK, f"ovr {ovr}")
            self.check((self.u32(PARAM), self.u8(PARAM + 4)) == (0x1234, exp_mode), f"ovr {ovr}->{exp_mode}")
            self.check(self.trace == [("FAN_1D8", GPU, FAN)], f"ovr {ovr} exact trace")

        for label, ovr, b_ret, b_val, exp_ret, exp_mode in (
            ("hal_off", 0, 0, [0], STATUS_OK, 0),
            ("hal_on", 0, 0, [5], STATUS_OK, 1),
            ("hal_unsup", 0, STATUS_NOT_SUPPORTED, [], STATUS_OK, 2),
            ("hal_err", 0, STATUS_BUSY, [], STATUS_BUSY, 0xAA),
            ("ovr3_hal", 3, 0, [1], STATUS_OK, 1),
        ):
            self.reset(); self.b(FAN + 0x2A08, ovr); self.b(PARAM + 4, 0xAA)
            self.state.update({"fan_1d8_ret": [0], "fan_1d8_val": [0x5678], "fan_2b8_ret": [b_ret], "fan_2b8_val": b_val})
            self.check((self.call_checked("_nv058570rm", SUBDEV, PARAM) & 0xFFFFFFFF) == exp_ret, label)
            self.check((self.u32(PARAM), self.u8(PARAM + 4)) == (0x5678, exp_mode), f"{label} out")
            self.check(self.trace == [("FAN_1D8", GPU, FAN), ("FAN_2B8", GPU, FAN)], f"{label} exact trace")

    def _v_nv058605(self) -> None:
        for label, mutate in (("null", lambda: self.q(GPU + 0x20E0, 0)), ("dis", lambda: self.b(PMGR + 0x152, 1))):
            self.reset(); self.cpu.mem_write(PARAM, b"\xAA" * 0x38); mutate()
            self.check((self.call_checked("_nv058605rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_NOT_SUPPORTED, f"605 {label}")
            self.check(self.rbytes(PARAM, 0x38) == b"\xAA" * 0x38 and self.trace == [], f"605 {label} preserves 0x38")

        self.reset(); self.cpu.mem_write(PARAM, b"\xAA" * 0x38)
        self.d(PMGR + 0xAEC, 0xCAFEBABE)
        for i in range(10):
            self.d(PMGR + 0xAF0 + i * 4, 0x1000 + i)
        self.b(PMGR + 0xBB0, 2); self.b(PMGR + 0xBB1, 0x7E); self.d(PMGR + 0xBB4, 250_000)
        self.check((self.call_checked("_nv058605rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_OK, "605 ok")
        self.check(self.trace == [("_nv052705rm", PARAM, 0, 0x38)], "605 clears 0x38")
        self.check(self.u32(PARAM) == 0xCAFEBABE, "605 mask")
        self.check([self.u32(PARAM + 4 + i * 4) for i in range(10)] == [0x1000 + i for i in range(10)], "605 words")
        self.check((self.u8(PARAM + 0x2C), self.u8(PARAM + 0x31), self.u32(PARAM + 0x34)) == (2, 0x7E, 250_000), "605 tail")
        self.check(self.rbytes(PARAM + 0x2D, 4) == b"\x00" * 4 and self.rbytes(PARAM + 0x32, 2) == b"\x00\x00", "605 pad zero")

    def _seed_606_words(self, mask: int, word_base: int) -> bytes:
        self.cpu.mem_write(PMGR + 0xAEC, b"\xAA" * 0x2C)
        self.d(PARAM, mask)
        words = tuple(word_base + i for i in range(10))
        for i, word in enumerate(words):
            self.d(PARAM + 4 + i * 4, word)
        return struct.pack("<11I", mask, *words)

    def _v_nv058606(self) -> None:
        for label, mutate in (("null", lambda: self.q(GPU + 0x20E0, 0)), ("dis", lambda: self.b(PMGR + 0x152, 1))):
            self.reset(); self.d(PMGR + 0xAEC, SENTINEL_U32); mutate()
            self.check((self.call_checked("_nv058606rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_NOT_SUPPORTED, f"606 {label}")
            self.check(self.u32(PMGR + 0xAEC) == SENTINEL_U32 and self.trace == [], f"606 {label} untouched")

        self.reset()
        exp_pmgr_fail = self._seed_606_words(0x55AA, 0x1234)
        self.state["nv060802_ret"] = [STATUS_BUSY]
        self.check((self.call_checked("_nv058606rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_BUSY, "606 60802 fail")
        self.check(self._pmgr_on_60802 == [exp_pmgr_fail], "606 mutated pmgr+0xaec..0xb18 before entering 60802")
        self.check(self.rbytes(PMGR + 0xAEC, 0x2C) == exp_pmgr_fail, "606 mutated pmgr+0xaec..0xb18 after 60802 fail")
        self.check(
            self.trace == [
                ("_nv060802rm", GPU, PMGR, 0, 0),
                ("_nv047869rm", 0xE267DCB, 0x51C1000, STATUS_BUSY),
            ],
            "606 60802 exact trace",
        )

        # Policy types 0, 1, 2 (both 920=1 and 920=0) invoke _nv060790rm natively.
        # Unrelated preseeded bits in +0xae0 must be preserved while bit 9 (0x200) updates.
        base_ae0 = 0x105
        for label, ptype, flag, limit, ret920, init_ae0, init_ae4, exp_ae0, exp_ae4, exp_pkt in (
            ("t0", 0, 0x55, 0x999, None, base_ae0 | 0x200, 0x000, base_ae0, 0x000, struct.pack("<H6sBBHI", 0x0009, b"\x00" * 6, 0, 0, 0, 0)),
            ("t1", 1, 0x55, 215_000, None, base_ae0, 0x200, base_ae0 | 0x200, 0x000, struct.pack("<H6sBBHI", 0x0109, b"\x00" * 6, 1, 0, 0, 215_000)),
            ("t2_on", 2, 0x42, 215_000, 1, base_ae0, 0x000, base_ae0 | 0x200, 0x200, struct.pack("<H6sBBHI", 0x0109, b"\x00" * 6, 2, 0x42, 0, 0)),
            ("t2_off", 2, 0x43, 215_000, 0, base_ae0, 0x200, base_ae0 | 0x200, 0x000, struct.pack("<H6sBBHI", 0x0109, b"\x00" * 6, 2, 0x43, 0, 0)),
        ):
            self.reset(); self.d(PMGR + 0xAE0, init_ae0); self.d(PMGR + 0xAE4, init_ae4)
            exp_pmgr = self._seed_606_words(0x99 + ptype, 0x2000)
            self.b(PARAM + 0x2C, ptype); self.b(PARAM + 0x31, flag); self.d(PARAM + 0x34, limit)
            self.state.update({"nv060802_ret": [0], "nv060793_ret": [0]})
            if ret920 is not None:
                self.state["nv060920_ret"] = [ret920]
            self.check((self.call_checked("_nv058606rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_OK, f"606 {label}")
            self.check(self._pmgr_on_60802 == [exp_pmgr], f"606 {label} pmgr+0xaec..0xb18 updated before 60802")
            self.check(self.rbytes(PMGR + 0xAEC, 0x2C) == exp_pmgr, f"606 {label} pmgr+0xaec..0xb18 bytes")
            self.check(self.rbytes(PMGR + 0xBA8, 16) == exp_pkt, f"606 {label} pkt bytes")
            self.check(self.u32(PMGR + 0xAE0) == exp_ae0, f"606 {label} ae0")
            self.check(self.u32(PMGR + 0xAE4) == exp_ae4, f"606 {label} ae4")
            exp_trace = [("_nv060802rm", GPU, PMGR, 0, 0)]
            if ret920 is not None:
                exp_trace.append(("_nv060920rm", GPU, PMGR, flag))
            exp_trace.extend([
                ("_nv060793rm", GPU, PMGR, 0, 1),
                ("_nv050825rm", GPU, PERF_BASE),
                ("_nv050797rm", GPU, PERF_BASE),
            ])
            self.check(self.trace == exp_trace, f"606 {label} exact trace")

        self.reset()
        exp_pmgr_t3 = self._seed_606_words(0x7777, 0x3000)
        self.b(PARAM + 0x2C, 3)
        self.state["nv060802_ret"] = [0]
        before_60790 = self.entry_counts["_nv060790rm"]
        self.check((self.call_checked("_nv058606rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_NOT_SUPPORTED, "606 type 3 -> 0x56")
        self.check(self.entry_counts["_nv060790rm"] == before_60790, "606 type 3 skips 60790")
        self.check(self._pmgr_on_60802 == [exp_pmgr_t3], "606 type 3 mutated pmgr+0xaec..0xb18 before 60802")
        self.check(self.rbytes(PMGR + 0xAEC, 0x2C) == exp_pmgr_t3, "606 type 3 mutated before reject")
        self.check(
            self.trace == [
                ("_nv060802rm", GPU, PMGR, 0, 0),
                ("_nv047869rm", 0xE267DCB, 0x5E81000, 3),
                ("_nv047869rm", 0xE267DCB, 0x5281000, 0x56),
            ],
            "606 type 3 exact trace",
        )

        self.reset(); self.b(PARAM + 0x2C, 0)
        self.state.update({"nv060802_ret": [0], "nv060793_ret": [STATUS_BUSY]})
        before_60790 = self.entry_counts["_nv060790rm"]
        self.check((self.call_checked("_nv058606rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_BUSY, "606 60793 fail")
        self.check(self.entry_counts["_nv060790rm"] == before_60790 + 1, "606 60793 entered 60790")
        self.check(self.rbytes(PMGR + 0xBA8, 16) == struct.pack("<H14s", 0x0009, b"\x00" * 14), "606 60793 pkt")
        self.check(
            self.trace == [
                ("_nv060802rm", GPU, PMGR, 0, 0),
                ("_nv060793rm", GPU, PMGR, 0, 1),
                ("_nv050825rm", GPU, PERF_BASE),
                ("_nv050797rm", GPU, PERF_BASE),
                ("_nv047869rm", 0xE267DCB, 0x5281000, STATUS_BUSY),
            ],
            "606 60793 fail exact trace",
        )

    def _v_nv058684(self) -> None:
        self.reset(); self.q(GPU + 0x20E0, 0)
        self.check((self.call_checked("_nv058684rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_NOT_SUPPORTED, "684 null")
        self.check(
            self.trace == [("_nv047869rm", 0xE2B185B, 0x5150000), ("_nv046751rm", 4, 0x515)],
            "684 null exact log",
        )
        self.reset(); self.b(PMGR + 0x152, 1)
        self.check((self.call_checked("_nv058684rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_NOT_SUPPORTED, "684 dis")
        self.check(self.trace == [], "684 dis no log")

        for label, cnt, ptr in (("zero_cnt", 0, ENTRIES), ("null_ptr", 2, 0)):
            self.reset(); self.d(PARAM, cnt); self.q(PARAM + 8, ptr)
            self.state["pmgr_198_ptr"] = [RDX_OBJ_BASE]
            self.check((self.call_checked("_nv058684rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_OK, f"684 {label}")
            self.check(self.trace == [("PMGR_198", PMGR + 0x160, 0)], f"684 {label} exact trace")

        self.reset(); self.d(PERF_BASE + 0x1B74, 0x11)
        self.d(PARAM, 3); self.q(PARAM + 8, ENTRIES)
        for i, (dom, val) in enumerate(((0, 0xAAAA), (1, SENTINEL_U32), (0x10, 0xBBBB))):
            self.d(ENTRIES + i * 8, dom); self.d(ENTRIES + i * 8 + 4, val)
        self.state.update({"pmgr_198_ptr": [RDX_OBJ_BASE], "rdx_8d8_val": [0x0C0FFEE0]})
        self.check((self.call_checked("_nv058684rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_OK, "684 mixed ok")
        self.check([self.u32(ENTRIES + i * 8 + 4) for i in range(3)] == [0xAAAA, 0x0C0FFEE0, 0xBBBB], "684 mixed out")
        self.check(self.trace == [("PMGR_198", PMGR + 0x160, 0), ("RDX_8D8", GPU, PMGR)], "684 mixed exact trace")

        for bad_dom, mask in ((3, 0x11), (0x11, 0x11), (4, 0x11), (1, 0x00)):
            self.reset(); self.d(PERF_BASE + 0x1B74, mask)
            self.d(PARAM, 2); self.q(PARAM + 8, ENTRIES)
            if mask != 0:
                self.d(ENTRIES, 1); self.d(ENTRIES + 4, SENTINEL_U32)
                self.d(ENTRIES + 8, bad_dom); self.d(ENTRIES + 12, 0xCCCC)
                self.state.update({"pmgr_198_ptr": [RDX_OBJ_BASE], "rdx_8d8_val": [0x9999]})
                exp_out = (0x9999, 0xCCCC)
                exp_trace = [("PMGR_198", PMGR + 0x160, 0), ("RDX_8D8", GPU, PMGR)]
            else:
                self.d(ENTRIES, bad_dom); self.d(ENTRIES + 4, SENTINEL_U32)
                self.d(ENTRIES + 8, 0); self.d(ENTRIES + 12, 0xCCCC)
                self.state["pmgr_198_ptr"] = [RDX_OBJ_BASE]
                exp_out = (SENTINEL_U32, 0xCCCC)
                exp_trace = [("PMGR_198", PMGR + 0x160, 0)]
            self.check((self.call_checked("_nv058684rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_INVALID_ARG, f"684 bad {bad_dom:#x}/{mask:#x}")
            self.check((self.u32(ENTRIES + 4), self.u32(ENTRIES + 12)) == exp_out, f"684 partial {bad_dom:#x}/{mask:#x}")
            self.check(self.trace == exp_trace, f"684 bad {bad_dom:#x}/{mask:#x} exact trace")

        # Multi-bit domain whose bits are all enabled (0x11 vs mask 0x11) as the first entry.
        self.reset(); self.d(PERF_BASE + 0x1B74, 0x11)
        self.d(PARAM, 1); self.q(PARAM + 8, ENTRIES)
        self.d(ENTRIES, 0x11); self.d(ENTRIES + 4, SENTINEL_U32)
        self.state["pmgr_198_ptr"] = [RDX_OBJ_BASE]
        self.check((self.call_checked("_nv058684rm", SUBDEV, PARAM) & 0xFFFFFFFF) == STATUS_INVALID_ARG, "684 multi-bit 0x11/0x11 first")
        self.check(self.u32(ENTRIES + 4) == SENTINEL_U32, "684 multi-bit 0x11/0x11 preserves out")
        self.check(self.trace == [("PMGR_198", PMGR + 0x160, 0)], "684 multi-bit 0x11/0x11 skips RDX_8D8")

    def _v_stubs_and_therm(self) -> None:
        self.reset()
        self.check((self.call_checked("_nv058972rm") & 0xFFFFFFFF) == 10, "58972 -> 10")
        self.check((self.call_checked("_nv059299rm") & 0xFFFFFFFF) == STATUS_NOT_SUPPORTED, "59299 -> 0x56")

        self.reset()
        self.check((self.call_checked("_nv059099rm", GPU, THERM, 1, 0, 0) & 0xFFFFFFFF) == STATUS_INVALID_PTR, "59099 null out")
        self.check(
            self.trace == [("_nv047869rm", 0xE09DCB3, 0x910000), ("_nv046745rm", 0x91)],
            "59099 null exact log",
        )

        for off in (0x90E, 0x4DE2):
            self.reset(); self.b(GPU + off, 1); self.d(OUT_WORD, SENTINEL_U32)
            self.check((self.call_checked("_nv059099rm", GPU, THERM, 1, 0, OUT_WORD) & 0xFFFFFFFF) == STATUS_OK, f"59099 flag {off:#x}")
            self.check(self.u32(OUT_WORD) == 0 and self.trace == [], f"59099 flag {off:#x} zeroes out")

        # Immediate non-0x40 error skips _nv059505rm.
        self.reset(); self.d(OUT_WORD, SENTINEL_U32)
        self.state["therm_1b0_ret"] = [STATUS_NOT_SUPPORTED]
        self.check((self.call_checked("_nv059099rm", GPU, THERM, 1, 0, OUT_WORD) & 0xFFFFFFFF) == STATUS_NOT_SUPPORTED, "59099 imm err")
        self.check(self.u32(OUT_WORD) == SENTINEL_U32, "59099 imm err preserves out")
        self.check(
            self.trace == [
                ("_nv059509rm", GPU + 0x1E08, 0, 0),
                ("THERM_1B0", GPU, THERM, 1, 0, OUT_WORD),
            ],
            "59099 imm err exact trace",
        )

        # Retry on 0x40 then success, with u8 truncation (0x101->1, 0x102->2).
        self.reset(); self.d(OUT_WORD, SENTINEL_U32)
        self.state.update({"therm_1b0_ret": [STATUS_INVALID_STATE, STATUS_OK], "therm_1b0_val": [0x5000], "nv059505_ret": [0]})
        self.check((self.call_checked("_nv059099rm", GPU, THERM, 0x101, 0x102, OUT_WORD) & 0xFFFFFFFF) == STATUS_OK, "59099 retry ok")
        self.check(self.u32(OUT_WORD) == 0x5000, "59099 retry val")
        self.check(
            self.trace == [
                ("_nv059509rm", GPU + 0x1E08, 0, 0),
                ("THERM_1B0", GPU, THERM, 1, 2, OUT_WORD),
                ("_nv049819rm",),
                ("_nv059505rm", GPU + 0x1E08, 0xAB),
                ("THERM_1B0", GPU, THERM, 1, 2, OUT_WORD),
            ],
            "59099 retry exact trace",
        )

        # Timeout (0x65) from _nv059505rm preserves OUT_WORD sentinel.
        self.reset(); self.d(OUT_WORD, SENTINEL_U32)
        self.state.update({"therm_1b0_ret": [STATUS_INVALID_STATE], "nv059505_ret": [STATUS_TIMEOUT]})
        self.check((self.call_checked("_nv059099rm", GPU, THERM, 1, 0, OUT_WORD) & 0xFFFFFFFF) == STATUS_TIMEOUT, "59099 timeout")
        self.check(self.u32(OUT_WORD) == SENTINEL_U32, "59099 timeout preserves out")
        self.check(
            self.trace == [
                ("_nv059509rm", GPU + 0x1E08, 0, 0),
                ("THERM_1B0", GPU, THERM, 1, 0, OUT_WORD),
                ("_nv049819rm",),
                ("_nv059505rm", GPU + 0x1E08, 0xAB),
                ("_nv047869rm", 0xE09DCB3, 0xAE0000),
            ],
            "59099 timeout exact trace",
        )

        # _nv059099rm calling native _nv059302rm via therm+0x1b0.
        self.reset(); self.q(THERM + 0x1B0, TEXT + self.by_name["_nv059302rm"]["st_value"])
        self.state["therm_260_cnt"] = [10]; self.state["bar0"] = {0x20460: _enc_tsense(100 * 32, 1)}
        self.check((self.call_checked("_nv059099rm", GPU, THERM, 1, 0, OUT_WORD) & 0xFFFFFFFF) == STATUS_OK, "59099->59302 native")
        self.check(self.u32(OUT_WORD) == (100 << 8), "59099->59302 100C")
        self.check(self.state["bar0_reads"] == [0x20460], "59099->59302 bar0 read")

    def _v_tsense_decoders(self) -> None:
        # _nv059300rm
        self.reset(); self.d(OUT_WORD, SENTINEL_U32)
        self.check((self.call_checked("_nv059300rm", GPU, THERM, 2, 0, OUT_WORD) & 0xFFFFFFFF) == STATUS_INVALID_ARG, "59300 prov2")
        self.check(self.u32(OUT_WORD) == SENTINEL_U32 and self.state["bar0_reads"] == [], "59300 prov2 preserves out")
        self.check(
            self.trace == [("_nv047869rm", 0xEA75FCC, 0x1AB0000), ("_nv046745rm", 0x1AB)],
            "59300 prov2 exact trace",
        )
        for prov, cnt_hook, cnt_key, oob_idx, oob_sub, oob_line in (
            (1, "THERM_260", "therm_260_cnt", 2, 0x19B0000, 0x19B),
            (4, "THERM_278", "therm_278_cnt", 3, 0x1A30000, 0x1A3),
        ):
            self.reset(); self.d(OUT_WORD, SENTINEL_U32); self.state[cnt_key] = [oob_idx]
            self.check((self.call_checked("_nv059300rm", GPU, THERM, prov, oob_idx, OUT_WORD) & 0xFFFFFFFF) == STATUS_INVALID_ARG, f"59300 p{prov} oob")
            self.check(self.u32(OUT_WORD) == SENTINEL_U32 and self.state["bar0_reads"] == [], f"59300 p{prov} oob sentinel")
            self.check(
                self.trace == [
                    (cnt_hook, GPU, THERM),
                    ("_nv047869rm", 0xEA75FCC, oob_sub),
                    ("_nv046745rm", oob_line),
                ],
                f"59300 p{prov} oob exact trace",
            )
        # Hold sensor index constant (idx=1) and test all four bits-30:29 patterns per provider.
        idx_const = 1
        for prov, cnt_hook, cnt_key, base in (
            (1, "THERM_260", "therm_260_cnt", 0x20460),
            (4, "THERM_278", "therm_278_cnt", 0x203B8),
        ):
            off = base + idx_const * 4
            for vbits, c_32nds in ((0, 50 * 32), (1, 50 * 32), (2, -12 * 32 - 8), (3, 40 * 32 + 16)):
                reg = _enc_tsense(c_32nds, vbits)
                self.reset(); self.d(OUT_WORD, SENTINEL_U32); self.state[cnt_key] = [4]
                self.state["bar0"] = {off: reg}
                ret = self.call_checked("_nv059300rm", GPU, THERM, prov, idx_const, OUT_WORD) & 0xFFFFFFFF
                if vbits < 2:
                    self.check(ret == STATUS_INVALID_STATE, f"59300 p{prov} vb{vbits} -> 0x40")
                    self.check(self.u32(OUT_WORD) == SENTINEL_U32 and self.state["bar0_reads"] == [off], f"59300 p{prov} vb{vbits} sentinel+read")
                    self.check(
                        self.trace == [
                            (cnt_hook, GPU, THERM),
                            ("_nv053907rm", off, reg),
                            ("_nv047869rm", 0xEA75FCC, 0x1B21100, idx_const, prov),
                        ],
                        f"59300 p{prov} vb{vbits} exact trace",
                    )
                else:
                    self.check(ret == STATUS_OK, f"59300 p{prov} vb{vbits} ok")
                    self.check(struct.unpack("<i", self.rbytes(OUT_WORD, 4))[0] == c_32nds * 8, f"59300 p{prov} vb{vbits} temp")
                    self.check(self.state["bar0_reads"] == [off], f"59300 p{prov} vb{vbits} bar0 read")
                    self.check(
                        self.trace == [(cnt_hook, GPU, THERM), ("_nv053907rm", off, reg)],
                        f"59300 p{prov} vb{vbits} exact trace",
                    )

        # _nv059301rm: reads 0x200f8 BEFORE checking sensor != 0.
        reg_idx1 = _enc_tsense(70 * 32, 1)
        self.reset(); self.d(OUT_WORD, SENTINEL_U32); self.state["bar0"] = {0x200F8: reg_idx1}
        self.check((self.call_checked("_nv059301rm", GPU, THERM, 1, 1, OUT_WORD) & 0xFFFFFFFF) == STATUS_NOT_SUPPORTED, "59301 idx1 -> 0x56")
        self.check(self.state["bar0_reads"] == [0x200F8] and self.u32(OUT_WORD) == SENTINEL_U32, "59301 idx1 read+sentinel")
        self.check(
            self.trace == [("_nv053907rm", 0x200F8, reg_idx1), ("_nv047869rm", 0xEF65744, 0x1551000, 1)],
            "59301 idx1 exact trace",
        )
        # state 0 -> 0x40
        reg_st0 = _enc_tsense(60 * 32, 0)
        self.reset(); self.d(OUT_WORD, SENTINEL_U32); self.state["bar0"] = {0x200F8: reg_st0}
        self.check((self.call_checked("_nv059301rm", GPU, THERM, 1, 0, OUT_WORD) & 0xFFFFFFFF) == STATUS_INVALID_STATE, "59301 st0")
        self.check(self.state["bar0_reads"] == [0x200F8] and self.u32(OUT_WORD) == SENTINEL_U32, "59301 st0 read+sentinel")
        self.check(
            self.trace == [("_nv053907rm", 0x200F8, reg_st0), ("_nv047869rm", 0xEF65744, 0x15C1000, 0)],
            "59301 st0 exact trace",
        )
        # state 1 (silent decode, negative) & state 3 (silent decode)
        for vb, c32, exp_s32 in ((1, -5 * 32, -5 * 256), (3, 40 * 32 + 16, 40 * 256 + 128)):
            reg = _enc_tsense(c32, vb)
            self.reset(); self.state["bar0"] = {0x200F8: reg}
            self.check((self.call_checked("_nv059301rm", GPU, THERM, 1, 0, OUT_WORD) & 0xFFFFFFFF) == STATUS_OK, f"59301 st{vb}")
            self.check(struct.unpack("<i", self.rbytes(OUT_WORD, 4))[0] == exp_s32, f"59301 st{vb} val")
            self.check(self.state["bar0_reads"] == [0x200F8], f"59301 st{vb} read")
            self.check(self.trace == [("_nv053907rm", 0x200F8, reg)], f"59301 st{vb} exact trace")
        # state 2 -> warning + decode
        reg_st2 = _enc_tsense(65 * 32 + 16, 2)
        self.reset(); self.state["bar0"] = {0x200F8: reg_st2}
        self.check((self.call_checked("_nv059301rm", GPU, THERM, 1, 0, OUT_WORD) & 0xFFFFFFFF) == STATUS_OK, "59301 st2")
        self.check(self.u32(OUT_WORD) == 65 * 256 + 128 and self.state["bar0_reads"] == [0x200F8], "59301 65.5C+read")
        self.check(
            self.trace == [("_nv053907rm", 0x200F8, reg_st2), ("_nv047869rm", 0xEF65744, 0x1631000, 0)],
            "59301 st2 exact trace",
        )

        # _nv059302rm vs _nv059303rm state-2 logging at sensor index 4 vs 3, plus silent state 1.
        for sym, log_id, st2_sub, warn_at_4, oob_sub, oob_line, st0_sub in (
            ("_nv059302rm", 0xE7F6AF4, 0xEE1000, True, 0xE00000, 0xE0, 0xE71000),
            ("_nv059303rm", 0xEAB6531, 0x1611000, False, 0x14B0000, 0x14B, 0x1521000),
        ):
            reg4 = _enc_tsense(55 * 32, 2)
            self.reset(); self.state["therm_260_cnt"] = [10]; self.state["bar0"] = {0x20470: reg4}
            self.check((self.call_checked(sym, GPU, THERM, 1, 4, OUT_WORD) & 0xFFFFFFFF) == STATUS_OK, f"{sym} idx4 st2")
            self.check(self.u32(OUT_WORD) == 55 * 256 and self.state["bar0_reads"] == [0x20470], f"{sym} idx4 55C+read")
            exp_idx4 = [("THERM_260", GPU, THERM), ("_nv053907rm", 0x20470, reg4)]
            if warn_at_4:
                exp_idx4.append(("_nv047869rm", log_id, st2_sub, 4))
            self.check(self.trace == exp_idx4, f"{sym} idx4 exact trace")

            reg3 = _enc_tsense(54 * 32, 2)
            self.reset(); self.d(OUT_WORD, SENTINEL_U32); self.state["therm_260_cnt"] = [10]; self.state["bar0"] = {0x2046C: reg3}
            self.check((self.call_checked(sym, GPU, THERM, 1, 3, OUT_WORD) & 0xFFFFFFFF) == STATUS_OK, f"{sym} idx3 st2")
            self.check(self.u32(OUT_WORD) == 54 * 256 and self.state["bar0_reads"] == [0x2046C], f"{sym} idx3 54C+read")
            self.check(
                self.trace == [
                    ("THERM_260", GPU, THERM),
                    ("_nv053907rm", 0x2046C, reg3),
                    ("_nv047869rm", log_id, st2_sub, 3),
                ],
                f"{sym} idx3 exact trace",
            )

            reg1 = _enc_tsense(48 * 32, 1)
            self.reset(); self.state["therm_260_cnt"] = [10]; self.state["bar0"] = {0x20460: reg1}
            self.check((self.call_checked(sym, GPU, THERM, 1, 0, OUT_WORD) & 0xFFFFFFFF) == STATUS_OK, f"{sym} st1")
            self.check(self.u32(OUT_WORD) == 48 * 256, f"{sym} st1 val")
            self.check(
                self.trace == [("THERM_260", GPU, THERM), ("_nv053907rm", 0x20460, reg1)],
                f"{sym} st1 exact trace",
            )

            self.reset(); self.d(OUT_WORD, SENTINEL_U32); self.state["therm_260_cnt"] = [3]
            self.check((self.call_checked(sym, GPU, THERM, 1, 3, OUT_WORD) & 0xFFFFFFFF) == STATUS_INVALID_ARG, f"{sym} oob")
            self.check(self.u32(OUT_WORD) == SENTINEL_U32 and self.state["bar0_reads"] == [], f"{sym} oob sentinel")
            self.check(
                self.trace == [
                    ("THERM_260", GPU, THERM),
                    ("_nv047869rm", log_id, oob_sub),
                    ("_nv046745rm", oob_line),
                ],
                f"{sym} oob exact trace",
            )

            reg0 = _enc_tsense(50 * 32, 0)
            self.reset(); self.d(OUT_WORD, SENTINEL_U32); self.state["therm_260_cnt"] = [10]; self.state["bar0"] = {0x20460: reg0}
            self.check((self.call_checked(sym, GPU, THERM, 1, 0, OUT_WORD) & 0xFFFFFFFF) == STATUS_INVALID_STATE, f"{sym} st0")
            self.check(self.u32(OUT_WORD) == SENTINEL_U32 and self.state["bar0_reads"] == [0x20460], f"{sym} st0 sentinel+read")
            self.check(
                self.trace == [
                    ("THERM_260", GPU, THERM),
                    ("_nv053907rm", 0x20460, reg0),
                    ("_nv047869rm", log_id, st0_sub, 0),
                ],
                f"{sym} st0 exact trace",
            )

    def _v_nv060790(self) -> None:
        self.reset(); self.b(PMGR + 0x152, 1); self.d(PMGR + 0xAE0, SENTINEL_U32)
        self.check((self.call_checked("_nv060790rm", GPU, PMGR, PKT) & 0xFFFFFFFF) == STATUS_NOT_SUPPORTED, "790 dis")
        self.check(self.u32(PMGR + 0xAE0) == SENTINEL_U32 and self.trace == [], "790 dis untouched")

        self.reset()
        self.check((self.call_checked("_nv060790rm", GPU, PMGR, 0) & 0xFFFFFFFF) == STATUS_INVALID_PTR, "790 null")
        self.check(self.trace == [("_nv047869rm", 0xE267DCB, 0x9D0000), ("_nv046745rm", 0x9D)], "790 null exact log")

        self.reset(); self.b(PKT, 10)
        self.check((self.call_checked("_nv060790rm", GPU, PMGR, PKT) & 0xFFFFFFFF) == STATUS_INVALID_ARG, "790 idx10")
        self.check(self.trace == [("_nv047869rm", 0xE267DCB, 0x9E0000), ("_nv046745rm", 0x9E)], "790 idx10 exact log")

        self.reset(); self.b(PKT, 0); self.b(PKT + 8, 3)
        self.check((self.call_checked("_nv060790rm", GPU, PMGR, PKT) & 0xFFFFFFFF) == STATUS_INVALID_ARG, "790 mode3")
        self.check(self.trace == [("_nv047869rm", 0xE267DCB, 0xA00000), ("_nv046745rm", 0xA0)], "790 mode3 exact log")

        # Mask boundaries for 0x3fc (2..=9 -> _nv050825rm) and 0x3f0 (4..=9 -> _nv050797rm).
        for idx, want_825, want_797 in ((0, False, False), (1, False, False), (2, True, False), (3, True, False), (4, True, True), (9, True, True)):
            self.reset(); self.d(PMGR + 0xAE0, 0x3FF); self.d(PMGR + 0xAE4, 0x3FF)
            raw = bytearray(range(16)); raw[0] = idx; raw[8] = 0
            self.cpu.mem_write(PKT, bytes(raw)); self.state["nv060793_ret"] = [0]
            self.check((self.call_checked("_nv060790rm", GPU, PMGR, PKT) & 0xFFFFFFFF) == STATUS_OK, f"790 idx{idx} m0")
            exp_mask = 0x3FF & ~(1 << idx)
            self.check((self.u32(PMGR + 0xAE0), self.u32(PMGR + 0xAE4)) == (exp_mask, exp_mask), f"790 idx{idx} masks")
            self.check(self.rbytes(PMGR + 0xB18 + idx * 0x10, 16) == bytes(raw), f"790 idx{idx} copy")
            exp_trace = [("_nv060793rm", GPU, PMGR, 0, 1)]
            if want_825:
                exp_trace.append(("_nv050825rm", GPU, PERF_BASE))
            if want_797:
                exp_trace.append(("_nv050797rm", GPU, PERF_BASE))
            self.check(self.trace == exp_trace, f"790 idx{idx} exact trace")

        # Mode 2 with _nv060920rm returning 1 vs 0 updates +0xae4.
        for ret920, exp_ae4 in ((1, 0x10), (0, 0x00)):
            self.reset(); self.d(PMGR + 0xAE0, 0); self.d(PMGR + 0xAE4, 0x10 if ret920 == 0 else 0)
            self.b(PKT, 4); self.b(PKT + 8, 2); self.b(PKT + 9, 0x33)
            self.state.update({"nv060920_ret": [ret920], "nv060793_ret": [0]})
            self.check((self.call_checked("_nv060790rm", GPU, PMGR, PKT) & 0xFFFFFFFF) == STATUS_OK, f"790 idx4 m2 {ret920}")
            self.check((self.u32(PMGR + 0xAE0), self.u32(PMGR + 0xAE4)) == (0x10, exp_ae4), f"790 idx4 masks {ret920}")
            self.check(
                self.trace == [
                    ("_nv060920rm", GPU, PMGR, 0x33),
                    ("_nv060793rm", GPU, PMGR, 0, 1),
                    ("_nv050825rm", GPU, PERF_BASE),
                    ("_nv050797rm", GPU, PERF_BASE),
                ],
                f"790 idx4 m2 {ret920} exact trace",
            )

    def run(self) -> int:
        self._v_nv058425()
        self._v_nv058506()
        self._v_nv058570()
        self._v_nv058605()
        self._v_nv058606()
        self._v_nv058684()
        self._v_stubs_and_therm()
        self._v_tsense_decoders()
        self._v_nv060790()
        self._assert_entered()
        return self.checks


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, help="Path to stock 580.178.04 nv-kernel.o_binary")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 when binary is missing")
    args = parser.parse_args()

    binary = args.binary if args.binary is not None else resolve_580_binary()
    if not binary.is_file():
        if args.skip_if_missing:
            print(f"SKIP: stock 580.178.04 binary not found: {binary}")
            return 0
        raise SystemExit(f"reference 580.178.04 binary not found: {binary}")
    verify_580_binary(binary)
    checks = ThermalPowerOracle(binary).run()
    print(f"OK: {checks} thermal_power helper binary oracle checks passed ({len(ROOTS)} functions)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
