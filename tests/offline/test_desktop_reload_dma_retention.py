"""reload_stage1.sh installs and loads nvidia_rs_dma_retention.ko with the nvidia_rs.ko that imports from it."""
import os
from pathlib import Path
import shutil
import unittest

from test_check_module_pair import consumer, provider
from test_desktop_reload_pair import BRIDGE, PAIR_TOOLS, assemble
from test_desktop_reload_signature import HOOKS, PAIR_PASSES, RELEASE, ROOT, run_reload
from test_uninstall_unbind_order import sandbox_bind_usr_local_sbin_args, sandbox_works

HELPER, BRIDGE_NAME = "nvidia_rs_dma_retention", "nvidia_rs_modeset_bridge"
BDF = "0000:01:00.0"
# As modpost writes it into the real module.
DEPENDS = HOOKS.replace('*"-F depends"*) echo ;;', '*"-F depends"*nvidia_rs.ko) echo nvidia_rs_dma_retention ;;\n'
                        '        *"-F depends"*) echo ;;')
# A kernel for the whole reload: /sys/module has the loaded modules, and the helper cannot go while CLAIM is there.
KERNEL = DEPENDS + PAIR_PASSES + r'''
unset -f install
insmod() {
    local name="${1##*/}"; name="${name%.ko}"
    echo "insmod $name" >> /work/ops
    [ "$name" != "$(cat /work/refused 2>/dev/null)" ] || return 1
    mkdir -p "/sys/module/${name//-/_}"
}
rmmod() {
    echo "rmmod $1" >> /work/ops
    if [ "$1" = nvidia_rs_dma_retention ] && [ -e /work/claim ]; then return 1; fi
    rm -r "/sys/module/$1"
}
lsmod() { ls /sys/module; }
mknod() { touch "$3"; }
mv() { [ "${*: -1}" != "$(cat /work/no-rename 2>/dev/null)" ] || return 1; command mv "$@"; }
'''

# dma_retention.py prints "free" and fails.
FAILED_QUERY = '''
python3() {
    case "$*" in
        *dma_retention.py*) echo free; return 1 ;;
        *check_module_pair.py*) return 0 ;;
    esac
    command python3 "$@"
}
'''


