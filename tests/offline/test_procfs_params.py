"""/proc/driver/nvidia/params, warnings/README and patches/README text against goldens.

Compiles tests/procfs-params/fixture.c, which renders kernel-open/nvidia/procfs_params.h on the host.
params-stock-580.golden is stock 580.196.07's params with default options [O], params-stock-615.golden stock
615.71.09's [O] (RTX 4090 desktop, nvdiag 39). params-stock-620.golden is derived from 615's with the two table
changes of 620.85.02's nv-reg.h (EnableUserNUMAManagement renamed EnableNUMA, EnablePCIeErrorRecovery = 1 added
after EnablePCIERelaxedOrderingMode), which 621.73.03 keeps [D]. With nvdriver's options set to the same meaning,
nvdriver's text may differ from each only in ModifyDeviceFiles (procfs_params.h).
"""
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
GOLD = ROOT / "tests/procfs-params"
BIND_HOST_PATHS = re.compile(r"/run/\.containerenv|/\.dockerenv|/(?:dev|sys|proc)/")
SUBPROCESS_TIMEOUT = 60


@unittest.skipUnless(shutil.which("cc"), "requires cc")
class ProcfsParams(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._tmp = tempfile.TemporaryDirectory()
        cls.fixture = Path(cls._tmp.name) / "fixture"
        subprocess.run(
            ["cc", "-std=c11", "-Wall", "-Wextra", "-Werror",
             str(GOLD / "fixture.c"), "-o", str(cls.fixture)],
            check=True,
            timeout=SUBPROCESS_TIMEOUT,
        )

    @classmethod
    def tearDownClass(cls):
        cls._tmp.cleanup()

    def render(self, *args):
        return subprocess.run(
            [str(self.fixture), *args],
            check=True,
            capture_output=True,
            text=True,
            timeout=SUBPROCESS_TIMEOUT,
        ).stdout

    def golden(self, name):
        return (GOLD / name).read_text()

    def test_params_with_nvdriver_defaults(self):
        self.assertEqual(self.render("default"), self.golden("params-default.golden"))

    def test_params_follow_nvdriver_options(self):
        self.assertEqual(self.render("options"), self.golden("params-options.golden"))

    def test_params_match_stock_except_modify_device_files(self):
        stock = self.golden("params-stock-580.golden").splitlines()
        ours = self.render("stock-options").splitlines()
        self.assertIn("ModifyDeviceFiles: 1", stock)
        self.assertIn("ModifyDeviceFiles: 0", ours)
        keep = lambda lines: [l for l in lines if not l.startswith("ModifyDeviceFiles: ")]
        self.assertEqual(keep(ours), keep(stock))
        # 35 nv_parms DWORDs, then the 7 string parameters
        self.assertEqual(len(ours), 42)

    def test_params_follow_the_driver_profile(self):
        keep = lambda lines: [l for l in lines if not l.startswith("ModifyDeviceFiles: ")]
        for profile, gold, dwords in (("615", "params-stock-615.golden", 39), ("620", "params-stock-620.golden", 40),
                                      ("621", "params-stock-620.golden", 40)):
            with self.subTest(profile=profile):
                stock = self.golden(gold).splitlines()
                ours = self.render(f"stock-options-{profile}").splitlines()
                self.assertIn("ModifyDeviceFiles: 1", stock)
                self.assertIn("ModifyDeviceFiles: 0", ours)
                self.assertEqual(keep(ours), keep(stock))
                # the nv_parms DWORDs, then 8 string parameters (RegistryBinaryFilePerDevice is new in 615)
                self.assertEqual(len(ours), dwords + 8)

    def test_readmes(self):
        self.assertEqual(self.render("warnings-readme"), self.golden("warnings-README.golden"))
        self.assertEqual(self.render("patches-readme"), self.golden("patches-README.golden"))

    def test_device_file_params_and_initial_devnode_mode(self):
        out = self.render("device-file-options").splitlines()
        self.assertIn("DeviceFileUID: 1000", out)
        self.assertIn("DeviceFileGID: 44", out)
        # 07660 masked to rw bits (0660 = 432 decimal)
        self.assertIn("DeviceFileMode: 432", out)

        zero_out = self.render("device-file-zero").splitlines()
        self.assertIn("DeviceFileUID: 0", zero_out)
        self.assertIn("DeviceFileGID: 0", zero_out)
        self.assertIn("DeviceFileMode: 0", zero_out)

        cases = [
            ("0666", "0", "0", "0666"),
            ("0", "0", "0", "0600"),
            ("0111", "0", "0", "0600"),
            ("0400", "0", "0", "0400"),
            ("0600", "0", "0", "0600"),
            ("0660", "0", "0", "0660"),
            ("07777", "0", "0", "0666"),
            ("0666", "0", "44", "0600"),
            ("0666", "1000", "0", "0600"),
            ("0660", "1000", "44", "0600"),
        ]
        for cfg, uid, gid, expected in cases:
            got = self.render("devnode-mode", cfg, uid, gid).strip()
            self.assertEqual(got, expected, f"mode={cfg} uid={uid} gid={gid}")

        rmapi_src = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text(encoding="utf-8")
        uvm_src = (ROOT / "kernel-open/nvidia/uvm_node.c").read_text(encoding="utf-8")
        modeset_src = (ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c").read_text(encoding="utf-8")
        self.assertIn("*mode = nv_rs_device_file_initial_mode();", rmapi_src)
        self.assertIn("node->misc.mode = nv_rs_device_file_initial_mode();", rmapi_src)
        self.assertIn("nv_rs_rmapi_device.mode = nv_rs_device_file_initial_mode();", rmapi_src)
        self.assertIn("EXPORT_SYMBOL_GPL(nv_rs_device_file_initial_mode);", rmapi_src)
        self.assertIn("nv_rs_uvm_device.mode = nv_rs_device_file_initial_mode();", uvm_src)
        self.assertIn("nv_rs_modeset_misc.mode = devnode_mode;", modeset_src)
        self.assertIn("nv_rs_modeset_compat_misc.mode = devnode_mode;", modeset_src)
        self.assertNotIn(".mode = 0666", rmapi_src)
        self.assertNotIn(".mode = 0666", uvm_src)
        self.assertNotIn(".mode  = 0666", modeset_src)

    def _run_bind_dev_nodes(self, params_text, chown_status=0, extra_args=()):
        bash = shutil.which("bash")
        if bash is None or not Path("/dev/null").is_char_device():
            self.skipTest("bash or /dev/null char device not available")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            for name in ("dev", "sys/module/nvidia_rs", "proc/driver/nvidia", "bin"):
                (root / name).mkdir(parents=True)
            (root / "dev/nvidia-rs-rmapi-ctl").write_text("")
            (root / "dev/nvidia-rs-rmapi-gpu0").write_text("")
            (root / "dev/nvidia-rs-uvm").write_text("")
            (root / "dev/nvidia0").write_text("")
            (root / "proc/devices").write_text(
                "Character devices:\n195 nvidia-ctl\n195 nvidia-gpu\nBlock devices:\n"
            )
            if params_text is not None:
                (root / "proc/driver/nvidia/params").write_text(params_text)
            source = (ROOT / "tools/bind_dev_nodes.sh").read_text(encoding="utf-8")
            # Rewrite fixed host paths in one pass so temporary roots containing /proc/ or /sys/ are safe.
            source = BIND_HOST_PATHS.sub(lambda m: f"{root}{m.group(0)}", source)
            # Regular files stand in for char devices so pre-existing non-symlink nodes are exercised.
            source = source.replace(" -c ", " -f ")
            script = root / "bind_dev_nodes.sh"
            script.write_text(source, encoding="utf-8")
            log = root / "commands.log"
            for name in ("mknod", "chmod", "chown", "mountpoint", "mount", "umount", "rm", "mkdir", "touch"):
                cmd = root / "bin" / name
                if name == "mountpoint":
                    status = 1
                elif name == "chown":
                    status = chown_status
                else:
                    status = 0
                cmd.write_text(
                    '#!/bin/sh\n'
                    'printf "%s\\n" "${0##*/} $*" >> "$NODE_COMMAND_LOG"\n'
                    f'exit {status}\n',
                    encoding="utf-8",
                )
                cmd.chmod(0o755)
            stat_cmd = root / "bin/stat"
            stat_cmd.write_text(
                '#!/bin/sh\n'
                'case "$*" in\n'
                '  *"/dev/nvidia0"*) echo "c3:0" ;;\n'
                '  *"/dev/nvidia-rs-uvm"*) echo "a:7c" ;;\n'
                '  *) exit 1 ;;\n'
                'esac\n',
                encoding="utf-8",
            )
            stat_cmd.chmod(0o755)
            for name in ("grep", "awk"):
                real = shutil.which(name)
                if real is None:
                    self.skipTest(f"{name} not available")
                (root / "bin" / name).symlink_to(real)
            env = {
                "PATH": str(root / "bin"),
                "NODE_COMMAND_LOG": str(log),
            }
            proc = subprocess.run(
                [bash, str(script), "--bind", *extra_args],
                env=env,
                capture_output=True,
                text=True,
                check=False,
                timeout=5,
            )
            lines = log.read_text(encoding="utf-8").splitlines() if log.exists() else []
            return proc, lines, root

    def test_bind_dev_nodes_applies_configured_policy_to_new_nodes_and_preserves_existing(self):
        proc, lines, root = self._run_bind_dev_nodes(
            "ModifyDeviceFiles: 0\nDeviceFileUID: 1000\nDeviceFileGID: 44\nDeviceFileMode: 432\n"
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        ctl = f"{root}/dev/nvidiactl"
        gpu0 = f"{root}/dev/nvidia0"
        self.assertIn(f"mknod -m 0000 {ctl} c 195 255", lines)
        self.assertNotIn(f"mknod -m 666 {ctl} c 195 255", lines)
        self.assertIn(f"chown --no-dereference 1000:44 {ctl}", lines)
        self.assertIn(f"chmod 0660 {ctl}", lines)
        # Pre-existing matching /dev/nvidia0 is left untouched so udev/admin permissions are never clobbered.
        self.assertFalse(any(gpu0 in line for line in lines), lines)

    def test_bind_dev_nodes_fails_closed_on_malformed_or_sentinel_params(self):
        for bad in (
            "DeviceFileUID: 1000\nDeviceFileGID: 44\n",
            "DeviceFileUID: 4294967296\nDeviceFileGID: 0\nDeviceFileMode: 438\n",
            "DeviceFileUID: 4294967295\nDeviceFileGID: 0\nDeviceFileMode: 432\n",
            "DeviceFileUID: 0\nDeviceFileGID: 4294967295\nDeviceFileMode: 432\n",
        ):
            with self.subTest(bad=bad.strip()):
                proc, lines, _ = self._run_bind_dev_nodes(bad)
                self.assertNotEqual(proc.returncode, 0)
                self.assertEqual(lines, [])

    def test_bind_dev_nodes_selective_uvm_not_blocked_by_invalid_params(self):
        proc, lines, root = self._run_bind_dev_nodes(
            "DeviceFileUID: broken\n",
            extra_args=("--only", "nvidia-uvm"),
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn(f"mount --bind {root}/dev/nvidia-rs-uvm {root}/dev/nvidia-uvm", lines)

    def test_bind_dev_nodes_selective_mode_continues_after_major195_policy_failure(self):
        proc, lines, root = self._run_bind_dev_nodes(
            "DeviceFileUID: 1000\nDeviceFileGID: 44\nDeviceFileMode: 432\n",
            chown_status=1,
            extra_args=("--only", "nvidiactl", "nvidia-uvm"),
        )
        self.assertNotEqual(proc.returncode, 0)
        ctl = f"{root}/dev/nvidiactl"
        self.assertIn(f"chown --no-dereference 1000:44 {ctl}", lines)
        self.assertNotIn(f"chmod 0660 {ctl}", lines)
        self.assertIn(f"rm -f {ctl}", lines)
        # Remaining selected alias still gets bound in --only mode.
        self.assertIn(f"mount --bind {root}/dev/nvidia-rs-uvm {root}/dev/nvidia-uvm", lines)

    def test_bind_dev_nodes_fails_closed_when_params_absent(self):
        proc, lines, root = self._run_bind_dev_nodes(None)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        ctl = f"{root}/dev/nvidiactl"
        gpu0 = f"{root}/dev/nvidia0"
        # Newly created node falls back to root-only 0600, never 0666.
        self.assertIn(f"mknod -m 0000 {ctl} c 195 255", lines)
        self.assertIn(f"chown --no-dereference 0:0 {ctl}", lines)
        self.assertIn(f"chmod 0600 {ctl}", lines)
        self.assertNotIn(f"chmod 0666 {ctl}", lines)
        self.assertIn("0:0/0600", proc.stderr)
        # Pre-existing node is left untouched when params are absent.
        self.assertFalse(any(gpu0 in line for line in lines), lines)

    def test_bind_dev_nodes_preserves_existing_nodes_for_udev_zero_and_default_mode(self):
        for params, expected_ctl_mode in (
            ("DeviceFileUID: 0\nDeviceFileGID: 0\nDeviceFileMode: 0\n", "0600"),
            ("DeviceFileUID: 0\nDeviceFileGID: 0\nDeviceFileMode: 438\n", "0666"),
        ):
            with self.subTest(expected_ctl_mode=expected_ctl_mode):
                proc, lines, root = self._run_bind_dev_nodes(params)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                ctl = f"{root}/dev/nvidiactl"
                gpu0 = f"{root}/dev/nvidia0"
                self.assertIn(f"chmod {expected_ctl_mode} {ctl}", lines)
                self.assertFalse(any(gpu0 in line for line in lines), lines)

    def test_bind_dev_nodes_cleans_up_new_node_when_chown_fails(self):
        proc, lines, root = self._run_bind_dev_nodes(
            "DeviceFileUID: 1000\nDeviceFileGID: 44\nDeviceFileMode: 432\n",
            chown_status=1,
        )
        self.assertNotEqual(proc.returncode, 0)
        ctl = f"{root}/dev/nvidiactl"
        self.assertIn(f"mknod -m 0000 {ctl} c 195 255", lines)
        self.assertIn(f"chown --no-dereference 1000:44 {ctl}", lines)
        self.assertNotIn(f"chmod 0660 {ctl}", lines)
        self.assertEqual(lines[-1], f"rm -f {ctl}")


if __name__ == "__main__":
    unittest.main()
