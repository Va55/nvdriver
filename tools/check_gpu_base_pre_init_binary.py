#!/usr/bin/env python3
"""Run the original base GPU PreInit pass _nv031220rm and write an oracle.

Only _nv031220rm itself executes. Every callee is fixture-supplied: the oracle
records call order, arguments and the GPU fields the pass writes. It proves the
pass's control flow, not the behavior of any callee or engine.
"""
import hashlib
from _binary_path import resolve_580_binary
import json
from pathlib import Path
import random
import struct

from elftools.elf.elffile import ELFFile
from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64, Uc
from unicorn.x86_const import (
    UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RCX, UC_X86_REG_RDI, UC_X86_REG_RDX,
    UC_X86_REG_RIP, UC_X86_REG_RSI, UC_X86_REG_RSP, UC_X86_REG_R8, UC_X86_REG_R9,
)

ROOT = Path(__file__).resolve().parents[1]
ORIGINAL = resolve_580_binary()
DIGEST = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"
TEXT, BSS, DATA, STACK, STOP = 0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000
GPU, SYS, FIRMWARE, GUEST = DATA, DATA + 0x8000, DATA + 0x10000, DATA + 0x70000
RMAPI, CHIP, LIST, DESCRIPTORS, CLASSES = (DATA + 0x71000, DATA + 0x72000, DATA + 0x73000,
                                           DATA + 0x74000, DATA + 0x75000)
ENGINES, VTABLE = DATA + 0x76000, DATA + 0x7f000
CLIENT_OBJECT, SUBDEVICE_OBJECT = 0x1111222233334444, 0x5555666677778888
INDIRECT = STOP + 0x100
SLOTS = {name: STOP + 0x200 + 0x10 * index for index, name in enumerate(
    ("brand", "rtd3", "selfhost", "sink", "ctrl", "falcons", "mig", "present", "retained",
     "optimus"))}
GPU_SLOTS = {0x118: "brand", 0x120: "rtd3", 0x450: "selfhost", 0x4298: "ctrl", 0x148: "falcons",
             0x460: "mig", 0x130: "retained", 0x468: "optimus"}
DESTROY_OFFSET = 0x5d4250
HOOKED = ("_nv006750rm", "_nv030279rm", "_nv054113rm", "_nv054215rm", "_nv054239rm",
          "_nv047869rm", "_nv046752rm", "_nv052687rm", "_nv052705rm", "_nv030236rm",
          "_nv030184rm", "_nv042366rm", "_nv030522rm", "_nv030262rm", "_nv030260rm",
          "_nv046747rm", "_nv046745rm", "_nv026840rm", "_nv026850rm", "_nv026839rm",
          "_nv030928rm", "_nv054281rm", "_nv056331rm", "_nv058711rm", "_nv031235rm",
          "_nv047868rm", "_nv030463rm", "_nv030258rm", "_nv052701rm", "_nv013534rm")
INITIAL = {0x423c: 0x70000001, 0x4240: 0x70000002, 0x4244: 0x70000003, 0x4248: 0x70000004,
           0xcec: 0x70000005, 0xcf4: 0x70000006, 0xcf8: 0x70000007}

assert hashlib.sha256(ORIGINAL.read_bytes()).hexdigest() == DIGEST
with ORIGINAL.open("rb") as stream:
    elf = ELFFile(stream)
    symbols = list(elf.get_section_by_name(".symtab").iter_symbols())
    by_name = {symbol.name: symbol for symbol in symbols}
    text = bytearray(elf.get_section_by_name(".text").data())
    text_section = elf.get_section_index(".text")
    bss_section = elf.get_section_index(".bss")
    bss_size = elf.get_section_by_name(".bss")["sh_size"]
    start, size = by_name["_nv031220rm"]["st_value"], by_name["_nv031220rm"]["st_size"]
    for relocation in elf.get_section_by_name(".rela.text").iter_relocations():
        offset = relocation["r_offset"]
        if not start <= offset < start + size:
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
assert by_name["_nv013534rm"]["st_shndx"] == text_section

cpu = Uc(UC_ARCH_X86, UC_MODE_64)
for address, length in ((TEXT, (len(text) + 4095) & ~4095), (BSS, (bss_size + 4095) & ~4095),
                        (DATA, 0x80000), (STACK, 0x10000), (STOP, 0x1000)):
    cpu.mem_map(address, length)
cpu.mem_write(TEXT, bytes(text))
RESOURCE_SERVER = BSS + by_name["_nv029076rm"]["st_value"]


