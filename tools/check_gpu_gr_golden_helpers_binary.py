#!/usr/bin/env python3
"""Unicorn binary oracle for GV100/GP10x GR golden context helpers in `gr_golden.rs`.

Executes stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for 12 uncovered
`_nv*rm` symbols (plus transitive callee `_nv033685rm`, also exercised in
`check_gpu_graphics_fecs_start_binary.py`; `_nv041172rm` is also run in
`mock_gv100_diff.py`):
  - `_nv041172rm`: void; 32-bit method-init class ID classifier (0..=4).
  - `_nv033352rm`: FECS instance-block operand encoder (aperture, coherent, valid).
  - `_nv031605rm`: FECS bind (pre-bind gate, clear `0x30`, method `0x03`, poll).
  - `_nv013582rm`: void; FECS save/golden save (modes 0->`0x01`, 2->`0x09`, invalid).
  - `_nv033330rm`: FECS ctxsw reset pulse (`0x409614`, `0x70`/val -> 3us -> `0x770`).
  - `_nv033490rm`: `GR_CLK_GATE_CTRL` (`0x400088`) bits 18:17 toggle (low-byte flag).
  - `_nv031731rm`: force FECS/GPCCS/BE ctxsw clocks (`0x40988c`, dev `0x288c`, `0x408a14`).
  - `_nv031734rm`: void; ctxsw reset (legacy `0x404170` and SMC `_nv053907rm`/`_nv053912rm`).
  - `_nv033574rm`: device reg `0x3d8` (`0x419bd8`) from `gpu+0xd7c` mode 0..=4.
  - `_nv031591rm`: void; post-init HAL dispatch (`+1010`, `+1018`, `+fe8`, `+1030`, `+1028`).
  - `_nv033228rm`: `sw_veid_bundle_init` replay (data dedup, `0xe100` barrier, `+1150`).
  - `_nv033739rm`: per-VEID broadcast (`fifo+0x170` bound, skip flags, final read).

Key `[A]` findings vs `src/nvidia/src/gpu/gr_golden.rs`:
  1. `_nv041172rm` compares full 32-bit `%edi` (e.g. `_nv033457rm` passes full word,
     `_nv033241rm` zero-extends `u16`). `gr_golden.rs:811` passes `addr as u16` for a
     packed `(method << 16) | class_id` word (`gr_golden.rs:2100`).
  2. `_nv031605rm` gates on `gr+0x1298(gpu, gr, flags)` and returns early on nonzero
     without clearing mailbox0 or pushing method `0x03`; `gr_golden.rs` omits this gate.
  3. `_nv013582rm` returns `void` (tail-jumps to `_nv046747rm` on error), accepts only
     modes 0 (`0x01`) and 2 (`0x09`); any other mode logs `0xa9d1000`, skips push, and
     still polls mailbox0. `fecs_save_with_aperture` returns `NvStatus` and pushes any method.
  4. `_nv033330rm` allows nonzero `reset_val` override (0 -> `0x70`) and delays via
     `pOS+0x180(pOS, 0xbb8)` (3000 ns); `gr_golden.rs` hardcodes `0x70`.
  5. `_nv031731rm` writes GPCCS `0x288c` via `obj+0x50` and ignores `0xBADF1100` on
     FECS/GPCCS/BE pre-RMW reads and post-write readbacks (still writes, continues to
     later registers, emits no diagnostics, and does not roll back).
  6. `_nv031734rm` returns `void`; legacy path (`gr+0x1600==0`) passes source lines
     `0xc8`/`0x117` to `_nv059505rm(gpu+0x1e08, &timeout, line)`, returns on halt timeout
     WITHOUT unhalting `0x404170=0x10`, and skips restore/unhalt if `gpu+0x4de4!=0`.
     SMC/MIG path (`gr+0x1600!=0`) uses `_nv030608rm->+0x1b8` and `_nv053907rm`/`_nv053912rm`
     bits 3:2 on `0x20200+idx*4` (source lines `0xe7`/`0x13a`).
  7. `_nv033574rm` derives `0x3d8` bits 10:8 from `gpu+0xd7c` (0->0, 1->0x300, 2/3->0x100,
     4->`|0x700`); `gr_golden.rs` hardcodes mode 1.
  8. `_nv031591rm` returns `void` and dispatches HAL slots (`+1010`/`+1018`/`+fe8`/
     `+1030`/`+1028`) rather than directly RMWing `0x418800`/`0x41be10`/`0x408804`.
  9. `_nv033228rm` ignores `_nv033729rm`'s status on `0xe100` barriers; `_nv033739rm`
     uses `fifo+0x170` as VEID bound (not hardcoded `64`), skips polling on `gpu+0x90e`/
     `0x4de2`, reads `0x400700` once more after `_nv059505rm(..., 0x92)` timeout (logging
     `0x881000` only if still busy), and continues to the next VEID.

Fixture-supplied (hooked): MMIO/delay/HAL stubs and `_nv029329rm`, `_nv030608rm`,
`_nv031390rm`, `_nv031757rm`, `_nv032754rm`, `_nv033729rm`, `_nv042848rm`, `_nv042890rm`,
`_nv043705rm`, `_nv043717rm`, `_nv043721rm`, `_nv046745rm`, `_nv046747rm`, `_nv047869rm`,
`_nv049819rm`, `_nv053907rm`, `_nv053912rm`, `_nv059505rm`, `_nv059509rm`. No hardware touched.
"""

from __future__ import annotations

import argparse
import bisect
import os
import struct
import sys
from pathlib import Path

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

from _binary_path import REFERENCE_580_SHA256, resolve_580_binary, verify_580_binary  # noqa: E402

