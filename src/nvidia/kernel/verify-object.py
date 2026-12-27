#!/usr/bin/env python3
"""Inspect actual generated Rust machine code; never load a module."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[3]
DEFAULT_OBJ = ROOT / "kernel-open/nvidia/nv-rust.o_binary"
DEFAULT_MODULE = ROOT / "kernel-open/nvidia_rs.ko"

# Kernel runtime helpers that Rust codegen or kernel mitigations may emit as
# external references in nv-rust.o_binary. Forbidden bulk memory routines
# (memcpy/memset/memmove) are intentionally excluded.
ALLOWED_KERNEL_EXTERNALS = frozenset(
    {
        "memcmp",
        "bcmp",
        "strlen",
        "strnlen",
        "__x86_return_thunk",
        "__fentry__",
        "_mcount",
        "__stack_chk_fail",
    }
)
ALLOWED_KERNEL_EXTERNAL_PREFIXES = (
    "__x86_indirect_thunk_",
    "__arm64_",
)
FORBIDDEN_MEMORY_ROUTINES = frozenset({"memcpy", "memset", "memmove"})

NANO_ADAPTERS = frozenset(
    {
        "nv_rs_nano_payload_alloc",
        "nv_rs_nano_payload_free",
        "nv_rs_nano_create",
        "nv_rs_nano_start",
        "nv_rs_nano_cancel",
        "nv_rs_nano_destroy",
    }
)
REGISTRY_LOCK_ADAPTERS = frozenset(
    {
        "nv_rs_gpu_registry_lock",
        "nv_rs_gpu_registry_unlock",
    }
)
REQUIRED_SYSMEM_EXPORTS = (
    "state_size",
    "state_align",
    "pin_size",
    "pin_align",
    "prepare",
    "allocate",
    "info",
    "pin",
    "unpin",
    "sync",
    "close",
)


def find_modinfo() -> str:
    found = shutil.which("modinfo")
    if found:
        return found
    for candidate in ("/usr/sbin/modinfo", "/sbin/modinfo"):
        if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
            return candidate
    return "modinfo"


TOOL_TIMEOUT = 300


def run_tool(*args: str) -> str:
    env = dict(os.environ, LC_ALL="C")
    return subprocess.check_output(args, text=True, env=env, timeout=TOOL_TIMEOUT)


def parse_nm_symbols(nm_output: str) -> set[str]:
    return {line.split()[-1] for line in nm_output.splitlines() if line.split()}


def parse_nm_global_text_exports(nm_output: str) -> set[str]:
    exports: set[str] = set()
    for line in nm_output.splitlines():
        parts = line.split()
        if len(parts) >= 3 and parts[-2] == "T":
            exports.add(parts[-1])
    return exports


def is_allowed_kernel_external(sym: str) -> bool:
    return sym in ALLOWED_KERNEL_EXTERNALS or sym.startswith(ALLOWED_KERNEL_EXTERNAL_PREFIXES)


_RELOC_ROW_RE = re.compile(r"^\s*[0-9a-fA-F]+\s+[0-9a-fA-F]+\s+(\S+)")
_GOT_RELOC_TYPE_RE = re.compile(r"^R_[A-Z0-9_]*GOT[A-Z0-9_]*$")
_FN_HEADER_RE = re.compile(r"^[0-9a-f]+ <(.+)>:$")
_X86_SUB_RSP_RE = re.compile(r"\bsub\s+\$0x([0-9a-f]+),%rsp")
_X86_PUSH_RE = re.compile(r"\bpush(?:q|l)?\s")
_SIMD_X87_RE = re.compile(r"%(?:[xyz]mm\d+|mm\d+|st(?:\(|\b))")
_UNWIND_SECTIONS_RE = re.compile(r"\.eh_frame|\.gcc_except_table")
_REDZONE_RE = re.compile(r"-0x[0-9a-f]+\(%rsp\)")
_ARM64_SUB_SP_RE = re.compile(
    r"\bsub\s+sp,\s*sp,\s*#(?:0x([0-9a-f]+)|(\d+))(?:\s*,\s*lsl\s*#(?:0x([0-9a-f]+)|(\d+)))?",
    re.IGNORECASE,
)
_ARM64_SP_PREINDEX_RE = re.compile(r"\[sp,\s*#-(?:0x([0-9a-f]+)|(\d+))\]!", re.IGNORECASE)


def has_got_relocation(reloc_text: str) -> bool:
    for line in reloc_text.splitlines():
        m = _RELOC_ROW_RE.match(line)
        if m and _GOT_RELOC_TYPE_RE.match(m.group(1)):
            return True
    return False


def _parse_arm64_imm(hex_part: str | None, dec_part: str | None) -> int:
    if hex_part is not None:
        return int(hex_part, 16)
    if dec_part is not None:
        return int(dec_part, 10)
    raise ValueError("expected hex or decimal AArch64 immediate")


def max_conservative_function_stack_bytes(assembly: str) -> int:
    frames: dict[str, int] = {}
    fn = ""
    for line in assembly.splitlines():
        if line.endswith(">:"):
            m_fn = _FN_HEADER_RE.match(line)
            if m_fn:
                fn = m_fn.group(1)
                frames.setdefault(fn, 0)
                continue
        if "%rsp" in line:
            m_sub = _X86_SUB_RSP_RE.search(line)
            if m_sub:
                frames[fn] = frames.get(fn, 0) + int(m_sub.group(1), 16)
        if "push" in line and _X86_PUSH_RE.search(line):
            frames[fn] = frames.get(fn, 0) + 8
        if "sp" in line or "SP" in line or "Sp" in line or "sP" in line:
            m_arm_sub = _ARM64_SUB_SP_RE.search(line)
            if m_arm_sub:
                imm = _parse_arm64_imm(m_arm_sub.group(1), m_arm_sub.group(2))
                if m_arm_sub.group(3) is not None or m_arm_sub.group(4) is not None:
                    imm <<= _parse_arm64_imm(m_arm_sub.group(3), m_arm_sub.group(4))
                frames[fn] = frames.get(fn, 0) + imm
            m_arm_pre = _ARM64_SP_PREINDEX_RE.search(line)
            if m_arm_pre:
                frames[fn] = frames.get(fn, 0) + _parse_arm64_imm(
                    m_arm_pre.group(1), m_arm_pre.group(2)
                )
    return max(frames.values(), default=0)


def evaluate_outputs(
    *,
    assembly: str,
    sections: str,
    obj_undefined_nm: str,
    obj_defined_nm: str,
    module_defined_nm: str,
    module_undefined_nm: str,
    module_relocs: str,
    modinfo_name: str,
    modinfo_alias: str,
    modinfo_vermagic: str,
    sha256_map: dict[str, str],
) -> dict[str, object]:
    undefined_symbols = parse_nm_symbols(obj_undefined_nm)
    obj_text_exports = parse_nm_global_text_exports(obj_defined_nm)
    module_definitions = parse_nm_symbols(module_defined_nm)
    module_undefined = parse_nm_symbols(module_undefined_nm)

    # Private C adapters (nv_rs_*) referenced by nv-rust.o_binary must be
    # resolved inside nvidia_rs.ko itself — never left unresolved or deferred to
    # another module.
    referenced_private_adapters = {s for s in undefined_symbols if s.startswith("nv_rs_")}
    unresolved_private_adapters = sorted(
        (referenced_private_adapters - module_definitions)
        | (referenced_private_adapters & module_undefined)
    )
    external_undefined = undefined_symbols - referenced_private_adapters
    unexpected_external_symbols = sorted(
        s for s in external_undefined if not is_allowed_kernel_external(s)
    )
    forbidden_memory_symbols = sorted(undefined_symbols & FORBIDDEN_MEMORY_ROUTINES)
    largest_stack = max_conservative_function_stack_bytes(assembly)

    checks = {
        "no_unresolved_rust_or_userspace_symbols": not unexpected_external_symbols
        and not unresolved_private_adapters,
        "no_forbidden_memcpy_memset_memmove": not forbidden_memory_symbols,
        "private_adapters_resolved_in_module": not unresolved_private_adapters,
        "nano_timer_adapters_present": NANO_ADAPTERS <= module_definitions,
        "prepared_gpu_registry_entries_present": all(
            f"nv_rs_gpu_registry_{name}" in obj_text_exports for name in ("publish", "retire")
        ),
        "pci_probe_identity_entry_present": "nv_rs_gpu_set_probe_identity" in obj_text_exports,
        "prepared_gpu_registry_lock_adapters_present": REGISTRY_LOCK_ADAPTERS <= module_definitions,
        "no_simd_or_x87_registers": not _SIMD_X87_RE.search(assembly),
        "no_kernel_unsupported_got_relocations": not has_got_relocation(module_relocs),
        "no_unwind_sections": not _UNWIND_SECTIONS_RE.search(sections),
        "no_stack_reservation_above_1024_bytes": largest_stack <= 1024,
        "no_rsp_redzone_references": not _REDZONE_RE.search(assembly),
        "rust_protocol_entry_present": "nv_rs_protocol_version" in obj_text_exports,
        "rust_event_selftest_present": "nv_rs_event_selftest" in obj_text_exports,
        "rust_capabilities_entry_present": "nv_rs_gpu_capabilities" in obj_text_exports,
        "rust_system_memory_entries_present": all(
            f"nv_rs_sysmem_{name}" in obj_text_exports for name in REQUIRED_SYSMEM_EXPORTS
        ),
        "distinct_module_name": modinfo_name.strip() == "nvidia_rs",
        "no_pci_aliases": not modinfo_alias.strip(),
    }

    return {
        "checks": checks,
        "rust_object_undefined_symbols": sorted(undefined_symbols),
        "private_adapters_resolved_in_module": sorted(
            referenced_private_adapters & module_definitions - module_undefined
        ),
        "unresolved_private_adapters": unresolved_private_adapters,
        "unexpected_external_symbols": unexpected_external_symbols,
        "largest_conservative_function_stack_bytes": largest_stack,
        "kernel_vermagic": modinfo_vermagic.strip(),
        "sha256": sha256_map,
        "limits": [
            "Machine-code checks cover this build only.",
            "This static check does not prove live execution; see the build-matched live-control-session.json.",
            "Opt-in PCI bridge is present; empty pci_target binds no GPUs. Physical PCI/DMA/GPU behavior remains unvalidated.",
        ],
    }


def _display_path(path: pathlib.Path, root: pathlib.Path) -> str:
    try:
        return str(path.resolve().relative_to(root.resolve()))
    except ValueError:
        return str(path)


def verify_artifacts(obj: pathlib.Path, module: pathlib.Path) -> dict[str, object]:
    for label, path in (("Rust object", obj), ("kernel module", module)):
        if not path.is_file():
            raise FileNotFoundError(f"{label} not found: {path}")

    modinfo = find_modinfo()
    return evaluate_outputs(
        assembly=run_tool("objdump", "-dr", str(obj)),
        sections=run_tool("readelf", "-SW", str(obj)),
        obj_undefined_nm=run_tool("nm", "-u", str(obj)),
        obj_defined_nm=run_tool("nm", "--defined-only", str(obj)),
        module_defined_nm=run_tool("nm", "--defined-only", str(module)),
        module_undefined_nm=run_tool("nm", "-u", str(module)),
        module_relocs=run_tool("readelf", "-rW", str(module)),
        modinfo_name=run_tool(modinfo, "-F", "name", str(module)),
        modinfo_alias=run_tool(modinfo, "-F", "alias", str(module)),
        modinfo_vermagic=run_tool(modinfo, "-F", "vermagic", str(module)),
        sha256_map={
            _display_path(p, ROOT): hashlib.sha256(p.read_bytes()).hexdigest()
            for p in (obj, module)
        },
    )


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    ap = argparse.ArgumentParser(
        description="Inspect generated Rust kernel object and nvidia_rs.ko without loading any module."
    )
    ap.add_argument(
        "--object",
        type=pathlib.Path,
        default=DEFAULT_OBJ,
        help="Path to nv-rust.o_binary (default: kernel-open/nvidia/nv-rust.o_binary)",
    )
    ap.add_argument(
        "--module",
        type=pathlib.Path,
        default=DEFAULT_MODULE,
        help="Path to nvidia_rs.ko (default: kernel-open/nvidia_rs.ko)",
    )
    return ap.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        report = verify_artifacts(args.object, args.module)
    except FileNotFoundError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    print(json.dumps(report, indent=2))
    checks = report["checks"]
    return 0 if isinstance(checks, dict) and all(checks.values()) else 1


if __name__ == "__main__":
    raise SystemExit(main())
