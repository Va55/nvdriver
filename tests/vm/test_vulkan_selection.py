"""Exercise the Vulkan smoke program up to vkCreateDevice using a fake DRM node and loader."""

from pathlib import Path
import subprocess
import tempfile
import unittest

if __package__:
    from .cc_helper import cc_cmd
else:
    from cc_helper import cc_cmd


class VulkanSelectionTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(temp.cleanup)
        root = Path(temp.name)
        cls.probe = root / "probe"
        target = root / "sys/bus/pci/devices/0123:5a:1b.3"
        target.mkdir(parents=True)
        target.with_name("0123:5b:1b.3").mkdir()
        for minor in (0, 128):
            node = root / f"sys/dev/char/226:{minor}/device"
            node.parent.mkdir(parents=True)
            node.symlink_to(target)
        mock = Path(__file__).with_name("vulkan_selection_mock.c")
        wraps = ["open", "fstat", "stat", "ioctl", "close", "dlopen", "dlsym", "dlclose"]
        cc = cc_cmd()
        subprocess.run(
            [*cc, "-O2", "-Wall", "-Wextra", "-Wshadow", "-Werror", str(mock),
             *(f"-Wl,--wrap={name}" for name in wraps), "-ldl", "-o", str(cls.probe)],
            check=True,
            timeout=60,
        )

    def check_selection(self, devices, expected, *, minor=128, family=0, graphics=False, error="matched DRM node", **environment):
        run = subprocess.run(
            [self.probe, str(minor), *devices], capture_output=True, text=True, timeout=5,
            check=False, env=environment, cwd=self.probe.parent,
        )
        output = run.stdout + run.stderr
        if expected is None:
            self.assertEqual(run.returncode, 1, output)
            self.assertIn(error, run.stderr)
            self.assertNotIn("CREATE_DEVICE", output)
            cleanup_lines = [l for l in run.stderr.splitlines() if l.startswith("MOCK_CLEANUP ")]
            self.assertEqual(len(cleanup_lines), 1, run.stderr)
            fields = dict(item.split("=", 1) for item in cleanup_lines[0].split()[1:])
            self.assertEqual(fields["dl"], "1/1", cleanup_lines[0])
            ic, idest = fields["inst"].split("/")
            self.assertEqual(ic, idest, cleanup_lines[0])
        else:
            self.assertEqual(run.returncode, 0, output)
            self.assertIn(f"CREATE_DEVICE {expected}\n", output)
            self.assertIn(f"QUEUE_FAMILY {family}\n", output)
            self.assertIn(f"VK_QUEUE family={family} graphics={int(graphics)}\n", output)
        self.assertNotIn("UNSUPPORTED_QUERY", output)
        self.assertNotIn("INELIGIBLE_IDENTITY_QUERY", output)

    def test_exact_render_and_primary_nodes(self):
        self.check_selection(["other-render", "render"], "render")
        self.check_selection(["primary"], "primary", minor=0)

    def test_older_vulkan_handle_for_same_drm_node(self):
        for older in ("render-1.0", "render-1.3"):
            with self.subTest(older=older):
                self.check_selection([older, "render"], "render")

    def test_target_after_eighth_device(self):
        self.check_selection(["unknown"] * 8 + ["render"], "render")

    def test_prefer_first_graphics_and_compute_family_even_past_sixteen(self):
        for layout, family in (("CBBC", 1), ("C" + "T" * 15 + "B", 16), ("0CB", 2)):
            with self.subTest(layout=layout):
                self.check_selection(["render"], "render", family=family, graphics=True, QUEUE_FAMILIES=layout)

    def test_first_usable_compute_fallback(self):
        for layout, family in (("GCC", 1), ("T" * 16 + "C", 16), ("0C", 1)):
            with self.subTest(layout=layout):
                self.check_selection(["render"], "render", family=family, QUEUE_FAMILIES=layout)

    def test_no_usable_compute_queue(self):
        for layout in ("", "GT", "0"):
            with self.subTest(layout=layout):
                self.check_selection(["render"], None, error="No compute queue family", QUEUE_FAMILIES=layout)

    def test_list_grows_between_count_and_fill(self):
        self.check_selection(["unknown", "render"], "render", GROW_DEVICES="1")

    def test_unidentifiable_devices_never_prove_a_node_match(self):
        for devices in (["unknown"], ["no-nodes"], ["unknown", "unknown"], ["unknown", "other-render"]):
            with self.subTest(devices=devices):
                self.check_selection(devices, None)

    def test_verified_pci_fallback(self):
        self.check_selection(["other-pci", "pci"], "pci")
        self.check_selection(["pci-no-nodes"], "pci-no-nodes")
        self.check_selection(["other-pci"], None)

    def test_exact_drm_match_wins_over_pci_fallback(self):
        self.check_selection(["pci", "render"], "render")

    def test_duplicate_pci_fallback_is_ambiguous(self):
        self.check_selection(["pci", "pci"], None)
        self.check_selection(["pci", "conflict"], None)

    def test_pci_cannot_override_contradictory_drm_or_vendor(self):
        self.check_selection(["conflict", "non-nvidia"], None)

    def test_device_extension_list_grows(self):
        self.check_selection(["pci"], "pci", GROW_EXTENSIONS="1")

    def test_persistent_incomplete_results_never_select_a_device(self):
        self.check_selection(["render"], None, UNSTABLE_DEVICES="1", error="vkEnumeratePhysicalDevices")
        self.check_selection(["render"], None, UNSTABLE_EXTENSIONS="1", error="vkEnumerateDeviceExtensionProperties")

    def test_missing_identity_query_never_selects_by_vendor(self):
        self.check_selection(["other-render", "render"], None, NO_PROPERTIES2="1", error="vkGetPhysicalDeviceProperties2")

    def test_missing_sysfs_parent_disables_pci_fallback(self):
        self.check_selection(["pci"], None, minor=129)

    def test_empty_device_list(self):
        self.check_selection([], None, error="No Vulkan physical devices")

    def test_early_vulkan_init_failures_close_library(self):
        self.check_selection(["render"], None, error="fn_vkEnumerateInstanceVersion", FAIL_VERSION="1")
        self.check_selection(["render"], None, error="fn_vkCreateInstance", FAIL_CREATE_INSTANCE="1")

    def test_find_mem_type_caps_at_32_entries(self):
        run = subprocess.run(
            [self.probe, "--check-find-mem-type"],
            capture_output=True,
            text=True,
            timeout=5,
            check=False,
        )
        self.assertEqual(run.returncode, 0, run.stderr)


if __name__ == "__main__":
    unittest.main()
