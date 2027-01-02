#!/usr/bin/env python3
"""Unicorn binary oracle for pcie_bif stock 580.178.04 helpers.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code in
Unicorn (reusing `StockOracle` and layout constants from `tools/_stock_oracle.py`)
against Python expectations, with config/BAR0/timer/diagnostic/vtable callees
replaced by fail-closed fixture stubs. It does NOT compile or execute Rust code
and touches no hardware.

Covered stock ELF symbols (19 of 24 symbols referenced by `src/nvidia/src/gpu/pcie_bif.rs`,
all <= 1,283 B and <= 7 external callees, verified uniquely in `.text`):
  - `_nv017105rm` (0x106e50, 1182 B): Pascal/Maxwell link speed & width transition
    (`0x8b8c0`, `0x137450`, `0x8c040`, config `0x88`, 11-attempt retry, rollback).
  - `_nv017282rm` (0x10c3e0,   86 B): clears `0x8c300` bit 4 and tail-calls `_nv017281rm`.
  - `_nv017284rm` (0xb21170,   10 B): `OBJBIF+0x330` stub returning `0x56`.
  - `_nv017286rm` (0x1069a0,  104 B): `NV_XVE_PRIV_MISC_2` (`0x484`) seed `0x13`.
  - `_nv017287rm` (0x10bdf0,  104 B): `NV_XVE_PRIV_MISC_2` (`0x484`) seed `0x11b`.
  - `_nv017290rm` (0x10b140,  116 B): `0x88150` bit 7 toggle gated by `gpu+0x5420` & `_nv017424rm`.
  - `_nv017297rm` (0x10b1c0,  199 B): `0x88150` bit 8 toggle & `bif+0x728` gated by
    `gpu+0x5420`, `_nv017430rm`, and `*_nv029075rm+0x208 -> +0x55`.
  - `_nv017302rm` (0x105530,  249 B): `bif+0x952` gate, `0x484 |= 0x2`, `0x41c |= 0x800000`.
  - `_nv017318rm` (0x1098f0,  173 B): saves config `0x150` bits [8:7], disables via `bif+0x4a0/+0x4a8`.
  - `_nv017323rm` (0x1099a0,   73 B): restores saved bits via `bif+0x4a0/+0x4a8` tail-call.
  - `_nv017584rm` (0x109b00,   65 B): `0x8b940[4:0] = 0x4` (GM107–GM206).
  - `_nv017585rm` (0x10c2c0,   65 B): `0x8b940[4:0] = 0x8` (GP100).
  - `_nv017586rm` (0x10c500,   65 B): `0x8b940[4:0] = 0x2` (GP102–GP104).
  - `_nv017589rm` (0xb1c2d0,   28 B): asserts `0x11e6` and returns `0x56` (GP106–GP108).
  - `_nv017590rm` (0x109b50,  160 B): calls `bif+0x500`, `0x8c384 |= 0xc0000004`, `0x708 |= 0x1`.
  - `_nv017632rm` (0x1063c0, 1283 B): `bifStateLoad` orchestration across HAL slots,
    Extended Tag Enable (`0x7c`/`0x80`), speed selection (`+0x956/+0x955/+0x954`),
    `0x658 |= 0xf00`, `_nv030976rm`, and conditional `bif+0x328/+0x320/+0x718`.
  - `_nv017756rm` (0x10d640,  406 B): link speed setter (`_nv031156rm`, config `0x88`,
    range clamp, `bif+0x9a8` cache, `bif+0x470`, verify readback or `0x40`).
  - `_nv017786rm` (0x109580,   75 B): clears `0x8c2c0[22:20]` only when non-zero.
  - `_nv017821rm` (0x106240,  120 B): Gen3 fuse policy `0xff00001f` -> `0x0` / `0x56` / `0xffff`.

Deferred stock symbols (all > 1,500 B; pinned for existence only, not executed):
  - `_nv005948rm` (0xb19330, 12,023 B): HAL vtable installer (263 `.text` pointer refs).
  - `_nv005949rm` (0xb1dc40, 12,044 B): HAL vtable installer.
  - `_nv017281rm` (0x105ae0,  1,878 B): > 1,500 B; also references `__x86_indirect_thunk_rcx`.
    Hooked when executing `_nv017282rm`.
  - `_nv029001rm` (0x58d340,  2,031 B): > 1,500 B fuse helper.
  - `_nv029005rm` (0x590200,  2,495 B): > 1,500 B fuse helper.

Key `[A]` observations vs `src/nvidia/src/gpu/pcie_bif.rs`:
  - `_nv017105rm`: width-1 encoding (`0x1072bf`) omits `and $0xff8fffff` before `or $0x700000`,
    which is mathematically identical for all 32-bit values since `~0xff8fffff == 0x700000`.
    On rollback (`0x10710e..0x10714b`), stock re-reads `0x8c040` and only masks `0xfff3ffff`
    before ORing the actual-speed rate bits (so bit 0 remains set if previously written).
  - `_nv017589rm` (GP106–GP108 `OBJBIF+0x4f0`) asserts `0x11e6` and returns `0x56`, rather
    than returning `0` silently; `_nv017632rm` discards `bif+0x4f0`'s return value.
  - `_nv017318rm` saves config `0x150[8:7]` to `bif+0x12c8/+0x12c9` and delegates to
    `bif+0x4a0/+0x4a8` (rather than writing `0x88150` directly); on config `0x150` read failure
    it logs `0x1f80000`, asserts `0x1f8`, falls through reading uninitialized stack `[rbp+0xc]`,
    and still returns `0`.
  - `_nv017756rm` logs `0x2531000` and clamps out-of-range targets (`not in 1..=4`) to `0`,
    ignores `bif+0x470`'s return value, and returns `0x40` if post-transition speed != target.
  - `_nv017290rm` and `_nv017297rm` return `0` with no register/HAL access if `gpu+0x5420 != 0`.
  - `_nv017786rm` skips writing `0x8c2c0` when `(val & 0x700000) == 0`.
  - `_nv017302rm` returns `0xffff` with no config reads if `bif+0x952 == 0`.

Every check uses `require()` so `python3`, `python3 -O`, and `python3 -OO` run identically.
No hardware is touched.
"""

from __future__ import annotations

import argparse
import struct
import sys
from pathlib import Path

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

from _binary_path import REFERENCE_580_SHA256, resolve_580_binary, verify_580_binary  # noqa: E402
from _stock_oracle import DATA, OTHER, STACK, STOP, TEXT, StockOracle  # noqa: E402

DESCRIPTION = "Unicorn binary oracle for pcie_bif stock 580.178.04 helpers."

STATUS_OK = 0x00
STATUS_ERR_GENERIC = 0xFFFF
STATUS_NOT_SUPPORTED = 0x40
STATUS_NOT_SUPPORTED_56 = 0x56
STATUS_TIMEOUT = 0x65

