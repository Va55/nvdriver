#!/usr/bin/env python3
"""Actual original PROM source acquisition prefix in isolated RAM."""

from __future__ import annotations

import argparse
from pathlib import Path
import struct
import sys

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from _pf_rom_tail_prom_elf import (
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
    dcb = DATA + 0x30000
    chip = DATA + 0x40000
    rm = DATA + 0x41000
    selected_pc = TEXT + (0x63CD770 - 0x616F810)
    lookup_pc = TEXT + (0x63CD500 - 0x616F810)
    replace_pc = TEXT + (0x63CD55A - 0x616F810)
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
    addr_acpi = address("_nv000306rm")
    addr_legacy = address("_nv049742rm")
    addr_raw4 = address("_nv049612rm")
    addr_rd32 = address("_nv053907rm")
    addr_cache_lookup = address("_nv059884rm")
    addr_reg_query = address("_nv049791rm")
    addr_reg_load = address("_nv049790rm")
    addr_lock = address("_nv052743rm")
    addr_unlock = address("_nv052747rm")
    addr_alloc = address("_nv052687rm")
    addr_free = address("_nv052701rm")
    addr_memcpy = address("_nv052695rm")
    addr_memset = address("_nv052705rm")
    addr_gpu_ret = (address("_nv049086rm"), address("_nv005245rm"))

    st = {
        "allocations": [],
        "freed": [],
        "cpu_requests": [],
        "stage_status": {},
        "current": [0] * 13,
        "next_allocation": DATA + 0x100000,
        "stop_kind": None,
        "cache_attempted": False,
        "query_count": 0,
        "load_count": 0,
        "locked": False,
        "sourcing": False,
        "rom_trace": [],
        "raw_bytes": 0,
    }

    def hook(emu, pc, _size, _user):
        if pc == STOP + 0x100:
            emu.reg_write(x86.UC_X86_REG_RIP, emu.reg_read(x86.UC_X86_REG_RAX))
        elif st["sourcing"] and pc == selected_pc:
            st["stop_kind"] = "selected"
            emu.emu_stop()
        elif st["sourcing"] and pc == addr_acpi:
            st["stop_kind"] = "acpi"
            emu.emu_stop()
        elif st["sourcing"] and pc == addr_legacy:
            st["stop_kind"] = "legacy"
            emu.emu_stop()
        elif st["sourcing"] and pc == addr_raw4:
            st["raw_bytes"] += 4
        elif pc == addr_rd32:
            offset = emu.reg_read(x86.UC_X86_REG_RCX)
            require(0x300000 <= offset < 0x380000, f"unexpected PROM read {offset:#x}")
            st["rom_trace"].append(offset)
            ret(int.from_bytes(emu.mem_read(rom + offset - 0x300000, 4), "little"))
        elif st["sourcing"] and pc == addr_cache_lookup:
            st["cache_attempted"] = True
        elif st["sourcing"] and pc == lookup_pc:
            st["stage_status"]["lookup"] = emu.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF
        elif st["sourcing"] and pc == replace_pc:
            st["stage_status"]["replacement"] = emu.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF
        elif st["sourcing"] and pc == addr_reg_query:
            st["query_count"] += 1
        elif st["sourcing"] and pc == addr_reg_load:
            st["load_count"] += 1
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
            if st["sourcing"] and size >= 0x80000:
                st["cpu_requests"].append(size)
                if st["current"][9] and len(st["cpu_requests"]) == 2:
                    ret(0)
                    return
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

    def memory(_emu, _access, at, size, _value, _user):
        if st["sourcing"] and rom <= at < rom + 0x80000:
            require(size == 4, f"unexpected ROM read width {size}")
            st["rom_trace"].append(0x300000 + at - rom)

    uc.hook_add(unicorn.UC_HOOK_CODE, hook)
    uc.hook_add(unicorn.UC_HOOK_MEM_READ, memory)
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
    for kind in (2, 3, 4, 5, 6, 8, 9):
        for legacy in (0, 1):
            for force in (0, 1):
                specs.append([kind, legacy, force, 0, int(kind == 3)])
    for bypass in (0, 1):
        for prelist in (0, 1):
            if bypass and not prelist:
                continue
            specs.append([2, 0, 0, bypass, prelist])

    rows = []
    for spec in specs:
        kind, legacy, force, bypass, prelist = spec
        st["current"] = [0] * 13
        data = build_sample_rom_image(kind)
        uc.mem_write(DATA, bytes(0x70000))
        uc.mem_write(BSS, bytes(0x10000))
        w64(BSS + 0x8898, 1)
        st["allocations"].clear()
        st["freed"].clear()
        st["cpu_requests"].clear()
        st["next_allocation"] = DATA + 0x100000
        st["sourcing"] = False
        uc.mem_write(rom, bytes(0x80000))
        uc.mem_write(rom, bytes(data))
        w32(chip + 0x10, 35)
        w32(rm + 0x10, 2)
        call("_nv006018rm", [vbios, chip])
        call("_nv005958rm", [dcb, chip])
        call("_nv005815rm", [dcb, rm, chip])
        call("_nv006045rm", [DATA + 0x55000, chip])
        call("_nv005901rm", [DATA + 0x57000, chip, rm])
        require(
            int.from_bytes(uc.mem_read(DATA + 0x57000 + 0x228, 8), "little") == address("_nv039154rm"),
            "unexpected KernelBif+0x228 binding",
        )
        w64(DATA + 0x20C8, vbios)
        w64(DATA + 0x20D0, dcb)
        w64(DATA + 0x20F0, DATA + 0x55000)
        w64(DATA + 0x1E90, DATA + 0x57000)
        w64(dcb + 0xF8, dcb)
        w64(DATA + 0xD70, 999)
        w32(DATA + 0xCEC, 0x1DB510DE)
        w64(DATA + 0xE30, rom - 0x300000)
        w32(DATA + 0xE40, 0x380000)
        uc.mem_write(DATA + 0xE00, b"\x01")
        uc.mem_write(DATA + 0x4DE7, b"\x01")
        w64(DATA + 0x9F0, 1)
        for off, val in ((0x90F, legacy), (0x991, force), (0x921, bypass)):
            uc.mem_write(DATA + off, bytes([val]))
        uc.mem_write(vbios + 0x1728, b"\x01")
        w32(vbios + 0x510, 0xAABBCCDD)
        w32(dcb + 0x17C, 0x11223344)
        if prelist:
            w64(vbios + 0xFD0, DATA + 0x60000)
            uc.mem_write(DATA + 0x60000, struct.pack("<IIIB3xQ", 0, 512, 0x40, 0, 0))
        st["stage_status"].clear()
        st["stop_kind"] = None
        st["cache_attempted"] = False
        st["query_count"] = 0
        st["load_count"] = 0
        st["cpu_requests"].clear()
        st["rom_trace"].clear()
        st["raw_bytes"] = 0
        st["sourcing"] = True
        for reg, value in zip(arg_regs[:4], [DATA, vbios, 0, 0], strict=True):
            uc.reg_write(reg, value)
        uc.reg_write(x86.UC_X86_REG_RSP, STACK + 0xFFE8)
        uc.reg_write(x86.UC_X86_REG_RBP, STACK + 0x8000)
        w64(STACK + 0xFFE8, STOP)
        try:
            uc.emu_start(address("_nv059933rm"), STOP, count=3000000)
        except Exception:
            print("failed", spec, hex(uc.reg_read(x86.UC_X86_REG_RIP)))
            raise
        pc = uc.reg_read(x86.UC_X86_REG_RIP)
        require(st["stop_kind"] is not None or pc == STOP, f"unexpected stop {(spec, hex(pc))}")
        frame = uc.reg_read(x86.UC_X86_REG_RBP)
        ptr = int.from_bytes(uc.mem_read(frame + 0x30, 8), "little") if pc != STOP else 0
        source = uc.mem_read(vbios + 0xFDC, 1)[0]
        active = st["raw_bytes"] if source == 7 else 0
        require(active <= 0x80000, f"unexpected active PROM size {active:#x} for {spec}")
        rows.append(
            {
                "spec": spec,
                "decision": st["stop_kind"],
                "source": source,
                "bytes": active,
                "digest": fnv64(bytes(uc.mem_read(ptr, active))) if active else 0,
                "trace_count": len(st["rom_trace"]),
                "trace_digest": fnv64(b"".join(struct.pack("<I", n) for n in st["rom_trace"])),
                "diag": list(uc.mem_read(vbios + 0x10E8, 0x58)),
                "descriptor_diag": uc.mem_read(vbios + 0x1248, 1)[0],
                "fallback": bool(uc.mem_read(frame + 0x1B, 1)[0]) if st["stop_kind"] == "acpi" else False,
                "bit": int.from_bytes(uc.mem_read(vbios + 0x2F8, 4), "little"),
                "primary": int.from_bytes(uc.mem_read(vbios + 0x510, 4), "little"),
                "dcb": int.from_bytes(uc.mem_read(dcb + 0x17C, 4), "little"),
                "allocations": list(st["cpu_requests"]),
            }
        )

    codes = {"selected": 1, "acpi": 2, "legacy": 3}
    lines = [
        "// Actual original PROM prefix, including physical metadata/copy/validation/priority.",
        "const PROM_CASES: &[PromCase] = &[",
    ]
    for c in rows:
        lines.append(
            f"PromCase {{ spec: {c['spec']}, decision: {codes[c['decision']]}, source: {c['source']}, "
            f"bytes: {c['bytes']}, digest: {c['digest']}, trace_count: {c['trace_count']}, "
            f"trace_digest: {c['trace_digest']}, diag: {c['diag']}, "
            f"descriptor_diag: {c['descriptor_diag']}, fallback: {str(c['fallback']).lower()}, "
            f"bit: {c['bit']}, primary: {c['primary']}, dcb: {c['dcb']} }},"
        )
    lines.append("];")

    read_rows = []
    uc.mem_write(rom, bytes(range(256)) * 8)
    for width in (1, 2, 4):
        for offset in range(8):
            st["rom_trace"].clear()
            call("_nv054392rm", [3, DATA, offset, width])
            value = uc.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF
            expected = int.from_bytes(bytes(range(256))[offset : offset + width], "little")
            require(value == expected, f"PROM read mismatch off={offset} width={width}")
            read_rows.append(
                {
                    "offset": offset,
                    "width": width,
                    "value": value,
                    "trace_count": len(st["rom_trace"]),
                    "trace_digest": fnv64(b"".join(struct.pack("<I", n) for n in st["rom_trace"])),
                }
            )
    lines.append("const PROM_READ_CASES: &[PromReadCase] = &[")
    for c in read_rows:
        lines.append(
            f"PromReadCase {{ offset: {c['offset']}, width: {c['width']}, value: {c['value']}, "
            f"trace_count: {c['trace_count']}, trace_digest: {c['trace_digest']} }},"
        )
    lines.append("];")

    base_rows = []
    for version, base, bad_rfrd in (
        (0, 0, 0),
        (1, 16, 0),
        (2, 16, 0),
        (3, 0x2000, 0),
        (3, 0x2000, 1),
        (4, 0, 0),
        (1, 17, 0),
        (3, 0x2001, 0),
        (255, 0, 0),
    ):
        uc.mem_write(rom, bytes(0x80000))
        uc.mem_write(
            rom, struct.pack("<III", 0 if version == 255 else 0x4947564E, (8 << 16) | (version << 8), 0x20)
        )
        w32(rom + 12, base)
        w32(rom + 0x20, 0x40)
        w32(rom + 0x1040, 0 if bad_rfrd else 0x44524652)
        w32(rom + 0x1048, base)
        source_ptr = DATA + 0x59000
        w64(source_ptr, 3)
        w64(source_ptr + 8, DATA)
        w32(source_ptr + 16, 0xDEADBEEF)
        st["rom_trace"].clear()
        call("_nv059939rm", [vbios, source_ptr, source_ptr + 16])
        status = uc.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF
        result = int.from_bytes(uc.mem_read(source_ptr + 16, 4), "little")
        base_rows.append(
            {
                "version": version,
                "base": base,
                "bad_rfrd": bool(bad_rfrd),
                "status": status,
                "result": result,
                "trace_count": len(st["rom_trace"]),
                "trace_digest": fnv64(b"".join(struct.pack("<I", n) for n in st["rom_trace"])),
            }
        )
    lines.append("const PROM_BASE_CASES: &[PromBaseCase] = &[")
    for c in base_rows:
        lines.append(
            f"PromBaseCase {{ version: {c['version']}, base: {c['base']}, "
            f"bad_rfrd: {str(c['bad_rfrd']).lower()}, status: {c['status']}, "
            f"result: {c['result']}, trace_count: {c['trace_count']}, trace_digest: {c['trace_digest']} }},"
        )
    lines.append("];")

    write_or_check_text(
        ROOT / "src/nvidia/src/gpu/rom_prom_vectors.rs",
        "\n".join(lines) + "\n",
        args.check,
        "Rust PROM vectors",
    )
    report = {
        "artifact_sha256": DIGEST,
        "functions": NAMES,
        "cases": len(rows),
        "rows": rows,
        "formatted_cases": read_rows,
        "base_cases": base_rows,
        "limits": [
            "Actual059933 PROM prefix, actualGPIO/KernelBif binders and060447, realmetadata/parser/copy/validator/gate instructions in isolatedRAM",
            "Only formatted hardware read053907 andCPUOSservices intercepted; raw049612 reads original MMIO mapping backed by isolatedRAM",
            "PCIshadowenabled andselected039154range88000/1000 cannot intersectPROM300000/80000",
            "No physicalGPUaccess; bounds/faulttests remain explicitRustsafety behavior",
        ],
    }
    write_or_check_json(
        ROOT / "reports/gpu-pf-rom-prom-oracle.json",
        report,
        args.check,
        "PF ROM PROM JSON report",
    )
    print(len(rows), "original PROM prefix cases")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
