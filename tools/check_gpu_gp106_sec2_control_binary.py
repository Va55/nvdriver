#!/usr/bin/env python3
"""Unicorn binary oracle for GP106 SEC2 control helpers.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for the
`_nv*rm` helpers referenced by `src/nvidia/src/gpu/gp106_sec2_control.rs`:
  - `_nv049819rm`: empty spin-loop stub (`osSpinLoop`).
  - `_nv055862rm`: GP106 `OBJSEC2+0x268` reset pulse (`0x873c0 |= 1`, `&= ~1`).
  - `_nv028782rm`: Falcon halt wait (`0x87100 & 0x10`, line `0x76` timeout check,
    timeout log `0xe8d5084/0x790000`, raw PRI/bus-loss pass-through).
    [A] Forwards caller `edx`/`ecx` directly to `_nv059509rm`.
  - `_nv028781rm`: HS completion/teardown (idle short-circuit, halt-timeout
    retention, `IRQSCLR=0`, single/dual unmap via `+0x278`, unpin, destroy,
    release instance, clear `0x3b1`).
  - `_nv028759rm` (+ native `_nv013358rm`): VID/SYSMEM context bind, DMA-index
    masking, aperture bits, `skip_wait`, request/finish waits, timeout reads.
    [A] Uses a 64-bit `cmpq $1, 0x10(%rax)` for coherent-sysmem selection.
  - `_nv028785rm` (+ duplicate-local callback `0x574bd0`): Falcon+0x1a0 scrub
    (single-GPU path, `0x87040` writeback, `0x574bd0` `0x10c & 6 == 0`).
  - `_nv043618rm`: GP106 `OBJMC+0x158` engine-id to `PMC_ENABLE` bit mapping
    (null/empty rejection, static IDs, dynamic `0x2f` FIFO lookup).
  - `_nv028467rm` (+ native `_nv028484rm`, `_nv028539rm`, `_nv028746rm`):
    full reset enable/disable paths, sticky `HWCFG1` capability bit, `boot0`
    write, `interrupt_managed` IRQ disable mask, `word_582` clear.

Fixture-hooked (not executed as native code):
  - `_nv059509rm` / `_nv059505rm` / `_nv059506rm` (generic timer helpers),
    replaced with deterministic fixtures to drive OK vs `TIMEOUT (0x65)`.
  - BAR0 I/O (`_nv053907rm`, `_nv053912rm`), delay (`_nv049598rm`),
    instance-address getter (`_nv043721rm`), space destroy (`_nv060602rm`),
    diagnostics (`_nv047869rm`, `_nv046745rm`, `_nv046747rm`), and engine-set
    bitset/FIFO helpers (`_nv017883rm`..`_nv030927rm`).

`nv-kernel.o_binary` contains two `STB_LOCAL` `_nv055400rm` symbols; this
harness relocates code targets by address rather than name and pins the
`_nv028785rm` scrub callback at `0x574bd0`. No hardware is touched.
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

SEC2_BASE, SEC2_EXT, PMC_ENABLE = 0x87000, 0x87600, 0x200
SCRUB_CB_OFFSET = 0x574BD0  # _nv055400rm instance referenced by _nv028785rm
STATUS_OK, STATUS_ERR_GENERIC, STATUS_INVALID_ARGUMENT, STATUS_TIMEOUT = 0x00, 0x10, 0x1F, 0x65
ERR_BUS_LOSS, ERR_PRI_FAULT = 0xFFFFFFFF, 0xBADF1000
HWCFG1_CAPABLE, HWCFG1_INCAPABLE = 0xCA0E1136, 0x0A0E1116

TEXT, RODATA, DATA, STACK, STOP, OTHER = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000,
)
GPU, FALCON, IFACE, IFACE_VT = DATA, DATA + 0x5000, DATA + 0x6000, DATA + 0x6800
MC, FIFO, HOLDER, DESC = DATA + 0x7000, DATA + 0x8000, DATA + 0x9000, DATA + 0x9400
SPACE, SPACE_VT, SYS_PTR, SYS_HOLDER, SYS_OBJ = (
    DATA + 0xA000, DATA + 0xA800, DATA + 0xB000, DATA + 0xB100, DATA + 0xB800,
)
ENG_LIST, OUT_MASK, OUT_FOUND = DATA + 0xC000, DATA + 0xC400, DATA + 0xC410
IMAGE_0, IMAGE_1, MAP_0, MAP_1 = DATA + 0xC800, DATA + 0xC900, DATA + 0xCA00, DATA + 0xCB00
DATA_MAP_SIZE, DATA_RESET_SIZE = 0xE000, 0xD000

INDIRECT = STOP + 0x100
STUB_NAMES = (
    "IFACE_18", "IFACE_58", "IFACE_68", "IFACE_C8", "IFACE_D0", "FLCN_A0",
    "FLCN_1A0", "FLCN_278", "FLCN_370", "SPACE_E8", "MC_150", "MC_158", "MC_188", "FIFO_1B8",
)
STUBS = {name: STOP + 0x200 + 0x10 * i for i, name in enumerate(STUB_NAMES)}

ROOTS = (
    "_nv049819rm", "_nv055862rm", "_nv028782rm", "_nv028781rm",
    "_nv028759rm", "_nv028785rm", "_nv043618rm", "_nv028467rm",
)
HOOKED = (
    "_nv059509rm", "_nv059505rm", "_nv059506rm", "_nv053907rm", "_nv053912rm",
    "_nv049598rm", "_nv043721rm", "_nv060602rm", "_nv047869rm", "_nv046745rm",
    "_nv046747rm", "_nv017883rm", "_nv017885rm", "_nv017887rm", "_nv017890rm",
    "_nv017897rm", "_nv017898rm", "_nv030608rm", "_nv030927rm", "_nv031390rm",
    "_nv031395rm", "_nv031424rm", "_nv031426rm", "_nv031478rm", "_nv031482rm",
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
        pending.append((SCRUB_CB_OFFSET, 28))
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
                elif target.name == "_nv029075rm":
                    address = SYS_PTR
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
            (TEXT, (len(text) + 4095) & ~4095), (RODATA, (len(rodata) + 4095) & ~4095),
            (DATA, DATA_MAP_SIZE), (STACK, 0x10000), (STOP, 0x1000),
        ):
            self.cpu.mem_map(addr, size)
        self.cpu.mem_write(TEXT, bytes(text))
        self.cpu.mem_write(RODATA, rodata)
        self.entry_of = {name: TEXT + self.by_name[name]["st_value"] for name in ROOTS}
        self.state: dict = {}
        self.reset_state()
        self.cpu.hook_add(
            UC_HOOK_CODE,
            lambda emu, _a, _s, _u: emu.reg_write(self._rip, emu.reg_read(self._rax)),
            begin=INDIRECT, end=INDIRECT,
        )
        for name in HOOKED:
            entry = TEXT + self.by_name[name]["st_value"]
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=entry, end=entry)
        for label, addr in STUBS.items():
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(label), begin=addr, end=addr)

    def reset_state(self) -> None:
        self.state = {
            "bar0": {}, "events": [], "logs": [], "calls": [],
            "wait": 0, "checks": 0, "halt_delay": 0, "timeout_wait": 0,
            "halt_status": STATUS_OK, "bind_req_delay": 0, "bind_fin_delay": 0,
            "bind_mode": False, "halt_mode": False, "scrub_delay": 0,
            "scrub_timeout": False, "instance_addr": 0, "fifo_bit": 14,
            "engines": [], "reset_mode": False,
        }
        self.cpu.mem_write(DATA, bytes(DATA_RESET_SIZE))
        self.q(SYS_PTR, SYS_HOLDER)
        self.q(SYS_HOLDER + 0x230, SYS_OBJ)
        self.q(GPU + 0x1EA0, MC)
        self.d(GPU + 0xCAC, 0x20)
        for off, val in ((0x548, SEC2_BASE), (0x550, SEC2_EXT), (0x55C, 0x28C40800), (0x5EC, 0x28C40800)):
            self.d(FALCON + off, val)
        self.q(FALCON + 0x5D8, IFACE)
        self.q(FALCON + 0x618, HOLDER)
        self.q(HOLDER + 8, DESC)
        self.d(HOLDER + 0x10, 2)
        self.d(HOLDER + 0x14, 2)
        for base, slots in (
            (FALCON, ((0xA0, "FLCN_A0"), (0x1A0, "FLCN_1A0"), (0x278, "FLCN_278"), (0x370, "FLCN_370"))),
            (IFACE_VT, ((0x18, "IFACE_18"), (0x58, "IFACE_58"), (0x68, "IFACE_68"), (0xC8, "IFACE_C8"), (0xD0, "IFACE_D0"))),
            (SPACE_VT, ((0xE8, "SPACE_E8"),)),
            (MC, ((0x150, "MC_150"), (0x188, "MC_188"))),
            (FIFO, ((0x1B8, "FIFO_1B8"),)),
        ):
            for off, label in slots:
                self.q(base + off, STUBS[label])
        self.q(IFACE, IFACE_VT)
        self.q(SPACE, SPACE_VT)
        self.q(MC + 0x158, self.entry_of["_nv043618rm"])

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])

    def _read_bar0(self, offset: int) -> int:
        offset, st = offset & 0xFFFFFFFF, self.state
        val = st["bar0"].get(offset, 0) & 0xFFFFFFFF
        if st["halt_mode"] and offset == SEC2_BASE + 0x100 and val not in (ERR_BUS_LOSS, ERR_PRI_FAULT):
            val = 0x10 if st["checks"] >= st["halt_delay"] else 0
        elif st["bind_mode"] and offset == SEC2_BASE + 0x08:
            val = 8
        elif st["bind_mode"] and offset == SEC2_BASE + 0xDC:
            val = (0x5000 if st["checks"] >= st["bind_req_delay"] else 0) if st["wait"] == 1 else (
                0 if st["checks"] >= st["bind_fin_delay"] else 0x1000
            )
        elif st["reset_mode"] and offset == SEC2_BASE + 0x10C:
            val = 6 if st["checks"] < st["scrub_delay"] else 0
        st["events"].append(("r", offset, val))
        return val

    def _write_bar0(self, offset: int, val: int) -> None:
        offset, val = offset & 0xFFFFFFFF, val & 0xFFFFFFFF
        self.state["events"].append(("w", offset, val))
        self.state["bar0"][offset] = val

    def _make_hook(self, name: str):
        def run(emu, _address, _size, _unused) -> None:
            args = [emu.reg_read(r) for r in self.arg_regs]
            st, ret = self.state, 0
            if name == "_nv053907rm":
                ret = self._read_bar0(args[3])
            elif name == "_nv053912rm":
                self._write_bar0(args[3], args[4])
            elif name == "_nv049598rm":
                st["events"].append(("d", args[0] & 0xFFFFFFFF, 0))
            elif name == "_nv043721rm":
                ret = st["instance_addr"]
            elif name == "_nv060602rm":
                st["calls"].append(("destroy", args[0], args[1]))
            elif name == "_nv059509rm":
                st["wait"] += 1
                st["checks"] = 0
                st["events"].append(("t", args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF))
            elif name == "_nv059505rm":
                st["checks"] += 1
                if st["halt_mode"]:
                    ret = st["halt_status"]
                elif st["bind_mode"]:
                    ret = STATUS_TIMEOUT if st["timeout_wait"] == st["wait"] else STATUS_OK
                elif st["scrub_timeout"]:
                    ret = STATUS_TIMEOUT
                st["events"].append(("c", args[2] & 0xFFFFFFFF, ret))
            elif name == "_nv059506rm":
                st["calls"].append(("poll_506", args[2], args[4] & 0xFFFFFFFF))
                ret = STATUS_TIMEOUT if st["scrub_timeout"] else STATUS_OK
            elif name in ("_nv047869rm", "_nv046745rm", "_nv046747rm"):
                st["logs"].append((name, args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "IFACE_18":
                val = self._read_bar0(SEC2_BASE + 0x12C)
                ret = ((val << 4) | ((val & 0xFF) >> 6)) & 0xFF
            elif name == "IFACE_58":
                ret = FALCON
            elif name == "IFACE_C8":
                st["calls"].append(("iface_c8",))
                ret = self.call_nested(emu, self.entry_of["_nv055862rm"], GPU, IFACE)
            elif name == "FLCN_1A0":
                st["calls"].append(("flcn_1a0",))
                ret = self.call_nested(emu, self.entry_of["_nv028785rm"], GPU, FALCON)
            elif name == "FLCN_A0":
                st["calls"].append(("release", args[1]))
            elif name == "FLCN_278":
                st["calls"].append(("unmap", args[2], args[3]))
            elif name == "FLCN_370":
                st["calls"].append(("flcn_370", args[2] & 0xFFFFFFFF))
            elif name == "SPACE_E8":
                st["calls"].append(("unpin", args[0]))
            elif name == "MC_150":
                enable = args[3] & 0xFFFFFFFF
                st["calls"].append(("mc_150", enable))
                bit, cur = 1 << st["fifo_bit"], self._read_bar0(PMC_ENABLE)
                self._write_bar0(PMC_ENABLE, (cur | bit) if enable else (cur & ~bit))
            elif name == "MC_188":
                ret = self._read_bar0(PMC_ENABLE)
            elif name == "FIFO_1B8":
                self.d(args[5], 0x2F if args[2] == 0 else st["fifo_bit"])
            elif name == "_nv017883rm":
                st["engines"] = []
            elif name == "_nv017897rm":
                bit = args[2] & 0xFFFF
                if bit not in st["engines"]:
                    st["engines"].append(bit)
            elif name == "_nv017898rm":
                ret = int(not st["engines"])
            elif name == "_nv017885rm":
                bit = args[2] & 0xFFFF
                if bit in st["engines"]:
                    st["engines"].remove(bit)
            elif name == "_nv017890rm":
                ret = st["engines"][0]
            elif name == "_nv030608rm":
                ret = FIFO
            self._leave(emu, ret)
        return run

    def call_nested(self, emu, target: int, *args: int) -> int:
        saved = [emu.reg_read(r) for r in (self._rsp, self._rbp, *self.arg_regs)]
        sp = ((saved[0] - 0x400) & ~0xF) - 8
        emu.mem_write(sp, struct.pack("<Q", STOP))
        emu.reg_write(self._rsp, sp)
        for reg, val in zip(self.arg_regs, args):
            emu.reg_write(reg, val)
        emu.emu_start(target, STOP, count=200_000)
        if emu.reg_read(self._rip) != STOP:
            raise RuntimeError(f"nested call {target:#x} hit instruction limit at {emu.reg_read(self._rip):#x}")
        rc = emu.reg_read(self._rax)
        for reg, val in zip((self._rsp, self._rbp, *self.arg_regs), saved):
            emu.reg_write(reg, val)
        return rc

    def b(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, bytes([val & 0xFF]))
    def h(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<H", val & 0xFFFF))
    def d(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))
    def q(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))
    def rb(self, addr: int) -> int: return self.cpu.mem_read(addr, 1)[0]
    def rh(self, addr: int) -> int: return struct.unpack("<H", self.cpu.mem_read(addr, 2))[0]
    def rq(self, addr: int) -> int: return struct.unpack("<Q", self.cpu.mem_read(addr, 8))[0]

    def call(self, addr_or_name: int | str, *args: int) -> int:
        target = self.entry_of[addr_or_name] if isinstance(addr_or_name, str) else addr_or_name
        sp = STACK + 0xEFF8
        self.cpu.mem_write(sp, struct.pack("<Q", STOP))
        self.cpu.reg_write(self._rsp, sp)
        self.cpu.reg_write(self._rbp, STACK + 0xD000)
        for reg, val in zip(self.arg_regs, args):
            self.cpu.reg_write(reg, val)
        self.cpu.emu_start(target, STOP, count=200_000)
        if self.cpu.reg_read(self._rip) != STOP:
            raise RuntimeError(f"call {addr_or_name} hit instruction limit at {self.cpu.reg_read(self._rip):#x}")
        return self.cpu.reg_read(self._rax) & 0xFFFFFFFF


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def check(label: str, ok: bool, detail: str = "") -> None:
        nonlocal passed
        if not ok:
            raise AssertionError(f"FAIL [{label}]: {detail}")
        passed += 1

    # 1. _nv049819rm (empty osSpinLoop)
    h.reset_state()
    h.call("_nv049819rm")
    check("spin_loop_empty", not h.state["events"] and not h.state["calls"])

    # 2. _nv055862rm (SEC2+0x268 reset pulse)
    for init, mid, end in ((0x200, 0x201, 0x200), (0x201, 0x201, 0x200)):
        h.reset_state()
        h.state["bar0"][SEC2_BASE + 0x3C0] = init
        rc = h.call("_nv055862rm", GPU, IFACE)
        exp = [("r", 0x873C0, init), ("w", 0x873C0, mid), ("r", 0x873C0, mid), ("w", 0x873C0, end)]
        check(f"sec2_pulse_{init:#x}", rc == 0 and h.state["events"] == exp, str(h.state["events"]))

    # 3. _nv028782rm (wait_halt)
    h.reset_state()
    h.state["halt_mode"] = True
    rc = h.call("_nv028782rm", GPU, FALCON, 0, 0)
    check("halt_immediate", rc == STATUS_OK and h.state["events"] == [("t", 0, 0), ("r", 0x87100, 0x10)])
    h.reset_state()
    h.state.update(halt_mode=True, halt_delay=2)
    rc = h.call("_nv028782rm", GPU, FALCON, 0, 0)
    exp = [("t", 0, 0), ("r", 0x87100, 0), ("c", 0x76, 0), ("r", 0x87100, 0), ("c", 0x76, 0), ("r", 0x87100, 0x10)]
    check("halt_delayed_2", rc == STATUS_OK and h.state["events"] == exp)
    h.reset_state()
    h.state.update(halt_mode=True, halt_delay=5, halt_status=STATUS_TIMEOUT)
    rc = h.call("_nv028782rm", GPU, FALCON, 0, 0)
    check(
        "halt_timeout",
        rc == STATUS_TIMEOUT and h.state["events"] == [("t", 0, 0), ("r", 0x87100, 0), ("c", 0x76, STATUS_TIMEOUT)]
        and ("_nv047869rm", 0xE8D5084, 0x790000) in h.state["logs"],
    )
    # [A] Stock wait_halt tests raw bit 4 (0x10): 0xffffffff exits halted; 0xbadf1000 polls.
    h.reset_state()
    h.state["halt_mode"] = True
    h.state["bar0"][SEC2_BASE + 0x100] = ERR_BUS_LOSS
    rc = h.call("_nv028782rm", GPU, FALCON, 0, 0)
    check("halt_raw_bus_loss", rc == STATUS_OK and h.state["events"] == [("t", 0, 0), ("r", 0x87100, ERR_BUS_LOSS)])
    h.reset_state()
    h.state.update(halt_mode=True, halt_status=STATUS_TIMEOUT)
    h.state["bar0"][SEC2_BASE + 0x100] = ERR_PRI_FAULT
    rc = h.call("_nv028782rm", GPU, FALCON, 0, 0)
    check(
        "halt_raw_pri_fault",
        rc == STATUS_TIMEOUT and h.state["events"] == [("t", 0, 0), ("r", 0x87100, ERR_PRI_FAULT), ("c", 0x76, STATUS_TIMEOUT)],
    )

    # 4. _nv028781rm (finish)
    def setup_running(m0: int, m1: int) -> None:
        h.b(FALCON + 0x3B1, 1)
        h.b(FALCON + 0x628, m0)
        h.q(FALCON + 0x630, MAP_0 if m0 else 0)
        h.b(FALCON + 0x638, m1)
        h.q(FALCON + 0x640, MAP_1 if m1 else 0)
        h.q(FALCON + 0x648, SPACE if (m0 or m1) else 0)

    h.reset_state()
    h.b(FALCON + 0x3B1, 0)
    check("finish_not_running", h.call("_nv028781rm", GPU, FALCON, IMAGE_0, IMAGE_1) == STATUS_OK and not h.state["calls"])
    h.reset_state()
    setup_running(1, 0)
    h.state.update(halt_mode=True, halt_delay=2, halt_status=STATUS_TIMEOUT)
    rc = h.call("_nv028781rm", GPU, FALCON, IMAGE_0, IMAGE_1)
    check(
        "finish_halt_timeout_retains",
        rc == STATUS_TIMEOUT and not h.state["calls"] and h.rb(FALCON + 0x3B1) == 1 and h.rb(FALCON + 0x628) == 1
        and h.rq(FALCON + 0x648) == SPACE and ("_nv047869rm", 0xE8113C2, 0x4370000) in h.state["logs"],
    )
    h.reset_state()
    setup_running(1, 0)
    h.state["halt_mode"] = True
    rc = h.call("_nv028781rm", GPU, FALCON, IMAGE_0, IMAGE_1)
    exp_calls = [("unmap", IMAGE_0, FALCON + 0x630), ("unpin", SPACE), ("destroy", SYS_OBJ, SPACE), ("release", FALCON)]
    check(
        "finish_single_map",
        rc == STATUS_OK and h.state["calls"] == exp_calls and ("w", 0x87004, 0) in h.state["events"]
        and h.rb(FALCON + 0x3B1) == 0 and h.rb(FALCON + 0x628) == 0 and h.rq(FALCON + 0x630) == 0 and h.rq(FALCON + 0x648) == 0,
    )
    h.reset_state()
    setup_running(1, 1)
    h.state["halt_mode"] = True
    rc = h.call("_nv028781rm", GPU, FALCON, IMAGE_0, IMAGE_1)
    exp_dual = [("unmap", IMAGE_0, FALCON + 0x630), ("unmap", IMAGE_1, FALCON + 0x640), *exp_calls[1:]]
    check("finish_dual_map", rc == STATUS_OK and h.state["calls"] == exp_dual and h.rb(FALCON + 0x638) == 0 and h.rq(FALCON + 0x640) == 0)
    h.reset_state()
    setup_running(0, 0)
    h.state["halt_mode"] = True
    rc = h.call("_nv028781rm", GPU, FALCON, IMAGE_0, IMAGE_1)
    check("finish_unmapped_running", rc == STATUS_OK and not h.state["calls"] and ("w", 0x87004, 0) in h.state["events"] and h.rb(FALCON + 0x3B1) == 0)

    # 5. _nv028759rm (+ native _nv013358rm) (bind)
    for label, aperture, attr, addr, exp_54 in (
        ("vid_0", 2, 2, 0, 0x40000000), ("vid_32b", 2, 2, 0x3FDED000, 0x4003FDED),
        ("vid_33b", 2, 2, 0x17FDEC000, 0x4017FDEC), ("sys_coh", 1, 0, 0x12345000, 0x60012345),
        ("sys_ncoh", 1, 1, 0x12345000, 0x70012345),
    ):
        h.reset_state()
        h.d(HOLDER + 0x10, aperture)
        h.d(HOLDER + 0x14, attr)
        h.state.update(bind_mode=True, instance_addr=addr)
        h.state["bar0"].update({0x87048: 0xA5A50100, 0x87604: 0xDEAD00FF, 0x87090: 0x1234, 0x870A4: 0xFF00, 0x87058: 0x100, 0x87004: 0x200})
        h.b(FALCON + 0x3B5, 1)
        h.call("_nv028759rm", GPU, FALCON, 1)
        writes = [(a, v) for k, a, v in h.state["events"] if k == "w"]
        exp_w = [(0x87048, 0xA5A50101), (0x87604, 0xDEAD00FB), (0x87054, exp_54), (0x87090, 0x11234), (0x870A4, 0xFF08)]
        check(f"bind_skip_{label}", writes == exp_w and not any(k == "t" for k, _, _ in h.state["events"]), str(writes))

    h.reset_state()
    h.state.update(bind_mode=True, instance_addr=0x3FDED000, bind_req_delay=2, bind_fin_delay=1)
    h.state["bar0"].update({0x87048: 0x100, 0x87604: 0xFF, 0x87090: 0, 0x870A4: 0, 0x87058: 0x100, 0x87004: 0x200})
    h.call("_nv028759rm", GPU, FALCON, 1)
    writes = [(a, v) for k, a, v in h.state["events"] if k == "w"]
    check("bind_wait_full", [k for k, _, _ in h.state["events"] if k == "t"] == ["t", "t"] and (0x87004, 0x208) in writes and (0x87058, 0x102) in writes)
    for label, tw, expect_58 in (("req", 1, False), ("fin", 2, True)):
        h.reset_state()
        h.state.update(bind_mode=True, instance_addr=0x3FDED000, timeout_wait=tw)
        h.call("_nv028759rm", GPU, FALCON, 1)
        ev = h.state["events"]
        check(
            f"bind_{label}_timeout_diags",
            [(k, a) for k, a, _ in ev[-3:]] == [("r", 0x870A4), ("r", 0x87008), ("r", 0x870DC)]
            and any(k == "w" and a == 0x87058 for k, a, _ in ev) == expect_58,
        )

    # 6. _nv028785rm (scrub) and duplicate-local callback 0x574bd0
    for label, timeout, exp_rc in (("single_gpu", False, STATUS_OK), ("timeout", True, STATUS_TIMEOUT)):
        h.reset_state()
        h.state["scrub_timeout"] = timeout
        h.state["bar0"][0x87040] = 0x71
        rc = h.call("_nv028785rm", GPU, FALCON)
        check(
            f"scrub_{label}",
            rc == exp_rc and h.state["events"] == [("r", 0x87040, 0x71), ("w", 0x87040, 0x71)]
            and h.state["calls"] == [("poll_506", TEXT + SCRUB_CB_OFFSET, 0x56)],
        )
    h.reset_state()
    check("scrub_null_gpu", h.call("_nv028785rm", 0, FALCON) == STATUS_ERR_GENERIC)
    for dmactl, exp_cb in ((0, 1), (1, 1), (2, 0), (4, 0), (6, 0)):
        h.reset_state()
        h.state["bar0"][0x8710C] = dmactl
        check(f"scrub_cb_dmactl_{dmactl}", h.call(TEXT + SCRUB_CB_OFFSET, GPU, FALCON) == exp_cb)

    # 7. _nv043618rm (GP106 MC+0x158 enable-mask mapper)
    h.reset_state()
    check("mc_mask_null_list", h.call("_nv043618rm", GPU, MC, 0, 1, OUT_MASK, OUT_FOUND) == STATUS_INVALID_ARGUMENT)
    check("mc_mask_null_found", h.call("_nv043618rm", GPU, MC, ENG_LIST, 1, OUT_MASK, 0) == STATUS_INVALID_ARGUMENT)
    check("mc_mask_null_out", h.call("_nv043618rm", GPU, MC, ENG_LIST, 1, 0, OUT_FOUND) == STATUS_INVALID_ARGUMENT)
    h.state["engines"] = []
    check("mc_mask_empty", h.call("_nv043618rm", GPU, MC, ENG_LIST, 1, OUT_MASK, OUT_FOUND) == STATUS_INVALID_ARGUMENT)
    for eng_id, exp_bit in (
        (0x04, 0x100), (0x0E, 0x2000), (0x24, 0x40000000),
        (0x2B, 0x8), (0x4D, 0x10000000), (0x4F, 0x4), (0x50, 0x4000000),
    ):
        h.reset_state()
        h.state["engines"] = [eng_id]
        h.d(OUT_MASK, 0)
        rc = h.call("_nv043618rm", GPU, MC, ENG_LIST, 1, OUT_MASK, OUT_FOUND)
        check(f"mc_mask_eng_{eng_id:#x}", rc == STATUS_OK and struct.unpack("<I", h.cpu.mem_read(OUT_MASK, 4))[0] == exp_bit)
    for bit in (14, 22):
        h.reset_state()
        h.state.update(engines=[0x2F], fifo_bit=bit)
        h.d(OUT_MASK, 0)
        rc = h.call("_nv043618rm", GPU, MC, ENG_LIST, 1, OUT_MASK, OUT_FOUND)
        check(f"mc_mask_sec2_bit_{bit}", rc == STATUS_OK and struct.unpack("<I", h.cpu.mem_read(OUT_MASK, 4))[0] == (1 << bit))

    # 8. _nv028467rm (reset)
    for label, enable, init_en, hwcfg1, init_cap, intr_mgd in (
        ("enable_cold_cap", 1, False, HWCFG1_CAPABLE, 0, 1),
        ("enable_sticky_cap", 1, True, HWCFG1_INCAPABLE, 1, 1),
        ("disable_enabled", 0, True, HWCFG1_CAPABLE, 0, 1),
        ("disable_unmanaged", 0, True, HWCFG1_CAPABLE, 0, 0),
        ("disable_idle", 0, False, HWCFG1_CAPABLE, 0, 0),
    ):
        h.reset_state()
        h.state.update(reset_mode=True, engines=[0x2F], fifo_bit=14)
        for off, val in ((0x3A5, 1), (0x544, 1), (0x3AF, 1), (0x581, 1), (0x3A0, init_cap), (0x3A6, intr_mgd)):
            h.b(FALCON + off, val)
        h.h(FALCON + 0x582, 0x0101)
        pmc = 0x100 | ((1 << 14) if init_en else 0)
        h.state["bar0"].update({PMC_ENABLE: pmc, 0x873C0: 0x200, 0x8712C: hwcfg1, 0x87040: 0x71, 0x87048: 0x103})
        h.call("_nv028467rm", GPU, FALCON, enable)
        ev = h.state["events"]
        if enable:
            check(
                f"reset_{label}",
                ("w", PMC_ENABLE, pmc | (1 << 14)) in ev and ("w", 0x87084, 0x28C40800) in ev
                and h.rb(FALCON + 0x3A0) == int(bool(init_cap or hwcfg1 == HWCFG1_CAPABLE))
                and h.rb(FALCON + 0x3AB) == ((hwcfg1 >> 30) & 1)
                and h.rb(FALCON + 0x5D5) == ((hwcfg1 >> 4) & 3)
                and h.rb(FALCON + 0x5D4) == (((hwcfg1 << 4) | ((hwcfg1 & 0xFF) >> 6)) & 0xFF)
                and ("iface_c8",) in h.state["calls"] and ("flcn_1a0",) in h.state["calls"],
                f"cap={h.rb(FALCON + 0x3A0)} 5d5={h.rb(FALCON + 0x5D5)} ev={ev}",
            )
        elif init_en:
            exp_48 = 0x100 if intr_mgd else 0x101
            check(
                f"reset_{label}",
                ("w", 0x87048, exp_48) in ev and ("w", 0x87014, 0xFFFFFFFF) in ev and ("w", PMC_ENABLE, 0x100) in ev
                and ("iface_c8",) in h.state["calls"] and h.rh(FALCON + 0x582) == 0,
                f"ev={ev} 582={h.rh(FALCON + 0x582):#x}",
            )
        else:
            check(f"reset_{label}", not any(k == "w" for k, _, _ in ev) and h.rh(FALCON + 0x582) == 0)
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
    print(f"OK: {passed} GP106 SEC2 control Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
