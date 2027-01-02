// SPDX-License-Identifier: LicenseRef-MITNC-1.1
/*
 * GA10x Hardware SR-IOV Reveal via ftrace IPMODIFY (no CONFIG_LIVEPATCH needed).
 *
 * On GA106 (e.g. RTX 3060 10de:2504), hardware implements a full PCIe SR-IOV
 * Extended Capability at 0xbcc and ARI at 0xc14, but ReBAR at 0xbb0 sets
 * Next=0xc1c, skipping both capabilities in the standard capability walk.
 * When `sriov_bdfs` is non-empty, we hook pci_read_config_word,
 * pci_write_config_word, and pci_find_ext_capability (activated last) via
 * ftrace IPMODIFY to reveal ARI (0xc14) and SR-IOV (0xbcc) on verified GA10x
 * hardware and cap exposed VFs to 4 when the upstream bridge lacks ARIFwd.
 *
 * Supported bring-up procedure:
 *   1. Load nvidia_rs with sriov_bdfs=<bdf> (and optional sriov_vfs=<1..16>)
 *      before PCI core enumeration of the target PF (for example during
 *      boot/initramfs or approved VFIO guest bring-up). Module init arms the
 *      ftrace hooks for PCI discovery.
 *   2. PCI core discovery executes pci_configure_ari() and sriov_init() with
 *      the reveal active, populating pdev->is_physfn and sriov->barsz[].
 *      Devices without pdev->is_physfn are rejected with -ENODEV by
 *      nv_rs_sriov_configure().
 *   3. MSI-X note (sriov_unhide_msix=1): loading nvidia_rs before enumeration
 *      does NOT make MSI-X usable on first discovery because the module-init
 *      pci_get_device() walk can only clear NV_XVE_PRIV_MISC_1 (0x41c) bit 29
 *      on already-enumerated devices, and driver probe runs after
 *      pci_msi_setup_pci_dev() has cached pdev->msix_cap. First-discovery
 *      MSI-X requires platform/firmware/hypervisor setup that clears 0x41c
 *      bit 29 before Linux PCI discovery; otherwise pdev->msix_cap remains 0
 *      and the driver warns and falls back to MSI/INTx.
 */
#include <linux/module.h>
#include <linux/moduleparam.h>
#include <linux/pci.h>
#include <linux/string.h>
#include <linux/kernel.h>
#include <linux/version.h>
#include <linux/ftrace.h>
#if defined(CONFIG_X86_64) && defined(CONFIG_X86_KERNEL_IBT)
#include <asm/ibt.h>
#endif
#include "sriov_reveal.h"

#if defined(NV_RS_KBUILD_PROBED)
#if defined(NV_RS_HAVE_FTRACE_REGS_SET_IP)
#define NV_RS_SRIOV_HAVE_FTRACE_SET_IP 1
#endif
#elif LINUX_VERSION_CODE >= KERNEL_VERSION(6, 2, 0)
#define NV_RS_SRIOV_HAVE_FTRACE_SET_IP 1
#endif

#ifndef ENDBR_INSN_SIZE
#ifdef CONFIG_X86_KERNEL_IBT
#define ENDBR_INSN_SIZE 4
#else
#define ENDBR_INSN_SIZE 0
#endif
#endif

static char *sriov_bdfs = "";
module_param(sriov_bdfs, charp, 0444);
MODULE_PARM_DESC(sriov_bdfs,
		 "Comma-separated PCI BDF list (or 'auto') for verified GA10x SR-IOV/ARI ftrace reveal; empty disables hooks");

static unsigned int sriov_vfs = NV_RS_GA10X_NON_ARI_MAX_VFS;
module_param(sriov_vfs, uint, 0444);
MODULE_PARM_DESC(sriov_vfs,
		 "Max exposed SR-IOV VFs (1..16, auto-clamped to 4 when upstream bridge lacks ARI forwarding)");

static bool sriov_unhide_msix;
module_param(sriov_unhide_msix, bool, 0444);
MODULE_PARM_DESC(sriov_unhide_msix,
		 "Clear config dword 0x41c bit 29 (NV_XVE_PRIV_MISC_1_CYA_HIDE_MSIX_CAP) on already-enumerated verified GA10x PFs (does not populate pdev->msix_cap on first discovery)");

