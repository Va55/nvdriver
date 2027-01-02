#!/usr/bin/env python3
"""Unicorn binary oracle for stock 580.178.04 helpers referenced by gddr5x_timings.rs.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code in Unicorn
against deterministic fixture state. Does NOT compile or execute Rust source code
and touches no hardware.

Pinned stock `.text` functions verified against `.symtab` (all 9 covered; none deferred):
  - `_nv045286rm` (0x48c450, 0x00ae bytes): Base DRAM-type table init. Guards on
    `[fb+0x8af1] != 0`, zeroes 16 `u32` slots `[fb+0x8af4..0x8b34]`, populates
    indices `1->0x07, 3->0x06, 4->0x08, 6->0x0c`, calls `fb+0x6d0` with
    `(gpu, fb, 0, 0, 0x590)`, reads `NV_PFB_FBPA_FBIO_BROADCAST` via
    `_nv053907rm(gpu+0x4120, 0, 0, reg32, 0)`, sets `[fb+0x8af1]=1`, and caches
    `eax & 0xf` at `[fb+0x8b74]` (no PRI-fault / `0xffffffff` rejection).
  - `_nv045287rm` (0x48fcd0, 0x003a bytes): Calls `_nv045286rm`, adds
    `7->0x0f, 10->0x0d, 11->0x0e`.
  - `_nv045288rm` (0x4944e0, 0x0029 bytes): Calls `_nv045287rm`, adds `8->0x10` (GDDR5X).
  - `_nv045289rm` (0x4988d0, 0x0029 bytes): Calls `_nv045288rm`, adds `12->0x11` (GDDR6).
  - `_nv045282rm` (0x49e6a0, 0x0029 bytes): Calls `_nv045289rm`, adds `13->0x12` (GDDR6X).
  - `_nv045284rm` (0x4a3750, 0x0029 bytes): Calls `_nv045282rm`, adds `14->0x14` (HBM3).
  - `_nv045283rm` (0x4a8df0, 0x0029 bytes): Calls `_nv045284rm`, adds `15->0x15` (GDDR7).
  - `_nv045584rm` (0x4f8ea0, 0x00e5 bytes): Pascal+ FBPA register address helper.
    `scope==0`: `0x9a0000 + (off & 0x3fff)` (logs/asserts `0x66` if `index!=0`,
    still returns broadcast addr); `scope==1`: `((index + 0x240) << 14) + (off & 0x3fff)`
    (`0x900000 + index*0x4000`); `scope==2`: `((index + 0x260) << 14) + (off & 0x3fff)`
    (`0x980000 + index*0x4000`); other scopes log `0x711000`/`0x730000`, assert
    `0x73`, and return `0xffffffff`.
  - `_nv045929rm` (0x497ac0, 0x019d bytes): FBPA `CONFIG0` (`0x9a0290`) `tRC` check.
    Gates on `[fb+0x8cca] != 0` and `u16 [gpu+0xcee]` in `{0x1db1, 0x1db2, 0x1db4}`.
    Returns `0` if `(CONFIG0 >> 24) & 0x7f == 0x14`. Otherwise runs the 7-helper
    sequence on `[fb+0x8ac8]`: `_nv056273rm(seq, 0)` (logs `0x8701000` + asserts
    `0x870` on error), `_nv056276rm(seq, 0x20, 0xfa)`, `_nv056259rm(seq, 0x14)`,
    `_nv056274rm(seq)`, `_nv056265rm(seq)`, `_nv056258rm(seq)` (logs `0x8801000`
    + asserts `0x880` on error), checks `u8 [[gpu+0x1f48]+0x118] != 0` (else logs
    `0x8900000` and returns `0x56`), then `_nv056275rm(seq, 0x2710)` (logs
    `0x8881000` without `_nv046747rm` on error).

Fixture-hooked (not executed as native code):
  - `fb+0x6d0` indirect vtable slot (returns FBIO register address),
  - `_nv053907rm` (BAR0 register read),
  - `_nv047869rm`, `_nv046745rm`, `_nv046747rm` (diagnostics/asserts),
  - `_nv056273rm`, `_nv056276rm`, `_nv056259rm`, `_nv056274rm`,
    `_nv056265rm`, `_nv056258rm`, `_nv056275rm` (FBPA sequence helpers).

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
from _stock_oracle import DATA, STACK, STOP, TEXT, StockOracle  # noqa: E402

DESCRIPTION = "Unicorn binary oracle for stock 580.178.04 gddr5x_timings helpers."

PINNED_SYMBOLS: dict[str, tuple[int, int]] = {
    "_nv045286rm": (0x48C450, 0x00AE),
    "_nv045287rm": (0x48FCD0, 0x003A),
    "_nv045288rm": (0x4944E0, 0x0029),
    "_nv045289rm": (0x4988D0, 0x0029),
    "_nv045282rm": (0x49E6A0, 0x0029),
    "_nv045284rm": (0x4A3750, 0x0029),
    "_nv045283rm": (0x4A8DF0, 0x0029),
    "_nv045584rm": (0x4F8EA0, 0x00E5),
    "_nv045929rm": (0x497AC0, 0x019D),
}
ROOTS = tuple(PINNED_SYMBOLS.keys())
HOOKED_SYMBOLS: dict[str, tuple[int, int]] = {
    "_nv053907rm": (0x5DEE90, 0x005E),
    "_nv047869rm": (0x0195B0, 0x0046),
    "_nv046745rm": (0xB03420, 0x000D),
    "_nv046747rm": (0xB03430, 0x000D),
    "_nv056273rm": (0xA48360, 0x0229),
    "_nv056276rm": (0xA487A0, 0x0631),
    "_nv056259rm": (0xA49980, 0x0053),
    "_nv056274rm": (0xA48DE0, 0x01D0),
    "_nv056265rm": (0xA494F0, 0x001A),
    "_nv056258rm": (0xA48590, 0x0152),
    "_nv056275rm": (0xA486F0, 0x0053),
}
HOOKED = tuple(HOOKED_SYMBOLS.keys())

# Fixture memory layout inside StockOracle's DATA region (0x20000 bytes).
DATA_SIZE = 0x20000
GPU = DATA
AUX_OBJ = DATA + 0x9000
SEQ_OBJ = DATA + 0xA000
FB = DATA + 0x10000
FB_REG_BASE_STUB = STOP + 0x200

# Offsets in OBJGPU and OBJFB.
OFF_GPU_DEV_ID = 0xCEE
OFF_GPU_AUX_PTR = 0x1F48
OFF_GPU_REG_CTX = 0x4120
OFF_AUX_ENABLE = 0x118

OFF_FB_GET_REG_BASE = 0x6D0
OFF_FB_SEQ_PTR = 0x8AC8
OFF_FB_RAM_TABLE_INIT = 0x8AF1
OFF_FB_RAM_TABLE = 0x8AF4
RAM_TABLE_ENTRIES = 16
OFF_FB_DDR_MODE = 0x8B74
OFF_FB_CFG0_CHECK_EN = 0x8CCA

# Hardware register constants.
FBPA_BROADCAST_BASE = 0x009A_0000
FBPA_CONFIG0 = 0x009A_0290
FBPA_FBIO_BROADCAST_OFFSET = 0x0590
FBPA_FBIO_BROADCAST = FBPA_BROADCAST_BASE + FBPA_FBIO_BROADCAST_OFFSET

# Stock status and diagnostic tags.
STATUS_OK = 0x00
STATUS_INVALID_DATA = 0x56
TAG_FBPA_ADDR = 0x0E4D_DAE8
TAG_CFG0_CHECK = 0x0EE5_AED9
POISON_U32 = 0xA5A5_A5A5

# Expected FBIO read trace for the DRAM-type table init helpers.
EXPECTED_FBIO_TRACE = [
    ("fb_reg_base", GPU, FB, 0, 0, FBPA_FBIO_BROADCAST_OFFSET),
    ("reg_read", GPU + OFF_GPU_REG_CTX, 0, 0, FBPA_FBIO_BROADCAST, 0),
]

# Expected 16-entry NV2080_CTRL_FB_INFO_RAM_TYPE_* table per stage.
STAGE_DELTAS: tuple[tuple[str, dict[int, int]], ...] = (
    ("_nv045286rm", {1: 0x07, 3: 0x06, 4: 0x08, 6: 0x0C}),
    ("_nv045287rm", {7: 0x0F, 10: 0x0D, 11: 0x0E}),
    ("_nv045288rm", {8: 0x10}),
    ("_nv045289rm", {12: 0x11}),
    ("_nv045282rm", {13: 0x12}),
    ("_nv045284rm", {14: 0x14}),
    ("_nv045283rm", {15: 0x15}),
)


def check(name: str, condition: bool, detail: str = "") -> None:
    if not condition:
        raise AssertionError(f"FAIL {name}" + (f" ({detail})" if detail else ""))


def _verify_pinned_symbols(
    prefix: str,
    pinned: dict[str, tuple[int, int]],
    by_name: dict,
    dups: set[str],
    text_shndx: int,
) -> None:
    for sym_name, (exp_addr, exp_size) in pinned.items():
        check(f"{prefix}_unique_{sym_name}", sym_name not in dups, f"duplicate symbol {sym_name}")
        sym = by_name.get(sym_name)
        check(
            f"{prefix}_present_{sym_name}",
            sym is not None and sym["st_shndx"] == text_shndx,
            f"{sym_name} missing or not in .text",
        )
        check(
            f"{prefix}_pin_{sym_name}",
            sym["st_value"] == exp_addr and sym["st_size"] == exp_size,
            f"got ({sym['st_value']:#x}, {sym['st_size']:#x}), expected ({exp_addr:#x}, {exp_size:#x})",
        )


class OracleHarness(StockOracle):
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import UC_HOOK_CODE, UC_HOOK_MEM_UNMAPPED, UC_HOOK_MEM_WRITE

        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            text_shndx = elf.get_section_index(".text")
            symtab = elf.get_section_by_name(".symtab")
            check("symtab_present", symtab is not None, ".symtab section missing")
            seen: dict[str, int] = {}
            dups: set[str] = set()
            by_name = {}
            for sym in symtab.iter_symbols():
                if not sym.name:
                    continue
                if sym.name in seen:
                    dups.add(sym.name)
                seen[sym.name] = 1
                by_name[sym.name] = sym

        _verify_pinned_symbols("sym", PINNED_SYMBOLS, by_name, dups, text_shndx)
        _verify_pinned_symbols("hook", HOOKED_SYMBOLS, by_name, dups, text_shndx)

        self.entry_counts: dict[str, int] = {name: 0 for name in ROOTS}
        super().__init__(
            binary_path,
            ROOTS,
            HOOKED,
            ((FB_REG_BASE_STUB, "FB_REG_BASE_STUB"),),
        )
        self.cpu.hook_add(UC_HOOK_MEM_UNMAPPED, self._on_unmapped)
        self.cpu.hook_add(
            UC_HOOK_MEM_WRITE,
            self._on_data_write,
            begin=DATA,
            end=DATA + DATA_SIZE - 1,
        )
        for name in ROOTS:
            entry = TEXT + self.by_name[name]["st_value"]
            self.cpu.hook_add(UC_HOOK_CODE, self._make_entry_hook(name), begin=entry, end=entry)

    def _make_entry_hook(self, name: str):
        def bump(_emu, _address: int, _size: int, _user_data) -> None:
            self.entry_counts[name] += 1

        return bump

    def _on_data_write(self, _emu, _access: int, address: int, size: int, value: int, _user_data) -> None:
        self.state["data_writes"].append((address, size, value))

    def _on_unmapped(self, emu, access: int, address: int, size: int, value: int, _user_data) -> bool:
        self.state["errors"].append(
            f"unmapped access={access} addr={address:#x} size={size} value={value:#x}"
        )
        emu.emu_stop()
        return False

    def reset_state(self) -> None:
        self.cpu.mem_write(DATA, b"\x00" * DATA_SIZE)
        self.cpu.mem_write(STACK, b"\x00" * 0x10000)
        self.state = {
            "trace": [],
            "errors": [],
            "seqs": {},
            "bar0_reads": [],
            "data_writes": [],
        }
        self.q(GPU + OFF_GPU_AUX_PTR, AUX_OBJ)
        self.q(FB + OFF_FB_GET_REG_BASE, FB_REG_BASE_STUB)
        self.q(FB + OFF_FB_SEQ_PTR, SEQ_OBJ)

    def pop_seq(self, key: str) -> int:
        seqs = self.state["seqs"]
        if key not in seqs:
            raise KeyError(f"missing mock sequence key: {key!r}")
        queue = seqs[key]
        if not queue:
            raise RuntimeError(f"exhausted mock sequence key: {key!r}")
        return queue.pop(0)

    def _read_bar0(self, offset: int) -> int:
        offset &= 0xFFFFFFFF
        self.state["bar0_reads"].append(offset)
        return self.pop_seq(f"bar0:{offset:#x}") & 0xFFFFFFFF

    def _make_hook(self, name: str):
        def run(emu, _address: int, _size: int, _unused) -> None:
            try:
                args = [emu.reg_read(r) for r in self.arg_regs]
                ret = 0
                if name == "FB_REG_BASE_STUB":
                    self.state["trace"].append(("fb_reg_base", args[0], args[1], args[2], args[3], args[4]))
                    ret = self.pop_seq("fb_reg_base")
                elif name == "_nv053907rm":
                    self.state["trace"].append(("reg_read", args[0], args[1], args[2], args[3], args[4]))
                    ret = self._read_bar0(args[3])
                elif name == "_nv047869rm":
                    tag = args[0] & 0xFFFFFFFF
                    code = args[1] & 0xFFFFFFFF
                    if code in (0x711000, 0x8701000, 0x8801000, 0x8881000):
                        self.state["trace"].append((name, tag, code, args[2] & 0xFFFFFFFF))
                    else:
                        self.state["trace"].append((name, tag, code))
                elif name == "_nv046745rm":
                    self.state["trace"].append((name, args[0] & 0xFFFFFFFF))
                elif name == "_nv046747rm":
                    self.state["trace"].append((name, args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
                elif name == "_nv056273rm":
                    self.state["trace"].append((name, args[0], args[1] & 0xFFFFFFFF))
                    ret = self.pop_seq(name)
                elif name == "_nv056276rm":
                    self.state["trace"].append((name, args[0], args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF))
                elif name in ("_nv056259rm", "_nv056275rm"):
                    self.state["trace"].append((name, args[0], args[1] & 0xFFFFFFFF))
                    if name == "_nv056275rm":
                        ret = self.pop_seq(name)
                elif name in ("_nv056274rm", "_nv056265rm", "_nv056258rm"):
                    self.state["trace"].append((name, args[0]))
                    if name == "_nv056258rm":
                        ret = self.pop_seq(name)
                else:
                    raise RuntimeError(f"unexpected hook: {name}")
                self._leave(emu, ret)
            except Exception as exc:
                self.state["errors"].append(f"hook {name} failed: {type(exc).__name__}: {exc}")
                emu.emu_stop()

        return run

    def call_u32(self, name: str, *arguments: int) -> int:
        return self.call_u64(name, *arguments) & 0xFFFFFFFF

    def call_u64(self, name: str, *arguments: int) -> int:
        check(f"call_arity_{name}", len(arguments) <= len(self.arg_regs))
        for reg, val in zip(self.arg_regs, arguments, strict=False):
            self.cpu.reg_write(reg, val & 0xFFFFFFFFFFFFFFFF)
        for reg in self.arg_regs[len(arguments):]:
            self.cpu.reg_write(reg, 0)
        rsp = STACK + 0xFFC8
        rbp = STACK + 0x8000
        self.cpu.reg_write(self._rsp, rsp)
        self.cpu.reg_write(self._rbp, rbp)
        self.q(rsp, STOP)
        self.state["data_writes"].clear()
        self.cpu.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=400000)
        check(f"no_errors_{name}", not self.state["errors"], repr(self.state["errors"]))
        rip = self.cpu.reg_read(self._rip)
        check(f"terminated_{name}", rip == STOP, f"rip={rip:#x}")
        check(f"rsp_balanced_{name}", self.cpu.reg_read(self._rsp) == rsp + 8)
        check(f"rbp_balanced_{name}", self.cpu.reg_read(self._rbp) == rbp)
        return self.cpu.reg_read(self._rax)

    def read_ram_table(self) -> tuple[int, ...]:
        return struct.unpack(
            f"<{RAM_TABLE_ENTRIES}I",
            self.cpu.mem_read(FB + OFF_FB_RAM_TABLE, RAM_TABLE_ENTRIES * 4),
        )

    def fill_ram_table(self, value: int) -> None:
        self.cpu.mem_write(FB + OFF_FB_RAM_TABLE, struct.pack("<I", value) * RAM_TABLE_ENTRIES)

    def assert_entered(self) -> None:
        missing = [name for name, count in self.entry_counts.items() if count <= 0]
        check("all_roots_entered", not missing, f"unentered roots: {missing}")

    def assert_seqs_consumed(self) -> None:
        leftover = {k: v for k, v in self.state["seqs"].items() if v}
        check("all_seqs_consumed", not leftover, f"unconsumed seqs: {leftover}")


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def ok(name: str, condition: bool, detail: str = "") -> None:
        nonlocal passed
        check(name, condition, detail)
        passed += 1

    # Negative self-probes: check() survives -O/-OO and pop_seq fails closed.
    raised = False
    try:
        check("negative_self_probe", False, "expected")
    except AssertionError:
        raised = True
    ok("check_not_stripped", raised)

    h.reset_state()
    for label, setup, exc_type in (
        ("missing_key", lambda: None, KeyError),
        ("exhausted_key", lambda: h.state["seqs"].update({"probe": []}), RuntimeError),
    ):
        setup()
        hit = False
        try:
            h.pop_seq("probe")
        except exc_type:
            hit = True
        ok(f"pop_seq_fails_closed_{label}", hit)

    # 1. DRAM-type init chain (_nv045286rm -> ... -> _nv045283rm).
    expected_table = [0] * RAM_TABLE_ENTRIES
    for sym, delta in STAGE_DELTAS:
        for idx, ram_type in delta.items():
            expected_table[idx] = ram_type

        h.reset_state()
        h.fill_ram_table(POISON_U32)
        h.d(FB + OFF_FB_DDR_MODE, 0xDEAD_BEEF)
        # Upper 32 bits on FB_REG_BASE_STUB verify `mov ecx, eax` truncation.
        h.state["seqs"] = {
            "fb_reg_base": [0x0000_0001_0000_0000 | FBPA_FBIO_BROADCAST],
            f"bar0:{FBPA_FBIO_BROADCAST:#x}": [0x0000_0038],  # DDR_MODE = 8 (GDDR5X)
        }
        h.call_u64(sym, GPU, FB)
        h.assert_seqs_consumed()
        ok(f"{sym}_init_flag_set", h.u8(FB + OFF_FB_RAM_TABLE_INIT) == 1)
        ok(
            f"{sym}_table_exact",
            h.read_ram_table() == tuple(expected_table),
            f"got={h.read_ram_table()} expected={tuple(expected_table)}",
        )
        ok(
            f"{sym}_ddr_mode_masked_to_nibble",
            h.u32(FB + OFF_FB_DDR_MODE) == 0x8,
            f"got={h.u32(FB + OFF_FB_DDR_MODE):#x}",
        )
        ok(f"{sym}_data_writes_observed", bool(h.state["data_writes"]))
        ok(
            f"{sym}_exact_io_trace",
            h.state["trace"] == EXPECTED_FBIO_TRACE,
            f"trace={h.state['trace']}",
        )

        # Idempotent guard: when [fb+0x8af1] != 0 (0x01 or 0xff), returns
        # immediately with zero I/O, zero fixture writes, and guard byte intact.
        for guard_byte in (0x01, 0xFF):
            h.reset_state()
            h.cpu.mem_write(FB + OFF_FB_RAM_TABLE_INIT, bytes([guard_byte]))
            h.fill_ram_table(POISON_U32)
            h.d(FB + OFF_FB_DDR_MODE, 0x1234_5678)
            h.call_u64(sym, GPU, FB)
            ok(
                f"{sym}_already_initialized_noop_{guard_byte:#04x}",
                not h.state["trace"]
                and not h.state["bar0_reads"]
                and not h.state["data_writes"]
                and h.u8(FB + OFF_FB_RAM_TABLE_INIT) == guard_byte
                and h.read_ram_table() == (POISON_U32,) * RAM_TABLE_ENTRIES
                and h.u32(FB + OFF_FB_DDR_MODE) == 0x1234_5678,
                f"trace={h.state['trace']} writes={h.state['data_writes']} guard={h.u8(FB + OFF_FB_RAM_TABLE_INIT):#x}",
            )

    # Stock _nv045286rm does NOT filter PRI-fault / 0xffffffff before masking [3:0].
    for label, raw_fbio, exp_mode in (
        ("zero", 0x0000_0000, 0x0),
        ("gddr5", 0x0000_0004, 0x4),
        ("hbm2", 0x0000_0007, 0x7),
        ("bus_loss_raw_nibble", 0xFFFF_FFFF, 0xF),
        ("badf_raw_nibble", 0xBADF_5008, 0x8),
    ):
        h.reset_state()
        h.state["seqs"] = {
            "fb_reg_base": [FBPA_FBIO_BROADCAST],
            f"bar0:{FBPA_FBIO_BROADCAST:#x}": [raw_fbio],
        }
        h.call_u64("_nv045286rm", GPU, FB)
        h.assert_seqs_consumed()
        ok(
            f"_nv045286rm_fbio_{label}",
            h.u32(FB + OFF_FB_DDR_MODE) == exp_mode
            and h.u8(FB + OFF_FB_RAM_TABLE_INIT) == 1
            and h.state["bar0_reads"] == [FBPA_FBIO_BROADCAST]
            and h.state["trace"] == EXPECTED_FBIO_TRACE,
            f"raw={raw_fbio:#x} mode={h.u32(FB + OFF_FB_DDR_MODE):#x} trace={h.state['trace']}",
        )

    # 2. _nv045584rm Pascal+ FBPA register address helper.
    for label, scope, idx, off, exp_addr, exp_trace in (
        ("bcast_idx0_zero", 0, 0, 0x0, 0x009A_0000, []),
        ("bcast_idx0_cfg3", 0, 0, 0x029C, 0x009A_029C, []),
        ("bcast_idx0_fbio", 0, 0, 0x0590, 0x009A_0590, []),
        ("bcast_idx0_mask_off", 0, 0, 0x1FFFF, 0x009A_3FFF, []),
        (
            "bcast_idx2_asserts_and_returns_bcast",
            0,
            2,
            0x1029C,
            0x009A_029C,
            [("_nv047869rm", TAG_FBPA_ADDR, 0x660000), ("_nv046745rm", 0x66)],
        ),
        ("unicast_idx0", 1, 0, 0x0290, 0x0090_0290, []),
        ("unicast_idx5_mask", 1, 5, 0x1429C, 0x0091_429C, []),
        ("unicast_idx_wrap_u32", 1, 0xFFFF_FFFF, 0x0290, ((0x23F << 14) + 0x0290) & 0xFFFFFFFF, []),
        ("scope2_idx0", 2, 0, 0x02A0, 0x0098_02A0, []),
        ("scope2_idx3_mask", 2, 3, 0x18590, 0x0098_C590, []),
        (
            "invalid_scope_3",
            3,
            7,
            0x0290,
            0xFFFF_FFFF,
            [
                ("_nv047869rm", TAG_FBPA_ADDR, 0x711000, 7),
                ("_nv047869rm", TAG_FBPA_ADDR, 0x730000),
                ("_nv046745rm", 0x73),
            ],
        ),
        (
            "invalid_scope_max",
            0xFFFF_FFFF,
            0x12,
            0x0,
            0xFFFF_FFFF,
            [
                ("_nv047869rm", TAG_FBPA_ADDR, 0x711000, 0x12),
                ("_nv047869rm", TAG_FBPA_ADDR, 0x730000),
                ("_nv046745rm", 0x73),
            ],
        ),
    ):
        h.reset_state()
        got = h.call_u32("_nv045584rm", GPU, FB, scope, idx, off)
        ok(
            f"_nv045584rm_{label}",
            got == exp_addr and h.state["trace"] == exp_trace,
            f"got={got:#x} exp={exp_addr:#x} trace={h.state['trace']}",
        )

    # 3. _nv045929rm FBPA CONFIG0 (0x9a0290) tRC check and sequence helper ordering.
    h.reset_state()
    h.cpu.mem_write(FB + OFF_FB_CFG0_CHECK_EN, b"\x00")
    h.h(GPU + OFF_GPU_DEV_ID, 0x1DB4)
    rc = h.call_u32("_nv045929rm", GPU, FB)
    ok("_nv045929rm_disabled_flag_noop", rc == STATUS_OK and not h.state["trace"])

    for dev_id in (0x0000, 0x1DB0, 0x1DB3, 0x1DB5, 0xFFFF):
        h.reset_state()
        h.cpu.mem_write(FB + OFF_FB_CFG0_CHECK_EN, b"\x01")
        h.h(GPU + OFF_GPU_DEV_ID, dev_id)
        rc = h.call_u32("_nv045929rm", GPU, FB)
        ok(f"_nv045929rm_skip_dev_{dev_id:#x}", rc == STATUS_OK and not h.state["trace"])

    def run_cfg0_case(
        check_name: str,
        dev_id: int,
        cfg0_val: int,
        exp_rc: int,
        exp_trace: list[tuple],
        *,
        aux_enable: int | None = None,
        seq_returns: dict[str, int] | None = None,
    ) -> None:
        h.reset_state()
        h.cpu.mem_write(FB + OFF_FB_CFG0_CHECK_EN, b"\x01")
        h.h(GPU + OFF_GPU_DEV_ID, dev_id)
        if aux_enable is not None:
            h.cpu.mem_write(AUX_OBJ + OFF_AUX_ENABLE, bytes([aux_enable]))
        seqs: dict[str, list[int]] = {f"bar0:{FBPA_CONFIG0:#x}": [cfg0_val]}
        if seq_returns:
            for key, val in seq_returns.items():
                seqs[key] = [val]
        h.state["seqs"] = seqs
        rc = h.call_u32("_nv045929rm", GPU, FB)
        h.assert_seqs_consumed()
        ok(
            check_name,
            rc == exp_rc and h.state["trace"] == exp_trace,
            f"rc={rc:#x} exp_rc={exp_rc:#x} trace={h.state['trace']}",
        )

    base_reg_trace = [("reg_read", GPU + OFF_GPU_REG_CTX, 0, 0, FBPA_CONFIG0, 0)]
    seq_prefix_trace = base_reg_trace + [("_nv056273rm", SEQ_OBJ, 0)]
    seq_body_trace = seq_prefix_trace + [
        ("_nv056276rm", SEQ_OBJ, 0x20, 0xFA),
        ("_nv056259rm", SEQ_OBJ, 0x14),
        ("_nv056274rm", SEQ_OBJ),
        ("_nv056265rm", SEQ_OBJ),
        ("_nv056258rm", SEQ_OBJ),
    ]

    for dev_id in (0x1DB1, 0x1DB2, 0x1DB4):
        # tRC == 0x14 (with high bit 31 set to verify 7-bit mask 0x7f) exits cleanly.
        run_cfg0_case(
            f"_nv045929rm_dev_{dev_id:#x}_trc_14_masked_noop",
            dev_id,
            0x94FF_FFFF,
            STATUS_OK,
            base_reg_trace,
        )

    # Full sequence success and error paths across _nv056273rm, _nv056258rm,
    # aux[+0x118], and _nv056275rm (which logs 0x8881000 without _nv046747rm).
    cfg0_cases: tuple[tuple[str, int, int, int | None, dict[str, int], int, list[tuple]], ...] = (
        (
            "_nv045929rm_success_trc_13",
            0x1DB4,
            0x1300_0000,
            1,
            {"_nv056273rm": 0, "_nv056258rm": 0, "_nv056275rm": 0},
            STATUS_OK,
            seq_body_trace + [("_nv056275rm", SEQ_OBJ, 0x2710)],
        ),
        (
            "_nv045929rm_success_trc_15_bit31",
            0x1DB4,
            0x9500_0000,
            1,
            {"_nv056273rm": 0, "_nv056258rm": 0, "_nv056275rm": 0},
            STATUS_OK,
            seq_body_trace + [("_nv056275rm", SEQ_OBJ, 0x2710)],
        ),
        (
            "_nv045929rm_success_trc_00",
            0x1DB4,
            0x00FF_FFFF,
            1,
            {"_nv056273rm": 0, "_nv056258rm": 0, "_nv056275rm": 0},
            STATUS_OK,
            seq_body_trace + [("_nv056275rm", SEQ_OBJ, 0x2710)],
        ),
        (
            "_nv045929rm_err_56273",
            0x1DB1,
            0x3890_1234,
            None,
            {"_nv056273rm": 0x40},
            0x40,
            seq_prefix_trace
            + [
                ("_nv047869rm", TAG_CFG0_CHECK, 0x0870_1000, 0x40),
                ("_nv046747rm", 0x40, 0x870),
            ],
        ),
        (
            "_nv045929rm_err_56258",
            0x1DB2,
            0x3890_1234,
            1,
            {"_nv056273rm": 0, "_nv056258rm": 0x65},
            0x65,
            seq_body_trace
            + [
                ("_nv047869rm", TAG_CFG0_CHECK, 0x0880_1000, 0x65),
                ("_nv046747rm", 0x65, 0x880),
            ],
        ),
        (
            "_nv045929rm_err_aux_disabled",
            0x1DB4,
            0x3890_1234,
            0,
            {"_nv056273rm": 0, "_nv056258rm": 0},
            STATUS_INVALID_DATA,
            seq_body_trace + [("_nv047869rm", TAG_CFG0_CHECK, 0x0890_0000)],
        ),
        (
            "_nv045929rm_err_56275_no_assert",
            0x1DB4,
            0x3890_1234,
            1,
            {"_nv056273rm": 0, "_nv056258rm": 0, "_nv056275rm": 0x47},
            0x47,
            seq_body_trace
            + [
                ("_nv056275rm", SEQ_OBJ, 0x2710),
                ("_nv047869rm", TAG_CFG0_CHECK, 0x0888_1000, 0x47),
            ],
        ),
    )
    for name, dev_id, cfg0_val, aux_enable, seq_returns, exp_rc, exp_trace in cfg0_cases:
        run_cfg0_case(
            name,
            dev_id,
            cfg0_val,
            exp_rc,
            exp_trace,
            aux_enable=aux_enable,
            seq_returns=seq_returns,
        )

    h.assert_entered()
    return passed


def main() -> int:
    parser = argparse.ArgumentParser(description=DESCRIPTION)
    parser.add_argument(
        "--binary",
        type=Path,
        default=None,
        help="Path to stock 580.178.04 nv-kernel.o_binary.",
    )
    parser.add_argument(
        "--skip-if-missing",
        action="store_true",
        help="Exit 0 if nv-kernel.o_binary is absent (explicit or default/env-var path).",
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
    passed = run_checks(OracleHarness(binary))
    print(f"OK: {passed} gddr5x_timings Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
