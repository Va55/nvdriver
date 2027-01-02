#!/usr/bin/env python3
"""Unicorn binary oracle for GV100 PMU unload helpers (`pmu_unload.rs`).

Executes stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for all 14
`_nv*rm` functions referenced by `src/nvidia/src/gpu/pmu_unload.rs`:
  - `_nv052517rm`: PMU Unload (clears `flcn+0x3a7/+0x3aa/+0x3af`, stores flags
    at `bif+0xb9c`, selects detach vs reset via `flcn+0x583` & `(pmu+0xb08)+0x48`,
    swallows `_nv052000rm`/`_nv015277rm` errors, gates `_nv052624rm` on
    `pmu+0xf00 == 0` and `_nv052322rm` on `pmu+0x5c7 && pmu+0x42b && !pmu+0xd8c`).
  - `_nv052000rm`: detach/teardown (`pmu+0x9a2` early OK, `bDetach=1` quiesce,
    20B `[0,0x0f,1,...]` on queue 0, wait via `_nv052635rm` pred `_nv055425rm`
    line `0x7b8`, `IRQMCLR=0x40`, reset on fail; `bDetach=0` two-phase `+0xa70`).
  - `_nv052194rm`: PMU+0xa70 reset (`pmu+0x80 == 0` -> `0x1b`, NOT `0x56`).
  - `_nv052235rm`: PMU+0xaa0 IRQ mask (`dl=0` -> `IRQMCLR=0x40`, else `IRQMSET`).
  - `_nv051831rm`: kernel-side state clear (zeroes `+0x80` on OK only).
  - `_nv052443rm`: transport teardown (`_nv052462rm` + `_nv028649rm`).
  - `_nv052043rm`: PMU+0x2e0 launcher gates (ONLY `0x56` return among all 14
    functions is `gpu+0x1ea0 == NULL`; state-in-use returns `0x63`).
  - `_nv015277rm`: reset/restore hook (skips on `gpu+0x917/0x918/0x926` or
    `!pmu+0x42a` or `!pmu+0xf28`; calls native `_nv052253rm`).
  - `_nv044310rm`: MemorySystem quiesce/resume (`edx>1` -> `0x1f`, timeout
    `0x65`, `_nv045002rm` error lock-release asymmetry).
  - `_nv052253rm`: reset after failure (`+0x48` logs 5 tags & continues;
    `+0x58(0)` error skips `+0x58(1)`).
  - `_nv052598rm`, `_nv052624rm`, `_nv052322rm`: surface/buffer unmap helpers.
  - `_nv051856rm`: PMU Destroy (list drain, conditional cleanup, tail
    `_nv052641rm` with `SYS_OBJ` from `_nv029075rm`).

Notable `[A]` findings vs `src/nvidia/src/gpu/pmu_unload.rs`:
  - Neither `_nv052517rm` nor `_nv052000rm` ever returns `0x56`
    (`NV_ERR_NOT_SUPPORTED`); `pmu_unload.rs` synthesizes `0x56` for unknown
    `(kernel_state, transport.is_ready())` pairs and in `engine_reset`.
  - `_nv052194rm` returns `0x1b` (not `0x56`) when `pmu+0x80` returns false.
  - `_nv052517rm` additionally requires `pmu+0xd8c == 0` before `_nv052322rm`.
  - `_nv044310rm` skips `_nv043006rm(..., 0)` when `_nv045002rm` fails.

Fixture-hooked: external callees not in `PINNED_SYMBOLS` and indirect stubs.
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

STATUS_OK, STATUS_ERR_GENERIC, STATUS_INVALID_ARGUMENT = 0x00, 0x1B, 0x1F
STATUS_INVALID_POINTER, STATUS_INVALID_STATE = 0x3D, 0x40
STATUS_NOT_SUPPORTED, STATUS_STATE_IN_USE, STATUS_TIMEOUT = 0x56, 0x63, 0x65
IRQMSET, IRQMCLR, MSG_IRQ = 0x10A010, 0x10A014, 0x40
DETACH_PRED_OFFSET, PMU_2043_SUB_OFFSET = 0x9F1BC0, 0xA1B020  # _nv055425rm, _nv052647rm

PINNED_SYMBOLS: dict[str, tuple[int, int]] = {
    "_nv052517rm": (0x9F4C10, 1205), "_nv052000rm": (0x9F47E0, 1068), "_nv052194rm": (0xA1C9B0, 413),
    "_nv052235rm": (0xA1A2B0, 54), "_nv051831rm": (0x9F6B80, 107), "_nv052443rm": (0xA07F00, 81),
    "_nv052043rm": (0xA1B180, 1938), "_nv015277rm": (0xA04D00, 298), "_nv044310rm": (0x48CBD0, 655),
    "_nv052253rm": (0x9FFF70, 280), "_nv052598rm": (0xA09770, 68), "_nv052624rm": (0xA03FB0, 240),
    "_nv052322rm": (0xA00B10, 33), "_nv051856rm": (0x9F5B00, 482),
}
ROOTS = tuple(PINNED_SYMBOLS)
HOOKED = (
    "_nv017905rm", "_nv028436rm", "_nv028437rm", "_nv028452rm", "_nv028477rm",
    "_nv028523rm", "_nv028649rm", "_nv028727rm", "_nv028767rm", "_nv028768rm",
    "_nv029196rm", "_nv029201rm", "_nv037133rm", "_nv043006rm", "_nv043705rm",
    "_nv043772rm", "_nv043773rm", "_nv045002rm", "_nv046745rm", "_nv046747rm",
    "_nv046751rm", "_nv047868rm", "_nv047869rm", "_nv052031rm", "_nv052052rm",
    "_nv052058rm", "_nv052272rm", "_nv052293rm", "_nv052305rm", "_nv052313rm",
    "_nv052319rm", "_nv052341rm", "_nv052461rm", "_nv052462rm", "_nv052478rm",
    "_nv052512rm", "_nv052565rm", "_nv052586rm", "_nv052609rm", "_nv052612rm",
    "_nv052622rm", "_nv052635rm", "_nv052639rm", "_nv052641rm", "_nv052647rm",
    "_nv052705rm", "_nv053003rm", "_nv053907rm", "_nv053908rm", "_nv053912rm",
)

TEXT, RODATA, DATA, STACK, STOP = 0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000
GPU, PMU, PMU_VT, FLCN, KSTATE, KSTATE_VT = (
    DATA, DATA + 0x7000, DATA + 0x8800, DATA + 0x8D00, DATA + 0x9300, DATA + 0x9400,
)
TRANS, TRANS_VT, BIF, MC, MEMSYS, RESTORE_OBJ = (
    DATA + 0x9500, DATA + 0x9600, DATA + 0x9700, DATA + 0xA400, DATA + 0xA500, DATA + 0xB100,
)
SURF, SURF_SUB, BUF_WRAP, BUF_OBJ, BUF_VT = (
    DATA + 0xB300, DATA + 0xB500, DATA + 0xB600, DATA + 0xB700, DATA + 0xB800,
)
SUB_OBJ, SUB_VT, NODE1, NODE2, NODE_VT, DESC_OBJ = (
    DATA + 0xB900, DATA + 0xBA00, DATA + 0xBB00, DATA + 0xBC00, DATA + 0xBD00, DATA + 0xBE00,
)
PMU_IFACE, PMU_IFACE_VT, ENTRY_OBJ, LOCK_OBJ = (
    DATA + 0xBF00, DATA + 0xC000, DATA + 0xC100, DATA + 0xC200,
)
SYS_PTR, SYS_HOLDER, SYS_OBJ, DYN_OBJ, DATA_MAP_SIZE = (
    DATA + 0xC300, DATA + 0xC400, DATA + 0xC700, DATA + 0xC800, 0xF000,
)

INDIRECT_RAX, INDIRECT_RDX = STOP + 0x100, STOP + 0x110
STUB_NAMES = (
    "PMU_358", "PMU_360", "PMU_410", "PMU_2D0", "PMU_48", "PMU_58", "PMU_78", "PMU_80",
    "PMU_A60", "PMU_A70", "PMU_A88", "PMU_AA0", "FLCN_370", "FLCN_IF_D0", "KS_38", "KS_60",
    "TRANS_40", "SURF_180", "BUF_50", "RESTORE_108", "MEM_B10", "MEM_B28", "SUB_40", "NODE_A0",
    "GPU_7C0",
)
STUBS = {name: STOP + 0x200 + 0x10 * i for i, name in enumerate(STUB_NAMES)}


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

        self._rax, self._rbp, self._rdx, self._rip, self._rsp = (
            UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RDX, UC_X86_REG_RIP, UC_X86_REG_RSP,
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
            text_shndx, rodata_shndx = elf.get_section_index(".text"), elf.get_section_index(".rodata")
            for name, (exp_addr, exp_size) in PINNED_SYMBOLS.items():
                check(counts.get(name, 0) == 1, f"root {name} not unique")
                s = self.by_name[name]
                check(s["st_shndx"] == text_shndx and s["st_value"] == exp_addr and s["st_size"] == exp_size, f"bad {name}")
            check(set(ROOTS).isdisjoint(HOOKED), "ROOTS/HOOKED overlap")
            for name in HOOKED + ("_nv029075rm", "_nv055425rm"):
                check(counts.get(name, 0) == 1, f"symbol {name} not unique")
                if name != "_nv029075rm":
                    check(self.by_name[name]["st_shndx"] == text_shndx, f"{name} not in .text")
            check(self.by_name["_nv055425rm"]["st_value"] == DETACH_PRED_OFFSET, "pred addr mismatch")
            check(self.by_name["_nv052647rm"]["st_value"] == PMU_2043_SUB_OFFSET, "sub addr mismatch")
            text = bytearray(elf.get_section_by_name(".text").data())
            rodata = elf.get_section_by_name(".rodata").data()
            relocs = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in elf.get_section_by_name(".rela.text").iter_relocations()
            )
        offsets = [r[0] for r in relocs]
        allowed = {v[0] for v in PINNED_SYMBOLS.values()} | {self.by_name[n]["st_value"] for n in HOOKED}
        allowed |= {self.by_name[f"{n}.cold"]["st_value"] for n in ("_nv052443rm", "_nv052043rm", "_nv044310rm", "_nv051856rm")}
        for name in ROOTS:
            start, size = PINNED_SYMBOLS[name]
            for off, kind, sym_idx, addend in relocs[
                bisect.bisect_left(offsets, start) : bisect.bisect_left(offsets, start + size)
            ]:
                t = symbols[sym_idx]
                if t.name == "__x86_indirect_thunk_rax":
                    addr = INDIRECT_RAX
                elif t.name == "__x86_indirect_thunk_rdx":
                    addr = INDIRECT_RDX
                elif t.name == "_nv029075rm":
                    addr = SYS_PTR
                elif t["st_shndx"] == text_shndx:
                    addr = TEXT + t["st_value"]
                    if kind == 2 and off > 0 and text[off - 1] in (0xE8, 0xE9):
                        check(t["st_value"] + addend + 4 in allowed, f"unhooked target in {name}: {t.name or hex(t['st_value'] + addend + 4)}")
                elif t["st_shndx"] == rodata_shndx:
                    addr = RODATA + t["st_value"]
                else:
                    raise RuntimeError(f"unsupported section {t['st_shndx']} in {name}")
                check(kind in (2, 11) and off + 4 <= start + size, f"bad reloc {kind} in {name}")
                val = addr + addend - (TEXT + off if kind == 2 else 0)
                check(-0x80000000 <= val <= 0x7FFFFFFF, f"reloc overflow {val:#x} in {name}")
                struct.pack_into("<i", text, off, val)

        self.uc = Uc(UC_ARCH_X86, UC_MODE_64)
        for base, sz in (
            (TEXT, (len(text) + 0xFFF) & ~0xFFF), (RODATA, (len(rodata) + 0xFFF) & ~0xFFF),
            (DATA, DATA_MAP_SIZE), (STACK, 0x10000), (STOP, 0x1000),
        ):
            self.uc.mem_map(base, sz)
        self.uc.mem_write(TEXT, bytes(text))
        self.uc.mem_write(RODATA, rodata)
        self.entry_of = {n: TEXT + PINNED_SYMBOLS[n][0] for n in ROOTS}
        self.events: list[tuple] = []
        self.state: dict = {}
        self.uc.hook_add(UC_HOOK_CODE, lambda e, _a, _s, _u: e.reg_write(self._rip, e.reg_read(self._rax)), begin=INDIRECT_RAX, end=INDIRECT_RAX)
        self.uc.hook_add(UC_HOOK_CODE, lambda e, _a, _s, _u: e.reg_write(self._rip, e.reg_read(self._rdx)), begin=INDIRECT_RDX, end=INDIRECT_RDX)
        for name in HOOKED:
            entry = TEXT + self.by_name[name]["st_value"]
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=entry, end=entry)
        for name, addr in STUBS.items():
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=addr, end=addr)

    def _ret(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])

    def _make_hook(self, name: str):
        def hook(emu, _addr, _size, _user):
            a = [emu.reg_read(r) for r in self.arg_regs]
            st, ev, ret = self.state, self.events, 0
            if name == "_nv053912rm":
                ev.append(("w32", a[3] & 0xFFFFFFFF, a[4] & 0xFFFFFFFF))
            elif name == "_nv053908rm":
                ret = st.get("poll_status", STATUS_OK)
                ev.append(("poll", a[2] & 0xFFFFFFFF, a[3] & 0xFFFFFFFF, ret))
            elif name == "_nv052705rm":
                emu.mem_write(a[0], bytes([a[1] & 0xFF]) * (a[2] & 0xFFFF))
            elif name == "_nv052461rm":
                req = bytes(emu.mem_read(a[2], a[3] & 0xFFFFFFFF))
                ev.append(("cmd", a[1], a[4] & 0xFFFFFFFF, req))
                if st.get("detach_wait_byte"):
                    emu.mem_write(a[2] + 0x10, bytes([st["detach_wait_byte"]]))
                ret = st.get("cmd_status", STATUS_OK)
            elif name == "_nv052635rm":
                ev.append(("wait", a[2], struct.unpack("<Q", emu.mem_read(emu.reg_read(self._rsp) + 8, 8))[0]))
                ret = st.get("wait_status", STATUS_OK)
            elif name == "_nv047869rm":
                ev.append(("log", a[0] & 0xFFFFFFFF, a[1] & 0xFFFFFFFF, a[2] & 0xFFFFFFFF))
            elif name == "_nv047868rm":
                ev.append(("log68", a[0] & 0xFFFFFFFF, a[1] & 0xFFFFFFFF))
            elif name == "_nv046745rm":
                ev.append(("assert", a[0] & 0xFFFFFFFF))
            elif name == "_nv046747rm":
                ev.append(("status_tag", a[0] & 0xFFFFFFFF, a[1] & 0xFFFFFFFF))
            elif name == "_nv046751rm":
                ev.append(("assert51", a[0] & 0xFFFFFFFF, a[1] & 0xFFFFFFFF))
            elif name == "_nv045002rm":
                ret = st.get("memsys_find_status", STATUS_OK)
                ev.append(("memsys_find", a[2] & 0xFFFFFFFF, ret))
                if ret == STATUS_OK:
                    emu.mem_write(a[3], struct.pack("<Q", SUB_OBJ if (a[2] & 0xFFFFFFFF) == 0xFFFFFFFF else ENTRY_OBJ))
            elif name == "_nv043006rm":
                ev.append(("lock", a[1], a[2] & 0xFFFFFFFF))
                ret = st.get("lock_status", STATUS_OK) if (a[2] & 0xFFFFFFFF) else STATUS_OK
            elif name == "_nv043705rm":
                ret = st.get("memdesc_kind", 1)
                ev.append(("memdesc_kind", a[0], ret))
            elif name == "_nv052313rm":
                ret = st.get("kstate_err", STATUS_OK)
                ev.append(("ks_2313", a[0], ret))
            elif name == "_nv052305rm":
                ret = st.get("buf_check", 1)
                ev.append(("buf_2305", a[2] & 0xFFFFFFFF, ret))
            elif name == "_nv052641rm":
                ev.append(("_nv052641rm", a[0], a[1], a[2]))
            elif name in ("PMU_80", "PMU_A60"):
                ret = st.get(name, 1)
                ev.append((name, ret))
            elif name in ("PMU_A70", "PMU_AA0", "PMU_58", "PMU_78", "PMU_A88"):
                ev.append((name, a[1], a[2] & 0xFFFFFFFF))
                ret = st.get(f"{name}_{a[2] & 0xFFFFFFFF}", st.get(name, STATUS_OK))
            elif name in ("MEM_B10", "MEM_B28"):
                ev.append((name, a[2] & 0xFFFFFFFF))
                ret = st.get(name, 0)
            elif name in ("SUB_40", "RESTORE_108"):
                ev.append((name, a[1] & 0xFFFFFFFF, a[2] & 0xFFFFFFFF) if name == "SUB_40" else (name, a[2] & 0xFFFFFFFF, a[3] & 0xFFFFFFFF))
            elif name == "SURF_180":
                ev.append(("SURF_180", a[1], a[2] & 0xFFFFFFFF))
            else:
                ev.append((name, a[0], a[1]))
                ret = st.get(name, STATUS_OK)
            self._ret(emu, ret)
        return hook

    def reset(self) -> None:
        self.uc.mem_write(DATA, b"\x00" * DATA_MAP_SIZE)
        self.events.clear()
        self.state.clear()
        for addr, val in (
            (SYS_PTR, SYS_HOLDER), (SYS_HOLDER + 0x230, SYS_OBJ), (GPU + 0x7C0, STUBS["GPU_7C0"]),
            (GPU + 0x1E88, BIF), (GPU + 0x1EA0, MC), (GPU + 0x1EC0, MEMSYS),
            (GPU + 0x20C8, RESTORE_OBJ), (GPU + 0x2120, PMU), (PMU, PMU_VT),
            (PMU + 0x200, DYN_OBJ), (PMU + 0x2D0, STUBS["PMU_2D0"]), (DYN_OBJ + 0x18, FLCN),
            (PMU + 0xB08, KSTATE), (KSTATE, KSTATE_VT), (KSTATE + 0x50, FLCN),
            (PMU + 0xF68, TRANS), (TRANS, TRANS_VT), (FLCN + 0x5D8, PMU_IFACE),
            (PMU_IFACE, PMU_IFACE_VT), (RESTORE_OBJ + 0x108, STUBS["RESTORE_108"]),
            (MEMSYS + 0xB10, STUBS["MEM_B10"]), (MEMSYS + 0xB28, STUBS["MEM_B28"]),
            (SUB_OBJ + 0x50, SUB_OBJ + 0x58), (SUB_OBJ + 0x58, SUB_VT), (SUB_VT + 0x40, STUBS["SUB_40"]),
            (PMU_VT + 0x358, STUBS["PMU_358"]), (PMU_VT + 0x360, STUBS["PMU_360"]),
            (PMU_VT + 0x410, STUBS["PMU_410"]), (PMU + 0xA48, STUBS["PMU_48"]),
            (PMU + 0xA58, STUBS["PMU_58"]), (PMU + 0xA78, STUBS["PMU_78"]),
            (PMU + 0xA80, STUBS["PMU_80"]), (PMU + 0xA60, STUBS["PMU_A60"]),
            (PMU + 0xA70, STUBS["PMU_A70"]), (PMU + 0xA88, STUBS["PMU_A88"]),
            (PMU + 0xAA0, STUBS["PMU_AA0"]), (FLCN + 0x370, STUBS["FLCN_370"]),
            (PMU_IFACE_VT + 0xD0, STUBS["FLCN_IF_D0"]), (KSTATE_VT + 0x38, STUBS["KS_38"]),
            (KSTATE_VT + 0x60, STUBS["KS_60"]), (TRANS_VT + 0x40, STUBS["TRANS_40"]),
        ):
            self.q(addr, val)

    def call(self, name: str, *args: int, stack: tuple[int, ...] = ()) -> int:
        addr = self.entry_of[name]
        for reg, val in zip(self.arg_regs, args, strict=False):
            self.uc.reg_write(reg, val)
        rsp = STACK + 0xF7F8
        self.uc.reg_write(self._rsp, rsp)
        self.uc.reg_write(self._rbp, STACK + 0x8000)
        self.uc.mem_write(rsp, struct.pack(f"<{1 + len(stack)}Q", STOP, *stack))
        self.uc.emu_start(addr, STOP, count=200000)
        check(self.uc.reg_read(self._rip) == STOP, f"{name} did not stop cleanly")
        check(self.uc.reg_read(self._rbp) == STACK + 0x8000, f"{name} leaked rbp")
        return self.uc.reg_read(self._rax)

    def b(self, addr: int, val: int) -> None: self.uc.mem_write(addr, bytes([val & 0xFF]))
    def d(self, addr: int, val: int) -> None: self.uc.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))
    def q(self, addr: int, val: int) -> None: self.uc.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))
    def rb(self, addr: int) -> int: return self.uc.mem_read(addr, 1)[0]
    def rd(self, addr: int) -> int: return struct.unpack("<I", self.uc.mem_read(addr, 4))[0]
    def rq(self, addr: int) -> int: return struct.unpack("<Q", self.uc.mem_read(addr, 8))[0]


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def ok(cond: bool, msg: str) -> None:
        nonlocal passed
        check(cond, msg)
        passed += 1

    # 1. _nv052235rm: IRQMCLR (dl=0) / IRQMSET (dl!=0), always returns 0.
    for dl, reg in ((0, IRQMCLR), (1, IRQMSET), (2, IRQMSET)):
        h.reset()
        ok((h.call("_nv052235rm", GPU, PMU + 0xA00, dl) & 0xFFFFFFFF) == STATUS_OK, f"2235 dl={dl} ok")
        ok(h.events == [("w32", reg, MSG_IRQ)], f"2235 dl={dl} events={h.events}")

    # 2. _nv051831rm: clears +0x80 only when _nv052313rm succeeds.
    for err, want_80 in ((STATUS_OK, 0), (0x10, 4)):
        h.reset()
        h.q(KSTATE + 0x70, 0xCAFE)
        h.d(KSTATE + 0x80, 4)
        h.state["kstate_err"] = err
        ok((h.call("_nv051831rm", KSTATE) & 0xFFFFFFFF) == err, f"1831 err={err:#x}")
        ok(h.rd(KSTATE + 0x80) == want_80, f"1831 +80={want_80}")
        if err:
            ok(("status_tag", err, 0x3E3) in h.events, "1831 err tag 0x3e3")

    # 3. _nv052443rm: transport teardown forwards +0x9c8 (or 0) and flcn.
    for obj, want_arg, ret in ((PMU, 0x1234, 0x19), (0, 0, STATUS_OK)):
        h.reset()
        h.q(PMU + 0x9C8, 0x1234)
        h.state["_nv028649rm"] = ret
        ok((h.call("_nv052443rm", GPU, obj) & 0xFFFFFFFF) == ret, f"2443 ret={ret:#x}")
        ok(h.events == [("_nv052462rm", GPU, want_arg), ("_nv028649rm", GPU, FLCN)], f"2443 {h.events}")

    # 4. _nv052322rm: clears +8, skips null inner object, tail-calls vtable +0x50.
    for bind in (False, True):
        h.reset()
        h.b(BUF_WRAP + 8, 1)
        if bind:
            h.q(BUF_WRAP, BUF_OBJ)
            h.q(BUF_OBJ, BUF_VT)
            h.q(BUF_VT + 0x50, STUBS["BUF_50"])
        h.call("_nv052322rm", GPU, BUF_WRAP)
        ok(h.rb(BUF_WRAP + 8) == 0 and h.events == ([("BUF_50", GPU, BUF_OBJ)] if bind else []), f"2322 {bind}")

    # 5. _nv052598rm: non-null dispatches +0x180 with zext(dl); null logs _nv047868rm/_nv046751rm.
    h.reset()
    h.q(SURF + 0x180, STUBS["SURF_180"])
    h.call("_nv052598rm", GPU, SURF, 0x101)
    ok(h.events == [("SURF_180", SURF, 1)], f"2598 zext {h.events}")
    h.reset()
    h.call("_nv052598rm", GPU, 0, 0)
    ok(("log68", 0xE811B45, 0xA80000) in h.events and ("assert51", 3, 0xA8) in h.events, "2598 null")

    # 6. _nv052624rm: warning flag +0x78, kind!=2 vs kind==2, tail _nv052612rm.
    for kind, flag in ((1, 1), (2, 0)):
        h.reset()
        if flag:
            h.q(GPU + 0x22E0, 0x7777)
            h.b(SURF + 0x78, 1)
        h.q(SURF + 0x70, 0x8888000)
        h.q(SURF + 0x80, SURF_SUB)
        h.q(SURF_SUB + 0x58, DESC_OBJ)
        h.state["memdesc_kind"] = kind
        h.call("_nv052624rm", GPU, SURF)
        names = [e[0] for e in h.events]
        ok(h.rq(SURF + 0x70) == 0 and "_nv052612rm" in names, f"2624 k={kind} {names}")
        ok((("_nv043772rm" if kind == 1 else "_nv043773rm") in names) and (("_nv043773rm" if kind == 1 else "_nv043772rm") not in names), f"2624 k={kind} branch")
        ok(("assert" in names) == bool(flag) and ("_nv037133rm" in names) == bool(flag), f"2624 k={kind} flag")

    # 7. _nv052253rm: reset sequence error propagation.
    h.reset()
    h.state["PMU_48"] = 0x10
    ok((h.call("_nv052253rm", GPU, PMU + 0xA00) & 0xFFFFFFFF) == STATUS_OK, "2253 +48 err continues")
    ok(sum(1 for e in h.events if e[0] == "log") == 5, "2253 5 logs")
    ok(("PMU_58", PMU + 0xA00, 0) in h.events and ("PMU_58", PMU + 0xA00, 1) in h.events, "2253 both +58")
    for key, want_err, skip1, tag in (("PMU_58_0", 0x22, True, ("status_tag", 0x22, 0x3E)), ("PMU_58_1", 0x23, False, ("assert", 0x43))):
        h.reset()
        h.state[key] = want_err
        ok((h.call("_nv052253rm", GPU, PMU + 0xA00) & 0xFFFFFFFF) == want_err, f"2253 {key}")
        ok((("PMU_58", PMU + 0xA00, 1) not in h.events) == skip1 and tag in h.events, f"2253 {key} tag")

    # 8. _nv015277rm: early-exit guards and active path with native _nv052253rm.
    for off, is_word in ((0x917, False), (0x918, True), (0x926, False)):
        h.reset()
        h.b(PMU + 0x42A, 1)
        h.b(PMU + 0xF28, 1)
        (h.d if is_word else h.b)(GPU + off, 1)
        ok((h.call("_nv015277rm", GPU, PMU) & 0xFFFFFFFF) == STATUS_OK and not h.events, f"15277 skip {off:#x}")
    for key, want_err, tag in (("", STATUS_OK, None), ("PMU_58_0", 0x33, ("status_tag", 0x33, 0x474)), ("PMU_A88", 0x34, ("status_tag", 0x34, 0x477))):
        h.reset()
        h.b(PMU + 0x42A, 1)
        h.b(PMU + 0xF28, 1)
        h.d(PMU + 0xF2C, 0xAA)
        h.d(PMU + 0xF30, 0xBB)
        if key:
            h.state[key] = want_err
        ok((h.call("_nv015277rm", GPU, PMU) & 0xFFFFFFFF) == want_err, f"15277 {key or 'ok'}")
        ok((("RESTORE_108", 0xAA, 0xBB) in h.events) == (not key) and (tag is None or tag in h.events), f"15277 {key or 'ok'} ev")

    # 9. _nv052194rm: PMU+0xa70 reset (returns 0x1b when pmu+0x80 == 0, NOT 0x56).
    h.reset()
    h.q(PMU + 0xB00, FLCN)
    h.state["PMU_80"] = 0
    ok((h.call("_nv052194rm", GPU, PMU + 0xA00, 0) & 0xFFFFFFFF) == STATUS_ERR_GENERIC, "2194 0x1b not 0x56")
    ok(("log", 0xE21C054, 0x2E0000, 0) in h.events, "2194 0x1b log")
    for hold, skip_off, check_ev in (
        (1, 0, [("PMU_78", PMU + 0xA00, 0), ("FLCN_370", GPU, FLCN)]),
        (1, 0x3AF, [("PMU_78", PMU + 0xA00, 0)]),
        (0, 0, [("FLCN_IF_D0", GPU, PMU_IFACE), ("PMU_78", PMU + 0xA00, 1)]),
        (0, 0x3A7, []),
    ):
        h.reset()
        h.q(PMU + 0xB00, FLCN)
        if skip_off:
            h.b(FLCN + skip_off, 1)
        ok((h.call("_nv052194rm", GPU, PMU + 0xA00, hold) & 0xFFFFFFFF) == STATUS_OK, f"2194 h={hold} s={skip_off:#x}")
        ok(h.events == [("GPU_7C0", GPU, 1), ("PMU_80", 1)] + check_ev, f"2194 h={hold} s={skip_off:#x} ev={h.events}")

    # 10. _nv044310rm: quiesce/resume, invalid arg 0x1f, timeout 0x65, lock asymmetry.
    h.reset()
    ok((h.call("_nv044310rm", GPU, MEMSYS, 2) & 0xFFFFFFFF) == STATUS_INVALID_ARGUMENT and ("assert", 0x757) in h.events, "44310 bad edx -> 0x1f")
    for edx, poll_st, want_unlock in ((0, STATUS_OK, True), (1, STATUS_TIMEOUT, True), (0, -1, False)):
        h.reset()
        h.q(GPU + 0x22C8, LOCK_OBJ)
        h.d(ENTRY_OBJ + 0x7C, 0x90000)
        h.state.update({"MEM_B10": 1, "MEM_B28": 2 if edx == 0 and poll_st == 0 else 1})
        if poll_st == -1:
            h.state["memsys_find_status"] = 0x57
            want_ret = 0x57
        else:
            h.state["poll_status"] = poll_st
            want_ret = poll_st
        ok((h.call("_nv044310rm", GPU, MEMSYS, edx) & 0xFFFFFFFF) == want_ret, f"44310 edx={edx} ret={want_ret:#x}")
        ok((("lock", LOCK_OBJ, 0) in h.events) == want_unlock, f"44310 unlock={want_unlock}")
        if poll_st == STATUS_TIMEOUT:
            ok(("log", 0xEDEDD73, 0x77B1000, 0x9046C) in h.events, "44310 timeout log")

    # 11. _nv052000rm: 9a2 skip, detach clean/wait-fail/cmd-fail, 954 path, bDetach=0.
    h.reset()
    h.b(PMU + 0x9A2, 1)
    ok((h.call("_nv052000rm", GPU, PMU, 1) & 0xFFFFFFFF) == STATUS_OK and not h.events, "2000 9a2 skip")
    want_req = bytes([0, 0x0F, 1]) + bytes(17)
    h.reset()
    ok((h.call("_nv052000rm", GPU, PMU, 1) & 0xFFFFFFFF) == STATUS_OK and h.rb(PMU + 0xF70) == 1, "2000 detach clean")
    ok(("cmd", TRANS, 0, want_req) in h.events and ("PMU_AA0", PMU + 0xA00, 0) in h.events, "2000 cmd+irq")
    ok(not any(e[0] in ("wait", "PMU_58") for e in h.events), "2000 clean no wait/reset")
    h.reset()
    h.state.update({"detach_wait_byte": 1, "wait_status": STATUS_TIMEOUT})
    ok((h.call("_nv052000rm", GPU, PMU, 1) & 0xFFFFFFFF) == STATUS_TIMEOUT, "2000 wait fail ret")
    ok(("wait", TEXT + DETACH_PRED_OFFSET, 0x7B8) in h.events and ("PMU_58", PMU + 0xA00, 1) in h.events, "2000 wait pred+reset")
    ok(not any(e[0] == "PMU_AA0" for e in h.events), "2000 wait fail no irq")
    h.reset()
    h.state["cmd_status"] = 0x65
    ok((h.call("_nv052000rm", GPU, PMU, 1) & 0xFFFFFFFF) == 0x65 and ("PMU_58", PMU + 0xA00, 0) in h.events, "2000 cmd fail reset")
    h.reset()
    h.b(GPU + 0x954, 1)
    h.q(GPU + 0x22C0, 0x4444)
    ok((h.call("_nv052000rm", GPU, PMU, 1) & 0xFFFFFFFF) == STATUS_OK and ("_nv029196rm", GPU, 0x4444) in h.events, "2000 954")
    h.reset()
    h.b(PMU + 0x436, 1)
    h.b(GPU + 0x91E, 1)
    h.state["cmd_status"] = 0x65
    ok((h.call("_nv052000rm", GPU, PMU, 0) & 0xFFFFFFFF) == STATUS_OK, "2000 bDetach=0 436+91e ok")
    ok(("assert", 0x7E6) in h.events and ("PMU_A70", PMU + 0xA00, 0) in h.events and ("PMU_A70", PMU + 0xA00, 1) in h.events, "2000 bDetach=0 7e6+a70")
    h.reset()
    h.state["PMU_A70_0"] = 0x1B
    ok((h.call("_nv052000rm", GPU, PMU, 0) & 0xFFFFFFFF) == 0x1B and ("PMU_A70", PMU + 0xA00, 1) not in h.events, "2000 a70(0) err")

    # 12. _nv052517rm: Unload clears flags, stores bif+b9c, swallows errors, gates f00/d8c.
    for f00, d8c, b583, want_log, want_buf in (
        (1, 0, 1, 0x5E81000, True),
        (0, 1, 0, 0x5F61000, False),
    ):
        h.reset()
        for off in (0x3A7, 0x3AA, 0x3AF):
            h.b(FLCN + off, 1)
        h.b(FLCN + 0x583, b583)
        h.b(PMU + 0x5C7, 1)
        h.b(PMU + 0x42B, 1)
        h.b(PMU + 0xF00, f00)
        h.d(PMU + 0xD8C, d8c)
        h.q(PMU + 0xE88 + 0x70, 0x8888000)
        h.q(PMU + 0xE88 + 0x80, SURF_SUB)
        h.q(SURF_SUB + 0x58, DESC_OBJ)
        h.state.update({"cmd_status": 0x65, "PMU_A70_0": 0x1B, "PMU_410": SURF})
        h.q(SURF + 0x180, STUBS["SURF_180"])
        h.b(PMU + 0xDC8 + 8, 1)
        h.q(PMU + 0xDC8, BUF_OBJ)
        h.q(BUF_OBJ, BUF_VT)
        h.q(BUF_VT + 0x50, STUBS["BUF_50"])
        ok((h.call("_nv052517rm", GPU, PMU, 0x5A) & 0xFFFFFFFF) == STATUS_OK, f"2517 f00={f00} -> 0")
        ok(h.rb(FLCN + 0x3A7) == 0 and h.rb(FLCN + 0x3AA) == 0 and h.rb(FLCN + 0x3AF) == 0 and h.rd(BIF + 0xB9C) == 0x5A, "2517 flags")
        ok(any(e[0] == "log" and e[2] == want_log for e in h.events), f"2517 log {want_log:#x}")
        ok(h.rq(PMU + 0xEF8) == 0 and any(e[0] == ("_nv052565rm" if f00 else "_nv043772rm") for e in h.events), f"2517 f00={f00} path")
        ok((("BUF_50", GPU, BUF_OBJ) in h.events) == want_buf, f"2517 buf unmap={want_buf}")
    h.reset()
    h.b(PMU + 0x9A2, 1)
    h.b(FLCN + 0x3A7, 1)
    h.state["PMU_410"] = SURF
    h.q(SURF + 0x180, STUBS["SURF_180"])
    ok((h.call("_nv052517rm", GPU, PMU, 7) & 0xFFFFFFFF) == STATUS_OK and h.rb(FLCN + 0x3A7) == 0 and h.rd(BIF + 0xB9C) == 7, "2517 9a2")

    # 13. _nv052043rm: exact 0x56 (OBJMC==NULL) and 0x63 / 0x1f / 0x3d / 0x40 gates.
    for setup, want, tag, log_line in (
        (lambda: h.q(GPU + 0x1EA0, 0), STATUS_NOT_SUPPORTED, 0x9A, 0x9A0000),
        (lambda: None, STATUS_INVALID_ARGUMENT, None, 0x9E1000),
        (lambda: h.state.__setitem__("KS_60", 1), STATUS_STATE_IN_USE, None, 0xA80000),
        (lambda: h.state.__setitem__("PMU_A60", 0), STATUS_STATE_IN_USE, None, 0xB40000),
        (lambda: h.q(PMU + 0x17D0, 0), STATUS_INVALID_POINTER, 0xC4, 0xC40000),
        (lambda: h.q(PMU + 0x17D8, 0), STATUS_INVALID_POINTER, 0xC7, 0xC70000),
        (lambda: h.d(DESC_OBJ + 0xC, 1), STATUS_INVALID_STATE, 0xCB, 0xCB0000),
    ):
        h.reset()
        h.q(PMU + 0x17D0, DESC_OBJ)
        h.q(PMU + 0x17D8, ENTRY_OBJ)
        setup()
        s2 = 0x14 if want == STATUS_INVALID_ARGUMENT else 0
        got = h.call("_nv052043rm", GPU, PMU, DESC_OBJ, 0, 0, 0, stack=(0, 0, s2, 0, 0)) & 0xFFFFFFFF
        ok(got == want and any(e[0] == "log" and e[2] == log_line for e in h.events), f"2043 want={want:#x} got={got:#x}")
        if tag is not None:
            ok(("assert", tag) in h.events, f"2043 tag {tag:#x}")

    # 14. _nv051856rm: Destroy drains list, checks 56c/5c7/42b, tail-calls _nv052641rm.
    for buf_check in (1, 0):
        h.reset()
        h.q(DYN_OBJ + 0x1830, PMU)
        h.q(DYN_OBJ + 0x18D8, NODE1)
        h.q(DYN_OBJ + 0x18E0, 0x5555)
        h.q(NODE1, NODE_VT)
        h.q(NODE1 + 0x88, NODE2)
        h.q(NODE2, NODE_VT)
        h.q(NODE_VT + 0xA0, STUBS["NODE_A0"])
        h.q(GPU + 0x4118, 0x6666)
        h.q(PMU + 0xDA0, 0x7777)
        h.q(PMU + 0xF08, 0x8888)
        h.b(PMU + 0x56C, 1)
        h.b(PMU + 0x5C7, 1)
        h.b(PMU + 0x42B, 1)
        h.state.update({"_nv017905rm": 0x10, "buf_check": buf_check})
        h.call("_nv051856rm", GPU, DYN_OBJ)
        ok(h.rq(DYN_OBJ + 0x18D8) == 0 and h.rq(NODE1 + 0x88) == 0 and h.rq(DYN_OBJ + 0x18E0) == 0, "1856 drain")
        ok(("status_tag", 0x10, 0x1DC) in h.events and any(e[:2] == ("_nv052052rm", PMU + 0xF78) for e in h.events), "1856 17905+2052")
        ok(any(e[0] == "_nv052319rm" for e in h.events) == bool(buf_check), f"1856 2319={buf_check}")
        ok(("_nv052641rm", GPU, PMU + 0xDA8, SYS_OBJ) in h.events, "1856 tail 2641")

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
    print(f"PASS: {run_checks(OracleHarness(binary))} pmu_unload Unicorn binary oracle checks")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
