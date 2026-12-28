#!/usr/bin/env python3
"""Host C unit tests for unmodified kernel-open/nvidia/ga10x_adapter.c.

Compiles unmodified kernel-open/nvidia/ga10x_adapter.c against real pci_adapter.h and
rmapi_node.h with mock Linux kernel headers in two build modes:
  1. Pre-7.3 / VGA-arbiter mode (file_open_root + vga_default_device + CONFIG_X86_64 + CONFIG_ACPI).
  2. Linux 7.3+ / video_is_primary_device mode (scoped_with_init_fs + video_is_primary_device
     + CONFIG_FW_LOADER_COMPRESS_ZSTD + CONFIG_FW_LOADER_COMPRESS_XZ).

Verifies:
  - nv_rs_firmware_installed(): custom firmware_class.path SYSFS_MAGIC enforcement,
    trailing newline/slash stripping, search order, .zst/.xz suffixes, S_ISREG check,
    O_NONBLOCK flag, and zero allocation/fd leaks.
  - nv_rs_ga10x_pci_info(): 200-byte layout, 64-bit BAR1/BAR3 remap, IO BAR gating,
    FLR/FHB lookup, completer/requester PCIe atomics + bridge routing/egress block,
    upstream ASPM/LTR multi-hop walk, L1SS ext capability, and x86 CPUID hypervisor
    detection (Bare Metal / Xen / VMware / Hyper-V / KVM).
  - nv_rs_ga10x_bridge_subsystem(): lowest-BDF bridge selection within domain.
  - nv_rs_ga10x_bar_resources(): parent resource validation and BAR0 mismatch checks.
  - nv_rs_ga10x_fill_acpi_sysinfo(): bIsPrimary, _DOD valid + non-integer rollback
    clearing partial IDs, JT _DSM rev/bSBIOSCaps gating, and Optimus _DSM check.
  - nv_rs_ga10x_link_caps(): root-port walk skipping non-PCIe bridges and LNKCTL/LNKSTA.
  - nv_rs_uvm_kchan_lock/unlock bounds, nv_rs_os_sleep_us thresholds,
    nv_rs_os_cpu_clock selectors, nv_rs_ga10x_cfg_{read,write}32, and
    nv_rs_ga10x_bug_check truncation.
"""
from __future__ import annotations

from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402

NVIDIA_DIR = ROOT / "kernel-open/nvidia"
GA10X_ADAPTER_C = NVIDIA_DIR / "ga10x_adapter.c"
SUBPROCESS_TIMEOUT = 60

MOCK_TYPES_H = r"""
#ifndef _MOCK_LINUX_TYPES_H
#define _MOCK_LINUX_TYPES_H
#include <assert.h>
#include <errno.h>
#include <limits.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/types.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;
typedef int64_t s64;
typedef unsigned int uint;
typedef unsigned int gfp_t;
typedef uint64_t resource_size_t;
typedef uint64_t dma_addr_t;

#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define BIT_ULL(nr) (1ULL << (nr))
#define DIV_ROUND_UP(n, d) (((n) + (d) - 1) / (d))
#define min_t(type, x, y) ({ type __a = (x); type __b = (y); __a < __b ? __a : __b; })
#define READ_ONCE(x) (x)
#define GFP_KERNEL 0u
#ifndef PATH_MAX
#define PATH_MAX 4096
#endif
#define PAGE_SIZE 4096UL
#define TASK_SIZE 0x00007ffffffff000ULL

static inline bool IS_ERR(const void *ptr) { return (uintptr_t)ptr >= (uintptr_t)-4095L; }
static inline void *ERR_PTR(long err) { return (void *)(intptr_t)err; }

void pr_info(const char *fmt, ...);
void pr_warn(const char *fmt, ...);
void pr_err(const char *fmt, ...);
void panic(const char *fmt, ...);
#endif
"""

MOCK_LIST_H = r"""
#ifndef _MOCK_LINUX_LIST_H
#define _MOCK_LINUX_LIST_H
struct list_head { struct list_head *next, *prev; };
#endif
"""

MOCK_MUTEX_H = r"""
#ifndef _MOCK_LINUX_MUTEX_H
#define _MOCK_LINUX_MUTEX_H
struct mutex { int locked; };
#define DEFINE_MUTEX(name) struct mutex name = { .locked = 0 }
void mutex_lock(struct mutex *m);
void mutex_unlock(struct mutex *m);
#endif
"""

MOCK_SLAB_H = r"""
#ifndef _MOCK_LINUX_SLAB_H
#define _MOCK_LINUX_SLAB_H
#include <linux/types.h>
void *kmalloc(size_t size, gfp_t flags);
void kfree(const void *ptr);
#endif
"""

MOCK_MODULE_H = r"""
#ifndef _MOCK_LINUX_MODULE_H
#define _MOCK_LINUX_MODULE_H
#include <linux/types.h>
#define module_param(name, type, perm)
#define MODULE_PARM_DESC(name, desc)
#endif
"""

MOCK_VERSION_H = r"""
#ifndef _MOCK_LINUX_VERSION_H
#define _MOCK_LINUX_VERSION_H
#define KERNEL_VERSION(a, b, c) (((a) << 16) + ((b) << 8) + (c))
#define LINUX_VERSION_CODE KERNEL_VERSION(6, 12, 0)
#endif
"""

MOCK_MAGIC_H = r"""
#ifndef _MOCK_LINUX_MAGIC_H
#define _MOCK_LINUX_MAGIC_H
#define SYSFS_MAGIC 0x62656572UL
#endif
"""

MOCK_FS_H = r"""
#ifndef _MOCK_LINUX_FS_H
#define _MOCK_LINUX_FS_H
#include <linux/types.h>

#define O_RDONLY   0x0
#define O_NONBLOCK 0x800
#define S_IFMT     0170000
#define S_IFREG    0100000
#define S_IFIFO    0010000
#define S_ISREG(m) (((m) & S_IFMT) == S_IFREG)

struct super_block {
    unsigned long s_magic;
};

struct inode {
    unsigned int i_mode;
    struct super_block *i_sb;
};

struct file {
    struct inode *f_inode;
    const char *mock_data;
    size_t mock_len;
};

struct path {
    int ref_held;
};

struct fs_struct {
    int id;
};

static inline struct inode *file_inode(const struct file *f) { return f->f_inode; }

struct file *file_open_root(const struct path *root, const char *filename, int flags, unsigned short mode);
struct file *filp_open(const char *filename, int flags, unsigned short mode);
int filp_close(struct file *filp, void *id);
ssize_t kernel_read(struct file *file, void *buf, size_t count, loff_t *pos);
void path_put(const struct path *path);
void get_fs_root(struct fs_struct *fs, struct path *root);

#ifdef NV_RS_TEST_SCOPED_INIT_FS
extern int mock_scoped_init_fs_depth;
extern int mock_scoped_init_fs_entries;
#define scoped_with_init_fs() \
    for (int __scoped_once = (mock_scoped_init_fs_depth++, mock_scoped_init_fs_entries++, 1); \
         __scoped_once; __scoped_once = 0, mock_scoped_init_fs_depth--)
#endif
#endif
"""

MOCK_SCHED_H = r"""
#ifndef _MOCK_LINUX_SCHED_H
#define _MOCK_LINUX_SCHED_H
#include <linux/fs.h>
struct task_struct {
    struct fs_struct *fs;
    u32 tgid;
};
extern struct task_struct init_task;
extern struct task_struct mock_current_task;
#define current (&mock_current_task)
void task_lock(struct task_struct *p);
void task_unlock(struct task_struct *p);
u32 task_tgid_nr(struct task_struct *p);
#endif
"""

MOCK_UTSNAME_H = r"""
#ifndef _MOCK_LINUX_UTSNAME_H
#define _MOCK_LINUX_UTSNAME_H
struct new_utsname {
    char release[65];
};
struct new_utsname *init_utsname(void);
#endif
"""

MOCK_DELAY_H = r"""
#ifndef _MOCK_LINUX_DELAY_H
#define _MOCK_LINUX_DELAY_H
#include <linux/types.h>
void udelay(unsigned long us);
void usleep_range(unsigned long min, unsigned long max);
void msleep(unsigned int msecs);
#endif
"""

