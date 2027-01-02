#!/usr/bin/env python3
"""Unicorn characterization of 15 stock 580.178.04 GP104 OBJCE helper functions.

Executes original `nv-kernel.o_binary` machine code under Unicorn (read-only) with
BAR0 accesses, vtable/HAL slots, and external helper calls replaced by stubs,
checking return values, struct mutations, MMIO accesses, and ordered call traces.
It does not read, compile, or execute any Rust source code.

Covered symbols (all 15 previously uncovered GP104 OBJCE symbols in gp104_ce.rs):
  - _nv018837rm (0x165fc0,  282 B): OBJCE construct engine, RmDisableCe, +0x1a8, gpu+0xdf4
  - _nv018852rm (0xb36cf0,    7 B): GP104 no-op returning 0
  - _nv018863rm (0xb33ad0,    7 B): GP104 no-op returning 0
  - _nv018886rm (0x16c5f0,  392 B): PCE mask lookup from 0x28/0x2c with GRCE peer fallback
  - _nv018894rm (0xb33aa0,    7 B): GP104 no-op returning 0
  - _nv018929rm (0xb36bf0,    7 B): GP104 no-op returning 0
  - _nv018937rm (0xb33ab0,   10 B): GP104 stub returning 0xffffffff
  - _nv018978rm (0xb339c0,    7 B): GP104 no-op returning 0
  - _nv018990rm (0xb36d90,    5 B): GP104 void no-op
  - _nv018992rm (0xb36d80,    5 B): GP104 void no-op
  - _nv018997rm (0xb36da0,    5 B): GP104 void no-op
  - _nv019053rm (0x16a380,  682 B): PCE2LCE (0x2c) / GRCE (0x34) override programming
  - _nv019083rm (0x16ae40, 1213 B): launch error RC report (all 5 public_id bands) & recovery
  - _nv019098rm (0x16a830,  617 B): IRQ enable/disable, nonstall_disabled, INTR_CTRL (0x414)
  - _nv019115rm (0x168e80,  176 B): MC engine bit-vector IRQ enable/disable helper

Deferred: none (all 15 target symbols are covered).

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

TEXT, RODATA, DATA, STACK, STOP, OTHER, STUBS = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000, 0x70000000,
)
GPU, OBJCE, IO_OBJ, IO_VTBL, MC_OBJ, FIFO_OBJ, RC_OBJ = (
    DATA, DATA + 0x7000, DATA + 0x8000, DATA + 0x8200,
    DATA + 0x8400, DATA + 0x8A00, DATA + 0x9000,
)
CHAN_OBJ, CTX_OBJ, CHILD_22C8, CHILD_11C0, ENG_178, RC_ARG2, PEER_BASE = (
    DATA + 0x9400, DATA + 0x9800, DATA + 0xA000, DATA + 0xB200,
    DATA + 0xB600, DATA + 0xBA00, DATA + 0xC000,
)
DATA_MAP_SIZE, STACK_MAP_SIZE = 0x18000, 0x10000
INDIRECT_RAX, INDIRECT_RCX = STUBS, STUBS + 0x10
STUB_NAMES = (
    "IO_READ32", "IO_WRITE32", "CE_1A8", "CE_1D8", "CE_240", "CE_300",
    "CE_318", "CE_370", "CE_388", "CE_3A0", "CE_3A8", "MC_150",
    "GPU_438", "GPU_4E0", "FIFO_4C8", "FIFO_4D0",
)
STUB_ADDRS = {name: STUBS + 0x20 + 0x10 * i for i, name in enumerate(STUB_NAMES)}

EXPECTED_SYMBOLS = {
    "_nv018837rm": (0x165FC0, 282), "_nv018852rm": (0xB36CF0, 7), "_nv018863rm": (0xB33AD0, 7),
    "_nv018886rm": (0x16C5F0, 392), "_nv018894rm": (0xB33AA0, 7), "_nv018929rm": (0xB36BF0, 7),
    "_nv018937rm": (0xB33AB0, 10), "_nv018978rm": (0xB339C0, 7), "_nv018990rm": (0xB36D90, 5),
    "_nv018992rm": (0xB36D80, 5), "_nv018997rm": (0xB36DA0, 5), "_nv019053rm": (0x16A380, 682),
    "_nv019083rm": (0x16AE40, 1213), "_nv019098rm": (0x16A830, 617), "_nv019115rm": (0x168E80, 176),
}
ROOTS = tuple(EXPECTED_SYMBOLS.keys())
HOOKED_SYMS = (
    "_nv017883rm", "_nv017897rm", "_nv018893rm", "_nv018998rm", "_nv026836rm",
    "_nv028117rm", "_nv039998rm", "_nv042691rm", "_nv042935rm", "_nv042936rm",
    "_nv042937rm", "_nv046745rm", "_nv046747rm", "_nv046752rm", "_nv047868rm",
    "_nv047869rm", "_nv049786rm", "_nv053789rm", "_nv054309rm",
)
GP104_CE_ENGINE_DESC = 0x793CEB00
STATUS_OK, STATUS_INVALID_STATE, STATUS_OBJECT_NOT_FOUND, STATUS_TIMEOUT = 0x00, 0x40, 0x56, 0x65
VOID_STUBS = ("_nv018990rm", "_nv018992rm", "_nv018997rm")
ZERO_STUBS = ("_nv018852rm", "_nv018863rm", "_nv018894rm", "_nv018929rm", "_nv018978rm")


class CeHelpersOracle:
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64, Uc
        from unicorn.x86_const import (
            UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_RAX, UC_X86_REG_RBP,
            UC_X86_REG_RCX, UC_X86_REG_RDI, UC_X86_REG_RDX, UC_X86_REG_RIP,
            UC_X86_REG_RSI, UC_X86_REG_RSP,
        )

        self._rax, self._rbp, self._rip = UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RIP
        self._rcx, self._rsp = UC_X86_REG_RCX, UC_X86_REG_RSP
        self.arg_regs = (
            UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX,
            UC_X86_REG_RCX, UC_X86_REG_R8, UC_X86_REG_R9,
        )
        self.checks = 0
        self.trace: list[tuple] = []
        self.mmio_reads: list[int] = []
        self.mmio_writes: list[tuple[int, int]] = []
        self.regs: dict[int, int] = {}
        self.state: dict[str, object] = {}
        self.rc_flag_at_report: list[int] = []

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
            self.rodata = rodata_sec.data()
            text_idx = elf.get_section_index(".text")
            rodata_idx = elf.get_section_index(".rodata")
            relas = sorted((r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"]) for r in rela_sec.iter_relocations())

        grouped: dict[str, list] = {}
        entries: dict[int, str] = {}
        for sym in all_syms:
            if sym.name:
                grouped.setdefault(sym.name, []).append(sym)
                if sym["st_shndx"] == text_idx and sym["st_size"]:
                    entries.setdefault(sym["st_value"], sym.name)
        self.by_name: dict[str, object] = {}
        for name in ROOTS + HOOKED_SYMS:
            matches = grouped.get(name, [])
            if len(matches) != 1 or matches[0]["st_shndx"] != text_idx:
                raise RuntimeError(f"expected unique .text symbol {name}, found {len(matches)}")
            self.by_name[name] = matches[0]
        for name, (exp_off, exp_size) in EXPECTED_SYMBOLS.items():
            sym = self.by_name[name]
            if (sym["st_value"], sym["st_size"]) != (exp_off, exp_size):
                raise RuntimeError(f"{name} mismatch: (0x{sym['st_value']:x}, {sym['st_size']})")

        rela_offs = [r[0] for r in relas]
        patched = 0
        for name in ROOTS:
            sym = self.by_name[name]
            start, size = sym["st_value"], sym["st_size"]
            for off, kind, sym_idx, addend in relas[bisect.bisect_left(rela_offs, start):bisect.bisect_left(rela_offs, start + size)]:
                target = all_syms[sym_idx]
                sh = target["st_shndx"]
                if target.name == "__x86_indirect_thunk_rax":
                    addr = INDIRECT_RAX
                elif target.name == "__x86_indirect_thunk_rcx":
                    addr = INDIRECT_RCX
                elif sh == rodata_idx:
                    addr = RODATA + target["st_value"]
                elif sh != text_idx:
                    addr = OTHER + ((sh if isinstance(sh, int) else 0x1F) << 24) + target["st_value"]
                else:
                    addr = TEXT + target["st_value"]
                    if kind in (2, 4) and off > 0 and text[off - 1] in (0xE8, 0xE9):
                        callee = entries.get(target["st_value"] + addend + 4)
                        if callee is None or (callee not in HOOKED_SYMS and callee not in ROOTS):
                            raise RuntimeError(f"unexpected/unresolved callee {callee!r} from {name}+0x{off - start:x}")
                value = addr + addend - (TEXT + off if kind in (2, 4) else 0)
                if kind not in (2, 4, 11) or not (-(1 << 31) <= value < (1 << 31)):
                    raise RuntimeError(f"bad reloc (kind={kind}, val={value:#x}) in {name}+0x{off - start:x}")
                struct.pack_into("<i", text, off, value)
                patched += 1
        if patched == 0:
            raise RuntimeError("no relocations were patched")

        self.uc = Uc(UC_ARCH_X86, UC_MODE_64)
        for base, size in ((TEXT, (len(text) + 4095) & ~4095), (RODATA, (len(self.rodata) + 4095) & ~4095), (DATA, DATA_MAP_SIZE), (STACK, STACK_MAP_SIZE), (STOP, 0x1000), (STUBS, 0x1000)):
            self.uc.mem_map(base, size)
        self.uc.mem_write(TEXT, bytes(text)); self.uc.mem_write(RODATA, self.rodata)
        self.uc.hook_add(UC_HOOK_CODE, lambda e, _a, _s, _u: e.reg_write(self._rip, e.reg_read(self._rax)), begin=INDIRECT_RAX, end=INDIRECT_RAX)
        self.uc.hook_add(UC_HOOK_CODE, lambda e, _a, _s, _u: e.reg_write(self._rip, e.reg_read(self._rcx)), begin=INDIRECT_RCX, end=INDIRECT_RCX)
        for sym_name in HOOKED_SYMS:
            e = TEXT + self.by_name[sym_name]["st_value"]
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(sym_name), begin=e, end=e)
        for stub_name, addr in STUB_ADDRS.items():
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(stub_name), begin=addr, end=addr)

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        ret = struct.unpack("<Q", emu.mem_read(rsp, 8))[0]
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, ret)

    def _read_cstr(self, addr: int) -> str:
        if RODATA <= addr < RODATA + len(self.rodata):
            off = addr - RODATA
            end = self.rodata.find(b"\x00", off)
            return self.rodata[off:end if end >= 0 else off + 64].decode("ascii", "replace")
        return ""

    def _dispatch_hook(self, name: str, emu, args: list[int], rsp: int) -> int:
        if name == "IO_READ32":
            off = args[1] & 0xFFFFFFFF
            self.mmio_reads.append(off)
            return self.regs.get(off, 0)
        if name == "IO_WRITE32":
            off, wval = args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF
            self.mmio_writes.append((off, wval))
            self.trace.append(("mmio_write", off, wval))
            self.regs[off] = wval
            return 0
        simple = {
            "CE_1A8": (("ce_1a8",), None), "CE_370": (("ce_370",), None),
            "CE_3A0": (("ce_3a0",), "ce_3a0_ret"), "CE_3A8": (("ce_3a8",), "ce_3a8_ret"),
            "GPU_438": (("gpu_438",), "gpu_438_ret"), "CE_318": (("ce_318", args[2] & 0xFFFFFFFF), "ce_318_ret"),
            "CE_300": (("peer_300", args[1]), "peer_300_ret"), "CE_388": (("ce_388", args[2] & 0xFF), "ce_388_ret"),
            "MC_150": (("mc_150", args[1], args[2], args[3] & 0xFF), "mc_150_ret"),
            "FIFO_4D0": (("fifo_4d0", args[3] & 0xFFFFFFFF), "fifo_4d0_ret"),
            "_nv017883rm": (("bitvec_init", args[0], args[1] & 0xFFFFFFFF), None),
            "_nv017897rm": (("bitvec_set", args[0], args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF), None),
            "_nv028117rm": (("nv028117", args[1], args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF, args[4] & 0xFFFFFFFF), "nv028117_ret"),
            "_nv039998rm": (("nv039998", args[0], args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF), "nv039998_ret"),
            "_nv042691rm": (("nv042691",), None),
            "_nv042937rm": (("nv042937", args[1], args[2] & 0xFFFFFFFF), "nv042937_ret"),
            "_nv054309rm": (("nv054309",), "nv054309_ret"),
        }
        if name in simple:
            ev, key = simple[name]
            self.trace.append(ev)
            return int(self.state.get(key, 0)) if key else 0
        if name == "CE_1D8":
            self.trace.append(("ce_1d8", args[2] & 0xFFFFFFFF))
            if args[3] and self.state.get("recovery_flag") is not None:
                self.wb(args[3], int(self.state["recovery_flag"]))
            return int(self.state.get("ce_1d8_ret", 0))
        if name in ("CE_240", "_nv018893rm"):
            ev_name, ptr_k, ret_k = ("ce_240", "chan_ptr", "ce_240_ret") if name == "CE_240" else ("nv018893", "ctx_ptr", "nv018893_ret")
            self.trace.append((ev_name,))
            if args[2] and self.state.get(ptr_k) is not None:
                self.wq(args[2], int(self.state[ptr_k]))
            return int(self.state.get(ret_k, 0))
        if name == "GPU_4E0":
            s0, s1, s2 = struct.unpack("<QQQ", emu.mem_read(rsp + 8, 24))
            self.trace.append(("gpu_4e0", args[1] & 0xFFFFFFFF, s0, s1, s2))
            if args[2] and self.state.get("gpu_4e0_out") is not None:
                self.wd(args[2], int(self.state["gpu_4e0_out"]))
            return int(self.state.get("gpu_4e0_ret", 0))
        if name == "FIFO_4C8":
            self.trace.append(("fifo_4c8", args[2] & 0xFFFFFFFF))
            if args[3] and self.state.get("fifo_4c8_q90") is not None:
                self.wq(args[3] + 0x30, int(self.state["fifo_4c8_q90"]))
            if args[3] and self.state.get("fifo_4c8_b98") is not None:
                self.wb(args[3] + 0x38, int(self.state["fifo_4c8_b98"]))
            return int(self.state.get("fifo_4c8_ret", 0))
        if name == "_nv018998rm":
            eng = args[1] & 0xFFFFFFFF
            self.trace.append(("is_grce", eng))
            gs = self.state.get("grce_set")
            return int(eng in gs) if isinstance(gs, set) else int(bool(self.state.get("is_grce", False)))
        if name == "_nv026836rm":
            self.trace.append(("nv026836", args[0]))
            return FIFO_OBJ if args[0] else 0
        if name in ("_nv042935rm", "_nv042936rm"):
            self.trace.append((name.lstrip("_"), args[1], args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF))
            return 0
        if name == "_nv049786rm":
            self.trace.append(("reg_read", self._read_cstr(args[1])))
            val = int(self.state.get("reg_ret", 1))
            if val == 0 and args[2]:
                self.wd(args[2], int(self.state.get("reg_val", 0)))
            return val
        if name == "_nv053789rm":
            s_vals = struct.unpack("<QQQQQ", emu.mem_read(rsp + 8, 40))
            self.rc_flag_at_report.append(self.rb(RC_OBJ + 0x12A))
            self.trace.append((
                "rc_report", args[1], args[2], args[3] & 0xFFFFFFFF, args[4] & 0xFFFFFFFF,
                args[5] & 0xFFFFFFFF, s_vals[0], s_vals[1], self._read_cstr(s_vals[2]),
                s_vals[3] & 0xFFFFFFFF, s_vals[4] & 0xFFFFFFFF,
            ))
            return 0
        if name in ("_nv046745rm", "_nv046747rm", "_nv046752rm", "_nv047868rm", "_nv047869rm"):
            if name == "_nv047869rm":
                self.trace.append(("diag", name, args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF))
            elif name == "_nv047868rm":
                self.trace.append(("diag", name, args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF))
            else:
                self.trace.append(("diag", name, args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            return 0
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

    def reset(self, public_id: int = 0, lce_index: int = 0) -> None:
        self.trace.clear(); self.mmio_reads.clear(); self.mmio_writes.clear()
        self.regs.clear(); self.state.clear(); self.rc_flag_at_report.clear()
        self.uc.mem_write(DATA, b"\x00" * DATA_MAP_SIZE)
        self.uc.mem_write(STACK, b"\x00" * STACK_MAP_SIZE)
        for off, addr in (
            (GPU + 0x438, STUB_ADDRS["GPU_438"]), (GPU + 0x4E0, STUB_ADDRS["GPU_4E0"]),
            (GPU + 0x1EA0, MC_OBJ), (GPU + 0x20F8, RC_OBJ), (GPU + 0x2100, RC_ARG2),
            (IO_OBJ, IO_VTBL), (IO_VTBL + 0x28, STUB_ADDRS["IO_READ32"]),
            (IO_VTBL + 0x40, STUB_ADDRS["IO_WRITE32"]), (MC_OBJ + 0x150, STUB_ADDRS["MC_150"]),
            (FIFO_OBJ + 0x4C8, STUB_ADDRS["FIFO_4C8"]), (FIFO_OBJ + 0x4D0, STUB_ADDRS["FIFO_4D0"]),
            (OBJCE + 0x178, ENG_178), (OBJCE + 0x1A8, STUB_ADDRS["CE_1A8"]),
            (OBJCE + 0x1D8, STUB_ADDRS["CE_1D8"]), (OBJCE + 0x240, STUB_ADDRS["CE_240"]),
            (OBJCE + 0x318, STUB_ADDRS["CE_318"]), (OBJCE + 0x370, STUB_ADDRS["CE_370"]),
            (OBJCE + 0x388, STUB_ADDRS["CE_388"]), (OBJCE + 0x3A0, STUB_ADDRS["CE_3A0"]),
            (OBJCE + 0x3A8, STUB_ADDRS["CE_3A8"]), (OBJCE + 0x578, IO_OBJ),
        ):
            self.wq(off, addr)
        self.wd(OBJCE + 0x464, public_id); self.wd(OBJCE + 0x468, public_id); self.wd(OBJCE + 0x470, lce_index)

    def call(self, name: str, *args: int, preset_rax: int | None = None) -> int:
        for i, reg in enumerate(self.arg_regs):
            self.uc.reg_write(reg, args[i] if i < len(args) else 0)
        self.uc.reg_write(self._rax, 0 if preset_rax is None else preset_rax)
        rsp = STACK + 0xFFC8
        self.uc.reg_write(self._rsp, rsp); self.uc.reg_write(self._rbp, STACK + 0x8000)
        self.uc.mem_write(rsp, struct.pack("<Q", STOP))
        self.uc.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=200000)
        if self.uc.reg_read(self._rip) != STOP:
            raise RuntimeError(f"{name} did not return cleanly")
        return self.uc.reg_read(self._rax) & 0xFFFFFFFFFFFFFFFF

    def check(self, cond: bool, msg: str) -> None:
        if not cond:
            raise RuntimeError(f"FAIL: {msg}")
        self.checks += 1

    def run_all(self) -> int:
        for fn in (self._verify_trivial_stubs, self._verify_construct_engine, self._verify_mc_irq_enable, self._verify_pce_mask_lookup, self._verify_pce2lce_grce_override, self._verify_irq_control, self._verify_launch_error_rc):
            fn()
        return self.checks

    def _verify_trivial_stubs(self) -> None:
        for name in ZERO_STUBS:
            self.reset()
            got = self.call(name, GPU, OBJCE, 0xAB, preset_rax=0x1234)
            self.check(got == 0 and not self.mmio_reads and not self.mmio_writes, f"{name} == {got:#x}")
        self.reset()
        got = self.call("_nv018937rm", GPU, OBJCE, preset_rax=0x1234)
        self.check(got == 0xFFFFFFFF and not self.mmio_reads and not self.mmio_writes, f"_nv018937rm == {got:#x}")
        sentinel = 0xDEADBEEF12345678
        for name in VOID_STUBS:
            self.reset()
            got = self.call(name, GPU, OBJCE, preset_rax=sentinel)
            self.check(got == sentinel and not self.mmio_reads and not self.mmio_writes, f"{name} clobbered rax")

    def _verify_construct_engine(self) -> None:
        self.reset()
        self.wq(OBJCE + 0x468, 0x1111222233334444); self.wb(OBJCE + 0x486, 1)
        self.ww(OBJCE + 0x488, 0x1234); self.wb(OBJCE + 0x518, 1)
        self.wq(OBJCE + 0x520, 0x5555); self.ww(OBJCE + 0x514, 0x7777)
        self.state["reg_ret"] = 1
        got = self.call("_nv018837rm", GPU, OBJCE, 0x103)  # public_id truncated to u8 -> 3
        self.check(got == STATUS_OK, f"_nv018837rm ret: {got:#x}")
        self.check((self.rd(OBJCE + 0x464), self.rd(OBJCE + 0x470), self.rw(OBJCE + 0x484)) == (3, 3, 1), "id/reset fields")
        self.check((self.rq(OBJCE + 0x468), self.rb(OBJCE + 0x486), self.rw(OBJCE + 0x488)) == (0, 0, 0), "cleared fields")
        self.check((self.rd(OBJCE + 0x510), self.rw(OBJCE + 0x514), self.rb(OBJCE + 0x518), self.rq(OBJCE + 0x520)) == (0x01000000, 0, 0, 0), "0x510..0x528 init")
        self.check(self.rb(OBJCE + 0x50) == 0 and self.rd(GPU + 0xDF4) == 1, "enabled, count=1")
        # Stock clears edx to 0 before calling [objce+0x318](gpu, objce, 0).
        self.check(self.trace == [("ce_318", 0), ("reg_read", "RmDisableCe"), ("ce_1a8",)], f"construct trace: {self.trace}")

        self.reset(); self.state.update({"reg_ret": 0, "reg_val": 1})
        got = self.call("_nv018837rm", GPU, OBJCE, 2)
        self.check(got == STATUS_OK and self.rb(OBJCE + 0x50) == 1 and self.rd(GPU + 0xDF4) == 1, "RmDisableCe=1")
        self.check(self.trace == [("ce_318", 0), ("reg_read", "RmDisableCe"), ("diag", "_nv047868rm", 0x401000, 2), ("ce_1a8",)], f"RmDisableCe=1 trace: {self.trace}")

        self.reset(); self.state.update({"reg_ret": 0, "reg_val": 0})
        got = self.call("_nv018837rm", GPU, OBJCE, 2)
        self.check(got == STATUS_OK and self.rb(OBJCE + 0x50) == 0 and self.trace == [("ce_318", 0), ("reg_read", "RmDisableCe"), ("ce_1a8",)], "RmDisableCe=0 trace")

        self.reset(); self.state["ce_318_ret"] = STATUS_INVALID_STATE
        got = self.call("_nv018837rm", GPU, OBJCE, 4)
        self.check(got == STATUS_INVALID_STATE and self.rd(GPU + 0xDF4) == 0, "+0x318 fail skips count")
        self.check(self.trace == [("ce_318", 0), ("diag", "_nv047869rm", 0x3B1000, STATUS_INVALID_STATE, 0), ("diag", "_nv046752rm", 4, STATUS_INVALID_STATE)], f"+0x318 fail trace: {self.trace}")

    def _verify_mc_irq_enable(self) -> None:
        self.reset(public_id=3); self.wq(GPU + 0x1EA0, 0)
        got = self.call("_nv019115rm", GPU, OBJCE, 1)
        self.check(got == STATUS_OBJECT_NOT_FOUND, f"_nv019115rm NULL pMc: {got:#x}")
        self.check([t[:3] for t in self.trace] == [("diag", "_nv047869rm", 0x2290000), ("diag", "_nv046745rm", 0x229)], f"NULL pMc diag: {self.trace}")
        for enable, mc_ret in ((1, STATUS_OK), (0, STATUS_INVALID_STATE)):
            self.reset(public_id=4); self.state["mc_150_ret"] = mc_ret
            got = self.call("_nv019115rm", GPU, OBJCE, enable)
            self.check(got == mc_ret and len(self.trace) == 3, f"_nv019115rm({enable}) == {got:#x}")
            t0, t1, t2 = self.trace
            bv = t0[1]
            self.check(bv != 0 and t0 == ("bitvec_init", bv, 0xB3) and t1 == ("bitvec_set", bv, 0xB3, 0x13) and t2 == ("mc_150", MC_OBJ, bv, enable), f"mc trace: {self.trace}")

    def _verify_pce_mask_lookup(self) -> None:
        self.reset(public_id=2, lce_index=2)
        self.regs.update({0x28: 0xFFFF0025, 0x2C: 0x00210002})
        got = self.call("_nv018886rm", GPU, OBJCE)
        self.check(got == 0x21 and self.mmio_reads == [0x28, 0x2C], f"direct match: {got:#x}, {self.mmio_reads}")

        # Bit 8 wraps (8*4) & 0x1c == 0 back to nibble 0 in 0x2c.
        self.reset(public_id=2, lce_index=2)
        self.regs.update({0x28: 0x0101, 0x2C: 0x00000002})
        self.check(self.call("_nv018886rm", GPU, OBJCE) == 0x0101 and self.mmio_reads == [0x28, 0x2C], "nibble wrap quirk")

        for grce, cfg34, peer_ok, exp_reads, exp_ret, msg in (
            (False, 0x0000, False, [0x28, 0x2C], 0, "non-GRCE empty"),
            (True, 0x0300, False, [0x28, 0x2C, 0x34], 0, "GRCE SHARED=0"),
            (True, 0x0B00, False, [0x28, 0x2C, 0x34], 0, "NULL peer"),
            (True, 0x0B00, True, [0x28, 0x2C, 0x34], 0xC, "GRCE1 peer fallback"),
        ):
            self.reset(public_id=1, lce_index=5)
            self.regs.update({0x28: 0x0, 0x34: cfg34})
            self.state["is_grce"] = grce
            if peer_ok:
                self.wq(GPU + 0x2130 + 3 * 8, PEER_BASE)
                self.wq(PEER_BASE + 0x300, STUB_ADDRS["CE_300"])
                self.state["peer_300_ret"] = 0xC
            got = self.call("_nv018886rm", GPU, OBJCE)
            self.check(got == exp_ret and self.mmio_reads == exp_reads, f"{msg}: {got:#x}, {self.mmio_reads}")
            self.check((("peer_300", PEER_BASE) in self.trace) == peer_ok, f"{msg} peer_300")

    def _verify_pce2lce_grce_override(self) -> None:
        self.reset(public_id=0)
        self.regs.update({0x28: 0x000F, 0x2C: 0x00003210, 0x34: 0x0A0B})
        self.call("_nv019053rm", GPU, OBJCE)
        self.check(self.mmio_reads == [0x2C, 0x34, 0x28] and self.mmio_writes == [(0x34, 0), (0x2C, 0x00003210), (0x34, 0x0A0B)], f"no-override: {self.mmio_writes}")
        self.check(self.trace[-1] == ("diag", "_nv047869rm", 0x01841100, 0x00003210, 0x0A0B), f"no-override diag: {self.trace[-1]}")

        self.reset(public_id=0)
        self.regs.update({0x28: 0x0005, 0x2C: 0x00003210, 0x34: 0x0A0B})
        self.wb(OBJCE + 0x510, 1); self.wd(OBJCE + 0x48C + 0 * 4, 0xD); self.wd(OBJCE + 0x48C + 2 * 4, 0x6)
        self.call("_nv019053rm", GPU, OBJCE)
        self.check(self.mmio_reads == [0x2C, 0x34, 0x28] and self.mmio_writes == [(0x34, 0), (0x2C, 0x00003615), (0x34, 0x0A0B)], f"pce2lce: {self.mmio_writes}")
        self.check(self.trace[-1] == ("diag", "_nv047869rm", 0x01841100, 0x00003615, 0x0A0B), "pce2lce diag")

        # +0x511: count matching GRCE peers only for slots 0..=19 (20/21 ignored despite gpu+0xdf4=22).
        self.reset(public_id=0)
        self.regs.update({0x28: 0x0, 0x2C: 0x1111, 0x34: 0x0902})
        self.wb(OBJCE + 0x510, 1); self.wb(OBJCE + 0x511, 1)
        self.wd(OBJCE + 0x50C, 0x000005F4); self.wd(GPU + 0xDF4, 22)
        for slot, pub, grp, is_g in ((0, 0, 0, True), (2, 1, 9, True), (3, 2, 0, False), (4, 3, 0, True), (20, 4, 0, True), (21, 5, 0, True)):
            p = PEER_BASE + slot * 0x500
            self.wq(GPU + 0x2130 + slot * 8, p)
            self.wd(p + 0x464, pub); self.wd(p + 0x468, grp)
            if is_g:
                self.state.setdefault("grce_set", set()).add(pub + 9)
        self.call("_nv019053rm", GPU, OBJCE)
        # Only slots 0 and 4 count (r14d=2): nibble2=5 (would touch bits 19:16) is NOT applied.
        self.check(self.mmio_reads == [0x2C, 0x34, 0x28] and self.mmio_writes == [(0x34, 0), (0x2C, 0x1111), (0x34, 0x010C)], f"grce override: {self.mmio_writes}")
        self.check(self.trace[-1] == ("diag", "_nv047869rm", 0x01841100, 0x1111, 0x010C), "grce diag")

    def _verify_irq_control(self) -> None:
        self.reset(lce_index=2); self.regs[0x514] = 0x10
        got = self.call("_nv019098rm", GPU, OBJCE, 1)
        self.check(got == STATUS_OK and self.rd(OBJCE + 0x480) == 0, "enable ok, nonstall=0")
        self.check(self.trace == [("nv054309",), ("ce_388", 1), ("mmio_write", 0x514, 0x11), ("ce_370",)], f"enable trace: {self.trace}")

        self.reset(lce_index=2); self.wb(GPU + 0x911, 1); self.regs[0x514] = 0x11
        self.wq(GPU + 0x22C8, CHILD_22C8); self.wq(CHILD_22C8 + 0x11C0, CHILD_11C0)
        self.state["nv042937_ret"] = True
        got = self.call("_nv019098rm", GPU, OBJCE, 1)
        self.check(got == STATUS_OK and self.rd(OBJCE + 0x480) == 1 and self.mmio_writes == [(0x514, 0x10)], "nonstall_disabled=1")
        self.check(self.trace == [("nv042937", CHILD_11C0, 0), ("nv042935rm", CHILD_11C0, 0, 0), ("nv054309",), ("ce_388", 1), ("mmio_write", 0x514, 0x10), ("ce_370",), ("nv042937", CHILD_11C0, 0), ("nv042936rm", CHILD_11C0, 0, 0)], f"lock wrapper trace: {self.trace}")

        self.reset(lce_index=2); self.wq(GPU + 0x22C8, CHILD_22C8); self.wq(CHILD_22C8 + 0x11C0, CHILD_11C0)
        self.state["nv042937_ret"] = False
        self.check(self.call("_nv019098rm", GPU, OBJCE, 0) == STATUS_OK and not self.mmio_writes, "nv042937=0 disable")
        self.check(self.trace == [("nv042937", CHILD_11C0, 0), ("nv054309",), ("ce_388", 0), ("nv042937", CHILD_11C0, 0)], f"nv042937=0 trace: {self.trace}")

        self.reset(lce_index=2); self.wq(GPU + 0x22C8, CHILD_22C8); self.state["ce_388_ret"] = STATUS_INVALID_STATE
        got = self.call("_nv019098rm", GPU, OBJCE, 1)
        self.check(got == STATUS_INVALID_STATE and not self.mmio_writes, "ce_388 fail")
        self.check([t[:3] for t in self.trace] == [("nv054309",), ("ce_388", 1), ("diag", "_nv047869rm", 0x2001000), ("diag", "_nv046747rm", STATUS_INVALID_STATE)], f"ce_388 fail trace: {self.trace}")

        self.reset(lce_index=2); self.state["nv054309_ret"] = False
        self.check(self.call("_nv019098rm", GPU, OBJCE, 0) == STATUS_OK and not self.mmio_writes and self.trace == [("nv054309",), ("ce_388", 0)], "disable direct")

        self.reset(lce_index=2); self.state.update({"nv054309_ret": True, "ce_3a0_ret": 0})
        self.check(self.call("_nv019098rm", GPU, OBJCE, 0) == STATUS_OK and self.trace == [("nv054309",), ("ce_3a0",), ("ce_388", 0)], "disable 3a0 ok")

        # Stock quirk: when +0x3a0 fails (r15d=0x40), +0x388(0) goes into r12d, logs,
        # and _nv019098rm still returns r15d (0x40).
        self.reset(lce_index=2)
        self.state.update({"nv054309_ret": True, "ce_3a0_ret": STATUS_INVALID_STATE, "ce_388_ret": STATUS_TIMEOUT})
        got = self.call("_nv019098rm", GPU, OBJCE, 0)
        self.check(got == STATUS_INVALID_STATE and self.trace == [("nv054309",), ("ce_3a0",), ("diag", "_nv047869rm", 0x1FB0000, 0, 0), ("ce_388", 0), ("diag", "_nv047869rm", 0x2001000, STATUS_TIMEOUT, 0), ("diag", "_nv046747rm", STATUS_TIMEOUT, 0x200)], f"3a0+388 quirk: {got:#x}, {self.trace}")

    def _verify_launch_error_rc(self) -> None:
        # All 5 RC error ID bands: 0..=2 (+0x27), 3..=5 (+0x43), 6..=8 (+0x45), 9 (0x55), >=10 (+0x74)
        for pub, exp_rc in ((0, 0x27), (2, 0x29), (3, 0x46), (5, 0x48), (6, 0x4B), (8, 0x4D), (9, 0x55), (10, 0x7E), (12, 0x80)):
            self.reset(public_id=pub); self.wb(RC_OBJ + 0x12A, 0x7)
            self.wd(CHAN_OBJ + 0x270, 0x12); self.wd(CHAN_OBJ + 0x274, 0x3456); self.wq(CHAN_OBJ + 0x260, 1)
            self.wd(CTX_OBJ + 0x190, 0xCAFE); self.state.update({"chan_ptr": CHAN_OBJ, "ctx_ptr": CTX_OBJ})
            self.call("_nv019083rm", GPU, OBJCE, 0x4, 0x5)
            rc = [t for t in self.trace if t[0] == "rc_report"]
            self.check(rc == [("rc_report", RC_ARG2, CHAN_OBJ, 1, exp_rc, 0, 2, 0, "CCMDs channel 0x%08x %08x", 0x12003456, 0xCAFE)] and self.rc_flag_at_report == [0x7] and self.rb(RC_OBJ + 0x12A) == 0x7, f"pub={pub} rc={rc}")

        # Suppress RC on chan->+0x260 == 0, ce_240 fail, and nv018893 fail.
        for overrides, msg in (
            ({"chan_ptr": CHAN_OBJ, "ctx_ptr": CTX_OBJ}, "chan+0x260==0"),
            ({"chan_ptr": CHAN_OBJ, "ctx_ptr": CTX_OBJ, "ce_240_ret": STATUS_INVALID_STATE}, "ce_240 fail"),
            ({"chan_ptr": CHAN_OBJ, "ctx_ptr": CTX_OBJ, "nv018893_ret": STATUS_INVALID_STATE}, "nv018893 fail"),
        ):
            self.reset(public_id=1)
            if msg != "chan+0x260==0":
                self.wq(CHAN_OBJ + 0x260, 1)
            self.state.update(overrides)
            self.call("_nv019083rm", GPU, OBJCE, 0x4, 0x5)
            self.check(not any(t[0] == "rc_report" for t in self.trace), f"{msg} suppresses RC")

        # 0x0c path with chan_ptr=NULL logs channel id 0xffffffff and rc_id=0x28.
        self.reset(public_id=1); self.wd(CTX_OBJ + 0x190, 0xBEEF)
        self.state.update({"chan_ptr": 0, "nv039998_ret": CTX_OBJ})
        self.call("_nv019083rm", GPU, OBJCE, 0x4, 0xC)
        self.check(("nv039998", 0, 0, GP104_CE_ENGINE_DESC | 1) in self.trace and [t for t in self.trace if t[0] == "rc_report"] == [("rc_report", RC_ARG2, 0, 1, 0x28, 0, 2, 0, "CCMDs channel 0x%08x %08x", 0xFFFFFFFF, 0xBEEF)], f"0x0c NULL chan: {self.trace}")

        # gpu+0x99c=1 skips +0x240/RC; +0x45f=1 calls +0x3a8; +0x1d8 fail logs 0x3631000.
        self.reset(public_id=2); self.wb(GPU + 0x99C, 1); self.wb(OBJCE + 0x45F, 1)
        self.state.update({"ce_3a8_ret": STATUS_INVALID_STATE, "ce_1d8_ret": STATUS_TIMEOUT})
        self.call("_nv019083rm", GPU, OBJCE, 0x4, 0x5)
        self.check(not any(t[0] in ("ce_240", "rc_report") for t in self.trace) and ("ce_3a8",) in self.trace and ("ce_1d8", 4) in self.trace and any(t[:4] == ("diag", "_nv047869rm", 0x3631000, 2) for t in self.trace) and any(t == ("diag", "_nv046747rm", STATUS_INVALID_STATE, 0x358) for t in self.trace), f"99c/3a8/1d8: {self.trace}")

        for b98, d4e, q90, out, exp_op, exp_tail, exp_order in (
            (0, 1, 0xAABBCCDD, 0x55, 8, ("fifo_4d0", 0x55), ["fifo_4c8", "gpu_4e0", "rc_report", "fifo_4d0", "nv042691"]),
            (0, 0, 0xAABBCCDD, 0x55, 8, None, ["fifo_4c8", "gpu_4e0", "rc_report", "nv042691"]),
            (1, 0, 0x11223344, 0x66, 9, ("nv028117", FIFO_OBJ, 3, 0x66, 0), ["fifo_4c8", "gpu_4e0", "rc_report", "nv028117", "nv042691"]),
        ):
            self.reset(public_id=2); self.wb(GPU + 0x6D4E, d4e); self.wb(RC_OBJ + 0x12A, 0x7); self.wq(CHAN_OBJ + 0x260, 1)
            self.state.update({
                "chan_ptr": CHAN_OBJ, "ctx_ptr": CTX_OBJ, "recovery_flag": 1,
                "gpu_438_ret": True, "fifo_4c8_q90": q90, "fifo_4c8_b98": b98, "gpu_4e0_out": out,
            })
            self.call("_nv019083rm", GPU, OBJCE, 0x4, 0x5)
            seq = [t[0] for t in self.trace if t[0] in ("fifo_4c8", "gpu_4e0", "rc_report", "fifo_4d0", "nv028117", "nv042691")]
            self.check(
                seq == exp_order and self.rc_flag_at_report == [0] and self.rb(RC_OBJ + 0x12A) == 0x7
                and ("gpu_4e0", exp_op, 3, 11, q90) in self.trace and (exp_tail is None or exp_tail in self.trace),
                f"recovery b98={b98} d4e={d4e}: {self.trace}",
            )

        for overrides, diag_checks, blocked in (
            ({"fifo_4c8_ret": STATUS_INVALID_STATE}, [("diag", "_nv047869rm", 0x37E1000, 2)], ("gpu_4e0", "rc_report")),
            ({"fifo_4c8_b98": 0, "gpu_4e0_ret": STATUS_INVALID_STATE}, [("diag", "_nv047869rm", 0x3960000), ("diag", "_nv046745rm", 0x396)], ("rc_report",)),
            ({"fifo_4c8_b98": 1, "gpu_4e0_ret": STATUS_INVALID_STATE}, [("diag", "_nv047869rm", 0x38D0000), ("diag", "_nv046745rm", 0x38D)], ("rc_report",)),
            ({"fifo_4c8_b98": 0, "fifo_4d0_ret": STATUS_INVALID_STATE}, [("diag", "_nv047869rm", 0x3CD0000)], ()),
            ({"fifo_4c8_b98": 1, "nv028117_ret": STATUS_INVALID_STATE}, [("diag", "_nv047869rm", 0x3BE1000, STATUS_INVALID_STATE), ("diag", "_nv046747rm", STATUS_INVALID_STATE, 0x3BE)], ()),
        ):
            self.reset(public_id=2); self.wb(GPU + 0x6D4E, 1); self.wb(RC_OBJ + 0x12A, 0x7); self.wq(CHAN_OBJ + 0x260, 1)
            self.state.update({"chan_ptr": CHAN_OBJ, "ctx_ptr": CTX_OBJ, "recovery_flag": 1, "gpu_438_ret": True, **overrides})
            self.call("_nv019083rm", GPU, OBJCE, 0x4, 0x5)
            self.check(
                not any(t[0] in blocked for t in self.trace)
                and self.rb(RC_OBJ + 0x12A) == 0x7
                and all(any(t[:len(d)] == d for t in self.trace) for d in diag_checks),
                f"diag {diag_checks}: {self.trace}",
            )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=None, help="Path to 580.178.04 nv-kernel.o_binary")
    parser.add_argument("--no-verify", action="store_true", help="Skip SHA-256 verification")
    args = parser.parse_args()
    binary = args.binary if args.binary is not None else resolve_580_binary()
    if not binary.is_file():
        raise SystemExit(f"reference 580.178.04 binary not found: {binary}")
    if not args.no_verify:
        verify_580_binary(binary, REFERENCE_580_SHA256)
    total = CeHelpersOracle(binary).run_all()
    print(f"OK: {total} GP104 OBJCE helper binary oracle checks passed ({len(ROOTS)} functions)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
