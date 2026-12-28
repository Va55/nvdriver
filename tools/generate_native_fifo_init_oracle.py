#!/usr/bin/env python3
"""Selected original 580 FIFO initialization instructions; modeled MMIO/allocator only."""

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
    "_nv005978rm",
    "_nv028346rm",
    "_nv027909rm",
]

STATIC_FIFO = {
    0x108: "_nv027761rm",
    0x110: "_nv028307rm",
    0x118: "_nv028309rm",
    0x120: "_nv028312rm",
    0x128: "_nv028305rm",
    0x130: "_nv028310rm",
}


def verify_static_fifo_rodata(parsed: dict) -> None:
    """Verify static FIFO vtable slots in .rela.rodata point to the expected .text symbols."""
    symbols = parsed["symbols"]
    syms = parsed["defined"]
    ti = parsed["section_index"](".text")
    ro_relocations = {
        r_off: (sym_idx, addend)
        for r_off, sym_idx, _kind, addend in parsed["iter_relocations"](".rela.rodata")
    }
    for offset, name in STATIC_FIFO.items():
        sym_idx, addend = ro_relocations[0x4DA5D80 + offset]
        symbol = symbols[sym_idx]
        require(
            symbol["st_shndx"] == ti and symbol["st_value"] + addend == syms[name]["st_value"],
            f"static FIFO slot {offset:#x} did not resolve to {name}",
        )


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
    kfifo = DATA + 0x1A000
    graphics = DATA + 0x24000
    methods = DATA + 0x26000
    logs = {address(n) for n in ("_nv047869rm", "_nv046745rm", "_nv046747rm")}
    inverse = {v: k for k, v in external.items()}

    st = {
        "config_values": {},
        "config_failure": 0,
        "events": [],
        "reads": {},
        "pre": 0,
        "post": 0,
        "pbdmas": 0,
        "next_alloc": DATA + 0x30000,
    }

    addr_memset = address("_nv052705rm")
    addr_rd32 = address("_nv053907rm")
    addr_wr32 = address("_nv053912rm")
    addr_kfifo = address("_nv030608rm")
    addr_fifo = address("_nv030544rm")
    addr_pre = address("_nv027770rm")
    addr_post = address("_nv027803rm")
    addr_alloc = address("_nv052687rm")
    addr_bitset = address("_nv017897rm")
    addr_bittest = address("_nv017901rm")
    addr_noops = {address("_nv043256rm"), address("_nv040228rm")}
    addr_21627 = address("_nv021627rm")
    addr_40349 = address("_nv040349rm")

    def hook(_emu, pc, _size, _user):
        if pc in inverse:
            name = inverse[pc]
            require(name.startswith("__x86_indirect_thunk_"), f"unexpected external {name}")
            reg_id = getattr(x86, "UC_X86_REG_" + name.rsplit("_", 1)[-1].upper())
            u.reg_write(x86.UC_X86_REG_RIP, u.reg_read(reg_id))
        elif pc in logs:
            ret(0)
        elif pc == addr_memset:
            u.mem_write(
                u.reg_read(x86.UC_X86_REG_RDI),
                bytes([u.reg_read(x86.UC_X86_REG_RSI) & 255]) * u.reg_read(x86.UC_X86_REG_RDX),
            )
            ret(0)
        elif pc == addr_rd32:
            reg = u.reg_read(x86.UC_X86_REG_RCX) & 0xFFFFFFFF
            value = st["reads"].get(reg, 0xA5A5A5A5)
            st["events"].append([0, reg, value])
            ret(value)
        elif pc == addr_wr32:
            reg = u.reg_read(x86.UC_X86_REG_RCX) & 0xFFFFFFFF
            value = u.reg_read(x86.UC_X86_REG_R8) & 0xFFFFFFFF
            st["events"].append([1, reg, value])
            ret(0)
        elif pc == addr_kfifo:
            ret(kfifo)
        elif pc == addr_fifo:
            ret(fifo)
        elif pc == STUB + 0x40:
            offset = u.reg_read(x86.UC_X86_REG_RSI)
            failure = 0x31 if offset == st["config_failure"] else 0
            st["events"].append([4, offset, failure])
            if not failure:
                w32(u.reg_read(x86.UC_X86_REG_RDX), st["config_values"][offset])
            ret(failure)
        elif pc == STUB + 0x10:
            ret(st["pbdmas"])
        elif pc == addr_pre:
            st["events"].append([2, 0, st["pre"]])
            ret(st["pre"])
        elif pc == addr_post:
            st["events"].append([3, 0, st["post"]])
            ret(st["post"])
        elif pc == addr_alloc:
            ptr = st["next_alloc"]
            st["next_alloc"] += (u.reg_read(x86.UC_X86_REG_RDI) + 15) & ~15
            require(st["next_alloc"] < DATA + 0x50000, "emulator scratch allocator exhausted")
            u.mem_write(ptr, bytes(st["next_alloc"] - ptr))
            ret(ptr)
        elif pc == addr_bitset:
            base = u.reg_read(x86.UC_X86_REG_RDI)
            bit = u.reg_read(x86.UC_X86_REG_RDX)
            value = int.from_bytes(u.mem_read(base + bit // 8, 1), "little") | (1 << (bit % 8))
            u.mem_write(base + bit // 8, bytes([value]))
            ret(0)
        elif pc == addr_bittest:
            base = u.reg_read(x86.UC_X86_REG_RDI)
            bit = u.reg_read(x86.UC_X86_REG_RDX)
            ret((u.mem_read(base + bit // 8, 1)[0] >> (bit % 8)) & 1)
        elif pc in addr_noops or pc == STUB + 0x30:
            ret(0)
        elif pc == addr_21627:
            w64(u.reg_read(x86.UC_X86_REG_RDI) + 0x60, STUB + 0x30)
            ret(0)
        elif pc == addr_40349:
            w32(u.reg_read(x86.UC_X86_REG_RSI), 512)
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

    def reset() -> None:
        u.mem_write(DATA, bytes(0x50000))
        st["events"] = []
        st["reads"] = {}
        st["next_alloc"] = DATA + 0x30000
        w64(kfifo + 0x288, STUB + 0x10)
        w64(fifo + 0x630, address("_nv027874rm"))

    reset()
    u.mem_write(DATA + 0x2A000 + 16, struct.pack("<H", 0x23))
    u.mem_write(DATA + 0x2B000 + 16, struct.pack("<H", 2))
    call("_nv005912rm", [kfifo, DATA + 0x2A000, DATA + 0x2B000])
    for name in ("_nv005970rm", "_nv005971rm", "_nv005972rm"):
        call(name, [fifo, DATA + 0x2A000, DATA + 0x2B000])
    for name in ("_nv005948rm", "_nv005949rm", "_nv005950rm"):
        call(name, [graphics, DATA + 0x2A000, DATA + 0x2B000])
    require(
        int.from_bytes(u.mem_read(graphics + 0x318, 8), "little") == address("_nv017752rm"),
        "unexpected BIF+0x318 binding",
    )
    selected_fifo = {
        0x118: "_nv027681rm",
        0x128: "_nv027662rm",
        0x140: "_nv028171rm",
        0x150: "_nv028320rm",
        0x160: "_nv027753rm",
        0x1A8: "_nv027729rm",
        0x1D0: "_nv027977rm",
        0x1D8: "_nv027979rm",
        0x500: "_nv027657rm",
        0x508: "_nv027665rm",
        0x510: "_nv028161rm",
        0x518: "_nv027667rm",
        0x540: "_nv027981rm",
        0x608: "_nv028104rm",
        0x630: "_nv027874rm",
        0x640: "_nv027660rm",
        0x660: "_nv027982rm",
        0x668: "_nv027972rm",
        0x710: "_nv028136rm",
        0x780: "_nv028288rm",
    }
    for offset, name in selected_fifo.items():
        require(
            int.from_bytes(u.mem_read(fifo + offset, 8), "little") == address(name),
            f"selected FIFO slot {offset:#x} != {name}",
        )
    require(
        int.from_bytes(u.mem_read(kfifo + 0x118, 8), "little") == address("_nv040413rm"),
        "unexpected kfifo+0x118 binding",
    )
    verify_static_fifo_rodata(parsed)

    cases = []
    for flag911 in (0, 1):
        for flag93b in (0, 1):
            reset()
            u.mem_write(gpu + 0x911, bytes([flag911]))
            u.mem_write(gpu + 0x93B, bytes([flag93b]))
            call("_nv027982rm", [gpu, fifo])
            cases.append([0, [flag911, flag93b], 0, st["events"].copy()])

    for pbdmas in (0, 1, 2, 8, 32):
        st["pbdmas"] = pbdmas
        for raw_val in (0, 0xFFFFFFFF, 0xA5A5A5A5):
            reset()
            st["reads"] = {0x4013C + i * 0x2000: raw_val for i in range(pbdmas)}
            call("_nv027979rm", [gpu, fifo])
            cases.append([1, [pbdmas, raw_val], 0, st["events"].copy()])

    for pbdmas in (0, 1, 2, 8):
        st["pbdmas"] = pbdmas
        for raw_val in (0, 0xFFFFFFFF, 0xA5A5A5A5):
            for timeout in (0, 1, 2, 0xFFFFFFFF):
                for flag in (0, 1):
                    reset()
                    st["reads"] = {0x2A04: raw_val}
                    w32(fifo + 0x814, timeout)
                    u.mem_write(fifo + 0x7C7, bytes([flag]))
                    for name in ("_nv027660rm", "_nv027665rm", "_nv027667rm"):
                        call(name, [gpu, fifo])
                    cases.append([2, [pbdmas, raw_val, timeout, flag], 0, st["events"].copy()])

    for entries in (
        [],
        [(0x2000, 0xFF, 0x1), (0x3FFF, 0xFFFF, 0x1234)],
        [(0x1FFF, 0, 1), (0x4000, 0, 1), (0xF0002100, 0xAAAA, 0x5555)],
        [(0x2100, 0xFFFFFFFF, 0xABCDEF01), (0x2100, 0xFFFF, 0x789)],
    ):
        reset()
        w32(gpu + 0x6A40, len(entries))
        w64(gpu + 0x6A38, methods)
        for i, (reg, mask, value) in enumerate(entries):
            w32(methods + i * 12, reg)
            w32(methods + i * 12 + 4, mask)
            w32(methods + i * 12 + 8, value)
        call("_nv030171rm", [gpu, 0x2000, 0x3FFF])
        cases.append([3, [v for entry in entries for v in entry], 0, st["events"].copy()])

    for enabled in (0, 1):
        for count in (0, 1, 127, 0x7FFFFFFF, 0x80000000, 0xFFFFFFFF):
            for pre, post in ((0, 0), (0x31, 0), (0, 0x65)):
                st["pre"] = pre
                st["post"] = post
                reset()
                status = call("_nv027753rm", [gpu, fifo, 0, enabled, count])
                cases.append([4, [enabled, count, pre, post], status, st["events"].copy()])

    for low, high in (
        (0, 0),
        (0xFFFFFFFF, 0xFFFFFFFF),
        (0xABCDEF01, 0x12345678),
        (0x12345000, 0x2000000),
    ):
        for cf in (0, 0x14, 0x18):
            st["config_failure"] = cf
            reset()
            w64(gpu + 0x210, STUB + 0x40)
            st["config_values"] = {0x14: low, 0x18: high}
            status = call("_nv017752rm", [gpu])
            cases.append([5, [low, high, cf], status, st["events"].copy()])

    for low, high in (
        (0, 0),
        (0xFFFFFFFF, 0xFFFFFFFF),
        (0xABCDEF01, 0x12345678),
        (0x12345000, 0x2000000),
    ):
        reset()
        w64(gpu + 0x210, address("_nv031094rm"))
        w64(gpu + 0x218, address("_nv031092rm"))
        st["reads"] = {0x88014: low, 0x88018: high}
        status = call("_nv017752rm", [gpu])
        cases.append([6, [low, high], status, st["events"].copy()])

    capacities = []
    for reported in (0, 1, 31, 32, 33, 2048, 4096):
        for override in (None, 0, 1, 32, 1000, 4096):
            reset()
            st["reads"] = {0x2008: reported}
            w64(kfifo + 0x118, address("_nv040413rm"))
            w64(fifo + 0x1A8, address("_nv027729rm"))
            if override is not None:
                u.mem_write(kfifo + 0x456, b"\x01")
                w32(kfifo + 0x458, override)
            status = call("_nv040227rm", [gpu, kfifo])
            table = int.from_bytes(u.mem_read(kfifo + 0x2D8, 8), "little")
            manager = int.from_bytes(u.mem_read(table, 8), "little")
            count = int.from_bytes(u.mem_read(manager + 0x20, 4), "little")
            words = int.from_bytes(u.mem_read(manager + 0x30, 4), "little")
            bitmap = int.from_bytes(u.mem_read(manager + 0x28, 8), "little")
            tail = int.from_bytes(u.mem_read(bitmap + (words - 1) * 4, 4), "little") if words else 0
            capacities.append([reported, override, status, count, words, tail])
            expected_count = min(reported, override) if override is not None else reported
            require(
                count == expected_count,
                f"capacity mismatch reported={reported} override={override} count={count}",
            )

    # The PBDMA interrupt accessors compare the index with KernelFifo+288 (the PBDMA count) and
    # touch no register at or above it: write 028346(gpu, _, index, value) -> 0x40108,
    # read 027909(gpu, _, index, &intr_en_0, &intr_0) -> 0x4010c, 0x40108.
    pbdma_access = []
    out_en, out_intr = DATA + 0x2C000, DATA + 0x2C004
    for pbdmas in (0, 1, 2, 3, 14):
        st["pbdmas"] = pbdmas
        for index in (0, 1, 2, 3, 13, 14, 15):
            reset()
            call("_nv028346rm", [gpu, fifo, index, 0x01000000 | index])
            pbdma_access.append([0, pbdmas, index, st["events"].copy()])
            reset()
            st["reads"] = {
                0x4010C + index * 0x2000: 0x1000 | index,
                0x40108 + index * 0x2000: 0x2000 | index,
            }
            w32(out_en, 0xA5A5A5A5)
            w32(out_intr, 0xA5A5A5A5)
            call("_nv027909rm", [gpu, fifo, index, out_en, out_intr])
            outputs = [
                int.from_bytes(u.mem_read(out_en, 4), "little"),
                int.from_bytes(u.mem_read(out_intr, 4), "little"),
            ]
            pbdma_access.append([1, pbdmas, index, st["events"].copy() + [[5, *outputs]]])

    lines = [
        "// Original580 FIFO MMIO bodies with intercepted MMIO, scheduling leaves and OS allocation.",
        "const INIT_CASES: &[InitCase] = &[",
    ]
    for kind, args, status, ops in cases:
        lines.append(
            "InitCase {kind:"
            + str(kind)
            + ", args:&"
            + str(args)
            + ",status:"
            + str(status)
            + ",ops:&["
            + ",".join("(" + ",".join(map(str, op)) + ")" for op in ops)
            + "]},"
        )
    lines += ["];", "const CAPACITY_CASES: &[CapacityCase] = &["]
    for reported, override, status, count, words, tail in capacities:
        lines.append(
            "("
            + ",".join(
                [
                    str(reported),
                    "None" if override is None else f"Some({override})",
                    str(status),
                    str(count),
                    str(words),
                    str(tail),
                ]
            )
            + "),"
        )
    lines.append("];")
    lines += [
        "// 028346 (op 0: write 0x40108) and 027909 (op 1: read 0x4010c/0x40108, then the two",
        "// outputs as event 5) for (KernelFifo+288 PBDMA count, PBDMA index).",
        "const PBDMA_ACCESS_CASES: &[(u32, u32, u32, &[(u32, u32, u32)])] = &[",
    ]
    for op, pbdmas, index, ops in pbdma_access:
        lines.append(
            f"({op},{pbdmas},{index},&["
            + ",".join("(" + ",".join(map(str, e)) + ")" for e in ops)
            + "]),"
        )
    lines.append("];")
    generated = "\n".join(lines) + "\n"

    write_or_check_text(
        ROOT / "src/nvidia/src/fifo/init_vectors.rs",
        generated,
        options.check,
        "FIFO init vectors",
    )
    report = {
        "artifact_sha256": DIGEST,
        "selected_fifo": {hex(k): v for k, v in selected_fifo.items()},
        "static_fifo": {hex(k): v for k, v in STATIC_FIFO.items()},
        "selected_bif_318": "_nv017752rm",
        "cases": cases,
        "capacities": capacities,
        "pbdma_access": pbdma_access,
        "scope": (
            "Actual selected MMIO bodies and whole ordinary040227 CHID/TSG manager control flow; "
            "MMIO/allocator/list/heap and engine scheduling leaf results are modeled, no hardware execution"
        ),
    }
    write_or_check_json(
        ROOT / "reports/native-fifo-init-oracle.json",
        report,
        options.check,
        "FIFO init JSON report",
    )
    print(
        len(cases),
        "original MMIO/ordering cases;",
        len(capacities),
        "whole original CHID/TSG constructor cases;",
        len(pbdma_access),
        "PBDMA interrupt accessor cases",
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
