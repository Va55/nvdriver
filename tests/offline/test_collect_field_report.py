#!/usr/bin/env python3
"""Offline unit tests for tools/collect_field_report.py."""
from __future__ import annotations

import builtins
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from typing import Any
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))

import collect_field_report as collector  # noqa: E402


def _make_fake_sys(root: Path) -> Path:
    sys_root = root / "sys"
    pci = sys_root / "bus/pci/devices/0000:01:00.0"
    pci.mkdir(parents=True)
    (pci / "vendor").write_text("0x10de\n", encoding="utf-8")
    (pci / "device").write_text("0x1db5\n", encoding="utf-8")
    (pci / "class").write_text("0x030200\n", encoding="utf-8")
    mod = sys_root / "module/nvidia_rs"
    (mod / "parameters").mkdir(parents=True)
    (mod / "initstate").write_text("live\n", encoding="utf-8")
    (mod / "version").write_text("0.4.0\n", encoding="utf-8")
    (mod / "srcversion").write_text("ABCDEF123456\n", encoding="utf-8")
    (mod / "parameters/pci_target").write_text("*\n", encoding="utf-8")
    (mod / "parameters/runtime_engines").write_text("Y\n", encoding="utf-8")
    return sys_root


def _make_fake_etc(root: Path) -> Path:
    etc_root = root / "etc"
    etc_root.mkdir(parents=True)
    (etc_root / "os-release").write_text(
        'PRETTY_NAME="Fedora Linux 43 (Workstation Edition)"\n'
        "ID=fedora\n"
        "VERSION_ID=43\n",
        encoding="utf-8",
    )
    return etc_root


def _make_fake_lib(root: Path) -> Path:
    lib_dir = root / "lib64"
    lib_dir.mkdir(parents=True)
    (lib_dir / "libcuda.so.580.178.04").write_text("", encoding="utf-8")
    (lib_dir / "libcuda.so.1").write_text("", encoding="utf-8")
    (lib_dir / "unrelated.so.1").write_text("", encoding="utf-8")
    return lib_dir


def _init_git_repo(repo: Path) -> None:
    repo.mkdir(parents=True)
    env = collector._isolated_git_env(repo_root=repo)

    def run_git(*args: str) -> None:
        subprocess.run(["git", *args], cwd=repo, env=env, check=True, timeout=30)

    run_git("init", "-q")
    run_git("config", "user.name", "Test")
    run_git("config", "user.email", "t@example.com")
    (repo / "README.md").write_text("ok\n", encoding="utf-8")
    run_git("add", "README.md")
    run_git("commit", "-q", "-m", "base")


