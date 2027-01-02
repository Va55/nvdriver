#!/usr/bin/env python3
"""Unicorn binary oracle for 15 stock 580.178.04 PMU/PMGR helpers in pmu_pmgr.rs.

Executes original `nv-kernel.o_binary` machine code under Unicorn (read-only) with
BAR0 register I/O, HAL/vtable slots, and external helper calls stubbed, verifying
return values, struct mutations, MMIO accesses, and unified ordered event traces.
Does not read, compile, or execute any Rust source code, and touches no hardware.

Covered symbols (15 of 16 previously uncovered symbols in `src/nvidia/src/gpu/pmu_pmgr.rs`):
  - _nv014883rm (0x85be50,  840 B): utilization query (PMU dispatch & SW idle-counter mean)
  - _nv017939rm (0x942da0,  277 B): BOARDOBJGRP_E32 header export + objMask copy
  - _nv017941rm (0x940eb0,  210 B): BOARDOBJGRP header byte copy & objSlots=hi+1
  - _nv050374rm (0x8ec980,  360 B): idle counter mask word 0 (0x280000 for flag 0x200)
  - _nv050376rm (0x8f14a0,  360 B): idle counter mask word 0 (0x380000 for flag 0x200)
  - _nv050377rm (0x8f2af0,  105 B): idle counter mask word 1 (0x10aa34+8*i = 0x700000)
  - _nv050379rm (0x8f4110,  105 B): idle counter mask word 2 (0x10a840+4*i = 0x7)
  - _nv050454rm (0x8f2aa0,   45 B): GV100 NVENC flag-to-idle-mask mapping (leaf)
  - _nv050822rm (0x8ec540, 1009 B): GV100 idle counter slot assignment
  - _nv050960rm (0x8ece60,  600 B): idle counter sample, scale, EMA smoothing, reset
  - _nv051622rm (0x94efd0,  390 B): PMU RPC PWR_MONITOR_GET_STATUS (unit 0x18, fn 0x08, 0x294 B)
  - _nv051627rm (0x94ea90,  382 B): PMU RPC PMGR_LOAD (unit 0x18, fn 0x02, 0x14 B)
  - _nv053437rm (0x953a50,  821 B): PWR_POLICY group PMU init (class 0x27, off 0x132b0)
  - _nv053467rm (0x954cc0,  493 B): PWR_EQUATION group PMU init (class 0x26, off 0x1b0d0)
  - _nv053485rm (0x95bc20,  794 B): PWR_CHANNEL group PMU init (class 0x29, off 0x1bcf0)

Deferred:
  - _nv051697rm (0x955250, 1835 B): PWR_DEVICE group PMU init (20 callees, 12 extra relocs)

Every check runs identically under `python3`, `python3 -O`, and `python3 -OO`
(no bare `assert`).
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
(
    OBJ, GPU, PMU, PMGR, SLI, ENG_2058, ENG_2270,
    PMU_SUB, PMGR_SUB, ENTRIES, OUTBUF, INBUF, GRP_PTR, EXPORT_OBJ,
) = (DATA + 0x4000 * i for i in range(14))
PERF = DATA + 0x40000
DATA_MAP_SIZE, STACK_MAP_SIZE = 0xE0000, 0x20000
INDIRECT_RAX = STUBS
STUB_NAMES = ("GPU_128", "PERF_168", "PERF_1C0", "PERF_228", "PERF_250", "ENG_2E0", "ENG_208")
STUB_ADDRS = {name: STUBS + 0x20 + 0x10 * i for i, name in enumerate(STUB_NAMES)}

EXPECTED_SYMBOLS = {
    "_nv014883rm": (0x85BE50, 840), "_nv017939rm": (0x942DA0, 277), "_nv017941rm": (0x940EB0, 210),
    "_nv050374rm": (0x8EC980, 360), "_nv050376rm": (0x8F14A0, 360), "_nv050377rm": (0x8F2AF0, 105),
    "_nv050379rm": (0x8F4110, 105), "_nv050454rm": (0x8F2AA0, 45), "_nv050822rm": (0x8EC540, 1009),
    "_nv050960rm": (0x8ECE60, 600), "_nv051622rm": (0x94EFD0, 390), "_nv051627rm": (0x94EA90, 382),
    "_nv053437rm": (0x953A50, 821), "_nv053467rm": (0x954CC0, 493), "_nv053485rm": (0x95BC20, 794),
}
COLD_SYMS = ("_nv053437rm.cold", "_nv053467rm.cold", "_nv053485rm.cold")
ROOTS = tuple(EXPECTED_SYMBOLS.keys())
HOOKED_SYMS = (
    "_nv015099rm", "_nv015227rm", "_nv017905rm", "_nv017916rm", "_nv017931rm",
    "_nv018024rm", "_nv018053rm", "_nv041837rm", "_nv046744rm", "_nv046745rm",
    "_nv046747rm", "_nv047869rm", "_nv050707rm", "_nv050709rm", "_nv050710rm",
    "_nv051709rm", "_nv052461rm", "_nv052705rm", "_nv053435rm", "_nv053438rm",
    "_nv053439rm", "_nv053465rm", "_nv053468rm", "_nv053469rm", "_nv053483rm",
    "_nv053486rm", "_nv053487rm", "_nv053907rm", "_nv053912rm",
)
ALLOWED_DATA_SYMS = ("_nv053398rm", "_nv053432rm", "_nv053444rm", "_nv053492rm")
STATUS_OK, STATUS_INVALID_ARG, STATUS_INVALID_DATA = 0x00, 0x1F, 0x3D
STATUS_INVALID_STATE, STATUS_NOT_SUPPORTED, STATUS_GENERIC = 0x40, 0x56, 0xFFFF
ENG_DESC_ALL = (0xD334DF00, 0x174E2100, 0xE97B6C00, 0x8F99E100)


class PmuPmgrOracle:
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64, Uc
        from unicorn.x86_const import (
            UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_R12, UC_X86_REG_R13, UC_X86_REG_R14,
            UC_X86_REG_R15, UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RBX, UC_X86_REG_RCX,
            UC_X86_REG_RDI, UC_X86_REG_RDX, UC_X86_REG_RIP, UC_X86_REG_RSI, UC_X86_REG_RSP,
        )

        self._rax, self._rbp, self._rsp, self._rip = UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RSP, UC_X86_REG_RIP
        self._saved_regs = (UC_X86_REG_RBX, UC_X86_REG_R12, UC_X86_REG_R13, UC_X86_REG_R14, UC_X86_REG_R15)
        self.arg_regs = (UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX, UC_X86_REG_RCX, UC_X86_REG_R8, UC_X86_REG_R9)
        self.checks = 0
        self.trace: list[tuple] = []
        self.regs: dict[int, int] = {}
        self.state: dict[str, object] = {}
        self.hit_cold = False

        if not set(ROOTS).isdisjoint(HOOKED_SYMS + COLD_SYMS):
            raise RuntimeError("ROOTS must be disjoint from HOOKED_SYMS and COLD_SYMS")

        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            symtab = elf.get_section_by_name(".symtab")
            text_sec = elf.get_section_by_name(".text")
            rodata_sec = elf.get_section_by_name(".rodata")
            rela_sec = elf.get_section_by_name(".rela.text")
            if None in (symtab, text_sec, rodata_sec, rela_sec):
                raise RuntimeError("missing required ELF section (.symtab/.text/.rodata/.rela.text)")
            all_syms = list(symtab.iter_symbols())
            text = bytearray(text_sec.data())
            rodata = rodata_sec.data()
            text_idx = elf.get_section_index(".text")
            rodata_idx = elf.get_section_index(".rodata")
            relas = sorted((r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"]) for r in rela_sec.iter_relocations())

        grouped: dict[str, list] = {}
        entries: dict[int, str] = {}
        for sym in all_syms:
            if sym.name:
                grouped.setdefault(sym.name, []).append(sym)
                if sym["st_shndx"] == text_idx and sym["st_size"]:
                    val = sym["st_value"]
                    if val in entries and entries[val] != sym.name:
                        raise RuntimeError(f"duplicate .text entry at {val:#x}: {entries[val]!r} vs {sym.name!r}")
                    entries[val] = sym.name
        self.by_name: dict[str, object] = {}
        for name in ROOTS + HOOKED_SYMS + COLD_SYMS + ALLOWED_DATA_SYMS:
            matches = grouped.get(name, [])
            if len(matches) != 1 or matches[0]["st_shndx"] != text_idx:
                raise RuntimeError(f"expected unique .text symbol {name}, found {len(matches)}")
            self.by_name[name] = matches[0]
        for name, (exp_off, exp_size) in EXPECTED_SYMBOLS.items():
            sym = self.by_name[name]
            if (sym["st_value"], sym["st_size"]) != (exp_off, exp_size):
                raise RuntimeError(f"{name} mismatch: ({sym['st_value']:#x}, {sym['st_size']})")

        rela_offs = [r[0] for r in relas]
        patched = 0
        for name in ROOTS:
            sym = self.by_name[name]
            start, size = sym["st_value"], sym["st_size"]
            for off, kind, sym_idx, addend in relas[bisect.bisect_left(rela_offs, start):bisect.bisect_left(rela_offs, start + size)]:
                if not (start <= off and off + 4 <= start + size):
                    raise RuntimeError(f"reloc out of bounds in {name}: {off:#x}")
                target = all_syms[sym_idx]
                sh = target["st_shndx"]
                if target.name == "__x86_indirect_thunk_rax":
                    addr = INDIRECT_RAX
                elif sh == rodata_idx:
                    addr = RODATA + target["st_value"]
                elif sh == text_idx:
                    addr = TEXT + target["st_value"]
                    is_call_or_jmp = kind in (2, 4) and off > start and (
                        text[off - 1] in (0xE8, 0xE9)
                        or (off - start >= 2 and text[off - 2] == 0x0F and 0x80 <= text[off - 1] <= 0x8F)
                    )
                    if is_call_or_jmp:
                        callee = entries.get(target["st_value"] + addend + 4)
                        if callee is None or callee not in HOOKED_SYMS + COLD_SYMS + ROOTS:
                            raise RuntimeError(f"unexpected callee {callee!r} from {name}+0x{off - start:x}")
                    elif target.name not in ALLOWED_DATA_SYMS:
                        raise RuntimeError(f"unexpected .text data reloc {target.name!r} from {name}+0x{off - start:x}")
                else:
                    raise RuntimeError(f"unsupported reloc section {sh!r} ({target.name!r}) in {name}+0x{off - start:x}")
                value = addr + addend - (TEXT + off if kind in (2, 4) else 0)
                if kind not in (2, 4, 11) or not (-(1 << 31) <= value < (1 << 31)):
                    raise RuntimeError(f"bad reloc (kind={kind}, val={value:#x}) in {name}+0x{off - start:x}")
                struct.pack_into("<i", text, off, value)
                patched += 1
        if patched == 0:
            raise RuntimeError("no relocations were patched")

        self.uc = Uc(UC_ARCH_X86, UC_MODE_64)
        for base, size in ((TEXT, (len(text) + 4095) & ~4095), (RODATA, (len(rodata) + 4095) & ~4095), (DATA, DATA_MAP_SIZE), (STACK, STACK_MAP_SIZE), (STOP, 0x1000), (STUBS, 0x1000)):
            self.uc.mem_map(base, size)
        self.uc.mem_write(TEXT, bytes(text))
        self.uc.mem_write(RODATA, rodata)
        self.uc.hook_add(UC_HOOK_CODE, lambda e, _a, _s, _u: e.reg_write(self._rip, e.reg_read(self._rax)), begin=INDIRECT_RAX, end=INDIRECT_RAX)
        for sym_name in HOOKED_SYMS:
            entry = TEXT + self.by_name[sym_name]["st_value"]
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(sym_name), begin=entry, end=entry)
        for cold_name in COLD_SYMS:
            entry = TEXT + self.by_name[cold_name]["st_value"]
            self.uc.hook_add(UC_HOOK_CODE, self._make_cold_hook(cold_name), begin=entry, end=entry)
        for stub_name, addr in STUB_ADDRS.items():
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(stub_name), begin=addr, end=addr)

    def _make_cold_hook(self, name: str) -> Callable:
        def handler(emu, _a, _s, _u) -> None:
            self.hit_cold = True
            self.trace.append(("cold_null_deref", name))
            emu.reg_write(self._rip, STOP)
            emu.emu_stop()
        return handler

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        ret = struct.unpack("<Q", emu.mem_read(rsp, 8))[0]
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, ret)

    def _dispatch_hook(self, name: str, emu, args: list[int], rsp: int) -> int:
        if name == "_nv053907rm":
            off = args[3] & 0xFFFFFFFF
            self.check(args[0] == GPU + 0x4120 and args[1] == 0 and args[2] == 0, f"rd32 target {args[:4]}")
            val = self.regs.get(off, 0)
            self.trace.append(("r", off, val))
            return val
        if name == "_nv053912rm":
            off, val = args[3] & 0xFFFFFFFF, args[4] & 0xFFFFFFFF
            self.check(args[0] == GPU + 0x4120 and args[1] == 0 and args[2] == 0, f"wr32 target {args[:5]}")
            self.trace.append(("w", off, val))
            self.regs[off] = val
            return 0
        if name == "_nv052705rm":
            n = args[2] & 0xFFFFFFFF
            self.check(n <= 0x400, f"memset size too large: {n:#x}")
            emu.mem_write(args[0], bytes([args[1] & 0xFF]) * n)
            self.trace.append(("memset", args[1] & 0xFF, n))
            return args[0]
        if name == "_nv052461rm":
            size = args[3] & 0xFFFFFFFF
            self.check(size >= 0x14, f"rpc size too small: {size:#x}")
            req = bytes(emu.mem_read(args[2], size))
            self.check(req[0x03:0x10] == b"\x00" * 13 and args[4] == 0 and args[5] == 0, f"rpc hdr/args unexpected: {req[:0x10].hex()} {args[4:6]}")
            s0 = struct.unpack("<Q", emu.mem_read(rsp + 8, 8))[0]
            self.trace.append(("rpc", args[1], size, req[:3].hex(), struct.unpack_from("<I", req, 0x10)[0], s0))
            reply = self.state.get("rpc_reply")
            if reply is not None:
                self.check(isinstance(reply, bytes) and len(reply) == size, f"rpc_reply length mismatch: expected {size}")
                emu.mem_write(args[2], reply)
            return int(self.state.get("rpc_ret", 0))
        if name == "_nv017931rm":
            s_off, s_extra = struct.unpack("<QQ", emu.mem_read(rsp + 8, 16))
            self.trace.append(("grp_init", args[0], args[1], args[2], args[3] & 0xFFFFFFFF, args[4] & 0xFFFFFFFF, args[5] & 0xFFFFFFFF, s_off, s_extra))
            if "grp_init_rets" in self.state:
                rets = self.state["grp_init_rets"]
                self.check(isinstance(rets, list) and bool(rets), "grp_init_rets exhausted")
                return int(rets.pop(0))
            return 0
        if name == "_nv018024rm":
            self.trace.append(("nv018024", args[0]))
            return int(self.state.get("hdr_ptr", EXPORT_OBJ))
        if name == "_nv018053rm":
            ret = int(self.state.get("nv018053_ret", 0))
            self.trace.append(("nv018053", args[0], args[1] & 0xFFFF, args[2]))
            if ret == 0:
                self.wd(args[2], int(self.state.get("export_mask", 0)))
            return ret
        if name in ("_nv050707rm", "_nv050709rm"):
            self.check(args[2] != 0, f"{name} null out ptr")
            self.trace.append((name, args[0], args[1], args[2]))
            self.wd(args[2], int(self.state.get("pmu_util_val", 0)))
            return int(self.state.get("pmu_util_ret", 0))
        if name == "_nv050710rm":
            val = int(self.state.get("pmu_util_val", 0))
            self.trace.append((name, args[2], args[3]))
            if args[2]:
                self.wd(args[2], val)
            if args[3]:
                self.wd(args[3], val)
            return int(self.state.get("pmu_util_ret", 0))
        if name in ("_nv053435rm", "_nv053465rm", "_nv053483rm"):
            self.trace.append((name, args[0], args[1] & 0xFFFFFFFF))
            return int(self.state.get("cast_ptr", args[0]))
        if name == "GPU_128":
            desc = args[1] & 0xFFFFFFFF
            self.trace.append(("gpu_128", desc))
            return int(self.state.get("gpu_128_map", {}).get(desc, 0))
        if name == "PERF_228":
            arg = args[2] & 0xFFFFFFFF
            self.trace.append(("perf_228", arg))
            m = self.state.get("perf_228_map")
            return int(m.get(arg, 0)) if isinstance(m, dict) else int(self.state.get("perf_228_ret", 0))
        if name in ("_nv047869rm", "_nv046744rm", "_nv046745rm", "_nv046747rm"):
            if name == "_nv047869rm":
                tag = args[1] & 0xFFFFFFFF
                d2 = args[2] & 0xFFFFFFFF if ((tag >> 12) & 0xF) else 0
                self.trace.append(("diag", name, args[0] & 0xFFFFFFFF, tag, d2))
            elif name == "_nv046747rm":
                self.trace.append(("diag", name, args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            else:
                self.trace.append(("diag", name, args[0] & 0xFFFFFFFF))
            return 0
        simple = {
            "_nv015099rm": (("nv015099",), None), "_nv015227rm": (("nv015227",), "nv015227_ret"),
            "_nv017905rm": (("nv017905", args[0]), "nv017905_ret"),
            "_nv017916rm": (("nv017916", args[0], args[1]), "nv017916_ret"),
            "_nv041837rm": (("nv041837", args[1]), "nv041837_ret"),
            "_nv051709rm": (("nv051709",), "nv051709_ret"),
            "_nv053438rm": (("nv053438",), "validate_ret"), "_nv053439rm": (("nv053439",), "post_ret"),
            "_nv053468rm": (("nv053468",), "validate_ret"), "_nv053469rm": (("nv053469",), "post_ret"),
            "_nv053486rm": (("nv053486",), "validate_ret"), "_nv053487rm": (("nv053487",), "post_ret"),
            "PERF_168": (("perf_168",), "perf_168_ret"),
            "PERF_1C0": (("perf_1c0", args[2] & 0xFFFFFFFF), None),
            "PERF_250": (("perf_250", args[2] & 0xFFFFFFFF), "perf_250_ret"),
            "ENG_2E0": (("eng_2e0",), "eng_2e0_ret"),
            "ENG_208": (("eng_208",), "eng_208_ret"),
        }
        if name in simple:
            ev, key = simple[name]
            self.trace.append(ev)
            return int(self.state.get(key, 0)) if key else 0
        raise RuntimeError(f"unhandled hook {name}")

    def _make_hook(self, name: str) -> Callable:
        return lambda e, _a, _s, _u: self._leave(e, self._dispatch_hook(name, e, [e.reg_read(r) for r in self.arg_regs], e.reg_read(self._rsp)))

    def wq(self, a: int, v: int) -> None: self.uc.mem_write(a, struct.pack("<Q", v & 0xFFFFFFFFFFFFFFFF))
    def wd(self, a: int, v: int) -> None: self.uc.mem_write(a, struct.pack("<I", v & 0xFFFFFFFF))
    def ww(self, a: int, v: int) -> None: self.uc.mem_write(a, struct.pack("<H", v & 0xFFFF))
    def wb(self, a: int, v: int) -> None: self.uc.mem_write(a, bytes([v & 0xFF]))
    def rq(self, a: int) -> int: return struct.unpack("<Q", self.uc.mem_read(a, 8))[0]
    def rd(self, a: int) -> int: return struct.unpack("<I", self.uc.mem_read(a, 4))[0]
    def rw(self, a: int) -> int: return struct.unpack("<H", self.uc.mem_read(a, 2))[0]
    def rb(self, a: int) -> int: return self.uc.mem_read(a, 1)[0]

    def reset(self) -> None:
        self.trace.clear()
        self.regs.clear()
        self.state.clear()
        self.hit_cold = False
        self.uc.mem_write(DATA, b"\x00" * DATA_MAP_SIZE)
        self.uc.mem_write(STACK, b"\x00" * STACK_MAP_SIZE)
        for addr, val in (
            (OBJ + 0x158, PMU_SUB), (PMU_SUB + 0xE0, GPU),
            (GPU + 0x128, STUB_ADDRS["GPU_128"]), (GPU + 0x2058, ENG_2058),
            (GPU + 0x2068, PERF), (GPU + 0x2120, PMU), (GPU + 0x2270, ENG_2270),
            (PERF + 0x168, STUB_ADDRS["PERF_168"]), (PERF + 0x1C0, STUB_ADDRS["PERF_1C0"]),
            (PERF + 0x228, STUB_ADDRS["PERF_228"]), (PERF + 0x250, STUB_ADDRS["PERF_250"]),
            (PERF + 0x8E188, ENTRIES), (PMU + 0xF68, 0xCAFEBABE),
            (PMGR + 0x5B0, PMGR_SUB), (ENG_2058 + 0x2E0, STUB_ADDRS["ENG_2E0"]),
            (ENG_2270 + 0x208, STUB_ADDRS["ENG_208"]), (GRP_PTR, EXPORT_OBJ),
        ):
            self.wq(addr, val)

    def call(self, name: str, *args: int, allow_cold: bool = False) -> int:
        for i, reg in enumerate(self.arg_regs):
            self.uc.reg_write(reg, args[i] if i < len(args) else 0)
        self.uc.reg_write(self._rax, 0)
        rsp, rbp = STACK + 0x1FFC8, STACK + 0x10000
        saved_before = {r: 0xA5A50000 + i for i, r in enumerate(self._saved_regs)}
        for r, v in saved_before.items():
            self.uc.reg_write(r, v)
        self.uc.reg_write(self._rsp, rsp)
        self.uc.reg_write(self._rbp, rbp)
        self.uc.mem_write(rsp, struct.pack("<Q", STOP))
        self.uc.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=200000)
        if self.hit_cold:
            self.check(allow_cold, f"{name} hit cold path unexpectedly")
            return -1
        self.check(self.uc.reg_read(self._rip) == STOP, f"{name} rip != STOP")
        self.check(self.uc.reg_read(self._rsp) == rsp + 8, f"{name} rsp imbalance")
        self.check(self.uc.reg_read(self._rbp) == rbp, f"{name} rbp imbalance")
        for r, v in saved_before.items():
            self.check(self.uc.reg_read(r) == v, f"{name} clobbered callee-saved reg")
        return self.uc.reg_read(self._rax) & 0xFFFFFFFFFFFFFFFF

    def check(self, cond: bool, msg: str) -> None:
        if not cond:
            raise RuntimeError(f"FAIL: {msg}")
        self.checks += 1

    def run_all(self) -> int:
        # Negative self-probe: verify check() raises instead of being stripped under -O/-OO.
        saved_checks, raised = self.checks, False
        try:
            self.check(False, "self-probe")
        except RuntimeError:
            raised = True
        self.checks = saved_checks
        if not raised:
            raise RuntimeError("check() failed to raise on False")
        for fn in (
            self._verify_nvenc_mask, self._verify_idle_mask_setters, self._verify_idle_sample,
            self._verify_idle_assign, self._verify_util_query, self._verify_hdr_export,
            self._verify_pmgr_load_rpc, self._verify_pwr_monitor_rpc, self._verify_pwr_grp_inits,
        ):
            fn()
        return self.checks

    def _verify_nvenc_mask(self) -> None:
        for flags, exp in (
            (0x0, 0x0), (0x100, 0x20000), (0x800, 0x400000), (0x1000, 0x8000),
            (0x1900, 0x428000), (0xFFFFE6FF, 0x0),
        ):
            self.reset()
            got = self.call("_nv050454rm", GPU, PERF, flags)
            self.check(got == exp and not self.trace, f"_nv050454rm({flags:#x})={got:#x}")

    def _verify_idle_mask_setters(self) -> None:
        for fn, bit200 in (("_nv050374rm", 0x280000), ("_nv050376rm", 0x380000)):
            self.reset(); self.wd(ENTRIES + 0x20, 0)
            self.check(self.call(fn, GPU, PERF, 1) == 0 and not self.trace, f"{fn} zero skips write")
            self.reset(); self.wd(ENTRIES + 0x20, 0x74E); self.state["perf_250_ret"] = 0x20000
            exp = 0x10 | 0x20 | 0x20000 | 0x01 | bit200 | 0x80 | 0x20000000
            self.check(self.call(fn, GPU, PERF, 1) == 0 and self.trace == [("perf_250", 0x74E), ("w", 0x10A514, exp)], f"{fn} all flags: {self.trace}")
            self.reset(); self.wd(ENTRIES + 0x40, 0xB0)
            self.check(self.call(fn, GPU, PERF, 2) == 0, f"{fn} warn ok")
            mod = 0xEF03A7A if fn == "_nv050374rm" else 0xE799F5F
            base_l = 0x3AB if fn == "_nv050374rm" else 0x97
            self.check(self.trace == [
                ("diag", "_nv047869rm", mod, base_l << 16, 0), ("diag", "_nv046745rm", base_l),
                ("diag", "_nv047869rm", mod, (base_l + 1) << 16, 0), ("diag", "_nv046745rm", base_l + 1),
                ("diag", "_nv047869rm", mod, (base_l + 2) << 16, 0), ("diag", "_nv046745rm", base_l + 2),
            ], f"{fn} warn trace: {self.trace}")

        self.reset(); self.wd(ENTRIES + 3 * 0x20, 0x202)
        self.check(self.call("_nv050377rm", GPU, PERF, 3) == 0 and self.trace == [("w", 0x10A534, 0x380001), ("w", 0x10AA4C, 0x700000)], f"_nv050377rm: {self.trace}")
        self.reset(); self.wd(ENTRIES + 3 * 0x20, 0x202)
        self.check(self.call("_nv050379rm", GPU, PERF, 3) == 0 and self.trace == [("w", 0x10A534, 0x380001), ("w", 0x10AA4C, 0x700000), ("w", 0x10A84C, 0x7)], f"chain: {self.trace}")
        self.reset(); self.wd(ENTRIES + 2 * 0x20, 0x04)
        self.check(self.call("_nv050379rm", GPU, PERF, 2) == 0 and self.trace == [("w", 0x10A524, 0x80)], f"fb-only: {self.trace}")

    def _verify_idle_sample(self) -> None:
        self.reset(); self.wq(PERF + 0x8E188, 0); self.state["perf_168_ret"] = 0
        self.check(self.call("_nv050960rm", GPU, PERF) == STATUS_GENERIC, "n=0 returns 0xffff")
        self.check(self.trace == [
            ("diag", "_nv047869rm", 0xEF03A7A, 0x50F0000, 0), ("diag", "_nv046745rm", 0x50F),
            ("diag", "_nv047869rm", 0xEF03A7A, 0x5160000, 0), ("diag", "_nv046745rm", 0x516),
            ("perf_168",), ("nv015099",),
        ], f"null/0 trace: {self.trace}")

        # 4 counters: 0=ref (denom=10_000, clamped), 1=div0 (denom_entry=0), 2=EMA on (90,prev=60 -> 70), 3=EMA off (87).
        self.reset(); self.wb(PERF + 0x8E100, 0x02)
        self.state.update({"perf_168_ret": 4, "perf_228_map": {1: 0, 2: 1, 3: 0}})
        for i, (fl, tag, m, d, prev) in enumerate((
            (0x01, 1, 1, 1, 0), (0x02, 1, 1, 0, 99), (0x04, 2, 3, 2, 60), (0x08, 3, 1, 1, 10),
        )):
            base = ENTRIES + i * 0x20
            self.wd(base, fl); self.wd(base + 4, tag); self.wd(base + 0x14, m); self.wd(base + 0x18, d); self.wd(base + 0x1C, prev)
        self.regs.update({0x10A508: 0x80000000 | 1_000_000, 0x10A518: 500_000, 0x10A528: 600_000, 0x10A538: 870_000})
        self.check(self.call("_nv050960rm", GPU, PERF) == STATUS_OK, "sample ok")
        self.check((self.rd(ENTRIES + 0x10), self.rd(ENTRIES + 0x1C), self.rd(ENTRIES + 0x3C), self.rd(ENTRIES + 0x5C), self.rd(ENTRIES + 0x7C)) == (1_000_000, 100, 0, 70, 87), "sample values")
        self.check(self.trace == [
            ("perf_168",),
            ("r", 0x10A508, 0x800F4240), ("r", 0x10A518, 500_000), ("r", 0x10A528, 600_000), ("r", 0x10A538, 870_000),
            ("perf_228", 1), ("perf_228", 1), ("perf_228", 2), ("perf_228", 3),
            ("nv015099",),
            ("w", 0x10A508, 0x80000000), ("w", 0x10A518, 0x80000000), ("w", 0x10A528, 0x80000000), ("w", 0x10A538, 0x80000000),
        ], f"sample trace: {self.trace}")

        # denom==0 returns 0xffff after resetting counter 0.
        self.reset(); self.wb(PERF + 0x8E100, 0x02); self.state["perf_168_ret"] = 1
        self.wd(ENTRIES, 0x01); self.wd(ENTRIES + 4, 1); self.wd(ENTRIES + 0x14, 5); self.wd(ENTRIES + 0x18, 1); self.regs[0x10A508] = 99
        self.check(self.call("_nv050960rm", GPU, PERF) == STATUS_GENERIC and self.rd(ENTRIES + 0x1C) == 0, "denom=0 -> 0xffff")
        self.check(self.trace == [("perf_168",), ("r", 0x10A508, 99), ("perf_228", 1), ("nv015099",), ("w", 0x10A508, 0x80000000)], f"denom=0 trace: {self.trace}")

    def _verify_idle_assign(self) -> None:
        self.reset()
        self.wb(ENG_2058 + 0x7EF, 1); self.wb(PERF + 0x36A, 1); self.wb(PMU + 0x671, 1); self.wb(PMU + 0x672, 1)
        self.state.update({"gpu_128_map": dict.fromkeys(ENG_DESC_ALL, 1), "eng_2e0_ret": 1, "eng_208_ret": 0x1900})
        self.check(self.call("_nv050822rm", GPU, PERF, 10) == 0, "assign ok")
        got = {off: self.rd(ENTRIES + off) for off in (0x00, 0x04, 0x20, 0x24, 0x60, 0x64, 0x80, 0x84, 0xA0, 0xA4, 0xC0, 0xC4, 0xE0, 0xE4, 0x100, 0x104, 0x10C, 0x120, 0x124, 0x12C)}
        self.check(got == {
            0x00: 0x40, 0x04: 4, 0x20: 0x1940, 0x24: 4, 0x60: 0x202, 0x64: 1, 0x80: 0x04, 0x84: 0x10,
            0xA0: 0x800, 0xA4: 4, 0xC0: 0x100, 0xC4: 4, 0xE0: 0x1000, 0xE4: 4,
            0x100: 0x08, 0x104: 0x20, 0x10C: 0x02, 0x120: 0x08, 0x124: 0x20, 0x12C: 0x40,
        } and self.rb(ENTRIES + 0x89) == 0x50, f"assign map: {got}")
        self.check(self.trace == [("gpu_128", d) for d in ENG_DESC_ALL] + [("eng_2e0",), ("eng_208",)], f"assign trace: {self.trace}")

        self.reset()
        self.state.update({"gpu_128_map": {0xD334DF00: 0, 0x174E2100: 1, 0xE97B6C00: 0, 0x8F99E100: 0}, "eng_2e0_ret": 0})
        self.check(self.call("_nv050822rm", GPU, PERF, 9) == 0, "assign alt ok")
        self.check((self.rd(ENTRIES + 0x60), self.rd(ENTRIES + 0x64), self.rb(ENTRIES + 0x89), self.rd(ENTRIES + 0xE0), self.rd(ENTRIES + 0xE4)) == (0x200, 0x1000, 0x28, 1, 0), "alt fields")
        self.check(self.trace == [("gpu_128", d) for d in ENG_DESC_ALL] + [("diag", "_nv047869rm", 0xEF03A7A, 0x2E90000, 0), ("diag", "_nv046745rm", 0x2E9), ("eng_2e0",)], f"alt trace: {self.trace}")

        self.reset(); self.wq(GPU + 0x2270, 0); self.wd(ENTRIES + 0x20, 0xDEAD)
        self.state["gpu_128_map"] = {0xE97B6C00: 1}
        self.check(self.call("_nv050822rm", GPU, PERF, 10) == 0 and (self.rd(ENTRIES + 0x20), self.rd(ENTRIES + 0x24)) == (0, 0x100000), "null eng_2270")
        self.check(self.trace == [("gpu_128", d) for d in ENG_DESC_ALL] + [("eng_2e0",)], f"null eng_2270 trace: {self.trace}")

    def _verify_util_query(self) -> None:
        self.reset(); self.wq(GPU + 0x1FC8, SLI); self.state["nv041837_ret"] = 1
        self.check(self.call("_nv014883rm", OBJ, OUTBUF, 0) == STATUS_NOT_SUPPORTED and self.trace == [("nv041837", SLI), ("diag", "_nv047869rm", 0xE691D1C, 0x33A0000, 0)], "nv041837 bail")
        self.reset(); self.wq(GPU + 0x2068, 0)
        self.check(self.call("_nv014883rm", OBJ, OUTBUF, 0) == STATUS_NOT_SUPPORTED and not self.trace, "null perf bail")

        for dom, exp_call, exp_val, exp_ret in (
            (1, ("_nv050710rm", OUTBUF + 4, 0), 41, STATUS_OK),
            (2, ("_nv050710rm", 0, OUTBUF + 4), 42, STATUS_OK),
            (3, ("_nv050707rm", GPU, PERF, OUTBUF + 4), 43, STATUS_INVALID_STATE),
            (4, ("_nv050709rm", GPU, PERF, OUTBUF + 4), 44, STATUS_OK),
        ):
            self.reset(); self.wb(PERF + 0xAD0, 1); self.ww(PERF + 0xAEA, 0x0001); self.ww(PERF + 0xD70, 500)
            self.wd(OUTBUF, dom); self.state.update({"pmu_util_val": exp_val, "pmu_util_ret": exp_ret})
            got = self.call("_nv014883rm", OBJ, OUTBUF, 1)
            self.check(got == exp_ret and (self.rd(OUTBUF + 4), self.rd(OUTBUF + 8)) == (exp_val, 500_000) and self.trace == [exp_call], f"pmu dom={dom}: {self.trace}")
        self.reset(); self.wb(PERF + 0xAD0, 1); self.ww(PERF + 0xAEA, 0x0001); self.wd(OUTBUF, 5)
        self.check(self.call("_nv014883rm", OBJ, OUTBUF, 0) == STATUS_INVALID_ARG and self.trace == [("perf_1c0", 3), ("diag", "_nv047869rm", 0xE691D1C, 0x36E1000, 5)], f"pmu dom=5: {self.trace}")

        for dom, entries_cfg, exp_pct in (
            (1, [(0x100, 10), (0x800, 20), (0x1000, 30), (0x40, 99)], 20),
            (2, [(0x40, 40), (0x4000, 60), (0x8000, 80), (0x100, 99)], 60),
            (3, [(0x2000, 77), (0x2000, 11)], 77),
        ):
            self.reset(); self.wd(PERF + 0x8E1AC, 1); self.wd(PMU + 0xE70, 250); self.wd(OUTBUF, dom)
            self.state["perf_168_ret"] = len(entries_cfg)
            for i, (mask, pct) in enumerate(entries_cfg):
                self.wd(ENTRIES + i * 0x20, mask); self.wd(ENTRIES + i * 0x20 + 0x1C, pct)
            self.check(self.call("_nv014883rm", OBJ, OUTBUF, 0) == STATUS_OK and (self.rd(OUTBUF + 4), self.rd(OUTBUF + 8)) == (exp_pct, 250_000) and self.trace == [("perf_1c0", 3), ("perf_168",)], f"sw dom={dom}")
        for dom, mask, exp_ret, exp_pct, exp_trace in (
            (4, 0x10000000, STATUS_OK, 55, [("perf_168",)]),
            (4, 0x100, STATUS_NOT_SUPPORTED, 0, [("perf_168",)]),
            (1, 0x40, STATUS_NOT_SUPPORTED, 0, [("perf_168",)]),
            (5, 0x100, STATUS_INVALID_ARG, 0, [("diag", "_nv047869rm", 0xE691D1C, 0x3861000, 5)]),
        ):
            self.reset(); self.wq(PERF + 0x881D8, 123_456_000); self.wd(OUTBUF, dom)
            self.state["perf_168_ret"] = 1; self.wd(ENTRIES, mask); self.wd(ENTRIES + 0x1C, 55)
            self.check(self.call("_nv014883rm", OBJ, OUTBUF, 1) == exp_ret and (self.rd(OUTBUF + 4), self.rd(OUTBUF + 8)) == (exp_pct, 123_456) and self.trace == exp_trace, f"sw dom={dom} mask={mask:#x}")

    def _verify_hdr_export(self) -> None:
        self.reset(); self.wb(EXPORT_OBJ + 1, 0x01); self.wb(EXPORT_OBJ + 2, 0xFF); self.wb(EXPORT_OBJ + 3, 0x29)
        self.ww(EXPORT_OBJ + 0x1A, 0x05); self.wb(OUTBUF + 6, 0xAA); self.state["export_mask"] = 0x3F
        self.check(self.call("_nv017939rm", GPU, EXPORT_OBJ, OUTBUF, INBUF) == STATUS_OK, "_nv017939rm ok")
        self.check((self.rb(OUTBUF), self.rb(OUTBUF + 1), self.rb(OUTBUF + 2), self.rw(OUTBUF + 4), self.rb(OUTBUF + 6), self.rd(OUTBUF + 8)) == (0x01, 0xFF, 0x29, 6, 0, 0x3F), "export fields")
        self.check(self.trace == [("nv018024", EXPORT_OBJ), ("nv018053", INBUF, 0, OUTBUF + 8), ("nv018024", EXPORT_OBJ)], f"export trace: {self.trace}")

        self.reset(); self.wb(EXPORT_OBJ + 1, 0x01); self.wb(EXPORT_OBJ + 2, 0xFF); self.wb(EXPORT_OBJ + 3, 0x26)
        self.ww(EXPORT_OBJ + 0x1A, 0xFFFF); self.ww(OUTBUF + 4, 0x9999)
        self.check(self.call("_nv017941rm", GPU, EXPORT_OBJ, OUTBUF, INBUF) == STATUS_OK and self.rw(OUTBUF + 4) == 0 and self.trace == [("nv018024", EXPORT_OBJ)], "hi=0xffff -> 0")

        for fn, args, overrides, exp_ret, exp_diag in (
            ("_nv017941rm", (GPU, 0, OUTBUF, INBUF), {}, STATUS_INVALID_DATA, [("diag", "_nv046744rm", 0x294), ("diag", "_nv047869rm", 0xE86BE9E, 0x25A0000, 0), ("diag", "_nv046745rm", 0x25A)]),
            ("_nv017941rm", (GPU, EXPORT_OBJ, OUTBUF, INBUF), {"hdr_ptr": 0}, STATUS_INVALID_DATA, [("nv018024", EXPORT_OBJ), ("diag", "_nv046744rm", 0x1E9), ("diag", "_nv046744rm", 0x299), ("diag", "_nv047869rm", 0xE86BE9E, 0x25A0000, 0), ("diag", "_nv046745rm", 0x25A)]),
            ("_nv017941rm", (GPU, EXPORT_OBJ, 0, INBUF), {}, STATUS_INVALID_DATA, [("nv018024", EXPORT_OBJ), ("diag", "_nv047869rm", 0xE86BE9E, 0x25B0000, 0), ("diag", "_nv046745rm", 0x25B)]),
            ("_nv017939rm", (GPU, EXPORT_OBJ, OUTBUF, INBUF), {"nv018053_ret": STATUS_INVALID_STATE}, STATUS_INVALID_STATE, [("nv018024", EXPORT_OBJ), ("nv018053", INBUF, 0, OUTBUF + 8), ("diag", "_nv047869rm", 0xECDCF39, 0x721000, STATUS_INVALID_STATE)]),
        ):
            self.reset(); self.state.update(overrides)
            self.check(self.call(fn, *args) == exp_ret and self.trace == exp_diag, f"{fn} err trace: {self.trace}")

    def _verify_pmgr_load_rpc(self) -> None:
        self.reset(); self.wd(PMGR_SUB + 8, 1); self.wd(PMGR_SUB + 0xC, 2)
        self.check(self.call("_nv051627rm", GPU, PMGR) == STATUS_NOT_SUPPORTED and self.trace == [("diag", "_nv047869rm", 0xE7B9575, 0x16B1000, 0x56)], "mismatch returns 0x56")

        self.reset(); self.wd(PMGR_SUB + 8, 7); self.wd(PMGR_SUB + 0xC, 7); self.wd(PMGR + 0x29C8, 0x12345678); self.wb(PMGR + 0x5A3, 1)
        self.check(self.call("_nv051627rm", GPU, PMGR) == STATUS_OK and self.rb(PMGR + 0x5A1) == 1, "load ok")
        self.check(self.trace == [("memset", 0, 0x18), ("memset", 0, 0x10), ("rpc", 0xCAFEBABE, 0x14, "001802", 0x12345678, 1), ("nv051709",), ("nv015227",)], f"load trace: {self.trace}")

        base = [("memset", 0, 0x18), ("memset", 0, 0x10), ("rpc", 0xCAFEBABE, 0x14, "001802", 0x12345678, 1)]
        for overrides, exp_ret, exp_flag, exp_trace in (
            ({"rpc_ret": STATUS_INVALID_STATE}, STATUS_GENERIC, 0, base + [("diag", "_nv047869rm", 0xE7B9575, 0x17C1000, STATUS_INVALID_STATE)]),
            ({"nv051709_ret": STATUS_INVALID_STATE}, STATUS_INVALID_STATE, 1, base + [("nv051709",), ("diag", "_nv047869rm", 0xE7B9575, 0x1881000, STATUS_INVALID_STATE)]),
            ({"nv015227_ret": STATUS_INVALID_STATE}, STATUS_INVALID_STATE, 1, base + [("nv051709",), ("nv015227",), ("diag", "_nv047869rm", 0xE7B9575, 0x1941000, STATUS_INVALID_STATE)]),
        ):
            self.reset(); self.wd(PMGR_SUB + 8, 7); self.wd(PMGR_SUB + 0xC, 7); self.wd(PMGR + 0x29C8, 0x12345678); self.wb(PMGR + 0x5A3, 1)
            self.state.update(overrides)
            self.check(self.call("_nv051627rm", GPU, PMGR) == exp_ret and self.rb(PMGR + 0x5A1) == exp_flag and self.trace == exp_trace, f"load fail: {self.trace}")

    def _verify_pwr_monitor_rpc(self) -> None:
        self.reset()
        self.check(self.call("_nv051622rm", GPU, PMGR, 0x81, OUTBUF) == STATUS_NOT_SUPPORTED and self.trace == [("diag", "_nv047869rm", 0xE7B9575, 0xD10000, 0), ("diag", "_nv046745rm", 0xD1)], "disabled -> 0x56")
        self.reset(); self.wb(PMGR + 0x5A0, 1); self.wb(PMU + 0x850, 1)
        self.check(self.call("_nv051622rm", GPU, PMGR, 0x81, 0) == STATUS_INVALID_DATA and self.trace == [("diag", "_nv047869rm", 0xE7B9575, 0xD60000, 0), ("diag", "_nv046745rm", 0xD6)], "null out -> 0x3d")

        reply = bytearray(0x294)
        struct.pack_into("<III", reply, 0x14 + 7 * 20, 245_500, 12_000_000, 20_458)
        self.reset(); self.wb(PMGR + 0x5A0, 1); self.wb(PMU + 0x850, 1); self.state["rpc_reply"] = bytes(reply)
        self.check(self.call("_nv051622rm", GPU, PMGR, 0x81, OUTBUF) == STATUS_OK, "monitor rpc ok")
        self.check(self.trace == [("memset", 0, 0x298), ("memset", 0, 0x10), ("rpc", 0xCAFEBABE, 0x294, "001808", 0x81, 1)], f"monitor trace: {self.trace}")
        self.check(struct.unpack("<III", self.uc.mem_read(OUTBUF + 7 * 20, 12)) == (245_500, 12_000_000, 20_458), "channel 7 copy")

        self.reset(); self.wb(PMGR + 0x5A0, 1); self.wb(PMU + 0x850, 1); self.wd(OUTBUF + 7 * 20, 0xA5A5A5A5)
        self.state["rpc_ret"] = STATUS_INVALID_STATE
        self.check(self.call("_nv051622rm", GPU, PMGR, 0x81, OUTBUF) == STATUS_INVALID_STATE and self.rd(OUTBUF + 7 * 20) == 0xA5A5A5A5, "monitor fail leaves outbuf")
        self.check(self.trace == [("memset", 0, 0x298), ("memset", 0, 0x10), ("rpc", 0xCAFEBABE, 0x294, "001808", 0x81, 1), ("diag", "_nv047869rm", 0xE7B9575, 0xE21000, STATUS_INVALID_STATE)], f"monitor fail trace: {self.trace}")

    def _verify_pwr_grp_inits(self) -> None:
        def prefix(val_s: str, off: int, ro_off: int, cast_s: str, post_s: str) -> list[tuple]:
            return [(val_s,), ("nv017916", EXPORT_OBJ + off, RODATA + ro_off), (cast_s, EXPORT_OBJ, 1), (post_s,)]

        eq_p = prefix("nv053468", 0x180, 0x4D4F0EC, "_nv053465rm", "nv053469")
        self.reset()
        self.check(self.call("_nv053467rm", GPU, PMGR, EXPORT_OBJ, GRP_PTR) == STATUS_OK, "eq init ok")
        self.check((self.rb(EXPORT_OBJ + 3), self.rb(EXPORT_OBJ + 0xA0), self.rb(EXPORT_OBJ + 0xA3)) == (0x26, 0x18, 0), "eq hdr")
        self.check(self.trace == eq_p + [("nv018024", EXPORT_OBJ), ("grp_init", GPU, EXPORT_OBJ, EXPORT_OBJ + 0xA8, 0x10, 0x30, 0x610, 0x1B0D0, 0)], f"eq trace: {self.trace}")
        self.reset(); self.state["hdr_ptr"] = 0
        self.check(self.call("_nv053467rm", GPU, PMGR, EXPORT_OBJ, GRP_PTR, allow_cold=True) == -1 and self.trace == eq_p + [("nv018024", EXPORT_OBJ), ("cold_null_deref", "_nv053467rm.cold")], "eq cold")

        ch_p = prefix("nv053486", 0xA70, 0x4D4F108, "_nv053483rm", "nv053487") + [("nv018024", EXPORT_OBJ), ("grp_init", GPU, EXPORT_OBJ, EXPORT_OBJ + 0xA8, 0xA0, 0x1E0, 0x46C0, 0x1BCF0, 0)]
        self.reset(); self.wb(PMU + 0x8CD, 1)
        self.check(self.call("_nv053485rm", GPU, PMGR, EXPORT_OBJ, GRP_PTR) == STATUS_OK and (self.rb(EXPORT_OBJ + 3), self.rb(EXPORT_OBJ + 0xA0)) == (0x29, 0x18), "ch 8cd ok")
        self.check(self.trace == ch_p + [("grp_init", GPU, EXPORT_OBJ, EXPORT_OBJ + 0xC0, 0x80, 0x13C0, 0x286A0, 0x5038D0, 0)], f"ch 8cd: {self.trace}")
        self.reset(); self.wb(PMU + 0x8CC, 1)
        self.check(self.call("_nv053485rm", GPU, PMGR, EXPORT_OBJ, GRP_PTR) == STATUS_OK and self.trace == ch_p + [("grp_init", GPU, EXPORT_OBJ, EXPORT_OBJ + 0xC0, 0x70, 0x7D0, 0x10890, 0x27E00, 0)], f"ch 8cc: {self.trace}")
        self.reset()
        self.check(self.call("_nv053485rm", GPU, PMGR, EXPORT_OBJ, GRP_PTR) == STATUS_OK and self.trace == ch_p + [("diag", "_nv047869rm", 0xE4666DE, 0xA71000, 0x56), ("diag", "_nv046747rm", 0x56, 0xA7)], f"ch none: {self.trace}")
        self.reset(); self.state["hdr_ptr"] = 0
        self.check(self.call("_nv053485rm", GPU, PMGR, EXPORT_OBJ, GRP_PTR, allow_cold=True) == -1 and self.trace == ch_p[:-1] + [("cold_null_deref", "_nv053485rm.cold")], "ch cold")

        pol_p = prefix("nv053438", 0x170, 0x4D4F0C8, "_nv053435rm", "nv053439")
        pol_g0 = ("grp_init", GPU, EXPORT_OBJ, EXPORT_OBJ + 0xA8, 0x20, 0x3F0, 0x7E20, 0x132B0, 0)
        self.reset(); self.wb(PMU + 0x81F, 1)
        self.check(self.call("_nv053437rm", GPU, PMGR, EXPORT_OBJ, GRP_PTR) == STATUS_OK and (self.rb(EXPORT_OBJ + 3), self.rb(EXPORT_OBJ + 0xA0)) == (0x27, 0x18), "pol 81f ok")
        self.check(self.trace == pol_p + [("nv018024", EXPORT_OBJ), pol_g0, ("grp_init", GPU, EXPORT_OBJ, EXPORT_OBJ + 0xC0, 0x10, 0x520, 0xA410, 0x4F94C0, 0)], f"pol 81f: {self.trace}")
        self.reset()
        self.check(self.call("_nv053437rm", GPU, PMGR, EXPORT_OBJ, GRP_PTR) == STATUS_OK and self.trace == pol_p + [("nv018024", EXPORT_OBJ), pol_g0, ("grp_init", GPU, EXPORT_OBJ, EXPORT_OBJ + 0xC0, 0x10, 0x240, 0x4810, 0x235F0, 0)], f"pol default: {self.trace}")
        self.reset(); self.state["grp_init_rets"] = [STATUS_INVALID_STATE]
        self.check(self.call("_nv053437rm", GPU, PMGR, EXPORT_OBJ, GRP_PTR) == STATUS_INVALID_STATE and self.rq(GRP_PTR) == 0, "pol rollback")
        self.check(self.trace == pol_p + [("nv018024", EXPORT_OBJ), pol_g0, ("diag", "_nv047869rm", 0xEE6F1A7, 0x721000, STATUS_INVALID_STATE), ("diag", "_nv046747rm", STATUS_INVALID_STATE, 0x72), ("nv017905", EXPORT_OBJ)], f"pol rollback trace: {self.trace}")
        self.reset(); self.state["validate_ret"] = STATUS_NOT_SUPPORTED
        self.check(self.call("_nv053437rm", GPU, PMGR, EXPORT_OBJ, GRP_PTR) == STATUS_OK and self.trace == pol_p, f"pol skip on 0x56: {self.trace}")
        self.reset(); self.state["hdr_ptr"] = 0
        self.check(self.call("_nv053437rm", GPU, PMGR, EXPORT_OBJ, GRP_PTR, allow_cold=True) == -1 and self.trace == pol_p + [("nv018024", EXPORT_OBJ), ("cold_null_deref", "_nv053437rm.cold")], "pol cold")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=None, help="Path to 580.178.04 nv-kernel.o_binary")
    parser.add_argument("--no-verify", action="store_true", help="Skip SHA-256 verification")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 if resolved reference binary is absent")
    args = parser.parse_args()
    binary = args.binary if args.binary is not None else resolve_580_binary()
    if not binary.is_file():
        msg = f"reference 580.178.04 binary not found: {binary}"
        if args.skip_if_missing and args.binary is None:
            print(f"SKIP: {msg}")
            return 0
        print(f"ERROR: {msg}", file=sys.stderr)
        return 1
    if not args.no_verify:
        verify_580_binary(binary, REFERENCE_580_SHA256)
    total = PmuPmgrOracle(binary).run_all()
    print(f"OK: {total} PMU/PMGR helper binary oracle checks passed ({len(ROOTS)} functions)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
