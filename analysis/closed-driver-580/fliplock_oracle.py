"""Replay stock command 60 with synthetic objects. Requires pyelftools and Unicorn."""
import hashlib
import struct
import sys

from elftools.elf.elffile import ELFFile
from unicorn import Uc, UC_ARCH_X86, UC_MODE_64
from unicorn.x86_const import (
    UC_X86_REG_RAX, UC_X86_REG_RBX, UC_X86_REG_RDI, UC_X86_REG_RSI,
    UC_X86_REG_RSP, UC_X86_REG_RIP,
)

TEXT, DATA, STOP = 0x100000, 0x200000, 0x210000
FILE, REQ, OPEN, DEV, DISP, GROUP = range(0x300000, 0x360000, 0x10000)
LIST = DATA + 0x180


def load(path):
    with open(path, "rb") as f:
        digest = hashlib.file_digest(f, "sha256").hexdigest()
        if digest != "f4252f8c7718dafa4ad20c3d283a38a05fe5f380ab0e6f4b3eb811d2b53f5c82":
            raise ValueError("unexpected nvidia-modeset.ko build")
        f.seek(0)
        elf = ELFFile(f)
        code = bytearray(elf.get_section_by_name(".text").data())
        rel = elf.get_section_by_name(".rela.text")
        symbols = elf.get_section(rel["sh_link"])
        for r in rel.iter_relocations():
            off = r["r_offset"]
            if not (0x2f30 <= off < 0x30f6 or 0x31aa0 <= off < 0x31bb0
                    or 0x37b30 <= off < 0x37e90):
                continue
            sym = symbols.get_symbol(r["r_info_sym"])
            base = {".text": TEXT, ".data": DATA}[elf.get_section(sym["st_shndx"]).name]
            value = base + sym["st_value"] + r["r_addend"]
            if r["r_info_type"] == 2:
                value -= TEXT + off
            else:
                assert r["r_info_type"] == 11
            struct.pack_into("<i", code, off, value)
        return bytes(code)


def check(code):
    u = Uc(UC_ARCH_X86, UC_MODE_64)
    u.mem_map(TEXT, 0x300000)
    u.mem_write(TEXT, code)

    def put(addr, *values, fmt="I"):
        u.mem_write(addr, struct.pack("<" + fmt * len(values), *values))

    def run(start, end):
        u.emu_start(TEXT + start, end, count=10000)
        assert u.reg_read(UC_X86_REG_RIP) == end

    def submit(expected):
        put(0x3ffff8, STOP, fmt="Q")
        u.reg_write(UC_X86_REG_RSP, 0x3ffff8)
        u.reg_write(UC_X86_REG_RDI, FILE)
        u.reg_write(UC_X86_REG_RSI, REQ)
        run(0x2f30, STOP)
        assert u.reg_read(UC_X86_REG_RAX) & 255 == expected

    # Synthetic allocator, free and HAL. Model the indirect thunk as jmp *%rax.
    u.mem_write(TEXT + 0x6b870, b"\x0f\x0b")  # validation must precede allocation
    u.mem_write(TEXT + 0x6bbb0, b"\xc3")
    u.mem_write(TEXT + 0x30191, struct.pack("<i", 0x80000 - 0x30195))
    u.mem_write(TEXT + 0x80000, b"\xff\xe0")
    put(LIST, LIST, LIST, fmt="Q")
    put(FILE + 0x50, FILE + 0x100, fmt="Q")
    put(FILE + 0x58, 2)
    put(FILE + 0x100, OPEN, OPEN, fmt="Q")
    put(OPEN, DEV, fmt="Q")
    put(DEV + 0x25c, 1)
    put(DEV + 0x2dc, 1)
    put(DEV + 0x2e0, DISP, fmt="Q")
    put(DEV + 0x1308, 1)
    put(DISP + 8, DEV, fmt="Q")
    put(DISP + 0x13f0, 4, 1)
    put(REQ, 1)
    submit(0)  # empty
    put(REQ, 1, 1, 1, 1)
    submit(0)  # no ownership
    put(DEV + 0x270, OPEN, fmt="Q")
    for fields in [(0, 1, 1), (3, 1, 1), (1, 2, 1), (1, 1, 0), (1, 1, 2)]:
        put(REQ + 4, *fields)
        submit(0)
    put(REQ + 4, 1, 1, 1)
    put(REQ + 44, 2, 1, 1)
    submit(0)  # two handles resolving to the same device
    put(REQ + 48, 0)
    put(DISP + 0x13f4, 0)
    submit(0)
    put(DISP + 0x13f4, 1)
    u.mem_write(TEXT + 0x6b870, b"\x31\xc0\xc3")
    submit(0)  # allocation failure
    u.mem_write(TEXT + 0x6b870, b"\xb8" + struct.pack("<I", GROUP) + b"\xc3")
    u.ctl_remove_cache(TEXT + 0x6b870, TEXT + 0x6b880)
    put(DISP + 0x2e8, 1, fmt="Q")
    put(DEV + 0xc20, DEV + 0x2000, fmt="Q")
    failed, busy, idle = TEXT + 0x81000, TEXT + 0x81010, TEXT + 0x81020
    for stub, success, pending in [(failed, 0, 0), (busy, 1, 1), (idle, 1, 0)]:
        u.mem_write(stub, bytes([0xc6, 0x01, pending, 0xb0, success, 0xc3]))
        put(DEV + 0x2108, stub, fmt="Q")
        if stub != idle:
            submit(0)
    assert u.mem_read(LIST, 16) == struct.pack("<QQ", LIST, LIST)
    submit(1)
    node = struct.pack("<QQ", GROUP + 128, GROUP + 128)
    assert u.mem_read(LIST, 16) == node
    assert u.mem_read(GROUP, 12) == struct.pack("<QI", DISP, 4)
    put(REQ, 0)
    put(DEV + 0x2108, busy, fmt="Q")
    submit(0)  # overlapping group still busy; preserve existing node
    assert u.mem_read(LIST, 16) == node
    put(DEV + 0x2108, idle, fmt="Q")
    submit(1)
    assert u.mem_read(LIST, 16) == struct.pack("<QQ", LIST, LIST)
    for result, errno in [(0, -1), (1, 0)]:
        u.reg_write(UC_X86_REG_RBX, result)
        run(0x839, TEXT + 0x83f)
        assert u.reg_read(UC_X86_REG_RBX) == errno % (1 << 64)
    print("PASS: 13 rejected requests, enable, disable, 2 ioctl result conversions")


if __name__ == "__main__":
    if not __debug__:
        sys.exit("assertions required; run without -O")
    check(load(sys.argv[1]))
