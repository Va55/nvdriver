#!/usr/bin/env python3
"""Unicorn binary oracle for 9 uncovered stock helpers cited in `gr_level.rs`.

SCOPE: Executes stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code in
Unicorn against explicit Python expectations (with stubbed RM callbacks,
registry queries, and memory/copy helpers). It does NOT compile or execute
Rust source code and touches no hardware.

Pinned stock functions executed directly in Unicorn:
  - `_nv027554rm` (`0x62b290`, 43 B): FECS Falcon register base getter.
  - `_nv029814rm` (`0x62d650`, 43 B): GPCCS Falcon register base getter.
  - `_nv033629rm` (`0x666c70`, 227 B): Graphics VBIOS override applier.
  - `_nv040300rm` (`0x51aa20`, 403 B): KernelFifo engine table lookup.
  - `_nv042845rm` (`0x9101b0`, 2,868 B): LPWR PG control initializer.
  - `_nv042920rm` (`0x910d70`, 86 B): LPWR disable-all-controls walker.
  - `_nv052489rm` (`0xc8ba80`, 10 B): GV100 PMU `+0x340` stub (`0x56`).
  - `_nv059933rm` (`0x25d670`, 4,335 B): VBIOS image acquisition end path
    (`OBJVBIOS+0x124c` via real `_nv059989rm` and `OBJVBIOS+0x1250` walk).
  - `_nv060166rm` (`0x25a210`, 45 B): VBIOS byte reader (via real
    `_nv060179rm` and `_nv000068rm`).

Also executed directly as real callees of the roots above:
  - `_nv014037rm` (`0x90ffc0`, 392 B), `_nv042922rm` (`0x910150`, 96 B),
    `_nv059989rm` (`0x25d600`, 102 B), `_nv060179rm` (`0x25a180`, 144 B),
    `_nv000068rm` (`0x24d4f0`, 284 B), `_nv000069rm` (`0x24d010`, 186 B),
    and `_nv000070rm` (`0x24d310`, 279 B).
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

from _binary_path import REFERENCE_580_SHA256, resolve_580_binary, verify_580_binary

STATUS_OK, STATUS_INVALID_ARGUMENT, STATUS_OUT_OF_IMAGE = 0x0000, 0x001F, 0x0037
STATUS_INVALID_STATE, STATUS_NOT_SUPPORTED = 0x0040, 0x0056

FECS_BASE, GPCCS_BASE = 0x409000, 0x41A000
PG_CONTROLS_ALL, PG_CONTROL_0_FEATURES = 0x1FFFF7, 0x53FC9FBE
LOG_GR, LOG_KFIFO, LOG_VBIOS = 0x0E15D455, 0x0E10D3B8, 0x0EDF7895

TEXT, RODATA, RODATA_SIZE = 0x10000000, 0x20000000, 0x10000
DATA, DATA_SIZE, STACK, STACK_SIZE, STOP = 0x30000000, 0x20000, 0x40000000, 0x10000, 0x50000000
INDIRECT, THUNK_BASE = STOP + 0x100, STOP + 0x200

GPU, GR, FALCON, KFIFO, TABLE = DATA, DATA + 0x7000, DATA + 0x9000, DATA + 0xA000, DATA + 0xB000
LPWR, PG, PMU, VBIOS = DATA + 0xC000, DATA + 0xE000, DATA + 0x10000, DATA + 0x11000
REG_OBJ, REG_VTABLE = DATA + 0x13000, DATA + 0x13100
OUT_BUF, IN_BUF, NODES_BASE, HEAP_BASE = DATA + 0x13400, DATA + 0x13800, DATA + 0x14000, DATA + 0x15000

PINNED_SYMBOLS: dict[str, tuple[int, int]] = {
    "_nv027554rm": (0x62B290, 0x2B), "_nv029814rm": (0x62D650, 0x2B),
    "_nv033629rm": (0x666C70, 0xE3), "_nv040300rm": (0x51AA20, 0x193),
    "_nv042845rm": (0x9101B0, 0xB34), "_nv042920rm": (0x910D70, 0x56),
    "_nv052489rm": (0xC8BA80, 0x0A), "_nv059933rm": (0x25D670, 0x10EF),
    "_nv060166rm": (0x25A210, 0x2D),
    # Real callees executed directly (no stubs).
    "_nv014037rm": (0x90FFC0, 0x188), "_nv042922rm": (0x910150, 0x60),
    "_nv059989rm": (0x25D600, 0x66), "_nv060179rm": (0x25A180, 0x90),
    "_nv000068rm": (0x24D4F0, 0x11C), "_nv000069rm": (0x24D010, 0xBA),
    "_nv000070rm": (0x24D310, 0x117),
}
ROOTS = tuple(PINNED_SYMBOLS)

ZERO_HOOKS = (
    "_nv000306rm", "_nv000892rm", "_nv000893rm", "_nv017038rm", "_nv017041rm",
    "_nv030477rm", "_nv047867rm", "_nv047868rm", "_nv049742rm", "_nv049785rm",
    "_nv049790rm", "_nv049791rm", "_nv049845rm", "_nv049858rm", "_nv049860rm",
    "_nv053224rm", "_nv053226rm", "_nv055309rm", "_nv055310rm", "_nv059839rm",
    "_nv059881rm", "_nv059884rm",
)
HOOKED = (
    "_nv000194rm", "_nv000333rm", "_nv005245rm", "_nv016399rm", "_nv042832rm",
    "_nv042939rm", "_nv042940rm", "_nv046745rm", "_nv046747rm", "_nv047869rm",
    "_nv049086rm", "_nv049610rm", "_nv049612rm", "_nv049786rm", "_nv052687rm",
    "_nv052695rm", "_nv052701rm", "_nv052705rm", "_nv054392rm", "_nv059879rm",
    "_nv060125rm", "_nv060180rm",
) + ZERO_HOOKS


def require(cond: bool, msg: str) -> None:
    """Explicit runtime check that cannot be stripped by Python -O/-OO."""
    if not cond:
        raise RuntimeError(msg)


class Counter:
    def __init__(self) -> None:
        self.passed = 0

    def ok(self, cond: bool, msg: str) -> None:
        require(cond, msg)
        self.passed += 1


class OracleHarness:
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64, Uc
        from unicorn.x86_const import (
            UC_X86_REG_R8,
            UC_X86_REG_R9,
            UC_X86_REG_RAX,
            UC_X86_REG_RBP,
            UC_X86_REG_RCX,
            UC_X86_REG_RDI,
            UC_X86_REG_RDX,
            UC_X86_REG_RIP,
            UC_X86_REG_RSI,
            UC_X86_REG_RSP,
        )

        self._uc_hook_code = UC_HOOK_CODE
        self._rax, self._rbp, self._rip, self._rsp = (
            UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RIP, UC_X86_REG_RSP,
        )
        self.arg_regs = (
            UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX,
            UC_X86_REG_RCX, UC_X86_REG_R8, UC_X86_REG_R9,
        )

        ro_blob = bytearray()
        ro_map: dict[tuple[int, int], int] = {}

        def intern_rodata(raw: bytes, key: tuple[int, int]) -> int:
            if key not in ro_map:
                if len(ro_blob) % 8:
                    ro_blob.extend(b"\x00" * (8 - (len(ro_blob) % 8)))
                addr = RODATA + len(ro_blob)
                ro_blob.extend(raw)
                require(len(ro_blob) <= RODATA_SIZE, "RODATA staging buffer overflow")
                ro_map[key] = addr
            return ro_map[key]

        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            symtab = elf.get_section_by_name(".symtab")
            text_sec = elf.get_section_by_name(".text")
            ro_sec = elf.get_section_by_name(".rodata")
            rela_sec = elf.get_section_by_name(".rela.text")
            require(
                all(sec is not None for sec in (symtab, text_sec, ro_sec, rela_sec)),
                "missing required ELF section",
            )
            text_shndx = elf.get_section_index(".text")
            ro_shndx = elf.get_section_index(".rodata")
            symbols = list(symtab.iter_symbols())
            counts: dict[str, int] = {}
            self.by_name = {}
            for sym in symbols:
                if sym.name:
                    counts[sym.name] = counts.get(sym.name, 0) + 1
                    self.by_name[sym.name] = sym
            for name in ROOTS + HOOKED:
                require(counts.get(name, 0) == 1, f"symbol {name} count={counts.get(name, 0)}")
                require(
                    self.by_name[name]["st_shndx"] == text_shndx,
                    f"symbol {name} not in .text (shndx={self.by_name[name]['st_shndx']})",
                )
            for name, (exp_addr, exp_size) in PINNED_SYMBOLS.items():
                sym = self.by_name[name]
                require(
                    sym["st_value"] == exp_addr and sym["st_size"] == exp_size,
                    f"{name} mismatch: ({sym['st_value']:#x}, {sym['st_size']}) != "
                    f"({exp_addr:#x}, {exp_size})",
                )

            text = bytearray(text_sec.data())
            rodata = ro_sec.data()
            relocations = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in rela_sec.iter_relocations()
            )

        offsets = [r[0] for r in relocations]
        for name in ROOTS:
            sym = self.by_name[name]
            start, size = sym["st_value"], sym["st_size"]
            lo = bisect.bisect_left(offsets, start)
            hi = bisect.bisect_left(offsets, start + size)
            for off, kind, sym_idx, addend in relocations[lo:hi]:
                target = symbols[sym_idx]
                require(off + 4 <= start + size, f"reloc OOB in {name}: {off:#x}")
                if target.name == "__x86_indirect_thunk_rax":
                    require(kind in (2, 4), f"bad thunk reloc kind {kind} in {name}")
                    disp = (INDIRECT + addend) - (TEXT + off)
                    require(-0x80000000 <= disp <= 0x7FFFFFFF, f"thunk disp OOB in {name}")
                    struct.pack_into("<i", text, off, disp)
                elif target["st_shndx"] == text_shndx:
                    require(kind in (2, 4), f"bad PC32 reloc kind {kind} in {name}")
                    disp = (TEXT + target["st_value"] + addend) - (TEXT + off)
                    require(-0x80000000 <= disp <= 0x7FFFFFFF, f"PC32 disp OOB in {name}")
                    struct.pack_into("<i", text, off, disp)
                elif target["st_shndx"] == ro_shndx:
                    require(kind == 11, f"bad rodata reloc kind {kind} in {name}")
                    ro_off = target["st_value"] + addend
                    require(0 <= ro_off <= len(rodata), f"rodata offset OOB in {name}: {ro_off:#x}")
                    if target["st_size"] > 0 and addend == 0:
                        require(
                            ro_off + target["st_size"] <= len(rodata),
                            f"rodata object OOB in {name}: {ro_off:#x}",
                        )
                        raw = rodata[ro_off : ro_off + target["st_size"]]
                    else:
                        end = rodata.find(b"\x00", ro_off)
                        require(end >= ro_off, f"unterminated rodata string in {name}")
                        raw = rodata[ro_off : end + 1]
                    addr = intern_rodata(raw, (ro_off, len(raw)))
                    require(-0x80000000 <= addr <= 0x7FFFFFFF, f"rodata addr out of i32: {addr:#x}")
                    struct.pack_into("<i", text, off, addr)
                else:
                    raise RuntimeError(f"unsupported reloc section in {name}: {target['st_shndx']}")

        require(TEXT + len(text) <= RODATA, "TEXT overlaps RODATA")
        self.uc = Uc(UC_ARCH_X86, UC_MODE_64)
        self.uc.mem_map(TEXT, (len(text) + 0xFFF) & ~0xFFF)
        self.uc.mem_map(RODATA, RODATA_SIZE)
        self.uc.mem_map(DATA, DATA_SIZE)
        self.uc.mem_map(STACK, STACK_SIZE)
        self.uc.mem_map(STOP, 0x1000)
        self.uc.mem_write(TEXT, bytes(text))
        if ro_blob:
            self.uc.mem_write(RODATA, bytes(ro_blob))

        self.events: list[tuple] = []
        self.state: dict = {}
        self._next_thunk = THUNK_BASE

        self.uc.hook_add(
            UC_HOOK_CODE,
            lambda emu, _a, _s, _u: emu.reg_write(self._rip, emu.reg_read(self._rax)),
            begin=INDIRECT,
            end=INDIRECT,
        )
        for name in HOOKED:
            entry = TEXT + self.by_name[name]["st_value"]
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=entry, end=entry)

    def add_thunk(self, label: str) -> int:
        addr = self._next_thunk
        self._next_thunk += 8
        require(addr < STOP + 0x1000, "thunk space exhausted")
        self.uc.hook_add(
            self._uc_hook_code,
            lambda emu, _a, _s, _u, lbl=label: self._on_thunk(emu, lbl),
            begin=addr,
            end=addr,
        )
        return addr

    def _on_thunk(self, emu, label: str) -> None:
        args = [emu.reg_read(r) for r in self.arg_regs]
        ret = 0
        if label == "gr_override_lookup":
            entry_id, reg1_ptr, reg2_ptr = args[2] & 0xFFFFFFFF, args[3], args[4]
            spec = self.state.get("override_map", {}).get(entry_id)
            require(spec is not None, f"unexpected override id {entry_id:#x}")
            ret, r1, r2 = spec
            if ret == 0:
                self.write_u32(reg1_ptr, r1)
                self.write_u32(reg2_ptr, r2)
            self.events.append(("lookup", entry_id, ret))
        elif label == "reg_write":
            reg, val = args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF
            self.events.append(("reg_w", reg, val))
        elif label == "kfifo_populate":
            ret = self.state.get("populate_status", STATUS_OK)
            if ret == 0 and self.state.get("populate_sets_table", False):
                self.write_u64(KFIFO + 0x348, TABLE)
                self.write_u32(KFIFO + 0x340, self.state.get("populate_count", 0))
            self.events.append(("populate", ret))
        elif label == "pg_ctrl0_cb":
            self.events.append(("pg_ctrl0_cb", args[2] & 0xFFFFFFFF))
        elif label == "vbios_get_size":
            ret = self.state.get("vbios_in_size", 0)
            self.events.append(("vbios_size", ret))
        elif label == "vbios_post_init":
            ret = self.state.get("vbios_post_status", STATUS_OK)
            self.events.append(("vbios_post", ret))
        else:
            raise RuntimeError(f"unexpected thunk {label}")
        self._ret(emu, ret)

    def _ret(self, emu, value: int) -> None:
        rsp = emu.reg_read(self._rsp)
        ret_addr = struct.unpack("<Q", emu.mem_read(rsp, 8))[0]
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, ret_addr)

    def _read_cstr(self, emu, addr: int) -> str:
        if addr == 0:
            return ""
        raw = bytes(emu.mem_read(addr, 64))
        end = raw.find(b"\x00")
        return (raw[:end] if end >= 0 else raw).decode("ascii", errors="replace")

    def _make_hook(self, name: str):
        def hook(emu, _addr, _size, _user):
            args = [emu.reg_read(r) for r in self.arg_regs]
            ret = 0
            if name == "_nv000333rm":
                ret = GR
            elif name == "_nv000194rm":
                ret = self.state.get("nv000194_status", STATUS_OK)
                if ret == 0:
                    ver, entries = self.state.get("table", (0x20, []))
                    self.write_u32(args[1], ver)
                    self.write_u32(args[1] + 4, len(entries))
                    for i, (eid, v1, v2) in enumerate(entries):
                        base = args[1] + 8 + i * 12
                        self.write_u32(base, eid)
                        self.write_u32(base + 4, v1)
                        self.write_u32(base + 8, v2)
                self.events.append(("nv000194", ret))
            elif name == "_nv047869rm":
                loc = args[1] & 0xFFFFFFFF
                arg2 = (args[2] & 0xFFFFFFFF) if (loc & 0xFFFF) else 0
                self.events.append(("log", args[0] & 0xFFFFFFFF, loc, arg2))
            elif name == "_nv046745rm":
                self.events.append(("assert_tag", args[0] & 0xFFFFFFFF))
            elif name == "_nv046747rm":
                self.events.append(("status_tag", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv049786rm":
                key = self._read_cstr(emu, args[1])
                reg_map = self.state.get("registry", {})
                if key in reg_map:
                    self.write_u32(args[2], reg_map[key])
                    ret = 0
                else:
                    ret = 1
                self.events.append(("reg_q", key, ret))
            elif name == "_nv042832rm":
                self.events.append(("nv042832", args[2] & 0xFFFFFFFF))
            elif name == "_nv042939rm":
                self.events.append(("nv042939", args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF))
            elif name == "_nv042940rm":
                self.events.append(("nv042940", args[2] & 0xFFFFFFFF))
            elif name == "_nv052705rm":
                ptr, byte_val, count = args[0], args[1] & 0xFF, args[2] & 0xFFFFFFFF
                if ptr != 0 and count > 0:
                    emu.mem_write(ptr, bytes([byte_val]) * count)
                ret = ptr
            elif name == "_nv052695rm":
                dst, dst_size, src, count = (
                    args[0], args[1] & 0xFFFFFFFF, args[2], args[3] & 0xFFFFFFFF,
                )
                if dst_size == 0:
                    ret = dst
                elif dst == 0 or src == 0 or dst_size < count:
                    ret = 0
                else:
                    emu.mem_write(dst, bytes(emu.mem_read(src, count)))
                    ret = dst
            elif name == "_nv052687rm":
                size = max(1, (args[0] + 0xF) & ~0xF)
                cur = self.state.get("heap_ptr", HEAP_BASE)
                require(cur + size <= DATA + DATA_SIZE, "mock heap exhausted")
                self.state["heap_ptr"] = cur + size
                ret = cur
            elif name == "_nv052701rm":
                if args[0] != 0:
                    self.events.append(("free", args[0]))
            elif name == "_nv060125rm":
                self.events.append(("nv060125", args[2] & 0xFFFFFFFF))
                ret = 0
            elif name == "_nv016399rm":
                self.events.append(("nv016399",))
                ret = 0
            elif name == "_nv054392rm":
                ret = self.state.get("vbios_sig", 0xAA55)
            elif name == "_nv049612rm":
                require(args[2] >= 0x300000, f"_nv049612rm bad addr {args[2]:#x}")
                off = (args[2] - 0x300000) & ~3
                raw = self.state.get("vbios_src", b"")
                ret = struct.unpack_from("<I", raw, off)[0] if off + 4 <= len(raw) else 0
            elif name == "_nv049610rm":
                require(args[2] >= 0x300000, f"_nv049610rm bad addr {args[2]:#x}")
                off = args[2] - 0x300000
                raw = self.state.get("vbios_src", b"")
                ret = raw[off] if off < len(raw) else 0
            elif name in ("_nv059879rm", "_nv060180rm"):
                ret = 1
            elif name in ("_nv049086rm", "_nv005245rm"):
                ret = GPU
            elif name in ZERO_HOOKS:
                ret = 0
            else:
                raise RuntimeError(f"unhandled hook {name}")
            self._ret(emu, ret)

        return hook

    def sym_addr(self, name: str) -> int:
        return TEXT + self.by_name[name]["st_value"]

    def reset(self) -> None:
        self.uc.mem_write(DATA, b"\x00" * DATA_SIZE)
        self.events.clear()
        self.state.clear()

    def write_u8(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<B", val & 0xFF))

    def write_u32(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def write_u64(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))

    def read_u8(self, addr: int) -> int:
        return struct.unpack("<B", self.uc.mem_read(addr, 1))[0]

    def read_u32(self, addr: int) -> int:
        return struct.unpack("<I", self.uc.mem_read(addr, 4))[0]

    def read_u64(self, addr: int) -> int:
        return struct.unpack("<Q", self.uc.mem_read(addr, 8))[0]

    def call(
        self,
        name: str,
        *args: int,
        pre_rbp_fill: int | None = None,
        count: int = 200000,
    ) -> int:
        require(len(args) <= len(self.arg_regs), f"{name}: >6 args not supported")
        for reg, val in zip(self.arg_regs, args, strict=False):
            self.uc.reg_write(reg, val)
        rsp = STACK + STACK_SIZE - 0x800
        rbp = STACK + STACK_SIZE - 0x4000
        if pre_rbp_fill is not None:
            self.uc.mem_write(rbp - 0x100, bytes([pre_rbp_fill & 0xFF]) * 0x100)
        self.uc.reg_write(self._rsp, rsp)
        self.uc.reg_write(self._rbp, rbp)
        self.uc.mem_write(rsp, struct.pack("<Q", STOP))
        self.uc.emu_start(self.sym_addr(name), STOP, count=count)
        rip = self.uc.reg_read(self._rip)
        require(rip == STOP, f"{name} stopped at {rip:#x}, expected STOP {STOP:#x}")
        require(self.uc.reg_read(self._rsp) == rsp + 8, f"{name} unbalanced RSP")
        require(self.uc.reg_read(self._rbp) == rbp, f"{name} unbalanced RBP")
        return self.uc.reg_read(self._rax) & 0xFFFFFFFF


def check_falcon_bases(h: OracleHarness, c: Counter) -> None:
    for sym_name, default_base, offset in (
        ("_nv027554rm", FECS_BASE, 0x9000),
        ("_nv029814rm", GPCCS_BASE, 0x1A000),
    ):
        for gr_1858, expected in (
            (0, default_base),
            (0x400000, default_base),
            (0x500000, (0x500000 + offset) & 0xFFFFFFFF),
            (0xFFFFF000, (0xFFFFF000 + offset) & 0xFFFFFFFF),
        ):
            h.reset()
            h.write_u32(GR + 0x1858, gr_1858)
            h.write_u8(OUT_BUF, 0x77)
            h.write_u32(OUT_BUF + 4, 0xDEADBEEF)
            h.call(sym_name, GPU, FALCON, OUT_BUF)
            c.ok(h.read_u8(OUT_BUF) == 0, f"{sym_name}({gr_1858:#x}) byte0 != 0")
            c.ok(
                h.read_u32(OUT_BUF + 4) == expected,
                f"{sym_name}({gr_1858:#x}) base={h.read_u32(OUT_BUF + 4):#x} != {expected:#x}",
            )


def check_gr_overrides(h: OracleHarness, c: Counter) -> None:
    lookup_thunk = h.add_thunk("gr_override_lookup")
    reg_w_thunk = h.add_thunk("reg_write")

    def setup() -> None:
        h.reset()
        h.write_u64(GR + 0x10B8, lookup_thunk)
        h.write_u64(GR + 0x17A8, REG_OBJ)
        h.write_u64(REG_OBJ, REG_VTABLE)
        h.write_u64(REG_VTABLE + 0x40, reg_w_thunk)

    # 1. _nv000194rm error returns immediately.
    setup()
    h.state["nv000194_status"] = STATUS_OUT_OF_IMAGE
    st = h.call("_nv033629rm", GPU, GR)
    c.ok(st == STATUS_OUT_OF_IMAGE, f"_nv033629rm err status={st:#x}")
    c.ok(h.events == [("nv000194", STATUS_OUT_OF_IMAGE)], f"err events={h.events}")

    # 2. Version <= 0x1f logs 0x4651000 and skips all entries.
    setup()
    h.state["table"] = (0x1F, [(1, 0x11, 0x22)])
    st = h.call("_nv033629rm", GPU, GR)
    c.ok(st == STATUS_OK, f"_nv033629rm v1f status={st:#x}")
    c.ok(
        h.events == [("nv000194", 0), ("log", LOG_GR, 0x4651000, 0x1F)],
        f"v1f events={h.events}",
    )

    # 3. Version 0x20 with count == 0 returns OK with no writes.
    setup()
    h.state["table"] = (0x20, [])
    st = h.call("_nv033629rm", GPU, GR)
    c.ok(st == STATUS_OK and h.events == [("nv000194", 0)], f"v20 empty={h.events}")

    # 4. Version 0x20 with two valid entries writes reg1/val1 then reg2/val2 in order.
    setup()
    h.state["table"] = (0x20, [(3, 0xAA, 0xBB), (7, 0xCC, 0xDD)])
    h.state["override_map"] = {
        3: (0, 0x401000, 0x401004),
        7: (0, 0x402000, 0x402004),
    }
    st = h.call("_nv033629rm", GPU, GR)
    c.ok(st == STATUS_OK, f"_nv033629rm 2-entry status={st:#x}")
    c.ok(
        h.events == [
            ("nv000194", 0),
            ("lookup", 3, 0), ("reg_w", 0x401000, 0xAA), ("reg_w", 0x401004, 0xBB),
            ("lookup", 7, 0), ("reg_w", 0x402000, 0xCC), ("reg_w", 0x402004, 0xDD),
        ],
        f"2-entry events={h.events}",
    )

    # 5. Mid-loop failure skips writes for that entry, continues loop, returns last status.
    setup()
    h.state["table"] = (0x20, [(1, 0x10, 0x20), (2, 0x30, 0x40)])
    h.state["override_map"] = {1: (0x1F, 0, 0), 2: (0, 0x500000, 0x500004)}
    st = h.call("_nv033629rm", GPU, GR)
    c.ok(st == STATUS_OK, f"_nv033629rm mid-fail last status={st:#x}")
    c.ok(
        h.events == [
            ("nv000194", 0),
            ("lookup", 1, 0x1F),
            ("lookup", 2, 0), ("reg_w", 0x500000, 0x30), ("reg_w", 0x500004, 0x40),
        ],
        f"mid-fail events={h.events}",
    )

    # Last entry failing propagates its status.
    setup()
    h.state["table"] = (0x20, [(2, 0x30, 0x40), (1, 0x10, 0x20)])
    h.state["override_map"] = {1: (0x1F, 0, 0), 2: (0, 0x500000, 0x500004)}
    st = h.call("_nv033629rm", GPU, GR)
    c.ok(st == STATUS_INVALID_ARGUMENT, f"_nv033629rm tail-fail status={st:#x}")


def check_kfifo_lookup(h: OracleHarness, c: Counter) -> None:
    populate_thunk = h.add_thunk("kfifo_populate")

    def write_record(idx: int, col0: int, col3: int, tag_50: int) -> None:
        base = TABLE + idx * 100
        h.write_u32(base + 0x00, col0)
        h.write_u32(base + 0x0C, col3)
        h.write_u32(base + 0x50, tag_50)

    def setup(count: int, *, link_table: bool = True) -> None:
        h.reset()
        h.write_u64(KFIFO + 0x1A8, populate_thunk)
        h.write_u64(KFIFO + 0x348, TABLE if link_table else 0)
        h.write_u32(KFIFO + 0x340, count)
        h.write_u64(OUT_BUF, 0x1122334455667788)
        h.write_u32(OUT_BUF + 8, 0x99AABBCC)

    # 1. Column search hit (col 0 and col 3).
    setup(2)
    write_record(0, 0xD334DF00, 0x11, 0x05)
    write_record(1, 0xAABBCC00, 0x22, 0x09)
    st = h.call("_nv040300rm", GPU, KFIFO, 0, 0xAABBCC00, OUT_BUF, OUT_BUF + 8)
    c.ok(st == STATUS_OK, f"col0 hit status={st:#x}")
    c.ok(h.read_u64(OUT_BUF) == TABLE + 100 + 0x40, "col0 out_ptr mismatch")
    c.ok(h.read_u32(OUT_BUF + 8) == 0x09, "col0 out_tag mismatch")

    setup(2)
    write_record(0, 0xD334DF00, 0x11, 0x05)
    st = h.call("_nv040300rm", GPU, KFIFO, 3, 0x11, OUT_BUF, OUT_BUF + 8)
    c.ok(st == STATUS_OK and h.read_u32(OUT_BUF + 8) == 0x05, "col3 hit mismatch")

    # 2. Column miss and empty table return 0x1f and leave outputs untouched.
    setup(2)
    write_record(0, 0xD334DF00, 0x11, 0x05)
    st = h.call("_nv040300rm", GPU, KFIFO, 0, 0x12345678, OUT_BUF, OUT_BUF + 8)
    c.ok(st == STATUS_INVALID_ARGUMENT, f"col0 miss status={st:#x}")
    c.ok(
        h.read_u64(OUT_BUF) == 0x1122334455667788 and h.read_u32(OUT_BUF + 8) == 0x99AABBCC,
        "col0 miss mutated outputs",
    )

    setup(0)
    st = h.call("_nv040300rm", GPU, KFIFO, 0, 0xD334DF00, OUT_BUF, OUT_BUF + 8)
    c.ok(st == STATUS_INVALID_ARGUMENT, f"empty table status={st:#x}")

    # 3. Direct row index (col == 0x10): in-bounds and OOB.
    setup(2)
    write_record(1, 0xAABBCC00, 0x22, 0x07)
    st = h.call("_nv040300rm", GPU, KFIFO, 0x10, 1, OUT_BUF, OUT_BUF + 8)
    c.ok(
        st == STATUS_OK
        and h.read_u64(OUT_BUF) == TABLE + 100 + 0x40
        and h.read_u32(OUT_BUF + 8) == 0x07,
        "col10 in-bounds mismatch",
    )

    setup(2)
    st = h.call("_nv040300rm", GPU, KFIFO, 0x10, 2, OUT_BUF, OUT_BUF + 8)
    c.ok(st == STATUS_INVALID_ARGUMENT, f"col10 OOB status={st:#x}")
    c.ok(
        h.events == [("log", LOG_KFIFO, 0x3D20000, 0), ("assert_tag", 0x3D2)],
        f"col10 OOB events={h.events}",
    )

    # 4. Null table invokes [kfifo+0x1a8]: populate fail, still-null (0x40), populate success.
    setup(0, link_table=False)
    h.state["populate_status"] = 0x55
    st = h.call("_nv040300rm", GPU, KFIFO, 0, 0x1, OUT_BUF, OUT_BUF + 8)
    c.ok(st == 0x55, f"populate fail status={st:#x}")
    c.ok(
        h.events == [
            ("populate", 0x55),
            ("log", LOG_KFIFO, 0x3CA1000, 0x55),
            ("status_tag", 0x55, 0x3CA),
        ],
        f"populate fail events={h.events}",
    )

    setup(0, link_table=False)
    h.state["populate_status"] = 0
    h.state["populate_sets_table"] = False
    st = h.call("_nv040300rm", GPU, KFIFO, 0, 0x1, OUT_BUF, OUT_BUF + 8)
    c.ok(st == STATUS_INVALID_STATE, f"still-null status={st:#x}")
    c.ok(
        h.events == [
            ("populate", 0),
            ("log", LOG_KFIFO, 0x3CD0000, 0),
            ("assert_tag", 0x3CD),
        ],
        f"still-null events={h.events}",
    )

    setup(0, link_table=False)
    h.state["populate_status"] = 0
    h.state["populate_sets_table"] = True
    h.state["populate_count"] = 1
    write_record(0, 0xD334DF00, 0, 0x0C)
    st = h.call("_nv040300rm", GPU, KFIFO, 0, 0xD334DF00, OUT_BUF, OUT_BUF + 8)
    c.ok(st == STATUS_OK and h.read_u32(OUT_BUF + 8) == 0x0C, "populate ok mismatch")


def check_lpwr_helpers(h: OracleHarness, c: Counter) -> None:
    pg_cb = h.add_thunk("pg_ctrl0_cb")

    # 1. _nv042845rm control 0 default: exact feature word PG_CONTROL_0_FEATURES.
    h.reset()
    h.write_u64(GPU + 0x22C8, LPWR)
    h.write_u64(PG + 0xC0, pg_cb)
    h.write_u8(PG + 0xD9, 0)
    h.write_u8(PG + 0xDD, 1)
    h.write_u8(LPWR + 0x2B1, 1)
    h.write_u8(PG + 0xEC, 0xA5)
    h.state["registry"] = {"RmLpwrGrPgSwFilterFunction": 0}
    h.call("_nv042845rm", GPU, PG, 0)
    c.ok(h.read_u32(PG + 0x130) == PG_CONTROL_0_FEATURES, "ctrl0 features mismatch")
    c.ok(h.read_u32(PG + 0x10C) == 2 and h.read_u32(PG + 0xE8) == 0xFF, "ctrl0 defaults mismatch")
    c.ok(h.read_u8(PG + 0xEC) == 0 and h.read_u8(PG + 0xDD) == 1, "ctrl0 bytes mismatch")
    c.ok(h.read_u32(PG + 0xF0) == 0x14, f"ctrl0 dep mask={h.read_u32(PG + 0xF0):#x} != 0x14")
    c.ok(("pg_ctrl0_cb", 0) in h.events, "ctrl0 callback missing")
    c.ok(h.events[-1] == ("nv042939", 0, 0), f"ctrl0 tail={h.events[-1]}")

    # RmLpwrGrPgSwFilterFunction=1 clears pg+0xdd and skips pg+0xc0 callback.
    h.reset()
    h.write_u64(GPU + 0x22C8, LPWR)
    h.write_u64(PG + 0xC0, pg_cb)
    h.write_u8(PG + 0xD9, 1)
    h.write_u8(PG + 0xDD, 1)
    h.write_u32(PG + 0xF0, 0xDEADBEEF)
    h.state["registry"] = {"RmLpwrGrPgSwFilterFunction": 1}
    h.call("_nv042845rm", GPU, PG, 0)
    c.ok(h.read_u8(PG + 0xDD) == 0 and h.read_u32(PG + 0xF0) == 0, "ctrl0 filter=1 mismatch")
    c.ok(all(ev[0] != "pg_ctrl0_cb" for ev in h.events), "ctrl0 filter=1 called cb")

    # Controls 0x7, 0x13, 0x14, and out-of-range 0x15.
    for idx, expected_tail, field_check in (
        (0x07, ("nv042939", 1, 7), (0x868, 0)),
        (0x13, ("nv042939", 3, 0x13), (0x14C8, 0x1FFE100)),
        (0x14, ("nv042939", 0, 0x14), (0x15D0, 0x2DA565E0)),
    ):
        h.reset()
        h.write_u64(GPU + 0x22C8, LPWR)
        h.write_u32(PG + field_check[0], 0xDEADBEEF)
        h.call("_nv042845rm", GPU, PG, idx)
        c.ok(h.read_u32(PG + field_check[0]) == field_check[1], f"ctrl {idx:#x} field mismatch")
        c.ok(h.events[-1] == expected_tail, f"ctrl {idx:#x} tail={h.events[-1]}")

    h.reset()
    h.write_u64(GPU + 0x22C8, LPWR)
    h.call("_nv042845rm", GPU, PG, 0x15)
    c.ok(
        h.events == [("log", 0x0E899B32, 0x3001000, 0x15), ("nv042832", 0x15)],
        f"ctrl 0x15 unexpected events={h.events}",
    )

    # 2. _nv042920rm (real _nv042922rm + _nv014037rm recursion).
    h.reset()
    h.write_u32(PG + 0xE0, 0)
    h.call("_nv042920rm", GPU, PG)
    c.ok(h.events == [] and h.read_u32(PG + 0xE0) == 0, "disable 0 mismatch")

    h.reset()
    h.write_u32(PG + 0xE0, PG_CONTROLS_ALL)
    h.call("_nv042920rm", GPU, PG)
    c.ok(h.read_u32(PG + 0xE0) == 0, f"PG_CONTROLS_ALL leftover={h.read_u32(PG + 0xE0):#x}")
    expected_bits = [("nv042940", i) for i in range(21) if (PG_CONTROLS_ALL >> i) & 1]
    c.ok(h.events == expected_bits, f"PG_CONTROLS_ALL events={h.events}")

    # Bit 0x15 is explicitly skipped in both _nv042920rm and _nv042922rm.
    h.reset()
    h.write_u32(PG + 0xE0, (1 << 21) | (1 << 0))
    h.write_u32(PG + 0xF0, (1 << 21) | (1 << 2))
    h.call("_nv042920rm", GPU, PG)
    c.ok(h.read_u32(PG + 0xE0) == (1 << 21), f"bit21 mask={h.read_u32(PG + 0xE0):#x}")
    c.ok(h.events == [("nv042940", 0), ("nv042940", 2)], f"bit21 dep events={h.events}")

    # 3. _nv052489rm returns 0x56 and touches no PMU bytes (including PMU+0x5de).
    h.reset()
    h.uc.mem_write(PMU, b"\x5A" * 0x800)
    st = h.call("_nv052489rm", GPU, PMU)
    c.ok(st == STATUS_NOT_SUPPORTED, f"_nv052489rm status={st:#x}")
    c.ok(bytes(h.uc.mem_read(PMU, 0x800)) == b"\x5A" * 0x800, "_nv052489rm mutated PMU")
    c.ok(h.events == [], f"_nv052489rm events={h.events}")


def check_vbios_helpers(h: OracleHarness, c: Counter) -> None:
    get_size_thunk = h.add_thunk("vbios_get_size")
    post_thunk = h.add_thunk("vbios_post_init")

    # 1. _nv059933rm early return when vbios+0x2e8 is already set.
    h.reset()
    h.write_u64(VBIOS + 0x158, get_size_thunk)
    h.write_u64(VBIOS + 0x2E8, IN_BUF)
    st = h.call("_nv059933rm", GPU, VBIOS, IN_BUF, 16)
    c.ok(st == STATUS_OK, f"_nv059933rm early status={st:#x}")
    c.ok(
        h.events == [("vbios_size", 0), ("log", LOG_VBIOS, 0x6A94000, IN_BUF)],
        f"_nv059933rm early events={h.events}",
    )

    # 2. Full _nv059933rm path through real _nv059989rm and +0x1250 walk.
    cases = [
        ("empty", [], 0, 0),
        (
            "v100",
            [(0, 58368, 0), (58368, 71680, 3), (130048, 69120, 0xE0),
             (199168, 56832, 0xE0), (256000, 4096, 0x70), (260096, 66048, 0x70)],
            0x11800,
            0xE400,
        ),
        ("multi_type0", [(0, 0x2000, 3), (0x2000, 0x1000, 0), (0x3000, 0x4000, 0), (0x7000, 0x800, 0xE0)], 0x3000, 0x1000),
        ("type0_only", [(0, 0x3000, 0)], 0, 0x3000),
        ("e0_only", [(0x5000, 0x1000, 0xE0)], 0, 0),
        ("e0_then_e0_then_0", [(0x2000, 0x500, 0xE0), (0x9000, 0x500, 0xE0), (0xA000, 0x1000, 0)], 0x8000, 0x1000),
    ]
    raw_rom = struct.pack("<IIII", 1, 2, 3, 4)
    for label, images, exp_124c, exp_1250 in cases:
        h.reset()
        h.state["vbios_in_size"] = 16
        h.state["vbios_src"] = raw_rom
        h.state["vbios_post_status"] = STATUS_OK
        h.write_u64(GPU + 0x20C8, VBIOS)
        h.write_u64(VBIOS + 0x158, get_size_thunk)
        h.write_u64(VBIOS + 0x260, post_thunk)
        h.write_u32(VBIOS + 0x2F8, 1)
        h.write_u8(GPU + 0x994, 1)
        h.write_u32(VBIOS + 0x124C, 0xDEADBEEF)
        h.write_u32(VBIOS + 0x1250, 0xDEADBEEF)
        # Keep image node chain exact; for lists whose span exceeds the mock heap
        # (`v100`, `e0_then_e0_then_0`), append a 0xFF tail node of length len(raw_rom)
        # so +0x124c/+0x1250 match stock while the backing ROM copy stays 16 bytes.
        nodes = [NODES_BASE + i * 0x20 for i in range(len(images))]
        for i, (node, (off, length, code)) in enumerate(zip(nodes, images, strict=True)):
            h.write_u32(node + 0x00, off)
            h.write_u32(node + 0x04, length)
            h.write_u8(node + 0x0C, code)
            h.write_u64(node + 0x10, nodes[i + 1] if i + 1 < len(nodes) else 0)
        if images and images[-1][0] + images[-1][1] > 0x8000:
            tail_node = NODES_BASE + len(images) * 0x20
            h.write_u32(tail_node + 0x00, 0)
            h.write_u32(tail_node + 0x04, len(raw_rom))
            h.write_u8(tail_node + 0x0C, 0xFF)
            h.write_u64(tail_node + 0x10, 0)
            h.write_u64(nodes[-1] + 0x10, tail_node)
        h.write_u64(VBIOS + 0xFD0, nodes[0] if nodes else 0)
        h.uc.mem_write(IN_BUF, raw_rom)
        if not images:
            # Verify direct _nv059989rm as well before running _nv059933rm's
            # 0x25d902 -> 0x25e0e0 and 0x25e063 -> 0x25e61a empty-list path.
            c.ok(h.call("_nv059989rm", 0, VBIOS) == 0, f"{label} direct _nv059989rm != 0")
        st = h.call("_nv059933rm", GPU, VBIOS, IN_BUF, len(raw_rom))
        c.ok(st == STATUS_OK, f"{label} _nv059933rm status={st:#x}")
        c.ok(
            h.read_u32(VBIOS + 0x124C) == exp_124c,
            f"{label} +0x124c={h.read_u32(VBIOS + 0x124C):#x} != {exp_124c:#x}",
        )
        c.ok(
            h.read_u32(VBIOS + 0x1250) == exp_1250,
            f"{label} +0x1250={h.read_u32(VBIOS + 0x1250):#x} != {exp_1250:#x}",
        )
        c.ok(h.read_u32(VBIOS + 0x2F4) == 10, f"{label} +0x2f4 checksum != 10")

    # 3. [vbios+0x260] non-zero logs 0x8d80000 and propagates status.
    h.reset()
    h.state["vbios_in_size"] = 16
    h.state["vbios_src"] = raw_rom
    h.state["vbios_post_status"] = 0x42
    h.write_u64(GPU + 0x20C8, VBIOS)
    h.write_u64(VBIOS + 0x158, get_size_thunk)
    h.write_u64(VBIOS + 0x260, post_thunk)
    h.write_u32(VBIOS + 0x2F8, 1)
    h.write_u8(GPU + 0x994, 1)
    h.write_u32(NODES_BASE + 0x00, 0)
    h.write_u32(NODES_BASE + 0x04, 16)
    h.write_u8(NODES_BASE + 0x0C, 0)
    h.write_u64(VBIOS + 0xFD0, NODES_BASE)
    h.uc.mem_write(IN_BUF, raw_rom)
    st = h.call("_nv059933rm", GPU, VBIOS, IN_BUF, 16)
    c.ok(st == 0x42 and ("log", LOG_VBIOS, 0x8D80000, 0) in h.events, f"post fail={h.events}")

    # 4. _nv060166rm -> real _nv060179rm -> real _nv000068rm.
    def setup_vbios_read(*, len_bytes: int, locked: int = 0, link_vbios: bool = True) -> None:
        h.reset()
        h.write_u64(GPU + 0x20C8, VBIOS if link_vbios else 0)
        h.write_u64(VBIOS + 0x2E8, IN_BUF)
        h.write_u32(VBIOS + 0x2F0, len_bytes)
        h.write_u8(VBIOS + 0x50, locked)
        h.uc.mem_write(IN_BUF, bytes([0x12, 0xAB, 0xCD, 0xEF]))

    setup_vbios_read(len_bytes=4)
    c.ok(h.call("_nv060166rm", VBIOS, 1, pre_rbp_fill=0xAA) == 0xAB, "read offset 1 != 0xAB")
    c.ok(h.call("_nv060166rm", VBIOS, 3, pre_rbp_fill=0xAA) == 0xEF, "read offset 3 != 0xEF")

    # Out-of-image read: _nv000068rm zeroes all 4 unpacked bytes via _nv052705rm and returns 0x37.
    setup_vbios_read(len_bytes=4)
    c.ok(h.call("_nv060166rm", VBIOS, 4, pre_rbp_fill=0xAA) == 0, "OOB read != 0")
    c.ok(h.read_u32(STACK + STACK_SIZE - 0x4000 - 0x10 + 0xC) == 0, "OOB unpacked dword != 0")

    # Valid read zero-extends byte into the full 4-byte [rbp+0xc..0xf] slot via real _nv000070rm.
    setup_vbios_read(len_bytes=4)
    c.ok(h.call("_nv060166rm", VBIOS, 1, pre_rbp_fill=0xAA) == 0xAB, "read offset 1 != 0xAB")
    c.ok(h.read_u32(STACK + STACK_SIZE - 0x4000 - 0x10 + 0xC) == 0xAB, "unpacked dword != 0xAB")

    # Locked VBIOS (vbios+0x50 != 0): _nv060179rm returns 0x6d WITHOUT zeroing dst;
    # _nv060166rm does not pre-zero [rbp+0xc], so stale stack byte 0xAA leaks!
    setup_vbios_read(len_bytes=4, locked=1)
    leaked = h.call("_nv060166rm", VBIOS, 0, pre_rbp_fill=0xAA)
    c.ok(leaked == 0xAA, f"locked read expected stale 0xAA, got {leaked:#x}")
    c.ok(("log", LOG_VBIOS, 0x9300000, 0) in h.events, f"locked log missing: {h.events}")

    # Missing VBIOS/PROM object: _nv000068rm returns 0x57 without zeroing dst.
    setup_vbios_read(len_bytes=4, link_vbios=False)
    leaked = h.call("_nv060166rm", VBIOS, 0, pre_rbp_fill=0x55)
    c.ok(leaked == 0x55, f"missing vbios expected stale 0x55, got {leaked:#x}")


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
    c = Counter()
    check_falcon_bases(h, c)
    check_gr_overrides(h, c)
    check_kfifo_lookup(h, c)
    check_lpwr_helpers(h, c)
    check_vbios_helpers(h, c)
    print(f"PASS: {c.passed} gr_level helpers Unicorn binary oracle checks (9 stock symbols)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
