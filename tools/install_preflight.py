#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Read-only installation diagnostics; no driver loading, sudo or system writes."""
import argparse
import json
import os
from pathlib import Path
import platform
import re
import shutil
import stat
import warnings

EFI_GLOBAL = "8be4df61-93ca-11d2-aa0d-00e098032b8c"
KERNEL_FLAGS = (
    "CONFIG_MODULES", "CONFIG_CC_IS_CLANG", "CONFIG_MODVERSIONS",
    "CONFIG_MODULE_SIG_FORCE", "CONFIG_X86_KERNEL_IBT", "CONFIG_CFI_CLANG",
    "CONFIG_MITIGATION_RETHUNK", "CONFIG_MITIGATION_RETPOLINE",
    "CONFIG_ARM64_BTI_KERNEL", "CONFIG_ARM64_PTR_AUTH_KERNEL",
    "CONFIG_SHADOW_CALL_STACK",
)
TOOLS = ("make", "rustc", "python3", "modinfo", "cc", "clang",
         "ld", "ld.lld", "nm", "llvm-nm", "objdump", "readelf")
DEFAULT_POLICY_ROOTS = (
    ("etc", Path("/etc")),
    ("run", Path("/run")),
    ("usr/local/lib", Path("/usr/local/lib")),
    ("usr/lib", Path("/usr/lib")),
    ("lib", Path("/lib")),
)


def read_text(path):
    try:
        return path.read_text(encoding="utf-8").strip()
    except (OSError, UnicodeError):
        return None


def file_state(path):
    try:
        with path.open("rb") as handle:
            handle.read(1)
        return "readable"
    except FileNotFoundError:
        return "missing"
    except PermissionError:
        return "inaccessible"
    except OSError:
        return "unavailable"


def directory_entries(path):
    try:
        return sorted(path.iterdir()), "visible"
    except FileNotFoundError:
        return [], "missing"
    except PermissionError:
        return [], "inaccessible"
    except OSError:
        return [], "unavailable"


def parse_kernel_flags(data):
    config = {}
    invalid = set()
    seen = set()
    for line in data.splitlines():
        if line.startswith("CONFIG_") and "=" in line:
            key, value = line.split("=", 1)
        elif line.startswith("# CONFIG_") and line.endswith(" is not set"):
            key, value = line[2:-11], "n"
        else:
            continue
        if key not in KERNEL_FLAGS:
            continue
        # The reported flags are booleans. Never disclose an arbitrary
        # assignment or silently trust a duplicate definition.
        if key in seen or value not in ("y", "n"):
            invalid.add(key)
            config.pop(key, None)
        elif key not in invalid:
            config[key] = value
        seen.add(key)
    return config, invalid


def kernel_config(output):
    configs = {}
    invalid = set()
    conflicts = set()
    states = {}
    for name in (".config", "include/config/auto.conf"):
        try:
            data = (output / name).read_text(encoding="utf-8")
        except FileNotFoundError:
            states[name] = "missing"
        except PermissionError:
            states[name] = "inaccessible"
        except UnicodeError:
            states[name] = "invalid_encoding"
        except OSError:
            states[name] = "unavailable"
        else:
            configs[name], bad = parse_kernel_flags(data)
            invalid.update(bad)
            states[name] = "parsed"
    source_flags = configs.get(".config", {})
    if not configs:
        return {}, None, [], [], states, "unverified", source_flags
    source = next(iter(configs))
    config = dict(configs[source])
    if len(configs) == 2:
        desired, prepared = configs[".config"], configs["include/config/auto.conf"]
        for flag in KERNEL_FLAGS:
            if flag in invalid:
                continue
            # auto.conf omits disabled boolean flags. Treat a missing enabled
            # flag as a mismatch, not evidence that the kernel supports it.
            if ((flag in desired and flag in prepared and desired[flag] != prepared[flag])
                    or (desired.get(flag) == "y" and flag not in prepared)
                    or (prepared.get(flag) == "y" and flag not in desired)):
                conflicts.add(flag)
    for flag in invalid | conflicts:
        config.pop(flag, None)
    basis = "compared" if len(configs) == 2 else (
        "prepared_only" if source == "include/config/auto.conf" else "source_only")
    # A source file may describe desired settings, not the prepared headers.
    # An unreadable/undecodable prepared file cannot confirm a source value.
    if basis == "source_only" and states["include/config/auto.conf"] != "missing":
        config = {}
    return config, source, sorted(invalid), sorted(conflicts), states, basis, source_flags

def secure_boot(sys_root):
    path = sys_root / "firmware/efi/efivars" / f"SecureBoot-{EFI_GLOBAL}"
    try:
        data = path.read_bytes()
    except OSError:
        return {"state": "unknown", "source": "EFI variable not readable"}
    # Linux efivarfs prefixes the value with four bytes of attributes.
    if len(data) == 5 and data[4] in (0, 1):
        return {"state": "enabled" if data[4] else "disabled",
                "source": "EFI SecureBoot variable"}
    return {"state": "unknown", "source": "unexpected EFI variable format"}


