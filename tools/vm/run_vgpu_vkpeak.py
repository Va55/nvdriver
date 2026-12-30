#!/usr/bin/env python3
"""Disposable QEMU/KVM Linux VM test harness for SR-IOV/vGPU + Vulkan + OpenGL/EGL.

Boots the host kernel with a minimal busybox initramfs and read-only virtio-9p-pci
shares of host /usr (providing stock nvidia.ko, firmware, nvidia-smi, vulkaninfo,
vkmark, eglinfo, glmark2, and glibc/Vulkan/EGL/GBM libraries) plus a cached vkpeak binary.

Uses `-cpu host` so KVM CPUID is visible (`bIsHVMGuest == TRUE` in nvidia-open 620.73.04's
`rm_get_is_gsp_capable_vgpu()`, which sets `request_firmware = FALSE` for vGPU-GSP VFs)
and `/lib/firmware/nvidia/<ver>/` remains accessible over 9p via `/lib/firmware -> ../usr/lib/firmware`.
"""
from __future__ import annotations

import argparse
import atexit
import contextlib
import fcntl
import json
import math
import os
import re
import shlex
import shutil
import signal
import stat
import struct
import subprocess
import sys
import tempfile
import time
import urllib.request
import zipfile
from collections.abc import Iterator
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_VKPEAK_DIR = Path(os.environ.get("NV_RS_VKPEAK_DIR", str(ROOT / "target/vkpeak")))
OUT_BASE = ROOT / "target/vm-vgpu"

VKPEAK_PINNED_URL = "https://github.com/nihui/vkpeak/releases/download/20260527/vkpeak-20260527-linux.zip"
VKPEAK_LATEST_API = "https://api.github.com/repos/nihui/vkpeak/releases/latest"


def sh(cmd: list[str] | str, check: bool = True, timeout: int = 60) -> subprocess.CompletedProcess:
    return subprocess.run(
        cmd,
        shell=isinstance(cmd, str),
        text=True,
        capture_output=True,
        check=check,
        timeout=timeout,
    )


def resolve_latest_vkpeak_url() -> str:
    req = urllib.request.Request(
        VKPEAK_LATEST_API,
        headers={"Accept": "application/vnd.github+json", "User-Agent": "nvdriver-vgpu-vkpeak"},
    )
    with urllib.request.urlopen(req, timeout=30) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    for asset in data.get("assets", []):
        name = asset.get("name", "")
        if name.endswith("-linux.zip") and "vkpeak" in name:
            url = asset.get("browser_download_url")
            if url:
                return url
    raise RuntimeError("Could not find *-linux.zip asset in nihui/vkpeak latest release")


def download_file(url: str, dest: Path) -> None:
    req = urllib.request.Request(url, headers={"User-Agent": "nvdriver-vgpu-vkpeak"})
    with urllib.request.urlopen(req, timeout=60) as resp, dest.open("wb") as f:
        shutil.copyfileobj(resp, f)


def download_vkpeak_archive(zip_path: Path) -> None:
    urls = [VKPEAK_PINNED_URL]
    last_err: Exception | None = None
    downloaded = False
    for attempt in range(2):
        if attempt == 1:
            try:
                latest_url = resolve_latest_vkpeak_url()
                if latest_url not in urls:
                    urls.append(latest_url)
                else:
                    break
            except Exception as exc:
                last_err = exc
                break
        url = urls[attempt]
        try:
            print(f"Downloading vkpeak from {url} -> {zip_path}", file=sys.stderr)
            download_file(url, zip_path)
            downloaded = True
            break
        except Exception as exc:
            last_err = exc

    if not downloaded:
        raise RuntimeError(f"Failed to download vkpeak: {last_err}")