MOCK_CAPABILITY_H = r"""
#ifndef _MOCK_LINUX_CAPABILITY_H
#define _MOCK_LINUX_CAPABILITY_H
#include <linux/types.h>
#define CAP_SYS_ADMIN 21
bool capable(int cap);
#endif
"""

MOCK_TIMEKEEPING_H = r"""
#ifndef _MOCK_LINUX_TIMEKEEPING_H
#define _MOCK_LINUX_TIMEKEEPING_H
#include <linux/types.h>
u64 ktime_get_real_ns(void);
u64 ktime_get_raw_ns(void);
#endif
"""

MOCK_PCI_H = r"""
#ifndef _MOCK_LINUX_PCI_H
#define _MOCK_LINUX_PCI_H
#include <linux/types.h>

struct device {
    const char *name;
    void *acpi_handle;
};

struct resource {
    resource_size_t start;
    resource_size_t end;
    unsigned long flags;
    struct resource *parent;
};

struct pci_bus {
    int domain_nr;
    unsigned char number;
};

struct pci_dev {
    struct device dev;
    struct pci_bus *bus;
    unsigned int devfn;
    u16 vendor, device, subsystem_vendor, subsystem_device;
    u8 revision;
    u32 class;
    unsigned int irq;
    struct resource resource[6];
    u64 bus_addr[6];
    bool is_pcie;
    int pcie_cap;
    int pcie_type;
    struct pci_dev *upstream;
    struct pci_dev *root_port;
    int l1ss_cap;
    u32 cfg_devctl2;
    u32 cfg_l1ss_ctl1;
    u32 pcie_devcap;
    u32 pcie_devcap2;
    u16 pcie_devctl2;
    u32 pcie_lnkcap;
    u16 pcie_lnkctl;
    u16 pcie_lnksta;
    u16 pci_command;
    int refcount;
};

#define PCI_COMMAND         0x04
#define PCI_COMMAND_IO      0x01
#define IORESOURCE_IO       0x00000100UL
#define IORESOURCE_MEM      0x00000200UL
#define IORESOURCE_MEM_64   0x00100000UL
#define PCI_BASE_CLASS_BRIDGE 0x06
#define PCI_DEVFN(slot, func) ((((slot) & 0x1f) << 3) | ((func) & 0x07))

#define PCI_EXP_DEVCAP      0x04
#define PCI_EXP_DEVCAP_FLR  0x10000000U
#define PCI_EXP_LNKCAP      0x0c
#define PCI_EXP_LNKCAP_ASPM_L0S 0x00000400U
#define PCI_EXP_LNKCAP_ASPM_L1  0x00000800U
#define PCI_EXP_LNKCTL      0x10
#define PCI_EXP_LNKSTA      0x12
#define PCI_EXP_DEVCAP2     0x24
#define PCI_EXP_DEVCAP2_ATOMIC_ROUTE  0x00000040U
#define PCI_EXP_DEVCAP2_ATOMIC_COMP32 0x00000080U
#define PCI_EXP_DEVCAP2_ATOMIC_COMP64 0x00000100U
#define PCI_EXP_DEVCAP2_ATOMIC_COMP128 0x00000200U
#define PCI_EXP_DEVCAP2_LTR 0x00000800U
#define PCI_EXP_DEVCTL2     0x28
#define PCI_EXP_DEVCTL2_ATOMIC_REQ 0x0040U
#define PCI_EXP_DEVCTL2_LTR_EN     0x0400U
#define PCI_EXP_TYPE_ROOT_PORT 0x4
#define PCI_EXT_CAP_ID_L1SS 0x1e
#define PCI_L1SS_CTL1       0x08

static inline int pci_domain_nr(const struct pci_bus *bus) { return bus ? bus->domain_nr : 0; }
static inline u16 pci_dev_id(const struct pci_dev *dev)
{
    return (u16)(((u16)dev->bus->number << 8) | (dev->devfn & 0xff));
}
static inline resource_size_t resource_size(const struct resource *res)
{
    return (res->end < res->start) ? 0 : (res->end - res->start + 1);
}
static inline resource_size_t pci_resource_start(const struct pci_dev *dev, int bar) { return dev->resource[bar].start; }
static inline resource_size_t pci_resource_len(const struct pci_dev *dev, int bar)
{
    if (!dev->resource[bar].start && !dev->resource[bar].end)
        return 0;
    return resource_size(&dev->resource[bar]);
}
static inline unsigned long pci_resource_flags(const struct pci_dev *dev, int bar) { return dev->resource[bar].flags; }
static inline dma_addr_t pci_bus_address(struct pci_dev *dev, int bar) { return dev->bus_addr[bar]; }
static inline bool pci_is_pcie(const struct pci_dev *dev) { return dev->is_pcie; }
static inline int pci_pcie_cap(const struct pci_dev *dev) { return dev->pcie_cap; }
static inline int pci_pcie_type(const struct pci_dev *dev) { return dev->pcie_type; }
static inline struct pci_dev *pci_upstream_bridge(struct pci_dev *dev) { return dev ? dev->upstream : NULL; }
static inline struct pci_dev *pcie_find_root_port(struct pci_dev *dev) { return dev ? dev->root_port : NULL; }

struct resource *pci_find_parent_resource(const struct pci_dev *dev, struct resource *res);
struct pci_dev *pci_get_device(unsigned int vendor, unsigned int device, struct pci_dev *from);
struct pci_dev *pci_get_domain_bus_and_slot(int domain, unsigned int bus, unsigned int devfn);
void pci_dev_put(struct pci_dev *dev);
int pci_read_config_word(const struct pci_dev *dev, int where, u16 *val);
int pci_read_config_dword(const struct pci_dev *dev, int where, u32 *val);
int pci_write_config_dword(const struct pci_dev *dev, int where, u32 val);
int pcibios_err_to_errno(int err);
int pcie_capability_read_dword(struct pci_dev *dev, int pos, u32 *val);
int pcie_capability_read_word(struct pci_dev *dev, int pos, u16 *val);
int pci_find_ext_capability(struct pci_dev *dev, int cap);
void dev_info(const struct device *dev, const char *fmt, ...);
void dev_err(const struct device *dev, const char *fmt, ...);
#endif
"""

MOCK_VGAARB_H = r"""
#ifndef _MOCK_LINUX_VGAARB_H
#define _MOCK_LINUX_VGAARB_H
struct pci_dev;
struct pci_dev *vga_default_device(void);
#endif
"""

MOCK_ASM_VIDEO_H = r"""
#ifndef _MOCK_ASM_VIDEO_H
#define _MOCK_ASM_VIDEO_H
#include <linux/types.h>
struct device;
bool video_is_primary_device(struct device *dev);
#endif
"""

MOCK_ASM_PROCESSOR_H = r"""
#ifndef _MOCK_ASM_PROCESSOR_H
#define _MOCK_ASM_PROCESSOR_H
#include <linux/types.h>
#define X86_FEATURE_HYPERVISOR 1
bool boot_cpu_has(int bit);
void cpuid(unsigned int op, unsigned int *eax, unsigned int *ebx, unsigned int *ecx, unsigned int *edx);
#endif
"""

MOCK_ASM_TSC_H = r"""
#ifndef _MOCK_ASM_TSC_H
#define _MOCK_ASM_TSC_H
#include <linux/types.h>
u64 rdtsc_ordered(void);
#endif
"""