def pci_iommu_group(entry, sys_root):
    group_link = entry / "iommu_group"
    try:
        group = group_link.readlink().name
    except FileNotFoundError:
        return {"group": None, "visibility": "missing",
                "isolated_nvidia_only": None, "non_nvidia_siblings": []}
    except PermissionError:
        return {"group": None, "visibility": "inaccessible",
                "isolated_nvidia_only": None, "non_nvidia_siblings": []}
    except OSError:
        return {"group": None, "visibility": "unavailable",
                "isolated_nvidia_only": None, "non_nvidia_siblings": []}
    if not re.fullmatch(r"[0-9]+", group):
        return {"group": None, "visibility": "unavailable",
                "isolated_nvidia_only": None, "non_nvidia_siblings": []}
    siblings, visibility = directory_entries(sys_root / "kernel/iommu_groups" / group / "devices")
    if visibility != "visible":
        return {"group": group, "visibility": visibility,
                "isolated_nvidia_only": None, "non_nvidia_siblings": []}
    non_nvidia = []
    unidentified = False
    self_present = False
    for sibling in siblings:
        if sibling.name == entry.name:
            self_present = True
        vendor = read_text(sys_root / "bus/pci/devices" / sibling.name / "vendor")
        if vendor is None:
            unidentified = True
        elif vendor != "0x10de":
            non_nvidia.append(sibling.name)
    if not self_present:
        return {"group": group, "visibility": visibility,
                "isolated_nvidia_only": None, "non_nvidia_siblings": []}
    non_nvidia.sort()
    if non_nvidia:
        isolated = False
    elif unidentified:
        isolated = None
    else:
        isolated = True
    return {"group": group, "visibility": visibility,
            "isolated_nvidia_only": isolated, "non_nvidia_siblings": non_nvidia}


def vfio_status(sys_root):
    groups, visibility = directory_entries(sys_root / "kernel/iommu_groups")
    group_count = len(groups) if visibility == "visible" else None
    driver_path = sys_root / "bus/pci/drivers/vfio-pci"
    try:
        st = os.stat(driver_path)
        driver_loaded = stat.S_ISDIR(st.st_mode)
    except FileNotFoundError:
        driver_loaded = False
    except OSError:
        driver_loaded = None
    return {
        "iommu_groups_visibility": visibility,
        "iommu_group_count": group_count,
        "vfio_pci_driver_loaded": driver_loaded,
    }


MAX_POLICY_FILE_BYTES = 1024 * 1024


def _dev_null_rdev():
    try:
        st = os.stat("/dev/null")
    except OSError:
        return None
    return st.st_rdev if stat.S_ISCHR(st.st_mode) else None


_DEV_NULL_RDEV = _dev_null_rdev()


def _is_dev_null_stat(st):
    return (
        _DEV_NULL_RDEV is not None
        and stat.S_ISCHR(st.st_mode)
        and st.st_rdev == _DEV_NULL_RDEV
    )


def _classify_policy_stat(st):
    if _is_dev_null_stat(st):
        return "dev_null"
    if stat.S_ISREG(st.st_mode):
        return "regular"
    return "unavailable"


def _read_policy_file(path):
    try:
        kind = _classify_policy_stat(os.stat(path))
        if kind == "dev_null":
            return "readable", ""
        if kind != "regular":
            return "unavailable", ""
        flags = os.O_RDONLY | getattr(os, "O_NONBLOCK", 0) | getattr(os, "O_CLOEXEC", 0)
        fd = os.open(path, flags)
        try:
            handle = os.fdopen(fd, "rb")
        except Exception:
            os.close(fd)
            raise
        with handle:
            kind = _classify_policy_stat(os.fstat(handle.fileno()))
            if kind == "dev_null":
                return "readable", ""
            if kind != "regular":
                return "unavailable", ""
            raw = handle.read(MAX_POLICY_FILE_BYTES + 1)
            if len(raw) > MAX_POLICY_FILE_BYTES:
                return "unavailable", ""
            data = raw.decode("utf-8")
    except FileNotFoundError:
        return "missing", ""
    except PermissionError:
        return "inaccessible", ""
    except UnicodeError:
        return "invalid_encoding", ""
    except OSError:
        return "unavailable", ""
    return "readable", data


def _parse_modprobe_logical_lines(data):
    """Apply kmod-style backslash escaping and line continuations before skipping comments.

    Returns `(lines, ambiguous_eof)`. A lone trailing backslash at EOF is
    version-dependent across kmod releases (v33 keeps it; v34.2 drops it), so a
    non-comment trailing line is returned separately as `(stripped, last_token_ambiguous)`.
    """
    lines = []
    ambiguous_eof = None
    buf = []
    i = 0
    n = len(data)
    while i < n:
        ch = data[i]
        if ch == "\\":
            if i + 1 < n:
                nxt = data[i + 1]
                if nxt == "\n":
                    i += 2
                    continue
                buf.append(nxt)
                i += 2
                continue
            raw_trailing = "".join(buf)
            stripped = raw_trailing.strip()
            if stripped and not stripped.startswith("#"):
                ambiguous_eof = (stripped, not raw_trailing[-1].isspace())
                buf.clear()
            i += 1
            continue
        if ch == "\n":
            stripped = "".join(buf).strip()
            buf.clear()
            if stripped and not stripped.startswith("#"):
                lines.append(stripped)
            i += 1
            continue
        buf.append(ch)
        i += 1
    if buf:
        stripped = "".join(buf).strip()
        if stripped and not stripped.startswith("#"):
            lines.append(stripped)
    return lines, ambiguous_eof


