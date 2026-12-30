#!/usr/bin/env python3
"""Offline tests for tools/ensure_host_rlibs.py and tools/host_rlib_env.sh."""

from __future__ import annotations

import concurrent.futures
from contextlib import suppress
import importlib.util
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from typing import Callable
import unittest
from unittest import mock

if __package__:
    from ._process_group import _communicate, _owns_group, termination_as_exit
else:
    from _process_group import _communicate, _owns_group, termination_as_exit

ROOT = Path(__file__).resolve().parents[2]
SUBPROCESS_TIMEOUT = 120
TERM_GRACE = 1.5  # Covers tools/ensure_host_rlibs.py's 1s rustc wait on SIGTERM.


def _proc_stat(pid: int) -> tuple[str, int, str] | None:
    """Return (state, pgid, starttime) from /proc/<pid>/stat, or None."""
    try:
        raw = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
    except OSError:
        return None
    rparen = raw.rfind(")")
    if rparen < 0:
        return None
    fields = raw[rparen + 2 :].split()
    if len(fields) <= 19:
        return None
    try:
        return fields[0], int(fields[2]), fields[19]
    except ValueError:
        return None


def _collect_descendants(root_pid: int, *, stop: bool = False) -> dict[int, tuple[str, int]]:
    """Collect {pid: (starttime, pgid)} for descendants in separate process groups."""
    own_pgid = os.getpgrp()
    found: dict[int, tuple[str, int]] = {}
    visited = {root_pid}
    stack = [root_pid]
    while stack:
        pid = stack.pop()
        task_dir = Path(f"/proc/{pid}/task")
        try:
            child_files = list(task_dir.glob("*/children"))
        except OSError:
            continue
        for child_file in child_files:
            try:
                text = child_file.read_text(encoding="utf-8")
            except OSError:
                continue
            for tok in text.split():
                if not tok.isdigit():
                    continue
                child = int(tok)
                if child in visited:
                    continue
                visited.add(child)
                stat = _proc_stat(child)
                if stat is None:
                    continue
                _state, pgid, starttime = stat
                if pgid != own_pgid and pgid != root_pid:
                    found[child] = (starttime, pgid)
                    if stop:
                        with suppress(OSError):
                            os.killpg(pgid, signal.SIGSTOP)
                stack.append(child)
    return found


def _kill_verified_descendants(recorded: dict[int, tuple[str, int]]) -> None:
    """SIGKILL recorded separate-session descendants only while (starttime, pgid) still match."""
    killed_pgids: set[int] = set()
    for pid, (starttime, pgid) in recorded.items():
        stat = _proc_stat(pid)
        if stat is None:
            continue
        _state, cur_pgid, cur_start = stat
        if cur_start != starttime or cur_pgid != pgid:
            continue
        if pgid in killed_pgids:
            continue
        try:
            os.killpg(pgid, signal.SIGKILL)
            killed_pgids.add(pgid)
        except ProcessLookupError:
            with suppress(OSError):
                os.kill(pid, signal.SIGKILL)
        except OSError:
            pass


