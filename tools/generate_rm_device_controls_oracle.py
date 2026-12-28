#!/usr/bin/env python3
"""Exact 580 Device cuInit control instructions in isolated RAM, no GPU/native calls."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import struct
import sys

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from _gr_rm_oracle_elf import (
    DIGEST,
    ROOT,
    discover_rm_object,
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
NAMES = ["_nv022229rm", "_nv013913rm", "_nv039407rm", "_nv022202rm", "_nv030463rm", "_nv046884rm"]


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


def _fnv64(data: bytes) -> int:
    result = 0xCBF29CE484222325
    for byte in data:
        result = ((result ^ byte) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return result


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    unicorn, x86 = require_unicorn()

    rm_object = discover_rm_object(args.rm_object)
    parsed = parse_elf64_rm_object(rm_object)
    symbols = parsed["symbols"]
    syms = parsed["defined"]
    text = bytearray(parsed["section_bytes"](".text"))
    rodata = parsed["section_bytes"](".rodata")
    tx = parsed["section_index"](".text")
    rd = parsed["section_index"](".rodata")
    bs = parsed["section_index"](".bss")
    spans = [(syms[n]["st_value"], syms[n]["st_size"]) for n in NAMES]

    for off, sym_idx, r_type, addend in parsed["iter_relocations"](".rela.text"):
        if not any(a <= off < a + size for a, size in spans):
            continue
        sym = symbols[sym_idx]
        require(sym["st_shndx"] in (tx, rd, bs), f"unsupported section {(sym['name'], sym['st_shndx'])}")
        value = {tx: TEXT, rd: RODATA, bs: BSS}[sym["st_shndx"]] + sym["st_value"] + addend
        if r_type == 2:
            value -= TEXT + off
        else:
            require(r_type == 11, f"unsupported relocation type {r_type}")
        struct.pack_into("<i", text, off, value)

    uc = unicorn.Uc(unicorn.UC_ARCH_X86, unicorn.UC_MODE_64)
    uc.mem_map(TEXT, (len(text) + 4095) & ~4095)
    uc.mem_write(TEXT, bytes(text))
    uc.mem_map(RODATA, (len(rodata) + 4095) & ~4095)
    uc.mem_write(RODATA, rodata)
    uc.mem_map(DATA, 0x100000)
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
        rip = int.from_bytes(uc.mem_read(rsp, 8), "little")
        uc.reg_write(x86.UC_X86_REG_RAX, value)
        uc.reg_write(x86.UC_X86_REG_RSP, rsp + 8)
        uc.reg_write(x86.UC_X86_REG_RIP, rip)

    logs = {address(n) for n in ("_nv047869rm", "_nv047868rm", "_nv046745rm")}
    addr_alloc = address("_nv052687rm")
    addr_free = address("_nv052701rm")
    addr_query = address("_nv049788rm")
    addr_api = address("_nv054248rm")
    addr_noop = {address("_nv031390rm"), address("_nv031478rm")}
    addr_memset = address("_nv052705rm")
    addr_memcpy = address("_nv052695rm")

    st = {
        "api": 1,
        "allocs": [],
        "frees": [],
        "queries": [],
        "fail_alloc": 0,
        "query_text": b"",
        "query_status": 0,
    }

    def hook(emu, pc, _size, _user):
        if pc == addr_alloc:
            st["allocs"].append(emu.reg_read(x86.UC_X86_REG_RDI))
            ret(0 if len(st["allocs"]) == st["fail_alloc"] else DATA + 0x60000 + (len(st["allocs"]) - 1) * 0x1000)
        elif pc == addr_free:
            st["frees"].append(emu.reg_read(x86.UC_X86_REG_RDI))
            ret(0)
        elif pc == addr_query:
            st["queries"].append(emu.reg_read(x86.UC_X86_REG_RCX))
            dest = emu.reg_read(x86.UC_X86_REG_RDX)
            emu.mem_write(dest, st["query_text"] + b"\0")
            ret(st["query_status"])
        elif pc == addr_api:
            ret(int(st["api"]))
        elif pc in logs or pc in addr_noop:
            ret(0)
        elif pc == addr_memset:
            emu.mem_write(
                emu.reg_read(x86.UC_X86_REG_RDI),
                bytes([emu.reg_read(x86.UC_X86_REG_RSI) & 255]) * emu.reg_read(x86.UC_X86_REG_RDX),
            )
            ret(0)
        elif pc == addr_memcpy:
            dest = emu.reg_read(x86.UC_X86_REG_RDI)
            emu.mem_write(
                dest,
                bytes(emu.mem_read(emu.reg_read(x86.UC_X86_REG_RDX), emu.reg_read(x86.UC_X86_REG_RCX))),
            )
            ret(dest)

    uc.hook_add(unicorn.UC_HOOK_CODE, hook)

    arg_regs = [x86.UC_X86_REG_RDI, x86.UC_X86_REG_RSI, x86.UC_X86_REG_RDX, x86.UC_X86_REG_RCX]

    def call(name: str, params: list[int]) -> int:
        for reg_id, value in zip(arg_regs, params, strict=False):
            uc.reg_write(reg_id, value)
        uc.reg_write(x86.UC_X86_REG_RSP, STACK + 0xFFE8)
        uc.reg_write(x86.UC_X86_REG_RBP, STACK + 0x8000)
        w64(STACK + 0xFFE8, STOP)
        uc.emu_start(address(name), STOP, count=2000000)
        require(uc.reg_read(x86.UC_X86_REG_RIP) == STOP, f"{name} did not reach STOP")
        return uc.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF

    device = DATA + 0x10000
    gpu_res = DATA + 0x11000
    output = DATA + 0x12000
    bus = DATA + 0x13000
    sys_addr = DATA + 0x14000
    cl = DATA + 0x15000
    rows_at = DATA + 0x40000
    supp_at = DATA + 0x50000

    hosts = []
    for present in (0, 1):
        for coherent in (0, 1):
            for vendor in (0, 0x10DE, 0x8086):
                for chip in (0x7FF, 0x800, 0x807, 0x808, 0xFFFF):
                    for br04 in (0, 1):
                        uc.mem_write(DATA, bytes(0x70000))
                        w64(BSS + syms["_nv029075rm"]["st_value"], sys_addr)
                        w64(sys_addr + 0x208, cl)
                        w64(device + 0x128, gpu_res)
                        w64(gpu_res + 0xE0, DATA)
                        w32(DATA + 0xCAC, 32)
                        w64(DATA + 0x1F80, bus if present else 0)
                        uc.mem_write(cl + 0x6A, bytes([coherent]))
                        uc.mem_write(cl + 0xA8, struct.pack("<HH", chip, vendor))
                        uc.mem_write(DATA + 0x93F, bytes([br04]))
                        uc.mem_write(output, b"\xa5\x5a\xff")
                        status = call("_nv022229rm", [device, output])
                        hosts.append(
                            {
                                "spec": [present, coherent, vendor, chip, br04],
                                "status": status,
                                "out": list(uc.mem_read(output, 3)),
                            }
                        )

    classes = []
    for count in (0, 1, 2, 10, 200, 201, 240):
        for pattern in (0, 1, 2):
            for suppressed in (0, 1, 2):
                for api in (0, 1):
                    st["api"] = api
                    rows = [
                        [
                            (i + 1 if pattern == 0 else i // 2 + 1 if pattern == 1 else i % 7),
                            i % 5,
                        ]
                        for i in range(count)
                    ]
                    ids = [[], [1, 3, 5], [0, 2, 4, 6]][suppressed]
                    uc.mem_write(DATA, bytes(0x70000))
                    w64(device + 0x128, gpu_res)
                    w64(gpu_res + 0xE0, DATA)
                    w64(DATA + 0xDC8, rows_at)
                    w32(DATA + 0xDD8, count)
                    uc.mem_write(DATA + 0xDDC, b"\x01")
                    w64(DATA + 0xDD0, supp_at if ids else 0)
                    uc.mem_write(supp_at, struct.pack("<" + "I" * (len(ids) + 1), len(ids) + 1, *ids))
                    if rows:
                        uc.mem_write(rows_at, b"".join(struct.pack("<II", *row) for row in rows))
                    uc.mem_write(output, bytes([0xA5]) * 804)
                    status = call("_nv022202rm", [device, output])
                    data = bytes(uc.mem_read(output, 804))
                    classes.append(
                        {
                            "spec": [count, pattern, suppressed, api],
                            "status": status,
                            "count": int.from_bytes(data[:4], "little"),
                            "digest": _fnv64(data),
                        }
                    )

    caches = []
    for text_value in (
        b"",
        b"2080",
        b"0x2080",
        b"  c36f, 2080 ",
        b"xyz",
        b"fffffffff;1",
        b"80 80 2080",
        b"!A!B!C!",
        b"1" * 255,
        b"1 " * 127 + b"!",
    ):
        for query_status in (0, 0xFFFF, 0x56):
            for fail_alloc in (0, 1, 2):
                uc.mem_write(DATA, bytes(0x70000))
                w64(device + 0x128, gpu_res)
                w64(gpu_res + 0xE0, DATA)
                w64(DATA + 0xDC8, rows_at)
                w32(DATA + 0xDD8, 0)
                st["query_text"] = text_value
                st["query_status"] = query_status
                st["fail_alloc"] = fail_alloc
                st["allocs"] = []
                st["frees"] = []
                st["queries"] = []
                st["api"] = 1
                uc.mem_write(output, bytes([0xA5]) * 804)
                status = call("_nv022202rm", [device, output])
                ptr = int.from_bytes(uc.mem_read(DATA + 0xDD0, 8), "little")
                values = []
                if ptr:
                    cnt = int.from_bytes(uc.mem_read(ptr, 4), "little")
                    require(1 <= cnt <= 129, f"unexpected cached suppression count {cnt}")
                    values = list(struct.unpack("<" + "I" * (cnt - 1), uc.mem_read(ptr + 4, (cnt - 1) * 4)))
                first_allocs = st["allocs"].copy()
                first_queries = len(st["queries"])
                status2 = call("_nv022202rm", [device, output])
                require(
                    status == status2
                    and st["allocs"] == first_allocs
                    and len(st["queries"]) == first_queries,
                    "cached registry lookup was not idempotent",
                )
                caches.append(
                    {
                        "text": text_value.decode(),
                        "query_status": query_status,
                        "fail_alloc": fail_alloc,
                        "status": status,
                        "initialized": uc.mem_read(DATA + 0xDDC, 1)[0],
                        "values": values,
                        "allocs": st["allocs"].copy(),
                        "free_count": len(st["frees"]),
                        "queries": len(st["queries"]),
                    }
                )

    lines = [
        "// Actual580 022229/013913/039407 and022202/030463 cached-registry execution.",
        "const HOST_CASES: &[HostCase] = &[",
    ]
    for c in hosts:
        lines.append(
            f"HostCase {{ spec: {c['spec']}, status: {c['status']}, out: {c['out']} }},"
        )
    lines += ["];", "const CLASS_CASES: &[ClassCase] = &["]
    for c in classes:
        lines.append(
            f"ClassCase {{ spec: {c['spec']}, status: {c['status']}, count: {c['count']}, digest: {c['digest']} }},"
        )
    lines += ["];", "const CACHE_CASES: &[CacheCase] = &["]
    for c in caches:
        lines.append(
            f"CacheCase {{ text: {json.dumps(c['text'])}, query_status: {c['query_status']}, "
            f"fail_alloc: {c['fail_alloc']}, values: &{c['values']}, allocations: &{c['allocs']}, "
            f"frees: {c['free_count']}, queries: {c['queries']} }},"
        )
    lines.append("];")
    generated = "\n".join(lines) + "\n"

    write_or_check_text(
        ROOT / "src/nvidia/kernel/rm_device_control_vectors.rs",
        generated,
        args.check,
        "Rust Device control vectors",
    )
    report = {
        "artifact_sha256": DIGEST,
        "functions": NAMES,
        "host_cases": len(hosts),
        "class_cases": len(classes),
        "hosts": hosts,
        "classes": classes,
        "cache_cases": len(caches),
        "caches": caches,
        "limits": [
            "Isolated original instructions, no physical/native calls",
            "Original uncached suppression algorithm/parser execute; allocation and registry-result services are narrowly scripted, never hardware",
            "RM API lock predicate and single-member serialization/logs are narrow intercepted services; no captured class/cap constants",
        ],
    }
    write_or_check_json(
        ROOT / "reports/rm-device-controls-oracle.json",
        report,
        args.check,
        "RM device controls JSON report",
    )
    print(len(hosts), "hostcaps and", len(classes), "classlist original cases")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
