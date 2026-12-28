#!/usr/bin/env python3
"""Run the original GV100 OBJBUS stage bodies and write a comparison oracle.

Executed original code: the GV100 HAL binder _nv005953rm, ConstructEngine
_nv018445rm, StatePreInitLocked _nv018656rm, StateInitLocked _nv018653rm,
StateLoad _nv018654rm, StatePostLoad _nv018655rm, the functions the binder
stores in the OBJBUS slots those bodies call, and every direct callee that is
part of their own logic. Register access, the registry, other objects'
methods, GPU-object slots and diagnostics are fixture-supplied. No hardware
is involved.
"""
import bisect
from _binary_path import resolve_580_binary
import collections
import hashlib
import itertools
import json
from pathlib import Path
import struct

from elftools.elf.elffile import ELFFile
from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64, Uc
from unicorn.x86_const import (UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_R11, UC_X86_REG_RAX,
                               UC_X86_REG_RBP, UC_X86_REG_RCX, UC_X86_REG_RDI, UC_X86_REG_RDX,
                               UC_X86_REG_RIP, UC_X86_REG_RSI, UC_X86_REG_RSP)

ROOT = Path(__file__).resolve().parents[1]
ORIGINAL = resolve_580_binary()
DIGEST = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"
TEXT, RODATA, DATA, STACK, STOP = 0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000
GPU, BUS, CHIP, RM = DATA, DATA + 0x10000, DATA + 0x20000, DATA + 0x21000
OBJ_1F80, OBJ_1EC0, OBJ_1FB8, OBJ_1F90, OBJ_22C8, OBJ_11D8, DESC = (
    DATA + 0x22000, DATA + 0x23000, DATA + 0x28000, DATA + 0x29000, DATA + 0x2a000,
    DATA + 0x2c000, DATA + 0x2d000)
INDIRECT_RAX, INDIRECT_R11 = STOP + 0x100, STOP + 0x110
SLOT_168, SLOT_4E8, SLOT_598, SLOT_5C8 = STOP + 0x200, STOP + 0x210, STOP + 0x220, STOP + 0x230
FILL = 0x77
BODIES = (("c", "_nv018445rm"), ("p", "_nv018656rm"), ("i", "_nv018653rm"),
          ("l", "_nv018654rm"), ("o", "_nv018655rm"))
# The binder only stores pointers, so the functions it selects are listed.
SLOTS = {"0x188": "_nv018574rm", "0x1a8": "_nv018683rm", "0x210": "_nv018450rm",
         "0x220": "_nv018640rm", "0x228": "_nv018636rm", "0x230": "_nv018641rm",
         "0x300": "_nv018541rm", "0x308": "_nv018459rm", "0x358": "_nv018545rm",
         "0x370": "_nv018468rm", "0x458": "_nv018539rm"}
ROOTS = tuple(name for _, name in BODIES) + ("_nv005953rm",) + tuple(SLOTS.values())
HOOKED = ("_nv053907rm", "_nv053912rm", "_nv049786rm", "_nv047869rm", "_nv046745rm",
          "_nv046747rm", "_nv046752rm", "_nv034073rm", "_nv030976rm", "_nv043721rm",
          "_nv040815rm", "_nv039553rm", "_nv036619rm", "_nv019282rm", "_nv019141rm",
          "_nv045461rm")
KEYS = (b"RmDisableFastFlush", b"RmXalEpEgressForward", b"RmFbhubRelaxedOrderingOverride")

assert hashlib.sha256(ORIGINAL.read_bytes()).hexdigest() == DIGEST
with ORIGINAL.open("rb") as stream:
    elf = ELFFile(stream)
    symbols = list(elf.get_section_by_name(".symtab").iter_symbols())
    by_name = {symbol.name: symbol for symbol in symbols}
    text = bytearray(elf.get_section_by_name(".text").data())
    rodata = elf.get_section_by_name(".rodata").data()
    text_section, rodata_section = (elf.get_section_index(name) for name in (".text", ".rodata"))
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
        if target.name == "__x86_indirect_thunk_rax":
            address = INDIRECT_RAX
        elif target.name == "__x86_indirect_thunk_r11":
            address = INDIRECT_R11
        elif target["st_shndx"] == rodata_section:
            address = RODATA + target["st_value"]
        else:
            assert target["st_shndx"] == text_section, (name, target.name)
            address = TEXT + target["st_value"]
            # Follow direct calls and tail calls only, not stored pointers.
            if kind in (2, 4) and text[offset - 1] in (0xe8, 0xe9):
                callee = entries.get(target["st_value"] + addend + 4)
                if callee and callee not in HOOKED:
                    pending.append(callee)
        value = address + addend
        if kind in (2, 4):
            value -= TEXT + offset
        else:
            assert kind == 11, kind
        struct.pack_into("<i", text, offset, value)

