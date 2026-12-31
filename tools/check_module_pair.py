#!/usr/bin/env python3
"""Whether CONSUMER loads against PROVIDER: every symbol of the nvidia_rs modules (`nv_rs_*`, and `nvdriver_pci_*` of
nvidia_rs_dma_retention.ko) CONSUMER imports is exported by PROVIDER, and where both carry a CONFIG_MODVERSIONS CRC
for it, the two are equal. More providers can follow: a symbol then counts as exported by the first of them that
exports it (the Stage 2 nvidia_rs_drm.ko imports from nvidia_rs.ko and from nvidia_rs_modeset.ko). Consumers and
providers may be uncompressed or end in .ko.gz, .ko.xz or .ko.zst.

The kernel refuses a module that imports a symbol nothing exports ("Unknown symbol") or whose recorded CRC differs
from the exporter's ("disagrees about version of symbol"). It accepts a CRC missing on either side (the module is
tainted instead), so that is not a refusal here either. Only these names are checked: the rest come from the kernel
or other modules.

PROVIDER's exports are its `__ksymtab_<symbol>` entries; the CRC of each is `__crc_<symbol>`, an absolute value on
older kernels and a 32-bit word in the CRC table section on newer ones.

tools/reload_stage1.sh runs it on the staged copies it installs and loads (the modeset bridge against nvidia_rs.ko),
before anything is replaced or torn down. Exit status: 0 the pair matches, 1 it does not (each problem on stderr),
2 a module could not be read.
"""
from __future__ import annotations

import argparse
from pathlib import Path
import re
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from bridge_modversions import parse_elf_symbols, read_elf_modversions, run, uncompressed_ko  # noqa: E402

# Wide readelf rows: index, name, type, address, offset, size.
_SECTION_ROW = re.compile(r"^\s*\[\s*(\d+)\]\s+(\S+)\s+\S+\s+\S+\s+([0-9a-fA-F]+)\s+([0-9a-fA-F]+)")
_EXPORT = "__ksymtab_"
_CRC = "__crc_"


def provider_exports(path: Path) -> dict[str, int | None]:
    """Each symbol PROVIDER exports, with its CRC (None when it records none)."""
    offsets = {}
    for line in run("readelf", "-SW", str(path)).splitlines():
        match = _SECTION_ROW.match(line)
        if match:
            offsets[int(match[1])] = (int(match[3], 16), int(match[4], 16))
    data = path.read_bytes()
    exports: set[str] = set()
    crcs: dict[str, int] = {}
    for line in run("readelf", "-sW", str(path)).splitlines():
        parts = line.split()
        if len(parts) < 8 or not parts[0].endswith(":"):
            continue
        value, ndx, name = parts[1], parts[6], parts[7]
        if ndx == "UND":
            continue
        if name.startswith(_EXPORT):
            exports.add(name[len(_EXPORT):])
        elif name.startswith(_CRC):
            if ndx == "ABS":
                crc = int(value, 16) & 0xFFFFFFFF
            else:
                offset, size = offsets[int(ndx)]
                at = int(value, 16)
                if at + 4 > size:
                    raise ValueError(f"{path}: {name} lies outside its section")
                word = data[offset + at : offset + at + 4]
                if len(word) != 4:
                    raise ValueError(f"{path}: truncated CRC for {name}")
                crc = int.from_bytes(word, "little")
            crcs[name[len(_CRC):]] = crc
    return {symbol: crcs.get(symbol) for symbol in exports}


def consumer_versions(path: Path) -> dict[str, str]:
    """The CRCs CONSUMER recorded for its imports (none without CONFIG_MODVERSIONS), read from the ELF sections
    themselves: `modprobe --dump-modversions` rejects the compact records newer kernels write."""
    return read_elf_modversions(path)


def pair_problems(consumer: Path, provider: Path | list[Path],
                  prefix: str | tuple[str, ...] = ("nv_rs_", "nvdriver_pci_")) -> list[str]:
    providers = [provider] if isinstance(provider, Path) else list(provider)
    with uncompressed_ko(consumer) as ko:
        _, undefined = parse_elf_symbols(ko)
        versions = consumer_versions(ko)
    imports = sorted(symbol for symbol in undefined if symbol.startswith(prefix))
    exports: dict[str, int | None] = {}
    for path in providers:
        with uncompressed_ko(path) as ko:
            for symbol, crc in provider_exports(ko).items():
                exports.setdefault(symbol, crc)
    problems = []
    for symbol in imports:
        if symbol not in exports:
            problems.append(f"{symbol}: imported, but not exported by {' or '.join(str(p) for p in providers)}")
            continue
        wanted, exported = versions.get(symbol), exports[symbol]
        if wanted is not None and exported is not None and int(wanted, 16) != exported:
            problems.append(f"{symbol}: imported with CRC {wanted}, exported with 0x{exported:08x}")
    return problems


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("consumer", type=Path)
    parser.add_argument("provider", type=Path, nargs="+")
    args = parser.parse_args()
    try:
        problems = pair_problems(args.consumer, args.provider)
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
        print(f"error: cannot read the modules: {error}", file=sys.stderr)
        return 2
    for problem in problems:
        print(f"  {problem}", file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