@unittest.skipUnless(sandbox_works(), "requires bubblewrap and a usable namespace")
class ReloadHelperTests(unittest.TestCase):
    MOD_DIR = f"/lib/modules/{os.uname().release}/updates/nvidia-rs"

    def reload(self, loaded=("nvidia_rs",), claim=False, refused="", no_rename="", hooks=KERNEL, boot_hook=None, **options):
        """Runs the reload to its end; self.installed is what the module directory holds then. BOOT_HOOK is the text of
        the installed boot hook."""
        def binds(work):
            (work / "refused").write_text(refused)
            (work / "no-rename").write_text(no_rename)
            if claim:
                (work / "claim").touch()
            (work / "running").mkdir(exist_ok=True)
            for name in loaded:
                (work / "running" / name / "holders").mkdir(exist_ok=True)
            drivers = work / "drivers/nvidia_rs"
            drivers.mkdir(parents=True)
            for name in (BDF, "bind", "unbind"):
                (drivers / name).touch()
            sbin = []
            if boot_hook is not None:
                (work / "sbin").mkdir()
                (work / "sbin/nvidia-rs-boot.sh").write_text(boot_hook)
                sbin = sandbox_bind_usr_local_sbin_args(work / "sbin")
            return ["--bind", str(work / "running"), "/sys/module", "--bind", str(work / "drivers"), "/sys/bus/pci/drivers",
                    "--bind", str(work / "modules"), "/usr/lib/modules", *sbin]

        def after(work):
            installed = work / "modules" / os.uname().release / "updates/nvidia-rs"
            self.installed = {path.name: path.readlink() if path.is_symlink() else path.read_bytes()
                              for path in installed.iterdir()}

        sysfs = {}
        for name in loaded:
            # nvidia_rs is unbound by then, and holds the helper.
            users = [other for other in loaded if (name, other) == (HELPER, "nvidia_rs")]
            sysfs |= {f"{name}/refcnt": f"{len(users)}\n", **{f"{name}/holders/{user}": "" for user in users}}
        sysfs |= options.pop("sysfs", {})
        options = {"installed": {"nvidia_rs.ko": b"old core", f"{BRIDGE_NAME}.ko": b"old bridge"}, "core": b"new core",
                   "bridge": b"new bridge", "helper": b"new helper", **options}
        result, ops = run_reload("quiet", hooks=hooks, tools=("dma_retention.py", *PAIR_TOOLS), sysfs=sysfs, binds=binds,
                                 after=after, **options)
        return result, ops, [op for op in ops if op.startswith(("insmod", "rmmod"))]

    LEGACY = KERNEL.replace(") echo nvidia_rs_dma_retention ;;", ") echo ;;")
    STAGE1 = [f"insmod {BRIDGE_NAME}", "insmod nvidia-modeset", "insmod nvidia-drm"]
    NEW = {"nvidia_rs.ko": b"new core", f"{BRIDGE_NAME}.ko": b"new bridge", f"{HELPER}.ko": b"new helper"}

    def test_helper_goes_in_before_the_core_and_is_installed_with_it(self):
        for loaded, removed in ((("nvidia_rs",), ["rmmod nvidia_rs"]), ((), []),
                                (("nvidia_rs", HELPER), ["rmmod nvidia_rs", f"rmmod {HELPER}"]), ((HELPER,), [f"rmmod {HELPER}"])):
            with self.subTest(loaded=loaded):
                result, ops, modules = self.reload(loaded)
                self.assertEqual(ops[0], f"sign nvidia_rs.ko {BRIDGE_NAME}.ko {HELPER}.ko")
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(modules, [*removed, f"insmod {HELPER}", "insmod nvidia_rs", *self.STAGE1])
                self.assertEqual(self.installed, self.NEW)

    def test_core_from_before_the_helper_needs_none(self):
        for loaded, removed in ((("nvidia_rs",), []), (("nvidia_rs", HELPER), [f"rmmod {HELPER}"])):
            with self.subTest(loaded=loaded):
                result, _, modules = self.reload(loaded, hooks=self.LEGACY, helper=None)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(modules, ["rmmod nvidia_rs", *removed, "insmod nvidia_rs", *self.STAGE1])
                self.assertNotIn(f"{HELPER}.ko", self.installed)

    def test_boot_hook_that_does_not_load_the_helper_first_is_refused_before_any_change(self):
        # The part of the hook that loads the core, as install_desktop_boot.sh writes it.
        source = (ROOT / "tools/install_desktop_boot.sh").read_text()
        start = source.index("if [ ! -d /sys/module/nvidia_rs_dma_retention ]")
        core = source.index("if [ ! -d /sys/module/nvidia_rs ]", start)
        helper, core = source[start:core], source[core:source.index("\nelse", core)] + "\nfi\n"
        head = f"#!/usr/bin/env bash\nFORM={RELEASE.split('.')[0]}\nDRIVER_VER={RELEASE}\n"
        commented = "".join(f"# {line}\n" for line in helper.splitlines())
        for hook, refused in ((helper + core, False), (core, True), (core + helper, True), (commented + core, True),
                              (helper, True)):
            with self.subTest(hook=hook[:60], refused=refused):
                result, ops, _ = self.reload(boot_hook=head + hook)
                if refused:
                    self.assertEqual((result.returncode, ops), (1, []), result.stderr)
                    self.assertIn("does not load nvidia_rs_dma_retention.ko before", result.stderr)
                    self.assertIn("tools/install_desktop_boot.sh", result.stderr)
                else:
                    self.assertEqual((result.returncode, self.installed), (0, self.NEW), result.stderr)
        # A core from before the helper boots with the old hook.
        result, _, _ = self.reload(boot_hook=head + core, hooks=self.LEGACY, helper=None)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_helper_comes_from_where_the_core_came_from(self):
        # A build removes or adds the repository's nvidia_rs.ko after the reload copied its core.
        repository = "/work/kernel-open/nvidia_rs.ko"
        old = {"nvidia_rs.ko": b"old core", f"{BRIDGE_NAME}.ko": b"old bridge", f"{HELPER}.ko": b"old helper"}
        for core, change, want in ((b"new core", f"rm {repository}", self.NEW),
                                   (None, f"echo late > {repository}", {**old, f"{BRIDGE_NAME}.ko": b"new bridge"})):
            with self.subTest(change=change):
                hooks = KERNEL.replace(") echo nvidia_rs_dma_retention ;;", f") {change}; echo nvidia_rs_dma_retention ;;")
                result, _, _ = self.reload(core=core, installed=old, hooks=hooks)
                self.assertEqual((result.returncode, self.installed), (0, want), result.stderr)

    def test_claim_or_missing_helper_is_refused_before_any_change(self):
        for options, said in (
                ({"loaded": ("nvidia_rs", HELPER), "sysfs": {f"{HELPER}/refcnt": "2\n"}}, "is retained"),
                ({"loaded": (HELPER,), "sysfs": {f"{HELPER}/refcnt": "1\n"}}, "is retained"),
                ({"loaded": ("nvidia_rs", HELPER), "sysfs": {f"{HELPER}/refcnt": "?\n"}}, "is unknown"),
                ({"loaded": ("nvidia_rs", HELPER), "hooks": KERNEL + FAILED_QUERY}, "is unknown"),
                ({"helper": None}, f"cannot copy /work/kernel-open/{HELPER}.ko"),
                ({"hooks": KERNEL.replace(") echo nvidia_rs_dma_retention ;;", ") return 1 ;;")}, "cannot read what")):
            with self.subTest(options=str(options)[:80]):
                result, ops, _ = self.reload(**options)
                self.assertEqual((result.returncode, ops), (1, []), result.stderr)
                self.assertIn(said, result.stderr)
                self.assertEqual(self.installed, {"nvidia_rs.ko": b"old core", f"{BRIDGE_NAME}.ko": b"old bridge"})

    def test_claim_of_the_teardown_or_a_refused_helper_stops_before_the_core(self):
        for options, modules_want, said in (
                ({"claim": True}, ["rmmod nvidia_rs", f"rmmod {HELPER}"], "stays loaded. It holds a PCI claim"),
                ({"claim": True, "hooks": self.LEGACY, "helper": None}, ["rmmod nvidia_rs", f"rmmod {HELPER}"],
                 "stays loaded. It holds a PCI claim"),
                ({"refused": HELPER}, ["rmmod nvidia_rs", f"rmmod {HELPER}", f"insmod {HELPER}"], "")):
            with self.subTest(options=options):
                result, ops, modules = self.reload(("nvidia_rs", HELPER), **options)
                self.assertEqual((result.returncode, modules), (2, modules_want), result.stderr)
                self.assertFalse([op for op in ops if op.startswith("systemctl start")])
                self.assertIn(said, result.stderr)
                self.assertIn("the stack is incomplete", result.stderr)
                self.assertEqual(self.installed, self.NEW if "helper" not in options else
                                 {name: text for name, text in self.NEW.items() if HELPER not in name})

    def test_failed_publication_leaves_a_core_beside_a_helper_it_goes_with(self):
        result, _, modules = self.reload(no_rename=f"{self.MOD_DIR}/{BRIDGE_NAME}.ko")
        self.assertEqual((result.returncode, modules), (1, []), result.stderr)
        self.assertEqual(self.installed, {"nvidia_rs.ko": b"old core", f"{BRIDGE_NAME}.ko": b"old bridge",
                                          f"{HELPER}.ko": b"new helper"})
        self.assertIn(f"the new {HELPER}.ko is in", result.stderr)
        result, _, modules = self.reload(no_rename=f"{self.MOD_DIR}/{HELPER}.ko")
        self.assertEqual((result.returncode, modules), (1, []), result.stderr)
        self.assertEqual(self.installed, {"nvidia_rs.ko": b"old core", f"{BRIDGE_NAME}.ko": b"old bridge"})

    @unittest.skipUnless(shutil.which("as") and shutil.which("readelf"), "requires GNU as and readelf")
    def test_helper_that_the_new_or_the_installed_core_does_not_fit_is_refused_before_any_change(self):
        def core(crc):
            export = ("nvdriver_pci_op", crc)
            return assemble(consumer("nvdriver_pci_op", crcs=[export]) + provider(("nv_rs_modeset_op", 0x1234ABCD)))

        helper = assemble(provider(("nvdriver_pci_op", 0x1)))
        bridge = assemble(BRIDGE)
        for new, old, said in ((0x2, 0x1, "the nvidia_rs.ko and nvidia_rs_dma_retention.ko this reload installs"),
                               (0x1, 0x2, "the installed nvidia_rs.ko and the nvidia_rs_dma_retention.ko this reload installs"),
                               (0x1, 0x1, None)):
            with self.subTest(new=new, old=old):
                result, ops, _ = self.reload(core=core(new), helper=helper, bridge=bridge, hooks=KERNEL.replace(PAIR_PASSES, ""),
                                             installed={"nvidia_rs.ko": core(old), f"{BRIDGE_NAME}.ko": bridge})
                if said:
                    self.assertEqual((result.returncode, ops), (1, []), result.stderr)
                    self.assertIn(f"{said} do not load together", result.stderr)
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)

    @unittest.skipUnless(shutil.which("as") and shutil.which("readelf"), "requires GNU as and readelf")
    def test_helper_that_the_kept_core_does_not_fit_is_refused_while_the_installed_bridge_needs_that_core(self):
        # A publication before this one put core B in, failed at its bridge and could not put core A back: it is kept.
        def core(helper_op, interface):
            return assemble(consumer(helper_op, crcs=[(helper_op, 0x1)]) + provider(("nv_rs_modeset_op", interface)))

        def bridge(interface):
            return assemble(consumer("nv_rs_modeset_op", crcs=[("nv_rs_modeset_op", interface)]))

        def helper(crc_of_a):
            return assemble(provider(("nvdriver_pci_a", crc_of_a), ("nvdriver_pci_b", 0x1)))

        keep = ".nvidia_rs.ko.old"
        a, b = core("nvdriver_pci_a", 0xA), core("nvdriver_pci_b", 0xB)
        apart = {"nvidia_rs.ko": b, f"{BRIDGE_NAME}.ko": bridge(0xA), keep: a, f"{HELPER}.ko": helper(0x1)}
        real = {"hooks": KERNEL.replace(PAIR_PASSES, ""), "core": b, "bridge": bridge(0xB)}
        for case, installed, new, refused in (
                ("needed", apart, helper(0x2), True),
                ("needed, unreadable", {**apart, keep: b"?"}, helper(0x2), True),
                ("needed, a link to nothing", {**apart, keep: Path("gone.ko")}, helper(0x2), True),
                ("needed, no core", {name: text for name, text in apart.items() if name != "nvidia_rs.ko"}, helper(0x2), True),
                ("needed, and fits", apart, helper(0x1) + b"\0", False),
                ("outdated", {**apart, "nvidia_rs.ko": core("nvdriver_pci_b", 0xA)}, helper(0x2), False),
                ("goes with neither", {**apart, keep: core("nvdriver_pci_a", 0xC)}, helper(0x2), False)):
            with self.subTest(case=case):
                result, ops, _ = self.reload(installed=installed, helper=new, **real)
                if refused:
                    self.assertEqual((result.returncode, ops, self.installed), (1, [], installed), result.stderr)
                    self.assertIn(f"{keep}, which the installed bridge needs, and", result.stderr)
                    self.assertIn("tools/install_desktop_boot.sh", result.stderr)
                else:
                    self.assertEqual((result.returncode, self.installed), (0, {
                        "nvidia_rs.ko": b, f"{BRIDGE_NAME}.ko": bridge(0xB), f"{HELPER}.ko": new}), result.stderr)
        # The core that was kept is there when the publication fails again.
        new = helper(0x1) + b"\0"
        result, _, _ = self.reload(installed=apart, helper=new, no_rename=f"{self.MOD_DIR}/{BRIDGE_NAME}.ko", **real)
        self.assertEqual((result.returncode, self.installed), (
            1, {"nvidia_rs.ko": a, f"{BRIDGE_NAME}.ko": bridge(0xA), f"{HELPER}.ko": new}), result.stderr)


if __name__ == "__main__":
    unittest.main()