cpu = Uc(UC_ARCH_X86, UC_MODE_64)
for address, data in ((TEXT, bytes(text)), (RODATA, bytes(rodata))):
    cpu.mem_map(address, (len(data) + 4095) & ~4095)
    cpu.mem_write(address, data)
for address, size in ((DATA, 0x30000), (STACK, 0x10000), (STOP, 0x1000)):
    cpu.mem_map(address, size)
case, trace = {}, []
branches = collections.Counter()
entered = collections.Counter()


def leave(emu, value=0):
    rsp = emu.reg_read(UC_X86_REG_RSP)
    emu.reg_write(UC_X86_REG_RSP, rsp + 8)
    emu.reg_write(UC_X86_REG_RAX, value)
    emu.reg_write(UC_X86_REG_RIP, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])


def leaf(name):
    def run(emu, address, size, unused):
        full = [emu.reg_read(register) for register in (
            UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX, UC_X86_REG_RCX, UC_X86_REG_R8,
            UC_X86_REG_R9)]
        a, b, c, d, e, f = full
        low = [value & 0xffffffff for value in full]
        value = 0
        entered[name] += 1
        if name == "_nv053907rm":
            assert (a, low[1], low[2], low[4]) == (GPU + 0x4120, 0, 0, 0)
            value = case["reads"].pop(0)
            trace.append(f"r:{low[3]:x}:{value:x}")
        elif name == "_nv053912rm":
            assert (a, low[1], low[2], low[5]) == (GPU + 0x4120, 0, 0, 0)
            trace.append(f"w:{low[3]:x}:{low[4]:x}")
        elif name == "_nv049786rm":
            assert a == GPU
            key = bytes(emu.mem_read(b, 40)).split(b"\0")[0]
            assert key in KEYS, key
            status, word = case["registry"][key.decode()]
            trace.append(f"reg:{key.decode()}")
            if status == 0:
                emu.mem_write(c, struct.pack("<I", word))
            value = status
        elif name == "_nv047869rm":
            # Variadic: the extra arguments are recorded where the body sets them.
            extra = {0x5f1000: 1, 0x641000: 1, 0x9ac1000: 1, 0x2c01110: 3}.get(low[1], 0)
            trace.append(":".join(["log"] + [f"{word:x}" for word in low[:2 + extra]]))
        elif name == "_nv046745rm":
            trace.append(f"assert:{low[0]:x}")
        elif name == "_nv046747rm":
            trace.append(f"nv046747:{low[0]:x}:{low[1]:x}")
        elif name == "_nv046752rm":
            trace.append(f"nv046752:{low[0]:x}:{low[1]:x}:{low[2]:x}")
        elif name == "_nv034073rm":
            assert (a, b) == (GPU, OBJ_1FB8)
            trace.append(f"nv034073:{low[2]:x}:{low[3]:x}:{low[4]:x}:{low[5]:x}")
            value = 0x33
        elif name == "_nv030976rm":
            assert a == GPU
            trace.append(f"nv030976:{low[1]:x}")
            value = 0x33
        elif name == "_nv043721rm":
            assert (a, low[1], c) == (DESC, 1, 0)
            trace.append("bar2_address")
            value = case["address"]
        elif name == "_nv040815rm":
            assert (a, b) == (OBJ_1F90, DESC)
            trace.append("bar2_aperture")
            # Only the low byte is used by the caller.
            value = 0xffffff00 | case["aperture"]
        elif name == "_nv039553rm":
            assert (a, b) == (GPU, OBJ_1F80)
            trace.append("nv039553")
            value = 0x33
        elif name == "_nv036619rm":
            trace.append("vgx")
            # Only the low byte is tested by the caller.
            value = 0xffffff00 | case["vgx"]
        elif name in ("_nv019282rm", "_nv019141rm"):
            assert (a, b) == (GPU, OBJ_11D8)
            old = emu.mem_read(d, 1)[0]
            trace.append(f"{name[1:9]}:{low[2]:x}:{old:x}")
            # The fixture changes the shared byte to prove it is passed on.
            emu.mem_write(d, bytes([(old + low[2]) & 0xff]))
            value = 0x33
        else:
            raise AssertionError(f"{name} is not reached with the GV100 bindings")
        leave(emu, value)
    return run


