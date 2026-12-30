#!/usr/bin/env python3
"""Extract exact580 immutable engine descriptor/type/name facts from original ELF."""
import argparse
import hashlib
import json
from pathlib import Path
import struct
import sys

R = Path(__file__).resolve().parents[1]
if str(R / 'tools') not in sys.path:
    sys.path.insert(0, str(R / 'tools'))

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


def load_relas(raw: bytes, sections, idx: int):
    _, h = sections[idx]
    entsize = h[9] or 24
    out = []
    for i in range(h[5] // entsize):
        r_offset, r_info, r_addend = struct.unpack_from('<QQq', raw, h[4] + i * entsize)
        out.append((r_offset, r_info >> 32, r_info & 0xFFFFFFFF, r_addend))
    return out


def main(argv=None) -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--check', action='store_true', help='fail if generated table/report differ')
    args = parser.parse_args(argv)

    rm_obj = find_rm_object()
    raw = rm_obj.read_bytes()
    sha = hashlib.sha256(raw).hexdigest()
    if sha != EXPECTED_SHA256:
        raise SystemExit(f'{rm_obj}: sha256 mismatch ({sha} != {EXPECTED_SHA256})')

    sections, by_name = parse_elf64(raw)
    syms = load_symbols(raw, sections, by_name['.symtab'])
    defined = {s[0]: s for s in syms}
    ro_idx = by_name['.rodata']
    ro_h = sections[ro_idx][1]
    data = raw[ro_h[4]:ro_h[4] + ro_h[5]]
    textrel = load_relas(raw, sections, by_name['.rela.text'])
    rs = {r[0]: r for r in load_relas(raw, sections, by_name['.rela.rodata'])}

    def offset(name: str) -> int:
        s = defined[name]
        matches = [r for r in textrel if s[2] <= r[0] < s[2] + s[3] and syms[r[1]][1] == ro_idx]
        if len(matches) != 1:
            raise SystemExit(f'expected 1 .rodata relocation in {name}, found {len(matches)}')
        return matches[0][3]

    meta_off = offset('_nv027854rm')
    dev_off = offset('_nv031279rm')
    fn_rm = defined['_nv031280rm']
    rmrefs = [r for r in textrel if fn_rm[2] <= r[0] < fn_rm[2] + fn_rm[3] and syms[r[1]][1] == ro_idx]
    if not rmrefs:
        raise SystemExit('no .rodata relocations found in _nv031280rm')
    rm_off = min(r[3] for r in rmrefs)

    device = list(struct.unpack_from('<23I', data, dev_off))
    metadata = []
    for i in range(15):
        off = meta_off + i * 24
        desc, rc, mc, reserved = struct.unpack_from('<4I', data, off)
        if reserved != 0:
            raise SystemExit(f'unexpected non-zero reserved word {reserved} in metadata[{i}]')
        start = rs[off + 16][3]
        name = data[start:data.index(b'\0', start)]
        if len(name) >= 16:
            raise SystemExit(f'engine metadata name too long: {name!r}')
        metadata.append((desc, rc, mc, name.decode()))

    rms = []
    for i in range(57):
        rm, cls, instance, _reserved = struct.unpack_from('<4I', data, rm_off + i * 16)
        rms.append(((cls << 8 | instance) & 0xFFFFFFFF, rm))
    if rms[0][0] != 0xD334DF00:
        raise SystemExit(f'unexpected first RM engine descriptor: 0x{rms[0][0]:x}')
    for table, rows in (('metadata', metadata), ('RM types', rms)):
        descriptors = set()
        for descriptor, *_ in rows:
            if descriptor in descriptors:
                raise SystemExit(f'duplicate descriptor 0x{descriptor:x} in {table}')
            descriptors.add(descriptor)

    lines = [
        '// Exact original ELF facts; tools/generate_engine_discovery_tables.py.',
        'use super::Metadata;',
        '#[rustfmt::skip]',
        'pub const DEVICE_CLASS_MAP: [u32;23] = [' + ','.join(hex(x) for x in device) + '];',
        '#[rustfmt::skip]',
        'pub const METADATA: [Metadata;15] = [',
    ]
    for desc, rc, mc, name in metadata:
        lines.append('Metadata { descriptor:0x%x, rc_mask:0x%x, mc_index:0x%x, name:*b"%s" },' % (desc, rc, mc, name + '\\0' * (16 - len(name))))
    lines += [
        '];',
        '#[rustfmt::skip]',
        'pub const RM_TYPES: &[(u32,u32)] = &[' + ','.join('(0x%x,0x%x)' % x for x in rms) + '];',
    ]
    code = '\n'.join(lines) + '\n'
    report = {
        'artifact_sha256': sha,
        'source_relocation_functions': ['_nv027854rm', '_nv031279rm', '_nv031280rm'],
        'rodata_offsets': {'engine_metadata': hex(meta_off), 'device_classes': hex(dev_off), 'RM_engine_types': hex(rm_off)},
        'metadata': [list(m) for m in metadata],
        'device_classes': device,
        'RM_engine_types': [list(r) for r in rms],
    }
    target = R / 'src/nvidia/src/mmu/engine_discovery_data.rs'
    meta_path = R / 'reports/engine-discovery-data.json'
    if args.check:
        if not target.is_file() or target.read_text(encoding='utf-8') != code:
            raise SystemExit('engine_discovery_data.rs differs')
        if not meta_path.is_file() or json.loads(meta_path.read_text(encoding='utf-8')) != report:
            raise SystemExit('reports/engine-discovery-data.json differs')
    else:
        target.parent.mkdir(parents=True, exist_ok=True)
        meta_path.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(code, encoding='utf-8')
        meta_path.write_text(json.dumps(report, indent=2) + '\n', encoding='utf-8')
    print('Extracted15 engine metadata,23 device classes,57 RM types')


if __name__ == '__main__':
    main()
