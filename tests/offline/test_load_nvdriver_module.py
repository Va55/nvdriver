#!/usr/bin/env python3
"""Offline unit tests for tools/read_nvdriver_gpu_minors.py and tools/load_nvdriver_module.sh."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
READ_MINORS = ROOT / "tools" / "read_nvdriver_gpu_minors.py"
LOAD_MODULE = ROOT / "tools" / "load_nvdriver_module.sh"
SUBPROCESS_TIMEOUT = 30


def load_minors_module():
    spec = importlib.util.spec_from_file_location("read_nvdriver_gpu_minors", READ_MINORS)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def write_executable(path: Path, body: str) -> Path:
    path.write_text(body, encoding="utf-8")
    path.chmod(0o755)
    return path


class ReadNvdriverGpuMinorsTests(unittest.TestCase):
    def test_pci_symlink_binding_resolution(self) -> None:
        mod = load_minors_module()
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            pci_dev = td / "pci" / "0000:b3:00.0"
            pci_dev.mkdir(parents=True)
            driver = td / "driver"
            driver.mkdir()
            (driver / "0000:b3:00.0").symlink_to(pci_dev)
            misc = td / "misc"
            node = misc / "nvidia-rs-rmapi-gpu2"
            node.mkdir(parents=True)
            (node / "device").symlink_to(pci_dev)

            with mock.patch.object(mod, "DRIVER", driver), mock.patch.object(mod, "NODE_CLASSES", (misc,)):
                stdout = io.StringIO()
                with contextlib.redirect_stdout(stdout):
                    mod.main()

            line = stdout.getvalue().strip()
            parts = line.split()
            self.assertEqual(len(parts), 5)
            self.assertEqual(parts[0], "0000:b3:00.0")
            self.assertEqual(parts[2], "2")
            self.assertEqual(parts[4], "pci")

    def test_legacy_ioctl_resolution_skips_ambiguous_slot(self) -> None:
        mod = load_minors_module()
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            driver = td / "driver"
            (driver / "0000:b3:00.0").mkdir(parents=True)
            (driver / "0000:65:00.0").mkdir(parents=True)
            (driver / "0000:65:00.1").mkdir(parents=True)
            misc = td / "misc"
            (misc / "nvidia-rs-rmapi-gpu5").mkdir(parents=True)
            (misc / "nvidia-rs-rmapi-gpu6").mkdir(parents=True)

            def fake_ioctl(_fd, request, buf):
                self.assertEqual(request, mod.CARD_INFO)
                struct.pack_into("<B3xIBB", buf, 0, 1, 0x0000, 0xB3, 0x00)
                struct.pack_into("<I", buf, 56, 5)
                off = mod.CARD_INFO_SIZE
                struct.pack_into("<B3xIBB", buf, off, 1, 0x0000, 0x65, 0x00)
                struct.pack_into("<I", buf, off + 56, 6)
                return 0

            with (
                mock.patch.object(mod, "DRIVER", driver),
                mock.patch.object(mod, "NODE_CLASSES", (misc,)),
                mock.patch.object(mod.fcntl, "ioctl", side_effect=fake_ioctl),
                mock.patch("builtins.open", mock.mock_open()),
            ):
                records = list(mod.binding_records())

            self.assertEqual(len(records), 1)
            self.assertEqual(records[0][0], "0000:b3:00.0")
            self.assertEqual(records[0][2], 5)
            self.assertEqual(records[0][4], "legacy")

    def test_binding_identity_race_aborts_cleanly(self) -> None:
        mod = load_minors_module()
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            pci_dev = td / "pci" / "0000:b3:00.0"
            pci_dev.mkdir(parents=True)
            driver = td / "driver"
            driver.mkdir()
            (driver / "0000:b3:00.0").symlink_to(pci_dev)
            misc = td / "misc"
            node = misc / "nvidia-rs-rmapi-gpu0"
            node.mkdir(parents=True)
            (node / "device").symlink_to(pci_dev)

            real_identity = mod.identity
            calls = {"node": 0}

            def racing_identity(path: Path):
                if path == node:
                    calls["node"] += 1
                    if calls["node"] == 2:
                        return (999999, 999999)
                return real_identity(path)

            with (
                mock.patch.object(mod, "DRIVER", driver),
                mock.patch.object(mod, "NODE_CLASSES", (misc,)),
                mock.patch.object(mod, "identity", side_effect=racing_identity),
            ):
                with self.assertRaises(SystemExit) as ctx:
                    mod.main()
            self.assertIn("ABORT: could not resolve nvdriver GPU bindings:", str(ctx.exception))


class LoadNvdriverModuleTests(unittest.TestCase):
    def _make_stub_bins(self, bin_dir: Path, modprobe_body: str, modinfo_vermagic: str = "6.8.0-test SMP") -> None:
        write_executable(bin_dir / "modprobe", modprobe_body)
        write_executable(
            bin_dir / "modinfo",
            f"#!/bin/sh\nprintf '%s\\n' '{modinfo_vermagic}'\n",
        )
        write_executable(bin_dir / "objcopy", "#!/bin/sh\nexit 0\n")

    def test_shell_syntax_and_python_compile(self) -> None:
        subprocess.run(["sh", "-n", str(LOAD_MODULE)], check=True, timeout=SUBPROCESS_TIMEOUT)
        subprocess.run(["bash", "-n", str(LOAD_MODULE)], check=True, timeout=SUBPROCESS_TIMEOUT)
        subprocess.run([sys.executable, "-m", "py_compile", str(READ_MINORS)], check=True, timeout=SUBPROCESS_TIMEOUT)

    def test_check_tools_self_contained_and_failure_modes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bin_dir = Path(tmp) / "bin"
            bin_dir.mkdir()
            self._make_stub_bins(bin_dir, "#!/bin/sh\n[ \"$1\" = -c ] && echo 'options foo bar'\n")
            env = {**os.environ, "PATH": f"{bin_dir}:/usr/bin:/bin"}

            ok = subprocess.run(
                ["sh", str(LOAD_MODULE), "--check-tools"],
                env=env, capture_output=True, text=True, check=False, timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(ok.returncode, 0, ok.stderr)

            write_executable(bin_dir / "modprobe", "#!/bin/sh\nexit 1\n")
            bad_cfg = subprocess.run(
                ["sh", str(LOAD_MODULE), "--check-tools"],
                env=env, capture_output=True, text=True, check=False, timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(bad_cfg.returncode, 1)
            self.assertIn("configuration dump support (-c)", bad_cfg.stderr)

            (bin_dir / "objcopy").unlink()
            for util in ("dirname", "readlink"):
                resolved = shutil.which(util)
                if resolved:
                    (bin_dir / util).symlink_to(resolved)
            missing = subprocess.run(
                ["/bin/sh", str(LOAD_MODULE), "--check-tools"],
                env={"PATH": str(bin_dir)}, capture_output=True, text=True, check=False, timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(missing.returncode, 1)
            self.assertIn("requires objcopy", missing.stderr)

    def test_check_pair_validates_files_and_vermagic(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            bin_dir = td / "bin"
            bin_dir.mkdir()
            self._make_stub_bins(bin_dir, "#!/bin/sh\nexit 0\n", "6.8.0-test SMP mod_unload")
            env = {**os.environ, "PATH": f"{bin_dir}:/usr/bin:/bin"}

            mod_dir = td / "mods"
            mod_dir.mkdir()
            core = mod_dir / "nvidia_rs.ko"
            core.write_bytes(b"core")
            missing = subprocess.run(
                ["sh", str(LOAD_MODULE), "--check-pair", str(core), "6.8.0-test"],
                env=env, capture_output=True, text=True, check=False, timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(missing.returncode, 1)
            self.assertIn("cannot read module image", missing.stderr)

            (mod_dir / "nvidia_rs_dma_retention.ko").write_bytes(b"ret")
            ok = subprocess.run(
                ["sh", str(LOAD_MODULE), "--check-pair", str(core), "6.8.0-test"],
                env=env, capture_output=True, text=True, check=False, timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(ok.returncode, 0, ok.stderr)

            mismatch = subprocess.run(
                ["sh", str(LOAD_MODULE), "--check-pair", str(core), "6.9.0-other"],
                env=env, capture_output=True, text=True, check=False, timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(mismatch.returncode, 1)
            self.assertIn("Expected 6.9.0-other", mismatch.stderr)

    def test_missing_helper_aborts_cleanly_without_dma_retention_lib(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            isolated = Path(tmp) / "load_nvdriver_module.sh"
            shutil.copyfile(LOAD_MODULE, isolated)
            proc = subprocess.run(
                ["sh", str(isolated), "--locked", "--verify-kmod", "/tmp"],
                capture_output=True, text=True, check=False, timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(proc.returncode, 1)
            self.assertIn("ABORT: nvdriver loader helper activation_verify_kmod_selection", proc.stderr)
            empty_snap = subprocess.run(
                ["sh", str(isolated), "--locked", "--modprobe", "--rollback-snapshot", ""],
                capture_output=True, text=True, check=False, timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(empty_snap.returncode, 2)

    def test_modprobe_quoting_locking_and_dispatch_via_symlink(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            tools_dir = td / "tools"
            tools_dir.mkdir()
            loader_copy = tools_dir / "load_nvdriver_module.sh"
            shutil.copyfile(LOAD_MODULE, loader_copy)
            loader_link = td / "loader_link.sh"
            loader_link.symlink_to(loader_copy)
            log_file = td / "calls.log"
            bin_dir = td / "bin"
            bin_dir.mkdir()

            write_executable(
                bin_dir / "modprobe",
                f"#!/bin/sh\nprintf 'modprobe|locked=%s|snap=%s' "
                f"\"${{NVDRIVER_MODPROBE_LOCKED:-}}\" \"${{NVDRIVER_ACTIVATION_SNAPSHOT:-}}\" >> '{log_file}'\n"
                f"for a in \"$@\"; do printf '|<%s>' \"$a\" >> '{log_file}'; done\n"
                f"printf '\\n' >> '{log_file}'\n",
            )
            (tools_dir / "dma_retention_module.sh").write_text(
                f"acquire_dma_retention_lock() {{ printf 'lock\\n' >> '{log_file}'; }}\n"
                f"activation_verify_kmod_selection() {{ printf 'verify:%s\\n' \"$1\" >> '{log_file}'; }}\n"
                f"activation_snapshot_root() {{ printf '/snap/%s\\n' \"$1\"; }}\n"
                f"saved_module_parameters_match() {{ printf 'saved:%s:%s:%s:%s\\n' \"$1\" \"$2\" \"$3\" \"$4\" >> '{log_file}'; }}\n"
                f"activation_load_staged() {{ printf 'staged:%s:%s:%s\\n' \"$1\" \"$2\" \"$3\" >> '{log_file}'; }}\n"
                f"activation_load_from_path() {{ printf 'path:%s:%s\\n' \"$1\" \"$2\" >> '{log_file}'; }}\n",
                encoding="utf-8",
            )
            env = {**os.environ, "PATH": f"{bin_dir}:/usr/bin:/bin"}

            bad = subprocess.run(
                ["sh", str(loader_link), "--locked", "--modprobe", "nope"],
                env=env, capture_output=True, text=True, check=False, timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(bad.returncode, 2)

            bad_unlocked = subprocess.run(
                ["sh", str(loader_link), "--modprobe", "--rollback-snapshot", ""],
                env=env, capture_output=True, text=True, check=False, timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(bad_unlocked.returncode, 2)
            self.assertFalse(log_file.exists())

            bad_quote = subprocess.run(
                ["sh", str(loader_link), "--locked", "--modprobe", "--rollback-snapshot", "snap-1", 'note=two "words"'],
                env=env, capture_output=True, text=True, check=False, timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(bad_quote.returncode, 2)
            self.assertIn("ambiguous quotes", bad_quote.stderr)

            for argv in (
                ["--modprobe", "--rollback-snapshot", "snap-1", "pci_target=0000:b3:00.0", "note=two words", 'keep="already quoted"'],
                ["--locked", "--check-saved-core-options", "id1", "p=1", "q=2"],
                ["--locked", "--staged", "extra"],
                ["--locked", "/kmods/nvidia_rs.ko", "runtime_engines=1"],
            ):
                proc = subprocess.run(
                    ["sh", str(loader_link), *argv],
                    env=env, capture_output=True, text=True, check=False, timeout=SUBPROCESS_TIMEOUT,
                )
                self.assertEqual(proc.returncode, 0, (argv, proc.stderr))

            lines = log_file.read_text(encoding="utf-8").splitlines()
            self.assertEqual(
                lines,
                [
                    f"verify:{tools_dir}",
                    "lock",
                    f"verify:{tools_dir}",
                    'modprobe|locked=1|snap=snap-1|<nvidia_rs>|<pci_target=0000:b3:00.0>|<note="two words">|<keep="already quoted">',
                    "saved:/snap/id1:nvidia_rs:p=1:q=2",
                    f"staged:{tools_dir}:--staged:extra",
                    "path:/kmods/nvidia_rs.ko:runtime_engines=1",
                ],
            )

    def test_duplicate_bdf_misc_nodes_fail_closed_in_either_order(self) -> None:
        mod = load_minors_module()
        for pair in ((0, 1), (1, 0)):
            with tempfile.TemporaryDirectory() as tmp:
                td = Path(tmp)
                dev = td / "devices" / "0000:07:00.0"
                driver = td / "driver"
                misc = td / "misc"
                dev.mkdir(parents=True)
                driver.mkdir()
                misc.mkdir()
                (driver / "0000:07:00.0").symlink_to(dev)
                for minor in pair:
                    node = misc / f"nvidia-rs-rmapi-gpu{minor}"
                    node.mkdir()
                    (node / "device").symlink_to(dev)
                with mock.patch.object(mod, "DRIVER", driver), mock.patch.object(mod, "NODE_CLASSES", (misc,)):
                    with self.assertRaisesRegex(ValueError, "conflicting GPU nodes"):
                        list(mod.binding_records())
        # Legacy CARD_INFO conflicts (duplicate legacy minors for one BDF, or one minor for two BDFs) fail closed.
        for cards in (
            [("0000:07:00", 0), ("0000:07:00", 1)],
            [("0000:07:00", 1), ("0000:07:00", 0)],
        ):
            with tempfile.TemporaryDirectory() as tmp:
                td = Path(tmp)
                dev = td / "devices" / "0000:07:00.0"
                driver, misc = td / "driver", td / "misc"
                dev.mkdir(parents=True); driver.mkdir(); misc.mkdir()
                (driver / "0000:07:00.0").symlink_to(dev)
                (misc / "nvidia-rs-rmapi-gpu0").mkdir()
                (misc / "nvidia-rs-rmapi-gpu1").mkdir()
                with (
                    mock.patch.object(mod, "DRIVER", driver),
                    mock.patch.object(mod, "NODE_CLASSES", (misc,)),
                    mock.patch.object(mod, "legacy_minors", return_value=iter(cards)),
                ):
                    with self.assertRaisesRegex(ValueError, "conflicting GPU nodes"):
                        list(mod.binding_records())


if __name__ == "__main__":
    unittest.main()
