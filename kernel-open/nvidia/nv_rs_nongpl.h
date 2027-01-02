/* SPDX-License-Identifier: LicenseRef-MITNC-1.1 */
/*
 * Non-GPL (EXPORT_SYMBOL-only) Linux kernel helper primitives for kernel-open/.
 * Keeps nvdriver 100% free of EXPORT_SYMBOL_GPL dependencies so all .ko modules
 * can declare MODULE_LICENSE("LicenseRef-MITNC-1.1").
 */
#ifndef NV_RS_NONGPL_H
#define NV_RS_NONGPL_H

#if defined(__KERNEL__) && defined(KBUILD_MODNAME)

#include <linux/device.h>
#include <linux/kobject.h>
#include <linux/pci.h>
#include <linux/time64.h>
#include <linux/timekeeping.h>
#include <linux/workqueue.h>

/* Non-GPL mod_delayed_work() equivalent via EXPORT_SYMBOL cancel_delayed_work + queue_delayed_work. */
static inline bool nv_rs_mod_delayed_work(struct workqueue_struct *wq,
                                          struct delayed_work *dwork,
                                          unsigned long delay)
{
    cancel_delayed_work(dwork);
    return queue_delayed_work(wq, dwork, delay);
}

/* stock divergence SD-5220: Monotonic (CLOCK_MONOTONIC) coarse nanoseconds via EXPORT_SYMBOL ktime_get_coarse_ts64(). */
static inline u64 nv_rs_ktime_coarse_ns(void)
{
    struct timespec64 ts;
    ktime_get_coarse_ts64(&ts);
    return (u64)ts.tv_sec * NSEC_PER_SEC + (u64)ts.tv_nsec;
}

/* Monotonic raw nanoseconds via EXPORT_SYMBOL ktime_get_raw_ts64(). */
static inline u64 nv_rs_ktime_raw_ns(void)
{
    struct timespec64 ts;
    ktime_get_raw_ts64(&ts);
    return (u64)ts.tv_sec * NSEC_PER_SEC + (u64)ts.tv_nsec;
}

/* Wall-clock real nanoseconds via EXPORT_SYMBOL ktime_get_real_ts64(). */
static inline u64 nv_rs_ktime_real_ns(void)
{
    struct timespec64 ts;
    ktime_get_real_ts64(&ts);
    return (u64)ts.tv_sec * NSEC_PER_SEC + (u64)ts.tv_nsec;
}

/* Non-GPL device refcount helpers via EXPORT_SYMBOL kobject_get/put. */
static inline struct device *nv_rs_dev_get(struct device *dev)
{
    if (dev)
        kobject_get(&dev->kobj);
    return dev;
}

static inline void nv_rs_dev_put(struct device *dev)
{
    if (dev)
        kobject_put(&dev->kobj);
}

/* Non-GPL pci_intx() equivalent via EXPORT_SYMBOL pci_read/write_config_word. */
static inline void nv_rs_pci_intx(struct pci_dev *pdev, int enable)
{
    u16 cmd = 0, new_cmd;
    if (!pdev)
        return;
    if (pci_read_config_word(pdev, PCI_COMMAND, &cmd) != 0)
        return;
    new_cmd = enable ? (cmd & ~PCI_COMMAND_INTX_DISABLE)
                     : (cmd | PCI_COMMAND_INTX_DISABLE);
    if (new_cmd != cmd)
        pci_write_config_word(pdev, PCI_COMMAND, new_cmd);
}

/* Non-GPL PCIe extended capability walker via EXPORT_SYMBOL pci_read_config_dword. */
static inline int nv_rs_pci_find_ext_capability(struct pci_dev *pdev, int cap)
{
    u32 header = 0;
    int pos = PCI_CFG_SPACE_SIZE;
    int ttl = (PCI_CFG_SPACE_EXP_SIZE - PCI_CFG_SPACE_SIZE) / 8;

    if (!pdev || pdev->cfg_size <= PCI_CFG_SPACE_SIZE)
        return 0;

    if (pci_read_config_dword(pdev, pos, &header) != 0)
        return 0;
    if (header == 0 || header == 0xffffffffU)
        return 0;

    while (ttl-- > 0) {
        if (PCI_EXT_CAP_ID(header) == cap)
            return pos;
        pos = PCI_EXT_CAP_NEXT(header);
        if (pos < PCI_CFG_SPACE_SIZE)
            break;
        if (pci_read_config_dword(pdev, pos, &header) != 0)
            break;
        if (header == 0xffffffffU)
            break;
    }
    return 0;
}

/* Non-GPL pci_get_dsn() equivalent via PCI_EXT_CAP_ID_DSN (0x0003). */
static inline u64 nv_rs_pci_get_dsn(struct pci_dev *pdev)
{
    int pos;
    u32 lo = 0, hi = 0;

    pos = nv_rs_pci_find_ext_capability(pdev, PCI_EXT_CAP_ID_DSN);
    if (!pos)
        return 0;
    if (pci_read_config_dword(pdev, pos + 4, &lo) != 0 ||
        pci_read_config_dword(pdev, pos + 8, &hi) != 0)
        return 0;
    return ((u64)hi << 32) | (u64)lo;
}

/* Non-GPL boot VGA check via PCI ROM shadow resource flag. */
static inline bool nv_rs_pci_is_boot_vga(struct pci_dev *pdev)
{
    if (!pdev)
        return false;
    return (pci_resource_flags(pdev, PCI_ROM_RESOURCE) & IORESOURCE_ROM_SHADOW) != 0;
}

#else /* Host test fixtures (non-KBUILD_MODNAME) delegate to mock kernel APIs. */

#define nv_rs_mod_delayed_work(wq, dwork, delay) mod_delayed_work((wq), (dwork), (delay))
#define nv_rs_ktime_coarse_ns() ktime_get_ns()
#define nv_rs_ktime_raw_ns() ktime_get_raw_ns()
#define nv_rs_ktime_real_ns() ktime_get_real_ns()
#define nv_rs_dev_get(dev) get_device(dev)
#define nv_rs_dev_put(dev) put_device(dev)
#define nv_rs_pci_intx(pdev, enable) pci_intx((pdev), (enable))
#define nv_rs_pci_find_ext_capability(pdev, cap) pci_find_ext_capability((pdev), (cap))
#define nv_rs_pci_get_dsn(pdev) pci_get_dsn(pdev)
#define nv_rs_pci_is_boot_vga(pdev) (vga_default_device() == (pdev))

#endif /* __KERNEL__ && KBUILD_MODNAME */

#endif /* NV_RS_NONGPL_H */
