#!/usr/bin/env python3
"""Generate src/nvidia/src/controls/policy_data.rs from private-controls contracts."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_ANALYSIS_ROOT = Path.home() / 'nvidia-driver/analysis-580.178.04'
REPORT_REL = 'reports/deep-private-controls-contracts.json'


def find_input(explicit: Path | None = None) -> Path:
    if explicit is not None:
        if not explicit.is_file():
            raise SystemExit(f'input file not found: {explicit}')
        return explicit
    analysis = Path(os.environ.get('NV_RS_ANALYSIS_ROOT', str(DEFAULT_ANALYSIS_ROOT)))
    candidate = analysis / REPORT_REL
    if candidate.is_file():
        return candidate
    raise SystemExit(f'input file not found at {candidate}; pass --input or set NV_RS_ANALYSIS_ROOT')


def find_rustfmt() -> str:
    if os.environ.get('RUSTFMT'):
        return os.environ['RUSTFMT']
    which = shutil.which('rustfmt')
    if which:
        return which
    candidates = []
    if os.environ.get('CARGO_HOME'):
        candidates.append(Path(os.environ['CARGO_HOME']) / 'bin/rustfmt')
    candidates.append(Path.home() / '.cargo/bin/rustfmt')
    for candidate in candidates:
        if candidate.is_file():
            return str(candidate)
    raise SystemExit('rustfmt not found; set RUSTFMT or add rustfmt to PATH')


def main(argv=None) -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--input', type=Path, default=None)
    args = parser.parse_args(argv)

    p = find_input(args.input)
    j = json.loads(p.read_text(encoding='utf-8'))['control_20808159']
    out = [
        '// Original RM .data+0x40760:146 records. No runtime hardware coverage implied.',
        'pub const POLICIES: [(u16,[u8;6]);146] = [',
    ]
    for r in j['packed_policy_table']:
        out.append('(' + r['pci_device_id'] + ',[' + ','.join(str(v) for v in bytes.fromhex(r['packed_policy_bytes'])) + ']),')
    out += [
        '];',
        'pub const SELECTOR_BITS: [(usize,usize,u8);33] = [',
        '(0,5,0),',
    ] + [
        f"({r['selector']},{r['packed_byte']},{r['bit']}),"
        for r in j['selector_map_partially_automated']
    ] + ['];']

    target = ROOT / 'src/nvidia/src/controls/policy_data.rs'
    target.parent.mkdir(parents=True, exist_ok=True)
    formatted = subprocess.check_output(
        [find_rustfmt(), '--edition', '2024', '--emit', 'stdout', '--config-path', str(ROOT / 'rustfmt.toml')],
        input='\n'.join(out) + '\n', text=True, timeout=60,
    )
    target.write_text(formatted, encoding='utf-8')


if __name__ == '__main__':
    main()
