#!/usr/bin/env python3
"""Unicorn binary oracle for stock 580.178.04 helpers in `src/nvidia/src/gpu/multi_gpu.rs`.

Covers all 10 small `.text` helpers (<= 587 B each) from `nv-kernel.o_binary`
(SHA-256 pinned to `REFERENCE_580_SHA256`):
  - `_nv028854rm` (0x008f90,  24 B): `NV000F_CTRL_CMD_FM_SESSION_SET_FM_STATE`
  - `_nv019698rm` (0x095d30,  51 B): `NV0000_CTRL_CMD_SYSTEM_GET_FABRIC_STATUS`
  - `_nv028853rm` (0x008fb0,  74 B): `NV000F_CTRL_CMD_FM_SESSION_CLEAR_FM_STATE`
  - `_nv044190rm` (0x063880, 111 B): `NV00FD_CTRL_CMD_GET_INFO`
  - `_nv044175rm` (0x05fba0, 121 B): `NV00F9_CTRL_CMD_GET_INFO`
  - `_nv044159rm` (0x05e450, 123 B): `NV00F8_CTRL_CMD_DESCRIBE`
  - `_nv019699rm` (0x091800, 176 B): IMEX/system feature bitmask query
  - `_nv019601rm` (0x096da0, 184 B): IMEX client channel subscribe state machine
  - `_nv014097rm` (0x0603f0, 216 B): `NV00FD_CTRL_CMD_SET_FAILURE`
  - `_nv044168rm` (0x060080, 587 B): `NV00FB_CTRL_CMD_VALIDATE`

Deferred / non-function symbols referenced by `multi_gpu.rs`:
  - `_nv029075rm` (`.bss`,     8 B): global `OBJSYS*` pointer (`STT_OBJECT`,
    mapped to a pinned fixture slot).
  - `_nv030844rm` (0x5e0700, 1305 B): deferred general GPU registry-override
    loader reading 18 regkeys (`multi_gpu.rs` models only `RmGpuFabricProbe`
    at `0x5e08bf..0x5e08e3`, which ORs `0x80000000` into `gpu+0x5438` when
    `_nv049786rm` returns `0`).

Notable `[A]` findings vs `src/nvidia/src/gpu/multi_gpu.rs`:
  1. `_nv028853rm`: unconditionally calls `_nv026940rm(*(OBJSYS+0x260))` even
     when `init_done == 0`; when `init_done != 0` and bit 0 of the return value
     is clear, clears `OBJSYS+0x6d`, calls `_nv012311rm()`, and logs
     `_nv047869rm(0x0e278351, 0x00670000)`.
  2. `_nv044190rm`, `_nv044175rm`, `_nv044159rm`: write only `0x00..0x1c` and
     leave tail bytes `0x1c..0x20` untouched (Rust zeroes all 32 bytes).
     `_nv044190rm` locks `*(r13+0x100)` and re-reads `[obj+0x228]` post-lock;
     `_nv044175rm` locks `*(r13+0x80)` and reads `(alloc_flags, page_attr)` at
     `(+0x08, +0x00)`; `_nv044159rm` takes no lock, checks `mem_info == NULL`
     -> `0x1f`, and reads `(+0x14, +0x0c)`.
  3. `_nv019699rm` / `_nv019601rm`: test `_nv049707rm() != 0`, which is
     broader/looser than the `> 0` doc comment on `query_imex_system_features`
     (negative `i32` counts are truthy). Boolean helpers test only `%al`.
  4. `_nv014097rm`: returns `0x23` (`NV_ERR_INVALID_CLIENT`) when `_nv005245rm`
     returns `NULL` (log `0x0e87a621, 0x08a80000` + assert `0x8a8`), tests
     only bit 0 of `mc+0xa0`, logs `0x0e87a621, 0x08b20000` on `0x56`, and
     calls `_nv014063rm(mc)` after writing `mc+0x78`.
  5. `_nv044168rm`: abort (`flags & 1`) calls `_nv036849rm(obj+0xe8, NULL)` and
     `_nv052701rm(NULL)` and propagates `_nv036849rm`'s status; alloc failures
     return `0x51`; finalize errors leave `obj+0xd8`, `bDone=1`, and `obj+0xe0`
     set; `_nv043702rm` truncates 64-bit `offset` to 32-bit `%esi` while bounds
     checks use full 64-bit `offset`.
  6. `_nv044159rm` and `_nv019601rm` jump on `rdi == NULL` to `.cold` blocks
     (`0x5e446`: `mov 0x118, %rax; ud2`, `0x96d93`: `mov 0x48, %rax; ud2`).

Hooked `.text` helpers (pinned `(st_value, st_size)`): `_nv026940rm`
(`mov 0x58(%rdi), %eax; ret`), `_nv012311rm`, `_nv047869rm`, `_nv046745rm`,
`_nv052727rm`, `_nv052734rm`, `_nv043716rm`, `_nv043720rm`
(`mov 0x10(%rdi), %rax; ret`), `_nv054248rm`, `_nv049709rm`, `_nv049707rm`,
`_nv005245rm`, `_nv049708rm`, `_nv054073rm`, `_nv054366rm`, `_nv014063rm`,
`_nv052687rm`, `_nv043702rm`, `_nv036849rm`, `_nv052701rm`, `_nv043766rm`,
`_nv012967rm`. No hardware is touched.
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

TEXT, RODATA, DATA, STACK, STOP, BSS = 0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x67000000
DATA_SIZE, STACK_SIZE = 0x10000, 0x10000
OBJSYS, SUBOBJ, OUT = DATA, DATA + 0x400, DATA + 0x800
OBJ, OBJ_PRIV, OBJ_PRIV2 = DATA + 0x1000, DATA + 0x1400, DATA + 0x1800
MEM_WRAP, MEM_INFO, ATTR = DATA + 0x2000, DATA + 0x2200, DATA + 0x2400
CALL_CTX, RES_REF, CLIENT = DATA + 0x2800, DATA + 0x2A00, DATA + 0x2C00
PARAMS, PHYS_BUF, IMP_CTX, IMP_HANDLE = DATA + 0x3000, DATA + 0x4000, DATA + 0x5400, DATA + 0x5800
LOCK_A, LOCK_B, CLIENT_RES = DATA + 0x6000, DATA + 0x6040, DATA + 0x6100
PAGE_2M, PAGE_512M, PAGE_256G = 0x00200000, 0x20000000, 0x4000000000

PINNED_ROOTS: dict[str, tuple[int, int]] = {
    "_nv028854rm": (0x008F90, 0x018), "_nv019698rm": (0x095D30, 0x033),
    "_nv028853rm": (0x008FB0, 0x04A), "_nv044190rm": (0x063880, 0x06F),
    "_nv044175rm": (0x05FBA0, 0x079), "_nv044159rm": (0x05E450, 0x07B),
    "_nv019699rm": (0x091800, 0x0B0), "_nv019601rm": (0x096DA0, 0x0B8),
    "_nv014097rm": (0x0603F0, 0x0D8), "_nv044168rm": (0x060080, 0x24B),
}
PINNED_HOOKED: dict[str, tuple[int, int]] = {
    "_nv026940rm": (0x0088D0, 0x008), "_nv012311rm": (0x008CE0, 0x0B7),
    "_nv047869rm": (0x0195B0, 0x046), "_nv046745rm": (0xB03420, 0x00D),
    "_nv052727rm": (0xAF8DA0, 0x035), "_nv052734rm": (0xAF8E60, 0x00C),
    "_nv043716rm": (0x5C1860, 0x041), "_nv043720rm": (0x5C1AC0, 0x009),
    "_nv054248rm": (0x0A6E10, 0x01F), "_nv049709rm": (0xD63DC0, 0x00C),
    "_nv049707rm": (0xD63DD0, 0x009), "_nv005245rm": (0xB039A0, 0x00C),
    "_nv049708rm": (0xD63DE0, 0x009), "_nv054073rm": (0xAFD0C0, 0x00E),
    "_nv054366rm": (0x090670, 0x0D7), "_nv014063rm": (0x0602D0, 0x07A),
    "_nv052687rm": (0xAF7DC0, 0x0C0), "_nv043702rm": (0x5C3750, 0x2F6),
    "_nv036849rm": (0x05F4B0, 0x06F), "_nv052701rm": (0xAF7E80, 0x041),
    "_nv043766rm": (0x5C0610, 0x0E0), "_nv012967rm": (0x05FF30, 0x143),
}
PINNED_COLD: dict[str, tuple[str, int, int]] = {
    "_nv044159rm.cold": ("_nv044159rm", 0x5E446, 0x0A),
    "_nv019601rm.cold": ("_nv019601rm", 0x96D93, 0x0A),
}
PINNED_DATA: dict[str, tuple[str, int, int]] = {
    "_nv029075rm": (".bss", 0x0000008, 0x08),
    "_nv003244rm": (".rodata", 0x4D8EAA0, 0x28),
}

# Declarative hook specs: name -> (arg_masks, pop_ret) where mask is 64 or 32.
HOOK_SPECS: dict[str, tuple[tuple[int, ...], bool]] = {
    "_nv047869rm": ((32, 32), False), "_nv046745rm": ((32,), False),
    "_nv052734rm": ((64,), False), "_nv052701rm": ((64,), False),
    "_nv043716rm": ((64,), True), "_nv043720rm": ((64, 32), True),
    "_nv054248rm": ((), True), "_nv049709rm": ((), True), "_nv049707rm": ((), True),
    "_nv005245rm": ((64, 64), True), "_nv049708rm": ((64,), True),
    "_nv054073rm": ((), True), "_nv054366rm": ((64, 32, 32), True),
    "_nv052687rm": ((64,), True), "_nv043766rm": ((64, 32, 32, 64), False),
    "_nv012967rm": ((64, 64, 32, 32), True),
}


class MultiGpuOracle:
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import (
            UC_ARCH_X86, UC_HOOK_CODE, UC_HOOK_MEM_FETCH_UNMAPPED,
            UC_HOOK_MEM_READ_UNMAPPED, UC_HOOK_MEM_WRITE, UC_HOOK_MEM_WRITE_UNMAPPED,
            UC_MODE_64, Uc,
        )
        from unicorn.x86_const import (
            UC_X86_REG_R12, UC_X86_REG_R13, UC_X86_REG_R14, UC_X86_REG_R15,
            UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_RAX, UC_X86_REG_RBP,
            UC_X86_REG_RBX, UC_X86_REG_RCX, UC_X86_REG_RDI, UC_X86_REG_RDX,
            UC_X86_REG_RIP, UC_X86_REG_RSI, UC_X86_REG_RSP,
        )

        self._rax, self._rbp, self._rip, self._rsp = UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RIP, UC_X86_REG_RSP
        self._saved_regs = (UC_X86_REG_RBX, UC_X86_REG_R12, UC_X86_REG_R13, UC_X86_REG_R14, UC_X86_REG_R15)
        self.arg_regs = (UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX, UC_X86_REG_RCX, UC_X86_REG_R8, UC_X86_REG_R9)

        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            sec_idx = {s: elf.get_section_index(s) for s in (".text", ".rodata", ".bss")}
            symbols = list(elf.get_section_by_name(".symtab").iter_symbols())
            by_name: dict[str, list] = {}
            for sym in symbols:
                if sym.name:
                    by_name.setdefault(sym.name, []).append(sym)

            def pin(name: str, shndx: int, value: int, size: int, sym_type: str):
                matches = by_name.get(name, [])
                if len(matches) != 1:
                    raise RuntimeError(f"{name}: expected 1 .symtab entry, got {len(matches)}")
                sym = matches[0]
                got = (sym["st_shndx"], sym["st_value"], sym["st_size"], sym["st_info"]["type"])
                if got != (shndx, value, size, sym_type):
                    raise RuntimeError(f"{name}: got {got}, expected {(shndx, value, size, sym_type)}")
                return sym

            t_idx = sec_idx[".text"]
            self.roots = {n: pin(n, t_idx, v, sz, "STT_FUNC") for n, (v, sz) in PINNED_ROOTS.items()}
            self.hooked = {n: pin(n, t_idx, v, sz, "STT_FUNC") for n, (v, sz) in PINNED_HOOKED.items()}
            for n, (_owner, v, sz) in PINNED_COLD.items():
                pin(n, t_idx, v, sz, "STT_FUNC")
            for n, (sec, v, sz) in PINNED_DATA.items():
                pin(n, sec_idx[sec], v, sz, "STT_OBJECT")

            text = bytearray(elf.get_section_by_name(".text").data())
            ro_sec = elf.get_section_by_name(".rodata")
            cd_off, cd_sz = PINNED_DATA["_nv003244rm"][1], PINNED_DATA["_nv003244rm"][2]
            ro_page_off = cd_off & ~0xFFF
            ro_sec.stream.seek(ro_sec["sh_offset"] + ro_page_off)
            ro_page = ro_sec.stream.read(0x1000)
            if len(ro_page) < (cd_off - ro_page_off) + cd_sz:
                raise RuntimeError("truncated .rodata page for _nv003244rm")
            relas = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in elf.get_section_by_name(".rela.text").iter_relocations()
            )

        self.objsys_ptr_addr = BSS + PINNED_DATA["_nv029075rm"][1]
        self.class_desc_addr = RODATA + cd_off
        offsets = [r[0] for r in relas]
        text_targets = {v for v, _ in (*PINNED_ROOTS.values(), *PINNED_HOOKED.values())}
        cold_by_owner = {owner: {v} for owner, v, _ in PINNED_COLD.values()}

        for name, sym in self.roots.items():
            start, size = sym["st_value"], sym["st_size"]
            for off, kind, idx, addend in relas[bisect.bisect_left(offsets, start):bisect.bisect_left(offsets, start + size)]:
                target = symbols[idx]
                if target.name == "__x86_indirect_thunk_rax":
                    raise RuntimeError(f"unexpected indirect thunk in {name}")
                if kind == 2 and addend == -4 and target["st_shndx"] == sec_idx[".bss"] and target.name == "_nv029075rm":
                    addr = self.objsys_ptr_addr
                elif kind == 11 and addend == 0 and target["st_shndx"] == sec_idx[".rodata"] and target.name == "_nv003244rm":
                    addr = self.class_desc_addr
                elif kind == 2 and target["st_shndx"] == t_idx:
                    if off == 0 or text[off - 1] not in (0xE8, 0xE9, 0x84, 0x85):
                        raise RuntimeError(f"unexpected pc32 opcode {text[off - 1]:#x} in {name}+{off - start:#x}")
                    dest = target["st_value"] + addend + 4
                    if dest not in text_targets and dest not in cold_by_owner.get(name, ()):
                        raise RuntimeError(f"unpinned .text target {dest:#x} in {name}+{off - start:#x}")
                    addr = TEXT + target["st_value"]
                else:
                    raise RuntimeError(
                        f"unexpected reloc kind={kind} addend={addend} sym={target.name!r} "
                        f"shndx={target['st_shndx']} in {name}+{off - start:#x}"
                    )
                value = addr + addend - (TEXT + off if kind == 2 else 0)
                if not (-0x80000000 <= value <= 0x7FFFFFFF):
                    raise RuntimeError(f"reloc overflow {value:#x} in {name}+{off - start:#x}")
                struct.pack_into("<i", text, off, value)

        self.cpu = Uc(UC_ARCH_X86, UC_MODE_64)
        for base, sz in ((TEXT, (len(text) + 4095) & ~4095), (RODATA + ro_page_off, 0x1000),
                         (DATA, DATA_SIZE), (STACK, STACK_SIZE), (STOP, 0x1000), (BSS, 0x1000)):
            self.cpu.mem_map(base, sz)
        self.cpu.mem_write(TEXT, bytes(text))
        self.cpu.mem_write(RODATA + ro_page_off, ro_page)
        self.entry_counts = {n: 0 for n in PINNED_ROOTS}
        self.writes: list[tuple[int, int, int]] = []
        self.state: dict = {}
        self.reset_state()

        def fail_unmapped(_e, acc, addr, sz, val, _u) -> bool:
            raise RuntimeError(f"unmapped mem access={acc} addr={addr:#x} size={sz} val={val:#x}")

        self.cpu.hook_add(UC_HOOK_MEM_READ_UNMAPPED | UC_HOOK_MEM_WRITE_UNMAPPED | UC_HOOK_MEM_FETCH_UNMAPPED, fail_unmapped)
        for begin, end in ((DATA, DATA + DATA_SIZE - 1), (BSS, BSS + 0xFFF)):
            self.cpu.hook_add(
                UC_HOOK_MEM_WRITE,
                lambda _e, _a, addr, sz, val, _u: self.writes.append((addr, sz, val)),
                begin=begin, end=end,
            )
        for name, sym in self.roots.items():
            ep = TEXT + sym["st_value"]
            self.cpu.hook_add(UC_HOOK_CODE, lambda _e, _a, _s, _u, n=name: self._bump(n), begin=ep, end=ep)
        for name, sym in self.hooked.items():
            ep = TEXT + sym["st_value"]
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=ep, end=ep)

    def _bump(self, name: str) -> None:
        self.entry_counts[name] += 1

    def reset_state(self) -> None:
        self.state = {"calls": [], "mocks": {}, "on_lock": None, "on_finalize": None, "decoded_pfns": None}
        self.cpu.mem_write(DATA, bytes(DATA_SIZE))
        self.cpu.mem_write(BSS, bytes(0x1000))
        self.q(self.objsys_ptr_addr, OBJSYS)
        self.writes.clear()

    def _pop(self, key: str) -> int:
        seq = self.state["mocks"].get(key)
        if not seq:
            raise RuntimeError(f"mock exhausted or missing for {key}")
        return seq.pop(0)

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])

    def _make_hook(self, name: str):
        def run(emu, _addr, _size, _u) -> None:
            args = [emu.reg_read(r) for r in self.arg_regs]
            ret = 0
            if name in HOOK_SPECS:
                masks, pop_ret = HOOK_SPECS[name]
                rec = tuple(args[i] & (0xFFFFFFFF if m == 32 else 0xFFFFFFFFFFFFFFFF) for i, m in enumerate(masks))
                self.state["calls"].append((name, *rec))
                if pop_ret:
                    ret = self._pop(name)
            elif name == "_nv026940rm":
                self.state["calls"].append((name, args[0], self.u8(OBJSYS + 0x6D)))
                ret = self._pop(name)
            elif name == "_nv012311rm":
                self.state["calls"].append((name, self.u8(OBJSYS + 0x6D)))
            elif name == "_nv052727rm":
                self.state["calls"].append((name, args[0]))
                if self.state["on_lock"] is not None:
                    self.state["on_lock"]()
            elif name == "_nv014063rm":
                self.state["calls"].append((name, args[0], self.u32(args[0] + 0x78)))
            elif name == "_nv043702rm":
                if (args[1] >> 32) != 0:
                    raise RuntimeError(f"_nv043702rm offset high bits dirty: {args[1]:#x}")
                cnt = args[3] & 0xFFFFFFFF
                self.state["decoded_pfns"] = list(struct.unpack(f"<{cnt}Q", emu.mem_read(args[2], cnt * 8))) if cnt else []
                self.state["calls"].append((name, args[0], args[1], args[2], cnt, args[4]))
            elif name == "_nv036849rm":
                self.state["calls"].append((name, args[0], args[1]))
                if self.state["on_finalize"] is not None:
                    self.state["on_finalize"]()
                ret = self._pop(name)
            else:
                raise RuntimeError(f"unexpected hook: {name}")
            self._leave(emu, ret)

        return run

    def call(self, name: str, *arguments: int) -> int:
        for reg, val in zip(self.arg_regs, arguments, strict=False):
            self.cpu.reg_write(reg, val & 0xFFFFFFFFFFFFFFFF)
        rsp, rbp = STACK + 0xFFC8, STACK + 0x8000
        sentinels = [0xD00DFEED00000000 + i for i in range(len(self._saved_regs))]
        for reg, val in zip(self._saved_regs, sentinels, strict=True):
            self.cpu.reg_write(reg, val)
        self.cpu.reg_write(self._rsp, rsp)
        self.cpu.reg_write(self._rbp, rbp)
        self.cpu.mem_write(rsp, struct.pack("<Q", STOP))
        self.cpu.emu_start(TEXT + self.roots[name]["st_value"], STOP, count=200000)
        if self.cpu.reg_read(self._rip) != STOP:
            raise RuntimeError(f"{name} did not return to STOP")
        if self.cpu.reg_read(self._rsp) != rsp + 8 or self.cpu.reg_read(self._rbp) != rbp:
            raise RuntimeError(f"{name} unbalanced RSP/RBP")
        for reg, val in zip(self._saved_regs, sentinels, strict=True):
            if self.cpu.reg_read(reg) != val:
                raise RuntimeError(f"{name} clobbered callee-saved reg {reg}")
        return self.cpu.reg_read(self._rax) & 0xFFFFFFFF

    def u8(self, addr: int) -> int: return self.cpu.mem_read(addr, 1)[0]
    def u32(self, addr: int) -> int: return struct.unpack("<I", self.cpu.mem_read(addr, 4))[0]
    def u64(self, addr: int) -> int: return struct.unpack("<Q", self.cpu.mem_read(addr, 8))[0]
    def b(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, bytes([val & 0xFF]))
    def d(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))
    def q(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))


def run_checks(h: MultiGpuOracle) -> int:
    passed = 0

    def check(label: str, cond: bool, detail: str = "") -> None:
        nonlocal passed
        if not cond:
            raise RuntimeError(f"FAIL [{label}]: {detail}")
        passed += 1

    def expect(label: str, rc: int, exp_rc: int, *, calls: list | None = None, writes: list | None = None) -> None:
        check(f"{label}_rc", rc == exp_rc, f"rc={rc:#x} expected={exp_rc:#x}")
        if calls is not None:
            check(f"{label}_calls", h.state["calls"] == calls, f"calls={h.state['calls']} expected={calls}")
        if writes is not None:
            check(f"{label}_writes", h.writes == writes, f"writes={h.writes} expected={writes}")
        leftover = {k: v for k, v in h.state["mocks"].items() if v}
        check(f"{label}_mocks", not leftover, f"unconsumed={leftover}")

    # 1. _nv028854rm (FM_SESSION_SET_FM_STATE)
    for init_done, exp_byte, exp_w in ((0x00, 0x01, [(OBJSYS + 0x6D, 1, 1)]), (0x01, 0x01, []), (0x7F, 0x7F, [])):
        h.reset_state()
        h.b(OBJSYS + 0x6D, init_done)
        expect(f"set_fm_{init_done:#x}", h.call("_nv028854rm", OBJ), 0, calls=[], writes=exp_w)
        check(f"set_fm_{init_done:#x}_val", h.u8(OBJSYS + 0x6D) == exp_byte)

    # 2. _nv019698rm (SYSTEM_GET_FABRIC_STATUS)
    for req, done, prog, exp in (
        (0, 0, 0, 1), (0, 1, 0, 1), (0, 0, 1, 1), (0, 1, 1, 1),
        (1, 0, 0, 2), (1, 0, 1, 3), (1, 0, 2, 3), (1, 0, 0xFF, 3),
        (1, 1, 0, 4), (1, 1, 1, 4), (1, 2, 0, 4),
    ):
        h.reset_state()
        h.cpu.mem_write(OBJSYS + 0x6C, bytes((req, done, prog)))
        expect(f"fm_st_{req}_{done}_{prog}", h.call("_nv019698rm", OBJ, OUT), 0, calls=[], writes=[(OUT, 4, exp)])
        check(f"fm_st_{req}_{done}_{prog}_val", h.u32(OUT) == exp)

    # 3. _nv028853rm (FM_SESSION_CLEAR_FM_STATE)
    for init_done, sub_ret, exp_clear, exp_clean in (
        (0, 0, False, False), (0, 1, False, False), (1, 1, True, False),
        (1, 3, True, False), (1, 0, True, True), (1, 0x100, True, True), (2, 2, True, True),
    ):
        h.reset_state()
        h.q(OBJSYS + 0x260, SUBOBJ)
        h.b(OBJSYS + 0x6D, init_done)
        h.state["mocks"]["_nv026940rm"] = [sub_ret]
        calls = [("_nv026940rm", SUBOBJ, init_done)]  # verifies init_done unchanged on _nv026940rm entry
        if exp_clean:
            calls += [("_nv012311rm", 0), ("_nv047869rm", 0x0E278351, 0x00670000)]  # cleared before _nv012311rm
        exp_w = [(OBJSYS + 0x6D, 1, 0)] if exp_clear else []
        expect(f"clr_fm_{init_done}_{sub_ret:#x}", h.call("_nv028853rm", OBJ), 0, calls=calls, writes=exp_w)
        check(f"clr_fm_{init_done}_{sub_ret:#x}_val", h.u8(OBJSYS + 0x6D) == (0 if exp_clear else init_done))

    # 4. _nv044190rm (NV00FD_CTRL_CMD_GET_INFO) — post-lock re-read + tail 0x1c..0x20 untouched
    h.reset_state()
    h.q(OBJ + 0x228, OBJ_PRIV)
    h.q(OBJ_PRIV + 0x100, LOCK_A)
    h.q(OBJ_PRIV + 0x88, 0x1111111122222222)
    h.q(OBJ_PRIV2 + 0x88, 0x40000000); h.q(OBJ_PRIV2 + 0x90, PAGE_2M)
    h.q(OBJ_PRIV2 + 0x98, 0xDEADBEEF00000003); h.d(OBJ_PRIV2 + 0xA4, 8); h.d(OBJ_PRIV2 + 0xA8, 3)
    h.state["on_lock"] = lambda: h.q(OBJ + 0x228, OBJ_PRIV2)
    h.cpu.mem_write(OUT, b"\xAA" * 32)
    expect(
        "mc_get_info", h.call("_nv044190rm", OBJ, OUT), 0,
        calls=[("_nv052727rm", LOCK_A), ("_nv052734rm", LOCK_A)],
        writes=[(OUT, 8, 0x40000000), (OUT + 8, 8, PAGE_2M), (OUT + 16, 4, 3), (OUT + 20, 4, 8), (OUT + 24, 4, 3)],
    )
    check("mc_get_info_tail", bytes(h.cpu.mem_read(OUT + 28, 4)) == b"\xAA" * 4)

    # 5. _nv044175rm (NV00F9_CTRL_CMD_GET_INFO) — locks r13+0x80, reads (+0x08, +0x00), tail untouched
    h.reset_state()
    h.q(OBJ + 0x228, OBJ_PRIV); h.q(OBJ + 0x210, MEM_WRAP); h.q(OBJ_PRIV + 0x80, LOCK_B)
    h.q(MEM_WRAP + 0x118, MEM_INFO); h.q(MEM_INFO + 0x30, 0x80000000)
    h.d(ATTR + 0x08, 0x5A); h.q(ATTR + 0x00, 0x0102030405060708)
    h.state["mocks"] = {"_nv043716rm": [ATTR], "_nv043720rm": [PAGE_512M]}
    h.cpu.mem_write(OUT, b"\xCC" * 32)
    expect(
        "import_ref_get_info", h.call("_nv044175rm", OBJ, OUT), 0,
        calls=[("_nv052727rm", LOCK_B), ("_nv043716rm", MEM_INFO), ("_nv043720rm", MEM_INFO, 1), ("_nv052734rm", LOCK_B)],
        writes=[(OUT + 16, 4, 0x5A), (OUT + 20, 8, 0x0102030405060708), (OUT, 8, 0x80000000), (OUT + 8, 8, PAGE_512M)],
    )
    check("import_ref_tail", bytes(h.cpu.mem_read(OUT + 28, 4)) == b"\xCC" * 4)

    # 6. _nv044159rm (NV00F8_CTRL_CMD_DESCRIBE) — no lock, NULL mem_info -> 0x1f, reads (+0x14, +0x0c)
    h.reset_state(); h.q(OBJ + 0x210, MEM_WRAP); h.cpu.mem_write(OUT, b"\xDD" * 32)
    expect("export_desc_null", h.call("_nv044159rm", OBJ, OUT), 0x1F, calls=[], writes=[])

    h.reset_state(); h.q(OBJ + 0x210, MEM_WRAP); h.q(MEM_WRAP + 0x118, MEM_INFO)
    h.q(MEM_INFO + 0x30, 0x20000000); h.d(ATTR + 0x14, 0xA5); h.q(ATTR + 0x0C, 0x1122334455667788)
    h.state["mocks"] = {"_nv043716rm": [ATTR], "_nv043720rm": [PAGE_2M]}
    h.cpu.mem_write(OUT, b"\xDD" * 32)
    expect(
        "export_desc_ok", h.call("_nv044159rm", OBJ, OUT), 0,
        calls=[("_nv043716rm", MEM_INFO), ("_nv043720rm", MEM_INFO, 1)],
        writes=[(OUT, 8, 0x20000000), (OUT + 8, 8, PAGE_2M), (OUT + 16, 4, 0xA5), (OUT + 20, 8, 0x1122334455667788)],
    )
    check("export_desc_tail", bytes(h.cpu.mem_read(OUT + 28, 4)) == b"\xDD" * 4)

    # 7. _nv019699rm (IMEX/system features)
    h.reset_state(); h.q(h.objsys_ptr_addr, 0); h.d(OUT, 0xBEEF)
    expect(
        "imex_feat_null_sys", h.call("_nv019699rm", OBJ, OUT), 0x40,
        calls=[("_nv047869rm", 0x0E988ED8, 0x03640000), ("_nv046745rm", 0x364)], writes=[],
    )
    for lock_ret in (0, 0x100):
        h.reset_state(); h.state["mocks"]["_nv054248rm"] = [lock_ret]
        expect(
            f"imex_feat_nolock_{lock_ret:#x}", h.call("_nv019699rm", OBJ, OUT), 0x2F,
            calls=[("_nv054248rm",), ("_nv047869rm", 0x0E988ED8, 0x03660000), ("_nv046745rm", 0x366)], writes=[],
        )
    for sup, cnt, f7e, exp_flags, calls_cnt in (
        (0, 99, 0, 0x01, False), (0x100, 99, 1, 0x11, False),
        (1, 0, 0, 0x01, True), (1, 0, 1, 0x11, True),
        (1, 2048, 0, 0x09, True), (1, 2048, 1, 0x19, True),
        (1, 0xFFFFFFFF, 0, 0x09, True), (1, 0xFFFFFFFF, 0xFE, 0x19, True),
    ):
        h.reset_state(); h.b(OBJSYS + 0x7E, f7e)
        h.state["mocks"] = {"_nv054248rm": [1], "_nv049709rm": [sup], **({"_nv049707rm": [cnt]} if calls_cnt else {})}
        exp_calls = [("_nv054248rm",), ("_nv049709rm",)] + ([("_nv049707rm",)] if calls_cnt else [])
        expect(
            f"imex_feat_{sup:#x}_{cnt:#x}_{f7e:#x}", h.call("_nv019699rm", OBJ, OUT), 0,
            calls=exp_calls, writes=[(OUT, 4, exp_flags)],
        )

    # 8. _nv019601rm (IMEX client channel subscribe)
    fd64 = 0x123456789ABCDEF0
    for label, bound, sup, cnt, get, exp_rc, exp_bound, exp_out, exp_w in (
        ("nosup_0", 0xFFFFFFFF, 0, None, None, 0x56, 0xFFFFFFFF, 0xCAFEBABE, []),
        ("nosup_100_prio", 7, 0x100, None, None, 0x56, 7, 0xCAFEBABE, []),
        ("nocnt_prio", 7, 1, 0, None, 0x56, 7, 0xCAFEBABE, []),
        ("perm_neg1_prio", 7, 1, 16, 0xFFFFFFFF, 0x1B, 7, 0xCAFEBABE, []),
        ("perm_neg128", 0xFFFFFFFF, 1, 16, 0xFFFFFF80, 0x1B, 0xFFFFFFFF, 0xCAFEBABE, []),
        ("bind_0", 0xFFFFFFFF, 1, 16, 0, 0x00, 0, 0, [(CLIENT + 0x258, 4, 0), (PARAMS + 8, 4, 0)]),
        ("bind_7_negcnt", 0xFFFFFFFF, 1, 0xFFFFFFFF, 7, 0x00, 7, 7, [(CLIENT + 0x258, 4, 7), (PARAMS + 8, 4, 7)]),
        ("idempotent", 7, 1, 16, 7, 0x00, 7, 7, [(PARAMS + 8, 4, 7)]),
        ("conflict", 7, 1, 16, 8, 0x63, 7, 0xCAFEBABE, []),
    ):
        h.reset_state()
        h.q(OBJ + 0xE0, CALL_CTX); h.q(CALL_CTX + 0x48, RES_REF); h.q(RES_REF, CLIENT_RES)
        h.d(CLIENT + 0x258, bound); h.q(PARAMS, fd64); h.d(PARAMS + 8, 0xCAFEBABE)
        h.state["mocks"] = {"_nv005245rm": [CLIENT], "_nv049709rm": [sup]}
        calls = [("_nv005245rm", CLIENT_RES, h.class_desc_addr), ("_nv049709rm",)]
        if cnt is not None:
            h.state["mocks"]["_nv049707rm"] = [cnt]; calls.append(("_nv049707rm",))
        if get is not None:
            h.state["mocks"]["_nv049708rm"] = [get]; calls.append(("_nv049708rm", fd64))
        expect(f"imex_bind_{label}", h.call("_nv019601rm", OBJ, PARAMS), exp_rc, calls=calls, writes=exp_w)
        check(f"imex_bind_{label}_st", h.u32(CLIENT + 0x258) == exp_bound and h.u32(PARAMS + 8) == exp_out)

    # 9. _nv014097rm (NV00FD_CTRL_CMD_SET_FAILURE)
    h.reset_state(); h.q(CALL_CTX + 0x08, RES_REF); h.d(CALL_CTX + 0x28, 0x77)
    h.state["mocks"] = {"_nv054073rm": [CALL_CTX], "_nv005245rm": [0]}
    expect(
        "mc_fail_null_client", h.call("_nv014097rm", OBJ, PARAMS), 0x23,
        calls=[("_nv054073rm",), ("_nv005245rm", RES_REF, h.class_desc_addr),
               ("_nv047869rm", 0x0E87A621, 0x08A80000), ("_nv046745rm", 0x8A8)],
        writes=[],
    )
    for label, cap, flags_a0, st_val, exp_rc, extra_calls, exp_w in (
        ("nocap_0_prio", 0, 1, 0x00, 0x1B, [], []),
        ("nocap_100", 0x100, 0, 0x40, 0x1B, [], []),
        ("ready_1_prio", 1, 0x01, 0x00, 0x56, [("_nv047869rm", 0x0E87A621, 0x08B20000)], []),
        ("ready_3", 1, 0x03, 0x40, 0x56, [("_nv047869rm", 0x0E87A621, 0x08B20000)], []),
        ("status_0", 1, 0x00, 0x00, 0x1F, [], []),
        ("status_55", 1, 0x00, 0x55, 0x1F, [], []),
        ("ok_bit1_ignored", 1, 0x02, 0x40, 0x00, [("_nv014063rm", OBJ_PRIV, 0x40)], [(OBJ_PRIV + 0x78, 4, 0x40)]),
    ):
        h.reset_state(); h.q(CALL_CTX + 0x08, RES_REF); h.d(CALL_CTX + 0x28, 0x77)
        h.q(OBJ + 0x228, OBJ_PRIV); h.b(OBJ_PRIV + 0xA0, flags_a0); h.d(OBJ_PRIV + 0x78, 0x1234); h.d(PARAMS, st_val)
        h.state["mocks"] = {"_nv054073rm": [CALL_CTX], "_nv005245rm": [CLIENT], "_nv054366rm": [cap]}
        calls = [("_nv054073rm",), ("_nv005245rm", RES_REF, h.class_desc_addr), ("_nv054366rm", CLIENT, 4, 0x77), *extra_calls]
        expect(f"mc_fail_{label}", h.call("_nv014097rm", OBJ, PARAMS), exp_rc, calls=calls, writes=exp_w)

    # 10. _nv044168rm (NV00FB_CTRL_CMD_VALIDATE)
    def setup_val(
        *, page_size: int = PAGE_2M, size: int = 4 * PAGE_2M, offset: int = 0, total: int = 4,
        imported: int = 0, pfns: list[int] | None = None, num_pfns: int | None = None,
        mem_attr: int = 0x33, flags: int = 0, ctx: int = 0,
    ) -> None:
        h.reset_state()
        h.q(OBJ + 0xD8, imported); h.q(OBJ + 0xE0, ctx); h.q(OBJ + 0xE8, IMP_HANDLE)
        h.q(PARAMS + 0x08, page_size); h.q(PARAMS + 0x10, size)
        h.q(PARAMS + 0x38, offset); h.q(PARAMS + 0x40, total)
        plist = [0x100, 0x101] if pfns is None else pfns
        for i, p in enumerate(plist):
            h.d(PARAMS + 0x48 + i * 4, p)
        h.d(PARAMS + 0x848, len(plist) if num_pfns is None else num_pfns)
        h.d(PARAMS + 0x84C, mem_attr); h.d(PARAMS + 0x850, flags); h.b(PARAMS + 0x854, 0xFF)

    def pfn_writes(pfns: list[int]) -> list[tuple[int, int, int]]:
        return [(PHYS_BUF + i * 8, 8, (p & 0xFFFFFFFF) << 21) for i, p in enumerate(pfns)]

    # 10a. Abort path short-circuits validation and propagates _nv036849rm status.
    for flags_val, fin_rc in ((1, 0), (3, 0x40)):
        setup_val(total=0, num_pfns=999, page_size=0x1000, flags=flags_val, ctx=IMP_CTX)
        h.state["mocks"]["_nv036849rm"] = [fin_rc]
        expect(
            f"val_abort_{flags_val}_{fin_rc:#x}", h.call("_nv044168rm", OBJ, PARAMS), fin_rc,
            calls=[("_nv036849rm", IMP_HANDLE, 0), ("_nv052701rm", 0)], writes=[(PARAMS + 0x854, 1, 0)],
        )
        check(f"val_abort_{flags_val}_{fin_rc:#x}_st", h.u64(OBJ + 0xD8) == 0 and h.u64(OBJ + 0xE0) == IMP_CTX)

    # 10b. Validation error matrix (only write is clearing bDone to 0).
    for label, kw, exp_rc in (
        ("total_zero", {"total": 0}, 0x1F), ("imp_eq_total", {"imported": 4, "total": 4}, 0x1F),
        ("imp_gt_total", {"imported": 5, "total": 4}, 0x1F), ("num_pfns_513", {"num_pfns": 513}, 0x1F),
        ("past_end", {"offset": 3, "num_pfns": 2, "total": 4}, 0x5B),
        ("u64_ovf", {"offset": 0xFFFFFFFFFFFFFFFF, "num_pfns": 1, "total": 4}, 0x5B),
        ("bad_ps_4k", {"page_size": 0x1000, "size": 0x1000}, 0x1F),
        ("bad_ps_4m", {"page_size": 0x400000, "size": 0x400000}, 0x1F),
        ("size_zero", {"size": 0}, 0x1F),
        ("unalign_2m", {"page_size": PAGE_2M, "size": PAGE_2M + 1}, 0x1F),
        ("unalign_512m", {"page_size": PAGE_512M, "size": PAGE_2M}, 0x1F),
        ("unalign_256g", {"page_size": PAGE_256G, "size": PAGE_512M}, 0x1F),
    ):
        setup_val(**kw)
        expect(f"val_err_{label}", h.call("_nv044168rm", OBJ, PARAMS), exp_rc, calls=[], writes=[(PARAMS + 0x854, 1, 0)])

    # 10c. Allocation & context-creation failures return 0x51.
    setup_val(); h.state["mocks"]["_nv052687rm"] = [0]
    expect("val_alloc_fail", h.call("_nv044168rm", OBJ, PARAMS), 0x51,
           calls=[("_nv052687rm", 16)], writes=[(PARAMS + 0x854, 1, 0)])
    check("val_alloc_fail_st", h.u64(OBJ + 0xD8) == 0 and h.u64(OBJ + 0xE0) == 0)

    setup_val(); h.state["mocks"] = {"_nv052687rm": [PHYS_BUF], "_nv012967rm": [0]}
    expect(
        "val_ctx_fail", h.call("_nv044168rm", OBJ, PARAMS), 0x51,
        calls=[("_nv052687rm", 16), ("_nv012967rm", PARAMS, PARAMS + 0x30, 0x33, 0), ("_nv052701rm", PHYS_BUF)],
        writes=[(PARAMS + 0x854, 1, 0), *pfn_writes([0x100, 0x101])],
    )
    check("val_ctx_fail_st", h.u64(OBJ + 0xD8) == 0 and h.u64(OBJ + 0xE0) == 0)

    # 10d. Valid page sizes (2M, 512M, 256G) decode with << 21; flags=2 runs normal path; high-bit PFN zero-extended.
    for ps, pfns in ((PAGE_2M, [0x12, 0x34]), (PAGE_512M, [0x12, 0xFFFFFFFF]), (PAGE_256G, [0x12, 0x34])):
        setup_val(page_size=ps, size=ps, pfns=pfns, total=4, flags=0x2)
        h.state["mocks"] = {"_nv052687rm": [PHYS_BUF], "_nv012967rm": [IMP_CTX]}
        expect(
            f"val_ps_{ps:#x}", h.call("_nv044168rm", OBJ, PARAMS), 0,
            calls=[("_nv052687rm", 16), ("_nv012967rm", PARAMS, PARAMS + 0x30, 0x33, 0),
                   ("_nv043702rm", IMP_CTX, 0, PHYS_BUF, 2, ps), ("_nv052701rm", PHYS_BUF)],
            writes=[(PARAMS + 0x854, 1, 0), *pfn_writes(pfns), (OBJ + 0xE0, 8, IMP_CTX), (OBJ + 0xD8, 8, 2), (PARAMS + 0x854, 1, 0)],
        )
        check(f"val_ps_{ps:#x}_pfns", h.state["decoded_pfns"] == [p << 21 for p in pfns])

    # 10e. Multi-batch (2 + 2 = 4) with finalize entry-state assertion.
    setup_val(pfns=[0x123, 0x124], offset=0, total=4)
    h.state["mocks"] = {"_nv052687rm": [PHYS_BUF], "_nv012967rm": [IMP_CTX]}
    expect(
        "val_batch1", h.call("_nv044168rm", OBJ, PARAMS), 0,
        calls=[("_nv052687rm", 16), ("_nv012967rm", PARAMS, PARAMS + 0x30, 0x33, 0),
               ("_nv043702rm", IMP_CTX, 0, PHYS_BUF, 2, PAGE_2M), ("_nv052701rm", PHYS_BUF)],
        writes=[(PARAMS + 0x854, 1, 0), *pfn_writes([0x123, 0x124]), (OBJ + 0xE0, 8, IMP_CTX), (OBJ + 0xD8, 8, 2), (PARAMS + 0x854, 1, 0)],
    )
    check("val_batch1_pfns", h.state["decoded_pfns"] == [0x123 << 21, 0x124 << 21])

    h.q(PARAMS + 0x38, 2); h.d(PARAMS + 0x48, 0x125); h.d(PARAMS + 0x4C, 0x126)
    h.writes.clear(); h.state["calls"].clear(); h.state["decoded_pfns"] = None
    h.state["mocks"] = {"_nv052687rm": [PHYS_BUF], "_nv036849rm": [0]}
    fin_snap: list[tuple[int, int, int]] = []
    h.state["on_finalize"] = lambda: fin_snap.append((h.u64(OBJ + 0xD8), h.u8(PARAMS + 0x854), h.u64(OBJ + 0xE0)))
    expect(
        "val_batch2", h.call("_nv044168rm", OBJ, PARAMS), 0,
        calls=[("_nv052687rm", 16), ("_nv043702rm", IMP_CTX, 2, PHYS_BUF, 2, PAGE_2M),
               ("_nv036849rm", IMP_HANDLE, IMP_CTX), ("_nv052701rm", PHYS_BUF)],
        writes=[(PARAMS + 0x854, 1, 0), *pfn_writes([0x125, 0x126]), (OBJ + 0xD8, 8, 4), (PARAMS + 0x854, 1, 1), (OBJ + 0xE0, 8, 0)],
    )
    check("val_batch2_snap", fin_snap == [(4, 1, IMP_CTX)] and h.state["decoded_pfns"] == [0x125 << 21, 0x126 << 21])

    # 10f. Single-PFN fast path (_nv043766rm) & finalize error preserves obj+0xe0.
    setup_val(pfns=[0x555], offset=0, total=1)
    h.state["mocks"] = {"_nv052687rm": [PHYS_BUF], "_nv012967rm": [IMP_CTX], "_nv036849rm": [0x40]}
    expect(
        "val_single_fin_err", h.call("_nv044168rm", OBJ, PARAMS), 0x40,
        calls=[("_nv052687rm", 8), ("_nv012967rm", PARAMS, PARAMS + 0x30, 0x33, 1),
               ("_nv043766rm", IMP_CTX, 1, 0, 0x555 << 21), ("_nv036849rm", IMP_HANDLE, IMP_CTX), ("_nv052701rm", PHYS_BUF)],
        writes=[(PARAMS + 0x854, 1, 0), *pfn_writes([0x555]), (OBJ + 0xE0, 8, IMP_CTX), (OBJ + 0xD8, 8, 1), (PARAMS + 0x854, 1, 1)],
    )
    check("val_single_fin_err_ctx", h.u64(OBJ + 0xE0) == IMP_CTX)

    # 10g. Zero-PFN batch, max 512-PFN batch, 32-bit offset truncation, and imported-vs-offset independence.
    setup_val(pfns=[], num_pfns=0, total=2)
    h.state["mocks"] = {"_nv052687rm": [PHYS_BUF], "_nv012967rm": [IMP_CTX]}
    expect(
        "val_zero_pfns", h.call("_nv044168rm", OBJ, PARAMS), 0,
        calls=[("_nv052687rm", 0), ("_nv012967rm", PARAMS, PARAMS + 0x30, 0x33, 0),
               ("_nv043702rm", IMP_CTX, 0, PHYS_BUF, 0, PAGE_2M), ("_nv052701rm", PHYS_BUF)],
        writes=[(PARAMS + 0x854, 1, 0), (OBJ + 0xE0, 8, IMP_CTX), (OBJ + 0xD8, 8, 0), (PARAMS + 0x854, 1, 0)],
    )

    pfns512 = [0x1000 + i for i in range(512)]
    setup_val(pfns=pfns512, total=512, ctx=IMP_CTX)
    h.state["mocks"] = {"_nv052687rm": [PHYS_BUF], "_nv036849rm": [0]}
    expect(
        "val_max_512", h.call("_nv044168rm", OBJ, PARAMS), 0,
        calls=[("_nv052687rm", 512 * 8), ("_nv043702rm", IMP_CTX, 0, PHYS_BUF, 512, PAGE_2M),
               ("_nv036849rm", IMP_HANDLE, IMP_CTX), ("_nv052701rm", PHYS_BUF)],
        writes=[(PARAMS + 0x854, 1, 0), *pfn_writes(pfns512), (OBJ + 0xD8, 8, 512), (PARAMS + 0x854, 1, 1), (OBJ + 0xE0, 8, 0)],
    )
    check("val_max_512_pfns", h.state["decoded_pfns"] == [p << 21 for p in pfns512])

    setup_val(pfns=[0x77], offset=0x100000002, total=0x100000004, ctx=IMP_CTX)
    h.state["mocks"] = {"_nv052687rm": [PHYS_BUF]}
    expect(
        "val_off_u32_trunc", h.call("_nv044168rm", OBJ, PARAMS), 0,
        calls=[("_nv052687rm", 8), ("_nv043702rm", IMP_CTX, 2, PHYS_BUF, 1, PAGE_2M), ("_nv052701rm", PHYS_BUF)],
        writes=[(PARAMS + 0x854, 1, 0), *pfn_writes([0x77]), (OBJ + 0xD8, 8, 1), (PARAMS + 0x854, 1, 0)],
    )

    setup_val(pfns=[0x88, 0x89], offset=0, imported=2, total=4, ctx=IMP_CTX)
    h.state["mocks"] = {"_nv052687rm": [PHYS_BUF], "_nv036849rm": [0]}
    expect(
        "val_imp_indep_off", h.call("_nv044168rm", OBJ, PARAMS), 0,
        calls=[("_nv052687rm", 16), ("_nv043702rm", IMP_CTX, 0, PHYS_BUF, 2, PAGE_2M),
               ("_nv036849rm", IMP_HANDLE, IMP_CTX), ("_nv052701rm", PHYS_BUF)],
        writes=[(PARAMS + 0x854, 1, 0), *pfn_writes([0x88, 0x89]), (OBJ + 0xD8, 8, 4), (PARAMS + 0x854, 1, 1), (OBJ + 0xE0, 8, 0)],
    )

    unreached = [n for n, c in h.entry_counts.items() if c == 0]
    check("all_roots_executed", not unreached, f"unreached={unreached}")
    return passed


def main() -> int:
    desc = (__doc__ or "multi_gpu Unicorn binary oracle").splitlines()[0]
    parser = argparse.ArgumentParser(description=desc)
    parser.add_argument("--binary", type=Path, default=None, help="Path to stock 580.178.04 nv-kernel.o_binary.")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 if nv-kernel.o_binary is absent.")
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
    passed = run_checks(MultiGpuOracle(binary))
    print(f"OK: {passed} multi_gpu Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
