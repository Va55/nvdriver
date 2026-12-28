#!/usr/bin/env python3
"""Host-side unit tests for tests/p4/build_matched_guest.sh."""

from __future__ import annotations
import fcntl, gzip, hashlib, os, shutil, subprocess, tempfile, time, unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
BUILDER = REPO / "tests/p4/build_matched_guest.sh"

LEGACY_FILES = (
    "guest-sys/boot/vmlinuz-5.15.0-204-generic", "qemu-root/usr/bin/qemu-system-x86_64", "qemu-root/usr/share/seabios/bios-256k.bin",
    "guest-share/modules/drm.ko", "guest-share/modules/nvidia.ko", "guest-share/modules/nvidia-uvm.ko", "guest-share/firmware/gp10x.fw",
    "guest-share/bin/nvidia-smi", "guest-share/bin/native-hello", "guest-share/lib/libc.so.6", "guest-share/lib/libcuda.so.1",
    "guest-share/lib/libnvidia-ml.so.1", "guest-share/lib/libnvidia-gpucomp.so.1", "guest-share/lib/libnvidia-ptxjitcompiler.so.1",
    "guest-share/cuda11/libcublas.so.11", "guest-share/cuda11/libcublasLt.so.11", "guest-share/cuda11/libcufft.so.10",
    "guest-share/cuda11/libcurand.so.10", "guest-share/cuda11/libnvrtc.so.11.2", "guest-share/cuda11/libnvrtc-builtins.so.11.8",
    "guest-share/cuda11/libcusparse.so.11", "guest-share/cuda11/libcusolver.so.11",
)
ACCEPT_FILES = ("bin/p4_smoke", "bin/native_hello.sm61.cubin", "bin/cuda_parity_suite", "bin/cuda_llm_engine_parity")


def _run(cmd: list[str], *, env: dict[str, str] | None = None, cwd: Path = REPO, input_bytes: bytes | None = None) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(cmd, cwd=cwd, env=env, input=input_bytes, capture_output=True, check=False, timeout=30)

def _stage_tree(root: Path) -> tuple[dict[str, str], Path, Path]:
    accept, legacy, guest = root / "accept", root / "legacy", root / "guest"
    (legacy / "matched-vmfs/bin").mkdir(parents=True)
    (legacy / "matched-vmfs/bin/busybox").write_text("stub\n", encoding="utf-8")
    for base, files in ((legacy, LEGACY_FILES), (accept, ACCEPT_FILES)):
        for rel in files:
            path = base / rel; path.parent.mkdir(parents=True, exist_ok=True); path.write_text(f"fixture:{rel}\n", encoding="utf-8")
    init_script = root / "matched_guest_init.sh"; init_script.write_text("#!/bin/sh\necho stub\n", encoding="utf-8")
    env = dict(os.environ, P4_ACCEPT_DIR=str(accept), P4_LEGACY_DIR=str(legacy), P4_GUEST_DIR=str(guest), P4_INIT_SCRIPT=str(init_script))
    return env, legacy, guest


