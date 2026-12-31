#!/usr/bin/env python3
"""Actual original kgspExtractVbiosFromRom_TU102 (_nv041266rm + s_romImgReadGeneric _nv055437rm) in isolated RAM."""

from __future__ import annotations

import argparse
from pathlib import Path
import struct
import sys

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from _pf_rom_tail_prom_elf import (
    DIGEST,
    ROOT,
    discover_rm_object,
    fnv64,
    link_rom_functions,
    parse_elf64_rm_object,
    require,
    require_unicorn,
    write_or_check_json,
    write_or_check_text,
)

TEXT = 0x10000000
DATA = 0x30000000
STACK = 0x40000000
RODATA = 0x50000000
STOP = 0x60000000
BSS = 0x70000000
DATA_SEC = 0x71000000
NAMES = ["_nv041266rm", "_nv055437rm"]
PROM = 0x300000
WINDOW = 0x100000

# (at, blocks, code type, PCIR last bit, NPDE (rev, len, SUBIMAGE_LEN, last byte) or None): the same image
# builder as `rom_image` in src/nvidia/src/gpu/ga10x_gsp.rs.
CASES = [
    {
        "name": "ga10x_chain_npde",
        "len": 0x100000,
        "images": [
            (0, 0x80, 0, True, (0x101, 0x14, 0x40, 0)),
            (0x8000, 0x30, 3, False, None),
            (0xE000, 0x200, 0xE0, False, (0x100, 0x14, 0x100, 0x80)),
        ],
    },
    {"name": "npde_rev_ignored", "len": 0x4000, "images": [(0, 4, 0, True, (0x102, 0x14, 1, 0))]},
    {
        "name": "short_npde_clears_last",
        "len": 0x4000,
        "images": [(0, 4, 0, True, (0x100, 0xA, 2, 0x80)), (0x400, 2, 0xE0, True, None)],
    },
    {"name": "short_npde_keeps_last", "len": 0x4000, "images": [(0, 4, 0, True, (0x100, 0xA, 4, 0))]},
    {
        "name": "unaligned_pcir",
        "len": 0x4000,
        "bytes": [(0, 0x55), (1, 0xAA), (0x18, 0x1E), (0x1E, 0x50), (0x1F, 0x43), (0x20, 0x49), (0x21, 0x52),
                  (0x28, 0x18), (0x2E, 4), (0x33, 0x80)],
    },
    {"name": "bad_pcir", "len": 0x4000, "images": [(0, 4, 0, True, None)], "bytes": [(0x1C, 0x58)]},
    {
        "name": "chain_off_window",
        "len": 0x100000,
        "images": [(0, 0x7FF, 0, False, None), (0x7FF * 512, 1, 0xE0, False, None)],
    },
    {"name": "last_past_1mib", "len": 0x100000, "images": [(0, 0x801, 0, True, None)]},
    {"name": "last_zero_length", "len": 0x4000, "images": [(0, 0, 0, True, None)]},
    {"name": "no_signature", "len": 0x1000},
]
for version in (1, 2):
    CASES.append(
        {
            "name": f"ifr_v{version}",
            "len": 0x10000,
            "images": [(0x5E00, 8, 0, True, None)],
            "words": [(0, 0x4947564E), (4, (0x10 << 16) | (version << 8)), (8, 0x20), (0x14, 0x5E00)],
        }
    )
IFR_V3 = [(0, 0x4947564E), (4, (0x10 << 16) | (3 << 8)), (8, 0x20), (0x20, 0x1000), (0x2000, 0x44524652),
          (0x2008, 0x6000)]
