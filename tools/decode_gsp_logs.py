#!/usr/bin/env python3
"""Decode GSP-RM LibOS log rings against the GSP-RM firmware ELF (gsp_ga10x.bin / gsp_tu10x.bin).

Supports two input modes:
  1. Linux dmesg output from `ga10x_gsp.rs::dump_libos_logs()` (`--dmesg <file|->`),
     which emits:
       ga10x: libos log (index, put) <idx_hex> <put_hex> 0 0
       ga10x: libos q (log<<32|pos, q0, q1, q2) <tag_hex> <q0_hex> <q1_hex> <q2_hex>
  2. Raw binary ring dumps (`--logs-dir <dir>`), containing `gsplog_{init,intr,rm}.bin`
     or `nvwin_gsplog_{init,intr,rm}.bin` (u64 put counter at +0 followed by u64 ring words).

Supports both record encodings (`--format auto|packed|pointer`):
  - `packed` (580.178.04 `LibosLogCursor`, default in `auto`): arguments first, then a packed
    metadata trailer word `(task_id << 56) | (entry_qwords << 48) | meta_offset`, then a u64
    timestamp (`entry_qwords` in `2..=22`, walked backwards from the ring tail).
  - `pointer` (R620+ leading-pointer ring): a u64 `libosLogMetadata` pointer followed by
    `argc` u64 arguments.

Read-only: writes only to stdout/stderr.
"""

from __future__ import annotations

import argparse
from collections.abc import Iterable
from dataclasses import dataclass
from pathlib import Path
import re
import struct
import sys

LOG_NAMES_LIBOS2 = ("init", "rm")
LOG_NAMES_LIBOS3 = ("init", "intr", "rm")
MAX_DMESG_RINGS = 8  # ga10x_gsp.rs: logs[], including all LOGS_GMC slots.
MAX_DMESG_WORDS = 768
LIBOS_LOG_BYTES = 0x10000  # Includes the put counter in both Linux and nvwin dumps.
MAX_ELF_HEADERS = 16384  # Shared by the outer image and all nested images.
MAX_PACKED_ENTRY_QWORDS = 22
MAX_FORMAT_FIELD = 4096

_DEVICE = re.compile(r"\b[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]\b", re.I)
_DMESG_HEADER = re.compile(
    r"libos log \(index, put\)\s+([0-9a-fA-F]+)\s+([0-9a-fA-F]+)\s+[0-9a-fA-F]+\s+[0-9a-fA-F]+"
)
_DMESG_ADVANCED = re.compile(
    r"libos log advanced during dump \(index, put_before, put_after\)"
    r"\s+([0-9a-fA-F]+)\s+([0-9a-fA-F]+)\s+([0-9a-fA-F]+)\s+[0-9a-fA-F]+"
)
_DMESG_QWORD = re.compile(
    r"libos q \(log<<32\|pos, q0, q1, q2\)\s+([0-9a-fA-F]+)\s+([0-9a-fA-F]+)\s+([0-9a-fA-F]+)\s+([0-9a-fA-F]+)"
)


@dataclass
class Region:
    origin: str
    name: str
    addr: int
    data: bytes | memoryview

    def contains(self, addr: int, n: int = 1) -> bool:
        return self.addr <= addr and addr + n <= self.addr + len(self.data)


def parse_elf(blob: bytes, origin: str) -> tuple[list[Region], list[str]]:
    """Return (regions, section_table_lines) for an ELF32/ELF64 little-endian image."""
    return _parse_elf(memoryview(blob), origin, 0, [MAX_ELF_HEADERS])


