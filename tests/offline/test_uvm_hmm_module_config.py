"""HMM H1: the stock open module's switches uvm_enable_va_space_mm and uvm_disable_hmm reach the Rust side.

The fixture compiles nv_rs_uvm_node_init() and nv_rs_uvm_module_config() as written in kernel-open/nvidia/uvm_node.c
against mock helpers, sets the two module parameters, and checks the ModuleConfig bits handed to
nv_rs_uvm_set_module_config (nv_rs_core::uvm::va_space::ModuleConfig: MMU_NOTIFIERS 1, CONFIG_HMM 2,
ENABLE_VA_SPACE_MM 4, DISABLE_HMM 8) and that no switch is reported: both count since H3 (uvm_enable_va_space_mm since H2). The
kernel configuration is the fixture's too: IS_ENABLED(CONFIG_MMU_NOTIFIER) is a macro of the build, and the HMM
symbols (CONFIG_HMM_MIRROR, CONFIG_DEVICE_PRIVATE, NV_RS_HAVE_MIGRATE_DEVICE_RANGE) are defined or not per binary,
so every bit is checked against its source.
"""
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "kernel-open/nvidia/uvm_node.c"

FIXTURE = r"""
#include <stdint.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint16_t u16;
typedef uint32_t u32;
#ifndef FIXTURE_MMU_NOTIFIER
#define FIXTURE_MMU_NOTIFIER 0
#endif
#ifndef PAGE_SIZE
#define PAGE_SIZE 4096UL
#endif
#define IS_ENABLED(option) FIXTURE_##option
#define FIXTURE_CONFIG_MMU_NOTIFIER FIXTURE_MMU_NOTIFIER
typedef unsigned short umode_t;
struct kobject { struct kobject *parent; };
struct miscdevice { int minor; const char *name; umode_t mode; };
struct module { struct { struct kobject kobj; } mkobj; };
static struct module fixture_module;
#define THIS_MODULE (&fixture_module)
static struct miscdevice nv_rs_uvm_device;
#define module_param(name, type, perm)
#define MODULE_PARM_DESC(name, desc)

static u32 fixture_bits = 0xffffffffu;
static int fixture_notices;
static int nv_rs_rmapi_owns_standard_nodes(void) { return 0; }
static u16 nv_rs_device_file_initial_mode(void) { return 0600; }
static void nv_rs_uvm_set_module_config(u32 bits) { fixture_bits = bits; }
#define pr_notice(...) (fixture_notices++)
struct notifier_block { int unused; };
static struct notifier_block nv_rs_uvm_proc_module_nb;
static bool nv_rs_uvm_proc_module_nb_registered;
static int register_module_notifier(struct notifier_block *nb) { (void)nb; return 0; }
static int unregister_module_notifier(struct notifier_block *nb) { (void)nb; return 0; }
#define pr_warn(...) ((void)0)
static int misc_register(struct miscdevice *dev) { (void)dev; return 0; }
static int nv_rs_uvm_chardev_create(void) { return -1; }
static int __attribute__((unused)) sysfs_create_link_nowarn(struct kobject *parent, struct kobject *target, const char *name)
{
    (void)parent; (void)target; (void)name;
    return 0;
}

%s

int main(int argc, char **argv)
{
    if (argc != 3)
        return 2;
    uvm_enable_va_space_mm = atoi(argv[1]);
    uvm_disable_hmm = atoi(argv[2]) != 0;
    int rc = nv_rs_uvm_node_init();
    printf("rc=%%d bits=%%u notices=%%d\n", rc, fixture_bits, fixture_notices);
    return 0;
}
"""


def extract_init_source():
    source = SOURCE.read_text()
    start = source.index("static bool uvm_sysfs_compat")
    end = source.index("static void nv_rs_uvm_drain_cpu_dma_ht")
    return source[start:end]


