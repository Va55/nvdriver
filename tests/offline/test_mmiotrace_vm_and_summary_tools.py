#!/usr/bin/env python3
"""Offline tests for analyze_mmiotrace, read_gpu_registers, summarize_native_hello,
run_guest, verify_rust_guest, and capture_original_init_kernel."""
from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


def load_module(name: str, rel_path: str):
    path = ROOT / rel_path
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class TestAnalyzeMmiotrace(unittest.TestCase):
    def test_only_assigned_memory_bars_can_own_mmio_accesses(self):
        mod = load_module("analyze_mmiotrace", "tools/analyze_mmiotrace.py")
        with tempfile.TemporaryDirectory() as td:
            resource, trace = Path(td) / "resource", Path(td) / "trace"
            resource.write_text(
                "0x1000 0x10ff 0x101\n"       # BAR0, I/O ports
                "0x1000 0x1fff 0x40200\n"     # BAR1, memory
                "0x0000 0x3fff 0x20000200\n"  # BAR2, unassigned memory
                "0x3000 0x3fff 0x10000200\n"  # BAR3, disabled memory
            )
            trace.write_text("W 4 1.0 1 0x1010 0xff 0x0 1\nR 4 2.0 1 0x3010 0x0 0x0 1\n")
            result = mod.summarize(trace, "0000:01:00.0", 4, resource_file=resource)
            self.assertEqual(result["bars"], ["BAR1 0x1000-0x1fff"])
            phase = result["phases"]["before-first-marker"]
            self.assertEqual(phase["other_bars"], {"BAR1 W": 1})
            self.assertEqual(phase["writes"], {})

    def test_skips_corrupt_lines_and_handles_uppercase_find_and_empty_pattern(self) -> None:
        mod = load_module("analyze_mmiotrace", "tools/analyze_mmiotrace.py")
        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)
            res = td_path / "resource"
            res.write_text(
                "0x00000000c0000000 0x00000000c0ffffff 0x0000000000040200\n"
                "corrupt line\n"
                "\n"
            )
            trace = td_path / "trace.txt"
            trace.write_text(
                "MARK 1.0 init\n"
                "R 4 1.1 1 0xc0000200 0x00000001 0x0 1\n"
                "W badwidth 1.2 1 0xc0000300 0x00000002 0x0 1\n"
                "W 4 1.3 1 0xc0000200 0xfffffffe 0x0 1\n"
            )
            summary = mod.summarize(trace, "0000:01:00.0", 4, resource_file=res)
            self.assertEqual(summary["phases"]["init"]["reads"]["PMC"], 1)
            self.assertEqual(summary["phases"]["init"]["writes"]["PMC"], 1)

            # A malformed access between R:200 and W:200:fffffffe breaks consecutiveness.
            self.assertEqual(mod.find(trace, "0000:01:00.0", "R:200 W:200:FFFFFFFE", resource_file=res), [])

            # Truly consecutive BAR0 accesses still match uppercase patterns even across
            # malformed accesses targeting an unrelated PCI device outside our BAR ranges.
            trace_ok = td_path / "trace_ok.txt"
            trace_ok.write_text(
                "MARK 1.0 init\n"
                "W badwidth 1.05 1 0xc0000300 0x00000002 0x0 1\n"
                "R 4 1.1 1 0xc0000200 0x00000001 0x0 1\n"
                "W badwidth 1.2 1 0xe0000300 0x00000002 0x0 1\n"
                "W 4 1.3 1 0xc0000200 0xfffffffe 0x0 1\n"
            )
            hits = mod.find(trace_ok, "0000:01:00.0", "R:200 W:200:FFFFFFFE", resource_file=res)
            self.assertEqual(len(hits), 1)
            self.assertEqual(hits[0]["values"], ["00000001", "fffffffe"])

            with self.assertRaises(SystemExit):
                mod.find(trace, "0000:01:00.0", "   ", resource_file=res)

            out_file = td_path / "nested/out.json"
            rc = mod.main([str(trace), "--pci", "0000:01:00.0", "--resource-file", str(res),
                           "--out", str(out_file)])
            self.assertEqual(rc, 0)
            self.assertTrue(out_file.is_file())

            with self.assertRaises(SystemExit):
                mod.main([str(trace), "--pci", "0000:01:00.0", "--resource-file", str(res),
                          "--first-writes", "-1"])


