#!/usr/bin/env python3
"""Show nvdriver status or read PCIe GV100 telemetry without loading a module."""

import argparse
import errno
import json
import os
import re
import shlex
import subprocess
import sys
import time
from contextlib import ExitStack, contextmanager
from pathlib import Path

MODULE = Path("/sys/module/nvidia_rs")
KEYS = ("driver_version", "gsp_abi", "ga10x_gsp", "ga10x_gsp_rm")
VALUE = re.compile(r"[a-zA-Z0-9_.+-]+")
SYSFS = Path("/sys")
PCI_DEVICES = Path("bus/pci/devices")
PCI_DRIVER = Path("bus/pci/drivers/nvidia_rs")
BDF = re.compile(r"[0-9a-f]{4}:[0-9a-f]{2}:[01][0-9a-f]\.[0-7]")
HWMON_CLASS = Path("class/hwmon")
HBM_INPUT = "temp3_input"
HOTSPOT_INPUT = "temp2_input"
MAX_ALARM = "temp1_max_alarm"
PCIE_GV100 = {"0x1dba", "0x1db4"}
VRAM_SEQUENCE = "vram_snapshot_seq"
VRAM_COUNTS = ("vram_total_bytes", "vram_heap_total_bytes",
               "vram_heap_free_bytes", "vram_largest_free_bytes")
VRAM_METRICS = ("vram_client_used", "vram_usable", "vram_reserved", "vram_largest_free")
MAX_JSON_INTEGER = (1 << 53) - 1
OBSERVATION_ORIGIN_NS = time.monotonic_ns()
PCIE_LINK_WIDTHS = frozenset({1, 2, 4, 8, 12, 16, 32})


def _parse_link_width(value):
    width = int(value)
    # A failed all-ones config read can expose the reserved six-bit value 63.
    if width and width not in PCIE_LINK_WIDTHS:
        raise ValueError("undefined PCIe link width")
    return width


PCIE_LINK_FIELDS = {
    "current_link_speed": ("GT/s", r"[0-9]{1,3}\.[0-9] GT/s(?: PCIe)?",
                           lambda value: float(value.split()[0])),
    "current_link_width": ("lanes", r"[0-9]{1,2}", _parse_link_width),
}

FLAG = (r"[01]", lambda value: value == "1")
TOKEN = (VALUE, str)
PCI_ID = (r"0x[0-9a-f]{4}", str)


def _parse_uint(value, width):
    count = int(value)
    if count >= 1 << width:
        raise ValueError("unsigned integer exceeds field width")
    return count


U64 = (r"[0-9]{1,20}", lambda value: _parse_uint(value, 64))


DRIVER_FACTS = {
    "selected_profile": TOKEN,
    "configured_major_supported": FLAG,
    "standard_nodes_registered": FLAG,
    "owns_nvidia_procfs": FLAG,
}
BINDING_FACTS = {
    "chip_id": (r"0x[0-9a-f]{1,8}", str),
    "diagnostic_only": FLAG,
    "rtd3_armed": FLAG,
    "system_resume_failed": FLAG,
    "resume_count": (r"[0-9]{1,10}", lambda value: _parse_uint(value, 32)),
    "aer_recovering": FLAG,
}


@contextmanager
def _directory_fd(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        yield fd
    finally:
        os.close(fd)


def _sysfs_line(path, *, dir_fd=None):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=dir_fd)
    with os.fdopen(fd, "rb", buffering=0) as attribute:
        raw = attribute.read(65)
    if len(raw) > 64 or not raw.endswith(b"\n"):
        raise ValueError("invalid sysfs line")
    return raw[:-1].decode("ascii")


def _read_fact(path, spec, *, dir_fd=None):
    pattern, parse = spec
    value = _sysfs_line(path, dir_fd=dir_fd)
    if not re.fullmatch(pattern, value):
        raise ValueError("invalid sysfs value")
    return parse(value)


def _optional_fact(path, spec, *, dir_fd=None):
    try:
        return _read_fact(path, spec, dir_fd=dir_fd)
    except (OSError, ValueError):
        return None


