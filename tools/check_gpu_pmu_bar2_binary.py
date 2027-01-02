#!/usr/bin/env python3
"""Unicorn binary oracle for 14 stock 580.178.04 helpers in pmu_bar2.rs.

Executes original `nv-kernel.o_binary` machine code under Unicorn (read-only)
with lower-level RM/BAR2/DMA calls and indirect vtable slots stubbed, verifying
return values, exact fixture-memory writes, unified ordered call traces,
mutation-before-callback ordering, exact fault targets, callee-saved register
preservation, and secondary `rbp` frame restoration. Does not read, compile, or
execute any Rust source code, and touches no hardware.

Covered symbols (14 of 40 `_nv*rm` symbols in `src/nvidia/src/gpu/pmu_bar2.rs`):
  - _nv040786rm (0x5a75a0,  12 B): read KernelGmmu+0x498 (64 KiB big page size)
  - _nv018651rm (0x134f60,  14 B): CPU map shim -> _nv043739rm(obj, desc, 0, off)
  - _nv018652rm (0x134f70,  33 B): CPU unmap shim -> _nv043773rm, then *p_va = 0
  - _nv052321rm (0xa00ab0,  82 B): optional (*pp)->vt[0x48] call [no prior oracle]
  - _nv052612rm (0xa039b0,  93 B): surface unmap wrapper -> _nv052348rm
  - _nv052610rm (0xa03940,  97 B): surface map wrapper -> _nv052346rm
  - _nv052580rm (0xa09da0, 133 B): refcounted surface CPU unmap -> _nv018652rm
  - _nv052348rm (0x9f33a0, 168 B): PMU VA unmap + mode 2/3 vt[0x3e0] -> _nv052639rm
  - _nv052399rm (0x9f35e0, 174 B): root-update gate via (+0xb08)->vt[0x58] -> _nv052304rm
  - _nv052639rm (0xa19c50, 176 B): PMU dmaFreeMapping wrapper -> _nv026107rm
  - _nv052643rm (0xa189c0, 193 B): PMU VA space create -> _nv040786rm, _nv060601rm
  - _nv052341rm (0xa19b70, 211 B): PMU dmaAllocMapping wrapper -> BUS+0x358, _nv026096rm
  - _nv052575rm (0xa09e30, 250 B): refcounted surface CPU map -> _nv018651rm
  - _nv052625rm (0xa04f20, 357 B): PMU+0xe88 map/clear/transfer [no prior oracle]

Root-to-root calls execute live stock machine code (no re-stubbing):
  _nv052612rm -> _nv052348rm -> _nv052639rm, _nv052580rm -> _nv018652rm,
  _nv052575rm -> _nv018651rm, _nv052643rm -> _nv040786rm, _nv052625rm -> _nv052610rm.

Deferred (26 symbols; all 26 appear in existing `check_gpu_*_binary.py` files —
20 in executable harness/hook code, 6 in comments/prose/descriptions:
_nv013511rm, _nv052270rm, _nv052584rm, _nv052304rm, _nv052522rm, _nv052346rm):
  - _nv043721rm (  53 B), _nv044030rm ( 108 B), _nv040326rm ( 141 B),
    _nv052288rm ( 263 B), _nv013511rm ( 281 B), _nv052303rm ( 316 B),
    _nv052298rm ( 364 B), _nv044059rm ( 381 B), _nv052601rm ( 388 B),
    _nv039553rm ( 446 B), _nv052270rm ( 461 B), _nv051856rm ( 482 B),
    _nv052584rm ( 525 B), _nv060601rm ( 565 B), _nv052304rm ( 581 B),
    _nv043773rm ( 630 B), _nv052272rm ( 653 B), _nv052522rm ( 741 B),
    _nv052346rm ( 810 B), _nv040832rm ( 939 B), _nv052517rm (1205 B),
    _nv026107rm (1917 B), _nv051858rm (2121 B), _nv051860rm (2640 B),
    _nv013506rm (2973 B), _nv026096rm (9455 B).

Notable [A] stock behaviors verified directly against machine code:
  - _nv052321rm swallows non-zero status from (*pp_obj)->vt[0x48] after logging
    and always returns NV_OK (0); tests low 32 bits `eax` only (0x1_0000_0000 -> OK).
  - _nv052580rm ignores any return value from _nv018652rm/_nv043773rm and always
    returns NV_OK (0) after decrementing refcount to 0 and clearing `sub+0x8`.
  - _nv052610rm / _nv052612rm / _nv052639rm call _nv047869rm + _nv046745rm on
    null `surf` or `p_va`, then fall through instead of returning; for non-null
    `surf` with `surf+0x58 == 0`, _nv052610rm still tail-jumps to _nv052346rm
    with `rdx == 0`.
  - _nv052348rm tests `r8b == 1` (low byte only, not bool != 0) and overwrites
    `*p_va = 0` unconditionally after _nv052639rm returns — twice on success
    (once inside _nv052639rm on NV_OK, once at 0x9f33d1) and once even when
    _nv052639rm returned a non-zero error and left `*p_va` intact.
  - _nv052341rm discards any non-zero status from BUS+0x358 and always returns
    NV_ERR_INVALID_ARGUMENT (0x1f), leaving `*p_va` untouched; tests low 32 bits
    `eax` only; on BUS+0x358 == 0 it zeros `*p_va` before calling _nv026096rm.
  - _nv052643rm leaves `pmu_va_info+0x8` and `+0x10` populated on _nv060601rm
    failure (only zeroing `+0x0`), and skips `+0x10` when `gmmu == 0`.
  - _nv052625rm calls _nv037133rm(gpu, gpu+0x22e0, 1) twice when `obj+0x78 != 0`,
    and logs _nv047869rm without calling _nv046747rm when _nv052565rm fails.
  - _nv052399rm tests only low byte `al` from (+0xb08)->vt[0x58]; 0x100 proceeds.
  - _nv018652rm tests only low byte `r8b` (0x100 -> flag 1) and clears `*p_va`
    after _nv043773rm returns.

Every check runs identically under `python3`, `python3 -O`, and `python3 -OO`
(no bare `assert`).
"""
from __future__ import annotations

import argparse
import bisect
import struct
import sys
from pathlib import Path
from typing import Callable

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

from _binary_path import REFERENCE_580_SHA256, resolve_580_binary, verify_580_binary  # noqa: E402

TEXT, DATA, STACK, RBP_STACK, STOP, STUBS = (
    0x10000000, 0x30000000, 0x40000000, 0x48000000, 0x50000000, 0x70000000,
)
DATA_MAP_SIZE, STACK_MAP_SIZE, RBP_MAP_SIZE = 0x20000, 0x10000, 0x4000
RSP_INIT, RBP_INIT, INDIRECT_RAX = STACK + STACK_MAP_SIZE - 0x1000, RBP_STACK + RBP_MAP_SIZE - 0x1000, STUBS

