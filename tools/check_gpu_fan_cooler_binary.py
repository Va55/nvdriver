#!/usr/bin/env python3
"""Unicorn binary oracle for 15 stock 580.178.04 fan_cooler helpers.

Executes original `nv-kernel.o_binary` machine code under Unicorn (read-only) with
BAR0 I/O, diagnostic helpers, and indirect vtable slots stubbed. Does not read,
compile, or execute Rust code, and touches no hardware.

Covered (15 of 32 `_nv*rm` symbols in `src/nvidia/src/gpu/fan_cooler.rs`, 2,518 B total):
  - _nv059084rm (0xa8a610,  28 B): raw unmasked `THERM_MAX_FAN_EVENTS` (`0x204b0`) read
  - _nv027023rm (0x4649f0,  42 B): cooler `GET_STATUS` byte copy (`_nv018075rm` + `+0x00 -> +0x01`)
  - _nv051339rm (0x933570, 106 B): `NV_PGC6_SCI_FAN_CFG0` (`0x118f10`) bit 24 sharing-enable read
  - _nv059264rm (0xa88710, 106 B): `NV_THERM_PWM0` (`0x200d8`) bit 24 shared/active read
  - _nv030016rm (0x9e3480, 106 B): `OBJGPIO` active-low (`+0x75f == 0`) polarity lookup
  - _nv051645rm (0x94d970, 128 B): PWM raw period `(clk_khz * 1000) / freq_hz` via `_nv051644rm`
  - _nv027021rm (0x464d70, 146 B): `FAN_COOLER` active `GET_STATUS` copy (`+0x0c -> +0x04`, zero `+0x08..+0x18`)
  - _nv018075rm (0x9401e0, 153 B): `BOARDOBJ` status byte copy via `*(i16*)*obj` back-offset
  - _nv029906rm (0x9e1e90, 154 B): cached `OBJGPIO` `outHwEnum` (`+0x763`/`+0x764`) setter (with `lfence`)
  - _nv051343rm (0x92ab10, 162 B): `SCI_FAN` (`0xa`) / `0xe..=0x11` max-period (`0x1fff`/`0xfff`) + clock query
  - _nv051644rm (0x94d890, 216 B): PWM clock source bitmask dispatcher (`bt %rdx, %rax`, 4 vtable paths)
  - _nv051329rm (0x933360, 236 B): `NV_PGC6_SCI_FAN_CFG0`/`CFG1` period, duty, and `!bit31` done read
  - _nv029905rm (0x9e1f30, 254 B): cached `OBJGPIO` `outHwEnum` (`+0x763`/`+0x764`) getter
  - _nv051586rm (0x96daa0, 339 B): PWM source resolver from cached `OBJGPIO` + `NV_PGC6_SCI_FAN_CFG0`
  - _nv030029rm (0x9e2030, 342 B): cached `OBJGPIO` pin enables/data (`+0x760..+0x75d`) getter

Deferred (17 of 32, 19,995 B total — larger serializers/parsers/orchestrators):
  - _nv027163rm (0x46ddb0, 247 B), _nv027026rm (0x464c60, 261 B), _nv027027rm (0x465560, 277 B),
    _nv051635rm (0x96cc30, 300 B), _nv057638rm (0x463730, 330 B), _nv059252rm (0xa883d0, 332 B),
    _nv059254rm (0xa8bf50, 526 B), _nv027022rm (0x465a90, 546 B), _nv027035rm (0x4656e0, 593 B),
    _nv027031rm (0x4652e0, 636 B), _nv013269rm (0x466140, 713 B), _nv059910rm (0x2b6ab0, 1225 B),
    _nv013029rm (0x2b40f0, 1255 B), _nv013030rm (0x2b45e0, 1311 B), _nv027074rm (0x45dc70, 2085 B),
    _nv019486rm (0x086bc0, 3346 B), _nv013040rm (0x293480, 6012 B).

Stock `[A]` quirks verified by this oracle:
  1. `_nv051586rm` has no PRI bus-fault check (`0xbadf5040`/`0xffffffff` yield `0xa`).
  2. `_nv051586rm` reads `NV_PGC6_SCI_FAN_CFG0` (`0x118f10`) before checking `pin == 16`,
     `off_enable == 1`, and `on_enable == 1`.
  3. `_nv051586rm` returns `0` on `_nv029905rm`/`_nv030029rm` errors; maps VID `0x57 -> 5`, `0x5d -> 4`.
  4. `_nv051339rm`/`_nv059264rm` perform two separate 1-byte writes (`(raw >> 24) & 0xff`, then bit 0),
     and write `*pEnabled = 0` before returning `0x56` (`NV_ERR_NOT_SUPPORTED`).
  5. `_nv051644rm` dispatches all 64 bits via `bt %rdx, %rax` mod 64 (`0x41`/`0x42` alias `0x6`,
     `0x43` aliases `0xfff0fc03f8`, `0x4a` aliases `0x3fc00`, `0x58` aliases `0xf000000`).
  6. `_nv051645rm` initializes its local `clk_khz` slot (passed as `_nv051644rm`'s `r8`) to `0`, then
     computes 32-bit `(clk_khz * 1000) / freq_hz` with no zero-divisor guard (`UC_ERR_EXCEPTION`),
     no overflow guard, and no `value_mask` check.
  7. `_nv051343rm` writes `*pMaxPeriod` and `*pClkHz = 0` before returning `0xffff` on zero clock.
  8. `_nv051329rm` outputs `done = (~cfg1 >> 31) & 1`, skipping `0x118f10` when `pPeriod == NULL`
     and `0x118f14` when both `pDutyCycle` and `pDone` are `NULL`.
  9. `_nv059084rm` returns raw unmasked `0x204b0` (including `0` and PRI faults).
 10. `_nv030029rm` writes in reverse entry order: `+0x760 -> arg3`, `+0x75f -> arg4`,
     `+0x75e -> arg5`, `+0x75d -> arg6`.
 11. `_nv030016rm` rejects `func > 0xfe`, indexes `0x360 + func * 4`, returns `1` iff `+0x75f == 0`.
 12. `_nv018075rm` checks `rsi == NULL` before `rdx == NULL` and preserves `rdx` across `_nv046744rm(0xc5)`.
 13. `_nv029906rm` contains `lfence` (`0f ae e8`) at `+0x10` between the `0x25dc` check and `0x35d0` read.

Every check runs identically under `python3`, `python3 -O`, and `python3 -OO` (no bare `assert`).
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

TEXT, DATA, STACK, STOP, STUBS = 0x10000000, 0x30000000, 0x40000000, 0x50000000, 0x70000000
DATA_SIZE, STACK_SIZE = 0x60000, 0x20000
FRAME_BASE, RSP_BASE = STACK + 0x10000, STACK + 0x1E000
GPU, PMGR, THERM, SUB_1F70, SUB_2058, SUB_22C8, SUB_22C8_11B8, GPIO = (DATA + 0x8000 * i for i in range(8))
OBJ_BUF, VTABLE_BUF, SRC_BUF, DST_BUF = (DATA + 0x40000 + 0x400 * i for i in range(4))
OUT_A, OUT_B, OUT_C, OUT_D = (DATA + 0x41000 + 0x20 * i for i in range(4))
INDIRECT_RAX = STUBS
STUB_NAMES = ("CLK_2B0", "CLK_190", "CLK_1E0", "CLK_1680", "CLK_1E8")
STUB_ADDRS = {name: STUBS + 0x20 + 0x10 * i for i, name in enumerate(STUB_NAMES)}

STATUS_OK, STATUS_INVALID_ARGUMENT, STATUS_INVALID_INDEX = 0x00, 0x1F, 0x2C
STATUS_INVALID_POINTER, STATUS_INVALID_REQUEST, STATUS_INVALID_STATE = 0x3D, 0x3F, 0x40
STATUS_NOT_SUPPORTED, STATUS_GENERIC = 0x56, 0xFFFF
REG_THERM_PWM0, REG_THERM_MAX_FAN_EVENTS = 0x200D8, 0x204B0
REG_SCI_FAN_CFG0, REG_SCI_FAN_CFG1 = 0x118F10, 0x118F14
CLK_MASK_THERM, CLK_MASK_PMGR, CLK_MASK_1F70, CLK_MASK_22C8 = 0xFFF0FC03F8, 0x6, 0xF000000, 0x3FC00

PINNED_ROOTS: dict[str, tuple[int, int]] = {
    "_nv059084rm": (0xA8A610, 28), "_nv027023rm": (0x4649F0, 42), "_nv051339rm": (0x933570, 106),
    "_nv059264rm": (0xA88710, 106), "_nv030016rm": (0x9E3480, 106), "_nv051645rm": (0x94D970, 128),
    "_nv027021rm": (0x464D70, 146), "_nv018075rm": (0x9401E0, 153), "_nv029906rm": (0x9E1E90, 154),
    "_nv051343rm": (0x92AB10, 162), "_nv051644rm": (0x94D890, 216), "_nv051329rm": (0x933360, 236),
    "_nv029905rm": (0x9E1F30, 254), "_nv051586rm": (0x96DAA0, 339), "_nv030029rm": (0x9E2030, 342),
}
PINNED_HOOKED: dict[str, tuple[int, int]] = {
    "_nv053907rm": (0x5DEE90, 94), "_nv047869rm": (0x0195B0, 70), "_nv046745rm": (0xB03420, 13),
    "_nv046744rm": (0xB033E0, 59), "_nv029968rm": (0x9E29F0, 252), "_nv030023rm": (0x9E2E40, 79),
}
ROOTS = tuple(PINNED_ROOTS)


def _gpio_entry(table_idx: int, pin: int) -> int:
    return GPIO + table_idx * 640 + pin * 10


class FanCoolerOracle:
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_HOOK_MEM_READ, UC_HOOK_MEM_WRITE, UC_MODE_64, UC_PROT_READ, UC_PROT_WRITE, UC_PROT_EXEC, Uc
        from unicorn import x86_const as x86

        self._rax, self._rbp, self._rsp, self._rip, self._rdx, self._r12d = (
            x86.UC_X86_REG_RAX, x86.UC_X86_REG_RBP, x86.UC_X86_REG_RSP, x86.UC_X86_REG_RIP, x86.UC_X86_REG_RDX, x86.UC_X86_REG_R12D,
        )
        self._saved_regs = (x86.UC_X86_REG_RBX, x86.UC_X86_REG_R12, x86.UC_X86_REG_R13, x86.UC_X86_REG_R14, x86.UC_X86_REG_R15)
        self._arg_regs = (x86.UC_X86_REG_RDI, x86.UC_X86_REG_RSI, x86.UC_X86_REG_RDX, x86.UC_X86_REG_RCX, x86.UC_X86_REG_R8, x86.UC_X86_REG_R9)
        self.checks = 0
        self.entry_counts = {name: 0 for name in ROOTS}
        self.trace: list[tuple] = []
        self.pcs: list[int] = []
        self._capture_pcs = False
        self.reads: list[tuple[int, int]] = []
        self._capture_reads = False
        self.writes: list[tuple[int, int, int]] = []
        self._capture_writes = False
        self.reg_seq: list[tuple[int, int]] | None = None
        self.mock_state: dict[str, object] = {}
        self._active_root: str | None = None
        self._hook_by_addr: dict[int, Callable[[], None]] = {}
        self._sub_hooks: dict[int, Callable[[], None]] = {}

        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            symtab, text_sec, rela_sec = (elf.get_section_by_name(n) for n in (".symtab", ".text", ".rela.text"))
            if None in (symtab, text_sec, rela_sec):
                raise RuntimeError("missing required ELF section (.symtab/.text/.rela.text)")
            all_syms = list(symtab.iter_symbols())
            text = bytearray(text_sec.data())
            text_idx = elf.get_section_index(".text")
            relas = sorted((r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"]) for r in rela_sec.iter_relocations())

        grouped: dict[str, list] = {}
        by_addr: dict[int, str] = {}
        for sym in all_syms:
            if sym.name:
                grouped.setdefault(sym.name, []).append(sym)
                if sym["st_shndx"] == text_idx and sym["st_size"]:
                    val = sym["st_value"]
                    if val in by_addr and by_addr[val] != sym.name:
                        raise RuntimeError(f"duplicate .text entry at {val:#x}: {by_addr[val]!r} vs {sym.name!r}")
                    by_addr[val] = sym.name

        self.syms: dict[str, tuple[int, int]] = {}
        for name, expected in {**PINNED_ROOTS, **PINNED_HOOKED}.items():
            matches = grouped.get(name, [])
            if len(matches) != 1 or matches[0]["st_shndx"] != text_idx:
                raise RuntimeError(f"expected unique .text symbol {name}, found {len(matches)}")
            actual = (matches[0]["st_value"], matches[0]["st_size"])
            if actual != expected:
                raise RuntimeError(f"pinned mismatch for {name}: got {actual}, expected {expected}")
            self.syms[name] = actual

        # Patch PC32/PLT32 relocations strictly within pinned root functions.
        rela_offs = [r[0] for r in relas]
        for name in ROOTS:
            start, size = self.syms[name]
            for off, kind, sym_idx, addend in relas[bisect.bisect_left(rela_offs, start):bisect.bisect_left(rela_offs, start + size)]:
                if not (start <= off and off + 4 <= start + size) or kind not in (2, 4):
                    raise RuntimeError(f"invalid relocation (type {kind}) in {name} at {off:#x}")
                target = all_syms[sym_idx]
                if target.name == "__x86_indirect_thunk_rax":
                    addr = INDIRECT_RAX
                elif target["st_shndx"] == text_idx and target.name:
                    if target.name not in self.syms:
                        raise RuntimeError(f"unexpected callee {target.name!r} in {name}")
                    addr = TEXT + target["st_value"]
                elif (
                    target["st_shndx"] == text_idx
                    and not target.name
                    and target["st_info"]["type"] == "STT_SECTION"
                    and name == "_nv030016rm"
                    and target["st_value"] + addend + 4 == self.syms["_nv030023rm"][0]
                ):
                    addr = TEXT + target["st_value"]
                else:
                    raise RuntimeError(f"unexpected relocation target {target.name!r} sec={target['st_shndx']} in {name}")
                rel = addr + addend - (TEXT + off)
                if not (-0x80000000 <= rel <= 0x7FFFFFFF):
                    raise RuntimeError(f"PC32 overflow in {name} at {off:#x}: {rel:#x}")
                struct.pack_into("<i", text, off, rel)

        self._text = bytes(text)
        self._exec_ranges = tuple((TEXT + st, TEXT + st + sz) for st, sz in PINNED_ROOTS.values()) + ((STOP, STOP + 1), (STUBS, STUBS + 0x1000))
        rx, rw = UC_PROT_READ | UC_PROT_EXEC, UC_PROT_READ | UC_PROT_WRITE
        self.mu = Uc(UC_ARCH_X86, UC_MODE_64)
        # Map full `.text` RX (execution restricted to pinned root ranges in `_on_code`).
        self.mu.mem_map(TEXT, (len(self._text) + 0xFFF) & ~0xFFF, rx)
        self.mu.mem_write(TEXT, self._text)
        self.mu.mem_map(DATA, DATA_SIZE, rw)
        self.mu.mem_map(STACK, STACK_SIZE, rw)
        self.mu.mem_map(STOP, 0x1000, rx)
        self.mu.mem_map(STUBS, 0x1000, rx)
        self.mu.mem_write(STOP, b"\xF4")

        self._hook_by_addr = {
            INDIRECT_RAX: self._on_indirect_rax,
            TEXT + self.syms["_nv053907rm"][0]: self._stub_reg_read32,
            TEXT + self.syms["_nv047869rm"][0]: self._stub_log,
            TEXT + self.syms["_nv046745rm"][0]: self._stub_diag_46745,
            TEXT + self.syms["_nv046744rm"][0]: self._stub_diag_46744,
            TEXT + self.syms["_nv029968rm"][0]: lambda: self._stub_gpio("gpio_pin_seq", "gpio_pin"),
            TEXT + self.syms["_nv030023rm"][0]: lambda: self._stub_gpio("gpio_valid_seq", "gpio_valid"),
            **{addr: (lambda n=name: self._stub_clk(n)) for name, addr in STUB_ADDRS.items()},
        }
        self._sub_hooks = {
            TEXT + self.syms["_nv029905rm"][0]: self._stub_nv029905rm,
            TEXT + self.syms["_nv030029rm"][0]: self._stub_nv030029rm,
        }
        self.mu.hook_add(UC_HOOK_CODE, self._on_code)
        self.mu.hook_add(UC_HOOK_MEM_READ, self._on_read, begin=DATA, end=DATA + DATA_SIZE - 1)
        self.mu.hook_add(UC_HOOK_MEM_WRITE, self._on_write, begin=DATA, end=DATA + DATA_SIZE - 1)

    def _ret(self, value: int = 0) -> None:
        self.mu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        rsp = self.mu.reg_read(self._rsp)
        ret_addr = struct.unpack("<Q", self.mu.mem_read(rsp, 8))[0]
        self.mu.reg_write(self._rsp, rsp + 8)
        self.mu.reg_write(self._rip, ret_addr)

    def _args(self) -> tuple[int, ...]:
        return tuple(self.mu.reg_read(r) for r in self._arg_regs)

    def _on_code(self, _uc, addr: int, _size: int, _user) -> None:
        if self._capture_pcs:
            self.pcs.append(addr)
        if self._active_root == "_nv051586rm" and addr in self._sub_hooks:
            self._sub_hooks[addr]()
            return
        handler = self._hook_by_addr.get(addr)
        if handler is not None:
            handler()
            return
        if not any(lo <= addr < hi for lo, hi in self._exec_ranges):
            raise RuntimeError(f"unexpected execution outside pinned roots at {addr:#x}")

    def _on_read(self, _uc, _access: int, addr: int, size: int, _value: int, _user) -> None:
        if self._capture_reads:
            self.reads.append((addr, size))

    def _on_write(self, _uc, _access: int, addr: int, size: int, value: int, _user) -> None:
        if self._capture_writes:
            self.writes.append((addr, size, value & ((1 << (size * 8)) - 1)))

    def _on_indirect_rax(self) -> None:
        target = self.mu.reg_read(self._rax)
        if target not in STUB_ADDRS.values():
            raise RuntimeError(f"unexpected indirect target {target:#x}")
        self.mu.reg_write(self._rip, target)

    def _stub_reg_read32(self) -> None:
        rdi, rsi, rdx, rcx, r8 = self._args()[:5]
        if (rsi, rdx, r8) != (0, 0, 0) or rdi != GPU + 0x4120:
            raise RuntimeError(f"unexpected _nv053907rm args: {(hex(rdi), rsi, rdx, hex(rcx), r8)}")
        if not self.reg_seq:
            raise RuntimeError(f"exhausted reg_seq on read of {rcx:#x}")
        exp_reg, val = self.reg_seq.pop(0)
        if exp_reg != rcx:
            raise RuntimeError(f"reg read order mismatch: got {rcx:#x}, expected {exp_reg:#x}")
        self.trace.append(("reg_read", rcx, val))
        self._ret(val)

    def _stub_log(self) -> None:
        rdi, rsi, rdx, rcx, _, _ = self._args()
        # Only `_nv051586rm` passes explicit 3rd/4th format args (`rdx`, `rcx`).
        self.trace.append(("log", rdi, rsi, rdx, rcx) if self._active_root == "_nv051586rm" else ("log", rdi, rsi))
        self._ret(0)

    def _stub_diag_46745(self) -> None:
        self.trace.append(("diag_46745", self._args()[0]))
        self._ret(0)

    def _stub_diag_46744(self) -> None:
        self.trace.append(("diag_46744", self._args()[0]))
        # Clobber caller-saved %rdx in the opposite direction to prove restoration for both 0 and non-0.
        clobber = 0xDEAD_BEEF_CAFE_BABE if self.mu.reg_read(self._rdx) == 0 else 0
        self.mu.reg_write(self._rdx, clobber)
        self._ret(0)

    def _pop_seq(self, key: str, label: str):
        seq = self.mock_state.get(key)
        if not seq:
            raise RuntimeError(f"exhausted {key} on {label}")
        return seq.pop(0)  # type: ignore[union-attr]

    def _stub_gpio(self, seq_key: str, label: str) -> None:
        rdi, rsi = self._args()[:2]
        val = self._pop_seq(seq_key, f"({rdi:#x}, {rsi})")
        self.trace.append((label, rdi, rsi, val))
        self._ret(val)

    def _stub_clk(self, name: str) -> None:
        rdi, rsi, rdx, rcx, r8, r9 = self._args()
        val = self._pop_seq("clk_seq", name)
        if name == "CLK_2B0":
            self.trace.append(("clk", name, rdi, rsi, rdx))
        else:
            if r9 != 0:
                raise RuntimeError(f"unexpected {name} r9={r9:#x}")
            self.trace.append(("clk", name, rdi, rsi, rdx, rcx, self.ru32(r8) if r8 else None))
            if "clk_write_out" in self.mock_state:
                out_val = int(self.mock_state.pop("clk_write_out"))  # type: ignore[arg-type]
                if not r8:
                    raise RuntimeError(f"{name} got clk_write_out with null r8")
                self.wu32(r8, out_val)
        self._ret(val)

    def _stub_nv029905rm(self) -> None:
        rdi, rsi, rdx, rcx = self._args()[:4]
        if rcx != 0:
            raise RuntimeError(f"unexpected _nv029905rm rcx={rcx:#x}")
        status, hw_enum = self._pop_seq("nv029905_seq", f"pin={rsi}")
        self.trace.append(("nv029905", rdi, rsi, status, hw_enum))
        if status == 0 and rdx:
            self.wb(rdx, hw_enum)
        self._ret(status)

    def _stub_nv030029rm(self) -> None:
        rdi, rsi, rdx, rcx, r8, r9 = self._args()
        if (rcx, r9) != (0, 0):
            raise RuntimeError(f"unexpected _nv030029rm unused out-ptrs: {(hex(rcx), hex(r9))}")
        status, off_en, on_en = self._pop_seq("nv030029_seq", f"pin={rsi}")
        self.trace.append(("nv030029", rdi, rsi, status, off_en, on_en))
        if status == 0:
            if rdx:
                self.wb(rdx, off_en)
            if r8:
                self.wb(r8, on_en)
        self._ret(status)

    def reset(self) -> None:
        self.mu.mem_write(DATA, b"\x00" * DATA_SIZE)
        # Poison STACK so zero-initialized stack locals (e.g. _nv051645rm) are genuinely proven.
        self.mu.mem_write(STACK, b"\xAA" * STACK_SIZE)
        self.trace.clear()
        self.pcs.clear()
        self._capture_pcs = False
        self.reads.clear()
        self._capture_reads = False
        self.writes.clear()
        self._capture_writes = False
        self.reg_seq = None
        self.mock_state.clear()
        self.mu.reg_write(self._rbp, FRAME_BASE)
        for i, r in enumerate(self._saved_regs):
            self.mu.reg_write(r, 0x5A5A_0000_0000_0000 + i)

    def _wr(self, fmt: str, addr: int, val: int) -> None:
        self.mu.mem_write(addr, struct.pack(fmt, val))

    def _rd(self, fmt: str, addr: int) -> int:
        return struct.unpack(fmt, self.mu.mem_read(addr, struct.calcsize(fmt)))[0]

    wb = lambda self, a, v: self._wr("<B", a, v & 0xFF)
    ws16 = lambda self, a, v: self._wr("<h", a, v)
    wu32 = lambda self, a, v: self._wr("<I", a, v & 0xFFFFFFFF)
    wu64 = lambda self, a, v: self._wr("<Q", a, v & 0xFFFFFFFFFFFFFFFF)
    rb = lambda self, a: self._rd("<B", a)
    ru32 = lambda self, a: self._rd("<I", a)
    ru64 = lambda self, a: self._rd("<Q", a)

    def check(self, cond: bool, msg: str) -> None:
        if not cond:
            raise RuntimeError(f"FAIL: {msg}")
        self.checks += 1

    def _assert_consumed(self, name: str) -> None:
        self.check(not self.reg_seq, f"{name} left unconsumed reg_seq: {self.reg_seq}")
        for key in ("gpio_pin_seq", "gpio_valid_seq", "clk_seq", "nv029905_seq", "nv030029_seq"):
            self.check(not self.mock_state.get(key), f"{name} left unconsumed {key}")
        self.check("clk_write_out" not in self.mock_state, f"{name} left unconsumed clk_write_out")

    def call(
        self,
        name: str,
        *args: int,
        capture_writes: bool = True,
        capture_reads: bool = False,
        capture_pcs: bool = False,
    ) -> int:
        self.entry_counts[name] += 1
        self._active_root = name
        self.pcs.clear()
        self._capture_pcs = capture_pcs
        self.reads.clear()
        self._capture_reads = capture_reads
        self.writes.clear()
        self._capture_writes = capture_writes
        saved_in = [self.mu.reg_read(r) for r in self._saved_regs]
        self.mu.reg_write(self._rsp, RSP_BASE - 8)
        self.wu64(RSP_BASE - 8, STOP)
        self.mu.reg_write(self._rbp, FRAME_BASE)
        for i, r in enumerate(self._arg_regs):
            self.mu.reg_write(r, args[i] if i < len(args) else 0)
        try:
            self.mu.emu_start(TEXT + self.syms[name][0], STOP, timeout=5_000_000, count=20_000)
        finally:
            self._capture_pcs = False
            self._capture_reads = False
            self._capture_writes = False
            self._active_root = None
        self.check(self.mu.reg_read(self._rip) == STOP, f"{name} did not return to STOP")
        self.check(self.mu.reg_read(self._rsp) == RSP_BASE, f"{name} RSP imbalance")
        self.check(self.mu.reg_read(self._rbp) == FRAME_BASE, f"{name} RBP imbalance")
        self.check([self.mu.reg_read(r) for r in self._saved_regs] == saved_in, f"{name} clobbered callee-saved regs")
        self._assert_consumed(name)
        return self.mu.reg_read(self._rax)

    def _check_log_diag(self, fn: str, args: tuple[int, ...], status: int, mod_id: int, line: int, label: str = "diag") -> None:
        ret = self.call(fn, *args)
        self.check(
            ret == status and not self.writes and self.trace == [("log", mod_id, line << 16), ("diag_46745", line)],
            f"{fn} {label} line={line:#x}",
        )

    def _expect_log_diag(self, fn: str, args: tuple[int, ...], status: int, mod_id: int, line: int) -> None:
        self.reset()
        self._check_log_diag(fn, args, status, mod_id, line)

    def _setup_gpio(self, *, pin_count: int = 32, table_count: int = 2, pin: int = 16, table_idx: int = 1) -> int:
        self.wu32(GPIO + 0x25DC, pin_count)
        self.wu32(GPIO + 0x330, table_count)
        self.wu32(GPIO + 0x35D0 + pin * 4, table_idx)
        return _gpio_entry(table_idx, pin)

    def _setup_clk_ptrs(self, *, include_22c8: bool = True, include_11b8: bool = True) -> None:
        self.wu64(GPU + 0x2078, THERM)
        self.wu64(GPU + 0x1F70, SUB_1F70)
        self.wu64(GPU + 0x2058, SUB_2058)
        self.wu64(SUB_2058 + 0x2B0, STUB_ADDRS["CLK_2B0"])
        self.wu64(THERM + 0x190, STUB_ADDRS["CLK_190"])
        self.wu64(PMGR + 0x1E0, STUB_ADDRS["CLK_1E0"])
        self.wu64(SUB_1F70 + 0x1680, STUB_ADDRS["CLK_1680"])
        if include_22c8:
            self.wu64(GPU + 0x22C8, SUB_22C8)
            if include_11b8:
                self.wu64(SUB_22C8 + 0x11B8, SUB_22C8_11B8)
                self.wu64(SUB_22C8_11B8 + 0x1E8, STUB_ADDRS["CLK_1E8"])

    def _test_max_fan_event_read(self) -> None:
        for raw in (0, 0x60, 0xBADF5040, 0xFFFFFFFF):
            self.reset()
            self.reg_seq = [(REG_THERM_MAX_FAN_EVENTS, raw)]
            ret = self.call("_nv059084rm", GPU)
            self.check(ret == raw and not self.writes and self.trace == [("reg_read", REG_THERM_MAX_FAN_EVENTS, raw)], f"nv059084 {raw:#x}")

    def _test_sharing_enable_helpers(self) -> None:
        for fn, valid_src, reg, mod_id, line in (
            ("_nv051339rm", 0xA, REG_SCI_FAN_CFG0, 0xE699A3F, 0x533),
            ("_nv059264rm", 0x3, REG_THERM_PWM0, 0xE3B8DFD, 0x17B),
        ):
            self._expect_log_diag(fn, (GPU, 0, valid_src, 0), STATUS_INVALID_POINTER, mod_id, line)
            self.reset()
            self.wb(OUT_A, 0xAA)
            ret = self.call(fn, GPU, 0, valid_src ^ 1, OUT_A)
            self.check(ret == STATUS_NOT_SUPPORTED and not self.trace and self.writes == [(OUT_A, 1, 0)], f"{fn} bad src")
            for raw in (0x0000_0000, 0x0100_0000, 0xFF00_0000, 0xFE00_0000, 0x0800_0000):
                self.reset()
                self.wb(OUT_A, 0x55)
                self.reg_seq = [(reg, raw)]
                hi = (raw >> 24) & 0xFF
                bit = hi & 1
                ret = self.call(fn, GPU, 0, valid_src, OUT_A)
                self.check(
                    ret == STATUS_OK and self.rb(OUT_A) == bit and self.trace == [("reg_read", reg, raw)]
                    and self.writes == [(OUT_A, 1, hi), (OUT_A, 1, bit)],
                    f"{fn} raw={raw:#x}",
                )

    def _test_sci_fan_period_duty(self) -> None:
        self._expect_log_diag("_nv051329rm", (GPU, 0, 0xA, 0, 0, 0), STATUS_INVALID_REQUEST, 0xE699A3F, 0x4AC)
        self.reset()
        ret = self.call("_nv051329rm", GPU, 0, 0x3, OUT_A, OUT_B, OUT_C)
        self.check(ret == STATUS_INVALID_INDEX and not self.writes and not self.trace, "nv051329 bad src")
        # Exercise all 13 retained period bits (including bits 10-12) alongside discarded bit 13.
        self.reset()
        self.reg_seq = [(REG_SCI_FAN_CFG0, 0x0900_3FFF)]
        ret = self.call("_nv051329rm", GPU, 0, 0xA, OUT_A, 0, 0)
        self.check(
            ret == STATUS_OK and self.writes == [(OUT_A, 4, 0x1FFF)]
            and self.trace == [("reg_read", REG_SCI_FAN_CFG0, 0x0900_3FFF)],
            "nv051329 cfg0=0x09003fff -> 0x1fff",
        )
        for cfg1, duty, done in ((0x0000_231A, 0x031A, 1), (0x8000_1FFF, 0x1FFF, 0)):
            combos = (
                ((OUT_A, 0, 0), [(REG_SCI_FAN_CFG0, 0x0900_23E8)], [(OUT_A, 4, 0x03E8)]),
                ((0, OUT_B, 0), [(REG_SCI_FAN_CFG1, cfg1)], [(OUT_B, 4, duty)]),
                ((0, 0, OUT_C), [(REG_SCI_FAN_CFG1, cfg1)], [(OUT_C, 1, done)]),
                ((OUT_A, OUT_B, 0), [(REG_SCI_FAN_CFG0, 0x0900_03E8), (REG_SCI_FAN_CFG1, cfg1)], [(OUT_A, 4, 0x03E8), (OUT_B, 4, duty)]),
                ((OUT_A, 0, OUT_C), [(REG_SCI_FAN_CFG0, 0x0900_23E8), (REG_SCI_FAN_CFG1, cfg1)], [(OUT_A, 4, 0x03E8), (OUT_C, 1, done)]),
                ((0, OUT_B, OUT_C), [(REG_SCI_FAN_CFG1, cfg1)], [(OUT_B, 4, duty), (OUT_C, 1, done)]),
                ((OUT_A, OUT_B, OUT_C), [(REG_SCI_FAN_CFG0, 0x0900_03E8), (REG_SCI_FAN_CFG1, cfg1)], [(OUT_A, 4, 0x03E8), (OUT_B, 4, duty), (OUT_C, 1, done)]),
            )
            for ptrs, seq, exp_writes in combos:
                self.reset()
                self.reg_seq = list(seq)
                ret = self.call("_nv051329rm", GPU, 0, 0xA, *ptrs)
                self.check(
                    ret == STATUS_OK and self.writes == exp_writes
                    and self.trace == [("reg_read", r, v) for r, v in seq],
                    f"nv051329 ptrs={ptrs} cfg1={cfg1:#x}",
                )

    def _test_max_period_and_clk(self) -> None:
        self._expect_log_diag("_nv051343rm", (GPU, 0, 0xA, 0, 0), STATUS_INVALID_REQUEST, 0xEB7E281, 0x7FD)
        for bad_src in (0, 1, 3, 9, 0xB, 0xD, 0x12):
            self.reset()
            self._setup_clk_ptrs()
            ret = self.call("_nv051343rm", GPU, 0, bad_src, OUT_A, OUT_B)
            self.check(ret == STATUS_INVALID_INDEX and not self.writes and not self.trace, f"nv051343 bad={bad_src}")
        for src, exp_max in ((0xA, 0x1FFF), (0xE, 0xFFF), (0xF, 0xFFF), (0x10, 0xFFF), (0x11, 0xFFF)):
            for clk_hz, exp_ret in ((27_000_000, STATUS_OK), (0, STATUS_GENERIC)):
                self.reset()
                self._setup_clk_ptrs()
                self.wu32(OUT_A, 0xDEAD_BEEF)
                self.wu32(OUT_B, 0xDEAD_BEEF)
                self.mock_state["clk_seq"] = [clk_hz]
                ret = self.call("_nv051343rm", GPU, 0, src, OUT_A, OUT_B)
                self.check(
                    ret == exp_ret and self.writes == [(OUT_A, 4, exp_max), (OUT_B, 4, clk_hz)]
                    and self.trace == [("clk", "CLK_2B0", GPU, SUB_2058, 1)],
                    f"nv051343 src={src} clk={clk_hz}",
                )
        self.reset()
        self._setup_clk_ptrs()
        self.check(self.call("_nv051343rm", GPU, 0, 0xA, OUT_A, 0) == STATUS_OK and self.writes == [(OUT_A, 4, 0x1FFF)] and not self.trace, "nv051343 max only")
        self.reset()
        self._setup_clk_ptrs()
        self.mock_state["clk_seq"] = [108_000_000]
        self.check(
            self.call("_nv051343rm", GPU, 0, 0xE, 0, OUT_B) == STATUS_OK
            and self.writes == [(OUT_B, 4, 108_000_000)]
            and self.trace == [("clk", "CLK_2B0", GPU, SUB_2058, 1)],
            "nv051343 clk only",
        )

    def _test_pwm_clk_dispatch_and_period(self) -> None:
        from unicorn import UC_ERR_EXCEPTION, UcError

        # Sweep 0..127 (all 64 bits plus their mod-64 aliases) to prove every branch mask exactly.
        for src in range(128):
            bit = src & 63
            self.reset()
            self._setup_clk_ptrs()
            if (CLK_MASK_THERM >> bit) & 1:
                stub, exp_rsi = "CLK_190", THERM
            elif (CLK_MASK_PMGR >> bit) & 1:
                stub, exp_rsi = "CLK_1E0", PMGR
            elif (CLK_MASK_1F70 >> bit) & 1:
                stub, exp_rsi = "CLK_1680", SUB_1F70
            elif (CLK_MASK_22C8 >> bit) & 1:
                stub, exp_rsi = "CLK_1E8", SUB_22C8_11B8
            else:
                ret = self.call("_nv051644rm", GPU, PMGR, src, 7, OUT_A)
                self.check(ret == STATUS_NOT_SUPPORTED and not self.writes and not self.trace, f"nv051644 unsup={src:#x}")
                continue
            self.mock_state["clk_seq"] = [0x1234]
            self.mock_state["clk_write_out"] = 27_000
            self.wu32(OUT_A, 0xCAFEBABE)
            ret = self.call("_nv051644rm", GPU, PMGR, src, 7, OUT_A)
            self.check(
                ret == 0x1234 and not self.writes and self.ru32(OUT_A) == 27_000
                and self.trace == [("clk", stub, GPU, exp_rsi, src, 7, 0xCAFEBABE)],
                f"nv051644 src={src:#x} -> {stub}",
            )

        for inc22, inc11 in ((False, False), (True, False)):
            self.reset()
            self._setup_clk_ptrs(include_22c8=inc22, include_11b8=inc11)
            ret = self.call("_nv051644rm", GPU, PMGR, 10, 0, OUT_A)
            self.check(ret == STATUS_INVALID_STATE and not self.writes and self.trace == [("log", 0xE4C5D4F, 0x2FD0000)], f"nv051644 null sub ({inc22},{inc11})")

        self._expect_log_diag("_nv051645rm", (GPU, PMGR, 10, 25_000, 0), STATUS_INVALID_POINTER, 0xE4C5D4F, 0x27B)
        self.reset()
        self._setup_clk_ptrs()
        self.wu32(OUT_A, 0x77777777)
        self.check(self.call("_nv051645rm", GPU, PMGR, 0, 25_000, OUT_A) == STATUS_NOT_SUPPORTED and not self.writes and not self.trace, "nv051645 err pass")

        for clk_khz, freq_hz in ((27_000, 25_000), (108_000, 25_000), (27_000, 1), (5_000_000, 1_000)):
            self.reset()
            self._setup_clk_ptrs()
            self.mock_state["clk_seq"] = [0]
            self.mock_state["clk_write_out"] = clk_khz
            exp = ((clk_khz * 1000) & 0xFFFFFFFF) // freq_hz
            ret = self.call("_nv051645rm", GPU, PMGR, 10, freq_hz, OUT_A)
            self.check(
                ret == STATUS_OK and self.writes == [(OUT_A, 4, exp)]
                and self.trace == [("clk", "CLK_1E8", GPU, SUB_22C8_11B8, 10, 0, 0)],
                f"nv051645 clk={clk_khz} freq={freq_hz}",
            )

        # Exact stock unsigned division `div r12d` (`41 f7 f4`) at `_nv051645rm+0x3c` (`0x94d9ac`).
        off_51645 = self.syms["_nv051645rm"][0]
        div_addr = TEXT + off_51645 + 0x3C
        self.check(self._text[off_51645 + 0x3C:off_51645 + 0x3F] == b"\x41\xF7\xF4", "nv051645 div r12d missing")
        self.reset()
        self._setup_clk_ptrs()
        self.wu32(OUT_A, 0xDEAD_BEEF)
        self.mock_state["clk_seq"] = [0]
        self.mock_state["clk_write_out"] = 27_000
        exc_errno = None
        fault_rip = None
        fault_div = None
        try:
            self.call("_nv051645rm", GPU, PMGR, 10, 0, OUT_A)
        except UcError as exc:
            exc_errno = exc.errno
            fault_rip = self.mu.reg_read(self._rip)
            fault_div = self.mu.reg_read(self._r12d)
        self.check(
            exc_errno == UC_ERR_EXCEPTION and fault_rip == div_addr and fault_div == 0
            and not self.writes and self.ru32(OUT_A) == 0xDEAD_BEEF
            and self.trace == [("clk", "CLK_1E8", GPU, SUB_22C8_11B8, 10, 0, 0)],
            f"nv051645 div0 errno={exc_errno} rip={None if fault_rip is None else hex(fault_rip)} r12d={fault_div}",
        )
        self._assert_consumed("_nv051645rm div0")

    def _setup_boardobj(self, obj: int, back_off: int, marker: int, *, vtable_addr: int = VTABLE_BUF) -> int:
        # Guard against overwriting the 8-byte vtable pointer at [obj, obj + 8).
        rel = -back_off
        overlaps_vptr = 0 <= rel < 8
        self.check(
            not overlaps_vptr or (rel == 0 and (vtable_addr & 0xFF) == (marker & 0xFF)),
            f"boardobj marker at off={rel} corrupts vtable pointer {vtable_addr:#x}",
        )
        self.wu64(obj, vtable_addr)
        self.ws16(vtable_addr, back_off)
        if not overlaps_vptr:
            self.wb(obj - back_off, marker)
        self.check(self.ru64(obj) == vtable_addr, f"boardobj vtable pointer corrupted at {obj:#x}")
        self.check(self.rb(obj - back_off) == (marker & 0xFF), f"boardobj marker mismatch at {obj - back_off:#x}")
        return vtable_addr

    def _test_boardobj_status_chain(self) -> None:
        for rsi, dst, exp_trace in (
            (0, DST_BUF, [("diag_46744", 0xC5), ("log", 0xE5E3C0B, 0x570000), ("diag_46745", 0x57)]),
            (0, 0, [("diag_46744", 0xC5), ("log", 0xE5E3C0B, 0x560000), ("diag_46745", 0x56)]),
            (OBJ_BUF, 0, [("log", 0xE5E3C0B, 0x560000), ("diag_46745", 0x56)]),
        ):
            self.reset()
            if rsi:
                self.wu64(OBJ_BUF, VTABLE_BUF)
                self.ws16(VTABLE_BUF, 0x10)
            ret = self.call("_nv018075rm", GPU, rsi, dst)
            self.check(ret == STATUS_INVALID_POINTER and not self.writes and self.trace == exp_trace, f"nv018075 null ({rsi:#x},{dst:#x})")

        for back_off, marker, vtable_addr in ((0x10, 0xA7, VTABLE_BUF), (-0x10, 0x5C, VTABLE_BUF), (0, 0x03, VTABLE_BUF + 0x03)):
            self.reset()
            obj = OBJ_BUF + 0x40
            if vtable_addr != VTABLE_BUF:
                # Plant a non-zero decoy at VTABLE_BUF so reading the wrong vtable slot fails loudly.
                self.ws16(VTABLE_BUF, 0x20)
            self._setup_boardobj(obj, back_off, marker, vtable_addr=vtable_addr)
            ret = self.call("_nv018075rm", GPU, obj, DST_BUF, capture_reads=True)
            self.check(
                ret == STATUS_OK
                and not self.trace
                and self.ru64(obj) == vtable_addr
                and self.reads == [(obj, 8), (vtable_addr, 2), (obj - back_off, 1)]
                and self.writes == [(DST_BUF, 1, marker)],
                f"nv018075 off={back_off}",
            )

        self.reset()
        self.wb(SRC_BUF, 0x02)
        self.check(
            self.call("_nv027023rm", GPU, 0, DST_BUF, SRC_BUF) == STATUS_INVALID_POINTER
            and not self.writes
            and self.trace == [("diag_46744", 0xC5), ("log", 0xE5E3C0B, 0x570000), ("diag_46745", 0x57)],
            "nv027023 err",
        )
        self.reset()
        obj = OBJ_BUF + 0x40
        self._setup_boardobj(obj, 0x08, 0x01)
        self.wb(SRC_BUF, 0x04)
        self.check(
            self.call("_nv027023rm", GPU, obj, DST_BUF, SRC_BUF) == STATUS_OK
            and not self.trace and self.writes == [(DST_BUF, 1, 0x01), (DST_BUF + 1, 1, 0x04)],
            "nv027023 ok",
        )

        self._expect_log_diag("_nv027021rm", (GPU, 0, 0, SRC_BUF), STATUS_INVALID_POINTER, 0xE2B36EF, 0x173)
        self._expect_log_diag("_nv027021rm", (GPU, 0, DST_BUF, 0), STATUS_INVALID_POINTER, 0xE2B36EF, 0x174)
        self.reset()
        self.wu32(SRC_BUF + 0x0C, 0x07D0)
        self.check(
            self.call("_nv027021rm", GPU, 0, DST_BUF, SRC_BUF) == STATUS_INVALID_POINTER
            and not self.writes
            and self.trace == [("diag_46744", 0xC5), ("log", 0xE5E3C0B, 0x570000), ("diag_46745", 0x57)],
            "nv027021 base err",
        )
        self.reset()
        obj = OBJ_BUF + 0x40
        self._setup_boardobj(obj, 0x08, 0x02)
        self.wb(SRC_BUF, 0x03)
        self.wu32(SRC_BUF + 0x0C, 1850)
        self.wu32(DST_BUF + 0x04, 0xDEAD_BEEF)
        self.wu64(DST_BUF + 0x08, 0xFFFF_FFFF_FFFF_FFFF)
        self.wu64(DST_BUF + 0x10, 0xAAAA_AAAA_AAAA_AAAA)
        self.check(
            self.call("_nv027021rm", GPU, obj, DST_BUF, SRC_BUF) == STATUS_OK
            and not self.trace
            and self.writes == [(DST_BUF, 1, 0x02), (DST_BUF + 1, 1, 0x03), (DST_BUF + 8, 8, 0), (DST_BUF + 16, 8, 0), (DST_BUF + 4, 4, 1850)],
            "nv027021 ok",
        )

    def _expect_gpio_oob(self, fn: str, args: tuple[int, ...], pin_cnt: int, tbl_cnt: int, pin: int, tbl_idx: int, line: int) -> None:
        self.reset()
        self._setup_gpio(pin_count=pin_cnt, table_count=tbl_cnt, pin=pin, table_idx=tbl_idx)
        self._check_log_diag(fn, args, STATUS_INVALID_ARGUMENT, 0xEF7C3E7, line, "oob")

    def _test_gpio_helpers(self) -> None:
        # Static verification of Spectre `lfence` barrier inside `_nv029906rm` (`0x9e1ea0`).
        off_9906 = self.syms["_nv029906rm"][0]
        self.check(self._text[off_9906 + 0x10:off_9906 + 0x13] == b"\x0F\xAE\xE8", "nv029906 lfence missing")
        self._expect_gpio_oob("_nv029906rm", (GPIO, 16, 0x59, 0x12), 16, 2, 16, 1, 0x5B4)
        self._expect_gpio_oob("_nv029906rm", (GPIO, 16, 0x59, 0x12), 32, 1, 16, 1, 0x5BF)
        self.reset()
        entry = self._setup_gpio()
        self.check(
            self.call("_nv029906rm", GPIO, 16, 0x5E, 0x34, capture_pcs=True) == STATUS_OK
            and not self.trace and self.writes == [(entry + 0x763, 1, 0x5E), (entry + 0x764, 1, 0x34)],
            "nv029906 ok",
        )
        # Verify dynamic execution order: bounds cmp (+0x08) -> lfence (+0x10) -> table read (+0x15).
        cmp_pc, lfence_pc, tbl_pc = (TEXT + off_9906 + d for d in (0x08, 0x10, 0x15))
        self.check(
            all(pc in self.pcs for pc in (cmp_pc, lfence_pc, tbl_pc))
            and self.pcs.index(cmp_pc) < self.pcs.index(lfence_pc) < self.pcs.index(tbl_pc),
            f"nv029906 lfence execution order mismatch: {self.pcs}",
        )

        self._expect_log_diag("_nv029905rm", (GPIO, 16, 0, 0), STATUS_INVALID_ARGUMENT, 0xEF7C3E7, 0x5E0)
        self._expect_gpio_oob("_nv029905rm", (GPIO, 16, OUT_A, OUT_B), 16, 2, 16, 1, 0x5E2)
        self._expect_gpio_oob("_nv029905rm", (GPIO, 16, OUT_A, OUT_B), 32, 1, 16, 1, 0x5EC)
        for p0, p1, exp_writes in ((OUT_A, OUT_B, [(OUT_A, 1, 0x59), (OUT_B, 1, 0x21)]), (OUT_A, 0, [(OUT_A, 1, 0x59)]), (0, OUT_B, [(OUT_B, 1, 0x21)])):
            self.reset()
            entry = self._setup_gpio()
            self.wb(entry + 0x763, 0x59)
            self.wb(entry + 0x764, 0x21)
            self.check(self.call("_nv029905rm", GPIO, 16, p0, p1) == STATUS_OK and not self.trace and self.writes == exp_writes, f"nv029905 {(p0, p1)}")

        self._expect_log_diag("_nv030029rm", (GPIO, 16, 0, 0, 0, 0), STATUS_INVALID_ARGUMENT, 0xEF7C3E7, 0x618)
        self._expect_gpio_oob("_nv030029rm", (GPIO, 16, OUT_A, OUT_B, OUT_C, OUT_D), 16, 2, 16, 1, 0x61C)
        self._expect_gpio_oob("_nv030029rm", (GPIO, 16, OUT_A, OUT_B, OUT_C, OUT_D), 32, 1, 16, 1, 0x626)
        for ptrs, exp_writes in (
            ((OUT_A, OUT_B, OUT_C, OUT_D), [(OUT_A, 1, 0xA1), (OUT_B, 1, 0xB2), (OUT_C, 1, 0xC3), (OUT_D, 1, 0xD4)]),
            ((OUT_A, 0, OUT_C, 0), [(OUT_A, 1, 0xA1), (OUT_C, 1, 0xC3)]),
        ):
            self.reset()
            entry = self._setup_gpio()
            for off, val in ((0x760, 0xA1), (0x75F, 0xB2), (0x75E, 0xC3), (0x75D, 0xD4)):
                self.wb(entry + off, val)
            self.check(self.call("_nv030029rm", GPIO, 16, *ptrs) == STATUS_OK and not self.trace and self.writes == exp_writes, f"nv030029 {ptrs}")

        for func in (0xFF, 0x100):
            self.reset()
            self.check(self.call("_nv030016rm", GPIO, func) == 0 and not self.writes and not self.trace, f"nv030016 func={func:#x}")
        for func, tbl_cnt, tbl_idx, valid, pin_ret, byte_val, exp_inv, exp_trace in (
            (0xFE, 2, 1, 0, None, 0, 0, [("gpio_valid", GPIO, 0xFE, 0)]),
            (10, 1, 1, 1, None, 0, 0, [("gpio_valid", GPIO, 10, 1)]),
            (10, 2, 1, 1, 0xFF, 0, 0, [("gpio_valid", GPIO, 10, 1), ("gpio_pin", GPIO, 10, 0xFF)]),
            (10, 2, 1, 1, 16, 0, 1, [("gpio_valid", GPIO, 10, 1), ("gpio_pin", GPIO, 10, 16)]),
            (10, 2, 1, 1, 16, 1, 0, [("gpio_valid", GPIO, 10, 1), ("gpio_pin", GPIO, 10, 16)]),
            (10, 2, 1, 1, 16, 2, 0, [("gpio_valid", GPIO, 10, 1), ("gpio_pin", GPIO, 10, 16)]),
        ):
            self.reset()
            self.wu32(GPIO + 0x330, tbl_cnt)
            self.wu32(GPIO + 0x360 + func * 4, tbl_idx)
            self.mock_state["gpio_valid_seq"] = [valid]
            if pin_ret is not None:
                self.mock_state["gpio_pin_seq"] = [pin_ret]
                if pin_ret != 0xFF:
                    self.wb(_gpio_entry(tbl_idx, pin_ret) + 0x75F, byte_val)
            self.check(self.call("_nv030016rm", GPIO, func) == exp_inv and not self.writes and self.trace == exp_trace, f"nv030016 {(func, valid, pin_ret, byte_val)}")

    def _test_pwm_source_resolver(self) -> None:
        self.reset()
        self.wu64(GPU + 0x20D8, GPIO)
        self.mock_state["nv029905_seq"] = [(STATUS_INVALID_ARGUMENT, 0)]
        self.check(
            self.call("_nv051586rm", GPU, 0, 16) == 0 and not self.writes
            and self.trace == [("nv029905", GPIO, 16, STATUS_INVALID_ARGUMENT, 0), ("log", 0xE67EAD8, 0x3B1100, 16, STATUS_INVALID_ARGUMENT)],
            "nv051586 29905 fail",
        )
        for hw_enum, exp in ((0x57, 5), (0x59, 1), (0x5C, 2), (0x5D, 4), (0x5E, 3), (0x01, 0), (0xFF, 0)):
            self.reset()
            self.wu64(GPU + 0x20D8, GPIO)
            self.mock_state["nv029905_seq"] = [(0, hw_enum)]
            self.check(self.call("_nv051586rm", GPU, 0, 16) == exp and not self.writes and self.trace == [("nv029905", GPIO, 16, 0, hw_enum)], f"nv051586 enum={hw_enum:#x}")

        self.reset()
        self.wu64(GPU + 0x20D8, GPIO)
        self.mock_state["nv029905_seq"] = [(0, 0)]
        self.mock_state["nv030029_seq"] = [(STATUS_INVALID_INDEX, 0, 0)]
        self.check(
            self.call("_nv051586rm", GPU, 0, 16) == 0 and not self.writes
            and self.trace == [
                ("nv029905", GPIO, 16, 0, 0),
                ("nv030029", GPIO, 16, STATUS_INVALID_INDEX, 0, 0),
                ("log", 0xE67EAD8, 0x681100, 16, STATUS_INVALID_INDEX),
            ],
            "nv051586 30029 fail",
        )
        off_51586 = self.syms["_nv051586rm"][0]
        call_cfg0_pc = TEXT + off_51586 + 0xFB
        reg_read_pc = TEXT + self.syms["_nv053907rm"][0]
        cmp_pin_pc = TEXT + off_51586 + 0x100
        cmp_off_pc = TEXT + off_51586 + 0x10A
        cmp_on_pc = TEXT + off_51586 + 0x114
        for pin, off_en, on_en, cfg0, exp in (
            (15, 1, 1, 0x0800_0438, 0), (17, 1, 1, 0x0800_0438, 0), (64, 1, 1, 0x0800_0438, 0),
            (255, 1, 1, 0x0800_0438, 0), (16, 0, 1, 0x0800_0438, 0), (16, 1, 0, 0x0800_0438, 0),
            (16, 2, 1, 0x0800_0438, 0), (16, 1, 2, 0x0800_0438, 0), (16, 1, 1, 0x07FF_FFFF, 0),
            (16, 1, 1, 0x0800_0438, 0xA), (16, 1, 1, 0xBADF_5040, 0xA), (16, 1, 1, 0xFFFF_FFFF, 0xA),
        ):
            self.reset()
            self.wu64(GPU + 0x20D8, GPIO)
            self.mock_state["nv029905_seq"] = [(0, 0)]
            self.mock_state["nv030029_seq"] = [(0, off_en, on_en)]
            self.reg_seq = [(REG_SCI_FAN_CFG0, cfg0)]
            self.check(
                self.call("_nv051586rm", GPU, 0, pin, capture_pcs=True) == exp and not self.writes
                and self.trace == [("nv029905", GPIO, pin, 0, 0), ("nv030029", GPIO, pin, 0, off_en, on_en), ("reg_read", REG_SCI_FAN_CFG0, cfg0)],
                f"nv051586 sci {(pin, off_en, on_en, hex(cfg0))}",
            )
            # Verify dynamic execution order: CFG0 read call/stub runs before pin/off_enable/on_enable comparisons.
            expected_pcs = [call_cfg0_pc, reg_read_pc, cmp_pin_pc]
            if pin == 16:
                expected_pcs.append(cmp_off_pc)
                if off_en == 1:
                    expected_pcs.append(cmp_on_pc)
            self.check(
                all(pc in self.pcs for pc in expected_pcs)
                and [self.pcs.index(pc) for pc in expected_pcs] == sorted(self.pcs.index(pc) for pc in expected_pcs),
                f"nv051586 sci order mismatch {(pin, off_en, on_en, hex(cfg0))}",
            )

    def run_all(self) -> int:
        self._test_max_fan_event_read()
        self._test_sharing_enable_helpers()
        self._test_sci_fan_period_duty()
        self._test_max_period_and_clk()
        self._test_pwm_clk_dispatch_and_period()
        self._test_boardobj_status_chain()
        self._test_gpio_helpers()
        self._test_pwm_source_resolver()
        missing = [name for name, cnt in self.entry_counts.items() if cnt == 0]
        self.check(not missing, f"roots never executed: {missing}")
        return self.checks


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=None, help="Path to 580.178.04 nv-kernel.o_binary")
    parser.add_argument("--no-verify", action="store_true", help="Skip SHA-256 verification")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 if reference binary is absent")
    args = parser.parse_args()
    binary = args.binary if args.binary is not None else resolve_580_binary()
    if not binary.is_file():
        msg = f"reference 580.178.04 binary not found: {binary}"
        if args.skip_if_missing:
            print(f"SKIP: {msg}")
            return 0
        print(f"ERROR: {msg}", file=sys.stderr)
        return 1
    if not args.no_verify:
        verify_580_binary(binary, REFERENCE_580_SHA256)
    total = FanCoolerOracle(binary).run_all()
    print(f"OK: {total} fan_cooler binary oracle checks passed ({len(ROOTS)} functions)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
