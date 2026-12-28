#!/usr/bin/env python3
"""Actual original owned-cache source acquisition prefix in isolated RAM."""

from __future__ import annotations

import argparse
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

    vbios = DATA + 0x20000
    dcb = DATA + 0x30000
    chip = DATA + 0x40000
    rm = DATA + 0x41000
    pmu = DATA + 0x50000
    input_address = DATA + 0x800000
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
    addr_desc = address("_nv060125rm")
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
        "current": None,
        "next_allocation": DATA + 0x100000,
        "stop_kind": None,
        "cache_attempted": False,
        "query_count": 0,
        "load_count": 0,
        "locked": False,
        "sourcing": False,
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
        elif st["sourcing"] and pc == addr_desc and (emu.reg_read(x86.UC_X86_REG_RDX) & 255) == 0:
            st["stop_kind"] = "prom" if st["cache_attempted"] else "gpuparse"
            emu.emu_stop()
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

    base = [2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0]
    specs = []
    for i, vals in (
        (0, [0, 2, 3, 4, 5, 6, 7, 8]),
        (1, [0, 1, 2]),
        (2, [0, 1]),
        (3, [0, 1]),
        (4, [0, 1]),
        (5, [0, 1]),
        (6, [0, 1, 2, 0xA5]),
        (7, [0, 1]),
        (8, [0, 1]),
        (10, [0, 1]),
        (11, [0, 1]),
        (12, [0, 128, 99]),
    ):
        for value in vals:
            c = base.copy()
            c[i] = value
            specs.append(c)
    for owner in (0, 1, 2):
        for good in (0, 1):
            for legacy in (0, 1):
                for force in (0, 1):
                    for skip in (0, 1):
                        c = base.copy()
                        c[1] = owner
                        c[2] = good
                        c[3] = legacy
                        c[4] = force
                        c[7] = skip
                        specs.append(c)
    for kind in (3, 4, 5, 6, 8):
        for legacy in (0, 1):
            c = base.copy()
            c[0] = kind
            c[3] = legacy
            specs.append(c)
    c = base.copy()
    c[0] = 7
    c[9] = 1
    specs.append(c)

    def u32(a: int) -> int:
        return int.from_bytes(uc.mem_read(a, 4), "little")

    rows = []
    for current in specs:
        st["current"] = current
        (
            kind,
            owner_match,
            good,
            legacy,
            p991,
            v2c5,
            cached,
            skip,
            p92b,
            _fail,
            pmupresent,
            prelist,
            bit,
        ) = current
        data = build_sample_rom_image(kind)
        uc.mem_write(DATA, bytes(0x70000))
        uc.mem_write(BSS, bytes(0x10000))
        w64(BSS + 0x8898, 1)
        st["allocations"].clear()
        st["freed"].clear()
        st["cpu_requests"].clear()
        st["next_allocation"] = DATA + 0x100000
        st["sourcing"] = False
        if owner_match and data:
            checksum = (
                sum(int.from_bytes(data[i : i + 4], "little") for i in range(0, len(data) - 3, 4))
                & 0xFFFFFFFF
            )
            if not good:
                checksum = (checksum + 1) & 0xFFFFFFFF
            uc.mem_write(input_address, bytes(data))
            call(
                "_nv059881rm",
                [DATA + 0x100, input_address, len(data), checksum, 999 if owner_match == 1 else 123],
            )
            require(uc.reg_read(x86.UC_X86_REG_RAX) == 0, "cache seed failed")
        w32(chip + 0x10, 35)
        w32(rm + 0x10, 2)
        call("_nv006018rm", [vbios, chip])
        call("_nv005958rm", [dcb, chip])
        call("_nv005815rm", [dcb, rm, chip])
        call("_nv006035rm", [pmu, chip])
        w64(DATA + 0x20C8, vbios)
        w64(DATA + 0x20D0, dcb)
        w64(dcb + 0xF8, dcb)
        w64(DATA + 0x2120, pmu if pmupresent else 0)
        w64(DATA + 0xD70, 999)
        w32(DATA + 0xCEC, 0x1DB510DE)
        for off, val in ((0x90F, legacy), (0x991, p991), (0x92B, p92b), (0x929, cached), (0x6BDD, skip)):
            uc.mem_write(DATA + off, bytes([val]))
        uc.mem_write(vbios + 0x2C5, bytes([v2c5]))
        uc.mem_write(vbios + 0x1728, b"\x01")
        w32(vbios + 0x2F8, bit)
        w32(vbios + 0x510, 0xAABBCCDD)
        w32(dcb + 0x17C, 0x11223344)
        if prelist:
            w64(vbios + 0xFD0, DATA + 0x60000)
            uc.mem_write(DATA + 0x60000, struct.pack("<IIIB3xQ", 0, 1024, 0, 0, 0))
        st["stage_status"].clear()
        st["stop_kind"] = None
        st["cache_attempted"] = False
        st["query_count"] = 0
        st["load_count"] = 0
        st["cpu_requests"].clear()
        st["sourcing"] = True
        for reg, value in zip(arg_regs[:4], [DATA, vbios, 0, 0], strict=True):
            uc.reg_write(reg, value)
        uc.reg_write(x86.UC_X86_REG_RSP, STACK + 0xFFE8)
        uc.reg_write(x86.UC_X86_REG_RBP, STACK + 0x8000)
        w64(STACK + 0xFFE8, STOP)
        try:
            uc.emu_start(address("_nv059933rm"), STOP, count=3000000)
        except Exception:
            print("failed", current, hex(uc.reg_read(x86.UC_X86_REG_RIP)))
            raise
        pc = uc.reg_read(x86.UC_X86_REG_RIP)
        require(st["stop_kind"] is not None or pc == STOP, f"unexpected stop {(current, hex(pc))}")
        frame = uc.reg_read(x86.UC_X86_REG_RBP)
        ptr = int.from_bytes(uc.mem_read(frame + 0x30, 8), "little") if pc != STOP else 0
        if pc == STOP:
            st["stop_kind"] = "status"
        source = uc.mem_read(vbios + 0xFDC, 1)[0]
        active = len(data) if source == 4 and data is not None else 0
        content = bytes(uc.mem_read(ptr, active)) if active else b""
        rows.append(
            {
                "spec": list(current),
                "decision": st["stop_kind"],
                "status": uc.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF if pc == STOP else 0,
                "source": source,
                "cache_diag": uc.mem_read(vbios + 0x1038, 1)[0],
                "bytes": active,
                "capacity": next((n for p, n in st["allocations"] if p == ptr), 0),
                "digest": fnv64(content),
                "lookup": st["stage_status"].get("lookup"),
                "replacement": st["stage_status"].get("replacement"),
                "registry_query": st["query_count"],
                "registry_load": st["load_count"],
                "bit": u32(vbios + 0x2F8),
                "primary": u32(vbios + 0x510),
                "dcb": u32(dcb + 0x17C),
                "fd8": u32(vbios + 0xFD8),
                "gpu929": uc.mem_read(DATA + 0x929, 1)[0],
                "visible": bool(int.from_bytes(uc.mem_read(vbios + 0x2E8, 8), "little")),
                "fallback": bool(uc.mem_read(frame + 0x1B, 1)[0]) if st["stop_kind"] == "acpi" else False,
                "allocations": list(st["cpu_requests"]),
                "cache_refs": u32(BSS + 0x88A0 + 16) if u32(BSS + 0x8BA0) else 0,
            }
        )

    codes = {"selected": 1, "prom": 2, "acpi": 3, "gpuparse": 4, "status": 5}
    lines = [
        "// Full original cache-source prefix, real lookup/checksum/copy/priority, no fake source.",
        "const CACHED_CASES: &[CachedCase] = &[",
    ]
    for c in rows:
        padded_allocs = c["allocations"] + [0] * (2 - len(c["allocations"]))
        lookup_val = c["lookup"] if c["lookup"] is not None else 0xFFFFFFFF
        repl_val = c["replacement"] if c["replacement"] is not None else 0xFFFFFFFF
        lines.append(
            f"CachedCase {{ spec: {c['spec']}, decision: {codes[c['decision']]}, status: {c['status']}, "
            f"source: {c['source']}, cache_diag: {c['cache_diag']}, bytes: {c['bytes']}, "
            f"capacity: {c['capacity']}, digest: {c['digest']}, lookup: {lookup_val}, "
            f"replacement: {repl_val}, registry_query: {c['registry_query']}, "
            f"registry_load: {c['registry_load']}, bit: {c['bit']}, primary: {c['primary']}, "
            f"dcb: {c['dcb']}, fd8: {c['fd8']}, gpu929: {c['gpu929']}, "
            f"visible: {str(c['visible']).lower()}, fallback: {str(c['fallback']).lower()}, "
            f"alloc_count: {len(c['allocations'])}, allocations: {padded_allocs}, "
            f"cache_refs: {c['cache_refs']} }},"
        )
    lines.append("];")
    write_or_check_text(
        ROOT / "src/nvidia/src/gpu/rom_cached_source_vectors.rs",
        "\n".join(lines) + "\n",
        args.check,
        "Rust cached-source vectors",
    )
    report = {
        "artifact_sha256": DIGEST,
        "functions": NAMES,
        "cases": len(rows),
        "rows": rows,
        "limits": [
            "Actual059933 complete prefix; actualglobalcache .text/.bss seededviaoriginal059881 thenqueriedviaoriginal059884",
            "OnlyCPUallocation/copy/free/zero,serializedmutex,logs,NVOCidentity intercepted; 049791/049790 actualLinuxNV56 bodies execute",
            "NoPROM/ACPI/hardwareaccess: pauseatfirstrequiredrawPROMdescriptor orACPIleaf",
            "0..3bytecacheimages excludedfromoriginalunsignedunderflow andcheckedassafetyerrorinRust",
        ],
    }
    write_or_check_json(
        ROOT / "reports/gpu-pf-rom-cached-source-oracle.json",
        report,
        args.check,
        "PF ROM cached-source JSON report",
    )
    print(len(rows), "original cached-source prefix cases")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