def ensure_vkpeak(vkpeak_dir: Path, force_fetch: bool = False) -> Path:
    vkpeak_bin = vkpeak_dir / "vkpeak"
    if vkpeak_bin.is_file() and vkpeak_bin.stat().st_size and not force_fetch:
        if (vkpeak_bin.stat().st_mode & 0o111) == 0:
            vkpeak_bin.chmod(0o755)
        return vkpeak_bin

    vkpeak_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=vkpeak_dir) as tmp:
        archive = Path(tmp) / "vkpeak-linux.zip"
        binary = Path(tmp) / "vkpeak"
        download_vkpeak_archive(archive)
        with zipfile.ZipFile(archive) as zf:
            members = [m for m in zf.infolist() if not m.is_dir() and Path(m.filename).name == "vkpeak"]
            if not members:
                raise FileNotFoundError("vkpeak binary not found in release archive")
            if len(members) != 1 or not members[0].file_size:
                raise ValueError("expected one nonempty vkpeak binary in release archive")
            with zf.open(members[0]) as src, binary.open("wb") as dst:
                shutil.copyfileobj(src, dst)
            if binary.stat().st_size != members[0].file_size:
                raise ValueError("incomplete vkpeak binary in release archive")
        binary.chmod(0o755)
        # Concurrent refreshes must publish the archive and its executable in the same order.
        with (vkpeak_dir / ".vkpeak-publish.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            archive.replace(vkpeak_dir / archive.name)
            binary.replace(vkpeak_bin)
    return vkpeak_bin


def _extract_bzimage_release(kernel_path: Path) -> str | None:
    """Read Linux x86 bzImage setup header version string (first token = utsname.release)."""
    try:
        with kernel_path.open("rb") as f:
            hdr = f.read(0x220)
            if len(hdr) < 0x210 or hdr[0x202:0x206] != b"HdrS":
                return None
            (ver_off,) = struct.unpack_from("<H", hdr, 0x20E)
            if ver_off == 0:
                return None
            f.seek(0x200 + ver_off)
            raw = f.read(256)
    except OSError:
        return None
    nul = raw.find(b"\x00")
    if nul != -1:
        raw = raw[:nul]
    text = raw.decode("ascii", errors="ignore").strip()
    if not text:
        return None
    token = text.split()[0]
    return token if re.match(r"^[0-9]+\.[0-9]+", token) else None


def detect_kernel_release(kernel_path: Path, default_kver: str | None = None) -> str | None:
    """Resolve the kernel release for `kernel_path` so staged modules match the booted image."""
    bz_rel = _extract_bzimage_release(kernel_path)
    if bz_rel:
        return bz_rel

    resolved = kernel_path.resolve()
    parts = resolved.parts
    for idx, part in enumerate(parts):
        if part == "modules" and idx + 1 < len(parts) and resolved.name.startswith("vmlinuz"):
            cand = parts[idx + 1]
            if re.match(r"^[0-9]+\.[0-9]+", cand):
                return cand

    if kernel_path.name.startswith("vmlinuz-"):
        suffix = kernel_path.name[len("vmlinuz-") :]
        if re.match(r"^[0-9]+\.[0-9]+", suffix):
            return suffix

    return default_kver


def find_kernel(kver: str, explicit: str | None) -> tuple[Path, str]:
    if explicit:
        p = Path(explicit)
        if not p.is_file():
            raise FileNotFoundError(f"Kernel image not found: {p}")
        guest_kver = detect_kernel_release(p, default_kver=None)
        if not guest_kver:
            raise RuntimeError(
                f"Unable to determine kernel release from explicit kernel image {p}; "
                "provide a bzImage with an embedded version string or a vmlinuz-<release> path "
                "matching /lib/modules/<release>."
            )
        mod_dir = Path(f"/lib/modules/{guest_kver}")
        if not mod_dir.is_dir():
            raise FileNotFoundError(
                f"Kernel image {p} targets release {guest_kver!r}, but {mod_dir} does not exist; "
                "install matching kernel modules or choose a kernel matching /lib/modules."
            )
        return p, guest_kver

    candidates: list[Path] = [
        Path(f"/usr/lib/modules/{kver}/vmlinuz"),
        Path(f"/boot/vmlinuz-{kver}"),
    ]
    parts = kver.split("-")
    if len(parts) >= 3:
        flavor = "-".join(parts[2:])
        candidates.append(Path(f"/boot/vmlinuz-linux-{flavor}"))
    candidates.append(Path("/boot/vmlinuz-linux"))

    for c in candidates:
        if c.is_file():
            detected = detect_kernel_release(c, default_kver=None)
            if detected == kver:
                return c, kver
    raise FileNotFoundError(f"Could not locate vmlinuz for kernel {kver}; pass --kernel explicitly")


def collect_9p_kmods(kver: str, kmods_dir: Path) -> list[str]:
    """Resolve 9p & virtio-9p modules from modules.dep in load order, decompressing if needed."""
    kbase = Path(f"/lib/modules/{kver}")
    dep_file = kbase / "modules.dep"
    if not dep_file.is_file():
        raise FileNotFoundError(f"Missing modules.dep: {dep_file}")

    deps_map: dict[str, list[str]] = {}
    by_stem: dict[str, str] = {}
    for line in dep_file.read_text().splitlines():
        if ":" not in line:
            continue
        mod_rel, raw_deps = line.split(":", 1)
        mod_rel = mod_rel.strip()
        dep_list = [d.strip() for d in raw_deps.split() if d.strip()]
        deps_map[mod_rel] = dep_list
        stem = Path(mod_rel).name.split(".", 1)[0]
        by_stem[stem] = mod_rel

    builtin_stems: set[str] = set()
    builtin_file = kbase / "modules.builtin"
    if builtin_file.is_file():
        for line in builtin_file.read_text().splitlines():
            line = line.strip()
            if line:
                builtin_stems.add(Path(line).name.split(".", 1)[0])

    wanted = ["9pnet_virtio", "9p"]
    ordered: list[str] = []
    visited: set[str] = set()

    def visit(mod_rel: str) -> None:
        if mod_rel in visited:
            return
        visited.add(mod_rel)
        for dep in deps_map.get(mod_rel, []):
            visit(dep)
        ordered.append(mod_rel)

    for stem in wanted:
        if stem in by_stem:
            visit(by_stem[stem])
        elif stem in builtin_stems:
            continue
        else:
            raise FileNotFoundError(f"Required 9p module '{stem}' not found in {dep_file} or modules.builtin")

    if "fscache" in by_stem and by_stem["fscache"] not in visited:
        # Insert fscache before 9p/netfs only if it's a module on this kernel
        pass

    copied_names: list[str] = []
    for rel in ordered:
        src = kbase / rel
        if not src.is_file():
            raise FileNotFoundError(f"Missing kernel module: {src}")
        name = src.name
        decompressors = (
            (".ko.zst", 4, ["zstd", "-d", "-c"]),
            (".ko.xz", 3, ["xz", "-d", "-c"]),
            (".ko.gz", 3, ["gzip", "-d", "-c"]),
        )
        matched = next(((trim, cmd) for suffix, trim, cmd in decompressors if name.endswith(suffix)), None)
        if matched is not None:
            trim, cmd = matched
            out_name = name[:-trim]
            out_path = kmods_dir / out_name
            with out_path.open("wb") as out_f:
                subprocess.run([*cmd, str(src)], stdout=out_f, check=True, timeout=60)
        else:
            out_name = name
            shutil.copy2(src, kmods_dir / out_name)
        copied_names.append(out_name)

    return copied_names


def resolve_vfio_group(bdf: str) -> int:
    iommu_dir = Path(f"/sys/bus/pci/devices/{bdf}/iommu_group/devices")
    if not iommu_dir.exists():
        raise RuntimeError(f"{bdf} has no IOMMU group (is intel_iommu=on/amd_iommu=on active?)")
    return int(Path(f"/sys/bus/pci/devices/{bdf}/iommu_group").resolve().name)


def check_vfio_group_idle(vfio_dev: Path) -> None:
    """Verify `fuser` is available and no process (including root-owned QEMU) holds `vfio_dev`."""
    if shutil.which("fuser") is None:
        raise RuntimeError(f"'fuser' is required to verify {vfio_dev} is idle before binding or launching QEMU")
    if not vfio_dev.exists():
        return
    cmd = ["fuser", str(vfio_dev)] if os.geteuid() == 0 else ["sudo", "-n", "fuser", str(vfio_dev)]
    chk = sh(cmd, check=False, timeout=10)
    stdout = (chk.stdout or "").strip()
    stderr = (chk.stderr or "").strip()
    if chk.returncode == 0 and stdout:
        raise RuntimeError(
            f"{vfio_dev} is already held by PID(s) {stdout}; "
            "refusing to launch a second QEMU that would block on vfio_group_fops_open."
        )
    # psmisc `fuser` returns exit code 1 with empty stdout and empty stderr only for a confirmed
    # no-match scan. Any stderr diagnostic (e.g. `Cannot open /proc`, `sudo:` errors) or unexpected
    # return code / output is treated as an unverified scan and rejected.
    if chk.returncode == 1 and not stdout and not stderr:
        return
    raise RuntimeError(
        f"Unable to verify {vfio_dev} is idle via {' '.join(cmd)} "
        f"(rc={chk.returncode}, stdout={stdout!r}, stderr={stderr!r}); "
        "refusing to proceed without confirmed privileged VFIO holder verification."
    )


_LOCK_HOLD_SUPERVISOR_CODE = """
from __future__ import annotations
import fcntl, json, os, sys, time
from pathlib import Path

lock_fd = int(sys.argv[1])
ctrl_fd = int(sys.argv[2])

def pid_alive(pid: int, marker: str) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    try:
        raw = Path(f"/proc/{pid}/cmdline").read_bytes()
    except OSError:
        return True
    if not raw:
        return True
    text = raw.decode("utf-8", errors="ignore")
    return ("qemu-system" in text) and (marker in text)

def read_pidfile(pidfile_str: str | None) -> int | None:
    if not pidfile_str:
        return None
    try:
        val = int(Path(pidfile_str).read_text().strip())
        return val if val > 1 else None
    except (OSError, ValueError):
        return None

def find_matching_pid(marker: str) -> tuple[int | None, bool]:
    if not marker:
        return None, False
    had_unreadable = False
    try:
        entries = os.listdir("/proc")
    except OSError:
        return None, True
    for name in entries:
        if not name.isdigit():
            continue
        p = int(name)
        if p <= 1 or p == os.getpid():
            continue
        try:
            raw = Path(f"/proc/{p}/cmdline").read_bytes()
        except FileNotFoundError:
            continue
        except OSError:
            had_unreadable = True
            continue
        if not raw:
            continue
        text = raw.decode("utf-8", errors="ignore")
        if ("qemu-system" in text) and (marker in text):
            return p, had_unreadable
    return None, had_unreadable

armed = False
armed_pidfile = None
armed_marker = ""
armed_use_sudo = False
hold_spec = None
release_now = False

try:
    buf = b""
    while True:
        chunk = os.read(ctrl_fd, 4096)
        if not chunk:
            break
        buf += chunk
        while b"\\n" in buf:
            raw_line, buf = buf.split(b"\\n", 1)
            line = raw_line.decode("utf-8", errors="replace").strip()
            if not line:
                continue
            if line == "RELEASE":
                release_now = True
                break
            if line.startswith("ARM "):
                payload = json.loads(line[4:])
                armed = True
                armed_pidfile = payload.get("pidfile")
                armed_marker = payload.get("marker") or ""
                armed_use_sudo = bool(payload.get("use_sudo"))
            elif line.startswith("HOLD "):
                payload = json.loads(line[5:])
                hold_spec = (
                    payload.get("pid"),
                    payload.get("marker") or armed_marker,
                    payload.get("pidfile") or armed_pidfile,
                    bool(payload.get("use_sudo", armed_use_sudo)),
                )
                break
        if release_now or hold_spec is not None:
            break
    try:
        os.close(ctrl_fd)
    except OSError:
        pass

    if not release_now and hold_spec is None and armed:
        hold_spec = (None, armed_marker, armed_pidfile, armed_use_sudo)

    if hold_spec is not None:
        pid, marker, pidfile_str, use_sudo = hold_spec
        while True:
            if not isinstance(pid, int) or pid <= 1:
                pid = read_pidfile(pidfile_str)
            if isinstance(pid, int) and pid > 1:
                if not pid_alive(pid, marker):
                    break
            else:
                found_pid, had_unreadable = find_matching_pid(marker)
                if found_pid is not None:
                    pid = found_pid
                elif not (use_sudo and os.geteuid() != 0) and not had_unreadable:
                    # Confirmed no matching QEMU process exists in /proc.
                    break
            time.sleep(0.25)
finally:
    try:
        fcntl.flock(lock_fd, fcntl.LOCK_UN)
    except OSError:
        pass
    try:
        os.close(lock_fd)
    except OSError:
        pass
"""

_DETACHED_SUPERVISORS: list[subprocess.Popen] = []


def _reap_finished_detached_supervisors() -> None:
    _DETACHED_SUPERVISORS[:] = [p for p in _DETACHED_SUPERVISORS if p.poll() is None]


atexit.register(_reap_finished_detached_supervisors)


def _trusted_lock_uids() -> set[int]:
    uids = {0, os.geteuid()}
    if os.geteuid() == 0:
        sudo_uid = os.environ.get("SUDO_UID")
        if sudo_uid:
            try:
                uids.add(int(sudo_uid))
            except ValueError:
                pass
    return uids


class VfioGroupReservation:
    """Active `flock` reservation backed by a pre-established standby lock supervisor."""

    def __init__(
        self,
        group_num: int,
        lock_path: Path,
        fd: int,
        supervisor: subprocess.Popen | None = None,
        ctrl_w: int | None = None,
    ) -> None:
        self.group_num = group_num
        self.lock_path = lock_path
        self.fd = fd
        self._supervisor = supervisor
        self._ctrl_w = ctrl_w
        self.transferred = False
        self.closed = False

    def _close_ctrl(self) -> None:
        if self._ctrl_w is not None:
            try:
                os.close(self._ctrl_w)
            except OSError:
                pass
            self._ctrl_w = None

    def _send_ctrl(self, message: str) -> bool:
        if self._ctrl_w is None:
            return False
        data = (message + "\n").encode("utf-8")
        try:
            view = memoryview(data)
            sent = 0
            while sent < len(data):
                sent += os.write(self._ctrl_w, view[sent:])
            return True
        except OSError:
            return False

    def arm_for_qemu(self, pidfile: Path, marker: str, use_sudo: bool = False) -> None:
        """Arm the pre-established supervisor BEFORE launching QEMU."""
        if self.closed or self.transferred:
            raise RuntimeError("Cannot arm a closed or transferred VFIO group reservation")
        if self._supervisor is None or self._supervisor.poll() is not None:
            raise RuntimeError(
                f"Pre-established VFIO lock supervisor for group {self.group_num} is not running"
            )
        payload = json.dumps(
            {"pidfile": str(pidfile), "marker": marker, "use_sudo": bool(use_sudo)},
            separators=(",", ":"),
        )
        if not self._send_ctrl(f"ARM {payload}"):
            raise RuntimeError(
                f"Failed to arm VFIO lock supervisor for group {self.group_num}"
            )

    def transfer_to_supervisor(
        self,
        pid: int | None,
        marker: str,
        pidfile: Path | None = None,
        use_sudo: bool = False,
    ) -> None:
        """Hand the open locked descriptor to the pre-established supervisor until QEMU exits.

        Never spawns a new process during teardown and never raises an exception that would
        mask the caller's teardown error.
        """
        if self.closed or self.transferred:
            return
        supervisor_alive = self._supervisor is not None and self._supervisor.poll() is None
        payload = json.dumps(
            {
                "pid": pid,
                "marker": marker,
                "pidfile": str(pidfile) if pidfile is not None else None,
                "use_sudo": bool(use_sudo),
            },
            separators=(",", ":"),
        )
        sent = self._send_ctrl(f"HOLD {payload}") if supervisor_alive else False
        # Close control pipe without sending RELEASE so an already-armed supervisor still
        # retains the lock even if writing HOLD failed.
        self._close_ctrl()
        if supervisor_alive:
            if not sent:
                print(
                    f"[vgpu-vkpeak] warning: failed to send HOLD to lock supervisor for group "
                    f"{self.group_num}; relying on armed EOF lock retention",
                    file=sys.stderr,
                )
            self.transferred = True
            # Keep a reference to avoid Python Popen ResourceWarning while pruning exited ones.
            _reap_finished_detached_supervisors()
            if self._supervisor is not None:
                _DETACHED_SUPERVISORS.append(self._supervisor)
                self._supervisor = None
            try:
                os.close(self.fd)
            except OSError:
                pass
            self.closed = True
            return

        # Pre-established supervisor unexpectedly exited before teardown: try a best-effort
        # recovery supervisor without ever masking the original teardown error, and skip LOCK_UN.
        try:
            proc, ctrl_w = _spawn_standby_lock_supervisor(self.fd)
            self._supervisor = proc
            self._ctrl_w = ctrl_w
            self._send_ctrl(f"HOLD {payload}")
            self._close_ctrl()
            _reap_finished_detached_supervisors()
            _DETACHED_SUPERVISORS.append(proc)
            self._supervisor = None
            self.transferred = True
            try:
                os.close(self.fd)
            except OSError:
                pass
            self.closed = True
            return
        except Exception as exc:
            print(
                f"[vgpu-vkpeak] warning: pre-established lock supervisor for group {self.group_num} "
                f"exited and recovery handoff failed ({exc}); skipping LOCK_UN during teardown",
                file=sys.stderr,
            )
            self.transferred = True

    def release(self) -> None:
        if self.closed:
            return
        try:
            if not self.transferred:
                self._send_ctrl("RELEASE")
                self._close_ctrl()
                if self._supervisor is not None:
                    try:
                        self._supervisor.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        self._supervisor.terminate()
                        try:
                            self._supervisor.wait(timeout=2)
                        except subprocess.TimeoutExpired:
                            self._supervisor.kill()
                            self._supervisor.wait(timeout=2)
                    self._supervisor = None
                try:
                    fcntl.flock(self.fd, fcntl.LOCK_UN)
                except OSError:
                    pass
            else:
                self._close_ctrl()
        finally:
            try:
                os.close(self.fd)
            except OSError:
                pass
            self.closed = True


def _spawn_standby_lock_supervisor(fd: int) -> tuple[subprocess.Popen, int]:
    """Start the detached lock supervisor BEFORE QEMU launches so teardown never calls Popen."""
    ctrl_r, ctrl_w = os.pipe()
    try:
        os.set_inheritable(fd, True)
        os.set_inheritable(ctrl_r, True)
        proc = subprocess.Popen(
            [sys.executable, "-c", _LOCK_HOLD_SUPERVISOR_CODE, str(fd), str(ctrl_r)],
            pass_fds=(fd, ctrl_r),
            start_new_session=True,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            close_fds=True,
        )
    except Exception:
        try:
            os.close(ctrl_w)
        except OSError:
            pass
        raise
    finally:
        try:
            os.set_inheritable(fd, False)
        except OSError:
            pass
        try:
            os.close(ctrl_r)
        except OSError:
            pass
    return proc, ctrl_w


@contextlib.contextmanager
def acquire_vfio_group_lock(group_num: int, lock_dir: Path | None = None) -> Iterator[VfioGroupReservation]:
    """Serialize concurrent harness invocations targeting the same VFIO IOMMU group.

    Uses a private, non-group/world-writable lock directory validated via `O_DIRECTORY | O_NOFOLLOW`
    and opens the lock file with `O_NOFOLLOW`, validating regular-file type, link count, ownership,
    and permissions before calling `flock(2)`. Never modifies file permissions or contents.
    """
    trusted_uids = _trusted_lock_uids()
    base = lock_dir or (OUT_BASE / ".locks")
    base.parent.mkdir(parents=True, exist_ok=True)

    dir_flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    if hasattr(os, "O_CLOEXEC"):
        dir_flags |= os.O_CLOEXEC

    created_base = False
    parent_fd = -1
    dir_fd = -1
    parent_st: os.stat_result | None = None
    try:
        try:
            parent_fd = os.open(base.parent, dir_flags)
            parent_st = os.fstat(parent_fd)
        except OSError as exc:
            raise RuntimeError(f"Refusing to use untrusted VFIO lock parent directory {base.parent}: {exc}") from exc
        if not base.name:
            raise RuntimeError(f"Refusing to use invalid VFIO lock directory {base}")
        try:
            os.mkdir(base.name, 0o700, dir_fd=parent_fd)
            created_base = True
        except FileExistsError:
            pass
        except OSError as exc:
            raise RuntimeError(f"Unable to create VFIO lock directory {base}: {exc}") from exc
        try:
            dir_fd = os.open(base.name, dir_flags, dir_fd=parent_fd)
        except OSError as exc:
            raise RuntimeError(f"Refusing to use untrusted VFIO lock directory {base}: {exc}") from exc
    finally:
        if parent_fd >= 0:
            try:
                os.close(parent_fd)
            except OSError:
                pass

    lock_name = f"vfio-group-{group_num}.lock"
    lock_path = base / lock_name
    fd = -1
    try:
        dir_st = os.fstat(dir_fd)
        if not stat.S_ISDIR(dir_st.st_mode):
            raise RuntimeError(f"VFIO lock directory {base} is not a directory")
        if dir_st.st_uid not in trusted_uids:
            raise RuntimeError(
                f"VFIO lock directory {base} is owned by untrusted uid={dir_st.st_uid}"
            )
        if (dir_st.st_mode & (stat.S_IWGRP | stat.S_IWOTH)) != 0:
            raise RuntimeError(
                f"VFIO lock directory {base} must not be group/world writable "
                f"(mode={oct(dir_st.st_mode & 0o777)})"
            )
        # Only chown via the validated directory fd (never by pathname) when we freshly created it
        # as root inside a trusted parent directory.
        if (
            created_base
            and os.geteuid() == 0
            and dir_st.st_uid == 0
            and parent_st is not None
            and parent_st.st_uid in trusted_uids
            and (
                (parent_st.st_mode & (stat.S_IWGRP | stat.S_IWOTH)) == 0
                or (parent_st.st_mode & stat.S_ISVTX) != 0
            )
        ):
            sudo_uid_s = os.environ.get("SUDO_UID")
            sudo_gid_s = os.environ.get("SUDO_GID")
            if sudo_uid_s and sudo_gid_s:
                try:
                    sudo_uid = int(sudo_uid_s)
                    sudo_gid = int(sudo_gid_s)
                    if sudo_uid in trusted_uids and sudo_gid >= 0:
                        os.fchown(dir_fd, sudo_uid, sudo_gid)
                except (OSError, ValueError):
                    pass

        open_flags = os.O_NOFOLLOW
        if hasattr(os, "O_CLOEXEC"):
            open_flags |= os.O_CLOEXEC
        try:
            fd = os.open(lock_name, os.O_CREAT | os.O_RDWR | open_flags, 0o644, dir_fd=dir_fd)
        except PermissionError:
            # Existing root-owned lock file with tighter permissions: Linux flock(2) works on
            # O_RDONLY descriptors on the exact same inode.
            fd = os.open(lock_name, os.O_RDONLY | open_flags, dir_fd=dir_fd)

        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise RuntimeError(f"VFIO lock entry {lock_path} is not a regular file")
        if st.st_nlink != 1:
            raise RuntimeError(
                f"VFIO lock entry {lock_path} has unexpected link count {st.st_nlink}"
            )
        if st.st_uid not in trusted_uids:
            raise RuntimeError(
                f"VFIO lock entry {lock_path} is owned by untrusted uid={st.st_uid}"
            )
        if (st.st_mode & (stat.S_IWGRP | stat.S_IWOTH)) != 0:
            raise RuntimeError(
                f"VFIO lock entry {lock_path} must not be group/world writable "
                f"(mode={oct(st.st_mode & 0o777)})"
            )
        entry_st = os.stat(lock_name, dir_fd=dir_fd, follow_symlinks=False)
        if (entry_st.st_dev, entry_st.st_ino) != (st.st_dev, st.st_ino):
            raise RuntimeError(f"VFIO lock entry {lock_path} changed during open")
    except Exception:
        if fd >= 0:
            try:
                os.close(fd)
            except OSError:
                pass
        raise
    finally:
        try:
            os.close(dir_fd)
        except OSError:
            pass

    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError as exc:
        os.close(fd)
        raise RuntimeError(
            f"VFIO group {group_num} is already reserved by another harness run ({lock_path})"
        ) from exc

    try:
        supervisor, ctrl_w = _spawn_standby_lock_supervisor(fd)
    except Exception:
        try:
            fcntl.flock(fd, fcntl.LOCK_UN)
        finally:
            os.close(fd)
        raise

    reservation = VfioGroupReservation(
        group_num=group_num,
        lock_path=lock_path,
        fd=fd,
        supervisor=supervisor,
        ctrl_w=ctrl_w,
    )
    try:
        yield reservation
    finally:
        reservation.release()


def _sysfs_write_privileged(path: Path, value: str, check: bool = True) -> subprocess.CompletedProcess:
    cmd = ["tee", str(path)] if os.geteuid() == 0 else ["sudo", "-n", "tee", str(path)]
    return subprocess.run(
        cmd,
        input=f"{value}\n",
        text=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        check=check,
        timeout=30,
    )


def ensure_vfio_bound(bdf: str, allow_bind: bool) -> int:
    group_num = resolve_vfio_group(bdf)

    # Guard 1: verify `fuser` is installed and no process already holds /dev/vfio/<group>
    # BEFORE changing any PCI driver binding.
    check_vfio_group_idle(Path(f"/dev/vfio/{group_num}"))

    dev_dir = Path(f"/sys/bus/pci/devices/{bdf}")
    drv_link = dev_dir / "driver"
    current_drv = drv_link.resolve().name if drv_link.exists() else None
    if current_drv in ("vfio-pci", "nvidia_rs_vfio_pci"):
        # Guard 2: on nvidia_rs_vfio_pci (GA10x VF), hardware FLR hangs the VF; verify reset_method is cleared.
        reset_method_path = dev_dir / "reset_method"
        if current_drv == "nvidia_rs_vfio_pci" and reset_method_path.is_file():
            methods = reset_method_path.read_text().strip()
            if methods:
                raise RuntimeError(
                    f"{bdf} bound to nvidia_rs_vfio_pci still advertises hardware reset_method={methods!r}; "
                    "refusing to start QEMU to prevent GA10x VF FLR hang."
                )
        return group_num

    if not allow_bind:
        raise RuntimeError(
            f"PCI device {bdf} is currently bound to {current_drv!r}, not 'vfio-pci' or 'nvidia_rs_vfio_pci'. "
            "Bind it to vfio-pci/nvidia_rs_vfio_pci first or pass --bind-vfio."
        )

    vfio_bind_path = Path("/sys/bus/pci/drivers/vfio-pci/bind")
    if not vfio_bind_path.exists():
        raise RuntimeError(
            f"Target driver path {vfio_bind_path} does not exist (is vfio-pci loaded?); "
            f"refusing to unbind {bdf} from {current_drv!r}."
        )

    override_path = dev_dir / "driver_override"
    prev_override = ""
    if override_path.is_file():
        raw_ovr = override_path.read_text().strip()
        if raw_ovr and raw_ovr != "(null)":
            prev_override = raw_ovr

    unbound = False
    override_set = False
    try:
        if current_drv is not None:
            _sysfs_write_privileged(Path(f"/sys/bus/pci/drivers/{current_drv}/unbind"), bdf, check=True)
            unbound = True
        _sysfs_write_privileged(override_path, "vfio-pci", check=True)
        override_set = True
        _sysfs_write_privileged(vfio_bind_path, bdf, check=True)
    except Exception:
        if override_set:
            try:
                res = _sysfs_write_privileged(override_path, prev_override, check=False)
                if res.returncode != 0:
                    print(
                        f"WARNING: failed to restore driver_override for {bdf} "
                        f"(rc={res.returncode}, stderr={(res.stderr or '').strip()!r})",
                        file=sys.stderr,
                    )
            except Exception as restore_exc:
                print(
                    f"WARNING: failed to restore driver_override for {bdf}: {restore_exc}",
                    file=sys.stderr,
                )
        if unbound and current_drv is not None:
            try:
                res = _sysfs_write_privileged(Path(f"/sys/bus/pci/drivers/{current_drv}/bind"), bdf, check=False)
                if res.returncode != 0:
                    print(
                        f"WARNING: failed to rebind {bdf} back to {current_drv} "
                        f"(rc={res.returncode}, stderr={(res.stderr or '').strip()!r})",
                        file=sys.stderr,
                    )
            except Exception as restore_exc:
                print(
                    f"WARNING: failed to rebind {bdf} back to {current_drv}: {restore_exc}",
                    file=sys.stderr,
                )
        raise

    check_vfio_group_idle(Path(f"/dev/vfio/{group_num}"))
    return group_num


def build_init_script(
    kmods: list[str],
    mode: str,
    nv_modparams: list[str],
    extra_modules: list[str],
    vkpeak_args: str,
    vkpeak_timeout: int,
    run_gl: bool = False,
    run_vkmark: bool = False,
    eglinfo_timeout: int = 15,
    glmark2_bin: str = "auto",
    glmark2_args: str = "-b build:use-vbo=true:duration=4 -b texture:duration=4 -b shading:shading=phong:duration=4 -b shadow:duration=4 -b refract:duration=4",
    glmark2_timeout: int = 45,
    vkmark_winsys: str = "auto",
    vkmark_args: str = "-b vertex:duration=3 -b texture:duration=3 -b shading:shading=phong:duration=3 -b cube:duration=3",
    vkmark_timeout: int = 30,
) -> str:
    kmod_lines = "\n".join(f"/bin/busybox insmod /kmods/{m}" for m in kmods)

    common_header = f"""#!/bin/busybox sh
/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mkdir -p /dev/pts /dev/shm /dev/dri /tmp /var/tmp /run
mount -t devpts devpts /dev/pts
mount -t tmpfs -o mode=1777 tmpfs /dev/shm
mount -t tmpfs tmpfs /tmp
mount -t tmpfs tmpfs /var/tmp

echo "VGPU_VKPEAK_BOOT_OK"
{kmod_lines}

mount -t 9p -o trans=virtio,version=9p2000.L,ro,msize=1048576 hostusr /usr
mount -t 9p -o trans=virtio,version=9p2000.L,ro,msize=1048576 vkpeak /mnt/vkpeak

export PATH="/usr/bin:/usr/sbin:/bin:/mnt/vkpeak"
export LD_LIBRARY_PATH="/usr/lib:/usr/lib64:/usr/lib/x86_64-linux-gnu"
export HOME="/tmp"

# Discover an x86_64-compatible NVIDIA Vulkan ICD manifest (skipping 32-bit/i686 manifests and
# translating absolute/relative /lib or /lib64 library paths into /usr/lib* when host /usr is
# usr-merged while keeping guest /lib and /lib64 separate for pre-mount ELF interpreters).
EFFECTIVE_ICD_JSON=""
if command -v python3 >/dev/null 2>&1; then
    EFFECTIVE_ICD_JSON=$(python3 - /tmp/nvidia_icd.json <<'PYEOF'
import ctypes, glob, json, os, sys

dst_path = sys.argv[1]
candidates = []
for base_dir in ("/usr/share/vulkan/icd.d", "/etc/vulkan/icd.d"):
    for fixed in ("nvidia_icd.json", "nvidia_icd.x86_64.json"):
        p = os.path.join(base_dir, fixed)
        if p not in candidates:
            candidates.append(p)
    for p in sorted(glob.glob(os.path.join(base_dir, "nvidia_icd.*.json"))):
        if p not in candidates:
            candidates.append(p)

for src_path in candidates:
    if not os.path.isfile(src_path) or not os.access(src_path, os.R_OK):
        continue
    try:
        with open(src_path, "r", encoding="utf-8") as f:
            data = json.load(f)
    except (OSError, ValueError):
        continue
    icd = data.get("ICD")
    lib_path = icd.get("library_path", "") if isinstance(icd, dict) else ""
    if not isinstance(lib_path, str) or not lib_path:
        continue
    if os.path.isabs(lib_path):
        target = os.path.normpath(lib_path)
    elif "/" in lib_path:
        target = os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(src_path)), lib_path))
    else:
        target = lib_path
    translated = False
    if os.path.isabs(target) and not os.path.exists(target):
        for prefix in ("/lib/", "/lib64/"):
            if target.startswith(prefix):
                cand = "/usr" + target
                if os.path.exists(cand):
                    target = cand
                    icd["library_path"] = cand
                    translated = True
                    break
    try:
        lib = ctypes.CDLL(target)
        if not hasattr(lib, "vk_icdGetInstanceProcAddr"):
            continue
    except OSError:
        # Skip incompatible architectures (e.g. nvidia_icd.i686.json on x86_64) or broken manifests.
        continue
    if translated:
        with open(dst_path, "w", encoding="utf-8") as out:
            json.dump(data, out, indent=2)
        print(dst_path)
    else:
        print(src_path)
    raise SystemExit(0)
PYEOF
) || EFFECTIVE_ICD_JSON=""
else
    echo "GUEST_PYTHON3_MISSING=1"
fi
if [ -r "$EFFECTIVE_ICD_JSON" ]; then
    export VK_ICD_FILENAMES="$EFFECTIVE_ICD_JSON"
    export VK_DRIVER_FILES="$EFFECTIVE_ICD_JSON"
    echo "NVIDIA_ICD_JSON=$EFFECTIVE_ICD_JSON"
    echo "NVIDIA_ICD_MISSING=0"
else
    echo "NVIDIA_ICD_JSON="
    echo "NVIDIA_ICD_MISSING=1"
fi

echo "=== SECTION:ENV ==="
uname -a
if dmesg | grep -qi "Hypervisor detected: KVM"; then
    echo "KVM_CPUID_VISIBLE=1"
else
    echo "KVM_CPUID_VISIBLE=0"
fi
"""

    if mode == "no-gpu":
        body = """
FAIL=0

echo "=== SECTION:MODINFO ==="
if /usr/bin/modinfo nvidia; then
    NV_VER=$(/usr/bin/modinfo -F version nvidia)
    echo "MODINFO_NVIDIA_VERSION=$NV_VER"
else
    echo "MODINFO_NVIDIA_FAIL"
    FAIL=1
fi

echo "=== SECTION:FIRMWARE ==="
if [ -n "$NV_VER" ] && [ -d "/lib/firmware/nvidia/$NV_VER" ]; then
    ls -la --color=never "/lib/firmware/nvidia/$NV_VER" 2>/dev/null || ls -la "/lib/firmware/nvidia/$NV_VER"
else
    echo "FIRMWARE_DIR_MISSING /lib/firmware/nvidia/$NV_VER"
    FAIL=1
fi

echo "=== SECTION:WHICH ==="
NVIDIA_SMI_BIN=$(command -v nvidia-smi || true)
VULKANINFO_BIN=$(command -v vulkaninfo || true)
VKPEAK_BIN=$(command -v vkpeak || true)
VKMARK_BIN=$(command -v vkmark || true)
EGLINFO_BIN=$(command -v eglinfo || true)
GLMARK2_BIN=$(command -v glmark2 || true)
GLMARK2_DRM_BIN=$(command -v glmark2-drm || true)
GLMARK2_ES2_DRM_BIN=$(command -v glmark2-es2-drm || true)
echo "NVIDIA_SMI_BIN=$NVIDIA_SMI_BIN"
echo "VULKANINFO_BIN=$VULKANINFO_BIN"
echo "VKPEAK_BIN=$VKPEAK_BIN"
echo "VKMARK_BIN=$VKMARK_BIN"
echo "EGLINFO_BIN=$EGLINFO_BIN"
echo "GLMARK2_BIN=$GLMARK2_BIN"
echo "GLMARK2_DRM_BIN=$GLMARK2_DRM_BIN"
echo "GLMARK2_ES2_DRM_BIN=$GLMARK2_ES2_DRM_BIN"
[ -n "$NVIDIA_SMI_BIN" ] || FAIL=1
[ -n "$VULKANINFO_BIN" ] || FAIL=1
[ -x "$VKPEAK_BIN" ] || FAIL=1
[ -n "$VKMARK_BIN" ] || FAIL=1
[ -n "$EGLINFO_BIN" ] || FAIL=1
[ -n "$GLMARK2_BIN" ] || FAIL=1

echo "=== SECTION:NVIDIA_SMI_HELP ==="
if /usr/bin/nvidia-smi -h > /tmp/smi_help.txt 2>&1; then
    head -n 8 /tmp/smi_help.txt
    echo "NVIDIA_SMI_HELP_OK=1"
else
    cat /tmp/smi_help.txt
    echo "NVIDIA_SMI_HELP_OK=0"
    FAIL=1
fi

echo "=== SECTION:VULKANINFO_HELP ==="
/usr/bin/vulkaninfo --help > /tmp/vkinfo_help.txt 2>&1 || true
head -n 8 /tmp/vkinfo_help.txt
if grep -q "USAGE:" /tmp/vkinfo_help.txt; then
    echo "VULKANINFO_HELP_OK=1"
else
    cat /tmp/vkinfo_help.txt
    echo "VULKANINFO_HELP_OK=0"
    FAIL=1
fi

echo "=== SECTION:VKPEAK_CHECK ==="
# vkpeak prints usage and exits non-zero when argc > 3 without initializing Vulkan
/mnt/vkpeak/vkpeak --help 0 0 > /tmp/vkpeak_usage.txt 2>&1 || true
cat /tmp/vkpeak_usage.txt
if grep -q "Usage:" /tmp/vkpeak_usage.txt && grep -q "fp32-scalar" /tmp/vkpeak_usage.txt; then
    echo "VKPEAK_USAGE_OK=1"
else
    echo "VKPEAK_USAGE_OK=0"
    FAIL=1
fi

# Verify NVIDIA ICD manifest + shared library load cleanly, AND that vkpeak links
# libvulkan and drives the Vulkan loader through the exact same effective manifest.
ICD_JSON="$EFFECTIVE_ICD_JSON"
ICD_LIB_OK=0
if [ -r "$ICD_JSON" ] && command -v python3 >/dev/null 2>&1; then
    if python3 - "$ICD_JSON" <<'PYEOF'
import ctypes, json, os, sys
manifest_path = sys.argv[1]
with open(manifest_path, "r", encoding="utf-8") as f:
    data = json.load(f)
lib_path = data.get("ICD", {}).get("library_path", "")
if not isinstance(lib_path, str) or not lib_path:
    raise SystemExit("missing ICD.library_path in manifest")
if os.path.isabs(lib_path):
    target = lib_path
elif "/" in lib_path:
    target = os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(manifest_path)), lib_path))
else:
    target = lib_path
print(f"NVIDIA_ICD_LIBRARY_PATH={target}")
lib = ctypes.CDLL(target)
if not hasattr(lib, "vk_icdGetInstanceProcAddr"):
    raise SystemExit("missing vk_icdGetInstanceProcAddr symbol")
PYEOF
    then
        ICD_LIB_OK=1
    fi
fi
echo "NVIDIA_ICD_LOAD_OK=$ICD_LIB_OK"

VK_LOADER_DEBUG=driver,error /mnt/vkpeak/vkpeak > /tmp/vkpeak_nogpu.txt 2>&1
VK_NOGPU_RC=$?
cat /tmp/vkpeak_nogpu.txt
ICD_BASENAME=$(basename "$EFFECTIVE_ICD_JSON" 2>/dev/null || true)
if [ "$ICD_LIB_OK" -eq 1 ] && [ -n "$ICD_BASENAME" ] && grep -Fq "$ICD_BASENAME" /tmp/vkpeak_nogpu.txt && ! grep -qiE "Failed to open|dlopen failed|invalid manifest" /tmp/vkpeak_nogpu.txt && grep -qi "no vulkan device" /tmp/vkpeak_nogpu.txt; then
    echo "VKPEAK_VULKAN_LINK_OK=1 rc=$VK_NOGPU_RC"
else
    echo "VKPEAK_VULKAN_LINK_OK=0 rc=$VK_NOGPU_RC"
    FAIL=1
fi

echo "=== SECTION:VKMARK_HELP ==="
/usr/bin/vkmark --help > /tmp/vkmark_help.txt 2>&1 || true
head -n 8 /tmp/vkmark_help.txt
if grep -q "A benchmark for Vulkan" /tmp/vkmark_help.txt && grep -q -- "--winsys" /tmp/vkmark_help.txt; then
    echo "VKMARK_HELP_OK=1"
else
    cat /tmp/vkmark_help.txt
    echo "VKMARK_HELP_OK=0"
    FAIL=1
fi
VKMARK_WINSYS_DIR=""
for d in /usr/lib/vkmark /usr/lib/x86_64-linux-gnu/vkmark; do
    if [ -d "$d" ]; then
        VKMARK_WINSYS_DIR="$d"
        break
    fi
done
if [ -n "$VKMARK_WINSYS_DIR" ]; then
    ls -la --color=never "$VKMARK_WINSYS_DIR" 2>/dev/null || ls -la "$VKMARK_WINSYS_DIR" 2>&1 || true
    echo "VKMARK_WINSYS_DIR_OK=1"
else
    echo "VKMARK_WINSYS_DIR_OK=0"
fi

echo "=== SECTION:EGLINFO_HELP ==="
if /usr/bin/eglinfo -h > /tmp/eglinfo_help.txt 2>&1; then
    head -n 8 /tmp/eglinfo_help.txt
    if grep -q "Usage: eglinfo" /tmp/eglinfo_help.txt; then
        echo "EGLINFO_HELP_OK=1"
    else
        echo "EGLINFO_HELP_OK=0"
        FAIL=1
    fi
else
    cat /tmp/eglinfo_help.txt
    echo "EGLINFO_HELP_OK=0"
    FAIL=1
fi

echo "=== SECTION:GLMARK2_HELP ==="
if /usr/bin/glmark2 --help > /tmp/glmark2_help.txt 2>&1; then
    head -n 8 /tmp/glmark2_help.txt
    if grep -q -- "--off-screen" /tmp/glmark2_help.txt; then
        echo "GLMARK2_HELP_OK=1"
    else
        echo "GLMARK2_HELP_OK=0"
        FAIL=1
    fi
else
    cat /tmp/glmark2_help.txt
    echo "GLMARK2_HELP_OK=0"
    FAIL=1
fi
GLMARK2_DRM_CHECK_BIN="${GLMARK2_ES2_DRM_BIN:-$GLMARK2_DRM_BIN}"
if [ -n "$GLMARK2_DRM_CHECK_BIN" ] && "$GLMARK2_DRM_CHECK_BIN" --help > /tmp/glmark2_drm_help.txt 2>&1; then
    if grep -q -- "--off-screen" /tmp/glmark2_drm_help.txt; then
        echo "GLMARK2_DRM_HELP_OK=1"
    else
        echo "GLMARK2_DRM_HELP_OK=0"
    fi
else
    echo "GLMARK2_DRM_HELP_OK=0"
fi

if [ "$FAIL" -eq 0 ]; then
    echo "VGPU_VKPEAK_NO_GPU_PASS"
else
    echo "VGPU_VKPEAK_NO_GPU_FAIL"
fi
"""
    else:
        modparam_str = " ".join(shlex.quote(p) for p in nv_modparams)
        extra_load_lines = []
        for mod in extra_modules:
            extra_load_lines.append(
                f'if /usr/bin/modprobe {mod}; then echo "MODPROBE_{mod.upper()}_RC=0"; '
                f'else echo "MODPROBE_{mod.upper()}_RC=$?"; fi'
            )
        extra_load_block = "\n".join(extra_load_lines)
        unload_lines = """for m in nvidia_drm nvidia_modeset nvidia_uvm; do
    if [ -d "/sys/module/$m" ]; then
        if /usr/bin/rmmod "$m" 2>&1; then
            echo "RMMOD_${m}_RC=0"
        else
            echo "RMMOD_${m}_RC=$?"
        fi
    fi
done
if /usr/bin/rmmod nvidia 2>&1; then
    echo "RMMOD_NVIDIA_RC=0"
else
    echo "RMMOD_NVIDIA_RC=$?"
fi"""
        vk_args = vkpeak_args.strip()
        vk_invoke = f"/mnt/vkpeak/vkpeak {vk_args}" if vk_args else "/mnt/vkpeak/vkpeak"

        vkmark_block = ""
        if run_vkmark:
            vkm_args = vkmark_args.strip()
            vkm_extra = f" {vkm_args}" if vkm_args else ""
            if vkmark_winsys == "auto":
                vkm_ws_candidates = "headless display"
            else:
                vkm_ws_candidates = vkmark_winsys
            vkmark_block = f"""
echo "=== SECTION:VKMARK ==="
VKMARK_RC=1
VKMARK_WINSYS_USED=""
VKMARK_SUPPORTED=0
VKMARK_UNSUPPORTED=0
VKMARK_HAD_EXEC_ERROR=0
VKMARK_CANDIDATE_COUNT=0
VKMARK_UNSUPPORTED_COUNT=0
if [ ! -x /usr/bin/vkmark ]; then
    echo "VKMARK_MISSING=1"
    VKMARK_RC=127
    VKMARK_HAD_EXEC_ERROR=1
else
    for ws in {vkm_ws_candidates}; do
        VKMARK_CANDIDATE_COUNT=$((VKMARK_CANDIDATE_COUNT + 1))
        echo "VKMARK_TRY_WINSYS=$ws"
        echo "VKMARK_ATTEMPT_BEGIN=$ws"
        /usr/bin/timeout {vkmark_timeout} /usr/bin/vkmark --winsys "$ws"{vkm_extra} > /tmp/vkmark_out.txt 2>&1
        rc=$?
        cat /tmp/vkmark_out.txt
        echo "VKMARK_ATTEMPT_END=$ws rc=$rc"
        VKMARK_RC=$rc
        VKMARK_WINSYS_USED="$ws"
        if [ "$rc" -eq 0 ]; then
            VKMARK_SUPPORTED=1
            VKMARK_UNSUPPORTED=0
            break
        fi
        # Classify timeouts (124), execution/signal failures (>=126), and plugin load failures
        # before treating a backend as missing/unsupported.
        if [ "$rc" -eq 124 ] || [ "$rc" -ge 126 ]; then
            VKMARK_HAD_EXEC_ERROR=1
            VKMARK_UNSUPPORTED=0
            break
        fi
        if grep -qiE "dlopen|cannot open shared object|undefined symbol|failed to load" /tmp/vkmark_out.txt; then
            VKMARK_HAD_EXEC_ERROR=1
            VKMARK_UNSUPPORTED=0
            break
        fi
        if grep -qiE "Failed to find specified window system|Failed to find window system|Failed to find usable window system|No such window system|ExtensionNotPresent|VK_EXT_headless_surface|IncompatibleDisplay|no display|0 display|not supported|not present" /tmp/vkmark_out.txt; then
            # Match a measured scene as in parse_vkmark. Still try the next
            # backend, but a later extension failure cannot justify a skip.
            if grep -qE '^[[:space:]]*\\[[^]]+\\].*:[[:space:]]*FPS:[[:space:]]*[0-9]+([.][0-9]+)?[[:space:]]*FrameTime:[[:space:]]*[0-9]+([.][0-9]+)?[[:space:]]*ms' /tmp/vkmark_out.txt; then
                VKMARK_HAD_EXEC_ERROR=1
            else
                VKMARK_UNSUPPORTED_COUNT=$((VKMARK_UNSUPPORTED_COUNT + 1))
            fi
            continue
        fi
        VKMARK_HAD_EXEC_ERROR=1
        VKMARK_UNSUPPORTED=0
        break
    done
    if [ "$VKMARK_SUPPORTED" -eq 0 ] && [ "$VKMARK_HAD_EXEC_ERROR" -eq 0 ] && [ "$VKMARK_CANDIDATE_COUNT" -gt 0 ] && [ "$VKMARK_UNSUPPORTED_COUNT" -eq "$VKMARK_CANDIDATE_COUNT" ]; then
        VKMARK_UNSUPPORTED=1
    fi
fi
echo "VKMARK_WINSYS_USED=$VKMARK_WINSYS_USED"
echo "VKMARK_SUPPORTED=$VKMARK_SUPPORTED"
echo "VKMARK_UNSUPPORTED=$VKMARK_UNSUPPORTED"
echo "VKMARK_RC=$VKMARK_RC"
"""

        gl_block = ""
        if run_gl:
            gm_args = glmark2_args.strip()
            gm_extra = f" {gm_args}" if gm_args else ""
            if glmark2_bin == "auto":
                gm_candidates = "/usr/bin/glmark2-drm /usr/bin/glmark2-es2-drm"
            else:
                gm_candidates = f"/usr/bin/{glmark2_bin}"
            gl_block = f"""
echo "=== SECTION:EGLINFO ==="
if [ -x /usr/bin/eglinfo ]; then
    /usr/bin/timeout {eglinfo_timeout} /usr/bin/eglinfo -B 2>&1
    EGLINFO_RC=$?
else
    echo "EGLINFO_MISSING=1"
    EGLINFO_RC=127
fi
echo "EGLINFO_RC=$EGLINFO_RC"

echo "=== SECTION:GLMARK2 ==="
GLMARK2_RC=1
GLMARK2_BIN_USED=""
GLMARK2_DRM_DEV=""
GLMARK2_NVIDIA_DRM_MISSING=0
if [ -d /sys/class/drm ]; then
    for d in /sys/class/drm/card[0-9]* /sys/class/drm/renderD[0-9]*; do
        [ -e "$d/dev" ] || continue
        case "$(basename "$d")" in
            *-*) continue ;;
        esac
        v=$(cat "$d/device/vendor" 2>/dev/null || true)
        if [ "$v" = "0x10de" ]; then
            node="/dev/dri/$(basename "$d")"
            if [ -e "$node" ]; then
                GLMARK2_DRM_DEV="$node"
                break
            fi
        fi
    done
fi
echo "GLMARK2_DRM_DEV=$GLMARK2_DRM_DEV"
if [ -z "$GLMARK2_DRM_DEV" ]; then
    echo "GLMARK2_NVIDIA_DRM_MISSING=1"
    GLMARK2_NVIDIA_DRM_MISSING=1
else
    for gm_bin in {gm_candidates}; do
        [ -x "$gm_bin" ] || continue
        GLMARK2_BIN_USED="$gm_bin"
        echo "GLMARK2_TRY_BIN=$gm_bin"
        echo "GLMARK2_ATTEMPT_BEGIN=$gm_bin"
        /usr/bin/timeout {glmark2_timeout} "$gm_bin" --off-screen --winsys-options "drm-device=$GLMARK2_DRM_DEV"{gm_extra} > /tmp/glmark2_out.txt 2>&1
        GLMARK2_RC=$?
        cat /tmp/glmark2_out.txt
        echo "GLMARK2_ATTEMPT_END=$gm_bin rc=$GLMARK2_RC"
        if [ "$GLMARK2_RC" -eq 0 ]; then
            break
        fi
    done
fi
echo "GLMARK2_BIN_USED=$GLMARK2_BIN_USED"
echo "GLMARK2_RC=$GLMARK2_RC"
"""

        body = f"""
echo "=== SECTION:LSPCI ==="
/usr/bin/lspci -nn

GPU_COUNT=0
for p in /sys/bus/pci/devices/*; do
    v=$(cat "$p/vendor" 2>/dev/null || true)
    d=$(cat "$p/device" 2>/dev/null || true)
    c=$(cat "$p/class" 2>/dev/null || true)
    if [ "$v" = "0x10de" ]; then
        bdf=$(basename "$p")
        echo "FOUND_NVIDIA_PCI=$bdf vendor=$v device=$d class=$c"
        GPU_COUNT=$((GPU_COUNT + 1))
    fi
done
echo "NVIDIA_PCI_COUNT=$GPU_COUNT"

/usr/bin/dmesg -c >/dev/null 2>&1 || true

echo "=== SECTION:MODPROBE ==="
/usr/bin/modprobe nvidia {modparam_str} 2>&1
MODPROBE_NV_RC=$?
echo "MODPROBE_NVIDIA_RC=$MODPROBE_NV_RC"
{extra_load_block}

echo "=== SECTION:DMESG_LOAD ==="
/usr/bin/dmesg -c

echo "=== SECTION:DEVNODES ==="
sleep 0.2 2>/dev/null || true
if command -v mdev >/dev/null 2>&1; then
    mdev -s 2>/dev/null || true
fi
[ -e /dev/nvidiactl ] || mknod -m 666 /dev/nvidiactl c 195 255 2>/dev/null || true
i=0
LIMIT=$GPU_COUNT
[ "$LIMIT" -gt 0 ] || LIMIT=1
while [ "$i" -lt "$LIMIT" ]; do
    [ -e "/dev/nvidia$i" ] || mknod -m 666 "/dev/nvidia$i" c 195 "$i" 2>/dev/null || true
    i=$((i + 1))
done
if grep -q "nvidia-modeset" /proc/devices 2>/dev/null || [ -d /sys/module/nvidia_modeset ]; then
    [ -e /dev/nvidia-modeset ] || mknod -m 666 /dev/nvidia-modeset c 195 254 2>/dev/null || true
fi
UVM_MAJ=$(awk '$2=="nvidia-uvm"{{print $1}}' /proc/devices 2>/dev/null || true)
if [ -n "$UVM_MAJ" ]; then
    [ -e /dev/nvidia-uvm ] || mknod -m 666 /dev/nvidia-uvm c "$UVM_MAJ" 0 2>/dev/null || true
    [ -e /dev/nvidia-uvm-tools ] || mknod -m 666 /dev/nvidia-uvm-tools c "$UVM_MAJ" 1 2>/dev/null || true
fi
mkdir -p /dev/dri
if [ -d /sys/class/drm ]; then
    for d in /sys/class/drm/card[0-9]* /sys/class/drm/renderD[0-9]*; do
        [ -e "$d/dev" ] || continue
        name=$(basename "$d")
        dev_mm=$(cat "$d/dev" 2>/dev/null || true)
        maj=${{dev_mm%%:*}}
        min=${{dev_mm#*:}}
        if [ -n "$maj" ] && [ -n "$min" ] && [ ! -e "/dev/dri/$name" ]; then
            mknod -m 666 "/dev/dri/$name" c "$maj" "$min" 2>/dev/null || true
        fi
    done
fi
if grep -q "drm" /proc/devices 2>/dev/null && [ -d /sys/module/nvidia_drm ]; then
    DRM_MAJ=$(awk '$2=="drm"{{print $1}}' /proc/devices 2>/dev/null | head -n 1 || true)
    [ -n "$DRM_MAJ" ] || DRM_MAJ=226
    [ -e /dev/dri/card0 ] || mknod -m 666 /dev/dri/card0 c "$DRM_MAJ" 0 2>/dev/null || true
    [ -e /dev/dri/renderD128 ] || mknod -m 666 /dev/dri/renderD128 c "$DRM_MAJ" 128 2>/dev/null || true
fi
chmod 666 /dev/nvidia* /dev/dri/* 2>/dev/null || true
ls -la /dev/nvidia* /dev/dri/* 2>&1 || true

echo "=== SECTION:NVIDIA_SMI ==="
/usr/bin/timeout 15 /usr/bin/nvidia-smi 2>&1
NVIDIA_SMI_RC=$?
echo "NVIDIA_SMI_RC=$NVIDIA_SMI_RC"

echo "=== SECTION:VULKANINFO ==="
/usr/bin/timeout 15 /usr/bin/vulkaninfo --summary 2>&1
VULKANINFO_RC=$?
echo "VULKANINFO_RC=$VULKANINFO_RC"

echo "=== SECTION:VKPEAK ==="
/usr/bin/timeout {vkpeak_timeout} {vk_invoke} 2>&1
VKPEAK_RC=$?
echo "VKPEAK_RC=$VKPEAK_RC"
{vkmark_block}
{gl_block}
echo "=== SECTION:UNLOAD ==="
{unload_lines}

echo "=== SECTION:DMESG_UNLOAD ==="
/usr/bin/dmesg -c

echo "VGPU_VKPEAK_GPU_DONE modprobe_rc=$MODPROBE_NV_RC nvidia_smi_rc=$NVIDIA_SMI_RC vulkaninfo_rc=$VULKANINFO_RC vkpeak_rc=$VKPEAK_RC"
"""

    return common_header + body + "\n/bin/sync\n/bin/poweroff -f\n"


def _read_elf_interp(binary: Path) -> str | None:
    """Return the ELF PT_INTERP path if `binary` is dynamically linked, or None if static."""
    data = binary.read_bytes()
    if len(data) < 64 or data[:4] != b"\x7fELF":
        raise RuntimeError(f"busybox binary {binary} is not an ELF executable")
    ei_class = data[4]
    ei_data = data[5]
    endian = "<" if ei_data == 1 else ">"
    if ei_class == 2:  # ELF64
        (e_phoff,) = struct.unpack_from(f"{endian}Q", data, 32)
        e_phentsize, e_phnum = struct.unpack_from(f"{endian}HH", data, 54)
        for i in range(e_phnum):
            off = e_phoff + i * e_phentsize
            p_type, _flags, p_offset, _vaddr, _paddr, p_filesz = struct.unpack_from(
                f"{endian}IIQQQQ", data, off
            )
            if p_type == 3:  # PT_INTERP
                raw = data[p_offset : p_offset + p_filesz]
                return raw.split(b"\x00", 1)[0].decode("ascii", errors="strict")
    elif ei_class == 1:  # ELF32
        (e_phoff,) = struct.unpack_from(f"{endian}I", data, 28)
        e_phentsize, e_phnum = struct.unpack_from(f"{endian}HH", data, 42)
        for i in range(e_phnum):
            off = e_phoff + i * e_phentsize
            p_type, p_offset, _vaddr, _paddr, p_filesz = struct.unpack_from(
                f"{endian}IIIII", data, off
            )
            if p_type == 3:
                raw = data[p_offset : p_offset + p_filesz]
                return raw.split(b"\x00", 1)[0].decode("ascii", errors="strict")
    else:
        raise RuntimeError(f"Unsupported ELF class {ei_class} in {binary}")
    return None


def _copy_into_initramfs_path(fs: Path, guest_abs_path: str, src: Path) -> None:
    """Copy a host shared library or ELF interpreter into `fs` at its exact guest path."""
    rel = guest_abs_path.lstrip("/")
    if not rel:
        raise ValueError(f"Invalid empty guest path: {guest_abs_path!r}")
    dst = fs / rel
    dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(src.resolve(), dst)


def _stage_busybox(fs: Path) -> Path:
    """Find busybox, preferring a static binary; if dynamic, stage its interpreter and libs."""
    candidates: list[Path] = []
    for raw in ("/usr/bin/busybox.static", "/bin/busybox.static", "/usr/bin/busybox", "/bin/busybox"):
        p = Path(raw)
        if p.is_file() and p not in candidates:
            candidates.append(p)
    which_bb = shutil.which("busybox")
    if which_bb:
        p = Path(which_bb)
        if p.is_file() and p not in candidates:
            candidates.append(p)
    if not candidates:
        raise FileNotFoundError("busybox binary not found on host; install busybox (prefer static)")

    chosen: Path | None = None
    chosen_interp: str | None = None
    for cand in candidates:
        interp = _read_elf_interp(cand)
        if interp is None:
            chosen = cand
            chosen_interp = None
            break
        if chosen is None:
            chosen = cand
            chosen_interp = interp

    assert chosen is not None
    shutil.copy2(chosen, fs / "bin/busybox")
    (fs / "bin/busybox").chmod(0o755)

    if chosen_interp is not None:
        interp_src = Path(chosen_interp)
        if not interp_src.is_file():
            raise RuntimeError(
                f"Dynamic busybox {chosen} requires ELF interpreter {chosen_interp}, which is missing"
            )
        _copy_into_initramfs_path(fs, chosen_interp, interp_src)
        ldd = sh(["ldd", str(chosen)], check=False, timeout=15)
        if ldd.returncode != 0:
            raise RuntimeError(
                f"Dynamic busybox {chosen} needs shared libraries, but ldd failed: {ldd.stderr.strip()}"
            )
        for line in ldd.stdout.splitlines():
            s = line.strip()
            if not s or "linux-vdso" in s:
                continue
            if "not found" in s:
                raise RuntimeError(f"Dynamic busybox {chosen} has unresolved dependency: {s}")
            m = re.search(r"=>\s+(/\S+)", s)
            lib_path_str = m.group(1) if m else (s.split()[0] if s.startswith("/") else None)
            if lib_path_str:
                lib_src = Path(lib_path_str)
                if not lib_src.is_file():
                    raise RuntimeError(f"Missing busybox shared library {lib_path_str}")
                _copy_into_initramfs_path(fs, lib_path_str, lib_src)
    return chosen


def _pack_initramfs_archive(fs: Path, initramfs_path: Path) -> None:
    """Create gzipped cpio archive checking each producer stage independently before publishing."""
    stage_dir = Path(tempfile.mkdtemp(prefix=".initramfs-stage.", dir=initramfs_path.parent))
    try:
        files_list = stage_dir / "files"
        cpio_archive = stage_dir / "archive.cpio"
        gz_tmp = stage_dir / "archive.cpio.gz"

        with files_list.open("wb") as f_out:
            subprocess.run(["find", ".", "-print0"], cwd=fs, stdout=f_out, check=True, timeout=60)
        with files_list.open("rb") as f_in, cpio_archive.open("wb") as c_out:
            res = subprocess.run(
                ["cpio", "--null", "-o", "-H", "newc"],
                cwd=fs,
                stdin=f_in,
                stdout=c_out,
                stderr=subprocess.PIPE,
                check=False,
                timeout=60,
            )
            if res.returncode != 0:
                err = res.stderr.decode(errors="replace").strip()
                raise RuntimeError(f"cpio failed while building initramfs (rc={res.returncode}): {err}")
        with cpio_archive.open("rb") as c_in, gz_tmp.open("wb") as g_out:
            subprocess.run(["gzip", "-n", "-1"], stdin=c_in, stdout=g_out, check=True, timeout=60)
        os.replace(gz_tmp, initramfs_path)
    finally:
        shutil.rmtree(stage_dir, ignore_errors=True)


def _stage_host_etc_nvidia_icds(
    fs: Path,
    host_etc_icd_dir: Path = Path("/etc/vulkan/icd.d"),
) -> list[Path]:
    """Stage readable host `/etc/vulkan/icd.d/nvidia_icd*.json` manifests into guest `/etc/vulkan/icd.d`.

    Preserves the `/etc/vulkan/icd.d` directory so relative `library_path` entries keep working,
    while `/usr/share/vulkan/icd.d` manifests remain reachable via the mounted host `/usr`.
    """
    staged: list[Path] = []
    if not host_etc_icd_dir.is_dir():
        return staged
    dst_dir = fs / "etc/vulkan/icd.d"
    dst_dir.mkdir(parents=True, exist_ok=True)
    for src in sorted(host_etc_icd_dir.glob("nvidia_icd*.json")):
        if src.is_file() and os.access(src, os.R_OK):
            dst = dst_dir / src.name
            shutil.copy2(src, dst)
            staged.append(dst)
    return staged


def build_initramfs(
    out_dir: Path,
    kver: str,
    init_script: str,
    staged_kmods_dir: Path | None = None,
) -> Path:
    fs = out_dir / "root"
    if fs.exists():
        shutil.rmtree(fs)

    for d in (
        "bin",
        "dev",
        "etc",
        "etc/vulkan",
        "etc/vulkan/icd.d",
        "etc/modprobe.d",
        "lib",
        "lib64",
        "proc",
        "sys",
        "tmp",
        "usr",
        "usr/lib",
        "mnt",
        "mnt/vkpeak",
        "run",
        "var",
        "var/tmp",
        "kmods",
    ):
        (fs / d).mkdir(parents=True, exist_ok=True)

    # Keep /lib and /lib64 as distinct directories outside /usr so pre-boot and post-mount
    # ELF interpreters remain available at their exact guest paths even after host /usr is
    # mounted over /usr, while forwarding /lib/modules and /lib/firmware into /usr/lib.
    (fs / "lib/modules").symlink_to("../usr/lib/modules")
    (fs / "lib/firmware").symlink_to("../usr/lib/firmware")
    (fs / "sbin").symlink_to("usr/bin")

    _stage_busybox(fs)

    # Ensure standard x86_64 dynamic linker path stays reachable outside /usr for host tools
    # run after mounting /usr even when busybox itself is static.
    default_interp = Path("/lib64/ld-linux-x86-64.so.2")
    if default_interp.is_file() and not (fs / "lib64/ld-linux-x86-64.so.2").exists():
        _copy_into_initramfs_path(fs, str(default_interp), default_interp)

    ld_cache = Path("/etc/ld.so.cache")
    if ld_cache.is_file():
        shutil.copy2(ld_cache, fs / "etc/ld.so.cache")

    _stage_host_etc_nvidia_icds(fs)

    (fs / "etc/modprobe.d/nvidia-utils.conf").write_text(
        "blacklist nouveau\n"
        "blacklist nova_core\n"
        "blacklist nova_drm\n"
        "options nvidia NVreg_TemporaryFilePath=/var/tmp\n"
    )
    (fs / "etc/passwd").write_text("root:x:0:0:root:/tmp:/bin/sh\n")
    (fs / "etc/group").write_text("root:x:0:\n")
    (fs / "etc/nsswitch.conf").write_text("passwd: files\ngroup: files\nhosts: files\n")

    if staged_kmods_dir is not None and staged_kmods_dir.is_dir():
        for mod_file in staged_kmods_dir.iterdir():
            if mod_file.is_file():
                shutil.copy2(mod_file, fs / "kmods" / mod_file.name)
    else:
        collect_9p_kmods(kver, fs / "kmods")

    init_path = fs / "init"
    init_path.write_text(init_script)
    init_path.chmod(0o755)

    initramfs_path = out_dir / "initramfs.cpio.gz"
    _pack_initramfs_archive(fs, initramfs_path)
    return initramfs_path


def extract_sections(serial_log: str) -> dict[str, str]:
    sections: dict[str, list[str]] = {}
    current: str | None = None
    for line in serial_log.splitlines():
        m = re.match(r"^=== SECTION:([A-Z0-9_]+) ===$", line.strip())
        if m:
            current = m.group(1)
            sections.setdefault(current, [])
        elif current is not None:
            stripped = line.strip()
            if (
                stripped.startswith("VGPU_VKPEAK_")
                or "reboot: Power down" in stripped
                or stripped.startswith("ACPI: ")
            ):
                current = None
                continue
            sections[current].append(line)
    return {k: "\n".join(v).strip() for k, v in sections.items()}


def parse_kv_int(text: str, key: str) -> int | None:
    m = re.search(rf"\b{re.escape(key)}=(-?\d+)\b", text)
    return int(m.group(1)) if m else None


def parse_kv_str(text: str, key: str) -> str | None:
    m = re.search(rf"^{re.escape(key)}=(.*)$", text, flags=re.MULTILINE)
    return m.group(1).strip() if m else None


def parse_vkpeak_metrics(section_text: str) -> dict[str, object]:
    selected_device: str | None = None
    listed_device: str | None = None
    gflops: dict[str, float] = {}
    giops: dict[str, float] = {}
    bandwidth_gbps: dict[str, float] = {}
    for line in section_text.splitlines():
        s = line.strip()
        if not s:
            continue
        m_sel = re.match(r"^device\s*=\s*(.+)$", s, flags=re.IGNORECASE)
        if m_sel:
            selected_device = m_sel.group(1).strip()
            continue
        m_dev = re.match(r"^\[\d+\]\s+(.+)$", s)
        if m_dev and listed_device is None:
            listed_device = m_dev.group(1).strip()
            continue
        m = re.match(
            r"^([a-zA-Z0-9][a-zA-Z0-9_.-]*)\s*(?:=|:)?\s+([0-9]+(?:\.[0-9]+)?)\s*(GFLOPS|GIOPS|GB/s|GBPS)$",
            s,
            flags=re.IGNORECASE,
        )
        if m:
            metric, val_str, unit = m.group(1), m.group(2), m.group(3).upper()
            val = float(val_str)
            if unit == "GFLOPS":
                gflops[metric] = val
            elif unit == "GIOPS":
                giops[metric] = val
            else:
                bandwidth_gbps[metric] = val
    return {
        "device": selected_device or listed_device,
        "measured": any(
            math.isfinite(value) and value > 0
            for metrics in (gflops, giops, bandwidth_gbps)
            for value in metrics.values()
        ),
        "gflops": gflops,
        "giops": giops,
        "bandwidth_gbps": bandwidth_gbps,
    }


def parse_eglinfo(section_text: str) -> dict[str, object]:
    platforms: list[dict[str, str]] = []
    cur: dict[str, str] | None = None
    for raw_line in section_text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("EGLINFO_RC="):
            continue
        m_plat = re.match(r"^([A-Za-z0-9_ #.-]+ platform|Device #\d+):$", line)
        if m_plat:
            cur = {"platform": m_plat.group(1)}
            platforms.append(cur)
            continue
        if ":" in line:
            k, v = line.split(":", 1)
            k = k.strip()
            v = v.strip()
            if cur is None:
                cur = {"platform": "default"}
                platforms.append(cur)
            key_map = {
                "EGL API version": "egl_api_version",
                "EGL vendor string": "egl_vendor",
                "EGL version string": "egl_version",
                "EGL client APIs": "egl_client_apis",
                "OpenGL core profile vendor": "opengl_core_vendor",
                "OpenGL core profile renderer": "opengl_core_renderer",
                "OpenGL core profile version": "opengl_core_version",
                "OpenGL compatibility profile vendor": "opengl_compat_vendor",
                "OpenGL compatibility profile renderer": "opengl_compat_renderer",
                "OpenGL compatibility profile version": "opengl_compat_version",
                "OpenGL vendor": "opengl_vendor",
                "OpenGL renderer": "opengl_renderer",
                "OpenGL version": "opengl_version",
                "OpenGL ES profile vendor": "opengl_es_vendor",
                "OpenGL ES profile renderer": "opengl_es_renderer",
                "OpenGL ES profile version": "opengl_es_version",
                "OpenGL ES vendor": "opengl_es_vendor",
                "OpenGL ES renderer": "opengl_es_renderer",
                "OpenGL ES version": "opengl_es_version",
            }
            if k in key_map:
                cur[key_map[k]] = v

    def _pick_summary(blocks: list[dict[str, str]]) -> dict[str, str | None]:
        ranked = sorted(
            blocks,
            key=lambda b: (
                0 if "nvidia" in b.get("egl_vendor", "").lower() else 1,
                0 if (b.get("opengl_core_renderer") or b.get("opengl_renderer") or b.get("opengl_es_renderer")) else 1,
            ),
        )
        best = ranked[0] if ranked else {}
        return {
            "egl_vendor": best.get("egl_vendor"),
            "egl_version": best.get("egl_version"),
            "opengl_vendor": (
                best.get("opengl_core_vendor")
                or best.get("opengl_compat_vendor")
                or best.get("opengl_vendor")
            ),
            "opengl_renderer": (
                best.get("opengl_core_renderer")
                or best.get("opengl_compat_renderer")
                or best.get("opengl_renderer")
            ),
            "opengl_version": (
                best.get("opengl_core_version")
                or best.get("opengl_compat_version")
                or best.get("opengl_version")
            ),
            "opengl_es_renderer": best.get("opengl_es_renderer"),
            "opengl_es_version": best.get("opengl_es_version"),
        }

    summary = _pick_summary(platforms)
    return {
        **summary,
        "platforms": platforms,
    }


def _extract_selected_attempt(
    section_text: str,
    begin_key: str,
    end_key: str,
    selected_target: str | None,
) -> str:
    """Return output lines belonging only to the selected fallback attempt, if markers exist."""
    attempts: list[tuple[str, str]] = []
    cur_target: str | None = None
    cur_lines: list[str] = []
    for raw_line in section_text.splitlines():
        stripped = raw_line.strip()
        if stripped.startswith(f"{begin_key}="):
            if cur_target is not None:
                attempts.append((cur_target, "\n".join(cur_lines)))
            cur_target = stripped.split("=", 1)[1].strip()
            cur_lines = []
        elif stripped.startswith(f"{end_key}="):
            if cur_target is not None:
                attempts.append((cur_target, "\n".join(cur_lines)))
                cur_target = None
                cur_lines = []
        elif cur_target is not None:
            cur_lines.append(raw_line)
    if cur_target is not None:
        attempts.append((cur_target, "\n".join(cur_lines)))
    if not attempts:
        return section_text
    if selected_target:
        for target, body in reversed(attempts):
            if target == selected_target:
                return body
    return attempts[-1][1]


def parse_glmark2(section_text: str) -> dict[str, object]:
    selected_bin = parse_kv_str(section_text, "GLMARK2_BIN_USED")
    selected_text = _extract_selected_attempt(
        section_text, "GLMARK2_ATTEMPT_BEGIN", "GLMARK2_ATTEMPT_END", selected_bin
    )
    gl_vendor: str | None = None
    gl_renderer: str | None = None
    gl_version: str | None = None
    score: int | None = None
    scenes: list[dict[str, object]] = []
    for raw_line in selected_text.splitlines():
        line = raw_line.strip()
        if line.startswith("GL_VENDOR:"):
            gl_vendor = line.split(":", 1)[1].strip()
        elif line.startswith("GL_RENDERER:"):
            gl_renderer = line.split(":", 1)[1].strip()
        elif line.startswith("GL_VERSION:"):
            gl_version = line.split(":", 1)[1].strip()
        else:
            m_scene = re.match(
                r"^\[([^\]]+)\]\s*(.*?):\s*FPS:\s*([0-9]+(?:\.[0-9]+)?)\s*FrameTime:\s*([0-9]+(?:\.[0-9]+)?)\s*ms",
                line,
            )
            if m_scene:
                scenes.append(
                    {
                        "scene": m_scene.group(1).strip(),
                        "options": m_scene.group(2).strip(),
                        "fps": float(m_scene.group(3)),
                        "frame_time_ms": float(m_scene.group(4)),
                    }
                )
            m_score = re.search(r"glmark2 Score:\s*([0-9]+)", line)
            if m_score:
                score = int(m_score.group(1))
    return {
        "bin": selected_bin,
        "drm_device": parse_kv_str(section_text, "GLMARK2_DRM_DEV"),
        "nvidia_drm_missing": parse_kv_int(section_text, "GLMARK2_NVIDIA_DRM_MISSING") == 1,
        "gl_vendor": gl_vendor,
        "gl_renderer": gl_renderer,
        "nvidia_renderer": bool(gl_renderer) and (
            (gl_vendor or "").lower() in ("nvidia", "nvidia corporation", "nouveau")
            or "nvidia" in gl_renderer.lower()
        ),
        "gl_version": gl_version,
        "score": score,
        "scenes": scenes,
    }


def parse_vkmark(section_text: str) -> dict[str, object]:
    selected_ws = parse_kv_str(section_text, "VKMARK_WINSYS_USED")
    selected_text = _extract_selected_attempt(
        section_text, "VKMARK_ATTEMPT_BEGIN", "VKMARK_ATTEMPT_END", selected_ws
    )
    vendor_id: str | None = None
    device_id: str | None = None
    device_name: str | None = None
    driver_version: str | None = None
    score: int | None = None
    scenes: list[dict[str, object]] = []
    for raw_line in selected_text.splitlines():
        line = raw_line.strip()
        if line.startswith("Vendor ID:"):
            vendor_id = line.split(":", 1)[1].strip()
        elif line.startswith("Device ID:"):
            device_id = line.split(":", 1)[1].strip()
        elif line.startswith("Device Name:"):
            device_name = line.split(":", 1)[1].strip()
        elif line.startswith("Driver Version:"):
            driver_version = line.split(":", 1)[1].strip()
        else:
            m_scene = re.match(
                r"^\[([^\]]+)\]\s*(.*?):\s*FPS:\s*([0-9]+(?:\.[0-9]+)?)\s*FrameTime:\s*([0-9]+(?:\.[0-9]+)?)\s*ms",
                line,
            )
            if m_scene:
                scenes.append(
                    {
                        "scene": m_scene.group(1).strip(),
                        "options": m_scene.group(2).strip(),
                        "fps": float(m_scene.group(3)),
                        "frame_time_ms": float(m_scene.group(4)),
                    }
                )
            m_score = re.search(r"vkmark Score:\s*([0-9]+)", line)
            if m_score:
                score = int(m_score.group(1))
    return {
        "winsys": selected_ws,
        "supported": (parse_kv_int(section_text, "VKMARK_SUPPORTED") == 1) and bool(scenes),
        "unsupported": parse_kv_int(section_text, "VKMARK_UNSUPPORTED") == 1,
        "vendor_id": vendor_id,
        "nvidia_renderer": (
            vendor_id.lower() == "0x10de" if vendor_id else "nvidia" in (device_name or "").lower()
        ),
        "device_id": device_id,
        "device_name": device_name,
        "driver_version": driver_version,
        "score": score,
        "scenes": scenes,
    }


def compute_default_qemu_timeout(
    mode: str,
    vkpeak_timeout: int,
    run_gl: bool,
    eglinfo_timeout: int,
    glmark2_timeout: int,
    glmark2_bin: str,
    run_vkmark: bool,
    vkmark_timeout: int,
    vkmark_winsys: str,
) -> int:
    """Derive a default QEMU deadline covering all sequential tool budgets, fallbacks, and boot/teardown."""
    if mode == "no-gpu":
        return 120
    # Base tools: nvidia-smi (15s) + vulkaninfo (15s) + vkpeak + 60s boot/modprobe/rmmod headroom.
    budget = 15 + 15 + vkpeak_timeout + 60
    if run_vkmark:
        vkmark_attempts = 2 if vkmark_winsys == "auto" else 1
        budget += vkmark_timeout * vkmark_attempts
    if run_gl:
        glmark2_attempts = 2 if glmark2_bin == "auto" else 1
        budget += eglinfo_timeout + glmark2_timeout * glmark2_attempts
    return max(120, budget)


class QemuStillAliveError(RuntimeError):
    """Raised when the QEMU process is still alive or exit is unconfirmed after teardown."""

    def __init__(self, pid: int | None, message: str) -> None:
        super().__init__(message)
        self.pid = pid


_PRIVILEGED_CHECK_AND_SIGNAL_CODE = """
from __future__ import annotations
import os, signal, sys
from pathlib import Path

pid = int(sys.argv[1])
marker = sys.argv[2]
sig_num = int(sys.argv[3])

def read_cmdline(p: int):
    try:
        raw = Path(f"/proc/{p}/cmdline").read_bytes()
    except (FileNotFoundError, ProcessLookupError):
        return "not_found", ""
    except OSError:
        try:
            os.kill(p, 0)
            return "unreadable", ""
        except ProcessLookupError:
            return "not_found", ""
        except PermissionError:
            return "unreadable", ""
    if not raw:
        try:
            os.kill(p, 0)
            return "unreadable", ""
        except ProcessLookupError:
            return "not_found", ""
        except PermissionError:
            return "unreadable", ""
    return "ok", raw.decode("utf-8", errors="ignore")

pidfd = None
if hasattr(os, "pidfd_open"):
    try:
        pidfd = os.pidfd_open(pid, 0)
    except ProcessLookupError:
        print("NOT_FOUND")
        raise SystemExit(0)
    except OSError:
        pidfd = None

try:
    status, text = read_cmdline(pid)
    if status == "not_found":
        print("NOT_FOUND")
        raise SystemExit(0)
    if status == "unreadable":
        print("UNREADABLE")
        raise SystemExit(0)
    if ("qemu-system" not in text) or (marker not in text):
        print("OTHER")
        raise SystemExit(0)
    if sig_num == 0:
        print("MATCH")
        raise SystemExit(0)
    if pidfd is not None and hasattr(signal, "pidfd_send_signal"):
        try:
            signal.pidfd_send_signal(pidfd, sig_num)
            print("SIGNALED")
            raise SystemExit(0)
        except ProcessLookupError:
            print("NOT_FOUND")
            raise SystemExit(0)
        except OSError:
            pass
    # Never fall back to numeric-PID os.kill(), which can hit a reused PID if QEMU exits
    # between the /proc cmdline check and signal delivery.
    print("UNAVAILABLE")
finally:
    if pidfd is not None:
        try:
            os.close(pidfd)
        except OSError:
            pass
"""


def _pid_exists(pid: int) -> bool:
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def _inspect_qemu_pid(pid: int, marker: str) -> str:
    """Return 'match', 'other', 'unreadable', or 'not_found' for `pid`."""
    cmdline_path = Path(f"/proc/{pid}/cmdline")
    try:
        raw = cmdline_path.read_bytes()
    except OSError:
        return "unreadable" if _pid_exists(pid) else "not_found"
    if not raw:
        return "unreadable" if _pid_exists(pid) else "not_found"
    text = raw.decode("utf-8", errors="ignore")
    if ("qemu-system" in text) and (marker in text):
        return "match"
    return "other"


def _pid_is_our_qemu(pid: int, marker: str) -> bool:
    return _inspect_qemu_pid(pid, marker) == "match"


def _read_pidfile_best_effort(pidfile: Path) -> int | None:
    if not pidfile.is_file():
        return None
    try:
        pid = int(pidfile.read_text().strip())
    except (OSError, ValueError):
        return None
    return pid if pid > 1 else None


def _privileged_inspect_or_signal(pid: int, marker: str, sig_num: int) -> tuple[str, Exception | None]:
    """Verify QEMU identity inside the privileged helper before delivering any signal."""
    cmd = [
        "sudo",
        "-n",
        sys.executable,
        "-c",
        _PRIVILEGED_CHECK_AND_SIGNAL_CODE,
        str(pid),
        marker,
        str(sig_num),
    ]
    try:
        res = sh(cmd, check=False, timeout=10)
    except (subprocess.TimeoutExpired, subprocess.CalledProcessError, OSError) as exc:
        return "error", exc
    if res.returncode != 0:
        err_text = (res.stderr or res.stdout or "").strip()
        return "error", RuntimeError(
            f"privileged QEMU inspect/signal helper failed (rc={res.returncode}): {err_text}"
        )
    token = (res.stdout or "").strip().splitlines()[-1].strip() if (res.stdout or "").strip() else ""
    mapping = {
        "NOT_FOUND": "not_found",
        "OTHER": "other",
        "MATCH": "match",
        "UNREADABLE": "unreadable",
        "SIGNALED": "signaled",
        "UNAVAILABLE": "unavailable",
    }
    if token in mapping:
        return mapping[token], None
    return "error", RuntimeError(f"unexpected privileged helper response: {res.stdout!r}")


def _verified_local_signal(pid: int, marker: str, sig_num: int) -> str:
    """Deliver `sig_num` locally ONLY via pinned `pidfd` after verifying cmdline.

    Returns 'unavailable' rather than falling back to numeric-PID `os.kill()`, so a PID reused
    between verification and signaling can never be signaled.
    """
    pidfd: int | None = None
    if hasattr(os, "pidfd_open"):
        try:
            pidfd = os.pidfd_open(pid, 0)
        except ProcessLookupError:
            return "not_found"
        except OSError:
            pidfd = None
    try:
        state = _inspect_qemu_pid(pid, marker)
        if state != "match":
            return state
        if pidfd is not None and hasattr(signal, "pidfd_send_signal"):
            try:
                signal.pidfd_send_signal(pidfd, sig_num)
                return "signaled"
            except ProcessLookupError:
                return "not_found"
            except PermissionError:
                raise
            except OSError:
                return "unavailable"
        return "unavailable"
    finally:
        if pidfd is not None:
            try:
                os.close(pidfd)
            except OSError:
                pass


def ensure_qemu_exited(
    pidfile: Path,
    marker: str,
    use_sudo: bool,
    grace_sec: float = 5.0,
    require_confirmed_exit: bool = False,
) -> None:
    """Confirm the QEMU process recorded in `pidfile` has exited, verifying identity before signaling.

    Never sends TERM/KILL to a PID whose identity is unverified (e.g. unreadable `/proc/<pid>/cmdline`).
    When `use_sudo` is set, process identity verification and signaling happen atomically inside the
    privileged helper. If a signal command fails or times out, process state is rechecked and the
    signal error is preserved as the exception cause if exit remains unconfirmed.
    """
    pid = _read_pidfile_best_effort(pidfile)
    if pid is None:
        if require_confirmed_exit:
            raise QemuStillAliveError(
                None,
                f"QEMU exit unconfirmed and pidfile {pidfile} is missing or unreadable; retaining VFIO lock",
            )
        return

    last_signal_error: Exception | None = None

    def _check_state() -> str:
        nonlocal last_signal_error
        state = _inspect_qemu_pid(pid, marker)
        if state == "unreadable" and use_sudo and os.geteuid() != 0:
            priv_state, err = _privileged_inspect_or_signal(pid, marker, 0)
            if err is not None:
                last_signal_error = err
                return "unreadable"
            return priv_state
        return state

    state = _check_state()
    if state in ("not_found", "other"):
        return

    deadline = time.monotonic() + grace_sec
    while time.monotonic() < deadline:
        state = _check_state()
        if state in ("not_found", "other"):
            return
        time.sleep(0.1)

    for sig_num in (signal.SIGTERM, signal.SIGKILL):
        state = _check_state()
        if state in ("not_found", "other"):
            return
        if state != "match":
            # Identity is unreadable/unverified: NEVER send TERM/KILL to an unverified PID.
            break

        if use_sudo and os.geteuid() != 0:
            res_state, err = _privileged_inspect_or_signal(pid, marker, int(sig_num))
            if err is not None:
                last_signal_error = err
            elif res_state in ("not_found", "other"):
                return
            elif res_state in ("unreadable", "unavailable"):
                if res_state == "unavailable":
                    last_signal_error = RuntimeError(
                        f"pidfd-based verified signaling unavailable for QEMU PID {pid}; refusing numeric-PID kill"
                    )
                break
        else:
            try:
                res_state = _verified_local_signal(pid, marker, int(sig_num))
            except PermissionError as exc:
                last_signal_error = exc
                break
            if res_state in ("not_found", "other"):
                return
            if res_state != "signaled":
                if res_state == "unavailable":
                    last_signal_error = RuntimeError(
                        f"pidfd-based verified signaling unavailable for QEMU PID {pid}; refusing numeric-PID kill"
                    )
                break

        wait_until = time.monotonic() + 3.0
        while time.monotonic() < wait_until:
            state = _check_state()
            if state in ("not_found", "other"):
                return
            time.sleep(0.1)

    final_state = _check_state()
    if final_state in ("not_found", "other"):
        return
    detail = f" (signal_error={last_signal_error})" if last_signal_error is not None else ""
    msg = f"QEMU PID {pid} exit unconfirmed (state={final_state}){detail}; retaining VFIO lock"
    if last_signal_error is not None:
        raise QemuStillAliveError(pid, msg) from last_signal_error
    raise QemuStillAliveError(pid, msg)


def build_qemu_supervisor_cmd(
    qemu_args: list[str],
    need_sudo: bool,
    qemu_timeout: int,
) -> list[str]:
    """Run `timeout` inside the privileged boundary so elevated QEMU is killed on expiry."""
    timeout_prefix = ["timeout", "--signal=TERM", "--kill-after=10", str(qemu_timeout)]
    if need_sudo:
        return ["sudo", "-n", *timeout_prefix, *qemu_args]
    return [*timeout_prefix, *qemu_args]


def _split_posix_components(path_str: str) -> list[str]:
    """Split a POSIX path into components, preserving `.` and trailing `/` semantics."""
    parts = [p for p in path_str.split("/") if p]
    if path_str.endswith("/"):
        parts.append(".")
    return parts


def _resolve_within_guest_usr(host_usr: Path, rel_path: str, max_hops: int = 40) -> Path | None:
    """Resolve `rel_path` strictly inside `host_usr` (mounted at `/usr` in the guest).

    Follows symlinks component-by-component with POSIX directory enforcement
    (rejecting any non-directory intermediate component, including before `.`,
    `..`, or a trailing `/`) and rejects any link that escapes guest `/usr`
    (for example `/etc/alternatives/python3` or `../../etc/...`), because the
    guest mounts only host `/usr` and has an isolated `/etc`.
    """
    root = host_usr.resolve()
    try:
        if not stat.S_ISDIR(os.lstat(root).st_mode):
            return None
    except OSError:
        return None
    cur = root
    queue = _split_posix_components(rel_path)
    hops = 0
    while queue:
        part = queue.pop(0)
        if part == ".":
            continue
        if part == "..":
            if cur == root:
                return None
            cur = cur.parent
            continue
        nxt = cur / part
        try:
            st = os.lstat(nxt)
        except OSError:
            return None
        if stat.S_ISLNK(st.st_mode):
            hops += 1
            if hops > max_hops:
                return None
            try:
                target = os.readlink(nxt)
            except OSError:
                return None
            if not target:
                return None
            parts = _split_posix_components(target)
            if target.startswith("/"):
                while parts and parts[0] == ".":
                    parts.pop(0)
                if not parts or parts[0] != "usr":
                    return None
                cur = root
                queue = parts[1:] + queue
            else:
                queue = parts + queue
        else:
            if queue and not stat.S_ISDIR(st.st_mode):
                return None
            cur = nxt
    try:
        final_st = os.lstat(cur)
    except OSError:
        return None
    if not stat.S_ISREG(final_st.st_mode) or not os.access(cur, os.X_OK):
        return None
    return cur


def require_guest_python3(host_usr: Path = Path("/usr")) -> Path:
    """Ensure guest `python3` resolves cleanly inside the host `/usr` 9p mount.

    Guest NVIDIA Vulkan ICD manifest discovery (suffixed manifests, ELF/arch
    compatibility via `ctypes.CDLL`, and `/lib*` -> `/usr/lib*` path translation)
    and the no-GPU ICD load check both rely on guest `python3`. Fail fast before
    binding VFIO or launching QEMU when it is absent or symlinks outside `/usr`.
    """
    for rel in ("bin/python3", "sbin/python3"):
        resolved = _resolve_within_guest_usr(host_usr, rel)
        if resolved is not None:
            return resolved
    raise RuntimeError(
        f"Guest requires executable python3 resolving strictly inside {host_usr} "
        "(mounted read-only at /usr inside the VM; symlinks through /etc/alternatives "
        "are not visible in the guest) for NVIDIA Vulkan ICD discovery."
    )


def main() -> int:
    ap = argparse.ArgumentParser(
        description="Run a disposable QEMU/KVM VM to validate SR-IOV/vGPU VF with Vulkan (vulkaninfo, vkpeak, vkmark) + OpenGL/EGL (eglinfo, glmark2)"
    )
    mode_grp = ap.add_mutually_exclusive_group()
    mode_grp.add_argument(
        "--no-gpu",
        action="store_true",
        help="Boot without VFIO GPU passthrough; verify 9p mount, modinfo nvidia, nvidia-smi, vulkaninfo, vkpeak, vkmark, eglinfo, and glmark2",
    )
    mode_grp.add_argument(
        "--vfio-bdf",
        help="Host PCI BDF to pass through via vfio-pci (e.g. 0000:01:00.4)",
    )

    ap.add_argument("--fetch-vkpeak", action="store_true", help="Download/refresh vkpeak into --vkpeak-dir")
    ap.add_argument(
        "--vkpeak-dir",
        type=Path,
        default=DEFAULT_VKPEAK_DIR,
        help=f"Local vkpeak cache directory (default: {DEFAULT_VKPEAK_DIR})",
    )
    ap.add_argument("--romfile", help="Optional VBIOS ROM path for vfio-pci (,romfile=...)")
    ap.add_argument("--x-vga", action="store_true", help="Pass ,x-vga=on to vfio-pci")
    ap.add_argument(
        "--extra-qemu-arg",
        action="append",
        default=[],
        help="Additional QEMU argument (repeatable, e.g. --extra-qemu-arg=-d --extra-qemu-arg=guest_errors)",
    )
    ap.add_argument(
        "--nv-modparam",
        action="append",
        default=[],
        help="Module parameter for nvidia.ko (repeatable, e.g. --nv-modparam NVreg_EnableGpuFirmware=1)",
    )
    ap.add_argument(
        "--suite",
        choices=["quick", "full"],
        default="quick",
        help="Validation suite preset in GPU mode: 'quick' (nvidia-smi + vulkaninfo + vkpeak) or 'full' (all modules + eglinfo + glmark2 + vkmark)",
    )
    ap.add_argument("--with-uvm", action="store_true", help="Also load nvidia_uvm in GPU mode")
    ap.add_argument("--with-modeset", action="store_true", help="Also load nvidia_modeset in GPU mode")
    ap.add_argument("--with-drm", action="store_true", help="Also load nvidia_drm (implies --with-modeset and enables OpenGL/EGL checks) in GPU mode")
    ap.add_argument("--with-all-modules", action="store_true", help="Load nvidia_uvm, nvidia_modeset, and nvidia_drm (also enables OpenGL/EGL checks)")
    ap.add_argument("--with-gl", action="store_true", help="Run OpenGL/EGL checks (eglinfo -B and glmark2 off-screen; implies --with-drm) in GPU mode")
    ap.add_argument("--with-vkmark", action="store_true", help="Run vkmark benchmark in GPU mode (uses headless/display winsys if supported)")
    ap.add_argument(
        "--require-vkmark",
        action="store_true",
        help="Enable vkmark and fail if vkmark winsys is unsupported in GPU mode",
    )
    ap.add_argument("--bind-vfio", action="store_true", help="Bind --vfio-bdf to vfio-pci if not already bound")
    ap.add_argument("--sudo", action="store_true", help="Run qemu-system-x86_64 via sudo -n")
    ap.add_argument("--kernel", help="Guest vmlinuz path (default: auto-detect matching uname -r)")
    ap.add_argument("--smp", type=int, default=4, help="Guest vCPU count (default: 4)")
    ap.add_argument("--mem", default="4G", help="Guest memory size (default: 4G)")
    ap.add_argument(
        "--timeout",
        type=int,
        default=None,
        help="Overall QEMU wall-clock timeout in seconds (default: derived from enabled tool budgets + fallbacks + boot headroom)",
    )
    ap.add_argument("--vkpeak-args", default="", help="Arguments passed to vkpeak in GPU mode")
    ap.add_argument("--vkpeak-timeout", type=int, default=60, help="Guest timeout for vkpeak in seconds (default: 60)")
    ap.add_argument("--eglinfo-timeout", type=int, default=15, help="Guest timeout for eglinfo -B in seconds (default: 15)")
    ap.add_argument(
        "--glmark2-bin",
        choices=["auto", "glmark2-drm", "glmark2-es2-drm"],
        default="auto",
        help="glmark2 DRM binary to use in GPU mode (default: auto, tries glmark2-drm then glmark2-es2-drm)",
    )
    ap.add_argument(
        "--glmark2-args",
        default="-b build:use-vbo=true:duration=4 -b texture:duration=4 -b shading:shading=phong:duration=4 -b shadow:duration=4 -b refract:duration=4",
        help="Curated benchmark arguments passed to glmark2 --off-screen in GPU mode",
    )
    ap.add_argument("--glmark2-timeout", type=int, default=45, help="Guest timeout for glmark2 in seconds (default: 45)")
    ap.add_argument(
        "--vkmark-winsys",
        choices=["auto", "headless", "display"],
        default="auto",
        help="vkmark winsys plugin in GPU mode (default: auto, tries headless then display)",
    )
    ap.add_argument(
        "--vkmark-args",
        default="-b vertex:duration=3 -b texture:duration=3 -b shading:shading=phong:duration=3 -b cube:duration=3",
        help="Curated benchmark arguments passed to vkmark in GPU mode",
    )
    ap.add_argument("--vkmark-timeout", type=int, default=30, help="Guest timeout for vkmark in seconds (default: 30)")
    ap.add_argument("--log-out", type=Path, help="Optional path for raw serial log")
    ap.add_argument("--json-out", type=Path, help="Optional path for structured JSON report")
    args = ap.parse_args()

    if not args.no_gpu and not args.vfio_bdf and not args.fetch_vkpeak:
        ap.error("Specify --no-gpu, --vfio-bdf <bdf>, or --fetch-vkpeak")
    if args.no_gpu and args.require_vkmark:
        ap.error("--require-vkmark requires GPU mode (--vfio-bdf)")

    vkpeak_bin = ensure_vkpeak(args.vkpeak_dir, force_fetch=args.fetch_vkpeak)
    if args.fetch_vkpeak and not args.no_gpu and not args.vfio_bdf:
        print(json.dumps({"vkpeak_bin": str(vkpeak_bin), "fetched": True}, indent=2))
        return 0

    require_guest_python3()

    host_kver = os.uname().release
    kernel_path, guest_kver = find_kernel(host_kver, args.kernel)

    mode = "no-gpu" if args.no_gpu else "vfio"
    tag = "no-gpu" if args.no_gpu else args.vfio_bdf.replace(":", "_").replace(".", "_")
    OUT_BASE.mkdir(parents=True, exist_ok=True)
    out_dir = Path(tempfile.mkdtemp(prefix=f"{tag}-{os.getpid()}-", dir=OUT_BASE))
    log_out = args.log_out or (out_dir / "serial.log")
    json_out = args.json_out or (out_dir / "result.json")

    run_gl = (mode == "vfio") and (
        args.suite == "full" or args.with_gl or args.with_drm or args.with_all_modules
    )
    run_vkmark = (mode == "vfio") and (
        args.suite == "full" or args.with_vkmark or args.require_vkmark or args.with_all_modules
    )
    qemu_timeout = (
        args.timeout
        if args.timeout is not None
        else compute_default_qemu_timeout(
            mode=mode,
            vkpeak_timeout=args.vkpeak_timeout,
            run_gl=run_gl,
            eglinfo_timeout=args.eglinfo_timeout,
            glmark2_timeout=args.glmark2_timeout,
            glmark2_bin=args.glmark2_bin,
            run_vkmark=run_vkmark,
            vkmark_timeout=args.vkmark_timeout,
            vkmark_winsys=args.vkmark_winsys,
        )
    )

    extra_modules: list[str] = []
    if args.suite == "full" or args.with_all_modules:
        extra_modules = ["nvidia_uvm", "nvidia_modeset", "nvidia_drm"]
    else:
        if args.with_uvm:
            extra_modules.append("nvidia_uvm")
        if args.with_modeset or args.with_drm or args.with_gl:
            extra_modules.append("nvidia_modeset")
        if args.with_drm or args.with_gl:
            extra_modules.append("nvidia_drm")

    # Collect 9p modules once for the guest kernel release so init script and archive match exactly.
    staged_kmods_dir = out_dir / "kmods_staged"
    staged_kmods_dir.mkdir(parents=True, exist_ok=True)
    kmod_names = collect_9p_kmods(guest_kver, staged_kmods_dir)

    init_script = build_init_script(
        kmods=kmod_names,
        mode=mode,
        nv_modparams=args.nv_modparam,
        extra_modules=extra_modules,
        vkpeak_args=args.vkpeak_args,
        vkpeak_timeout=args.vkpeak_timeout,
        run_gl=run_gl,
        run_vkmark=run_vkmark,
        eglinfo_timeout=args.eglinfo_timeout,
        glmark2_bin=args.glmark2_bin,
        glmark2_args=args.glmark2_args,
        glmark2_timeout=args.glmark2_timeout,
        vkmark_winsys=args.vkmark_winsys,
        vkmark_args=args.vkmark_args,
        vkmark_timeout=args.vkmark_timeout,
    )
    initramfs_path = build_initramfs(out_dir, guest_kver, init_script, staged_kmods_dir=staged_kmods_dir)
    shutil.rmtree(staged_kmods_dir, ignore_errors=True)

    pidfile = out_dir / "qemu.pid"

    with contextlib.ExitStack() as stack:
        need_sudo = args.sudo
        vfio_reservation: VfioGroupReservation | None = None
        if args.vfio_bdf:
            group_num = resolve_vfio_group(args.vfio_bdf)
            vfio_reservation = stack.enter_context(acquire_vfio_group_lock(group_num))
            ensure_vfio_bound(args.vfio_bdf, allow_bind=args.bind_vfio)
            vfio_dev = Path(f"/dev/vfio/{group_num}")
            if not os.access(vfio_dev, os.R_OK | os.W_OK):
                need_sudo = True

        qemu_args: list[str] = [
            "qemu-system-x86_64",
            "-enable-kvm",
            "-machine",
            "q35,accel=kvm",
            "-cpu",
            "host",
            "-smp",
            str(args.smp),
            "-m",
            str(args.mem),
            "-nographic",
            "-monitor",
            "none",
            "-no-reboot",
            "-nic",
            "none",
            "-pidfile",
            str(pidfile),
        ]

        append_opts = "console=ttyS0 rdinit=/init panic=-1 nokaslr"

        if args.vfio_bdf:
            vfio_opt = f"vfio-pci,host={args.vfio_bdf},bus=rp0"
            if args.romfile:
                vfio_opt += f",romfile={args.romfile}"
            if args.x_vga:
                vfio_opt += ",x-vga=on"
            qemu_args += [
                "-global",
                "q35-pcihost.pci-hole64-size=64G",
                "-device",
                "pcie-root-port,id=rp0,slot=1,chassis=1",
                "-device",
                vfio_opt,
            ]
            append_opts += " pci=realloc"

        qemu_args += [
            "-virtfs",
            "local,path=/usr,mount_tag=hostusr,security_model=none,readonly=on",
            "-virtfs",
            f"local,path={args.vkpeak_dir.resolve()},mount_tag=vkpeak,security_model=none,readonly=on",
            "-kernel",
            str(kernel_path),
            "-initrd",
            str(initramfs_path),
            "-append",
            append_opts,
        ]

        if args.extra_qemu_arg:
            qemu_args += args.extra_qemu_arg

        qemu_cmd = build_qemu_supervisor_cmd(qemu_args, need_sudo=need_sudo, qemu_timeout=qemu_timeout)
        if vfio_reservation is not None:
            vfio_reservation.arm_for_qemu(
                pidfile=pidfile,
                marker=str(initramfs_path),
                use_sudo=need_sudo,
            )

        t0 = time.monotonic()
        timed_out = False
        qemu_cmd_returned = False
        child_started = False
        proc: subprocess.Popen[str] | None = None
        try:
            proc = subprocess.Popen(
                qemu_cmd,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            child_started = True
            try:
                stdout, stderr = proc.communicate(timeout=qemu_timeout + 20)
                qemu_cmd_returned = True
                serial = (stdout or "") + (stderr or "")
                qemu_rc = proc.returncode
                if qemu_rc == 124 or (qemu_rc == 137 and (time.monotonic() - t0) >= max(1, qemu_timeout - 1)):
                    timed_out = True
                    qemu_rc = None
            except subprocess.TimeoutExpired as exc:
                timed_out = True
                try:
                    proc.kill()
                except OSError:
                    # e.g. PermissionError killing a sudo-elevated child; ensure_qemu_exited()
                    # handles privileged pidfd signaling or retains the VFIO lock.
                    pass
                try:
                    stdout, stderr = proc.communicate(timeout=5)
                except (subprocess.TimeoutExpired, OSError):
                    stdout = exc.stdout.decode(errors="replace") if isinstance(exc.stdout, bytes) else (exc.stdout or "")
                    stderr = exc.stderr.decode(errors="replace") if isinstance(exc.stderr, bytes) else (exc.stderr or "")
                serial = (stdout or "") + (stderr or "")
                qemu_rc = None
        finally:
            if proc is not None:
                for stream in (proc.stdout, proc.stderr):
                    if stream is not None:
                        try:
                            stream.close()
                        except OSError:
                            pass
            if child_started:
                try:
                    ensure_qemu_exited(
                        pidfile,
                        marker=str(initramfs_path),
                        use_sudo=need_sudo,
                        require_confirmed_exit=not qemu_cmd_returned,
                    )
                except QemuStillAliveError as exc:
                    if vfio_reservation is not None:
                        vfio_reservation.transfer_to_supervisor(
                            exc.pid,
                            str(initramfs_path),
                            pidfile=pidfile,
                            use_sudo=need_sudo,
                        )
                    raise
                except Exception:
                    pid_candidate = _read_pidfile_best_effort(pidfile)
                    unconfirmed = (
                        (pid_candidate is not None and _inspect_qemu_pid(pid_candidate, str(initramfs_path)) in ("match", "unreadable"))
                        or (pid_candidate is None and not qemu_cmd_returned)
                    )
                    if unconfirmed and vfio_reservation is not None:
                        vfio_reservation.transfer_to_supervisor(
                            pid_candidate,
                            str(initramfs_path),
                            pidfile=pidfile,
                            use_sudo=need_sudo,
                        )
                    raise
        elapsed_ms = round((time.monotonic() - t0) * 1000.0, 1)

    log_out.parent.mkdir(parents=True, exist_ok=True)
    log_out.write_text(serial)

    sections = extract_sections(serial)
    boot_ok = "VGPU_VKPEAK_BOOT_OK" in serial
    kvm_visible = parse_kv_int(serial, "KVM_CPUID_VISIBLE")

    report: dict[str, object] = {
        "mode": mode,
        "suite": args.suite,
        "vfio_bdf": args.vfio_bdf,
        "kernel": str(kernel_path),
        "kernel_release": guest_kver,
        "vkpeak_bin": str(vkpeak_bin),
        "workspace": str(out_dir),
        "elapsed_ms": elapsed_ms,
        "timed_out": timed_out,
        "qemu_rc": qemu_rc,
        "boot_ok": boot_ok,
        "kvm_hidden": (kvm_visible == 0) if kvm_visible is not None else None,
        "log": str(log_out),
    }

    if mode == "no-gpu":
        nv_ver = parse_kv_str(serial, "MODINFO_NVIDIA_VERSION")
        smi_ok = parse_kv_int(serial, "NVIDIA_SMI_HELP_OK") == 1
        vkinfo_ok = parse_kv_int(serial, "VULKANINFO_HELP_OK") == 1
        vkpeak_usage_ok = parse_kv_int(serial, "VKPEAK_USAGE_OK") == 1
        nv_icd_load_ok = parse_kv_int(serial, "NVIDIA_ICD_LOAD_OK") == 1
        vkpeak_link_ok = parse_kv_int(serial, "VKPEAK_VULKAN_LINK_OK") == 1
        vkmark_ok = parse_kv_int(serial, "VKMARK_HELP_OK") == 1
        vkmark_winsys_dir_ok = parse_kv_int(serial, "VKMARK_WINSYS_DIR_OK") == 1
        eglinfo_ok = parse_kv_int(serial, "EGLINFO_HELP_OK") == 1
        glmark2_ok = parse_kv_int(serial, "GLMARK2_HELP_OK") == 1
        glmark2_drm_ok = parse_kv_int(serial, "GLMARK2_DRM_HELP_OK") == 1
        guest_pass = "VGPU_VKPEAK_NO_GPU_PASS" in serial

        passed = (
            not timed_out
            and qemu_rc == 0
            and boot_ok
            and guest_pass
            and bool(nv_ver)
            and smi_ok
            and vkinfo_ok
            and vkpeak_usage_ok
            and nv_icd_load_ok
            and vkpeak_link_ok
            and vkmark_ok
            and eglinfo_ok
            and glmark2_ok
        )
        report.update(
            {
                "passed": passed,
                "nvidia_version": nv_ver,
                "nvidia_smi_bin": parse_kv_str(serial, "NVIDIA_SMI_BIN"),
                "vulkaninfo_bin": parse_kv_str(serial, "VULKANINFO_BIN"),
                "vkpeak_guest_bin": parse_kv_str(serial, "VKPEAK_BIN"),
                "vkmark_guest_bin": parse_kv_str(serial, "VKMARK_BIN"),
                "eglinfo_guest_bin": parse_kv_str(serial, "EGLINFO_BIN"),
                "glmark2_guest_bin": parse_kv_str(serial, "GLMARK2_BIN"),
                "glmark2_drm_guest_bin": parse_kv_str(serial, "GLMARK2_DRM_BIN"),
                "glmark2_es2_drm_guest_bin": parse_kv_str(serial, "GLMARK2_ES2_DRM_BIN"),
                "nvidia_smi_help_ok": smi_ok,
                "vulkaninfo_help_ok": vkinfo_ok,
                "vkpeak_usage_ok": vkpeak_usage_ok,
                "nvidia_icd_load_ok": nv_icd_load_ok,
                "vkpeak_vulkan_link_ok": vkpeak_link_ok,
                "vkmark_help_ok": vkmark_ok,
                "vkmark_winsys_dir_ok": vkmark_winsys_dir_ok,
                "eglinfo_help_ok": eglinfo_ok,
                "glmark2_help_ok": glmark2_ok,
                "glmark2_drm_help_ok": glmark2_drm_ok,
                "sections": sections,
            }
        )
    else:
        modprobe_rc = parse_kv_int(serial, "MODPROBE_NVIDIA_RC")
        smi_rc = parse_kv_int(serial, "NVIDIA_SMI_RC")
        vkinfo_rc = parse_kv_int(serial, "VULKANINFO_RC")
        vkpeak_rc = parse_kv_int(serial, "VKPEAK_RC")
        rmmod_rc = parse_kv_int(serial, "RMMOD_NVIDIA_RC")
        done_marker = "VGPU_VKPEAK_GPU_DONE" in serial

        vkpeak_parsed = parse_vkpeak_metrics(sections.get("VKPEAK", ""))
        nvidia_icd_json = parse_kv_str(serial, "NVIDIA_ICD_JSON")
        nvidia_icd_missing = parse_kv_int(serial, "NVIDIA_ICD_MISSING") == 1
        vkinfo_section = sections.get("VULKANINFO", "")
        vkinfo_nvidia_ok = "nvidia" in vkinfo_section.lower()
        vkpeak_device = str(vkpeak_parsed.get("device") or "")
        vkpeak_nvidia_ok = "nvidia" in vkpeak_device.lower()
        vulkan_nvidia_ok = (
            bool(nvidia_icd_json)
            and not nvidia_icd_missing
            and vkinfo_nvidia_ok
            and vkpeak_nvidia_ok
        )

        extra_mod_rcs = {
            mod: parse_kv_int(serial, f"MODPROBE_{mod.upper()}_RC")
            for mod in extra_modules
        }
        extra_mods_ok = all(rc == 0 for rc in extra_mod_rcs.values())

        eglinfo_rc: int | None = None
        eglinfo_parsed: dict[str, object] | None = None
        glmark2_rc: int | None = None
        glmark2_parsed: dict[str, object] | None = None
        gl_ok = True
        if run_gl:
            eglinfo_rc = parse_kv_int(serial, "EGLINFO_RC")
            eglinfo_parsed = parse_eglinfo(sections.get("EGLINFO", ""))
            glmark2_rc = parse_kv_int(serial, "GLMARK2_RC")
            glmark2_parsed = parse_glmark2(sections.get("GLMARK2", ""))
            glmark2_has_scenes = bool(glmark2_parsed.get("scenes"))
            gl_ok = (
                (eglinfo_rc == 0)
                and (glmark2_rc == 0)
                and not glmark2_parsed.get("nvidia_drm_missing")
                and glmark2_parsed["nvidia_renderer"]
                and glmark2_has_scenes
            )

        vkmark_rc: int | None = None
        vkmark_parsed: dict[str, object] | None = None
        vkmark_ok = True
        if run_vkmark:
            vkmark_rc = parse_kv_int(serial, "VKMARK_RC")
            vkmark_parsed = parse_vkmark(sections.get("VKMARK", ""))
            vkmark_has_scenes = bool(vkmark_parsed.get("scenes"))
            if vkmark_rc == 0 and vkmark_has_scenes and vkmark_parsed["nvidia_renderer"]:
                vkmark_ok = True
            elif vkmark_rc != 0 and vkmark_parsed.get("unsupported") and not args.require_vkmark:
                vkmark_ok = True
            else:
                vkmark_ok = False

        passed = (
            not timed_out
            and qemu_rc == 0
            and boot_ok
            and done_marker
            and modprobe_rc == 0
            and extra_mods_ok
            and smi_rc == 0
            and vkinfo_rc == 0
            and vkpeak_rc == 0
            and vkpeak_parsed["measured"]
            and vulkan_nvidia_ok
            and gl_ok
            and vkmark_ok
            and rmmod_rc == 0
        )
        report.update(
            {
                "passed": passed,
                "modprobe_nvidia_rc": modprobe_rc,
                "extra_module_rcs": extra_mod_rcs,
                "nvidia_smi_rc": smi_rc,
                "nvidia_icd_json": nvidia_icd_json,
                "vulkan_nvidia_ok": vulkan_nvidia_ok,
                "vulkaninfo_rc": vkinfo_rc,
                "vkpeak_rc": vkpeak_rc,
                "vkpeak": vkpeak_parsed,
                "run_gl": run_gl,
                "eglinfo_rc": eglinfo_rc,
                "eglinfo": eglinfo_parsed,
                "glmark2_rc": glmark2_rc,
                "glmark2": glmark2_parsed,
                "run_vkmark": run_vkmark,
                "vkmark_rc": vkmark_rc,
                "vkmark": vkmark_parsed,
                "rmmod_nvidia_rc": rmmod_rc,
                "sections": sections,
            }
        )

    json_out.parent.mkdir(parents=True, exist_ok=True)
    json_out.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report, indent=2))
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
