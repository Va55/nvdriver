#!/usr/bin/env python3
"""Unicorn binary oracle for GP104 MSENC video-context helpers.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for:
  - `_nv043743rm`: context placement selector (maps selector `1`/`2`/`3` to
    `_nv000010rm`/`_nv000008rm` placement lists and `cpuCacheAttrib` `0`/`1`/`2`;
    leaves outputs untouched for selector `0` or other values).
  - `_nv043692rm`: MEMDESC aperture allocation loop (NULL/empty `0x1f` guard,
    `memdesc+0x08` bit 7 + `gpu+0x916`/`gpu+0x52fc` override to `_nv000008rm`,
    ordered `memdesc+0x70` retries via `_nv043691rm`, last-status propagation).
  - `_nv046276rm`: OBJMSENC Falcon initializer (`flcn+0x564`/`+0x56c`/`+0x570`,
    engine key `0xe97b6c00 | inst` at `+0x5ec`, MC/RC index at `+0x57c` for
    instances `0..=3`, `+0x3a2` byte copy, `gpu+0x210` call, `_nv028412rm`).
  - `_nv028380rm`: shared channel-group context allocate transaction (exact
    guard ordering `0x21`/`0x40`/`0x40`/`0x40`/`0x31`, `fixed_context` and
    existing-entry short-circuits, tag `0x9a`, `0x1000`-byte zero-fill,
    `flcn+0x578` increment, record, optional `map_gpu`, and rollback at every
    step including stock's non-decremented `flcn+0x578` on late failure).
  - `_nv028474rm`: shared channel-group context release transaction (guard
    ordering, `fixed_context`/missing-desc short-circuits, lookup-error
    handling, `flcn+0x578` decrement and zero-count assert path, `detach`,
    `forget`, `free`, `destroy`).

Fixture-supplied (hooked): diagnostics (`_nv047869rm`, `_nv046745rm`,
`_nv046747rm`, `_nv047868rm`), `_nv043691rm` (aperture alloc attempt),
`_nv028412rm` (Falcon post-init), `_nv031390rm` (reset/state gate),
`_nv039860rm` (context lookup), `_nv021732rm` (memdesc flag query),
`_nv043694rm` (describe), `_nv043753rm` (attach_gpu), `_nv043739rm` (map_cpu),
`_nv043773rm` (unmap_cpu), `_nv040021rm` (record/forget), `_nv005245rm`
(skip-map object lookup), `_nv040013rm` (map_gpu), `_nv040025rm` (detach),
`_nv043704rm` (free), `_nv043699rm` (destroy), plus indirect targets
`GPU_210` and `SKIP_MAP_FN`. No hardware is touched.
"""

from __future__ import annotations

import argparse, bisect, struct, sys
from pathlib import Path

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

from _binary_path import REFERENCE_580_SHA256, resolve_580_binary, verify_580_binary  # noqa: E402

CONTEXT_BYTES, CONTEXT_ALIGNMENT = 0x1000, 0x100
MSENC_ENGINE_BASE, MEMDESC_TAG = 0xE97B6C00, 0x9A
FLAG_BASE, FLAG_EXT = 0x02000000, 0x1002000000

STATUS_OK, STATUS_NO_MEMORY, STATUS_INVALID_ARGUMENT = 0x00, 0x1A, 0x1F
STATUS_INVALID_CHANNEL, STATUS_INVALID_OBJECT, STATUS_INVALID_STATE, STATUS_TIMEOUT = 0x21, 0x31, 0x40, 0x65

TEXT, RODATA, DATA, STACK, STOP, OTHER = (0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000)
GPU, OBJMSENC, IFACE, FLCN = DATA, DATA + 0x6000, DATA + 0x7000, DATA + 0x8000
CHAN, CHAN_SUB, CHAN_GRP, DESC = DATA + 0x9000, DATA + 0xA000, DATA + 0xB000, DATA + 0xC000
CLASS_BUF, OUT_PTR, OUT_CACHE, PLACEMENTS = DATA + 0xD000, DATA + 0xE000, DATA + 0xE100, DATA + 0xE200
SKIP_OBJ, SKIP_VTBL, CPU_BUF = DATA + 0xE300, DATA + 0xE400, DATA + 0x10000
INDIRECT, GPU_210, SKIP_MAP_FN = STOP + 0x100, STOP + 0x200, STOP + 0x300

