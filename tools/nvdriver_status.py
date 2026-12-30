#!/usr/bin/env python3
"""Show loaded and configured nvdriver version options without loading a module."""

import argparse
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys

MODULE = Path("/sys/module/nvidia_rs")
KEYS = ("driver_version", "gsp_abi", "ga10x_gsp", "ga10x_gsp_rm")
VALUE = re.compile(r"[a-zA-Z0-9_.+-]+")


def module_options(config):
    """Keep all matching assignments in kmod order, not one guessed effective value."""
    for n, line in enumerate(config.splitlines(), 1):
        fields = line.split(None, 2)
        if len(fields) < 2 or fields[0] != "options" or fields[1].replace("-", "_") != "nvidia_rs":
            continue
        if len(fields) == 2:
            continue
        try:
            options = shlex.split(fields[2], comments=False)
        except ValueError:
            raise ValueError(f"invalid nvidia_rs options in modprobe output at line {n}") from None
        for option in options:
            key, separator, value = option.partition("=")
            key = key.replace("-", "_")
            if key not in KEYS:
                continue
            if not separator and key == "ga10x_gsp":
                yield key, None  # Kernel boolean options can be given as a bare flag.
                continue
            if not separator:
                raise ValueError(f"invalid {key} option in modprobe output at line {n}")
            if value == "" and key == "driver_version":
                yield key, value
                continue
            if not VALUE.fullmatch(value):
                raise ValueError(f"invalid {key} option in modprobe output at line {n}")
            yield key, value


def show_status(module=MODULE, runner=subprocess.run, out=None):
    loaded = module.is_dir()
    print(f"nvidia_rs: {'loaded' if loaded else 'not loaded'}", file=out)
    for key in KEYS:
        try:
            value = (module / "parameters" / key).read_text().strip() if loaded else ""
        except FileNotFoundError:
            print(f"  loaded {key}=(unavailable)", file=out)
            continue
        if loaded:
            shown = "(module default)" if value in {"", "(null)"} else (
                value if VALUE.fullmatch(value) else "(unrecognized value)")
            print(f"  loaded {key}={shown}", file=out)
    env = dict(os.environ)
    env.pop("MODPROBE_OPTIONS", None)
    result = runner(["modprobe", "-c"], check=True, capture_output=True, text=True, timeout=5, env=env)
    options = list(module_options(result.stdout))
    print("Version options reported by kmod (not resolved): " + (
        ", ".join(key if value is None else f"{key}={value}" for key, value in options) or "(none reported)"
    ), file=out)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.parse_args(argv)
    try:
        show_status()
    except (OSError, ValueError, subprocess.SubprocessError):
        print("nvdriver_status: could not read nvdriver status or modprobe configuration", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