def _parse_elf(blob: memoryview, origin: str, depth: int, remaining: list[int]) -> tuple[list[Region], list[str]]:
    regions: list[Region] = []
    table: list[str] = []
    if blob[:4] != b"\x7fELF" or len(blob) < 0x34 or blob[4] not in (1, 2):
        return regions, table
    is64 = blob[4] == 2
    if blob[5] != 1:
        table.append(f"{origin}: big-endian ELF not supported")
        return regions, table
    try:
        if is64:
            (e_phoff, e_shoff) = struct.unpack_from("<QQ", blob, 0x20)
            (e_phentsize, e_phnum, e_shentsize, e_shnum, e_shstrndx) = struct.unpack_from(
                "<HHHHH", blob, 0x36
            )
        else:
            (e_phoff, e_shoff) = struct.unpack_from("<II", blob, 0x1C)
            (e_phentsize, e_phnum, e_shentsize, e_shnum, e_shstrndx) = struct.unpack_from(
                "<HHHHH", blob, 0x2A
            )
    except struct.error:
        return regions, table

    if e_shnum and (e_shentsize < (64 if is64 else 40) or e_shoff + e_shnum * e_shentsize > len(blob)):
        return regions, table
    if e_phnum and (e_phentsize < (56 if is64 else 32) or e_phoff + e_phnum * e_phentsize > len(blob)):
        return regions, table
    remaining[0] -= e_shnum + e_phnum
    if remaining[0] < 0:
        raise ValueError("too many firmware ELF headers")

    sections = []
    for i in range(e_shnum):
        off = e_shoff + i * e_shentsize
        if is64:
            name, typ, flags, addr, offset, size = struct.unpack_from("<IIQQQQ", blob, off)
        else:
            name, typ, flags, addr, offset, size = struct.unpack_from("<IIIIII", blob, off)
        sections.append((name, typ, flags, addr, offset, size))

    strtab = blob[:0]
    if 0 <= e_shstrndx < len(sections):
        _, _, _, _, so, ss = sections[e_shstrndx]
        strtab = blob[so : so + ss]

    def sname(idx: int) -> str:
        raw, nul, _ = bytes(strtab[idx : idx + 256]).partition(b"\0")
        return raw.decode("ascii") if nul and all(0x20 <= c <= 0x7E for c in raw) else "?"

    for name_idx, typ, _flags, addr, offset, size in sections:
        name = sname(name_idx)
        table.append(
            f"{'  ' * depth}{origin}: {name:<28} type={typ:<3} addr=0x{addr:012x} "
            f"off=0x{offset:08x} size=0x{size:x}"
        )
        if typ == 8 or size == 0 or offset + size > len(blob):  # SHT_NOBITS / out-of-bounds
            continue
        data = blob[offset : offset + size]
        if addr:
            regions.append(Region(origin, name, addr, data))
        # Sections without a VMA can still act as offset-0 spaces for nested log ELFs.
        if "log" in name.lower():
            regions.append(Region(origin, name + "@0", 0, data))
        if depth < 2 and data[:4] == b"\x7fELF":
            sub_regions, sub_table = _parse_elf(data, f"{origin}/{name}", depth + 1, remaining)
            regions.extend(sub_regions)
            table.extend(sub_table)

    for i in range(e_phnum):
        off = e_phoff + i * e_phentsize
        if is64:
            p_type, _flags, p_offset, p_vaddr, _paddr, p_filesz = struct.unpack_from(
                "<IIQQQQ", blob, off
            )
        else:
            p_type, p_offset, p_vaddr, _paddr, p_filesz = struct.unpack_from(
                "<IIIII", blob, off
            )
        if p_type == 1 and p_filesz and p_offset + p_filesz <= len(blob):
            regions.append(
                Region(origin, f"PT_LOAD@0x{p_vaddr:x}", p_vaddr, blob[p_offset : p_offset + p_filesz])
            )
    return regions, table


