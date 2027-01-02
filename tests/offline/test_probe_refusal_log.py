"""nv_rs_probe (pci_driver.c): a GPU that the driver does not set up gets a kernel log line with its IDs."""
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import cc_cmd, run_probe

PRELUDE = r"""
#include <assert.h>
#include <errno.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
typedef uint32_t u32;
#define U32_MAX UINT32_MAX
struct device { int unused; };
struct pci_dev {
    u32 class;
    unsigned short vendor, device, subsystem_vendor, subsystem_device;
    bool is_virtfn;
    struct device dev;
};
struct pci_device_id { int unused; };
struct nv_rs_gpu_owner { int unused; };
struct nv_rs_pci { int unused; };
struct nv_rs_probe_info { u32 boot0, boot1, boot42; unsigned short vendor, device, subvendor, subdevice; };
static char logged[512];
static int create_error, released;
__attribute__((format(printf, 2, 3))) static void record(struct device *dev, const char *fmt, ...) {
    va_list args;
    (void)dev;
    va_start(args, fmt);
    vsnprintf(logged + strlen(logged), sizeof(logged) - strlen(logged), fmt, args);
    va_end(args);
}
#define dev_warn record
#define dev_info record
static const char *pci_target = "*";
static const char *pci_name(struct pci_dev *pdev) { (void)pdev; return "0000:01:00.0"; }
static bool nv_rs_pci_target_matches(const char *t, const char *n) { (void)t; (void)n; return true; }
static bool nv_rs_pci_admitted(int c, int s, int v, int d, int sv, int sd, bool explicit_target) {
    (void)c; (void)s; (void)v; (void)d; (void)sv; (void)sd; (void)explicit_target; return true;
}
static struct nv_rs_pci pci_lease;
static int nv_rs_pci_open(struct pci_dev *pdev, struct nv_rs_pci **lease) { (void)pdev; *lease = &pci_lease; return 0; }
static void nv_rs_sriov_maybe_unhide_msix(struct pci_dev *pdev) { (void)pdev; }
static int nv_rs_pci_read32(struct nv_rs_pci *lease, u32 offset, u32 *value) {
    (void)lease; *value = offset == 0 ? 0x117000a2U : 0x117000a1U; return 0;
}
static void nv_rs_pci_mark_removed(struct nv_rs_pci *lease) { (void)lease; }
static void nv_rs_pci_put(struct nv_rs_pci *lease) { (void)lease; released++; }
static bool nv_rs_pci_get(struct nv_rs_pci *lease) { (void)lease; return false; }
static struct nv_rs_gpu_owner gpu;
static int nv_rs_gpu_owner_create(struct nv_rs_pci *lease, struct nv_rs_probe_info *info, struct nv_rs_gpu_owner **owner) {
    (void)lease; (void)info; *owner = &gpu; return create_error;
}
static int nv_rs_dmabuf_register_block_pdev(struct pci_dev *pdev) { (void)pdev; return 0; }
static void nv_rs_dmabuf_unregister_block_pdev(struct pci_dev *pdev) { (void)pdev; }
static int nv_rs_acpi_power_register(struct pci_dev *pdev) { (void)pdev; return 0; }
static void nv_rs_acpi_power_unregister(struct pci_dev *pdev) { (void)pdev; }
static int nv_rs_gpu_owner_register_open(struct nv_rs_gpu_owner *owner) { (void)owner; return 0; }
static void nv_rs_gpu_owner_remove(struct nv_rs_gpu_owner *owner) { (void)owner; }
static struct nv_rs_gpu_owner *bound_owner;
static void pci_set_drvdata(struct pci_dev *pdev, void *data) { (void)pdev; bound_owner = data; }
static int nv_rs_rmapi_node_gpu_add_owned(struct pci_dev *pdev, u32 boot0, struct nv_rs_gpu_owner *owner) {
    (void)pdev; (void)boot0; (void)owner; return 0;
}
static void nv_rs_gpu_owner_set_rm_minor(struct nv_rs_gpu_owner *owner, int minor) {
    assert(owner == &gpu && minor == 0);
}
static void nv_rs_pci_rmapi_read32(void) {}
static void nv_rs_pci_rmapi_release(void) {}
static int nv_rs_rmapi_node_gpu_reader(struct pci_dev *pdev, void (*read)(void), void (*release)(void), void *lease) {
    (void)pdev; (void)read; (void)release; (void)lease; return 0;
}
static void nv_rs_rmapi_node_gpu_runtime(struct pci_dev *pdev, struct nv_rs_gpu_owner *owner) { (void)pdev; (void)owner; }
static bool nv_rs_hwmon_uses_worker_gv100(unsigned short vendor, unsigned short device) {
    (void)vendor; (void)device; return false;
}
static int nv_rs_hwmon_register(struct pci_dev *pdev) { (void)pdev; return 0; }
static u32 nv_rs_pdev_gpu_id(struct pci_dev *pdev) { (void)pdev; return 0x100; }
static void nv_rs_gsp_log_register(struct pci_dev *pdev, u32 gpu_id) { (void)pdev; (void)gpu_id; }
static void nv_rs_rmapi_hwmon_registered(u32 gpu_id) { (void)gpu_id; }
static bool nv_rs_runtime_engines(void) { return true; }
static uint64_t nv_rs_gpu_owner_session_id(const struct nv_rs_gpu_owner *o) { (void)o; return 1; } static void nv_rs_modeset_dma_note_gpu_probe(struct pci_dev *p, u32 g, uint64_t s) { (void)p; (void)g; (void)s; }
"""

MAIN = r"""
int main(void) {
    struct pci_dev pdev = { .class = 0x030200, .vendor = 0x10de, .device = 0x13bd,
                            .subsystem_vendor = 0x10de, .subsystem_device = 0x1160 };
    create_error = -ENODEV;
    assert(nv_rs_probe(&pdev, NULL) == -ENODEV && released == 1);
    assert(strstr(logged, "10de:13bd") && strstr(logged, "10de:1160") && strstr(logged, "0x117000a2"));
    assert(strstr(logged, "error -19"));
    logged[0] = 0;
    create_error = -ENOMEM;
    assert(nv_rs_probe(&pdev, NULL) == -ENOMEM && released == 2);
    assert(!bound_owner);
    assert(strstr(logged, "error -12"));
    logged[0] = 0;
    create_error = 0;
    assert(nv_rs_probe(&pdev, NULL) == 0 && released == 2);
    assert(bound_owner == &gpu);
    assert(!strstr(logged, "not bound"));
    return 0;
}
"""


class ProbeRefusalLogTests(unittest.TestCase):
    def test_a_refused_gpu_is_named_in_the_log(self):
        source = (ROOT / "kernel-open/nvidia/pci_driver.c").read_text()
        start = source.index("static int nv_rs_probe(")
        end = source.index("return error;\n}\n", source.index("fail_lease:", start)) + len("return error;\n}\n")
        with tempfile.TemporaryDirectory() as d:
            c, exe = Path(d) / "fixture.c", Path(d) / "fixture"
            c.write_text(PRELUDE + source[start:end] + MAIN)
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-Wno-unused-function", str(c), "-o", str(exe)],
                           check=True)
            run_probe(exe, "probe_refusal_log")


if __name__ == "__main__":
    unittest.main()
