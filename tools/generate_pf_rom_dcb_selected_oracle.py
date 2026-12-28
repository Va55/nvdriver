#!/usr/bin/env python3
"""Original complete selected-DCB replacement gate and transitive CPU parsers in isolated RAM."""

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
    "_nv000893rm",
    "_nv059839rm",
    "_nv000892rm",
    "_nv000890rm",
    "_nv000891rm",
    "_nv000071rm",
    "_nv000066rm",
    "_nv000056rm",
    "_nv000063rm",
    "_nv060166rm",
    "_nv060179rm",
    "_nv000068rm",
    "_nv000069rm",
    "_nv000070rm",
    "_nv000307rm",
    "_nv054392rm",
    "_nv021800rm",
    "_nv021799rm",
    "_nv000062rm",
    "_nv005958rm",
    "_nv005815rm",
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

    st = {"trace": [], "legacy_status": 0, "bit_status": 0, "selected_offset": 0}
    addr_100 = address("_nv021800rm")
    addr_108 = address("_nv021799rm")
    addr_gpu_ret = (address("_nv049086rm"), address("_nv005245rm"))
    addr_memset = address("_nv052705rm")
    addr_logs = (
        address("_nv047869rm"),
        address("_nv047868rm"),
        address("_nv046745rm"),
        address("_nv046747rm"),
        address("_nv046744rm"),
    )

    def hook(emu, pc, _size, _user):
        if pc == STOP + 0x100:
            emu.reg_write(x86.UC_X86_REG_RIP, emu.reg_read(x86.UC_X86_REG_RAX))
        elif pc in (addr_100, addr_108):
            st["trace"].append(100 if pc == addr_100 else 108)
        elif pc in (STOP + 0x200, STOP + 0x300):
            code = 100 if pc == STOP + 0x200 else 108
            st["trace"].append(code)
            status = st["legacy_status"] if code == 100 else st["bit_status"]
            if status == 0:
                w32(emu.reg_read(x86.UC_X86_REG_RDX), st["selected_offset"])
            ret(status)
        elif pc in addr_gpu_ret:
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
    base = [0, 0, 0, 512, 0x40, 23, 0x4EDCBDCB, 0x12340001, 0x12340002, 1, 1, 1, 0, 0, 1024]
    specs = []
    for index, values in (
        (3, [0, 512, 1008, 1536, 65535]),
        (4, [0, 0x39, 0x40, 0x41, 0x42, 0x43, 0x44, 0x80]),
        (5, [22, 23, 25, 27, 35, 52, 53, 60]),
        (6, [0x12345678]),
        (7, [0x98760001]),
        (8, [0x1234ABCD, 0x99990002]),
        (9, [0, 2, 3]),
        (10, [0]),
        (11, [0]),
        (12, [1]),
        (13, [0, 32, 128, 99]),
        (14, [512, 1024]),
    ):
        for value in values:
            c = base.copy()
            c[index] = value
            specs.append(c)
    c = base.copy()
    c[11] = 0
    c[12] = 1
    specs.append(c)

    arg_regs = [x86.UC_X86_REG_RDI, x86.UC_X86_REG_RSI, x86.UC_X86_REG_RDX]

    def call(name: str, args: list[int]) -> None:
        for reg, value in zip(arg_regs, args, strict=False):
            uc.reg_write(reg, value)
        uc.reg_write(x86.UC_X86_REG_RSP, STACK + 0xFFE8)
        uc.reg_write(x86.UC_X86_REG_RBP, STACK + 0x8000)
        w64(STACK + 0xFFE8, STOP)
        uc.emu_start(address(name), STOP, count=20000)
        require(uc.reg_read(x86.UC_X86_REG_RIP) == STOP, f"{name} did not reach STOP")

    rows = []
    for spec in specs:
        (
            dcb12d,
            legacy_status,
            bit_status,
            selected_offset,
            version,
            length,
            magic,
            bversion,
            iversion,
            btoken,
            bitpresent,
            good,
            platform,
            existing,
            declared,
        ) = spec
        st["legacy_status"] = legacy_status
        st["bit_status"] = bit_status
        st["selected_offset"] = selected_offset
        data = bytearray(2048)
        struct.pack_into("<H", data, 0, 0xAA55)
        struct.pack_into("<H", data, 0x18, 0x40)
        struct.pack_into("<II", data, 0x40, 0x52494350, 0x1DB510DE)
        data[0x4F] = 3
        data[0x50] = 2
        data[0x55] = 0x80
        if bitpresent:
            data[0x80:0x86] = bytes([0xFF, 0xB8, 0x42, 0x49, 0x54, 0])
            data[0x88:0x8B] = bytes([12, 8, 2])
            data[0x8B] = (-sum(data[0x80:0x8B])) & 255
            struct.pack_into("<BBHI", data, 0x8C, 0x42, btoken, 22, 0x100)
            struct.pack_into("<BBHI", data, 0x94, 0x69, 1, 11, 0x180)
            struct.pack_into("<I", data, 0x100, bversion)
            struct.pack_into("<I", data, 0x180, iversion)
        if 0 < selected_offset and selected_offset + 12 <= len(data):
            data[selected_offset : selected_offset + 4] = bytes([version, length, 5, 8])
            struct.pack_into("<I", data, selected_offset + (8 if version == 0x43 else 6), magic)
        struct.pack_into("<H", data, 0x36, selected_offset)
        data[1023] = (-sum(data[:1023]) + (0 if good else 1)) & 255

        uc.mem_write(DATA, bytes(0x60000))
        uc.mem_write(DATA + 0x100000, bytes(data))
        uc.mem_write(DATA + 0x180000, bytes([0xA5]) * 32)
        vbios = DATA + 0x20000
        dcb = DATA + 0x30000
        method = DATA + 0x40000
        w64(DATA + 0x20C8, vbios)
        w64(DATA + 0x20D0, dcb)
        w32(DATA + 0xCEC, 0x1DB510DE)
        uc.mem_write(DATA + 0x92B, bytes([platform]))
        w64(vbios + 0x2E8, DATA + 0x180000)
        w32(vbios + 0x2F0, 0x1234)
        w32(vbios + 0x2F8, existing)
        w32(vbios + 0x510, 0xAABBCCDD)
        w32(dcb + 0x17C, 0x11223344)
        uc.mem_write(dcb + 0x12D, bytes([dcb12d]))
        w64(dcb + 0xF8, dcb)
        uc.mem_write(method + 0x10, struct.pack("<H", 35))
        uc.mem_write(method + 0x110, struct.pack("<H", 2))
        call("_nv005958rm", [dcb, method])
        call("_nv005815rm", [dcb, method + 0x100, method])
        require(uc.mem_read(dcb + 0x12D, 1) == b"\x00", "unexpected dcb+0x12d after binder")
        st["trace"].clear()

        uc.reg_write(x86.UC_X86_REG_RDI, DATA)
        uc.reg_write(x86.UC_X86_REG_RSI, vbios)
        uc.reg_write(x86.UC_X86_REG_RDX, DATA + 0x100000)
        uc.reg_write(x86.UC_X86_REG_RCX, declared)
        uc.reg_write(x86.UC_X86_REG_RSP, STACK + 0xFFE8)
        uc.reg_write(x86.UC_X86_REG_RBP, STACK + 0x8000)
        w64(STACK + 0xFFE8, STOP)
        uc.emu_start(address("_nv000893rm"), STOP, count=1000000)
        require(uc.reg_read(x86.UC_X86_REG_RIP) == STOP, f"_nv000893rm did not reach STOP for {spec}")
        status = uc.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF
        outbit = struct.unpack("<I", uc.mem_read(vbios + 0x2F8, 4))[0]
        primary = struct.unpack("<I", uc.mem_read(vbios + 0x510, 4))[0]
        field = struct.unpack("<I", uc.mem_read(dcb + 0x17C, 4))[0]
        require(
            struct.unpack("<Q", uc.mem_read(vbios + 0x2E8, 8))[0] == DATA + 0x180000
            and struct.unpack("<I", uc.mem_read(vbios + 0x2F0, 4))[0] == 0x1234,
            f"VBIOS pointer/length not restored for {spec}",
        )
        require(
            bytes(uc.mem_read(DATA + 0x100000, 2048)) == bytes(data)
            and bytes(uc.mem_read(DATA + 0x180000, 32)) == bytes([0xA5]) * 32,
            f"candidate or old image mutated for {spec}",
        )
        rows.append(
            {
                "spec": spec,
                "status": status,
                "bit": outbit,
                "primary": primary,
                "dcb": field,
                "trace": list(st["trace"]),
            }
        )

    lines = [
        "// Original complete replacement gate and transitive CPU parsers.",
        "const SELECTED_CASES: &[SelectedCase] = &[",
    ]
    for c in rows:
        padded_trace = c["trace"] + [0] * (2 - len(c["trace"]))
        lines.append(
            f"SelectedCase {{ spec: {c['spec']}, status: {c['status']}, bit: {c['bit']}, "
            f"primary: {c['primary']}, dcb: {c['dcb']}, count: {len(c['trace'])}, trace: {padded_trace} }},"
        )
    lines.append("];")
    write_or_check_text(
        ROOT / "src/nvidia/src/gpu/rom_dcb_selected_vectors.rs",
        "\n".join(lines) + "\n",
        options.check,
        "PF ROM DCB selected Rust vectors",
    )
    report = {
        "artifact_sha256": DIGEST,
        "functions": NAMES,
        "cases": len(rows),
        "interceptions": [
            "Real original constructor HALbinder and policy, real selected100/108 bodies; callordering observed without substituting offsets/statuses",
            "already-owned NVOC ancestor/typecast",
            "pure memset",
            "logs",
        ],
        "rows": rows,
        "limits": [
            "No native/hardware calls",
            "Actual GV100 PF DCB factory selected; other chip/runtime implementations remain outside this subset",
            "Old image pointer/length and bytes restored/unchanged in every case, candidate bytes unchanged; metadata sideeffects retained",
        ],
    }
    write_or_check_json(
        ROOT / "reports/gpu-pf-rom-dcb-selected-oracle.json",
        report,
        options.check,
        "PF ROM DCB selected JSON report",
    )
    print(len(rows), "original selected-DCB replacement cases")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
