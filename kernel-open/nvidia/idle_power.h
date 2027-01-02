// SPDX-License-Identifier: LicenseRef-MITNC-1.1
/* Idle sleep: a GPU that programs hold open but do not use is saved to system memory and powered off, and any use of it
 * brings it back (rtd3_idle=1, stock divergence SD-83).
 *
 * The opens of a GPU keep it awake with one runtime PM reference each. While it is idle these are given back
 * (nv_rs_pci_pm_lend), so the PM core may suspend it. What needs the GPU for a moment takes a reference of its own
 * around that: every ioctl and release (nv_rs_idle_get_all) and every KMS operation (nv_rs_idle_get). An access to a BAR
 * mapping of a program faults and asks for the GPU (nv_rs_idle_fault). */
#ifndef NV_RS_IDLE_POWER_H
#define NV_RS_IDLE_POWER_H
#include <linux/errno.h>
#include <linux/types.h>

struct pci_dev;
struct nv_rs_gpu_owner;

/* nv_rs_core::gpu::rtd3_pm::idle_blocker */
#define NV_RS_IDLE_BLOCK_UVM (1u << 0)
#define NV_RS_IDLE_BLOCK_DMABUF (1u << 1)
#define NV_RS_IDLE_BLOCK_DISPLAY (1u << 2)
#define NV_RS_IDLE_BLOCK_KMS_BAR1 (1u << 3)
#define NV_RS_IDLE_BLOCK_UNSUPPORTED (1u << 4)
#define NV_RS_IDLE_BLOCK_VRAM (1u << 5)
#define NV_RS_IDLE_BLOCK_ENGINE (1u << 6)
#define NV_RS_IDLE_BLOCK_PM_HELD (1u << 7)
#define NV_RS_IDLE_BLOCK_ANOTHER_SLEEPS (1u << 8)

struct nv_rs_idle_status {
    bool asleep;
    bool used;    /* between the last two looks */
    u32 blockers; /* at the last look */
    u64 sleeps;
};

/* stock divergence SD-5223: without the GPL-only runtime PM functions of the kernel there is no idle sleep. */
#if defined(CONFIG_PM) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME))
/* From probe and remove. Disarm with the GPU awake and a runtime PM reference held; no idle sleep starts after it. */
int nv_rs_idle_arm(struct pci_dev *pdev, struct nv_rs_gpu_owner *owner, u32 gpu_id);
void nv_rs_idle_disarm(struct pci_dev *pdev);
bool nv_rs_idle_status(u32 gpu_id, struct nv_rs_idle_status *out); /* false: not armed */
bool nv_rs_idle_armed(u32 gpu_id);
bool nv_rs_idle_maps_by_fault(u32 gpu_id); /* a new mapping gets no page before its first fault */

/* Wakes every armed GPU and keeps it awake until the put, because a call may reach any of them. Returns what to pass to
 * the put. May sleep; no lock of the driver may be held. */
u32 nv_rs_idle_get_all(void);
void nv_rs_idle_put_all(u32 taken);
/* nv_rs_idle_get_all() for a call of a program: -EIO, and nothing to put, while a GPU is not back from an idle sleep. A
 * release uses nv_rs_idle_get_all(): it has to go on. */
int nv_rs_idle_enter(u32 *taken);
int nv_rs_idle_enter_gpu(u32 gpu_id, u32 *taken); /* the same for a KMS operation, which is no use */
/* The same for one GPU, from the KMS module. Does not count as use: a connector poll must not keep the GPU awake. */
u32 nv_rs_idle_get(u32 gpu_id);
/* A fault on a mapping that a pause took away. Does not sleep. */
void nv_rs_idle_fault(u32 gpu_id);
/* The KMS module's part of the blockers; NULL before it unloads. */
void nv_rs_idle_register_kms_blockers(u32 (*fn)(u32 gpu_id));

/* Before a system sleep (true) and after it: the armed GPUs are awake meanwhile. */
void nv_rs_idle_system_sleep(bool begin);

/* For the runtime PM callbacks of pci_driver.c: whether this suspend is an idle sleep, and that the GPU is back. */
bool nv_rs_idle_is_sleep(struct pci_dev *pdev);
/* Around the restart worker's look at a GPU and its restart of it: no idle attempt runs meanwhile. */
void nv_rs_idle_restart_lock(void);
void nv_rs_idle_restart_unlock(void);
bool nv_rs_idle_restart_wanted(struct pci_dev *pdev); /* false: an idle sleep that lost nothing, which the worker leaves */
void nv_rs_idle_restart_due(struct pci_dev *pdev); /* its state is lost: the restart worker has to restart it */
bool nv_rs_idle_was_taken(struct pci_dev *pdev);
void nv_rs_idle_entered(struct pci_dev *pdev); /* the GPU is saved and off */
/* The GPU has power again. `back`: with its state, or restarted without it; else a restart calls this again. */
void nv_rs_idle_resumed(struct pci_dev *pdev, bool back);
void nv_rs_idle_restarted(struct pci_dev *pdev, bool back); /* a restart was tried; `back`: it runs */
unsigned int nv_rs_idle_wake_failed(struct pci_dev *pdev); /* how often in a row, with this one */

/* In pci_driver.c: tears down and restarts a GPU whose programs cannot go on, from a worker. */
void nv_rs_pm_restart_soon(void);
#else
static inline int nv_rs_idle_arm(struct pci_dev *pdev, struct nv_rs_gpu_owner *owner, u32 gpu_id) { (void)pdev; (void)owner; (void)gpu_id; return -EOPNOTSUPP; }
static inline void nv_rs_idle_disarm(struct pci_dev *pdev) { (void)pdev; }
static inline bool nv_rs_idle_status(u32 gpu_id, struct nv_rs_idle_status *out) { (void)gpu_id; (void)out; return false; }
static inline bool nv_rs_idle_armed(u32 gpu_id) { (void)gpu_id; return false; }
static inline bool nv_rs_idle_maps_by_fault(u32 gpu_id) { (void)gpu_id; return false; }
static inline u32 nv_rs_idle_get_all(void) { return 0; }
static inline int nv_rs_idle_enter(u32 *taken) { *taken = 0; return 0; }
static inline int nv_rs_idle_enter_gpu(u32 gpu_id, u32 *taken) { (void)gpu_id; *taken = 0; return 0; }
static inline void nv_rs_idle_put_all(u32 taken) { (void)taken; }
static inline u32 nv_rs_idle_get(u32 gpu_id) { (void)gpu_id; return 0; }
static inline void nv_rs_idle_fault(u32 gpu_id) { (void)gpu_id; }
static inline void nv_rs_idle_register_kms_blockers(u32 (*fn)(u32 gpu_id)) { (void)fn; }
static inline void nv_rs_idle_system_sleep(bool begin) { (void)begin; }
static inline void nv_rs_idle_restarted(struct pci_dev *pdev, bool back) { (void)pdev; (void)back; }
static inline void nv_rs_idle_restart_lock(void) { }
static inline void nv_rs_idle_restart_unlock(void) { }
static inline bool nv_rs_idle_restart_wanted(struct pci_dev *pdev) { (void)pdev; return true; }
static inline void nv_rs_idle_restart_due(struct pci_dev *pdev) { (void)pdev; }
#endif
#endif