def _saved_facts(fields, *, directory=Path("."), dir_fd=None):
    return {name: _optional_fact(directory / name, spec, dir_fd=dir_fd) for name, spec in fields.items()}


def _same_entry(path, identity):
    try:
        current = path.stat()
    except FileNotFoundError:
        return identity is None
    return identity is not None and os.path.samestat(current, identity)


def _binding_stat(device, driver):
    try:
        pci = device.stat()
        if _same_entry(device / "driver", driver.stat()):
            return pci
    except FileNotFoundError:
        pass
    return None


def _same_binding(device, driver, pci):
    current = _binding_stat(device, driver)
    return current is not None and os.path.samestat(current, pci)


@contextmanager
def _pinned_binding(device, driver, pci):
    """Pin the binding group across reads. An absent legacy group must stay absent."""
    group = device / "nvdriver"
    with ExitStack() as handles:
        try:
            fd = handles.enter_context(_directory_fd(group))
        except FileNotFoundError:
            fd = None
        identity = os.fstat(fd) if fd is not None else None

        def binding_is_current():
            return _same_binding(device, driver, pci) and _same_entry(group, identity)

        yield fd, binding_is_current


def _pcie_gv100(device):
    return (_read_fact(device / "vendor", PCI_ID) == "0x10de"
            and _read_fact(device / "device", PCI_ID) in PCIE_GV100)


@contextmanager
def _bound_hwmon(sysfs, device, pci):
    try:
        nodes = sorted((device / "hwmon").iterdir())
    except FileNotFoundError:
        nodes = []
    with ExitStack() as handles:
        match = None
        for node in nodes:
            if not re.fullmatch(r"hwmon[0-9]+", node.name):
                continue
            try:
                with _directory_fd(node) as fd:
                    if (not os.path.samestat(os.stat("device", dir_fd=fd), pci)
                            or _sysfs_line("name", dir_fd=fd) != "nvdriver"):
                        continue
                    class_node = sysfs / HWMON_CLASS / node.name
                    if not _same_entry(class_node, os.fstat(fd)):
                        continue
                    if match is not None:
                        match = None
                        break
                    # Keep the verified directory open even if its class index is reused.
                    pinned = os.dup(fd)
                    handles.callback(os.close, pinned)
                    match = class_node, pinned
            except (FileNotFoundError, NotADirectoryError, ValueError):
                continue
        yield match


def _discovery_error(error, *, bdf=None):
    state, code = _read_error(error)
    result = {"scope": "driver" if bdf is None else "binding", "state": state, "errno": code}
    if bdf is not None:
        result["bdf"] = bdf
    return result


def _discover_binding(sysfs, driver, bdf):
    device = sysfs / PCI_DEVICES / bdf
    pci = _binding_stat(device, driver)
    if pci is None:
        return None
    with _pinned_binding(device, driver, pci) as (fd, binding_is_current):
        facts = dict.fromkeys(BINDING_FACTS) if fd is None else _saved_facts(BINDING_FACTS, dir_fd=fd)
        runtime = _optional_fact(device / "power/runtime_status", TOKEN)
        try:
            with _bound_hwmon(sysfs, device, pci) as hwmon:
                index = hwmon[0].name if hwmon else None
        except OSError:
            index = None
        if not binding_is_current():
            return None
    return {"bdf": bdf, **facts, "runtime_status": runtime, "hwmon": index}


def discover(sysfs=SYSFS):
    """Read saved binding and hwmon metadata, with errors for denied discovery."""
    driver = sysfs / PCI_DRIVER
    try:
        entries = sorted(driver.iterdir())
    except FileNotFoundError:
        return {"driver": None, "devices": []}
    except PermissionError as error:
        return {"driver": None, "devices": [], "errors": [_discovery_error(error)]}

    devices = []
    errors = []
    for entry in entries:
        if not BDF.fullmatch(entry.name):
            continue
        try:
            device = _discover_binding(sysfs, driver, entry.name)
        except PermissionError as error:
            errors.append(_discovery_error(error, bdf=entry.name))
            continue
        if device is not None:
            devices.append(device)
    result = {"driver": _saved_facts(DRIVER_FACTS, directory=driver), "devices": devices}
    if errors:
        result["errors"] = errors
    return result


