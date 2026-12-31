"""Dependencies required by the desktop guest must make it into the initramfs."""

import io
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/vm"))
import run_desktop_drm_guest as guest


class DesktopDependencyTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.drm = self.root / "nvidia_rs_drm.ko"
        self.helper = self.root / "drm_ttm_helper.ko.zst"
        self.ttm = self.root / "ttm.ko.zst"
        self.drm.touch()
        self.deps = {self.drm: "nvidia_rs,nvidia_rs_modeset,drm_ttm_helper"}
        self.paths = {}

    def resolve(self):
        def modinfo(args, **kwargs):
            if args[:3] == ["modinfo", "-F", "depends"]:
                value = self.deps.get(Path(args[3]))
            elif args[:4] == ["modinfo", "-k", "guest-release", "-n"]:
                value = self.paths.get(args[4])
            else:
                self.fail(args)
            if value is None:
                return subprocess.CompletedProcess(args, 1, "", "lookup failed")
            return subprocess.CompletedProcess(args, 0, f"{value}\n", "")

        with mock.patch("subprocess.run", side_effect=modinfo):
            return guest.resolve_kernel_dep_closure("guest-release", [self.drm])

    def test_declared_helper_must_resolve_to_a_file_or_builtin(self):
        for result in (None, "", self.helper):
            with self.subTest(result=result), self.assertRaisesRegex(RuntimeError, "drm_ttm_helper"):
                self.paths["drm_ttm_helper"] = result
                self.resolve()

    def test_optional_ttm_becomes_required_through_helper(self):
        self.paths["drm_ttm_helper"] = self.helper
        self.helper.touch()
        self.deps[self.helper] = "ttm"
        with self.assertRaisesRegex(RuntimeError, r"\bttm\b"):
            self.resolve()

    def test_failed_dependency_query_is_not_an_empty_list(self):
        del self.deps[self.drm]
        with self.assertRaisesRegex(RuntimeError, "nvidia_rs_drm"):
            self.resolve()

    def test_builtin_and_absent_optional_modules_need_no_file(self):
        self.paths["drm_ttm_helper"] = "(builtin)"
        self.assertEqual(self.resolve(), [])
        self.deps[self.drm] = ""
        self.paths.clear()
        self.assertEqual(self.resolve(), [])

    def test_shared_dependencies_precede_the_helper_once(self):
        self.paths.update(ttm=self.ttm, drm_ttm_helper=self.helper)
        self.ttm.touch()
        self.helper.touch()
        self.deps.update({self.ttm: "", self.helper: "ttm"})
        self.deps[self.drm] = "drm-ttm-helper,ttm"
        self.assertEqual(self.resolve(), [("ttm", self.ttm), ("drm_ttm_helper", self.helper)])

    def test_explicit_helper_retains_ttm_first_when_metadata_omits_edge(self):
        self.paths.update(ttm=self.ttm, drm_ttm_helper=self.helper)
        self.ttm.touch()
        self.helper.touch()
        self.deps.update({self.ttm: "", self.helper: ""})
        self.assertEqual(self.resolve(), [("ttm", self.ttm), ("drm_ttm_helper", self.helper)])

    def test_helper_cannot_reuse_a_failed_optional_ttm_query(self):
        self.paths.update(ttm=self.ttm, drm_ttm_helper=self.helper)
        self.ttm.touch()
        self.helper.touch()
        self.deps[self.helper] = "ttm"
        with self.assertRaisesRegex(RuntimeError, r"\bttm\b"):
            self.resolve()

    def test_incomplete_optional_tree_does_not_leave_orphan_modules(self):
        other = self.root / "other.ko"
        other.touch()
        self.ttm.touch()
        self.paths.update(ttm=self.ttm, other=other)
        self.deps.update({self.drm: "", self.ttm: "other,missing", other: ""})
        self.assertEqual(self.resolve(), [])

    def test_modinfo_errors_stop_before_staging_or_boot(self):
        tools = self.root / "tools"
        modules = self.root / "kernel-open"
        tools.mkdir()
        modules.mkdir()
        (tools / "desktop_drm_smoke.c").touch()
        for module in guest.PROJECT_MODULES:
            (modules / module).touch()
        kernel = self.root / "guest-kernel"
        kernel.touch()
        for failure in (FileNotFoundError("modinfo"), subprocess.TimeoutExpired("modinfo", 60),
                        subprocess.CompletedProcess(["modinfo"], 1, "", "lookup failed")):
            with (
                self.subTest(failure=failure),
                mock.patch.object(guest, "ROOT", self.root),
                mock.patch.object(guest, "OUT", self.root / "target"),
                mock.patch.dict(guest.os.environ, NV_RS_VMLINUZ=str(kernel)),
                mock.patch.object(sys, "argv", ["guest"]),
                mock.patch.object(sys, "stderr", new_callable=io.StringIO) as errors,
                mock.patch.object(subprocess, "run", side_effect=[None, failure]) as run,
                mock.patch.object(guest, "stage_busybox") as stage,
                mock.patch.object(guest, "qemu_command") as launch,
            ):
                self.assertEqual(guest.main(), 2)
                self.assertEqual(run.call_args.args[0][0], "modinfo")
                self.assertIn(guest.os.uname().release, errors.getvalue())
                self.assertIn("modinfo" if isinstance(failure, Exception) else guest.PROJECT_MODULES[0], errors.getvalue())
                stage.assert_not_called()
                launch.assert_not_called()


if __name__ == "__main__":
    unittest.main()
