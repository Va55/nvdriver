#!/usr/bin/env python3
"""Verify GP104 OBJMSENC (0xc2b7) stock 580.178.04 functions in Unicorn.

Executes the original x86-64 instructions from `nv-kernel.o_binary` (with real
ELF relocations applied) for the GP104 `OBJMSENC` functions mirrored by
`src/nvidia/src/gpu/gp104_nvenc.rs`:

  - `_nv046358rm` (OBJMSENC+0x2a8): Falcon / DMA aperture bases for NVENC0/1.
  - `_nv046276rm` (OBJMSENC+0x1c8): engine descriptor and MC engine index setup.
  - `_nv046387rm` (OBJMSENC+0x208): OBJFUSE+0x100(0xd68) presence mask.
  - `_nv029047rm`: fuse offset -> BAR0 address (`0x21000 + (offset & 0xfff)`).
  - `_nv046422rm` (OBJMSENC+0x1f0): MC index check & RC error ID dispatch.
  - `_nv046424rm` (OBJMSENC+0x1f8): clock-gating table `(instance + 0x72) << 14`.
  - `_nv046407rm` (OBJMSENC+0x1e8) -> real `_nv028543rm`: `(IRQSTAT & IRQMASK) != 0`.
  - `_nv028663rm`: real `IRQSTAT & IRQMASK & IRQDEST` host-routed pending read.
  - `_nv046354rm`: class `0xc2b7` (`NVC2B7_VIDEO_ENCODER`) descriptor validation.
  - `_nv046443rm` (OBJMSENC+0x290): StateLoad presence check, load, clock gating.
  - `_nv046446rm` (OBJMSENC+0x298): StateUnload dispatch to `Falcon+0x90`.

All register I/O, diagnostics, and external RM services are fixture-supplied
in Unicorn memory. No host hardware or MMIO is touched.
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import struct
import sys
import warnings

from _binary_path import REFERENCE_580_SHA256, resolve_580_binary, verify_580_binary

with warnings.catch_warnings():
    warnings.simplefilter("ignore")
    from elftools.elf.elffile import ELFFile  # noqa: E402
    from unicorn import UC_ARCH_X86, UC_HOOK_BLOCK, UC_HOOK_CODE, UC_MODE_64, Uc  # noqa: E402
    from unicorn.x86_const import (  # noqa: E402
        UC_X86_REG_R8,
        UC_X86_REG_R9,
        UC_X86_REG_RAX,
        UC_X86_REG_RBP,
        UC_X86_REG_RCX,
        UC_X86_REG_RDI,
        UC_X86_REG_RDX,
        UC_X86_REG_RIP,
        UC_X86_REG_RSI,
        UC_X86_REG_RSP,
    )

TEXT, RODATA, DATAS, BSS = 0x10000000, 0x20000000, 0x28000000, 0x2C000000
DATA, STACK, STOP = 0x30000000, 0x40000000, 0x50000000
INDIRECT, EXTERNAL, SERVICE = STOP + 0x100, STOP + 0x200, STOP + 0x8000
GPU, MSENC, OWNER, FLCN, FUSE, OUT, PARAMS, MC_IDX, THREAD = (
    DATA + 0x10000 * i for i in range(9)
)
ARG_REGS = (
    UC_X86_REG_RDI,
    UC_X86_REG_RSI,
    UC_X86_REG_RDX,
    UC_X86_REG_RCX,
    UC_X86_REG_R8,
    UC_X86_REG_R9,
)

VERIFIED_SYMBOLS = (
    "_nv046358rm",
    "_nv046276rm",
    "_nv046387rm",
    "_nv029047rm",
    "_nv046422rm",
    "_nv046424rm",
    "_nv046407rm",
    "_nv028543rm",
    "_nv028663rm",
    "_nv046354rm",
    "_nv046443rm",
    "_nv046446rm",
)


class StockOracle:
    """Minimal Unicorn harness loading the real 580.178.04 `.text`/`.rodata`/`.data`."""

    def __init__(self, binary_path: Path, expected_sha256: str = REFERENCE_580_SHA256) -> None:
        self.sha256 = verify_580_binary(binary_path, expected_sha256)
        self.external: dict[str, int] = {}
        self.hooks: dict[int, tuple[str, object]] = {}
        self.service_next = SERVICE
        self.events: list[tuple] = []
        self.diagnostics = 0
        self.reg_reads: dict[int, int] = {}
        self.reg_trace: list[str] = []
        self.fuse_word = 0
        self.eng_present: set[int] = set()
        self.flcn_load_status = 0
        self.flcn_service_ret = 0
        self.flcn_unload_ret = 0

        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            symbols = list(elf.get_section_by_name(".symtab").iter_symbols())
            self.by_name = {sym.name: sym for sym in symbols}
            sections: dict[int, tuple[int, bytearray, str]] = {}
            for name, base in ((".text", TEXT), (".rodata", RODATA), (".data", DATAS)):
                sec = elf.get_section_by_name(name)
                sections[elf.get_section_index(name)] = (base, bytearray(sec.data()), name)
            bss_index = elf.get_section_index(".bss")
            bss_size = elf.get_section_by_name(".bss")["sh_size"]

            def addr_of(sym) -> int:
                shndx = sym["st_shndx"]
                if shndx in sections:
                    return sections[shndx][0] + sym["st_value"]
                if shndx == bss_index:
                    return BSS + sym["st_value"]
                if sym.name == "__x86_indirect_thunk_rax":
                    return INDIRECT
                return self.external.setdefault(sym.name, EXTERNAL + 8 * len(self.external))

            for base, buf, name in sections.values():
                rela = elf.get_section_by_name(".rela" + name)
                for entry in rela.iter_relocations():
                    val = addr_of(symbols[entry["r_info_sym"]]) + entry["r_addend"]
                    off, kind = entry["r_offset"], entry["r_info_type"]
                    if kind in (2, 4):
                        struct.pack_into("<I", buf, off, (val - (base + off)) & 0xFFFFFFFF)
                    elif kind in (10, 11):
                        struct.pack_into("<I", buf, off, val & 0xFFFFFFFF)
                    elif kind == 1:
                        struct.pack_into("<Q", buf, off, val & 0xFFFFFFFFFFFFFFFF)
                    else:
                        raise AssertionError(f"unsupported reloc type {kind} in {name}")

        self.uc = Uc(UC_ARCH_X86, UC_MODE_64)
        for base, buf, _name in sections.values():
            self.uc.mem_map(base, (len(buf) + 4095) & ~4095)
            self.uc.mem_write(base, bytes(buf))
        self.uc.mem_map(BSS, (bss_size + 4095) & ~4095)
        for base, size in ((DATA, 0x100000), (STACK, 0x100000), (STOP, 0x10000)):
            self.uc.mem_map(base, size)

        self.uc.hook_add(UC_HOOK_BLOCK, self._on_block)
        self.uc.hook_add(UC_HOOK_CODE, self._on_indirect, begin=INDIRECT, end=INDIRECT)
        self._install_hooks()

    def text(self, name: str) -> int:
        return TEXT + self.by_name[name]["st_value"]

    def w32(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def w64(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))

    def w8(self, addr: int, val: int) -> None:
        self.uc.mem_write(addr, bytes([val & 0xFF]))

    def r32(self, addr: int) -> int:
        return struct.unpack("<I", self.uc.mem_read(addr, 4))[0]

    def r64(self, addr: int) -> int:
        return struct.unpack("<Q", self.uc.mem_read(addr, 8))[0]

    def r8(self, addr: int) -> int:
        return self.uc.mem_read(addr, 1)[0]

    def reset_objects(self, instance: int = 0) -> None:
        self.uc.mem_write(DATA, b"\x00" * 0x100000)
        self.events.clear()
        self.reg_trace.clear()
        self.diagnostics = 0
        self.reg_reads.clear()
        self.fuse_word = 0
        self.eng_present.clear()
        self.flcn_load_status = 0
        self.flcn_service_ret = 0
        self.flcn_unload_ret = 0

        self.w64(MSENC + 0x1A0, OWNER)
        self.w64(OWNER + 0x18, FLCN)
        self.w32(MSENC + 0x304, instance)
        self.w32(FLCN + 0x5EC, 0xE97B6C00 | instance)
        self.w32(FLCN + 0x548, 0x1C8000 if instance == 0 else 0x1CC000)
        self.w8(FLCN + 0x581, 1)
        self.w64(GPU + 0x1E78, FUSE)
        self.w64(GPU + 0x128, self.svc_eng_present)
        self.w64(GPU + 0x5C8, self.svc_gpu_cg)
        self.w64(FUSE + 0x100, self.svc_fuse_read)
        self.w64(MSENC + 0x210, self.svc_msenc_210)
        self.w64(MSENC + 0x1F8, self.svc_msenc_cg)
        self.w64(FLCN + 0x90, self.svc_flcn_unload)

    def _register_hook(self, name: str, fn) -> None:
        self.hooks[self.text(name)] = (name, fn)

    def _register_service(self, name: str, fn) -> int:
        addr = self.service_next
        self.service_next += 16
        self.hooks[addr] = (name, fn)
        return addr

    def _install_hooks(self) -> None:
        def diag(a, lo):
            self.diagnostics += 1
            return 0

        def reg_read(a, lo):
            if (a[0], lo[1], lo[2]) != (GPU + 0x4120, 0, 0):
                raise AssertionError(f"unexpected reg_read args: {a}")
            off = lo[3]
            val = self.reg_reads[off]
            self.reg_trace.append(f"r:{off:x}:{val:x}")
            return val

        def flcn_cfg(a, lo):
            self.events.append(("flcn_cfg", a[0], a[1]))
            return 0

        def flcn_service(a, lo):
            self.events.append(("flcn_service", a[0], a[1], lo[2]))
            return self.flcn_service_ret

        def flcn_load(a, lo):
            self.events.append(("flcn_load", a[0], a[1], lo[2]))
            return self.flcn_load_status

        def gpu_cg_base(a, lo):
            self.events.append(("gpu_cg_base", a[0], lo[1]))
            return 0

        def thread_state(a, lo):
            return THREAD

        def is_mig(a, lo):
            return 0

        self._register_hook("_nv047869rm", diag)
        self._register_hook("_nv046745rm", diag)
        self._register_hook("_nv046747rm", diag)
        self._register_hook("_nv053907rm", reg_read)
        self._register_hook("_nv028412rm", flcn_cfg)
        self._register_hook("_nv028741rm", flcn_service)
        self._register_hook("_nv028572rm", flcn_load)
        self._register_hook("_nv030976rm", gpu_cg_base)
        self._register_hook("_nv054073rm", thread_state)
        self._register_hook("_nv041838rm", is_mig)

        self.svc_fuse_read = self._register_service(
            "OBJFUSE+0x100",
            lambda a, lo: (
                self.events.append(("fuse_read", lo[2], lo[4])),
                self.w32(a[3], self.fuse_word),
                0,
            )[2],
        )
        self.svc_msenc_210 = self._register_service(
            "OBJMSENC+0x210",
            lambda a, lo: (self.events.append(("msenc_210", a[0], a[1])), 0)[1],
        )
        self.svc_gpu_cg = self._register_service(
            "GPU+0x5c8",
            lambda a, lo: (self.events.append(("gpu_cg_slot", a[0], lo[1])), 0)[1],
        )
        self.svc_msenc_cg = self._register_service(
            "OBJMSENC+0x1f8",
            lambda a, lo: (self.events.append(("msenc_cg", a[0], a[1])), 0)[1],
        )
        self.svc_eng_present = self._register_service(
            "GPU+0x128",
            lambda a, lo: (
                self.events.append(("eng_present", lo[1])),
                1 if lo[1] in self.eng_present else 0,
            )[1],
        )
        self.svc_flcn_unload = self._register_service(
            "FLCN+0x90",
            lambda a, lo: (
                self.events.append(("flcn_unload", a[0], a[1], lo[2])),
                self.flcn_unload_ret,
            )[1],
        )

    def _on_block(self, emu: Uc, address: int, _size: int, _user) -> None:
        hook = self.hooks.get(address)
        if hook is not None:
            _name, fn = hook
            a = [emu.reg_read(r) for r in ARG_REGS]
            ret = fn(a, [v & 0xFFFFFFFF for v in a])
            rsp = emu.reg_read(UC_X86_REG_RSP)
            emu.reg_write(UC_X86_REG_RSP, rsp + 8)
            emu.reg_write(UC_X86_REG_RAX, ret & 0xFFFFFFFFFFFFFFFF)
            emu.reg_write(UC_X86_REG_RIP, self.r64(rsp))
        elif EXTERNAL <= address < SERVICE:
            missing = [n for n, v in self.external.items() if v == address]
            raise AssertionError(f"unhooked external call: {missing}")

    def _on_indirect(self, emu: Uc, _address: int, _size: int, _user) -> None:
        emu.reg_write(UC_X86_REG_RIP, emu.reg_read(UC_X86_REG_RAX))

    def call(self, name: str, *args: int) -> int:
        for idx, reg in enumerate(ARG_REGS):
            self.uc.reg_write(reg, args[idx] if idx < len(args) else 0)
        rsp = STACK + 0xFFFC8
        self.uc.reg_write(UC_X86_REG_RSP, rsp)
        self.uc.reg_write(UC_X86_REG_RBP, STACK + 0x80000)
        self.w64(rsp, STOP)
        self.uc.emu_start(self.text(name), STOP, count=200000)
        if self.uc.reg_read(UC_X86_REG_RIP) != STOP:
            raise AssertionError(f"{name} did not return to STOP sentinel")
        return self.uc.reg_read(UC_X86_REG_RAX) & 0xFFFFFFFF


def _require(cond: bool, message: str = "") -> None:
    if not cond:
        raise AssertionError(message or "oracle check failed")


def run_checks(oracle: StockOracle) -> dict[str, int]:
    checks: dict[str, int] = {}

    def bump(group: str) -> None:
        checks[group] = checks.get(group, 0) + 1

    # 1. _nv046358rm: Falcon & DMA aperture bases for NVENC0/1 + invalid engdesc paths.
    for inst, flcn_base, dma_base in ((0, 0x1C8000, 0x1C8800), (1, 0x1CC000, 0x1CC800)):
        oracle.reset_objects(inst)
        oracle.call("_nv046358rm", GPU, MSENC, OUT)
        _require(oracle.r8(OUT) == 1, "_nv046358rm valid byte")
        _require(oracle.r32(OUT + 4) == flcn_base, "_nv046358rm falcon base")
        _require(oracle.r32(OUT + 0xC) == dma_base, "_nv046358rm dma base")
        _require(oracle.diagnostics == 0, "_nv046358rm unexpected diagnostic")
        bump("_nv046358rm")
    for bad_desc in (0xE97B6C02, 0x0):
        oracle.reset_objects(0)
        oracle.w32(FLCN + 0x5EC, bad_desc)
        oracle.w32(OUT + 4, 0xDEADBEEF)
        oracle.call("_nv046358rm", GPU, MSENC, OUT)
        _require(oracle.diagnostics >= 1, "_nv046358rm missing diagnostic")
        _require(oracle.r32(OUT + 4) == 0xDEADBEEF, "_nv046358rm clobbered output")
        bump("_nv046358rm")

    # 2. _nv046276rm: engine descriptor, MC index, FB/mask fields, +0xfb propagation.
    for inst in (0, 1, 2, 3):
        for flag_fb in (0, 1):
            oracle.reset_objects(inst)
            # reset_objects already stores 0xE97B6C00|inst; clear it so the
            # engdesc check below proves the function writes the descriptor.
            oracle.w32(FLCN + 0x5EC, 0xDEADBEEF)
            oracle.w8(MSENC + 0xFB, flag_fb)
            _require(oracle.call("_nv046276rm", GPU, MSENC) == 0, "_nv046276rm return")
            _require(oracle.r64(FLCN + 0x564) == 0xFFF20000FFF2, "_nv046276rm +0x564")
            _require(oracle.r64(FLCN + 0x56C) == 0x4000000001000, "_nv046276rm +0x56c")
            _require(oracle.r32(FLCN + 0x5EC) == (0xE97B6C00 | inst), "_nv046276rm engdesc")
            expected_mc = inst + 0x26 if inst <= 2 else inst + 0xB4
            _require(oracle.r32(FLCN + 0x57C) == expected_mc, "_nv046276rm mc_idx")
            _require(oracle.r8(FLCN + 0x3A2) == flag_fb, "_nv046276rm +0x3a2")
            _require(
                oracle.events == [("msenc_210", GPU, MSENC), ("flcn_cfg", GPU, FLCN)],
                "_nv046276rm events",
            )
            bump("_nv046276rm")

    # 3. _nv046387rm + _nv029047rm: fuse offset and presence bitmask decoding.
    for offset in (0xD68, 0x1D68, 0x0, 0xFFF):
        oracle.reset_objects(0)
        _require(
            oracle.call("_nv029047rm", GPU, FUSE, offset) == (0x21000 + (offset & 0xFFF)),
            "_nv029047rm offset",
        )
        bump("_nv029047rm")
    for fuse in (0x0, 0x1, 0x2, 0x3, 0xFFFFFFFC, 0xFFFFFFFF):
        oracle.reset_objects(0)
        oracle.fuse_word = fuse
        got = oracle.call("_nv046387rm", GPU)
        want = (0x100 if (fuse & 1) == 0 else 0) | (0x800 if (fuse & 2) == 0 else 0)
        _require(got == want, f"_nv046387rm fuse={fuse:#x} got={got:#x} want={want:#x}")
        _require(oracle.events == [("fuse_read", 0xD68, 0)], "_nv046387rm events")
        bump("_nv046387rm")

    # 4. _nv046422rm: MC index validation and RC error ID mapping to _nv028741rm.
    for inst, want_rc in ((0, 0x2F), (1, 0x41), (2, 0x49), (3, 0x8E)):
        oracle.reset_objects(inst)
        oracle.flcn_service_ret = 0x56
        oracle.uc.mem_write(MC_IDX, struct.pack("<H", inst + 0x26))
        _require(oracle.call("_nv046422rm", GPU, MSENC, MC_IDX) == 0x56, "_nv046422rm return")
        _require(oracle.events == [("flcn_service", GPU, FLCN, want_rc)], "_nv046422rm events")
        _require(oracle.diagnostics == 0, "_nv046422rm unexpected diagnostic")
        bump("_nv046422rm")
    for inst, bad_mc in ((0, 0x27), (1, 0x26), (2, 0x25)):
        oracle.reset_objects(inst)
        oracle.uc.mem_write(MC_IDX, struct.pack("<H", bad_mc))
        _require(oracle.call("_nv046422rm", GPU, MSENC, MC_IDX) == 0, "_nv046422rm mismatch")
        _require(oracle.events == [], "_nv046422rm mismatch events")
        _require(oracle.diagnostics >= 1, "_nv046422rm mismatch diagnostic")
        bump("_nv046422rm")
    oracle.reset_objects(0)
    _require(oracle.call("_nv046422rm", GPU, MSENC, 0) == 0, "_nv046422rm null")
    _require(oracle.events == [] and oracle.diagnostics >= 1, "_nv046422rm null diagnostic")
    bump("_nv046422rm")

    # 5. _nv046424rm: clock-gating table IDs `(instance + 0x72) << 14`.
    for inst, table in ((0, 0x1C8000), (1, 0x1CC000), (2, 0x1D0000)):
        oracle.reset_objects(inst)
        _require(oracle.call("_nv046424rm", GPU, MSENC) == 0, "_nv046424rm return")
        _require(
            oracle.events == [("gpu_cg_base", GPU, table), ("gpu_cg_slot", GPU, table)],
            "_nv046424rm events",
        )
        bump("_nv046424rm")

    # 6. _nv046407rm -> real _nv028543rm: IRQSTAT & IRQMASK pending check.
    for inst, base in ((0, 0x1C8000), (1, 0x1CC000)):
        for stat, mask, want in (
            (0x0, 0x0, 0),
            (0x10, 0x0F, 0),
            (0x10, 0x10, 1),
            (0x50, 0x40, 1),
            (0xFFFFFFFF, 0xFFFFFFFF, 1),
        ):
            oracle.reset_objects(inst)
            oracle.reg_reads = {base + 0x08: stat, base + 0x18: mask}
            _require(
                (oracle.call("_nv046407rm", GPU, MSENC) & 0xFF) == want,
                "_nv046407rm->_nv028543rm pending",
            )
            _require(
                oracle.reg_trace == [
                    f"r:{base + 0x08:x}:{stat:x}",
                    f"r:{base + 0x18:x}:{mask:x}",
                ],
                "_nv046407rm->_nv028543rm reg_trace",
            )
            bump("_nv046407rm->_nv028543rm")

    # 7. Real _nv028663rm: IRQSTAT & IRQMASK & IRQDEST host-routed pending mask.
    for inst, base in ((0, 0x1C8000), (1, 0x1CC000)):
        for stat, mask, dest in (
            (0x0, 0xFF, 0xFF),
            (0x55, 0x0F, 0xFF),
            (0x55, 0x55, 0x10),
            (0x55, 0x55, 0x0),
            (0xFFFFFFFF, 0xFFFFFFFF, 0xFFFFFFFF),
        ):
            oracle.reset_objects(inst)
            oracle.reg_reads = {base + 0x08: stat, base + 0x18: mask, base + 0x1C: dest}
            _require(oracle.call("_nv028663rm", GPU, FLCN) == (stat & mask & dest), "_nv028663rm")
            _require(
                oracle.reg_trace == [
                    f"r:{base + 0x08:x}:{stat:x}",
                    f"r:{base + 0x18:x}:{mask:x}",
                    f"r:{base + 0x1C:x}:{dest:x}",
                ],
                "_nv028663rm reg_trace",
            )
            bump("_nv028663rm")

    # 8. _nv046354rm: class 0xc2b7 (and sibling MSENC classes) alloc descriptor.
    for cls, inst, want in (
        (0xC2B7, 0, 0xE97B6C00),
        (0xC2B7, 1, 0xE97B6C01),
        (0xC0B7, 99, 0xE97B6C00),
        (0xB4B7, 0, 0xE97B6C00),
        (0xC1B7, 0, 0xE97B6C00),
        (0xC3B7, 2, 0xE97B6C02),
        (0xC4B7, 0, 0xE97B6C00),
        (0xC7B7, 1, 0xE97B6C01),
        (0xC9B7, 0, 0xE97B6C00),
        (0xCEB7, 0, 0xE97B6C00),
        (0xCFB7, 1, 0xE97B6C01),
        (0xD0B7, 0, 0xE97B6C00),
        (0xD1B7, 0, 0xE97B6C00),
    ):
        oracle.reset_objects(0)
        oracle.w32(PARAMS, 0x0C)
        oracle.w32(PARAMS + 8, inst)
        _require(
            oracle.call("_nv046354rm", GPU, cls, PARAMS) == want,
            f"_nv046354rm cls={cls:#x} inst={inst}",
        )
        _require(oracle.diagnostics == 0, "_nv046354rm unexpected diagnostic")
        bump("_nv046354rm")
    for cls, size in ((0xC2B7, 0), (0xC2B7, 8), (0xC2B7, 16), (0xC2B8, 12), (0xC5B7, 12)):
        oracle.reset_objects(0)
        oracle.w32(PARAMS, size)
        oracle.w32(PARAMS + 8, 0)
        _require(
            oracle.call("_nv046354rm", GPU, cls, PARAMS) == 0xB33B1500,
            f"_nv046354rm invalid cls={cls:#x} size={size}",
        )
        _require(oracle.diagnostics >= 1, "_nv046354rm missing error diagnostic")
        bump("_nv046354rm")

    # 9. _nv046443rm: StateLoad presence check, Falcon load, and clock gating.
    oracle.reset_objects(0)
    oracle.eng_present = {0xE97B6C00}
    _require(oracle.call("_nv046443rm", GPU, MSENC, 0x11) == 0, "_nv046443rm inst0")
    _require(
        oracle.events == [
            ("eng_present", 0xE97B6C00),
            ("flcn_load", GPU, FLCN, 0x11),
            ("msenc_cg", GPU, MSENC),
        ],
        "_nv046443rm inst0 events",
    )
    bump("_nv046443rm")

    oracle.reset_objects(1)
    oracle.eng_present = {0xE97B6C01}
    _require(oracle.call("_nv046443rm", GPU, MSENC, 0) == 0, "_nv046443rm inst1")
    _require(
        oracle.events == [
            ("eng_present", 0xE97B6C00),
            ("eng_present", 0xE97B6C01),
            ("flcn_load", GPU, FLCN, 0),
            ("msenc_cg", GPU, MSENC),
        ],
        "_nv046443rm inst1 events",
    )
    bump("_nv046443rm")

    oracle.reset_objects(0)
    _require(oracle.call("_nv046443rm", GPU, MSENC, 0) == 0x1E, "_nv046443rm absent")
    _require(
        oracle.events == [("eng_present", 0xE97B6C00 | i) for i in range(4)],
        "_nv046443rm absent events",
    )
    bump("_nv046443rm")

    oracle.reset_objects(0)
    oracle.eng_present = {0xE97B6C00}
    oracle.flcn_load_status = 0x65
    _require(oracle.call("_nv046443rm", GPU, MSENC, 0) == 0x65, "_nv046443rm load err")
    _require(
        oracle.events == [("eng_present", 0xE97B6C00), ("flcn_load", GPU, FLCN, 0)],
        "_nv046443rm load err events",
    )
    bump("_nv046443rm")

    # 10. _nv046446rm: StateUnload forwards to Falcon+0x90 and always returns 0.
    for unload_ret in (0, 0x65):
        oracle.reset_objects(0)
        oracle.flcn_unload_ret = unload_ret
        _require(oracle.call("_nv046446rm", GPU, MSENC, 0x20) == 0, "_nv046446rm return")
        _require(oracle.events == [("flcn_unload", GPU, FLCN, 0x20)], "_nv046446rm events")
        bump("_nv046446rm")

    return checks


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--binary",
        type=Path,
        default=None,
        help="Path to stock 580.178.04 nv-kernel.o_binary (defaults to _binary_path resolver).",
    )
    parser.add_argument("--json", action="store_true", help="Emit summary as JSON.")
    args = parser.parse_args(argv)

    binary = args.binary if args.binary is not None else resolve_580_binary()
    oracle = StockOracle(binary)
    checks = run_checks(oracle)
    total = sum(checks.values())
    if args.json:
        print(
            json.dumps(
                {
                    "sha256": oracle.sha256,
                    "symbols": list(VERIFIED_SYMBOLS),
                    "total_checks": total,
                    "checks": checks,
                },
                indent=2,
            )
        )
    else:
        print(
            f"OK: {total} GP104 OBJMSENC binary oracle checks passed across "
            f"{len(VERIFIED_SYMBOLS)} symbols"
        )
        for sym, count in checks.items():
            print(f"  {sym}: {count}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
