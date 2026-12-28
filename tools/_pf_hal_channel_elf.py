"""Pure-stdlib ELF64, report-check, and x86-64 disassembly helpers for PF/HAL/channel oracles."""

from __future__ import annotations

from bisect import bisect_right
import hashlib
import json
import os
from pathlib import Path
import re
import struct
import subprocess
import tempfile
import warnings

ROOT = Path(__file__).resolve().parents[1]
DIGEST = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"

SHN_UNDEF = 0
SHN_ABS = 0xFFF1
STT_FUNC = 2


def require(cond: bool, msg: str) -> None:
    if not cond:
        raise RuntimeError(msg)


def discover_rm_object(explicit: str | None = None) -> Path:
    if explicit:
        return Path(explicit).expanduser().resolve()
    env_obj = os.environ.get("NV_RS_RM_OBJECT")
    if env_obj:
        return Path(env_obj).expanduser().resolve()
    candidates: list[Path] = []
    env_kernel = os.environ.get("NV_RS_KERNEL_SRC")
    if env_kernel:
        candidates.append(Path(env_kernel).expanduser() / "nvidia/nv-kernel.o_binary")
    env_analysis = os.environ.get("NV_RS_ANALYSIS_ROOT")
    if env_analysis:
        candidates.append(
            Path(env_analysis).expanduser() / "extracted/kernel/nvidia/nv-kernel.o_binary"
        )
    candidates.extend(
        [
            Path.home()
            / "nvidia-driver/analysis-580.178.04/extracted/kernel/nvidia/nv-kernel.o_binary",
            Path("/usr/src/nvidia-580.178.04/nvidia/nv-kernel.o_binary"),
            Path("/usr/src/nvidia-srv-580.178.04/nvidia/nv-kernel.o_binary"),
        ]
    )
    for cand in candidates:
        if cand.is_file():
            return cand.resolve()
    return candidates[0].resolve()


def _canonical_json(obj) -> str:
    return json.dumps(obj, sort_keys=True, separators=(",", ":"))


def write_or_check_json(
    path: Path, report: dict, check: bool, label: str, *, indent: int = 2
) -> None:
    if check:
        if not path.is_file():
            raise SystemExit(f"Missing {label}: {path}")
        try:
            existing = json.loads(path.read_text())
        except json.JSONDecodeError as exc:
            raise SystemExit(f"Invalid JSON in {label}: {path}: {exc}") from exc
        if _canonical_json(existing) != _canonical_json(report):
            raise SystemExit(f"{label} differs: {path}")
    else:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(report, indent=indent) + "\n")


def write_or_check_text(path: Path, text: str, check: bool, label: str) -> None:
    if check:
        if not path.is_file() or path.read_text() != text:
            raise SystemExit(f"{label} differs: {path}")
    else:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)


def parse_elf64_rm_object(rm_object: Path, *, verify_digest: bool = True) -> dict:
    """Parse an ELF64 little-endian relocatable RM object using Python stdlib only."""
    if not rm_object.is_file():
        raise SystemExit(
            f"Missing 580.178.04 nv-kernel.o_binary: {rm_object} "
            "(set NV_RS_RM_OBJECT, NV_RS_KERNEL_SRC, NV_RS_ANALYSIS_ROOT, or --rm-object)"
        )
    raw = rm_object.read_bytes()
    digest = hashlib.sha256(raw).hexdigest()
    if verify_digest and digest != DIGEST:
        raise SystemExit(f"SHA-256 mismatch for {rm_object}: expected {DIGEST}, got {digest}")

    if len(raw) < 64 or raw[:4] != b"\x7fELF" or raw[4] != 2 or raw[5] != 1:
        raise SystemExit(f"RM object is not a little-endian ELF64 file: {rm_object}")
    e_shoff = struct.unpack_from("<Q", raw, 40)[0]
    e_shentsize, e_shnum, e_shstrndx = struct.unpack_from("<HHH", raw, 58)
    sh0 = struct.unpack_from("<IIQQQQIIQQ", raw, e_shoff)
    if e_shnum == 0:
        e_shnum = sh0[5]
    if e_shstrndx == 0xFFFF:
        e_shstrndx = sh0[6]
    headers = [
        struct.unpack_from("<IIQQQQIIQQ", raw, e_shoff + i * e_shentsize)
        for i in range(e_shnum)
    ]
    shstr_hdr = headers[e_shstrndx]
    shstr = raw[shstr_hdr[4] : shstr_hdr[4] + shstr_hdr[5]]

    def _cstr(buf: bytes, off: int) -> str:
        end = buf.index(0, off)
        return buf[off:end].decode("utf-8", errors="replace")

    sections: dict[str, tuple[int, tuple]] = {}
    for idx, hdr in enumerate(headers):
        sections[_cstr(shstr, hdr[0])] = (idx, hdr)

    sym_idx, sym_hdr = sections[".symtab"]
    str_hdr = headers[sym_hdr[6]]
    strtab = raw[str_hdr[4] : str_hdr[4] + str_hdr[5]]
    sym_entsize = sym_hdr[9] or 24
    sym_count = sym_hdr[5] // sym_entsize

    symbols: list[dict] = []
    defined: dict[str, dict] = {}
    for i in range(sym_count):
        off = sym_hdr[4] + i * sym_entsize
        st_name, st_info, _st_other, st_shndx, st_value, st_size = struct.unpack_from(
            "<IBBHQQ", raw, off
        )
        name = _cstr(strtab, st_name) if st_name else ""
        sym = {
            "name": name,
            "st_type": st_info & 0xF,
            "st_shndx": st_shndx,
            "st_value": st_value,
            "st_size": st_size,
        }
        symbols.append(sym)
        if name:
            defined[name] = sym

    def section_bytes(name: str) -> bytes:
        _, hdr = sections[name]
        return raw[hdr[4] : hdr[4] + hdr[5]]

    def section_index(name: str) -> int:
        return sections[name][0]

    def section_size(name: str) -> int:
        return sections[name][1][5]

    def iter_relocations(rela_name: str):
        _, hdr = sections[rela_name]
        entsize = hdr[9] or 24
        count = hdr[5] // entsize
        for i in range(count):
            r_offset, r_info, r_addend = struct.unpack_from(
                "<QQq", raw, hdr[4] + i * entsize
            )
            yield r_offset, (r_info >> 32), (r_info & 0xFFFFFFFF), r_addend

    return {
        "digest": digest,
        "sections": sections,
        "symbols": symbols,
        "defined": defined,
        "section_bytes": section_bytes,
        "section_index": section_index,
        "section_size": section_size,
        "iter_relocations": iter_relocations,
    }