class FieldReportCollectorTests(unittest.TestCase):
    def test_collect_report_synthetic_roots_and_git_env_isolation(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            sys_root = _make_fake_sys(root)
            etc_root = _make_fake_etc(root)
            lib_dir = _make_fake_lib(root)
            fw_root = root / "fw"
            fw_root.mkdir()
            kout = root / "kout"
            kout.mkdir()
            (kout / ".config").write_text("CONFIG_MODVERSIONS=y\n", encoding="utf-8")
            repo = root / "repo"
            _init_git_repo(repo)
            other = root / "other"
            _init_git_repo(other)
            # Dirty target repo with untracked file; foreign GIT_DIR must not hide it.
            (repo / "dirty.txt").write_text("x\n", encoding="utf-8")

            with mock.patch.dict(
                os.environ,
                {"GIT_DIR": str(other / ".git"), "GIT_WORK_TREE": str(other)},
            ):
                report = collector.collect_report(
                    repo_root=repo,
                    kernel_release="6.12.0-test",
                    kernel_output=kout,
                    sys_root=sys_root,
                    firmware_root=fw_root,
                    etc_root=etc_root,
                    usr_src_root=root / "absent",
                    policy_roots=[("etc", etc_root)],
                    lib_dirs=(lib_dir,),
                    which=lambda _name: None,
                    hostname="workstation01.corp.example",
                )

            self.assertEqual(report["schema"], 1)
            self.assertTrue(report["redacted"])
            self.assertEqual(report["os"]["id"], "fedora")
            self.assertEqual(report["os"]["version_id"], "43")
            self.assertEqual(report["userspace"]["libcuda_versions"], ["580.178.04"])
            self.assertEqual(report["loaded_modules"]["modules"]["nvidia_rs"]["initstate"], "live")
            self.assertEqual(report["loaded_modules"]["modules"]["nvidia_rs"]["parameters"]["pci_target"], "*")
            self.assertEqual(report["git"]["status"], "ok")
            self.assertTrue(report["git"]["dirty"])
            self.assertEqual(report["dmesg"]["status"], "skipped")
            self.assertEqual(report["preflight"]["kernel_build"]["flags"]["CONFIG_MODVERSIONS"], "y")

            md = collector.format_markdown(report)
            self.assertIn("0000:01:00.0", md)
            self.assertIn("0x1db5", md)
            self.assertIn("CONFIG_MODVERSIONS=y", md)
            self.assertIn("580.178.04", md)
            self.assertIn("dirty", md)

    def test_incomplete_preflight_keeps_report_and_marks_pci_unverified(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            sys_root = _make_fake_sys(root)
            (sys_root / "bus/pci/devices/0000:01:00.0/vendor").write_bytes(b"\xff")
            (root / ".config").write_bytes(b"\xff")
            with (
                mock.patch.object(collector.preflight, "rust_fallback_available", return_value=False),
                mock.patch.object(collector.preflight, "cargo_command_available", return_value=False),
                mock.patch.object(collector, "collect_git_info", return_value={"status": "skipped"}),
                mock.patch.object(collector, "collect_dkms_status", return_value={}),
            ):
                report = collector.collect_report(
                    kernel_release="synthetic",
                    kernel_output=root,
                    sys_root=sys_root,
                    etc_root=_make_fake_etc(root),
                    firmware_root=root / "firmware",
                    usr_src_root=root / "usr-src",
                    lib_dirs=(),
                    which=lambda _: None,
                    hostname="synthetic-host",
                )

        decoded = json.loads(json.dumps(report))
        pf = decoded["preflight"]
        self.assertEqual(pf["kernel_build"]["config_states"][".config"], "invalid_encoding")
        self.assertFalse(pf["pci"]["identification_complete"])
        md = collector.format_markdown(decoded)
        self.assertIn("Kernel configuration .config: invalid_encoding; unverified", md)
        self.assertIn("nvidia_rs", md)
        self.assertIn("PCI identification incomplete", md)
        self.assertNotIn("- None detected", md)
        pf["pci"]["identification_complete"] = True
        self.assertIn("- None detected", collector.format_markdown(decoded))

    def test_redaction_preserves_pci_ids_and_bdfs_and_honors_opt_out(self) -> None:
        sample = (
            "host=mybox.lan ip=192.168.10.42 mac=aa:bb:cc:dd:ee:ff "
            "path=/home/alice/repos/nvdriver macpath=/Users/bob/src "
            "uuid=GPU-12345678-1234-5678-9abc-def012345678 "
            "bdf=0000:01:00.0 id=10de:1db5"
        )
        redacted = collector.redact_text(sample, hostname="mybox.lan")
        self.assertNotIn("mybox", redacted)
        self.assertNotIn("192.168.10.42", redacted)
        self.assertNotIn("aa:bb:cc:dd:ee:ff", redacted)
        self.assertNotIn("alice", redacted)
        self.assertNotIn("bob", redacted)
        self.assertNotIn("12345678-1234-5678-9abc-def012345678", redacted)
        self.assertIn("<HOST>", redacted)
        self.assertIn("<IP>", redacted)
        self.assertIn("<MAC>", redacted)
        self.assertIn("/home/<USER>/repos/nvdriver", redacted)
        self.assertIn("/Users/<USER>/src", redacted)
        self.assertIn("GPU-<REDACTED>", redacted)
        self.assertIn("0000:01:00.0", redacted)
        self.assertIn("10de:1db5", redacted)

        # --no-redact preserves literal strings.
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            sys_root = _make_fake_sys(root)
            etc_root = _make_fake_etc(root)
            (sys_root / "module/nvidia_rs/parameters/note").write_text(
                "host=mybox.lan\n", encoding="utf-8"
            )
            r_red = collector.collect_report(
                repo_root=root / "missing",
                kernel_release="6.12.0-test",
                kernel_output=root / "missing",
                sys_root=sys_root,
                firmware_root=root / "missing",
                etc_root=etc_root,
                usr_src_root=root / "absent",
                policy_roots=[("etc", etc_root)],
                lib_dirs=(),
                hostname="mybox.lan",
                which=lambda _name: None,
                redact=True,
            )
            r_raw = collector.collect_report(
                repo_root=root / "missing",
                kernel_release="6.12.0-test",
                kernel_output=root / "missing",
                sys_root=sys_root,
                firmware_root=root / "missing",
                etc_root=etc_root,
                usr_src_root=root / "absent",
                policy_roots=[("etc", etc_root)],
                lib_dirs=(),
                hostname="mybox.lan",
                which=lambda _name: None,
                redact=False,
            )
            self.assertEqual(r_red["loaded_modules"]["modules"]["nvidia_rs"]["parameters"]["note"], "host=<HOST>")
            self.assertEqual(r_raw["loaded_modules"]["modules"]["nvidia_rs"]["parameters"]["note"], "host=mybox.lan")

    def test_dmesg_filter_line_limit_and_error_handling(self) -> None:
        raw_log = "\n".join([
            "eth0: link up",
            "nvidia_rs: line 1",
            "NVRM: Xid 31 fault",
            "unrelated kernel noise",
            "vfio-pci 0000:01:00.0: enabling device",
            "nv_rs: line 4",
        ])

        def ok_run(*_args, **_kwargs):
            return subprocess.CompletedProcess(args=["dmesg"], returncode=0, stdout=raw_log, stderr="")

        res = collector.collect_dmesg_excerpt(max_lines=2, run_cmd=ok_run)
        self.assertEqual(res["status"], "ok")
        self.assertEqual(
            res["lines"],
            ["vfio-pci 0000:01:00.0: enabling device", "nv_rs: line 4"],
        )

        for exc, expected in (
            (FileNotFoundError("no dmesg"), "dmesg_missing"),
            (PermissionError("denied"), "permission_denied"),
            (subprocess.TimeoutExpired(["dmesg"], 5.0), "timeout"),
            (OSError("io"), "unavailable"),
        ):
            with self.subTest(exc=type(exc).__name__):
                def raise_run(*_args, _exc=exc, **_kwargs):
                    raise _exc

                out = collector.collect_dmesg_excerpt(run_cmd=raise_run)
                self.assertEqual(out, {"status": expected, "lines": []})

        def perm_stderr(*_args, **_kwargs):
            return subprocess.CompletedProcess(
                args=["dmesg"], returncode=1, stdout="", stderr="dmesg: read kernel buffer failed: Operation not permitted"
            )

        self.assertEqual(
            collector.collect_dmesg_excerpt(run_cmd=perm_stderr),
            {"status": "permission_denied", "lines": []},
        )

    def test_dmesg_timeout_discards_partial_bytes_from_json(self) -> None:
        timeout = subprocess.TimeoutExpired(
            ["dmesg"], 5.0, output=b"nvidia_rs: partial line \xff", stderr=b"partial error"
        )
        runner = mock.Mock(side_effect=timeout)

        excerpt = collector.collect_dmesg_excerpt(run_cmd=runner)

        self.assertEqual(json.loads(json.dumps(excerpt)), {"status": "timeout", "lines": []})
        runner.assert_called_once()

    def test_never_opens_dev_nvidia(self) -> None:
        real_open = builtins.open
        real_path_open = Path.open
        real_os_open = os.open
        opened: list[str] = []

        def guard_open(file, *args, **kwargs):
            name = os.fspath(file) if not isinstance(file, int) else ""
            if name.startswith("/dev/nvidia"):
                raise AssertionError(f"forbidden open of {name}")
            opened.append(name)
            return real_open(file, *args, **kwargs)

        def guard_path_open(self, *args, **kwargs):
            name = str(self)
            if name.startswith("/dev/nvidia"):
                raise AssertionError(f"forbidden Path.open of {name}")
            opened.append(name)
            return real_path_open(self, *args, **kwargs)

        def guard_os_open(path, *args, **kwargs):
            name = os.fspath(path)
            if name.startswith("/dev/nvidia"):
                raise AssertionError(f"forbidden os.open of {name}")
            opened.append(name)
            return real_os_open(path, *args, **kwargs)

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            etc_root = _make_fake_etc(root)
            modprobe_dir = etc_root / "modprobe.d"
            modprobe_dir.mkdir(parents=True)
            (modprobe_dir / "nvidia-rs.conf").write_text("options nvidia_rs runtime_engines=1\n", encoding="utf-8")
            with (
                mock.patch("builtins.open", guard_open),
                mock.patch.object(Path, "open", guard_path_open),
                mock.patch("os.open", guard_os_open),
            ):
                collector.collect_report(
                    repo_root=root / "missing",
                    kernel_release="6.12.0-test",
                    kernel_output=root / "missing",
                    sys_root=_make_fake_sys(root),
                    firmware_root=root / "missing",
                    etc_root=etc_root,
                    usr_src_root=root / "absent",
                    policy_roots=[("etc", etc_root)],
                    lib_dirs=(_make_fake_lib(root),),
                    which=lambda _name: None,
                )
        self.assertFalse(any(p.startswith("/dev/nvidia") for p in opened))
        self.assertTrue(any(p.endswith("nvidia-rs.conf") for p in opened))

    def test_cli_json_markdown_and_bad_args(self) -> None:
        real_collect_report = collector.collect_report
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            sys_root = _make_fake_sys(root)
            etc_root = _make_fake_etc(root)
            fw_root = root / "fw"
            fw_root.mkdir()
            lib_dir = _make_fake_lib(root)

            def isolated_collect_report(**kwargs):
                kwargs.setdefault("sys_root", sys_root)
                kwargs.setdefault("etc_root", etc_root)
                kwargs.setdefault("usr_src_root", root / "absent")
                kwargs.setdefault("firmware_root", fw_root)
                kwargs.setdefault("policy_roots", [("etc", etc_root)])
                kwargs.setdefault("lib_dirs", (lib_dir,))
                kwargs.setdefault("which", lambda _name: None)
                return real_collect_report(**kwargs)

            with mock.patch.object(collector, "collect_report", side_effect=isolated_collect_report):
                buf = io.StringIO()
                with mock.patch("sys.stdout", buf):
                    rc = collector.main([
                        "--repo-root", str(root / "missing"),
                        "--kernel-release", "6.12.0-test",
                        "--kernel-output", str(root / "missing"),
                        "--json",
                    ])
                self.assertEqual(rc, 0)
                payload = json.loads(buf.getvalue())
                self.assertEqual(payload["schema"], 1)
                self.assertTrue(payload["redacted"])
                self.assertEqual(payload["os"]["id"], "fedora")

                # Empty --kernel-output must stay "" and yield unverified kernel_build.
                buf_empty = io.StringIO()
                with mock.patch("sys.stdout", buf_empty):
                    rc = collector.main([
                        "--repo-root", str(root / "missing"),
                        "--kernel-release", "",
                        "--kernel-output", "",
                        "--json",
                    ])
                self.assertEqual(rc, 0)
                empty_payload = json.loads(buf_empty.getvalue())
                self.assertEqual(empty_payload["preflight"]["target_kernel"], "")
                self.assertEqual(empty_payload["preflight"]["kernel_build"]["files"]["Makefile"], "unverified")

                buf_md = io.StringIO()
                with mock.patch("sys.stdout", buf_md):
                    rc = collector.main([
                        "--repo-root", str(root / "missing"),
                        "--kernel-release", "6.12.0-test",
                        "--kernel-output", str(root / "missing"),
                    ])
                self.assertEqual(rc, 0)
                self.assertIn("### GPU model & PCI ID", buf_md.getvalue())

            with mock.patch("sys.stderr", io.StringIO()):
                with self.assertRaises(SystemExit) as ctx:
                    collector.main(["--dmesg-lines", "0"])
            self.assertEqual(ctx.exception.code, 2)

    def test_os_release_usr_lib_fallback_and_userspace_filters(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            etc_root = root / "etc"
            etc_root.mkdir()
            usr_lib = root / "usr/lib"
            usr_lib.mkdir(parents=True)
            (usr_lib / "os-release").write_text(
                'PRETTY_NAME="Arch Linux"\nID=arch\n',
                encoding="utf-8",
            )
            os_info = collector.parse_os_release(etc_root)
            self.assertEqual(os_info["id"], "arch")
            self.assertEqual(os_info["pretty_name"], "Arch Linux")

            lib_dir = root / "lib64"
            lib_dir.mkdir()
            (lib_dir / "libcuda.so.580.178.04").write_text("", encoding="utf-8")
            (lib_dir / "libcuda.so.999.0.0").mkdir()
            (lib_dir / "libcuda.so.888.0.0").symlink_to(lib_dir / "does-not-exist")
            debian_dir = lib_dir / "nvidia" / "current"
            debian_dir.mkdir(parents=True)
            (debian_dir / "libcuda.so.570.124.06").write_text("", encoding="utf-8")
            userspace = collector.collect_userspace_versions((lib_dir,))
            self.assertEqual(userspace["libcuda_versions"], ["570.124.06", "580.178.04"])
            self.assertIn(str(debian_dir), userspace["visibility"])

    def test_git_isolation_env_flags_and_partial_status(self) -> None:
        calls: list[tuple[list[str], dict[str, Any]]] = []

        def fake_run(cmd, **kwargs):
            calls.append((list(cmd), kwargs))
            if "rev-parse" in cmd:
                return subprocess.CompletedProcess(cmd, 0, stdout="deadbeef\n", stderr="")
            return subprocess.CompletedProcess(cmd, 1, stdout="", stderr="err")

        with tempfile.TemporaryDirectory() as td:
            repo = Path(td) / "repo"
            repo.mkdir()
            with mock.patch.dict(os.environ, {"GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": "core.pager"}):
                info = collector.collect_git_info(repo, run_cmd=fake_run)

        self.assertEqual(info["commit_short"], "deadbeef")
        self.assertEqual(info["status"], "partial")
        self.assertIsNone(info["branch"])
        self.assertIsNone(info["dirty"])
        self.assertEqual(len(calls), 3)
        for cmd, kwargs in calls:
            self.assertIn("--no-optional-locks", cmd)
            self.assertIn("core.fsmonitor=false", cmd)
            self.assertEqual(kwargs["stdin"], subprocess.DEVNULL)
            self.assertEqual(kwargs["errors"], "replace")
            self.assertNotIn("GIT_CONFIG_COUNT", kwargs["env"])
            self.assertEqual(kwargs["env"]["GIT_OPTIONAL_LOCKS"], "0")
            self.assertEqual(kwargs["env"]["GIT_CEILING_DIRECTORIES"], str(repo.resolve().parent))

    def test_loaded_modules_nofollow_truncation_and_name_filter(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            sys_root = _make_fake_sys(root)
            params = sys_root / "module/nvidia_rs/parameters"
            secret = root / "secret.txt"
            secret.write_text("do-not-read\n", encoding="utf-8")
            (params / "linked").symlink_to(secret)
            (params / "huge").write_text("A" * (collector.MAX_PARAM_BYTES + 20), encoding="utf-8")
            (sys_root / "module/nvidia_rs_uvm").mkdir(parents=True)
            (sys_root / "module/nvidia_rs_uvm/initstate").write_text("live\n", encoding="utf-8")
            (sys_root / "module/nvidia_rsfoo").mkdir(parents=True)
            (sys_root / "module/nvidia_rsfoo/initstate").write_text("live\n", encoding="utf-8")

            mods = collector.collect_loaded_modules(sys_root)["modules"]
            self.assertIn("nvidia_rs", mods)
            self.assertIn("nvidia_rs_uvm", mods)
            self.assertNotIn("nvidia_rsfoo", mods)
            self.assertNotIn("linked", mods["nvidia_rs"]["parameters"])
            self.assertTrue(mods["nvidia_rs"]["parameters"]["huge"].endswith("…<truncated>"))
            self.assertEqual(
                len(mods["nvidia_rs"]["parameters"]["huge"]),
                collector.MAX_PARAM_BYTES + len("…<truncated>"),
            )

    def test_redaction_versions_case_insensitive_host_ipv6_uuid_and_dict_keys(self) -> None:
        sample = (
            "dotted=1.2.3.4.5 ip=192.168.10.42-gw host=MyBox.Lan alt=mybox "
            "v6a=fe80::1%eth0 v6b=2001:db8::1 v6c=::ffff:192.0.2.1 v6d=::1 "
            "v6e=2001:db8::abcd:192.168.10.42 v6f=2001:db8:aa:bb:cc:dd:ee:ff "
            "v6p=fe80::1. mac=aa:bb:cc:dd:ee:ff "
            "bdf=0000:01:00.0 id=10de:1db5 rust=std::io "
            "u1=GPU-12345678-1234-5678-9abc-def012345678 "
            "u2=MIG-87654321-4321-8765-cba9-876543210fed "
            "u3=11112222-3333-4444-5555-666677778888"
        )
        red = collector.redact_text(sample, hostname="mybox.lan")
        self.assertIn("1.2.3.4.5", red)
        self.assertNotIn("192.168.10.42", red)
        self.assertIn("ip=<IP>-gw", red)
        self.assertNotIn("MyBox", red)
        self.assertNotIn("mybox", red)
        self.assertNotIn("fe80::1", red)
        self.assertNotIn("2001:db8::1", red)
        self.assertNotIn("192.0.2.1", red)
        self.assertNotIn("::1", red)
        self.assertIn("v6e=<IP>", red)
        self.assertNotIn(".168.10.42", red)
        self.assertIn("v6f=<IP>", red)
        self.assertNotIn("2001:db8:<MAC>", red)
        self.assertIn("v6p=<IP>.", red)
        self.assertIn("mac=<MAC>", red)
        self.assertEqual(collector.redact_text("peer 2001:db8::1: failed"), "peer <IP>: failed")
        self.assertEqual(collector.redact_text("peer:2001:db8::1"), "peer:<IP>")
        self.assertEqual(collector.redact_text("nvidia_rs: iface:fe80::1"), "nvidia_rs: iface:<IP>")
        self.assertEqual(collector.redact_text("src:fe80::1, dst:2001:db8::1"), "src:<IP>, dst:<IP>")
        self.assertEqual(collector.redact_text("x:2001:db8:aa:bb:cc:dd:ee:ff"), "x:<IP>")
        self.assertEqual(collector.redact_text("2001:db8::1:failed"), "<IP>:failed")
        self.assertEqual(collector.redact_text("fe80::1%eth0: failed"), "<IP>: failed")
        self.assertEqual(collector.redact_text("[2001:db8::abcd:192.168.10.42]:443"), "[<IP>]:443")
        self.assertEqual(collector.redact_text("2001:db8::abcd:192.168.10.42:443"), "<IP>:443")
        self.assertEqual(collector.redact_text("2001:db8::abcd:192.168.10.42."), "<IP>.")
        self.assertEqual(
            collector.redact_text("2001:db8::abcd:192.168.10.42.5"),
            "2001:db8::abcd:192.168.10.42.5",
        )
        self.assertEqual(
            collector.redact_text("2001:db8::1:peer:2001:db8::2"),
            "<IP>:peer:<IP>",
        )
        self.assertEqual(
            collector.redact_text("src:fe80::1:dst:2001:db8::1"),
            "src:<IP>:dst:<IP>",
        )
        self.assertEqual(
            collector.redact_text("2001:db8::1:peer:fe80::2%eth0"),
            "<IP>:peer:<IP>",
        )
        self.assertEqual(
            collector.redact_text("src:fe80::1:dst:2001:db8::1%eth0"),
            "src:<IP>:dst:<IP>",
        )
        self.assertEqual(collector.redact_text("fe80::1:foo%eth0"), "fe80::1:foo%eth0")
        self.assertEqual(collector.redact_text("2001:db8:1:2:3:4:5:6:8080"), "<IP>:8080")
        self.assertEqual(collector.redact_text("2001:db8:aa:bb:cc:dd:ee:ff:443"), "<IP>:443")
        self.assertEqual(collector.redact_text("fe80::1%eth0:fe80::2"), "<IP>:<IP>")
        self.assertEqual(collector.redact_text("fe80::1:foo%."), "fe80::1:foo%.")
        self.assertEqual(collector.redact_text("fe80::1%."), "fe80::1%.")
        self.assertEqual(collector.redact_text("fe80::1%"), "<IP>%")
        self.assertEqual(collector.redact_text("host_2001:db8::1"), "host_2001:db8::1")
        self.assertEqual(collector.redact_text("2001:db8::1:8080"), "<IP>")
        self.assertEqual(collector.redact_text("cafe:2001:db8::1"), "<IP>")
        self.assertEqual(collector.redact_text("addr:2001:db8::1"), "addr:<IP>")
        long_run = "a" * 50_000
        self.assertEqual(collector.redact_text(long_run), long_run)
        long_colons = "x:y:" * 10_000
        self.assertEqual(collector.redact_text(long_colons), long_colons)
        self.assertEqual(collector.redact_text("0000:01:00.0 12:34:56 std::io peer::1"), "0000:01:00.0 12:34:56 std::io peer::1")
        self.assertIn("0000:01:00.0", red)
        self.assertIn("10de:1db5", red)
        self.assertIn("std::io", red)
        self.assertIn("GPU-<REDACTED>", red)
        self.assertIn("MIG-<REDACTED>", red)
        self.assertIn("<UUID>", red)
        self.assertNotIn("11112222-3333-4444-5555-666677778888", red)

        # Short hostname matching os.id must not corrupt structured os.id, while still redacting note.
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            sys_root = _make_fake_sys(root)
            etc_root = _make_fake_etc(root)
            (sys_root / "module/nvidia_rs/parameters/note").write_text(
                "from FEDORA host\n", encoding="utf-8"
            )
            home_lib = root / "home/alice/lib"
            home_lib.mkdir(parents=True)
            report = collector.collect_report(
                repo_root=root / "missing",
                kernel_release="6.12.0.1-custom",
                kernel_output=root / "missing",
                sys_root=sys_root,
                firmware_root=root / "missing",
                etc_root=etc_root,
                usr_src_root=root / "absent",
                policy_roots=[("etc", etc_root)],
                lib_dirs=(home_lib,),
                hostname="fedora",
                which=lambda _name: None,
            )
        self.assertEqual(report["os"]["id"], "fedora")
        self.assertEqual(report["preflight"]["target_kernel"], "6.12.0.1-custom")
        self.assertEqual(report["loaded_modules"]["modules"]["nvidia_rs"]["parameters"]["note"], "from <HOST> host")
        # Path-keyed dict keys under userspace.visibility, firmware.visibility, and boot_policy.files are redacted.
        red_obj = collector._redact_obj(
            {
                "preflight": {
                    "boot_policy": {"files": {"/home/alice/modprobe.d/a.conf": {"state": "readable"}}},
                    "firmware": {"visibility": {"/home/alice/fw": "visible"}},
                },
                "userspace": {"visibility": {"/home/alice/lib": "visible"}},
            },
            hostname="fedora",
        )
        self.assertIn("/home/<USER>/modprobe.d/a.conf", red_obj["preflight"]["boot_policy"]["files"])
        self.assertIn("/home/<USER>/fw", red_obj["preflight"]["firmware"]["visibility"])
        self.assertIn("/home/<USER>/lib", red_obj["userspace"]["visibility"])

    def test_redaction_of_names_serials_and_labelled_addresses(self) -> None:
        for text, expected in (
            ("modprobe.d/myhost-gpu.conf fedora_myhost/root", "modprobe.d/<HOST>-gpu.conf fedora_<HOST>/root"),
            ("/data/joe/src joe/fix joe_x joey", "/data/<USER>/src <USER>/fix <USER>_x joey"),
            ("/var/home/joe/x /run/media/ann/disk", "/var/home/<USER>/x /run/media/<USER>/disk"),
            ("nvidia_rs: iface:fe80::1 up", "nvidia_rs: iface:<IP> up"),
            ("mac aa-bb-cc-dd-ee-ff", "mac <MAC>"),
            ("serial number 1320617012345, board serial=03246-A", "serial number <SERIAL>, board serial=<SERIAL>"),
            ('"SerialNumber": "0324617012345"', '"SerialNumber": "<SERIAL>"'),
            ("uuid 12345678123412341234123456789abc", "uuid <UUID>"),
            ("/dev/disk/by-id/ata-Disk_S3Z9NB0K", "/dev/disk/by-id/<DISK>"),
            ("serializes 0x10 bytes at 0000:01:00.0", "serializes 0x10 bytes at 0000:01:00.0"),
        ):
            with self.subTest(text=text):
                self.assertEqual(collector.redact_text(text, hostname="myhost.lan", users=("joe",)), expected)

        report = {"preflight": {"running_kernel": "6.12.0.1-myhost-joe"}, "git": {"branch": "joe/fix"}}
        self.assertEqual(
            collector._redact_obj(report, hostname="myhost.lan", users=("joe",)),
            {"preflight": {"running_kernel": "6.12.0.1-<HOST>-<USER>"}, "git": {"branch": "<USER>/fix"}},
        )
        with mock.patch.dict(os.environ, {"USER": "root", "LOGNAME": "", "SUDO_USER": "joe"}):
            self.assertIn("joe", collector._user_names())
            self.assertNotIn("root", collector._user_names())

    def test_dmesg_excerpt_leaves_out_the_boot_command_line(self) -> None:
        log = "Kernel command line: root=LABEL=myhost vfio-pci.ids=10de:1db5\nnvidia_rs: loaded\n"
        result = collector.collect_dmesg_excerpt(
            run_cmd=lambda *_a, **_k: subprocess.CompletedProcess(["dmesg"], 0, stdout=log, stderr="")
        )
        self.assertEqual(result["lines"], ["nvidia_rs: loaded"])

    def test_dmesg_env_replace_and_markdown_target_and_fences(self) -> None:
        seen_kwargs: dict[str, Any] = {}

        def fake_dmesg(cmd, **kwargs):
            seen_kwargs.update(kwargs)
            return subprocess.CompletedProcess(cmd, 0, stdout="nvidia_rs: ```boom```\n", stderr="")

        res = collector.collect_dmesg_excerpt(run_cmd=fake_dmesg)
        self.assertEqual(res["status"], "ok")
        self.assertEqual(seen_kwargs["env"]["LC_ALL"], "C")
        self.assertEqual(seen_kwargs["stdin"], subprocess.DEVNULL)
        self.assertEqual(seen_kwargs["errors"], "replace")

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            etc_root = _make_fake_etc(root)
            report = collector.collect_report(
                repo_root=root / "missing",
                kernel_release="6.99.0-target",
                kernel_output=root / "missing",
                sys_root=_make_fake_sys(root),
                firmware_root=root / "missing",
                etc_root=etc_root,
                usr_src_root=root / "absent",
                policy_roots=[("etc", etc_root)],
                lib_dirs=(),
                which=lambda _name: None,
                include_dmesg=True,
                run_cmd=fake_dmesg,
            )
        md = collector.format_markdown(report)
        self.assertIn("target `6.99.0-target`", md)
        self.assertIn("````text\nnvidia_rs: ```boom```\n````", md)

        report["dmesg"] = {"status": "disabled", "lines": []}
        self.assertNotIn("### Kernel log excerpt (dmesg)", collector.format_markdown(report))

        report["loaded_modules"] = {"visibility": "inaccessible", "modules": {}}
        md_inacc = collector.format_markdown(report)
        self.assertIn("`nvidia_rs` state unknown (`/sys/module` visibility: `inaccessible`)", md_inacc)
        self.assertNotIn("`nvidia_rs` not loaded", md_inacc)

        report["loaded_modules"] = {"visibility": "visible", "modules": {}}
        self.assertIn("`nvidia_rs` not loaded", collector.format_markdown(report))

    def test_report_distinguishes_missing_dmesg_from_permission_denied(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            etc_root = _make_fake_etc(root)
            sys_root = _make_fake_sys(root)
            for error, status in (
                (FileNotFoundError("missing"), "dmesg_missing"),
                (PermissionError("denied"), "permission_denied"),
            ):
                with self.subTest(status=status):
                    runner = mock.Mock(side_effect=[
                        subprocess.CompletedProcess(["git"], 128, stdout="", stderr=""),
                        error,
                    ])
                    report = collector.collect_report(
                        repo_root=root / "absent",
                        kernel_release="6.99.0-target",
                        kernel_output=root / "absent",
                        sys_root=sys_root,
                        firmware_root=root / "absent",
                        etc_root=etc_root,
                        usr_src_root=root / "absent",
                        policy_roots=[("etc", etc_root)],
                        lib_dirs=(),
                        which=lambda _name: None,
                        hostname="synthetic",
                        include_dmesg=True,
                        run_cmd=runner,
                    )

                    self.assertEqual(report["dmesg"], {"status": status, "lines": []})
                    self.assertEqual(report["preflight"]["target_kernel"], "6.99.0-target")
                    self.assertEqual(report["dkms"]["status"], "not_installed")
                    markdown = collector.format_markdown(report)
                    self.assertIn(f"No matching lines (status: `{status}`)", markdown)
                    self.assertIn("target `6.99.0-target`", markdown)
                    self.assertEqual(
                        [invocation.args[0][0] for invocation in runner.call_args_list],
                        ["git", "dmesg"],
                    )

    def test_collect_dkms_status_and_source_trees(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            usr_src = root / "usr_src"
            usr_src.mkdir()
            (usr_src / "nvdriver-0.4.1").mkdir()
            (usr_src / "nvdriver-0.4.0").mkdir()
            (usr_src / "nvdriver-link").symlink_to(usr_src / "nvdriver-0.4.0")
            (usr_src / "nvdriver-file").write_text("not-a-dir\n", encoding="utf-8")
            (usr_src / "linux-headers-6.12").mkdir()
            etc_root = root / "etc"
            etc_root.mkdir()

            # Missing dkms binary, but /usr/src/nvdriver-* dirs are still reported.
            missing = collector.collect_dkms_status(
                usr_src_root=usr_src,
                etc_root=etc_root,
                which=lambda _name: None,
            )
            self.assertEqual(missing["status"], "not_installed")
            self.assertEqual(missing["entries"], [])
            self.assertEqual(missing["source_trees"], ["nvdriver-0.4.0", "nvdriver-0.4.1"])
            self.assertEqual(missing["usr_src_visibility"], "visible")
            self.assertIsNone(missing["mixed_install_warning"])

            # Empty dkms output.
            empty = collector.collect_dkms_status(
                usr_src_root=root / "absent",
                etc_root=etc_root,
                which=lambda _name: "/usr/sbin/dkms",
                run_cmd=lambda cmd, **_k: subprocess.CompletedProcess(cmd, 0, stdout="\n  \n", stderr=""),
            )
            self.assertEqual(empty["status"], "empty")
            self.assertEqual(empty["usr_src_visibility"], "missing")
            self.assertEqual(empty["source_trees"], [])

            # Active entries with truncation and mixed install.sh systemd unit detection.
            units_dir = etc_root / "systemd/system"
            units_dir.mkdir(parents=True)
            (units_dir / "nvdriver-devnodes.service").write_text("[Unit]\n", encoding="utf-8")
            seen_kwargs: dict[str, Any] = {}

            def fake_dkms(cmd, **kwargs):
                seen_kwargs["cmd"] = cmd
                seen_kwargs.update(kwargs)
                return subprocess.CompletedProcess(
                    cmd,
                    0,
                    stdout="nvdriver/0.4.0, 6.12.0-myhost, x86_64: installed\n"
                           "nvdriver/0.4.1, 6.12.0-bob, x86_64: built\n",
                    stderr="",
                )

            active = collector.collect_dkms_status(
                usr_src_root=usr_src,
                etc_root=etc_root,
                which=lambda _name: "/usr/sbin/dkms",
                run_cmd=fake_dkms,
                max_entries=1,
            )
            self.assertEqual(seen_kwargs["cmd"], ["/usr/sbin/dkms", "status", "-m", "nvdriver"])
            self.assertEqual(seen_kwargs["env"]["LC_ALL"], "C")
            self.assertEqual(seen_kwargs["stdin"], subprocess.DEVNULL)
            self.assertEqual(seen_kwargs["errors"], "replace")
            self.assertEqual(seen_kwargs["timeout"], 5.0)
            self.assertEqual(active["status"], "ok")
            self.assertEqual(len(active["entries"]), 1)
            self.assertTrue(active["truncated"])
            self.assertEqual(active["install_sh_units"], ["nvdriver-devnodes.service"])
            self.assertIsNotNone(active["mixed_install_warning"])

            # Non-zero, timeout, and OSError paths fail closed with clear statuses.
            for side_effect, expected_status in (
                (subprocess.CompletedProcess(["dkms"], 1, stdout="", stderr="boom"), "error"),
                (subprocess.TimeoutExpired(["dkms"], 5.0), "timeout"),
                (PermissionError("denied"), "permission_denied"),
                (FileNotFoundError("gone"), "not_installed"),
                (OSError("io"), "unavailable"),
            ):
                with self.subTest(expected=expected_status):
                    if isinstance(side_effect, Exception):
                        def runner(_cmd, _err=side_effect, **_k):
                            raise _err
                    else:
                        def runner(_cmd, _res=side_effect, **_k):
                            return _res
                    res = collector.collect_dkms_status(
                        usr_src_root=root / "absent",
                        etc_root=etc_root,
                        which=lambda _name: "/usr/sbin/dkms",
                        run_cmd=runner,
                    )
                    self.assertEqual(res["status"], expected_status)
                    self.assertEqual(res["entries"], [])

            # Unreadable /usr/src reports inaccessible.
            with mock.patch.object(
                collector.preflight, "directory_entries", return_value=([], "inaccessible")
            ):
                inacc = collector.collect_dkms_status(
                    usr_src_root=usr_src,
                    etc_root=etc_root,
                    which=lambda _name: None,
                )
            self.assertEqual(inacc["usr_src_visibility"], "inaccessible")
            self.assertEqual(inacc["source_trees"], [])

            # Per-entry lstat failures on /usr/src must degrade usr_src_visibility instead of
            # reporting "visible" (e.g., directory readable without +x search permission).
            class _FakeEntry:
                def __init__(self, name: str, result: Any) -> None:
                    self.name = name
                    self._result = result

                def lstat(self) -> os.stat_result:
                    if isinstance(self._result, BaseException):
                        raise self._result
                    return self._result

            dir_stat = (usr_src / "nvdriver-0.4.0").lstat()
            for label, fake_entries, expected_trees, expected_vis in (
                (
                    "all_perm_denied",
                    [_FakeEntry("nvdriver-0.4.0", PermissionError("denied"))],
                    [],
                    "inaccessible",
                ),
                (
                    "partial_perm_denied",
                    [
                        _FakeEntry("nvdriver-0.4.0", dir_stat),
                        _FakeEntry("nvdriver-0.4.1", PermissionError("denied")),
                    ],
                    ["nvdriver-0.4.0"],
                    "inaccessible",
                ),
                (
                    "io_error",
                    [_FakeEntry("nvdriver-0.4.0", OSError("io"))],
                    [],
                    "unavailable",
                ),
                (
                    "missing_race",
                    [_FakeEntry("nvdriver-0.4.0", FileNotFoundError("gone"))],
                    [],
                    "visible",
                ),
            ):
                with self.subTest(usr_src_case=label), mock.patch.object(
                    collector.preflight, "directory_entries", return_value=(fake_entries, "visible")
                ):
                    res = collector.collect_dkms_status(
                        usr_src_root=usr_src,
                        etc_root=etc_root,
                        which=lambda _name: None,
                    )
                    self.assertEqual(res["source_trees"], expected_trees)
                    self.assertEqual(res["usr_src_visibility"], expected_vis)

            # Non-unit entries (directory, FIFO, empty mask file, symlinks incl. /dev/null)
            # must NOT trigger install_sh_units detection or mixed_install_warning.
            real_target = root / "real_unit.service"
            real_target.write_text("[Unit]\n", encoding="utf-8")
            for kind in ("dir", "fifo", "empty", "dangling", "dev_null", "symlink_to_file"):
                with self.subTest(unit_kind=kind), tempfile.TemporaryDirectory() as utd:
                    u_etc = Path(utd) / "etc"
                    u_dir = u_etc / "systemd/system"
                    u_dir.mkdir(parents=True)
                    marker = u_dir / "nvdriver-devnodes.service"
                    if kind == "dir":
                        marker.mkdir()
                    elif kind == "fifo":
                        os.mkfifo(marker)
                    elif kind == "empty":
                        marker.write_text("", encoding="utf-8")
                    elif kind == "dangling":
                        marker.symlink_to(Path(utd) / "missing")
                    elif kind == "dev_null":
                        marker.symlink_to("/dev/null")
                    elif kind == "symlink_to_file":
                        marker.symlink_to(real_target)
                    non_unit_res = collector.collect_dkms_status(
                        usr_src_root=root / "absent",
                        etc_root=u_etc,
                        which=lambda _name: "/usr/sbin/dkms",
                        run_cmd=fake_dkms,
                    )
                    self.assertEqual(non_unit_res["install_sh_units"], [])
                    self.assertEqual(non_unit_res["install_sh_units_visibility"], "missing")
                    self.assertIsNone(non_unit_res["mixed_install_warning"])

            # PermissionError on systemd/system lstat must NOT emit false-positive units or warning,
            # and records install_sh_units_visibility == "inaccessible".
            with mock.patch.object(Path, "lstat", side_effect=PermissionError("denied")):
                unsearchable = collector.collect_dkms_status(
                    usr_src_root=root / "absent",
                    etc_root=etc_root,
                    which=lambda _name: "/usr/sbin/dkms",
                    run_cmd=fake_dkms,
                )
            self.assertEqual(unsearchable["install_sh_units"], [])
            self.assertEqual(unsearchable["install_sh_units_visibility"], "inaccessible")
            self.assertIsNone(unsearchable["mixed_install_warning"])

            # Standard sbin fallback finds executable dkms when PATH lookup returns None.
            fake_sbin = root / "sbin/dkms"
            fake_sbin.parent.mkdir()
            fake_sbin.write_text("#!/bin/sh\n", encoding="utf-8")
            fake_sbin.chmod(0o755)
            sbin_res = collector.collect_dkms_status(
                usr_src_root=root / "absent",
                etc_root=etc_root,
                which=lambda _name: None,
                dkms_sbin_candidates=(fake_sbin,),
                run_cmd=fake_dkms,
            )
            self.assertEqual(sbin_res["status"], "ok")
            self.assertEqual(seen_kwargs["cmd"], [str(fake_sbin), "status", "-m", "nvdriver"])

            # PermissionError on first sbin candidate falls through cleanly to next candidate.
            denied_sbin = root / "denied/dkms"
            missing_sbin = root / "missing/dkms"
            not_dir_sbin = root / "not_dir/dkms"
            io_err_sbin = root / "io_err/dkms"
            real_stat = Path.stat

            def flaky_stat(self_path: Path, *args: Any, **kwargs: Any) -> os.stat_result:
                if self_path == denied_sbin:
                    raise PermissionError("denied")
                if self_path == missing_sbin:
                    raise FileNotFoundError("missing")
                if self_path == not_dir_sbin:
                    raise NotADirectoryError("not a directory")
                if self_path == io_err_sbin:
                    raise OSError("io")
                return real_stat(self_path, *args, **kwargs)

            with mock.patch.object(Path, "stat", flaky_stat):
                sbin_fallback = collector.collect_dkms_status(
                    usr_src_root=root / "absent",
                    etc_root=etc_root,
                    which=lambda _name: None,
                    dkms_sbin_candidates=(denied_sbin, fake_sbin),
                    run_cmd=fake_dkms,
                )
            self.assertEqual(sbin_fallback["status"], "ok")
            self.assertEqual(seen_kwargs["cmd"], [str(fake_sbin), "status", "-m", "nvdriver"])

            # All fallback candidates raising PermissionError reports permission_denied.
            with mock.patch.object(Path, "stat", flaky_stat):
                all_denied = collector.collect_dkms_status(
                    usr_src_root=root / "absent",
                    etc_root=etc_root,
                    which=lambda _name: None,
                    dkms_sbin_candidates=(denied_sbin,),
                    run_cmd=fake_dkms,
                )
            self.assertEqual(all_denied["status"], "permission_denied")

            # Missing/NotADirectoryError fallback candidates remain not_installed.
            with mock.patch.object(Path, "stat", flaky_stat):
                absent_res = collector.collect_dkms_status(
                    usr_src_root=root / "absent",
                    etc_root=etc_root,
                    which=lambda _name: None,
                    dkms_sbin_candidates=(missing_sbin, not_dir_sbin),
                    run_cmd=fake_dkms,
                )
            self.assertEqual(absent_res["status"], "not_installed")

            # Existing non-executable fallback candidate with no executable match reports permission_denied.
            non_exec_sbin = root / "non_exec/dkms"
            non_exec_sbin.parent.mkdir()
            non_exec_sbin.write_text("#!/bin/sh\n", encoding="utf-8")
            non_exec_sbin.chmod(0o644)
            non_exec_res = collector.collect_dkms_status(
                usr_src_root=root / "absent",
                etc_root=etc_root,
                which=lambda _name: None,
                dkms_sbin_candidates=(non_exec_sbin,),
                run_cmd=fake_dkms,
            )
            self.assertEqual(non_exec_res["status"], "permission_denied")

            # Non-permission OSError on fallback candidate reports unavailable.
            with mock.patch.object(Path, "stat", flaky_stat):
                io_err_res = collector.collect_dkms_status(
                    usr_src_root=root / "absent",
                    etc_root=etc_root,
                    which=lambda _name: None,
                    dkms_sbin_candidates=(io_err_sbin,),
                    run_cmd=fake_dkms,
                )
            self.assertEqual(io_err_res["status"], "unavailable")

            # Directory matching a fallback candidate path is skipped.
            dir_sbin = root / "dir_sbin/dkms"
            dir_sbin.mkdir(parents=True)
            dir_res = collector.collect_dkms_status(
                usr_src_root=root / "absent",
                etc_root=etc_root,
                which=lambda _name: None,
                dkms_sbin_candidates=(dir_sbin,),
                run_cmd=fake_dkms,
            )
            self.assertEqual(dir_res["status"], "not_installed")

            # max_entries=0 still flags mixed_install_warning and truncation notices for both lists.
            zero_cap = collector.collect_dkms_status(
                usr_src_root=usr_src,
                etc_root=etc_root,
                which=lambda _name: "/usr/sbin/dkms",
                run_cmd=fake_dkms,
                max_entries=0,
            )
            self.assertEqual(zero_cap["status"], "ok")
            self.assertEqual(zero_cap["entries"], [])
            self.assertTrue(zero_cap["truncated"])
            self.assertEqual(zero_cap["source_trees"], [])
            self.assertTrue(zero_cap["source_trees_truncated"])
            self.assertIsNotNone(zero_cap["mixed_install_warning"])

            # source_trees-only (dkms missing) still flags mixed_install_warning.
            src_only = collector.collect_dkms_status(
                usr_src_root=usr_src,
                etc_root=etc_root,
                which=lambda _name: None,
            )
            self.assertEqual(src_only["status"], "not_installed")
            self.assertEqual(src_only["install_sh_units_visibility"], "visible")
            self.assertIsNotNone(src_only["mixed_install_warning"])

            # source_trees-only with max_entries=0 still flags mixed_install_warning and truncation.
            src_only_zero = collector.collect_dkms_status(
                usr_src_root=usr_src,
                etc_root=etc_root,
                which=lambda _name: None,
                max_entries=0,
            )
            self.assertEqual(src_only_zero["status"], "not_installed")
            self.assertEqual(src_only_zero["source_trees"], [])
            self.assertTrue(src_only_zero["source_trees_truncated"])
            self.assertEqual(src_only_zero["install_sh_units"], ["nvdriver-devnodes.service"])
            self.assertIsNotNone(src_only_zero["mixed_install_warning"])

            # Diagnostic-only exit-0 stdout must NOT set status="ok" or trigger mixed_install_warning.
            diag_only = collector.collect_dkms_status(
                usr_src_root=root / "absent",
                etc_root=etc_root,
                which=lambda _name: "/usr/sbin/dkms",
                run_cmd=lambda cmd, **_k: subprocess.CompletedProcess(
                    cmd,
                    0,
                    stdout=(
                        "Warning: deprecated config\n"
                        "nvdriver: not found\n"
                        "nvdriver, something went wrong: permission denied\n"
                        "nvdriver-other/0.1.0: installed\n"
                    ),
                    stderr="",
                ),
            )
            self.assertEqual(diag_only["status"], "empty")
            self.assertEqual(diag_only["entries"], [])
            self.assertFalse(diag_only["truncated"])
            self.assertIsNone(diag_only["mixed_install_warning"])

            # Valid DKMS 2.x and 3.x added-only records are retained while warning lines are ignored.
            for label, stdout, expected_entry in (
                (
                    "dkms_2x",
                    "Warning: note\nnvdriver, 0.4.0, 6.12.0, x86_64: installed\n",
                    "nvdriver, 0.4.0, 6.12.0, x86_64: installed",
                ),
                (
                    "dkms_3x_added",
                    "nvdriver/0.4.0: added\n",
                    "nvdriver/0.4.0: added",
                ),
            ):
                with self.subTest(dkms_format=label):
                    parsed = collector.collect_dkms_status(
                        usr_src_root=root / "absent",
                        etc_root=etc_root,
                        which=lambda _name: "/usr/sbin/dkms",
                        run_cmd=lambda cmd, _out=stdout, **_k: subprocess.CompletedProcess(
                            cmd, 0, stdout=_out, stderr=""
                        ),
                    )
                    self.assertEqual(parsed["status"], "ok")
                    self.assertEqual(parsed["entries"], [expected_entry])
                    self.assertIsNotNone(parsed["mixed_install_warning"])

    def test_collect_report_preserves_other_results_after_dkms_timeout(self) -> None:
        dkms_cmd = ["/synthetic/dkms", "status", "-m", "nvdriver"]
        log_line = "nvidia_rs: synthetic probe complete"

        def fake_run(cmd, **kwargs):
            if cmd[0] == "git":
                return subprocess.CompletedProcess(cmd, 128, stdout="", stderr="")
            if cmd == dkms_cmd:
                raise subprocess.TimeoutExpired(cmd, kwargs["timeout"])
            self.assertEqual(cmd, ["dmesg", "--notime"])
            return subprocess.CompletedProcess(cmd, 0, stdout=log_line + "\n", stderr="")

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            missing = root / "missing"
            etc_root = _make_fake_etc(root)
            report = collector.collect_report(
                repo_root=missing,
                kernel_release="6.12.0-test",
                kernel_output=missing,
                sys_root=_make_fake_sys(root),
                firmware_root=missing,
                etc_root=etc_root,
                usr_src_root=missing,
                policy_roots=[("etc", etc_root)],
                lib_dirs=(),
                which=lambda name: dkms_cmd[0] if name == "dkms" else None,
                include_dmesg=True,
                redact=False,
                hostname="synthetic-host",
                run_cmd=fake_run,
            )

        self.assertEqual(report["dkms"]["status"], "timeout")
        self.assertEqual(report["os"]["id"], "fedora")
        self.assertEqual(report["dmesg"], {"status": "ok", "lines": [log_line]})
        markdown = collector.format_markdown(report)
        self.assertIn("`dkms`: status `timeout`", markdown)
        self.assertIn(log_line, markdown)

    def test_dkms_redaction_and_markdown_rendering(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            usr_src = root / "usr_src"
            usr_src.mkdir()
            (usr_src / "nvdriver-0.4.0-visible").mkdir()
            etc_root = _make_fake_etc(root)
            units_dir = etc_root / "systemd/system"
            units_dir.mkdir(parents=True)
            (units_dir / "nvdriver-tune.service").write_text("[Unit]\n", encoding="utf-8")

            report = collector.collect_report(
                repo_root=root / "missing",
                kernel_release="6.12.0-test",
                kernel_output=root / "missing",
                sys_root=_make_fake_sys(root),
                firmware_root=root / "missing",
                etc_root=etc_root,
                usr_src_root=usr_src,
                policy_roots=[("etc", etc_root)],
                lib_dirs=(),
                which=lambda name: "/usr/sbin/dkms" if name == "dkms" else None,
                hostname="visible",
                run_cmd=lambda cmd, **_k: subprocess.CompletedProcess(
                    cmd,
                    0,
                    stdout="nvdriver/0.4.0, 6.12.0-visible-alice, x86_64: ```installed``` 10.0.0.5\n",
                    stderr="",
                ),
            )

        dkms = report["dkms"]
        self.assertEqual(dkms["usr_src_visibility"], "visible")
        self.assertEqual(dkms["status"], "ok")
        self.assertNotIn("10.0.0.5", dkms["entries"][0])
        self.assertIn("<IP>", dkms["entries"][0])
        self.assertIn("<HOST>", dkms["entries"][0])

        md = collector.format_markdown(report)
        self.assertIn("### DKMS status", md)
        self.assertIn("````text\nnvdriver/0.4.0,", md)
        self.assertEqual(dkms["source_trees"], ["nvdriver-0.4.0-<HOST>"])
        self.assertIn("`/usr/src`: `nvdriver-0.4.0-<HOST>`", md)
        self.assertIn("**Warning:** DKMS artifacts and install.sh systemd units are both present", md)
        self.assertNotIn("`install.sh` units: visibility", md)

        # Colliding short hostnames must not corrupt static DKMS structured fields.
        for colliding in ("dkms", "nvdriver", "tune", "ok"):
            with self.subTest(hostname=colliding):
                red = collector._redact_obj({"dkms": {
                    "status": "ok",
                    "entries": [],
                    "truncated": True,
                    "source_trees": [],
                    "usr_src_visibility": "visible",
                    "source_trees_truncated": True,
                    "install_sh_units": ["nvdriver-tune.service"],
                    "install_sh_units_visibility": "visible",
                    "mixed_install_warning": (
                        "DKMS artifacts and install.sh systemd units are both present; "
                        "check for a mixed DKMS and install.sh install."
                    ),
                }}, hostname=colliding, users=())
                self.assertEqual(red["dkms"]["status"], "ok")
                self.assertEqual(red["dkms"]["install_sh_units"], ["nvdriver-tune.service"])
                self.assertEqual(red["dkms"]["install_sh_units_visibility"], "visible")
                self.assertEqual(
                    red["dkms"]["mixed_install_warning"],
                    "DKMS artifacts and install.sh systemd units are both present; "
                    "check for a mixed DKMS and install.sh install.",
                )

        # Remaining Markdown branches: empty, truncated with empty entries, backticked/newline source_trees.
        report["dkms"] = {
            "status": "empty",
            "entries": [],
            "truncated": False,
            "source_trees": ["nvdriver-0.4.0`weird\n## injected"],
            "source_trees_truncated": True,
            "usr_src_visibility": "visible",
            "install_sh_units": [],
            "install_sh_units_visibility": "missing",
            "mixed_install_warning": None,
        }
        md_empty = collector.format_markdown(report)
        self.assertIn("`dkms`: no `nvdriver` entries registered", md_empty)
        self.assertIn("``nvdriver-0.4.0`weird ## injected`` _(truncated)_", md_empty)
        self.assertNotIn("`install.sh` units: visibility", md_empty)

        report["dkms"] = {
            "status": "permission_denied",
            "entries": [],
            "truncated": False,
            "source_trees": [],
            "source_trees_truncated": False,
            "usr_src_visibility": "visible",
            "install_sh_units": [],
            "install_sh_units_visibility": "inaccessible",
            "mixed_install_warning": None,
        }
        md_perm = collector.format_markdown(report)
        self.assertIn("- `dkms`: status `permission_denied`", md_perm)
        self.assertIn("- `install.sh` units: visibility `inaccessible`", md_perm)

        report["dkms"] = {
            "status": "ok",
            "entries": [],
            "truncated": True,
            "source_trees": [],
            "source_trees_truncated": True,
            "usr_src_visibility": "visible",
            "install_sh_units": [],
            "install_sh_units_visibility": "missing",
            "mixed_install_warning": None,
        }
        md_trunc = collector.format_markdown(report)
        self.assertIn("- _(output truncated)_", md_trunc)
        self.assertIn("- `/usr/src`: _(truncated)_", md_trunc)

        report["dkms"] = {
            "status": "not_installed",
            "entries": [],
            "truncated": False,
            "source_trees": [],
            "usr_src_visibility": "inaccessible",
            "install_sh_units": [],
            "mixed_install_warning": None,
        }
        md_none = collector.format_markdown(report)
        self.assertIn("`dkms`: not installed", md_none)
        self.assertIn("`/usr/src`: visibility `inaccessible`", md_none)

        report["dkms"] = {
            "status": "not_installed",
            "entries": [],
            "truncated": False,
            "source_trees": ["nvdriver-0.4.0"],
            "source_trees_truncated": False,
            "usr_src_visibility": "inaccessible",
            "install_sh_units": [],
            "install_sh_units_visibility": "missing",
            "mixed_install_warning": None,
        }
        md_partial = collector.format_markdown(report)
        self.assertIn("- `/usr/src`: `nvdriver-0.4.0` _(visibility `inaccessible`)_", md_partial)

        report["dkms"] = {
            "status": "not_installed",
            "entries": [],
            "truncated": False,
            "source_trees": [],
            "source_trees_truncated": True,
            "usr_src_visibility": "unavailable",
            "install_sh_units": [],
            "install_sh_units_visibility": "missing",
            "mixed_install_warning": None,
        }
        md_trunc_vis = collector.format_markdown(report)
        self.assertIn("- `/usr/src`: _(truncated)_ _(visibility `unavailable`)_", md_trunc_vis)


if __name__ == "__main__":
    unittest.main()