class TestReadGpuRegisters(unittest.TestCase):
    def test_import_safe_and_missing_sysfs_handled(self) -> None:
        mod = load_module("read_gpu_registers", "tools/read_gpu_registers.py")
        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            self.assertIsNone(mod.read_driver(d))
            self.assertIsNone(mod.read_power_state(d))
        with self.assertRaises(SystemExit) as ctx:
            mod.main(["--pci", "ffff:ff:ff.0"])
        self.assertIn("does not exist", str(ctx.exception))


class TestSummarizeNativeHello(unittest.TestCase):
    def test_rejects_malformed_capture_and_short_hex_cleanly(self) -> None:
        mod = load_module("summarize_native_hello", "tools/summarize_native_hello.py")
        with self.assertRaises(SystemExit):
            mod.word("abcd", 12)
        with self.assertRaises(SystemExit):
            mod.word("not-hex", 0)
        with self.assertRaises(SystemExit):
            mod.word(None, 0)

        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)
            bad = td_path / "bad.json"
            bad.write_text("{not json")
            with self.assertRaises(SystemExit) as ctx:
                mod.main([str(bad), str(td_path / "out.json")])
            self.assertIn("Rejected capture", str(ctx.exception))

            expected = [
                "cuInit", "cuDeviceGetByPCIBusId", "cuCtxCreate_v2", "cuModuleLoad",
                "cuMemAlloc_v2", "cuMemsetD8_v2", "cuLaunchKernel", "cuCtxSynchronize",
                "cuMemcpyDtoH_v2", "cuMemFree_v2", "cuModuleUnload", "cuCtxDestroy_v2",
            ]
            base_leaves = [
                {"type": "send", "payload": {"kind": kind, "name": name, "tid": 42, "result": 0}}
                for name in expected
                for kind in ("cuda_enter", "cuda_leave")
            ]

            null_stdout = td_path / "null_stdout.json"
            null_stdout.write_text(json.dumps({
                "normalized_result": {
                    "state": "detached",
                    "cleanup_error": None,
                    "messages_truncated": False,
                    "messages": base_leaves + [{"type": "send", "payload": {"kind": "stdout", "text": None}}],
                }
            }))
            with self.assertRaises(SystemExit) as ctx:
                mod.main([str(null_stdout), str(td_path / "out.json")])
            self.assertIn("non-string text", str(ctx.exception))

            bad_sync_api = td_path / "bad_sync_api.json"
            bad_sync_api.write_text(json.dumps({
                "normalized_result": {
                    "state": "detached",
                    "cleanup_error": None,
                    "messages_truncated": False,
                    "messages": base_leaves + [
                        {"type": "send", "payload": {"kind": "stdout", "text": json.dumps({"passed": True, "verified_words": 64, "context_destroyed": True})}},
                        {"type": "send", "payload": {"request": 0x1, "synchronous_api": ["unhashable"]}},
                    ],
                }
            }))
            with self.assertRaises(SystemExit) as ctx:
                mod.main([str(bad_sync_api), str(td_path / "out.json")])
            self.assertIn("non-string synchronous_api", str(ctx.exception))