class Resolver:
    def __init__(self, regions: list[Region]):
        # Prefer logging sections first, then everything else.
        self.regions = sorted(regions, key=lambda r: (0 if "log" in r.name.lower() else 1))

    def read(self, addr: int, n: int) -> bytes | None:
        for r in self.regions:
            if r.contains(addr, n):
                o = addr - r.addr
                return bytes(r.data[o : o + n])
        return None

    def cstr(self, addr: int, limit: int = 512) -> str | None:
        for r in self.regions:
            if r.contains(addr):
                o = addr - r.addr
                raw, nul, _ = bytes(r.data[o : o + limit]).partition(b"\0")
                if not nul:
                    return None
                if any(c < 0x09 or (0x0D < c < 0x20) or c > 0x7E for c in raw):
                    return None
                return raw.decode("ascii")
        return None

    def metadata(self, ptr: int):
        raw = self.read(ptr, 24)
        if raw is None:
            return None
        filename, fmt, line, argc, level = struct.unpack_from("<QQIBB", raw)
        if argc > 32:
            return None
        fmt_s = self.cstr(fmt)
        if not fmt_s:
            return None
        return (self.cstr(filename) or "?", fmt_s, line, argc, level)


_FMT = re.compile(r"%([-+ #0]*)(\d+|\*)?(?:\.(\d+|\*))?(hh|h|ll|l|z|j|t|L)?([diouxXcspn%])")


def render(fmt: str, args: list[int], res: Resolver) -> str:
    it = iter(args)

    def nxt() -> int:
        return next(it)

    def field_int() -> int:
        value = nxt() & 0xFFFFFFFF
        return value - (1 << 32) if value & 0x80000000 else value

    def sub(m: re.Match) -> str:
        flags, width, prec, length, conv = m.groups()
        if conv == "%":
            return "%"
        if width == "*":
            n = field_int()
            if n < 0:
                flags += "-"
            width = str(abs(n))
        if prec == "*":
            n = field_int()
            prec = str(n) if n >= 0 else None
        # Both the firmware format and captured '*' arguments can request padding.
        if any(field and int(field) > MAX_FORMAT_FIELD for field in (width, prec)):
            raise ValueError("excessive log field width or precision")
        v = nxt()
        # %s and %p carry 64-bit firmware addresses without a length modifier.
        # Only integer conversions narrow to their C width.
        if conv in "spn":
            pass
        elif length == "hh":
            v &= 0xFF
            if conv in "di" and v & 0x80:
                v -= 1 << 8
        elif length == "h":
            v &= 0xFFFF
            if conv in "di" and v & 0x8000:
                v -= 1 << 16
        elif length not in ("ll", "l", "z", "j", "t"):
            v &= 0xFFFFFFFF
            if conv in "di" and v & 0x80000000:
                v -= 1 << 32
        elif conv in "di" and v & (1 << 63):
            v -= 1 << 64
        spec = "%" + (flags or "") + (width or "") + (("." + prec) if prec else "")
        if conv == "s":
            s = res.cstr(v)
            return (spec + "s") % (s if s is not None else f"<str@0x{v:x}>")
        if conv == "c":
            return chr(v & 0xFF) if 0x20 <= (v & 0xFF) < 0x7F else "?"
        if conv == "p":
            return f"0x{v:x}"
        if conv == "n":
            return ""
        if conv == "u":
            return (spec + "d") % (v & ((1 << 64) - 1))
        return (spec + conv) % v

    try:
        return _FMT.sub(sub, fmt).rstrip("\n")
    except (TypeError, ValueError, StopIteration):
        return fmt.rstrip("\n") + "  args=" + " ".join(f"0x{a:x}" for a in args)


def ring_words(blob: bytes) -> tuple[int, list[int | None]]:
    if len(blob) > LIBOS_LOG_BYTES:
        raise ValueError(f"raw ring exceeds {LIBOS_LOG_BYTES} bytes")
    if len(blob) % 8:
        raise ValueError("raw ring ends in a partial qword")
    if len(blob) < 16:
        return 0, []
    put = struct.unpack_from("<Q", blob, 0)[0]
    n = (len(blob) - 8) // 8
    words: list[int | None] = list(struct.unpack_from(f"<{min(put, n)}Q", blob, 8))
    if put <= n:
        return put, words
    start = put % n
    return put, words[start:] + words[:start]


@dataclass
class DmesgRing:
    put: int | None
    words: list[int | None]
    advanced: tuple[int, int] | None = None