static bool sriov_reveal_armed;
static int nv_rs_sriov_armed_set(const char *val, const struct kernel_param *kp)
{
	(void)val;
	(void)kp;
	return -EPERM;
}
module_param_call(sriov_reveal_armed, nv_rs_sriov_armed_set, param_get_bool, &sriov_reveal_armed, 0444);
MODULE_PARM_DESC(sriov_reveal_armed,
		 "Read-only status: Y when GA10x SR-IOV ftrace reveal hooks are armed");

static notrace bool nv_rs_sriov_is_ga10x_device_id(u16 device)
{
	/* Verified GA102 (0x22xx), GA103/GA104 (0x24xx), GA106/GA107 (0x25xx).
	 * Excludes Volta, Turing, Hopper (0x23xx), Ada, and Blackwell. */
	return (device >= 0x2200U && device <= 0x22ffU) ||
	       (device >= 0x2400U && device <= 0x25ffU);
}

/* Returns:
 *   1   if the device has the verified GA10x ReBAR (0xbb0) + hidden SR-IOV (0xbcc) layout,
 *   0   if the device is outside that layout (non-GA10x or readable non-matching headers),
 *  -EIO if the device is disconnected or config-space reads failed. */
static notrace int nv_rs_sriov_check_ga10x_layout(const struct pci_dev *dev)
{
	u32 rebar_hdr = 0;
	u32 sriov_hdr = 0;

	if (!dev || !dev->bus)
		return 0;
	if (!nv_rs_sriov_is_ga10x_device_id(dev->device))
		return 0;
	if (pci_dev_is_disconnected(dev))
		return -EIO;
	if (pci_bus_read_config_dword(dev->bus, dev->devfn,
				      NV_RS_GA10X_REBAR_CAP_OFF,
				      &rebar_hdr) != PCIBIOS_SUCCESSFUL ||
	    rebar_hdr == U32_MAX)
		return -EIO;
	if (PCI_EXT_CAP_ID(rebar_hdr) != PCI_EXT_CAP_ID_REBAR)
		return 0;
	if (pci_bus_read_config_dword(dev->bus, dev->devfn,
				      NV_RS_GA10X_SRIOV_CAP_OFF,
				      &sriov_hdr) != PCIBIOS_SUCCESSFUL ||
	    sriov_hdr == U32_MAX)
		return -EIO;
	if (PCI_EXT_CAP_ID(sriov_hdr) != PCI_EXT_CAP_ID_SRIOV)
		return 0;
	return 1;
}

static notrace bool nv_rs_sriov_has_ga10x_sriov_cap(const struct pci_dev *dev)
{
	return nv_rs_sriov_check_ga10x_layout(dev) > 0;
}

static notrace bool nv_rs_sriov_matches_dev(const struct pci_dev *dev)
{
	const char *bdf;
	size_t bdf_len;
	const char *p;

	if (!dev || !dev->bus || dev->is_virtfn)
		return false;
	if (dev->vendor != PCI_VENDOR_ID_NVIDIA)
		return false;
	if ((dev->class >> 16) != PCI_BASE_CLASS_DISPLAY)
		return false;
	if (!nv_rs_sriov_is_ga10x_device_id(dev->device))
		return false;
	if (!sriov_bdfs || !sriov_bdfs[0])
		return false;
	if (strcmp(sriov_bdfs, "auto") == 0 || strcmp(sriov_bdfs, "*") == 0)
		return true;

	bdf = pci_name(dev);
	if (!bdf)
		return false;
	bdf_len = strlen(bdf);
	p = sriov_bdfs;
	while (*p) {
		const char *comma = strchr(p, ',');
		size_t tok_len = comma ? (size_t)(comma - p) : strlen(p);

		if ((tok_len == 4 && strncmp(p, "auto", 4) == 0) ||
		    (tok_len == 1 && p[0] == '*') ||
		    (tok_len == bdf_len && strncmp(p, bdf, bdf_len) == 0))
			return true;
		if (!comma)
			break;
		p = comma + 1;
	}
	return false;
}

bool nv_rs_sriov_is_armed(void)
{
	return sriov_reveal_armed;
}