STATUS_OK, STATUS_GENERIC, STATUS_TIMEOUT = 0x00, 0x59, 0x65
TEXT, RODATA, DATA, STACK, STOP, OTHER = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000,
)
GPU, GR, GRINFO, POS = DATA, DATA + 0x6000, DATA + 0x8000, DATA + 0x8800
DEV, MEMDESC, OUT_WORD, VEID_LIST = DATA + 0xA000, DATA + 0xA400, DATA + 0xA600, DATA + 0xB000
GPU_REG_VT, DEV_REG_VT, FIFO_VT = DATA + 0xC000, DATA + 0xC100, DATA + 0xC500
GPU_REG_OBJ, DEV_REG_OBJ = DATA + 0xC300, DATA + 0xC400
STUBS = {
    "INDIRECT": STOP + 0x080, "GPU_RD": STOP + 0x100, "GPU_WR": STOP + 0x110,
    "DEV_RD": STOP + 0x120, "DEV_WR": STOP + 0x130, "OS_DELAY": STOP + 0x140,
    "GR_1298": STOP + 0x200, "GR_1368": STOP + 0x210, "GR_14A0": STOP + 0x220,
    "GR_11A0": STOP + 0x230, "GR_1240": STOP + 0x240, "GR_1150": STOP + 0x250,
    "GR_FE8": STOP + 0x260, "GR_1010": STOP + 0x270, "GR_1018": STOP + 0x280,
    "GR_1028": STOP + 0x290, "GR_1030": STOP + 0x2A0,
    "FIFO_170": STOP + 0x300, "FIFO_1B8": STOP + 0x310,
}
ROOTS = (
    "_nv041172rm", "_nv033352rm", "_nv031605rm", "_nv013582rm", "_nv033330rm", "_nv033490rm",
    "_nv031731rm", "_nv031734rm", "_nv033574rm", "_nv031591rm", "_nv033228rm", "_nv033739rm",
)
HOOKED = (
    "_nv029329rm", "_nv030608rm", "_nv031390rm", "_nv031757rm", "_nv032754rm", "_nv033729rm",
    "_nv042848rm", "_nv042890rm", "_nv043705rm", "_nv043717rm", "_nv043721rm", "_nv046745rm",
    "_nv046747rm", "_nv047869rm", "_nv049819rm", "_nv053907rm", "_nv053912rm", "_nv059505rm",
    "_nv059509rm",
)
CLASSES_3D = (
    0xB097, 0xB197, 0xC097, 0xC197, 0xC397, 0xC597,
    0xC697, 0xC797, 0xC997, 0xCB97, 0xCD97, 0xCE97,
)
CLASSES_COMPUTE = (
    0xB0C0, 0xB1C0, 0xC0C0, 0xC1C0, 0xC3C0, 0xC5C0,
    0xC6C0, 0xC7C0, 0xC9C0, 0xCBC0, 0xCDC0, 0xCEC0,
)