def _read_sample_guard(device, group_fd):
    """Bracket a sample with Linux PM and saved binding state."""
    recovery = tuple(_read_fact(name, BINDING_FACTS[name], dir_fd=group_fd) for name in
                     ("diagnostic_only", "system_resume_failed", "aer_recovering"))
    count = _read_fact("resume_count", BINDING_FACTS["resume_count"], dir_fd=group_fd)
    power = _read_fact(device / "power/runtime_status", TOKEN)
    return recovery, count, power


def _sample_gate(guard):
    (diagnostic, resume_failed, aer_recovering), _, power = guard
    if diagnostic:
        return "unsupported"
    if power != "active" or resume_failed or aer_recovering:
        return "unavailable"
    return None


def read_bound_gv100(bdf, sysfs, read):
    """Read one qualified PCI function and discard observations across removal."""
    _require_bdf(bdf)
    driver = sysfs / PCI_DRIVER
    device = sysfs / PCI_DEVICES / bdf
    try:
        pci = _binding_stat(device, driver)
        if pci is None:
            return "missing_driver", None, None
        if not _pcie_gv100(device):
            return "unsupported", None, None
        result = read(device, driver, pci)
        if result[0] != "removed" and not _same_binding(device, driver, pci):
            return "removed", None, None
        return result
    except OSError as error:
        state, code = _read_error(error)
        return state, None, code
    except ValueError:
        return "malformed", None, None


def _read_bound_sample(device, driver, pci, require_chip_140, read_bound):
    with _pinned_binding(device, driver, pci) as (fd, binding_is_current):
        if fd is None:
            state = "unsupported" if binding_is_current() else "removed"
            return state, None, "ENOENT"
        try:
            if (require_chip_140
                    and _read_fact("chip_id", BINDING_FACTS["chip_id"], dir_fd=fd) != "0x140"):
                result = "unsupported", None, None
            else:
                guard = _read_sample_guard(device, fd)
                gap = _sample_gate(guard)
                result = ((gap, None, None) if gap is not None
                          else read_bound(device, pci, fd, guard, binding_is_current))
        except (OSError, ValueError):
            if not binding_is_current():
                return "removed", None, None
            raise
        # A gap belongs to the pinned binding just as much as a measured value.
        return result if binding_is_current() else ("removed", None, None)


def _observe_hwmon(bdf, sysfs, attributes):
    def read_bound(device, pci, fd, guard, _binding_is_current):
        with _bound_hwmon(sysfs, device, pci) as hwmon:
            if hwmon is None:
                return "unavailable", None, None
            node, hwmon_fd = hwmon
            sample = {}
            for metric, attribute, unit in attributes:
                try:
                    pattern = r"[01]" if unit == "bool" else r"-?[0-9]+"
                    value = _parse_hwmon_int(_sysfs_line(attribute, dir_fd=hwmon_fd), pattern)
                    sample[metric] = "valid", value, None
                except OSError as error:
                    state, code = _read_error(error)
                    sample[metric] = "unsupported" if code == "ENOENT" else state, None, code
                except ValueError:
                    sample[metric] = "malformed", None, None
            current_guard = _read_sample_guard(device, fd)
            if not _same_entry(node, os.fstat(hwmon_fd)):
                return "removed", None, None
            if current_guard != guard:
                return "unavailable", None, None
        return "valid", sample, None

    state, samples, code = _read_sample(sysfs, bdf, require_chip_140=True, read_bound=read_bound)
    observed = time.monotonic_ns() - OBSERVATION_ORIGIN_NS
    return {
        metric: sample_record(bdf, f"hwmon/{attribute}", unit,
                              *(samples[metric] if samples else (state, None, code)), sysfs, observed)
        for metric, attribute, unit in attributes
    }


def _require_bdf(bdf):
    if not BDF.fullmatch(bdf):
        raise ValueError("expected a full lowercase PCI BDF")