ROOTS = ("_nv043743rm", "_nv043692rm", "_nv046276rm", "_nv028380rm", "_nv028474rm")
HOOKED = (
    "_nv047869rm", "_nv046745rm", "_nv046747rm", "_nv047868rm",
    "_nv043691rm", "_nv028412rm", "_nv031390rm", "_nv039860rm",
    "_nv021732rm", "_nv043694rm", "_nv043753rm", "_nv043739rm",
    "_nv043773rm", "_nv040021rm", "_nv005245rm", "_nv040013rm",
    "_nv040025rm", "_nv043704rm", "_nv043699rm",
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

        self.rodata_addr = {
            name: RODATA + self.by_name[name]["st_value"]
            for name in ("_nv000008rm", "_nv000010rm")
        }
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
        for addr, label in ((GPU_210, "GPU_210"), (SKIP_MAP_FN, "SKIP_MAP_FN")):
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(label), begin=addr, end=addr)

    def reset_state(self) -> None:
        self.state = {
            "calls": [], "asserts": [], "diag_logs": [], "attempts": [],
            "alloc_results": {}, "alloc_default": STATUS_OK,
            "gate_blocked": False, "existing_desc": 0, "lookup_status": STATUS_OK,
            "flag_21732": 0, "describe_args": None, "describe_status": STATUS_OK,
            "attach_args": None, "attach_status": STATUS_OK, "map_cpu_null": False,
            "record_args": [], "record_status": STATUS_OK, "skip_map": False,
            "map_gpu_status": STATUS_OK, "detach_status": STATUS_OK,
            "post_init_args": None, "gpu_210_called": False,
        }
        self.cpu.mem_write(DATA, bytes(0x20000))
        self.q(OBJMSENC + 0x1A0, IFACE); self.q(IFACE + 0x18, FLCN); self.q(OBJMSENC + 0x210, GPU_210)
        self.q(FLCN + 0x5D8, 0xDEAD0001); self.cpu.mem_write(FLCN + 0x581, b"\x01")
        self.d(FLCN + 0x56C, CONTEXT_BYTES); self.q(FLCN + 0x5E0, self.rodata_addr["_nv000008rm"])
        self.d(FLCN + 0x5E8, 2); self.d(FLCN + 0x5EC, MSENC_ENGINE_BASE | 1)
        self.d(FLCN + 0x5F8, 1); self.q(FLCN + 0x600, CLASS_BUF); self.d(CLASS_BUF, 0xC2B7)
        self.q(CHAN + 0x250, SKIP_OBJ); self.q(CHAN + 0x278, CHAN_SUB); self.q(CHAN_SUB + 0x138, CHAN_GRP)
        self.d(CHAN + 0x270, 0x0A); self.d(CHAN + 0x274, 0x02)
        self.q(DESC, GPU); self.q(SKIP_OBJ, SKIP_VTBL); self.q(SKIP_VTBL + 0x1A0, SKIP_MAP_FN)

    def _leave(self, emu, value: int = 0) -> None:
        rsp = emu.reg_read(self._rsp)
        emu.reg_write(self._rsp, rsp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])

    def _make_hook(self, name: str):
        def run(emu, _address, _size, _unused) -> None:
            args = [emu.reg_read(r) for r in self.arg_regs]
            ret = 0
            st = self.state
            if name == "_nv047869rm":
                st["diag_logs"].append((args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv047868rm":
                st["diag_logs"].append((args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF))
            elif name == "_nv046745rm":
                st["asserts"].append(args[0] & 0xFFFFFFFF)
            elif name == "_nv046747rm":
                st["asserts"].append((args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv043691rm":
                space = self.u32(args[0] + 0x70)
                st["attempts"].append(space)
                st["calls"].append("alloc_attempt")
                ret = st["alloc_results"].get(space, st["alloc_default"])
            elif name == "_nv028412rm":
                st["post_init_args"] = (args[0], args[1])
                st["calls"].append("post_init")
            elif name == "GPU_210":
                st["gpu_210_called"] = True
                st["calls"].append("gpu_210")
            elif name == "_nv031390rm":
                st["calls"].append("gate")
                ret = 1 if st["gate_blocked"] else 0
            elif name == "_nv039860rm":
                st["calls"].append("lookup")
                self.q(args[2], st["existing_desc"])
                ret = st["lookup_status"]
            elif name == "_nv021732rm":
                ret = st["flag_21732"]
            elif name == "_nv043694rm":
                st["calls"].append("describe")
                rsp = emu.reg_read(self._rsp)
                cache_attr = struct.unpack("<Q", emu.mem_read(rsp + 8, 8))[0] & 0xFFFFFFFF
                flags = struct.unpack("<Q", emu.mem_read(rsp + 16, 8))[0]
                st["describe_args"] = (
                    args[1], args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF,
                    args[4] & 0xFFFFFFFF, args[5] & 0xFFFFFFFF, cache_attr, flags,
                )
                ret = st["describe_status"]
                if ret == STATUS_OK:
                    self.q(args[0], DESC)
            elif name == "_nv043753rm":
                st["calls"].append("attach_gpu")
                st["attach_args"] = (args[0], args[1])
                ret = st["attach_status"]
            elif name == "_nv043739rm":
                st["calls"].append("map_cpu")
                if st["map_cpu_null"]:
                    ret = 0
                else:
                    self.cpu.mem_write(CPU_BUF, b"\xAA" * CONTEXT_BYTES)
                    ret = CPU_BUF
            elif name == "_nv043773rm":
                st["calls"].append("unmap_cpu")
            elif name == "_nv040021rm":
                st["calls"].append("record" if args[3] else "forget")
                st["record_args"].append((args[1], args[2] & 0xFFFFFFFF, args[3]))
                ret = st["record_status"] if args[3] else STATUS_OK
            elif name == "_nv005245rm":
                ret = SKIP_OBJ
            elif name == "SKIP_MAP_FN":
                ret = 1 if st["skip_map"] else 0
            elif name == "_nv040013rm":
                st["calls"].append("map_gpu")
                ret = st["map_gpu_status"]
            elif name == "_nv040025rm":
                st["calls"].append("detach")
                ret = st["detach_status"]
            elif name == "_nv043704rm":
                st["calls"].append("free")
            elif name == "_nv043699rm":
                st["calls"].append("destroy")
            else:
                raise RuntimeError(f"unexpected hook: {name}")
            self._leave(emu, ret)

        return run

    def call(self, name: str, *arguments: int) -> int:
        for reg, val in zip(self.arg_regs, arguments, strict=False):
            self.cpu.reg_write(reg, val)
        rsp = STACK + 0xFFC8
        self.cpu.reg_write(self._rsp, rsp)
        self.cpu.reg_write(self._rbp, STACK + 0x8000)
        self.cpu.mem_write(rsp, struct.pack("<Q", STOP))
        self.cpu.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=400000)
        if self.cpu.reg_read(self._rip) != STOP:
            raise RuntimeError(f"{name} did not return")
        return self.cpu.reg_read(self._rax) & 0xFFFFFFFF

    def d(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))
    def q(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<Q", val))
    def u32(self, addr: int) -> int: return struct.unpack("<I", self.cpu.mem_read(addr, 4))[0]
    def u64(self, addr: int) -> int: return struct.unpack("<Q", self.cpu.mem_read(addr, 8))[0]
    def u8(self, addr: int) -> int: return self.cpu.mem_read(addr, 1)[0]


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

    # 1. _nv043743rm: placement selector & cpuCacheAttrib
    tbl_fb = h.rodata_addr["_nv000008rm"]
    tbl_sys = h.rodata_addr["_nv000010rm"]
    check("table_fb_words", struct.unpack("<2I", h.cpu.mem_read(tbl_fb, 8)) == (2, 0))
    check("table_sys_words", struct.unpack("<2I", h.cpu.mem_read(tbl_sys, 8)) == (1, 0))
    for sel, exp_tbl, exp_cache in (
        (1, tbl_sys, 0),
        (2, tbl_sys, 1),
        (3, tbl_fb, 2),
        (0, 0xCAFEBABE, 0x55),
        (4, 0xCAFEBABE, 0x55),
    ):
        h.reset_state()
        h.q(OUT_PTR, 0xCAFEBABE)
        h.d(OUT_CACHE, 0x55)
        h.call("_nv043743rm", sel, 0, OUT_PTR, OUT_CACHE)
        got_tbl, got_cache = h.u64(OUT_PTR), h.u32(OUT_CACHE)
        check(
            f"sel_{sel}",
            got_tbl == exp_tbl and got_cache == exp_cache,
            f"got=({got_tbl:#x}, {got_cache}) exp=({exp_tbl:#x}, {exp_cache})",
        )

    # 2. _nv043692rm: aperture allocation loop & override
    h.reset_state()
    rc = h.call("_nv043692rm", DESC, 0)
    check("alloc_null_list", rc == STATUS_INVALID_ARGUMENT and not h.state["attempts"])

    h.reset_state()
    h.d(PLACEMENTS, 0)
    rc = h.call("_nv043692rm", DESC, PLACEMENTS)
    check("alloc_empty_list", rc == STATUS_INVALID_ARGUMENT and not h.state["attempts"])

    h.reset_state()
    h.cpu.mem_write(PLACEMENTS, struct.pack("<3I", 2, 1, 0))
    h.state["alloc_results"] = {2: STATUS_NO_MEMORY, 1: STATUS_OK}
    rc = h.call("_nv043692rm", DESC, PLACEMENTS)
    check("alloc_fallback_fb_to_sys", rc == STATUS_OK and h.state["attempts"] == [2, 1] and h.u32(DESC + 0x70) == 1)

    h.reset_state()
    h.cpu.mem_write(PLACEMENTS, struct.pack("<3I", 2, 1, 0))
    h.state["alloc_results"] = {2: STATUS_NO_MEMORY, 1: STATUS_TIMEOUT}
    rc = h.call("_nv043692rm", DESC, PLACEMENTS)
    check("alloc_all_fail_last_status", rc == STATUS_TIMEOUT and h.state["attempts"] == [2, 1])

    # memdesc+0x08 bit 7 with gpu+0x916==0 overrides list to _nv000008rm ([2, 0])
    h.reset_state()
    h.cpu.mem_write(PLACEMENTS, struct.pack("<2I", 1, 0))
    h.d(DESC + 0x08, 0x80)
    h.state["alloc_default"] = STATUS_NO_MEMORY
    rc = h.call("_nv043692rm", DESC, PLACEMENTS)
    check("alloc_override_to_fb", rc == STATUS_NO_MEMORY and h.state["attempts"] == [2])

    # gpu+0x916==1 and gpu+0x52fc==0 keeps caller's list
    h.reset_state()
    h.cpu.mem_write(PLACEMENTS, struct.pack("<2I", 1, 0))
    h.d(DESC + 0x08, 0x80)
    h.cpu.mem_write(GPU + 0x916, b"\x01")
    rc = h.call("_nv043692rm", DESC, PLACEMENTS)
    check("alloc_override_skipped", rc == STATUS_OK and h.state["attempts"] == [1])

    # gpu+0x916==1 and gpu+0x52fc==1 still overrides to _nv000008rm
    h.reset_state()
    h.cpu.mem_write(PLACEMENTS, struct.pack("<2I", 1, 0))
    h.d(DESC + 0x08, 0x80)
    h.cpu.mem_write(GPU + 0x916, b"\x01")
    h.cpu.mem_write(GPU + 0x52FC, b"\x01")
    rc = h.call("_nv043692rm", DESC, PLACEMENTS)
    check("alloc_override_52fc", rc == STATUS_OK and h.state["attempts"] == [2])

    # 3. _nv046276rm: OBJMSENC Falcon initializer
    for inst, exp_mc in ((0, 0x26), (1, 0x27), (2, 0x28), (3, 0xB7)):
        h.reset_state()
        h.d(OBJMSENC + 0x304, inst)
        h.cpu.mem_write(OBJMSENC + 0xFB, b"\x01")
        rc = h.call("_nv046276rm", GPU, OBJMSENC)
        check(
            f"msenc_init_inst_{inst}",
            rc == STATUS_OK
            and h.u64(FLCN + 0x564) == 0xFFF20000FFF2
            and h.u64(FLCN + 0x56C) == 0x4000000001000
            and h.u32(FLCN + 0x5EC) == (MSENC_ENGINE_BASE | inst)
            and h.u32(FLCN + 0x57C) == exp_mc
            and h.u8(FLCN + 0x3A2) == 1
            and h.state["gpu_210_called"]
            and h.state["post_init_args"] == (GPU, FLCN)
            and not h.state["asserts"],
            f"key={h.u32(FLCN + 0x5EC):#x} mc={h.u32(FLCN + 0x57C):#x}",
        )

    # 4. _nv028380rm: guard ordering
    guards = (
        ("null_chan", lambda: None, 0, STATUS_INVALID_CHANNEL, 0x212),
        ("null_5d8", lambda: h.q(FLCN + 0x5D8, 0), CHAN, STATUS_INVALID_STATE, 0x214),
        ("zero_581", lambda: h.cpu.mem_write(FLCN + 0x581, b"\x00"), CHAN, STATUS_INVALID_STATE, 0x215),
        ("gate_blocked", lambda: h.state.__setitem__("gate_blocked", True), CHAN, STATUS_INVALID_STATE, 0x217),
        ("null_class_buf", lambda: h.q(FLCN + 0x600, 0), CHAN, STATUS_INVALID_OBJECT, 0x21D),
        ("zero_class_cnt", lambda: h.d(FLCN + 0x5F8, 0), CHAN, STATUS_INVALID_OBJECT, 0x21D),
        ("class_miss", lambda: h.d(CLASS_BUF, 0xC3B7), CHAN, STATUS_INVALID_OBJECT, 0x21D),
    )
    for label, setup, chan_arg, exp_rc, exp_assert in guards:
        h.reset_state()
        setup()
        rc = h.call("_nv028380rm", GPU, FLCN, chan_arg, 0xC2B7)
        check(
            f"alloc_guard_{label}",
            rc == exp_rc and h.state["asserts"] == [exp_assert] and "describe" not in h.state["calls"],
            f"rc={rc:#x} asserts={h.state['asserts']}",
        )

    # fixed_context & existing context short-circuits
    h.reset_state()
    h.cpu.mem_write(CHAN + 0x3A0, b"\x01")
    rc = h.call("_nv028380rm", GPU, FLCN, CHAN, 0xC2B7)
    check("alloc_fixed_context", rc == STATUS_OK and h.state["calls"] == ["gate"])

    h.reset_state()
    h.state["existing_desc"] = DESC
    rc = h.call("_nv028380rm", GPU, FLCN, CHAN, 0xC2B7)
    check("alloc_existing_reuse", rc == STATUS_OK and h.state["calls"] == ["gate", "lookup"])

    # Happy path + flag selection + tag 0x9a + zero-fill
    h.reset_state()
    rc = h.call("_nv028380rm", GPU, FLCN, CHAN, 0xC2B7)
    check(
        "alloc_happy_path",
        rc == STATUS_OK
        and h.state["calls"] == [
            "gate", "lookup", "describe", "attach_gpu", "alloc_attempt",
            "map_cpu", "unmap_cpu", "record", "map_gpu",
        ]
        and h.state["describe_args"] == (GPU, CONTEXT_BYTES, CONTEXT_ALIGNMENT, 1, 0, 2, FLAG_BASE)
        and h.state["attach_args"] == (DESC, 0)
        and h.u32(DESC + 0xA0) == MEMDESC_TAG
        and h.cpu.mem_read(CPU_BUF, CONTEXT_BYTES) == bytes(CONTEXT_BYTES)
        and h.u32(FLCN + 0x578) == 1
        and h.state["record_args"] == [(CHAN, MSENC_ENGINE_BASE | 1, DESC)],
        f"calls={h.state['calls']} desc_args={h.state['describe_args']} attach={h.state['attach_args']}",
    )

    # Extended flag when _nv021732rm != 0 and chan_grp+0x1c8 != 0
    h.reset_state()
    h.state["flag_21732"] = 1
    h.q(CHAN_GRP + 0x1C8, 0x1234)
    h.state["skip_map"] = True
    rc = h.call("_nv028380rm", GPU, FLCN, CHAN, 0xC2B7)
    check(
        "alloc_ext_flag_and_skip_map",
        rc == STATUS_OK
        and h.state["describe_args"][6] == FLAG_EXT
        and h.state["attach_args"] == (DESC, 0x1234)
        and "map_gpu" not in h.state["calls"]
        and h.u32(FLCN + 0x578) == 1,
    )

    # Failure rollback matrix (note: stock keeps flcn+0x578 incremented on record/map_gpu failure)
    rollback_cases = (
        ("describe", lambda: h.state.__setitem__("describe_status", STATUS_TIMEOUT),
         STATUS_TIMEOUT, ["gate", "lookup", "describe"], 0),
        ("attach_gpu", lambda: h.state.__setitem__("attach_status", STATUS_TIMEOUT),
         STATUS_TIMEOUT, ["gate", "lookup", "describe", "attach_gpu", "free", "destroy"], 0),
        ("alloc_attempt", lambda: h.state.__setitem__("alloc_default", STATUS_TIMEOUT),
         STATUS_TIMEOUT, ["gate", "lookup", "describe", "attach_gpu", "alloc_attempt", "free", "destroy"], 0),
        ("map_cpu", lambda: h.state.__setitem__("map_cpu_null", True),
         STATUS_NO_MEMORY, ["gate", "lookup", "describe", "attach_gpu", "alloc_attempt", "map_cpu", "free", "destroy"], 0),
        ("record", lambda: h.state.__setitem__("record_status", STATUS_TIMEOUT),
         STATUS_TIMEOUT, ["gate", "lookup", "describe", "attach_gpu", "alloc_attempt", "map_cpu", "unmap_cpu", "record", "free", "destroy"], 1),
        ("map_gpu", lambda: h.state.__setitem__("map_gpu_status", STATUS_TIMEOUT),
         STATUS_TIMEOUT, ["gate", "lookup", "describe", "attach_gpu", "alloc_attempt", "map_cpu", "unmap_cpu", "record", "map_gpu", "forget", "free", "destroy"], 1),
    )
    for label, setup, exp_rc, exp_calls, exp_cnt in rollback_cases:
        h.reset_state()
        setup()
        rc = h.call("_nv028380rm", GPU, FLCN, CHAN, 0xC2B7)
        check(
            f"alloc_fail_{label}",
            rc == exp_rc and h.state["calls"] == exp_calls and h.u32(FLCN + 0x578) == exp_cnt,
            f"rc={rc:#x} calls={h.state['calls']} cnt={h.u32(FLCN + 0x578)}",
        )

    # 5. _nv028474rm: release transaction
    h.reset_state()
    rc = h.call("_nv028474rm", GPU, FLCN, 0)
    check("release_null_chan", rc == STATUS_INVALID_CHANNEL and h.state["asserts"] == [0x2E8])

    h.reset_state()
    h.q(FLCN + 0x5D8, 0)
    h.cpu.mem_write(FLCN + 0x581, b"\x00")
    rc = h.call("_nv028474rm", GPU, FLCN, 0)
    check("release_multi_assert_null_chan", rc == STATUS_INVALID_CHANNEL and h.state["asserts"] == [0x2E5, 0x2E6, 0x2E8])

    h.reset_state()
    h.cpu.mem_write(CHAN + 0x3A0, b"\x01")
    rc = h.call("_nv028474rm", GPU, FLCN, CHAN)
    check("release_fixed_context", rc == STATUS_OK and not h.state["calls"])

    h.reset_state()
    h.state["existing_desc"] = 0
    rc = h.call("_nv028474rm", GPU, FLCN, CHAN)
    check("release_missing_desc", rc == STATUS_OK and h.state["calls"] == ["lookup"])

    h.reset_state()
    h.state["existing_desc"] = DESC
    h.d(FLCN + 0x578, 1)
    rc = h.call("_nv028474rm", GPU, FLCN, CHAN)
    check(
        "release_happy_path",
        rc == STATUS_OK
        and h.state["calls"] == ["lookup", "detach", "forget", "free", "destroy"]
        and h.u32(FLCN + 0x578) == 0
        and not h.state["asserts"],
    )

    h.reset_state()
    h.state["existing_desc"] = DESC
    h.d(FLCN + 0x578, 1)
    h.state["detach_status"] = STATUS_TIMEOUT
    rc = h.call("_nv028474rm", GPU, FLCN, CHAN)
    check(
        "release_ignores_detach_error",
        rc == STATUS_OK
        and h.state["calls"] == ["lookup", "detach", "forget", "free", "destroy"]
        and h.u32(FLCN + 0x578) == 0,
    )

    h.reset_state()
    h.state["existing_desc"] = DESC
    h.d(FLCN + 0x578, 0)
    rc = h.call("_nv028474rm", GPU, FLCN, CHAN)
    check("release_zero_count_asserts_and_underflows",
          rc == STATUS_OK and h.state["asserts"] == [0x304] and h.u32(FLCN + 0x578) == 0xFFFFFFFF)

    h.reset_state()
    h.state["existing_desc"] = DESC
    h.state["lookup_status"] = STATUS_TIMEOUT
    h.d(FLCN + 0x578, 1)
    rc = h.call("_nv028474rm", GPU, FLCN, CHAN)
    check(
        "release_lookup_error_still_cleans_nonnull",
        rc == STATUS_TIMEOUT
        and h.state["calls"] == ["lookup", "detach", "forget", "free", "destroy"]
        and h.u32(FLCN + 0x578) == 0,
    )

    return passed, failed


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
    harness = OracleHarness(binary_path)
    passed, failed = run_checks(harness)
    print(f"gp104 video context binary oracle: {passed} passed, {failed} failed")
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
