#!/usr/bin/env python3
"""Offline and user-namespace tests for tools/rmapi_namespace_launcher.py (#3827)."""

import ctypes
import dataclasses
import importlib.util
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
LAUNCHER_PATH = ROOT / "tools" / "rmapi_namespace_launcher.py"
SUBPROCESS_TIMEOUT = 30


def _load_launcher():
    spec = importlib.util.spec_from_file_location("rmapi_namespace_launcher", LAUNCHER_PATH)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


launcher = _load_launcher()


def _sample_facts():
    rust = launcher.NodeInfo(True, True, 10, 120, 0o600, 0, 0)
    generic = {
        "/dev/" + name: launcher.NodeInfo(True, True, 1, 3, 0o666, 0, 0)
        for name in launcher.GENERIC_NODES
    }
    return launcher.HostFacts(
        nodes={
            launcher.DEFAULT_CTL_NODE: rust,
            "/dev/rs-gpu0": rust,
            launcher.DEFAULT_UVM_NODE: launcher.NodeInfo(False),
            launcher.DEFAULT_MODESET_NODE: launcher.NodeInfo(False),
            **generic,
        },
        params_text="RmLogonRC: 1\nModifyDeviceFiles: 1\nDeviceFileMode: 438\n",
        proc_driver_nvidia_exists=False,
        proc_driver_entries=["rtc"],
        module_initstate={"nvidia": None, "nvidia_uvm": None},
        sys_module_entries=["kernel", "drm"],
        chrdev_majors={"misc": 10},
        rust_uvm_rdev=None,
        modprobe_exists=True,
        strace_path="/usr/bin/strace",
        env={},
    )


def _sample_config(workdir: str, *, auto_workdir: bool = False, user=None):
    return launcher.Config(
        ctl_node=launcher.DEFAULT_CTL_NODE,
        gpu_nodes={0: "/dev/rs-gpu0"},
        uvm_node=launcher.DEFAULT_UVM_NODE,
        modeset_node=launcher.DEFAULT_MODESET_NODE,
        bdfs={0: "0000:01:00.0"},
        workdir=workdir,
        user=user,
        strace_out=None,
        command=["/bin/true"],
        auto_workdir=auto_workdir,
    )