def thunk(register):
    def run(emu, address, size, unused):
        target = emu.reg_read(register)
        a, b, c = (emu.reg_read(r) for r in (UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX))
        if target == SLOT_168:
            assert (a, b) == (GPU, OBJ_1F80)
            trace.append(f"gpu_1f80_168:{c & 0xffffffff:x}")
            leave(emu, 0x33)
        elif target == SLOT_4E8:
            assert (a, b) == (GPU, OBJ_1F80)
            trace.append("gpu_1f80_4e8")
            leave(emu, case["slot_4e8"])
        elif target == SLOT_598:
            index = c & 0xffffffff
            assert (a, b) == (GPU, BUS + 0x470 + index * 0x30)
            trace.append(f"gpu_598:{index:x}")
            leave(emu, case["slot_598"][index])
        elif target == SLOT_5C8:
            assert a == GPU
            trace.append(f"gpu_5c8:{b & 0xffffffff:x}")
            leave(emu, 0x33)
        else:
            assert TEXT <= target < TEXT + len(text), hex(target)
            emu.reg_write(UC_X86_REG_RIP, target)
    return run


cpu.hook_add(UC_HOOK_CODE, thunk(UC_X86_REG_RAX), begin=INDIRECT_RAX, end=INDIRECT_RAX)
cpu.hook_add(UC_HOOK_CODE, thunk(UC_X86_REG_R11), begin=INDIRECT_R11, end=INDIRECT_R11)
for hooked in HOOKED:
    entry = TEXT + by_name[hooked]["st_value"]
    cpu.hook_add(UC_HOOK_CODE, leaf(hooked), begin=entry, end=entry)
# Count entries into every executed original function.
for name in executed:
    entry = TEXT + by_name[name]["st_value"]
    cpu.hook_add(UC_HOOK_CODE, lambda emu, address, size, key: entered.update([key]),
                 name, begin=entry, end=entry)


def call(name, *arguments):
    for register, argument in zip((UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX), arguments, strict=False):
        cpu.reg_write(register, argument)
    rsp = STACK + 0xffc8
    cpu.reg_write(UC_X86_REG_RSP, rsp)
    cpu.reg_write(UC_X86_REG_RBP, STACK + 0x8000)
    cpu.mem_write(rsp, struct.pack("<Q", STOP))
    cpu.emu_start(TEXT + by_name[name]["st_value"], STOP, count=200000)
    assert cpu.reg_read(UC_X86_REG_RIP) == STOP, name
    return cpu.reg_read(UC_X86_REG_RAX) & 0xffffffff


def byte(address):
    return cpu.mem_read(address, 1)[0]


def word(address):
    return struct.unpack("<I", cpu.mem_read(address, 4))[0]


def put(address, value):
    cpu.mem_write(address, struct.pack("<Q", value))


rows = []


def row(tag, inputs, outputs):
    assert not case.get("reads"), (tag, inputs, case["reads"])
    rows.append(" ".join([tag] + [f"{value:x}" for value in inputs]) + ";"
                + " ".join(f"{value:x}" for value in outputs) + ";" + " ".join(trace))


cpu.mem_write(CHIP + 0x10, struct.pack("<H", 0x23))
cpu.mem_write(RM + 0x10, struct.pack("<H", 2))
call("_nv005953rm", BUS, CHIP, RM)
table = bytes(cpu.mem_read(BUS, 0x460))
bound = {slot: entries[struct.unpack_from("<Q", table, int(slot, 16))[0] - TEXT]
         for slot in SLOTS}
assert bound == SLOTS, bound
entered.clear()


def reset():
    """Every object byte outside the bound table holds the fill value."""
    cpu.mem_write(DATA, bytes([FILL]) * 0x30000)
    cpu.mem_write(BUS, table)
    for slot, target in ((0x1f80, OBJ_1F80), (0x1ec0, OBJ_1EC0), (0x1f90, OBJ_1F90),
                         (0x1fb8, 0), (0x22c8, 0), (0x598, SLOT_598), (0x5c8, SLOT_5C8)):
        put(GPU + slot, target)
    put(OBJ_1F80 + 0x168, SLOT_168)
    put(OBJ_1F80 + 0x4e8, SLOT_4E8)
    put(BUS + 0x5f8, DESC)
    case.clear()
    trace.clear()