PINNED_ROOTS: dict[str, tuple[int, int]] = {
    "_nv017105rm": (0x0106E50, 0x049E),  # 1182 B
    "_nv017282rm": (0x010C3E0, 0x0056),  # 86 B
    "_nv017284rm": (0x0B21170, 0x000A),  # 10 B
    "_nv017286rm": (0x01069A0, 0x0068),  # 104 B
    "_nv017287rm": (0x010BDF0, 0x0068),  # 104 B
    "_nv017290rm": (0x010B140, 0x0074),  # 116 B
    "_nv017297rm": (0x010B1C0, 0x00C7),  # 199 B
    "_nv017302rm": (0x0105530, 0x00F9),  # 249 B
    "_nv017318rm": (0x01098F0, 0x00AD),  # 173 B
    "_nv017323rm": (0x01099A0, 0x0049),  # 73 B
    "_nv017584rm": (0x0109B00, 0x0041),  # 65 B
    "_nv017585rm": (0x010C2C0, 0x0041),  # 65 B
    "_nv017586rm": (0x010C500, 0x0041),  # 65 B
    "_nv017589rm": (0x0B1C2D0, 0x001C),  # 28 B
    "_nv017590rm": (0x0109B50, 0x00A0),  # 160 B
    "_nv017632rm": (0x01063C0, 0x0503),  # 1283 B
    "_nv017756rm": (0x010D640, 0x0196),  # 406 B
    "_nv017786rm": (0x0109580, 0x004B),  # 75 B
    "_nv017821rm": (0x0106240, 0x0078),  # 120 B
}
DEFERRED_PINS: dict[str, tuple[int, int]] = {
    "_nv005948rm": (0x0B19330, 0x2EF7),  # 12023 B
    "_nv005949rm": (0x0B1DC40, 0x2F0C),  # 12044 B
    "_nv029001rm": (0x058D340, 0x07EF),  # 2031 B
    "_nv029005rm": (0x0590200, 0x09BF),  # 2495 B
}
HOOKED_PINS: dict[str, tuple[int, int]] = {
    "_nv017281rm": (0x0105AE0, 0x0756),  # deferred (1878 B); hooked for _nv017282rm
    "_nv017424rm": (0x00F9890, 0x00A1),
    "_nv017430rm": (0x00F9940, 0x00D0),
    "_nv030976rm": (0x0610CF0, 0x021D),
    "_nv031156rm": (0x05DDF00, 0x013A),
    "_nv031447rm": (0x00390B0, 0x0085),
    "_nv046744rm": (0x0B033E0, 0x003B),
    "_nv046745rm": (0x0B03420, 0x000D),
    "_nv047868rm": (0x001A050, 0x0046),
    "_nv047869rm": (0x00195B0, 0x0046),
    "_nv049698rm": (0x0073800, 0x0031),
    "_nv053907rm": (0x05DEE90, 0x005E),
    "_nv053912rm": (0x05DE7B0, 0x01B1),
    "_nv059505rm": (0x05E5150, 0x0161),
    "_nv059509rm": (0x05E4F90, 0x01B8),
}
BSS_PINS: dict[str, tuple[int, int]] = {
    "_nv029075rm": (0x0000008, 0x0008),
}

ROOTS = tuple(PINNED_ROOTS.keys())
HOOKED = tuple(HOOKED_PINS.keys())

GPU = DATA
BIF = DATA + 0x6000
GLOBAL_OBJ = DATA + 0x8000
GLOBAL_FLAGS = DATA + 0x8400
FUSE_OBJ = DATA + 0x8800
OBJ_1E60 = DATA + 0x8C00
OBJ_2058 = DATA + 0x9000
OBJ_2068 = DATA + 0x9400
OBJ_22C8 = DATA + 0x9800
OBJ_11D8 = DATA + 0xAC00

STUB_NAMES = (
    "GPU_CFG_WR",     # gpu+0x208
    "GPU_CFG_RD",     # gpu+0x210
    "FUSE_118",       # fuse+0x118
    "BIF_1E0", "BIF_1E8", "BIF_1F0", "BIF_200", "BIF_278",
    "BIF_2B8", "BIF_320", "BIF_328", "BIF_330", "BIF_468",
    "BIF_470", "BIF_4A0", "BIF_4A8", "BIF_4F0", "BIF_500",
    "BIF_528", "BIF_530", "BIF_558", "BIF_5A8", "BIF_5B0",
    "BIF_600", "BIF_650", "BIF_658", "BIF_690", "BIF_6D0",
    "BIF_6F8", "BIF_718", "BIF_728", "BIF_788",
    "OBJ2058_1E8", "OBJ11D8_108",
)
STUBS = {name: STOP + 0x200 + 0x10 * idx for idx, name in enumerate(STUB_NAMES)}
HOOK_POINTS = tuple((addr, name) for name, addr in STUBS.items())
BIF_SLOTS = {
    0x1E0: "BIF_1E0", 0x1E8: "BIF_1E8", 0x1F0: "BIF_1F0", 0x200: "BIF_200",
    0x278: "BIF_278", 0x2B8: "BIF_2B8", 0x320: "BIF_320", 0x328: "BIF_328",
    0x330: "BIF_330", 0x468: "BIF_468", 0x470: "BIF_470", 0x4A0: "BIF_4A0",
    0x4A8: "BIF_4A8", 0x4F0: "BIF_4F0", 0x500: "BIF_500", 0x528: "BIF_528",
    0x530: "BIF_530", 0x558: "BIF_558", 0x5A8: "BIF_5A8", 0x5B0: "BIF_5B0",
    0x600: "BIF_600", 0x650: "BIF_650", 0x658: "BIF_658", 0x690: "BIF_690",
    0x6D0: "BIF_6D0", 0x6F8: "BIF_6F8", 0x718: "BIF_718", 0x728: "BIF_728",
    0x788: "BIF_788",
}

SEQ_KEYS = (
    "cfg_rd_seq", "poll_seq", "timeout_seq", "fuse_seq",
    "nv17424_seq", "nv17430_seq", "nv31156_seq", "nv31447_seq",
)
DATA_SIZE = 0x20000
RSP_ENTRY, RBP_ENTRY = STACK + 0xFFC8, STACK + 0x8000


def require(cond: bool, detail: str = "") -> None:
    if not cond:
        raise AssertionError(f"FAIL {detail}" if detail else "FAIL oracle check")


def pop_seq(seq: list, label: str):
    if not seq:
        raise RuntimeError(f"exhausted mock sequence: {label}")
    return seq.pop(0)


def _verify_elf(binary_path: Path) -> int:
    """Verify `.symtab`, unique symbol names, section membership, and exact pins. Returns `.bss` index."""
    from elftools.elf.elffile import ELFFile

    with binary_path.open("rb") as stream:
        elf = ELFFile(stream)
        symtab = elf.get_section_by_name(".symtab")
        require(symtab is not None, "missing .symtab")
        text_shndx = elf.get_section_index(".text")
        bss_shndx = elf.get_section_index(".bss")
        require(text_shndx is not None, "missing .text")
        require(bss_shndx is not None and 1 <= bss_shndx <= 0xFE, f"invalid .bss shndx {bss_shndx!r}")
        grouped: dict[str, list] = {}
        for sym in symtab.iter_symbols():
            if sym.name:
                grouped.setdefault(sym.name, []).append(sym)
        for group_label, table, exp_shndx in (
            ("root", PINNED_ROOTS, text_shndx),
            ("deferred", DEFERRED_PINS, text_shndx),
            ("hook", HOOKED_PINS, text_shndx),
            ("bss", BSS_PINS, bss_shndx),
        ):
            for name, (exp_addr, exp_size) in table.items():
                matches = grouped.get(name, [])
                require(len(matches) == 1, f"{group_label} {name}: expected 1 sym, got {len(matches)}")
                sym = matches[0]
                require(sym["st_shndx"] == exp_shndx, f"{group_label} {name}: bad shndx {sym['st_shndx']!r}")
                require(
                    sym["st_value"] == exp_addr and sym["st_size"] == exp_size,
                    f"{group_label} {name}: got ({sym['st_value']:#x}, {sym['st_size']:#x}), "
                    f"expected ({exp_addr:#x}, {exp_size:#x})",
                )
        return bss_shndx