# Strictly non-overlapping 0x800-stride fixture slots inside DATA (all field offsets < 0x800).
(
    GMMU, VMM, BUS, MEM_MGR, SUB_OBJ, SUB_VT, CB_OBJ, CB_VT, SURF, SUB_MAP,
    P_VA, VA_INFO, MEM_DESC, DMA_CTX, OBJ25, DESC25, PMU_F200, PMU_F18, OBJ25_80, OBJ25_70,
) = (DATA + 0x800 * i for i in range(20))
GPU, PMU, GPU_22E0 = DATA + 0x10000, DATA + 0x14000, DATA + 0x18000
STUB_NAMES = ("SUB_VT48", "PMU_3E0", "OBJ_VT58", "BUS_358")
STUB_ADDRS = {name: STUBS + 0x20 + 0x10 * i for i, name in enumerate(STUB_NAMES)}

EXPECTED_ROOTS: dict[str, tuple[int, int, str]] = {
    "_nv040786rm": (0x5A75A0, 12, "STT_FUNC"), "_nv018651rm": (0x134F60, 14, "STT_FUNC"),
    "_nv018652rm": (0x134F70, 33, "STT_FUNC"), "_nv052321rm": (0xA00AB0, 82, "STT_FUNC"),
    "_nv052612rm": (0xA039B0, 93, "STT_FUNC"), "_nv052610rm": (0xA03940, 97, "STT_FUNC"),
    "_nv052580rm": (0xA09DA0, 133, "STT_FUNC"), "_nv052348rm": (0x9F33A0, 168, "STT_FUNC"),
    "_nv052399rm": (0x9F35E0, 174, "STT_FUNC"), "_nv052639rm": (0xA19C50, 176, "STT_FUNC"),
    "_nv052643rm": (0xA189C0, 193, "STT_FUNC"), "_nv052341rm": (0xA19B70, 211, "STT_FUNC"),
    "_nv052575rm": (0xA09E30, 250, "STT_FUNC"), "_nv052625rm": (0xA04F20, 357, "STT_FUNC"),
}
EXPECTED_HOOKED: dict[str, tuple[int, int, str]] = {
    "_nv026096rm": (0x44DA20, 9455, "STT_FUNC"), "_nv026107rm": (0x44FF10, 1917, "STT_FUNC"),
    "_nv037133rm": (0x7835D0, 162, "STT_FUNC"), "_nv043739rm": (0x5C0CC0, 826, "STT_FUNC"),
    "_nv043773rm": (0x5C0A40, 630, "STT_FUNC"), "_nv046745rm": (0xB03420, 13, "STT_FUNC"),
    "_nv046747rm": (0xB03430, 13, "STT_FUNC"), "_nv047869rm": (0x0195B0, 70, "STT_FUNC"),
    "_nv052304rm": (0xA00670, 581, "STT_FUNC"), "_nv052346rm": (0x9F3060, 810, "STT_FUNC"),
    "_nv052565rm": (0xA097C0, 130, "STT_FUNC"), "_nv052621rm": (0xA03E70, 307, "STT_FUNC"),
    "_nv052705rm": (0xAF84A0, 43, "STT_FUNC"), "_nv060601rm": (0x059F10, 565, "STT_FUNC"),
}
EXPECTED_COLD: dict[str, tuple[int, int, str]] = {"_nv052348rm.cold": (0x9F338A, 10, "STT_FUNC")}
ROOTS, HOOKED_SYMS, COLD_SYMS = tuple(EXPECTED_ROOTS), tuple(EXPECTED_HOOKED), tuple(EXPECTED_COLD)
LOG_3ARG_SITES = frozenset({
    0x009C1000, 0x01D61000, 0x047B1000, 0x04801000, 0x018A1000,
    0x01931000, 0x019A1000, 0x04CD1000, 0x04D71000, 0x04F71000,
})
NO_MOCK_RET = frozenset({"_nv046745rm", "_nv046747rm", "_nv052705rm"})
# symbol -> (trace_label, reg_arity, stack_arity)
HOOK_SPECS: dict[str, tuple[str, int, int]] = {
    "_nv060601rm": ("nv060601", 6, 5), "_nv026096rm": ("nv026096", 6, 3), "_nv026107rm": ("nv026107", 6, 1),
    "_nv043739rm": ("nv043739", 4, 0), "_nv043773rm": ("nv043773", 3, 0), "_nv052346rm": ("nv052346", 6, 0),
    "_nv052304rm": ("nv052304", 4, 0), "_nv037133rm": ("nv037133", 3, 0), "_nv052705rm": ("nv052705", 3, 0),
    "_nv052621rm": ("nv052621", 4, 0), "_nv052565rm": ("nv052565", 5, 0), "_nv046745rm": ("assert45", 1, 0),
    "_nv046747rm": ("assert47", 2, 0), "SUB_VT48": ("sub_vt48", 2, 0), "PMU_3E0": ("pmu_3e0", 5, 0),
    "OBJ_VT58": ("obj_vt58", 4, 0), "BUS_358": ("bus_358", 5, 0),
}
STATUS_OK, STATUS_INVALID_ARG, STATUS_INVALID_STATE, STATUS_ERR = 0x00, 0x1F, 0x40, 0x56
VA_SAMPLE, VA_ALT = 0x1234_5678_9ABC_0000, 0x0000_0000_0420_8000
RET64_SENTINEL = 0x0123_4567_89AB_CDEF
POISON_REGS = (
    0xA111_0001_1111_0001,
    0xA222_0002_2222_0002,
    0xA333_0003_3333_0003,
    0xA444_0004_4444_0004,
    0xA555_0005_5555_0005,
)


