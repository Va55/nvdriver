#!/usr/bin/env python3
"""Run native LibOS construction against CPU backing, including every fallible boundary."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests/offline"))
from _process_group import run_process_group  # noqa: E402

CARGO_TIMEOUT = 300
COMPILE_TIMEOUT = 120
FIXTURE_TIMEOUT = 60


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[1]
    source = root / 'src/nvidia/kernel/ga10x_gsp.rs'
    fixture = root / 'tests/file-cleanup/libos_oom_fixture.rs'
    text = source.read_text()
    method = re.search(r'^    fn libos_init\([^{}]*\{.*?^    \}', text, re.M | re.S)
    # the per-LibOS-version log tables (each ends at the first line ending in `;`) and their selector
    logs = [re.search(rf'^const {name}:.*?;$', text, re.M | re.S) for name in ('LOGS_GMC_LIBOS2', 'LOGS_GMC_LIBOS3')]
    # the 580 path's ring-name tables and the mirror size that libos_init uses
    ring_names = re.findall(r'^const (?:LOGS_TU|LOGS_580|LOG_MIRROR_RINGS|LOG_MIRROR_BYTES):[^\n]+;', text, re.M)
    # the methods libos_init calls besides the fixture's stand-ins
    helpers = [re.search(rf'^    fn {name}\(.*?^    \}}', text, re.M | re.S)
               for name in ('logs_gmc', 'stat_queue_offset_gmc')]
    zfb_heap = re.search(r'^const ZERO_FB_GSP_HEAP_BYTES:[^\n]+;', text, re.M)
    uses_heap = method is not None and 'ZERO_FB_GSP_HEAP_BYTES' in method[0]
    if method is None or None in logs or None in helpers or len(ring_names) != 4 or (uses_heap and zfb_heap is None):
        raise RuntimeError('Actual native LibOS method/log tables/helpers/heap constant missing')
    # the OOM report region and its setup helper; absence is allowed only to execute the original
    # missing-buffer regression
    extra = [re.search(rf'^    fn {name}\([^{{}}]*\{{.*?^    \}}', text, re.M | re.S)
             for name in ('append_oom_report', 'setup_oom_report')]
    code = ((zfb_heap[0] if uses_heap else '') + '\n' + '\n'.join([m[0] for m in logs] + ring_names)
            + '\nimpl Ga10xGsp {\n' + '\n'.join(m[0] for m in helpers) + '\n' + method[0] + '\n'
            + '\n'.join(m[0] for m in extra if m) + '\n}\n')
    build = run_process_group(
        ['cargo', 'build', '--offline', '-p', 'nv-rs-core', '--message-format=json'],
        cwd=root,
        text=True,
        capture_output=True,
        check=False,
        timeout=CARGO_TIMEOUT,
    )
    print(build.stderr, end='')
    build.check_returncode()
    rows = [json.loads(line) for line in build.stdout.splitlines() if line.startswith('{')]
    rlibs = [Path(f) for row in rows if row.get('reason') == 'compiler-artifact'
             and row.get('target', {}).get('name') == 'nv_rs_core'
             for f in row.get('filenames', []) if f.endswith('.rlib')]
    if len(rlibs) != 1:
        raise RuntimeError(f'Expected one exact core artifact, got {rlibs}')
    rlib = rlibs[0].resolve(strict=True)
    dependencies = sorted(rlib.parent.rglob('*.rlib'))
    search = sorted({str(p.parent) for p in dependencies})
    with tempfile.TemporaryDirectory(prefix='libos-oom-') as tmp:
        tmp = Path(tmp)
        (tmp / 'libos_oom_production.inc').write_text(code)
        (tmp / fixture.name).write_bytes(fixture.read_bytes())
        run_process_group(
            [os.environ.get('RUSTC', 'rustc'), '--edition=2024', '-Dwarnings',
             *(['--cfg', 'zero_fb_heap'] if uses_heap else []),
             str(tmp / fixture.name), '--extern', 'nv_rs_core=' + str(rlib),
             *[x for directory in search for x in ('-L', 'dependency=' + directory)],
             '-o', str(tmp / 'fixture')],
            check=True,
            timeout=COMPILE_TIMEOUT,
        )
        run = subprocess.run(
            [str(tmp / 'fixture')],
            text=True,
            capture_output=True,
            check=False,
            timeout=FIXTURE_TIMEOUT,
        )
    inputs = [source, fixture, Path(__file__).resolve(), rlib]
    result = {'passed': run.returncode == 0, 'exit_code': run.returncode,
              'stdout': run.stdout, 'stderr': run.stderr,
              'inputs': [{'source_file': str(p), 'sha256': hashlib.sha256(p.read_bytes()).hexdigest()}
                         for p in inputs],
              'scope': 'Actual native LibOS builder with CPU DMA boundary faults. No device or native retirement execution.'}
    args.output.write_text(json.dumps(result, indent=2) + '\n')
    print(run.stdout, end='')
    print(run.stderr, end='')
    return run.returncode


if __name__ == '__main__':
    raise SystemExit(main())