class PcieBifOracle(StockOracle):
    def __init__(self, binary_path: Path, bss_shndx: int) -> None:
        from unicorn import UC_HOOK_CODE, UC_HOOK_MEM_UNMAPPED

        self.bss_shndx = bss_shndx
        self.bss_page = OTHER + (bss_shndx << 24)
        self._bss_mapped = False
        self.entry_counts = {name: 0 for name in ROOTS}
        super().__init__(binary_path, ROOTS, HOOKED, HOOK_POINTS)
        self.cpu.mem_map(self.bss_page, 0x1000)
        self._bss_mapped = True
        self.cpu.hook_add(UC_HOOK_MEM_UNMAPPED, self._on_unmapped)
        for name in ROOTS:
            entry = TEXT + self.by_name[name]["st_value"]
            self.cpu.hook_add(UC_HOOK_CODE, self._make_entry_hook(name), begin=entry, end=entry)
        self.reset_state()

    def _on_unmapped(self, emu, access: int, address: int, size: int, value: int, _u) -> bool:
        try:
            self.state["errors"].append(f"unmapped access={access} addr={address:#x} size={size} val={value:#x}")
            emu.emu_stop()
        except Exception as exc:
            self.state["errors"].append(f"unmapped handler error: {exc}")
            emu.emu_stop()
        return False

    def _make_entry_hook(self, name: str):
        def _hook(emu, _addr, _size, _u) -> None:
            try:
                self.entry_counts[name] += 1
            except Exception as exc:
                self.state["errors"].append(f"entry hook {name}: {exc}")
                emu.emu_stop()
        return _hook

    def reset_state(self) -> None:
        self.cpu.mem_write(DATA, b"\x00" * DATA_SIZE)
        self.cpu.mem_write(STACK, b"\x00" * 0x10000)
        if getattr(self, "_bss_mapped", False):
            self.cpu.mem_write(self.bss_page, b"\x00" * 0x1000)
        self.state = {
            "bar0": {},
            "bar0_reads": [],
            "trace": [],
            "errors": [],
            "wr_status": {},
            "cfg_wr_status": STATUS_OK,
            "cfg_rd_seq": [],
            "poll_seq": [],
            "timeout_seq": [],
            "fuse_seq": [],
            "nv17424_seq": [],
            "nv17430_seq": [],
            "nv31156_seq": [],
            "nv31447_seq": [],
            "nv17281_status": None,
            "bif_ret": {},
        }
        if getattr(self, "_bss_mapped", False):
            self.q(self.bss_page + BSS_PINS["_nv029075rm"][0], GLOBAL_OBJ)
        self.q(GLOBAL_OBJ + 0x208, GLOBAL_FLAGS)
        self.q(GPU + 0x208, STUBS["GPU_CFG_WR"])
        self.q(GPU + 0x210, STUBS["GPU_CFG_RD"])
        self.q(GPU + 0x1E60, OBJ_1E60)
        self.q(GPU + 0x1E78, FUSE_OBJ)
        self.q(GPU + 0x2058, OBJ_2058)
        self.q(GPU + 0x2068, OBJ_2068)
        self.q(GPU + 0x22C8, OBJ_22C8)
        self.q(OBJ_22C8 + 0x11D8, OBJ_11D8)
        self.q(FUSE_OBJ + 0x118, STUBS["FUSE_118"])
        self.q(OBJ_2058 + 0x1E8, STUBS["OBJ2058_1E8"])
        self.q(OBJ_11D8 + 0x108, STUBS["OBJ11D8_108"])
        for off, stub_name in BIF_SLOTS.items():
            self.q(BIF + off, STUBS[stub_name])

    def _read_bar0(self, offset: int) -> int:
        offset &= 0xFFFFFFFF
        if offset not in self.state["bar0"]:
            raise RuntimeError(f"unconfigured BAR0 read at {offset:#x}")
        self.state["bar0_reads"].append(offset)
        return self.state["bar0"][offset] & 0xFFFFFFFF

    def _make_hook(self, name: str):
        def _hook(emu, _addr, _size, _u) -> None:
            try:
                self._dispatch_hook(emu, name)
            except Exception as exc:
                self.state["errors"].append(f"hook {name}: {exc}")
                emu.emu_stop()
        return _hook

    def _dispatch_hook(self, emu, name: str) -> None:
        a0, a1, a2, a3, a4, _a5 = (emu.reg_read(r) for r in self.arg_regs)
        tr = self.state["trace"]
        if name == "_nv053907rm":
            off = a3 & 0xFFFFFFFF
            tr.append(("rd", off))
            self._leave(emu, self._read_bar0(off))
        elif name == "_nv053912rm":
            off, val = a3 & 0xFFFFFFFF, a4 & 0xFFFFFFFF
            self.state["bar0"][off] = val
            tr.append(("wr", off, val))
            self._leave(emu, self.state["wr_status"].get(off, STATUS_OK) & 0xFFFFFFFF)
        elif name == "_nv049698rm":
            off = a1 & 0xFFFFFFFF
            val = pop_seq(self.state["poll_seq"], f"poll_seq({off:#x})") & 0xFFFFFFFF
            tr.append(("poll_rd", off, val))
            self._leave(emu, val)
        elif name == "_nv059509rm":
            tr.append(("timer_set",))
            self._leave(emu, STATUS_OK)
        elif name == "_nv059505rm":
            st = pop_seq(self.state["timeout_seq"], f"timeout_seq({a2:#x})") & 0xFFFFFFFF
            tr.append(("timer_chk", a2 & 0xFFFFFFFF, st))
            self._leave(emu, st)
        elif name == "_nv017281rm":
            st = self.state["nv17281_status"]
            if st is None:
                raise RuntimeError("unconfigured mock: nv17281_status")
            tr.append(("nv17281", a0, a1))
            self._leave(emu, st & 0xFFFFFFFF)
        elif name == "_nv017424rm":
            val = pop_seq(self.state["nv17424_seq"], "nv17424_seq") & 0xFF
            tr.append(("nv17424", val))
            self._leave(emu, val)
        elif name == "_nv017430rm":
            val = pop_seq(self.state["nv17430_seq"], "nv17430_seq") & 0xFF
            tr.append(("nv17430", val))
            self._leave(emu, val)
        elif name == "_nv030976rm":
            tr.append(("nv30976", a1 & 0xFFFFFFFF))
            self._leave(emu, STATUS_OK)
        elif name == "_nv031156rm":
            st = pop_seq(self.state["nv31156_seq"], "nv31156_seq") & 0xFFFFFFFF
            tr.append(("nv31156", a1 & 0xFFFFFFFF, a2 & 0xFFFFFFFF, st))
            self._leave(emu, st)
        elif name == "_nv031447rm":
            val = pop_seq(self.state["nv31447_seq"], "nv31447_seq") & 0xFFFFFFFF
            tr.append(("nv31447", val))
            self._leave(emu, val)
        elif name in ("_nv046744rm", "_nv046745rm"):
            tr.append((name, a0 & 0xFFFFFFFF))
            self._leave(emu, 0)
        elif name in ("_nv047868rm", "_nv047869rm"):
            tr.append((name, a0 & 0xFFFFFFFF, a1 & 0xFFFFFFFF))
            self._leave(emu, 0)
        elif name == "GPU_CFG_RD":
            reg = a1 & 0xFFFFFFFF
            st, val = pop_seq(self.state["cfg_rd_seq"], f"cfg_rd_seq({reg:#x})")
            tr.append(("cfg_rd", reg, st & 0xFFFFFFFF))
            if st == STATUS_OK:
                self.d(a2, val)
            self._leave(emu, st & 0xFFFFFFFF)
        elif name == "GPU_CFG_WR":
            reg, val = a1 & 0xFFFFFFFF, a2 & 0xFFFFFFFF
            tr.append(("cfg_wr", reg, val))
            self._leave(emu, self.state["cfg_wr_status"] & 0xFFFFFFFF)
        elif name == "FUSE_118":
            st, val = pop_seq(self.state["fuse_seq"], f"fuse_seq({a2:#x})")
            tr.append(("fuse_rd", a2 & 0xFFFFFFFF, st & 0xFFFFFFFF))
            if st == STATUS_OK:
                self.d(a3, val)
            self._leave(emu, st & 0xFFFFFFFF)
        elif name in ("BIF_5A8", "BIF_5B0"):
            cur = self.u32(a2)
            tr.append((name.lower(), cur))
            if name == "BIF_5A8" and "bif_5a8_mutate" in self.state:
                self.d(a2, self.state["bif_5a8_mutate"])
            if name == "BIF_5B0" and "bif_5b0_mutate" in self.state:
                self.d(a2, self.state["bif_5b0_mutate"])
            self._leave(emu, self.state["bif_ret"].get(name, STATUS_OK) & 0xFFFFFFFF)
        elif name in ("BIF_468", "BIF_470", "BIF_4A0", "BIF_4A8", "BIF_728", "BIF_328", "OBJ11D8_108"):
            tr.append((name.lower(), a2 & 0xFFFFFFFF))
            self._leave(emu, self.state["bif_ret"].get(name, STATUS_OK) & 0xFFFFFFFF)
        elif name in STUBS:
            tr.append((name.lower(),))
            self._leave(emu, self.state["bif_ret"].get(name, STATUS_OK) & 0xFFFFFFFF)
        else:
            raise RuntimeError(f"unhandled hook {name}")

    def call(self, name: str, *arguments: int) -> int:
        require(len(arguments) <= len(self.arg_regs), f"arity {name}")
        for reg, val in zip(self.arg_regs, arguments, strict=False):
            self.cpu.reg_write(reg, val & 0xFFFFFFFFFFFFFFFF)
        for reg in self.arg_regs[len(arguments):]:
            self.cpu.reg_write(reg, 0)
        self.cpu.reg_write(self._rsp, RSP_ENTRY)
        self.cpu.reg_write(self._rbp, RBP_ENTRY)
        self.cpu.mem_write(RSP_ENTRY, struct.pack("<Q", STOP))
        self.cpu.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=400000)
        require(not self.state["errors"], f"{name} errors: {self.state['errors']!r}")
        rip = self.cpu.reg_read(self._rip)
        require(rip == STOP, f"{name} did not return to STOP (rip={rip:#x})")
        require(self.cpu.reg_read(self._rsp) == RSP_ENTRY + 8, f"{name} RSP unbalanced")
        require(self.cpu.reg_read(self._rbp) == RBP_ENTRY, f"{name} RBP unbalanced")
        for key in SEQ_KEYS:
            require(not self.state[key], f"{name} undrained {key}: {self.state[key]!r}")
        return self.cpu.reg_read(self._rax) & 0xFFFFFFFF

    def assert_entered(self) -> None:
        for name in ROOTS:
            require(self.entry_counts[name] > 0, f"root {name} never entered")


