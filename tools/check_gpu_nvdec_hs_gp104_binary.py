#!/usr/bin/env python3
"""Unicorn binary oracle for NVDEC HS Falcon run helpers shared across GP104/GV100.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for the
NVDEC HS Falcon helpers implemented in `src/nvidia/src/gpu/nvdec_hs_run.rs` and
`src/nvidia/src/gpu/nvdec_hs_inputs.rs`:
  - `_nv045156rm`: `vpr_index` (`0x100cd0` write/poll; `gpu+0x915`/`0x918` guard;
    shift `>> 4` for indices 0/1/4+ and mask `& ~0xf` for indices 2/3).
  - `_nv044833rm`: `vpr_info` (indices 0, 1, 2 -> `start`, `end`, `enabled`).
  - `_nv044493rm`: MemorySystem+dc8 (`0x1180fc` bits [24:20] <= 6 -> `+0x8cc5=1`).
  - `_nv045387rm` / `_nv045113rm`: MemorySystem+cc0 (`1`) and +c88 (`0x3567e0`).
  - `_nv045392rm`: MemorySystem+cb0 (`0x1180fc` bits [24:20] > 6).
  - `_nv044383rm`: `vpr_range_write` (`0x100cd8` with null/zero-size/active alloc).
  - `_nv046934rm` / `_nv046969rm` / `_nv046979rm`: NVDEC bases (`0x84000`/`0x84600`),
    tag selector (`0x21644` bit 0 clear), and `MAILBOX0` (`+0x40`) readback.
  - `_nv018230rm` / `_nv018224rm` / `_nv018227rm`: bundle getters (`+260/+270/+268`).
  - `_nv055400rm`: `scrub_done` (`DMACTL +0x10c & 6 == 0`).
  - `_nv028445rm`: `base2+0x24 |= 0x80` RMW followed by `DMACTL = 0` write.
  - `_nv028484rm`: `HWCFG1 +0x12c` decode into `byte_3a0/5d5/3ab/5d4`.
  - `_nv028574rm`: `falcon_slot_220` (pre-load reset dispatch / post-load LSFM check).
  - `_nv028764rm`: Falcon start (`CPUCTL_ALIAS +0x130` vs `CPUCTL +0x100` gate).
  - `_nv028782rm`: `wait_halt_for` (`CPUCTL & 0x10`, line `0x76`, break on `0x65`).
  - `_nv046468rm`: OBJBSP+1c8 engine constructor (descriptor & registry keys).

Fixture-supplied (hooked): BAR0 R/W (`_nv053907rm`, `_nv053912rm`), Falcon register
R/W (`_nv028672rm`, `_nv028674rm`), timeout services (`_nv059509rm`, `_nv059505rm`,
`_nv049819rm`), diagnostics (`_nv047869rm`, `_nv046745rm`), `_nv043721rm`
(allocation address), `_nv043190rm` (LSFM query), `_nv049786rm` (registry read),
`_nv028412rm` (Falcon configure), and Falcon/sub-object vtable stubs.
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

NVDEC_BASE = 0x84000
NVDEC_BASE2 = 0x84600
NVDEC_ENGINE = 0x8F99E100
HALT_TIMEOUT_US = 0x3567E0
HALT_CHECK_LINE = 0x76
STATUS_OK, STATUS_TIMEOUT, STATUS_NOT_SUPPORTED = 0x00, 0x65, 0x56

VPR_INDEX, VPR_RANGE = 0x100CD0, 0x100CD8
REG_1180FC, REG_21644 = 0x1180FC, 0x21644
MAILBOX0, CPUCTL, DMACTL, HWCFG1, CPUCTL_ALIAS = 0x40, 0x100, 0x10C, 0x12C, 0x130
BASE2_24 = 0x24
CPUCTL_STARTCPU, CPUCTL_HALTED, CPUCTL_ALIAS_EN = 0x02, 0x10, 0x40

TEXT, RODATA, DATA, STACK, STOP, OTHER = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000,
)
GPU, MEMSYS, NVDEC, IFACE, FLCN, ALLOC = (DATA + i * 0x10000 for i in range(6))
SUBOBJ, SUBVT, OUTBUF = DATA + 0x60000, DATA + 0x61000, DATA + 0x62000
INDIRECT, SUBVT_18, FLCN_128, FLCN_1D0 = (
    STOP + 0x100, STOP + 0x200, STOP + 0x300, STOP + 0x400,
)

# Two STB_LOCAL symbols share the name `_nv055400rm` in 580.178.04
# (`0x574bd0` reads DMACTL +0x10c; `0x5823f0` reads +0xf4).
PINNED_ADDRS = {"_nv055400rm": 0x574BD0}

ROOTS = (
    "_nv045156rm", "_nv044833rm", "_nv044493rm", "_nv045387rm", "_nv045113rm",
    "_nv045392rm", "_nv044383rm", "_nv046934rm", "_nv046969rm", "_nv046979rm",
    "_nv018230rm", "_nv018224rm", "_nv018227rm", "_nv055400rm", "_nv028445rm",
    "_nv028484rm", "_nv028574rm", "_nv028764rm", "_nv028782rm", "_nv046468rm",
)
HOOKED = (
    "_nv053907rm", "_nv053912rm", "_nv028672rm", "_nv028674rm",
    "_nv059509rm", "_nv059505rm", "_nv049819rm", "_nv047869rm", "_nv046745rm",
    "_nv043721rm", "_nv043190rm", "_nv049786rm", "_nv028412rm",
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

        self._rax, self._rbp, self._rip, self._rsp = UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RIP, UC_X86_REG_RSP
        self.arg_regs = (UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX, UC_X86_REG_RCX, UC_X86_REG_R8, UC_X86_REG_R9)

        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            symbols = list(elf.get_section_by_name(".symtab").iter_symbols())
            self.by_name = {
                s.name: s for s in symbols
                if s.name and (s.name not in PINNED_ADDRS or s["st_value"] == PINNED_ADDRS[s.name])
            }
            text = bytearray(elf.get_section_by_name(".text").data())
            self.rodata = elf.get_section_by_name(".rodata").data()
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
        entries = {start: (start, size, name) for start, size, name in starts}

        def other_addr(sym) -> int:
            sec = sym["st_shndx"]
            return OTHER + ((sec if isinstance(sec, int) else 0xFF) << 24) + sym["st_value"]

        # Key by (st_value, st_size, name) so duplicate STB_LOCAL names cannot alias.
        executed: set[tuple[int, int, str]] = set()
        pending = [
            (self.by_name[n]["st_value"], self.by_name[n]["st_size"], n) for n in ROOTS
        ]
        while pending:
            entry_key = pending.pop()
            start, size, name = entry_key
            if entry_key in executed or name in HOOKED:
                continue
            executed.add(entry_key)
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
                        if callee and callee[2] not in HOOKED:
                            pending.append(callee)
                value = address + addend
                if kind in (2, 4):
                    value -= TEXT + off
                elif kind != 11:
                    raise RuntimeError(f"unsupported relocation kind {kind} in {name}+{off - start:#x}")
                if not (-0x80000000 <= value <= 0x7FFFFFFF):
                    raise RuntimeError(
                        f"relocation value {value:#x} out of int32 range in {name}+{off - start:#x}"
                    )
                struct.pack_into("<i", text, off, value)

        self.cpu = Uc(UC_ARCH_X86, UC_MODE_64)
        for addr, size in (
            (TEXT, (len(text) + 4095) & ~4095),
            (RODATA, (len(self.rodata) + 4095) & ~4095),
            (DATA, 0x80000),
            (STACK, 0x10000),
            (STOP, 0x1000),
        ):
            self.cpu.mem_map(addr, size)
        self.cpu.mem_write(TEXT, bytes(text))
        self.cpu.mem_write(RODATA, self.rodata)
        self.hooks = {TEXT + self.by_name[name]["st_value"]: name for name in HOOKED}
        self.hooks.update({SUBVT_18: "SUBVT_18", FLCN_128: "FLCN_128", FLCN_1D0: "FLCN_1D0"})
        self.cpu.hook_add(UC_HOOK_CODE, lambda emu, _a, _s, _u: emu.reg_write(self._rip, emu.reg_read(self._rax)), begin=INDIRECT, end=INDIRECT)
        self.cpu.hook_add(UC_HOOK_CODE, self._on_code)
        self.state: dict = {}
        self.reset_state()

    def reset_state(self) -> None:
        self.state = {
            "bar0": {}, "bar0_reads": [], "bar0_writes": [], "bar0_read_seq": [],
            "flcn_reads": [], "flcn_writes": [], "diag": [], "asserts": [],
            "alloc_calls": [], "alloc_map": {}, "lsfm_managed": False,
            "flcn_128_calls": [], "flcn_1d0": True, "subvt_18_val": 0,
            "timeout_start": None, "timeout_checks": [], "timeout_seq": [],
            "reg_values": {}, "reg_reads": [], "flcn_cfg_calls": [],
        }
        self.cpu.mem_write(DATA, b"\x00" * 0x80000)

    def _ret(self, value: int = 0) -> None:
        sp = self.cpu.reg_read(self._rsp)
        ret = struct.unpack("<Q", self.cpu.mem_read(sp, 8))[0]
        self.cpu.reg_write(self._rsp, sp + 8)
        self.cpu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        self.cpu.reg_write(self._rip, ret)

    def _cstr(self, addr: int) -> str:
        raw = self.rodata[addr - RODATA : addr - RODATA + 64]
        return raw.split(b"\x00", 1)[0].decode("ascii", errors="replace")

    def _read_bar0(self, reg: int) -> int:
        reg &= 0xFFFFFFFF
        self.state["bar0_reads"].append(reg)
        seq = self.state["bar0_read_seq"]
        if seq:
            return seq.pop(0) & 0xFFFFFFFF
        return self.state["bar0"].get(reg, 0) & 0xFFFFFFFF

    def _on_code(self, _uc, addr: int, _size: int, _data) -> None:
        name = self.hooks.get(addr)
        if name is None:
            return
        args = [self.cpu.reg_read(r) for r in self.arg_regs]
        ret = 0
        if name == "_nv053907rm":
            ret = self._read_bar0(args[3])
        elif name == "_nv053912rm":
            self.state["bar0_writes"].append((args[3] & 0xFFFFFFFF, args[4] & 0xFFFFFFFF))
        elif name == "_nv028672rm":
            off = args[2] & 0xFFFFFFFF
            self.state["flcn_reads"].append(off)
            ret = self._read_bar0(self.read_u32(FLCN + 0x548) + off)
        elif name == "_nv028674rm":
            off, val = args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF
            self.state["flcn_writes"].append((off, val))
        elif name == "_nv059509rm":
            self.state["timeout_start"] = (args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF)
        elif name == "_nv059505rm":
            self.state["timeout_checks"].append(args[2] & 0xFFFFFFFF)
            seq = self.state["timeout_seq"]
            ret = seq.pop(0) if seq else STATUS_OK
        elif name == "_nv049819rm":
            pass
        elif name == "_nv047869rm":
            self.state["diag"].append((args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
        elif name == "_nv046745rm":
            self.state["asserts"].append(args[0] & 0xFFFFFFFF)
        elif name == "_nv043721rm":
            key = (args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFFFFFFFFFF)
            self.state["alloc_calls"].append(key)
            ret = self.state["alloc_map"].get(key, 0)
        elif name == "_nv043190rm":
            ret = 1 if self.state["lsfm_managed"] else 0
        elif name == "_nv049786rm":
            key = self._cstr(args[1])
            self.state["reg_reads"].append(key)
            if key in self.state["reg_values"]:
                self.write_u32(args[2], self.state["reg_values"][key])
                ret = 0
            else:
                ret = 1
        elif name == "_nv028412rm":
            self.state["flcn_cfg_calls"].append((args[0], args[1]))
        elif name == "SUBVT_18":
            ret = self.state["subvt_18_val"]
        elif name == "FLCN_128":
            self.state["flcn_128_calls"].append(args[2] & 0xFFFFFFFF)
        elif name == "FLCN_1D0":
            ret = 1 if self.state["flcn_1d0"] else 0
        self._ret(ret)

    def write_u8(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, bytes([val & 0xFF]))

    def write_u32(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def write_u64(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))

    def read_u8(self, addr: int) -> int:
        return self.cpu.mem_read(addr, 1)[0]

    def read_u32(self, addr: int) -> int:
        return struct.unpack("<I", self.cpu.mem_read(addr, 4))[0]

    def read_u64(self, addr: int) -> int:
        return struct.unpack("<Q", self.cpu.mem_read(addr, 8))[0]

    def call(self, symbol: str, *args: int, ret64: bool = False) -> int:
        for reg in self.arg_regs:
            self.cpu.reg_write(reg, 0)
        for reg, val in zip(self.arg_regs, args):
            self.cpu.reg_write(reg, val & 0xFFFFFFFFFFFFFFFF)
        sp = STACK + 0xF000
        self.cpu.mem_write(sp, struct.pack("<Q", STOP))
        self.cpu.reg_write(self._rsp, sp)
        self.cpu.reg_write(self._rbp, STACK + 0xD000)
        self.cpu.reg_write(self._rax, 0)
        entry = TEXT + self.by_name[symbol]["st_value"]
        self.cpu.emu_start(entry, STOP, count=200000)
        rip = self.cpu.reg_read(self._rip)
        if rip != STOP:
            raise RuntimeError(f"{symbol} did not return to STOP (rip={rip:#x})")
        val = self.cpu.reg_read(self._rax)
        return val if ret64 else (val & 0xFFFFFFFF)


def run_checks(binary_path: Path) -> int:
    h = OracleHarness(binary_path)
    passed = 0
    failed = 0

    def check(label: str, cond: bool, detail: str = "") -> None:
        nonlocal passed, failed
        if cond:
            passed += 1
        else:
            failed += 1
            suffix = f" ({detail})" if detail else ""
            print(f"FAIL: {label}{suffix}", file=sys.stderr)

    # 1. _nv045156rm: vpr_index guards, polling, and index-dependent decode
    h.reset_state()
    check("vpr_index_null_gpu", h.call("_nv045156rm", 0, 0) == 0 and h.state["asserts"] == [0xAE])
    h.reset_state()
    check("vpr_index_915_clear", h.call("_nv045156rm", GPU, 0) == 0 and h.state["bar0_writes"] == [])
    h.reset_state()
    h.write_u8(GPU + 0x915, 1)
    h.write_u8(GPU + 0x918, 1)
    check("vpr_index_918_set", h.call("_nv045156rm", GPU, 0) == 0 and h.state["bar0_writes"] == [])
    # Indices 0..=3 are the only values that can match `val & 3`.
    for idx, raw, want in ((0, 0xABCD_1230, 0x0ABC_D123), (1, 0x1234_5671, 0x0123_4567), (2, 0x32, 0x30), (3, 0xFFFF_FFF3, 0xFFFF_FFF0)):
        h.reset_state()
        h.write_u8(GPU + 0x915, 1)
        h.state["bar0"] = {VPR_INDEX: raw}
        val = h.call("_nv045156rm", GPU, idx)
        check(f"vpr_index_decode_{idx}", val == want and h.state["bar0_writes"] == [(VPR_INDEX, idx)],
              f"got={val:#x} want={want:#x}")

    h.reset_state()
    h.write_u8(GPU + 0x915, 1)
    h.state["bar0_read_seq"] = [0x0000_0001, 0x0000_0020]
    val = h.call("_nv045156rm", GPU, 0)
    check("vpr_index_poll_retry", val == 2 and h.state["bar0_writes"] == [(VPR_INDEX, 0), (VPR_INDEX, 0)])

    # 2. _nv044833rm: vpr_info (indices 0, 1, 2)
    h.reset_state()
    h.write_u8(GPU + 0x915, 1)
    h.state["bar0_read_seq"] = [0x0001_2340, 0x0005_6781, 0x0000_0012]
    rc = h.call("_nv044833rm", GPU, MEMSYS, OUTBUF)
    check(
        "vpr_info_enabled",
        rc == STATUS_OK
        and h.read_u8(OUTBUF) == 1
        and h.read_u64(OUTBUF + 0x08) == (0x1234 << 12)
        and h.read_u64(OUTBUF + 0x10) == ((0x5678 << 12) | 0xFFFFF)
        and h.state["bar0_writes"] == [(VPR_INDEX, 0), (VPR_INDEX, 1), (VPR_INDEX, 2)],
    )
    h.reset_state()
    rc = h.call("_nv044833rm", GPU, MEMSYS, OUTBUF)
    check("vpr_info_915_clear", rc == STATUS_OK and h.read_u8(OUTBUF) == 0
          and h.read_u64(OUTBUF + 0x08) == 0 and h.read_u64(OUTBUF + 0x10) == 0xFFFFF)

    # 3. _nv044493rm: MemorySystem+dc8 sets byte_8cc5 when bits [24:20] <= 6
    for field, init, want in ((0, 0, 1), (6, 0, 1), (7, 0, 0), (7, 1, 1), (0x1F, 0, 0)):
        h.reset_state()
        h.write_u8(MEMSYS + 0x8CC5, init)
        h.state["bar0"] = {REG_1180FC: field << 20}
        h.call("_nv044493rm", GPU, MEMSYS)
        check(f"memsys_dc8_{field}_{init}", h.read_u8(MEMSYS + 0x8CC5) == want and h.state["bar0_reads"] == [REG_1180FC])

    # 4. _nv045387rm / _nv045113rm / _nv045392rm
    h.reset_state()
    check("memsys_cc0_one", h.call("_nv045387rm", GPU, MEMSYS) == 1)
    h.reset_state()
    check("memsys_c88_timeout", h.call("_nv045113rm", GPU, MEMSYS) == HALT_TIMEOUT_US)
    for field, want in ((0, 0), (6, 0), (7, 1), (0x1F, 1)):
        h.reset_state()
        h.state["bar0"] = {REG_1180FC: (field << 20) | 0x000F_FFFF}
        check(f"memsys_cb0_{field}", h.call("_nv045392rm", GPU, MEMSYS) == want)

    # 5. _nv044383rm: vpr_range_write (null, zero-size, active with >32-bit qword_4080)
    h.reset_state()
    h.write_u64(MEMSYS + 0x4080, 0x0000_0001_0000_0005)
    rc = h.call("_nv044383rm", GPU, MEMSYS)
    check("vpr_range_null_alloc", rc == STATUS_OK and h.state["bar0_writes"] == [
        (VPR_RANGE, 0xA2), (VPR_RANGE, 0x203),
    ], repr(h.state["bar0_writes"]))

    # Stock calls _nv043721rm(alloc, 1, 0) and (alloc, 1, -1) before checking bytes==0;
    # Rust nvdec_hs_run::vpr_range_write filters bytes!=0 before reading VprAllocation.
    h.reset_state()
    h.write_u64(MEMSYS + 0x4070, ALLOC)
    h.write_u64(ALLOC + 0x30, 0)
    h.write_u64(MEMSYS + 0x4080, 3)
    rc = h.call("_nv044383rm", GPU, MEMSYS)
    check("vpr_range_zero_bytes", rc == STATUS_OK
          and h.state["alloc_calls"] == [(1, 0), (1, 0xFFFFFFFFFFFFFFFF)]
          and h.state["bar0_writes"] == [(VPR_RANGE, 0x62), (VPR_RANGE, 0x03)])

    h.reset_state()
    h.write_u64(MEMSYS + 0x4070, ALLOC)
    h.write_u64(ALLOC + 0x30, 0x200000)
    h.write_u64(MEMSYS + 0x4080, 0x0000_0001_0000_0005)
    h.state["alloc_map"] = {(1, 0): 0x1000_0000, (1, 0x1FFFFF): 0x101F_FFFF}
    rc = h.call("_nv044383rm", GPU, MEMSYS)
    check("vpr_range_active_alloc", rc == STATUS_OK and h.state["bar0_writes"] == [
        (VPR_RANGE, 0x0010_0000), (VPR_RANGE, 0x0010_1FF1), (VPR_RANGE, 0xB2), (VPR_RANGE, 0x203),
    ], repr(h.state["bar0_writes"]))

    # 6. _nv046934rm / _nv046969rm / _nv046979rm
    h.reset_state()
    h.call("_nv046934rm", GPU, NVDEC, OUTBUF)
    check("nvdec_3c8_bases", h.read_u8(OUTBUF) == 1
          and h.read_u32(OUTBUF + 0x04) == NVDEC_BASE
          and h.read_u32(OUTBUF + 0x0C) == NVDEC_BASE2)
    for raw, want in ((0, 1), (1, 0), (0xFE, 1), (0xFF, 0)):
        h.reset_state()
        h.state["bar0"] = {REG_21644: raw}
        check(f"nvdec_3d8_{raw:#x}", h.call("_nv046969rm", GPU, NVDEC) == want)
    h.reset_state()
    h.write_u64(NVDEC + 0x1A0, IFACE)
    h.write_u64(IFACE + 0x18, FLCN)
    h.write_u32(FLCN + 0x548, NVDEC_BASE)
    h.state["bar0"] = {NVDEC_BASE + MAILBOX0: 0xCAFE_BABE}
    check("nvdec_238_mailbox0", h.call("_nv046979rm", GPU, NVDEC) == 0xCAFE_BABE
          and h.state["flcn_reads"] == [MAILBOX0])

    # 7. _nv018230rm / _nv018224rm / _nv018227rm: bundle getters
    h.reset_state()
    check("bundle_260_ptr", h.call("_nv018230rm", GPU, NVDEC, ret64=True) == RODATA + 0x29850)
    h.reset_state()
    check("bundle_270_ptr", h.call("_nv018224rm", GPU, NVDEC, ret64=True) == RODATA + 0x29588)
    h.reset_state()
    check("bundle_268_null", h.call("_nv018227rm", GPU, NVDEC, ret64=True) == 0)

    # 8. _nv055400rm: scrub_done (DMACTL & 6 == 0, NvBool returned in %al)
    for raw, want in ((0, 1), (1, 1), (2, 0), (4, 0), (6, 0), (0xF9, 1)):
        h.reset_state()
        h.write_u32(FLCN + 0x548, NVDEC_BASE)
        h.state["bar0"] = {NVDEC_BASE + DMACTL: raw}
        check(f"scrub_done_{raw:#x}", (h.call("_nv055400rm", GPU, FLCN) & 0xFF) == want
              and h.state["flcn_reads"] == [DMACTL])

    # 9. _nv028445rm: base2+0x24 |= 0x80 RMW + DMACTL = 0 write
    h.reset_state()
    h.write_u32(FLCN + 0x548, NVDEC_BASE)
    h.write_u32(FLCN + 0x550, NVDEC_BASE2)
    h.state["bar0"] = {NVDEC_BASE2 + BASE2_24: 0x15}
    rc = h.call("_nv028445rm", GPU, FLCN)
    check("falcon_28445_rmw", rc == STATUS_OK
          and h.state["bar0_reads"] == [NVDEC_BASE2 + BASE2_24]
          and h.state["bar0_writes"] == [(NVDEC_BASE2 + BASE2_24, 0x95), (NVDEC_BASE + DMACTL, 0)])

    # 10. _nv028484rm: HWCFG1 decode (byte_3a0 sticky when bits [5:4]==3)
    for cfg, init_3a0, sub_ret, want_3a0, want_5d5, want_3ab in (
        (0x4000_0030, 0, 0x7A, 1, 3, 1),
        (0x0000_0020, 0, 0x12, 0, 2, 0),
        (0x0000_0010, 1, 0x05, 1, 1, 0),
    ):
        h.reset_state()
        h.write_u32(FLCN + 0x548, NVDEC_BASE)
        h.write_u8(FLCN + 0x3A0, init_3a0)
        h.write_u64(FLCN + 0x5D8, SUBOBJ)
        h.write_u64(SUBOBJ, SUBVT)
        h.write_u64(SUBVT + 0x18, SUBVT_18)
        h.state["bar0"] = {NVDEC_BASE + HWCFG1: cfg}
        h.state["subvt_18_val"] = sub_ret
        h.call("_nv028484rm", GPU, FLCN)
        check(
            f"hwcfg1_{cfg:#x}_{init_3a0}",
            h.read_u8(FLCN + 0x3A0) == want_3a0
            and h.read_u8(FLCN + 0x5D5) == want_5d5
            and h.read_u8(FLCN + 0x3AB) == want_3ab
            and h.read_u8(FLCN + 0x5D4) == sub_ret,
        )

    # 11. _nv028574rm: falcon_slot_220 (after=0, after=1 unmanaged, after=1 LSFM)
    h.reset_state()
    h.write_u8(FLCN + 0x583, 1)
    h.write_u8(FLCN + 0x3A7, 1)
    h.write_u64(FLCN + 0x128, FLCN_128)
    rc = h.call("_nv028574rm", GPU, FLCN, 0)
    check("slot_220_before", rc == STATUS_OK and h.read_u8(FLCN + 0x583) == 0
          and h.read_u8(FLCN + 0x3A5) == 1 and h.read_u8(FLCN + 0x3A7) == 0
          and h.state["flcn_128_calls"] == [1])

    h.reset_state()
    h.write_u8(FLCN + 0x3A5, 1)
    h.state["lsfm_managed"] = False
    rc = h.call("_nv028574rm", GPU, FLCN, 1)
    check("slot_220_after_ok", rc == STATUS_OK and h.read_u8(FLCN + 0x3A7) == 1
          and h.read_u8(FLCN + 0x3A5) == 0)

    h.reset_state()
    h.state["lsfm_managed"] = True
    rc = h.call("_nv028574rm", GPU, FLCN, 1)
    check("slot_220_after_lsfm", rc == STATUS_NOT_SUPPORTED and len(h.state["diag"]) == 1)

    # 12. _nv028764rm: Falcon start (ALIAS_EN vs direct CPUCTL & +0x1d0 gate)
    for cpuctl, gate, want in (
        (CPUCTL_ALIAS_EN, False, [(CPUCTL_ALIAS, CPUCTL_STARTCPU)]),
        (0, True, [(CPUCTL, CPUCTL_STARTCPU)]),
        (0, False, []),
    ):
        h.reset_state()
        h.write_u32(FLCN + 0x548, NVDEC_BASE)
        h.write_u64(FLCN + 0x1D0, FLCN_1D0)
        h.state["flcn_1d0"] = gate
        h.state["bar0"] = {NVDEC_BASE + CPUCTL: cpuctl}
        h.call("_nv028764rm", GPU, FLCN)
        check(f"start_{cpuctl:#x}_{int(gate)}", h.state["flcn_writes"] == want,
              repr(h.state["flcn_writes"]))

    # 13. _nv028782rm: wait_halt_for
    h.reset_state()
    h.write_u32(FLCN + 0x548, NVDEC_BASE)
    h.state["bar0"] = {NVDEC_BASE + CPUCTL: CPUCTL_HALTED}
    rc = h.call("_nv028782rm", GPU, FLCN, HALT_TIMEOUT_US, 4)
    check("wait_halt_immediate", rc == STATUS_OK
          and h.state["timeout_start"] == (HALT_TIMEOUT_US, 4)
          and h.state["timeout_checks"] == [])

    h.reset_state()
    h.write_u32(FLCN + 0x548, NVDEC_BASE)
    h.state["bar0_read_seq"] = [0, CPUCTL_HALTED]
    h.state["timeout_seq"] = [0x42]
    rc = h.call("_nv028782rm", GPU, FLCN, HALT_TIMEOUT_US, 4)
    check("wait_halt_non_timeout_sticky", rc == 0x42 and h.state["timeout_checks"] == [HALT_CHECK_LINE])

    h.reset_state()
    h.write_u32(FLCN + 0x548, NVDEC_BASE)
    h.state["bar0"] = {NVDEC_BASE + CPUCTL: 0}
    h.state["timeout_seq"] = [STATUS_TIMEOUT]
    rc = h.call("_nv028782rm", GPU, FLCN, HALT_TIMEOUT_US, 4)
    check("wait_halt_timeout", rc == STATUS_TIMEOUT and len(h.state["diag"]) == 1)

    # 14. _nv046468rm: OBJBSP+1c8 engine constructor
    h.reset_state()
    h.write_u64(NVDEC + 0x1A0, IFACE)
    h.write_u64(IFACE + 0x18, FLCN)
    h.write_u32(NVDEC + 0x4A0, 1)
    h.write_u8(NVDEC + 0xFB, 1)
    h.state["reg_values"] = {
        "RmDisableBsp": 1, "RmDisableBspLoad": 2, "RMForceNvdecUcodeEncryption": 5,
    }
    rc = h.call("_nv046468rm", GPU, NVDEC)
    check(
        "engine_construct_reg_keys",
        rc == STATUS_OK
        and h.state["reg_reads"] == ["RmDisableBsp", "RmDisableBspLoad", "RMForceNvdecUcodeEncryption"]
        and h.read_u32(FLCN + 0x5EC) == (NVDEC_ENGINE | 1)
        and h.read_u32(FLCN + 0x57C) == 0x0F
        and h.read_u8(NVDEC + 0x50) == 1
        and h.read_u8(NVDEC + 0x420) == 0
        and h.read_u8(NVDEC + 0x421) == 1
        and h.read_u8(FLCN + 0x3A2) == 1
        and h.state["flcn_cfg_calls"] == [(GPU, FLCN)],
    )

    print(f"GP104/GV100 NVDEC HS binary oracle: {passed}/{passed + failed} checks passed")
    return 0 if failed == 0 else 1


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--binary", type=Path, default=None, help="Path to stock 580.178.04 nv-kernel.o_binary.")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 if nv-kernel.o_binary is absent.")
    args = parser.parse_args()
    binary_path = args.binary if args.binary is not None else resolve_580_binary()
    if not binary_path.is_file():
        msg = f"reference 580.178.04 binary not found: {binary_path}"
        if args.skip_if_missing and args.binary is None:
            print(f"SKIP: {msg}")
            return 0
        print(f"ERROR: {msg}", file=sys.stderr)
        return 1
    verify_580_binary(binary_path, REFERENCE_580_SHA256)
    return run_checks(binary_path)


if __name__ == "__main__":
    raise SystemExit(main())
