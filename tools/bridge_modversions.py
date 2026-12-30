"""Read ELF symbols, symvers, and modversions sections emitted by Linux modpost."""
from __future__ import annotations

from contextlib import AbstractContextManager, contextmanager
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tempfile
from typing import Callable, Iterator


ROOT = Path(__file__).resolve().parents[1]
VERSION_MK = ROOT / "version.mk"
MODVERSION_SECTION_NAMES = frozenset({
    "__versions",
    "__version_ext_crcs",
    "__version_ext_names",
})
_SECTION_HEADER_RE = re.compile(r"^\s*\[\s*\d+\]\s+(\S+)")
_SYMBOL_NAME_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_.]*$")
# struct modversion_info { unsigned long crc; char name[MODULE_NAME_LEN - sizeof(unsigned long)]; }
_MODULE_NAME_LEN = 64
_ULONG_SIZE = struct.calcsize("N")
_CRC_SECTION = "__version_ext_crcs"
_NAME_SECTION = "__version_ext_names"
# Wide readelf rows include the section index, name, type, address, offset and size.
_SECTION_ROW = re.compile(r"^\s*\[\s*\d+\]\s+(\S+)\s+\S+\s+\S+\s+([0-9a-fA-F]+)\s+([0-9a-fA-F]+)")


TOOL_TIMEOUT = 60


def find_tool(name: str) -> str:
    return shutil.which(name) or f"/sbin/{name}"


def run(*args: str) -> str:
    return subprocess.check_output(args, text=True, timeout=TOOL_TIMEOUT)


@contextmanager
def uncompressed_ko(path: Path) -> Iterator[Path]:
    suffix = path.suffix
    if suffix not in (".zst", ".xz", ".gz"):
        yield path
        return
    cmd = {".zst": ["zstd", "-dc"], ".xz": ["xz", "-dc"], ".gz": ["gzip", "-dc"]}[suffix]
    with tempfile.TemporaryDirectory(prefix="nvrs-ko-") as tmpdir:
        out = Path(tmpdir) / path.stem
        out.write_bytes(subprocess.check_output(cmd + [str(path)], timeout=TOOL_TIMEOUT))
        yield out


def parse_elf_symbols(
    path: Path,
    *,
    run_fn: Callable[..., str] | None = None,
    uncompressed_ko_fn: Callable[[Path], AbstractContextManager[Path]] | None = None,
) -> tuple[set[str], set[str]]:
    defined: set[str] = set()
    undefined: set[str] = set()
    exec_fn = run if run_fn is None else run_fn
    open_ko = uncompressed_ko if uncompressed_ko_fn is None else uncompressed_ko_fn
    with open_ko(path) as ko:
        for line in exec_fn("readelf", "-sW", str(ko)).splitlines():
            parts = line.split()
            if len(parts) < 8 or not parts[0].endswith(":"):
                continue
            bind, ndx, name = parts[4], parts[6], parts[7]
            if ndx == "UND":
                undefined.add(name)
            elif bind == "GLOBAL":
                defined.add(name)
    return defined, undefined


def has_modversions_section(
    ko_path: Path,
    *,
    run_fn: Callable[..., str] | None = None,
) -> bool:
    exec_fn = run if run_fn is None else run_fn
    for line in exec_fn("readelf", "-SW", str(ko_path)).splitlines():
        m = _SECTION_HEADER_RE.match(line)
        if m and m.group(1) in MODVERSION_SECTION_NAMES:
            return True
    return False


def read_reference_driver_version(path: Path = VERSION_MK) -> str:
    if not path.exists():
        return ""
    for line in path.read_text().splitlines():
        if line.startswith("REFERENCE_DRIVER_VERSION"):
            _, _, value = line.partition(":=")
            if not value:
                _, _, value = line.partition("=")
            return value.strip()
    return ""


def _parse_compact_versions(data: bytes) -> dict[str, str] | None:
    """Variable-length {u32 len; u32 crc; char name[]} records, or None if absent."""
    out: dict[str, str] = {}
    offset = 0
    while offset < len(data):
        if data[offset:] == b"\0" * (len(data) - offset):
            break
        if offset + 8 > len(data):
            return None
        length, crc = struct.unpack_from("<II", data, offset)
        if length < 9 or offset + length > len(data):
            return None
        name = data[offset + 8 : offset + length].split(b"\0")[0].decode("ascii", "replace")
        if not _SYMBOL_NAME_RE.match(name):
            return None
        out[name] = f"0x{crc:08x}"
        offset += length
    return out or None


def parse_versions_section(data: bytes) -> dict[str, str]:
    """symbol -> CRC from a __versions section.

    `modprobe --dump-modversions` only understands the fixed-layout records older kernels
    emit: struct modversion_info is MODULE_NAME_LEN bytes, an unsigned long CRC followed by
    the name padded to the rest. Kernels that moved to compact records store variable-length
    {u32 len; u32 crc; char name[]} entries and kmod rejects the whole section with EINVAL,
    so read both layouts here.
    """
    compact = _parse_compact_versions(data)
    if compact is not None:
        return compact
    out: dict[str, str] = {}
    for index in range(0, len(data) - len(data) % _MODULE_NAME_LEN, _MODULE_NAME_LEN):
        crc = int.from_bytes(data[index : index + _ULONG_SIZE], "little") & 0xFFFFFFFF
        name = data[index + _ULONG_SIZE : index + _MODULE_NAME_LEN]
        name = name.split(b"\0")[0].decode("ascii", "replace")
        if name:
            out[name] = f"0x{crc:08x}"
    return out