def _leader_exited(proc: subprocess.Popen[object]) -> bool:
    if proc.returncode is not None:
        return True
    if not hasattr(os, "waitid"):
        return False
    try:
        return os.waitid(os.P_PID, proc.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is not None
    except ChildProcessError:
        return True


def _any_descendant_running(recorded: dict[int, tuple[str, int]]) -> bool:
    for pid, (starttime, pgid) in recorded.items():
        stat = _proc_stat(pid)
        if stat is None:
            continue
        state, cur_pgid, cur_start = stat
        if cur_start == starttime and cur_pgid == pgid and state not in ("Z", "X", "x"):
            return True
    return False


def _stop_process_trees(
    procs: list[subprocess.Popen[object]],
    error: BaseException,
    *,
    termination_grace: float = TERM_GRACE,
    reap: bool = False,
) -> None:
    """Stop each owned process group and any separate-session descendants (e.g. rustc).

    Acquires proc._waitpid_lock around ownership checks and signaling so cross-thread
    cancellation cannot race with reaping on the worker thread.
    """
    if not procs:
        return
    recorded: dict[int, tuple[str, int]] = {}
    signaled: list[subprocess.Popen[object]] = []
    for proc in procs:
        with suppress(OSError), proc._waitpid_lock:
            if _owns_group(proc, error):
                recorded.update(_collect_descendants(proc.pid))
                if termination_grace > 0:
                    with suppress(ProcessLookupError):
                        os.killpg(proc.pid, signal.SIGTERM)
                        signaled.append(proc)
    try:
        if signaled:
            deadline = time.monotonic() + termination_grace
            while time.monotonic() < deadline:
                if (
                    all(_leader_exited(p) for p in signaled)
                    and not _any_descendant_running(recorded)
                ):
                    break
                remaining = deadline - time.monotonic()
                if remaining > 0:
                    time.sleep(min(0.02, remaining))
    finally:
        to_kill: list[subprocess.Popen[object]] = []
        for proc in procs:
            with suppress(OSError), proc._waitpid_lock:
                if _owns_group(proc, error):
                    with suppress(ProcessLookupError):
                        os.killpg(proc.pid, signal.SIGSTOP)
                    recorded.update(_collect_descendants(proc.pid, stop=True))
                    to_kill.append(proc)
        _kill_verified_descendants(recorded)
        for proc in to_kill:
            with suppress(OSError), proc._waitpid_lock:
                if _owns_group(proc, error):
                    with suppress(ProcessLookupError):
                        os.killpg(proc.pid, signal.SIGKILL)
        if reap:
            for proc in procs:
                with suppress(OSError, subprocess.TimeoutExpired):
                    proc.wait(timeout=1)


class _CancelScope:
    """Track active worker subprocesses so main-thread cancellation stops them before executor shutdown."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._cancelled = False
        self._active: set[subprocess.Popen[object]] = set()

    def check_cancelled(self) -> None:
        with self._lock:
            if self._cancelled:
                raise SystemExit("worker run cancelled")

    def register(self, proc: subprocess.Popen[object]) -> bool:
        with self._lock:
            if self._cancelled:
                return False
            self._active.add(proc)
            return True

    def unregister(self, proc: subprocess.Popen[object]) -> None:
        with self._lock:
            self._active.discard(proc)

    def cancel_all(self, *, termination_grace: float = TERM_GRACE) -> None:
        with self._lock:
            self._cancelled = True
            procs = list(self._active)
        _stop_process_trees(procs, SystemExit("cancelled"), termination_grace=termination_grace, reap=False)


def _run_concurrent(
    fn: Callable[[_CancelScope], str], count: int, *, max_workers: int = 4
) -> list[str]:
    """Run `fn(scope)` concurrently and cancel active worker groups before executor shutdown."""
    scope = _CancelScope()
    with termination_as_exit():
        pool = concurrent.futures.ThreadPoolExecutor(max_workers=max_workers)
        try:
            futures = [pool.submit(fn, scope) for _ in range(count)]
            results = [future.result() for future in futures]
        except BaseException:
            scope.cancel_all()
            pool.shutdown(wait=True, cancel_futures=True)
            raise
        pool.shutdown(wait=True)
        return results


def _run(
    cmd: list[str],
    *,
    timeout: float = SUBPROCESS_TIMEOUT,
    check: bool = False,
    capture_output: bool = False,
    input: str | bytes | None = None,
    termination_grace: float = TERM_GRACE,
    cancel_scope: _CancelScope | None = None,
    **kwargs: object,
) -> subprocess.CompletedProcess[str]:
    if signal.getsignal(signal.SIGCHLD) != signal.SIG_DFL:
        raise RuntimeError("_run requires the default SIGCHLD disposition")
    if input is not None:
        if kwargs.get("stdin") is not None:
            raise ValueError("stdin and input arguments may not both be used.")
        kwargs["stdin"] = subprocess.PIPE
    if capture_output:
        if kwargs.get("stdout") is not None or kwargs.get("stderr") is not None:
            raise ValueError("stdout and stderr cannot be passed with capture_output")
        kwargs.update(stdout=subprocess.PIPE, stderr=subprocess.PIPE)

    with termination_as_exit():
        if cancel_scope is not None:
            cancel_scope.check_cancelled()
        proc = subprocess.Popen(cmd, start_new_session=True, **kwargs)
        registered = False
        try:
            if cancel_scope is not None:
                if not cancel_scope.register(proc):
                    raise SystemExit("worker run cancelled")
                registered = True
            stdout, stderr = _communicate(proc, input, timeout)
        except BaseException as error:
            _stop_process_trees(
                [proc], error, termination_grace=termination_grace, reap=True
            )
            raise
        finally:
            if registered and cancel_scope is not None:
                cancel_scope.unregister(proc)
            for stream in (proc.stdin, proc.stdout, proc.stderr):
                if stream is not None:
                    with suppress(OSError):
                        stream.close()

    result = subprocess.CompletedProcess(cmd, proc.returncode, stdout, stderr)
    if check:
        result.check_returncode()
    return result


SPEC = importlib.util.spec_from_file_location(
    "ensure_host_rlibs", ROOT / "tools/ensure_host_rlibs.py"
)
if SPEC is None or SPEC.loader is None:
    raise RuntimeError("cannot load tools/ensure_host_rlibs.py")
mod = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(mod)


class EnsureHostRlibsTests(unittest.TestCase):
    def test_rustc_sigterm_cancels_the_compiler(self):
        child = (
            "import os, signal, time; "
            "signal.signal(signal.SIGTERM, signal.SIG_IGN); "
            "os.kill(os.getppid(), signal.SIGTERM); "
            "time.sleep(5)"
        )
        wrapper = (
            "import sys, ensure_host_rlibs as builder; "
            "builder._run_rustc([sys.executable, '-c', sys.argv[1]], cwd='.')"
        )
        result = _run(
            [sys.executable, "-c", wrapper, child], cwd=ROOT / "tools",
            capture_output=True, text=True, timeout=3,
        )
        self.assertEqual(result.returncode, 128 + signal.SIGTERM, result.stderr)

    def test_rustc_cleanup_preserves_timeout_and_interrupt(self):
        cmd = ["rustc"]
        for error in (subprocess.TimeoutExpired(cmd, 1), KeyboardInterrupt()):
            with self.subTest(error=type(error)):
                proc = mock.Mock(pid=1234, returncode=None, stdin=None, stdout=None, stderr=None)
                proc.communicate.side_effect = error
                proc.wait.side_effect = [error, None]
                with (
                    mock.patch.object(subprocess, "Popen", return_value=proc),
                    mock.patch.object(os, "waitid", create=True),
                    mock.patch.object(os, "killpg") as kill,
                    self.assertRaises(type(error)) as raised,
                ):
                    mod._run_rustc(cmd, cwd=ROOT, timeout=1)
                self.assertIs(raised.exception, error)
                kill.assert_called_once_with(1234, signal.SIGKILL)
                proc.wait.assert_called_once_with(timeout=1)
    @staticmethod
    def _copy_builder(root: Path) -> Path:
        script = root / "tools/ensure_host_rlibs.py"
        script.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(ROOT / "tools/ensure_host_rlibs.py", script)
        helper = Path("tests/offline/_process_group.py")
        (root / helper).parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(ROOT / helper, root / helper)
        toolchain_file = ROOT / "rust-toolchain.toml"
        if toolchain_file.is_file():
            shutil.copyfile(toolchain_file, root / "rust-toolchain.toml")
        return script

    def test_common_flags_preserve_debug_assertions_and_overflow_checks(self) -> None:
        flags = list(mod.COMMON_FLAGS)
        self.assertIn("debug-assertions=yes", flags)
        self.assertIn("overflow-checks=yes", flags)

    def test_parse_dep_info_handles_escapes_env_deps_colons_and_dollars(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            dep = Path(td) / "sample.d"
            dep.write_text(
                "# unrelated comment: ignored\n"
                "# env-dep:NV_FOO=bar=baz\n"
                "# env-dep:NV_UNSET\n"
                "/tmp/job:1/out/lib.rlib: src/a.rs \\\n"
                "  src/dir\\ with\\ space/b$$1.rs src/hash\\#file.rs src/trail\\ \n"
                "src/a.rs:\n",
                encoding="utf-8",
            )
            deps, env_deps = mod.parse_dep_info(dep)
            self.assertEqual(
                deps,
                {
                    ROOT / "src/a.rs",
                    ROOT / "src/dir with space/b$$1.rs",
                    ROOT / "src/hash\\#file.rs",
                    ROOT / "src/trail ",
                },
            )
            self.assertEqual(env_deps, {"NV_FOO": "bar=baz", "NV_UNSET": None})

    def test_parse_dep_info_keeps_escaped_space_before_continuation(self) -> None:
        for newline in (b"\n", b"\r\n"):
            with self.subTest(newline=newline), tempfile.TemporaryDirectory() as td:
                dep = Path(td) / "sample.d"
                dep.write_bytes(newline.join((
                    b"out/lib\\ with\\ space.rlib: src/trail\\ \\",
                    b"src/dir\\ with\\ space/input.rs \\",
                    b"src/last.rs",
                    b"# env-dep:NV_UNSET",
                    b"",
                )))
                deps, env_deps = mod.parse_dep_info(dep)
                self.assertEqual(deps, {
                    ROOT / "src/trail ",
                    ROOT / "src/dir with space/input.rs",
                    ROOT / "src/last.rs",
                })
                self.assertEqual(env_deps, {"NV_UNSET": None})

    def test_parse_dep_info_matches_real_rustc_producer(self) -> None:
        rustc = mod.resolve_rustc(None)
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            for dirname in ("dir$$name", r"dir\#hash", "dir with spaces", "dir:colon"):
                with self.subTest(dirname=dirname):
                    d = base / dirname
                    d.mkdir()
                    src = d / "lib.rs"
                    src.write_text("pub fn probe() -> u32 { 1 }\n", encoding="utf-8")
                    out = d / "libprobe.rlib"
                    dep = d / "libprobe.d"
                    _run(
                        [
                            str(rustc),
                            "--edition=2024",
                            "--crate-name",
                            "probe",
                            "--crate-type=rlib",
                            f"--emit=dep-info={dep},link",
                            str(src),
                            "-o",
                            str(out),
                        ],
                        cwd=mod.ROOT,
                        check=True,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        text=True,
                    )
                    deps, _ = mod.parse_dep_info(dep)
                    self.assertIn(src, deps)

    def test_receipt_invalidation_on_content_tampered_output_env_and_flags(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            abi = root / mod.ABI_SRC
            core = root / mod.CORE_SRC
            blob = root / "src/nvidia/src/blob.bin"
            abi.parent.mkdir(parents=True)
            core.parent.mkdir(parents=True)
            abi.write_text("pub const X: u32 = 1;\n", encoding="utf-8")
            core.write_text("pub const Y: u32 = 2;\n", encoding="utf-8")
            blob.write_bytes(b"BLOB0001")
            out_dir = root / f"v{mod.RECEIPT_VERSION}-deadbeef"
            out_dir.mkdir()
            for name in mod.OUTPUT_NAMES:
                (out_dir / name).write_bytes(b"rlib-ok!")

            rs_hashes = {
                mod.ABI_SRC.as_posix(): mod.sha256_file(abi),
                mod.CORE_SRC.as_posix(): mod.sha256_file(core),
            }
            input_hashes = {
                **rs_hashes,
                "src/nvidia/src/blob.bin": mod.sha256_file(blob),
            }
            receipt = {
                "version": mod.RECEIPT_VERSION,
                "rustc_version": "rustc 1.100.0",
                "flags": list(mod.COMMON_FLAGS),
                "env_deps": {"NV_RS_TEST_ENV_DEP": None},
                "outputs": {
                    name: mod.output_info(out_dir / name) for name in mod.OUTPUT_NAMES
                },
                "inputs": input_hashes,
                "rs_manifest": rs_hashes,
            }
            (out_dir / "receipt.json").write_text(
                json.dumps(receipt), encoding="utf-8"
            )

            orig_root = mod.ROOT
            orig_env = os.environ.pop("NV_RS_TEST_ENV_DEP", None)
            mod.ROOT = root
            try:
                self.assertTrue(
                    mod.verify_receipt_dir(
                        out_dir, "rustc 1.100.0", list(mod.COMMON_FLAGS)
                    )
                )
                # Wrong rustc version or flags invalidates cache.
                self.assertFalse(
                    mod.verify_receipt_dir(
                        out_dir, "rustc 1.101.0", list(mod.COMMON_FLAGS)
                    )
                )
                self.assertFalse(
                    mod.verify_receipt_dir(
                        out_dir, "rustc 1.100.0", ["--edition=2024"]
                    )
                )
                # Env-dep change invalidates cache.
                os.environ["NV_RS_TEST_ENV_DEP"] = "1"
                self.assertFalse(
                    mod.verify_receipt_dir(
                        out_dir, "rustc 1.100.0", list(mod.COMMON_FLAGS)
                    )
                )
                os.environ.pop("NV_RS_TEST_ENV_DEP", None)

                # Same-size, same-mtime .rs change invalidates via rs_manifest sha256.
                st = core.stat()
                core.write_text("pub const Y: u32 = 3;\n", encoding="utf-8")
                os.utime(core, ns=(st.st_atime_ns, st.st_mtime_ns))
                self.assertFalse(
                    mod.verify_receipt_dir(
                        out_dir, "rustc 1.100.0", list(mod.COMMON_FLAGS)
                    )
                )
                core.write_text("pub const Y: u32 = 2;\n", encoding="utf-8")
                self.assertTrue(
                    mod.verify_receipt_dir(
                        out_dir, "rustc 1.100.0", list(mod.COMMON_FLAGS)
                    )
                )

                # Same-size, same-mtime non-.rs input change invalidates via inputs sha256.
                bst = blob.stat()
                blob.write_bytes(b"BLOB0002")
                os.utime(blob, ns=(bst.st_atime_ns, bst.st_mtime_ns))
                self.assertFalse(
                    mod.verify_receipt_dir(
                        out_dir, "rustc 1.100.0", list(mod.COMMON_FLAGS)
                    )
                )
                blob.write_bytes(b"BLOB0001")
                self.assertTrue(
                    mod.verify_receipt_dir(
                        out_dir, "rustc 1.100.0", list(mod.COMMON_FLAGS)
                    )
                )

                # Legacy v2 receipt (without rs_manifest) and malformed rs_manifest are rejected.
                for bad_receipt in (
                    {k: v for k, v in receipt.items() if k != "rs_manifest"} | {"version": 2},
                    receipt | {"rs_manifest": ["not-a-dict"]},
                ):
                    (out_dir / "receipt.json").write_text(
                        json.dumps(bad_receipt), encoding="utf-8"
                    )
                    self.assertFalse(
                        mod.verify_receipt_dir(
                            out_dir, "rustc 1.100.0", list(mod.COMMON_FLAGS)
                        )
                    )
                (out_dir / "receipt.json").write_text(
                    json.dumps(receipt), encoding="utf-8"
                )

                # Invalid UTF-8 in receipt.json or latest.json invalidates metadata
                # without aborting verification or skipping later valid candidates.
                (out_dir / "receipt.json").write_bytes(b"\xff\xfe\x00")
                self.assertFalse(
                    mod.verify_receipt_dir(
                        out_dir, "rustc 1.100.0", list(mod.COMMON_FLAGS)
                    )
                )
                (out_dir / "receipt.json").write_text(
                    json.dumps(receipt), encoding="utf-8"
                )
                (root / "latest.json").write_bytes(b"\xff\xfe\x00")
                damaged_dir = root / f"v{mod.RECEIPT_VERSION}-ffffffff"
                damaged_dir.mkdir()
                (damaged_dir / "receipt.json").write_bytes(b"\xff\xfe\x00")
                self.assertEqual(
                    mod.find_fresh_artifact_dir(
                        root, "rustc 1.100.0", list(mod.COMMON_FLAGS)
                    ),
                    out_dir,
                )

                # Same-size, same-mtime output tampering invalidates via output sha256.
                out_core = out_dir / "libnv_rs_core.rlib"
                ost = out_core.stat()
                out_core.write_bytes(b"TAMPERED")
                os.utime(out_core, ns=(ost.st_atime_ns, ost.st_mtime_ns))
                self.assertFalse(
                    mod.verify_receipt_dir(
                        out_dir, "rustc 1.100.0", list(mod.COMMON_FLAGS)
                    )
                )
            finally:
                mod.ROOT = orig_root
                if orig_env is not None:
                    os.environ["NV_RS_TEST_ENV_DEP"] = orig_env
                else:
                    os.environ.pop("NV_RS_TEST_ENV_DEP", None)

    def test_module_shadowing_invalidates_cache_and_fails_real_rustc(self) -> None:
        rustc = mod.resolve_rustc(None)
        with tempfile.TemporaryDirectory() as td:
            root = Path(td) / "repo"
            script = self._copy_builder(root)
            abi = root / mod.ABI_SRC
            core = root / mod.CORE_SRC
            compute = root / "src/nvidia/src/compute.rs"
            abi.parent.mkdir(parents=True)
            core.parent.mkdir(parents=True)
            abi.write_text("pub const ABI_VAL: u32 = 1;\n", encoding="utf-8")
            core.write_text("pub mod compute;\n", encoding="utf-8")
            compute.write_text("pub const COMPUTE_VAL: u32 = 2;\n", encoding="utf-8")

            cache_root = root / "target/host-rlib"
            cmd = [
                sys.executable,
                str(script),
                "--out-dir",
                str(cache_root),
                "--rustc",
                str(rustc),
            ]
            first = _run(cmd, cwd=root, capture_output=True, text=True, check=True)
            artifact_dir = Path(first.stdout.strip())
            self.assertTrue(artifact_dir.is_dir())

            verify_cmd = [
                sys.executable,
                str(script),
                "--verify-only",
                "--out-dir",
                str(artifact_dir),
                "--rustc",
                str(rustc),
            ]
            self.assertEqual(
                _run(verify_cmd, cwd=root, capture_output=True, text=True).returncode,
                0,
            )

            # Adding compute/mod.rs without touching lib.rs or compute.rs must
            # invalidate the cached receipt and trigger rustc's E0761 error.
            shadow = root / "src/nvidia/src/compute/mod.rs"
            shadow.parent.mkdir()
            shadow.write_text("pub const COMPUTE_VAL: u32 = 3;\n", encoding="utf-8")
            self.assertNotEqual(
                _run(verify_cmd, cwd=root, capture_output=True, text=True).returncode,
                0,
            )
            failed = _run(cmd, cwd=root, capture_output=True, text=True)
            self.assertNotEqual(failed.returncode, 0)
            self.assertIn("E0761", failed.stderr)

            # A directory literally named compute/mod.rs also breaks rustc and must invalidate.
            shadow.unlink()
            shadow.mkdir()
            self.assertNotEqual(
                _run(verify_cmd, cwd=root, capture_output=True, text=True).returncode,
                0,
            )
            failed_dir = _run(cmd, cwd=root, capture_output=True, text=True)
            self.assertNotEqual(failed_dir.returncode, 0)
            self.assertIn("E0761", failed_dir.stderr)
            shadow.rmdir()
            shadow.parent.rmdir()

            # A symlinked directory exposing compute/mod.rs must also invalidate and trigger E0761.
            ext_dir = Path(td) / "external_compute"
            ext_dir.mkdir()
            (ext_dir / "mod.rs").write_text("pub const COMPUTE_VAL: u32 = 4;\n", encoding="utf-8")
            shadow.parent.symlink_to(ext_dir)
            self.assertNotEqual(
                _run(verify_cmd, cwd=root, capture_output=True, text=True).returncode,
                0,
            )
            failed_sym = _run(cmd, cwd=root, capture_output=True, text=True)
            self.assertNotEqual(failed_sym.returncode, 0)
            self.assertIn("E0761", failed_sym.stderr)

            # A valid symlinked module directory (without compute.rs) builds and caches cleanly.
            saved_compute = compute.read_text(encoding="utf-8")
            compute.unlink()
            sym_ok = _run(cmd, cwd=root, capture_output=True, text=True, check=True)
            sym_artifact = Path(sym_ok.stdout.strip())
            self.assertNotEqual(sym_artifact, artifact_dir)
            self.assertEqual(
                _run(cmd, cwd=root, capture_output=True, text=True, check=True).stdout.strip(),
                str(sym_artifact),
            )
            shadow.parent.unlink()
            compute.write_text(saved_compute, encoding="utf-8")

            # Removing the shadowing entry restores cache hit on the original artifact dir.
            reused = _run(cmd, cwd=root, capture_output=True, text=True, check=True)
            self.assertEqual(Path(reused.stdout.strip()), artifact_dir)

            # A broken .rs symlink fails closed even when rustc itself ignores it.
            broken = root / "src/nvidia/src/unused_broken.rs"
            broken.symlink_to(Path(td) / "does_not_exist.rs")
            self.assertNotEqual(
                _run(verify_cmd, cwd=root, capture_output=True, text=True).returncode,
                0,
            )
            broken_build = _run(cmd, cwd=root, capture_output=True, text=True)
            self.assertNotEqual(broken_build.returncode, 0)
            self.assertIn("cannot snapshot source manifest", broken_build.stderr)
            broken.unlink()

            # An ancestor symlink cycle (-> ROOT) fails closed immediately without escaping SOURCE_TREES.
            up_cycle = root / "src/nvidia/src/up_cycle"
            up_cycle.symlink_to(root)
            self.assertNotEqual(
                _run(verify_cmd, cwd=root, capture_output=True, text=True).returncode,
                0,
            )
            cycle_build = _run(cmd, cwd=root, capture_output=True, text=True)
            self.assertNotEqual(cycle_build.returncode, 0)
            self.assertIn("symlink cycle", cycle_build.stderr)
            up_cycle.unlink()

    def test_symlink_retarget_invalidates_non_rs_include_cache(self) -> None:
        rustc = mod.resolve_rustc(None)
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            root = base / "repo"
            script = self._copy_builder(root)
            abi = root / mod.ABI_SRC
            core = root / mod.CORE_SRC
            abi.parent.mkdir(parents=True)
            core.parent.mkdir(parents=True)
            abi.write_text("pub const ABI_VAL: u32 = 1;\n", encoding="utf-8")
            core.write_text(
                "pub mod symdir;\n"
                'pub const BLOB: &[u8] = include_bytes!("blob.bin");\n',
                encoding="utf-8",
            )

            blob_a = base / "blob_a.bin"
            blob_b = base / "blob_b.bin"
            blob_a.write_bytes(b"BLOB_A")
            blob_b.write_bytes(b"BLOB_B")

            ext_a = base / "ext_a"
            ext_b = base / "ext_b"
            ext_a.mkdir()
            ext_b.mkdir()
            mod_src = 'pub const DATA: &[u8] = include_bytes!("data.bin");\n'
            (ext_a / "mod.rs").write_text(mod_src, encoding="utf-8")
            (ext_b / "mod.rs").write_text(mod_src, encoding="utf-8")
            (ext_a / "data.bin").write_bytes(b"DATA_A")
            (ext_b / "data.bin").write_bytes(b"DATA_B")

            blob_link = root / "src/nvidia/src/blob.bin"
            dir_link = root / "src/nvidia/src/symdir"
            blob_link.symlink_to(blob_a)
            dir_link.symlink_to(ext_a)

            cache_root = root / "target/host-rlib"
            cmd = [
                sys.executable,
                str(script),
                "--out-dir",
                str(cache_root),
                "--rustc",
                str(rustc),
            ]
            first = _run(cmd, cwd=root, capture_output=True, text=True, check=True)
            artifact_a = Path(first.stdout.strip())
            receipt_a = json.loads((artifact_a / "receipt.json").read_text(encoding="utf-8"))
            self.assertIn("src/nvidia/src/blob.bin", receipt_a["inputs"])
            self.assertIn("src/nvidia/src/symdir/data.bin", receipt_a["inputs"])
            self.assertNotIn(str(blob_a.resolve()), receipt_a["inputs"])
            self.assertNotIn(str((ext_a / "data.bin").resolve()), receipt_a["inputs"])

            verify_cmd = [
                sys.executable,
                str(script),
                "--verify-only",
                "--out-dir",
                str(artifact_a),
                "--rustc",
                str(rustc),
            ]
            # Unchanged symlink targets with unchanged content keep the cache hit.
            self.assertEqual(
                _run(verify_cmd, cwd=root, capture_output=True, text=True).returncode,
                0,
            )
            self.assertEqual(
                Path(
                    _run(cmd, cwd=root, capture_output=True, text=True, check=True).stdout.strip()
                ),
                artifact_a,
            )

            # Retargeting the symlinked include file while target A remains unchanged invalidates.
            blob_link.unlink()
            blob_link.symlink_to(blob_b)
            self.assertNotEqual(
                _run(verify_cmd, cwd=root, capture_output=True, text=True).returncode,
                0,
            )
            artifact_b = Path(
                _run(cmd, cwd=root, capture_output=True, text=True, check=True).stdout.strip()
            )
            self.assertNotEqual(artifact_b, artifact_a)

            # Restoring blob_link hits artifact_a again.
            blob_link.unlink()
            blob_link.symlink_to(blob_a)
            self.assertEqual(
                Path(
                    _run(cmd, cwd=root, capture_output=True, text=True, check=True).stdout.strip()
                ),
                artifact_a,
            )

            # Retargeting the symlinked directory with matching .rs but different include_bytes!
            # invalidates even though ext_a remains unchanged on disk.
            dir_link.unlink()
            dir_link.symlink_to(ext_b)
            self.assertNotEqual(
                _run(verify_cmd, cwd=root, capture_output=True, text=True).returncode,
                0,
            )
            artifact_c = Path(
                _run(cmd, cwd=root, capture_output=True, text=True, check=True).stdout.strip()
            )
            self.assertNotEqual(artifact_c, artifact_a)

            # Upgrade case: a legacy v3 receipt that recorded resolved symlink
            # targets must be rejected even while the original targets remain
            # intact on disk and rs_manifest still matches.
            dir_link.unlink()
            dir_link.symlink_to(ext_a)
            blob_link.unlink()
            blob_link.symlink_to(blob_b)
            upgrade_cache = root / "target/host-rlib-upgrade"
            v3_dir = upgrade_cache / "v3-legacy"
            shutil.copytree(artifact_a, v3_dir)
            v3_inputs = dict(receipt_a["inputs"])
            v3_inputs[str(blob_a.resolve())] = v3_inputs.pop("src/nvidia/src/blob.bin")
            v3_inputs[str((ext_a / "data.bin").resolve())] = v3_inputs.pop(
                "src/nvidia/src/symdir/data.bin"
            )
            v3_receipt = receipt_a | {"version": 3, "inputs": v3_inputs}
            (v3_dir / "receipt.json").write_text(
                json.dumps(v3_receipt), encoding="utf-8"
            )
            (upgrade_cache / "latest.json").write_text(
                json.dumps({"dir": v3_dir.name}), encoding="utf-8"
            )
            self.assertNotEqual(
                _run(
                    [
                        sys.executable,
                        str(script),
                        "--verify-only",
                        "--out-dir",
                        str(v3_dir),
                        "--rustc",
                        str(rustc),
                    ],
                    cwd=root,
                    capture_output=True,
                    text=True,
                ).returncode,
                0,
            )
            upgraded = Path(
                _run(
                    [
                        sys.executable,
                        str(script),
                        "--out-dir",
                        str(upgrade_cache),
                        "--rustc",
                        str(rustc),
                    ],
                    cwd=root,
                    capture_output=True,
                    text=True,
                    check=True,
                ).stdout.strip()
            )
            self.assertNotEqual(upgraded, v3_dir)
            self.assertTrue(upgraded.name.startswith(f"v{mod.RECEIPT_VERSION}-"))
            upgraded_receipt = json.loads(
                (upgraded / "receipt.json").read_text(encoding="utf-8")
            )
            self.assertEqual(upgraded_receipt["version"], mod.RECEIPT_VERSION)
            self.assertEqual(
                upgraded_receipt["inputs"]["src/nvidia/src/blob.bin"],
                mod.sha256_file(blob_b),
            )

    def test_mid_build_added_rs_file_refuses_stale_cache(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td) / "repo"
            script = self._copy_builder(root)
            abi = root / mod.ABI_SRC
            core = root / mod.CORE_SRC
            abi.parent.mkdir(parents=True)
            core.parent.mkdir(parents=True)
            abi.write_text("pub const X: u32 = 1;\n", encoding="utf-8")
            core.write_text("pub const Y: u32 = 2;\n", encoding="utf-8")

            shadow_dir = root / "src/nvidia/src/extra"
            fake_rustc = Path(td) / "fake_rustc"
            fake_rustc.write_text(
                "#!/usr/bin/env python3\n"
                "import pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "if '-vV' in args:\n"
                "    print('rustc fake 1.100.0')\n"
                "    raise SystemExit(0)\n"
                "out = pathlib.Path(args[args.index('-o') + 1])\n"
                "dep = pathlib.Path([a for a in args if a.startswith('--emit=dep-info=')][0].split('=', 2)[2].split(',')[0])\n"
                "src = [a for a in args if a.endswith('.rs')][0]\n"
                f"sdir = pathlib.Path({str(shadow_dir)!r})\n"
                "sdir.mkdir(exist_ok=True)\n"
                "# Mutate an added *.rs file on every compile attempt to force refusal.\n"
                "counter = len(list(sdir.glob('added_*.rs')))\n"
                "(sdir / f'added_{counter}.rs').write_text(f'pub const N: u32 = {counter};\\n', encoding='utf-8')\n"
                "out.write_bytes(b'fake-rlib')\n"
                "escaped_src = src.replace(' ', '\\\\ ')\n"
                "dep.write_text(f'{out}: {escaped_src}\\n', encoding='utf-8')\n",
                encoding="utf-8",
            )
            fake_rustc.chmod(0o755)

            cache_root = root / "target/host-rlib"
            proc = _run(
                [
                    sys.executable,
                    str(script),
                    "--out-dir",
                    str(cache_root),
                    "--rustc",
                    str(fake_rustc),
                ],
                cwd=root,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("source inputs changed during host rlib build", proc.stderr)
            self.assertFalse((cache_root / "latest.json").exists())
            self.assertEqual(list(cache_root.glob("v*-*")), [])
            self.assertEqual(
                [p for p in cache_root.glob(".build.*") if p.name != ".build.lock"], []
            )

    def test_concurrent_builds_and_verify_only_with_fake_rustc(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            scratch = Path(td)
            cache = scratch / "job:1" / "rlibs"
            fake_rustc = scratch / "fake_rustc"
            fake_rustc.write_text(
                "#!/usr/bin/env python3\n"
                "import pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "if '-vV' in args:\n"
                "    print('rustc fake 1.100.0')\n"
                "    raise SystemExit(0)\n"
                "print('noisy stdout that must not leak to HOST_RLIB_DIR')\n"
                "out = pathlib.Path(args[args.index('-o') + 1])\n"
                "dep = pathlib.Path([a for a in args if a.startswith('--emit=dep-info=')][0].split('=', 2)[2].split(',')[0])\n"
                "src = [a for a in args if a.endswith('.rs')][0]\n"
                "out.write_bytes(b'fake-rlib:' + src.encode())\n"
                "escaped_src = src.replace(' ', '\\\\ ')\n"
                "dep.write_text(f'{out}: {escaped_src}\\n', encoding='utf-8')\n",
                encoding="utf-8",
            )
            fake_rustc.chmod(0o755)

            def run_once(scope: _CancelScope) -> str:
                proc = _run(
                    [
                        sys.executable,
                        str(ROOT / "tools/ensure_host_rlibs.py"),
                        "--out-dir",
                        str(cache),
                        "--rustc",
                        str(fake_rustc),
                    ],
                    cwd=ROOT,
                    capture_output=True,
                    text=True,
                    check=True,
                    cancel_scope=scope,
                )
                return proc.stdout.strip()

            results = _run_concurrent(run_once, 4, max_workers=4)

            self.assertEqual(len(set(results)), 1)
            artifact_dir = Path(results[0])
            self.assertTrue(artifact_dir.is_dir())
            self.assertEqual(artifact_dir.parent, cache.resolve())
            self.assertTrue((artifact_dir / "libnv_rs_abi.rlib").is_file())
            self.assertTrue((artifact_dir / "libnv_rs_core.rlib").is_file())

            # --verify-only accepts the immutable artifact dir and rejects cache root.
            ok = _run(
                [
                    sys.executable,
                    str(ROOT / "tools/ensure_host_rlibs.py"),
                    "--verify-only",
                    "--out-dir",
                    str(artifact_dir),
                    "--rustc",
                    str(fake_rustc),
                ],
                cwd=ROOT,
                capture_output=True,
                text=True,
            )
            self.assertEqual(ok.returncode, 0, ok.stderr)
            self.assertEqual(ok.stdout.strip(), str(artifact_dir))

            bad = _run(
                [
                    sys.executable,
                    str(ROOT / "tools/ensure_host_rlibs.py"),
                    "--verify-only",
                    "--out-dir",
                    str(cache),
                    "--rustc",
                    str(fake_rustc),
                ],
                cwd=ROOT,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(bad.returncode, 0)

    def test_host_rlib_env_unset_home_and_fail_closed_override(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            bin_dir = Path(td) / "bin"
            bin_dir.mkdir()
            for tool in ("sh", "dirname", "python3"):
                resolved = shutil.which(tool)
                if resolved:
                    os.symlink(resolved, bin_dir / tool)
            # Unset HOME under set -eu reports missing rustc instead of unbound HOME.
            proc = _run(
                ["sh", "-eu", "-c", ". ./tools/host_rlib_env.sh"],
                cwd=ROOT,
                env={"PATH": str(bin_dir)},
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("rustc not found", proc.stderr)
            self.assertNotIn("unbound", proc.stderr)
            self.assertNotIn("not set", proc.stderr)

            # Stale/empty NV_RS_HOST_RLIB_DIR fails closed via --verify-only.
            fake_rustc = Path(td) / "rustc"
            fake_rustc.write_text("#!/bin/sh\necho 'rustc fake'\n", encoding="utf-8")
            fake_rustc.chmod(0o755)
            proc = _run(
                ["sh", "-eu", "-c", ". ./tools/host_rlib_env.sh"],
                cwd=ROOT,
                env={
                    "PATH": str(bin_dir),
                    "RUSTC": str(fake_rustc),
                    "NV_RS_HOST_RLIB_DIR": td,
                },
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("missing, stale, or mismatched", proc.stderr)

    def test_clippy_driver_rejects_mismatched_version(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            scratch = Path(td)
            fake_rustc = scratch / "rustc"
            fake_rustc.write_text(
                "#!/bin/sh\n"
                'if [ "$1" = "--print" ]; then echo /fake/sysroot; exit 0; fi\n'
                'echo "rustc 1.100.0"\n',
                encoding="utf-8",
            )
            fake_rustc.chmod(0o755)
            bad_clippy = scratch / "clippy-driver"
            bad_clippy.write_text(
                '#!/bin/sh\necho "rustc 1.99.0"\n', encoding="utf-8"
            )
            bad_clippy.chmod(0o755)

            # Pre-seed valid artifact dir matching fake_rustc? We only need the function.
            helper_body = (ROOT / "tools/host_rlib_env.sh").read_text(encoding="utf-8")
            fn_start = helper_body.index("nv_rs_resolve_clippy_driver()")
            script = scratch / "check_clippy.sh"
            script.write_text(
                "set -eu\n"
                + helper_body[fn_start:]
                + "\nnv_rs_resolve_clippy_driver\n",
                encoding="utf-8",
            )
            proc = _run(
                ["sh", str(script)],
                env={
                    "PATH": "/usr/bin:/bin",
                    "RUSTC": str(fake_rustc),
                    "CLIPPY_DRIVER": str(bad_clippy),
                },
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("does not match", proc.stderr)

    def test_acquire_lock_recovers_after_concurrent_dir_removal(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            cache_dir = Path(td) / "cache"
            lock_path = cache_dir / ".build.lock"
            first_fd = mod.acquire_lock(lock_path)
            acquired = threading.Event()
            holder: list[int] = []
            errors: list[BaseException] = []

            def waiter() -> None:
                try:
                    fd = mod.acquire_lock(lock_path)
                    holder.append(fd)
                    acquired.set()
                except BaseException as exc:  # pragma: no cover
                    errors.append(exc)

            thread = threading.Thread(target=waiter)
            thread.start()
            # Give the waiter time to block on flock, then remove the directory
            # before releasing first_fd.
            acquired.wait(0.05)
            shutil.rmtree(cache_dir)
            os.close(first_fd)
            thread.join(timeout=5)
            self.assertFalse(thread.is_alive())
            self.assertEqual(errors, [])
            self.assertEqual(len(holder), 1)
            try:
                self.assertEqual(
                    os.fstat(holder[0]).st_ino, os.stat(lock_path).st_ino
                )
            finally:
                os.close(holder[0])

    def test_shell_syntax_of_updated_scripts(self) -> None:
        posix_scripts = [
            "tools/host_rlib_env.sh",
            "tools/test_clock_store.sh",
            "tools/test_device_software.sh",
            "tools/test_dma_bridge.sh",
            "tools/test_gpu_registry.sh",
            "tools/test_native_compute.sh",
            "tools/test_pci_bridge.sh",
            "tools/test_pf_software.sh",
            "tools/test_registry_bridge.sh",
            "tools/test_rom_capture_bridge.sh",
            "tools/test_rom_fw_bridge.sh",
            "tools/test_software_manager.sh",
            "tools/test_system_memory_bridge.sh",
            "tools/test_thread_state_bridge.sh",
            "tools/test_timeout_runtime.sh",
            "tools/test_timer_init_bridge.sh",
            "tools/test_wpr_shadow_owner.sh",
        ]
        for rel in posix_scripts:
            proc = _run(
                ["sh", "-n", str(ROOT / rel)], capture_output=True, text=True
            )
            self.assertEqual(proc.returncode, 0, f"{rel}: {proc.stderr}")
        for rel in (
            "tools/test_gpu_firmware_owner.sh",
            "tools/test_lsf_image_owner.sh",
        ):
            proc = _run(
                ["bash", "-n", str(ROOT / rel)], capture_output=True, text=True
            )
            self.assertEqual(proc.returncode, 0, f"{rel}: {proc.stderr}")

    _TERM_IGNORING_PID_SCRIPT = (
        "import os, pathlib, signal, sys, time; "
        "signal.signal(signal.SIGTERM, signal.SIG_IGN); "
        "p = pathlib.Path(sys.argv[1]); "
        "tmp = p.with_suffix('.tmp'); tmp.write_text(str(os.getpid())); tmp.replace(p); "
        "time.sleep(60)"
    )

    def _assert_pid_stopped(self, pid: int, starttime: str | None = None) -> None:
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline:
            stat = _proc_stat(pid)
            if stat is None:
                return
            state, _pgid, cur_start = stat
            if (starttime is not None and cur_start != starttime) or state in ("Z", "X", "x"):
                return
            time.sleep(0.02)
        self.fail(f"process {pid} is still running")

    def _wait_pid_file(
        self,
        path: Path,
        timeout: float = 5.0,
        proc: subprocess.Popen[object] | None = None,
    ) -> tuple[int, str]:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if path.is_file():
                text = path.read_text(encoding="utf-8").strip()
                if text.isdigit():
                    pid = int(text)
                    stat = _proc_stat(pid)
                    if stat is not None:
                        return pid, stat[2]
            if proc is not None and _leader_exited(proc):
                self.fail(f"builder exited before writing PID file {path}")
            time.sleep(0.02)
        self.fail(f"child did not write PID file {path} within {timeout}s")

    @staticmethod
    def _cleanup_straggler(pid: int | None, starttime: str | None) -> None:
        if pid is None or starttime is None:
            return
        stat = _proc_stat(pid)
        if stat is not None and stat[2] == starttime:
            with suppress(OSError):
                os.killpg(stat[1], signal.SIGKILL)

    @unittest.skipUnless(os.path.isdir("/proc"), "reads /proc")
    def test_run_sigterm_stops_direct_child_group(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            pid_file = Path(td) / "child.pid"
            runner_code = (
                "import sys; "
                "sys.path.insert(0, sys.argv[1]); "
                "import test_ensure_host_rlibs as t; "
                "t._run([sys.executable, '-c', sys.argv[2], sys.argv[3]], "
                "timeout=30, termination_grace=0.2)"
            )
            child_pid: int | None = None
            child_start: str | None = None
            with subprocess.Popen(
                [
                    sys.executable,
                    "-c",
                    runner_code,
                    str(Path(__file__).resolve().parent),
                    self._TERM_IGNORING_PID_SCRIPT,
                    str(pid_file),
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            ) as runner:
                try:
                    child_pid, child_start = self._wait_pid_file(pid_file)
                    runner.send_signal(signal.SIGTERM)
                    _out, err = runner.communicate(timeout=5)
                    self.assertEqual(runner.returncode, 128 + signal.SIGTERM, err)
                    self._assert_pid_stopped(child_pid, child_start)
                finally:
                    if runner.poll() is None:
                        runner.kill()
                        runner.wait(timeout=2)
                    self._cleanup_straggler(child_pid, child_start)

    @unittest.skipUnless(os.path.isdir("/proc"), "reads /proc")
    def test_run_timeout_stops_separate_session_compiler(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            scratch = Path(td)
            for ignore_sigterm in (False, True):
                with self.subTest(builder_ignores_sigterm=ignore_sigterm):
                    pid_file = scratch / f"compiler_{ignore_sigterm}.pid"
                    if not ignore_sigterm:
                        # Real ensure_host_rlibs.py builder spawning fake rustc in a separate session.
                        fake_rustc = scratch / "slow_rustc"
                        fake_rustc.write_text(
                            "#!/usr/bin/env python3\n"
                            "import os, pathlib, signal, sys, time\n"
                            "if '-vV' in sys.argv[1:]:\n"
                            "    print('rustc fake 1.100.0')\n"
                            "    raise SystemExit(0)\n"
                            "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
                            f"p = pathlib.Path({str(pid_file)!r})\n"
                            "tmp = p.with_suffix('.tmp')\n"
                            "tmp.write_text(str(os.getpid()))\n"
                            "tmp.replace(p)\n"
                            "time.sleep(60)\n",
                            encoding="utf-8",
                        )
                        fake_rustc.chmod(0o755)
                        cmd = [
                            sys.executable,
                            str(ROOT / "tools/ensure_host_rlibs.py"),
                            "--out-dir",
                            str(scratch / "cache"),
                            "--rustc",
                            str(fake_rustc),
                        ]
                    else:
                        # Uncooperative builder ignoring SIGTERM whose separate-session child also ignores SIGTERM.
                        builder_code = (
                            "import signal, subprocess, sys, time; "
                            "signal.signal(signal.SIGTERM, signal.SIG_IGN); "
                            "subprocess.Popen([sys.executable, '-c', sys.argv[1], sys.argv[2]], start_new_session=True); "
                            "time.sleep(60)"
                        )
                        cmd = [
                            sys.executable,
                            "-c",
                            builder_code,
                            self._TERM_IGNORING_PID_SCRIPT,
                            str(pid_file),
                        ]

                    compiler_pid: int | None = None
                    compiler_start: str | None = None
                    real_communicate = _communicate

                    def wait_ready_then_communicate(
                        proc: subprocess.Popen[object],
                        inp: str | bytes | None,
                        timeout: float,
                        p: Path = pid_file,
                    ) -> tuple[object, object]:
                        nonlocal compiler_pid, compiler_start
                        compiler_pid, compiler_start = self._wait_pid_file(
                            p, timeout=10.0, proc=proc
                        )
                        return real_communicate(proc, inp, timeout)

                    try:
                        with (
                            mock.patch.object(
                                sys.modules[__name__],
                                "_communicate",
                                side_effect=wait_ready_then_communicate,
                            ),
                            self.assertRaises(subprocess.TimeoutExpired),
                        ):
                            _run(
                                cmd,
                                cwd=ROOT,
                                capture_output=True,
                                text=True,
                                timeout=0.2,
                                termination_grace=0.5,
                            )
                        if compiler_pid is None or compiler_start is None:
                            self.fail("separate-session compiler did not start before timeout")
                        self._assert_pid_stopped(compiler_pid, compiler_start)
                    finally:
                        self._cleanup_straggler(compiler_pid, compiler_start)

    @unittest.skipUnless(os.path.isdir("/proc"), "reads /proc")
    def test_concurrent_cancel_stops_active_worker_groups_before_executor_shutdown(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            scratch = Path(td)
            pid_files = [scratch / f"worker_{i}.pid" for i in range(2)]
            runner_code = (
                "import itertools, sys\n"
                "sys.path.insert(0, sys.argv[1])\n"
                "import test_ensure_host_rlibs as t\n"
                "paths = sys.argv[3:]\n"
                "counter = itertools.count()\n"
                "t.TERM_GRACE = 0.2\n"
                "def worker(scope):\n"
                "    p = paths[next(counter)]\n"
                "    t._run([sys.executable, '-c', sys.argv[2], p],\n"
                "           timeout=60, termination_grace=0.2, cancel_scope=scope)\n"
                "    return 'ok'\n"
                "t._run_concurrent(worker, len(paths), max_workers=len(paths))\n"
            )
            children: list[tuple[int, str]] = []
            with subprocess.Popen(
                [
                    sys.executable,
                    "-c",
                    runner_code,
                    str(Path(__file__).resolve().parent),
                    self._TERM_IGNORING_PID_SCRIPT,
                    *(str(p) for p in pid_files),
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            ) as runner:
                try:
                    for pf in pid_files:
                        children.append(self._wait_pid_file(pf))
                    started = time.monotonic()
                    runner.send_signal(signal.SIGTERM)
                    _out, err = runner.communicate(timeout=5)
                    elapsed = time.monotonic() - started
                    self.assertEqual(runner.returncode, 128 + signal.SIGTERM, err)
                    self.assertLess(elapsed, 4.0, f"cancellation waited too long: {elapsed:.2f}s")
                    for pid, start in children:
                        self._assert_pid_stopped(pid, start)
                finally:
                    if runner.poll() is None:
                        runner.kill()
                        runner.wait(timeout=2)
                    for pid, start in children:
                        self._cleanup_straggler(pid, start)


if __name__ == "__main__":
    unittest.main()
