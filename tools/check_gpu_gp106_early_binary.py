#!/usr/bin/env python3
"""Unicorn binary oracle for GP106 early-boot timeout and flush-recovery helpers.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for:
  - `_nv059488rm`: void wrapper forwarding timeout journal arguments to
    `_nv053823rm` (`ecx=1, r8d=0x8c, r9d=0xa0, stack=1`).
  - `_nv053823rm`: absent-global (`_nv029075rm == NULL`) and absent-OBJJSNV
    (`sys+0x228 == NULL`) early returns with status `0x40`.
  - `_nv030987rm` -> `_nv013562rm`: flush-timeout diagnostic wiring
    (`GPU+0x1b0` read old bit, `GPU+0x180` write new bit, `GPU+0x198` queue
    recovery only when `old_byte != enable_byte`, plus non-zero error gates).
  - `_nv030900rm` -> `_nv030690rm` -> `_nv031108rm`: read BAR0 `0x15f8`
    (`0x1580 + 0x1e * 4`), mask bit 0 into output byte, return `0`.
  - `_nv031191rm` -> `_nv031108rm` / `_nv031269rm`: read-modify-write BAR0
    `0x15f8` bit 0 preserving all other bits, return `0`.
  - `_nv031146rm` -> `_nv031135rm`: deferred work-item queueing (`flags=0x800`,
    `alloc=1`, `_nv013555rm` callback, alloc-failure and enqueue-failure log
    + free paths) and immediate (`immediate != 0`) direct call path.
  - `_nv013555rm`: recovery-state selection matrix (`sys+0x89`, `gpu+0x97e`,
    `gpu+0x915`, `gpu+0x1b0`, `gpu+0x1d8`, `gpu+0x97d`), idempotency gate,
    `0xff` sentinel skip, `_nv031021rm` notification, and `_nv046764rm` log.

Fixture-supplied (hooked): BAR0 accessors (`_nv053907rm`, `_nv053912rm`),
allocator/work-item/log helpers (`_nv052687rm`, `_nv052701rm`, `_nv049781rm`,
`_nv031398rm`, `_nv031021rm`, `_nv046764rm`, `_nv047869rm`, `_nv046745rm`),
and `_nv053823rm` journal-present helpers (`_nv052705rm`, `_nv049688rm`,
`_nv013470rm`, `_nv049648rm`, `_nv052694rm`, `_nv015879rm`, `_nv053831rm`).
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

FLUSH_RECOVERY_IDX = 0x1E
FLUSH_RECOVERY_REG = 0x1580 + FLUSH_RECOVERY_IDX * 4  # 0x15f8
GPU_REG_CTX_OFFSET = 0x4120

STATUS_OK = 0x00
STATUS_OBJECT_NOT_FOUND = 0x40
WORK_ITEM_FLAGS = 0x800
LOG_MOD_GPU = 0x0E813ABB

TEXT, RODATA, DATA, STACK, STOP, GLOBAL_SYS = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000,
)
GPU, SYS_OBJ, JSNV_OBJ = DATA, DATA + 0x6000, DATA + 0x7000
OUT_BYTE, ARG_BYTE, ALLOC_BUF, OUT_PTR = DATA + 0x8000, DATA + 0x8010, DATA + 0x8020, DATA + 0x8030
DATA_MAP_SIZE, DATA_RESET_SIZE = 0x9000, 0x8800
SYS_PTR_ADDR = GLOBAL_SYS

INDIRECT = STOP + 0x100
STUB_NAMES = ("GPU_170", "GPU_178", "GPU_180", "GPU_188", "GPU_198", "GPU_1B0", "GPU_1D8")
STUBS = {name: STOP + 0x200 + 0x10 * i for i, name in enumerate(STUB_NAMES)}

ROOTS = (
    "_nv059488rm", "_nv053823rm",
    "_nv030987rm", "_nv013562rm",
    "_nv030900rm", "_nv030690rm",
    "_nv031191rm", "_nv031108rm", "_nv031269rm",
    "_nv031146rm", "_nv031135rm", "_nv013555rm",
)
HOOKED = (
    "_nv053907rm", "_nv053912rm",
    "_nv052687rm", "_nv052701rm", "_nv049781rm",
    "_nv031398rm", "_nv031021rm", "_nv046764rm",
    "_nv047869rm", "_nv046745rm",
    "_nv052705rm", "_nv049688rm", "_nv013470rm",
    "_nv049648rm", "_nv052694rm", "_nv015879rm", "_nv053831rm",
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

        self._hook_code = UC_HOOK_CODE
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
            relocations = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in elf.get_section_by_name(".rela.text").iter_relocations()
            )

        offsets = [r[0] for r in relocations]
        bss_slot = GLOBAL_SYS + 0x100
        bss_addrs: dict[tuple[object, int], int] = {}

        for name in ROOTS:
            sym = self.by_name[name]
            start, size = sym["st_value"], sym["st_size"]
            for off, kind, idx, addend in relocations[
                bisect.bisect_left(offsets, start) : bisect.bisect_left(offsets, start + size)
            ]:
                target = symbols[idx]
                if target.name == "__x86_indirect_thunk_rax":
                    address = INDIRECT
                elif target.name == "_nv029075rm":
                    address = SYS_PTR_ADDR
                elif target["st_shndx"] == rodata_shndx:
                    address = RODATA + target["st_value"]
                elif target["st_shndx"] == text_shndx:
                    address = TEXT + target["st_value"]
                else:
                    key = (target["st_shndx"], target["st_value"], target.name)
                    if key not in bss_addrs:
                        bss_addrs[key] = bss_slot
                        bss_slot += 8
                    address = bss_addrs[key]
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
            (GLOBAL_SYS, 0x1000),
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

    def reset_state(self, *, real_flush_chain: bool = False) -> None:
        self.state = {
            "bar0": {}, "bar0_reads": [], "bar0_writes": [],
            "bar0_read_ctxs": [], "bar0_write_ctxs": [],
            "calls": [], "logs": [], "asserts": [], "freed": [],
            "work_items": [], "notifies": [], "fmt_logs": [],
            "alloc_ret": ALLOC_BUF, "work_ret": 0,
            "v180_ret": 0, "v1b0_ret": 0, "v1b0_byte": 0,
            "v1d8_ret": 0, "v1d8_byte": 0,
            "real_flush_chain": real_flush_chain,
            "v31398_ret": GPU,
        }
        self.cpu.mem_write(DATA, bytes(DATA_RESET_SIZE))
        self.cpu.mem_write(GLOBAL_SYS, bytes(0x1000))
        self.q(SYS_PTR_ADDR, SYS_OBJ)
        self.q(SYS_OBJ + 0x228, 0)  # OBJJSNV absent by default

        if real_flush_chain:
            self.q(GPU + 0x170, TEXT + self.by_name["_nv031108rm"]["st_value"])
            self.q(GPU + 0x178, TEXT + self.by_name["_nv031269rm"]["st_value"])
            self.q(GPU + 0x180, TEXT + self.by_name["_nv031191rm"]["st_value"])
            self.q(GPU + 0x188, TEXT + self.by_name["_nv030690rm"]["st_value"])
            self.q(GPU + 0x198, TEXT + self.by_name["_nv031146rm"]["st_value"])
            self.q(GPU + 0x1B0, TEXT + self.by_name["_nv030900rm"]["st_value"])
        else:
            self.q(GPU + 0x170, STUBS["GPU_170"])
            self.q(GPU + 0x178, STUBS["GPU_178"])
            self.q(GPU + 0x180, STUBS["GPU_180"])
            self.q(GPU + 0x188, STUBS["GPU_188"])
            self.q(GPU + 0x198, STUBS["GPU_198"])
            self.q(GPU + 0x1B0, STUBS["GPU_1B0"])
        self.q(GPU + 0x1D8, STUBS["GPU_1D8"])

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])

    def _read_bar0(self, ctx: int, offset: int) -> int:
        offset &= 0xFFFFFFFF
        self.state["bar0_read_ctxs"].append(ctx)
        self.state["bar0_reads"].append(offset)
        return self.state["bar0"].get(offset, 0) & 0xFFFFFFFF

    def _write_bar0(self, ctx: int, offset: int, val: int) -> None:
        offset &= 0xFFFFFFFF
        val &= 0xFFFFFFFF
        self.state["bar0_write_ctxs"].append(ctx)
        self.state["bar0_writes"].append((offset, val))
        self.state["bar0"][offset] = val

    def _make_hook(self, name: str):
        def run(emu, _address, _size, _unused) -> None:
            args = [emu.reg_read(r) for r in self.arg_regs]
            ret = 0
            if name == "_nv053907rm":
                ret = self._read_bar0(args[0], args[3])
            elif name == "_nv053912rm":
                self._write_bar0(args[0], args[3], args[4])
            elif name == "_nv052687rm":
                self.state["calls"].append(("_nv052687rm", args[0] & 0xFFFFFFFF))
                ret = self.state["alloc_ret"]
            elif name == "_nv052701rm":
                self.state["freed"].append(args[0])
                self.state["calls"].append(("_nv052701rm", args[0]))
            elif name == "_nv049781rm":
                val = self.u8(args[2]) if args[2] else None
                self.state["work_items"].append((args[0], args[1], args[2], args[3] & 0xFFFFFFFF, val))
                self.state["calls"].append("_nv049781rm")
                ret = self.state["work_ret"]
            elif name == "_nv031398rm":
                self.state["calls"].append(("_nv031398rm", args[0] & 0xFFFFFFFF))
                ret = self.state["v31398_ret"]
            elif name == "_nv031021rm":
                self.state["notifies"].append((args[0], args[1] & 0xFFFFFFFF, args[5] & 0xFFFFFFFF))
                self.state["calls"].append("_nv031021rm")
            elif name == "_nv046764rm":
                self.state["fmt_logs"].append((args[1] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF, args[5] & 0xFFFFFFFF))
                self.state["calls"].append("_nv046764rm")
            elif name == "_nv047869rm":
                self.state["logs"].append((args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF))
            elif name == "_nv046745rm":
                self.state["asserts"].append(args[0] & 0xFFFFFFFF)
            elif name == "GPU_170":
                self.state["calls"].append(("GPU_170", args[1] & 0xFFFFFFFF))
                ret = self._read_bar0(GPU + GPU_REG_CTX_OFFSET, 0x1580 + (args[1] & 0xFF) * 4)
            elif name == "GPU_178":
                self.state["calls"].append(("GPU_178", args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF))
                self._write_bar0(GPU + GPU_REG_CTX_OFFSET, 0x1580 + (args[1] & 0xFF) * 4, args[2])
            elif name == "GPU_180":
                self.state["calls"].append(("GPU_180", args[1] & 0xFF))
                ret = self.state["v180_ret"]
            elif name == "GPU_188":
                self.state["calls"].append(("GPU_188", args[1]))
            elif name == "GPU_198":
                self.state["calls"].append(("GPU_198", args[1] & 0xFF))
            elif name == "GPU_1B0":
                self.state["calls"].append(("GPU_1B0", args[1]))
                if args[1]:
                    self.b(args[1], self.state["v1b0_byte"])
                ret = self.state["v1b0_ret"]
            elif name == "GPU_1D8":
                self.state["calls"].append(("GPU_1D8", args[1]))
                if args[1]:
                    self.b(args[1], self.state["v1d8_byte"])
                ret = self.state["v1d8_ret"]
            elif name in (
                "_nv052705rm", "_nv049688rm", "_nv013470rm",
                "_nv049648rm", "_nv052694rm", "_nv015879rm", "_nv053831rm",
            ):
                self.state["calls"].append(name)
            else:
                raise AssertionError(f"unexpected hook: {name}")
            self._leave(emu, ret)

        return run

    def call(self, name: str, *arguments: int, stack_args: tuple[int, ...] = ()) -> int:
        for reg, val in zip(self.arg_regs, arguments, strict=False):
            self.cpu.reg_write(reg, val)
        rsp = STACK + 0xFFC8 - 8 * ((len(stack_args) + 1) & ~1)
        for i, val in enumerate(stack_args):
            self.cpu.mem_write(rsp + 8 + 8 * i, struct.pack("<Q", val))
        self.cpu.reg_write(self._rsp, rsp)
        self.cpu.reg_write(self._rbp, STACK + 0x8000)
        self.cpu.mem_write(rsp, struct.pack("<Q", STOP))
        self.cpu.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=400000)
        if self.cpu.reg_read(self._rip) != STOP:
            raise AssertionError(f"{name} did not return to STOP sentinel")
        return self.cpu.reg_read(self._rax) & 0xFFFFFFFF

    def b(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, bytes((val & 0xFF,)))
    def d(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))
    def q(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<Q", val))
    def u8(self, addr: int) -> int: return self.cpu.mem_read(addr, 1)[0]
    def u32(self, addr: int) -> int: return struct.unpack("<I", self.cpu.mem_read(addr, 4))[0]


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def check(label: str, cond: bool, detail: str = "") -> None:
        nonlocal passed
        if not cond:
            raise AssertionError(f"FAIL [{label}]: {detail}")
        passed += 1

    # 1. _nv059488rm / _nv053823rm: absent global sys or absent OBJJSNV returns 0x40
    for label, sys_ptr, jsnv_ptr in (
        ("null_sys", 0, 0),
        ("null_objjsnv", SYS_OBJ, 0),
    ):
        h.reset_state()
        h.q(SYS_PTR_ADDR, sys_ptr)
        h.q(SYS_OBJ + 0x228, jsnv_ptr)
        h.q(OUT_PTR, 0xDEADBEEF)
        rc = h.call("_nv053823rm", GPU, 0x76, OUT_PTR, 1, 0x8C, 0xA0, stack_args=(1, 0x2A3))
        check(
            f"journal_direct_{label}",
            rc == STATUS_OBJECT_NOT_FOUND and h.u32(OUT_PTR) == 0xDEADBEEF and not h.state["calls"],
            f"rc={rc:#x} out={h.u32(OUT_PTR):#x} calls={h.state['calls']}",
        )
        captured: list[tuple[int, ...]] = []
        entry_53823 = TEXT + h.by_name["_nv053823rm"]["st_value"]
        handle = h.cpu.hook_add(
            h._hook_code,
            lambda emu, _a, _s, _u: captured.append((
                emu.reg_read(h.arg_regs[0]),
                emu.reg_read(h.arg_regs[1]) & 0xFFFFFFFF,
                emu.reg_read(h.arg_regs[3]) & 0xFFFFFFFF,
                emu.reg_read(h.arg_regs[4]) & 0xFFFFFFFF,
                emu.reg_read(h.arg_regs[5]) & 0xFFFFFFFF,
                struct.unpack("<Q", emu.mem_read(emu.reg_read(h._rsp) + 8, 8))[0],
                struct.unpack("<Q", emu.mem_read(emu.reg_read(h._rsp) + 16, 8))[0],
            )),
            begin=entry_53823, end=entry_53823,
        )
        try:
            rc_wrap = h.call("_nv059488rm", GPU, 0x55, 0x2A3)
        finally:
            h.cpu.hook_del(handle)
        check(
            f"journal_wrapper_{label}",
            rc_wrap == STATUS_OBJECT_NOT_FOUND
            and captured == [(GPU, 0x2A3, 1, 0x8C, 0xA0, 1, 0x55)]
            and not h.state["calls"],
            f"rc={rc_wrap:#x} captured={captured} calls={h.state['calls']}",
        )

    # 2. _nv031108rm / _nv031269rm: BAR0 offset is 0x1580 + (idx & 0xff) * 4 with ctx gpu+0x4120
    for idx, exp_off in ((0, 0x1580), (FLUSH_RECOVERY_IDX, FLUSH_RECOVERY_REG), (0x100 + FLUSH_RECOVERY_IDX, FLUSH_RECOVERY_REG)):
        h.reset_state()
        h.state["bar0"][exp_off] = 0xCAFEBABE
        val = h.call("_nv031108rm", GPU, idx)
        check(
            f"reg_read_idx_{idx:#x}",
            val == 0xCAFEBABE and h.state["bar0_reads"] == [exp_off] and h.state["bar0_read_ctxs"] == [GPU + GPU_REG_CTX_OFFSET],
            f"val={val:#x} reads={h.state['bar0_reads']} ctxs={h.state['bar0_read_ctxs']}",
        )
        h.call("_nv031269rm", GPU, idx, 0x12345678)
        check(
            f"reg_write_idx_{idx:#x}",
            h.state["bar0_writes"] == [(exp_off, 0x12345678)] and h.state["bar0_write_ctxs"] == [GPU + GPU_REG_CTX_OFFSET],
            f"writes={h.state['bar0_writes']} ctxs={h.state['bar0_write_ctxs']}",
        )

    # 3. _nv030900rm -> _nv030690rm: reads idx 0x1e, masks bit 0 into byte, returns 0
    for reg_val, exp_bit in ((0x0, 0), (0xFFFFFFFE, 0), (0x1, 1), (0xFFFFFFF3, 1)):
        h.reset_state(real_flush_chain=True)
        h.state["bar0"][FLUSH_RECOVERY_REG] = reg_val
        h.b(OUT_BYTE, 0xAA)
        rc = h.call("_nv030900rm", GPU, OUT_BYTE)
        check(
            f"read_recovery_bit_{reg_val:#x}",
            rc == STATUS_OK and h.u8(OUT_BYTE) == exp_bit and h.state["bar0_reads"] == [FLUSH_RECOVERY_REG],
            f"rc={rc:#x} byte={h.u8(OUT_BYTE)} reads={h.state['bar0_reads']}",
        )

    # 4. _nv031191rm: read-modify-write bit 0 preserving upper bits, returns 0
    for init_val, enable, exp_write in (
        (0x00000000, 1, 0x00000001),
        (0xFFFFFFFE, 1, 0xFFFFFFFF),
        (0x00000001, 1, 0x00000001),
        (0xFFFFFFFF, 0, 0xFFFFFFFE),
        (0x00000000, 0, 0x00000000),
    ):
        h.reset_state(real_flush_chain=True)
        h.state["bar0"][FLUSH_RECOVERY_REG] = init_val
        rc = h.call("_nv031191rm", GPU, enable)
        check(
            f"write_recovery_bit_{init_val:#x}_en{enable}",
            rc == STATUS_OK
            and h.state["bar0_reads"] == [FLUSH_RECOVERY_REG]
            and h.state["bar0_writes"] == [(FLUSH_RECOVERY_REG, exp_write)],
            f"rc={rc:#x} reads={h.state['bar0_reads']} writes={h.state['bar0_writes']}",
        )

    # 5. _nv030987rm -> _nv013562rm end-to-end with real BAR0 helper chain
    for label, init_val, exp_write, exp_queued in (
        ("first_timeout_queues", 0x00000000, 0x00000001, True),
        ("second_timeout_idempotent", 0x00000001, 0x00000001, False),
        ("preserves_other_bits", 0xFFFFFFFE, 0xFFFFFFFF, True),
    ):
        h.reset_state(real_flush_chain=True)
        h.state["bar0"][FLUSH_RECOVERY_REG] = init_val
        rc = h.call("_nv030987rm", GPU)
        check(
            f"flush_e2e_{label}",
            rc == STATUS_OK
            and h.state["bar0_reads"] == [FLUSH_RECOVERY_REG, FLUSH_RECOVERY_REG]
            and h.state["bar0_writes"] == [(FLUSH_RECOVERY_REG, exp_write)]
            and len(h.state["work_items"]) == (1 if exp_queued else 0),
            f"rc={rc:#x} reads={h.state['bar0_reads']} writes={h.state['bar0_writes']} wi={h.state['work_items']}",
        )

    # 6. _nv013562rm error-gate ordering: non-zero v1b0 or v180 short-circuits
    h.reset_state()
    h.state["v1b0_ret"] = 0x43
    rc = h.call("_nv013562rm", GPU, 1)
    check(
        "flush_err_v1b0_short_circuits",
        rc == 0x43 and len(h.state["calls"]) == 1 and h.state["calls"][0][0] == "GPU_1B0",
        f"rc={rc:#x} calls={h.state['calls']}",
    )
    h.reset_state()
    h.state["v1b0_byte"] = 0
    h.state["v180_ret"] = 0x44
    rc = h.call("_nv013562rm", GPU, 1)
    check(
        "flush_err_v180_short_circuits",
        rc == 0x44 and [c[0] for c in h.state["calls"]] == ["GPU_1B0", "GPU_180"],
        f"rc={rc:#x} calls={h.state['calls']}",
    )

    # 7. _nv031146rm -> _nv031135rm: deferred work-item, alloc fail, enqueue fail, immediate path
    h.reset_state()
    h.b(GPU + 0x97F, 1)
    rc = h.call("_nv031146rm", GPU, 1)
    nv13555 = TEXT + h.by_name["_nv013555rm"]["st_value"]
    check(
        "queue_deferred_ok",
        rc == STATUS_OK
        and h.state["calls"] == [("_nv052687rm", 1), "_nv049781rm"]
        and h.state["work_items"] == [(GPU, nv13555, ALLOC_BUF, WORK_ITEM_FLAGS, 1)]
        and not h.state["freed"],
        f"rc={rc:#x} calls={h.state['calls']} wi={h.state['work_items']}",
    )
    h.reset_state()
    h.state["alloc_ret"] = 0
    h.call("_nv031135rm", GPU, 0)
    check(
        "queue_alloc_fail_logs",
        len(h.state["logs"]) == 1 and h.state["logs"][0][:2] == (LOG_MOD_GPU, 0x22690000) and not h.state["work_items"],
        f"logs={h.state['logs']} wi={h.state['work_items']}",
    )
    h.reset_state()
    h.state["work_ret"] = 0x55
    h.call("_nv031135rm", GPU, 0)
    check(
        "queue_work_fail_logs_and_frees",
        h.state["logs"] == [(LOG_MOD_GPU, 0x22751000, 0x55)] and h.state["freed"] == [ALLOC_BUF],
        f"logs={h.state['logs']} freed={h.state['freed']}",
    )
    h.reset_state()
    h.d(GPU + 0xC9C, 0x77)
    h.b(GPU + 0x97F, 1)
    h.d(GPU + 0x9C8, 0xFF)
    h.b(SYS_OBJ + 0x89, 1)
    h.call("_nv031135rm", GPU, 1)
    check(
        "queue_immediate_calls_13555",
        h.state["calls"] == [("_nv031398rm", 0x77)]
        and h.u32(GPU + 0x9C8) == 2
        and not h.state["work_items"]
        and not h.state["notifies"]
        and not h.state["fmt_logs"],
        f"calls={h.state['calls']} state={h.u32(GPU + 0x9C8)}",
    )

    # 8. _nv013555rm state-selection matrix, idempotency, 0xff sentinel, notify/log flags
    h.reset_state()
    h.state["v31398_ret"] = 0
    h.call("_nv013555rm", 0x77, 0)
    check("13555_null_gpu_noop", not h.state["notifies"] and not h.state["fmt_logs"], "unexpected side effect")

    state_cases = (
        ("sys_89", 1, 0, 0, 0, 0, 0, 0, 2),
        ("gpu_97e", 0, 1, 0, 0, 0, 0, 0, 2),
        ("gpu_915_zero", 0, 0, 0, 0, 0, 0, 0, 1),
        ("v1b0_true", 0, 0, 1, 0, 1, 0, 0, 1),
        ("v1d8_true", 0, 0, 1, 0, 0, 0, 1, 4),
        ("gpu_97d_1", 0, 0, 1, 0, 0, 1, 0, 3),
        ("gpu_97d_0", 0, 0, 1, 0, 0, 0, 0, 0),
    )
    for label, s89, g97e, g915, b0r, b0b, g97d, d8b, exp_state in state_cases:
        h.reset_state()
        h.d(GPU + 0x9C8, 0x00 if exp_state != 0 else 0x01)
        h.b(SYS_OBJ + 0x89, s89)
        h.b(GPU + 0x97E, g97e)
        h.b(GPU + 0x915, g915)
        h.b(GPU + 0x97D, g97d)
        h.state["v1b0_ret"], h.state["v1b0_byte"], h.state["v1d8_byte"] = b0r, b0b, d8b
        h.b(ARG_BYTE, 0)
        h.call("_nv013555rm", 0x77, ARG_BYTE)
        old_state = 0x00 if exp_state != 0 else 0x01
        check(
            f"13555_state_{label}",
            h.u32(GPU + 0x9C8) == exp_state
            and h.state["notifies"] == [(GPU, 0xC0, exp_state)]
            and h.state["fmt_logs"] == [(0x9A, old_state, exp_state)],
            f"got={h.u32(GPU + 0x9C8)} exp={exp_state} notifies={h.state['notifies']} logs={h.state['fmt_logs']}",
        )

    # Same state is idempotent; arg_byte=1 suppresses fmt_log; old=0x05 (>4) triggers assert
    h.reset_state()
    h.b(SYS_OBJ + 0x89, 1)
    h.d(GPU + 0x9C8, 2)
    h.call("_nv013555rm", 0x77, 0)
    check("13555_same_state_noop", not h.state["notifies"] and not h.state["fmt_logs"], f"notifies={h.state['notifies']}")

    h.reset_state()
    h.b(SYS_OBJ + 0x89, 1)
    h.d(GPU + 0x9C8, 1)
    h.b(ARG_BYTE, 1)
    h.call("_nv013555rm", 0x77, ARG_BYTE)
    check(
        "13555_arg_byte_suppresses_fmt_log",
        h.u32(GPU + 0x9C8) == 2 and h.state["notifies"] == [(GPU, 0xC0, 2)] and not h.state["fmt_logs"],
        f"notifies={h.state['notifies']} fmt_logs={h.state['fmt_logs']}",
    )

    h.reset_state()
    h.b(SYS_OBJ + 0x89, 1)
    h.d(GPU + 0x9C8, 5)
    h.call("_nv013555rm", 0x77, 0)
    check(
        "13555_invalid_old_state_asserts",
        h.state["asserts"] == [0x21DC]
        and len(h.state["logs"]) == 1
        and h.state["logs"][0][:2] == (LOG_MOD_GPU, 0x21DC0000),
        f"asserts={h.state['asserts']} logs={h.state['logs']}",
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
    print(f"OK: {passed} GP106 early-boot Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
