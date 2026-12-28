#!/usr/bin/env python3
"""Actual original supplied-image source prefix in isolated RAM."""

from __future__ import annotations

import argparse
from bisect import bisect_right
from collections import deque
from pathlib import Path
import struct
import sys

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from _pf_rom_tail_prom_elf import (
    DIGEST,
    ROOT,
    STT_FUNC,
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
    symbols = parsed["symbols"]
    syms = parsed["defined"]
    tx = parsed["section_index"](".text")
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
    norm_pc = TEXT + (0x63CD09A - 0x616F810)
    parse_pc = TEXT + (0x63CD0B4 - 0x616F810)
    replace_pc = TEXT + (0x63CD55A - 0x616F810)

    recent: deque[int] = deque(maxlen=25)
    function_starts = sorted(
        (TEXT + s["st_value"], s["name"])
        for s in symbols
        if s["st_type"] == STT_FUNC and s["st_shndx"] == tx and s["name"]
    )
    fn_addresses = [a for a, _n in function_starts]
    pause = {
        address("_nv049785rm"): "registry",
        address("_nv059884rm"): "cache",
        address("_nv000306rm"): "acpi",
        address("_nv049742rm"): "legacy",
    }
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
    addr_desc = address("_nv060125rm")
    addr_prehook = address("_nv052404rm")
    addr_rd32 = address("_nv053907rm")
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
        "prehook_calls": 0,
    }

    def hook(emu, pc, _size, _user):
        if TEXT <= pc < TEXT + len(text):
            recent.append(pc)
        if DATA <= pc < DATA + 0x1000000:
            raise RuntimeError("Execution escaped original text into data")
        if pc == STOP + 0x100:
            emu.reg_write(x86.UC_X86_REG_RIP, emu.reg_read(x86.UC_X86_REG_RAX))
        elif pc == selected_pc:
            st["stop_kind"] = "selected"
            emu.emu_stop()
        elif pc in pause:
            st["stop_kind"] = pause[pc]
            emu.emu_stop()
        elif pc == addr_desc and (emu.reg_read(x86.UC_X86_REG_RDX) & 255) == 0:
            st["stop_kind"] = "gpuparse"
            emu.emu_stop()
        elif pc == addr_prehook:
            st["prehook_calls"] += 1
        elif pc == norm_pc:
            st["stage_status"]["normalize"] = emu.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF
        elif pc == parse_pc:
            st["stage_status"]["parse"] = emu.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF
        elif pc == replace_pc:
            st["stage_status"]["replacement"] = emu.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF
        elif pc == addr_rd32:
            require(emu.reg_read(x86.UC_X86_REG_RCX) == 0x1580, "unexpected strap register read")
            ret(st["current"][13])
        elif pc == addr_alloc:
            size = emu.reg_read(x86.UC_X86_REG_RDI)
            require(0 < size <= 0x90000, f"unexpected alloc size {size:#x}")
            if size >= 0x80000:
                st["cpu_requests"].append(size)
                if st["current"][11] == len(st["cpu_requests"]):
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
    arg_regs = [x86.UC_X86_REG_RDI, x86.UC_X86_REG_RSI, x86.UC_X86_REG_RDX, x86.UC_X86_REG_RCX]

    def call(name: str, call_args: list[int]) -> None:
        for reg, value in zip(arg_regs, call_args, strict=False):
            uc.reg_write(reg, value)
        uc.reg_write(x86.UC_X86_REG_RSP, STACK + 0xFFE8)
        uc.reg_write(x86.UC_X86_REG_RBP, STACK + 0x8000)
        w64(STACK + 0xFFE8, STOP)
        uc.emu_start(address(name), STOP, count=3000000)
        require(uc.reg_read(x86.UC_X86_REG_RIP) == STOP, f"{name} did not reach STOP")

    base = [1, 0, 1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 1]
    specs = []
    for i, vals in (
        (0, [0, 1]),
        (1, [0, 1]),
        (2, [0, 1]),
        (3, [0, 1, 2, 0xA5]),
        (4, [0, 1]),
        (5, [0, 1]),
        (6, [0, 1]),
        (7, [0, 1]),
        (8, [0, 1]),
        (9, [0, 1]),
        (10, range(10)),
        (11, [1]),
        (12, [0, 1]),
        (13, [0, 1, 2, 3]),
    ):
        for v in vals:
            c = base.copy()
            c[i] = v
            specs.append(c)
    for kind in range(2, 10):
        for legacy in (0, 1):
            for force in (0, 1):
                c = base.copy()
                c[10] = kind
                c[5] = legacy
                c[6] = force
                specs.append(c)
    for kind in (0, 1):
        for p994 in (0, 1):
            for desc in (0, 1):
                c = base.copy()
                c[10] = kind
                c[4] = p994
                c[9] = desc
                specs.append(c)
    c = base.copy()
    c[10] = 7
    c[11] = 2
    specs.append(c)

    def u32(a: int) -> int:
        return int.from_bytes(uc.mem_read(a, 4), "little")

    rows = []
    for current in specs:
        st["current"] = current
        (
            pmupresent,
            existing,
            initialized,
            cached,
            p994,
            legacy,
            p991,
            v2c5,
            p92b,
            v2c7,
            kind,
            _fail,
            prelist,
            _strap,
        ) = current
        data = build_sample_rom_image(kind)
        uc.mem_write(DATA, bytes(0x70000))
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
        w32(DATA + 0xCEC, 0x1DB510DE)
        for off, val in ((0x994, p994), (0x90F, legacy), (0x991, p991), (0x92B, p92b), (0x929, cached)):
            uc.mem_write(DATA + off, bytes([val]))
        uc.mem_write(vbios + 0x2C5, bytes([v2c5]))
        uc.mem_write(vbios + 0x2C7, bytes([v2c7]))
        uc.mem_write(vbios + 0x1728, bytes([initialized]))
        w64(vbios + 0x2E8, DATA + 0x70000 if existing else 0)
        w32(vbios + 0x510, 0xAABBCCDD)
        w32(dcb + 0x17C, 0x11223344)
        if prelist:
            w64(vbios + 0xFD0, DATA + 0x60000)
            uc.mem_write(DATA + 0x60000, struct.pack("<IIIB3xQ", 0, 1024, 0, 0, 0))
        if data is not None:
            uc.mem_write(input_address, bytes(data))
        st["allocations"].clear()
        st["freed"].clear()
        st["cpu_requests"].clear()
        st["stage_status"].clear()
        st["next_allocation"] = DATA + 0x100000
        st["stop_kind"] = None
        st["prehook_calls"] = 0
        for reg, value in zip(
            arg_regs, [DATA, vbios, input_address if data is not None else 0, len(data) if data is not None else 0], strict=False
        ):
            uc.reg_write(reg, value)
        uc.reg_write(x86.UC_X86_REG_RSP, STACK + 0xFFE8)
        uc.reg_write(x86.UC_X86_REG_RBP, STACK + 0x8000)
        w64(STACK + 0xFFE8, STOP)
        try:
            uc.emu_start(address("_nv059933rm"), STOP, count=3000000)
        except Exception:
            print("failed", current, hex(uc.reg_read(x86.UC_X86_REG_RIP)))
            for pc in recent:
                print(hex(pc), function_starts[bisect_right(fn_addresses, pc) - 1])
            raise
        pc = uc.reg_read(x86.UC_X86_REG_RIP)
        require(st["stop_kind"] is not None or pc == STOP, f"unexpected stop {(current, hex(pc))}")
        frame = uc.reg_read(x86.UC_X86_REG_RBP)
        ptr = int.from_bytes(uc.mem_read(frame + 0x30, 8), "little") if pc != STOP else 0
        status = uc.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF if pc == STOP else None
        if pc == STOP:
            st["stop_kind"] = "owned" if existing else "status"
        active = len(data) if data is not None and len(data) > 0 and p994 == 0 and len(st["cpu_requests"]) > 0 and ptr else 0
        content = bytes(uc.mem_read(ptr, active)) if active else b""
        rows.append(
            {
                "spec": list(current),
                "decision": st["stop_kind"],
                "status": status,
                "bytes": active,
                "capacity": next((n for p, n in st["allocations"] if p == ptr), 0),
                "digest": fnv64(content),
                "stages": dict(st["stage_status"]),
                "diag": list(uc.mem_read(vbios + 0xFDC, 0x270)),
                "bit": u32(vbios + 0x2F8),
                "primary": u32(vbios + 0x510),
                "dcb": u32(dcb + 0x17C),
                "fd8": u32(vbios + 0xFD8),
                "gpu929": uc.mem_read(DATA + 0x929, 1)[0],
                "initialized": uc.mem_read(vbios + 0x1728, 1)[0],
                "visible": bool(int.from_bytes(uc.mem_read(vbios + 0x2E8, 8), "little")),
                "prehook_calls": st["prehook_calls"],
                "allocations": list(st["cpu_requests"]),
                "freed_cpu": sum(1 for p, n in st["allocations"] if n >= 0x80000 and p in st["freed"]),
                "fallback": bool(uc.mem_read(frame + 0x1B, 1)[0]) if st["stop_kind"] == "acpi" else False,
            }
        )

    codes = {"owned": 0, "selected": 1, "registry": 2, "gpuparse": 3, "cache": 4, "acpi": 5, "legacy": 6, "status": 7}
    lines = [
        "// Original full supplied-image prefix, paused only at unimplemented source leaves.",
        "const ACQUIRE_CASES: &[Case] = &[",
    ]
    for c in rows:
        padded_allocs = c["allocations"] + [0] * (2 - len(c["allocations"]))
        lines.append(
            f"Case {{ spec: {c['spec']}, decision: {codes[c['decision']]}, status: {c['status'] or 0}, "
            f"bytes: {c['bytes']}, capacity: {c['capacity']}, digest: {c['digest']}, "
            f"normalize: {c['stages'].get('normalize', 0xFFFFFFFF)}, "
            f"parse: {c['stages'].get('parse', 0xFFFFFFFF)}, "
            f"replacement: {c['stages'].get('replacement', 0xFFFFFFFF)}, "
            f"diagnostic: {c['diag'][0x26C]}, source: {c['diag'][0]}, bit: {c['bit']}, "
            f"primary: {c['primary']}, dcb: {c['dcb']}, fd8: {c['fd8']}, gpu929: {c['gpu929']}, "
            f"initialized: {c['initialized']}, visible: {str(c['visible']).lower()}, "
            f"prehook: {c['prehook_calls']}, alloc_count: {len(c['allocations'])}, "
            f"allocations: {padded_allocs}, fallback: {str(c['fallback']).lower()} }},"
        )
    lines.append("];")
    write_or_check_text(
        ROOT / "src/nvidia/src/gpu/rom_acquire_vectors.rs",
        "\n".join(lines) + "\n",
        args.check,
        "Rust supplied prefix vectors",
    )
    report = {
        "artifact_sha256": DIGEST,
        "functions": NAMES,
        "cases": len(rows),
        "rows": rows,
        "limits": [
            "Full original059933 prefix executes until actualselected-tail boundary or firstunimplementedOSsource leaf",
            "PureCPUallocation/copy/free/zero andlogs, NVOCidentity andbootregister1580 values supplied; actualsource decisions/parsers/HAL methods execute",
            "Allocator provideszeroedbacking fordeterministicownedbytes; no claimoriginaluninitializedpadding is defined",
            "No physicalGPU/nativecalls",
        ],
    }
    write_or_check_json(
        ROOT / "reports/gpu-pf-rom-supplied-oracle.json",
        report,
        args.check,
        "PF ROM supplied JSON report",
    )
    print(len(rows), "original supplied-image prefix cases")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