def index_text_relocations(parsed: dict) -> tuple[dict[int, set[str]], dict[str, set[str]]]:
    """Build (rodata_offset -> referencing funcs, caller -> direct text callees) from .rela.text."""
    text_idx = parsed["section_index"](".text")
    ro_idx = parsed["section_index"](".rodata")
    symbols = parsed["symbols"]

    funcs: list[tuple[int, int, str]] = []
    for sym in symbols:
        if sym["st_shndx"] == text_idx and sym["st_type"] == STT_FUNC and sym["name"]:
            funcs.append((sym["st_value"], sym["st_value"] + sym["st_size"], sym["name"]))
    funcs.sort()
    starts = [f[0] for f in funcs]

    def owner_of(off: int) -> str | None:
        pos = bisect_right(starts, off) - 1
        if pos >= 0 and funcs[pos][0] <= off < funcs[pos][1]:
            return funcs[pos][2]
        return None

    rodata_refs: dict[int, set[str]] = {}
    call_edges: dict[str, set[str]] = {}
    for r_off, sym_idx, r_type, r_addend in parsed["iter_relocations"](".rela.text"):
        fn = owner_of(r_off)
        if fn is None:
            continue
        sym = symbols[sym_idx]
        shndx = sym["st_shndx"]
        if shndx == ro_idx:
            target = sym["st_value"] + r_addend + (4 if r_type in (2, 4) else 0)
            rodata_refs.setdefault(target, set()).add(fn)
        elif shndx == text_idx and sym["name"]:
            call_edges.setdefault(fn, set()).add(sym["name"])
    return rodata_refs, call_edges


def disasm_x86_64(chunk: bytes) -> list[tuple[str, str]]:
    """Disassemble x86-64 bytes to [(mnemonic, op_str)] via capstone or objdump fallback."""
    try:
        from capstone import CS_ARCH_X86, CS_MODE_64, Cs  # type: ignore

        cs = Cs(CS_ARCH_X86, CS_MODE_64)
        return [(insn.mnemonic, insn.op_str) for insn in cs.disasm(chunk, 0)]
    except ImportError:
        pass
    with tempfile.NamedTemporaryFile(suffix=".bin") as tf:
        tf.write(chunk)
        tf.flush()
        proc = subprocess.run(
            ["objdump", "-b", "binary", "-m", "i386:x86-64", "-D", "-M", "intel", tf.name],
            capture_output=True,
            text=True,
            check=True,
            timeout=60,
        )
    out: list[tuple[str, str]] = []
    for line in proc.stdout.splitlines():
        m = re.match(r"\s*[0-9a-f]+:\s+(?:[0-9a-f]{2}\s+)+([a-z0-9]+)\s*(.*)", line)
        if m:
            out.append((m.group(1), m.group(2).strip()))
    return out


def require_unicorn():
    warnings.filterwarnings("ignore", category=UserWarning, module="unicorn")
    try:
        import unicorn
        from unicorn import x86_const
    except ImportError as exc:
        raise SystemExit(
            f"Unicorn Python bindings are required to execute this binary oracle: {exc}"
        ) from exc
    return unicorn, x86_const
