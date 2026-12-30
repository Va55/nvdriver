"""Qualify an archived NVD-445 580.178.04 GV100 VF readback against its trusted SHA-256.

This checks archive and observer-session provenance. The snapshot is a later
read of the pinned surface. The observer does not bind its bytes to a raw
FBQ reply, and this tool does not confer readiness on a running PMU.
"""

import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tarfile
import tempfile

from ensure_host_rlibs import resolve_rustc

ROOT = Path(__file__).resolve().parents[1]
SNAPSHOT = "rm/super_surface_post_init.bin"
RPC = re.compile(
    r"RPC seq=(\d+) unit=0x([0-9a-f]+) func=0x([0-9a-f]+) flags=0x([0-9a-f]+)"
    r" sz=0x([0-9a-f]+) cls=0x([0-9a-f]+) cmd=0x([0-9a-f]+)"
    r" rm=0x([0-9a-f]+) flcn=0x([0-9a-f]+) pre=([0-9a-f]{16})"
)


def first_session_readback(full, first):
    lines = first.splitlines()
    if full.splitlines()[:len(lines)] != lines:
        raise ValueError("first-session trace is not a prefix of the observer log")
    pins = [i for i, line in enumerate(lines) if line.startswith("SS_PINNED ")]
    if len(pins) != 1:
        raise ValueError("first-session trace must contain exactly one surface pin")

    sequences = set()
    events = []
    status_line = None
    for index, line in enumerate(lines):
        if not line.startswith("RPC "):
            continue
        match = RPC.fullmatch(line)
        if not match or index <= pins[0]:
            raise ValueError("RPC record is malformed or outside the pinned session")
        sequence = int(match[1])
        if sequence in sequences:
            raise ValueError("duplicate observer RPC sequence")
        sequences.add(sequence)
        unit, function, flags, size, cls, cmd, rm, falcon = (
            int(field, 16) for field in match.groups()[1:-1]
        )
        expected = None
        if (unit, function) == (0x13, 0x02):
            if cls not in (0, 1):
                raise ValueError("unexpected VFE_LOAD selector")
            expected = (cls, 0, f"{cls:02x}" + "00" * 7)
            event = "load" if cls else "unload"
        elif (unit, function, cls, cmd) == (0x0d, 0, 5, 1):
            expected = (5, 1, "0501" + "00" * 6)
            event = "status"
            status_line = index
        if expected is not None:
            if (flags, size, rm, falcon) != (0, 0x14, 0, 0) or (cls, cmd, match[10]) != expected:
                raise ValueError(f"invalid or unsuccessful {event} RPC at sequence {sequence}")
            events.append((event, sequence))

    if sequences != set(range(1, len(sequences) + 1)):
        raise ValueError("first-session RPC sequence has a gap")
    # Independent RPCs can complete out of order. These three must agree in
    # both submission sequence and observed completion order.
    names = [event for event, _ in events]
    ordered = [event for event, _ in sorted(events, key=lambda entry: entry[1])]
    if names != ["load", "status", "unload"] or ordered != names:
        raise ValueError("expected one VFE load, VF status, and VFE unload in that order")
    # SS_SYNC has its own sequence counter. Report only a directly adjacent
    # matching CPU-side synchronization, never infer one from an RPC success.
    synced = status_line + 1 < len(lines) and re.fullmatch(
        r"SS_SYNC seq=\d+ off=0xb8c50 sz=0x50110 dir=1", lines[status_line + 1]
    ) is not None
    return dict(events), synced


def read_capture(raw, expected_sha256):
    if hashlib.sha256(raw).hexdigest() != expected_sha256.lower():
        raise ValueError("archive SHA-256 does not match the supplied digest")
    with tarfile.open(fileobj=io.BytesIO(raw), mode="r:gz") as archive:
        def read(name):
            members = [m for m in archive.getmembers() if m.name.removeprefix("./") == name]
            if len(members) != 1 or not members[0].isfile():
                raise ValueError(f"expected one regular archive member {name}")
            return archive.extractfile(members[0]).read()

        if b"580.178.04" not in read("nvidia_version.txt"):
            raise ValueError("expected stock driver 580.178.04")
        events, synced = first_session_readback(
            read("pmu_obs.log").decode(), read("pmu_obs_gen1.log").decode()
        )
        surface = read(SNAPSHOT)
        probe = read("rm_probe.log").decode()
        record = f"PROC_SAVED src=/proc/nv_pmu_obs_ss dst=/tmp/cap/{SNAPSHOT} bytes={len(surface)}"
        after_open = (
            r"^OPENED /dev/nvidia\d+ \(rm_init_adapter complete\)$"
            rf"[\s\S]*^{re.escape(record)}$"
        )
        if not re.search(after_open, probe, re.MULTILINE):
            raise ValueError("post-init snapshot is not recorded after adapter open")
    return surface, {"rpc_sequences": events, "adjacent_cpu_sync_observed": synced}


def _run_bounded(cmd, *, cwd, timeout, capture_stdout=False):
    proc = subprocess.Popen(
        cmd,
        cwd=cwd,
        stdout=subprocess.PIPE if capture_stdout else None,
        text=capture_stdout,
        start_new_session=True,
    )
    try:
        stdout, _ = proc.communicate(timeout=timeout)
    except BaseException:
        try:
            try:
                os.killpg(proc.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                proc.communicate(timeout=5)
            except (subprocess.TimeoutExpired, ValueError):
                pass
        finally:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            if proc.stdout is not None:
                proc.stdout.close()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
        raise
    if proc.returncode != 0:
        raise subprocess.CalledProcessError(proc.returncode, cmd, output=stdout)
    return stdout


def decode_surface(surface):
    caller_dir = Path.cwd()
    os.chdir(ROOT)
    try:
        rustc = str(resolve_rustc(None))
    finally:
        os.chdir(caller_dir)
    libs = Path(_run_bounded(
        [sys.executable, "tools/ensure_host_rlibs.py", "--rustc", rustc],
        cwd=ROOT, timeout=300, capture_stdout=True,
    ).strip())
    with tempfile.TemporaryDirectory() as tmp:
        reader = Path(tmp) / "vf_capture"
        _run_bounded([
            rustc, "--edition=2024", "-Dwarnings",
            "-L", f"dependency={libs}", "--extern", f"nv_rs_core={libs}/libnv_rs_core.rlib",
            "tools/check_gv100_vf_capture.rs", "-o", reader,
        ], cwd=ROOT, timeout=120)
        return json.loads(subprocess.check_output([reader], input=surface, timeout=60))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path, help="saved NVD-445 capture tar.gz")
    parser.add_argument("--sha256", required=True, help="trusted archived transfer digest")
    args = parser.parse_args()
    try:
        surface, provenance = read_capture(args.archive.read_bytes(), args.sha256)
        provenance["archive_sha256"] = args.sha256.lower()
        provenance["snapshot_sha256"] = hashlib.sha256(surface).hexdigest()
        provenance["readback"] = decode_surface(surface)
    except (
        OSError, ValueError, tarfile.TarError,
        subprocess.CalledProcessError, subprocess.TimeoutExpired,
    ) as error:
        parser.exit(1, f"{error}\n")
    print(json.dumps(provenance, sort_keys=True))


if __name__ == "__main__":
    main()
