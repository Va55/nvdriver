#!/usr/bin/env python3
"""Run the original GV100 KernelGmmu function at +368 (_nv040937rm) and write an oracle.

Executed original code: _nv040937rm, reached through the pointer the original
KernelGmmu binder _nv005914rm stores at +368 with chip HAL 0x23 and RM HAL 2.

Fixture-supplied services: register read _nv053907rm and write _nv053912rm and
the diagnostics _nv047869rm and _nv046745rm. No hardware is involved.
"""
import bisect
from _binary_path import resolve_580_binary
import hashlib
import itertools
import json
from pathlib import Path
import struct

from elftools.elf.elffile import ELFFile
from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64, Uc
from unicorn.x86_const import (UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_RAX, UC_X86_REG_RBP,
                               UC_X86_REG_RCX, UC_X86_REG_RDI, UC_X86_REG_RDX, UC_X86_REG_RIP,
                               UC_X86_REG_RSI, UC_X86_REG_RSP)

ROOT = Path(__file__).resolve().parents[1]
ORIGINAL = resolve_580_binary()
DIGEST = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"
TEXT, DATA, STACK, STOP = 0x10000000, 0x30000000, 0x40000000, 0x50000000
GPU, GMMU, CHIP, RM, CHILD = DATA, DATA + 0x10000, DATA + 0x20000, DATA + 0x21000, DATA + 0x22000
ROOTS = ("_nv040937rm", "_nv005914rm")
HOOKED = ("_nv053907rm", "_nv053912rm", "_nv047869rm", "_nv046745rm")

assert hashlib.sha256(ORIGINAL.read_bytes()).hexdigest() == DIGEST
with ORIGINAL.open("rb") as stream:
    elf = ELFFile(stream)
    symbols = list(elf.get_section_by_name(".symtab").iter_symbols())
    by_name = {symbol.name: symbol for symbol in symbols}
    text = bytearray(elf.get_section_by_name(".text").data())
    text_section = elf.get_section_index(".text")
    starts = sorted((symbol["st_value"], symbol["st_size"], symbol.name) for symbol in symbols
                    if symbol["st_shndx"] == text_section and symbol["st_size"])
    relocations = sorted((relocation["r_offset"], relocation["r_info_type"],
                          relocation["r_info_sym"], relocation["r_addend"])
                         for relocation in elf.get_section_by_name(".rela.text").iter_relocations())

offsets = [entry[0] for entry in relocations]
entries = {symbol[0]: symbol[2] for symbol in starts}
executed, pending = [], list(ROOTS)
while pending:
    name = pending.pop()
    if name in executed or name in HOOKED:
        continue
    executed.append(name)
    start, size = by_name[name]["st_value"], by_name[name]["st_size"]
    for offset, kind, index, addend in relocations[bisect.bisect_left(offsets, start):
                                                   bisect.bisect_left(offsets, start + size)]:
        target = symbols[index]
        assert target["st_shndx"] == text_section, (name, target.name)
        # Follow direct calls and tail calls only, not stored pointers.
        if kind in (2, 4) and text[offset - 1] in (0xe8, 0xe9):
            callee = entries.get(target["st_value"] + addend + 4)
            if callee and callee not in HOOKED:
                pending.append(callee)
        value = TEXT + target["st_value"] + addend
        if kind in (2, 4):
            value -= TEXT + offset
        else:
            assert kind == 11, kind
        struct.pack_into("<i", text, offset, value)

cpu = Uc(UC_ARCH_X86, UC_MODE_64)
for address, size in ((TEXT, (len(text) + 4095) & ~4095), (DATA, 0x30000), (STACK, 0x10000),
                      (STOP, 0x1000)):
    cpu.mem_map(address, size)
cpu.mem_write(TEXT, bytes(text))
case, trace = {}, []


def leaf(name):
    def run(emu, address, size, unused):
        full = [emu.reg_read(register) for register in (
            UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX, UC_X86_REG_RCX, UC_X86_REG_R8,
            UC_X86_REG_R9)]
        low = [value & 0xffffffff for value in full]
        value = 0
        if name == "_nv053907rm":
            assert (full[0], low[1], low[2]) == (GPU + 0x4120, 0, 0), full
            value = case["reads"].pop(0)
            trace.append(f"r:{low[3]:x}:{value:x}")
        elif name == "_nv053912rm":
            assert (full[0], low[1], low[2]) == (GPU + 0x4120, 0, 0), full
            trace.append(f"w:{low[3]:x}:{low[4]:x}")
        elif name == "_nv047869rm":
            trace.append(f"log:{low[0]:x}:{low[1]:x}")
        else:
            trace.append(f"nv046745:{low[0]:x}")
        rsp = emu.reg_read(UC_X86_REG_RSP)
        emu.reg_write(UC_X86_REG_RSP, rsp + 8)
        emu.reg_write(UC_X86_REG_RAX, value)
        emu.reg_write(UC_X86_REG_RIP, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])
    return run


