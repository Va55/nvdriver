#!/usr/bin/env python3
"""Unicorn characterization of 9 stock 580.178.04 GR unload & helper symbols.

Executes the original `nv-kernel.o_binary` instructions
(`5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b`) under Unicorn
for the 9 symbols referenced in `src/nvidia/src/gpu/gr_unload.rs` that are not
tested as standalone entries in `check_gpu_graphics_unload_binary.py`:
  - _nv031795rm  (GR+0xbf8): clear FECS host IRQ enable (write 0x409c24 = 0)
  - _nv032727rm  (GR+0x4e0): write PGRAPH exception enable (0x40011c = val)
  - _nv032725rm  (GR+0x4e8): write PGRAPH interrupt enable (0x400134 = val)
  - _nv033430rm  (GR+0xe68): read current context from 0x409b00 (bit 31 valid)
  - _nv044740rm  (MEMSYS+0xb08): LTC count wrapper calling MEMSYS+0xb10 (+ diag if 0)
  - _nv031798rm  (GR+0xda8): clear per-LTC interrupt enables from 0x410204
  - _nv033002rm  (GPC TPC count): GRinfo+0x570 record lookup with +0x530/num_gpcs guards
  - _nv033168rm  (GR+0xf8 helper): context/FIFO-gated _nv033484rm + recovery flag +0x11
  - _nv013583rm  (GR+0x45f4 helper): _grFreeBug4208224ShaderMemory cleanup
"""
from __future__ import annotations

import argparse
import bisect
import struct
import sys
from pathlib import Path
from typing import Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))
from _binary_path import REFERENCE_580_SHA256, resolve_580_binary, verify_580_binary  # noqa: E402
from elftools.elf.elffile import ELFFile  # noqa: E402
from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64, UC_PROT_EXEC, UC_PROT_READ, Uc  # noqa: E402
from unicorn.x86_const import (  # noqa: E402
    UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_R12, UC_X86_REG_R13, UC_X86_REG_R14, UC_X86_REG_R15,
    UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RBX, UC_X86_REG_RCX, UC_X86_REG_RDI,
    UC_X86_REG_RDX, UC_X86_REG_RIP, UC_X86_REG_RSI, UC_X86_REG_RSP,
)

TEXT, RODATA_STR, RODATA_SYM, DATA, STACK, STOP, STUBS = (
    0x10000000, 0x20000000, 0x20001000, 0x30000000, 0x40000000, 0x50000000, 0x70000000,
)
GPU, GPU_PEER1, GPU_PEER2 = DATA, DATA + 0x2400, DATA + 0x4800
GR, GR_PEER1, GR_PEER2 = DATA + 0x6C00, DATA + 0xB400, DATA + 0xFC00
MEMSYS, FIFO, IO_OBJ, IO_VTBL, GRINFO, FECS = (
    DATA + 0x14400, DATA + 0x15000, DATA + 0x15400, DATA + 0x15500, DATA + 0x15600, DATA + 0x16000,
)
CUR_CTX, OTHER_CTX, SHADER_DESC, SHADER_MEM, SHADER_ENTRY = (
    DATA + 0x16400, DATA + 0x16900, DATA + 0x16E00, DATA + 0x17000, DATA + 0x17200,
)
PRIV_OBJ, OUT_BUF, GPC_RECS, GR_MGR = (
    DATA + 0x17400, DATA + 0x17500, DATA + 0x17600, DATA + 0x18800,
)
STACK_RSP, STACK_RBP, DATA_SIZE, STACK_SIZE = STACK + 0xC000, STACK + 0xA000, 0x1A000, 0x10000
(
    INDIRECT, IO_READ32, IO_WRITE32, GR_C78, GR_AD0, GR_AC8,
    MEMSYS_B08, MEMSYS_B10, MEMSYS_998, GPU_1A0,
) = (STUBS + 0x10 * i for i in range(10))
RODATA_STR_OFF, RODATA_STR_BYTES = 0x4CE69B0, b"_grFreeBug4208224ShaderMemory\x00"
RODATA_SYM_NAME, RODATA_SYM_SIZE = "_nv003126rm", 0x28

ROOTS = (
    "_nv031795rm", "_nv032727rm", "_nv032725rm", "_nv033430rm", "_nv044740rm",
    "_nv031798rm", "_nv033002rm", "_nv033168rm", "_nv013583rm",
)
HOOKED_SYMS = (
    "_nv029329rm", "_nv005245rm", "_nv031390rm", "_nv032895rm", "_nv033484rm",
    "_nv031426rm", "_nv031478rm", "_nv031424rm", "_nv030927rm", "_nv000333rm",
    "_nv043717rm", "_nv043739rm", "_nv052705rm", "_nv043773rm", "_nv026107rm",
    "_nv043704rm", "_nv043699rm", "_nv031395rm", "_nv031482rm",
    "_nv047868rm", "_nv047869rm", "_nv046745rm", "_nv046747rm",
)
ARG_REGS = (
    UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX,
    UC_X86_REG_RCX, UC_X86_REG_R8, UC_X86_REG_R9,
)
CALLEE_SAVED = (
    (UC_X86_REG_RBX, 0x1111111111111111), (UC_X86_REG_R12, 0x2222222222222222),
    (UC_X86_REG_R13, 0x3333333333333333), (UC_X86_REG_R14, 0x4444444444444444),
    (UC_X86_REG_R15, 0x5555555555555555),
)


