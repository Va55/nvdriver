#!/usr/bin/env python3
"""Unicorn binary oracle for GP106 SEC2 ACR core helpers (`gp106_acr.rs`).

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for
9 of the 13 `_nv*rm` functions referenced by `src/nvidia/src/gpu/gp106_acr.rs`:
  - `_nv005947rm`: OBJACR HAL binder for chip HAL `0x20` (GP106), RM HAL `2`
    (`acr+0x1f0 -> _nv016888rm`, `acr+0x370 -> _nv016945rm`, plus
    `acr+0x148 -> _nv016916rm`, `acr+0x150 -> _nv016745rm`).
  - `_nv016888rm`: returns `.rodata` descriptor `{6, 0, 0x23, 0}` at `acr+0x1f0`.
  - `_nv055663rm`: returns `.rodata` descriptor `{2, 0, 0x23, 0}` at `sec2+0x3a0`.
  - `_nv016945rm`: returns `0` (GP106 signature version hook at `acr+0x370`).
  - `_nv052401rm`: returns `0` (GP106 PMU pre-ACR no-op at `pmu+0x2f0`).
  - `_nv052406rm`: returns `0` (GP106 PMU pre-ACR no-op at `pmu+0x2f8`).
  - `_nv016965rm`: signature selection/placement into HS image (debug fuse hook
    at `gpu+0x2120 -> obj+0x3d8`, version hook at `acr+0x370`, slot math,
    `4 * sig_count > total_sig_bytes` guard, and `ver > max_ver` diagnostic).
  - `_nv016932rm`: LSFM/WPR region query (NULL pointer errors `0x3d`, list scan
    for `node+0x8 == 1 && node+0x30 in {1, 2}`, not-found `0x57`, offset delta
    via `_nv043721rm`, and `request_id != 1` invalid-state `0x2c`).
  - `_nv028502rm`: Falcon loader getter (`flcn+0x250`: cached fast path,
    cached missing header `0x3e8`, uncached tag `0x12`/`0x23` fetch & unpack,
    unpack failures `0x3df`/`0x3e2`, and NULL unpacked code `0x3e7`).

Excluded (4 of 13; large multi-callee orchestrators with 9-22 direct callees):
  - `_nv016741rm` (2,386 B, 22 direct callees, 4 fn ptrs, `.rodata+0x4d50a30`)
  - `_nv016753rm` (1,589 B, 22 direct callees, `.rodata+0x4d50a60`)
  - `_nv016905rm` (4,454 B, 9 direct callees)
  - `_nv028470rm` (1,645 B, 10 direct callees)

Fixture-supplied (hooked): diagnostics (`_nv047869rm`, `_nv046745rm`,
`_nv046747rm`), `_nv043721rm` (memory descriptor address getter),
`_nv017872rm` (firmware record lookup), `_nv017879rm` (firmware unpack), and
indirect vtable stubs (`obj+0x3d8`, `acr+0x370`, `flcn+0x3a0`). No hardware is
touched.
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

GP106_CHIP_HAL = 0x20
RM_HAL_V2 = 0x02

STATUS_OK = 0x00
STATUS_INVALID_STATE = 0x2C
STATUS_INVALID_POINTER = 0x3D
STATUS_OBJECT_NOT_FOUND = 0x57

TEXT, RODATA, DATA, STACK, STOP = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000,
)
GPU, ACR, CHIP, RM, FLCN, DBG_OBJ = (
    DATA, DATA + 0x4000, DATA + 0x6000, DATA + 0x6200, DATA + 0x7000, DATA + 0x9000,
)
IMG, PROD_SIG, DBG_SIG, PATCH_LOC, PATCH_IDX = (
    DATA + 0xA000, DATA + 0xA200, DATA + 0xA400, DATA + 0xA600, DATA + 0xA610,
)
LIST_NODES, DESC_TABLE, OUT_REQ, OUT_OFF, OUT_HDR, OUT_CODE = (
    DATA + 0xB000, DATA + 0xB400, DATA + 0xB800, DATA + 0xB810, DATA + 0xB820, DATA + 0xB830,
)
DATA_MAP_SIZE = 0xD000

INDIRECT = STOP + 0x100
STUB_NAMES = ("DBG_3D8", "ACR_370", "FLCN_3A0")
STUBS = {name: STOP + 0x200 + 0x10 * i for i, name in enumerate(STUB_NAMES)}

ROOTS = (
    "_nv005947rm", "_nv016888rm", "_nv055663rm", "_nv016945rm",
    "_nv052401rm", "_nv052406rm", "_nv016965rm", "_nv016932rm", "_nv028502rm",
)
HOOKED = (
    "_nv047869rm", "_nv046745rm", "_nv046747rm",
    "_nv043721rm", "_nv017872rm", "_nv017879rm",
)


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
            for name in ROOTS + HOOKED:
                check(counts.get(name, 0) == 1, f"symbol {name} not unique: {counts.get(name, 0)}")

            text = bytearray(elf.get_section_by_name(".text").data())
            rodata = elf.get_section_by_name(".rodata").data()
            text_shndx = elf.get_section_index(".text")
            rodata_shndx = elf.get_section_index(".rodata")
            self.entries: dict[int, set[str]] = {}
            for s in symbols:
                if s["st_shndx"] == text_shndx and s["st_size"] and s.name:
                    self.entries.setdefault(s["st_value"], set()).add(s.name)
            relocations = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in elf.get_section_by_name(".rela.text").iter_relocations()
            )

        offsets = [r[0] for r in relocations]
        for name in ROOTS:
            sym = self.by_name[name]
            start, size = sym["st_value"], sym["st_size"]
            lo = bisect.bisect_left(offsets, start)
            hi = bisect.bisect_left(offsets, start + size)
            for off, kind, sym_idx, addend in relocations[lo:hi]:
                target = symbols[sym_idx]
                if target.name == "__x86_indirect_thunk_rax":
                    addr = INDIRECT
                elif target["st_shndx"] == text_shndx:
                    addr = TEXT + target["st_value"]
                elif target["st_shndx"] == rodata_shndx:
                    addr = RODATA + target["st_value"]
                else:
                    raise RuntimeError(f"unsupported relocation section in {name}: {target['st_shndx']}")
                val = addr + addend
                if kind in (1, 10, 11):
                    # R_X86_64_64 / R_X86_64_32 / R_X86_64_32S
                    width = 8 if kind == 1 else 4
                    check(off + width <= start + size, f"reloc out of bounds in {name}: {off:#x}")
                    fmt = "<Q" if kind == 1 else ("<I" if kind == 10 else "<i")
                    struct.pack_into(fmt, text, off, val & 0xFFFFFFFFFFFFFFFF if kind == 1 else val)
                elif kind in (2, 4):
                    check(off + 4 <= start + size, f"reloc out of bounds in {name}: {off:#x}")
                    struct.pack_into("<i", text, off, val - (TEXT + off))
                else:
                    raise RuntimeError(f"unsupported reloc type {kind} in {name}")

        self.uc = Uc(UC_ARCH_X86, UC_MODE_64)
        self.uc.mem_map(TEXT, (len(text) + 0xFFF) & ~0xFFF)
        self.uc.mem_map(RODATA, (len(rodata) + 0xFFF) & ~0xFFF)
        self.uc.mem_map(DATA, DATA_MAP_SIZE)
        self.uc.mem_map(STACK, 0x10000)
        self.uc.mem_map(STOP, 0x1000)
        self.uc.mem_write(TEXT, bytes(text))
        self.uc.mem_write(RODATA, rodata)

        self.events: list[tuple] = []
        self.state: dict = {}

        self.uc.hook_add(
            UC_HOOK_CODE,
            lambda emu, _a, _s, _u: emu.reg_write(self._rip, emu.reg_read(self._rax)),
            begin=INDIRECT, end=INDIRECT,
        )
        for name in HOOKED:
            entry = TEXT + self.by_name[name]["st_value"]
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=entry, end=entry)
        for name, addr in STUBS.items():
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=addr, end=addr)

    def _ret(self, emu, value: int) -> None:
        rsp = emu.reg_read(self._rsp)
        ret_addr = struct.unpack("<Q", emu.mem_read(rsp, 8))[0]
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, ret_addr)

    def _make_hook(self, name: str):
        def hook(emu, _addr, _size, _user):
            args = [emu.reg_read(r) for r in self.arg_regs]
            ret = 0
            if name == "_nv047869rm":
                self.events.append(("log", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF))
            elif name == "_nv046745rm":
                self.events.append(("assert_tag", args[0] & 0xFFFFFFFF))
            elif name == "_nv046747rm":
                self.events.append(("status_tag", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv043721rm":
                addr_map = self.state.get("memdesc_addr", {})
                ret = addr_map.get(args[0], 0)
                self.events.append(("memdesc_addr", args[0], ret))
            elif name == "_nv017872rm":
                tag = args[1] & 0xFFFFFFFF
                self.events.append(("fw_find", args[0], tag))
                ret = self.state.get("fw_records", {}).get(tag, 0)
            elif name == "_nv017879rm":
                rec = args[0]
                out_ptr = args[1]
                self.events.append(("fw_unpack", rec, out_ptr))
                status, val = self.state.get("fw_unpack", {}).get(rec, (STATUS_OK, 0))
                if status == STATUS_OK and out_ptr:
                    emu.mem_write(out_ptr, struct.pack("<Q", val))
                ret = status
            elif name == "DBG_3D8":
                ret = 1 if self.state.get("debug_fuse") else 0
                self.events.append(("dbg_fuse", ret))
            elif name == "ACR_370":
                ret = self.state.get("sig_version", 0)
                self.events.append(("sig_ver", ret))
            elif name == "FLCN_3A0":
                ret = self.state.get("loader_desc", 0)
                self.events.append(("flcn_3a0", ret))
            self._ret(emu, ret)
        return hook

    def reset(self) -> None:
        self.uc.mem_write(DATA, b"\x00" * DATA_MAP_SIZE)
        self.events.clear()
        self.state.clear()

    def call(self, name: str, *args: int, stack: tuple[int, ...] = ()) -> int:
        addr = TEXT + self.by_name[name]["st_value"]
        for reg, val in zip(self.arg_regs, args, strict=False):
            self.uc.reg_write(reg, val)
        rsp = STACK + 0xF800 - 8 * len(stack)
        self.uc.reg_write(self._rsp, rsp)
        self.uc.reg_write(self._rbp, STACK + 0x8000)
        self.uc.mem_write(rsp, struct.pack(f"<{1 + len(stack)}Q", STOP, *stack))
        self.uc.emu_start(addr, STOP, count=200000)
        check(self.uc.reg_read(self._rip) == STOP, f"{name} did not stop cleanly")
        return self.uc.reg_read(self._rax)

    def read_u32(self, addr: int) -> int:
        return struct.unpack("<I", self.uc.mem_read(addr, 4))[0]

    def read_u64(self, addr: int) -> int:
        return struct.unpack("<Q", self.uc.mem_read(addr, 8))[0]

    def write_u16(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<H", val))

    def write_u32(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<I", val))

    def write_u64(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<Q", val))

    def sym_at(self, addr: int) -> str | None:
        names = self.entries.get(addr - TEXT)
        if not names:
            return None
        check(len(names) == 1, f"ambiguous symbol at {addr - TEXT:#x}: {sorted(names)}")
        return next(iter(names))


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def ok(cond: bool, msg: str) -> None:
        nonlocal passed
        check(cond, msg)
        passed += 1

    # 1. OBJACR HAL binder (_nv005947rm) for GP106 (chip_hal=0x20, rm_hal=2).
    h.reset()
    h.write_u16(CHIP + 0x10, GP106_CHIP_HAL)
    h.write_u16(RM + 0x10, RM_HAL_V2)
    h.call("_nv005947rm", ACR, CHIP, RM)
    ok(h.sym_at(h.read_u64(ACR + 0x1F0)) == "_nv016888rm", "GP106 acr+0x1f0 != _nv016888rm")
    ok(h.sym_at(h.read_u64(ACR + 0x370)) == "_nv016945rm", "GP106 acr+0x370 != _nv016945rm")
    ok(h.sym_at(h.read_u64(ACR + 0x148)) == "_nv016916rm", "GP106 acr+0x148 != _nv016916rm")
    ok(h.sym_at(h.read_u64(ACR + 0x150)) == "_nv016745rm", "GP106 acr+0x150 != _nv016745rm")

    # 2. Bundle descriptor getters (_nv016888rm, _nv055663rm).
    h.reset()
    ptr_acr = h.call("_nv016888rm", ACR)
    desc_acr = struct.unpack("<4I", h.uc.mem_read(ptr_acr, 16))
    ok(desc_acr == (0x6, 0x0, 0x23, 0x0), f"_nv016888rm desc={desc_acr}")

    ptr_sec2 = h.call("_nv055663rm", FLCN)
    desc_sec2 = struct.unpack("<4I", h.uc.mem_read(ptr_sec2, 16))
    ok(desc_sec2 == (0x2, 0x0, 0x23, 0x0), f"_nv055663rm desc={desc_sec2}")

    # 3. No-op hooks (_nv016945rm, _nv052401rm, _nv052406rm).
    for fn in ("_nv016945rm", "_nv052401rm", "_nv052406rm"):
        h.reset()
        ok((h.call(fn, GPU, ACR) & 0xFFFFFFFF) == STATUS_OK, f"{fn} returned non-zero")

    # 4. Signature placement (_nv016965rm).
    def run_sig(
        debug_fuse: bool,
        sig_ver: int,
        sig_count: int,
        total_bytes: int,
        max_ver: int,
        patch_loc: int,
        patch_idx: int,
    ) -> tuple[int, list[int], list[tuple]]:
        h.reset()
        h.write_u64(GPU + 0x2120, DBG_OBJ)
        h.write_u64(DBG_OBJ + 0x3D8, STUBS["DBG_3D8"])
        h.write_u64(ACR + 0x370, STUBS["ACR_370"])
        h.state["debug_fuse"] = debug_fuse
        h.state["sig_version"] = sig_ver
        h.uc.mem_write(IMG, struct.pack("<16I", *range(0x100, 0x110)))
        h.uc.mem_write(PROD_SIG, struct.pack("<16I", *[0x1000 + i for i in range(16)]))
        h.uc.mem_write(DBG_SIG, struct.pack("<16I", *[0x2000 + i for i in range(16)]))
        h.write_u32(PATCH_LOC, patch_loc)
        h.write_u32(PATCH_IDX, patch_idx)
        st = h.call(
            "_nv016965rm",
            GPU, ACR, IMG, PROD_SIG, DBG_SIG, PATCH_LOC,
            stack=(PATCH_IDX, total_bytes, sig_count, max_ver, 0, 0),
        )
        words = list(struct.unpack("<16I", h.uc.mem_read(IMG, 64)))
        return st & 0xFFFFFFFF, words, list(h.events)

    # Prod fuse, sig_count=1, 4 words copied to IMG[2..6].
    st, words, ev = run_sig(False, 0, 1, 16, 0, 8, 0)
    ok(st == STATUS_OK, "_nv016965rm prod status")
    ok(words[2:6] == [0x1000, 0x1001, 0x1002, 0x1003], f"prod sig words={words[2:6]}")
    ok(words[0:2] == [0x100, 0x101] and words[6] == 0x106, "prod sig preserved neighbors")

    # Debug fuse with GP106 sig_ver=0, sig_count=2 -> slot = sig_count - 1 = 1.
    st, words, ev = run_sig(True, 0, 2, 32, 3, 4, 1)
    ok(st == STATUS_OK, "_nv016965rm debug status")
    # sig_size_words = 32 / (4 * 2) = 4; src offset = (patch_idx + slot) * 4 = 8.
    ok(words[1:5] == [0x2008, 0x2009, 0x200A, 0x200B], f"debug sig slot1={words[1:5]}")

    # Non-zero sig_ver <= max_ver -> slot = max_ver - sig_ver = 2.
    st, words, ev = run_sig(False, 1, 3, 48, 3, 0, 0)
    ok(st == STATUS_OK and words[0:4] == [0x1008, 0x1009, 0x100A, 0x100B], f"ver slot2={words[0:4]}")

    # sig_ver > max_ver -> logs diagnostic and uses slot 0.
    st, words, ev = run_sig(False, 5, 2, 32, 3, 0, 0)
    ok(st == STATUS_OK and words[0:4] == [0x1000, 0x1001, 0x1002, 0x1003], "ver>max uses slot 0")
    ok(("log", 0xE766F29, 0x3D91000, 5) in ev, f"ver>max missing log: {ev}")

    # 4 * sig_count > total_bytes -> no words overwritten.
    st, words, _ = run_sig(True, 0, 2, 4, 0, 0, 0)
    ok(st == STATUS_OK and words == list(range(0x100, 0x110)), "too-small sig skips copy")

    # 5. WPR region query (_nv016932rm).
    h.reset()
    ok((h.call("_nv016932rm", GPU, ACR, 0, OUT_OFF) & 0xFFFFFFFF) == STATUS_INVALID_POINTER, "null out_req")
    ok(("assert_tag", 0x374) in h.events, "null out_req tag 0x374")

    h.reset()
    ok((h.call("_nv016932rm", GPU, ACR, OUT_REQ, 0) & 0xFFFFFFFF) == STATUS_INVALID_POINTER, "null out_off")
    ok(("assert_tag", 0x375) in h.events, "null out_off tag 0x375")

    h.reset()
    h.write_u32(OUT_REQ, 0xDEAD)
    h.write_u32(OUT_OFF, 0xBEEF)
    ok((h.call("_nv016932rm", GPU, ACR, OUT_REQ, OUT_OFF) & 0xFFFFFFFF) == STATUS_OBJECT_NOT_FOUND, "empty list")
    ok(h.read_u32(OUT_REQ) == 0 and h.read_u32(OUT_OFF) == 0, "empty list clears outputs")

    # Skip non-matching node, match request_id=1, mode=2, compute addr2 - addr1.
    h.reset()
    node0, node1 = LIST_NODES, LIST_NODES + 0x80
    h.write_u64(ACR + 0x3A8, node0)
    h.write_u64(ACR + 0x3A0, DESC_TABLE)
    h.write_u64(node0 + 0x00, node1)
    h.write_u32(node0 + 0x08, 0)  # non-matching type
    h.write_u64(node1 + 0x00, 0)
    h.write_u32(node1 + 0x08, 1)  # matching type
    h.write_u32(node1 + 0x20, 1)  # request_id == 1
    h.write_u64(node1 + 0x28, 0x2222)
    h.write_u32(node1 + 0x30, 2)  # in {1, 2}
    h.write_u64(DESC_TABLE + 0x38 + 0x18, 0x1111)
    h.state["memdesc_addr"] = {0x1111: 0x100000, 0x2222: 0x102400}
    ok((h.call("_nv016932rm", GPU, ACR, OUT_REQ, OUT_OFF) & 0xFFFFFFFF) == STATUS_OK, "wpr match ok")
    ok(h.read_u32(OUT_REQ) == 1 and h.read_u32(OUT_OFF) == 0x2400, "wpr match values")

    # Matching node with request_id != 1 -> clears outputs and returns 0x2c.
    h.reset()
    h.write_u64(ACR + 0x3A8, node1)
    h.write_u64(ACR + 0x3A0, DESC_TABLE)
    h.write_u32(node1 + 0x08, 1)
    h.write_u32(node1 + 0x20, 2)  # request_id != 1
    h.write_u64(node1 + 0x28, 0x2222)
    h.write_u32(node1 + 0x30, 1)
    h.write_u64(DESC_TABLE + 2 * 0x38 + 0x18, 0x1111)
    h.write_u32(OUT_REQ, 0xDEAD)
    h.write_u32(OUT_OFF, 0xBEEF)
    h.state["memdesc_addr"] = {0x1111: 0x200000, 0x2222: 0x200800}
    ok((h.call("_nv016932rm", GPU, ACR, OUT_REQ, OUT_OFF) & 0xFFFFFFFF) == STATUS_INVALID_STATE, "req!=1 status")
    ok(h.read_u32(OUT_REQ) == 0 and h.read_u32(OUT_OFF) == 0, "req!=1 clears outputs")
    ok(("log", 0xE766F29, 0x3971100, 0) in h.events, f"req!=1 log missing: {h.events}")

    # 6. Falcon loader getter (_nv028502rm).
    # Cached fast path.
    h.reset()
    h.write_u64(GPU + 0x2308, FLCN)
    h.write_u64(FLCN + 0xF78, 0xAAAA)
    h.write_u64(FLCN + 0xF80, 0xBBBB)
    ok((h.call("_nv028502rm", GPU, 0, OUT_HDR, OUT_CODE) & 0xFFFFFFFF) == STATUS_OK, "loader cached ok")
    ok(h.read_u64(OUT_HDR) == 0xAAAA and h.read_u64(OUT_CODE) == 0xBBBB, "loader cached ptrs")
    ok(h.events == [], f"loader cached should not call helpers: {h.events}")

    # Cached code with NULL header logs 0x3e8.
    h.reset()
    h.write_u64(GPU + 0x2308, FLCN)
    h.write_u64(FLCN + 0xF78, 0)
    h.write_u64(FLCN + 0xF80, 0xBBBB)
    h.write_u64(OUT_HDR, 0xDEADBEEFDEADBEEF)
    ok((h.call("_nv028502rm", GPU, 0, OUT_HDR, OUT_CODE) & 0xFFFFFFFF) == STATUS_OK, "loader null hdr ok")
    ok(h.read_u64(OUT_HDR) == 0 and h.read_u64(OUT_CODE) == 0xBBBB, "loader null hdr ptrs")
    ok(("assert_tag", 0x3E8) in h.events, "loader null hdr tag 0x3e8")

    # Uncached happy path: tag 0x12 then tag 0x23.
    h.reset()
    h.write_u64(GPU + 0x2308, FLCN)
    h.write_u64(FLCN + 0x3A0, STUBS["FLCN_3A0"])
    h.state["loader_desc"] = 0x5555
    h.state["fw_records"] = {0x12: 0x6012, 0x23: 0x6023}
    h.state["fw_unpack"] = {0x6012: (STATUS_OK, 0x7012), 0x6023: (STATUS_OK, 0x7023)}
    ok((h.call("_nv028502rm", GPU, 0, OUT_HDR, OUT_CODE) & 0xFFFFFFFF) == STATUS_OK, "loader uncached ok")
    ok(h.read_u64(OUT_HDR) == 0x7012 and h.read_u64(OUT_CODE) == 0x7023, "loader uncached ptrs")
    ok(("fw_find", 0x5555, 0x12) in h.events and ("fw_find", 0x5555, 0x23) in h.events, "loader tags")

    # Uncached tag 0x12 unpack failure -> returns status, skips tag 0x23.
    h.reset()
    h.write_u64(GPU + 0x2308, FLCN)
    h.write_u64(FLCN + 0x3A0, STUBS["FLCN_3A0"])
    h.state["loader_desc"] = 0x5555
    h.state["fw_records"] = {0x12: 0x6012, 0x23: 0x6023}
    h.state["fw_unpack"] = {0x6012: (0x40, 0), 0x6023: (STATUS_OK, 0x7023)}
    ok((h.call("_nv028502rm", GPU, 0, OUT_HDR, OUT_CODE) & 0xFFFFFFFF) == 0x40, "loader 0x12 fail")
    ok(("status_tag", 0x40, 0x3DF) in h.events, "loader 0x12 tag 0x3df")
    ok(("fw_find", 0x5555, 0x23) not in h.events, "loader 0x12 fail skipped 0x23")

    # Uncached tag 0x23 unpack failure -> returns status with tag 0x3e2.
    h.reset()
    h.write_u64(GPU + 0x2308, FLCN)
    h.write_u64(FLCN + 0x3A0, STUBS["FLCN_3A0"])
    h.state["loader_desc"] = 0x5555
    h.state["fw_records"] = {0x12: 0x6012, 0x23: 0x6023}
    h.state["fw_unpack"] = {0x6012: (STATUS_OK, 0x7012), 0x6023: (0x41, 0)}
    ok((h.call("_nv028502rm", GPU, 0, OUT_HDR, OUT_CODE) & 0xFFFFFFFF) == 0x41, "loader 0x23 fail")
    ok(("status_tag", 0x41, 0x3E2) in h.events, "loader 0x23 tag 0x3e2")

    # Uncached tag 0x23 succeeds with NULL code pointer -> logs 0x3e7.
    h.reset()
    h.write_u64(GPU + 0x2308, FLCN)
    h.write_u64(FLCN + 0x3A0, STUBS["FLCN_3A0"])
    h.state["loader_desc"] = 0x5555
    h.state["fw_records"] = {0x12: 0x6012, 0x23: 0x6023}
    h.state["fw_unpack"] = {0x6012: (STATUS_OK, 0x7012), 0x6023: (STATUS_OK, 0)}
    h.write_u64(OUT_CODE, 0xDEADBEEFDEADBEEF)
    ok((h.call("_nv028502rm", GPU, 0, OUT_HDR, OUT_CODE) & 0xFFFFFFFF) == STATUS_OK, "loader null code ok")
    ok(("assert_tag", 0x3E7) in h.events, "loader null code tag 0x3e7")
    ok(h.read_u64(OUT_HDR) == 0x7012 and h.read_u64(OUT_CODE) == 0, "loader null code outputs")

    return passed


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
    passed = run_checks(OracleHarness(binary))
    print(f"PASS: {passed} gp106_acr Unicorn binary oracle checks")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
