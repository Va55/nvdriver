#!/usr/bin/env python3
"""Unicorn binary oracle for GP106 SEC2 mapped HS runner (`gp106_sec2_run.rs`).

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for the
`_nv*rm` functions referenced by `src/nvidia/src/gpu/gp106_sec2_run.rs`:
  - `_nv028470rm`: mapped, synchronous HS runner (MC gate, 3x reset pulse,
    IRQ save/clear/restore, create_space, map_image single/dual, descriptor
    VA fixups, bind, DMEM copy, IMEM loader transfer, bootvec, start, finish).
  - `_nv028420rm`: Falcon VASpace setup (`flcn+0x98`, `_nv060601rm` class
    `0x90f1`, root pin `space->+0xe0`, instance PDB `_nv040832rm`).
  - `_nv028379rm`: HS image mapping (`mem_mgr+0x358`, `_nv026096rm`, cache
    flag `0x10` when `image+0x7c == 0`).
  - `_nv043581rm`: `OBJMC+0x198` MC prep wrapper (RMW `0x20c |= 0x2000000c`
    + 2 us delay, or else-branch `0x20c` diagnostic read when `gpu+0x997 == 0`).
  - `_nv043589rm`: GP106 `OBJMC+0x1a8` predicate `((reg[0x80] ^ 0x70) & 0x70) == 0`.
  - Direct native helpers: `_nv028445rm`, `_nv028452rm`, `_nv028523rm`,
    `_nv028672rm`, `_nv028674rm`, `_nv028746rm`.

Fixture-hooked (not executed as native code): `_nv028467rm` (covered by
`check_gpu_gp106_sec2_control_binary.py`), `_nv060601rm`, `_nv040832rm`,
`_nv026096rm`, BAR0 I/O (`_nv053907rm`, `_nv053912rm`), delay (`_nv049598rm`),
diagnostics (`_nv047869rm`, `_nv046745rm`, `_nv046747rm`), and indirect vtable
stubs. `_nv029075rm` (`STT_OBJECT`, section 7) is pinned and relocated to
`SYS_PTR`. No hardware is touched.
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

SEC2_BASE, SEC2_EXT, HWCFG_VALUE = 0x87000, 0x87600, 0x100
STATUS_OK, STATUS_INVALID_ARGUMENT, STATUS_INVALID_STATE = 0x00, 0x1F, 0x40
STATUS_ERR_51, STATUS_MISSING_MC, STATUS_IN_USE, STATUS_TIMEOUT = 0x51, 0x56, 0x63, 0x65
ERR_BUS_LOSS, ERR_PRI_FAULT_70, ERR_PRI_FAULT_40, ERR_PRI_ZERO = (
    0xFFFFFFFF, 0xBADF5070, 0xBADF5040, 0xBAD00000,
)

TEXT, RODATA, DATA, STACK, STOP = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000,
)
GPU, FALCON, MC, MEM_MGR, DMA_MGR, GMMU = (
    DATA, DATA + 0x5000, DATA + 0x6000, DATA + 0x6400, DATA + 0x6800, DATA + 0x6C00,
)
SPACE, SPACE_VT, HOLDER, DESC, IMG_0, IMG_1 = (
    DATA + 0x7000, DATA + 0x7400, DATA + 0x7800, DATA + 0x7C00, DATA + 0x8000, DATA + 0x8200,
)
HDR, CODE, OUT_VA, SYS_PTR, SYS_HOLDER, SYS_OBJ, INST_BLK, DATA_MAP_SIZE = (
    DATA + 0x8400, DATA + 0x8800, DATA + 0x9000, DATA + 0x9400,
    DATA + 0x9500, DATA + 0x9800, DATA + 0x9C00, 0xB000,
)
INDIRECT = STOP + 0x100
STUB_NAMES = (
    "FLCN_98", "FLCN_A8", "FLCN_1C8", "FLCN_1E0", "FLCN_250", "FLCN_258",
    "FLCN_260", "FLCN_268", "FLCN_270", "FLCN_2E8", "SPACE_E0", "MEM_358",
)
STUBS = {name: STOP + 0x200 + 0x10 * i for i, name in enumerate(STUB_NAMES)}

ROOTS = ("_nv028470rm", "_nv028420rm", "_nv028379rm", "_nv043581rm", "_nv043589rm")
NATIVE_HELPERS = (
    "_nv028445rm", "_nv028452rm", "_nv028523rm", "_nv028672rm", "_nv028674rm", "_nv028746rm",
)
HOOKED = (
    "_nv028467rm", "_nv060601rm", "_nv040832rm", "_nv026096rm", "_nv053907rm",
    "_nv053912rm", "_nv049598rm", "_nv047869rm", "_nv046745rm", "_nv046747rm",
)
# Pinned from stock 580.178.04 nv-kernel.o_binary `.symtab` (addr, size, STT_*).
PINNED_SYMBOLS: dict[str, tuple[int, int, str]] = {
    "_nv028470rm": (0x57FD00, 1645, "STT_FUNC"), "_nv028420rm": (0x580370, 379, "STT_FUNC"),
    "_nv028379rm": (0x5804F0, 211, "STT_FUNC"), "_nv043581rm": (0x7AED60, 181, "STT_FUNC"),
    "_nv043589rm": (0x7AEE20, 45, "STT_FUNC"), "_nv028445rm": (0x5766B0, 111, "STT_FUNC"),
    "_nv028452rm": (0x56E420, 31, "STT_FUNC"), "_nv028523rm": (0x577B30, 318, "STT_FUNC"),
    "_nv028672rm": (0x579D50, 123, "STT_FUNC"), "_nv028674rm": (0x579CC0, 138, "STT_FUNC"),
    "_nv028746rm": (0x57A050, 360, "STT_FUNC"), "_nv028467rm": (0x577470, 1726, "STT_FUNC"),
    "_nv060601rm": (0x059F10, 565, "STT_FUNC"), "_nv040832rm": (0x59FDF0, 939, "STT_FUNC"),
    "_nv026096rm": (0x44DA20, 9455, "STT_FUNC"), "_nv053907rm": (0x5DEE90, 94, "STT_FUNC"),
    "_nv053912rm": (0x5DE7B0, 433, "STT_FUNC"), "_nv049598rm": (0xD5F410, 9, "STT_FUNC"),
    "_nv047869rm": (0x0195B0, 70, "STT_FUNC"), "_nv046745rm": (0xB03420, 13, "STT_FUNC"),
    "_nv046747rm": (0xB03430, 13, "STT_FUNC"), "_nv029075rm": (0x000008, 8, "STT_OBJECT"),
}
ALLOWED_NATIVE = set(ROOTS) | set(NATIVE_HELPERS)


def check(cond: bool, msg: str) -> None:
    if not cond:
        raise AssertionError(msg)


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
            counts: dict[str, int] = {}
            self.by_name = {}
            for sym in symbols:
                if sym.name:
                    counts[sym.name] = counts.get(sym.name, 0) + 1
                    self.by_name[sym.name] = sym
            text = bytearray(elf.get_section_by_name(".text").data())
            rodata = elf.get_section_by_name(".rodata").data()
            text_shndx = elf.get_section_index(".text")
            rodata_shndx = elf.get_section_index(".rodata")
            for name, (exp_addr, exp_size, exp_type) in PINNED_SYMBOLS.items():
                check(counts.get(name, 0) == 1, f"symbol {name} not unique: {counts.get(name, 0)}")
                sym = self.by_name[name]
                check(sym["st_value"] == exp_addr, f"{name} addr {sym['st_value']:#x} != {exp_addr:#x}")
                check(sym["st_size"] == exp_size, f"{name} size {sym['st_size']} != {exp_size}")
                check(sym["st_info"]["type"] == exp_type, f"{name} type {sym['st_info']['type']} != {exp_type}")
                if exp_type == "STT_FUNC":
                    check(sym["st_shndx"] == text_shndx, f"{name} not in .text (shndx={sym['st_shndx']})")
                else:
                    check(isinstance(sym["st_shndx"], int) and sym["st_shndx"] == 7, f"{name} bad shndx={sym['st_shndx']}")
            entries: dict[int, set[tuple[int, str]]] = {}
            for s in symbols:
                if s["st_shndx"] == text_shndx and s["st_size"] and s.name:
                    entries.setdefault(s["st_value"], set()).add((s["st_size"], s.name))
            relocations = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in elf.get_section_by_name(".rela.text").iter_relocations()
            )

        offsets = [r[0] for r in relocations]
        executed: set[tuple[int, int]] = set()
        pending = [(self.by_name[n]["st_value"], self.by_name[n]["st_size"]) for n in ALLOWED_NATIVE]
        while pending:
            start, size = pending.pop()
            if (start, size) in executed:
                continue
            executed.add((start, size))
            for off, kind, idx, addend in relocations[
                bisect.bisect_left(offsets, start) : bisect.bisect_left(offsets, start + size)
            ]:
                check(off + 4 <= start + size, f"reloc at {off:#x} exceeds [{start:#x}, {start + size:#x})")
                target = symbols[idx]
                sec = target["st_shndx"]
                if target.name == "__x86_indirect_thunk_rax":
                    address = INDIRECT
                elif target.name == "_nv029075rm":
                    address = SYS_PTR
                elif sec == rodata_shndx:
                    address = RODATA + target["st_value"]
                elif sec == text_shndx:
                    address = TEXT + target["st_value"]
                    if off > 0 and kind in (2, 4) and text[off - 1] in (0xE8, 0xE9):
                        cands = entries.get(target["st_value"] + addend + 4, set())
                        check(len(cands) == 1, f"ambiguous/missing call target at {off:#x}: {cands}")
                        c_size, callee = next(iter(cands))
                        if callee not in HOOKED:
                            check(callee in ALLOWED_NATIVE, f"unexpected native callee {callee} from {off:#x}")
                            pending.append((target["st_value"] + addend + 4, c_size))
                else:
                    raise AssertionError(f"unsupported reloc target {target.name!r} sec={sec!r} at {off:#x}")
                value = address + addend - (TEXT + off if kind in (2, 4) else 0)
                check(kind in (2, 4, 11), f"unsupported reloc {kind} at {off:#x}")
                check(-0x80000000 <= value <= 0x7FFFFFFF, f"reloc overflow {value:#x} at {off:#x}")
                struct.pack_into("<i", text, off, value)

        self.cpu = Uc(UC_ARCH_X86, UC_MODE_64)
        for addr, size in (
            (TEXT, (len(text) + 4095) & ~4095), (RODATA, (len(rodata) + 4095) & ~4095),
            (DATA, DATA_MAP_SIZE), (STACK, 0x10000), (STOP, 0x1000),
        ):
            self.cpu.mem_map(addr, size)
        self.cpu.mem_write(TEXT, bytes(text))
        self.cpu.mem_write(RODATA, rodata)
        self.entry_of = {name: TEXT + self.by_name[name]["st_value"] for name in ROOTS + NATIVE_HELPERS + HOOKED}
        self.state: dict = {}
        self.reset_state()
        self.cpu.hook_add(
            UC_HOOK_CODE,
            lambda emu, _a, _s, _u: emu.reg_write(self._rip, emu.reg_read(self._rax)),
            begin=INDIRECT, end=INDIRECT,
        )
        for name in HOOKED:
            entry = self.entry_of[name]
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=entry, end=entry)
        for label, addr in STUBS.items():
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(label), begin=addr, end=addr)

    def reset_state(self) -> None:
        self.state = {
            "bar0": {SEC2_BASE + 0x04: 0x246, SEC2_BASE + 0x108: HWCFG_VALUE, SEC2_EXT + 0x24: 0x05},
            "events": [], "calls": [], "logs": [], "asserts": [], "flcn_3a5_seen": [],
            "loader_rc": 0, "inst_rc": 0, "vaspace_rc": 0, "vaspace_null": False,
            "pin_rc": 0, "pdb_rc": 0, "mem358_rc": 0, "map96_rc": 0,
            "create_rc": 0, "map0_rc": 0, "map1_rc": 0, "dmem_rc": 0, "finish_rc": 0,
            "unmapped_promote": False, "mapped_call": 0,
            "va0": 0x100000000, "va1": 0x200000000, "imemc_base": 0,
        }
        self.cpu.mem_write(DATA, bytes(DATA_MAP_SIZE))
        for off, val in (
            (SYS_PTR, SYS_HOLDER), (SYS_HOLDER + 0x230, SYS_OBJ), (GPU + 0x1EA0, MC),
            (GPU + 0x1ED0, MEM_MGR), (GPU + 0x1F78, DMA_MGR), (GPU + 0x1F90, GMMU),
            (GPU + 0x1FB0, DMA_MGR), (FALCON + 0x618, HOLDER), (HOLDER + 8, INST_BLK),
            (SPACE, SPACE_VT), (SPACE + 0x50, 0xCAFEBABE00000000),
            (MC + 0x198, self.entry_of["_nv043581rm"]), (MC + 0x1A8, self.entry_of["_nv043589rm"]),
            (DESC + 0x40, 0x1200),
        ):
            self.q(off, val)
        for off, val in (
            (GPU + 0xC9C, 5), (FALCON + 0x548, SEC2_BASE), (FALCON + 0x550, SEC2_EXT),
            (HDR + 0x00, 0x10), (HDR + 0x0C, 0x200), (DESC + 0x20, 1),
        ):
            self.d(off, val)
        for off, val in ((FALCON + 0x581, 1), (FALCON + 0x3A7, 1), (FALCON + 0x3AA, 1), (FALCON + 0x5EC, 0x2A)):
            self.b(off, val)
        for base, slots in (
            (FALCON, (
                (0x98, "FLCN_98"), (0xA8, "FLCN_A8"), (0x1C8, "FLCN_1C8"), (0x1E0, "FLCN_1E0"),
                (0x250, "FLCN_250"), (0x258, "FLCN_258"), (0x260, "FLCN_260"), (0x268, "FLCN_268"),
                (0x270, "FLCN_270"), (0x2E8, "FLCN_2E8"),
            )),
            (SPACE_VT, ((0xE0, "SPACE_E0"),)), (MEM_MGR, ((0x358, "MEM_358"),)),
        ):
            for off, label in slots:
                self.q(base + off, STUBS[label])
        self.cpu.mem_write(CODE, b"".join(struct.pack("<I", 0xA0000000 + i) for i in range(128)))

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])

    def _read_bar0(self, offset: int) -> int:
        off = offset & 0xFFFFFFFF
        val = self.state["bar0"].get(off, 0) & 0xFFFFFFFF
        self.state["events"].append(("r", off, val))
        return val

    def _write_bar0(self, offset: int, val: int) -> None:
        off, val = offset & 0xFFFFFFFF, val & 0xFFFFFFFF
        self.state["events"].append(("w", off, val))
        self.state["bar0"][off] = val

    def _make_hook(self, name: str):
        def run(emu, _address, _size, _unused) -> None:
            args = [emu.reg_read(r) for r in self.arg_regs]
            rsp, st, ret = emu.reg_read(self._rsp), self.state, 0
            if name == "_nv053907rm": ret = self._read_bar0(args[3])
            elif name == "_nv053912rm": self._write_bar0(args[3], args[4])
            elif name == "_nv049598rm": st["events"].append(("d", args[0] & 0xFFFFFFFF, 0))
            elif name == "_nv047869rm": st["logs"].append((args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF))
            elif name in ("_nv046745rm", "_nv046747rm"):
                st["asserts"].append((name, args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF if name == "_nv046747rm" else 0))
            elif name == "_nv028467rm":
                st["flcn_3a5_seen"].append(self.rb(FALCON + 0x3A5))
                st["calls"].append(("reset", args[2] & 0xFFFFFFFF))
            elif name == "_nv060601rm":
                s_args = struct.unpack("<QQQQQ", emu.mem_read(rsp + 8, 40))
                st["calls"].append(("vaspace", args[1], args[3], args[4], args[5], s_args[3], s_args[4]))
                ret = st["vaspace_rc"]
                if ret == 0 and not st["vaspace_null"]: self.q(s_args[4], SPACE)
            elif name == "_nv040832rm":
                st["calls"].append(("pdb", args[0], args[1], args[2], args[3] & 0xFFFFFFFF))
                ret = st["pdb_rc"]
            elif name == "_nv026096rm":
                s_args = struct.unpack("<QQQ", emu.mem_read(rsp + 8, 24))
                st["calls"].append(("map96", args[1], args[2], args[3], args[5] & 0xFFFFFFFF, *s_args))
                ret = st["map96_rc"]
                if ret == 0: self.q(args[4], st["va0"])
            elif name == "FLCN_98": st["calls"].append(("inst",)); ret = st["inst_rc"]
            elif name == "SPACE_E0": st["calls"].append(("pin", args[0], args[1])); ret = st["pin_rc"]
            elif name == "MEM_358": st["calls"].append(("mem358", args[2], args[3], args[4] & 0xFFFFFFFF)); ret = st["mem358_rc"]
            elif name == "FLCN_250":
                st["calls"].append(("loader",)); ret = st["loader_rc"]
                if ret == 0: self.q(args[2], HDR); self.q(args[3], CODE)
            elif name == "FLCN_258":
                st["calls"].append(("unmapped_cb", args[2] & 0xFF, args[3] & 0xFFFFFFFF, args[4] & 0xFFFFFFFF))
                if st["unmapped_promote"]: self.b(FALCON + 0x628, 1)
            elif name == "FLCN_260":
                st["calls"].append(("create_space",)); ret = st["create_rc"]
                if ret == 0: self.q(FALCON + 0x648, SPACE)
            elif name == "FLCN_270":
                idx = st["mapped_call"]; st["mapped_call"] += 1
                check(idx < 2, f"unexpected map_image call #{idx}")
                st["calls"].append(("map_image", args[2], args[3], args[4]))
                ret = st["map0_rc"] if idx == 0 else st["map1_rc"]
                if ret == 0: self.q(args[4], st["va0"] if idx == 0 else st["va1"])
            elif name == "FLCN_A8": st["calls"].append(("bind", args[2] & 0xFFFFFFFF))
            elif name == "FLCN_1E0":
                s_zero = struct.unpack("<Q", emu.mem_read(rsp + 8, 8))[0]
                st["calls"].append(("dmem", args[2] & 0xFFFFFFFF, args[3], args[4] & 0xFFFFFFFF, args[5] & 0xFFFFFFFF, s_zero))
                ret = st["dmem_rc"]
            elif name == "FLCN_2E8": ret = st["imemc_base"]
            elif name == "FLCN_1C8": st["calls"].append(("start",))
            elif name == "FLCN_268": st["calls"].append(("finish", args[2], args[3])); ret = st["finish_rc"]
            self._leave(emu, ret)
        return run

    def b(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, bytes([val & 0xFF]))
    def d(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))
    def q(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))
    def rb(self, addr: int) -> int: return self.cpu.mem_read(addr, 1)[0]
    def rq(self, addr: int) -> int: return struct.unpack("<Q", self.cpu.mem_read(addr, 8))[0]

    def call(self, name: str, *args: int, stack_args: tuple[int, ...] = ()) -> int:
        sp = STACK + 0xEFF8
        self.cpu.mem_write(sp, struct.pack("<Q", STOP))
        for i, val in enumerate(stack_args):
            self.cpu.mem_write(sp + 8 * (i + 1), struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))
        self.cpu.reg_write(self._rsp, sp)
        self.cpu.reg_write(self._rbp, STACK + 0x8000)
        for i, reg in enumerate(self.arg_regs):
            self.cpu.reg_write(reg, (args[i] & 0xFFFFFFFFFFFFFFFF) if i < len(args) else 0)
        self.cpu.emu_start(self.entry_of[name], STOP, count=200_000)
        rip = self.cpu.reg_read(self._rip)
        check(rip == STOP, f"call {name} did not reach STOP (rip={rip:#x})")
        return self.cpu.reg_read(self._rax) & 0xFFFFFFFF


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def ok(label: str, cond: bool, detail: str = "") -> None:
        nonlocal passed
        check(cond, f"FAIL [{label}]: {detail}")
        passed += 1

    # 1. _nv043589rm (GP106 OBJMC+0x1a8; [A] no PRI/bus-loss check)
    for reg80, exp in ((0x70, 1), (0xFFFF_FF70, 1), (0x00, 0), (0x30, 0), (0x60, 0), (ERR_PRI_FAULT_70, 1), (ERR_BUS_LOSS, 1), (ERR_PRI_ZERO, 0)):
        h.reset_state(); h.state["bar0"][0x80] = reg80
        rc = h.call("_nv043589rm", GPU, MC) & 0xFF
        ok(f"mc1a8_{reg80:#x}", rc == exp and h.state["events"] == [("r", 0x80, reg80)], f"rc={rc}")

    # 2. _nv043581rm (OBJMC+0x198; [A] raw 0x20c readback, diag iff bit 29 clear)
    for reg80, reg20c, exp_diag, exp_ev in (
        (0x70, 0x2000_0000, False, [("r", 0x80, 0x70), ("r", 0x20C, 0x2000_0000), ("w", 0x20C, 0x2000_000C), ("d", 2, 0)]),
        (0x70, ERR_PRI_FAULT_40, False, [("r", 0x80, 0x70), ("r", 0x20C, ERR_PRI_FAULT_40), ("w", 0x20C, 0xBADF504C), ("d", 2, 0)]),
        (0x00, 0x2000_0000, False, [("r", 0x80, 0x00), ("r", 0x20C, 0x2000_0000)]),
        (0x00, 0xFFFF_FFFF, False, [("r", 0x80, 0x00), ("r", 0x20C, 0xFFFF_FFFF)]),
        (0x00, 0xDEAD_BEEF, True, [("r", 0x80, 0x00), ("r", 0x20C, 0xDEAD_BEEF)]),
        (0x00, 0x0000_0000, True, [("r", 0x80, 0x00), ("r", 0x20C, 0x0000_0000)]),
    ):
        h.reset_state()
        h.state["bar0"].update({0x80: reg80, 0x20C: reg20c})
        h.call("_nv043581rm", GPU, MC)
        ok(f"mc198_{reg80:#x}_{reg20c:#x}", h.state["events"] == exp_ev, str(h.state["events"]))
        diag = (0xE3598F4, 0x20A0000, 0) in h.state["logs"] and ("_nv046745rm", 0x20A, 0) in h.state["asserts"]
        ok(f"mc198_diag_{reg80:#x}_{reg20c:#x}", diag if exp_diag else (not h.state["logs"] and not h.state["asserts"]))
    h.reset_state()
    h.state["bar0"].update({0x80: 0x00, 0x20C: 0x00})
    h.b(GPU + 0x997, 1)
    h.call("_nv043581rm", GPU, MC)
    ok("mc198_vf_skips_20c", h.state["events"] == [("r", 0x80, 0x00)] and not h.state["logs"] and not h.state["asserts"])

    # 3. _nv028420rm (create_space: instance -> VASpace 0x90f1 -> root pin -> PDB)
    h.reset_state()
    ok(
        "create_space_ok",
        h.call("_nv028420rm", GPU, FALCON) == STATUS_OK and h.rq(FALCON + 0x648) == SPACE
        and h.state["calls"] == [
            ("inst",), ("vaspace", 0x90F1, 1 << 5, 0x1000, 0x20000FFF, 0x4000000, FALCON + 0x648),
            ("pin", SPACE, GPU), ("pdb", GMMU, INST_BLK, SPACE, 0xFFFFFFFF),
        ],
    )
    for label, setup, exp_rc, exp_len, exp_space in (
        ("inst_fail", {"inst_rc": 0x51}, 0x51, 1, 0), ("vaspace_fail", {"vaspace_rc": 0x52}, 0x52, 2, 0),
        ("null_ok", {"vaspace_null": True}, STATUS_OK, 2, 0), ("pin_fail", {"pin_rc": 0x53}, 0x53, 3, SPACE),
        ("pdb_fail", {"pdb_rc": 0x54}, 0x54, 4, SPACE),
    ):
        h.reset_state(); h.state.update(setup)
        if label == "vaspace_fail": h.q(FALCON + 0x648, 0x1234)
        ok(f"create_space_{label}", h.call("_nv028420rm", GPU, FALCON) == exp_rc and len(h.state["calls"]) == exp_len and h.rq(FALCON + 0x648) == exp_space)

    # 4. _nv028379rm (map_image: cache flag, mem_mgr+0x358, _nv026096rm)
    for label, attr, exp_flag in (("uncached", 0, 0x10), ("cached", 1, 0x00)):
        h.reset_state(); h.q(FALCON + 0x648, SPACE); h.d(IMG_0 + 0x7C, attr); h.q(OUT_VA, 0xDEADBEEF)
        ok(
            f"map_image_{label}",
            h.call("_nv028379rm", GPU, FALCON, 0, IMG_0, OUT_VA) == STATUS_OK and h.rq(OUT_VA) == h.state["va0"]
            and h.state["calls"] == [("mem358", IMG_0, 0xCAFEBABE00000000, 1), ("map96", DMA_MGR, SPACE, IMG_0, exp_flag, 0, 0, 0xFFFFFFFFFFFFFFFF)],
        )
    h.reset_state(); h.q(OUT_VA, 0xDEADBEEF)
    ok("map_image_null_space", h.call("_nv028379rm", GPU, FALCON, 0, IMG_0, OUT_VA) == STATUS_INVALID_ARGUMENT and not h.state["calls"] and h.rq(OUT_VA) == 0xDEADBEEF)
    h.reset_state(); h.q(FALCON + 0x648, SPACE); h.q(OUT_VA, 0xDEADBEEF); h.state["mem358_rc"] = 0x77
    ok("map_image_mem358_to_1f", h.call("_nv028379rm", GPU, FALCON, 0, IMG_0, OUT_VA) == STATUS_INVALID_ARGUMENT and h.state["calls"] == [("mem358", IMG_0, 0xCAFEBABE00000000, 1)] and h.rq(OUT_VA) == 0xDEADBEEF)
    h.reset_state(); h.q(FALCON + 0x648, SPACE); h.q(OUT_VA, 0xDEADBEEF); h.state["map96_rc"] = 0x44
    ok("map_image_map96_passthrough", h.call("_nv028379rm", GPU, FALCON, 0, IMG_0, OUT_VA) == 0x44 and h.rq(OUT_VA) == 0)

    # 5. Direct small helpers: _nv028672rm, _nv028674rm, _nv028445rm, _nv028746rm, _nv028523rm
    h.reset_state(); h.state["bar0"][SEC2_BASE + 0x40] = 0x13579BDF
    ok("flcn_rd_ok", h.call("_nv028672rm", GPU, FALCON, 0x40) == 0x13579BDF and not h.state["asserts"])
    h.reset_state(); h.b(FALCON + 0x581, 0); h.call("_nv028674rm", GPU, FALCON, 0x40, 0xFE)
    ok("flcn_wr_uninit_asserts", ("_nv046745rm", 0x357, 0) in h.state["asserts"] and h.state["bar0"][SEC2_BASE + 0x40] == 0xFE)
    h.reset_state(); h.call("_nv028445rm", GPU, FALCON)
    ok("flcn_28445", h.state["events"] == [("r", SEC2_EXT + 0x24, 0x05), ("w", SEC2_EXT + 0x24, 0x85), ("w", SEC2_BASE + 0x10C, 0)])
    h.reset_state(); h.call("_nv028746rm", GPU, FALCON, 0)
    ok("flcn_28746_disable", h.state["events"] == [("d", 1, 0), ("w", SEC2_BASE + 0x14, 0xFFFFFFFF)])
    h.reset_state(); h.d(FALCON + 0x564, 0x1111); h.d(FALCON + 0x568, 0x2222); h.call("_nv028746rm", GPU, FALCON, 1)
    ok("flcn_28746_enable", h.state["events"] == [("d", 1, 0), ("w", SEC2_BASE + 0x10, 0x1111), ("w", SEC2_BASE + 0x1C, 0x2222)])
    h.reset_state()
    h.state["imemc_base"] = 0x1000_0004
    h.call("_nv028523rm", GPU, FALCON, 0x100, CODE, 0x108, 1, stack_args=(0x1000, 0))
    writes = [(a, v) for k, a, v in h.state["events"] if k == "w"]
    ok(
        "imem_load_secure_tags",
        writes[0] == (SEC2_BASE + 0x180, 0x1100_0004)
        and writes[1] == (SEC2_BASE + 0x188, 0x10) and writes[2] == (SEC2_BASE + 0x184, 0xA0000000)
        and writes[66] == (SEC2_BASE + 0x188, 0x11) and writes[67] == (SEC2_BASE + 0x184, 0xA0000040)
        and len([1 for a, _ in writes if a == SEC2_BASE + 0x184]) == 66,
    )
    for bad_label, off, sz, exp_line in (("zero_sz", 0x100, 0, 0x2FA0000), ("unaligned", 0x102, 4, 0x3021000)):
        h.reset_state()
        h.call("_nv028523rm", GPU, FALCON, off, CODE, sz, 0, stack_args=(0x1000, 0))
        ok(f"imem_load_{bad_label}", not h.state["events"] and any(l[1] == exp_line for l in h.state["logs"]))

    # 6. _nv028470rm early exits (mc==0, 582!=0, loader err, misaligned hdr+0x0c)
    for label, mutate, exp_rc, exp_calls in (
        ("null_mc", lambda: h.q(GPU + 0x1EA0, 0), STATUS_MISSING_MC, []),
        ("582_busy", lambda: h.b(FALCON + 0x582, 1), STATUS_IN_USE, []),
        ("loader_fail", lambda: h.state.update(loader_rc=0x57), 0x57, [("loader",)]),
        ("hdr_unaligned", lambda: h.d(HDR + 0x0C, 0x201), STATUS_INVALID_STATE, [("loader",)]),
    ):
        h.reset_state()
        mutate()
        ok(
            f"run_{label}",
            h.call("_nv028470rm", GPU, FALCON, DESC, 1, 2, 1, stack_args=(1, 1, IMG_0, 0)) == exp_rc
            and not h.state["events"] and h.state["calls"] == exp_calls,
        )

    # 7. _nv028470rm mapped single-image happy path
    h.reset_state()
    h.state["bar0"].update({0x80: 0x70, 0x20C: 0x2000_0000})
    rc = h.call("_nv028470rm", GPU, FALCON, DESC, 1, 2, 1, stack_args=(1, 1, IMG_0, 0))
    ok(
        "run_mapped_single_ok",
        rc == STATUS_OK
        and h.state["calls"] == [
            ("loader",), ("reset", 1), ("reset", 0), ("reset", 1), ("create_space",),
            ("map_image", DMA_MGR, IMG_0, FALCON + 0x630), ("bind", 1),
            ("dmem", 0, DESC, 0x54, 0, 0), ("start",), ("finish", IMG_0, 0),
        ]
        and h.state["flcn_3a5_seen"] == [1, 1, 1] and h.rb(FALCON + 0x3A5) == 0
        and h.rb(FALCON + 0x3A7) == 1 and h.rb(FALCON + 0x3AA) == 1 and h.rb(FALCON + 0x3B1) == 1
        and h.state["bar0"][SEC2_BASE + 0x04] == 0x246 and h.state["bar0"][SEC2_BASE + 0x40] == 0xFE
        and h.state["bar0"][SEC2_BASE + 0x104] == 0x1000
        and h.rq(DESC + 0x24) == 0x100000000 and h.rq(DESC + 0x40) == 0x100001200,
        f"rc={rc} calls={h.state['calls']}",
    )
    ok(
        "run_mapped_imem_and_mc",
        ("w", SEC2_BASE + 0x180, 0x0100_0000) in h.state["events"]
        and ("w", SEC2_BASE + 0x188, 0x10) in h.state["events"]
        and h.state["events"][:4] == [("r", 0x80, 0x70), ("r", 0x20C, 0x2000_0000), ("w", 0x20C, 0x2000_000C), ("d", 2, 0)],
    )

    # 8. _nv028470rm mapped dual-image path
    h.reset_state()
    h.state["bar0"].update({0x80: 0x00, 0x20C: 0x2000_0000})
    rc = h.call("_nv028470rm", GPU, FALCON, DESC, 1, 2, 1, stack_args=(1, 1, IMG_0, IMG_1))
    ok(
        "run_mapped_dual_ok",
        rc == STATUS_OK and h.rq(DESC + 0x24) == 0x100000000 and h.rq(DESC + 0x40) == 0x200000000
        and h.rb(FALCON + 0x628) == 1 and h.rb(FALCON + 0x638) == 1
        and ("map_image", DMA_MGR, IMG_0, FALCON + 0x630) in h.state["calls"]
        and ("map_image", DMA_MGR, IMG_1, FALCON + 0x640) in h.state["calls"]
        and ("finish", IMG_0, IMG_1) in h.state["calls"],
    )

    # 9. _nv028470rm error & void-continue semantics ([A]; dmem err differs from Rust Err(Loader))
    for label, setup, exp_rc in (
        ("create_fail", {"create_rc": STATUS_ERR_51}, STATUS_ERR_51),
        ("map0_fail", {"map0_rc": STATUS_INVALID_ARGUMENT}, STATUS_INVALID_ARGUMENT),
        ("map1_fail", {"map1_rc": 0x22}, 0x22),
    ):
        h.reset_state()
        h.state.update(setup)
        rc = h.call("_nv028470rm", GPU, FALCON, DESC, 1, 2, 1, stack_args=(1, 1, IMG_0, IMG_1 if label == "map1_fail" else 0))
        ok(
            f"run_{label}_leaves_irq_0",
            rc == exp_rc and h.state["bar0"][SEC2_BASE + 0x04] == 0
            and h.rb(FALCON + 0x3A5) == 0 and h.rb(FALCON + 0x3B1) == 0
            and not any(c[0] in ("bind", "dmem", "start", "finish") for c in h.state["calls"]),
        )

    h.reset_state()
    h.state["dmem_rc"] = 0x33
    ok(
        "run_dmem_err_continues",
        h.call("_nv028470rm", GPU, FALCON, DESC, 1, 2, 1, stack_args=(1, 1, IMG_0, 0)) == STATUS_OK
        and any(l[1] == 0x5340000 for l in h.state["logs"])
        and ("start",) in h.state["calls"] and h.state["bar0"][SEC2_BASE + 0x04] == 0x246,
    )
    h.reset_state()
    h.state["finish_rc"] = STATUS_TIMEOUT
    ok(
        "run_finish_timeout_restores_irq",
        h.call("_nv028470rm", GPU, FALCON, DESC, 1, 2, 1, stack_args=(1, 1, IMG_0, 0)) == STATUS_TIMEOUT
        and any(l[1] == 0x5580000 for l in h.state["logs"])
        and h.state["bar0"][SEC2_BASE + 0x04] == 0x246 and h.rb(FALCON + 0x3A7) == 1 and h.rb(FALCON + 0x3AA) == 1,
    )
    h.reset_state()
    h.d(DESC + 0x20, 9)
    ok(
        "run_desc_mismatch_gt7_continues",
        h.call("_nv028470rm", GPU, FALCON, DESC, 1, 2, 1, stack_args=(1, 1, IMG_0, 0)) == STATUS_OK
        and ("_nv046745rm", 0x48F, 0) in h.state["asserts"]
        and ("_nv046745rm", 0x495, 0) in h.state["asserts"] and ("bind", 9) in h.state["calls"],
    )
    h.reset_state()
    ok(
        "run_mapped_async_null_img_asserts",
        h.call("_nv028470rm", GPU, FALCON, DESC, 1, 2, 1, stack_args=(1, 0, 0, 0)) == STATUS_OK
        and ("_nv046745rm", 0x49A, 0) in h.state["asserts"]
        and ("_nv046745rm", 0x49B, 0) in h.state["asserts"] and not any(c[0] == "finish" for c in h.state["calls"]),
    )

    # 10. _nv028470rm unmapped path (plain and promoted via flcn+0x258)
    h.reset_state()
    ok(
        "run_unmapped_path",
        h.call("_nv028470rm", GPU, FALCON, DESC, 1, 0xAA, 0xBB, stack_args=(0, 1, 0, 0)) == STATUS_OK
        and ("unmapped_cb", 1, 0xAA, 0xBB) in h.state["calls"]
        and not any(c[0] in ("create_space", "map_image", "bind") for c in h.state["calls"])
        and ("w", SEC2_EXT + 0x24, 0x85) in h.state["events"] and ("w", SEC2_BASE + 0x10C, 0) in h.state["events"]
        and h.state["bar0"][SEC2_BASE + 0x04] == 0x246,
        f"calls={h.state['calls']}",
    )
    h.reset_state()
    h.state["unmapped_promote"] = True
    ok(
        "run_unmapped_promoted_to_mapped",
        h.call("_nv028470rm", GPU, FALCON, DESC, 1, 0xCC, 0xDD, stack_args=(0, 1, IMG_0, 0)) == STATUS_OK
        and ("unmapped_cb", 1, 0xCC, 0xDD) in h.state["calls"] and ("create_space",) in h.state["calls"]
        and ("map_image", DMA_MGR, IMG_0, FALCON + 0x630) in h.state["calls"] and ("bind", 1) in h.state["calls"],
        f"calls={h.state['calls']}",
    )
    return passed


def main() -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "GP106 SEC2 run Unicorn oracle").splitlines()[0])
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
    print(f"OK: {passed} GP106 SEC2 run Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
