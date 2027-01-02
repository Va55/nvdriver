#!/usr/bin/env python3
"""Unicorn characterization of stock 580.178.04 GP104 OBJCE (HAL 0x1f) functions.

Executes the original `nv-kernel.o_binary` instructions
(`5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b`) under Unicorn,
with BAR0 accesses, vtable/HAL slots and helper calls replaced by stubbed callbacks,
and compares the observed return values, MMIO accesses and call order against
expectations written in this file. It does not read or execute any Rust source.
  - _nv018987rm  (OBJCE+0x318): NV_PCE BAR0 aperture base 0x104000, size 0x1000
  - _nv018880rm  (OBJCE+0x320): active PCE count = popcount(read32(0x28) & 0xffff)
  - _nv019004rm  (OBJCE+0x2a0): dual-GRCE sharing check on NV_PCE_GRCE_CONFIG (0x34)
  - _nv019128rm  (OBJCE+0x1e8): wait_for_idle polling 0x400 + lce*0x80 bit 0 (0 / 0x65)
  - _nv018829rm  (OBJCE+0x1d8): clear_launch_error on 0x410 + lce*0x80 (0 / 0x40)
  - _nv019080rm  (OBJCE+0x1a0): service_interrupt (NONBLOCKPIPE/BLOCKPIPE/LAUNCHERR)
  - _nv019112rm  (OBJCE+0x398): post-load clear in_reset (+0x484) & conditional +0x380
  - _nv019113rm  (state_load):  idempotency, PMC enable, IRQ enable, SLCG/BLCG, error exits
  - _nv019108rm  (state_unload): clears loaded (+0x485), runs +0x3e8 and +0x250(0)
"""
from __future__ import annotations

import argparse
import bisect
import struct
from pathlib import Path
from typing import Callable

from _binary_path import REFERENCE_580_SHA256, resolve_580_binary, verify_580_binary
from elftools.elf.elffile import ELFFile
from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64, Uc
from unicorn.x86_const import (
    UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_RAX, UC_X86_REG_RBP,
    UC_X86_REG_RCX, UC_X86_REG_RDI, UC_X86_REG_RDX, UC_X86_REG_RIP,
    UC_X86_REG_RSI, UC_X86_REG_RSP,
)

TEXT, RODATA, DATA, STACK, STOP, OTHER, STUBS = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000, 0x70000000
)
GPU, OBJCE, IO_OBJ, IO_VTBL, ENG_ID, BAR0_PTR = (
    DATA, DATA + 0x4000, DATA + 0x6000, DATA + 0x6200, DATA + 0x6400, 0xF0000000
)
# Stub addresses for indirect vtable/HAL slots and __x86_indirect_thunk_rax.
(
    INDIRECT, IO_READ32, IO_WRITE32, SLOT_1B0, SLOT_1C8, SLOT_1E0, SLOT_250,
    SLOT_358, SLOT_360, SLOT_368, SLOT_380, SLOT_398, SLOT_3E8, GPU_SLCG_5C8,
    HELPER_ACK,
) = (STUBS + 0x10 * i for i in range(15))

GP104_CE_ENGINE_DESC = 0x793CEB00
NV_PCE_BASE, NV_PCE_APERTURE_SIZE = 0x104000, 0x1000
NV_PCE_PCE_MAP_OFF, NV_PCE_GRCE_CONFIG_OFF = 0x28, 0x34
STATUS_OK, STATUS_GENERIC, STATUS_INVALID_STATE, STATUS_TIMEOUT = 0x00, 0x01, 0x40, 0x65

ROOTS = (
    "_nv018987rm", "_nv018880rm", "_nv019004rm", "_nv019128rm", "_nv018829rm",
    "_nv019080rm", "_nv019112rm", "_nv019113rm", "_nv019108rm",
)
HOOKED_SYMS = (
    "_nv037841rm", "_nv018998rm", "_nv059509rm", "_nv049819rm", "_nv059505rm",
    "_nv031021rm", "_nv019105rm", "_nv037825rm", "_nv030976rm", "_nv047869rm",
    "_nv046745rm", "_nv046747rm", "_nv046752rm",
)
ARG_REGS = (
    UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX,
    UC_X86_REG_RCX, UC_X86_REG_R8, UC_X86_REG_R9,
)


