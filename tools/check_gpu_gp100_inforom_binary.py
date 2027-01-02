#!/usr/bin/env python3
"""Unicorn binary oracle for gp100_inforom stock 580.178.04 helpers.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code in
Unicorn against Python expectations (with stubbed allocator, list, unpack,
diagnostic, and HAL vtable callees). It does NOT compile or execute Rust code.

Pinned stock ELF functions verified against `.symtab` (in `.text`):
  - `_nv022589rm` (0x601440, 0x0036 bytes): control 0x208f1105 entry; loads
    GPU/InfoROM pointers and tail-calls native `_nv037399rm` (0x56 if absent).
  - `_nv037399rm` (0x773880, 0x014f bytes): InfoROM checksum verification
    status mapper (`hal+0x28`): maps 0x00 -> 2, 0x25 -> 3, and
    {0x11, 0x14, 0x40, 0x55, 0x63, 0x65} -> 1 (all returning 0x00), else 0
    while propagating the raw status; always zeroes `*out_flags`.
  - `_nv013819rm` (0x76f0a0, 0x0101 bytes): JFFS block checksum verifier
    (NULL asserts 0x3df/0x3e0 -> 0x1f; state bit 3 skips checksum; otherwise
    checks header[8] == (-sum(other 127 bytes)) & 0xff, else logs and 0x25).
  - `_nv037098rm` (0x7718e0, 0x008d bytes): EEN first-nonzero dword parity
    (NULL asserts 0x14/0x15 -> 0x1f; zeroes `*out`; handles `count == 0`).
  - `_nv013778rm` (0x76f1b0, 0x0341 bytes): JFFS block mount/insert (offset 0
    assert 0xa41 -> 0xffff; state bit 0 skip; non-zero reserved bytes 9..16
    log+skip; non-current/obsolete accounting; file creation with destructor
    `_nv013752rm`/`_nv013753rm`; 20-file cap; alloc/insert rollback).
  - `_nv037095rm` (0x773c40, 0x0314 bytes): object version lookup (NULL checks;
    10-entry negative-cache hit/insert/wrap mod 10; linked-list cache lookup;
    `hal+0x30` 8B header + `_nv037381rm` unpack; `i16(size)-1 < 0` check
    rejecting 0 and >= 0x8001, accepting 1..=0x8000; full read & always-free).
  - `_nv013769rm` (0x7775a0, 0x02b4 bytes): InfoROM FS validator (NULL checks
    with 0x40 for missing pInforom; `hal+0x2088` listing; required-tag check
    skipping 00:00:00 only, NOT ff:ff:ff; `hal+0x2070`/`hal+0x2078` size match
    and full read; OOM 0x51 and exact error frees).
  - `_nv013760rm` (0x777d50, 0x02a8 bytes): InfoROM ROM directory reader
    (NULL checks with 0x40 for missing pInforom; `hal+0x20a8` and `_nv006531rm`;
    sizes 0x40 (10) / 0x70 (19) else 0x25; copies tags after hardcoded "ROM",
    skipping all-0x00 and all-0xff while preserving mixed tags).

Deferred stock symbols (exceed 15 unique reloc targets / internal tree helpers):
  - `_nv013795rm` (0x770730, 0x048b bytes, 15 reloc targets incl. 5 unnamed
    static `.text` helpers and internal tree `_nv021612rm(0xb)`).
  - `_nv037353rm` (0x780ee0, 0x03b8 bytes, 15 reloc targets incl. 8 external
    `_nv*rm` helpers, 4 `.rodata` strings, and 2 indirect HAL calls).

Fixture-hooked (not executed as native code): `_nv028873rm`, `_nv028874rm`,
`_nv052687rm`, `_nv052701rm` (alloc/free), `_nv028876rm`, `_nv028877rm`,
`_nv052694rm`, `_nv052695rm`, `_nv052705rm` (mem helpers), `_nv037438rm`,
`_nv037458rm` (list init/insert), `_nv037381rm` ("3s2bwb" unpack),
`_nv006531rm` (FS object list init), `_nv046744rm`, `_nv046745rm`,
`_nv047869rm` (diagnostics), `_nv013752rm`/`_nv013753rm` (destructors,
pinned against `.symtab`), and HAL vtable slots (`hal+0x28`, `+0x30`,
`pInforom+0x2070`, `+0x2078`, `+0x2088`, `+0x20a8`).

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

DESCRIPTION = "Unicorn binary oracle for gp100_inforom stock 580.178.04 helpers."
STATUS_OK, STATUS_ERR_GENERIC, STATUS_INVALID_DATA = 0x00, 0xFFFF, 0x25
STATUS_INVALID_ARG, STATUS_NOT_SUPPORTED, STATUS_INVALID_OBJ_BUF = 0x1F, 0x40, 0x44
STATUS_NO_MEM, STATUS_INVALID_STATE, STATUS_OBJECT_NOT_FOUND = 0x51, 0x56, 0x57

PINNED_SYMBOLS = {
    "_nv022589rm": (0x601440, 0x0036), "_nv037399rm": (0x773880, 0x014F),
    "_nv013819rm": (0x76F0A0, 0x0101), "_nv037098rm": (0x7718E0, 0x008D),
    "_nv013778rm": (0x76F1B0, 0x0341), "_nv037095rm": (0x773C40, 0x0314),
    "_nv013769rm": (0x7775A0, 0x02B4), "_nv013760rm": (0x777D50, 0x02A8),
}
DTOR_PINS = {"_nv013752rm": (0x76E7D0, 0x0067, "dtor_normal"), "_nv013753rm": (0x76E840, 0x006E, "dtor_gc")}
ROOTS = tuple(PINNED_SYMBOLS.keys())
HOOKED = (
    "_nv028873rm", "_nv028874rm", "_nv028876rm", "_nv028877rm",
    "_nv037381rm", "_nv037438rm", "_nv037458rm", "_nv006531rm",
    "_nv046744rm", "_nv046745rm", "_nv047869rm",
    "_nv052687rm", "_nv052694rm", "_nv052695rm", "_nv052701rm", "_nv052705rm",
)
RODATA_STRINGS = {0x4D32041: b"3s2bwb", 0x4D321C8: b"ROM"}

TEXT, DATA, DATA_SIZE, RODATA, STACK, STACK_SIZE, STOP = (
    0x10000000, 0x30000000, 0x10000, 0x30800000, 0x40000000, 0x10000, 0x50000000,
)
# Above 4 GiB so any 32-bit pointer truncation in alloc/return paths fails loudly.
HEAP_BASE, HEAP_SIZE = 0x130000000, 0x10000
HEAP_END = HEAP_BASE + HEAP_SIZE
SENTINEL, INDIRECT = STOP, STOP + 0x100
STUB_NAMES = ("HAL_28", "HAL_30", "PINF_2070", "PINF_2078", "PINF_2088", "PINF_20A8")
STUBS = {name: STOP + 0x200 + 0x10 * idx for idx, name in enumerate(STUB_NAMES)}
SEQ_KEYS = ("hal_30_seq", "pinf_2070_seq", "pinf_2078_seq", "unpack_results", "alloc_statuses", "list_insert_statuses")

OBJ_WRAP, OBJ_CTX, GPU, INFOROM, HAL, PINF = (
    DATA + 0x0100, DATA + 0x0400, DATA + 0x0800, DATA + 0x3000, DATA + 0x6000, DATA + 0x6400,
)
PARAMS, FS_CTX, FS_OBJ, BLK_OBJ, HDR_BUF, PAY_BUF, OUT_PTR, ARR_BUF, NODE_BUF = (
    DATA + 0x9000, DATA + 0x9400, DATA + 0x9800, DATA + 0x9C00,
    DATA + 0xA000, DATA + 0xA200, DATA + 0xA400, DATA + 0xA600, DATA + 0xA800,
)
R_X86_64_PC32, R_X86_64_PLT32, R_X86_64_32S = 2, 4, 11


def check(name: str, condition: bool, detail: str = "") -> None:
    if not condition:
        raise AssertionError(f"FAIL {name}" + (f" ({detail})" if detail else ""))


def _pop_seq(seq: list, label: str):
    if not seq:
        raise RuntimeError(f"exhausted mock sequence: {label}")
    return seq.pop(0)


def _block_checksum(hdr16: bytes, payload112: bytes) -> int:
    return (-(sum(b for i, b in enumerate(hdr16) if i != 8) + sum(payload112))) & 0xFF


class OracleHarness:
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_HOOK_MEM_UNMAPPED, UC_MODE_64, Uc
        from unicorn.x86_const import (
            UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_RAX, UC_X86_REG_RBP,
            UC_X86_REG_RCX, UC_X86_REG_RDI, UC_X86_REG_RDX, UC_X86_REG_RIP,
            UC_X86_REG_RSI, UC_X86_REG_RSP,
        )

        self._regs = {"rax": UC_X86_REG_RAX, "rbp": UC_X86_REG_RBP, "rip": UC_X86_REG_RIP, "rsp": UC_X86_REG_RSP}
        self._arg_regs = (UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX, UC_X86_REG_RCX, UC_X86_REG_R8, UC_X86_REG_R9)
        self.entry_counts = {name: 0 for name in ROOTS}
        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            symbols = list(elf.get_section_by_name(".symtab").iter_symbols())
            text = bytearray(elf.get_section_by_name(".text").data())
            text_shndx, rodata_shndx = elf.get_section_index(".text"), elf.get_section_index(".rodata")
            rodata = elf.get_section_by_name(".rodata").data()
            relocations = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in elf.get_section_by_name(".rela.text").iter_relocations()
            )
            self.by_name, dups = {}, set()
            for sym in symbols:
                if sym.name:
                    if sym.name in self.by_name:
                        dups.add(sym.name)
                    self.by_name[sym.name] = sym
            for sym_name, (exp_addr, exp_size) in {
                **PINNED_SYMBOLS, **{k: (v[0], v[1]) for k, v in DTOR_PINS.items()}
            }.items():
                check(f"sym_unique_{sym_name}", sym_name not in dups)
                sym = self.by_name.get(sym_name)
                check(f"sym_present_{sym_name}", sym is not None and sym["st_shndx"] == text_shndx)
                check(
                    f"sym_pin_{sym_name}",
                    sym["st_value"] == exp_addr and sym["st_size"] == exp_size,
                    f"got ({sym['st_value']:#x}, {sym['st_size']:#x}), expected ({exp_addr:#x}, {exp_size:#x})",
                )
            for sym_name in HOOKED:
                check(f"hook_unique_{sym_name}", sym_name not in dups and sym_name in self.by_name)
            ro_addrs, cursor = {}, 0
            for ro_off, expected in RODATA_STRINGS.items():
                actual = rodata[ro_off:ro_off + len(expected) + 1]
                check(f"rodata_{ro_off:#x}", actual == expected + b"\x00", f"got {actual!r}")
                ro_addrs[ro_off] = RODATA + cursor
                cursor += (len(expected) + 1 + 15) & ~15

        reloc_offsets = [r[0] for r in relocations]
        for sym_name in ROOTS:
            start, size = self.by_name[sym_name]["st_value"], self.by_name[sym_name]["st_size"]
            lo, hi = bisect.bisect_left(reloc_offsets, start), bisect.bisect_left(reloc_offsets, start + size)
            for off, kind, idx, addend in relocations[lo:hi]:
                target = symbols[idx]
                if target.name == "__x86_indirect_thunk_rax":
                    address, eff_addend = INDIRECT, addend
                elif target["st_shndx"] == text_shndx:
                    address, eff_addend = TEXT + target["st_value"], addend
                elif target["st_shndx"] == rodata_shndx and addend in ro_addrs:
                    address, eff_addend = ro_addrs[addend], 0
                else:
                    raise RuntimeError(f"unexpected reloc in {sym_name}@{off:#x}: {target.name!r} addend={addend:#x}")
                if kind not in (R_X86_64_PC32, R_X86_64_PLT32, R_X86_64_32S):
                    raise RuntimeError(f"unsupported reloc type {kind} in {sym_name}@{off:#x}")
                value = address + eff_addend - (TEXT + off if kind in (R_X86_64_PC32, R_X86_64_PLT32) else 0)
                if not (-0x80000000 <= value <= 0x7FFFFFFF):
                    raise RuntimeError(f"reloc overflow {value:#x} in {sym_name}@{off:#x}")
                struct.pack_into("<i", text, off, value)

        self.cpu = Uc(UC_ARCH_X86, UC_MODE_64)
        for addr, size in (
            (TEXT, (len(text) + 0xFFF) & ~0xFFF), (DATA, DATA_SIZE),
            (HEAP_BASE, HEAP_SIZE), (RODATA, 0x1000), (STACK, STACK_SIZE), (STOP, 0x1000),
        ):
            self.cpu.mem_map(addr, size)
        self.cpu.mem_write(TEXT, bytes(text))
        for ro_off, expected in RODATA_STRINGS.items():
            self.cpu.mem_write(ro_addrs[ro_off], expected + b"\x00")
        self.cpu.mem_write(STOP, b"\x90" * 0x1000)
        self.root_addrs = {TEXT + self.by_name[name]["st_value"]: name for name in ROOTS}
        self.handlers = {TEXT + self.by_name[name]["st_value"]: name for name in HOOKED}
        self.dtors = {TEXT + off: label for off, _sz, label in DTOR_PINS.values()}
        self.stubs = {addr: name for name, addr in STUBS.items()}
        self.cpu.hook_add(UC_HOOK_CODE, self._on_code, begin=TEXT, end=TEXT + len(text))
        self.cpu.hook_add(UC_HOOK_CODE, self._on_code, begin=STOP, end=STOP + 0x1000)
        self.cpu.hook_add(UC_HOOK_MEM_UNMAPPED, self._on_unmapped)
        self.reset()

    def _on_unmapped(self, uc, access: int, address: int, size: int, value: int, _user_data) -> bool:
        self.state["errors"].append(f"unmapped access={access} addr={address:#x} size={size} value={value:#x}")
        uc.emu_stop()
        return False

    def reset(self) -> None:
        self.cpu.mem_write(DATA, b"\x00" * DATA_SIZE)
        self.cpu.mem_write(HEAP_BASE, b"\x00" * HEAP_SIZE)
        self.cpu.mem_write(STACK, b"\x00" * STACK_SIZE)
        self.state = {
            "events": [], "logs": [], "errors": [], "frees": [], "allocs": [], "heap": HEAP_BASE,
            "alloc_statuses": [], "malloc_fail_at": None, "malloc_calls": 0,
            "list_insert_statuses": [], "unpack_results": [], "init_list_status": 0,
            "hal_28_status": STATUS_OK, "hal_30_seq": [], "pinf_20a8_status": STATUS_OK,
            "pinf_2088_res": None, "pinf_2070_seq": [], "pinf_2078_seq": [],
        }
        for addr, val in (
            (OBJ_WRAP + 0x158, OBJ_CTX), (OBJ_CTX + 0xE0, GPU), (GPU + 0x22E0, INFOROM),
            (INFOROM + 0x660, HAL), (HAL + 0x28, STUBS["HAL_28"]), (HAL + 0x30, STUBS["HAL_30"]),
            (PARAMS + 0x58, PINF), (PINF + 0x2070, STUBS["PINF_2070"]), (PINF + 0x2078, STUBS["PINF_2078"]),
            (PINF + 0x2088, STUBS["PINF_2088"]), (PINF + 0x20A8, STUBS["PINF_20A8"]),
        ):
            self.wq(addr, val)

    def _alloc(self, size: int) -> int:
        addr, aligned = self.state["heap"], (size + 15) & ~15
        if addr + aligned > HEAP_END:
            raise RuntimeError(f"mock heap exhausted (req={size})")
        self.state["heap"] = addr + aligned
        return addr

    def wb(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<B", val & 0xFF))

    def wd(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def wq(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))

    def rb(self, addr: int) -> int:
        return struct.unpack("<B", self.cpu.mem_read(addr, 1))[0]

    def rd(self, addr: int) -> int:
        return struct.unpack("<I", self.cpu.mem_read(addr, 4))[0]

    def rq(self, addr: int) -> int:
        return struct.unpack("<Q", self.cpu.mem_read(addr, 8))[0]

    def _ret(self, uc, value: int = 0) -> None:
        sp = uc.reg_read(self._regs["rsp"])
        target = struct.unpack("<Q", uc.mem_read(sp, 8))[0]
        uc.reg_write(self._regs["rax"], value & 0xFFFFFFFFFFFFFFFF)
        uc.reg_write(self._regs["rsp"], sp + 8)
        uc.reg_write(self._regs["rip"], target)

    def _on_stub(self, uc, name: str, args: tuple[int, ...]) -> None:
        a0, a1, a2, a3, a4, a5 = args
        ev = self.state["events"]
        if name == "HAL_28":
            ev.append(("hal_28", a0, a1, a2))
            self._ret(uc, self.state["hal_28_status"] & 0xFFFFFFFF)
        elif name == "HAL_30":
            req_sz = struct.unpack("<Q", uc.mem_read(uc.reg_read(self._regs["rsp"]) + 8, 8))[0]
            tag = bytes(uc.mem_read(a3, 3))
            st, data = _pop_seq(self.state["hal_30_seq"], "hal_30_seq")
            check("hal_30_off_zero", a5 == 0, f"off={a5:#x}")
            if st == STATUS_OK:
                check("hal_30_data_len", data is not None and len(data) == req_sz, f"req={req_sz}")
                uc.mem_write(a4, data)
            ev.append(("hal_30", tag, req_sz, a5))
            self._ret(uc, st & 0xFFFFFFFF)
        elif name == "PINF_20A8":
            ev.append(("pinf_20a8", a0, a1 & 0xFF))
            self._ret(uc, self.state["pinf_20a8_status"] & 0xFFFFFFFF)
        elif name == "PINF_2088":
            res = self.state["pinf_2088_res"]
            if res is None:
                raise RuntimeError("unconfigured mock: pinf_2088_res")
            st, tags = res
            check("pinf_2088_tag_lens", all(len(t) == 3 for t in tags))
            ev.append(("pinf_2088", len(tags)))
            if st == STATUS_OK:
                uc.mem_write(a1, b"".join(tags))
                uc.mem_write(a2, struct.pack("<I", len(tags)))
            self._ret(uc, st & 0xFFFFFFFF)
        elif name == "PINF_2078":
            tag = bytes(uc.mem_read(a1, 3))
            st, obj_sz = _pop_seq(self.state["pinf_2078_seq"], "pinf_2078_seq")
            ev.append(("pinf_2078", tag))
            if st == STATUS_OK:
                uc.mem_write(a2, struct.pack("<H", obj_sz))
            self._ret(uc, st & 0xFFFFFFFF)
        elif name == "PINF_2070":
            tag = bytes(uc.mem_read(a1, 3))
            st, data = _pop_seq(self.state["pinf_2070_seq"], "pinf_2070_seq")
            check("pinf_2070_off_zero", a2 == 0, f"off={a2:#x}")
            if st == STATUS_OK:
                check("pinf_2070_data_len", data is not None and len(data) == a3, f"req={a3}")
                uc.mem_write(a4, data)
            ev.append(("pinf_2070", tag, a2, a3))
            self._ret(uc, st & 0xFFFFFFFF)

    def _on_code(self, uc, address: int, _size: int, _user_data) -> None:
        if address == INDIRECT:
            uc.reg_write(self._regs["rip"], uc.reg_read(self._regs["rax"]))
            return
        if address in self.root_addrs:
            self.entry_counts[self.root_addrs[address]] += 1
            return
        args = tuple(uc.reg_read(r) for r in self._arg_regs)
        a0, a1, a2, a3, _a4, _a5 = args
        if address in self.stubs:
            self._on_stub(uc, self.stubs[address], args)
            return
        if address in self.dtors:
            self.state["events"].append((self.dtors[address], a0))
            self._ret(uc, 0)
            return
        name = self.handlers.get(address)
        if not name:
            return
        ev, errs = self.state["events"], self.state["errors"]
        if name in ("_nv046744rm", "_nv046745rm"):
            self.state["logs"].append((name, a0))
            self._ret(uc, 0)
        elif name == "_nv047869rm":
            self.state["logs"].append((name, a0, a1))
            self._ret(uc, 0)
        elif name == "_nv028873rm":
            st = self.state["alloc_statuses"].pop(0) if self.state["alloc_statuses"] else STATUS_OK
            ptr = self._alloc(a1) if st == STATUS_OK else 0
            uc.mem_write(a0, struct.pack("<Q", ptr))
            if st == STATUS_OK:
                self.state["allocs"].append(ptr)
            ev.append(("alloc" if st == STATUS_OK else "alloc_fail", a1, ptr if st == STATUS_OK else st))
            self._ret(uc, st & 0xFFFFFFFF)
        elif name == "_nv052687rm":
            idx = self.state["malloc_calls"]
            self.state["malloc_calls"] = idx + 1
            ptr = 0 if self.state["malloc_fail_at"] == idx else self._alloc(a0)
            if ptr:
                self.state["allocs"].append(ptr)
            ev.append(("malloc" if ptr else "malloc_fail", a0, ptr))
            self._ret(uc, ptr)  # full 64-bit pointer in RAX (> 4 GiB)
        elif name in ("_nv028874rm", "_nv052701rm"):
            self.state["frees"].append((name, a0))
            self._ret(uc, 0)
        elif name == "_nv028876rm":
            uc.mem_write(a0, bytes(uc.mem_read(a1, a2)))
            self._ret(uc, 0)
        elif name in ("_nv028877rm", "_nv052705rm"):
            uc.mem_write(a0, bytes([a1 & 0xFF]) * a2)
            self._ret(uc, 0)
        elif name == "_nv052694rm":
            if a0 == 0 or a1 == 0:
                errs.append(f"_nv052694rm: null ptr ({a0:#x}, {a1:#x}, len={a2})")
                self._ret(uc, 0xFFFFFFFF)
            else:
                left, right = bytes(uc.mem_read(a0, a2)), bytes(uc.mem_read(a1, a2))
                self._ret(uc, 0 if left == right else (1 if left > right else 0xFFFFFFFF))
        elif name == "_nv052695rm":
            uc.mem_write(a0, bytes(uc.mem_read(a2, min(a1, a3))))
            self._ret(uc, 0)
        elif name == "_nv037438rm":
            ev.append(("list_init", a0))
            self._ret(uc, 0)
        elif name == "_nv037458rm":
            st = self.state["list_insert_statuses"].pop(0) if self.state["list_insert_statuses"] else STATUS_OK
            ev.append(("list_insert", a0, a1, st))
            self._ret(uc, st & 0xFFFFFFFF)
        elif name == "_nv037381rm":
            ok_flag, parsed = _pop_seq(self.state["unpack_results"], "unpack_results")
            ev.append(("unpack", bytes(uc.mem_read(a0, 6)), ok_flag))
            if ok_flag and parsed is not None:
                uc.mem_write(a2 + 0x0C, struct.pack("<IIH", *parsed))
            self._ret(uc, 1 if ok_flag else 0)
        elif name == "_nv006531rm":
            ev.append(("fs_list_init", a0, a1, a2, a3))
            self._ret(uc, self.state["init_list_status"] & 0xFFFFFFFF)
        else:
            errs.append(f"unhandled hook {name}")
            self._ret(uc, 0)

    def call(self, sym_name: str, *args: int) -> int:
        check(f"call_arity_{sym_name}", len(args) <= len(self._arg_regs))
        rsp_init, rbp_init = STACK + 0x7FF8, STACK + 0xE000
        self.wq(rsp_init, SENTINEL)
        self.cpu.reg_write(self._regs["rsp"], rsp_init)
        self.cpu.reg_write(self._regs["rbp"], rbp_init)
        for reg, val in zip(self._arg_regs, args):
            self.cpu.reg_write(reg, val & 0xFFFFFFFFFFFFFFFF)
        for reg in self._arg_regs[len(args):]:
            self.cpu.reg_write(reg, 0)
        self.cpu.emu_start(TEXT + self.by_name[sym_name]["st_value"], SENTINEL, count=200000)
        check(f"no_errors_{sym_name}", not self.state["errors"], repr(self.state["errors"]))
        rip = self.cpu.reg_read(self._regs["rip"])
        check(f"terminated_{sym_name}", rip == SENTINEL, f"rip={rip:#x}")
        check(f"rsp_balanced_{sym_name}", self.cpu.reg_read(self._regs["rsp"]) == rsp_init + 8)
        check(f"rbp_balanced_{sym_name}", self.cpu.reg_read(self._regs["rbp"]) == rbp_init)
        for key in SEQ_KEYS:
            check(f"drained_{key}_{sym_name}", not self.state[key], repr(self.state[key]))
        return self.cpu.reg_read(self._regs["rax"])


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def ok(name: str, condition: bool, detail: str = "") -> None:
        nonlocal passed
        check(name, condition, detail)
        passed += 1

    def raises(name: str, exc: type[BaseException], fn) -> None:
        try:
            fn()
        except exc:
            ok(name, True)
            return
        ok(name, False, f"expected {exc.__name__}")

    def make_jffs_hdr(state: int, tag: bytes, off: int, length: int, seq: int, rsv: bytes = b"\x00" * 7) -> bytes:
        return struct.pack("<B3sHBBB", state, tag, off, length, seq, 0) + rsv

    # Negative self-probes: check() survives -O/-OO and exhausted mocks fail closed.
    raises("check_helper_not_stripped", AssertionError, lambda: check("probe", False, "expected"))
    raises("exhausted_mock_fails_closed", RuntimeError, lambda: _pop_seq([], "probe"))

    # 1-2. _nv022589rm -> native _nv037399rm (control 0x208f1105 status mapping).
    h.reset()
    h.wq(GPU + 0x22E0, 0)
    ok("ctrl_208f1105_null_inforom_returns_56", (h.call("_nv022589rm", OBJ_WRAP, PARAMS) & 0xFFFFFFFF) == STATUS_INVALID_STATE)
    for hal_st, exp_rc, exp_res in (
        (0x00, 0x00, 2), (0x25, 0x00, 3), (0x11, 0x00, 1), (0x14, 0x00, 1),
        (0x40, 0x00, 1), (0x55, 0x00, 1), (0x63, 0x00, 1), (0x65, 0x00, 1),
        (0x1F, 0x1F, 0), (0x66, 0x66, 0),
    ):
        h.reset()
        h.wd(PARAMS, 0xDEADBEEF)
        h.wd(PARAMS + 4, 0xCAFEBABE)
        h.state["hal_28_status"] = hal_st
        rc = h.call("_nv022589rm", OBJ_WRAP, PARAMS) & 0xFFFFFFFF
        ok(f"ctrl_208f1105_map_{hal_st:#x}", rc == exp_rc and h.rd(PARAMS) == exp_res and h.rd(PARAMS + 4) == 0)
    h.reset()
    h.wq(INFOROM + 0x660, 0)
    h.wd(PARAMS, 0x1234)
    h.wd(PARAMS + 4, 0x5678)
    ok("vrf_null_hal_56_preserves_out", (h.call("_nv037399rm", GPU, INFOROM, PARAMS, PARAMS + 4) & 0xFFFFFFFF) == STATUS_INVALID_STATE and h.rd(PARAMS) == 0x1234 and h.rd(PARAMS + 4) == 0x5678)
    for idx, args in enumerate(((0, INFOROM, PARAMS, PARAMS + 4), (GPU, 0, PARAMS, PARAMS + 4), (GPU, INFOROM, PARAMS, 0), (GPU, INFOROM, 0, PARAMS + 4))):
        h.reset()
        rc = h.call("_nv037399rm", *args) & 0xFFFFFFFF
        ok(f"vrf_null_arg_{idx}", rc == STATUS_INVALID_ARG and h.state["logs"] == [("_nv047869rm", 0xE2C7CD5, (0x857 + idx) << 16), ("_nv046745rm", 0x857 + idx)])

    # 3. _nv013819rm block checksum verifier.
    payload = bytes((i * 13 + 7) & 0xFF for i in range(0x70))
    hdr = bytearray(16)
    hdr[0], hdr[1:4] = 0x02, b"RFR"
    hdr[8] = _block_checksum(hdr, payload)
    h.reset()
    ok("blk_cksum_null_obj", (h.call("_nv013819rm", 0, PAY_BUF) & 0xFFFFFFFF) == STATUS_INVALID_ARG and h.state["logs"] == [("_nv046744rm", 0x3DF)])
    h.reset()
    ok("blk_cksum_null_pay", (h.call("_nv013819rm", BLK_OBJ, 0) & 0xFFFFFFFF) == STATUS_INVALID_ARG and h.state["logs"] == [("_nv046744rm", 0x3E0)])
    h.reset()
    h.cpu.mem_write(BLK_OBJ + 0x18, bytes(hdr))
    h.cpu.mem_write(PAY_BUF, payload)
    ok("blk_cksum_valid", (h.call("_nv013819rm", BLK_OBJ, PAY_BUF) & 0xFFFFFFFF) == STATUS_OK and not h.state["logs"])
    hdr_bad = bytearray(hdr)
    hdr_bad[8] ^= 0x01
    h.cpu.mem_write(BLK_OBJ + 0x18, bytes(hdr_bad))
    ok("blk_cksum_bad_returns_25", (h.call("_nv013819rm", BLK_OBJ, PAY_BUF) & 0xFFFFFFFF) == STATUS_INVALID_DATA and h.state["logs"] == [("_nv047869rm", 0xE8C2E9B, 0x3ED5551)])
    hdr_exempt = bytearray(hdr_bad)
    hdr_exempt[0] |= 0x08
    h.state["logs"].clear()
    h.cpu.mem_write(BLK_OBJ + 0x18, bytes(hdr_exempt))
    ok("blk_cksum_bit3_exempt", (h.call("_nv013819rm", BLK_OBJ, PAY_BUF) & 0xFFFFFFFF) == STATUS_OK and not h.state["logs"])
    hdr_rsv = bytearray(hdr)
    hdr_rsv[12] = 1
    hdr_rsv[8] = _block_checksum(hdr_rsv, payload)
    h.cpu.mem_write(BLK_OBJ + 0x18, bytes(hdr_rsv))
    ok("blk_cksum_includes_reserved_bytes", (h.call("_nv013819rm", BLK_OBJ, PAY_BUF) & 0xFFFFFFFF) == STATUS_OK)

    # 4. _nv037098rm EEN first-nonzero dword parity.
    h.reset()
    ok("een_null_arr", (h.call("_nv037098rm", 0, 26, OUT_PTR) & 0xFFFFFFFF) == STATUS_INVALID_ARG and h.state["logs"] == [("_nv046744rm", 0x14)])
    h.reset()
    ok("een_null_out", (h.call("_nv037098rm", ARR_BUF, 26, 0) & 0xFFFFFFFF) == STATUS_INVALID_ARG and h.state["logs"] == [("_nv046744rm", 0x15)])
    h.reset()
    h.wb(OUT_PTR, 1)
    ok("een_zero_count_clears_out", (h.call("_nv037098rm", ARR_BUF, 0, OUT_PTR) & 0xFFFFFFFF) == STATUS_OK and h.rb(OUT_PTR) == 0)
    for idx, (words, exp) in enumerate((
        ([0] * 26, 0), ([0, 0, 0b1011] + [0] * 23, 1), ([0, 0b1100, 0b111] + [0] * 23, 0),
        ([0xFFFFFFFF] + [0] * 25, 0), ([0xFFFFFFFE] + [0] * 25, 1),
    )):
        h.cpu.mem_write(ARR_BUF, struct.pack("<26I", *words))
        h.wb(OUT_PTR, 0xFF)
        ok(f"een_parity_vec_{idx}", (h.call("_nv037098rm", ARR_BUF, 26, OUT_PTR) & 0xFFFFFFFF) == STATUS_OK and h.rb(OUT_PTR) == exp)

    # 5. _nv013778rm JFFS block mount/insert.
    h.reset()
    h.cpu.mem_write(HDR_BUF, make_jffs_hdr(0x02, b"IMG", 0, 0x40, 1))
    ok("jffs_insert_off0_assert", (h.call("_nv013778rm", FS_CTX, HDR_BUF, FS_OBJ, 0) & 0xFFFFFFFF) == STATUS_ERR_GENERIC and h.state["logs"] == [("_nv046744rm", 0xA41)])
    h.reset()
    h.cpu.mem_write(HDR_BUF, make_jffs_hdr(0x03, b"IMG", 0, 0x40, 1))
    ok("jffs_insert_bit0_silent_skip", (h.call("_nv013778rm", FS_CTX, HDR_BUF, FS_OBJ, 0x80) & 0xFFFFFFFF) == STATUS_OK and not h.state["events"] and not h.state["logs"])
    h.reset()
    h.cpu.mem_write(HDR_BUF, make_jffs_hdr(0x02, b"IMG", 0, 0x40, 1, b"\x00\x00\x00\x01\x00\x00\x00"))
    ok("jffs_insert_reserved_nonzero_skip", (h.call("_nv013778rm", FS_CTX, HDR_BUF, FS_OBJ, 0x80) & 0xFFFFFFFF) == STATUS_OK and not h.state["events"] and h.state["logs"] == [("_nv047869rm", 0xE8C2E9B, 0xA4E0000)])
    h.reset()
    h.wd(FS_OBJ + 0x18, 0x200)
    h.cpu.mem_write(HDR_BUF, make_jffs_hdr(0x00, b"IMG", 0, 0x40, 1))
    rc = h.call("_nv013778rm", FS_CTX, HDR_BUF, FS_OBJ, 0x100) & 0xFFFFFFFF
    ok("jffs_insert_noncurrent_clean", rc == STATUS_OK and h.rd(FS_OBJ + 0x0C) == 0x80 and h.rd(FS_OBJ + 0x14) == 0x80 and h.rd(FS_OBJ + 0x18) == 0x180 and h.state["frees"] == [("_nv028874rm", h.state["allocs"][0])])
    h.reset()
    h.wd(FS_OBJ + 0x18, 0x200)
    h.cpu.mem_write(HDR_BUF, make_jffs_hdr(0x04, b"IMG", 0, 0x40, 1))
    rc = h.call("_nv013778rm", FS_CTX, HDR_BUF, FS_OBJ, 0x100) & 0xFFFFFFFF
    ok("jffs_insert_noncurrent_gc", rc == STATUS_OK and h.rd(FS_OBJ + 0x0C) == 0 and h.rd(FS_OBJ + 0x14) == 0x80 and h.rd(FS_OBJ + 0x18) == 0x180 and not h.state["frees"] and any(e[0] == "list_insert" and e[1] == FS_OBJ + 0x20 for e in h.state["events"]))
    h.reset()
    h.wd(FS_OBJ + 0x18, 0x200)
    h.cpu.mem_write(HDR_BUF, make_jffs_hdr(0x02, b"IMG", 0, 0x40, 1))
    rc = h.call("_nv013778rm", FS_CTX, HDR_BUF, FS_OBJ, 0x180) & 0xFFFFFFFF
    file_ptr = h.rq(FS_CTX + 0x10)
    ok("jffs_insert_current_new_file", rc == STATUS_OK and file_ptr >= HEAP_BASE and bytes(h.cpu.mem_read(file_ptr, 3)) == b"IMG" and h.rd(file_ptr + 8) == 1 and (h.rd(file_ptr + 4) & 0xFFFF) == 0x40 and h.rq(file_ptr + 0x28) == TEXT + 0x76E7D0 and h.rd(FS_OBJ + 0x0C) == 0x80 and h.rd(FS_OBJ + 0x10) == 0x80 and h.rd(FS_OBJ + 0x18) == 0x180)
    h.reset()
    h.wd(FS_OBJ + 0x18, 0x200)
    h.cpu.mem_write(HDR_BUF, make_jffs_hdr(0x06, b"ECC", 0, 0x70, 2))
    rc = h.call("_nv013778rm", FS_CTX, HDR_BUF, FS_OBJ, 0x200) & 0xFFFFFFFF
    file_ptr = h.rq(FS_CTX + 0x10)
    ok("jffs_insert_current_gc_file", rc == STATUS_OK and h.rd(file_ptr + 8) == 2 and h.rq(file_ptr + 0x28) == TEXT + 0x76E840 and any(e[0] == "list_insert" and e[1] == FS_OBJ + 0x20 for e in h.state["events"]))
    # 20-file overflow: dtor_normal(file), blk->node cleared, frees [node, blk], returns 0xffff.
    h.reset()
    for i in range(20):
        slot_obj = h._alloc(0x30)
        h.cpu.mem_write(slot_obj, f"F{i:02d}".encode())
        h.wq(FS_CTX + 0x10 + 8 * i, slot_obj)
    h.cpu.mem_write(HDR_BUF, make_jffs_hdr(0x02, b"ZZZ", 0, 0x10, 1))
    rc = h.call("_nv013778rm", FS_CTX, HDR_BUF, FS_OBJ, 0x280) & 0xFFFFFFFF
    blk_p, node_p, file_p = h.state["allocs"]
    ok("jffs_insert_20_file_overflow", rc == STATUS_ERR_GENERIC and h.state["logs"] == [("_nv047869rm", 0xE8C2E9B, 0x8300000)] and ("dtor_normal", file_p) in h.state["events"] and h.rq(blk_p + 0x28) == 0 and h.state["frees"] == [("_nv028874rm", node_p), ("_nv028874rm", blk_p)])
    # _nv037458rm failure on new file: dtor_normal(file), blk->node cleared, frees [node, blk], stale slot remains.
    h.reset()
    h.state["list_insert_statuses"] = [0x40]
    h.cpu.mem_write(HDR_BUF, make_jffs_hdr(0x02, b"OBD", 0, 0x70, 1))
    rc = h.call("_nv013778rm", FS_CTX, HDR_BUF, FS_OBJ, 0x300) & 0xFFFFFFFF
    blk_p, node_p, file_p = h.state["allocs"]
    ok("jffs_insert_list_fail_leaves_slot", rc == 0x40 and h.rq(FS_CTX + 0x10) == file_p and ("dtor_normal", file_p) in h.state["events"] and h.rq(blk_p + 0x28) == 0 and h.state["frees"] == [("_nv028874rm", node_p), ("_nv028874rm", blk_p)])
    # Allocator failures at blk (0), node (1), and file (2) roll back in exact reverse order.
    for fail_idx in (0, 1, 2):
        h.reset()
        h.state["alloc_statuses"] = [STATUS_OK] * fail_idx + [STATUS_NO_MEM]
        h.cpu.mem_write(HDR_BUF, make_jffs_hdr(0x02, b"OBD", 0, 0x70, 1))
        rc = h.call("_nv013778rm", FS_CTX, HDR_BUF, FS_OBJ, 0x380) & 0xFFFFFFFF
        exp_frees = [("_nv028874rm", p) for p in reversed(h.state["allocs"])]
        cleared_ok = fail_idx < 2 or h.rq(h.state["allocs"][0] + 0x28) == 0
        ok(f"jffs_insert_alloc_fail_{fail_idx}", rc == STATUS_NO_MEM and h.state["frees"] == exp_frees and cleared_ok)

    # 6. _nv037095rm object version lookup.
    for idx, args in enumerate(((0, INFOROM, HDR_BUF, OUT_PTR, OUT_PTR + 1), (GPU, 0, HDR_BUF, OUT_PTR, OUT_PTR + 1), (GPU, INFOROM, HDR_BUF, 0, OUT_PTR + 1), (GPU, INFOROM, HDR_BUF, OUT_PTR, 0))):
        h.reset()
        rc = h.call("_nv037095rm", *args) & 0xFFFFFFFF
        ok(f"get_ver_null_arg_{idx}", rc == STATUS_INVALID_ARG and h.state["logs"] == [("_nv047869rm", 0xE2C7CD5, (0x926 + idx) << 16), ("_nv046745rm", 0x926 + idx)])
    h.reset()
    h.wq(INFOROM + 0x660, 0)
    ok("get_ver_null_hal_56", (h.call("_nv037095rm", GPU, INFOROM, HDR_BUF, OUT_PTR, OUT_PTR + 1) & 0xFFFFFFFF) == STATUS_INVALID_STATE)
    h.reset()
    h.cpu.mem_write(INFOROM + 0x1F83 + 3 * 2, b"BAD")
    h.cpu.mem_write(HDR_BUF, b"BAD")
    ok("get_ver_neg_cache_hit", (h.call("_nv037095rm", GPU, INFOROM, HDR_BUF, OUT_PTR, OUT_PTR + 1) & 0xFFFFFFFF) == STATUS_OBJECT_NOT_FOUND and not h.state["events"])
    h.reset()
    h.wd(INFOROM + 0x1FA4, 9)
    h.cpu.mem_write(HDR_BUF, b"NEW")
    h.state["hal_30_seq"] = [(STATUS_OBJECT_NOT_FOUND, None)]
    rc = h.call("_nv037095rm", GPU, INFOROM, HDR_BUF, OUT_PTR, OUT_PTR + 1) & 0xFFFFFFFF
    ok("get_ver_neg_cache_wrap_9_to_0", rc == STATUS_OBJECT_NOT_FOUND and bytes(h.cpu.mem_read(INFOROM + 0x1F83 + 3 * 9, 3)) == b"NEW" and h.rd(INFOROM + 0x1FA4) == 0 and h.state["events"] == [("hal_30", b"NEW", 8, 0)])
    h.reset()
    h.cpu.mem_write(NODE_BUF, struct.pack("<B3xB3xB3xII", ord("I"), ord("M"), ord("G"), 1, 2))
    h.wq(INFOROM + 0x1F78, NODE_BUF)
    h.cpu.mem_write(HDR_BUF, b"IMG")
    rc = h.call("_nv037095rm", GPU, INFOROM, HDR_BUF, OUT_PTR, OUT_PTR + 1) & 0xFFFFFFFF
    ok("get_ver_list_cache_hit", rc == STATUS_OK and h.rb(OUT_PTR) == 1 and h.rb(OUT_PTR + 1) == 2 and not h.state["events"])
    h.reset()
    h.cpu.mem_write(HDR_BUF, b"IMG")
    h.state["hal_30_seq"] = [(STATUS_OK, b"\x00" * 8)]
    h.state["unpack_results"] = [(False, None)]
    ok("get_ver_unpack_fail_44", (h.call("_nv037095rm", GPU, INFOROM, HDR_BUF, OUT_PTR, OUT_PTR + 1) & 0xFFFFFFFF) == STATUS_INVALID_OBJ_BUF)
    # `(i16)(size - 1) < 0` rejects 0, 0x8001, 0xffff with 0x25; accepts boundary 0x8000.
    for bad_sz in (0, 0x8001, 0xFFFF):
        h.reset()
        h.cpu.mem_write(HDR_BUF, b"IMG")
        h.state["hal_30_seq"] = [(STATUS_OK, b"\x00" * 8)]
        h.state["unpack_results"] = [(True, (1, 0, bad_sz))]
        ok(f"get_ver_bad_size_{bad_sz:#x}_returns_25", (h.call("_nv037095rm", GPU, INFOROM, HDR_BUF, OUT_PTR, OUT_PTR + 1) & 0xFFFFFFFF) == STATUS_INVALID_DATA)
    for label, sz, second_st, exp_rc, exp_ver in (
        ("size_8000_accepted", 0x8000, STATUS_OK, STATUS_OK, (2, 3)),
        ("full_read_ok", 0x40, STATUS_OK, STATUS_OK, (4, 1)),
        ("full_read_fail_frees", 0x40, STATUS_INVALID_DATA, STATUS_INVALID_DATA, None),
    ):
        h.reset()
        h.cpu.mem_write(HDR_BUF, b"IMG")
        h.state["hal_30_seq"] = [(STATUS_OK, b"\x00" * 8), (second_st, b"\x00" * sz if second_st == STATUS_OK else None)]
        h.state["unpack_results"] = [(True, ((exp_ver or (4, 1))[0], (exp_ver or (4, 1))[1], sz))]
        rc = h.call("_nv037095rm", GPU, INFOROM, HDR_BUF, OUT_PTR, OUT_PTR + 1) & 0xFFFFFFFF
        buf_p = h.state["allocs"][0]
        ver_ok = exp_ver is None or (h.rb(OUT_PTR), h.rb(OUT_PTR + 1)) == exp_ver
        evs_ok = [e for e in h.state["events"] if e[0] == "hal_30"] == [("hal_30", b"IMG", 8, 0), ("hal_30", b"IMG", sz, 0)]
        ok(f"get_ver_{label}", rc == exp_rc and ver_ok and evs_ok and buf_p >= HEAP_BASE and h.state["frees"] == [("_nv052701rm", buf_p)])
    h.reset()
    h.cpu.mem_write(HDR_BUF, b"IMG")
    h.state["hal_30_seq"] = [(STATUS_OK, b"\x00" * 8)]
    h.state["unpack_results"] = [(True, (4, 1, 0x40))]
    h.state["malloc_fail_at"] = 0
    ok("get_ver_oom_51", (h.call("_nv037095rm", GPU, INFOROM, HDR_BUF, OUT_PTR, OUT_PTR + 1) & 0xFFFFFFFF) == STATUS_NO_MEM and not h.state["frees"])

    # 7. _nv013769rm InfoROM FS validator.
    for idx, args in enumerate(((0, INFOROM, PARAMS), (GPU, 0, PARAMS), (GPU, INFOROM, 0))):
        h.reset()
        rc = h.call("_nv013769rm", *args) & 0xFFFFFFFF
        ok(f"validate_null_arg_{idx}", rc == STATUS_INVALID_ARG and h.state["logs"] == [("_nv047869rm", 0xEEFAEEE, (0x181 + idx) << 16), ("_nv046745rm", 0x181 + idx)])
    h.reset()
    h.wq(PARAMS + 0x58, 0)
    ok("validate_null_pinf_40", (h.call("_nv013769rm", GPU, INFOROM, PARAMS) & 0xFFFFFFFF) == STATUS_NOT_SUPPORTED)
    rom_hdr, img_hdr = b"ROM\x01\x00\x40\x00\x00", b"IMG\x01\x00\x20\x00\x00"
    h.reset()
    h.cpu.mem_write(PARAMS + 0x60, b"ROMIMG" + b"\x00" * 54)
    h.state["pinf_2088_res"] = (STATUS_OK, [b"ROM", b"IMG"])
    h.state["pinf_2070_seq"] = [(STATUS_OK, rom_hdr), (STATUS_OK, b"\x00" * 0x40), (STATUS_OK, img_hdr), (STATUS_OK, b"\x00" * 0x20)]
    h.state["pinf_2078_seq"] = [(STATUS_OK, 0x40), (STATUS_OK, 0x20)]
    rc = h.call("_nv013769rm", GPU, INFOROM, PARAMS) & 0xFFFFFFFF
    hdr_p, obj0_p, obj1_p = h.state["allocs"]
    ok("validate_ok", rc == STATUS_OK and h.state["frees"] == [("_nv052701rm", obj0_p), ("_nv052701rm", obj1_p), ("_nv052701rm", hdr_p), ("_nv052701rm", 0)])
    # ff:ff:ff in params+0x60 is NOT skipped (0x25); size mismatch (0x25); list err; OOM (0x51).
    for label, req_tags, res2088, seq70, seq78, fail_at, exp_rc in (
        ("does_not_skip_ffffff", b"ROM\xff\xff\xff", (STATUS_OK, [b"ROM"]), [], [], None, STATUS_INVALID_DATA),
        ("size_mismatch_25", b"ROM", (STATUS_OK, [b"ROM"]), [(STATUS_OK, rom_hdr)], [(STATUS_OK, 0x70)], None, STATUS_INVALID_DATA),
        ("list_err_frees", b"", (STATUS_NOT_SUPPORTED, []), [], [], None, STATUS_NOT_SUPPORTED),
        ("oom_51", b"ROM", (STATUS_OK, [b"ROM"]), [(STATUS_OK, rom_hdr)], [(STATUS_OK, 0x40)], 1, STATUS_NO_MEM),
    ):
        h.reset()
        h.cpu.mem_write(PARAMS + 0x60, req_tags + b"\x00" * (60 - len(req_tags)))
        h.state["pinf_2088_res"], h.state["pinf_2070_seq"], h.state["pinf_2078_seq"], h.state["malloc_fail_at"] = res2088, seq70, seq78, fail_at
        rc = h.call("_nv013769rm", GPU, INFOROM, PARAMS) & 0xFFFFFFFF
        ok(f"validate_{label}", rc == exp_rc and h.state["frees"] == [("_nv052701rm", h.state["allocs"][0]), ("_nv052701rm", 0)])

    # 8. _nv013760rm InfoROM ROM directory reader.
    for idx, args in enumerate(((0, INFOROM, PARAMS, 1), (GPU, 0, PARAMS, 1), (GPU, INFOROM, 0, 1))):
        h.reset()
        rc = h.call("_nv013760rm", *args) & 0xFFFFFFFF
        ok(f"get_objs_null_arg_{idx}", rc == STATUS_INVALID_ARG and h.state["logs"] == [("_nv047869rm", 0xEEFAEEE, (0xCB + idx) << 16), ("_nv046745rm", 0xCB + idx)])
    h.reset()
    h.wq(PARAMS + 0x58, 0)
    ok("get_objs_null_pinf_40", (h.call("_nv013760rm", GPU, INFOROM, PARAMS, 1) & 0xFFFFFFFF) == STATUS_NOT_SUPPORTED)
    h.reset()
    h.state["pinf_2070_seq"] = [(STATUS_OK, b"ROM\x01\x00\x50\x00\x00")]
    rc = h.call("_nv013760rm", GPU, INFOROM, PARAMS, 0) & 0xFFFFFFFF
    ok("get_objs_bad_rom_size_25", rc == STATUS_INVALID_DATA and h.state["events"] == [("pinf_20a8", PINF, 0), ("fs_list_init", INFOROM + 0x668, INFOROM, 0, PINF), ("pinf_2070", b"ROM", 0, 8)])
    rom64 = bytearray(0x40)
    rom64[0:8] = b"BAD\x01\x00\x40\x00\x00"  # tag bytes ignored by stock
    for idx, tag in enumerate((b"IMG", b"\x00\x00\x00", b"\xff\xff\xff", b"\x00\x01\x00", b"\xff\x00\xff")):
        rom64[14 + 5 * idx:17 + 5 * idx] = tag
    h.reset()
    h.cpu.mem_write(PARAMS + 0x60, b"\xaa" * 0x3C)
    h.state["pinf_2070_seq"] = [(STATUS_OK, bytes(rom64[:8])), (STATUS_OK, bytes(rom64))]
    rc = h.call("_nv013760rm", GPU, INFOROM, PARAMS, 0x101) & 0xFFFFFFFF
    exp_evs = [("pinf_20a8", PINF, 1), ("fs_list_init", INFOROM + 0x668, INFOROM, 0, PINF), ("pinf_2070", b"ROM", 0, 8), ("pinf_2070", b"ROM", 0, 0x40)]
    ok("get_objs_rom64_filtering", rc == STATUS_OK and h.state["events"] == exp_evs and bytes(h.cpu.mem_read(PARAMS + 0x60, 15)) == b"ROMIMG\x00\x01\x00\xff\x00\xff\x00\x00\x00")
    rom112 = bytearray(0x70)
    rom112[0:8] = b"ROM\x01\x00\x70\x00\x00"
    tags19 = [f"T{i:02d}".encode() for i in range(19)]
    for idx, tag in enumerate(tags19):
        rom112[14 + 5 * idx:17 + 5 * idx] = tag
    h.reset()
    h.state["pinf_2070_seq"] = [(STATUS_OK, bytes(rom112[:8])), (STATUS_OK, bytes(rom112))]
    rc = h.call("_nv013760rm", GPU, INFOROM, PARAMS, 0) & 0xFFFFFFFF
    exp_evs = [("pinf_20a8", PINF, 0), ("fs_list_init", INFOROM + 0x668, INFOROM, 0, PINF), ("pinf_2070", b"ROM", 0, 8), ("pinf_2070", b"ROM", 0, 0x70)]
    ok("get_objs_rom112_all_19", rc == STATUS_OK and h.state["events"] == exp_evs and bytes(h.cpu.mem_read(PARAMS + 0x60, 60)) == b"ROM" + b"".join(tags19))

    for sym_name in ROOTS:
        ok(f"entry_hit_{sym_name}", h.entry_counts[sym_name] > 0, f"hits={h.entry_counts[sym_name]}")
    return passed


def main() -> int:
    parser = argparse.ArgumentParser(description=DESCRIPTION)
    parser.add_argument("--binary", type=Path, default=None, help="Path to stock 580.178.04 nv-kernel.o_binary.")
    parser.add_argument(
        "--skip-if-missing", action="store_true",
        help="Exit 0 if nv-kernel.o_binary is absent (for explicit, env-var, or auto-detected paths).",
    )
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
    h = OracleHarness(binary)
    passed = run_checks(h)
    hits = ", ".join(f"{k}={v}" for k, v in h.entry_counts.items())
    print(f"OK: {passed} gp100_inforom Unicorn oracle checks passed against {binary.name} ({hits})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
