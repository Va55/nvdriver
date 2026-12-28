#!/usr/bin/env python3
"""Generate a transcript from the original legacy PMU allocator instructions."""
import hashlib
from _binary_path import resolve_580_binary
from pathlib import Path
import random
import struct

from elftools.elf.elffile import ELFFile
from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64, Uc
from unicorn.x86_const import (
    UC_X86_REG_RAX, UC_X86_REG_RBX, UC_X86_REG_RBP, UC_X86_REG_RCX, UC_X86_REG_RDI,
    UC_X86_REG_RDX, UC_X86_REG_RIP, UC_X86_REG_RSI, UC_X86_REG_RSP,
    UC_X86_REG_R8, UC_X86_REG_R9,
)

ROOT = Path(__file__).resolve().parents[1]
ORIGINAL = resolve_580_binary()
DIGEST = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"
TEXT, DATA, STACK, STOP = 0x10000000, 0x30000000, 0x40000000, 0x50000000
INDIRECT = STOP + 0x100
INDIRECT_RBX = STOP + 0x110
INDIRECT_RDX = STOP + 0x120
INDIRECT_R9 = STOP + 0x130
OS_WORK_QUEUE = STOP + 0x4a0
CHIP, BINDINGS, POOL, CALL, REQUEST = (DATA + i * 0x2000 for i in range(5))
NAMES = ("_nv006035rm", "_nv052503rm", "_nv052242rm",
         "_nv052004rm", "_nv055426rm", "_nv052002rm", "_nv052414rm", "_nv052162rm",
         "_nv005876rm", "_nv028457rm", "_nv028460rm", "_nv028551rm", "_nv028576rm",
         "_nv028577rm", "_nv028672rm", "_nv028674rm",
         "_nv052510rm", "_nv028510rm", "_nv028663rm", "_nv006031rm", "_nv006032rm",
         "_nv052008rm", "_nv052021rm", "_nv052215rm",
         "_nv051854rm", "_nv052635rm", "_nv015256rm", "_nv049819rm", "_nv052478rm", "_nv017897rm", "_nv052479rm", "_nv052055rm", "_nv015279rm", "_nv049781rm", "_nv051847rm", "_nv059880rm", "_nv028435rm")
QUEUE_NAMES = (
    "_nv028631rm", "_nv028633rm", "_nv013400rm", "_nv013394rm", "_nv013412rm",
    "_nv013405rm", "_nv013384rm", "_nv013404rm", "_nv013396rm", "_nv013397rm",
    "_nv013420rm", "_nv013424rm", "_nv028405rm", "_nv028407rm", "_nv028409rm",
    "_nv028452rm",
    "_nv028644rm", "_nv013398rm", "_nv013399rm", "_nv013410rm", "_nv013402rm",
    "_nv013408rm", "_nv013422rm", "_nv028585rm", "_nv028589rm", "_nv028591rm",
    "_nv028450rm", "_nv028473rm",
)
SEQUENCE_NAMES = ("_nv052061rm", "_nv052441rm", "_nv028648rm", "_nv028646rm", "_nv028653rm", "_nv028656rm")

assert hashlib.sha256(ORIGINAL.read_bytes()).hexdigest() == DIGEST
with ORIGINAL.open("rb") as stream:
    elf = ELFFile(stream)
    symbols = list(elf.get_section_by_name(".symtab").iter_symbols())
    by_name = {symbol.name: symbol for symbol in symbols}
    # Local symbols also exist in the older PMU object. Select the same
    # 0x56–57xxxx Falcon implementation as the GV100 DMEM queue constructor.
    queue_symbols = {symbol.name: symbol for symbol in symbols
                     if symbol.name in QUEUE_NAMES and 0x560000 <= symbol["st_value"] < 0x580000}
    assert set(queue_symbols) == set(QUEUE_NAMES)
    by_name.update(queue_symbols)
    text = bytearray(elf.get_section_by_name(".text").data())
    text_section = elf.get_section_index(".text")
    rodata_section = elf.get_section_index(".rodata")
    ranges = [(by_name[name]["st_value"], by_name[name]["st_size"])
              for name in (*NAMES, *QUEUE_NAMES, *SEQUENCE_NAMES)]
    for relocation in elf.get_section_by_name(".rela.text").iter_relocations():
        offset = relocation["r_offset"]
        if not any(base <= offset < base + size for base, size in ranges):
            continue
        target = symbols[relocation["r_info_sym"]]
        if target.name == "__x86_indirect_thunk_rax":
            address = INDIRECT
        elif target.name == "__x86_indirect_thunk_rbx":
            address = INDIRECT_RBX
        elif target.name == "__x86_indirect_thunk_rdx":
            address = INDIRECT_RDX
        elif target.name == "__x86_indirect_thunk_r9":
            address = INDIRECT_R9
        elif target.name == "os_queue_work_item":
            address = OS_WORK_QUEUE
        else:
            section = target["st_shndx"]
            assert section in (text_section, rodata_section), target.name
            address = (TEXT if section == text_section else 0x54000000) + target["st_value"]
        value = address + relocation["r_addend"]
        if relocation["r_info_type"] in (2, 4):
            value -= TEXT + offset
        else:
            assert relocation["r_info_type"] == 11
        struct.pack_into("<i", text, offset, value)

    rodata = elf.get_section_by_name(".rela.rodata")
    for offset, expected in ((0x4dcb0c8, "_nv004663rm"), (0x4dcb0e0, "_nv052441rm"),
                             (0x4dcb0d0, "_nv004662rm"), (0x4dcb0e8, "_nv052433rm"),
                             (0x4dcb1a8, "_nv004666rm"), (0x4dcb1c0, "_nv052448rm")):
        entry = next(r for r in rodata.iter_relocations() if r["r_offset"] == offset)
        assert (entry["r_info_type"], entry["r_addend"]) == (1, 0)
        assert symbols[entry["r_info_sym"]].name == expected

cpu = Uc(UC_ARCH_X86, UC_MODE_64)
for address, size in ((TEXT, (len(text) + 4095) & ~4095), (DATA, 0x20000),
                      (STACK, 0x10000), (STOP, 0x1000)):
    cpu.mem_map(address, size)
cpu.mem_write(TEXT, bytes(text))


