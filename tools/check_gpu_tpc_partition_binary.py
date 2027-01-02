#!/usr/bin/env python3
"""Unicorn binary oracle for 11 stock 580.178.04 helpers in tpc_partition.rs.

Executes original `nv-kernel.o_binary` machine code under Unicorn (read-only) with
external RM/FIFO/allocator/diagnostic callees and vtable slots stubbed, verifying
return values, struct mutations, patch-buffer writes, rollback paths, `.cold`
traps, and unified ordered event traces. Does not read, compile, or execute any
Rust source code, and touches no hardware.

Covered symbols (11 of 12 `_nv*rm` symbols in `src/nvidia/src/gpu/tpc_partition.rs`):
  - _nv013615rm (0x6986d0,  301 B): stop channel group (with 0x17 timeout + resume)
  - _nv022228rm (0x617f60,  127 B): RM control 0x802003 -> 0x900101 forwarder (+ .cold)
  - _nv022242rm (0x621040,   32 B): RM control 0x801108 -> 0x802003 tail-call forwarder
  - _nv027682rm (0x5450d0,  124 B): context loaded predicate (`*(u32*)rec == 1`)
  - _nv031740rm (0x645400,  251 B): copy `rec+0x2c` to mapped context image `+0x10`
  - _nv031754rm (0x69bba0,  162 B): replay pending mode via `gr+0x1160`
  - _nv031756rm (0x69abc0, 1390 B): set TPC partition mode (`gr+0x1160`)
  - _nv031764rm (0x69d230,  194 B): patch mode register 0x405b2c (`gr+0x1170`)
  - _nv033684rm (0x69d300,  590 B): patch TPC enable & SM-id tables (`gr+0x1178`)
  - _nv033782rm (0x628410,  552 B): internal SET_TPC_PARTITION_MODE GPU loop
  - _nv033833rm (0x623480,  684 B): context patch-buffer / direct register write (+ .cold)

Deferred:
  - _nv033681rm (0x69b130, 1655 B): per-subcontext TPC table update (`gr+0x1168`,
    exceeds the 1.5 KB helper threshold; already exercised by
    `tools/generate_tpc_partition_oracle.py` against `tpc_partition_vectors.txt`).

Reuses `resolve_580_binary` / `verify_580_binary` (`_binary_path.py`) and
`parse_elf64_rm_object` / `require_unicorn` (`_gr_rm_oracle_elf.py`, no `.rela.bss`
required). Supports `--skip-if-missing` exiting 0 for both explicit and
auto-detected/env-var paths. No bare `assert` is used, so `python3`, `python3 -O`,
and `python3 -OO` execute identical checks.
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
from _gr_rm_oracle_elf import parse_elf64_rm_object, require_unicorn  # noqa: E402

TEXT, RODATA, DATA, STACK, STOP, STUBS = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x70000000,
)
DATA_MAP_SIZE, STACK_MAP_SIZE = 0x100000, 0x20000
HEAP_BASE, HEAP_LIMIT, INDIRECT_RAX = DATA + 0x80000, DATA + DATA_MAP_SIZE, STUBS

(
    GPU, GPU2, GPU3, GR, GR2, FIFO, KFIFO, CTX, GROUP,
    REC, HOLDER, DESC, PATCH_VA, PATCH_ADDRS,
    RES, RES_VT, PARAMS, API, CALL, CLIENT_REF, CLIENT,
    SUB, MGR, DESC_LIST, DESC0, CTX_IMG,
    GROUP_HEAP, SHARE_NODE, SHARE_OBJ, REG_CTX, REG_VT,
    ENTRY_REC, TABLE_BUF,
) = (DATA + 0x2000 * i for i in range(33))

STUB_NAMES = (
    "RES_298", "API_38", "FIFO_650", "FIFO_648", "KFIFO_180",
    "GR_C90", "GR_1160", "GR_1168", "GROUP_HEAP_40", "CTX_160", "REG_40",
)
STUB_ADDRS = {name: STUBS + 0x20 + 0x10 * i for i, name in enumerate(STUB_NAMES)}

EXPECTED_SYMBOLS = {
    "_nv013615rm": (0x6986D0, 301), "_nv022228rm": (0x617F60, 127), "_nv022242rm": (0x621040, 32),
    "_nv027682rm": (0x5450D0, 124), "_nv031740rm": (0x645400, 251), "_nv031754rm": (0x69BBA0, 162),
    "_nv031756rm": (0x69ABC0, 1390), "_nv031764rm": (0x69D230, 194), "_nv033684rm": (0x69D300, 590),
    "_nv033782rm": (0x628410, 552), "_nv033833rm": (0x623480, 684),
}
COLD_SYMS = ("_nv022228rm.cold", "_nv033833rm.cold")
EXPECTED_COLD = {"_nv022228rm.cold": (0x617F52, 10), "_nv033833rm.cold": (0x623467, 10)}
ROOTS = tuple(EXPECTED_SYMBOLS.keys())
HOOKED_SYMS = (
    "_nv000333rm", "_nv005245rm", "_nv026836rm", "_nv027703rm", "_nv028181rm",
    "_nv030608rm", "_nv030927rm", "_nv031390rm", "_nv031395rm", "_nv031424rm",
    "_nv031426rm", "_nv031448rm", "_nv031478rm", "_nv031482rm", "_nv033792rm",
    "_nv033800rm", "_nv033803rm", "_nv041124rm", "_nv043739rm", "_nv043773rm",
    "_nv046745rm", "_nv046747rm", "_nv047869rm", "_nv052687rm", "_nv052701rm",
    "_nv052705rm", "_nv054239rm", "_nv059509rm",
)
ALLOWED_RODATA_SYMS = ("_nv003000rm",)
RODATA_FN_STR_OFF = 0x4CE6A80
PATCH_MODE = 0x405B2C

STATUS_OK, STATUS_TIMEOUT, STATUS_INVALID_POINTER = 0x00, 0x17, 0x1A
STATUS_INVALID_ARG, STATUS_INVALID_STATE, STATUS_NO_MEMORY, STATUS_NOT_SUPPORTED = 0x1F, 0x40, 0x51, 0x56
DIAG_GR, DIAG_PATCH, DIAG_LOADED = 0x0E1B159B, 0x0E9E5AA5, 0x0E48C8C4
SENTINEL_KEY = 0xD00D0001


def _pop_seq(state: dict[str, object], key: str) -> object:
    seq = state.get(key)
    if not isinstance(seq, list) or not seq:
        raise RuntimeError(f"mock sequence {key!r} exhausted or missing")
    return seq.pop(0)


class TpcPartitionOracle:
    def __init__(self, binary_path: Path) -> None:
        unicorn, x86_const = require_unicorn()
        self._rax, self._rbp = x86_const.UC_X86_REG_RAX, x86_const.UC_X86_REG_RBP
        self._rsp, self._rip = x86_const.UC_X86_REG_RSP, x86_const.UC_X86_REG_RIP
        self._saved_regs = (
            x86_const.UC_X86_REG_RBX, x86_const.UC_X86_REG_R12,
            x86_const.UC_X86_REG_R13, x86_const.UC_X86_REG_R14, x86_const.UC_X86_REG_R15,
        )
        self.arg_regs = (
            x86_const.UC_X86_REG_RDI, x86_const.UC_X86_REG_RSI, x86_const.UC_X86_REG_RDX,
            x86_const.UC_X86_REG_RCX, x86_const.UC_X86_REG_R8, x86_const.UC_X86_REG_R9,
        )
        self.checks = 0
        self.trace: list[tuple] = []
        self.state: dict[str, object] = {}
        self.entry_counts: dict[str, int] = {name: 0 for name in ROOTS}
        self.heap_ptr = HEAP_BASE
        self.hit_cold = False

        if not set(ROOTS).isdisjoint(HOOKED_SYMS + COLD_SYMS):
            raise RuntimeError("ROOTS must be disjoint from HOOKED_SYMS and COLD_SYMS")

        obj = parse_elf64_rm_object(binary_path, verify_digest=False)
        all_syms = obj["symbols"]
        text = bytearray(obj["section_bytes"](".text"))
        rodata = obj["section_bytes"](".rodata")
        text_idx, rodata_idx = obj["section_index"](".text"), obj["section_index"](".rodata")
        if len(text) >= (RODATA - TEXT) or len(rodata) >= (DATA - RODATA):
            raise RuntimeError("ELF section exceeds reserved virtual window")
        relas = sorted(obj["iter_relocations"](".rela.text"))

        grouped: dict[str, list[dict]] = {}
        entries: dict[int, str] = {}
        for sym in all_syms:
            name = sym["name"]
            if name:
                grouped.setdefault(name, []).append(sym)
                if sym["st_shndx"] == text_idx and sym["st_size"]:
                    val = sym["st_value"]
                    if val in entries and entries[val] != name:
                        raise RuntimeError(f"duplicate .text entry at {val:#x}: {entries[val]!r} vs {name!r}")
                    entries[val] = name

        self.by_name: dict[str, dict] = {}
        for name, need_idx in [(n, text_idx) for n in ROOTS + HOOKED_SYMS + COLD_SYMS] + [(n, rodata_idx) for n in ALLOWED_RODATA_SYMS]:
            matches = grouped.get(name, [])
            if len(matches) != 1 or matches[0]["st_shndx"] != need_idx:
                raise RuntimeError(f"expected unique symbol {name} in section {need_idx}, found {len(matches)}")
            if need_idx == text_idx and matches[0]["st_size"] <= 0:
                raise RuntimeError(f"expected non-zero size for .text symbol {name}")
            self.by_name[name] = matches[0]
        root_addrs = {self.by_name[n]["st_value"] for n in ROOTS}
        hook_addrs = {self.by_name[n]["st_value"] for n in HOOKED_SYMS + COLD_SYMS}
        if not root_addrs.isdisjoint(hook_addrs):
            raise RuntimeError(f"ROOTS and HOOKED_SYMS/COLD_SYMS share entry address(es): {sorted(root_addrs & hook_addrs)}")
        for name, exp in {**EXPECTED_SYMBOLS, **EXPECTED_COLD}.items():
            sym = self.by_name[name]
            if (sym["st_value"], sym["st_size"]) != exp:
                raise RuntimeError(f"{name} mismatch: ({sym['st_value']:#x}, {sym['st_size']})")

        rela_offs = [r[0] for r in relas]
        patched = 0
        for name in ROOTS:
            start, size = self.by_name[name]["st_value"], self.by_name[name]["st_size"]
            for off, sym_idx, kind, addend in relas[bisect.bisect_left(rela_offs, start):bisect.bisect_left(rela_offs, start + size)]:
                if not (start <= off and off + 4 <= start + size):
                    raise RuntimeError(f"reloc out of bounds in {name}: {off:#x}")
                target = all_syms[sym_idx]
                sh = target["st_shndx"]
                if target["name"] == "__x86_indirect_thunk_rax":
                    is_thunk_br = kind in (2, 4) and sh == 0 and addend == -4 and off > start and text[off - 1] in (0xE8, 0xE9)
                    if not is_thunk_br:
                        raise RuntimeError(f"invalid thunk reloc (kind={kind}, sh={sh}, add={addend}) in {name}+0x{off - start:x}")
                    addr = INDIRECT_RAX
                elif sh == rodata_idx:
                    if target["name"] and target["name"] not in ALLOWED_RODATA_SYMS:
                        raise RuntimeError(f"unexpected .rodata symbol {target['name']!r} in {name}+0x{off - start:x}")
                    ro_off = target["st_value"] + addend
                    if not (0 <= ro_off < len(rodata)):
                        raise RuntimeError(f".rodata reloc out of bounds ({ro_off:#x}) in {name}+0x{off - start:x}")
                    addr = RODATA + target["st_value"]
                elif sh == text_idx:
                    addr = TEXT + target["st_value"]
                    is_br = kind in (2, 4) and off > start and (
                        text[off - 1] in (0xE8, 0xE9)
                        or (off - start >= 2 and text[off - 2] == 0x0F and 0x80 <= text[off - 1] <= 0x8F)
                    )
                    callee = entries.get(target["st_value"] + addend + 4) if is_br else None
                    if callee is None or callee not in HOOKED_SYMS + COLD_SYMS + ROOTS:
                        raise RuntimeError(f"unexpected .text reloc target {callee!r}/{target['name']!r} from {name}+0x{off - start:x}")
                else:
                    raise RuntimeError(f"unsupported reloc section {sh!r} ({target['name']!r}) in {name}+0x{off - start:x}")
                value = addr + addend - (TEXT + off if kind in (2, 4) else 0)
                if kind not in (2, 4, 11) or not (-(1 << 31) <= value < (1 << 31)):
                    raise RuntimeError(f"bad reloc (kind={kind}, val={value:#x}) in {name}+0x{off - start:x}")
                struct.pack_into("<i", text, off, value)
                patched += 1
        if patched == 0:
            raise RuntimeError("no relocations were patched")

        self.rodata_fn_str = rodata[RODATA_FN_STR_OFF : rodata.index(0, RODATA_FN_STR_OFF)].decode("ascii")
        self.check(self.rodata_fn_str == "grctxCtrlInternalSetTpcPartitionMode_IMPL", f"unexpected fn string: {self.rodata_fn_str!r}")

        self.uc = unicorn.Uc(unicorn.UC_ARCH_X86, unicorn.UC_MODE_64)
        for base, size in (
            (TEXT, (len(text) + 4095) & ~4095), (RODATA, (len(rodata) + 4095) & ~4095),
            (DATA, DATA_MAP_SIZE), (STACK, STACK_MAP_SIZE), (STOP, 0x1000), (STUBS, 0x1000),
        ):
            self.uc.mem_map(base, size)
        self.uc.mem_write(TEXT, bytes(text))
        self.uc.mem_write(RODATA, rodata)
        self.uc.hook_add(unicorn.UC_HOOK_CODE, lambda e, _a, _s, _u: e.reg_write(self._rip, e.reg_read(self._rax)), begin=INDIRECT_RAX, end=INDIRECT_RAX)
        for sym_name in ROOTS:
            entry = TEXT + self.by_name[sym_name]["st_value"]
            self.uc.hook_add(unicorn.UC_HOOK_CODE, self._make_counter(sym_name), begin=entry, end=entry)
        for sym_name in HOOKED_SYMS:
            entry = TEXT + self.by_name[sym_name]["st_value"]
            self.uc.hook_add(unicorn.UC_HOOK_CODE, self._make_hook(sym_name), begin=entry, end=entry)
        for cold_name in COLD_SYMS:
            entry = TEXT + self.by_name[cold_name]["st_value"]
            self.uc.hook_add(unicorn.UC_HOOK_CODE, self._make_cold_hook(cold_name), begin=entry, end=entry)
        for stub_name, addr in STUB_ADDRS.items():
            self.uc.hook_add(unicorn.UC_HOOK_CODE, self._make_hook(stub_name), begin=addr, end=addr)

    def check(self, cond: bool, msg: str) -> None:
        self.checks += 1
        if not cond:
            raise RuntimeError(msg)

    def _make_counter(self, name: str) -> Callable:
        def handler(_emu, _a, _s, _u) -> None:
            self.entry_counts[name] += 1
        return handler

    def _make_cold_hook(self, name: str) -> Callable:
        def handler(emu, _a, _s, _u) -> None:
            self.hit_cold = True
            self.trace.append(("cold_trap", name))
            emu.reg_write(self._rip, STOP)
            emu.emu_stop()
        return handler

    def _make_hook(self, name: str) -> Callable:
        def handler(emu, _a, _s, _u) -> None:
            args = [emu.reg_read(r) for r in self.arg_regs]
            rsp = emu.reg_read(self._rsp)
            value = self._dispatch_hook(name, emu, args, rsp)
            ret = struct.unpack("<Q", emu.mem_read(rsp, 8))[0]
            emu.reg_write(self._rsp, rsp + 8)
            emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
            emu.reg_write(self._rip, ret)
        return handler

    def _dispatch_hook(self, name: str, emu, a: list[int], rsp: int) -> int:
        st_map = {
            "_nv027703rm": ("wait_idle", "wait_idle_ret", 1, (a[0], a[1], a[2])),
            "_nv031448rm": ("gpu_idx", "gpu_idx", 0, (a[0],)),
            "_nv043739rm": ("map", "map_va", PATCH_VA, (a[0], a[1], a[2])),
            "_nv031390rm": ("nv031390", "nv031390_ret", 0, (a[0],)),
            "_nv031395rm": ("gpu_mask", "gpu_mask", 0x07, ()),
            "_nv031426rm": ("nv031426", "gpu_desc", GPU, (a[0],)),
            "_nv054239rm": ("nv054239", "api_ptr", API, (a[0] & 0xFFFFFFFF,)),
            "_nv026836rm": ("get_fifo", "fifo_ptr", FIFO, (a[0],)),
            "_nv030608rm": ("get_kfifo", "kfifo_ptr", KFIFO, (a[0],)),
            "_nv005245rm": ("find_res", "mgr_ptr", MGR, (a[0], a[1])),
            "RES_298": ("res298", "res298_ret", STATUS_OK, (a[0], a[1] & 0xFFFFFFFF, a[2], a[3] & 0xFFFFFFFF)),
            "FIFO_650": ("fifo_stop", "stop_fifo_ret", STATUS_OK, (a[0], a[1], a[2])),
            "FIFO_648": ("fifo_resume", "resume_ret", STATUS_OK, (a[0], a[1], a[2])),
            "KFIFO_180": ("max_sub", "max_subcontexts", 2, (a[0], a[1], a[2], a[3] & 0xFFFFFFFF)),
            "GR_C90": ("tpcs", "tpcs", 4, (a[0], a[1])),
            "CTX_160": ("force_append", "force_append", 0, (a[0], a[1], a[2] & 0xFFFFFFFF)),
        }
        if name in st_map:
            tag, key, default, fields = st_map[name]
            val = int(self.state.get(key, default))
            self.trace.append((tag, *fields) if name in ("_nv054239rm", "_nv026836rm", "_nv030608rm", "_nv005245rm", "_nv031395rm", "_nv031426rm") else (tag, *fields, val))
            return val
        if name == "_nv047869rm":
            self.trace.append(("diag", name, a[0] & 0xFFFFFFFF, a[1] & 0xFFFFFFFF, a[2] & 0xFFFFFFFF))
            return 0
        if name in ("_nv046745rm", "_nv046747rm"):
            self.trace.append(("diag", name, *(x & 0xFFFFFFFF for x in a[: 1 if name == "_nv046745rm" else 2])))
            return 0
        if name == "_nv052705rm":
            n = a[2]
            self.check(0 <= n <= 0x400, f"memset too large: {n:#x}")
            emu.mem_write(a[0], bytes([a[1] & 0xFF]) * n)
            return a[0]
        if name == "_nv052687rm":
            size = a[0]
            if self.state.get("malloc_fail_at") == sum(1 for t in self.trace if t[0] == "malloc") + 1:
                self.trace.append(("malloc", size, 0))
                return 0
            aligned = (size + 15) & ~15
            if self.heap_ptr + aligned > HEAP_LIMIT:
                raise RuntimeError("mock heap exhausted")
            ptr = self.heap_ptr
            emu.mem_write(ptr, b"\xA5" * aligned)
            self.heap_ptr += aligned
            self.trace.append(("malloc", size, ptr))
            return ptr
        if name in ("_nv052701rm", "_nv043773rm", "_nv031482rm", "REG_40"):
            rec = {"_nv052701rm": ("free", a[0]), "_nv043773rm": ("unmap", a[0], a[1], a[2]),
                   "_nv031482rm": ("unlock", a[0], a[1]), "REG_40": ("reg_write", a[0], a[1] & 0xFFFFFFFF, a[2] & 0xFFFFFFFF)}
            self.trace.append(rec[name])
            return 0
        if name == "_nv033792rm":
            st, ctx = int(self.state.get("ctx_of_group_status", STATUS_OK)), int(self.state.get("ctx_of_group_ptr", CTX))
            emu.mem_write(a[1], struct.pack("<Q", ctx))
            self.trace.append(("ctx_of_group", a[0], st, ctx))
            return st
        if name in ("_nv033803rm", "_nv041124rm"):
            is_rec = name == "_nv033803rm"
            st = int(self.state.get("rec_status" if is_rec else "holder_status", STATUS_OK))
            if st == STATUS_OK:
                emu.mem_write(a[2], struct.pack("<Q", int(self.state.get("rec_ptr" if is_rec else "holder_ptr", REC if is_rec else HOLDER))))
            self.trace.append(("get_rec" if is_rec else "get_holder", a[0], a[1], st))
            return st
        if name in ("_nv033800rm", "GROUP_HEAP_40", "_nv000333rm", "_nv030927rm"):
            cfg = {
                "_nv033800rm": ("subctx_rec", "subctx_records", a[2] & 0xFFFFFFFF, 0),
                "GROUP_HEAP_40": ("find_share", "share_nodes", a[1] & 0xFFFFFFFF, 0),
                "_nv000333rm": ("get_gr", "gr_by_gpu", a[0], GR),
                "_nv030927rm": ("nv030927", "nv030927_by_gpu", a[0], 0),
            }[name]
            val = int(self.state.get(cfg[1], {}).get(cfg[2], cfg[3]))  # type: ignore[union-attr]
            self.trace.append((cfg[0], cfg[2], val))
            return val
        if name == "_nv059509rm":
            self.trace.append(("build_mask", a[0], a[2] & 0xFFFFFFFF, a[3] & 0xFFFFFFFF))
            emu.mem_write(a[1], struct.pack("<Q", 0xCAFE))
            return 0
        if name == "_nv028181rm":
            s0, s1 = struct.unpack("<QQ", emu.mem_read(rsp + 8, 16))
            mask = struct.unpack("<Q", emu.mem_read(a[2], 8))[0]
            st = int(self.state.get("preempt_status", STATUS_OK))
            self.trace.append(("preempt", a[0], a[1], mask, a[3] & 0xFFFFFFFF, a[4], a[5], s0, s1, st))
            return st
        if name == "_nv031424rm":
            nxt = int(_pop_seq(self.state, "next_gpus"))  # type: ignore[arg-type]
            self.trace.append(("next_gpu", a[0] & 0xFFFFFFFF, nxt))
            return nxt
        if name == "_nv031478rm":
            s = ""
            if a[4]:
                raw = bytes(emu.mem_read(a[4], 128))
                if b"\x00" not in raw:
                    raise RuntimeError(f"unterminated lock string at {a[4]:#x}")
                s = raw.split(b"\x00", 1)[0].decode("ascii", errors="replace")
            self.trace.append(("lock", a[0], a[1], a[2], a[3], s))
            return 0
        if name == "API_38":
            payload = bytes(emu.mem_read(a[4], 8)).hex()
            st = int(self.state.get("api38_ret", STATUS_OK))
            self.trace.append(("api38", a[0], a[1] & 0xFFFFFFFF, a[2] & 0xFFFFFFFF, a[3] & 0xFFFFFFFF, payload, a[5] & 0xFFFFFFFF, st))
            return st
        if name == "GR_1160":
            s0 = struct.unpack("<Q", emu.mem_read(rsp + 8, 8))[0]
            st = int(_pop_seq(self.state, "gr1160_rets") if "gr1160_rets" in self.state else self.state.get("gr1160_ret", STATUS_OK))  # type: ignore[arg-type]
            self.trace.append(("gr1160", a[0], a[1], a[2], a[3], a[4] & 0xFFFFFFFF, a[5] & 0xFFFFFFFF, s0 & 0xFF, st))
            return st
        if name == "GR_1168":
            st = int(_pop_seq(self.state, "gr1168_rets") if "gr1168_rets" in self.state else self.state.get("gr1168_ret", STATUS_OK))  # type: ignore[arg-type]
            self.trace.append(("gr1168", a[0], a[1], a[2], a[3], a[4], a[5] & 0xFFFFFFFF, st))
            return st
        raise RuntimeError(f"unhandled hook: {name}")

    def reset(self) -> None:
        self.trace.clear()
        self.state.clear()
        self.heap_ptr = HEAP_BASE
        self.hit_cold = False
        self.uc.mem_write(DATA, b"\x00" * (HEAP_BASE - DATA))
        for addr, val in (
            (RES, RES_VT), (RES_VT + 0x298, STUB_ADDRS["RES_298"]), (RES + 0x110, CALL), (RES + 0x128, SUB),
            (SUB + 0xE0, GPU), (CALL + 0x48, CLIENT_REF), (CLIENT_REF, CLIENT),
            (CLIENT_REF + 0x18, CLIENT_REF + 0x100), (CLIENT_REF + 0x108, SENTINEL_KEY),
            (API + 0x38, STUB_ADDRS["API_38"]), (MGR + 0x138, GROUP),
            (FIFO + 0x648, STUB_ADDRS["FIFO_648"]), (FIFO + 0x650, STUB_ADDRS["FIFO_650"]),
            (KFIFO + 0x180, STUB_ADDRS["KFIFO_180"]), (GR + 0x190, GR + 0x80), (GR + 0xC90, STUB_ADDRS["GR_C90"]),
            (GR + 0x1160, TEXT + self.by_name["_nv031756rm"]["st_value"]), (GR + 0x1168, STUB_ADDRS["GR_1168"]),
            (GR + 0x1170, TEXT + self.by_name["_nv031764rm"]["st_value"]),
            (GR + 0x1178, TEXT + self.by_name["_nv033684rm"]["st_value"]),
            (GR + 0x1758 + 0x50, REG_CTX), (REG_CTX, REG_VT), (REG_VT + 0x40, STUB_ADDRS["REG_40"]),
            (CTX + 0x160, STUB_ADDRS["CTX_160"]), (CTX + 0x180, CTX + 0x200),
            (GROUP + 0x148, GROUP_HEAP), (GROUP_HEAP + 0x40, STUB_ADDRS["GROUP_HEAP_40"]),
            (GROUP + 0x188, DESC_LIST), (DESC_LIST, DESC0), (DESC0, CTX_IMG),
            (HOLDER + 0x18, DESC), (DESC + 0x30, 0x100), (REC + 0x30, PATCH_ADDRS), (SHARE_NODE + 0x80, SHARE_OBJ),
        ):
            self.wq(addr, val)
        for addr, val in (
            (CLIENT + 0x48, 0xC1D00001), (FIFO + 0x810, 3), (GR + 0x1758 + 0x7C, 0x1000),
            (GROUP + 0x12C, 0x42), (REC, 1),
        ):
            self.wd(addr, val)
        self.wb(KFIFO + 0x44D, 1)

    def wb(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<B", val & 0xFF))

    def wd(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def wq(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))

    def rb(self, addr: int) -> int:
        return struct.unpack("<B", self.uc.mem_read(addr, 1))[0]

    def rd(self, addr: int) -> int:
        return struct.unpack("<I", self.uc.mem_read(addr, 4))[0]

    def _read_patch_pairs(self) -> list[tuple[int, int]]:
        return [(self.rd(PATCH_VA + 8 * i), self.rd(PATCH_VA + 8 * i + 4)) for i in range(self.rd(REC + 0x2C))]

    def _check_allocs_freed(self, label: str, expected_count: int | None = None) -> None:
        allocs = sorted(t[2] for t in self.trace if t[0] == "malloc" and t[2] != 0)
        frees = sorted(t[1] for t in self.trace if t[0] == "free" and t[1] != 0)
        count_ok = expected_count is None or len(allocs) == expected_count
        self.check(count_ok and frees == allocs, f"{label} leak: {allocs} vs {frees}")

    def call_raw(self, name: str, *args: int, stack_args: tuple[int, ...] = (), allow_cold: bool = False) -> int:
        if len(args) > 6:
            raise RuntimeError(f"too many register args for {name}: {len(args)}")
        self.hit_cold = False
        entry = TEXT + self.by_name[name]["st_value"]
        rsp = STACK + 0x10000 - 8 * (1 + len(stack_args))
        if len(stack_args) % 2 == 1:
            rsp -= 8
        rsp_entry, rbp_start = rsp, STACK + 0x18000
        self.uc.mem_write(rsp, struct.pack("<Q", STOP))
        for i, val in enumerate(stack_args):
            self.uc.mem_write(rsp + 8 * (i + 1), struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))
        self.uc.reg_write(self._rsp, rsp_entry)
        self.uc.reg_write(self._rbp, rbp_start)
        for i, reg in enumerate(self.arg_regs):
            self.uc.reg_write(reg, (args[i] if i < len(args) else 0) & 0xFFFFFFFFFFFFFFFF)
        saved_in = [0x11110000 + 0x111 * i for i in range(len(self._saved_regs))]
        for reg, val in zip(self._saved_regs, saved_in):
            self.uc.reg_write(reg, val)
        self.uc.emu_start(entry, STOP, count=200000)
        if self.hit_cold:
            self.check(allow_cold, f"unexpected .cold trap in {name}: {self.trace}")
            return -1
        self.check(self.uc.reg_read(self._rip) == STOP, f"{name} did not return to STOP")
        self.check(self.uc.reg_read(self._rsp) == rsp_entry + 8, f"{name} RSP imbalance")
        self.check(self.uc.reg_read(self._rbp) == rbp_start, f"{name} RBP imbalance")
        self.check([self.uc.reg_read(r) for r in self._saved_regs] == saved_in, f"{name} clobbered callee-saved reg")
        return self.uc.reg_read(self._rax)

    def call_status(self, name: str, *args: int, stack_args: tuple[int, ...] = (), allow_cold: bool = False) -> int:
        val = self.call_raw(name, *args, stack_args=stack_args, allow_cold=allow_cold)
        return val if val < 0 else (val & 0xFFFFFFFF)

    def run_all(self) -> int:
        self._test_forwarders()
        self._test_loaded_and_sync()
        self._test_stop_group()
        self._test_patch_reg()
        self._test_patch_mode_and_table()
        self._test_apply_pending()
        self._test_ctrl_loop()
        self._test_set_mode()
        for sym in ROOTS:
            self.check(self.entry_counts[sym] > 0, f"stock symbol {sym} was never executed (entry_counts={self.entry_counts})")
        return self.checks

    def _test_forwarders(self) -> None:
        self.reset(); self.state["res298_ret"] = 0x1234
        self.check(self.call_status("_nv022242rm", RES, PARAMS) == 0x1234, "0x801108 status")
        self.check(self.trace == [("res298", RES, 0x802003, PARAMS, 0x20, 0x1234)], f"0x801108 trace: {self.trace}")

        self.reset(); self.wd(PARAMS, 0xA06C0001); self.wd(PARAMS + 4, 2); self.wd(PARAMS + 8, 0x101)
        self.state["api38_ret"] = STATUS_NOT_SUPPORTED
        self.check(self.call_status("_nv022228rm", RES, PARAMS) == STATUS_NOT_SUPPORTED, "0x802003 status")
        self.check(self.trace == [("nv054239", 4), ("api38", API, 0xC1D00001, 0xA06C0001, 0x900101, "0200000001000000", 8, STATUS_NOT_SUPPORTED)], f"0x802003 trace: {self.trace}")
        self.reset()
        self.check(self.call_status("_nv022228rm", 0, PARAMS, allow_cold=True) == -1 and self.trace[-1] == ("cold_trap", "_nv022228rm.cold"), "0x802003 cold")

    def _test_loaded_and_sync(self) -> None:
        for val, exp in ((0, 0), (1, 1), (2, 0)):
            self.reset(); self.wd(REC, val)
            self.check((self.call_raw("_nv027682rm", GPU, 0, GROUP) & 0xFF) == exp, f"loaded={val}")
        self.reset(); self.state["ctx_of_group_status"] = STATUS_INVALID_STATE
        self.check((self.call_raw("_nv027682rm", GPU, 0, GROUP) & 0xFF) == 0 and self.trace == [("ctx_of_group", GROUP, STATUS_INVALID_STATE, CTX)], "loaded ctx err")
        self.reset(); self.state["rec_status"] = STATUS_INVALID_ARG
        self.check((self.call_raw("_nv027682rm", GPU, 0, GROUP) & 0xFF) == 0 and self.trace[-2:] == [("diag", "_nv047869rm", DIAG_LOADED, 0x2E81000, STATUS_INVALID_ARG), ("diag", "_nv046747rm", STATUS_INVALID_ARG, 0x2E8)], "loaded rec err")

        self.reset(); self.wd(REC + 0x2C, 7); self.state["gpu_idx"] = 2; self.wq(DESC_LIST + 16, DESC0)
        self.check(self.call_status("_nv031740rm", GPU, GR, GROUP) == STATUS_OK and self.rd(PATCH_VA + 0x10) == 7, "sync ok")
        self.check(self.trace[-3:] == [("gpu_idx", GPU, 2), ("map", GPU, CTX_IMG, 0, PATCH_VA), ("unmap", GPU, CTX_IMG, 0)], f"sync trace: {self.trace}")
        self.reset(); self.state["ctx_of_group_status"] = STATUS_INVALID_STATE; self.state["ctx_of_group_ptr"] = 0
        self.check(self.call_status("_nv031740rm", GPU, GR, GROUP) == STATUS_OK and self.trace == [("ctx_of_group", GROUP, STATUS_INVALID_STATE, 0)], "sync ctx=0 ignores status")
        self.reset(); self.wd(REC + 0x2C, 9); self.state["ctx_of_group_status"] = STATUS_INVALID_STATE
        self.check(self.call_status("_nv031740rm", GPU, GR, GROUP) == STATUS_OK and self.rd(PATCH_VA + 0x10) == 9, "sync ctx!=0 ignores status")
        self.check(self.trace[-3:] == [("gpu_idx", GPU, 0), ("map", GPU, CTX_IMG, 0, PATCH_VA), ("unmap", GPU, CTX_IMG, 0)], f"sync ctx!=0 ignores status trace: {self.trace}")
        self.reset(); self.state["rec_status"] = STATUS_INVALID_STATE
        self.check(self.call_status("_nv031740rm", GPU, GR, GROUP) == STATUS_INVALID_STATE and self.trace[-1] == ("diag", "_nv046747rm", STATUS_INVALID_STATE, 0x10EE), "sync rec err")
        self.reset(); self.wd(REC, 0)
        self.check(self.call_status("_nv031740rm", GPU, GR, GROUP) == STATUS_OK and len(self.trace) == 2, "sync unloaded noop")
        self.reset(); self.wq(DESC_LIST, 0)
        self.check(self.call_status("_nv031740rm", GPU, GR, GROUP) == STATUS_INVALID_POINTER, "sync desc=0")
        self.reset(); self.state["map_va"] = 0
        self.check(self.call_status("_nv031740rm", GPU, GR, GROUP) == STATUS_INVALID_POINTER, "sync map=0")

    def _test_stop_group(self) -> None:
        self.reset()
        self.check(self.call_status("_nv013615rm", GPU, GR, GROUP) == STATUS_OK, "stop ok")
        self.check(self.trace == [("get_fifo", GR + 0x80), ("fifo_stop", GPU, FIFO, GROUP, 0), ("build_mask", GPU + 0x1E08, 3, 0), ("preempt", GPU, FIFO, 0xCAFE, 0x42, 0, 0, 0, 0, 0), ("wait_idle", GPU, FIFO, GROUP, 1)], f"stop trace: {self.trace}")
        self.reset()
        self.check(self.call_status("_nv013615rm", GPU, 0, GROUP) == STATUS_OK and self.trace[0] == ("get_fifo", 0), "stop gr=0")
        self.reset(); self.state["stop_fifo_ret"] = STATUS_INVALID_STATE
        self.check(self.call_status("_nv013615rm", GPU, GR, GROUP) == STATUS_INVALID_STATE and self.trace[-1] == ("diag", "_nv046745rm", 0x655), "stop fifo err")
        self.reset(); self.state["preempt_status"] = STATUS_INVALID_ARG
        self.check(self.call_status("_nv013615rm", GPU, GR, GROUP) == STATUS_INVALID_ARG and self.trace[-3:] == [("diag", "_nv046745rm", 0x661), ("get_fifo", GR + 0x80), ("fifo_resume", GPU, FIFO, GROUP, 0)], "stop preempt err resumes")
        self.reset(); self.state["wait_idle_ret"] = 0x100
        self.check(self.call_status("_nv013615rm", GPU, GR, GROUP) == STATUS_TIMEOUT and self.trace[-2:] == [("get_fifo", GR + 0x80), ("fifo_resume", GPU, FIFO, GROUP, 0)], "stop timeout resumes")

    def _test_patch_reg(self) -> None:
        self.reset()
        self.check(self.call_status("_nv033833rm", GPU, CTX, GR + 0x1758, PATCH_MODE, 0x55AA, 0) == STATUS_OK and self.trace == [("reg_write", REG_CTX, PATCH_MODE, 0x55AA)], "direct write")
        self.reset()
        self.check(self.call_status("_nv033833rm", GPU, CTX, 0, PATCH_MODE, 0, 0, allow_cold=True) == -1 and self.trace == [("cold_trap", "_nv033833rm.cold")], "patch cold")

        self.reset(); self.state["nv031390_ret"] = 1
        self.check(self.call_status("_nv033833rm", GPU, CTX, GR + 0x1758, PATCH_MODE, 0x11, 1) == STATUS_OK, "patch append + diag")
        self.check((self.rd(REC + 0x2C), self.rd(PATCH_ADDRS), self.rd(PATCH_VA), self.rd(PATCH_VA + 4)) == (1, 0x406B2C, 0x406B2C, 0x11) and ("diag", "_nv046745rm", 0x2E2) in self.trace, "patch append values")

        self.reset(); self.wq(DESC + 0x30, 8); self.wd(REC + 0x2C, 1); self.wd(PATCH_ADDRS, 0x406B2C)
        self.check(self.call_status("_nv033833rm", GPU, CTX, GR + 0x1758, PATCH_MODE, 0x22, 1) == STATUS_OK and (self.rd(REC + 0x2C), self.rd(PATCH_VA), self.rd(PATCH_VA + 4)) == (1, 0x406B2C, 0x22), "patch dedup when full")

        self.reset(); self.wd(REC + 0x2C, 2); self.wd(PATCH_ADDRS, 0x406B2C); self.wd(PATCH_ADDRS + 4, 0x406B2C)
        self.wd(PATCH_VA, 0xAAAA1111); self.wd(PATCH_VA + 4, 0xBBBB2222)
        self.check(self.call_status("_nv033833rm", GPU, CTX, GR + 0x1758, PATCH_MODE, 0x33, 1) == STATUS_OK and (self.rd(PATCH_VA), self.rd(PATCH_VA + 4), self.rd(PATCH_VA + 8), self.rd(PATCH_VA + 12)) == (0xAAAA1111, 0xBBBB2222, 0x406B2C, 0x33), "patch last match wins")

        self.reset(); self.wd(REC + 0x2C, 1); self.wd(PATCH_ADDRS, 0x406B2C); self.state["force_append"] = 1
        self.check(self.call_status("_nv033833rm", GPU, CTX, GR + 0x1758, PATCH_MODE, 0x44, 1) == STATUS_OK and self.rd(REC + 0x2C) == 2, "patch force_append")

        self.reset(); self.wq(DESC + 0x30, 8); self.wd(REC + 0x2C, 1); self.wd(PATCH_ADDRS, 0x1234)
        self.check(self.call_status("_nv033833rm", GPU, CTX, GR + 0x1758, PATCH_MODE, 1, 1) == STATUS_INVALID_POINTER and self.rd(REC + 0x2C) == 1 and self.trace[-3:] == [("diag", "_nv047869rm", DIAG_PATCH, 0x3040000, 3), ("diag", "_nv047869rm", DIAG_PATCH, 0x39D1000, STATUS_INVALID_POINTER), ("diag", "_nv046747rm", STATUS_INVALID_POINTER, 0x39D)], "patch full")
        self.reset(); self.state["map_va"] = 0
        self.check(self.call_status("_nv033833rm", GPU, CTX, GR + 0x1758, PATCH_MODE, 1, 1) == STATUS_INVALID_POINTER and self.rd(REC + 0x2C) == 1 and self.trace[-1] == ("diag", "_nv046747rm", STATUS_INVALID_POINTER, 0x39D), "patch map=0 keeps count")
        for setup, exp_st, lead_diag, msg in (
            (lambda: self.state.__setitem__("rec_status", STATUS_INVALID_STATE), STATUS_INVALID_STATE, ("diag", "_nv046747rm", STATUS_INVALID_STATE, 0x2E4), "patch rec err"),
            (lambda: self.state.__setitem__("holder_status", STATUS_INVALID_ARG), STATUS_INVALID_ARG, ("diag", "_nv046747rm", STATUS_INVALID_ARG, 0x2E7), "patch holder err"),
            (lambda: self.wq(HOLDER + 0x18, 0), STATUS_INVALID_STATE, ("diag", "_nv046745rm", 0x2EA), "patch desc=0"),
        ):
            self.reset(); setup()
            self.check(self.call_status("_nv033833rm", GPU, CTX, GR + 0x1758, PATCH_MODE, 1, 1) == exp_st and self.trace[-3:] == [lead_diag, ("diag", "_nv047869rm", DIAG_PATCH, 0x39D1000, exp_st), ("diag", "_nv046747rm", exp_st, 0x39D)], msg)

    def _test_patch_mode_and_table(self) -> None:
        self.reset()
        self.check(self.call_status("_nv031764rm", GPU, GR, CTX, 0, 0, 1) == STATUS_INVALID_ARG and self.trace[-1] == ("diag", "_nv046745rm", 0xCB2), "patch_mode null group")
        self.reset(); self.state["rec_status"] = STATUS_INVALID_STATE
        self.check(self.call_status("_nv031764rm", GPU, GR, CTX, GROUP, 0, 1) == STATUS_INVALID_STATE and self.trace[-1] == ("diag", "_nv046747rm", STATUS_INVALID_STATE, 0xCB4), "patch_mode rec err")
        self.reset(); self.wd(REC + 0x98, 0x12); self.state["force_append"] = 1
        self.check(self.call_status("_nv031764rm", GPU, GR, CTX, GROUP, 0, 1) == STATUS_OK and self._read_patch_pairs() == [(0x406B2C, 2)], "patch_mode masks pending & 3")

        self.reset(); self.state["tpcs"] = 0
        self.check(self.call_status("_nv033684rm", GPU, GR, CTX, GROUP, ENTRY_REC, 1) == STATUS_INVALID_STATE and self.trace[-1][:4] == ("diag", "_nv047869rm", DIAG_GR, 0xCE00000), "patch_table tpcs=0")
        self.reset(); self.state["rec_status"] = STATUS_INVALID_ARG
        self.check(self.call_status("_nv033684rm", GPU, GR, CTX, GROUP, ENTRY_REC, 1) == STATUS_INVALID_ARG and self.trace[-1] == ("diag", "_nv046747rm", STATUS_INVALID_ARG, 0xCE4), "patch_table rec err")

        self.reset(); self.state["tpcs"] = 42; self.state["force_append"] = 1
        self.wd(REC + 0x94, 0x12); self.wd(REC + 0x98, 2); self.wd(ENTRY_REC, 0x7F); self.wq(ENTRY_REC + 0x28, TABLE_BUF)
        for i in (0, 31, 32, 41):
            self.wd(TABLE_BUF + 4 * i, 1 | (i << 16))
        self.check(self.call_status("_nv033684rm", GPU, GR, CTX, GROUP, ENTRY_REC, 1) == STATUS_OK and self._read_patch_pairs() == [(0x406B2C, (0x3F << 16) | 2 | 4), (0x406B30, 0x80000001), (0x406B30, 0x201)], "patch_table dynamic ok")

        self.reset(); self.state["tpcs"] = 5; self.state["force_append"] = 1
        self.wd(REC + 0x94, 1); self.wd(REC + 0x98, 1); self.wd(ENTRY_REC, 3); self.wq(ENTRY_REC + 0x28, TABLE_BUF)
        self.wd(TABLE_BUF, 1 | (0x1FF << 16)); self.wd(TABLE_BUF + 4, 1 | (2 << 16)); self.wd(TABLE_BUF + 16, 1 | (9 << 16))
        self.check(self.call_status("_nv033684rm", GPU, GR, CTX, GROUP, ENTRY_REC, 1) == STATUS_OK and self._read_patch_pairs() == [(0x406B2C, (3 << 16) | 1 | 4), (0x406B30, 0x13), (0x406B2C, (3 << 16) | 1 | 8), (0x406B30, 0x3FF), (0x406B30, 9)], "patch_table static smid overflow")

        self.reset(); self.state["tpcs"] = 5; self.state["force_append"] = 1; self.wq(DESC + 0x30, 16)
        self.wd(REC + 0x94, 1); self.wd(REC + 0x98, 1); self.wq(ENTRY_REC + 0x28, TABLE_BUF)
        self.check(self.call_status("_nv033684rm", GPU, GR, CTX, GROUP, ENTRY_REC, 1) == STATUS_INVALID_POINTER and self.rd(REC + 0x2C) == 2, "patch_table mid-stream full")

    def _test_apply_pending(self) -> None:
        self.reset(); self.state["rec_status"] = STATUS_INVALID_ARG
        self.check(self.call_status("_nv031754rm", GPU, GR, CTX, GROUP, 1) == STATUS_INVALID_ARG and self.trace[-1] == ("diag", "_nv046747rm", STATUS_INVALID_ARG, 0x929), "apply_pending rec err")
        self.reset(); self.wd(REC + 0x98, 2); self.wb(REC + 0x9C, 1); self.wq(GR + 0x1160, STUB_ADDRS["GR_1160"]); self.state["gr1160_ret"] = STATUS_NOT_SUPPORTED
        self.check(self.call_status("_nv031754rm", GPU, GR, CTX, GROUP, 0x101) == STATUS_NOT_SUPPORTED and self.trace[-1] == ("gr1160", GPU, GR, CTX, GROUP, 2, 1, 1, STATUS_NOT_SUPPORTED), "apply_pending forwards status")
        self.reset(); self.wd(REC, 0); self.wd(REC + 0x94, 0); self.wd(REC + 0x98, 2); self.wb(REC + 0x9C, 1)
        before_1756 = self.entry_counts["_nv031756rm"]
        self.check(self.call_status("_nv031754rm", GPU, GR, CTX, GROUP, 1) == STATUS_OK and self.entry_counts["_nv031756rm"] == before_1756 + 1 and (self.rd(REC + 0x98), self.rb(REC + 0x9C)) == (2, 1), "apply_pending native")

    def _test_ctrl_loop(self) -> None:
        self.reset(); self.wd(GPU + 0xCAC, 0x20); self.wd(PARAMS, 2); self.wb(PARAMS + 4, 1)
        self.wq(GR + 0x1160, STUB_ADDRS["GR_1160"]); self.wd(REC + 0x2C, 0x33)
        self.check(self.call_status("_nv033782rm", RES, PARAMS) == STATUS_OK and self.rd(PATCH_VA + 0x10) == 0x33, "ctrl single ok")
        self.check(self.trace == [
            ("find_res", SENTINEL_KEY, self.by_name["_nv003000rm"]["st_value"] + RODATA),
            ("lock", GPU, 0, 0, 1, self.rodata_fn_str), ("get_gr", GPU, GR),
            ("gr1160", GPU, GR, RES, GROUP, 2, 1, 1, 0),
            ("ctx_of_group", GROUP, 0, CTX), ("get_rec", GPU, CTX, 0), ("gpu_idx", GPU, 0),
            ("map", GPU, CTX_IMG, 0, PATCH_VA), ("unmap", GPU, CTX_IMG, 0),
            ("lock", GPU, 0, 0, 0, self.rodata_fn_str),
        ], f"ctrl single trace: {self.trace}")

        self.reset(); self.wd(GPU + 0xCAC, 0x20); self.wq(GR + 0x1160, STUB_ADDRS["GR_1160"]); self.state["gr1160_ret"] = STATUS_INVALID_STATE
        self.check(self.call_status("_nv033782rm", RES, PARAMS) == STATUS_INVALID_STATE and self.trace[-1] == ("lock", GPU, 0, 0, 0, self.rodata_fn_str), "ctrl single err")

        for primary_eligible in (False, True):
            self.reset(); self.wd(GPU + 0xCAC, 0x10); self.wb(GPU3 + 0x90C, 1)
            if primary_eligible:
                self.wb(GPU + 0x90C, 1)
            self.wq(GR + 0x1160, STUB_ADDRS["GR_1160"]); self.wq(GR2 + 0x1160, STUB_ADDRS["GR_1160"])
            self.state["nv031390_ret"] = 1; self.state["gpu_mask"] = 0x0D; self.wd(GPU + 0xC9C, 2)
            self.state["next_gpus"] = [GPU2, GPU3, 0]; self.state["gr_by_gpu"] = {GPU: GR, GPU3: GR2}
            label = "ctrl multi primary eligible" if primary_eligible else "ctrl multi"
            self.check(self.call_status("_nv033782rm", RES, PARAMS) == STATUS_OK, f"{label} ok")
            expected = [
                ("lock", GPU, 1, 0, 1, self.rodata_fn_str), ("unlock", GPU, 0),
                ("nv030927", GPU, 0),
                *([("gr1160", GPU, GR, RES, GROUP, 0, 1, 0, 0)] if primary_eligible else []),
                ("next_gpu", 0x09, GPU2), ("nv030927", GPU2, 0),
                ("next_gpu", 0x09, GPU3), ("nv030927", GPU3, 0),
                ("gr1160", GPU3, GR2, RES, GROUP, 0, 1, 0, 0),
                ("next_gpu", 0x09, 0), ("unlock", GPU, 1), ("lock", GPU, 1, 0, 0, self.rodata_fn_str),
            ]
            self.check([t for t in self.trace if t[0] in ("lock", "unlock", "nv030927", "next_gpu", "gr1160")] == expected, f"{label} trace: {self.trace}")

        self.reset(); self.wd(GPU + 0xCAC, 0x10); self.wq(GR + 0x1160, STUB_ADDRS["GR_1160"])
        self.check(self.call_status("_nv033782rm", RES, PARAMS) == STATUS_OK and [t for t in self.trace if t[0] == "lock"] == [("lock", GPU, 0, 0, 1, self.rodata_fn_str), ("lock", GPU, 0, 0, 0, self.rodata_fn_str)], "ctrl non-0x20 unlocked")

    def _test_set_mode(self) -> None:
        self.reset(); self.wb(KFIFO + 0x44D, 0)
        self.check(self.call_status("_nv031756rm", GPU, GR, CTX, GROUP, 2, 1, stack_args=(1,)) == STATUS_INVALID_STATE and self.trace[-1] == ("diag", "_nv046745rm", 0x6B7), "set_mode kfifo=0")
        self.reset(); self.state["rec_status"] = STATUS_INVALID_ARG
        self.check(self.call_status("_nv031756rm", GPU, GR, CTX, GROUP, 2, 1, stack_args=(1,)) == STATUS_INVALID_ARG and self.trace[-1] == ("diag", "_nv046747rm", STATUS_INVALID_ARG, 0x6B9), "set_mode rec err")
        self.reset(); self.wd(REC + 0x94, 2)
        self.check(self.call_status("_nv031756rm", GPU, GR, CTX, GROUP, 2, 1, stack_args=(1,)) == STATUS_OK and self.rb(REC + 0x9C) == 1 and len(self.trace) == 3, "set_mode noop writes all_tpcs")
        self.reset(); self.wb(GROUP + 0x191, 1)
        self.check(self.call_status("_nv031756rm", GPU, GR, CTX, GROUP, 2, 1, stack_args=(1,)) == STATUS_NOT_SUPPORTED and self.trace[-1] == ("diag", "_nv046745rm", 0x6C5), "set_mode legacy")
        self.reset(); self.wd(REC, 0)
        self.check(self.call_status("_nv031756rm", GPU, GR, CTX, GROUP, 2, 1, stack_args=(1,)) == STATUS_OK and (self.rd(REC + 0x94), self.rd(REC + 0x98)) == (0, 2), "set_mode unloaded")

        self.reset(); self.wd(REC + 0x94, 1)
        self.check(self.call_status("_nv031756rm", GPU, GR, CTX, GROUP, 0, 1, stack_args=(1,)) == STATUS_INVALID_ARG and self.rd(REC + 0x98) == 0 and self.trace[-1] == ("diag", "_nv046745rm", 0x6F1), "set_mode all_tpcs mode=0")
        self.reset(); self.state["tpcs"] = 0
        self.check(self.call_status("_nv031756rm", GPU, GR, CTX, GROUP, 2, 1, stack_args=(1,)) == STATUS_INVALID_STATE and self.trace[-1] == ("diag", "_nv046745rm", 0x6F4), "set_mode all_tpcs tpcs=0")
        self.reset(); self.wd(REC + 0x94, 1); self.wd(REC + 0x98, 2); self.state["stop_fifo_ret"] = STATUS_INVALID_STATE
        self.check(self.call_status("_nv031756rm", GPU, GR, CTX, GROUP, 2, 1, stack_args=(1,)) == STATUS_INVALID_STATE and self.rd(REC + 0x98) == 1, "set_mode stop fail rollback")
        for fail_idx in (1, 2):
            self.reset(); self.state["malloc_fail_at"] = fail_idx
            self.check(self.call_status("_nv031756rm", GPU, GR, CTX, GROUP, 2, 1, stack_args=(1,)) == STATUS_NO_MEMORY and self.rd(REC + 0x98) == 0 and self.trace[-1][0] == "fifo_resume", f"set_mode malloc fail {fail_idx}")
            self._check_allocs_freed(f"set_mode malloc fail {fail_idx}")

        self.reset(); self.state["tpcs"] = 4; self.state["max_subcontexts"] = 2; self.state["force_append"] = 1
        self.check(self.call_status("_nv031756rm", GPU, GR, CTX, GROUP, 1, 1, stack_args=(1,)) == STATUS_OK and (self.rd(REC + 0x94), self.rd(REC + 0x98), self.rb(REC + 0x9C)) == (1, 1, 1), "set_mode all_tpcs happy")
        self.check(self._read_patch_pairs() == [(0x406B2C, 4), (0x406B30, 0xF), (0x406B2C, 8), (0x406B30, 0x03020100), (0x406B2C, 0x10004), (0x406B30, 0xF), (0x406B2C, 0x10008), (0x406B30, 0x03020100), (0x406B2C, 1)], "set_mode pairs")
        self._check_allocs_freed("set_mode frees & resumes", expected_count=2)
        self.check(self.trace[-1][0] == "fifo_resume", "set_mode resumes")

        self.reset(); self.wd(REC + 0x94, 2); self.wq(GR + 0x1160, STUB_ADDRS["GR_1160"]); self.state["gr1160_ret"] = STATUS_INVALID_STATE
        self.state["tpcs"] = 2; self.state["max_subcontexts"] = 1; self.state["force_append"] = 1
        self.check(self.call_status("_nv031756rm", GPU, GR, CTX, GROUP, 1, 1, stack_args=(1,)) == STATUS_OK and ("diag", "_nv046745rm", 0x6D6) in self.trace and self.trace[3] == ("gr1160", GPU, GR, CTX, GROUP, 0, 1, 1, STATUS_INVALID_STATE), "set_mode 2->1 ignores inner err")

        self.reset(); self.wq(REC + 0xB0, 0x5); self.wq(SHARE_NODE + 0x180, SHARE_OBJ + 0x100)
        self.state["share_nodes"] = {0: SHARE_NODE, 2: SHARE_NODE + 0x100}
        self.state["subctx_records"] = {0: ENTRY_REC}; self.state["gr1168_rets"] = [0, STATUS_INVALID_STATE]
        self.check(self.call_status("_nv031756rm", GPU, GR, CTX, GROUP, 2, 1, stack_args=(0,)) == STATUS_INVALID_STATE and self.rd(REC + 0x98) == 0 and ("diag", "_nv046745rm", 0x72D) in self.trace and self.trace[-1][0] == "fifo_resume", "set_mode all_tpcs=0 rollback")
        self.check([t for t in self.trace if t[0] in ("find_share", "subctx_rec", "gr1168")] == [
            ("find_share", 0, SHARE_NODE), ("subctx_rec", 0, ENTRY_REC),
            ("gr1168", GPU, GR, CTX, SHARE_OBJ, 0, 1, 0),
            ("find_share", 2, SHARE_NODE + 0x100), ("subctx_rec", 2, 0),
            ("gr1168", GPU, GR, CTX, SHARE_OBJ + 0x100, 0, 1, STATUS_INVALID_STATE),
        ], f"set_mode all_tpcs=0 gr1168 trace: {self.trace}")

        self.reset(); self.state["tpcs"] = 4; self.state["max_subcontexts"] = 1; self.state["force_append"] = 1; self.wq(DESC + 0x30, 8)
        self.check(self.call_status("_nv031756rm", GPU, GR, CTX, GROUP, 1, 1, stack_args=(1,)) == STATUS_INVALID_POINTER and self.rd(REC + 0x98) == 0 and self.trace[-1][0] == "fifo_resume", "set_mode patch err rollback")
        self._check_allocs_freed("set_mode patch err", expected_count=2)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--binary", type=Path, default=None, help="Path to 580.178.04 nv-kernel.o_binary")
    parser.add_argument("--no-verify", action="store_true", help="Skip SHA-256 verification")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 if the resolved or explicit binary path is missing")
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
    total = TpcPartitionOracle(binary).run_all()
    print(f"OK: {total} TPC partition binary oracle checks passed ({len(ROOTS)} functions)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