bool nv_rs_sriov_is_target_dev(const struct pci_dev *pdev)
{
	return nv_rs_sriov_matches_dev(pdev);
}

/* Returns:
 *   1   if reveal is armed, pdev matches sriov_bdfs, and GA10x layout is verified,
 *   0   if reveal is disarmed, pdev does not match, or readable headers do not match,
 *  -EIO if pdev matches sriov_bdfs while armed but layout config reads failed. */
int nv_rs_sriov_is_verified_reveal_target(const struct pci_dev *pdev)
{
	if (!sriov_reveal_armed || !nv_rs_sriov_matches_dev(pdev))
		return 0;
	return nv_rs_sriov_check_ga10x_layout(pdev);
}

static notrace unsigned int nv_rs_sriov_clamped_param_vfs(void)
{
	unsigned int vfs = sriov_vfs;

	if (vfs < 1U)
		return 1U;
	if (vfs > NV_RS_GA10X_MAX_VFS)
		return NV_RS_GA10X_MAX_VFS;
	return vfs;
}

static notrace u16 nv_rs_sriov_effective_max_vfs(const struct pci_dev *dev)
{
	unsigned int vfs = nv_rs_sriov_clamped_param_vfs();

	if (!dev || !dev->bus || !pci_ari_enabled(dev->bus)) {
		if (vfs > NV_RS_GA10X_NON_ARI_MAX_VFS)
			vfs = NV_RS_GA10X_NON_ARI_MAX_VFS;
	}

	return (u16)vfs;
}

/* Returns:
 *   > 0 : effective VF limit enforced by reveal hooks for this verified target PF,
 *     0 : PF is outside the reveal policy (no hook clamp applies),
 *   < 0 : config-space read failed while verifying layout or InitialVFs (caller must reject). */
int nv_rs_sriov_effective_limit(const struct pci_dev *pdev)
{
	int layout;
	u16 initial_vfs = 0;

	if (!sriov_reveal_armed || !nv_rs_sriov_matches_dev(pdev))
		return 0;

	layout = nv_rs_sriov_check_ga10x_layout(pdev);
	if (layout <= 0)
		return layout;

	if (pci_bus_read_config_word(pdev->bus, pdev->devfn,
				     NV_RS_GA10X_SRIOV_CAP_OFF + PCI_SRIOV_INITIAL_VF,
				     &initial_vfs) != PCIBIOS_SUCCESSFUL ||
	    initial_vfs == (u16)~0U)
		return -EIO;

	return (int)nv_rs_sriov_effective_max_vfs(pdev);
}