def call(name, *arguments):
    registers = (UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX, UC_X86_REG_RCX,
                 UC_X86_REG_R8, UC_X86_REG_R9)
    for register, argument in zip(registers, arguments, strict=False):
        cpu.reg_write(register, argument)
    rsp = STACK + 0xffc8
    cpu.reg_write(UC_X86_REG_RSP, rsp)
    cpu.reg_write(UC_X86_REG_RBP, STACK + 0x8000)
    cpu.mem_write(rsp, struct.pack("<" + "Q" * (1 + len(arguments[6:])), STOP, *arguments[6:]))
    cpu.emu_start(TEXT + by_name[name]["st_value"], STOP, count=20000)
    assert cpu.reg_read(UC_X86_REG_RIP) == STOP, name
    return cpu.reg_read(UC_X86_REG_RAX) & 0xffffffff


def stub_diagnostic(emu, address, size, _):
    emu.reg_write(UC_X86_REG_RAX, 0)
    rsp = emu.reg_read(UC_X86_REG_RSP)
    emu.reg_write(UC_X86_REG_RIP, struct.unpack("<Q", emu.mem_read(rsp, 8))[0])
    emu.reg_write(UC_X86_REG_RSP, rsp + 8)


for name in ("_nv047869rm", "_nv046744rm", "_nv046745rm"):
    address = TEXT + by_name[name]["st_value"]
    hook = cpu.hook_add(UC_HOOK_CODE, stub_diagnostic, begin=address, end=address)
    if name == "_nv047869rm":
        diagnostic_hook = hook

cpu.mem_write(CHIP + 0x10, struct.pack("<H", 0x23))
call("_nv006035rm", BINDINGS, CHIP)
assert struct.unpack("<Q", cpu.mem_read(BINDINGS + 0x330, 8))[0] == (
    TEXT + by_name["_nv052503rm"]["st_value"]
)
assert struct.unpack("<Q", cpu.mem_read(BINDINGS + 0x288, 8))[0] == (
    TEXT + by_name["_nv052510rm"]["st_value"]
)
assert call("_nv052503rm", 0, BINDINGS) == 0
assert cpu.mem_read(BINDINGS + 0x56c, 1) == b"\x00"
assert cpu.mem_read(BINDINGS + 0x438, 1) == b"\x00"
cpu.mem_write(BINDINGS + 0x80, struct.pack("<Q", CHIP))
assert call("_nv052242rm", BINDINGS, REQUEST, REQUEST + 4, REQUEST + 8) == 0x56


def read32(address):
    return struct.unpack("<I", cpu.mem_read(address, 4))[0]


def largest():
    return read32(POOL + 8) * 32


rows = []
geometry = ((0, 0), (0x400, 4096), (0x400, 4128), (0x415, 10), (0x413, 251),
            (0x400, 32), (0x400, 96), (0x401, 1023), (0xffffffe0, 64),
            (0x1703, 4099), (0xe00, 512), (0x1200, 3072))
randomizer = random.Random(58017804)
for base, span in geometry:
    status = call("_nv052004rm", 0, POOL, base, span)
    rows.append(f"init {base:x} {span:x} {status:x} {largest() if not status else 0:x}")
    if status:
        continue
    live = set()
    aligned = (base + 31) & 0xffffffe0
    for step in range(200):
        if (live and step % 7 in (3, 5)) or step % 13 == 11:
            if live and step % 7 == 3:
                address = randomizer.choice(sorted(live))
            else:
                address = (aligned + randomizer.randrange(0, 4110)) & 0xffffffff
            status = call("_nv052002rm", 0, POOL, address)
            if status == 0:
                live.remove(address)
            rows.append(f"free {address:x} {status:x} {largest():x}")
        else:
            size = randomizer.choice((0, 1, 20, 31, 32, 33, 64, 95, 128, 733, 4096, 4097))
            cpu.mem_write(REQUEST, struct.pack("<HHI", size, 0, 0xdeadbeef))
            cpu.mem_write(CALL, struct.pack("<QQQ", POOL, REQUEST, 0))
            done = call("_nv055426rm", 0, CALL)
            status = read32(CALL + 16)
            address = read32(REQUEST + 4)
            if status == 0:
                live.add(address)
            rows.append(f"alloc {size:x} {done:x} {status:x} {address:x} {largest():x}")

output = ROOT / "target/pmu-command-memory-original.txt"
output.parent.mkdir(parents=True, exist_ok=True)
output.write_text("\n".join(rows) + "\n")
print(f"{len(rows)} original commands, legacy GV100 binder and both vtable relocation routes")


# Compare original descriptor construction, with the downstream queue
# constructor recording the six relevant arguments instead of touching hardware.
PMU, CONTEXT, FALCON, TRANSPORT, QUEUES = (DATA + offset for offset in range(0xa000, 0xf000, 0x1000))
for address, pointer in ((PMU + 0x200, CONTEXT), (CONTEXT + 0x18, FALCON),
                         (FALCON + 0x610, TRANSPORT), (TRANSPORT + 0x48, QUEUES)):
    cpu.mem_write(address, struct.pack("<Q", pointer))

assert struct.unpack("<Q", cpu.mem_read(BINDINGS + 0x3b8, 8))[0] == (
    TEXT + by_name["_nv052162rm"]["st_value"]
)
call("_nv052162rm", 0, PMU, REQUEST)
assert struct.unpack("<I", cpu.mem_read(REQUEST + 4, 4))[0] == 0x10a000
assert (read32(TRANSPORT + 0x20), read32(TRANSPORT + 0x28)) == (0x10a4c8, 0x10a4cc)

calls = []


def record_descriptor(emu, address, size, unused):
    slot = struct.unpack("<Q", emu.mem_read(emu.reg_read(UC_X86_REG_RDX), 8))[0]
    index = emu.reg_read(UC_X86_REG_RCX)
    physical_index = emu.reg_read(UC_X86_REG_R8)
    offset = emu.reg_read(UC_X86_REG_R9)
    rsp = emu.reg_read(UC_X86_REG_RSP)
    length, alignment = struct.unpack("<QQ", emu.mem_read(rsp + 8, 16))
    assert slot == QUEUES + 0xd0 * index and alignment == 4
    calls.append((index, physical_index, offset, length))
    stub_diagnostic(emu, address, size, unused)


