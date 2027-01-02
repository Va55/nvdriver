#!/usr/bin/env python3
"""Shared Unicorn harness for the GP104 stock-binary oracles. Host only; no hardware.

Loads the `.text` of the stock 580.178.04 `nv-kernel.o_binary`, resolves its
relocations against the fixture address map, and runs functions under Unicorn.
Each oracle subclasses `StockOracle` and supplies its fixture state
(`reset_state`) and the hooks for fixture-supplied functions (`_make_hook`).
"""

from __future__ import annotations

import bisect
import struct
from pathlib import Path

TEXT, RODATA, DATA, STACK, STOP, OTHER = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000,
)
INDIRECT = STOP + 0x100


class StockOracle:
    def __init__(
        self,
        binary_path: Path,
        roots: tuple[str, ...],
        hooked: tuple[str, ...],
        hook_points: tuple[tuple[int, str], ...],
    ) -> None:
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
        pending = list(roots)
        while pending:
            name = pending.pop()
            if name in executed or name in hooked:
                continue
            if name not in self.by_name:
                raise RuntimeError(f"missing symbol in stock binary: {name}")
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
                        if callee and callee not in hooked:
                            pending.append(callee)
                value = address + addend
                if kind in (2, 4):
                    value -= TEXT + off
                elif kind != 11:
                    raise RuntimeError(f"unsupported relocation kind {kind} in {name}+{off - start:#x}")
                if not (-0x80000000 <= value <= 0x7FFFFFFF):
                    raise RuntimeError(
                        f"relocation {value:#x} out of int32 range in {name}+{off - start:#x} ({target.name})"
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
        for name in hooked:
            entry = TEXT + self.by_name[name]["st_value"]
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=entry, end=entry)
        for addr, label in hook_points:
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(label), begin=addr, end=addr)

    def reset_state(self) -> None:
        raise NotImplementedError

    def _make_hook(self, name: str):
        raise NotImplementedError

    def _read_bar0(self, offset: int) -> int:
        offset &= 0xFFFFFFFF
        self.state["bar0_reads"].append(offset)
        return self.state["bar0"].get(offset, 0) & 0xFFFFFFFF

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value)
        emu.reg_write(self._rip, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])

    def call(self, name: str, *arguments: int) -> int:
        for reg, val in zip(self.arg_regs, arguments, strict=False):
            self.cpu.reg_write(reg, val)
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
        self.cpu.mem_write(addr, struct.pack("<Q", val))

    def h(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<H", val & 0xFFFF))

    def u32(self, addr: int) -> int:
        return struct.unpack("<I", self.cpu.mem_read(addr, 4))[0]

    def u8(self, addr: int) -> int:
        return self.cpu.mem_read(addr, 1)[0]