def _match_kmod_install_pattern(pattern, target="nvidia"):
    """Match an install-directive pattern against `target` using kmod/libc fnmatch semantics.

    Returns `"match"`, `"no_match"`, or `"unverified"` for unsupported syntax.
    """
    if not any(ch in pattern for ch in ("*", "?", "[", "\\")):
        return "match" if pattern.replace("-", "_") == target else "no_match"
    if "\\" in pattern:
        return "unverified"
    parts = [r"\A"]
    i = 0
    n = len(pattern)
    while i < n:
        ch = pattern[i]
        if ch == "-":
            parts.append("_")
            i += 1
        elif ch == "*":
            if parts[-1] != ".*":
                parts.append(".*")
            i += 1
        elif ch == "?":
            parts.append(".")
            i += 1
        elif ch == "[":
            j = i + 1
            if j >= n:
                return "unverified"
            neg = False
            if pattern[j] in ("!", "^"):
                neg = True
                j += 1
            if j >= n:
                return "unverified"
            cls_chars = []
            first = True
            while j < n:
                c = pattern[j]
                if c == "]" and not first:
                    break
                if c == "[" and j + 1 < n and pattern[j + 1] in (":", ".", "="):
                    return "unverified"
                if c in ("\\", "^", "[", "]"):
                    cls_chars.append("\\" + c)
                else:
                    cls_chars.append(c)
                first = False
                j += 1
            if j >= n or pattern[j] != "]":
                return "unverified"
            prefix = "^" if neg else ""
            parts.append(f"[{prefix}{''.join(cls_chars)}]")
            i = j + 1
        else:
            parts.append(re.escape(ch))
            i += 1
    parts.append(r"\Z")
    try:
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", FutureWarning)
            compiled = re.compile("".join(parts), re.DOTALL)
    except re.error:
        return "unverified"
    return "match" if compiled.fullmatch(target) else "no_match"


_BLOCKING_INSTALL_CMDS = frozenset({"/bin/false", "/usr/bin/false", "/bin/true", "/usr/bin/true"})


def _new_target_state():
    return {
        "has_blacklist": False,
        "has_blocking_install": False,
        "has_unverified_install": False,
        "ambiguous_blacklist": False,
        "ambiguous_install": False,
        "confirmed_install": None,
        "uncertain_before_confirmed": None,
    }


def _record_install_match(st, pattern, target, is_blocking_cmd):
    match_state = _match_kmod_install_pattern(pattern, target)
    if match_state == "unverified":
        st["has_unverified_install"] = True
        if st["confirmed_install"] is None:
            if is_blocking_cmd:
                if not st["has_blacklist"]:
                    st["ambiguous_install"] = True
                if st["uncertain_before_confirmed"] is None:
                    st["uncertain_before_confirmed"] = "blocking"
            else:
                st["uncertain_before_confirmed"] = "non_blocking"
    elif match_state == "match":
        if is_blocking_cmd:
            st["has_blocking_install"] = True
            if st["confirmed_install"] is None:
                st["confirmed_install"] = "blocking"
        else:
            st["has_unverified_install"] = True
            if st["confirmed_install"] is None:
                st["confirmed_install"] = "unverified"


def _record_eof_install(st, pattern, target, parts):
    match_state = _match_kmod_install_pattern(pattern, target)
    if match_state != "no_match":
        st["has_unverified_install"] = True
        if not st["has_blacklist"] and st["confirmed_install"] is None:
            st["ambiguous_install"] = True
        if st["confirmed_install"] is None:
            if len(parts) >= 3 and match_state == "match":
                st["confirmed_install"] = "unverified"
            else:
                st["uncertain_before_confirmed"] = "non_blocking"


def _parse_modprobe_file_with_first_install(path):
    state, data = _read_policy_file(path)
    targets = {
        "nvidia": _new_target_state(),
        "nvidia_rs": _new_target_state(),
    }
    has_ambiguous_eof = False
    has_options = False
    if state == "readable":
        lines, ambiguous_eof = _parse_modprobe_logical_lines(data)
        has_ambiguous_eof = ambiguous_eof is not None
        for line in lines:
            parts = line.split()
            if len(parts) >= 2:
                mod = parts[1].replace("-", "_")
                if parts[0] == "blacklist" and mod in targets:
                    targets[mod]["has_blacklist"] = True
                elif parts[0] == "install" and len(parts) >= 3:
                    is_blocking_cmd = len(parts) == 3 and parts[2] in _BLOCKING_INSTALL_CMDS
                    for target_name, st in targets.items():
                        _record_install_match(st, parts[1], target_name, is_blocking_cmd)
                elif parts[0] == "options" and mod == "nvidia_rs" and len(parts) > 2:
                    has_options = True
        if ambiguous_eof is not None:
            amb_line, last_tok_amb = ambiguous_eof
            parts = amb_line.split()
            if len(parts) >= 2:
                mod = parts[1].replace("-", "_")
                if parts[0] == "blacklist" and mod in targets:
                    st = targets[mod]
                    if len(parts) > 2 or not last_tok_amb:
                        st["has_blacklist"] = True
                    elif not st["has_blacklist"]:
                        st["ambiguous_blacklist"] = True
                elif parts[0] == "options" and mod == "nvidia_rs":
                    if len(parts) > 2:
                        has_options = True
                elif parts[0] == "install" and (
                    len(parts) >= 3 or (len(parts) == 2 and not last_tok_amb)
                ):
                    for target_name, st in targets.items():
                        _record_eof_install(st, parts[1], target_name, parts)
    nv = targets["nvidia"]
    rs = targets["nvidia_rs"]
    return {
        "state": state,
        "has_blacklist_nvidia": nv["has_blacklist"],
        "has_blocking_install_override": nv["has_blocking_install"],
        "has_unverified_install_override": nv["has_unverified_install"],
        "has_blacklist_nvidia_rs": rs["has_blacklist"],
        "has_blocking_install_nvidia_rs": rs["has_blocking_install"],
        "has_unverified_install_nvidia_rs": rs["has_unverified_install"],
        "blocks_nvidia_rs": rs["has_blacklist"] or rs["has_blocking_install"],
        "has_ambiguous_eof_escape": has_ambiguous_eof,
        "blacklists_stock_nvidia": nv["has_blacklist"] or nv["has_blocking_install"],
        "has_nvidia_rs_options": has_options,
    }, nv, rs


