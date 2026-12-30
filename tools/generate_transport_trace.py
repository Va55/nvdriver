#!/usr/bin/env python3
"""Pack immutable original trace buffers for a recorded-only backend test."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import struct

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_ANALYSIS_ROOT = Path.home() / 'nvidia-driver/analysis-580.178.04'
CAPTURE_REL = 'reports/cuda-compute-exact-allocation-ioctl-payloads.jsonl'


def find_input(explicit: Path | None = None) -> Path:
    if explicit is not None:
        if not explicit.is_file():
            raise SystemExit(f'input capture not found: {explicit}')
        return explicit
    analysis = Path(os.environ.get('NV_RS_ANALYSIS_ROOT', str(DEFAULT_ANALYSIS_ROOT)))
    candidate = analysis / CAPTURE_REL
    if candidate.is_file():
        return candidate
    raise SystemExit(f'input capture not found at {candidate}; pass --input or set NV_RS_ANALYSIS_ROOT')


def main(argv=None) -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--input', type=Path, default=None)
    args = parser.parse_args(argv)

    source = find_input(args.input)
    rows = [json.loads(x) for x in source.read_text(encoding='utf-8').splitlines() if x.strip()]
    if not rows:
        raise SystemExit(f'input capture contains no records: {source}')
    out = bytearray()
    known = 0
    for idx, row in enumerate(rows):
        req = int(row['request'], 16)
        a = bytes.fromhex(row['before'])
        b = bytes.fromhex(row['after'])
        p = bytes.fromhex(row['params_before'])
        q = bytes.fromhex(row['params_after'])
        if len(a) != len(b) or len(p) != len(q):
            raise SystemExit(
                f'record {idx}: mismatched before/after lengths ({len(a)} vs {len(b)}, {len(p)} vs {len(q)})'
            )
        out += struct.pack('<III', req, len(a), len(p)) + a + b + p + q
        known += req in (0xC020462A, 0xC030462B, 0xC0104629)

    fixture = ROOT / 'src/nvidia/tests/fixtures/transport-trace.bin'
    fixture.parent.mkdir(parents=True, exist_ok=True)
    fixture.write_bytes(out)
    report = ROOT / 'reports/transport-trace-provenance.json'
    report.parent.mkdir(parents=True, exist_ok=True)
    report.write_text(
        json.dumps(
            {
                'source': str(source),
                'source_sha256': hashlib.sha256(source.read_bytes()).hexdigest(),
                'fixture_sha256': hashlib.sha256(out).hexdigest(),
                'total_records': len(rows),
                'implemented_transport_records': known,
                'other_request_records': len(rows) - known,
                'scope': 'Test-only recorded backend injects historical outputs; this is not new driver execution or live conformance.',
            },
            indent=2,
        )
        + '\n',
        encoding='utf-8',
    )
    print(len(rows), 'records', known, 'implemented transports', len(out), 'bytes')


if __name__ == '__main__':
    main()
