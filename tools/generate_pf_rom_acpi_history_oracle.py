#!/usr/bin/env python3
"""Actual original constructor ACPI history in isolated RAM."""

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

    recent: deque[int] = deque(maxlen=20)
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
        "acpi_calls": [],
        "acpi_data": bytearray(),
        "os_failure": 0,
    }

    def hook(emu, pc, _size, _user):
        recent.append(pc)
        if pc == STOP + 0x200:
            source_args = emu.reg_read(x86.UC_X86_REG_RSI)
            offset, length = struct.unpack("<II", emu.mem_read(source_args, 8))
            require(length <= 4096, f"unexpected ACPI chunk length {length}")
            st["acpi_calls"].append([offset, length])
            status = 0xFFFF if st["os_failure"] else 0
            if not status:
                emu.mem_write(
                    emu.reg_read(x86.UC_X86_REG_RDX), bytes(st["acpi_data"][offset : offset + length])
                )
            ret(status)
        elif pc == STOP + 0x100:
            emu.reg_write(x86.UC_X86_REG_RIP, emu.reg_read(x86.UC_X86_REG_RAX))
        elif st["sourcing"] and pc == selected_pc:
            st["stop_kind"] = "selected"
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

    specs = [
        [4, 1, 1, 0, 0],
        [2, 1, 0, 0, 0],
        [2, 0, 1, 4, 0],
        [6, 0, 0, 0, 0],
        [4, 0, 1, 0, 0],
        [6, 0, 1, 0, 0],
        [6, 1, 1, 0, 0],
        [6, 0, 1, 0, 1],
    ]
    rows = []
    for spec in specs:
        kind, skip, os_failure, provided_kind, legacy = spec
        st["current"] = [0] * 13
        st["os_failure"] = os_failure
        st["acpi_calls"] = []
        acpi_data = bytearray(0x100000)
        acpi_data[:512] = build_sample_rom_image(2)
        st["acpi_data"] = acpi_data
        uc.mem_write(DATA, bytes(0x70000))
        uc.mem_write(BSS, bytes(0x10000))
        w64(BSS + 0x8898, 1)
        st["allocations"].clear()
        st["freed"].clear()
        st["cpu_requests"].clear()
        st["next_allocation"] = DATA + 0x100000
        st["sourcing"] = False
        st["rom_trace"].clear()
        st["raw_bytes"] = 0
        uc.mem_write(rom, bytes(0x80000))
        uc.mem_write(rom, bytes(build_sample_rom_image(kind)))
        w32(chip + 0x10, 35)
        w32(rm + 0x10, 2)
        call("_nv006018rm", [vbios, chip])
        call("_nv005958rm", [dcb, chip])
        call("_nv005815rm", [dcb, rm, chip])
        call("_nv006045rm", [DATA + 0x55000, chip])
        call("_nv005901rm", [DATA + 0x57000, chip, rm])
        w64(DATA + 0x20C8, vbios)
        w64(DATA + 0x20D0, dcb)
        w64(DATA + 0x20F0, DATA + 0x55000)
        w64(DATA + 0x1E90, DATA + 0x57000)
        w64(dcb + 0xF8, dcb)
        w64(DATA + 0xD70, 999)
        w32(DATA + 0xCEC, 0x1DB510DE)
        w64(DATA + 0x9D8, DATA + 0x61000)
        w64(DATA + 0xE30, rom - 0x300000)
        w32(DATA + 0xE40, 0x380000)
        uc.mem_write(DATA + 0xE00, b"\x01")
        uc.mem_write(DATA + 0x4DE7, b"\x01")
        w64(DATA + 0x9F0, 1)
        uc.mem_write(DATA + 0x6BDD, bytes([skip]))
        uc.mem_write(DATA + 0x90F, bytes([legacy]))
        uc.mem_write(vbios + 0x1728, b"\x01")
        w32(DATA + 0x1E08 + 4, 1000)
        w32(DATA + 0x1E08 + 12, 0x104)
        provided = 0
        if provided_kind:
            provided = DATA + 0x800000
            uc.mem_write(provided, bytes(build_sample_rom_image(provided_kind)))
        st["stage_status"].clear()
        st["stop_kind"] = None
        st["cache_attempted"] = False
        st["query_count"] = 0
        st["load_count"] = 0
        st["cpu_requests"].clear()
        st["sourcing"] = True
        for reg, value in zip(arg_regs[:4], [DATA, vbios, provided, 512 if provided else 0], strict=True):
            uc.reg_write(reg, value)
        uc.reg_write(x86.UC_X86_REG_RSP, STACK + 0xFFE8)
        uc.reg_write(x86.UC_X86_REG_RBP, STACK + 0x8000)
        w64(STACK + 0xFFE8, STOP)
        uc.emu_start(address("_nv059933rm"), STOP, count=5000000)
        pc = uc.reg_read(x86.UC_X86_REG_RIP)
        require(st["stop_kind"] is not None or pc == STOP, f"unexpected stop {(spec, hex(pc))}")
        frame = uc.reg_read(x86.UC_X86_REG_RBP)
        if pc == STOP:
            st["stop_kind"] = "status"
        pointer = int.from_bytes(uc.mem_read(frame + 0x30, 8), "little") if pc != STOP else 0
        declared = int.from_bytes(uc.mem_read(frame + 0x1C, 4), "little") if pointer else 0
        rows.append(
            {
                "spec": spec,
                "decision": st["stop_kind"],
                "status": uc.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF if pc == STOP else 0,
                "source": uc.mem_read(vbios + 0xFDC, 1)[0],
                "declared": declared,
                "digest": fnv64(bytes(uc.mem_read(pointer, declared))) if pointer else 0,
                "acpi_reads": len(st["acpi_calls"]),
                "diag": list(uc.mem_read(vbios + 0x1140, 88)),
                "prom_reads": len(st["rom_trace"]),
                "allocations": [n for _p, n in st["allocations"] if n >= 512],
                "live": len([p for p, _n in st["allocations"] if p not in st["freed"]]),
            }
        )

    codes = {"selected": 1, "legacy": 2, "status": 3}
    lines = [
        "// Complete original059933 ACPI caller history; real000306 assembly/timeout/CPU leaves.",
        "const ACPI_HISTORY_CASES: &[AcpiHistoryCase] = &[",
    ]
    for c in rows:
        lines.append(
            f"AcpiHistoryCase {{ spec: {c['spec']}, decision: {codes[c['decision']]}, "
            f"status: {c['status']}, source: {c['source']}, declared: {c['declared']}, "
            f"digest: {c['digest']}, acpi_reads: {c['acpi_reads']}, diag: {c['diag']}, "
            f"prom_reads: {c['prom_reads']} }},"
        )
    lines.append("];")
    write_or_check_text(
        ROOT / "src/nvidia/src/gpu/rom_acpi_history_vectors.rs",
        "\n".join(lines) + "\n",
        args.check,
        "Rust ACPI history vectors",
    )
    report = {
        "artifact_sha256": DIGEST,
        "functions": NAMES,
        "cases": len(rows),
        "rows": rows,
        "limits": [
            "Actual whole059933 prefix with real000306/049576 and actual timeout104 policy",
            "Only _ROM OS response/CPUOS services/formatted053907 reads intercepted; no physical/native execution",
            "Selected stopping point is before existing tail; generic errors execute original cleanup",
        ],
    }
    write_or_check_json(
        ROOT / "reports/gpu-pf-rom-acpi-history-oracle.json",
        report,
        args.check,
        "PF ROM ACPI history JSON report",
    )
    print(len(rows), "original ACPI caller history cases")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