address = TEXT + by_name["_nv028633rm"]["st_value"]
descriptor_hook = cpu.hook_add(UC_HOOK_CODE, record_descriptor, begin=address, end=address)
rows = []
for base in (0x40, 0xe0, 0x200):
    for high, low, message in ((32, 32, 32), (64, 32, 128), (128, 256, 64), (512, 128, 96)):
        for pool_offset, pool_length in ((0x801, 0x180), (0x1000, 0x400), (0x1023, 0x555)):
            payload = bytearray(0x38)
            struct.pack_into("<3H", payload, 0x10, high, low, message)
            # The instruction uses the low half of the 32-bit field.
            struct.pack_into("<I", payload, 0x18, 0xa5a50000 | base)
            struct.pack_into("<HHH", payload, 0x1c, pool_offset, pool_length, 0x1234)
            cpu.mem_write(REQUEST, bytes(payload))
            calls.clear()
            assert call("_nv052414rm", 0, PMU, REQUEST) == 0
            assert len(calls) == 3
            assert call("_nv052004rm", 0, POOL, pool_offset, pool_length) == 0
            frame = (bytes([0xf, len(payload) + 4, 0, 0]) + payload).hex()
            words = " ".join(f"{value:x}" for desc in calls for value in desc)
            rows.append(f"{frame};{words} {largest():x}")
(ROOT / "target/pmu-init-original.txt").write_text("\n".join(rows) + "\n")
print(f"{len(rows)} original legacy PMU INIT queue layouts")

# The actual GV100 Falcon binder selects the protected-aware DMEM port.
def thunk(emu, address, size, unused):
    emu.reg_write(UC_X86_REG_RIP, emu.reg_read(UC_X86_REG_RAX))


cpu.hook_add(UC_HOOK_CODE, thunk, begin=INDIRECT, end=INDIRECT)
cpu.mem_write(CHIP + 0x30, struct.pack("<H", 2))
call("_nv005876rm", FALCON, CHIP)
targets = {0x1e0: "_nv028457rm", 0x1f8: "_nv028460rm", 0x200: "_nv028551rm"}
for offset, name in targets.items():
    ptr = struct.unpack("<Q", cpu.mem_read(FALCON + offset, 8))[0]
    assert ptr == TEXT + by_name[name]["st_value"], (offset, ptr)
mask = struct.unpack("<Q", cpu.mem_read(FALCON + 0x2f0, 8))[0]
assert mask in (TEXT + by_name["_nv028576rm"]["st_value"], TEXT + by_name["_nv028577rm"]["st_value"])
cpu.mem_write(FALCON + 0x621, b"\x01")
cpu.mem_write(FALCON + 0x581, b"\x01")
cpu.mem_write(FALCON + 0x548, struct.pack("<I", 0x10a000))

events = []
read_index = 0
port_ops = 0
runtime_dmem = None
runtime_cursor = 0


def mmio_read(emu, address, size, unused):
    global read_index, port_ops, runtime_cursor
    reg = emu.reg_read(UC_X86_REG_RCX)
    if reg == 0x10a268:
        value = boundary
    elif reg == 0x10a1c4:
        if runtime_dmem is None:
            value = 0xa1b2c3d4 ^ read_index
        else:
            value = struct.unpack_from("<I", runtime_dmem, runtime_cursor)[0]
            runtime_cursor += 4
        read_index += 1
        port_ops += 1
    elif reg == 0x10a1c0:
        value = fault if port_ops - 1 == fault_word else 0
    else:
        value = irq_registers[reg]
    events.append(f"r:{reg:x}:{value:x}")
    stub_diagnostic(emu, address, size, unused)
    emu.reg_write(UC_X86_REG_RAX, value)


def mmio_write(emu, address, size, unused):
    global port_ops, runtime_cursor
    reg = emu.reg_read(UC_X86_REG_RCX)
    value = emu.reg_read(UC_X86_REG_R8) & 0xffffffff
    assert reg in (0x10a1c0, 0x10a1c4, 0x10a094, 0x10a000, 0x10a004, 0x10a800, 0x10a804, 0x10a4cc)
    if reg == 0x10a1c0 and runtime_dmem is not None:
        runtime_cursor = value & 0xffff
    if reg == 0x10a1c4:
        port_ops += 1
    events.append(f"w:{reg:x}:{value:x}")
    stub_diagnostic(emu, address, size, unused)


for name, hook in (("_nv053907rm", mmio_read), ("_nv053912rm", mmio_write)):
    address = TEXT + by_name[name]["st_value"]
    cpu.hook_add(UC_HOOK_CODE, hook, begin=address, end=address)
rows = []
for offset in (0x80, 0xf8, 0xfc, 0x100, 0x140):
    for length in (1, 3, 4, 5, 19, 20):
        for boundary, fault_word, fault in ((1, 0, 0), (1, 0, 1 << 29),  # noqa: B007  # read by Unicorn hooks
                                            (1, 1, 1 << 30), (1, 1, 1 << 31)):
            read_index = port_ops = 0
            events.clear()
            cpu.mem_write(REQUEST, bytes([0x5a]) * length)
            result = call("_nv028457rm", 0, FALCON, offset, REQUEST, length, 0, 1)
            data = bytes(cpu.mem_read(REQUEST, length)).hex()
            rows.append(f"{offset:x} {length:x} {result:x} {data};" + " ".join(events))
(ROOT / "target/pmu-dmem-original.txt").write_text("\n".join(rows) + "\n")
print(f"{len(rows)} original GV100 PMU DMEM read cases")

rows = []
for offset in (0x80, 0xf8, 0xfc, 0x100, 0x140):
    for length in (1, 3, 4, 5, 19, 20):
        for boundary, fault_word, fault in ((1, 0, 0), (1, 0, 1 << 29),  # noqa: B007  # read by Unicorn hooks
                                            (1, 1, 1 << 30), (1, 1, 1 << 31)):
            read_index = port_ops = 0
            events.clear()
            payload = bytes(range(0x10, 0x10 + length))
            cpu.mem_write(REQUEST, payload)
            result = call("_nv028457rm", 0, FALCON, offset, REQUEST, length, 0, 0)
            rows.append(f"{offset:x} {result:x} {payload.hex()};" + " ".join(events))
(ROOT / "target/pmu-dmem-write-original.txt").write_text("\n".join(rows) + "\n")
print(f"{len(rows)} original GV100 PMU DMEM write cases")

