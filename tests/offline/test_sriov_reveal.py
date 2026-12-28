"""Exercise kernel-open/nvidia/sriov_reveal.c under ftrace-enabled and fallback builds."""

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

PRELUDE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t  u8;
typedef uint16_t u16;
typedef uint32_t u32;

#define U32_MAX ((u32)~0U)
#define KERNEL_VERSION(a, b, c) (((a) << 16) + ((b) << 8) + (c))
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define notrace

#define PCI_VENDOR_ID_NVIDIA        0x10deU
#define PCI_ANY_ID                  (~0U)
#define PCI_BASE_CLASS_DISPLAY      0x03U
#define PCIBIOS_SUCCESSFUL          0
#define PCIBIOS_DEVICE_NOT_FOUND    0x86
#define PCIBIOS_BAD_REGISTER_NUMBER 0x87

#define PCI_EXT_CAP_ID(header) ((header) & 0x0000ffffU)
#define PCI_EXT_CAP_ID_ARI   0x0eU
#define PCI_EXT_CAP_ID_SRIOV 0x10U
#define PCI_EXT_CAP_ID_REBAR 0x15U

#define PCI_SRIOV_INITIAL_VF 0x0c
#define PCI_SRIOV_TOTAL_VF   0x0e
#define PCI_SRIOV_NUM_VF     0x10

#define NV_RS_GA10X_REBAR_CAP_OFF      0x0bb0
#define NV_RS_GA10X_SRIOV_CAP_OFF      0x0bcc
#define NV_RS_GA10X_ARI_CAP_OFF        0x0c14
#define NV_RS_GA10X_MSIX_CAP_OFF       0x00c8
#define NV_RS_GA10X_PRIV_MISC_1_OFF    0x041c
#define NV_RS_GA10X_HIDE_MSIX_CAP_BIT  (1U << 29)
#define NV_RS_GA10X_MAX_VFS            16U
#define NV_RS_GA10X_NON_ARI_MAX_VFS    4U

#define FTRACE_OPS_FL_SAVE_REGS (1UL << 0)
#define FTRACE_OPS_FL_IPMODIFY  (1UL << 1)
#define FTRACE_OPS_FL_RECURSION (1UL << 2)

