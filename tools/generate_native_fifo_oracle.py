#!/usr/bin/env python3
"""Selected original 580 whole 028300 RAMFC instructions, CPU RAM only."""

from __future__ import annotations

import argparse
from pathlib import Path
import struct
import sys

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from _fifo_oracle_elf import (
    DIGEST,
    ROOT,
    discover_rm_object,
    link_selected_text,
    parse_elf64_rm_object,
    require,
    require_unicorn,
    write_or_check_json,
    write_or_check_text,
)

TEXT = 0x10000000
RO = 0x18000000
DATA = 0x30000000
STACK = 0x40000000
STUB = 0x50000000
STOP = 0x60000000

NAMES = [
    "_nv028300rm",
    "_nv028351rm",
    "_nv046870rm",
    "_nv027933rm",
    "_nv028012rm",
    "_nv028001rm",
    "_nv028010rm",
    "_nv028020rm",
    "_nv027984rm",
    "_nv028157rm",
    "_nv046872rm",
    "_nv028021rm",
    "_nv027994rm",
    "_nv027974rm",
    "_nv028017rm",
    "_nv027965rm",
    "_nv027999rm",
    "_nv027931rm",
    "_nv028023rm",
    "_nv027989rm",
    "_nv028007rm",
    "_nv027997rm",
    "_nv027986rm",
    "_nv027968rm",
    "_nv028292rm",
    "_nv028203rm",
    "_nv027684rm",
    "_nv027749rm",
    "_nv005912rm",
    "_nv040207rm",
    "_nv040204rm",
    "_nv040437rm",
    "_nv040265rm",
    "_nv005970rm",
    "_nv005971rm",
    "_nv005972rm",
    "_nv027830rm",
]