# Use the actual constructor and its begin/push/commit callbacks. The outer
# timeout and sequence owners are outside this single-attempt comparison.
def thunk_r9(emu, address, size, unused):
    emu.reg_write(UC_X86_REG_RIP, emu.reg_read(UC_X86_REG_R9))


cpu.hook_add(UC_HOOK_CODE, thunk_r9, begin=INDIRECT_R9, end=INDIRECT_R9)
assert (read32(TRANSPORT + 0x10), read32(TRANSPORT + 0x14),
        read32(TRANSPORT + 0x18), read32(TRANSPORT + 0x1c)) == (0x10a800, 4, 0x10a820, 4)
cpu.hook_del(descriptor_hook)
rows = []
for index in (0, 1):
    for base, capacity, boundary in ((0x80, 32, 1), (0x100, 48, 1)):  # noqa: B007  # read by Unicorn hooks
        for head in range(base, base + capacity, 4):
            for tail in range(base, base + capacity, 4):
                for length in (5, 8, 16, 19, 28, 40):
                    queue = QUEUES + 0xd0 * index
                    cpu.mem_write(CALL, struct.pack("<Q", queue))
                    cpu.mem_write(queue, bytes(0xd0))
                    assert call("_nv028633rm", 0, FALCON, CALL, index, index, base, capacity, 4) == 0
                    for offset, name in ((0, "_nv013384rm"), (0x18, "_nv013400rm"),
                                         (0x28, "_nv013405rm"), (0x70, "_nv013404rm")):
                        assert struct.unpack("<Q", cpu.mem_read(queue + offset, 8))[0] == TEXT + by_name[name]["st_value"]
                    irq_registers = {0x10a800 + 4 * index: head, 0x10a820 + 4 * index: tail}
                    payload = bytes([2, length, 1, 0x42, *range(4, length)])
                    cpu.mem_write(REQUEST, payload)
                    events.clear()
                    read_index = port_ops = fault = 0
                    result = call("_nv013400rm", 0, FALCON, queue, length)
                    if result == 0:
                        if read32(queue + 0x80) != head:
                            # The callback writes only the first two marker bytes.
                            marker = next(i for i, event in enumerate(events) if event.startswith("w:10a1c4:"))
                            value = int(events[marker].split(":")[2], 16)
                            assert value & 0xffff == 0x400
                            events[marker] = "w:10a1c4:400"
                        call("_nv013405rm", 0, FALCON, queue, REQUEST, length)
                        assert call("_nv013384rm", 0, FALCON, queue, 1) == 0
                    assert result in (0, 0x1a)
                    rows.append(f"{index:x} {base:x} {capacity:x} {result:x} {payload.hex()};" + " ".join(events))
(ROOT / "target/pmu-queue-publish-original.txt").write_text("\n".join(rows) + "\n")
print(f"{len(rows)} original GV100 PMU queue publications")

# Selected GV100 inline IRQ parent and Falcon status qualification.
irq_registers = {}
IRQ_INTERFACE, IRQ_TABLE, GPU = DATA + 0x9000, DATA + 0x9200, DATA + 0xf000
for address, pointer in ((PMU + 0xf68, IRQ_INTERFACE), (IRQ_INTERFACE, IRQ_TABLE)):
    cpu.mem_write(address, struct.pack("<Q", pointer))
call("_nv006032rm", PMU + 0xa00, CHIP)
call("_nv006031rm", PMU + 0xb10, CHIP)
for offset, name in ((0xac0, "_nv052215rm"), (0xb58, "_nv052008rm"), (0xb60, "_nv052021rm")):
    assert struct.unpack("<Q", cpu.mem_read(PMU + offset, 8))[0] == TEXT + by_name[name]["st_value"]
callbacks = (
    (PMU + 0x298, "bit5"), (IRQ_TABLE + 0x38, "dispatch"),
    (PMU + 0x2a0, "bit4"), (QUEUES + 0x1a8, "empty"),
)


def irq_callback(name):
    def run(emu, address, size, unused):
        events.append(name)
        stub_diagnostic(emu, address, size, unused)
        value = empty if name == "empty" else 0
        emu.reg_write(UC_X86_REG_RAX, value)
    return run


def log_marker(emu, address, size, unused):
    if emu.reg_read(UC_X86_REG_RSI) == 0x34a0000:
        events.append("marker")
    stub_diagnostic(emu, address, size, unused)


address = TEXT + by_name["_nv047869rm"]["st_value"]
cpu.hook_del(diagnostic_hook)
marker_hook = cpu.hook_add(UC_HOOK_CODE, log_marker, begin=address, end=address)
for index, (slot, name) in enumerate(callbacks):
    address = STOP + 0x200 + index * 16
    cpu.mem_write(slot, struct.pack("<Q", address))
    cpu.hook_add(UC_HOOK_CODE, irq_callback(name), begin=address, end=address)
rows = []
for raw in (0, 0x10, 0x20, 0x40, 0x70, 0xff):
    for mask in (0, 0xff, 0x50):
        for destination in (0x40, 0xff):
            for marker in (0, 1):
                for empty in (0, 1):
                    computed_pending = raw & mask & destination
                    irq_registers = {0x10a008: raw, 0x10a018: mask, 0x10a01c: destination,
                                     0x10a094: 0xfeedfeed if marker else 0x11223344}
                    events.clear()
                    result = call("_nv052510rm", GPU, PMU, 0, 0)
                    assert result == computed_pending
                    row = " ".join(f"{value:x}" for value in (result, empty))
                    rows.append(row + ";" + " ".join(events))
(ROOT / "target/pmu-irq-clear-original.txt").write_text("\n".join(rows) + "\n")
print(f"{len(rows)} original GV100 PMU inline interrupt cases")

# PMU readiness wait. Execute the real predicate and inject only the service,
# timeout and diagnostic leaves that depend on external machine state.
def wait_thunk(emu, address, size, unused):
    emu.reg_write(UC_X86_REG_RIP, emu.reg_read(UC_X86_REG_RBX))


cpu.hook_add(UC_HOOK_CODE, wait_thunk, begin=INDIRECT_RBX, end=INDIRECT_RBX)


def wait_thunk_rdx(emu, address, size, unused):
    emu.reg_write(UC_X86_REG_RIP, emu.reg_read(UC_X86_REG_RDX))


