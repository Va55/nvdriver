"""Offline unit tests for DMA-retention sysfs, policy, workspace, journal, and lock helpers."""
import fcntl, gzip, hashlib, lzma, os, subprocess, tempfile, unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HELPER = ROOT / "tools" / "dma_retention_module.sh"


class DmaRetentionModuleHelpersTest(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.sysfs, self.proc, self.run_dir, self.bin_dir = (
            self.tmp / "sys" / "module", self.tmp / "proc", self.tmp / "run", self.tmp / "bin",
        )
        for d in (self.sysfs, self.proc, self.run_dir, self.bin_dir):
            d.mkdir(parents=True)
        self.base_env = {
            **os.environ, "PATH": f"{self.bin_dir}:{os.environ['PATH']}",
            "NVDRIVER_SYSFS_MODULE_ROOT": str(self.sysfs), "NVDRIVER_PROC_ROOT": str(self.proc),
            "NVDRIVER_SYSFS_PCI_ROOT": str(self.tmp / "sys" / "bus" / "pci"),
            "NVDRIVER_ACTIVATION_PENDING": str(self.run_dir / "activation.pending"),
            "NVDRIVER_DMA_RETENTION_LOCK": str(self.run_dir / "dma-retention.lock"),
            "NVDRIVER_DEFAULT_ROLLBACK_WORKSPACE": str(self.run_dir / "core-rollback"),
            "NVDRIVER_LOCK_ATTEMPTS": "1", "NVDRIVER_LOCK_RETRY_DELAY": "0",
        }

    def tearDown(self):
        self._tmp.cleanup()

    def run_sh(self, script, extra_env=None):
        env = {**self.base_env, **(extra_env or {})}
        cmd = f'set -eu\n. "{HELPER}"\n{script}'
        return subprocess.run(["sh", "-c", cmd], env=env, text=True, capture_output=True)

    def write_stub(self, name, body):
        path = self.bin_dir / name
        path.write_text(f"#!/bin/sh\n{body}\n")
        path.chmod(0o755)
        return path

    def test_sysfs_parameters_refcount_and_core_id(self):
        ret_mod = self.sysfs / "nvidia_rs_dma_retention"
        (ret_mod / "parameters").mkdir(parents=True)
        (ret_mod / "refcnt").write_text("0\n")
        (ret_mod / "parameters" / "retained_dma_flr").write_text("0000:b3:00.0\n")
        (ret_mod / "parameters" / "sriov_reveal_armed").write_text("1\n")
        (ret_mod / "parameters" / "null_param").write_text("(null)\n")
        core_mod = self.sysfs / "nvidia_rs" / "parameters"
        core_mod.mkdir(parents=True)
        (core_mod / "activation_id").write_text("deadbeef\n")

        snap = self.tmp / "snap"
        snap.mkdir()
        (snap / "parameter.stale").write_text("old\n")
        res = self.run_sh(
            f'retention_has_refcount 0 && activation_core_has_id deadbeef && '
            f'save_module_parameters nvidia_rs_dma_retention "{snap}" && '
            f'saved_module_parameters_match "{snap}" nvidia_rs_dma_retention && '
            f'with_saved_module_parameters "{snap}" "" "extra=1" printf "%s\\n"'
        )
        self.assertEqual((res.returncode, res.stdout.splitlines()), (0, ["retained_dma_flr=0000:b3:00.0", "extra=1"]), res.stderr)
        self.assertFalse((snap / "parameter.stale").exists())
        empty = self.tmp / "empty"; empty.mkdir()
        self.assertNotEqual(self.run_sh(f'saved_module_parameters_match "{empty}" unloaded_mod').returncode, 0)
        self.assertNotEqual(self.run_sh(f'save_module_parameters missing_mod "{snap}"').returncode, 0)
        self.assertNotEqual(self.run_sh(f'saved_module_parameters_match "{self.tmp}/no-snap" nvidia_rs_dma_retention').returncode, 0)
        self.assertEqual(self.run_sh(f'saved_module_parameters_match "{snap}" nvidia_rs_dma_retention "retained_dma_flr=0000:b3:00.0"').returncode, 0)
        self.assertNotEqual(self.run_sh(f'saved_module_parameters_match "{snap}" nvidia_rs_dma_retention "retained_dma_flr=0000:00:00.0"').returncode, 0)
        self.assertEqual(self.run_sh(f'saved_module_parameters_match "{snap}" nvidia_rs_dma_retention "retained_dma_flr=0000:00:00.0" "retained_dma_flr=0000:b3:00.0"').returncode, 0)
        (ret_mod / "parameters" / "retained_dma_flr").write_text("0000:00:00.0\n")
        self.assertNotEqual(self.run_sh(f'saved_module_parameters_match "{snap}" nvidia_rs_dma_retention').returncode, 0)
        self.write_stub("sudo", 'case "$*" in *secret*) exit 1;; esac; exec "$@"')
        (ret_mod / "parameters" / "secret").write_text("1\n")
        self.assertNotEqual(self.run_sh(f'activation_via_sudo=1 save_module_parameters nvidia_rs_dma_retention "{snap}"').returncode, 0)
        self.assertEqual(self.run_sh("retention_has_refcount 1").returncode, 2)
        self.assertEqual(self.run_sh("require_loaded_module_build_id nvidia_rs").returncode, 2)
        payload = self.tmp / "boot-payload"
        payload.write_text("# nvdriver desktop boot payload v1\n")
        self.assertEqual(self.run_sh(f'desktop_boot_uses_module_payload "{payload}"').returncode, 0)

    def test_configured_and_apply_retention_policy(self):
        self.write_stub("modprobe", 'echo "options nvidia-rs-dma-retention retained-dma-flr=\\"0000:b3:00.0\\""')
        res = self.run_sh("configured_retention_policy")
        self.assertEqual((res.returncode, res.stdout.strip()), (0, "retained_dma_flr=0000:b3:00.0"), res.stderr)
        for bad, msg in (("retained_dma_flr=not-a-bdf", "requires a PCI address"), ("retained_dma_flr=0000:b3:20.0", "requires a PCI address"), ("unknown_opt=1", "unsupported DMA retention option")):
            r = self.run_sh(f'configured_retention_policy "{bad}"')
            self.assertNotEqual(r.returncode, 0, bad); self.assertIn(msg, r.stderr)
        param = self.sysfs / "nvidia_rs_dma_retention" / "parameters" / "retained_dma_flr"
        param.parent.mkdir(parents=True)
        param.write_text("0000:b3:00.0\n")
        self.assertEqual(self.run_sh('apply_retention_policy "retained_dma_flr=0000:b3:00.0"').returncode, 0)
        for bad in ("other=1", "retained_dma_flr", "retained_dma_flr=invalid", "retained_dma_flr=0000:b3:20.0"):
            self.assertNotEqual(self.run_sh(f'apply_retention_policy "{bad}"').returncode, 0, bad)
        param.write_text("0000:00:00.0\n")
        sudo_log = self.tmp / "sudo.log"
        self.write_stub("sudo", f'printf "%s\\n" "$*" >> "{sudo_log}"; exec "$@"')
        changed = self.run_sh('activation_via_sudo=1 apply_retention_policy "retained_dma_flr=0000:b3:00.0"')
        self.assertEqual((changed.returncode, param.read_bytes().rstrip(b"\0")), (0, b"0000:b3:00.0"), changed.stderr)
        self.assertIn(f"tee {param}", sudo_log.read_text())
        param.write_text("0000:00:00.0\n")
        self.write_stub("tee", "cat >/dev/null")
        self.assertNotEqual(self.run_sh('apply_retention_policy "retained_dma_flr=0000:b3:00.0"').returncode, 0)

    def test_identity_snapshot_root_and_pending_workspace(self):
        restore = self.tmp / "restore"; restore.mkdir()
        target = restore / "file"; target.write_text("x")
        dangling = restore / "dangling"; os.symlink(restore / "missing", dangling)
        t_st, d_st = target.stat(), os.lstat(dangling)
        res = self.run_sh(
            f'a=$(activation_identity "{target}") && b=$(activation_identity "{dangling}") && '
            f'c=$(activation_identity "{restore}/absent") && s1=$(activation_snapshot_root "{restore}") && '
            f'mkdir "{restore}/current" && s2=$(activation_snapshot_root "{restore}") && '
            f'activation_new_identity && printf "%s|%s|%s|%s|%s|%s|%s\\n" "$a" "$b" "$c" "$s1" "$s2" "$activation_id" "$restore_activation_id"'
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        a, b, c, s1, s2, aid, raid = res.stdout.strip().split("|")
        self.assertEqual((a, b, c, s1, s2), (f"{t_st.st_dev}:{t_st.st_ino}", f"{d_st.st_dev}:{d_st.st_ino}", "-", str(restore), str(restore / "current")))
        self.assertRegex(aid, r"^[0-9a-f]{32}$"); self.assertEqual(raid, f"restore-{aid}")
        for cmd in ('activation_identity ""', 'activation_snapshot_root ""', "activation_pending_workspace install"):
            self.assertNotEqual(self.run_sh(cmd).returncode, 0, cmd)

        pending = self.run_dir / "activation.pending"; pending.write_text("")
        res = self.run_sh("activation_pending_workspace install")
        self.assertEqual((res.returncode, res.stdout.strip()), (0, str(self.run_dir / "core-rollback")), res.stderr)
        for rec, owner, msg in (
            ("", "dev-reload", "./install.sh"),
            (f"dev-reload 99999 - {restore}\n", "install", "interrupted development reload"),
            (f"stage1 99999 - {restore}\n", "install", "interrupted Stage 1 reload"),
            (f"bogus 99999 - {restore}\n", "install", "unrecognized nvdriver activation owner"),
        ):
            pending.write_text(rec)
            r = self.run_sh(f'activation_pending_workspace "{owner}"')
            self.assertNotEqual(r.returncode, 0, rec); self.assertIn(msg, r.stderr)

        live_pid = self.proc / "99999"; live_pid.mkdir(); st = live_pid.stat()
        pending.write_text(f"dev-reload 99999 {st.st_dev}:{st.st_ino} {restore}\n")
        running = self.run_sh("activation_pending_workspace dev-reload")
        self.assertNotEqual(running.returncode, 0); self.assertIn("still running", running.stderr)
        pending.write_text(f"dev-reload 99999 0:0 {restore}\n")
        self.assertEqual(self.run_sh("activation_pending_workspace dev-reload").stdout.strip(), str(restore))
        self_ok = self.run_sh(f'printf "dev-reload %s 0:0 %s\\n" "$$" "{restore}" > "{pending}" && activation_pending_workspace dev-reload')
        self.assertEqual((self_ok.returncode, self_ok.stdout.strip()), (0, str(restore)), self_ok.stderr)
        for bad in ("dev-reload 1 - rel/ws\n", f"dev-reload 1 - {restore} extra\n", f"dev-reload ../1 - {restore}\n", f"dev-reload 1 bad {restore}\n", f"dev-reload 1 - {restore}\nextra\n"):
            pending.write_text(bad)
            r = self.run_sh("activation_pending_workspace dev-reload")
            self.assertNotEqual(r.returncode, 0, bad); self.assertIn("invalid nvdriver activation workspace", r.stderr)
        self.write_stub("sudo", "exit 1")
        for cmd in (f'activation_identity "{target}"', f'activation_snapshot_root "{restore}"', "activation_pending_workspace dev-reload"):
            self.assertNotEqual(self.run_sh(f"activation_via_sudo=1 {cmd}").returncode, 0, cmd)
        self.write_stub("od", 'echo "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"')
        self.assertNotEqual(self.run_sh("activation_new_identity").returncode, 0)

    def test_acquire_and_with_dma_retention_lock(self):
        lock_path = self.run_dir / "dma-retention.lock"
        probe = f'sh -c \'! (true <&8) 2>/dev/null && ! flock -x -n "{lock_path}" true && printf "held\\n"\''
        ok = self.run_sh(f"with_dma_retention_lock {probe}")
        self.assertEqual((ok.returncode, ok.stdout.strip()), (0, "held"), ok.stderr)
        exec_ok = self.run_sh(f'cb() {{ exec {probe}; }}; with_dma_retention_lock cb')
        self.assertEqual((exec_ok.returncode, exec_ok.stdout.strip()), (0, "held"), exec_ok.stderr)
        self.assertEqual(self.run_sh("cb() { rc=9; return 0; }; with_dma_retention_lock cb").returncode, 0)
        self.assertEqual(self.run_sh("with_dma_retention_lock sh -c 'exit 7'").returncode, 7)
        self.assertNotEqual(self.run_sh("with_dma_retention_lock").returncode, 0)
        with open(lock_path, "r") as fh:
            fcntl.flock(fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            try:
                contended = self.run_sh("acquire_dma_retention_lock")
                self.assertNotEqual(contended.returncode, 0); self.assertIn("could not acquire", contended.stderr)
            finally:
                fcntl.flock(fh.fileno(), fcntl.LOCK_UN)
        sym_lock = self.run_dir / "sym.lock"; os.symlink(lock_path, sym_lock)
        for cmd, env in (
            ("acquire_dma_retention_lock", {"NVDRIVER_LOCK_ATTEMPTS": "-1"}),
            ("acquire_dma_retention_lock", {"NVDRIVER_LOCK_ATTEMPTS": "08"}),
            ("acquire_dma_retention_lock", {"NVDRIVER_LOCK_RETRY_DELAY": "abc"}),
            ("acquire_dma_retention_lock --bogus", None),
            ("acquire_dma_retention_lock", {"NVDRIVER_DMA_RETENTION_LOCK": str(sym_lock)}),
        ):
            self.assertNotEqual(self.run_sh(cmd, env).returncode, 0, (cmd, env))
        (self.run_dir / "activation.pending").write_text("")
        blocked = self.run_sh('rc=0; acquire_dma_retention_lock || rc=$?; (true <&8) 2>/dev/null && exit 99; exit "$rc"')
        self.assertEqual(blocked.returncode, 1); self.assertIn("./install.sh", blocked.stderr)
        rec = self.run_sh('acquire_dma_retention_lock --recovery && printf "ok\\n"')
        self.assertEqual((rec.returncode, rec.stdout.strip()), (0, "ok"), rec.stderr)
        self.write_stub("sudo", "exit 1")
        sudo_fail = self.run_sh('rc=0; activation_via_sudo=1 acquire_dma_retention_lock || rc=$?; (true <&8) 2>/dev/null && exit 99; exit "$rc"')
        self.assertEqual(sudo_fail.returncode, 1)

    def test_activation_configure_validate_and_write_journal(self):
        restore, default_ws, aid = self.tmp / "restore", self.run_dir / "core-rollback", "a" * 32
        restore.mkdir(); default_ws.mkdir()
        for args in ('""', '"rel/dir"', '"/tmp/a b"', '"/tmp/a\nb"', f'"{restore}" bogus', f'"{restore}" install extra'):
            self.assertNotEqual(self.run_sh(f"activation_configure_journal {args}").returncode, 0, args)
        cfg = self.run_sh(f'activation_configure_journal "{restore}" && printf "%s|%s|%s|%s\\n" "$activation_owner" "$installation_snapshot" "$journal_version" "$journal_kind"')
        self.assertEqual((cfg.returncode, cfg.stdout.strip()), (0, f"install|{restore / 'module-installation'}|v3|activation"), cfg.stderr)
        base_a = f"journal_kind=activation stage_dir=/tmp/s staged_identity=1:2 previous_identity=- previous_core_instance=1:4 activation_id={aid} restore_activation_id=restore-{aid}"
        for ok in (base_a, "journal_kind=disk stage_dir=/tmp/s staged_identity=1:2 previous_identity=1:3"):
            self.assertEqual(self.run_sh(f"{ok} activation_validate_journal").returncode, 0, ok)
        for bad in (
            f"{base_a} stage_dir=rel", f'{base_a} stage_dir="/tmp/a b"', f'{base_a} staged_identity="1:2 1:3"',
            f'{base_a} previous_identity="1:3\nevil"', f'{base_a} previous_core_instance="1:4 x"',
            f'{base_a} activation_id="{aid} x" restore_activation_id="restore-{aid} x"',
            "journal_kind=disk stage_dir=/tmp/s staged_identity=1:2 previous_identity=1:3 previous_core_instance=1:4",
            f"journal_kind=disk stage_dir=/tmp/s staged_identity=1:2 previous_identity=1:3 activation_id={aid}",
            "journal_kind=bogus stage_dir=/tmp/s staged_identity=1:2 previous_identity=1:3",
        ):
            self.assertNotEqual(self.run_sh(f"{bad} activation_validate_journal").returncode, 0, bad)
        markers = [restore / n for n in ("depmod-pending", "disk-rollback-done", "restored-core-instance", "legacy-restore-pending")]
        for m in markers: m.write_text("stale\n")
        res = self.run_sh(
            f'activation_configure_journal "{restore}" dev-reload && stage_dir=/tmp/stage staged_identity=1:2 previous_identity=1:3 && '
            f'activation_new_identity && activation_write_journal "1:4 $activation_id $restore_activation_id" && activation_read_journal && '
            f'ws=$(activation_pending_workspace dev-reload) && printf "%s|%s|%s|%s\\n" "$journal_version" "$journal_kind" "$stage_dir" "$ws"'
        )
        self.assertEqual((res.returncode, res.stdout.strip()), (0, f"v3|activation|/tmp/stage|{restore}"), res.stderr)
        self.assertTrue(all(not m.exists() for m in markers))
        cust = self.run_sh(f'activation_configure_journal "{restore}" install && stage_dir=/tmp/stage staged_identity=1:2 previous_identity=- journal_kind=disk && activation_write_journal')
        self.assertEqual((cust.returncode, (restore / "module-installation").read_text()), (0, "v3 disk /tmp/stage 1:2 -\n"), cust.stderr)
        self.assertTrue((self.run_dir / "activation.pending").read_text().startswith("install "))
        def_inst = self.run_sh(f'activation_configure_journal "{default_ws}" install && stage_dir=/tmp/stage staged_identity=1:2 previous_identity=1:3 && activation_write_journal "1:4 {aid} restore-{aid}"')
        self.assertEqual((def_inst.returncode, (self.run_dir / "activation.pending").read_text()), (0, ""), def_inst.stderr)
        for kind, extra in (("disk", "1:4"), ("disk", " "), ("activation", ""), ("activation", f"1:4 {aid}"), ("activation", f"1:4 {aid} restore-{aid} extra"), ("activation", f"1:4 {aid} restore-{aid}\nevil")):
            r = self.run_sh(f'activation_configure_journal "{restore}" stage1 && stage_dir=/tmp/stage staged_identity=1:2 previous_identity=1:3 journal_kind={kind} && activation_write_journal "{extra}"')
            self.assertNotEqual(r.returncode, 0, (kind, extra))
        for stub_body, glob_pat in (
            ('if [ "$1" = mv ] && case "$*" in *module-installation) true;; *) false;; esac; then exit 1; fi; exec "$@"', "module-installation.*"),
            ('if [ "$1" = tee ] && case "$*" in *activation.pending.*) true;; *) false;; esac; then : > "$3"; exit 1; fi; exec "$@"', "activation.pending.*"),
            ('if [ "$1" = mv ] && case "$*" in *activation.pending) true;; *) false;; esac; then exit 1; fi; exec "$@"', "activation.pending.*"),
        ):
            self.write_stub("sudo", stub_body)
            fail = self.run_sh(f'activation_via_sudo=1; activation_configure_journal "{restore}" dev-reload && stage_dir=/tmp/stage staged_identity=1:2 previous_identity=1:3 && activation_write_journal "1:4 {aid} restore-{aid}"')
            self.assertNotEqual(fail.returncode, 0, glob_pat)
            self.assertEqual(list(restore.glob(glob_pat)) + list(self.run_dir.glob(glob_pat)), [], glob_pat)
        for dir_dest, check_cmd in (
            (restore / "module-installation", f'activation_configure_journal "{restore}" && activation_read_journal'),
            (self.run_dir / "activation.pending", "activation_pending_workspace dev-reload"),
        ):
            if dir_dest.exists(): dir_dest.unlink()
            dir_dest.mkdir()
            w = self.run_sh(f'activation_configure_journal "{restore}" dev-reload && stage_dir=/tmp/stage staged_identity=1:2 previous_identity=1:3 && activation_write_journal "1:4 {aid} restore-{aid}"')
            self.assertNotEqual(w.returncode, 0, dir_dest); self.assertEqual(list(dir_dest.iterdir()), [], dir_dest)
            self.assertNotEqual(self.run_sh(check_cmd).returncode, 0, check_cmd)
            dir_dest.rmdir()

    def test_activation_read_journal(self):
        restore, aid = self.tmp / "restore", "b" * 32
        restore.mkdir(); snap = restore / "module-installation"
        v3 = f"v3 activation /tmp/s 1:2 1:3 1:4 {aid} restore-{aid}"
        for content, expected in (
            (f"{v3}\n", f"v3|activation|/tmp/s|1:2|1:3|1:4|{aid}|restore-{aid}"), ("v3 disk /tmp/s 1:2 -", "v3|disk|/tmp/s|1:2|-|||"),
            (f"v2 /tmp/s 1:2 1:3 1:4 {aid} restore-{aid}\n", f"v2|activation|/tmp/s|1:2|1:3|1:4|{aid}|restore-{aid}"),
            (f"/tmp/s 1:2 1:3 1:4 {aid}\n", f"v1|activation|/tmp/s|1:2|1:3|1:4|{aid}|restore-{aid}"),
            (f"/tmp/s 1:2 1:3 1:4 {aid} restore-{aid}\n", f"v1|activation|/tmp/s|1:2|1:3|1:4|{aid}|restore-{aid}"),
        ):
            snap.write_text(content)
            r = self.run_sh(f'activation_configure_journal "{restore}" && activation_read_journal && printf "%s|%s|%s|%s|%s|%s|%s|%s\\n" "$journal_version" "$journal_kind" "$stage_dir" "$staged_identity" "$previous_identity" "$previous_core_instance" "$activation_id" "$restore_activation_id"')
            self.assertEqual((r.returncode, r.stdout.strip()), (0, expected), (content, r.stderr))
        for bad in (
            "", "\n", "\n\n", f"{v3}\n\n", f"{v3}\nextra\n", f"v4 activation /tmp/s 1:2 1:3 1:4 {aid} restore-{aid}\n",
            f"v1 /tmp/s 1:2 1:3 1:4 {aid} restore-{aid}\n", f"{v3} extra\n", "v3 disk /tmp/s 1:2 - extra\n",
            f"v2 /tmp/s 1:2 1:3 1:4 {aid} restore-{aid} extra\n", f"/tmp/s 1:2 1:3 1:4 {aid} restore-{aid} extra\n",
            f"v3 activation rel/s 1:2 1:3 1:4 {aid} restore-{aid}\n", f"v3 activation /tmp/s - 1:3 1:4 {aid} restore-{aid}\n",
            f"v3 activation /tmp/s 1:2 bad 1:4 {aid} restore-{aid}\n", f"v3 activation /tmp/s 1:2 1:3 1:4 {aid} wrong\n",
        ):
            snap.write_text(bad)
            r = self.run_sh(f'activation_configure_journal "{restore}" && activation_read_journal')
            self.assertNotEqual(r.returncode, 0, repr(bad)); self.assertIn("unrecognized nvdriver activation journal", r.stderr, repr(bad))
        self.write_stub("sudo", "exit 1"); snap.write_text("v3 disk /tmp/s 1:2 -\n")
        self.assertNotEqual(self.run_sh(f'activation_via_sudo=1 activation_configure_journal "{restore}" && activation_via_sudo=1 activation_read_journal').returncode, 0)

    def test_exchange_module_directories_and_copy_module_image(self):
        src, dst = self.tmp / "src_dir", self.tmp / "dst_dir"
        src.mkdir(); (src / "tag").write_text("from-src\n")
        res = self.run_sh(f'exchange_module_directories "{src}" "{dst}"')
        self.assertEqual((res.returncode, src.exists(), (dst / "tag").read_text()), (0, False, "from-src\n"), res.stderr)
        src.mkdir(); (src / "tag").write_text("new-src\n")
        wrap_log = self.tmp / "wrap.log"
        self.write_stub("wrapcmd", f'printf "%s\\n" "$1" > "{wrap_log}"; exec "$@"')
        ex = self.run_sh(f'exchange_module_directories "{src}" "{dst}" wrapcmd')
        self.assertEqual((ex.returncode, (src / "tag").read_text(), (dst / "tag").read_text(), wrap_log.read_text().strip()), (0, "from-src\n", "new-src\n", "python3"), ex.stderr)
        reg = self.tmp / "reg_file"; reg.write_text("x")
        for bad in ("exchange_module_directories", f'exchange_module_directories "{src}"', f'exchange_module_directories "" "{dst}"', f'exchange_module_directories "{src}" ""', f'exchange_module_directories "{self.tmp}/absent" "{dst}"', f'exchange_module_directories "{reg}" "{dst}"', f'exchange_module_directories "{src}" "{reg}"'):
            self.assertNotEqual(self.run_sh(bad).returncode, 0, bad)
        self.assertTrue(reg.is_file() and dst.is_dir())

        img_dir = self.tmp / "imgs"; img_dir.mkdir()
        raw, gz, xz, zst, out = img_dir / "m.ko", img_dir / "m.ko.gz", img_dir / "m.ko.xz", img_dir / "m.ko.zst", img_dir / "out.ko"
        raw.write_bytes(b"ELF-KO-DATA"); gz.write_bytes(gzip.compress(b"GZ-KO-DATA")); xz.write_bytes(lzma.compress(b"XZ-KO-DATA")); zst.write_bytes(b"ZST-KO-DATA")
        self.write_stub("zstd", 'shift 2; cat -- "$1"')
        for src_img, expected in ((raw, b"ELF-KO-DATA"), (gz, b"GZ-KO-DATA"), (xz, b"XZ-KO-DATA"), (zst, b"ZST-KO-DATA")):
            r = self.run_sh(f'copy_module_image "{src_img}" "{out}"')
            self.assertEqual((r.returncode, out.read_bytes()), (0, expected), (src_img, r.stderr))
        corrupt = img_dir / "bad.ko.gz"; corrupt.write_bytes(b"not-gzip"); bad_out = img_dir / "bad_out.ko"
        self.assertNotEqual(self.run_sh(f'copy_module_image "{corrupt}" "{bad_out}"').returncode, 0)
        self.assertFalse(bad_out.exists())
        keep_out = img_dir / "keep_out.ko"; keep_out.write_bytes(b"KEEP-EXISTING")
        self.assertNotEqual(self.run_sh(f'copy_module_image "{corrupt}" "{keep_out}"').returncode, 0)
        self.assertEqual((keep_out.read_bytes(), list(img_dir.glob(".copy_module_image.*"))), (b"KEEP-EXISTING", []))
        dash_dir = img_dir / "-dir"; dash_dir.mkdir()
        r_dash = self.run_sh(f'cd "{img_dir}" && copy_module_image m.ko.gz -dir/out.ko')
        self.assertEqual((r_dash.returncode, (dash_dir / "out.ko").read_bytes()), (0, b"GZ-KO-DATA"), r_dash.stderr)
        other = img_dir / "other.ko"; other.write_bytes(b"OTHER-TARGET")
        dst_sym = img_dir / "dst_sym.ko"; os.symlink(other, dst_sym)
        r_sym = self.run_sh(f'copy_module_image "{raw}" "{dst_sym}"')
        self.assertEqual((r_sym.returncode, dst_sym.is_symlink(), dst_sym.read_bytes(), other.read_bytes()), (0, False, b"ELF-KO-DATA", b"OTHER-TARGET"), r_sym.stderr)
        cp_ran = self.tmp / "cp.ran"
        cp_stub = self.write_stub("cp", f': > "{cp_ran}"; while [ "$#" -gt 1 ]; do shift; done; printf PARTIAL > "$1"; exit 1')
        try:
            self.assertNotEqual(self.run_sh(f'copy_module_image "{raw}" "{keep_out}"').returncode, 0)
            self.assertEqual((cp_ran.exists(), keep_out.read_bytes(), list(img_dir.glob(".copy_module_image.*"))), (True, b"KEEP-EXISTING", []))
        finally:
            cp_stub.unlink()
        r_rep = self.run_sh(f'copy_module_image "{raw}" "{keep_out}"')
        self.assertEqual((r_rep.returncode, keep_out.read_bytes()), (0, b"ELF-KO-DATA"), r_rep.stderr)
        gz_orig = gz.read_bytes(); gz_link = img_dir / "link.ko.gz"; os.symlink(gz, gz_link)
        for alias in (gz, gz_link):
            self.assertNotEqual(self.run_sh(f'copy_module_image "{gz}" "{alias}"').returncode, 0, alias)
            self.assertEqual(gz.read_bytes(), gz_orig, alias)
        for bad in (f'copy_module_image "{raw}"', f'copy_module_image "{raw}" "{img_dir}"', f'copy_module_image "{img_dir}/missing.ko" "{bad_out}"'):
            self.assertNotEqual(self.run_sh(bad).returncode, 0, bad)

    def test_module_and_running_module_build_id(self):
        self.write_stub("objcopy", 'while [ "$#" -gt 2 ]; do shift; done; case "$(cat -- "$1")" in FAIL) exit 1;; EMPTY) : > "$2";; *) cat -- "$1" > "$2";; esac')
        note = self.sysfs / "nvidia_rs" / "notes" / ".note.gnu.build-id"
        note.parent.mkdir(parents=True); note.write_bytes(b"BUILDID-1234")
        mod_ok, mod_gz, mod_diff, mod_empty, mod_fail = (self.tmp / n for n in ("ok.ko", "ok.ko.gz", "diff.ko", "empty.ko", "fail.ko"))
        mod_ok.write_bytes(b"BUILDID-1234"); mod_gz.write_bytes(gzip.compress(b"BUILDID-1234"))
        mod_diff.write_bytes(b"OTHER-ID"); mod_empty.write_bytes(b"EMPTY"); mod_fail.write_bytes(b"FAIL")
        self.assertEqual(self.run_sh(f'module_matches_build_id "{mod_ok}" "{note}"').returncode, 0)
        self.assertEqual(self.run_sh(f'module_matches_build_id "{mod_gz}" "{note}"').returncode, 0)
        self.assertEqual(self.run_sh(f'module_matches_build_id "{mod_diff}" "{note}"').returncode, 1)
        for bad in (f'module_matches_build_id "{mod_empty}" "{note}"', f'module_matches_build_id "{mod_fail}" "{note}"', f'module_matches_build_id "{mod_ok}" "{self.tmp}/absent"', f'running_module_matches_build missing_mod "{mod_ok}"', f'running_module_matches_build "../nvidia_rs" "{mod_ok}"'):
            self.assertEqual(self.run_sh(bad).returncode, 2, bad)
        self.assertEqual(self.run_sh(f'running_module_matches_build nvidia_rs "{mod_ok}"').returncode, 0)
        self.assertEqual(self.run_sh(f'running_module_matches_build nvidia_rs "{mod_gz}"').returncode, 0)
        self.assertEqual(self.run_sh(f'running_module_matches_build nvidia_rs "{mod_diff}"').returncode, 1)

    def test_pair_member_hashes_and_record_install(self):
        pdir = self.tmp / "pair"; pdir.mkdir()
        self.assertNotEqual(self.run_sh(f'dma_retention_pair_member "{pdir}" nvidia_rs').returncode, 0)
        core, ret = pdir / "nvidia_rs.ko", pdir / "nvidia_rs_dma_retention.ko"
        core.write_bytes(b"core-img"); ret.write_bytes(b"ret-img")
        res = self.run_sh(f'dma_retention_pair_member "{pdir}" nvidia_rs')
        self.assertEqual((res.returncode, res.stdout.strip()), (0, str(core)), res.stderr)
        zst_ret = pdir / "nvidia_rs_dma_retention.ko.zst"; zst_ret.write_bytes(b"zst-img")
        self.assertNotEqual(self.run_sh(f'dma_retention_pair_member "{pdir}" nvidia_rs_dma_retention').returncode, 0)
        ret.unlink()
        res_z = self.run_sh(f'dma_retention_pair_member "{pdir}" nvidia_rs_dma_retention')
        self.assertEqual((res_z.returncode, res_z.stdout.strip()), (0, str(zst_ret)), res_z.stderr)
        (pdir / "dirmod.ko").mkdir()
        ext_mod = self.tmp / "ext.ko"; ext_mod.write_bytes(b"ext"); os.symlink(ext_mod, pdir / "symmod.ko")
        for bad in (f'dma_retention_pair_member "{pdir}" dirmod', f'dma_retention_pair_member "{pdir}" symmod', f'dma_retention_pair_member "{pdir}" "bad*name"', f'dma_retention_pair_member "{pdir}" "a/b"'):
            self.assertNotEqual(self.run_sh(bad).returncode, 0, bad)

        dash_p = self.tmp / "-follow"; dash_p.mkdir(); (dash_p / "nvidia_rs.ko").write_bytes(b"dash")
        r_dp = self.run_sh(f'cd "{self.tmp}" && dma_retention_pair_member -follow nvidia_rs')
        self.assertEqual((r_dp.returncode, r_dp.stdout.strip()), (0, "./-follow/nvidia_rs.ko"), r_dp.stderr)
        ret.write_bytes(b"ret-img")
        exp_hashes = f"{hashlib.sha256(b'core-img').hexdigest()}  nvidia_rs.ko\n{hashlib.sha256(b'ret-img').hexdigest()}  nvidia_rs_dma_retention.ko\n"
        h = self.run_sh(f'dma_retention_pair_hashes "{pdir}"')
        self.assertEqual((h.returncode, h.stdout), (0, exp_hashes), h.stderr)
        cd_alt = self.tmp / "cdalt"; (cd_alt / "pair").mkdir(parents=True)
        h_cd = self.run_sh(f'cd "{self.tmp}" && CDPATH="{cd_alt}" dma_retention_pair_hashes pair')
        self.assertEqual((h_cd.returncode, h_cd.stdout), (0, exp_hashes), h_cd.stderr)
        dash_h = self.tmp / "-"; dash_h.mkdir(); (dash_h / "nvidia_rs.ko").write_bytes(b"core-img"); (dash_h / "nvidia_rs_dma_retention.ko").write_bytes(b"ret-img")
        h_dash = self.run_sh(f'cd "{self.tmp}" && OLDPWD="{cd_alt}" dma_retention_pair_hashes -')
        self.assertEqual((h_dash.returncode, h_dash.stdout), (0, exp_hashes), h_dash.stderr)
        hc = self.run_sh(f'dma_retention_pair_hashes "{pdir}" nvidia_rs.ko nvidia_rs_dma_retention.ko.zst')
        self.assertEqual(hc.returncode, 0, hc.stderr); self.assertIn("nvidia_rs_dma_retention.ko.zst", hc.stdout)
        self.assertNotEqual(self.run_sh(f'dma_retention_pair_hashes "{self.tmp}/nope"').returncode, 0)
        for bad_args in (f'"{pdir}" symmod.ko nvidia_rs_dma_retention.ko', f'"{pdir}" nvidia_rs.ko ../ext.ko', f'"{pdir}" nvidia_rs.ko missing.ko'):
            bh = self.run_sh(f"dma_retention_pair_hashes {bad_args}")
            self.assertEqual((bh.returncode != 0, bh.stdout), (True, ""), bad_args)

        entry = self.tmp / "entry" / "nested"; marker = entry / "dma-retention-install.paired"
        self.write_stub("sudo", 'exec "$@"')
        r_inst = self.run_sh(f'record_dma_retention_install "{entry}" sudo')
        self.assertEqual((r_inst.returncode, marker.exists(), marker.stat().st_mode & 0o777, marker.read_bytes()), (0, True, 0o644, b""), r_inst.stderr)
        dir_entry = self.tmp / "dir_entry"; (dir_entry / "dma-retention-install.paired").mkdir(parents=True)
        self.assertNotEqual(self.run_sh(f'record_dma_retention_install "{dir_entry}"').returncode, 0)
        self.assertNotEqual(self.run_sh('record_dma_retention_install ""').returncode, 0)

    def test_insmod_with_supported_nvdriver_args(self):
        log = self.tmp / "insmod.log"
        self.write_stub("insmod", f': > "{log}"; for a in "$@"; do printf "%s\\n" "$a" >> "{log}"; done')
        self.write_stub("modinfo", "exit 99")
        fast = self.run_sh("insmod_with_supported_nvdriver_args /m/nvidia_rs.ko")
        self.assertEqual((fast.returncode, log.read_text().splitlines()), (0, ["/m/nvidia_rs.ko"]), fast.stderr)
        self.assertNotEqual(self.run_sh("insmod_with_supported_nvdriver_args /m/nvidia_rs.ko foo=1").returncode, 0)
        self.write_stub("modinfo", 'printf "other_param:desc\\n"')
        filt = self.run_sh('insmod_with_supported_nvdriver_args /m/nvidia_rs.ko uvm_sysfs_compat=1 uvm-sysfs-compat uvm_sysfs-compat=1 uvm-sysfs_compat=0 "msg=a b" \'q="a b"\' ok=2')
        self.assertEqual((filt.returncode, log.read_text().splitlines()), (0, ["/m/nvidia_rs.ko", 'msg="a b"', 'q="a b"', "ok=2"]), filt.stderr)
        only = self.run_sh("insmod_with_supported_nvdriver_args /m/nvidia_rs.ko uvm_sysfs_compat=1")
        self.assertEqual((only.returncode, log.read_text().splitlines()), (0, ["/m/nvidia_rs.ko"]), only.stderr)
        for modinfo_param in ("uvm_sysfs_compat", "uvm-sysfs-compat", "uvm_sysfs-compat"):
            self.write_stub("modinfo", f'printf "{modinfo_param}:Enable compat\\n"')
            kept = self.run_sh('insmod_with_supported_nvdriver_args /m/nvidia_rs.ko uvm_sysfs_compat=1 uvm-sysfs-compat uvm_sysfs-compat=1 "msg=x y"')
            self.assertEqual((kept.returncode, log.read_text().splitlines()), (0, ["/m/nvidia_rs.ko", "uvm_sysfs_compat=1", "uvm-sysfs-compat", "uvm_sysfs-compat=1", 'msg="x y"']), kept.stderr)
        self.assertNotEqual(self.run_sh('insmod_with_supported_nvdriver_args ""').returncode, 0)

    def test_stage_and_verify_dma_retention_pair(self):
        src, dst, victim = self.tmp / "pair_src", self.tmp / "pair_dst", self.tmp / "victim"
        src.mkdir(); dst.mkdir(); victim.write_bytes(b"KEEP")
        (src / "nvidia_rs.ko").write_bytes(b"CORE-PAIR"); (src / "nvidia_rs_dma_retention.ko").write_bytes(b"RET-PAIR")
        os.symlink(victim, dst / "nvidia_rs.ko"); os.symlink(victim, dst / "dma-retention-pair.sha256")
        wrap_log = self.tmp / "stage_wrap.log"
        self.write_stub("sudo", f'printf "%s\\n" "$1" >> "{wrap_log}"; exec "$@"')
        st = self.run_sh(f'stage_dma_retention_pair "{src}" "{dst}" sudo && verify_dma_retention_pair "{dst}"')
        self.assertEqual((st.returncode, victim.read_bytes(), (dst / "nvidia_rs.ko").is_symlink()), (0, b"KEEP", False), st.stderr)
        self.assertEqual(((dst / "dma-retention-install.paired").is_file(), (dst / "dma-retention-pair.sha256").stat().st_mode & 0o777, list(dst.glob(".dma-retention-pair.sha256.*"))), (True, 0o644, []))
        self.assertTrue({"install", "mv"}.issubset(wrap_log.read_text().splitlines()))

        sha_path = dst / "dma-retention-pair.sha256"; good_sha = sha_path.read_bytes()
        for bad_sha in (good_sha + b"\n", good_sha.rstrip(b"\n")):
            sha_path.write_bytes(bad_sha)
            v = self.run_sh(f'verify_dma_retention_pair "{dst}"')
            self.assertNotEqual(v.returncode, 0); self.assertIn("do not match the staged pair", v.stderr)
        sha_path.unlink(); ext_sha = self.tmp / "ext.sha256"; ext_sha.write_bytes(good_sha); os.symlink(ext_sha, sha_path)
        self.assertNotEqual(self.run_sh(f'verify_dma_retention_pair "{dst}"').returncode, 0)
        sha_path.unlink(); sha_path.write_bytes(good_sha); (dst / "nvidia_rs.ko").write_bytes(b"TAMPERED")
        self.assertNotEqual(self.run_sh(f'verify_dma_retention_pair "{dst}"').returncode, 0)

        dir_dst = self.tmp / "pair_dir_sha"; (dir_dst / "dma-retention-pair.sha256").mkdir(parents=True)
        self.assertNotEqual(self.run_sh(f'stage_dma_retention_pair "{src}" "{dir_dst}"').returncode, 0)
        self.assertEqual(list(dir_dst.glob(".dma-retention-pair.sha256.*")), [])
        for bad in (f'stage_dma_retention_pair "{src}" "{src}"', "verify_dma_retention_pair"):
            self.assertNotEqual(self.run_sh(bad).returncode, 0, bad)

    def test_stage_companions_and_copy_verified_pair(self):
        src1, src2, dst = self.tmp / "c1", self.tmp / "c2", self.tmp / "c_dst"
        for d in (src1, src2, dst): d.mkdir()
        a, b, dup = src1 / "nvidia_rs_drm.ko", src1 / "nvidia_rs_modeset.ko", src2 / "nvidia_rs_drm.ko"
        a.write_bytes(b"DRM"); b.write_bytes(b"MODESET"); dup.write_bytes(b"DUP")
        ok = self.run_sh(f'stage_nvdriver_companions "{dst}" "{a}" "{b}"')
        self.assertEqual((ok.returncode, (dst / "nvidia_rs_drm.ko").read_bytes(), (dst / "nvidia_rs_modeset.ko").read_bytes()), (0, b"DRM", b"MODESET"), ok.stderr)
        inst_stub = self.write_stub("install", 'while [ "$#" -gt 1 ]; do shift; done; printf PARTIAL > "$1"; exit 1')
        try:
            self.assertNotEqual(self.run_sh(f'stage_nvdriver_companions "{dst}" "{dup}"').returncode, 0)
            self.assertEqual(((dst / "nvidia_rs_drm.ko").read_bytes(), list(dst.glob(".stage_companion.*"))), (b"DRM", []))
        finally:
            inst_stub.unlink()
        sym = src2 / "sym.ko"; os.symlink(a, sym); (dst / "isdir.ko").mkdir(); isdir_src = src2 / "isdir.ko"; isdir_src.write_bytes(b"X")
        for bad in (f'stage_nvdriver_companions "{dst}"', f'stage_nvdriver_companions "{dst}" "{sym}"', f'stage_nvdriver_companions "{dst}" "{a}" "{dup}"', f'stage_nvdriver_companions "{dst}" "{isdir_src}"', f'stage_nvdriver_companions "{dst}" "{src1}/"'):
            self.assertNotEqual(self.run_sh(bad).returncode, 0, bad)

        psrc, pdst, pout = self.tmp / "cp_src", self.tmp / "cp_dst", self.tmp / "cp_out"
        for d in (psrc, pdst, pout): d.mkdir()
        (psrc / "nvidia_rs.ko").write_bytes(b"CORE1"); (psrc / "nvidia_rs_dma_retention.ko").write_bytes(b"RET1")
        self.assertEqual(self.run_sh(f'stage_dma_retention_pair "{psrc}" "{pdst}" && copy_verified_dma_retention_pair "{pdst}" "{pout}"').returncode, 0)
        self.assertEqual(((pout / "nvidia_rs.ko").read_bytes(), (pout / "nvidia_rs_dma_retention.ko").read_bytes()), (b"CORE1", b"RET1"))

        zsrc, zdst, bad_out = self.tmp / "z_src", self.tmp / "z_dst", self.tmp / "cp_bad"
        for d in (zsrc, zdst, bad_out): d.mkdir()
        (zsrc / "nvidia_rs.ko.zst").write_bytes(b"ZST-CORE"); (zsrc / "nvidia_rs_dma_retention.ko.zst").write_bytes(b"ZST-RET")
        (zsrc / "dma-retention-pair.sha256").write_text(self.run_sh(f'dma_retention_pair_hashes "{zsrc}" nvidia_rs.ko.zst nvidia_rs_dma_retention.ko.zst').stdout)
        z_ok = self.run_sh(f'copy_verified_dma_retention_pair "{zsrc}" "{zdst}" nvidia_rs.ko.zst nvidia_rs_dma_retention.ko.zst')
        self.assertEqual((z_ok.returncode, (zdst / "nvidia_rs.ko.zst").read_bytes()), (0, b"ZST-CORE"), z_ok.stderr)
        (pdst / "nvidia_rs.ko").write_bytes(b"CORRUPT"); os.symlink(psrc / "nvidia_rs.ko", zsrc / "sym.ko")
        for bad in (
            f'copy_verified_dma_retention_pair "{zsrc}" "{zsrc}" nvidia_rs.ko.zst nvidia_rs_dma_retention.ko.zst',
            f'copy_verified_dma_retention_pair "{zsrc}" "{bad_out}" ../nvidia_rs.ko nvidia_rs_dma_retention.ko.zst',
            f'copy_verified_dma_retention_pair "{zsrc}" "{bad_out}" missing.ko nvidia_rs_dma_retention.ko.zst',
            f'copy_verified_dma_retention_pair "{zsrc}" "{bad_out}" sym.ko nvidia_rs_dma_retention.ko.zst',
            f'copy_verified_dma_retention_pair "{pdst}" "{bad_out}"',
        ):
            self.assertNotEqual(self.run_sh(bad).returncode, 0, bad)
        self.assertEqual(list(bad_out.iterdir()), [])

    def test_restore_saved_module_and_remove_introduced_retention(self):
        snap = self.tmp / "restore_snap"; snap.mkdir()
        (snap / "nvidia_rs.ko").write_bytes(b"MOD"); (snap / "parameter.debug").write_text("1\n")
        (snap / "parameter.override_me").write_text("old\n"); (snap / "parameter.sriov_reveal_armed").write_text("1\n")
        ins_log = self.tmp / "restore_insmod.log"
        self.write_stub("modinfo", 'printf "debug:d\\noverride_me:o\\ntarget_p:t\\n"')
        self.write_stub("insmod", f': > "{ins_log}"; for a in "$@"; do printf "%s\\n" "$a" >> "{ins_log}"; done')
        r_ok = self.run_sh(f'restore_saved_module "{snap}" nvidia_rs "override_me=new" "target_p=val"')
        self.assertEqual((r_ok.returncode, ins_log.read_text().splitlines()), (0, [str(snap / "nvidia_rs.ko"), "debug=1", "override_me=new", "target_p=val"]), r_ok.stderr)
        os.symlink(snap / "nvidia_rs.ko", snap / "sym_mod.ko")
        for bad in (f'restore_saved_module "{snap}" nvidia_rs', f'restore_saved_module "{snap}" "../bad" ""', f'restore_saved_module "{snap}" sym_mod ""', f'restore_saved_module "{snap}" missing ""'):
            self.assertNotEqual(self.run_sh(bad).returncode, 0, bad)

        self.write_stub("objcopy", 'while [ "$#" -gt 2 ]; do shift; done; cat -- "$1" > "$2"')
        rm_log = self.tmp / "rmmod.log"; self.write_stub("rmmod", f'printf "%s\\n" "$*" > "{rm_log}"')
        ret_dir = self.sysfs / "nvidia_rs_dma_retention"; (ret_dir / "notes").mkdir(parents=True)
        (ret_dir / "notes" / ".note.gnu.build-id").write_bytes(b"RET-ID"); (ret_dir / "refcnt").write_text("1\n")
        good_img, bad_img = self.tmp / "ret_good.ko", self.tmp / "ret_bad.ko"
        good_img.write_bytes(b"RET-ID"); bad_img.write_bytes(b"OTHER-ID")
        m_fail = self.run_sh(f'remove_introduced_retention "{bad_img}"')
        self.assertNotEqual(m_fail.returncode, 0); self.assertIn("does not match the replacement image", m_fail.stderr); self.assertFalse(rm_log.exists())
        r_fail = self.run_sh(f'remove_introduced_retention "{good_img}"')
        self.assertNotEqual(r_fail.returncode, 0); self.assertIn("zero reference count", r_fail.stderr); self.assertFalse(rm_log.exists())
        self.assertNotEqual(self.run_sh("remove_introduced_retention").returncode, 0)
        (ret_dir / "refcnt").write_text("0\n")
        rm_ok = self.run_sh(f'remove_introduced_retention "{good_img}"')
        self.assertEqual((rm_ok.returncode, rm_log.read_text().strip()), (0, "nvidia_rs_dma_retention"), rm_ok.stderr)

    def test_prepare_dma_retention_and_with_policy(self):
        staged, log = self.tmp / "staged_ret.ko", self.tmp / "ops.log"
        staged.write_bytes(b"NEW-BUILD")
        self.write_stub("objcopy", 'while [ "$#" -gt 2 ]; do shift; done; cat -- "$1" > "$2"')
        self.write_stub("modinfo", 'printf "retained_dma_flr:bdf\\n"')
        self.write_stub("modprobe", 'echo "options nvidia-rs-dma-retention retained_dma_flr=0000:b3:00.0"')
        self.write_stub("insmod", f'printf "insmod %s\\n" "$*" >> "{log}"')
        self.write_stub("rmmod", f'printf "rmmod %s\\n" "$*" >> "{log}"')

        r_pre = self.run_sh(f'prepare_dma_retention_with_policy preflight "{staged}"')
        self.assertEqual((r_pre.returncode, log.exists()), (0, False), r_pre.stderr)
        r_load = self.run_sh(f'prepare_dma_retention load "{staged}"')
        self.assertEqual((r_load.returncode, log.read_text().splitlines()), (0, [f"insmod {staged} retained_dma_flr=0000:b3:00.0"]), r_load.stderr)

        ret_dir = self.sysfs / "nvidia_rs_dma_retention"
        for sub in ("notes", "parameters", "holders"): (ret_dir / sub).mkdir(parents=True)
        note, param, refcnt = ret_dir / "notes/.note.gnu.build-id", ret_dir / "parameters/retained_dma_flr", ret_dir / "refcnt"
        note.write_bytes(b"NEW-BUILD"); param.write_text("0000:00:00.0\n"); refcnt.write_text("0\n")
        for m in ("preflight", "dependency"):
            log.unlink(missing_ok=True)
            r = self.run_sh(f'prepare_dma_retention_with_policy {m} "{staged}" "retained_dma_flr=0000:b3:00.0"')
            self.assertEqual((r.returncode, param.read_text(), log.exists()), (0, "0000:00:00.0\n", False), r.stderr)
        r_pol = self.run_sh(f'prepare_dma_retention load "{staged}"')
        self.assertEqual((r_pol.returncode, param.read_bytes().rstrip(b"\0"), log.exists()), (0, b"0000:b3:00.0", False), r_pol.stderr)

        note.write_bytes(b"OLD-BUILD"); (ret_dir / "holders/nvidia_rs").write_text(""); refcnt.write_text("1\n")
        r_pin = self.run_sh(f'prepare_dma_retention_with_policy load "{staged}"')
        self.assertEqual((r_pin.returncode, "pinned and cannot be replaced" in r_pin.stderr, log.exists()), (2, True, False))
        r_ok_pre = self.run_sh(f'prepare_dma_retention_with_policy preflight "{staged}"')
        self.assertEqual((r_ok_pre.returncode, log.exists()), (0, False), r_ok_pre.stderr)
        refcnt.write_text("2\n")
        r_def = self.run_sh(f'prepare_dma_retention_with_policy preflight "{staged}"')
        self.assertEqual((r_def.returncode, "is deferred" in r_def.stderr and "is pinned" in r_def.stderr), (2, True))
        refcnt.write_text("0\n")
        for m in ("preserve", "dependency"):
            r_rb = self.run_sh(f'prepare_dma_retention_with_policy {m} "{staged}"')
            self.assertEqual((r_rb.returncode, "tools/dev_reload.sh" in r_rb.stderr, log.exists()), (1, True, False), m)
        r_rep = self.run_sh(f'prepare_dma_retention load "{staged}"')
        self.assertEqual((r_rep.returncode, log.read_text().splitlines()), (0, ["rmmod nvidia_rs_dma_retention", f"insmod {staged} retained_dma_flr=0000:b3:00.0"]), r_rep.stderr)
        refcnt.unlink()
        self.assertEqual(self.run_sh(f'prepare_dma_retention_with_policy load "{staged}"').returncode, 1)
        note.unlink()
        r_cmp = self.run_sh(f'prepare_dma_retention_with_policy load "{staged}"')
        self.assertEqual((r_cmp.returncode, "could not compare loaded" in r_cmp.stderr), (1, True))
        sym = self.tmp / "sym_ret.ko"; os.symlink(staged, sym)
        for bad in ("prepare_dma_retention load", "prepare_dma_retention_with_policy load", f'prepare_dma_retention_with_policy bogus "{staged}"', f'prepare_dma_retention_with_policy load "{sym}"', f'prepare_dma_retention_with_policy load "{self.tmp}/absent.ko"'):
            self.assertEqual(self.run_sh(bad).returncode, 1, bad)

    def test_activation_loader_and_kmod_verification(self):
        tdir, log = self.tmp / "tools", self.tmp / "loader.log"; tdir.mkdir()
        loader = tdir / "load_nvdriver_module.sh"
        loader.write_text(f'#!/bin/sh\nprintf "%s\\n" "$*" > "{log}"\n'); loader.chmod(0o755)
        self.write_stub("sudo", 'printf "sudo:%s\\n" "$*" > "' + str(self.tmp / "sudo_ldr.log") + '"; exec "$@"')
        r_ldr = self.run_sh(f'activation_via_sudo=1 activation_tools_dir="{tdir}" activation_loader --verify-kmod /x')
        self.assertEqual((r_ldr.returncode, log.read_text().strip()), (0, "--locked --verify-kmod /x"), r_ldr.stderr)
        self.assertIn("--locked --verify-kmod /x", (self.tmp / "sudo_ldr.log").read_text())
        loader.unlink()
        self.assertNotEqual(self.run_sh(f'activation_tools_dir="{tdir}" activation_loader --x').returncode, 0)
        real_ldr = self.tmp / "real.sh"; real_ldr.write_text("#!/bin/sh\n"); os.symlink(real_ldr, loader)
        self.assertNotEqual(self.run_sh(f'activation_tools_dir="{tdir}" activation_loader --x').returncode, 0)

        clean_cfg = "softdep other_mod pre: foo\nsoftdep nvidia_rs_other_* pre: foo\nsoftdep nvidia_rs[a-z]dma_retention pre: foo\n"
        self.assertEqual(self.run_sh(f"activation_verify_kmod_softdeps <<'EOF'\n{clean_cfg}EOF").returncode, 0)
        for pat in ("nvidia_rs", "nvidia-rs", "nvidia-rs-dma-retention", "nvidia-rs-dma_*", "nvidia_r[s-t]_dma_*"):
            r_sd = self.run_sh(f"activation_verify_kmod_softdeps <<'EOF'\nsoftdep {pat} pre: hwmon\nEOF")
            self.assertEqual((r_sd.returncode, "modprobe soft dependencies for" in r_sd.stderr), (1, True), pat)

        pdir, other, link_dir = self.tmp / "kpair", self.tmp / "kother", self.tmp / "klink"
        for d in (pdir, other, link_dir): d.mkdir()
        for n in ("nvidia_rs.ko", "nvidia_rs_dma_retention.ko"):
            (pdir / n).write_bytes(b"OK"); (other / n).write_bytes(b"ALT"); os.symlink(pdir / n, link_dir / n)
        self.write_stub("modinfo", f'while [ "$#" -gt 1 ]; do shift; done; printf "{link_dir}/%s.ko\\n" "$1"')
        self.write_stub("modprobe", f'if [ "$1" = -c ]; then printf "softdep other pre: x\\n"; else printf "insmod {pdir}/nvidia_rs_dma_retention.ko\\ninsmod {pdir}/nvidia_rs.ko opt=1\\n"; fi')
        self.assertEqual(self.run_sh(f'activation_verify_kmod_selection "{pdir}"').returncode, 0)
        self.write_stub("modprobe", 'if [ "$1" = -c ]; then printf "softdep nvidia-rs-dma-retention pre: hwmon\\n"; fi')
        r_msd = self.run_sh(f'activation_verify_kmod_selection "{pdir}"')
        self.assertEqual((r_msd.returncode, "modprobe soft dependencies" in r_msd.stderr), (1, True))
        self.write_stub("modprobe", f'if [ "$1" = -c ]; then :; else printf "insmod {pdir}/nvidia_rs.ko\\n"; fi')
        self.write_stub("modinfo", f'while [ "$#" -gt 1 ]; do shift; done; printf "{other}/%s.ko\\n" "$1"')
        r_mi = self.run_sh(f'activation_verify_kmod_selection "{pdir}"')
        self.assertEqual((r_mi.returncode, "kmod selects" in r_mi.stderr), (1, True))
        self.write_stub("modinfo", f'while [ "$#" -gt 1 ]; do shift; done; printf "{pdir}/%s.ko\\n" "$1"')
        self.write_stub("modprobe", f'if [ "$1" = -c ]; then :; else printf "insmod {other}/nvidia_rs_dma_retention.ko\\ninsmod {pdir}/nvidia_rs.ko\\n"; fi')
        r_pl = self.run_sh(f'activation_verify_kmod_selection "{pdir}"')
        self.assertEqual((r_pl.returncode, "kmod plans to insert" in r_pl.stderr), (1, True))
        self.write_stub("modprobe", 'if [ "$1" = -c ]; then :; else printf "install /bin/false\\n"; fi')
        r_no = self.run_sh(f'activation_verify_kmod_selection "{pdir}"')
        self.assertEqual((r_no.returncode, "does not plan to insert nvidia_rs" in r_no.stderr), (1, True))
        for plan_out in (f"install /bin/true\\ninsmod {pdir}/nvidia_rs.ko\\n", f"insmod {pdir}/nvidia_rs.ko\\n"):
            self.write_stub("modprobe", f'if [ "$1" = -c ]; then :; else printf "{plan_out}"; fi')
            r_nr = self.run_sh(f'activation_verify_kmod_selection "{pdir}"')
            self.assertEqual((r_nr.returncode, "does not plan to insert nvidia_rs_dma_retention" in r_nr.stderr), (1, True), plan_out)
        for bad in ("activation_verify_kmod_selection", 'activation_verify_kmod_selection ""', f'activation_verify_kmod_selection "{self.tmp}/absent"'):
            self.assertNotEqual(self.run_sh(bad).returncode, 0, bad)

    def test_save_matching_loaded_and_retention_image(self):
        self.write_stub("objcopy", 'while [ "$#" -gt 2 ]; do shift; done; cat -- "$1" > "$2"')
        note, dst, wrong, good_gz = (self.tmp / n for n in ("want.note", "saved.ko", "wrong.ko", "good.ko.gz"))
        note.write_bytes(b"MATCH-ID"); wrong.write_bytes(b"WRONG-ID"); good_gz.write_bytes(gzip.compress(b"MATCH-ID"))
        self.write_stub("modinfo", f'printf "%s\\n" "{wrong}"')
        r_ok = self.run_sh(f'save_matching_module_image nvidia_rs "{note}" "{dst}" "{self.tmp}/missing.ko" "{wrong}" "{good_gz}"')
        self.assertEqual((r_ok.returncode, dst.read_bytes(), list(self.tmp.glob(".save_match.*"))), (0, b"MATCH-ID", []), r_ok.stderr)
        dst.write_bytes(b"KEEP")
        r_miss = self.run_sh(f'save_matching_module_image nvidia_rs "{note}" "{dst}" "{wrong}"')
        self.assertEqual((r_miss.returncode, "No on-disk nvidia_rs module matches" in r_miss.stderr, dst.read_bytes(), list(self.tmp.glob(".save_match.*"))), (1, True, b"KEEP", []))
        for bad in (f'save_matching_module_image ../bad "{note}" "{dst}"', f'save_matching_module_image nvidia_rs "{self.tmp}/no" "{dst}"', f'save_matching_module_image nvidia_rs "{note}" "{self.tmp}"'):
            self.assertEqual(self.run_sh(bad).returncode, 1, bad)

        rdir, pdir, w_un, w_ld = (self.tmp / n for n in ("rdir", "pdir", "w_un", "w_ld"))
        for d in (rdir, pdir, w_un, w_ld): d.mkdir()
        r_un = self.run_sh(f'save_loaded_retention "{rdir}" "{pdir}" "{w_un}"')
        self.assertEqual((r_un.returncode, (w_un / "no-retention").is_file(), (w_un / "no-retention").is_symlink()), (0, True, False), r_un.stderr)
        ret_sys = self.sysfs / "nvidia_rs_dma_retention"
        (ret_sys / "notes").mkdir(parents=True); (ret_sys / "parameters").mkdir(parents=True)
        (ret_sys / "notes/.note.gnu.build-id").write_bytes(b"RET-ID"); (ret_sys / "parameters/retained_dma_flr").write_text("0000:b3:00.0\n")
        (rdir / "nvidia_rs_dma_retention.ko").write_bytes(b"STALE"); (pdir / "nvidia_rs_dma_retention.ko.gz").write_bytes(gzip.compress(b"RET-ID"))
        (w_ld / "no-retention").write_bytes(b"")
        r_ld = self.run_sh(f'save_loaded_retention "{rdir}" "{pdir}" "{w_ld}"')
        self.assertEqual((r_ld.returncode, (w_ld / "no-retention").exists(), (w_ld / "retention-build-id").read_bytes(), (w_ld / "nvidia_rs_dma_retention.ko").read_bytes(), (w_ld / "retention-parameters/parameter.retained_dma_flr").read_text()), (0, False, b"RET-ID", b"RET-ID", "0000:b3:00.0\n"), r_ld.stderr)
        extra = self.tmp / "extra_ret.ko"; extra.write_bytes(b"RET-ID"); (pdir / "nvidia_rs_dma_retention.ko.gz").unlink()
        self.assertEqual(self.run_sh(f'save_retention_image "{rdir}" "{pdir}" "{w_ld}" "{extra}"').returncode, 0)
        # Loaded retention module without sysfs parameters/ directory (e.g. current pci_dma_retention.c).
        (ret_sys / "parameters/retained_dma_flr").unlink(); (ret_sys / "parameters").rmdir()
        r_np = self.run_sh(f'save_loaded_retention "{rdir}" "{pdir}" "{w_ld}" "{extra}" && restore_saved_retention "{w_ld}" 0 && verify_retention_rollback_snapshot "{w_ld}"')
        self.assertEqual((r_np.returncode, list((w_ld / "retention-parameters").iterdir())), (0, []), r_np.stderr)
        self.assertNotEqual(self.run_sh(f'saved_module_parameters_match "{w_ld}/retention-parameters" nvidia_rs_dma_retention "retained_dma_flr=0000:b3:00.0"').returncode, 0)
        (ret_sys / "notes/.note.gnu.build-id").unlink()
        for bad in (f'save_loaded_retention "{rdir}" "{pdir}" "{w_ld}"', f'save_loaded_retention "{rdir}" "{pdir}"', f'save_retention_image "{self.tmp}/no" "{pdir}" "{w_ld}"'):
            self.assertEqual(self.run_sh(bad).returncode, 1, bad)

    def test_restore_saved_retention_and_verify_snapshot(self):
        self.write_stub("objcopy", 'while [ "$#" -gt 2 ]; do shift; done; cat -- "$1" > "$2"')
        self.write_stub("modinfo", 'printf "retained_dma_flr:bdf\\n"')
        ops, ret_sys = self.tmp / "ret_ops.log", self.sysfs / "nvidia_rs_dma_retention"
        self.write_stub("rmmod", f'printf "rmmod %s\\n" "$*" >> "{ops}"; rm -rf -- "{ret_sys}"')
        self.write_stub("insmod", f'printf "insmod %s\\n" "$*" >> "{ops}"; mkdir -p "{ret_sys}/notes" "{ret_sys}/parameters"; cat -- "$1" > "{ret_sys}/notes/.note.gnu.build-id"; printf "0\\n" > "{ret_sys}/refcnt"; val=""; shift; for a in "$@"; do case "$a" in retained_dma_flr=*) val=${{a#*=}};; esac; done; printf "%s\\n" "$val" > "{ret_sys}/parameters/retained_dma_flr"')

        rdir = self.tmp / "rb"; snap, rep = rdir / "current", rdir / "replacement"
        snap.mkdir(parents=True); rep.mkdir()
        (snap / "no-retention").write_bytes(b""); (rep / "nvidia_rs_dma_retention.ko").write_bytes(b"REP-ID")
        self.assertEqual(self.run_sh(f'restore_saved_retention "{rdir}" 0 && verify_retention_rollback_snapshot "{rdir}"').returncode, 0)
        (ret_sys / "notes").mkdir(parents=True); (ret_sys / "notes/.note.gnu.build-id").write_bytes(b"REP-ID"); (ret_sys / "refcnt").write_text("0\n")
        self.assertEqual((self.run_sh(f'restore_saved_retention "{rdir}" 0').returncode, self.run_sh(f'verify_retention_rollback_snapshot "{rdir}"').returncode), (1, 1))
        r_rm = self.run_sh(f'restore_saved_retention "{rdir}" 1')
        self.assertEqual((r_rm.returncode, ret_sys.exists(), ops.read_text().splitlines()), (0, False, ["rmmod nvidia_rs_dma_retention"]), r_rm.stderr)

        (snap / "no-retention").unlink()
        (snap / "retention-build-id").write_bytes(b"SNAP-ID"); (snap / "nvidia_rs_dma_retention.ko").write_bytes(b"SNAP-ID")
        (snap / "retention-parameters").mkdir(); (snap / "retention-parameters/parameter.retained_dma_flr").write_text("0000:b3:00.0\n")
        (ret_sys / "notes").mkdir(parents=True); (ret_sys / "parameters").mkdir(parents=True)
        (ret_sys / "notes/.note.gnu.build-id").write_bytes(b"SNAP-ID"); (ret_sys / "parameters/retained_dma_flr").write_text("0000:b3:00.0\n"); (ret_sys / "refcnt").write_text("0\n")
        self.assertEqual(self.run_sh(f'restore_saved_retention "{rdir}" 0 && verify_retention_rollback_snapshot "{rdir}"').returncode, 0)

        (ret_sys / "parameters/retained_dma_flr").write_text("0000:00:00.0\n")
        r_drift = self.run_sh(f'restore_saved_retention "{rdir}" 0')
        self.assertEqual((r_drift.returncode, "differs from the snapshot" in r_drift.stderr), (1, True))
        r_fix = self.run_sh(f'restore_saved_retention "{rdir}" 1')
        self.assertEqual((r_fix.returncode, (ret_sys / "parameters/retained_dma_flr").read_bytes().rstrip(b"\0")), (0, b"0000:b3:00.0"), r_fix.stderr)

        (ret_sys / "notes/.note.gnu.build-id").write_bytes(b"OTHER-ID"); ops.unlink(missing_ok=True)
        self.assertEqual(self.run_sh(f'restore_saved_retention "{rdir}" 0').returncode, 1)
        r_rel = self.run_sh(f'restore_saved_retention "{rdir}" 1')
        self.assertEqual((r_rel.returncode, (ret_sys / "notes/.note.gnu.build-id").read_bytes(), ops.read_text().splitlines()), (0, b"SNAP-ID", ["rmmod nvidia_rs_dma_retention", f"insmod {snap / 'nvidia_rs_dma_retention.ko'} retained_dma_flr=0000:b3:00.0"]), r_rel.stderr)

        ext_ko = self.tmp / "ext_ret.ko"; ext_ko.write_bytes(b"SNAP-ID")
        (snap / "nvidia_rs_dma_retention.ko").write_bytes(b"CORRUPT")
        r_cor = self.run_sh(f'verify_retention_rollback_snapshot "{rdir}"')
        self.assertEqual((r_cor.returncode, "cannot verify the saved DMA retention state" in r_cor.stderr), (1, True))
        (snap / "nvidia_rs_dma_retention.ko").unlink(); os.symlink(ext_ko, snap / "nvidia_rs_dma_retention.ko")
        self.assertEqual(self.run_sh(f'verify_retention_rollback_snapshot "{rdir}"').returncode, 1)
        (snap / "nvidia_rs_dma_retention.ko").unlink()
        for bad in (f'verify_retention_rollback_snapshot "{rdir}"', f'restore_saved_retention "{rdir}" 2', f'restore_saved_retention "{self.tmp}/no" 0', "verify_retention_rollback_snapshot"):
            self.assertEqual(self.run_sh(bad).returncode, 1, bad)

    def test_restore_saved_desktop_modules(self):
        rdir = self.tmp / "desk"; snap, log = rdir / "current", self.tmp / "desk_insmod.log"
        for mod in ("nvidia_rs_modeset", "nvidia_rs_drm"):
            (snap / mod).mkdir(parents=True); (snap / mod / f"{mod}.ko").write_bytes(b"KO")
        (snap / "nvidia_rs_modeset/parameter.flag").write_text("1\n"); (self.sysfs / "nvidia_rs_drm").mkdir(parents=True)
        self.write_stub("modinfo", 'printf "flag:f\\n"'); self.write_stub("insmod", f'printf "%s\\n" "$*" >> "{log}"')
        r_ok = self.run_sh(f'restore_saved_desktop_modules "{rdir}"')
        self.assertEqual((r_ok.returncode, log.read_text().splitlines()), (0, [f"{snap / 'nvidia_rs_modeset/nvidia_rs_modeset.ko'} flag=1"]), r_ok.stderr)
        self.write_stub("insmod", "exit 1")
        r_fail = self.run_sh(f'restore_saved_desktop_modules "{rdir}"')
        self.assertEqual((r_fail.returncode, "rollback incomplete; could not restore nvidia_rs_modeset." in r_fail.stderr), (1, True))
        for bad in ("restore_saved_desktop_modules", f'restore_saved_desktop_modules "{self.tmp}/no"'):
            self.assertEqual(self.run_sh(bad).returncode, 1, bad)

    def test_activation_snapshot_pair(self):
        self.write_stub("objcopy", 'while [ "$#" -gt 2 ]; do shift; done; cat -- "$1" > "$2"')
        self.write_stub("modinfo", "exit 1")
        rdir, pdir, cdir = self.tmp / "snap_root", self.tmp / "pair_dir", self.tmp / "cand"
        for d in (rdir, pdir, cdir): d.mkdir()
        ret_cand = cdir / "nvidia_rs_dma_retention.ko"; ret_cand.write_bytes(b"RET-ID")
        core_cand = cdir / "nvidia_rs.ko"; core_cand.write_bytes(b"CORE-ID")
        (pdir / "nvidia_rs_modeset.ko.gz").write_bytes(gzip.compress(b"MODE-ID"))
        escape = self.tmp / "escape_dir"; escape.mkdir()
        (rdir / "snapshot.stale").mkdir(); os.symlink("../escape_dir", rdir / "current")

        r_un = self.run_sh(f'activation_snapshot_pair "{rdir}" "{pdir}" "{ret_cand}"')
        cur1 = rdir / os.readlink(rdir / "current")
        self.assertEqual((r_un.returncode, cur1.name.startswith("snapshot."), (cur1 / "no-core").is_file(), (cur1 / "no-retention").is_file(), (cur1 / "core-instance").read_text(), escape.exists(), (rdir / "snapshot.stale").exists()), (0, True, True, True, "-\n", True, False), r_un.stderr)
        # Self-referential current -> current must not delete the newly published current symlink.
        (rdir / "current").unlink(); os.symlink("current", rdir / "current")
        r_self = self.run_sh(f'activation_snapshot_pair "{rdir}" "{pdir}" "{ret_cand}"')
        cur1 = rdir / os.readlink(rdir / "current")
        self.assertEqual((r_self.returncode, (rdir / "current").is_symlink(), cur1.is_dir()), (0, True, True), r_self.stderr)

        for mod, bid, pname, pval in (("nvidia_rs", b"CORE-ID", "debug", "1"), ("nvidia_rs_dma_retention", b"RET-ID", "retained_dma_flr", "0000:b3:00.0"), ("nvidia_rs_modeset", b"MODE-ID", "flag", "2")):
            m = self.sysfs / mod; (m / "notes").mkdir(parents=True); (m / "parameters").mkdir(parents=True)
            (m / "notes/.note.gnu.build-id").write_bytes(bid); (m / "parameters" / pname).write_text(f"{pval}\n")
        (rdir / "parameter.old").write_text("x"); (rdir / "core-build-id").write_bytes(b"old"); (rdir / "nvidia_rs_modeset").mkdir()
        r_ld = self.run_sh(f'activation_snapshot_pair "{rdir}" "{pdir}" "{ret_cand}" "{core_cand}"')
        cur2 = rdir / os.readlink(rdir / "current")
        self.assertEqual((r_ld.returncode, cur1.exists(), cur2.is_dir(), (cur2 / "nvidia_rs.ko").read_bytes(), (cur2 / "parameter.debug").read_text(), (cur2 / "nvidia_rs_dma_retention.ko").read_bytes(), (cur2 / "nvidia_rs_modeset/nvidia_rs_modeset.ko").read_bytes(), (cur2 / "nvidia_rs_modeset/parameter.flag").read_text()), (0, False, True, b"CORE-ID", "1\n", b"RET-ID", b"MODE-ID", "2\n"), r_ld.stderr)
        self.assertFalse(any((rdir / p).exists() for p in ("parameter.old", "core-build-id", "nvidia_rs_modeset")))

        stat_cnt = self.tmp / "stat.cnt"
        self.write_stub("stat", f'n=$(cat "{stat_cnt}" 2>/dev/null || echo 0); n=$((n+1)); echo "$n" > "{stat_cnt}"; printf "1:%s\\n" "$n"')
        r_chg = self.run_sh(f'activation_snapshot_pair "{rdir}" "{pdir}" "{ret_cand}" "{core_cand}"')
        self.assertEqual((r_chg.returncode, "loaded core changed during the activation snapshot" in r_chg.stderr, os.readlink(rdir / "current"), list(rdir.glob(".current.tmp.*")), [p.name for p in rdir.glob("snapshot.*")]), (1, True, cur2.name, [], [cur2.name]))
        for bad in ("activation_snapshot_pair", f'activation_snapshot_pair "{rdir}" "{pdir}" ""'):
            self.assertEqual(self.run_sh(bad).returncode, 1, bad)

    def test_stock_module_snapshot_unload_and_restore(self):
        r_ord = self.run_sh("activation_stock_module_order")
        self.assertEqual((r_ord.returncode, r_ord.stdout.splitlines()), (0, ["nvidia", "nvidia_uvm", "nvidia_modeset", "nvidia_drm"]))
        loaded_file = self.tmp / "lsmod.txt"
        loaded_file.write_text("Module Size Used\nnvidia_drm 1 0\nnvidia 2 1\nother 3 0\nnvidia_modeset 4 1\n")
        self.write_stub("lsmod", f'cat -- "{loaded_file}"')
        self.assertEqual((self.run_sh("activation_snapshot_stock 0").returncode, self.run_sh("activation_snapshot_stock 0").stdout), (0, ""))
        self.assertEqual(self.run_sh("activation_snapshot_stock").stdout, "")
        r_sn = self.run_sh("activation_snapshot_stock 1")
        self.assertEqual((r_sn.returncode, r_sn.stdout.splitlines()), (0, ["nvidia", "nvidia_modeset", "nvidia_drm"]), r_sn.stderr)

        snap = self.tmp / "stock-modules"; snap.write_text("nvidia\nnvidia_modeset\nnvidia_drm\n")
        rm_log = self.tmp / "rmmod.log"
        self.write_stub("rmmod", f'printf "%s\\n" "$1" >> "{rm_log}"; [ "$1" != nvidia_modeset ]')
        r_un = self.run_sh(f'stock_modules_snapshot="{snap}" activation_unload_stock')
        self.assertEqual((r_un.returncode, rm_log.read_text().splitlines(), "WARN: stock nvidia_modeset could not be removed." in r_un.stderr), (0, ["nvidia_drm", "nvidia_modeset", "nvidia"], True))
        snap.write_text("nvidia\nbogus_mod\n"); rm_log.unlink()
        self.assertEqual((self.run_sh(f'stock_modules_snapshot="{snap}" activation_unload_stock').returncode, rm_log.exists()), (1, False))

        self.assertEqual(self.run_sh(f'stock_modules_snapshot="{self.tmp}/absent" activation_restore_stock').returncode, 0)
        sudo_stub = self.write_stub("sudo", "exit 1")
        try:
            self.assertNotEqual(self.run_sh(f'activation_via_sudo=1 stock_modules_snapshot="{snap}" activation_restore_stock').returncode, 0)
        finally:
            sudo_stub.unlink()
        snap.write_text("nvidia\nnvidia_uvm\nnvidia_modeset\nnvidia_drm\n")
        loaded_file.write_text("Module Size Used\nnvidia 2 0\n")
        mp_log = self.tmp / "modprobe.log"
        self.write_stub("modprobe", f'printf "%s\\n" "$*" >> "{mp_log}"; printf "%s 1 0\\n" "$2" >> "{loaded_file}"')
        r_res = self.run_sh(f'stock_modules_snapshot="{snap}" activation_restore_stock')
        self.assertEqual((r_res.returncode, mp_log.read_text().splitlines()), (0, ["--ignore-install nvidia_uvm", "--ignore-install nvidia_modeset", "--ignore-install nvidia_drm"]), r_res.stderr)

        loaded_file.write_text("Module Size Used\n"); mp_log.unlink()
        self.write_stub("modprobe", 'exit 7')
        r_fail = self.run_sh(f'stock_modules_snapshot="{snap}" activation_restore_stock')
        self.assertEqual((r_fail.returncode, "modprobe status 7" in r_fail.stderr, "without nvidia." in r_fail.stderr, "without nvidia_modeset." in r_fail.stderr), (1, True, True, True))
        self.write_stub("modprobe", 'exit 0')
        r_no_ld = self.run_sh(f'stock_modules_snapshot="{snap}" activation_restore_stock')
        self.assertEqual((r_no_ld.returncode, "modprobe status 0" in r_no_ld.stderr), (1, True))

    def test_pci_binding_and_resolve_helpers(self):
        pci = self.tmp / "sys" / "bus" / "pci"
        devs, drv = pci / "devices", pci / "drivers" / "nvidia_rs"
        devs.mkdir(parents=True); drv.mkdir(parents=True)
        b1, b2 = "0000:b3:00.0", "0000:b4:00.0"
        d1, d2 = devs / b1, devs / b2
        d1.mkdir(); d2.mkdir(); os.symlink(d1, drv / b1)
        st1, st2 = d1.stat(), d2.stat()
        id1, id2 = f"{st1.st_dev}:{st1.st_ino}", f"{st2.st_dev}:{st2.st_ino}"

        r_id = self.run_sh(f'activation_binding_identity "{drv / b1}"')
        self.assertEqual((r_id.returncode, r_id.stdout.strip()), (0, id1), r_id.stderr)
        for bad in ("activation_binding_identity", 'activation_binding_identity ""', f'activation_binding_identity "{devs}/absent"'):
            self.assertNotEqual(self.run_sh(bad).returncode, 0, bad)
        self.assertEqual((self.run_sh(f'activation_verify_binding "{b1}" "{id1}"').returncode, self.run_sh(f'activation_verify_binding "{b1}" "{id1}" "{drv / b1}"').returncode), (0, 0))
        r_mis = self.run_sh(f'activation_verify_binding "{b1}" "{id2}"')
        self.assertEqual((r_mis.returncode, f"the PCI function at {b1} differs from the rollback snapshot." in r_mis.stderr), (1, True))
        for bad in (f'activation_verify_binding "{b1}"', f'activation_verify_binding "bad-bdf" "{id1}"', f'activation_verify_binding "{b1}" ""', 'activation_require_bound_binding "bad-bdf"'):
            self.assertEqual(self.run_sh(bad).returncode, 1, bad)
        self.assertEqual((self.run_sh(f'activation_require_bound_binding "{b1}"').returncode, self.run_sh(f'activation_require_bound_binding "{b1}" "{id1}"').returncode, self.run_sh(f'activation_require_bound_binding "{b1}" "{id2}"').returncode), (0, 0, 1))
        r_unb = self.run_sh(f'activation_require_bound_binding "{b2}" "{id2}"')
        self.assertEqual((r_unb.returncode, f"could not restore the nvidia_rs binding for {b2}" in r_unb.stderr), (1, True))

        os.symlink(d2, drv / b2)
        r_sn = self.run_sh("activation_snapshot_bindings")
        self.assertEqual((r_sn.returncode, r_sn.stdout.splitlines()), (0, [f"{b1} {id1}", f"{b2} {id2}"]), r_sn.stderr)
        (drv / "zzzz:zz:zz.z").mkdir()
        self.assertEqual(self.run_sh("activation_snapshot_bindings").returncode, 1)
        (drv / "zzzz:zz:zz.z").rmdir()

        for targ in ("*", f"{b1},{b2}"):
            r_ok = self.run_sh(f'activation_authorized_bindings "{b1},{b2}" "{targ}"')
            self.assertEqual((r_ok.returncode, r_ok.stdout.splitlines()), (0, [f"{b1} {id1}", f"{b2} {id2}"]), r_ok.stderr)
        r_out = self.run_sh(f'activation_authorized_bindings "{b1},{b2}" "{b1}"')
        self.assertEqual((r_out.returncode, f"{b2} is outside the recorded replacement binding targets." in r_out.stderr), (1, True))
        r_ref = self.run_sh(f'activation_authorized_bindings "{b1}" "*"')
        self.assertEqual((r_ref.returncode, f"NV_RS_DEV_RELOAD_BDF={b2}" in r_ref.stderr), (1, True))
        self.assertEqual(self.run_sh('activation_authorized_bindings "only-one"').returncode, 1)

        aid_path = self.sysfs / "nvidia_rs" / "parameters" / "activation_id"
        aid_path.parent.mkdir(parents=True); aid_path.write_text("act123\n")
        unb_log = self.tmp / "unbind.log"
        r_uok = self.run_sh(f'cb() {{ printf "%s\\n" "$1" >> "{unb_log}"; }}; activation_id=act123 activation_unbind_replacement "$(printf "{b1} {id1}\\n{b2} {id2}")" cb')
        self.assertEqual((r_uok.returncode, unb_log.read_text().splitlines()), (0, [b1, b2]), r_uok.stderr)
        unb_log.unlink()
        for bad_cmd in (
            f'cb() {{ echo "$1" >> "{unb_log}"; }}; activation_id=wrong activation_unbind_replacement "{b1} {id1}" cb',
            f'cb() {{ echo "$1" >> "{unb_log}"; }}; activation_id=act123 activation_unbind_replacement "{b1} {id2}" cb',
            f'cb() {{ echo "$1" >> "{unb_log}"; }}; activation_id=act123 activation_unbind_replacement "{b1} {id1} extra" cb',
            f'activation_id=act123 activation_unbind_replacement "{b1} {id1}" ""',
        ):
            self.assertNotEqual(self.run_sh(bad_cmd).returncode, 0, bad_cmd)
        self.assertFalse(unb_log.exists())

        tdir = self.tmp / "tools"; tdir.mkdir(); rscript = tdir / "read_nvdriver_gpu_minors.py"
        rscript.write_text('print("0000:b3:00.0 0")\n')
        sudo_log = self.tmp / "resolve_sudo.log"
        self.write_stub("sudo", f'printf "%s\\n" "$*" > "{sudo_log}"; exec "$@"')
        r_res = self.run_sh(f'activation_via_sudo=1 activation_tools_dir="{tdir}" activation_resolve_gpu_bindings')
        self.assertEqual((r_res.returncode, r_res.stdout.strip(), f"timeout 5 python3 -- {rscript}" in sudo_log.read_text()), (0, "0000:b3:00.0 0", True), r_res.stderr)
        rscript.unlink()
        self.assertEqual(self.run_sh(f'activation_tools_dir="{tdir}" activation_resolve_gpu_bindings').returncode, 1)
        real_py = self.tmp / "real.py"; real_py.write_text("print(1)\n"); os.symlink(real_py, rscript)
        self.assertEqual(self.run_sh(f'activation_tools_dir="{tdir}" activation_resolve_gpu_bindings').returncode, 1)

    def test_device_alias_helpers(self):
        tdir, log = self.tmp / "alias_tools", self.tmp / "alias.log"; tdir.mkdir()
        bscript = tdir / "bind_dev_nodes.sh"
        bscript.write_text(f'#!/bin/bash\nif [ "$1" = --list-bound ]; then printf "nvidiactl\\nnvidia0\\nnvidia2\\n"; else printf "%s\\n" "$*" >> "{log}"; fi\n')
        bscript.chmod(0o755)
        r_ls = self.run_sh(f'activation_tools_dir="{tdir}" activation_snapshot_aliases')
        self.assertEqual((r_ls.returncode, r_ls.stdout.splitlines()), (0, ["nvidiactl", "nvidia0", "nvidia2"]), r_ls.stderr)
        self.assertEqual((self.run_sh(f'activation_tools_dir="{tdir}" activation_bind_aliases --bind').returncode, log.exists(), self.run_sh(f'activation_tools_dir="{tdir}" activation_bind_aliases --bogus nvidia0').returncode), (0, False, 1))
        r_ub = self.run_sh(f'activation_tools_dir="{tdir}" activation_unbind_current_aliases')
        self.assertEqual((r_ub.returncode, log.read_text().splitlines()), (0, ["--unbind --only nvidiactl nvidia0 nvidia2"]), r_ub.stderr)

        snap = self.tmp / "device-aliases"; snap.write_text("nvidiactl\nnvidia-uvm\nnvidia-modeset\nnvidia0\nnvidia1\nnvidia12\n"); log.unlink()
        r_rs = self.run_sh(f'activation_tools_dir="{tdir}" alias_snapshot="{snap}" activation_restore_alias_snapshot nvidia1')
        self.assertEqual((r_rs.returncode, log.read_text().splitlines(), self.run_sh(f'activation_tools_dir="{tdir}" activation_restore_alias_snapshot').returncode), (0, ["--bind --only nvidiactl nvidia-uvm nvidia-modeset nvidia0 nvidia12"], 1), r_rs.stderr)
        for bad_alias in ("-x", "0", "nvidia", "nvidia00", "nvidia01", "nvidia1a"):
            self.assertEqual(self.run_sh(f'activation_tools_dir="{tdir}" activation_bind_aliases --bind "{bad_alias}"').returncode, 1, bad_alias)
        bscript.unlink(); real_sh = self.tmp / "real_bind.sh"; real_sh.write_text("#!/bin/bash\n"); os.symlink(real_sh, bscript)
        for cmd in ("activation_snapshot_aliases", "activation_bind_aliases --bind nvidia0"):
            self.assertEqual(self.run_sh(f'activation_tools_dir="{tdir}" {cmd}').returncode, 1, cmd)

    def test_publish_restore_depmod_and_commit_helpers(self):
        dep_log = self.tmp / "depmod.log"
        self.write_stub("depmod", f'printf "%s\\n" "$*" >> "{dep_log}"')
        self.assertEqual((self.run_sh("activation_refresh_dependencies").returncode, dep_log.exists()), (0, False))
        self.assertEqual((self.run_sh("activation_kernel_release=6.8.0-test activation_refresh_dependencies").returncode, dep_log.read_text().splitlines()), (0, ["-a -- 6.8.0-test"]))
        for bad in ("-x", "6.8 bad"):
            self.assertEqual(self.run_sh(f'activation_kernel_release="{bad}" activation_refresh_dependencies').returncode, 1, bad)

        live, stage, dep_pend = self.tmp / "live", self.tmp / "stage", self.tmp / "dep.pending"
        live.mkdir(); stage.mkdir(); (live / "v").write_text("old"); (stage / "v").write_text("new")
        prev_st, stg_st = live.stat(), stage.stat()
        prev_id, stg_id = f"{prev_st.st_dev}:{prev_st.st_ino}", f"{stg_st.st_dev}:{stg_st.st_ino}"
        env = f'INSTALL_DIR="{live}" stage_dir="{stage}" previous_identity="{prev_id}" staged_identity="{stg_id}" dependency_restore_pending="{dep_pend}" activation_kernel_release=6.8.0'
        dep_log.unlink()
        self.assertEqual((self.run_sh(f'stage_dir=- activation_publish_files').returncode, self.run_sh(f'stage_dir=- activation_restore_files').returncode, dep_log.exists()), (0, 0, False))
        self.assertEqual((self.run_sh("activation_publish_files").returncode, self.run_sh("activation_restore_files").returncode), (1, 1))
        r_pub = self.run_sh(f"{env} activation_publish_files")
        self.assertEqual((r_pub.returncode, (live / "v").read_text(), (stage / "v").read_text(), dep_log.read_text().splitlines()), (0, "new", "old", ["-a -- 6.8.0"]), r_pub.stderr)

        dep_log.unlink()
        r_res = self.run_sh(f"{env} activation_restore_files")
        self.assertEqual((r_res.returncode, (live / "v").read_text(), (stage / "v").read_text(), dep_pend.is_file(), dep_log.read_text().splitlines()), (0, "old", "new", True, ["-a -- 6.8.0"]), r_res.stderr)
        dep_log.unlink()
        r_rep = self.run_sh(f"{env} activation_restore_files")
        self.assertEqual((r_rep.returncode, dep_log.read_text().splitlines()), (0, ["-a -- 6.8.0"]), r_rep.stderr)
        dep_pend.unlink(); dep_log.unlink()
        self.assertEqual((self.run_sh(f"{env} activation_restore_files").returncode, dep_log.exists()), (0, False))

        r_mis = self.run_sh(f'INSTALL_DIR="{live}" stage_dir="{stage}" previous_identity="0:0" staged_identity="{stg_id}" dependency_restore_pending="{dep_pend}" activation_restore_files')
        self.assertEqual((r_mis.returncode, "cannot identify the previous and staged installations" in r_mis.stderr), (1, True))
        sudo_stub = self.write_stub("sudo", "exit 1")
        try:
            self.assertNotEqual(self.run_sh(f"activation_via_sudo=1 {env} activation_restore_files").returncode, 0)
        finally:
            sudo_stub.unlink()
        self.write_stub("depmod", "exit 1"); dep_pend.write_text("")
        r_df = self.run_sh(f"{env} activation_restore_files")
        self.assertEqual((r_df.returncode, "could not refresh module dependencies after rollback" in r_df.stderr), (1, True))

        pend = self.run_dir / "activation.pending"; pend.write_text("x"); cb_log = self.tmp / "commit.log"
        self.assertEqual(self.run_sh("activation_commit").returncode, 1)
        self.assertEqual((self.run_sh(f'activation_pending="{pend}" activation_commit false').returncode, pend.exists()), (1, True))
        r_cm = self.run_sh(f'cb() {{ printf "%s\\n" "$*" > "{cb_log}"; }}; activation_pending="{pend}" activation_commit cb ok')
        self.assertEqual((r_cm.returncode, pend.exists(), cb_log.read_text().strip()), (0, False, "ok"), r_cm.stderr)

    def test_configuration_snapshot_write_install_and_restore(self):
        snap, cfg_dir = self.tmp / "cfg-snap", self.tmp / "etc"
        cfg_dir.mkdir(); existing = cfg_dir / "mod.conf"; existing.write_text("orig\n")
        created = cfg_dir / "new.conf"; src = self.tmp / "src.conf"; src.write_text("installed\n")
        link = cfg_dir / "link.conf"; os.symlink(existing, link)
        env = f'configuration_snapshot="{snap}"'

        self.assertEqual(self.run_sh(f"{env} activation_restore_configuration").returncode, 0)
        r_sv = self.run_sh(f'{env} activation_save_configuration "{existing}" && {env} activation_save_configuration "{existing}" && {env} activation_save_configuration "{created}"')
        self.assertEqual((r_sv.returncode, (snap / "paths").read_text().splitlines()), (0, [str(existing), str(created)]), r_sv.stderr)
        r_wr = self.run_sh(f'printf "written\\n" | {env} activation_write_configuration "{link}"')
        self.assertEqual((r_wr.returncode, existing.read_text(), (snap / "paths").read_text().splitlines()), (0, "written\n", [str(existing), str(created)]), r_wr.stderr)
        # Equivalent normalized paths (./ and sub/..) must not overwrite the original snapshot backup.
        (cfg_dir / "sub").mkdir()
        self.assertEqual(self.run_sh(f'{env} activation_save_configuration "{cfg_dir}/./mod.conf" && {env} activation_save_configuration "{cfg_dir}/sub/../mod.conf"').returncode, 0)
        r_in = self.run_sh(f'{env} activation_install_configuration 0644 "{src}" "{created}"')
        self.assertEqual((r_in.returncode, created.read_text()), (0, "installed\n"), r_in.stderr)
        r_rs = self.run_sh(f"{env} activation_restore_configuration")
        self.assertEqual((r_rs.returncode, existing.read_text(), created.exists()), (0, "orig\n", False), r_rs.stderr)

        sc_log, rm_log = self.tmp / "systemctl.log", self.tmp / "rm.log"
        sc_stub = self.write_stub("systemctl", f'printf "%s\\n" "$*" >> "{sc_log}"')
        rm_stub = self.write_stub("rm", f'printf "%s\\n" "$*" >> "{rm_log}"; case "$*" in *fail.conf) exit 7;; esac')
        try:
            (snap / "paths").write_text("/etc/systemd/system/nvdriver-test.service\n/etc/fail.conf\n")
            r_sd = self.run_sh(f"{env} activation_restore_configuration")
            self.assertEqual((r_sd.returncode, sc_log.read_text().splitlines(), rm_log.read_text().splitlines()), (7, ["daemon-reload"], ["-f -- /etc/systemd/system/nvdriver-test.service", "-f -- /etc/fail.conf"]), r_sd.stderr)
        finally:
            sc_stub.unlink(); rm_stub.unlink()

        sudo_stub = self.write_stub("sudo", "exit 1")
        try:
            self.assertNotEqual(self.run_sh(f"activation_via_sudo=1 {env} activation_restore_configuration").returncode, 0)
            self.assertNotEqual(self.run_sh(f'activation_via_sudo=1 {env} activation_save_configuration "{existing}"').returncode, 0)
        finally:
            sudo_stub.unlink()
        nl_dir = self.tmp / "nl_real\n"; nl_dir.mkdir(); nl_link = self.tmp / "nl_alias"; os.symlink(nl_dir, nl_link)
        tee_stub = self.write_stub("tee", 'while [ "$#" -gt 1 ]; do shift; done; printf "/trunc" > "$1"; exit 1')
        try:
            prev_paths = (snap / "paths").read_text()
            self.assertNotEqual(self.run_sh(f'{env} activation_save_configuration "{cfg_dir}/partial.conf"').returncode, 0)
            self.assertEqual(((snap / "paths").read_text(), list(snap.glob(".paths.*"))), (prev_paths, []))
        finally:
            tee_stub.unlink()
        for bad in (
            f'{env} activation_save_configuration "{cfg_dir}/sub"',
            f'{env} activation_save_configuration rel/path',
            f'{env} activation_save_configuration "$(printf "/a\\n/b")"',
            f'{env} activation_install_configuration 0644 "{src}" "{nl_link}/mod.conf"',
            f'printf "x\\n" | {env} activation_write_configuration "{nl_link}/mod.conf"',
            f'{env} activation_write_configuration ""',
            f'{env} activation_install_configuration 0644 "{src}" ""',
            "activation_restore_configuration",
        ):
            self.assertNotEqual(self.run_sh(bad).returncode, 0, bad)

    def test_core_identity_replacement_and_preflight_helpers(self):
        core = self.sysfs / "nvidia_rs"
        (core / "parameters").mkdir(parents=True); (core / "notes").mkdir(parents=True)
        (core / "parameters" / "activation_id").write_text("act-1\n")
        (core / "notes" / ".note.gnu.build-id").write_bytes(b"BID1")
        restore, tdir, log = self.tmp / "rst", self.tmp / "tdir", self.tmp / "ldr.log"
        restore.mkdir(); tdir.mkdir(); (restore / "core-build-id").write_bytes(b"BID1")
        ldr = tdir / "load_nvdriver_module.sh"
        ldr.write_text(f'#!/bin/sh\nprintf "%s\\n" "$*" >> "{log}"\n'); ldr.chmod(0o755)
        self.assertEqual((self.run_sh("activation_core_has_id act-1").returncode, self.run_sh("activation_core_has_id other").returncode, self.run_sh('activation_core_has_id ""').returncode), (0, 1, 1))
        leg = restore / "legacy-restore-pending"; leg.write_text("")
        r_mis = self.run_sh(f'activation_id=other legacy_restore_pending="{leg}" activation_remove_replacement echo ran')
        self.assertEqual((r_mis.returncode, "not activated by this install" in r_mis.stderr, "legacy core restore" in r_mis.stderr, r_mis.stdout), (1, True, True, ""))
        self.assertEqual((self.run_sh('activation_id=act-1 activation_remove_replacement printf ok').stdout, self.run_sh("activation_id=act-1 activation_remove_replacement").returncode), ("ok", 1))
        sudo_stub = self.write_stub("sudo", "exit 1")
        try:
            r_sf = self.run_sh(f'activation_via_sudo=1 activation_id=act-1 activation_remove_replacement echo ran')
            self.assertEqual((self.run_sh("activation_via_sudo=1 activation_core_has_id act-1").returncode, r_sf.returncode, "not activated" in r_sf.stderr), (2, 2, False))
        finally:
            sudo_stub.unlink()

        inst = f"{core.stat().st_dev}:{core.stat().st_ino}"
        rs_snap = restore / "restored-core-instance"; rs_snap.write_text(f"{inst}\n")
        env = f'activation_tools_dir="{tdir}" restore_dir="{restore}" previous_core_instance="{inst}" legacy_restore_pending="{leg}" restored_core_snapshot="{rs_snap}" activation_restore_target="t=1"'
        self.assertEqual((self.run_sh(f'{env} restore_activation_id=act-1 activation_previous_core_is_loaded').returncode, self.run_sh(f'{env} restore_activation_id=other activation_previous_core_is_loaded').returncode), (0, 0))
        self.assertEqual(log.read_text().splitlines(), [f"--locked --check-saved-core-options {restore} activation_id=act-1 t=1", f"--locked --check-saved-core-options {restore}  t=1"])
        (restore / "parameter.activation_id").write_text("old\n"); (core / "parameters/t").write_text("1\n")
        self.assertEqual(self.run_sh(f'{env} activation_tools_dir="{Path(__file__).resolve().parents[2] / "tools"}" restore_activation_id=act-1 activation_previous_core_is_loaded').returncode, 0)
        rs_snap.write_text("0:0\n")
        self.assertNotEqual(self.run_sh(f'{env} restore_activation_id=other activation_previous_core_is_loaded').returncode, 0)

        img = self.tmp / "ret.ko"; img.write_bytes(b"RET"); op_log = self.tmp / "ret_ops.log"
        self.write_stub("modprobe", 'echo "options nvidia_rs_dma_retention retained_dma_flr=0000:b3:00.0"')
        self.write_stub("modinfo", 'printf "retained_dma_flr:bdf\\n"')
        self.write_stub("insmod", f'printf "%s\\n" "$*" >> "{op_log}"')
        self.assertEqual(self.run_sh(f'activation_preflight_retention "{restore}" "{img}" && activation_record_replacement "{restore}" "{restore}/replacement/nvidia_rs_dma_retention.ko" && activation_load_recorded_retention "{restore}"').returncode, 0)
        self.assertEqual(((restore / "replacement" / "retention-policy").read_text(), op_log.read_text().splitlines()), ("retained_dma_flr=0000:b3:00.0\n", [f"{restore}/replacement/nvidia_rs_dma_retention.ko retained_dma_flr=0000:b3:00.0"]))
        tee_stub = self.write_stub("tee", "exit 1")
        try:
            self.assertNotEqual(self.run_sh(f'activation_preflight_retention "{restore}" "{img}"').returncode, 0)
            self.assertEqual(list((restore / "replacement").glob(".tmp.*")), [])
        finally: tee_stub.unlink()

    def test_snapshot_restore_and_recovery_helpers(self):
        restore, tdir, log = self.tmp / "rec", self.tmp / "tdir", self.tmp / "rec.log"
        restore.mkdir(); tdir.mkdir(); core = self.sysfs / "nvidia_rs"
        ldr = tdir / "load_nvdriver_module.sh"
        ldr.write_text(f'#!/bin/sh\nprintf "ldr:%s\\n" "$*" >> "{log}"\ncase "$*" in *--recover-pair*) [ -f "{restore}/no-core" ] && exit 0; mkdir -p "{core}/notes" "{core}/parameters"; printf "BID1" > "{core}/notes/.note.gnu.build-id"; case "$*" in *activation_id=restore-1*) printf "restore-1\\n" > "{core}/parameters/activation_id" ;; esac ;; esac\n')
        ldr.chmod(0o755); (restore / "no-core").write_text("")
        base = f'activation_tools_dir="{tdir}" restore_dir="{restore}" restore_activation_id=restore-1 legacy_restore_pending="{restore}/leg" restored_core_snapshot="{restore}/rs" disk_rollback_done="{restore}/done" stage_dir=- configuration_snapshot="{restore}/cfg"'
        self.assertEqual((self.run_sh(f"{base} activation_restore_snapshot").returncode, log.read_text().splitlines()), (0, [f"ldr:--locked --recover-pair {restore}"]))
        (restore / "no-core").unlink(); (restore / "core-build-id").write_bytes(b"BID1"); (restore / "parameter.activation_id").write_text("old\n"); log.unlink()
        self.assertEqual((self.run_sh(f"{base} activation_restore_snapshot").returncode, f"ldr:--locked --recover-pair {restore} activation_id=restore-1 " in log.read_text()), (0, True))
        for p in (core / "parameters/activation_id", core / "notes/.note.gnu.build-id"): p.unlink()
        (core / "parameters").rmdir(); (core / "notes").rmdir(); core.rmdir(); (restore / "parameter.activation_id").unlink(); log.unlink()
        self.assertEqual((self.run_sh(f"{base} activation_restore_snapshot").returncode, (restore / "leg").is_file(), (restore / "rs").is_file()), (0, True, True))
        self.assertEqual((self.run_sh(f"{base} journal_kind=disk activation_recover").returncode, (restore / "done").is_file()), (0, True))
        (core / "notes/.note.gnu.build-id").write_bytes(b"OTHER"); (core / "parameters/activation_id").write_text("act-new\n")
        ev = self.tmp / "ev.log"
        rec_sh = f'v() {{ echo v >> "{ev}"; }}; td() {{ echo td >> "{ev}"; rm -rf "{core}"; }}; rd() {{ echo rd >> "{ev}"; }}; {base} journal_kind=activation activation_id=act-new activation_recover v td rd'
        self.assertEqual((self.run_sh(rec_sh).returncode, ev.read_text().splitlines()), (0, ["v", "td", "v", "rd"]))

    def test_udev_reload_and_stage_reload_pair_helpers(self):
        udev_log = self.tmp / "udevadm.log"
        self.write_stub("udevadm", f'printf "%s\\n" "$*" >> "{udev_log}"')
        pci_dev = self.tmp / "sys" / "bus" / "pci" / "devices" / "0000:b3:00.0"
        pci_drv = self.tmp / "sys" / "bus" / "pci" / "drivers" / "nvidia_rs"
        pci_dev.mkdir(parents=True); pci_drv.mkdir(parents=True)
        os.symlink(pci_dev, pci_drv / "0000:b3:00.0")
        r_non = self.run_sh("activation_reload_udev_rules")
        self.assertEqual((r_non.returncode, udev_log.read_text().splitlines()), (0, ["control --reload-rules"]), r_non.stderr)
        udev_log.unlink()
        r_act = self.run_sh("activation_reload_udev_rules activation")
        self.assertEqual(
            (r_act.returncode, udev_log.read_text().splitlines()),
            (0, [
                "control --reload-rules",
                "trigger --settle --action=add --subsystem-match=nvidia-rs-compat --sysname-match=nvidiactl --sysname-match=nvidia[0-9]* --sysname-match=nvidia-rs-rmapi-gpu[0-9]* --sysname-match=nvidia-rs-uvm",
                "trigger --settle --action=add --subsystem-match=misc --sysname-match=nvidia-rs-*",
                f"trigger --settle --action=add --subsystem-match=drm --parent-match={pci_dev.resolve()} --sysname-match=card[0-9]* --sysname-match=renderD[0-9]*",
            ]),
            r_act.stderr,
        )
        self.assertNotEqual(self.run_sh('activation_snapshot_bindings() { printf "../bad 1:2\\n"; }; activation_reload_udev_rules activation').returncode, 0)
        nl_dev = self.tmp / "sys" / "bus" / "pci" / "devices" / "bad\ndev"; nl_dev.mkdir(parents=True)
        (pci_drv / "0000:b3:00.0").unlink(); os.symlink(nl_dev, pci_drv / "0000:b3:00.0")
        self.assertNotEqual(self.run_sh("activation_reload_udev_rules activation").returncode, 0)
        (pci_drv / "0000:b3:00.0").unlink(); os.symlink(pci_dev, pci_drv / "0000:b3:00.0")
        sudo_stub = self.write_stub("sudo", "exit 1")
        try:
            self.assertNotEqual(self.run_sh("activation_via_sudo=1 activation_reload_udev_rules activation").returncode, 0)
        finally:
            sudo_stub.unlink()

        src, dst = self.tmp / "stage_src", self.tmp / "stage_dst"
        src.mkdir(); core = src / "nvidia_rs.ko"; ret = src / "nvidia_rs_dma_retention.ko"
        for bad in ("activation_stage_reload_pair", f'activation_stage_reload_pair "" "{dst}"', f'activation_stage_reload_pair "{core}" ""', f'activation_stage_reload_pair "{core}" "{dst}"'):
            self.assertNotEqual(self.run_sh(bad).returncode, 0, bad)
        self.assertFalse(dst.exists())
        core.write_bytes(b"CORE")
        r_no_ret = self.run_sh(f'activation_stage_reload_pair "{core}" "{dst}"')
        self.assertEqual((r_no_ret.returncode, "cannot read staged nvidia_rs_dma_retention" in r_no_ret.stderr, dst.exists()), (1, True, False))
        ret.write_bytes(b"RET")
        cp_stub = self.write_stub("cp", "exit 7")
        try:
            self.assertEqual((self.run_sh(f'activation_stage_reload_pair "{core}" "{dst}"').returncode, dst.exists()), (7, False))
        finally:
            cp_stub.unlink()
        r_ok = self.run_sh(f'activation_stage_reload_pair "{core}" "{dst}"')
        self.assertEqual((r_ok.returncode, (dst / "nvidia_rs.ko").read_bytes(), (dst / "nvidia_rs_dma_retention.ko").read_bytes()), (0, b"CORE", b"RET"), r_ok.stderr)
        self.assertNotEqual(self.run_sh(f'activation_stage_reload_pair "{core}" "{dst}"').returncode, 0)

    def test_restore_pair_dependencies_and_activation_helpers(self):
        dep_log, ins_log = self.tmp / "dep.log", self.tmp / "ins.log"
        self.write_stub("objcopy", 'while [ "$#" -gt 2 ]; do shift; done; cat -- "$1" > "$2"')
        self.write_stub("modinfo", 'if [ "$1" = -F ]; then printf "drm,,nvidia_rs_dma_retention,nvidia-rs-dma-retention,i2c_core\\n"; else printf "uvm_sysfs_compat:c\\n"; fi')
        self.write_stub("modprobe", f'if [ "$1" = -c ]; then exit 0; fi; printf "%s\\n" "$*" >> "{dep_log}"')
        self.write_stub("insmod", f'printf "%s\\n" "$*" >> "{ins_log}"')

        r_dep = self.run_sh("load_core_dependencies /m/nvidia_rs.ko")
        self.assertEqual((r_dep.returncode, dep_log.read_text().splitlines()), (0, ["-- drm", "-- i2c_core"]), r_dep.stderr)
        for bad in ("load_core_dependencies", 'load_core_dependencies ""', "load_core_dependencies a b"):
            self.assertNotEqual(self.run_sh(bad).returncode, 0, bad)

        snap = self.tmp / "snap"; snap.mkdir()
        (snap / "core-build-id").write_bytes(b"CORE-BID"); (snap / "nvidia_rs.ko").write_bytes(b"CORE-BID")
        (snap / "no-retention").write_text(""); (snap / "parameter.debug").write_text("1\n")
        r_rp = self.run_sh(f'activation_restore_pair "{snap}" "override=1" "target=2"')
        self.assertEqual((r_rp.returncode, "previous nvidia_rs core restored" in r_rp.stderr, ins_log.read_text().splitlines()), (0, True, [f"{snap}/nvidia_rs.ko debug=1 override=1 target=2"]), r_rp.stderr)
        (snap / "nvidia_rs.ko").write_bytes(b"WRONG")
        r_fail = self.run_sh(f'activation_restore_pair "{snap}"')
        self.assertEqual((r_fail.returncode, "could not be restored" in r_fail.stderr), (1, True))
        (snap / "core-build-id").unlink()
        self.assertNotEqual(self.run_sh(f'activation_restore_pair "{snap}"').returncode, 0)
        (snap / "no-core").write_text("")
        self.assertEqual(self.run_sh(f'activation_restore_pair "{snap}"').returncode, 0)
        (snap / "no-core").unlink(); (snap / "core-build-id").write_bytes(b"CORE-BID")
        (self.sysfs / "nvidia_rs").mkdir(parents=True)
        self.assertEqual(self.run_sh(f'activation_restore_pair "{snap}"').returncode, 0)
        sudo_stub = self.write_stub("sudo", "exit 1")
        try:
            self.assertNotEqual(self.run_sh(f'activation_via_sudo=1 activation_restore_pair "{snap}"').returncode, 0)
        finally:
            sudo_stub.unlink()

        (snap / "replacement").mkdir(); (snap / "replacement" / "nvidia_rs_dma_retention.ko").write_bytes(b"RET-BID")
        (snap / "replacement" / "retention-policy").write_text("\n")
        core_mod = self.tmp / "new_core.ko"; core_mod.write_bytes(b"NEW-CORE")
        dep_log.unlink(); ins_log.unlink()
        r_act = self.run_sh(f'activation_activate_snapshot "{snap}" "{core_mod}" runtime_engines=1')
        self.assertEqual(
            (r_act.returncode, dep_log.read_text().splitlines(), ins_log.read_text().splitlines()),
            (0, ["-- drm", "-- i2c_core"], [f"{snap}/replacement/nvidia_rs_dma_retention.ko", f"{core_mod} runtime_engines=1"]),
            r_act.stderr,
        )
        for bad in ("activation_activate_snapshot", f'activation_activate_snapshot "{snap}"', 'activation_activate_snapshot "" /m', "activation_activate_recorded_core", f'activation_activate_recorded_core "{snap}"'):
            self.assertNotEqual(self.run_sh(bad).returncode, 0, bad)

        loader = ROOT / "tools" / "load_nvdriver_module.sh"
        ins_log.unlink()
        for argv in (["--locked", "--recover-pair", str(snap)], ["--locked", "--replace-retention", str(snap), str(core_mod), "k=1"]):
            proc = subprocess.run(["sh", str(loader), *argv], env=self.base_env, text=True, capture_output=True)
            self.assertEqual(proc.returncode, 0, (argv, proc.stderr))
        self.assertEqual(ins_log.read_text().splitlines(), [f"{snap}/replacement/nvidia_rs_dma_retention.ko", f"{core_mod} k=1"])

    def test_pair_transaction_and_load_from_path(self):
        ins_log, rm_log, dep_log = self.tmp / "ins.log", self.tmp / "rm.log", self.tmp / "dep.log"
        ret_sysfs = self.sysfs / "nvidia_rs_dma_retention"
        self.write_stub("objcopy", 'while [ "$#" -gt 2 ]; do shift; done; cat -- "$1" > "$2"')
        self.write_stub("modinfo", 'if [ "$1" = -F ]; then printf "drm,nvidia_rs_dma_retention\\n"; else printf "\\n"; fi')
        self.write_stub("modprobe", f'if [ "$1" = -c ]; then printf "%s\\n" "${{TEST_MODPROBE_CFG:-}}"; exit 0; fi; printf "%s\\n" "$*" >> "{dep_log}"')
        self.write_stub("insmod", f'printf "%s\\n" "$*" >> "{ins_log}"; mkdir -p "{ret_sysfs}/notes" "{ret_sysfs}/parameters"; cp -- "$1" "{ret_sysfs}/notes/.note.gnu.build-id"; printf "0\\n" > "{ret_sysfs}/refcnt"; printf "\\n" > "{ret_sysfs}/parameters/retained_dma_flr"')
        self.write_stub("rmmod", f'printf "%s\\n" "$*" >> "{rm_log}"; rm -rf "{ret_sysfs}"')
        mod_dir = self.tmp / "mods"; mod_dir.mkdir()
        core, ret = mod_dir / "nvidia_rs.ko", mod_dir / "nvidia_rs_dma_retention.ko"
        core.write_bytes(b"CORE-BID"); ret.write_bytes(b"RET-BID")

        for bad in ("load_dma_retention_pair", "activate_dma_retention_pair a", "activate_dma_retention_pair_preserving a", "activate_dma_retention_pair_transaction load a", "activation_load_from_path"):
            self.assertNotEqual(self.run_sh(bad).returncode, 0, bad)

        r_ok = self.run_sh(f'load_dma_retention_pair "{ret}" printf "core:%s\\n" ok')
        self.assertEqual((r_ok.returncode, r_ok.stdout.strip(), ins_log.read_text().splitlines()), (0, "core:ok", [str(ret)]), r_ok.stderr)

        (ret_sysfs / "parameters" / "retained_dma_flr").write_text("0000:00:00.0\n")
        cfg = {"TEST_MODPROBE_CFG": "options nvidia_rs_dma_retention retained_dma_flr=0000:b3:00.0"}
        r_pol = self.run_sh(f'activate_dma_retention_pair_preserving "{ret}" sh -c "exit 9"', cfg)
        self.assertEqual((r_pol.returncode, (ret_sysfs / "parameters" / "retained_dma_flr").read_bytes().rstrip(b"\0\n")), (9, b"0000:00:00.0"), r_pol.stderr)
        r_unloaded = self.run_sh(f'activate_dma_retention_pair_preserving "{ret}" sh -c \'rm -rf "{ret_sysfs}"; exit 8\'', cfg)
        self.assertEqual((r_unloaded.returncode, "could not restore DMA retention policy" in r_unloaded.stderr), (8, True))

        ins_log.unlink()
        r_rm = self.run_sh(f'activate_dma_retention_pair "{ret}" sh -c "exit 7"')
        self.assertEqual((r_rm.returncode, rm_log.read_text().splitlines(), ret_sysfs.exists()), (7, ["nvidia_rs_dma_retention"], False), r_rm.stderr)
        self.write_stub("rmmod", "exit 1")
        r_rm_fail = self.run_sh(f'activate_dma_retention_pair "{ret}" sh -c "exit 6"')
        self.assertEqual((r_rm_fail.returncode, "could not remove DMA retention" in r_rm_fail.stderr), (6, True))

        self.write_stub("insmod", f'printf "%s\\n" "$*" >> "{ins_log}"')
        ins_log.unlink(); rm_log.unlink()
        (ret_sysfs / "notes" / ".note.gnu.build-id").write_bytes(b"RET-BID")
        r_path = self.run_sh(f'activation_load_from_path "{core}" runtime_engines=1')
        self.assertEqual((r_path.returncode, dep_log.read_text().splitlines(), ins_log.read_text().splitlines()), (0, ["-- drm"], [f"-- {core} runtime_engines=1"]), r_path.stderr)

    def test_activation_load_staged_and_loader_dispatch(self):
        ins_log = self.tmp / "ins.log"
        self.write_stub("objcopy", 'while [ "$#" -gt 2 ]; do shift; done; cat -- "$1" > "$2"')
        self.write_stub("modinfo", 'if [ "$1" = -F ]; then printf "drm\\n"; else printf "uvm_sysfs_compat:c\\n"; fi')
        self.write_stub("modprobe", 'exit 0')
        self.write_stub("insmod", f'printf "%s\\n" "$*" >> "{ins_log}"')

        tdir = self.tmp / "tools"; tdir.mkdir()
        (tdir / "dma_retention_module.sh").write_bytes(HELPER.read_bytes())
        ldr = tdir / "load_nvdriver_module.sh"
        ldr.write_bytes((ROOT / "tools" / "load_nvdriver_module.sh").read_bytes()); ldr.chmod(0o755)
        core_b, ret_b = b"STAGED-CORE", b"STAGED-RET"
        (tdir / "nvidia_rs.ko").write_bytes(core_b); (tdir / "nvidia_rs_dma_retention.ko").write_bytes(ret_b)
        (tdir / "dma-retention-pair.sha256").write_text(f"{hashlib.sha256(core_b).hexdigest()}  nvidia_rs.ko\n{hashlib.sha256(ret_b).hexdigest()}  nvidia_rs_dma_retention.ko\n")

        for bad in ("activation_load_staged", f'activation_load_staged "{tdir}" --bogus', f'activation_load_staged "{tdir}" --staged --rollback-snapshot'):
            self.assertNotEqual(self.run_sh(bad).returncode, 0, bad)

        r_ret = subprocess.run(["sh", str(ldr), "--locked", "--retention"], env=self.base_env, text=True, capture_output=True)
        r_stg = subprocess.run(["sh", str(ldr), "--locked", "--staged", "k=1"], env=self.base_env, text=True, capture_output=True)
        r_pth = subprocess.run(["sh", str(ldr), "--locked", str(tdir / "nvidia_rs.ko"), "k=2"], env=self.base_env, text=True, capture_output=True)
        self.assertEqual((r_ret.returncode, r_stg.returncode, r_pth.returncode), (0, 0, 0), (r_ret.stderr, r_stg.stderr, r_pth.stderr))
        lines = ins_log.read_text().splitlines()
        self.assertEqual(len(lines), 5)
        self.assertTrue(lines[0].endswith("/nvidia_rs_dma_retention.ko") and lines[2].endswith("/nvidia_rs.ko k=1"))
        self.assertEqual(lines[4], f"-- {tdir}/nvidia_rs.ko k=2")

        snap = self.tmp / "snap"; (snap / "replacement").mkdir(parents=True)
        (snap / "no-retention").write_text(""); (snap / "replacement" / "retention-policy").write_text("\n")
        (snap / "replacement" / "nvidia_rs_dma_retention.ko").write_bytes(ret_b)
        ins_log.unlink()
        r_rb = self.run_sh(f'activation_load_staged "{tdir}" --staged --rollback-snapshot "{snap}" a=1')
        r_rb_ret = self.run_sh(f'activation_load_staged "{tdir}" --retention --rollback-snapshot "{snap}"')
        self.assertEqual((r_rb.returncode, r_rb_ret.returncode), (0, 0), (r_rb.stderr, r_rb_ret.stderr))
        self.assertEqual(ins_log.read_text().splitlines()[0], f"{snap}/replacement/nvidia_rs_dma_retention.ko")

        (tdir / "nvidia_rs_dma_retention.ko").unlink()
        ret_gz = gzip.compress(ret_b); (tdir / "nvidia_rs_dma_retention.ko.gz").write_bytes(ret_gz)
        (tdir / "dma-retention-pair.sha256").write_text(f"{hashlib.sha256(core_b).hexdigest()}  nvidia_rs.ko\n{hashlib.sha256(ret_gz).hexdigest()}  nvidia_rs_dma_retention.ko.gz\n")
        (snap / "replacement" / "nvidia_rs_dma_retention.ko").write_bytes(b"DIFF")
        r_diff = self.run_sh(f'activation_load_staged "{tdir}" --staged --rollback-snapshot "{snap}"')
        self.assertEqual((r_diff.returncode, "differs from the activation record" in r_diff.stderr), (1, True))
        (snap / "replacement" / "nvidia_rs_dma_retention.ko").write_bytes(ret_b)
        (self.sysfs / "nvidia_rs_dma_retention" / "notes").mkdir(parents=True)
        (self.sysfs / "nvidia_rs_dma_retention" / "notes" / ".note.gnu.build-id").write_bytes(ret_b)
        r_env = self.run_sh(f'activation_load_staged "{tdir}" --retention', {"NVDRIVER_ACTIVATION_SNAPSHOT": str(snap)})
        self.assertEqual(r_env.returncode, 0, r_env.stderr)

    def test_begin_journal_check_core_and_stage_transaction(self):
        restore, stage, install = self.tmp / "restore", self.tmp / "stage", self.tmp / "install"
        restore.mkdir(); stage.mkdir(); install.mkdir()
        (stage / "ver").write_text("new\n"); (install / "ver").write_text("old\n")
        for bad in (
            'journal_kind=bogus stage_dir=- activation_begin_journal',
            f'activation_configure_journal "{restore}" && stage_dir="" activation_begin_journal',
            f'activation_configure_journal "{restore}" && stage_dir="{stage}" INSTALL_DIR="" activation_begin_journal',
            'journal_kind=activation stage_dir=- restore_dir="" activation_begin_journal',
            f'activation_configure_journal "{restore}" && journal_kind=disk stage_dir=- activation_begin_journal',
            f'activation_configure_journal "{restore}" && stage_dir=- activation_begin_journal',
        ):
            self.assertNotEqual(self.run_sh(bad).returncode, 0, bad)
        s_st, i_st = stage.stat(), install.stat()
        r_disk = self.run_sh(f'activation_configure_journal "{restore}" dev-reload && journal_kind=disk stage_dir="{stage}" INSTALL_DIR="{install}" && activation_begin_journal && activation_read_journal && printf "%s|%s|%s\\n" "$journal_kind" "$staged_identity" "$previous_identity"')
        self.assertEqual((r_disk.returncode, r_disk.stdout.strip()), (0, f"disk|{s_st.st_dev}:{s_st.st_ino}|{i_st.st_dev}:{i_st.st_ino}"), r_disk.stderr)

        (restore / "current").mkdir(); (restore / "current" / "core-instance").write_text("-\n")
        r_dash = self.run_sh(f'activation_configure_journal "{restore}" dev-reload && stage_dir=- && activation_begin_journal && activation_read_journal && printf "%s|%s|%s|%s|%s\\n" "$stage_dir" "$staged_identity" "$previous_identity" "$previous_core_instance" "$activation_id"')
        self.assertEqual(r_dash.returncode, 0, r_dash.stderr)
        sd, si, pi, pci, aid = r_dash.stdout.strip().split("|")
        self.assertEqual((sd, si, pi, pci, len(aid)), ("-", "-", "-", "-", 32))

        self.assertEqual(self.run_sh('previous_core_instance=- activation_check_previous_core').returncode, 0)
        self.assertNotEqual(self.run_sh('previous_core_instance="" activation_check_previous_core').returncode, 0)
        core = self.sysfs / "nvidia_rs"; (core / "notes").mkdir(parents=True)
        (core / "notes" / ".note.gnu.build-id").write_bytes(b"CORE-BID")
        r_loaded = self.run_sh('previous_core_instance=- activation_check_previous_core')
        self.assertEqual((r_loaded.returncode, "differs from the activation snapshot" in r_loaded.stderr), (1, True))
        sudo_stub = self.write_stub("sudo", "exit 1")
        try:
            r_sudo = self.run_sh('activation_via_sudo=1 previous_core_instance=- activation_check_previous_core')
            self.assertNotEqual(r_sudo.returncode, 0); self.assertNotIn("differs from the activation snapshot", r_sudo.stderr)
            self.assertNotEqual(self.run_sh(f'activation_via_sudo=1 activation_configure_journal "{restore}" && stage_dir=- && activation_via_sudo=1 activation_begin_journal').returncode, 0)
        finally:
            sudo_stub.unlink()

        c_st = core.stat(); c_id = f"{c_st.st_dev}:{c_st.st_ino}"
        (restore / "current" / "core-build-id").write_bytes(b"CORE-BID"); (restore / "current" / "core-instance").write_text(f"{c_id}\n")
        tdir = self.tmp / "tools"; tdir.mkdir(); (tdir / "load_nvdriver_module.sh").write_text("#!/bin/sh\nexit 0\n")
        self.assertEqual(self.run_sh(f'activation_tools_dir="{tdir}" restore_dir="{restore}" previous_core_instance="{c_id}" activation_check_previous_core').returncode, 0)
        (restore / "current" / "core-build-id").write_bytes(b"WRONG")
        r_mis = self.run_sh(f'activation_tools_dir="{tdir}" restore_dir="{restore}" previous_core_instance="{c_id}" activation_check_previous_core')
        self.assertEqual((r_mis.returncode, "differs from the activation snapshot" in r_mis.stderr), (1, True))

        for bad in ("activation_stage_transaction", 'activation_stage_transaction ""'):
            self.assertNotEqual(self.run_sh(bad).returncode, 0, bad)
        r_abort = self.run_sh(f'activation_tools_dir="{tdir}" activation_configure_journal "{restore}" dev-reload && stage_dir="{stage}" INSTALL_DIR="{install}" && activation_stage_transaction printf "RAN\\n"')
        self.assertEqual((r_abort.returncode, r_abort.stdout, (install / "ver").read_text()), (1, "", "old\n"))
        (restore / "current" / "core-build-id").write_bytes(b"CORE-BID")
        r_tx = self.run_sh(f'activation_tools_dir="{tdir}" activation_configure_journal "{restore}" dev-reload && stage_dir="{stage}" INSTALL_DIR="{install}" && activation_stage_transaction sh -c \'printf "cb:%s\\n" "$(cat "$1/ver")"\' _ "{install}" && printf "id:%s\\n" "$activation_id"')
        lines = r_tx.stdout.splitlines()
        self.assertEqual((r_tx.returncode, lines[0], len(lines[1]), (install / "ver").read_text(), (stage / "ver").read_text()), (0, "cb:new", 35, "new\n", "old\n"), r_tx.stderr)
        r_dtx = self.run_sh(f'activation_configure_journal "{restore}" dev-reload && journal_kind=disk stage_dir="{stage}" INSTALL_DIR="{install}" && activation_stage_transaction printf "disk-ok\\n"')
        self.assertEqual((r_dtx.returncode, r_dtx.stdout.strip(), (install / "ver").read_text()), (0, "disk-ok", "old\n"), r_dtx.stderr)

    def test_sudo_dma_retention_lock_helpers(self):
        lock_path, tmp_sub, tdir = self.run_dir / "dma-retention.lock", self.tmp / "locktmp", ROOT / "tools"
        tmp_sub.mkdir(); env = {"TMPDIR": str(tmp_sub)}
        self.write_stub("sudo", 'if [ "${1:-}" = -n ]; then shift; fi; exec "$@"')
        r_ok = self.run_sh(f'cd "{self.tmp}" && activation_tools_dir="{tdir}" && acquire_sudo_dma_retention_lock && [ -n "$lock_holder_pid" ] && ! (true <&9) 2>/dev/null && ! flock -x -n "{lock_path}" true && release_sudo_dma_retention_lock && [ -z "$lock_holder_pid" ] && ! (true >&8) 2>/dev/null && flock -x -n "{lock_path}" true && release_sudo_dma_retention_lock && printf "ok\\n"', env)
        self.assertEqual((r_ok.returncode, r_ok.stdout.strip(), list(tmp_sub.iterdir())), (0, "ok", []), r_ok.stderr)

        unsafe = self.tmp / "unsafe-tools"; unsafe.mkdir(); unsafe.chmod(0o777)
        (unsafe / "dma_retention_module.sh").write_text((tdir / "dma_retention_module.sh").read_text())
        r_unsafe = self.run_sh(f'activation_tools_dir="{unsafe}" acquire_sudo_dma_retention_lock', env)
        self.assertEqual((r_unsafe.returncode, "root-owned" in r_unsafe.stderr, list(tmp_sub.iterdir())), (1, True, []))
        unsafe_anc = self.tmp / "unsafe-anc"; sub = unsafe_anc / "tools"; sub.mkdir(parents=True); unsafe_anc.chmod(0o777)
        (sub / "dma_retention_module.sh").write_text((tdir / "dma_retention_module.sh").read_text())
        r_anc = self.run_sh(f'activation_tools_dir="{sub}" acquire_sudo_dma_retention_lock', env)
        self.assertEqual((r_anc.returncode, "root-owned" in r_anc.stderr, list(tmp_sub.iterdir())), (1, True, []))

        (self.run_dir / "activation.pending").write_text("")
        self.assertEqual((self.run_sh(f'activation_tools_dir="{tdir}" acquire_sudo_dma_retention_lock', env).returncode, list(tmp_sub.iterdir())), (1, []))
        self.assertEqual((self.run_sh(f'activation_tools_dir="{tdir}" && acquire_sudo_dma_retention_lock --recovery && release_sudo_dma_retention_lock', env).returncode, list(tmp_sub.iterdir())), (0, []))
        (self.run_dir / "activation.pending").unlink()

        with open(lock_path, "r") as fh:
            fcntl.flock(fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            try:
                self.assertEqual((self.run_sh(f'activation_tools_dir="{tdir}" acquire_sudo_dma_retention_lock', env).returncode, list(tmp_sub.iterdir())), (1, []))
            finally:
                fcntl.flock(fh.fileno(), fcntl.LOCK_UN)

        for bad in (f'activation_tools_dir="{tdir}" acquire_sudo_dma_retention_lock --bogus', 'activation_tools_dir=/nonexistent acquire_sudo_dma_retention_lock'):
            self.assertNotEqual(self.run_sh(bad, env).returncode, 0, bad)
        mkfifo_stub = self.write_stub("mkfifo", "exit 1")
        try:
            self.assertEqual((self.run_sh(f'activation_tools_dir="{tdir}" acquire_sudo_dma_retention_lock', env).returncode, list(tmp_sub.iterdir())), (1, []))
        finally:
            mkfifo_stub.unlink()
        self.write_stub("sudo", "exit 1")
        self.assertEqual((self.run_sh(f'activation_tools_dir="{tdir}" acquire_sudo_dma_retention_lock', env).returncode, list(tmp_sub.iterdir())), (1, []))


if __name__ == "__main__":
    unittest.main()