MOCK_ACPI_H = r"""
#ifndef _MOCK_LINUX_ACPI_H
#define _MOCK_LINUX_ACPI_H
#include <linux/types.h>

typedef void *acpi_handle;
typedef u32 acpi_status;
#define AE_OK 0u
#define AE_ERROR 1u
#define ACPI_SUCCESS(a) ((a) == AE_OK)
#define ACPI_ALLOCATE_BUFFER ((size_t)-1)
#define ACPI_HANDLE(dev) ((dev)->acpi_handle)

#define ACPI_TYPE_INTEGER 1u
#define ACPI_TYPE_BUFFER  3u
#define ACPI_TYPE_PACKAGE 4u

typedef struct { u8 b[16]; } guid_t;
#define GUID_INIT(a, b, c, d0, d1, d2, d3, d4, d5, d6, d7) \
    {{ (u8)(a), (u8)((a) >> 8), (u8)((a) >> 16), (u8)((a) >> 24), \
       (u8)(b), (u8)((b) >> 8), (u8)(c), (u8)((c) >> 8), \
       (d0), (d1), (d2), (d3), (d4), (d5), (d6), (d7) }}

struct acpi_buffer {
    size_t length;
    void *pointer;
};

union acpi_object {
    u32 type;
    struct { u32 type; u64 value; } integer;
    struct { u32 type; u32 length; u8 *pointer; } buffer;
    struct { u32 type; u32 count; union acpi_object *elements; } package;
};

acpi_status acpi_evaluate_object(acpi_handle handle, const char *pathname, void *external_params,
                                 struct acpi_buffer *return_buffer);
bool acpi_check_dsm(acpi_handle handle, const guid_t *guid, u64 rev, u64 funcs);
union acpi_object *acpi_evaluate_dsm(acpi_handle handle, const guid_t *guid, u64 rev, u64 func,
                                     union acpi_object *argv4);
void ACPI_FREE(void *ptr);
#endif
"""

MOCK_EMPTY_H = "/* mock header */\n"