class RmapiNamespaceLauncherTests(unittest.TestCase):
    def test_auto_workdir_plan_stages_in_tmpfs_and_cleans_before_drop_and_exec(self) -> None:
        work = "/tmp/rmapi-ns-plan-test"
        plan = launcher.build_plan(
            _sample_config(work, auto_workdir=True, user=(1000, 1000)),
            _sample_facts(),
        )
        mounts = [s.detail for s in plan.steps if s.kind == "mount" and s.status == launcher.PLANNED]
        self.assertEqual(mounts[0]["target"], "/")
        self.assertEqual(mounts[1]["target"], work)
        self.assertEqual(mounts[1]["fstype"], "tmpfs")
        self.assertEqual(mounts[1]["flags"], ["nosuid", "nodev", "noexec"])
        self.assertEqual(mounts[-1]["target"], "/dev")

        kinds = [s.kind for s in plan.steps]
        cleanup_idx = kinds.index("cleanup_workdir")
        self.assertGreater(cleanup_idx, kinds.index("verify_dev"))
        self.assertLess(cleanup_idx, kinds.index("environment"))
        self.assertLess(cleanup_idx, kinds.index("drop_privileges"))
        self.assertLess(cleanup_idx, kinds.index("exec"))
        self.assertEqual(plan.steps[cleanup_idx].detail, {"path": work})

    def test_explicit_workdir_plan_stays_caller_managed(self) -> None:
        work = "/tmp/rmapi-ns-explicit-test"
        plan = launcher.build_plan(_sample_config(work, auto_workdir=False), _sample_facts())
        mounts = [s.detail for s in plan.steps if s.kind == "mount" and s.status == launcher.PLANNED]
        self.assertFalse(any(m["target"] == work for m in mounts))
        self.assertFalse(any(s.kind == "cleanup_workdir" for s in plan.steps))

    def test_make_config_does_not_leak_workdir_on_validation_error(self) -> None:
        parser = launcher.build_parser()
        with tempfile.TemporaryDirectory() as tmp:
            with (
                mock.patch.dict(os.environ, {"TMPDIR": tmp}),
                mock.patch.object(launcher.tempfile, "tempdir", None),
            ):
                args = parser.parse_args(
                    ["--allow-no-gpu", "--user", "not-a-uid", "--", "/bin/true"]
                )
                args.command = args.command[1:]
                with self.assertRaises(launcher.LauncherError):
                    launcher.make_config(args)
                self.assertEqual(os.listdir(tmp), [])

        with (
            mock.patch.object(launcher.tempfile, "gettempdir", return_value="/dev"),
            mock.patch.object(launcher.tempfile, "mkdtemp") as mock_mkdtemp,
        ):
            args = parser.parse_args(["--allow-no-gpu", "--", "/bin/true"])
            args.command = args.command[1:]
            with self.assertRaises(launcher.LauncherError):
                launcher.make_config(args)
            mock_mkdtemp.assert_not_called()

    def test_do_cleanup_workdir_enforces_guards(self) -> None:
        work = "/tmp/rmapi-ns-guard-test"
        plan = launcher.Plan(workdir=work, steps=[], problems=[], warnings=[])
        ex = launcher.Executor(plan)
        with self.assertRaises(launcher.LauncherError):
            ex.do_cleanup_workdir({"path": work})

        ex.in_private_namespace = True
        with self.assertRaises(launcher.LauncherError):
            ex.do_cleanup_workdir({"path": "/tmp/other"})
        with self.assertRaises(launcher.LauncherError):
            ex.do_cleanup_workdir({"path": work + "/sub/.."})
        with self.assertRaises(launcher.LauncherError):
            ex.do_cleanup_workdir({"path": work})

    def test_run_real_cleans_auto_workdir_on_plan_problems_and_keeps_explicit_workdir(self) -> None:
        missing_facts = dataclasses.replace(
            _sample_facts(),
            nodes={
                **_sample_facts().nodes,
                launcher.DEFAULT_CTL_NODE: launcher.NodeInfo(False),
            },
        )
        with tempfile.TemporaryDirectory() as tmp:
            auto_dir = os.path.realpath(tempfile.mkdtemp(prefix="rmapi-ns-", dir=tmp))
            with mock.patch.object(launcher, "gather_host_facts", return_value=missing_facts):
                with self.assertRaises(launcher.LauncherError):
                    launcher.run_real(_sample_config(auto_dir, auto_workdir=True))
            self.assertFalse(os.path.exists(auto_dir))

            explicit_dir = os.path.realpath(tempfile.mkdtemp(prefix="explicit-", dir=tmp))
            with mock.patch.object(launcher, "gather_host_facts", return_value=missing_facts):
                with self.assertRaises(launcher.LauncherError):
                    launcher.run_real(_sample_config(explicit_dir, auto_workdir=False))
            self.assertTrue(os.path.isdir(explicit_dir))

    def test_run_real_detaches_and_removes_auto_workdir_when_executor_fails_midway(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            auto_dir = os.path.realpath(tempfile.mkdtemp(prefix="rmapi-ns-", dir=tmp))
            umount_calls = []

            class FakeLibc:
                def umount2(self, path: bytes, flags: ctypes.c_int) -> int:
                    umount_calls.append((path.decode(), flags.value))
                    return 0

            def fake_run(self_exec) -> None:
                self_exec.libc = FakeLibc()
                self_exec.workdir_tmpfs_mounted = True
                raise launcher.LauncherError("simulated failure mid-staging")

            with (
                mock.patch.object(launcher, "gather_host_facts", return_value=_sample_facts()),
                mock.patch.object(launcher.Executor, "run", fake_run),
            ):
                with self.assertRaisesRegex(launcher.LauncherError, "simulated failure mid-staging"):
                    launcher.run_real(_sample_config(auto_dir, auto_workdir=True))

            self.assertEqual(umount_calls, [(auto_dir, launcher.MNT_DETACH)])
            self.assertFalse(os.path.exists(auto_dir))

    def test_live_user_namespace_auto_workdir_reclaims_directory_and_preserves_mounts(self) -> None:
        unshare = shutil.which("unshare")
        if not unshare:
            self.skipTest("requires unshare")
        probe = subprocess.run(
            [unshare, "-Ur", "-m", "/bin/true"],
            check=False,
            capture_output=True,
            text=True,
            timeout=SUBPROCESS_TIMEOUT,
        )
        if probe.returncode != 0:
            self.skipTest(f"unprivileged user+mount namespaces unavailable: {probe.stderr.strip()}")

        script = r"""
import importlib.util, os, sys, tempfile
from pathlib import Path

spec = importlib.util.spec_from_file_location("rmapi_namespace_launcher", sys.argv[1])
m = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = m
spec.loader.exec_module(m)

tmp_root = Path(sys.argv[2])
target_root = Path(sys.argv[3])
dest_dev = target_root / "dev"
dest_cover = target_root / "sys_module"
dest_mask = target_root / "modprobe"
dest_dev.mkdir()
dest_cover.mkdir()
(dest_cover / "existing_mod").mkdir()
(dest_cover / "existing_mod" / "initstate").write_text("live\n")
dest_mask.write_text("orig-modprobe")
dest_mask.chmod(0o755)

# Allow our temporary mount targets in check_mount_target for this sandboxed test.
m.FINAL_MOUNT_TARGETS = frozenset({str(dest_dev), str(dest_cover), str(dest_mask)})

# 1. Happy path: private tmpfs on auto_workdir, move/bind mounts, then do_cleanup_workdir.
workdir = os.path.realpath(tempfile.mkdtemp(prefix="rmapi-ns-", dir=str(tmp_root)))
stage_dev = os.path.join(workdir, "dev")
cover = os.path.join(workdir, "sys-module")
mask = os.path.join(workdir, "nvidia-modprobe-mask")
staging, final_cover = m._cover_steps(str(dest_cover), cover, ["existing_mod"], ["nvidia"])
steps = [
    m._mount("private root", None, "/", None, ["rec", "private"]),
    m._mount("workdir tmpfs", "tmpfs", workdir, "tmpfs", ["nosuid", "nodev", "noexec"], "mode=0755,size=4096k"),
    m._mkdir(stage_dev),
    m._mount("dev tmpfs", "tmpfs", stage_dev, "tmpfs", ["nosuid", "nodev", "noexec"], "mode=0755,size=1024k"),
    m._file(os.path.join(stage_dev, "sentinel"), "ok\n", 0o444, "sentinel"),
    m._mount("ro dev", None, stage_dev, None, ["remount", "bind", "rdonly", "nosuid", "nodev", "noexec"]),
    *staging,
    m._mkdir(os.path.join(cover, "nvidia")),
    m._file(os.path.join(cover, "nvidia", "initstate"), "live\n", 0o444, "initstate"),
    m._file(mask, "", 0o644, "mask"),
    final_cover,
    m._mount("mask modprobe", mask, str(dest_mask), None, ["bind"]),
    m._mount("move dev", stage_dev, str(dest_dev), None, ["move"]),
    m.Step("cleanup_workdir", "cleanup", detail={"path": workdir}),
]
plan = m.Plan(workdir=workdir, steps=steps, problems=[], warnings=[])
ex = m.Executor(plan)
ex.in_private_namespace = True
ex.run()

def require(cond, msg):
    if not cond:
        raise AssertionError(msg)

require(not os.path.exists(workdir), f"workdir leaked: {workdir}")
require(os.listdir(tmp_root) == [], f"TMPDIR not empty: {os.listdir(tmp_root)}")
require((dest_dev / "sentinel").read_text() == "ok\n", "dev sentinel mismatch")
require((dest_cover / "nvidia" / "initstate").read_text() == "live\n", "staged nvidia initstate mismatch")
require((dest_cover / "existing_mod" / "initstate").read_text() == "live\n", "host existing_mod initstate mismatch")
require(dest_mask.read_text() == "", "modprobe mask content mismatch")
require((dest_mask.stat().st_mode & 0o111) == 0, "modprobe mask remained executable")

# 2. Failure path: abort after mounting tmpfs + nested mount under workdir -> cleanup removes all.
workdir2 = os.path.realpath(tempfile.mkdtemp(prefix="rmapi-ns-", dir=str(tmp_root)))
stage_dev2 = os.path.join(workdir2, "dev")
plan2 = m.Plan(
    workdir=workdir2,
    steps=[
        m._mount("workdir tmpfs", "tmpfs", workdir2, "tmpfs", ["nosuid", "nodev", "noexec"], "mode=0755,size=4096k"),
        m._mkdir(stage_dev2),
        m._mount("dev tmpfs", "tmpfs", stage_dev2, "tmpfs", ["nosuid", "nodev", "noexec"], "mode=0755,size=1024k"),
    ],
    problems=[],
    warnings=[],
)
ex2 = m.Executor(plan2)
ex2.in_private_namespace = True
ex2.run()
m._cleanup_auto_workdir(workdir2, ex2)
require(not os.path.exists(workdir2), f"workdir2 leaked: {workdir2}")
require(os.listdir(tmp_root) == [], f"TMPDIR not empty after error cleanup: {os.listdir(tmp_root)}")
print("LIVE_NS_OK")
"""
        with tempfile.TemporaryDirectory() as tmp_root, tempfile.TemporaryDirectory() as target_root:
            res = subprocess.run(
                [unshare, "-Ur", "-m", sys.executable, "-c", script, str(LAUNCHER_PATH), tmp_root, target_root],
                check=True,
                capture_output=True,
                text=True,
                timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(res.stdout.strip(), "LIVE_NS_OK")
            self.assertEqual(os.listdir(tmp_root), [])


if __name__ == "__main__":
    unittest.main()
