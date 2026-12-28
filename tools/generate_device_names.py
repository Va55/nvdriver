#!/usr/bin/env python3
"""Extract the 580.178.04 `rm_get_device_name` table and check its lookup under Unicorn.

`rm_get_device_name(device, subsystem_vendor, subsystem_device)` is what stock prints as
`Model:` in `/proc/driver/nvidia/gpus/<bdf>/information` (`nv_procfs_read_gpu_info`). It scans
a `.rodata` table of 16-byte rows `{ u16 device; u16 subdevice; u16 subvendor; u16 pad;
const char *name; }` in table order: a row of the device with both subsystem IDs 0 sets the
candidate name and the scan continues; a row whose subsystem IDs both match returns its name
at once; at the end the candidate is returned, or "Unknown" when there is none (or the
pointer is NULL).

This tool:
- finds the table through the function's own relocations (the absolute `.rodata` reference
  loaded before the loop is row 0 + 2, the indexed load is row 0 + 8) and the row count from
  its `cmp edx, imm32`;
- reads every row, resolving each name pointer through `.rela.rodata`;
- writes the table, in the original order, to `src/nvidia/src/hardware/device_names.rs`;
- runs the original function under Unicorn for every row's own subsystem IDs and for one
  subsystem pair no row has, for every device, plus devices the table does not list, and
  checks a Python copy of `hardware::device_name` against every result;
- writes a subset of those results (every no-match probe of a device >= 0x1340, the rows
  with one subsystem ID zero and their devices' no-match probes, every fifth other row of a
  device >= 0x1340, a sample of legacy rows and the unlisted probes) to
  `src/nvidia/src/hardware/device_name_vectors.rs`, which `device_name_tests` replays.
"""

from __future__ import annotations

import argparse
from pathlib import Path
import struct
import sys

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from _fifo_oracle_elf import (  # noqa: E402
    DIGEST,
    ROOT,
    discover_rm_object,
    link_selected_text,
    parse_elf64_rm_object,
    require,
    require_unicorn,
    write_or_check_text,
)

TEXT = 0x10000000
RO = 0x18000000
STACK = 0x40000000
STUB = 0x50000000
STOP = 0x60000000

NAME = "rm_get_device_name"
TABLE_RS = ROOT / "src/nvidia/src/hardware/device_names.rs"
VECTORS_RS = ROOT / "src/nvidia/src/hardware/device_name_vectors.rs"
R_X86_64_64 = 1
R_X86_64_32S = 11
# A subsystem pair no row uses (checked below), for the "no exact row" probe of each device.
NO_MATCH = (0xFFFF, 0xFFFF)
# Devices the table does not list, and an all-zero query.
UNLISTED = (0x0000, 0x0001, 0x1339, 0xFFFF)


def read_table(parsed: dict) -> tuple[int, list[tuple[int, int, int, str]]]:
    symbols = parsed["symbols"]
    sym = parsed["defined"][NAME]
    text = parsed["section_bytes"](".text")
    ro = parsed["section_bytes"](".rodata")
    ri = parsed["section_index"](".rodata")
    start, size = sym["st_value"], sym["st_size"]

    refs = []
    for off, sym_idx, kind, addend in parsed["iter_relocations"](".rela.text"):
        if start <= off < start + size and kind == R_X86_64_32S:
            if symbols[sym_idx]["st_shndx"] == ri:
                refs.append(symbols[sym_idx]["st_value"] + addend)
    # Row 0 + 2 (loop pointer), row 0 + 8 (indexed name load), and the "Unknown" string.
    bases = {r - 2 for r in refs} & {r - 8 for r in refs}
    require(len(bases) == 1, f"table base not unique: {sorted(refs)}")
    base = bases.pop()
    func = text[start:start + size]
    at = func.find(b"\x81\xfa")
    require(at >= 0 and func.find(b"\x81\xfa", at + 1) < 0, "row-count compare not unique")
    count = struct.unpack_from("<I", func, at + 2)[0]
    require(0 < count < 0x10000, f"implausible row count {count}")

    names: dict[int, str] = {}
    for off, sym_idx, kind, addend in parsed["iter_relocations"](".rela.rodata"):
        if base <= off < base + 16 * count:
            require((off - base) % 16 == 8 and kind == R_X86_64_64, f"unexpected reloc at {off:#x}")
            require(symbols[sym_idx]["st_shndx"] == ri, "name pointer outside .rodata")
            target = symbols[sym_idx]["st_value"] + addend
            names[off] = ro[target:ro.index(b"\0", target)].decode("ascii")
    rows = []
    for i in range(count):
        off = base + 16 * i
        device, subdevice, subvendor, pad = struct.unpack_from("<HHHH", ro, off)
        require(pad == 0, f"row {i}: padding {pad:#x}")
        require(off + 8 in names, f"row {i}: name pointer without a relocation")
        rows.append((device, subvendor, subdevice, names[off + 8]))
    return base, rows