def run_checks(o: PcieBifOracle) -> int:
    passed = 0

    def ok(name: str, cond: bool, detail: str = "") -> None:
        nonlocal passed
        require(cond, f"{name} ({detail})" if detail else name)
        passed += 1

    def raises(name: str, exc: type[BaseException], fn) -> None:
        try:
            fn()
        except exc:
            ok(name, True)
            return
        ok(name, False, f"expected {exc.__name__}")

    # Negative self-probes: require() survives -O/-OO; exhausted mock and unconfigured BAR0 fail closed.
    raises("require_not_stripped", AssertionError, lambda: require(False, "probe"))
    raises("pop_seq_fails_closed", RuntimeError, lambda: pop_seq([], "probe"))
    o.reset_state()
    raises("unconfigured_bar0_fails_closed", RuntimeError, lambda: o._read_bar0(0x8B940))

    # 1. _nv017284rm & _nv017589rm stubs.
    o.reset_state()
    ok("nv17284_returns_56", o.call("_nv017284rm", GPU, BIF) == STATUS_NOT_SUPPORTED_56 and not o.state["trace"])
    o.reset_state()
    ok(
        "nv17589_asserts_11e6_returns_56",
        o.call("_nv017589rm", GPU, BIF) == STATUS_NOT_SUPPORTED_56
        and o.state["trace"] == [("_nv046744rm", 0x11E6)],
    )

    # 2. _nv017584rm / _nv017585rm / _nv017586rm (0x8b940[4:0] RMW + status propagation).
    for sym, bits in (("_nv017584rm", 0x4), ("_nv017585rm", 0x8), ("_nv017586rm", 0x2)):
        o.reset_state()
        o.state["bar0"][0x8B940] = 0xA5A5001F
        o.state["wr_status"][0x8B940] = 0x23
        rc = o.call(sym, GPU, BIF)
        ok(
            f"{sym}_rmw_and_status",
            rc == 0x23
            and o.state["bar0_reads"] == [0x8B940]
            and o.state["trace"] == [("rd", 0x8B940), ("wr", 0x8B940, 0xA5A50000 | bits)],
        )

    # 3. _nv017590rm: bif+0x500, 0x8c384 |= 0xc0000004, config 0x708 |= 0x1, always returns 0.
    o.reset_state()
    o.state["bar0"][0x8C384] = 0x00100002
    o.state["cfg_rd_seq"] = [(STATUS_OK, 0x00000040)]
    o.state["cfg_wr_status"] = 0x33
    rc = o.call("_nv017590rm", GPU, BIF)
    ok(
        "nv17590_sequence_returns_zero",
        rc == STATUS_OK
        and o.state["bar0_reads"] == [0x8C384]
        and o.state["trace"] == [
            ("bif_500",), ("rd", 0x8C384), ("wr", 0x8C384, 0xC0100006),
            ("cfg_rd", 0x708, STATUS_OK), ("cfg_wr", 0x708, 0x41),
        ],
    )

    # 4. _nv017282rm: clears 0x8c300 bit 4, tail-calls _nv017281rm propagating status.
    o.reset_state()
    o.state["bar0"][0x8C300] = 0xDEADBFFF
    o.state["nv17281_status"] = 0x42
    rc = o.call("_nv017282rm", GPU, BIF)
    ok(
        "nv17282_clears_bit4_tailcalls_17281",
        rc == 0x42
        and o.state["bar0_reads"] == [0x8C300]
        and o.state["trace"] == [("rd", 0x8C300), ("wr", 0x8C300, 0xDEADBFEF), ("nv17281", GPU, BIF)],
    )

    # 5. _nv017786rm: writes 0x8c2c0 & ~0x700000 only when bits [22:20] non-zero.
    o.reset_state()
    o.state["bar0"][0x8C2C0] = 0xAA0FFF01
    ok(
        "nv17786_skips_write_when_zero",
        o.call("_nv017786rm", GPU, BIF) == STATUS_OK
        and o.state["bar0_reads"] == [0x8C2C0]
        and o.state["trace"] == [("rd", 0x8C2C0)],
    )
    o.reset_state()
    o.state["bar0"][0x8C2C0] = 0xAA5FFF01
    o.state["wr_status"][0x8C2C0] = 0x77
    ok(
        "nv17786_clears_bits_returns_zero",
        o.call("_nv017786rm", GPU, BIF) == STATUS_OK
        and o.state["bar0_reads"] == [0x8C2C0]
        and o.state["trace"] == [("rd", 0x8C2C0), ("wr", 0x8C2C0, 0xAA0FFF01)],
    )

    # 6. _nv017286rm (0x13) and _nv017287rm (0x11b) via bif+0x5a8, bif+0x5b0, config 0x484.
    for sym, seed, mutated in (("_nv017286rm", 0x13, 0x17), ("_nv017287rm", 0x11B, 0x11F)):
        o.reset_state()
        o.state["bif_5a8_mutate"] = mutated
        o.state["bif_5b0_mutate"] = mutated | 0x40
        o.state["cfg_wr_status"] = 0x29
        rc = o.call(sym, GPU, BIF)
        ok(
            f"{sym}_seed_and_propagate",
            rc == 0x29
            and o.state["trace"] == [("bif_5a8", seed), ("bif_5b0", mutated), ("cfg_wr", 0x484, mutated | 0x40)],
        )

    # 7. _nv017290rm (0x88150 bit 7).
    o.reset_state()
    o.cpu.mem_write(GPU + 0x5420, b"\x01")
    ok("nv17290_gated_by_5420", o.call("_nv017290rm", GPU, BIF, 1) == STATUS_OK and not o.state["trace"])
    for label, en, c_seq, init, exp_wr in (
        ("enable_sets_bit7", 1, [], 0xAA00, 0xAA80),
        ("disable_override_sets_bit7", 0, [1], 0xAA00, 0xAA80),
        ("disable_clears_bit7_keeps_hi", 0, [0], 0xAABBFF, 0xAABB7F),
    ):
        o.reset_state()
        o.state["bar0"][0x88150] = init
        o.state["nv17424_seq"] = list(c_seq)
        rc = o.call("_nv017290rm", GPU, BIF, en)
        exp_tr = ([("nv17424", c_seq[0])] if c_seq else []) + [("rd", 0x88150), ("wr", 0x88150, exp_wr)]
        ok(f"nv17290_{label}", rc == STATUS_OK and o.state["bar0_reads"] == [0x88150] and o.state["trace"] == exp_tr)

    # 8. _nv017297rm (0x88150 bit 8 + bif+0x728).
    o.reset_state()
    o.cpu.mem_write(GPU + 0x5420, b"\x01")
    ok("nv17297_gated_by_5420", o.call("_nv017297rm", GPU, BIF, 1) == STATUS_OK and not o.state["trace"])
    for label, en, c_seq, flag55, init, exp_728, exp_wr in (
        ("enable_sets_bit8", 1, [], 1, 0x10020, 1, 0x10120),
        ("disable_override_17430_sets", 0, [1], 1, 0x10020, 1, 0x10120),
        ("disable_flag55_zero_sets", 0, [0], 0, 0x10020, 1, 0x10120),
        ("disable_clears_bit8", 0, [0], 1, 0x10120, 0, 0x10020),
    ):
        o.reset_state()
        o.cpu.mem_write(GLOBAL_FLAGS + 0x55, bytes([flag55]))
        o.state["bar0"][0x88150] = init
        o.state["nv17430_seq"] = list(c_seq)
        rc = o.call("_nv017297rm", GPU, BIF, en)
        exp_tr = ([("nv17430", c_seq[0])] if c_seq else []) + [
            ("bif_728", exp_728), ("rd", 0x88150), ("wr", 0x88150, exp_wr),
        ]
        ok(f"nv17297_{label}", rc == STATUS_OK and o.state["bar0_reads"] == [0x88150] and o.state["trace"] == exp_tr)

    # 9. _nv017302rm: bif+0x952 gate, 0x484 |= 0x2, 0x41c |= 0x800000.
    o.reset_state()
    ok("nv17302_disabled_returns_ffff", o.call("_nv017302rm", GPU, BIF) == STATUS_ERR_GENERIC and not o.state["trace"])
    o.reset_state()
    o.cpu.mem_write(BIF + 0x952, b"\x01")
    o.state["cfg_rd_seq"] = [(STATUS_OK, 0x10), (STATUS_OK, 0x20)]
    ok(
        "nv17302_enabled_updates_both",
        o.call("_nv017302rm", GPU, BIF) == STATUS_OK
        and o.state["trace"] == [
            ("cfg_rd", 0x484, STATUS_OK), ("cfg_wr", 0x484, 0x12),
            ("cfg_rd", 0x41C, STATUS_OK), ("cfg_wr", 0x41C, 0x800020),
        ],
    )
    o.reset_state()
    o.cpu.mem_write(BIF + 0x952, b"\x01")
    o.state["cfg_rd_seq"] = [(0x55, 0)]
    ok(
        "nv17302_484_err_logs_1f8",
        o.call("_nv017302rm", GPU, BIF) == 0x55
        and o.state["trace"] == [("cfg_rd", 0x484, 0x55), ("_nv047869rm", 0xE52F50A, 0x1F80000)],
    )
    o.reset_state()
    o.cpu.mem_write(BIF + 0x952, b"\x01")
    o.state["cfg_rd_seq"] = [(STATUS_OK, 0x10), (0x57, 0)]
    ok(
        "nv17302_41c_err_logs_204",
        o.call("_nv017302rm", GPU, BIF) == 0x57
        and o.state["trace"] == [
            ("cfg_rd", 0x484, STATUS_OK), ("cfg_wr", 0x484, 0x12),
            ("cfg_rd", 0x41C, 0x57), ("_nv047869rm", 0xE52F50A, 0x2040000),
        ],
    )

    # 10. _nv017318rm & _nv017323rm (save/restore config 0x150 bits [8:7]).
    o.reset_state()
    o.state["cfg_rd_seq"] = [(STATUS_OK, 0x80)]  # asymmetric: bit 7 set, bit 8 clear
    rc = o.call("_nv017318rm", GPU, BIF)
    ok(
        "nv17318_saves_bits_and_disables",
        rc == STATUS_OK and o.u8(BIF + 0x12C8) == 1 and o.u8(BIF + 0x12C9) == 0
        and o.state["trace"] == [("cfg_rd", 0x150, STATUS_OK), ("bif_4a0", 1), ("bif_4a8", 1)],
    )
    o.reset_state()
    o.cpu.mem_write(BIF + 0x12C8, b"\x01")
    o.cpu.mem_write(BIF + 0x12C9, b"\x00")
    o.state["bif_ret"]["BIF_4A8"] = 0x31
    ok(
        "nv17323_restores_and_tailcalls_4a8",
        o.call("_nv017323rm", GPU, BIF) == 0x31
        and o.state["trace"] == [("bif_4a0", 1), ("bif_4a8", 0)],
    )
    o.reset_state()
    o.d(RBP_ENTRY - 4, 0x100)  # uninitialized stack slot [rbp+0xc] after `sub $0x10, %rbp`
    o.state["cfg_rd_seq"] = [(STATUS_ERR_GENERIC, 0)]
    ok(
        "nv17318_cfg_err_reads_uninit_stack_returns_zero",
        o.call("_nv017318rm", GPU, BIF) == STATUS_OK
        and o.u8(BIF + 0x12C8) == 0 and o.u8(BIF + 0x12C9) == 1
        and o.state["trace"] == [
            ("cfg_rd", 0x150, STATUS_ERR_GENERIC),
            ("_nv047869rm", 0xE522A98, 0x1F80000), ("_nv046745rm", 0x1F8),
            ("bif_4a0", 1), ("bif_4a8", 1),
        ],
    )

    # 11. _nv017821rm: Gen3 fuse policy 0xff00001f.
    for label, f_res, exp_rc, exp_logs in (
        ("allowed", (STATUS_OK, 0), STATUS_OK, []),
        ("disabled_56", (STATUS_OK, 1), STATUS_NOT_SUPPORTED_56, []),
        ("err_ffff", (0x1F, 0), STATUS_ERR_GENERIC, [("_nv047869rm", 0xE59ECB0, 0x1C80000), ("_nv047869rm", 0xE59ECB0, 0x1C90000)]),
    ):
        o.reset_state()
        o.state["fuse_seq"] = [f_res]
        ok(
            f"nv17821_{label}",
            o.call("_nv017821rm", GPU, BIF) == exp_rc
            and o.state["trace"] == [("fuse_rd", 0xFF00001F, f_res[0])] + exp_logs,
        )

    # 12. _nv017756rm: link speed setter.
    o.reset_state()
    o.d(BIF + 0x9A8, 0xBEEF)
    o.state["nv31156_seq"] = [0x44]
    ok(
        "nv17756_nv31156_fail_preserves_cache",
        o.call("_nv017756rm", GPU, BIF, 3) == 0x44
        and o.u32(BIF + 0x9A8) == 0xBEEF
        and o.state["trace"] == [("nv31156", 0, 0, 0x44)],
    )
    o.reset_state()
    o.d(BIF + 0x9A8, 0xBEEF)
    o.state["nv31156_seq"] = [STATUS_OK]
    o.state["cfg_rd_seq"] = [(0x1F, 0)]
    ok(
        "nv17756_cfg_88_fail_preserves_cache",
        o.call("_nv017756rm", GPU, BIF, 3) == STATUS_ERR_GENERIC
        and o.u32(BIF + 0x9A8) == 0xBEEF
        and o.state["trace"] == [
            ("nv31156", 0, 0, STATUS_OK), ("cfg_rd", 0x88, 0x1F),
            ("_nv047869rm", 0xEE3CEE1, 0x24A0000), ("_nv046745rm", 0x24A),
        ],
    )
    o.reset_state()
    o.d(BIF + 0x9A8, 1)
    o.state["nv31156_seq"] = [STATUS_OK]
    o.state["cfg_rd_seq"] = [(STATUS_OK, 0x00030000)]
    ok(
        "nv17756_already_at_target_updates_cache",
        o.call("_nv017756rm", GPU, BIF, 3) == STATUS_OK
        and o.u32(BIF + 0x9A8) == 3
        and o.state["trace"] == [
            ("nv31156", 0, 0, STATUS_OK), ("cfg_rd", 0x88, STATUS_OK),
            ("_nv047869rm", 0xEE3CEE1, 0x25D0000),
        ],
    )
    o.reset_state()
    o.d(BIF + 0x9A8, 1)
    o.state["nv31156_seq"] = [STATUS_OK]
    o.state["cfg_rd_seq"] = [(STATUS_OK, 0x00010000), (STATUS_OK, 0x00030000)]
    o.state["bif_ret"]["BIF_470"] = 0x55  # ignored by stock
    ok(
        "nv17756_transition_ok_ignores_470_ret",
        o.call("_nv017756rm", GPU, BIF, 3) == STATUS_OK
        and o.u32(BIF + 0x9A8) == 3
        and o.state["trace"] == [
            ("nv31156", 0, 0, STATUS_OK), ("cfg_rd", 0x88, STATUS_OK),
            ("bif_470", 3), ("cfg_rd", 0x88, STATUS_OK),
        ],
    )
    o.reset_state()
    o.d(BIF + 0x9A8, 1)
    o.state["nv31156_seq"] = [STATUS_OK]
    o.state["cfg_rd_seq"] = [(STATUS_OK, 0x00010000), (STATUS_OK, 0x00020000)]
    ok(
        "nv17756_transition_mismatch_returns_40",
        o.call("_nv017756rm", GPU, BIF, 3) == STATUS_NOT_SUPPORTED
        and o.u32(BIF + 0x9A8) == 2
        and o.state["trace"] == [
            ("nv31156", 0, 0, STATUS_OK), ("cfg_rd", 0x88, STATUS_OK),
            ("bif_470", 3), ("cfg_rd", 0x88, STATUS_OK),
        ],
    )
    o.reset_state()
    o.d(BIF + 0x9A8, 0)
    o.state["nv31156_seq"] = [STATUS_OK]
    o.state["cfg_rd_seq"] = [(STATUS_OK, 0x00010000), (STATUS_OK, 0x00000000)]
    ok(
        "nv17756_clamps_out_of_range_to_zero",
        o.call("_nv017756rm", GPU, BIF, 5) == STATUS_OK
        and o.u32(BIF + 0x9A8) == 0
        and o.state["trace"] == [
            ("nv31156", 0, 0, STATUS_OK), ("cfg_rd", 0x88, STATUS_OK),
            ("_nv047869rm", 0xEE3CEE1, 0x2531000),
            ("bif_470", 0), ("cfg_rd", 0x88, STATUS_OK),
        ],
    )
    o.reset_state()
    o.d(BIF + 0x9A8, 0)
    o.state["nv31156_seq"] = [STATUS_OK]
    o.state["cfg_rd_seq"] = [(STATUS_OK, 0x00010000), (STATUS_OK, 0x00040000)]
    ok(
        "nv17756_target_4_boundary_ok",
        o.call("_nv017756rm", GPU, BIF, 4) == STATUS_OK
        and o.u32(BIF + 0x9A8) == 4
        and o.state["trace"] == [
            ("nv31156", 0, 0, STATUS_OK), ("cfg_rd", 0x88, STATUS_OK),
            ("bif_470", 4), ("cfg_rd", 0x88, STATUS_OK),
        ],
    )
    o.reset_state()
    o.d(BIF + 0x9A8, 0)
    o.state["nv31156_seq"] = [STATUS_OK]
    o.state["cfg_rd_seq"] = [(STATUS_OK, 0x00010000), (0x1F, 0)]
    ok(
        "nv17756_second_cfg_88_fail_preserves_cache",
        o.call("_nv017756rm", GPU, BIF, 3) == STATUS_ERR_GENERIC
        and o.u32(BIF + 0x9A8) == 0
        and o.state["trace"] == [
            ("nv31156", 0, 0, STATUS_OK), ("cfg_rd", 0x88, STATUS_OK),
            ("bif_470", 3), ("cfg_rd", 0x88, 0x1F),
            ("_nv047869rm", 0xEE3CEE1, 0x2720000), ("_nv046745rm", 0x272),
        ],
    )

    # 13. _nv017105rm: link speed & width transition.
    for label, spd, flags in (
        ("speed_0", 0, (1, 1)), ("speed_4", 4, (1, 1)),
        ("gen2_disabled", 2, (0, 1)), ("gen3_disabled", 3, (1, 0)),
    ):
        o.reset_state()
        o.cpu.mem_write(BIF + 0x954, bytes(flags))
        ok(f"nv17105_gate_{label}", o.call("_nv017105rm", GPU, BIF, spd) == STATUS_OK and not o.state["trace"])

    # Gen3 success with gpu+0x4de5=1 (writes 0x137450=3) and x16 width (0 -> 0x000000).
    o.reset_state()
    o.cpu.mem_write(BIF + 0x954, b"\x01\x01")
    o.cpu.mem_write(GPU + 0x4DE5, b"\x01")
    o.state["bar0"] = {0x8B8C0: 0x10, 0x8C040: 0x007C0000}
    o.state["cfg_rd_seq"] = [(STATUS_OK, 0x01000000), (STATUS_OK, 0x00030000)]
    o.state["timeout_seq"] = [STATUS_OK, STATUS_OK, STATUS_OK, STATUS_OK]
    o.state["poll_seq"] = [0x00000000]
    rc = o.call("_nv017105rm", GPU, BIF, 3)
    ok(
        "nv17105_gen3_x16_ok",
        rc == STATUS_OK
        and o.state["bar0_reads"] == [0x8B8C0, 0x8C040, 0x8C040]
        and o.state["trace"] == [
            ("bif_528",), ("rd", 0x8B8C0), ("wr", 0x8B8C0, 0x14),
            ("wr", 0x137450, 0x3), ("timer_set",),
            ("timer_chk", 0x4FC, STATUS_OK), ("rd", 0x8C040),
            ("cfg_rd", 0x88, STATUS_OK),
            ("wr", 0x8C040, 0x0), ("rd", 0x8C040), ("timer_chk", 0x549, STATUS_OK),
            ("timer_set",), ("wr", 0x8C040, 0x1),
            ("timer_chk", 0x55B, STATUS_OK), ("poll_rd", 0x8C040, 0x0),
            ("cfg_rd", 0x88, STATUS_OK), ("timer_chk", 0x57F, STATUS_OK),
            ("wr", 0x8B8C0, 0x10), ("bif_530",),
        ],
    )

    # Width encoding matrix (widths 2, 4, 8 clear 0xff8fffff first; width 1 ORs 0x700000,
    # which is bit-equivalent since ~0xff8fffff == 0x700000).
    for width, init_cya, exp_cya in (
        (1, 0x001C0000, 0x00700000),
        (2, 0x007C0000, 0x00600000),
        (4, 0x007C0000, 0x00500000),
        (8, 0x007C0000, 0x00400000),
    ):
        o.reset_state()
        o.cpu.mem_write(BIF + 0x954, b"\x01\x01")
        o.state["bar0"] = {0x8B8C0: 0x10, 0x8C040: init_cya}
        o.state["cfg_rd_seq"] = [(STATUS_OK, width << 20), (STATUS_OK, 0x00030000)]
        o.state["timeout_seq"] = [STATUS_OK, STATUS_OK, STATUS_OK, STATUS_OK]
        o.state["poll_seq"] = [exp_cya]
        rc = o.call("_nv017105rm", GPU, BIF, 3)
        ok(
            f"nv17105_width_{width}_encoding",
            rc == STATUS_OK
            and o.state["bar0_reads"] == [0x8B8C0, 0x8C040, 0x8C040]
            and o.state["trace"] == [
                ("bif_528",), ("rd", 0x8B8C0), ("wr", 0x8B8C0, 0x14),
                ("timer_set",), ("timer_chk", 0x4FC, STATUS_OK), ("rd", 0x8C040),
                ("cfg_rd", 0x88, STATUS_OK), ("wr", 0x8C040, exp_cya),
                ("rd", 0x8C040), ("timer_chk", 0x549, STATUS_OK), ("timer_set",),
                ("wr", 0x8C040, exp_cya | 0x1), ("timer_chk", 0x55B, STATUS_OK),
                ("poll_rd", 0x8C040, exp_cya), ("cfg_rd", 0x88, STATUS_OK),
                ("timer_chk", 0x57F, STATUS_OK), ("wr", 0x8B8C0, 0x10), ("bif_530",),
            ],
        )

    # Gen2/Gen1 forward speed encodings (0x40000 / 0x80000).
    for spd, exp_cya in ((2, 0x40000), (1, 0x80000)):
        o.reset_state()
        o.cpu.mem_write(BIF + 0x954, b"\x01\x00")
        o.state["bar0"] = {0x8B8C0: 0x10, 0x8C040: 0x000C0000}
        o.state["cfg_rd_seq"] = [(STATUS_OK, 16 << 20), (STATUS_OK, spd << 16)]
        o.state["timeout_seq"] = [STATUS_OK, STATUS_OK, STATUS_OK, STATUS_OK]
        o.state["poll_seq"] = [exp_cya]
        rc = o.call("_nv017105rm", GPU, BIF, spd)
        ok(
            f"nv17105_gen{spd}_forward_ok",
            rc == STATUS_OK
            and ("wr", 0x8C040, exp_cya) in o.state["trace"]
            and not any(e[0] == "wr" and e[1] == 0x137450 for e in o.state["trace"]),
        )

    # Retry loop: attempt 1 sees poll_rd=0xffffffff (non-timeout retry) then 0x88=0xffffffff;
    # attempt 2 succeeds at Gen3.
    o.reset_state()
    o.cpu.mem_write(BIF + 0x954, b"\x01\x01")
    o.state["bar0"] = {0x8B8C0: 0x10, 0x8C040: 0x0}
    o.state["cfg_rd_seq"] = [(STATUS_OK, 16 << 20), (STATUS_OK, 0xFFFFFFFF), (STATUS_OK, 0x00030000)]
    o.state["timeout_seq"] = [STATUS_OK, STATUS_OK, STATUS_OK, STATUS_OK, STATUS_OK, STATUS_OK, STATUS_OK]
    o.state["poll_seq"] = [0xFFFFFFFF, 0x00000000, 0x00000000]
    ok(
        "nv17105_retry_recovers_on_attempt_2",
        o.call("_nv017105rm", GPU, BIF, 3) == STATUS_OK
        and o.state["trace"].count(("cfg_rd", 0x88, STATUS_OK)) == 3
        and o.state["trace"].count(("poll_rd", 0x8C040, 0x0)) == 2,
    )

    # Timeout rollback: actual=2 re-encodes 0x40000 (bit 0 preserved from pre-rollback trigger
    # write in BAR0 mock), increments bif+0x9ac, restores 0x8b8c0, returns 0xffff.
    o.reset_state()
    o.cpu.mem_write(BIF + 0x954, b"\x01\x01")
    o.d(BIF + 0x9AC, 4)
    o.state["bar0"] = {0x8B8C0: 0x10, 0x8C040: 0x0}
    o.state["cfg_rd_seq"] = [(STATUS_OK, 16 << 20), (STATUS_OK, 0x00020000)]
    o.state["timeout_seq"] = [STATUS_OK, STATUS_OK, STATUS_TIMEOUT, STATUS_TIMEOUT]
    o.state["poll_seq"] = [0xFFFFFFFF]
    rc = o.call("_nv017105rm", GPU, BIF, 3)
    ok(
        "nv17105_timeout_rollback_gen2",
        rc == STATUS_ERR_GENERIC
        and o.u32(BIF + 0x9AC) == 5
        and o.state["bar0_reads"] == [0x8B8C0, 0x8C040, 0x8C040, 0x8C040]
        and o.state["trace"] == [
            ("bif_528",), ("rd", 0x8B8C0), ("wr", 0x8B8C0, 0x14), ("timer_set",),
            ("timer_chk", 0x4FC, STATUS_OK), ("rd", 0x8C040), ("cfg_rd", 0x88, STATUS_OK),
            ("wr", 0x8C040, 0x0), ("rd", 0x8C040), ("timer_chk", 0x549, STATUS_OK),
            ("timer_set",), ("wr", 0x8C040, 0x1), ("timer_chk", 0x55B, STATUS_TIMEOUT),
            ("poll_rd", 0x8C040, 0xFFFFFFFF),
            ("_nv047869rm", 0xE59ECB0, 0x5681000), ("_nv047869rm", 0xE59ECB0, 0x56B0000),
            ("_nv046745rm", 0x56B), ("cfg_rd", 0x88, STATUS_OK), ("timer_chk", 0x57F, STATUS_TIMEOUT),
            ("rd", 0x8C040), ("wr", 0x8C040, 0x40001),
            ("_nv047869rm", 0xE59ECB0, 0x5A21100), ("_nv047869rm", 0xE59ECB0, 0x5A50000),
            ("_nv046745rm", 0x5A5), ("wr", 0x8B8C0, 0x10), ("bif_530",),
        ],
    )

    # Non-0xffffffff poll timeout logs 0x56f0000/0x56f; rollback actual=1 re-encodes 0x80000.
    o.reset_state()
    o.cpu.mem_write(BIF + 0x954, b"\x01\x01")
    o.state["bar0"] = {0x8B8C0: 0x10, 0x8C040: 0x0}
    o.state["cfg_rd_seq"] = [(STATUS_OK, 16 << 20), (STATUS_OK, 0x00010000)]
    o.state["timeout_seq"] = [STATUS_OK, STATUS_OK, STATUS_TIMEOUT, STATUS_TIMEOUT]
    o.state["poll_seq"] = [0x0000001F]
    ok(
        "nv17105_poll_timeout_56f_rollback_gen1",
        o.call("_nv017105rm", GPU, BIF, 3) == STATUS_ERR_GENERIC
        and ("_nv047869rm", 0xE59ECB0, 0x56F0000) in o.state["trace"]
        and ("_nv046745rm", 0x56F) in o.state["trace"]
        and ("wr", 0x8C040, 0x80001) in o.state["trace"],
    )

    # Non-timeout retry exhaustion: 11 failed attempts (all timer checks OK) hit the exact
    # retry ceiling, roll back 0x8c040 to actual speed (Gen2), increment bif+0x9ac, and return 0xffff.
    o.reset_state()
    o.cpu.mem_write(BIF + 0x954, b"\x01\x01")
    o.d(BIF + 0x9AC, 4)
    o.state["bar0"] = {0x8B8C0: 0x10, 0x8C040: 0x0}
    o.state["cfg_rd_seq"] = [(STATUS_OK, 16 << 20)] + [(STATUS_OK, 0x00020000)] * 11
    o.state["timeout_seq"] = [STATUS_OK] * 24
    o.state["poll_seq"] = [0x00000000] * 11
    rc = o.call("_nv017105rm", GPU, BIF, 3)
    tr = o.state["trace"]
    ok(
        "nv17105_retry_exhausted_after_11_attempts",
        rc == STATUS_ERR_GENERIC
        and o.u32(BIF + 0x9AC) == 5
        and o.state["bar0_reads"] == [0x8B8C0, 0x8C040, 0x8C040, 0x8C040]
        and tr.count(("cfg_rd", 0x88, STATUS_OK)) == 12
        and tr.count(("poll_rd", 0x8C040, 0x0)) == 11
        and tr.count(("wr", 0x8C040, 0x1)) == 11
        and tr.count(("timer_chk", 0x55B, STATUS_OK)) == 11
        and tr.count(("timer_chk", 0x57F, STATUS_OK)) == 11
        and not any(e[0] == "timer_chk" and e[2] != STATUS_OK for e in tr)
        and tr[-7:] == [
            ("rd", 0x8C040), ("wr", 0x8C040, 0x40001),
            ("_nv047869rm", 0xE59ECB0, 0x5A21100), ("_nv047869rm", 0xE59ECB0, 0x5A50000),
            ("_nv046745rm", 0x5A5), ("wr", 0x8B8C0, 0x10), ("bif_530",),
        ],
    )

    # 14. _nv017632rm (bifStateLoad): speed selection, Extended Tag Enable, conditional hooks, error path.
    o.reset_state()
    o.q(GPU + 0x2068, 0)
    o.q(GPU + 0x2058, 0)
    o.cpu.mem_write(BIF + 0x954, b"\x01\x01\x01")  # +0x956 => Gen4
    o.cpu.mem_write(BIF + 0x96A, b"\x01")
    o.cpu.mem_write(BIF + 0x973, b"\x01")
    o.cpu.mem_write(BIF + 0x977, b"\x01")
    o.cpu.mem_write(GPU + 0x916, b"\x01")
    o.cpu.mem_write(OBJ_1E60 + 0x4D, b"\x01")
    o.state["bif_ret"]["BIF_4F0"] = STATUS_NOT_SUPPORTED_56  # stock discards bif+0x4f0's return value
    o.state["cfg_rd_seq"] = [(STATUS_OK, 0x20), (STATUS_OK, 0x0002), (STATUS_OK, 0x0040)]
    o.state["nv17424_seq"] = [1]
    o.state["nv17430_seq"] = [1]
    rc = o.call("_nv017632rm", GPU, BIF, 0x4)
    ok(
        "nv17632_full_gen4_exttag_path",
        rc == STATUS_OK
        and o.u8(BIF + 0x95E) == 1 and o.u8(BIF + 0x969) == 1 and o.u8(BIF + 0x96A) == 0
        and o.state["trace"] == [
            ("bif_2b8",), ("bif_4f0",), ("bif_1f0",), ("bif_200",), ("bif_330",), ("bif_600",),
            ("cfg_rd", 0x7C, STATUS_OK), ("cfg_rd", 0x80, STATUS_OK), ("cfg_wr", 0x80, 0x102),
            ("nv17424", 1), ("bif_4a0", 1), ("nv17430", 1), ("bif_4a8", 1),
            ("bif_788",), ("bif_468", 4), ("bif_328", 1), ("bif_278",), ("bif_320",),
            ("nv30976", 0), ("obj11d8_108", 0), ("bif_558",), ("bif_690",), ("bif_1e0",),
            ("cfg_rd", 0x658, STATUS_OK), ("cfg_wr", 0x658, 0xF40),
            ("nv30976", 0x8B000), ("bif_1e8",), ("bif_650",), ("bif_658",),
            ("bif_4a8", 0), ("bif_6d0",), ("bif_6f8",), ("bif_718",),
        ],
    )

    # Config 0x7c and 0x80 read failures return 0xffff without touching bif+0x468.
    o.reset_state()
    o.state["cfg_rd_seq"] = [(0x1F, 0)]
    ok(
        "nv17632_cfg_7c_err_returns_ffff",
        o.call("_nv017632rm", GPU, BIF, 0) == STATUS_ERR_GENERIC
        and [e for e in o.state["trace"] if e[0] == "cfg_rd"] == [("cfg_rd", 0x7C, 0x1F)]
        and not any(e[0] == "cfg_wr" or e[0] == "bif_468" for e in o.state["trace"])
        and o.state["trace"][-2:] == [("_nv047869rm", 0xE59ECB0, 0x1F70000), ("_nv047869rm", 0xE59ECB0, 0x2F00000)],
    )
    o.reset_state()
    o.state["cfg_rd_seq"] = [(STATUS_OK, 0x20), (0x1F, 0)]
    ok(
        "nv17632_cfg_80_err_returns_ffff",
        o.call("_nv017632rm", GPU, BIF, 0) == STATUS_ERR_GENERIC
        and [e for e in o.state["trace"] if e[0] == "cfg_rd"] == [("cfg_rd", 0x7C, STATUS_OK), ("cfg_rd", 0x80, 0x1F)]
        and not any(e[0] == "cfg_wr" or e[0] == "bif_468" for e in o.state["trace"])
        and o.state["trace"][-2:] == [("_nv047869rm", 0xE59ECB0, 0x2000000), ("_nv047869rm", 0xE59ECB0, 0x2F00000)],
    )

    # Speed precedence matrix (+0x956 > +0x955 > +0x954 > 1), OBJ_2068 skip, bif+0x2b8/0x788 logs,
    # global_flags+0x58 override, global_flags+0x4e/_nv031447rm/gpu+0x947 paths.
    for label, flags, skip_2068, g4e, nv31447, exp_468, exp_328 in (
        ("gen4_only", (0, 0, 1), False, 0, None, [("bif_468", 4)], 0),
        ("gen4_beats_gen2", (1, 0, 1), False, 0, None, [("bif_468", 4)], 0),
        ("gen3_beats_gen2", (1, 1, 0), False, 0, None, [("bif_468", 3)], 0),
        ("gen3", (0, 1, 0), False, 0, None, [("bif_468", 3)], 0),
        ("gen2", (1, 0, 0), False, 0, None, [("bif_468", 2)], 0),
        ("gen1", (0, 0, 0), False, 1, 2, [("bif_468", 1)], 1),
        ("gpu_947_forces_328", (0, 0, 0), False, 1, 0, [("bif_468", 1)], 1),
        ("obj2068_skips_468", (0, 1, 1), True, 1, 0, [], 0),
    ):
        o.reset_state()
        o.cpu.mem_write(BIF + 0x954, bytes(flags))
        o.cpu.mem_write(GLOBAL_FLAGS + 0x4E, bytes([g4e]))
        o.cpu.mem_write(GLOBAL_FLAGS + 0x58, b"\x01")
        if label == "gpu_947_forces_328":
            o.cpu.mem_write(GPU + 0x947, b"\x01")
        if skip_2068:
            o.cpu.mem_write(OBJ_2068 + 0x330, b"\x01")
            o.cpu.mem_write(OBJ_2068 + 0x33F, b"\x01")
        if label == "gen4_only":
            o.cpu.mem_write(OBJ_2068 + 0x330, b"\x01")  # +0x33f still 0 => does NOT skip
            o.state["bif_ret"]["BIF_2B8"] = 0x11
            o.state["bif_ret"]["BIF_788"] = 0x22
        o.state["cfg_rd_seq"] = [(STATUS_OK, 0x20), (STATUS_OK, 0x0)]
        o.state["nv17424_seq"] = [0]
        o.state["nv17430_seq"] = [0]
        o.state["nv31447_seq"] = [] if nv31447 is None else [nv31447]
        rc = o.call("_nv017632rm", GPU, BIF, 0)
        tr = o.state["trace"]
        got_468 = [e for e in tr if e[0] == "bif_468"]
        got_328 = [e for e in tr if e[0] == "bif_328"]
        extra_ok = (
            ("bif_1f0",) not in tr
            and ("obj2058_1e8",) in tr
            and [e for e in tr if e[0] == "cfg_rd"] == [("cfg_rd", 0x7C, STATUS_OK), ("cfg_rd", 0x658, STATUS_OK)]
            and not any(e[0] == "cfg_wr" and e[1] == 0x80 for e in tr)
        )
        if label == "gen4_only":
            extra_ok = extra_ok and ("_nv047869rm", 0xE59ECB0, 0x1E50000) in tr and ("_nv047868rm", 0xE59ECB0, 0x2230000) in tr
        ok(f"nv17632_branch_{label}", rc == STATUS_OK and got_468 == exp_468 and got_328 == [("bif_328", exp_328)] and extra_ok)

    o.assert_entered()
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
    bss_shndx = _verify_elf(binary)
    oracle = PcieBifOracle(binary, bss_shndx)
    passed = run_checks(oracle)
    hits = ", ".join(f"{k}={v}" for k, v in oracle.entry_counts.items())
    print(f"OK: {passed} pcie_bif Unicorn oracle checks passed against {binary.name} ({hits})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
