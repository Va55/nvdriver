#!/usr/bin/env python3
"""Unicorn binary oracle for GP104 OBJSEC2 register/queue helpers.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for:
  - `_nv055749rm`: SEC2 queue-info initializer (calls `_nv055747rm`, populates
    queue counts `[4, 4, 1, 1]`, `CMDQ` `0x87a00`/`0x87a04` with stride `8`,
    `MSGQ` `0x87a30`/`0x87a34`, and clears `[info+0x8]` when `[sec2+0x509] != 0`).
  - `_nv055594rm`: SEC2 queue register getter (`0x87a00`, `0x87a04`, `0x87a30`,
    `0x87a34`; any null out-pointer returns `0x1f` `INVALID_ARGUMENT`).
  - `_nv055597rm`: SEC2 queue count getter (`4, 4, 1, 1`; any null out-pointer
    returns `0x1f` `INVALID_ARGUMENT`).
  - `_nv055648rm`: SEC2 EMEM control/data register getter (`0x87ac0 + idx*8`,
    `0x87ac4 + idx*8`; null out-pointer returns `0x1f`).
  - `_nv055741rm`: SEC2 DMEM size decoder (reads BAR0 `0x8712c`, returns
    `1 << (((val >> 21) & 0x1f) + 8)`).
  - `_nv055738rm`: SEC2 EMEM aperture size decoder (reads BAR0 `0x87abc`,
    returns `(val & 0x1ff) << 8`).
  - `_nv055822rm`: SEC2 mailbox/cmdq register getter (`0x87a50 + idx*4` for
    `idx in 0..=15`; `idx > 15` or null out-pointer returns `0x1f`).
  - `_nv055744rm`: SEC2 DMEM register getter (`0x87168`, `0x8716c`; null
    out-pointer returns `0x1f`).
  - `_nv055798rm`: SEC2 enabled-state query (reads BAR0 `0x10a500`, returns
    `((val >> 4) ^ 1) & 1`).
  - `_nv055820rm`: SEC2 mutex/table getter (`*out0 = &.data[0x72c70]`,
    `*out1 = 0x10`; null out-pointer returns `0x3d` `INVALID_POINTER`).

Fixture-supplied (hooked): `_nv055747rm` (superclass init call), `_nv053907rm`
(BAR0 32-bit read), `_nv047869rm` (diagnostic log), `_nv046745rm` (assert).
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

SEC2_CMD_HEAD = 0x87A00
SEC2_CMD_TAIL = 0x87A04
SEC2_MSG_HEAD = 0x87A30
SEC2_MSG_TAIL = 0x87A34
SEC2_EMEM_CTRL0 = 0x87AC0
SEC2_EMEM_DATA0 = 0x87AC4
SEC2_EMEM_SIZE_REG = 0x87ABC
SEC2_HWCFG_REG = 0x8712C
SEC2_DMEM_REG0 = 0x87168
SEC2_DMEM_REG1 = 0x8716C
SEC2_CMDQ_BASE = 0x87A50
SEC2_ENABLE_REG = 0x10A500

STATUS_OK = 0x00
STATUS_INVALID_ARGUMENT = 0x1F
STATUS_INVALID_POINTER = 0x3D

TEXT, RODATA, DATA, STACK, STOP, OTHER = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000,
)
GPU = DATA
OBJSEC2 = DATA + 0x5000
SEC2_HAL = DATA + 0x6000
SEC2_DESC = DATA + 0x7000
QUEUE_INFO = DATA + 0x8000
OUT0, OUT1, OUT2, OUT3 = (DATA + 0x9000 + i * 0x100 for i in range(4))

ROOTS = (
    "_nv055749rm",
    "_nv055594rm",
    "_nv055597rm",
    "_nv055648rm",
    "_nv055741rm",
    "_nv055738rm",
    "_nv055822rm",
    "_nv055744rm",
    "_nv055798rm",
    "_nv055820rm",
)
HOOKED = ("_nv055747rm", "_nv053907rm", "_nv047869rm", "_nv046745rm")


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
            self.by_name = {s.name: s for s in symbols if s.name}
            text = bytearray(elf.get_section_by_name(".text").data())
            rodata = elf.get_section_by_name(".rodata").data()
            self.elf_data = elf.get_section_by_name(".data").data()
            text_shndx = elf.get_section_index(".text")
            rodata_shndx = elf.get_section_index(".rodata")
            self.data_shndx = elf.get_section_index(".data")
            starts = sorted(
                (s["st_value"], s["st_size"], s.name)
                for s in symbols
                if s["st_shndx"] == text_shndx and s["st_size"]
            )
            relocations = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in elf.get_section_by_name(".rela.text").iter_relocations()
            )

        offsets = [r[0] for r in relocations]
        entries = {start: name for start, _, name in starts}

        def other_addr(sym) -> int:
            sec = sym["st_shndx"]
            return OTHER + ((sec if isinstance(sec, int) else 0xFF) << 24) + sym["st_value"]

        executed: set[str] = set()
        pending = list(ROOTS)
        while pending:
            name = pending.pop()
            if name in executed or name in HOOKED:
                continue
            executed.add(name)
            sym = self.by_name[name]
            start, size = sym["st_value"], sym["st_size"]
            for off, kind, idx, addend in relocations[
                bisect.bisect_left(offsets, start) : bisect.bisect_left(offsets, start + size)
            ]:
                target = symbols[idx]
                if target["st_shndx"] == rodata_shndx:
                    address = RODATA + target["st_value"]
                elif target["st_shndx"] != text_shndx:
                    address = other_addr(target)
                else:
                    address = TEXT + target["st_value"]
                    if off > 0 and kind in (2, 4) and text[off - 1] in (0xE8, 0xE9):
                        callee = entries.get(target["st_value"] + addend + 4)
                        if callee and callee not in HOOKED:
                            pending.append(callee)
                value = address + addend
                if kind in (2, 4):
                    value -= TEXT + off
                elif kind != 11:
                    raise RuntimeError(f"unsupported relocation kind {kind} in {name}+{off - start:#x}")
                if not (-0x80000000 <= value <= 0x7FFFFFFF):
                    raise RuntimeError(
                        f"relocation value {value:#x} out of int32 range in {name}+{off - start:#x} (sym={target.name})"
                    )
                struct.pack_into("<i", text, off, value)

        self.cpu = Uc(UC_ARCH_X86, UC_MODE_64)
        for addr, size in (
            (TEXT, (len(text) + 4095) & ~4095),
            (RODATA, (len(rodata) + 4095) & ~4095),
            (DATA, 0x20000),
            (STACK, 0x10000),
            (STOP, 0x1000),
        ):
            self.cpu.mem_map(addr, size)
        self.cpu.mem_write(TEXT, bytes(text))
        self.cpu.mem_write(RODATA, rodata)

        self.hooks = {TEXT + self.by_name[name]["st_value"]: name for name in HOOKED}
        self.bar0: dict[int, int] = {}
        self.reads: list[int] = []
        self.super_calls: list[tuple[int, int]] = []
        self.diag_calls: list[tuple[int, int]] = []
        self.assert_calls: list[int] = []
        self.cpu.hook_add(UC_HOOK_CODE, self._on_code)

    def _ret(self, value: int = 0) -> None:
        sp = self.cpu.reg_read(self._rsp)
        ret = struct.unpack("<Q", self.cpu.mem_read(sp, 8))[0]
        self.cpu.reg_write(self._rsp, sp + 8)
        self.cpu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        self.cpu.reg_write(self._rip, ret)

    def _on_code(self, _uc, addr: int, _size: int, _data) -> None:
        name = self.hooks.get(addr)
        if name is None:
            return
        args = [self.cpu.reg_read(reg) for reg in self.arg_regs]
        if name == "_nv055747rm":
            self.super_calls.append((args[0], args[1]))
            self._ret(0)
        elif name == "_nv053907rm":
            reg = args[3] & 0xFFFFFFFF
            self.reads.append(reg)
            self._ret(self.bar0.get(reg, 0))
        elif name == "_nv047869rm":
            self.diag_calls.append((args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            self._ret(0)
        elif name == "_nv046745rm":
            self.assert_calls.append(args[0] & 0xFFFFFFFF)
            self._ret(0)

    def write_u32(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def write_u64(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))

    def read_u8(self, addr: int) -> int:
        return self.cpu.mem_read(addr, 1)[0]

    def read_u32(self, addr: int) -> int:
        return struct.unpack("<I", self.cpu.mem_read(addr, 4))[0]

    def read_u64(self, addr: int) -> int:
        return struct.unpack("<Q", self.cpu.mem_read(addr, 8))[0]

    def call(self, symbol: str, *args: int, clear_data: bool = True) -> int:
        if clear_data:
            self.cpu.mem_write(DATA, b"\x00" * 0x20000)
        self.reads.clear()
        self.super_calls.clear()
        self.diag_calls.clear()
        self.assert_calls.clear()
        for reg, val in zip(self.arg_regs, args):
            self.cpu.reg_write(reg, val)
        sp = STACK + 0xF000
        self.cpu.mem_write(sp, struct.pack("<Q", STOP))
        self.cpu.reg_write(self._rsp, sp)
        self.cpu.reg_write(self._rbp, STACK + 0xD000)
        self.cpu.reg_write(self._rax, 0)
        entry = TEXT + self.by_name[symbol]["st_value"]
        self.cpu.emu_start(entry, STOP, count=200000)
        return self.cpu.reg_read(self._rax) & 0xFFFFFFFF


def run_checks(binary_path: Path) -> int:
    harness = OracleHarness(binary_path)
    passed = 0
    failed = 0

    def check(label: str, cond: bool, detail: str = "") -> None:
        nonlocal passed, failed
        if cond:
            passed += 1
        else:
            failed += 1
            msg = f"FAIL: {label}"
            if detail:
                msg += f" ({detail})"
            print(msg, file=sys.stderr)

    def setup_queue_init(enabled: bool) -> None:
        harness.cpu.mem_write(DATA, b"\x00" * 0x20000)
        harness.write_u64(OBJSEC2 + 0x1B8, SEC2_HAL)
        harness.write_u64(SEC2_HAL + 0x18, SEC2_DESC)
        harness.write_u64(SEC2_DESC + 0x610, QUEUE_INFO)
        harness.write_u32(QUEUE_INFO + 0x8, 0xDEADBEEF)
        harness.cpu.mem_write(OBJSEC2 + 0x509, bytes([1 if enabled else 0]))

    # 1. _nv055749rm: queue info init (enabled vs disabled)
    setup_queue_init(enabled=True)
    harness.call("_nv055749rm", GPU, OBJSEC2, clear_data=False)
    check("init_enabled_super_call", harness.super_calls == [(GPU, OBJSEC2)], repr(harness.super_calls))
    check("init_enabled_counts", harness.cpu.mem_read(QUEUE_INFO + 0x2, 4) == bytes([4, 4, 1, 1]))
    check("init_enabled_cmdq_head", harness.read_u64(QUEUE_INFO + 0x10) == 0x800087A00)
    check("init_enabled_cmdq_tail", harness.read_u64(QUEUE_INFO + 0x18) == 0x800087A04)
    check("init_enabled_msgq_head", harness.read_u32(QUEUE_INFO + 0x20) == SEC2_MSG_HEAD)
    check("init_enabled_msgq_tail", harness.read_u32(QUEUE_INFO + 0x28) == SEC2_MSG_TAIL)
    check("init_enabled_clears_0x8", harness.read_u32(QUEUE_INFO + 0x8) == 0)
    check("init_enabled_no_diag", harness.diag_calls == [] and harness.assert_calls == [])

    setup_queue_init(enabled=False)
    harness.call("_nv055749rm", GPU, OBJSEC2, clear_data=False)
    check("init_disabled_super_call", harness.super_calls == [(GPU, OBJSEC2)])
    check("init_disabled_preserves_0x8", harness.read_u32(QUEUE_INFO + 0x8) == 0xDEADBEEF)
    check("init_disabled_leaves_cmdq_zero", harness.read_u64(QUEUE_INFO + 0x10) == 0)
    check("init_disabled_no_diag", harness.diag_calls == [] and harness.assert_calls == [])

    # 2. _nv055594rm: queue register getter
    rc = harness.call("_nv055594rm", GPU, OBJSEC2, OUT0, OUT1, OUT2, OUT3)
    check("queue_regs_ok", rc == STATUS_OK)
    check(
        "queue_regs_values",
        (
            harness.read_u32(OUT0),
            harness.read_u32(OUT1),
            harness.read_u32(OUT2),
            harness.read_u32(OUT3),
        )
        == (SEC2_CMD_HEAD, SEC2_CMD_TAIL, SEC2_MSG_HEAD, SEC2_MSG_TAIL),
    )
    for idx in range(4):
        ptrs = [OUT0, OUT1, OUT2, OUT3]
        ptrs[idx] = 0
        rc = harness.call("_nv055594rm", GPU, OBJSEC2, *ptrs)
        check(f"queue_regs_null_{idx}", rc == STATUS_INVALID_ARGUMENT and len(harness.diag_calls) == 1)

    # 3. _nv055597rm: queue count getter
    rc = harness.call("_nv055597rm", GPU, OBJSEC2, OUT0, OUT1, OUT2, OUT3)
    check("queue_counts_ok", rc == STATUS_OK)
    check(
        "queue_counts_values",
        (
            harness.read_u8(OUT0),
            harness.read_u8(OUT1),
            harness.read_u8(OUT2),
            harness.read_u8(OUT3),
        )
        == (4, 4, 1, 1),
    )
    for idx in range(4):
        ptrs = [OUT0, OUT1, OUT2, OUT3]
        ptrs[idx] = 0
        rc = harness.call("_nv055597rm", GPU, OBJSEC2, *ptrs)
        check(f"queue_counts_null_{idx}", rc == STATUS_INVALID_ARGUMENT and len(harness.diag_calls) == 1)

    # 4. _nv055648rm: EMEM control/data registers
    for idx in (0, 1, 3):
        rc = harness.call("_nv055648rm", GPU, OBJSEC2, idx, OUT0, OUT1)
        check(f"emem_regs_ok_{idx}", rc == STATUS_OK)
        check(
            f"emem_regs_val_{idx}",
            (harness.read_u32(OUT0), harness.read_u32(OUT1))
            == (SEC2_EMEM_CTRL0 + idx * 8, SEC2_EMEM_DATA0 + idx * 8),
        )
    check("emem_regs_null_ctrl", harness.call("_nv055648rm", GPU, OBJSEC2, 0, 0, OUT1) == STATUS_INVALID_ARGUMENT)
    check("emem_regs_null_data", harness.call("_nv055648rm", GPU, OBJSEC2, 0, OUT0, 0) == STATUS_INVALID_ARGUMENT)

    # 5. _nv055741rm: DMEM size from HWCFG (0x8712c) bits [25:21]
    # Note: 32-bit x86 `shl eax, cl` masks shift count by 0x1f, so field=31 wraps to 0x80.
    for field in (0, 1, 4, 10, 0x1F):
        harness.bar0 = {SEC2_HWCFG_REG: (field << 21) | 0x0010_0055}
        val = harness.call("_nv055741rm", GPU, OBJSEC2)
        expected = 1 << ((field + 8) & 0x1F)
        check(
            f"hwcfg_dmem_size_{field}",
            val == expected and harness.reads == [SEC2_HWCFG_REG],
            f"got {val:#x} want {expected:#x}",
        )

    # 6. _nv055738rm: EMEM aperture size from 0x87abc bits [8:0]
    for raw in (0, 1, 0x10, 0x1FF, 0xFFFF_FE2A):
        harness.bar0 = {SEC2_EMEM_SIZE_REG: raw}
        val = harness.call("_nv055738rm", GPU, OBJSEC2)
        expected = (raw & 0x1FF) << 8
        check(
            f"emem_aperture_{raw:#x}",
            val == expected and harness.reads == [SEC2_EMEM_SIZE_REG],
            f"got {val:#x} want {expected:#x}",
        )

    # 7. _nv055822rm: mailbox/cmdq register getter (0..=15)
    for idx in (0, 7, 15):
        rc = harness.call("_nv055822rm", GPU, OBJSEC2, idx, OUT0)
        check(f"cmdq_reg_ok_{idx}", rc == STATUS_OK and harness.read_u32(OUT0) == SEC2_CMDQ_BASE + idx * 4)
    check("cmdq_reg_oob_16", harness.call("_nv055822rm", GPU, OBJSEC2, 16, OUT0) == STATUS_INVALID_ARGUMENT)
    check("cmdq_reg_null", harness.call("_nv055822rm", GPU, OBJSEC2, 0, 0) == STATUS_INVALID_ARGUMENT)

    # 8. _nv055744rm: DMEM head/tail registers
    rc = harness.call("_nv055744rm", GPU, OBJSEC2, OUT0, OUT1)
    check(
        "dmem_regs_ok",
        rc == STATUS_OK and harness.read_u32(OUT0) == SEC2_DMEM_REG0 and harness.read_u32(OUT1) == SEC2_DMEM_REG1,
    )
    check("dmem_regs_null_0", harness.call("_nv055744rm", GPU, OBJSEC2, 0, OUT1) == STATUS_INVALID_ARGUMENT)
    check("dmem_regs_null_1", harness.call("_nv055744rm", GPU, OBJSEC2, OUT0, 0) == STATUS_INVALID_ARGUMENT)

    # 9. _nv055798rm: enabled query from 0x10a500 bit 4 (active low)
    for raw, want in ((0x00, 1), (0x10, 0), (0xFF, 0), (0xEF, 1)):
        harness.bar0 = {SEC2_ENABLE_REG: raw}
        val = harness.call("_nv055798rm", GPU, OBJSEC2)
        check(f"sec2_enabled_{raw:#x}", val == want and harness.reads == [SEC2_ENABLE_REG], f"got {val}")

    # 10. _nv055820rm: returns &.data[0x72c70] (16-byte table), length 0x10; null -> 0x3d
    harness.cpu.mem_write(DATA, b"\x00" * 0x20000)
    harness.write_u64(OUT0, 0x1122334455667788)
    expected_table_ptr = OTHER + (harness.data_shndx << 24) + 0x72C70
    expected_table_bytes = bytes.fromhex("2c1b1c1d1e1f202322252c2c2c2c2c2c")
    rc = harness.call("_nv055820rm", GPU, OBJSEC2, OUT0, OUT1, clear_data=False)
    check(
        "defaults_ok",
        rc == STATUS_OK
        and harness.read_u64(OUT0) == expected_table_ptr
        and harness.read_u32(OUT1) == 0x10
        and harness.elf_data[0x72C70 : 0x72C80] == expected_table_bytes,
        f"rc={rc:#x} out0={harness.read_u64(OUT0):#x} want={expected_table_ptr:#x} out1={harness.read_u32(OUT1):#x}",
    )
    check(
        "defaults_null_0",
        harness.call("_nv055820rm", GPU, OBJSEC2, 0, OUT1) == STATUS_INVALID_POINTER
        and len(harness.diag_calls) == 1
        and harness.assert_calls == [0x250],
    )
    check(
        "defaults_null_1",
        harness.call("_nv055820rm", GPU, OBJSEC2, OUT0, 0) == STATUS_INVALID_POINTER
        and len(harness.diag_calls) == 1
        and harness.assert_calls == [0x251],
    )

    print(f"GP104 OBJSEC2 binary oracle: {passed}/{passed + failed} checks passed")
    return 0 if failed == 0 else 1


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--binary", type=Path, default=None, help="Path to stock 580.178.04 nv-kernel.o_binary.")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 if nv-kernel.o_binary is absent.")
    args = parser.parse_args()
    binary_path = args.binary if args.binary is not None else resolve_580_binary()
    if not binary_path.is_file():
        msg = f"reference 580.178.04 binary not found: {binary_path}"
        if args.skip_if_missing and args.binary is None:
            print(f"SKIP: {msg}")
            return 0
        print(f"ERROR: {msg}", file=sys.stderr)
        return 1
    verify_580_binary(binary_path, REFERENCE_580_SHA256)
    return run_checks(binary_path)


if __name__ == "__main__":
    raise SystemExit(main())
