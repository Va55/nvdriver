#!/usr/bin/env python3
"""Read-only verification of exact original engine dispatcher HW-breakpoint sites."""
import argparse
import json
from pathlib import Path
import struct
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT / 'tools') not in sys.path:
    sys.path.insert(0, str(ROOT / 'tools'))

from _elf64_reader import (
    find_nvidia_ko as _find_nvidia_ko,
    load_elf64_pt_load_segments as _load_pt_load_segments,
    load_elf64_symbols as _load_elf64_symbols,
    parse_elf64_sections as _parse_elf64_sections,
)

DEFAULT_KCORE_DIR = Path('/root/.debug/[kernel.kcore]/a3aac8f0306fd819566d868c7c422dbdcf1e7d42/2026111719514581')
SITES = [
    ('InitUnlocked', '_nv026844rm', 0x3E, 0x58, True),
    ('InitLocked', '_nv026844rm', 0x80, 0x50, False),
    ('PreLoad', '_nv031217rm', 0x184, 0x60, False),
    ('Load', '_nv031217rm', 0x31F, 0x68, False),
]


EXPECTED_DRIVER_VERSION = '580.178.04'


def extract_modinfo_version(raw: bytes, sections, by_name: dict[str, int]) -> str | None:
    idx = by_name.get('.modinfo')
    if idx is None:
        return None
    _, h = sections[idx]
    blob = raw[h[4]:h[4] + h[5]]
    for entry in blob.split(b'\x00'):
        if entry.startswith(b'version='):
            return entry.split(b'=', 1)[1].decode('utf-8', errors='replace').strip()
    return None


def verify_module_matches_capture(
    raw: bytes,
    sections,
    by_name: dict[str, int],
    symbols: dict,
    lookup: dict[str, int],
    target_fns: tuple[str, ...],
    expected_version: str = EXPECTED_DRIVER_VERSION,
) -> None:
    mod_ver = extract_modinfo_version(raw, sections, by_name)
    if mod_ver != expected_version:
        raise SystemExit(
            f'nvidia.ko version mismatch: expected {expected_version!r} to match capture, got {mod_ver!r}'
        )
    base_fn = target_fns[0]
    if base_fn not in lookup:
        raise SystemExit(f'kallsyms snapshot missing {base_fn!r}')
    base_disk = symbols[base_fn][1]
    base_live = lookup[base_fn]
    for name in target_fns[1:]:
        if name not in lookup:
            raise SystemExit(f'kallsyms snapshot missing {name!r}')
        disk_delta = symbols[name][1] - base_disk
        live_delta = lookup[name] - base_live
        if disk_delta != live_delta:
            raise SystemExit(
                f'nvidia.ko symbol layout mismatch for {name}: module delta {hex(disk_delta)} != capture delta {hex(live_delta)}'
            )


def find_nvidia_ko(explicit: Path | None = None) -> Path:
    return _find_nvidia_ko(explicit, strict_explicit=False, strict_env=False)


def _load_symbols(raw: bytes, sections, sym_idx: int):
    return {
        name: (st_shndx, st_value, st_size, st_type)
        for name, st_shndx, st_value, st_size, st_type in _load_elf64_symbols(raw, sections, sym_idx)
    }


