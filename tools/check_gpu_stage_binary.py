#!/usr/bin/env python3
"""Run the original unicast GPU stage wrappers and write a comparison oracle.

Executed original code: _nv031503rm, _nv031501rm, _nv031502rm, the saved init
status writer _nv031486rm and the two PreInit gate predicates. The GPU lock,
the three stage bodies, the Load tail callees, the manager mutex and the
diagnostic sinks are fixture-supplied and only their call order and arguments
are recorded.
"""
import hashlib
from _binary_path import resolve_580_binary
import itertools
import json
from pathlib import Path
import struct

from elftools.elf.elffile import ELFFile
from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64, Uc
from unicorn.x86_const import (
    UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RCX, UC_X86_REG_RDI, UC_X86_REG_RDX,
    UC_X86_REG_RIP, UC_X86_REG_RSI, UC_X86_REG_RSP, UC_X86_REG_R8,
)

ROOT = Path(__file__).resolve().parents[1]
ORIGINAL = resolve_580_binary()
DIGEST = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"
TEXT, BSS, DATA, STACK, STOP = 0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000
GPU, LINK, RECORD, SYS = DATA, DATA + 0x8000, DATA + 0x9000, DATA + 0xa000
MANAGER, INSTANCE = DATA + 0x10000, DATA + 0x50000
INDIRECT, PRE_BODY, LOAD_BODY = STOP + 0x100, STOP + 0x200, STOP + 0x300
EXECUTED = ("_nv031503rm", "_nv031501rm", "_nv031502rm", "_nv031486rm",
            "_nv030927rm", "_nv030214rm")
HOOKED = ("_nv054115rm", "_nv054117rm", "_nv031215rm", "_nv052721rm", "_nv052725rm",
          "_nv047869rm", "_nv046745rm", "_nv046747rm", "_nv038618rm", "_nv033863rm",
          "_nv026825rm", "_nv060518rm")

assert hashlib.sha256(ORIGINAL.read_bytes()).hexdigest() == DIGEST
with ORIGINAL.open("rb") as stream:
    elf = ELFFile(stream)
    symbols = list(elf.get_section_by_name(".symtab").iter_symbols())
    by_name = {symbol.name: symbol for symbol in symbols}
    text = bytearray(elf.get_section_by_name(".text").data())
    text_section = elf.get_section_index(".text")
    bss_section = elf.get_section_index(".bss")
    bss_size = elf.get_section_by_name(".bss")["sh_size"]
    ranges = [(by_name[name]["st_value"], by_name[name]["st_size"]) for name in EXECUTED]
    for relocation in elf.get_section_by_name(".rela.text").iter_relocations():
        offset = relocation["r_offset"]
        if not any(start <= offset < start + size for start, size in ranges):
            continue
        kind = relocation["r_info_type"]
        target = symbols[relocation["r_info_sym"]]
        if target.name == "__x86_indirect_thunk_rax":
            address = INDIRECT
        elif target["st_shndx"] == bss_section:
            address = BSS + target["st_value"]
        else:
            assert target["st_shndx"] == text_section, target.name
            address = TEXT + target["st_value"]
        value = address + relocation["r_addend"]
        if kind in (2, 4):
            value -= TEXT + offset
        else:
            assert kind == 11, kind
        struct.pack_into("<i", text, offset, value)

cpu = Uc(UC_ARCH_X86, UC_MODE_64)
for address, size in ((TEXT, (len(text) + 4095) & ~4095), (BSS, (bss_size + 4095) & ~4095),
                      (DATA, 0x90000), (STACK, 0x10000), (STOP, 0x1000)):
    cpu.mem_map(address, size)
cpu.mem_write(TEXT, bytes(text))
SYSTEM_POINTER = BSS + by_name["_nv029075rm"]["st_value"]
INSTANCE_TABLE = BSS + by_name["_nv000672rm"]["st_value"]
INSTANCE_INDEX = 3


def write32(address, value):
    cpu.mem_write(address, struct.pack("<I", value & 0xffffffff))


def write64(address, value):
    cpu.mem_write(address, struct.pack("<Q", value))


def read32(address):
    return struct.unpack("<I", cpu.mem_read(address, 4))[0]


write64(SYSTEM_POINTER, SYS)
write64(SYS + 0x1e0, MANAGER)
write64(MANAGER + 0x948, 0x5eed)
write64(GPU + 0xb0, PRE_BODY)
write64(GPU + 0xb8, LOAD_BODY)
write32(GPU + 0xc9c, INSTANCE_INDEX)

case = {}
trace = []


def leave(emu, value=0):
    rsp = emu.reg_read(UC_X86_REG_RSP)
    emu.reg_write(UC_X86_REG_RSP, rsp + 8)
    emu.reg_write(UC_X86_REG_RAX, value)
    emu.reg_write(UC_X86_REG_RIP, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])


