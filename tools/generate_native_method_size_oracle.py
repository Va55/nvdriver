#!/usr/bin/env python3
"""Selected original 580 CE method-buffer sizing instructions, CPU RAM only."""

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

NAMES = ["_nv005954rm", "_nv005912rm", "_nv018898rm", "_nv018880rm", "_nv040337rm"]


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

    def w64(a: int, v: int) -> None:
        u.mem_write(a, struct.pack("<Q", v))

    def ret(v: int) -> None:
        rsp = u.reg_read(x86.UC_X86_REG_RSP)
        rip = int.from_bytes(u.mem_read(rsp, 8), "little")
        u.reg_write(x86.UC_X86_REG_RSP, rsp + 8)
        u.reg_write(x86.UC_X86_REG_RAX, v)
        u.reg_write(x86.UC_X86_REG_RIP, rip)

    gpu = DATA
    kfifo = DATA + 0x1A000
    logs = {address(n) for n in ("_nv047869rm", "_nv046745rm", "_nv046747rm")}
    inverse = {v: k for k, v in external.items()}
    addr_kfifo = address("_nv030608rm")
    st = {"pce_mask": 0}

    def hook(_emu, pc, _size, _user):
        if pc in inverse:
            name = inverse[pc]
            require(name.startswith("__x86_indirect_thunk_"), f"unexpected external {name}")
            reg_id = getattr(x86, "UC_X86_REG_" + name.rsplit("_", 1)[-1].upper())
            u.reg_write(x86.UC_X86_REG_RIP, u.reg_read(reg_id))
        elif pc in logs:
            ret(0)
        elif pc == addr_kfifo:
            ret(kfifo)
        elif pc == STUB + 0x30:
            ret(st["pce_mask"])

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

    ce = DATA + 0x30000
    info = DATA + 0x31000
    vt = DATA + 0x32000
    chip = DATA + 0x33000
    runtime = DATA + 0x34000
    u.mem_write(chip + 16, struct.pack("<H", 0x23))
    u.mem_write(runtime + 16, struct.pack("<H", 2))
    call("_nv005954rm", [ce, chip, runtime])
    require(
        int.from_bytes(u.mem_read(ce + 0x378, 8), "little") == address("_nv018898rm"),
        "unexpected CE+0x378 binding",
    )
    require(
        int.from_bytes(u.mem_read(ce + 0x320, 8), "little") == address("_nv018880rm"),
        "unexpected CE+0x320 binding",
    )
    call("_nv005912rm", [kfifo, chip, runtime])
    require(
        int.from_bytes(u.mem_read(kfifo + 0x190, 8), "little") == address("_nv040337rm"),
        "unexpected KernelFifo+0x190 binding",
    )
    runqueues = call("_nv040337rm", [])
    require(runqueues == 2, f"unexpected runqueues {runqueues}")

    w64(ce + 0x578, info)
    w64(info, vt)
    w64(vt + 0x28, STUB + 0x30)
    masks = set(
        [0, 0xFFFF, 0xFFFFFFFF, 0x10000, 0x5555, 0xAAAA]
        + [1 << i for i in range(32)]
        + [(1 << i) - 1 for i in range(17)]
    )
    value = 0x12345678
    for _ in range(512):
        value = (value * 1664525 + 1013904223) & 0xFFFFFFFF
        masks.add(value)
    cases = []
    for pce_mask in sorted(masks):
        st["pce_mask"] = pce_mask
        cases.append({"mask": pce_mask, "bytes": call("_nv018898rm", [gpu, ce])})

    lines = [
        "// Whole selected018898→018880 original instructions, actual pure HAL setters.",
        f"const ORIGINAL_RUNQUEUES:usize = {runqueues};",
        "const CASES: &[Case] = &[",
    ]
    for c in cases:
        lines.append(f"Case {{mask:{c['mask']},bytes:{c['bytes']}}},")
    lines.append("];")
    generated = "\n".join(lines) + "\n"

    write_or_check_text(
        ROOT / "src/nvidia/src/fifo/method_vectors.rs",
        generated,
        options.check,
        "Method buffer vectors",
    )
    report = {
        "artifact_sha256": DIGEST,
        "functions": NAMES,
        "ce_setter": "005954",
        "chip_hal": 35,
        "runtime_hal": 2,
        "selected_slots": {
            "CE320": "018880",
            "CE378": "018898",
            "KernelFifo190": "040337",
        },
        "runqueues": runqueues,
        "cases": cases,
        "scope": (
            "Exact original CE getter/size body and original pure HAL setters. "
            "Only EngineInfo virtual cached-field read is scripted; no physical PCE register or GPU access."
        ),
    }
    write_or_check_json(
        ROOT / "reports/native-fifo-method-size-oracle.json",
        report,
        options.check,
        "CE method buffer size JSON report",
    )
    print(len(cases), "original CE size cases plus actual2-runqueue binding passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