CASES += [
    {"name": "ifr_v3", "len": 0x10000, "images": [(0x6000, 8, 0, True, None)], "words": IFR_V3},
    {"name": "ifr_v3_bad_rfrd", "len": 0x10000, "images": [(0x6000, 8, 0, True, None)],
     "words": IFR_V3 + [(0x2000, 0)]},
    {"name": "ifr_v3_flash_status_off_window", "len": 0x10000, "words": IFR_V3 + [(0x20, 0x200000)]},
    {"name": "ifr_v0", "len": 0x10000, "words": [(0, 0x4947564E), (4, 0x10 << 16), (8, 0x20)]},
    {"name": "ifr_v4", "len": 0x10000, "words": [(0, 0x4947564E), (4, (0x10 << 16) | (4 << 8)), (8, 0x20)]},
    {"name": "ifr_misaligned", "len": 0x10000,
     "words": [(0, 0x4947564E), (4, (0x10 << 16) | (1 << 8)), (8, 0x20), (0x14, 0x5E02)]},
    {"name": "ifr_window_crossing", "len": 0x100000, "images": [(0x5E00, 0x7F8, 0, True, None)],
     "words": [(0, 0x4947564E), (4, (0x10 << 16) | (1 << 8)), (8, 0x20), (0x14, 0x5E00)]},
]


def rom_image(rom: bytearray, at: int, blocks: int, code_type: int, last: bool, npde) -> None:
    rom[at : at + 2] = b"\x55\xaa"
    struct.pack_into("<H", rom, at + 0x18, 0x1C)
    h = at + 0x1C
    rom[h : h + 4] = b"PCIR"
    struct.pack_into("<H", rom, h + 0xA, 0x18)
    struct.pack_into("<H", rom, h + 0x10, blocks)
    rom[h + 0x14] = code_type
    rom[h + 0x15] = 0x80 if last else 0
    if npde is not None:
        rev, length, sub, last_byte = npde
        n = at + 0x40
        rom[n : n + 4] = b"NPDE"
        struct.pack_into("<HHH", rom, n + 4, rev, length, sub)
        rom[n + 0xA] = last_byte


def build(case: dict) -> bytearray:
    rom = bytearray(case["len"])
    for image in case.get("images", []):
        rom_image(rom, *image)
    for at, value in case.get("words", []):
        struct.pack_into("<I", rom, at, value)
    for at, value in case.get("bytes", []):
        rom[at] = value
    return rom


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--check", action="store_true", help="Verify Rust vectors and JSON report without modifying files.")
    p.add_argument("--rm-object", default=None, help="Path to 580.178.04 nv-kernel.o_binary (overrides auto-discovery).")
    return p


