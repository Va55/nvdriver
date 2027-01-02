#!/usr/bin/env python3
"""Unicorn binary oracle for GP104 GDDR5 mclk latch and FBPA rank sequencing.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for:
  - `_nv017309rm` (OBJBIF slot `0x328`): RMW `NV_XVE_PRIV_XV_0` (`0x88150`)
    bits `[26:25]`; sets `0x0600_0000` when enabled (logging diagnostic
    `0xe59ecb0`/`0x3950000`), clears `[26:25]` otherwise, returns `0`.
  - `_nv017074rm` (OBJBIF slot `0x728`): RMW `NV_XP_B980` (`0x8b980`) bits
    `[23:16]`; writes `0x0002_0000` when `keep_enabled == 0`, clears
    `[23:16]` when `keep_enabled != 0`.
  - `_nv017833rm` (OBJBIF slot `0x538`): RMW `NV_XP_B900` (`0x8b900`) bits
    `[31:26]`; fallback encodes `(hi << 28) | ((lo << 26) & 0x0c00_0000)`,
    and `[bif+0xa42] != 0` selects per-mode table entries `[bif+0xa44..0xa4b]`
    gated by `[bif+0x954..0x956]` for modes `2..=4`.
  - `_nv017819rm` (OBJBIF slot `0x630`): checks `[(*_nv029075rm+0x208)+0x65]`,
    returns `0x56` (`NOT_SUPPORTED`) with no BAR0 access if zero; otherwise
    RMWs `0x88a10` (preserving bits `[31:29]` and `[15:13]`), triggers
    `0x88a20 | 1`, and polls `0x88a20[0] == 0` via `_nv059509rm`/`_nv059505rm`.
    Note: stock writes `0x88a10` and `0x88a20 | 1` without a busy check
    (intentional divergence `SD-5070` in `gp104_mclk_latch.rs`).
  - `_nv045584rm` (OBJFB slot `0x6d0`): FBPA address decoder for broadcast
    (`0x9a0000 + off`), unicast (`0x900000 + fbp*0x4000 + off`), and alt
    unicast (`0x980000 + fbp*0x4000 + off`), masking `off & 0x3fff`.
  - `_nv045532rm` (OBJFB slot `0x790`): selects FBPA `0x50` rank value
    `0x1000` for `1 <= pstate_level <= 32` else `0x400`, then RMWs bits
    `[12:8]` (`0x1f00`) across each set bit `0..16` of the active FBP mask
    returned by `[gpu+0x3a0]`, invoking the real `_nv045584rm` via `[fb+0x6d0]`.

Fixture-supplied (hooked): `_nv053907rm` (BAR0 read32), `_nv053912rm` (BAR0
write32), `_nv047869rm` (diagnostic log), `_nv046745rm` (assert),
`_nv059509rm`/`_nv059505rm` (timeout init/check), `[gpu+0x3a0]` (active FBP
mask), and the global pointer `_nv029075rm`. No hardware is touched.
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

REG_XVE_XV_0 = 0x88150
REG_XP_B900 = 0x8B900
REG_XP_B980 = 0x8B980
REG_SUBSTATE_88A10 = 0x88A10
REG_SUBSTATE_88A20 = 0x88A20
FBPA_BROADCAST_050 = 0x9A0050

STATUS_OK = 0x00
STATUS_NOT_SUPPORTED = 0x56
STATUS_TIMEOUT = 0x65

TEXT, RODATA, DATA, STACK, STOP, OTHER = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000,
)
GPU = DATA
GPU_BAR0_CTX = GPU + 0x4120
OBJBIF = DATA + 0x6000
OBJFB = DATA + 0x8000
GLOBAL_CFG_PTR = DATA + 0x10000
SYS_OBJ = DATA + 0x10100
SUBSTATE_OBJ = DATA + 0x10400

INDIRECT = STOP + 0x100
GET_FBP_MASK = STOP + 0x200

ROOTS = (
    "_nv017309rm",
    "_nv017074rm",
    "_nv017833rm",
    "_nv017819rm",
    "_nv045584rm",
    "_nv045532rm",
)
HOOKED = (
    "_nv053907rm",
    "_nv053912rm",
    "_nv047869rm",
    "_nv046745rm",
    "_nv059509rm",
    "_nv059505rm",
)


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
            text_shndx = elf.get_section_index(".text")
            rodata_shndx = elf.get_section_index(".rodata")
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
                if target.name == "__x86_indirect_thunk_rax":
                    address = INDIRECT
                elif target.name == "_nv029075rm":
                    address = GLOBAL_CFG_PTR
                elif target["st_shndx"] == rodata_shndx:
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

        self.state: dict = {}
        self.reset_state()

        self.cpu.hook_add(
            UC_HOOK_CODE,
            lambda emu, _a, _s, _u: emu.reg_write(self._rip, emu.reg_read(self._rax)),
            begin=INDIRECT, end=INDIRECT,
        )
        for name in HOOKED:
            entry = TEXT + self.by_name[name]["st_value"]
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=entry, end=entry)
        self.cpu.hook_add(
            UC_HOOK_CODE, self._make_hook("GET_FBP_MASK"), begin=GET_FBP_MASK, end=GET_FBP_MASK,
        )

    def reset_state(self) -> None:
        self.state = {
            "regs": {},
            "reads": [],
            "writes": [],
            "bar0_ctxs": [],
            "diags": [],
            "asserts": [],
            "timeout_inits": 0,
            "timeout_checks": [],
            "timeout_status": STATUS_OK,
            "timeout_fail_after": None,
            "clear_a20_after_polls": 1,
            "a20_poll_reads": 0,
            "fbp_mask": 0x0F,
        }
        self.cpu.mem_write(DATA, bytes(0x12000))
        self.q(GLOBAL_CFG_PTR, SYS_OBJ)
        self.q(SYS_OBJ + 0x208, SUBSTATE_OBJ)
        self.cpu.mem_write(SUBSTATE_OBJ + 0x65, b"\x01")
        self.q(GPU + 0x3A0, GET_FBP_MASK)
        self.q(OBJFB + 0x6D0, TEXT + self.by_name["_nv045584rm"]["st_value"])

    def _leave(self, emu, value: int = 0) -> None:
        sp = emu.reg_read(self._rsp)
        ret = struct.unpack("<Q", emu.mem_read(sp, 8))[0]
        emu.reg_write(self._rsp, sp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, ret)

    def _make_hook(self, name: str):
        def run(emu, _address, _size, _unused) -> None:
            args = [emu.reg_read(r) for r in self.arg_regs]
            ret = 0
            if name == "_nv053907rm":
                self.state["bar0_ctxs"].append(args[0])
                reg = args[3] & 0xFFFFFFFF
                self.state["reads"].append(reg)
                val = self.state["regs"].get(reg, 0) & 0xFFFFFFFF
                if reg == REG_SUBSTATE_88A20 and self.state["timeout_inits"] > 0 and (val & 1):
                    self.state["a20_poll_reads"] += 1
                    limit = self.state["clear_a20_after_polls"]
                    if limit is not None and self.state["a20_poll_reads"] >= limit:
                        val &= ~1
                        self.state["regs"][reg] = val
                ret = val
            elif name == "_nv053912rm":
                self.state["bar0_ctxs"].append(args[0])
                reg = args[3] & 0xFFFFFFFF
                val = args[4] & 0xFFFFFFFF
                self.state["writes"].append((reg, val))
                self.state["regs"][reg] = val
            elif name == "_nv047869rm":
                self.state["diags"].append((args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv046745rm":
                self.state["asserts"].append(args[0] & 0xFFFFFFFF)
            elif name == "_nv059509rm":
                self.state["timeout_inits"] += 1
            elif name == "_nv059505rm":
                self.state["timeout_checks"].append(args[2] & 0xFFFFFFFF)
                fail_after = self.state["timeout_fail_after"]
                if fail_after is not None and len(self.state["timeout_checks"]) >= fail_after:
                    ret = STATUS_TIMEOUT
                else:
                    ret = self.state["timeout_status"]
            elif name == "GET_FBP_MASK":
                ret = self.state["fbp_mask"] & 0xFFFFFFFFFFFFFFFF
            else:
                raise RuntimeError(f"unexpected hook: {name}")
            self._leave(emu, ret)

        return run

    def q(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))

    def call(self, symbol: str, *arguments: int) -> int:
        for i, reg in enumerate(self.arg_regs):
            self.cpu.reg_write(reg, arguments[i] if i < len(arguments) else 0)
        rsp = STACK + 0xF000
        self.cpu.reg_write(self._rsp, rsp)
        self.cpu.reg_write(self._rbp, STACK + 0xD000)
        self.cpu.reg_write(self._rax, 0)
        self.cpu.mem_write(rsp, struct.pack("<Q", STOP))
        self.cpu.emu_start(TEXT + self.by_name[symbol]["st_value"], STOP, count=200000)
        if self.cpu.reg_read(self._rip) != STOP:
            raise RuntimeError(f"{symbol} did not return to STOP")
        return self.cpu.reg_read(self._rax) & 0xFFFFFFFF


def run_checks(h: OracleHarness) -> tuple[int, int]:
    passed = 0
    failed = 0

    def check(label: str, cond: bool, detail: str = "") -> None:
        nonlocal passed, failed
        if cond:
            passed += 1
        else:
            failed += 1
            msg = f"FAIL [{label}]"
            if detail:
                msg += f": {detail}"
            print(msg, file=sys.stderr)

    # 1. _nv017309rm: RMW NV_XVE_PRIV_XV_0 (0x88150) bits [26:25]
    for label, init_val, enable, want, want_diags in (
        ("enable_safe", 0xE000_0195, 1, 0xE600_0195, [(0xE59ECB0, 0x3950000)]),
        ("enable_preserves_other", 0x99FF_FE6A, 1, 0x9FFF_FE6A, [(0xE59ECB0, 0x3950000)]),
        ("disable_clears_gate", 0xE600_0195, 0, 0xE000_0195, []),
        ("disable_all_ones", 0xFFFF_FFFF, 0, 0xF9FF_FFFF, []),
    ):
        h.reset_state()
        h.state["regs"][REG_XVE_XV_0] = init_val
        rc = h.call("_nv017309rm", GPU, OBJBIF, enable)
        check(
            f"xv_gate_{label}",
            rc == STATUS_OK
            and h.state["reads"] == [REG_XVE_XV_0]
            and h.state["writes"] == [(REG_XVE_XV_0, want)]
            and h.state["bar0_ctxs"] == [GPU_BAR0_CTX, GPU_BAR0_CTX]
            and h.state["diags"] == want_diags,
            f"rc={rc:#x} writes={h.state['writes']} diags={h.state['diags']}",
        )

    # 2. _nv017074rm: RMW NV_XP_B980 (0x8b980) bits [23:16]
    for label, init_val, keep_enabled, want in (
        ("gate_off", 0x02A5_A043, 0, 0x0202_A043),
        ("gate_off_all_ones", 0xFFFF_FFFF, 0, 0xFF02_FFFF),
        ("keep_on", 0x02A5_A043, 1, 0x0200_A043),
        ("keep_on_all_ones", 0xFFFF_FFFF, 1, 0xFF00_FFFF),
    ):
        h.reset_state()
        h.state["regs"][REG_XP_B980] = init_val
        rc = h.call("_nv017074rm", GPU, OBJBIF, keep_enabled)
        check(
            f"xp_link_gate_{label}",
            rc == STATUS_OK
            and h.state["reads"] == [REG_XP_B980]
            and h.state["writes"] == [(REG_XP_B980, want)]
            and h.state["bar0_ctxs"] == [GPU_BAR0_CTX, GPU_BAR0_CTX],
            f"rc={rc:#x} writes={h.state['writes']}",
        )

    # 3. _nv017833rm: RMW NV_XP_B900 (0x8b900) bits [31:26]
    for label, init_val, hi, lo, mode, want in (
        ("fallback_p0", 0x53FF_0000, 0x0A, 0x02, 0, 0xABFF_0000),
        ("fallback_clear", 0xFFFF_FFFF, 0x00, 0x00, 2, 0x03FF_FFFF),
        ("fallback_masks_lo", 0x00AA_55AA, 0x05, 0xFF, 4, 0x5CAA_55AA),
    ):
        h.reset_state()
        h.state["regs"][REG_XP_B900] = init_val
        rc = h.call("_nv017833rm", GPU, OBJBIF, hi, lo, mode)
        check(
            f"xp_b900_{label}",
            rc == STATUS_OK
            and h.state["reads"] == [REG_XP_B900]
            and h.state["writes"] == [(REG_XP_B900, want)],
            f"rc={rc:#x} writes={h.state['writes']} want={want:#x}",
        )

    for mode, gate_off, hi_off, lo_off, gate_on, hi, lo, want in (
        (1, None, 0xA44, 0xA45, True, 0x0C, 0x01, 0xC7FF_0000),
        (2, 0x954, 0xA46, 0xA47, False, 0x09, 0x03, 0x03FF_0000),
        (2, 0x954, 0xA46, 0xA47, True, 0x09, 0x03, 0x9FFF_0000),
        (3, 0x955, 0xA48, 0xA49, False, 0x06, 0x02, 0x03FF_0000),
        (3, 0x955, 0xA48, 0xA49, True, 0x06, 0x02, 0x6BFF_0000),
        (4, 0x956, 0xA4A, 0xA4B, False, 0x03, 0x01, 0x03FF_0000),
        (4, 0x956, 0xA4A, 0xA4B, True, 0x03, 0x01, 0x37FF_0000),
    ):
        h.reset_state()
        h.state["regs"][REG_XP_B900] = 0x53FF_0000
        h.cpu.mem_write(OBJBIF + 0xA42, b"\x01")
        if gate_off is not None:
            h.cpu.mem_write(OBJBIF + gate_off, bytes([1 if gate_on else 0]))
        h.cpu.mem_write(OBJBIF + hi_off, bytes([hi]))
        h.cpu.mem_write(OBJBIF + lo_off, bytes([lo]))
        rc = h.call("_nv017833rm", GPU, OBJBIF, 0x0F, 0x03, mode)
        check(
            f"xp_b900_table_m{mode}_{'on' if gate_on else 'off'}",
            rc == STATUS_OK
            and h.state["reads"] == [REG_XP_B900]
            and h.state["writes"] == [(REG_XP_B900, want)],
            f"rc={rc:#x} reads={h.state['reads']} writes={h.state['writes']} want={want:#x}",
        )

    h.reset_state()
    h.state["regs"][REG_XP_B900] = 0x53FF_0000
    h.cpu.mem_write(OBJBIF + 0xA42, b"\x01")
    rc = h.call("_nv017833rm", GPU, OBJBIF, 0x0A, 0x02, 5)
    check(
        "xp_b900_table_mode5_fallback",
        rc == STATUS_OK
        and h.state["reads"] == [REG_XP_B900]
        and h.state["writes"] == [(REG_XP_B900, 0xABFF_0000)],
    )

    # 4. _nv017819rm: substate timing (0x88a10) + trigger/poll (0x88a20[0])
    h.reset_state()
    h.cpu.mem_write(SUBSTATE_OBJ + 0x65, b"\x00")
    rc = h.call("_nv017819rm", GPU, OBJBIF, 30, 2, 30, 2)
    check(
        "substate_unsupported",
        rc == STATUS_NOT_SUPPORTED
        and not h.state["reads"]
        and not h.state["writes"]
        and h.state["diags"] == [(0xE63AC7F, 0x27B0000)],
        f"rc={rc:#x} reads={h.state['reads']} diags={h.state['diags']}",
    )

    for label, init_a10, init_a20, fields, want_a10 in (
        ("p0_timing", 0x0864_0864, 0x0600, (30, 2, 30, 2), 0x081E_081E),
        ("p8_timing", 0x081E_081E, 0x0600, (100, 2, 100, 2), 0x0864_0864),
        ("preserves_reserved_bits", 0xA000_E000, 0x0600, (0, 0, 0, 0), 0xA000_E000),
        ("masks_overflow_fields", 0xFFFF_FFFF, 0x0600, (0x7FF, 0xF, 0x7FF, 0xF), 0xFFFF_FFFF),
    ):
        h.reset_state()
        h.state["regs"][REG_SUBSTATE_88A10] = init_a10
        h.state["regs"][REG_SUBSTATE_88A20] = init_a20
        rc = h.call("_nv017819rm", GPU, OBJBIF, *fields)
        check(
            f"substate_{label}",
            rc == STATUS_OK
            and h.state["reads"] == [REG_SUBSTATE_88A10, REG_SUBSTATE_88A20, REG_SUBSTATE_88A20]
            and h.state["writes"] == [(REG_SUBSTATE_88A10, want_a10), (REG_SUBSTATE_88A20, init_a20 | 1)]
            and h.state["timeout_inits"] == 1
            and h.state["timeout_checks"] == []
            and not h.state["diags"],
            f"rc={rc:#x} writes={h.state['writes']} want_a10={want_a10:#x}",
        )

    h.reset_state()
    h.state["regs"][REG_SUBSTATE_88A10] = 0x0864_0864
    h.state["regs"][REG_SUBSTATE_88A20] = 0x0600
    h.state["clear_a20_after_polls"] = 3
    rc = h.call("_nv017819rm", GPU, OBJBIF, 30, 2, 30, 2)
    check(
        "substate_poll_delayed_clear",
        rc == STATUS_OK
        and h.state["reads"] == [REG_SUBSTATE_88A10] + [REG_SUBSTATE_88A20] * 4
        and h.state["a20_poll_reads"] == 3
        and h.state["timeout_checks"] == [0x2A3, 0x2A3]
        and not h.state["diags"],
    )

    # Stock divergence SD-5070: stock does NOT reject busy 0x88a20[0] == 1.
    h.reset_state()
    h.state["regs"][REG_SUBSTATE_88A10] = 0x0864_0864
    h.state["regs"][REG_SUBSTATE_88A20] = 0x0601
    rc = h.call("_nv017819rm", GPU, OBJBIF, 30, 2, 30, 2)
    check(
        "substate_busy_no_guard_sd5070",
        rc == STATUS_OK
        and h.state["reads"] == [REG_SUBSTATE_88A10, REG_SUBSTATE_88A20, REG_SUBSTATE_88A20]
        and h.state["writes"] == [(REG_SUBSTATE_88A10, 0x081E_081E), (REG_SUBSTATE_88A20, 0x0601)],
    )

    h.reset_state()
    h.state["regs"][REG_SUBSTATE_88A10] = 0x0864_0864
    h.state["regs"][REG_SUBSTATE_88A20] = 0x0600
    h.state["clear_a20_after_polls"] = None
    h.state["timeout_fail_after"] = 2
    rc = h.call("_nv017819rm", GPU, OBJBIF, 30, 2, 30, 2)
    check(
        "substate_poll_timeout",
        rc == STATUS_TIMEOUT
        and h.state["reads"] == [REG_SUBSTATE_88A10] + [REG_SUBSTATE_88A20] * 3
        and h.state["timeout_checks"] == [0x2A3, 0x2A3]
        and h.state["diags"] == [(0xE63AC7F, 0x2A70000)],
        f"rc={rc:#x} checks={h.state['timeout_checks']} diags={h.state['diags']}",
    )

    # 5. _nv045584rm: FBPA register address calculation
    for off in (0x0, 0x50, 0x3FFF, 0x14050):
        masked = off & 0x3FFF
        h.reset_state()
        got = h.call("_nv045584rm", GPU, OBJFB, 0, 0, off)
        check(
            f"fbpa_addr_bc_{off:#x}",
            got == 0x9A0000 + masked and not h.state["diags"] and not h.state["asserts"],
            f"got={got:#x}",
        )
        for fbp in range(4):
            h.reset_state()
            u = h.call("_nv045584rm", GPU, OBJFB, 1, fbp, off)
            u_clean = not h.state["diags"] and not h.state["asserts"]
            h.reset_state()
            ua = h.call("_nv045584rm", GPU, OBJFB, 2, fbp, off)
            check(
                f"fbpa_addr_u_{fbp}_{off:#x}",
                u == 0x900000 + fbp * 0x4000 + masked
                and ua == 0x980000 + fbp * 0x4000 + masked
                and u_clean
                and not h.state["diags"]
                and not h.state["asserts"],
                f"u={u:#x} ua={ua:#x}",
            )

    h.reset_state()
    got = h.call("_nv045584rm", GPU, OBJFB, 0, 1, 0x50)
    check(
        "fbpa_addr_bc_nonzero_fbp_asserts",
        got == FBPA_BROADCAST_050
        and h.state["diags"] == [(0xE4DDAE8, 0x660000)]
        and h.state["asserts"] == [0x66],
    )

    h.reset_state()
    got = h.call("_nv045584rm", GPU, OBJFB, 3, 0, 0x50)
    check(
        "fbpa_addr_invalid_mode",
        got == 0xFFFF_FFFF
        and h.state["diags"] == [(0xE4DDAE8, 0x711000), (0xE4DDAE8, 0x730000)]
        and h.state["asserts"] == [0x73],
    )

    # 6. _nv045532rm: FBPA 0x50 rank [12:8] across active FBP mask (calls real _nv045584rm)
    for level, want_rank in (
        (0, 0x0400),
        (1, 0x1000),
        (16, 0x1000),
        (32, 0x1000),
        (33, 0x0400),
        (0xFFFF_FFFF, 0x0400),
    ):
        h.reset_state()
        h.state["fbp_mask"] = 0x0F
        defaults = {
            0x900050: 0xFF00_04E3,
            0x904050: 0xFF00_1FE7,
            0x908050: 0xFF00_00F1,
            0x90C050: 0xA5A5_1BF5,
        }
        h.state["regs"].update(defaults)
        h.call("_nv045532rm", GPU, OBJFB, level)
        want_writes = [(a, (v & ~0x1F00) | want_rank) for a, v in defaults.items()]
        check(
            f"fbpa_rank_level_{level:#x}",
            h.state["reads"] == list(defaults.keys()) and h.state["writes"] == want_writes,
            f"writes={h.state['writes']} want={want_writes}",
        )

    for label, mask, expected_addrs in (
        ("sparse_1010", 0b1010, [0x904050, 0x90C050]),
        ("empty", 0x0, []),
        ("bit0_and_bit15", 0x8001, [0x900050, 0x93C050]),
    ):
        h.reset_state()
        h.state["fbp_mask"] = mask
        for addr in expected_addrs:
            h.state["regs"][addr] = 0xFF00_04E3
        h.call("_nv045532rm", GPU, OBJFB, 1)
        check(
            f"fbpa_rank_mask_{label}",
            h.state["reads"] == expected_addrs
            and h.state["writes"] == [(a, 0xFF00_10E3) for a in expected_addrs],
            f"reads={h.state['reads']} writes={h.state['writes']}",
        )

    return passed, failed


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--binary", type=Path, default=None, help="Path to stock 580.178.04 nv-kernel.o_binary.")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 if nv-kernel.o_binary is absent.")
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
    passed, failed = run_checks(OracleHarness(binary))
    print(f"GP104 mclk latch binary oracle: {passed}/{passed + failed} checks passed")
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