def write32(address, value):
    cpu.mem_write(address, struct.pack("<I", value & 0xffffffff))


def write64(address, value):
    cpu.mem_write(address, struct.pack("<Q", value))


def read32(address):
    return struct.unpack("<I", cpu.mem_read(address, 4))[0]


def read64(address):
    return struct.unpack("<Q", cpu.mem_read(address, 8))[0]


write64(BSS + by_name["_nv029075rm"]["st_value"], SYS)
write64(RMAPI + 8, SLOTS["sink"])
write64(VTABLE + 0x98, SLOTS["present"])
for slot, name in GPU_SLOTS.items():
    write64(GPU + slot, SLOTS[name])
write64(GPU + 0xda0, DESCRIPTORS)
write64(GPU + 0xd90, CLASSES)

case = {}
trace = []
engines = {}
list_calls = 0


def engine_key(pointer):
    for key, address in engines.items():
        if address == pointer:
            return key
    raise AssertionError(hex(pointer))


def descriptor_row(key):
    for row in case["D"]:
        if row[0] == key:
            return row
    raise AssertionError(hex(key))


def leave(emu, value=0):
    rsp = emu.reg_read(UC_X86_REG_RSP)
    emu.reg_write(UC_X86_REG_RSP, rsp + 8)
    emu.reg_write(UC_X86_REG_RAX, value)
    emu.reg_write(UC_X86_REG_RIP, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])


def arguments(emu):
    return [emu.reg_read(register) for register in (
        UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX, UC_X86_REG_RCX, UC_X86_REG_R8,
        UC_X86_REG_R9)]


def low(value):
    return value & 0xffffffff


def leaf(name):
    def run(emu, address, size, unused):
        global list_calls
        a, b, c, d, e, f = arguments(emu)
        value = 0
        if name == "_nv006750rm":
            assert (a, b, low(c), d) == (GPU + 0x4118, GPU, 0, GPU)
            trace.append("tracker")
            value = case["tracker"]
        elif name == "_nv030279rm":
            trace.append("30279")
        elif name == "_nv054113rm":
            trace.append("owner")
            value = case["owner"]
        elif name == "_nv054215rm":
            assert c == GPU
            trace.append(f"54215:{low(a):x}:{low(b):x}")
        elif name == "_nv054239rm":
            assert low(a) == 4
            value = RMAPI
        elif name == "_nv054281rm":
            assert (a, b, c, d, e) == (RMAPI, GPU, GPU + 0x423c, GPU + 0x4240, GPU + 0x4244)
            trace.append("alloc")
            value = case["alloc"]
            if value == 0:
                for target, handle in zip((c, d, e), (0xc1d00001, 0xc1d00002, 0xc1d00003), strict=True):
                    write32(target, handle)
        elif name == "_nv056331rm":
            assert (a, c) == (RESOURCE_SERVER, GPU + 0x4258)
            trace.append(f"client:{low(b):x}")
            value = case["client"]
            if value == 0:
                write64(c, CLIENT_OBJECT)
        elif name == "_nv058711rm":
            assert c == GPU + 0x4250
            trace.append(f"subdev:{a:x}:{low(b):x}")
            value = case["subdev"]
            if value == 0:
                write64(c, SUBDEVICE_OBJECT)
        elif name == "_nv013534rm":
            assert a == GPU
            trace.append("free")
        elif name == "_nv052687rm":
            if low(a) == 0x58:
                trace.append("chipalloc")
                value = CHIP if case["chipalloc"] else 0
                cpu.mem_write(CHIP, b"\xee" * 0x58)
            else:
                trace.append(f"lalloc:{low(a):x}")
                value = LIST
        elif name == "_nv052705rm":
            assert (a, low(b), low(c)) == (CHIP, 0, 0x58)
            emu.mem_write(a, bytes(0x58))
            value = a
        elif name == "_nv052701rm":
            trace.append("chipfree" if a == CHIP else "lfree")
            assert a in (CHIP, LIST)
        elif name == "_nv030236rm":
            trace.append("map")
            value = case["map"]
        elif name == "_nv030184rm":
            trace.append("video")
            value = case["video"]
        elif name == "_nv042366rm":
            trace.append("42366")
            value = case["s42366"]
        elif name == "_nv030522rm":
            assert a == GPU
            trace.append(f"e:{low(b):x}")
            value = engines.get(low(b), 0)
        elif name == "_nv030262rm":
            assert a == GPU
            trace.append(f"delcls:{low(b):x}")
            value = descriptor_row(low(b))[4]
        elif name == "_nv030260rm":
            assert a == GPU
            trace.append(f"30260:{low(b):x}")
            value = next(row[3] for row in case["C"] if row[0] == low(b))
        elif name == "_nv031235rm":
            trace.append("31235")
            value = case["s31235"]
        elif name == "_nv026840rm":
            assert low(b) == 2
            trace.append(f"pre:{engine_key(a):x}")
        elif name == "_nv026839rm":
            assert low(b) == 2
            trace.append(f"post:{engine_key(a):x}")
        elif name == "_nv026850rm":
            assert a == GPU
            key = engine_key(b)
            trace.append(f"preinit:{key:x}")
            value = descriptor_row(key)[5]
        elif name == "_nv030463rm":
            assert a == GPU
            st1, count1, st2, count2, items = case["L"]
            if c == 0:
                trace.append(f"lcount:{low(d):x}")
                value = st1
                if st1 == 0:
                    write32(b, count1)
            else:
                assert c == LIST
                trace.append(f"lfill:{low(d):x}")
                value = st2
                if st2 == 0:
                    write32(b, count2)
                    for index, item in enumerate(items):
                        write32(LIST + 4 * index, item)
            list_calls += 1
        elif name == "_nv030258rm":
            assert a == GPU
            trace.append(f"del:{low(b):x}")
        elif name == "_nv030928rm":
            trace.append("30928")
            value = case["p30928"]
        elif name == "_nv047869rm":
            assert low(a) == 0xe813abb
            code = low(b)
            trace.append(f"d:{code:x}:{low(c):x}" if code & 0xf000 else f"d:{code:x}")
        elif name == "_nv047868rm":
            assert low(a) == 0xe813abb
            trace.append(f"n:{low(b):x}")
        elif name == "_nv046745rm":
            trace.append(f"a:{low(a):x}")
        elif name == "_nv046747rm":
            trace.append(f"s:{low(a):x}:{low(b):x}")
        elif name == "_nv046752rm":
            assert low(a) == 4
            trace.append(f"l4:{low(b):x}:{low(c):x}")
        leave(emu, value)
    return run