def model(rows: list[tuple[int, int, int, str]], device: int, subvendor: int, subdevice: int) -> str:
    """Python copy of `hardware::device_name`, checked against the original below."""
    name = None
    for d, v, s, n in rows:
        if d != device:
            continue
        if v == 0 and s == 0:
            name = n
            continue
        if v == subvendor and s == subdevice:
            name = n
            break
    return "Unknown" if name is None else name


def run_original(parsed: dict, base: int, count: int, probes: list[tuple[int, int, int]]) -> list[str]:
    unicorn, x86 = require_unicorn()
    symbols = parsed["symbols"]
    ri = parsed["section_index"](".rodata")
    sym = parsed["defined"][NAME]
    text, ro, external = link_selected_text(
        parsed, [NAME], text_base=TEXT, ro_base=RO, stub_base=STUB
    )
    require(not external, f"{NAME} calls out: {sorted(external)}")
    ro = bytearray(ro)
    for off, sym_idx, _kind, addend in parsed["iter_relocations"](".rela.rodata"):
        if base <= off < base + 16 * count:
            require(symbols[sym_idx]["st_shndx"] == ri, "name pointer outside .rodata")
            struct.pack_into("<Q", ro, off, RO + symbols[sym_idx]["st_value"] + addend)
    u = unicorn.Uc(unicorn.UC_ARCH_X86, unicorn.UC_MODE_64)
    for addr, size in ((TEXT, len(text)), (RO, len(ro)), (STACK, 0x10000), (STUB, 0x1000),
                       (STOP, 0x1000)):
        u.mem_map(addr, (size + 4095) & ~4095)
    u.mem_write(TEXT, bytes(text))
    u.mem_write(RO, bytes(ro))
    start = TEXT + sym["st_value"]
    out = []
    for device, subvendor, subdevice in probes:
        u.reg_write(x86.UC_X86_REG_RDI, device)
        u.reg_write(x86.UC_X86_REG_RSI, subvendor)
        u.reg_write(x86.UC_X86_REG_RDX, subdevice)
        u.mem_write(STACK + 0xFF00, struct.pack("<Q", STOP))
        u.reg_write(x86.UC_X86_REG_RSP, STACK + 0xFF00)
        u.emu_start(start, STOP, count=count * 16 + 64)
        require(u.reg_read(x86.UC_X86_REG_RIP) == STOP, f"{NAME} did not return")
        ptr = u.reg_read(x86.UC_X86_REG_RAX)
        require(RO <= ptr < RO + len(ro), f"result {ptr:#x} outside .rodata")
        raw = bytes(u.mem_read(ptr, 128))
        out.append(raw[:raw.index(b"\0")].decode("ascii"))
    return out