ERRNO_NAMES = frozenset(errno.errorcode.values()) | {"ENOTSUP", "EOPNOTSUPP"}


def errno_state(code, default="unavailable"):
    return {"ENODATA": "unavailable", "EACCES": "denied", "EPERM": "denied", "EOPNOTSUPP": "unsupported",
            "ENOTSUP": "unsupported", "ENODEV": "removed", "ETIMEDOUT": "timed_out"}.get(code, default)


def _read_error(error):
    code = "EOPNOTSUPP" if error.errno == errno.EOPNOTSUPP else errno.errorcode.get(error.errno)
    return errno_state(code), code


def _read_sample(sysfs, bdf, *, require_chip_140, read_bound):
    return read_bound_gv100(bdf, sysfs, lambda *args: _read_bound_sample(*args, require_chip_140, read_bound))


def read_gv100_worker(bdf, sysfs, run):
    """Run a device-opening worker only while the sampled binding is eligible."""
    def read_bound(device, _pci, fd, guard, binding_is_current):
        # The worker resolves the BDF independently after the initial guard reads.
        if not binding_is_current():
            return "removed", None, None
        result = run()
        return result if _read_sample_guard(device, fd) == guard else ("unavailable", None, None)

    return _read_sample(sysfs, bdf, require_chip_140=True, read_bound=read_bound)


def sample_record(bdf, source, unit, state, value, code, sysfs, observed_at_ns):
    sample = {"bdf": bdf, "source": source, "unit": unit, "state": state, "value": value,
              "evidence_tier": "live" if sysfs == SYSFS else "synthetic",
              "observed_at_ns": observed_at_ns}
    if code is not None:
        sample["errno"] = code
    return sample


def _parse_hwmon_int(text, pattern=r"-?[0-9]+"):
    if not re.fullmatch(pattern, text):
        raise ValueError("invalid sysfs integer")
    value = int(text)
    if abs(value) > MAX_JSON_INTEGER:
        raise ValueError("sysfs integer exceeds JSON limit")
    return value


def observe_hbm2(bdf, sysfs=SYSFS):
    """Return one v1 sample from the supported PCIe GV100 worker channel."""
    return _observe_hwmon(bdf, sysfs, (("hbm2", HBM_INPUT, "mC"),))["hbm2"]


def observe_thermal(bdf, sysfs=SYSFS):
    """Read the cached hotspot and max alarm through one verified hwmon binding."""
    return _observe_hwmon(bdf, sysfs, (("hotspot", HOTSPOT_INPUT, "mC"), ("max_alarm", MAX_ALARM, "bool")))


def _read_vram_attempt(fd):
    try:
        before = _read_fact(VRAM_SEQUENCE, U64, dir_fd=fd)
    except FileNotFoundError:
        return "unsupported", None, "ENOENT"
    if before == 0 or before % 2:
        return "unavailable", None, None

    total, usable, free, largest = (_read_fact(name, U64, dir_fd=fd) for name in VRAM_COUNTS)
    if _read_fact(VRAM_SEQUENCE, U64, dir_fd=fd) != before:
        return "unavailable", None, None
    if not largest <= free <= usable <= total <= MAX_JSON_INTEGER:
        return "malformed", None, None
    return "valid", (usable - free, usable, total - usable, largest), None


def _read_vram_snapshot(device, fd, guard, binding_is_current):
    for attempt in range(2):
        if attempt and not binding_is_current():
            return "removed", None, None
        try:
            result = _read_vram_attempt(fd)
        except OSError as error:
            if error.errno != errno.ENODATA:
                raise
            result = "unavailable", None, "ENODATA"
        current_guard = _read_sample_guard(device, fd)
        if current_guard != guard:
            return "unavailable", None, None
        if result[0] != "unavailable":
            break
    return result


