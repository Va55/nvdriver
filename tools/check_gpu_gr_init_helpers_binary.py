#!/usr/bin/env python3
"""Unicorn binary oracle for uncovered stock 580.178.04 helpers of `gr_init.rs`.

Executes stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for 12
uncovered symbols referenced by `src/nvidia/src/gpu/gr_init.rs`:
  Fuse & GraphicsManager geometry helpers:
  - `_nv033999rm`: fuse GPC count (`grmgr+0x2b0 -> rec+0x10`, gated on `rec+0x1c`).
  - `_nv034000rm`: TPCs per GPC (`grmgr+0x2b0 -> rec+0x14`, gated on `rec+0x1c`).
  - `_nv033986rm`: GraphicsManager+0x1c8 logical-to-physical GPC index via fuse mask.
  - `_nv018499rm`: OBJBUS GPC mask from fuse query `0xff000034`.
  - `_nv018518rm`: OBJBUS+0x2c8 TPC mask for a physical GPC (`0xc38 + 4 * phys`).
  GR geometry & SM-id helpers:
  - `_nv032936rm`: PPC unit TPC mask (`record+0x30 + 4 * unit`).
  - `_nv032998rm`: GPC record PPC count (`record+0x08`).
  - `_nv032999rm`: GPC record PPC TPC count (`record+0x20 + 4 * unit`).
  - `_nv033002rm`: GPC record TPC count (`record+0x00`).
  - `_nv033005rm`: GRinfo+0x560 total PPC count accessor.
  - `_nv032985rm`: GR+0xa90 TPC position among a GPC's PPC units.
  - `_nv033477rm`: SM-id removal score helper (`sm_score`).

Real stock callees executed unhooked: `_nv034023rm` and `_nv029329rm`.
Fixture-supplied (hooked): diagnostics (`_nv047869rm`, `_nv046745rm`,
`_nv046747rm`), register read `_nv053907rm` (0x22430 fallback), `GPU+0x420`,
`BUS+0x2c0`, `FUSE+0x100`, `FUSE+0x118`, and `GR+0xc78`. No hardware is touched.

[A] Static/emulated findings vs `src/nvidia/src/gpu/gr_init.rs`:
  1. `_nv033999rm` / `_nv034000rm` gate reads on `rec+0x1c` (`valid`), asserting
     `0xa60` / `0xa6d` and returning `0` when clear; `gr_init::Bus` omits it.
  2. `_nv018499rm` returns `0` without writing `*mask_out` when `gpu+0x1fb8`
     (`grmgr`) is NULL, leaves `*mask_out` untouched on non-zero `fuse+0x118`
     status, and calls `_nv033999rm` twice when non-zero (verified via entry
     code-hook counter); `gr_init::gpc_mask` models only non-NULL `grmgr`.
  3. `_nv018518rm` leaves local `gpc_mask` (`adjusted rbp+0x18 == INITIAL_RBP-0x08`)
     uninitialized before `bus+0x2c0`, ignores `fuse+0x100`'s return status, and
     tests `physical_gpc` with x86 `bt` (wraps mod 32 when `fuse_gpc_count > 32`).
  4. `_nv033986rm` checks `logical_gpc < _nv034023rm()` before `bus+0x2c0`,
     ignores `bus+0x2c0`'s return status, and returns `0x40` on zero mask (assert
     `0xbe`) or `0x1f` out of range without writing `*physical_out`.
  5. `_nv032936rm` / `_nv032998rm` / `_nv032999rm` / `_nv033002rm` / `_nv033005rm`
     check `grinfo+0x530 != 0` (asserts `0x21e6`, `0x21ab`, `0x2202`, `0x2252`,
     `0x2193`), returning `0` when clear; `_nv032936rm` / `_nv032999rm` bound
     `unit` by `grinfo+0x5e8` rather than `chip.ppcs_per_gpc`.
  6. `_nv032985rm` asserts `0x315` when `grinfo+0x530 == 0` but does NOT return
     early; it loops over `grinfo+0x5e8` units via `_nv032936rm`/`_nv032999rm`
     before failing with assert `0x332` and status `0x40`.
  7. `_nv033477rm` does NOT guard `_nv033005rm() == 0` (`grinfo+0x560`) and
     faults with `#DE` (vector 0, `div r8d` at `+0x28a`) when `largest != 0`;
     `gr_init::sm_score` returns `Err(GENERIC)` (`0xffff`). Stock re-queries
     `gpu+0x420(0x1c)` once per GPC (verified), keeps counts in a 16-dword
     stack array (`[rbp+0x50]`; static observation, boundary tested at 16),
     and matches `gr_init.rs:395-399` in rejecting duplicate `removed_unit`.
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

STATUS_OK, STATUS_INVALID_ARGUMENT, STATUS_INVALID_STATE = 0x00, 0x1F, 0x40
STATUS_NO_DATA, STATUS_GENERIC = 0x56, 0xFFFF
SENTINEL_U32, GUARD_U32, STACK_FILL = 0xDEADBEEF, 0xCAFEBABE, 0xA5
FUSE_GPC_MASK_ID, REG_PTOP_GPC_COUNT, RECORD_STRIDE = 0xFF000034, 0x22430, 0x1F0
MAX_RECORDS, MAX_MASKS = 24, 64

TEXT, RODATA, DATA, STACK, STOP, OTHER = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000,
)
GPU, BUS, FUSE, GRMGR, BUS_REC = DATA, DATA + 0x5000, DATA + 0x5800, DATA + 0x6000, DATA + 0x6400
GR, GRINFO_HEAD, GRINFO_NODE, GRINFO = DATA + 0x7000, DATA + 0x9000, DATA + 0x9020, DATA + 0x9100
RECORDS, MASKS, OUT_WORD, OUT_GUARD = DATA + 0xA000, DATA + 0xD000, DATA + 0xE000, DATA + 0xE004
INITIAL_RSP, INITIAL_RBP, FRAME_FILL_BASE, FRAME_FILL_SIZE = (
    STACK + 0xF000, STACK + 0xB000, STACK + 0xA000, 0x1000,
)
INDIRECT, GPU_420, BUS_2C0, FUSE_118, FUSE_100, GR_C78 = (
    STOP + 0x100, STOP + 0x200, STOP + 0x300, STOP + 0x400, STOP + 0x500, STOP + 0x600,
)

ROOTS = (
    "_nv033999rm", "_nv034000rm", "_nv033986rm", "_nv018499rm", "_nv018518rm",
    "_nv032936rm", "_nv032998rm", "_nv032999rm", "_nv033002rm", "_nv033005rm",
    "_nv032985rm", "_nv033477rm",
)
REAL_CALLEES = ("_nv034023rm", "_nv029329rm")
REQUIRED_SYMBOLS = (*ROOTS, *REAL_CALLEES)
HOOKED = ("_nv047869rm", "_nv046745rm", "_nv046747rm", "_nv053907rm")


class Checker:
    def __init__(self) -> None:
        self.count = 0

    def eq(self, actual, expected, message: str) -> None:
        self.count += 1
        if actual != expected:
            raise RuntimeError(f"{message}: got {actual!r}, expected {expected!r}")

    def true(self, cond: bool, message: str) -> None:
        self.count += 1
        if not cond:
            raise RuntimeError(message)


class OracleHarness:
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import (
            UC_ARCH_X86, UC_HOOK_CODE, UC_HOOK_INTR, UC_MODE_64, Uc,
        )
        from unicorn.x86_const import (
            UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_RAX, UC_X86_REG_RBP,
            UC_X86_REG_RCX, UC_X86_REG_RDI, UC_X86_REG_RDX, UC_X86_REG_RIP,
            UC_X86_REG_RSI, UC_X86_REG_RSP,
        )

        self._uc_hook_intr = UC_HOOK_INTR
        self._rax, self._rbp, self._rip, self._rsp = (
            UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RIP, UC_X86_REG_RSP,
        )
        self._arg_regs = (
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
        loaded: set[str] = set()
        pending = list(ROOTS)
        while pending:
            name = pending.pop()
            if name in loaded or name in HOOKED:
                continue
            loaded.add(name)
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
                    sec = target["st_shndx"]
                    address = OTHER + ((sec if isinstance(sec, int) else 0xFF) << 24) + target["st_value"]
                else:
                    address = TEXT + target["st_value"]
                    if off > 0 and kind in (2, 4) and text[off - 1] in (0xE8, 0xE9):
                        callee = entries.get(target["st_value"] + addend + 4)
                        if callee and callee not in HOOKED:
                            pending.append(callee)
                value = address + addend
                if kind in (2, 4):
                    value -= TEXT + off
                elif kind != 11:
                    raise RuntimeError(f"unsupported reloc {kind} in {name}+{off - start:#x}")
                if not (-0x80000000 <= value <= 0x7FFFFFFF):
                    raise RuntimeError(f"reloc {value:#x} out of range in {name}+{off - start:#x}")
                struct.pack_into("<i", text, off, value)

        self.loaded_symbols = loaded
        self.entry_counts: dict[str, int] = {name: 0 for name in sorted(loaded)}
        self.cpu = Uc(UC_ARCH_X86, UC_MODE_64)
        for addr, size in (
            (TEXT, (len(text) + 4095) & ~4095),
            (RODATA, (len(rodata) + 4095) & ~4095),
            (DATA, 0x10000),
            (STACK, 0x10000),
            (STOP, 0x1000),
        ):
            self.cpu.mem_map(addr, size)
        self.cpu.mem_write(TEXT, bytes(text))
        self.cpu.mem_write(RODATA, rodata)
        self.state: dict = {}
        self.reset()

        self.cpu.hook_add(
            UC_HOOK_CODE,
            lambda emu, _a, _s, _u: emu.reg_write(self._rip, emu.reg_read(self._rax)),
            begin=INDIRECT, end=INDIRECT,
        )
        # Non-intrusive entry counters for unhooked stock symbols (do not alter execution).
        for name in sorted(self.loaded_symbols):
            entry = TEXT + self.by_name[name]["st_value"]
            self.cpu.hook_add(
                UC_HOOK_CODE,
                self._make_entry_hook(name),
                begin=entry, end=entry,
            )
        for name in HOOKED:
            entry = TEXT + self.by_name[name]["st_value"]
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=entry, end=entry)
        for addr, label in (
            (GPU_420, "GPU_420"), (BUS_2C0, "BUS_2C0"), (FUSE_118, "FUSE_118"),
            (FUSE_100, "FUSE_100"), (GR_C78, "GR_C78"),
        ):
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(label), begin=addr, end=addr)

    def reset(self) -> None:
        self.state = {
            "diagnostics": [], "calls": [], "entry_hits": [],
            "gpu_420_1c": 3, "gpc_count": 6,
            "bus_2c0_rc": STATUS_OK, "bus_2c0_mask": 0x3F, "bus_2c0_write": True,
            "fuse_118_rc": STATUS_OK, "fuse_118_val": 0x00, "fuse_118_write": True,
            "fuse_100_rc": STATUS_OK, "fuse_100_vals": {}, "reg_22430": 6,
        }
        self.cpu.mem_write(DATA, bytes([STACK_FILL]) * 0x10000)
        for addr, val in (
            (GPU + 0x420, GPU_420), (GPU + 0x1E78, FUSE), (GPU + 0x1F78, BUS),
            (GPU + 0x1FB8, GRMGR), (BUS + 0x2C0, BUS_2C0), (FUSE + 0x100, FUSE_100),
            (FUSE + 0x118, FUSE_118), (GRMGR + 0x2B0, BUS_REC), (GR + 0xC78, GR_C78),
            (GR + 0x15F8, GRINFO_HEAD), (GRINFO_HEAD + 0x08, 0),
            (GRINFO_HEAD + 0x10, GRINFO_NODE), (GRINFO_NODE + 0x08, GRINFO),
            (GRINFO_NODE + 0x10, 0), (GRINFO + 0x570, RECORDS),
        ):
            self.q(addr, val)
        self.d(GRINFO_HEAD, 0x07)
        self.d(GRINFO_NODE, 0x18)
        self.b(GRINFO + 0x530, 1)
        self.d(GRINFO + 0x560, 18)
        self.d(GRINFO + 0x5E8, 3)
        self.set_bus_rec(6, 6, 7, valid=True)
        self.seed_out()

    def seed_out(self, value: int = SENTINEL_U32) -> None:
        self.d(OUT_WORD, value)
        self.d(OUT_GUARD, GUARD_U32)

    def set_bus_rec(self, gpc_count: int, fuse_gpc_count: int, tpcs_per_gpc: int, valid: bool) -> None:
        self.d(BUS_REC + 0x0C, gpc_count)
        self.d(BUS_REC + 0x10, fuse_gpc_count)
        self.d(BUS_REC + 0x14, tpcs_per_gpc)
        self.b(BUS_REC + 0x1C, 1 if valid else 0)

    def set_record(self, gpc: int, tpc_count: int, ppc_count: int,
                   ppc_tpcs: tuple[int, ...], ppc_masks: tuple[int, ...]) -> None:
        if not (0 <= gpc < MAX_RECORDS):
            raise ValueError(f"gpc index {gpc} out of range 0..{MAX_RECORDS - 1}")
        if len(ppc_tpcs) > 4 or len(ppc_masks) > 4:
            raise ValueError("ppc_tpcs/ppc_masks exceed 4-unit record layout")
        base = RECORDS + gpc * RECORD_STRIDE
        self.d(base + 0x00, tpc_count)
        self.d(base + 0x08, ppc_count)
        for unit, count in enumerate(ppc_tpcs):
            self.d(base + 0x20 + 4 * unit, count)
        for unit, mask in enumerate(ppc_masks):
            self.d(base + 0x30 + 4 * unit, mask)

    def set_masks(self, masks: tuple[int, ...]) -> None:
        if len(masks) > MAX_MASKS:
            raise ValueError(f"masks length {len(masks)} exceeds {MAX_MASKS}")
        for idx, mask in enumerate(masks):
            self.d(MASKS + 4 * idx, mask)

    def b(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<B", val & 0xFF))

    def d(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def q(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))

    def rd(self, addr: int) -> int:
        return struct.unpack("<I", self.cpu.mem_read(addr, 4))[0]

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])

    def _make_entry_hook(self, name: str):
        def on_entry(_emu, _address, _size, _unused) -> None:
            self.entry_counts[name] = self.entry_counts.get(name, 0) + 1
            if name == "_nv033999rm":
                self.state["entry_hits"].append(name)

        return on_entry

    def _make_hook(self, name: str):
        def run(emu, _address, _size, _unused) -> None:
            args = [emu.reg_read(r) for r in self._arg_regs]
            ret = 0
            if name == "_nv047869rm":
                self.state["diagnostics"].append(("log", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv046745rm":
                self.state["diagnostics"].append(("assert", args[0] & 0xFFFFFFFF))
            elif name == "_nv046747rm":
                self.state["diagnostics"].append(("assert_status", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv053907rm":
                self.state["calls"].append(
                    ("reg_read", args[0], args[3] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF, args[4] & 0xFFFFFFFF)
                )
                ret = self.state["reg_22430"]
            elif name == "GPU_420":
                idx = args[1] & 0xFFFFFFFF
                self.state["calls"].append(("gpu_420", idx))
                if idx != 0x1C:
                    raise RuntimeError(f"unexpected GPU+0x420 index {idx:#x}")
                ret = self.state["gpu_420_1c"]
            elif name == "BUS_2C0":
                self.state["calls"].append(("bus_2c0", args[2]))
                if self.state["bus_2c0_write"]:
                    self.d(args[2], self.state["bus_2c0_mask"])
                ret = self.state["bus_2c0_rc"]
            elif name == "FUSE_118":
                self.state["calls"].append(("fuse_118", args[2] & 0xFFFFFFFF))
                if self.state["fuse_118_write"]:
                    self.d(args[3], self.state["fuse_118_val"])
                ret = self.state["fuse_118_rc"]
            elif name == "FUSE_100":
                offset = args[2] & 0xFFFFFFFF
                self.state["calls"].append(("fuse_100", offset, args[4] & 0xFFFFFFFF))
                if offset not in self.state["fuse_100_vals"]:
                    raise RuntimeError(f"unexpected FUSE+0x100 offset {offset:#x}")
                self.d(args[3], self.state["fuse_100_vals"][offset])
                ret = self.state["fuse_100_rc"]
            elif name == "GR_C78":
                self.state["calls"].append(("gr_c78",))
                ret = self.state["gpc_count"]
            self._leave(emu, ret)

        return run

    def _prepare_call(self, name: str, args: tuple[int, ...]) -> tuple[int, int]:
        if len(args) > len(self._arg_regs):
            raise ValueError(f"{name}: {len(args)} args exceeds register limit {len(self._arg_regs)}")
        self.cpu.mem_write(FRAME_FILL_BASE, bytes([STACK_FILL]) * FRAME_FILL_SIZE)
        self.cpu.mem_write(INITIAL_RSP, struct.pack("<Q", STOP))
        self.cpu.reg_write(self._rsp, INITIAL_RSP)
        self.cpu.reg_write(self._rbp, INITIAL_RBP)
        for reg, val in zip(self._arg_regs, args, strict=False):
            self.cpu.reg_write(reg, val & 0xFFFFFFFFFFFFFFFF)
        sym = self.by_name[name]
        return TEXT + sym["st_value"], sym["st_size"]

    def call(self, name: str, *args: int, chk: Checker, expect_diag: list | tuple = ()) -> int:
        self.state["diagnostics"].clear()
        entry, _ = self._prepare_call(name, args)
        self.cpu.emu_start(entry, STOP, count=200000)
        chk.eq(self.cpu.reg_read(self._rip), STOP, f"{name} did not return to STOP")
        chk.eq(self.cpu.reg_read(self._rsp), INITIAL_RSP + 8, f"{name} rsp imbalance")
        chk.eq(self.cpu.reg_read(self._rbp), INITIAL_RBP, f"{name} rbp imbalance")
        chk.eq(self.rd(OUT_GUARD), GUARD_U32, f"{name} overwrote OUT_GUARD")
        chk.eq(self.state["diagnostics"], list(expect_diag), f"{name} diagnostics")
        return self.cpu.reg_read(self._rax) & 0xFFFFFFFF

    def call_expect_div0(self, name: str, *args: int, chk: Checker) -> int:
        self.state["diagnostics"].clear()
        entry, size = self._prepare_call(name, args)
        intnos: list[int] = []

        def on_intr(emu, intno: int, _u) -> None:
            intnos.append(intno)
            emu.emu_stop()

        hook = self.cpu.hook_add(self._uc_hook_intr, on_intr)
        try:
            self.cpu.emu_start(entry, STOP, count=200000)
        finally:
            self.cpu.hook_del(hook)
        chk.eq(intnos, [0], f"{name} expected #DE vector 0")
        chk.eq(self.rd(OUT_GUARD), GUARD_U32, f"{name} overwrote OUT_GUARD")
        chk.eq(self.state["diagnostics"], [], f"{name} fault diagnostics")
        rip = self.cpu.reg_read(self._rip)
        chk.true(entry <= rip < entry + size, f"{name} faulted outside body: {rip:#x}")
        return rip - entry


def _diag(tag: int, code: int) -> list:
    return [("log", tag, code << 16), ("assert", code)]


def _sdiag(tag: int, status: int, code: int) -> list:
    return [("log", tag, (code << 16) | 0x1000), ("assert_status", status, code)]


def test_grmgr_and_33986(h: OracleHarness, chk: Checker) -> None:
    h.reset()
    chk.eq(h.call("_nv033999rm", GPU, GRMGR, chk=chk), 6, "33999 valid")
    chk.eq(h.state["calls"], [], "33999 valid calls")
    chk.eq(h.call("_nv034000rm", GPU, GRMGR, chk=chk), 7, "34000 valid")
    chk.eq(h.state["calls"], [], "34000 valid calls")

    for name, bad_args, code in (
        ("_nv033999rm", (6, 0xA5A5A5A5, 7), 0x0A60),
        ("_nv034000rm", (6, 6, 0xA5A5A5A5), 0x0A6D),
    ):
        h.reset()
        h.set_bus_rec(*bad_args, valid=False)
        chk.eq(h.call(name, GPU, GRMGR, chk=chk, expect_diag=_diag(0x0E0842EB, code)), 0, f"{name} invalid")

    # _nv033986rm: sparse mask 0b10110 -> logical 0,1,2 map to physical 1,2,4.
    for logical, physical in ((0, 1), (1, 2), (2, 4)):
        h.reset()
        h.set_bus_rec(3, 5, 7, valid=True)
        h.state["bus_2c0_mask"] = 0x16
        chk.eq(h.call("_nv033986rm", GPU, GRMGR, logical, OUT_WORD, chk=chk), STATUS_OK, f"33986 {logical}")
        chk.eq(h.rd(OUT_WORD), physical, f"33986 phys {logical}")
        chk.eq(h.state["calls"], [("bus_2c0", INITIAL_RBP - 0x04)], f"33986 calls {logical}")

    for label, gpc_cnt, mask, bus_rc, logical, exp_rc, exp_out, exp_diag, expect_bus_call in (
        ("oob", 3, 0x3F, STATUS_OK, 3, STATUS_INVALID_ARGUMENT, SENTINEL_U32, (), False),
        ("zero", 6, 0x00, STATUS_OK, 0, STATUS_INVALID_STATE, SENTINEL_U32, _diag(0x0EBFDD8F, 0x00BE), True),
        ("ign_rc", 6, 0x22, STATUS_NO_DATA, 1, STATUS_OK, 5, (), True),
        ("short", 6, 0x03, STATUS_OK, 2, STATUS_INVALID_ARGUMENT, SENTINEL_U32, (), True),
    ):
        h.reset()
        h.set_bus_rec(gpc_cnt, 6, 7, valid=True)
        h.state["bus_2c0_mask"], h.state["bus_2c0_rc"] = mask, bus_rc
        rc = h.call("_nv033986rm", GPU, GRMGR, logical, OUT_WORD, chk=chk, expect_diag=exp_diag)
        chk.eq(rc, exp_rc, f"33986 {label} rc")
        chk.eq(h.rd(OUT_WORD), exp_out, f"33986 {label} out")
        expected_calls = [("bus_2c0", INITIAL_RBP - 0x04)] if expect_bus_call else []
        chk.eq(h.state["calls"], expected_calls, f"33986 {label} calls")


def test_bus_fuse_masks(h: OracleHarness, chk: Checker) -> None:
    # _nv018499rm: normal (double _nv033999rm call), all disabled, shift-32 wrap, fallback, invalid rec, NULL, err.
    h.reset()
    h.state["fuse_118_val"] = 0xFFFFFFEA
    chk.eq(h.call("_nv018499rm", GPU, BUS, OUT_WORD, chk=chk), STATUS_OK, "18499 ok")
    chk.eq(h.rd(OUT_WORD), 0x15, "18499 masked")
    chk.eq(h.state["calls"], [("fuse_118", FUSE_GPC_MASK_ID)], "18499 calls")
    chk.eq(h.state["entry_hits"], ["_nv033999rm", "_nv033999rm"], "18499 calls _nv033999rm twice")

    for label, fval, fcnt, exp_out in (
        ("zero", 0x3F, 6, 0),
        ("cnt32", 0x00, 32, 0),
    ):
        h.reset()
        h.set_bus_rec(6, fcnt, 7, valid=True)
        h.state["fuse_118_val"] = fval
        chk.eq(h.call("_nv018499rm", GPU, BUS, OUT_WORD, chk=chk), STATUS_OK, f"18499 {label}")
        chk.eq(h.rd(OUT_WORD), exp_out, f"18499 {label} out")
        chk.eq(h.state["calls"], [("fuse_118", FUSE_GPC_MASK_ID)], f"18499 {label} calls")
        chk.eq(h.state["entry_hits"], ["_nv033999rm", "_nv033999rm"], f"18499 {label} calls _nv033999rm twice")

    for label, valid, exp_diag in (
        ("fb_zero", True, ()),
        ("fb_invalid", False, _diag(0x0E0842EB, 0x0A60)),
    ):
        h.reset()
        h.set_bus_rec(6, 0, 7, valid=valid)
        h.state["fuse_118_val"], h.state["reg_22430"] = 0xFFFFFFF0, 3
        chk.eq(h.call("_nv018499rm", GPU, BUS, OUT_WORD, chk=chk, expect_diag=exp_diag), STATUS_OK, f"18499 {label}")
        chk.eq(h.rd(OUT_WORD), 0x07, f"18499 {label} out")
        chk.eq(
            h.state["calls"],
            [("fuse_118", FUSE_GPC_MASK_ID), ("reg_read", GPU + 0x4120, REG_PTOP_GPC_COUNT, 0, 0)],
            f"18499 {label} calls",
        )
        chk.eq(h.state["entry_hits"], ["_nv033999rm"], f"18499 {label} calls _nv033999rm once")

    h.reset()
    h.q(GPU + 0x1FB8, 0)
    chk.eq(h.call("_nv018499rm", GPU, BUS, OUT_WORD, chk=chk), STATUS_OK, "18499 null grmgr")
    chk.eq(h.rd(OUT_WORD), SENTINEL_U32, "18499 null grmgr sentinel")
    chk.eq(h.state["calls"], [("fuse_118", FUSE_GPC_MASK_ID)], "18499 null grmgr calls")

    h.reset()
    h.state["fuse_118_rc"] = STATUS_NO_DATA
    chk.eq(
        h.call("_nv018499rm", GPU, BUS, OUT_WORD, chk=chk, expect_diag=_sdiag(0x0EEAB3CF, STATUS_NO_DATA, 0x878)),
        STATUS_NO_DATA, "18499 err",
    )
    chk.eq(h.rd(OUT_WORD), SENTINEL_U32, "18499 err sentinel")

    # _nv018518rm: enabled, clear, oob, tpcs==32 wrap, ignored fuse rc, bus err, uninit local, bt mod 32.
    bus_call = ("bus_2c0", INITIAL_RBP - 0x08)
    for label, fcnt, tpc_cnt, mask, write, fuse_rc, bus_rc, phys, fvals, exp_rc, exp_out, exp_calls, exp_diag in (
        ("ok", 6, 7, 0x2A, True, STATUS_OK, STATUS_OK, 3, {0xC44: 0xFFFFFFAB}, STATUS_OK, 0x54,
         [bus_call, ("fuse_100", 0xC44, 0)], ()),
        ("clear", 6, 7, 0x2A, True, STATUS_OK, STATUS_OK, 2, {}, STATUS_OK, 0, [bus_call], ()),
        ("oob", 6, 7, 0xFFFFFFFF, True, STATUS_OK, STATUS_OK, 6, {}, STATUS_OK, 0, [bus_call], ()),
        ("tpc32", 6, 32, 0x01, True, STATUS_OK, STATUS_OK, 0, {0xC38: 0}, STATUS_OK, 0,
         [bus_call, ("fuse_100", 0xC38, 0)], ()),
        ("ign_rc", 6, 7, 0x01, True, STATUS_NO_DATA, STATUS_OK, 0, {0xC38: 0xFFFFFF80}, STATUS_OK, 0x7F,
         [bus_call, ("fuse_100", 0xC38, 0)], ()),
        ("bus_err", 6, 7, 0x01, True, STATUS_OK, STATUS_GENERIC, 0, {}, STATUS_GENERIC, SENTINEL_U32,
         [bus_call], _sdiag(0x0EEAB3CF, STATUS_GENERIC, 0x8BE)),
        # Uninitialized local at adjusted rbp+0x18 == INITIAL_RBP-0x08 holds 0xA5A5A5A5 (bit0=1, bit1=0).
        ("uninit0", 6, 7, 0, False, STATUS_OK, STATUS_OK, 0, {0xC38: 0xFFFFFFFA}, STATUS_OK, 0x05,
         [bus_call, ("fuse_100", 0xC38, 0)], ()),
        ("uninit1", 6, 7, 0, False, STATUS_OK, STATUS_OK, 1, {}, STATUS_OK, 0, [bus_call], ()),
        # x86 `bt` wraps physical_gpc=32 to bit 0 when fuse_gpc_count=33.
        ("bt_wrap", 33, 7, 0x01, True, STATUS_OK, STATUS_OK, 32, {0xCB8: 0xFFFFFFEE}, STATUS_OK, 0x11,
         [bus_call, ("fuse_100", 0xCB8, 0)], ()),
    ):
        h.reset()
        h.set_bus_rec(fcnt, fcnt, tpc_cnt, valid=True)
        h.state["bus_2c0_mask"], h.state["bus_2c0_write"] = mask, write
        h.state["fuse_100_rc"], h.state["bus_2c0_rc"] = fuse_rc, bus_rc
        h.state["fuse_100_vals"] = dict(fvals)
        rc = h.call("_nv018518rm", GPU, BUS, phys, OUT_WORD, chk=chk, expect_diag=exp_diag)
        chk.eq(rc, exp_rc, f"18518 {label} rc")
        chk.eq(h.rd(OUT_WORD), exp_out, f"18518 {label} out")
        chk.eq(h.state["calls"], exp_calls, f"18518 {label} calls")


def test_grinfo_and_32985(h: OracleHarness, chk: Checker) -> None:
    h.reset()
    h.state["gpc_count"] = 2
    h.d(GRINFO + 0x5E8, 3)
    h.d(GRINFO + 0x560, 5)
    h.set_record(0, 7, 3, (3, 2, 2), (0x07, 0x18, 0x60))
    h.set_record(1, 5, 2, (3, 2, 0), (0x15, 0x22, 0x00))

    gr_c78 = [("gr_c78",)]
    for name, args, expected, exp_calls in (
        ("_nv033002rm", (GPU, GR, 0), 7, gr_c78),
        ("_nv033002rm", (GPU, GR, 1), 5, gr_c78),
        ("_nv033002rm", (GPU, GR, 2), 0, gr_c78),
        ("_nv032998rm", (GPU, GR, 0), 3, gr_c78),
        ("_nv032998rm", (GPU, GR, 1), 2, gr_c78),
        ("_nv032998rm", (GPU, GR, 2), 0, gr_c78),
        ("_nv032999rm", (GPU, GR, 0, 2), 2, gr_c78),
        ("_nv032999rm", (GPU, GR, 1, 2), 0, gr_c78),
        ("_nv032999rm", (GPU, GR, 0, 3), 0, gr_c78),
        ("_nv032999rm", (GPU, GR, 2, 0), 0, gr_c78),
        ("_nv032936rm", (GPU, GR, 0, 1), 0x18, gr_c78),
        ("_nv032936rm", (GPU, GR, 1, 0), 0x15, gr_c78),
        ("_nv032936rm", (GPU, GR, 0, 3), 0, gr_c78),
        ("_nv032936rm", (GPU, GR, 2, 0), 0, gr_c78),
        ("_nv033005rm", (GPU, GR), 5, []),
    ):
        h.state["calls"].clear()
        chk.eq(h.call(name, *args, chk=chk), expected, f"{name} {args[2:]}")
        chk.eq(h.state["calls"], exp_calls, f"{name} {args[2:]} calls")

    for name, args, code in (
        ("_nv032936rm", (GPU, GR, 0, 0), 0x21E6),
        ("_nv032998rm", (GPU, GR, 0), 0x21AB),
        ("_nv032999rm", (GPU, GR, 0, 0), 0x2202),
        ("_nv033002rm", (GPU, GR, 0), 0x2252),
        ("_nv033005rm", (GPU, GR), 0x2193),
    ):
        h.reset()
        h.b(GRINFO + 0x530, 0)
        chk.eq(h.call(name, *args, chk=chk, expect_diag=_diag(0x0E474F82, code)), 0, f"{name} uninit")
        chk.eq(h.state["calls"], [], f"{name} uninit calls")

    # _nv032985rm: valid positions (including tpc == 32 wrap), missing, gpc oob, zero ppcs, uninit fall-through.
    h.reset()
    h.state["gpc_count"] = 2
    h.d(GRINFO + 0x5E8, 3)
    h.set_record(0, 6, 3, (2, 2, 2), (0x05, 0x12, 0x28))
    for tpc, pos in ((0, 0), (2, 1), (1, 2), (4, 3), (3, 4), (5, 5), (32, 0)):
        h.seed_out()
        chk.eq(h.call("_nv032985rm", GPU, GR, 0, tpc, OUT_WORD, chk=chk), STATUS_OK, f"32985 tpc {tpc}")
        chk.eq(h.rd(OUT_WORD), pos, f"32985 pos {tpc}")

    fallthrough_diag = (
        _diag(0x0E1F97F4, 0x0315)
        + _diag(0x0E474F82, 0x21E6) + _diag(0x0E474F82, 0x2202)
        + _diag(0x0E474F82, 0x21E6) + _diag(0x0E474F82, 0x2202)
        + _diag(0x0E1F97F4, 0x0332)
    )
    for label, valid, ppcs, gpc, tpc, exp_diag in (
        ("missing", 1, 3, 0, 7, _diag(0x0E1F97F4, 0x0332)),
        ("gpc_oob", 1, 3, 2, 0, _diag(0x0E1F97F4, 0x0332)),
        ("zero_ppcs", 1, 0, 0, 0, _diag(0x0E1F97F4, 0x0332)),
        ("uninit_fallthrough", 0, 2, 0, 0, fallthrough_diag),
    ):
        h.reset()
        h.state["gpc_count"] = 1
        h.b(GRINFO + 0x530, valid)
        h.d(GRINFO + 0x5E8, ppcs)
        h.set_record(0, 2, 3, (1, 1, 0), (0x01, 0x02, 0x00))
        rc = h.call("_nv032985rm", GPU, GR, gpc, tpc, OUT_WORD, chk=chk, expect_diag=exp_diag)
        chk.eq(rc, STATUS_INVALID_STATE, f"32985 {label} rc")
        chk.eq(h.rd(OUT_WORD), SENTINEL_U32, f"32985 {label} sentinel")


def _ref_sm_score(gpcs: int, tpcs: list[int], ppcs_per_gpc: int, total_ppcs: int,
                  ppc_masks: list[tuple[int, ...]], masks: list[int], gpc: int, tpc: int) -> int:
    bit, counts, sum_c, largest, units, least = 1 << (tpc & 31), [], 0, 0, 0, 0x200
    for idx in range(gpcs):
        m = masks[idx] & ~bit if idx == gpc else masks[idx]
        c = m.bit_count()
        counts.append(c)
        sum_c, largest, least = sum_c + c, max(largest, c), min(least, (c << 9) // tpcs[idx])
        for u in range(ppcs_per_gpc):
            pm = ppc_masks[idx][u] & masks[idx]
            if idx == gpc and (pm & bit):
                pm &= ~bit
            units += 1 if pm else 0
    if largest == 0:
        return 0
    world = (units << 9) // total_ppcs
    avg = (sum_c << 9) // gpcs
    dev = sum(abs(avg - (c << 9)) for c in counts) // gpcs // largest
    return ((least * 0x400 + world) * 0x400) + (0x200 - dev)


def test_nv033477rm(h: OracleHarness, chk: Checker) -> None:
    def setup_3gpc() -> tuple[list[int], list[tuple[int, ...]], list[int]]:
        h.reset()
        h.state["gpc_count"], h.state["gpu_420_1c"] = 3, 3
        h.d(GRINFO + 0x5E8, 3)
        h.d(GRINFO + 0x560, 9)
        tpcs = [4, 4, 3]
        ppc_masks = [(0x03, 0x04, 0x08), (0x03, 0x04, 0x08), (0x01, 0x02, 0x04)]
        masks = [0x0F, 0x07, 0x07]
        for idx in range(3):
            h.set_record(idx, tpcs[idx], 3, (2, 1, 1), ppc_masks[idx])
        h.set_masks(tuple(masks))
        return tpcs, ppc_masks, masks

    tpcs, ppc_masks, masks = setup_3gpc()
    for gpc, tpc in ((0, 0), (0, 3), (1, 2), (2, 1), (0, 32)):
        h.state["calls"].clear()
        h.seed_out()
        rc = h.call("_nv033477rm", GPU, GR, MASKS, gpc, tpc, OUT_WORD, chk=chk)
        chk.eq(rc, STATUS_OK, f"33477 ({gpc},{tpc}) rc")
        chk.eq(h.rd(OUT_WORD), _ref_sm_score(3, tpcs, 3, 9, ppc_masks, masks, gpc, tpc), f"33477 ({gpc},{tpc}) score")
        chk.eq([c for c in h.state["calls"] if c[0] == "gpu_420"], [("gpu_420", 0x1C)] * 3, f"33477 ({gpc},{tpc}) 420")

    # Removing final remaining TPC -> largest == 0 -> writes 0 (replaces sentinel).
    h.reset()
    h.state["gpc_count"], h.state["gpu_420_1c"] = 1, 1
    h.d(GRINFO + 0x5E8, 1)
    h.d(GRINFO + 0x560, 1)
    h.set_record(0, 1, 1, (1,), (0x01,))
    h.set_masks((0x01,))
    chk.eq(h.call("_nv033477rm", GPU, GR, MASKS, 0, 0, OUT_WORD, chk=chk), STATUS_OK, "33477 last tpc")
    chk.eq(h.rd(OUT_WORD), 0, "33477 last tpc writes 0")

    # 16-GPC boundary check (matches stock's fixed 16-dword [rbp+0x50] stack array).
    h.reset()
    h.state["gpc_count"], h.state["gpu_420_1c"] = 16, 1
    h.d(GRINFO + 0x5E8, 1)
    h.d(GRINFO + 0x560, 16)
    for idx in range(16):
        h.set_record(idx, 2, 1, (2,), (0x03,))
    h.set_masks((0x03,) * 16)
    chk.eq(h.call("_nv033477rm", GPU, GR, MASKS, 15, 1, OUT_WORD, chk=chk), STATUS_OK, "33477 16 gpcs")
    chk.eq(
        h.rd(OUT_WORD),
        _ref_sm_score(16, [2] * 16, 1, 16, [(0x03,)] * 16, [0x03] * 16, 15, 1),
        "33477 16 gpcs score",
    )

    # Error paths leaving *score_out untouched at SENTINEL_U32.
    h.reset()
    h.state["gpc_count"] = 0
    chk.eq(h.call("_nv033477rm", GPU, GR, MASKS, 0, 0, OUT_WORD, chk=chk), STATUS_GENERIC, "33477 zero gpcs")
    chk.eq(h.rd(OUT_WORD), SENTINEL_U32, "33477 zero gpcs sentinel")
    chk.eq(h.state["calls"], [("gr_c78",)], "33477 zero gpcs calls")

    for label, gpc, tpc, rec_override, grinfo_560, gpu_420_1c, exp_diag in (
        ("zero_present", 0, 0, (1, 0, 3, (0, 0, 0), (0x03, 0x04, 0x08)), 9, 3, _diag(0x0E3B5D95, 0x16E4)),
        ("missing_gpc_bit", 1, 3, None, 9, 3, ()),
        ("missing_unit_bit", 0, 3, (0, 4, 3, (2, 1, 0), (0x03, 0x04, 0x00)), 9, 3, ()),
        ("dup_unit_bit", 0, 1, (0, 4, 3, (2, 2, 1), (0x03, 0x06, 0x08)), 9, 3, ()),
        ("world_gt_200", 0, 0, None, 7, 3, ()),
        ("zero_ppcs", 0, 0, None, 9, 0, ()),
    ):
        setup_3gpc()
        if rec_override is not None:
            h.set_record(*rec_override)
        h.d(GRINFO + 0x560, grinfo_560)
        h.state["gpu_420_1c"] = gpu_420_1c
        rc = h.call("_nv033477rm", GPU, GR, MASKS, gpc, tpc, OUT_WORD, chk=chk, expect_diag=exp_diag)
        chk.eq(rc, STATUS_GENERIC, f"33477 {label} rc")
        chk.eq(h.rd(OUT_WORD), SENTINEL_U32, f"33477 {label} sentinel")

    # [A] grinfo+0x560 == 0 with largest != 0 raises #DE (vector 0) on `div r8d` at +0x28a.
    setup_3gpc()
    h.d(GRINFO + 0x560, 0)
    chk.eq(h.call_expect_div0("_nv033477rm", GPU, GR, MASKS, 0, 0, OUT_WORD, chk=chk), 0x28A, "33477 #DE off")
    chk.eq(h.rd(OUT_WORD), SENTINEL_U32, "33477 #DE sentinel")


def _assert_entered(entry_counts: dict[str, int], required: tuple[str, ...], chk: Checker) -> None:
    for sym in required:
        chk.true(entry_counts.get(sym, 0) > 0, f"symbol {sym} never entered")


def run_all(binary_path: Path) -> int:
    verify_580_binary(binary_path, REFERENCE_580_SHA256)
    harness = OracleHarness(binary_path)
    chk = Checker()
    for sym in REQUIRED_SYMBOLS:
        chk.true(sym in harness.loaded_symbols, f"symbol {sym} not loaded")
    test_grmgr_and_33986(harness, chk)
    test_bus_fuse_masks(harness, chk)
    test_grinfo_and_32985(harness, chk)
    test_nv033477rm(harness, chk)
    _assert_entered(harness.entry_counts, REQUIRED_SYMBOLS, chk)
    return chk.count


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=None, help="Path to stock 580.178.04 nv-kernel.o_binary")
    args = parser.parse_args()
    binary_path = args.binary if args.binary is not None else resolve_580_binary()
    count = run_all(binary_path)
    print(f"PASS: {count} checks across {len(ROOTS)} stock 580.178.04 gr_init helper symbols")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
