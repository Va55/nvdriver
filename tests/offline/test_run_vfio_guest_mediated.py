import contextlib, io, json, socket, sys, tempfile, threading, time, unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/vm"))
import run_vfio_guest as rvg  # noqa: E402


def _serve_qmp(sock: socket.socket, status: str = "prelaunch", greeting: dict | None = None,
               err_on: str | None = None, disconnect: bool = False) -> tuple[list[str], threading.Thread]:
    seen: list[str] = []
    def _run() -> None:
        with sock, sock.makefile("rwb") as f:
            if disconnect: return
            f.write(json.dumps(greeting if greeting is not None else {"QMP": {"version": {}}}).encode() + b"\n"); f.flush()
            for raw in f:
                cmd = json.loads(raw)["execute"]; seen.append(cmd)
                if cmd == err_on:
                    f.write(json.dumps({"error": {"desc": "denied"}}).encode() + b"\n"); f.flush(); return
                if cmd == "query-status": f.write(json.dumps({"event": "TIMESTAMP"}).encode() + b"\n")
                resp = {"return": {"status": status}} if cmd == "query-status" else {"return": {}}
                f.write(json.dumps(resp).encode() + b"\n"); f.flush()
                if cmd == "cont": return
    t = threading.Thread(target=_run, daemon=True); t.start()
    return seen, t


