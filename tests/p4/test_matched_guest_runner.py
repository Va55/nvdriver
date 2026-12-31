#!/usr/bin/env python3
"""Offline unit tests for tests/p4/run_matched_guest.sh shutdown and GPU-hold checks."""

import fcntl, hashlib, os, re, select, signal, subprocess, tempfile, time, unittest
from pathlib import Path
RUNNER_SH, TEST_BDF = Path(__file__).resolve().parent / "run_matched_guest.sh", "0000:01:00.0"
MODE_RUST = "P4_MODE=rust KERNEL=5.15.0-204-generic BDF=0000:01:00.0\r\n"
CLEAN_CUDA_LOG = MODE_RUST + "P4_CUDA_PASS\r\nP4_TEARDOWN_EXIT=0\r\nP4_GUEST_EXIT=0\r\n[   51.367625] ACPI: PM: Preparing to enter system sleep state S5\r\n[   51.369735] reboot: Power down\r\n"


class MatchedGuestRunnerTest(unittest.TestCase):
    def _run_bash(self, script: str, hold_dir: Path | None, *args: str, pass_fds: tuple[int, ...] = (), extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
        env = dict(os.environ) | (extra_env or {})
        set_hold = f'hold_dir="{hold_dir}"\n' if hold_dir is not None else ""
        return subprocess.run(["bash", "-euo", "pipefail", "-c", f'source "{RUNNER_SH}"\n{set_hold}{script}', "test", *args],
                              capture_output=True, text=True, env=env, pass_fds=pass_fds, check=False)

    def _run_verify_case(self, log_text: str, *, mode: str = "cuda-rust", qemu_rc: int | str = 0, tee_rc: int | str = 0, bdf: str = TEST_BDF, prelude: str = "") -> tuple[subprocess.CompletedProcess[str], Path, Path]:
        tmp = Path(self.enterContext(tempfile.TemporaryDirectory())); hold_dir, log_path = tmp / "hold", tmp / "guest.log"
        log_path.write_text(log_text, encoding="utf-8")
        body = f'read_host_tainted() {{ printf "0\\n"; }}\n{prelude}\nif [ -n "$5" ]; then acquire_gpu_hold "$5" "$1" "$2"; fi\nverify_matched_guest_run "$1" "$2" "$3" "$4" "$5"\n'
        return self._run_bash(body, hold_dir, mode, str(log_path), str(qemu_rc), str(tee_rc), bdf), hold_dir / f"{bdf}.hold", log_path

    def test_clean_shutdown_releases_gpu_hold(self) -> None:
        proc, hold_file, log_path = self._run_verify_case(CLEAN_CUDA_LOG)
        self.assertEqual(proc.returncode, 0, proc.stderr); self.assertFalse(hold_file.exists())
        self.assertIn("P4_QEMU_EXIT=0\n", log_path.read_text(encoding="utf-8"))
    def test_failed_shutdown_and_incomplete_cases_keep_gpu_on_hold(self) -> None:
        base = MODE_RUST + "P4_CUDA_PASS\nP4_TEARDOWN_EXIT=0\nP4_GUEST_EXIT=0\n"
        cases = [
            ("poweroff_failed", base, 0, 0, "missing_guest_shutdown"), ("sysrq_reset", base + "[ 51.6] sysrq: Resetting\n", 0, 0, "missing_guest_shutdown"),
            ("reset_before_pd", base + "[ 51.2] sysrq: Resetting\n[ 51.3] reboot: Power down\n", 0, 0, "unexpected_guest_reset"), ("reset_after_pd", CLEAN_CUDA_LOG + "[ 51.6] sysrq: Resetting\n", 0, 0, "unexpected_guest_reset"),
            ("swapped_mode", CLEAN_CUDA_LOG.replace("P4_MODE=rust", "P4_MODE=stock"), 0, 0, "mismatched_mode_marker"), ("mode_after_pass", "P4_CUDA_PASS\n" + MODE_RUST + "P4_TEARDOWN_EXIT=0\nP4_GUEST_EXIT=0\n[ 51.3] reboot: Power down\n", 0, 0, "out_of_order_shutdown_evidence"),
            ("timeout_124", CLEAN_CUDA_LOG, 124, 0, "qemu_timeout"), ("sigkill_137", CLEAN_CUDA_LOG, 137, 0, "qemu_timeout"), ("qemu_rc_17", CLEAN_CUDA_LOG, 17, 0, "qemu_nonzero_exit"), ("tee_failed", CLEAN_CUDA_LOG, 0, 1, "serial_recorder_failed"),
            ("no_teardown", MODE_RUST + "P4_CUDA_PASS\nP4_GUEST_EXIT=0\n[ 51.3] reboot: Power down\n", 0, 0, "missing_teardown_receipt"), ("bad_then_ok_teardown", "P4_TEARDOWN_EXIT=1\n" + CLEAN_CUDA_LOG, 0, 0, "missing_teardown_receipt"),
            ("no_guest_exit", MODE_RUST + "P4_CUDA_PASS\nP4_TEARDOWN_EXIT=0\n[ 51.3] reboot: Power down\n", 0, 0, "missing_guest_receipt"), ("no_pass_marker", MODE_RUST + "P4_TEARDOWN_EXIT=0\nP4_GUEST_EXIT=0\n[ 51.3] reboot: Power down\n", 0, 0, "missing_pass_marker"),
            ("out_of_order", MODE_RUST + "P4_CUDA_PASS\nP4_TEARDOWN_EXIT=0\n[ 51.3] reboot: Power down\nP4_GUEST_EXIT=0\n", 0, 0, "out_of_order_shutdown_evidence"),
        ]
        for label, log_text, qemu_rc, tee_rc, reason in cases:
            with self.subTest(label):
                proc, hold_file, _ = self._run_verify_case(log_text, qemu_rc=qemu_rc, tee_rc=tee_rc)
                self.assertNotEqual(proc.returncode, 0); self.assertTrue(hold_file.exists(), label)
                hold_text = hold_file.read_text(encoding="utf-8"); self.assertIn("status=incomplete\n", hold_text); self.assertIn(f"reason={reason}\n", hold_text)

    def test_held_gpu_blocks_subsequent_launch(self) -> None:
        _, hold_file, _ = self._run_verify_case(MODE_RUST + "P4_CUDA_PASS\nP4_TEARDOWN_EXIT=0\nP4_GUEST_EXIT=0\n")
        proc = self._run_bash('require_gpu_not_held "$1"', hold_file.parent, TEST_BDF)
        self.assertNotEqual(proc.returncode, 0); self.assertIn("on hold for recovery", proc.stderr)
        expected = "/var/tmp/nvdriver-p4-holds"
        for var in ("P4_GUEST_DIR", "P4_ACCEPT_DIR", "P4_HOLD_DIR"):
            p_a, p_b = (self._run_bash('cd /tmp; source "$1"; printf %s "$hold_dir"', None, str(RUNNER_SH), extra_env={var: f"/tmp/d{s}"}) for s in ("A", "B"))
            self.assertEqual((p_a.returncode, p_b.returncode, p_a.stdout, p_b.stdout), (0, 0, expected, expected))
    def test_preflight_mode_checks_shutdown_and_mode_without_creating_hold(self) -> None:
        ok_log = "P4_MODE=preflight-rust KERNEL=5.15 BDF=none\nP4_PREFLIGHT_PASS\nP4_TEARDOWN_EXIT=0\nP4_GUEST_EXIT=0\n[   9.1] reboot: Power down\n"
        proc_ok, hold_ok, _ = self._run_verify_case(ok_log, mode="cuda-preflight-rust", bdf="")
        self.assertEqual(proc_ok.returncode, 0, proc_ok.stderr); self.assertFalse(hold_ok.parent.exists())
        for bad_log in (ok_log.replace("reboot: Power down\n", ""), ok_log.replace("preflight-rust", "preflight-stock")):
            proc_bad, hold_bad, _ = self._run_verify_case(bad_log, mode="cuda-preflight-rust", bdf="")
            self.assertNotEqual(proc_bad.returncode, 0); self.assertFalse(hold_bad.parent.exists())
    def test_parser_failure_timeout_validation_and_blocked_recorder(self) -> None:
        proc, hold_file, _ = self._run_verify_case(CLEAN_CUDA_LOG, prelude="awk() { return 2; }")
        self.assertNotEqual(proc.returncode, 0); self.assertIn("reason=serial_validation_failed\n", hold_file.read_text(encoding="utf-8"))
        for bad_q, bad_t, exp in (("", "0", "qemu_nonzero_exit"), ("0", "", "serial_recorder_failed"), ("0", "9" * 40, "serial_recorder_failed"), ("256", "0", "qemu_nonzero_exit")):
            p_m, h_m, _ = self._run_verify_case(CLEAN_CUDA_LOG, qemu_rc=bad_q, tee_rc=bad_t)
            self.assertNotEqual(p_m.returncode, 0); self.assertIn(f"reason={exp}\n", h_m.read_text(encoding="utf-8"))
        p_oops, h_oops, _ = self._run_verify_case(CLEAN_CUDA_LOG, prelude='read_host_tainted() { printf "128\\n"; }')
        self.assertNotEqual(p_oops.returncode, 0); self.assertIn("reason=host_unhealthy\n", h_oops.read_text(encoding="utf-8"))
        tmp_t = Path(self.enterContext(tempfile.TemporaryDirectory())); fake_t = tmp_t / "fake_taint"; fake_t.write_text("128\n", encoding="utf-8")
        p_ign = self._run_bash('cat() { printf "%s" "$1"; }; read_host_tainted', None, extra_env={"P4_HOST_TAINT_PATH": str(fake_t)})
        self.assertEqual((p_ign.returncode, p_ign.stdout), (0, "/proc/sys/kernel/tainted"))
        for label, stub in (("trunc", 'timeout() { printf "0\\n" > "$9"; return 0; }'), ("multi", 'timeout() { printf "0 0\\n17 2\\n" > "$9"; return 0; }'), ("big", 'timeout() { printf "0 %s\\n" "' + "9" * 40 + '" > "$9"; return 0; }'), ("wrap9", 'timeout() { printf "0 0\\n" > "$9"; return 9; }')):
            tmp_w = Path(self.enterContext(tempfile.TemporaryDirectory())); lg = tmp_w / "guest.log"; lg.write_text(CLEAN_CUDA_LOG, encoding="utf-8")
            pw = self._run_bash(f'read_host_tainted() {{ printf "0\\n"; }}\nps() {{ printf "S init\\n"; }}\n{stub}\nacquire_gpu_hold "$1" cuda-rust "$2"\nrun_bounded_pipeline 1 "$2" true\nverify_matched_guest_run cuda-rust "$2" "$PIPE_QEMU_RC" "$PIPE_TEE_RC" "$1"\n', tmp_w / "hold", TEST_BDF, str(lg))
            self.assertNotEqual(pw.returncode, 0, label); self.assertIn("reason=qemu_nonzero_exit\n", (tmp_w / "hold" / f"{TEST_BDF}.hold").read_text(encoding="utf-8"), label)
        tmp_m = Path(self.enterContext(tempfile.TemporaryDirectory())); f_a, f_b, f_e, f_cr, m_a = tmp_m / "a.img", tmp_m / "b.img", tmp_m / r"x\n.img", tmp_m / "cr\r.img", tmp_m / "inputs.sha256"
        f_a.write_text("a"); f_b.write_text("b"); f_e.write_text("e"); f_cr.write_text("c"); m_a.write_bytes(f"{'0'*64}  {f_a}\n\\{'a'*64}  {str(tmp_m)}/x\\\\n.img\n{'b'*64}  {tmp_m}/cr\r.img\n{'c'*64}  target/p4-validation/guest-share/firmware/gp10x.fw\n".encode("utf-8"))
        self.assertEqual(self._run_bash('verify_launch_inputs "$1" "$2" "$3" "$4" "$5"', None, str(tmp_m), str(m_a), str(f_a), str(f_e), str(f_cr)).returncode, 0)
        self.assertEqual((self._run_bash('repo="$1"; manifest_digest "$2" "$3"', None, str(tmp_m), str(m_a), str(tmp_m / "target/p4-validation/guest-share/firmware/gp10x.fw")).stdout, self._run_bash('repo="$1"; manifest_digest "$2" "$3"', None, str(tmp_m), str(m_a), str(f_cr)).stdout), ("c" * 64, "b" * 64))
        self.assertNotEqual(self._run_bash('verify_launch_inputs "$1" "$2" "$3"', None, str(tmp_m), str(m_a), str(f_b)).returncode, 0); m_a.write_text(f"{'g'*64}  {f_a}\n", encoding="utf-8")
        self.assertNotEqual(self._run_bash('verify_launch_inputs "$1" "$2" "$3"', None, str(tmp_m), str(m_a), str(f_a)).returncode, 0)
        bad_hold, sym_anc, mut_anc = tmp_m / "bad_hold", tmp_m / "sym_anc", tmp_m / "mut_anc"; bad_hold.mkdir(); bad_hold.chmod(0o777); sym_anc.symlink_to(tmp_m); mut_anc.mkdir(); mut_anc.chmod(0o777)
        for bad_d in (bad_hold, sym_anc / "hold", mut_anc / "hold", Path("relative/hold")): self.assertNotEqual(self._run_bash('require_gpu_not_held "$1"', bad_d, TEST_BDF).returncode, 0, str(bad_d))
        sw_a, sw_b, clg = tmp_m / "sw_a", tmp_m / "sw_b", tmp_m / "clean.log"; clg.write_text(CLEAN_CUDA_LOG, encoding="utf-8")
        p_sw = self._run_bash(f'read_host_tainted() {{ printf "0\\n"; }}; ps() {{ printf "S init\\n"; }}; acquire_gpu_hold "$1" cuda-rust "$2"; mv "{sw_a}" "{sw_b}"; mkdir -m 0700 "{sw_a}"; rc=0; verify_matched_guest_run cuda-rust "$2" 0 0 "$1" || rc=$?; printf "RC=%s ID=%s\\n" "$rc" "$HOLD_DIR_ID"', sw_a, TEST_BDF, str(clg))
        self.assertEqual(p_sw.returncode, 0); self.assertIn("RC=1 ID=", p_sw.stdout); self.assertFalse(p_sw.stdout.strip().endswith("ID=")); self.assertTrue((sw_b / f"{TEST_BDF}.hold").exists())
        p_io = self._run_bash('check_serial_evidence() { return 0; }; acquire_gpu_hold "$1" cuda-rust "$2"; rc=0; verify_matched_guest_run cuda-rust "$2" 0 0 "$1" || rc=$?; printf "RC=%s\\n" "$rc"', tmp_m / "io_h", TEST_BDF, str(tmp_m))
        self.assertEqual((p_io.returncode, p_io.stdout.strip()), (0, "RC=1")); self.assertIn("reason=run_in_progress\n", (tmp_m / "io_h" / f"{TEST_BDF}.hold").read_text(encoding="utf-8"))
        for label, body, ok in (("clean", 'ps() { printf "S init\\n"; }; check_host_nvidia_threads', True), ("irq_nvidia", 'ps() { printf "D irq/89-nvidia\\n"; }; check_host_nvidia_threads', False), ("grep_err", 'ps() { printf "D nvidia_worker\\n"; }; grep() { return 2; }; check_host_nvidia_threads', False)): self.assertEqual(self._run_bash(body, None).returncode == 0, ok, label)
        for bad_t in ("0", "0.0", "-5", "inf", "nan", "abc", "", "86401", "9" * 400): self.assertNotEqual(self._run_bash('validate_timeout_s "$1"', None, bad_t).returncode, 0, bad_t)
        self.assertEqual(self._run_bash('validate_timeout_s "$1"', None, "0.1").returncode, 0)
        tmp_ka = Path(self.enterContext(tempfile.TemporaryDirectory())); p_ka = self._run_bash('P4_QEMU_KILL_AFTER_S=abc run_matched_guest_main cuda-rust "$1"', tmp_ka / "hold", TEST_BDF)
        self.assertNotEqual(p_ka.returncode, 0); self.assertIn("Invalid P4_QEMU_KILL_AFTER_S", p_ka.stderr); self.assertFalse((tmp_ka / "hold" / f"{TEST_BDF}.hold").exists())
        for label, body, expect_rc in (("term", "#!/bin/bash\nsleep 5\n", 124), ("ignore_term", "#!/bin/bash\ntrap '' TERM\nprintf x >&$FD\nexec sleep 5\n", 137)):
            with self.subTest(label):
                tmp = Path(self.enterContext(tempfile.TemporaryDirectory())); slow_tee, log_path = tmp / "slow_tee.sh", tmp / "guest.log"
                r_fd, w_fd = os.pipe(); self.addCleanup(os.close, r_fd)
                slow_tee.write_text(body.replace("$FD", str(w_fd)), encoding="utf-8"); slow_tee.chmod(0o755); t0 = time.monotonic()
                try:
                    p = self._run_bash('acquire_gpu_hold "$1" cuda-rust "$2"\ntee_bin="$3"\nP4_QEMU_KILL_AFTER_S=0.2 run_bounded_pipeline 0.15 "$2" true\nprintf "PIPE=%s,%s\\n" "$PIPE_QEMU_RC" "$PIPE_TEE_RC"\nverify_matched_guest_run cuda-rust "$2" "$PIPE_QEMU_RC" "$PIPE_TEE_RC" "$1"\n', tmp / "hold", TEST_BDF, str(log_path), str(slow_tee), pass_fds=(w_fd,))
                finally: os.close(w_fd)
                self.assertLess(time.monotonic() - t0, 2.0); self.assertNotEqual(p.returncode, 0); self.assertIn(f"PIPE={expect_rc},{expect_rc}\n", p.stdout)
                self.assertIn("reason=qemu_timeout\n", (tmp / "hold" / f"{TEST_BDF}.hold").read_text(encoding="utf-8"))
                if label == "ignore_term":
                    self.assertEqual((select.select([r_fd], [], [], 0.5)[0], os.read(r_fd, 1)), ([r_fd], b"x"))
                    self.assertEqual((select.select([r_fd], [], [], 0.5)[0], os.read(r_fd, 1)), ([r_fd], b""))
    def _make_guest_fixture(self, qbin_body: str, extra_env: dict[str, str] | None = None) -> tuple[Path, Path, dict[str, str]]:
        tmp = Path(self.enterContext(tempfile.TemporaryDirectory())); leg, acc = tmp / "leg", tmp / "acc"; gst = acc / "guest"
        files = [leg / "guest-share/firmware/gp10x.fw", leg / "qemu-root/usr/share/seabios/bios-256k.bin", leg / "guest-sys/boot/vmlinuz-5.15.0-204-generic", gst / "initramfs.cpio.gz", acc / "guest/modules/nvidia_rs_dma_retention.ko", acc / "guest/modules/nvidia_rs.ko"]
        for p in files: p.parent.mkdir(parents=True, exist_ok=True); p.write_bytes(p.name.encode())
        qbin = leg / "qemu-root/usr/bin/qemu-system-x86_64"; qbin.parent.mkdir(parents=True, exist_ok=True); qbin.write_text(qbin_body, encoding="utf-8"); qbin.chmod(0o755)
        h = lambda p: hashlib.sha256(p.read_bytes()).hexdigest(); init_sh = RUNNER_SH.parent / "matched_guest_init.sh"
        (gst / "inputs.sha256").write_text("".join(f"{h(p)}  {p}\n" for p in [*files[:-2], qbin]) + f"{h(init_sh)}  tests/p4/matched_guest_init.sh\n", encoding="utf-8"); (gst / "rust-module.sha256").write_text("".join(f"{h(p)}  {p}\n" for p in files[-2:]), encoding="utf-8")
        return tmp, gst, dict(os.environ) | {"P4_LEGACY_DIR": str(leg), "P4_ACCEPT_DIR": str(acc), "P4_GUEST_DIR": str(gst)} | (extra_env or {})

    def test_guest_gets_the_digest_of_both_rust_modules(self) -> None:
        tmp, gst, env = self._make_guest_fixture("#!/bin/bash\nprintf '%s\\n' \"$@\" > \"$P4_GUEST_DIR/args\"\nprintf 'P4_MODE=preflight-rust\\nP4_PREFLIGHT_PASS\\nP4_TEARDOWN_EXIT=0\\nP4_GUEST_EXIT=0\\nreboot: Power down\\n'\n")
        run = ["bash", "-euo", "pipefail", "-c", f'source "{RUNNER_SH}"; modinfo() {{ echo open_trace:bool; }}; run_matched_guest_main cuda-preflight-rust']
        proc = subprocess.run(run, env=env, capture_output=True, text=True, check=False, timeout=20)
        self.assertEqual(proc.returncode, 0, proc.stderr + proc.stdout)
        words = (gst / "args").read_text(encoding="utf-8").split()
        for name, ko in (("p4_rust_sha256", "nvidia_rs.ko"), ("p4_rust_helper_sha256", "nvidia_rs_dma_retention.ko")):
            self.assertIn(f"{name}={hashlib.sha256((gst / 'modules' / ko).read_bytes()).hexdigest()}", words)
        manifest = gst / "rust-module.sha256"  # of an older staging, without the helper
        manifest.write_text("".join(line for line in manifest.read_text().splitlines(True) if "retention" not in line))
        (gst / "args").unlink()
        proc = subprocess.run(run, env=env, capture_output=True, text=True, check=False, timeout=20)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("nvidia_rs_dma_retention.ko", proc.stderr)
        self.assertFalse((gst / "args").exists())

    def test_guest_loads_the_helper_first_and_only_checked_files(self) -> None:
        source = (RUNNER_SH.parent / "matched_guest_init.sh").read_text(encoding="utf-8")
        functions = "".join(source[source.index(f"{name}() {{\n"):].split("\n}\n", 1)[0] + "\n}\n" for name in ("verify_rust_input", "load_rust"))
        for wrong in (None, "nvidia_rs_dma_retention.ko"):
            with self.subTest(wrong=wrong):
                root = Path(self.enterContext(tempfile.TemporaryDirectory()))
                files = {name: root / place / name for place, names in (("accept/guest/modules", ("nvidia_rs.ko", "nvidia_rs_dma_retention.ko")), ("lab/firmware", ("gp10x.fw",))) for name in names}
                for path in files.values(): path.parent.mkdir(parents=True, exist_ok=True); path.write_text(path.name)
                (root / "tmp").mkdir(); params = root / "sys/module/nvidia_rs/parameters"; params.mkdir(parents=True)
                for name, value in (("runtime_engines", "Y"), ("bringup", "0"), ("driver_version", "580.178.04")): (params / name).write_text(value + "\n")
                digest = {name: "0" * 64 if name == wrong else hashlib.sha256(path.read_bytes()).hexdigest() for name, path in files.items()}
                (root / "proc").mkdir(); (root / "proc/cmdline").write_text(f"p4_open_trace=0 p4_rust_sha256={digest['nvidia_rs.ko']} p4_rust_helper_sha256={digest['nvidia_rs_dma_retention.ko']} p4_devinit_sha256={digest['gp10x.fw']}\n")
                body = re.sub(r"/(?=(?:tmp|lib/firmware|lab|accept|etc|sys/module)/|proc/cmdline)", f"{root}/", functions)
                script = f'set -e\nstep() {{ shift 2; "$@"; }}\ninsmod() {{ echo "insmod ${{1##*/}}" >> "{root}/log"; }}\n{body}\nload_rust pci_target=\n'
                proc = subprocess.run(["sh", "-c", script], capture_output=True, text=True, check=False, timeout=20)
                log = (root / "log").read_text().splitlines() if (root / "log").exists() else []
                self.assertEqual((proc.returncode == 0, log), (True, ["insmod nvidia_rs_dma_retention.ko", "insmod nvidia_rs.ko"]) if wrong is None else (False, []), proc.stderr)

    def test_custom_dirs_lock_and_launcher_signals(self) -> None:
        _, gst, env = self._make_guest_fixture("#!/bin/bash\nflock -n -x \"$P4_GUEST_DIR\" true && exit 99\nprintf 'P4_MODE=preflight-stock\\nP4_PREFLIGHT_PASS\\nP4_TEARDOWN_EXIT=0\\nP4_GUEST_EXIT=0\\nreboot: Power down\\n'\n")
        lfd = os.open(gst, os.O_RDONLY); self.addCleanup(os.close, lfd); fcntl.flock(lfd, fcntl.LOCK_EX)
        p = subprocess.Popen(["bash", "-euo", "pipefail", "-c", f'source "{RUNNER_SH}"; run_matched_guest_main cuda-preflight-stock'], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        time.sleep(0.2); self.assertIsNone(p.poll()); fcntl.flock(lfd, fcntl.LOCK_UN); out, err = p.communicate(timeout=5.0)
        self.assertEqual(p.returncode, 0, err + out); fcntl.flock(lfd, fcntl.LOCK_EX | fcntl.LOCK_NB); fcntl.flock(lfd, fcntl.LOCK_UN)
        stubs, clean_esc = 'test() { [ "${1:-}" = "-c" ] && return 0; builtin test "$@"; }; cat() { case "$1" in */vendor) echo 0x10de;; */device) echo 0x1bb3;; *) command cat "$@";; esac; }; readlink() { echo vfio-pci; }; modinfo() { echo open_trace:bool; }; ulimit() { :; }; check_host_health() { return 0; }; python3() { [ "${2:-}" = "$repo/tools/vm" ] && return 0; command python3 "$@"; }', CLEAN_CUDA_LOG.replace("\r", "").replace("\n", r"\n")
        for sig in (signal.SIGTERM, signal.SIGINT):
            r_fd, w_raw = os.pipe(); w_fd = fcntl.fcntl(w_raw, fcntl.F_DUPFD, 10); os.close(w_raw); self.addCleanup(os.close, r_fd)
            tmp, gst_s, env_s = self._make_guest_fixture(f"#!/bin/bash\nprintf x >&{w_fd}\nsleep 1.5\nprintf '{clean_esc}'\n", {"P4_QEMU_TIMEOUT_S": "5"})
            with subprocess.Popen(["bash", "-euo", "pipefail", "-c", f'source "{RUNNER_SH}"\nhold_dir="{tmp / "hold"}"\n{stubs}\nrun_matched_guest_main cuda-rust "$1"\n', "test", TEST_BDF], env=env_s, pass_fds=(w_fd,), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as proc_t:
                os.close(w_fd); self.assertEqual((select.select([r_fd], [], [], 2.0)[0], os.read(r_fd, 1)), ([r_fd], b"x")); proc_t.send_signal(sig); proc_t.communicate(timeout=3.0); self.assertNotEqual(proc_t.returncode, 0)
            self.assertEqual((select.select([r_fd], [], [], 0.5)[0], os.read(r_fd, 1)), ([r_fd], b"")); self.assertIn("reason=launcher_terminated\n", (tmp / "hold" / f"{TEST_BDF}.hold").read_text(encoding="utf-8"))
            sfd = os.open(gst_s, os.O_RDONLY); self.addCleanup(os.close, sfd); fcntl.flock(sfd, fcntl.LOCK_EX | fcntl.LOCK_NB); fcntl.flock(sfd, fcntl.LOCK_UN)
if __name__ == "__main__": unittest.main()
