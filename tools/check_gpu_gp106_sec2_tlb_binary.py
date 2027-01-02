#!/usr/bin/env python3
"""Unicorn binary oracle for GP106 SEC2 TLB invalidate/flush helpers.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code in
Unicorn against Python expectations (with stubbed BAR0 MMIO and callbacks).
It does NOT compile or execute Rust source code.

Pinned stock ELF functions verified against `.symtab`:
  - `_nv049819rm` (0xd5fda0, 0x0005 bytes): empty spin-loop stub (`endbr64; ret`),
    executed natively inside `_nv018613rm` and directly.
  - `_nv018613rm` (0x1372e0, 0x0233 bytes): FB/UFLUSH (`0x70000 = 1`, poll
    `& 3 == 0` before checking previous `0x65`, non-`0x65` status continuation,
    timeout double-read + `[gpu+0x1a0]` diagnostic log while still returning
    `0x65`, guard bits at `+0x915/+0x917/+0x918/+0x91e/+0x926`, and raw
    PRI/bus-loss behavior).
  - `_nv040843rm` (0x5a7690, 0x035f bytes): GVASPACE TLB invalidate (early guards,
    `timeout_start(0, 0x105)`, `+0x160` request, VID/SYS/null root flags,
    `0x100`/mode=1 gating on `+0x178`, `+0x180` accepting `OK` and `0x56`,
    `+0x168` finish, and `_nv039553rm` post-flush loop with `0x65` stop).
  - `_nv034591rm` (0x044a80, 0x01f0 bytes): VASpace invalidate wrapper
    (GPU bitmask check at `+0x48`, `_nv060473rm`/`_nv060459rm` PASID gating,
    `[vaspace+0xb9] & 0x80` update-type selection, and single/dual root calls
    into native `_nv040843rm`).
  - `_nv026124rm` (0x44c810, 0x11f8 bytes): full function has 17 indirect calls
    and ~20 direct callees, so this oracle executes the pinned ordinary mapping
    tail directly at `_nv026124rm+0x407` (0x44cc17..0x44cc5a) to verify that
    `KernelBus+0x4a8(gpu, kbus, 3)` precedes `GVASPACE+0x1d8(gvaspace, gpu, mode)`
    and both return statuses are ignored in favor of `r15d`.

Fixture-hooked (not executed as native code):
  - `_nv059492rm`, `_nv059509rm`, `_nv059505rm` (timer/timeout helpers),
  - `_nv053907rm`, `_nv053912rm` (BAR0 MMIO read/write),
  - `_nv031390rm`, `_nv052705rm` (GPU helper / memset),
  - `_nv034577rm`, `_nv060473rm`, `_nv060459rm`, `_nv046244rm` (VASpace lookups),
  - `_nv043705rm`, `_nv043717rm`, `_nv043721rm` (memdesc aperture/address),
  - `_nv030741rm`, `_nv030693rm`, `_nv039553rm` (HUBMMU/post-flush helpers),
  - `_nv047869rm`, `_nv046745rm`, `_nv046747rm`, `_nv046764rm` (diagnostics).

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

STATUS_OK, STATUS_ERR_GENERIC, STATUS_NOT_SUPPORTED, STATUS_TIMEOUT = 0x00, 0x10, 0x56, 0x65
ERR_PRI_FAULT, ERR_BUS_LOSS = 0xBADF1000, 0xFFFFFFFF
REG_UFLUSH, TAIL_OFFSET_IN_026124 = 0x70000, 0x407  # 0x44cc17

PINNED_SYMBOLS = {
    "_nv049819rm": (0xD5FDA0, 0x0005),
    "_nv018613rm": (0x1372E0, 0x0233),
    "_nv040843rm": (0x5A7690, 0x035F),
    "_nv034591rm": (0x044A80, 0x01F0),
    "_nv026124rm": (0x44C810, 0x11F8),
}

TEXT, RODATA, DATA, STACK, STOP, OTHER = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000,
)
GPU, GVASPACE, VASPACE, VAS_MGR = DATA, DATA + 0x6000, DATA + 0x7000, DATA + 0x7400
VAS_INFO, VAS_HDR, ROOT_MD_0, ROOT_MD_1 = DATA + 0x7600, DATA + 0x7800, DATA + 0x8000, DATA + 0x8100
KBUS, GVASPACE_VT, SYS_TBL, POST_ARG = DATA + 0x8400, DATA + 0x8800, DATA + 0x9000, DATA + 0xA400

INDIRECT = STOP + 0x100
STUB_NAMES = ("GPU_1A0", "GVAS_160", "GVAS_168", "GVAS_178", "GVAS_180", "GVAS_1D8", "KBUS_4A8")
STUBS = {name: STOP + 0x200 + 0x10 * i for i, name in enumerate(STUB_NAMES)}

ROOTS = ("_nv049819rm", "_nv018613rm", "_nv040843rm", "_nv034591rm")
HOOKED = (
    "_nv059492rm", "_nv059509rm", "_nv059505rm", "_nv053907rm", "_nv053912rm",
    "_nv031390rm", "_nv052705rm", "_nv034577rm", "_nv060473rm", "_nv060459rm",
    "_nv046244rm", "_nv043705rm", "_nv043717rm", "_nv043721rm", "_nv030741rm",
    "_nv030693rm", "_nv039553rm", "_nv047869rm", "_nv046745rm", "_nv046747rm",
    "_nv046764rm",
)


def check(name: str, condition: bool, detail: str = "") -> None:
    if not condition:
        raise AssertionError(f"FAIL {name}" + (f" ({detail})" if detail else ""))


class OracleHarness:
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64, Uc
        from unicorn.x86_const import (
            UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_R12, UC_X86_REG_R14,
            UC_X86_REG_R15, UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RCX,
            UC_X86_REG_RDI, UC_X86_REG_RDX, UC_X86_REG_RIP, UC_X86_REG_RSI,
            UC_X86_REG_RSP,
        )

        self._regs = {
            "rax": UC_X86_REG_RAX, "rbp": UC_X86_REG_RBP, "rip": UC_X86_REG_RIP,
            "rsp": UC_X86_REG_RSP, "r12": UC_X86_REG_R12, "r14": UC_X86_REG_R14,
            "r15": UC_X86_REG_R15,
        }
        self.arg_regs = (
            UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX,
            UC_X86_REG_RCX, UC_X86_REG_R8, UC_X86_REG_R9,
        )
        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            symbols = list(elf.get_section_by_name(".symtab").iter_symbols())
            self.by_name = {s.name: s for s in symbols if s.name}
            for sym_name, (exp_addr, exp_size) in PINNED_SYMBOLS.items():
                sym = self.by_name.get(sym_name)
                check(f"sym_present_{sym_name}", sym is not None)
                check(
                    f"sym_pin_{sym_name}",
                    sym["st_value"] == exp_addr and sym["st_size"] == exp_size,
                    f"got ({sym['st_value']:#x}, {sym['st_size']:#x}), expected ({exp_addr:#x}, {exp_size:#x})",
                )
            text = bytearray(elf.get_section_by_name(".text").data())
            rodata = elf.get_section_by_name(".rodata").data()
            text_shndx = elf.get_section_index(".text")
            rodata_shndx = elf.get_section_index(".rodata")
            starts = sorted(
                (s["st_value"], s["st_size"], s.name)
                for s in symbols if s["st_shndx"] == text_shndx and s["st_size"]
            )
            relocations = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in elf.get_section_by_name(".rela.text").iter_relocations()
            )
        offsets = [r[0] for r in relocations]
        entries = {start: (size, name) for start, size, name in starts}
        executed: set[tuple[int, int]] = set()
        pending = [(self.by_name[n]["st_value"], self.by_name[n]["st_size"]) for n in ROOTS]
        pending.append((self.by_name["_nv026124rm"]["st_value"] + TAIL_OFFSET_IN_026124, 0x44))
        while pending:
            start, size = pending.pop()
            if (start, size) in executed:
                continue
            executed.add((start, size))
            for off, kind, idx, addend in relocations[
                bisect.bisect_left(offsets, start) : bisect.bisect_left(offsets, start + size)
            ]:
                target = symbols[idx]
                sec = target["st_shndx"]
                if target.name == "__x86_indirect_thunk_rax":
                    address = INDIRECT
                elif target.name == "_nv000672rm":
                    address = SYS_TBL
                elif sec == rodata_shndx:
                    address = RODATA + target["st_value"]
                elif sec != text_shndx:
                    address = OTHER + ((sec if isinstance(sec, int) else 0xFF) << 24) + target["st_value"]
                else:
                    address = TEXT + target["st_value"]
                    if off > 0 and kind in (2, 4) and text[off - 1] in (0xE8, 0xE9):
                        info = entries.get(target["st_value"] + addend + 4)
                        if info and info[1] not in HOOKED:
                            pending.append((target["st_value"] + addend + 4, info[0]))
                value = address + addend - (TEXT + off if kind in (2, 4) else 0)
                if kind not in (2, 4, 11):
                    raise RuntimeError(f"unsupported reloc {kind} at {off:#x}")
                if not (-0x80000000 <= value <= 0x7FFFFFFF):
                    raise RuntimeError(f"reloc overflow {value:#x} at {off:#x}")
                struct.pack_into("<i", text, off, value)

        self.cpu = Uc(UC_ARCH_X86, UC_MODE_64)
        for addr, size in (
            (TEXT, (len(text) + 0xFFF) & ~0xFFF), (RODATA, (len(rodata) + 0xFFF) & ~0xFFF),
            (DATA, 0x10000), (STACK, 0x10000), (STOP, 0x1000),
        ):
            self.cpu.mem_map(addr, size)
        self.cpu.mem_write(TEXT, bytes(text))
        self.cpu.mem_write(RODATA, rodata)
        self.handlers = {TEXT + self.by_name[n]["st_value"]: n for n in HOOKED}
        self.stubs = {addr: name for name, addr in STUBS.items()}
        self.cpu.hook_add(UC_HOOK_CODE, self._on_code, begin=TEXT, end=TEXT + len(text))
        self.cpu.hook_add(UC_HOOK_CODE, self._on_code, begin=STOP, end=STOP + 0x1000)
        self.reset()

    def reset(self) -> None:
        self.cpu.mem_write(DATA, b"\x00" * 0x10000)
        self.cpu.mem_write(STACK, b"\x00" * 0x10000)
        self.state = {
            "events": [], "logs": [], "uflush_reads": [0], "timeout_checks": [STATUS_OK],
            "reset_status": STATUS_OK, "timeout_start_status": STATUS_OK, "gpu_1a0_status": STATUS_OK,
            "is_vgpu": False, "gvas_160_status": STATUS_OK, "gvas_178_count": 0,
            "gvas_180_status": STATUS_OK, "gvas_168_status": STATUS_OK,
            "gvas_1d8_status": STATUS_OK, "kbus_4a8_status": STATUS_OK,
            "pasid_flag": 1, "pasid_status": STATUS_OK, "pasid_fallback_status": STATUS_OK,
            "pasid_value": 0, "root_md_out": 0, "post_flush_statuses": [STATUS_OK],
            "apertures": {ROOT_MD_0: 2, ROOT_MD_1: 1},
            "phys_addrs": {ROOT_MD_0: 0x1234560000, ROOT_MD_1: 0x2345670000},
        }
        self.wb(GPU + 0x915, 1)
        for off, val in ((0x1A0, STUBS["GPU_1A0"]), (0x1F80, POST_ARG), (0x1F90, GVASPACE)):
            self.wq(GPU + off, val)
        for off, val in ((0, GVASPACE_VT), (0x160, STUBS["GVAS_160"]), (0x168, STUBS["GVAS_168"]), (0x178, STUBS["GVAS_178"]), (0x180, STUBS["GVAS_180"])):
            self.wq(GVASPACE + off, val)
        self.wq(GVASPACE_VT + 0x1D8, STUBS["GVAS_1D8"])
        self.wq(KBUS + 0x4A8, STUBS["KBUS_4A8"])
        self.wq(VASPACE + 0x88, VAS_MGR)
        self.wd(VAS_MGR + 0x48, 1)
        for off, val in ((0x0, VAS_HDR), (0x8, 0xBEEF), (0x10, ROOT_MD_1)):
            self.wq(VAS_INFO + off, val)
        self.wq(VAS_HDR + 0x8, 0xCAFE)

    def wb(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<B", val & 0xFF))

    def wd(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def wq(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))

    def _ret(self, uc, value: int = 0) -> None:
        sp = uc.reg_read(self._regs["rsp"])
        target = struct.unpack("<Q", uc.mem_read(sp, 8))[0]
        uc.reg_write(self._regs["rax"], value & 0xFFFFFFFFFFFFFFFF)
        uc.reg_write(self._regs["rsp"], sp + 8)
        uc.reg_write(self._regs["rip"], target)

    def _args(self, uc) -> list[int]:
        return [uc.reg_read(r) for r in self.arg_regs]

    def _pop_seq(self, key: str) -> int:
        seq = self.state[key]
        return seq.pop(0) if len(seq) > 1 else seq[0]

    def _on_code(self, uc, address: int, _size: int, _user_data) -> None:
        if address == INDIRECT:
            uc.reg_write(self._regs["rip"], uc.reg_read(self._regs["rax"]))
            return
        ev = self.state["events"]
        if address in self.stubs:
            name = self.stubs[address]
            a0, a1, a2, a3, *_ = self._args(uc)
            if name == "GPU_1A0":
                ev.append(("call", "gpu_1a0", a0))
                self._ret(uc, self.state["gpu_1a0_status"])
            elif name == "GVAS_160":
                ev.append(("call", "gvas_160", a0, a1))
                self._ret(uc, self.state["gvas_160_status"])
            elif name == "GVAS_168":
                addr = struct.unpack("<Q", uc.mem_read(a2, 8))[0]
                flags = struct.unpack("<I", uc.mem_read(a2 + 0x10, 4))[0]
                ev.append(("call", "gvas_168", addr, flags))
                self._ret(uc, self.state["gvas_168_status"])
            elif name == "GVAS_178":
                ev.append(("call", "gvas_178", a0, a1))
                self._ret(uc, self.state["gvas_178_count"])
            elif name == "GVAS_180":
                addr = struct.unpack("<Q", uc.mem_read(a3, 8))[0]
                mode_word = struct.unpack("<I", uc.mem_read(a3 + 0x8, 4))[0]
                flags = struct.unpack("<I", uc.mem_read(a3 + 0x10, 4))[0]
                ev.append(("call", "gvas_180", a2, addr, mode_word, flags))
                self._ret(uc, self.state["gvas_180_status"])
            elif name == "GVAS_1D8":
                ev.append(("call", "gvas_1d8", a0, a1, a2))
                self._ret(uc, self.state["gvas_1d8_status"])
            elif name == "KBUS_4A8":
                ev.append(("call", "kbus_4a8", a0, a1, a2))
                self._ret(uc, self.state["kbus_4a8_status"])
            return

        name = self.handlers.get(address)
        if not name:
            return
        a0, a1, a2, a3, a4, _a5 = self._args(uc)
        if name == "_nv059492rm":
            ev.append(("call", "reset_thread_timeout"))
            self._ret(uc, self.state["reset_status"])
        elif name == "_nv059509rm":
            ev.append(("call", "timeout_start", a2, a3))
            self._ret(uc, self.state["timeout_start_status"])
        elif name == "_nv059505rm":
            st = self._pop_seq("timeout_checks")
            ev.append(("call", "timeout_check", a2, st))
            self._ret(uc, st)
        elif name == "_nv053912rm":
            ev.append(("w", a3, a4))
            self._ret(uc, 0)
        elif name == "_nv053907rm":
            val = self._pop_seq("uflush_reads")
            ev.append(("r", a3, val))
            self._ret(uc, val)
        elif name == "_nv031390rm":
            ev.append(("call", "is_vgpu"))
            self._ret(uc, int(self.state["is_vgpu"]))
        elif name == "_nv052705rm":
            uc.mem_write(a0, bytes([a1 & 0xFF]) * a2)
            self._ret(uc, a0)
        elif name == "_nv034577rm":
            ev.append(("call", "vas_info", a0, a1))
            self._ret(uc, VAS_INFO)
        elif name == "_nv060473rm":
            self.wb(a1, self.state["pasid_flag"])
            ev.append(("call", "pasid_flag", self.state["pasid_flag"], self.state["pasid_status"]))
            self._ret(uc, self.state["pasid_status"])
        elif name == "_nv060459rm":
            self.wd(a1, self.state["pasid_value"])
            ev.append(("call", "pasid_fallback", self.state["pasid_value"], self.state["pasid_fallback_status"]))
            self._ret(uc, self.state["pasid_fallback_status"])
        elif name == "_nv046244rm":
            self.wq(a3, self.state["root_md_out"])
            ev.append(("call", "get_root_md", a0, a1, self.state["root_md_out"]))
            self._ret(uc, 0)
        elif name == "_nv043705rm":
            self._ret(uc, self.state["apertures"].get(a0, 0))
        elif name == "_nv043717rm":
            self._ret(uc, a0)
        elif name == "_nv043721rm":
            self._ret(uc, self.state["phys_addrs"].get(a0, 0))
        elif name in ("_nv030741rm", "_nv030693rm"):
            self._ret(uc, 0)
        elif name == "_nv039553rm":
            st = self._pop_seq("post_flush_statuses")
            ev.append(("call", "post_flush", st))
            self._ret(uc, st)
        elif name in ("_nv047869rm", "_nv046745rm", "_nv046747rm", "_nv046764rm"):
            self.state["logs"].append((name, a0, a1, a2, a3))
            self._ret(uc, 0)

    def call(self, name: str, *args: int, stack_args: tuple[int, ...] = ()) -> int:
        sp = STACK + 0xF000 - (8 if len(stack_args) % 2 == 1 else 0)
        for value in reversed(stack_args):
            sp -= 8
            self.cpu.mem_write(sp, struct.pack("<Q", value & 0xFFFFFFFFFFFFFFFF))
        sp -= 8
        self.cpu.mem_write(sp, struct.pack("<Q", STOP))
        self.cpu.reg_write(self._regs["rsp"], sp)
        self.cpu.reg_write(self._regs["rbp"], STACK + 0x8000)
        for reg, value in zip(self.arg_regs, args):
            self.cpu.reg_write(reg, value & 0xFFFFFFFFFFFFFFFF)
        self.cpu.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=20000)
        rip = self.cpu.reg_read(self._regs["rip"])
        check(f"{name}_returned", rip == STOP, f"rip={rip:#x}")
        return self.cpu.reg_read(self._regs["rax"]) & 0xFFFFFFFF

    def call_026124_tail(self, gpu: int, kbus: int, gvaspace: int, mode: int, r15: int) -> int:
        sp = STACK + 0xF000 - 8
        self.cpu.mem_write(sp, struct.pack("<Q", STOP))
        # _nv026124rm tail epilogue pops 5 callee-saved regs (40 bytes) and returns
        self.cpu.reg_write(self._regs["rsp"], sp - 40)
        self.cpu.reg_write(self._regs["rbp"], STACK + 0x8000)
        self.cpu.reg_write(self._regs["r12"], gpu)
        self.cpu.reg_write(self._regs["r14"], gvaspace)
        self.cpu.reg_write(self._regs["r15"], r15)
        self.wq(STACK + 0x8000 + 0x48, kbus)
        self.wd(STACK + 0x8000 + 0x6C, mode)
        entry = TEXT + self.by_name["_nv026124rm"]["st_value"] + TAIL_OFFSET_IN_026124
        self.cpu.emu_start(entry, STOP, count=1000)
        rip = self.cpu.reg_read(self._regs["rip"])
        check("tail_026124_returned", rip == STOP, f"rip={rip:#x}")
        return self.cpu.reg_read(self._regs["rax"]) & 0xFFFFFFFF


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def ok(name: str, cond: bool, detail: str = "") -> None:
        nonlocal passed
        check(name, cond, detail)
        passed += 1

    # 1. _nv049819rm empty spin-loop stub
    h.reset()
    ok("spin_loop_empty", h.call("_nv049819rm") == 0 and h.state["events"] == [])

    # 2. _nv018613rm happy path (immediate completion, discarded reset status)
    h.reset()
    h.state["reset_status"] = STATUS_ERR_GENERIC
    rc = h.call("_nv018613rm", GPU)
    ok("flush_happy_order", rc == STATUS_OK and h.state["events"] == [
        ("call", "reset_thread_timeout"), ("call", "timeout_start", 0, 0),
        ("w", REG_UFLUSH, 1), ("r", REG_UFLUSH, 0),
    ], f"rc={rc:#x} ev={h.state['events']}")
    # 3. _nv018613rm checks completion BEFORE previous timeout (0x65)
    h.reset()
    h.state.update(uflush_reads=[1, 0], timeout_checks=[STATUS_TIMEOUT])
    rc = h.call("_nv018613rm", GPU)
    ok("flush_complete_beats_prev_timeout", rc == STATUS_OK and h.state["events"] == [
        ("call", "reset_thread_timeout"), ("call", "timeout_start", 0, 0),
        ("w", REG_UFLUSH, 1), ("r", REG_UFLUSH, 1),
        ("call", "timeout_check", 0x2A3, STATUS_TIMEOUT), ("r", REG_UFLUSH, 0),
    ], f"rc={rc:#x} ev={h.state['events']}")
    # 4. _nv018613rm non-0x65 status does NOT terminate loop
    h.reset()
    h.state.update(uflush_reads=[1, 1, 0], timeout_checks=[STATUS_ERR_GENERIC, STATUS_TIMEOUT])
    rc = h.call("_nv018613rm", GPU)
    ok("flush_non_timeout_status_continues", rc == STATUS_OK and h.state["events"] == [
        ("call", "reset_thread_timeout"), ("call", "timeout_start", 0, 0),
        ("w", REG_UFLUSH, 1), ("r", REG_UFLUSH, 1),
        ("call", "timeout_check", 0x2A3, STATUS_ERR_GENERIC), ("r", REG_UFLUSH, 1),
        ("call", "timeout_check", 0x2A3, STATUS_TIMEOUT), ("r", REG_UFLUSH, 0),
    ], f"rc={rc:#x} ev={h.state['events']}")
    # 5. _nv018613rm timeout path: double-read + [gpu+0x1a0] diagnostic
    h.reset()
    h.state.update(uflush_reads=[1, 1, 0x11, 0x22], timeout_checks=[STATUS_TIMEOUT])
    rc = h.call("_nv018613rm", GPU)
    ok("flush_timeout_diag_ok", rc == STATUS_TIMEOUT and h.state["events"] == [
        ("call", "reset_thread_timeout"), ("call", "timeout_start", 0, 0),
        ("w", REG_UFLUSH, 1), ("r", REG_UFLUSH, 1),
        ("call", "timeout_check", 0x2A3, STATUS_TIMEOUT), ("r", REG_UFLUSH, 1),
        ("r", REG_UFLUSH, 0x11), ("r", REG_UFLUSH, 0x22), ("call", "gpu_1a0", GPU),
    ], f"rc={rc:#x} ev={h.state['events']}")

    # 6. _nv018613rm timeout path: non-zero [gpu+0x1a0] is logged (0x292) but 0x65 is still returned
    h.reset()
    h.state.update(uflush_reads=[1, 1, 0x33, 0x44], timeout_checks=[STATUS_TIMEOUT], gpu_1a0_status=STATUS_ERR_GENERIC)
    rc = h.call("_nv018613rm", GPU)
    ok(
        "flush_timeout_diag_logged_keeps_timeout",
        rc == STATUS_TIMEOUT
        and any(l[0] == "_nv047869rm" and l[2] == 0x2921000 and l[3] == STATUS_ERR_GENERIC for l in h.state["logs"])
        and any(l[0] == "_nv046747rm" and l[1] == STATUS_ERR_GENERIC and l[2] == 0x292 for l in h.state["logs"]),
        f"rc={rc:#x} logs={h.state['logs']}",
    )

    # 7. _nv018613rm raw stock behavior on PRI fault (0xBADF1000 & 3 == 0 -> OK) vs bus loss
    h.reset()
    h.state["uflush_reads"] = [ERR_PRI_FAULT]
    ok("flush_raw_pri_fault_matches_zero", h.call("_nv018613rm", GPU) == STATUS_OK)

    h.reset()
    h.state.update(uflush_reads=[ERR_BUS_LOSS], timeout_checks=[STATUS_TIMEOUT])
    ok("flush_raw_bus_loss_polls_to_timeout", h.call("_nv018613rm", GPU) == STATUS_TIMEOUT)

    # 8. _nv018613rm entry guards skip polling
    for label, off, val in (("917", 0x917, 1), ("918", 0x918, 1), ("926", 0x926, 1), ("91e", 0x91E, 1), ("915_zero", 0x915, 0)):
        h.reset()
        h.wb(GPU + off, val)
        h.state["uflush_reads"] = [1]
        rc = h.call("_nv018613rm", GPU)
        ok(f"flush_guard_{label}", rc == STATUS_OK and not any(e[0] == "r" for e in h.state["events"]))

    # 9. _nv040843rm ordinary VID root path, flags=0x4000000, mode=1, post-flush=2 with 0x65 stop
    h.reset()
    h.state.update(gvas_178_count=2, gvas_180_status=STATUS_NOT_SUPPORTED, post_flush_statuses=[STATUS_TIMEOUT, STATUS_OK])
    h.call("_nv040843rm", GPU, GVASPACE, ROOT_MD_0, 0x4000000, 1, 0, stack_args=(2,))
    ok(
        "gvas_invalidate_ordinary_vid",
        h.state["events"] == [
            ("call", "is_vgpu"), ("call", "timeout_start", 0, 0x105),
            ("call", "gvas_160", GPU, GVASPACE), ("call", "gvas_178", GPU, GVASPACE),
            ("call", "gvas_180", 2, 0x1234560000, 0, 0x80000001),
            ("call", "gvas_168", 0x1234560000, 0x80000001), ("call", "post_flush", STATUS_TIMEOUT),
        ],
        f"ev={h.state['events']}",
    )

    # 10. _nv040843rm flags bit 0 sets bit 2 (0x80000005), 0x100 skips +0x178
    h.reset()
    h.state["gvas_178_count"] = 1
    h.call("_nv040843rm", GPU, GVASPACE, ROOT_MD_0, 0x101, 1, 0, stack_args=(1,))
    ok(
        "gvas_invalidate_all_skips_178",
        h.state["events"] == [
            ("call", "is_vgpu"), ("call", "timeout_start", 0, 0x105),
            ("call", "gvas_160", GPU, GVASPACE),
            ("call", "gvas_180", 1, 0x1234560000, 0, 0x80000005),
            ("call", "gvas_168", 0x1234560000, 0x80000005),
        ],
        f"ev={h.state['events']}",
    )

    # 11. _nv040843rm null root sets 0x80000003; +0x180 error skips +0x168
    h.reset()
    h.state["gvas_180_status"] = STATUS_ERR_GENERIC
    h.call("_nv040843rm", GPU, GVASPACE, 0, 0, 0, 0, stack_args=(1,))
    ok(
        "gvas_null_root_and_180_err",
        h.state["events"] == [
            ("call", "is_vgpu"), ("call", "timeout_start", 0, 0x105),
            ("call", "gvas_160", GPU, GVASPACE), ("call", "gvas_180", 0, 0, 0, 0x80000003),
        ],
        f"ev={h.state['events']}",
    )

    # 12. _nv040843rm +0x160 error aborts before +0x180
    h.reset()
    h.state["gvas_160_status"] = STATUS_TIMEOUT
    h.call("_nv040843rm", GPU, GVASPACE, ROOT_MD_0, 0, 1, 0, stack_args=(1,))
    ok(
        "gvas_160_err_aborts",
        h.state["events"] == [("call", "is_vgpu"), ("call", "timeout_start", 0, 0x105), ("call", "gvas_160", GPU, GVASPACE)],
        f"ev={h.state['events']}",
    )

    # 13. _nv034591rm single VID root path into native _nv040843rm
    h.reset()
    h.wd(VASPACE + 0xB8, 0x4000000)
    h.state.update(root_md_out=ROOT_MD_0, gvas_178_count=1)
    h.call("_nv034591rm", VASPACE, GPU, 1)
    ok(
        "vaspace_single_vid_root",
        h.state["events"] == [
            ("call", "is_vgpu"), ("call", "vas_info", VASPACE, GPU),
            ("call", "pasid_flag", 1, STATUS_OK), ("call", "get_root_md", 0xBEEF, 0xCAFE, ROOT_MD_0),
            ("call", "is_vgpu"), ("call", "timeout_start", 0, 0x105),
            ("call", "gvas_160", GPU, GVASPACE), ("call", "gvas_178", GPU, GVASPACE),
            ("call", "gvas_180", 2, 0x1234560000, 0, 0x80000001),
            ("call", "gvas_168", 0x1234560000, 0x80000001), ("call", "post_flush", STATUS_OK),
        ],
        f"ev={h.state['events']}",
    )

    # 14. _nv034591rm dual-root path ([vaspace+0xf4]=1, [vaspace+0xb9]=0x80 -> update=1)
    h.reset()
    h.wd(VASPACE + 0xB8, 0x4000000)
    h.wb(VASPACE + 0xB9, 0x80)
    h.wb(VASPACE + 0xF4, 1)
    h.state["root_md_out"] = ROOT_MD_0
    h.call("_nv034591rm", VASPACE, GPU, 1)
    ok(
        "vaspace_dual_root_sys_mode",
        h.state["events"] == [
            ("call", "is_vgpu"), ("call", "vas_info", VASPACE, GPU),
            ("call", "pasid_flag", 1, STATUS_OK), ("call", "get_root_md", 0xBEEF, 0xCAFE, ROOT_MD_0),
            ("call", "is_vgpu"), ("call", "timeout_start", 0, 0x105),
            ("call", "gvas_160", GPU, GVASPACE), ("call", "gvas_178", GPU, GVASPACE),
            ("call", "gvas_180", 1, 0x1234560000, 0, 0x80000001),
            ("call", "gvas_168", 0x1234560000, 0x80000001),
            ("call", "is_vgpu"), ("call", "timeout_start", 0, 0x105),
            ("call", "gvas_160", GPU, GVASPACE), ("call", "gvas_178", GPU, GVASPACE),
            ("call", "gvas_180", 1, 0x2345670000, 1, 0x80000001),
            ("call", "gvas_168", 0x2345670000, 0x80000001),
        ],
        f"ev={h.state['events']}",
    )

    # 15. _nv034591rm GPU bitmask clear returns before vas_info
    h.reset()
    h.wd(VAS_MGR + 0x48, 0)
    h.call("_nv034591rm", VASPACE, GPU, 1)
    ok(
        "vaspace_gpu_mask_clear_bails",
        h.state["events"] == [("call", "is_vgpu")]
        and any(l[0] == "_nv046745rm" and l[1] == 0x937 for l in h.state["logs"]),
    )

    # 16. _nv034591rm pasid_flag == 0 invokes _nv060459rm; failure bails
    h.reset()
    h.state.update(pasid_flag=0, pasid_fallback_status=STATUS_ERR_GENERIC)
    h.call("_nv034591rm", VASPACE, GPU, 1)
    ok(
        "vaspace_pasid_fallback_fail_bails",
        h.state["events"] == [
            ("call", "is_vgpu"), ("call", "vas_info", VASPACE, GPU),
            ("call", "pasid_flag", 0, STATUS_OK), ("call", "pasid_fallback", 0, STATUS_ERR_GENERIC),
        ]
        and any(l[0] == "_nv046745rm" and l[1] == 0x942 for l in h.state["logs"]),
    )

    # 17. _nv026124rm ordinary mapping tail: KernelBus+0x4a8 timeout does NOT skip GVASPACE+0x1d8
    h.reset()
    h.state.update(kbus_4a8_status=STATUS_TIMEOUT, gvas_1d8_status=STATUS_ERR_GENERIC)
    tail_status = 0x5A
    rc = h.call_026124_tail(GPU, KBUS, GVASPACE, 1, tail_status)
    ok(
        "tail_026124_ignores_preflush_status",
        rc == tail_status and h.state["events"] == [
            ("call", "kbus_4a8", GPU, KBUS, 3), ("call", "gvas_1d8", GVASPACE, GPU, 1),
        ],
        f"rc={rc:#x} ev={h.state['events']}",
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
    print(f"OK: {passed} GP106 SEC2 TLB Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