HARNESS_C = r"""
#include <assert.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <linux/acpi.h>
#include <linux/capability.h>
#include <linux/delay.h>
#include <linux/fs.h>
#include <linux/magic.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/sched.h>
#include <linux/slab.h>
#include <linux/timekeeping.h>
#include <linux/utsname.h>
#include <linux/vgaarb.h>
#ifdef NV_RS_HAVE_VIDEO_IS_PRIMARY_DEVICE
#include <asm/video.h>
#endif
#ifdef CONFIG_X86
#include <asm/processor.h>
#include <asm/tsc.h>
#endif
#include "pci_adapter.h"
#include "rmapi_node.h"

/* Structs matching ga10x_adapter.c */
struct nv_rs_bar_range { u64 start, bus, bytes, flags; };
struct nv_rs_bar_resources {
    struct nv_rs_bar_range bars[3], parents[2];
    u32 domain, bdf, identity, subsystem;
    u64 mapped_bar0[2];
};

struct nv_rs_ga10x_pci_info {
    u64 bar[6];
    u64 bar_len[6];
    u32 io_bars;
    u16 vendor, device, subsystem_vendor, subsystem_device;
    u8 revision, flr_supported, bar0_64b, behind_bridge;
    u32 dev_id;
    u64 max_user_va;
    u64 page_size;
    u32 domain;
    u32 link_cap;
    u32 hypervisor_type;
    u8 is_passthru;
    u8 oor_arch;
    u8 upstream_l0s_unsupported;
    u8 upstream_l1_unsupported;
    u8 upstream_address_valid;
    u8 fhb_revision_id;
    u16 fhb_device_id;
    u16 fhb_vendor_id;
    u16 fhb_subdevice_id;
    u16 fhb_subvendor_id;
    u8 primary_vga;
    u8 upstream_l1_supported;
    u8 upstream_ltr_supported;
    u8 pad2[3];
    u64 console_fb_size;
    u32 pf0_device_control2;
    u32 chipset_l1ss_enable;
    u32 pcie_atomics_cpl_dev_cap_mask;
    u32 pad3;
    u64 pcie_atomics_op_mask;
};

/* Prototypes for ga10x_adapter.c functions under test */
extern bool nv_rs_gsp_strict_enabled(void);
extern u32 nv_rs_uvm_r620_faults_param(void);
extern bool nv_rs_uvm_kchan_enabled(void);
extern bool nv_rs_uvm_kchan_lock(u32 port);
extern void nv_rs_uvm_kchan_unlock(u32 port);
extern bool nv_rs_ga10x_gsp_enabled(void);
extern const char *nv_rs_ga10x_gsp_rm(void);
extern bool nv_rs_firmware_installed(const u8 *name);
extern bool nv_rs_ga10x_events_enabled(void);
extern bool nv_rs_ga10x_route_trace(void);
extern void nv_rs_ga10x_note(struct nv_rs_pci *pci, const char *what, u64 a, u64 b, u64 c, u64 d);
extern void nv_rs_ga10x_error(struct nv_rs_pci *pci, const char *what, u64 a, u64 b, u64 c, u64 d);
extern void nv_rs_ga10x_text(struct nv_rs_pci *pci, const char *what, u32 a, u32 b, u32 c, const u8 *text, u32 len);
extern void nv_rs_ga10x_xid(const u8 *line, u32 len);
extern void nv_rs_ga10x_bug_check(struct nv_rs_pci *pci, u32 code, const u8 *text, u32 len);
extern void nv_rs_os_sleep_us(u32 us);
extern int nv_rs_ga10x_pci_identity(struct nv_rs_pci *pci, u32 *identity);
extern int nv_rs_ga10x_bar_resources(struct nv_rs_pci *pci, struct nv_rs_bar_resources *out);
extern bool nv_rs_ga10x_bridge_subsystem(u32 domain, u16 vendor, u16 device, u16 *subvendor, u16 *subdevice);
extern int nv_rs_ga10x_pci_info(struct nv_rs_pci *pci, struct nv_rs_ga10x_pci_info *out);
extern void nv_rs_ga10x_fill_acpi_sysinfo(struct nv_rs_pci *pci, u8 *sysinfo, u32 len);
extern int nv_rs_ga10x_cfg_read32(struct nv_rs_pci *pci, u32 offset, u32 *value);
extern int nv_rs_ga10x_cfg_write32(struct nv_rs_pci *pci, u32 offset, u32 value);
extern void nv_rs_ga10x_link_caps(struct nv_rs_pci *pci, u32 *gpu, u32 *root,
                                  u32 *gpu_ctrl_status, u32 *root_ctrl_status, u32 *irq);
extern bool nv_rs_os_capable_admin(void);
extern u32 nv_rs_os_tgid(void);
extern u64 nv_rs_os_cpu_clock(u32 which);

struct nv_rs_pci {
    struct pci_dev *pdev;
    bool removed;
    u64 bar0_mapped;
    u64 bar0_phys;
    u64 bar0_bytes;
    int bar0_rc;
};

/* ---------------- Mock kernel runtime ---------------- */

static int mock_live_allocs = 0;
static int mock_kmalloc_fail_at = -1;
static int mock_kmalloc_seq = 0;

void *kmalloc(size_t size, gfp_t flags)
{
    (void)flags;
    mock_kmalloc_seq++;
    if (mock_kmalloc_fail_at > 0 && mock_kmalloc_seq == mock_kmalloc_fail_at)
        return NULL;
    void *p = malloc(size);
    if (p)
        mock_live_allocs++;
    return p;
}

void kfree(const void *ptr)
{
    if (!ptr)
        return;
    assert(mock_live_allocs > 0);
    mock_live_allocs--;
    free((void *)ptr);
}

static int mock_mutex_depth = 0;
void mutex_lock(struct mutex *m) { assert(!m->locked); m->locked = 1; mock_mutex_depth++; }
void mutex_unlock(struct mutex *m) { assert(m->locked); m->locked = 0; mock_mutex_depth--; }

static struct fs_struct mock_init_fs = { .id = 1 };
struct task_struct init_task = { .fs = &mock_init_fs, .tgid = 1 };
struct task_struct mock_current_task = { .fs = &mock_init_fs, .tgid = 4242 };
static int mock_task_lock_depth = 0;
void task_lock(struct task_struct *p) { assert(p == &init_task); mock_task_lock_depth++; }
void task_unlock(struct task_struct *p) { assert(p == &init_task && mock_task_lock_depth > 0); mock_task_lock_depth--; }
u32 task_tgid_nr(struct task_struct *p) { return p->tgid; }

static int mock_path_refs = 0;
void get_fs_root(struct fs_struct *fs, struct path *root)
{
    assert(fs == &mock_init_fs);
    root->ref_held = 1;
    mock_path_refs++;
}
void path_put(const struct path *path)
{
    assert(path && path->ref_held == 1 && mock_path_refs > 0);
    mock_path_refs--;
}

#ifdef NV_RS_TEST_SCOPED_INIT_FS
int mock_scoped_init_fs_depth = 0;
int mock_scoped_init_fs_entries = 0;
#endif

static struct new_utsname mock_uts = { .release = "6.8.0-test" };
struct new_utsname *init_utsname(void) { return &mock_uts; }

/* Mock VFS for firmware lookup */
struct mock_vfs_entry {
    const char *path;
    unsigned int mode;
    unsigned long sb_magic;
    const char *data;
    bool root_only;
};

static struct mock_vfs_entry mock_vfs[8];
static int mock_vfs_count = 0;
static int mock_open_files = 0;
static char mock_last_checked_paths[16][256];
static int mock_checked_path_count = 0;

static struct file *open_mock_path(const char *filename, int flags, bool via_root)
{
    assert((flags & (O_RDONLY | O_NONBLOCK)) == (O_RDONLY | O_NONBLOCK));
    if (mock_checked_path_count < 16)
        snprintf(mock_last_checked_paths[mock_checked_path_count++], 256, "%s", filename);
    for (int i = 0; i < mock_vfs_count; i++) {
        if (strcmp(mock_vfs[i].path, filename) == 0) {
            if (mock_vfs[i].root_only && !via_root)
                continue;
            struct super_block *sb = malloc(sizeof(*sb));
            struct inode *ino = malloc(sizeof(*ino));
            struct file *f = malloc(sizeof(*f));
            assert(sb && ino && f);
            sb->s_magic = mock_vfs[i].sb_magic;
            ino->i_mode = mock_vfs[i].mode;
            ino->i_sb = sb;
            f->f_inode = ino;
            f->mock_data = mock_vfs[i].data;
            f->mock_len = mock_vfs[i].data ? strlen(mock_vfs[i].data) : 0;
            mock_open_files++;
            return f;
        }
    }
    return ERR_PTR(-ENOENT);
}

struct file *file_open_root(const struct path *root, const char *filename, int flags, unsigned short mode)
{
    (void)mode;
    assert(root && root->ref_held == 1);
    return open_mock_path(filename, flags, true);
}

struct file *filp_open(const char *filename, int flags, unsigned short mode)
{
    (void)mode;
#ifdef NV_RS_TEST_SCOPED_INIT_FS
    bool via_root = mock_scoped_init_fs_depth > 0;
#else
    bool via_root = false;
#endif
    return open_mock_path(filename, flags, via_root);
}

int filp_close(struct file *filp, void *id)
{
    (void)id;
    assert(filp && mock_open_files > 0);
    mock_open_files--;
    free(filp->f_inode->i_sb);
    free(filp->f_inode);
    free(filp);
    return 0;
}

ssize_t kernel_read(struct file *file, void *buf, size_t count, loff_t *pos)
{
    assert(file && pos);
    if ((size_t)*pos >= file->mock_len)
        return 0;
    size_t rem = file->mock_len - (size_t)*pos;
    size_t n = rem < count ? rem : count;
    memcpy(buf, file->mock_data + *pos, n);
    *pos += (loff_t)n;
    return (ssize_t)n;
}

/* Logging + panic mock */
static int mock_panic_calls = 0;
static char mock_last_panic[128];
static int mock_pr_err_calls = 0;
static int mock_dev_err_calls = 0;

void pr_info(const char *fmt, ...) { (void)fmt; }
void pr_warn(const char *fmt, ...) { (void)fmt; }
void pr_err(const char *fmt, ...) { (void)fmt; mock_pr_err_calls++; }
void dev_info(const struct device *dev, const char *fmt, ...) { assert(dev); (void)fmt; }
void dev_err(const struct device *dev, const char *fmt, ...) { assert(dev); (void)fmt; mock_dev_err_calls++; }
void panic(const char *fmt, ...)
{
    mock_panic_calls++;
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(mock_last_panic, sizeof(mock_last_panic), fmt, ap);
    va_end(ap);
}

/* Sleep / capability / clock mocks */
static unsigned long mock_udelay_last = 0, mock_usleep_min = 0, mock_usleep_max = 0;
static unsigned int mock_msleep_last = 0;
void udelay(unsigned long us) { mock_udelay_last = us; }
void usleep_range(unsigned long min, unsigned long max) { mock_usleep_min = min; mock_usleep_max = max; }
void msleep(unsigned int msecs) { mock_msleep_last = msecs; }

static bool mock_cap_admin = true;
bool capable(int cap) { assert(cap == CAP_SYS_ADMIN); return mock_cap_admin; }
u64 ktime_get_real_ns(void) { return 1700000000123456ULL; }
u64 ktime_get_raw_ns(void) { return 9876543210ULL; }
#ifdef CONFIG_X86
u64 rdtsc_ordered(void) { return 0x123456789abcULL; }
#endif

/* PCI adapter & RMAPI helpers */
void *nv_rs_pci_pdev(struct nv_rs_pci *pci) { return pci ? pci->pdev : NULL; }
bool nv_rs_pci_is_removed(struct nv_rs_pci *pci) { return !pci || pci->removed; }
struct device *nv_rs_pci_device(struct nv_rs_pci *pci) { return (pci && pci->pdev) ? &pci->pdev->dev : NULL; }
int nv_rs_pci_bar0_info(struct nv_rs_pci *pci, u64 *mapped, u64 *physical, u64 *bytes)
{
    if (pci->bar0_rc != 0)
        return pci->bar0_rc;
    *mapped = pci->bar0_mapped;
    *physical = pci->bar0_phys;
    *bytes = pci->bar0_bytes;
    return 0;
}
int nv_rs_pci_bar_index(struct pci_dev *pdev, unsigned int bar)
{
    if (bar == 0) return 0;
    bool bar0_64 = (pdev->resource[0].flags & IORESOURCE_MEM_64) != 0;
    if (bar == 1) return bar0_64 ? 2 : 1;
    return bar0_64 ? 4 : 3;
}
int nv_rs_pci_bar0_fill32(struct nv_rs_pci *pci, u64 offset, u32 value, u32 count)
{ (void)pci; (void)offset; (void)value; (void)count; return 0; }
int nv_rs_pci_bar0_write_vram_ptes(struct nv_rs_pci *pci, u64 offset, u64 phys_start,
                                   u64 step_bytes, u64 flags, u32 count)
{ (void)pci; (void)offset; (void)phys_start; (void)step_bytes; (void)flags; (void)count; return 0; }
int nv_rs_pci_bar0_write_sysmem_ptes(struct nv_rs_pci *pci, u64 offset, const u64 *dmas,
                                     u64 flags, u32 count)
{ (void)pci; (void)offset; (void)dmas; (void)flags; (void)count; return 0; }

static bool mock_rmapi_primary_vga = true;
static u64 mock_rmapi_console_size = 0x800000ULL;
bool nv_rs_rmapi_primary_vga(struct pci_dev *pdev) { (void)pdev; return mock_rmapi_primary_vga; }
u64 nv_rs_rmapi_console_size(struct pci_dev *pdev) { (void)pdev; return mock_rmapi_console_size; }

/* PCI subsystem mocks */
static struct pci_dev *mock_pci_list[8];
static int mock_pci_list_len = 0;
static struct pci_dev *mock_fhb_dev = NULL;
static int mock_cfg_write_calls = 0;
static u32 mock_cfg_last_write_off = 0, mock_cfg_last_write_val = 0;
static int mock_cfg_err = 0;

struct resource *pci_find_parent_resource(const struct pci_dev *dev, struct resource *res)
{
    (void)dev;
    return res->parent;
}

struct pci_dev *pci_get_device(unsigned int vendor, unsigned int device, struct pci_dev *from)
{
    int start = 0;
    if (from) {
        assert(from->refcount > 0);
        from->refcount--;
        for (int i = 0; i < mock_pci_list_len; i++) {
            if (mock_pci_list[i] == from) {
                start = i + 1;
                break;
            }
        }
    }
    for (int i = start; i < mock_pci_list_len; i++) {
        if (mock_pci_list[i]->vendor == vendor && mock_pci_list[i]->device == device) {
            mock_pci_list[i]->refcount++;
            return mock_pci_list[i];
        }
    }
    return NULL;
}

struct pci_dev *pci_get_domain_bus_and_slot(int domain, unsigned int bus, unsigned int devfn)
{
    if (mock_fhb_dev && mock_fhb_dev->bus && mock_fhb_dev->bus->domain_nr == domain &&
        mock_fhb_dev->bus->number == bus && mock_fhb_dev->devfn == devfn) {
        mock_fhb_dev->refcount++;
        return mock_fhb_dev;
    }
    return NULL;
}

void pci_dev_put(struct pci_dev *dev)
{
    assert(dev && dev->refcount > 0);
    dev->refcount--;
}

int pci_read_config_word(const struct pci_dev *dev, int where, u16 *val)
{
    if (where == PCI_COMMAND) { *val = dev->pci_command; return 0; }
    *val = 0;
    return 0;
}

int pci_read_config_dword(const struct pci_dev *dev, int where, u32 *val)
{
    if (mock_cfg_err)
        return mock_cfg_err;
    if (dev->pcie_cap > 0 && where == dev->pcie_cap + PCI_EXP_DEVCTL2) {
        *val = dev->cfg_devctl2;
        return 0;
    }
    if (dev->l1ss_cap > 0 && where == dev->l1ss_cap + PCI_L1SS_CTL1) {
        *val = dev->cfg_l1ss_ctl1;
        return 0;
    }
    *val = 0x55667788u + (u32)where;
    return 0;
}

int pci_write_config_dword(const struct pci_dev *dev, int where, u32 val)
{
    (void)dev;
    mock_cfg_write_calls++;
    mock_cfg_last_write_off = (u32)where;
    mock_cfg_last_write_val = val;
    return mock_cfg_err;
}

int pcibios_err_to_errno(int err)
{
    if (err <= 0)
        return err;
    switch (err) {
    case 0x81: return -ENOENT; /* PCIBIOS_FUNC_NOT_SUPPORTED */
    case 0x83: return -ENOTTY; /* PCIBIOS_BAD_VENDOR_ID */
    case 0x86: return -ENODEV; /* PCIBIOS_DEVICE_NOT_FOUND */
    case 0x87: return -EFAULT; /* PCIBIOS_BAD_REGISTER_NUMBER */
    case 0x88: return -EIO;    /* PCIBIOS_SET_FAILED */
    case 0x89: return -ENOSPC; /* PCIBIOS_BUFFER_TOO_SMALL */
    default:   return -ERANGE;
    }
}

int pcie_capability_read_dword(struct pci_dev *dev, int pos, u32 *val)
{
    if (!dev->is_pcie) return -EINVAL;
    if (pos == PCI_EXP_DEVCAP) { *val = dev->pcie_devcap; return 0; }
    if (pos == PCI_EXP_DEVCAP2) { *val = dev->pcie_devcap2; return 0; }
    if (pos == PCI_EXP_LNKCAP) { *val = dev->pcie_lnkcap; return 0; }
    return -EINVAL;
}

int pcie_capability_read_word(struct pci_dev *dev, int pos, u16 *val)
{
    if (!dev->is_pcie) return -EINVAL;
    if (pos == PCI_EXP_DEVCTL2) { *val = dev->pcie_devctl2; return 0; }
    if (pos == PCI_EXP_LNKCTL) { *val = dev->pcie_lnkctl; return 0; }
    if (pos == PCI_EXP_LNKSTA) { *val = dev->pcie_lnksta; return 0; }
    return -EINVAL;
}

int pci_find_ext_capability(struct pci_dev *dev, int cap)
{
    if (cap == PCI_EXT_CAP_ID_L1SS)
        return dev->l1ss_cap;
    return 0;
}

/* Primary VGA / video mock */
static struct pci_dev *mock_vga_default = NULL;
struct pci_dev *vga_default_device(void) { return mock_vga_default; }
#ifdef NV_RS_HAVE_VIDEO_IS_PRIMARY_DEVICE
static struct device *mock_video_primary = NULL;
bool video_is_primary_device(struct device *dev) { return dev == mock_video_primary; }
#endif

/* x86 CPUID hypervisor mock */
#ifdef CONFIG_X86
static bool mock_has_hypervisor = false;
static u32 mock_hv_leaf = 0x40000000u;
static const char *mock_hv_sig = NULL;

bool boot_cpu_has(int bit) { assert(bit == X86_FEATURE_HYPERVISOR); return mock_has_hypervisor; }
void cpuid(unsigned int op, unsigned int *eax, unsigned int *ebx, unsigned int *ecx, unsigned int *edx)
{
    *eax = *ebx = *ecx = *edx = 0;
    if (mock_hv_sig && op == mock_hv_leaf) {
        u32 sig[3] = { 0, 0, 0 };
        memcpy(sig, mock_hv_sig, 12);
        *ebx = sig[0];
        *ecx = sig[1];
        *edx = sig[2];
    }
}
#endif

/* ACPI mock */
static int mock_acpi_live = 0;
static bool mock_dod_bad_elem = false;
static u32 mock_jt_caps_reply = 0;
static bool mock_opt_supported = false;
static u32 mock_opt_caps_reply = 0;

acpi_status acpi_evaluate_object(acpi_handle handle, const char *pathname, void *external_params,
                                 struct acpi_buffer *return_buffer)
{
    (void)external_params;
    assert(handle != NULL && strcmp(pathname, "_DOD") == 0);
    assert(return_buffer->length == ACPI_ALLOCATE_BUFFER);
    size_t sz = sizeof(union acpi_object) + 2 * sizeof(union acpi_object);
    union acpi_object *pkg = kmalloc(sz, GFP_KERNEL);
    assert(pkg);
    union acpi_object *elems = pkg + 1;
    pkg->package.type = ACPI_TYPE_PACKAGE;
    pkg->package.count = 2;
    pkg->package.elements = elems;
    elems[0].integer.type = ACPI_TYPE_INTEGER;
    elems[0].integer.value = 0x00010110ULL;
    elems[1].integer.type = mock_dod_bad_elem ? ACPI_TYPE_BUFFER : ACPI_TYPE_INTEGER;
    elems[1].integer.value = 0x00010220ULL;
    return_buffer->pointer = pkg;
    return AE_OK;
}

static const guid_t k_jt_guid = GUID_INIT(
    0xCBECA351u, 0x067Bu, 0x4924u,
    0x9Cu, 0xBDu, 0xB4u, 0x6Bu, 0x00u, 0xB8u, 0x6Fu, 0x34u);
static const guid_t k_nvop_guid = GUID_INIT(
    0xA486D8F8u, 0x0BDAu, 0x471Bu,
    0xA7u, 0x2Bu, 0x60u, 0x42u, 0xA6u, 0xB5u, 0xBEu, 0xE0u);

bool acpi_check_dsm(acpi_handle handle, const guid_t *guid, u64 rev, u64 funcs)
{
    assert(handle != NULL && guid != NULL && memcmp(guid, &k_nvop_guid, sizeof(guid_t)) == 0);
    assert(rev == 0x100u && funcs == BIT_ULL(0x1a));
    return mock_opt_supported;
}

union acpi_object *acpi_evaluate_dsm(acpi_handle handle, const guid_t *guid, u64 rev, u64 func,
                                     union acpi_object *argv4)
{
    static const u8 zero4[4] = { 0, 0, 0, 0 };
    assert(handle != NULL && guid != NULL);
    assert(argv4 != NULL && argv4->buffer.type == ACPI_TYPE_BUFFER && argv4->buffer.length == 4);
    assert(argv4->buffer.pointer != NULL && memcmp(argv4->buffer.pointer, zero4, 4) == 0);
    bool is_jt = memcmp(guid, &k_jt_guid, sizeof(guid_t)) == 0 && rev == 0x103u && func == 0x1u;
    bool is_opt = memcmp(guid, &k_nvop_guid, sizeof(guid_t)) == 0 && rev == 0x100u && func == 0x1au;
    assert(is_jt || is_opt);
    union acpi_object *o = malloc(sizeof(*o) + 4);
    assert(o);
    u32 val = is_jt ? mock_jt_caps_reply : mock_opt_caps_reply;
    o->buffer.type = ACPI_TYPE_BUFFER;
    o->buffer.length = 4;
    o->buffer.pointer = (u8 *)(o + 1);
    memcpy(o->buffer.pointer, &val, 4);
    mock_acpi_live++;
    return o;
}

void ACPI_FREE(void *ptr)
{
    assert(ptr && mock_acpi_live > 0);
    mock_acpi_live--;
    free(ptr);
}

/* ---------------- Test cases ---------------- */

static void test_firmware_installed(void)
{
    assert(!nv_rs_firmware_installed(NULL));
    assert(!nv_rs_firmware_installed((const u8 *)""));

    /* Custom firmware_class.path with wrong magic (non-sysfs) must be ignored! */
    mock_vfs_count = 2;
    mock_vfs[0] = (struct mock_vfs_entry){
        "/sys/module/firmware_class/parameters/path", S_IFREG | 0444, 0x1234UL, "/spoof/fw/\n", false
    };
    mock_vfs[1] = (struct mock_vfs_entry){
        "/spoof/fw/nvidia/gsp.bin", S_IFREG | 0444, 0, NULL, true
    };
    assert(!nv_rs_firmware_installed((const u8 *)"nvidia/gsp.bin"));
    assert(mock_open_files == 0 && mock_live_allocs == 0 && mock_path_refs == 0);

    /* Valid SYSFS_MAGIC strips trailing newlines/slashes, rejects FIFO (!S_ISREG), accepts REG. */
    mock_vfs[0] = (struct mock_vfs_entry){
        "/sys/module/firmware_class/parameters/path", S_IFREG | 0444, SYSFS_MAGIC, "/custom/fw///\n", false
    };
    mock_vfs[1] = (struct mock_vfs_entry){
        "/custom/fw/nvidia/gsp.bin", S_IFIFO | 0444, 0, NULL, true
    };
    assert(!nv_rs_firmware_installed((const u8 *)"nvidia/gsp.bin"));

    mock_vfs[1].mode = S_IFREG | 0444;
    mock_checked_path_count = 0;
    assert(nv_rs_firmware_installed((const u8 *)"nvidia/gsp.bin"));
    assert(mock_checked_path_count == 2);
    assert(strcmp(mock_last_checked_paths[0], "/sys/module/firmware_class/parameters/path") == 0);
    assert(strcmp(mock_last_checked_paths[1], "/custom/fw/nvidia/gsp.bin") == 0);
    assert(mock_open_files == 0 && mock_live_allocs == 0 && mock_path_refs == 0);
#ifdef NV_RS_TEST_SCOPED_INIT_FS
    assert(mock_scoped_init_fs_entries > 0 && mock_scoped_init_fs_depth == 0);
#endif

#ifdef CONFIG_FW_LOADER_COMPRESS_ZSTD
    /* Compressed .zst firmware in /lib/firmware/<release>/ is discovered. */
    mock_vfs_count = 1;
    mock_vfs[0] = (struct mock_vfs_entry){
        "/lib/firmware/6.8.0-test/nvidia/gsp.bin.zst", S_IFREG | 0444, 0, NULL, true
    };
    assert(nv_rs_firmware_installed((const u8 *)"nvidia/gsp.bin"));
#endif

    /* OOM on kmalloc fails cleanly with 0 leaks. */
    mock_kmalloc_seq = 0;
    mock_kmalloc_fail_at = 2;
    assert(!nv_rs_firmware_installed((const u8 *)"nvidia/gsp.bin"));
    assert(mock_live_allocs == 0 && mock_open_files == 0 && mock_path_refs == 0);
    mock_kmalloc_fail_at = -1;
}

static void test_pci_info_topology_atomics_and_hypervisor(void)
{
    struct pci_bus bus0 = { .domain_nr = 0, .number = 0 };
    struct pci_bus bus3 = { .domain_nr = 0, .number = 3 };
    struct pci_dev fhb = {
        .bus = &bus0, .devfn = PCI_DEVFN(0, 0),
        .vendor = 0x8086, .device = 0x1234, .subsystem_vendor = 0x1028, .subsystem_device = 0x0999,
        .revision = 5, .refcount = 1,
    };
    struct pci_dev rp = {
        .bus = &bus0, .devfn = PCI_DEVFN(1, 0), .is_pcie = true, .pcie_type = PCI_EXP_TYPE_ROOT_PORT,
        .pcie_lnkcap = PCI_EXP_LNKCAP_ASPM_L1 | 0x43u, .pcie_lnkctl = 0x0040, .pcie_lnksta = 0x1103,
        .pcie_devcap2 = PCI_EXP_DEVCAP2_LTR | PCI_EXP_DEVCAP2_ATOMIC_COMP32 | PCI_EXP_DEVCAP2_ATOMIC_COMP64,
        .pcie_devctl2 = PCI_EXP_DEVCTL2_LTR_EN,
        .l1ss_cap = 0x200, .cfg_l1ss_ctl1 = 0x0000000fu,
    };
    struct pci_dev sw = {
        .bus = &bus0, .devfn = PCI_DEVFN(2, 0), .is_pcie = true, .pcie_type = 0x6,
        .upstream = &rp,
        .pcie_lnkcap = PCI_EXP_LNKCAP_ASPM_L1, /* L0s unsupported, L1 supported */
        .pcie_devcap2 = PCI_EXP_DEVCAP2_LTR | PCI_EXP_DEVCAP2_ATOMIC_ROUTE,
        .pcie_devctl2 = PCI_EXP_DEVCTL2_LTR_EN,
    };
    struct pci_dev non_pcie_br = {
        .bus = &bus0, .devfn = PCI_DEVFN(3, 0), .is_pcie = false, .upstream = &rp,
    };
    struct resource parent1 = { .start = 0xe000000000ULL, .end = 0xe0ffffffffULL, .flags = IORESOURCE_MEM };
    struct resource parent3 = { .start = 0xe100000000ULL, .end = 0xe10fffffffULL, .flags = IORESOURCE_MEM };
    struct pci_dev gpu = {
        .dev = { .name = "0000:03:00.0" },
        .bus = &bus3, .devfn = PCI_DEVFN(0, 0),
        .vendor = 0x10de, .device = 0x2204, .subsystem_vendor = 0x10de, .subsystem_device = 0x1467,
        .revision = 0xa1, .irq = 48,
        .is_pcie = true, .pcie_cap = 0x78, .upstream = &sw, .root_port = &rp,
        .pci_command = PCI_COMMAND_IO,
        .pcie_devcap = PCI_EXP_DEVCAP_FLR,
        .pcie_devcap2 = PCI_EXP_DEVCAP2_ATOMIC_COMP32 | PCI_EXP_DEVCAP2_ATOMIC_COMP128,
        .cfg_devctl2 = PCI_EXP_DEVCTL2_ATOMIC_REQ,
        .pcie_lnkcap = 0x0043u, .pcie_lnkctl = 0x0002, .pcie_lnksta = 0x1084,
        .resource = {
            [0] = { .start = 0xf6000000ULL, .end = 0xf6ffffffULL, .flags = IORESOURCE_MEM | IORESOURCE_MEM_64 },
            [2] = { .start = 0xe000000000ULL, .end = 0xe00fffffffULL, .flags = IORESOURCE_MEM | IORESOURCE_MEM_64, .parent = &parent1 },
            [4] = { .start = 0xe100000000ULL, .end = 0xe101ffffffULL, .flags = IORESOURCE_MEM | IORESOURCE_MEM_64, .parent = &parent3 },
            [5] = { .start = 0xe000ULL, .end = 0xe07fULL, .flags = IORESOURCE_IO },
        },
        .bus_addr = { [0] = 0xf6000000ULL, [2] = 0xe000000000ULL, [4] = 0xe100000000ULL },
    };
    struct nv_rs_pci pci = {
        .pdev = &gpu, .removed = false,
        .bar0_mapped = 0xffffc90000000000ULL, .bar0_phys = 0xf6000000ULL, .bar0_bytes = 0x1000000ULL,
    };

    mock_fhb_dev = &fhb;
#ifdef CONFIG_X86
    mock_has_hypervisor = true;
    mock_hv_leaf = 0x40000100u;
    mock_hv_sig = "KVMKVMKVM\0\0\0";
#endif

    struct nv_rs_ga10x_pci_info info;
    assert(nv_rs_ga10x_pci_info(NULL, &info) == -ENODEV);
    assert(nv_rs_ga10x_pci_info(&pci, &info) == 0);
    assert(fhb.refcount == 1); /* pci_dev_put balanced */
    assert(info.vendor == 0x10de && info.device == 0x2204 && info.bar0_64b == 1 && info.flr_supported == 1);
    assert(info.bar[1] == 0xe000000000ULL && info.bar_len[1] == 0x10000000ULL);
    assert(info.bar[3] == 0xe100000000ULL && info.bar_len[3] == 0x2000000ULL);
    assert(info.io_bars == (1u << 5));
    assert(info.fhb_vendor_id == 0x8086 && info.fhb_device_id == 0x1234 && info.fhb_revision_id == 5);
    assert(info.behind_bridge == 1 && info.upstream_address_valid == 1);
    assert(info.upstream_l1_supported == 1 && info.upstream_l0s_unsupported == 1 && info.upstream_l1_unsupported == 0);
    assert(info.upstream_ltr_supported == 1);
    assert(info.chipset_l1ss_enable == 0x0000000fu);
    /* Completer: COMP32 (bits 0,2,4) | COMP128 (bit 6) = 0x55; Requester: COMP32|COMP64 = 0x3 */
    assert(info.pcie_atomics_cpl_dev_cap_mask == 0x55u);
    assert(info.pcie_atomics_op_mask == 0x3ULL);
#ifdef CONFIG_X86
    assert(info.hypervisor_type == 3u && info.is_passthru == 1u);
#endif

    /* Egress block on intervening switch must suppress requester atomics op mask */
    sw.pcie_devctl2 |= 0x0080u; /* PCI_EXP_DEVCTL2_ATOMIC_EGRESS_BLOCK */
    assert(nv_rs_ga10x_pci_info(&pci, &info) == 0);
    assert(info.pcie_atomics_op_mask == 0ULL);
    sw.pcie_devctl2 &= ~0x0080u;

    /* nv_rs_ga10x_link_caps skips non-PCIe bridge to reach root port */
    gpu.upstream = &non_pcie_br;
    u32 g_cap = 0, r_cap = 0, g_cs = 0, r_cs = 0, irq = 0;
    nv_rs_ga10x_link_caps(&pci, &g_cap, &r_cap, &g_cs, &r_cs, &irq);
    assert(g_cap == 0x0043u && r_cap == (PCI_EXP_LNKCAP_ASPM_L1 | 0x43u));
    assert(g_cs == ((0x1084u << 16) | 0x0002u) && r_cs == ((0x1103u << 16) | 0x0040u) && irq == 48u);

    /* nv_rs_ga10x_bar_resources success and BAR0 mismatch -> -EIO */
    struct nv_rs_bar_resources br;
    assert(nv_rs_ga10x_bar_resources(&pci, &br) == 0);
    assert(br.identity == (0x10deu | (0x2204u << 16)) && br.bars[1].start == 0xe000000000ULL);
    assert(br.parents[0].start == parent1.start && br.parents[1].start == parent3.start);
    pci.bar0_phys = 0xdead0000ULL;
    assert(nv_rs_ga10x_bar_resources(&pci, &br) == -EIO);
    pci.bar0_phys = 0xf6000000ULL;

    /* nv_rs_ga10x_bridge_subsystem picks lowest BDF in matching domain with bridge class */
    struct pci_bus bus_other = { .domain_nr = 1, .number = 0 };
    struct pci_dev br_other_dom = { .bus = &bus_other, .devfn = 0, .vendor = 0x8086, .device = 0xaaaa,
                                    .class = PCI_BASE_CLASS_BRIDGE << 16, .subsystem_vendor = 1, .subsystem_device = 1, .refcount = 1 };
    struct pci_dev br_hi = { .bus = &bus3, .devfn = PCI_DEVFN(5, 0), .vendor = 0x8086, .device = 0xaaaa,
                             .class = PCI_BASE_CLASS_BRIDGE << 16, .subsystem_vendor = 0x2222, .subsystem_device = 0x3333, .refcount = 1 };
    struct pci_dev br_lo = { .bus = &bus0, .devfn = PCI_DEVFN(2, 0), .vendor = 0x8086, .device = 0xaaaa,
                             .class = PCI_BASE_CLASS_BRIDGE << 16, .subsystem_vendor = 0x4444, .subsystem_device = 0x5555, .refcount = 1 };
    struct pci_dev non_br = { .bus = &bus0, .devfn = PCI_DEVFN(0, 0), .vendor = 0x8086, .device = 0xaaaa,
                              .class = 0x030000, .subsystem_vendor = 0x9999, .subsystem_device = 0x9999, .refcount = 1 };
    mock_pci_list[0] = &br_other_dom;
    mock_pci_list[1] = &br_hi;
    mock_pci_list[2] = &non_br;
    mock_pci_list[3] = &br_lo;
    mock_pci_list_len = 4;
    u16 sv = 0, sd = 0;
    assert(nv_rs_ga10x_bridge_subsystem(0, 0x8086, 0xaaaa, &sv, &sd));
    assert(sv == 0x4444 && sd == 0x5555);
    assert(br_other_dom.refcount == 1 && br_hi.refcount == 1 && br_lo.refcount == 1 && non_br.refcount == 1);
    mock_pci_list_len = 0;
}

static void test_acpi_sysinfo_and_misc_helpers(void)
{
    int acpi_tok = 1;
    struct pci_dev gpu = { .dev = { .name = "0000:01:00.0", .acpi_handle = &acpi_tok }, .vendor = 0x10de, .device = 0x2504 };
    struct nv_rs_pci pci = { .pdev = &gpu, .removed = false };
    u8 sysinfo[0x3a8];

    /* Short buffer guard */
    memset(sysinfo, 0xaa, sizeof(sysinfo));
    nv_rs_ga10x_fill_acpi_sysinfo(&pci, sysinfo, 0x3a7u);
    assert(sysinfo[0x380] == 0xaa);

#ifdef NV_RS_HAVE_VIDEO_IS_PRIMARY_DEVICE
    mock_video_primary = &gpu.dev;
#else
    mock_vga_default = &gpu;
#endif
    /* Valid _DOD + JT (enabled + rev 0x103 -> bSBIOSCaps=1) + Optimus DSM */
    mock_dod_bad_elem = false;
    mock_jt_caps_reply = (0x103u << 20) | 1u;
    mock_opt_supported = true;
    mock_opt_caps_reply = 0xdead0001u;
    memset(sysinfo, 0, sizeof(sysinfo));
    nv_rs_ga10x_fill_acpi_sysinfo(&pci, sysinfo, sizeof(sysinfo));
    assert(sysinfo[0x380] == 1u);
#if defined(CONFIG_ACPI) && defined(CONFIG_X86)
    u32 dod_status = 99, dod_len = 0, dod0 = 0, dod1 = 0, jt_status = 99, jt_caps = 0, opt_status = 99, opt_caps = 0;
    u16 jt_rev = 0;
    memcpy(&dod_status, sysinfo + 0x0a4, 4);
    memcpy(&dod_len, sysinfo + 0x0a8, 4);
    memcpy(&dod0, sysinfo + 0x0ac, 4);
    memcpy(&dod1, sysinfo + 0x0b0, 4);
    memcpy(&jt_status, sysinfo + 0x0ec, 4);
    memcpy(&jt_caps, sysinfo + 0x0f0, 4);
    memcpy(&jt_rev, sysinfo + 0x0f4, 2);
    memcpy(&opt_status, sysinfo + 0x33c, 4);
    memcpy(&opt_caps, sysinfo + 0x340, 4);
    assert(sysinfo[0x0a0] == 1u && dod_status == 0u && dod_len == 8u && dod0 == 0x00010110u && dod1 == 0x00010220u);
    assert(jt_status == 0u && jt_caps == mock_jt_caps_reply && jt_rev == 0x103u && sysinfo[0x0f6] == 1u);
    assert(opt_status == 0u && opt_caps == 0xdead0001u);

    /* Malformed _DOD (non-integer 2nd element) must wipe partial 1st ID and report 0xffff status */
    mock_dod_bad_elem = true;
    mock_jt_caps_reply = (0x102u << 20) | 1u; /* unsupported rev -> bSBIOSCaps = 0 */
    mock_opt_supported = false;
    memset(sysinfo, 0, sizeof(sysinfo));
    nv_rs_ga10x_fill_acpi_sysinfo(&pci, sysinfo, sizeof(sysinfo));
    memcpy(&dod_status, sysinfo + 0x0a4, 4);
    memcpy(&dod_len, sysinfo + 0x0a8, 4);
    memcpy(&dod0, sysinfo + 0x0ac, 4);
    memcpy(&opt_status, sysinfo + 0x33c, 4);
    assert(dod_status == 0xffffu && dod_len == 0u && dod0 == 0u);
    assert(sysinfo[0x0f6] == 0u && opt_status == 0xffffu);
    assert(mock_acpi_live == 0 && mock_live_allocs == 0);
#endif

    /* UVM kchan mutex bounds (0..7 valid, 8 invalid) */
    assert(nv_rs_uvm_kchan_lock(0) && mock_mutex_depth == 1);
    nv_rs_uvm_kchan_unlock(0);
    assert(mock_mutex_depth == 0);
    assert(!nv_rs_uvm_kchan_lock(8) && mock_mutex_depth == 0);
    nv_rs_uvm_kchan_unlock(8);

    /* Sleep thresholds */
    nv_rs_os_sleep_us(5);
    assert(mock_udelay_last == 5);
    nv_rs_os_sleep_us(100);
    assert(mock_usleep_min == 100 && mock_usleep_max == 125);
    nv_rs_os_sleep_us(20001);
    assert(mock_msleep_last == 21);

    /* Clocks, creds, tgid, cfg read/write, identity */
    assert(nv_rs_os_cpu_clock(1) == 1700000000123ULL);
#ifdef CONFIG_X86
    assert(nv_rs_os_cpu_clock(2) == 0x123456789abcULL);
#endif
    assert(nv_rs_os_cpu_clock(3) == 9876543210ULL);
    assert(nv_rs_os_cpu_clock(99) == 0ULL);
    assert(nv_rs_os_capable_admin() && nv_rs_os_tgid() == 4242u);

    u32 id = 0, cfg = 0;
    assert(nv_rs_ga10x_pci_identity(&pci, &id) == 0 && id == (0x10deu | (0x2504u << 16)));
    assert(nv_rs_ga10x_cfg_read32(&pci, 0x40, &cfg) == 0 && cfg == 0x55667788u + 0x40u);
    assert(nv_rs_ga10x_cfg_write32(&pci, 0x44, 0x11223344u) == 0 && mock_cfg_last_write_off == 0x44 && mock_cfg_last_write_val == 0x11223344u);
    mock_cfg_err = 0x81; /* PCIBIOS_FUNC_NOT_SUPPORTED -> -ENOENT */
    assert(nv_rs_ga10x_cfg_read32(&pci, 0x40, &cfg) == -ENOENT);
    mock_cfg_err = 0x87; /* PCIBIOS_BAD_REGISTER_NUMBER -> -EFAULT */
    assert(nv_rs_ga10x_cfg_write32(&pci, 0x44, 0x11223344u) == -EFAULT);
    mock_cfg_err = 0;

    /* Bugcheck truncates message to 64 bytes and calls panic */
    char long_msg[80];
    memset(long_msg, 'Z', sizeof(long_msg));
    mock_panic_calls = 0;
    nv_rs_ga10x_bug_check(&pci, 7, (const u8 *)long_msg, sizeof(long_msg));
    assert(mock_panic_calls == 1 && strlen(mock_last_panic) == 64 && mock_last_panic[63] == 'Z');
}

int main(void)
{
    test_firmware_installed();
    test_pci_info_topology_atomics_and_hypervisor();
    test_acpi_sysinfo_and_misc_helpers();
    assert(mock_live_allocs == 0);
    assert(mock_open_files == 0);
    assert(mock_path_refs == 0);
    assert(mock_acpi_live == 0);
    assert(mock_mutex_depth == 0);
    assert(mock_task_lock_depth == 0);
    puts("OK");
    return 0;
}
"""