class GrUnloadOracle:
    def __init__(self, binary_path: Path) -> None:
        self.checks = 0
        self.events: list[tuple] = []
        self.state: dict[str, object] = {}
        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            all_syms = list(elf.get_section_by_name(".symtab").iter_symbols())
            text = bytearray(elf.get_section_by_name(".text").data())
            rodata = elf.get_section_by_name(".rodata").data()
            text_idx = elf.get_section_index(".text")
            rodata_idx = elf.get_section_index(".rodata")
            self.by_name = self._collect_unique(all_syms, ROOTS + HOOKED_SYMS, text_idx)
            ro_sym = self._collect_unique(all_syms, (RODATA_SYM_NAME,), rodata_idx)[RODATA_SYM_NAME]
            starts = {s["st_value"]: s.name for s in all_syms if s["st_shndx"] == text_idx and s["st_size"]}
            relas = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in elf.get_section_by_name(".rela.text").iter_relocations()
            )
        str_bytes = rodata[RODATA_STR_OFF : RODATA_STR_OFF + len(RODATA_STR_BYTES)]
        self.check(str_bytes == RODATA_STR_BYTES, f"unexpected rodata string: {str_bytes!r}")
        self.check(ro_sym["st_size"] == RODATA_SYM_SIZE, f"unexpected {RODATA_SYM_NAME} size")
        sym_bytes = rodata[ro_sym["st_value"] : ro_sym["st_value"] + RODATA_SYM_SIZE]
        rela_offs = [r[0] for r in relas]
        patched = 0
        for name in ROOTS:
            sym = self.by_name[name]
            start, size = sym["st_value"], sym["st_size"]
            for off, kind, sym_idx, addend in relas[bisect.bisect_left(rela_offs, start) : bisect.bisect_left(rela_offs, start + size)]:
                target = all_syms[sym_idx]
                sh = target["st_shndx"]
                if target.name == "__x86_indirect_thunk_rax" and kind == 2:
                    addr, rel_addend = INDIRECT, addend
                elif target.name == RODATA_SYM_NAME and sh == rodata_idx and kind == 11 and addend == 0:
                    addr, rel_addend = RODATA_SYM, 0
                elif sh == rodata_idx and kind == 11 and target["st_value"] + addend == RODATA_STR_OFF:
                    addr, rel_addend = RODATA_STR, 0
                elif sh == text_idx and kind == 2 and off > 0 and text[off - 1] in (0xE8, 0xE9):
                    callee = starts.get(target["st_value"] + addend + 4)
                    self.check(callee in HOOKED_SYMS or callee in ROOTS, f"unexpected callee {callee} in {name}+0x{off - start:x}")
                    addr, rel_addend = TEXT + target["st_value"], addend
                else:
                    raise AssertionError(f"unsupported reloc in {name}+0x{off - start:x}: kind={kind} target={target.name!r} sh={sh} addend={addend:#x}")
                struct.pack_into("<i", text, off, addr + rel_addend - (TEXT + off if kind == 2 else 0))
                patched += 1
        self.check(patched > 0, "no relocations were patched")
        self.uc = Uc(UC_ARCH_X86, UC_MODE_64)
        self.uc.mem_map(TEXT, (len(text) + 4095) & ~4095, UC_PROT_READ | UC_PROT_EXEC)
        self.uc.mem_map(RODATA_STR, 0x1000, UC_PROT_READ)
        self.uc.mem_map(RODATA_SYM, 0x1000, UC_PROT_READ)
        self.uc.mem_map(DATA, DATA_SIZE)
        self.uc.mem_map(STACK, STACK_SIZE)
        self.uc.mem_map(STOP, 0x1000, UC_PROT_READ | UC_PROT_EXEC)
        self.uc.mem_map(STUBS, 0x1000, UC_PROT_READ | UC_PROT_EXEC)
        self.uc.mem_write(TEXT, bytes(text))
        self.uc.mem_write(RODATA_STR, str_bytes)
        self.uc.mem_write(RODATA_SYM, sym_bytes)
        self.uc.hook_add(
            UC_HOOK_CODE,
            lambda emu, _a, _s, _u: emu.reg_write(UC_X86_REG_RIP, emu.reg_read(UC_X86_REG_RAX)),
            begin=INDIRECT, end=INDIRECT,
        )
        for sym_name in HOOKED_SYMS:
            entry = TEXT + self.by_name[sym_name]["st_value"]
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(sym_name), begin=entry, end=entry)
        for stub_name, addr in (
            ("IO_READ32", IO_READ32), ("IO_WRITE32", IO_WRITE32), ("GR_C78", GR_C78),
            ("GR_AD0", GR_AD0), ("GR_AC8", GR_AC8), ("MEMSYS_B08", MEMSYS_B08),
            ("MEMSYS_B10", MEMSYS_B10), ("MEMSYS_998", MEMSYS_998), ("GPU_1A0", GPU_1A0),
        ):
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(stub_name), begin=addr, end=addr)

    def _collect_unique(self, all_syms: list, names: tuple[str, ...], sec_idx: int) -> dict:
        wanted, out = set(names), {}
        for sym in all_syms:
            if sym.name in wanted and sym["st_shndx"] == sec_idx and sym["st_size"] > 0:
                self.check(sym.name not in out, f"duplicate symbol {sym.name} in section {sec_idx}")
                out[sym.name] = sym
        for name in names:
            self.check(name in out, f"missing symbol {name} in section {sec_idx}")
        return out

    def check(self, cond: bool, msg: str) -> None:
        self.checks += 1
        if not cond:
            raise AssertionError(msg)

    def _leave(self, emu: Uc, value: int = 0) -> None:
        rsp = emu.reg_read(UC_X86_REG_RSP)
        ret = struct.unpack("<Q", emu.mem_read(rsp, 8))[0]
        emu.reg_write(UC_X86_REG_RSP, rsp + 8)
        emu.reg_write(UC_X86_REG_RAX, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(UC_X86_REG_RIP, ret)

    def _q(self, addr: int) -> int:
        return struct.unpack("<Q", self.uc.mem_read(addr, 8))[0]

    def _d(self, addr: int) -> int:
        return struct.unpack("<I", self.uc.mem_read(addr, 4))[0]

    def _b(self, addr: int) -> int:
        return self.uc.mem_read(addr, 1)[0]

    def _wq(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))

    def _wd(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def _wb(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, bytes([val & 0xFF]))

    def _make_hook(self, name: str) -> Callable:
        def handler(emu: Uc, _addr: int, _size: int, _user: object) -> None:
            args = [emu.reg_read(r) for r in ARG_REGS]
            st, val = self.state, 0
            if name == "IO_READ32":
                off = args[1] & 0xFFFFFFFF
                self.events.append(("rd", args[0], off))
                reads = st["reads"]
                self.check(off in reads, f"unexpected MMIO read at {off:#x}")
                val = int(reads[off])
            elif name == "IO_WRITE32":
                off, wval = args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF
                self.events.append(("wr", args[0], off, wval))
                val = int(st.get("write_ret", 0))
            elif name == "GR_C78":
                self.events.append(("gr_c78", args[0], args[1]))
                val = int(st["num_gpcs"])
            elif name == "GR_AD0":
                self.events.append(("gr_ad0", args[0], args[1], args[2] & 0xFFFFFFFF))
                val = int(st["gr_ad0_ret"])
            elif name == "GR_AC8":
                self.events.append(("gr_ac8", args[0], args[1]))
                self._wq(args[2], int(st["gr_ac8_out"]))
                val = int(st["gr_ac8_ret"])
            elif name == "MEMSYS_B08":
                self.events.append(("memsys_b08", args[0], args[1]))
                val = int(st["ltc_count"])
            elif name == "MEMSYS_B10":
                self.events.append(("memsys_b10", args[0], args[1]))
                val = int(st["b10_ret"])
            elif name == "MEMSYS_998":
                self.events.append(("memsys_998", args[0], args[1], args[2] & 0xFFFFFFFF))
                val = int(st.get("memsys_998_ret", 0xDEAD1001))
            elif name == "GPU_1A0":
                self.events.append(("gpu_1a0", args[0]))
                val = int(st["gpu_1a0_ret"])
            elif name == "_nv029329rm":
                self.events.append(("nv029329", args[0], args[1] & 0xFFFFFFFF))
                val = int(st.get("grinfo_ptr", GRINFO))
            elif name == "_nv005245rm":
                self.events.append(("nv005245", args[0], args[1]))
                val = int(st.get("priv_ptr", PRIV_OBJ))
            elif name == "_nv031390rm":
                self.events.append(("nv031390", args[0]))
                val = int(bool(st.get("sli_enabled", False)))
            elif name == "_nv032895rm":
                self.events.append(("nv032895", args[0], args[1]))
                self._wq(args[2], int(st["ctx_out"]))
                val = int(st.get("nv032895_ret", 0xDEADBEEF))
            elif name == "_nv033484rm":
                self.events.append(("nv033484", args[0], args[1]))
                val = int(st["nv033484_ret"])
            elif name == "_nv031426rm":
                self.events.append(("nv031426", args[0]))
                val = int(st.get("parent_gpu", args[0]))
            elif name == "_nv031395rm":
                self.events.append(("nv031395", args[0] & 0xFFFFFFFF))
                val = int(st["gpu_mask"])
            elif name == "_nv031478rm":
                self.events.append(("nv031478", args[0], args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF, args[4]))
                val = 0xDEAD0002
            elif name == "_nv031482rm":
                self.events.append(("nv031482", args[0], args[1] & 0xFFFFFFFF))
                val = 0xDEAD0003
            elif name == "_nv031424rm":
                idx, peers = self._d(args[1]), list(st["peers"])
                self.events.append(("nv031424", args[0] & 0xFFFFFFFF, idx))
                val = peers[idx] if idx < len(peers) else 0
                if idx < len(peers):
                    self._wd(args[1], idx + 1)
            elif name == "_nv030927rm":
                self.events.append(("nv030927", args[0]))
                val = int(bool(st["nv030927_map"][args[0]]))
            elif name == "_nv000333rm":
                self.events.append(("nv000333", args[0]))
                val = int(st["gr_map"][args[0]])
            elif name == "_nv043717rm":
                self.events.append(("nv043717", args[0], args[1]))
                val = int(st["desc_map"][args[1]])
            elif name == "_nv043739rm":
                self.events.append(("nv043739", args[0], args[1], args[2] & 0xFFFFFFFF))
                val = int(st["entry_map"][args[0]])
            elif name == "_nv052705rm":
                self.events.append(("nv052705", args[0], args[1] & 0xFFFFFFFF, args[2]))
                val = 0xDEAD0004
            elif name == "_nv043773rm":
                self.events.append(("nv043773", args[0], args[1], args[2] & 0xFFFFFFFF))
                val = 0xDEAD0005
            elif name == "_nv026107rm":
                arg7 = struct.unpack("<Q", emu.mem_read(emu.reg_read(UC_X86_REG_RSP) + 8, 8))[0]
                self.events.append(("nv026107", args[0], args[1], args[2], args[3], args[4], args[5] & 0xFFFFFFFF, arg7))
                val = 0xDEAD0006
            elif name == "_nv043704rm":
                self.events.append(("nv043704", args[0]))
                val = 0xDEAD0007
            elif name == "_nv043699rm":
                self.events.append(("nv043699", args[0]))
                val = 0xDEAD0008
            elif name in ("_nv047868rm", "_nv047869rm"):
                self.events.append((name, args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
                val = 0xDEAD2001
            elif name == "_nv046745rm":  # 1-arg (line)
                self.events.append((name, args[0] & 0xFFFFFFFF))
                val = 0xDEAD2002
            elif name == "_nv046747rm":  # 2-arg (status, line)
                self.events.append((name, args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
                val = 0xDEAD2002
            else:
                raise AssertionError(f"unhandled hook {name}")
            self._leave(emu, val)
        return handler

    def reset(self, *, wire_b08_real: bool = False) -> None:
        self.events.clear()
        self.state.clear()
        self.uc.mem_write(DATA, b"\x00" * DATA_SIZE)
        self.uc.mem_write(STACK, b"\x5A" * STACK_SIZE)
        self._wq(IO_OBJ, IO_VTBL)
        self._wq(IO_VTBL + 0x28, IO_READ32)
        self._wq(IO_VTBL + 0x40, IO_WRITE32)
        for gpu, gr in ((GPU, GR), (GPU_PEER1, GR_PEER1), (GPU_PEER2, GR_PEER2)):
            self._wq(gpu + 0x1A0, GPU_1A0)
            self._wq(gpu + 0x1EC0, MEMSYS)
            self._wq(gpu + 0x2100, FIFO)
            self._wq(gr + 0x17A8, IO_OBJ)
            self._wq(gr + 0xC78, GR_C78)
            self._wq(gr + 0xAD0, GR_AD0)
            self._wq(gr + 0xAC8, GR_AC8)
            self._wq(gr + 0x15E8, FECS)
            self._wq(gr + 0x15F8, GR_MGR)
        self._wq(MEMSYS + 0xB08, TEXT + self.by_name["_nv044740rm"]["st_value"] if wire_b08_real else MEMSYS_B08)
        self._wq(MEMSYS + 0xB10, MEMSYS_B10)
        self._wq(MEMSYS + 0x998, MEMSYS_998)

    def call(self, name: str, *args: int) -> int:
        self.uc.reg_write(UC_X86_REG_RAX, 0xCAFE0000DEAD1234)
        for reg, val in CALLEE_SAVED:
            self.uc.reg_write(reg, val)
        for reg, arg in zip(ARG_REGS, args):
            self.uc.reg_write(reg, arg & 0xFFFFFFFFFFFFFFFF)
        self._wq(STACK_RSP - 8, STOP)
        self.uc.reg_write(UC_X86_REG_RSP, STACK_RSP - 8)
        self.uc.reg_write(UC_X86_REG_RBP, STACK_RBP)
        self.uc.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=200_000)
        self.check(self.uc.reg_read(UC_X86_REG_RIP) == STOP, f"{name}: did not reach STOP")
        self.check(self.uc.reg_read(UC_X86_REG_RSP) == STACK_RSP, f"{name}: RSP imbalance")
        self.check(self.uc.reg_read(UC_X86_REG_RBP) == STACK_RBP, f"{name}: RBP imbalance")
        for reg, val in CALLEE_SAVED:
            self.check(self.uc.reg_read(reg) == val, f"{name}: clobbered callee-saved reg {reg}")
        return self.uc.reg_read(UC_X86_REG_RAX) & 0xFFFFFFFF

    def test_simple_mmio_writes(self) -> None:
        for sentinel in (0, 0xDEADBEEF):
            self.reset()
            self.state["write_ret"] = sentinel
            self.check(self.call("_nv031795rm", GPU, GR) == sentinel, "_nv031795rm ret")
            self.check(self.events == [("wr", IO_OBJ, 0x409C24, 0)], f"_nv031795rm: {self.events}")
        for sym, reg in (("_nv032727rm", 0x40011C), ("_nv032725rm", 0x400134)):
            for val, sentinel in ((0, 0xCAFEBABE), (1, 0), (0xFFFFFFFF, 0x11223344), (0x12345678, 0x5A)):
                self.reset()
                self.state["write_ret"] = sentinel
                self.check(self.call(sym, GPU, GR, val) == sentinel, f"{sym}({val:#x}) ret")
                self.check(self.events == [("wr", IO_OBJ, reg, val)], f"{sym}: {self.events}")

    def test_nv033430rm(self) -> None:
        for word in (0, 0x3ABCDEF0, 0x7FFFFFFF):
            self.reset()
            self.uc.mem_write(OUT_BUF, b"\xAA" * 16)
            self.state["reads"] = {0x409B00: word}
            self.check(self.call("_nv033430rm", GPU, GR, OUT_BUF) == 0x21, f"_nv033430rm({word:#x}) ret")
            self.check(self.uc.mem_read(OUT_BUF, 16) == b"\x00" * 16, f"_nv033430rm({word:#x}) out")
            self.check(self.events == [("rd", IO_OBJ, 0x409B00)], f"_nv033430rm({word:#x}) events")
        for word in (0x80000000, 0x90000001, 0xA1234567, 0xB07FDB90, 0xF0000000, 0xFFFFFFFF):
            self.reset()
            self.uc.mem_write(OUT_BUF, b"\xAA" * 16)
            self.state["reads"] = {0x409B00: word}
            self.check(self.call("_nv033430rm", GPU, GR, OUT_BUF) == 0, f"_nv033430rm({word:#x}) ret")
            self.check(self._q(OUT_BUF) == ((word << 12) & 0x000000FFFFFFF000), f"_nv033430rm({word:#x}) pa")
            self.check(self._d(OUT_BUF + 8) == ((word >> 28) & 0x3), f"_nv033430rm({word:#x}) target")
            self.check(self._d(OUT_BUF + 12) == 0, f"_nv033430rm({word:#x}) pad")
            self.check(self.events == [("rd", IO_OBJ, 0x409B00)], f"_nv033430rm({word:#x}) events")

    def test_nv044740rm_and_nv031798rm(self) -> None:
        for count in (0, 1, 4, 0x10, 0x1F, 0xFFFFFFFF):
            self.reset()
            self.state["b10_ret"] = count
            self.check(self.call("_nv044740rm", GPU, MEMSYS) == count, f"_nv044740rm({count:#x}) ret")
            exp = [("memsys_b10", GPU, MEMSYS)]
            if count == 0:
                exp += [("_nv047869rm", 0xEDEDD73, 0x3D80000), ("_nv046745rm", 0x3D8)]
            self.check(self.events == exp, f"_nv044740rm({count:#x}): {self.events}")
        self.reset()
        self._wb(GR + 0x160C, 0)
        self._wq(GPU + 0x1EC0, 0xDEAD0000)
        self.call("_nv031798rm", GPU, GR)
        self.check(self.events == [], f"_nv031798rm(!three_d): {self.events}")
        for count, stride in ((0, 0x2000), (1, 0x2000), (3, 0x2000), (4, 0xFFFE0000)):
            self.reset()
            self._wb(GR + 0x160C, 1)
            self._wd(GR + 0x188C, stride)
            self.state.update(ltc_count=count, write_ret=0xDEAD4001)
            self.call("_nv031798rm", GPU, GR)
            exp, base = [("memsys_b08", GPU, MEMSYS)], 0x410204
            for _ in range(count):
                exp += [("wr", IO_OBJ, base, 0), ("wr", IO_OBJ, (base + 4) & 0xFFFFFFFF, 0)]
                base = (base + stride) & 0xFFFFFFFF
            self.check(self.events == exp, f"_nv031798rm({count},{stride:#x}): {self.events}")
        for count in (0, 2):
            self.reset(wire_b08_real=True)
            self._wb(GR + 0x160C, 1)
            self._wd(GR + 0x188C, 0x2000)
            self.state.update(b10_ret=count, write_ret=0xDEAD4001)
            self.call("_nv031798rm", GPU, GR)
            exp = [("memsys_b10", GPU, MEMSYS)]
            if count == 0:
                exp += [("_nv047869rm", 0xEDEDD73, 0x3D80000), ("_nv046745rm", 0x3D8)]
            else:
                for i in range(count):
                    b = 0x410204 + 0x2000 * i
                    exp += [("wr", IO_OBJ, b, 0), ("wr", IO_OBJ, b + 4, 0)]
            self.check(self.events == exp, f"wired _nv031798rm({count}): {self.events}")

    def test_nv033002rm(self) -> None:
        self.reset()
        self._wb(GRINFO + 0x530, 0)
        self._wq(GRINFO + 0x570, 0xDEAD0000)
        self.state["num_gpcs"] = 6
        self.check(self.call("_nv033002rm", GPU, GR, 0) == 0, "_nv033002rm(uninit) ret")
        self.check(
            self.events == [("nv029329", GR_MGR, 0x18), ("_nv047869rm", 0xE474F82, 0x22520000), ("_nv046745rm", 0x2252)],
            f"_nv033002rm(uninit): {self.events}",
        )
        counts = [7, 6, 5, 4, 8, 3]
        for num_gpcs, idx, expected in ((0, 0, 0), (6, 0, 7), (6, 1, 6), (6, 5, 3), (6, 6, 0), (6, 0xFFFFFFFF, 0)):
            self.reset()
            self._wb(GRINFO + 0x530, 1)
            self._wq(GRINFO + 0x570, GPC_RECS)
            for i, c in enumerate(counts):
                self._wd(GPC_RECS + i * 0x1F0, c)
            self._wd(GPC_RECS + len(counts) * 0x1F0, 0xDEADBEEF)
            self.state["num_gpcs"] = num_gpcs
            self.check(self.call("_nv033002rm", GPU, GR, idx) == expected, f"_nv033002rm({num_gpcs},{idx:#x})")
            self.check(self.events == [("nv029329", GR_MGR, 0x18), ("gr_c78", GPU, GR)], f"_nv033002rm events: {self.events}")

    def test_nv033168rm(self) -> None:
        def setup(*, sli=False, fecs=1, priv=0, num_gpcs=6, f168=0, f178=0, f208=0,
                  ctx=0, cur398=0, ctx398=0, f8=0, inst=2, s84=0, g1a0=0):
            self.reset()
            self.state.update(sli_enabled=sli, num_gpcs=num_gpcs, ctx_out=ctx,
                              nv032895_ret=0xDEADBEEF, nv033484_ret=s84, gpu_1a0_ret=g1a0)
            self._wb(FECS + 0x1F8, fecs)
            self._wb(PRIV_OBJ + 0x11, priv)
            self._wd(FIFO + 0x168, f168)
            self._wq(FIFO + 0x178, f178)
            self._wb(FIFO + 0x208, f208)
            if f178:
                self._wq(f178 + 0x398, cur398)
            if ctx:
                self._wq(ctx + 0x398, ctx398)
            self._wb(GR + 0xF8, f8)
            self._wd(GR + 0x1600, inst)

        head = [("nv005245", GR, RODATA_SYM), ("nv031390", GPU)]
        setup(sli=True, fecs=0)
        self.check(self.call("_nv033168rm", GPU, GR) == 0, "sli continue")
        self.check(self.events == head + [("_nv047869rm", 0xE474F82, 0xE590000), ("_nv046745rm", 0xE59)], f"sli: {self.events}")
        self.check(self._b(PRIV_OBJ + 0x11) == 0, "sli priv+0x11")
        setup(priv=1)
        self.check(self.call("_nv033168rm", GPU, GR) == 0x62, "priv+0x11 returns 0x62")
        self.check(self.events == head, f"priv+0x11: {self.events}")
        setup(num_gpcs=0)
        self.check(self.call("_nv033168rm", GPU, GR) == 0, "0 GPCs returns 0")
        self.check(self.events == head + [("gr_c78", GPU, GR)], f"0 GPCs: {self.events}")
        self.check(self._b(PRIV_OBJ + 0x11) == 0, "0 GPCs priv+0x11")
        setup(f168=1, f178=0)
        self.check(self.call("_nv033168rm", GPU, GR) == 0x21, "null cur ctx returns 0x21")
        self.check(self.events == head + [("gr_c78", GPU, GR), ("_nv047869rm", 0xE474F82, 0xE7B0000), ("_nv046745rm", 0xE7B)], f"e7b: {self.events}")
        self.check(self._b(PRIV_OBJ + 0x11) == 0, "e7b priv+0x11")
        for label, kw in (
            ("zero_398", dict(cur398=0, ctx398=0, f208=0)),
            ("diff_398_and_nonbit5", dict(cur398=0x1111, ctx398=0x2222, f208=0xDF)),
        ):
            setup(f168=1, f178=CUR_CTX, ctx=OTHER_CTX, **kw)
            self.check(self.call("_nv033168rm", GPU, GR) == 0, f"skip {label}")
            self.check(self.events == head + [("gr_c78", GPU, GR), ("nv032895", GPU, GR)], f"skip {label}: {self.events}")
            self.check(self._b(PRIV_OBJ + 0x11) == 0, f"skip {label} priv+0x11")
        for label, kw in (
            ("ctx_null", dict(f168=1, f178=CUR_CTX, ctx=0)),
            ("fifo_168_zero", dict(f168=0, f178=CUR_CTX, ctx=OTHER_CTX)),
            ("ctx_eq_cur", dict(f168=1, f178=CUR_CTX, ctx=CUR_CTX)),
            ("shared_398", dict(f168=1, f178=CUR_CTX, ctx=OTHER_CTX, cur398=0x4444, ctx398=0x4444)),
            ("fifo_208_bit5", dict(f168=1, f178=CUR_CTX, ctx=OTHER_CTX, f208=0x20)),
        ):
            setup(inst=3, **kw)
            self.check(self.call("_nv033168rm", GPU, GR) == 0, f"{label} ret 0")
            self.check(
                self.events == head + [("gr_c78", GPU, GR), ("nv032895", GPU, GR), ("nv033484", GPU, GR), ("memsys_998", GPU, MEMSYS, 0xD334DF03)],
                f"{label}: {self.events}",
            )
        setup(f8=0, s84=0x40)
        self.check(self.call("_nv033168rm", GPU, GR) == 0x40, "f8=0 ret")
        self.check(self.events == head + [("gr_c78", GPU, GR), ("nv032895", GPU, GR), ("nv033484", GPU, GR)], f"f8=0: {self.events}")
        self.check(self._b(PRIV_OBJ + 0x11) == 0, "f8=0 priv+0x11")
        setup(f8=1, s84=0x40, g1a0=0)
        self.check(self.call("_nv033168rm", GPU, GR) == 0x40, "f8=1 ret")
        self.check(self.events == head + [("gr_c78", GPU, GR), ("nv032895", GPU, GR), ("nv033484", GPU, GR), ("gpu_1a0", GPU)], f"f8=1: {self.events}")
        self.check(self._b(PRIV_OBJ + 0x11) == 1, "f8=1 priv+0x11")
        setup(f8=1, s84=0x40, g1a0=0x55)
        self.check(self.call("_nv033168rm", GPU, GR) == 0x40, "f8=1(fail) ret")
        self.check(
            self.events == head + [("gr_c78", GPU, GR), ("nv032895", GPU, GR), ("nv033484", GPU, GR), ("gpu_1a0", GPU), ("_nv047869rm", 0xE474F82, 0xE9E1000), ("_nv046747rm", 0x55, 0xE9E)],
            f"f8=1(fail): {self.events}",
        )
        self.check(self._b(PRIV_OBJ + 0x11) == 1, "f8=1(fail) priv+0x11")

    def test_nv013583rm(self) -> None:
        self.reset()
        self._wb(GR + 0x45F4, 1)
        self.state["parent_gpu"] = GPU_PEER1
        self.call("_nv013583rm", GPU, GR)
        self.check(self.events == [("nv031426", GPU)], f"non-parent: {self.events}")
        self.check(self._b(GR + 0x45F4) == 1, "non-parent keeps +0x45f4")
        for ac8_ret, ac8_out in ((0, SHADER_MEM), (0x1D, 0x1234), (0, 0)):
            self.reset()
            self._wb(GR + 0x45F4, 1)
            self._wq(GR + 0x45E0, 0)
            self.state.update(gr_ad0_ret=0xDEAD0001, gr_ac8_ret=ac8_ret, gr_ac8_out=ac8_out)
            self.call("_nv013583rm", GPU, GR)
            exp = [("nv031426", GPU), ("gr_ad0", GPU, GR, 0), ("gr_ac8", GPU, GR)]
            if ac8_ret != 0 or ac8_out == 0:
                exp.append(("_nv047868rm", 0xE3B5D95, 0x1AD00000))
            self.check(self._b(GR + 0x45F4) == 0, "null +0x45e0 clears +0x45f4")
            self.check(self.events == exp, f"null +0x45e0: {self.events}")
        for has_entry, has_mem, ac8_ret in ((True, True, 0), (True, False, 0), (False, True, 0), (False, False, 0x1D)):
            self.reset()
            self._wb(GR + 0x45F4, 1)
            self._wd(GPU + 0xCAC, 0x20)
            self._wq(GPU + 0x1FB0, 0xBEEF00)
            self._wq(GR + 0x45E0, SHADER_DESC)
            self._wq(GR + 0x45E8, 0x11223344)
            self._wq(SHADER_DESC + 0x30, 0x55667788)
            self.state.update(
                gr_ad0_ret=0xDEAD0001, gr_ac8_ret=ac8_ret, gr_ac8_out=SHADER_MEM if has_mem else 0,
                gr_map={GPU: GR}, desc_map={GPU: 0xAA00}, entry_map={GPU: SHADER_ENTRY if has_entry else 0},
            )
            self.call("_nv013583rm", GPU, GR)
            exp = [("nv031426", GPU), ("gr_ad0", GPU, GR, 0), ("gr_ac8", GPU, GR)]
            if ac8_ret != 0 or not has_mem:
                exp.append(("_nv047868rm", 0xE3B5D95, 0x1AD00000))
            exp += [("nv031478", GPU, 0, 1, 1, RODATA_STR), ("nv000333", GPU), ("nv043717", SHADER_DESC, GPU), ("nv043739", GPU, 0xAA00, 0)]
            if has_entry:
                exp += [("nv052705", SHADER_ENTRY, 0, 0x55667788), ("nv043773", GPU, 0xAA00, 0)]
            exp.append(("nv031478", GPU, 0, 1, 0, RODATA_STR))
            if ac8_ret == 0 and has_mem:
                exp.append(("nv026107", GPU, 0xBEEF00, SHADER_MEM, 0x11223344, SHADER_DESC, 0, 0))
            exp += [("nv043704", SHADER_DESC), ("nv043699", SHADER_DESC)]
            self.check(self._b(GR + 0x45F4) == 0 and self._q(GR + 0x45E0) == 0, "single cleared fields")
            self.check(self.events == exp, f"single({has_entry},{has_mem},{ac8_ret:#x}): {self.events}")
        self.reset()
        self._wb(GR + 0x45F4, 1)
        self._wd(GPU + 0xCAC, 0x10)
        self._wd(GPU + 0xC9C, 2)
        self._wq(GR + 0x45E0, SHADER_DESC)
        self.state.update(
            sli_enabled=False, gpu_mask=0b1111, gr_ad0_ret=0xDEAD0001, gr_ac8_ret=0, gr_ac8_out=0,
            nv030927_map={GPU: True}, gr_map={GPU: GR}, desc_map={GPU: 0xBB00}, entry_map={GPU: 0},
        )
        self.call("_nv013583rm", GPU, GR)
        self.check(self._b(GR + 0x45F4) == 0 and self._q(GR + 0x45E0) == 0, "non-SLI cleared fields")
        self.check(self.events == [
            ("nv031426", GPU), ("gr_ad0", GPU, GR, 0), ("gr_ac8", GPU, GR), ("_nv047868rm", 0xE3B5D95, 0x1AD00000),
            ("nv031395", 0x10), ("nv031426", GPU), ("nv031390", GPU), ("nv031478", GPU, 0, 1, 1, RODATA_STR),
            ("nv030927", GPU), ("nv000333", GPU), ("nv043717", SHADER_DESC, GPU), ("nv043739", GPU, 0xBB00, 0),
            ("nv031478", GPU, 0, 1, 0, RODATA_STR), ("nv043704", SHADER_DESC), ("nv043699", SHADER_DESC),
        ], f"non-SLI: {self.events}")
        self.reset()
        self._wd(GPU + 0xCAC, 0x10)
        self._wd(GPU + 0xC9C, 2)
        self._wb(GPU + 0x90C, 1)
        self._wb(GPU_PEER1 + 0x90C, 0)
        self._wb(GPU_PEER2 + 0x90C, 1)
        for g in (GR, GR_PEER1, GR_PEER2):
            self._wb(g + 0x45F4, 1)
        self._wq(GR + 0x45E0, SHADER_DESC)
        self._wq(SHADER_DESC + 0x30, 0x778899AA)
        self.state.update(
            sli_enabled=True, gpu_mask=0b0111, gr_ad0_ret=0xDEAD0001, gr_ac8_ret=0, gr_ac8_out=0,
            peers=[GPU_PEER1, GPU_PEER2], nv030927_map={GPU: False, GPU_PEER1: False, GPU_PEER2: False},
            gr_map={GPU: GR, GPU_PEER2: GR_PEER2}, desc_map={GPU: 0xC0, GPU_PEER2: 0xC2},
            entry_map={GPU: 0, GPU_PEER2: SHADER_ENTRY},
        )
        self.call("_nv013583rm", GPU, GR)
        self.check(self._b(GR + 0x45F4) == 0 and self._b(GR_PEER1 + 0x45F4) == 1 and self._b(GR_PEER2 + 0x45F4) == 0 and self._q(GR + 0x45E0) == 0, "SLI fields")
        self.check(self.events == [
            ("nv031426", GPU), ("gr_ad0", GPU, GR, 0), ("gr_ac8", GPU, GR), ("_nv047868rm", 0xE3B5D95, 0x1AD00000),
            ("nv031395", 0x10), ("nv031426", GPU), ("nv031390", GPU), ("nv031478", GPU, 1, 1, 1, RODATA_STR),
            ("nv031426", GPU), ("nv031482", GPU, 0),
            ("nv030927", GPU), ("nv000333", GPU), ("nv043717", SHADER_DESC, GPU), ("nv043739", GPU, 0xC0, 0),
            ("nv031424", 0b0011, 0), ("nv030927", GPU_PEER1),
            ("nv031424", 0b0011, 1), ("nv030927", GPU_PEER2),
            ("nv000333", GPU_PEER2), ("nv043717", SHADER_DESC, GPU_PEER2), ("nv043739", GPU_PEER2, 0xC2, 0),
            ("nv052705", SHADER_ENTRY, 0, 0x778899AA), ("nv043773", GPU_PEER2, 0xC2, 0),
            ("nv031424", 0b0011, 2), ("nv031482", GPU, 1),
            ("nv031478", GPU, 1, 1, 0, RODATA_STR), ("nv043704", SHADER_DESC), ("nv043699", SHADER_DESC),
        ], f"SLI: {self.events}")
        self.reset()
        self._wd(GPU + 0xCAC, 0x10)
        self._wd(GPU + 0xC9C, 0)
        self._wb(GPU_PEER1 + 0x90C, 0)
        self._wb(GR + 0x45F4, 1)
        self._wb(GR_PEER1 + 0x45F4, 1)
        self._wq(GR + 0x45E0, SHADER_DESC)
        self.state.update(
            sli_enabled=True, gpu_mask=0b0011, gr_ad0_ret=0xDEAD0001, gr_ac8_ret=0, gr_ac8_out=0,
            peers=[GPU_PEER1], nv030927_map={GPU: True, GPU_PEER1: True},
            gr_map={GPU: GR, GPU_PEER1: GR_PEER1}, desc_map={GPU: 0xD0, GPU_PEER1: 0xD1},
            entry_map={GPU: 0, GPU_PEER1: 0},
        )
        self.call("_nv013583rm", GPU, GR)
        self.check(self._b(GR + 0x45F4) == 0 and self._b(GR_PEER1 + 0x45F4) == 0 and self._q(GR + 0x45E0) == 0, "SLI nv030927 fields")
        self.check(self.events == [
            ("nv031426", GPU), ("gr_ad0", GPU, GR, 0), ("gr_ac8", GPU, GR), ("_nv047868rm", 0xE3B5D95, 0x1AD00000),
            ("nv031395", 0x10), ("nv031426", GPU), ("nv031390", GPU), ("nv031478", GPU, 1, 1, 1, RODATA_STR),
            ("nv031426", GPU), ("nv031482", GPU, 0),
            ("nv030927", GPU), ("nv000333", GPU), ("nv043717", SHADER_DESC, GPU), ("nv043739", GPU, 0xD0, 0),
            ("nv031424", 0b0010, 0), ("nv030927", GPU_PEER1),
            ("nv000333", GPU_PEER1), ("nv043717", SHADER_DESC, GPU_PEER1), ("nv043739", GPU_PEER1, 0xD1, 0),
            ("nv031424", 0b0010, 1), ("nv031482", GPU, 1),
            ("nv031478", GPU, 1, 1, 0, RODATA_STR), ("nv043704", SHADER_DESC), ("nv043699", SHADER_DESC),
        ], f"SLI nv030927: {self.events}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, help="override path to nv-kernel.o_binary")
    args = parser.parse_args()
    binary_path = args.binary if args.binary is not None else resolve_580_binary()
    verify_580_binary(binary_path, REFERENCE_580_SHA256)
    oracle = GrUnloadOracle(binary_path)
    oracle.test_simple_mmio_writes()
    oracle.test_nv033430rm()
    oracle.test_nv044740rm_and_nv031798rm()
    oracle.test_nv033002rm()
    oracle.test_nv033168rm()
    oracle.test_nv013583rm()
    print(f"OK: {len(ROOTS)} stock 580.178.04 GR unload symbols, {oracle.checks} checks passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