def popcount16(value: int) -> int:
    return bin(value & 0xFFFF).count("1")


class CeOracle:
    def __init__(self, binary_path: Path) -> None:
        self.binary_path = binary_path
        self.checks = 0
        self.trace: list[tuple] = []
        self.events: list[tuple] = []
        self.mmio_reads: list[int] = []
        self.mmio_writes: list[tuple[int, int]] = []
        self.regs: dict[int, int] = {}
        self.poll_seq: dict[int, list[int]] = {}
        self.poll_idx: dict[int, int] = {}
        self.state: dict[str, object] = {}

        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            all_syms = list(elf.get_section_by_name(".symtab").iter_symbols())
            self.by_name = {s.name: s for s in all_syms if s.name}
            text = bytearray(elf.get_section_by_name(".text").data())
            rodata = elf.get_section_by_name(".rodata").data()
            text_idx = elf.get_section_index(".text")
            rodata_idx = elf.get_section_index(".rodata")
            starts = sorted(
                (s["st_value"], s["st_size"], s.name)
                for s in all_syms
                if s["st_shndx"] == text_idx and s["st_size"]
            )
            relas = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in elf.get_section_by_name(".rela.text").iter_relocations()
            )

        rela_offs = [r[0] for r in relas]
        entries = {s[0]: s[2] for s in starts}
        patched_addrs: set[int] = set()
        for name in ROOTS:
            sym = self.by_name[name]
            start, size = sym["st_value"], sym["st_size"]
            lo = bisect.bisect_left(rela_offs, start)
            hi = bisect.bisect_left(rela_offs, start + size)
            for off, kind, sym_idx, addend in relas[lo:hi]:
                target = all_syms[sym_idx]
                sh = target["st_shndx"]
                if target.name == "__x86_indirect_thunk_rax":
                    addr = INDIRECT
                elif sh == text_idx and kind in (2, 4) and off > 0 and text[off - 1] in (0xE8, 0xE9) and (
                    entries.get(target["st_value"] + addend + 4) == "_nv012282rm"
                ):
                    addr = HELPER_ACK
                    addend = -4
                elif sh == rodata_idx:
                    addr = RODATA + target["st_value"]
                elif sh != text_idx:
                    sec = sh if isinstance(sh, int) else 0xFF
                    addr = OTHER + (sec << 24) + target["st_value"]
                else:
                    addr = TEXT + target["st_value"]
                    if kind in (2, 4) and off > 0 and text[off - 1] in (0xE8, 0xE9):
                        callee = entries.get(target["st_value"] + addend + 4)
                        if callee and callee not in HOOKED_SYMS and callee not in ROOTS:
                            raise AssertionError(
                                f"unexpected unhooked callee {callee} from {name}+0x{off - start:x}"
                            )
                value = addr + addend
                if kind in (2, 4):
                    value -= TEXT + off
                elif kind != 11:
                    raise AssertionError(f"unsupported reloc type {kind} in {name}")
                struct.pack_into("<i", text, off, value)
                patched_addrs.add(off)

        if not patched_addrs:
            raise AssertionError("no relocations were patched")

        self.uc = Uc(UC_ARCH_X86, UC_MODE_64)
        for base, size in (
            (TEXT, (len(text) + 4095) & ~4095),
            (RODATA, (len(rodata) + 4095) & ~4095),
            (DATA, 0x10000),
            (STACK, 0x10000),
            (STOP, 0x1000),
            (STUBS, 0x1000),
        ):
            self.uc.mem_map(base, size)
        self.uc.mem_write(TEXT, bytes(text))
        self.uc.mem_write(RODATA, rodata)

        self.uc.hook_add(
            UC_HOOK_CODE,
            lambda emu, _a, _s, _u: emu.reg_write(UC_X86_REG_RIP, emu.reg_read(UC_X86_REG_RAX)),
            begin=INDIRECT,
            end=INDIRECT,
        )
        for sym_name in HOOKED_SYMS:
            entry = TEXT + self.by_name[sym_name]["st_value"]
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(sym_name), begin=entry, end=entry)
        for stub_name, addr in (
            ("IO_READ32", IO_READ32),
            ("IO_WRITE32", IO_WRITE32),
            ("SLOT_1B0", SLOT_1B0),
            ("SLOT_1C8", SLOT_1C8),
            ("SLOT_1E0", SLOT_1E0),
            ("SLOT_250", SLOT_250),
            ("SLOT_358", SLOT_358),
            ("SLOT_360", SLOT_360),
            ("SLOT_368", SLOT_368),
            ("SLOT_380", SLOT_380),
            ("SLOT_398", SLOT_398),
            ("SLOT_3E8", SLOT_3E8),
            ("GPU_SLCG_5C8", GPU_SLCG_5C8),
            ("HELPER_ACK", HELPER_ACK),
        ):
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(stub_name), begin=addr, end=addr)

    def _leave(self, emu: Uc, value: int = 0) -> None:
        rsp = emu.reg_read(UC_X86_REG_RSP)
        ret = struct.unpack("<Q", emu.mem_read(rsp, 8))[0]
        emu.reg_write(UC_X86_REG_RSP, rsp + 8)
        emu.reg_write(UC_X86_REG_RAX, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(UC_X86_REG_RIP, ret)

    def _record(self, event: tuple) -> None:
        self.trace.append(event)
        self.events.append(event)

    def _make_hook(self, name: str) -> Callable:
        def handler(emu: Uc, _addr: int, _size: int, _user: object) -> None:
            args = [emu.reg_read(r) for r in ARG_REGS]
            val = 0
            if name == "IO_READ32":
                off = args[1] & 0xFFFFFFFF
                self.mmio_reads.append(off)
                if off in self.poll_seq:
                    seq = self.poll_seq[off]
                    idx = self.poll_idx.get(off, 0)
                    val = seq[min(idx, len(seq) - 1)]
                    self.poll_idx[off] = idx + 1
                else:
                    val = self.regs.get(off, 0)
            elif name == "IO_WRITE32":
                off = args[1] & 0xFFFFFFFF
                wval = args[2] & 0xFFFFFFFF
                self.mmio_writes.append((off, wval))
                self.events.append(("mmio_write", off, wval))
                if 0x400 <= off < 0x700 and (off - 0x400) % 0x80 == 0x10:
                    self.regs[off] = self.regs.get(off, 0) & (~wval & 0xFFFFFFFF)
                else:
                    self.regs[off] = wval
            elif name == "_nv037841rm":
                self._record(("aperture", args[0], args[1], args[2], args[3]))
            elif name == "_nv018998rm":
                self._record(("is_grce", args[1]))
                val = int(bool(self.state.get("is_grce", False)))
            elif name == "_nv059509rm":
                self._record(("timer_start", args[0] - GPU))
            elif name == "_nv049819rm":
                self._record(("delay",))
            elif name == "_nv059505rm":
                rem = int(self.state.get("timeout_after", 0))
                if rem <= 0:
                    val = STATUS_TIMEOUT
                else:
                    self.state["timeout_after"] = rem - 1
                    val = STATUS_OK
            elif name == "_nv031021rm":
                self._record(("notifier", args[1] & 0xFFFFFFFF))
            elif name == "HELPER_ACK":
                self._record(("ack_helper", args[1]))
            elif name == "SLOT_1B0":
                self._record(("slot_1b0", args[2] & 0xFFFFFFFF))
                val = int(bool(self.state.get("slot_1b0_ret", 0)))
            elif name == "SLOT_1C8":
                self._record(("slot_1c8", args[2] & 0xFFFFFFFF))
                val = int(self.state.get("slot_1c8_ret", 0))
            elif name == "SLOT_1E0":
                self._record(("slot_1e0", args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF))
            elif name == "SLOT_250":
                self._record(("slot_250", args[2] & 0xFFFFFFFF))
                val = int(self.state.get("slot_250_ret", 0))
            elif name in ("SLOT_358", "SLOT_360", "SLOT_368"):
                self._record((name.lower(),))
            elif name == "SLOT_380":
                self._record(("slot_380", args[2] & 0xFFFFFFFF))
                val = int(self.state.get("slot_380_ret", 0))
            elif name == "SLOT_398":
                self._record(("slot_398", args[2] & 0xFFFFFFFF))
                val = int(self.state.get("slot_398_ret", 0))
            elif name == "SLOT_3E8":
                self._record(("slot_3e8",))
                val = int(self.state.get("slot_3e8_ret", 0))
            elif name == "_nv019105rm":
                self._record(("nv019105", args[2] & 0xFFFFFFFF))
                val = int(bool(self.state.get("is_cg_owner", False)))
            elif name == "_nv037825rm":
                self._record(("pmc_enable", args[1]))
                val = int(self.state.get("pmc_ret", 0))
            elif name == "GPU_SLCG_5C8":
                self._record(("slcg", args[1] & 0xFFFFFFFF))
            elif name == "_nv030976rm":
                self._record(("blcg", args[1] & 0xFFFFFFFF))
            elif name in ("_nv047869rm", "_nv046745rm", "_nv046747rm", "_nv046752rm"):
                self._record(("diag", name, args[1] & 0xFFFFFFFF))
            else:
                raise AssertionError(f"unhandled hook {name}")
            self._leave(emu, val)

        return handler

    def reset_objce(self, public_id: int = 0, lce_index: int = 0) -> None:
        self.trace.clear()
        self.events.clear()
        self.mmio_reads.clear()
        self.mmio_writes.clear()
        self.regs.clear()
        self.poll_seq.clear()
        self.poll_idx.clear()
        self.state.clear()
        self.uc.mem_write(GPU, b"\x00" * 0x2000)
        self.uc.mem_write(OBJCE, b"\x00" * 0x700)
        self.uc.mem_write(IO_VTBL, b"\x00" * 0x80)
        self.write_q(GPU + 0x5C8, GPU_SLCG_5C8)
        self.write_q(GPU + 0x1D30, BAR0_PTR)
        self.write_q(IO_OBJ, IO_VTBL)
        self.write_q(IO_VTBL + 0x28, IO_READ32)
        self.write_q(IO_VTBL + 0x40, IO_WRITE32)
        self.write_q(OBJCE + 0x188, public_id + 0x0F)
        self.write_q(OBJCE + 0x1B0, SLOT_1B0)
        self.write_q(OBJCE + 0x1C8, SLOT_1C8)
        self.write_q(OBJCE + 0x1E0, SLOT_1E0)
        self.write_q(OBJCE + 0x250, SLOT_250)
        self.write_q(OBJCE + 0x358, SLOT_358)
        self.write_q(OBJCE + 0x360, SLOT_360)
        self.write_q(OBJCE + 0x368, SLOT_368)
        self.write_q(OBJCE + 0x380, SLOT_380)
        self.write_q(OBJCE + 0x398, SLOT_398)
        self.write_q(OBJCE + 0x3E8, SLOT_3E8)
        self.write_d(OBJCE + 0x464, public_id)
        self.write_d(OBJCE + 0x468, public_id)
        self.write_d(OBJCE + 0x470, lce_index)
        self.write_q(OBJCE + 0x578, IO_OBJ)
        self.write_d(OBJCE + 0x5A4, GP104_CE_ENGINE_DESC)

    def write_q(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<Q", val))

    def write_d(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def write_w(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<H", val & 0xFFFF))

    def write_b(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, bytes([val & 0xFF]))

    def read_b(self, addr: int) -> int:
        return self.uc.mem_read(addr, 1)[0]

    def call(self, name: str, *args: int) -> int:
        for reg, arg in zip(ARG_REGS, args):
            self.uc.reg_write(reg, arg)
        rsp = STACK + 0xFFC8
        self.uc.reg_write(UC_X86_REG_RSP, rsp)
        self.uc.reg_write(UC_X86_REG_RBP, STACK + 0x8000)
        self.uc.mem_write(rsp, struct.pack("<Q", STOP))
        self.uc.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=200000)
        if self.uc.reg_read(UC_X86_REG_RIP) != STOP:
            raise AssertionError(f"{name} did not return cleanly")
        return self.uc.reg_read(UC_X86_REG_RAX) & 0xFFFFFFFF

    def check(self, cond: bool, msg: str) -> None:
        if not cond:
            raise AssertionError(f"FAIL: {msg}")
        self.checks += 1

    def run_all(self) -> int:
        self._verify_aperture()
        self._verify_pce_map()
        self._verify_grce_sharing()
        self._verify_wait_for_idle()
        self._verify_clear_launch_error()
        self._verify_service_interrupt()
        self._verify_post_load()
        self._verify_state_load_unload()
        return self.checks

    def _verify_aperture(self) -> None:
        self.reset_objce()
        self.call("_nv018987rm", GPU, OBJCE)
        self.check(
            self.trace == [("aperture", OBJCE + 0x528, BAR0_PTR, NV_PCE_BASE, NV_PCE_APERTURE_SIZE)],
            f"_nv018987rm aperture args: {self.trace}",
        )

    def _verify_pce_map(self) -> None:
        for raw in (0x00000000, 0x00000001, 0x0000000F, 0xFFFF0005, 0xFFFFFFFF):
            self.reset_objce()
            self.regs[NV_PCE_PCE_MAP_OFF] = raw
            got = self.call("_nv018880rm", GPU, OBJCE)
            self.check(got == popcount16(raw), f"_nv018880rm({raw:#x}) == {got}")
            self.check(self.mmio_reads == [NV_PCE_PCE_MAP_OFF], f"_nv018880rm reads: {self.mmio_reads}")

    def _verify_grce_sharing(self) -> None:
        cases = (
            (0x0B0A, 0, True, 1),
            (0x0B0A, 1, True, 1),
            (0x0B0A, 2, False, 1),
            (0x0B0A, 3, False, 1),
            (0x0B0A, 4, False, 0),
            (0x0302, 0, True, 0),
            (0x0302, 1, True, 0),
            (0x0302, 2, False, 1),
            (0x0302, 4, True, 0),
        )
        for cfg, lce, is_grce, expected in cases:
            self.reset_objce(lce_index=lce)
            self.regs[NV_PCE_GRCE_CONFIG_OFF] = cfg
            self.state["is_grce"] = is_grce
            got = self.call("_nv019004rm", GPU, OBJCE, 0)
            self.check(got == expected, f"_nv019004rm(cfg={cfg:#x}, lce={lce}, grce={is_grce}) == {got}")
            self.check(self.mmio_reads == [NV_PCE_GRCE_CONFIG_OFF], f"_nv019004rm reads: {self.mmio_reads}")

    def _verify_wait_for_idle(self) -> None:
        for lce in (0, 1, 2, 5):
            reg = 0x400 + lce * 0x80
            self.reset_objce(lce_index=lce)
            self.poll_seq[reg] = [0]
            got = self.call("_nv019128rm", GPU, OBJCE)
            self.check(got == STATUS_OK, f"_nv019128rm immediate idle lce={lce}: {got:#x}")
            self.check(self.mmio_reads == [reg], f"_nv019128rm reads lce={lce}: {self.mmio_reads}")

        self.reset_objce(lce_index=1)
        self.poll_seq[0x480] = [1, 1, 0]
        self.state["timeout_after"] = 5
        got = self.call("_nv019128rm", GPU, OBJCE)
        self.check(got == STATUS_OK, f"_nv019128rm busy->idle: {got:#x}")
        self.check(self.mmio_reads == [0x480, 0x480, 0x480], f"poll reads: {self.mmio_reads}")
        self.check(self.trace.count(("delay",)) == 2, f"poll delays: {self.trace}")

        self.reset_objce(lce_index=1)
        self.poll_seq[0x480] = [1]
        self.state["timeout_after"] = 1
        got = self.call("_nv019128rm", GPU, OBJCE)
        self.check(got == STATUS_TIMEOUT, f"_nv019128rm timeout: {got:#x}")
        self.check(any(t[0] == "diag" for t in self.trace), f"timeout diag missing: {self.trace}")

    def _verify_clear_launch_error(self) -> None:
        self.reset_objce(public_id=2, lce_index=1)
        got = self.call("_nv018829rm", GPU, OBJCE, 0x3)
        self.check(got == STATUS_INVALID_STATE, f"_nv018829rm(0x3) == {got:#x}")
        self.check(self.mmio_writes == [], f"_nv018829rm(0x3) unexpected writes: {self.mmio_writes}")

        self.reset_objce(public_id=2, lce_index=1)
        got = self.call("_nv018829rm", GPU, OBJCE, 0x7)
        self.check(got == STATUS_OK, f"_nv018829rm(0x7) == {got:#x}")
        self.check(self.mmio_writes == [(0x490, 0x4)], f"_nv018829rm(0x7) writes: {self.mmio_writes}")

    def _verify_service_interrupt(self) -> None:
        self.reset_objce(public_id=3, lce_index=1)
        got = self.call("_nv019080rm", GPU, OBJCE, 0)
        self.check(got == 0, f"_nv019080rm(null) returns 0 per stock: {got:#x}")
        self.check(not self.mmio_reads and not self.mmio_writes, "null must not touch BAR0")

        self.reset_objce(public_id=3, lce_index=1)
        self.write_w(ENG_ID, 0x0F)
        got = self.call("_nv019080rm", GPU, OBJCE, ENG_ID)
        self.check(got == 0 and any(t[0] == "diag" for t in self.trace), "mismatch logs diag")
        self.check(not self.mmio_reads and not self.mmio_writes, "mismatch must not touch BAR0")

        self.reset_objce(public_id=3, lce_index=1)
        self.write_w(ENG_ID, 0x12)
        self.regs[0x490] = 0x7
        self.regs[0x48C] = 0x7
        self.regs[0x498] = 0xBA
        got = self.call("_nv019080rm", GPU, OBJCE, ENG_ID)
        self.check(got == 0x4, f"_nv019080rm remaining pending: {got:#x}")
        self.check(
            self.mmio_writes == [(0x490, 0x2), (0x490, 0x1)],
            f"_nv019080rm ack writes: {self.mmio_writes}",
        )
        events = [e if e[0] != "diag" else ("diag", e[1]) for e in self.events]
        self.check(
            events == [
                ("notifier", 0x1A),
                ("ack_helper", OBJCE),
                ("mmio_write", 0x490, 0x2),
                ("ack_helper", OBJCE),
                ("mmio_write", 0x490, 0x1),
                ("slot_1c8", 0x7),
                ("diag", "_nv047869rm"),
                ("diag", "_nv047869rm"),
                ("slot_1b0", 0x7),
                ("slot_1e0", 0x7, 0x0A),
                ("slot_368",),
            ],
            f"_nv019080rm ordered event trace: {events}",
        )

        self.reset_objce(public_id=3, lce_index=1)
        self.write_w(ENG_ID, 0x12)
        self.write_d(OBJCE + 0x480, 1)
        self.regs[0x490] = 0x2
        self.regs[0x48C] = 0x2
        got = self.call("_nv019080rm", GPU, OBJCE, ENG_ID)
        self.check(got == 0x2, f"nonstall_disabled remaining: {got:#x}")
        self.check(self.mmio_writes == [], f"nonstall_disabled wrote BAR0: {self.mmio_writes}")
        self.check(
            not any(t[0] in ("notifier", "ack_helper") for t in self.trace),
            f"nonstall_disabled notified: {self.trace}",
        )

        self.reset_objce(public_id=3, lce_index=1)
        self.write_w(ENG_ID, 0x12)
        self.regs[0x490] = 0x7
        self.regs[0x48C] = 0x1
        got = self.call("_nv019080rm", GPU, OBJCE, ENG_ID)
        self.check(got == 0 and self.mmio_writes == [(0x490, 0x1)], "unmasked bits ignored")
        self.check(
            self.events == [
                ("ack_helper", OBJCE),
                ("mmio_write", 0x490, 0x1),
                ("slot_1c8", 0x1),
                ("slot_1b0", 0x1),
                ("slot_368",),
            ],
            f"unmasked ordered event trace: {self.events}",
        )

    def _verify_post_load(self) -> None:
        self.reset_objce()
        self.write_b(OBJCE + 0x484, 1)
        self.write_b(OBJCE + 0x486, 0)
        self.write_b(OBJCE + 0x489, 1)
        got = self.call("_nv019112rm", GPU, OBJCE, 1)
        self.check(got == STATUS_OK and self.read_b(OBJCE + 0x484) == 0, "in_reset cleared")
        self.check(
            self.trace == [("slot_358",), ("slot_360",), ("slot_380", 1)],
            f"_nv019112rm trace: {self.trace}",
        )

        self.reset_objce()
        self.write_b(OBJCE + 0x484, 1)
        self.write_b(OBJCE + 0x489, 0)
        got = self.call("_nv019112rm", GPU, OBJCE, 1)
        self.check(got == STATUS_OK and self.trace == [("slot_358",), ("slot_360",)], "skip +0x380")

        self.reset_objce()
        self.write_b(OBJCE + 0x484, 1)
        self.write_b(OBJCE + 0x489, 1)
        self.state["slot_380_ret"] = STATUS_INVALID_STATE
        got = self.call("_nv019112rm", GPU, OBJCE, 1)
        self.check(got == STATUS_INVALID_STATE and self.read_b(OBJCE + 0x484) == 0, "slot_380 fail")

    def _verify_state_load_unload(self) -> None:
        self.reset_objce(public_id=2, lce_index=2)
        self.state["is_cg_owner"] = True
        got = self.call("_nv019113rm", GPU, OBJCE, 1)
        self.check(got == STATUS_OK and self.read_b(OBJCE + 0x485) == 1, "state_load sets loaded")
        self.check(
            self.trace == [
                ("nv019105", 2),
                ("pmc_enable", 0x11),
                ("slot_250", 1),
                ("slcg", GP104_CE_ENGINE_DESC),
                ("blcg", GP104_CE_ENGINE_DESC),
                ("slot_398", 1),
            ],
            f"state_load trace: {self.trace}",
        )

        self.trace.clear()
        got = self.call("_nv019113rm", GPU, OBJCE, 1)
        self.check(got == STATUS_OK and self.trace == [], "state_load idempotent when loaded")

        self.trace.clear()
        got = self.call("_nv019108rm", GPU, OBJCE, 1)
        self.check(got == STATUS_OK and self.read_b(OBJCE + 0x485) == 0, "state_unload clears loaded")
        self.check(self.trace == [("slot_3e8",), ("slot_250", 0)], f"state_unload trace: {self.trace}")

        self.reset_objce(public_id=2, lce_index=2)
        self.state["is_cg_owner"] = False
        got = self.call("_nv019113rm", GPU, OBJCE, 1)
        self.check(got == STATUS_OK and not any(t[0] in ("slcg", "blcg") for t in self.trace), "non-owner skips CG")

        self.reset_objce(public_id=2, lce_index=2)
        self.state["pmc_ret"] = STATUS_GENERIC
        got = self.call("_nv019113rm", GPU, OBJCE, 1)
        self.check(got == STATUS_GENERIC and self.read_b(OBJCE + 0x485) == 0, "PMC fail aborts")
        self.check(not any(t[0] == "slot_250" for t in self.trace), "PMC fail skips IRQ")

        self.reset_objce(public_id=2, lce_index=2)
        self.state["slot_250_ret"] = STATUS_INVALID_STATE
        self.state["is_cg_owner"] = True
        got = self.call("_nv019113rm", GPU, OBJCE, 1)
        self.check(got == STATUS_INVALID_STATE and self.read_b(OBJCE + 0x485) == 0, "IRQ fail aborts")
        self.check(not any(t[0] in ("slcg", "blcg") for t in self.trace), "IRQ fail skips CG")

        self.reset_objce(public_id=2, lce_index=2)
        self.state["slot_398_ret"] = STATUS_INVALID_STATE
        got = self.call("_nv019113rm", GPU, OBJCE, 1)
        self.check(got == STATUS_INVALID_STATE and self.read_b(OBJCE + 0x485) == 0, "slot_398 fail aborts")
        self.check(any(t[0] == "diag" for t in self.trace), "slot_398 fail logs diag")

        self.reset_objce(public_id=2, lce_index=2)
        self.write_b(OBJCE + 0x485, 1)
        self.state["slot_3e8_ret"] = STATUS_INVALID_STATE
        got = self.call("_nv019108rm", GPU, OBJCE, 1)
        self.check(got == STATUS_INVALID_STATE and self.read_b(OBJCE + 0x485) == 0, "unload slot_3e8 fail")
        self.check(not any(t[0] == "slot_250" for t in self.trace), "slot_3e8 fail skips IRQ disable")

        self.reset_objce(public_id=2, lce_index=2)
        self.write_b(OBJCE + 0x485, 1)
        self.state["slot_250_ret"] = STATUS_INVALID_STATE
        got = self.call("_nv019108rm", GPU, OBJCE, 1)
        self.check(got == STATUS_INVALID_STATE and self.read_b(OBJCE + 0x485) == 0, "unload IRQ fail")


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

    oracle = CeOracle(binary)
    total = oracle.run_all()
    print(f"OK: {total} GP104 OBJCE binary oracle checks passed ({len(ROOTS)} functions)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