cpu.hook_add(UC_HOOK_CODE, wait_thunk_rdx, begin=INDIRECT_RDX, end=INDIRECT_RDX)
WAIT_OBJECT, PROVIDER = DATA + 0x15000, DATA + 0x17000
for location, pointer in ((WAIT_OBJECT + 0x1830, PMU), (PMU + 0xb08, PROVIDER),
                          (PROVIDER + 0x50, FALCON)):
    cpu.mem_write(location, struct.pack("<Q", pointer))


def wait_leaf(name):
    def run(emu, address, size, unused):
        global service_calls, clock_calls
        value = 0
        if name == "ready":
            events.append("ready")
            return  # Continue into the actual predicate.
        if name == "service":
            assert emu.reg_read(UC_X86_REG_RDI) == GPU
            assert emu.reg_read(UC_X86_REG_RCX) == 0
            mask = struct.unpack("<3Q", emu.mem_read(emu.reg_read(UC_X86_REG_RDX), 24))
            assert mask == (0x4086, 0, 0)
            service_calls += 1
            if service_calls == ready_on:
                cpu.mem_write(FALCON + 0x583, b"\x01")
                cpu.mem_write(PROVIDER + 0x48, b"\x00")
        if name == "clock":
            clock_calls += 1
            emu.mem_write(emu.reg_read(UC_X86_REG_RDI), struct.pack("<Q", clock_calls * 100))
        if name == "begin":
            assert emu.reg_read(UC_X86_REG_RDX) == 0 and emu.reg_read(UC_X86_REG_RCX) == 0
        if name == "check":
            assert emu.reg_read(UC_X86_REG_RDX) == wait_line
            value = 0x65 if service_calls == expires_on else 0
        events.append(name)
        stub_diagnostic(emu, address, size, unused)
        emu.reg_write(UC_X86_REG_RAX, value)
    return run


def wait_diagnostic(emu, address, size, unused):
    code = emu.reg_read(UC_X86_REG_RSI)
    if code in (0xd672000, 0x7532000):
        events.append(f"log:{emu.reg_read(UC_X86_REG_RDX):x}")
    stub_diagnostic(emu, address, size, unused)


address = TEXT + by_name["_nv047869rm"]["st_value"]
cpu.hook_del(marker_hook)
wait_log_hook = cpu.hook_add(UC_HOOK_CODE, wait_diagnostic, begin=address, end=address)
for original, event in (("_nv015256rm", "ready"),
                        ("_nv049674rm", "clock"), ("_nv059509rm", "begin"),
                        ("_nv059505rm", "check")):
    address = TEXT + by_name[original]["st_value"]
    cpu.hook_add(UC_HOOK_CODE, wait_leaf(event), begin=address, end=address)


def init_mask(emu, address, size, unused):
    assert emu.reg_read(UC_X86_REG_RSI) == 0xb3
    emu.mem_write(emu.reg_read(UC_X86_REG_RDI), bytes(24))
    stub_diagnostic(emu, address, size, unused)


for name, hook in (("_nv017883rm", init_mask), ("_nv037739rm", wait_leaf("service"))):
    address = TEXT + by_name[name]["st_value"]
    cpu.hook_add(UC_HOOK_CODE, hook, begin=address, end=address)

rows = []
wait_line = 0x74b
for finite in (0, 1):
    for admission in (0, 1, 2, 3):
        cpu.mem_write(GPU + 0x4de2, bytes([admission & 1]))
        cpu.mem_write(GPU + 0x90e, bytes([admission >> 1]))
        for initialized, faulted, ready_on, expires_on in (
            (1, 0, 0, 2), (0, 0, 1, 2), (1, 1, 2, 2),
            (0, 0, 3, 2), (0, 0, 4, 2), (0, 1, 4, 3),
        ):
            cpu.mem_write(FALCON + 0x583, bytes([initialized]))
            cpu.mem_write(PROVIDER + 0x48, bytes([faulted]))
            events.clear()
            service_calls = clock_calls = 0
            result = call("_nv051854rm", GPU, WAIT_OBJECT, finite)
            inputs = (finite, admission, initialized, faulted, ready_on, expires_on, result)
            rows.append(" ".join(f"{value:x}" for value in inputs) + ";" + " ".join(events))
(ROOT / "target/pmu-wait-original.txt").write_text("\n".join(rows) + "\n")
print(f"{len(rows)} original PMU bring-up wait cases")

def command_predicate(emu, address, size, unused):
    events.append("predicate")
    stub_diagnostic(emu, address, size, unused)
    emu.reg_write(UC_X86_REG_RAX, int(service_calls >= ready_on))


predicate = STOP + 0x7c0
cpu.hook_add(UC_HOOK_CODE, command_predicate, begin=predicate, end=predicate)
rows = []
for wait_line in (0xc3, 0x203, 0x3d7):
    for ready_on, expires_on in ((0, 2), (1, 2), (2, 1), (3, 1), (3, 4), (5, 3)):
        events.clear()
        service_calls = clock_calls = 0
        result = call("_nv052635rm", GPU, PMU, predicate, CALL, REQUEST, 0, wait_line)
        assert result in (0, 0x65)
        rows.append(f"{wait_line:x} {ready_on:x} {expires_on:x} {result:x};" + " ".join(events))
(ROOT / "target/pmu-command-wait-original.txt").write_text("\n".join(rows) + "\n")
print(f"{len(rows)} original PMU command wait cases")

# Real deferral decision, cursor comparison and worker flag release.
POWER = DATA + 0x1a000
GPU_OS, WORK_STORAGE, WORK_QUEUE = POWER + 0x1000, POWER + 0x1800, POWER + 0x1a00
GPU_NUMBER = 3
HEAD, TAIL = 0x10a4c8, 0x10a4cc
REASON, WORK_DISPATCH = 0x10203040, STOP + 0x350
cpu.mem_write(GPU + 0x2100, struct.pack("<Q", POWER))
cpu.mem_write(GPU + 0x9d8, struct.pack("<Q", GPU_OS))
cpu.mem_write(GPU + 0xc9c, struct.pack("<I", GPU_NUMBER))
cpu.mem_write(GPU_OS + 0x2c0, struct.pack("<Q", WORK_QUEUE))
cpu.mem_write(GPU + 0x2120, struct.pack("<Q", PMU))
cpu.mem_write(IRQ_TABLE + 0x38, struct.pack("<Q", WORK_DISPATCH))
cpu.mem_write(PMU + 0xf8c, struct.pack("<II", HEAD, TAIL))