def _new_target_agg():
    return {
        "has_blacklist": False,
        "nv_bl": False,
        "ext_bl": False,
        "nvdriver_ambiguous_blacklist": False,
        "nvdriver_ambiguous_install": False,
        "confirmed_install": None,
        "saw_uncertain_before_confirmed": False,
        "uncertain_all_blocking": True,
        "uncertain_all_in_nvdriver": True,
    }


def _merge_target_agg(agg, st, label, name):
    is_nvdriver_conf = label == "etc" and name == "nvdriver.conf"
    if st["has_blacklist"]:
        agg["has_blacklist"] = True
        if is_nvdriver_conf:
            agg["nv_bl"] = True
        else:
            agg["ext_bl"] = True
    if is_nvdriver_conf:
        if st["ambiguous_blacklist"]:
            agg["nvdriver_ambiguous_blacklist"] = True
        if (st["ambiguous_install"] or st["uncertain_before_confirmed"] == "blocking") and agg["confirmed_install"] is None:
            agg["nvdriver_ambiguous_install"] = True
    if agg["confirmed_install"] is None:
        if st["uncertain_before_confirmed"] is not None:
            agg["saw_uncertain_before_confirmed"] = True
            if st["uncertain_before_confirmed"] != "blocking":
                agg["uncertain_all_blocking"] = False
            if not is_nvdriver_conf:
                agg["uncertain_all_in_nvdriver"] = False
        if st["confirmed_install"] is not None:
            agg["confirmed_install"] = (label, name, st["confirmed_install"])


def _finalize_target_agg(agg):
    confirmed = agg["confirmed_install"]
    saw_uncertain = agg["saw_uncertain_before_confirmed"]
    has_blocking = (
        confirmed is not None
        and confirmed[2] == "blocking"
        and (not saw_uncertain or agg["uncertain_all_blocking"])
    )
    has_unverified = saw_uncertain or (confirmed is not None and confirmed[2] == "unverified")
    nvdriver_has_confirmed_blocking = (
        confirmed is not None
        and confirmed[0] == "etc"
        and confirmed[1] == "nvdriver.conf"
        and confirmed[2] == "blocking"
    )
    return has_blocking, has_unverified, nvdriver_has_confirmed_blocking


def _parse_modules_load_file(path):
    state, data = _read_policy_file(path)
    autoloads = False
    if state == "readable":
        for raw in data.splitlines():
            line = raw.strip()
            if not line or line.startswith("#"):
                continue
            if line.replace("-", "_") == "nvidia_rs":
                autoloads = True
    return {
        "state": state,
        "autoloads_nvidia_rs": autoloads,
    }


def _resolve_policy_roots(etc_root, policy_roots):
    if policy_roots is not None:
        resolved = []
        seen_labels = set()
        for item in policy_roots:
            if not isinstance(item, tuple) or len(item) != 2:
                raise ValueError("policy_roots entries must be (label, path) pairs")
            label, path = item
            if not isinstance(label, str) or not label:
                raise ValueError("policy_roots labels must be non-empty strings")
            if label in seen_labels:
                raise ValueError(f"duplicate policy_roots label: {label}")
            seen_labels.add(label)
            resolved.append((label, Path(path)))
        if not resolved:
            raise ValueError("policy_roots must not be empty")
        return tuple(resolved)
    if etc_root == Path("/etc"):
        return DEFAULT_POLICY_ROOTS
    return (("etc", etc_root),)


def _collect_effective_conf_files(roots, subdir, dir_states):
    effective = {}
    for label, root in roots:
        entries, vis = directory_entries(root / subdir)
        dir_states[f"{label}/{subdir}"] = vis
        if vis != "visible":
            continue
        for entry in entries:
            if (entry.name.startswith(".") or not entry.name.endswith(".conf")
                    or entry.name in effective):
                continue
            effective[entry.name] = (label, entry)
    return effective