def parse_dmesg_rings(text: str | Iterable[str]) -> dict[int, DmesgRing]:
    """Parse `dump_libos_logs()` lines from Linux dmesg by ring index.

    `None` marks a missing header counter or a dropped word. The latest header
    selects the capture; device tags, where present, keep other GPUs out of it.
    """
    rings: dict[int, DmesgRing] = {}
    devices: dict[int, str] = {}
    for line in text.splitlines() if isinstance(text, str) else text:
        hm = _DMESG_HEADER.search(line)
        match = hm or _DMESG_QWORD.search(line) or _DMESG_ADVANCED.search(line)
        if not match or any(len(field) > 16 for field in match.groups()):
            continue
        tag, *values = (int(field, 16) for field in match.groups())
        idx = tag >> 32 if match.re is _DMESG_QWORD else tag
        if idx >= MAX_DMESG_RINGS:
            continue
        dev = _DEVICE.search(line, 0, match.start())
        device = dev.group().lower() if dev else ""
        if hm:
            if idx in rings:
                print(f"warning: ring {idx}: new header replaces earlier capture", file=sys.stderr)
            devices[idx] = device
            rings[idx] = DmesgRing(values[0], [None] * min(values[0], MAX_DMESG_WORDS))
            continue
        if device and devices.get(idx) and devices[idx] != device:
            print(f"warning: ring {idx}: ignoring line from another device ({device})", file=sys.stderr)
            continue
        if match.re is _DMESG_ADVANCED:
            before, after = values
            print(f"warning: ring {idx}: put advanced during dump: {before} -> {after}", file=sys.stderr)
            if idx in rings and rings[idx].put in (None, before):
                rings[idx].advanced = (before, after)
            continue
        pos = tag & 0xFFFFFFFF
        if pos >= MAX_DMESG_WORDS or pos % 3:
            continue
        if device:
            devices[idx] = device
        ring = rings.setdefault(idx, DmesgRing(None, []))
        if ring.put is None and pos + 3 > len(ring.words):
            ring.words.extend([None] * (pos + 3 - len(ring.words)))
        for at, word in enumerate(values, pos):
            if at >= len(ring.words):
                break
            if ring.words[at] not in (None, word):
                print(f"warning: ring {idx}: conflicting words at position {at}", file=sys.stderr)
            ring.words[at] = word
    return dict(sorted(rings.items()))


def resolve_ring_names(
    ring_indices: list[int], fw_path: Path, layout: str = "auto"
) -> dict[int, str]:
    """Map ring indices to logical names for LibOS2 ([INIT, RM]) vs LibOS3 ([INIT, INTR, RM])."""
    if layout == "libos2":
        names = LOG_NAMES_LIBOS2
    elif layout == "libos3":
        names = LOG_NAMES_LIBOS3
    else:
        fw_lower = fw_path.name.lower()
        is_libos2 = "tu10x" in fw_lower or (
            "ga10x" not in fw_lower and 2 not in ring_indices and len(ring_indices) <= 2
        )
        names = LOG_NAMES_LIBOS2 if is_libos2 else LOG_NAMES_LIBOS3
    return {
        idx: (names[idx] if 0 <= idx < len(names) else f"ring{idx}")
        for idx in ring_indices
    }


PackedRecord = tuple[int, int, int, int, str, int, int, str]