def destroy(emu, address, size, unused):
    a, b = arguments(emu)[:2]
    assert a == GPU
    key = engine_key(b)
    trace.append(f"destroy:{key:x}")
    del engines[key]
    leave(emu)


def thunk(emu, address, size, unused):
    target = emu.reg_read(UC_X86_REG_RAX)
    name = next(name for name, slot in SLOTS.items() if slot == target)
    a, b, c, d, e, f = arguments(emu)
    value = 0
    if name == "brand":
        trace.append("brand")
        value = case["brand"]
    elif name in ("rtd3", "selfhost", "optimus"):
        assert a == GPU
        trace.append(name)
    elif name == "sink":
        assert (a, low(b), low(c), low(d), low(e), f) == (RMAPI, 0, 0, 0, 0, GPU + 0x4248)
        trace.append("sink")
        value = case["sink"]
        if value == 0:
            write32(f, 0xc1d00004)
    elif name == "ctrl":
        assert (a, low(d), e, low(f)) == (GPU + 0x4260, 0x20800a36, CHIP, 0x58)
        assert bytes(emu.mem_read(CHIP, 0x58)) == bytes(0x58)
        trace.append(f"ctrl:{low(b):x}:{low(c):x}")
        value = case["ctrl"]
        if value == 0:
            emu.mem_write(CHIP, b"\x5a")
            for offset, word in ((0xc, 0x1db410de), (0x10, 0x121210de), (0x14, 0xa1)):
                write32(CHIP + offset, word)
    elif name == "falcons":
        trace.append("falcons")
        value = case["falcons"]
    elif name == "mig":
        trace.append("mig")
        value = case["migvalid"]
    elif name == "present":
        assert a == GPU
        key = engine_key(b)
        trace.append(f"present:{key:x}")
        value = descriptor_row(key)[3]
    elif name == "retained":
        assert (a, low(c)) == (GPU, 0)
        trace.append(f"retained:{low(b):x}")
        value = next(row[2] for row in case["C"] if row[0] == low(b))
    leave(emu, value)