def main(argv=None) -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--nvidia-ko', type=Path, default=None)
    parser.add_argument('--kcore-dir', type=Path, default=DEFAULT_KCORE_DIR)
    args = parser.parse_args(argv)

    module_path = find_nvidia_ko(args.nvidia_ko)
    kcore_path = args.kcore_dir / 'kcore'
    if not kcore_path.is_file():
        raise SystemExit(f'cached kcore not found: {kcore_path}')
    kallsyms = ROOT / 'reports/original-live-init-pt-3/kallsyms.txt'
    lookup = {}
    for line in kallsyms.read_text(encoding='utf-8').splitlines():
        fields = line.split()
        if len(fields) >= 3:
            lookup[fields[2]] = int(fields[0], 16)

    raw_mod = module_path.read_bytes()
    sections, by_name = _parse_elf64_sections(raw_mod)
    symbols = _load_symbols(raw_mod, sections, by_name['.symtab'])
    text_idx = by_name['.text']
    text_h = sections[text_idx][1]
    text = raw_mod[text_h[4]:text_h[4] + text_h[5]]

    target_fns = ('_nv026844rm', '_nv031217rm', '_nv031215rm')
    disk = {}
    for name in target_fns:
        if name not in symbols or symbols[name][0] != text_idx:
            raise SystemExit(f'symbol {name!r} not found in .text of {module_path}')
        _, st_value, st_size, _ = symbols[name]
        disk[name] = text[st_value:st_value + st_size]
    verify_module_matches_capture(raw_mod, sections, by_name, symbols, lookup, target_fns)
    assembly = {
        name: subprocess.check_output(
            ['objdump', '-d', '--disassemble=' + name, str(module_path)],
            text=True,
            timeout=60,
        )
        for name in disk
    }

    with kcore_path.open('rb') as f:
        segments = _load_pt_load_segments(f)
        rows = []
        for stage, name, off, slot, optional in SITES:
            ip = lookup[name] + off
            ph = next((seg for seg in segments if seg[0] <= ip - 16 and ip + 16 <= seg[0] + seg[2]), None)
            if ph is None:
                raise SystemExit(f'no PT_LOAD segment covering {stage} ip {hex(ip)}')
            p_vaddr, p_offset, _p_filesz = ph
            f.seek(p_offset + ip - 16 - p_vaddr)
            live = f.read(32)
            instruction = live[16:21]
            target = ip + 5 + struct.unpack('<i', instruction[1:5])[0] if instruction[0] in (0xE8, 0xE9) else None
            rows.append({
                'stage': stage, 'symbol': name, 'symbol_offset': hex(off), 'runtime_ip': hex(ip),
                'original_rm_text_offset': hex(symbols[name][1] - 0x200D0 + off),
                'installed_module_text_offset': hex(symbols[name][1] + off),
                'installed_instruction5_hex': disk[name][off:off + 5].hex(),
                'cached_runtime_instruction5_hex': instruction.hex(),
                'cached_runtime_context32_hex': live.hex(),
                'branch_target': hex(target) if target else None,
                'target_is_actual_kernel_rax_thunk': target == lookup.get('__x86_indirect_thunk_rax'),
                'vtable_slot': hex(slot),
                'intr_registers': {
                    'AX': 'actual immediate method address (RAX)',
                    'DI': 'GPU owner pointer (RDI)',
                    'SI': 'actual EngState subobject pointer (RSI)',
                    'DX': 'load flags for PreLoad/Load; unspecified for Init sites',
                },
                'optional_callback_route': optional,
                'claim': 'A sample at this exact before-dispatch instruction proves attempted immediate method dispatch, not callback completion/status or final HAL body.',
            })

    report = {
        'read_only': True, 'source_module': str(module_path), 'cached_runtime_code': str(kcore_path),
        'kallsyms_snapshot': str(kallsyms), 'sites': rows,
        'ranges': [{'symbol': n, 'runtime_start': hex(lookup[n]), 'bytes': symbols[n][2]} for n in target_fns],
        'functions_assembly': assembly, 'needed_debug_slots': 4,
        'three_site_minimum': ['InitLocked', 'PreLoad', 'Load'],
        'three_site_omission': 'InitUnlocked is conditionally executed before InitLocked andmustnotbeclaimedcoveredbythree-sitecapture.',
        'interpretation': [
            'Capture actualAX/DI/SI/DX with exactinstruction-address identities, timestamp,TID,CPU andsampleloss counters.',
            'Resolve AX againstmatchingloadedmodule symbols; it maynameanEngState wrapper, notfinalselectedengineHALbody.',
            'GPU/engine identities areactualpointervaluesforassociation, notcopy/dereferencecapabilities.',
            'Successfulsamplingorder isdispatchattemptorder only. Returnstatus/bodycompletionisnotrecorded.',
            'Function-only PT ranges maymisscallee reachedthrough outsidefilter kernelretpolinethunk.',
        ],
        'tracing_changed': False,
    }
    out = ROOT / 'reports/gpu-engine-dispatch-sites.json'
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(report, indent=2) + '\n', encoding='utf-8')
    print(json.dumps(rows, indent=2))


if __name__ == '__main__':
    main()
