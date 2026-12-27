#!/usr/bin/env python3
"""Read the first-open inventory registers of one GPU through sysfs.

A read-only BAR0 mapping of the same offsets that nvidia_rs logs with
hardware_inventory=1. It works under any bound driver and writes nothing, so it
gives the original-driver view to compare with the replacement's log. Run with
sudo. When the kernel refuses direct PCI access (lockdown) it says so and
points at the kernel-side inventory instead of printing a traceback.
"""
import argparse
import errno
import json
import mmap
import os
from pathlib import Path
import re
import struct

# Keep in step with INVENTORY in src/nvidia/kernel/adapter_start.rs.
INVENTORY = ((0x000000, 2), (0x000a00, 1), (0x000100, 2), (0x000140, 2), (0x000200, 1),
             (0x009400, 1), (0x009410, 1), (0x088000, 4), (0x002004, 1), (0x002390, 16),
             (0x022700, 64), (0x100ce0, 1), (0x10a100, 1), (0x10a240, 1), (0x087100, 1),
             (0x087240, 1), (0x409100, 1), (0x409240, 1), (0x41a100, 1), (0x41a240, 1))
MIN_BAR0_SIZE = max(first + 4 * count for first, count in INVENTORY)
MAX_BAR0_MAP = 0x1000000
LOCKDOWN = Path("/sys/kernel/security/lockdown")


def lockdown_level():
    """The level as `/sys/kernel/security/lockdown` prints it, or None."""
    try:
        return LOCKDOWN.read_text().strip() or None
    except OSError:
        return None


def refusal(resource, error):
    """Why a read of BAR0 was refused, and what to use instead."""
    if os.geteuid() != 0 and getattr(error, "errno", None) in (errno.EPERM, errno.EACCES):
        return SystemExit(f"{resource}: permission denied; run this with sudo")
    level = lockdown_level()
    state = f" (lockdown is {level})" if level else ""
    detail = getattr(error, "strerror", None) or error
    if getattr(error, "errno", None) != errno.EPERM or not level or "[none]" in level:
        return SystemExit(f"cannot map {resource}: {detail}{state}")
    return SystemExit(
        f"cannot map {resource}: {detail}{state}."
        "\nThe kernel refuses direct PCI resource access from userspace "
        "(pci_mmap_resource -> security_locked_down(LOCKDOWN_PCI_ACCESS)) before a driver "
        "is involved, so this is lockdown, not GPU exclusivity: the same access fails for "
        "a non-NVIDIA device."
        "\nTake the baseline from the kernel side instead: nvidia_rs loads with "
        "hardware_inventory=1 (tools/run_hardware_first_open.py sets it) and logs the same "
        "offsets as `inventory <offset> <value>`."
        "\nDo not disable Secure Boot or relax lockdown for this baseline.")


def read_driver(device):
    try:
        return (device / "driver").resolve(strict=True).name
    except OSError:
        return None


def read_power_state(device):
    try:
        return (device / "power_state").read_text().strip() or None
    except OSError:
        return None


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pci", required=True)
    parser.add_argument("--out", type=Path)
    arguments = parser.parse_args(argv)
    if not re.fullmatch(r"[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]", arguments.pci):
        parser.error("a lowercase domain:bus:device.function is required")
    device = Path("/sys/bus/pci/devices") / arguments.pci
    driver = read_driver(device)
    resource = device / "resource0"
    try:
        descriptor = os.open(resource, os.O_RDONLY | os.O_SYNC)
    except FileNotFoundError as error:
        raise SystemExit(f"{resource} does not exist: check --pci and that BAR0 is present") from error
    except OSError as error:
        raise refusal(resource, error) from error
    try:
        bar_size = os.fstat(descriptor).st_size
        if bar_size < MIN_BAR0_SIZE:
            raise SystemExit(
                f"{resource} size {bar_size:#x} is smaller than required {MIN_BAR0_SIZE:#x}"
            )
        map_size = min(bar_size, MAX_BAR0_MAP)
        try:
            bar = mmap.mmap(descriptor, map_size, mmap.MAP_SHARED, mmap.PROT_READ)
        except (OSError, ValueError) as error:
            raise refusal(resource, error) from error
    except BaseException:
        os.close(descriptor)
        raise
    values = {}
    try:
        for first, count in INVENTORY:
            for index in range(count):
                offset = first + 4 * index
                values[f"{offset:06x}"] = f"{struct.unpack_from('<I', bar, offset)[0]:08x}"
    finally:
        bar.close()
        os.close(descriptor)
    report = {"pci": arguments.pci, "driver": driver, "kernel": os.uname().release,
              "power_state": read_power_state(device),
              "scope": "Read-only BAR0 snapshot through sysfs under the recorded driver.",
              "inventory": values}
    text = json.dumps(report, indent=1) + "\n"
    if arguments.out:
        arguments.out.parent.mkdir(parents=True, exist_ok=True)
        arguments.out.write_text(text)
    print(text, end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