void nv_rs_sriov_maybe_unhide_msix(struct pci_dev *pdev)
{
	u32 before = 0;
	u32 after = 0;
	int err;

	if (!sriov_unhide_msix || !nv_rs_sriov_matches_dev(pdev))
		return;
	if (!nv_rs_sriov_has_ga10x_sriov_cap(pdev)) {
		dev_warn(&pdev->dev,
			 "sriov_reveal: refusing to touch 0x%03x on unverified GA10x capability layout\n",
			 NV_RS_GA10X_PRIV_MISC_1_OFF);
		return;
	}

	err = pci_read_config_dword(pdev, NV_RS_GA10X_PRIV_MISC_1_OFF, &before);
	if (err != PCIBIOS_SUCCESSFUL || before == U32_MAX) {
		dev_warn(&pdev->dev,
			 "sriov_reveal: failed to read 0x%03x (err=%d val=0x%08x)\n",
			 NV_RS_GA10X_PRIV_MISC_1_OFF, err, before);
		return;
	}

	if (!(before & NV_RS_GA10X_HIDE_MSIX_CAP_BIT)) {
		if (!pdev->msix_cap) {
			dev_warn(&pdev->dev,
				 "sriov_reveal: 0x%03x bit 29 already clear (0x%08x) but Linux pdev->msix_cap=0; MSI-X requires PCI discovery after clearing this bit\n",
				 NV_RS_GA10X_PRIV_MISC_1_OFF, before);
		} else {
			dev_info(&pdev->dev,
				 "sriov_reveal: 0x%03x bit 29 (CYA_HIDE_MSIX_CAP) clear (0x%08x, msix_cap=0x%02x)\n",
				 NV_RS_GA10X_PRIV_MISC_1_OFF, before, pdev->msix_cap);
		}
		return;
	}

	err = pci_write_config_dword(pdev, NV_RS_GA10X_PRIV_MISC_1_OFF,
				     before & ~NV_RS_GA10X_HIDE_MSIX_CAP_BIT);
	if (err != PCIBIOS_SUCCESSFUL) {
		dev_warn(&pdev->dev,
			 "sriov_reveal: failed to write 0x%03x (err=%d)\n",
			 NV_RS_GA10X_PRIV_MISC_1_OFF, err);
		return;
	}

	err = pci_read_config_dword(pdev, NV_RS_GA10X_PRIV_MISC_1_OFF, &after);
	if (err != PCIBIOS_SUCCESSFUL || after == U32_MAX ||
	    (after & NV_RS_GA10X_HIDE_MSIX_CAP_BIT)) {
		dev_warn(&pdev->dev,
			 "sriov_reveal: 0x%03x bit 29 did not clear (before=0x%08x after=0x%08x err=%d)\n",
			 NV_RS_GA10X_PRIV_MISC_1_OFF, before, after, err);
		return;
	}

	if (!pdev->msix_cap) {
		dev_warn(&pdev->dev,
			 "sriov_reveal: cleared 0x%03x bit 29 (before=0x%08x after=0x%08x), but pdev->msix_cap=0; MSI-X requires PCI discovery after clearing this bit\n",
			 NV_RS_GA10X_PRIV_MISC_1_OFF, before, after);
	} else {
		dev_info(&pdev->dev,
			 "sriov_reveal: cleared 0x%03x bit 29 (before=0x%08x after=0x%08x msix_cap=0x%02x)\n",
			 NV_RS_GA10X_PRIV_MISC_1_OFF, before, after, pdev->msix_cap);
	}
}

#if defined(CONFIG_PCI_IOV) && defined(CONFIG_DYNAMIC_FTRACE_WITH_REGS) && \
    defined(CONFIG_HAVE_DYNAMIC_FTRACE_WITH_ARGS) && defined(CONFIG_X86_64) && \
    defined(NV_RS_SRIOV_HAVE_FTRACE_SET_IP)

static notrace bool nv_rs_ftrace_regs_ready(struct ftrace_regs *fregs)
{
	if (!fregs)
		return false;
#if defined(NV_RS_HAVE_FTRACE_REGS_HAS_ARGS) || \
    (!defined(NV_RS_KBUILD_PROBED) && LINUX_VERSION_CODE >= KERNEL_VERSION(6, 2, 0))
	return ftrace_regs_has_args(fregs);
#else
	return ftrace_get_regs(fregs) != NULL;
#endif
}

/*
 * Replacement for pci_find_ext_capability().
 * Must NOT call pci_find_ext_capability(), pci_read_config_word(), or
 * pci_write_config_word() to guarantee zero ftrace recursion.
 */
static notrace u16 nv_rs_pci_find_ext_capability(struct pci_dev *dev, int cap)
{
	u16 pos;
	u32 hdr = 0;

	if (!dev)
		return 0;

	pos = pci_find_next_ext_capability(dev, 0, cap);
	if (pos != 0)
		return pos;

	if (nv_rs_sriov_matches_dev(dev) &&
	    nv_rs_sriov_has_ga10x_sriov_cap(dev)) {
		if (cap == PCI_EXT_CAP_ID_SRIOV)
			return NV_RS_GA10X_SRIOV_CAP_OFF;
		if (cap == PCI_EXT_CAP_ID_ARI &&
		    pci_bus_read_config_dword(dev->bus, dev->devfn,
					      NV_RS_GA10X_ARI_CAP_OFF,
					      &hdr) == PCIBIOS_SUCCESSFUL &&
		    hdr != U32_MAX &&
		    PCI_EXT_CAP_ID(hdr) == PCI_EXT_CAP_ID_ARI) {
			return NV_RS_GA10X_ARI_CAP_OFF;
		}
	}

	return 0;
}

/*
 * Replacement for pci_read_config_word().
 * Clamps hidden SR-IOV InitialVFs and TotalVFs to effective_max_vfs(dev).
 */
