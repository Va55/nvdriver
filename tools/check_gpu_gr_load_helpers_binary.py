#!/usr/bin/env python3
"""Unicorn binary oracle for GV100 GR load helper functions.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code in
Unicorn against Python expectations (with stubbed MMIO and helper hooks).
It does NOT compile or execute Rust source code.

Pinned stock ELF functions verified against `.symtab` (from
`src/nvidia/src/gpu/gr_load_sequence.rs`, zero overlap with existing
`tools/check_gpu_*binary.py` oracles):
  - `_nv033204rm` (0x63d510, 0x0087 bytes): GPC broadcast +0x890 zero write.
  - `_nv033207rm` (0x640050, 0x02c5 bytes): GPC MMU config (+0x880/+0x894) and
    `gpu_d2c_path` (+0x8a4/+0x8a8) gated on `_nv054322rm`/`_nv054323rm`.
  - `_nv033559rm` (0x641900, 0x0145 bytes): GPC buffer page size RMW (+0x8b0).
  - `_nv033396rm` (0x6342a0, 0x0138 bytes): `sw_non_ctx_load` list writer.
  - `_nv033420rm` (0x69a960, 0x0162 bytes): tile-map 3-bit packer (+0x980+4*w).
  - `_nv033424rm` (0x63dc40, 0x0034 bytes): leaf GPC +0x914 field writer.
  - `_nv033281rm` (0x661ec0, 0x00b8 bytes): LTC count RMW (0x408850/0x408958).
  - `_nv033291rm` (0x661dc0, 0x00f4 bytes): FBHUB active-LTC mirror copy.
  - `_nv033393rm` (0x672360, 0x017d bytes): per-GPC +0xc50 nibble packer (+0x1d0).
  - `_nv033609rm` (0x64b9c0, 0x00f5 bytes): PPC(0,0) +0x18 bit-0 enable.
  - `_nv033185rm` (0x62eb30, 0x00e2 bytes): per-LTC 4-register enable loop.
  - `_nv033075rm` (0x69c330, 0x013a bytes): TPC +0x330 info struct filler.

Fixture-hooked (not executed as native code):
  - `_nv032754rm`, `_nv047869rm`, `_nv046745rm`, `_nv046747rm`,
  - `_nv054322rm`, `_nv054323rm`, `_nv029329rm`, `_nv033236rm`, `_nv053907rm`.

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

STATUS_OK, STATUS_ERR_INVALID_ARG, STATUS_ERR_GENERIC, STATUS_ERR_ALT = 0x00, 0x1F, 0x55, 0x5A

PINNED_SYMBOLS = {
    "_nv033204rm": (0x63D510, 0x0087), "_nv033207rm": (0x640050, 0x02C5),
    "_nv033559rm": (0x641900, 0x0145), "_nv033396rm": (0x6342A0, 0x0138),
    "_nv033420rm": (0x69A960, 0x0162), "_nv033424rm": (0x63DC40, 0x0034),
    "_nv033281rm": (0x661EC0, 0x00B8), "_nv033291rm": (0x661DC0, 0x00F4),
    "_nv033393rm": (0x672360, 0x017D), "_nv033609rm": (0x64B9C0, 0x00F5),
    "_nv033185rm": (0x62EB30, 0x00E2), "_nv033075rm": (0x69C330, 0x013A),
}
ROOTS = tuple(PINNED_SYMBOLS.keys())
HOOKED = (
    "_nv032754rm", "_nv047869rm", "_nv046745rm", "_nv046747rm",
    "_nv054322rm", "_nv054323rm", "_nv029329rm", "_nv033236rm", "_nv053907rm",
)

TEXT, RODATA, DATA, STACK, STOP, OTHER = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000,
)
RSP_BASE, RBP_BASE = STACK + 0x7000, STACK + 0xE000

GPU, GR, MEMSYS, GRMGR = DATA, DATA + 0x6000, DATA + 0x8000, DATA + 0x9000
GRMGR_REC, SKIP_CTX, NETLIST_OBJ = DATA + 0x9400, DATA + 0x9800, DATA + 0x9C00
NETLIST_LIST, NETLIST_ENTRIES = DATA + 0xA000, DATA + 0xA400
TILE_ARR, OUT_BUF = DATA + 0xB000, DATA + 0xB400

UNIT_BC, UNIT_PPC, UNIT_DIRECT = DATA + 0xC000, DATA + 0xC100, DATA + 0xC200
UNIT_GPCS = tuple(DATA + 0xC400 + 0x100 * i for i in range(8))

REGIO_GR, REGIO_BC, REGIO_PPC, REGIO_DIRECT = DATA + 0xD000, DATA + 0xD100, DATA + 0xD200, DATA + 0xD300
REGIO_GPCS = tuple(DATA + 0xD400 + 0x40 * i for i in range(8))
REGIO_VT_BASE = DATA + 0xE000

INDIRECT_RAX, INDIRECT_RCX = STOP + 0x100, STOP + 0x110
STUB_NAMES = (
    "GPU_420", "GR_C78", "GR_C80", "GR_E70", "GR_E78", "GR_E80", "GR_EC8", "GR_EF8",
    "MEM_A78", "MEM_B08", "MEM_B10", "RD_GR", "WR_GR", "RD_BC", "WR_BC", "RD_PPC",
    "WR_PPC", "RD_DIRECT", "WR_DIRECT",
    *[f"RD_GPC{i}" for i in range(8)], *[f"WR_GPC{i}" for i in range(8)],
)
STUBS = {name: STOP + 0x200 + 0x10 * i for i, name in enumerate(STUB_NAMES)}
UNIT_TAGS = {
    REGIO_GR: "gr", REGIO_BC: "bc", REGIO_PPC: "ppc", REGIO_DIRECT: "direct",
    **{addr: f"gpc{i}" for i, addr in enumerate(REGIO_GPCS)},
}


def check(name: str, condition: bool, detail: str = "") -> None:
    if not condition:
        raise AssertionError(f"FAIL {name}" + (f" ({detail})" if detail else ""))


class OracleHarness:
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64, Uc
        from unicorn.x86_const import (
            UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_RAX, UC_X86_REG_RBP,
            UC_X86_REG_RCX, UC_X86_REG_RDI, UC_X86_REG_RDX, UC_X86_REG_RIP,
            UC_X86_REG_RSI, UC_X86_REG_RSP,
        )

        self._regs = {
            "rax": UC_X86_REG_RAX, "rcx": UC_X86_REG_RCX,
            "rbp": UC_X86_REG_RBP, "rip": UC_X86_REG_RIP, "rsp": UC_X86_REG_RSP,
        }
        self.arg_regs = (
            UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX,
            UC_X86_REG_RCX, UC_X86_REG_R8, UC_X86_REG_R9,
        )

        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            symtab = elf.get_section_by_name(".symtab")
            check("has_symtab", symtab is not None)
            symbols = list(symtab.iter_symbols())
            counts: dict[str, int] = {}
            self.by_name = {}
            for s in symbols:
                if s.name:
                    counts[s.name] = counts.get(s.name, 0) + 1
                    self.by_name[s.name] = s
            text_sec = elf.get_section_by_name(".text")
            rodata_sec = elf.get_section_by_name(".rodata")
            rela_sec = elf.get_section_by_name(".rela.text")
            check("has_elf_sections", None not in (text_sec, rodata_sec, rela_sec))
            text_shndx = elf.get_section_index(".text")
            rodata_shndx = elf.get_section_index(".rodata")
            for sym_name, (exp_addr, exp_size) in PINNED_SYMBOLS.items():
                sym = self.by_name.get(sym_name)
                check(f"sym_unique_{sym_name}", sym is not None and counts.get(sym_name) == 1)
                check(f"sym_text_{sym_name}", sym["st_shndx"] == text_shndx)
                check(
                    f"sym_pin_{sym_name}",
                    sym["st_value"] == exp_addr and sym["st_size"] == exp_size,
                    f"got ({sym['st_value']:#x}, {sym['st_size']:#x}), "
                    f"expected ({exp_addr:#x}, {exp_size:#x})",
                )
            for sym_name in HOOKED:
                sym = self.by_name.get(sym_name)
                check(f"hook_unique_{sym_name}", sym is not None and counts.get(sym_name) == 1)
                check(f"hook_text_{sym_name}", sym["st_shndx"] == text_shndx)
                check(f"hook_func_{sym_name}",
                      sym["st_info"]["type"] == "STT_FUNC" and sym["st_size"] > 0)

            text = bytearray(text_sec.data())
            rodata = rodata_sec.data()
            starts = sorted(
                (s["st_value"], s["st_size"], s.name)
                for s in symbols if s["st_shndx"] == text_shndx and s["st_size"]
            )
            relocations = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in rela_sec.iter_relocations()
            )

        offsets = [r[0] for r in relocations]
        entries: dict[int, tuple[int, str]] = {}
        for start, size, name in starts:
            if start in entries and name in ROOTS:
                raise AssertionError(f"duplicate .text start {start:#x} for root {name}")
            entries.setdefault(start, (size, name))
        executed: set[tuple[int, int]] = set()
        pending = [(self.by_name[n]["st_value"], self.by_name[n]["st_size"]) for n in ROOTS]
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
                    address = INDIRECT_RAX
                elif target.name == "__x86_indirect_thunk_rcx":
                    address = INDIRECT_RCX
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
                check("reloc_in_bounds", 0 <= off <= len(text) - 4)
                struct.pack_into("<i", text, off, value)

        self.cpu = Uc(UC_ARCH_X86, UC_MODE_64)
        for addr, size in (
            (TEXT, (len(text) + 0xFFF) & ~0xFFF),
            (RODATA, (len(rodata) + 0xFFF) & ~0xFFF),
            (DATA, 0x10000), (STACK, 0x10000), (STOP, 0x1000),
        ):
            self.cpu.mem_map(addr, size)
        self.cpu.mem_write(TEXT, bytes(text))
        self.cpu.mem_write(RODATA, rodata)

        self.stub_by_addr = {addr: name for name, addr in STUBS.items()}
        self.hook_by_addr = {TEXT + self.by_name[n]["st_value"]: n for n in HOOKED}
        self.state: dict = {}
        self.cpu.hook_add(UC_HOOK_CODE, self._on_code)
        self.reset()

    def wd(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def wq(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))

    def rd(self, addr: int) -> int:
        return struct.unpack("<I", self.cpu.mem_read(addr, 4))[0]

    def rq(self, addr: int) -> int:
        return struct.unpack("<Q", self.cpu.mem_read(addr, 8))[0]

    def _ret(self, value: int = 0) -> None:
        rsp = self.cpu.reg_read(self._regs["rsp"])
        self.cpu.reg_write(self._regs["rax"], value & 0xFFFFFFFFFFFFFFFF)
        self.cpu.reg_write(self._regs["rsp"], rsp + 8)
        self.cpu.reg_write(self._regs["rip"], self.rq(rsp))

    def _args(self) -> tuple[int, ...]:
        return tuple(self.cpu.reg_read(r) for r in self.arg_regs)

    def _install_regio(self, unit: int, regio: int, vt: int, rd_name: str, wr_name: str) -> None:
        self.wq(unit + 0x50, regio)
        self.wq(regio, vt)
        self.wq(vt + 0x28, STUBS[rd_name])
        self.wq(vt + 0x40, STUBS[wr_name])

    def reset(self) -> None:
        self.cpu.mem_write(DATA, b"\x00" * 0x10000)
        self.cpu.mem_write(STACK, b"\x00" * 0x10000)
        self.wq(GPU + 0x1EC0, MEMSYS)
        self.wq(GPU + 0x1FB8, GRMGR)
        self.wq(GPU + 0x420, STUBS["GPU_420"])
        self.wq(GRMGR + 0x2B0, GRMGR_REC)
        self.wq(GRMGR_REC + 0x250, SKIP_CTX)
        for off, stub in (
            (0xC78, "GR_C78"), (0xC80, "GR_C80"), (0xE70, "GR_E70"), (0xE78, "GR_E78"),
            (0xE80, "GR_E80"), (0xEC8, "GR_EC8"), (0xEF8, "GR_EF8"),
        ):
            self.wq(GR + off, STUBS[stub])
        self.wq(GR + 0x15F8, NETLIST_OBJ)
        self.wq(GR + 0x17A8, REGIO_GR)
        self.cpu.mem_write(GR + 0x160C, b"\x01")
        self.cpu.mem_write(GR + 0x159F, b"\x00")
        for off, stub in ((0xA78, "MEM_A78"), (0xB08, "MEM_B08"), (0xB10, "MEM_B10")):
            self.wq(MEMSYS + off, STUBS[stub])

        self._install_regio(UNIT_BC, REGIO_BC, REGIO_VT_BASE + 0x100, "RD_BC", "WR_BC")
        self._install_regio(UNIT_PPC, REGIO_PPC, REGIO_VT_BASE + 0x180, "RD_PPC", "WR_PPC")
        self._install_regio(UNIT_DIRECT, REGIO_DIRECT, REGIO_VT_BASE + 0x200, "RD_DIRECT", "WR_DIRECT")
        self.wq(REGIO_GR, REGIO_VT_BASE)
        self.wq(REGIO_VT_BASE + 0x28, STUBS["RD_GR"])
        self.wq(REGIO_VT_BASE + 0x40, STUBS["WR_GR"])
        for i in range(8):
            self._install_regio(UNIT_GPCS[i], REGIO_GPCS[i], REGIO_VT_BASE + 0x280 + 0x80 * i,
                                f"RD_GPC{i}", f"WR_GPC{i}")

        self.state = {
            "events": [], "logs": [], "lookup_results": [], "regs": {}, "bar0": {},
            "gpu_420": {}, "c78": 1, "c80": 0, "e80_mask": 0xF300187F,
            "ec8": 0x12345678, "ef8": 2, "mem_a78": 0, "mem_b08": 0, "mem_b10": 0,
            "plat_54322": 0, "plat_54323": 0, "skip_map": {}, "netlist_list_ptr": NETLIST_LIST,
        }

    def _on_code(self, _uc, addr: int, _size: int, _user) -> None:
        if addr == INDIRECT_RAX:
            self.cpu.reg_write(self._regs["rip"], self.cpu.reg_read(self._regs["rax"]))
        elif addr == INDIRECT_RCX:
            self.cpu.reg_write(self._regs["rip"], self.cpu.reg_read(self._regs["rcx"]))
        elif addr in self.stub_by_addr:
            self._on_stub(self.stub_by_addr[addr])
        elif addr in self.hook_by_addr:
            self._on_hook(self.hook_by_addr[addr])

    def _on_stub(self, name: str) -> None:
        a, s = self._args(), self.state
        if name == "GPU_420":
            check("gpu_420_args", a[0] == GPU)
            val = s["gpu_420"].get(a[1], 0)
            s["events"].append(("gpu_420", a[1], val))
            self._ret(val)
        elif name in ("GR_C78", "GR_C80", "GR_EC8", "GR_EF8"):
            check(f"{name.lower()}_args", a[0] == GPU and a[1] == GR)
            key = name.lower().removeprefix("gr_")
            s["events"].append((name.lower(),))
            self._ret(s[key])
        elif name in ("MEM_A78", "MEM_B08", "MEM_B10"):
            check(f"{name.lower()}_args", a[0] == GPU and a[1] == MEMSYS)
            key = name.lower()
            s["events"].append((key,))
            self._ret(s[key])
        elif name in ("GR_E70", "GR_E78"):
            check(f"{name.lower()}_args", a[0] == GPU and a[1] == GR)
            s["events"].append((name.lower(),))
            self._ret(0)
        elif name == "GR_E80":
            check("gr_e80_args", a[0] == GPU and a[1] == GR and STACK <= a[2] < STACK + 0x10000)
            s["events"].append(("gr_e80",))
            self.wd(a[2], s["e80_mask"])
            self._ret(0xDEAD)
        elif name.startswith("RD_"):
            tag = UNIT_TAGS[a[0]]
            val = s["regs"].get((tag, a[1]), 0)
            s["events"].append(("rd", tag, a[1], val))
            self._ret(val)
        elif name.startswith("WR_"):
            tag, val = UNIT_TAGS[a[0]], a[2] & 0xFFFFFFFF
            s["regs"][(tag, a[1])] = val
            s["events"].append(("wr", tag, a[1], val))
            self._ret(0)
        else:
            raise AssertionError(f"unexpected stub {name}")

    def _on_hook(self, name: str) -> None:
        a, s = self._args(), self.state
        if name == "_nv032754rm":
            gpu, gr, flag, out_ptr, desc_ptr, count = a
            check("lookup_args",
                  gpu == GPU and gr == GR and flag == 0 and count in (2, 4)
                  and STACK <= out_ptr < STACK + 0x10000
                  and STACK <= desc_ptr < STACK + 0x10000)
            descs = tuple(
                (self.rd(desc_ptr + 8 * i), self.rd(desc_ptr + 8 * i + 4))
                for i in range(count // 2)
            )
            status = s["lookup_results"].pop(0) if s["lookup_results"] else STATUS_OK
            s["events"].append(("lookup", descs, status))
            if status == STATUS_OK:
                if descs in (((1, 0xFFFFFFFF),), ((1, 0xFFFFFFFF), (2, 0xFFFFFFFF))):
                    unit = UNIT_BC
                elif descs == ((1, 0), (4, 0)):
                    unit = UNIT_PPC
                elif len(descs) == 1 and descs[0][0] == 1 and descs[0][1] < 8:
                    unit = UNIT_GPCS[descs[0][1]]
                else:
                    raise AssertionError(f"unexpected unit descs {descs!r}")
                self.wq(out_ptr, unit)
            self._ret(status)
        elif name == "_nv047869rm":
            argc = (a[1] >> 12) & 0xF
            if argc == 0:
                s["logs"].append(("_nv047869rm", a[0] & 0xFFFFFFFF, a[1] & 0xFFFFFFFF))
            else:
                s["logs"].append(("_nv047869rm", a[0] & 0xFFFFFFFF, a[1] & 0xFFFFFFFF, a[2] & 0xFFFFFFFF))
            self._ret(0)
        elif name == "_nv046745rm":
            s["logs"].append(("_nv046745rm", a[0]))
            self._ret(0)
        elif name == "_nv046747rm":
            s["logs"].append(("_nv046747rm", a[0], a[1]))
            self._ret(0)
        elif name in ("_nv054322rm", "_nv054323rm"):
            key = "plat_" + name[4:9]
            s["events"].append((key,))
            self._ret(s[key])
        elif name == "_nv029329rm":
            s["events"].append(("netlist_lookup", a[0], a[1]))
            self._ret(s["netlist_list_ptr"])
        elif name == "_nv033236rm":
            check("skip_check_args", a[0] == GPU and a[1] == GR and STACK <= a[4] < STACK + 0x10000)
            reg_addr = a[2] & 0xFFFFFFFF
            skip = s["skip_map"].get(reg_addr, 0)
            s["events"].append(("skip_check", reg_addr, a[3], a[5], skip))
            self._ret(skip)
        elif name == "_nv053907rm":
            check("bar0_rd_args",
                  a[0] == GPU + 0x4120 and a[1] == 0 and a[2] == 0
                  and a[3] in (0x100800, 0x100804) and a[4] == 0)
            val = s["bar0"].get(a[3], 0)
            s["events"].append(("bar0_rd", a[3], val))
            self._ret(val)
        else:
            raise AssertionError(f"unexpected hook {name}")

    def call(self, name: str, *args: int) -> int:
        check(f"arg_count_{name}", len(args) <= len(self.arg_regs))
        self.wq(RSP_BASE, STOP)
        self.cpu.reg_write(self._regs["rsp"], RSP_BASE)
        self.cpu.reg_write(self._regs["rbp"], RBP_BASE)
        for reg, val in zip(self.arg_regs, args):
            self.cpu.reg_write(reg, val & 0xFFFFFFFFFFFFFFFF)
        self.cpu.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=200000)
        check(
            f"stop_and_stack_{name}",
            self.cpu.reg_read(self._regs["rip"]) == STOP
            and self.cpu.reg_read(self._regs["rsp"]) == RSP_BASE + 8
            and self.cpu.reg_read(self._regs["rbp"]) == RBP_BASE,
            f"rip={self.cpu.reg_read(self._regs['rip']):#x} "
            f"rsp={self.cpu.reg_read(self._regs['rsp']):#x} "
            f"rbp={self.cpu.reg_read(self._regs['rbp']):#x}",
        )
        check(f"lookup_drained_{name}", not self.state["lookup_results"],
              f"leftover={self.state['lookup_results']}")
        return self.cpu.reg_read(self._regs["rax"]) & 0xFFFFFFFF


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def ok(name: str, condition: bool, detail: str = "") -> None:
        nonlocal passed
        check(name, condition, detail)
        passed += 1

    # Self-check: verify `check()` raises AssertionError even under `python3 -O` / `-OO`.
    try:
        check("negative_probe", False)
    except AssertionError:
        passed += 1
    else:
        raise RuntimeError("check() failed to raise AssertionError")

    # _nv033204rm: zero +0x890 write and lookup failure path.
    h.reset()
    h.state["regs"][("bc", 0x890)] = 0xCAFEBABE
    h.call("_nv033204rm", GPU, GR)
    ok("033204_writes_zero_890",
       h.state["events"] == [("lookup", ((1, 0xFFFFFFFF),), 0), ("wr", "bc", 0x890, 0)]
       and h.state["regs"][("bc", 0x890)] == 0 and not h.state["logs"])

    h.reset()
    h.state["lookup_results"] = [STATUS_ERR_GENERIC]
    h.call("_nv033204rm", GPU, GR)
    ok("033204_lookup_fail_no_mmio",
       h.state["events"] == [("lookup", ((1, 0xFFFFFFFF),), STATUS_ERR_GENERIC)]
       and h.state["logs"] == [
           ("_nv047869rm", 0x0E474F82, 0x236A1000, STATUS_ERR_GENERIC),
           ("_nv046747rm", STATUS_ERR_GENERIC, 0x236A),
       ])

    # _nv033207rm: standard, c78=0, lookup fails, d2c paths (54322 / 54323 / gr+159f / guards).
    h.reset()
    h.state.update(c78=1, mem_a78=0x5A5A5A5A, e80_mask=0xF300187F)
    rc = h.call("_nv033207rm", GPU, GR)
    ok("033207_standard_path", rc == STATUS_OK and h.state["events"] == [
        ("lookup", ((1, 0xFFFFFFFF),), 0), ("gr_c78",), ("lookup", ((1, 0xFFFFFFFF),), 0),
        ("mem_a78",), ("gr_e80",), ("wr", "bc", 0x880, 0x5200185A), ("gr_e70",), ("gr_e78",),
        ("wr", "bc", 0x894, 0), ("plat_54322",), ("plat_54323",),
    ] and not h.state["logs"], f"rc={rc:#x} ev={h.state['events']}")

    h.reset()
    h.state["c78"] = 0
    rc = h.call("_nv033207rm", GPU, GR)
    ok("033207_zero_gpc_skips_mmu_writes", rc == STATUS_OK and h.state["events"] == [
        ("lookup", ((1, 0xFFFFFFFF),), 0), ("gr_c78",), ("plat_54322",), ("plat_54323",),
    ] and not h.state["logs"])

    h.reset()
    h.state["lookup_results"] = [STATUS_ERR_GENERIC]
    rc = h.call("_nv033207rm", GPU, GR)
    ok("033207_first_lookup_fail",
       rc == STATUS_ERR_GENERIC
       and h.state["events"] == [("lookup", ((1, 0xFFFFFFFF),), STATUS_ERR_GENERIC)]
       and h.state["logs"] == [
           ("_nv047869rm", 0x0E474F82, 0x2B8E1000, STATUS_ERR_GENERIC),
           ("_nv046747rm", STATUS_ERR_GENERIC, 0x2B8E),
       ])

    h.reset()
    h.state["lookup_results"] = [STATUS_OK, STATUS_ERR_ALT]
    rc = h.call("_nv033207rm", GPU, GR)
    ok("033207_second_lookup_fail", rc == STATUS_ERR_ALT and h.state["events"] == [
        ("lookup", ((1, 0xFFFFFFFF),), 0), ("gr_c78",),
        ("lookup", ((1, 0xFFFFFFFF),), STATUS_ERR_ALT),
    ] and h.state["logs"] == [
        ("_nv047869rm", 0x0E474F82, 0x2B9A1000, STATUS_ERR_ALT),
        ("_nv046747rm", STATUS_ERR_ALT, 0x2B9A),
    ])

    h.reset()
    h.state.update(c78=0, plat_54322=1)
    h.wd(GPU + 0xD2C, 10)
    h.wd(GPU + 0xD30, 1)
    h.state["regs"][("bc", 0x8A4)] = 0x10000002
    rc = h.call("_nv033207rm", GPU, GR)
    ok("033207_d2c_54322_no_159f", rc == STATUS_OK and h.state["events"] == [
        ("lookup", ((1, 0xFFFFFFFF),), 0), ("gr_c78",), ("plat_54322",),
        ("rd", "bc", 0x8A4, 0x10000002), ("wr", "bc", 0x8A4, 0x10400002),
    ] and not h.state["logs"])

    h.reset()
    h.state.update(c78=0, plat_54322=0, plat_54323=1)
    h.wd(GPU + 0xD2C, 10)
    h.wd(GPU + 0xD30, 1)
    h.cpu.mem_write(GR + 0x159F, b"\x01")
    h.state["regs"][("bc", 0x8A4)] = 0x80000002
    h.state["regs"][("bc", 0x8A8)] = 0x00000105
    rc = h.call("_nv033207rm", GPU, GR)
    ok("033207_d2c_54323_with_159f", rc == STATUS_OK and h.state["events"] == [
        ("lookup", ((1, 0xFFFFFFFF),), 0), ("gr_c78",), ("plat_54322",), ("plat_54323",),
        ("rd", "bc", 0x8A4, 0x80000002), ("wr", "bc", 0x8A4, 0x80400002),
        ("rd", "bc", 0x8A8, 0x00000105), ("wr", "bc", 0x8A8, 0x00038105),
        ("rd", "bc", 0x8A4, 0x80400002), ("wr", "bc", 0x8A4, 0x80400001),
    ] and not h.state["logs"])

    for tag, p22, p23, d2c, d30 in (
        ("bad_d2c_54322", 1, 0, 9, 1),
        ("bad_d30_54322", 1, 0, 10, 2),
        ("bad_d2c_54323", 0, 1, 9, 1),
    ):
        h.reset()
        h.state.update(c78=0, plat_54322=p22, plat_54323=p23)
        h.wd(GPU + 0xD2C, d2c)
        h.wd(GPU + 0xD30, d30)
        rc = h.call("_nv033207rm", GPU, GR)
        exp_ev = [("lookup", ((1, 0xFFFFFFFF),), 0), ("gr_c78",), ("plat_54322",)]
        if p23:
            exp_ev.append(("plat_54323",))
        ok(f"033207_d2c_guard_{tag}",
           rc == STATUS_OK and h.state["events"] == exp_ev and not h.state["logs"])

    # _nv033559rm: c78=0, 64-bit page sizes, high-bits sentinel, lookup fail.
    h.reset()
    h.state["c78"] = 0
    h.call("_nv033559rm", GPU, GR, 0x10000)
    ok("033559_zero_gpc_noop", h.state["events"] == [("gr_c78",)] and not h.state["logs"])

    for size, code in ((0x1000, 0), (0x10000, 1), (0x20000, 2)):
        h.reset()
        h.state["regs"][("bc", 0x8B0)] = 0xA5060123
        h.call("_nv033559rm", GPU, GR, size)
        exp = (0xA5060123 & 0xFFF9FFFF) | (code << 17)
        ok(f"033559_size_{size:#x}", h.state["events"] == [
            ("gr_c78",), ("lookup", ((1, 0xFFFFFFFF),), 0),
            ("rd", "bc", 0x8B0, 0xA5060123), ("wr", "bc", 0x8B0, exp),
        ] and h.state["regs"][("bc", 0x8B0)] == exp and not h.state["logs"],
           f"ev={h.state['events']}")

    h.reset()
    h.state["regs"][("bc", 0x8B0)] = 0x12360456
    h.call("_nv033559rm", GPU, GR, 0x100010000)
    ok("033559_full_64bit_unexpected_size",
       h.state["events"] == [
           ("gr_c78",), ("lookup", ((1, 0xFFFFFFFF),), 0),
           ("rd", "bc", 0x8B0, 0x12360456), ("wr", "bc", 0x8B0, 0x12300456),
       ]
       and h.state["regs"][("bc", 0x8B0)] == 0x12300456
       and h.state["logs"] == [
           ("_nv047869rm", 0x0E9B4B89, 0x7B0000),
           ("_nv046745rm", 0x7B),
       ],
       f"ev={h.state['events']}")

    h.reset()
    h.state["lookup_results"] = [STATUS_ERR_GENERIC]
    h.call("_nv033559rm", GPU, GR, 0x10000)
    ok("033559_lookup_fail",
       h.state["events"] == [("gr_c78",), ("lookup", ((1, 0xFFFFFFFF),), STATUS_ERR_GENERIC)]
       and h.state["logs"] == [
           ("_nv047869rm", 0x0E9B4B89, 0x731000, STATUS_ERR_GENERIC),
           ("_nv046747rm", STATUS_ERR_GENERIC, 0x73),
       ])

    # _nv033396rm: GPC present, GPC absent filtering, null skip ctx, empty list.
    def setup_netlist(items: tuple[tuple[int, int], ...]) -> None:
        h.wq(NETLIST_LIST + 0x1F0, NETLIST_ENTRIES)
        h.wd(NETLIST_LIST + 0x1F8, len(items))
        for i, (addr, val) in enumerate(items):
            h.wd(NETLIST_ENTRIES + 8 * i, addr)
            h.wd(NETLIST_ENTRIES + 8 * i + 4, val)

    entries = ((0x404000, 0x11223344), (0x404004, 0x55667788), (0x404008, 0xAABBCCDD))
    h.reset()
    setup_netlist(entries)
    h.call("_nv033396rm", GPU, GR)
    ok("033396_gpc_present_writes_all", h.state["events"] == [
        ("netlist_lookup", NETLIST_OBJ, 0x18), ("gr_c78",), ("wr", "gr", 0x404000, 0x11223344),
        ("gr_c78",), ("wr", "gr", 0x404004, 0x55667788), ("gr_c78",),
        ("wr", "gr", 0x404008, 0xAABBCCDD),
    ] and not h.state["logs"], f"ev={h.state['events']}")

    h.reset()
    setup_netlist(entries)
    h.state.update(c78=0, skip_map={0x404000: 0, 0x404004: 1, 0x404008: 0})
    h.call("_nv033396rm", GPU, GR)
    ok("033396_gpc_absent_filters",
       [e for e in h.state["events"] if e[0] == "wr"]
       == [("wr", "gr", 0x404000, 0x11223344), ("wr", "gr", 0x404008, 0xAABBCCDD)]
       and [e for e in h.state["events"] if e[0] == "skip_check"] == [
           ("skip_check", 0x404000, SKIP_CTX, 1, 0),
           ("skip_check", 0x404004, SKIP_CTX, 1, 1),
           ("skip_check", 0x404008, SKIP_CTX, 1, 0),
       ] and not h.state["logs"])

    h.reset()
    setup_netlist(entries)
    h.wq(GRMGR_REC + 0x250, 0)
    h.call("_nv033396rm", GPU, GR)
    ok("033396_null_skip_ctx_bails",
       h.state["events"] == [("netlist_lookup", NETLIST_OBJ, 0x18)]
       and h.state["logs"] == [
           ("_nv047869rm", 0x0E474F82, 0x12210000),
           ("_nv046745rm", 0x1221),
       ])

    h.reset()
    h.wd(NETLIST_LIST + 0x1F8, 0)
    h.call("_nv033396rm", GPU, GR)
    ok("033396_empty_list_noop",
       h.state["events"] == [("netlist_lookup", NETLIST_OBJ, 0x18)] and not h.state["logs"])

    # _nv033420rm: 2-word tile-map packer, zero product, lookup fail.
    h.reset()
    h.state["gpu_420"] = {0x14: 3, 0x17: 3}
    vals = [0xF1, 2, 0x83, 4, 5, 6, 7, 0xFF, 0, 1, 2, 3, 4, 5, 6, 9]
    for i, v in enumerate(vals):
        h.wd(TILE_ARR + 4 * i, v)
    rc = h.call("_nv033420rm", GPU, GR, TILE_ARR)
    w0 = sum((vals[i] & 7) << (4 * i) for i in range(8))
    w1 = sum((vals[8 + i] & 7) << (4 * i) for i in range(8))
    ok("033420_packs_two_words_masked", rc == STATUS_OK and h.state["events"] == [
        ("lookup", ((1, 0xFFFFFFFF),), 0), ("gpu_420", 0x14, 3), ("gpu_420", 0x17, 3),
        ("wr", "bc", 0x980, w0), ("wr", "bc", 0x984, w1),
    ] and not h.state["logs"])

    h.reset()
    h.state["gpu_420"] = {0x14: 0, 0x17: 6}
    rc = h.call("_nv033420rm", GPU, GR, TILE_ARR)
    ok("033420_zero_words_noop",
       rc == STATUS_OK
       and h.state["events"] == [
           ("lookup", ((1, 0xFFFFFFFF),), 0), ("gpu_420", 0x14, 0), ("gpu_420", 0x17, 6),
       ] and not h.state["logs"])

    h.reset()
    h.state["lookup_results"] = [STATUS_ERR_ALT]
    rc = h.call("_nv033420rm", GPU, GR, TILE_ARR)
    ok("033420_lookup_fail",
       rc == STATUS_ERR_ALT
       and h.state["events"] == [("lookup", ((1, 0xFFFFFFFF),), STATUS_ERR_ALT)]
       and h.state["logs"] == [
           ("_nv047869rm", 0x0E1B159B, 0x5841000, STATUS_ERR_ALT),
           ("_nv046747rm", STATUS_ERR_ALT, 0x584),
       ])

    # _nv033424rm: leaf GPC +0x914 packer.
    h.reset()
    h.call("_nv033424rm", GPU, GR, UNIT_DIRECT, 0xF5, 0xFA)
    ok("033424_packs_914",
       h.state["events"] == [("wr", "direct", 0x914, 0x50A)] and not h.state["logs"])

    # _nv033281rm: three_d=0 noop and RMW 0x408850/0x408958.
    h.reset()
    h.cpu.mem_write(GR + 0x160C, b"\x00")
    h.call("_nv033281rm", GPU, GR)
    ok("033281_three_d_clear_noop", h.state["events"] == [] and not h.state["logs"])

    h.reset()
    h.state["mem_b10"] = 0x1B
    h.state["regs"][("gr", 0x408850)] = 0xDEAD1234
    h.state["regs"][("gr", 0x408958)] = 0xBEEF5678
    h.call("_nv033281rm", GPU, GR)
    ok("033281_rmw_ltc_count", h.state["events"] == [
        ("mem_b10",), ("rd", "gr", 0x408850, 0xDEAD1234), ("wr", "gr", 0x408850, 0xDEAD123B),
        ("rd", "gr", 0x408958, 0xBEEF5678), ("wr", "gr", 0x408958, 0xBEEF567B),
    ] and not h.state["logs"])

    # _nv033291rm: FBHUB active-LTC mirror (full 32-bit unsigned) and lookup fail.
    h.reset()
    h.state["bar0"] = {0x100800: 0x80000008, 0x100804: 0xA000005A}
    h.call("_nv033291rm", GPU, GR)
    ok("033291_mirrors_fbhub_ltcs", h.state["events"] == [
        ("lookup", ((1, 0xFFFFFFFF),), 0), ("bar0_rd", 0x100800, 0x80000008),
        ("wr", "bc", 0x8AC, 0x80000008), ("bar0_rd", 0x100804, 0xA000005A),
        ("wr", "bc", 0x33C, 0xA000005A),
    ] and not h.state["logs"])

    h.reset()
    h.state["lookup_results"] = [STATUS_ERR_GENERIC]
    h.call("_nv033291rm", GPU, GR)
    ok("033291_lookup_fail",
       h.state["events"] == [("lookup", ((1, 0xFFFFFFFF),), STATUS_ERR_GENERIC)]
       and h.state["logs"] == [
           ("_nv047869rm", 0x0E1F97F4, 0x371000, STATUS_ERR_GENERIC),
           ("_nv046747rm", STATUS_ERR_GENERIC, 0x37),
       ])

    # _nv033393rm: three_d=0, 6 GPCs, per-GPC fail, bc fail, c80=0.
    h.reset()
    h.cpu.mem_write(GR + 0x160C, b"\x00")
    h.call("_nv033393rm", GPU, GR)
    ok("033393_three_d_clear_noop", h.state["events"] == [] and not h.state["logs"])

    h.reset()
    h.state["c80"] = 6
    nibbles = [0xF1, 0x22, 0x33, 0x44, 0x55, 0xF6]
    for i, val in enumerate(nibbles):
        h.state["regs"][(f"gpc{i}", 0xC50)] = val
    h.call("_nv033393rm", GPU, GR)
    exp_nib = sum((v & 0xF) << (4 * i) for i, v in enumerate(nibbles))
    exp_ev = [("lookup", ((1, 0xFFFFFFFF),), 0)]
    for i, val in enumerate(nibbles):
        exp_ev.extend([("gr_c80",), ("lookup", ((1, i),), 0), ("rd", f"gpc{i}", 0xC50, val)])
    exp_ev.extend([("gr_c80",), ("wr", "bc", 0x1D0, exp_nib)])
    ok("033393_packs_6_gpcs",
       h.state["regs"][("bc", 0x1D0)] == exp_nib
       and h.state["events"] == exp_ev and not h.state["logs"])

    h.reset()
    h.state.update(c80=3, lookup_results=[STATUS_OK, STATUS_OK, STATUS_ERR_ALT])
    h.state["regs"][("bc", 0x1D0)] = 0xDEADBEEF
    h.call("_nv033393rm", GPU, GR)
    ok("033393_gpc_lookup_fail_aborts",
       h.state["regs"][("bc", 0x1D0)] == 0xDEADBEEF
       and h.state["events"] == [
           ("lookup", ((1, 0xFFFFFFFF),), 0),
           ("gr_c80",), ("lookup", ((1, 0),), 0), ("rd", "gpc0", 0xC50, 0),
           ("gr_c80",), ("lookup", ((1, 1),), STATUS_ERR_ALT),
       ] and h.state["logs"] == [
           ("_nv047869rm", 0x0ECC1B79, 0x1001000, STATUS_ERR_ALT),
           ("_nv046747rm", STATUS_ERR_ALT, 0x100),
       ])

    h.reset()
    h.state.update(c80=2, lookup_results=[STATUS_ERR_GENERIC])
    h.call("_nv033393rm", GPU, GR)
    ok("033393_bc_lookup_fail",
       h.state["events"] == [("lookup", ((1, 0xFFFFFFFF),), STATUS_ERR_GENERIC)]
       and h.state["logs"] == [
           ("_nv047869rm", 0x0ECC1B79, 0xF71000, STATUS_ERR_GENERIC),
           ("_nv046747rm", STATUS_ERR_GENERIC, 0xF7),
       ])

    h.reset()
    h.state["c80"] = 0
    h.state["regs"][("bc", 0x1D0)] = 0xDEADBEEF
    h.call("_nv033393rm", GPU, GR)
    ok("033393_zero_gpcs_writes_zero",
       h.state["regs"][("bc", 0x1D0)] == 0 and not h.state["logs"])

    # _nv033609rm: guards, PPC(0,0)+0x18 bit-0 enable, lookup fail.
    h.reset()
    h.state["c80"] = 0
    h.call("_nv033609rm", GPU, GR)
    ok("033609_zero_gpcs_noop", h.state["events"] == [("gr_c80",)] and not h.state["logs"])

    h.reset()
    h.state["c80"] = 1
    h.cpu.mem_write(GR + 0x160C, b"\x00")
    h.call("_nv033609rm", GPU, GR)
    ok("033609_three_d_clear_noop", h.state["events"] == [("gr_c80",)] and not h.state["logs"])

    h.reset()
    h.state["c80"] = 2
    h.state["regs"][("ppc", 0x18)] = 0xABCD0004
    h.call("_nv033609rm", GPU, GR)
    ok("033609_sets_ppc_bit0", h.state["events"] == [
        ("gr_c80",), ("lookup", ((1, 0), (4, 0)), 0),
        ("rd", "ppc", 0x18, 0xABCD0004), ("wr", "ppc", 0x18, 0xABCD0005),
    ] and not h.state["logs"])

    h.reset()
    h.state.update(c80=1, lookup_results=[STATUS_ERR_GENERIC])
    h.call("_nv033609rm", GPU, GR)
    ok("033609_lookup_fail",
       h.state["events"] == [("gr_c80",), ("lookup", ((1, 0), (4, 0)), STATUS_ERR_GENERIC)]
       and h.state["logs"] == [
           ("_nv047869rm", 0x0E65E4FC, 0x1A5C1000, STATUS_ERR_GENERIC),
           ("_nv046747rm", STATUS_ERR_GENERIC, 0x1A5C),
       ])

    # _nv033185rm: guards, 3-LTC pattern, 32-bit wrapping stride.
    h.reset()
    h.cpu.mem_write(GR + 0x160C, b"\x00")
    h.call("_nv033185rm", GPU, GR)
    ok("033185_three_d_clear_noop", h.state["events"] == [] and not h.state["logs"])

    h.reset()
    h.state["mem_b08"] = 0
    h.call("_nv033185rm", GPU, GR)
    ok("033185_zero_ltc_noop", h.state["events"] == [("mem_b08",)] and not h.state["logs"])

    h.reset()
    h.state["mem_b08"] = 3
    h.wd(GR + 0x188C, 0x1000)
    h.call("_nv033185rm", GPU, GR)
    exp_writes = []
    for i in range(3):
        base = 0x410144 + i * 0x1000
        exp_writes.extend([
            ("wr", "gr", base, 0x40000000), ("wr", "gr", base - 0xD4, 0x40000000),
            ("wr", "gr", base + 0xC0, 0xFFFFFFFF), ("wr", "gr", base + 0xC4, 0xFFFFFFFF),
        ])
    ok("033185_three_ltc_pattern",
       h.state["events"] == [("mem_b08",), *exp_writes] and not h.state["logs"])

    h.reset()
    h.state["mem_b08"] = 2
    h.wd(GR + 0x188C, 0xFFF00000)
    h.call("_nv033185rm", GPU, GR)
    b0, b1 = 0x410144, (0x410144 + 0xFFF00000) & 0xFFFFFFFF
    ok("033185_wraps_stride_u32", h.state["events"] == [
        ("mem_b08",),
        ("wr", "gr", b0, 0x40000000), ("wr", "gr", b0 - 0xD4, 0x40000000),
        ("wr", "gr", b0 + 0xC0, 0xFFFFFFFF), ("wr", "gr", b0 + 0xC4, 0xFFFFFFFF),
        ("wr", "gr", b1, 0x40000000), ("wr", "gr", (b1 - 0xD4) & 0xFFFFFFFF, 0x40000000),
        ("wr", "gr", (b1 + 0xC0) & 0xFFFFFFFF, 0xFFFFFFFF),
        ("wr", "gr", (b1 + 0xC4) & 0xFFFFFFFF, 0xFFFFFFFF),
    ] and not h.state["logs"])

    # _nv033075rm: null out, lookup fail, full 0x24-byte struct fill + trailing canary.
    h.reset()
    rc = h.call("_nv033075rm", GPU, GR, 0)
    ok("033075_null_out_returns_1f",
       rc == STATUS_ERR_INVALID_ARG and h.state["events"] == []
       and h.state["logs"] == [
           ("_nv047869rm", 0x0E1B159B, 0xA360000),
           ("_nv046745rm", 0xA36),
       ])

    h.reset()
    h.state["lookup_results"] = [STATUS_ERR_ALT]
    for off in range(0, 0x28, 4):
        h.wd(OUT_BUF + off, 0xA5A5A5A5)
    rc = h.call("_nv033075rm", GPU, GR, OUT_BUF)
    ok("033075_lookup_fail_preserves_out",
       rc == STATUS_ERR_ALT
       and h.state["events"] == [("lookup", ((1, 0xFFFFFFFF), (2, 0xFFFFFFFF)), STATUS_ERR_ALT)]
       and [h.rd(OUT_BUF + off) for off in range(0, 0x28, 4)] == [0xA5A5A5A5] * 10
       and h.state["logs"] == [
           ("_nv047869rm", 0x0E1B159B, 0xA381000, STATUS_ERR_ALT),
           ("_nv046747rm", STATUS_ERR_ALT, 0xA38),
       ],
       f"ev={h.state['events']}")

    h.reset()
    h.state.update(ef8=3, ec8=0xCAFE0042)
    h.state["regs"][("bc", 0x330)] = 0x7AB0002B  # >>20=0x7ab; &0xff=43; 43//3=14
    for off in range(0, 0x28, 4):
        h.wd(OUT_BUF + off, 0xDEADBEEF)
    rc = h.call("_nv033075rm", GPU, GR, OUT_BUF)
    got_words = [h.rd(OUT_BUF + off) for off in range(0, 0x28, 4)]
    exp_words = [0x7AB, 0, 0, 14, 0x20, 0xA0, 0xA0, 0xDEADBEEF, 0xCAFE0042, 0xDEADBEEF]
    ok("033075_fills_struct_exact", rc == STATUS_OK and h.state["events"] == [
        ("lookup", ((1, 0xFFFFFFFF), (2, 0xFFFFFFFF)), 0),
        ("gr_ef8",), ("rd", "bc", 0x330, 0x7AB0002B), ("gr_ec8",),
    ] and got_words == exp_words and not h.state["logs"], f"got={got_words} exp={exp_words}")

    return passed


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Unicorn binary oracle for GV100 GR load helper functions."
    )
    parser.add_argument("--binary", type=Path, default=None,
                        help="Path to stock 580.178.04 nv-kernel.o_binary.")
    parser.add_argument("--skip-if-missing", action="store_true",
                        help="Exit 0 if nv-kernel.o_binary (explicit or resolved) is absent.")
    args = parser.parse_args()
    binary = args.binary if args.binary is not None else resolve_580_binary()
    if not binary.is_file():
        msg = f"reference 580.178.04 binary not found: {binary}"
        if args.skip_if_missing:
            print(f"SKIP: {msg}")
            return 0
        print(f"ERROR: {msg}", file=sys.stderr)
        return 1
    verify_580_binary(binary, REFERENCE_580_SHA256)
    passed = run_checks(OracleHarness(binary))
    print(f"OK: {passed} GR load helper Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