def deferred_leaf(name):
    def run(emu, address, size, unused):
        value = 0
        if name == "dispatch":
            reason = emu.reg_read(UC_X86_REG_RCX) & 0xffffffff
            assert reason == REASON
            assert cpu.mem_read(PMU + 0x17e0, 1)[0] == 0
            events.append(f"dispatch:{reason:x}")
        elif name == "enqueue":
            assert emu.reg_read(UC_X86_REG_RDI) == WORK_QUEUE
            assert emu.reg_read(UC_X86_REG_RSI) == WORK_STORAGE
            flags, gpu, function, reason = struct.unpack("<IIQQ", cpu.mem_read(WORK_STORAGE, 24))
            assert flags == 0x5103 and gpu == GPU_NUMBER
            assert function == TEXT + by_name["_nv015279rm"]["st_value"] and reason == REASON
            assert cpu.mem_read(PMU + 0x17e0, 1)[0] == 1
            events.append(f"enqueue:{reason:x}:5101")
            value = enqueue_status
        elif name == "allocate":
            assert emu.reg_read(UC_X86_REG_RDI) == 24
            value = WORK_STORAGE
        elif name == "free":
            assert emu.reg_read(UC_X86_REG_RDI) == WORK_STORAGE and enqueue_status != 0
        elif name == "gpu":
            value = GPU
        elif name == "nonsleep":
            value = int(not sleepable)
        elif name == "diagnostic":
            register = emu.reg_read(UC_X86_REG_RDX) & 0xffffffff
            cursor = emu.reg_read(UC_X86_REG_RCX) & 0xffffffff
            assert register in (HEAD, TAIL)
            events.append(f"invalid:{register:x}:{cursor:x}")
        stub_diagnostic(emu, address, size, unused)
        emu.reg_write(UC_X86_REG_RAX, value)
    return run


cpu.hook_del(wait_log_hook)
cpu.hook_add(UC_HOOK_CODE, deferred_leaf("dispatch"), begin=WORK_DISPATCH, end=WORK_DISPATCH)
cpu.hook_add(UC_HOOK_CODE, deferred_leaf("enqueue"), begin=OS_WORK_QUEUE, end=OS_WORK_QUEUE)
for name, event in (("_nv047869rm", "diagnostic"), ("_nv052687rm", "allocate"),
                    ("_nv052701rm", "free"), ("_nv031398rm", "gpu"), ("_nv049731rm", "nonsleep")):
    address = TEXT + by_name[name]["st_value"]
    hook = cpu.hook_add(UC_HOOK_CODE, deferred_leaf(event), begin=address, end=address)
    if name == "_nv047869rm":
        deferred_log_hook = hook
rows = []
for enabled in (0, 1):
    for sleepable in (0, 1):
        for power in (0, 2):
            for suppressed in (0, 1):
                selects_worker = enabled and not sleepable and power == 0 and not suppressed
                for head, tail, prequeued, enqueue_status in (
                    (0, 0, 0, 0), (2, 1, 0, 0), (2, 1, 1, 0), (2, 1, 0, 0x51),
                    (16, 16, 0, 0), (0xffffffff, 15, 0, 0), (2, 16, 0, 0),
                ):
                    if not selects_worker and prequeued:
                        continue
                    cpu.mem_write(PMU + 0x438, bytes([enabled]))
                    cpu.mem_write(PMU + 0x56c, bytes([1]))
                    cpu.mem_write(PMU + 0x17e0, bytes([prequeued, suppressed]))
                    cpu.mem_write(POWER + 0x168, struct.pack("<I", power))
                    irq_registers = {HEAD: head, TAIL: tail}
                    events.clear()
                    result = call("_nv052479rm", GPU, PMU, REASON)
                    queued = cpu.mem_read(PMU + 0x17e0, 1)[0]
                    run_worker = queued and not prequeued and result == 0
                    if run_worker:
                        call("_nv015279rm", 0, REASON, 0)
                        assert cpu.mem_read(PMU + 0x17e0, 1)[0] == 0
                    fields = (enabled, sleepable, power, suppressed, head, tail, prequeued,
                              enqueue_status, result, int(run_worker))
                    rows.append(" ".join(f"{value:x}" for value in fields) + ";" + " ".join(events))
(ROOT / "target/pmu-deferred-original.txt").write_text("\n".join(rows) + "\n")
print(f"{len(rows)} original PMU deferral and worker admission cases")

# INIT post-processing with the actual timer parser, Falcon value and boot
# result fields. Storage, metadata I/O and client handlers are fixtures.
CLIENT_STATE, PMU_TIMER, POWER_READY = DATA + 0x1c000, DATA + 0x1d000, DATA + 0x1b000
cpu.mem_write(WAIT_OBJECT + 0x18d0, struct.pack("<Q", CLIENT_STATE))
cpu.mem_write(GPU + 0x20c8, struct.pack("<Q", PMU_TIMER))
cpu.mem_write(GPU + 0x22c0, struct.pack("<Q", POWER_READY))
cpu.mem_write(GPU + 0x1f70, struct.pack("<Q", PROVIDER))
cpu.mem_write(PMU + 0x432, bytes([1]))
cpu.mem_write(PMU + 0x56c, bytes([0]))
cpu.mem_write(PMU + 0x58c, bytes([0]))


def init_leaf(name):
    def run(emu, address, size, unused):
        value = 0
        if name in ("timer", "value"):
            events.append(name)
            return  # Observe entry while the actual implementation executes.
        if name == "timer_invalid":
            if emu.reg_read(UC_X86_REG_RSI) == 0x154d0000:
                events.append(name)
        elif name == "memset":
            target, pattern, length = (emu.reg_read(r) for r in (UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX))
            cpu.mem_write(target, bytes([pattern & 0xff]) * length)
            value = target
        elif name == "command_owner":
            value = IRQ_INTERFACE
        elif name != "ignore":
            events.append(name)
            value = {"queues": queue_error, "notify": notify_error, "delegate": delegates}.get(name, 0)
        stub_diagnostic(emu, address, size, unused)
        emu.reg_write(UC_X86_REG_RAX, value)
    return run


