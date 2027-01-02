"""uvm_sysfs_compat defaults on so libcuda's /sys/module/nvidia_uvm probe passes in VFIO guests.

Stock libcuda checks /sys/module/nvidia_uvm/initstate during cuInit. When nvidia_rs owns the
major-195 nodes (registration or compat_chardev_major), the link must be present without asking
the user to pass uvm_sysfs_compat=1; the parameter stays as an opt-out (=0).

Under the same condition /dev/nvidia-rs-uvm is minor 0 of a two-minor region "nvidia-uvm", as stock's
uvm_chardev_create makes it: NVML and libcuda compare /dev/nvidia-uvm with that major in /proc/devices and start the
setuid nvidia-modprobe when it does not match. In every other case, and when a step fails, it is a misc device.

The fixture compiles the nv_rs_uvm_node_init() and character device code as written from
kernel-open/nvidia/uvm_node.c, and nv_rs_devnode_class() from rmapi_node.c, against mock
kobject/miscdevice/cdev/sysfs helpers and checks the link decision and the device.
"""
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "kernel-open/nvidia/uvm_node.c"
RMAPI_SOURCE = ROOT / "kernel-open/nvidia/rmapi_node.c"

FIXTURE = r"""
#include <assert.h>
#include <stdint.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>

typedef uint16_t u16;
typedef uint32_t u32;
/* the kernel configuration nv_rs_uvm_module_config reads: none in the fixture */
#define IS_ENABLED(option) 0
typedef unsigned short umode_t;
struct kobject { struct kobject *parent; };
struct miscdevice { int minor; const char *name; umode_t mode; };
struct module { struct { struct kobject kobj; } mkobj; };
static struct module fixture_module;
static struct kobject fixture_parent;
#define THIS_MODULE (&fixture_module)
static struct miscdevice nv_rs_uvm_device = { .name = "nvidia-rs-uvm" };
#define module_param(name, type, perm)
#define MODULE_PARM_DESC(name, desc)

static int fixture_owns;
static int fixture_link_result;
static int fixture_link_calls;
static int fixture_misc_register_result;
static int fixture_misc_calls;

static int nv_rs_rmapi_owns_standard_nodes(void) { return fixture_owns; }
static u16 nv_rs_device_file_initial_mode(void) { return 0600; }
static void nv_rs_uvm_set_module_config(u32 bits) { (void)bits; }
#define pr_notice(...) ((void)0)
struct notifier_block { int unused; };
static struct notifier_block nv_rs_uvm_proc_module_nb;
static bool nv_rs_uvm_proc_module_nb_registered;
static int register_module_notifier(struct notifier_block *nb) { (void)nb; return 0; }
static int unregister_module_notifier(struct notifier_block *nb) { (void)nb; return 0; }
#define pr_warn(...) ((void)0)
static int misc_register(struct miscdevice *dev)
{
    (void)dev;
    fixture_misc_calls++;
    return fixture_misc_register_result;
}

/* The character device calls. Call number fixture_fail fails; `live` has a bit for everything not undone. */
#define ENOMEM 12
#define EOPNOTSUPP 95
#define ERR_PTR(err) ((void *)(intptr_t)(err))
#define PTR_ERR(ptr) ((int)(intptr_t)(ptr))
#define IS_ERR(ptr) ((uintptr_t)(ptr) >= (uintptr_t)-4095)
#define NV_RS_CLASS_CREATE_NO_OWNER
#define KERNEL_VERSION(a, b, c) (((a) << 16) + ((b) << 8) + (c))
#define LINUX_VERSION_CODE KERNEL_VERSION(6, 4, 0)
enum { REGION = 1, CDEV = 2, DEVICE = 4 };
typedef uint32_t dev_t_fixture;
#define dev_t dev_t_fixture
struct file_operations { int unused; };
static const struct file_operations nv_rs_uvm_fops;
struct cdev { const struct file_operations *ops; struct module *owner; };
struct device { int unused; };
struct class { char *(*devnode)(struct device *dev, umode_t *mode); };
static struct class fixture_class, *nv_rs_compat_class;
static struct device fixture_device;
static int fixture_fail, fixture_step, fixture_classes;
static unsigned int live;
static bool fails(void) { return ++fixture_step == fixture_fail; }
static char *nv_rs_compat_devnode(struct device *dev, umode_t *mode) { (void)dev; (void)mode; return NULL; }
static struct class *class_create(const char *name)
{
    assert(!strcmp(name, "nvidia-rs-compat"));
    if (fails())
        return ERR_PTR(-ENOMEM);
    fixture_classes++;
    return &fixture_class;
}
static int alloc_chrdev_region(dev_t *dev, unsigned int first, unsigned int count, const char *name)
{
    assert(first == 0 && count == 2 && !strcmp(name, "nvidia-uvm") && !live);
    if (fails())
        return -16;
    *dev = 237u << 20;
    live |= REGION;
    return 0;
}
static void unregister_chrdev_region(dev_t dev, unsigned int count)
{
    assert(dev == 237u << 20 && count == 2 && live == REGION);
    live = 0;
}
static void cdev_init(struct cdev *cdev, const struct file_operations *ops) { cdev->ops = ops; }
static int cdev_add(struct cdev *cdev, dev_t dev, unsigned int count)
{
    assert(cdev->ops == &nv_rs_uvm_fops && cdev->owner == THIS_MODULE);
    assert(dev == 237u << 20 && count == 1 && live == REGION);
    if (fails())
        return -ENOMEM;
    live |= CDEV;
    return 0;
}
static void cdev_del(struct cdev *cdev)
{
    assert(cdev->ops == &nv_rs_uvm_fops && live == (REGION | CDEV));
    live &= ~CDEV;
}
static struct device *device_create(struct class *class, struct device *parent, dev_t dev, void *data,
                                    const char *fmt, const char *name)
{
    assert(class == &fixture_class && class->devnode == nv_rs_compat_devnode && !parent && !data);
    assert(dev == 237u << 20 && !strcmp(fmt, "%%s") && !strcmp(name, "nvidia-rs-uvm"));
    assert(live == (REGION | CDEV));
    if (fails())
        return ERR_PTR(-ENOMEM);
    live |= DEVICE;
    return &fixture_device;
}
static void device_unregister(struct device *dev)
{
    assert(dev == &fixture_device && live == (REGION | CDEV | DEVICE));
    live &= ~DEVICE;
}
static int sysfs_create_link_nowarn(struct kobject *parent, struct kobject *target, const char *name)
{
    (void)parent; (void)target;
    if (strcmp(name, "nvidia_uvm") != 0)
        return -1;
    fixture_link_calls++;
    return fixture_link_result;
}

%s

%s

%s

int main(int argc, char **argv)
{
    if (argc != 6)
        return 2;
    fixture_owns = atoi(argv[1]);
    int disable = atoi(argv[2]);
    fixture_link_result = atoi(argv[3]);
    fixture_misc_register_result = atoi(argv[4]);
    fixture_fail = atoi(argv[5]);
    if (disable)
        uvm_sysfs_compat = false;
    fixture_module.mkobj.kobj.parent = &fixture_parent;
    int rc = nv_rs_uvm_node_init();
    printf("rc=%%d linked=%%d calls=%%d param=%%d mode=0o%%o\n", rc,
           (int)nv_rs_sysfs_nvidia_uvm_linked, fixture_link_calls, (int)uvm_sysfs_compat,
           (unsigned int)nv_rs_uvm_device.mode);
    /* One device or the other, and a failed step leaves nothing behind. */
    assert(live == (nv_rs_uvm_chardev ? REGION | CDEV | DEVICE : 0));
    printf("chardev=%%d misc=%%d\n", nv_rs_uvm_chardev != NULL, fixture_misc_calls);
    if (nv_rs_uvm_chardev) {
        nv_rs_uvm_chardev_destroy();
        assert(!live && !nv_rs_uvm_chardev);
        assert(nv_rs_devnode_class() == &fixture_class && fixture_classes == 1);
    }
    return 0;
}
"""