class BuildMatchedGuestTests(unittest.TestCase):
    def test_reproducible_build_and_manifest_validation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            env, _legacy, guest = _stage_tree(Path(tmp))
            first = _run(["bash", str(BUILDER)], env=env)
            self.assertEqual(first.returncode, 0, first.stderr)
            initramfs, manifest = guest / "initramfs.cpio.gz", guest / "inputs.sha256"
            self.assertTrue(initramfs.is_file() and manifest.is_file())
            first_sha = hashlib.sha256(initramfs.read_bytes()).hexdigest()
            verify = _run(["sha256sum", "-c", str(manifest)])
            self.assertEqual(verify.returncode, 0, verify.stdout + verify.stderr)
            listing = _run(["cpio", "-t", "--quiet"], input_bytes=gzip.decompress(initramfs.read_bytes()))
            self.assertEqual(listing.returncode, 0, listing.stderr)
            entries = {line.removeprefix("./") for line in listing.stdout.decode("utf-8").splitlines()}
            self.assertTrue({"init", "bin/p4-timeout", "bin/p4-shm-probe", "accept"}.issubset(entries), entries)
            second = _run(["bash", str(BUILDER)], env=env)
            self.assertEqual(second.returncode, 0, second.stderr)
            self.assertEqual(first_sha, hashlib.sha256(initramfs.read_bytes()).hexdigest())
            self.assertEqual(sorted(p.name for p in guest.iterdir()), ["initramfs.cpio.gz", "inputs.sha256"])

    def test_rejects_non_gnu_timeout(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp); env, _legacy, guest = _stage_tree(root)
            fake_timeout = root / "busybox-timeout"
            fake_timeout.write_text("#!/bin/sh\necho 'BusyBox v1.36.1'\n", encoding="utf-8"); fake_timeout.chmod(0o755)
            env["P4_TIMEOUT_BIN"] = str(fake_timeout)
            res = _run(["bash", str(BUILDER)], env=env)
            self.assertNotEqual(res.returncode, 0); self.assertIn(b"GNU coreutils timeout is required", res.stderr)
            self.assertFalse(guest.exists())

    def test_missing_input_preserves_prior_image_and_cleans_temps(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            env, legacy, guest = _stage_tree(Path(tmp))
            first = _run(["bash", str(BUILDER)], env=env)
            self.assertEqual(first.returncode, 0, first.stderr)
            prior_bytes = (guest / "initramfs.cpio.gz").read_bytes()

            (legacy / "guest-share/firmware/gp10x.fw").unlink()
            failed = _run(["bash", str(BUILDER)], env=env)
            self.assertNotEqual(failed.returncode, 0)
            self.assertEqual((guest / "initramfs.cpio.gz").read_bytes(), prior_bytes)
            self.assertEqual(sorted(p.name for p in guest.iterdir()), ["initramfs.cpio.gz", "inputs.sha256"])

    def test_manifest_escapes_special_guest_dir_paths(self) -> None:
        for dirname in (r"back\slash", "cr\rdir"):
            with self.subTest(dirname=dirname), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                env, _legacy, _guest = _stage_tree(root)
                guest = root / dirname
                env["P4_GUEST_DIR"] = str(guest)
                res = _run(["bash", str(BUILDER)], env=env)
                self.assertEqual(res.returncode, 0, res.stderr)
                manifest = guest / "inputs.sha256"
                self.assertNotIn(b"\\r", manifest.read_bytes())
                verify = _run(["sha256sum", "--strict", "-c", str(manifest)])
                self.assertEqual(verify.returncode, 0, verify.stdout + verify.stderr)
                (guest / "initramfs.cpio.gz").write_bytes(b"corrupted")
                self.assertNotEqual(_run(["sha256sum", "--strict", "-c", str(manifest)]).returncode, 0)

    def test_rejects_dir_destination_rollback_and_publish_lock(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp); env, legacy, guest = _stage_tree(root)
            self.assertEqual(_run(["bash", str(BUILDER)], env=env).returncode, 0)
            prior, prior_m = (guest / "initramfs.cpio.gz").read_bytes(), (guest / "inputs.sha256").read_bytes()
            (guest / "inputs.sha256").unlink(); (guest / "inputs.sha256").mkdir()
            res = _run(["bash", str(BUILDER)], env=env)
            self.assertNotEqual(res.returncode, 0); self.assertIn(b"non-regular destination", res.stderr)
            self.assertEqual((guest / "initramfs.cpio.gz").read_bytes(), prior)
            self.assertEqual(list((guest / "inputs.sha256").iterdir()), [])
            (guest / "inputs.sha256").rmdir(); (guest / "inputs.sha256").write_bytes(prior_m)
            def mv_fail_env(base_root: Path, base_env: dict[str, str], pat: str) -> dict[str, str]:
                fbin = base_root / "bin"; fbin.mkdir(exist_ok=True); mw = fbin / "mv"
                mw.write_text(f'#!/bin/sh\ncase "$*" in {pat}) exit 1 ;; esac\nexec /bin/mv "$@"\n', encoding="utf-8")
                mw.chmod(0o755); return dict(base_env, PATH=f"{fbin}:{base_env['PATH']}")
            fail_env = mv_fail_env(root, env, "*inputs.sha256")
            (legacy / "matched-vmfs/bin/busybox").write_text("changed\n", encoding="utf-8")
            self.assertNotEqual(_run(["bash", str(BUILDER)], env=fail_env).returncode, 0)
            self.assertEqual(((guest / "initramfs.cpio.gz").read_bytes(), (guest / "inputs.sha256").read_bytes()), (prior, prior_m))
            self.assertEqual(sorted(p.name for p in guest.iterdir()), ["initramfs.cpio.gz", "inputs.sha256"])
            rb_fail = _run(["bash", str(BUILDER)], env=mv_fail_env(root, env, "*inputs.sha256|*.initramfs.backup.*"))
            self.assertNotEqual(rb_fail.returncode, 0); self.assertIn(b"Rollback failed; preserved backup at:", rb_fail.stderr)
            backups = [p for p in guest.iterdir() if p.name.startswith(".initramfs.backup.")]
            self.assertEqual(len(backups), 1); self.assertEqual(backups[0].read_bytes(), prior)
            (guest / "initramfs.cpio.gz").write_bytes(prior); backups[0].unlink()
            flock_bin = root / "flock_bin"; flock_bin.mkdir(); hit = root / "flock.hit"; fw = flock_bin / "flock"
            fw.write_text(f'#!/bin/sh\n: > "{hit}"\nexec "{shutil.which("flock")}" "$@"\n', encoding="utf-8")
            fw.chmod(0o755); lock_env = dict(env, PATH=f"{flock_bin}:{env['PATH']}")
            fd = os.open(guest, os.O_RDONLY)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX)
                proc = subprocess.Popen(["bash", str(BUILDER)], cwd=REPO, env=lock_env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                deadline = time.monotonic() + 10
                while not hit.exists() and time.monotonic() < deadline:
                    self.assertIsNone(proc.poll(), "builder exited before reaching flock"); time.sleep(0.02)
                self.assertTrue(hit.exists(), "builder never called flock"); time.sleep(0.1)
                self.assertIsNone(proc.poll()); self.assertEqual((guest / "initramfs.cpio.gz").read_bytes(), prior)
            finally:
                fcntl.flock(fd, fcntl.LOCK_UN); os.close(fd)
            _out, err = proc.communicate(timeout=30); self.assertEqual(proc.returncode, 0, err)
            self.assertEqual(_run(["sha256sum", "--strict", "-c", str(guest / "inputs.sha256")]).returncode, 0)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp); env, _legacy, guest = _stage_tree(root)
            self.assertNotEqual(_run(["bash", str(BUILDER)], env=mv_fail_env(root, env, "*inputs.sha256")).returncode, 0)
            self.assertEqual(list(guest.iterdir()), [])
if __name__ == "__main__": unittest.main()