class PmuBar2Oracle:
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import (
            UC_ARCH_X86, UC_ERR_READ_UNMAPPED, UC_HOOK_CODE, UC_HOOK_MEM_READ_UNMAPPED,
            UC_HOOK_MEM_WRITE, UC_MODE_64, Uc, UcError,
        )
        from unicorn.x86_const import (
            UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_R12, UC_X86_REG_R13, UC_X86_REG_R14,
            UC_X86_REG_R15, UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RBX, UC_X86_REG_RCX,
            UC_X86_REG_RDI, UC_X86_REG_RDX, UC_X86_REG_RIP, UC_X86_REG_RSI, UC_X86_REG_RSP,
        )

        self._rax, self._rbp, self._rsp, self._rip = UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RSP, UC_X86_REG_RIP
        self._saved_regs = (UC_X86_REG_RBX, UC_X86_REG_R12, UC_X86_REG_R13, UC_X86_REG_R14, UC_X86_REG_R15)
        self.arg_regs = (UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX, UC_X86_REG_RCX, UC_X86_REG_R8, UC_X86_REG_R9)
        self._uc_err_cls, self._err_read_unmapped = UcError, UC_ERR_READ_UNMAPPED
        self.checks, self.calls, self.writes, self.entry_args = 0, [], [], []
        self.entry_counts = {name: 0 for name in ROOTS}
        self.hook_counts = {name: 0 for name in HOOKED_SYMS + COLD_SYMS + STUB_NAMES}
        self.mocks: dict[str, list[object]] = {}
        self.callbacks: dict[str, Callable] = {}
        self._fired_callbacks: set[str] = set()
        self._fault_info: tuple[int, int, int] | None = None
        self._recording_writes = False

        all_expected = {**EXPECTED_ROOTS, **EXPECTED_HOOKED, **EXPECTED_COLD}
        if not (set(ROOTS).isdisjoint(HOOKED_SYMS) and set(ROOTS).isdisjoint(COLD_SYMS) and set(HOOKED_SYMS).isdisjoint(COLD_SYMS)):
            raise RuntimeError("ROOTS, HOOKED_SYMS, and COLD_SYMS must be pairwise disjoint")

        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            symtab, text_sec, rela_sec = (
                elf.get_section_by_name(".symtab"), elf.get_section_by_name(".text"), elf.get_section_by_name(".rela.text"),
            )
            if None in (symtab, text_sec, rela_sec):
                raise RuntimeError("missing required ELF section (.symtab/.text/.rela.text)")
            all_syms = list(symtab.iter_symbols())
            text, text_idx = bytearray(text_sec.data()), elf.get_section_index(".text")
            relas = sorted((r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"]) for r in rela_sec.iter_relocations())

        grouped: dict[str, list] = {}
        entries: dict[int, str] = {}
        for sym in all_syms:
            if sym.name:
                grouped.setdefault(sym.name, []).append(sym)
                if sym["st_shndx"] == text_idx and sym["st_size"]:
                    val = sym["st_value"]
                    if val in entries and entries[val] != sym.name:
                        raise RuntimeError(f"duplicate .text entry at {val:#x}: {entries[val]!r} vs {sym.name!r}")
                    entries[val] = sym.name

        self.by_name: dict[str, object] = {}
        for name, expected in all_expected.items():
            matches = grouped.get(name, [])
            if len(matches) != 1 or matches[0]["st_shndx"] != text_idx:
                raise RuntimeError(f"expected unique .text symbol {name}, found {len(matches)}")
            actual = (matches[0]["st_value"], matches[0]["st_size"], matches[0]["st_info"]["type"])
            if actual != expected:
                raise RuntimeError(f"{name} mismatch: got {actual}, expected {expected}")
            self.by_name[name] = matches[0]

        rela_offs = [r[0] for r in relas]
        patched = 0
        for name in ROOTS:
            start, size = self.by_name[name]["st_value"], self.by_name[name]["st_size"]
            for off, kind, sym_idx, addend in relas[bisect.bisect_left(rela_offs, start):bisect.bisect_left(rela_offs, start + size)]:
                if not (start <= off and off + 4 <= start + size) or kind not in (2, 4):
                    raise RuntimeError(f"invalid reloc in {name}: off={off:#x} kind={kind}")
                is_branch = off > start and (
                    text[off - 1] in (0xE8, 0xE9)
                    or (off - start >= 2 and text[off - 2] == 0x0F and 0x80 <= text[off - 1] <= 0x8F)
                )
                if not is_branch:
                    raise RuntimeError(f"unexpected non-branch reloc in {name}+0x{off - start:x}")
                target = all_syms[sym_idx]
                sh = target["st_shndx"]
                if target.name == "__x86_indirect_thunk_rax":
                    if sh != "SHN_UNDEF" or addend != -4:
                        raise RuntimeError(f"bad thunk reloc in {name}+0x{off - start:x}: sh={sh!r} add={addend:#x}")
                    addr = INDIRECT_RAX
                elif sh == text_idx:
                    if target.name and addend != -4:
                        raise RuntimeError(f"unexpected addend {addend:#x} for {target.name!r} in {name}+0x{off - start:x}")
                    callee = entries.get(target["st_value"] + addend + 4)
                    if callee is None or callee not in all_expected:
                        raise RuntimeError(f"unexpected callee {callee!r} from {name}+0x{off - start:x}")
                    addr = TEXT + target["st_value"]
                else:
                    raise RuntimeError(f"unsupported reloc section {sh!r} ({target.name!r}) in {name}+0x{off - start:x}")
                value = addr + addend - (TEXT + off)
                if not (-(1 << 31) <= value < (1 << 31)):
                    raise RuntimeError(f"reloc overflow ({value:#x}) in {name}+0x{off - start:x}")
                struct.pack_into("<i", text, off, value)
                patched += 1
        if patched != 51:
            raise RuntimeError(f"expected 51 patched relocations across {len(ROOTS)} roots, got {patched}")

        self.uc = Uc(UC_ARCH_X86, UC_MODE_64)
        for base, size in (
            (TEXT, (len(text) + 4095) & ~4095), (DATA, DATA_MAP_SIZE),
            (STACK, STACK_MAP_SIZE), (RBP_STACK, RBP_MAP_SIZE), (STOP, 0x1000), (STUBS, 0x1000),
        ):
            self.uc.mem_map(base, size)
        self.uc.mem_write(TEXT, bytes(text))
        self.uc.hook_add(UC_HOOK_CODE, lambda e, _a, _s, _u: e.reg_write(self._rip, e.reg_read(self._rax)), begin=INDIRECT_RAX, end=INDIRECT_RAX)
        self.uc.hook_add(UC_HOOK_MEM_WRITE, self._on_write, begin=DATA, end=DATA + DATA_MAP_SIZE - 1)
        self.uc.hook_add(UC_HOOK_MEM_READ_UNMAPPED, self._on_unmapped_read)
        for name in ROOTS:
            entry = TEXT + self.by_name[name]["st_value"]
            self.uc.hook_add(UC_HOOK_CODE, lambda e, _a, _s, _u, n=name: self._on_root_entry(n, e), begin=entry, end=entry)
        for name in HOOKED_SYMS:
            entry = TEXT + self.by_name[name]["st_value"]
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=entry, end=entry)
        for name in COLD_SYMS:
            entry = TEXT + self.by_name[name]["st_value"]
            self.uc.hook_add(UC_HOOK_CODE, self._make_cold_hook(name), begin=entry, end=entry)
        for name, addr in STUB_ADDRS.items():
            self.uc.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=addr, end=addr)

    def _on_root_entry(self, name: str, emu) -> None:
        self.entry_counts[name] += 1
        if self._recording_writes:
            self.entry_args.append((name, tuple(emu.reg_read(reg) for reg in self.arg_regs)))

    def _on_write(self, _emu, _access: int, address: int, size: int, value: int, _user) -> None:
        if self._recording_writes:
            self.writes.append((address, size, value & ((1 << (8 * size)) - 1)))

    def _on_unmapped_read(self, emu, _access: int, address: int, size: int, _value: int, _user) -> bool:
        self._fault_info = (emu.reg_read(self._rip), address, size)
        return False

    def _make_cold_hook(self, name: str) -> Callable:
        def handler(emu, _a, _s, _u) -> None:
            self.hook_counts[name] += 1
            self.calls.append(("cold", name, emu.reg_read(self._rbp)))
            emu.reg_write(self._rip, STOP)
            emu.emu_stop()
        return handler

    def _pop_mock(self, name: str) -> int:
        queue = self.mocks.get(name)
        if not queue:
            raise RuntimeError(f"unexpected or exhausted mock call: {name}")
        return int(queue.pop(0))

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        ret = struct.unpack("<Q", emu.mem_read(rsp, 8))[0]
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, ret)

    def _dispatch_hook(self, name: str, emu, args: list[int], rsp: int) -> int:
        self.hook_counts[name] += 1
        if name == "_nv047869rm":
            tag, site = args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF
            self.calls.append(("log", tag, site, args[2] & 0xFFFFFFFF) if site in LOG_3ARG_SITES else ("log", tag, site))
            return 0
        label, reg_arity, stack_arity = HOOK_SPECS[name]
        sargs = struct.unpack(f"<{stack_arity}Q", emu.mem_read(rsp + 8, 8 * stack_arity)) if stack_arity else ()
        self.calls.append((label, *args[:reg_arity], *sargs))
        if (cb := self.callbacks.get(name)) is not None:
            self._fired_callbacks.add(name)
            cb(emu, args)
        return 0 if name in NO_MOCK_RET else self._pop_mock(name)

    def _make_hook(self, name: str) -> Callable:
        def handler(emu, _a, _s, _u) -> None:
            args = [emu.reg_read(reg) for reg in self.arg_regs]
            self._leave(emu, self._dispatch_hook(name, emu, args, emu.reg_read(self._rsp)))
        return handler

    def check(self, cond: bool, msg: str) -> None:
        if not cond:
            raise AssertionError(msg)
        self.checks += 1

    def wb(self, addr: int, val: int) -> None: self.uc.mem_write(addr, bytes([val & 0xFF]))
    def wd(self, addr: int, val: int) -> None: self.uc.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))
    def wq(self, addr: int, val: int) -> None: self.uc.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))
    def rd(self, addr: int) -> int: return struct.unpack("<I", self.uc.mem_read(addr, 4))[0]
    def rq(self, addr: int) -> int: return struct.unpack("<Q", self.uc.mem_read(addr, 8))[0]

    def reset(self, *, mocks: dict[str, list[object]] | None = None, callbacks: dict[str, Callable] | None = None) -> None:
        self._recording_writes = False
        self._fault_info = None
        for base, size in ((DATA, DATA_MAP_SIZE), (STACK, STACK_MAP_SIZE), (RBP_STACK, RBP_MAP_SIZE)):
            self.uc.mem_write(base, b"\x00" * size)
        self.calls.clear()
        self.writes.clear()
        self.entry_args.clear()
        self.mocks = {k: list(v) for k, v in (mocks or {}).items()}
        self.callbacks = dict(callbacks or {})
        self._fired_callbacks.clear()
        for addr, val in (
            (GPU + 0x1ED0, BUS), (GPU + 0x1F78, MEM_MGR), (GPU + 0x1FB0, VMM), (GPU + 0x22E0, GPU_22E0),
            (BUS + 0x358, STUB_ADDRS["BUS_358"]), (PMU + 0x200, PMU_F200), (PMU_F200 + 0x18, PMU_F18),
            (PMU + 0x3E0, STUB_ADDRS["PMU_3E0"]), (PMU + 0xB08, CB_OBJ), (CB_OBJ, CB_VT),
            (CB_VT + 0x58, STUB_ADDRS["OBJ_VT58"]), (PMU + 0xDA8, VA_INFO),
            (SUB_OBJ, SUB_VT), (SUB_VT + 0x48, STUB_ADDRS["SUB_VT48"]),
        ):
            self.wq(addr, val)

    def _enter(self, name: str, args: tuple[int, ...], stack_args: tuple[int, ...] = ()) -> tuple[int, int]:
        if len(args) > 6:
            raise ValueError(f"too many register args for {name}: {len(args)}")
        rsp = RSP_INIT - 8 * len(stack_args)
        for i, val in enumerate(stack_args):
            self.wq(rsp + 8 * (i + 1), val)
        self.wq(rsp, STOP)
        self.uc.reg_write(self._rsp, rsp)
        self.uc.reg_write(self._rbp, RBP_INIT)
        for reg, val in zip(self._saved_regs, POISON_REGS):
            self.uc.reg_write(reg, val)
        for reg, val in zip(self.arg_regs, list(args) + [0] * (6 - len(args))):
            self.uc.reg_write(reg, val & 0xFFFFFFFFFFFFFFFF)
        self.uc.reg_write(self._rax, 0xDEAD_BEEF_CAFE_BABE)
        return TEXT + self.by_name[name]["st_value"], rsp

    def _run(
        self, name: str, args: tuple[int, ...], stack_args: tuple[int, ...] = (), *, allow_fault: bool = False,
    ) -> tuple[int, int | None]:
        entry, rsp = self._enter(name, args, stack_args)
        self._recording_writes = True
        errno: int | None = None
        try:
            self.uc.emu_start(entry, STOP, count=20000)
        except self._uc_err_cls as exc:
            if not allow_fault:
                raise
            errno = exc.errno
        finally:
            self._recording_writes = False
        self.check(not any(self.mocks.values()), f"{name}: unconsumed mocks {self.mocks}")
        self.check(self._fired_callbacks == set(self.callbacks), f"{name}: unfired callbacks {set(self.callbacks) - self._fired_callbacks}")
        return rsp, errno

    def call(self, name: str, *args: int, stack_args: tuple[int, ...] = (), allow_cold: bool = False) -> int:
        rsp, _ = self._run(name, args, stack_args)
        if allow_cold and self.calls and self.calls[-1][0] == "cold":
            return -1
        self.check(self.uc.reg_read(self._rip) == STOP, f"{name}: did not reach STOP")
        self.check(self.uc.reg_read(self._rsp) == rsp + 8, f"{name}: RSP imbalance")
        self.check(self.uc.reg_read(self._rbp) == RBP_INIT, f"{name}: RBP imbalance")
        for reg, val in zip(self._saved_regs, POISON_REGS):
            self.check(self.uc.reg_read(reg) == val, f"{name}: callee-saved register clobbered")
        return self.uc.reg_read(self._rax)

    def call_expect_fault(
        self, name: str, *args: int, expected_calls: list[tuple],
        fault_rip: int, fault_addr: int, fault_size: int, rsp_delta: int, rbp_delta: int = 0,
    ) -> None:
        rsp, errno = self._run(name, args, allow_fault=True)
        self.check(errno == self._err_read_unmapped, f"{name}: expected UC_ERR_READ_UNMAPPED, got {errno}")
        self.check(self._fault_info == (fault_rip, fault_addr, fault_size), f"{name}: fault {self._fault_info} != {(fault_rip, fault_addr, fault_size)}")
        self.check(self.uc.reg_read(self._rsp) == rsp + rsp_delta, f"{name}: fault RSP mismatch")
        self.check(self.uc.reg_read(self._rbp) == RBP_INIT + rbp_delta, f"{name}: fault RBP mismatch")
        self.check(self.calls == expected_calls and self.writes == [], f"{name}: fault trace {self.calls} writes {self.writes}")

    def expect(
        self, label: str, fn: str, args: tuple[int, ...], ret: int, calls: list[tuple],
        writes: list[tuple[int, int, int]] | None = None, *, ret_mask: int = 0xFFFFFFFF, allow_cold: bool = False,
    ) -> None:
        got = self.call(fn, *args, allow_cold=allow_cold)
        masked = got if allow_cold and got == -1 else (got & ret_mask)
        self.check(masked == ret, f"{label}: ret {masked:#x} != {ret:#x}")
        self.check(self.calls == calls, f"{label}: calls {self.calls} != {calls}")
        self.check(self.writes == (writes or []), f"{label}: writes {self.writes} != {writes or []}")

    def run_all(self) -> int:
        self._test_leaf_and_shims()
        self._test_nv052321rm()
        self._test_nv052610_and_nv052612()
        self._test_nv052575_and_nv052580()
        self._test_nv052348_and_nv052639()
        self._test_nv052399rm()
        self._test_nv052643rm()
        self._test_nv052341rm()
        self._test_nv052625rm()
        missing = [n for n, c in {**self.entry_counts, **self.hook_counts}.items() if c == 0]
        self.check(not missing, f"unexecuted roots/hooks/cold/stubs: {missing}")
        return self.checks

    def _test_leaf_and_shims(self) -> None:
        self.reset(); self.wq(GMMU + 0x498, 0x0000_0001_0001_0000)
        self.expect("40786", "_nv040786rm", (GMMU,), 0x0000_0001_0001_0000, [], ret_mask=(1 << 64) - 1)

        self.reset(mocks={"_nv043739rm": [VA_SAMPLE]})
        self.expect("18651", "_nv018651rm", (GPU, 0x9999, MEM_DESC, 0x2000), VA_SAMPLE, [("nv043739", GPU, MEM_DESC, 0, 0x2000)], ret_mask=(1 << 64) - 1)

        for tag, r8_val, exp_flag in (("zero", 0, 1), ("one", 1, 0), ("hi_byte", 0x100, 1)):
            seen: list[int] = []
            self.reset(mocks={"_nv043773rm": [RET64_SENTINEL]}, callbacks={"_nv043773rm": lambda _e, _a, s=seen: s.append(self.rq(P_VA))})
            self.wq(P_VA, VA_SAMPLE)
            self.expect(f"18652_{tag}", "_nv018652rm", (GPU, 0x8888, MEM_DESC, P_VA, r8_val), RET64_SENTINEL, [("nv043773", GPU, MEM_DESC, exp_flag)], [(P_VA, 8, 0)], ret_mask=(1 << 64) - 1)
            self.check(seen == [VA_SAMPLE], f"18652_{tag}: *p_va modified before call: {seen}")

    def _test_nv052321rm(self) -> None:
        self.reset()
        self.expect("52321_null", "_nv052321rm", (GPU, P_VA), STATUS_OK, [])
        for tag, vt_ret, tail in (
            ("ok", STATUS_OK, []),
            ("hibyte_ok", 0x1_0000_0000, []),  # tests eax only
            ("err_swallowed", STATUS_ERR, [("log", 0x0E442054, 0x009C1000, STATUS_ERR), ("assert47", STATUS_ERR, 0x9C)]),
        ):
            self.reset(mocks={"SUB_VT48": [vt_ret]}); self.wq(P_VA, SUB_OBJ)
            self.expect(f"52321_{tag}", "_nv052321rm", (GPU, P_VA), STATUS_OK, [("sub_vt48", GPU, SUB_OBJ), *tail])

    def _test_nv052610_and_nv052612(self) -> None:
        self.reset(mocks={"_nv052346rm": [STATUS_OK]})
        self.wq(SURF + 0x48, PMU); self.wq(SURF + 0x58, MEM_DESC); self.wd(SURF + 0x7C, 0x10); self.wd(SURF + 0x80, 0xDEADBEEF)
        self.expect("52610_ok", "_nv052610rm", (GPU, SURF), STATUS_OK, [("nv052346", GPU, PMU, MEM_DESC, SURF + 0x70, SURF + 0x78, 0x10)])
        self.reset(mocks={"_nv052346rm": [STATUS_ERR]}); self.wq(SURF + 0x48, PMU)
        self.expect("52610_null_desc", "_nv052610rm", (GPU, SURF), STATUS_ERR, [("log", 0x0E706A8A, 0x01590000), ("assert45", 0x159), ("nv052346", GPU, PMU, 0, SURF + 0x70, SURF + 0x78, 0)])
        self.reset()
        self.call_expect_fault("_nv052610rm", GPU, 0, expected_calls=[("log", 0x0E706A8A, 0x01590000), ("assert45", 0x159)], fault_rip=TEXT + 0xA0399B, fault_addr=0x58, fault_size=8, rsp_delta=-0x18)

        # Live _nv052612rm -> _nv052348rm -> _nv052639rm -> _nv026107rm; SURF+0x79=0xff + full r8==1 check verifies `movzbl 0x78(%rbx), %r8d` at 0xa039d5.
        self.reset(mocks={"_nv026107rm": [STATUS_OK]})
        self.wq(SURF + 0x48, PMU); self.wq(SURF + 0x58, MEM_DESC); self.wq(SURF + 0x70, VA_ALT); self.wb(SURF + 0x78, 1); self.wb(SURF + 0x79, 0xFF)
        self.expect("52612_ok", "_nv052612rm", (GPU, SURF), STATUS_OK, [("nv026107", GPU, VMM, VA_INFO, VA_ALT, MEM_DESC, 0, 0)], [(SURF + 0x70, 8, 0), (SURF + 0x70, 8, 0)])
        r8_at_52348 = [args[4] for fn, args in self.entry_args if fn == "_nv052348rm"]
        self.check(r8_at_52348 == [1], f"52612_ok: expected full r8 == 1 at _nv052348rm entry, got {r8_at_52348}")
        self.reset()
        self.call_expect_fault("_nv052612rm", GPU, 0, expected_calls=[("log", 0x0E706A8A, 0x01730000), ("assert45", 0x173)], fault_rip=TEXT + 0xA039C6, fault_addr=0x58, fault_size=8, rsp_delta=-0x18)

    def _test_nv052575_and_nv052580(self) -> None:
        for label, args in (("null_sub", (GPU, 0, P_VA)), ("null_out", (GPU, SUB_MAP, 0)), ("null_desc", (GPU, SUB_MAP, P_VA))):
            self.reset(); self.wq(SUB_MAP, MEM_DESC if label == "null_out" else 0)
            self.expect(f"52575_{label}", "_nv052575rm", args, STATUS_INVALID_ARG, [("log", 0x0EC53FAD, 0x018A1000, STATUS_INVALID_ARG), ("assert47", STATUS_INVALID_ARG, 0x18A)])
        self.reset(); self.wq(SUB_MAP, MEM_DESC); self.wq(SUB_MAP + 0x8, VA_SAMPLE); self.wd(SUB_MAP + 0x20, 2)
        self.expect("52575_cached", "_nv052575rm", (GPU, SUB_MAP, P_VA), STATUS_OK, [], [(SUB_MAP + 0x20, 4, 3), (P_VA, 8, VA_SAMPLE)])
        self.reset(); self.wq(SUB_MAP, MEM_DESC); self.wd(SUB_MAP + 0x20, 1)
        self.expect("52575_bad_state", "_nv052575rm", (GPU, SUB_MAP, P_VA), STATUS_INVALID_STATE, [("log", 0x0EC53FAD, 0x01931000, STATUS_INVALID_STATE), ("assert47", STATUS_INVALID_STATE, 0x193)])
        self.reset(mocks={"_nv043739rm": [0]}); self.wq(SUB_MAP, MEM_DESC)
        self.expect("52575_map_fail", "_nv052575rm", (GPU, SUB_MAP, P_VA), STATUS_INVALID_STATE, [("nv043739", GPU, MEM_DESC, 0, 0), ("log", 0x0EC53FAD, 0x019A1000, STATUS_INVALID_STATE), ("assert47", STATUS_INVALID_STATE, 0x19A)], [(SUB_MAP + 0x8, 8, 0)])
        self.reset(mocks={"_nv043739rm": [VA_SAMPLE]}); self.wq(SUB_MAP, MEM_DESC)
        self.expect("52575_fresh_ok", "_nv052575rm", (GPU, SUB_MAP, P_VA), STATUS_OK, [("nv043739", GPU, MEM_DESC, 0, 0)], [(SUB_MAP + 0x8, 8, VA_SAMPLE), (SUB_MAP + 0x20, 4, 1), (P_VA, 8, VA_SAMPLE)])

        for label, sub, desc, refs in (("null_sub", 0, 0, 0), ("null_desc", SUB_MAP, 0, 1), ("zero_ref", SUB_MAP, MEM_DESC, 0)):
            self.reset(); self.wq(SUB_MAP, desc); self.wd(SUB_MAP + 0x20, refs)
            self.expect(f"52580_{label}", "_nv052580rm", (GPU, sub), STATUS_INVALID_ARG, [("log", 0x0EC53FAD, 0x01D61000, STATUS_INVALID_ARG), ("assert47", STATUS_INVALID_ARG, 0x1D6)])
        self.reset(); self.wq(SUB_MAP, MEM_DESC); self.wq(SUB_MAP + 0x8, VA_SAMPLE); self.wd(SUB_MAP + 0x20, 2)
        self.expect("52580_dec_keep", "_nv052580rm", (GPU, SUB_MAP), STATUS_OK, [], [(SUB_MAP + 0x20, 4, 1)])
        # Non-zero _nv043773rm return is swallowed by _nv052580rm; refcount hits 0 BEFORE call, va cleared AFTER.
        for tag, ret in (("ok", 0), ("err_swallowed", STATUS_ERR)):
            snap: list[tuple[int, int]] = []
            self.reset(mocks={"_nv043773rm": [ret]}, callbacks={"_nv043773rm": lambda _e, _a, s=snap: s.append((self.rd(SUB_MAP + 0x20), self.rq(SUB_MAP + 0x8)))})
            self.wq(SUB_MAP, MEM_DESC); self.wq(SUB_MAP + 0x8, VA_SAMPLE); self.wd(SUB_MAP + 0x20, 1)
            self.expect(f"52580_dec_unmap_{tag}", "_nv052580rm", (GPU, SUB_MAP), STATUS_OK, [("nv043773", GPU, MEM_DESC, 1)], [(SUB_MAP + 0x20, 4, 0), (SUB_MAP + 0x8, 8, 0)])
            self.check(snap == [(0, VA_SAMPLE)], f"52580_dec_unmap_{tag} snapshot: {snap}")

    def _test_nv052348_and_nv052639(self) -> None:
        self.reset()
        self.expect("52348_cold", "_nv052348rm", (GPU, 0, MEM_DESC, P_VA, 1), -1, [("cold", "_nv052348rm.cold", RBP_INIT - 0x20)], allow_cold=True)
        for label, p_va in (("null_pva", 0), ("zero_va", P_VA)):
            self.reset(); self.expect(f"52348_{label}", "_nv052348rm", (GPU, PMU, MEM_DESC, p_va, 1), STATUS_OK, [])
        # Exact `cmp $0x1, %r8b` at 0x9f33cb: 0/2/0x100 skip free; 0x101 still enters free path.
        for flag in (0, 2, 0x100):
            self.reset(); self.wq(P_VA, VA_ALT)
            self.expect(f"52348_flag_{flag:x}", "_nv052348rm", (GPU, PMU, MEM_DESC, P_VA, flag), STATUS_OK, [], [(P_VA, 8, 0)])
        self.reset(mocks={"_nv026107rm": [STATUS_OK]}); self.wq(P_VA, VA_ALT)
        self.expect("52348_flag_101", "_nv052348rm", (GPU, PMU, MEM_DESC, P_VA, 0x101), STATUS_OK, [("nv026107", GPU, VMM, VA_INFO, VA_ALT, MEM_DESC, 0, 0)], [(P_VA, 8, 0), (P_VA, 8, 0)])
        for mode in (1, 4):  # boundary modes outside [2, 3] skip PMU_3E0
            self.reset(mocks={"_nv026107rm": [STATUS_OK]}); self.wd(PMU_F18 + 0x650, mode); self.wq(P_VA, VA_ALT)
            self.expect(f"52348_mode{mode}_skip", "_nv052348rm", (GPU, PMU, MEM_DESC, P_VA, 1), STATUS_OK, [("nv026107", GPU, VMM, VA_INFO, VA_ALT, MEM_DESC, 0, 0)], [(P_VA, 8, 0), (P_VA, 8, 0)])
        for mode in (2, 3):
            seen: list[int] = []
            def cb_3e0(_e, args, s=seen) -> None:
                self.check(self.rq(args[4]) == 0, "pmu_3e0 out not zero-initialized")
                self.wq(args[4], 0x2000); s.append(self.rq(P_VA))
            self.reset(mocks={"PMU_3E0": [STATUS_OK], "_nv026107rm": [STATUS_OK]}, callbacks={"PMU_3E0": cb_3e0, "_nv026107rm": lambda _e, _a, s=seen: s.append(self.rq(P_VA))})
            self.wq(RBP_INIT - 8, 0xDEAD_BEEF_CAFE_BABE)
            self.wd(PMU_F18 + 0x650, mode); self.wq(P_VA, VA_ALT)
            self.expect(f"52348_mode{mode}_ok", "_nv052348rm", (GPU, PMU, MEM_DESC, P_VA, 1), STATUS_OK, [("pmu_3e0", GPU, PMU, 6, 0, RBP_INIT - 8), ("nv026107", GPU, VMM, VA_INFO, VA_ALT - 0x2000, MEM_DESC, 0, 0)], [(P_VA, 8, VA_ALT - 0x2000), (P_VA, 8, 0), (P_VA, 8, 0)])
            self.check(seen == [VA_ALT, VA_ALT - 0x2000], f"52348_mode{mode}_ok seen: {seen}")
            self.reset(mocks={"PMU_3E0": [STATUS_ERR]}, callbacks={"PMU_3E0": lambda _e, args: self.check(self.rq(args[4]) == 0, "pmu_3e0 out not zeroed on fail")})
            self.wq(RBP_INIT - 8, 0xDEAD_BEEF_CAFE_BABE)
            self.wd(PMU_F18 + 0x650, mode); self.wq(P_VA, VA_ALT)
            self.expect(f"52348_mode{mode}_fail", "_nv052348rm", (GPU, PMU, MEM_DESC, P_VA, 1), STATUS_ERR, [("pmu_3e0", GPU, PMU, 6, 0, RBP_INIT - 8)])
        # [A] _nv052348rm zeros *p_va even on _nv052639rm error; direct _nv052639rm leaves *p_va intact.
        self.reset(mocks={"_nv026107rm": [STATUS_ERR]}); self.wq(P_VA, VA_ALT)
        self.expect("52348_free_err_clears", "_nv052348rm", (GPU, PMU, MEM_DESC, P_VA, 1), STATUS_ERR, [("nv026107", GPU, VMM, VA_INFO, VA_ALT, MEM_DESC, 0, 0)], [(P_VA, 8, 0)])
        self.reset(mocks={"_nv026107rm": [STATUS_ERR]}); self.wq(P_VA, VA_ALT)
        self.expect("52639_err_keeps_va", "_nv052639rm", (GPU, PMU, MEM_DESC, P_VA), STATUS_ERR, [("nv026107", GPU, VMM, VA_INFO, VA_ALT, MEM_DESC, 0, 0)])
        seen_va: list[int] = []
        self.reset(mocks={"_nv026107rm": [STATUS_OK]}, callbacks={"_nv026107rm": lambda _e, _a, s=seen_va: s.append(self.rq(P_VA))}); self.wq(P_VA, VA_ALT)
        self.expect("52639_ok", "_nv052639rm", (GPU, PMU, MEM_DESC, P_VA), STATUS_OK, [("nv026107", GPU, VMM, VA_INFO, VA_ALT, MEM_DESC, 0, 0)], [(P_VA, 8, 0)])
        self.check(seen_va == [VA_ALT], f"52639_ok: *p_va cleared before _nv026107rm: {seen_va}")
        self.reset(); self.wq(PMU + 0xDA8, 0); self.wq(P_VA, VA_ALT)
        self.expect("52639_null_vaspace", "_nv052639rm", (GPU, PMU, MEM_DESC, P_VA), STATUS_OK, [("log", 0x0E17B3BE, 0x05050000)])
        self.reset(); self.wq(PMU + 0xDA8, 0)
        self.expect("52639_null_pva_no_va", "_nv052639rm", (GPU, PMU, MEM_DESC, 0), STATUS_OK, [("log", 0x0E17B3BE, 0x04F80000), ("assert45", 0x4F8), ("log", 0x0E17B3BE, 0x05050000)])
        self.reset()
        self.call_expect_fault("_nv052639rm", GPU, PMU, MEM_DESC, 0, expected_calls=[("log", 0x0E17B3BE, 0x04F80000), ("assert45", 0x4F8)], fault_rip=TEXT + 0xA19C82, fault_addr=0x0, fault_size=8, rsp_delta=-0x20, rbp_delta=-0x10)

    def _test_nv052399rm(self) -> None:
        self.reset(mocks={"OBJ_VT58": [1]})
        self.expect("52399_busy", "_nv052399rm", (GPU, PMU, 0xAA, 0xBB), STATUS_INVALID_STATE, [("obj_vt58", CB_OBJ, PMU, 0xAA, 0xBB), ("log", 0x0E2F348C, 0x047B1000, STATUS_INVALID_STATE), ("assert47", STATUS_INVALID_STATE, 0x47B)])
        self.reset(mocks={"OBJ_VT58": [0x100], "_nv052304rm": [STATUS_OK]})  # tests low byte `al` only
        self.expect("52399_ok_hibyte", "_nv052399rm", (GPU, PMU, 0xAA, 0xBB), STATUS_OK, [("obj_vt58", CB_OBJ, PMU, 0xAA, 0xBB), ("nv052304", GPU, PMU + 0xC20, 0xAA, 0xBB)])
        self.reset(mocks={"OBJ_VT58": [0], "_nv052304rm": [STATUS_ERR]})
        self.expect("52399_callee_err", "_nv052399rm", (GPU, PMU, 0xAA, 0xBB), STATUS_ERR, [("obj_vt58", CB_OBJ, PMU, 0xAA, 0xBB), ("nv052304", GPU, PMU + 0xC20, 0xAA, 0xBB), ("log", 0x0E2F348C, 0x04801000, STATUS_ERR), ("assert47", STATUS_ERR, 0x480)])

    def _test_nv052643rm(self) -> None:
        self.reset(); self.wq(VA_INFO, 0xCAFE); self.wd(VA_INFO + 0x10, 0xBEEF)
        self.expect("52643_null_gmmu", "_nv052643rm", (GPU, VA_INFO, VMM, 0), STATUS_OK, [], [(VA_INFO + 0x8, 8, 0x4000000), (VA_INFO, 8, 0)])
        for label, shift, page_attr, ret, tail, exp_writes in (
            ("ok", 0x24, 0x10, STATUS_OK, [], [(VA_INFO + 0x8, 8, 0x4000000), (VA_INFO + 0x10, 4, 0x20000000)]),
            ("err", 0, 1, STATUS_ERR, [("log", 0x0E17B3BE, 0x00930000)], [(VA_INFO + 0x8, 8, 0x4000000), (VA_INFO + 0x10, 4, 0x20000000), (VA_INFO, 8, 0)]),
        ):
            snap: list[tuple[int, int]] = []
            self.reset(mocks={"_nv060601rm": [ret]}, callbacks={"_nv060601rm": lambda _e, _a, s=snap: s.append((self.rq(VA_INFO + 0x8), self.rd(VA_INFO + 0x10)))})
            self.wq(GMMU + 0x498, 0x10000); self.wd(GPU + 0xC9C, shift)
            self.expect(f"52643_{label}", "_nv052643rm", (GPU, VA_INFO, VMM, GMMU), ret, [("nv060601", VMM, 0x90F1, 0, page_attr, 0x4000000, 0x23FFFFFF, 0, 0, 0, 0x4000810, VA_INFO), *tail], exp_writes)
            self.check(snap == [(0x4000000, 0x20000000)], f"52643_{label}: VA_INFO not written before _nv060601rm: {snap}")

    def _test_nv052341rm(self) -> None:
        self.reset(mocks={"BUS_358": [STATUS_ERR]}); self.wq(VA_INFO + 0x50, 0x5555); self.wq(P_VA, VA_ALT)
        self.expect("52341_bus_err", "_nv052341rm", (GPU, PMU, MEM_DESC, P_VA), STATUS_INVALID_ARG, [("bus_358", GPU, BUS, MEM_DESC, 0x5555, 1)])
        for label, bus_ret, word7c, exp_flags, alloc_ret, tail in (
            ("contig_ok", STATUS_OK, 0, 0x10, STATUS_OK, []),
            ("hibyte_ok", 0x1_0000_0000, 0, 0x10, STATUS_OK, []),
            ("noncontig_err", STATUS_OK, 1, 0, STATUS_ERR, [("log", 0x0E17B3BE, 0x04E50000)]),
        ):
            seen: list[int] = []
            self.reset(mocks={"BUS_358": [bus_ret], "_nv026096rm": [alloc_ret]}, callbacks={"_nv026096rm": lambda _e, _a, s=seen: s.append(self.rq(P_VA))})
            self.wq(VA_INFO + 0x50, 0x7777); self.wd(MEM_DESC + 0x7C, word7c); self.wq(P_VA, VA_ALT)
            self.expect(f"52341_{label}", "_nv052341rm", (GPU, PMU, MEM_DESC, P_VA), alloc_ret, [("bus_358", GPU, BUS, MEM_DESC, 0x7777, 1), ("nv026096", GPU, VMM, VA_INFO, MEM_DESC, P_VA, exp_flags, 0, 0, 0xFFFFFFFFFFFFFFFF), *tail], [(P_VA, 8, 0)])
            self.check(seen == [0], f"52341_{label}: *p_va not cleared before _nv026096rm: {seen}")

    def _test_nv052625rm(self) -> None:
        self.reset(mocks={"_nv052621rm": [STATUS_ERR]})
        self.expect("52625_create_fail", "_nv052625rm", (GPU, OBJ25, DMA_CTX, 1), STATUS_ERR, [("nv052621", GPU, OBJ25, DMA_CTX, 1), ("log", 0x0E1550E3, 0x04CD1000, STATUS_ERR), ("assert47", STATUS_ERR, 0x4CD)])
        # cl=1 with obj+0x78=1 skips _nv052621rm; obj+0x80=0 or desc+0x58=0 skips _nv052610rm.
        for label, d80, d58 in (("skip_no_80", 0, 0), ("skip_no_58", DESC25, 0)):
            self.reset(); self.wb(OBJ25 + 0x78, 1); self.wq(OBJ25 + 0x80, d80); self.wq(DESC25 + 0x58, d58)
            self.expect(f"52625_{label}", "_nv052625rm", (GPU, OBJ25, DMA_CTX, 1), STATUS_OK, [])
        # cl=1 success path: _nv052621rm populates DESC25 -> live _nv052610rm -> _nv052346rm -> falls through to 0xa04f78.
        def populate(_e, _a) -> None:
            self.wq(OBJ25 + 0x80, DESC25); self.wq(DESC25 + 0x48, PMU); self.wq(DESC25 + 0x58, MEM_DESC)
        for label, map_ret, tail in (
            ("map_ok", STATUS_OK, []),
            ("map_fail", STATUS_ERR, [("log", 0x0E1550E3, 0x04D71000, STATUS_ERR), ("assert47", STATUS_ERR, 0x4D7)]),
        ):
            self.reset(mocks={"_nv052621rm": [STATUS_OK], "_nv052346rm": [map_ret]}, callbacks={"_nv052621rm": populate})
            self.expect(f"52625_{label}", "_nv052625rm", (GPU, OBJ25, DMA_CTX, 1), map_ret, [("nv052621", GPU, OBJ25, DMA_CTX, 1), ("nv052346", GPU, PMU, MEM_DESC, DESC25 + 0x70, DESC25 + 0x78, 0), *tail])
        # cl=0x100: `test cl, cl` ignores upper byte -> skips create/map.
        self.reset()
        self.expect("52625_cl_hibyte", "_nv052625rm", (GPU, OBJ25, DMA_CTX, 0x100), STATUS_OK, [])
        # cl=0, obj+0x70 != 0, obj+0x90=1 clears via _nv052705rm and writes obj+0x90=0 BEFORE _nv037133rm.
        def seed_clear_obj25() -> None:
            self.wq(OBJ25 + 0x70, OBJ25_70); self.wq(OBJ25 + 0x80, OBJ25_80); self.wd(OBJ25_80 + 0x50, 0x1F5B0); self.wb(OBJ25 + 0x90, 1)
        self.reset(); self.wq(GPU + 0x22E0, 0); seed_clear_obj25()
        self.expect("52625_clear_no_dev", "_nv052625rm", (GPU, OBJ25, DMA_CTX, 0), STATUS_OK, [("nv052705", OBJ25_70, 0, 0x1F5B0)], [(OBJ25 + 0x90, 1, 0)])
        snap90: list[int] = []
        self.reset(mocks={"_nv037133rm": [0]}, callbacks={"_nv037133rm": lambda _e, _a, s=snap90: s.append(self.uc.mem_read(OBJ25 + 0x90, 1)[0])})
        seed_clear_obj25()
        self.expect("52625_clear_then_flush", "_nv052625rm", (GPU, OBJ25, DMA_CTX, 0), STATUS_OK, [("nv052705", OBJ25_70, 0, 0x1F5B0), ("nv037133", GPU, GPU_22E0, 1)], [(OBJ25 + 0x90, 1, 0)])
        self.check(snap90 == [0], f"52625_clear_then_flush: obj+0x90 not cleared before _nv037133rm: {snap90}")
        # [A] cl=0, obj+0x78=1 calls _nv037133rm TWICE, then _nv052565rm; error logs without assert47.
        for label, xfer_ret, tail in (("full_ok", STATUS_OK, []), ("xfer_err", STATUS_ERR, [("log", 0x0E1550E3, 0x04F71000, STATUS_ERR)])):
            self.reset(mocks={"_nv037133rm": [0, 0], "_nv052565rm": [xfer_ret]}); self.wq(OBJ25 + 0x70, OBJ25_70); self.wb(OBJ25 + 0x78, 1)
            self.expect(f"52625_{label}", "_nv052625rm", (GPU, OBJ25, DMA_CTX, 0), xfer_ret, [("nv037133", GPU, GPU_22E0, 1), ("nv037133", GPU, GPU_22E0, 1), ("nv052565", GPU, DMA_CTX, 0x1E79B0, 0x1F5B0, 0), *tail])


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=None, help="Path to 580.178.04 nv-kernel.o_binary")
    parser.add_argument("--no-verify", action="store_true", help="Skip SHA-256 verification")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 if reference binary is absent")
    args = parser.parse_args()
    binary = args.binary if args.binary is not None else resolve_580_binary()
    if not binary.is_file():
        msg = f"reference 580.178.04 binary not found: {binary}"
        if args.skip_if_missing:
            print(f"SKIP: {msg}")
            return 0
        print(f"ERROR: {msg}", file=sys.stderr)
        return 1
    if not args.no_verify:
        verify_580_binary(binary, REFERENCE_580_SHA256)
    total = PmuBar2Oracle(binary).run_all()
    print(f"OK: {total} pmu_bar2 binary oracle checks passed ({len(ROOTS)} functions)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