def boot_policy(etc_root, policy_roots=None):
    roots = _resolve_policy_roots(etc_root, policy_roots)
    files = {}
    dir_states = {}
    nv_agg = _new_target_agg()
    rs_agg = _new_target_agg()
    has_ambiguous_eof = False
    auto = False
    opts = False

    effective_modprobe = _collect_effective_conf_files(roots, "modprobe.d", dir_states)
    effective_modules_load = _collect_effective_conf_files(roots, "modules-load.d", dir_states)

    for name in sorted(effective_modprobe):
        label, entry = effective_modprobe[name]
        parsed, nv_st, rs_st = _parse_modprobe_file_with_first_install(entry)
        files[f"{label}/modprobe.d/{name}"] = parsed
        _merge_target_agg(nv_agg, nv_st, label, name)
        _merge_target_agg(rs_agg, rs_st, label, name)
        if parsed["has_nvidia_rs_options"]:
            opts = True
        if parsed["has_ambiguous_eof_escape"]:
            has_ambiguous_eof = True

    has_blacklist = nv_agg["has_blacklist"]
    nv_bl = nv_agg["nv_bl"]
    ext_bl = nv_agg["ext_bl"]
    nvdriver_ambiguous_blacklist = nv_agg["nvdriver_ambiguous_blacklist"]
    nvdriver_ambiguous_install = nv_agg["nvdriver_ambiguous_install"]
    has_blocking_install, has_unverified_install, nvdriver_has_confirmed_blocking = _finalize_target_agg(nv_agg)
    has_blacklist_rs = rs_agg["has_blacklist"]
    has_blocking_install_rs, has_unverified_install_rs, _ = _finalize_target_agg(rs_agg)
    if has_blocking_install:
        if nvdriver_has_confirmed_blocking:
            if not nv_agg["saw_uncertain_before_confirmed"] or nv_agg["uncertain_all_in_nvdriver"]:
                nv_bl = True
            else:
                ext_bl = True
                nvdriver_ambiguous_install = True
        else:
            ext_bl = True
    elif nvdriver_has_confirmed_blocking and nv_agg["saw_uncertain_before_confirmed"]:
        nvdriver_ambiguous_install = True

    for name in sorted(effective_modules_load):
        label, entry = effective_modules_load[name]
        parsed = _parse_modules_load_file(entry)
        files[f"{label}/modules-load.d/{name}"] = parsed
        if parsed["autoloads_nvidia_rs"]:
            auto = True

    bad_dir = any(s not in ("visible", "missing") for s in dir_states.values())
    bad_file = any(e["state"] != "readable" for e in files.values())
    ambiguous_blacklist_affects_nv_bl = nvdriver_ambiguous_blacklist and not nv_bl
    ambiguous_install_affects_nv_bl = nvdriver_ambiguous_install and not nv_bl
    half_applied = not (
        bad_dir or bad_file or ambiguous_blacklist_affects_nv_bl or ambiguous_install_affects_nv_bl
    ) and auto != nv_bl
    if bad_dir or bad_file or has_unverified_install or has_unverified_install_rs or has_ambiguous_eof:
        mode = "unverified"
    elif has_blocking_install_rs or has_blacklist_rs:
        # Conservatively report both hard install blocks and alias-only blacklists
        # for nvidia_rs; warnings and individual flags distinguish the two.
        mode = "nvidia_rs_blocked"
    elif half_applied:
        mode = "half_applied"
    elif auto and nv_bl:
        mode = "autoload"
    elif ext_bl:
        mode = "stock_blacklisted_external"
    elif opts:
        mode = "options_only"
    else:
        mode = "unconfigured"
    return {
        "mode": mode,
        "half_applied": half_applied,
        "has_blacklist_nvidia": has_blacklist,
        "has_blocking_install_override": has_blocking_install,
        "has_unverified_install_override": has_unverified_install,
        "has_blacklist_nvidia_rs": has_blacklist_rs,
        "has_blocking_install_nvidia_rs": has_blocking_install_rs,
        "has_unverified_install_nvidia_rs": has_unverified_install_rs,
        "blocks_nvidia_rs": has_blacklist_rs or has_blocking_install_rs,
        "has_ambiguous_eof_escape": has_ambiguous_eof,
        "blacklists_stock_nvidia": nv_bl or ext_bl,
        "autoloads_nvidia_rs": auto,
        "has_nvidia_rs_options": opts,
        "unreadable": bad_dir or bad_file,
        "search_roots": [label for label, _ in roots],
        "directories": dir_states,
        "files": files,
    }


def pci_devices(sys_root):
    entries, visibility = directory_entries(sys_root / "bus/pci/devices")
    devices = []
    unidentified = []
    for entry in entries:
        if not re.fullmatch(r"[0-9a-fA-F]{4,}:[0-9a-fA-F]{2}:[0-9a-fA-F]{2}\.[0-7]", entry.name):
            continue
        vendor = read_text(entry / "vendor")
        if vendor is None:
            unidentified.append(entry.name)
            continue
        if vendor != "0x10de":
            continue
        try:
            driver = (entry / "driver").readlink().name
        except FileNotFoundError:
            driver = "unbound"
        except OSError:
            driver = "unknown"
        pci_class = read_text(entry / "class")
        devices.append({
            "bdf": entry.name, "device": read_text(entry / "device"),
            "class": pci_class, "driver": driver,
            "display_or_accelerator": (pci_class.startswith(("0x03", "0x12"))
                                       if pci_class is not None else None),
            "boot_vga": read_text(entry / "boot_vga"),
            "iommu": pci_iommu_group(entry, sys_root),
        })
    return {"visibility": visibility, "nvidia_functions": devices,
            "unidentified_functions": unidentified,
            "identification_complete": visibility == "visible" and not unidentified}


