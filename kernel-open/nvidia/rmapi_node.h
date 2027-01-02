/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_RMAPI_NODE_H
#define NV_RS_RMAPI_NODE_H
struct cdev;
struct class;
struct device;
struct file;
struct file_operations;
struct pci_dev;
struct nv_rs_gpu_owner;
struct nv_rs_pci;

/* A PCIe port above a GPU, all zero when there is none. `bdf` is domain << 16 | bus << 8 | devfn.
 * Mirrors `PciePort` in src/nvidia/src/rmapi/gpu.rs. */
struct nv_rs_pcie_port {
    u16 vendor, device;
    u32 bdf; /* PCI segment and requester ID */
};

/* Probe facts passed to the Rust RMAPI node. Mirrors `RmapiGpu` in src/nvidia/kernel/rmapi_node.rs. */
struct nv_rs_rmapi_gpu {
    u32 domain;
    u8 bus, slot, function, reserved;
    u16 vendor, device;
    u32 irq;
    u64 bar0, bar0_size, bar1, bar1_size, bar2, bar2_size;
    u16 subsystem_vendor, subsystem;
    u8 revision;
    u32 boot0;
    u32 pci_class;
    u32 reserved_minors;
    struct nv_rs_pcie_port ports[2];
    struct nv_rs_pcie_port root_port;
};

/* Bus-agnostic GPU identity and BAR/IRQ descriptor for PCIe or SoC platform GPUs. */
struct nv_rs_rmapi_gpu_desc {
    struct device *dev;
    u32 domain;
    u8 bus;
    u8 slot;
    u8 function;
    u16 vendor;
    u16 device;
    u16 subsystem_vendor;
    u16 subsystem;
    u8 revision;
    u32 pci_class; /* pdev->class: base, sub, programming interface */
    u32 irq;
    u64 bar0;
    u64 bar0_size;
    u64 bar1;
    u64 bar1_size;
    u64 bar2;
    u64 bar2_size;
    u32 boot0;
    u8 dma_bits;
    /* PDB_PROP_GPU_PRIMARY_DEVICE: the boot VGA device or the GPU of a firmware framebuffer console
     * (bit 0 of nv_rs_rmapi_gpu.reserved, the BOOT_MASTER bit of the GPU id info). */
    u8 primary;
    /* True iff nv_rs_pci_open() enabled 32/64-bit PCIe AtomicOps to root, confirmed endpoint
     * AtomicOp completer support, and found no bridge/root-port egress block (bit 2 of reserved). */
    bool atomic_ops_enabled;
    /* True iff atomic_ops_enabled and the root port advertises PCI_EXP_DEVCAP2_ATOMIC_ROUTE
     * for cross-root-port peer-to-peer AtomicOp routing (bit 3 of reserved). */
    bool atomic_ops_root_route;
    /* The port above the GPU and the port above that one. */
    struct nv_rs_pcie_port ports[2];
    struct nv_rs_pcie_port root_port;
    int (*read32)(void *cookie, u64 offset, u32 *value);
    void (*release)(void *cookie);
    void *cookie;
    /* The GPU's owner, published before the first open can find the node; NULL for a platform GPU. */
    struct nv_rs_gpu_owner *owner;
};
/* RM API nodes of the Rust driver: the control node /dev/nvidia-rs-rmapi-ctl and one device
 * node /dev/nvidia-rs-rmapi-gpu<minor> per listed GPU. They speak the escape protocol of the
 * original's nodes as far as the implementation notes say; they do not use the original's
 * names or major number. Process context only. */
/* nv->primary_vga (nv-pci.c): the GPU's ROM resource is the shadowed boot VGA ROM (IORESOURCE_ROM_SHADOW). */
bool nv_rs_rmapi_primary_vga(struct pci_dev *pdev);
/* nv_get_screen_info's fbSize: the size of a firmware framebuffer console mapped on this GPU, 0 without one. */
u64 nv_rs_rmapi_console_size(struct pci_dev *pdev);

