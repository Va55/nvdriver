#!/usr/bin/env python3
"""Recover the exact original status-table row used by error-init group10."""
import argparse
import hashlib
import json
from pathlib import Path
import struct
import sys

ROOT = Path(__file__).resolve().parent.parent
if str(ROOT / 'tools') not in sys.path:
    sys.path.insert(0, str(ROOT / 'tools'))

from _elf64_reader import (
    EXPECTED_RM_OBJECT_SHA256 as EXPECTED_SHA256,
    find_rm_object,
    parse_elf64_sections as parse_elf64,
)


def load_symbols(raw: bytes, sections, sym_idx: int):
    _, h = sections[sym_idx]
    entsize = h[9] or 24
    str_h = sections[h[6]][1]
    strtab = raw[str_h[4]:str_h[4] + str_h[5]]
    ext = None
    for _, sh in sections:
        if sh[1] == 18 and sh[6] == sym_idx:
            ext = struct.unpack_from(f'<{sh[5] // 4}I', raw, sh[4])
            break
    syms = []
    for i in range(h[5] // entsize):
        st_name, st_info, _st_other, st_shndx, st_value, st_size = struct.unpack_from('<IBBHQQ', raw, h[4] + i * entsize)
        if st_shndx == 0xFFFF and ext is not None and i < len(ext):
            st_shndx = ext[i]
        nul = strtab.find(b'\x00', st_name)
        name = strtab[st_name:nul if nul != -1 else len(strtab)].decode('utf-8', errors='replace')
        syms.append((name, st_shndx, st_value, st_size, st_info & 0xF))
    return syms


def main(argv=None) -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--check', action='store_true', help='fail if report differs')
    args = parser.parse_args(argv)

    source = find_rm_object()
    raw_elf = source.read_bytes()
    sha = hashlib.sha256(raw_elf).hexdigest()
    if sha != EXPECTED_SHA256:
        raise SystemExit(f'{source}: sha256 mismatch ({sha} != {EXPECTED_SHA256})')

    sections, by_name = parse_elf64(raw_elf)
    syms = load_symbols(raw_elf, sections, by_name['.symtab'])
    function = next((s for s in syms if s[0] == '_nv031134rm'), None)
    if function is None:
        raise SystemExit('symbol _nv031134rm not found')

    rel_h = sections[by_name['.rela.text']][1]
    rel_entsize = rel_h[9] or 24
    target_rel = None
    want_off = function[2] + 0x5A
    for i in range(rel_h[5] // rel_entsize):
        r_offset, r_info, r_addend = struct.unpack_from('<QQq', raw_elf, rel_h[4] + i * rel_entsize)
        if r_offset == want_off:
            target_rel = (r_info >> 32, r_addend)
            break
    if target_rel is None:
        raise SystemExit(f'missing relocation at _nv031134rm+0x5a (0x{want_off:x})')

    r_sym, r_addend = target_rel
    target = syms[r_sym]
    sec_name, sec_h = sections[target[1]]
    if sec_name != '.data':
        raise SystemExit(f'unexpected target section {sec_name!r} != .data')
    sec_data = raw_elf[sec_h[4]:sec_h[4] + sec_h[5]]
    offset = target[2] + r_addend
    if offset < 0 or offset + 32 * 24 > len(sec_data):
        raise SystemExit(f'error policy table at {offset:#x} does not fit in .data ({len(sec_data):#x} bytes)')
    rows = [struct.unpack_from('<6I', sec_data, offset + i * 24) for i in range(32)]
    matches = [(i, row) for i, row in enumerate(rows) if row[0] == 10]
    if matches != [(10, (10, 0, 8, 3, 0, 0))]:
        raise SystemExit(f'unexpected group10 error policy row: {matches}')

    report = {
        'source_sha256': sha,
        'source_function': '_nv031134rm',
        'original_text_relocation_offset': hex(want_off),
        'relative_function_relocation_offset': '0x5a',
        'section': '.data',
        'table_offset': hex(offset),
        'record_bytes': 24,
        'rows': [list(row) for row in rows],
        'selected_group': 10,
        'selected_row': list(matches[0][1]),
        'gpu_word_offset': '0x6d90',
        'rust_update': '(old & !0x300) | 0x100',
        'limits': 'Only the exact group10 / sentinelb33b1500 / value1 call is implemented; other groups still require their actual state owners.',
    }
    out = ROOT / 'reports/gpu-gv100-error-policy-table.json'
    payload = json.dumps(report, indent=2) + '\n'
    if args.check:
        if not out.is_file() or out.read_text(encoding='utf-8') != payload:
            raise SystemExit('Stale ' + str(out))
    else:
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(payload, encoding='utf-8')
    print('Original relocation-backed group10 row verified:', matches[0])


if __name__ == '__main__':
    main()