def parse_symvers(path: Path) -> dict[str, str]:
    out: dict[str, str] = {}
    for line in path.read_text().splitlines():
        parts = line.split()
        if len(parts) >= 2:
            out[parts[1]] = parts[0]
    return out


def read_elf_modversions(ko_path: Path) -> dict[str, str]:
    """Read imported symbol CRCs directly from ELF sections (extended table, else __versions)."""
    extended = read_extended_modversions(ko_path)
    if extended is not None:
        return extended
    section = read_section_bytes(ko_path, "__versions")
    return parse_versions_section(section) if section else {}


def parse_modversions(
    path: Path,
    *,
    find_tool_fn: Callable[[str], str] | None = None,
    uncompressed_ko_fn: Callable[[Path], AbstractContextManager[Path]] | None = None,
    read_extended_fn: Callable[[Path], dict[str, str] | None] | None = None,
    has_modversions_fn: Callable[[Path], bool] | None = None,
    read_section_fn: Callable[[Path, str], bytes | None] | None = None,
    parse_versions_fn: Callable[[bytes], dict[str, str]] | None = None,
    subprocess_run_fn: Callable[..., subprocess.CompletedProcess] | None = None,
) -> dict[str, str] | None:
    """Return imported symbol CRCs, or None if CONFIG_MODVERSIONS is off."""
    out: dict[str, str] = {}
    tool_finder = find_tool if find_tool_fn is None else find_tool_fn
    open_ko = uncompressed_ko if uncompressed_ko_fn is None else uncompressed_ko_fn
    read_ext = read_extended_modversions if read_extended_fn is None else read_extended_fn
    has_mv = has_modversions_section if has_modversions_fn is None else has_modversions_fn
    read_sec = read_section_bytes if read_section_fn is None else read_section_fn
    parse_sec = parse_versions_section if parse_versions_fn is None else parse_versions_fn
    sp_run = subprocess.run if subprocess_run_fn is None else subprocess_run_fn
    modprobe_bin = tool_finder("modprobe")
    with open_ko(path) as ko:
        # Basic records omit long names even when kmod reports a successful dump.
        extended = read_ext(ko)
        if extended is not None:
            return extended
        proc = sp_run(
            [modprobe_bin, "--dump-modversions", str(ko)],
            capture_output=True,
            text=True,
            check=False,
            timeout=TOOL_TIMEOUT,
        )
        if proc.returncode != 0:
            if not has_mv(ko):
                return None
            section = read_sec(ko, "__versions")
            parsed = parse_sec(section) if section else {}
            if parsed:
                return parsed
            if proc.stderr:
                print(proc.stderr, file=sys.stderr, end="")
            raise subprocess.CalledProcessError(
                proc.returncode, proc.args, output=proc.stdout, stderr=proc.stderr
            )
        for line in proc.stdout.splitlines():
            parts = line.split()
            if len(parts) == 2:
                out[parts[1]] = parts[0]
    return out


def _section_offsets(path: Path):
    listing = subprocess.check_output(["readelf", "-SW", str(path)], text=True, timeout=TOOL_TIMEOUT)
    for line in listing.splitlines():
        match = _SECTION_ROW.match(line)
        if match:
            yield match[1], int(match[2], 16), int(match[3], 16)


def read_section_bytes(path: Path, section: str) -> bytes | None:
    for name, offset, size in _section_offsets(path):
        if name == section:
            with path.open("rb") as stream:
                stream.seek(offset)
                return stream.read(size)
    return None


def read_extended_modversions(path: Path) -> dict[str, str] | None:
    """Return all extended import CRCs, or None if the ELF has no extended table."""
    ranges = {name: (offset, size) for name, offset, size in _section_offsets(path)
              if name in (_CRC_SECTION, _NAME_SECTION)}
    if not ranges:
        return None

    invalid = f"{path}: invalid extended module versions"
    if len(ranges) != 2:
        raise ValueError(f"{invalid}: missing name or CRC section")
    with path.open("rb") as stream:
        encoding = stream.read(6)[5:6]
        if encoding not in (b"\x01", b"\x02"):
            raise ValueError(f"{invalid}: unknown ELF byte order")
        sections = {}
        for name, (offset, size) in ranges.items():
            stream.seek(offset)
            sections[name] = stream.read(size)
            if len(sections[name]) != size:
                raise ValueError(f"{invalid}: truncated {name}")

    crcs, names = sections[_CRC_SECTION], sections[_NAME_SECTION]
    if names and not names.endswith(b"\0"):
        raise ValueError(f"{invalid}: unterminated symbol name")
    # modpost's last explicit NUL can be followed by the C string terminator.
    packed = names.rstrip(b"\0").decode("utf-8", errors="surrogateescape")
    symbols = packed.split("\0") if packed else []
    if len(crcs) != 4 * len(symbols) or "" in symbols or len(set(symbols)) != len(symbols):
        raise ValueError(f"{invalid}: mismatched or duplicate symbol entries")
    crc_format = "<I" if encoding == b"\x01" else ">I"
    return {symbol: f"0x{crc:08x}"
            for symbol, (crc,) in zip(symbols, struct.iter_unpack(crc_format, crcs))}
