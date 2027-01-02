#!/usr/bin/env python3
"""Unicorn binary oracle for GP104 PMU init sizing and IRQ service helpers.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for:
  - `_nv052179rm` -> `_nv052177rm` (plus sibling HALs `_nv052174rm`,
    `_nv052175rm`, `_nv052176rm`, `_nv052180rm`): PMU super-surface byte size
    selection by chip HAL (`0x1f` GP104 -> `0x207a00`).
  - `_nv052299rm`: PMU instance-block size (`0x1000`).
  - `_nv052618rm`: PMU plain surface size (`0x1f5b0`).
  - `_nv051829rm`: PMU kernel-side state word zero gate (`pmu+0x80 == 0`).
  - `_nv028510rm` / `_nv028663rm`: host-routed pending word
    (`IRQSTAT & IRQMASK & IRQDEST`) from Falcon offsets `+0x08`, `+0x18`, `+0x1c`.
  - `_nv052477rm`: PMU interrupt entry (NULL/bad `mc_engine_idx` checks,
    `GPU+0x54d0 & 0x10` pre-hook, disabled check, tail-call to `pmu+0x290`).
  - `_nv052510rm`: PMU interrupt service (`0x20` EXTERR, `0x40` MESSAGE with
    `0x10a094 == 0xfeedfeed` sentinel / non-deferred / deferred `_nv052479rm`,
    `pmu+0xb58`/`pmu+0xb60`, `0x10` HALT, `IRQSCLR`, `IRQSSET` re-assert).
  - `_nv052215rm`: direct `IRQSCLR` write (`0x10a004`).
  - `_nv052467rm`: clear bit 31 of `0x10a16c` after `iface+0x508`.

Fixture-supplied (hooked): diagnostics (`_nv047869rm`, `_nv046745rm`,
`_nv046747rm`), BAR0 accessors (`_nv053907rm`, `_nv053912rm`), `_nv028672rm`
(Falcon register read), `_nv030544rm`, `_nv052479rm`, and object vtable slots.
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

GP104_PMU_BASE = 0x10A000
PMU_IRQSSET = GP104_PMU_BASE + 0x00
PMU_IRQSCLR = GP104_PMU_BASE + 0x04
PMU_IRQSTAT = GP104_PMU_BASE + 0x08
PMU_IRQMASK = GP104_PMU_BASE + 0x18
PMU_IRQDEST = GP104_PMU_BASE + 0x1C
PMU_MSG_SENTINEL = GP104_PMU_BASE + 0x94
PMU_INTR_CTRL = GP104_PMU_BASE + 0x16C

IRQ_HALT, IRQ_EXTERR, IRQ_SWGEN0, IRQ_SWGEN1 = 1 << 4, 1 << 5, 1 << 6, 1 << 7
MSG_SENTINEL_FEEDFEED = 0xFEEDFEED

MC_ENGINE_IDX_PMU = 0x0E
GP104_SUPER_SURFACE_BYTES = 0x207A00
INSTANCE_BLOCK_BYTES = 0x1000
PLAIN_SURFACE_BYTES = 0x1F5B0

STATUS_OK, STATUS_INVALID_ARGUMENT = 0x00, 0x1F

TEXT, RODATA, DATA, STACK, STOP, OTHER = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000,
)
GPU, PMU, PMU_IFACE, FLCN = DATA, DATA + 0x6000, DATA + 0x8000, DATA + 0x9000
OBJ_B08, OBJ_B08_VT, OBJ_F68, OBJ_F68_VT = DATA + 0xA000, DATA + 0xB000, DATA + 0xC000, DATA + 0xD000
OBJ_610, OBJ_610_48, OBJ_MSG, OBJ_54D0 = DATA + 0xE000, DATA + 0xF000, DATA + 0x10000, DATA + 0x11000
CHIP_INFO, ENGINE_IDX_PTR = DATA + 0x12000, DATA + 0x12100
OUT_SIZE_1, OUT_SIZE_2, OUT_ALIGN, OUT_FLAGS = DATA + 0x12200, DATA + 0x12210, DATA + 0x12220, DATA + 0x12230
DATA_MAP_SIZE, DATA_RESET_SIZE = 0x14000, 0x13000

INDIRECT = STOP + 0x100
STUB_NAMES = (
    "PMU_290", "PMU_298", "PMU_2A0", "PMU_AC0", "PMU_B58", "PMU_B60",
    "B08_50", "F68_38", "IFACE_508", "FLCN_1A8", "PRE_2D8",
)
STUBS = {name: STOP + 0x200 + 0x10 * i for i, name in enumerate(STUB_NAMES)}

ROOTS = (
    "_nv052179rm", "_nv052177rm", "_nv052299rm", "_nv052618rm",
    "_nv051829rm", "_nv028510rm", "_nv028663rm", "_nv052477rm",
    "_nv052510rm", "_nv052215rm", "_nv052467rm",
)
HOOKED = (
    "_nv047868rm", "_nv047869rm", "_nv046745rm", "_nv046747rm",
    "_nv053907rm", "_nv053912rm", "_nv028672rm",
    "_nv030544rm", "_nv052479rm",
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
        pending = list(ROOTS)
        while pending:
            name = pending.pop()
            if name in executed or name in HOOKED:
                continue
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
                        if callee and callee not in HOOKED:
                            pending.append(callee)
                value = address + addend
                if kind in (2, 4):
                    value -= TEXT + off
                elif kind != 11:
                    raise RuntimeError(f"unsupported relocation kind {kind} in {name}+{off - start:#x}")
                if not (-0x80000000 <= value <= 0x7FFFFFFF):
                    raise RuntimeError(
                        f"relocation value {value:#x} out of int32 range in {name}+{off - start:#x} (sym={target.name})"
                    )
                struct.pack_into("<i", text, off, value)

        self.cpu = Uc(UC_ARCH_X86, UC_MODE_64)
        for addr, size in (
            (TEXT, (len(text) + 4095) & ~4095),
            (RODATA, (len(rodata) + 4095) & ~4095),
            (DATA, DATA_MAP_SIZE),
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
        for name in HOOKED:
            entry = TEXT + self.by_name[name]["st_value"]
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=entry, end=entry)
        for label, addr in STUBS.items():
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(label), begin=addr, end=addr)

    def reset_state(self) -> None:
        self.state = {
            "bar0": {}, "bar0_reads": [], "bar0_writes": [],
            "diagnostics": [], "calls": [],
            "pmu_disabled": False, "b58_ret": 0, "flcn_1a8_ret": 1,
            "entry_290_args": None, "pre_2d8_args": None,
            "f68_38_args": None, "deferred_args": None,
        }
        self.cpu.mem_write(DATA, bytes(DATA_RESET_SIZE))
        self.q(GPU + 0x80, CHIP_INFO)
        self.h(CHIP_INFO + 0x10, 0x1F)
        self.q(PMU + 0x200, PMU_IFACE)
        self.q(PMU + 0x290, STUBS["PMU_290"])
        self.q(PMU + 0x298, STUBS["PMU_298"])
        self.q(PMU + 0x2A0, STUBS["PMU_2A0"])
        self.q(PMU + 0xAC0, STUBS["PMU_AC0"])
        self.q(PMU + 0xB08, OBJ_B08)
        self.q(PMU + 0xB58, STUBS["PMU_B58"])
        self.q(PMU + 0xB60, STUBS["PMU_B60"])
        self.q(PMU + 0xD98, OBJ_MSG)
        self.q(PMU + 0xF68, OBJ_F68)
        self.q(OBJ_B08, OBJ_B08_VT)
        self.q(OBJ_B08_VT + 0x50, STUBS["B08_50"])
        self.q(OBJ_F68, OBJ_F68_VT)
        self.q(OBJ_F68_VT + 0x38, STUBS["F68_38"])
        self.d(OBJ_F68 + 0x9B0, 0x1234)
        self.q(PMU_IFACE + 0x18, FLCN)
        self.q(PMU_IFACE, PMU_IFACE + 0x100)
        self.q(PMU_IFACE + 0x100 + 0x508, STUBS["IFACE_508"])
        self.d(FLCN + 0x548, GP104_PMU_BASE)
        self.q(FLCN + 0x610, OBJ_610)
        self.q(OBJ_610 + 0x48, OBJ_610_48)
        self.q(OBJ_610_48 + 0x1A8, STUBS["FLCN_1A8"])
        self.q(OBJ_54D0 + 0x2D8, STUBS["PRE_2D8"])

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value)
        emu.reg_write(self._rip, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])

    def _read_bar0(self, offset: int) -> int:
        offset &= 0xFFFFFFFF
        self.state["bar0_reads"].append(offset)
        return self.state["bar0"].get(offset, 0) & 0xFFFFFFFF

    def _write_bar0(self, offset: int, val: int) -> None:
        offset &= 0xFFFFFFFF
        val &= 0xFFFFFFFF
        self.state["bar0_writes"].append((offset, val))
        self.state["bar0"][offset] = val

    def _make_hook(self, name: str):
        def run(emu, _address, _size, _unused) -> None:
            args = [emu.reg_read(r) for r in self.arg_regs]
            ret = 0
            if name == "_nv047868rm":
                self.state["diagnostics"].append(("log_68", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv047869rm":
                self.state["diagnostics"].append(("log", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv046745rm":
                self.state["diagnostics"].append(("assert", args[0] & 0xFFFFFFFF))
            elif name == "_nv046747rm":
                self.state["diagnostics"].append(("assert_status", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv053907rm":
                ret = self._read_bar0(args[3])
            elif name == "_nv053912rm":
                self._write_bar0(args[3], args[4])
            elif name == "_nv028672rm":
                ret = self._read_bar0(self.u32(FLCN + 0x548) + (args[2] & 0xFFFFFFFF))
            elif name == "_nv030544rm":
                self.state["calls"].append("_nv030544rm")
                ret = OBJ_54D0
            elif name == "_nv052479rm":
                self.state["calls"].append("_nv052479rm")
                self.state["deferred_args"] = (args[0], args[1], args[2] & 0xFFFFFFFF)
            elif name == "PMU_290":
                self.state["calls"].append("PMU_290")
                self.state["entry_290_args"] = (args[0], args[1], args[2] & 0xFFFFFFFF)
            elif name in ("PMU_298", "PMU_2A0", "PMU_B60", "IFACE_508"):
                self.state["calls"].append(name)
            elif name == "PMU_AC0":
                self.state["calls"].append(name)
                self._write_bar0(PMU_IRQSCLR, args[2])
            elif name == "PMU_B58":
                self.state["calls"].append(name)
                ret = self.state["b58_ret"]
            elif name == "B08_50":
                self.state["calls"].append(name)
                ret = 1 if self.state["pmu_disabled"] else 0
            elif name == "F68_38":
                self.state["calls"].append(name)
                self.state["f68_38_args"] = (args[0], args[1], args[2], args[3] & 0xFFFFFFFF)
            elif name == "FLCN_1A8":
                self.state["calls"].append(name)
                ret = self.state["flcn_1a8_ret"]
            elif name == "PRE_2D8":
                self.state["calls"].append("PRE_2D8")
                self.state["pre_2d8_args"] = (args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF, args[4] & 0xFFFFFFFF)
            else:
                raise AssertionError(f"unexpected hook: {name}")
            self._leave(emu, ret)

        return run

    def call(self, name: str, *arguments: int) -> int:
        for reg, val in zip(self.arg_regs, arguments, strict=False):
            self.cpu.reg_write(reg, val)
        rsp = STACK + 0xFFC8
        self.cpu.reg_write(self._rsp, rsp)
        self.cpu.reg_write(self._rbp, STACK + 0x8000)
        self.cpu.mem_write(rsp, struct.pack("<Q", STOP))
        self.cpu.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=400000)
        if self.cpu.reg_read(self._rip) != STOP:
            raise AssertionError(f"{name} did not return to STOP sentinel")
        return self.cpu.reg_read(self._rax) & 0xFFFFFFFF

    def d(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))
    def q(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<Q", val))
    def h(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<H", val & 0xFFFF))
    def u32(self, addr: int) -> int: return struct.unpack("<I", self.cpu.mem_read(addr, 4))[0]
    def u64(self, addr: int) -> int: return struct.unpack("<Q", self.cpu.mem_read(addr, 8))[0]


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def check(label: str, cond: bool, detail: str = "") -> None:
        nonlocal passed
        if not cond:
            raise AssertionError(f"FAIL [{label}]: {detail}")
        passed += 1

    # 1. _nv052179rm -> chip HAL super-surface size dispatch (GP104 = 0x1f)
    for hal, exp1, exp2 in (
        (0x1C, 0x79500, 0x79500),
        (0x1D, GP104_SUPER_SURFACE_BYTES, GP104_SUPER_SURFACE_BYTES),
        (0x1E, GP104_SUPER_SURFACE_BYTES, GP104_SUPER_SURFACE_BYTES),
        (0x1F, GP104_SUPER_SURFACE_BYTES, GP104_SUPER_SURFACE_BYTES),
        (0x20, GP104_SUPER_SURFACE_BYTES, GP104_SUPER_SURFACE_BYTES),
        (0x23, GP104_SUPER_SURFACE_BYTES, GP104_SUPER_SURFACE_BYTES),
        (0x25, 0x252700, 0x252700),
        (0x2A, 0x25C400, 0x25C400),
        (0x2B, 0x951A00, 0x552610),
    ):
        h.reset_state()
        h.h(CHIP_INFO + 0x10, hal)
        rc = h.call("_nv052179rm", GPU, OUT_SIZE_1, OUT_SIZE_2)
        got1, got2 = h.u64(OUT_SIZE_1), h.u64(OUT_SIZE_2)
        check(
            f"super_surface_hal_{hal:#x}",
            rc == STATUS_OK and got1 == exp1 and got2 == exp2,
            f"rc={rc:#x} got=({got1:#x},{got2:#x}) exp=({exp1:#x},{exp2:#x})",
        )

    for label, p1, p2 in (("null_out1", 0, OUT_SIZE_2), ("null_out2", OUT_SIZE_1, 0)):
        h.reset_state()
        rc = h.call("_nv052177rm", GPU, p1, p2)
        check(
            f"super_surface_{label}",
            rc == STATUS_INVALID_ARGUMENT and ("assert_status", 0x1F, 0x7A) in h.state["diagnostics"],
            f"rc={rc:#x} diags={h.state['diagnostics']}",
        )

    # 2. _nv052299rm (instance block bytes) & _nv052618rm (plain surface bytes)
    h.reset_state()
    rc = h.call("_nv052299rm", GPU, OUT_SIZE_1, OUT_ALIGN, OUT_FLAGS)
    check(
        "instance_block_bytes",
        rc == STATUS_OK
        and h.u64(OUT_SIZE_1) == INSTANCE_BLOCK_BYTES
        and h.u32(OUT_ALIGN) == INSTANCE_BLOCK_BYTES
        and h.u32(OUT_FLAGS) == INSTANCE_BLOCK_BYTES,
        f"rc={rc:#x} size={h.u64(OUT_SIZE_1):#x} align={h.u32(OUT_ALIGN):#x} flags={h.u32(OUT_FLAGS):#x}",
    )
    h.reset_state()
    plain = h.call("_nv052618rm", GPU)
    check("plain_surface_bytes", plain == PLAIN_SURFACE_BYTES, f"got={plain:#x} exp={PLAIN_SURFACE_BYTES:#x}")

    # 3. _nv051829rm kernel state gate (pmu+0x80 == 0)
    for st, exp in ((0, 1), (1, 0), (2, 0), (3, 0)):
        h.reset_state()
        h.d(PMU + 0x80, st)
        got = h.call("_nv051829rm", PMU) & 0xFF
        check(f"state_gate_{st}", got == exp, f"state={st} got={got} exp={exp}")

    # 4. _nv028663rm host-routed pending word: IRQSTAT & IRQMASK & IRQDEST
    expected_reads = [PMU_IRQSTAT, PMU_IRQMASK, PMU_IRQDEST]
    for label, stat, mask, dest, exp in (
        ("idle", 0, 0xFFFFFFFF, 0xFFFFFFFF, 0),
        ("swgen0", IRQ_SWGEN0, 0xFF, IRQ_SWGEN0, IRQ_SWGEN0),
        ("swgen1", IRQ_SWGEN1, 0xFF, IRQ_SWGEN1, IRQ_SWGEN1),
        ("halt", IRQ_HALT, IRQ_HALT, IRQ_HALT, IRQ_HALT),
        ("exterr", IRQ_EXTERR, IRQ_EXTERR, IRQ_EXTERR, IRQ_EXTERR),
        ("masked", IRQ_SWGEN0 | IRQ_SWGEN1, IRQ_SWGEN0, 0xFF, IRQ_SWGEN0),
        ("non_host", IRQ_SWGEN0 | IRQ_SWGEN1, 0xFF, 0, 0),
        ("raw_bus_loss", 0xFFFFFFFF, 0xFFFFFFFF, 0xFFFFFFFF, 0xFFFFFFFF),
        ("raw_pri_fault", 0xBADF1000, 0xFFFFFFFF, 0xFFFFFFFF, 0xBADF1000),
    ):
        h.reset_state()
        h.state["bar0"] = {PMU_IRQSTAT: stat, PMU_IRQMASK: mask, PMU_IRQDEST: dest}
        got = h.call("_nv028663rm", GPU, FLCN)
        check(
            f"host_pending_{label}",
            got == exp and h.state["bar0_reads"] == expected_reads,
            f"got={got:#x} exp={exp:#x}",
        )

    # 5. _nv052477rm PMU interrupt entry
    h.reset_state()
    rc = h.call("_nv052477rm", GPU, PMU, 0)
    check(
        "entry_null_idx",
        rc == 0 and ("assert", 0xCC6) in h.state["diagnostics"] and not h.state["calls"],
        f"rc={rc:#x} diags={h.state['diagnostics']} calls={h.state['calls']}",
    )
    for bad_idx in (0x0F, 0x41):
        h.reset_state()
        h.h(ENGINE_IDX_PTR, bad_idx)
        rc = h.call("_nv052477rm", GPU, PMU, ENGINE_IDX_PTR)
        check(
            f"entry_bad_idx_{bad_idx:#x}",
            rc == 0 and ("assert", 0xCC7) in h.state["diagnostics"] and not h.state["calls"],
            f"rc={rc:#x} diags={h.state['diagnostics']} calls={h.state['calls']}",
        )
    h.reset_state()
    h.h(ENGINE_IDX_PTR, MC_ENGINE_IDX_PMU)
    h.state["pmu_disabled"] = True
    rc = h.call("_nv052477rm", GPU, PMU, ENGINE_IDX_PTR)
    check("entry_disabled", rc == 0 and h.state["calls"] == ["B08_50"], f"rc={rc:#x} calls={h.state['calls']}")
    h.reset_state()
    h.h(ENGINE_IDX_PTR, MC_ENGINE_IDX_PMU)
    rc = h.call("_nv052477rm", GPU, PMU, ENGINE_IDX_PTR)
    check(
        "entry_dispatch",
        rc == 0 and h.state["calls"] == ["B08_50", "PMU_290"] and h.state["entry_290_args"] == (GPU, PMU, 0x1234),
        f"rc={rc:#x} calls={h.state['calls']} args={h.state['entry_290_args']}",
    )
    h.reset_state()
    h.cpu.mem_write(GPU + 0x54D0, b"\x10")
    h.h(ENGINE_IDX_PTR, MC_ENGINE_IDX_PMU)
    rc = h.call("_nv052477rm", GPU, PMU, ENGINE_IDX_PTR)
    check(
        "entry_pre_hook_flag_0x10",
        rc == 0
        and h.state["calls"] == ["_nv030544rm", "PRE_2D8", "B08_50", "PMU_290"]
        and h.state["pre_2d8_args"] == (0xD334DF00, 1, 1),
        f"rc={rc:#x} calls={h.state['calls']} pre={h.state['pre_2d8_args']}",
    )

    # 6. _nv052510rm PMU interrupt service (reached via _nv028510rm -> _nv028663rm)
    msg_reads = [*expected_reads, PMU_MSG_SENTINEL]
    h.reset_state()
    h.state["bar0"] = {PMU_IRQSTAT: 0, PMU_IRQMASK: 0xFFFFFFFF, PMU_IRQDEST: 0xFFFFFFFF}
    rc = h.call("_nv052510rm", GPU, PMU, 0, 0)
    check(
        "svc_idle",
        rc == 0 and not h.state["calls"] and not h.state["bar0_writes"] and h.state["bar0_reads"] == expected_reads,
        f"rc={rc:#x} calls={h.state['calls']} reads={h.state['bar0_reads']} writes={h.state['bar0_writes']}",
    )
    h.reset_state()
    h.state["bar0"] = {PMU_IRQSTAT: IRQ_SWGEN0, PMU_IRQMASK: 0xFF, PMU_IRQDEST: 0xFF, PMU_MSG_SENTINEL: MSG_SENTINEL_FEEDFEED}
    rc = h.call("_nv052510rm", GPU, PMU, 0, 0)
    check(
        "svc_msg_sentinel_feedfeed",
        rc == IRQ_SWGEN0
        and h.state["bar0_reads"] == msg_reads
        and h.state["bar0_writes"] == [(PMU_MSG_SENTINEL, 0), (PMU_IRQSCLR, IRQ_SWGEN0)]
        and h.state["calls"] == ["PMU_B58", "PMU_AC0"]
        and ("log", 0xE17B3BE, 0x34A0000) in h.state["diagnostics"],
        f"reads={h.state['bar0_reads']} writes={h.state['bar0_writes']} calls={h.state['calls']} diags={h.state['diagnostics']}",
    )
    h.reset_state()
    h.state["bar0"] = {PMU_IRQSTAT: IRQ_SWGEN0, PMU_IRQMASK: 0xFF, PMU_IRQDEST: 0xFF, PMU_MSG_SENTINEL: 0}
    rc = h.call("_nv052510rm", GPU, PMU, 0x55AA, 0)
    check(
        "svc_msg_non_deferred_complete",
        rc == IRQ_SWGEN0
        and h.state["bar0_reads"] == msg_reads
        and h.state["calls"] == ["F68_38", "PMU_B58", "PMU_AC0", "FLCN_1A8"]
        and h.state["f68_38_args"] == (GPU, OBJ_F68, OBJ_MSG, 0x55AA)
        and h.state["bar0_writes"] == [(PMU_IRQSCLR, IRQ_SWGEN0)],
        f"reads={h.state['bar0_reads']} writes={h.state['bar0_writes']} calls={h.state['calls']} args={h.state['f68_38_args']}",
    )
    h.reset_state()
    h.state["flcn_1a8_ret"] = 0
    h.state["bar0"] = {PMU_IRQSTAT: IRQ_SWGEN0, PMU_IRQMASK: 0xFF, PMU_IRQDEST: 0xFF, PMU_MSG_SENTINEL: 0}
    rc = h.call("_nv052510rm", GPU, PMU, 0, 0)
    check(
        "svc_msg_reassert_irqsset",
        rc == IRQ_SWGEN0
        and h.state["bar0_reads"] == msg_reads
        and h.state["calls"] == ["F68_38", "PMU_B58", "PMU_AC0", "FLCN_1A8"]
        and h.state["bar0_writes"] == [(PMU_IRQSCLR, IRQ_SWGEN0), (PMU_IRQSSET, IRQ_SWGEN0)],
        f"reads={h.state['bar0_reads']} writes={h.state['bar0_writes']} calls={h.state['calls']}",
    )
    h.reset_state()
    h.state["bar0"] = {PMU_IRQSTAT: IRQ_SWGEN0, PMU_IRQMASK: 0xFF, PMU_IRQDEST: 0xFF, PMU_MSG_SENTINEL: 0}
    rc = h.call("_nv052510rm", GPU, PMU, 0x33CC, 1)
    check(
        "svc_msg_deferred",
        rc == IRQ_SWGEN0
        and h.state["bar0_reads"] == msg_reads
        and h.state["bar0_writes"] == [(PMU_IRQSCLR, IRQ_SWGEN0)]
        and h.state["calls"] == ["_nv052479rm", "PMU_B58", "PMU_AC0", "FLCN_1A8"]
        and h.state["deferred_args"] == (GPU, PMU, 0x33CC),
        f"reads={h.state['bar0_reads']} writes={h.state['bar0_writes']} calls={h.state['calls']} args={h.state['deferred_args']}",
    )
    h.reset_state()
    h.state["bar0"] = {PMU_IRQSTAT: IRQ_EXTERR, PMU_IRQMASK: 0xFF, PMU_IRQDEST: 0xFF}
    rc = h.call("_nv052510rm", GPU, PMU, 0, 0)
    check(
        "svc_exterr",
        rc == IRQ_EXTERR
        and h.state["bar0_reads"] == expected_reads
        and h.state["calls"] == ["PMU_298", "PMU_B58", "PMU_AC0"]
        and h.state["bar0_writes"] == [(PMU_IRQSCLR, IRQ_EXTERR)],
        f"reads={h.state['bar0_reads']} writes={h.state['bar0_writes']} calls={h.state['calls']}",
    )
    h.reset_state()
    h.state["bar0"] = {PMU_IRQSTAT: IRQ_HALT, PMU_IRQMASK: 0xFF, PMU_IRQDEST: 0xFF}
    rc = h.call("_nv052510rm", GPU, PMU, 0, 0)
    check(
        "svc_halt",
        rc == IRQ_HALT
        and h.state["bar0_reads"] == expected_reads
        and h.state["calls"] == ["PMU_B58", "PMU_2A0", "PMU_AC0"]
        and h.state["bar0_writes"] == [(PMU_IRQSCLR, IRQ_HALT)],
        f"reads={h.state['bar0_reads']} writes={h.state['bar0_writes']} calls={h.state['calls']}",
    )
    h.reset_state()
    h.state["b58_ret"] = 1
    combined = IRQ_HALT | IRQ_EXTERR | IRQ_SWGEN0
    h.state["bar0"] = {PMU_IRQSTAT: combined, PMU_IRQMASK: 0xFF, PMU_IRQDEST: 0xFF, PMU_MSG_SENTINEL: 0}
    rc = h.call("_nv052510rm", GPU, PMU, 0, 0)
    check(
        "svc_combined_and_b60",
        rc == combined
        and h.state["bar0_reads"] == msg_reads
        and h.state["calls"] == ["PMU_298", "F68_38", "PMU_B58", "PMU_B60", "PMU_2A0", "PMU_AC0", "FLCN_1A8"]
        and h.state["bar0_writes"] == [(PMU_IRQSCLR, combined)],
        f"reads={h.state['bar0_reads']} writes={h.state['bar0_writes']} calls={h.state['calls']}",
    )
    # Stock _nv052510rm forwards raw PRI-fault/bus-loss words; Rust layers checked reads.
    for label, word, exp_reads, exp_calls in (
        ("pri_fault", 0xBADF1000, expected_reads, ["PMU_B58", "PMU_AC0"]),
        ("bus_loss", 0xFFFFFFFF, msg_reads, ["PMU_298", "F68_38", "PMU_B58", "PMU_2A0", "PMU_AC0", "FLCN_1A8"]),
    ):
        h.reset_state()
        h.state["bar0"] = {PMU_IRQSTAT: word, PMU_IRQMASK: 0xFFFFFFFF, PMU_IRQDEST: 0xFFFFFFFF}
        rc = h.call("_nv052510rm", GPU, PMU, 0, 0)
        check(
            f"svc_raw_{label}",
            rc == word and h.state["bar0_reads"] == exp_reads
            and h.state["bar0_writes"] == [(PMU_IRQSCLR, word)] and h.state["calls"] == exp_calls,
            f"rc={rc:#x} reads={h.state['bar0_reads']} writes={h.state['bar0_writes']} calls={h.state['calls']}",
        )
    # 7. _nv052215rm (IRQSCLR write) & _nv052467rm (clear bit 31 of 0x10a16c)
    h.reset_state()
    h.call("_nv052215rm", GPU, PMU, IRQ_SWGEN0 | IRQ_HALT)
    check(
        "irqsclr_write",
        h.state["bar0_writes"] == [(PMU_IRQSCLR, IRQ_SWGEN0 | IRQ_HALT)],
        f"writes={h.state['bar0_writes']}",
    )
    h.reset_state()
    h.state["bar0"] = {PMU_INTR_CTRL: 0x800000A5}
    h.call("_nv052467rm", GPU, PMU_IFACE)
    check(
        "intr_ctrl_clear_bit31",
        h.state["calls"] == ["IFACE_508"]
        and h.state["bar0_reads"] == [PMU_INTR_CTRL]
        and h.state["bar0_writes"] == [(PMU_INTR_CTRL, 0x000000A5)],
        f"calls={h.state['calls']} reads={h.state['bar0_reads']} writes={h.state['bar0_writes']}",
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
    print(f"OK: {passed} GP104 PMU init/IRQ Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