def rust_str(s: str) -> str:
    require(all(0x20 <= ord(c) < 0x7F for c in s), f"non-printable name {s!r}")
    return '"' + s.replace("\\", "\\\\").replace('"', '\\"') + '"'


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--check", action="store_true", help="Verify the files without writing.")
    p.add_argument("--rm-object", default=None, help="Path to 580.178.04 nv-kernel.o_binary.")
    options = p.parse_args(argv)

    parsed = parse_elf64_rm_object(discover_rm_object(options.rm_object))
    base, rows = read_table(parsed)
    require(all((v, s) != NO_MATCH for _, v, s, _ in rows), "a row uses the no-match pair")
    devices = sorted({d for d, _, _, _ in rows})
    require(not set(UNLISTED) & set(devices), "an unlisted probe device is in the table")

    probes = [(d, v, s) for d, v, s, _ in rows]
    probes += [(d, *NO_MATCH) for d in devices] + [(d, 0, 0) for d in devices]
    probes += [(d, 0x10DE, 0) for d in UNLISTED]
    original = run_original(parsed, base, len(rows), probes)
    for probe, got in zip(probes, original, strict=True):
        want = model(rows, *probe)
        require(got == want, f"{probe}: original {got!r}, model {want!r}")

    names: list[str] = []
    index: dict[str, int] = {}
    for _, _, _, n in rows:
        if n not in index:
            index[n] = len(names)
            names.append(n)
    header = [
        "// Generated by tools/generate_device_names.py; do not edit.",
        f"// The `rm_get_device_name` table of 580.178.04 nv-kernel.o_binary (sha256 {DIGEST}),",
        "// in table order: (device, subsystem vendor, subsystem device, index into NAMES).",
    ]
    lines = header + [f"pub static DEVICE_NAMES: [(u16, u16, u16, u16); {len(rows)}] = ["]
    cells = [f"({d:#06x}, {v:#06x}, {s:#06x}, {index[n]})" for d, v, s, n in rows]
    lines += ["    " + ", ".join(cells[i:i + 3]) + "," for i in range(0, len(cells), 3)]
    lines += ["];", f"pub static NAMES: [&str; {len(names)}] = ["]
    lines += [f"    {rust_str(n)}," for n in names]
    lines.append("];")
    write_or_check_text(TABLE_RS, "\n".join(lines) + "\n", options.check, "device name table")

    # Replayed subset: keeps the vector file reviewable while covering every branch.
    keep = []
    seen = set()
    # Devices with a row that has only one subsystem ID zero: such a row is an exact row,
    # not a subsystem-0 row, which only these probes tell apart.
    half = {d for d, v, s, _ in rows if (v == 0) != (s == 0)}
    for i, (probe, got) in enumerate(zip(probes, original, strict=True)):
        d, v, s = probe
        legacy = d < 0x1340
        row_probe = i < len(rows)
        pick = (
            (not row_probe and (v, s) == NO_MATCH and (not legacy or d % 64 == 0))
            or (not row_probe and d in UNLISTED)
            or (row_probe and (v == 0) != (s == 0))
            or (not row_probe and (v, s) == NO_MATCH and d in half)
            or (row_probe and not legacy and i % 5 == 0)
            or (row_probe and legacy and i % 200 == 0)
            or (not row_probe and (v, s) == (0, 0) and d % 32 == 0)
        )
        if pick and probe not in seen:
            seen.add(probe)
            keep.append((probe, got))
    vec = [
        "// Generated by tools/generate_device_names.py; do not edit.",
        f"// Original 580.178.04 `{NAME}` (nv-kernel.o_binary sha256 {DIGEST})",
        "// executed under Unicorn: (device, subsystem vendor, subsystem device, name).",
        "pub(super) const CASES: &[(u16, u16, u16, &str)] = &[",
    ]
    vec += [f"    ({d:#06x}, {v:#06x}, {s:#06x}, {rust_str(n)})," for (d, v, s), n in keep]
    vec.append("];")
    write_or_check_text(VECTORS_RS, "\n".join(vec) + "\n", options.check, "device name vectors")
    print(f"{len(rows)} rows, {len(names)} names, {len(devices)} devices; "
          f"{len(probes)} original lookups agree with the model; {len(keep)} kept as vectors")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