def decode_packed_records(
    words: list[int | None], res: Resolver
) -> tuple[list[PackedRecord], int]:
    """Walk backwards from the ring tail decoding 580.178.04 `LibosLogCursor` records.

    Returns (chronological records, remaining unparsed leading word count).
    Each tuple is (start, exclusive end, task_id, timestamp, filename, line, level, rendered).
    """
    records: list[PackedRecord] = []
    cursor = len(words)
    while cursor and words[cursor - 1] is None:
        cursor -= 1
    end = cursor
    search = MAX_PACKED_ENTRY_QWORDS - 1 if cursor < len(words) else 0
    while cursor >= 2:
        ts = words[cursor - 1]
        meta = words[cursor - 2]
        if ts is None or meta is None:
            # A gap can cut through a trailer. Only the partial record before
            # that gap can hide the next boundary; never scan an intact dump.
            cursor -= 1 if ts is None else 2
            search = MAX_PACKED_ENTRY_QWORDS - 1
            continue
        entry_qwords = (meta >> 48) & 0xFF
        meta_ptr = meta & 0x0000_FFFF_FFFF_FFFF
        md = res.metadata(meta_ptr) if 2 <= entry_qwords <= min(cursor, MAX_PACKED_ENTRY_QWORDS) else None
        if md is None or md[3] != entry_qwords - 2:
            if not search:
                break
            cursor -= 1
            search -= 1
            continue
        search = 0
        filename, fmt, line, _, level = md
        base = cursor - entry_qwords
        arg_slice = words[base : cursor - 2]
        cursor = base
        if None in arg_slice:
            continue  # The validated trailer still gives the previous boundary.
        task_id = (meta >> 56) & 0xFF
        args = [a for a in arg_slice if a is not None]
        short = filename.replace("\\", "/").rsplit("/", 1)[-1]
        records.append((base, base + entry_qwords, task_id, ts, short, line, level, render(fmt, args, res)))
    records.reverse()
    return records, records[0][0] if records else end


def decode_words(
    name: str,
    put: int | None,
    words: list[int | None],
    res: Resolver,
    raw: bool,
    fmt_mode: str = "auto",
    advanced: tuple[int, int] | None = None,
) -> int:
    packed, rem = [], len(words)
    if fmt_mode in ("auto", "packed"):
        packed, rem = decode_packed_records(words, res)
        # Without a header, up to two zeros can pad the last triple. Prefer a
        # valid full record (including a zero timestamp) over a shorter one.
        if put is None and (not packed or packed[-1][1] != len(words)):
            for pad in (1, 2):
                if len(words) < pad + 2 or words[-pad] != 0:
                    break
                candidate, leading = decode_packed_records(words[:-pad], res)
                if candidate and candidate[-1][1] == len(words) - pad:
                    words = words[:-pad]
                    packed, rem = candidate, leading
                    break
    missing = sum(1 for w in words if w is None)
    missing_note = f"  missing={missing}" if missing else ""
    counter = put if put is not None else "unknown"
    torn = f"  possibly torn: put {advanced[0]} -> {advanced[1]}" if advanced else ""
    print(f"\n===== LOG{name.upper()}  put={counter}  words={len(words)}{missing_note}{torn} =====")
    if not words:
        print("(empty)")
        return 0

    if packed or fmt_mode == "packed":
        def show_gap(start: int, stop: int) -> None:
            if raw:
                for idx in range(start, stop):
                    w = words[idx]
                    val = "<missing>" if w is None else f"0x{w:016x}"
                    print(f"  [{idx:5d}] ?? {val}")

        pos = decoded_words = 0
        for base, end, task_id, ts, short, line, level, text in packed:
            show_gap(pos, base)
            print(f"  [{base:5d}] T{task_id} L{level} ts={ts} {short}:{line}: {text}")
            decoded_words += end - base
            pos = end
        show_gap(pos, len(words))
        other = len(words) - decoded_words - rem
        detail = f", {other} unresolved words after that" if other else ""
        print(f"-- {len(packed)} packed records decoded, {rem} leading words unparsed{detail}")
        return len(packed)

    i = 0
    decoded = unresolved = 0
    while i < len(words):
        w = words[i]
        if w is None:
            unresolved += 1
            if raw:
                print(f"  [{i:5d}] ?? <missing>")
            i += 1
            continue
        md = res.metadata(w)
        if md is None:
            unresolved += 1
            if raw:
                print(f"  [{i:5d}] ?? 0x{w:016x}")
            i += 1
            continue
        filename, fmt, line, argc, level = md
        arg_slice = words[i + 1 : i + 1 + argc]
        if len(arg_slice) < argc or any(a is None for a in arg_slice):
            unresolved += 1
            if raw:
                print(f"  [{i:5d}] ?? 0x{w:016x} (truncated/missing args)")
            i += 1
            continue
        args = [a for a in arg_slice if a is not None]
        short = filename.replace("\\", "/").rsplit("/", 1)[-1]
        print(f"  [{i:5d}] L{level} {short}:{line}: {render(fmt, args, res)}")
        decoded += 1
        i += 1 + argc
    print(f"-- {decoded} records decoded, {unresolved} unresolved words")
    if decoded == 0:
        print("   First 32 raw words (send these if nothing decoded):")
        for j in range(0, min(32, len(words)), 4):
            chunk = [
                "<missing>       " if w is None else f"{w:016x}"
                for w in words[j : j + 4]
            ]
            print("   " + " ".join(chunk))
    return decoded