class TestVmTools(unittest.TestCase):
    def test_run_guest_helpers(self) -> None:
        mod = load_module("run_guest", "tools/vm/run_guest.py")
        self.assertEqual(mod._decode_stream(None), "")
        self.assertEqual(mod._decode_stream(b"hello\xff"), "hello\ufffd")
        self.assertEqual(mod._decode_stream("already-str"), "already-str")
        self.assertEqual(mod._parse_ram_mb("1024"), "1024")
        for bad in ("", "0", "-5", "abc"):
            with self.assertRaises(SystemExit):
                mod._parse_ram_mb(bad)

    def test_verify_rust_guest_resolves_compiler_like_the_build(self) -> None:
        from unittest.mock import patch

        mod = load_module("verify_rust_guest", "tools/vm/verify_rust_guest.py")
        with tempfile.TemporaryDirectory() as td:
            bin_dir = Path(td)
            compiler = bin_dir / "compiler-launcher"
            compiler.write_text("#!/bin/sh\nexit 0\n")
            compiler.chmod(0o700)
            rustc = bin_dir / "rustc"
            rustc.symlink_to(compiler.name)
            for setting in (None, "rustc", str(rustc)):
                with self.subTest(RUSTC=setting):
                    env = {"PATH": td}
                    if setting is not None:
                        env["RUSTC"] = setting
                    with patch.dict(os.environ, env, clear=True):
                        self.assertEqual(mod.resolve_rustc(), rustc)
            with patch.dict(os.environ, {"PATH": td, "RUSTC": "missing-rustc"}, clear=True):
                with self.assertRaisesRegex(SystemExit, "missing-rustc"):
                    mod.resolve_rustc()

    def test_verify_rust_guest_symbol_matching(self) -> None:
        mod = load_module("verify_rust_guest", "tools/vm/verify_rust_guest.py")
        self.assertTrue(mod.has_defined_symbol("0000000000000000 T vm_rust_backing\n", "vm_rust_backing"))
        self.assertFalse(mod.has_defined_symbol("0000000000000000 T my_vm_rust_backing_helper\n", "vm_rust_backing"))

    def test_guest_report_records_build_flags_only_when_supplied(self) -> None:
        from subprocess import CalledProcessError
        from unittest.mock import patch

        mod = load_module("verify_rust_guest", "tools/vm/verify_rust_guest.py")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            artifacts = root / "target/vm-module"
            artifacts.mkdir(parents=True)
            for name in ("rust_backing.o_binary", "nv_rs_edu_test.ko"):
                (artifacts / name).touch()
            build_script = root / "tools/vm/build_guest_test.sh"
            build_script.parent.mkdir(parents=True)
            build_script.write_text('RUSTFLAGS="base flags"\n')
            kernel = root / "kernel"
            kernel.mkdir()
            config = kernel / ".config"
            config.write_text("CONFIG_64BIT=y\n")
            actual = "-C opt-level=2 -Z cf-protection=branch"
            with (
                patch.object(mod, "R", root),
                patch.object(mod, "run", return_value="0 T vm_rust_backing"),
                patch.object(mod, "resolve_rustc", return_value=build_script),
                patch.dict(os.environ, {"KERNEL_OUTPUT": str(kernel)}),
            ):
                for args, expected in (([f"--build-flags={actual}"], actual), ([], None)):
                    with self.subTest(args=args), patch.object(sys, "argv", ["verify_rust_guest.py", *args]):
                        self.assertEqual(mod.main(), 0)
                        report = json.loads((root / "reports/vm-rust-object-validation.json").read_text())
                        self.assertEqual(report["flags"], expected)

                probe = mod.run

                def fail_version(*args):
                    if args == (str(build_script), "-vV"):
                        raise CalledProcessError(1, args)
                    return probe(*args)

                with self.subTest(stage="compiler probe after successful verification"):
                    path = root / "reports/vm-rust-object-validation.json"
                    self.assertTrue(json.loads(path.read_text())["passed"])
                    with patch.object(mod, "run", fail_version), self.assertRaises(CalledProcessError):
                        mod.main([])
                    self.assertFalse(path.exists())
                    self.assertEqual(mod.main([]), 0)
                    self.assertTrue(json.loads(path.read_text())["passed"])

                for option in ("CONFIG_SLS", "CONFIG_MITIGATION_SLS"):
                    config.write_text(f"{option}=y\n")
                    both = "-C target-feature=+harden-sls-ret,+harden-sls-ijmp"
                    for flags, rc in (("", 1), ("-Ctarget-feature=+harden-sls-ret", 1),
                                      (both, 0), (both + " -Ctarget-feature=-harden-sls-ijmp", 1)):
                        with self.subTest(option=option, flags=flags):
                            self.assertEqual(mod.main([f"--build-flags={flags}"]), rc)
                config.write_text("CONFIG_X86_KERNEL_IBT=y\n")
                self.assertEqual(mod.main([f"--build-flags={actual}"]), 1)
                self.assertEqual(mod.main([f"--build-flags={actual} -C jump-tables=no"]), 0)
                with patch.dict(os.environ, {}, clear=True):
                    self.assertEqual(mod.main([]), 1)
                    report = json.loads((root / "reports/vm-rust-object-validation.json").read_text())
                    self.assertFalse(report["checks"]["target_kernel_config"])
                    self.assertFalse(report["passed"])
                with patch.dict(os.environ, {"KERNEL_OUTPUT": ""}):
                    self.assertEqual(mod.main([]), 1)
                    report = json.loads((root / "reports/vm-rust-object-validation.json").read_text())
                    self.assertFalse(report["checks"]["target_kernel_config"])
                for invalid in (
                    "", "\n \t\n", "# Linux kernel configuration\n",
                    "# CONFIG_X86_KERNEL_IBT is not set\n",
                    "not a kconfig file\n",
                    "CONFIG_64BIT=y\nCONFIG_X86_KERNEL_IBT=garbage\n",
                    "CONFIG_64BIT=y\nCONFIG_X86_KERNEL_IBT=y\n# CONFIG_X86_KERNEL_IBT is not set\n",
                ):
                    with self.subTest(invalid=invalid):
                        config.write_text(invalid)
                        self.assertEqual(mod.main([]), 1)
                        report = json.loads((root / "reports/vm-rust-object-validation.json").read_text())
                        self.assertFalse(report["checks"]["target_kernel_config"])
                        self.assertFalse(report["passed"])
                config.write_bytes(b"CONFIG_64BIT=y\n\xff")
                self.assertEqual(mod.main([]), 1)
                report = json.loads((root / "reports/vm-rust-object-validation.json").read_text())
                self.assertFalse(report["checks"]["target_kernel_config"])
                config.write_text(
                    '# Automatically generated file; DO NOT EDIT.\n'
                    'CONFIG_64BIT=y\nCONFIG_MODULES=y\nCONFIG_LOCALVERSION=""\n'
                    'CONFIG_LOG_BUF_SHIFT=15\nCONFIG_PHYSICAL_START=0x1000000\n'
                    '# CONFIG_X86_KERNEL_IBT is not set\n'
                )
                self.assertEqual(mod.main([]), 0)
                config.unlink()
                self.assertEqual(mod.main([]), 1)
                for option, instruction, check in (
                    ("CONFIG_MITIGATION_RETHUNK", "retq", "no_naked_ret_under_rethunk"),
                    ("CONFIG_RETHUNK", "repz ret", "no_naked_ret_under_rethunk"),
                    ("CONFIG_RETPOLINE", "call *%rax", "no_bare_indirect_branch_under_retpoline"),
                    ("CONFIG_MITIGATION_RETPOLINE", "notrack jmp *%rax", "no_bare_indirect_branch_under_retpoline"),
                ):
                    with self.subTest(option=option), patch.object(
                        mod, "run", return_value=f"0 T vm_rust_backing\n\t{instruction}"
                    ):
                        config.write_text(f"{option}=y\n")
                        self.assertEqual(mod.main([]), 1)
                        report = json.loads((root / "reports/vm-rust-object-validation.json").read_text())
                        self.assertFalse(report["checks"][check])
                        config.write_text(f"CONFIG_64BIT=y\n# {option} is not set\n")
                        self.assertEqual(mod.main([]), 0)
                config.write_text("CONFIG_RETHUNK=y\nCONFIG_RETPOLINE=y\n")
                direct = "0 T vm_rust_backing\n\tjmp __x86_return_thunk\n\tcall __x86_indirect_thunk_rax"
                with patch.object(mod, "run", return_value=direct):
                    self.assertEqual(mod.main([]), 0)


