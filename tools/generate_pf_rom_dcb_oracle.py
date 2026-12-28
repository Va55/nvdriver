#!/usr/bin/env python3
"""Original DCB header parser and gate in isolated RAM."""

from __future__ import annotations

import argparse
from pathlib import Path
import struct
import sys

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from _pf_rom_bit_dcb_elf import (
    DIGEST,
    ROOT,
    discover_rm_object,
    link_rom_functions,
    parse_elf64_rm_object,
    require,
    require_unicorn,
    write_or_check_json,
    write_or_check_text,
)

TEXT = 0x10000000
DATA = 0x30000000
STACK = 0x40000000
RODATA = 0x50000000
STOP = 0x60000000
NAMES = [
    "_nv000066rm",
    "_nv000071rm",
    "_nv000056rm",
    "_nv000063rm",
    "_nv000068rm",
    "_nv000069rm",
    "_nv000070rm",
]


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument(
        "--check",
        action="store_true",
        help="Verify Rust vectors and JSON report without modifying files.",
    )
    p.add_argument(
        "--rm-object",
        default=None,
        help="Path to 580.178.04 nv-kernel.o_binary (overrides auto-discovery).",
    )
    return p


def main(argv: list[str] | None = None) -> int:
    options = build_parser().parse_args(argv)
    unicorn, x86 = require_unicorn()

    rm_object = discover_rm_object(options.rm_object)
    parsed = parse_elf64_rm_object(rm_object)
    syms = parsed["defined"]
    text, rodata = link_rom_functions(
        parsed, NAMES, text_base=TEXT, rodata_base=RODATA, thunk_rax_addr=STOP + 0x100
    )

    uc = unicorn.Uc(unicorn.UC_ARCH_X86, unicorn.UC_MODE_64)
    uc.mem_map(TEXT, (len(text) + 4095) & ~4095)
    uc.mem_write(TEXT, bytes(text))
    uc.mem_map(RODATA, (len(rodata) + 4095) & ~4095)
    uc.mem_write(RODATA, rodata)
    uc.mem_map(DATA, 0x400000)
    uc.mem_map(STACK, 0x10000)
    uc.mem_map(STOP, 4096)

    def address(n: str) -> int:
        return TEXT + syms[n]["st_value"]

    def w32(a: int, v: int) -> None:
        uc.mem_write(a, struct.pack("<I", v))

    def w64(a: int, v: int) -> None:
        uc.mem_write(a, struct.pack("<Q", v))

    def ret(value: int) -> None:
        rsp = uc.reg_read(x86.UC_X86_REG_RSP)
        rip = struct.unpack("<Q", uc.mem_read(rsp, 8))[0]
        uc.reg_write(x86.UC_X86_REG_RAX, value)
        uc.reg_write(x86.UC_X86_REG_RSP, rsp + 8)
        uc.reg_write(x86.UC_X86_REG_RIP, rip)

    addr_gpu_ret = (address("_nv049086rm"), address("_nv005245rm"))
    addr_memset = address("_nv052705rm")
    addr_logs = (
        address("_nv047869rm"),
        address("_nv047868rm"),
        address("_nv046745rm"),
        address("_nv046747rm"),
    )

    def hook(emu, pc, _size, _user):
        if pc in addr_gpu_ret:
            ret(DATA)
        elif pc == addr_memset:
            dst = emu.reg_read(x86.UC_X86_REG_RDI)
            value = emu.reg_read(x86.UC_X86_REG_RSI) & 255
            count = emu.reg_read(x86.UC_X86_REG_RDX)
            emu.mem_write(dst, bytes([value]) * count)
            ret(dst)
        elif pc in addr_logs:
            ret(0)

    uc.hook_add(unicorn.UC_HOOK_CODE, hook)
    specs = []
    for version in (0x39, 0x40, 0x41, 0x42, 0x43, 0x44):
        for length in (0, 22, 23, 24, 25, 26, 27, 34, 35, 36, 52, 53, 60):
            for magic in (0x4EDCBDCB, 0x12345678):
                specs.append([256, 32, version, length, 0xC0, magic])
    for version in (0x40, 0x42, 0x43):
        for declared in (33, 54, 55, 56, 57, 58, 59, 66, 67, 84, 85, 256):
            specs.append([declared, 32, version, 60, 0xC0, 0x4EDCBDCB])
    for flags in (0, 0x40, 0x80, 0xC0, 0xFF):
        for version in (0x40, 0x43):
            specs.append([256, 32, version, 60, flags, 0x4EDCBDCB])

    arg_regs = [x86.UC_X86_REG_RDI, x86.UC_X86_REG_RSI, x86.UC_X86_REG_RDX]

    def call(name: str, args: list[int]) -> int:
        for reg, val in zip(arg_regs, args, strict=False):
            uc.reg_write(reg, val)
        uc.reg_write(x86.UC_X86_REG_RSP, STACK + 0xFFE8)
        uc.reg_write(x86.UC_X86_REG_RBP, STACK + 0x8000)
        w64(STACK + 0xFFE8, STOP)
        uc.emu_start(address(name), STOP, count=100000)
        require(uc.reg_read(x86.UC_X86_REG_RIP) == STOP, f"{name} did not reach STOP")
        return uc.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF

    rows = []
    for spec in specs:
        declared, offset, version, length, flags, magic = spec
        data = bytearray((i * 7 + 3) & 255 for i in range(256))
        data[offset : offset + 4] = bytes([version, length, 5, 8])
        struct.pack_into("<I", data, offset + (8 if version == 0x43 else 6), magic)
        data[offset + (36 if version == 0x43 else 22)] = flags
        uc.mem_write(DATA, bytes(0x50000))
        uc.mem_write(DATA + 0x100000, bytes(data))
        vbios = DATA + 0x30000
        dcb = DATA + 0x40000
        w64(DATA + 0x20C8, vbios)
        w64(DATA + 0x20D0, dcb)
        w64(vbios + 0x2E8, DATA + 0x100000)
        w32(vbios + 0x2F0, declared)
        w32(vbios + 0x510, 0xAABBCCDD)
        w32(dcb + 0x17C, 0x11223344)
        uc.mem_write(DATA + 0x20000, bytes([0xA5]) * 60)
        status = call("_nv000066rm", [DATA, DATA + 0x20000, offset])
        output = list(uc.mem_read(DATA + 0x20000, 60))
        gate = call("_nv000071rm", [DATA, offset])
        primary = struct.unpack("<I", uc.mem_read(vbios + 0x510, 4))[0]
        field = struct.unpack("<I", uc.mem_read(dcb + 0x17C, 4))[0]
        require(bytes(uc.mem_read(DATA + 0x100000, 256)) == bytes(data), f"image mutated for {spec}")
        rows.append(
            {
                "spec": spec,
                "status": status,
                "output": output,
                "gate": gate,
                "primary": primary,
                "dcb": field,
            }
        )

    lines = [
        "// Original DCB header parser and gate, complete original CPU formatted reader.",
        "const DCB_CASES: &[Case] = &[",
    ]
    for c in rows:
        lines.append(
            f"Case {{ spec: {c['spec']}, status: {c['status']}, output: {c['output']}, "
            f"gate: {c['gate']}, primary: {c['primary']}, dcb: {c['dcb']} }},"
        )
    lines.append("];")
    write_or_check_text(
        ROOT / "src/nvidia/src/gpu/rom_dcb_vectors.rs",
        "\n".join(lines) + "\n",
        options.check,
        "PF ROM DCB Rust vectors",
    )
    report = {
        "artifact_sha256": DIGEST,
        "functions": NAMES,
        "cases": len(rows),
        "interceptions": ["pure memset", "logs"],
        "rows": rows,
        "limits": [
            "No native/hardware calls",
            "Actual primary VBIOS and DCB metadata objects present",
            "Unchecked initial version byte always physically backed; Rust unbacked input rejected separately",
        ],
    }
    write_or_check_json(
        ROOT / "reports/gpu-pf-rom-dcb-oracle.json",
        report,
        options.check,
        "PF ROM DCB JSON report",
    )
    print(len(rows), "original DCB header/gate cases")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