def decode(
    name: str, blob: bytes, res: Resolver, raw: bool, fmt_mode: str = "auto"
) -> int:
    put, words = ring_words(blob)
    return decode_words(name, put, words, res, raw, fmt_mode=fmt_mode)


def main() -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument("--fw", required=True, help="GSP-RM firmware ELF (e.g. gsp_ga10x.bin)")
    src = ap.add_mutually_exclusive_group(required=True)
    src.add_argument(
        "--dmesg",
        help="File containing Linux dmesg output from dump_libos_logs() (or '-' for stdin)",
    )
    src.add_argument(
        "--logs-dir",
        help="Directory holding raw gsplog_{init,intr,rm}.bin or nvwin_gsplog_{init,intr,rm}.bin",
    )
    ap.add_argument(
        "--format",
        choices=("auto", "packed", "pointer"),
        default="auto",
        help="Record format: packed (580 LibosLogCursor), pointer (R620+), or auto (default)",
    )
    ap.add_argument(
        "--layout",
        choices=("auto", "libos2", "libos3"),
        default="auto",
        help="Ring index naming: libos2 ([init, rm]), libos3 ([init, intr, rm]), or auto",
    )
    ap.add_argument("--raw", action="store_true", help="Also print words that did not resolve")
    ap.add_argument("--sections", action="store_true", help="Print the firmware section table")
    args = ap.parse_args()

    fw_path = Path(args.fw)
    fw = fw_path.read_bytes()
    print(f"Firmware: {args.fw}  size={len(fw)}  head={fw[:8].hex()}")
    try:
        regions, table = parse_elf(fw, "fw")
    except ValueError as exc:
        ap.error(str(exc))
    if args.sections or not regions:
        print("\n".join(table) if table else "(no ELF section table parsed)")
    if not regions:
        print(
            "No mappable sections found: please report this output so the decoder can be adapted.",
            file=sys.stderr,
        )
        return 2
    print(f"Mapped {len(regions)} regions from the firmware image.")
    res = Resolver(regions)

    if args.dmesg is not None:
        if args.dmesg == "-":
            rings = parse_dmesg_rings(sys.stdin)
        else:
            with Path(args.dmesg).open(encoding="utf-8", errors="replace") as stream:
                rings = parse_dmesg_rings(stream)
        if not rings:
            print("No libos log entries found in dmesg input.", file=sys.stderr)
            return 1
        names = resolve_ring_names(list(rings.keys()), fw_path, layout=args.layout)
        for idx, ring in rings.items():
            decode_words(names[idx], ring.put, ring.words, res, args.raw, args.format, ring.advanced)
        return 0

    found = False
    logs_dir = Path(args.logs_dir)
    for name in LOG_NAMES_LIBOS3:
        candidates = (
            logs_dir / f"gsplog_{name}.bin",
            logs_dir / f"nvwin_gsplog_{name}.bin",
        )
        path = next((p for p in candidates if p.exists()), None)
        if path is None:
            print(f"\n(missing {candidates[0]})")
            continue
        found = True
        try:
            with path.open("rb") as stream:
                blob = stream.read(LIBOS_LOG_BYTES + 1)
            decode(name, blob, res, args.raw, fmt_mode=args.format)
        except (OSError, ValueError) as exc:
            print(f"{path}: {exc}", file=sys.stderr)
            return 1
    if not found:
        print("No gsplog_*.bin / nvwin_gsplog_*.bin files found.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
