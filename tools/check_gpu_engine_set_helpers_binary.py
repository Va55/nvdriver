#!/usr/bin/env python3
"""Unicorn binary oracle for 6 `engine_set.rs` stock helpers (580.178.04).

SCOPE: Executes stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code in
Unicorn against Python expectations (with stubbed indirect/RM callbacks and
mapped read-only `.rodata` slices). It does NOT compile or execute Rust code.

Pinned stock functions executed directly in Unicorn:
  - `_nv026848rm` (`0xa5bee0`, 7 B): default `PreInitLocked` returning `0`.
  - `_nv030452rm` (`0x5f2490`, 18 B): GV100 children-present table getter
    returning count `0x4b` (75) and `.rodata+0x4c63760` (93 total instances).
  - `_nv030646rm` (`0x5d26b0`, 397 B): engine-order list iterator (forward for
    init/load flags `1`/`2`, reversed for unload/destroy flags `4`/`8`).
  - `_nv030195rm` (`0x5f11a0`, 552 B): GV100 `GPU+0x128` `isEnginePresent`
    (`_nv027721rm` lookup, `0xd334df`/`0xf3d72200` BAR0 `0x1078` gates,
    `0x55952e00`/`0xd1755e00` `[gpu+0x1e78]+0x150`, `0xb0236500` `[obj+0x1a0]`,
    `TOMBSTONE` `0xb33b1500` returning `1`, and `_nv030908rm` fallback).
  - `_nv030241rm` (`0x5d3520`, 3,206 B): `gpuCreateChildObjects` early (`sil==1`,
    10 calls) and late (`sil==0`, 177 runtime calls across 86 unique classes
    including 11 multi-instance classes and tail call `0x78baa3`) passes.
  - `_nv031028rm` (`0x5da6e0`, 4,534 B): `gpuPostConstruct` engine-list build
    (4-pass count/alloc/fill via `_nv030452rm` and `_nv030646rm`, unequal-count
    `0x40` and OOM `0x51` rollback paths, and early/late `_nv030241rm` calls).

No hardware, sysfs, or privileged interfaces are touched.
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

R_X86_64_PC32, R_X86_64_PLT32, R_X86_64_32S = 2, 4, 11
STATUS_OK, STATUS_ERR_INVALID_STATE, STATUS_ERR_NO_MEMORY, STATUS_ERR_GENERIC = 0x0, 0x40, 0x51, 0xFFFF

TOMBSTONE = 0xB33B1500
DESC_FUSE, DESC_D1755E, DESC_B02365, DESC_F3D722 = 0x55952E00, 0xD1755E00, 0xB0236500, 0xF3D72200
DESC_D334DF_INST0, DESC_D334DF_INST1, DESC_OTHER = 0xD334DF00, 0xD334DF01, 0x12345600
LOG_MOD_PRESENT, LOG_MOD_POSTCON = 0x0E1A5F3A, 0x0E813ABB

GV100_TABLE_RODATA_OFF, GV100_TABLE_COUNT, GV100_TOTAL_INSTANCES = 0x4C63760, 0x4B, 93
RODATA_STRINGS = (0x4C5E6E2, 0x4C5E7B1, 0x4C5E7C8)

# TEXT/RODATA/BSS stay within signed 32-bit range for R_X86_64_32S.
TEXT, RODATA, BSS, BSS_SIZE = 0x10000000, 0x20000000, 0x28000000, 0x1000
DATA, DATA_SIZE, STACK, STACK_SIZE = 0x30000000, 0x20000, 0x40000000, 0x10000
STOP, INDIRECT, SLOT_STUBS, HEAP, HEAP_SIZE = 0x50000000, 0x50000100, 0x50000200, 0x51000000, 0x10000

GPU, R14_OBJ, R15_OBJ = DATA, DATA + 0x8000, DATA + 0x8400
SYS_OBJ, SYS_210, SYS_238 = DATA + 0x8800, DATA + 0x8C00, DATA + 0x9000
ORDER_TBL, CHILD_TBL = DATA + 0xA000, DATA + 0xB000
ITER_BUF, OUT_BUF, COUNT_BUF, POST_ARG, SCRATCH_232 = (
    DATA + 0xC000, DATA + 0xC100, DATA + 0xC200, DATA + 0xC300, DATA + 0xD000,
)

SLOT_ORDER_FN, SLOT_CHILD_FN, SLOT_R14_1A0, SLOT_R15_150 = (
    SLOT_STUBS + 0x00, SLOT_STUBS + 0x10, SLOT_STUBS + 0x20, SLOT_STUBS + 0x30,
)
SLOT_NOOP_OK, SLOT_GPU_2E8, SLOT_GPU_2F0 = SLOT_STUBS + 0x40, SLOT_STUBS + 0x50, SLOT_STUBS + 0x60

GPU_OFF_CHILDREN_PTR, GPU_OFF_CHILDREN_CNT = 0xD80, 0xD88
GPU_OFF_LIST_INIT, GPU_OFF_LIST_DESTROY = 0xDA0, 0xDA8
GPU_OFF_LIST_LOAD, GPU_OFF_LIST_UNLOAD, GPU_OFF_LIST_CNT = 0xDB0, 0xDB8, 0xDC0
GPU_OFF_BAR0_FLAG, GPU_OFF_R15 = 0x90E, 0x1E78

PINNED_SYMBOLS: dict[str, tuple[int, int]] = {
    "_nv026848rm": (0xA5BEE0, 7),
    "_nv030195rm": (0x5F11A0, 552),
    "_nv030241rm": (0x5D3520, 3206),
    "_nv030452rm": (0x5F2490, 18),
    "_nv030646rm": (0x5D26B0, 397),
    "_nv031028rm": (0x5DA6E0, 4534),
}
ROOTS = tuple(PINNED_SYMBOLS)

# Direct callees hooked inside the 6 roots. `_nv030646rm` and `_nv030241rm` stay
# unhooked so `_nv031028rm` executes them as real stock machine code.
HOOKED_CALLEES = (
    "_nv030244rm", "_nv030544rm", "_nv027721rm", "_nv030908rm", "_nv053907rm",
    "_nv047868rm", "_nv047869rm", "_nv046745rm", "_nv046747rm", "_nv046751rm",
    "_nv046752rm", "_nv046764rm", "_nv052687rm", "_nv052701rm", "_nv052695rm",
    "_nv052705rm", "_nv030557rm", "_nv058764rm", "_nv054338rm", "_nv031400rm",
    "_nv031424rm", "_nv031353rm", "_nv049786rm", "_nv049766rm", "_nv049768rm",
    "_nv049658rm", "_nv049726rm", "_nv019458rm", "_nv054239rm", "_nv036615rm",
    "_nv036619rm", "_nv060444rm", "_nv060468rm", "_nv013559rm", "_nv013556rm",
    "_nv013558rm", "_nv030233rm", "_nv031235rm", "_nv030823rm", "_nv030705rm",
    "_nv030172rm", "_nv031135rm", "_nv053897rm", "_nv030827rm", "_nv030181rm",
    "_nv059507rm", "_nv030313rm",
)


def require(cond: bool, msg: str) -> None:
    if not cond:
        raise RuntimeError(msg)


def _check_s32(val: int, label: str) -> None:
    require(-0x80000000 <= val <= 0x7FFFFFFF, f"relocation overflow for {label}: {val:#x}")


class CheckCounter:
    def __init__(self) -> None:
        self.passed = 0

    def check(self, cond: bool, msg: str) -> None:
        if not cond:
            raise RuntimeError(f"FAIL: {msg}")
        self.passed += 1


class OracleHarness:
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import (
            UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64,
            UC_PROT_EXEC, UC_PROT_READ, UC_PROT_WRITE, Uc,
        )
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
            for name in ROOTS + HOOKED_CALLEES + ("_nv029075rm",):
                require(counts.get(name, 0) == 1, f"symbol {name} count={counts.get(name, 0)}")
            for name, (exp_addr, exp_size) in PINNED_SYMBOLS.items():
                sym = self.by_name[name]
                require(
                    sym["st_value"] == exp_addr and sym["st_size"] == exp_size,
                    f"{name} mismatch: ({sym['st_value']:#x}, {sym['st_size']}) != ({exp_addr:#x}, {exp_size})",
                )
            text = bytearray(elf.get_section_by_name(".text").data())
            text_shndx = elf.get_section_index(".text")
            rodata_shndx = elf.get_section_index(".rodata")
            bss_shndx = elf.get_section_index(".bss")
            rodata_src = elf.get_section_by_name(".rodata").data()
            relocations = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in elf.get_section_by_name(".rela.text").iter_relocations()
            )

        nv029075_off = self.by_name["_nv029075rm"]["st_value"]
        require(0 <= nv029075_off and nv029075_off + 8 <= BSS_SIZE, "_nv029075rm out of BSS bounds")
        self.nv029075_addr = BSS + nv029075_off
        self.gv100_table_addr = RODATA + GV100_TABLE_RODATA_OFF
        self.gv100_table_bytes = bytes(
            rodata_src[GV100_TABLE_RODATA_OFF : GV100_TABLE_RODATA_OFF + GV100_TABLE_COUNT * 16]
        )

        rodata_slices: list[tuple[int, bytes]] = [(GV100_TABLE_RODATA_OFF, self.gv100_table_bytes)]
        for str_off in RODATA_STRINGS:
            nul = rodata_src.index(b"\x00", str_off)
            rodata_slices.append((str_off, bytes(rodata_src[str_off : nul + 1])))
        rodata_ranges = [(off, off + len(blob)) for off, blob in rodata_slices]
        allowed_text_targets = {self.by_name[n]["st_value"] for n in ROOTS + HOOKED_CALLEES}

        offsets = [r[0] for r in relocations]
        for name in ROOTS:
            sym = self.by_name[name]
            start, size = sym["st_value"], sym["st_size"]
            lo, hi = bisect.bisect_left(offsets, start), bisect.bisect_left(offsets, start + size)
            for off, kind, sym_idx, addend in relocations[lo:hi]:
                target = symbols[sym_idx]
                require(off + 4 <= start + size, f"reloc out of bounds in {name}: {off:#x}")
                if target.name == "__x86_indirect_thunk_rax":
                    require(kind in (R_X86_64_PC32, R_X86_64_PLT32), f"bad thunk reloc {kind} in {name}")
                    val = (INDIRECT + addend) - (TEXT + off)
                elif target["st_shndx"] == text_shndx:
                    if kind in (R_X86_64_PC32, R_X86_64_PLT32):
                        eff = target["st_value"] + addend + 4
                        val = (TEXT + target["st_value"] + addend) - (TEXT + off)
                    elif kind == R_X86_64_32S:
                        eff = target["st_value"] + addend
                        val = TEXT + eff
                    else:
                        raise RuntimeError(f"unsupported text reloc type {kind} in {name}")
                    require(eff in allowed_text_targets, f"unhooked text target {eff:#x} in {name}")
                elif target["st_shndx"] == rodata_shndx:
                    require(kind == R_X86_64_32S, f"unsupported rodata reloc type {kind} in {name}")
                    ro_eff = target["st_value"] + addend
                    require(
                        any(lo_r <= ro_eff < hi_r for lo_r, hi_r in rodata_ranges),
                        f"unmapped rodata target {ro_eff:#x} in {name}",
                    )
                    val = RODATA + ro_eff
                elif target["st_shndx"] == bss_shndx:
                    require(kind in (R_X86_64_PC32, R_X86_64_PLT32), f"bad bss reloc {kind} in {name}")
                    bss_eff = target["st_value"] + addend + 4
                    require(0 <= bss_eff < BSS_SIZE, f"bss target out of bounds {bss_eff:#x} in {name}")
                    val = (BSS + target["st_value"] + addend) - (TEXT + off)
                else:
                    raise RuntimeError(f"unsupported reloc section in {name}: {target['st_shndx']}")
                _check_s32(val, f"{name}@{off:#x}")
                struct.pack_into("<i", text, off, val)

        text_map_size = (len(text) + 0xFFF) & ~0xFFF
        require(TEXT + text_map_size <= RODATA, f"TEXT overlaps RODATA: {TEXT + text_map_size:#x}")
        self.uc = Uc(UC_ARCH_X86, UC_MODE_64)
        self.uc.mem_map(TEXT, text_map_size, UC_PROT_READ | UC_PROT_EXEC)
        self.uc.mem_write(TEXT, bytes(text))

        mapped_ro_pages: set[int] = set()
        for off, blob in rodata_slices:
            page_lo, page_hi = (RODATA + off) & ~0xFFF, (RODATA + off + len(blob) + 0xFFF) & ~0xFFF
            for page in range(page_lo, page_hi, 0x1000):
                if page not in mapped_ro_pages:
                    self.uc.mem_map(page, 0x1000, UC_PROT_READ)
                    mapped_ro_pages.add(page)
            self.uc.mem_write(RODATA + off, blob)

        rw, rx = UC_PROT_READ | UC_PROT_WRITE, UC_PROT_READ | UC_PROT_EXEC
        for base, size, perms in (
            (BSS, BSS_SIZE, rw), (DATA, DATA_SIZE, rw), (STACK, STACK_SIZE, rw),
            (STOP, 0x1000, rx), (HEAP, HEAP_SIZE, rw),
        ):
            self.uc.mem_map(base, size, perms)

        self.events: list[tuple] = []
        self.state: dict = {}
        self.heap_next = HEAP

        self.uc.hook_add(
            UC_HOOK_CODE,
            lambda emu, _a, _s, _u: emu.reg_write(self._rip, emu.reg_read(self._rax)),
            begin=INDIRECT, end=INDIRECT,
        )
        for stub_addr in (
            SLOT_ORDER_FN, SLOT_CHILD_FN, SLOT_R14_1A0, SLOT_R15_150,
            SLOT_NOOP_OK, SLOT_GPU_2E8, SLOT_GPU_2F0,
        ):
            self.uc.hook_add(UC_HOOK_CODE, self._make_slot_hook(stub_addr), begin=stub_addr, end=stub_addr)
        for name in HOOKED_CALLEES:
            entry = TEXT + self.by_name[name]["st_value"]
            self.uc.hook_add(UC_HOOK_CODE, self._make_callee_hook(name), begin=entry, end=entry)

    def _ret(self, emu, value: int) -> None:
        rsp = emu.reg_read(self._rsp)
        ret_addr = struct.unpack("<Q", emu.mem_read(rsp, 8))[0]
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, ret_addr)

    def _make_slot_hook(self, stub_addr: int):
        def hook(emu, _addr, _size, _user):
            args = [emu.reg_read(r) for r in self.arg_regs]
            ret = 0
            if stub_addr == SLOT_ORDER_FN:
                count = self.state.get("order_count", 0)
                emu.mem_write(args[1], struct.pack("<I", count))
                ret = ORDER_TBL
                self.events.append(("get_order", count))
            elif stub_addr == SLOT_CHILD_FN:
                if self.state.get("use_real_gv100_table"):
                    emu.reg_write(self._rip, self.sym_addr("_nv030452rm"))
                    return
                count = self.state.get("child_count", 0)
                emu.mem_write(args[1], struct.pack("<I", count))
                ret = CHILD_TBL
                self.events.append(("get_children", count))
            elif stub_addr == SLOT_R14_1A0:
                ret = self.state.get("r14_1a0_ret", 1)
                self.events.append(("r14_1a0", args[1], ret))
            elif stub_addr == SLOT_R15_150:
                st, val = self.state.get("r15_150_ret", (STATUS_OK, 1))
                emu.mem_write(args[2], struct.pack("<B", val & 0xFF))
                ret = st
                self.events.append(("r15_150", st, val & 0xFF))
            elif stub_addr in (SLOT_GPU_2E8, SLOT_GPU_2F0):
                emu.mem_write(args[1], struct.pack("<I", 0))
            self._ret(emu, ret)
        return hook

    def _make_callee_hook(self, name: str):
        def hook(emu, _addr, _size, _user):
            args = [emu.reg_read(r) for r in self.arg_regs]
            ret = 0
            if name == "_nv030244rm":
                cidx = self.state.get("create_count", 0) + 1
                self.state["create_count"] = cidx
                self.events.append(("create_child", args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF, (args[3] - GPU) & 0xFFFFFFFF))
                if self.state.get("fail_create_at") == cidx:
                    ret = self.state.get("fail_create_status", STATUS_ERR_GENERIC)
            elif name == "_nv030544rm":
                ret = self.state.get("r14_obj", R14_OBJ)
            elif name == "_nv027721rm":
                st, present = self.state.get("nv027721_ret", (STATUS_ERR_GENERIC, 0))
                emu.mem_write(args[3], struct.pack("<B", present & 0xFF))
                ret = st
                self.events.append(("nv027721", args[2] & 0xFFFFFFFF, st, present & 0xFF))
            elif name == "_nv030908rm":
                ret = self.state.get("nv030908_ret", 0)
                self.events.append(("nv030908", args[1] & 0xFFFFFFFF, ret))
            elif name == "_nv053907rm":
                reg = args[3] & 0xFFFFFFFF
                ret = self.state.get("bar0_regs", {}).get(reg, 0)
                self.events.append(("bar0_r", reg, ret))
            elif name == "_nv047868rm":
                self.events.append(("log68", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv047869rm":
                loc = args[1] & 0xFFFFFFFF
                self.events.append(("log69", args[0] & 0xFFFFFFFF, loc, (args[2] & 0xFFFFFFFF) if (loc & 0xFFFF) else 0))
            elif name == "_nv046745rm":
                self.events.append(("assert_tag", args[0] & 0xFFFFFFFF))
            elif name == "_nv046747rm":
                self.events.append(("status_tag", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv046751rm":
                self.events.append(("assert_51", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv052687rm":
                require(0 <= args[0] <= 0xFFFFFFFF, f"alloc size out of u32 range: {args[0]:#x}")
                nbytes = args[0]
                idx = self.state.get("alloc_idx", 0)
                self.state["alloc_idx"] = idx + 1
                if self.state.get("fail_alloc_idx") != idx:
                    aligned = max(0x10, (nbytes + 0xF) & ~0xF)
                    require(self.heap_next + aligned <= HEAP + HEAP_SIZE, "oracle heap exhausted")
                    ret = self.heap_next
                    self.heap_next += aligned
                self.events.append(("alloc", idx, nbytes, ret))
            elif name == "_nv052701rm":
                self.events.append(("free", args[0]))
            elif name == "_nv030557rm":
                emu.mem_write(args[1], struct.pack("<I", 0))
            elif name == "_nv054239rm":
                ret = SCRATCH_232
            elif name == "_nv049786rm":
                ret = STATUS_ERR_GENERIC
            self._ret(emu, ret)
        return hook

    def sym_addr(self, name: str) -> int:
        return TEXT + self.by_name[name]["st_value"]

    def reset(self) -> None:
        self.uc.mem_write(DATA, b"\x00" * DATA_SIZE)
        self.uc.mem_write(BSS, b"\x00" * BSS_SIZE)
        self.uc.mem_write(STACK, b"\x00" * STACK_SIZE)
        self.uc.mem_write(HEAP, b"\x00" * HEAP_SIZE)
        self.events.clear()
        self.state.clear()
        self.heap_next = HEAP

    def w8(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<B", val & 0xFF))

    def w32(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def w64(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))

    def r32(self, addr: int) -> int:
        return struct.unpack("<I", self.uc.mem_read(addr, 4))[0]

    def r64(self, addr: int) -> int:
        return struct.unpack("<Q", self.uc.mem_read(addr, 8))[0]

    def call(self, name: str, *args: int, max_insns: int = 500000) -> int:
        require(len(args) <= len(self.arg_regs), f"too many args for {name}: {len(args)}")
        for i, reg in enumerate(self.arg_regs):
            self.uc.reg_write(reg, args[i] if i < len(args) else 0)
        rsp = STACK + STACK_SIZE - 0x800
        self.uc.reg_write(self._rsp, rsp)
        self.uc.reg_write(self._rbp, STACK + 0x8000)
        self.uc.mem_write(rsp, struct.pack("<Q", STOP))
        self.uc.emu_start(self.sym_addr(name), STOP, count=max_insns)
        rip = self.uc.reg_read(self._rip)
        require(rip == STOP, f"{name} did not reach STOP (rip={rip:#x})")
        return self.uc.reg_read(self._rax) & 0xFFFFFFFFFFFFFFFF

    def write_order(self, entries: list[tuple[int, int]]) -> None:
        self.w64(GPU + 0x2D8, SLOT_ORDER_FN)
        self.state["order_count"] = len(entries)
        for i, (cid, flags) in enumerate(entries):
            self.w32(ORDER_TBL + i * 8, cid)
            self.w32(ORDER_TBL + i * 8 + 4, flags)

    def write_children(self, entries: list[tuple[int, int]]) -> None:
        self.w64(GPU + GPU_OFF_CHILDREN_PTR, CHILD_TBL)
        self.w32(GPU + GPU_OFF_CHILDREN_CNT, len(entries))
        self.state["child_count"] = len(entries)
        for i, (cid, cnt) in enumerate(entries):
            self.w32(CHILD_TBL + i * 16, cid)
            self.w32(CHILD_TBL + i * 16 + 4, cnt)
            self.w64(CHILD_TBL + i * 16 + 8, 0)

    def drain_iter(self, flags: int) -> list[int]:
        self.w32(ITER_BUF + 0x00, 0)
        self.w32(ITER_BUF + 0x04, 0)
        self.w32(ITER_BUF + 0x08, flags)
        self.w8(ITER_BUF + 0x0C, 0)
        out: list[int] = []
        while True:
            self.w32(OUT_BUF, 0xDEADBEEF)
            if not (self.call("_nv030646rm", GPU, ITER_BUF, OUT_BUF) & 0xFF):
                break
            desc = self.r32(OUT_BUF)
            require(desc != 0xDEADBEEF, "iterator returned 1 without writing OUT_BUF")
            out.append(desc)
            require(len(out) <= 256, "iterator did not terminate")
        return out

    def setup_post_construct(
        self, order: list[tuple[int, int]], children: list[tuple[int, int]] | None,
        *, fail_alloc_idx: int | None = None,
    ) -> None:
        self.reset()
        self.w64(self.nv029075_addr, SYS_OBJ)
        self.w64(SYS_OBJ + 0x210, SYS_210)
        self.w64(SYS_OBJ + 0x238, SYS_238)
        self.w8(SYS_238 + 0x49, 1)
        for off in (
            0x138, 0x168, 0x1E8, 0x270, 0x278, 0x2A8, 0x2D0, 0x398,
            0x3C8, 0x450, 0x480, 0x4D0, 0x550, 0x5E8, 0x798, 0x8F8,
        ):
            self.w64(GPU + off, SLOT_NOOP_OK)
        self.w64(GPU + 0x2D8, SLOT_ORDER_FN)
        self.w64(GPU + 0x2E0, SLOT_CHILD_FN)
        self.w64(GPU + 0x2E8, SLOT_GPU_2E8)
        self.w64(GPU + 0x2F0, SLOT_GPU_2F0)
        self.write_order(order)
        if children is None:
            self.state["use_real_gv100_table"] = True
        else:
            self.write_children(children)
        if fail_alloc_idx is not None:
            self.state["fail_alloc_idx"] = fail_alloc_idx


def check_default_and_gv100_table(h: OracleHarness, cc: CheckCounter) -> None:
    for args in ((0, 0, 0), (GPU, R14_OBJ, 0xDEADBEEF)):
        ret = h.call("_nv026848rm", *args) & 0xFFFFFFFF
        cc.check(ret == STATUS_OK, f"_nv026848rm{args} ret={ret:#x}")

    h.reset()
    h.w32(COUNT_BUF, 0xFFFFFFFF)
    ptr = h.call("_nv030452rm", GPU, COUNT_BUF)
    cnt = h.r32(COUNT_BUF)
    cc.check(cnt == GV100_TABLE_COUNT, f"_nv030452rm count={cnt}")
    cc.check(ptr == h.gv100_table_addr, f"_nv030452rm ptr={ptr:#x}")
    entries = [struct.unpack_from("<IIQ", h.gv100_table_bytes, i * 16) for i in range(cnt)]
    cc.check(all(pad == 0 for _, _, pad in entries), "_nv030452rm nonzero padding")
    cc.check(len({cid for cid, _, _ in entries}) == cnt, "_nv030452rm duplicate class_id")
    cc.check(sum(inst for _, inst, _ in entries) == GV100_TOTAL_INSTANCES, "_nv030452rm total instances")


def check_order_iterator(h: OracleHarness, cc: CheckCounter) -> None:
    order = [
        (0x111111, 0x0F), (0x222222, 0x03), (0x333333, 0x0C),
        (0x444444, 0x0F), (0x555555, 0x0F), (0x666666, 0x0F),
    ]
    children = [(0x111111, 2), (0x222222, 1), (0x333333, 1), (0x555555, 0), (0x666666, 3)]
    h.reset()
    h.write_order(order)
    h.write_children(children)

    fwd = [0x11111100, 0x11111101, 0x22222200, 0x66666600, 0x66666601, 0x66666602]
    rev = [0x66666602, 0x66666601, 0x66666600, 0x33333300, 0x11111101, 0x11111100]
    rev_all = [0x66666602, 0x66666601, 0x66666600, 0x11111101, 0x11111100]
    cc.check(h.drain_iter(1) == fwd, "iter init mismatch")
    cc.check(h.drain_iter(2) == fwd, "iter load mismatch")
    cc.check(h.drain_iter(4) == rev, "iter unload mismatch")
    cc.check(h.drain_iter(8) == rev, "iter destroy mismatch")
    cc.check(h.drain_iter(0x03) == fwd, "iter combined 0x3 mismatch")
    cc.check(h.drain_iter(0x05) == rev_all, "iter combined 0x5 reversed mismatch")
    cc.check(h.drain_iter(0x0F) == rev_all, "iter combined 0xf reversed mismatch")

    h.reset()
    h.write_order([])
    h.write_children(children)
    cc.check(h.drain_iter(1) == [] and h.drain_iter(4) == [], "empty order table")

    h.reset()
    h.write_order(order)
    h.write_children([])
    cc.check(h.drain_iter(1) == [] and h.drain_iter(8) == [], "empty children table")

    h.reset()
    h.write_order(order)
    h.write_children(children)
    for bad_idx in (0xFFFFFFFF, len(order)):
        h.w32(ITER_BUF + 0x00, bad_idx)
        h.w32(ITER_BUF + 0x04, 0)
        h.w32(ITER_BUF + 0x08, 1)
        h.w8(ITER_BUF + 0x0C, 1)
        h.w32(OUT_BUF, 0xDEADBEEF)
        cc.check((h.call("_nv030646rm", GPU, ITER_BUF, OUT_BUF) & 0xFF) == 0, f"bad_idx={bad_idx:#x}")


def check_is_engine_present(h: OracleHarness, cc: CheckCounter) -> None:
    def setup(
        *, r14: int = R14_OBJ, nv027721: tuple[int, int] = (STATUS_ERR_GENERIC, 0),
        bar0_flag: int = 0, bar0_1078: int = 0, r14_1a0: int = 1,
        r15_150: tuple[int, int] = (STATUS_OK, 1), nv030908: int = 0,
    ) -> None:
        h.reset()
        h.w8(GPU + GPU_OFF_BAR0_FLAG, bar0_flag)
        h.w64(GPU + GPU_OFF_R15, R15_OBJ)
        h.w64(R14_OBJ + 0x1A0, SLOT_R14_1A0)
        h.w64(R15_OBJ + 0x150, SLOT_R15_150)
        h.state.update(
            r14_obj=r14, nv027721_ret=nv027721, bar0_regs={0x1078: bar0_1078},
            r14_1a0_ret=r14_1a0, r15_150_ret=r15_150, nv030908_ret=nv030908,
        )

    def run_case(label: str, desc: int, exp_ret: int, exp_events: list[tuple] | None = None, **kw) -> None:
        setup(**kw)
        got = h.call("_nv030195rm", GPU, desc) & 0xFF
        cc.check(got == exp_ret, f"{label} ret={got} expected={exp_ret}")
        if exp_events is not None:
            cc.check(h.events == exp_events, f"{label} trace={h.events}")

    run_case("null r14", DESC_OTHER, 0, [("log69", LOG_MOD_PRESENT, 0x4400000, 0), ("assert_tag", 0x440)], r14=0)
    run_case("nv027721 ok=1", DESC_OTHER, 1, nv027721=(STATUS_OK, 1))
    run_case("nv027721 ok=0", DESC_OTHER, 0, nv027721=(STATUS_OK, 0))
    run_case(
        "d334df bit0=1", DESC_D334DF_INST0, 0,
        [("nv027721", DESC_D334DF_INST0, STATUS_OK, 1), ("bar0_r", 0x1078, 0x1), ("log68", LOG_MOD_PRESENT, 0x44B0000)],
        nv027721=(STATUS_OK, 1), bar0_flag=1, bar0_1078=0x1,
    )
    run_case("d334df bit0=0", DESC_D334DF_INST1, 1, nv027721=(STATUS_OK, 1), bar0_flag=1, bar0_1078=0x4)
    run_case("d334df flag=0", DESC_D334DF_INST0, 1, nv027721=(STATUS_OK, 1), bar0_flag=0, bar0_1078=0x1)
    # TOMBSTONE returns 1 in stock (differs from engine_set.rs Dispatcher guard).
    run_case(
        "tombstone", TOMBSTONE, 1,
        [("nv027721", TOMBSTONE, STATUS_ERR_GENERIC, 0), ("log69", LOG_MOD_PRESENT, 0x47E1000, TOMBSTONE)],
    )
    for desc in (DESC_FUSE, DESC_D1755E):
        run_case(f"{desc:#x} ok=1", desc, 1, r15_150=(STATUS_OK, 1))
        run_case(f"{desc:#x} ok=0", desc, 0, r15_150=(STATUS_OK, 0))
        run_case(
            f"{desc:#x} err->0", desc, 0,
            [("nv027721", desc, STATUS_ERR_GENERIC, 0), ("r15_150", STATUS_ERR_GENERIC, 1),
             ("log69", LOG_MOD_PRESENT, 0x4600000, 0), ("assert_tag", 0x460)],
            r15_150=(STATUS_ERR_GENERIC, 1),
        )
    run_case("b02365 ret=1", DESC_B02365, 1, r14_1a0=1)
    run_case("b02365 ret=0", DESC_B02365, 0, r14_1a0=0)
    run_case(
        "f3d722 bit2=1", DESC_F3D722, 0,
        [("nv027721", DESC_F3D722, STATUS_ERR_GENERIC, 0), ("bar0_r", 0x1078, 0x4), ("log68", LOG_MOD_PRESENT, 0x46A0000)],
        bar0_flag=1, bar0_1078=0x4,
    )
    run_case("f3d722 bit2=0", DESC_F3D722, 1, bar0_flag=1, bar0_1078=0x1)
    run_case("f3d722 flag=0", DESC_F3D722, 1, bar0_flag=0, bar0_1078=0x4)
    run_case(
        "default=1", DESC_OTHER, 1,
        [("nv027721", DESC_OTHER, STATUS_ERR_GENERIC, 0), ("nv030908", DESC_OTHER, 1)], nv030908=1,
    )
    run_case(
        "default=0", DESC_OTHER, 0,
        [("nv027721", DESC_OTHER, STATUS_ERR_GENERIC, 0), ("nv030908", DESC_OTHER, 0),
         ("log69", LOG_MOD_PRESENT, 0x48D1000, DESC_OTHER)], nv030908=0,
    )


def check_create_child_objects(h: OracleHarness, cc: CheckCounter) -> None:
    h.reset()
    cc.check((h.call("_nv030241rm", GPU, 1) & 0xFFFFFFFF) == STATUS_OK, "_nv030241rm(early=1) status")
    early = list(h.events)
    cc.check(len(early) == 10, f"early count={len(early)}")
    cc.check(early[0] == ("create_child", 0xD73CF9, 0, 0x1E70), f"early[0]={early[0]}")
    cc.check(early[-1] == ("create_child", 0x9798CC, 0, 0x23C0), f"early[-1]={early[-1]}")

    h.reset()
    cc.check((h.call("_nv030241rm", GPU, 0) & 0xFFFFFFFF) == STATUS_OK, "_nv030241rm(early=0) status")
    late = list(h.events)
    cc.check(len(late) == 177, f"late count={len(late)}")
    late_counts: dict[int, int] = {}
    for ev in late:
        late_counts[ev[1]] = late_counts.get(ev[1], 0) + 1
    cc.check(len(late_counts) == 86, f"late unique classes={len(late_counts)}")
    expected_multi = {
        0x5B3331: 12, 0xD334DF: 8, 0xEA3FA9: 8, 0x8F99E1: 8, 0x793CEB: 20,
        0x242ACA: 20, 0xE97B6C: 8, 0x2B3A54: 8, 0xDD7BAB: 2, 0x4F32FD: 4, 0x927969: 4,
    }
    cc.check({k: v for k, v in late_counts.items() if v > 1} == expected_multi, "multi-instance mismatch")
    cc.check(
        [ev for ev in late if ev[1] == 0xDD7BAB] == [("create_child", 0xDD7BAB, 0, 0x23D0), ("create_child", 0xDD7BAB, 1, 0x23D8)],
        "OBJOFA calls mismatch",
    )
    cc.check(
        [ev for ev in late if ev[1] == 0x927969] == [("create_child", 0x927969, i, 0x2410 + i * 8) for i in range(4)],
        "KernelGsplite calls mismatch",
    )
    cc.check(late[-1] == ("create_child", 0x78BAA3, 0, 0x2440), f"late[-1]={late[-1]}")
    cc.check(not ({ev[1] for ev in early} & {ev[1] for ev in late}), "early/late class overlap")
    cc.check(len({ev[1] for ev in early + late}) == 96, "total unique classes != 96")

    for is_early, fail_at in ((1, 3), (0, 5)):
        h.reset()
        h.state["fail_create_at"] = fail_at
        h.state["fail_create_status"] = 0x55
        st = h.call("_nv030241rm", GPU, is_early) & 0xFFFFFFFF
        cc.check(st == 0x55, f"early={is_early} fail_at={fail_at} status={st:#x}")
        cc.check(len(h.events) == fail_at, f"early={is_early} stopped at {len(h.events)}")


def check_post_construct(h: OracleHarness, cc: CheckCounter) -> None:
    gv100_entries = [struct.unpack_from("<II", h.gv100_table_bytes, i * 16) for i in range(GV100_TABLE_COUNT)]
    order_all = [(cid, 0x0F) for cid, _ in gv100_entries]
    inst_counts = dict(gv100_entries)
    expected_fwd = [(cid << 8) | inst for cid, _ in order_all for inst in range(inst_counts[cid])]
    expected_rev = list(reversed(expected_fwd))
    h.setup_post_construct(order_all, None)
    st = h.call("_nv031028rm", GPU, POST_ARG) & 0xFFFFFFFF
    cc.check(st == STATUS_OK, f"_nv031028rm happy status={st:#x}")
    cc.check(h.r32(GPU + GPU_OFF_CHILDREN_CNT) == GV100_TABLE_COUNT, "postcon child count")
    cc.check(h.r64(GPU + GPU_OFF_CHILDREN_PTR) == h.gv100_table_addr, "postcon child ptr")
    cc.check(h.r32(GPU + GPU_OFF_LIST_CNT) == GV100_TOTAL_INSTANCES, "postcon list count")

    init_l = [h.r32(h.r64(GPU + GPU_OFF_LIST_INIT) + i * 4) for i in range(GV100_TOTAL_INSTANCES)]
    load_l = [h.r32(h.r64(GPU + GPU_OFF_LIST_LOAD) + i * 4) for i in range(GV100_TOTAL_INSTANCES)]
    unload_l = [h.r32(h.r64(GPU + GPU_OFF_LIST_UNLOAD) + i * 4) for i in range(GV100_TOTAL_INSTANCES)]
    destroy_l = [h.r32(h.r64(GPU + GPU_OFF_LIST_DESTROY) + i * 4) for i in range(GV100_TOTAL_INSTANCES)]
    cc.check(init_l == expected_fwd, "init list mismatch")
    cc.check(load_l == expected_fwd, "load list mismatch")
    cc.check(unload_l == expected_rev, "unload list mismatch")
    cc.check(destroy_l == expected_rev, "destroy list mismatch")
    cc.check(init_l == load_l, "init/load list mismatch")
    cc.check(unload_l == destroy_l and unload_l == list(reversed(init_l)), "unload/destroy not reversed init")
    cc.check(len([ev for ev in h.events if ev[0] == "create_child"]) == 187, "postcon child count != 187")

    h.setup_post_construct([(0x111111, 0x0F), (0x222222, 0x01)], [(0x111111, 1), (0x222222, 1)])
    st = h.call("_nv031028rm", GPU, POST_ARG) & 0xFFFFFFFF
    cc.check(st == STATUS_ERR_INVALID_STATE, f"unequal lists status={st:#x}")
    cc.check(
        ("log69", LOG_MOD_POSTCON, 0x5C20000, 0) in h.events
        and ("log69", LOG_MOD_POSTCON, 0x5C40000, 0) in h.events
        and ("assert_tag", 0x5C4) in h.events,
        f"unequal lists events={h.events}",
    )
    cc.check(not [ev for ev in h.events if ev[0] == "alloc"], "unequal lists should not alloc")
    cc.check([ev for ev in h.events if ev[0] == "free"] == [("free", 0)] * 4, "unequal lists free(0) x4")
    for off in (GPU_OFF_LIST_INIT, GPU_OFF_LIST_DESTROY, GPU_OFF_LIST_LOAD, GPU_OFF_LIST_UNLOAD):
        cc.check(h.r64(GPU + off) == 0, f"unequal lists did not clear {off:#x}")

    h.setup_post_construct([(0x111111, 0x0F), (0x222222, 0x0F)], [(0x111111, 2), (0x222222, 1)], fail_alloc_idx=2)
    st = h.call("_nv031028rm", GPU, POST_ARG) & 0xFFFFFFFF
    cc.check(st == STATUS_ERR_NO_MEMORY, f"oom status={st:#x}")
    cc.check(h.r32(GPU + GPU_OFF_LIST_CNT) == 3, "oom list count != 3")
    cc.check(
        ("log69", LOG_MOD_POSTCON, 0x5D60000, 0) in h.events and ("assert_tag", 0x5D6) in h.events,
        f"oom events={h.events}",
    )
    allocs = [ev for ev in h.events if ev[0] == "alloc"]
    frees = [ev for ev in h.events if ev[0] == "free"]
    cc.check(len(allocs) == 3 and allocs[2][3] == 0, f"oom allocs={allocs}")
    live_ptrs = [ev[3] for ev in allocs if ev[3] != 0]
    freed_ptrs = [ev[1] for ev in frees if ev[1] != 0]
    cc.check(len(frees) == 4 and sorted(freed_ptrs) == sorted(live_ptrs), f"oom free mismatch: {frees} vs {allocs}")
    for off in (GPU_OFF_LIST_INIT, GPU_OFF_LIST_DESTROY, GPU_OFF_LIST_LOAD, GPU_OFF_LIST_UNLOAD):
        cc.check(h.r64(GPU + off) == 0, f"oom did not clear {off:#x}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, help="Path to stock 580.178.04 nv-kernel.o_binary.")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 if binary is absent.")
    args = parser.parse_args()

    binary = args.binary if args.binary is not None else resolve_580_binary()
    if not binary.exists():
        if args.skip_if_missing:
            print(f"SKIP: stock binary not found at {binary}")
            return 0
        print(f"ERROR: stock binary not found at {binary}", file=sys.stderr)
        return 1

    verify_580_binary(binary, REFERENCE_580_SHA256)
    h = OracleHarness(binary)
    cc = CheckCounter()
    check_default_and_gv100_table(h, cc)
    check_order_iterator(h, cc)
    check_is_engine_present(h, cc)
    check_create_child_objects(h, cc)
    check_post_construct(h, cc)
    print(f"PASS: {cc.passed} engine_set_helpers Unicorn binary oracle checks")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
