#!/usr/bin/env python3
"""Unicorn binary oracle for GP106 SEC2 ACR verification (`gp106_acr_verify.rs`).

SCOPE: Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code
in Unicorn against Python expectations (with stubbed MMIO reads/writes and
stubbed RM callbacks). It does NOT compile or execute Rust source code.

Pinned stock functions executed directly in Unicorn:
  - `_nv016730rm` (`0xa40fb0`, 7,588 B): `OBJACR+0x158` mailbox check. Reads
    `MAILBOX0` (`0x40`) then `MAILBOX1` (`0x44`); returns `0` only when
    `MAILBOX0 == 0`; for `0xb` invokes `[acr+0x1a0]` (`_nv016938rm`) and returns
    `0xffff`; for any other nonzero value (including `0xcafebeef`, `0xffffffff`,
    and `0xbadf0001`) returns `0xffff`.
  - `_nv016938rm` (`0xa42fa0`, 435 B): `OBJACR+0x1a0` secondary `MAILBOX1`
    (`0x44`) read on `0xb`. Logs `0x6840000` and a decoded status location (or
    `0x6ad1000` with the raw value for unmapped codes).
  - `_nv016974rm` (`0xa3c700`, 592 B): WPR region 1 & 2 bounds verifier. Iterates
    `1..=[acr+0x394]`, reads each region through `[acr+0x150]` (`_nv016745rm`),
    resolves expected memdesc bounds via `_nv043721rm`, and returns `0` on full
    match, `0xffff` on mismatch, or the raw nonzero status from `_nv031156rm`.
  - `_nv016745rm` (`0xa400c0`, 537 B) and `_nv016916rm` (`0xa400b0`, 10 B):
    bound at `OBJACR+0x150` / `OBJACR+0x148` so `_nv016974rm` executes end-to-end
    through the real indexed `0x100cd4` register sequence. Full combinatorial
    coverage of `_nv016745rm` remains in `tools/check_gpu_acr_wpr_region_binary.py`.

Fixture-supplied (hooked): `_nv028672rm` (Falcon register read), `_nv053907rm` /
`_nv053912rm` (BAR0 indexed read/write), `_nv031156rm` (WPR check helper),
`_nv043721rm` (memdesc address getter), `_nv054321rm` (region-2 skip predicate),
and diagnostics (`_nv047869rm`, `_nv046745rm`, `_nv046747rm`). No hardware is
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

STATUS_OK = 0x0000
STATUS_ERR_OBJECT_NOT_FOUND = 0x001F
STATUS_ERR_GENERIC = 0xFFFF

MBOX0_OFF = 0x40
MBOX1_OFF = 0x44
SECONDARY_CODE = 0x0B
INDEXED_REG = 0x100CD4
LOG_MOD_ACR = 0x0E5F295A
LOG_MOD_ACR_VERIFY = 0x0E766F29

TEXT, DATA, STACK, STOP = 0x10000000, 0x30000000, 0x40000000, 0x50000000
GPU, ACR, SEC2_WRAP, SEC2_INNER, FLCN = (
    DATA, DATA + 0x4000, DATA + 0x6000, DATA + 0x6200, DATA + 0x7000,
)
DESC_TABLE, MD1, OBJ_1EC0 = DATA + 0x8000, DATA + 0x8400, DATA + 0xA000
DATA_MAP_SIZE = 0x14000
INDIRECT = STOP + 0x100

PINNED_SYMBOLS: dict[str, tuple[int, int]] = {
    "_nv016730rm": (0xA40FB0, 7588),
    "_nv016938rm": (0xA42FA0, 435),
    "_nv016974rm": (0xA3C700, 592),
    "_nv016745rm": (0xA400C0, 537),
    "_nv016916rm": (0xA400B0, 10),
}
ROOTS = tuple(PINNED_SYMBOLS)
HOOKED = (
    "_nv028672rm",
    "_nv053907rm",
    "_nv053912rm",
    "_nv031156rm",
    "_nv043721rm",
    "_nv054321rm",
    "_nv047869rm",
    "_nv046745rm",
    "_nv046747rm",
)

PRIMARY = 0x7FDE80000
ALLOC_BYTES = 0xE0000
WRITE_MASK = 0x1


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
            for name, (exp_addr, exp_size) in PINNED_SYMBOLS.items():
                sym = self.by_name[name]
                check(
                    sym["st_value"] == exp_addr and sym["st_size"] == exp_size,
                    f"{name} mismatch: got ({sym['st_value']:#x}, {sym['st_size']}), "
                    f"expected ({exp_addr:#x}, {exp_size})",
                )

            text = bytearray(elf.get_section_by_name(".text").data())
            text_shndx = elf.get_section_index(".text")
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
                else:
                    raise RuntimeError(f"unsupported relocation section in {name}: {target['st_shndx']}")
                check(kind in (2, 4), f"unsupported reloc type {kind} in {name}")
                check(off + 4 <= start + size, f"reloc out of bounds in {name}: {off:#x}")
                struct.pack_into("<i", text, off, (addr + addend) - (TEXT + off))

        self.uc = Uc(UC_ARCH_X86, UC_MODE_64)
        self.uc.mem_map(TEXT, (len(text) + 0xFFF) & ~0xFFF)
        self.uc.mem_map(DATA, DATA_MAP_SIZE)
        self.uc.mem_map(STACK, 0x10000)
        self.uc.mem_map(STOP, 0x1000)
        self.uc.mem_write(TEXT, bytes(text))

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
            if name == "_nv028672rm":
                reg = args[2] & 0xFFFFFFFF
                queue = self.state.get("mbox_reads", [])
                check(bool(queue), f"unexpected Falcon read reg={reg:#x}")
                ret = queue.pop(0)
                self.events.append(("mbox_read", args[1], reg, ret))
            elif name == "_nv053912rm":
                reg, val = args[3] & 0xFFFFFFFF, args[4] & 0xFFFFFFFF
                self.state["wpr_index"] = val & 0xF
                self.events.append(("wpr_w", reg, val))
            elif name == "_nv053907rm":
                reg = args[3] & 0xFFFFFFFF
                idx = self.state.get("wpr_index", 0)
                data = self.state.get("wpr_data", [0] * 6)
                ret = ((data[idx] & 0x0FFFFFFF) << 4) | idx
                self.events.append(("wpr_r", reg, idx, ret))
            elif name == "_nv031156rm":
                ret = self.state.get("nv031156_status", STATUS_OK)
                self.events.append(("nv031156", ret))
            elif name == "_nv043721rm":
                md, offset = args[0], args[2]
                base = self.state.get("memdesc_base", {}).get(md, 0)
                ret = base + offset
                self.events.append(("memdesc_addr", md, offset, ret))
            elif name == "_nv054321rm":
                ret = 1 if self.state.get("skip_region2") else 0
                self.events.append(("skip_r2", ret))
            elif name == "_nv047869rm":
                loc = args[1] & 0xFFFFFFFF
                arg2 = (args[2] & 0xFFFFFFFF) if (loc & 0xFFFF) else 0
                self.events.append(("log", args[0] & 0xFFFFFFFF, loc, arg2))
            elif name == "_nv046745rm":
                self.events.append(("assert_tag", args[0] & 0xFFFFFFFF))
            elif name == "_nv046747rm":
                self.events.append(("status_tag", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            self._ret(emu, ret)
        return hook

    def sym_addr(self, name: str) -> int:
        return TEXT + self.by_name[name]["st_value"]

    def reset(self) -> None:
        self.uc.mem_write(DATA, b"\x00" * DATA_MAP_SIZE)
        self.events.clear()
        self.state.clear()

    def write_u8(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<B", val))

    def write_u32(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<I", val))

    def write_u64(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<Q", val))

    def call(self, name: str, *args: int) -> int:
        for reg, val in zip(self.arg_regs, args, strict=False):
            self.uc.reg_write(reg, val)
        rsp = STACK + 0xF800
        self.uc.reg_write(self._rsp, rsp)
        self.uc.reg_write(self._rbp, STACK + 0x8000)
        self.uc.mem_write(rsp, struct.pack("<Q", STOP))
        self.uc.emu_start(self.sym_addr(name), STOP, count=200000)
        check(self.uc.reg_read(self._rip) == STOP, f"{name} did not stop cleanly")
        return self.uc.reg_read(self._rax) & 0xFFFFFFFF

    def setup_mailbox(self, mbox_reads: list[int], *, link_flcn: bool = True) -> None:
        self.reset()
        self.write_u8(ACR + 0x380, 1)
        self.write_u64(ACR + 0x1A0, self.sym_addr("_nv016938rm"))
        if link_flcn:
            self.write_u64(GPU + 0x23C8, SEC2_WRAP)
            self.write_u64(SEC2_WRAP + 0x188, SEC2_INNER)
            self.write_u64(SEC2_INNER + 0x18, FLCN)
        self.state["mbox_reads"] = list(mbox_reads)

    def setup_regions(
        self,
        *,
        r1_start: int = PRIMARY,
        r1_end: int = PRIMARY + ALLOC_BYTES - 1,
        r1_third: int = WRITE_MASK,
        r1_fourth: int = WRITE_MASK,
        r2_data: tuple[int, int] = (1, 0),
        r2_third: int = 0,
        r2_fourth: int = 0,
        region_count: int = 2,
        mask_only: bool = False,
        enabled_flag: int = 1,
        check_status: int = STATUS_OK,
        skip_region2: bool = False,
    ) -> None:
        self.reset()
        self.write_u64(GPU + 0x1EC0, OBJ_1EC0)
        self.write_u8(ACR + 0x510, enabled_flag)
        self.write_u8(ACR + 0x392, 1 if mask_only else 0)
        self.write_u32(ACR + 0x394, region_count)
        self.write_u64(ACR + 0x148, self.sym_addr("_nv016916rm"))
        self.write_u64(ACR + 0x150, self.sym_addr("_nv016745rm"))
        self.write_u64(ACR + 0x3A0, DESC_TABLE)

        # Region 1 descriptor (offset 1 * 0x38): expected third, fourth, memdesc.
        r1_desc = DESC_TABLE + 0x38
        self.write_u32(r1_desc + 0x00, WRITE_MASK)
        self.write_u32(r1_desc + 0x04, WRITE_MASK)
        self.write_u64(r1_desc + 0x18, MD1)
        self.write_u64(MD1 + 0x30, ALLOC_BYTES)
        # Region 2 descriptor (offset 2 * 0x38): empty (null memdesc, masks 0).

        data0 = (r1_third & 0xF) | ((r2_third & 0xF) << 4)
        data1 = (r1_fourth & 0xF) | ((r2_fourth & 0xF) << 4)
        self.state["wpr_data"] = [
            data0,
            data1,
            r1_start >> 12,
            (r1_end - 0x1FFFF) >> 12,
            r2_data[0],
            r2_data[1],
        ]
        self.state["memdesc_base"] = {MD1: PRIMARY}
        self.state["nv031156_status"] = check_status
        self.state["skip_region2"] = skip_region2


def run_mailbox_checks(h: OracleHarness) -> int:
    passed = 0

    def ok(cond: bool, msg: str) -> None:
        nonlocal passed
        check(cond, msg)
        passed += 1

    # 1. MAILBOX0 == 0 is the only success path; reads 0x40 then 0x44 once each.
    h.setup_mailbox([0, 0x1234])
    st = h.call("_nv016730rm", GPU, ACR, 1)
    ok(st == STATUS_OK, f"mbox0=0 status={st:#x}")
    ok(
        h.events == [("mbox_read", FLCN, MBOX0_OFF, 0), ("mbox_read", FLCN, MBOX1_OFF, 0x1234)],
        f"mbox0=0 trace={h.events}",
    )

    # 2. MAILBOX0 == 0xb invokes stock _nv016938rm (secondary read of 0x44) and returns 0xffff.
    h.setup_mailbox([SECONDARY_CODE, 0x7, 0x7])
    st = h.call("_nv016730rm", GPU, ACR, 1)
    ok(st == STATUS_ERR_GENERIC, f"mbox0=0xb status={st:#x}")
    ok(
        h.events == [
            ("mbox_read", FLCN, MBOX0_OFF, SECONDARY_CODE),
            ("mbox_read", FLCN, MBOX1_OFF, 0x7),
            ("log", LOG_MOD_ACR, 0x51F0000, 0),
            ("mbox_read", FLCN, MBOX1_OFF, 0x7),
            ("log", LOG_MOD_ACR, 0x6840000, 0),
            ("log", LOG_MOD_ACR, 0x6A00000, 0),
        ],
        f"mbox0=0xb trace={h.events}",
    )

    # 3. MAILBOX0 == 0xb with unmapped secondary MAILBOX1 value (0x99).
    h.setup_mailbox([SECONDARY_CODE, 0x7, 0x99])
    ok(h.call("_nv016730rm", GPU, ACR, 1) == STATUS_ERR_GENERIC, "mbox0=0xb/0x99 status")
    ok(h.events == [
        ("mbox_read", FLCN, MBOX0_OFF, SECONDARY_CODE), ("mbox_read", FLCN, MBOX1_OFF, 0x7),
        ("log", LOG_MOD_ACR, 0x51F0000, 0), ("mbox_read", FLCN, MBOX1_OFF, 0x99),
        ("log", LOG_MOD_ACR, 0x6840000, 0), ("log", LOG_MOD_ACR, 0x6AD1000, 0x99),
    ], f"mbox0=0xb/0x99 trace={h.events}")

    # 4. Nonzero MAILBOX0 values (including Nouveau 0xcafebeef sentinel) do NOT read 0x44 twice.
    for val, final_log in (
        (0xFE, ("log", LOG_MOD_ACR, 0x5E50000, 0)),
        (0x1, ("log", LOG_MOD_ACR, 0x54E0000, 0)),
        (0xCAFEBEEF, ("log", LOG_MOD_ACR, 0x5EC1000, 0xCAFEBEEF)),
    ):
        h.setup_mailbox([val, 0])
        ok(h.call("_nv016730rm", GPU, ACR, 1) == STATUS_ERR_GENERIC, f"mbox0={val:#x} status")
        ok(
            h.events == [
                ("mbox_read", FLCN, MBOX0_OFF, val),
                ("mbox_read", FLCN, MBOX1_OFF, 0),
                ("log", LOG_MOD_ACR, 0x51F0000, 0),
                final_log,
            ],
            f"mbox0={val:#x} trace={h.events}",
        )

    # 5. Stock raw behavior on PRI-fault / bus-loss words (documented by SD-5386).
    for fault in (0xFFFFFFFF, 0xBAD00000, 0xBADF0001):
        h.setup_mailbox([fault, 0])
        ok(h.call("_nv016730rm", GPU, ACR, 1) == STATUS_ERR_GENERIC, f"stock raw mbox0={fault:#x}")
        ok(h.events == [
            ("mbox_read", FLCN, MBOX0_OFF, fault), ("mbox_read", FLCN, MBOX1_OFF, 0),
            ("log", LOG_MOD_ACR, 0x51F0000, 0), ("log", LOG_MOD_ACR, 0x5EC1000, fault),
        ], f"stock raw mbox0={fault:#x} trace={h.events}")

    # Stock returns OK even when MAILBOX1 reads back a fault word if MAILBOX0 == 0.
    h.setup_mailbox([0, 0xFFFFFFFF])
    ok(h.call("_nv016730rm", GPU, ACR, 1) == STATUS_OK, "stock mbox0=0/mbox1=0xffffffff")
    ok(h.events == [
        ("mbox_read", FLCN, MBOX0_OFF, 0), ("mbox_read", FLCN, MBOX1_OFF, 0xFFFFFFFF),
    ], f"stock mbox0=0/mbox1=0xffffffff trace={h.events}")

    # Secondary MAILBOX1 fault word is logged raw and still returns 0xffff.
    h.setup_mailbox([SECONDARY_CODE, 0x7, 0xBADF0002])
    ok(h.call("_nv016730rm", GPU, ACR, 1) == STATUS_ERR_GENERIC, "stock secondary fault status")
    ok(h.events == [
        ("mbox_read", FLCN, MBOX0_OFF, SECONDARY_CODE), ("mbox_read", FLCN, MBOX1_OFF, 0x7),
        ("log", LOG_MOD_ACR, 0x51F0000, 0), ("mbox_read", FLCN, MBOX1_OFF, 0xBADF0002),
        ("log", LOG_MOD_ACR, 0x6840000, 0), ("log", LOG_MOD_ACR, 0x6AD1000, 0xBADF0002),
    ], f"stock secondary fault trace={h.events}")

    # 6. Null SEC2 wrapper and null OBJFLCN return 0x1f before any mailbox read.
    h.setup_mailbox([], link_flcn=False)
    st = h.call("_nv016730rm", GPU, ACR, 1)
    ok(st == STATUS_ERR_OBJECT_NOT_FOUND, f"null wrapper status={st:#x}")
    ok(
        h.events == [("log", LOG_MOD_ACR, 0x4F90000, 0), ("assert_tag", 0x4F9)],
        f"null wrapper trace={h.events}",
    )

    h.setup_mailbox([], link_flcn=False)
    h.write_u64(GPU + 0x23C8, SEC2_WRAP)
    h.write_u64(SEC2_WRAP + 0x188, SEC2_INNER)
    st = h.call("_nv016730rm", GPU, ACR, 1)
    ok(st == STATUS_ERR_OBJECT_NOT_FOUND, f"null flcn status={st:#x}")
    ok(
        h.events == [("log", LOG_MOD_ACR, 0x4FC0000, 0), ("assert_tag", 0x4FC)],
        f"null flcn trace={h.events}",
    )

    # 7. Direct _nv016938rm dispatch table coverage.
    code_map = {
        0x0: 0x6890000, 0x1: 0x68C0000, 0x2: 0x68F0000, 0x3: 0x6920000,
        0x4: 0x6950000, 0x7: 0x6A00000, 0x8: 0x69D0000, 0xC: 0x6A30000,
        0xD: 0x6A60000, 0xF: 0x6980000, 0x10: 0x6A90000,
    }
    for code, expected_loc in code_map.items():
        h.reset()
        h.state["mbox_reads"] = [code]
        h.call("_nv016938rm", GPU, ACR, FLCN)
        ok(
            h.events == [
                ("mbox_read", FLCN, MBOX1_OFF, code),
                ("log", LOG_MOD_ACR, 0x6840000, 0),
                ("log", LOG_MOD_ACR, expected_loc, 0),
            ],
            f"_nv016938rm code={code:#x} trace={h.events}",
        )

    h.reset()
    h.state["mbox_reads"] = [0x55]
    h.call("_nv016938rm", GPU, ACR, FLCN)
    ok(
        h.events == [
            ("mbox_read", FLCN, MBOX1_OFF, 0x55),
            ("log", LOG_MOD_ACR, 0x6840000, 0),
            ("log", LOG_MOD_ACR, 0x6AD1000, 0x55),
        ],
        f"_nv016938rm default trace={h.events}",
    )

    return passed


def run_region_checks(h: OracleHarness) -> int:
    passed = 0

    def ok(cond: bool, msg: str) -> None:
        nonlocal passed
        check(cond, msg)
        passed += 1

    # 1. Happy path: exact end-to-end ordered trace across region 1 and empty region 2.
    h.setup_regions()
    st = h.call("_nv016974rm", GPU, ACR)
    ok(st == STATUS_OK, f"regions happy status={st:#x}")
    expected_full = [
        ("nv031156", 0),
        ("wpr_w", INDEXED_REG, 2), ("wpr_r", INDEXED_REG, 2, (PRIMARY >> 12) << 4 | 2),
        ("wpr_w", INDEXED_REG, 3), ("wpr_r", INDEXED_REG, 3, (((PRIMARY + ALLOC_BYTES - 1 - 0x1FFFF) >> 12) << 4) | 3),
        ("wpr_w", INDEXED_REG, 0), ("wpr_r", INDEXED_REG, 0, (WRITE_MASK << 4) | 0),
        ("wpr_w", INDEXED_REG, 1), ("wpr_r", INDEXED_REG, 1, (WRITE_MASK << 4) | 1),
        ("memdesc_addr", MD1, 0, PRIMARY),
        ("memdesc_addr", MD1, ALLOC_BYTES - 1, PRIMARY + ALLOC_BYTES - 1),
        ("skip_r2", 0),
        ("nv031156", 0),
        ("wpr_w", INDEXED_REG, 4), ("wpr_r", INDEXED_REG, 4, (1 << 4) | 4),
        ("wpr_w", INDEXED_REG, 5), ("wpr_r", INDEXED_REG, 5, 5),
        ("wpr_w", INDEXED_REG, 0), ("wpr_r", INDEXED_REG, 0, (WRITE_MASK << 4) | 0),
        ("wpr_w", INDEXED_REG, 1), ("wpr_r", INDEXED_REG, 1, (WRITE_MASK << 4) | 1),
    ]
    ok(h.events == expected_full, f"regions full trace mismatch:\n{h.events}")

    def region_trace(
        *,
        r1_start: int = PRIMARY,
        r1_end: int = PRIMARY + ALLOC_BYTES - 1,
        r1_third: int = WRITE_MASK,
        r1_fourth: int = WRITE_MASK,
        r2_data: tuple[int, int] = (1, 0),
        r2_third: int = 0,
        r2_fourth: int = 0,
        include_r2: bool = True,
        skip_region2: bool = False,
        trailing: list[tuple] | None = None,
    ) -> list[tuple]:
        data0 = (r1_third & 0xF) | ((r2_third & 0xF) << 4)
        data1 = (r1_fourth & 0xF) | ((r2_fourth & 0xF) << 4)
        events: list[tuple] = [
            ("nv031156", 0),
            ("wpr_w", INDEXED_REG, 2),
            ("wpr_r", INDEXED_REG, 2, ((r1_start >> 12) << 4) | 2),
            ("wpr_w", INDEXED_REG, 3),
            ("wpr_r", INDEXED_REG, 3, (((r1_end - 0x1FFFF) >> 12) << 4) | 3),
            ("wpr_w", INDEXED_REG, 0),
            ("wpr_r", INDEXED_REG, 0, (data0 << 4) | 0),
            ("wpr_w", INDEXED_REG, 1),
            ("wpr_r", INDEXED_REG, 1, (data1 << 4) | 1),
            ("memdesc_addr", MD1, 0, PRIMARY),
            ("memdesc_addr", MD1, ALLOC_BYTES - 1, PRIMARY + ALLOC_BYTES - 1),
        ]
        if include_r2:
            events.append(("skip_r2", 1 if skip_region2 else 0))
            if not skip_region2:
                events.extend([
                    ("nv031156", 0),
                    ("wpr_w", INDEXED_REG, 4),
                    ("wpr_r", INDEXED_REG, 4, (r2_data[0] << 4) | 4),
                    ("wpr_w", INDEXED_REG, 5),
                    ("wpr_r", INDEXED_REG, 5, (r2_data[1] << 4) | 5),
                    ("wpr_w", INDEXED_REG, 0),
                    ("wpr_r", INDEXED_REG, 0, (data0 << 4) | 0),
                    ("wpr_w", INDEXED_REG, 1),
                    ("wpr_r", INDEXED_REG, 1, (data1 << 4) | 1),
                ])
        if trailing:
            events.extend(trailing)
        return events

    # 2. Region 1 mismatches stop before reading region 2.
    mismatches = [
        ("start+0x1000", {"r1_start": PRIMARY + 0x1000}),
        ("end+0x1000", {"r1_end": PRIMARY + ALLOC_BYTES - 1 + 0x1000}),
        ("end-0x1000", {"r1_end": PRIMARY + ALLOC_BYTES - 1 - 0x1000}),
        ("fourth=0", {"r1_fourth": 0}),
    ]
    mismatch_log = [("log", LOG_MOD_ACR_VERIFY, 0x28D1221, 0x12211000)]
    for label, kwargs in mismatches:
        h.setup_regions(**kwargs)
        st = h.call("_nv016974rm", GPU, ACR)
        ok(st == STATUS_ERR_GENERIC, f"r1 {label} status={st:#x}")
        ok(
            h.events == region_trace(**kwargs, include_r2=False, trailing=mismatch_log),
            f"r1 {label} unexpected trace: {h.events}",
        )

    # 3. With acr+0x392 == 0, stock ignores region 1 `third` nibble mismatch.
    h.setup_regions(r1_third=0)
    st = h.call("_nv016974rm", GPU, ACR)
    ok(st == STATUS_OK, f"r1 third ignored when +0x392==0: status={st:#x}")
    ok(h.events == region_trace(r1_third=0), f"r1 third ignored trace={h.events}")

    # 4. Region 2 must read as empty: nonzero start/end, equal (0, 0) -> (0, 0x1ffff), or fourth.
    r2_mismatches = [
        ("start/end", {"r2_data": (0x100, 0x101)}),
        ("zero_start_raised_end", {"r2_data": (0, 1)}),
        ("equal_zero_range", {"r2_data": (0, 0)}),
        ("fourth=1", {"r2_fourth": 1}),
    ]
    for label, kwargs in r2_mismatches:
        h.setup_regions(**kwargs)
        st = h.call("_nv016974rm", GPU, ACR)
        ok(st == STATUS_ERR_GENERIC, f"r2 {label} status={st:#x}")
        ok(
            h.events == region_trace(**kwargs, trailing=mismatch_log),
            f"r2 {label} unexpected trace: {h.events}",
        )

    # 5. Nonzero _nv031156rm status is returned unchanged with no 0x100cd4 accesses.
    for err in (0x11, 0x65, 0xFFFF):
        h.setup_regions(check_status=err)
        ok(h.call("_nv016974rm", GPU, ACR) == err, f"nv031156={err:#x} status")
        ok(h.events == [
            ("nv031156", err), ("log", LOG_MOD_ACR_VERIFY, 0x23D1000, err),
            ("status_tag", err, 0x23D),
        ], f"nv031156={err:#x} trace={h.events}")

    # 6. Region 2 skip predicate (_nv054321rm == 1) skips region 2 read entirely.
    skip_kwargs = {"skip_region2": True, "r2_data": (0x100, 0x200), "r2_fourth": 0xF}
    h.setup_regions(**skip_kwargs)
    ok(h.call("_nv016974rm", GPU, ACR) == STATUS_OK, "skip_r2 status")
    ok(h.events == region_trace(**skip_kwargs), f"skip_r2 trace={h.events}")

    # 7. Mask-only mode (acr+0x392 != 0): ignores start/end, checks third and fourth.
    mask_ok_kwargs = {"r1_start": PRIMARY + 0x2000, "r1_end": PRIMARY + 0x40000}
    h.setup_regions(mask_only=True, **mask_ok_kwargs)
    ok(h.call("_nv016974rm", GPU, ACR) == STATUS_OK, "mask_only ignores bounds status")
    ok(h.events == region_trace(**mask_ok_kwargs), f"mask_only trace={h.events}")

    h.setup_regions(mask_only=True, r1_third=0)
    ok(h.call("_nv016974rm", GPU, ACR) == STATUS_ERR_GENERIC, "mask_only third mismatch")
    ok(
        h.events == region_trace(
            r1_third=0,
            include_r2=False,
            trailing=[("log", LOG_MOD_ACR_VERIFY, 0x25B1111, 0x10000000)],
        ),
        f"mask_only trace={h.events}",
    )

    # 8. acr+0x510 == 0 logs tag 0x21f and continues; region_count == 0 returns OK with no reads.
    h.setup_regions(enabled_flag=0, region_count=0)
    ok(h.call("_nv016974rm", GPU, ACR) == STATUS_OK, "disabled+count0 status")
    ok(h.events == [("log", LOG_MOD_ACR_VERIFY, 0x21F0000, 0), ("assert_tag", 0x21F)],
       f"disabled+count0 trace={h.events}")

    # acr+0x510 == 0 with region_count == 2 logs tag 0x21f then still reads both regions.
    h.setup_regions(enabled_flag=0, region_count=2)
    ok(h.call("_nv016974rm", GPU, ACR) == STATUS_OK, "disabled+count2 status")
    ok(h.events == [("log", LOG_MOD_ACR_VERIFY, 0x21F0000, 0), ("assert_tag", 0x21F)] + expected_full,
       f"disabled+count2 trace={h.events}")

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
    h = OracleHarness(binary)
    passed = run_mailbox_checks(h) + run_region_checks(h)
    print(f"PASS: {passed} gp106_acr_verify Unicorn binary oracle checks")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
