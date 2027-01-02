#!/usr/bin/env python3
"""Unicorn binary oracle for GP104 OBJBSP (NVDEC0) helper functions.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for the
remaining GP104 `OBJBSP`/Falcon helpers referenced in
`src/nvidia/src/gpu/nvdec_gp104.rs`:
  - `_nv046934rm`: base register getter (`base = 0x8_4000`, flag `1`, `base2 = 0x8_4600`).
  - `_nv046468rm`: engine init (desc `0x8f99_e100 | inst`, tag `0x0e + inst`,
    registry queries `RmDisableBsp`/`RmDisableBspLoad`/`RMForceNvdecUcodeEncryption`,
    `[flcn+0x3a2]` copy, `_nv028412rm` call, `[objbsp+0x448]` clear, null flcn assert).
  - `_nv016036rm`: class `0xc2b0` (`NVC2B0_VIDEO_DECODER`) dispatch vs unknown class (`0x22`).
  - `_nv046969rm`: `0x2_1644` bit 0 query (clear -> `1`, set -> `0`).
  - `_nv046956rm`: WPR1 LS NVDEC descriptor selection via `[objbsp+0x3d8]`.
  - `_nv046476rm`: `MAILBOX0` (`+0x40`) scrub status (`0xfeed_0000`/`0xfeed_0001`/else `0x40`).
  - `_nv046984rm`: BLCG (`_nv030976rm`) + SLCG (`[gpu+0x5c8]`) load on `0x8_4000`.
  - `_nv046466rm`: channel alloc (scrub wait + ignore-status divergence `SD-5158`,
    LS-mode ACR bootstrap on inst 0, error abort, tail-call `_nv028381rm`).
  - `_nv046472rm`: channel free (null `rdx` -> `0x1f`, tail-call `_nv028475rm`).
  - `_nv046474rm`: channel alloc count getter (`[flcn+0x578]`).
  - `_nv046470rm`: unload (calls `_nv019396rm` iff loaded & inst 0 & `objacr != NULL`).
  - `_nv028782rm`: `CPUCTL` (`0x100`) bit 4 (`HALTED`) poll and timeout (`0x65`).
  - `_nv028764rm`: `STARTCPU` via `CPUCTL_ALIAS` (`0x130`) when `CPUCTL_ALIAS_EN`
    (`0x40`) is set, else `CPUCTL` (`0x100`) gated by `[flcn+0x1d0]`, and mode 2/3 path.

Fixture-supplied (hooked): diagnostics (`_nv047869rm`, `_nv046745rm`, `_nv046752rm`),
BAR0/Falcon IO (`_nv053907rm`, `_nv028672rm`, `_nv028674rm`), registry (`_nv049786rm`),
timer/delay (`_nv059509rm`, `_nv059505rm`, `_nv049819rm`), and downstream/superclass
calls (`_nv028412rm`, `_nv017874rm`, `_nv030976rm`, `_nv028381rm`, `_nv028475rm`,
`_nv019396rm`), plus indirect vtable stubs. No hardware is touched.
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

GP104_NVDEC_BASE, GP104_NVDEC_BASE2 = 0x84000, 0x84600
REG_21644 = 0x21644
FALCON_MAILBOX0, FALCON_CPUCTL, FALCON_CPUCTL_ALIAS = 0x40, 0x100, 0x130
CPUCTL_STARTCPU, CPUCTL_HALTED, CPUCTL_ALIAS_EN = 0x02, 0x10, 0x40
NVDEC_DESC, NVDEC_TAG, NVDEC_CLASS = 0x8F99E100, 0x0E, 0xC2B0
SCRUB_IN_PROGRESS, SCRUB_COMPLETE = 0xFEED0000, 0xFEED0001
LS_ALT_IMG, LS_ALT_LAYOUT = 0x01147148, 0x01147118
LS_PRI_IMG, LS_PRI_LAYOUT = 0x01147160, 0x01147130

STATUS_OK, STATUS_INVALID_ARGUMENT, STATUS_NOT_SUPPORTED = 0x00, 0x1F, 0x22
STATUS_INVALID_STATE, STATUS_TIMEOUT = 0x40, 0x65

TEXT, RODATA, DATA, STACK, STOP, OTHER = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x60000000,
)
GPU, OBJBSP, IFACE, FLCN, OBJACR = (
    DATA, DATA + 0x5000, DATA + 0x6000, DATA + 0x7000, DATA + 0x8000,
)
OUT, PARAMS, OBJ_CTX, CTX_INFO = (
    DATA + 0x9000, DATA + 0xA000, DATA + 0xB000, DATA + 0xC000,
)
INDIRECT = STOP + 0x100
VTABLES = {
    STOP + 0x200: "GPU_5C8", STOP + 0x300: "OBJBSP_3D8", STOP + 0x400: "OBJBSP_2C0",
    STOP + 0x500: "OBJBSP_278", STOP + 0x600: "OBJBSP_2C8", STOP + 0x700: "OBJBSP_288",
    STOP + 0x800: "OBJACR_1A8", STOP + 0x900: "FLCN_1D0", STOP + 0xA00: "FLCN_2A0",
}

ROOTS = (
    "_nv046934rm", "_nv046468rm", "_nv016036rm", "_nv046969rm", "_nv046956rm",
    "_nv046476rm", "_nv046984rm", "_nv046466rm", "_nv046472rm", "_nv046474rm",
    "_nv046470rm", "_nv028782rm", "_nv028764rm",
)
HOOKED = (
    "_nv047869rm", "_nv046745rm", "_nv046752rm", "_nv053907rm", "_nv028672rm",
    "_nv028674rm", "_nv049786rm", "_nv028412rm", "_nv017874rm", "_nv030976rm",
    "_nv028381rm", "_nv028475rm", "_nv019396rm", "_nv059509rm", "_nv059505rm",
    "_nv049819rm",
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
            starts = sorted((s["st_value"], s["st_size"], s.name) for s in symbols if s["st_shndx"] == text_shndx and s["st_size"])
            relocations = sorted((r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"]) for r in elf.get_section_by_name(".rela.text").iter_relocations())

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
                    raise RuntimeError(f"relocation value {value:#x} out of range in {name}+{off - start:#x}")
                struct.pack_into("<i", text, off, value)

        self.cpu = Uc(UC_ARCH_X86, UC_MODE_64)
        for addr, size in ((TEXT, (len(text) + 4095) & ~4095), (RODATA, (len(rodata) + 4095) & ~4095), (DATA, 0x20000), (STACK, 0x10000), (STOP, 0x1000)):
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
        for addr, label in VTABLES.items():
            self.cpu.hook_add(UC_HOOK_CODE, self._make_hook(label), begin=addr, end=addr)

    def reset_state(self) -> None:
        self.state = {
            "bar0": {}, "bar0_seq": {}, "bar0_reads": [], "bar0_writes": [],
            "calls": [], "asserts": [], "logs": [], "reg_keys": {},
            "slot_3d8": True, "acr_rc": 0, "flcn_1d0": 1,
            "alloc_rc": 0, "free_rc": 0, "unload_rc": 0,
            "timeout_after": None, "polls": 0, "delays": 0,
        }
        self.cpu.mem_write(DATA, bytes(0x10000))
        self.q(GPU + 0x5C8, STOP + 0x200)
        self.q(GPU + 0x20C0, OBJACR)
        self.q(OBJACR + 0x1A8, STOP + 0x800)
        self.q(OBJBSP + 0x1A0, IFACE)
        self.q(OBJBSP + 0x3D8, STOP + 0x300)
        self.q(OBJBSP + 0x2C0, STOP + 0x400)
        self.q(OBJBSP + 0x278, STOP + 0x500)
        self.q(OBJBSP + 0x2C8, STOP + 0x600)
        self.q(OBJBSP + 0x288, STOP + 0x700)
        self.q(IFACE + 0x18, FLCN)
        self.q(FLCN + 0x1D0, STOP + 0x900)
        self.q(FLCN + 0x2A0, STOP + 0xA00)
        self.d(FLCN + 0x548, GP104_NVDEC_BASE)
        self.q(OBJ_CTX + 0x6A8, CTX_INFO)

    def _read_cstr(self, addr: int) -> str:
        raw = bytes(self.cpu.mem_read(addr, 64))
        return raw.split(b"\x00", 1)[0].decode("ascii", "replace")

    def _read_bar0(self, offset: int) -> int:
        offset &= 0xFFFFFFFF
        self.state["bar0_reads"].append(offset)
        seq = self.state["bar0_seq"].get(offset)
        if seq:
            return (seq.pop(0) if len(seq) > 1 else seq[0]) & 0xFFFFFFFF
        return self.state["bar0"].get(offset, 0) & 0xFFFFFFFF

    def _leave(self, emu, value: int = 0) -> None:
        sp = emu.reg_read(self._rsp)
        emu.reg_write(self._rsp, sp + 8)
        emu.reg_write(self._rax, value & 0xFFFFFFFFFFFFFFFF)
        emu.reg_write(self._rip, struct.unpack("<Q", emu.mem_read(sp, 8))[0])

    def _make_hook(self, name: str):
        def run(emu, _addr, _size, _ud) -> None:
            args = [emu.reg_read(r) for r in self.arg_regs]
            ret = 0
            st = self.state
            if name == "_nv047869rm":
                st["logs"].append((args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv046745rm":
                st["asserts"].append(args[0] & 0xFFFFFFFF)
            elif name == "_nv046752rm":
                st["calls"].append(("assert_status", args[1] & 0xFFFFFFFF))
            elif name == "_nv053907rm":
                ret = self._read_bar0(args[3])
            elif name == "_nv028672rm":
                ret = self._read_bar0(self.u32(FLCN + 0x548) + (args[2] & 0xFFFFFFFF))
            elif name == "_nv028674rm":
                off = self.u32(FLCN + 0x548) + (args[2] & 0xFFFFFFFF)
                st["bar0_writes"].append((off, args[3] & 0xFFFFFFFF))
            elif name == "_nv049786rm":
                key = self._read_cstr(args[1])
                st["calls"].append(("reg", key))
                if key in st["reg_keys"]:
                    self.d(args[2], st["reg_keys"][key])
                else:
                    ret = STATUS_INVALID_STATE
            elif name == "_nv028412rm":
                st["calls"].append(("flcn_init", args[1]))
            elif name == "_nv017874rm":
                st["calls"].append(("desc_id", args[0]))
                ret = 0x1234 if args[0] == LS_ALT_LAYOUT else 0x5678
            elif name == "_nv030976rm":
                st["calls"].append(("blcg", args[1] & 0xFFFFFFFF))
            elif name == "GPU_5C8":
                st["calls"].append(("slcg", args[1] & 0xFFFFFFFF))
            elif name == "OBJBSP_3D8":
                st["calls"].append("OBJBSP_3D8")
                ret = 1 if st["slot_3d8"] else 0
            elif name in ("OBJBSP_2C0", "OBJBSP_278", "OBJBSP_2C8", "OBJBSP_288"):
                ret = {"OBJBSP_2C0": LS_ALT_IMG, "OBJBSP_278": LS_ALT_LAYOUT, "OBJBSP_2C8": LS_PRI_IMG, "OBJBSP_288": LS_PRI_LAYOUT}[name]
            elif name == "OBJACR_1A8":
                st["calls"].append("ACR_BOOT")
                ret = st["acr_rc"]
            elif name == "_nv028381rm":
                st["calls"].append(("flcn_alloc", args[3] & 0xFFFFFFFF))
                ret = st["alloc_rc"]
            elif name == "_nv028475rm":
                st["calls"].append(("flcn_free", args[2], args[3] & 0xFFFFFFFF))
                ret = st["free_rc"]
            elif name == "_nv019396rm":
                st["calls"].append(("acr_unload", args[1]))
                ret = st["unload_rc"]
            elif name == "_nv059509rm":
                st["calls"].append("timer_init")
            elif name == "_nv059505rm":
                st["polls"] += 1
                if st["timeout_after"] is not None and st["polls"] >= st["timeout_after"]:
                    ret = STATUS_TIMEOUT
            elif name == "_nv049819rm":
                st["delays"] += 1
            elif name == "FLCN_1D0":
                st["calls"].append("FLCN_1D0")
                ret = st["flcn_1d0"]
            elif name == "FLCN_2A0":
                st["calls"].append("FLCN_2A0")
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
            raise RuntimeError(f"{name} did not return to STOP sentinel")
        return self.cpu.reg_read(self._rax) & 0xFFFFFFFF

    def d(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))
    def q(self, addr: int, val: int) -> None: self.cpu.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))
    def u8(self, addr: int) -> int: return self.cpu.mem_read(addr, 1)[0]
    def u32(self, addr: int) -> int: return struct.unpack("<I", self.cpu.mem_read(addr, 4))[0]
    def u64(self, addr: int) -> int: return struct.unpack("<Q", self.cpu.mem_read(addr, 8))[0]


def run_checks(h: OracleHarness) -> tuple[int, int]:
    passed = failed = 0

    def check(label: str, cond: bool, detail: str = "") -> None:
        nonlocal passed, failed
        if cond:
            passed += 1
        else:
            failed += 1
            print(f"FAIL [{label}]: {detail}", file=sys.stderr)

    # 1. _nv046934rm: base=0x84000, flag=1, base2=0x84600
    h.reset_state()
    h.call("_nv046934rm", GPU, OBJBSP, OUT)
    check(
        "reg_bases",
        h.u8(OUT) == 1 and h.u32(OUT + 4) == GP104_NVDEC_BASE and h.u32(OUT + 0xC) == GP104_NVDEC_BASE2,
        f"flag={h.u8(OUT)} b1={h.u32(OUT + 4):#x} b2={h.u32(OUT + 0xC):#x}",
    )

    # 2. _nv046468rm: engine desc, tag, registry flags, flcn+0x3a2 copy, objbsp+0x448 clear
    for inst in (0, 2):
        h.reset_state()
        h.d(OBJBSP + 0x4A0, inst)
        h.cpu.mem_write(OBJBSP + 0xFB, b"\x01")
        h.d(OBJBSP + 0x448, 0xCAFEBABE)
        h.state["reg_keys"] = {"RmDisableBsp": 1, "RmDisableBspLoad": 1, "RMForceNvdecUcodeEncryption": 1}
        rc = h.call("_nv046468rm", GPU, OBJBSP)
        check(
            f"engine_init_inst_{inst}",
            rc == STATUS_OK and h.u32(FLCN + 0x5EC) == (NVDEC_DESC | inst)
            and h.u32(FLCN + 0x57C) == (NVDEC_TAG + inst) and h.u8(OBJBSP + 0x50) == 1
            and h.u8(OBJBSP + 0x420) == 1 and h.u8(OBJBSP + 0x421) == 1
            and h.u8(FLCN + 0x3A2) == 1 and h.u32(OBJBSP + 0x448) == 0
            and ("flcn_init", FLCN) in h.state["calls"],
            f"rc={rc:#x} desc={h.u32(FLCN + 0x5EC):#x} tag={h.u32(FLCN + 0x57C):#x}",
        )

    # 3. _nv016036rm: class 0xc2b0 vs unknown class
    h.reset_state()
    h.d(PARAMS, 0x11223344)
    h.d(PARAMS + 4, 0x55667788)
    rc = h.call("_nv016036rm", GPU, OBJ_CTX, NVDEC_CLASS, PARAMS)
    check(
        "class_c2b0_ok",
        rc == STATUS_OK and h.u32(CTX_INFO + 0x38) == 0x11223344
        and h.u32(CTX_INFO + 0x3C) == 0x55667788 and h.u32(CTX_INFO + 0x30) == 8,
        f"rc={rc:#x} info30={h.u32(CTX_INFO + 0x30):#x}",
    )
    for bad in (0xC2AF, 0xDEAD):
        h.reset_state()
        rc = h.call("_nv016036rm", GPU, OBJ_CTX, bad, PARAMS)
        check(f"class_unknown_{bad:#x}", rc == STATUS_NOT_SUPPORTED, f"rc={rc:#x}")

    # 4. _nv046969rm: 0x2_1644 bit 0 inverted
    for raw, want in ((0x0, 1), (0x1, 0), (0xFFFFFFFE, 1), (0xBADF1201, 0)):
        h.reset_state()
        h.state["bar0"] = {REG_21644: raw}
        got = h.call("_nv046969rm", GPU, OBJBSP)
        check(
            f"slot_3d8_{raw:#x}",
            got == want and h.state["bar0_reads"] == [REG_21644],
            f"got={got} want={want}",
        )

    # 5. _nv046956rm: WPR1 LS NVDEC descriptors
    for slot, img, layout, did in ((True, LS_ALT_IMG, LS_ALT_LAYOUT, 0x1234), (False, LS_PRI_IMG, LS_PRI_LAYOUT, 0x5678)):
        h.reset_state()
        h.state["slot_3d8"] = slot
        h.q(OUT + 0xC8, 0xDEAD)
        h.q(OUT + 0xD0, 0xBEEF)
        rc = h.call("_nv046956rm", GPU, OBJBSP, OUT)
        check(
            f"ls_desc_slot_{int(slot)}",
            rc == STATUS_OK and h.u64(OUT + 0xB8) == img and h.u64(OUT + 0xB0) == layout
            and h.u64(OUT + 0xC8) == 0 and h.u64(OUT + 0xD0) == 0 and h.u32(OUT + 0x28) == did,
            f"img={h.u64(OUT + 0xB8):#x} layout={h.u64(OUT + 0xB0):#x}",
        )

    # 6. _nv046476rm: MAILBOX0 scrub completion
    for label, mbox, want_rc, want_done in (
        ("in_progress", SCRUB_IN_PROGRESS, STATUS_OK, 0),
        ("complete", SCRUB_COMPLETE, STATUS_OK, 1),
        ("garbage", 0xDEADBEEF, STATUS_INVALID_STATE, 0xAA),
        ("bus_loss", 0xFFFFFFFF, STATUS_INVALID_STATE, 0xAA),
    ):
        h.reset_state()
        h.cpu.mem_write(OUT, b"\xaa")
        h.state["bar0"] = {GP104_NVDEC_BASE + FALCON_MAILBOX0: mbox}
        rc = h.call("_nv046476rm", GPU, OBJBSP, OUT)
        check(
            f"scrub_mailbox_{label}",
            rc == want_rc and h.u8(OUT) == want_done,
            f"rc={rc:#x} done={h.u8(OUT):#x}",
        )
    h.reset_state()
    check(
        "scrub_mailbox_null",
        h.call("_nv046476rm", GPU, OBJBSP, 0) == STATUS_INVALID_ARGUMENT and not h.state["bar0_reads"],
    )

    # 7. _nv046984rm: BLCG then SLCG on 0x8_4000
    h.reset_state()
    rc = h.call("_nv046984rm", GPU, OBJBSP)
    check(
        "clock_gating_order",
        rc == STATUS_OK and h.state["calls"] == [("blcg", GP104_NVDEC_BASE), ("slcg", GP104_NVDEC_BASE)],
        repr(h.state["calls"]),
    )

    # 8. _nv046466rm: channel alloc (scrub wait ignores timeout [SD-5158], LS ACR boot, error abort)
    h.reset_state()
    h.cpu.mem_write(OBJBSP + 0x444, b"\x01")
    h.d(FLCN + 0x650, 1)
    h.state["bar0_seq"] = {GP104_NVDEC_BASE + FALCON_CPUCTL: [0, 0, CPUCTL_HALTED]}
    h.state["timeout_after"] = 2
    rc = h.call("_nv046466rm", GPU, OBJBSP, PARAMS, 0x99)
    check(
        "alloc_scrub_sd5158_and_acr",
        rc == STATUS_OK
        and h.u8(OBJBSP + 0x444) == 0
        and h.state["polls"] == 2
        and (0xE8D5084, 0x790000) in h.state["logs"]
        and h.state["bar0_reads"] == [GP104_NVDEC_BASE + FALCON_CPUCTL] * 2
        and "ACR_BOOT" in h.state["calls"]
        and ("flcn_alloc", 0x99) in h.state["calls"],
        f"rc={rc:#x} polls={h.state['polls']} logs={h.state['logs']} calls={h.state['calls']}",
    )

    h.reset_state()
    h.d(FLCN + 0x650, 1)
    h.state["acr_rc"] = STATUS_INVALID_STATE
    rc = h.call("_nv046466rm", GPU, OBJBSP, PARAMS, 0x55)
    check(
        "alloc_acr_err_aborts",
        rc == STATUS_INVALID_STATE and all(c[0] != "flcn_alloc" for c in h.state["calls"]),
        f"rc={rc:#x} calls={h.state['calls']}",
    )

    h.reset_state()
    h.d(FLCN + 0x650, 1)
    h.d(OBJBSP + 0x4A0, 1)
    rc = h.call("_nv046466rm", GPU, OBJBSP, PARAMS, 0x77)
    check(
        "alloc_inst1_skips_acr",
        rc == STATUS_OK and "ACR_BOOT" not in h.state["calls"] and ("flcn_alloc", 0x77) in h.state["calls"],
        repr(h.state["calls"]),
    )

    # 9. _nv046472rm: channel free
    h.reset_state()
    rc = h.call("_nv046472rm", GPU, OBJBSP, 0, 0x42)
    check("free_null_ctx", rc == STATUS_INVALID_ARGUMENT and h.state["asserts"] == [0x13C])
    h.reset_state()
    rc = h.call("_nv046472rm", GPU, OBJBSP, PARAMS, 0x42)
    check("free_ok", rc == STATUS_OK and h.state["calls"] == [("flcn_free", PARAMS, 0x42)])

    # 10. _nv046474rm: channel alloc count
    for count in (0, 1, 7, 0x12345678):
        h.reset_state()
        h.d(FLCN + 0x578, count)
        check(f"alloc_count_{count:#x}", h.call("_nv046474rm", GPU, OBJBSP) == count)

    # 11. _nv046470rm: unload
    h.reset_state()
    h.cpu.mem_write(FLCN + 0x584, b"\x01")
    rc = h.call("_nv046470rm", GPU, OBJBSP)
    check("unload_calls_acr", rc == STATUS_OK and h.state["calls"] == [("acr_unload", OBJACR)])
    for label, loaded, inst, acr in (("not_loaded", 0, 0, OBJACR), ("inst1", 1, 1, OBJACR), ("no_acr", 1, 0, 0)):
        h.reset_state()
        h.cpu.mem_write(FLCN + 0x584, bytes([loaded]))
        h.d(OBJBSP + 0x4A0, inst)
        h.q(GPU + 0x20C0, acr)
        rc = h.call("_nv046470rm", GPU, OBJBSP)
        check(f"unload_skip_{label}", rc == STATUS_OK and not h.state["calls"], repr(h.state["calls"]))

    # 12. _nv028782rm: wait_for_halt
    h.reset_state()
    h.state["bar0"] = {GP104_NVDEC_BASE + FALCON_CPUCTL: CPUCTL_HALTED}
    rc = h.call("_nv028782rm", GPU, FLCN, 0, 0)
    check(
        "wait_halt_immediate",
        rc == STATUS_OK and h.state["polls"] == 0
        and h.state["bar0_reads"] == [GP104_NVDEC_BASE + FALCON_CPUCTL],
    )

    h.reset_state()
    h.state["bar0_seq"] = {GP104_NVDEC_BASE + FALCON_CPUCTL: [0, 0, CPUCTL_HALTED]}
    rc = h.call("_nv028782rm", GPU, FLCN, 0, 0)
    check("wait_halt_after_polls", rc == STATUS_OK and h.state["polls"] == 2 and h.state["delays"] == 2)

    h.reset_state()
    h.state["bar0"] = {GP104_NVDEC_BASE + FALCON_CPUCTL: 0}
    h.state["timeout_after"] = 3
    rc = h.call("_nv028782rm", GPU, FLCN, 0, 0)
    check("wait_halt_timeout", rc == STATUS_TIMEOUT and (0xE8D5084, 0x790000) in h.state["logs"])

    # 13. _nv028764rm: start_cpu
    h.reset_state()
    h.state["bar0"] = {GP104_NVDEC_BASE + FALCON_CPUCTL: CPUCTL_ALIAS_EN}
    h.call("_nv028764rm", GPU, FLCN)
    check(
        "start_cpu_alias",
        h.state["bar0_writes"] == [(GP104_NVDEC_BASE + FALCON_CPUCTL_ALIAS, CPUCTL_STARTCPU)],
        repr(h.state["bar0_writes"]),
    )

    h.reset_state()
    h.state["bar0"] = {GP104_NVDEC_BASE + FALCON_CPUCTL: 0}
    h.state["flcn_1d0"] = 1
    h.call("_nv028764rm", GPU, FLCN)
    check(
        "start_cpu_direct",
        h.state["bar0_writes"] == [(GP104_NVDEC_BASE + FALCON_CPUCTL, CPUCTL_STARTCPU)],
        repr(h.state["bar0_writes"]),
    )

    h.reset_state()
    h.state["bar0"] = {GP104_NVDEC_BASE + FALCON_CPUCTL: 0}
    h.state["flcn_1d0"] = 0
    h.call("_nv028764rm", GPU, FLCN)
    check("start_cpu_gated_off", not h.state["bar0_writes"] and "FLCN_1D0" in h.state["calls"])

    h.reset_state()
    h.d(FLCN + 0x650, 2)
    h.cpu.mem_write(FLCN + 0x3AF, b"\x01")
    h.call("_nv028764rm", GPU, FLCN)
    check("start_cpu_mode2_tailcall", h.state["calls"] == ["FLCN_2A0"] and not h.state["bar0_reads"])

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
    if failed:
        print(f"FAIL: {passed} passed, {failed} failed GP104 NVDEC helper checks", file=sys.stderr)
        return 1
    print(f"OK: {passed} GP104 NVDEC helper Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
