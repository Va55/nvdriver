#!/usr/bin/env python3
"""Offline check: every nvUvmInterface* symbol stock 620.73.04 nvidia-uvm.ko needs
is exported by our nvidia_rs_uvm_bridge.ko. Needs no GPU and no module loading.

usage: check_uvm_620_exports.py [stock-nvidia-uvm.ko] [bridge.ko]
"""
import argparse
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_STOCK = ROOT / "../nvidia-open-620.73.04/kernel-open/nvidia-uvm.ko"
DEFAULT_BRIDGE = ROOT / "kernel-open/uvm_bridge/nvidia_rs_uvm_bridge.ko"


def syms(path, kind):
    if not path.is_file():
        raise SystemExit(f"module not found: {path}")
    out = set()
    for line in subprocess.check_output(["nm", str(path)], text=True, timeout=60).splitlines():
        p = line.split()
        if not p:
            continue
        name = p[-1]
        if kind == "T":
            # A defined export entry has an address in nm's default output.
            if len(p) == 3 and name.startswith("__ksymtab_nvUvmInterface"):
                out.add(name[len("__ksymtab_"):])
        elif len(p) >= 2 and name.startswith("nvUvmInterface") and p[-2] == "U":
            out.add(name)
    return out


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stock", nargs="?", type=Path, default=DEFAULT_STOCK)
    parser.add_argument("bridge", nargs="?", type=Path, default=DEFAULT_BRIDGE)
    args = parser.parse_args(argv)

    need = syms(args.stock, "U")
    have = syms(args.bridge, "T")
    if not need:
        raise SystemExit(f"no undefined nvUvmInterface* symbols found in {args.stock}")
    missing = sorted(need - have)
    print(f"stock needs {len(need)} nvUvmInterface* symbols; bridge exports {len(have)}; missing {len(missing)}")
    for m in missing:
        print("  MISSING", m)
    return 1 if missing else 0


if __name__ == "__main__":
    sys.exit(main())
