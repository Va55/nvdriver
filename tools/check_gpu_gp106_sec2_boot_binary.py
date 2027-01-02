#!/usr/bin/env python3
"""Unicorn binary oracle for GP106 SEC2 boot/DMEM/IMEM helpers.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code in
Unicorn against Python expectations (with stubbed BAR0 MMIO and vtable/callback
stubs). It does NOT compile or execute Rust source code.

Pinned native functions (executed from `nv-kernel.o_binary`, `.text`):
  - `_nv028452rm` @ `0x56e420` (31 bytes): thin DMEM-write wrapper forwarding
    through `falcon+0x1e0` with stack argument `is_read = 0`.
  - `_nv028457rm` @ `0x581160` (845 bytes): GP106 `falcon+0x1e0` DMEM transfer;
    delegates to `_nv028456rm` when `byte [falcon+0x621] == 0` or
    `dword [falcon+0x650] in {2, 3}`, otherwise performs bounds/alignment/
    overflow checks, `dmem_size` via `falcon+0x1f8`, optional post-access
    fault check via `falcon+0x200` (returning `0x3f`) when `offset >= dmem_size`,
    and transfers through `_nv028674rm` / `_nv028672rm`.
  - `_nv028456rm` @ `0x57e7c0` (971 bytes): direct DMEM transfer; checks
    `size != 0` and 4-byte offset alignment, calls `falcon+0x1d8` on writes
    only (returning `0x6b` when `al == 0`), ORs `0x01000000` (write) or
    `0x02000000` (read) into `falcon+0x2f0`, and transfers via direct BAR0
    helpers `_nv053912rm` / `_nv053907rm` (logging `0x357`/`0x375` if
    `byte [falcon+0x581] == 0`).
  - `_nv028523rm` @ `0x577b30` (318 bytes): IMEM loader; rejects `size == 0`
    and unaligned `imem_offset` via `_nv047869rm` tail call, programs
    `IMEMC(port)` (`(port + 0x18) << 4`) with `AINCW (0x01000000)` and optional
    `SEC (0x10000000)`, writes `IMEMT(0)` (`0x188`) every 64 dwords (even when
    `port != 0`), and writes words to `IMEMD(port)` via `_nv028674rm`.
  - `_nv028674rm` @ `0x579cc0` (138 bytes): Falcon BAR0 write helper.
  - `_nv028672rm` @ `0x579d50` (123 bytes): Falcon BAR0 read helper.

Fixture-hooked (not executed as native code):
  - BAR0 I/O (`_nv053907rm`, `_nv053912rm`) and diagnostics (`_nv047869rm`,
    `_nv046745rm`).
  - Falcon vtable callbacks (`+0x1d8`, `+0x1f8`, `+0x200`, `+0x2e8`, `+0x2f0`);
    `+0x1e0` points to the native `_nv028457rm` entry in `.text`.

Every check runs identically under `python3` and `python3 -O` (no bare
`assert`). No hardware is touched.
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

SEC2_BASE = 0x87000
STATUS_OK = 0x00
STATUS_INVALID_ARGUMENT = 0x1F
STATUS_DMEM_FAULT = 0x3F
STATUS_NOT_READY = 0x6B
ERR_PRI_FAULT = 0xBADF1000

TEXT, RODATA, DATA, STACK, STOP, OTHER = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000,
)
GPU, FALCON, BUF = DATA, DATA + 0x5000, DATA + 0x6000
DATA_MAP_SIZE = DATA_RESET_SIZE = 0x8000

INDIRECT = STOP + 0x100
STUB_NAMES = ("CB_1D8", "CB_1F8", "CB_200", "CB_2E8", "CB_2F0")
STUBS = {name: STOP + 0x200 + 0x10 * i for i, name in enumerate(STUB_NAMES)}

EXPECTED_SYMBOLS = {
    "_nv028452rm": (0x56E420, 31),
    "_nv028457rm": (0x581160, 845),
    "_nv028456rm": (0x57E7C0, 971),
    "_nv028523rm": (0x577B30, 318),
    "_nv028674rm": (0x579CC0, 138),
    "_nv028672rm": (0x579D50, 123),
}
ROOTS = tuple(EXPECTED_SYMBOLS.keys())
HOOKED = ("_nv053907rm", "_nv053912rm", "_nv047869rm", "_nv046745rm")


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
            text = bytearray(elf.get_section_by_name(".text").data())
            rodata = elf.get_section_by_name(".rodata").data()
            text_shndx = elf.get_section_index(".text")
            rodata_shndx = elf.get_section_index(".rodata")

            by_name: dict[str, list] = {}
            for sym in symbols:
                if sym.name:
                    by_name.setdefault(sym.name, []).append(sym)
            for name, (exp_off, exp_size) in EXPECTED_SYMBOLS.items():
                matches = by_name.get(name, [])
                if len(matches) != 1:
                    raise RuntimeError(f"expected unique symbol {name}, found {len(matches)}")
                sym = matches[0]
                if sym["st_shndx"] != text_shndx:
                    raise RuntimeError(f"{name} not in .text (shndx={sym['st_shndx']})")
                if sym["st_value"] != exp_off or sym["st_size"] != exp_size:
                    raise RuntimeError(
                        f"{name} mismatch: got ({sym['st_value']:#x}, {sym['st_size']}), "
                        f"expected ({exp_off:#x}, {exp_size})"
                    )
            self.by_name = {name: by_name[name][0] for name in (*ROOTS, *HOOKED)}

            entries = {
                s["st_value"]: (s["st_size"], s.name)
                for s in symbols if s["st_shndx"] == text_shndx and s["st_size"]
            }
            relocations = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in elf.get_section_by_name(".rela.text").iter_relocations()
            )

        offsets = [r[0] for r in relocations]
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
                    address = INDIRECT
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
        self.entry_of = {name: TEXT + self.by_name[name]["st_value"] for name in ROOTS}
        self.state: dict = {}
        self.reset_state()

        self.cpu.hook_add(
            UC_HOOK_CODE,
            lambda emu, _a, _s, _u: emu.reg_write(self._rip, emu.reg_read(self._rax)),
            begin=INDIRECT,
            end=INDIRECT,
        )
        for name in HOOKED:
            entry = TEXT + self.by_name[name]["st_value"]
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=entry, end=entry)
        for label, addr in STUBS.items():
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(label), begin=addr, end=addr)

    def reset_state(self) -> None:
        self.state = {
            "bar0": {},
            "events": [],
            "cb_1d8_ret": 1,
            "cb_1f8_ret": 0x1000,
            "cb_200_rets": [],
            "cb_200_calls": 0,
            "cb_2e8_ret": 0,
            "cb_2f0_ret": 0,
            "log_ret": 0,
            "read_seq": [],
            "read_idx": 0,
        }
        self.cpu.mem_write(DATA, bytes(DATA_RESET_SIZE))
        self.d(FALCON + 0x548, SEC2_BASE)
        self.d(FALCON + 0x558, 0)
        self.b(FALCON + 0x581, 1)
        self.b(FALCON + 0x621, 0)
        self.d(FALCON + 0x650, 0)
        self.q(FALCON + 0x1E0, self.entry_of["_nv028457rm"])
        for off, label in ((0x1D8, "CB_1D8"), (0x1F8, "CB_1F8"), (0x200, "CB_200"), (0x2E8, "CB_2E8"), (0x2F0, "CB_2F0")):
            self.q(FALCON + off, STUBS[label])

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])

    def _make_hook(self, name: str):
        def run(emu, _address, _size, _unused) -> None:
            args = [emu.reg_read(r) for r in self.arg_regs]
            st = self.state
            ret = 0
            if name == "_nv053907rm":
                offset = args[3] & 0xFFFFFFFF
                if st["read_idx"] < len(st["read_seq"]):
                    ret = st["read_seq"][st["read_idx"]] & 0xFFFFFFFF
                    st["read_idx"] += 1
                else:
                    ret = st["bar0"].get(offset, 0) & 0xFFFFFFFF
                st["events"].append(("r", offset, ret))
            elif name == "_nv053912rm":
                offset = args[3] & 0xFFFFFFFF
                val = args[4] & 0xFFFFFFFF
                st["bar0"][offset] = val
                st["events"].append(("w", offset, val))
            elif name == "_nv047869rm":
                st["events"].append(("log", "_nv047869rm", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
                ret = st["log_ret"]
            elif name == "_nv046745rm":
                st["events"].append(("log", "_nv046745rm", args[0] & 0xFFFFFFFF, 0))
            elif name == "CB_1D8":
                ret = st["cb_1d8_ret"] & 0xFF
                st["events"].append(("cb_1d8", ret))
            elif name == "CB_1F8":
                ret = st["cb_1f8_ret"] & 0xFFFFFFFF
                st["events"].append(("cb_1f8", ret))
            elif name == "CB_200":
                idx = st["cb_200_calls"]
                st["cb_200_calls"] += 1
                ret = (st["cb_200_rets"][idx] & 0xFF) if idx < len(st["cb_200_rets"]) else 0
                st["events"].append(("cb_200", args[2] & 0xFFFFFFFF, ret))
            elif name in ("CB_2E8", "CB_2F0"):
                key = name.lower()
                ret = st[f"{key}_ret"] & 0xFFFFFFFF
                st["events"].append((key, args[2] & 0xFFFFFFFF, ret))
            self._leave(emu, ret)

        return run

    def b(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, bytes([val & 0xFF]))
    def d(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))
    def q(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))
    def write_bytes(self, addr: int, data: bytes) -> None: self.cpu.mem_write(addr, data)
    def read_bytes(self, addr: int, length: int) -> bytes: return bytes(self.cpu.mem_read(addr, length))

    def call(self, name: str, *args: int, stack_args: tuple[int, ...] = ()) -> int:
        target = self.entry_of[name]
        sp = STACK + 0xEFF8
        self.cpu.mem_write(sp, struct.pack("<Q", STOP))
        for i, val in enumerate(stack_args):
            self.cpu.mem_write(sp + 8 * (i + 1), struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))
        self.cpu.reg_write(self._rsp, sp)
        self.cpu.reg_write(self._rbp, STACK + 0xD000)
        for reg, val in zip(self.arg_regs, args):
            self.cpu.reg_write(reg, val & 0xFFFFFFFFFFFFFFFF)
        self.cpu.emu_start(target, STOP, count=200_000)
        if self.cpu.reg_read(self._rip) != STOP:
            raise RuntimeError(
                f"call {name} hit instruction limit at {self.cpu.reg_read(self._rip):#x}"
            )
        return self.cpu.reg_read(self._rax) & 0xFFFFFFFF


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def check(label: str, ok: bool, detail: str = "") -> None:
        nonlocal passed
        if not ok:
            raise AssertionError(f"FAIL [{label}]: {detail}")
        passed += 1

    # 1. _nv028452rm -> _nv028457rm (+621=0) -> _nv028456rm write path
    desc = struct.pack("<21I", *(0x11110000 + i for i in range(21)))
    h.reset_state()
    h.write_bytes(BUF, desc)
    rc = h.call("_nv028452rm", GPU, FALCON, 0x0, BUF, len(desc), 0)
    exp = [("cb_1d8", 1), ("cb_2f0", 0x0, 0), ("w", SEC2_BASE + 0x1C0, 0x01000000)]
    exp.extend(("w", SEC2_BASE + 0x1C4, 0x11110000 + i) for i in range(21))
    check("wrap_write_desc_0x54", rc == STATUS_OK and h.state["events"] == exp, str(h.state["events"]))

    # _nv028452rm forwards port byte masked to u8 (e.g. 0x101 -> port 1 -> 0x1c8/0x1cc)
    h.reset_state()
    h.write_bytes(BUF, struct.pack("<I", 0xCAFEBABE))
    h.state["cb_2f0_ret"] = 0x40
    rc = h.call("_nv028452rm", GPU, FALCON, 0x40, BUF, 4, 0x101)
    exp = [
        ("cb_1d8", 1),
        ("cb_2f0", 0x40, 0x40),
        ("w", SEC2_BASE + 0x1C8, 0x01000040),
        ("w", SEC2_BASE + 0x1CC, 0xCAFEBABE),
    ]
    check("wrap_port_mask_u8", rc == STATUS_OK and h.state["events"] == exp, str(h.state["events"]))

    # 2. _nv028457rm delegation when +621=1 and +650 in {2, 3}
    for state_650 in (2, 3):
        h.reset_state()
        h.b(FALCON + 0x621, 1)
        h.d(FALCON + 0x650, state_650)
        h.write_bytes(BUF, struct.pack("<I", 0xA5A55A5A))
        rc = h.call("_nv028457rm", GPU, FALCON, 0x8, BUF, 4, 0, stack_args=(0,))
        exp = [
            ("cb_1d8", 1),
            ("cb_2f0", 0x8, 0),
            ("w", SEC2_BASE + 0x1C0, 0x01000000),
            ("w", SEC2_BASE + 0x1C4, 0xA5A55A5A),
        ]
        check(
            f"dmem_457_delegate_650_{state_650}",
            rc == STATUS_OK and h.state["events"] == exp,
            str(h.state["events"]),
        )

    # 3. _nv028456rm direct read/write, tail bytes, error paths, +581=0 log
    h.reset_state()
    h.state["cb_2f0_ret"] = 0x100
    h.state["read_seq"] = [0x11223344, 0x88776655]
    rc = h.call("_nv028456rm", GPU, FALCON, 0x10, BUF, 6, 0, stack_args=(1,))
    exp = [
        ("cb_2f0", 0x10, 0x100),
        ("w", SEC2_BASE + 0x1C0, 0x02000100),
        ("r", SEC2_BASE + 0x1C4, 0x11223344),
        ("r", SEC2_BASE + 0x1C4, 0x88776655),
    ]
    check(
        "dmem_456_read_tail",
        rc == STATUS_OK and h.state["events"] == exp and h.read_bytes(BUF, 6) == bytes.fromhex("443322115566"),
        str(h.state["events"]),
    )

    h.reset_state()
    h.state["read_seq"] = [0xAABBCCDD]
    h.write_bytes(BUF, bytes.fromhex("112233445566"))
    rc = h.call("_nv028456rm", GPU, FALCON, 0x0, BUF, 6, 0, stack_args=(0,))
    exp = [
        ("cb_1d8", 1),
        ("cb_2f0", 0x0, 0),
        ("w", SEC2_BASE + 0x1C0, 0x01000000),
        ("w", SEC2_BASE + 0x1C4, 0x44332211),
        ("r", SEC2_BASE + 0x1C4, 0xAABBCCDD),
        ("w", SEC2_BASE + 0x1C4, 0xAABB6655),
    ]
    check("dmem_456_write_tail", rc == STATUS_OK and h.state["events"] == exp, str(h.state["events"]))

    # _nv028456rm write not ready -> 0x6b
    h.reset_state()
    h.state["cb_1d8_ret"] = 0
    rc = h.call("_nv028456rm", GPU, FALCON, 0x0, BUF, 4, 0, stack_args=(0,))
    exp = [("cb_1d8", 0), ("log", "_nv047869rm", 0x0EB46C85, 0x0DDD0000)]
    check("dmem_456_not_ready", rc == STATUS_NOT_READY and h.state["events"] == exp, str(h.state["events"]))

    # _nv028456rm size==0 and unaligned offset -> 0x1f
    h.reset_state()
    rc = h.call("_nv028456rm", GPU, FALCON, 0x0, BUF, 0, 0, stack_args=(0,))
    check(
        "dmem_456_zero_size",
        rc == STATUS_INVALID_ARGUMENT and h.state["events"] == [("log", "_nv047869rm", 0x0EB46C85, 0x0DCE0000)],
        str(h.state["events"]),
    )
    h.reset_state()
    rc = h.call("_nv028456rm", GPU, FALCON, 0x2, BUF, 4, 0, stack_args=(0,))
    check(
        "dmem_456_unaligned_off",
        rc == STATUS_INVALID_ARGUMENT and h.state["events"] == [("log", "_nv047869rm", 0x0EB46C85, 0x0DD61000)],
        str(h.state["events"]),
    )

    # _nv028456rm +581==0 logs 0x357 before BAR0 write and 0x375 before BAR0 read
    h.reset_state()
    h.b(FALCON + 0x581, 0)
    h.state["read_seq"] = [0xDEADBEEF]
    rc = h.call("_nv028456rm", GPU, FALCON, 0x0, BUF, 2, 0, stack_args=(1,))
    exp = [
        ("cb_2f0", 0x0, 0),
        ("log", "_nv047869rm", 0x0EB46C85, 0x03570000),
        ("log", "_nv046745rm", 0x357, 0),
        ("w", SEC2_BASE + 0x1C0, 0x02000000),
        ("log", "_nv047869rm", 0x0EB46C85, 0x03750000),
        ("log", "_nv046745rm", 0x375, 0),
        ("r", SEC2_BASE + 0x1C4, 0xDEADBEEF),
    ]
    check("dmem_456_uninit_581_logs", rc == STATUS_OK and h.state["events"] == exp, str(h.state["events"]))

    # 4. _nv028457rm non-delegated (+621=1, +650=1) validation & transfer paths
    def prep_457(dmem_sz: int = 0x100) -> None:
        h.reset_state()
        h.b(FALCON + 0x621, 1)
        h.d(FALCON + 0x650, 1)
        h.state["cb_1f8_ret"] = dmem_sz

    for label, off, size, dmem_sz, exp_ev in (
        ("zero_size", 0x0, 0, 0x100, [("log", "_nv047869rm", 0x0E5F0F21, 0x01070000)]),
        ("unaligned", 0x1, 4, 0x100, [("log", "_nv047869rm", 0x0E5F0F21, 0x010F1000)]),
        ("wrap_u32", 0xFFFFFFFC, 8, 0x100, [("log", "_nv047869rm", 0x0E5F0F21, 0x01191100)]),
        ("straddle_end", 0xFC, 8, 0x100, [("cb_1f8", 0x100), ("log", "_nv047869rm", 0x0E5F0F21, 0x01250000)]),
    ):
        prep_457(dmem_sz)
        rc = h.call("_nv028457rm", GPU, FALCON, off, BUF, size, 0, stack_args=(0,))
        check(f"dmem_457_{label}", rc == STATUS_INVALID_ARGUMENT and h.state["events"] == exp_ev, str(h.state["events"]))

    # _nv028457rm non-delegated in-bounds read (offset+size <= dmem_size, bit 28 clear, no cb_200)
    prep_457(0x100)
    h.state["cb_2f0_ret"] = 0x20
    h.state["read_seq"] = [0x11223344]
    rc = h.call("_nv028457rm", GPU, FALCON, 0xFC, BUF, 4, 0, stack_args=(1,))
    exp = [
        ("cb_1f8", 0x100),
        ("cb_2f0", 0xFC, 0x20),
        ("w", SEC2_BASE + 0x1C0, 0x02000020),
        ("r", SEC2_BASE + 0x1C4, 0x11223344),
    ]
    check(
        "dmem_457_inbounds_read",
        rc == STATUS_OK and h.state["events"] == exp and h.read_bytes(BUF, 4) == struct.pack("<I", 0x11223344),
        str(h.state["events"]),
    )

    # _nv028457rm non-delegated high region (offset >= dmem_size): cb_200=0 -> OK, cb_200=1 -> 0x3f
    for label, rets, exp_rc in (("high_ok", [0, 0], STATUS_OK), ("high_fault_word", [0, 1], STATUS_DMEM_FAULT)):
        prep_457(0x100)
        h.state["cb_2f0_ret"] = 0x20
        h.state["cb_200_rets"] = rets
        h.write_bytes(BUF, struct.pack("<2I", 0x12345678, 0x9ABCDEF0))
        rc = h.call("_nv028457rm", GPU, FALCON, 0x100, BUF, 8, 1, stack_args=(0,))
        exp = [
            ("cb_1f8", 0x100),
            ("cb_2f0", 0x100, 0x20),
            ("w", SEC2_BASE + 0x1C8, 0x11000020),
            ("w", SEC2_BASE + 0x1CC, 0x12345678),
            ("cb_200", 1, rets[0]),
            ("w", SEC2_BASE + 0x1CC, 0x9ABCDEF0),
            ("cb_200", 1, rets[1]),
        ]
        check(f"dmem_457_{label}", rc == exp_rc and h.state["events"] == exp, str(h.state["events"]))

    # _nv028457rm non-delegated high region tail write fault returns 0x3f after write-back
    prep_457(0x100)
    h.state["cb_200_rets"] = [0, 1]
    h.state["read_seq"] = [0xAABBCCDD]
    h.write_bytes(BUF, bytes.fromhex("5566"))
    rc = h.call("_nv028457rm", GPU, FALCON, 0x100, BUF, 2, 0, stack_args=(0,))
    exp = [
        ("cb_1f8", 0x100),
        ("cb_2f0", 0x100, 0),
        ("w", SEC2_BASE + 0x1C0, 0x11000000),
        ("r", SEC2_BASE + 0x1C4, 0xAABBCCDD),
        ("cb_200", 0, 0),
        ("w", SEC2_BASE + 0x1C4, 0xAABB6655),
        ("cb_200", 0, 1),
    ]
    check("dmem_457_high_tail_fault", rc == STATUS_DMEM_FAULT and h.state["events"] == exp, str(h.state["events"]))

    # 5. _nv028456rm raw PRI fault pass-through (does not fail closed in stock)
    h.reset_state()
    h.state["read_seq"] = [ERR_PRI_FAULT]
    rc = h.call("_nv028456rm", GPU, FALCON, 0x0, BUF, 4, 0, stack_args=(1,))
    exp = [("cb_2f0", 0x0, 0), ("w", SEC2_BASE + 0x1C0, 0x02000000), ("r", SEC2_BASE + 0x1C4, ERR_PRI_FAULT)]
    check(
        "dmem_456_raw_pri_passthrough",
        rc == STATUS_OK and h.state["events"] == exp and h.read_bytes(BUF, 4) == struct.pack("<I", ERR_PRI_FAULT),
        str(h.state["events"]),
    )

    # 6. _nv028523rm IMEM load across block boundary (65 words -> 2 IMEMT writes)
    words = [0x20000000 + i for i in range(65)]
    h.reset_state()
    h.write_bytes(BUF, struct.pack("<65I", *words))
    h.state["cb_2e8_ret"] = 0x100000FE  # bit 28 set, must be cleared when secure=0
    h.call("_nv028523rm", GPU, FALCON, 0x0, BUF, len(words) * 4, 0, stack_args=(0x300, 0))
    exp = [("cb_2e8", 0x0, 0x100000FE), ("w", SEC2_BASE + 0x180, 0x010000FE)]
    for i, w in enumerate(words):
        if i % 64 == 0:
            exp.append(("w", SEC2_BASE + 0x188, 3 + (i // 64)))
        exp.append(("w", SEC2_BASE + 0x184, w))
    check("imem_65w_insecure_clears_sec", h.state["events"] == exp, f"len={len(h.state['events'])}")

    # _nv028523rm secure=1 sets bit 28; port=1 uses 0x190/0x194 but still writes IMEMT(0) at 0x188
    h.reset_state()
    h.write_bytes(BUF, struct.pack("<2I", 0x10, 0x20))
    h.state["cb_2e8_ret"] = 0x00000040
    h.call("_nv028523rm", GPU, FALCON, 0x100, BUF, 8, 1, stack_args=(0x500, 1))
    exp = [
        ("cb_2e8", 0x100, 0x40),
        ("w", SEC2_BASE + 0x190, 0x11000040),
        ("w", SEC2_BASE + 0x188, 5),
        ("w", SEC2_BASE + 0x194, 0x10),
        ("w", SEC2_BASE + 0x194, 0x20),
    ]
    check("imem_secure_port1_imemt0", h.state["events"] == exp, str(h.state["events"]))

    # _nv028523rm error paths (size==0 and unaligned offset tail-call _nv047869rm)
    for label, off, size, exp_tag in (
        ("zero_size", 0x0, 0, 0x02FA0000),
        ("unaligned", 0x2, 4, 0x03021000),
    ):
        h.reset_state()
        h.state["log_ret"] = 0x77
        rc = h.call("_nv028523rm", GPU, FALCON, off, BUF, size, 0, stack_args=(0x0, 0))
        check(
            f"imem_{label}",
            rc == 0x77 and h.state["events"] == [("log", "_nv047869rm", 0x0E8D5084, exp_tag)],
            str(h.state["events"]),
        )

    # 7. _nv028674rm / _nv028672rm +581=0 logs & direct BAR0 write/read
    h.reset_state()
    h.b(FALCON + 0x581, 0)
    h.call("_nv028674rm", GPU, FALCON, 0x1C0, 0x01000000)
    exp = [
        ("log", "_nv047869rm", 0x0EB46C85, 0x03570000),
        ("log", "_nv046745rm", 0x357, 0),
        ("w", SEC2_BASE + 0x1C0, 0x01000000),
    ]
    check("leaf_write_uninit_581", h.state["events"] == exp, str(h.state["events"]))

    h.reset_state()
    h.b(FALCON + 0x581, 0)
    h.state["read_seq"] = [0x12345678]
    rc = h.call("_nv028672rm", GPU, FALCON, 0x1C4)
    exp = [
        ("log", "_nv047869rm", 0x0EB46C85, 0x03750000),
        ("log", "_nv046745rm", 0x375, 0),
        ("r", SEC2_BASE + 0x1C4, 0x12345678),
    ]
    check("leaf_read_uninit_581", rc == 0x12345678 and h.state["events"] == exp, str(h.state["events"]))

    return passed


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--binary",
        type=Path,
        default=None,
        help="Path to stock 580.178.04 nv-kernel.o_binary.",
    )
    parser.add_argument(
        "--skip-if-missing",
        action="store_true",
        help="Exit 0 if nv-kernel.o_binary is absent.",
    )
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
    print(f"OK: {passed} GP106 SEC2 boot Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