def _fnv64(data: bytes) -> int:
    x = 0xCBF29CE484222325
    for b in data:
        x = ((x ^ b) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return x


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
    text, ro, external = link_selected_text(
        parsed, NAMES, text_base=TEXT, ro_base=RO, stub_base=STUB
    )

    u = unicorn.Uc(unicorn.UC_ARCH_X86, unicorn.UC_MODE_64)
    for addr, size in (
        (TEXT, len(text)),
        (RO, len(ro)),
        (DATA, 0x50000),
        (STACK, 0x10000),
        (STUB, 4096),
        (STOP, 4096),
    ):
        u.mem_map(addr, (size + 4095) & ~4095)
    u.mem_write(TEXT, bytes(text))
    u.mem_write(RO, ro)

    def address(n: str) -> int:
        return TEXT + syms[n]["st_value"]

    def w32(a: int, v: int) -> None:
        u.mem_write(a, struct.pack("<I", v))

    def w64(a: int, v: int) -> None:
        u.mem_write(a, struct.pack("<Q", v))

    def ret(v: int) -> None:
        rsp = u.reg_read(x86.UC_X86_REG_RSP)
        rip = int.from_bytes(u.mem_read(rsp, 8), "little")
        u.reg_write(x86.UC_X86_REG_RSP, rsp + 8)
        u.reg_write(x86.UC_X86_REG_RAX, v)
        u.reg_write(x86.UC_X86_REG_RIP, rip)

    gpu = DATA
    fifo = DATA + 0x10000
    channel = DATA + 0x12000
    resource = DATA + 0x14000
    group = DATA + 0x16000
    bus = DATA + 0x18000
    kfifo = DATA + 0x1A000
    image = DATA + 0x20000
    graphics = DATA + 0x24000
    methods = DATA + 0x26000

    logs = {address(n) for n in ("_nv047869rm", "_nv046745rm", "_nv046747rm")}
    inverse = {v: k for k, v in external.items()}
    st = {
        "events": [],
        "writes": [],
        "timeslice": 0,
        "engine": 0,
        "flush": 0,
        "dma_address": 0,
        "aperture": 0,
        "raw_ccsr": 0,
    }

    addr_31390 = address("_nv031390rm")
    addr_memset = address("_nv052705rm")
    addr_timeslice = address("_nv027715rm")
    addr_kfifo = address("_nv030608rm")
    addr_noops = {
        address("_nv052743rm"),
        address("_nv052747rm"),
        address("_nv043745rm"),
        address("_nv040361rm"),
        address("_nv031448rm"),
    }
    addr_40209 = address("_nv040209rm")
    addr_43721 = address("_nv043721rm")
    addr_40815 = address("_nv040815rm")
    addr_gpu_ret = {address("_nv005245rm"), address("_nv049086rm")}
    addr_40349 = address("_nv040349rm")
    addr_rd32 = address("_nv053907rm")
    addr_wr32 = address("_nv053912rm")

    def hook(_emu, pc, _size, _user):
        if pc in inverse:
            name = inverse[pc]
            require(name.startswith("__x86_indirect_thunk_"), f"unexpected external {name}")
            reg_id = getattr(x86, "UC_X86_REG_" + name.rsplit("_", 1)[-1].upper())
            u.reg_write(x86.UC_X86_REG_RIP, u.reg_read(reg_id))
        elif pc in logs or pc == addr_31390 or pc in addr_noops:
            ret(0)
        elif pc == addr_memset:
            u.mem_write(
                u.reg_read(x86.UC_X86_REG_RDI),
                bytes([u.reg_read(x86.UC_X86_REG_RSI) & 255]) * u.reg_read(x86.UC_X86_REG_RDX),
            )
            ret(0)
        elif pc == addr_timeslice:
            st["events"].append(0)
            ret(st["timeslice"])
        elif pc == addr_kfifo:
            ret(kfifo)
        elif pc == STUB + 0x10:
            st["events"].append(1)
            ret(st["engine"])
        elif pc == STUB + 0x20:
            st["events"].append(2)
            ret(st["flush"])
        elif pc == addr_40209:
            w64(u.reg_read(x86.UC_X86_REG_R8), DATA + 0x28000)
            ret(0)
        elif pc == addr_43721:
            ret(st["dma_address"])
        elif pc == addr_40815:
            ret(st["aperture"])
        elif pc in addr_gpu_ret:
            ret(gpu)
        elif pc == addr_40349:
            w32(u.reg_read(x86.UC_X86_REG_RDX), 9)
            ret(0)
        elif pc == addr_rd32:
            ret(st["raw_ccsr"])
        elif pc == addr_wr32:
            st["writes"].append([u.reg_read(x86.UC_X86_REG_RCX), u.reg_read(x86.UC_X86_REG_R8) & 0xFFFFFFFF])
            ret(0)

    u.hook_add(unicorn.UC_HOOK_CODE, hook)

    zero_regs = [
        x86.UC_X86_REG_RAX,
        x86.UC_X86_REG_RBX,
        x86.UC_X86_REG_RCX,
        x86.UC_X86_REG_RDX,
        x86.UC_X86_REG_RSI,
        x86.UC_X86_REG_RDI,
        x86.UC_X86_REG_R8,
        x86.UC_X86_REG_R9,
        x86.UC_X86_REG_R12,
        x86.UC_X86_REG_R13,
        x86.UC_X86_REG_R14,
        x86.UC_X86_REG_R15,
    ]
    arg_regs = [
        x86.UC_X86_REG_RDI,
        x86.UC_X86_REG_RSI,
        x86.UC_X86_REG_RDX,
        x86.UC_X86_REG_RCX,
        x86.UC_X86_REG_R8,
        x86.UC_X86_REG_R9,
    ]

    def call(name: str, args: list[int]) -> int:
        for reg in zero_regs:
            u.reg_write(reg, 0)
        for reg, v in zip(arg_regs, args, strict=False):
            u.reg_write(reg, v)
        u.mem_write(STACK + 0xFF00, bytes(128))
        w64(STACK + 0xFF00, STOP)
        u.reg_write(x86.UC_X86_REG_RSP, STACK + 0xFF00)
        u.reg_write(x86.UC_X86_REG_RBP, STACK + 0x8000)
        u.emu_start(address(name), STOP, count=100000)
        require(u.reg_read(x86.UC_X86_REG_RIP) == STOP, f"{name} did not reach STOP")
        return u.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF

    slots = {
        0x450: "_nv028351rm",
        0x430: "_nv028012rm",
        0x458: "_nv028001rm",
        0x468: "_nv028010rm",
        0x438: "_nv028020rm",
        0x440: "_nv027984rm",
        0x528: "_nv028021rm",
        0x448: "_nv027994rm",
        0x460: "_nv027974rm",
        0x530: "_nv028017rm",
        0x560: "_nv027965rm",
        0x590: "_nv027999rm",
        0x598: "_nv027931rm",
        0x5B0: "_nv028023rm",
        0x5B8: "_nv027989rm",
        0x470: "_nv028007rm",
        0x568: "_nv027997rm",
        0x728: "_nv027986rm",
        0x538: "_nv027968rm",
        0x5A0: "_nv028292rm",
    }

    cases = []
    for variant in range(32):
        for timeout in (0, 1, 1000, 0xFFFFFFFF):
            for failure in range(4):
                st["timeslice"] = [0, 0x65, 0, 0][failure]
                st["engine"] = [0, 0, 0x31, 0][failure]
                st["flush"] = [0, 0, 0, 0x51][failure]
                st["events"] = []
                u.mem_write(DATA, bytes(0x50000))
                for off, n in slots.items():
                    w64(fifo + off, address(n))
                w64(bus + 0x4A8, STUB + 0x20)
                w64(kfifo + 0x1B8, STUB + 0x10)
                w64(gpu + 0x1F80, bus)
                w64(channel + 0x470, resource)
                w64(channel + 0x398, group)
                entries = 1 << (1 + variant % 20)
                base = 0x1234500000 + variant * 0x10000
                chid = (variant * 127) & 0xFFF
                veid = variant * 2
                mask = 0 if variant % 2 else variant
                default = variant % 12
                method = 0x123456780000 + variant * 0x1000
                w32(resource + 0x274, chid)
                w32(resource + 0x3A4, veid)
                w32(channel + 0x160, mask)
                w32(gpu + 0xCB0, default)
                w32(fifo + 0x818, timeout)
                u.mem_write(channel + 0x36C, bytes([variant & 1]))
                u.mem_write(channel + 0x3F8, bytes([(variant >> 1) & 1]))
                u.mem_write(channel + 0x3F9, bytes([(variant >> 2) & 1]))
                w64(gpu + 0x2328, graphics if variant & 8 else 0)
                w32(graphics + 0x84C, 2 if variant & 16 else 1)
                if variant % 3:
                    w64(group + 0x198, methods)
                    w64(methods, method)
                u.mem_write(image, bytes([0xA5]) * 4096)
                status = call("_nv028300rm", [gpu, fifo, channel, image, base, entries])
                out = bytes(u.mem_read(image, 4096))
                cases.append(
                    {
                        "spec": [variant, timeout, failure],
                        "status": status,
                        "digest": _fnv64(out),
                        "events": st["events"].copy(),
                        "words": [
                            int.from_bytes(out[i : i + 4], "little")
                            for i in (0x30, 0x218, 0x220, 0x224)
                        ],
                    }
                )

    u.mem_write(DATA, bytes(0x50000))
    u.mem_write(DATA + 0x2A000 + 16, struct.pack("<H", 0x23))
    u.mem_write(DATA + 0x2B000 + 16, struct.pack("<H", 2))
    call("_nv005912rm", [kfifo, DATA + 0x2A000, DATA + 0x2B000])
    for setter in ("_nv005970rm", "_nv005971rm", "_nv005972rm"):
        call(setter, [fifo, DATA + 0x2A000, DATA + 0x2B000])
    require(
        int.from_bytes(u.mem_read(fifo + 0x4A0, 8), "little") == address("_nv027830rm"),
        "unexpected fifo+0x4a0 binding",
    )
    channel_capacity = call("_nv027830rm", [])
    require(channel_capacity == 2048, f"unexpected channel capacity {channel_capacity}")
    selected = {
        0x1C8: "_nv040265rm",
        0x1D0: "_nv040397rm",
        0x1D8: "_nv040437rm",
        0x2C8: "_nv040204rm",
        0x2D0: "_nv040207rm",
    }
    for off, name in selected.items():
        require(
            int.from_bytes(u.mem_read(kfifo + off, 8), "little") == address(name),
            f"unexpected kfifo+{off:#x} binding != {name}",
        )

    operations = []
    for chid in (0, 7, 2047, 4095):
        for raw_ccsr in (0, 1, 0x11, 0xFFFFFFFF, 0xA5A55A5A):
            st["raw_ccsr"] = raw_ccsr
            for enabled, name in ((True, "_nv040207rm"), (False, "_nv040204rm")):
                u.mem_write(DATA, bytes(0x50000))
                w32(resource + 0x274, chid)
                st["writes"] = []
                call(name, [gpu, kfifo, resource])
                require(len(st["writes"]) == 1, f"expected 1 CCSR write for {name}")
                operations.append([chid, raw_ccsr, int(enabled), *st["writes"][0]])

    tokens = []
    for chid in (0, 7, 2047, 4095):
        u.mem_write(DATA, bytes(0x50000))
        w32(resource + 0x274, chid)
        status = call("_nv040265rm", [gpu, kfifo, resource, image])
        token = int.from_bytes(u.mem_read(image, 4), "little")
        require(status == 0 and token == chid, f"doorbell token mismatch chid={chid}")
        st["writes"] = []
        status = call("_nv040437rm", [gpu, kfifo, token])
        require(status == 0 and st["writes"] == [[0x810090, chid]], f"doorbell ring mismatch chid={chid}")
        tokens.append([chid, token])

    bindings = []
    commands = []
    userds = []
    for dma_address in (0, 0x12345000, 0x1234500000, 0xFFFFFFF000):
        st["dma_address"] = dma_address
        for aperture in (0, 2, 3):
            st["aperture"] = aperture
            for chid in (0, 7, 2047, 4095):
                st["writes"] = []
                u.mem_write(DATA, bytes(0x50000))
                w64(channel + 0x470, resource)
                w32(resource + 0x274, chid)
                status = call("_nv027684rm", [gpu, fifo, channel])
                require(status == 0 and len(st["writes"]) == 1, f"CCSR bind failed chid={chid}")
                bindings.append([dma_address, aperture, chid, *st["writes"][0]])
            u.mem_write(DATA, bytes(0x50000))
            u.mem_write(image, bytes([0xA5]) * 32)
            call("_nv027749rm", [fifo, image, methods])
            userds.append(
                [
                    dma_address,
                    aperture,
                    int.from_bytes(u.mem_read(image + 8, 4), "little"),
                    int.from_bytes(u.mem_read(image + 12, 4), "little"),
                ]
            )
            for runlist in (0, 1, 7, 15):
                for count in (0, 1, 2, 65535):
                    st["writes"] = []
                    u.mem_write(DATA, bytes(0x50000))
                    status = call(
                        "_nv028203rm", [gpu, fifo, dma_address >> 12, aperture, runlist, count]
                    )
                    require(status == 0 and len(st["writes"]) == 2, "runlist submit failed")
                    commands.append([dma_address, aperture, runlist, count, st["writes"][0][1], st["writes"][1][1]])

    lines = [
        "// Whole original028300 selected RAMFC instructions, required OS/metadata leaves scripted.",
        f"const ORIGINAL_CHANNEL_CAPACITY:u32 = {channel_capacity};",
        "const CASES: &[Case] = &[",
    ]
    for c in cases:
        lines.append(
            f"Case {{ spec: {c['spec']}, status: {c['status']}, digest: {c['digest']}, events: &{c['events']} }},"
        )
    lines += ["];", "const BINDINGS: &[(u64,u32,u32,u32,u32)] = &["]
    for c in bindings:
        lines.append("(" + ",".join(map(str, c)) + "),")
    lines += ["];", "const COMMANDS: &[(u64,u32,u32,u32,u32,u32)] = &["]
    for c in commands:
        lines.append("(" + ",".join(map(str, c)) + "),")
    lines += ["];", "const USERDS: &[(u64,u32,u32,u32)] = &["]
    for c in userds:
        lines.append("(" + ",".join(map(str, c)) + "),")
    lines += ["];", "const OPERATIONS: &[(u32,u32,bool,u32,u32)] = &["]
    for chid, raw_val, enabled, reg, value in operations:
        lines.append(f"({chid},{raw_val},{str(bool(enabled)).lower()},{reg},{value}),")
    lines += ["];", "const TOKENS: &[(u32,u32)] = &["]
    for c in tokens:
        lines.append("(" + ",".join(map(str, c)) + "),")
    lines.append("];")
    generated = "\n".join(lines) + "\n"

    write_or_check_text(
        ROOT / "src/nvidia/src/fifo_vectors.rs",
        generated,
        options.check,
        "FIFO Rust vectors",
    )
    report = {
        "artifact_sha256": DIGEST,
        "functions": NAMES,
        "selected_slots": {hex(o): n for o, n in slots.items()},
        "cases": cases,
        "bindings": bindings,
        "commands": commands,
        "userds": userds,
        "operations": operations,
        "tokens": tokens,
        "selected_kernel_fifo": {hex(off): name for off, name in selected.items()},
        "selected_channel_capacity": channel_capacity,
        "scope": (
            "Whole original028300 and actual selected byte-mutating children; only "
            "timeslice-registration, engine-metadata lookup, publication-flush and "
            "diagnostic/nonsli predicates intercepted; no GPU/native execution"
        ),
    }
    write_or_check_json(
        ROOT / "reports/native-fifo-oracle.json",
        report,
        options.check,
        "FIFO JSON report",
    )
    print(
        len(cases),
        "whole original RAMFC,",
        len(bindings),
        "CCSR,",
        len(commands),
        "runlist commands,",
        len(userds),
        "USERD,",
        len(operations),
        "enable/disable,",
        len(tokens),
        "doorbell token cases passed",
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