int nv_rs_rmapi_node_init(void);
void nv_rs_rmapi_node_exit(void);
void nv_rs_rmapi_stop_backing_reclaim(void);
/* Load state, valid from RM node initialization through PCI driver unregister. */
bool nv_rs_rmapi_owns_standard_nodes(void);
const char *nv_rs_rmapi_selected_profile(void);
bool nv_rs_rmapi_owns_nvidia_procfs(void);
/* The same configured version check used by the RM open paths. */
bool nv_rs_rmapi_driver_version_supported(void);
/* Initial devtmpfs mode derived from NVreg_DeviceFile{Mode,UID,GID} (#1955). */
u16 nv_rs_device_file_initial_mode(void);
/* The class of the nodes that are not misc devices ("nvidia-rs-compat"), with that initial mode. */
struct class *nv_rs_devnode_class(void);
/* Takes a new major `name` with `minors` minors, from *devno on, and serves the first `served` of them. */
int nv_rs_chrdev_add(struct cdev *cdev, const struct file_operations *fops, dev_t *devno, unsigned int served,
                     unsigned int minors, const char *name);
/* A PCI function this driver has bound becomes visible to NV_ESC_CARD_INFO and the
 * probed-GPU controls and gets its device node. `boot0` is PMC_BOOT_0 as the probe read
 * it. Returns the minor number assigned to it or a negative errno. */
int nv_rs_rmapi_node_gpu_add(struct pci_dev *pdev, u32 boot0);
/* The same for a GPU with an owner, which the first open starts and every open keeps powered. */
int nv_rs_rmapi_node_gpu_add_owned(struct pci_dev *pdev, u32 boot0, struct nv_rs_gpu_owner *owner);
/* Register access for the listed GPU: `read32(cookie, offset, &value)` reads one BAR0
 * register. It is called under the node lock, only at the first open of the GPU's device
 * node, for the read-only registers the Rust side names (the Jtag word 0x1373a0 and the
 * display fuse word 0x21c04 of a GV100). `release(cookie)` is called once, outside the lock,
 * when the GPU leaves the node (nv_rs_rmapi_node_gpu_remove or node exit). */
int nv_rs_rmapi_node_gpu_reader(struct pci_dev *pdev,
                                int (*read32)(void *cookie, u64 offset, u32 *value),
                                void (*release)(void *cookie), void *cookie);
int nv_rs_rmapi_node_gpu_add_desc(const struct nv_rs_rmapi_gpu_desc *desc);
int nv_rs_rmapi_node_gpu_reader_by_bdf(u32 domain, u8 bus, u8 slot,
                                       int (*read32)(void *cookie, u64 offset, u32 *value),
                                       void (*release)(void *cookie), void *cookie);
int nv_rs_rmapi_node_gpu_runtime(struct pci_dev *pdev, struct nv_rs_gpu_owner *owner);
void nv_rs_rmapi_node_gpu_remove_by_bdf(u32 domain, u8 bus, u8 slot);
int nv_rs_rmapi_node_gpu_remove(struct pci_dev *pdev, bool *out_runtime_stopped);
struct nv_rs_client_vram_snapshot {
    u64 revision;
    u64 effective_total;
    u64 heap_total;
    u64 heap_free;
    u64 largest_free;
};
/* Reads saved counts only. Call with a pinned PCI owner and validate the same
 * ready runtime around the read. No wake, RM mutex, or cleanup on this path. */
int nv_rs_rmapi_read_client_vram(u32 minor, u64 pci_generation,
                                struct nv_rs_client_vram_snapshot *out);
u64 nv_rs_rmapi_bar1_sample_begin(const struct nv_rs_gpu_owner *owner);
/* A NULL value retires the ticket. A value of zero is a verified empty prefix. */
void nv_rs_rmapi_bar1_sample_update(u64 ticket, const u64 *verified_bytes);
int nv_rs_rmapi_read_bar1_static_bytes(const struct nv_rs_gpu_owner *owner, u64 *bytes);
void nv_rs_rmapi_node_release_power_slot(u32 gpu_id);
void nv_rs_rmapi_unmap_pci_dma(struct nv_rs_pci *pci);
#ifndef NV_RS_PCI_TEST_EDU
void nv_rs_rmapi_retire_pci_dma(struct nv_rs_pci *pci);
bool nv_rs_rmapi_defer_pci_dma_unmap(struct nv_rs_pci *pci);
#endif
bool nv_rs_rmapi_gp104_ce_config(u32 gpu_id, u32 *value);
enum nv_rs_bar1_op {
    NV_RS_BAR1_OP_QUIESCE_SUSPEND = 0,
    NV_RS_BAR1_OP_COMMIT_PM_SUSPEND = 1,
    NV_RS_BAR1_OP_RESTORE_SUSPEND = 2,
    NV_RS_BAR1_OP_REVOKE_LOST = 3,
    NV_RS_BAR1_OP_REVOKE_DYN = 4,
    NV_RS_BAR1_OP_QUIESCE_RUNTIME = 5,
    NV_RS_BAR1_OP_COMMIT_RUNTIME = 6,
    NV_RS_BAR1_OP_RESTORE_RUNTIME = 7,
};

