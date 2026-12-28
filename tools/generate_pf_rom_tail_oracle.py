#!/usr/bin/env python3
"""Original selected-candidate constructor tail and descriptor sizing in isolated RAM."""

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
    "_nv049860rm",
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
    uc.mem_map(DATA, 0x400000)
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
    method = DATA + 0x40000
    temporary = DATA + 0x100000
    descriptor = DATA + 0x150000
    target = DATA + 0x160000

    stage_pcs = {
        address(n): n
        for n in (
            "_nv060125rm",
            "_nv016399rm",
            "_nv000892rm",
            "_nv059879rm",
            "_nv000893rm",
            "_nv059989rm",
            "_nv059881rm",
            "_nv059886rm",
        )
    }
    log_pcs = {
        address(n)
        for n in ("_nv047869rm", "_nv047868rm", "_nv046745rm", "_nv046747rm", "_nv046744rm")
    }
    addr_cache_add = address("_nv059881rm")
    addr_reg_write = address("_nv049860rm")
    addr_alloc = address("_nv052687rm")
    addr_free = address("_nv052701rm")
    addr_memcpy = address("_nv052695rm")
    addr_memset = address("_nv052705rm")
    addr_gpu_ret = (address("_nv049086rm"), address("_nv005245rm"))
    addr_lock = address("_nv052743rm")
    addr_unlock = address("_nv052747rm")
    addr_fw_create = address("_nv043694rm")
    addr_fw_alloc = address("_nv043691rm")
    addr_fw_map = address("_nv043741rm")
    addr_fw_unmap = address("_nv043775rm")
    addr_fw_free = address("_nv043704rm")
    addr_fw_destroy = address("_nv043699rm")
    parse_pc = TEXT + (0x63CD795 - 0x616F810)
    norm_pc = TEXT + (0x63CD7A5 - 0x616F810)
    xform_pc = TEXT + (0x63CD81A - 0x616F810)
    dcb_pc = TEXT + (0x63CDB33 - 0x616F810)

    st = {
        "allocated": [],
        "next_allocation": 0,
        "freed": [],
        "stages": [],
        "registry": [],
        "statuses": {},
        "fwtrace": [],
        "cache_active": False,
        "cachefail": False,
        "fwfail": 0,
        "fwsize": 0,
        "cachelocked": False,
    }

    def hook(emu, pc, _size, _user):
        if pc == STOP + 0x100:
            emu.reg_write(x86.UC_X86_REG_RIP, emu.reg_read(x86.UC_X86_REG_RAX))
        elif pc in stage_pcs:
            st["stages"].append(stage_pcs[pc])
            if pc == addr_cache_add:
                st["cache_active"] = True
        elif pc == parse_pc:
            st["statuses"]["parse"] = emu.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF
        elif pc == norm_pc:
            st["statuses"]["normalize"] = emu.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF
        elif pc == xform_pc:
            st["statuses"]["transform"] = emu.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF
        elif pc == dcb_pc:
            st["statuses"]["dcb"] = emu.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF
        elif pc == addr_reg_write:
            count = emu.reg_read(x86.UC_X86_REG_RCX)
            st["registry"].append(list(emu.mem_read(emu.reg_read(x86.UC_X86_REG_RDX), count)))
        elif pc == addr_alloc:
            if st["cache_active"] and st["cachefail"]:
                ret(0)
                return
            count = emu.reg_read(x86.UC_X86_REG_RDI)
            require(count <= 4096, f"unexpected tail alloc size {count}")
            value = DATA + 0x200000 + st["next_allocation"] * 8192
            st["next_allocation"] += 1
            st["allocated"].append(value)
            emu.mem_write(value, bytes(8192))
            ret(value)
        elif pc == addr_free:
            st["freed"].append(emu.reg_read(x86.UC_X86_REG_RDI))
            ret(0)
        elif pc == addr_memcpy:
            count = emu.reg_read(x86.UC_X86_REG_RCX)
            dst = emu.reg_read(x86.UC_X86_REG_RDI)
            emu.mem_write(dst, bytes(emu.mem_read(emu.reg_read(x86.UC_X86_REG_RDX), count)))
            ret(dst)
        elif pc == addr_memset:
            dst = emu.reg_read(x86.UC_X86_REG_RDI)
            emu.mem_write(
                dst, bytes([emu.reg_read(x86.UC_X86_REG_RSI) & 255]) * emu.reg_read(x86.UC_X86_REG_RDX)
            )
            ret(dst)
        elif pc in addr_gpu_ret:
            ret(DATA)
        elif pc in log_pcs:
            ret(0)
        elif pc == addr_lock:
            require(not st["cachelocked"], "recursive cache lock")
            st["cachelocked"] = True
            ret(0)
        elif pc == addr_unlock:
            require(st["cachelocked"], "unlock without cache lock")
            st["cachelocked"] = False
            ret(0)
        elif pc == addr_fw_create:
            st["fwtrace"].append(1)
            st["fwsize"] = emu.reg_read(x86.UC_X86_REG_RDX)
            if st["fwfail"] == 1:
                ret(0x51)
            else:
                w64(emu.reg_read(x86.UC_X86_REG_RDI), descriptor)
                ret(0)
        elif pc == addr_fw_alloc:
            st["fwtrace"].append(2)
            require(
                int.from_bytes(emu.mem_read(descriptor + 0xA0, 4), "little") == 61,
                "unexpected descriptor tag in tail",
            )
            ret(0x51 if st["fwfail"] == 2 else 0)
        elif pc == addr_fw_map:
            st["fwtrace"].append(3)
            if st["fwfail"] == 3:
                ret(0x1F)
            else:
                w64(emu.reg_read(x86.UC_X86_REG_R9), target)
                rsp = emu.reg_read(x86.UC_X86_REG_RSP)
                w64(int.from_bytes(emu.mem_read(rsp + 8, 8), "little"), 0x1234)
                ret(0)
        elif pc == addr_fw_unmap:
            st["fwtrace"].append(5)
            ret(0)
        elif pc == addr_fw_free:
            st["fwtrace"].append(6)
            ret(0)
        elif pc == addr_fw_destroy:
            st["fwtrace"].append(7)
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

    def image(spec: list[int]) -> bytearray:
        bit, _existing, patch, good, *_rest = spec
        data = bytearray(4096)
        struct.pack_into("<H", data, 0, 0xAA55)
        data[2] = 2
        struct.pack_into("<H", data, 0x18, 0x40)
        struct.pack_into("<II", data, 0x40, 0x52494350, 0x1DB510DE)
        data[0x4F] = 3
        struct.pack_into("<H", data, 0x50, 4)
        data[0x55] = 0x80
        if bit:
            data[128:140] = bytes([0xFF, 0xB8, 0x42, 0x49, 0x54, 0, 0, 0, 12, 8, 2, 0])
            data[139] = (-sum(data[128:139])) & 255
            struct.pack_into("<BBHI", data, 140, ord("B"), 2 if patch else 1, 28, 256)
            struct.pack_into("<BBHI", data, 148, ord("i"), 1, 11, 384)
            struct.pack_into("<I", data, 256, 0x12340001)
            struct.pack_into("<I", data, 384, 0x12340002)
        struct.pack_into("<H", data, 0x36, 0x1A0)
        data[0x1A0:0x1A4] = bytes([0x40, 23, 5, 8])
        struct.pack_into("<I", data, 0x1A6, 0x4EDCBDCB)
        if patch:
            struct.pack_into("<H", data, 282, 1024)
            data[1024:1040] = bytes([1, 2, 3, 4, 5, 6, 7, 8]) + struct.pack("<II", 0xAABBCCDD, 0x12345678)
            data[1040:1046] = bytes([1, 13, 0, 1, 3, 0])
            struct.pack_into("<IIBHBBB", data, 1046, 0, 5, 2, 0, 0, 0, 0)
            data[1060:1065] = bytes([32, 3, 0xDE, 0xAD, 0xBE])
        if patch == 2:
            struct.pack_into("<I", data, 0x1A6, 0x12345678)
        if patch == 3:
            struct.pack_into("<I", data, 384, 0x99990002)
        if bit == 2:
            struct.pack_into("<H", data, 0, 0x1234)
        data[2048:2052] = bytes([0xAB, 0xCD, 0xEF, 0x12])
        data[2047] = (-sum(data[:2047]) + (0 if good else 1)) & 255
        return data

    base = [1, 0, 0, 1, 0, 1, 7, 0, 0, 0, 0, 0, 2048]
    specs = [base.copy()]
    for i, vals in (
        (0, [0, 2]),
        (1, [128, 99]),
        (2, [1, 2, 3]),
        (3, [0]),
        (4, [1]),
        (5, [0]),
        (6, [0, 9]),
        (7, [1]),
        (8, [1, 2, 3]),
        (9, [32]),
        (10, [0x10, 0x20, 0x30]),
        (11, [1]),
        (12, [2049, 2050, 2051]),
    ):
        for v in vals:
            c = base.copy()
            c[i] = v
            specs.append(c)
    for fw in (0, 1, 2, 3):
        c = base.copy()
        c[2] = 1
        c[8] = fw
        specs.append(c)

    def u32(a: int) -> int:
        return int.from_bytes(uc.mem_read(a, 4), "little")

    rows = []
    for spec in specs:
        data = image(spec)
        uc.mem_write(DATA, bytes(0x400000))
        uc.mem_write(BSS, bytes(0x10000))
        w64(BSS + 0x8898, 1)
        st["allocated"].clear()
        st["next_allocation"] = 0
        st["freed"].clear()
        st["stages"].clear()
        st["registry"].clear()
        st["statuses"].clear()
        st["fwtrace"].clear()
        st["cache_active"] = False
        st["cachefail"] = False
        st["fwfail"] = 0
        for owner in range(1, spec[9] + 1):
            w64(DATA + 0x100, 0)
            uc.mem_write(DATA + 0x200, bytes(8))
            call("_nv059881rm", [DATA + 0x100, DATA + 0x200, 8, 0, owner])
        uc.mem_write(temporary, bytes(data))
        w64(DATA + 0x20C8, vbios)
        w64(DATA + 0x20D0, dcb)
        w32(DATA + 0xCEC, 0x1DB510DE)
        w64(DATA + 0xD70, 999)
        w32(DATA + 0x530C, spec[10])
        uc.mem_write(DATA + 0x92B, bytes([spec[4]]))
        uc.mem_write(DATA + 0x994, bytes([spec[5]]))
        w64(vbios + 0x118, address("_nv059939rm"))
        w64(vbios + 0x168, address("_nv060195rm"))
        w64(vbios + 0x260, address("_nv059886rm"))
        w32(vbios + 0x2F8, spec[1])
        uc.mem_write(vbios + 0x1248, b"\x34")
        w32(vbios + 0x510, 0xAABBCCDD)
        w32(dcb + 0x17C, 0x11223344)
        w64(dcb + 0xF8, dcb)
        uc.mem_write(method + 0x10, struct.pack("<H", 35))
        uc.mem_write(method + 0x110, struct.pack("<H", 2))
        call("_nv005958rm", [dcb, method])
        call("_nv005815rm", [dcb, method + 0x100, method])
        if spec[11]:
            w64(vbios + 0xFD0, DATA + 0x50000)
            uc.mem_write(DATA + 0x50000, struct.pack("<IIIB3xQ", 0, 512, 0, 0, 0))
        st["allocated"].clear()
        st["freed"].clear()
        st["stages"].clear()
        st["registry"].clear()
        st["statuses"].clear()
        st["fwtrace"].clear()
        st["cache_active"] = False
        st["cachefail"] = bool(spec[7])
        st["fwfail"] = spec[8]
        frame = STACK + 0x8000
        w64(frame + 0x30, temporary)
        w32(frame + 0x1C, spec[12])
        w64(frame + 0x10, vbios + 0xFDC)
        uc.mem_write(vbios + 0xFDC, bytes([spec[6]]))
        uc.reg_write(x86.UC_X86_REG_RBP, frame)
        uc.reg_write(x86.UC_X86_REG_RSP, STACK + 0xF000)
        for i in range(5):
            w64(STACK + 0xF000 + i * 8, 0)
        w64(STACK + 0xF028, STOP)
        uc.reg_write(x86.UC_X86_REG_R12, DATA)
        uc.reg_write(x86.UC_X86_REG_R13, vbios)
        try:
            uc.emu_start(TEXT + (0x63CD770 - 0x616F810), STOP, count=3000000)
        except Exception:
            print("failed", spec, hex(uc.reg_read(x86.UC_X86_REG_RIP)))
            raise
        require(uc.reg_read(x86.UC_X86_REG_RIP) == STOP, f"tail did not reach STOP for {spec}")
        ptr = int.from_bytes(uc.mem_read(vbios + 0x2E8, 8), "little")
        count = u32(BSS + 0x8BA0)
        pub = ptr not in (0, temporary)
        fwptr = int.from_bytes(uc.mem_read(vbios + 0x1720, 8), "little")
        rows.append(
            {
                "spec": spec,
                "status": uc.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF,
                "declared": u32(vbios + 0x2F0),
                "bit": u32(vbios + 0x2F8),
                "primary": u32(vbios + 0x510),
                "dcb": u32(dcb + 0x17C),
                "fd8": u32(vbios + 0xFD8),
                "diagnostic": uc.mem_read(vbios + 0x1248, 1)[0],
                "checksum": u32(vbios + 0x2F4),
                "size": u32(vbios + 0x124C),
                "primary_size": u32(vbios + 0x1250),
                "digest": fnv64(bytes(uc.mem_read(temporary, 4096))),
                "published": pub,
                "cache_count": count,
                "cache_owners": u32(BSS + 0x8DA8),
                "fw": bool(fwptr),
                "fw_digest": fnv64(bytes(uc.mem_read(target, u32(vbios + 0x2F0)))) if fwptr else 0,
                "statuses": dict(st["statuses"]),
                "registry_count": len(st["registry"]),
                "registry_digest": fnv64(bytes(st["registry"][0])) if st["registry"] else 0,
                "freed_temp": temporary in st["freed"],
                "stages": list(st["stages"]),
                "fwtrace": list(st["fwtrace"]),
            }
        )

    require(all(c["freed_temp"] for c in rows), "temporary candidate buffer leaked")
    lines = [
        "// Actual original selected-candidate constructor tail and transitive CPU algorithms.",
        "const TAIL_CASES: &[Case] = &[",
    ]
    for c in rows:
        lines.append(
            f"Case {{ spec: {c['spec']}, status: {c['status']}, declared: {c['declared']}, "
            f"bit: {c['bit']}, primary: {c['primary']}, dcb: {c['dcb']}, fd8: {c['fd8']}, "
            f"diagnostic: {c['diagnostic']}, checksum: {c['checksum']}, size: {c['size']}, "
            f"primary_size: {c['primary_size']}, digest: {c['digest']}, "
            f"published: {str(c['published']).lower()}, cache_count: {c['cache_count']}, "
            f"cache_owners: {c['cache_owners']}, fw: {str(c['fw']).lower()}, "
            f"fw_digest: {c['fw_digest']}, parse: {c['statuses'].get('parse', 0xFFFFFFFF)}, "
            f"normalized: {c['statuses'].get('normalize', 0xFFFFFFFF)}, "
            f"transform: {c['statuses'].get('transform', 0xFFFFFFFF)}, "
            f"dcb_status: {c['statuses'].get('dcb', 0xFFFFFFFF)}, "
            f"registry_count: {c['registry_count']}, registry_digest: {c['registry_digest']} }},"
        )
    lines.append("];")
    vector_path = ROOT / "src/nvidia/src/gpu/rom_tail_vectors.rs"
    write_or_check_text(
        vector_path, "\n".join(lines) + "\n", args.check, "PF ROM tail Rust vectors"
    )
    report = {
        "artifact_sha256": DIGEST,
        "functions": NAMES,
        "cases": len(rows),
        "rows": rows,
        "limits": [
            "Source-selection prefix not executed; enters exact original063cd770 with owned temporary and frame contract",
            "Pure memory allocation/copy/free/zero, cache serialization, registry call-argument observation with actual LinuxNV56 leaf execution and NVOC ancestor identity intercepted",
            "Actual original parser/BIT/transform/DCB binding/cache/global BSS/FW wrapper execute; FW descriptor narrow OS leaves supplied",
            "No native/physicalGPU execution",
        ],
    }
    write_or_check_json(
        ROOT / "reports/gpu-pf-rom-tail-oracle.json",
        report,
        args.check,
        "PF ROM tail JSON report",
    )
    print(len(rows), "whole selected-candidate tail cases")
    if args.check:
        print("Rust vectors match:", vector_path.relative_to(ROOT))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
