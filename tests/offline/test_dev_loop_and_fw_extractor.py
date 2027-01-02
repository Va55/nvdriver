#!/usr/bin/env python3
"""Offline tests for development scripts and the GV100 firmware extractor."""
from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor, as_completed
import contextlib
import errno
import fcntl
import hashlib
import importlib.util
import itertools
import os
from pathlib import Path
import re
import shutil
import signal
import stat
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
import zlib

if __package__:
    from . import processes, stop_signals
else:
    import processes
    import stop_signals

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "tools"))

import gpu_binding  # noqa: E402

HANG_TIMEOUT = 60  # seconds; only ends a hung script: validate_all.sh runs these tests next to compilers
BIND_HOST_PATHS = re.compile(r"/run/\.containerenv|/\.dockerenv|/(?:dev|sys|proc)/")
RELOAD_HOST_PATHS = re.compile(r"/(?:dev|sys|proc|run)/")
CAPTURE_HOST_PATHS = re.compile(r"/(?:dev|sys|proc)/")


def sandboxed_paths(source: str, root: Path, paths: re.Pattern[str]) -> str:
    """Prefix only original host paths, even when TMPDIR itself contains /dev/ or /run/."""
    return paths.sub(lambda m: f"{root}{m.group(0)}", source)


def install_reload(root: Path) -> Path:
    """tools/dev_reload.sh and the scripts of its own that it needs, with the host paths moved under the fixture root."""
    for name in ("dev_reload.sh", "dev_reload_device.sh", "dev_reload_locked.sh"):
        (root / "tools" / name).write_text(sandboxed_paths((REPO / "tools" / name).read_text(), root, RELOAD_HOST_PATHS))
    return root / "tools/dev_reload.sh"


def sandboxed_bind_script(root: Path) -> str:
    """tools/bind_dev_nodes.sh with its fixed host paths moved under the fixture root.

    The container markers move too, so --bind sees the fixture's markers rather than those of
    the host running the tests (a container CI runner would otherwise trip the namespace guard).
    One pass, so a fixture root whose own path holds one of these tokens is not rewritten again.
    """
    source = (REPO / "tools/bind_dev_nodes.sh").read_text()
    return sandboxed_paths(source, root, BIND_HOST_PATHS)


STOCK_OBJ = Path("/usr/src/nvidia-580.178.04/nvidia/nv-kernel.o_binary")


def build_minimal_ko(
    *,
    exports=(),
    defined_only=(),
    crcs=None,
    undef=(),
    versions=None,
    compact_versions=None,
    ext_versions=None,
    note: str = "",
    include_symtab: bool = True,
) -> bytes:
    """Build a minimal little-endian ELF64 .ko for offline ABI validator tests."""
    crcs = crcs or {}
    versions = versions or {}
    compact_versions = compact_versions or {}
    ext_versions = ext_versions or {}

    def add_str(buf: bytearray, text: str) -> int:
        off = len(buf)
        buf.extend(text.encode("ascii") + b"\x00")
        return off

    shstr = bytearray(b"\x00")
    sec_names = [".shstrtab", ".strtab"]
    if include_symtab:
        sec_names.append(".symtab")
    sec_names += ["__kcrctab", "__ksymtab", ".comment"]
    if versions or compact_versions:
        sec_names.append("__versions")
    if ext_versions:
        sec_names += ["__version_ext_names", "__version_ext_crcs"]
    sh_names = {n: add_str(shstr, n) for n in sec_names}

    strtab = bytearray(b"\x00")
    kcrctab = bytearray()
    ksymtab = bytearray()
    syms = [struct.pack("<IBBHQQ", 0, 0, 0, 0, 0, 0)]  # STN_UNDEF
    for name in list(exports) + list(defined_only):
        no = add_str(strtab, name)
        syms.append(struct.pack("<IBBHQQ", no, 0x10, 0, 1, 0, 0))  # STB_GLOBAL, defined
    for name in exports:
        no = add_str(strtab, f"__ksymtab_{name}")
        off = len(ksymtab)
        ksymtab.extend(b"\x00" * 12)
        syms.append(struct.pack("<IBBHQQ", no, 0x10, 0, 5, off, 12))  # section 5 = __ksymtab
    for name, crc in crcs.items():
        no = add_str(strtab, f"__crc_{name}")
        val_off = len(kcrctab)
        kcrctab.extend(struct.pack("<I", crc & 0xFFFFFFFF))
        syms.append(struct.pack("<IBBHQQ", no, 0x10, 0, 4, val_off, 4))  # section 4 = __kcrctab
    for name in undef:
        no = add_str(strtab, name)
        syms.append(struct.pack("<IBBHQQ", no, 0x10, 0, 0, 0, 0))  # SHN_UNDEF
    symtab = b"".join(syms)
    comment = (b"\n" + note.encode("ascii") + b"\n") if note else b""

    sections = [
        (".shstrtab", 3, 0, 0, 0, 1, 0, bytes(shstr)),
        (".strtab", 3, 0, 0, 0, 1, 0, bytes(strtab)),
    ]
    if include_symtab:
        sections.append((".symtab", 2, 0, 2, 1, 8, 24, symtab))
    sections += [
        ("__kcrctab", 1, 2, 0, 0, 4, 0, bytes(kcrctab)),
        ("__ksymtab", 1, 2, 0, 0, 4, 0, bytes(ksymtab)),
        (".comment", 1, 0, 0, 0, 1, 0, comment),
    ]
    if compact_versions:
        ver_bytes = bytearray()
        for name, crc in compact_versions.items():
            raw = name.encode("ascii") + b"\x00"
            rec_len = (8 + len(raw) + 3) & ~3
            ver_bytes.extend(struct.pack("<II", rec_len, crc & 0xFFFFFFFF) + raw.ljust(rec_len - 8, b"\x00"))
        sections.append(("__versions", 1, 2, 0, 0, 4, 0, bytes(ver_bytes)))
    elif versions:
        ver_bytes = bytearray()
        for name, crc in versions.items():
            raw = name.encode("ascii")[:55]
            ver_bytes.extend(struct.pack("<Q", crc & 0xFFFFFFFF) + raw.ljust(56, b"\x00"))
        sections.append(("__versions", 1, 2, 0, 0, 32, 0, bytes(ver_bytes)))
    if ext_versions:
        names_b = bytearray()
        crcs_b = bytearray()
        for name, crc in ext_versions.items():
            names_b.extend(name.encode("ascii") + b"\x00")
            crcs_b.extend(struct.pack("<I", crc & 0xFFFFFFFF))
        sections.append(("__version_ext_names", 1, 2, 0, 0, 1, 0, bytes(names_b)))
        sections.append(("__version_ext_crcs", 1, 2, 0, 0, 4, 0, bytes(crcs_b)))

    body = bytearray(64)
    shdrs = [struct.pack("<IIQQQQIIQQ", 0, 0, 0, 0, 0, 0, 0, 0, 0, 0)]
    for name, stype, flags, link, info, align, entsize, blob in sections:
        while len(body) % max(align, 8):
            body.append(0)
        off = len(body)
        body.extend(blob)
        shdrs.append(
            struct.pack("<IIQQQQIIQQ", sh_names[name], stype, flags, 0, off, len(blob), link, info, align, entsize)
        )
    while len(body) % 8:
        body.append(0)
    shoff = len(body)
    ehdr = struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01" + b"\x00" * 9,
        1, 62, 1, 0, 0, shoff, 0, 64, 0, 0, 64, len(shdrs), 1,
    )
    body[0:64] = ehdr
    body.extend(b"".join(shdrs))
    return bytes(body)