int nv_rs_rmapi_revoke_runtime_userd(u32 gpu_id, bool pm_lost);
int nv_rs_rmapi_revoke_runtime_userd_bounded(u32 gpu_id, bool pm_lost, unsigned long deadline);
int nv_rs_rmapi_quiesce_runtime_bar1(u32 gpu_id);
int nv_rs_rmapi_quiesce_runtime_bar1_seq(u32 gpu_id, u64 *out_seq);
void nv_rs_rmapi_commit_pm_bar1_suspend(u32 gpu_id);
int nv_rs_rmapi_commit_pm_bar1_suspend_bounded(u32 gpu_id, unsigned long deadline);
u64 nv_rs_rmapi_commit_runtime_bar1(u32 gpu_id);
void nv_rs_rmapi_restore_bar1_suspend(u32 gpu_id);
u64 nv_rs_rmapi_pm_bar1_begin(u32 gpu_id, u64 *runtime_seq_out);
void nv_rs_rmapi_rollback_pm_bar1_bounded(u32 gpu_id, unsigned long deadline,
                                          bool restore_runtime, u64 expected_pm_gen,
                                          u64 expected_runtime_seq);
void nv_rs_rmapi_restore_runtime_bar1(u32 gpu_id);
u64 nv_rs_rmapi_runtime_bar1_seq(u32 gpu_id);
void nv_rs_rmapi_restore_runtime_bar1_seq(u32 gpu_id, u64 expected_seq);
void nv_rs_rmapi_rollback_runtime_bar1_seq(u32 gpu_id, u64 expected_seq);
void nv_rs_rmapi_block_pm_bar1_admission(u32 gpu_id);
void nv_rs_rmapi_runtime_userd_ready(u32 gpu_id, bool verified_pm_resume);
void nv_rs_rmapi_runtime_userd_ready_seq(u32 gpu_id, u64 expected_seq);
u64 nv_rs_rmapi_pm_bar1_gen(u32 gpu_id);
bool nv_rs_rmapi_runtime_userd_ready_pm_gen(u32 gpu_id, u64 expected_pm_gen);
void nv_rs_rmapi_schedule_revoke_lost(u32 gpu_id);
void nv_rs_rmapi_dyn_bar1_ready(u32 gpu_id, u64 static_end);
void nv_rs_rmapi_bar1_static_ready(u32 gpu_id, u64 static_end);
void nv_rs_rmapi_dyn_bar1_cancel_quiesce(u32 gpu_id);
void nv_rs_rmapi_dyn_bar1_cancel_quiesce_seq(u32 gpu_id, u64 expected_seq);
void nv_rs_rmapi_revoke_native_dmabufs(u32 gpu_id, bool revoke_static);
bool nv_rs_rmapi_dyn_bar1_is_live(u32 gpu_id);
bool nv_rs_rmapi_pm_lost_latched(u32 gpu_id);
bool nv_rs_rmapi_pdev_bar1_static_limit(struct pci_dev *pdev, u64 *limit_out);
void nv_rs_rmapi_drop_revoked_dmabuf_pins(u32 gpu_id);
struct device *nv_rs_rmapi_gpu_device_get(u32 gpu_id);
void nv_rs_rmapi_file_post(u64 owner);
u64 nv_rs_rmapi_semsurf_event_reserve(u64 owner);
void nv_rs_rmapi_semsurf_event_release(u64 reservation);
void nv_rs_rmapi_semsurf_event_post(u64 reservation, u32 handle, u64 serial, u32 status);
void nv_rs_rmapi_semsurf_event_purge(u64 owner, u64 serial);
bool nv_rs_rmapi_file_post_data(u64 owner, u32 h_object, u32 notify_index, u32 info32, u16 info16);
unsigned int nv_rs_rmapi_gpu_dma_bits(u32 gpu_id);
void nv_rs_rmapi_gpu_negotiate_dma(u32 gpu_id, unsigned int bits);
void nv_rs_rmapi_gpu_ensure_default_dma(u32 gpu_id);
/* Whether the device sits behind a translating IOMMU domain, which allocates DMA addresses under its mask. */
bool nv_rs_dev_has_translating_iommu(struct device *dev);
bool nv_rs_rmapi_gpu_is_suspend_dma_revoked(u32 gpu_id);
#ifndef NV_RS_PCI_TEST_EDU
void nv_rs_rmapi_engine_events_later(void);
u64 nv_rs_rmapi_pgraph_rc_reserve_slot(u32 gpu_id, bool mark_poll_retry);
void nv_rs_rmapi_pgraph_rc_release_slots(u32 gpu_id, u64 reservation_epoch, u32 slots);
void nv_rs_rmapi_pgraph_rc_request_poll(u32 gpu_id);
void nv_rs_rmapi_pgraph_rc_request_poll_delayed(u32 gpu_id, u32 delay_ms);
void nv_rs_rmapi_schedule_pgraph_rc_fault(u32 gpu_id, u64 runtime_gen, u64 inst_ptr,
                                          u32 xid_code, u32 ex_mask, u32 detail, u32 warp_esr,
                                          u64 restarts, u64 reservation_epoch);