# ConstructEngine: _nv018446rm calls slot 0x358, which stores OBJBUS+668.
ABSENT = (0x57, 0)
for bus_467, fast, egress, fbhub in itertools.product(
        (0, 1, 0x80), (ABSENT, (0, 0), (0, 1), (0, 2), (0x1a, 1)),
        (ABSENT, (0, 0), (0, 1), (0, 0x100)), (ABSENT, (0, 0), (0, 0x1234abcd))):
    reset()
    case["registry"] = {"RmDisableFastFlush": fast, "RmXalEpEgressForward": egress,
                        "RmFbhubRelaxedOrderingOverride": fbhub}
    cpu.mem_write(BUS + 0x467, bytes([bus_467]))
    status = call("_nv018445rm", GPU, BUS)
    row("c", (bus_467, *fast, *egress, *fbhub),
        (status, byte(BUS + 0x467), byte(BUS + 0x469), word(BUS + 0x5e4), byte(BUS + 0x5e8),
         word(BUS + 0x668)))
    if not bus_467:
        branches["construct.467_clear_no_fast_flush_read"] += 1
    elif fast == (0, 1):
        branches["construct.fast_flush_disabled"] += 1
    else:
        branches["construct.fast_flush_kept"] += 1
    branches["construct.egress_" + ("absent" if egress[0] else "present")] += 1
    branches["construct.fbhub_" + ("absent" if fbhub[0] else "present")] += 1

# StatePreInitLocked: slot 0x168 of the GPU+1f80 object, then slot 0x300.
PRE_READS = ((0, 0, 0, 0, 0), (0xffffffff,) * 5, (0x11, 0x23, 0x45, 0x67, 0x89),
             (0xa5a5a5a5, 0x1f, 0x1f, 0x20, 0x1f), (1, 2, 3, 4, 5))
for has_1fb8, reads in itertools.product((0, 1), PRE_READS):
    reset()
    put(GPU + 0x1fb8, OBJ_1FB8 if has_1fb8 else 0)
    case["reads"] = list(reads)
    status = call("_nv018656rm", GPU, BUS)
    row("p", (has_1fb8, *reads), (status, word(BUS + 0x664)))
    branches["pre_init.gpu_1fb8_" + ("present" if has_1fb8 else "absent")] += 1

# StateInitLocked: GPU slot 0x598 once per index below GPU+4dd8.
for count, first, second in itertools.product((0, 1, 2, 3, 0xffffffff), (0, 0x1f, 0xffff),
                                              (0, 0x1f)):
    reset()
    cpu.mem_write(GPU + 0x4dd8, struct.pack("<I", count))
    case["slot_598"] = [first, second]
    status = call("_nv018653rm", GPU, BUS)
    row("i", (count, first, second), (status,))
    if count > 2:
        branches["init_locked.count_above_2"] += 1
        continue
    branches[f"init_locked.count_{count}"] += 1
    for failed in (first, second)[:count]:
        branches["init_locked.slot_598_" + ("failed" if failed else "ok")] += 1