def _write_mock_headers(inc_dir: Path) -> None:
    for sub in ("linux/sched", "asm"):
        (inc_dir / sub).mkdir(parents=True, exist_ok=True)
    headers = {
        "linux/types.h": MOCK_TYPES_H,
        "linux/list.h": MOCK_LIST_H,
        "linux/mutex.h": MOCK_MUTEX_H,
        "linux/slab.h": MOCK_SLAB_H,
        "linux/module.h": MOCK_MODULE_H,
        "linux/version.h": MOCK_VERSION_H,
        "linux/magic.h": MOCK_MAGIC_H,
        "linux/fs.h": MOCK_FS_H,
        "linux/fs_struct.h": MOCK_EMPTY_H,
        "linux/namei.h": MOCK_EMPTY_H,
        "linux/io.h": MOCK_EMPTY_H,
        "linux/ktime.h": MOCK_EMPTY_H,
        "linux/mm.h": MOCK_EMPTY_H,
        "linux/sched.h": MOCK_SCHED_H,
        "linux/sched/task.h": MOCK_EMPTY_H,
        "linux/utsname.h": MOCK_UTSNAME_H,
        "linux/delay.h": MOCK_DELAY_H,
        "linux/capability.h": MOCK_CAPABILITY_H,
        "linux/timekeeping.h": MOCK_TIMEKEEPING_H,
        "linux/pci.h": MOCK_PCI_H,
        "linux/vgaarb.h": MOCK_VGAARB_H,
        "linux/acpi.h": MOCK_ACPI_H,
        "asm/video.h": MOCK_ASM_VIDEO_H,
        "asm/processor.h": MOCK_ASM_PROCESSOR_H,
        "asm/tsc.h": MOCK_ASM_TSC_H,
    }
    for rel, content in headers.items():
        (inc_dir / rel).write_text(content, encoding="utf-8")


