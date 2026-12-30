#!/usr/bin/env python3
"""Offline tests for portable toolchain discovery and first_open_coverage.py."""
from __future__ import annotations

import importlib.util
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]


def load_module(name: str, rel_path: str):
    path = ROOT / rel_path
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class TestPortableToolchainTools(unittest.TestCase):
    def test_timer_state_load_script_syntax_and_executable(self) -> None:
        script = ROOT / "tools/timer-state-load-test.sh"
        self.assertTrue(os.access(script, os.X_OK))
        res = subprocess.run(["sh", "-n", str(script)], capture_output=True, text=True, check=False, timeout=60)
        self.assertEqual(res.returncode, 0, res.stderr)

    def test_owned_clock_templates_rm_object_and_rustfmt_resolution(self) -> None:
        mod = load_module("gpu_gen_templates", "tools/gpu_generate_owned_clock_templates.py")
        with tempfile.TemporaryDirectory() as td:
            fake = Path(td) / "nv-kernel.o_binary"
            fake.write_bytes(b"ELF")
            old = os.environ.get("NV_RS_RM_OBJECT")
            old_kernel = os.environ.pop("NV_KERNEL_O_BINARY", None)
            try:
                os.environ["NV_RS_RM_OBJECT"] = str(fake)
                self.assertEqual(mod.find_rm_object(), fake)
            finally:
                if old is None:
                    os.environ.pop("NV_RS_RM_OBJECT", None)
                else:
                    os.environ["NV_RS_RM_OBJECT"] = old
                if old_kernel is not None:
                    os.environ["NV_KERNEL_O_BINARY"] = old_kernel

    def test_clock_cache_data_import_safe_and_rustfmt_override(self) -> None:
        mod = load_module("gpu_gen_cache", "tools/gpu_generate_clock_cache_data.py")
        old = os.environ.get("RUSTFMT")
        try:
            os.environ["RUSTFMT"] = "/custom/rustfmt"
            self.assertEqual(mod.find_rustfmt(ROOT), "/custom/rustfmt")
        finally:
            if old is None:
                os.environ.pop("RUSTFMT", None)
            else:
                os.environ["RUSTFMT"] = old

    def test_first_open_coverage_import_safe_and_rm_object_override(self) -> None:
        mod = load_module("first_open_coverage", "tools/first_open_coverage.py")
        with tempfile.TemporaryDirectory() as td:
            fake = Path(td) / "nv-kernel.o_binary"
            fake.write_bytes(b"ELF")
            old = os.environ.get("NV_RS_RM_OBJECT")
            old_kernel = os.environ.pop("NV_KERNEL_O_BINARY", None)
            try:
                os.environ["NV_RS_RM_OBJECT"] = str(fake)
                self.assertEqual(mod.find_original_rm_object(), fake)
            finally:
                if old is None:
                    os.environ.pop("NV_RS_RM_OBJECT", None)
                else:
                    os.environ["NV_RS_RM_OBJECT"] = old
                if old_kernel is not None:
                    os.environ["NV_KERNEL_O_BINARY"] = old_kernel

    def test_first_open_coverage_honors_kernel_object_override(self) -> None:
        mod = load_module("first_open_coverage_kernel_override", "tools/first_open_coverage.py")
        with tempfile.TemporaryDirectory() as td:
            fake = Path(td) / "nv-kernel.o_binary"
            fake.write_bytes(b"ELF")
            old_kernel = os.environ.get("NV_KERNEL_O_BINARY")
            old_rm = os.environ.pop("NV_RS_RM_OBJECT", None)
            try:
                os.environ["NV_KERNEL_O_BINARY"] = str(fake)
                self.assertEqual(mod.find_original_rm_object(), fake)
            finally:
                if old_kernel is None:
                    os.environ.pop("NV_KERNEL_O_BINARY", None)
                else:
                    os.environ["NV_KERNEL_O_BINARY"] = old_kernel
                if old_rm is not None:
                    os.environ["NV_RS_RM_OBJECT"] = old_rm

    def test_find_rustfmt_runs_rustup_in_repo_root_with_absolute_path(self) -> None:
        for rel in (
            "tools/gpu_generate_owned_clock_templates.py",
            "tools/gpu_generate_clock_cache_data.py",
        ):
            mod = load_module("gen_mod", rel)
            fake_res = subprocess.CompletedProcess(
                args=[os.path.abspath("bin/rustup"), "which", "rustfmt"],
                returncode=0,
                stdout="/toolchains/pinned/bin/rustfmt\n",
                stderr="",
            )
            with mock.patch.dict(os.environ, {}, clear=False):
                os.environ.pop("RUSTFMT", None)
                with mock.patch.object(mod.shutil, "which", return_value="bin/rustup"):
                    with mock.patch.object(mod.subprocess, "run", return_value=fake_res) as run_mock:
                        got = mod.find_rustfmt(ROOT)
            self.assertEqual(str(got), "/toolchains/pinned/bin/rustfmt")
            self.assertEqual(run_mock.call_args.kwargs.get("cwd"), str(ROOT))
            self.assertEqual(run_mock.call_args.args[0][0], os.path.abspath("bin/rustup"))

    def test_pinned_clock_rustfmt_uses_rustup_home_without_a_user_home(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "rust-toolchain.toml").write_text('[toolchain]\nchannel = "fixture"\n')
            rustup = root / "rustup home"
            expected = rustup / "toolchains/fixture-x86_64-unknown-linux-gnu/bin/rustfmt"
            expected.parent.mkdir(parents=True)
            expected.touch(mode=0o700)
            with (
                mock.patch.dict(os.environ, {"RUSTUP_HOME": str(rustup)}, clear=True),
                mock.patch("shutil.which", return_value=None),
                mock.patch.object(Path, "home", side_effect=RuntimeError("Could not determine home directory.")),
            ):
                for name, result in (("clock_cache_data", str(expected)), ("owned_clock_templates", expected)):
                    with self.subTest(generator=name):
                        mod = load_module(name, f"tools/gpu_generate_{name}.py")
                        self.assertEqual(mod.find_rustfmt(root), result)

    def test_level_program_absolutizes_rustup_before_cwd(self) -> None:
        text = (ROOT / "tools/gpu_generate_clock_level_program.py").read_text()
        self.assertIn("rustup = os.path.abspath(rustup)", text)

    def test_timer_state_load_resolves_actual_rustc_toolchain_for_clippy(self) -> None:
        script_text = (ROOT / "tools/timer-state-load-test.sh").read_text()
        self.assertIn('RUSTC_SYSROOT=$("$RUSTC" --print sysroot 2>/dev/null || true)', script_text)
        self.assertIn('RUSTC_REAL=$(readlink -f -- "$RUSTC_PATH" 2>/dev/null || printf \'%s\' "$RUSTC_PATH")', script_text)
        self.assertIn('if [ -n "$RUSTC_SYSROOT" ] && [ -x "$RUSTC_SYSROOT/bin/clippy-driver" ]; then', script_text)


if __name__ == "__main__":
    unittest.main()