class MediatedHelperTests(unittest.TestCase):
    def test_constants_and_guest_driver(self) -> None:
        self.assertEqual((rvg.MEDIATED_GUEST_SERIES, rvg.PCI_ID_PROPERTIES), ("620", ("device-id", "sub-vendor-id", "sub-device-id")))
        self.assertEqual([rvg.guest_driver(m, r) for m, r in [(False, None), (False, "stock"), (True, None), (True, "stock")]], ["rust", "stock", "stock", "stock"])
        with self.assertRaisesRegex(ValueError, "--mediated-vf"): rvg.guest_driver(True, "rust")

    def test_require_own_iommu_group(self) -> None:
        bdf = "0000:02:00.0"
        with tempfile.TemporaryDirectory() as tmp:
            root, grp = Path(tmp), Path(tmp) / "bus/pci/devices" / bdf / "iommu_group/devices"
            with self.assertRaisesRegex(RuntimeError, "own IOMMU group"): rvg.require_own_iommu_group(bdf, sys_root=root)
            (grp / bdf).mkdir(parents=True); rvg.require_own_iommu_group(bdf, sys_root=root)
            (grp / "0000:02:00.1").mkdir()
            with self.assertRaisesRegex(RuntimeError, "own IOMMU group"): rvg.require_own_iommu_group(bdf, sys_root=root)

    def test_pci_ids_helpers(self) -> None:
        ids = {"device-id": 0x1E30, "sub-vendor-id": 0x10DE, "sub-device-id": 0x12BA}
        args = rvg.vfio_slot_device_args("0000:02:00.0", ["0000:02:00.1"], "rp0", pci_ids=ids)
        self.assertIn("x-pci-device-id=0x1e30,x-pci-sub-vendor-id=0x10de,x-pci-sub-device-id=0x12ba", args[1])
        self.assertNotIn("x-pci-", args[3])
        cmd = rvg.build_qemu_cmd(["0000:02:00.0"], ram_mb=2048, hole64_gb=32, root=Path("/repo"), extra_args=[], vmlinuz=Path("/vmlinuz"), initramfs=Path("/initrd"), pci_ids=ids)
        self.assertTrue(any("x-pci-device-id=0x1e30" in a for a in cmd))
        for bad in ({"vendor-id": 0x10DE}, {"device-id": True}, {"device-id": -1}, {"device-id": 0x10000}):
            with self.subTest(bad=bad), self.assertRaises(ValueError): rvg.build_vfio_device_arg("0000:02:00.0", "rp0", pci_ids=bad)

    def test_resume_with_profile(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            prof, sock_path = Path(tmp) / "active_profile", str(Path(tmp) / "qmp.sock")
            prof.write_text("2048 128 0 gen1\n", encoding="ascii")
            def _run_case(expected: str = "2048 128 0 gen1", **kw: object) -> list[str]:
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as srv:
                    Path(sock_path).unlink(missing_ok=True); srv.bind(sock_path); srv.listen(1)
                    cli = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); cli.connect(sock_path)
                    seen, t = _serve_qmp(cli, **kw)
                    try: rvg.resume_with_profile(srv, prof, expected, time.monotonic() + 5.0)
                    finally: t.join(timeout=2.0)
                    return seen
            self.assertEqual(_run_case(), ["qmp_capabilities", "query-status", "cont"])
            for label, exp, kw, pat in [
                ("mismatch", "wrong", {}, "different profile"), ("running", "2048 128 0 gen1", {"status": "running"}, "did not pause"),
                ("bad-greet", "2048 128 0 gen1", {"greeting": {"hello": 1}}, "did not start"),
                ("disconnect", "2048 128 0 gen1", {"disconnect": True}, "disconnected"), ("qmp-err", "2048 128 0 gen1", {"err_on": "cont"}, "rejected cont"),
            ]:
                with self.subTest(label=label), self.assertRaisesRegex(RuntimeError, pat): _run_case(exp, **kw)
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as srv, self.assertRaises(TimeoutError):
                rvg.resume_with_profile(srv, prof, "2048 128 0 gen1", time.monotonic() - 1.0)

    def test_run_qemu_streaming_profile_handshake(self) -> None:
        stub = (
            "import json, socket, sys\nassert '-S' in sys.argv\n"
            "ep = sys.argv[sys.argv.index('-qmp') + 1].split(':', 1)[1].split(',', 1)[0]\n"
            "s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.connect(ep)\n"
            "f = s.makefile('rwb'); f.write(b'{\"QMP\":{}}\\n'); f.flush()\n"
            "for raw in f:\n  c = json.loads(raw)['execute']\n"
            "  r = {'status': 'prelaunch'} if c == 'query-status' else {}\n"
            "  f.write(json.dumps({'return': r}).encode() + b'\\n'); f.flush()\n"
            "  if c == 'cont': print('RESUMED', flush=True); break\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "profile"; p.write_text("snap-1\n", encoding="ascii")
            self.assertEqual(rvg.run_qemu_streaming([sys.executable, "-c", stub], Path(tmp) / "ok.log", 10.0, profile=(p, "snap-1")), ("RESUMED\n", 0, False))
            with self.assertRaisesRegex(RuntimeError, "different profile"):
                rvg.run_qemu_streaming([sys.executable, "-c", stub], Path(tmp) / "bad.log", 10.0, profile=(p, "snap-2"))

    def test_stock_series_filter_and_uvm_staging(self) -> None:
        kver = "no-such-kver-for-tests"  # no /usr/lib/modules entry, so the dkms default is skipped
        with tempfile.TemporaryDirectory() as tmp:
            root, series = Path(tmp) / "root", Path(tmp) / "root/target/stock-620-kmods"
            series.mkdir(parents=True)
            with mock.patch.object(rvg, "ROOT", root):
                (series / "nvidia.ko").write_bytes(b"NV620")
                (series / "nvidia-uvm.ko").write_bytes(b"UVM620")
                with mock.patch.object(rvg, "module_version", return_value="620.10"):
                    rec = rvg.stage_stock_modules(None, kver, Path(tmp) / "dst", stock_series="620")
                self.assertEqual((rec["source"], rec["dir"], rec["version"], rec["uvm_staged"], rec["uvm_loaded"]),
                                 ("default", str(series), "620.10", True, None))
                self.assertEqual(rec["modules"].keys(), {"nvidia.ko", "nvidia-uvm.ko"})

                with mock.patch.object(rvg, "module_version", return_value="580.1"), \
                        self.assertRaisesRegex(ValueError, "620-series nvidia.ko"):
                    rvg.stage_stock_modules(None, kver, Path(tmp) / "dst-series", stock_series="620")
                self.assertFalse((Path(tmp) / "dst-series/nvidia.ko").exists())  # a skipped candidate is unstaged

                (series / "nvidia-uvm.ko").unlink()
                with mock.patch.object(rvg, "module_version", return_value="620.10"), \
                        self.assertRaisesRegex(ValueError, "no nvidia-uvm.ko"):
                    rvg.stage_stock_modules(None, kver, Path(tmp) / "dst-uvm", stock_series="620")
                self.assertFalse((Path(tmp) / "dst-uvm/nvidia.ko").exists())  # refused nvidia.ko is unstaged

                (series / "nvidia-uvm.ko").write_bytes(b"UVM621")
                versions = {"nvidia.ko": "620.10", "nvidia-uvm.ko": "620.11"}
                with mock.patch.object(rvg, "module_version", side_effect=lambda p: versions[Path(p).name]), \
                        self.assertRaisesRegex(ValueError, "620-series nvidia.ko"):
                    rvg.stage_stock_modules(None, kver, Path(tmp) / "dst-mismatch", stock_series="620")
                self.assertFalse((Path(tmp) / "dst-mismatch/nvidia.ko").exists())  # a mismatched pair is unstaged
                self.assertFalse((Path(tmp) / "dst-mismatch/nvidia-uvm.ko").exists())

                legacy = root / "target/stock-580-kmods"; legacy.mkdir(parents=True)
                (legacy / "nvidia.ko").write_bytes(b"NV580"); (legacy / "nvidia-uvm.ko").write_bytes(b"UVM580")
                with mock.patch.object(rvg, "module_version", side_effect=lambda p: versions[Path(p).name]):
                    rec = rvg.stage_stock_modules(None, kver, Path(tmp) / "dst-legacy")  # without a series the pair is not checked
                self.assertEqual((rec["dir"], rec["version"], rec["uvm_staged"]), (str(legacy), "620.10", True))

            ov = Path(tmp) / "ov"
            ov.mkdir()
            (ov / "nvidia.ko").write_bytes(b"NV580")
            with mock.patch.object(rvg, "module_version", return_value="580.1"):
                rec = rvg.stage_stock_modules(ov, kver, Path(tmp) / "dst-ov", stock_series="620")  # an override is never filtered
            self.assertEqual((rec["source"], rec["uvm_staged"], rec["uvm_loaded"], rec["version"]), ("override", False, False, "580.1"))


class MediatedCliDispatchTests(unittest.TestCase):
    def _run_cli_error(self, argv: list[str], *, sys_root: Path = Path("/nonexistent"), taint: Path = Path("/nonexistent")) -> str:
        err, flag = io.StringIO(), rvg.SignalFlag()
        try:
            with mock.patch.object(sys, "argv", ["run_vfio_guest.py", *argv]), contextlib.redirect_stderr(err), \
                 contextlib.redirect_stdout(io.StringIO()), self.assertRaises(SystemExit) as cm:
                rvg._main(flag, sys_root=sys_root, taint_file=taint)
        finally:
            flag.restore()
        self.assertEqual(cm.exception.code, 2)
        return err.getvalue()

    def test_cli_flag_validation(self) -> None:
        bdf = "0000:02:00.4"
        for argv, pat in [
            (["--mediated-vf"], "one explicit VF BDF"), (["--mediated-vf", "--bdf", "bad"], "one explicit VF BDF"),
            (["--mediated-vf", "--bdf", bdf, "--bdf", "0000:02:00.5"], "one explicit VF BDF"),
            (["--mediated-vf", "--bdf", bdf, "--driver", "rust"], "--mediated-vf"),
            (["--mediated-vf", "--bdf", bdf, "--pass-audio"], "--pass-audio is not supported with --mediated-vf"),
            (["--profile-snapshot", "snap1"], "--profile-snapshot requires --mediated-vf"),
            (["--mediated-vf", "--bdf", bdf, "--profile-snapshot", ""], "--profile-snapshot must not be empty"),
            (["--pci-device-id", "0x1e30"], "PCI ID overrides require --mediated-vf"),
            (["--mediated-vf", "--bdf", bdf, "--pci-device-id", "0"], "0x0001 and 0xfffe"),
            (["--mediated-vf", "--bdf", bdf, "--pci-sub-vendor-id", "0xffff"], "0x0001 and 0xfffe"),
            (["--mediated-vf", "--bdf", bdf, "--pci-sub-device-id", "-1"], "0x0001 and 0xfffe"),
        ]:
            with self.subTest(argv=argv): self.assertRegex(self._run_cli_error(argv), pat)

    def _make_sysfs(self, root: Path, bdf: str, *, driver: str = "nvidia_rs_vfio_pci",
                    is_vf: bool = True, own_group: bool = True) -> Path:
        dev, drv = root / "bus/pci/devices" / bdf, root / "bus/pci/drivers" / driver
        dev.mkdir(parents=True); drv.mkdir(parents=True, exist_ok=True)
        (dev / "driver").symlink_to(drv)
        if is_vf:
            pf = root / "bus/pci/devices/0000:02:00.0"; pf.mkdir(parents=True, exist_ok=True)
            (dev / "physfn").symlink_to(pf)
        grp = dev / "iommu_group/devices"; (grp / bdf).mkdir(parents=True)
        if not own_group: (grp / "0000:02:00.5").mkdir()
        return dev

    def test_mediated_vf_dispatch_and_sysfs_checks(self) -> None:
        bdf = "0000:02:00.4"
        with tempfile.TemporaryDirectory() as tmp:
            t, taint = Path(tmp), Path(tmp) / "taint"; taint.write_text("0\n", encoding="ascii")
            for label, kw, pat in [
                ("not-vf", {"is_vf": False}, "SR-IOV VF bound to nvidia_rs_vfio_pci"),
                ("wrong-drv", {"driver": "vfio-pci"}, "SR-IOV VF bound to nvidia_rs_vfio_pci"),
                ("shared-iommu", {"own_group": False}, "own IOMMU group"),
            ]:
                with self.subTest(label=label), contextlib.ExitStack() as st:
                    sr, out_dir = t / f"sys-{label}", t / f"run-{label}"
                    self._make_sysfs(sr, bdf, **kw); out_dir.mkdir()
                    for k, v in (("root_refusal", None), ("validate_inputs", None), ("make_out_dir", out_dir),
                                 ("check_host_aperture", None), ("hole64_gb_for", 32)):
                        st.enter_context(mock.patch.object(rvg, k, return_value=v))
                    self.assertRegex(self._run_cli_error(["--mediated-vf", "--bdf", bdf], sys_root=sr, taint=taint), pat)

            sr, run_dir, seen = t / "sys-ok", t / "run-ok", {}
            dev = self._make_sysfs(sr, bdf); run_dir.mkdir()
            def _init(*a: object, **kw: object) -> dict[str, object]:
                seen["driver"], seen["series"] = a[2], kw["stock_series"]
                return {"version": "620.10", "uvm_staged": True, "uvm_loaded": None, "modules": {}, "source": "default", "dir": "/d"}
            def _qcmd(*a: object, **kw: object) -> list[str]:
                seen["pci_ids"] = kw["pci_ids"]; return ["qemu-system-x86_64"]
            def _stream(*a: object, **kw: object) -> tuple[str, int, bool]:
                seen["profile"] = kw["profile"]
                return ("NV_RS_VFIO_BOOT_OK\nNV_RS_VFIO_RUN_END rc=0\nNV_RS_VFIO_RMMOD_OK\n", 0, False)
            argv = ["run_vfio_guest.py", "--mediated-vf", "--bdf", bdf,
                    "--profile-snapshot", "2048 128 0 gen7",
                    "--pci-device-id", "0x1e30", "--pci-sub-vendor-id", "4318", "--pci-sub-device-id", "0x12ba"]
            with contextlib.ExitStack() as st:
                st.enter_context(mock.patch.object(sys, "argv", argv))
                st.enter_context(contextlib.redirect_stdout(io.StringIO()))
                for k, v in (("root_refusal", None), ("validate_inputs", None), ("make_out_dir", run_dir),
                             ("check_host_aperture", None), ("hole64_gb_for", 32), ("file_sha256", "0" * 64),
                             ("guest_devices", []), ("tree_identity", {"head": "abc"}), ("ignored_inputs", {}),
                             ("host_userspace_digests", {}), ("host_firmware_digests", {}), ("lock_all", []),
                             ("check_clean_unload", True)):
                    st.enter_context(mock.patch.object(rvg, k, return_value=v))
                for k, fn in (("build_initramfs", _init), ("build_qemu_cmd", _qcmd), ("run_qemu_streaming", _stream)):
                    st.enter_context(mock.patch.object(rvg, k, side_effect=fn))
                m_val, m_bind, m_audio, m_reset = (
                    st.enter_context(mock.patch.object(rvg, n))
                    for n in ("validate_vfio_targets", "ensure_all_vfio_bound", "find_audio_sibling_bdf", "check_vfio_reset_methods")
                )
                flag = rvg.SignalFlag(); st.callback(flag.restore)
                self.assertEqual(rvg._main(flag, sys_root=sr, taint_file=taint), 0)
            self.assertEqual(seen, {
                "driver": "stock", "series": rvg.MEDIATED_GUEST_SERIES,
                "pci_ids": {"device-id": 0x1E30, "sub-vendor-id": 4318, "sub-device-id": 0x12BA},
                "profile": (dev / "vgpu_active_profile", "2048 128 0 gen7"),
            })
            m_val.assert_not_called(); m_bind.assert_not_called(); m_audio.assert_not_called()
            m_reset.assert_called_once_with([bdf], sys_root=sr)