def rust_image(image) -> str:
    at, blocks, code_type, last, npde = image
    n = "None" if npde is None else "Some(({}, {}, {}, {}))".format(*npde)
    return f"({at}, {blocks}, {code_type}, {str(last).lower()}, {n})"


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    unicorn, x86 = require_unicorn()

    rm_object = discover_rm_object(args.rm_object)
    parsed = parse_elf64_rm_object(rm_object)
    syms = parsed["defined"]
    text, rodata = link_rom_functions(
        parsed,
        NAMES,
        text_base=TEXT,
        rodata_base=RODATA,
        bss_base=BSS,
        data_base=DATA_SEC,
        thunk_rax_addr=STOP + 0x100,
    )

    uc = unicorn.Uc(unicorn.UC_ARCH_X86, unicorn.UC_MODE_64)
    uc.mem_map(TEXT, (len(text) + 4095) & ~4095)
    uc.mem_write(TEXT, bytes(text))
    uc.mem_map(RODATA, (len(rodata) + 4095) & ~4095)
    uc.mem_write(RODATA, rodata)
    uc.mem_map(DATA, 0x1000000)
    uc.mem_map(STACK, 0x10000)
    uc.mem_map(STOP, 4096)
    uc.mem_map(BSS, 0x10000)
    uc.mem_map(DATA_SEC, 0x1000000)
    uc.mem_write(DATA_SEC, parsed["section_bytes"](".data"))

    def address(n: str) -> int:
        return TEXT + syms[n]["st_value"]

    def ret(value: int) -> None:
        rsp = uc.reg_read(x86.UC_X86_REG_RSP)
        rip = struct.unpack("<Q", uc.mem_read(rsp, 8))[0]
        uc.reg_write(x86.UC_X86_REG_RAX, value)
        uc.reg_write(x86.UC_X86_REG_RSP, rsp + 8)
        uc.reg_write(x86.UC_X86_REG_RIP, rip)

    gpu = DATA
    kernel_gsp = DATA + 0x10000
    out = DATA + 0x11000
    regs = DATA + 0x20000
    st: dict = {}

    def reset(rom: bytearray) -> None:
        st.update(rom=rom, trace=[], allocs=[], byte_reads=0, next=DATA + 0x100000, split=None, freed=[])

    def rd32(emu) -> None:
        offset = emu.reg_read(x86.UC_X86_REG_RDX) & 0xFFFFFFFF
        require(emu.reg_read(x86.UC_X86_REG_RDI) == gpu, "register read on another GPU")
        st["trace"].append(offset)
        at = offset - PROM
        rom = st["rom"]
        # Outside the PROM window or the ROM: all ones, as `extent_of` in the Rust tests answers.
        if not 0 <= at < WINDOW or at + 4 > len(rom):
            ret(0xFFFFFFFF)
        else:
            ret(int.from_bytes(bytes(rom[at : at + 4]), "little"))

    def alloc(emu) -> None:
        size = emu.reg_read(x86.UC_X86_REG_RDI) & 0xFFFFFFFF
        require(size <= 0x200000, f"unexpected alloc size {size:#x}")
        if len(st["allocs"]) == 1:
            st["split"] = len(st["trace"])
        value = st["next"]
        st["next"] += ((size + 0xFFF) & ~0xFFF) + 0x1000
        st["allocs"].append((value, size))
        ret(value)

    def memset(emu) -> None:
        dst = emu.reg_read(x86.UC_X86_REG_RDI)
        emu.mem_write(dst, bytes([emu.reg_read(x86.UC_X86_REG_RSI) & 255]) * emu.reg_read(x86.UC_X86_REG_RDX))
        ret(dst)

    def rd08(emu) -> None:
        st["byte_reads"] += 1
        ret(0)

    def free(emu) -> None:
        st["freed"].append(emu.reg_read(x86.UC_X86_REG_RDI))
        ret(0)

    stubs = {
        address("_nv049612rm"): rd32,
        address("_nv049610rm"): rd08,
        address("_nv030477rm"): lambda emu: ret(regs),
        address("_nv052687rm"): alloc,
        address("_nv052705rm"): memset,
        address("_nv041273rm"): free,
    }
    for n in ("_nv047869rm", "_nv046745rm", "_nv046747rm"):
        stubs[address(n)] = lambda emu: ret(0)

    def thunk(emu, _pc, _size, _user):
        raise RuntimeError("KernelBif HAL call: pKernelBif must stay NULL")

    def stub(emu, pc, _size, _user):
        stubs[pc](emu)

    for at in stubs:
        uc.hook_add(unicorn.UC_HOOK_CODE, stub, begin=at, end=at)
    uc.hook_add(unicorn.UC_HOOK_CODE, thunk, begin=STOP + 0x100, end=STOP + 0x100)

    rows = []
    lines = [
        "// Actual original kgspExtractVbiosFromRom_TU102 (_nv041266rm); generated by",
        "// tools/generate_gsp_vbios_extract_oracle.py.",
        "const VBIOS_EXTENT_CASES: &[VbiosExtentCase] = &[",
    ]
    for case in CASES:
        rom = build(case)
        reset(rom)
        uc.mem_write(DATA, bytes(0x30000))
        uc.mem_write(gpu + 0xE01, b"\x01")  # IS_GSP_CLIENT; IS_VIRTUAL (0xe00) and pKernelBif (0x1e90) stay 0
        for reg, value in zip(
            (x86.UC_X86_REG_RDI, x86.UC_X86_REG_RSI, x86.UC_X86_REG_RDX), (gpu, kernel_gsp, out)
        ):
            uc.reg_write(reg, value)
        uc.reg_write(x86.UC_X86_REG_RSP, STACK + 0xFFE8)
        uc.reg_write(x86.UC_X86_REG_RBP, STACK + 0x8000)
        uc.mem_write(STACK + 0xFFE8, struct.pack("<Q", STOP))
        uc.emu_start(address("_nv041266rm"), STOP, count=50_000_000)
        require(uc.reg_read(x86.UC_X86_REG_RIP) == STOP, f"{case['name']}: did not reach STOP")
        status = uc.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF
        require(st["byte_reads"] == 0, f"{case['name']}: byte PROM reads")
        split = len(st["trace"]) if st["split"] is None else st["split"]
        header = st["trace"][:split]
        copy = st["trace"][split:]
        size = expansion = base = 0
        window_crossing = False
        if status == 0:
            img = struct.unpack("<Q", uc.mem_read(out, 8))[0]
            pimage, size, expansion = struct.unpack("<QII", uc.mem_read(img, 16))
            require(len(st["allocs"]) == 2 and st["allocs"][1] == (pimage, size), f"{case['name']}: allocations")
            require(size % 4 == 0, f"{case['name']}: byte tail")
            require(copy and copy[0] >= PROM or size == 0, f"{case['name']}: copy start")
            base = (copy[0] - PROM) if copy else 0
            require(copy == [PROM + base + i for i in range(0, size, 4)], f"{case['name']}: copy not contiguous")
            window_crossing = base + size > WINDOW
            if not window_crossing:
                require(bytes(uc.mem_read(pimage, size)) == bytes(rom[base : base + size]), f"{case['name']}: image")
        else:
            require(not copy, f"{case['name']}: copy after failure")
        row = {
            "name": case["name"],
            "status": status,
            "base": base,
            "size": size,
            "expansion_rom_offset": expansion,
            "window_crossing": window_crossing,
            "trace_count": len(header),
            "trace_digest": fnv64(b"".join(struct.pack("<I", n - PROM) for n in header)),
        }
        rows.append(row)
        images = ", ".join(rust_image(i) for i in case.get("images", []))
        words = ", ".join(f"({a}, {v})" for a, v in case.get("words", []))
        byts = ", ".join(f"({a}, {v})" for a, v in case.get("bytes", []))
        lines.append(
            f"VbiosExtentCase {{ name: \"{case['name']}\", len: {case['len']}, images: &[{images}], "
            f"words: &[{words}], bytes: &[{byts}], status: {status}, base: {base}, size: {size}, "
            f"expansion_rom_offset: {expansion}, window_crossing: {str(window_crossing).lower()}, "
            f"trace_count: {row['trace_count']}, trace_digest: {row['trace_digest']} }},"
        )
    lines.append("];")

    write_or_check_text(
        ROOT / "src/nvidia/src/gpu/vbios_extent_vectors.rs",
        "\n".join(lines) + "\n",
        args.check,
        "Rust VBIOS extent vectors",
    )
    report = {
        "artifact_sha256": DIGEST,
        "functions": NAMES,
        "cases": len(rows),
        "rows": rows,
        "limits": [
            "Actual _nv041266rm and its PROM reader _nv055437rm in isolated RAM; register reads (_nv049612rm, "
            "_nv030477rm), allocation, memset, free and logging intercepted",
            "pKernelBif NULL: the ERoT grant HAL call is not exercised",
            "A non-last zero-length image loops forever in the original and is not a case; the Rust walker "
            "refuses it (NonProgressing)",
            "No physical GPU access",
        ],
    }
    write_or_check_json(ROOT / "reports/gsp-vbios-extract-oracle.json", report, args.check, "GSP VBIOS extract JSON")
    print(len(rows), "original VBIOS extract cases")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