def leaf(name):
    def run(emu, address, size, unused):
        a, b, c, d, e = (emu.reg_read(r) & 0xffffffffffffffff for r in (
            UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX, UC_X86_REG_RCX, UC_X86_REG_R8))
        value = 0
        if name == "_nv054115rm":
            assert (a & 0xffffffff, b & 0xffffffff) == (0, 0x400000)
            trace.append("lock")
            value = case["lock"]
        elif name == "_nv054117rm":
            assert (a & 0xffffffff, b & 0xffffffff) == (0, 0)
            trace.append("unlock")
        elif name == "_nv031215rm":
            assert a == GPU
            trace.append("init")
            value = case["body"]
        elif name == "_nv052721rm":
            assert a == 0x5eed
            trace.append("mutex")
        elif name == "_nv052725rm":
            assert a == 0x5eed
            trace.append("unmutex")
        elif name == "_nv047869rm":
            assert a & 0xffffffff == 0xe3bb2f1
            code = b & 0xffffffff
            trace.append(f"d:{code:x}:{c & 0xffffffff:x}" if code & 0xf000 else f"d:{code:x}")
        elif name == "_nv046745rm":
            trace.append(f"a:{a & 0xffffffff:x}")
        elif name == "_nv046747rm":
            trace.append(f"s:{a & 0xffffffff:x}:{b & 0xffffffff:x}")
        elif name == "_nv038618rm":
            assert a == GPU
            trace.append("38618")
            value = case["p38618"]
        elif name == "_nv033863rm":
            assert (a, b & 0xffffffff) == (GPU, 0)
            trace.append("33863")
            value = RECORD if case["rec"] else 0
        elif name == "_nv026825rm":
            assert (a, b & 0xffffffff, c) == (GPU, 0, RECORD)
            trace.append(f"26825:{d & 0xffffffff:x}:{e & 0xff:x}")
            value = case["st26825"]
        elif name == "_nv060518rm":
            assert a == GPU
            trace.append("60518")
            value = case["st60518"]
        leave(emu, value)
    return run


def thunk(emu, address, size, unused):
    target = emu.reg_read(UC_X86_REG_RAX)
    assert emu.reg_read(UC_X86_REG_RDI) == GPU
    if target == PRE_BODY:
        trace.append("pre")
    else:
        assert target == LOAD_BODY
        trace.append(f"load:{emu.reg_read(UC_X86_REG_RSI) & 0xffffffff:x}")
    leave(emu, case["body"])


cpu.hook_add(UC_HOOK_CODE, thunk, begin=INDIRECT, end=INDIRECT)
for hooked in HOOKED:
    entry = TEXT + by_name[hooked]["st_value"]
    cpu.hook_add(UC_HOOK_CODE, leaf(hooked), begin=entry, end=entry)


def call(name, *arguments):
    for register, argument in zip((UC_X86_REG_RDI, UC_X86_REG_RSI), arguments, strict=False):
        cpu.reg_write(register, argument)
    rsp = STACK + 0xffc8
    cpu.reg_write(UC_X86_REG_RSP, rsp)
    cpu.reg_write(UC_X86_REG_RBP, STACK + 0x8000)
    write64(rsp, STOP)
    cpu.emu_start(TEXT + by_name[name]["st_value"], STOP, count=20000)
    assert cpu.reg_read(UC_X86_REG_RIP) == STOP, name
    return cpu.reg_read(UC_X86_REG_RAX) & 0xffffffff


FIELDS = ("op", "lock", "g908", "c915", "g917", "g918", "g91d", "body", "slot", "flags",
          "e01", "p38618", "rec", "w8", "c", "st26825", "f4de7", "f52f9", "entry",
          "st60518", "link", "mask", "sys")
DEFAULT = dict(op=0, lock=0, g908=0, c915=1, g917=0, g918=0, g91d=0, body=0, slot=5,
               flags=0, e01=0, p38618=0, rec=0, w8=0, c=0, st26825=0, f4de7=0, f52f9=0,
               entry=0, st60518=0, link=0, mask=1, sys=0)
SLOT_IDS = [0x100 + index for index in range(32)]
SLOT_IDS[9] = 0x105
rows = []