for hooked in HOOKED:
    entry = TEXT + by_name[hooked]["st_value"]
    cpu.hook_add(UC_HOOK_CODE, leaf(hooked), begin=entry, end=entry)


def call(address, *arguments):
    for register, argument in zip((UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX,
                                   UC_X86_REG_RCX), arguments, strict=False):
        cpu.reg_write(register, argument)
    rsp = STACK + 0xffc8
    cpu.reg_write(UC_X86_REG_RSP, rsp)
    cpu.reg_write(UC_X86_REG_RBP, STACK + 0x8000)
    cpu.mem_write(rsp, struct.pack("<Q", STOP))
    cpu.emu_start(address, STOP, count=400000)
    assert cpu.reg_read(UC_X86_REG_RIP) == STOP
    return cpu.reg_read(UC_X86_REG_RAX) & 0xffffffff


cpu.mem_write(CHIP + 0x10, struct.pack("<H", 0x23))
cpu.mem_write(RM + 0x10, struct.pack("<H", 2))
call(TEXT + by_name["_nv005914rm"]["st_value"], GMMU, CHIP, RM)
BODY = struct.unpack("<Q", cpu.mem_read(GMMU + 0x368, 8))[0]
assert entries[BODY - TEXT] == "_nv040937rm"
cpu.mem_write(GPU + 0x1e60, struct.pack("<Q", CHILD))
WATCHED = ((GPU, 0x10000), (GMMU, 0x10000), (CHILD, 0x1000))
rows, paths = [], {"index_0_rewrite": 0, "indexed": 0}


def run(index, byte_54=0, gpu_90e=0, gpu_4de2=0, reads=()):
    cpu.mem_write(CHILD + 0x54, bytes([byte_54]))
    cpu.mem_write(GPU + 0x90e, bytes([gpu_90e]))
    cpu.mem_write(GPU + 0x4de2, bytes([gpu_4de2]))
    case.update(reads=list(reads))
    trace.clear()
    before = [bytes(cpu.mem_read(base, size)) for base, size in WATCHED]
    # The fourth argument is not read by this body.
    result = call(BODY, GPU, GMMU, index, 0x5a)
    assert not case["reads"], (index, case["reads"])
    assert before == [bytes(cpu.mem_read(base, size)) for base, size in WATCHED]
    paths["index_0_rewrite" if len(reads) == 3 else "indexed"] += 1
    rows.append(f"{index:x} {byte_54:x} {gpu_90e:x} {gpu_4de2:x};"
                + " ".join(f"{value:x}" for value in reads) + f";{result:x};" + " ".join(trace))
    return result, list(trace)


# Physical first-open sequence of the original driver on a V100 (BAR0
# offsets), lines 37591 to 37596 of the per-GPU register transcript.
assert run(0, reads=(0x60002061, 0x60002061)) == (
    0x40c20, ["r:100e34:60002061", "w:100e34:60002061", "r:100e34:60002061"])
assert run(1, reads=(0x40001800, 0x40001800)) == (
    0x30000, ["r:100e48:40001800", "w:100e48:40001800", "r:100e48:40001800"])
VALUES = (0, 0x60002061, 0x40001800, 0xffffffff, 0x2800, 0x12345678, 0xbff02800)
for index, byte_54, gpu_90e, gpu_4de2 in itertools.product(
        (0, 1, 2, 3, 0x33333334, 0xffffffff), (0, 1), (0, 1), (0, 1)):
    if index == 0 and ((byte_54 and gpu_90e) or gpu_4de2):
        for reads in itertools.product(VALUES, VALUES, (0x2800, 0x60002800, 0xfffff, 0, 0x2801)):
            run(index, byte_54, gpu_90e, gpu_4de2, reads)
    else:
        for reads in itertools.product(VALUES, VALUES):
            run(index, byte_54, gpu_90e, gpu_4de2, reads)

assert all(paths.values()), paths
out = ROOT / "target/gpu-stage"
out.mkdir(parents=True, exist_ok=True)
oracle = "\n".join(rows) + "\n"
(out / "original-gmmu-fault-buffer-size.txt").write_text(oracle)
report = {
    "original_sha256": DIGEST, "chip_hal": "0x23", "rm_hal": 2, "executed": sorted(executed),
    "fixture_supplied": list(HOOKED), "bindings": {"KernelGmmu+0x368": "_nv040937rm"},
    "cases": len(rows), "cases_by_path": paths,
    "oracle": "target/gpu-stage/original-gmmu-fault-buffer-size.txt",
    "oracle_sha256": hashlib.sha256(oracle.encode()).hexdigest(),
    "scope": "Original GV100 KernelGmmu function at +368 with the binder-selected pointer. "
             "Register values and diagnostics are fixture-supplied; no hardware executed."}
(ROOT / "reports/gpu-gmmu-fault-buffer-size-original.json").write_text(
    json.dumps(report, indent=1) + "\n")
print(f"{len(rows)} original KernelGmmu +368 cases {paths}; executed {len(executed)} functions")