class TestCaptureOriginalInitKernel(unittest.TestCase):
    def test_import_safe_and_validates_args(self) -> None:
        mod = load_module("capture_original_init_kernel", "tools/capture_original_init_kernel.py")
        self.assertIsNotNone(mod.live_identity(os.getpid()))
        self.assertIsNone(mod.live_identity(999_999_999))
        with self.assertRaises(SystemExit):
            mod.main(["--pid", "0", "--output", "/tmp/unused"])
        for bad_timeout in ("0", "nan", "inf", "-inf"):
            with self.assertRaises(SystemExit):
                mod.main(["--pid", str(os.getpid()), "--output", "/tmp/unused", "--timeout", bad_timeout])

    def test_cleanup_disables_all_probes_before_removal_on_trace_and_disable_errors(self) -> None:
        from unittest import mock

        mod = load_module("capture_original_init_kernel", "tools/capture_original_init_kernel.py")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            trace_root = root / "tracing"
            (trace_root / "instances").mkdir(parents=True)
            (trace_root / "kprobe_events").write_text("")
            kallsyms = root / "kallsyms"
            sym0, sym1 = mod.SYMBOLS[0], mod.SYMBOLS[1]
            kallsyms.write_text(f"ffffffffc0000000 t {sym0}\t[nvidia]\nffffffffc0000100 t {sym1}\t[nvidia]\n")
            out_dir = root / "out"
            out_dir.mkdir()
            # Stop immediately once ready so the test finishes fast.
            (out_dir / "stop-kernel-trace").write_text("")

            ops: list[tuple[str, str]] = []

            def fake_write(path: Path, text: str) -> None:
                rel = str(path.relative_to(trace_root))
                if rel.endswith("/enable") and text == "0":
                    ops.append(("disable", path.parent.name))
                    if path.parent.name == "e00":
                        raise OSError("simulated disable EBUSY")
                    return
                if rel.endswith("/enable") and text == "1":
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_text(text)
                    return
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text)

            def fake_event_cmd(base: Path, cmd: str) -> None:
                if cmd.startswith("-:"):
                    ops.append(("remove", cmd.split("/")[-1]))

            with (
                mock.patch.object(mod.os, "geteuid", return_value=0),
                mock.patch.object(mod, "TRACE_ROOT", trace_root),
                mock.patch.object(mod, "KALLSYMS_PATH", kallsyms),
                mock.patch.object(mod, "bindings", return_value={}),
                mock.patch.object(mod, "write", side_effect=fake_write),
                mock.patch.object(mod, "event_command", side_effect=fake_event_cmd),
            ):
                # Do NOT create instance/trace so reading trace raises OSError.
                rc = mod.main(["--pid", str(os.getpid()), "--output", str(out_dir), "--timeout", "5"])

            self.assertEqual(rc, 1)
            # Every probe must be disabled (attempting e01 even after e00 fails) before any removal.
            self.assertEqual(
                ops,
                [("disable", "e00"), ("disable", "e01"), ("remove", "e00"), ("remove", "e01")],
            )
            report = json.loads((out_dir / "kernel-capture.json").read_text())
            self.assertFalse(report["trace_saved"])
            cleanups = [e.get("cleanup") for e in report["errors"]]
            self.assertIn("read_trace", cleanups)
            self.assertIn("disable:e00", cleanups)


if __name__ == "__main__":
    unittest.main()