HMM_SYMBOLS = ["-DCONFIG_HMM_MIRROR", "-DCONFIG_DEVICE_PRIVATE", "-DNV_RS_HAVE_MIGRATE_DEVICE_RANGE"]
# one binary per kernel configuration: none, MMU notifiers only, HMM only, both, and HMM with one symbol missing
KERNELS = {
    "none": [],
    "notifiers": ["-DFIXTURE_MMU_NOTIFIER=1"],
    "hmm": HMM_SYMBOLS,
    "both": ["-DFIXTURE_MMU_NOTIFIER=1"] + HMM_SYMBOLS,
    "hmm_without_migrate": HMM_SYMBOLS[:2],
    # a kernel with 64 KiB pages: nvidia_rs's pageable service maps 4 KiB pages only, so no CONFIG_HMM bit
    "hmm_64k_pages": HMM_SYMBOLS + ["-DPAGE_SIZE=65536UL"],
    # default non-GPL KBUILD build has no mmgrab/mmput/mmdrop (SD-5225): must not advertise MMU_NOTIFIERS/CONFIG_HMM
    "kbuild_default": ['-DKBUILD_MODNAME="nvidia_rs"', "-DFIXTURE_MMU_NOTIFIER=1"] + HMM_SYMBOLS,
    # opt-in GPL mm-ref KBUILD build advertises MMU_NOTIFIERS and CONFIG_HMM normally
    "kbuild_gpl_mm_ref": [
        '-DKBUILD_MODNAME="nvidia_rs"',
        "-DNV_RS_GPL_MM_REF=1",
        "-DFIXTURE_MMU_NOTIFIER=1",
    ] + HMM_SYMBOLS,
}


SUBPROCESS_TIMEOUT = 60


class UvmHmmModuleConfig(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory()
        c_source = Path(cls.tmp.name) / "fixture.c"
        c_source.write_text(FIXTURE % extract_init_source())
        compiler = shutil.which("cc")
        if not compiler:
            raise unittest.SkipTest("requires cc")
        cls.binaries = {}
        for name, flags in KERNELS.items():
            binary = Path(cls.tmp.name) / f"fixture-{name}"
            subprocess.run([compiler, "-std=c11", "-Wall", "-Wextra", "-Werror", *flags, str(c_source), "-o",
                            str(binary)], check=True, timeout=SUBPROCESS_TIMEOUT)
            cls.binaries[name] = binary

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def run_init(self, enable_va_space_mm, disable_hmm, kernel="none"):
        proc = subprocess.run([str(self.binaries[kernel]), str(enable_va_space_mm), str(int(disable_hmm))],
                              check=True, capture_output=True, text=True, timeout=SUBPROCESS_TIMEOUT)
        return {key: int(value) for key, value in (item.split("=") for item in proc.stdout.split())}

    def test_kernel_configuration_reaches_its_bits(self):
        # CONFIG_MMU_NOTIFIER -> 0x1; CONFIG_HMM_MIRROR + CONFIG_DEVICE_PRIVATE + migrate_device_range() -> 0x2
        for kernel, bits in (("none", 0x4), ("notifiers", 0x5), ("hmm", 0x6), ("both", 0x7),
                             ("hmm_without_migrate", 0x4), ("hmm_64k_pages", 0x4),
                             ("kbuild_default", 0x4), ("kbuild_gpl_mm_ref", 0x7)):
            self.assertEqual(self.run_init(1, False, kernel), {"rc": 0, "bits": bits, "notices": 0}, kernel)
        self.assertEqual(self.run_init(0, True, "both"), {"rc": 0, "bits": 0xb, "notices": 0})
        self.assertEqual(self.run_init(0, True, "kbuild_default"), {"rc": 0, "bits": 0x8, "notices": 0})
        self.assertEqual(self.run_init(0, True, "kbuild_gpl_mm_ref"), {"rc": 0, "bits": 0xb, "notices": 0})

    def test_defaults_report_va_space_mm_and_no_notice(self):
        self.assertEqual(self.run_init(1, False), {"rc": 0, "bits": 0x4, "notices": 0})

    def test_each_switch_reaches_its_bit_without_a_notice(self):
        self.assertEqual(self.run_init(0, False), {"rc": 0, "bits": 0x0, "notices": 0})
        self.assertEqual(self.run_init(1, True), {"rc": 0, "bits": 0xc, "notices": 0})
        self.assertEqual(self.run_init(0, True), {"rc": 0, "bits": 0x8, "notices": 0})

    def test_any_nonzero_enable_counts_as_enabled_as_stock(self):
        # uvm_va_space_mm.c tests `if (uvm_enable_va_space_mm)`: 2 enables it as 1 does; it counts since H2, so it is
        # not reported
        self.assertEqual(self.run_init(2, False), {"rc": 0, "bits": 0x4, "notices": 0})


if __name__ == "__main__":
    unittest.main()
