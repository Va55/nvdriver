#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Read-only, redacted field-report collector building on install_preflight.py.

Never opens /dev/nvidia*, invokes nvidia-smi/CUDA, runs sudo, or writes system files.
Outputs paste-ready Markdown (matching .github/ISSUE_TEMPLATE/bug_report.yml) or JSON.
"""
from __future__ import annotations

import argparse
import ipaddress
import json
import os
from pathlib import Path
import platform
import pwd
import re
import socket
import stat
import subprocess
import sys
from typing import Any, Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))
import install_preflight as preflight  # noqa: E402
import nvdriver_status as telemetry

SCHEMA_VERSION = 1
MAX_PARAM_BYTES = 1024
DEFAULT_DMESG_LINES = 80
DEFAULT_USR_SRC_ROOT = Path("/usr/src")
MAX_DKMS_ENTRIES = 64
_INSTALL_SH_UNIT_NAMES = ("nvdriver-devnodes.service", "nvdriver-tune.service")
_DKMS_SBIN_CANDIDATES = (Path("/usr/sbin/dkms"), Path("/sbin/dkms"))
DEFAULT_LIB_DIRS = (
    Path("/usr/lib/x86_64-linux-gnu"),
    Path("/usr/lib/aarch64-linux-gnu"),
    Path("/usr/lib64"),
    Path("/usr/lib"),
    Path("/usr/local/lib"),
)
# Duplicated from tools/vm/run_vfio_guest.py (AGENTS.md §4): avoids importing the 3,200-line VM runner here.
_GIT_LOCAL_ENV = (
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
)
_DMESG_FILTER_RE = re.compile(r"nvidia_rs|nv_rs|NVRM|\bXid\b|vfio-pci", re.IGNORECASE)
# The boot command line names disks by serial, volume groups by host (fedora_<host>) and network settings.
_DMESG_DROP_RE = re.compile(r"command line", re.IGNORECASE)
_LIBCUDA_VER_RE = re.compile(r"^libcuda\.so\.(\d+(?:\.\d+)+)$")
# Matches DKMS 3.x ("nvdriver/0.4.0, ...") and 2.x ("nvdriver, 0.4.0, ...") status records.
_DKMS_RECORD_RE = re.compile(r"^nvdriver(?:/|,\s*)[^,:\s]+(?:,\s*[^,:\s]+)*:\s*\S")
_UUID_RE = re.compile(
    r"\b(?:(GPU|MIG)-)?(?:[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}|[0-9a-fA-F]{32})\b"
)
_SERIAL_RE = re.compile(r"(serial(?:[ _-]?(?:number|num|no))?[\"']?\s*[:=#]?\s*[\"']?)([A-Za-z0-9-]*\d[A-Za-z0-9-]*)", re.IGNORECASE)
_DISK_ID_RE = re.compile(r"(/dev/disk/by-[a-z]+/)[^\s'\",;)\]]+")
_HOME_PATH_RE = re.compile(r"(/(?:home|Users|run/media)/)[^/\s'\":,;)\]]+")
_MAC_RE = re.compile(r"\b(?:(?:[0-9a-fA-F]{2}:){5}|(?:[0-9a-fA-F]{2}-){5})[0-9a-fA-F]{2}\b")
_IPV4_OCTET = r"(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)"
_IPV4_ADDR = rf"(?:{_IPV4_OCTET}\.){{3}}{_IPV4_OCTET}"
_IPV4_RE = re.compile(rf"(?<![0-9.]){_IPV4_ADDR}(?![0-9.])")
_IPV4_FULL_RE = re.compile(rf"^{_IPV4_ADDR}$")
_HEX_GROUP_RE = re.compile(r"^[0-9a-fA-F]{1,4}$")
_UNDERSCORE_HEX_SUFFIX_RE = re.compile(r"_[0-9a-fA-F]{1,4}$")
_IPV6_CANDIDATE_RE = re.compile(r"[0-9A-Za-z_.:]+(?:%[A-Za-z0-9._-]+)?")
# A release can look like an IPv4 address (6.12.0.1), so only names are taken out of these.
_RELEASE_KEYS = frozenset({"running_kernel", "target_kernel", "configured_release"})
_PRESERVED_KEYS = frozenset({
    "schema",
    "redacted",
    "status",
    "visibility",
    "usr_src_visibility",
    "parameters_visibility",
    "truncated",
    "source_trees_truncated",
    "install_sh_units",
    "install_sh_units_visibility",
    "mixed_install_warning",
    "host_architecture",
    "id",
    "version_id",
    "commit_short",
    "initstate",
    "driver",
    "flags",
    "source_flags",
    "libcuda_versions",
    "bdf",
    "device",
    "state",
    "mode",
    "safety",
    "scope",
})
_DEFAULT_REPO_ROOT = Path(__file__).resolve().parents[1]
_TELEMETRY_LABELS = {
    "current_link_speed": "PCIe link speed",
    "current_link_width": "PCIe link width",
    "vram_client_used": "Client VRAM used",
    "vram_usable": "Usable VRAM",
    "vram_reserved": "Reserved VRAM",
    "vram_largest_free": "Largest free VRAM extent",
    "hbm2": "HBM2 temperature",
}


def _isolated_git_env(
    environ: dict[str, str] | None = None,
    *,
    repo_root: Path | None = None,
) -> dict[str, str]:
    env = dict(os.environ if environ is None else environ)
    for var in _GIT_LOCAL_ENV:
        env.pop(var, None)
    env["LC_ALL"] = "C"
    env["GIT_OPTIONAL_LOCKS"] = "0"
    if repo_root is not None:
        env["GIT_CEILING_DIRECTORIES"] = str(repo_root.resolve().parent)
    return env


def _read_regular_bounded(
    path: Path,
    max_bytes: int = MAX_PARAM_BYTES,
    *,
    follow_symlinks: bool = False,
) -> str | None:
    flags = os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC
    if not follow_symlinks and hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    try:
        fd = os.open(path, flags)
    except OSError:
        return None
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            return None
        target = max_bytes + 1
        chunks: list[bytes] = []
        total = 0
        while total < target:
            chunk = os.read(fd, target - total)
            if not chunk:
                break
            chunks.append(chunk)
            total += len(chunk)
    except OSError:
        return None
    finally:
        os.close(fd)
    raw = b"".join(chunks)
    truncated = len(raw) > max_bytes
    text = raw[:max_bytes].decode("utf-8", errors="replace").strip()
    return f"{text}…<truncated>" if truncated else text


def parse_os_release(etc_root: Path = Path("/etc")) -> dict[str, str | None]:
    raw = _read_regular_bounded(etc_root / "os-release", max_bytes=8192, follow_symlinks=True)
    if not raw:
        raw = _read_regular_bounded(etc_root.parent / "usr/lib/os-release", max_bytes=8192, follow_symlinks=True)
    parsed: dict[str, str] = {}
    if raw:
        for line in raw.splitlines():
            stripped = line.strip()
            if not stripped or stripped.startswith("#") or "=" not in stripped:
                continue
            key, val = stripped.split("=", 1)
            val = val.strip()
            if len(val) >= 2 and val[0] == val[-1] and val[0] in ('"', "'"):
                val = val[1:-1]
            parsed[key.strip()] = val
    return {
        "pretty_name": parsed.get("PRETTY_NAME"),
        "id": parsed.get("ID"),
        "version_id": parsed.get("VERSION_ID"),
    }


def collect_git_info(
    repo_root: Path,
    *,
    run_cmd: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
    timeout_s: float = 5.0,
) -> dict[str, Any]:
    info: dict[str, Any] = {
        "commit_short": None,
        "branch": None,
        "dirty": None,
        "status": "ok",
    }
    env = _isolated_git_env(repo_root=repo_root)
    git_prefix = ["git", "--no-optional-locks", "-c", "core.fsmonitor=false", "-C", str(repo_root)]
    try:
        sha_proc = run_cmd(
            [*git_prefix, "rev-parse", "--short", "HEAD"],
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            errors="replace",
            timeout=timeout_s,
            check=False,
        )
        if sha_proc.returncode != 0:
            info["status"] = "unavailable"
            return info
        info["commit_short"] = sha_proc.stdout.strip() or None

        br_proc = run_cmd(
            [*git_prefix, "branch", "--show-current"],
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            errors="replace",
            timeout=timeout_s,
            check=False,
        )
        if br_proc.returncode == 0:
            info["branch"] = br_proc.stdout.strip() or "detached"
        else:
            info["status"] = "partial"

        st_proc = run_cmd(
            [*git_prefix, "status", "--porcelain"],
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            errors="replace",
            timeout=timeout_s,
            check=False,
        )
        if st_proc.returncode == 0:
            info["dirty"] = bool(st_proc.stdout.strip())
        else:
            info["status"] = "partial"
    except FileNotFoundError:
        info["status"] = "git_missing"
    except subprocess.TimeoutExpired:
        info["status"] = "timeout"
    except OSError:
        info["status"] = "unavailable"
    return info


def collect_loaded_modules(sys_root: Path = Path("/sys")) -> dict[str, Any]:
    mod_root = sys_root / "module"
    entries, visibility = preflight.directory_entries(mod_root)
    modules: dict[str, dict[str, Any]] = {}
    if visibility != "visible":
        return {"visibility": visibility, "modules": modules}
    for entry in entries:
        if entry.name != "nvidia_rs" and not entry.name.startswith("nvidia_rs_"):
            continue
        params: dict[str, str] = {}
        param_entries, param_vis = preflight.directory_entries(entry / "parameters")
        if param_vis == "visible":
            for pentry in param_entries:
                val = _read_regular_bounded(pentry, follow_symlinks=False)
                if val is not None:
                    params[pentry.name] = val
        modules[entry.name] = {
            "initstate": _read_regular_bounded(entry / "initstate", follow_symlinks=False),
            "version": _read_regular_bounded(entry / "version", follow_symlinks=False),
            "srcversion": _read_regular_bounded(entry / "srcversion", follow_symlinks=False),
            "parameters": params,
            "parameters_visibility": param_vis,
        }
    return {"visibility": visibility, "modules": modules}


def collect_userspace_versions(lib_dirs: tuple[Path, ...] = DEFAULT_LIB_DIRS) -> dict[str, Any]:
    versions: set[str] = set()
    visibility: dict[str, str] = {}
    search_dirs = dict.fromkeys(
        d for directory in lib_dirs for d in (directory, directory / "nvidia" / "current")
    )
    for directory in search_dirs:
        entries, vis = preflight.directory_entries(directory)
        visibility[str(directory)] = vis
        if vis != "visible":
            continue
        for entry in entries:
            match = _LIBCUDA_VER_RE.match(entry.name)
            if not match:
                continue
            try:
                if not stat.S_ISREG(entry.stat().st_mode):
                    continue
            except OSError:
                continue
            versions.add(match.group(1))
    return {"libcuda_versions": sorted(versions), "visibility": visibility}


def collect_dmesg_excerpt(
    *,
    max_lines: int = DEFAULT_DMESG_LINES,
    run_cmd: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
    timeout_s: float = 5.0,
) -> dict[str, Any]:
    if max_lines <= 0:
        return {"status": "disabled", "lines": []}
    try:
        proc = run_cmd(
            ["dmesg", "--notime"],
            env={**os.environ, "LC_ALL": "C"},
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            errors="replace",
            timeout=timeout_s,
            check=False,
        )
    except FileNotFoundError:
        return {"status": "dmesg_missing", "lines": []}
    except PermissionError:
        return {"status": "permission_denied", "lines": []}
    except subprocess.TimeoutExpired:
        return {"status": "timeout", "lines": []}
    except OSError:
        return {"status": "unavailable", "lines": []}
    if proc.returncode != 0:
        stderr_lower = (proc.stderr or "").lower()
        status = "permission_denied" if "permission" in stderr_lower or "not permitted" in stderr_lower else "error"
        return {"status": status, "lines": []}
    matched = [
        line
        for line in proc.stdout.splitlines()
        if _DMESG_FILTER_RE.search(line) and not _DMESG_DROP_RE.search(line)
    ]
    return {"status": "ok", "lines": matched[-max_lines:]}


def collect_dkms_status(
    *,
    usr_src_root: Path = DEFAULT_USR_SRC_ROOT,
    etc_root: Path = Path("/etc"),
    which: Callable[[str], str | None] = preflight.shutil.which,
    run_cmd: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
    timeout_s: float = 5.0,
    max_entries: int = MAX_DKMS_ENTRIES,
    dkms_sbin_candidates: tuple[Path, ...] | None = None,
) -> dict[str, Any]:
    """Read-only DKMS status and /usr/src/nvdriver-* discovery; never uses sudo."""
    limit = max(0, max_entries)
    src_entries, usr_src_vis = preflight.directory_entries(usr_src_root)
    all_source_trees: list[str] = []
    src_inaccessible = False
    src_unavailable = False
    if usr_src_vis == "visible":
        for entry in src_entries:
            if not entry.name.startswith("nvdriver-"):
                continue
            try:
                mode = entry.lstat().st_mode
            except (FileNotFoundError, NotADirectoryError):
                continue
            except PermissionError:
                src_inaccessible = True
                continue
            except OSError:
                src_unavailable = True
                continue
            if stat.S_ISDIR(mode):
                all_source_trees.append(entry.name)
        if src_unavailable:
            usr_src_vis = "unavailable"
        elif src_inaccessible:
            usr_src_vis = "inaccessible"
    source_trees = all_source_trees[:limit]
    source_trees_truncated = len(all_source_trees) > limit

    # install.sh writes non-empty regular unit files; ignore directories, FIFOs,
    # 0-byte masks, and symlinks (including /dev/null masks) without following them.
    install_sh_units: list[str] = []
    units_dir = etc_root / "systemd/system"
    unit_states: list[str] = []
    for name in _INSTALL_SH_UNIT_NAMES:
        try:
            st = (units_dir / name).lstat()
        except (FileNotFoundError, NotADirectoryError):
            unit_states.append("missing")
        except PermissionError:
            unit_states.append("inaccessible")
        except OSError:
            unit_states.append("unavailable")
        else:
            if stat.S_ISREG(st.st_mode) and st.st_size > 0:
                unit_states.append("visible")
                install_sh_units.append(name)
            else:
                unit_states.append("missing")
    if "unavailable" in unit_states:
        install_sh_units_vis = "unavailable"
    elif "inaccessible" in unit_states:
        install_sh_units_vis = "inaccessible"
    elif "visible" in unit_states:
        install_sh_units_vis = "visible"
    else:
        install_sh_units_vis = "missing"

    status = "not_installed"
    entries: list[str] = []
    truncated = False
    dkms_bin = which("dkms")
    if not dkms_bin and (dkms_sbin_candidates is not None or which is preflight.shutil.which):
        candidates = _DKMS_SBIN_CANDIDATES if dkms_sbin_candidates is None else dkms_sbin_candidates
        fallback_perm_denied = False
        fallback_unavailable = False
        for cand in candidates:
            try:
                mode = cand.stat().st_mode
            except (FileNotFoundError, NotADirectoryError):
                continue
            except PermissionError:
                fallback_perm_denied = True
                continue
            except OSError:
                fallback_unavailable = True
                continue
            if not stat.S_ISREG(mode):
                continue
            if os.access(cand, os.X_OK):
                dkms_bin = str(cand)
                break
            fallback_perm_denied = True
        if not dkms_bin:
            if fallback_perm_denied:
                status = "permission_denied"
            elif fallback_unavailable:
                status = "unavailable"
    if dkms_bin:
        try:
            proc = run_cmd(
                [dkms_bin, "status", "-m", "nvdriver"],
                env={**os.environ, "LC_ALL": "C"},
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                errors="replace",
                timeout=timeout_s,
                check=False,
            )
        except FileNotFoundError:
            status = "not_installed"
        except PermissionError:
            status = "permission_denied"
        except subprocess.TimeoutExpired:
            status = "timeout"
        except OSError:
            status = "unavailable"
        else:
            if proc.returncode != 0:
                status = "error"
            else:
                all_entries = [
                    stripped
                    for line in (proc.stdout or "").splitlines()
                    if (stripped := line.strip()) and _DKMS_RECORD_RE.match(stripped)
                ]
                if not all_entries:
                    status = "empty"
                else:
                    status = "ok"
                    entries = all_entries[:limit]
                    truncated = len(all_entries) > limit

    has_dkms = bool(status == "ok" or all_source_trees)
    mixed_install_warning = (
        "DKMS artifacts and install.sh systemd units are both present; check for a mixed DKMS and install.sh install."
        if has_dkms and install_sh_units
        else None
    )
    return {
        "status": status,
        "entries": entries,
        "truncated": truncated,
        "source_trees": source_trees,
        "source_trees_truncated": source_trees_truncated,
        "usr_src_visibility": usr_src_vis,
        "install_sh_units": install_sh_units,
        "install_sh_units_visibility": install_sh_units_vis,
        "mixed_install_warning": mixed_install_warning,
    }


def _hostname_tokens(hostname: str | tuple[str, ...] | None) -> tuple[str, ...]:
    if not hostname:
        return ()
    raw_names = (hostname,) if isinstance(hostname, str) else hostname
    tokens: list[str] = []
    seen_lower: set[str] = set()
    for name in raw_names:
        if not name:
            continue
        for candidate in (name, name.split(".", 1)[0]):
            if len(candidate) >= 2 and candidate.lower() not in seen_lower:
                seen_lower.add(candidate.lower())
                tokens.append(candidate)
    tokens.sort(key=len, reverse=True)
    return tuple(tokens)


def _user_names() -> tuple[str, ...]:
    names = {os.environ.get(var) for var in ("USER", "LOGNAME", "SUDO_USER")}
    try:
        names.add(pwd.getpwuid(os.getuid()).pw_name)
    except KeyError:
        pass
    return tuple(sorted(name for name in names if name and len(name) >= 2 and name != "root"))


def _redact_names(text: str, hostname: str | tuple[str, ...] | None, users: tuple[str, ...]) -> str:
    # "-" and "_" delimit a name too: fedora_<host>, <host>-gpu.conf.
    names = [(token, "<HOST>") for token in _hostname_tokens(hostname)] + [(user, "<USER>") for user in users]
    for name, placeholder in sorted(names, key=lambda item: -len(item[0])):
        text = re.sub(
            rf"(?<![A-Za-z0-9<]){re.escape(name)}(?![A-Za-z0-9>])", placeholder, text, flags=re.IGNORECASE
        )
    return text


def _replace_uuid(match: re.Match[str]) -> str:
    prefix = match.group(1)
    return f"{prefix}-<REDACTED>" if prefix else "<UUID>"


def _is_ipv6_separator(part: str) -> bool:
    return (
        part != ""
        and "." not in part
        and not _HEX_GROUP_RE.fullmatch(part)
        and not _IPV4_FULL_RE.fullmatch(part)
        and not _UNDERSCORE_HEX_SUFFIX_RE.search(part)
    )


def _redact_ipv6_segment(segment: str, zone: str = "") -> str | None:
    parts = segment.split(":")
    if len(parts) < 2:
        return None
    start = 0
    end = len(parts)
    # Strip non-hex leading labels (e.g. iface:, src:, peer:, x:) without crossing :: or
    # underscore-joined hex prefixes like host_2001:db8::1.
    while (
        end - start > 2
        and parts[start + 1] != ""
        and not _HEX_GROUP_RE.fullmatch(parts[start])
        and not _UNDERSCORE_HEX_SUFFIX_RE.search(parts[start])
    ):
        start += 1

    # Strip trailing non-address labels (or :port after an IPv4 tail or full 8-group IPv6)
    # when no zone ID is attached.
    if not zone:
        while end - start > 2:
            last = parts[end - 1]
            is_digits = last.isascii() and last.isdigit()
            if last == "" and parts[end - 2] != "":
                end -= 1
            elif is_digits and (
                _IPV4_FULL_RE.fullmatch(parts[end - 2])
                or (end - start == 9 and "" not in parts[start:end])
            ):
                end -= 1
            elif last != "" and "." not in last and not _HEX_GROUP_RE.fullmatch(last):
                end -= 1
            else:
                break

    candidate = ":".join(parts[start:end])
    if candidate == "::":
        return None
    try:
        ipaddress.IPv6Address(f"{candidate}{zone}")
    except ValueError:
        return None
    prefix = f"{':'.join(parts[:start])}:" if start > 0 else ""
    suffix = f":{':'.join(parts[end:])}" if end < len(parts) else ""
    return f"{prefix}<IP>{suffix}"


def _redact_ipv6_token(match: re.Match[str]) -> str:
    token = match.group(0)
    if ":" not in token:
        return token
    trimmed = token.rstrip(".")
    suffix = "." * (len(token) - len(trimmed))
    if "%" in trimmed:
        addr_part, zone_part = trimmed.split("%", 1)
        if not zone_part:
            return token
        zone = f"%{zone_part}"
    else:
        addr_part = trimmed
        zone = ""

    single = _redact_ipv6_segment(addr_part, zone)
    if single is not None:
        return f"{single}{suffix}"

    # Split colon-joined multi-address tokens across non-hex separator labels
    # without breaking :: tokens such as peer::1 or std::io.
    parts = addr_part.split(":")
    out_parts: list[str] = []
    chunk: list[str] = []
    changed = False

    def flush_chunk(segment_zone: str = "") -> None:
        nonlocal changed
        if not chunk:
            return
        redacted = _redact_ipv6_segment(":".join(chunk), segment_zone)
        if redacted is not None:
            out_parts.append(redacted)
            changed = True
        else:
            out_parts.extend(chunk)
        chunk.clear()

    for idx, part in enumerate(parts):
        adjacent_empty = (idx > 0 and parts[idx - 1] == "") or (
            idx + 1 < len(parts) and parts[idx + 1] == ""
        )
        if not adjacent_empty and _is_ipv6_separator(part):
            flush_chunk()
            out_parts.append(part)
        else:
            chunk.append(part)
    # Never drop a zone ID off a trailing malformed label such as fe80::1:foo%eth0.
    if zone and not chunk:
        return token
    flush_chunk(zone)
    if not changed:
        return token
    return f"{':'.join(out_parts)}{suffix}"


def redact_text(
    text: str,
    *,
    hostname: str | tuple[str, ...] | None = None,
    users: tuple[str, ...] = (),
) -> str:
    """Redact host and user names, home paths, IPv4/IPv6 and MAC addresses, UUIDs, and serial numbers."""
    out = _DISK_ID_RE.sub(r"\1<DISK>", text)
    out = _UUID_RE.sub(_replace_uuid, out)
    out = _SERIAL_RE.sub(r"\1<SERIAL>", out)
    out = _HOME_PATH_RE.sub(r"\1<USER>", out)
    # Match full IPv6 (e.g. 2001:db8:aa:bb:cc:dd:ee:ff) before standalone MAC substrings.
    out = _IPV6_CANDIDATE_RE.sub(_redact_ipv6_token, out)
    out = _MAC_RE.sub("<MAC>", out)
    out = _IPV4_RE.sub("<IP>", out)
    return _redact_names(out, hostname, users)


def _redact_obj(
    value: Any,
    *,
    hostname: str | tuple[str, ...] | None,
    users: tuple[str, ...] = (),
    key: str | None = None,
    parent_key: str | None = None,
    preserve: bool = False,
) -> Any:
    if isinstance(value, str):
        if preserve:
            return value
        if key in _RELEASE_KEYS:
            return _redact_names(value, hostname, users)
        return redact_text(value, hostname=hostname, users=users)
    if isinstance(value, list):
        return [
            _redact_obj(
                item,
                hostname=hostname,
                users=users,
                key=key,
                parent_key=parent_key,
                preserve=preserve,
            )
            for item in value
        ]
    if isinstance(value, dict):
        redact_keys = (
            (key == "files" and parent_key == "boot_policy")
            or (key == "visibility" and parent_key in ("firmware", "userspace"))
        )
        out: dict[Any, Any] = {}
        for k, v in value.items():
            new_k = redact_text(k, hostname=hostname, users=users) if (redact_keys and isinstance(k, str)) else k
            child_preserve = preserve or (isinstance(k, str) and k in _PRESERVED_KEYS)
            out[new_k] = _redact_obj(
                v,
                hostname=hostname,
                users=users,
                key=k if isinstance(k, str) else None,
                parent_key=key,
                preserve=child_preserve,
            )
        return out
    return value


def collect_report(
    *,
    repo_root: Path = _DEFAULT_REPO_ROOT,
    kernel_release: str | None = None,
    kernel_output: str | Path | None = None,
    sys_root: Path = Path("/sys"),
    firmware_root: Path = Path("/lib/firmware"),
    etc_root: Path = Path("/etc"),
    usr_src_root: Path = DEFAULT_USR_SRC_ROOT,
    policy_roots: Any = None,
    lib_dirs: tuple[Path, ...] = DEFAULT_LIB_DIRS,
    which: Callable[[str], str | None] = preflight.shutil.which,
    include_dmesg: bool = False,
    dmesg_lines: int = DEFAULT_DMESG_LINES,
    redact: bool = True,
    hostname: str | None = None,
    run_cmd: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
    telemetry_bdfs: tuple[str, ...] = (),
) -> dict[str, Any]:
    uname = platform.uname()
    release = kernel_release if kernel_release is not None else os.environ.get("KERNEL_UNAME", uname.release)
    output = preflight.select_kernel_output(release, explicit=kernel_output)
    preflight_data = preflight.collect(
        release,
        output,
        sys_root=sys_root,
        firmware_root=firmware_root,
        which=which,
        etc_root=etc_root,
        policy_roots=policy_roots,
    )
    if hostname is not None:
        host_tokens: str | tuple[str, ...] | None = hostname
    else:
        host_tokens = _hostname_tokens((socket.gethostname(), uname.node)) or None
    report: dict[str, Any] = {
        "schema": SCHEMA_VERSION,
        "redacted": redact,
        "os": parse_os_release(etc_root),
        "git": collect_git_info(repo_root, run_cmd=run_cmd),
        "userspace": collect_userspace_versions(lib_dirs),
        "loaded_modules": collect_loaded_modules(sys_root),
        "dkms": collect_dkms_status(
            usr_src_root=usr_src_root,
            etc_root=etc_root,
            which=which,
            run_cmd=run_cmd,
        ),
        "preflight": preflight_data,
        "dmesg": (
            collect_dmesg_excerpt(max_lines=dmesg_lines, run_cmd=run_cmd)
            if include_dmesg
            else {"status": "skipped", "lines": []}
        ),
        "safety": "Read-only collection; no /dev/nvidia* opens, no nvidia-smi/CUDA calls, no sudo.",
    }
    if redact:
        report = _redact_obj(report, hostname=host_tokens, users=_user_names())
        report["redacted"] = True
    if telemetry_bdfs:
        # The reader supplies validated BDFs, numbers and fixed sample metadata.
        # Preserve identifiers such as source and unit even if they match a host name.
        report["telemetry"] = [
            {"bdf": bdf, "samples": {
                **telemetry.observe_vram(bdf, sys_root),
                "hbm2": telemetry.observe_hbm2(bdf, sys_root),
                **telemetry.observe_pcie_link(bdf, sys_root),
            }}
            for bdf in dict.fromkeys(telemetry_bdfs)
        ]
    return report


def _longest_backtick_run(text: str) -> int:
    return max((len(m.group(0)) for m in re.finditer(r"`+", text)), default=0)


def _markdown_fence(text: str) -> str:
    return "`" * max(3, _longest_backtick_run(text) + 1)


def _markdown_code_span(text: str) -> str:
    text = re.sub(r"[\r\n]+", " ", text)
    delim = "`" * (_longest_backtick_run(text) + 1)
    if text.startswith("`") or text.endswith("`") or (text.startswith(" ") and text.endswith(" ")):
        return f"{delim} {text} {delim}"
    return f"{delim}{text}{delim}"


def format_markdown(report: dict[str, Any]) -> str:
    """Render report as Markdown aligned with .github/ISSUE_TEMPLATE/bug_report.yml."""
    pf = report["preflight"]
    os_info = report["os"]
    git_info = report["git"]
    mods = report["loaded_modules"]["modules"]
    kb = pf["kernel_build"]
    flags = kb.get("flags", {})
    modversions = flags.get("CONFIG_MODVERSIONS") or "unknown"
    userspace = report["userspace"]["libcuda_versions"]
    userspace_str = ", ".join(userspace) if userspace else "not found"
    commit_str = git_info.get("commit_short") or git_info.get("status", "unknown")
    if git_info.get("dirty"):
        commit_str = f"{commit_str} (dirty)"

    lines: list[str] = [
        "### GPU model & PCI ID",
        "",
    ]
    pci = pf["pci"]
    funcs = pci["nvidia_functions"]
    identification_complete = pci.get("identification_complete", False)
    if funcs:
        for dev in funcs:
            iommu = dev.get("iommu", {})
            grp = iommu.get("group")
            grp_str = f"iommu_group={grp}" if grp is not None else "iommu=unknown"
            lines.append(
                f"- `{dev.get('bdf', '?')}` device=`{dev.get('device') or '?'}` "
                f"driver=`{dev.get('driver') or 'unbound'}` ({grp_str})"
            )
    elif identification_complete:
        lines.append("- None detected")
    if not identification_complete:
        lines.append("- PCI identification incomplete; additional NVIDIA functions may be present.")

    distro = os_info.get("pretty_name") or os_info.get("id") or "unknown"
    running_kernel = pf.get("running_kernel", "unknown")
    target_kernel = pf.get("target_kernel", running_kernel)
    kernel_str = (
        f"`{running_kernel}`"
        if target_kernel == running_kernel
        else f"`{running_kernel}` (target `{target_kernel}`)"
    )
    lines.extend([
        "",
        "### Linux distro, kernel & CONFIG_MODVERSIONS",
        "",
        f"{distro}, kernel {kernel_str} (`{pf.get('host_architecture', 'unknown')}`), "
        f"`CONFIG_MODVERSIONS={modversions}`, Secure Boot `{pf['secure_boot'].get('state', 'unknown')}`",
        "",
        "### NVIDIA userspace version & nvdriver commit SHA",
        "",
        f"libcuda: `{userspace_str}`; nvdriver: `{commit_str}`",
        "",
        "### Module parameters & launch method",
        "",
    ])
    if mods:
        for mod_name, info in sorted(mods.items()):
            params = " ".join(f"{k}={v}" for k, v in sorted(info.get("parameters", {}).items()))
            lines.append(
                f"- `{mod_name}` (state=`{info.get('initstate') or 'unknown'}`): "
                f"{params or 'no readable parameters'}"
            )
    else:
        mod_vis = report["loaded_modules"].get("visibility")
        if mod_vis == "visible":
            lines.append("- `nvidia_rs` not loaded")
        else:
            lines.append(
                f"- `nvidia_rs` state unknown (`/sys/module` visibility: `{mod_vis or 'unknown'}`)"
            )

    dkms = report.get("dkms")
    if isinstance(dkms, dict):
        lines.extend(["", "### DKMS status", ""])
        dkms_status = dkms.get("status", "unknown")
        dkms_entries = dkms.get("entries") or []
        if dkms_status == "not_installed":
            lines.append("- `dkms`: not installed")
        elif dkms_status == "empty":
            lines.append("- `dkms`: no `nvdriver` entries registered")
        elif dkms_status == "ok" and dkms_entries:
            dkms_body = "\n".join(dkms_entries)
            dkms_fence = _markdown_fence(dkms_body)
            lines.append(f"{dkms_fence}text")
            lines.append(dkms_body)
            lines.append(dkms_fence)
        else:
            lines.append(f"- `dkms`: status `{dkms_status}`")
        if dkms.get("truncated"):
            lines.append("- _(output truncated)_")
        source_trees = dkms.get("source_trees") or []
        usr_src_vis = dkms.get("usr_src_visibility", "unknown")
        if source_trees:
            formatted_trees = ", ".join(_markdown_code_span(name) for name in source_trees)
            suffix = " _(truncated)_" if dkms.get("source_trees_truncated") else ""
            if usr_src_vis != "visible":
                suffix += f" _(visibility `{usr_src_vis}`)_"
            lines.append(f"- `/usr/src`: {formatted_trees}{suffix}")
        elif dkms.get("source_trees_truncated"):
            suffix = f" _(visibility `{usr_src_vis}`)_" if usr_src_vis != "visible" else ""
            lines.append(f"- `/usr/src`: _(truncated)_{suffix}")
        elif usr_src_vis != "visible":
            lines.append(f"- `/usr/src`: visibility `{usr_src_vis}`")
        warning = dkms.get("mixed_install_warning")
        if warning:
            lines.append(f"- **Warning:** {warning}")
        install_sh_units_vis = dkms.get("install_sh_units_visibility")
        if install_sh_units_vis and install_sh_units_vis not in ("visible", "missing"):
            lines.append(f"- `install.sh` units: visibility `{install_sh_units_vis}`")

    summary_text = preflight.format_summary(pf)
    summary_fence = _markdown_fence(summary_text)
    lines.extend([
        "",
        "### Preflight summary",
        "",
        f"{summary_fence}text",
        summary_text,
        summary_fence,
    ])

    if "telemetry" in report:
        lines.extend([
            "", "### Telemetry", "",
            "| PCI device | Reading | Value | State |",
            "| --- | --- | --- | --- |",
        ])
        for device in report["telemetry"]:
            for name, sample in device["samples"].items():
                value = "—" if sample["value"] is None else f"{sample['value']} {sample['unit']}"
                lines.append(f"| `{device['bdf']}` | {_TELEMETRY_LABELS[name]} | {value} | {sample['state']} |")

    dmesg = report["dmesg"]
    if dmesg["status"] not in ("skipped", "disabled"):
        lines.extend(["", "### Kernel log excerpt (dmesg)", ""])
        if dmesg["lines"]:
            dmesg_body = "\n".join(dmesg["lines"])
            dmesg_fence = _markdown_fence(dmesg_body)
            lines.append(f"{dmesg_fence}text")
            lines.append(dmesg_body)
            lines.append(dmesg_fence)
        else:
            lines.append(f"_No matching lines (status: `{dmesg['status']}`)._")

    lines.extend([
        "",
        f"_Redacted: `{report['redacted']}`. {report['safety']}_",
    ])
    return "\n".join(lines)


def _positive_int(raw: str) -> int:
    try:
        value = int(raw)
    except ValueError as exc:
        raise argparse.ArgumentTypeError(f"invalid integer: {raw!r}") from exc
    if value <= 0:
        raise argparse.ArgumentTypeError("must be > 0")
    return value


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo-root", type=Path, default=_DEFAULT_REPO_ROOT)
    parser.add_argument("--kernel-release", default=os.environ.get("KERNEL_UNAME", platform.release()))
    parser.add_argument("--kernel-output", help="Prepared kernel build tree")
    parser.add_argument("--include-dmesg", action="store_true", help="Include filtered dmesg excerpt")
    parser.add_argument(
        "--dmesg-lines",
        type=_positive_int,
        default=DEFAULT_DMESG_LINES,
        help=f"Maximum filtered dmesg lines to include (default: {DEFAULT_DMESG_LINES})",
    )
    parser.add_argument("--no-redact", action="store_true", help="Disable default privacy redaction")
    parser.add_argument("--telemetry", metavar="BDF", action="append", default=[],
                        help="include one read of PCIe GV100 telemetry for this BDF (repeatable)")
    parser.add_argument("--json", action="store_true", help="Emit JSON instead of Markdown")
    args = parser.parse_args(argv)
    if any(not telemetry.BDF.fullmatch(bdf) for bdf in args.telemetry):
        parser.error("--telemetry requires a full lowercase PCI BDF")

    report = collect_report(
        repo_root=args.repo_root,
        kernel_release=args.kernel_release,
        kernel_output=args.kernel_output,
        include_dmesg=args.include_dmesg,
        dmesg_lines=args.dmesg_lines,
        redact=not args.no_redact,
        telemetry_bdfs=tuple(args.telemetry),
    )
    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print(format_markdown(report))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
