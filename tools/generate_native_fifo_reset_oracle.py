#!/usr/bin/env python3
"""Selected original 580 FIFO reset domain-4 instructions; modeled MMIO/delay only."""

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
    "_nv027729rm",
    "_nv027874rm",
    "_nv027982rm",
    "_nv027979rm",
    "_nv027660rm",
    "_nv027665rm",
    "_nv027667rm",
    "_nv027753rm",
    "_nv030171rm",
    "_nv040227rm",
    "_nv040413rm",
    "_nv040275rm",
    "_nv017752rm",
    "_nv005948rm",
    "_nv005949rm",
    "_nv005950rm",
    "_nv031094rm",
    "_nv031092rm",
    "_nv031264rm",
    "_nv006001rm",
    "_nv005951rm",
    "_nv005952rm",
    "_nv005953rm",
    "_nv043609rm",
    "_nv043605rm",
    "_nv043611rm",
    "_nv028145rm",
    "_nv028143rm",
    "_nv017686rm",
    "_nv017682rm",
    "_nv018640rm",
    "_nv018450rm",
    "_nv018468rm",
    "_nv018641rm",
    "_nv018636rm",
    "_nv017883rm",
    "_nv017897rm",
    "_nv017899rm",
    "_nv017901rm",
    "_nv005978rm",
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
    ti = parsed["section_index"](".text")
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
    bus = DATA + 0x18000
    kfifo = DATA + 0x1A000
    graphics = DATA + 0x24000
    methods = DATA + 0x26000

    inverse = {v: k for k, v in external.items()}
    logs = {address(n) for n in ("_nv047869rm", "_nv046745rm", "_nv046747rm")}
    addr_rd32 = address("_nv053907rm")
    addr_wr32 = address("_nv053912rm")
    addr_delay = address("_nv049598rm")
    st = {"events": [], "reads": {}, "executed_delay_status": 0}

    def hook(_emu, pc, _size, _user):
        if pc in inverse:
            name = inverse[pc]
            require(name.startswith("__x86_indirect_thunk_"), f"unexpected external {name}")
            reg_id = getattr(x86, "UC_X86_REG_" + name.rsplit("_", 1)[-1].upper())
            u.reg_write(x86.UC_X86_REG_RIP, u.reg_read(reg_id))
        elif pc in logs:
            ret(0)
        elif pc == addr_rd32:
            reg = u.reg_read(x86.UC_X86_REG_RCX) & 0xFFFFFFFF
            value = st["reads"][reg]
            st["events"].append([0, reg, value])
            ret(value)
        elif pc == addr_wr32:
            st["events"].append(
                [1, u.reg_read(x86.UC_X86_REG_RCX) & 0xFFFFFFFF, u.reg_read(x86.UC_X86_REG_R8) & 0xFFFFFFFF]
            )
            ret(0)
        elif pc == addr_delay:
            st["events"].append([2, u.reg_read(x86.UC_X86_REG_RDI), 0])
            ret(st["executed_delay_status"])
        elif pc == STUB + 0x10:
            st["events"].append([3, u.reg_read(x86.UC_X86_REG_RSI), 0])
            ret(st["executed_delay_status"])

    def invalid(_emu, _access, addr, _size, _value, _user):
        pc = u.reg_read(x86.UC_X86_REG_RIP)
        near = max(
            (s for s in syms.values() if s["st_shndx"] == ti and TEXT + s["st_value"] <= pc),
            key=lambda s: s["st_value"],
        )
        print("invalid", hex(addr), hex(pc), near["name"], hex(pc - TEXT - near["st_value"]), flush=True)
        return False

    def metadata(_emu, _access, addr, _size, value, _user):
        if addr == gpu + 0x96C:
            st["events"].append([4, 0, value & 255])
        elif addr == bus + 0x668:
            st["events"].append([4, 1, value & 0xFFFFFFFF])

    u.hook_add(unicorn.UC_HOOK_MEM_WRITE, metadata)
    u.hook_add(unicorn.UC_HOOK_MEM_INVALID, invalid)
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
    arg_regs = [x86.UC_X86_REG_RDI, x86.UC_X86_REG_RSI, x86.UC_X86_REG_RDX, x86.UC_X86_REG_RCX]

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

    u.mem_write(DATA, bytes(0x50000))
    u.mem_write(DATA + 0x2A000 + 16, struct.pack("<H", 0x23))
    u.mem_write(DATA + 0x2B000 + 16, struct.pack("<H", 2))
    w64(gpu + 0x80, DATA + 0x2A000)
    w64(gpu + 0x88, DATA + 0x2B000)
    call("_nv005978rm", [gpu])
    for offset, target in {0x208: "_nv031264rm", 0x210: "_nv031094rm", 0x218: "_nv031092rm"}.items():
        require(
            int.from_bytes(u.mem_read(gpu + offset, 8), "little") == address(target),
            f"unexpected gpu+{offset:#x} != {target}",
        )
    call("_nv006001rm", [graphics, DATA + 0x2A000, DATA + 0x2B000])
    require(
        int.from_bytes(u.mem_read(graphics + 0x130, 8), "little") == address("_nv043609rm"),
        "unexpected MC+0x130 binding",
    )
    require(
        int.from_bytes(u.mem_read(graphics + 0x138, 8), "little") == address("_nv043605rm"),
        "unexpected MC+0x138 binding",
    )
    for name in ("_nv005948rm", "_nv005949rm", "_nv005950rm"):
        call(name, [methods, DATA + 0x2A000, DATA + 0x2B000])
    require(
        int.from_bytes(u.mem_read(methods + 0x608, 8), "little") == address("_nv017686rm"),
        "unexpected BIF+0x608 binding",
    )
    require(
        int.from_bytes(u.mem_read(methods + 0x610, 8), "little") == address("_nv017682rm"),
        "unexpected BIF+0x610 binding",
    )
    for name in ("_nv005951rm", "_nv005952rm", "_nv005953rm"):
        call(name, [bus, DATA + 0x2A000, DATA + 0x2B000])
    for offset, name in {
        0x220: "_nv018640rm",
        0x210: "_nv018450rm",
        0x370: "_nv018468rm",
        0x230: "_nv018641rm",
        0x228: "_nv018636rm",
    }.items():
        require(
            int.from_bytes(u.mem_read(bus + offset, 8), "little") == address(name),
            f"unexpected bus+{offset:#x} != {name}",
        )

    cases = []
    for command in (0, 7, 0xF1000007):
        for pmc in (0, 0x100, 0xFFFFFFFF, 0xA5A5A5A5):
            for intr in (0, 8):
                for receive in (0, 0x800, 0x80F):
                    for cached in (0, 0xFFFFFFF1):
                        for delay_st in (0, 0x65):
                            st["executed_delay_status"] = delay_st
                            st["reads"] = {
                                0x88004: command,
                                0x200: pmc,
                                0x1100: intr,
                                0x9084: 0x12345,
                                0x9088: 0x67890,
                                0x9080: 0x11000000 if cached == 0 else 0x201000,
                                0x88714: receive,
                            }
                            w64(gpu + 0x80, DATA + 0x2A000)
                            w64(gpu + 0x1E88, methods)
                            w64(gpu + 0x1E90, kfifo)
                            w64(gpu + 0x1EA0, graphics)
                            w64(gpu + 0x1F78, bus)
                            w64(gpu + 0x1F60, fifo)
                            w64(gpu + 0x210, address("_nv031094rm"))
                            w64(gpu + 0x218, address("_nv031092rm"))
                            w64(gpu + 0x208, address("_nv031264rm"))
                            w64(fifo + 0x180, STUB + 0x10)
                            w32(bus + 0x668, cached)
                            u.mem_write(gpu + 0x96C, b"\x5a")
                            st["events"] = []
                            status = call("_nv028145rm", [gpu, graphics])
                            require(status == 0, f"_nv028145rm returned {status:#x}")
                            cache = int.from_bytes(u.mem_read(bus + 0x668, 4), "little")
                            flag = u.mem_read(gpu + 0x96C, 1)[0]
                            require(
                                cache == (cached | 0xE) and flag == 1,
                                f"unexpected post-reset cache={cache:#x} flag={flag}",
                            )
                            cases.append(
                                {
                                    "args": [command, pmc, intr, receive, cached],
                                    "ops": st["events"].copy(),
                                    "cache": cache,
                                    "flag": flag,
                                    "delay_status": delay_st,
                                }
                            )

    lines = [
        "// Whole original028145→043611→selectedMC130043609 domain4, with actual BIF/Bus children.",
        "const RESET_CASES: &[ResetCase] = &[",
    ]
    for c in cases:
        lines.append(
            "ResetCase {args:"
            + str(c["args"])
            + ",ops:&["
            + ",".join("(" + ",".join(map(str, op)) + ")" for op in c["ops"])
            + "],cache:"
            + str(c["cache"])
            + ",flag:"
            + str(c["flag"])
            + ",delay_status:"
            + str(c["delay_status"])
            + "},"
        )
    lines.append("];")
    generated = "\n".join(lines) + "\n"

    write_or_check_text(
        ROOT / "src/nvidia/src/fifo/reset_vectors.rs",
        generated,
        options.check,
        "FIFO reset vectors",
    )
    report = {
        "artifact_sha256": DIGEST,
        "cases": cases,
        "scope": (
            "Whole original domain4 path including actual bitvector helpers/MC130/MC138/"
            "BIF608610/GPU config shadow/Bus220 and children; only MMIO/delay/diagnostics "
            "intercepted, no physical GPU"
        ),
    }
    write_or_check_json(
        ROOT / "reports/native-fifo-reset-oracle.json",
        report,
        options.check,
        "FIFO reset JSON report",
    )
    print(len(cases), "whole original domain4 reset cases")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