void nv_rs_rmapi_purge_pgraph_rc_gpu(u32 gpu_id);
void nv_rs_rmapi_cancel_pgraph_rc_faults_for_inst(u32 gpu_id, u64 inst_ptr);
#else
static inline void nv_rs_rmapi_engine_events_later(void) {}
#endif
void nv_rs_rmapi_update_power_telemetry(u32 gpu_id, u8 idle_mode, u64 transitions,
                                        u64 idle_secs, u32 power_cap_mw);
void nv_rs_rmapi_set_power_cap_mw(u32 gpu_id, u32 power_cap_mw);
void nv_rs_rmapi_set_laptop_tgp_status(u32 gpu_id, u8 state, u32 applied_mw, u32 last_status,
                                       u32 gen, u32 target_mw, u32 failclosed_epoch,
                                       bool rollback_owned);
void nv_rs_rmapi_set_tensor_fp32_rate(u32 gpu_id, u8 rate);
void nv_rs_rmapi_set_gcx_support(u32 gpu_id, bool gc6, bool gcoff);
void nv_rs_rmapi_set_rtd3_enabled(u32 gpu_id, bool enabled);
void nv_rs_rmapi_hwmon_registered(u32 gpu_id);
u32 nv_rs_rmapi_handle_rc_fault(u32 gpu_id, u64 inst_ptr, u64 fault_va, u32 xid_code);
void nv_rs_gv100_irq_diag_log(u32 gpu_id, u32 kind, u32 a, u32 b, u32 c, u32 d);
u64 nv_rs_rmapi_os_ctl_fd_owner(s32 descriptor);
u64 nv_rs_rmapi_os_file_owner(struct file *filp);
u32 nv_rs_rmapi_os_ns_pid(u32 pid);
bool nv_rs_rmapi_os_in_init_pid_ns(void);
u64 nv_rs_rmapi_os_get_pid(u32 pid);
void nv_rs_rmapi_os_put_pid(u64 handle);
u32 nv_rs_rmapi_os_pid_ns_nr(u64 handle);
u32 nv_rs_rmapi_os_acquire_cap(u32 expected_minor, s32 fd, u64 *token_out);
void nv_rs_rmapi_os_release_cap(u64 token);
/* external_client: the open counts as an external kernel client (nvidia_dev_get without reset_aware). */
int nv_rs_rmapi_kernel_open_gpu(u32 gpu_id, bool external_client);
void nv_rs_rmapi_kernel_close_gpu(u32 gpu_id, bool external_client);
void nv_rs_rmapi_kernel_open_lendable(u32 gpu_id, bool lendable);
void nv_rs_rmapi_pause_user_mappings(u32 gpu_id, bool pause);
void nv_rs_rmapi_fail_user_mappings(u32 gpu_id);
int nv_rs_modeset_rearm_vblank_intr(u32 gpu_id, u32 head);

/* gtt_evict is in effect: video memory may move to system memory. */
bool nv_rs_rmapi_gtt_evict_enabled(void);
bool nv_rs_rmapi_lock_park_enabled(void);
/* gtt_evict_mapped is in effect: mapped video memory may move to system memory. */
bool nv_rs_rmapi_evict_mapped_enabled(void);
size_t nv_rs_rmapi_detect_caller_lib_version(char *out, size_t out_cap);

#endif
