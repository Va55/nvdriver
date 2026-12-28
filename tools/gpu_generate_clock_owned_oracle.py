#!/usr/bin/env python3
"""Original inferred-C native constructor helpers oracle with replacement callbacks, no GPU IO."""
import argparse
import hashlib
import json
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(
        description="Generate or verify clock native constructor helpers C-oracle vectors."
    )
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args(argv)

    source = ROOT / "tools/gpu_clock_owned_oracle.c"
    if not source.is_file():
        raise SystemExit(f"Missing oracle C source: {source}")

    with tempfile.TemporaryDirectory(prefix="nv-rs-clock-owned-oracle-") as tmp:
        binary = Path(tmp) / "clock-owned-oracle"
        subprocess.run(
            ["cc", "-std=gnu11", "-O0", "-fno-strict-aliasing", str(source), "-o", str(binary)],
            check=True,
            timeout=120,
        )
        tokens = subprocess.check_output([str(binary)], text=True, timeout=60).strip().split()
    if len(tokens) != 2:
        raise SystemExit(f"Unexpected oracle output format: {tokens!r}")
    count_str, digest = tokens

    code = (
        "// Generated from literal original inferred C native constructor helpers.\n"
        f"const ORIGINAL_CASES: usize = {count_str};\n"
        f"const ORIGINAL_HASH: u64 = 0x{digest};\n"
    )
    report = {
        "source_sha256": "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b",
        "oracle_c_sha256": hashlib.sha256(source.read_bytes()).hexdigest(),
        "cases": int(count_str),
        "fnv1a64": digest,
        "domain": "2unchanged globalClockManager snapshot modes x256boot/seed vectors;48actual nativehelper objects before/afterdeactivation",
        "limits": "Literal original inferred020711/020712 constructors and021081/021091deactivation C only. Read101000 is a recorder, not hardware; full020153 factory is not executed. No original machine code or hardware runs.",
    }
    outputs = [
        (ROOT / "src/nvidia/src/gpu/clock_owned_oracle.rs", code),
        (ROOT / "reports/gpu-clock-owned-oracle.json", json.dumps(report, indent=2) + "\n"),
    ]
    for out, text in outputs:
        if args.check:
            if not out.is_file() or out.read_text() != text:
                raise SystemExit(f"Stale {out}")
        else:
            out.write_text(text)
    print(f"Original clock-native constructor helpers oracle:{count_str} cases;{digest}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