static notrace int nv_rs_pci_read_config_word(const struct pci_dev *dev,
					      int where, u16 *val)
{
	int ret;

	if (!dev || !dev->bus || !val)
		return PCIBIOS_BAD_REGISTER_NUMBER;
	if (pci_dev_is_disconnected(dev)) {
		*val = (u16)~0U;
		return PCIBIOS_DEVICE_NOT_FOUND;
	}

	ret = pci_bus_read_config_word(dev->bus, dev->devfn, where, val);
	if (ret == PCIBIOS_SUCCESSFUL &&
	    (where == NV_RS_GA10X_SRIOV_CAP_OFF + PCI_SRIOV_INITIAL_VF ||
	     where == NV_RS_GA10X_SRIOV_CAP_OFF + PCI_SRIOV_TOTAL_VF) &&
	    nv_rs_sriov_matches_dev(dev) &&
	    nv_rs_sriov_has_ga10x_sriov_cap(dev)) {
		u16 max_vfs = nv_rs_sriov_effective_max_vfs(dev);

		if (*val > max_vfs)
			*val = max_vfs;
	}

	return ret;
}

/*
 * Replacement for pci_write_config_word().
 * Clamps SR-IOV NumVFs writes to effective_max_vfs(dev).
 */
static notrace int nv_rs_pci_write_config_word(const struct pci_dev *dev,
					       int where, u16 val)
{
	if (!dev || !dev->bus)
		return PCIBIOS_BAD_REGISTER_NUMBER;
	if (pci_dev_is_disconnected(dev))
		return PCIBIOS_DEVICE_NOT_FOUND;

	if (where == NV_RS_GA10X_SRIOV_CAP_OFF + PCI_SRIOV_NUM_VF &&
	    nv_rs_sriov_matches_dev(dev) &&
	    nv_rs_sriov_has_ga10x_sriov_cap(dev)) {
		u16 max_vfs = nv_rs_sriov_effective_max_vfs(dev);

		if (val > max_vfs)
			val = max_vfs;
	}

	return pci_bus_write_config_word(dev->bus, dev->devfn, where, val);
}

static void notrace nv_rs_ftrace_find_ext_cap_cb(unsigned long ip,
						 unsigned long parent_ip,
						 struct ftrace_ops *op,
						 struct ftrace_regs *fregs)
{
	(void)ip;
	(void)parent_ip;
	(void)op;

	if (!nv_rs_ftrace_regs_ready(fregs))
		return;
	ftrace_regs_set_instruction_pointer(fregs,
					    (unsigned long)nv_rs_pci_find_ext_capability);
}

static void notrace nv_rs_ftrace_read_word_cb(unsigned long ip,
					      unsigned long parent_ip,
					      struct ftrace_ops *op,
					      struct ftrace_regs *fregs)
{
	(void)ip;
	(void)parent_ip;
	(void)op;

	if (!nv_rs_ftrace_regs_ready(fregs))
		return;
	ftrace_regs_set_instruction_pointer(fregs,
					    (unsigned long)nv_rs_pci_read_config_word);
}

static void notrace nv_rs_ftrace_write_word_cb(unsigned long ip,
					       unsigned long parent_ip,
					       struct ftrace_ops *op,
					       struct ftrace_regs *fregs)
{
	(void)ip;
	(void)parent_ip;
	(void)op;

	if (!nv_rs_ftrace_regs_ready(fregs))
		return;
	ftrace_regs_set_instruction_pointer(fregs,
					    (unsigned long)nv_rs_pci_write_config_word);
}

struct nv_rs_sriov_hook {
	const char *name;
	const void *target;
	struct ftrace_ops ops;
	bool filter_set;
	bool registered;
};

#define NV_RS_FTRACE_FLAGS \
	(FTRACE_OPS_FL_SAVE_REGS | FTRACE_OPS_FL_IPMODIFY | FTRACE_OPS_FL_RECURSION)