def run(**changes):
    case.clear()
    case.update(DEFAULT)
    case.update(changes)
    trace.clear()
    write32(GPU + 0x908, case["g908"])
    cpu.mem_write(GPU + 0x915, bytes([case["c915"]]))
    cpu.mem_write(GPU + 0x917, bytes([case["g917"]]))
    cpu.mem_write(GPU + 0x918, struct.pack("<H", case["g918"]))
    cpu.mem_write(GPU + 0x91d, bytes([case["g91d"]]))
    write32(GPU + 0xca4, 0xdead if case["slot"] == 0xff else 0x100 + case["slot"])
    cpu.mem_write(GPU + 0xe01, bytes([case["e01"]]))
    cpu.mem_write(GPU + 0x4de7, bytes([case["f4de7"]]))
    cpu.mem_write(GPU + 0x52f9, bytes([case["f52f9"]]))
    write32(RECORD + 8, case["w8"])
    cpu.mem_write(RECORD + 0xc, bytes([case["c"]]))
    write64(INSTANCE_TABLE + 8 * INSTANCE_INDEX, INSTANCE if case["entry"] else 0)
    cpu.mem_write(INSTANCE + 0x3b124, bytes([case["entry"] == 2]))
    write64(GPU + 0x2320, LINK if case["link"] else 0)
    cpu.mem_write(LINK + 0x298, bytes([case["link"] == 2]))
    write32(MANAGER + 0x95c, case["mask"])
    cpu.mem_write(MANAGER + 0x3f448, bytes([case["sys"]]))
    for index, gpu_id in enumerate(SLOT_IDS):
        base = MANAGER + 0x48 + index * 0x48
        write32(base, gpu_id)
        cpu.mem_write(base + 0x10, bytes(1))
        write32(base + 0x28, 0xa5a5a5a5)
    name = ("_nv031503rm", "_nv031501rm", "_nv031502rm")[case["op"]]
    arguments = (GPU, case["flags"]) if case["op"] == 2 else (GPU,)
    status = call(name, *arguments)
    attempted = [index for index in range(32)
                 if cpu.mem_read(MANAGER + 0x48 + index * 0x48 + 0x10, 1)[0]]
    assert len(attempted) <= 1
    untouched = [index for index in range(32) if index not in attempted]
    assert all(read32(MANAGER + 0x48 + index * 0x48 + 0x28) == 0xa5a5a5a5 for index in untouched)
    recorded = attempted[0] if attempted else 0xff
    saved = read32(MANAGER + 0x48 + recorded * 0x48 + 0x28) if attempted else 0
    outputs = (status, recorded, saved, cpu.mem_read(MANAGER + 0x3f448, 1)[0])
    rows.append(" ".join(f"{case[field]:x}" for field in FIELDS) + ";" +
                " ".join(f"{value:x}" for value in outputs) + ";" + " ".join(trace))


for lock, g908, c915, g917, g918, g91d, body, slot in itertools.product(
    (0, 0x2f), (0, 0xff, 0x100, 0x800000, 0x1000000), (0, 1), (0, 1), (0, 1, 0x100),
    (0, 1), (0, 0x56, 0x51), (0, 5, 31, 0xff)
):
    run(op=0, lock=lock, g908=g908, c915=c915, g917=g917, g918=g918, g91d=g91d,
        body=body, slot=slot)
pre_cases = len(rows)
for lock, body, slot in itertools.product((0, 0x2f), (0, 0x56, 0x51), (0, 5, 31, 0xff)):
    run(op=1, lock=lock, body=body, slot=slot)
init_cases = len(rows) - pre_cases
for lock, body, flags, slot in itertools.product((0, 0x2f), (0, 0x51), (0, 5), (5, 0xff)):
    if (lock, body) != (0, 0):
        run(op=2, lock=lock, body=body, flags=flags, slot=slot)
for e01, p38618, (rec, w8, c), st26825, f4de7, f52f9, entry, st60518, link, mask, sys in (
    itertools.product((0, 1), (0, 1), ((0, 0, 0), (1, 0, 9), (1, 3, 7)), (0, 0x1f), (0, 1),
                      (0, 1), (0, 1, 2), (0, 0x40), (0, 1, 2), (0, 1, 3, 0x80000000), (0, 1))
):
    run(op=2, flags=5, e01=e01, p38618=p38618, rec=rec, w8=w8, c=c, st26825=st26825,
        f4de7=f4de7, f52f9=f52f9, entry=entry, st60518=st60518, link=link, mask=mask, sys=sys)
load_cases = len(rows) - pre_cases - init_cases

out = ROOT / "target/gpu-stage"
out.mkdir(parents=True, exist_ok=True)
oracle = "\n".join(rows) + "\n"
(out / "original-stage.txt").write_text(oracle)
report = {
    "original_sha256": DIGEST,
    "executed": list(EXECUTED),
    "fixture_supplied": list(HOOKED) + ["GPU+b0 body", "GPU+b8 body"],
    "pre_init_cases": pre_cases, "init_cases": init_cases, "load_cases": load_cases,
    "oracle": "target/gpu-stage/original-stage.txt",
    "oracle_sha256": hashlib.sha256(oracle.encode()).hexdigest(),
    "scope": "Original lock interval, PreInit gate, Load tail ordering and saved init status. "
             "The lock, stage bodies, tail callees, manager mutex and diagnostics are "
             "fixture-supplied; no hardware or engine behavior is exercised.",
}
(ROOT / "reports/gpu-stage-original.json").write_text(json.dumps(report, indent=2) + "\n")
print(f"{pre_cases} PreInit, {init_cases} Init and {load_cases} Load original stage cases")