def firmware_inventory(firmware_root, release):
    found = []
    visibility = {}
    suffix = re.compile(r"\.(?:bin|fw)(?:\.(?:xz|zst|gz))?$")

    def record(entry):
        if suffix.search(entry.name):
            found.append({
                "file": entry.relative_to(firmware_root).as_posix(),
                "state": file_state(entry),
            })

    # Kernel and desktop installer search these roots in this order. Reject
    # path components that could escape the supplied firmware directory.
    roots = [firmware_root / "updates", firmware_root]
    if release and release not in (".", "..", "updates") and Path(release).name == release:
        roots = [firmware_root / "updates" / release, roots[0],
                 firmware_root / release, roots[1]]
    for root in roots:
        for family in ("nvidia", "nvidia-rs", "nvdriver"):
            versions, state = directory_entries(root / family)
            visibility[(root / family).relative_to(firmware_root).as_posix()] = state
            for version in versions:
                # Regular metadata files are not firmware directories. If the
                # type cannot be determined, retain the directory visibility probe.
                try:
                    if version.is_file():
                        if family == "nvidia-rs" or version.name.startswith(("gsp_", "gsp-")):
                            record(version)
                        continue
                except OSError:
                    pass
                entries, state = directory_entries(version)
                visibility[version.relative_to(firmware_root).as_posix()] = state
                for entry in entries:
                    if family == "nvidia" and entry.name in ("gsp", "sec2"):
                        # linux-firmware chipset layout, e.g.
                        # nvidia/ga102/gsp/gsp-535.113.01.bin. Also inventory
                        # the boot microcode emitted by extract_gsp_boot_ucode.py.
                        gsp_entries, state = directory_entries(entry)
                        visibility[entry.relative_to(firmware_root).as_posix()] = state
                        for firmware in gsp_entries:
                            if firmware.name.startswith((
                                "gsp-", "gsp_", "bootloader-", "booter_load-",
                                "booter_unload-", "scrubber-", "fmc-",
                            )):
                                record(firmware)
                    elif family == "nvidia-rs" or entry.name.startswith(("gsp_", "gsp-")):
                        record(entry)
    return {"visibility": visibility, "files": found,
            "note": "Inventory only; firmware ABI and per-GPU compatibility are not verified."}


def cargo_command_available(name):
    try:
        fallback = Path.home() / ".cargo/bin" / name
        return fallback.is_file() and os.access(fallback, os.X_OK)
    except (OSError, RuntimeError):
        return False


def rust_fallback_available():
    return cargo_command_available("rustc")


def rust_override_state():
    """Inspect command presence only; never evaluate shell or Make expressions."""
    override = os.environ.get("RUSTC")
    if override is None:
        return "unset"
    if not override.strip():
        return "invalid"
    # Current Makefile quotes RUSTC as a single executable pathname.
    # Never execute it; defer Make expansions and shell-sensitive syntax.
    if re.search(r"[$`;&|<>*?~(){}\[\]\n\r]", override):
        return "unverified"
    try:
        return "present" if shutil.which(override) else "invalid"
    except (OSError, ValueError):
        return "unverified"


def select_kernel_output(release, explicit=None, environ=None):
    """Mirror utils.mk: ?= preserves empty values; if/or skip empty values."""
    env = os.environ if environ is None else environ
    if explicit is not None:
        selected = explicit
    elif "KERNEL_OUTPUT" in env:
        selected = env["KERNEL_OUTPUT"]
    elif env.get("SYSOUT"):
        selected = env["SYSOUT"]
    elif "KERNEL_SOURCES" in env:
        selected = env["KERNEL_SOURCES"]
    else:
        selected = env.get("KDIR") or env.get("SYSSRC") or f"/lib/modules/{release}/build"
    return Path(selected) if selected else None