cpu.hook_add(UC_HOOK_CODE, thunk, begin=INDIRECT, end=INDIRECT)
cpu.hook_add(UC_HOOK_CODE, destroy, begin=TEXT + DESTROY_OFFSET, end=TEXT + DESTROY_OFFSET)
for hooked in HOOKED:
    entry = TEXT + by_name[hooked]["st_value"]
    assert entry != TEXT + DESTROY_OFFSET
    cpu.hook_add(UC_HOOK_CODE, leaf(hooked), begin=entry, end=entry)

SCALARS = ("e00", "sys7e", "owner", "tracker", "brand", "h1fa0", "alloc", "client", "subdev",
           "g1fa8", "sink", "chipalloc", "ctrl", "map", "falcons", "video", "mig", "migvalid",
           "s42366", "s31235", "p30928")
DEFAULT = dict(e00=0, sys7e=0, owner=1, tracker=0, brand=0, h1fa0=1, alloc=0, client=0,
               subdev=0, g1fa8=1, sink=0, chipalloc=1, ctrl=0, map=0, falcons=0, video=0, mig=0,
               migvalid=1, s42366=0, s31235=0, p30928=1, D=[], C=[], L=(0, 0, 0, 0, ()))
rows = []


def run(**changes):
    global list_calls
    case.clear()
    case.update(DEFAULT)
    case.update(changes)
    trace.clear()
    engines.clear()
    list_calls = 0
    write32(GPU + 0xe00, case["e00"])
    cpu.mem_write(SYS + 0x7e, bytes([case["sys7e"]]))
    write64(GPU + 0x1fa0, FIRMWARE if case["h1fa0"] else 0)
    for offset, word in ((0x5d828, 0xf1000001), (0x5d82c, 0xf1000002), (0x5d830, 0xf1000003)):
        write32(FIRMWARE + offset, word)
    write64(GPU + 0x1fa8, GUEST if case["g1fa8"] else 0)
    write32(GUEST + 0x110, 0xc1e00077)
    for offset, word in INITIAL.items():
        write32(GPU + offset, word)
    write64(GPU + 0x4250, 0)
    write64(GPU + 0x4258, 0)
    write64(GPU + 0x4358, 0)
    cpu.mem_write(GPU + 0xd38, b"\x77")
    cpu.mem_write(GPU + 0x92d, bytes([case["mig"]]))
    cpu.mem_write(GPU + 0x931, b"\x01")
    cpu.mem_write(GPU + 0x52f4, b"\x00")
    write32(GPU + 0xdc0, len(case["D"]))
    for index, (descriptor, present, byte48, *_rest) in enumerate(case["D"]):
        write32(DESCRIPTORS + 4 * index, descriptor)
        if present:
            pointer = ENGINES + 0x100 * index
            write64(pointer, VTABLE)
            cpu.mem_write(pointer + 0x48, bytes([byte48]))
            engines[descriptor] = pointer
    write32(GPU + 0xd98, len(case["C"]))
    for index, (class_id, present, *_rest) in enumerate(case["C"]):
        write32(CLASSES + 8 * index, 0xabababab)
        write32(CLASSES + 8 * index + 4, class_id)
        if present:
            engines[class_id] = ENGINES + 0x4000 + 0x100 * index
    rsp = STACK + 0xffc8
    cpu.reg_write(UC_X86_REG_RDI, GPU)
    cpu.reg_write(UC_X86_REG_RSP, rsp)
    cpu.reg_write(UC_X86_REG_RBP, STACK + 0x8000)
    write64(rsp, STOP)
    cpu.emu_start(TEXT + by_name["_nv031220rm"]["st_value"], STOP, count=200000)
    assert cpu.reg_read(UC_X86_REG_RIP) == STOP
    status = cpu.reg_read(UC_X86_REG_RAX) & 0xffffffff
    outputs = [status] + [read32(GPU + offset) for offset in (0x423c, 0x4240, 0x4244, 0x4248)]
    outputs += [read64(GPU + 0x4250), read64(GPU + 0x4258), int(read64(GPU + 0x4358) != 0)]
    outputs += [cpu.mem_read(GPU + 0xd38, 1)[0]]
    outputs += [read32(GPU + offset) for offset in (0xcec, 0xcf4, 0xcf8)]
    outputs += [cpu.mem_read(GPU + offset, 1)[0] for offset in (0x92d, 0x931, 0x52f4)]
    st1, count1, st2, count2, items = case["L"]
    fields = [f"{name}={case[name]:x}" for name in SCALARS]
    fields.append("D=" + ",".join(":".join(f"{value:x}" for value in row) for row in case["D"]))
    fields.append("C=" + ",".join(":".join(f"{value:x}" for value in row) for row in case["C"]))
    fields.append("L=" + ":".join(f"{value:x}" for value in (st1, count1, st2, count2, *items)))
    rows.append(" ".join(fields) + ";" + " ".join(f"{value:x}" for value in outputs) + ";" +
                " ".join(trace))