def require(cond: bool, message: str) -> None:
    if not cond:
        raise RuntimeError(message)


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
            entries = {
                s["st_value"]: s.name
                for s in symbols if s["st_shndx"] == text_shndx and s["st_size"]
            }
            relocations = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in elf.get_section_by_name(".rela.text").iter_relocations()
            )

        offsets = [r[0] for r in relocations]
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
                    address = STUBS["INDIRECT"]
                elif target["st_shndx"] == rodata_shndx:
                    address = RODATA + target["st_value"]
                elif target["st_shndx"] != text_shndx:
                    sec = target["st_shndx"]
                    address = OTHER + ((sec if isinstance(sec, int) else 0xFF) << 24) + target["st_value"]
                else:
                    address = TEXT + target["st_value"]
                    if off > 0 and kind in (2, 4) and text[off - 1] in (0xE8, 0xE9):
                        callee = entries.get(target["st_value"] + addend + 4)
                        if callee and callee not in HOOKED:
                            pending.append(callee)
                value = address + addend - (TEXT + off if kind in (2, 4) else 0)
                require(kind in (2, 4, 11), f"unsupported reloc {kind} in {name}+{off - start:#x}")
                require(-0x80000000 <= value <= 0x7FFFFFFF, f"reloc overflow in {name}+{off - start:#x}")
                struct.pack_into("<i", text, off, value)

        self.cpu = Uc(UC_ARCH_X86, UC_MODE_64)
        for addr, size in (
            (TEXT, (len(text) + 4095) & ~4095), (RODATA, (len(rodata) + 4095) & ~4095),
            (DATA, 0x10000), (STACK, 0x10000), (STOP, 0x1000),
        ):
            self.cpu.mem_map(addr, size)
        self.cpu.mem_write(TEXT, bytes(text))
        self.cpu.mem_write(RODATA, rodata)
        self.state: dict = {}
        self.reset_state()
        self.cpu.hook_add(
            UC_HOOK_CODE,
            lambda emu, _a, _s, _u: emu.reg_write(self._rip, emu.reg_read(self._rax)),
            begin=STUBS["INDIRECT"], end=STUBS["INDIRECT"],
        )
        for name in HOOKED:
            entry = TEXT + self.by_name[name]["st_value"]
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(name), begin=entry, end=entry)
        for label, addr in STUBS.items():
            if label != "INDIRECT":
                self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(label), begin=addr, end=addr)

    def reset_state(self) -> None:
        self.state = {
            "events": [], "diags": [], "timer_ptr": None,
            "regs": {}, "reg_queues": {}, "dev_regs": {}, "dev_queues": {},
            "smc_regs": {}, "smc_queues": {},
            "md_phys": 0x7FDB90000, "md_aperture": 2, "md_transform": 0,
            "rc_31390": 0, "rc_31757": 0, "rc_32754": 0, "rc_33729": 0,
            "rc_1298": 0, "rc_1028": 0, "rc_fifo_1b8": 0, "fifo_1b8_out": 0,
            "subctx_count": 4, "timer_queue": [],
        }
        self.cpu.mem_write(DATA, bytes(0xD000))
        for addr, val in (
            (GPU_REG_VT + 0x28, STUBS["GPU_RD"]), (GPU_REG_VT + 0x40, STUBS["GPU_WR"]),
            (DEV_REG_VT + 0x28, STUBS["DEV_RD"]), (DEV_REG_VT + 0x40, STUBS["DEV_WR"]),
            (POS + 0x180, STUBS["OS_DELAY"]), (FIFO_VT + 0x170, STUBS["FIFO_170"]),
            (FIFO_VT + 0x1B8, STUBS["FIFO_1B8"]), (GPU + 0x1F60, POS),
            (GR + 0x15F8, GRINFO), (GR + 0x17A8, GPU_REG_OBJ), (GPU_REG_OBJ, GPU_REG_VT),
            (DEV + 0x50, DEV_REG_OBJ), (DEV_REG_OBJ, DEV_REG_VT),
            (GR + 0x1298, STUBS["GR_1298"]), (GR + 0x1368, STUBS["GR_1368"]),
            (GR + 0x14A0, STUBS["GR_14A0"]), (GR + 0x11A0, STUBS["GR_11A0"]),
            (GR + 0x1240, STUBS["GR_1240"]), (GR + 0x1150, STUBS["GR_1150"]),
            (GR + 0xFE8, STUBS["GR_FE8"]), (GR + 0x1010, STUBS["GR_1010"]),
            (GR + 0x1018, STUBS["GR_1018"]), (GR + 0x1028, STUBS["GR_1028"]),
            (GR + 0x1030, STUBS["GR_1030"]),
        ):
            self.q(addr, val)

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])

    def _make_hook(self, name: str):
        simple = {
            "_nv029329rm": lambda _a, _s: GRINFO,
            "_nv030608rm": lambda _a, _s: FIFO_VT,
            "_nv043705rm": lambda _a, s: s["md_aperture"],
            "_nv043717rm": lambda a, s: s["md_transform"] or a[0],
            "_nv043721rm": lambda _a, s: s["md_phys"],
            "FIFO_170": lambda _a, s: s["subctx_count"],
        }

        def run(emu, _address, _size, _unused) -> None:
            a = [emu.reg_read(r) for r in self.arg_regs]
            rsp, st, ret = emu.reg_read(self._rsp), self.state, 0
            u32 = lambda x: x & 0xFFFFFFFF  # noqa: E731
            if name in simple:
                ret = simple[name](a, st)
            elif name == "_nv031390rm":
                ret = st["rc_31390"]
                if ret:
                    st["events"].append(("chk_31390", ret))
            elif name == "_nv031757rm":
                s0 = u32(struct.unpack("<Q", emu.mem_read(rsp + 8, 8))[0])
                s1 = u32(struct.unpack("<Q", emu.mem_read(rsp + 16, 8))[0])
                st["events"].append(("poll_mb0", u32(a[5]), s0, s1))
                ret = st["rc_31757"]
            elif name == "_nv032754rm":
                st["events"].append(("dev_lookup", u32(a[5])))
                ret = st["rc_32754"]
                if ret == 0:
                    self.q(a[3], DEV)
            elif name == "_nv033729rm":
                st["events"].append(("wait_idle", u32(a[2])))
                ret = st["rc_33729"]
            elif name in ("_nv042848rm", "_nv042890rm"):
                st["events"].append((name, u32(a[2])))
            elif name == "_nv047869rm":
                tag = u32(a[1])
                st["diags"].append(("log", tag, u32(a[2])) if (tag & 0x1000) else ("log", tag))
            elif name == "_nv046745rm":
                st["diags"].append(("assert", u32(a[0])))
            elif name == "_nv046747rm":
                st["diags"].append(("status_assert", u32(a[0]), u32(a[1])))
            elif name == "_nv049819rm":
                st["events"].append(("cpu_relax",))
            elif name == "_nv059509rm":
                require(a[0] == GPU + 0x1E08, f"bad timer obj {a[0]:#x}")
                st["timer_ptr"] = a[1]
                st["events"].append(("timer_start", u32(a[2]), u32(a[3])))
            elif name == "_nv059505rm":
                require(a[0] == GPU + 0x1E08 and a[1] == st["timer_ptr"], "timer obj/ptr mismatch")
                require(bool(st["timer_queue"]), f"unexpected timer_check line {u32(a[2]):#x}")
                st["events"].append(("timer_check", u32(a[2])))
                ret = st["timer_queue"].pop(0)
            elif name in ("GPU_RD", "DEV_RD", "_nv053907rm"):
                bank, off = ("smc", u32(a[3])) if name == "_nv053907rm" else (
                    ("dev", u32(a[1])) if name == "DEV_RD" else ("reg", u32(a[1]))
                )
                key = "regs" if bank == "reg" else f"{bank}_regs"
                qkey = "reg_queues" if bank == "reg" else f"{bank}_queues"
                if st[qkey].get(off):
                    ret = st[qkey][off].pop(0)
                else:
                    require(off in st[key], f"unexpected unseeded {bank} read at {off:#x}")
                    ret = st[key][off]
                ev = {"reg": "rd", "dev": "dev_rd", "smc": "smc_rd"}[bank]
                st["events"].append((ev, off, ret))
            elif name in ("GPU_WR", "DEV_WR", "_nv053912rm"):
                bank, off, val = ("smc", u32(a[3]), u32(a[4])) if name == "_nv053912rm" else (
                    ("dev", u32(a[1]), u32(a[2])) if name == "DEV_WR" else ("reg", u32(a[1]), u32(a[2]))
                )
                st["regs" if bank == "reg" else f"{bank}_regs"][off] = val
                ev = {"reg": "wr", "dev": "dev_wr", "smc": "smc_wr"}[bank]
                st["events"].append((ev, off, val))
            elif name == "OS_DELAY":
                st["events"].append(("delay_ns", u32(a[1])))
            elif name == "GR_1298":
                st["events"].append(("gr_1298", u32(a[2])))
                ret = st["rc_1298"]
            elif name == "GR_1368":
                st["events"].append(("gr_1368", u32(a[2]), u32(a[3])))
            elif name == "GR_14A0":
                st["events"].append(("gr_14a0", a[2], u32(a[3])))
                ret = 0x807FDB90
            elif name in ("GR_11A0", "GR_1240", "GR_1150"):
                st["events"].append((name.lower(), u32(a[2])))
            elif name in ("GR_FE8", "GR_1010", "GR_1018", "GR_1028", "GR_1030"):
                st["events"].append((name.lower(), a[2] if name in ("GR_1010", "GR_1018") else 0))
                ret = st["rc_1028"] if name == "GR_1028" else 0
            elif name == "FIFO_1B8":
                st["events"].append(("fifo_1b8", u32(a[3]), u32(a[4])))
                ret = st["rc_fifo_1b8"]
                if ret == 0:
                    self.d(a[5], st["fifo_1b8_out"])
            else:
                raise RuntimeError(f"unexpected hook: {name}")
            self._leave(emu, ret)

        return run

    def call(self, name: str, *arguments: int, count: int = 200000) -> int:
        require(len(arguments) <= len(self.arg_regs), f"too many args for {name}")
        self.cpu.reg_write(self._rax, 0xDEADBEEFCAFEBABE)
        for reg, val in zip(self.arg_regs, arguments, strict=False):
            self.cpu.reg_write(reg, val)
        rsp = STACK + 0xFFC8
        self.cpu.reg_write(self._rsp, rsp)
        self.cpu.reg_write(self._rbp, STACK + 0x8000)
        self.cpu.mem_write(rsp, struct.pack("<Q", STOP))
        self.cpu.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=count)
        require(self.cpu.reg_read(self._rip) == STOP, f"{name} did not return")
        return self.cpu.reg_read(self._rax) & 0xFFFFFFFF

    def b(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, bytes((val & 0xFF,)))

    def w(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<H", val & 0xFFFF))

    def d(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def q(self, addr: int, val: int) -> None:
        self.cpu.mem_write(addr, struct.pack("<Q", val))

    def u32(self, addr: int) -> int:
        return struct.unpack("<I", self.cpu.mem_read(addr, 4))[0]


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def check(label: str, cond: bool, detail: str = "") -> None:
        nonlocal passed
        if not cond:
            raise RuntimeError(f"FAIL [{label}]: {detail}")
        passed += 1

    def expect(label: str, events: list, diags: list | None = None) -> None:
        want_d = [] if diags is None else diags
        check(
            label,
            h.state["events"] == events and h.state["diags"] == want_d,
            f"events={h.state['events']} diags={h.state['diags']}",
        )

    # 1. _nv041172rm (void; 32-bit class ID classifier)
    class_cases = (
        *[(c, 0) for c in CLASSES_3D], (0x902D, 1), (0xA140, 2), (0xCD40, 2),
        *[(c, 3) for c in CLASSES_COMPUTE],
        *[(c, 4) for c in (0, 0x902C, 0x902E, 0xA13F, 0xA141, 0xC098, 0xCBC1, 0xCEC1, 0x1902D, 0xFFFFFFFF)],
    )
    for cid, want in class_cases:
        h.reset_state()
        h.d(OUT_WORD, 0xDEADBEEF)
        h.call("_nv041172rm", cid, OUT_WORD)
        check(f"cls_{cid:#x}", h.u32(OUT_WORD) == want and h.state["diags"] == [], f"got={h.u32(OUT_WORD):#x}")

    # 2. _nv033352rm (FECS instance-block operand encoder)
    for label, phys, ap, c7c, valid, want, want_d in (
        ("vidmem_1", 0x7FDB90FFF, 2, 0, 1, 0x807FDB90, []),
        ("vidmem_0", 0x7FDB90FFF, 2, 0, 0, 0x007FDB90, []),
        ("sys_coh", 0x123456789ABC, 1, 0, 1, 0xA3456789, []),
        ("sys_ncoh_1", 0x123456789ABC, 1, 1, 1, 0xB3456789, []),
        ("sys_ncoh_2", 0x123456789ABC, 1, 2, 0, 0x33456789, []),
        ("bad_ap", 0x7FDB90000, 3, 0, 1, 0, [("log", 0x1B8A1100, 3), ("log", 0x1B8E0000), ("assert", 0x1B8E)]),
    ):
        h.reset_state()
        h.state.update(md_phys=phys, md_aperture=ap)
        h.d(MEMDESC + 0x7C, c7c)
        got = h.call("_nv033352rm", GPU, GR, MEMDESC, valid)
        check(f"inst_{label}", got == want and h.state["diags"] == want_d, f"got={got:#x} diags={h.state['diags']}")

    # 3. _nv031605rm (FECS bind + real _nv033685rm)
    h.reset_state()
    h.state["md_transform"] = MEMDESC + 0x100
    rc = h.call("_nv031605rm", GPU, GR, MEMDESC, 0x55)
    check("bind_ok_rc", rc == STATUS_OK)
    expect("bind_ok", [
        ("gr_1298", 0x55), ("gr_1368", 0, 0x30), ("gr_14a0", MEMDESC + 0x100, 1),
        ("wr", 0x409500, 0x807FDB90), ("wr", 0x409504, 0x03), ("poll_mb0", 0x10, 0, 0x21),
    ])
    h.reset_state()
    h.state["rc_1298"] = STATUS_GENERIC
    rc = h.call("_nv031605rm", GPU, GR, MEMDESC, 0x11)
    check("bind_gate_rc", rc == STATUS_GENERIC)
    expect("bind_gate", [("gr_1298", 0x11)])
    h.reset_state()
    h.state.update(rc_31390=1, rc_31757=STATUS_TIMEOUT)
    rc = h.call("_nv031605rm", GPU, GR, MEMDESC, 0)
    check("bind_err_rc", rc == STATUS_TIMEOUT)
    expect("bind_err", [
        ("chk_31390", 1), ("gr_1298", 0), ("gr_1368", 0, 0x30), ("gr_14a0", MEMDESC, 1),
        ("wr", 0x409500, 0x807FDB90), ("wr", 0x409504, 0x03), ("poll_mb0", 0x10, 0, 0x21),
    ], [("log", 0xAC40000), ("assert", 0xAC4), ("log", 0xAD51000, STATUS_TIMEOUT), ("status_assert", STATUS_TIMEOUT, 0xAD5)])

    # 4. _nv013582rm (void; FECS save/golden save + real _nv033685rm)
    for mode, method in ((0, 0x01), (2, 0x09)):
        h.reset_state()
        h.call("_nv013582rm", GPU, GR, MEMDESC, mode)
        expect(f"save_mode_{mode}", [
            ("gr_1368", 0, 0x03), ("gr_14a0", MEMDESC, 1),
            ("wr", 0x409500, 0x807FDB90), ("wr", 0x409504, method), ("poll_mb0", 0x01, 0, 0x02),
        ])
    h.reset_state()
    h.call("_nv013582rm", GPU, GR, MEMDESC, 1)
    expect("save_bad_mode", [("gr_1368", 0, 0x03), ("gr_14a0", MEMDESC, 1), ("poll_mb0", 0x01, 0, 0x02)],
           [("log", 0xA9D1000, 1)])
    h.reset_state()
    h.state.update(rc_31390=1, rc_31757=STATUS_TIMEOUT)
    h.call("_nv013582rm", GPU, GR, MEMDESC, 2)
    expect("save_err", [
        ("chk_31390", 1), ("gr_1368", 0, 0x03), ("gr_14a0", MEMDESC, 1),
        ("wr", 0x409500, 0x807FDB90), ("wr", 0x409504, 0x09), ("poll_mb0", 0x01, 0, 0x02),
    ], [("log", 0xA860000), ("assert", 0xA86), ("log", 0xAA21000, STATUS_TIMEOUT), ("status_assert", STATUS_TIMEOUT, 0xAA2)])

    # 5. _nv033330rm (FECS ctxsw reset pulse)
    for label, arg, first_wr, qvals in (
        ("default", 0, 0x70, [0x1111, 0x2222]),
        ("override", 0x1234, 0x1234, [0x33, 0x44]),
    ):
        h.reset_state()
        h.state["reg_queues"][0x409614] = list(qvals)
        got = h.call("_nv033330rm", GPU, GR, arg)
        check(f"pulse_{label}_ret", got == qvals[1])
        expect(f"pulse_{label}", [
            ("wr", 0x409614, first_wr), ("delay_ns", 0xBB8), ("rd", 0x409614, qvals[0]),
            ("wr", 0x409614, 0x770), ("delay_ns", 0xBB8), ("rd", 0x409614, qvals[1]),
        ])

    # 6. _nv033490rm (GR_CLK_GATE_CTRL bits 18:17, low-byte flag)
    for en, init, want in (
        (0, 0xFFFFFFFF, 0xFFF9FFFF), (1, 0x00000000, 0x00060000),
        (0x100, 0xFE07BFE7, 0xFE01BFE7), (0x101, 0xFE01BFE7, 0xFE07BFE7),
    ):
        h.reset_state()
        h.state["regs"][0x400088] = init
        h.call("_nv033490rm", GPU, GR, en)
        expect(f"clk_gate_{en:#x}", [("rd", 0x400088, init), ("wr", 0x400088, want)])

    # 7. _nv031731rm (force FECS/GPCCS/BE ctxsw clocks)
    for en, g_in, g_out, d_in, d_out, b_in, b_out in (
        (1, 0x01, 0x11, 0x02, 0x12, 0x04, 0x14),
        (0, 0xFF, 0xEF, 0xFE, 0xEE, 0xFD, 0xED),
        (0x100, 0xFF, 0xEF, 0xFE, 0xEE, 0xFD, 0xED),
    ):
        h.reset_state()
        h.state["regs"] = {0x40988C: g_in, 0x408A14: b_in}
        h.state["dev_regs"] = {0x288C: d_in}
        h.call("_nv031731rm", GPU, GR, en)
        expect(f"force_clk_{en:#x}", [
            ("dev_lookup", 2),
            ("rd", 0x40988C, g_in), ("wr", 0x40988C, g_out), ("rd", 0x40988C, g_out),
            ("dev_rd", 0x288C, d_in), ("dev_wr", 0x288C, d_out), ("dev_rd", 0x288C, d_out),
            ("rd", 0x408A14, b_in), ("wr", 0x408A14, b_out), ("rd", 0x408A14, b_out),
        ])
    h.reset_state()
    h.state["rc_32754"] = STATUS_GENERIC
    h.call("_nv031731rm", GPU, GR, 1)
    expect("force_clk_err", [("dev_lookup", 2)], [("log", 0xD890000), ("assert", 0xD89)])
    pri_err = 0xBADF1100
    for target, phase in (
        ("fecs", "pre"), ("fecs", "post"),
        ("gpccs", "pre"), ("gpccs", "post"),
        ("be", "pre"), ("be", "post"),
    ):
        h.reset_state()
        h.state["regs"] = {0x40988C: 0x01, 0x408A14: 0x04}
        h.state["dev_regs"] = {0x288C: 0x02}
        want = [("dev_lookup", 2)]
        for name, bank, off, init in (
            ("fecs", "reg", 0x40988C, 0x01),
            ("gpccs", "dev", 0x288C, 0x02),
            ("be", "reg", 0x408A14, 0x04),
        ):
            r_ev = "dev_rd" if bank == "dev" else "rd"
            w_ev = "dev_wr" if bank == "dev" else "wr"
            qkey = "dev_queues" if bank == "dev" else "reg_queues"
            if name == target and phase == "pre":
                h.state[qkey][off] = [pri_err]
                rd0, wr_v, rd1 = pri_err, pri_err | 0x10, pri_err | 0x10
            elif name == target and phase == "post":
                h.state[qkey][off] = [init, pri_err]
                rd0, wr_v, rd1 = init, init | 0x10, pri_err
            else:
                rd0, wr_v, rd1 = init, init | 0x10, init | 0x10
            want.extend([(r_ev, off, rd0), (w_ev, off, wr_v), (r_ev, off, rd1)])
        h.call("_nv031731rm", GPU, GR, 1)
        expect(f"force_clk_pri_{target}_{phase}", want, [])

    # 8. _nv031734rm (void; legacy & SMC ctxsw reset)
    h.reset_state()
    h.state["reg_queues"][0x404170] = [0x10, 0x00, 0x10, 0x00]
    h.state["timer_queue"] = [0, 0, 0, 0]
    h.call("_nv031734rm", GPU, GR, 0x77)
    expect("reset_legacy_ok", [
        ("wr", 0x404170, 0x12), ("timer_start", 0, 0),
        ("timer_check", 0xC8), ("rd", 0x404170, 0x10), ("cpu_relax",),
        ("timer_check", 0xC8), ("rd", 0x404170, 0x00), ("cpu_relax",),
        ("gr_1240", 1), ("gr_11a0", 0x77), ("gr_1240", 0),
        ("wr", 0x404170, 0x10), ("timer_start", 0, 0),
        ("timer_check", 0x117), ("rd", 0x404170, 0x10), ("cpu_relax",),
        ("timer_check", 0x117), ("rd", 0x404170, 0x00), ("cpu_relax",),
    ])
    h.reset_state()
    h.state["timer_queue"] = [STATUS_TIMEOUT]
    h.call("_nv031734rm", GPU, GR, 0x77)
    expect("reset_legacy_halt_to", [("wr", 0x404170, 0x12), ("timer_start", 0, 0), ("timer_check", 0xC8)],
           [("log", 0xC71000, STATUS_TIMEOUT), ("status_assert", STATUS_TIMEOUT, 0xC7)])
    h.reset_state()
    h.state["reg_queues"][0x404170] = [0x00]
    h.state["timer_queue"] = [0, STATUS_TIMEOUT]
    h.call("_nv031734rm", GPU, GR, 0x77)
    expect("reset_legacy_unhalt_to", [
        ("wr", 0x404170, 0x12), ("timer_start", 0, 0), ("timer_check", 0xC8), ("rd", 0x404170, 0x00),
        ("cpu_relax",), ("gr_1240", 1), ("gr_11a0", 0x77), ("gr_1240", 0),
        ("wr", 0x404170, 0x10), ("timer_start", 0, 0), ("timer_check", 0x117),
    ], [("log", 0x1161000, STATUS_TIMEOUT), ("status_assert", STATUS_TIMEOUT, 0x116)])
    h.reset_state()
    h.b(GPU + 0x4DE4, 1)
    h.call("_nv031734rm", GPU, GR, 0x55)
    expect("reset_legacy_lost", [("gr_11a0", 0x55)])

    smc_reg = 0x20200 + 5 * 4
    h.reset_state()
    h.d(GR + 0x1600, 3)
    h.state.update(fifo_1b8_out=5, timer_queue=[0, 0])
    h.state["smc_queues"][smc_reg] = [0xFC, 0x00, 0xF0, 0x04]
    h.call("_nv031734rm", GPU, GR, 0x88)
    expect("reset_smc_ok", [
        ("fifo_1b8", 0xD334DF03, 1),
        ("smc_rd", smc_reg, 0xFC), ("smc_wr", smc_reg, 0xF0),
        ("timer_start", 0, 0), ("timer_check", 0xE7), ("smc_rd", smc_reg, 0x00), ("cpu_relax",),
        ("gr_1240", 1), ("gr_11a0", 0x88), ("gr_1240", 0),
        ("smc_rd", smc_reg, 0xF0), ("smc_wr", smc_reg, 0xF4),
        ("timer_start", 0, 0), ("timer_check", 0x13A), ("smc_rd", smc_reg, 0x04), ("cpu_relax",),
    ])
    h.reset_state()
    h.d(GR + 0x1600, 3)
    h.state["rc_fifo_1b8"] = STATUS_GENERIC
    h.call("_nv031734rm", GPU, GR, 0)
    expect("reset_smc_fifo_err", [("fifo_1b8", 0xD334DF03, 1)],
           [("log", 0xA90000), ("assert", 0xA9)])
    h.reset_state()
    h.d(GR + 0x1600, 3)
    h.state.update(fifo_1b8_out=5, timer_queue=[STATUS_TIMEOUT])
    h.state["smc_queues"][smc_reg] = [0xFC]
    h.call("_nv031734rm", GPU, GR, 0)
    expect("reset_smc_halt_to", [
        ("fifo_1b8", 0xD334DF03, 1), ("smc_rd", smc_reg, 0xFC), ("smc_wr", smc_reg, 0xF0),
        ("timer_start", 0, 0), ("timer_check", 0xE7),
    ], [("log", 0xE61000, STATUS_TIMEOUT), ("status_assert", STATUS_TIMEOUT, 0xE6)])
    h.reset_state()
    h.d(GR + 0x1600, 3)
    h.state.update(fifo_1b8_out=5, timer_queue=[0, STATUS_TIMEOUT])
    h.state["smc_queues"][smc_reg] = [0xFC, 0xF0, 0xF2]
    h.call("_nv031734rm", GPU, GR, 0)
    expect("reset_smc_unhalt_to", [
        ("fifo_1b8", 0xD334DF03, 1), ("smc_rd", smc_reg, 0xFC), ("smc_wr", smc_reg, 0xF0),
        ("timer_start", 0, 0), ("timer_check", 0xE7), ("smc_rd", smc_reg, 0xF0), ("cpu_relax",),
        ("gr_1240", 1), ("gr_11a0", 0), ("gr_1240", 0),
        ("smc_rd", smc_reg, 0xF2), ("smc_wr", smc_reg, 0xF6),
        ("timer_start", 0, 0), ("timer_check", 0x13A),
    ], [("log", 0x1391000, STATUS_TIMEOUT), ("status_assert", STATUS_TIMEOUT, 0x139)])
    h.reset_state()
    h.d(GR + 0x1600, 3)
    h.b(GPU + 0x4DE4, 1)
    h.call("_nv031734rm", GPU, GR, 0x99)
    expect("reset_smc_lost", [("gr_11a0", 0x99)])

    # 9. _nv033574rm (device reg 0x3d8 from gpu+0xd7c mode 0..=4)
    for mode, init, want in (
        (0, 0xFFFFFFFF, 0xFFFFF8FF), (1, 0xAAAAA7AA, 0xAAAAA3AA),
        (2, 0x12345678, 0x12345178), (3, 0xFFFFFFFF, 0xFFFFF9FF),
        (4, 0xA5A55056, 0xA5A55756),
    ):
        h.reset_state()
        h.d(GPU + 0xD7C, mode)
        h.state["dev_regs"][0x3D8] = init
        h.call("_nv033574rm", GPU, GR)
        expect(f"reg_3d8_mode_{mode}", [("dev_lookup", 4), ("dev_rd", 0x3D8, init), ("dev_wr", 0x3D8, want)])
    h.reset_state()
    h.d(GPU + 0xD7C, 5)
    h.call("_nv033574rm", GPU, GR)
    expect("reg_3d8_bad_mode", [("dev_lookup", 4)], [("log", 0xDCC0000), ("assert", 0xDCC)])
    h.reset_state()
    h.state["rc_32754"] = STATUS_GENERIC
    h.call("_nv033574rm", GPU, GR)
    expect("reg_3d8_lookup_err", [("dev_lookup", 4)], [("log", 0xDAC0000), ("assert", 0xDAC)])

    # 10. _nv031591rm (void; post-init HAL dispatch)
    h.reset_state()
    h.state["rc_32754"] = STATUS_GENERIC
    h.call("_nv031591rm", GPU, GR)
    expect("post_init_lookup_err", [("dev_lookup", 2)],
           [("log", 0x2181000, STATUS_GENERIC), ("status_assert", STATUS_GENERIC, 0x218)])
    for label, g541b, g993, gr160c, gr15a8, gr15c5, rc1028, want_ev in (
        ("uncond", 0, 0, 0, 0, 0, STATUS_GENERIC, [("dev_lookup", 2), ("gr_1030", 0), ("gr_1028", 0)]),
        ("all_on", 1, 0, 1, 1, 1, 0, [("dev_lookup", 2), ("gr_1010", DEV), ("gr_1018", DEV), ("gr_fe8", 0), ("gr_1030", 0), ("gr_1028", 0)]),
        ("no_541b", 0, 0, 1, 1, 1, 0, [("dev_lookup", 2), ("gr_1018", DEV), ("gr_fe8", 0), ("gr_1030", 0), ("gr_1028", 0)]),
        ("blk_993", 1, 1, 1, 1, 1, 0, [("dev_lookup", 2), ("gr_1018", DEV), ("gr_fe8", 0), ("gr_1030", 0), ("gr_1028", 0)]),
        ("no_160c", 1, 0, 0, 1, 1, 0, [("dev_lookup", 2), ("gr_1030", 0), ("gr_1028", 0)]),
    ):
        h.reset_state()
        for off, val in ((GPU + 0x541B, g541b), (GPU + 0x993, g993), (GR + 0x160C, gr160c), (GR + 0x15A8, gr15a8), (GR + 0x15C5, gr15c5)):
            h.b(off, val)
        h.state["rc_1028"] = rc1028
        h.call("_nv031591rm", GPU, GR)
        expect(f"post_init_{label}", want_ev)

    # 11. _nv033228rm (sw_veid_bundle_init replay)
    h.reset_state()
    h.d(GRINFO + 0x80, 0)
    h.call("_nv033228rm", GPU, GR)
    expect("veid_list_empty", [("timer_start", 0, 0)])
    h.reset_state()
    entries = ((0x0010, 0), (0x0020, 0), (0x1234E100, 0xDEADBEEF), (0x0030, 0xDEADBEEF))
    h.q(GRINFO + 0x78, VEID_LIST)
    h.d(GRINFO + 0x80, len(entries))
    for i, (addr, data) in enumerate(entries):
        h.d(VEID_LIST + i * 8, addr)
        h.d(VEID_LIST + i * 8 + 4, data)
    h.state["rc_33729"] = STATUS_TIMEOUT
    h.call("_nv033228rm", GPU, GR)
    expect("veid_list_dedup_barrier", [
        ("timer_start", 0, 0), ("wr", 0x400204, 0), ("gr_1150", 0), ("gr_1150", 1),
        ("wr", 0x400204, 0xDEADBEEF), ("wr", 0x400200, 0x1234E100), ("wait_idle", 0), ("gr_1150", 3),
    ])

    # 12. _nv033739rm (per-VEID broadcast)
    h.reset_state()
    h.q(GRINFO + 0x78, VEID_LIST)
    h.d(VEID_LIST + 8, 0x123)
    h.state["subctx_count"] = 0
    h.call("_nv033739rm", GPU, GR, 1)
    expect("veid_bc_zero", [("timer_start", 0, 0)])
    h.reset_state()
    h.q(GRINFO + 0x78, VEID_LIST)
    h.d(VEID_LIST + 8, 0x123)
    h.state["subctx_count"] = 66
    h.b(GPU + 0x90E, 1)
    h.call("_nv033739rm", GPU, GR, 1)
    expect("veid_bc_wrap_90e", [("timer_start", 0, 0), *[("wr", 0x400200, ((v << 20) & 0x03F00000) | 0x123) for v in range(66)]])
    h.reset_state()
    h.q(GRINFO + 0x78, VEID_LIST)
    h.d(VEID_LIST, 0x456)
    h.state["subctx_count"] = 2
    h.b(GPU + 0x4DE2, 1)
    h.call("_nv033739rm", GPU, GR, 0)
    expect("veid_bc_skip_4de2", [("timer_start", 0, 0), ("wr", 0x400200, 0x456), ("wr", 0x400200, 0x100456)])

    for label, q400700, tq, want_ev, want_d in (
        ("timeout_busy_cont", [0x04, 0x00, 0x04, 0x04, 0x00], [0, STATUS_TIMEOUT], [
            ("timer_start", 0, 0),
            ("wr", 0x400200, 0x000789), ("rd", 0x400700, 0x04), ("cpu_relax",), ("timer_check", 0x92), ("rd", 0x400700, 0x00),
            ("wr", 0x400200, 0x100789), ("rd", 0x400700, 0x04), ("cpu_relax",), ("timer_check", 0x92), ("rd", 0x400700, 0x04), ("cpu_relax",),
            ("wr", 0x400200, 0x200789), ("rd", 0x400700, 0x00),
        ], [("log", 0x881000, STATUS_TIMEOUT)]),
        ("timeout_idle_silent", [0x04, 0x00, 0x00, 0x00], [STATUS_TIMEOUT], [
            ("timer_start", 0, 0),
            ("wr", 0x400200, 0x000789), ("rd", 0x400700, 0x04), ("cpu_relax",), ("timer_check", 0x92), ("rd", 0x400700, 0x00),
            ("wr", 0x400200, 0x100789), ("rd", 0x400700, 0x00),
            ("wr", 0x400200, 0x200789), ("rd", 0x400700, 0x00),
        ], []),
    ):
        h.reset_state()
        h.q(GRINFO + 0x78, VEID_LIST)
        h.d(VEID_LIST, 0x789)
        h.state.update(subctx_count=3, timer_queue=list(tq))
        h.b(GPU + 0x915, 1)
        h.state["reg_queues"][0x400700] = list(q400700)
        h.call("_nv033739rm", GPU, GR, 0)
        expect(f"veid_bc_{label}", want_ev, want_d)

    for label, setup in (
        ("917", lambda: h.b(GPU + 0x917, 1)), ("918", lambda: h.w(GPU + 0x918, 1)),
        ("919", lambda: h.w(GPU + 0x918, 0x0100)), ("926", lambda: h.b(GPU + 0x926, 1)),
        ("no_915", lambda: h.b(GPU + 0x915, 0)),
    ):
        h.reset_state()
        h.q(GRINFO + 0x78, VEID_LIST)
        h.d(VEID_LIST, 0x100)
        h.state["subctx_count"] = 1
        h.b(GPU + 0x915, 1)
        setup()
        h.state["reg_queues"][0x400700] = [0x04, 0x00]
        h.call("_nv033739rm", GPU, GR, 0)
        expect(f"veid_bc_no_timer_{label}", [
            ("timer_start", 0, 0), ("wr", 0x400200, 0x100),
            ("rd", 0x400700, 0x04), ("cpu_relax",), ("rd", 0x400700, 0x00),
        ])

    return passed


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Unicorn binary oracle for GV100/GP10x GR golden context helpers in gr_golden.rs."
    )
    parser.add_argument("--binary", type=Path, default=None, help="Path to stock 580.178.04 nv-kernel.o_binary.")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 if nv-kernel.o_binary is absent.")
    args = parser.parse_args()
    explicit_binary = args.binary is not None or any(
        os.environ.get(name)
        for name in ("NV_RS_580_BINARY", "NV_RS_ORIGINAL_BINARY", "NV_RS_ORIGINAL")
    )
    binary = args.binary if args.binary is not None else resolve_580_binary()
    if not binary.is_file():
        msg = f"reference 580.178.04 binary not found: {binary}"
        if args.skip_if_missing and not explicit_binary:
            print(f"SKIP: {msg}")
            return 0
        print(f"ERROR: {msg}", file=sys.stderr)
        return 1
    verify_580_binary(binary, REFERENCE_580_SHA256)
    passed = run_checks(OracleHarness(binary))
    print(f"PASS: {passed} gr_golden helper Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