# StateLoad: slot 0x188, the GPU+22c8 child calls, slot 0x220, slot 0x458.
REGISTERS = (
    # 1100, 9084, 9088, second 1100, 9080, 88714
    (0, None, None, None, 0x00002000, 0),
    (0xfffffff7, None, None, None, 0, 0x800),
    (8, 0x00123457, 0xdeadbeef, 0x8, 0xab000000, 0x8ff),
    (0xffffffff, 0xfffffffe, 0x1, 0x80000000, 0xab001000, 0xffffffff),
    (0, None, None, None, 0xab002000, 0x0000087f),
    (0, None, None, None, 0x00ffe000, 0x00000f8f),
    (0, None, None, None, 0xffffffff, 0x000007ff),
)
BAR2 = ((0, 0, 0), (1, 0x100000, 0), (1, 0x123456789000, 3), (1, 0xfffffffffffff000, 0x16))
for (flags, slot_4e8), bar2, (bus_460, gpu_4384), (vgx, bus_461), child, registers in \
        itertools.product(((0, 0), (1, 0), (1, 0x56), (0xfffffffe, 0)), BAR2,
                          ((0, 7), (1, 7), (1, 6)), ((0, 0), (0, 1), (1, 0), (1, 1)),
                          (0, 1, 2), REGISTERS):
    reset()
    bus_5f0, address, aperture = bar2
    bus_668 = 0x8c0001f0 if registers[0] != 0xffffffff else 0x00000001
    cpu.mem_write(BUS + 0x460, bytes([bus_460, bus_461]))
    cpu.mem_write(BUS + 0x5f0, bytes([bus_5f0]))
    cpu.mem_write(BUS + 0x668, struct.pack("<I", bus_668))
    cpu.mem_write(OBJ_1EC0 + 0x4384, struct.pack("<I", gpu_4384))
    put(GPU + 0x22c8, OBJ_22C8 if child else 0)
    put(OBJ_22C8 + 0x11d8, OBJ_11D8 if child == 2 else 0)
    failed = flags & 1 and slot_4e8
    case.update(slot_4e8=slot_4e8, address=address, aperture=aperture, vgx=vgx,
                reads=[] if failed else [value for value in registers if value is not None])
    status = call("_nv018654rm", GPU, BUS, flags)
    row("l", (flags, slot_4e8, bus_5f0, address & 0xffffffff, address >> 32, aperture, bus_460,
              gpu_4384, vgx, bus_461, child, bus_668, *(v or 0 for v in registers)),
        (status, word(BUS + 0x668)))
    branches["load.flags_bit0_" + ("set" if flags & 1 else "clear")] += 1
    if failed:
        branches["load.slot_188_failed_from_gpu_1f80_4e8"] += 1
        continue
    branches["load.bar2_block_" + ("bound" if bus_5f0 else "absent")] += 1
    branches["load.1538_by_460_" + ("written" if bus_460 and gpu_4384 == 7 else "skipped")] += 1
    branches["load.1538_by_vgx_" + ("written" if vgx and bus_461 else "skipped")] += 1
    branches["load.gpu_22c8_child_" + ("called" if child == 2 else "absent")] += 1
    branches["load.1100_bit3_" + ("pending" if registers[0] & 8 else "clear")] += 1
    branches["load.9080_" + ("kept" if registers[4] & 0xffe000 else "written")] += 1
    receive = registers[5]
    short = (((receive >> 4) & 0x7f) + 0x80) << (receive & 0xf) <= 0x45ffff
    branches["load.88714_" + ("written" if short and receive & 0x800 else "kept")] += 1

# StatePostLoad: _nv045390rm returns 0, so only slot 0x308 runs.
for bus_5e0 in (0, 1):
    reset()
    cpu.mem_write(BUS + 0x5e0, bytes([bus_5e0]))
    row("o", (bus_5e0,), (call("_nv018655rm", GPU, BUS),))
    branches["post_load.nv045390_false"] += 1

never = sorted(name for name in HOOKED if not entered[name])
assert never == ["_nv045461rm"], never
assert all(entered[name] for name in executed if name != "_nv005953rm"), entered
out = ROOT / "target/gpu-stage"
out.mkdir(parents=True, exist_ok=True)
oracle = "\n".join(rows) + "\n"
(out / "original-bus-stage.txt").write_text(oracle)
report = {"original_sha256": DIGEST, "chip_hal": "0x23", "rm_hal": 2,
          "executed": sorted(executed),
          "fixture_supplied": [name for name in HOOKED if name not in never] + [
              "GPU+1f80 object slots 0x168 and 0x4e8", "GPU slots 0x598 and 0x5c8"],
          "hooked_but_never_reached": never,
          "bindings": bound, "cases": len(rows),
          "cases_by_body": {name: sum(1 for line in rows if line.startswith(tag))
                            for tag, name in BODIES},
          "branch_counts": dict(sorted(branches.items())),
          "oracle": "target/gpu-stage/original-bus-stage.txt",
          "oracle_sha256": hashlib.sha256(oracle.encode()).hexdigest(),
          "scope": "Original GV100 OBJBUS ConstructEngine, StatePreInitLocked, StateInitLocked, "
                   "StateLoad and StatePostLoad with the binder-selected function table. "
                   "Register values, the registry, other objects' methods, GPU-object slots "
                   "and diagnostics are fixture-supplied; no hardware executed."}
(ROOT / "reports/gpu-bus-stage-original.json").write_text(json.dumps(report, indent=2) + "\n")
print(f"{len(rows)} original bus stage cases; executed {len(executed)} functions")