MODES = (0, 1, 0x100, 0x101, 0x10000, 0x10001, 0x10100)
FAILURES = (("tracker", 0x51), ("brand", 0x56), ("owner", 0), ("alloc", 0x51), ("client", 0x1f),
            ("subdev", 0x57), ("h1fa0", 0), ("g1fa8", 0), ("sink", 0x1a), ("chipalloc", 0),
            ("ctrl", 0x56), ("map", 0x51), ("falcons", 0x40), ("video", 0x1f), ("s42366", 0x56),
            ("migvalid", 0), ("s31235", 0x40), ("p30928", 0))
for mode in MODES:
    for sys7e in (0, 1):
        for mig in (0, 1):
            run(e00=mode, sys7e=sys7e, mig=mig)
            for name, value in FAILURES:
                run(**{"e00": mode, "sys7e": sys7e, "mig": mig, name: value})
scalar_cases = len(rows)

generator = random.Random(580178)
SPECIAL = (0x55952e00, 0xa576e200, 0x0e163900, 0xb33b1500, 0xb33b1501, 0x7ef3cb00)
STATUSES = (0, 0, 0, 0x56, 0x56, 0x51, 0x1f)
for _ in range(1500):
    pool = list(SPECIAL) + [0x10000100 + 0x100 * index for index in range(8)]
    generator.shuffle(pool)
    descriptors = [(descriptor, generator.randrange(4) != 0, generator.randrange(5) == 0,
                    generator.randrange(4) != 0, generator.choice((0, 0, 0, 0x40)),
                    generator.choice(STATUSES))
                   for descriptor in pool[:generator.randrange(0, 9)]]
    descriptors = [tuple(int(value) for value in row) for row in descriptors]
    used = {row[0] for row in descriptors}
    class_pool = [0x20000200 + 0x100 * index for index in range(5)] + [
        0xb33b1502, 0x7ef3cb00, 0x7ef3cb01]
    generator.shuffle(class_pool)
    classes = [(class_id, int(generator.randrange(3) == 0), int(generator.randrange(2)),
                generator.choice((0, 0, 0, 0x51)))
               for class_id in class_pool[:generator.randrange(0, 6)] if class_id not in used]
    count = generator.randrange(0, 4)
    listing = (generator.choice((0, 0, 0x56)), count, generator.choice((0, 0, 0x51)),
               generator.choice((count, count, 0, 1)), (0x73, 0x7d, 0x9070, 0x9170))
    listing = (*listing[:3], min(listing[3], 4), listing[4])
    run(e00=generator.choice(MODES), sys7e=generator.randrange(2), D=descriptors, C=classes,
        L=listing, s31235=generator.choice((0, 0, 0, 0x40)), p30928=generator.randrange(2),
        mig=generator.randrange(2))
engine_cases = len(rows) - scalar_cases

out = ROOT / "target/gpu-stage"
out.mkdir(parents=True, exist_ok=True)
oracle = "\n".join(rows) + "\n"
(out / "original-base-pre-init.txt").write_text(oracle)
report = {
    "original_sha256": DIGEST,
    "executed": ["_nv031220rm"],
    "fixture_supplied": sorted(HOOKED) + ["text+5d4250 (engine destroy)"] +
                        [f"GPU+{slot:x}" for slot in sorted(GPU_SLOTS)] +
                        ["RM API +8", "engine vtable +98"],
    "scalar_cases": scalar_cases, "engine_list_cases": engine_cases,
    "random_seed": 580178,
    "oracle": "target/gpu-stage/original-base-pre-init.txt",
    "oracle_sha256": hashlib.sha256(oracle.encode()).hexdigest(),
    "scope": "Original control flow of the base PreInit pass: internal object allocation, chip "
             "information, engine removal and the per-engine PreInit loop. All callees are "
             "fixture-supplied, so no callee, engine or hardware behavior is exercised.",
}
(ROOT / "reports/gpu-base-pre-init-original.json").write_text(json.dumps(report, indent=2) + "\n")
print(f"{scalar_cases} scalar and {engine_cases} engine-list original base PreInit cases")
