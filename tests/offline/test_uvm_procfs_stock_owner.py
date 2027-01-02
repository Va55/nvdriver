"""Built-in UVM procfs leaves /proc/driver/nvidia-uvm to a stock nvidia_uvm that was already
loading when nvidia_rs registered its module notifier.

The uvm_node.c functions run on the host against a fixture of the kernel calls they make.
"""

import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

_VM_TESTS = str(Path(__file__).resolve().parents[2] / "tests/vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "kernel-open/nvidia/uvm_node.c"


def function(source, name):
    match = re.search(rf"(?m)^(?:static )?(?:bool|int|void) {name}\(void\)\n\{{[\s\S]*?\n\}}", source)
    if match is None:
        raise AssertionError(f"{name} not found in {SOURCE}")
    return match.group()


FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <string.h>

#define ENOMEM 12
#define ENODEV 19
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define pr_info_once(...) ((void)0)
#define pr_warn(...) ((void)0)
#define NV_RS_UVM_PROCFS_DIR_MODE 040555
/* Opt-in: stock detection walks module_kset, which needs the GPL-only kset_find_obj. */
#define NV_RS_GPL_SYSFS

enum module_state { MODULE_STATE_LIVE, MODULE_STATE_COMING, MODULE_STATE_GOING };
struct kset;
struct kobject { const char *name; struct kobject *parent; struct kset *kset; int refs; };
struct kset { struct kobject *member; };
struct module;
struct module_kobject { struct kobject kobj; struct module *mod; };
struct module { enum module_state state; struct module_kobject mkobj; };

static struct kset module_kset;
static struct kobject sys_module = { .name = "module" };
static struct module this_module = {
    .mkobj = { .kobj = { .name = "nvidia_rs", .parent = &sys_module, .kset = &module_kset } },
};
#define THIS_MODULE (&this_module)
static struct module stock = { .mkobj = { .kobj = { .name = "nvidia_uvm", .kset = &module_kset } } };

static struct kobject *kset_find_obj(struct kset *kset, const char *name)
{
    struct kobject *kobj = kset->member;

    if (!kobj || strcmp(kobj->name, name))
        return NULL;
    kobj->refs++;
    return kobj;
}
static void kobject_put(struct kobject *kobj) { assert(kobj->refs > 0); kobj->refs--; }

struct proc_dir_entry { int unused; };
static struct proc_dir_entry entries[16];
static unsigned made;
static struct proc_dir_entry *proc_mkdir_mode(const char *name, unsigned mode, struct proc_dir_entry *parent)
{
    (void)name; (void)mode; (void)parent;
    assert(made < 16);
    return &entries[made++];
}
/* nv_rs_uvm_proc_root_remove leaves the tree to the reap work. */
struct work_struct { int queued; };
static struct work_struct nv_rs_uvm_proc_reap_work;
#define NV_RS_SYSTEM_DFL_WQ 0
static bool queue_work(int wq, struct work_struct *work) { (void)wq; work->queued++; return true; }
static bool queue_delayed_work(int wq, struct work_struct *work, unsigned long delay)
{ (void)delay; return queue_work(wq, work); }
static struct proc_dir_entry *nv_rs_uvm_proc_root, *nv_rs_uvm_proc_gpus, *nv_rs_uvm_proc_dying_root;
static bool nv_rs_uvm_proc_exists, nv_rs_uvm_proc_yield;
static unsigned int nv_rs_uvm_proc_gen;

enum call { REGISTER_NB = 1, UNREGISTER_NB, MISC_REGISTER, CHARDEV_CREATE };
static enum call calls[4];
static unsigned ncalls;
static int misc_result, chardev_result;
struct notifier_block { int unused; };
static struct notifier_block nv_rs_uvm_proc_module_nb;
struct miscdevice { unsigned mode; };
static struct miscdevice nv_rs_uvm_device;
static void record(enum call call) { assert(ncalls < 4); calls[ncalls++] = call; }
static int register_module_notifier(struct notifier_block *nb) { assert(nb == &nv_rs_uvm_proc_module_nb); record(REGISTER_NB); return 0; }
static int unregister_module_notifier(struct notifier_block *nb) { assert(nb == &nv_rs_uvm_proc_module_nb); record(UNREGISTER_NB); return 0; }
static int misc_register(struct miscdevice *dev) { assert(dev == &nv_rs_uvm_device); record(MISC_REGISTER); return misc_result; }
static int nv_rs_uvm_chardev_create(void) { record(CHARDEV_CREATE); return chardev_result; }
static bool uvm_sysfs_compat;
static unsigned nv_rs_device_file_initial_mode(void) { return 0666; }
static unsigned nv_rs_uvm_module_config(void) { return 0; }
static void nv_rs_uvm_set_module_config(unsigned bits) { (void)bits; }
static bool nv_rs_sysfs_nvidia_uvm_linked, nv_rs_uvm_proc_module_nb_registered;
static bool nv_rs_rmapi_owns_standard_nodes(void) { return true; }
static int sysfs_create_link_nowarn(struct kobject *dir, struct kobject *target, const char *name)
{
    (void)dir; (void)target; (void)name;
    return 0;
}
int nv_rs_uvm_node_init(void);
"""

CHECKS = r"""
/* Whether nv_rs_uvm_proc_root_create made the tree; removes it again. */
static bool creates_tree(void)
{
    unsigned before = made;
    struct proc_dir_entry *root;
    bool created;

    assert(nv_rs_uvm_proc_root_create() == 0);
    root = nv_rs_uvm_proc_root;
    created = root != NULL;
    assert(created == (made == before + 3));
    if (created) {
        nv_rs_uvm_proc_root_remove();
        assert(nv_rs_uvm_proc_dying_root == root && nv_rs_uvm_proc_reap_work.queued);
        nv_rs_uvm_proc_dying_root = NULL;
        nv_rs_uvm_proc_reap_work.queued = 0;
    }
    assert(stock.mkobj.kobj.refs == 0);
    return created;
}

int main(void)
{
    assert(creates_tree());
    /* nvidia_uvm past its COMING notification (in /sys/module, init not run yet) or loaded. */
    module_kset.member = &stock.mkobj.kobj;
    stock.mkobj.mod = &stock;
    stock.state = MODULE_STATE_COMING;
    assert(!creates_tree());
    stock.state = MODULE_STATE_LIVE;
    assert(!creates_tree());
    assert(!nv_rs_uvm_proc_yield);
    /* Going away: its path is free again. */
    stock.state = MODULE_STATE_GOING;
    assert(creates_tree());
    /* A /sys/module entry without a loaded module (built-in parameters only). */
    stock.mkobj.mod = NULL;
    stock.state = MODULE_STATE_LIVE;
    assert(creates_tree());

    /* The notifier is watching before the UVM device can register a GPU. */
    uvm_sysfs_compat = true;
    assert(nv_rs_uvm_node_init() == 0);
    assert(ncalls == 2 && calls[0] == REGISTER_NB && calls[1] == CHARDEV_CREATE);
    assert(nv_rs_uvm_proc_module_nb_registered && nv_rs_sysfs_nvidia_uvm_linked);
    /* A device that cannot be registered leaves no notifier behind. */
    ncalls = 0;
    nv_rs_uvm_proc_module_nb_registered = nv_rs_sysfs_nvidia_uvm_linked = false;
    chardev_result = misc_result = -ENODEV;
    assert(nv_rs_uvm_node_init() == -ENODEV);
    assert(ncalls == 4 && calls[1] == CHARDEV_CREATE && calls[2] == MISC_REGISTER && calls[3] == UNREGISTER_NB);
    assert(!nv_rs_uvm_proc_module_nb_registered && !nv_rs_sysfs_nvidia_uvm_linked);
    return 0;
}
"""


class StockUvmOwnerTest(unittest.TestCase):
    def test_stock_uvm_loading_before_the_notifier_keeps_the_path(self):
        source = SOURCE.read_text(encoding="utf-8")
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "uvm-procfs-stock-owner.c"
            binary = Path(tmp) / "uvm-procfs-stock-owner"
            src.write_text("\n".join((
                FIXTURE,
                function(source, "nv_rs_uvm_stock_uvm_present"),
                function(source, "nv_rs_uvm_proc_root_remove"),
                function(source, "nv_rs_uvm_proc_root_create"),
                function(source, "nv_rs_uvm_node_init"),
                CHECKS,
            )))
            subprocess.run(
                [*cc_cmd(), "-UNDEBUG", "-std=c11", "-Wall", "-Wextra", "-Werror", src, "-o", binary],
                check=True,
                timeout=60,
            )
            subprocess.run([binary], check=True, timeout=5)

    def test_default_build_detects_stock_uvm_in_coming_state(self):
        # Without NV_RS_GPL_SYSFS the kset walk is gone: stock UVM is seen through its /sys/module entry instead.
        source = SOURCE.read_text(encoding="utf-8")
        fixture = FIXTURE.replace(
            "/* Opt-in: stock detection walks module_kset, which needs the GPL-only kset_find_obj. */\n"
            "#define NV_RS_GPL_SYSFS\n",
            "",
        )
        assert "NV_RS_GPL_SYSFS" not in fixture
        stubs = r"""
struct path { int unused; };
/* load_module creates /sys/module/nvidia_uvm before its init runs (COMING) and removes it on unload. */
static bool sys_module_uvm;
static int kern_path(const char *name, unsigned int flags, struct path *path)
{
    (void)flags; (void)path;
    return sys_module_uvm && !strcmp(name, "/sys/module/nvidia_uvm") ? 0 : -2;
}
static void path_put(struct path *path) { (void)path; }
"""
        default_checks = CHECKS.split("\nint main(void)")[0] + r"""
int main(void)
{
    assert(creates_tree());
    sys_module_uvm = true;
    assert(!creates_tree());
    sys_module_uvm = false;
    assert(creates_tree());
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "uvm-procfs-stock-owner-default.c"
            binary = Path(tmp) / "uvm-procfs-stock-owner-default"
            src.write_text("\n".join((
                fixture,
                stubs,
                function(source, "nv_rs_uvm_stock_uvm_present"),
                function(source, "nv_rs_uvm_proc_root_remove"),
                function(source, "nv_rs_uvm_proc_root_create"),
                default_checks,
            )), encoding="utf-8")
            subprocess.run(
                [*cc_cmd(), "-UNDEBUG", "-std=c11", "-Wall", "-Wextra", "-Werror", "-Wno-unused-function",
                 "-Wno-unused-variable", src, "-o", binary],
                check=True,
                timeout=60,
            )
            subprocess.run([binary], check=True, timeout=5)


if __name__ == "__main__":
    unittest.main()