class TestDevLoopScripts(unittest.TestCase):
    def test_sandbox_paths_do_not_rewrite_the_fixture_root(self):
        source = "/sys/module /proc/modules /dev/nvidia0 /run/lock"
        for root in (Path("/dev/shm/fixture"), Path("/run/user/1000/fixture")):
            with self.subTest(root=root):
                common = f"{root}/sys/module {root}/proc/modules {root}/dev/nvidia0"
                self.assertEqual(sandboxed_paths(source, root, RELOAD_HOST_PATHS),
                                 f"{common} {root}/run/lock")
                self.assertEqual(sandboxed_paths(source, root, CAPTURE_HOST_PATHS),
                                 f"{common} /run/lock")

    def test_shell_syntax_valid(self):
        for rel in ("tools/dev_mode.sh", "tools/dev_health.sh", "tools/dev_reload.sh", "tools/dev_reload_locked.sh", "tools/dev_reload_device.sh", "tools/to_end.sh"):
            proc = subprocess.run(["sh", "-n", str(REPO / rel)], check=False, capture_output=True, text=True)
            self.assertEqual(proc.returncode, 0, f"{rel} syntax error: {proc.stderr}")

    def test_dev_mode_and_health_reject_bad_args(self):
        for cmd in (
            ["sh", str(REPO / "tools/dev_mode.sh"), "bogus"],
            ["sh", str(REPO / "tools/dev_mode.sh"), "status", "extra"],
            ["sh", str(REPO / "tools/dev_health.sh"), "bogus"],
            ["sh", str(REPO / "tools/dev_health.sh"), "pre", "extra"],
        ):
            proc = subprocess.run(cmd, check=False, capture_output=True, text=True)
            self.assertEqual(proc.returncode, 2, f"expected exit 2 for {cmd}, got {proc.returncode}")

    def test_dev_reload_rejects_malformed_and_missing_bdf(self):
        # Whatever is in this host: no real device, no real sudo.
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            for path in ("sys/bus/pci/devices", "tools", "bin"):
                (root / path).mkdir(parents=True)
            (root / "tools/with_host_lock.py").symlink_to(REPO / "tools/with_host_lock.py")
            script = install_reload(root)
            (root / "bin/sudo").write_text(f"#!/bin/sh\necho \"$*\" >> '{root}/sudo-ran'\nexit 97\n")
            (root / "bin/sudo").chmod(0o755)
            for bad_bdf in ("", "0000:01:00.0/../../x", "ZZZZ:01:00.0", "0000:ff:1f.7"):
                with self.subTest(bdf=bad_bdf):
                    proc = subprocess.run(["sh", str(script)], check=False, capture_output=True, text=True, timeout=HANG_TIMEOUT,
                                          env={**os.environ, "NV_RS_DEV_RELOAD_BDF": bad_bdf, "PATH": f"{root}/bin:{os.defpath}"})
                    self.assertEqual(proc.returncode, 2, proc.stderr)
                    self.assertIn("refusing: ", proc.stderr)
                    self.assertFalse((root / "sudo-ran").exists())

    def exercise_reload(self, aliases="nvidia-uvm", snapshot_status=0, unbind_status=0,
                        display_failure=None, persisted=False, bind_status=0, health_status=0,
                        start_status=0, verify_status=0, insmod_status=0,
                        fresh=False, display_status=None, restore_health_status=0,
                        start_timeout=False, settle_status=0, restore_state="live",
                        load_state="loaded", activity=None, stop_status=0, bridges=(),
                        missing_bridge_ko=False, flat_bridges=False, bridge_holders=None,
                        loaded_srcversion=None, rebuilt_srcversion=None, bridge_insmod_fail="",
                        core_holders=(), core_rmmod_fail=False, live_uvm="Y",
                        extra_args=("uvm_sysfs_compat=0",),
                        drm_loaded=False, drm_loaded_srcversion=None,
                        drm_rebuilt_srcversion=None, drm_params=None,
                        dkms_modules=None, mutate_on_rmmod=None,
                        mutate_between_stage=False, vermagic_map=None,
                        elf_modules=None, hide_tools=(), lock_fault="",
                        hold_lock=False, lock_symlink=None,
                        check_lock_mode=False, other_gpu=None, stuck=None, stop=None, late=0, lead=(), inherited=None, gone=False,
                        selected_bound=False, late_gpu=None, helper="loaded",
                        helper_srcversion="HELPER", old_helper=None, late_srcversion=None,
                        failing_read="", direct=None):
        """late_gpu is (command, address): another GPU is bound to nvidia_rs when sudo runs the command.
        stuck is a command that does not end. stop is a signal to the whole process group while it runs. After SIGTERM and
        SIGHUP the command goes on because it ignores them, after SIGKILL because sudo gave it a session of its own.
        late are the seconds before the stuck command is there. lead are arguments before the module.
        inherited: the script has an open lock file with the exclusive lock from its parent, a "file", a "link" to one, or a "directory".
        gone: the device vanishes while the script waits for the lock.
        direct: somebody starts dev_reload_locked.sh by hand, with this as the token of a run.

        helper is the state of nvidia_rs_dma_retention: "loaded", "pinned" (it holds a retained PCI claim), "late" (it
        gets one when the core goes), "stuck" (rmmod fails without a claim), "unknown" (its count cannot be read),
        "unreadable" (the same, from the unload of the core on), "absent" (not loaded, as in a fresh load)
        or "missing" (not built). helper_srcversion is what the kernel says about the loaded one, HELPER for the one
        in the build tree and None for a kernel that says nothing. late_srcversion is what it says after the unload of
        the core. old_helper is an installed copy. failing_read: the read of the identity of the loaded helper ("cat")
        or of its copy ("modinfo") prints the right one, but ends with an error; cat only after the unload of the core."""
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tools = root / "tools"
            tools.mkdir()
            for tool in ("check_module_pair.py", "dma_retention.py", "with_host_lock.py", "with_child_lock.py", "to_end.sh"):
                (tools / tool).symlink_to(REPO / "tools" / tool)
            bin_dir = root / "bin"
            bin_dir.mkdir()
            (root / "dev").mkdir()
            (root / "run").mkdir()
            tmp_dir = root / "tmp"
            tmp_dir.mkdir()
            bdf = "0000:01:00.0"
            (root / "sys/bus/pci/devices" / bdf).mkdir(parents=True)
            if other_gpu:
                (root / "sys/bus/pci/drivers/nvidia_rs" / other_gpu).mkdir(parents=True)
            if selected_bound:
                (root / "sys/bus/pci/drivers/nvidia_rs" / bdf).mkdir(parents=True)
            params = root / "sys/module/nvidia_rs/parameters"
            if not fresh:
                params.mkdir(parents=True)
                (params / "uvm_sysfs_compat").write_text(live_uvm)
                (params.parent / "initstate").write_text("live\n")
            vm = vermagic_map or {}
            if display_status is not None:
                (root / "sys/module/nvidia_rs_modeset").mkdir(parents=True)
                ms_body = "payload=modeset-new\n"
                if "nvidia_rs_modeset" in vm:
                    ms_body += f"vermagic={vm['nvidia_rs_modeset']}\n"
                (root / "nvidia_rs_modeset.ko").write_bytes(build_minimal_ko(note=ms_body))
            if display_failure:
                module, status = display_failure
                (root / "sys/module" / module).mkdir(parents=True, exist_ok=True)
                (root / f"{module}.ko").write_bytes(build_minimal_ko(note=f"payload={module}-new\n"))
            if drm_loaded:
                drm_sys = root / "sys/module/nvidia_rs_drm"
                drm_sys.mkdir(parents=True, exist_ok=True)
                if drm_loaded_srcversion:
                    (drm_sys / "srcversion").write_text(drm_loaded_srcversion + "\n")
                if drm_params:
                    (drm_sys / "parameters").mkdir(exist_ok=True)
                    for k, v in drm_params.items():
                        (drm_sys / "parameters" / k).write_text(v + "\n")
                drm_body = "payload=drm-new\n"
                if drm_rebuilt_srcversion:
                    drm_body += f"srcversion={drm_rebuilt_srcversion}\n"
                if "nvidia_rs_drm" in vm:
                    drm_body += f"vermagic={vm['nvidia_rs_drm']}\n"
                (root / "nvidia_rs_drm.ko").write_bytes(build_minimal_ko(note=drm_body))
            if dkms_modules:
                dkms_dir = root / "dkms"
                dkms_dir.mkdir()
                for mod, info in dkms_modules.items():
                    suffix, srcver, payload = info
                    (dkms_dir / f"{mod}{suffix}").write_text(
                        f"payload={payload}\nsrcversion={srcver}\n"
                    )
            for bridge in bridges:
                (root / "sys/module" / bridge).mkdir(parents=True)
                sub = "uvm_bridge" if bridge == "nvidia_rs_uvm_bridge" else "modeset_bridge"
                ko_dir = root if flat_bridges else root / sub
                origin_tag = "flat" if flat_bridges else sub
                if not missing_bridge_ko:
                    ko_dir.mkdir(exist_ok=True)
                    body = f"payload=bridge-new:{origin_tag}/{bridge}.ko\n"
                    if rebuilt_srcversion:
                        body += f"srcversion={rebuilt_srcversion}\n"
                    if bridge in vm:
                        body += f"vermagic={vm[bridge]}\n"
                    (ko_dir / f"{bridge}.ko").write_bytes(build_minimal_ko(note=body))
                if loaded_srcversion:
                    (root / "sys/module" / bridge / "srcversion").write_text(loaded_srcversion + "\n")
                for holder in (bridge_holders or {}).get(bridge, ()):
                    (root / "sys/module" / bridge / "holders" / holder).mkdir(parents=True)
            for holder in core_holders:
                (root / "sys/module/nvidia_rs/holders" / holder).mkdir(parents=True)
            core_body = "payload=core-new\n"
            if "nvidia_rs" in vm:
                core_body += f"vermagic={vm['nvidia_rs']}\n"
            (root / "driver.ko").write_bytes(build_minimal_ko(note=core_body))
            helper_body = "payload=helper-new\nsrcversion=HELPER\n"
            if helper_vm := vm.get("nvidia_rs_dma_retention", vm.get("nvidia_rs")):
                helper_body += f"vermagic={helper_vm}\n"
            if helper != "missing":
                (root / "nvidia_rs_dma_retention.ko").write_bytes(build_minimal_ko(note=helper_body))
            if helper in ("pinned", "late", "stuck", "unknown", "unreadable") or helper == "loaded" and not fresh:
                helper_sys = root / "sys/module/nvidia_rs_dma_retention"
                (helper_sys / "holders").mkdir(parents=True)
                if not fresh:
                    (helper_sys / "holders/nvidia_rs").touch()
                (helper_sys / "refcnt").write_text(
                    "?" if helper == "unknown" else f"{int(not fresh) + int(helper == 'pinned')}\n")
                if helper_srcversion:
                    (helper_sys / "srcversion").write_text(helper_srcversion + "\n")
            if elf_modules:
                for rel_name, blob in elf_modules.items():
                    (root / rel_name).write_bytes(blob)
            if old_helper:
                (root / "dkms").mkdir()
                (root / "dkms/nvidia_rs_dma_retention.ko").write_bytes(old_helper)
            (tools / "dev_health.sh").write_text(
                'printf "health:%s\\n" "$1" >> "$TEST_ROOT/services.log"\n'
                'if [ "$1" = pre ]; then\n'
                '  if [ -e "$TEST_ROOT/pre_seen" ]; then\n'
                '    module="$TEST_ROOT/sys/module/nvidia_rs"\n'
                '    if [ "$TEST_RESTORE_STATE" = missing ]; then rm -r "$module";\n'
                '    elif [ -d "$module" ]; then printf "%s\\n" "$TEST_RESTORE_STATE" > "$module/initstate"; fi\n'
                '    exit "$TEST_RESTORE_HEALTH_STATUS"\n'
                '  fi\n'
                '  touch "$TEST_ROOT/pre_seen"\n'
                'fi\n'
                '[ "$1" != post ] || exit "$TEST_HEALTH_STATUS"\n')
            script = install_reload(root)
            source = (tools / "dev_reload_locked.sh").read_text()
            if mutate_between_stage:
                # Simulate a concurrent build overwriting driver.ko right after driver.ko is
                # copied and before dependent modules are copied.
                source = source.replace(
                    'stage_new_ko "$KO" "$KO_SNAP"\n',
                    'stage_new_ko "$KO" "$KO_SNAP"\n'
                    'printf "payload=MUTATED-MID-STAGE\\n" > "$KO"\n',
                    1,
                )
            if display_failure:
                # Inject a wait result only for the targeted display module; other modules
                # (bridges and any display module unloaded earlier) still run fake rmmod so
                # /sys/module/<mod> transitions are verified.
                source = source.replace("SAVED_ALIASES=\n",
                    'rmmod_wait() { echo "fixture-rmmod:$1" >&2\n'
                    '  if [ "$1" = "$TEST_DISPLAY_FAIL_MOD" ]; then return "$TEST_DISPLAY_RC"; fi\n'
                    '  change rmmod "$1" || return 1\n'
                    '  [ -e "' + str(root) + '/sys/module/$1" ] && return 1\n'
                    '  return 0; }\n'
                    'SAVED_ALIASES=\n', 1)
            (tools / "dev_reload_locked.sh").write_text(source)
            processes.write_stand_in(root / "stand-in", root)
            commands = {
                # Like the real one it closes descriptors. What with_child_lock.py runs comes back here, under its lock.
                "sudo": 'echo "$*" >> "$TEST_ROOT/sudo-ran"\n'
                'case "$2" in */with_child_lock.py)\n'
                '  for fd in 3 4 5 6 7 8 9; do eval "exec $fd>&-"; done\n'
                '  tool=$2 lock=$3 run=$4; shift 4; exec python3 "$tool" "$lock" "$run" "$0" "$@" ;;\n'
                'esac\n'
                'printf "sudo:%s\\n" "$*" >&2\n'
                'lock="$TEST_ROOT/run/nv-rs-dev-reload.lock"\n'
                # Somebody has to have the lock $1. An error of flock is not that.
                'locked() { rc=0; flock -n -E 99 "$1" true || rc=$?; [ "$rc" = 99 ] || echo "$rc: $1: $command" >> "$TEST_ROOT/unlocked"; }\n'
                'command="$*"\n'
                'case "$1" in tee|insmod|rmmod) locked "$lock.child" ;; esac\n'
                'case "$2" in\n'
                '*/take_host_lock.py) [ "$TEST_GONE" = 0 ] || rm -r "$TEST_ROOT/sys/bus/pci/devices/$NV_RS_DEV_RELOAD_BDF"\n'
                '  [ -n "$TEST_LOCK_FAULT" ] || exec python3 "$2" "$lock"\n'
                '  exec python3 "$TEST_ROOT/fault.py" "$2" "$lock" ;;\n'
                '*) locked "$lock" ;;\n'
                'esac\n'
                'case "$*" in "$TEST_STUCK"*)\n'
                '  /bin/sleep "$TEST_LATE"; exec "$TEST_ROOT/stand-in" ;;\n'
                'esac\n'
                'case "$*" in "$TEST_LATE_AT"*) mkdir -p "$TEST_ROOT/sys/bus/pci/drivers/nvidia_rs/$TEST_LATE_GPU" ;; esac\n'
                'case "$1" in\n'
                'tee) read -r gpu; printf "tee:%s:%s\\n" "${2##*/}" "$gpu" >&2; rmdir "${2%/*}/$gpu" ;;\n'
                'rmmod) [ -d "$TEST_ROOT/sys/module/$2" ] || exit 1\n'
                '[ "$2" != nvidia_rs ] || [ "$TEST_CORE_RMMOD_FAIL" = 0 ] || exit 1\n'
                'h="$TEST_ROOT/sys/module/nvidia_rs_dma_retention"\n'
                'if [ "$2" = nvidia_rs_dma_retention ]; then\n'
                '  [ "$(cat "$h/refcnt")" = 0 ] && [ "$TEST_HELPER" != stuck ] || exit 1\n'
                'fi\n'
                'rm -r "$TEST_ROOT/sys/module/$2"\n'
                'if [ "$2" = nvidia_rs ] && [ -d "$h" ]; then\n'
                '  rm "$h/holders/nvidia_rs"; [ "$TEST_HELPER" = late ] || echo $(($(cat "$h/refcnt") - 1)) > "$h/refcnt"\n'
                '  [ "$TEST_HELPER" != unreadable ] || rm "$h/refcnt"\n'
                '  [ -z "${TEST_LATE_SRCVERSION+x}" ] || echo "$TEST_LATE_SRCVERSION" > "$h/srcversion"\n'
                'fi\n'
                'if [ -n "$TEST_MUTATE_ON_RMMOD" ] && [ "$2" = "$TEST_MUTATE_ON_RMMOD" ]; then\n'
                '  for mf in "$TEST_ROOT/driver.ko" "$TEST_ROOT/nvidia_rs_dma_retention.ko" "$TEST_ROOT/nvidia_rs_modeset.ko" '
                '"$TEST_ROOT/nvidia_rs_drm.ko" "$TEST_ROOT/uvm_bridge/nvidia_rs_uvm_bridge.ko" '
                '"$TEST_ROOT/modeset_bridge/nvidia_rs_modeset_bridge.ko" '
                '"$TEST_ROOT/nvidia_rs_uvm_bridge.ko" "$TEST_ROOT/nvidia_rs_modeset_bridge.ko"; do\n'
                '    if [ -f "$mf" ]; then printf "payload=MUTATED\\nsrcversion=MUTATED\\n" > "$mf"; fi\n'
                '  done\n'
                'fi ;;\n'
                'insmod) [ -f "$2" ] && [ -r "$2" ] || exit 2\n'
                'base=$(basename "$2")\n'
                'case "$base" in\n'
                '  driver.ko) mod=nvidia_rs ;;\n'
                '  *.ko.*) mod=${base%%.ko.*} ;;\n'
                '  *.ko) mod=${base%.ko} ;;\n'
                '  *) mod=$base ;;\n'
                'esac\n'
                '[ ! -e "$TEST_ROOT/sys/module/$mod" ] || exit 17\n'
                'payload=$(grep -a -m1 "^payload=" "$2" 2>/dev/null || true)\n'
                'if [ -n "$payload" ]; then printf "insmod-payload:%s:%s\\n" "$mod" "$payload" >&2; fi\n'
                'printf "%s\\n" "$*"\n'
                'case "$mod" in\n'
                '  nvidia_rs_modeset) [ "$TEST_DISPLAY_STATUS" -eq 0 ] || exit "$TEST_DISPLAY_STATUS" ;;\n'
                '  *_bridge) if [ "$TEST_BRIDGE_FAIL" = "$mod" ]; then exit 1; fi ;;\n'
                '  nvidia_rs) [ "$TEST_INSMOD_STATUS" -eq 0 ] || exit "$TEST_INSMOD_STATUS" ;;\n'
                'esac\n'
                'mkdir -p "$TEST_ROOT/sys/module/$mod"\n'
                'if [ "$mod" = nvidia_rs_dma_retention ]; then\n'
                '  mkdir "$TEST_ROOT/sys/module/$mod/holders"; echo 0 > "$TEST_ROOT/sys/module/$mod/refcnt"\n'
                'fi\n'
                'if [ "$mod" = nvidia_rs ]; then\n'
                '  printf "live\\n" > "$TEST_ROOT/sys/module/nvidia_rs/initstate"\n'
                '  touch "$TEST_ROOT/inserted"\n'
                'fi ;;\n'
                'bash) case "$3" in\n'
                '--list-bound) printf "%s\\n" $TEST_ALIASES; exit "$TEST_SNAPSHOT_STATUS" ;;\n'
                '--unbind) printf "%s\\n" "$*"; exit "$TEST_UNBIND_STATUS" ;;\n'
                '--bind) printf "%s\\n" "$*"; exit "$TEST_BIND_STATUS" ;;\n'
                '*) exit 97 ;; esac ;;\n'
                'systemctl|timeout) exec "$@" ;;\n'
                'udevadm) exit "$TEST_SETTLE_STATUS" ;;\n'
                'esac\n',
                "mountpoint": '[ "$2" = "$TEST_ROOT/dev/nvidia-uvm" ]\n',
                "systemctl": 'printf "service:%s\\n" "$*" >> "$TEST_ROOT/services.log"\n'
                'case "$1" in\n'
                'show) case "$3" in\n'
                '  LoadState) echo "$TEST_LOAD_STATE" ;; ActiveState) echo "$TEST_ACTIVITY" ;;\n'
                '  *) exit 97 ;; esac ;;\n'
                'is-active) if [ -e "$TEST_ROOT/restarted" ]; then exit "$TEST_VERIFY_STATUS"; fi\n'
                '  [ "$TEST_PERSISTED" = 1 ] ;;\n'
                'start) touch "$TEST_ROOT/restarted"; exit "$TEST_START_STATUS" ;;\n'
                'stop) exit "$TEST_STOP_STATUS" ;;\nesac\n',
                "timeout": 'printf "timeout:%s %s\\n" "$1" "$2" >> "$TEST_ROOT/services.log"\n'
                'if [ "$*" = "--kill-after=5s 30s systemctl stop nvidia-persistenced" ]; then shift 2; exec "$@"; fi\n'
                '[ "$*" = "--kill-after=5s 30s systemctl start nvidia-persistenced" ] || exit 2\n'
                'shift 2\n'
                'if [ "$TEST_START_TIMEOUT" = 1 ]; then exit 124; fi\n'
                'exec "$@"\n',
                "ls": "exit 0\n",
                # The time limit for a stuck command is over at once, but not before that command is there.
                "sleep": 'case "$TEST_STUCK:$TEST_STOP" in never:*|*:[1-9]*) exec /bin/sleep "$@" ;; esac\n'
                'i=0; while [ ! -e "$TEST_ROOT/stuck.ready" ] && [ "$i" -lt 600 ]; do /bin/sleep 0.05; i=$((i + 1)); done\n',
                # Read srcversion/vermagic embedded in fake .ko files (survives staging copies)
                # and serve installed/DKMS candidates for modinfo -n.
                "modinfo": 'if [ "$1" = -n ]; then\n'
                '  for cand in "$TEST_ROOT/dkms/$2.ko" "$TEST_ROOT/dkms/$2.ko.zst" "$TEST_ROOT/dkms/$2.ko.xz"; do\n'
                '    [ -f "$cand" ] && { printf "%s\\n" "$cand"; exit 0; }\n'
                '  done\n'
                '  exit 1\n'
                'fi\n'
                '[ "$1" = -F ] || exit 1\n'
                'case "$2" in\n'
                'srcversion|vermagic)\n'
                '  case "$TEST_FAILING_READ:$3" in modinfo:*/old/*) grep -a -m1 "^$2=" "$3" | sed "s/^$2=//"; exit 1 ;; esac\n'
                '  val=$(grep -a -m1 "^$2=" "$3" 2>/dev/null | sed "s/^$2=//")\n'
                '  if [ -n "$val" ]; then printf "%s\\n" "$val"; exit 0; fi\n'
                '  cat "$3.$2" 2>/dev/null || exit 1 ;;\n'
                '*) exit 1 ;;\n'
                'esac\n',
            }
            if failing_read == "cat":
                commands["cat"] = ('/bin/cat "$@" || exit\n'
                                   'case "$*" in */nvidia_rs_dma_retention/srcversion) [ -d "$TEST_ROOT/sys/module/nvidia_rs" ] ;; esac\n')
            for name, body in commands.items():
                command = bin_dir / name
                command.write_text("#!/bin/sh\n" + body)
                command.chmod(0o755)
            lock_path = root / "run/nv-rs-dev-reload.lock"
            lock_fd = None
            if lock_symlink is not None:
                target = root / "driver.ko" if lock_symlink == "EXISTING_FILE" else Path(lock_symlink)
                if lock_symlink == "EXISTING_FILE":
                    self.assertTrue(target.exists(), "existing-file symlink target must exist")
                lock_path.symlink_to(target)
            if hide_tools:
                sysbin = root / "sysbin"
                sysbin.mkdir()
                hidden = set(hide_tools)
                for util in (
                    "sh", "basename", "dirname", "date", "flock", "mktemp",
                    "cp", "rm", "mkdir", "cmp", "head", "od", "tr", "cat", "grep", "sed",
                    "sleep", "touch", "tail", "tee", "python3", "readelf",
                ):
                    if util in hidden:
                        continue
                    found = shutil.which(util, path=os.defpath)
                    if found:
                        (sysbin / util).symlink_to(found)
                test_path = f"{bin_dir}:{sysbin}"
            else:
                test_path = f"{bin_dir}:{os.defpath}"
            (root / "fault.py").write_text(  # like a primary lock file of somebody else, or one that stays open to all
                "import errno, os, runpy, sys\nsys.argv.pop(0)\nsys.path.insert(0, os.path.dirname(os.path.realpath(sys.argv[0])))\n"
                "def fails(*_):\n    raise PermissionError(errno.EPERM, 'Operation not permitted')\n"
                "if os.environ['TEST_LOCK_FAULT'] == 'owner':\n    os.geteuid = lambda user=os.geteuid(): user + 1\n"
                "else:\n    os.fchmod = fails\nrunpy.run_path(sys.argv[0], run_name='__main__')\n")
            env = dict(os.environ, PATH=test_path, TEST_ROOT=td, TEST_LOCK_FAULT=lock_fault,
                       TMPDIR=str(tmp_dir),
                       NV_RS_DEV_RELOAD_BDF=bdf, TEST_PERSISTED=str(int(persisted)),
                       TEST_BIND_STATUS=str(bind_status), TEST_HEALTH_STATUS=str(health_status),
                       TEST_START_STATUS=str(start_status), TEST_VERIFY_STATUS=str(verify_status),
                       TEST_INSMOD_STATUS=str(insmod_status),
                       TEST_ALIASES=aliases, TEST_SNAPSHOT_STATUS=str(snapshot_status),
                       TEST_UNBIND_STATUS=str(unbind_status),
                       TEST_DISPLAY_FAIL_MOD=display_failure[0] if display_failure else "",
                       TEST_DISPLAY_RC=str(display_failure[1]) if display_failure else "",
                       TEST_DISPLAY_STATUS=str(display_status or 0),
                       TEST_RESTORE_HEALTH_STATUS=str(restore_health_status),
                       TEST_RESTORE_STATE=restore_state, TEST_LOAD_STATE=load_state,
                       TEST_ACTIVITY=activity or ("active" if persisted else "inactive"),
                       TEST_STOP_STATUS=str(stop_status),
                       TEST_START_TIMEOUT=str(int(start_timeout)), TEST_SETTLE_STATUS=str(settle_status),
                       TEST_BRIDGE_FAIL=bridge_insmod_fail,
                       TEST_CORE_RMMOD_FAIL=str(int(core_rmmod_fail)), TEST_HELPER=helper,
                       TEST_FAILING_READ=failing_read,
                       TEST_MUTATE_ON_RMMOD=mutate_on_rmmod or "",
                       TEST_STUCK=stuck or "never", TEST_STOP=str(int(stop or 0)), TEST_LATE=str(late),
                       TEST_APART=str(int(stop == signal.SIGKILL)), TEST_GONE=str(int(gone)),
                       TEST_LATE_AT=late_gpu[0] if late_gpu else "never",
                       TEST_LATE_GPU=late_gpu[1] if late_gpu else "")
            if late_srcversion is not None:
                env["TEST_LATE_SRCVERSION"] = late_srcversion
            if direct is not None:
                script, lead, env["NV_RS_LOCK_RUN"] = tools / "dev_reload_locked.sh", ("--lock-held",), direct
            inherited_fd = None
            try:
                if inherited:
                    if inherited == "link":
                        lock_path.symlink_to(root / "driver.ko")
                    elif inherited == "directory":
                        lock_path.mkdir()
                    else:
                        lock_path.touch()
                    inherited_fd = os.open(lock_path, os.O_RDONLY)
                    fcntl.flock(inherited_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                if hold_lock:  # "child": the lock of a command that outlived its run. The others are what else is there
                    lock_path.touch()
                    lock_path.chmod(0o644)
                    child = lock_path.with_name(lock_path.name + ".child")
                    if hold_lock == "link":
                        child.symlink_to(root / "driver.ko")
                    elif hold_lock == "dangling":
                        child.symlink_to("nonexistent-target")
                    elif hold_lock == "fifo":
                        os.mkfifo(child)
                    else:
                        child.touch()  # alone it says nothing
                        if hold_lock != "free":
                            lock_fd = os.open(child if hold_lock == "child" else lock_path, os.O_RDONLY)
                            fcntl.flock(lock_fd, (fcntl.LOCK_EX if hold_lock is True else fcntl.LOCK_SH) | fcntl.LOCK_NB)
                # Into files, because a stuck command keeps the output open.
                with open(root / "stdout", "w+") as out, open(root / "stderr", "w+") as err:
                    run = processes.start_group([sys.executable, stop_signals.__file__, "sh", str(script), *lead, "driver.ko", *extra_args],
                                                env=env, stdout=out, stderr=err, pass_fds=[] if inherited_fd is None else [inherited_fd],
                                                cwd=None if direct is None else root)  # dev_reload.sh finds it by itself
                    was_over = False
                    try:
                        if stop:
                            processes.wait_until((root / "stuck.ready").exists, HANG_TIMEOUT)
                            processes.signal_group(run, stop)
                        processes.wait_unreaped(run, HANG_TIMEOUT)
                        if stuck:
                            self.assert_locked_until_over(lock_path, root / "stuck", root)
                            was_over = True
                    finally:
                        try:
                            # also a command that is not there yet; the first error counts
                            processes.end_group(run, strict=sys.exc_info()[0] is None)
                        finally:
                            if stuck and not was_over:  # it can have a session of its own, but only after root/stuck
                                with contextlib.suppress(AssertionError):
                                    processes.wait_until((root / "stuck").exists, 2)
                                processes.end_by_pid_file(root / "stuck", root)
                proc = subprocess.CompletedProcess(run.args, run.returncode, (root / "stdout").read_text(), (root / "stderr").read_text())
                proc.sudo_ran = (root / "sudo-ran").exists()
            finally:
                for fd in (lock_fd, inherited_fd):
                    if fd is not None:
                        os.close(fd)
            self.assertFalse((root / "unlocked").exists(), "sudo ran a command without the lock")
            if check_lock_mode:
                self.assertEqual(stat.S_IMODE(lock_path.stat().st_mode), 0o600,
                                 f"reload lock must be mode 0600, got {oct(lock_path.stat().st_mode)}")
                # Lock must have been released on exit so a subsequent non-blocking flock succeeds.
                check_fd = os.open(lock_path, os.O_RDONLY)
                try:
                    fcntl.flock(check_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                finally:
                    os.close(check_fd)
            # The per-run staging directory must always be cleaned up on exit.
            if stop != signal.SIGKILL:
                self.assertEqual(list(tmp_dir.iterdir()), [],
                                 f"temp dir leaked: {list(tmp_dir.iterdir())}")
            log = root / "services.log"
            return proc, log.read_text() if log.exists() else ""

    def assert_locked_until_over(self, lock_path, pid_file, root):
        with mock.patch.object(gpu_binding, "HOST_LOCK", lock_path):
            self.assertFalse(processes.lock_is_free(gpu_binding))
            self.assertTrue(processes.end_by_pid_file(pid_file, root))
            processes.wait_until(lambda: processes.lock_is_free(gpu_binding))

    def core_insmod_args(self, proc):
        """The arguments of the insmod of the core; the helper module goes in before it."""
        return next(line.split() for line in proc.stdout.splitlines() if line.startswith("insmod ") and "/driver.ko " in line)

    @staticmethod
    def module_commands(proc):
        """Each insmod and rmmod that ran, as "rmmod NAME" or "insmod FILE"."""
        lines = [line.removeprefix("sudo:").split() for line in proc.stderr.splitlines()
                 if line.startswith(("sudo:rmmod", "sudo:insmod"))]
        return [f"{command[0]} {Path(command[1]).name}" for command in lines]

    def test_dev_reload_keeps_builtin_uvm_discovery(self):
        proc, calls = self.exercise_reload()
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertNotIn("start nvidia-persistenced", calls)
        self.assertEqual([arg for arg in self.core_insmod_args(proc) if arg.startswith("uvm_sysfs_compat=")],
                         ["uvm_sysfs_compat=0"])
        self.assertIn("bash tools/bind_dev_nodes.sh --bind", proc.stdout)
        self.assertIn("health:post", calls)

    def test_dev_reload_unloads_and_restores_installed_bridges(self):
        bridges = ("nvidia_rs_uvm_bridge", "nvidia_rs_modeset_bridge")
        proc, calls = self.exercise_reload(bridges=bridges)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        sudo = [line for line in proc.stderr.splitlines() if line.startswith("sudo:")]
        rmmod = [line.split()[1] for line in sudo if line.startswith("sudo:rmmod")]
        # Both bridges go before the core they hold a reference on.
        self.assertEqual(rmmod, [*bridges, "nvidia_rs", "nvidia_rs_dma_retention"])
        insmod = [Path(line.split()[1]).name for line in sudo if line.startswith("sudo:insmod")]
        self.assertEqual(insmod, ["nvidia_rs_dma_retention.ko", "driver.ko", "nvidia_rs_uvm_bridge.ko",
                                  "nvidia_rs_modeset_bridge.ko"])
        self.assertIn("insmod-payload:nvidia_rs_uvm_bridge:payload=bridge-new:uvm_bridge/nvidia_rs_uvm_bridge.ko",
                      proc.stderr)
        self.assertIn("insmod-payload:nvidia_rs_modeset_bridge:payload=bridge-new:modeset_bridge/nvidia_rs_modeset_bridge.ko",
                      proc.stderr)
        self.assertIn("health:post", calls)

    def test_dev_reload_replaces_the_helper_unless_it_is_pinned(self):
        new = ["nvidia_rs_dma_retention.ko", "driver.ko"]
        for helper, fresh, rmmod, insmod in (
                ("loaded", False, ["nvidia_rs", "nvidia_rs_dma_retention"], new),
                ("absent", False, ["nvidia_rs"], new),
                ("absent", True, [], new),
                # It holds a retained PCI claim: the new core takes over the loaded one.
                ("pinned", False, ["nvidia_rs"], new[1:]),
                ("late", False, ["nvidia_rs"], new[1:]),
                ("pinned", True, [], new[1:])):
            with self.subTest(helper=helper, fresh=fresh):
                proc, calls = self.exercise_reload(helper=helper, fresh=fresh)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(self.module_commands(proc), [f"rmmod {name}" for name in rmmod] + [f"insmod {ko}" for ko in insmod])
                self.assertEqual("keeping the loaded nvidia_rs_dma_retention" in proc.stderr, helper in ("pinned", "late"))
                self.assertIn("health:post", calls)

    @staticmethod
    def helper_ko(crc, srcversion="HELPER"):
        return build_minimal_ko(exports=("nvdriver_pci_drain_dma",), crcs={"nvdriver_pci_drain_dma": crc},
                                note=f"srcversion={srcversion}\n")

    def test_dev_reload_refuses_a_missing_or_unfitting_helper_before_teardown(self):
        core = build_minimal_ko(undef=("nvdriver_pci_drain_dma",), versions={"nvdriver_pci_drain_dma": 0x11})
        fitting = {"driver.ko": core, "nvidia_rs_dma_retention.ko": self.helper_ko(0x11)}
        rebuilt = {"elf_modules": fitting, "helper_srcversion": "OLD"}
        unknown = "cannot tell whether nvidia_rs_dma_retention holds a retained PCI claim; no reload attempted"
        pinned = "holds a retained PCI claim, so it has to stay until a reboot, and no module file"
        no_match = "no module file matches the loaded nvidia_rs_dma_retention"
        for helper in ("loaded", "pinned"):
            with self.subTest(fits="staged and loaded", helper=helper):
                proc, _ = self.exercise_reload(helper=helper, elf_modules=fitting)
                self.assertEqual(proc.returncode, 0, proc.stderr)
        proc, _ = self.exercise_reload(helper="pinned", old_helper=self.helper_ko(0x11, "OLD"), **rebuilt)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        for options, status, said in (
                ({"helper": "missing"}, 2, "missing ./nvidia_rs_dma_retention.ko"),
                ({"elf_modules": {"driver.ko": core}}, 1, "nvdriver_pci_drain_dma: imported, but not exported"),
                ({"elf_modules": {**fitting, "nvidia_rs_dma_retention.ko": self.helper_ko(0x22)}}, 1, "imported with CRC"),
                # The staged pair fits, the loaded helper does not. Not pinned yet, the unbind can still pin it.
                ({"helper": "pinned", "old_helper": self.helper_ko(0x22, "OLD"), **rebuilt}, 1, "imported with CRC"),
                ({"helper": "loaded", "old_helper": self.helper_ko(0x22, "OLD"), **rebuilt}, 1, "imported with CRC"),
                ({"helper": "pinned", "fresh": True, "old_helper": self.helper_ko(0x22, "OLD"), **rebuilt}, 1, "imported with CRC"),
                # Nothing shows which one it is.
                ({"helper": "loaded", **rebuilt}, 1, f"{no_match}, so nothing shows that the new core fits it if it has to "
                                                     "stay; unload nvidia_rs and then the helper by hand first"),
                # A pinned one cannot be unloaded by hand.
                ({"helper": "pinned", **rebuilt}, 1, pinned), ({"helper": "pinned", "helper_srcversion": None}, 1, pinned),
                ({"helper": "pinned", "helper_srcversion": None, "fresh": True}, 1, pinned),
                ({"helper": "pinned", "failing_read": "modinfo"}, 1, pinned),
                # Nothing says whether it holds a claim.
                ({"helper": "unknown"}, 1, unknown), ({"helper": "unknown", "fresh": True}, 1, unknown)):
            with self.subTest(said=said, **{k: v for k, v in options.items() if k in ("helper", "fresh")}):
                proc, calls = self.exercise_reload(persisted=True, **options)
                self.assertEqual(proc.returncode, status, proc.stderr)
                self.assertIn(said, proc.stdout + proc.stderr)
                for action in ("--unbind", "sudo:rmmod", "sudo:insmod", "service:stop"):
                    self.assertNotIn(action, proc.stdout + proc.stderr + calls)

    def test_dev_reload_stops_when_the_helper_cannot_be_replaced_or_trusted(self):
        for options, status, last in (
                # A kernel that does not name the loaded helper: fine while no claim is held.
                ({"helper": "loaded", "helper_srcversion": None}, 0, "insmod driver.ko"),
                ({"helper": "late", "helper_srcversion": None}, 1, "rmmod nvidia_rs"),
                # The helper was checked, but it is another one now, or the kernel stopped naming it.
                ({"helper": "late", "late_srcversion": "OTHER"}, 1, "rmmod nvidia_rs"),
                ({"helper": "late", "late_srcversion": ""}, 1, "rmmod nvidia_rs"),
                # The right name, but from a command that failed.
                ({"helper": "late", "failing_read": "cat"}, 1, "rmmod nvidia_rs"),
                # The count cannot be read any more.
                ({"helper": "unreadable"}, 1, "rmmod nvidia_rs"),
                # rmmod fails, but not because of a claim.
                ({"helper": "stuck"}, 1, "rmmod nvidia_rs_dma_retention")):
            with self.subTest(options=options):
                proc, _ = self.exercise_reload(**options)
                self.assertEqual(proc.returncode, status, proc.stderr)
                self.assertEqual(self.module_commands(proc)[-1], last)

    def test_reload_that_ends_without_a_core_says_what_it_took_away(self):
        for options in ({"helper": "late", "helper_srcversion": None}, {"insmod_status": 1}):
            with self.subTest(options=options):
                proc, calls = self.exercise_reload(persisted=True, aliases="nvidia-uvm nvidiactl", display_status=0,
                                                   drm_loaded=True, **options)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                for said in ("no nvidia_rs is loaded now", "left stopped: nvidia-persistenced",
                             "left unbound in /dev: nvidia-uvm nvidiactl", "left unloaded: nvidia_rs_modeset nvidia_rs_drm"):
                    self.assertIn(said, proc.stderr.splitlines())
                self.assertNotIn("start nvidia-persistenced", calls)
        for options in ({}, {"display_status": 1}):  # a new core is in
            with self.subTest(options=options):
                self.assertNotIn("no nvidia_rs is loaded now", self.exercise_reload(**options)[0].stderr)

    def test_failed_core_load_takes_only_the_new_helper_out_again(self):
        for helper, fresh, unloads in (("absent", True, 1), ("loaded", False, 2), ("pinned", True, 0)):
            with self.subTest(helper=helper, fresh=fresh):
                proc, _ = self.exercise_reload(helper=helper, fresh=fresh, insmod_status=1)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                commands = self.module_commands(proc)
                self.assertEqual(commands.count("rmmod nvidia_rs_dma_retention"), unloads)
                self.assertEqual(commands[-1] == "rmmod nvidia_rs_dma_retention", helper != "pinned")

    def test_dev_reload_finds_bridges_in_flat_install_directory(self):
        # install.sh copies the bridges next to the core, not into per-bridge subdirectories.
        bridges = ("nvidia_rs_uvm_bridge", "nvidia_rs_modeset_bridge")
        proc, calls = self.exercise_reload(bridges=bridges, flat_bridges=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        sudo = [line for line in proc.stderr.splitlines() if line.startswith("sudo:insmod")]
        self.assertEqual([Path(line.split()[1]).name for line in sudo],
                         ["nvidia_rs_dma_retention.ko", "driver.ko", "nvidia_rs_uvm_bridge.ko",
                          "nvidia_rs_modeset_bridge.ko"])
        self.assertIn("insmod-payload:nvidia_rs_uvm_bridge:payload=bridge-new:flat/nvidia_rs_uvm_bridge.ko",
                      proc.stderr)
        self.assertIn("insmod-payload:nvidia_rs_modeset_bridge:payload=bridge-new:flat/nvidia_rs_modeset_bridge.ko",
                      proc.stderr)
        self.assertIn("health:post", calls)

    def test_dev_reload_refuses_bridge_with_stacked_module(self):
        proc, calls = self.exercise_reload(bridges=("nvidia_rs_uvm_bridge",),
                                           bridge_holders={"nvidia_rs_uvm_bridge": ("nvidia_uvm",)})
        self.assertEqual(proc.returncode, 2, proc.stderr)
        self.assertIn("nvidia_rs_uvm_bridge is in use by: nvidia_uvm", proc.stdout)
        for action in ("--unbind", "sudo:rmmod", "sudo:insmod"):
            self.assertNotIn(action, proc.stdout + proc.stderr)
        self.assertNotIn("service:", calls)

    def test_display_refusal_restores_removed_bridges_from_loaded_build(self):
        bridges = ("nvidia_rs_uvm_bridge", "nvidia_rs_modeset_bridge")
        proc, _ = self.exercise_reload(bridges=bridges, display_failure=("nvidia_rs_drm", 1),
                                       loaded_srcversion="OLD", rebuilt_srcversion="OLD")
        self.assertEqual(proc.returncode, 1, proc.stderr)
        sudo = [line for line in proc.stderr.splitlines() if line.startswith("sudo:")]
        self.assertEqual([line.split()[1] for line in sudo if line.startswith("sudo:rmmod")],
                         list(bridges))
        insmod = [line.split()[1] for line in sudo if line.startswith("sudo:insmod")]
        self.assertEqual([Path(p).name for p in insmod],
                         ["nvidia_rs_uvm_bridge.ko", "nvidia_rs_modeset_bridge.ko"])
        self.assertTrue(all("/old/" in p for p in insmod), insmod)
        self.assertIn("bash tools/bind_dev_nodes.sh --bind", proc.stdout)

    def test_display_refusal_does_not_load_a_rebuilt_bridge_into_the_old_core(self):
        proc, _ = self.exercise_reload(bridges=("nvidia_rs_uvm_bridge",),
                                       display_failure=("nvidia_rs_modeset", 1),
                                       loaded_srcversion="OLD", rebuilt_srcversion="NEW")
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertNotIn("sudo:insmod", proc.stderr)
        self.assertIn("nvidia_rs_uvm_bridge was unloaded and no module file matches", proc.stderr)
        self.assertIn("bash tools/bind_dev_nodes.sh --bind", proc.stdout)

    def test_bridge_load_failure_still_restores_display_and_aliases(self):
        proc, calls = self.exercise_reload(bridges=("nvidia_rs_uvm_bridge",), display_status=0,
                                           bridge_insmod_fail="nvidia_rs_uvm_bridge")
        self.assertEqual(proc.returncode, 1, proc.stderr)
        insmod = [Path(line.split()[1]).name for line in proc.stderr.splitlines() if line.startswith("sudo:insmod")]
        self.assertEqual(insmod, ["nvidia_rs_dma_retention.ko", "driver.ko", "nvidia_rs_uvm_bridge.ko",
                                  "nvidia_rs_modeset.ko"])
        self.assertIn("bash tools/bind_dev_nodes.sh --bind", proc.stdout)
        self.assertIn("reloaded without: nvidia_rs_uvm_bridge", proc.stderr)
        self.assertNotIn("health:post", calls)

    def test_core_insertion_failure_names_removed_bridges(self):
        proc, _ = self.exercise_reload(bridges=("nvidia_rs_uvm_bridge",), insmod_status=1)
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn("left unloaded: nvidia_rs_uvm_bridge", proc.stderr)

    def test_display_timeout_names_removed_bridges_without_module_operations(self):
        bridges = ("nvidia_rs_uvm_bridge", "nvidia_rs_modeset_bridge")
        proc, _ = self.exercise_reload(bridges=bridges, display_failure=("nvidia_rs_drm", 124),
                                       loaded_srcversion="OLD", rebuilt_srcversion="OLD")
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn("left unloaded: nvidia_rs_uvm_bridge nvidia_rs_modeset_bridge", proc.stderr)
        self.assertNotIn("sudo:insmod", proc.stderr)

    def test_dev_reload_refuses_unmanaged_core_holder(self):
        proc, calls = self.exercise_reload(bridges=("nvidia_rs_uvm_bridge",),
                                           core_holders=("nvidia_rs_uvm_bridge", "nvidia_rs_peermem"))
        self.assertEqual(proc.returncode, 2, proc.stderr)
        self.assertIn("nvidia_rs is in use by: nvidia_rs_peermem (", proc.stdout)
        for action in ("--unbind", "sudo:rmmod", "sudo:insmod"):
            self.assertNotIn(action, proc.stdout + proc.stderr)
        self.assertNotIn("service:", calls)

    def test_core_removal_refusal_restores_removed_bridges(self):
        for rebuilt in ("OLD", "NEW"):
            with self.subTest(rebuilt=rebuilt):
                proc, _ = self.exercise_reload(bridges=("nvidia_rs_uvm_bridge",), core_rmmod_fail=True,
                                               loaded_srcversion="OLD", rebuilt_srcversion=rebuilt)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                insmod = [line for line in proc.stderr.splitlines() if line.startswith("sudo:insmod")]
                self.assertEqual(len(insmod), 1 if rebuilt == "OLD" else 0, proc.stderr)
                if rebuilt == "OLD":
                    self.assertIn("nvidia_rs_uvm_bridge.ko", insmod[0])
                else:
                    self.assertIn("nvidia_rs_uvm_bridge was unloaded and no module file matches", proc.stderr)

    def test_restored_bridges_are_not_reported_as_unloaded(self):
        proc, _ = self.exercise_reload(bridges=("nvidia_rs_uvm_bridge",),
                                       display_failure=("nvidia_rs_drm", 1),
                                       loaded_srcversion="OLD", rebuilt_srcversion="OLD")
        self.assertEqual(proc.returncode, 1, proc.stderr)
        insmod = [line for line in proc.stderr.splitlines() if line.startswith("sudo:insmod ")]
        self.assertEqual(len(insmod), 1, proc.stderr)
        self.assertIn("/old/nvidia_rs_uvm_bridge.ko", insmod[0])
        self.assertNotIn("left unloaded", proc.stderr)

    def test_modeset_refusal_restores_drm_from_dkms_matching_loaded_srcversion(self):
        # #1743: when the build tree holds a newer nvidia_rs_drm.ko, rollback must find the
        # loaded generation via modinfo -n (including compressed DKMS builds) and preserve args.
        for suffix in (".ko", ".ko.zst"):
            with self.subTest(suffix=suffix):
                proc, _ = self.exercise_reload(
                    display_failure=("nvidia_rs_modeset", 1),
                    drm_loaded=True,
                    drm_loaded_srcversion="OLD-DRM",
                    drm_rebuilt_srcversion="NEW-DRM",
                    drm_params={"modeset": "Y", "fbdev": "N"},
                    dkms_modules={"nvidia_rs_drm": (suffix, "OLD-DRM", "drm-dkms")},
                )
                self.assertEqual(proc.returncode, 1, proc.stderr)
                sudo = [line for line in proc.stderr.splitlines() if line.startswith("sudo:")]
                self.assertEqual([line.split()[1] for line in sudo if line.startswith("sudo:rmmod")],
                                 ["nvidia_rs_drm"])
                insmod = [line for line in sudo if line.startswith("sudo:insmod")]
                self.assertEqual(len(insmod), 1, proc.stderr)
                self.assertIn(f"/old/nvidia_rs_drm{suffix}", insmod[0])
                self.assertIn("modeset=1", insmod[0])
                self.assertIn("fbdev=0", insmod[0])
                self.assertIn("insmod-payload:nvidia_rs_drm:payload=drm-dkms", proc.stderr)
                self.assertNotIn("failed to restore nvidia_rs_drm", proc.stderr)

    def test_modeset_refusal_does_not_load_rebuilt_drm_into_old_modeset(self):
        # #1743: never insert a rebuilt nvidia_rs_drm.ko next to the old nvidia_rs_modeset.
        proc, _ = self.exercise_reload(
            display_failure=("nvidia_rs_modeset", 1),
            drm_loaded=True,
            drm_loaded_srcversion="OLD-DRM",
            drm_rebuilt_srcversion="NEW-DRM",
        )
        self.assertEqual(proc.returncode, 1, proc.stderr)
        sudo = [line for line in proc.stderr.splitlines() if line.startswith("sudo:")]
        self.assertEqual([line.split()[1] for line in sudo if line.startswith("sudo:rmmod")],
                         ["nvidia_rs_drm"])
        self.assertNotIn("sudo:insmod", proc.stderr)
        self.assertIn("nvidia_rs_drm was unloaded and no module file matches the loaded build",
                      proc.stderr)
        self.assertIn("bash tools/bind_dev_nodes.sh --bind", proc.stdout)

    def test_mid_reload_rebuild_cannot_mix_staged_modules(self):
        # #1743: overwriting build-tree .ko files after teardown begins must not affect insmod
        # because replacement modules are snapshotted into a per-run staging directory first.
        proc, calls = self.exercise_reload(
            display_status=0,
            drm_loaded=True,
            drm_loaded_srcversion="OLD-DRM",
            drm_rebuilt_srcversion="NEW-DRM",
            bridges=("nvidia_rs_uvm_bridge",),
            mutate_on_rmmod="nvidia_rs_drm",
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("insmod-payload:nvidia_rs_dma_retention:payload=helper-new", proc.stderr)
        self.assertIn("insmod-payload:nvidia_rs:payload=core-new", proc.stderr)
        self.assertIn("insmod-payload:nvidia_rs_modeset:payload=modeset-new", proc.stderr)
        self.assertIn("insmod-payload:nvidia_rs_drm:payload=drm-new", proc.stderr)
        self.assertIn("insmod-payload:nvidia_rs_uvm_bridge:payload=bridge-new:uvm_bridge/nvidia_rs_uvm_bridge.ko",
                      proc.stderr)
        self.assertNotIn("MUTATED", proc.stderr)
        self.assertIn("health:post", calls)

        # Mutating driver.ko between snapshot copies must be caught before stopping persistence
        # or unloading any module.
        proc, calls = self.exercise_reload(
            display_status=0,
            drm_loaded=True,
            persisted=True,
            mutate_between_stage=True,
        )
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn("changed while staging replacement modules", proc.stderr)
        for action in ("--unbind", "sudo:rmmod", "sudo:insmod", "service:stop"):
            self.assertNotIn(action, proc.stdout + proc.stderr + calls)

    def test_staged_module_set_validates_vermagic_and_elf_abi_before_teardown(self):
        # Non-ELF staged files, truncated ELF headers/section tables, and stripped modules
        # lacking a symbol table must be refused before teardown on both single- and multi-module sets.
        valid_ko = build_minimal_ko(exports=("nv_rs_modeset_op",))
        stripped_ko = build_minimal_ko(include_symtab=False)
        for label, opts, expected_err in (
            ("core-only non-ELF", {"elf_modules": {"driver.ko": b"not-an-elf\n"}}, "ELF object"),
            ("core-only truncated ELF header", {"elf_modules": {"driver.ko": b"\x7fELFshort"}}, "ELF object"),
            ("core-only truncated section table", {"elf_modules": {"driver.ko": valid_ko[:160]}}, "section table"),
            ("core-only stripped symtab", {"elf_modules": {"driver.ko": stripped_ko}}, "missing a symbol table"),
            (
                "stripped consumer multi-module",
                {
                    "display_status": 0,
                    "elf_modules": {
                        "driver.ko": valid_ko,
                        "nvidia_rs_modeset.ko": stripped_ko,
                    },
                },
                "missing a symbol table",
            ),
            (
                "all-non-ELF multi-module",
                {
                    "display_status": 0,
                    "elf_modules": {
                        "driver.ko": b"plain-core\n",
                        "nvidia_rs_modeset.ko": b"plain-modeset\n",
                    },
                },
                "ELF object",
            ),
        ):
            with self.subTest(case=label):
                proc, calls = self.exercise_reload(persisted=True, **opts)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn(expected_err, proc.stderr)
                for action in ("--unbind", "sudo:rmmod", "sudo:insmod", "service:stop"):
                    self.assertNotIn(action, proc.stdout + proc.stderr + calls)

        # Mismatched vermagic across staged modules (including one-sided missing vermagic)
        # must refuse before teardown.
        for vm_map in (
            {
                "nvidia_rs": "7.0.0-48-generic SMP preempt mod_unload modversions",
                "nvidia_rs_modeset": "6.8.0-100-generic SMP preempt mod_unload modversions",
            },
            {
                "nvidia_rs_modeset": "6.8.0-100-generic SMP preempt mod_unload modversions",
            },
            {
                "nvidia_rs_dma_retention": "6.8.0-100-generic SMP preempt mod_unload modversions",
            },
        ):
            with self.subTest(vermagic=vm_map):
                proc, calls = self.exercise_reload(
                    display_status=0,
                    persisted=True,
                    vermagic_map=vm_map,
                )
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("vermagic", proc.stderr)
                for action in ("--unbind", "sudo:rmmod", "sudo:insmod", "service:stop"):
                    self.assertNotIn(action, proc.stdout + proc.stderr + calls)

        # Missing ABI/ELF validator prerequisites must fail closed before teardown (readelf on
        # and python3 with and without display modules).
        for missing, opts in (
            ("readelf", {}),
            ("readelf", {"display_status": 0}),
            ("python3", {}),
            ("python3", {"display_status": 0}),
        ):
            with self.subTest(missing_tool=missing, multi=bool(opts)):
                proc, calls = self.exercise_reload(
                    persisted=True,
                    hide_tools=(missing,),
                    **opts,
                )
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn(f"{missing} is needed", proc.stderr)
                for action in ("--unbind", "sudo:rmmod", "sudo:insmod", "service:stop"):
                    self.assertNotIn(action, proc.stdout + proc.stderr + calls)

        # Real ELF64 consumer/provider __ksymtab_* export & modversion CRC validation across
        # fixed, compact, and extended __versions layouts:
        core_ko = build_minimal_ko(
            exports=("nv_rs_modeset_op", "nv_rs_trace_fail"),
            defined_only=("nv_rs_internal_only",),
            crcs={"nv_rs_modeset_op": 0x11223344, "nv_rs_trace_fail": 0x55667788},
        )
        modeset_ok = build_minimal_ko(
            exports=("nv_rs_kms_get_ops_v2",),
            crcs={"nv_rs_kms_get_ops_v2": 0xAABBCCDD},
            undef=("nv_rs_modeset_op",),
            versions={"nv_rs_modeset_op": 0x11223344},
        )
        for layout, drm_ok in (
            (
                "fixed",
                build_minimal_ko(
                    undef=("nv_rs_kms_get_ops_v2", "nv_rs_trace_fail"),
                    versions={"nv_rs_kms_get_ops_v2": 0xAABBCCDD, "nv_rs_trace_fail": 0x55667788},
                ),
            ),
            (
                "compact",
                build_minimal_ko(
                    undef=("nv_rs_kms_get_ops_v2", "nv_rs_trace_fail"),
                    compact_versions={"nv_rs_kms_get_ops_v2": 0xAABBCCDD, "nv_rs_trace_fail": 0x55667788},
                ),
            ),
            (
                "extended",
                build_minimal_ko(
                    undef=("nv_rs_kms_get_ops_v2", "nv_rs_trace_fail"),
                    ext_versions={"nv_rs_kms_get_ops_v2": 0xAABBCCDD, "nv_rs_trace_fail": 0x55667788},
                ),
            ),
            (
                "no-modversions",
                build_minimal_ko(undef=("nv_rs_kms_get_ops_v2", "nv_rs_trace_fail")),
            ),
        ):
            with self.subTest(ok_layout=layout):
                proc, calls = self.exercise_reload(
                    display_status=0,
                    drm_loaded=True,
                    elf_modules={
                        "driver.ko": core_ko,
                        "nvidia_rs_modeset.ko": modeset_ok,
                        "nvidia_rs_drm.ko": drm_ok,
                    },
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertIn("health:post", calls)

        # Mismatched CRC across fixed, compact, and extended layouts must refuse before teardown.
        for layout, drm_bad_crc in (
            ("fixed", build_minimal_ko(undef=("nv_rs_kms_get_ops_v2",), versions={"nv_rs_kms_get_ops_v2": 0xDEADBEEF})),
            (
                "compact",
                build_minimal_ko(undef=("nv_rs_kms_get_ops_v2",), compact_versions={"nv_rs_kms_get_ops_v2": 0xDEADBEEF}),
            ),
            (
                "extended",
                build_minimal_ko(undef=("nv_rs_kms_get_ops_v2",), ext_versions={"nv_rs_kms_get_ops_v2": 0xDEADBEEF}),
            ),
        ):
            with self.subTest(bad_crc_layout=layout):
                proc, calls = self.exercise_reload(
                    display_status=0,
                    drm_loaded=True,
                    persisted=True,
                    elf_modules={
                        "driver.ko": core_ko,
                        "nvidia_rs_modeset.ko": modeset_ok,
                        "nvidia_rs_drm.ko": drm_bad_crc,
                    },
                )
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("nv_rs_kms_get_ops_v2: imported with CRC 0xdeadbeef", proc.stderr)
                for action in ("--unbind", "sudo:rmmod", "sudo:insmod", "service:stop"):
                    self.assertNotIn(action, proc.stdout + proc.stderr + calls)

        # A global symbol without __ksymtab_* export, or a completely missing symbol, must refuse
        # before teardown.
        for label, bad_undef in (
            ("defined-not-exported", "nv_rs_internal_only"),
            ("missing-export", "nv_rs_kms_missing_export"),
        ):
            with self.subTest(export_case=label):
                drm_bad = build_minimal_ko(undef=(bad_undef,))
                proc, calls = self.exercise_reload(
                    display_status=0,
                    drm_loaded=True,
                    persisted=True,
                    elf_modules={
                        "driver.ko": core_ko,
                        "nvidia_rs_modeset.ko": modeset_ok,
                        "nvidia_rs_drm.ko": drm_bad,
                    },
                )
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn(f"{bad_undef}: imported, but not exported", proc.stderr)
                for action in ("--unbind", "sudo:rmmod", "sudo:insmod", "service:stop"):
                    self.assertNotIn(action, proc.stdout + proc.stderr + calls)

    def test_dev_reload_refuses_concurrent_run_via_flock_and_symlink_lock(self):
        # Fresh reload creates a mode-0600 lock file and releases it on exit.
        proc, _ = self.exercise_reload(check_lock_mode=True)
        self.assertEqual((proc.returncode, proc.sudo_ran), (0, True), proc.stderr)

        # An old file gets mode 0600. A lock of somebody else is a refusal, also a shared one.
        for held, status, said in (("free", 0, ""), *((other, 1, "or a command of such a run") for other in (True, "shared", "child")),
                                   *((other, 1, "cannot take") for other in ("link", "dangling", "fifo"))):
            with self.subTest(held=held):
                proc, calls = self.exercise_reload(hold_lock=held, persisted=status != 0, check_lock_mode=status == 0)
                self.assertEqual(proc.returncode, status, proc.stderr)
                self.assertIn(said, proc.stderr)
                if status == 0:
                    continue
                for action in ("--unbind", "sudo:rmmod", "sudo:insmod"):
                    self.assertNotIn(action, proc.stdout + proc.stderr)
                self.assertEqual(calls, "")

        for fault in ("owner", "mode"):
            with self.subTest(fault=fault):
                proc, calls = self.exercise_reload(lock_fault=fault, persisted=True)
                self.assertEqual((proc.returncode, calls), (1, ""), proc.stderr)
                self.assertIn("cannot take", proc.stderr)
                for action in ("--unbind", "sudo:rmmod", "sudo:insmod"):
                    self.assertNotIn(action, proc.stdout + proc.stderr)

        for target in ("nonexistent-target", "EXISTING_FILE"):
            with self.subTest(symlink_target=target):
                proc, calls = self.exercise_reload(lock_symlink=target)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("cannot take", proc.stderr)
                self.assertEqual(calls, "")

    def test_dev_reload_leaves_the_lock_to_a_command_that_does_not_return(self):
        for stuck, said, late in (("tee /", "unbind of 0000:01:00.0 has not returned", 0), ("rmmod nvidia_rs", "rmmod nvidia_rs has not returned", 0),
                                  ("rmmod nvidia_rs", "rmmod nvidia_rs has not returned", 1)):
            with self.subTest(stuck=stuck, late=late):
                proc, _ = self.exercise_reload(selected_bound=stuck == "tee /", stuck=stuck, late=late)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn(said, proc.stdout)
                self.assertNotIn("sudo:insmod", proc.stderr)
        for stuck, stop in itertools.product(("tee /", "rmmod nvidia_rs", "insmod"), (signal.SIGTERM, signal.SIGHUP, signal.SIGKILL)):
            # The foreground insmod holds a stop back until it is over, so only SIGKILL ends the script before.
            if stuck == "insmod" and stop != signal.SIGKILL:
                continue
            with self.subTest(stuck=stuck, stop=stop.name):
                proc, _ = self.exercise_reload(selected_bound=stuck == "tee /", stuck=stuck, stop=stop)
                self.assertEqual(proc.returncode, -stop if stop == signal.SIGKILL else 128 + stop, proc.stderr)

    def test_dev_reload_locked_is_not_started_by_hand(self):
        for args in ([], ["driver.ko"], ["--lock-held", "driver.ko"]):
            proc = subprocess.run(["/bin/sh", str(REPO / "tools/dev_reload_locked.sh"), *args], check=False, capture_output=True, text=True,
                                  cwd="/", env={"PATH": "/nonexistent"}, timeout=HANG_TIMEOUT)
            self.assertEqual((proc.returncode, proc.stdout), (2, ""), proc.stderr)
            self.assertIn("refusing: start tools/dev_reload.sh", proc.stderr)

    def test_dev_reload_locked_wants_the_token_of_the_run(self):
        for held in (True, False):  # by another run, or by nobody
            for token in ("00112233-4455-6677-8899-aabbccddeeff", "x"):
                with self.subTest(held=held, token=token):
                    proc, calls = self.exercise_reload(direct=token, hold_lock=held, selected_bound=True, persisted=True)
                    self.assertEqual((proc.returncode, proc.stdout, calls), (2, "", ""), proc.stderr)
                    self.assertIn("nothing was changed", proc.stderr)
                    self.assertNotIn("sudo:", proc.stderr)  # not even "true" ran

    def test_dev_reload_takes_no_word_for_the_lock(self):
        for options in ({}, *({"hold_lock": held} for held in (True, "shared", "child")), {"inherited": "file"}, {"inherited": "file", "hold_lock": "child"},
                        {"inherited": "link"}, {"inherited": "directory"}):
            with self.subTest(options=options):
                proc, calls = self.exercise_reload(**options, lead=("--lock-held",), selected_bound=True, persisted=True)
                self.assertEqual((proc.returncode, proc.stdout, calls), (2, "", ""), proc.stderr)
                self.assertIn("refusing: --lock-held", proc.stderr)
                self.assertFalse(proc.sudo_ran)

    def test_dev_reload_stops_when_the_device_vanished_while_it_waited_for_the_lock(self):
        for fresh in (False, True):
            with self.subTest(fresh=fresh):
                proc, calls = self.exercise_reload(gone=True, fresh=fresh, persisted=True, check_lock_mode=True)
                self.assertEqual((proc.returncode, proc.stdout, calls, proc.sudo_ran), (2, "", "", True), proc.stderr)
                self.assertEqual(proc.stderr, "refusing: PCI device 0000:01:00.0 does not exist\n")

    def test_dev_reload_looks_for_other_gpus_under_the_lock(self):
        # Whoever has the lock can still leave another GPU bound, so before the lock the answer says nothing.
        for options, status, said in (({"hold_lock": True}, 1, "or a command of such a run"), ({}, 2, "nvidia_rs is also bound to 0000:02:00.0")):
            with self.subTest(options=options):
                proc, calls = self.exercise_reload(other_gpu="0000:02:00.0", persisted=True, **options)
                self.assertEqual(proc.returncode, status, proc.stderr)
                self.assertIn(said, proc.stdout + proc.stderr)
                for action in ("unbind", "sudo:rmmod", "sudo:insmod"):
                    self.assertNotIn(action, proc.stdout + proc.stderr)
                self.assertEqual(calls, "")

    def test_dev_reload_unbinds_the_selected_gpu(self):
        proc, _ = self.exercise_reload(selected_bound=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual([line for line in proc.stderr.splitlines() if line.startswith("tee:")],
                         ["tee:unbind:0000:01:00.0"])

    def test_dev_reload_stops_at_a_gpu_that_was_bound_meanwhile(self):
        # Bound by hand after the check under the lock: the reload must neither unbind it nor unload its driver.
        for late_at, unbound, said in (("rmmod nvidia_rs_uvm_bridge", [], "not attempting unbind, rmmod or insmod"),
                                       ("tee", ["tee:unbind:0000:01:00.0"], "not attempting rmmod or insmod")):
            for other in ("0000:02:00.0", "0001:01:00.0"):
                with self.subTest(late_at=late_at, other=other):
                    proc, calls = self.exercise_reload(
                        selected_bound=True, late_gpu=(late_at, other), persisted=True,
                        bridges=("nvidia_rs_uvm_bridge",), loaded_srcversion="OLD", rebuilt_srcversion="OLD")
                    self.assertEqual(proc.returncode, 1, proc.stderr)
                    self.assertIn(f"nvidia_rs is now also bound to {other}; {said}", proc.stderr)
                    lines = proc.stderr.splitlines()
                    self.assertEqual([line for line in lines if line.startswith("tee:")], unbound)
                    self.assertNotIn("sudo:rmmod nvidia_rs", lines)
                    self.assertFalse([line for line in lines if "insmod" in line and "driver.ko" in line])
                    # What was taken away so far comes back.
                    self.assertTrue([line for line in lines if line.startswith("insmod-payload:nvidia_rs_uvm_bridge")])
                    self.assertIn("bash tools/bind_dev_nodes.sh --bind", proc.stdout)
                    self.assertIn("start nvidia-persistenced", calls)

    def test_display_load_failure_names_bridge_that_failed_to_load(self):
        proc, _ = self.exercise_reload(bridges=("nvidia_rs_uvm_bridge",), display_status=1,
                                       bridge_insmod_fail="nvidia_rs_uvm_bridge")
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn("insmod ./nvidia_rs_modeset.ko failed", proc.stdout)
        self.assertIn("left unloaded: nvidia_rs_uvm_bridge", proc.stderr)

    def test_dev_reload_refuses_loaded_bridge_without_rebuilt_module(self):
        proc, calls = self.exercise_reload(bridges=("nvidia_rs_uvm_bridge",), missing_bridge_ko=True)
        self.assertEqual(proc.returncode, 2, proc.stderr)
        self.assertIn("needed to reload loaded nvidia_rs_uvm_bridge", proc.stdout)
        for action in ("--unbind", "sudo:rmmod", "sudo:insmod"):
            self.assertNotIn(action, proc.stdout + proc.stderr)
        self.assertNotIn("service:", calls)

    def test_dev_reload_forwards_live_uvm_sysfs_compat_value(self):
        # #1893: the live value is preserved both ways; an explicit argument overrides it once.
        for live, extra, expected in (
            ("N\n", (), ["uvm_sysfs_compat=0"]),
            ("0\n", (), ["uvm_sysfs_compat=0"]),
            ("Y\n", (), ["uvm_sysfs_compat=1"]),
            ("1\n", (), ["uvm_sysfs_compat=1"]),
            ("N\n", ("uvm_sysfs_compat=1",), ["uvm_sysfs_compat=1"]),
        ):
            with self.subTest(live=live, extra=extra):
                proc, _ = self.exercise_reload(live_uvm=live, extra_args=extra)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual([arg for arg in self.core_insmod_args(proc) if arg.startswith("uvm_sysfs_compat=")],
                                 expected)

    def test_persistence_must_be_stoppable_before_teardown(self):
        for options in ({"load_state": "masked"}, {"load_state": "not-found"}, {"load_state": "error"},
                        {"activity": "activating"}, {"activity": "deactivating"},
                        {"stop_status": 1}, {"stop_status": 124}, {"stop_status": 137}):
            with self.subTest(options=options):
                proc, calls = self.exercise_reload(persisted=True, **options)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("nvidia-persistenced", proc.stderr)
                self.assertEqual(calls.count("service:stop nvidia-persistenced"), int("stop_status" in options))
                if "stop_status" in options:
                    self.assertIn("nvidia-persistenced was active", proc.stderr)
                    self.assertIn("Wait for the stop job to finish", proc.stderr)
                    self.assertIn("restore and verify the service before retrying", proc.stderr)
                else:
                    self.assertNotIn("was active", proc.stderr)
                for action in ("--unbind", "sudo:rmmod", "sudo:insmod", "service:start", "health:post"):
                    self.assertNotIn(action, proc.stdout + proc.stderr + calls)

    def test_absent_or_inactive_persistence_needs_no_service_change(self):
        for options in ({"load_state": "not-found"}, {"load_state": "masked"}, {}, {"activity": "failed"}):
            with self.subTest(options=options):
                proc, calls = self.exercise_reload(**options)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertNotIn("service:stop", calls)
                self.assertNotIn("service:start", calls)

    def test_restores_original_persistence_after_core_load(self):
        for options, expected in (
            ({}, 0), ({"bind_status": 1}, 1), ({"display_status": 1}, 1),
            ({"health_status": 7}, 7),
            ({"start_status": 1}, 1), ({"verify_status": 1}, 1),
            ({"bind_status": 1, "start_status": 1}, 1),
        ):
            with self.subTest(options=options):
                proc, calls = self.exercise_reload(persisted=True, **options)
                self.assertEqual(proc.returncode, expected, proc.stderr)
                self.assertEqual(calls.count("start nvidia-persistenced"), 1, calls)
                if not options.get("start_status"):
                    self.assertEqual(calls.count("is-active --quiet nvidia-persistenced"), 1)
                if not any(options.get(key) for key in ("bind_status", "display_status", "start_status", "verify_status")):
                    self.assertLess(calls.index("start nvidia-persistenced"), calls.index("health:post"))
                else:
                    self.assertNotIn("health:post", calls)
                if options.get("start_status") or options.get("verify_status"):
                    self.assertIn("failed to restore nvidia-persistenced", proc.stderr)

    def test_unsafe_replacement_does_not_restart_persistence(self):
        for options in ({}, {"bind_status": 1}, {"display_status": 1}):
            with self.subTest(options=options):
                proc, calls = self.exercise_reload(persisted=True, restore_health_status=1, **options)
                self.assertNotEqual(proc.returncode, 0)
                self.assertEqual(calls.count("health:pre"), 2, calls)
                self.assertNotIn("start nvidia-persistenced", calls)
                self.assertNotIn("health:post", calls)

    def test_persistence_needs_live_core_after_passive_check(self):
        for state, options in (("missing", {}), ("going", {"bind_status": 1}),
                               ("missing", {"display_status": 1}), ("coming", {"settle_status": 1})):
            with self.subTest(state=state, options=options):
                proc, calls = self.exercise_reload(persisted=True, restore_state=state, **options)
                self.assertNotIn("start nvidia-persistenced", calls)
                self.assertNotIn("health:post", calls)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("nvidia_rs is not live", proc.stderr)

    def test_persistence_start_timeout_stops_reload_without_gpu_probe(self):
        for options in ({}, {"bind_status": 1}, {"display_status": 1}):
            with self.subTest(options=options):
                proc, calls = self.exercise_reload(persisted=True, start_timeout=True, **options)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertEqual(calls.count("timeout:--kill-after=5s 30s"), 2, calls)
                self.assertEqual(calls.count("is-active --quiet nvidia-persistenced"), 0, calls)
                self.assertNotIn("health:post", calls)
                self.assertIn("systemd job may still be running", proc.stderr)

    def test_settle_failure_restores_persistence_before_reporting_exit_three(self):
        for options, expected in (({}, 3), ({"start_status": 1}, 1),
                                  ({"start_timeout": True}, 1), ({"bind_status": 1}, 1)):
            with self.subTest(options=options):
                proc, calls = self.exercise_reload(persisted=True, settle_status=1, **options)
                self.assertEqual(proc.returncode, expected, proc.stderr)
                self.assertEqual(calls.count("timeout:--kill-after=5s 30s"), 2, calls)
                if not options.get("start_timeout"):
                    self.assertIn("start nvidia-persistenced", calls)
                self.assertNotIn("health:post", calls)

    def test_fresh_load_does_not_restart_persistence(self):
        proc, calls = self.exercise_reload(fresh=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertNotIn("start nvidia-persistenced", calls)

    def test_does_not_start_persistence_when_new_core_insertion_fails(self):
        proc, calls = self.exercise_reload(persisted=True, insmod_status=1)
        self.assertNotEqual(proc.returncode, 0)
        self.assertNotIn("start nvidia-persistenced", calls)


    def test_dev_reload_reports_settle_failure_after_alias_restore(self):
        for status in (1, 124):
            with self.subTest(status=status):
                proc, calls = self.exercise_reload(settle_status=status)
                self.assertEqual(proc.returncode, 3)
                self.assertIn("udev settle failed", proc.stderr)
                self.assertIn("bash tools/bind_dev_nodes.sh --bind", proc.stdout)
                self.assertNotIn("health:post", calls)

    def test_capture_run_library_path_survives_sudo(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tools = root / "tools/ioctl_capture"
            tools.mkdir(parents=True)
            for name in ("capture_stock.sh", "nv_ioctl_capture.c", "rm_alloc_param_sizes.h"):
                shutil.copyfile(REPO / "tools/ioctl_capture" / name, tools / name)
            fake_sudo = root / "fake-sudo"
            # Model sudo's environment filtering without gaining privileges.
            fake_sudo.write_text('#!/bin/sh\nunset LD_LIBRARY_PATH\nexec "$@"\n')
            fake_sudo.chmod(0o755)
            env = dict(os.environ, CAPTURE_SUDO=str(fake_sudo),
                       CAPTURE_TIMEOUT="10", LD_LIBRARY_PATH="/inherited")
            env.pop("LD_PRELOAD", None)
            env.pop("NV_CAPTURE_ALLOW_WORKLOAD_FAIL", None)
            env.pop("NV_CAPTURE_ROOT", None)
            env.pop("NV_CAPTURE_BUILD_DIR", None)
            explicit = str(root / "versioned libs") + ":/another"
            for value, sudo, expected, status in (
                (None, True, "", 0),
                ("", True, "", 0),
                (explicit, True, explicit, 0),
                (explicit, False, explicit, 0),
                (explicit, True, explicit, 7),
                (None, False, "/inherited", 0),
            ):
                with self.subTest(value=value, sudo=sudo, status=status):
                    run_env = env.copy()
                    run_env.pop("NV_CAPTURE_LIBRARY_PATH", None)
                    if value is not None:
                        run_env["NV_CAPTURE_LIBRARY_PATH"] = value
                    if not sudo:
                        run_env.pop("CAPTURE_SUDO")
                    proc = subprocess.run(
                        ["sh", str(tools / "capture_stock.sh"), "run", "library-path", "--",
                         "sh", "-c", 'printf "%s\\n%s\\n" "${LD_LIBRARY_PATH:-}" "$1"; exit "$2"',
                         "_", "argument with spaces", str(status)],
                        check=False, env=run_env, capture_output=True, text=True, timeout=20,
                    )
                    self.assertEqual(proc.returncode, status, proc.stdout + proc.stderr)
                    self.assertEqual((root / "captures/library-path.stdout").read_text(),
                                     expected + "\nargument with spaces\n")

    def test_capture_run_library_path_preserves_equals_in_executable(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tools = root / "tools/ioctl_capture"
            tools.mkdir(parents=True)
            for name in ("capture_stock.sh", "nv_ioctl_capture.c", "rm_alloc_param_sizes.h"):
                shutil.copyfile(REPO / "tools/ioctl_capture" / name, tools / name)
            fake_sudo = root / "fake-sudo"
            fake_sudo.write_text('#!/bin/sh\nunset LD_LIBRARY_PATH\nexec "$@"\n')
            fake_sudo.chmod(0o755)
            workload = root / "work=load"
            workload.write_text('#!/bin/sh\nprintf "%s\\n" "$LD_LIBRARY_PATH"\nprintf "<%s>\\n" "$@"\n')
            workload.chmod(0o755)
            explicit = str(root / "versioned libs")
            env = {"PATH": os.environ["PATH"], "LC_ALL": "C",
                   "CAPTURE_SUDO": str(fake_sudo), "CAPTURE_TIMEOUT": "10",
                   "NV_CAPTURE_LIBRARY_PATH": explicit}
            for args in ([], ["key=value", "argument with spaces"]):
                with self.subTest(args=args):
                    proc = subprocess.run(
                        ["sh", str(tools / "capture_stock.sh"), "run", "equals", "--",
                         str(workload), *args], check=False, env=env, capture_output=True, text=True,
                        timeout=20,
                    )
                    self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                    expected = explicit + "\n" + ("".join(f"<{arg}>\n" for arg in args) or "<>\n")
                    self.assertEqual((root / "captures/equals.stdout").read_text(), expected)

    def test_capture_restore_finalizes_live_core_without_hiding_reload_failure(self):
        for reload_rc, state, trigger_rc, health_rc in (
            (0, "live", 0, 0), (3, "live", 0, 0), (3, "live", 9, 0),
            (0, "live", 9, 0), (2, None, 0, 0), (1, "live", 0, 0),
            (7, "live", 0, 0), (3, None, 0, 0), (3, "coming", 0, 0), (3, "going", 0, 0),
            (3, "live", 0, 1),
        ):
            with self.subTest(reload=reload_rc, state=state, trigger=trigger_rc, health=health_rc):
                with tempfile.TemporaryDirectory() as td:
                    root = Path(td)
                    (root / "tools/ioctl_capture").mkdir(parents=True)
                    (root / "bin").mkdir()
                    (root / "dev").mkdir()
                    (root / "dev/nvidia0").touch()
                    if state is not None:
                        (root / "sys/module/nvidia").mkdir(parents=True)
                        module = root / "sys/module/nvidia_rs"
                        module.mkdir(parents=True)
                        (module / "initstate").write_text(state + "\n")
                    source = (REPO / "tools/ioctl_capture/capture_stock.sh").read_text()
                    source = sandboxed_paths(source, root, CAPTURE_HOST_PATHS)
                    script = root / "tools/ioctl_capture/capture_stock.sh"
                    script.write_text(source)
                    (root / "tools/dev_reload.sh").write_text(f"exit {reload_rc}\n")
                    (root / "tools/dev_health.sh").write_text(
                        f'printf "health:%s\\n" "$1"\nexit {health_rc}\n')
                    for name, body in {
                        "sync": "exit 0\n",
                        "sudo": 'case "$1" in\n'
                        'udevadm) printf "misc-replay\\n"; exit "$TRIGGER_STATUS" ;;\n'
                        'sh) printf "prepare-memory\\n"; exit 0 ;;\n'
                        'rm|rmmod) echo "cleanup:$*" ;;\n'
                        '*) exit 97 ;;\nesac\n',
                    }.items():
                        path = root / "bin" / name
                        path.write_text("#!/bin/sh\n" + body)
                        path.chmod(0o755)
                    env = dict(os.environ, PATH=f"{root / 'bin'}:{os.defpath}",
                               NV_RS_CAPTURE_BDF="0000:01:00.0",
                               TRIGGER_STATUS=str(trigger_rc))
                    proc = subprocess.run(["sh", str(script), "restore"], check=False, env=env,
                                          capture_output=True, text=True, timeout=HANG_TIMEOUT)
                    self.assertEqual(proc.returncode, reload_rc or trigger_rc, proc.stderr)
                    self.assertIn("prepare-memory", proc.stdout)
                    if state is None:
                        self.assertIn("cleanup:rm", proc.stdout)
                        self.assertIn(str(root / "dev/nvidia0"), proc.stdout)
                    else:
                        self.assertNotIn("cleanup:", proc.stdout)
                    self.assertEqual("misc-replay" in proc.stdout,
                                     reload_rc == 0 or (reload_rc == 3 and state == "live" and health_rc == 0))
                    self.assertEqual("health:pre" in proc.stdout, reload_rc == 3 and state == "live")
                    self.assertNotIn("health:post", proc.stdout)

    def test_snapshot_failure_stops_reload_before_teardown(self):
        for status in (1, 126):
            with self.subTest(status=status):
                proc, calls = self.exercise_reload("nvidia12", snapshot_status=status, persisted=True)
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("cannot snapshot device aliases; no reload attempted", proc.stderr)
                self.assertIn("sudo:bash tools/bind_dev_nodes.sh --list-bound", proc.stderr)
                self.assertNotIn("service:", calls)
                for action in ("sudo:rmmod", "sudo:insmod", "--unbind"):
                    self.assertNotIn(action, proc.stdout + proc.stderr)

    def test_failed_unbind_restores_saved_aliases_without_unloading(self):
        proc, calls = self.exercise_reload("nvidiactl nvidia-uvm", unbind_status=1)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("bash tools/bind_dev_nodes.sh --bind --only nvidiactl nvidia-uvm", proc.stdout)
        self.assertNotIn("sudo:rmmod", proc.stderr)
        self.assertNotIn("sudo:insmod", proc.stderr)

    def test_failed_unbind_restores_persistence_without_unloading(self):
        for options in ({}, {"bind_status": 1}, {"start_status": 1},
                        {"verify_status": 1}, {"start_timeout": True}):
            with self.subTest(options=options):
                proc, calls = self.exercise_reload("nvidiactl nvidia-uvm",
                    unbind_status=1, persisted=True, **options)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("failed to unbind", proc.stderr)
                self.assertIn("bash tools/bind_dev_nodes.sh --bind --only", proc.stdout)
                self.assertNotIn("sudo:rmmod", proc.stderr)
                self.assertNotIn("sudo:insmod", proc.stderr)
                self.assertNotIn("health:post", calls)
                self.assertEqual(calls.count("timeout:--kill-after=5s 30s"), 2, calls)
                self.assertEqual(calls.count("health:pre"), 2, calls)
                if options.get("start_timeout"):
                    self.assertIn("systemd job may still be running", proc.stderr)
                    self.assertNotIn("is-active --quiet", calls)
                else:
                    self.assertEqual(calls.count("start nvidia-persistenced"), 1, calls)

    def test_display_timeout_does_not_restore_aliases_or_persistence(self):
        for module in ("nvidia_rs_modeset", "nvidia_rs_drm"):
            for status in (124, 1):
                with self.subTest(module=module, status=status):
                    proc, calls = self.exercise_reload("nvidia-modeset", persisted=True,
                                                       display_failure=(module, status))
                    self.assertNotEqual(proc.returncode, 0)
                    self.assertIn(f"fixture-rmmod:{module}", proc.stderr)
                    self.assertIn("service:stop nvidia-persistenced", calls)
                    self.assertNotIn("sudo:insmod", proc.stderr)
                    output = proc.stdout + proc.stderr + calls
                    for action in ("--bind --only", "service:start nvidia-persistenced"):
                        if status == 124:
                            self.assertNotIn(action, output)
                        else:
                            self.assertIn(action, output)
                    if status == 1:
                        self.assertEqual(calls.count("health:pre"), 2, calls)
                        self.assertEqual(calls.count("timeout:--kill-after=5s 30s"), 2, calls)

    def test_display_rmmod_failure_refuses_persistence_restore_when_unhealthy_or_non_live(self):
        for module in ("nvidia_rs_modeset", "nvidia_rs_drm"):
            for options in ({"restore_health_status": 1}, {"restore_state": "going"},
                            {"restore_state": "missing"}):
                with self.subTest(module=module, options=options):
                    proc, calls = self.exercise_reload("nvidia-modeset", persisted=True,
                                                       display_failure=(module, 1), **options)
                    self.assertEqual(proc.returncode, 1, proc.stderr)
                    self.assertIn("bash tools/bind_dev_nodes.sh --bind --only", proc.stdout)
                    self.assertNotIn("service:start nvidia-persistenced", calls)

    def test_reload_restores_only_saved_mounts_including_gpu_only(self):
        for aliases in ("", "nvidia12", "nvidia-uvm nvidia12 nvidia-modeset"):
            with self.subTest(aliases=aliases):
                proc, calls = self.exercise_reload(aliases)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                calls = [line for line in proc.stdout.splitlines()
                         if line.startswith("bash tools/bind_dev_nodes.sh")]
                expected = ["bash tools/bind_dev_nodes.sh --unbind --only".split() + aliases.split()]
                if aliases:
                    expected.append(["bash", "tools/bind_dev_nodes.sh", "--bind", "--only"] + aliases.split())
                self.assertEqual([line.split() for line in calls], expected)


class TestReloadFixtureCleanup(unittest.TestCase):
    # Keep these process-wide mocks out of the concurrent TestDevLoopScripts suite.
    def test_other_disposition_of_sigchld_starts_nothing(self):
        with (mock.patch.object(signal, "getsignal", return_value=signal.SIG_IGN), mock.patch.object(subprocess, "Popen") as start,
              mock.patch.object(os, "killpg") as kill, self.assertRaisesRegex(RuntimeError, "SIGCHLD")):
            TestDevLoopScripts().exercise_reload()
        start.assert_not_called()
        kill.assert_not_called()

    def test_failed_group_cleanup_does_not_keep_the_detached_command(self):
        failure, pids, real = OSError("no such group"), [], processes.end_group

        def fails(run, **options):
            pids.append(int((Path(run.args[3]).parents[1] / "stuck").read_text()))
            real(run, **options)
            raise failure
        with (mock.patch.object(processes, "end_group", fails), mock.patch.object(processes, "wait_unreaped", side_effect=AssertionError("stopped early")),
              self.assertRaises(OSError) as raised):
            TestDevLoopScripts().exercise_reload(stuck="rmmod nvidia_rs", stop=signal.SIGKILL)
        self.assertIs(raised.exception, failure)
        self.assertFalse(processes.is_pid_running(pids[0]))

    def test_failed_flock_closes_the_fixture_descriptor(self):
        failure = OSError("fixture lock failed")
        with mock.patch.object(fcntl, "flock", side_effect=failure) as acquire:
            with self.assertRaises(OSError) as raised:
                TestDevLoopScripts().exercise_reload(hold_lock=True)
            self.assertIs(raised.exception, failure)
            fd, flags = acquire.call_args.args
            self.assertEqual(flags, fcntl.LOCK_EX | fcntl.LOCK_NB)
            with self.assertRaises(OSError) as closed:
                os.fstat(fd)
            self.assertEqual(closed.exception.errno, errno.EBADF)


class TestBindDevNodesArguments(unittest.TestCase):
    def run_script(self, args, uvm_entry=None, node_names=(), unbind_success=False,
                   foreign_mount_ns=False, extra_env=None, container_marker=False):
        bash = shutil.which("bash")
        if bash is None:
            self.skipTest("bash not available")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            for name in ("dev", "sys", "proc", "bin"):
                (root / name).mkdir()
            modules = root / "sys/module"
            (modules / "nvidia_rs").mkdir(parents=True)
            if uvm_entry == "stock":
                (modules / "nvidia_uvm").mkdir()
            elif uvm_entry:
                (modules / uvm_entry).mkdir(exist_ok=True)
                (modules / "nvidia_uvm").symlink_to(uvm_entry)
            # Redirect fixed device paths and trap commands so regressions cannot
            # touch host devices. The stub makes an accidental --unbind observable.
            source = sandboxed_bind_script(root)
            script = root / "bind_dev_nodes.sh"
            script.write_text(source)
            for name in ("nvidiactl", *node_names):
                (root / "dev" / name).touch()
            if container_marker:
                (root / ".dockerenv").touch()
            if foreign_mount_ns:
                for pid in ("1", "self"):
                    (root / "proc" / pid / "ns").mkdir(parents=True)
                    (root / "proc" / pid / "ns" / "mnt").touch()
            log = root / "commands.log"
            for name in ("mountpoint", "mount", "umount", "mknod", "chmod", "chown", "rm", "rmdir",
                         "mkdir", "touch", "stat", "grep", "awk", "cat"):
                command = root / "bin" / name
                status = {"mountpoint": 1, "rm": 0}.get(name, 97) if unbind_success else 97
                command.write_text(
                    '#!/bin/sh\n'
                    'printf "%s\\n" "${0##*/} $*" >> "$NODE_COMMAND_LOG"\n'
                    f'exit {status}\n'
                )
                command.chmod(0o755)
            env = os.environ.copy()
            env.pop("NV_RS_BIND_ALLOW_NONHOST_NS", None)
            env.update(PATH=str(root / "bin"), NODE_COMMAND_LOG=str(log))
            env.update(extra_env or {})
            proc = subprocess.run(
                [bash, str(script), *args],
                check=False, env=env, capture_output=True, text=True, timeout=HANG_TIMEOUT,
            )
            return proc, log.read_text() if log.exists() else ""

    def test_unbind_ignores_noncanonical_gpu_names(self):
        valid = ("nvidia0", "nvidia12", "nvidia-uvm", "nvidia-modeset")
        foreign = ("nvidia0-backup", "nvidia1old", "nvidia01", "nvidia00", "nvidia12.bak")
        proc, calls = self.run_script(["--unbind"], node_names=valid + foreign,
                                      unbind_success=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        removals = [Path(line.split()[-1]).name for line in calls.splitlines()
                    if line.startswith("rm ")]
        self.assertCountEqual(removals, ("nvidiactl", *valid))
        for name in foreign:
            self.assertNotIn(f"/{name}", calls)

    def test_rejects_invalid_arguments_before_device_operations(self):
        for args in (
            ["--bind", "extra"], ["--unbind", "--help"], ["--unbind", "extra"],
            ["--help", "extra"], ["-h", "extra"], ["--bogus"], [""],
            ["--bind", "--only", "../nvidia0"], ["--unbind", "--only", "nvidia01"],
            ["--bind", "--only", "nvidia0", "nvidia0"], ["--list-bound", "--only"],
        ):
            with self.subTest(args=args):
                proc, calls = self.run_script(args)
                self.assertEqual(proc.returncode, 2, proc.stderr)
                self.assertIn("Usage:", proc.stderr)
                self.assertEqual(calls, "")

    def test_help_exits_before_device_checks(self):
        for args in (["--help"], ["-h"]):
            with self.subTest(args=args):
                proc, calls = self.run_script(args)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertIn("Usage:", proc.stdout)
                self.assertEqual(proc.stderr, "")
                self.assertEqual(calls, "")

    def test_default_mode_remains_bind(self):
        for args in ([], ["--bind"]):
            with self.subTest(args=args):
                proc, calls = self.run_script(args)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("nvidia-rs-rmapi-ctl not found", proc.stderr)
                self.assertEqual(calls, "")

    def test_bind_refuses_a_foreign_mount_namespace(self):
        proc, calls = self.run_script(["--bind"], foreign_mount_ns=True)
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn("not in the host mount namespace", proc.stderr)
        self.assertEqual(calls, "")
        proc, _ = self.run_script(["--bind"], foreign_mount_ns=True,
                                  extra_env={"NV_RS_BIND_ALLOW_NONHOST_NS": "1"})
        self.assertNotIn("not in the host mount namespace", proc.stderr)

    def test_bind_refuses_a_container_marker(self):
        proc, calls = self.run_script(["--bind"], container_marker=True)
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn("not in the host mount namespace", proc.stderr)
        self.assertEqual(calls, "")

    def test_builtin_uvm_sysfs_alias_allows_binding(self):
        proc, calls = self.run_script(["--bind"], uvm_entry="nvidia_rs")
        self.assertIn("nvidia-rs-rmapi-ctl not found", proc.stderr)
        self.assertEqual(calls, "")

    def test_stock_or_foreign_uvm_entry_blocks_binding(self):
        for entry in ("stock", "other_module"):
            with self.subTest(entry=entry):
                proc, calls = self.run_script(["--bind"], uvm_entry=entry)
                self.assertIn("stock NVIDIA kernel module", proc.stderr)
                self.assertEqual(calls, "")

    def test_bind_enforces_nvidia_caps_modes(self):
        bash = shutil.which("bash")
        if bash is None or not Path("/dev/null").is_char_device():
            self.skipTest("bash or /dev/null char device not available")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            for name in ("dev", "sys/module/nvidia_rs", "proc", "bin"):
                (root / name).mkdir(parents=True)
            (root / "dev/nvidia-rs-rmapi-ctl").symlink_to("/dev/null")
            (root / "proc/devices").write_text(
                "Character devices:\n195 nvidia-ctl\n195 nvidia-gpu\n235 nvidia-caps\n"
                "Block devices:\n"
            )
            source = sandboxed_bind_script(root)
            script = root / "bind_dev_nodes.sh"
            script.write_text(source)
            log = root / "commands.log"
            for name in ("mknod", "chmod", "chown", "mountpoint", "mount", "umount", "rm", "mkdir"):
                cmd = root / "bin" / name
                status = 1 if name == "mountpoint" else 0
                cmd.write_text(
                    '#!/bin/sh\n'
                    'printf "%s\\n" "${0##*/} $*" >> "$NODE_COMMAND_LOG"\n'
                    f'exit {status}\n'
                )
                cmd.chmod(0o755)
            for name in ("grep", "awk", "stat"):
                real = shutil.which(name)
                if real is None:
                    self.skipTest(f"{name} not available")
                (root / "bin" / name).symlink_to(real)
            env = os.environ.copy()
            env.update(PATH=str(root / "bin"), NODE_COMMAND_LOG=str(log))
            proc = subprocess.run(
                [bash, str(script), "--bind"],
                check=False, env=env, capture_output=True, text=True, timeout=HANG_TIMEOUT,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            lines = log.read_text().splitlines()
            caps = f"{root}/dev/nvidia-caps"
            self.assertIn(f"mknod -m 400 {caps}/nvidia-cap1 c 235 1", lines)
            self.assertIn(f"chmod 400 {caps}/nvidia-cap1", lines)
            self.assertIn(f"mknod -m 444 {caps}/nvidia-cap2 c 235 2", lines)
            self.assertIn(f"chmod 444 {caps}/nvidia-cap2", lines)
            self.assertIn(f"mknod -m 400 {caps}/nvidia-cap4323 c 235 4323", lines)
            self.assertIn(f"chmod 400 {caps}/nvidia-cap4323", lines)


class TestSelectedDeviceAliases(unittest.TestCase):
    def exercise(self, args, mounted=(), missing=(), foreign=(), caps=False,
                 symlink_sources=(), mount_error=0, unmount_error=False, vanish_after_ctl=False,
                 modeset_entry=None, stale=None, stale_fs="0:5", rdev=None):
        real_stat = shutil.which("stat")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            for name in ("dev", "sys", "proc", "bin"):
                (root / name).mkdir()
            if modeset_entry is not None:
                modules = root / "sys/module"
                (modules / "nvidia_rs_modeset").mkdir(parents=True)
                if modeset_entry == "stock":
                    (modules / "nvidia_modeset").mkdir()
                else:
                    (modules / modeset_entry).mkdir(exist_ok=True)
                    (modules / "nvidia_modeset").symlink_to(modeset_entry)
            (root / "proc/devices").write_text("Character devices:\n246 nvidia-caps\n" if caps else "")
            sources = {"nvidiactl": "nvidia-rs-rmapi-ctl", "nvidia12": "nvidia-rs-rmapi-gpu12",
                       "nvidia-uvm": "nvidia-rs-uvm", "nvidia-modeset": "nvidia-rs-modeset"}
            for alias, src in sources.items():
                if alias not in missing:
                    (root / "dev" / src).write_text("source")
                dest = root / "dev" / alias
                if alias in mounted and alias not in foreign and alias not in (stale or {}):
                    dest.hardlink_to(root / "dev" / src)
                else:
                    dest.write_text("unrelated")
                if alias in symlink_sources:
                    source_path = root / "dev" / src
                    actual = source_path.with_name(src + ".real")
                    source_path.rename(actual)
                    source_path.symlink_to(actual.name)
            (root / "dev/nvidia0-backup").write_text("unrelated")
            # Stale aliases: the mount on the alias names its root (source) as the kernel prints it.
            if stale is not None:
                lines = [f"22 1 0:5 / {root}/dev rw,nosuid shared:2 - devtmpfs udev rw"]
                # A tuple of roots gives several records at one alias, in that order (an overmount).
                records = [(alias, mount_root) for alias, roots in stale.items()
                           for mount_root in ((roots,) if isinstance(roots, str) else roots)]
                for mount_id, (alias, mount_root) in enumerate(records, 30):
                    lines.append(f"{mount_id} 22 {stale_fs} {mount_root} {root}/dev/{alias} "
                                 "rw,nosuid shared:2 - devtmpfs udev rw")
                (root / "proc/self").mkdir()
                (root / "proc/self/mountinfo").write_text("\n".join(lines) + "\n")
            source = sandboxed_bind_script(root)
            # Regular files stand in for devices; actual inode comparisons remain unchanged.
            source = source.replace(" -c ", " -f ")
            script = root / "bind.sh"
            script.write_text(source)
            for name in ("mountpoint", "mount", "umount", "mknod", "chmod"):
                command = root / "bin" / name
                command.write_text(
                    "#!/bin/sh\n"
                    'printf "%s\\n" "${0##*/} $*" >> "$TEST_ROOT/calls"\n'
                    'if [ "${0##*/}" = mountpoint ]; then\n'
                    '  [ "$TEST_MOUNT_ERROR" -eq 0 ] || exit "$TEST_MOUNT_ERROR"\n'
                    '  for path do :; done\n'
                    '  case " $TEST_MOUNTS " in *" ${path##*/} "*) exit 0;; *) exit 32;; esac\n'
                    'fi\n'
                    'if [ "${0##*/}" = umount ] && [ "$TEST_UNMOUNT_ERROR" = 1 ]; then exit 1; fi\n'
                    'if [ "$TEST_VANISH" = 1 ] && [ "$0" = "$TEST_ROOT/bin/mount" ]; then\n'
                    '  case "$*" in */dev/nvidiactl) rm -f "$TEST_ROOT/dev/nvidia-rs-rmapi-gpu12" "$TEST_ROOT/dev/nvidia-rs-modeset";; esac\n'
                    'fi\n'
                )
                command.chmod(0o755)
            if rdev:
                # Regular files all report device 0:0; rdev gives an alias another "%t:%T" for stat.
                cases = "".join(f'  {alias}) echo {value}; exit 0;;\n' for alias, value in rdev.items())
                (root / "bin/stat").write_text("#!/bin/sh\nfor path do :; done\ncase \"${path##*/}\" in\n"
                                               f"{cases}esac\nexec {real_stat} \"$@\"\n")
                (root / "bin/stat").chmod(0o755)
            env = dict(os.environ, PATH=f"{root}/bin:{os.defpath}", TEST_ROOT=td,
                       TEST_MOUNTS=" ".join(mounted), TEST_MOUNT_ERROR=str(mount_error),
                       TEST_UNMOUNT_ERROR=str(int(unmount_error)), TEST_VANISH=str(int(vanish_after_ctl)))
            proc = subprocess.run(["bash", str(script), *args], check=False, env=env,
                                  capture_output=True, text=True, timeout=HANG_TIMEOUT)
            log = root / "calls"
            return proc, log.read_text().splitlines() if log.exists() else []

    def test_snapshot_ignores_unmounted_and_noncanonical_names(self):
        proc, calls = self.exercise(["--list-bound"], mounted=("nvidia12", "nvidia-modeset", "nvidia0-backup"))
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(set(proc.stdout.split()), {"nvidia12", "nvidia-modeset"})
        self.assertTrue(all(line.startswith("mountpoint ") for line in calls))

    def test_snapshot_refuses_foreign_mount_before_mutation(self):
        proc, calls = self.exercise(["--list-bound"], mounted=("nvidia12",), foreign=("nvidia12",))
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("refusing unrelated mount", proc.stderr)
        self.assertTrue(all(line.startswith("mountpoint ") for line in calls))

    def test_snapshot_refuses_symlinked_source_even_with_matching_inode(self):
        proc, calls = self.exercise(["--list-bound"], mounted=("nvidia12",), symlink_sources=("nvidia12",))
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("refusing unrelated mount", proc.stderr)
        self.assertTrue(all(line.startswith("mountpoint ") for line in calls))

    def test_snapshot_lists_alias_whose_own_source_was_deleted(self):
        # A raw rmmod deletes /dev/nvidia-rs-uvm but leaves the bind mount; after a reload udev makes a new node.
        for missing in (("nvidia-uvm",), ()):
            with self.subTest(source_missing=bool(missing)):
                proc, calls = self.exercise(["--list-bound"], mounted=("nvidia-uvm",), missing=missing,
                                            stale={"nvidia-uvm": "/nvidia-rs-uvm//deleted"})
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(proc.stdout.split(), ["nvidia-uvm"])
                self.assertTrue(all(line.startswith("mountpoint ") for line in calls))

    def test_snapshot_still_refuses_other_deleted_or_live_sources(self):
        for mount_root, fs in (("/nvidia-rs-rmapi-gpu12//deleted", "0:5"), ("/nvidia-uvm//deleted", "0:5"),
                               ("/nvidia-rs-uvm", "0:5"), ("/nvidia-rs-uvm//deleted", "0:99")):
            with self.subTest(root=mount_root, fs=fs):
                proc, calls = self.exercise(["--list-bound"], mounted=("nvidia-uvm",),
                                            stale={"nvidia-uvm": mount_root}, stale_fs=fs)
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("refusing unrelated mount", proc.stderr)
                self.assertTrue(all(line.startswith("mountpoint ") for line in calls))

    def test_snapshot_refuses_stale_record_hidden_by_another_mount(self):
        # Two records at the alias (an unrelated mount over or under our deleted node's bind): ambiguous, refused.
        for roots in (("/nvidia-rs-uvm//deleted", "/nvidia-uvm"), ("/nvidia-uvm", "/nvidia-rs-uvm//deleted"),
                      ("/nvidia-rs-uvm//deleted", "/nvidia-rs-uvm//deleted")):
            with self.subTest(roots=roots):
                proc, calls = self.exercise(["--list-bound"], mounted=("nvidia-uvm",),
                                            stale={"nvidia-uvm": roots})
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("refusing unrelated mount", proc.stderr)
                self.assertEqual(proc.stdout, "")
                self.assertTrue(all(line.startswith("mountpoint ") for line in calls))

    def test_stale_alias_with_the_live_device_number_is_kept_on_bind(self):
        # The stale mount still opens the live device: --bind leaves it, so a failed rebind cannot drop the alias.
        stale = {"nvidia-uvm": "/nvidia-rs-uvm//deleted"}
        proc, calls = self.exercise(["--bind", "--only", "nvidia-uvm"], mounted=("nvidia-uvm",), stale=stale)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertTrue(all(line.startswith("mountpoint ") for line in calls), calls)

    def test_stale_alias_is_replaced_on_bind_and_dropped_on_unbind(self):
        stale = {"nvidia-uvm": "/nvidia-rs-uvm//deleted"}
        proc, calls = self.exercise(["--bind", "--only", "nvidia-uvm"], mounted=("nvidia-uvm",), stale=stale,
                                    rdev={"nvidia-uvm": "c3:1"})
        self.assertEqual(proc.returncode, 0, proc.stderr)
        mutations = [line for line in calls if not line.startswith("mountpoint ")]
        self.assertEqual(len(mutations), 2, calls)
        self.assertTrue(mutations[0].startswith("umount ") and mutations[0].endswith("/dev/nvidia-uvm"), calls)
        command, src, dst = mutations[1].rsplit(" ", 2)
        self.assertEqual(command, "mount --bind", calls)
        self.assertTrue(src.endswith("/dev/nvidia-rs-uvm") and dst.endswith("/dev/nvidia-uvm"), calls)
        # A deleted node of the same name on another filesystem is not ours: --bind keeps today's handling.
        proc, calls = self.exercise(["--bind", "--only", "nvidia-uvm"], mounted=("nvidia-uvm",), stale=stale,
                                    stale_fs="0:99")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertTrue(all(line.startswith("mountpoint ") for line in calls), calls)
        proc, calls = self.exercise(["--unbind", "--only", "nvidia-uvm"], mounted=("nvidia-uvm",), stale=stale)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertTrue(any(line.startswith("umount ") and line.endswith("/dev/nvidia-uvm") for line in calls),
                        calls)

    def test_snapshot_reports_mountpoint_errors_without_mutation(self):
        for status in (1, 126):
            with self.subTest(status=status):
                proc, calls = self.exercise(["--list-bound"], mount_error=status)
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn(f"mountpoint exit {status}", proc.stderr)
                self.assertTrue(all(line.startswith("mountpoint ") for line in calls))

    def test_selection_limits_bind_and_unbind(self):
        for mode in ("--bind", "--unbind"):
            with self.subTest(mode=mode):
                mounted = ("nvidia12", "nvidia-uvm") if mode == "--unbind" else ()
                proc, calls = self.exercise([mode, "--only", "nvidia12"], mounted=mounted)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                mutations = [line for line in calls if not line.startswith("mountpoint ")]
                self.assertEqual(len(mutations), 1, calls)
                self.assertTrue(mutations[0].endswith("/dev/nvidia12"), calls)
                self.assertNotIn("/dev/nvidia-uvm", "\n".join(calls))

    def test_selective_unbind_stops_at_first_failure(self):
        proc, calls = self.exercise(["--unbind", "--only", "nvidiactl", "nvidia-uvm"],
                                    mounted=("nvidiactl", "nvidia-uvm"), unmount_error=True)
        self.assertNotEqual(proc.returncode, 0)
        self.assertTrue(any(line.startswith("umount ") and line.endswith("/dev/nvidiactl") for line in calls))
        self.assertNotIn("/dev/nvidia-uvm", "\n".join(calls))

    def test_missing_selected_source_does_not_skip_healthy_alias(self):
        proc, calls = self.exercise(["--bind", "--only", "nvidiactl", "nvidia12"], missing=("nvidiactl",))
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("cannot restore selected alias nvidiactl", proc.stderr)
        self.assertTrue(any(line.startswith("mount --bind ") and line.endswith("/dev/nvidia12")
                            for line in calls), calls)

    def test_selected_source_disappearing_after_preflight_is_failure(self):
        for alias in ("nvidia12", "nvidia-modeset"):
            with self.subTest(alias=alias):
                proc, calls = self.exercise(["--bind", "--only", "nvidiactl", alias],
                                            vanish_after_ctl=True)
                self.assertNotEqual(proc.returncode, 0, calls)
                self.assertTrue(any(line.startswith("mount --bind ") and
                                    line.endswith("/dev/nvidiactl") for line in calls), calls)
                self.assertFalse(any(line.startswith("mount --bind ") and
                                     line.endswith("/dev/" + alias) for line in calls), calls)

    def test_selection_preserves_legacy_capability_provisioning(self):
        for aliases, count in (([], 0), (["nvidia12"], 0), (["nvidia-modeset"], 0),
                               (["nvidiactl"], 3), (["nvidia-uvm"], 3)):
            with self.subTest(aliases=aliases):
                proc, calls = self.exercise(["--bind", "--only", *aliases], caps=True)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                created = [line for line in calls if line.startswith("mknod ")]
                self.assertEqual(len(created), count, calls)
                self.assertTrue(all("/dev/nvidia-caps/nvidia-cap" in line for line in created), calls)

    def test_selective_unbind_scopes_caps_cleanup(self):
        cases = (
            # (name, args, mounted, char_nodes, live_symlinks, broken_symlinks, mountpoint_err, expect_caps_removed)
            ("full_unbind_removes_caps", ["--unbind"], ("nvidiactl", "nvidia-uvm"), (), (), (), 0, True),
            ("empty_only_preserves_caps", ["--unbind", "--only"], ("nvidiactl", "nvidia-uvm"), (), (), (), 0, False),
            ("gpu_only_preserves_caps", ["--unbind", "--only", "nvidia12"], ("nvidia12", "nvidiactl"), (), (), (), 0, False),
            ("modeset_only_preserves_caps", ["--unbind", "--only", "nvidia-modeset"], ("nvidia-modeset", "nvidia-uvm"), (), (), (), 0, False),
            ("ctl_unbind_keeps_caps_when_uvm_mounted", ["--unbind", "--only", "nvidiactl"], ("nvidiactl", "nvidia-uvm"), (), (), (), 0, False),
            ("uvm_unbind_keeps_caps_when_ctl_mounted", ["--unbind", "--only", "nvidia-uvm"], ("nvidiactl", "nvidia-uvm"), (), (), (), 0, False),
            ("ctl_unbind_keeps_caps_when_uvm_char_node", ["--unbind", "--only", "nvidiactl"], ("nvidiactl",), ("nvidia-uvm",), (), (), 0, False),
            ("ctl_unbind_keeps_caps_when_ctl_is_char_node", ["--unbind", "--only", "nvidiactl"], (), ("nvidiactl",), (), (), 0, False),
            ("uvm_unbind_keeps_caps_when_ctl_live_symlink", ["--unbind", "--only", "nvidia-uvm"], ("nvidia-uvm",), (), ("nvidiactl",), (), 0, False),
            ("uvm_unbind_removes_caps_when_ctl_broken_symlink", ["--unbind", "--only", "nvidia-uvm"], ("nvidia-uvm",), (), (), ("nvidiactl",), 0, True),
            ("ctl_unbind_keeps_caps_when_ctl_is_live_symlink", ["--unbind", "--only", "nvidiactl"], (), (), ("nvidiactl",), (), 0, False),
            ("ctl_unbind_removes_caps_when_ctl_broken_symlink", ["--unbind", "--only", "nvidiactl"], (), (), (), ("nvidiactl",), 0, True),
            ("ctl_unbind_keeps_caps_on_mountpoint_error", ["--unbind", "--only", "nvidiactl"], (), (), (), ("nvidiactl",), 1, False),
            ("ctl_unbind_removes_caps_when_uvm_absent", ["--unbind", "--only", "nvidiactl"], ("nvidiactl",), (), (), (), 0, True),
            ("both_unbind_removes_caps", ["--unbind", "--only", "nvidiactl", "nvidia-uvm"], ("nvidiactl", "nvidia-uvm"), (), (), (), 0, True),
        )
        for name, args, mounted, char_nodes, live_symlinks, broken_symlinks, mp_err, expect_removed in cases:
            with self.subTest(case=name), tempfile.TemporaryDirectory() as td:
                root = Path(td)
                for subdir in ("dev/nvidia-caps", "sys", "proc", "bin"):
                    (root / subdir).mkdir(parents=True)
                for minor in (1, 2, 4323):
                    (root / "dev/nvidia-caps" / f"nvidia-cap{minor}").write_text("cap")
                # Empty regular files model bind-mount stubs (removed by unbind_one);
                # non-empty regular files model live char device nodes (kept by unbind_one).
                for alias in mounted:
                    # Use a directory for unselected mounted siblings so source's -f
                    # (char-node stand-in) stays false and only mountpoint rc=0 preserves caps.
                    if args[1:2] == ["--only"] and alias not in args[2:]:
                        (root / "dev" / alias).mkdir()
                    else:
                        (root / "dev" / alias).write_text("")
                for alias in char_nodes:
                    (root / "dev" / alias).write_text("char-node")
                for alias in live_symlinks:
                    target = root / "dev" / f"nvidia-rs-live-{alias}"
                    target.write_text("char-node")
                    (root / "dev" / alias).symlink_to(target.name)
                for alias in broken_symlinks:
                    (root / "dev" / alias).symlink_to("missing-target")
                script = root / "bind.sh"
                script.write_text(sandboxed_bind_script(root).replace(" -c ", " -f "))
                mount_state = root / "mounted"
                mount_state.write_text("\n".join(mounted) + ("\n" if mounted else ""))
                (root / "bin/mountpoint").write_text(
                    "#!/bin/sh\n"
                    'for path do :; done\n'
                    'if [ "$TEST_MP_ERR" -ne 0 ] && { [ "${path##*/}" = nvidiactl ] || [ "${path##*/}" = nvidia-uvm ]; }; then\n'
                    '  [ "$1" = "--nofollow" ] && exit "$TEST_MP_ERR"\n'
                    'fi\n'
                    'grep -qx "${path##*/}" "$TEST_MOUNT_STATE" && exit 0\n'
                    'exit 32\n'
                )
                (root / "bin/mountpoint").chmod(0o755)
                (root / "bin/umount").write_text(
                    "#!/bin/sh\n"
                    'for path do :; done\n'
                    'grep -vx "${path##*/}" "$TEST_MOUNT_STATE" > "$TEST_MOUNT_STATE.new" || true\n'
                    'mv "$TEST_MOUNT_STATE.new" "$TEST_MOUNT_STATE"\n'
                )
                (root / "bin/umount").chmod(0o755)
                env = dict(os.environ, PATH=f"{root}/bin:{os.defpath}",
                           TEST_MOUNT_STATE=str(mount_state), TEST_MP_ERR=str(mp_err))
                proc = subprocess.run(["bash", str(script), *args], check=False, env=env,
                                      capture_output=True, text=True, timeout=HANG_TIMEOUT)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                expected_remaining = (
                    set() if args == ["--unbind"]
                    else {m for m in mounted if m not in args[2:]}
                )
                actual_remaining = set(mount_state.read_text().splitlines())
                self.assertEqual(actual_remaining, expected_remaining, name)
                for alias in live_symlinks:
                    link = root / "dev" / alias
                    self.assertTrue(link.is_symlink(), f"{name}: expected symlink {alias} preserved")
                    self.assertEqual(link.resolve(), (root / "dev" / f"nvidia-rs-live-{alias}").resolve(), name)
                caps_dir = root / "dev/nvidia-caps"
                if expect_removed:
                    self.assertFalse(caps_dir.exists(), f"{name}: expected /dev/nvidia-caps removed")
                else:
                    self.assertTrue(caps_dir.is_dir(), f"{name}: expected /dev/nvidia-caps preserved")
                    for minor in (1, 2, 4323):
                        self.assertTrue((caps_dir / f"nvidia-cap{minor}").exists(), name)

    def test_empty_selection_leaves_standard_aliases_untouched(self):
        for mode in ("--bind", "--unbind"):
            proc, calls = self.exercise([mode, "--only"])
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(calls, [])

    def test_modeset_sysfs_compat_allows_bind_while_stock_blocks(self):
        for args in (["--bind", "--only", "nvidia-modeset"], ["--bind"]):
            with self.subTest(args=args, modeset_entry="nvidia_rs_modeset"):
                proc, calls = self.exercise(args, modeset_entry="nvidia_rs_modeset")
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertTrue(any(line.startswith("mount --bind ") and
                                    line.endswith("/dev/nvidia-modeset") for line in calls), calls)
        proc, calls = self.exercise(["--bind", "--only", "nvidia-modeset"], modeset_entry="stock")
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("cannot restore selected alias nvidia-modeset", proc.stderr)
        self.assertFalse(any(line.endswith("/dev/nvidia-modeset") for line in calls), calls)

        proc, calls = self.exercise(["--bind"], modeset_entry="stock")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertFalse(any(line.endswith("/dev/nvidia-modeset") for line in calls), calls)


class TestExtractGv100Firmware(unittest.TestCase):
    def test_all_rejects_conflicting_pack_and_manifest_paths_before_writing(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            for out, manifest in (("gp104-runtime.fw", "gv100.json"),
                                  ("custom.fw", "gp100.fw"), ("custom.fw", "custom.fw")):
                with self.subTest(out=out, manifest=manifest):
                    pack = root / out
                    pack.write_bytes(b"existing pack")
                    proc = subprocess.run(
                        [sys.executable, str(REPO / "tools/extract_gv100_firmware.py"),
                         "--family", "all", "--out", str(pack), "--manifest", str(root / manifest),
                         "--rm-object", str(root / "missing-object")],
                        check=False, capture_output=True, text=True,
                    )
                    self.assertNotEqual(proc.returncode, 0)
                    self.assertIn("output path conflict", proc.stderr)
                    self.assertEqual(pack.read_bytes(), b"existing pack")
                    self.assertEqual(list(root.iterdir()), [pack])
                    pack.unlink()

    def test_all_rejects_implied_output_alias_of_rm_source(self):
        for alias in ("direct", "symlink", "hardlink", "directory-symlink"):
            with self.subTest(alias=alias), tempfile.TemporaryDirectory() as td:
                root = Path(td)
                implied = root / "gp104-runtime.fw"
                source = implied if alias == "direct" else root / "rm-object"
                source.write_bytes(b"source")
                if alias == "symlink":
                    implied.symlink_to(source)
                if alias == "hardlink":
                    implied.hardlink_to(source)
                if alias == "directory-symlink":
                    directory = root / "inputs"
                    directory.mkdir()
                    implied.symlink_to(directory, target_is_directory=True)
                    (directory / "rm").symlink_to(source)
                    source = implied / "rm"
                before = set(root.iterdir())
                proc = subprocess.run(
                    [sys.executable, str(REPO / "tools/extract_gv100_firmware.py"),
                     "--family", "all", "--out", str(root / "gv100.fw"),
                     "--manifest", str(root / "manifest.json"), "--rm-object", str(source)],
                    check=False, capture_output=True, text=True,
                )
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("output path conflict", proc.stderr)
                self.assertEqual(set(root.iterdir()), before)
                self.assertEqual(source.read_bytes(), b"source")

    def test_atomic_write_sets_readable_mode_and_preserves_existing_metadata(self):
        spec = importlib.util.spec_from_file_location(
            "extract_gv100_firmware", REPO / "tools/extract_gv100_firmware.py"
        )
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "manifest.json"
            mod._atomic_write_bytes(p, b"first\n")
            self.assertEqual(p.read_bytes(), b"first\n")
            self.assertEqual(stat.S_IMODE(p.stat().st_mode), 0o644)

            p.chmod(0o640)
            st_before = p.stat()
            with mock.patch.object(mod.os, "chown", wraps=mod.os.chown) as chown_mock:
                mod._atomic_write_bytes(p, b"second\n")
            self.assertEqual(p.read_bytes(), b"second\n")
            self.assertEqual(stat.S_IMODE(p.stat().st_mode), 0o640)
            chown_mock.assert_called_once()
            self.assertEqual(chown_mock.call_args.args[1:], (st_before.st_uid, st_before.st_gid))

    def test_missing_rm_object_gives_clean_error(self):
        proc = subprocess.run(
            [sys.executable, str(REPO / "tools/extract_gv100_firmware.py"),
             "--rm-object", "/nonexistent/nv-kernel.o_binary"],
            check=False, capture_output=True,
            text=True,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("kernel object not found", proc.stderr)
        self.assertNotIn("Traceback", proc.stderr)

    def test_gp100_pack_carries_the_records_of_the_protected_image(self):
        spec = importlib.util.spec_from_file_location(
            "extract_gv100_firmware", REPO / "tools/extract_gv100_firmware.py"
        )
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        # A made-up object: every descriptor stores its own address, uncompressed.
        base = 0x1140000
        data = bytearray(0x30000)
        pointers = {}

        def descriptor(address):
            struct.pack_into("<IIQI", data, address - base, 4, 4, 0, 2)
            struct.pack_into("<I", data, address - base + 0x18000, address)
            pointers[address + 8] = address + 0x18000
            return address

        # Two GM20x bundles share a descriptor; the second retains its own record.
        entries = {0x11432e0: ((0x12, 0x114fb00), (0x23, 0x114fb18)),
                   0x11432b8: ((0x23, 0x1157000), (0x18, 0x1157030)),
                   0x1143200: ((0x23, 0x1157000), (0x18, 0x1157018)),
                   0x1143290: ((0x23, 0x1157048), (0x18, 0x1157060)),
                   0x1143150: ((0x23, 0x1157078), (0x18, 0x1157090)),
                   0x1143740: ((0x12, 0x114f6b0), (0x23, 0x114f6c8)),
                   0x1146f18: ((0x23, 0x114b318), (0x18, 0x114b330),
                               (0x31, 0x114b348), (0x32, 0x114b360),
                               (0x0d, 0x114b378), (0x0e, 0x114b390))}
        bundles = {*mod.BUNDLES, *mod.LATER_BUNDLES, *mod.MINION_BUNDLES,
                   *(bundle for family in mod.LEGACY_FAMILY_BUNDLES.values() for bundle in family)}
        for number, bundle in enumerate(sorted(bundles)):
            tagged = entries.get(bundle, ((0x23, 0x1156000 + 0x18 * number),))
            struct.pack_into("<I", data, bundle - base, len(tagged))
            for index, (tag, address) in enumerate(tagged):
                struct.pack_into("<I", data, bundle - base + 8 + 16 * index, tag)
                pointers[bundle + 16 + 16 * index] = descriptor(address)
        for address in (*mod.DIRECT, *mod.LATER_DIRECT, *mod.UNLOAD_DIRECT, *mod.MSENC_DIRECT,
                        *mod.GP104_WPR_DESCRIPTORS, *mod.GP104_NVENC_DESCRIPTORS,
                        *mod.GP100_WPR_DESCRIPTORS, *mod.GM107_GR_DESCRIPTORS):
            descriptor(address)

        def table(path):
            blob = path.read_bytes()
            count, = struct.unpack_from("<I", blob, 12)
            rows = [struct.unpack_from("<8I", blob, 48 + 64 * index) for index in range(count)]
            for address, _, _, _, stored, _, offset, _ in rows:
                self.assertEqual(blob[offset:offset + stored], address.to_bytes(4, "little"))
            return [(address, bundle, tag) for address, bundle, tag, *_ in rows]

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            source = root / "nv-kernel.o_binary"
            source.write_bytes(b"made-up object")
            digest = hashlib.sha256(source.read_bytes()).hexdigest()
            arguments = ["--rm-object", str(source), "--family", "all",
                         "--out", str(root / "gv100.fw"), "--manifest", str(root / "gv100.json")]
            with mock.patch.object(mod, "DIGEST", digest), \
                    mock.patch.object(mod, "_parse_elf_regions",
                                      return_value=({0: (base, bytes(data))}, pointers)), \
                    mock.patch("builtins.print"):
                self.assertEqual(mod.main(arguments), 0)
                for family in ("gm20x", "gp100", "gp10x"):
                    with self.subTest(family=family):
                        mod.verify_pack(root / f"{family}.fw", family)
                gp100 = table(root / "gp100.fw")
                gp104 = table(root / "gp104-runtime.fw")
                gp10x = table(root / "gp10x.fw")

                # A file of the older extractor is stale.
                self.assertEqual(mod.main([*arguments, "--check"]), 0)
                with mock.patch.dict(mod.FAMILY_DESCRIPTORS, {"gp100": ()}):
                    self.assertEqual(mod.main([*arguments, "--family", "gp100"]), 0)
                self.assertEqual(table(root / "gp100.fw"), gp100[:len(gp100) - 14])
                with self.assertRaisesRegex(SystemExit, "gp100.fw .* stale"):
                    mod.main([*arguments, "--family", "gp100", "--check"])

        # The PMU image and layout stay the tagged records of their bundle, once.
        tagged = [address for address, bundle, _ in gp100 if bundle]
        direct = [address for address, bundle, _ in gp100 if not bundle]
        self.assertEqual(tagged[-2:], [0x114f6b0, 0x114f6c8])
        self.assertEqual(direct, [address for address in mod.GP100_WPR_DESCRIPTORS
                                  if address not in (0x114f6b0, 0x114f6c8)])
        self.assertEqual(len(mod.GP100_WPR_DESCRIPTORS), 16)
        self.assertEqual(len({address for address, _, _ in gp100}), len(gp100))
        self.assertEqual([address for address, bundle, _ in gp104 if not bundle],
                         list(mod.GP104_WPR_DESCRIPTORS + mod.GP104_NVENC_DESCRIPTORS))
        self.assertEqual(mod.GP104_NVENC_DESCRIPTORS, (0x114aca0, 0x114add8))
        self.assertEqual(mod.GP104_NVDEC_HS_BUNDLE, 0x1146f18)
        self.assertEqual(
            [(tag, address) for address, bundle, tag in gp104
             if bundle == mod.GP104_NVDEC_HS_BUNDLE],
            [(0x23, 0x114b318), (0x18, 0x114b330), (0x31, 0x114b348),
             (0x32, 0x114b360), (0x0d, 0x114b378), (0x0e, 0x114b390)],
        )
        self.assertTrue(
            all((mod.GP104_NVDEC_HS_BUNDLE, tag) in mod.FAMILY_REQUIRED_TAGS["gp104-runtime"]
                for tag in (0x23, 0x18, 0x31, 0x32, 0x0d, 0x0e))
        )
        self.assertTrue(all(bundle for _, bundle, _ in gp10x))

    def test_legacy_family_check_mode_does_not_write_and_detects_staleness(self):
        if not STOCK_OBJ.is_file():
            self.skipTest("580.178.04 nv-kernel.o_binary not present on host")
        with tempfile.TemporaryDirectory() as td:
            out_gv = Path(td) / "gv100.fw"
            out_gm = Path(td) / "gm20x.fw"
            manifest = Path(td) / "gv100.json"

            # --check on missing gm20x.fw must fail and NOT create gm20x.fw
            proc = subprocess.run(
                [sys.executable, str(REPO / "tools/extract_gv100_firmware.py"),
                 "--rm-object", str(STOCK_OBJ), "--family", "gm20x",
                 "--out", str(out_gv), "--manifest", str(manifest), "--check"],
                check=False, capture_output=True,
                text=True,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertFalse(out_gm.exists(), "--check must never write gm20x.fw")

            # Extract gm20x.fw, then --check must pass
            proc = subprocess.run(
                [sys.executable, str(REPO / "tools/extract_gv100_firmware.py"),
                 "--rm-object", str(STOCK_OBJ), "--family", "gm20x",
                 "--out", str(out_gv), "--manifest", str(manifest)],
                check=False, capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertTrue(out_gm.is_file())

            proc = subprocess.run(
                [sys.executable, str(REPO / "tools/extract_gv100_firmware.py"),
                 "--rm-object", str(STOCK_OBJ), "--family", "gm20x",
                 "--out", str(out_gv), "--manifest", str(manifest), "--check"],
                check=False, capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)

            # Corrupt one byte -> --check must fail
            data = bytearray(out_gm.read_bytes())
            data[-1] ^= 0xff
            out_gm.write_bytes(bytes(data))
            proc = subprocess.run(
                [sys.executable, str(REPO / "tools/extract_gv100_firmware.py"),
                 "--rm-object", str(STOCK_OBJ), "--family", "gm20x",
                 "--out", str(out_gv), "--manifest", str(manifest), "--check"],
                check=False, capture_output=True,
                text=True,
            )
            self.assertNotEqual(proc.returncode, 0)

    def test_verify_pack_checks_family_requirements_and_digests_without_rm_object(self):
        spec = importlib.util.spec_from_file_location(
            "extract_gv100_firmware", REPO / "tools/extract_gv100_firmware.py"
        )
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        def raw_deflate(data: bytes, level: int = zlib.Z_DEFAULT_COMPRESSION) -> bytes:
            comp = zlib.compressobj(level=level, wbits=-15)
            return comp.compress(data) + comp.flush()

        expected_gp104_nvdec_hs = (
            (0x23, 0x114b318, 3584, 0xb),
            (0x18, 0x114b330, 36, 0xb),
            (0x31, 0x114b348, 4, 0xa),
            (0x32, 0x114b360, 4, 0xa),
            (0x0d, 0x114b378, 16, 0xa),
            (0x0e, 0x114b390, 16, 0xa),
        )
        self.assertEqual(mod.GP104_NVDEC_HS_ENTRIES, expected_gp104_nvdec_hs)
        gp104_nvdec_specs = {
            tag: (desc, size, flags) for tag, desc, size, flags in expected_gp104_nvdec_hs
        }

        def make_recs(bundles, directs, required_tags=()):
            recs = []
            next_desc = 0x1000
            tags_by_bundle = {}
            for b, t in required_tags:
                tags_by_bundle.setdefault(b, []).append(t)
            for b in sorted(bundles):
                for tag in tags_by_bundle.get(b, (1,)):
                    if b == mod.GP104_NVDEC_HS_BUNDLE and tag in gp104_nvdec_specs:
                        desc, decoded_size, flags = gp104_nvdec_specs[tag]
                        raw = b"\x00" * decoded_size
                        stored = raw_deflate(raw) if (flags & 1) else raw
                    else:
                        desc, decoded_size, flags, stored = next_desc, 4, 0, b"abcd"
                        next_desc += 1
                    recs.append({
                        "descriptor": desc,
                        "bundle": b,
                        "tag": tag,
                        "decoded_size": decoded_size,
                        "stored_bytes": len(stored),
                        "flags": flags,
                        "stored": stored,
                    })
            for d in directs:
                recs.append({
                    "descriptor": d,
                    "bundle": 0,
                    "tag": 0,
                    "decoded_size": 4,
                    "stored_bytes": 4,
                    "flags": 0,
                    "stored": b"efgh",
                })
            return recs

        script = str(REPO / "tools/extract_gv100_firmware.py")

        def run_verify(target_pack, family, *extra):
            return subprocess.run(
                [sys.executable, script, "--verify-pack", str(target_pack), "--family", family, *extra],
                check=False, capture_output=True,
                text=True,
            )

        with tempfile.TemporaryDirectory() as td:
            pack = Path(td) / "gp104-runtime.fw"
            bundles, directs, req_tags = mod._expected_family_spec("gp104-runtime")
            valid_recs = make_recs(bundles, directs, req_tags)
            valid_blob = mod.pack_container(valid_recs)
            pack.write_bytes(valid_blob)
            proc = run_verify(pack, "gp104-runtime")
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("does not authenticate", proc.stderr)

            # The stored checksum is not a trusted signature: a forged checksum must never pass silently.
            tampered = bytearray(valid_blob)
            size, offset = struct.unpack_from("<I4xI", tampered, 48 + 16)
            tampered[offset] ^= 1
            tampered[80:112] = hashlib.sha256(tampered[offset:offset + size]).digest()
            pack.write_bytes(tampered)
            proc = run_verify(pack, "gp104-runtime")
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("does not authenticate", proc.stderr)

            # Compressed record (flags & 1 != 0, including stock metadata bits like 0xb)
            # must inflate to exactly decoded_size bytes; trailing bytes are ignored.
            deflated_16 = raw_deflate(b"0123456789abcdef")
            deflated_130k = raw_deflate(b"\x00" * 131072)
            deflated_192k_stored = raw_deflate(bytes(range(256)) * 768, level=0)
            for label, payload, decoded_sz in (
                ("small_with_trailing", deflated_16 + b"\x00\x00", 16),
                ("multi_chunk_exact", deflated_130k + b"\x00", 131072),
                ("multi_input_chunk_level0", deflated_192k_stored + b"\x00", 196608),
            ):
                with self.subTest(valid_compressed=label):
                    comp_recs = [dict(r) for r in valid_recs]
                    comp_recs[0].update(flags=0xb, decoded_size=decoded_sz, stored=payload,
                                        stored_bytes=len(payload))
                    pack.write_bytes(mod.pack_container(comp_recs))
                    proc = run_verify(pack, "gp104-runtime")
                    self.assertEqual(proc.returncode, 0, proc.stderr)

            for case, payload, decoded_sz, err_pat in (
                ("invalid_block_type", b"\xff\xff\xff\xff", 16, "invalid compressed payload"),
                ("unterminated_dummy", b"abcd", 16, "compressed size mismatch"),
                ("truncated_stream", deflated_16[:-2], 16, "compressed size mismatch|invalid compressed payload"),
                ("decoded_too_short", raw_deflate(b"short12bytes"), 16, "compressed size mismatch"),
                ("decoded_too_long", raw_deflate(b"0123456789abcdefXXXX"), 16, "compressed size mismatch"),
                ("multi_chunk_too_long", deflated_130k, 131071, "compressed size mismatch"),
                ("multi_chunk_exact_boundary_overrun", deflated_130k, 65536, "compressed size mismatch"),
                ("multi_input_chunk_level0_overrun", deflated_192k_stored, 196607, "compressed size mismatch"),
            ):
                with self.subTest(compressed_case=case):
                    bad_comp = dict(valid_recs[0], flags=1, decoded_size=decoded_sz,
                                    stored=payload, stored_bytes=len(payload))
                    pack.write_bytes(mod.pack_container([bad_comp, *valid_recs[1:]]))
                    with self.assertRaisesRegex(SystemExit, err_pat):
                        mod.verify_pack(pack, "gp104-runtime")

            for flags, decoded, stored in ((0, 0, b""), (1, 0, b"abcd"), (1, 4, b"")):
                with self.subTest(flags=flags, decoded=decoded, stored=stored):
                    empty = dict(valid_recs[0], flags=flags, decoded_size=decoded,
                                 stored=stored, stored_bytes=len(stored))
                    pack.write_bytes(mod.pack_container([empty, *valid_recs[1:]]))
                    with self.assertRaisesRegex(SystemExit, "empty record"):
                        mod.verify_pack(pack, "gp104-runtime")

            # Stored-only record (flags & 1 == 0) with decoded_size != stored_bytes is rejected.
            bad_size_recs = [dict(r) for r in valid_recs]
            bad_size_recs[0]["decoded_size"] = 8
            pack.write_bytes(mod.pack_container(bad_size_recs))
            proc = run_verify(pack, "gp104-runtime")
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("stored-only size mismatch", proc.stderr)

            # Missing a required runtime tag (ACR load/unload or SEC2 loader) fails.
            for missing_bundle, missing_tag in (
                (0x1143150, 0x3a), (0x11401d8, 0x12), (0x11413c0, 0x23), (0x11410e8, 0x3b),
                (mod.GP104_NVDEC_HS_BUNDLE, 0x23), (mod.GP104_NVDEC_HS_BUNDLE, 0x0e),
            ):
                missing_tag_recs = [
                    r for r in valid_recs
                    if not (r["bundle"] == missing_bundle and r["tag"] == missing_tag)
                ]
                pack.write_bytes(mod.pack_container(missing_tag_recs))
                proc = run_verify(pack, "gp104-runtime")
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn(hex(missing_tag), proc.stderr)

            # Wrong descriptor ID, decoded size, or flags on GP104 NVDEC HS records fails.
            for label, target_tag, patch in (
                ("bad_descriptor", 0x23, {"descriptor": 0x2000013}),
                ("bad_size", 0x31, {"decoded_size": 8, "stored": b"\x00" * 8, "stored_bytes": 8}),
                ("bad_flags", 0x31, {"flags": 0x0}),
            ):
                with self.subTest(gp104_nvdec_hs_meta=label):
                    bad_recs = [
                        (dict(r, **patch)
                         if r["bundle"] == mod.GP104_NVDEC_HS_BUNDLE and r["tag"] == target_tag
                         else dict(r))
                        for r in valid_recs
                    ]
                    pack.write_bytes(mod.pack_container(bad_recs))
                    with self.assertRaisesRegex(SystemExit, "GP104 NVDEC HS tag .* metadata mismatch"):
                        mod.verify_pack(pack, "gp104-runtime")

            # Duplicate (bundle, tag) with a distinct descriptor ID must be rejected so a second
            # record cannot silently bypass the GP104 NVDEC HS metadata check.
            dup_tag_recs = [dict(r) for r in valid_recs]
            dup_tag_recs.append({
                "descriptor": 0x2000099,
                "bundle": mod.GP104_NVDEC_HS_BUNDLE,
                "tag": 0x31,
                "decoded_size": 8,
                "stored_bytes": 8,
                "flags": 0x0,
                "stored": b"\x00" * 8,
            })
            pack.write_bytes(mod.pack_container(dup_tag_recs))
            with self.assertRaisesRegex(SystemExit, r"duplicate bundle/tag \(0x1146f18, 0x31\)"):
                mod.verify_pack(pack, "gp104-runtime")

            # Record count above runtime MAX_RECORDS (4096) is rejected.
            too_many_recs = [dict(r) for r in valid_recs]
            extra_desc = 0x20000
            while len(too_many_recs) <= mod.MAX_RECORDS:
                too_many_recs.append({
                    "descriptor": extra_desc,
                    "bundle": 0,
                    "tag": 0,
                    "decoded_size": 0,
                    "stored_bytes": 0,
                    "flags": 0,
                    "stored": b"",
                })
                extra_desc += 1
            pack.write_bytes(mod.pack_container(too_many_recs))
            proc = run_verify(pack, "gp104-runtime")
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("invalid record count", proc.stderr)

            # gv100 family passes with required bundles, direct descriptors, and ACR/LS/MINION/NVDEC tags.
            gv_pack = Path(td) / "gv100.fw"
            nvdec = (0x1146eb0, 0x1146be8)
            fallback = (0x23, 0x18)
            gv_bundles, gv_directs, _ = mod._expected_family_spec("gv100")
            gv_tags = {
                0x11430c8: (0x26, 0x1a, 0x24, 0x19, 0x3b, 0x3a, 0x39, 0x3d),
                0x11401d8: (0x12, 0x23),
                0x1141350: (0x26, 0x1a, 0x24, 0x19),
                0x1141058: (0x3b, 0x3a, 0x39, 0x3d),
                0x1143718: (0x12, 0x23),
                0x1140490: (0x23, 0x12, 0x27),
                0x1143968: (0x23, 0x18),
                **dict.fromkeys(nvdec, (0x31, 0x32, 0x0d, 0x0e)),
            }

            def gv_records(images):
                return make_recs(
                    gv_bundles,
                    gv_directs,
                    ((b, t) for b, tags in gv_tags.items() for t in tags + images.get(b, ())),
                )

            gv_recs = gv_records(dict.fromkeys(nvdec, fallback))
            gv_pack.write_bytes(mod.pack_container(gv_recs))
            proc = run_verify(gv_pack, "gv100")
            self.assertEqual(proc.returncode, 0, proc.stderr)

            def assert_missing_tag(bundle, tag):
                with self.assertRaises(SystemExit) as error:
                    mod.main(["--verify-pack", str(gv_pack), "--family", "gv100"])
                self.assertIn(str((hex(bundle), hex(tag))), str(error.exception))

            # Keep each bundle present while removing one runtime prerequisite.
            for bundle, tags in gv_tags.items():
                for tag in tags:
                    with self.subTest(bundle=hex(bundle), tag=hex(tag)):
                        gv_pack.write_bytes(mod.pack_container([
                            r for r in gv_recs if (r["bundle"], r["tag"]) != (bundle, tag)
                        ]))
                        assert_missing_tag(bundle, tag)

            # Missing bundle-carried GV100 direct descriptors (PMU/SEC2 LS, MINION) fail by ID.
            for missing_desc in (0x114f6e0, 0x1153b38, 0x114f3e0, 0x114f3f8):
                with self.subTest(gv100_missing_desc=hex(missing_desc)):
                    gv_pack.write_bytes(mod.pack_container([
                        r for r in gv_recs if r["descriptor"] != missing_desc
                    ]))
                    with self.assertRaisesRegex(SystemExit, hex(missing_desc)):
                        mod.verify_pack(gv_pack, "gv100")

            # Vary just one bundle; the other cannot supply its image or layout.
            for bundle in nvdec:
                images = dict.fromkeys(nvdec, fallback)
                for tags, missing in (
                    ((0x24, 0x19, 0x26, 0x1a), None),
                    ((0x24, 0x19) + fallback, None), ((0x26, 0x1a) + fallback, None),
                    ((), 0x23), ((0x23,), 0x18), ((0x18,), 0x23),
                    ((0x24, 0x19), 0x23), ((0x26, 0x1a), 0x23),
                    ((0x24,) + fallback, 0x19), ((0x26,) + fallback, 0x1a),
                ):
                    with self.subTest(bundle=hex(bundle), images=tags):
                        images[bundle] = tags
                        gv_pack.write_bytes(mod.pack_container(gv_records(images)))
                        if missing is None:
                            mod.verify_pack(gv_pack, "gv100")
                        else:
                            assert_missing_tag(bundle, missing)

            # --family all is refused by --verify-pack.
            proc = run_verify(pack, "all")
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("single family", proc.stderr)

            # --verify-pack and --check are mutually exclusive.
            proc = run_verify(pack, "gp104-runtime", "--check")
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("not allowed with argument", proc.stderr)

            # Legacy ACR image (0x23) and layout (0x18) tags are required while keeping the bundle present;
            # shared GP100 descriptors emitted under bundle 0x1143740 still satisfy descriptor checks.
            for fam, acr_bundle in (("gm20x", 0x11432b8), ("gp100", 0x1143290), ("gp10x", 0x1143150)):
                fam_bundles, fam_directs, fam_tags = mod._expected_family_spec(fam)
                fam_pack = Path(td) / f"{fam}-acr.fw"
                fam_recs = make_recs(fam_bundles, fam_directs, fam_tags)
                if fam == "gp100":
                    for r in fam_recs:
                        if r["descriptor"] == 0x114f6b0:
                            r["bundle"] = 0x1143740
                            r["tag"] = 0x12
                        elif r["descriptor"] == 0x114f6c8:
                            r["bundle"] = 0x1143740
                            r["tag"] = 0x23
                fam_pack.write_bytes(mod.pack_container(fam_recs))
                mod.verify_pack(fam_pack, fam)
                for missing_tag in (0x23, 0x18):
                    with self.subTest(family=fam, acr_bundle=hex(acr_bundle), missing_tag=hex(missing_tag)):
                        fam_pack.write_bytes(mod.pack_container([
                            r for r in fam_recs if (r["bundle"], r["tag"]) != (acr_bundle, missing_tag)
                        ]))
                        with self.assertRaises(SystemExit) as error:
                            mod.verify_pack(fam_pack, fam)
                        self.assertIn(str((hex(acr_bundle), hex(missing_tag))), str(error.exception))

            # Missing PMU HS boot loader header/code descriptor fails even when bundle 0x11432e0 is present.
            for fam in ("gp10x", "gp104-runtime"):
                fam_bundles, fam_directs, fam_tags = mod._expected_family_spec(fam)
                fam_pack = Path(td) / f"{fam}.fw"
                fam_recs = make_recs(fam_bundles, fam_directs, fam_tags)
                fam_pack.write_bytes(mod.pack_container(fam_recs))
                mod.verify_pack(fam_pack, fam)
                for missing_desc in (0x114fb00, 0x114fb18):
                    with self.subTest(family=fam, missing_desc=hex(missing_desc)):
                        fam_pack.write_bytes(mod.pack_container([
                            r for r in fam_recs if r["descriptor"] != missing_desc
                        ]))
                        with self.assertRaisesRegex(SystemExit, hex(missing_desc)):
                            mod.verify_pack(fam_pack, fam)

            # Missing required direct descriptor fails and names the missing ID.
            stale_blob = mod.pack_container(make_recs(bundles, (), req_tags))
            pack.write_bytes(stale_blob)
            proc = run_verify(pack, "gp104-runtime")
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("0x114b120", proc.stderr)

            # Duplicate descriptor ID is rejected.
            dup_recs = [dict(r) for r in valid_recs]
            dup_recs.append(dict(dup_recs[-1]))
            pack.write_bytes(mod.pack_container(dup_recs))
            proc = run_verify(pack, "gp104-runtime")
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("duplicate descriptor", proc.stderr)

            # Corrupted payload byte fails SHA-256 verification.
            corrupt = bytearray(valid_blob)
            corrupt[-1] ^= 0xff
            pack.write_bytes(bytes(corrupt))
            proc = run_verify(pack, "gp104-runtime")
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("digest mismatch", proc.stderr)

            # Overlapping or repeated payload ranges are rejected (prevents hash amplification).
            first_off, = struct.unpack_from("<I", valid_blob, 48 + 24)
            second_off, = struct.unpack_from("<I", valid_blob, 48 + 64 + 24)
            for label, patch in (
                ("identical_range", lambda b: struct.pack_into("<I", b, 48 + 64 + 24, first_off)),
                ("partial_overlap", lambda b: struct.pack_into("<I", b, 48 + 16, second_off - first_off + 2)),
            ):
                with self.subTest(overlap=label):
                    bad = bytearray(valid_blob)
                    patch(bad)
                    if label == "partial_overlap":
                        struct.pack_into("<I", bad, 48 + 12, second_off - first_off + 2)
                    pack.write_bytes(bytes(bad))
                    with self.assertRaisesRegex(SystemExit, "overlapping payload ranges"):
                        mod.verify_pack(pack, "gp104-runtime")

            # Header and record-table structural validation edge cases.
            for label, patch, expected_msg in (
                ("bad_magic", lambda b: b.__setitem__(slice(0, 8), b"BADMAGIC"), "bad magic"),
                ("bad_version", lambda b: struct.pack_into("<I", b, 8, 2), "version or source digest"),
                ("bad_source_digest", lambda b: b.__setitem__(16, b[16] ^ 0xff), "version or source digest"),
                ("zero_count", lambda b: struct.pack_into("<I", b, 12, 0), "invalid record count"),
                ("nonzero_reserved", lambda b: struct.pack_into("<I", b, 48 + 28, 1), "invalid record header"),
                ("misaligned_offset", lambda b: struct.pack_into("<I", b, 48 + 24, first_off + 4), "invalid record header"),
                ("offset_in_table", lambda b: struct.pack_into("<I", b, 48 + 24, 48), "invalid record header"),
                ("payload_overflow", lambda b: struct.pack_into("<I", b, 48 + 16, len(b)), "payload overflow"),
            ):
                with self.subTest(header_case=label):
                    bad = bytearray(valid_blob)
                    patch(bad)
                    pack.write_bytes(bytes(bad))
                    with self.assertRaisesRegex(SystemExit, expected_msg):
                        mod.verify_pack(pack, "gp104-runtime")


# TestDevLoopScripts mostly waits on the one-second polls of the scripts it runs, and each test has its own temporary tree, so its tests run in a thread pool.
# The slowest are submitted first, so that a free worker always takes the longest one left; a stale list only costs time.
SLOWEST_FIRST = (
    "test_staged_module_set_validates_vermagic_and_elf_abi_before_teardown",
    "test_restores_original_persistence_after_core_load",
    "test_persistence_needs_live_core_after_passive_check",
    "test_dev_reload_forwards_live_uvm_sysfs_compat_value",
    "test_unsafe_replacement_does_not_restart_persistence",
    "test_core_removal_refusal_restores_removed_bridges",
    "test_absent_or_inactive_persistence_needs_no_service_change",
    "test_mid_reload_rebuild_cannot_mix_staged_modules",
    "test_persistence_start_timeout_stops_reload_without_gpu_probe",
    "test_settle_failure_restores_persistence_before_reporting_exit_three",
)


class RecordedResult(unittest.TestResult):
    """One test's outcome calls, kept to be replayed on the run's result from the main thread."""

    def __init__(self):
        super().__init__()
        self.calls = []


for _name in ("addSuccess", "addError", "addFailure", "addSkip", "addExpectedFailure",
              "addUnexpectedSuccess", "addSubTest", "addDuration"):
    setattr(RecordedResult, _name, lambda self, *args, _name=_name: self.calls.append((_name, args)))


def run_recorded(test, failfast):
    recorded = RecordedResult()
    recorded.failfast = failfast  # a failed subtest then ends its test, as on the run's own result
    test.run(recorded)
    return test, recorded.calls


class ConcurrentSuite(unittest.TestSuite):
    """A suite that runs concurrently when it holds only TestDevLoopScripts tests, and as usual otherwise."""

    def run(self, result, debug=False):
        tests = list(self)
        if debug or not tests or not all(isinstance(test, TestDevLoopScripts) for test in tests):
            return super().run(result, debug)
        rank = {name: i for i, name in enumerate(SLOWEST_FIRST)}
        tests.sort(key=lambda test: rank.get(test._testMethodName, len(rank)))
        pool = ThreadPoolExecutor(min(8, 4 * (os.cpu_count() or 1)))
        try:
            futures = [pool.submit(run_recorded, test, result.failfast) for test in tests]
            for future in as_completed(futures):
                if future.cancelled():
                    continue
                test, calls = future.result()
                result.startTest(test)
                for name, args in calls:
                    getattr(result, name)(*args)
                result.stopTest(test)
                if result.shouldStop:  # -f after a failure, or -c after Ctrl-C: start no queued test, report the running ones
                    for queued in futures:
                        queued.cancel()
        finally:
            pool.shutdown(cancel_futures=True)  # an interrupted run starts no further test
        return result


if __name__ == "__main__":
    loader = unittest.TestLoader()
    loader.suiteClass = ConcurrentSuite
    unittest.main(testLoader=loader)
