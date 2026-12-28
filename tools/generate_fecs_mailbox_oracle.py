#!/usr/bin/env python3
"""Whole 031747 predicates and 055403 poll; only explicit child services scripted."""

from __future__ import annotations

import argparse
import hashlib
from pathlib import Path
import struct
import sys

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from _gr_rm_oracle_elf import (
    DIGEST,
    ROOT,
    SHN_UNDEF,
    discover_rm_object,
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
    symbols = parsed["symbols"]
    syms = parsed["defined"]
    text = bytearray(parsed["section_bytes"](".text"))
    ro = parsed["section_bytes"](".rodata")

    parts = ["_nv031747rm", "_nv055403rm", "_nv033685rm"]
    spans = [(syms[n]["st_value"], syms[n]["st_value"] + syms[n]["st_size"]) for n in parts]
    maps = {parsed["section_index"](".text"): TEXT, parsed["section_index"](".rodata"): RO}
    hooks = {
        TEXT + syms[n]["st_value"]: n
        for n in (
            "_nv059492rm",
            "_nv059509rm",
            "_nv059505rm",
            "_nv033180rm",
            "_nv049819rm",
            "_nv027616rm",
            "_nv047869rm",
            "_nv029329rm",
            "_nv042890rm",
            "_nv042848rm",
            "_nv046745rm",
        )
    }
    undefined: dict[str, int] = {}
    for off, sym_idx, kind, addend in parsed["iter_relocations"](".rela.text"):
        if not any(a <= off < b for a, b in spans):
            continue
        sym = symbols[sym_idx]
        if sym["st_shndx"] in maps:
            target = maps[sym["st_shndx"]] + sym["st_value"]
        elif sym["st_shndx"] == SHN_UNDEF:
            target = undefined.setdefault(sym["name"], STUB + 0x100 + len(undefined) * 16)
            hooks[target] = sym["name"]
        else:
            raise RuntimeError(f"Unsupported symbol section {(sym['name'], sym['st_shndx'])}")
        value = target + addend - (TEXT + off) if kind in (2, 4) else target + addend
        if kind == 1:
            struct.pack_into("<Q", text, off, value & 0xFFFFFFFFFFFFFFFF)
        elif kind in (2, 4, 10, 11):
            struct.pack_into("<I", text, off, value & 0xFFFFFFFF)
        else:
            raise RuntimeError(f"Unsupported relocation kind {kind}")

    uc = unicorn.Uc(unicorn.UC_ARCH_X86, unicorn.UC_MODE_64)
    for base, size in (
        (TEXT, len(text)),
        (RO, len(ro)),
        (DATA, 0x40000),
        (STACK, 0x20000),
        (STUB, 4096),
        (STOP, 4096),
    ):
        uc.mem_map(base, (size + 4095) & ~4095)
    uc.mem_map(STACK + 0x20000, 4096)
    uc.mem_write(TEXT, bytes(text))
    uc.mem_write(RO, ro)

    gpu = DATA
    gr = DATA + 0x10000
    reg = DATA + 0x20000
    vt = DATA + 0x21000
    out_addr = DATA + 0x22000
    context = DATA + 0x23000
    lpwr = DATA + 0x24000
    cache = DATA + 0x27000
    ctxowner = DATA + 0x28000
    hooks[STUB + 0x200] = "read"
    hooks[STUB + 0x210] = "gr_failure"
    hooks[STUB + 0x220] = "write"

    st = {
        "mode": "wait",
        "prefix": [],
        "events": [],
        "read_cursor": 0,
        "tick_cursor": 0,
        "entry": 0,
        "invalid_side": 0,
        "mailbox": 3,
        "reset_status": 0,
        "reads": [],
        "ticks": [0x65],
        "fvalue": 0,
        "profile": 0,
    }

    def put(addr: int, val: int, n: int = 8) -> None:
        uc.mem_write(addr, val.to_bytes(n, "little"))

    def ret(val: int = 0) -> None:
        sp = uc.reg_read(x86.UC_X86_REG_RSP)
        dest = int.from_bytes(uc.mem_read(sp, 8), "little")
        uc.reg_write(x86.UC_X86_REG_RAX, val)
        uc.reg_write(x86.UC_X86_REG_RSP, sp + 8)
        uc.reg_write(x86.UC_X86_REG_RIP, dest)

    arg_regs = [
        x86.UC_X86_REG_RDI,
        x86.UC_X86_REG_RSI,
        x86.UC_X86_REG_RDX,
        x86.UC_X86_REG_RCX,
        x86.UC_X86_REG_R8,
        x86.UC_X86_REG_R9,
    ]

    def on_code(emu, address, _size, _user):
        if address == STOP:
            emu.emu_stop()
            return
        name = hooks.get(address)
        if name is None:
            require(any(TEXT + a <= address < TEXT + b for a, b in spans), f"escaped to {address:#x}")
            return
        if name.startswith("__x86_indirect_thunk_"):
            reg_id = getattr(x86, "UC_X86_REG_" + name.split("_")[-1].upper())
            emu.reg_write(x86.UC_X86_REG_RIP, emu.reg_read(reg_id))
            return
        a = [emu.reg_read(r) for r in arg_regs]
        if name == "write":
            require(a[0] == reg, f"unexpected write reg {a[0]:#x}")
            st["events"].append((12, a[1], a[2]))
            ret()
            return
        if name == "_nv029329rm":
            require(st["mode"] == "submit" and a[:2] == [ctxowner, 0x18], f"unexpected _nv029329rm {a[:2]}")
            st["prefix"].append((0, 0))
            ret(context)
            return
        if name == "_nv042890rm":
            require(
                st["mode"] == "submit" and a[:2] == [gpu, cache] and a[2] in (0, 4),
                f"unexpected _nv042890rm {a[:3]}",
            )
            st["prefix"].append((3, a[2]))
            ret(int(bool(st["profile"] & (8 if a[2] == 0 else 16))))
            return
        if name == "_nv042848rm":
            require(
                st["mode"] == "submit" and a[:2] == [gpu, cache] and a[2] in (0, 4),
                f"unexpected _nv042848rm {a[:3]}",
            )
            st["prefix"].append((4, a[2]))
            ret()
            return
        if name == "_nv046745rm":
            require(st["mode"] == "submit" and a[0] == 0x1191, f"unexpected _nv046745rm {a[0]:#x}")
            st["prefix"].append((2, a[0]))
            ret()
            return
        if st["mode"] == "submit" and name == "_nv047869rm":
            require(a[:2] == [0xE65E4FC, 0x11910000], f"unexpected submit log {a[:2]}")
            st["prefix"].append((1, a[1]))
            ret()
            return
        if name == "read":
            require(a[:2] == [reg, 0x409800 + st["mailbox"] * 4], f"unexpected read {a[:2]}")
            reads = st["reads"]
            value = reads[min(st["read_cursor"], len(reads) - 1)]
            st["read_cursor"] += 1
            st["events"].append((2, a[1], value))
            ret(value)
        elif name == "_nv059492rm":
            require(a[0] == gpu, f"unexpected _nv059492rm {a[0]:#x}")
            st["events"].append((0, st["reset_status"], 0))
            ret(st["reset_status"])
        elif name == "_nv059509rm":
            require(a[0] == gpu + 0x1E08, f"unexpected _nv059509rm {a[0]:#x}")
            st["entry"] = a[1]
            st["events"].append((1, a[2] & 0xFFFFFFFF, a[3] & 0xFFFFFFFF))
            ret()
        elif name == "_nv059505rm":
            require(a[:3] == [gpu + 0x1E08, st["entry"], 0x43B], f"unexpected _nv059505rm {a[:3]}")
            ticks = st["ticks"]
            value = ticks[min(st["tick_cursor"], len(ticks) - 1)]
            st["tick_cursor"] += 1
            st["events"].append((4, value, 0))
            ret(value)
        elif name == "_nv033180rm":
            require(a[:3] == [gpu, gr, 0], f"unexpected _nv033180rm {a[:3]}")
            st["events"].append((5, 0, 0))
            ret()
        elif name == "_nv049819rm":
            st["events"].append((6, 0, 0))
            ret()
        elif name == "_nv027616rm":
            require(
                a[:2] == [gpu, gr] and a[2] in (0x3000000, 0x4000000) and a[3] == st["fvalue"],
                f"unexpected _nv027616rm {a[:4]}",
            )
            st["events"].append((7, a[2], a[3]))
            ret()
        elif name == "gr_failure":
            require(a[:2] == [gpu, gr], f"unexpected gr_failure {a[:2]}")
            st["events"].append((8, 0, 0))
            ret()
        elif name == "_nv047869rm":
            if a[0] == 0xE65E4FC:
                require(a[1] in (0xB1E1000, 0xB4F1000), f"unexpected diag code {a[1]:#x}")
                st["invalid_side"] = 1 if a[1] == 0xB1E1000 else 2
                st["events"].append((3, st["invalid_side"], a[2]))
                ret()
            elif a[0] == 0xE3B5D95:
                require(a[2] == 0x1234, f"unexpected diag tag {a[2]:#x}")
                if a[1] == 0x4511000:
                    st["events"].append((9, 0x65, 0))
                else:
                    require(
                        a[1] == 0x45A1110 and a[3] == st["mailbox"],
                        f"unexpected diag mailbox {a[:5]}",
                    )
                    st["events"].append((9, a[3], a[4]))
                ret()
            else:
                raise RuntimeError(f"unexpected _nv047869rm args {a}")
        else:
            raise RuntimeError(f"unexpected hook {(name, a)}")

    uc.hook_add(unicorn.UC_HOOK_CODE, on_code)

    def setup() -> None:
        st["read_cursor"] = 0
        st["tick_cursor"] = 0
        st["events"] = []
        st["entry"] = 0
        st["invalid_side"] = 0
        uc.mem_write(DATA, bytes(0x40000))
        uc.mem_write(STACK, bytes(0x20000))
        put(gr + 0x17A8, reg)
        put(reg, vt)
        put(vt + 0x28, STUB + 0x200)
        put(vt + 0x40, STUB + 0x220)
        put(gr + 0x530, STUB + 0x210)
        put(gpu + 0xC9C, 0x1234, 4)
        put(out_addr, 0xAABBCCDD, 4)
        put(STACK + 0x1FFF8, STOP)
        uc.reg_write(x86.UC_X86_REG_RBP, STACK + 0x8000)
        uc.reg_write(x86.UC_X86_REG_RSP, STACK + 0x1FFF8)

    def run(name: str, args: list[int], stack_args: list[int]) -> tuple[int, int]:
        for reg_id, v in zip(arg_regs, args, strict=False):
            uc.reg_write(reg_id, v)
        for i, v in enumerate(stack_args):
            put(STACK + 0x20000 + i * 8, v)
        uc.emu_start(TEXT + syms[name]["st_value"], STOP, count=100000)
        require(uc.reg_read(x86.UC_X86_REG_RIP) == STOP, f"{name} did not reach STOP")
        return uc.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF, int.from_bytes(
            uc.mem_read(out_addr, 4), "little"
        )

    probes = []
    for value in (0, 1, 2, 7, 0x80000000, 0xFFFFFFFE, 0xFFFFFFFF):
        for sop in (0, 1, 2, 3, 4, 5, 6, 0xFFFFFFFF):
            for fop in (0, 1, 2, 3, 4, 5, 6, 0xFFFFFFFF):
                for svalue, fvalue in (
                    (0, 0),
                    (1, 1),
                    (3, 4),
                    (0x80000000, 0x7FFFFFFF),
                    (0xFFFFFFFF, 0xFFFFFFFF),
                ):
                    st["fvalue"] = fvalue
                    st["reads"] = [value]
                    setup()
                    status, out = run(
                        "_nv031747rm", [gpu, gr, st["mailbox"], out_addr, sop, svalue], [fop, fvalue]
                    )
                    require(
                        out == value and st["read_cursor"] == 1,
                        f"probe mismatch out={out:#x} value={value:#x} cursor={st['read_cursor']}",
                    )
                    probes.append((value, sop, svalue, fop, fvalue, status, st["invalid_side"]))

    scenarios = [
        ([0x1234], [0], 0, 0),
        ([0, 0x1234], [0], 0, 0),
        ([0, 0xDEAD], [0], 0, 0),
        ([0], [0x65], 0, 0),
        ([0, 0x1234], [0x65], 0, 0),
        ([0, 0xDEAD], [0x65], 0, 0),
        ([0], [0], 99, 0),
        ([0], [0], 0, 99),
        ([0x1234], [0], 0, 99),
        ([0, 0, 0], [0x40, 0x65], 0, 0),
    ]
    waits = []
    for scenario, (reads, ticks, sop, fop) in enumerate(scenarios):
        for mask in range(4):
            for interval in (1, 0x1234, 0xFFFFFFFF):
                for extra in (0, 1):
                    svalue = 0x1234
                    st["fvalue"] = 0xDEAD
                    st["reads"] = reads
                    st["ticks"] = ticks
                    st["mailbox"] = len(waits) % 16
                    st["reset_status"] = 0x40 if len(waits) & 1 else 0
                    setup()
                    put(gpu + 0x90E, mask & 1, 1)
                    put(gpu + 0x4DE2, (mask >> 1) & 1, 1)
                    put(gpu + 0x1E18, interval, 4)
                    status, out = run(
                        "_nv055403rm",
                        [gpu, gr, st["mailbox"], out_addr, sop, svalue],
                        [fop, st["fvalue"], extra],
                    )
                    waits.append(
                        (
                            scenario,
                            mask,
                            interval,
                            extra,
                            st["mailbox"],
                            st["reset_status"],
                            status,
                            out,
                            st["events"].copy(),
                        )
                    )

    submissions = []
    st["mode"] = "submit"
    for method in (0, 6, 8, 0x10, 0x71, 0x1006, 0x1008, 0xFFFFFFFF):
        for clear in (0, 1, 15):
            for profile in (0, 1, 3, 7, 15, 31):
                number = len(submissions)
                data = (number * 0x9E3779B9) & 0xFFFFFFFF
                clearvalue = number ^ 0x12345678
                st["profile"] = profile
                st["prefix"] = []
                setup()
                put(gr + 0x15F8, ctxowner)
                put(gpu + 0x22C8, lpwr if profile & 1 else 0)
                put(lpwr + 0x11C0, cache if profile & 2 else 0)
                put(lpwr + 0x248, 1, 1)
                put(context + 4, 1 if profile & 4 else 0, 4)
                run("_nv033685rm", [gpu, gr, method, data, clear, clearvalue], [])
                submissions.append(
                    (method, data, clear, clearvalue, st["events"].copy(), st["prefix"].copy())
                )

    out_text = (
        "// Actual complete031747 predicates and055403/031747 polls.\n"
        "#[rustfmt::skip]\n"
        "const ORIGINAL_PROBES:&[(u32,u32,u32,u32,u32,u32,u32)]=&[\n"
        + "".join("(" + ",".join(map(str, row)) + "),\n" for row in probes)
        + "];\n#[rustfmt::skip]\n"
        "const ORIGINAL_WAITS:&[WaitCase]=&[\n"
        + "".join(
            "WaitCase{scenario:%d,mask:%d,interval:%d,extra:%s,index:%d,reset:%d,status:%d,value:%d,events:&[%s]},\n"
            % (
                sc,
                mask,
                iv,
                str(bool(ex)).lower(),
                ix,
                rs,
                status,
                val,
                ",".join("(%d,%d,%d)" % ev for ev in evs),
            )
            for sc, mask, iv, ex, ix, rs, status, val, evs in waits
        )
        + "];\n#[rustfmt::skip]\n"
        "const ORIGINAL_SUBMISSIONS:&[SubmitCase]=&[\n"
        + "".join(
            "SubmitCase{method:%d,data:%d,clear:%d,clear_value:%d,writes:&[%s]},\n"
            % (m, d, c, cv, ",".join("(%d,%d)" % (a, b) for _, a, b in ev))
            for m, d, c, cv, ev, _prefix in submissions
        )
        + "];\n"
    )
    write_or_check_text(
        ROOT / "src/nvidia/tests/data/fecs_mailbox_vectors.rs",
        out_text,
        options.check,
        "FECS mailbox Rust vectors",
    )
    report = {
        "scope": (
            "Complete031747 and055403+031747 in private Unicorn RAM. Registervalues, "
            "threadreset/timer/scheduling/optionalwork and failure-report services scripted; "
            "no GPU or actual timeout-provider execution. Complete033685 additionally executes "
            "scripted context/Lpwr query+flush/diagnostic services; Rust submit comparison "
            "covers register writes only, not implementation of its mandatory preparation provider."
        ),
        "artifact_sha256": DIGEST,
        "original_predicate_cases": len(probes),
        "original_wait_cases": len(waits),
        "original_submit_cases": len(submissions),
        "submit_scripted_prefix_traces": [p for *_, p in submissions],
        "REA_records": "reports/fecs-mailbox-rea/index.json",
        "vectors_sha256": hashlib.sha256(out_text.encode()).hexdigest(),
    }
    write_or_check_json(
        ROOT / "reports/fecs-mailbox-original.json",
        report,
        options.check,
        "FECS mailbox JSON report",
    )
    print(
        len(probes),
        "original predicates;",
        len(waits),
        "whole original polls;",
        len(submissions),
        "original submits",
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