def collect(release, output, sys_root=Path("/sys"),
            firmware_root=Path("/lib/firmware"), which=None,
            etc_root=Path("/etc"), policy_roots=None):
    use_default_which = which is None
    if use_default_which:
        which = shutil.which
    files = {name: (file_state(output / name) if output is not None else "unverified") for name in (
        "Makefile", ".config", "include/config/auto.conf",
        "include/generated/autoconf.h", "include/config/kernel.release", "Module.symvers",
    )}
    config, config_source, invalid_flags, conflicting_flags, config_states, flag_basis, source_flags = kernel_config(output) if output is not None else ({}, None, [], [], {}, "unverified", {})
    configured_release = read_text(output / "include/config/kernel.release") if output is not None else None
    tools = {name: bool(which(name)) for name in TOOLS}
    # Match the project's build/inspection fallbacks without executing tools.
    fallback_tools = {
        "rustc": rust_fallback_available(),
        "modinfo": bool(shutil.which("modinfo", path="/usr/sbin:/sbin")) if (use_default_which or which is shutil.which) else False,
    }
    rust_state = rust_override_state()
    overrides = {"rustc": rust_state == "present"}
    missing = []
    warnings = []
    for name, state in config_states.items():
        if state not in ("parsed", "missing"):
            warnings.append(f"Kernel configuration {name}: {state}; unverified")
    if flag_basis == "source_only":
        warnings.append("Source configuration only; prepared kernel flags unverified")
    for flag in conflicting_flags:
        warnings.append(f"Kernel flag {flag} differs between source and prepared configuration; unverified")
    for flag in invalid_flags:
        warnings.append(f"Kernel flag {flag} malformed or duplicated; unverified")
    if output is None:
        missing.append("Selected kernel output is explicitly empty")
    else:
        for name in ("Makefile", "include/config/auto.conf", "include/generated/autoconf.h"):
            if files[name] != "readable":
                missing.append(f"Kernel build file {name}: {files[name]}")
    if configured_release is not None and configured_release != release:
        missing.append("Prepared kernel release differs from requested release")
    if config.get("CONFIG_MODULES") == "n":
        missing.append("Target kernel explicitly has CONFIG_MODULES disabled")
    if config.get("CONFIG_MODVERSIONS") == "y" and files["Module.symvers"] != "readable":
        missing.append("CONFIG_MODVERSIONS enabled but Module.symvers is not readable")
    elif files["Module.symvers"] != "readable":
        warnings.append("Module.symvers not readable; verify external-module symbol availability")
    if config_source is None:
        warnings.append("Kernel configuration not readable; mitigation/compiler detection unverified")
    for name in ("make", "modinfo"):
        if not (tools[name] or fallback_tools.get(name, False)):
            missing.append(f"Required build/inspection command not found: {name}")
    # GNU make's RUSTC ?= preserves an explicitly defined value, even
    # an empty one. A usable default cannot repair an invalid override.
    if "RUSTC" in os.environ:
        if rust_state == "invalid":
            missing.append("Configured RUSTC override is not an executable command")
        elif rust_state == "unverified":
            warnings.append("Configured RUSTC override requires manual command validation")
    elif not (tools["rustc"] or fallback_tools["rustc"]):
        # utils.mk tries rustup before looking for a standalone compiler.
        # Its presence is not proof of a configured toolchain; never invoke it.
        if which("rustup") or cargo_command_available("rustup"):
            warnings.append("rustc availability unverified; rustup may resolve the compiler")
        else:
            missing.append("Required build/inspection command not found: rustc")
    if config.get("CONFIG_CC_IS_CLANG") == "y" and not tools["clang"]:
        warnings.append("Target kernel uses Clang; ensure LLVM toolchain or explicit compiler overrides")
    sb = secure_boot(sys_root)
    if sb["state"] == "enabled":
        warnings.append("Secure Boot enabled; verify signing key and enrollment before installation")
    elif sb["state"] == "unknown":
        warnings.append("Secure Boot state unknown; check before loading modules")
    if config.get("CONFIG_MODULE_SIG_FORCE") == "y":
        warnings.append("Target kernel enforces module signatures")
    pci = pci_devices(sys_root)
    if any(d["driver"] == "nvidia" for d in pci["nvidia_functions"]):
        warnings.append("Stock NVIDIA owns PCI functions; assess active desktop/workloads before replacement")
    if not pci["identification_complete"]:
        warnings.append("PCI enumeration incomplete; GPU ownership unverified")
    vfio = vfio_status(sys_root)
    if pci["nvidia_functions"]:
        if vfio["iommu_groups_visibility"] != "visible":
            warnings.append("IOMMU groups are not visible; VFIO VM testing is unavailable")
        elif not vfio["iommu_group_count"]:
            warnings.append("IOMMU groups directory is empty; VFIO VM testing is unavailable")
    for dev in pci["nvidia_functions"]:
        iommu = dev["iommu"]
        if dev["display_or_accelerator"] is not True:
            continue
        if iommu["isolated_nvidia_only"] is False:
            warnings.append(
                f"NVIDIA GPU {dev['bdf']} shares IOMMU group {iommu['group']} "
                "with non-NVIDIA devices; VFIO passthrough requires group isolation"
            )
        elif iommu["visibility"] != "visible" or iommu["isolated_nvidia_only"] is None:
            warnings.append(
                f"NVIDIA GPU {dev['bdf']} IOMMU group isolation could not be verified"
            )
    policy = boot_policy(etc_root, policy_roots=policy_roots)
    if policy["unreadable"]:
        warnings.append("Boot/modprobe policy could not be completely read; conflict check is unverified")
    if policy["has_ambiguous_eof_escape"]:
        warnings.append(
            "Modprobe policy contains version-dependent trailing backslash at EOF; "
            "conflict check is unverified"
        )
    if policy["half_applied"]:
        warnings.append(
            "Effective modprobe.d/nvdriver.conf and modules-load.d configuration "
            "disagree (half-applied autoload/trial config)"
        )
    if policy["has_blocking_install_override"]:
        warnings.append(
            "Blocking install override for nvidia found in modprobe.d; "
            "GRUB/initramfs stock fallback is unverified and may fail until removed and initramfs rebuilt"
        )
    if policy["has_blacklist_nvidia"]:
        warnings.append(
            "Plain blacklist directive for nvidia found in modprobe.d "
            "(suppresses alias autoload); GRUB/initramfs stock fallback is unverified"
        )
    if policy["has_unverified_install_override"]:
        warnings.append(
            "Unverified install override for nvidia found in modprobe.d "
            "(command not evaluated or disclosed); GRUB/initramfs stock fallback is unverified"
        )
    if policy["has_blocking_install_nvidia_rs"]:
        warnings.append(
            "Blocking install override matching nvidia_rs found in modprobe.d; "
            "nvidia_rs will fail to load via modprobe until removed"
        )
    if policy["has_blacklist_nvidia_rs"]:
        warnings.append(
            "Plain blacklist directive for nvidia_rs found in modprobe.d "
            "(suppresses alias autoload for nvidia_rs)"
        )
    if policy["has_unverified_install_nvidia_rs"]:
        warnings.append(
            "Unverified install override matching nvidia_rs found in modprobe.d; "
            "nvidia_rs load behavior is unverified"
        )
    firmware = firmware_inventory(firmware_root, release)
    if any(state in ("inaccessible", "unavailable")
           for state in firmware["visibility"].values()):
        warnings.append("Firmware inventory incomplete; some directories could not be read")
    return {
        "schema": 1, "running_kernel": platform.release(), "target_kernel": release,
        "host_architecture": platform.machine(),
        "kernel_build": {"files": files, "configured_release": configured_release,
                         "config_source": config_source, "invalid_flags": invalid_flags, "conflicting_flags": conflicting_flags,
                         "config_states": config_states, "flag_basis": flag_basis,
                         "source_flags": {flag: source_flags.get(flag) for flag in KERNEL_FLAGS},
                         "flags": {flag: config.get(flag) for flag in KERNEL_FLAGS}},
        "commands_on_path": tools, "command_fallbacks": fallback_tools,
        "command_overrides": overrides,
        "rustc_override_configured": "RUSTC" in os.environ,
        "rustc_override_state": rust_state,
        "secure_boot": sb,
        "runtime_lockdown": read_text(sys_root / "kernel/security/lockdown"),
        "runtime_signature_enforcement": read_text(sys_root / "module/module/parameters/sig_enforce"),
        "pci": pci, "vfio": vfio, "boot_policy": policy, "firmware": firmware,
        "observed_build_blockers": missing, "warnings": warnings,
        "scope": "Advisory checks only; no build, module load, GPU operations or compatibility verdict. Command presence is not toolchain validation.",
    }


