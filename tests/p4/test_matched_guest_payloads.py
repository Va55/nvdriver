#!/usr/bin/env python3
"""Offline unit tests for tests/p4/matched_guest_shm_probe.c and build_payloads.sh."""

from __future__ import annotations

import os
from pathlib import Path
import shutil
import signal
import stat
import subprocess
import tempfile
import unittest


P4_DIR = Path(__file__).resolve().parent
REPO_ROOT = P4_DIR.parent.parent
SHM_PROBE_SRC = P4_DIR / "matched_guest_shm_probe.c"
BUILD_PAYLOADS_SH = P4_DIR / "build_payloads.sh"
EXPECTED_OUTPUTS = (
    "p4_smoke",
    "native_hello.sm61.cubin",
    "cuda_llm_engine_parity",
    "cuda_parity_suite",
)


class MatchedGuestPayloadsTest(unittest.TestCase):
    def _run(
        self,
        cmd: list[str],
        *,
        env: dict[str, str] | None = None,
        cwd: Path | None = None,
        timeout: float = 60,
        cleanup_shm: bool = False,
    ) -> subprocess.CompletedProcess[str]:
        with subprocess.Popen(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
            cwd=cwd,
            start_new_session=True,
        ) as proc:
            try:
                stdout, stderr = proc.communicate(timeout=timeout)
            except BaseException:
                try:
                    try:
                        os.killpg(proc.pid, signal.SIGTERM)
                    except ProcessLookupError:
                        pass
                    try:
                        proc.communicate(timeout=5)
                    except (subprocess.TimeoutExpired, ValueError):
                        pass
                finally:
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    proc.wait()
                    if cleanup_shm:
                        try:
                            Path(f"/dev/shm/p4-preflight-{proc.pid}").unlink(missing_ok=True)
                        except OSError:
                            pass
                raise
            return subprocess.CompletedProcess(cmd, proc.returncode, stdout, stderr)

    def _write_stub_compiler(
        self, path: Path, log_path: Path, *, fail_on: str | None = None
    ) -> None:
        fail_block = (
            f'if echo "$*" | grep -q -- "{fail_on}"; then exit 42; fi\n'
            if fail_on
            else ""
        )
        script = (
            "#!/bin/sh\n"
            "set -eu\n"
            f'printf "%s\\n" "$0 $*" >> "{log_path}"\n'
            f"{fail_block}"
            'out=""\n'
            'while [ "$#" -gt 0 ]; do\n'
            '  if [ "$1" = "-o" ]; then shift; out=$1; fi\n'
            "  shift\n"
            "done\n"
            '[ -n "$out" ]\n'
            'printf "stub:%s\\n" "$(basename "$out")" > "$out"\n'
        )
        path.write_text(script, encoding="utf-8")
        path.chmod(path.stat().st_mode | stat.S_IXUSR)

    def _build_env(self, tmp: Path, nvcc: Path, cc: Path) -> dict[str, str]:
        env = os.environ.copy()
        env.update(
            {
                "P4_PAYLOAD_DIR": str(tmp / "out"),
                "CUDA_HOME": str(tmp / "cuda-default"),
                "NVCC": str(nvcc),
                "CC": str(cc),
                "CUDART_INCLUDE_DIR": str(tmp / "split/cudart-inc"),
                "CUDART_LIB_DIR": str(tmp / "split/cudart-lib"),
                "CUBLAS_INCLUDE_DIR": str(tmp / "split/cublas-inc"),
                "CURAND_INCLUDE_DIR": str(tmp / "split/curand-inc"),
                "CUDA_MATH_LIB_DIR": str(tmp / "split/math-lib"),
            }
        )
        return env

    def test_shm_probe_compiles_and_verifies_posix_shm_reexec(self) -> None:
        cc = os.environ.get("CC") or shutil.which("cc") or shutil.which("gcc")
        if not cc:
            self.skipTest("no C compiler available")
        with tempfile.TemporaryDirectory() as td:
            binary = Path(td) / "p4-shm-probe"
            comp = self._run(
                [cc, "-O2", "-Wall", "-Wextra", "-Werror", str(SHM_PROBE_SRC), "-o", str(binary)]
            )
            self.assertEqual(comp.returncode, 0, msg=comp.stderr)

            run_ok = self._run([str(binary)], cleanup_shm=True)
            self.assertEqual(run_ok.returncode, 0, msg=run_ok.stderr)
            self.assertEqual(run_ok.stdout.strip(), "P4_POSIX_SHM_REEXEC_PASS")

            missing = self._run([str(binary), f"/p4-nonexistent-{os.getpid()}"])
            self.assertNotEqual(missing.returncode, 0)

            extra = self._run([str(binary), "/a", "/b"])
            self.assertEqual(extra.returncode, 2)

    def test_build_payloads_invokes_compilers_and_writes_sha256sums(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            log = tmp / "invocations.log"
            nvcc = tmp / "fake-nvcc"
            cc = tmp / "fake-cc"
            self._write_stub_compiler(nvcc, log)
            self._write_stub_compiler(cc, log)

            res = self._run(
                ["sh", str(BUILD_PAYLOADS_SH), "--allow-unsupported-compiler"],
                env=self._build_env(tmp, nvcc, cc),
            )
            self.assertEqual(res.returncode, 0, msg=res.stderr)

            out_dir = tmp / "out"
            for name in EXPECTED_OUTPUTS:
                self.assertTrue((out_dir / name).is_file(), msg=f"missing {name}")
            self.assertTrue((out_dir / "SHA256SUMS").is_file())
            self.assertFalse((out_dir / "SHA256SUMS.new").exists())

            verify = self._run(["sha256sum", "-c", "SHA256SUMS"], cwd=out_dir)
            self.assertEqual(verify.returncode, 0, msg=verify.stderr)

            lines = log.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(lines), 4)
            self.assertIn("--allow-unsupported-compiler", lines[0])
            self.assertIn("-arch=sm_61", lines[0])
            self.assertIn(f"-I{tmp / 'split/cudart-inc'}", lines[0])
            self.assertIn(str(REPO_ROOT / "tests/p4/p4_smoke.cu"), lines[0])
            self.assertIn("--cubin", lines[1])
            self.assertIn(str(REPO_ROOT / "tests/hardware/native_hello.cu"), lines[1])
            self.assertIn(f"-I{tmp / 'split/cublas-inc'}", lines[2])
            self.assertIn(f"-I{tmp / 'split/curand-inc'}", lines[2])
            self.assertIn(f"-L{tmp / 'split/math-lib'}", lines[2])
            self.assertIn("-lcublas -lcurand", lines[2])
            self.assertIn("-ldl", lines[3])
            self.assertIn(str(REPO_ROOT / "tools/cuda_parity_suite.c"), lines[3])

    def test_build_payloads_fails_closed_on_compiler_error(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            out_dir = tmp / "out"
            out_dir.mkdir()
            (out_dir / "SHA256SUMS").write_text("stale manifest\n", encoding="utf-8")
            (out_dir / "SHA256SUMS.new").write_text("stale temp\n", encoding="utf-8")
            log = tmp / "invocations.log"
            nvcc = tmp / "fake-nvcc"
            cc = tmp / "fake-cc"
            self._write_stub_compiler(nvcc, log, fail_on="native_hello.cu")
            self._write_stub_compiler(cc, log)

            res = self._run(
                ["sh", str(BUILD_PAYLOADS_SH)],
                env=self._build_env(tmp, nvcc, cc),
            )
            self.assertEqual(res.returncode, 42)
            self.assertTrue((out_dir / "p4_smoke").is_file())
            self.assertFalse((out_dir / "SHA256SUMS").exists())
            self.assertFalse((out_dir / "SHA256SUMS.new").exists())


if __name__ == "__main__":
    unittest.main()