def observe_vram(bdf, sysfs=SYSFS):
    """Return four v1 byte samples from one binding-scoped VRAM snapshot."""
    state, values, code = _read_sample(
        sysfs,
        bdf,
        require_chip_140=False,
        read_bound=lambda device, _pci, fd, guard, binding_is_current: _read_vram_snapshot(
            device, fd, guard, binding_is_current
        ),
    )
    observed_at_ns = time.monotonic_ns() - OBSERVATION_ORIGIN_NS
    if values is None:
        values = (None,) * len(VRAM_METRICS)
    return {
        metric: sample_record(bdf, f"nvdriver/{VRAM_SEQUENCE}", "B", state, value, code,
                               sysfs, observed_at_ns)
        for metric, value in zip(VRAM_METRICS, values, strict=True)
    }


def observe_pcie_link(bdf, sysfs=SYSFS):
    """Read Linux PCI link state without opening a GPU device node."""
    _require_bdf(bdf)
    device = sysfs / PCI_DEVICES / bdf
    readings = {}
    try:
        with _directory_fd(device) as fd:
            for name, (_, pattern, parse) in PCIE_LINK_FIELDS.items():
                try:
                    line = _sysfs_line(name, dir_fd=fd)
                    if line == "Unknown" or line == "Unknown speed":
                        readings[name] = ("unavailable", None, None)
                    elif re.fullmatch(pattern, line):
                        value = parse(line)
                        readings[name] = ("valid", value, None) if value else ("unavailable", None, None)
                    else:
                        readings[name] = ("malformed", None, None)
                except OSError as error:
                    state, code = _read_error(error)
                    readings[name] = (state, None, code)
                except ValueError:
                    readings[name] = ("malformed", None, None)
            if not _same_entry(device, os.fstat(fd)):
                readings = dict.fromkeys(PCIE_LINK_FIELDS, ("removed", None, None))
    except OSError as error:
        state, code = _read_error(error)
        readings = dict.fromkeys(PCIE_LINK_FIELDS, (state, None, code))
    observed_at_ns = time.monotonic_ns() - OBSERVATION_ORIGIN_NS
    return {
        name: sample_record(bdf, f"pci/{name}", unit, *readings[name], sysfs, observed_at_ns)
        for name, (unit, _, _) in PCIE_LINK_FIELDS.items()
    }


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


def main(argv=None, *, sysfs=SYSFS):
    parser = argparse.ArgumentParser(
        description=__doc__,
        epilog=("PCIe GV100 hwmon energy1_input is unavailable. nvdriver RM/NVML reports an "
                "estimate in mJ for the current worker lifetime (SD-3278)."),
    )
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--discover", action="store_true", help="list saved driver and PCI facts as JSON")

    def counters(bdf, sysfs):
        from nvdriver_pcie_counters import observe_pcie_counters
        return observe_pcie_counters(bdf, sysfs)

    observers = {
        "hbm2": (observe_hbm2, "read one PCIe GV100 HBM2 cache sample"),
        "thermal": (observe_thermal, "read PCIe GV100 hotspot and max alarm"),
        "vram": (observe_vram, "read one PCIe GV100 client VRAM snapshot"),
        "pcie_link": (observe_pcie_link, "read negotiated PCIe speed and width from Linux PCI sysfs"),
        "pcie_counters": (counters, "query PCIe and ECC counters through NVML (opens GPU device nodes)"),
    }
    for name, (_, help_text) in observers.items():
        modes.add_argument("--" + name.replace("_", "-"), metavar="BDF", help=help_text + " as JSON")
    args = parser.parse_args(argv)
    try:
        if args.discover:
            discovery = discover(sysfs)
            print(json.dumps({"schema_version": 1, **discovery}))
            return 1 if "errors" in discovery else 0
        for name, (observe, _) in observers.items():
            bdf = getattr(args, name)
            if bdf is not None:
                if not BDF.fullmatch(bdf):
                    parser.error(f"--{name.replace('_', '-')} requires a full lowercase PCI BDF")
                key = "sample" if name == "hbm2" else "samples"
                print(json.dumps({"schema_version": 1, key: observe(bdf, sysfs)}))
                return 0
        show_status()
    except (OSError, ValueError, subprocess.SubprocessError):
        message = ("nvdriver status" if any(vars(args).values())
                   else "nvdriver status or modprobe configuration")
        print(f"nvdriver_status: could not read {message}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
