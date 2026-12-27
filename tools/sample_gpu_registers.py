#!/usr/bin/env python3
"""Sample a few GPU registers repeatedly through a read-only sysfs mapping.

Original-driver observation: run it while the original driver executes a
workload on the same GPU to see which values each register takes. It only
reads, and only registers without read side effects: interrupt status and
enables, engine enable, FIFO configuration and runlist submit, the PRAMIN and
MMU invalidate words, and Falcon status for PMU, SEC2, FECS and GPCCS. The
order in which values were first seen is kept; timing is not recorded, so this
is a set of observed states and not a trace. Run with sudo.
"""
import argparse
import json
import math
import mmap
import os
from pathlib import Path
import re
import struct
import time

REGISTERS = ((0x000100, 2), (0x000140, 2), (0x000200, 1), (0x002004, 1), (0x100ce0, 1),
             (0x10a100, 1), (0x10a240, 1), (0x087100, 1), (0x087240, 1), (0x409100, 1),
             (0x409240, 1), (0x41a100, 1), (0x41a240, 1), (0x002254, 1), (0x002270, 2),
             (0x002630, 1), (0x001700, 1), (0x100c80, 1), (0x100cb8, 2), (0x409800, 2),
             (0x409840, 1), (0x409b00, 1), (0x10a040, 1), (0x087040, 1))
def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pci", required=True)
    parser.add_argument("--seconds", type=float, default=10)
    parser.add_argument("--distinct", type=int, default=12, help="values kept per register")
    parser.add_argument("--out", type=Path)
    arguments = parser.parse_args(argv)
    if not re.fullmatch(r"[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]", arguments.pci):
        parser.error("a lowercase domain:bus:device.function is required")
    if not math.isfinite(arguments.seconds) or arguments.seconds <= 0:
        parser.error("--seconds must be a finite positive number")
    if arguments.distinct < 1:
        parser.error("--distinct must be >= 1")
    return arguments


def main(argv=None) -> int:
    arguments = parse_args(argv)
    device = Path("/sys/bus/pci/devices") / arguments.pci
    resource = device / "resource0"
    seen = {}
    samples = 0
    try:
        descriptor = os.open(resource, os.O_RDONLY | os.O_SYNC)
    except FileNotFoundError as exc:
        raise SystemExit(f"{resource} does not exist: check --pci and that BAR0 is present") from exc
    except OSError as exc:
        raise SystemExit(f"cannot open {resource}: {exc.strerror or exc}") from exc
    try:
        with mmap.mmap(descriptor, 0x1000000, mmap.MAP_SHARED, mmap.PROT_READ) as bar:
            deadline = time.monotonic() + arguments.seconds
            while time.monotonic() < deadline:
                for first, count in REGISTERS:
                    for index in range(count):
                        offset = first + 4 * index
                        value = struct.unpack_from("<I", bar, offset)[0]
                        values = seen.setdefault(offset, [])
                        if value not in values and len(values) < arguments.distinct:
                            values.append(value)
                samples += 1
    except (OSError, ValueError) as exc:
        raise SystemExit(f"cannot map {resource}: {getattr(exc, 'strerror', None) or exc}") from exc
    finally:
        os.close(descriptor)
    report = {"pci": arguments.pci, "kernel": os.uname().release, "seconds": arguments.seconds,
              "driver": (device / "driver").resolve().name if (device / "driver").exists() else None,
              "samples": samples, "distinct_limit": arguments.distinct,
              "scope": "Distinct register values in first-seen order from a read-only BAR0 mapping. "
                       "Not a trace: transitions between samples are not observed.",
              "values": {f"{offset:06x}": [f"{value:08x}" for value in values]
                         for offset, values in sorted(seen.items())}}
    text = json.dumps(report, indent=1) + "\n"
    if arguments.out:
        try:
            arguments.out.parent.mkdir(parents=True, exist_ok=True)
            arguments.out.write_text(text, encoding="utf-8")
        except OSError as exc:
            raise SystemExit(f"cannot write {arguments.out}: {exc.strerror or exc}") from exc
    print(text, end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