class Ga10xAdapterHostTests(unittest.TestCase):
    def _compile_and_run(self, case_name: str, extra_defines: list[str]) -> None:
        compiler = cc_cmd()
        if not shutil.which(compiler[0]):
            self.skipTest(f"requires {compiler[0]}")
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            inc_dir = td / "include"
            _write_mock_headers(inc_dir)
            harness = td / "harness.c"
            harness.write_text(HARNESS_C, encoding="utf-8")
            binary = td / f"ga10x_adapter_{case_name}"
            cmd = [
                *compiler,
                "-std=gnu11",
                "-O2",
                "-UNDEBUG",
                "-Wall",
                "-Wextra",
                "-Wno-sign-compare",
                "-Wshadow",
                "-Werror",
                "-DCONFIG_X86=1",
                "-DCONFIG_X86_64=1",
                "-DCONFIG_ACPI=1",
                *extra_defines,
                "-I",
                str(inc_dir),
                "-I",
                str(NVIDIA_DIR),
                str(GA10X_ADAPTER_C),
                str(harness),
                "-o",
                str(binary),
            ]
            subprocess.run(cmd, check=True, timeout=SUBPROCESS_TIMEOUT)
            res = run_probe(
                binary,
                case_name,
                timeout=SUBPROCESS_TIMEOUT,
                capture_output=True,
                text=True,
            )
            self.assertEqual(res.stdout.strip(), "OK")

    def test_ga10x_adapter_pre_7_3_vga_arbiter(self) -> None:
        self._compile_and_run("pre_7_3", [])

    def test_ga10x_adapter_scoped_init_fs_and_compressed_fw(self) -> None:
        self._compile_and_run(
            "linux_7_3_compressed",
            [
                "-DNV_RS_HAVE_USERSPACE_INIT_FS=1",
                "-DNV_RS_TEST_SCOPED_INIT_FS=1",
                "-DNV_RS_HAVE_VIDEO_IS_PRIMARY_DEVICE=1",
                "-DCONFIG_FW_LOADER_COMPRESS_ZSTD=1",
                "-DCONFIG_FW_LOADER_COMPRESS_XZ=1",
            ],
        )


if __name__ == "__main__":
    unittest.main()