def format_summary(report):
    lines = []
    target = report.get("target_kernel", "unknown")
    running = report.get("running_kernel", "unknown")
    arch = report.get("host_architecture", "unknown")
    lines.append(f"Kernel: running={running} target={target} arch={arch}")

    sb = report.get("secure_boot", {})
    lines.append(f"Secure Boot: {sb.get('state', 'unknown')}")

    vfio = report.get("vfio", {})
    grp_count = vfio.get("iommu_group_count")
    grp_text = str(grp_count) if grp_count is not None else vfio.get("iommu_groups_visibility", "unknown")
    vfio_drv = vfio.get("vfio_pci_driver_loaded")
    vfio_drv_text = "loaded" if vfio_drv is True else ("not loaded" if vfio_drv is False else "unknown")
    lines.append(f"VFIO/IOMMU: groups={grp_text} vfio-pci={vfio_drv_text}")

    pci = report.get("pci", {})
    funcs = pci.get("nvidia_functions", [])
    lines.append(f"NVIDIA PCI Functions ({len(funcs)}):")
    for dev in funcs:
        iommu = dev.get("iommu", {})
        group = iommu.get("group")
        iso = iommu.get("isolated_nvidia_only")
        if group is None:
            iommu_text = f"iommu={iommu.get('visibility', 'unknown')}"
        elif iso is True:
            iommu_text = f"iommu_group={group} (nvidia-only)"
        elif iso is False:
            siblings = ",".join(iommu.get("non_nvidia_siblings", []))
            iommu_text = f"iommu_group={group} (shared with {siblings})"
        else:
            iommu_text = f"iommu_group={group} (isolation unverified)"
        lines.append(
            f"  - {dev.get('bdf', '?')} device={dev.get('device') or '?'} "
            f"driver={dev.get('driver', '?')} {iommu_text}"
        )

    policy = report.get("boot_policy", {})
    lines.append(
        f"Boot Policy: mode={policy.get('mode', 'unknown')} "
        f"blacklists_stock={policy.get('blacklists_stock_nvidia', False)} "
        f"autoloads_nvidia_rs={policy.get('autoloads_nvidia_rs', False)}"
    )

    fw = report.get("firmware", {})
    lines.append(f"Firmware: {len(fw.get('files', []))} inventoried file(s)")

    blockers = report.get("observed_build_blockers", [])
    lines.append(f"Observed Build Blockers ({len(blockers)}):")
    for item in blockers:
        lines.append(f"  - {item}")

    warnings = report.get("warnings", [])
    lines.append(f"Warnings ({len(warnings)}):")
    for item in warnings:
        lines.append(f"  - {item}")

    if "scope" in report:
        lines.append(f"Scope: {report['scope']}")
    return "\n".join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kernel-release", default=os.environ.get("KERNEL_UNAME", platform.release()))
    parser.add_argument("--kernel-output",
                        help="Prepared kernel build tree; defaults to Makefile-style environment or /lib/modules/<release>/build")
    parser.add_argument("--summary", action="store_true",
                        help="Print a human-readable summary instead of JSON")
    args = parser.parse_args(argv)
    output = select_kernel_output(args.kernel_release, args.kernel_output)
    report = collect(args.kernel_release, output)
    if args.summary:
        print(format_summary(report))
    else:
        print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