cpu.hook_del(deferred_log_hook)
for original, event in (
    ("_nv047869rm", "timer_invalid"), ("_nv052268rm", "metadata"),
    ("_nv059880rm", "timer"), ("_nv052705rm", "memset"),
    ("_nv005245rm", "command_owner"), ("_nv052414rm", "queues"),
    ("_nv052431rm", "ignore"), ("_nv028435rm", "value"),
    ("_nv051824rm", "notify"), ("_nv023889rm", "delegate"),
    ("_nv028473rm", "ignore"), ("_nv046747rm", "ignore"),
):
    address = TEXT + by_name[original]["st_value"]
    hook = cpu.hook_add(UC_HOOK_CODE, init_leaf(event), begin=address, end=address)
    if original == "_nv028473rm":
        init_status_hook = hook
rows = []
for firmware_timer in (0, 1):
    for invalid_timer in (0, 1):
        for gsp, delegates in ((0, 0), (1, 0), (1, 1)):
            for queue_error, notify_error in ((0, 0), (0x51, 0), (0, 0x40)):
                cpu.mem_write(GPU + 0x69e4, struct.pack("<I", 4 if gsp else 2))
                cpu.mem_write(PMU + 0x430, bytes([not firmware_timer]))
                cpu.mem_write(PMU + 0x433, bytes(1))
                cpu.mem_write(FALCON + 0x583, bytes(1))
                cpu.mem_write(FALCON + 0x5d0, bytes(2))
                cpu.mem_write(CLIENT_STATE + 0x80, bytes(8))
                cpu.mem_write(PMU_TIMER + 0x16c4, bytes(20))
                cpu.mem_write(POWER_READY + 0x2a8, bytes(8))
                payload = bytearray(0x38)
                struct.pack_into("<H", payload, 0x20, 0x1234)
                payload[0x24:] = bytes(range(1, 21))
                payload[0x24 + 0xa] = 0x80 if invalid_timer else 2
                cpu.mem_write(REQUEST, bytes(payload))
                events.clear()
                result = call("_nv051847rm", GPU, WAIT_OBJECT, REQUEST)
                stage, status = struct.unpack("<II", cpu.mem_read(CLIENT_STATE + 0x80, 8))
                initialized = cpu.mem_read(FALCON + 0x583, 1)[0]
                falcon_value = struct.unpack("<H", cpu.mem_read(FALCON + 0x5d0, 2))[0]
                power = cpu.mem_read(POWER_READY + (0x2a8 if gsp else 0x2ac), 1)[0]
                assert result == status
                inputs = (firmware_timer, invalid_timer, gsp, delegates, queue_error, notify_error)
                outputs = (status, stage, initialized, falcon_value, power)
                values = " ".join(f"{v:x}" for v in (*inputs, *outputs))
                timer = bytes(cpu.mem_read(PMU_TIMER + 0x16c4, 20)).hex()
                rows.append(f"{values} {timer};" + " ".join(events))
(ROOT / "target/pmu-post-init-original.txt").write_text("\n".join(rows) + "\n")
print(f"{len(rows)} original PMU post-INIT cases")

# Validate the selected GV100 sequence capacity and execute the host-RM
# submitter with queue publication, allocation and data transfer observed
# at their call boundaries. Individual engines already have their oracles.
assert struct.unpack("<Q", cpu.mem_read(BINDINGS + 0x308, 8))[0] == (
    TEXT + by_name["_nv052063rm"]["st_value"]
)


def sequence_hook(name):
    def run(emu, address, size, unused):
        args = [emu.reg_read(reg) for reg in (
            UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX,
            UC_X86_REG_RCX, UC_X86_REG_R8, UC_X86_REG_R9
        )]
        result = 0
        if name == "boot":
            assert args[1] == FALCON
            result = 0x56
        elif name == "lookup":
            assert args[2] < 64
            result = RECORDS + args[2] * 0x58
        elif name == "allocate":
            assert args[1] == COMMAND_OWNER + 0x9e0
            assert struct.unpack("<H", cpu.mem_read(args[2], 2))[0] == 36
            cpu.mem_write(args[2] + 4, struct.pack("<I", offset))
        elif name == "stage":
            assert args[1:6] == [FALCON, offset, REQUEST, 4, 0]
            actions.append(name)
        elif name == "publish":
            assert args[1:3] == [FALCON, queue]
            actions.append(name)
            frames.append(bytes(cpu.mem_read(args[3], 12)))
        elif name == "callback":
            assert args[1:5] == [REQUEST, CALL, cookie, 0]
            assert read32(record + 8) == 2
            actions.append(name)
        elif name == "reclaim":
            assert args[2] == record and read32(record + 8) == 2
            actions.append(name)
        elif name == "release":
            assert args[2] == record and read32(record + 4) == 0xffffffff
            actions.append(name)
            cpu.mem_write(record + 8, bytes(4))
        stub_diagnostic(emu, address, size, unused)
        emu.reg_write(UC_X86_REG_RAX, result)
    return run


for original, action in (
    ("_nv028412rm", "boot"), ("_nv052001rm", "allocate"),
    ("_nv028452rm", "stage"), ("_nv028630rm", "publish"),
):
    address = TEXT + by_name[original]["st_value"]
    cpu.hook_add(UC_HOOK_CODE, sequence_hook(action), begin=address, end=address)

assert call("_nv052061rm", GPU, PMU) == 0x56
assert read32(FALCON + 0x588) == 64
assert read32(FALCON + 0x5ec) == 0xf3d72200
COMMAND_OWNER, FALCON_OWNER, FALCON_VTABLE, RECORDS = (
    DATA + 0x12000, DATA + 0x14000, DATA + 0x14100, DATA + 0x15000
)
lookup = STOP + 0x780
cpu.hook_add(UC_HOOK_CODE, sequence_hook("lookup"), begin=lookup, end=lookup)
for address, pointer in (
    (PMU + 0x200, CONTEXT), (CONTEXT + 0x18, FALCON),
    (FALCON + 0x610, TRANSPORT), (FALCON + 0x5d8, FALCON_OWNER),
    (TRANSPORT + 0x48, QUEUES), (COMMAND_OWNER + 0x9d8, PMU),
    (FALCON_OWNER, FALCON_VTABLE), (FALCON_VTABLE + 0xe0, lookup),
    (GPU + 0x2120, 0),
):
    cpu.mem_write(address, struct.pack("<Q", pointer))