# The GPL-only paths (sysfs alias, character device) are opt-in. The main binary builds them; the
# default binary builds the -EOPNOTSUPP fallbacks that an unopted build ships.
GPL_OPT_IN = "#define NV_RS_GPL_SYSFS\n#define NV_RS_GPL_CLASS_DEVICE\n"


def between(path, first, last):
    source = path.read_text()
    start = source.index(first)
    return source[start:source.index(last, start)]


def extract_sources():
    return (
        between(RMAPI_SOURCE, "struct class *nv_rs_devnode_class(void)\n{", "static DEFINE_MUTEX("),
        between(SOURCE, "#define NV_RS_UVM_MINORS", "/* /proc/driver/nvidia-uvm: the entries stock"),
        between(SOURCE, "static bool uvm_sysfs_compat", "static void nv_rs_uvm_drain_cpu_dma_ht"),
    )


class UvmSysfsCompatDefault(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.source = SOURCE.read_text()
        cls.tmp = tempfile.TemporaryDirectory()
        cls.dir = Path(cls.tmp.name)
        c_source = cls.dir / "fixture.c"
        c_source.write_text("#include <string.h>\n" + GPL_OPT_IN + FIXTURE % extract_sources())
        cls.binary = cls.dir / "fixture"
        default_source = cls.dir / "fixture-default.c"
        default_source.write_text("#include <string.h>\n" + FIXTURE % extract_sources())
        cls.default_binary = cls.dir / "fixture-default"
        compiler = shutil.which("cc")
        if not compiler:
            raise unittest.SkipTest("requires cc")
        subprocess.run([compiler, "-std=c11", "-Wall", "-Wextra", "-Werror",
                        str(c_source), "-o", str(cls.binary)], check=True)
        # The default build leaves the GPL-only fixture helpers unused.
        subprocess.run([compiler, "-std=c11", "-Wall", "-Wextra", "-Werror", "-Wno-unused-function",
                        "-Wno-unused-variable", str(default_source), "-o", str(cls.default_binary)], check=True)

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def run_init(self, owns, disable=False, link_result=0, misc_result=0, fail_step=0, binary=None):
        proc = subprocess.run([str(binary or self.binary), str(int(owns)), str(int(disable)),
                               str(link_result), str(misc_result), str(fail_step)],
                              check=True, capture_output=True, text=True)
        fields = dict(item.split("=") for item in proc.stdout.split())
        return {key: int(value, 0) for key, value in fields.items()}

    def test_default_links_nvidia_uvm_when_nvdriver_owns_major_195(self):
        state = self.run_init(owns=1)
        self.assertEqual(state, {"rc": 0, "linked": 1, "calls": 1, "param": 1, "mode": 0o600, "chardev": 1, "misc": 0})

    def test_default_build_keeps_the_misc_device_and_no_alias(self):
        # Without the GPL opt-ins: no character device (-EOPNOTSUPP) and no sysfs alias.
        state = self.run_init(owns=1, binary=self.default_binary)
        self.assertEqual(state, {"rc": 0, "linked": 0, "calls": 0, "param": 1, "mode": 0o600, "chardev": 0, "misc": 1})

    def test_explicit_disable_keeps_link_off(self):
        state = self.run_init(owns=1, disable=True)
        self.assertEqual(state, {"rc": 0, "linked": 0, "calls": 0, "param": 0, "mode": 0o600, "chardev": 0, "misc": 1})

    def test_link_stays_off_when_stock_owns_major_195(self):
        state = self.run_init(owns=0)
        self.assertEqual(state, {"rc": 0, "linked": 0, "calls": 0, "param": 1, "mode": 0o600, "chardev": 0, "misc": 1})

    def test_failed_link_leaves_state_unlinked(self):
        state = self.run_init(owns=1, link_result=-17)
        self.assertEqual(state, {"rc": 0, "linked": 0, "calls": 1, "param": 1, "mode": 0o600, "chardev": 1, "misc": 0})

    def test_failed_character_device_falls_back_to_the_misc_device(self):
        for fail_step, step in enumerate(("class", "region", "cdev", "device"), 1):
            with self.subTest(step=step):
                state = self.run_init(owns=1, fail_step=fail_step)
                self.assertEqual(state, {"rc": 0, "linked": 1, "calls": 1, "param": 1, "mode": 0o600,
                                         "chardev": 0, "misc": 1})
                state = self.run_init(owns=1, fail_step=fail_step, misc_result=-16)
                self.assertEqual(state, {"rc": -16, "linked": 0, "calls": 0, "param": 1, "mode": 0o600,
                                         "chardev": 0, "misc": 1})

    def test_scripts_know_the_node_in_both_subsystems(self):
        for name in ("tools/install_desktop_boot.sh", "packaging/arch/62-nvdriver-dev.rules"):
            rules = re.findall(r'(?m)^SUBSYSTEM=="([^"]*)", KERNEL=="([^"]*)"', (ROOT / name).read_text())
            subsystems = {sub for subs, kernel in rules if "nvidia-rs-uvm" in kernel.split("|") for sub in subs.split("|")}
            self.assertEqual(subsystems, {"misc", "nvidia-rs-compat"}, name)
        for sub in ("misc", "nvidia-rs-compat"):
            self.assertIn(f"/sys/class/{sub}/nvidia-rs-uvm", (ROOT / "tools/dev_mode.sh").read_text())
            self.assertRegex((ROOT / "tools/ioctl_capture/capture_stock.sh").read_text(),
                             rf"udevadm trigger --action=add .*--subsystem-match={sub}\b")
            trigger = (ROOT / "tools/install_desktop_boot.sh").read_text().split(f"--subsystem-match={sub} ", 1)[1]
            self.assertIn("--sysname-match='nvidia-rs-uvm'", trigger.split("|| true", 1)[0])

    def test_scripts_know_the_gpu_node_in_both_subsystems(self):
        """Its own major number since it left the misc devices; an older module may still be loaded."""
        node = "nvidia-rs-rmapi-gpu[0-9]*"
        for name in ("tools/install_desktop_boot.sh", "packaging/arch/62-nvdriver-dev.rules"):
            rules = re.findall(r'(?m)^SUBSYSTEM=="([^"]*)", KERNEL=="([^"]*)"', (ROOT / name).read_text())
            subsystems = {sub for subs, kernel in rules if node in kernel.split("|") for sub in subs.split("|")}
            self.assertEqual(subsystems, {"misc", "nvidia-rs-compat"}, name)
        for sub in ("misc", "nvidia-rs-compat"):
            self.assertIn(f"/sys/class/{sub}/{node}", (ROOT / "tools/dev_mode.sh").read_text())
            trigger = (ROOT / "tools/install_desktop_boot.sh").read_text().split(f"--subsystem-match={sub} ", 1)[1]
            self.assertIn(f"--sysname-match='{node}'", trigger.split("|| true", 1)[0])

    def test_dev_mode_status_reports_an_older_installed_rule(self):
        rule = self.dir / "installed.rules"
        script = self.dir / "tools/dev_mode.sh"
        script.parent.mkdir()
        script.write_text((ROOT / "tools/dev_mode.sh").read_text().replace(
            "RULE=/etc/udev/rules.d/62-nvdriver-dev.rules", f"RULE={rule}"))
        source = "packaging/arch/62-nvdriver-dev.rules"
        (self.dir / source).parent.mkdir(parents=True)
        current = (ROOT / source).read_text()
        (self.dir / source).write_text(current)
        # tools/dev_health.sh takes ": on" for a rule that covers every node.
        for installed, on in ((None, False), (current, True), (current.replace("|nvidia-rs-compat", ""), False)):
            if installed is not None:
                rule.write_text(installed)
            out = subprocess.run(["sh", str(script), "status"], check=True, capture_output=True, text=True).stdout
            self.assertEqual(": on" in out, on, out)

    def test_namespace_launcher_takes_the_node_for_ours(self):
        subprocess.run([sys.executable, str(ROOT / "tools/rmapi_namespace_launcher.py"), "--self-check"],
                       check=True, capture_output=True, text=True)

    def test_param_description_documents_default_enabled(self):
        match = re.search(r"MODULE_PARM_DESC\(uvm_sysfs_compat,\s*\"([^\"]*)\"\);", self.source)
        self.assertIsNotNone(match)
        self.assertIn("default 1", match.group(1))


if __name__ == "__main__":
    unittest.main()