#define module_param(name, type, perm)
#define MODULE_PARM_DESC(name, desc)
#define module_param_call(name, set, get, arg, perm) \
    static int (*const _nv_rs_unused_##name)(const char *, const struct kernel_param *) __attribute__((unused)) = (set)
#define pr_info(...) ((void)0)
#define pr_warn(...) ((void)0)
#define pr_err(...)  ((void)0)
#define dev_info(dev, ...) ((void)(dev))
#define dev_warn(dev, ...) ((void)(dev))

struct kernel_param { int unused; };
struct device { int id; };
struct pci_bus {
    bool ari_enabled;
    struct pci_dev *owner;
};

struct pci_dev {
    struct device dev;
    struct pci_bus *bus;
    unsigned int devfn;
    u16 vendor;
    u16 device;
    u32 class;
    bool is_virtfn;
    bool disconnected;
    u8 msix_cap;
    const char *bdf;
    u32 cfg_dword[0x1000 / 4];
    bool fail_read_at_rebar;
    bool fail_read_at_sriov;
    bool fail_read_at_initial_vf;
    bool fail_write_priv_misc;
    bool sticky_hide_msix;
    u16 std_ext_cap_sriov;
    u16 std_ext_cap_ari;
    u16 last_written_word_off;
    u16 last_written_word_val;
    int word_writes;
};

struct ftrace_regs {
    bool has_args;
    unsigned long ip;
};

struct ftrace_ops {
    void (*func)(unsigned long, unsigned long, struct ftrace_ops *, struct ftrace_regs *);
    unsigned long flags;
    unsigned long filter_ip;
    bool filter_active;
    bool reg_active;
};

static inline int param_get_bool(char *buf, const struct kernel_param *kp)
{
    (void)buf; (void)kp; return 0;
}

static inline const char *pci_name(const struct pci_dev *dev) { return dev ? dev->bdf : NULL; }
static inline bool pci_dev_is_disconnected(const struct pci_dev *dev) { return dev && dev->disconnected; }
static inline bool pci_ari_enabled(struct pci_bus *bus) { return bus && bus->ari_enabled; }

static inline int pci_bus_read_config_dword(struct pci_bus *bus, unsigned int devfn, int where, u32 *val)
{
    (void)devfn;
    if (!bus || !bus->owner || where < 0 || where + 4 > 0x1000 || (where & 3))
        return PCIBIOS_BAD_REGISTER_NUMBER;
    struct pci_dev *dev = bus->owner;
    if (where == NV_RS_GA10X_REBAR_CAP_OFF && dev->fail_read_at_rebar)
        return PCIBIOS_DEVICE_NOT_FOUND;
    if (where == NV_RS_GA10X_SRIOV_CAP_OFF && dev->fail_read_at_sriov)
        return PCIBIOS_DEVICE_NOT_FOUND;
    *val = dev->cfg_dword[where / 4];
    return PCIBIOS_SUCCESSFUL;
}

static inline int pci_bus_read_config_word(struct pci_bus *bus, unsigned int devfn, int where, u16 *val)
{
    (void)devfn;
    if (!bus || !bus->owner || where < 0 || where + 2 > 0x1000 || (where & 1))
        return PCIBIOS_BAD_REGISTER_NUMBER;
    struct pci_dev *dev = bus->owner;
    if (where == NV_RS_GA10X_SRIOV_CAP_OFF + PCI_SRIOV_INITIAL_VF && dev->fail_read_at_initial_vf)
        return PCIBIOS_DEVICE_NOT_FOUND;
    u32 d = dev->cfg_dword[where / 4];
    *val = (u16)((where & 2) ? (d >> 16) : (d & 0xffffU));
    return PCIBIOS_SUCCESSFUL;
}

static inline int pci_bus_write_config_word(struct pci_bus *bus, unsigned int devfn, int where, u16 val)
{
    (void)devfn;
    if (!bus || !bus->owner || where < 0 || where + 2 > 0x1000 || (where & 1))
        return PCIBIOS_BAD_REGISTER_NUMBER;
    struct pci_dev *dev = bus->owner;
    u32 d = dev->cfg_dword[where / 4];
    if (where & 2)
        d = (d & 0x0000ffffU) | ((u32)val << 16);
    else
        d = (d & 0xffff0000U) | (u32)val;
    dev->cfg_dword[where / 4] = d;
    dev->last_written_word_off = (u16)where;
    dev->last_written_word_val = val;
    ++dev->word_writes;
    return PCIBIOS_SUCCESSFUL;
}

static inline int pci_read_config_dword(const struct pci_dev *dev, int where, u32 *val)
{
    return pci_bus_read_config_dword(dev ? dev->bus : NULL, dev ? dev->devfn : 0, where, val);
}

static inline int pci_write_config_dword(struct pci_dev *dev, int where, u32 val)
{
    if (!dev || where < 0 || where + 4 > 0x1000 || (where & 3))
        return PCIBIOS_BAD_REGISTER_NUMBER;
    if (where == NV_RS_GA10X_PRIV_MISC_1_OFF && dev->fail_write_priv_misc)
        return PCIBIOS_DEVICE_NOT_FOUND;
    if (where == NV_RS_GA10X_PRIV_MISC_1_OFF && dev->sticky_hide_msix)
        val |= NV_RS_GA10X_HIDE_MSIX_CAP_BIT;
    dev->cfg_dword[where / 4] = val;
    return PCIBIOS_SUCCESSFUL;
}

static inline u16 pci_find_next_ext_capability(struct pci_dev *dev, u16 start, int cap)
{
    (void)start;
    if (!dev)
        return 0;
    if (cap == PCI_EXT_CAP_ID_SRIOV)
        return dev->std_ext_cap_sriov;
    if (cap == PCI_EXT_CAP_ID_ARI)
        return dev->std_ext_cap_ari;
    return 0;
}

/* Stub target functions whose addresses are registered with ftrace. */
static inline int pci_read_config_word(const struct pci_dev *d, int w, u16 *v) { (void)d; (void)w; (void)v; return 0; }
static inline int pci_write_config_word(const struct pci_dev *d, int w, u16 v) { (void)d; (void)w; (void)v; return 0; }
static inline u16 pci_find_ext_capability(struct pci_dev *d, int c) { (void)d; (void)c; return 0; }

static struct pci_dev *enum_devs[4];
static int enum_dev_count = 0;

static inline struct pci_dev *pci_get_device(unsigned int vendor, unsigned int device, struct pci_dev *from)
{
    (void)device;
    int start = 0;
    if (from) {
        for (int i = 0; i < enum_dev_count; ++i) {
            if (enum_devs[i] == from) {
                start = i + 1;
                break;
            }
        }
    }
    for (int i = start; i < enum_dev_count; ++i) {
        if (enum_devs[i] && (vendor == PCI_ANY_ID || enum_devs[i]->vendor == vendor))
            return enum_devs[i];
    }
    return NULL;
}

static inline bool ftrace_regs_has_args(struct ftrace_regs *fregs) { return fregs && fregs->has_args; }
static inline void ftrace_regs_set_instruction_pointer(struct ftrace_regs *fregs, unsigned long ip)
{
    fregs->ip = ip;
}

static int ftrace_filter_count = 0;
static int ftrace_reg_count = 0;
static int ftrace_filter_calls = 0;
static int ftrace_reg_calls = 0;
static int fail_filter_on_call = 0;
static int fail_reg_on_call = 0;
static struct ftrace_ops *unreg_order[8];
static int unreg_order_count = 0;

static inline int ftrace_set_filter_ip(struct ftrace_ops *ops, unsigned long ip, int remove, int reset)
{
    (void)remove; (void)reset;
    ++ftrace_filter_calls;
    if (fail_filter_on_call > 0 && ftrace_filter_calls == fail_filter_on_call)
        return -EINVAL;
    assert(!ops->filter_active);
    ops->filter_ip = ip;
    ops->filter_active = true;
    ++ftrace_filter_count;
    return 0;
}

static inline void ftrace_free_filter(struct ftrace_ops *ops)
{
    assert(ops->filter_active);
    ops->filter_active = false;
    ops->filter_ip = 0;
    --ftrace_filter_count;
}

static inline int register_ftrace_function(struct ftrace_ops *ops)
{
    ++ftrace_reg_calls;
    if (fail_reg_on_call > 0 && ftrace_reg_calls == fail_reg_on_call)
        return -EBUSY;
    assert(ops->filter_active && !ops->reg_active);
    ops->reg_active = true;
    ++ftrace_reg_count;
    return 0;
}

static inline int unregister_ftrace_function(struct ftrace_ops *ops)
{
    assert(ops->reg_active);
    ops->reg_active = false;
    --ftrace_reg_count;
    if (unreg_order_count < 8)
        unreg_order[unreg_order_count++] = ops;
    return 0;
}

bool nv_rs_sriov_is_armed(void);
bool nv_rs_sriov_is_target_dev(const struct pci_dev *pdev);
int nv_rs_sriov_is_verified_reveal_target(const struct pci_dev *pdev);
int nv_rs_sriov_effective_limit(const struct pci_dev *pdev);
void nv_rs_sriov_maybe_unhide_msix(struct pci_dev *pdev);
int nv_rs_sriov_reveal_init(void);
void nv_rs_sriov_reveal_exit(void);
"""

MAIN = r"""
static void init_ga106_pf(struct pci_dev *dev, struct pci_bus *bus, const char *bdf)
{
    memset(dev, 0, sizeof(*dev));
    memset(bus, 0, sizeof(*bus));
    bus->owner = dev;
    dev->bus = bus;
    dev->vendor = PCI_VENDOR_ID_NVIDIA;
    dev->device = 0x2504U; /* GA106 RTX 3060 */
    dev->class = (PCI_BASE_CLASS_DISPLAY << 16);
    dev->bdf = bdf;
    dev->cfg_dword[NV_RS_GA10X_REBAR_CAP_OFF / 4] = PCI_EXT_CAP_ID_REBAR | (0xc1cU << 20);
    dev->cfg_dword[NV_RS_GA10X_SRIOV_CAP_OFF / 4] = PCI_EXT_CAP_ID_SRIOV;
    dev->cfg_dword[NV_RS_GA10X_ARI_CAP_OFF / 4] = PCI_EXT_CAP_ID_ARI;
    /* InitialVFs = 16, TotalVFs = 16 */
    dev->cfg_dword[(NV_RS_GA10X_SRIOV_CAP_OFF + PCI_SRIOV_INITIAL_VF) / 4] = 16U | (16U << 16);
}

static void test_device_id_and_bdf_matching(void)
{
    struct pci_dev dev;
    struct pci_bus bus;
    init_ga106_pf(&dev, &bus, "0000:01:00.0");

    /* Silence unused helper check */
    assert(_nv_rs_unused_sriov_reveal_armed("1", NULL) == -EPERM);
    (void)param_get_bool;

    /* Device ID gating: GA102/GA104/GA106/GA107 accepted; Volta/Turing/Hopper/Ada/Blackwell rejected. */
    assert(nv_rs_sriov_is_ga10x_device_id(0x2204U));
    assert(nv_rs_sriov_is_ga10x_device_id(0x2484U));
    assert(nv_rs_sriov_is_ga10x_device_id(0x2504U));
    assert(!nv_rs_sriov_is_ga10x_device_id(0x1d81U)); /* GV100 */
    assert(!nv_rs_sriov_is_ga10x_device_id(0x1e04U)); /* TU102 */
    assert(!nv_rs_sriov_is_ga10x_device_id(0x2330U)); /* GH100 Hopper */
    assert(!nv_rs_sriov_is_ga10x_device_id(0x2684U)); /* AD102 */
    assert(!nv_rs_sriov_is_ga10x_device_id(0x2b85U)); /* GB202 */

    /* Empty sriov_bdfs disables matching. */
    sriov_bdfs = "";
    assert(!nv_rs_sriov_is_target_dev(&dev));

    /* Exact comma-separated token matching, rejecting prefix/suffix near-matches. */
    sriov_bdfs = "0000:b3:00.0,0000:01:00.00";
    assert(!nv_rs_sriov_is_target_dev(&dev));
    sriov_bdfs = "0000:b3:00.0,0000:01:00.0,0000:02:00.0";
    assert(nv_rs_sriov_is_target_dev(&dev));

    /* Wildcard and embedded auto tokens. */
    sriov_bdfs = "auto";
    assert(nv_rs_sriov_is_target_dev(&dev));
    sriov_bdfs = "*";
    assert(nv_rs_sriov_is_target_dev(&dev));
    sriov_bdfs = "0000:ff:00.0,auto";
    assert(nv_rs_sriov_is_target_dev(&dev));

    /* Reject VFs, non-NVIDIA, non-display, and non-GA10x devices. */
    dev.is_virtfn = true;
    assert(!nv_rs_sriov_is_target_dev(&dev));
    dev.is_virtfn = false;

    dev.vendor = 0x8086U;
    assert(!nv_rs_sriov_is_target_dev(&dev));
    dev.vendor = PCI_VENDOR_ID_NVIDIA;

    dev.class = 0x040300U; /* audio function */
    assert(!nv_rs_sriov_is_target_dev(&dev));
    dev.class = (PCI_BASE_CLASS_DISPLAY << 16);

    dev.device = 0x2330U; /* Hopper */
    assert(!nv_rs_sriov_is_target_dev(&dev));
    dev.device = 0x2504U;
}

static void test_msix_unhide(void)
{
    struct pci_dev dev;
    struct pci_bus bus;
    init_ga106_pf(&dev, &bus, "0000:01:00.0");
    sriov_bdfs = "0000:01:00.0";

    /* Disabled parameter leaves register untouched. */
    sriov_unhide_msix = false;
    dev.cfg_dword[NV_RS_GA10X_PRIV_MISC_1_OFF / 4] = NV_RS_GA10X_HIDE_MSIX_CAP_BIT | 0x55U;
    nv_rs_sriov_maybe_unhide_msix(&dev);
    assert(dev.cfg_dword[NV_RS_GA10X_PRIV_MISC_1_OFF / 4] == (NV_RS_GA10X_HIDE_MSIX_CAP_BIT | 0x55U));

    /* Enabled parameter clears bit 29 on verified GA10x layout while preserving other bits. */
    sriov_unhide_msix = true;
    nv_rs_sriov_maybe_unhide_msix(&dev);
    assert(dev.cfg_dword[NV_RS_GA10X_PRIV_MISC_1_OFF / 4] == 0x55U);

    /* Unverified layout is refused without touching 0x41c. */
    dev.cfg_dword[NV_RS_GA10X_SRIOV_CAP_OFF / 4] = 0;
    dev.cfg_dword[NV_RS_GA10X_PRIV_MISC_1_OFF / 4] = NV_RS_GA10X_HIDE_MSIX_CAP_BIT | 0xaaU;
    nv_rs_sriov_maybe_unhide_msix(&dev);
    assert(dev.cfg_dword[NV_RS_GA10X_PRIV_MISC_1_OFF / 4] == (NV_RS_GA10X_HIDE_MSIX_CAP_BIT | 0xaaU));

    sriov_unhide_msix = false;
}

#if defined(CONFIG_PCI_IOV) && defined(CONFIG_DYNAMIC_FTRACE_WITH_REGS) && \
    defined(CONFIG_HAVE_DYNAMIC_FTRACE_WITH_ARGS) && defined(CONFIG_X86_64) && \
    defined(NV_RS_SRIOV_HAVE_FTRACE_SET_IP)

static void test_ftrace_hooks_and_clamping(void)
{
    struct pci_dev dev;
    struct pci_bus bus;
    init_ga106_pf(&dev, &bus, "0000:01:00.0");

    /* Empty sriov_bdfs: init succeeds without arming hooks. */
    sriov_bdfs = "";
    assert(nv_rs_sriov_reveal_init() == 0);
    assert(!nv_rs_sriov_is_armed() && ftrace_filter_count == 0 && ftrace_reg_count == 0);

    /* Rollback on partial failure (2nd register_ftrace_function fails): zero leaked filters/hooks. */
    sriov_bdfs = "0000:01:00.0";
    ftrace_filter_calls = ftrace_reg_calls = 0;
    fail_filter_on_call = 0;
    fail_reg_on_call = 2;
    assert(nv_rs_sriov_reveal_init() == -EBUSY);
    assert(!nv_rs_sriov_is_armed() && ftrace_filter_count == 0 && ftrace_reg_count == 0);
    fail_reg_on_call = 0;

    /* Rollback on filter failure (3rd ftrace_set_filter_ip fails). */
    ftrace_filter_calls = ftrace_reg_calls = 0;
    fail_filter_on_call = 3;
    assert(nv_rs_sriov_reveal_init() == -EINVAL);
    assert(!nv_rs_sriov_is_armed() && ftrace_filter_count == 0 && ftrace_reg_count == 0);
    fail_filter_on_call = 0;

    /* Full arming with sriov_unhide_msix=1 clears 0x41c bit 29 on enumerated matching PF. */
    dev.cfg_dword[NV_RS_GA10X_PRIV_MISC_1_OFF / 4] = NV_RS_GA10X_HIDE_MSIX_CAP_BIT;
    sriov_unhide_msix = true;
    enum_devs[0] = &dev;
    enum_dev_count = 1;
    assert(nv_rs_sriov_reveal_init() == 0);
    assert(nv_rs_sriov_is_armed() && ftrace_filter_count == 3 && ftrace_reg_count == 3);
    assert((dev.cfg_dword[NV_RS_GA10X_PRIV_MISC_1_OFF / 4] & NV_RS_GA10X_HIDE_MSIX_CAP_BIT) == 0);
    assert(nv_rs_sriov_hooks[0].ops.filter_ip == (unsigned long)pci_read_config_word + ENDBR_INSN_SIZE);
    assert(nv_rs_sriov_hooks[1].ops.filter_ip == (unsigned long)pci_write_config_word + ENDBR_INSN_SIZE);
    assert(nv_rs_sriov_hooks[2].ops.filter_ip == (unsigned long)pci_find_ext_capability + ENDBR_INSN_SIZE);
    sriov_unhide_msix = false;

    /* Ftrace callbacks redirect IP only when ftrace_regs_has_args() is true. */
    struct ftrace_regs fregs = { .has_args = false, .ip = 0x1111UL };
    nv_rs_ftrace_find_ext_cap_cb(0, 0, NULL, &fregs);
    assert(fregs.ip == 0x1111UL);
    fregs.has_args = true;
    nv_rs_ftrace_find_ext_cap_cb(0, 0, NULL, &fregs);
    assert(fregs.ip == (unsigned long)nv_rs_pci_find_ext_capability);
    nv_rs_ftrace_read_word_cb(0, 0, NULL, &fregs);
    assert(fregs.ip == (unsigned long)nv_rs_pci_read_config_word);
    nv_rs_ftrace_write_word_cb(0, 0, NULL, &fregs);
    assert(fregs.ip == (unsigned long)nv_rs_pci_write_config_word);

    /* Effective limit: non-ARI clamps to 4 even if sriov_vfs=16; ARI allows up to 16; 0 clamps to 1. */
    sriov_vfs = 16;
    bus.ari_enabled = false;
    assert(nv_rs_sriov_is_verified_reveal_target(&dev) == 1);
    assert(nv_rs_sriov_effective_limit(&dev) == 4);

    bus.ari_enabled = true;
    assert(nv_rs_sriov_effective_limit(&dev) == 16);
    sriov_vfs = 99;
    assert(nv_rs_sriov_effective_limit(&dev) == 16);
    sriov_vfs = 0;
    assert(nv_rs_sriov_effective_limit(&dev) == 1);
    sriov_vfs = 8;
    assert(nv_rs_sriov_effective_limit(&dev) == 8);

    /* Disconnected or failed InitialVFs read returns -EIO. */
    dev.disconnected = true;
    assert(nv_rs_sriov_is_verified_reveal_target(&dev) == -EIO);
    assert(nv_rs_sriov_effective_limit(&dev) == -EIO);
    dev.disconnected = false;
    dev.fail_read_at_initial_vf = true;
    assert(nv_rs_sriov_effective_limit(&dev) == -EIO);
    dev.fail_read_at_initial_vf = false;

    /* pci_find_ext_capability reveals hidden SR-IOV (0xbcc) and ARI (0xc14). */
    assert(nv_rs_pci_find_ext_capability(&dev, PCI_EXT_CAP_ID_SRIOV) == NV_RS_GA10X_SRIOV_CAP_OFF);
    assert(nv_rs_pci_find_ext_capability(&dev, PCI_EXT_CAP_ID_ARI) == NV_RS_GA10X_ARI_CAP_OFF);
    dev.cfg_dword[NV_RS_GA10X_ARI_CAP_OFF / 4] = 0xdeadbeefU;
    assert(nv_rs_pci_find_ext_capability(&dev, PCI_EXT_CAP_ID_ARI) == 0);
    dev.std_ext_cap_sriov = 0x200U;
    assert(nv_rs_pci_find_ext_capability(&dev, PCI_EXT_CAP_ID_SRIOV) == 0x200U);
    dev.std_ext_cap_sriov = 0;

    /* pci_read_config_word clamps InitialVFs & TotalVFs to effective_max_vfs (4 without ARI). */
    bus.ari_enabled = false;
    sriov_vfs = 16;
    u16 val = 0;
    assert(nv_rs_pci_read_config_word(&dev, NV_RS_GA10X_SRIOV_CAP_OFF + PCI_SRIOV_INITIAL_VF, &val) == PCIBIOS_SUCCESSFUL);
    assert(val == 4U);
    assert(nv_rs_pci_read_config_word(&dev, NV_RS_GA10X_SRIOV_CAP_OFF + PCI_SRIOV_TOTAL_VF, &val) == PCIBIOS_SUCCESSFUL);
    assert(val == 4U);

    /* pci_write_config_word clamps NumVFs to effective_max_vfs. */
    assert(nv_rs_pci_write_config_word(&dev, NV_RS_GA10X_SRIOV_CAP_OFF + PCI_SRIOV_NUM_VF, 12U) == PCIBIOS_SUCCESSFUL);
    assert(dev.last_written_word_val == 4U);

    /* With ARI enabled, reads and writes allow up to 8 when sriov_vfs=8. */
    bus.ari_enabled = true;
    sriov_vfs = 8;
    assert(nv_rs_pci_read_config_word(&dev, NV_RS_GA10X_SRIOV_CAP_OFF + PCI_SRIOV_INITIAL_VF, &val) == PCIBIOS_SUCCESSFUL);
    assert(val == 8U);
    assert(nv_rs_pci_write_config_word(&dev, NV_RS_GA10X_SRIOV_CAP_OFF + PCI_SRIOV_NUM_VF, 12U) == PCIBIOS_SUCCESSFUL);
    assert(dev.last_written_word_val == 8U);

    /* Disconnected reads return PCIBIOS_DEVICE_NOT_FOUND and 0xffff. */
    dev.disconnected = true;
    assert(nv_rs_pci_read_config_word(&dev, 0, &val) == PCIBIOS_DEVICE_NOT_FOUND && val == 0xffffU);
    assert(nv_rs_pci_write_config_word(&dev, 0, 1U) == PCIBIOS_DEVICE_NOT_FOUND);
    dev.disconnected = false;

    /* Exit disarms hooks in reverse registration order (pci_find_ext_capability first). */
    unreg_order_count = 0;
    nv_rs_sriov_reveal_exit();
    assert(!nv_rs_sriov_is_armed() && ftrace_filter_count == 0 && ftrace_reg_count == 0);
    assert(unreg_order_count == 3);
    assert(unreg_order[0] == &nv_rs_sriov_hooks[2].ops);
    assert(unreg_order[1] == &nv_rs_sriov_hooks[1].ops);
    assert(unreg_order[2] == &nv_rs_sriov_hooks[0].ops);
}

#else

static void test_fallback_without_ftrace_helpers(void)
{
    sriov_bdfs = "";
    assert(nv_rs_sriov_reveal_init() == 0 && !nv_rs_sriov_is_armed());
    sriov_bdfs = "0000:01:00.0";
    assert(nv_rs_sriov_reveal_init() == -EOPNOTSUPP && !nv_rs_sriov_is_armed());
    nv_rs_sriov_reveal_exit();
    assert(!nv_rs_sriov_is_armed());
}

#endif

int main(void)
{
    test_device_id_and_bdf_matching();
    test_msix_unhide();
#if defined(CONFIG_PCI_IOV) && defined(CONFIG_DYNAMIC_FTRACE_WITH_REGS) && \
    defined(CONFIG_HAVE_DYNAMIC_FTRACE_WITH_ARGS) && defined(CONFIG_X86_64) && \
    defined(NV_RS_SRIOV_HAVE_FTRACE_SET_IP)
    test_ftrace_hooks_and_clamping();
#else
    test_fallback_without_ftrace_helpers();
#endif
    return 0;
}
"""


class SriovRevealAdapterTests(unittest.TestCase):
    def test_sriov_reveal_ftrace_and_fallback_paths(self) -> None:
        source_path = ROOT / "kernel-open/nvidia/sriov_reveal.c"
        source = source_path.read_text(encoding="utf-8")
        source = source[source.index("#if defined(NV_RS_KBUILD_PROBED)"):]
        cc = cc_cmd()
        configs = (
            (
                "ftrace_x86_64_ibt",
                [
                    "-DCONFIG_PCI_IOV=1",
                    "-DCONFIG_DYNAMIC_FTRACE_WITH_REGS=1",
                    "-DCONFIG_HAVE_DYNAMIC_FTRACE_WITH_ARGS=1",
                    "-DCONFIG_X86_64=1",
                    "-DCONFIG_X86_KERNEL_IBT=1",
                    f"-DLINUX_VERSION_CODE={(6 << 16) + (8 << 8)}",
                ],
            ),
            (
                "fallback_no_ftrace",
                [
                    f"-DLINUX_VERSION_CODE={(6 << 16) + (8 << 8)}",
                ],
            ),
        )
        with tempfile.TemporaryDirectory() as d:
            p = Path(d)
            (p / "fixture.c").write_text(PRELUDE + source + MAIN, encoding="utf-8")
            for label, defines in configs:
                with self.subTest(config=label):
                    exe = p / f"fixture_{label}"
                    subprocess.run(
                        [
                            *cc,
"-UNDEBUG",
                            "-std=c11",
                            "-O2",
                            "-UNDEBUG",
                            "-Wall",
                            "-Wextra",
                            "-Werror",
                            *defines,
                            str(p / "fixture.c"),
                            "-o",
                            str(exe),
                        ],
                        check=True,
                        timeout=60,
                    )
                    subprocess.run([str(exe)], check=True, timeout=60)


if __name__ == "__main__":
    unittest.main()