cpu.mem_write(FALCON + 0x583, bytes([1]))
rows = []
for mask in (0, 1, 0xaaaaaaaaaaaaaaaa, 0xfffffffffffffffd, 0xffffffffffffffff):
    for start, cookie in ((0, 0), (1, 17), (62, 0x1234), (63, 0xfffffffe)):
        for queue in (0, 1):
            for offset, unit, header_size in ((0x400, 2, 16), (0x880, 3, 24),
                                             (0x1f20, 4, 32), (0x3100, 6, 40)):
                for index in range(64):
                    cpu.mem_write(RECORDS + index * 0x58,
                                  struct.pack("<B3xII", index, 0, (mask >> index) & 1) + bytes(0x4c))
                cpu.mem_write(TRANSPORT + 0x5c, struct.pack("<II", cookie, start))
                cpu.mem_write(REQUEST, bytes([unit, header_size]) + bytes(14))
                cpu.mem_write(QUEUES + 0xd0 * queue + 0xb8, bytes([1]))
                actions, frames = [], []
                result = call("_nv052441rm", GPU, COMMAND_OWNER, REQUEST, 4, 32, queue, 0, CALL, 0)
                row = f"{mask:x} {start:x} {cookie:x} {queue:x} {unit:x} {header_size:x} {offset:x}"
                if mask == 0xffffffffffffffff:
                    assert result == 0x1a and not actions
                    rows.append(row + " full")
                else:
                    assert result == 0 and actions == ["stage", "publish"]
                    sequence = frames[0][3]
                    assert read32(RECORDS + sequence * 0x58 + 4) == cookie
                    assert read32(RECORDS + sequence * 0x58 + 8) == 2
                    words = struct.unpack("<III", frames[0])
                    rows.append(row + f" {sequence:x} " + " ".join(f"{word:x}" for word in words))
(ROOT / "target/pmu-sequence-original.txt").write_text("\n".join(rows) + "\n")
print(f"{len(rows)} original GV100 PMU sequence and descriptor cases")

completion = STOP + 0x790
reclaim = STOP + 0x7a0
release = STOP + 0x7b0
for address, action in ((completion, "callback"), (reclaim, "reclaim"), (release, "release")):
    cpu.hook_add(UC_HOOK_CODE, sequence_hook(action), begin=address, end=address)
cpu.mem_write(FALCON_VTABLE + 0xe8, struct.pack("<QQ", release, reclaim))
rows = []
for index, cookie in ((0, 0), (13, 0x1234), (63, 0xfffffffe)):
    for state in (0, 1, 2, 3):
        for callback in (False, True):
            record = RECORDS + index * 0x58
            cpu.mem_write(record, bytes(0x58))
            cpu.mem_write(record, struct.pack("<B3xII4xQQQ", index, cookie, state,
                                             completion if callback else 0, CALL, QUEUES))
            cpu.mem_write(QUEUES + 0xb8, bytes([1]))
            cpu.mem_write(REQUEST, bytes([0xf, 4, 1, index]))
            actions = []
            result = call("_nv028646rm", GPU, FALCON, REQUEST)
            expected = (["callback"] if callback else []) + ["reclaim", "release"] if state == 2 else []
            assert result == (0 if state == 2 else 0xffff) and actions == expected
            rows.append(f"{index:x} {cookie:x} {state:x} {int(callback):x} {result:x};" + " ".join(actions))
(ROOT / "target/pmu-retire-original.txt").write_text("\n".join(rows) + "\n")
print(f"{len(rows)} original GV100 PMU sequence retirement cases")

cpu.hook_del(init_status_hook)
statuses = [call("_nv028473rm", value) for value in range(256)]
(ROOT / "target/pmu-reply-status-original.txt").write_text(" ".join(f"{value:x}" for value in statuses) + "\n")
print(f"{len(statuses)} original PMU response statuses")

address = TEXT + by_name["_nv031390rm"]["st_value"]
cpu.hook_add(UC_HOOK_CODE, stub_diagnostic, begin=address, end=address)
call("_nv052162rm", 0, PMU, REQUEST)
cpu.mem_write(TRANSPORT, bytes([0x22]))
cpu.mem_write(TRANSPORT + 0xc, struct.pack("<I", 0x40))
runtime_dmem = bytearray(0x10000)
boundary, fault, fault_word = 1, 0, 0
rows = []
for base, size in ((0x80, 64), (0x100, 128)):
    for frame_size in (4, 5, 12, 22, 25, 28, 60, 64):
        aligned = (frame_size + 3) & ~3
        if aligned + 4 >= size:
            continue
        for cursor, old_tail in ((base, base), (base + 4, base + 4), (base, base + size - 4)):
            for is_reply in (False, True):
                if is_reply and frame_size < 22:
                    continue
                message = bytearray([2, frame_size, 0, 0] + list(range(4, frame_size)))
                if is_reply:
                    message[5:7] = bytes([0xf, 4])
                    message[20:22] = bytes([63, 1])
                head = cursor + aligned
                runtime_dmem[old_tail:old_tail + 4] = bytes([0, 4, 0, 0])
                runtime_dmem[cursor:cursor + frame_size] = message
                irq_registers = {0x10a4c8: head, 0x10a4cc: old_tail}
                queue = QUEUES + 2 * 0xd0
                cpu.mem_write(CALL, struct.pack("<Q", queue))
                cpu.mem_write(queue, bytes(0xd0))
                assert call("_nv028633rm", 0, FALCON, CALL, 2, 0, base, size, 4) == 0
                events.clear()
                assert call("_nv028644rm", GPU, FALCON, 2, REQUEST, 1) == 0
                assert bytes(cpu.mem_read(REQUEST, frame_size)) == message
                rows.append(f"{base:x} {size:x} {message.hex()};" + " ".join(events))
    irq_registers = {0x10a4c8: base, 0x10a4cc: base}
    events.clear()
    assert call("_nv028644rm", GPU, FALCON, 2, REQUEST, 1) == 0x55
    rows.append(f"{base:x} {size:x} empty;" + " ".join(events))
(ROOT / "target/pmu-reply-receive-original.txt").write_text("\n".join(rows) + "\n")
print(f"{len(rows)} original GV100 PMU runtime receives")
