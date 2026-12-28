#!/usr/bin/env python3
"""Actual original ACPI source assembly in isolated RAM."""

from __future__ import annotations

import argparse
from collections import deque
from pathlib import Path
import struct
import sys

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from _pf_rom_source_acpi_elf import (
    DIGEST,
    ROOT,
    build_sample_rom_image,
    discover_rm_object,
    fnv64,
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
BSS = 0x70000000
DATA_SEC = 0x71000000
NAMES = [
    "_nv059933rm",
    "_nv059989rm",
    "_nv016399rm",
    "_nv059879rm",
    "_nv060086rm",
    "_nv060057rm",
    "_nv060161rm",
    "_nv060156rm",
    "_nv060157rm",
    "_nv060158rm",
    "_nv060159rm",
    "_nv060160rm",
    "_nv060162rm",
    "_nv060164rm",
    "_nv060165rm",
    "_nv060166rm",
    "_nv060167rm",
    "_nv060207rm",
    "_nv060208rm",
    "_nv060209rm",
    "_nv060179rm",
    "_nv000068rm",
    "_nv000069rm",
    "_nv000070rm",
    "_nv000893rm",
    "_nv059839rm",
    "_nv000892rm",
    "_nv000890rm",
    "_nv000891rm",
    "_nv000071rm",
    "_nv000066rm",
    "_nv000056rm",
    "_nv000063rm",
    "_nv000307rm",
    "_nv054392rm",
    "_nv021800rm",
    "_nv021799rm",
    "_nv000062rm",
    "_nv005958rm",
    "_nv005815rm",
    "_nv060125rm",
    "_nv060195rm",
    "_nv059939rm",
    "_nv054394rm",
    "_nv059881rm",
    "_nv059882rm",
    "_nv059883rm",
    "_nv059884rm",
    "_nv059886rm",
    "_nv043742rm",
    "_nv059975rm",
    "_nv059908rm",
    "_nv060087rm",
    "_nv060180rm",
    "_nv060173rm",
    "_nv006035rm",
    "_nv052404rm",
    "_nv006018rm",
    "_nv049791rm",
    "_nv049790rm",
    "_nv006045rm",
    "_nv057325rm",
    "_nv005901rm",
    "_nv039154rm",
    "_nv060447rm",
    "_nv049612rm",
    "_nv049610rm",
    "_nv030477rm",
    "_nv000306rm",
    "_nv049576rm",
    "_nv059509rm",
    "_nv059505rm",
    "_nv059470rm",
    "_nv059468rm",
    "_nv059494rm",
    "_nv012297rm",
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
    args = build_parser().parse_args(argv)
    unicorn, x86 = require_unicorn()

    rm_object = discover_rm_object(args.rm_object)
    parsed = parse_elf64_rm_object(rm_object)
    syms = parsed["defined"]
    text, rodata = link_rom_functions(
        parsed,
        NAMES,
        text_base=TEXT,
        rodata_base=RODATA,
        bss_base=BSS,
        data_base=DATA_SEC,
        thunk_rax_addr=STOP + 0x100,
        acpi_method_addr=STOP + 0x200,
    )

    uc = unicorn.Uc(unicorn.UC_ARCH_X86, unicorn.UC_MODE_64)
    uc.mem_map(TEXT, (len(text) + 4095) & ~4095)
    uc.mem_write(TEXT, bytes(text))
    uc.mem_map(RODATA, (len(rodata) + 4095) & ~4095)
    uc.mem_write(RODATA, rodata)
    uc.mem_map(DATA, 0x1000000)
    uc.mem_map(STACK, 0x10000)
    uc.mem_map(STOP, 4096)
    uc.mem_map(BSS, 0x10000)
    uc.mem_map(DATA_SEC, 0x1000000)
    uc.mem_write(DATA_SEC, parsed["section_bytes"](".data"))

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

    rom = DATA + 0xC00000
    vbios = DATA + 0x20000
    chip = DATA + 0x40000
    logs = {
        address(n)
        for n in (
            "_nv047869rm",
            "_nv047868rm",
            "_nv047867rm",
            "_nv046745rm",
            "_nv046747rm",
            "_nv046744rm",
        )
    }
    addr_lock = address("_nv052743rm")
    addr_unlock = address("_nv052747rm")
    addr_alloc = address("_nv052687rm")
    addr_free = address("_nv052701rm")
    addr_memcpy = address("_nv052695rm")
    addr_memset = address("_nv052705rm")
    addr_gpu_ret = (address("_nv049086rm"), address("_nv005245rm"))
    addr_rd32 = address("_nv053907rm")

    recent: deque[int] = deque(maxlen=20)
    st = {
        "allocations": [],
        "freed": [],
        "next_allocation": DATA + 0x100000,
        "locked": False,
        "acpi_calls": [],
        "fault": 0,
        "rom_data": bytearray(),
        "rom_trace": [],
    }

    def hook(emu, pc, _size, _user):
        recent.append(pc)
        if pc == STOP + 0x200:
            source_args = emu.reg_read(x86.UC_X86_REG_RSI)
            offset, length = struct.unpack("<II", emu.mem_read(source_args, 8))
            require(length <= 4096, f"unexpected ACPI chunk length {length}")
            st["acpi_calls"].append([offset, length])
            status = 0xFFFF if st["fault"] and len(st["acpi_calls"]) == st["fault"] else 0
            if not status:
                emu.mem_write(
                    emu.reg_read(x86.UC_X86_REG_RDX), bytes(st["rom_data"][offset : offset + length])
                )
            ret(status)
        elif pc == STOP + 0x100:
            emu.reg_write(x86.UC_X86_REG_RIP, emu.reg_read(x86.UC_X86_REG_RAX))
        elif pc == addr_rd32:
            offset = emu.reg_read(x86.UC_X86_REG_RCX)
            require(0x300000 <= offset < 0x380000, f"unexpected PROM read {offset:#x}")
            st["rom_trace"].append(offset)
            ret(int.from_bytes(emu.mem_read(rom + offset - 0x300000, 4), "little"))
        elif pc == addr_lock:
            require(not st["locked"], "recursive lock")
            st["locked"] = True
            ret(0)
        elif pc == addr_unlock:
            require(st["locked"], "unlock without lock")
            st["locked"] = False
            ret(0)
        elif pc == addr_alloc:
            size = emu.reg_read(x86.UC_X86_REG_RDI)
            require(0 < size <= 0x90000, f"unexpected alloc size {size:#x}")
            value = st["next_allocation"]
            st["next_allocation"] += ((size + 0xFFF) & ~0xFFF) + 0x1000
            st["allocations"].append([value, size])
            emu.mem_write(value, bytes(size))
            ret(value)
        elif pc == addr_free:
            st["freed"].append(emu.reg_read(x86.UC_X86_REG_RDI))
            ret(0)
        elif pc == addr_memcpy:
            size = emu.reg_read(x86.UC_X86_REG_RCX)
            dst = emu.reg_read(x86.UC_X86_REG_RDI)
            emu.mem_write(dst, bytes(emu.mem_read(emu.reg_read(x86.UC_X86_REG_RDX), size)))
            ret(dst)
        elif pc == addr_memset:
            dst = emu.reg_read(x86.UC_X86_REG_RDI)
            emu.mem_write(
                dst, bytes([emu.reg_read(x86.UC_X86_REG_RSI) & 255]) * emu.reg_read(x86.UC_X86_REG_RDX)
            )
            ret(dst)
        elif pc in addr_gpu_ret:
            ret(DATA)
        elif pc in logs:
            ret(0)

    uc.hook_add(unicorn.UC_HOOK_CODE, hook)
    arg_regs = [
        x86.UC_X86_REG_RDI,
        x86.UC_X86_REG_RSI,
        x86.UC_X86_REG_RDX,
        x86.UC_X86_REG_RCX,
        x86.UC_X86_REG_R8,
    ]

    def call(name: str, call_args: list[int]) -> None:
        for reg, value in zip(arg_regs, call_args, strict=False):
            uc.reg_write(reg, value)
        uc.reg_write(x86.UC_X86_REG_RSP, STACK + 0xFFE8)
        uc.reg_write(x86.UC_X86_REG_RBP, STACK + 0x8000)
        w64(STACK + 0xFFE8, STOP)
        uc.emu_start(address(name), STOP, count=3000000)
        require(uc.reg_read(x86.UC_X86_REG_RIP) == STOP, f"{name} did not reach STOP")

    specs = []
    for kind in (2, 3, 4, 5, 6, 11, 12):
        for fault in (0, 1, 2):
            specs.append([kind, fault, 0, 0, 0])
    for reuse in (0, 1):
        for small in (0, 1):
            for reset in (0, 1):
                specs.append([2, 0, reuse, small, reset])

    rows = []
    for spec in specs:
        kind, fault, reuse, small, reset = spec
        data = build_sample_rom_image(2 if kind >= 11 else kind)
        rom_data = bytearray(0x100000)
        rom_data[: len(data)] = data
        if kind >= 11:
            first = bytearray(build_sample_rom_image(2))
            first[0x55] = 0
            first[511] = (-sum(first[:511])) & 255
            rom_data[:512] = first
            rom_data[512:1024] = build_sample_rom_image(2)
            if kind == 12:
                fault = 129
        st["rom_data"] = rom_data
        st["fault"] = fault
        uc.mem_write(DATA, bytes(0x70000))
        uc.mem_write(BSS, bytes(0x10000))
        st["allocations"].clear()
        st["freed"].clear()
        st["next_allocation"] = DATA + 0x100000
        st["acpi_calls"] = []
        w32(chip + 0x10, 35)
        call("_nv006018rm", [vbios, chip])
        w64(DATA + 0x20C8, vbios)
        w32(DATA + 0xCEC, 0x1DB510DE)
        w32(DATA + 0x1E08 + 4, 1000)
        w32(DATA + 0x1E08 + 12, 0x104)
        w64(DATA + 0x1E08 + 24, DATA if reset else 0)
        uc.mem_write(DATA + 0x917, bytes([reset]))
        output = DATA + 0x800000
        capacity = 512 if small else 0x80000
        uc.mem_write(output, bytes([0x6D]) * 0x90000)
        holder = DATA + 0x5A000
        w64(holder, output)
        w32(holder + 8, capacity)
        if reuse:
            w64(vbios + 0x2E8, DATA + 0x900000)
            w32(vbios + 0x2F0, 512)
            uc.mem_write(DATA + 0x900000, bytes(build_sample_rom_image(2)))
        uc.mem_write(vbios + 0x1140, bytes([0x34]) + bytes(87))
        try:
            call("_nv000306rm", [DATA, holder, holder + 8, 1])
        except Exception:
            print("FAIL", spec, hex(uc.reg_read(x86.UC_X86_REG_RIP)), [hex(n) for n in recent])
            raise
        status = uc.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF
        pointer = int.from_bytes(uc.mem_read(holder, 8), "little")
        declared = int.from_bytes(uc.mem_read(holder + 8, 4), "little")
        rows.append(
            {
                "spec": spec,
                "status": status,
                "declared": declared,
                "digest": fnv64(bytes(uc.mem_read(pointer, declared))),
                "diagnostics": list(uc.mem_read(vbios + 0x1140, 88)),
                "reads": list(st["acpi_calls"]),
                "requests": [n for _p, n in st["allocations"]],
                "freed": sum(1 for p, _n in st["allocations"] if p in st["freed"]),
                "out_changed": pointer != output,
            }
        )

    lines = [
        "// Original000306/049576 assembly; exact timeout104 policy executes, actual _ROM OS leaf is scripted.",
        "const ACPI_CASES: &[AcpiCase] = &[",
    ]
    for c in rows:
        read_digest = fnv64(b"".join(struct.pack("<II", *n) for n in c["reads"]))
        lines.append(
            f"AcpiCase {{ spec: {c['spec']}, status: {c['status']}, declared: {c['declared']}, "
            f"digest: {c['digest']}, diagnostics: {c['diagnostics']}, read_count: {len(c['reads'])}, "
            f"read_digest: {read_digest}, requests: &{c['requests']}, freed: {c['freed']}, "
            f"out_changed: {str(c['out_changed']).lower()} }},"
        )
    lines.append("];")
    write_or_check_text(
        ROOT / "src/nvidia/src/gpu/rom_acpi_vectors.rs",
        "\n".join(lines) + "\n",
        args.check,
        "Rust ACPI vectors",
    )
    report = {
        "artifact_sha256": DIGEST,
        "functions": NAMES,
        "cases": len(rows),
        "rows": rows,
        "limits": [
            "Actual000306/049576/059509/059505/059470 instructions; explicit timeoutflags104/default1000 means unsupported localNV40 ignored, or GPUreset causesNV65",
            "Only _ROM OS operation, CPU allocation/copy/free/zero/logs intercepted; no physicalACPI/hardware/native target calls",
            "Output buffer initialized6d so suffix/mutation staging is observable",
        ],
    }
    write_or_check_json(
        ROOT / "reports/gpu-pf-rom-acpi-oracle.json",
        report,
        args.check,
        "PF ROM ACPI JSON report",
    )
    print(len(rows), "original ACPI assembly cases")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