static struct nv_rs_sriov_hook nv_rs_sriov_hooks[] = {
	{
		.name = "pci_read_config_word",
		.target = pci_read_config_word,
		.ops = {
			.func = nv_rs_ftrace_read_word_cb,
			.flags = NV_RS_FTRACE_FLAGS,
		},
	},
	{
		.name = "pci_write_config_word",
		.target = pci_write_config_word,
		.ops = {
			.func = nv_rs_ftrace_write_word_cb,
			.flags = NV_RS_FTRACE_FLAGS,
		},
	},
	{
		.name = "pci_find_ext_capability",
		.target = pci_find_ext_capability,
		.ops = {
			.func = nv_rs_ftrace_find_ext_cap_cb,
			.flags = NV_RS_FTRACE_FLAGS,
		},
	},
};

static void nv_rs_sriov_disarm_hooks(void)
{
	int i;
	bool any = false;

	for (i = (int)ARRAY_SIZE(nv_rs_sriov_hooks) - 1; i >= 0; i--) {
		struct nv_rs_sriov_hook *h = &nv_rs_sriov_hooks[i];

		if (h->registered) {
			unregister_ftrace_function(&h->ops);
			h->registered = false;
			any = true;
		}
		if (h->filter_set) {
			ftrace_free_filter(&h->ops);
			h->filter_set = false;
		}
	}

	sriov_reveal_armed = false;
	if (any)
		pr_info("nvidia_rs: sriov_reveal disarmed\n");
}

int nv_rs_sriov_reveal_init(void)
{
	size_t i;
	int err;

	if (!sriov_bdfs || !sriov_bdfs[0]) {
		sriov_reveal_armed = false;
		return 0;
	}

	for (i = 0; i < ARRAY_SIZE(nv_rs_sriov_hooks); i++) {
		struct nv_rs_sriov_hook *h = &nv_rs_sriov_hooks[i];
		unsigned long ip = (unsigned long)h->target + ENDBR_INSN_SIZE;

		err = ftrace_set_filter_ip(&h->ops, ip, 0, 0);
		if (err) {
			pr_err("nvidia_rs: sriov_reveal ftrace_set_filter_ip(%s @ %px + %u) failed: %d\n",
			       h->name, h->target, ENDBR_INSN_SIZE, err);
			goto rollback;
		}
		h->filter_set = true;

		err = register_ftrace_function(&h->ops);
		if (err) {
			pr_err("nvidia_rs: sriov_reveal register_ftrace_function(%s) failed: %d\n",
			       h->name, err);
			goto rollback;
		}
		h->registered = true;
	}

	sriov_reveal_armed = true;
	if (sriov_unhide_msix) {
		struct pci_dev *pdev = NULL;

		/* Clear CYA_HIDE_MSIX_CAP on already-enumerated matching PFs; this
		 * cannot reach devices that have not yet been discovered. */
		while ((pdev = pci_get_device(PCI_VENDOR_ID_NVIDIA, PCI_ANY_ID, pdev)) != NULL) {
			if (nv_rs_sriov_matches_dev(pdev))
				nv_rs_sriov_maybe_unhide_msix(pdev);
		}
	}
	pr_info("nvidia_rs: sriov_reveal armed for bdfs='%s' max_vfs=%u unhide_msix=%d (endbr_off=%u)\n",
		sriov_bdfs, nv_rs_sriov_clamped_param_vfs(),
		sriov_unhide_msix ? 1 : 0, ENDBR_INSN_SIZE);
	return 0;

rollback:
	nv_rs_sriov_disarm_hooks();
	return err;
}

void nv_rs_sriov_reveal_exit(void)
{
	nv_rs_sriov_disarm_hooks();
}

#else /* !(PCI_IOV && DYNAMIC_FTRACE_WITH_REGS && HAVE_DYNAMIC_FTRACE_WITH_ARGS && X86_64 && ftrace IP helper) */

int nv_rs_sriov_reveal_init(void)
{
	sriov_reveal_armed = false;
	if (sriov_bdfs && sriov_bdfs[0]) {
		pr_warn("nvidia_rs: sriov_reveal requested for bdfs='%s' but kernel lacks required PCI_IOV/x86_64 ftrace IP-redirect helpers\n",
			sriov_bdfs);
		return -EOPNOTSUPP;
	}
	return 0;
}

void nv_rs_sriov_reveal_exit(void)
{
	sriov_reveal_armed = false;
}

#endif
