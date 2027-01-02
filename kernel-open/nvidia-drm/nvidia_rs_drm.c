// SPDX-License-Identifier: LicenseRef-MITNC-1.1
/*
 * Clean-room standalone Linux DRM Atomic KMS / GEM / PRIME / Syncobj / Explicit Sync
 * driver for nvdriver/nvdriver (nvidia_rs_drm.ko).
 *
 * Pairs directly with standalone `nvidia_rs_modeset.ko` (zero stock companion
 * modules required) and implements the complete NVIDIA 580.178.04
 * `nvidia-drm-ioctl.h` UAPI (all 24 DRM_IOCTL_NVIDIA_* ioctls, exact command
 * numbers 0x00..0x18 and exact struct layouts) plus the 620.73.04 explicit-sync
 * ioctls 0x1d and 0x1e, multi-GPU PCI binding, Mesa GBM auto-discovery (`compat_drm_name=1` -> `"nvidia-drm"`), Atomic KMS (CRTCs,
 * Planes with NVIDIA BlockLinear 2D modifiers, Encoders, Connectors + live EDID,
 * Framebuffers, Dumb Buffers, Vblank), PRIME DMA-BUF import/export, SEMSURF
 * `dma_fence`/`sync_file` explicit sync, and boot `simpledrm`/`efifb` handoff.
 */
#include <linux/atomic.h>
#include <linux/capability.h>
#include <linux/completion.h>
#include <linux/delay.h>
#include <linux/dma-buf.h>
#include <linux/dma-fence.h>
#include <linux/dma-fence-chain.h>
#include <linux/dma-mapping.h>
#include <linux/dma-resv.h>
#include <linux/fdtable.h>
#include <linux/file.h>
#ifdef NV_RS_HAVE_LINUX_IOSYS_MAP_H
#include <linux/iosys-map.h>
#endif
#include <linux/kref.h>
#include <linux/limits.h>
#include <linux/list.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/overflow.h>
#include <linux/pci.h>
#include <linux/platform_device.h>
#include <linux/refcount.h>
#include <linux/sched/mm.h>
#include <linux/sched/signal.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/srcu.h>
#include <linux/sync_file.h>
#include <linux/timer.h>
#include <linux/uaccess.h>
#include <linux/version.h>
#include <linux/vmalloc.h>

#if defined(__KERNEL__) && defined(KBUILD_MODNAME)
#include "../nvidia/nv_rs_wq.h"
#include "../nvidia/nv_rs_dma.h"

#define dma_map_sgtable(dev, sgt, dir, attrs) nv_rs_dma_map_sgt(dev, sgt, dir, attrs)
#ifdef CONFIG_X86
/* stock divergence SD-5246: keep WC in module builds (pgprot_writecombine is GPL-only); cachemode2protval must be usable from a module. */
#undef pgprot_writecombine
#define pgprot_writecombine(prot) \
	__pgprot((pgprot_val(prot) & ~_PAGE_CACHE_MASK) | cachemode2protval(_PAGE_CACHE_MODE_WC))
#endif
#endif

#ifdef NV_RS_HAVE_LINUX_APERTURE_H
#include <linux/aperture.h>
#elif defined(NV_RS_HAVE_DRM_APERTURE_H)
#include <drm/drm_aperture.h>
#endif

#include <drm/drm_atomic.h>
#include <drm/drm_atomic_helper.h>
#include <drm/drm_blend.h>
#include <drm/drm_connector.h>
#include <drm/drm_crtc.h>
#include <drm/drm_drv.h>
#include <drm/drm_edid.h>
#include <drm/drm_encoder.h>
#include <drm/drm_file.h>
#include <drm/drm_fourcc.h>
#include <drm/drm_framebuffer.h>
#include <drm/drm_gem.h>
#include <drm/drm_gem_atomic_helper.h>
#include <drm/drm_gem_framebuffer_helper.h>
#include <drm/drm_ioctl.h>
#include <drm/drm_mode_config.h>
#include <drm/drm_modeset_helper.h>
#include <drm/drm_plane.h>
#include <drm/drm_prime.h>
#include <drm/drm_probe_helper.h>
#include <drm/drm_syncobj.h>
#include <drm/drm_vblank.h>

#ifdef NV_RS_HAVE_DRM_CLIENTS_CLIENT_SETUP_H
#include <drm/clients/drm_client_setup.h>
#elif defined(NV_RS_HAVE_DRM_CLIENT_SETUP_H)
#include <drm/drm_client_setup.h>
#endif

#ifdef NV_RS_HAVE_DRM_FBDEV_TTM_H
#ifdef NV_RS_HAVE_DRM_CLIENTS_FBDEV_HELPER_H
#include <drm/clients/drm_fbdev_helper.h>
#else
#include <drm/drm_fb_helper.h>
#endif
#include <drm/drm_fbdev_ttm.h>
#elif defined(NV_RS_HAVE_DRM_FBDEV_GENERIC_H)
#include <drm/drm_fbdev_generic.h>
#endif

#include "../nvidia/dmabuf_p2p.h"
#include "../nvidia/nv_rs_wq.h"
#include "nv_rs_kms_abi.h"
#include "nv_rs_surface_valid.h"
#include "nv_rs_trace_emit.h"
#include "../nvidia/nv_rs_pci_id.h"

/*
 * RHEL_RELEASE_CODE/RHEL_RELEASE_VERSION only exist on RHEL-family kernels.
 * Wrapping the comparison in a macro keeps it usable in #if expressions on
 * every kernel: an undefined RHEL_RELEASE_VERSION(...) would otherwise be
 * parsed as a call and fail with "missing binary operator".
 */
#if defined(RHEL_RELEASE_CODE)
#define NV_RS_RHEL_RELEASE_GE(major, minor) \
    (RHEL_RELEASE_CODE >= RHEL_RELEASE_VERSION(major, minor))
#else
#define NV_RS_RHEL_RELEASE_GE(major, minor) 0
#endif

#ifdef NV_RS_HAVE_MODULE_IMPORT_NS_STR
MODULE_IMPORT_NS("DMA_BUF");
#elif LINUX_VERSION_CODE >= KERNEL_VERSION(5, 16, 0) || defined(RHEL_RELEASE_CODE)
MODULE_IMPORT_NS(DMA_BUF);
#endif

static bool modeset = true;
module_param(modeset, bool, 0444);
MODULE_PARM_DESC(modeset, "Enable atomic kernel modesetting (default 1)");

static bool fbdev;
module_param(fbdev, bool, 0444);
MODULE_PARM_DESC(fbdev, "Enable DRM fbdev console emulation & boot simpledrm/efifb handoff (default 0)");

static bool compat_drm_name = true;
module_param(compat_drm_name, bool, 0444);
MODULE_PARM_DESC(compat_drm_name,
		 "Report DRM driver name \"nvidia-drm\" for Mesa GBM/EGL auto-discovery (default 1; 0=\"nvidia-rs-drm\")");

/* =========================================================================
 * Exact 580.178.04 nvidia-drm-ioctl.h UAPI definitions (ALL 24 ioctls), plus two of 620.73.04
 * ========================================================================= */

#define DRM_NVIDIA_GET_CRTC_CRC32                   0x00
#define DRM_NVIDIA_GEM_IMPORT_NVKMS_MEMORY          0x01
#define DRM_NVIDIA_GEM_IMPORT_USERSPACE_MEMORY      0x02
#define DRM_NVIDIA_GET_DEV_INFO                     0x03
#define DRM_NVIDIA_FENCE_SUPPORTED                  0x04
#define DRM_NVIDIA_PRIME_FENCE_CONTEXT_CREATE       0x05
#define DRM_NVIDIA_GEM_PRIME_FENCE_ATTACH           0x06
#define DRM_NVIDIA_GET_CLIENT_CAPABILITY            0x08
#define DRM_NVIDIA_GEM_EXPORT_NVKMS_MEMORY          0x09
#define DRM_NVIDIA_GEM_MAP_OFFSET                   0x0a
#define DRM_NVIDIA_GEM_ALLOC_NVKMS_MEMORY           0x0b
#define DRM_NVIDIA_GET_CRTC_CRC32_V2                0x0c
#define DRM_NVIDIA_GEM_EXPORT_DMABUF_MEMORY         0x0d
#define DRM_NVIDIA_GEM_IDENTIFY_OBJECT              0x0e
#define DRM_NVIDIA_DMABUF_SUPPORTED                 0x0f
#define DRM_NVIDIA_GET_DPY_ID_FOR_CONNECTOR_ID      0x10
#define DRM_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID      0x11
#define DRM_NVIDIA_GRANT_PERMISSIONS                0x12
#define DRM_NVIDIA_REVOKE_PERMISSIONS               0x13
#define DRM_NVIDIA_SEMSURF_FENCE_CTX_CREATE         0x14
#define DRM_NVIDIA_SEMSURF_FENCE_CREATE             0x15
#define DRM_NVIDIA_SEMSURF_FENCE_WAIT               0x16
#define DRM_NVIDIA_SEMSURF_FENCE_ATTACH             0x17
#define DRM_NVIDIA_GET_DRM_FILE_UNIQUE_ID           0x18
/* 620.73.04 nv_drm_common_ioctl.h; its 0x19..0x1c (ROI CRCs) are not implemented. */
#define DRM_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT  0x1d
#define DRM_NVIDIA_SYNCOBJ_GET_SYNCFD               0x1e

#define NV_GEM_ALLOC_NO_SCANOUT                     (1U << 0)

struct drm_nvidia_gem_import_nvkms_memory_params {
	u64 mem_size;
	u64 nvkms_params_ptr;
	u64 nvkms_params_size;
	u32 handle;
	u32 __pad;
};

struct drm_nvidia_gem_import_userspace_memory_params {
	u64 size;
	u64 address;
	u32 handle;
};

struct drm_nvidia_get_dev_info_params {
	u32 gpu_id;
	u32 mig_device;
	u32 primary_index;
	u32 supports_alloc;
	u32 generic_page_kind;
	u32 page_kind_generation;
	u32 sector_layout;
	u32 supports_sync_fd;
	u32 supports_semsurf;
};

struct drm_nvidia_prime_fence_context_create_params {
	u32 handle;
	u32 index;
	u64 size;
	u64 import_mem_nvkms_params_ptr;
	u64 import_mem_nvkms_params_size;
	u64 event_nvkms_params_ptr;
	u64 event_nvkms_params_size;
};

struct drm_nvidia_gem_prime_fence_attach_params {
	u32 handle;
	u32 fence_context_handle;
	u32 sem_thresh;
	u32 __pad;
};

struct drm_nvidia_get_client_capability_params {
	u64 capability;
	u64 value;
};

struct drm_nvidia_crtc_crc32 {
	u32 value;
	u8  supported;
	u8  __pad0;
	u16 __pad1;
};

struct drm_nvidia_crtc_crc32_v2_out {
	struct drm_nvidia_crtc_crc32 compositorCrc32;
	struct drm_nvidia_crtc_crc32 rasterGeneratorCrc32;
	struct drm_nvidia_crtc_crc32 outputCrc32;
};

struct drm_nvidia_get_crtc_crc32_v2_params {
	u32 crtc_id;
	struct drm_nvidia_crtc_crc32_v2_out crc32;
};

struct drm_nvidia_get_crtc_crc32_params {
	u32 crtc_id;
	u32 crc32;
};

struct drm_nvidia_gem_export_nvkms_memory_params {
	u32 handle;
	u32 __pad;
	u64 nvkms_params_ptr;
	u64 nvkms_params_size;
};

struct drm_nvidia_gem_map_offset_params {
	u32 handle;
	u32 __pad;
	u64 offset;
};

struct drm_nvidia_gem_alloc_nvkms_memory_params {
	u32 handle;
	u8  block_linear;
	u8  compressible;
	u16 __pad0;
	u64 memory_size;
	u32 flags;
	u32 __pad1;
};

struct drm_nvidia_gem_export_dmabuf_memory_params {
	u32 handle;
	u32 __pad;
	u64 nvkms_params_ptr;
	u64 nvkms_params_size;
};

enum drm_nvidia_gem_object_type {
	NV_GEM_OBJECT_NVKMS      = 0,
	NV_GEM_OBJECT_DMABUF     = 1,
	NV_GEM_OBJECT_USERMEMORY = 2,
	NV_GEM_OBJECT_UNKNOWN    = 0x7fffffff,
};

struct drm_nvidia_gem_identify_object_params {
	u32 handle;
	u32 object_type;
};

struct drm_nvidia_get_dpy_id_for_connector_id_params {
	u32 connectorId;
	u32 dpyId;
};

struct drm_nvidia_get_connector_id_for_dpy_id_params {
	u32 dpyId;
	u32 connectorId;
};

struct drm_nvidia_grant_permissions_params {
	s32 fd;
	u32 dpyId;
	u32 type;
};

struct drm_nvidia_revoke_permissions_params {
	u32 dpyId;
	u32 type;
};

struct drm_nvidia_semsurf_fence_ctx_create_params {
	u64 index;
	u64 nvkms_params_ptr;
	u64 nvkms_params_size;
	u32 handle;
	u32 __pad;
};

struct drm_nvidia_semsurf_fence_create_params {
	u32 fence_context_handle;
	u32 timeout_value_ms;
	u64 wait_value;
	s32 fd;
	u32 __pad;
};

struct drm_nvidia_semsurf_fence_wait_params {
	u32 fence_context_handle;
	s32 fd;
	u64 pre_wait_value;
	u64 post_wait_value;
};

struct drm_nvidia_semsurf_fence_attach_params {
	u32 handle;
	u32 fence_context_handle;
	u32 timeout_value_ms;
	u32 shared;
	u64 wait_value;
};

struct drm_nvidia_get_drm_file_unique_id_params {
	u64 id;
};

struct drm_nvidia_semsurf_export_to_syncobj_point_params {
	u32 fence_context_handle;
	u32 syncobj_handle;
	u64 wait_value;
	u64 syncobj_point;
};

struct drm_nvidia_syncobj_get_syncfd_params {
	u32 syncobj_handle;
	s32 fd;
	u64 syncobj_point;
};

#define DRM_IOCTL_NVIDIA_GET_CRTC_CRC32 \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_CRTC_CRC32, \
		 struct drm_nvidia_get_crtc_crc32_params)
#define DRM_IOCTL_NVIDIA_GEM_IMPORT_NVKMS_MEMORY \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_IMPORT_NVKMS_MEMORY, \
		 struct drm_nvidia_gem_import_nvkms_memory_params)
#define DRM_IOCTL_NVIDIA_GEM_IMPORT_USERSPACE_MEMORY \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_IMPORT_USERSPACE_MEMORY, \
		 struct drm_nvidia_gem_import_userspace_memory_params)
#define DRM_IOCTL_NVIDIA_GET_DEV_INFO \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_DEV_INFO, \
		 struct drm_nvidia_get_dev_info_params)
#define DRM_IOCTL_NVIDIA_FENCE_SUPPORTED \
	DRM_IO(DRM_COMMAND_BASE + DRM_NVIDIA_FENCE_SUPPORTED)
#define DRM_IOCTL_NVIDIA_PRIME_FENCE_CONTEXT_CREATE \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_PRIME_FENCE_CONTEXT_CREATE, \
		 struct drm_nvidia_prime_fence_context_create_params)
#define DRM_IOCTL_NVIDIA_GEM_PRIME_FENCE_ATTACH \
	DRM_IOW(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_PRIME_FENCE_ATTACH, \
		struct drm_nvidia_gem_prime_fence_attach_params)
#define DRM_IOCTL_NVIDIA_GET_CLIENT_CAPABILITY \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_CLIENT_CAPABILITY, \
		 struct drm_nvidia_get_client_capability_params)
#define DRM_IOCTL_NVIDIA_GEM_EXPORT_NVKMS_MEMORY \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_EXPORT_NVKMS_MEMORY, \
		 struct drm_nvidia_gem_export_nvkms_memory_params)
#define DRM_IOCTL_NVIDIA_GEM_MAP_OFFSET \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_MAP_OFFSET, \
		 struct drm_nvidia_gem_map_offset_params)
#define DRM_IOCTL_NVIDIA_GEM_ALLOC_NVKMS_MEMORY \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_ALLOC_NVKMS_MEMORY, \
		 struct drm_nvidia_gem_alloc_nvkms_memory_params)
#define DRM_IOCTL_NVIDIA_GET_CRTC_CRC32_V2 \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_CRTC_CRC32_V2, \
		 struct drm_nvidia_get_crtc_crc32_v2_params)
#define DRM_IOCTL_NVIDIA_GEM_EXPORT_DMABUF_MEMORY \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_EXPORT_DMABUF_MEMORY, \
		 struct drm_nvidia_gem_export_dmabuf_memory_params)
#define DRM_IOCTL_NVIDIA_GEM_IDENTIFY_OBJECT \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_IDENTIFY_OBJECT, \
		 struct drm_nvidia_gem_identify_object_params)
#define DRM_IOCTL_NVIDIA_DMABUF_SUPPORTED \
	DRM_IO(DRM_COMMAND_BASE + DRM_NVIDIA_DMABUF_SUPPORTED)
#define DRM_IOCTL_NVIDIA_GET_DPY_ID_FOR_CONNECTOR_ID \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_DPY_ID_FOR_CONNECTOR_ID, \
		 struct drm_nvidia_get_dpy_id_for_connector_id_params)
#define DRM_IOCTL_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID, \
		 struct drm_nvidia_get_connector_id_for_dpy_id_params)
#define DRM_IOCTL_NVIDIA_GRANT_PERMISSIONS \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GRANT_PERMISSIONS, \
		 struct drm_nvidia_grant_permissions_params)
#define DRM_IOCTL_NVIDIA_REVOKE_PERMISSIONS \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_REVOKE_PERMISSIONS, \
		 struct drm_nvidia_revoke_permissions_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_FENCE_CTX_CREATE \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_SEMSURF_FENCE_CTX_CREATE, \
		 struct drm_nvidia_semsurf_fence_ctx_create_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_FENCE_CREATE \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_SEMSURF_FENCE_CREATE, \
		 struct drm_nvidia_semsurf_fence_create_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_FENCE_WAIT \
	DRM_IOW(DRM_COMMAND_BASE + DRM_NVIDIA_SEMSURF_FENCE_WAIT, \
		struct drm_nvidia_semsurf_fence_wait_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_FENCE_ATTACH \
	DRM_IOW(DRM_COMMAND_BASE + DRM_NVIDIA_SEMSURF_FENCE_ATTACH, \
		struct drm_nvidia_semsurf_fence_attach_params)
#define DRM_IOCTL_NVIDIA_GET_DRM_FILE_UNIQUE_ID \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_DRM_FILE_UNIQUE_ID, \
		 struct drm_nvidia_get_drm_file_unique_id_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT \
	DRM_IOW(DRM_COMMAND_BASE + DRM_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT, \
		struct drm_nvidia_semsurf_export_to_syncobj_point_params)
#define DRM_IOCTL_NVIDIA_SYNCOBJ_GET_SYNCFD \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_SYNCOBJ_GET_SYNCFD, \
		 struct drm_nvidia_syncobj_get_syncfd_params)

/* =========================================================================
 * Internal Driver Data Structures
 * ========================================================================= */

static struct nv_rs_kms_ops nv_kms;
static DEFINE_MUTEX(nv_rs_drm_list_lock);
static DEFINE_MUTEX(nv_rs_drm_reg_lock);
static bool nv_rs_drm_exiting;
static LIST_HEAD(nv_rs_drm_devices);
static atomic64_t nv_rs_drm_file_id_gen = ATOMIC64_INIT(1);

struct nv_rs_drm_file_priv {
	u64 unique_id;
};

struct nv_rs_drm_crtc {
	struct drm_crtc base;
	u32 head;
	struct mutex cursor_lock;
	u32 hw_cursor_fb_id;
};

struct nv_rs_conn_eld_state {
	bool valid;
	bool has_audio;
	u32 dpy_id;
	u64 seq;
	u8 raw[NV_RS_KMS_ELD_MAX_BYTES];
};

struct nv_rs_drm_crtc_state {
	struct drm_crtc_state base;
	/* Route snapshot captured during atomic_check so nonblocking flushes
	 * always program the route that check validated, while keeping any
	 * sibling detected afterward pending for a later modeset. */
	bool has_route_snapshot;
	bool promote_pending_route;
	u32 route_conn_idx;
	struct nv_rs_kms_connector_info route_info;
	struct nv_rs_conn_eld_state route_eld;
};

struct nv_rs_drm_connector {
	struct drm_connector base;
	struct drm_encoder encoder;
	/* Protects info, pending_info, has_pending_route, and cached ELD state
	 * between detect()/get_modes() and nonblocking atomic_flush() workers
	 * (which hold no modeset locks). */
	spinlock_t route_lock;
	struct nv_rs_kms_connector_info info;
	/* DP++ physical ports advertise two logical display IDs (DP and TMDS)
	 * sharing one physical connector. Keep primary_dpy_id (DP preferred) and
	 * partner_dpy_id (0 if standalone) so detect() switches when a passive
	 * DP++ adapter connects on the sibling display ID. */
	u32 primary_dpy_id;
	u32 partner_dpy_id;
	/* Latest probed sibling when detect() sees a DP++ partner change; kept
	 * separate from `info` so ordinary page flips keep the programmed route
	 * until an atomic modeset promotes it. */
	struct nv_rs_kms_connector_info pending_info;
	bool has_pending_route;
	/* Per-route ELD/audio caches keyed by dpy_id so probing a pending DP++
	 * sibling cannot leak its EDID/ELD into flips for the active route. */
	u64 eld_seq;
	struct nv_rs_conn_eld_state route_eld;
	struct nv_rs_conn_eld_state pending_eld;
#ifndef NV_RS_HAVE_DRM_DISPLAY_INFO_HAS_AUDIO
	bool edid_has_audio;
#endif
};

struct nv_rs_drm_device {
	struct list_head link;
	struct drm_device *dev;
	struct pci_dev *pdev;
	struct platform_device *plat_dev;
	struct nv_rs_kms_device *kms_dev;
	struct nv_rs_kms_gpu_caps caps;
	u32 gpu_id;
	u32 num_heads;
	u32 num_connectors;
	bool mode_config_inited;
	bool is_placeholder;
	bool removing;
	/* GEM objects of this device (nv_rs_gem_track), so the GPU's removal can take each off its KMS memory. */
	struct mutex gem_lock;
	struct list_head gem_list;
	/* Completed once the removal has taken every GEM object off its KMS memory (nv_rs_drm_detach_kms). */
	struct completion kms_detached;
	/* Semaphore-surface fences of this device taken off nv_rs_active_fences whose RM waiter is still being cancelled
	 * (nv_rs_semsurf_cancel_hold), under nv_rs_active_fences_lock; the removal waits for none to be left. */
	unsigned int semsurf_cancels;
	wait_queue_head_t semsurf_cancels_wq;
	struct mutex master_lock;
	struct drm_file *active_master_file;
	struct file *active_master_filp;
	atomic_t master_pid;
	atomic64_t master_start_time;
	u64 modifiers[8];
	struct nv_rs_drm_crtc crtcs[NV_RS_KMS_MAX_HEADS];
	struct drm_plane primary_planes[NV_RS_KMS_MAX_HEADS];
	struct drm_plane cursor_planes[NV_RS_KMS_MAX_HEADS];
	struct nv_rs_drm_connector connectors[NV_RS_KMS_MAX_CONNECTORS];
};

enum nv_rs_gem_kind {
	NV_RS_GEM_NVKMS           = 0,
	NV_RS_GEM_DMABUF          = 1,
	NV_RS_GEM_USERMEMORY      = 2,
	NV_RS_GEM_FENCE_CTX       = 3,
	NV_RS_GEM_PRIME_FENCE_CTX = 4,
};

struct nv_rs_gem_zap_work;

struct nv_rs_gem_object {
	struct drm_gem_object base;
	struct nv_rs_drm_device *nv_dev;
	enum nv_rs_gem_kind kind;
	/* On nv_dev->gem_list while `tracked` (under nv_dev->gem_lock). */
	struct list_head dev_link;
	bool tracked;
	/* The GPU's removal disowned kms_mem (system memory): only its host backing is left, freed with the object. */
	bool kms_disowned;
	/* NVKMS memory backing */
	struct nv_rs_kms_memory *kms_mem;
	struct nv_rs_kms_bar1_revoker bar1_revoker;
	bool bar1_revoker_attached;
	/* Active bounded CPU zap work item (protected by nv_rs_gem_zap_lock). */
	struct nv_rs_gem_zap_work *pending_zap;
	void __iomem *prime_bar1_io;
	/* Never read or written: registers the BAR1 range as write-combined (nv_rs_gem_mmap). */
	void __iomem *bar1_wc;
	/* Revocable in-kernel fbdev client BAR1 vmap state (drm_fbdev_ttm vmap_local/vunmap_local) */
	bool is_fbdev_client;
	bool fbdev_vmap_revoked;
	unsigned int fbdev_vmap_active;
	void __iomem *fbdev_bar1_io;
	struct mutex fbdev_vmap_lock;
	/* Userptr backing */
	struct page **user_pages;
	unsigned long user_pages_count;
	struct mm_struct *pinned_mm;
	/* Imported DMA-BUF sg_table */
	struct sg_table *import_sgt;
	/* Single-segment DMA mapping for forced-sysmem in-kernel scanout (e.g. fbdev=1 on C9+) */
	struct sg_table *fbdev_sgt;
	/* Fence context backing (SEMSURF / PRIME fence ctx) */
	struct nv_rs_kms_semsurf *semsurf;
	u64 fence_ctx_id;
	u64 fence_sem_index;
	spinlock_t fence_signal_lock;
	struct list_head fence_signal_list;
	struct mutex fence_signal_mutex;
	struct mutex fence_ctx_lifecycle_lock;
	atomic_t fence_signal_err;
	unsigned int fence_ctx_open_handles;
	u64 fence_ctx_gen;
	bool fence_ctx_closing;
	/* Revoke-tracked vidmem DMA-BUF exports */
	spinlock_t vidmem_dmabuf_lock;
	struct list_head vidmem_dmabufs;
};

struct nv_rs_vidmem_dmabuf_entry {
	struct list_head link;
	struct list_head put_link;
	struct dma_buf *dmabuf;
	struct nv_rs_dmabuf_priv *priv;
	unsigned int deferred_puts;
	bool put_queued;
	bool bar1_revoked;
	u64 revoke_pass;
	u64 restore_pass;
};

struct nv_rs_semsurf_fence {
	struct dma_fence base;
	spinlock_t lock;
	struct list_head active_link;
	struct nv_rs_gem_object *ctx_gem;
	struct nv_rs_kms_semsurf *semsurf;
	struct nv_rs_kms_semsurf_waiter *waiter;
	struct delayed_work timeout_work;
	struct work_struct release_work;
	u64 ctx_gen;
	u64 wait_value;
	u64 sem_index;
	u32 timeout_ms;
	u32 prime_thresh;
	unsigned long prime_deadline;
	bool done;
	bool timeout_armed;
};

static struct workqueue_struct *nv_rs_fence_wq;
static DEFINE_SPINLOCK(nv_rs_active_fences_lock);
static LIST_HEAD(nv_rs_active_fences);
static DEFINE_SPINLOCK(nv_rs_pending_waits_lock);
static LIST_HEAD(nv_rs_pending_waits);
static DECLARE_WAIT_QUEUE_HEAD(nv_rs_fbdev_vmap_wq);

struct nv_rs_semsurf_wait_cb {
	struct dma_fence_cb cb;
	struct list_head node;
	struct list_head pending_link;
#ifdef KBUILD_MODNAME
	struct delayed_work signal_work;
#else
	struct work_struct signal_work;
#endif
	struct completion handoff_done;
	struct dma_fence *in_fence;
	refcount_t refs;
	struct nv_rs_kms_semsurf *semsurf;
	struct nv_rs_gem_object *ctx_gem;
	u64 ctx_gen;
	u64 index;
	u64 pre_wait_value;
	u64 post_wait_value;
	bool fired;
	bool drop_only;
	unsigned int retry_us;
};

struct nv_rs_drm_fb {
	struct drm_framebuffer base;
	struct nv_rs_gem_object *nv_gem;
	bool has_modifier;
	bool has_unscannable_import;
};

static inline struct nv_rs_drm_device *to_nv_drm_dev(struct drm_device *dev)
{
	return (struct nv_rs_drm_device *)dev->dev_private;
}

static inline struct nv_rs_gem_object *to_nv_gem(struct drm_gem_object *obj)
{
	return container_of(obj, struct nv_rs_gem_object, base);
}

/*
 * The KMS device goes at the GPU's removal, not at the last DRM reference: stock nv_drm_remove() unloads its device
 * right away (open-gpu-kernel-modules 615.71.09 nvidia-drm-drv.c:2276-2285 -> nv_drm_dev_unload, :926-982, which ends
 * in nvKms->freeDevice). nv_rs_drm_detach_kms() clears nv_dev->kms_dev, waits for every section below, takes each GEM
 * object off its KMS memory and only then closes the device.
 *
 * An ioctl of this driver reads kms_dev inside drm_dev_enter(), which drm_dev_unplug() has already waited for. Every
 * other path that reads kms_dev, or the KMS memory of a GEM object, does so between nv_rs_kms_enter() and
 * nv_rs_kms_exit() and only while nv_rs_kms_enter() returned a device. A section may sleep and may run in atomic
 * context (enable_vblank).
 */
/* stock divergence SD-5246: non-GPL DRM fallbacks (SRCU/dma-buf/mmgrab/platform_device). */
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_SRCU)
DEFINE_STATIC_SRCU(nv_rs_kms_srcu);

static struct nv_rs_kms_device *nv_rs_kms_enter(struct nv_rs_drm_device *nv_dev, int *idx)
{
	*idx = srcu_read_lock(&nv_rs_kms_srcu);
	return READ_ONCE(nv_dev->kms_dev);
}

static void nv_rs_kms_exit(int idx)
{
	srcu_read_unlock(&nv_rs_kms_srcu, idx);
}

static void nv_rs_kms_synchronize(void)
{
	synchronize_srcu(&nv_rs_kms_srcu);
}
#else
static atomic_t nv_rs_kms_readers = ATOMIC_INIT(0);
static DECLARE_WAIT_QUEUE_HEAD(nv_rs_kms_zero_wq);

static struct nv_rs_kms_device *nv_rs_kms_enter(struct nv_rs_drm_device *nv_dev, int *idx)
{
	*idx = 0;
	atomic_inc(&nv_rs_kms_readers);
	smp_mb__after_atomic();
	return READ_ONCE(nv_dev->kms_dev);
}

static void nv_rs_kms_exit(int idx)
{
	(void)idx;
	if (atomic_dec_and_test(&nv_rs_kms_readers))
		wake_up_all(&nv_rs_kms_zero_wq);
}

static void nv_rs_kms_synchronize(void)
{
	smp_mb();
	wait_event(nv_rs_kms_zero_wq, atomic_read(&nv_rs_kms_readers) == 0);
}
#endif

/* Called right after drm_gem_object_init() succeeds, inside the section (or ioctl) that made the object. */
static void nv_rs_gem_track(struct nv_rs_gem_object *nv_gem)
{
	struct nv_rs_drm_device *nv_dev = nv_gem->nv_dev;

	mutex_lock(&nv_dev->gem_lock);
	list_add_tail(&nv_gem->dev_link, &nv_dev->gem_list);
	nv_gem->tracked = true;
	mutex_unlock(&nv_dev->gem_lock);
}

static inline struct nv_rs_drm_crtc *to_nv_crtc(struct drm_crtc *crtc)
{
	return container_of(crtc, struct nv_rs_drm_crtc, base);
}

static inline struct nv_rs_drm_crtc_state *
to_nv_crtc_state(struct drm_crtc_state *state)
{
	return container_of(state, struct nv_rs_drm_crtc_state, base);
}

static inline struct nv_rs_drm_connector *to_nv_conn(struct drm_connector *conn)
{
	return container_of(conn, struct nv_rs_drm_connector, base);
}

static inline struct nv_rs_drm_fb *to_nv_fb(struct drm_framebuffer *fb)
{
	return container_of(fb, struct nv_rs_drm_fb, base);
}

/* =========================================================================
 * Pixel Formats & NVIDIA BlockLinear 2D Modifiers
 * ========================================================================= */

static const u32 nv_rs_primary_formats[] = {
	DRM_FORMAT_XRGB8888,
	DRM_FORMAT_ARGB8888,
	DRM_FORMAT_XBGR8888,
	DRM_FORMAT_ABGR8888,
	DRM_FORMAT_ABGR2101010,
	DRM_FORMAT_XBGR2101010,
#ifdef DRM_FORMAT_ABGR16161616F
	DRM_FORMAT_ABGR16161616F,
#endif
#ifdef DRM_FORMAT_XBGR16161616F
	DRM_FORMAT_XBGR16161616F,
#endif
	DRM_FORMAT_RGB565,
};

static const u32 nv_rs_cursor_formats[] = {
	DRM_FORMAT_ARGB8888,
};

static void nv_rs_fill_modifiers(struct nv_rs_drm_device *nv_dev)
{
	int idx = 0;
#ifdef DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D
	u32 gob;
	u32 gen = nv_dev->caps.page_kind_generation;
	u32 kind = nv_dev->caps.generic_page_kind;
	u32 sector = nv_dev->caps.sector_layout;

	/* Match stock nvidia-drm-drv.c:779-788 descending GOB height order (5..0).
	 * Do not advertise block-linear modifiers when generic_page_kind is 0
	 * (pitch-only / virtual / uninitialized caps). */
	if (kind != 0U) {
		for (gob = 0; gob <= 5 && idx < 6; gob++) {
			nv_dev->modifiers[idx++] =
				DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D(0, sector, gen, kind, 5U - gob);
		}
	}
#endif
	nv_dev->modifiers[idx++] = DRM_FORMAT_MOD_LINEAR;
	nv_dev->modifiers[idx] = DRM_FORMAT_MOD_INVALID;
}

/* =========================================================================
 * GEM / PRIME / DMA-BUF / mmap Operations
 * ========================================================================= */

/* Zaps every user mapping of the object; the next access faults again (nv_rs_gem_vm_ops, nv_rs_gem_bar1_vm_ops). */
static void nv_rs_gem_zap_mappings(struct drm_gem_object *obj)
{
	if (!obj->dev || !obj->dev->anon_inode || !obj->dev->anon_inode->i_mapping)
		return;
	unmap_mapping_range(obj->dev->anon_inode->i_mapping,
			    (loff_t)drm_vma_node_start(&obj->vma_node) << PAGE_SHIFT,
			    obj->size, 1);
}

static bool nv_rs_drm_mutex_lock_until(struct mutex *lock, bool has_deadline,
				       unsigned long deadline);

/* Ends the write-combined registration of the object's BAR1 range (nv_rs_gem_mmap). */
static int nv_rs_gem_unmap_bar1_wc_until(struct nv_rs_gem_object *nv_gem,
					 bool has_deadline, unsigned long deadline)
{
	struct nv_rs_kms_memory *mem = nv_gem->kms_mem;
	void __iomem *io;

	if (!mem)
		return 0;
	if (!nv_rs_drm_mutex_lock_until(&mem->bar1_lock, has_deadline, deadline))
		return -EBUSY;
	io = nv_gem->bar1_wc;
	nv_gem->bar1_wc = NULL;
	mutex_unlock(&mem->bar1_lock);
	if (io)
		iounmap(io);
	return 0;
}

/* Vidmem may have no BAR1 address until the CPU maps it (kms_map_bar1 in nvidia_rs_modeset).
 * The mapping stays until free (stock divergence SD-1964). The caller may already be inside
 * a KMS section; a nested srcu_read_lock is valid. */
static int nv_rs_kms_mem_bar1(struct nv_rs_drm_device *nv_dev, struct nv_rs_kms_memory *mem)
{
	struct nv_rs_kms_device *kms;
	int idx;
	int rc;

	if (!nv_dev || !mem)
		return -ENODEV;
	kms = nv_rs_kms_enter(nv_dev, &idx);
	if (!kms || !nv_kms.map_bar1) {
		nv_rs_kms_exit(idx);
		return -ENODEV;
	}
	rc = nv_kms.map_bar1(kms, mem);
	nv_rs_kms_exit(idx);
	return rc;
}

/* silent-ok: unbounded (has_deadline=false) unmap cannot return -EBUSY */
static void nv_rs_gem_unmap_bar1_wc(struct nv_rs_gem_object *nv_gem)
{
	(void)nv_rs_gem_unmap_bar1_wc_until(nv_gem, false, 0);
}

/* Run unmap_mapping_range() off the AER thread so i_mmap rwsem contention
 * cannot stall deadline-bounded BAR1 revoke/commit past PCI's reset budget. */
static DEFINE_SPINLOCK(nv_rs_gem_zap_lock);
static struct workqueue_struct *nv_rs_gem_zap_wq;

struct nv_rs_gem_zap_work {
	struct work_struct work;
	struct completion done;
	struct kref ref;
	struct drm_gem_object *obj;
};

static void nv_rs_gem_zap_free(struct kref *ref)
{
	kfree(container_of(ref, struct nv_rs_gem_zap_work, ref));
}

static void nv_rs_gem_zap_work_fn(struct work_struct *work)
{
	struct nv_rs_gem_zap_work *zw =
		container_of(work, struct nv_rs_gem_zap_work, work);
	struct nv_rs_gem_object *nv_gem = to_nv_gem(zw->obj);
	unsigned long flags;

	spin_lock_irqsave(&nv_rs_gem_zap_lock, flags);
	if (nv_gem->pending_zap == zw)
		nv_gem->pending_zap = NULL;
	spin_unlock_irqrestore(&nv_rs_gem_zap_lock, flags);
	nv_rs_gem_zap_mappings(zw->obj);
	complete(&zw->done);
	drm_gem_object_put(zw->obj);
	kref_put(&zw->ref, nv_rs_gem_zap_free);
}

static int nv_rs_gem_zap_mappings_bounded(struct drm_gem_object *obj,
					  unsigned long deadline)
{
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);
	struct nv_rs_gem_zap_work *zw = NULL, *cand = NULL;
	unsigned long flags, now, waited;

	if (!obj->dev || !obj->dev->anon_inode || !obj->dev->anon_inode->i_mapping)
		return 0;
	if (!time_after(deadline, jiffies))
		return -EBUSY;

	spin_lock_irqsave(&nv_rs_gem_zap_lock, flags);
	if (nv_rs_drm_exiting || !nv_rs_gem_zap_wq) {
		spin_unlock_irqrestore(&nv_rs_gem_zap_lock, flags);
		return -EBUSY;
	}
	if (nv_gem->pending_zap) {
		zw = nv_gem->pending_zap;
		kref_get(&zw->ref);
	}
	spin_unlock_irqrestore(&nv_rs_gem_zap_lock, flags);

	if (!zw) {
		cand = kzalloc(sizeof(*cand), GFP_NOWAIT | __GFP_NOWARN);
		if (!cand)
			return -EBUSY;
		kref_init(&cand->ref);
		kref_get(&cand->ref);
		init_completion(&cand->done);
		INIT_WORK(&cand->work, nv_rs_gem_zap_work_fn);

		spin_lock_irqsave(&nv_rs_gem_zap_lock, flags);
		if (nv_rs_drm_exiting || !nv_rs_gem_zap_wq) {
			spin_unlock_irqrestore(&nv_rs_gem_zap_lock, flags);
			kfree(cand);
			return -EBUSY;
		}
		if (nv_gem->pending_zap) {
			zw = nv_gem->pending_zap;
			kref_get(&zw->ref);
			spin_unlock_irqrestore(&nv_rs_gem_zap_lock, flags);
			kfree(cand);
		} else {
			if (!kref_get_unless_zero(&obj->refcount)) {
				spin_unlock_irqrestore(&nv_rs_gem_zap_lock, flags);
				kfree(cand);
				return 0;
			}
			cand->obj = obj;
			zw = cand;
			nv_gem->pending_zap = zw;
			queue_work(nv_rs_gem_zap_wq, &zw->work);
			spin_unlock_irqrestore(&nv_rs_gem_zap_lock, flags);
		}
	}

	now = jiffies;
	if (!time_after(deadline, now)) {
		kref_put(&zw->ref, nv_rs_gem_zap_free);
		return -EBUSY;
	}
	waited = wait_for_completion_timeout(&zw->done, deadline - now);
	kref_put(&zw->ref, nv_rs_gem_zap_free);
	return waited ? 0 : -EBUSY;
}

/* Defer dma_buf_put() off callers holding mem->bar1_revoke_lock so a final
 * reference release cannot re-enter nv_rs_gem_detach_bar1_revoker() on that lock.
 * Per-entry queuing avoids GFP_KERNEL allocation and inline put fallbacks; each
 * counted deferred put keeps dmabuf (and thus entry) alive until popped. */
static DEFINE_SPINLOCK(nv_rs_vidmem_put_lock);
static LIST_HEAD(nv_rs_vidmem_put_list);

#ifdef KBUILD_MODNAME
/* stock divergence SD-5246: module builds cannot call dma_buf_put() (GPL-only); drop the file reference directly. */
static void nv_rs_drm_dmabuf_put(struct dma_buf *dmabuf)
{
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_DMABUF)
	dma_buf_put(dmabuf);
#else
	if (dmabuf && dmabuf->file)
		fput(dmabuf->file);
#endif
}
#endif

static void nv_rs_vidmem_put_work_fn(struct work_struct *work)
{
	(void)work;
	for (;;) {
		struct nv_rs_vidmem_dmabuf_entry *entry;
		struct dma_buf *dmabuf;
		unsigned int puts;
		unsigned long flags;

		spin_lock_irqsave(&nv_rs_vidmem_put_lock, flags);
		entry = list_first_entry_or_null(&nv_rs_vidmem_put_list,
						 struct nv_rs_vidmem_dmabuf_entry,
						 put_link);
		if (!entry) {
			spin_unlock_irqrestore(&nv_rs_vidmem_put_lock, flags);
			break;
		}
		list_del_init(&entry->put_link);
		dmabuf = entry->dmabuf;
		puts = entry->deferred_puts;
		entry->deferred_puts = 0;
		entry->put_queued = false;
		spin_unlock_irqrestore(&nv_rs_vidmem_put_lock, flags);

		while (puts--)
#ifdef KBUILD_MODNAME
			nv_rs_drm_dmabuf_put(dmabuf);
#else
			dma_buf_put(dmabuf);
#endif
	}
}
static DECLARE_WORK(nv_rs_vidmem_put_work, nv_rs_vidmem_put_work_fn);

static void nv_rs_vidmem_put_dmabuf(struct nv_rs_vidmem_dmabuf_entry *entry)
{
	unsigned long flags;
	bool need_queue = false;

	if (!entry)
		return;
	spin_lock_irqsave(&nv_rs_vidmem_put_lock, flags);
	entry->deferred_puts++;
	if (!entry->put_queued) {
		entry->put_queued = true;
		list_add_tail(&entry->put_link, &nv_rs_vidmem_put_list);
		need_queue = true;
	}
	spin_unlock_irqrestore(&nv_rs_vidmem_put_lock, flags);
	if (need_queue)
		queue_work(nv_rs_fence_wq ? nv_rs_fence_wq : NV_RS_SYSTEM_PERCPU_WQ,
			   &nv_rs_vidmem_put_work);
}

static atomic64_t nv_rs_vidmem_revoke_pass = ATOMIC64_INIT(0);

static int nv_rs_gem_revoke_bar1(struct nv_rs_kms_bar1_revoker *rev,
				 unsigned long deadline, bool permanent)
{
	struct nv_rs_gem_object *nv_gem =
		container_of(rev, struct nv_rs_gem_object, bar1_revoker);
	u64 pass = (u64)atomic64_inc_return(&nv_rs_vidmem_revoke_pass);
	int ret = 0;

	/* Only zap GEM CPU VMAs when revocation is permanent. During reversible
	 * prepare (`permanent == false`), only peer DMA-BUF exports are paused and
	 * drained so surviving CPU mappings never receive SIGBUS if prepare rolls back. */
	if (permanent) {
		if (nv_rs_gem_zap_mappings_bounded(&nv_gem->base, deadline))
			return -EBUSY;
		ret = nv_rs_gem_unmap_bar1_wc_until(nv_gem, true, deadline);
		if (ret)
			return ret;
	}

	for (;;) {
		struct nv_rs_vidmem_dmabuf_entry *entry, *target = NULL;
		struct dma_buf *dmabuf = NULL;
		struct nv_rs_dmabuf_priv *priv = NULL;
		unsigned long flags;
		int err;

		spin_lock_irqsave(&nv_gem->vidmem_dmabuf_lock, flags);
		list_for_each_entry(entry, &nv_gem->vidmem_dmabufs, link) {
			if (!entry->bar1_revoked &&
			    entry->revoke_pass != pass &&
			    nv_rs_dmabuf_ext_try_get(entry->dmabuf)) {
				entry->revoke_pass = pass;
				target = entry;
				dmabuf = entry->dmabuf;
				priv = entry->priv;
				break;
			}
		}
		spin_unlock_irqrestore(&nv_gem->vidmem_dmabuf_lock, flags);
		if (!dmabuf)
			break;
		err = nv_rs_dmabuf_ext_revoke_bar1(priv, dmabuf, deadline, permanent);
		if (err == 0 && permanent) {
			struct nv_rs_vidmem_dmabuf_entry *cur;

			spin_lock_irqsave(&nv_gem->vidmem_dmabuf_lock, flags);
			list_for_each_entry(cur, &nv_gem->vidmem_dmabufs, link) {
				if (cur == target && cur->priv == priv &&
				    cur->revoke_pass == pass) {
					cur->bar1_revoked = true;
					break;
				}
			}
			spin_unlock_irqrestore(&nv_gem->vidmem_dmabuf_lock, flags);
		} else if (err && !ret) {
			ret = err;
		}
		nv_rs_vidmem_put_dmabuf(target);
	}
	return ret;
}

static int nv_rs_gem_commit_bar1(struct nv_rs_kms_bar1_revoker *rev,
				 bool permanent, bool has_deadline,
				 unsigned long deadline)
{
	struct nv_rs_gem_object *nv_gem =
		container_of(rev, struct nv_rs_gem_object, bar1_revoker);
	int ret = 0;
	u64 pass;

	if (has_deadline) {
		if (nv_rs_gem_zap_mappings_bounded(&nv_gem->base, deadline))
			return -EBUSY;
	} else {
		nv_rs_gem_zap_mappings(&nv_gem->base);
	}
	if (permanent) {
		ret = nv_rs_gem_unmap_bar1_wc_until(nv_gem, has_deadline, deadline);
		if (ret)
			return ret;
	}

	pass = (u64)atomic64_inc_return(&nv_rs_vidmem_revoke_pass);

	for (;;) {
		struct nv_rs_vidmem_dmabuf_entry *entry, *target = NULL, *cur;
		struct dma_buf *dmabuf = NULL;
		struct nv_rs_dmabuf_priv *priv = NULL;
		unsigned long flags;
		int err;

		spin_lock_irqsave(&nv_gem->vidmem_dmabuf_lock, flags);
		list_for_each_entry(entry, &nv_gem->vidmem_dmabufs, link) {
			if (!entry->bar1_revoked &&
			    entry->revoke_pass != pass &&
			    nv_rs_dmabuf_ext_try_get(entry->dmabuf)) {
				entry->revoke_pass = pass;
				target = entry;
				dmabuf = entry->dmabuf;
				priv = entry->priv;
				break;
			}
		}
		spin_unlock_irqrestore(&nv_gem->vidmem_dmabuf_lock, flags);
		if (!dmabuf)
			break;
		err = nv_rs_dmabuf_ext_commit_bar1_until(dmabuf, priv, permanent,
							 has_deadline, deadline);
		if (err) {
			if (!ret)
				ret = err;
		} else if (permanent) {
			spin_lock_irqsave(&nv_gem->vidmem_dmabuf_lock, flags);
			list_for_each_entry(cur, &nv_gem->vidmem_dmabufs, link) {
				if (cur == target && cur->priv == priv &&
				    cur->revoke_pass == pass) {
					cur->bar1_revoked = true;
					break;
				}
			}
			spin_unlock_irqrestore(&nv_gem->vidmem_dmabuf_lock, flags);
		}
		nv_rs_vidmem_put_dmabuf(target);
	}
	return ret;
}

static bool nv_rs_drm_mutex_lock_until(struct mutex *lock, bool has_deadline,
				       unsigned long deadline)
{
	if (!has_deadline) {
		mutex_lock(lock);
		return true;
	}
	while (!mutex_trylock(lock)) {
		if (!time_after(deadline, jiffies))
			return false;
		schedule_timeout_uninterruptible(1);
	}
	return true;
}

static int nv_rs_gem_restore_bar1(struct nv_rs_kms_bar1_revoker *rev,
				  bool has_deadline, unsigned long deadline)
{
	struct nv_rs_gem_object *nv_gem =
		container_of(rev, struct nv_rs_gem_object, bar1_revoker);
	u64 pass = (u64)atomic64_inc_return(&nv_rs_vidmem_revoke_pass);

	for (;;) {
		struct nv_rs_vidmem_dmabuf_entry *entry, *target = NULL;
		struct dma_buf *dmabuf = NULL;
		struct nv_rs_dmabuf_priv *priv = NULL;
		unsigned long flags;

		spin_lock_irqsave(&nv_gem->vidmem_dmabuf_lock, flags);
		list_for_each_entry(entry, &nv_gem->vidmem_dmabufs, link) {
			if (!entry->bar1_revoked &&
			    entry->restore_pass != pass &&
			    nv_rs_dmabuf_ext_try_get(entry->dmabuf)) {
				entry->restore_pass = pass;
				target = entry;
				dmabuf = entry->dmabuf;
				priv = entry->priv;
				break;
			}
		}
		spin_unlock_irqrestore(&nv_gem->vidmem_dmabuf_lock, flags);
		if (!dmabuf)
			break;
		if (nv_rs_dmabuf_ext_restore_bar1_until(priv, has_deadline,
							deadline)) {
			nv_rs_vidmem_put_dmabuf(target);
			return -EBUSY;
		}
		nv_rs_vidmem_put_dmabuf(target);
	}
	return 0;
}

static int nv_rs_prime_fence_unmap_bar1_until(struct nv_rs_gem_object *nv_gem,
					      bool has_deadline,
					      unsigned long deadline)
{
	struct nv_rs_kms_memory *mem = nv_gem ? nv_gem->kms_mem : NULL;
	void __iomem *io;

	if (!mem)
		return 0;
	if (!nv_rs_drm_mutex_lock_until(&mem->bar1_lock, has_deadline, deadline))
		return -EBUSY;
	io = nv_gem->prime_bar1_io;
	nv_gem->prime_bar1_io = NULL;
	mutex_unlock(&mem->bar1_lock);
	if (io)
		iounmap(io);
	return 0;
}

/* silent-ok: unbounded (has_deadline=false) prime fence BAR1 unmap cannot return -EBUSY */
static void nv_rs_prime_fence_unmap_bar1(struct nv_rs_gem_object *nv_gem)
{
	(void)nv_rs_prime_fence_unmap_bar1_until(nv_gem, false, 0);
}

static int nv_rs_prime_fence_revoke_bar1(struct nv_rs_kms_bar1_revoker *rev,
					 unsigned long deadline, bool permanent)
{
	struct nv_rs_gem_object *nv_gem =
		container_of(rev, struct nv_rs_gem_object, bar1_revoker);

	if (permanent)
		return nv_rs_prime_fence_unmap_bar1_until(nv_gem, true, deadline);
	return 0;
}

static int nv_rs_prime_fence_commit_bar1(struct nv_rs_kms_bar1_revoker *rev,
					 bool permanent, bool has_deadline,
					 unsigned long deadline)
{
	struct nv_rs_gem_object *nv_gem =
		container_of(rev, struct nv_rs_gem_object, bar1_revoker);

	if (permanent)
		return nv_rs_prime_fence_unmap_bar1_until(nv_gem, has_deadline,
							  deadline);
	return 0;
}

static bool nv_rs_fbdev_vmap_is_idle(struct nv_rs_gem_object *nv_gem)
{
	bool idle;

	mutex_lock(&nv_gem->fbdev_vmap_lock);
	idle = (nv_gem->fbdev_vmap_active == 0);
	mutex_unlock(&nv_gem->fbdev_vmap_lock);
	return idle;
}

static bool nv_rs_fbdev_vmap_is_idle_nowait(struct nv_rs_gem_object *nv_gem)
{
	return READ_ONCE(nv_gem->fbdev_vmap_active) == 0;
}

static int nv_rs_fbdev_unmap_bar1_until(struct nv_rs_gem_object *nv_gem,
					bool permanent, bool has_deadline,
					unsigned long deadline)
{
	void __iomem *io;

	if (!nv_gem || !nv_gem->is_fbdev_client)
		return 0;
	if (!nv_rs_drm_mutex_lock_until(&nv_gem->fbdev_vmap_lock, has_deadline,
					deadline))
		return -EBUSY;
	nv_gem->fbdev_vmap_revoked = true;
	mutex_unlock(&nv_gem->fbdev_vmap_lock);

	if (has_deadline) {
		long rem = (long)(deadline - jiffies);
		bool idle = (rem <= 0) ? nv_rs_fbdev_vmap_is_idle_nowait(nv_gem)
				       : wait_event_timeout(nv_rs_fbdev_vmap_wq,
							    nv_rs_fbdev_vmap_is_idle_nowait(nv_gem),
							    (unsigned long)rem) > 0;

		if (!idle) {
			if (!permanent) {
				struct nv_rs_kms_memory *mem = nv_gem->kms_mem;

				if (nv_rs_drm_mutex_lock_until(&nv_gem->fbdev_vmap_lock,
							       true, deadline)) {
					if (mem) {
						if (nv_rs_drm_mutex_lock_until(&mem->bar1_lock,
									       true, deadline)) {
							if (!mem->bar1_revoked && !mem->bar1_suspended)
								nv_gem->fbdev_vmap_revoked = false;
							mutex_unlock(&mem->bar1_lock);
						}
					} else {
						nv_gem->fbdev_vmap_revoked = false;
					}
					mutex_unlock(&nv_gem->fbdev_vmap_lock);
				}
			}
			return -EBUSY;
		}
	} else {
		wait_event(nv_rs_fbdev_vmap_wq, nv_rs_fbdev_vmap_is_idle(nv_gem));
	}

	if (!nv_rs_drm_mutex_lock_until(&nv_gem->fbdev_vmap_lock, has_deadline,
					deadline))
		return -EBUSY;
	io = nv_gem->fbdev_bar1_io;
	nv_gem->fbdev_bar1_io = NULL;
	mutex_unlock(&nv_gem->fbdev_vmap_lock);
	if (io)
		iounmap(io);
	return 0;
}

/* silent-ok: unbounded (has_deadline=false) fbdev BAR1 unmap cannot return -EBUSY */
static void nv_rs_fbdev_unmap_bar1(struct nv_rs_gem_object *nv_gem)
{
	(void)nv_rs_fbdev_unmap_bar1_until(nv_gem, true, false, 0);
}

static int nv_rs_fbdev_revoke_bar1(struct nv_rs_kms_bar1_revoker *rev,
				   unsigned long deadline, bool permanent)
{
	struct nv_rs_gem_object *nv_gem =
		container_of(rev, struct nv_rs_gem_object, bar1_revoker);

	if (!permanent)
		return 0;
	if (nv_rs_gem_zap_mappings_bounded(&nv_gem->base, deadline))
		return -EBUSY;
	if (nv_rs_gem_unmap_bar1_wc_until(nv_gem, true, deadline))
		return -EBUSY;
	return nv_rs_fbdev_unmap_bar1_until(nv_gem, true, true, deadline);
}

static int nv_rs_fbdev_commit_bar1(struct nv_rs_kms_bar1_revoker *rev,
				   bool permanent, bool has_deadline,
				   unsigned long deadline)
{
	struct nv_rs_gem_object *nv_gem =
		container_of(rev, struct nv_rs_gem_object, bar1_revoker);

	if (has_deadline) {
		if (nv_rs_gem_zap_mappings_bounded(&nv_gem->base, deadline))
			return -EBUSY;
	} else {
		nv_rs_gem_zap_mappings(&nv_gem->base);
	}
	if (permanent && nv_rs_gem_unmap_bar1_wc_until(nv_gem, has_deadline,
						       deadline))
		return -EBUSY;
	return nv_rs_fbdev_unmap_bar1_until(nv_gem, permanent, has_deadline,
					    deadline);
}

static int nv_rs_fbdev_restore_bar1(struct nv_rs_kms_bar1_revoker *rev,
				    bool has_deadline, unsigned long deadline)
{
	struct nv_rs_gem_object *nv_gem =
		container_of(rev, struct nv_rs_gem_object, bar1_revoker);
	struct nv_rs_kms_memory *mem = nv_gem->kms_mem;

	if (!nv_gem->is_fbdev_client || !mem)
		return 0;
	if (!nv_rs_drm_mutex_lock_until(&nv_gem->fbdev_vmap_lock, has_deadline,
					deadline))
		return -EBUSY;
	if (!nv_rs_drm_mutex_lock_until(&mem->bar1_lock, has_deadline,
					deadline)) {
		mutex_unlock(&nv_gem->fbdev_vmap_lock);
		return -EBUSY;
	}
	if (!mem->bar1_revoked)
		nv_gem->fbdev_vmap_revoked = false;
	mutex_unlock(&mem->bar1_lock);
	mutex_unlock(&nv_gem->fbdev_vmap_lock);
	return 0;
}

static void nv_rs_gem_attach_bar1_revoker_fn(
	struct nv_rs_gem_object *nv_gem,
	int (*revoke_fn)(struct nv_rs_kms_bar1_revoker *, unsigned long, bool),
	int (*commit_fn)(struct nv_rs_kms_bar1_revoker *, bool, bool, unsigned long),
	int (*restore_fn)(struct nv_rs_kms_bar1_revoker *, bool, unsigned long))
{
	if (!nv_gem || !nv_gem->kms_mem || !nv_gem->kms_mem->is_vidmem)
		return;
	INIT_LIST_HEAD(&nv_gem->bar1_revoker.link);
	nv_gem->bar1_revoker.revoke = revoke_fn;
	nv_gem->bar1_revoker.commit = commit_fn;
	nv_gem->bar1_revoker.restore = restore_fn;
	mutex_lock(&nv_gem->kms_mem->bar1_revoke_lock);
	list_add_tail(&nv_gem->bar1_revoker.link, &nv_gem->kms_mem->bar1_revokers);
	nv_gem->bar1_revoker_attached = true;
	mutex_unlock(&nv_gem->kms_mem->bar1_revoke_lock);
}

static void nv_rs_gem_attach_bar1_revoker(struct nv_rs_gem_object *nv_gem)
{
	nv_rs_gem_attach_bar1_revoker_fn(nv_gem, nv_rs_gem_revoke_bar1,
					 nv_rs_gem_commit_bar1,
					 nv_rs_gem_restore_bar1);
}

static void nv_rs_gem_detach_bar1_revoker(struct nv_rs_gem_object *nv_gem)
{
	if (!nv_gem || !nv_gem->kms_mem || !nv_gem->bar1_revoker_attached)
		return;
	mutex_lock(&nv_gem->kms_mem->bar1_revoke_lock);
	list_del_init(&nv_gem->bar1_revoker.link);
	nv_gem->bar1_revoker_attached = false;
	mutex_unlock(&nv_gem->kms_mem->bar1_revoke_lock);
}

static bool nv_rs_vidmem_has_live_dmabuf(struct nv_rs_gem_object *nv_gem)
{
	struct nv_rs_vidmem_dmabuf_entry *entry;
	unsigned long flags;
	bool live = false;

	spin_lock_irqsave(&nv_gem->vidmem_dmabuf_lock, flags);
	list_for_each_entry(entry, &nv_gem->vidmem_dmabufs, link) {
		if (!entry->bar1_revoked) {
			live = true;
			break;
		}
	}
	spin_unlock_irqrestore(&nv_gem->vidmem_dmabuf_lock, flags);
	return live;
}

/* Gives back the KMS memory the GEM object holds on `kms` (NVKMS, imported DMA-BUF and PRIME fence context objects).
 * The caller is inside a section that returned `kms`, or is the removal after it waited for all of them. */
static void nv_rs_gem_release_kms(struct nv_rs_gem_object *nv_gem, struct nv_rs_kms_device *kms)
{
	struct nv_rs_kms_memory *mem = nv_gem->kms_mem;

	if (!mem)
		return;
	if (nv_gem->kind == NV_RS_GEM_NVKMS && mem->is_vidmem && mem->bar1_phys &&
	    nv_rs_vidmem_has_live_dmabuf(nv_gem)) {
		int err;

		mutex_lock(&mem->bar1_revoke_lock);
		err = nv_rs_gem_revoke_bar1(&nv_gem->bar1_revoker, jiffies + HZ, true);
		if (err)
			WRITE_ONCE(mem->bar1_drain_failed, true);
		if (nv_gem->bar1_revoker_attached) {
			list_del_init(&nv_gem->bar1_revoker.link);
			nv_gem->bar1_revoker_attached = false;
		}
		mutex_unlock(&mem->bar1_revoke_lock);
	} else {
		nv_rs_gem_detach_bar1_revoker(nv_gem);
	}
	if (nv_gem->kind == NV_RS_GEM_PRIME_FENCE_CTX)
		nv_rs_prime_fence_unmap_bar1(nv_gem);
	if (nv_gem->is_fbdev_client)
		nv_rs_fbdev_unmap_bar1(nv_gem);
	nv_rs_gem_unmap_bar1_wc(nv_gem);
	nv_kms.free_memory(kms, mem);
	nv_gem->kms_mem = NULL;
}

static bool nv_rs_has_c97e_window(const struct nv_rs_drm_device *nv_dev)
{
	return nv_dev->caps.display_present &&
	       nv_dev->caps.window_channel_class >= 0xc97eU;
}

static void nv_rs_free_fbdev_sgt(struct nv_rs_drm_device *nv_dev,
				 struct sg_table *sgt)
{
	if (!sgt)
		return;
	if (nv_dev && nv_dev->pdev)
		dma_unmap_sgtable(&nv_dev->pdev->dev, sgt, DMA_TO_DEVICE, 0);
	sg_free_table(sgt);
	kfree(sgt);
}

static void nv_rs_gem_free_object(struct drm_gem_object *obj)
{
	struct drm_device *dev = obj->dev;
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);
	struct nv_rs_drm_device *nv_dev = nv_gem->nv_dev;
	struct nv_rs_kms_device *kms;
	bool tracked, disowned;
	int idx;

	/* `tracked` and `kms_disowned` are written by the removal under gem_lock (nv_rs_drm_detach_kms), so they are
	 * read under it too. */
	kms = nv_rs_kms_enter(nv_dev, &idx);
	mutex_lock(&nv_dev->gem_lock);
	tracked = nv_gem->tracked;
	mutex_unlock(&nv_dev->gem_lock);
	if (!kms && tracked) {
		/* The GPU is being removed: its removal takes this object off its KMS memory. */
		nv_rs_kms_exit(idx);
		wait_for_completion(&nv_dev->kms_detached);
		(void)nv_rs_kms_enter(nv_dev, &idx);
	}
	mutex_lock(&nv_dev->gem_lock);
	if (nv_gem->tracked) {
		list_del_init(&nv_gem->dev_link);
		nv_gem->tracked = false;
	}
	disowned = nv_gem->kms_disowned;
	mutex_unlock(&nv_dev->gem_lock);

	/* the device's DMA mapping of an fbdev buffer's pages; pdev is held until nv_rs_drm_release() */
	if (nv_gem->fbdev_sgt) {
		nv_rs_free_fbdev_sgt(nv_dev, nv_gem->fbdev_sgt);
		nv_gem->fbdev_sgt = NULL;
	}
	if (kms) {
		nv_rs_gem_release_kms(nv_gem, kms);
	} else if (disowned && nv_gem->kms_mem) {
		/* the pages a PRIME importer or kernel vmap used go with the object's final release */
		nv_kms.free_memory(NULL, nv_gem->kms_mem);
		nv_gem->kms_mem = NULL;
	}

	if (nv_gem->kind == NV_RS_GEM_USERMEMORY && nv_gem->user_pages) {
		unpin_user_pages(nv_gem->user_pages, nv_gem->user_pages_count);
		kvfree(nv_gem->user_pages);
		nv_gem->user_pages = NULL;
		if (nv_gem->pinned_mm) {
			atomic64_sub(nv_gem->user_pages_count, &nv_gem->pinned_mm->pinned_vm);
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_MM_REF)
			mmdrop(nv_gem->pinned_mm);
#endif
			nv_gem->pinned_mm = NULL;
		}
	} else if (nv_gem->kind == NV_RS_GEM_DMABUF) {
		drm_prime_gem_destroy(obj, nv_gem->import_sgt);
		nv_gem->import_sgt = NULL;
	} else if (nv_gem->kind == NV_RS_GEM_FENCE_CTX) {
		mutex_destroy(&nv_gem->fence_ctx_lifecycle_lock);
		mutex_destroy(&nv_gem->fence_signal_mutex);
		/* Host memory: without a device (the GPU is gone) only that is freed; its RM objects went with the
		 * KMS client at the device's final close. */
		if (nv_gem->semsurf) {
			nv_kms.semsurf_destroy(kms, nv_gem->semsurf);
			nv_gem->semsurf = NULL;
		}
	} else if (nv_gem->kind == NV_RS_GEM_PRIME_FENCE_CTX) {
		mutex_destroy(&nv_gem->fence_ctx_lifecycle_lock);
		mutex_destroy(&nv_gem->fence_signal_mutex);
	}
	nv_rs_kms_exit(idx);

	if (nv_gem->is_fbdev_client) {
		nv_rs_fbdev_unmap_bar1(nv_gem);
		mutex_destroy(&nv_gem->fbdev_vmap_lock);
	}
	drm_gem_object_release(obj);
	kfree(nv_gem);
	drm_dev_put(dev);
}

/* The protection a CPU mapping of the memory's system pages needs, so that all their mappings have one cache type. */
static pgprot_t nv_rs_kms_pages_prot(const struct nv_rs_kms_memory *mem, pgprot_t prot)
{
	switch (mem->cpu_cache) {
	case 2:
		return pgprot_writecombine(prot);
	case 1:
		return pgprot_noncached(prot);
	default:
		return prot;
	}
}

/* The kernel mapping of the memory's system pages, made on first use and kept until the memory's final free, or NULL.
 * GEM objects of one import token share the memory (kms_import_memory) but no lock, so two first mappings may meet:
 * the one published first stays and the other goes. */
static void *nv_rs_kms_pages_vmap(struct nv_rs_kms_memory *mem)
{
	void *vaddr = READ_ONCE(mem->kmap_addr);
	void *first;

	if (vaddr)
		return vaddr;
	vaddr = vmap(mem->pages, mem->page_count, VM_MAP, nv_rs_kms_pages_prot(mem, PAGE_KERNEL));
	if (!vaddr)
		return NULL;
	first = cmpxchg(&mem->kmap_addr, NULL, vaddr);
	if (first) {
		vunmap(vaddr);
		return first;
	}
	return vaddr;
}

/* An NVKMS object's memory while the section lasts, or NULL; nv_rs_kms_exit() ends the section in either case. After
 * the GPU's removal only system memory is left: the removal disowns it and its pages stay with the object until its
 * final release (nv_rs_drm_detach_kms), which the caller's reference holds off, so it needs no device. An importer of
 * the exported DMA-BUF can still map it then, as stock builds the table from the pages the object keeps (615.71.09
 * nvidia-drm-gem-nvkms-memory.c:371-392). gem_lock keeps the removal from freeing video memory while its kind is
 * read. */
static struct nv_rs_kms_memory *nv_rs_gem_enter_memory(struct nv_rs_gem_object *nv_gem, int *idx)
{
	struct nv_rs_kms_memory *mem;

	if (nv_rs_kms_enter(nv_gem->nv_dev, idx))
		return nv_gem->kms_mem;
	mutex_lock(&nv_gem->nv_dev->gem_lock);
	mem = nv_gem->kms_mem;
	if (mem && (mem->is_vidmem || !mem->pages))
		mem = NULL;
	mutex_unlock(&nv_gem->nv_dev->gem_lock);
	return mem;
}

/* Runs when another device attaches to the exported DMA-BUF. Memory without system pages is refused here, where the
 * importer's import fails: refused later, in nv_rs_gem_get_sg_table(), it fails the GPU work of a compositor that had
 * accepted the buffer. An import by this device does not attach and is not affected (stock divergence SD-95). */
static int nv_rs_gem_pin(struct drm_gem_object *obj)
{
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);
	struct nv_rs_kms_memory *mem;
	int idx, ret = -ENODEV;

	if (nv_gem->kind == NV_RS_GEM_USERMEMORY)
		return nv_gem->user_pages ? 0 : -EINVAL;
	if (nv_gem->kind != NV_RS_GEM_NVKMS)
		return -EINVAL;
	mem = nv_rs_gem_enter_memory(nv_gem, &idx);
	if (mem)
		ret = mem->pages ? 0 : -EOPNOTSUPP;
	nv_rs_kms_exit(idx);
	return ret;
}

static struct sg_table *nv_rs_gem_get_sg_table(struct drm_gem_object *obj)
{
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);

	if (nv_gem->kind == NV_RS_GEM_NVKMS) {
		struct sg_table *sgt = ERR_PTR(-ENODEV);
		struct nv_rs_kms_memory *mem;
		int idx;

		mem = nv_rs_gem_enter_memory(nv_gem, &idx);
		if (mem) {
			if (mem->pages)
				sgt = drm_prime_pages_to_sg(obj->dev, mem->pages, mem->page_count);
			else if (mem->is_vidmem)
				sgt = ERR_PTR(-EOPNOTSUPP);
			else
				sgt = ERR_PTR(-EINVAL);
		}
		nv_rs_kms_exit(idx);
		return sgt;
	}
	if (nv_gem->kind == NV_RS_GEM_USERMEMORY && nv_gem->user_pages) {
		return drm_prime_pages_to_sg(obj->dev,
					     nv_gem->user_pages,
					     (unsigned int)nv_gem->user_pages_count);
	}
	return ERR_PTR(-EINVAL);
}

#ifdef NV_RS_HAVE_DRM_IOSYS_MAP
static int nv_rs_gem_vmap_locked(struct nv_rs_gem_object *nv_gem, struct iosys_map *map);

static int nv_rs_gem_vmap(struct drm_gem_object *obj, struct iosys_map *map)
{
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);
	int idx, ret = -ENODEV;
	bool entered;

	/* the other kinds have no memory of their own to outlive the device: -EINVAL with it, -ENODEV without */
	if (nv_gem->kind == NV_RS_GEM_NVKMS)
		entered = nv_rs_gem_enter_memory(nv_gem, &idx) != NULL;
	else
		entered = nv_rs_kms_enter(nv_gem->nv_dev, &idx) != NULL;
	if (entered)
		ret = nv_rs_gem_vmap_locked(nv_gem, map);
	nv_rs_kms_exit(idx);
	return ret;
}

/* Inside a section that returned the object's memory, or the device for a kind without KMS memory. A system-memory
 * mapping stays cached with the memory and goes with it: at the object's final release, also when the GPU's removal
 * disowned the memory (nv_rs_drm_detach_kms). */
static int nv_rs_gem_vmap_locked(struct nv_rs_gem_object *nv_gem, struct iosys_map *map)
{
	void *vaddr;

	if (nv_gem->kind == NV_RS_GEM_NVKMS && nv_gem->kms_mem) {
		struct nv_rs_kms_memory *mem = nv_gem->kms_mem;

		if (mem->is_vidmem) {
			/* Non-exportable in-kernel fbdev clients (drm_fbdev_ttm) use a vzalloc
			 * shadow buffer and pair every transient vmap_local() + memcpy_toio()
			 * with vunmap_local(), allowing revocable BAR1 WC mappings that drain
			 * synchronously on BAR1 revocation / GPU removal. General GEM objects
			 * still refuse direct BAR1 kernel vmaps (#1525). */
			if (!nv_gem->is_fbdev_client)
				return -EOPNOTSUPP;
			mutex_lock(&nv_gem->fbdev_vmap_lock);
			if (nv_gem->fbdev_vmap_revoked) {
				mutex_unlock(&nv_gem->fbdev_vmap_lock);
				return -ENODEV;
			}
			mutex_lock(&mem->bar1_lock);
			if (mem->bar1_revoked || mem->bar1_suspended || !mem->bar1_phys) {
				mutex_unlock(&mem->bar1_lock);
				mutex_unlock(&nv_gem->fbdev_vmap_lock);
				return -ENODEV;
			}
			if (!nv_gem->fbdev_bar1_io) {
				void __iomem *io = ioremap_wc(mem->bar1_phys, mem->size);

				if (!io) {
					mutex_unlock(&mem->bar1_lock);
					mutex_unlock(&nv_gem->fbdev_vmap_lock);
					return -ENOMEM;
				}
				nv_gem->fbdev_bar1_io = io;
			}
			mutex_unlock(&mem->bar1_lock);
			WRITE_ONCE(nv_gem->fbdev_vmap_active, nv_gem->fbdev_vmap_active + 1U);
			iosys_map_set_vaddr_iomem(map, nv_gem->fbdev_bar1_io);
			mutex_unlock(&nv_gem->fbdev_vmap_lock);
			return 0;
		}
		if (mem->pages) {
			vaddr = nv_rs_kms_pages_vmap(mem);
			if (!vaddr)
				return -ENOMEM;
			iosys_map_set_vaddr(map, vaddr);
			return 0;
		}
	}
	return -EINVAL;
}

static void nv_rs_gem_vunmap(struct drm_gem_object *obj, struct iosys_map *map)
{
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);

	if (nv_gem->is_fbdev_client && map->is_iomem) {
		bool wake = false;

		mutex_lock(&nv_gem->fbdev_vmap_lock);
		if (nv_gem->fbdev_vmap_active > 0) {
			unsigned int next = nv_gem->fbdev_vmap_active - 1U;

			WRITE_ONCE(nv_gem->fbdev_vmap_active, next);
			wake = (next == 0);
		}
		mutex_unlock(&nv_gem->fbdev_vmap_lock);
		if (wake)
			wake_up_all(&nv_rs_fbdev_vmap_wq);
	}
	iosys_map_clear(map);
}
#endif

static vm_fault_t nv_rs_gem_vm_fault(struct vm_fault *vmf)
{
	struct vm_area_struct *vma = vmf->vma;
	struct drm_gem_object *obj = vma->vm_private_data;
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);
	unsigned long page_offset = vmf->pgoff - drm_vma_node_start(&obj->vma_node);
	struct page *page = NULL;

	if (nv_gem->kind == NV_RS_GEM_NVKMS) {
		vm_fault_t ret = VM_FAULT_SIGBUS;
		int idx;

		/* The PTE is installed inside the section: the GPU's removal zaps the mappings only after it waited
		 * for every section, so no PTE to a removed device's page appears after that zap. As stock
		 * (615.71.09 nvidia-drm-gem-nvkms-memory.c:141-147), the page goes in by its PFN on the VM_PFNMAP VMA
		 * nv_rs_gem_mmap() set up, which also takes an anonymous page of a UserPages import (vm_insert_page()
		 * refuses those). */
		if (nv_rs_kms_enter(nv_gem->nv_dev, &idx) && nv_gem->kms_mem &&
		    nv_gem->kms_mem->pages &&
		    page_offset < nv_gem->kms_mem->page_count)
			ret = vmf_insert_pfn(vma, vmf->address,
					     page_to_pfn(nv_gem->kms_mem->pages[page_offset]));
		nv_rs_kms_exit(idx);
		return ret;
	} else if (nv_gem->kind == NV_RS_GEM_USERMEMORY &&
		   nv_gem->user_pages &&
		   page_offset < nv_gem->user_pages_count) {
		page = nv_gem->user_pages[page_offset];
	}
	if (!page)
		return VM_FAULT_SIGBUS;

	get_page(page);
	vmf->page = page;
	return 0;
}

static vm_fault_t nv_rs_gem_bar1_vm_fault(struct vm_fault *vmf)
{
	struct vm_area_struct *vma = vmf->vma;
	struct drm_gem_object *obj = vma->vm_private_data;
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);
	struct nv_rs_kms_memory *mem;
	unsigned long node_start = drm_vma_node_start(&obj->vma_node);
	unsigned long page_offset;
	vm_fault_t ret = VM_FAULT_SIGBUS;
	int idx;

	if (!nv_rs_kms_enter(nv_gem->nv_dev, &idx))
		goto out;
	mem = nv_gem->kms_mem;
	if (!mem || !mem->is_vidmem || vmf->pgoff < node_start)
		goto out;
	page_offset = vmf->pgoff - node_start;
	if (page_offset >= (mem->size >> PAGE_SHIFT))
		goto out;

	/* The PTE is installed inside the section, so the GPU's removal, which zaps the mappings only after it
	 * waited for every section, leaves no PTE to a BAR1 page behind. The sleepable lock is shared with the
	 * revocation as well: vmf_insert_pfn() can allocate PTEs with GFP_KERNEL, and holding bar1_lock across
	 * both the revoked check and PFN insertion ensures kms_zap_mem_bar1_revokers() cannot complete
	 * unmap_mapping_range() before an in-flight insertion finishes. */
	mutex_lock(&mem->bar1_lock);
	if (!mem->bar1_revoked && !mem->bar1_suspended && mem->bar1_phys)
		ret = vmf_insert_pfn(vma, vmf->address,
				     (mem->bar1_phys >> PAGE_SHIFT) + page_offset);
	mutex_unlock(&mem->bar1_lock);
out:
	nv_rs_kms_exit(idx);
	return ret;
}

static const struct vm_operations_struct nv_rs_gem_bar1_vm_ops = {
	.fault = nv_rs_gem_bar1_vm_fault,
	.open  = drm_gem_vm_open,
	.close = drm_gem_vm_close,
};

static const struct vm_operations_struct nv_rs_gem_vm_ops = {
	.fault = nv_rs_gem_vm_fault,
	.open  = drm_gem_vm_open,
	.close = drm_gem_vm_close,
};

static int nv_rs_gem_mmap(struct drm_gem_object *obj, struct vm_area_struct *vma)
{
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);

	if (nv_gem->kind == NV_RS_GEM_DMABUF && obj->import_attach &&
	    obj->import_attach->dmabuf && obj->import_attach->dmabuf->file &&
	    obj->import_attach->dmabuf->file->f_op->mmap) {
		int ret;

		vma->vm_pgoff -= drm_vma_node_start(&obj->vma_node);
		vma->vm_private_data = NULL;
		vma->vm_ops = NULL;
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_DMABUF)
		ret = dma_buf_mmap(obj->import_attach->dmabuf, vma, vma->vm_pgoff);
#else
		/* Module builds: dma_buf_mmap() is GPL-only, so GEM-handle mapping of imported DMA-BUFs is withdrawn.
		 * Clients holding the DMA-BUF fd can still map it directly. */
		ret = -EOPNOTSUPP;
#endif
		if (!ret) {
#ifdef NV_RS_HAVE_VM_FLAGS_SET
			vm_flags_set(vma, VM_DONTEXPAND);
#else
			vma->vm_flags |= VM_DONTEXPAND;
#endif
			/* Drop the reference drm_gem_mmap_obj() acquired. */
			drm_gem_object_put(obj);
		}
		return ret;
	}

	if (nv_gem->kind != NV_RS_GEM_NVKMS && nv_gem->kind != NV_RS_GEM_USERMEMORY)
		return -EINVAL;

	if (!(vma->vm_flags & VM_SHARED))
		return -EINVAL;

	if (nv_gem->kind == NV_RS_GEM_NVKMS) {
		struct nv_rs_kms_memory *mem;
		pgprot_t prot = vma->vm_page_prot;
		bool bar1 = false;
		int idx, ret = 0;

		/* an mmap of the DRM file runs outside an nv_rs ioctl's drm_dev_enter() */
		if (!nv_rs_kms_enter(nv_gem->nv_dev, &idx)) {
			ret = -ENODEV;
			goto nvkms_out;
		}
		mem = nv_gem->kms_mem;
		if (!mem) {
			ret = -EINVAL;
		} else if (mem->is_vidmem) {
			unsigned long node_start = drm_vma_node_start(&obj->vma_node);
			unsigned long rel_pgoff;
			unsigned long size = vma->vm_end - vma->vm_start;
			u64 off_bytes;
			int rc = nv_rs_kms_mem_bar1(nv_gem->nv_dev, mem);
			bool has_bar1;

			if (rc) {
				ret = rc;
				goto nvkms_out;
			}
			mutex_lock(&mem->bar1_lock);
			has_bar1 = mem->bar1_phys != 0;
			mutex_unlock(&mem->bar1_lock);
			if (!has_bar1) {
				ret = -ENODEV;
				goto nvkms_out;
			}

			if (vma->vm_pgoff < node_start) {
				ret = -EINVAL;
				goto nvkms_out;
			}
			rel_pgoff = vma->vm_pgoff - node_start;
			if (rel_pgoff > (mem->size >> PAGE_SHIFT)) {
				ret = -EINVAL;
				goto nvkms_out;
			}
			off_bytes = (u64)rel_pgoff << PAGE_SHIFT;
			if (size > mem->size - off_bytes) {
				ret = -EINVAL;
				goto nvkms_out;
			}
#if defined(NV_RS_HAVE_VM_FLAGS_SET)
			vm_flags_set(vma, VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP);
#else
			vma->vm_flags |= VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP;
#endif
			vma->vm_page_prot = pgprot_writecombine(vm_get_page_prot(vma->vm_flags));
			/* On x86 vmf_insert_pfn() takes the memory type registered for the range, not
			 * vm_page_prot, and an unregistered range is mapped uncached. As stock 580
			 * (nvidia-drm-gem-nvkms-memory.c, pWriteCombinedIORemapAddress), keep a
			 * write-combined ioremap until the memory is released; without it writes are only slow. */
			mutex_lock(&mem->bar1_lock);
			if (!nv_gem->bar1_wc && !mem->bar1_revoked && mem->bar1_phys) {
				nv_gem->bar1_wc = ioremap_wc(mem->bar1_phys, mem->size);
				if (!nv_gem->bar1_wc)
					pr_warn_ratelimited("nvidia_rs_drm: no write-combined BAR1 mapping, framebuffer writes will be slow\n");
			}
			mutex_unlock(&mem->bar1_lock);
			/* Keep `vma->vm_pgoff` rooted at `obj->vma_node` for both static and
			 * dynamic BAR1 so `unmap_mapping_range` zaps every VMA on GPU removal,
			 * matching stock 580 `__nv_drm_gem_nvkms_handle_vma_fault` (#1525). */
			vma->vm_ops = &nv_rs_gem_bar1_vm_ops;
			bar1 = true;
		} else if (!mem->pages) {
			ret = -EINVAL;
		} else {
			prot = nv_rs_kms_pages_prot(mem, vm_get_page_prot(vma->vm_flags));
		}
nvkms_out:
		nv_rs_kms_exit(idx);
		if (ret || bar1)
			return ret;
		/* System pages are inserted by PFN from the fault itself (nv_rs_gem_vm_fault), on a VM_IO | VM_PFNMAP
		 * VMA as stock's drm_gem_mmap_obj() sets up. The protection is that of the kernel's vmap of the same
		 * pages (nv_rs_gem_vmap_locked): a write-combined user alias of cacheable pages is not coherent with it
		 * where the architecture honours the attribute (arm64). */
		vma->vm_ops = &nv_rs_gem_vm_ops;
#if defined(NV_RS_HAVE_VM_FLAGS_SET)
		vm_flags_set(vma, VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP);
#else
		vma->vm_flags |= VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP;
#endif
		vma->vm_page_prot = prot;
		return 0;
	} else if (!nv_gem->user_pages) {
		return -EINVAL;
	}

	vma->vm_ops = &nv_rs_gem_vm_ops;
#if defined(NV_RS_HAVE_VM_FLAGS_SET)
	vm_flags_clear(vma, VM_PFNMAP);
	vm_flags_set(vma, VM_DONTEXPAND | VM_DONTDUMP);
#else
	vma->vm_flags &= ~VM_PFNMAP;
	vma->vm_flags |= VM_DONTEXPAND | VM_DONTDUMP;
#endif
	vma->vm_page_prot = vm_get_page_prot(vma->vm_flags);
	return 0;
}

static bool nv_rs_cancel_active_fences(struct nv_rs_gem_object *match_ctx);
static bool nv_rs_cancel_pending_waits(struct nv_rs_gem_object *match_ctx);
static void nv_rs_semsurf_drop_queued(struct nv_rs_gem_object *ctx_gem);

static int nv_rs_gem_open_object(struct drm_gem_object *obj,
				 struct drm_file *file_priv)
{
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);
	unsigned long flags;

	(void)file_priv;
	if (nv_gem->kind != NV_RS_GEM_FENCE_CTX &&
	    nv_gem->kind != NV_RS_GEM_PRIME_FENCE_CTX)
		return 0;

	mutex_lock(&nv_gem->fence_ctx_lifecycle_lock);
	if (nv_gem->fence_ctx_open_handles == UINT_MAX) {
		mutex_unlock(&nv_gem->fence_ctx_lifecycle_lock);
		return -EMFILE;
	}
	if (nv_gem->fence_ctx_open_handles == 0) {
		u64 next_gen = nv_gem->fence_ctx_gen + 1;

		if (nv_gem->kind == NV_RS_GEM_FENCE_CTX &&
		    nv_gem->fence_ctx_closing &&
		    !nv_rs_kms_semsurf_cancel_advances(nv_gem->semsurf)) {
			mutex_unlock(&nv_gem->fence_ctx_lifecycle_lock);
			return -EBUSY;
		}

		/* Any previous handle generation has completely drained while
		 * holding fence_ctx_lifecycle_lock. Advance the generation
		 * before clearing fence_ctx_closing so no stale work/ioctl
		 * from an earlier generation can publish into the reopened
		 * context (e.g. PRIME reimport after last handle close). */
		spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
		WRITE_ONCE(nv_gem->fence_ctx_gen, next_gen);
		spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);

		spin_lock_irqsave(&nv_rs_pending_waits_lock, flags);
		spin_lock(&nv_gem->fence_signal_lock);
		WRITE_ONCE(nv_gem->fence_ctx_gen, next_gen);
		WRITE_ONCE(nv_gem->fence_ctx_closing, false);
		spin_unlock(&nv_gem->fence_signal_lock);
		spin_unlock_irqrestore(&nv_rs_pending_waits_lock, flags);

		spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
		WRITE_ONCE(nv_gem->fence_ctx_closing, false);
		spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);

		atomic_set(&nv_gem->fence_signal_err, 0);
	}
	nv_gem->fence_ctx_open_handles++;
	mutex_unlock(&nv_gem->fence_ctx_lifecycle_lock);
	return 0;
}

static void nv_rs_gem_close_object(struct drm_gem_object *obj,
				   struct drm_file *file_priv)
{
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);
	unsigned long flags;

	(void)file_priv;
	if (nv_gem->kind != NV_RS_GEM_FENCE_CTX &&
	    nv_gem->kind != NV_RS_GEM_PRIME_FENCE_CTX)
		return;

	/* Serialize the last-handle transition and full teardown against
	 * concurrent closes and PRIME reimports via fence_ctx_lifecycle_lock. */
	mutex_lock(&nv_gem->fence_ctx_lifecycle_lock);
	if (nv_gem->fence_ctx_open_handles == 0) {
		mutex_unlock(&nv_gem->fence_ctx_lifecycle_lock);
		return;
	}
	nv_gem->fence_ctx_open_handles--;
	if (nv_gem->fence_ctx_open_handles > 0) {
		mutex_unlock(&nv_gem->fence_ctx_lifecycle_lock);
		return;
	}

	/* Mark closing under all tracking locks before draining so concurrent
	 * ioctls and fired callbacks cannot publish new pending waits, active
	 * fences, or semaphore signals afterwards. */
	spin_lock_irqsave(&nv_rs_pending_waits_lock, flags);
	spin_lock(&nv_gem->fence_signal_lock);
	WRITE_ONCE(nv_gem->fence_ctx_closing, true);
	spin_unlock(&nv_gem->fence_signal_lock);
	spin_unlock_irqrestore(&nv_rs_pending_waits_lock, flags);

	spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
	WRITE_ONCE(nv_gem->fence_ctx_closing, true);
	spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);

	/* Match stock __nv_drm_semsurf_fence_ctx_destroy(): when the last
	 * userspace handle to a private fence context closes, cancel pending
	 * inbound waits, force-complete pending outbound fences, and drain
	 * queued signal_work / release_work so none pin ctx_gem / THIS_MODULE. */
	if (nv_gem->kind == NV_RS_GEM_FENCE_CTX)
		nv_rs_cancel_pending_waits(nv_gem);
	nv_rs_cancel_active_fences(nv_gem);
	if (nv_rs_fence_wq)
		flush_workqueue(nv_rs_fence_wq);
	if (nv_gem->kind == NV_RS_GEM_FENCE_CTX) {
		nv_rs_semsurf_drop_queued(nv_gem);
		nv_rs_kms_semsurf_cancel_advances(nv_gem->semsurf);
	}

	mutex_unlock(&nv_gem->fence_ctx_lifecycle_lock);
}

static struct nv_rs_dmabuf_priv *
nv_rs_vidmem_find_priv(struct nv_rs_gem_object *nv_gem, const struct dma_buf *dmabuf)
{
	struct nv_rs_vidmem_dmabuf_entry *entry;
	struct nv_rs_dmabuf_priv *priv = NULL;
	unsigned long flags;

	if (!nv_gem || !dmabuf)
		return NULL;
	spin_lock_irqsave(&nv_gem->vidmem_dmabuf_lock, flags);
	list_for_each_entry(entry, &nv_gem->vidmem_dmabufs, link) {
		if (entry->dmabuf == dmabuf) {
			priv = entry->priv;
			break;
		}
	}
	spin_unlock_irqrestore(&nv_gem->vidmem_dmabuf_lock, flags);
	return priv;
}

static bool nv_rs_vidmem_is_cpu_bar1_revoked(struct nv_rs_kms_memory *mem)
{
	bool revoked;

	if (!mem || !mem->is_vidmem)
		return true;
	mutex_lock(&mem->bar1_lock);
	revoked = mem->bar1_revoked || mem->bar1_suspended || !mem->bar1_phys;
	mutex_unlock(&mem->bar1_lock);
	return revoked;
}

static bool nv_rs_vidmem_is_bar1_revoked(struct nv_rs_kms_memory *mem)
{
	bool revoked;

	if (!mem || !mem->is_vidmem)
		return true;
	mutex_lock(&mem->bar1_lock);
	/* No BAR1 address yet is not revoked: attach and mmap map it (nv_rs_kms_mem_bar1). */
	revoked = mem->bar1_revoked || mem->bar1_suspended || mem->bar1_peer_suspended;
	mutex_unlock(&mem->bar1_lock);
	return revoked;
}

static int nv_rs_vidmem_dmabuf_attach(struct dma_buf *dmabuf,
				      struct dma_buf_attachment *attach)
{
	struct drm_gem_object *obj = dmabuf->priv;
	struct nv_rs_gem_object *nv_gem = obj ? to_nv_gem(obj) : NULL;
	struct nv_rs_dmabuf_priv *priv;
	struct nv_rs_kms_memory *mem;
	int idx, ret;

	if (!nv_gem || nv_gem->kind != NV_RS_GEM_NVKMS)
		return -ENODEV;
	priv = nv_rs_vidmem_find_priv(nv_gem, dmabuf);
	if (!priv)
		return -ENODEV;
	ret = nv_rs_dmabuf_ext_attach_check(priv, attach);
	if (ret)
		return ret;
	/* Only a peer that may attach takes BAR1 space. */
	mem = nv_rs_kms_enter(nv_gem->nv_dev, &idx) ? nv_gem->kms_mem : NULL;
	ret = mem ? nv_rs_kms_mem_bar1(nv_gem->nv_dev, mem) : -ENODEV;
	if (!ret && nv_rs_vidmem_is_bar1_revoked(mem))
		ret = -ENODEV;
	nv_rs_kms_exit(idx);
	if (ret)
		return ret;
	/* Vidmem exports are never pinned via obj->funcs->pin (which is the
	 * system-memory pin gate); nv_rs_vidmem_dmabuf_pin() enforces BAR1 state. */
	return 0;
}

static void nv_rs_vidmem_dmabuf_detach(struct dma_buf *dmabuf,
				       struct dma_buf_attachment *attach)
{
	(void)dmabuf;
	(void)attach;
}

static int nv_rs_vidmem_dmabuf_pin(struct dma_buf_attachment *attach)
{
	struct drm_gem_object *obj = attach ? attach->dmabuf->priv : NULL;
	struct nv_rs_gem_object *nv_gem = obj ? to_nv_gem(obj) : NULL;
	struct nv_rs_dmabuf_priv *priv = nv_rs_vidmem_find_priv(nv_gem, attach ? attach->dmabuf : NULL);
	bool revoked;
	int idx;

	if (nv_rs_dmabuf_ext_is_unavailable(priv))
		return -ENODEV;
	if (!nv_gem || nv_gem->kind != NV_RS_GEM_NVKMS)
		return -ENODEV;
	if (!nv_rs_kms_enter(nv_gem->nv_dev, &idx)) {
		nv_rs_kms_exit(idx);
		return -ENODEV;
	}
	revoked = !nv_gem->kms_mem || nv_rs_vidmem_is_bar1_revoked(nv_gem->kms_mem);
	nv_rs_kms_exit(idx);
	return revoked ? -ENODEV : 0;
}

static void nv_rs_vidmem_dmabuf_unpin(struct dma_buf_attachment *attach)
{
	(void)attach;
}

static void nv_rs_vidmem_unmap_sgt(struct dma_buf_attachment *attach,
				   struct sg_table *sgt,
				   enum dma_data_direction dir,
				   unsigned int mapped_count)
{
	struct scatterlist *sg;
	unsigned int i;

	if (!sgt)
		return;
	for_each_sgtable_sg(sgt, sg, i) {
		if (i >= mapped_count)
			break;
		dma_unmap_resource(attach->dev, sg_dma_address(sg),
				   sg_dma_len(sg), dir, DMA_ATTR_SKIP_CPU_SYNC);
	}
	sg_free_table(sgt);
	kfree(sgt);
}

static struct sg_table *nv_rs_vidmem_map_dma_buf(struct dma_buf_attachment *attach,
						 enum dma_data_direction dir)
{
	struct drm_gem_object *obj = attach->dmabuf->priv;
	struct nv_rs_gem_object *nv_gem = obj ? to_nv_gem(obj) : NULL;
	struct nv_rs_dmabuf_priv *priv;
	struct nv_rs_kms_memory *mem;
	struct sg_table *sgt;
	struct scatterlist *sg;
	u64 rem, phys;
	unsigned int nents, mapped = 0, i;
	int idx, ret;

	if (!nv_gem || nv_gem->kind != NV_RS_GEM_NVKMS || obj->size == 0)
		return ERR_PTR(-EOPNOTSUPP);

	if (!nv_rs_kms_enter(nv_gem->nv_dev, &idx)) {
		nv_rs_kms_exit(idx);
		return ERR_PTR(-ENODEV);
	}
	mem = nv_gem->kms_mem;
	if (!mem || !mem->bar1_phys) {
		nv_rs_kms_exit(idx);
		return ERR_PTR(-EOPNOTSUPP);
	}

	priv = nv_rs_vidmem_find_priv(nv_gem, attach->dmabuf);
	ret = nv_rs_dmabuf_ext_map_begin(priv);
	if (ret) {
		nv_rs_kms_exit(idx);
		return ERR_PTR(ret);
	}

	nents = (unsigned int)DIV_ROUND_UP_ULL(obj->size, SZ_1G);
	sgt = kzalloc(sizeof(*sgt), GFP_KERNEL);
	if (!sgt) {
		nv_rs_dmabuf_ext_map_end(priv);
		nv_rs_kms_exit(idx);
		return ERR_PTR(-ENOMEM);
	}
	ret = sg_alloc_table(sgt, nents, GFP_KERNEL);
	if (ret) {
		kfree(sgt);
		nv_rs_dmabuf_ext_map_end(priv);
		nv_rs_kms_exit(idx);
		return ERR_PTR(ret);
	}

	/* Hold SRCU + bar1_lock across the revoked check and SGT mapping so KMS BAR1
	 * revocation/removal cannot zap or free mem behind an in-flight dma_map_resource(). */
	mutex_lock(&mem->bar1_lock);
	if (mem->bar1_revoked || mem->bar1_suspended ||
	    mem->bar1_peer_suspended || !mem->bar1_phys) {
		mutex_unlock(&mem->bar1_lock);
		sg_free_table(sgt);
		kfree(sgt);
		nv_rs_dmabuf_ext_map_end(priv);
		nv_rs_kms_exit(idx);
		return ERR_PTR(-ENODEV);
	}

	rem = obj->size;
	phys = mem->bar1_phys;
	for_each_sgtable_sg(sgt, sg, i) {
		size_t chunk = (size_t)min_t(u64, rem, SZ_1G);
		dma_addr_t dma_addr = dma_map_resource(attach->dev, phys, chunk,
						       dir, DMA_ATTR_SKIP_CPU_SYNC);
		if (dma_mapping_error(attach->dev, dma_addr)) {
			mutex_unlock(&mem->bar1_lock);
			nv_rs_vidmem_unmap_sgt(attach, sgt, dir, mapped);
			nv_rs_dmabuf_ext_map_end(priv);
			nv_rs_kms_exit(idx);
			return ERR_PTR(-EOPNOTSUPP);
		}
		sg_set_page(sg, NULL, (unsigned int)chunk, 0);
		sg_dma_address(sg) = dma_addr;
		sg_dma_len(sg) = (unsigned int)chunk;
		phys += chunk;
		rem -= chunk;
		mapped++;
	}
	mutex_unlock(&mem->bar1_lock);
	nv_rs_kms_exit(idx);
	sgt->nents = sgt->orig_nents;
	nv_rs_dmabuf_ext_mark_peer_mapped(priv);
	return sgt;
}

static void nv_rs_vidmem_unmap_dma_buf(struct dma_buf_attachment *attach,
				       struct sg_table *sgt,
				       enum dma_data_direction dir)
{
	struct drm_gem_object *obj = attach ? attach->dmabuf->priv : NULL;
	struct nv_rs_gem_object *nv_gem = obj ? to_nv_gem(obj) : NULL;
	struct nv_rs_dmabuf_priv *priv = nv_rs_vidmem_find_priv(nv_gem, attach ? attach->dmabuf : NULL);

	nv_rs_vidmem_unmap_sgt(attach, sgt, dir, sgt ? sgt->nents : 0);
	nv_rs_dmabuf_ext_map_end(priv);
}

static vm_fault_t nv_rs_vidmem_dmabuf_vm_fault(struct vm_fault *vmf)
{
	struct vm_area_struct *vma = vmf->vma;
	struct dma_buf *dmabuf = vma->vm_private_data;
	struct drm_gem_object *obj = dmabuf ? dmabuf->priv : NULL;
	struct nv_rs_gem_object *nv_gem = obj ? to_nv_gem(obj) : NULL;
	struct nv_rs_kms_memory *mem;
	struct nv_rs_dmabuf_priv *priv = nv_rs_vidmem_find_priv(nv_gem, dmabuf);
	unsigned long node_start;
	unsigned long page_offset;
	vm_fault_t ret = VM_FAULT_SIGBUS;
	int idx;

	if (!priv || !nv_gem)
		return VM_FAULT_SIGBUS;
	if (!nv_rs_kms_enter(nv_gem->nv_dev, &idx)) {
		nv_rs_kms_exit(idx);
		return VM_FAULT_SIGBUS;
	}
	mem = nv_gem->kms_mem;
	if (!mem || !mem->is_vidmem)
		goto out_exit;
	node_start = drm_vma_node_start(&obj->vma_node);
	if (vmf->pgoff < node_start)
		goto out_exit;
	page_offset = vmf->pgoff - node_start;
	if (page_offset >= (mem->size >> PAGE_SHIFT))
		goto out_exit;

	mutex_lock(&mem->bar1_lock);
	if (!mem->bar1_revoked && !mem->bar1_suspended && mem->bar1_phys)
		ret = nv_rs_dmabuf_ext_fault_pfn(priv, vma, vmf->address,
						 (mem->bar1_phys >> PAGE_SHIFT) +
						 page_offset);
	mutex_unlock(&mem->bar1_lock);
out_exit:
	nv_rs_kms_exit(idx);
	return ret;
}

static const struct vm_operations_struct nv_rs_vidmem_dmabuf_vm_ops = {
	.fault = nv_rs_vidmem_dmabuf_vm_fault,
};

static int nv_rs_vidmem_dmabuf_mmap(struct dma_buf *dmabuf, struct vm_area_struct *vma)
{
	struct drm_gem_object *obj = dmabuf->priv;
	struct nv_rs_gem_object *nv_gem = obj ? to_nv_gem(obj) : NULL;
	struct nv_rs_dmabuf_priv *priv = nv_rs_vidmem_find_priv(nv_gem, dmabuf);
	struct nv_rs_kms_memory *mem;
	u64 req_off, req_len, mem_size;
	int idx, ret;

	if (!priv || !nv_gem || nv_gem->kind != NV_RS_GEM_NVKMS)
		return -ENODEV;
	if (nv_rs_dmabuf_ext_is_cpu_unavailable(priv))
		return -ENODEV;
	if (!nv_rs_kms_enter(nv_gem->nv_dev, &idx)) {
		nv_rs_kms_exit(idx);
		return -ENODEV;
	}
	mem = nv_gem->kms_mem;
	ret = mem && mem->is_vidmem ? nv_rs_kms_mem_bar1(nv_gem->nv_dev, mem) : -ENODEV;
	if (!ret && nv_rs_vidmem_is_cpu_bar1_revoked(mem))
		ret = -ENODEV;
	if (ret) {
		nv_rs_kms_exit(idx);
		return ret;
	}
	mem_size = mem->size;
	/* Shared mappings only: a private mapping may allow COW, which
	 * vmf_insert_pfn() rejects with BUG(). */
	if (!(vma->vm_flags & VM_SHARED)) {
		nv_rs_kms_exit(idx);
		return -EINVAL;
	}
	req_off = (u64)vma->vm_pgoff << PAGE_SHIFT;
	req_len = (u64)(vma->vm_end - vma->vm_start);
	if (req_len == 0 || req_off >= mem_size || req_len > mem_size - req_off) {
		nv_rs_kms_exit(idx);
		return -EINVAL;
	}
	/* On x86 vmf_insert_pfn() takes the memory type registered for the range, not
	 * vm_page_prot; mirror nv_rs_gem_mmap() so PRIME CPU writes are write-combined. */
	mutex_lock(&mem->bar1_lock);
	if (!nv_gem->bar1_wc && !mem->bar1_revoked && !mem->bar1_suspended && mem->bar1_phys) {
		nv_gem->bar1_wc = ioremap_wc(mem->bar1_phys, mem->size);
		if (!nv_gem->bar1_wc)
			pr_warn_ratelimited("nvidia_rs_drm: no write-combined BAR1 mapping, framebuffer writes will be slow\n");
	}
	mutex_unlock(&mem->bar1_lock);
	nv_rs_kms_exit(idx);

	/* Map with node-relative vma->vm_pgoff so unmap_mapping_range() in
	 * nv_rs_gem_revoke_bar1 (on shared GEM inode mapping) zaps every PTE,
	 * and defer PFN insertion to .fault so revoke cannot race VMA insertion. */
	ret = drm_gem_create_mmap_offset(obj);
	if (ret)
		return ret;
	vma->vm_pgoff += drm_vma_node_start(&obj->vma_node);

#if defined(NV_RS_HAVE_VMA_FLAGS_SET_WORD)
	vma_flags_set_word(&vma->flags, VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP);
#elif defined(NV_RS_HAVE_VM_FLAGS_SET)
	vm_flags_set(vma, VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP);
#else
	vma->vm_flags |= VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP;
#endif
	vma->vm_page_prot = pgprot_writecombine(vm_get_page_prot(vma->vm_flags));
	vma->vm_ops = &nv_rs_vidmem_dmabuf_vm_ops;
	vma->vm_private_data = dmabuf;
	return 0;
}

static void nv_rs_vidmem_dmabuf_release(struct dma_buf *dmabuf)
{
	struct drm_gem_object *obj = dmabuf->priv;
	struct nv_rs_gem_object *nv_gem = obj ? to_nv_gem(obj) : NULL;
	struct nv_rs_vidmem_dmabuf_entry *entry, *matched = NULL;
	unsigned long flags;

	if (nv_gem) {
		spin_lock_irqsave(&nv_gem->vidmem_dmabuf_lock, flags);
		list_for_each_entry(entry, &nv_gem->vidmem_dmabufs, link) {
			if (entry->dmabuf == dmabuf) {
				list_del_init(&entry->link);
				matched = entry;
				break;
			}
		}
		spin_unlock_irqrestore(&nv_gem->vidmem_dmabuf_lock, flags);
	}
	if (matched) {
		nv_rs_dmabuf_ext_release(matched->priv);
		kfree(matched);
	}
	drm_gem_dmabuf_release(dmabuf);
}

static const struct dma_buf_ops nv_rs_vidmem_dmabuf_ops = {
	.attach        = nv_rs_vidmem_dmabuf_attach,
	.pin           = nv_rs_vidmem_dmabuf_pin,
	.unpin         = nv_rs_vidmem_dmabuf_unpin,
	.detach        = nv_rs_vidmem_dmabuf_detach,
	.map_dma_buf   = nv_rs_vidmem_map_dma_buf,
	.unmap_dma_buf = nv_rs_vidmem_unmap_dma_buf,
	.release       = nv_rs_vidmem_dmabuf_release,
	.mmap          = nv_rs_vidmem_dmabuf_mmap,
#ifdef NV_RS_HAVE_DRM_IOSYS_MAP
	.vmap          = drm_gem_dmabuf_vmap,
	.vunmap        = drm_gem_dmabuf_vunmap,
#endif
};

static struct dma_buf *nv_rs_gem_prime_export(struct drm_gem_object *obj, int flags)
{
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);

	if (nv_gem->is_fbdev_client)
		return ERR_PTR(-EOPNOTSUPP);
	if (nv_gem->kind == NV_RS_GEM_NVKMS) {
		struct nv_rs_kms_memory *mem;
		int idx;

		if (!nv_rs_kms_enter(nv_gem->nv_dev, &idx)) {
			nv_rs_kms_exit(idx);
			return ERR_PTR(-ENODEV);
		}
		mem = nv_gem->kms_mem;
		if (mem && mem->is_vidmem && !mem->pages) {
			DEFINE_DMA_BUF_EXPORT_INFO(exp);
			struct nv_rs_vidmem_dmabuf_entry *entry;
			struct nv_rs_dmabuf_priv *priv;
			struct dma_buf *dmabuf;
			unsigned long irq_flags;
			int ret;

			if (!nv_gem->nv_dev || !nv_gem->nv_dev->pdev ||
			    nv_rs_vidmem_is_bar1_revoked(mem)) {
				nv_rs_kms_exit(idx);
				return ERR_PTR(-ENODEV);
			}
			ret = drm_gem_create_mmap_offset(obj);
			if (ret) {
				nv_rs_kms_exit(idx);
				return ERR_PTR(ret);
			}
			entry = kzalloc(sizeof(*entry), GFP_KERNEL);
			if (!entry) {
				nv_rs_kms_exit(idx);
				return ERR_PTR(-ENOMEM);
			}
			exp.ops = &nv_rs_vidmem_dmabuf_ops;
			exp.size = obj->size;
			exp.flags = flags;
			exp.resv = obj->resv;
			exp.priv = obj;
			dmabuf = drm_gem_dmabuf_export(obj->dev, &exp);
			if (IS_ERR(dmabuf)) {
				kfree(entry);
				nv_rs_kms_exit(idx);
				return dmabuf;
			}
			mutex_lock(&mem->bar1_lock);
			if (mem->bar1_revoked || mem->bar1_suspended ||
			    mem->bar1_peer_suspended) {
				mutex_unlock(&mem->bar1_lock);
				kfree(entry);
#ifdef KBUILD_MODNAME
				nv_rs_drm_dmabuf_put(dmabuf);
#else
				dma_buf_put(dmabuf);
#endif
				nv_rs_kms_exit(idx);
				return ERR_PTR(-ENODEV);
			}
			priv = nv_rs_dmabuf_ext_register(
				nv_gem->nv_dev->pdev, dmabuf,
				(loff_t)drm_vma_node_start(&obj->vma_node) << PAGE_SHIFT,
				(loff_t)obj->size);
			if (IS_ERR(priv)) {
				mutex_unlock(&mem->bar1_lock);
				kfree(entry);
#ifdef KBUILD_MODNAME
				nv_rs_drm_dmabuf_put(dmabuf);
#else
				dma_buf_put(dmabuf);
#endif
				nv_rs_kms_exit(idx);
				return ERR_CAST(priv);
			}
			INIT_LIST_HEAD(&entry->put_link);
			entry->dmabuf = dmabuf;
			entry->priv = priv;
			spin_lock_irqsave(&nv_gem->vidmem_dmabuf_lock, irq_flags);
			list_add_tail(&entry->link, &nv_gem->vidmem_dmabufs);
			spin_unlock_irqrestore(&nv_gem->vidmem_dmabuf_lock, irq_flags);
			mutex_unlock(&mem->bar1_lock);
			nv_rs_kms_exit(idx);
			return dmabuf;
		}
		nv_rs_kms_exit(idx);
	}
	return drm_gem_prime_export(obj, flags);
}

static const struct drm_gem_object_funcs nv_rs_gem_object_funcs = {
	.free         = nv_rs_gem_free_object,
	.open         = nv_rs_gem_open_object,
	.close        = nv_rs_gem_close_object,
	.export       = nv_rs_gem_prime_export,
	.pin          = nv_rs_gem_pin,
	.get_sg_table = nv_rs_gem_get_sg_table,
#ifdef NV_RS_HAVE_DRM_IOSYS_MAP
	.vmap         = nv_rs_gem_vmap,
	.vunmap       = nv_rs_gem_vunmap,
#endif
	.mmap         = nv_rs_gem_mmap,
	.vm_ops       = &nv_rs_gem_vm_ops,
};

static struct nv_rs_gem_object *nv_rs_gem_create_nvkms_ext(
	struct nv_rs_drm_device *nv_dev, u64 size, u8 block_linear,
	u8 compressible, u32 flags, bool is_fbdev_client)
{
	struct nv_rs_kms_device *kms;
	struct nv_rs_kms_memory *mem;
	struct nv_rs_gem_object *nv_gem;
	struct sg_table *fbdev_sgt = NULL;
	int idx, ret;

	/* dumb_create and the fbdev buffer come here outside an nv_rs ioctl's drm_dev_enter() */
	kms = nv_rs_kms_enter(nv_dev, &idx);
	if (!kms) {
		nv_gem = ERR_PTR(-ENODEV);
		goto out;
	}

	mem = nv_kms.alloc_memory(kms, size, block_linear, compressible, flags);
	if (!mem) {
		nv_gem = ERR_PTR(-ENOMEM);
		goto out;
	}

	if ((flags & NV_RS_KMS_ALLOC_FORCE_SYSMEM) && !mem->is_vidmem) {
		bool need_scanout_sgt = !mem->no_scanout &&
					nv_rs_has_c97e_window(nv_dev);
		int sgt_err = -ENOMEM;

		if (mem->pages && nv_dev->pdev) {
			struct sg_table *sgt = drm_prime_pages_to_sg(
				nv_dev->dev, mem->pages, mem->page_count);

			if (IS_ERR(sgt)) {
				sgt_err = PTR_ERR(sgt);
			} else {
				int map_rc = dma_map_sgtable(&nv_dev->pdev->dev, sgt,
							     DMA_TO_DEVICE, 0);
				if (map_rc == 0 && sgt->nents == 1 && sgt->sgl &&
				    sg_dma_address(sgt->sgl) != 0) {
					fbdev_sgt = sgt;
					sgt_err = 0;
				} else {
					if (map_rc == 0) {
						nv_rs_free_fbdev_sgt(nv_dev, sgt);
					} else {
						sgt_err = map_rc;
						sg_free_table(sgt);
						kfree(sgt);
					}
				}
			}
		}
		if (need_scanout_sgt && !fbdev_sgt) {
			nv_kms.free_memory(kms, mem);
			nv_gem = ERR_PTR(sgt_err);
			goto out;
		}
	}

	nv_gem = kzalloc(sizeof(*nv_gem), GFP_KERNEL);
	if (!nv_gem) {
		nv_rs_free_fbdev_sgt(nv_dev, fbdev_sgt);
		nv_kms.free_memory(kms, mem);
		nv_gem = ERR_PTR(-ENOMEM);
		goto out;
	}

	nv_gem->nv_dev = nv_dev;
	nv_gem->kind = NV_RS_GEM_NVKMS;
	nv_gem->kms_mem = mem;
	nv_gem->fbdev_sgt = fbdev_sgt;
	nv_gem->is_fbdev_client = is_fbdev_client;
	if (is_fbdev_client)
		mutex_init(&nv_gem->fbdev_vmap_lock);
	spin_lock_init(&nv_gem->vidmem_dmabuf_lock);
	INIT_LIST_HEAD(&nv_gem->vidmem_dmabufs);
	nv_gem->base.funcs = &nv_rs_gem_object_funcs;

	ret = drm_gem_object_init(nv_dev->dev, &nv_gem->base, mem->size);
	if (ret) {
		if (is_fbdev_client)
			mutex_destroy(&nv_gem->fbdev_vmap_lock);
		nv_rs_free_fbdev_sgt(nv_dev, fbdev_sgt);
		nv_kms.free_memory(kms, mem);
		kfree(nv_gem);
		nv_gem = ERR_PTR(ret);
		goto out;
	}
	nv_rs_gem_track(nv_gem);
	if (is_fbdev_client)
		nv_rs_gem_attach_bar1_revoker_fn(nv_gem, nv_rs_fbdev_revoke_bar1,
						 nv_rs_fbdev_commit_bar1,
						 nv_rs_fbdev_restore_bar1);
	else
		nv_rs_gem_attach_bar1_revoker(nv_gem);
	drm_dev_get(nv_dev->dev);
out:
	nv_rs_kms_exit(idx);
	return nv_gem;
}

static struct nv_rs_gem_object *nv_rs_gem_create_nvkms(struct nv_rs_drm_device *nv_dev,
						       u64 size, u8 block_linear,
						       u8 compressible, u32 flags)
{
	return nv_rs_gem_create_nvkms_ext(nv_dev, size, block_linear,
					  compressible, flags, false);
}

static struct drm_gem_object *nv_rs_gem_prime_import_sg_table(
	struct drm_device *dev, struct dma_buf_attachment *attach,
	struct sg_table *sgt)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct nv_rs_gem_object *nv_gem;
	int ret;

	nv_gem = kzalloc(sizeof(*nv_gem), GFP_KERNEL);
	if (!nv_gem)
		return ERR_PTR(-ENOMEM);

	nv_gem->nv_dev = nv_dev;
	nv_gem->kind = NV_RS_GEM_DMABUF;
	nv_gem->import_sgt = sgt;
	nv_gem->base.funcs = &nv_rs_gem_object_funcs;

	ret = drm_gem_object_init(dev, &nv_gem->base, attach->dmabuf->size);
	if (ret) {
		kfree(nv_gem);
		return ERR_PTR(ret);
	}
	nv_rs_gem_track(nv_gem);
	drm_dev_get(dev);
	return &nv_gem->base;
}

/* =========================================================================
 * SEMSURF / Explicit Sync dma_fence & sync_file Implementation
 * ========================================================================= */

static const char *nv_rs_fence_driver_name(struct dma_fence *fence)
{
	(void)fence;
	return "NVIDIA";
}

static const char *nv_rs_fence_timeline_name(struct dma_fence *fence)
{
	(void)fence;
	return "nvidia.semsurf";
}

static void nv_rs_fence_release_work(struct work_struct *work)
{
	struct nv_rs_semsurf_fence *nf =
		container_of(work, struct nv_rs_semsurf_fence, release_work);

	if (nf->ctx_gem) {
		drm_gem_object_put(&nf->ctx_gem->base);
		nf->ctx_gem = NULL;
	}
	dma_fence_free(&nf->base);
	module_put(THIS_MODULE);
}

static void nv_rs_fence_release(struct dma_fence *fence)
{
	struct nv_rs_semsurf_fence *nf =
		container_of(fence, struct nv_rs_semsurf_fence, base);
	unsigned long flags;

	spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
	if (!list_empty(&nf->active_link))
		list_del_init(&nf->active_link);
	spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);

	if (nv_rs_fence_wq)
		queue_work(nv_rs_fence_wq, &nf->release_work);
	else
		nv_rs_fence_release_work(&nf->release_work);
}

static const struct dma_fence_ops nv_rs_semsurf_fence_ops = {
	.get_driver_name   = nv_rs_fence_driver_name,
	.get_timeline_name = nv_rs_fence_timeline_name,
	.release           = nv_rs_fence_release,
#ifndef NV_RS_HAVE_DMA_FENCE_INIT64
	.use_64bit_seqno   = true,
#endif
};

/*
 * The sequence number is the semaphore value the fence waits for, compared in 64 bits, as in stock (580.178.04
 * nvidia-drm-fence.c:1376, :1460): when the kernel merges fences of one context it keeps only the latest, which has to
 * be the one that completes last. PRIME fences also use their value (:370-372), and stock compares those in 32 bits.
 */
static void nv_rs_semsurf_fence_init(struct nv_rs_semsurf_fence *nf, u64 wait_value)
{
#ifdef NV_RS_HAVE_DMA_FENCE_INIT64
	dma_fence_init64(&nf->base, &nv_rs_semsurf_fence_ops, &nf->lock,
			 nf->ctx_gem->fence_ctx_id, wait_value);
#else
	dma_fence_init(&nf->base, &nv_rs_semsurf_fence_ops, &nf->lock,
		       nf->ctx_gem->fence_ctx_id, wait_value);
#endif
}

static void nv_rs_semsurf_waiter_fired(void *ctx, int err)
{
	struct nv_rs_semsurf_fence *nf = ctx;
	unsigned long flags;
	bool do_signal;
	bool cancel_timeout;

	spin_lock_irqsave(&nf->lock, flags);
	do_signal = !nf->done;
	cancel_timeout = nf->timeout_armed;
	nf->done = true;
	nf->waiter = NULL;
	spin_unlock_irqrestore(&nf->lock, flags);

	nv_rs_trace_semsurf(NV_RS_SEMSURF_FENCE_SIGNAL, nf->base.context, nf->sem_index,
			    nf->wait_value, nf->base.seqno, do_signal ? err : -EALREADY);
	if (do_signal) {
		if (err)
			dma_fence_set_error(&nf->base, err);
		dma_fence_signal(&nf->base);
	}
	if (cancel_timeout && cancel_delayed_work(&nf->timeout_work))
		dma_fence_put(&nf->base); /* Drop timeout_work ref. */
	dma_fence_put(&nf->base); /* Drop waiter ref. */
}

/*
 * Completes a fence whose waiter has not fired. `expired` = its timeout ran out (the delayed work
 * fired); otherwise the fence is forced complete (context close, or a timeout that could not be
 * armed), which the trace records as -ECANCELED and the log leaves alone.
 */
static void nv_rs_semsurf_force_complete(struct nv_rs_semsurf_fence *nf, bool expired)
{
	struct nv_rs_kms_semsurf_waiter *w;
	unsigned long flags;
	bool do_signal, reached;
	u64 value = 0;
	int rc = -ENODEV;

	/* The GPU may have finished while its callback is still queued. Stock
	 * __nv_drm_semsurf_ctx_process_completed checks the value before the
	 * deadline. The work reference keeps the context alive during this
	 * best-effort read. Never take the RM locks under the fence lock. */
	if (expired && nf->semsurf && !READ_ONCE(nf->done))
		rc = nv_kms.semsurf_read(nf->semsurf, nf->sem_index, &value);
	reached = !rc && value >= nf->wait_value;

	/* A callback that won during the read owns the result. */
	spin_lock_irqsave(&nf->lock, flags);
	do_signal = !nf->done;
	w = do_signal ? nf->waiter : NULL;
	nf->done = true;
	nf->waiter = NULL;
	spin_unlock_irqrestore(&nf->lock, flags);

	if (w && nf->semsurf && nv_kms.semsurf_cancel_waiter(nf->semsurf, w))
		dma_fence_put(&nf->base); /* Waiter unlinked before firing: drop waiter ref. */
	if (do_signal) {
		if (!reached)
			dma_fence_set_error(&nf->base, -ETIMEDOUT);
		dma_fence_signal(&nf->base);
	}
	if (do_signal && (!expired || reached))
		nv_rs_trace_semsurf(NV_RS_SEMSURF_FENCE_SIGNAL, nf->base.context, nf->sem_index,
				    nf->wait_value, nf->base.seqno, reached ? 0 : -ECANCELED);
	if (do_signal && expired && !reached) {
		char held[24] = "unknown";

		if (!rc)
			snprintf(held, sizeof(held), "%llu", value);
		/* A fence that only completes here stalls its client for the whole timeout. The
		 * status is the read's errno when the held value b is unknown. */
		nv_rs_trace_semsurf(NV_RS_SEMSURF_FENCE_TIMEOUT, nf->base.context, nf->sem_index,
				    nf->wait_value, value, rc ? rc : -ETIMEDOUT);
		NV_RS_WAIT_TIMEOUT("nvidia_rs_drm", true, nf->timeout_ms,
				   "semaphore surface fence %llu:%llu (index %llu reaching %llu, holds %s)",
				   nf->base.context, nf->base.seqno, nf->sem_index, nf->wait_value, held);
	}
	dma_fence_put(&nf->base); /* Drop timeout_work ref. */
}

/*
 * A semaphore-surface fence taken off nv_rs_active_fences to have its RM waiter cancelled is counted on its device, in
 * the same nv_rs_active_fences_lock section that takes it off, until the cancel is done (nv_rs_semsurf_cancel_done).
 * The GPU's removal finds every other fence of the device on the list, so after its own pass it waits for the count to
 * reach 0 before it closes the KMS client the waiters belong to (nv_rs_drm_detach_kms). Returns the device to give
 * back, NULL for a fence without one (PRIME fences poll host memory and have no RM waiter).
 */
static struct nv_rs_drm_device *nv_rs_semsurf_cancel_hold(struct nv_rs_semsurf_fence *nf)
{
	struct nv_rs_drm_device *nv_dev;

	lockdep_assert_held(&nv_rs_active_fences_lock);
	if (!nf->semsurf || !nf->ctx_gem || !nf->ctx_gem->nv_dev)
		return NULL;
	nv_dev = nf->ctx_gem->nv_dev;
	nv_dev->semsurf_cancels++;
	return nv_dev;
}

/* The cancel nv_rs_semsurf_cancel_hold counted is done. The wake-up happens under the lock, so a removal that sees the
 * count reach 0 (it reads it under the lock) can no longer find this caller touching the device. */
static void nv_rs_semsurf_cancel_done(struct nv_rs_drm_device *nv_dev)
{
	unsigned long flags;

	if (!nv_dev)
		return;
	spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
	if (!WARN_ON(!nv_dev->semsurf_cancels) && !--nv_dev->semsurf_cancels)
		wake_up_all(&nv_dev->semsurf_cancels_wq);
	spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);
}

static bool nv_rs_semsurf_cancels_idle(struct nv_rs_drm_device *nv_dev)
{
	unsigned long flags;
	bool idle;

	spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
	idle = !nv_dev->semsurf_cancels;
	spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);
	return idle;
}

static void nv_rs_semsurf_timeout_work(struct work_struct *work)
{
	nv_rs_semsurf_force_complete(container_of(work, struct nv_rs_semsurf_fence, timeout_work.work),
				     true);
}

static bool nv_rs_cancel_active_fences(struct nv_rs_gem_object *match_ctx)
{
	bool canceled = false;

	for (;;) {
		struct nv_rs_semsurf_fence *nf = NULL;
		struct nv_rs_semsurf_fence *cand, *tmp;
		struct nv_rs_drm_device *held = NULL;
		unsigned long flags;
		bool found = false;

		spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
		list_for_each_entry_safe(cand, tmp, &nv_rs_active_fences, active_link) {
			if (match_ctx && cand->ctx_gem != match_ctx)
				continue;
			list_del_init(&cand->active_link);
			found = true;
			if (dma_fence_get_rcu(&cand->base)) {
				nf = cand;
				held = nv_rs_semsurf_cancel_hold(nf);
				break;
			}
		}
		spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);
		if (!nf) {
			if (!found)
				break;
			continue;
		}
		canceled = true;
		if (cancel_delayed_work_sync(&nf->timeout_work))
			nv_rs_semsurf_force_complete(nf, false);
		dma_fence_put(&nf->base);
		nv_rs_semsurf_cancel_done(held);
	}
	return canceled;
}

/*
 * The GPU's removal (nv_rs_drm_detach_kms), before it closes the KMS device: the RM waiter of each armed semaphore-
 * surface fence of nv_dev is cancelled while the KMS client that holds it still exists, and the fence completes with
 * its timeout status, as the last close of its context completes it (nv_rs_gem_close_object). The KMS client's free
 * calls no waiter back, so a waiter left armed would make the fence's later timeout fail its cancel and keep the
 * waiter reference, and with it the fence, its context object and the module. PRIME fences poll host memory the
 * object keeps and are left to their poll (nv_rs_prime_fence_read_disowned).
 */
static void nv_rs_cancel_device_semsurf_fences(struct nv_rs_drm_device *nv_dev)
{
	for (;;) {
		struct nv_rs_semsurf_fence *nf = NULL;
		struct nv_rs_semsurf_fence *cand, *tmp;
		unsigned long flags;
		bool found = false;

		spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
		list_for_each_entry_safe(cand, tmp, &nv_rs_active_fences, active_link) {
			if (!cand->semsurf || !cand->ctx_gem || cand->ctx_gem->nv_dev != nv_dev)
				continue;
			list_del_init(&cand->active_link);
			found = true;
			if (dma_fence_get_rcu(&cand->base)) {
				nf = cand;
				break;
			}
		}
		spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);
		if (!nf) {
			if (!found)
				break;
			continue;
		}
		if (cancel_delayed_work_sync(&nf->timeout_work))
			nv_rs_semsurf_force_complete(nf, false);
		dma_fence_put(&nf->base);
	}
}

#define NV_RS_SEMSURF_FENCE_MAX_TIMEOUT_MS 5000U

/*
 * After the GPU's removal began. Page-backed memory is disowned, not freed (nv_rs_drm_detach_kms), and its kernel
 * mapping stays with the object until the object's final release, which a fence's reference on its context holds
 * off. The poll therefore goes on reading the semaphore the GPU last wrote: stock reads its context's mapping on every
 * channel event and signals a reached fence without an error (615.71.09 nvidia-drm-fence.c:172-203), and
 * nv_drm_remove() leaves its fence contexts alone. gem_lock orders the read after the removal's walk. Between the
 * removal's clearing of the KMS device and the walk reaching this object, system memory that the walk will disown
 * is in hand-off: neither path reads it yet, but it will become readable, so the poll keeps the fence pending. Once
 * the walk has passed without disowning it (it released the memory), or for video memory whose BAR1 mapping the
 * removal revokes, nothing is readable any more.
 */
enum nv_rs_prime_sem_read {
	NV_RS_PRIME_SEM_READ,
	NV_RS_PRIME_SEM_SUSPENDED,
	NV_RS_PRIME_SEM_HANDOFF,
	NV_RS_PRIME_SEM_GONE,
};

static enum nv_rs_prime_sem_read nv_rs_prime_fence_read_disowned(struct nv_rs_gem_object *ctx_gem,
								 u32 *out_val)
{
	struct nv_rs_drm_device *nv_dev = ctx_gem->nv_dev;
	struct nv_rs_kms_memory *mem;
	size_t byte_off = (size_t)ctx_gem->fence_sem_index * 16U;
	enum nv_rs_prime_sem_read ret = NV_RS_PRIME_SEM_GONE;

	if (!nv_dev)
		return NV_RS_PRIME_SEM_GONE;
	mutex_lock(&nv_dev->gem_lock);
	mem = ctx_gem->kms_mem;
	if (!mem || mem->is_vidmem) {
		ret = NV_RS_PRIME_SEM_GONE;
	} else if (ctx_gem->kms_disowned) {
		if (mem->kmap_addr && byte_off + sizeof(u32) <= mem->size) {
			*out_val = READ_ONCE(*(const u32 *)((const u8 *)mem->kmap_addr + byte_off));
			ret = NV_RS_PRIME_SEM_READ;
		}
	} else if (ctx_gem->tracked) {
		/* the walk has yet to reach this object */
		ret = NV_RS_PRIME_SEM_HANDOFF;
	}
	mutex_unlock(&nv_dev->gem_lock);
	return ret;
}

static enum nv_rs_prime_sem_read nv_rs_prime_fence_read_sem(struct nv_rs_gem_object *ctx_gem,
							    u32 *out_val)
{
	struct nv_rs_kms_memory *mem;
	size_t byte_off;
	enum nv_rs_prime_sem_read ok = NV_RS_PRIME_SEM_GONE;
	int idx;

	if (!ctx_gem || !out_val)
		return NV_RS_PRIME_SEM_GONE;
	/* the fence's poll work reads here too: the GPU's removal frees the KMS memory after waiting for the sections */
	if (!nv_rs_kms_enter(ctx_gem->nv_dev, &idx)) {
		nv_rs_kms_exit(idx);
		return nv_rs_prime_fence_read_disowned(ctx_gem, out_val);
	}
	mem = ctx_gem->kms_mem;
	if (!mem)
		goto out;
	byte_off = (size_t)ctx_gem->fence_sem_index * 16U;
	if (byte_off + sizeof(u32) > mem->size)
		goto out;
	if (mem->is_vidmem) {
		mutex_lock(&mem->bar1_lock);
		if (!mem->bar1_revoked && ctx_gem->prime_bar1_io) {
			if (mem->bar1_suspended) {
				ok = NV_RS_PRIME_SEM_SUSPENDED;
			} else {
				*out_val = readl(ctx_gem->prime_bar1_io + byte_off);
				ok = NV_RS_PRIME_SEM_READ;
			}
		}
		mutex_unlock(&mem->bar1_lock);
		goto out;
	}
	if (!mem->kmap_addr)
		goto out;
	*out_val = READ_ONCE(*(const u32 *)((const u8 *)mem->kmap_addr + byte_off));
	ok = NV_RS_PRIME_SEM_READ;
out:
	nv_rs_kms_exit(idx);
	return ok;
}

static void nv_rs_prime_poll_work(struct work_struct *work)
{
	struct nv_rs_semsurf_fence *nf =
		container_of(work, struct nv_rs_semsurf_fence, timeout_work.work);
	unsigned long flags;
	u32 sem_val = 0;
	enum nv_rs_prime_sem_read rd;
	bool done, readable, suspended, reached, timed_out;

	spin_lock_irqsave(&nf->lock, flags);
	done = nf->done;
	spin_unlock_irqrestore(&nf->lock, flags);
	if (done) {
		dma_fence_put(&nf->base);
		return;
	}

	rd = nv_rs_prime_fence_read_sem(nf->ctx_gem, &sem_val);
	readable = (rd == NV_RS_PRIME_SEM_READ);
	suspended = (rd == NV_RS_PRIME_SEM_SUSPENDED);
	reached = readable && sem_val >= nf->prime_thresh;
	timed_out = (readable || suspended) && !reached &&
		    time_after_eq(jiffies, nf->prime_deadline);
	/* a backing in the removal's hand-off is polled again, under the same exit and closing checks */
	if (rd == NV_RS_PRIME_SEM_GONE || reached || timed_out) {
		bool do_signal;

		spin_lock_irqsave(&nf->lock, flags);
		do_signal = !nf->done;
		nf->done = true;
		spin_unlock_irqrestore(&nf->lock, flags);
		if (do_signal) {
			if (!readable && !suspended)
				dma_fence_set_error(&nf->base, -ENODEV);
			else if (timed_out)
				dma_fence_set_error(&nf->base, -ETIMEDOUT);
			dma_fence_signal(&nf->base);
		}
		dma_fence_put(&nf->base); /* Drop poll/timeout_work ref. */
		return;
	}

	if (!nv_rs_fence_wq || nv_rs_drm_exiting ||
	    READ_ONCE(nf->ctx_gem->fence_ctx_closing) ||
	    READ_ONCE(nf->ctx_gem->fence_ctx_gen) != nf->ctx_gen ||
	    !queue_delayed_work(nv_rs_fence_wq, &nf->timeout_work,
				msecs_to_jiffies(1))) {
		nv_rs_semsurf_force_complete(nf, false);
	}
}

static struct dma_fence *nv_rs_create_prime_fence(struct nv_rs_gem_object *ctx_gem,
						  u32 sem_thresh)
{
	struct nv_rs_semsurf_fence *nf;
	unsigned long flags;
	u64 ctx_gen;
	bool ctx_closing;
	enum nv_rs_prime_sem_read rd;
	u32 sem_val = 0;

	if (!ctx_gem || ctx_gem->kind != NV_RS_GEM_PRIME_FENCE_CTX ||
	    !ctx_gem->kms_mem ||
	    (!ctx_gem->kms_mem->kmap_addr && !ctx_gem->kms_mem->is_vidmem))
		return ERR_PTR(-EINVAL);

	rd = nv_rs_prime_fence_read_sem(ctx_gem, &sem_val);
	if (rd == NV_RS_PRIME_SEM_SUSPENDED)
		return ERR_PTR(-EAGAIN);
	if (rd != NV_RS_PRIME_SEM_READ)
		return ERR_PTR(-ENODEV);

	if (!try_module_get(THIS_MODULE))
		return ERR_PTR(-ENODEV);

	nf = kzalloc(sizeof(*nf), GFP_KERNEL);
	if (!nf) {
		module_put(THIS_MODULE);
		return ERR_PTR(-ENOMEM);
	}

	spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
	ctx_gen = READ_ONCE(ctx_gem->fence_ctx_gen);
	ctx_closing = READ_ONCE(ctx_gem->fence_ctx_closing);
	spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);

	spin_lock_init(&nf->lock);
	INIT_LIST_HEAD(&nf->active_link);
	INIT_DELAYED_WORK(&nf->timeout_work, nv_rs_prime_poll_work);
	INIT_WORK(&nf->release_work, nv_rs_fence_release_work);
	drm_gem_object_get(&ctx_gem->base);
	nf->ctx_gem = ctx_gem;
	nf->ctx_gen = ctx_gen;
	nf->prime_thresh = sem_thresh;
	nf->sem_index = ctx_gem->fence_sem_index; /* For the traces. */
	nf->wait_value = sem_thresh;
	nf->prime_deadline = jiffies + msecs_to_jiffies(NV_RS_SEMSURF_FENCE_MAX_TIMEOUT_MS);
	nv_rs_semsurf_fence_init(nf, sem_thresh);

	if (sem_val >= sem_thresh) {
		nf->done = true;
		dma_fence_signal(&nf->base);
		return &nf->base;
	}

	dma_fence_get(&nf->base); /* Ref held by poll/timeout_work until signaled or canceled. */
	if (nv_rs_fence_wq && !ctx_closing &&
	    queue_delayed_work(nv_rs_fence_wq, &nf->timeout_work,
			       msecs_to_jiffies(1))) {
		bool closing;

		spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
		closing = READ_ONCE(ctx_gem->fence_ctx_closing) ||
			  READ_ONCE(ctx_gem->fence_ctx_gen) != ctx_gen;
		if (!closing && !READ_ONCE(nf->done))
			list_add_tail(&nf->active_link, &nv_rs_active_fences);
		spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);
		if (closing && cancel_delayed_work_sync(&nf->timeout_work))
			nv_rs_semsurf_force_complete(nf, false);
	} else {
		nv_rs_semsurf_force_complete(nf, false);
	}

	return &nf->base;
}

static struct dma_fence *nv_rs_create_semsurf_fence(struct nv_rs_gem_object *ctx_gem,
						    u64 wait_value,
						    u32 timeout_ms)
{
	struct nv_rs_semsurf_fence *nf;
	unsigned long flags;
	u64 ctx_gen;
	int rc;

	if (!ctx_gem || ctx_gem->kind != NV_RS_GEM_FENCE_CTX || !ctx_gem->semsurf)
		return ERR_PTR(-EINVAL);

	if (!try_module_get(THIS_MODULE))
		return ERR_PTR(-ENODEV);

	nf = kzalloc(sizeof(*nf), GFP_KERNEL);
	if (!nf) {
		module_put(THIS_MODULE);
		return ERR_PTR(-ENOMEM);
	}

	spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
	ctx_gen = READ_ONCE(ctx_gem->fence_ctx_gen);
	spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);

	spin_lock_init(&nf->lock);
	INIT_LIST_HEAD(&nf->active_link);
	INIT_DELAYED_WORK(&nf->timeout_work, nv_rs_semsurf_timeout_work);
	INIT_WORK(&nf->release_work, nv_rs_fence_release_work);
	drm_gem_object_get(&ctx_gem->base);
	nf->ctx_gem = ctx_gem;
	nf->ctx_gen = ctx_gen;
	nf->semsurf = ctx_gem->semsurf;
	nf->wait_value = wait_value;
	nf->sem_index = ctx_gem->fence_sem_index;
	nv_rs_semsurf_fence_init(nf, wait_value);

	dma_fence_get(&nf->base); /* Ref held by waiter until fired or canceled. */
	dma_fence_get(&nf->base); /* Ref held by timeout_work until fired or canceled. */
	rc = nv_kms.semsurf_register_waiter(ctx_gem->semsurf,
					    ctx_gem->fence_sem_index,
					    wait_value,
					    nv_rs_semsurf_waiter_fired,
					    nf, &nf->waiter);
	nv_rs_trace_semsurf(NV_RS_SEMSURF_FENCE_CREATE, nf->base.context, nf->sem_index,
			    wait_value, nf->base.seqno, rc);
	if (rc == 1) {
		/* Already signaled. */
		nf->done = true;
		dma_fence_signal(&nf->base);
		dma_fence_put(&nf->base); /* waiter ref */
		dma_fence_put(&nf->base); /* timeout_work ref */
		return &nf->base;
	}
	if (rc < 0) {
		nf->done = true;
		dma_fence_put(&nf->base); /* waiter ref */
		dma_fence_put(&nf->base); /* timeout_work ref */
		dma_fence_put(&nf->base); /* caller ref */
		return ERR_PTR(rc);
	}

	if (atomic_read(&ctx_gem->fence_signal_err) < 0) {
		int sig_err = atomic_xchg(&ctx_gem->fence_signal_err, 0);

		if (sig_err < 0) {
			struct nv_rs_kms_semsurf_waiter *w;

			spin_lock_irqsave(&nf->lock, flags);
			w = nf->waiter;
			nf->done = true;
			nf->waiter = NULL;
			spin_unlock_irqrestore(&nf->lock, flags);
			if (w && nv_kms.semsurf_cancel_waiter &&
			    nv_kms.semsurf_cancel_waiter(nf->semsurf, w))
				dma_fence_put(&nf->base); /* waiter ref */
			dma_fence_put(&nf->base); /* timeout_work ref */
			dma_fence_put(&nf->base); /* caller ref */
			return ERR_PTR(sig_err);
		}
	}

	if (timeout_ms == 0 || timeout_ms > NV_RS_SEMSURF_FENCE_MAX_TIMEOUT_MS)
		timeout_ms = NV_RS_SEMSURF_FENCE_MAX_TIMEOUT_MS;
	nf->timeout_ms = timeout_ms;

	{
		bool already_done;
		bool queued = false;

		spin_lock_irqsave(&nf->lock, flags);
		already_done = nf->done;
		if (!already_done) {
			if (nv_rs_fence_wq)
				queued = queue_delayed_work(nv_rs_fence_wq,
							    &nf->timeout_work,
							    msecs_to_jiffies(timeout_ms));
			else
				queued = schedule_delayed_work(&nf->timeout_work,
							       msecs_to_jiffies(timeout_ms));
			if (queued)
				nf->timeout_armed = true;
		}
		spin_unlock_irqrestore(&nf->lock, flags);

		if (already_done) {
			/* Waiter already fired before timeout_work was armed: drop timeout ref. */
			dma_fence_put(&nf->base);
		} else if (!queued) {
			nv_rs_semsurf_force_complete(nf, false);
		} else {
			bool closing;

			spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
			closing = READ_ONCE(ctx_gem->fence_ctx_closing) ||
				  READ_ONCE(ctx_gem->fence_ctx_gen) != ctx_gen;
			if (!closing && !READ_ONCE(nf->done))
				list_add_tail(&nf->active_link, &nv_rs_active_fences);
			spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);
			if (closing && cancel_delayed_work_sync(&nf->timeout_work))
				nv_rs_semsurf_force_complete(nf, false);
		}
	}
	return &nf->base;
}

static void nv_rs_semsurf_put_wcb(struct nv_rs_semsurf_wait_cb *wcb)
{
	if (refcount_dec_and_test(&wcb->refs)) {
		if (wcb->in_fence)
			dma_fence_put(wcb->in_fence);
		drm_gem_object_put(&wcb->ctx_gem->base);
		kfree(wcb);
		module_put(THIS_MODULE);
	}
}

static void nv_rs_semsurf_drop_wcb_if_queued(struct nv_rs_gem_object *ctx_gem,
					     struct nv_rs_semsurf_wait_cb *wcb)
{
	unsigned long flags;
	bool removed = false;

	mutex_lock(&ctx_gem->fence_signal_mutex);
	spin_lock_irqsave(&ctx_gem->fence_signal_lock, flags);
	if (!list_empty(&wcb->node)) {
		list_del_init(&wcb->node);
		removed = true;
	}
	spin_unlock_irqrestore(&ctx_gem->fence_signal_lock, flags);
	mutex_unlock(&ctx_gem->fence_signal_mutex);

	if (removed)
		nv_rs_semsurf_put_wcb(wcb);
}

static bool nv_rs_cancel_pending_waits(struct nv_rs_gem_object *match_ctx)
{
	bool canceled = false;

	for (;;) {
		struct nv_rs_semsurf_wait_cb *wcb = NULL;
		struct nv_rs_semsurf_wait_cb *cand, *tmp;
		unsigned long flags;

		spin_lock_irqsave(&nv_rs_pending_waits_lock, flags);
		list_for_each_entry_safe(cand, tmp, &nv_rs_pending_waits, pending_link) {
			if (match_ctx && cand->ctx_gem != match_ctx)
				continue;
			list_del_init(&cand->pending_link);
			refcount_inc(&cand->refs); /* Temporary ref keeping wcb & in_fence alive. */
			wcb = cand;
			break;
		}
		spin_unlock_irqrestore(&nv_rs_pending_waits_lock, flags);
		if (!wcb)
			break;

		/* Invoke dma_fence_remove_callback outside nv_rs_pending_waits_lock
		 * to preserve lock order with fence->lock in nv_rs_semsurf_wait_cb_fn. */
		if (wcb->in_fence && dma_fence_remove_callback(wcb->in_fence, &wcb->cb)) {
			canceled = true;
			nv_rs_semsurf_put_wcb(wcb); /* Drop callback ownership ref. */
		} else if (wcb->in_fence) {
			/* Callback already fired concurrently on another CPU; wait until
			 * it publishes its work/FIFO entry and drain it before returning. */
			wait_for_completion(&wcb->handoff_done);
#ifdef KBUILD_MODNAME
			flush_delayed_work(&wcb->signal_work);
#else
			flush_work(&wcb->signal_work);
#endif
			nv_rs_semsurf_drop_wcb_if_queued(wcb->ctx_gem, wcb);
		}
		nv_rs_semsurf_put_wcb(wcb); /* Drop temporary cancel ref. */
	}
	return canceled;
}

static void nv_rs_semsurf_drop_wait_list(struct list_head *drop)
{
	struct nv_rs_semsurf_wait_cb *wcb, *tmp;

	list_for_each_entry_safe(wcb, tmp, drop, node) {
		list_del_init(&wcb->node);
		nv_rs_semsurf_put_wcb(wcb);
	}
}

static void nv_rs_semsurf_drop_queued(struct nv_rs_gem_object *ctx_gem)
{
	LIST_HEAD(drop);
	unsigned long flags;

	mutex_lock(&ctx_gem->fence_signal_mutex);
	spin_lock_irqsave(&ctx_gem->fence_signal_lock, flags);
	list_splice_init(&ctx_gem->fence_signal_list, &drop);
	spin_unlock_irqrestore(&ctx_gem->fence_signal_lock, flags);
	mutex_unlock(&ctx_gem->fence_signal_mutex);

	if (!list_empty(&drop))
		nv_rs_semsurf_drop_wait_list(&drop);
}

static int nv_rs_semsurf_signal_retry(struct nv_rs_gem_object *ctx_gem,
				      struct nv_rs_kms_semsurf *semsurf,
				      u64 index, u64 pre, u64 value)
{
	int attempt, rc = -EINVAL;

	if (!semsurf || pre >= value)
		return -EINVAL;
	for (attempt = 0; attempt < 20; attempt++) {
		rc = nv_rs_kms_semsurf_advance(semsurf, index, pre, value);
		if (rc != -EAGAIN || nv_rs_drm_exiting ||
		    (ctx_gem && READ_ONCE(ctx_gem->fence_ctx_closing)))
			return rc;
		usleep_range(100, 300);
	}
	return rc;
}

static void nv_rs_semsurf_drain_pending(struct nv_rs_gem_object *ctx_gem)
{
	lockdep_assert_held(&ctx_gem->fence_signal_mutex);
	for (;;) {
		struct nv_rs_semsurf_wait_cb *wcb = NULL;
		unsigned long flags;
		bool drop_only = false;
		int rc;

		spin_lock_irqsave(&ctx_gem->fence_signal_lock, flags);
		if (!list_empty(&ctx_gem->fence_signal_list)) {
			wcb = list_first_entry(&ctx_gem->fence_signal_list,
					       struct nv_rs_semsurf_wait_cb, node);
			list_del_init(&wcb->node);
			drop_only = wcb->drop_only ||
				    READ_ONCE(ctx_gem->fence_ctx_closing) ||
				    READ_ONCE(ctx_gem->fence_ctx_gen) != wcb->ctx_gen ||
				    nv_rs_drm_exiting;
		}
		spin_unlock_irqrestore(&ctx_gem->fence_signal_lock, flags);
		if (!wcb)
			break;
		if (!drop_only) {
			rc = nv_rs_semsurf_signal_retry(ctx_gem, wcb->semsurf, wcb->index,
							wcb->pre_wait_value,
							wcb->post_wait_value);
			nv_rs_trace_semsurf(NV_RS_SEMSURF_WAIT_FIRE, ctx_gem->fence_ctx_id, wcb->index,
					    wcb->post_wait_value, 0, rc);
			if (rc == -ENOMEM || rc == -EAGAIN) {
				/* Keep the list ref until registration succeeds or last
				 * close drains it. Back off outside the signal mutex. */
				unsigned int delay = READ_ONCE(wcb->retry_us);

				spin_lock_irqsave(&ctx_gem->fence_signal_lock, flags);
				if (!ctx_gem->fence_ctx_closing && !nv_rs_drm_exiting &&
				    ctx_gem->fence_ctx_gen == wcb->ctx_gen && nv_rs_fence_wq) {
					if (delay < 16000)
						WRITE_ONCE(wcb->retry_us, delay ? delay * 2 : 1000);
					list_add_tail(&wcb->node, &ctx_gem->fence_signal_list);
					refcount_inc(&wcb->refs);
#ifdef KBUILD_MODNAME
					if (!queue_delayed_work(nv_rs_fence_wq, &wcb->signal_work, 0))
#else
					if (!queue_work(nv_rs_fence_wq, &wcb->signal_work))
#endif
						refcount_dec(&wcb->refs);
					spin_unlock_irqrestore(&ctx_gem->fence_signal_lock, flags);
					return;
				}
				spin_unlock_irqrestore(&ctx_gem->fence_signal_lock, flags);
			} else if (rc < 0) {
				pr_err_ratelimited("nvidia_rs_drm: deferred semsurf_signal failed (rc=%d, index=%llu, val=%llu)\n",
						   rc, wcb->index, wcb->post_wait_value);
				atomic_cmpxchg(&ctx_gem->fence_signal_err, 0, rc);
			}
		}
		nv_rs_semsurf_put_wcb(wcb);
	}
}

static void nv_rs_semsurf_wait_cb_work(struct work_struct *work)
{
#ifdef KBUILD_MODNAME
	struct nv_rs_semsurf_wait_cb *wcb =
		container_of(to_delayed_work(work), struct nv_rs_semsurf_wait_cb, signal_work);
#else
	struct nv_rs_semsurf_wait_cb *wcb =
		container_of(work, struct nv_rs_semsurf_wait_cb, signal_work);
#endif
	struct nv_rs_gem_object *ctx_gem = wcb->ctx_gem;
	unsigned int delay = READ_ONCE(wcb->retry_us);

	if (delay && !READ_ONCE(ctx_gem->fence_ctx_closing))
		usleep_range(delay, delay + 500);
	mutex_lock(&ctx_gem->fence_signal_mutex);
	nv_rs_semsurf_drain_pending(ctx_gem);
	mutex_unlock(&ctx_gem->fence_signal_mutex);
	nv_rs_semsurf_put_wcb(wcb);
}

static void nv_rs_semsurf_wait_cb_fn(struct dma_fence *fence,
				     struct dma_fence_cb *cb)
{
	struct nv_rs_semsurf_wait_cb *wcb =
		container_of(cb, struct nv_rs_semsurf_wait_cb, cb);
	struct nv_rs_gem_object *ctx_gem = wcb->ctx_gem;
	unsigned long flags;
	bool closing;
	bool queued;

	(void)fence;
	/* Never call nv_rs_kms_semsurf_advance or drm_gem_object_put inside a
	 * dma_fence callback (runs with fence->lock held / IRQ context).
	 * Keep wcb tracked under nv_rs_pending_waits_lock across removing
	 * pending_link, checking fence_ctx_closing/gen, enqueuing onto the
	 * context FIFO, and queueing signal_work so nv_rs_gem_close_object
	 * cannot slip between pending_link removal and work publication. */
	spin_lock_irqsave(&nv_rs_pending_waits_lock, flags);
	spin_lock(&ctx_gem->fence_signal_lock);
	wcb->fired = true;
	if (!list_empty(&wcb->pending_link))
		list_del_init(&wcb->pending_link);
	closing = READ_ONCE(ctx_gem->fence_ctx_closing) ||
		  READ_ONCE(ctx_gem->fence_ctx_gen) != wcb->ctx_gen ||
		  nv_rs_drm_exiting;
	wcb->drop_only = closing;
	refcount_inc(&wcb->refs);
	list_add_tail(&wcb->node, &ctx_gem->fence_signal_list);
#ifdef KBUILD_MODNAME
	queued = queue_delayed_work(nv_rs_fence_wq ? nv_rs_fence_wq : NV_RS_SYSTEM_PERCPU_WQ,
				    &wcb->signal_work, 0);
#else
	if (nv_rs_fence_wq)
		queued = queue_work(nv_rs_fence_wq, &wcb->signal_work);
	else
		queued = schedule_work(&wcb->signal_work);
#endif
	if (!queued) {
		/* Keep wcb on fence_signal_list with its list ref (refs >= 2 while
		 * fence_signal_lock is held) so drain_pending / drop_queued drops
		 * the final ref safely in process context. */
		refcount_dec(&wcb->refs);
	}
	complete_all(&wcb->handoff_done);
	spin_unlock(&ctx_gem->fence_signal_lock);
	spin_unlock_irqrestore(&nv_rs_pending_waits_lock, flags);
}

/* =========================================================================
 * All 24 DRM_IOCTL_NVIDIA_* Handlers (Exact 580.178.04 ABI), plus 0x1d and 0x1e of 620.73.04
 * ========================================================================= */

/* Stock 580.178.04 only allocates nv_dev->pDevice and sets DRIVER_MODESET when
 * modeset=1 (nvidia-drm-drv.c:684, 1947). Every modeset-gated ioctl uses this
 * single predicate inside drm_dev_enter(). */
static inline bool nv_rs_drm_modeset_ready(const struct nv_rs_drm_device *nv_dev)
{
	return modeset && nv_dev && nv_dev->kms_dev != NULL;
}

static inline int nv_rs_drm_enter_modeset_err(struct drm_device *dev, int *idx,
					      int disabled_err)
{
	if (!drm_dev_enter(dev, idx))
		return -ENODEV;
	if (!nv_rs_drm_modeset_ready(to_nv_drm_dev(dev))) {
		drm_dev_exit(*idx);
		return disabled_err;
	}
	return 0;
}

static inline int nv_rs_drm_enter_modeset(struct drm_device *dev, int *idx)
{
	return nv_rs_drm_enter_modeset_err(dev, idx, -EOPNOTSUPP);
}

static int nv_rs_ioctl_get_dev_info(struct drm_device *dev, void *data,
				    struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_get_dev_info_params *p = data;
	int idx;

	(void)file_priv;
	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	if (!dev->primary) {
		drm_dev_exit(idx);
		return -ENOENT;
	}

	memset(p, 0, sizeof(*p));
	p->gpu_id = nv_dev->gpu_id;
	p->mig_device = 0;
	p->primary_index = (u32)dev->primary->index;
	if (nv_rs_drm_modeset_ready(nv_dev)) {
		p->supports_alloc = 1;
		p->generic_page_kind = nv_dev->caps.generic_page_kind;
		p->page_kind_generation = nv_dev->caps.page_kind_generation;
		p->sector_layout = nv_dev->caps.sector_layout;
		p->supports_sync_fd = 1;
		p->supports_semsurf = 1;
	}
	drm_dev_exit(idx);
	return 0;
}

static int nv_rs_ioctl_get_client_capability(struct drm_device *dev, void *data,
					     struct drm_file *file_priv)
{
	struct drm_nvidia_get_client_capability_params *p = data;

	(void)dev;
	switch (p->capability) {
#ifdef DRM_CLIENT_CAP_STEREO_3D
	case DRM_CLIENT_CAP_STEREO_3D:
		p->value = file_priv->stereo_allowed ? 1 : 0;
		return 0;
#endif
#ifdef DRM_CLIENT_CAP_UNIVERSAL_PLANES
	case DRM_CLIENT_CAP_UNIVERSAL_PLANES:
		p->value = file_priv->universal_planes ? 1 : 0;
		return 0;
#endif
#ifdef DRM_CLIENT_CAP_ATOMIC
	case DRM_CLIENT_CAP_ATOMIC:
		p->value = file_priv->atomic ? 1 : 0;
		return 0;
#endif
	default:
		return -EINVAL;
	}
}

static int nv_rs_ioctl_get_drm_file_unique_id(struct drm_device *dev, void *data,
					      struct drm_file *file_priv)
{
	struct drm_nvidia_get_drm_file_unique_id_params *p = data;
	struct nv_rs_drm_file_priv *fp = file_priv->driver_priv;

	(void)dev;
	p->id = fp ? fp->unique_id : 0;
	return 0;
}

static int nv_rs_ioctl_dmabuf_supported(struct drm_device *dev, void *data,
					struct drm_file *file_priv)
{
	int idx, ret;

	(void)data;
	(void)file_priv;
	ret = nv_rs_drm_enter_modeset_err(dev, &idx, -EINVAL);
	if (!ret)
		drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_fence_supported(struct drm_device *dev, void *data,
				       struct drm_file *file_priv)
{
	return nv_rs_ioctl_dmabuf_supported(dev, data, file_priv);
}

extern int nv_rs_drm_validate_gem_alloc_nvkms(u8 modeset_enabled, u16 pad0, u32 pad1,
					      u64 memory_size, u64 page_size,
					      u64 *out_aligned_size);
extern int nv_rs_drm_validate_gem_import_userspace(u64 address, u64 size, u64 page_size,
						   u64 *out_pages_count);
extern int nv_rs_drm_validate_gem_export_dmabuf(u8 modeset_enabled, u32 pad, u32 obj_type,
						u64 nvkms_params_ptr, u64 nvkms_params_size);
extern int nv_rs_drm_validate_semsurf_export_to_syncobj_point(u8 modeset_enabled, u32 ctx_type,
							      u8 syncobj_found);
extern int nv_rs_drm_validate_syncobj_get_syncfd(u8 modeset_enabled, u8 syncobj_found);

static int nv_rs_ioctl_gem_alloc_nvkms_memory(struct drm_device *dev, void *data,
					      struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_gem_alloc_nvkms_memory_params *p = data;
	struct nv_rs_gem_object *nv_gem;
	u64 aligned_size = 0;
	int idx, ret;

	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;
	ret = nv_rs_drm_validate_gem_alloc_nvkms(1, p->__pad0, p->__pad1,
						 p->memory_size, PAGE_SIZE, &aligned_size);
	if (ret)
		goto out_exit;

	/* The placement flags are nvdriver's own; stock ignores unknown bits. Userspace
	 * cannot ask for FORCE_SYSMEM or STATIC_BAR1 here any more: this ioctl used to
	 * pass them through, so a caller that set them gets the default placement. */
	nv_gem = nv_rs_gem_create_nvkms(nv_dev, aligned_size,
					p->block_linear, p->compressible,
					p->flags & ~(NV_RS_KMS_ALLOC_FORCE_SYSMEM |
						     NV_RS_KMS_ALLOC_STATIC_BAR1));
	if (IS_ERR(nv_gem)) {
		ret = PTR_ERR(nv_gem);
		goto out_exit;
	}

	ret = drm_gem_handle_create(file_priv, &nv_gem->base, &p->handle);
	if (ret == 0)
		p->compressible = nv_gem->kms_mem ? nv_gem->kms_mem->compressible : 0;
	drm_gem_object_put(&nv_gem->base);
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_gem_import_nvkms_memory(struct drm_device *dev, void *data,
					       struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_gem_import_nvkms_memory_params *p = data;
	struct nv_rs_kms_memory *mem;
	struct nv_rs_gem_object *nv_gem;
	u64 import_id = 0;
	bool by_fd = false;
	int idx, ret;

	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;
	if (p->mem_size == 0) {
		ret = -EINVAL;
		goto out_exit;
	}

	if (p->nvkms_params_ptr && p->nvkms_params_size == 28U && nv_kms.import_memory_fd) {
		/* Exact 580.178.04 NvKmsKapiPrivImportMemoryParams (0x1c bytes,
		 * nvkms-kapi-private.h:36-55): +0x00 int memFd, +0x04 u32 layout,
		 * +0x08..+0x10 u32 log2GobsPerBlock.{x,y,z}, +0x14 u32 pitchInBlocks,
		 * +0x18 u8 genericMemory. */
		u8 raw[28];
		u32 export_fd = 0;
		u32 surf_layout = 0;
		u32 log2_y = 0;
		u32 pitch_in_blocks = 0;

		by_fd = true;
		if (copy_from_user(raw, (void __user *)(uintptr_t)p->nvkms_params_ptr,
				   sizeof(raw))) {
			ret = -EFAULT;
			goto out_exit;
		}
		memcpy(&export_fd, raw, sizeof(export_fd));
		memcpy(&surf_layout, raw + 0x04, sizeof(surf_layout));
		memcpy(&log2_y, raw + 0x0c, sizeof(log2_y));
		memcpy(&pitch_in_blocks, raw + 0x14, sizeof(pitch_in_blocks));
		mem = nv_kms.import_memory_fd(nv_dev->kms_dev, export_fd,
					      p->mem_size, raw[0x18]);
		if (mem) {
			mem->has_surface_params = 1;
			mem->surface_layout = surf_layout;
			mem->log2_gobs_per_block_y = log2_y;
			mem->pitch_in_blocks = pitch_in_blocks;
			if (surf_layout == NV_RS_SURFACE_LAYOUT_BLOCK_LINEAR)
				mem->block_linear = 1;
			else if (surf_layout == NV_RS_SURFACE_LAYOUT_PITCH)
				mem->block_linear = 0;
		}
	} else {
		if (p->nvkms_params_ptr && p->nvkms_params_size >= sizeof(u64)) {
			if (copy_from_user(&import_id,
					   (void __user *)(uintptr_t)p->nvkms_params_ptr,
					   sizeof(import_id))) {
				ret = -EFAULT;
				goto out_exit;
			}
		}
		mem = nv_kms.import_memory(nv_dev->kms_dev, import_id, p->mem_size);
	}
	if (!mem) {
		ret = by_fd ? -ENOMEM : -ENOENT;
		goto out_exit;
	}

	nv_gem = kzalloc(sizeof(*nv_gem), GFP_KERNEL);
	if (!nv_gem) {
		nv_kms.free_memory(nv_dev->kms_dev, mem);
		ret = -ENOMEM;
		goto out_exit;
	}
	nv_gem->nv_dev = nv_dev;
	nv_gem->kind = NV_RS_GEM_NVKMS;
	nv_gem->kms_mem = mem;
	spin_lock_init(&nv_gem->vidmem_dmabuf_lock);
	INIT_LIST_HEAD(&nv_gem->vidmem_dmabufs);
	nv_gem->base.funcs = &nv_rs_gem_object_funcs;

	ret = drm_gem_object_init(dev, &nv_gem->base, mem->size);
	if (ret) {
		nv_kms.free_memory(nv_dev->kms_dev, mem);
		kfree(nv_gem);
		goto out_exit;
	}
	nv_rs_gem_track(nv_gem);
	nv_rs_gem_attach_bar1_revoker(nv_gem);
	drm_dev_get(dev);

	ret = drm_gem_handle_create(file_priv, &nv_gem->base, &p->handle);
	drm_gem_object_put(&nv_gem->base);
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_gem_import_userspace_memory(struct drm_device *dev,
						   void *data,
						   struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_gem_import_userspace_memory_params *p = data;
	struct nv_rs_gem_object *nv_gem;
	struct mm_struct *mm = current->mm;
	u64 pages_count_u64 = 0;
	unsigned long nr_pages;
	unsigned long lock_limit;
	s64 new_pinned;
	struct page **pages;
	long pinned;
	int idx, ret;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	if (!mm) {
		drm_dev_exit(idx);
		return -EINVAL;
	}
	ret = nv_rs_drm_validate_gem_import_userspace(p->address, p->size, PAGE_SIZE,
						      &pages_count_u64);
	if (ret) {
		drm_dev_exit(idx);
		return ret;
	}
	nr_pages = (unsigned long)pages_count_u64;

	lock_limit = rlimit(RLIMIT_MEMLOCK) >> PAGE_SHIFT;
	new_pinned = atomic64_add_return(nr_pages, &mm->pinned_vm);
	if (new_pinned > (s64)lock_limit && !capable(CAP_IPC_LOCK)) {
		atomic64_sub(nr_pages, &mm->pinned_vm);
		drm_dev_exit(idx);
		return -ENOMEM;
	}

	pages = kvcalloc(nr_pages, sizeof(struct page *), GFP_KERNEL);
	if (!pages) {
		atomic64_sub(nr_pages, &mm->pinned_vm);
		drm_dev_exit(idx);
		return -ENOMEM;
	}

#ifdef KBUILD_MODNAME
	mmap_read_lock(current->mm);
#if LINUX_VERSION_CODE >= KERNEL_VERSION(6, 5, 0)
	pinned = pin_user_pages((unsigned long)p->address, (unsigned long)nr_pages,
				FOLL_WRITE | FOLL_LONGTERM, pages);
#else
	pinned = pin_user_pages((unsigned long)p->address, (unsigned long)nr_pages,
				FOLL_WRITE | FOLL_LONGTERM, pages, NULL);
#endif
	mmap_read_unlock(current->mm);
#else
	pinned = pin_user_pages_fast((unsigned long)p->address, (int)nr_pages,
				     FOLL_WRITE | FOLL_LONGTERM, pages);
#endif
	if (pinned < 0 || (unsigned long)pinned != nr_pages) {
		if (pinned > 0)
			unpin_user_pages(pages, (unsigned long)pinned);
		kvfree(pages);
		atomic64_sub(nr_pages, &mm->pinned_vm);
		drm_dev_exit(idx);
		return (pinned < 0) ? (int)pinned : -EFAULT;
	}

	nv_gem = kzalloc(sizeof(*nv_gem), GFP_KERNEL);
	if (!nv_gem) {
		unpin_user_pages(pages, nr_pages);
		kvfree(pages);
		atomic64_sub(nr_pages, &mm->pinned_vm);
		drm_dev_exit(idx);
		return -ENOMEM;
	}
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_MM_REF)
	mmgrab(mm);
	nv_gem->pinned_mm = mm;
#else
	/* Without mmgrab/mmdrop (__mmdrop is EXPORT_SYMBOL_GPL), release the
	 * accounting charge now so mm->pinned_vm never leaks on GEM destroy. */
	atomic64_sub(nr_pages, &mm->pinned_vm);
	nv_gem->pinned_mm = NULL;
#endif
	nv_gem->nv_dev = nv_dev;
	nv_gem->kind = NV_RS_GEM_USERMEMORY;
	nv_gem->user_pages = pages;
	nv_gem->user_pages_count = nr_pages;
	nv_gem->base.funcs = &nv_rs_gem_object_funcs;

	ret = drm_gem_object_init(dev, &nv_gem->base, p->size);
	if (ret) {
		unpin_user_pages(pages, nr_pages);
		kvfree(pages);
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_MM_REF)
		atomic64_sub(nr_pages, &mm->pinned_vm);
		mmdrop(mm);
#endif
		kfree(nv_gem);
		drm_dev_exit(idx);
		return ret;
	}
	nv_rs_gem_track(nv_gem);
	drm_dev_get(dev);

	ret = drm_gem_handle_create(file_priv, &nv_gem->base, &p->handle);
	drm_gem_object_put(&nv_gem->base);
	drm_dev_exit(idx);
	return ret;
}

extern bool nv_rs_rmapi_sgt_needs_sync(struct pci_dev *pdev,
				       const struct sg_table *sgt,
				       struct page *const *pages,
				       u32 page_count);

struct nv_rs_drm_nvkms_sgt_rel {
	struct drm_gem_object *obj;
	struct device *dma_dev;
	struct sg_table *sgt;
};

static void nv_rs_drm_nvkms_sgt_release(void *priv)
{
	struct nv_rs_drm_nvkms_sgt_rel *rel = priv;

	if (!rel)
		return;
	if (rel->sgt) {
		if (rel->dma_dev)
			dma_unmap_sgtable(rel->dma_dev, rel->sgt,
					  DMA_BIDIRECTIONAL, 0);
		sg_free_table(rel->sgt);
		kfree(rel->sgt);
	}
	if (rel->obj)
		drm_gem_object_put(rel->obj);
	kfree(rel);
}

static int nv_rs_export_nvkms_sysmem_pages(struct drm_device *dev,
					   struct nv_rs_drm_device *nv_dev,
					   struct drm_gem_object *obj,
					   struct nv_rs_gem_object *nv_gem,
					   u32 export_fd)
{
	struct nv_rs_drm_nvkms_sgt_rel *rel;
	struct sg_table *sgt;
	int ret;

	if (!nv_kms.export_dmabuf_sgt_fd)
		return -EOPNOTSUPP;
	if (!nv_dev->kms_dev || !nv_dev->pdev ||
	    obj->size == 0 || (obj->size & (PAGE_SIZE - 1)))
		return -EINVAL;

	rel = kzalloc(sizeof(*rel), GFP_KERNEL);
	if (!rel)
		return -ENOMEM;

	sgt = drm_prime_pages_to_sg(dev, nv_gem->kms_mem->pages,
				    nv_gem->kms_mem->page_count);
	if (IS_ERR(sgt)) {
		kfree(rel);
		return PTR_ERR(sgt);
	}

	ret = dma_map_sgtable(&nv_dev->pdev->dev, sgt, DMA_BIDIRECTIONAL, 0);
	if (ret) {
		sg_free_table(sgt);
		kfree(sgt);
		kfree(rel);
		return ret;
	}

	if (nv_rs_rmapi_sgt_needs_sync(nv_dev->pdev, sgt,
				       nv_gem->kms_mem->pages,
				       nv_gem->kms_mem->page_count)) {
		ret = -EOPNOTSUPP;
		goto err_unmap;
	}

	if (!try_module_get(THIS_MODULE)) {
		ret = -ENODEV;
		goto err_unmap;
	}

	drm_gem_object_get(obj);
	rel->obj = obj;
	rel->dma_dev = &nv_dev->pdev->dev;
	rel->sgt = sgt;
	return nv_kms.export_dmabuf_sgt_fd(nv_dev->kms_dev, sgt, obj->size,
					   export_fd,
					   nv_rs_drm_nvkms_sgt_release, rel,
					   THIS_MODULE);

err_unmap:
	dma_unmap_sgtable(&nv_dev->pdev->dev, sgt, DMA_BIDIRECTIONAL,
			  DMA_ATTR_SKIP_CPU_SYNC);
	sg_free_table(sgt);
	kfree(sgt);
	kfree(rel);
	return ret;
}

static int nv_rs_ioctl_gem_export_nvkms_memory(struct drm_device *dev, void *data,
					       struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_gem_export_nvkms_memory_params *p = data;
	struct drm_gem_object *obj;
	struct nv_rs_gem_object *nv_gem;
	u64 export_id = 0;
	int idx, ret = 0;

	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;
	obj = drm_gem_object_lookup(file_priv, p->handle);
	if (!obj) {
		drm_dev_exit(idx);
		return -ENOENT;
	}
	nv_gem = to_nv_gem(obj);
	if (nv_gem->kind != NV_RS_GEM_NVKMS || !nv_gem->kms_mem) {
		ret = -EINVAL;
		goto out;
	}
	if (p->nvkms_params_ptr && p->nvkms_params_size == sizeof(u32)) {
		u32 export_fd = 0;

		if (copy_from_user(&export_fd,
				   (void __user *)(uintptr_t)p->nvkms_params_ptr,
				   sizeof(export_fd))) {
			ret = -EFAULT;
			goto out;
		}
		if (nv_gem->kms_mem->rm_mem_handle == 0 &&
		    !nv_gem->kms_mem->is_vidmem &&
		    nv_gem->kms_mem->pages &&
		    nv_gem->kms_mem->page_count > 0)
			ret = nv_rs_export_nvkms_sysmem_pages(dev, nv_dev, obj,
							      nv_gem, export_fd);
		else if (nv_kms.export_memory_fd)
			ret = nv_kms.export_memory_fd(nv_dev->kms_dev,
						      nv_gem->kms_mem, export_fd);
		else
			ret = -EOPNOTSUPP;
		goto out;
	}
	ret = nv_kms.export_memory(nv_dev->kms_dev, nv_gem->kms_mem, &export_id);
	if (ret == 0 && p->nvkms_params_ptr && p->nvkms_params_size >= sizeof(export_id)) {
		if (copy_to_user((void __user *)(uintptr_t)p->nvkms_params_ptr,
				 &export_id, sizeof(export_id)))
			ret = -EFAULT;
	}
out:
	drm_gem_object_put(obj);
	drm_dev_exit(idx);
	return ret;
}

static void nv_rs_drm_gem_ext_release(void *priv)
{
	struct drm_gem_object *obj = priv;

	if (obj)
		drm_gem_object_put(obj);
}

static int nv_rs_ioctl_gem_export_dmabuf_memory(struct drm_device *dev,
						void *data,
						struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_gem_export_dmabuf_memory_params *p = data;
	struct drm_gem_object *obj;
	struct nv_rs_gem_object *nv_gem;
	u32 export_fd = 0;
	u32 obj_type;
	int idx, ret = 0;

	ret = nv_rs_drm_enter_modeset_err(dev, &idx, -EINVAL);
	if (ret)
		return ret;
	if (p->__pad != 0) {
		drm_dev_exit(idx);
		return -EINVAL;
	}
	obj = drm_gem_object_lookup(file_priv, p->handle);
	if (!obj) {
		drm_dev_exit(idx);
		return -ENOENT;
	}
	nv_gem = to_nv_gem(obj);
	switch (nv_gem->kind) {
	case NV_RS_GEM_NVKMS:
		obj_type = NV_GEM_OBJECT_NVKMS;
		break;
	case NV_RS_GEM_DMABUF:
		obj_type = NV_GEM_OBJECT_DMABUF;
		break;
	case NV_RS_GEM_USERMEMORY:
		obj_type = NV_GEM_OBJECT_USERMEMORY;
		break;
	default:
		obj_type = NV_GEM_OBJECT_UNKNOWN;
		break;
	}

	ret = nv_rs_drm_validate_gem_export_dmabuf(1, p->__pad, obj_type,
						   p->nvkms_params_ptr, p->nvkms_params_size);
	if (ret)
		goto out;
	if (!p->nvkms_params_ptr || p->nvkms_params_size != sizeof(u32) ||
	    !nv_dev->kms_dev || !nv_gem->import_sgt || !nv_gem->import_sgt->sgl ||
	    obj->size == 0 || (obj->size & (PAGE_SIZE - 1))) {
		ret = -EINVAL;
		goto out;
	}
	if (copy_from_user(&export_fd,
			   (void __user *)(uintptr_t)p->nvkms_params_ptr,
			   sizeof(export_fd))) {
		ret = -EFAULT;
		goto out;
	}
	if (!nv_kms.export_dmabuf_sgt_fd) {
		ret = -EOPNOTSUPP;
		goto out;
	}
	if (!try_module_get(THIS_MODULE)) {
		ret = -ENODEV;
		goto out;
	}
	drm_gem_object_get(obj);
	ret = nv_kms.export_dmabuf_sgt_fd(nv_dev->kms_dev,
					  nv_gem->import_sgt,
					  obj->size,
					  export_fd,
					  nv_rs_drm_gem_ext_release,
					  obj,
					  THIS_MODULE);
out:
	drm_gem_object_put(obj);
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_gem_map_offset(struct drm_device *dev, void *data,
				      struct drm_file *file_priv)
{
	struct drm_nvidia_gem_map_offset_params *p = data;
	struct drm_gem_object *obj;
	int ret;

	(void)dev;
	obj = drm_gem_object_lookup(file_priv, p->handle);
	if (!obj)
		return -ENOENT;
	ret = drm_gem_create_mmap_offset(obj);
	if (!ret)
		p->offset = drm_vma_node_offset_addr(&obj->vma_node);
	drm_gem_object_put(obj);
	return ret;
}

static int nv_rs_ioctl_gem_identify_object(struct drm_device *dev, void *data,
					   struct drm_file *file_priv)
{
	struct drm_nvidia_gem_identify_object_params *p = data;
	struct drm_gem_object *obj;
	struct nv_rs_gem_object *nv_gem;
	int idx, ret;

	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;
	obj = drm_gem_object_lookup(file_priv, p->handle);
	if (!obj) {
		ret = -ENOENT;
		goto out_exit;
	}
	nv_gem = to_nv_gem(obj);
	switch (nv_gem->kind) {
	case NV_RS_GEM_NVKMS:
		p->object_type = NV_GEM_OBJECT_NVKMS;
		break;
	case NV_RS_GEM_DMABUF:
		p->object_type = NV_GEM_OBJECT_DMABUF;
		break;
	case NV_RS_GEM_USERMEMORY:
		p->object_type = NV_GEM_OBJECT_USERMEMORY;
		break;
	default:
		p->object_type = NV_GEM_OBJECT_UNKNOWN;
		break;
	}
	drm_gem_object_put(obj);
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_dma_resv_attach_fence(struct dma_resv *resv,
				       struct dma_fence *fence,
				       bool shared)
{
	int ret;

	dma_resv_lock(resv, NULL);
#ifdef NV_RS_HAVE_DMA_RESV_RESERVE_FENCES
	ret = dma_resv_reserve_fences(resv, 1);
#else
	ret = shared ? dma_resv_reserve_shared(resv, 1) : 0;
#endif
	if (!ret) {
#ifdef NV_RS_HAVE_DMA_RESV_ADD_FENCE
		dma_resv_add_fence(resv, fence,
				   shared ? DMA_RESV_USAGE_READ
					  : DMA_RESV_USAGE_WRITE);
#else
		if (shared)
			dma_resv_add_shared_fence(resv, fence);
		else
			dma_resv_add_excl_fence(resv, fence);
#endif
	}
	dma_resv_unlock(resv);
	return ret;
}

static int nv_rs_ioctl_prime_fence_ctx_create(struct drm_device *dev, void *data,
					      struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_prime_fence_context_create_params *p = data;
	struct nv_rs_kms_memory *mem = NULL;
	struct nv_rs_gem_object *nv_gem;
	u64 byte_end;
	int idx, ret;

	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;
	if (p->size == 0 || !p->import_mem_nvkms_params_ptr ||
	    check_mul_overflow((u64)p->index, 16ULL, &byte_end) ||
	    check_add_overflow(byte_end, 16ULL, &byte_end) ||
	    byte_end > p->size) {
		ret = -EINVAL;
		goto out_exit;
	}

	/*
	 * Legacy 580.178.04 PRIME fence context contract: import the backing GPU
	 * semaphore memory via NVKMS importMemory (28-byte NvKmsKapiImportMemoryParams
	 * export FD or 8-byte internal import ID), map it into kernel VA space, and
	 * observe 32-bit GPU completion values at 16-byte-stride slots (`index * 16`).
	 */
	if (p->import_mem_nvkms_params_size == 28U) {
		u8 raw[28];
		u32 export_fd = 0;

		if (!nv_kms.import_memory_fd) {
			ret = -EOPNOTSUPP;
			goto out_exit;
		}
		if (copy_from_user(raw,
				   (void __user *)(uintptr_t)p->import_mem_nvkms_params_ptr,
				   sizeof(raw))) {
			ret = -EFAULT;
			goto out_exit;
		}
		memcpy(&export_fd, raw, sizeof(export_fd));
		mem = nv_kms.import_memory_fd(nv_dev->kms_dev, export_fd,
					      p->size, raw[0x18]);
	} else if (p->import_mem_nvkms_params_size == sizeof(u64)) {
		u64 import_id = 0;

		if (copy_from_user(&import_id,
				   (void __user *)(uintptr_t)p->import_mem_nvkms_params_ptr,
				   sizeof(import_id))) {
			ret = -EFAULT;
			goto out_exit;
		}
		mem = nv_kms.import_memory(nv_dev->kms_dev, import_id, p->size);
	} else {
		ret = -EINVAL;
		goto out_exit;
	}
	if (!mem) {
		ret = -ENOMEM;
		goto out_exit;
	}
	if (byte_end > mem->size) {
		ret = -EINVAL;
		goto err_free_mem;
	}
	nv_gem = kzalloc(sizeof(*nv_gem), GFP_KERNEL);
	if (!nv_gem) {
		ret = -ENOMEM;
		goto err_free_mem;
	}
	nv_gem->nv_dev = nv_dev;
	nv_gem->kind = NV_RS_GEM_PRIME_FENCE_CTX;
	nv_gem->kms_mem = mem;

	if (mem->is_vidmem) {
		void __iomem *io;

		ret = nv_rs_kms_mem_bar1(nv_dev, mem);
		if (ret) {
			kfree(nv_gem);
			goto err_free_mem;
		}
		nv_rs_gem_attach_bar1_revoker_fn(nv_gem, nv_rs_prime_fence_revoke_bar1,
						 nv_rs_prime_fence_commit_bar1,
						 NULL);
		mutex_lock(&mem->bar1_lock);
		if (mem->bar1_revoked || mem->bar1_suspended || !mem->bar1_phys) {
			mutex_unlock(&mem->bar1_lock);
			nv_rs_gem_detach_bar1_revoker(nv_gem);
			kfree(nv_gem);
			ret = -ENODEV;
			goto err_free_mem;
		}
		io = ioremap_wc(mem->bar1_phys, mem->size);
		if (!io) {
			mutex_unlock(&mem->bar1_lock);
			nv_rs_gem_detach_bar1_revoker(nv_gem);
			kfree(nv_gem);
			ret = -ENOMEM;
			goto err_free_mem;
		}
		nv_gem->prime_bar1_io = io;
		mutex_unlock(&mem->bar1_lock);
	} else if (mem->pages) {
		if (!nv_rs_kms_pages_vmap(mem)) {
			kfree(nv_gem);
			ret = -ENOMEM;
			goto err_free_mem;
		}
	} else {
		kfree(nv_gem);
		ret = -EINVAL;
		goto err_free_mem;
	}

	nv_gem->fence_ctx_id = dma_fence_context_alloc(1);
	nv_gem->fence_sem_index = p->index;
	spin_lock_init(&nv_gem->fence_signal_lock);
	INIT_LIST_HEAD(&nv_gem->fence_signal_list);
	mutex_init(&nv_gem->fence_signal_mutex);
	mutex_init(&nv_gem->fence_ctx_lifecycle_lock);
	atomic_set(&nv_gem->fence_signal_err, 0);
	nv_gem->base.funcs = &nv_rs_gem_object_funcs;

	ret = drm_gem_object_init(dev, &nv_gem->base, PAGE_SIZE);
	if (ret) {
		mutex_destroy(&nv_gem->fence_ctx_lifecycle_lock);
		mutex_destroy(&nv_gem->fence_signal_mutex);
		nv_rs_gem_detach_bar1_revoker(nv_gem);
		nv_rs_prime_fence_unmap_bar1(nv_gem);
		kfree(nv_gem);
		goto err_free_mem;
	}
	nv_rs_gem_track(nv_gem);
	drm_dev_get(dev);
	ret = drm_gem_handle_create(file_priv, &nv_gem->base, &p->handle);
	drm_gem_object_put(&nv_gem->base);
	goto out_exit;

err_free_mem:
	nv_kms.free_memory(nv_dev->kms_dev, mem);
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_gem_prime_fence_attach(struct drm_device *dev, void *data,
					      struct drm_file *file_priv)
{
	struct drm_nvidia_gem_prime_fence_attach_params *p = data;
	struct drm_gem_object *buf_obj, *ctx_obj;
	struct dma_fence *fence;
	int idx, ret;

	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;
	buf_obj = drm_gem_object_lookup(file_priv, p->handle);
	if (!buf_obj) {
		drm_dev_exit(idx);
		return -ENOENT;
	}
	ctx_obj = drm_gem_object_lookup(file_priv, p->fence_context_handle);
	if (!ctx_obj) {
		drm_gem_object_put(buf_obj);
		drm_dev_exit(idx);
		return -ENOENT;
	}
	fence = nv_rs_create_prime_fence(to_nv_gem(ctx_obj), p->sem_thresh);
	if (IS_ERR(fence)) {
		ret = PTR_ERR(fence);
		goto out;
	}
	ret = nv_rs_dma_resv_attach_fence(buf_obj->resv, fence, false);
	dma_fence_put(fence);
out:
	drm_gem_object_put(ctx_obj);
	drm_gem_object_put(buf_obj);
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_semsurf_fence_ctx_create(struct drm_device *dev,
						void *data,
						struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_semsurf_fence_ctx_create_params *p = data;
	struct nv_rs_kms_semsurf *ss;
	struct nv_rs_gem_object *nv_gem;
	int idx, ret;

	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;
	if (p->nvkms_params_ptr && p->nvkms_params_size == 16U && nv_kms.semsurf_import) {
		struct {
			u32 rm_client;
			u32 rm_object;
			u64 size;
		} imp;

		if (copy_from_user(&imp, (void __user *)(uintptr_t)p->nvkms_params_ptr,
				   sizeof(imp))) {
			ret = -EFAULT;
			goto out_exit;
		}
		ss = nv_kms.semsurf_import(nv_dev->kms_dev, imp.rm_client,
					   imp.rm_object,
					   imp.size ? imp.size : PAGE_SIZE);
	} else {
		ss = nv_kms.semsurf_create(nv_dev->kms_dev, PAGE_SIZE);
	}
	if (!ss) {
		ret = -ENOMEM;
		goto out_exit;
	}

	nv_gem = kzalloc(sizeof(*nv_gem), GFP_KERNEL);
	if (!nv_gem) {
		nv_kms.semsurf_destroy(nv_dev->kms_dev, ss);
		ret = -ENOMEM;
		goto out_exit;
	}
	nv_gem->nv_dev = nv_dev;
	nv_gem->kind = NV_RS_GEM_FENCE_CTX;
	nv_gem->semsurf = ss;
	nv_gem->fence_ctx_id = dma_fence_context_alloc(1);
	nv_gem->fence_sem_index = p->index;
	spin_lock_init(&nv_gem->fence_signal_lock);
	INIT_LIST_HEAD(&nv_gem->fence_signal_list);
	mutex_init(&nv_gem->fence_signal_mutex);
	mutex_init(&nv_gem->fence_ctx_lifecycle_lock);
	atomic_set(&nv_gem->fence_signal_err, 0);
	nv_gem->base.funcs = &nv_rs_gem_object_funcs;

	ret = drm_gem_object_init(dev, &nv_gem->base, PAGE_SIZE);
	if (ret) {
		mutex_destroy(&nv_gem->fence_ctx_lifecycle_lock);
		mutex_destroy(&nv_gem->fence_signal_mutex);
		nv_kms.semsurf_destroy(nv_dev->kms_dev, ss);
		kfree(nv_gem);
		goto out_exit;
	}
	nv_rs_gem_track(nv_gem);
	drm_dev_get(dev);
	ret = drm_gem_handle_create(file_priv, &nv_gem->base, &p->handle);
	drm_gem_object_put(&nv_gem->base);
out_exit:
	drm_dev_exit(idx);
	return ret;
}

/* Returns an fd whose sync_file has its own reference to @fence, or a negative errno. */
static int nv_rs_create_sync_file_fd(struct dma_fence *fence)
{
	struct sync_file *sync_file;
	int fd;

	fd = get_unused_fd_flags(O_CLOEXEC);
	if (fd < 0)
		return fd;

	sync_file = sync_file_create(fence);
	if (!sync_file) {
		put_unused_fd(fd);
		return -ENOMEM;
	}

	fd_install(fd, sync_file->file);
	return fd;
}

static int nv_rs_ioctl_semsurf_fence_create(struct drm_device *dev, void *data,
					    struct drm_file *file_priv)
{
	struct drm_nvidia_semsurf_fence_create_params *p = data;
	struct drm_gem_object *ctx_obj;
	struct dma_fence *fence;
	int idx, fd, ret;

	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;
	ctx_obj = drm_gem_object_lookup(file_priv, p->fence_context_handle);
	if (!ctx_obj) {
		drm_dev_exit(idx);
		return -ENOENT;
	}

	fence = nv_rs_create_semsurf_fence(to_nv_gem(ctx_obj), p->wait_value,
					   p->timeout_value_ms);
	if (IS_ERR(fence)) {
		ret = PTR_ERR(fence);
		goto out_put_ctx;
	}

	fd = nv_rs_create_sync_file_fd(fence);
	dma_fence_put(fence);
	if (fd < 0) {
		ret = fd;
		goto out_put_ctx;
	}

	p->fd = fd;
out_put_ctx:
	drm_gem_object_put(ctx_obj);
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_semsurf_fence_wait(struct drm_device *dev, void *data,
					  struct drm_file *file_priv)
{
	struct drm_nvidia_semsurf_fence_wait_params *p = data;
	struct drm_gem_object *ctx_obj;
	struct nv_rs_gem_object *ctx_gem;
	struct dma_fence *in_fence;
	struct nv_rs_semsurf_wait_cb *wcb;
	unsigned long flags;
	u64 ctx_gen;
	bool closing_early;
	int idx, ret;

	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;
	/* As stock (580.178.04 nvidia-drm-fence.c:1652-1657, 620.85.02:1656-1662):
	 * checked after the modeset/pDevice gate; logged, and success without waiting. */
	if (p->pre_wait_value >= p->post_wait_value) {
		pr_err_ratelimited("nvidia_rs_drm: non-monotonic wait values %llu, %llu\n",
				   p->pre_wait_value, p->post_wait_value);
		drm_dev_exit(idx);
		return 0;
	}
	ctx_obj = drm_gem_object_lookup(file_priv, p->fence_context_handle);
	if (!ctx_obj) {
		drm_dev_exit(idx);
		return -ENOENT;
	}
	ctx_gem = to_nv_gem(ctx_obj);
	if (ctx_gem->kind != NV_RS_GEM_FENCE_CTX || !ctx_gem->semsurf) {
		ret = -EINVAL;
		goto out_put;
	}

	in_fence = sync_file_get_fence(p->fd);
	if (!in_fence) {
		ret = -EINVAL;
		goto out_put;
	}

	spin_lock_irqsave(&nv_rs_pending_waits_lock, flags);
	ctx_gen = READ_ONCE(ctx_gem->fence_ctx_gen);
	closing_early = READ_ONCE(ctx_gem->fence_ctx_closing);
	spin_unlock_irqrestore(&nv_rs_pending_waits_lock, flags);

	if (!nv_rs_fence_wq || nv_rs_drm_exiting || closing_early) {
		dma_fence_put(in_fence);
		ret = -ENODEV;
		goto out_put;
	}

	if (!try_module_get(THIS_MODULE)) {
		dma_fence_put(in_fence);
		ret = -ENODEV;
		goto out_put;
	}

	wcb = kzalloc(sizeof(*wcb), GFP_KERNEL);
	if (!wcb) {
		module_put(THIS_MODULE);
		dma_fence_put(in_fence);
		ret = -ENOMEM;
		goto out_put;
	}
	INIT_LIST_HEAD(&wcb->node);
	INIT_LIST_HEAD(&wcb->pending_link);
#ifdef KBUILD_MODNAME
	INIT_DELAYED_WORK(&wcb->signal_work, nv_rs_semsurf_wait_cb_work);
#else
	INIT_WORK(&wcb->signal_work, nv_rs_semsurf_wait_cb_work);
#endif
	init_completion(&wcb->handoff_done);
	wcb->in_fence = in_fence; /* Retain fence ref until callback fires or is canceled. */
	refcount_set(&wcb->refs, 2); /* 1 temporary creator ref + 1 callback ownership ref. */
	wcb->semsurf = ctx_gem->semsurf;
	wcb->ctx_gem = ctx_gem;
	wcb->ctx_gen = ctx_gen;
	wcb->index = ctx_gem->fence_sem_index;
	wcb->pre_wait_value = p->pre_wait_value;
	wcb->post_wait_value = p->post_wait_value;

	drm_gem_object_get(ctx_obj);
	ret = dma_fence_add_callback(in_fence, &wcb->cb, nv_rs_semsurf_wait_cb_fn);
	/* Two events: this context's fence context, then the awaited in-fence's, each with the in-fence's seqno. */
	nv_rs_trace_semsurf(NV_RS_SEMSURF_WAIT_ARM, ctx_gem->fence_ctx_id, wcb->index,
			    p->post_wait_value, in_fence->seqno, ret);
	nv_rs_trace_semsurf(NV_RS_SEMSURF_WAIT_ON, in_fence->context, wcb->index,
			    p->post_wait_value, in_fence->seqno, ret);
	if (ret == -ENOENT) {
		/* Input fence is already signaled; flush any older queued
		 * signals for this context first so inline completion stays ordered. */
		mutex_lock(&ctx_gem->fence_signal_mutex);
		nv_rs_semsurf_drain_pending(ctx_gem);
		if (READ_ONCE(ctx_gem->fence_ctx_closing) ||
		    READ_ONCE(ctx_gem->fence_ctx_gen) != ctx_gen ||
		    nv_rs_drm_exiting) {
			ret = -ENODEV;
		} else {
			ret = nv_rs_semsurf_signal_retry(ctx_gem, ctx_gem->semsurf,
							 ctx_gem->fence_sem_index,
							 p->pre_wait_value, p->post_wait_value);
		}
		mutex_unlock(&ctx_gem->fence_signal_mutex);
		nv_rs_semsurf_put_wcb(wcb); /* Drop unused callback ref. */
		nv_rs_semsurf_put_wcb(wcb); /* Drop temporary creator ref. */
	} else if (ret < 0) {
		nv_rs_semsurf_put_wcb(wcb); /* Drop unused callback ref. */
		nv_rs_semsurf_put_wcb(wcb); /* Drop temporary creator ref. */
	} else {
		bool closing;
		bool fired;

		spin_lock_irqsave(&nv_rs_pending_waits_lock, flags);
		fired = wcb->fired;
		closing = READ_ONCE(ctx_gem->fence_ctx_closing) ||
			  READ_ONCE(ctx_gem->fence_ctx_gen) != ctx_gen ||
			  nv_rs_drm_exiting;
		if (!fired && !closing)
			list_add_tail(&wcb->pending_link, &nv_rs_pending_waits);
		spin_unlock_irqrestore(&nv_rs_pending_waits_lock, flags);

		if (closing) {
			if (!fired && dma_fence_remove_callback(in_fence, &wcb->cb)) {
				ret = -ENODEV;
				nv_rs_semsurf_put_wcb(wcb); /* Drop callback ownership ref. */
			} else {
				wait_for_completion(&wcb->handoff_done);
	#ifdef KBUILD_MODNAME
			flush_delayed_work(&wcb->signal_work);
#else
			flush_work(&wcb->signal_work);
#endif
				nv_rs_semsurf_drop_wcb_if_queued(ctx_gem, wcb);
			}
		}
		nv_rs_semsurf_put_wcb(wcb); /* Drop temporary creator ref. */
	}
out_put:
	drm_gem_object_put(ctx_obj);
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_semsurf_fence_attach(struct drm_device *dev, void *data,
					    struct drm_file *file_priv)
{
	struct drm_nvidia_semsurf_fence_attach_params *p = data;
	struct drm_gem_object *buf_obj, *ctx_obj;
	struct dma_fence *fence;
	int idx, ret;

	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;
	buf_obj = drm_gem_object_lookup(file_priv, p->handle);
	if (!buf_obj) {
		drm_dev_exit(idx);
		return -ENOENT;
	}
	ctx_obj = drm_gem_object_lookup(file_priv, p->fence_context_handle);
	if (!ctx_obj) {
		drm_gem_object_put(buf_obj);
		drm_dev_exit(idx);
		return -ENOENT;
	}
	fence = nv_rs_create_semsurf_fence(to_nv_gem(ctx_obj), p->wait_value,
					   p->timeout_value_ms);
	if (IS_ERR(fence)) {
		ret = PTR_ERR(fence);
		goto out;
	}
	ret = nv_rs_dma_resv_attach_fence(buf_obj->resv, fence, p->shared != 0);
	nv_rs_trace_semsurf(NV_RS_SEMSURF_ATTACH, fence->context, p->handle, p->wait_value,
			    fence->seqno, ret);
	dma_fence_put(fence);
out:
	drm_gem_object_put(ctx_obj);
	drm_gem_object_put(buf_obj);
	drm_dev_exit(idx);
	return ret;
}

/* Adds a fence for wait_value to the syncobj as its timeline point; point 0 is not special, as in stock. */
static int nv_rs_ioctl_semsurf_export_to_syncobj_point(struct drm_device *dev, void *data,
						       struct drm_file *file_priv)
{
	struct drm_nvidia_semsurf_export_to_syncobj_point_params *p = data;
	struct drm_gem_object *ctx_obj;
	struct drm_syncobj *syncobj = NULL;
	struct dma_fence_chain *chain;
	struct dma_fence *fence;
	u32 ctx_type;
	int idx, ret;

	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;

	ctx_obj = drm_gem_object_lookup(file_priv, p->fence_context_handle);
	/* enum nv_rs_gem_kind has the values of the Rust GemObjectType.
	 * Stock 620.73.04 nvidia-drm-fence.c:1846-1881 validates the context
	 * and its kind before taking a syncobj reference. */
	ctx_type = ctx_obj ? (u32)to_nv_gem(ctx_obj)->kind : (u32)NV_GEM_OBJECT_UNKNOWN;
	if (!ctx_obj || to_nv_gem(ctx_obj)->kind != NV_RS_GEM_FENCE_CTX) {
		ret = nv_rs_drm_validate_semsurf_export_to_syncobj_point(1, ctx_type, 0);
		if (!ret)
			ret = -EINVAL;
		goto out_put;
	}

	syncobj = drm_syncobj_find(file_priv, p->syncobj_handle);
	ret = nv_rs_drm_validate_semsurf_export_to_syncobj_point(1, ctx_type, syncobj != NULL);
	if (ret)
		goto out_put;

	chain = dma_fence_chain_alloc();
	if (!chain) {
		ret = -ENOMEM;
		goto out_put;
	}

	fence = nv_rs_create_semsurf_fence(to_nv_gem(ctx_obj), p->wait_value,
					   NV_RS_SEMSURF_FENCE_MAX_TIMEOUT_MS);
	if (IS_ERR(fence)) {
		/* Stock leaks the chain and puts the error pointer here (stock divergence SD-14). */
		dma_fence_chain_free(chain);
		ret = PTR_ERR(fence);
		goto out_put;
	}

	drm_syncobj_add_point(syncobj, chain, fence, p->syncobj_point);
	dma_fence_put(fence);
out_put:
	if (syncobj)
		drm_syncobj_put(syncobj);
	if (ctx_obj)
		drm_gem_object_put(ctx_obj);
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_syncobj_get_syncfd(struct drm_device *dev, void *data,
					  struct drm_file *file_priv)
{
	struct drm_nvidia_syncobj_get_syncfd_params *p = data;
	struct drm_syncobj *syncobj;
	struct dma_fence *fence = NULL;
	int idx, fd, ret;

	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;

	syncobj = drm_syncobj_find(file_priv, p->syncobj_handle);
	ret = nv_rs_drm_validate_syncobj_get_syncfd(1, syncobj != NULL);
	if (ret)
		goto out_put;

	ret = drm_syncobj_find_fence(file_priv, p->syncobj_handle, p->syncobj_point, 0, &fence);
	if (ret)
		goto out_put;
	/*
	 * Kernels without b19926d4f3a6 (5.15.0, for example) return 0 and no fence
	 * for a point that is already signaled. Stock does not check (stock divergence SD-14).
	 */
	if (!fence)
		fence = dma_fence_get_stub();

	fd = nv_rs_create_sync_file_fd(fence);
	dma_fence_put(fence);
	if (fd < 0)
		ret = fd;
	else
		p->fd = fd;
out_put:
	if (syncobj)
		drm_syncobj_put(syncobj);
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_get_crtc_crc32(struct drm_device *dev, void *data,
				      struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_get_crtc_crc32_params *p = data;
	struct drm_crtc *crtc;
	u32 comp = 0, rg = 0, out = 0;
	int idx, ret;

	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;
	crtc = drm_crtc_find(dev, file_priv, p->crtc_id);
	if (!crtc) {
		ret = -ENOENT;
		goto out_exit;
	}
	ret = nv_kms.get_crc32(nv_dev->kms_dev, to_nv_crtc(crtc)->head,
			       &comp, &rg, &out);
	if (ret != 0)
		goto out_exit;
	p->crc32 = comp;
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_get_crtc_crc32_v2(struct drm_device *dev, void *data,
					 struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_get_crtc_crc32_v2_params *p = data;
	struct drm_crtc *crtc;
	u32 comp = 0, rg = 0, out = 0;
	int idx, ret, crc_rc;

	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;
	crtc = drm_crtc_find(dev, file_priv, p->crtc_id);
	if (!crtc) {
		ret = -ENOENT;
		goto out_exit;
	}
	memset(&p->crc32, 0, sizeof(p->crc32));
	crc_rc = nv_kms.get_crc32(nv_dev->kms_dev, to_nv_crtc(crtc)->head,
				  &comp, &rg, &out);
	if (crc_rc == 0) {
		p->crc32.compositorCrc32.value = comp;
		p->crc32.compositorCrc32.supported = 1;
		p->crc32.rasterGeneratorCrc32.value = rg;
		p->crc32.rasterGeneratorCrc32.supported = 1;
		p->crc32.outputCrc32.value = out;
		p->crc32.outputCrc32.supported = 1;
	} else if (crc_rc != -EOPNOTSUPP) {
		ret = crc_rc;
	}
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static bool nv_rs_conn_snapshot_eld_locked(
	const struct nv_rs_drm_connector *nv_conn,
	bool prefer_pending,
	u32 dpy_id,
	struct nv_rs_conn_eld_state *out_eld)
{
	const struct nv_rs_conn_eld_state *first =
		prefer_pending ? &nv_conn->pending_eld : &nv_conn->route_eld;
	const struct nv_rs_conn_eld_state *second =
		prefer_pending ? &nv_conn->route_eld : &nv_conn->pending_eld;

	if (first->valid && first->dpy_id == dpy_id) {
		*out_eld = *first;
		return true;
	}
	if (second->valid && second->dpy_id == dpy_id) {
		*out_eld = *second;
		return true;
	}
	return false;
}

static void nv_rs_conn_snapshot_route(struct nv_rs_drm_connector *nv_conn,
				      bool prefer_pending,
				      struct nv_rs_kms_connector_info *out,
				      struct nv_rs_conn_eld_state *out_eld,
				      bool *used_pending)
{
	unsigned long flags;
	bool take_pending;

	spin_lock_irqsave(&nv_conn->route_lock, flags);
	take_pending = prefer_pending && nv_conn->has_pending_route;
	*out = take_pending ? nv_conn->pending_info : nv_conn->info;
	if (out_eld &&
	    !nv_rs_conn_snapshot_eld_locked(nv_conn, take_pending,
					    out->dpy_id, out_eld))
		memset(out_eld, 0, sizeof(*out_eld));
	spin_unlock_irqrestore(&nv_conn->route_lock, flags);
	if (used_pending)
		*used_pending = take_pending;
}

static void nv_rs_conn_apply_eld_candidate(
	const struct nv_rs_conn_eld_state *cand,
	u32 dpy_id,
	struct nv_rs_conn_eld_state *out_eld)
{
	if (cand->valid && (!out_eld->valid || out_eld->dpy_id != dpy_id ||
			    cand->seq >= out_eld->seq)) {
		*out_eld = *cand;
	} else if (!cand->valid && out_eld->valid &&
		   out_eld->dpy_id == dpy_id && cand->seq > out_eld->seq) {
		memset(out_eld, 0, sizeof(*out_eld));
		out_eld->dpy_id = dpy_id;
		out_eld->seq = cand->seq;
	}
}

static void nv_rs_conn_refresh_eld(struct nv_rs_drm_connector *nv_conn,
				   u32 dpy_id,
				   struct nv_rs_conn_eld_state *out_eld)
{
	unsigned long flags;
	bool prefer_pending;
	const struct nv_rs_conn_eld_state *first;
	const struct nv_rs_conn_eld_state *second;

	spin_lock_irqsave(&nv_conn->route_lock, flags);
	prefer_pending = nv_conn->has_pending_route &&
		nv_conn->pending_info.dpy_id == dpy_id;
	first = prefer_pending ? &nv_conn->pending_eld : &nv_conn->route_eld;
	second = prefer_pending ? &nv_conn->route_eld : &nv_conn->pending_eld;
	if (first->dpy_id == dpy_id)
		nv_rs_conn_apply_eld_candidate(first, dpy_id, out_eld);
	else if (second->dpy_id == dpy_id)
		nv_rs_conn_apply_eld_candidate(second, dpy_id, out_eld);
	spin_unlock_irqrestore(&nv_conn->route_lock, flags);
}

static void nv_rs_conn_get_route_info(struct nv_rs_drm_connector *nv_conn,
				      bool prefer_pending,
				      struct nv_rs_kms_connector_info *out)
{
	nv_rs_conn_snapshot_route(nv_conn, prefer_pending, out, NULL, NULL);
}

static bool nv_rs_conn_route_needs_modeset(struct nv_rs_drm_connector *nv_conn,
					   struct drm_crtc_state *crtc_state)
{
	struct nv_rs_drm_crtc_state *nv_cs = to_nv_crtc_state(crtc_state);
	unsigned long flags;
	u32 desired_dpy;
	bool pending;

	spin_lock_irqsave(&nv_conn->route_lock, flags);
	pending = nv_conn->has_pending_route;
	desired_dpy = pending ? nv_conn->pending_info.dpy_id
			      : nv_conn->info.dpy_id;
	spin_unlock_irqrestore(&nv_conn->route_lock, flags);
	return pending || (nv_cs->has_route_snapshot &&
			   nv_cs->route_info.dpy_id != desired_dpy);
}

static bool nv_rs_conn_matches_dpy(struct nv_rs_drm_connector *nv_conn, u32 dpy_id)
{
	struct nv_rs_kms_connector_info info;
	u32 primary_dpy;

	nv_rs_conn_get_route_info(nv_conn, false, &info);
	primary_dpy = nv_conn->primary_dpy_id ? nv_conn->primary_dpy_id : info.dpy_id;

	return info.dpy_id == dpy_id || primary_dpy == dpy_id ||
	       (nv_conn->partner_dpy_id && nv_conn->partner_dpy_id == dpy_id);
}

static int nv_rs_ioctl_get_dpy_for_conn(struct drm_device *dev, void *data,
					struct drm_file *file_priv)
{
	struct drm_nvidia_get_dpy_id_for_connector_id_params *p = data;
	struct drm_connector *conn;
	int idx, ret;

	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;
	conn = drm_connector_lookup(dev, file_priv, p->connectorId);
	if (!conn) {
		ret = -EINVAL;
		goto out_exit;
	}
	struct nv_rs_kms_connector_info route_info;

	nv_rs_conn_get_route_info(to_nv_conn(conn), false, &route_info);
	p->dpyId = route_info.dpy_id;
	drm_connector_put(conn);
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_get_conn_for_dpy(struct drm_device *dev, void *data,
					struct drm_file *file_priv)
{
	struct drm_nvidia_get_connector_id_for_dpy_id_params *p = data;
	struct drm_connector_list_iter iter;
	struct drm_connector *conn;
	int idx, ret;

	(void)file_priv;
	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;
	ret = -EINVAL;
	drm_connector_list_iter_begin(dev, &iter);
	drm_for_each_connector_iter(conn, &iter) {
		if (nv_rs_conn_matches_dpy(to_nv_conn(conn), p->dpyId)) {
			p->connectorId = conn->base.id;
			ret = 0;
			break;
		}
	}
	drm_connector_list_iter_end(&iter);
	drm_dev_exit(idx);
	return ret;
}

static u64 nv_rs_drm_issuer_id(struct drm_file *file_priv)
{
	struct nv_rs_drm_file_priv *fp = file_priv ? file_priv->driver_priv : NULL;

	if (!fp || fp->unique_id == 0)
		return 0;
	/* Bit 63 separates DRM file issuer IDs from NVKMS kernel file pointer IDs. */
	return (1ULL << 63) | fp->unique_id;
}

static int nv_rs_ioctl_grant_permissions(struct drm_device *dev, void *data,
					 struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_grant_permissions_params *p = data;
	u64 issuer_id = nv_rs_drm_issuer_id(file_priv);
	int idx, ret;

	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;
	if (!issuer_id) {
		ret = -EINVAL;
		goto out_exit;
	}
	ret = nv_kms.grant_permissions(nv_dev->kms_dev, issuer_id,
				       p->fd, p->dpyId, p->type);
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_revoke_permissions(struct drm_device *dev, void *data,
					  struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_revoke_permissions_params *p = data;
	u64 issuer_id = nv_rs_drm_issuer_id(file_priv);
	int idx, ret;

	ret = nv_rs_drm_enter_modeset(dev, &idx);
	if (ret)
		return ret;
	if (!issuer_id) {
		ret = -EINVAL;
		goto out_exit;
	}
	ret = nv_kms.revoke_permissions(nv_dev->kms_dev, issuer_id,
					p->dpyId, p->type);
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static const struct drm_ioctl_desc nv_rs_drm_ioctls[] = {
	DRM_IOCTL_DEF_DRV(NVIDIA_GET_CRTC_CRC32,
			  nv_rs_ioctl_get_crtc_crc32, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GEM_IMPORT_NVKMS_MEMORY,
			  nv_rs_ioctl_gem_import_nvkms_memory, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GEM_IMPORT_USERSPACE_MEMORY,
			  nv_rs_ioctl_gem_import_userspace_memory, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GET_DEV_INFO,
			  nv_rs_ioctl_get_dev_info, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_FENCE_SUPPORTED,
			  nv_rs_ioctl_fence_supported, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_PRIME_FENCE_CONTEXT_CREATE,
			  nv_rs_ioctl_prime_fence_ctx_create, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GEM_PRIME_FENCE_ATTACH,
			  nv_rs_ioctl_gem_prime_fence_attach, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GET_CLIENT_CAPABILITY,
			  nv_rs_ioctl_get_client_capability, 0),
	DRM_IOCTL_DEF_DRV(NVIDIA_GEM_EXPORT_NVKMS_MEMORY,
			  nv_rs_ioctl_gem_export_nvkms_memory, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GEM_MAP_OFFSET,
			  nv_rs_ioctl_gem_map_offset, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GEM_ALLOC_NVKMS_MEMORY,
			  nv_rs_ioctl_gem_alloc_nvkms_memory, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GET_CRTC_CRC32_V2,
			  nv_rs_ioctl_get_crtc_crc32_v2, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GEM_EXPORT_DMABUF_MEMORY,
			  nv_rs_ioctl_gem_export_dmabuf_memory, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GEM_IDENTIFY_OBJECT,
			  nv_rs_ioctl_gem_identify_object, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_DMABUF_SUPPORTED,
			  nv_rs_ioctl_dmabuf_supported, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GET_DPY_ID_FOR_CONNECTOR_ID,
			  nv_rs_ioctl_get_dpy_for_conn, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID,
			  nv_rs_ioctl_get_conn_for_dpy, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GRANT_PERMISSIONS,
			  nv_rs_ioctl_grant_permissions, DRM_MASTER),
	DRM_IOCTL_DEF_DRV(NVIDIA_REVOKE_PERMISSIONS,
			  nv_rs_ioctl_revoke_permissions, DRM_MASTER),
	DRM_IOCTL_DEF_DRV(NVIDIA_SEMSURF_FENCE_CTX_CREATE,
			  nv_rs_ioctl_semsurf_fence_ctx_create, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_SEMSURF_FENCE_CREATE,
			  nv_rs_ioctl_semsurf_fence_create, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_SEMSURF_FENCE_WAIT,
			  nv_rs_ioctl_semsurf_fence_wait, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_SEMSURF_FENCE_ATTACH,
			  nv_rs_ioctl_semsurf_fence_attach, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GET_DRM_FILE_UNIQUE_ID,
			  nv_rs_ioctl_get_drm_file_unique_id, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT,
			  nv_rs_ioctl_semsurf_export_to_syncobj_point, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_SYNCOBJ_GET_SYNCFD,
			  nv_rs_ioctl_syncobj_get_syncfd, DRM_RENDER_ALLOW),
};

/* =========================================================================
 * Atomic KMS Pipeline (FB, Dumb Buffers, Planes, CRTC, Encoders, Connectors)
 * ========================================================================= */

static void nv_rs_fb_destroy(struct drm_framebuffer *fb)
{
	struct nv_rs_drm_fb *nv_fb = to_nv_fb(fb);
	unsigned int i;

	for (i = 0; i < ARRAY_SIZE(fb->obj); i++) {
		if (fb->obj[i])
			drm_gem_object_put(fb->obj[i]);
	}
	drm_framebuffer_cleanup(fb);
	kfree(nv_fb);
}

static int nv_rs_fb_create_handle(struct drm_framebuffer *fb,
				  struct drm_file *file_priv,
				  unsigned int *handle)
{
	struct nv_rs_drm_fb *nv_fb = to_nv_fb(fb);

	if (!nv_fb->nv_gem)
		return -EINVAL;
	return drm_gem_handle_create(file_priv, &nv_fb->nv_gem->base, handle);
}

static const struct drm_framebuffer_funcs nv_rs_fb_funcs = {
	.destroy       = nv_rs_fb_destroy,
	.create_handle = nv_rs_fb_create_handle,
};

/*
 * Does this GPU have a display with a window class? The headless device has none. A GPU with only the virtual connector
 * counts too, although its commits program nothing: stock refuses by memory type, not by connector.
 */
static bool nv_rs_has_window(const struct nv_rs_drm_device *nv_dev)
{
	return nv_dev->caps.display_present && nv_dev->caps.window_channel_class != 0U;
}

/*
 * Can the primary plane show this imported buffer? Stock registers no NVKMS surface for a framebuffer outside video
 * memory and its plane check refuses it (580.178.04 nvidia-drm-fb.c:167-169, 236-238, nvidia-drm-crtc.c:1178-1181).
 * A window before C97E reads through a context DMA, which an import never gets. From C97E on the window takes the one
 * DMA address of a dma-buf: stock divergence SD-88.
 */
static bool nv_rs_import_scannable(const struct nv_rs_drm_device *nv_dev,
				   const struct nv_rs_gem_object *nv_gem)
{
	if (nv_gem->kind == NV_RS_GEM_DMABUF)
		return nv_gem->import_sgt->nents == 1 &&
		       (!nv_rs_has_window(nv_dev) ||
			nv_dev->caps.window_channel_class >= 0xc97eU);
	return !nv_rs_has_window(nv_dev);
}

static int nv_rs_drm_resolve_fb_layout(struct nv_rs_drm_device *nv_dev,
				       const struct nv_rs_gem_object *nv_gem,
				       bool has_modifier, u64 modifier,
				       u32 plane_index, u32 width, u32 height,
				       u32 caller_pitch,
				       struct nv_rs_surface_resolved *out)
{
	struct nv_rs_surface_backing_meta meta = { 0 };
	const struct nv_rs_surface_backing_meta *meta_ptr = NULL;

	if (!has_modifier && nv_gem && nv_gem->kind == NV_RS_GEM_NVKMS) {
		struct nv_rs_kms_device *kms;
		int idx;

		/* Read kms_mem only inside an SRCU section that GPU removal waits for
		 * (nv_rs_drm_detach_kms). Explicit layouts and foreign DMA/usermemory
		 * GEM objects never dereference kms_mem. */
		kms = nv_rs_kms_enter(nv_dev, &idx);
		if (!kms) {
			nv_rs_kms_exit(idx);
			return -ENODEV;
		}
		nv_rs_surface_fill_backing_meta(nv_gem->kms_mem, &meta);
		nv_rs_kms_exit(idx);
		meta_ptr = &meta;
	}
	return nv_rs_surface_resolve_layout(
		has_modifier ? modifier : NV_RS_DRM_MOD_INVALID,
		plane_index, width, height, caller_pitch,
		(u8)nv_dev->caps.sector_layout,
		(u8)nv_dev->caps.page_kind_generation,
		(u8)nv_dev->caps.generic_page_kind,
		meta_ptr, out) ? 0 : -EINVAL;
}

static struct drm_framebuffer *nv_rs_fb_create(
	struct drm_device *dev, struct drm_file *file_priv,
#ifdef NV_RS_HAVE_DRM_FB_CREATE_FORMAT_INFO
	const struct drm_format_info *info,
#endif
	const struct drm_mode_fb_cmd2 *mode_cmd)
{
#ifdef NV_RS_HAVE_DRM_FB_CREATE_FORMAT_INFO
	const struct drm_format_info *fmt_info = info;
#else
	const struct drm_format_info *fmt_info = drm_get_format_info(dev, mode_cmd);
#endif
	struct drm_gem_object *objs[4] = { NULL, NULL, NULL, NULL };
	struct {
		unsigned int width;
		unsigned int height;
		u64 min_pitch;
	} planes[4];
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct nv_rs_drm_fb *nv_fb;
	unsigned int i, num_planes;
	bool has_unscannable_import = false;
	int ret;

	if (!fmt_info || fmt_info->num_planes == 0 ||
	    fmt_info->num_planes > ARRAY_SIZE(objs) ||
	    !mode_cmd->width || !mode_cmd->height)
		return ERR_PTR(-EINVAL);

	/* Validate explicit FB format modifiers against our advertised modifier list
	 * and reject compressible NVIDIA block-linear modifiers (stock nvidia-drm-fb.c). */
	if (mode_cmd->flags & DRM_MODE_FB_MODIFIERS) {
		u64 mod = mode_cmd->modifier[0];
		bool mod_ok = false;

		if ((mod >> 56) == 0x03ULL && ((mod >> 23) & 0x7ULL) != 0ULL)
			return ERR_PTR(-EINVAL);
		for (i = 0; i < ARRAY_SIZE(nv_dev->modifiers); i++) {
			if (nv_dev->modifiers[i] == DRM_FORMAT_MOD_INVALID)
				break;
			if (nv_dev->modifiers[i] == mod) {
				mod_ok = true;
				break;
			}
		}
		if (!mod_ok)
			return ERR_PTR(-EINVAL);
	}

	num_planes = fmt_info->num_planes;
	if (num_planes > 1 && (!fmt_info->hsub || !fmt_info->vsub ||
			       mode_cmd->height < fmt_info->vsub))
		return ERR_PTR(-EINVAL);

	for (i = 0; i < num_planes; i++) {
		/* Size whole chroma samples and rows (stock divergence SD-3323).
		 * Subtract first to avoid rounding overflow. */
		planes[i].width = i ? 1U + (mode_cmd->width - 1U) / fmt_info->hsub : mode_cmd->width;
		planes[i].height = i ? 1U + (mode_cmd->height - 1U) / fmt_info->vsub : mode_cmd->height;

		planes[i].min_pitch = drm_format_info_min_pitch(fmt_info, i, planes[i].width);
		if (planes[i].min_pitch == 0 ||
		    (u64)mode_cmd->pitches[i] < planes[i].min_pitch) {
			ret = -EINVAL;
			goto err_put_objs;
		}
		objs[i] = drm_gem_object_lookup(file_priv, mode_cmd->handles[i]);
		if (!objs[i]) {
			ret = -ENOENT;
			goto err_put_objs;
		}
		if (to_nv_gem(objs[i])->kind == NV_RS_GEM_DMABUF) {
			struct sg_table *sgt = to_nv_gem(objs[i])->import_sgt;

			if (!sgt || !sgt->nents || !sgt->sgl) {
				ret = -EINVAL;
				goto err_put_objs;
			}
		}
		/* As in stock nv_drm_framebuffer_init(), a valid FB can exist without a scanout surface. */
		if (to_nv_gem(objs[i])->kind != NV_RS_GEM_NVKMS &&
		    !nv_rs_import_scannable(nv_dev, to_nv_gem(objs[i])))
			has_unscannable_import = true;
	}

	/*
	 * Match stock 580.178.04 (nvidia-drm-fb.c:158-251, nvkms-kapi.c:2231-2395,
	 * nvkms-surface.c:200-310):
	 * - Non-scanout import FBs keep generic DRM last-row bounds using the caller stride.
	 * - Scannable FBs resolve effective layout/pitch first (so imported implicit BL
	 *   pitchInBlocks overrides an oversized DRM caller pitch), enforce 1 KiB offset
	 *   alignment, explicit-BL 64B pitch alignment, multi-plane implicit consistency,
	 *   and full pitched plane extent (height * effective_pitch) within the backing
	 *   object (and single-segment dma-buf extent per SD-88).
	 */
	if (has_unscannable_import) {
		for (i = 0; i < num_planes; i++) {
			u64 min_size;

			if (check_mul_overflow((u64)(planes[i].height - 1U),
					       (u64)mode_cmd->pitches[i], &min_size) ||
			    check_add_overflow(min_size, planes[i].min_pitch, &min_size) ||
			    check_add_overflow(min_size, (u64)mode_cmd->offsets[i], &min_size) ||
			    min_size > objs[i]->size) {
				ret = -EINVAL;
				goto err_put_objs;
			}
			if (to_nv_gem(objs[i])->kind == NV_RS_GEM_DMABUF) {
				struct sg_table *sgt = to_nv_gem(objs[i])->import_sgt;

				if (sgt->nents == 1 && (u64)sg_dma_len(sgt->sgl) < min_size) {
					ret = -EINVAL;
					goto err_put_objs;
				}
			}
		}
	} else {
		bool has_mod = (mode_cmd->flags & DRM_MODE_FB_MODIFIERS) != 0;
		u64 fb_mod = has_mod ? mode_cmd->modifier[0] : NV_RS_DRM_MOD_INVALID;
		struct nv_rs_surface_resolved plane0 = { 0 };

		for (i = 0; i < num_planes; i++) {
			struct nv_rs_gem_object *nv_gem = to_nv_gem(objs[i]);
			struct nv_rs_surface_resolved resolved;

			if (!nv_rs_surface_offset_aligned((u64)mode_cmd->offsets[i])) {
				ret = -EINVAL;
				goto err_put_objs;
			}
			ret = nv_rs_drm_resolve_fb_layout(nv_dev, nv_gem, has_mod, fb_mod,
							  i, planes[i].width, planes[i].height,
							  mode_cmd->pitches[i], &resolved);
			if (ret)
				goto err_put_objs;
			if (i == 0) {
				plane0 = resolved;
			} else if (!resolved.explicit_modifier &&
				   (resolved.is_block_linear != plane0.is_block_linear ||
				    (resolved.is_block_linear &&
				     resolved.log2_gobs_y != plane0.log2_gobs_y))) {
				ret = -EINVAL;
				goto err_put_objs;
			}
			if (resolved.explicit_modifier && resolved.is_block_linear &&
			    (resolved.pitch_bytes == 0U ||
			     (resolved.pitch_bytes & NV_RS_SURFACE_BL_PITCH_ALIGN_MASK) != 0U)) {
				ret = -EINVAL;
				goto err_put_objs;
			}
			if ((u64)resolved.pitch_bytes < planes[i].min_pitch ||
			    !nv_rs_surface_extent_fits(planes[i].height, resolved.pitch_bytes,
						       (u64)mode_cmd->offsets[i],
						       objs[i]->size)) {
				ret = -EINVAL;
				goto err_put_objs;
			}
			if (nv_gem->kind == NV_RS_GEM_DMABUF &&
			    nv_gem->import_sgt->nents == 1 &&
			    !nv_rs_surface_extent_fits(planes[i].height, resolved.pitch_bytes,
						       (u64)mode_cmd->offsets[i],
						       (u64)sg_dma_len(nv_gem->import_sgt->sgl))) {
				ret = -EINVAL;
				goto err_put_objs;
			}
		}
	}

	nv_fb = kzalloc(sizeof(*nv_fb), GFP_KERNEL);
	if (!nv_fb) {
		ret = -ENOMEM;
		goto err_put_objs;
	}

	nv_fb->nv_gem = to_nv_gem(objs[0]);
	nv_fb->has_modifier = (mode_cmd->flags & DRM_MODE_FB_MODIFIERS) != 0;
	nv_fb->has_unscannable_import = has_unscannable_import;
	if (nv_fb->nv_gem->kind == NV_RS_GEM_NVKMS) {
		struct nv_rs_kms_device *kms;
		int idx;

		/* ADDFB runs outside an nv_rs ioctl's drm_dev_enter(): the device and the object's KMS memory are
		 * read inside a section */
		ret = 0;
		kms = nv_rs_kms_enter(nv_dev, &idx);
		if (kms && nv_fb->nv_gem->kms_mem && nv_kms.prepare_scanout)
			ret = nv_kms.prepare_scanout(kms, nv_fb->nv_gem->kms_mem);
		nv_rs_kms_exit(idx);
		if (ret) {
			kfree(nv_fb);
			goto err_put_objs;
		}
	}
	for (i = 0; i < num_planes; i++)
		nv_fb->base.obj[i] = objs[i];
#ifdef NV_RS_HAVE_DRM_FB_CREATE_FORMAT_INFO
	drm_helper_mode_fill_fb_struct(dev, &nv_fb->base, fmt_info, mode_cmd);
#else
	drm_helper_mode_fill_fb_struct(dev, &nv_fb->base, mode_cmd);
#endif
	ret = drm_framebuffer_init(dev, &nv_fb->base, &nv_rs_fb_funcs);
	if (ret) {
		kfree(nv_fb);
		goto err_put_objs;
	}
	return &nv_fb->base;

err_put_objs:
	for (i = 0; i < num_planes; i++) {
		if (objs[i])
			drm_gem_object_put(objs[i]);
	}
	return ERR_PTR(ret);
}

#if defined(DRM_FBDEV_TTM_DRIVER_OPS) && defined(NV_RS_HAVE_DRM_IOSYS_MAP)
/* True only for the device's registered drm_fb_helper client (drm_fbdev_ttm),
 * which renders into a vzalloc shadow buffer and pairs every transient
 * drm_client_buffer_vmap_local() memcpy_toio blit with an immediate
 * vunmap_local(). Other in-kernel DRM clients (e.g. drm_log) may hold a
 * persistent vmap until their own teardown and must stay on page-backed
 * system memory so BAR1 revocation can never block on them (SD-241). */
static bool nv_rs_is_fbdev_ttm_client(const struct drm_file *file_priv,
				      const struct drm_device *dev)
{
	const struct drm_fb_helper *fbh;

	if (!file_priv || file_priv->filp || !dev)
		return false;
	fbh = READ_ONCE(dev->fb_helper);
	return fbh && READ_ONCE(fbh->client.file) == file_priv;
}

/* Whether drm_fbdev_ttm's buffer has to be re-made in system memory (stock
 * divergence SD-241). Video memory behind a dynamic BAR1 window (bar1_cookie != 0)
 * loses the window at suspend and runtime teardown (kms_revoke_dyn_bar1) and
 * nothing maps it again, so the console would stop updating after the first
 * resume; a static BAR1 mapping survives and stays on video memory. System
 * memory returned by a non-forced allocation also needs NV_RS_KMS_ALLOC_FORCE_SYSMEM
 * so pre-C97E gets a bound display context DMA and C97E+ builds its DMA-mapped
 * fbdev_sgt. */
static bool nv_rs_fbdev_mem_needs_sysmem(const struct nv_rs_drm_device *nv_dev,
					 const struct nv_rs_kms_memory *mem)
{
	if (mem->is_vidmem)
		return !mem->bar1_phys || mem->bar1_cookie != 0 || mem->bar1_revoked;
	if (nv_rs_has_c97e_window(nv_dev))
		return true;
	return mem->rm_ctxdma_handle == 0U && nv_rs_has_window(nv_dev);
}
#endif

/* Userspace draws into its dumb buffers with the CPU: like stock (580.178.04
 * nvidia-drm-gem-nvkms-memory.c, nv_drm_dumb_create) BAR1 is mapped here, where another
 * backing can still be chosen, and not at the mmap. The static window comes first because a
 * dynamic mapping is gone after a suspend (stock divergence SD-1964). */
static struct nv_rs_gem_object *nv_rs_gem_create_user_dumb(struct nv_rs_drm_device *nv_dev,
							   u64 size)
{
	struct nv_rs_gem_object *nv_gem;

	nv_gem = nv_rs_gem_create_nvkms(nv_dev, size, 0, 0, NV_RS_KMS_ALLOC_STATIC_BAR1);
	if (!IS_ERR(nv_gem) || PTR_ERR(nv_gem) != -ENOMEM)
		return nv_gem;
	nv_gem = nv_rs_gem_create_nvkms(nv_dev, size, 0, 0, 0U);
	if (!IS_ERR(nv_gem)) {
		struct nv_rs_kms_memory *mem;
		bool usable;
		int idx;

		/* the GPU's removal gives kms_mem back */
		mem = nv_rs_kms_enter(nv_dev, &idx) ? nv_gem->kms_mem : NULL;
		/* system memory reaches a C97E window only through the fbdev_sgt of a forced allocation */
		usable = mem && (mem->is_vidmem ? nv_rs_kms_mem_bar1(nv_dev, mem) == 0 :
						  !nv_rs_has_c97e_window(nv_dev));
		nv_rs_kms_exit(idx);
		if (usable)
			return nv_gem;
		drm_gem_object_put(&nv_gem->base);
	}
	return nv_rs_gem_create_nvkms(nv_dev, size, 0, 0, NV_RS_KMS_ALLOC_FORCE_SYSMEM);
}

static int nv_rs_dumb_create(struct drm_file *file_priv, struct drm_device *dev,
			     struct drm_mode_create_dumb *args)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct nv_rs_gem_object *nv_gem;
	u64 pitch, size;
	int ret;

	if (!args->width || !args->height || !args->bpp)
		return -EINVAL;

	pitch = ALIGN((u64)args->width * DIV_ROUND_UP(args->bpp, 8), 256);
	size = PAGE_ALIGN(pitch * args->height);

	{
		bool is_kernel_client = (!file_priv || !file_priv->filp);
#if defined(DRM_FBDEV_TTM_DRIVER_OPS) && defined(NV_RS_HAVE_DRM_IOSYS_MAP)
		bool is_fbdev_ttm = nv_rs_is_fbdev_ttm_client(file_priv, dev);

		/* Stock 580.178.04 nvidia-drm-drv.c:2074-2078 and
		 * nvidia-drm-gem-nvkms-memory.c:194-209, 325-387 back dumb buffers
		 * with video memory when hasVideoMemory is set and expose a BAR1 WC
		 * mapping through prime_vmap. Here only the device's drm_fbdev_ttm
		 * client (transient vmap_local/vunmap_local shadow-buffer blits) gets
		 * revocable static-BAR1 VRAM with forced-sysmem fallback, while
		 * userspace dumb buffers refuse kernel BAR1 vmaps (#1525) and other
		 * in-kernel DRM clients stay on page-backed sysmem (stock divergence
		 * SD-241). */
		if (is_fbdev_ttm) {
			bool retry_sysmem;

			nv_gem = nv_rs_gem_create_nvkms_ext(nv_dev, size, 0, 0,
							    NV_RS_KMS_ALLOC_STATIC_BAR1, true);
			retry_sysmem = (IS_ERR(nv_gem) &&
					PTR_ERR(nv_gem) == -ENOMEM);
			if (!IS_ERR(nv_gem)) {
				struct nv_rs_kms_device *kms;
				bool kms_gone;
				int idx;

				kms = nv_rs_kms_enter(nv_dev, &idx);
				kms_gone = (!kms || !nv_gem->kms_mem);
				if (!kms_gone)
					retry_sysmem = nv_rs_fbdev_mem_needs_sysmem(
						nv_dev, nv_gem->kms_mem);
				nv_rs_kms_exit(idx);
				if (kms_gone) {
					drm_gem_object_put(&nv_gem->base);
					return -ENODEV;
				}
				if (retry_sysmem)
					drm_gem_object_put(&nv_gem->base);
			}
			if (retry_sysmem)
				nv_gem = nv_rs_gem_create_nvkms_ext(
					nv_dev, size, 0, 0,
					NV_RS_KMS_ALLOC_FORCE_SYSMEM, true);
		} else if (is_kernel_client) {
			nv_gem = nv_rs_gem_create_nvkms(nv_dev, size, 0, 0,
							NV_RS_KMS_ALLOC_FORCE_SYSMEM);
		} else {
			nv_gem = nv_rs_gem_create_user_dumb(nv_dev, size);
		}
#else
		/* Pre-drm_fbdev_ttm generic helpers keep a persistent vmap pointer;
		 * back in-kernel clients with scannable page-backed sysmem (#1525,
		 * stock divergence SD-241). */
		nv_gem = is_kernel_client ?
			nv_rs_gem_create_nvkms(nv_dev, size, 0, 0, NV_RS_KMS_ALLOC_FORCE_SYSMEM) :
			nv_rs_gem_create_user_dumb(nv_dev, size);
#endif
	}
	if (IS_ERR(nv_gem))
		return PTR_ERR(nv_gem);

	ret = drm_gem_handle_create(file_priv, &nv_gem->base, &args->handle);
	drm_gem_object_put(&nv_gem->base);
	if (ret)
		return ret;

	args->pitch = (u32)pitch;
	args->size = size;
	return 0;
}

/*
 * The helper callbacks below receive the atomic state container, which newer
 * kernels name struct drm_atomic_commit (NV_RS_HAVE_DRM_ATOMIC_COMMIT, probed
 * from <drm/drm_atomic.h> in compat_probes.mk) and older ones
 * struct drm_atomic_state.
 */
#ifdef NV_RS_HAVE_DRM_ATOMIC_COMMIT
typedef struct drm_atomic_commit nv_rs_drm_atomic_state_t;
#else
typedef struct drm_atomic_state nv_rs_drm_atomic_state_t;
#endif

static u64 nv_rs_drm_current_start_time(void)
{
	struct task_struct *leader = READ_ONCE(current->group_leader);

	return (u64)(leader ? leader : current)->start_boottime;
}

static void nv_rs_drm_clear_master_locked(struct nv_rs_drm_device *nv_dev)
{
	u32 prev_pid = (u32)atomic_xchg(&nv_dev->master_pid, 0);
	u64 prev_start = (u64)atomic64_xchg(&nv_dev->master_start_time, 0);

	if ((prev_pid != 0 || prev_start != 0) && nv_kms.set_drm_master)
		nv_kms.set_drm_master(nv_dev->gpu_id, 0, 0);
}

static int nv_rs_drm_match_master_filp(const void *target, struct file *f,
				       unsigned fd)
{
	(void)fd;
	return f == target ? 1 : 0;
}

static void nv_rs_drm_clear_master(struct nv_rs_drm_device *nv_dev)
{
	if (!nv_dev)
		return;
	mutex_lock(&nv_dev->master_lock);
	nv_dev->active_master_file = NULL;
	nv_dev->active_master_filp = NULL;
	nv_rs_drm_clear_master_locked(nv_dev);
	mutex_unlock(&nv_dev->master_lock);
}

/* The boot route of the device's KMS side (nv_rs_kms_boot_route), read inside a section; false once the GPU's removal
 * took the KMS device (nv_rs_drm_detach_kms), with nothing written. */
static bool nv_rs_drm_boot_route(struct nv_rs_drm_device *nv_dev, u32 *boot, u32 *dpy, u32 *sides)
{
	struct nv_rs_kms_device *kms;
	int idx;

	kms = nv_rs_kms_enter(nv_dev, &idx);
	if (kms)
		nv_rs_kms_boot_route(kms, boot, dpy, sides);
	nv_rs_kms_exit(idx);
	return kms != NULL;
}

/* A published boot state can precede hardware programming by a nonblocking
 * worker. Hold its CRTC lock to stabilize the prerequisite until state swap.
 * Wait before entering KMS (and its commit_lock), without adding a boot flip.
 */
static int nv_rs_wait_boot_commit(struct nv_rs_drm_device *nv_dev,
				  nv_rs_drm_atomic_state_t *state, bool nonblock)
{
	u32 boot, dpy, sides, i;
	struct drm_crtc_state *cs;
	long ret;

	if (!nv_rs_drm_boot_route(nv_dev, &boot, &dpy, &sides))
		return 0;
	if (!dpy || boot >= nv_dev->num_heads ||
	    drm_atomic_get_new_crtc_state(state, &nv_dev->crtcs[boot].base))
		return 0;
	for (i = 0; i < nv_dev->num_heads; i++) {
		cs = drm_atomic_get_new_crtc_state(state, &nv_dev->crtcs[i].base);
		if ((sides & BIT(i)) && cs && cs->active && drm_atomic_crtc_needs_modeset(cs))
			break;
	}
	if (i == nv_dev->num_heads)
		return 0;
	ret = drm_modeset_lock(&nv_dev->crtcs[boot].base.mutex, state->acquire_ctx);
	if (ret)
		return (int)ret;
	cs = nv_dev->crtcs[boot].base.state;
	if (!cs || !cs->commit)
		return 0;
	if (nonblock)
		return completion_done(&cs->commit->hw_done) ? 0 : -EBUSY;
	ret = wait_for_completion_interruptible_timeout(&cs->commit->hw_done, 10 * HZ);
	if (NV_RS_WAIT_TIMEOUT("nvidia_rs_drm", ret == 0, 10000, "boot CRTC commit hardware"))
		return -ETIMEDOUT;
	return ret < 0 ? (int)ret : 0;
}

static int nv_rs_drm_atomic_commit(struct drm_device *dev,
				   nv_rs_drm_atomic_state_t *state,
				   bool nonblock)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	int ret = nv_rs_wait_boot_commit(nv_dev, state, nonblock);

	if (ret)
		return ret;

	/* DRM core enforces drm_is_current_master(file_priv) before invoking
	 * .atomic_commit from userspace (current->mm != NULL), which allows both
	 * the root DRM master and DRM lessees and can race with master transfer.
	 * Under master_lock, verify that current->files holds the active root
	 * master's exact struct file * (resolved from active_master_file after
	 * DRM open completes) so neither a stale pre-transfer master nor a lessee
	 * can replace the root compositor's desktop boost (while logind
	 * SCM_RIGHTS fd-passing preserves the exact struct file *). */
	if (nv_dev && current->mm != NULL && current->files != NULL) {
		u32 pid = (u32)task_tgid_nr(current);
		u64 start_time = nv_rs_drm_current_start_time();

		if (unlikely(pid != 0 &&
			     ((u32)atomic_read(&nv_dev->master_pid) != pid ||
			      (u64)atomic64_read(&nv_dev->master_start_time) != start_time))) {
			struct file *master_filp;

			mutex_lock(&nv_dev->master_lock);
			master_filp = nv_dev->active_master_filp;
			if (!master_filp && nv_dev->active_master_file != NULL) {
				/* On initial open (from_open=true), drm_master_open()
				 * calls master_set before drm_open_helper() assigns
				 * file_priv->filp. Resolve and cache it once open
				 * has completed. */
				master_filp = READ_ONCE(nv_dev->active_master_file->filp);
				if (master_filp)
					nv_dev->active_master_filp = master_filp;
			}
			if (!nv_dev->removing &&
			    nv_dev->active_master_file != NULL &&
			    master_filp != NULL &&
			    iterate_fd(current->files, 0,
				       nv_rs_drm_match_master_filp,
				       master_filp) != 0 &&
			    ((u32)atomic_read(&nv_dev->master_pid) != pid ||
			     (u64)atomic64_read(&nv_dev->master_start_time) != start_time)) {
				atomic64_set(&nv_dev->master_start_time, (s64)start_time);
				atomic_set(&nv_dev->master_pid, (int)pid);
				if (nv_kms.set_drm_master)
					nv_kms.set_drm_master(nv_dev->gpu_id,
							      pid, start_time);
			}
			mutex_unlock(&nv_dev->master_lock);
		}
	}
	/* DRM counts the flip of a legacy cursor update as done at once, so the commits after it do not wait for it.
	 * One that takes a full commit carries a window flip, and those piled up in the window's ring until its
	 * framebuffer was gone. Stock waits for the previous flip in every commit (nv_drm_atomic_commit), so only the
	 * update that just moves the cursor stays unsynchronised. */
	if (!state->async_update)
		state->legacy_cursor_update = false;
	return drm_atomic_helper_commit(dev, state, nonblock);
}

/* With the firmware DP connected every active secondary requires the
 * boot connector on its own active CRTC. Turning all heads off is legal.
 */
static bool nv_rs_boot_topology_valid(u32 active, u32 boot, u32 sides,
				      u32 boot_connector)
{
	return !active || (boot_connector == boot && (active & boot) &&
			   !(active & ~(sides | boot)));
}

static int nv_rs_drm_atomic_check(struct drm_device *dev,
				  nv_rs_drm_atomic_state_t *state)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	u32 i, boot, dpy, sides, active = 0, assigned = 0;
	int ret;

	/* An identical-mode modeset (same mode, active, and binding) does not
	 * set DRM's needs_modeset flags on its own. Legacy cursor and SETPLANE
	 * updates also leave allow_modeset true, so require that the commit
	 * carries an attached new connector state (SETCRTC, in-kernel restore,
	 * and atomic modesets do; plane-only updates do not) and is not a
	 * legacy cursor update before marking mode_changed. */
	if (state->allow_modeset && !state->legacy_cursor_update) {
		for (i = 0; i < nv_dev->num_heads; i++) {
			struct drm_crtc *crtc = &nv_dev->crtcs[i].base;
			struct drm_crtc_state *cs =
				drm_atomic_get_new_crtc_state(state, crtc);
			u32 ci;

			if (!cs || !cs->enable || !cs->active || cs->async_flip)
				continue;
			for (ci = 0; ci < nv_dev->num_connectors; ci++) {
				struct nv_rs_drm_connector *nv_conn =
					&nv_dev->connectors[ci];
				struct drm_connector_state *conn_st =
					drm_atomic_get_new_connector_state(
						state, &nv_conn->base);

				if (conn_st && conn_st->crtc == crtc &&
				    nv_rs_conn_route_needs_modeset(nv_conn, cs)) {
					cs->mode_changed = true;
					break;
				}
			}
		}
	}
	ret = drm_atomic_helper_check(dev, state);

	if (ret)
		return ret;
	for (i = 0; i < nv_dev->num_heads; i++) {
		struct drm_crtc_state *cs =
			drm_atomic_get_new_crtc_state(state, &nv_dev->crtcs[i].base);

		if (cs && drm_atomic_crtc_needs_modeset(cs))
			break;
	}
	if (i == nv_dev->num_heads)
		return 0;
	if (!nv_rs_drm_boot_route(nv_dev, &boot, &dpy, &sides) || !dpy)
		return 0;

	/* Inspect unchanged state under its locks without adding extra CRTCs
	 * to the transaction or generating additional flips. */
	ret = drm_modeset_lock(&dev->mode_config.connection_mutex, state->acquire_ctx);
	if (ret)
		return ret;
	for (i = 0; i < nv_dev->num_heads; i++) {
		struct drm_crtc *crtc = &nv_dev->crtcs[i].base;
		struct drm_crtc_state *cs = drm_atomic_get_new_crtc_state(state, crtc);

		if (!cs) {
			ret = drm_modeset_lock(&crtc->mutex, state->acquire_ctx);
			if (ret)
				return ret;
			cs = crtc->state;
		}
		if (cs && cs->active)
			active |= BIT(i);
	}
	for (i = 0; i < nv_dev->num_connectors; i++) {
		struct nv_rs_drm_connector *conn = &nv_dev->connectors[i];
		struct drm_connector_state *cs;

		if (!nv_rs_conn_matches_dpy(conn, dpy))
			continue;
		cs = drm_atomic_get_new_connector_state(state, &conn->base);
		if (!cs)
			cs = conn->base.state;
		if (cs && cs->crtc)
			assigned = BIT(to_nv_crtc(cs->crtc)->head);
		break;
	}
	return nv_rs_boot_topology_valid(active, BIT(boot), sides, assigned) ? 0 : -EINVAL;
}

static const struct drm_mode_config_funcs nv_rs_mode_config_funcs = {
	.fb_create     = nv_rs_fb_create,
	.atomic_check  = nv_rs_drm_atomic_check,
	.atomic_commit = nv_rs_drm_atomic_commit,
};

/* ---- Planes ---- */

/* Linux 6.1 renamed DRM_PLANE_HELPER_NO_SCALING (1 << 16) to DRM_PLANE_NO_SCALING. */
#ifndef DRM_PLANE_NO_SCALING
#ifdef DRM_PLANE_HELPER_NO_SCALING
#define DRM_PLANE_NO_SCALING DRM_PLANE_HELPER_NO_SCALING
#else
#define DRM_PLANE_NO_SCALING (1 << 16)
#endif
#endif

static int nv_rs_plane_atomic_check(struct drm_plane *plane,
				    nv_rs_drm_atomic_state_t *state)
{
	struct drm_plane_state *new_state = drm_atomic_get_new_plane_state(state, plane);
	struct drm_crtc_state *crtc_state;
	struct nv_rs_gem_object *nv_gem;
	bool no_scanout;
	int idx;

	if (!new_state->crtc || !new_state->fb)
		return 0;
	if (to_nv_fb(new_state->fb)->has_unscannable_import)
		return -EINVAL;
	/* Stock refuses every sysmem fb here (pSurface NULL). Ours that got a ContextDma when it was allocated passes
	 * (stock divergence SD-1964d). */
	nv_gem = to_nv_fb(new_state->fb)->nv_gem;
	no_scanout = nv_rs_kms_enter(to_nv_drm_dev(plane->dev), &idx) && nv_gem && nv_gem->kms_mem &&
		     READ_ONCE(nv_gem->kms_mem->no_scanout) &&
		     nv_gem->kms_mem->rm_ctxdma_handle == 0U;
	nv_rs_kms_exit(idx);
	if (no_scanout) {
		pr_warn_ratelimited("nvidia_rs_drm: plane %u: fb %u memory cannot be scanned out\n",
				    plane->base.id, new_state->fb->base.id);
		return -EINVAL;
	}
	if (plane->type == DRM_PLANE_TYPE_CURSOR) {
		struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(plane->dev);
		struct drm_framebuffer *fb = new_state->fb;
		struct nv_rs_drm_fb *nv_fb = to_nv_fb(fb);
		const struct nv_rs_gem_object *gem = nv_fb->nv_gem;
		u32 w = fb->width;

		if (new_state->crtc_w > 256 || new_state->crtc_h > 256)
			return -EINVAL;
		if (nv_rs_has_window(nv_dev)) {
			struct nv_rs_surface_resolved surf;
			int ret;

			/* The cursor uses the whole NVKMS image from offset 0 (stock divergence
			 * SD-4866c). R580 nvEvoGetHeadSetControlCursorValueC3 requires a square
			 * pitch-linear image, 256-byte rows even for 32x32, and a valid storage
			 * pitch (nvkms-evo3.c:6511-6567, 6705-6709; nvkms-evo1.c:455-474). */
			if (!gem || gem->kind != NV_RS_GEM_NVKMS || w != fb->height ||
			    fb->offsets[0] != 0U ||
			    (w != 32 && w != 64 && w != 128 && w != 256) ||
			    new_state->crtc_w != w || new_state->crtc_h != w ||
			    gem->base.size < (w == 32 ? 8192 : w * w * 4))
				return -EINVAL;
			ret = nv_rs_drm_resolve_fb_layout(nv_dev, gem,
							  nv_fb->has_modifier, fb->modifier,
							  0U, w, w, fb->pitches[0], &surf);
			if (ret)
				return ret;
			if (!nv_rs_surface_pitch_valid_for_cursor(surf.is_block_linear,
								  surf.pitch_bytes,
								  (u64)w * 4ULL) ||
			    !nv_rs_surface_extent_fits(w, surf.pitch_bytes,
						       (u64)fb->offsets[0],
						       gem->base.size))
				return -EINVAL;
		}
	}
	if (plane->type == DRM_PLANE_TYPE_PRIMARY) {
		struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(plane->dev);
		struct drm_framebuffer *fb = new_state->fb;
		struct nv_rs_drm_fb *nv_fb = to_nv_fb(fb);
		bool has_window = nv_rs_has_window(nv_dev);

		if (has_window) {
			u32 max_dim = nv_rs_surface_max_dim(nv_dev->caps.window_channel_class);
			u64 min_pitch = fb->format ?
					drm_format_info_min_pitch(fb->format, 0, fb->width) :
					0ULL;
			struct nv_rs_surface_resolved surf;
			int ret;

			/* R580 ValidateSurfaceSize + nvEvoGetHeadSetStoragePitchValue +
			 * ValidatePlaneProperties: resolve layout/pitch once (preserving
			 * imported implicit BL params and 32x32 pitch=128->256), enforce
			 * 256B linear / 64B BL pitch alignment and caps, class max dims,
			 * 1 KiB offset alignment, and full pitched backing extent. */
			if (fb->width == 0U || fb->height == 0U ||
			    fb->width > max_dim || fb->height > max_dim ||
			    !nv_rs_surface_offset_aligned((u64)fb->offsets[0]))
				return -EINVAL;
			ret = nv_rs_drm_resolve_fb_layout(nv_dev, nv_fb->nv_gem,
							  nv_fb->has_modifier, fb->modifier,
							  0U, fb->width, fb->height,
							  fb->pitches[0], &surf);
			if (ret)
				return ret;
			if (!nv_rs_surface_pitch_valid_for_layer(surf.is_block_linear,
								 surf.pitch_bytes,
								 min_pitch))
				return -EINVAL;
			if (nv_fb->nv_gem &&
			    !nv_rs_surface_extent_fits(fb->height, surf.pitch_bytes,
						       (u64)fb->offsets[0],
						       nv_fb->nv_gem->base.size))
				return -EINVAL;
		} else {
			u32 pitch = nv_rs_surface_normalize_cursor_pitch(
				fb->width, fb->height, fb->pitches[0]);

			if (pitch < 64U || (pitch & NV_RS_SURFACE_BL_PITCH_ALIGN_MASK) != 0U)
				return -EINVAL;
		}
		if (((new_state->src_x | new_state->src_y |
		      new_state->src_w | new_state->src_h) & 0xffffU) != 0U)
			return -EINVAL;
		if ((new_state->src_x >> 16) > 0xffffU ||
		    (new_state->src_y >> 16) > 0xffffU ||
		    (new_state->src_w >> 16) > 0x7fffU ||
		    (new_state->src_h >> 16) > 0x7fffU)
			return -EINVAL;
	}
	crtc_state = drm_atomic_get_new_crtc_state(state, new_state->crtc);
	if (!crtc_state)
		return 0;
	return drm_atomic_helper_check_plane_state(new_state, crtc_state,
						   DRM_PLANE_NO_SCALING,
						   DRM_PLANE_NO_SCALING,
						   plane->type != DRM_PLANE_TYPE_PRIMARY,
						   true);
}

static void nv_rs_plane_atomic_update(struct drm_plane *plane,
				      nv_rs_drm_atomic_state_t *state)
{
	(void)plane;
	(void)state;
}

static bool nv_rs_plane_format_mod_supported(struct drm_plane *plane,
					     u32 format, u64 modifier)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(plane->dev);
	size_t i;

	(void)format;
	if (modifier == DRM_FORMAT_MOD_LINEAR)
		return true;
	for (i = 0; i < ARRAY_SIZE(nv_dev->modifiers); i++) {
		if (nv_dev->modifiers[i] == DRM_FORMAT_MOD_INVALID)
			break;
		if (nv_dev->modifiers[i] == modifier)
			return true;
	}
	return false;
}

#ifdef NV_RS_HAVE_DRM_ATOMIC_ASYNC_CHECK_FLIP
static int nv_rs_cursor_atomic_async_check(struct drm_plane *plane,
					   nv_rs_drm_atomic_state_t *state,
					   bool flip)
#else
static int nv_rs_cursor_atomic_async_check(struct drm_plane *plane,
					   nv_rs_drm_atomic_state_t *state)
#endif
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(plane->dev);
	struct drm_plane_state *old_state = drm_atomic_get_old_plane_state(state, plane);
	struct drm_plane_state *new_state = drm_atomic_get_new_plane_state(state, plane);
	struct drm_crtc_state *crtc_state;

#ifdef NV_RS_HAVE_DRM_ATOMIC_ASYNC_CHECK_FLIP
	if (flip)
		return -EINVAL;
#endif
	if (plane->type != DRM_PLANE_TYPE_CURSOR || !old_state || !new_state)
		return -EINVAL;
	/* only whether there is a device: the update moves the cursor inside a section */
	if (!READ_ONCE(nv_dev->kms_dev) || !nv_kms.move_cursor)
		return -EINVAL;
	/* Fast CursorImm PIO only moves an already-bound cursor surface on the same active CRTC. */
	if (!old_state->crtc || old_state->crtc != new_state->crtc)
		return -EINVAL;
	if (!old_state->fb || old_state->fb != new_state->fb)
		return -EINVAL;
	if (!new_state->fb->base.id ||
	    READ_ONCE(to_nv_crtc(new_state->crtc)->hw_cursor_fb_id) != new_state->fb->base.id)
		return -EINVAL;
	if (!old_state->visible || !new_state->visible || new_state->fence)
		return -EINVAL;
	if (old_state->crtc_w != new_state->crtc_w ||
	    old_state->crtc_h != new_state->crtc_h ||
	    old_state->src_w != new_state->src_w ||
	    old_state->src_h != new_state->src_h)
		return -EINVAL;
	crtc_state = drm_atomic_get_new_crtc_state(state, new_state->crtc);
	if (!crtc_state)
		crtc_state = new_state->crtc->state;
	if (!crtc_state || !crtc_state->active || drm_atomic_crtc_needs_modeset(crtc_state))
		return -EINVAL;
	return 0;
}

static void nv_rs_cursor_atomic_async_update(struct drm_plane *plane,
					     nv_rs_drm_atomic_state_t *state)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(plane->dev);
	struct drm_plane_state *new_state = drm_atomic_get_new_plane_state(state, plane);
	struct nv_rs_drm_crtc *nv_crtc = new_state->crtc ? to_nv_crtc(new_state->crtc) : NULL;
	struct nv_rs_kms_device *kms;
	int idx;

	if (nv_crtc)
		mutex_lock(&nv_crtc->cursor_lock);

	plane->state->src_x = new_state->src_x;
	plane->state->src_y = new_state->src_y;
	plane->state->src_w = new_state->src_w;
	plane->state->src_h = new_state->src_h;
	plane->state->crtc_x = new_state->crtc_x;
	plane->state->crtc_y = new_state->crtc_y;
	plane->state->crtc_w = new_state->crtc_w;
	plane->state->crtc_h = new_state->crtc_h;
	plane->state->src = new_state->src;
	plane->state->dst = new_state->dst;
	plane->state->visible = new_state->visible;

	kms = nv_rs_kms_enter(nv_dev, &idx);
	if (kms && nv_kms.move_cursor && nv_crtc) {
		if (nv_kms.move_cursor(kms,
				       nv_crtc->head,
				       new_state->crtc_x,
				       new_state->crtc_y) != 0)
			WRITE_ONCE(nv_crtc->hw_cursor_fb_id, 0);
	}
	nv_rs_kms_exit(idx);

	if (nv_crtc)
		mutex_unlock(&nv_crtc->cursor_lock);
}

static const struct drm_plane_helper_funcs nv_rs_plane_helper_funcs = {
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_DMABUF)
	.prepare_fb    = drm_gem_plane_helper_prepare_fb,
#endif
	.atomic_check  = nv_rs_plane_atomic_check,
	.atomic_update = nv_rs_plane_atomic_update,
};

static const struct drm_plane_helper_funcs nv_rs_cursor_plane_helper_funcs = {
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_DMABUF)
	.prepare_fb         = drm_gem_plane_helper_prepare_fb,
#endif
	.atomic_check       = nv_rs_plane_atomic_check,
	.atomic_update      = nv_rs_plane_atomic_update,
	.atomic_async_check = nv_rs_cursor_atomic_async_check,
	.atomic_async_update = nv_rs_cursor_atomic_async_update,
};

static const struct drm_plane_funcs nv_rs_plane_funcs = {
	.update_plane           = drm_atomic_helper_update_plane,
	.disable_plane          = drm_atomic_helper_disable_plane,
	.destroy                = drm_plane_cleanup,
#if defined(NV_RS_HAVE_DRM_ATOMIC_CREATE_STATE)
	.atomic_create_state    = drm_atomic_helper_plane_create_state,
#else
	.reset                  = drm_atomic_helper_plane_reset,
#endif
	.atomic_duplicate_state = drm_atomic_helper_plane_duplicate_state,
	.atomic_destroy_state   = drm_atomic_helper_plane_destroy_state,
	.format_mod_supported   = nv_rs_plane_format_mod_supported,
};

/* ---- CRTCs ---- */

/* Inside a section (nv_rs_kms_enter), which the GPU's removal waits for; enable_vblank may run in atomic context. */
static int nv_rs_crtc_enable_vblank(struct drm_crtc *crtc)
{
	struct nv_rs_kms_device *kms;
	int idx, ret = 0;

	kms = nv_rs_kms_enter(to_nv_drm_dev(crtc->dev), &idx);
	if (kms)
		ret = nv_kms.enable_vblank(kms, to_nv_crtc(crtc)->head);
	nv_rs_kms_exit(idx);
	return ret;
}

static void nv_rs_crtc_disable_vblank(struct drm_crtc *crtc)
{
	struct nv_rs_kms_device *kms;
	int idx;

	kms = nv_rs_kms_enter(to_nv_drm_dev(crtc->dev), &idx);
	if (kms)
		nv_kms.disable_vblank(kms, to_nv_crtc(crtc)->head);
	nv_rs_kms_exit(idx);
}

static void nv_rs_drm_mode_to_kms_timings(const struct drm_display_mode *mode,
					  struct nv_rs_kms_mode_timings *out)
{
	memset(out, 0, sizeof(*out));
	if (!mode)
		return;
	out->pixel_clock_khz = mode->clock > 0 ? (u32)mode->clock : 0U;
	out->hdisplay = mode->hdisplay;
	out->hsync_start = mode->hsync_start;
	out->hsync_end = mode->hsync_end;
	out->htotal = mode->htotal;
	out->vdisplay = mode->vdisplay;
	out->vsync_start = mode->vsync_start;
	out->vsync_end = mode->vsync_end;
	out->vtotal = mode->vtotal;
	out->flags = mode->flags;
}

static bool nv_rs_drm_pclk_exceeds_31bit_limit(const struct nv_rs_drm_device *nv_dev,
					     int clock_khz)
{
	/* Pre-C97D single-head NVDISP only programs a 31-bit pixel clock (<= 2,147,483,647 Hz). */
	return nv_dev && nv_dev->caps.display_present &&
	       nv_dev->caps.core_channel_class != 0U &&
	       nv_dev->caps.core_channel_class < 0xc97dU &&
	       clock_khz > 0 &&
	       (u64)clock_khz * 1000ULL > 0x7fffffffULL;
}

static bool nv_rs_async_flip_fb_programmable(struct nv_rs_drm_device *nv_dev,
					     struct drm_plane_state *ps)
{
	struct nv_rs_drm_fb *afb;
	struct nv_rs_gem_object *agem;

	if (!ps || !ps->fb || ps->fb->width == 0 || ps->fb->height == 0)
		return false;
	afb = to_nv_fb(ps->fb);
	agem = afb->nv_gem;
	if (!agem)
		return false;
	if (nv_dev->caps.window_channel_class >= 0xc97eU) {
		if (agem->kind == NV_RS_GEM_DMABUF &&
		    agem->import_sgt &&
		    agem->import_sgt->nents == 1 &&
		    agem->import_sgt->sgl)
			return (sg_dma_address(agem->import_sgt->sgl) + ps->fb->offsets[0]) != 0;
		return agem->kms_mem != NULL &&
		       agem->kms_mem->is_vidmem != 0;
	}
	return agem->kms_mem != NULL && agem->kms_mem->rm_ctxdma_handle != 0;
}

static int nv_rs_crtc_atomic_check_kms(struct drm_crtc *crtc,
				       nv_rs_drm_atomic_state_t *state,
				       struct nv_rs_kms_device *kms)
{
	struct drm_crtc_state *crtc_state = drm_atomic_get_new_crtc_state(state, crtc);
	struct nv_rs_drm_crtc_state *nv_cs;

	if (!crtc_state)
		return 0;
	nv_cs = to_nv_crtc_state(crtc_state);
	/* A plane-only commit keeps the route snapshot inherited from the last
	 * checked state (see duplicate_state), so its flush programs the route
	 * that state validated instead of a sibling staged since then. */
	if (drm_atomic_crtc_needs_modeset(crtc_state))
		nv_cs->has_route_snapshot = false;
	nv_cs->promote_pending_route = false;
	if (crtc_state->async_flip && drm_atomic_crtc_needs_modeset(crtc_state))
		return -EINVAL;
	if (!crtc_state->enable)
		return 0;
	if (crtc_state->active &&
	    (crtc_state->adjusted_mode.hdisplay == 0 ||
	     crtc_state->adjusted_mode.vdisplay == 0 ||
	     crtc_state->adjusted_mode.clock <= 0))
		return -EINVAL;
	if (crtc_state->active) {
		struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(crtc->dev);

		if (nv_rs_drm_pclk_exceeds_31bit_limit(nv_dev,
						       crtc_state->adjusted_mode.clock))
			return -EINVAL;
		if (crtc_state->async_flip) {
			struct drm_plane_state *aps = crtc->primary ?
				drm_atomic_get_new_plane_state(state, crtc->primary) : NULL;

			/* without `kms` the removal may be giving the backing's KMS memory back: nothing to look at
			 * and nothing to flip to */
			if (!kms)
				return -ENODEV;
			if (!aps && crtc->primary)
				aps = crtc->primary->state;
			if (!nv_rs_async_flip_fb_programmable(nv_dev, aps))
				return -EINVAL;
		}
		bool will_promote = drm_atomic_crtc_needs_modeset(crtc_state);
		u32 ci;

		/* Plane-only commits with an inherited snapshot keep the validated
		 * route (including while a nonblocking modeset is in flight), while
		 * refreshing ELD/audio capability if a newer probe matches the same
		 * display ID. Without a snapshot, capture the programmed route without
		 * promoting a staged DP++ sibling. */
		if (will_promote || !nv_cs->has_route_snapshot) {
			for (ci = 0; ci < nv_dev->num_connectors; ci++) {
				struct nv_rs_drm_connector *nv_conn = &nv_dev->connectors[ci];
				struct drm_connector_state *cs =
					drm_atomic_get_new_connector_state(state, &nv_conn->base);

				if (!cs)
					cs = nv_conn->base.state;
				if (cs && cs->crtc == crtc) {
					nv_rs_conn_snapshot_route(nv_conn, will_promote,
								  &nv_cs->route_info,
								  &nv_cs->route_eld, NULL);
					nv_cs->has_route_snapshot = true;
					nv_cs->promote_pending_route = will_promote;
					nv_cs->route_conn_idx = ci;
					break;
				}
			}
		} else if (nv_cs->route_conn_idx < nv_dev->num_connectors) {
			nv_rs_conn_refresh_eld(&nv_dev->connectors[nv_cs->route_conn_idx],
					       nv_cs->route_info.dpy_id,
					       &nv_cs->route_eld);
		}
		if (kms && nv_kms.validate_mode) {
			u32 fb_format = 0U;
			bool need_validate = will_promote;

			/* Format-only updates keep the last modeset's OR depth
			 * (stock divergence SD-1964c). Validate the new format only
			 * on a modeset, which is what reprograms the link. */
			if (crtc->primary) {
				struct drm_plane_state *ps =
					drm_atomic_get_new_plane_state(state, crtc->primary);

				if (!ps)
					ps = crtc->primary->state;
				if (ps && ps->fb && ps->fb->format)
					fb_format = ps->fb->format->format;
			}
			if (need_validate) {
				struct nv_rs_kms_mode_timings tm;
				u32 dpy_id = nv_cs->has_route_snapshot
						     ? nv_cs->route_info.dpy_id
						     : 0U;
				u32 conn_type = nv_cs->has_route_snapshot
							? nv_cs->route_info.type
							: 0U;
				u32 sor_index = nv_cs->has_route_snapshot
							? nv_cs->route_info.sor_index
							: 0U;

				nv_rs_drm_mode_to_kms_timings(&crtc_state->adjusted_mode, &tm);
				if (nv_kms.validate_mode(kms, dpy_id, conn_type,
							 sor_index, &tm, fb_format) != 0)
					return -EINVAL;
			}
		}
	}
	return 0;
}

/* nv_rs_crtc_atomic_check_kms() inside a section (nv_rs_kms_enter), which the GPU's removal waits for */
static int nv_rs_crtc_atomic_check(struct drm_crtc *crtc,
				   nv_rs_drm_atomic_state_t *state)
{
	int ret;
	int idx;

	ret = nv_rs_crtc_atomic_check_kms(crtc, state, nv_rs_kms_enter(to_nv_drm_dev(crtc->dev), &idx));
	nv_rs_kms_exit(idx);
	return ret;
}

static void nv_rs_crtc_atomic_enable(struct drm_crtc *crtc,
				     nv_rs_drm_atomic_state_t *state)
{
	(void)state;
	drm_crtc_vblank_on(crtc);
}

static void nv_rs_crtc_atomic_disable_kms(struct drm_crtc *crtc,
					  nv_rs_drm_atomic_state_t *state,
					  struct nv_rs_kms_device *kms)
{
	struct nv_rs_drm_crtc *nv_crtc = to_nv_crtc(crtc);
	struct nv_rs_kms_head_commit commit;

	(void)state;
	/* Detach scanout window and wait for Core UPDATE completion before
	 * disabling vblank so atomic_flush never signals completion while scanout runs. */
	mutex_lock(&nv_crtc->cursor_lock);
	if (kms) {
		int rc = 0, tries;

		memset(&commit, 0, sizeof(commit));
		commit.head = nv_crtc->head;
		commit.enable = 0;
		for (tries = 0; tries < 3; tries++) {
			rc = nv_kms.commit_head(kms, &commit);
			if (rc != -EBUSY)
				break;
			usleep_range(1000, 2000);
		}
		if (rc != 0)
			pr_warn_ratelimited("nvidia_rs_drm: head %u disable commit failed (%d)\n",
					    commit.head, rc);
	}
	WRITE_ONCE(nv_crtc->hw_cursor_fb_id, 0);
	mutex_unlock(&nv_crtc->cursor_lock);
	drm_crtc_vblank_off(crtc);
	if (crtc->state && !crtc->state->active && crtc->state->event) {
		unsigned long flags;

		spin_lock_irqsave(&crtc->dev->event_lock, flags);
		drm_crtc_send_vblank_event(crtc, crtc->state->event);
		crtc->state->event = NULL;
		spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
	}
}

/* nv_rs_crtc_atomic_disable_kms() inside a section (nv_rs_kms_enter), which the GPU's removal waits for */
static void nv_rs_crtc_atomic_disable(struct drm_crtc *crtc,
				      nv_rs_drm_atomic_state_t *state)
{
	int idx;

	nv_rs_crtc_atomic_disable_kms(crtc, state, nv_rs_kms_enter(to_nv_drm_dev(crtc->dev), &idx));
	nv_rs_kms_exit(idx);
}

/* Extract highest CEA-861 SAD sample-rate code (1..7: 32..192 kHz) matching
 * NVIDIA 580.178.04 nvkms-hdmi.c:GetMaxSampleRateExtBlock(), defaulting to
 * 3 (48 kHz basic audio) when no SAD rate bits are present. */
static u8 nv_rs_eld_max_freq_code(const u8 *eld, u32 len)
{
	u32 ver, mnl, sad_count, i;
	u8 rate_mask = 0;

	if (!eld || len < 20U)
		return 3U;
	ver = (eld[0] >> 3) & 0x1fU;
	if (ver != 2U && ver != 31U)
		return 3U;
	mnl = eld[4] & 0x1fU;
	if (mnl > 16U)
		return 3U;
	sad_count = (eld[5] >> 4) & 0x0fU;
	for (i = 0; i < sad_count; i++) {
		u32 off = 20U + mnl + i * 3U;

		if (off + 2U >= len)
			break;
		if (eld[off] == 0U)
			continue;
		rate_mask |= eld[off + 1U] & 0x7fU;
	}
	for (i = 7U; i >= 1U; i--) {
		if (rate_mask & (1U << (i - 1U)))
			return (u8)i;
	}
	return 3U;
}

static void nv_rs_fill_commit_audio_eld_from_raw(
	const u8 raw[NV_RS_KMS_ELD_MAX_BYTES],
	bool has_audio,
	const struct nv_rs_kms_connector_info *conn_info,
	struct nv_rs_kms_head_commit *commit)
{
	u32 ver, baseline_len, copy_len;

	if (conn_info->internal ||
	    (conn_info->type != NV_RS_KMS_CONN_HDMI &&
	     conn_info->type != NV_RS_KMS_CONN_DP) ||
	    !has_audio)
		return;

	ver = (raw[0] >> 3) & 0x1fU;
	baseline_len = 4U + (u32)raw[2] * 4U;
	if ((ver != 2U && ver != 31U) || baseline_len < 20U)
		return;

	copy_len = min_t(u32, baseline_len, NV_RS_KMS_ELD_MAX_BYTES);
	memset(commit->audio_eld, 0, sizeof(commit->audio_eld));
	memcpy(commit->audio_eld, raw, copy_len);

	/* Stock nvkms-hdmi.c:FillELDBuffer sets Conn_Type (bits [3:2]) and
	 * Port_ID bytes 8..11 = displayId LE for HDA pin/device correlation. */
	commit->audio_eld[5] = (commit->audio_eld[5] & ~0x0cU) |
		((conn_info->type == NV_RS_KMS_CONN_DP) ? (1U << 2) : 0U);
	commit->audio_eld[8]  = (u8)(commit->dpy_id & 0xffU);
	commit->audio_eld[9]  = (u8)((commit->dpy_id >> 8) & 0xffU);
	commit->audio_eld[10] = (u8)((commit->dpy_id >> 16) & 0xffU);
	commit->audio_eld[11] = (u8)((commit->dpy_id >> 24) & 0xffU);
	commit->audio_eld[12] = 0;
	commit->audio_eld[13] = 0;
	commit->audio_eld[14] = 0;
	commit->audio_eld[15] = 0;

	commit->audio_eld_len = NV_RS_KMS_ELD_MAX_BYTES;
	commit->audio_max_freq = nv_rs_eld_max_freq_code(commit->audio_eld, copy_len);
}

static void nv_rs_conn_record_probed_eld(struct nv_rs_drm_connector *nv_conn,
					 u32 dpy_id)
{
	struct drm_connector *conn = &nv_conn->base;
	struct nv_rs_conn_eld_state snap;
	unsigned long flags;

	memset(&snap, 0, sizeof(snap));
	snap.valid = true;
	snap.dpy_id = dpy_id;
#ifdef NV_RS_HAVE_DRM_DISPLAY_INFO_HAS_AUDIO
	snap.has_audio = conn->display_info.has_audio;
#else
	snap.has_audio = nv_conn->edid_has_audio;
#endif
	if (snap.has_audio) {
#ifdef NV_RS_HAVE_DRM_CONN_ELD_MUTEX
		mutex_lock(&conn->eld_mutex);
#endif
		memcpy(snap.raw, conn->eld, sizeof(snap.raw));
#ifdef NV_RS_HAVE_DRM_CONN_ELD_MUTEX
		mutex_unlock(&conn->eld_mutex);
#endif
	}

	spin_lock_irqsave(&nv_conn->route_lock, flags);
	snap.seq = ++nv_conn->eld_seq;
	if (dpy_id == nv_conn->info.dpy_id) {
		nv_conn->route_eld = snap;
		if (nv_conn->pending_eld.dpy_id == dpy_id)
			nv_conn->pending_eld.valid = false;
	} else {
		nv_conn->pending_eld = snap;
	}
	spin_unlock_irqrestore(&nv_conn->route_lock, flags);
}

static void nv_rs_conn_apply_route_and_fill_commit(
	struct nv_rs_drm_connector *nv_conn,
	const struct nv_rs_kms_connector_info *snapshot,
	const struct nv_rs_conn_eld_state *eld_snapshot,
	bool promote,
	struct nv_rs_kms_head_commit *commit)
{
	struct nv_rs_kms_connector_info conn_info;
	struct nv_rs_conn_eld_state eld;
	unsigned long route_flags;

	memset(&eld, 0, sizeof(eld));
	if (snapshot) {
		conn_info = *snapshot;
		if (eld_snapshot && eld_snapshot->valid &&
		    eld_snapshot->dpy_id == conn_info.dpy_id)
			eld = *eld_snapshot;
		if (promote) {
			spin_lock_irqsave(&nv_conn->route_lock, route_flags);
			{
				struct nv_rs_kms_connector_info prev = nv_conn->info;
				bool clear_pending = nv_conn->has_pending_route &&
					nv_conn->pending_info.dpy_id == conn_info.dpy_id;
				bool keep_prev_pending = !nv_conn->has_pending_route &&
					prev.dpy_id != conn_info.dpy_id;

				struct nv_rs_conn_eld_state new_route_eld = eld;

				if (prev.dpy_id != conn_info.dpy_id) {
					if (nv_conn->pending_eld.dpy_id == conn_info.dpy_id)
						nv_rs_conn_apply_eld_candidate(
							&nv_conn->pending_eld,
							conn_info.dpy_id,
							&new_route_eld);
				} else if (nv_conn->route_eld.dpy_id == conn_info.dpy_id) {
					nv_rs_conn_apply_eld_candidate(
						&nv_conn->route_eld,
						conn_info.dpy_id,
						&new_route_eld);
				}

				nv_conn->info = conn_info;
				nv_conn->info.connected = prev.connected;
				if (clear_pending) {
					nv_conn->has_pending_route = false;
				} else if (keep_prev_pending) {
					/* Forced detect reverted to the prior sibling after
					 * atomic_check validated conn_info; keep that newer
					 * sibling and its probed ELD pending. */
					nv_conn->pending_info = prev;
					nv_conn->has_pending_route = true;
					if (nv_conn->route_eld.valid &&
					    nv_conn->route_eld.dpy_id == prev.dpy_id)
						nv_conn->pending_eld = nv_conn->route_eld;
				}
				nv_conn->route_eld = new_route_eld;
				if (nv_conn->pending_eld.dpy_id == conn_info.dpy_id)
					nv_conn->pending_eld.valid = false;
			}
			spin_unlock_irqrestore(&nv_conn->route_lock, route_flags);
		}
	} else {
		spin_lock_irqsave(&nv_conn->route_lock, route_flags);
		if (promote && nv_conn->has_pending_route) {
			u8 connected = nv_conn->info.connected;

			nv_conn->info = nv_conn->pending_info;
			nv_conn->info.connected = connected;
			nv_conn->has_pending_route = false;
			if (nv_conn->pending_eld.valid &&
			    nv_conn->pending_eld.dpy_id == nv_conn->info.dpy_id) {
				nv_conn->route_eld = nv_conn->pending_eld;
				nv_conn->pending_eld.valid = false;
			} else if (nv_conn->route_eld.dpy_id != nv_conn->info.dpy_id) {
				nv_conn->route_eld.valid = false;
			}
		}
		conn_info = nv_conn->info;
		if (nv_conn->route_eld.valid &&
		    nv_conn->route_eld.dpy_id == conn_info.dpy_id)
			eld = nv_conn->route_eld;
		spin_unlock_irqrestore(&nv_conn->route_lock, route_flags);
	}

	commit->dpy_id = conn_info.dpy_id;
	commit->connector_type = conn_info.type;
	commit->sor_index = conn_info.sor_index;
	if (eld.valid)
		nv_rs_fill_commit_audio_eld_from_raw(eld.raw, eld.has_audio,
						     &conn_info, commit);
}

static void nv_rs_crtc_atomic_flush_kms(struct drm_crtc *crtc,
					nv_rs_drm_atomic_state_t *state,
					struct nv_rs_kms_device *kms)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(crtc->dev);
	struct nv_rs_drm_crtc *nv_crtc = to_nv_crtc(crtc);
	struct drm_crtc_state *crtc_state = drm_atomic_get_new_crtc_state(state, crtc);
	struct nv_rs_kms_head_commit commit;
	unsigned long flags;

	int commit_rc = 0;

	if (kms && crtc_state && crtc_state->active) {
		struct drm_plane_state *ps = crtc->primary ? crtc->primary->state : NULL;
		struct drm_plane_state *cs = crtc->cursor ? crtc->cursor->state : NULL;
		u32 ci;

		memset(&commit, 0, sizeof(commit));
		commit.head = to_nv_crtc(crtc)->head;
		commit.enable = 1;
		commit.tearing = crtc_state->async_flip ? 1 : 0;

		/* Resolve active connector's dpy_id, signal type, and SOR index.
		 * Prefer the snapshot captured during atomic_check so nonblocking
		 * flushes always program the validated route. */
		{
			struct nv_rs_drm_crtc_state *nv_cs = to_nv_crtc_state(crtc_state);

			if (nv_cs->has_route_snapshot &&
			    nv_cs->route_conn_idx < nv_dev->num_connectors) {
				nv_rs_conn_apply_route_and_fill_commit(
					&nv_dev->connectors[nv_cs->route_conn_idx],
					&nv_cs->route_info,
					&nv_cs->route_eld,
					nv_cs->promote_pending_route,
					&commit);
			} else {
				for (ci = 0; ci < nv_dev->num_connectors; ci++) {
					struct nv_rs_drm_connector *nv_conn = &nv_dev->connectors[ci];

					if (nv_conn->base.state && nv_conn->base.state->crtc == crtc) {
						nv_rs_conn_apply_route_and_fill_commit(
							nv_conn, NULL, NULL,
							drm_atomic_crtc_needs_modeset(crtc_state),
							&commit);
						break;
					}
				}
			}
		}

		commit.mode.pixel_clock_khz = crtc_state->adjusted_mode.clock;
		commit.mode.hdisplay = crtc_state->adjusted_mode.hdisplay;
		commit.mode.hsync_start = crtc_state->adjusted_mode.hsync_start;
		commit.mode.hsync_end = crtc_state->adjusted_mode.hsync_end;
		commit.mode.htotal = crtc_state->adjusted_mode.htotal;
		commit.mode.vdisplay = crtc_state->adjusted_mode.vdisplay;
		commit.mode.vsync_start = crtc_state->adjusted_mode.vsync_start;
		commit.mode.vsync_end = crtc_state->adjusted_mode.vsync_end;
		commit.mode.vtotal = crtc_state->adjusted_mode.vtotal;
		commit.mode.flags = crtc_state->adjusted_mode.flags;
		if (ps && ps->fb) {
			struct nv_rs_drm_fb *nv_fb = to_nv_fb(ps->fb);

			commit.fb_width = ps->fb->width;
			commit.fb_height = ps->fb->height;
			commit.src_x = ps->src_x >> 16;
			commit.src_y = ps->src_y >> 16;
			commit.src_w = ps->src_w >> 16;
			commit.src_h = ps->src_h >> 16;
			commit.fb_pitch = ps->fb->pitches[0];
			commit.fb_format = ps->fb->format ? ps->fb->format->format : 0;
			commit.fb_modifier = nv_fb->has_modifier ?
					     ps->fb->modifier : NV_RS_DRM_MOD_INVALID;
			commit.fb_offset = ps->fb->offsets[0];
			if (nv_fb->nv_gem) {
				if (nv_fb->nv_gem->kind == NV_RS_GEM_DMABUF &&
				    nv_fb->nv_gem->import_sgt &&
				    nv_fb->nv_gem->import_sgt->nents == 1 &&
				    nv_fb->nv_gem->import_sgt->sgl)
					commit.primary_dma_addr =
						sg_dma_address(nv_fb->nv_gem->import_sgt->sgl);
				else if (nv_fb->nv_gem->kms_mem) {
					commit.primary_mem = nv_fb->nv_gem->kms_mem;
					if (!nv_fb->nv_gem->kms_mem->is_vidmem &&
					    nv_fb->nv_gem->fbdev_sgt &&
					    nv_fb->nv_gem->fbdev_sgt->sgl) {
						if (nv_dev->pdev)
							dma_sync_sgtable_for_device(
								&nv_dev->pdev->dev,
								nv_fb->nv_gem->fbdev_sgt,
								DMA_TO_DEVICE);
						commit.primary_dma_addr =
							sg_dma_address(nv_fb->nv_gem->fbdev_sgt->sgl);
					}
				}
			}
		}
		/* Serialize cursor-state capture + commit_head against concurrent
		 * async CursorImm moves on this CRTC so a primary-only flip never
		 * overwrites a newer cursor position with a stale snapshot. */
		mutex_lock(&nv_crtc->cursor_lock);
		if (cs && cs->fb && cs->visible) {
			struct nv_rs_drm_fb *cur_fb = to_nv_fb(cs->fb);

			commit.cursor_x = cs->crtc_x;
			commit.cursor_y = cs->crtc_y;
			commit.cursor_w = cs->crtc_w;
			commit.cursor_h = cs->crtc_h;
			if (cur_fb->nv_gem && cur_fb->nv_gem->kms_mem)
				commit.cursor_mem = cur_fb->nv_gem->kms_mem;
		}
		{
			int tries;

			for (tries = 0; tries < 3; tries++) {
				commit_rc = nv_kms.commit_head(kms, &commit);
				if (commit_rc != -EBUSY)
					break;
				usleep_range(1000, 2000);
			}
			/* Flip-done delivery is traced by drm:drm_vblank_event_delivered. */
			nv_rs_trace_kms_flip(commit_rc ? NV_RS_FLIP_FAIL : NV_RS_FLIP_COMMIT, commit.head,
					     commit.primary_mem ? commit.primary_mem->handle_id : 0,
					     crtc_state ? crtc_state->async_flip : 0, commit_rc);
			if (commit_rc == 0) {
				WRITE_ONCE(nv_crtc->hw_cursor_fb_id,
					   (commit.cursor_mem && cs && cs->fb) ?
					   cs->fb->base.id : 0);
			} else {
				/* Force subsequent cursor moves through a full commit
				 * until hardware programming succeeds again. */
				WRITE_ONCE(nv_crtc->hw_cursor_fb_id, 0);
				pr_warn_ratelimited("nvidia_rs_drm: head %u flip commit failed (%d)\n",
						    commit.head, commit_rc);
			}
		}
		mutex_unlock(&nv_crtc->cursor_lock);
	}

	if (crtc_state && crtc_state->event) {
		spin_lock_irqsave(&crtc->dev->event_lock, flags);
		if (crtc_state->async_flip && commit_rc == 0)
			drm_crtc_send_vblank_event(crtc, crtc_state->event);
		else if (drm_crtc_vblank_get(crtc) == 0)
			drm_crtc_arm_vblank_event(crtc, crtc_state->event);
		else
			drm_crtc_send_vblank_event(crtc, crtc_state->event);
		crtc_state->event = NULL;
		spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
	}
}

/* nv_rs_crtc_atomic_flush_kms() inside a section (nv_rs_kms_enter), which the GPU's removal waits for */
static void nv_rs_crtc_atomic_flush(struct drm_crtc *crtc,
				    nv_rs_drm_atomic_state_t *state)
{
	int idx;

	nv_rs_crtc_atomic_flush_kms(crtc, state, nv_rs_kms_enter(to_nv_drm_dev(crtc->dev), &idx));
	nv_rs_kms_exit(idx);
}

static const struct drm_crtc_helper_funcs nv_rs_crtc_helper_funcs = {
	.atomic_check   = nv_rs_crtc_atomic_check,
	.atomic_enable  = nv_rs_crtc_atomic_enable,
	.atomic_disable = nv_rs_crtc_atomic_disable,
	.atomic_flush   = nv_rs_crtc_atomic_flush,
};

#if defined(NV_RS_HAVE_DRM_ATOMIC_CREATE_STATE)
static struct drm_crtc_state *nv_rs_crtc_atomic_create_state(struct drm_crtc *crtc)
{
	struct nv_rs_drm_crtc_state *nv_cs = kzalloc(sizeof(*nv_cs), GFP_KERNEL);

	if (!nv_cs)
		return NULL;
	__drm_atomic_helper_crtc_state_init(&nv_cs->base, crtc);
	return &nv_cs->base;
}
#else
static void nv_rs_crtc_reset(struct drm_crtc *crtc)
{
	struct nv_rs_drm_crtc_state *nv_cs;

	if (crtc->state) {
		nv_cs = to_nv_crtc_state(crtc->state);
		__drm_atomic_helper_crtc_destroy_state(&nv_cs->base);
		kfree(nv_cs);
		crtc->state = NULL;
	}
	nv_cs = kzalloc(sizeof(*nv_cs), GFP_KERNEL);
	if (nv_cs)
		__drm_atomic_helper_crtc_reset(crtc, &nv_cs->base);
}
#endif

static struct drm_crtc_state *
nv_rs_crtc_atomic_duplicate_state(struct drm_crtc *crtc)
{
	struct nv_rs_drm_crtc_state *nv_cs;

	if (WARN_ON(!crtc->state))
		return NULL;
	nv_cs = kzalloc(sizeof(*nv_cs), GFP_KERNEL);
	if (!nv_cs)
		return NULL;
	__drm_atomic_helper_crtc_duplicate_state(crtc, &nv_cs->base);
	/* Carry the last checked route snapshot forward for plane-only commits. */
	nv_cs->has_route_snapshot = to_nv_crtc_state(crtc->state)->has_route_snapshot;
	nv_cs->route_conn_idx = to_nv_crtc_state(crtc->state)->route_conn_idx;
	nv_cs->route_info = to_nv_crtc_state(crtc->state)->route_info;
	nv_cs->route_eld = to_nv_crtc_state(crtc->state)->route_eld;
	return &nv_cs->base;
}

static void nv_rs_crtc_atomic_destroy_state(struct drm_crtc *crtc,
					    struct drm_crtc_state *state)
{
	(void)crtc;
	__drm_atomic_helper_crtc_destroy_state(state);
	kfree(to_nv_crtc_state(state));
}

static const struct drm_crtc_funcs nv_rs_crtc_funcs = {
	.set_config             = drm_atomic_helper_set_config,
	.page_flip              = drm_atomic_helper_page_flip,
	.destroy                = drm_crtc_cleanup,
#if defined(NV_RS_HAVE_DRM_ATOMIC_CREATE_STATE)
	.atomic_create_state    = nv_rs_crtc_atomic_create_state,
#else
	.reset                  = nv_rs_crtc_reset,
#endif
	.atomic_duplicate_state = nv_rs_crtc_atomic_duplicate_state,
	.atomic_destroy_state   = nv_rs_crtc_atomic_destroy_state,
	.enable_vblank          = nv_rs_crtc_enable_vblank,
	.disable_vblank         = nv_rs_crtc_disable_vblank,
};

/* ---- Encoders & Connectors ---- */

static const struct drm_encoder_funcs nv_rs_encoder_funcs = {
	.destroy = drm_encoder_cleanup,
};

#ifdef NV_RS_HAVE_DRM_EDID_READ_CUSTOM
struct nv_rs_edid_ctx {
	const u8 *buf;
	u32 len;
};

static int nv_rs_edid_read_block(void *context, u8 *buf, unsigned int block, size_t len)
{
	struct nv_rs_edid_ctx *ctx = context;
	size_t off = (size_t)block * 128;

	if (off + len > ctx->len)
		return -ENODATA;
	memcpy(buf, ctx->buf + off, len);
	return 0;
}
#endif

static int nv_rs_conn_get_modes_kms(struct drm_connector *connector,
				    struct nv_rs_kms_device *kms)
{
	struct nv_rs_drm_connector *nv_conn = to_nv_conn(connector);
	struct nv_rs_kms_connector_info route_info;
	u8 *edid_buf;
	u32 edid_len = 0;
	int count = 0;

	nv_rs_conn_get_route_info(nv_conn, true, &route_info);
	edid_buf = kzalloc(NV_RS_KMS_EDID_MAX_BYTES, GFP_KERNEL);
	if (edid_buf && kms &&
	    nv_kms.get_edid(kms, route_info.dpy_id,
			    edid_buf, NV_RS_KMS_EDID_MAX_BYTES, &edid_len) == 0 &&
	    edid_len >= 128) {
#ifdef NV_RS_HAVE_DRM_EDID_READ_CUSTOM
		struct nv_rs_edid_ctx ctx = { .buf = edid_buf, .len = edid_len };
		const struct drm_edid *drm_edid =
			drm_edid_read_custom(connector, nv_rs_edid_read_block, &ctx);

		drm_edid_connector_update(connector, drm_edid);
		if (drm_edid) {
			count = drm_edid_connector_add_modes(connector);
			drm_edid_free(drm_edid);
		}
#ifndef NV_RS_HAVE_DRM_DISPLAY_INFO_HAS_AUDIO
		nv_conn->edid_has_audio = drm_edid &&
			edid_len >= (1U + (u32)edid_buf[0x7e]) * 128U &&
			drm_detect_monitor_audio((const struct edid *)edid_buf);
#endif
#else
		drm_connector_update_edid_property(connector, (const struct edid *)edid_buf);
		count = drm_add_edid_modes(connector, (struct edid *)edid_buf);
#ifndef NV_RS_HAVE_DRM_DISPLAY_INFO_HAS_AUDIO
		nv_conn->edid_has_audio =
			edid_len >= (1U + (u32)edid_buf[0x7e]) * 128U &&
			drm_detect_monitor_audio((const struct edid *)edid_buf);
#endif
#endif
	} else {
		/* A connected output may have lost its EDID since the previous probe. */
#ifdef NV_RS_HAVE_DRM_EDID_READ_CUSTOM
		drm_edid_connector_update(connector, NULL);
#else
		drm_connector_update_edid_property(connector, NULL);
#endif
#ifndef NV_RS_HAVE_DRM_DISPLAY_INFO_HAS_AUDIO
		nv_conn->edid_has_audio = false;
#endif
	}
	kfree(edid_buf);
	nv_rs_conn_record_probed_eld(nv_conn, route_info.dpy_id);

	if (count == 0) {
		count = drm_add_modes_noedid(connector, 1920, 1080);
		drm_set_preferred_mode(connector, 1920, 1080);
	}
	return count;
}

/* nv_rs_conn_get_modes_kms() inside a section (nv_rs_kms_enter), which the GPU's removal waits for */
static int nv_rs_conn_get_modes(struct drm_connector *connector)
{
	int ret;
	int idx;

	ret = nv_rs_conn_get_modes_kms(connector, nv_rs_kms_enter(to_nv_drm_dev(connector->dev), &idx));
	nv_rs_kms_exit(idx);
	return ret;
}

static bool nv_rs_kms_or_is_dp(const struct nv_rs_kms_connector_info *c)
{
	return c->or_type == NV_RS_KMS_OR_TYPE_SOR &&
	       (c->or_protocol == NV_RS_KMS_SOR_PROTO_DP_A ||
		c->or_protocol == NV_RS_KMS_SOR_PROTO_DP_B);
}

static bool nv_rs_kms_or_is_tmds(const struct nv_rs_kms_connector_info *c)
{
	return c->or_type == NV_RS_KMS_OR_TYPE_SOR &&
	       (c->or_protocol == NV_RS_KMS_SOR_PROTO_SINGLE_TMDS_A ||
		c->or_protocol == NV_RS_KMS_SOR_PROTO_SINGLE_TMDS_B ||
		c->or_protocol == NV_RS_KMS_SOR_PROTO_DUAL_TMDS);
}

static bool nv_rs_dpp_partner_pair(const struct nv_rs_kms_connector_info *a,
				   const struct nv_rs_kms_connector_info *b)
{
	if (a->type != NV_RS_KMS_CONN_DP || b->type != NV_RS_KMS_CONN_DP)
		return false;
	if (!a->dpy_id || !b->dpy_id || a->dpy_id == b->dpy_id)
		return false;
	if (!(a->ddc_partners & b->dpy_id) || !(b->ddc_partners & a->dpy_id))
		return false;
	if (a->physical_index == U32_MAX || a->physical_index != b->physical_index)
		return false;
	if (a->physical_location != b->physical_location)
		return false;
	if (a->possible_heads && b->possible_heads &&
	    !(a->possible_heads & b->possible_heads))
		return false;
	if (a->or_type != 0U || b->or_type != 0U)
		return (nv_rs_kms_or_is_dp(a) && nv_rs_kms_or_is_tmds(b)) ||
		       (nv_rs_kms_or_is_tmds(a) && nv_rs_kms_or_is_dp(b));
	return true;
}

static int nv_rs_find_dpp_partner(const struct nv_rs_kms_connector_info *conns,
				  u32 count, u32 idx)
{
	u32 j;
	int found = -1;

	for (j = 0; j < count; j++) {
		if (j == idx || !nv_rs_dpp_partner_pair(&conns[idx], &conns[j]))
			continue;
		if (found >= 0)
			return -1; /* Ambiguous partner set; leave ungrouped. */
		found = (int)j;
	}
	return found;
}

static enum drm_connector_status nv_rs_conn_detect_kms(struct drm_connector *connector,
						       bool force,
						       struct nv_rs_kms_device *kms)
{
	struct nv_rs_drm_connector *nv_conn = to_nv_conn(connector);
	unsigned long flags;
	bool connected;

	if (force && kms) {
		struct nv_rs_kms_connector_info *conns;
		u32 count = 0, i;
		u32 primary_dpy = nv_conn->primary_dpy_id;

		if (!primary_dpy) {
			spin_lock_irqsave(&nv_conn->route_lock, flags);
			primary_dpy = nv_conn->info.dpy_id;
			spin_unlock_irqrestore(&nv_conn->route_lock, flags);
		}
		conns = kcalloc(NV_RS_KMS_MAX_CONNECTORS, sizeof(*conns), GFP_KERNEL);
		if (conns) {
			if (nv_kms.query_connectors(kms, conns,
						    NV_RS_KMS_MAX_CONNECTORS, &count) == 0) {
				const struct nv_rs_kms_connector_info *prim = NULL;
				const struct nv_rs_kms_connector_info *alt = NULL;
				const struct nv_rs_kms_connector_info *chosen;

				for (i = 0; i < count; i++) {
					if (conns[i].dpy_id == primary_dpy)
						prim = &conns[i];
					else if (nv_conn->partner_dpy_id &&
						 conns[i].dpy_id == nv_conn->partner_dpy_id)
						alt = &conns[i];
				}
				if (prim && !prim->connected && alt && alt->connected)
					chosen = alt;
				else if (prim)
					chosen = prim;
				else
					chosen = alt;

				spin_lock_irqsave(&nv_conn->route_lock, flags);
				if (chosen) {
					if (chosen->dpy_id == nv_conn->info.dpy_id) {
						nv_conn->info = *chosen;
						nv_conn->has_pending_route = false;
						nv_conn->pending_eld.valid = false;
					} else {
						/* Preserve the programmed scanout route until
						 * an atomic modeset switches siblings. */
						nv_conn->info.connected = chosen->connected;
						nv_conn->pending_info = *chosen;
						nv_conn->has_pending_route = true;
						if (nv_conn->pending_eld.dpy_id != chosen->dpy_id)
							nv_conn->pending_eld.valid = false;
					}
				/* A full snapshot may have more displays than fit in conns. */
				} else if (count < NV_RS_KMS_MAX_CONNECTORS) {
					nv_conn->info.connected = 0;
					nv_conn->has_pending_route = false;
					nv_conn->pending_eld.valid = false;
				}
				spin_unlock_irqrestore(&nv_conn->route_lock, flags);
			}
			kfree(conns);
		}
	}
	spin_lock_irqsave(&nv_conn->route_lock, flags);
	connected = nv_conn->info.connected != 0;
	spin_unlock_irqrestore(&nv_conn->route_lock, flags);
	return connected ? connector_status_connected
			 : connector_status_disconnected;
}

/* nv_rs_conn_detect_kms() inside a section (nv_rs_kms_enter), which the GPU's removal waits for */
static enum drm_connector_status nv_rs_conn_detect(struct drm_connector *connector,
						   bool force)
{
	enum drm_connector_status ret;
	int idx;

	ret = nv_rs_conn_detect_kms(connector, force, nv_rs_kms_enter(to_nv_drm_dev(connector->dev), &idx));
	nv_rs_kms_exit(idx);
	return ret;
}

#ifdef NV_RS_HAVE_DRM_CONN_MODE_VALID_CONST
typedef const struct drm_display_mode nv_rs_drm_mode_valid_t;
#elif !defined(NV_RS_KBUILD_PROBED)
#if LINUX_VERSION_CODE >= KERNEL_VERSION(6, 15, 0)
typedef const struct drm_display_mode nv_rs_drm_mode_valid_t;
#else
typedef struct drm_display_mode nv_rs_drm_mode_valid_t;
#endif
#else
typedef struct drm_display_mode nv_rs_drm_mode_valid_t;
#endif

static enum drm_mode_status nv_rs_conn_mode_valid_kms(
	struct drm_connector *connector,
	nv_rs_drm_mode_valid_t *mode,
	struct nv_rs_kms_device *kms)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(connector->dev);
	struct nv_rs_drm_connector *nv_conn = to_nv_conn(connector);

	if (!mode || mode->clock <= 0)
		return MODE_CLOCK_LOW;
	if (nv_rs_drm_pclk_exceeds_31bit_limit(nv_dev, mode->clock))
		return MODE_CLOCK_HIGH;
	if (kms && nv_kms.validate_mode) {
		struct nv_rs_kms_mode_timings tm;
		struct nv_rs_kms_connector_info route_info;

		nv_rs_drm_mode_to_kms_timings(mode, &tm);
		nv_rs_conn_get_route_info(nv_conn, true, &route_info);
		if (nv_kms.validate_mode(kms, route_info.dpy_id,
					 route_info.type, route_info.sor_index,
					 &tm, 0U) != 0)
			return MODE_CLOCK_HIGH;
	}
	return MODE_OK;
}

/* nv_rs_conn_mode_valid_kms() inside a section (nv_rs_kms_enter), which the GPU's removal waits for */
static enum drm_mode_status nv_rs_conn_mode_valid(
	struct drm_connector *connector,
	nv_rs_drm_mode_valid_t *mode)
{
	enum drm_mode_status ret;
	int idx;

	ret = nv_rs_conn_mode_valid_kms(connector, mode, nv_rs_kms_enter(to_nv_drm_dev(connector->dev), &idx));
	nv_rs_kms_exit(idx);
	return ret;
}

static const struct drm_connector_helper_funcs nv_rs_conn_helper_funcs = {
	.get_modes  = nv_rs_conn_get_modes,
	.mode_valid = nv_rs_conn_mode_valid,
};

static const struct drm_connector_funcs nv_rs_conn_funcs = {
	.detect                 = nv_rs_conn_detect,
	.fill_modes             = drm_helper_probe_single_connector_modes,
	.destroy                = drm_connector_cleanup,
	.reset                  = drm_atomic_helper_connector_reset,
	.atomic_duplicate_state = drm_atomic_helper_connector_duplicate_state,
	.atomic_destroy_state   = drm_atomic_helper_connector_destroy_state,
};

static int nv_rs_drm_connector_type(u32 kms_type)
{
	switch (kms_type) {
	case NV_RS_KMS_CONN_DP:
		return DRM_MODE_CONNECTOR_DisplayPort;
	case NV_RS_KMS_CONN_HDMI:
		return DRM_MODE_CONNECTOR_HDMIA;
	case NV_RS_KMS_CONN_EDP:
		return DRM_MODE_CONNECTOR_eDP;
	case NV_RS_KMS_CONN_DVI:
		return DRM_MODE_CONNECTOR_DVID;
	case NV_RS_KMS_CONN_VGA:
		return DRM_MODE_CONNECTOR_VGA;
	default:
		return DRM_MODE_CONNECTOR_DisplayPort;
	}
}

/* Wait on flip_done rather than vblanks so async tearing flips retire old
 * framebuffers as soon as the immediate flip event fires, while synchronous
 * flips still wait for their armed vblank event. Keep enables before planes
 * (matching drm_atomic_helper_commit_tail_rpm) so vblank_on runs before flush. */
static void nv_rs_atomic_commit_tail(nv_rs_drm_atomic_state_t *old_state)
{
	struct drm_device *dev = old_state->dev;

	drm_atomic_helper_commit_modeset_disables(dev, old_state);
	drm_atomic_helper_commit_modeset_enables(dev, old_state);
	drm_atomic_helper_commit_planes(dev, old_state,
					DRM_PLANE_COMMIT_ACTIVE_ONLY);
	drm_atomic_helper_fake_vblank(old_state);
	drm_atomic_helper_commit_hw_done(old_state);
	drm_atomic_helper_wait_for_flip_done(dev, old_state);
	drm_atomic_helper_cleanup_planes(dev, old_state);
}

static const struct drm_mode_config_helper_funcs nv_rs_mode_config_helper_funcs = {
	.atomic_commit_tail = nv_rs_atomic_commit_tail,
};

static int nv_rs_setup_kms_objects(struct nv_rs_drm_device *nv_dev)
{
	struct drm_device *dev = nv_dev->dev;
	struct nv_rs_kms_connector_info *conns;
	u32 i, conn_count = 0, order, boot, dpy, sides;
	int ret;

	drm_mode_config_init(dev);
	nv_dev->mode_config_inited = true;
	dev->mode_config.min_width = 1;
	dev->mode_config.min_height = 1;
	dev->mode_config.max_width = 16384;
	dev->mode_config.max_height = 16384;
	dev->mode_config.cursor_width = 256;
	dev->mode_config.cursor_height = 256;
	dev->mode_config.preferred_depth = 24;
	/* As stock (580.178.04 nvidia-drm-drv.c:384): reads from a dumb buffer's BAR1 mapping are slow. */
	dev->mode_config.prefer_shadow = 1;
	dev->mode_config.async_page_flip = true;
#if LINUX_VERSION_CODE < KERNEL_VERSION(5, 18, 0) && !NV_RS_RHEL_RELEASE_GE(9, 8)
	dev->mode_config.allow_fb_modifiers = true;
#endif
	dev->mode_config.funcs = &nv_rs_mode_config_funcs;
	dev->mode_config.helper_private = &nv_rs_mode_config_helper_funcs;

	nv_rs_fill_modifiers(nv_dev);

	nv_dev->num_heads = nv_dev->caps.max_heads;
	if (nv_dev->num_heads == 0 || nv_dev->num_heads > NV_RS_KMS_MAX_HEADS)
		nv_dev->num_heads = 1;

	/* The atomic helpers flush CRTCs in DRM index order. Register the
	 * firmware head first, keeping the hardware arrays indexed by head. */
	nv_rs_kms_boot_route(nv_dev->kms_dev, &boot, &dpy, &sides);
	if (boot >= nv_dev->num_heads)
		boot = 0;
	for (order = 0; order < nv_dev->num_heads; order++) {
		u32 crtc_mask = BIT(order);

		i = !order ? boot : (order <= boot ? order - 1U : order);

		ret = drm_universal_plane_init(dev, &nv_dev->primary_planes[i],
					       crtc_mask, &nv_rs_plane_funcs,
					       nv_rs_primary_formats,
					       ARRAY_SIZE(nv_rs_primary_formats),
					       nv_dev->modifiers,
					       DRM_PLANE_TYPE_PRIMARY, NULL);
		if (ret)
			goto err_cleanup;
		drm_plane_helper_add(&nv_dev->primary_planes[i],
				     &nv_rs_plane_helper_funcs);
#ifdef DRM_MODE_BLEND_PREMULTI
		drm_plane_create_blend_mode_property(&nv_dev->primary_planes[i],
						     BIT(DRM_MODE_BLEND_PREMULTI));
#endif

		ret = drm_universal_plane_init(dev, &nv_dev->cursor_planes[i],
					       crtc_mask, &nv_rs_plane_funcs,
					       nv_rs_cursor_formats,
					       ARRAY_SIZE(nv_rs_cursor_formats),
					       NULL, DRM_PLANE_TYPE_CURSOR, NULL);
		if (ret)
			goto err_cleanup;
		drm_plane_helper_add(&nv_dev->cursor_planes[i],
				     &nv_rs_cursor_plane_helper_funcs);
#ifdef DRM_MODE_BLEND_PREMULTI
		drm_plane_create_blend_mode_property(&nv_dev->cursor_planes[i],
						     BIT(DRM_MODE_BLEND_PREMULTI));
#endif

		nv_dev->crtcs[i].head = i;
		mutex_init(&nv_dev->crtcs[i].cursor_lock);
		ret = drm_crtc_init_with_planes(dev, &nv_dev->crtcs[i].base,
						&nv_dev->primary_planes[i],
						&nv_dev->cursor_planes[i],
						&nv_rs_crtc_funcs, NULL);
		if (ret)
			goto err_cleanup;
		drm_crtc_helper_add(&nv_dev->crtcs[i].base, &nv_rs_crtc_helper_funcs);
	}

	ret = drm_vblank_init(dev, nv_dev->num_heads);
	if (ret)
		goto err_cleanup;

	conns = kcalloc(NV_RS_KMS_MAX_CONNECTORS, sizeof(*conns), GFP_KERNEL);
	if (!conns) {
		ret = -ENOMEM;
		goto err_cleanup;
	}
	if (nv_dev->kms_dev) {
		u32 attempt;

		ret = -EIO;
		for (attempt = 0; attempt < 3; attempt++) {
			ret = nv_kms.query_connectors(nv_dev->kms_dev, conns,
						      NV_RS_KMS_MAX_CONNECTORS, &conn_count);
			if (ret == 0)
				break;
			usleep_range(5000, 10000);
		}
		if (ret) {
			kfree(conns);
			goto err_cleanup;
		}
	}
	if (conn_count > NV_RS_KMS_MAX_CONNECTORS)
		conn_count = NV_RS_KMS_MAX_CONNECTORS;

	{
		bool consumed[NV_RS_KMS_MAX_CONNECTORS] = {};
		u32 out_idx = 0;

		for (i = 0; i < conn_count; i++) {
			struct nv_rs_drm_connector *nv_conn;
			const struct nv_rs_kms_connector_info *prim = &conns[i];
			const struct nv_rs_kms_connector_info *alt = NULL;
			const struct nv_rs_kms_connector_info *active;
			int partner, enc_type;

			if (consumed[i])
				continue;
			partner = nv_rs_find_dpp_partner(conns, conn_count, i);
			if (partner >= 0 && !consumed[partner]) {
				u32 p_idx = (u32)partner;

				/* Ensure the reverse lookup is also unique. */
				if (nv_rs_find_dpp_partner(conns, conn_count, p_idx) == (int)i) {
					consumed[p_idx] = true;
					if (nv_rs_kms_or_is_dp(&conns[p_idx]) &&
					    !nv_rs_kms_or_is_dp(&conns[i])) {
						prim = &conns[p_idx];
						alt = &conns[i];
					} else {
						prim = &conns[i];
						alt = &conns[p_idx];
					}
				}
			}
			active = (!prim->connected && alt && alt->connected) ? alt : prim;
			nv_conn = &nv_dev->connectors[out_idx];
			enc_type = (active->type == NV_RS_KMS_CONN_VGA)
					   ? DRM_MODE_ENCODER_DAC
					   : DRM_MODE_ENCODER_TMDS;

			spin_lock_init(&nv_conn->route_lock);
			nv_conn->primary_dpy_id = prim->dpy_id;
			nv_conn->partner_dpy_id = alt ? alt->dpy_id : 0U;
			nv_conn->info = *active;
			{
				u32 heads_mask = active->possible_heads;

				if (alt) {
					if (prim->possible_heads && alt->possible_heads)
						heads_mask = prim->possible_heads & alt->possible_heads;
					else
						heads_mask = prim->possible_heads | alt->possible_heads;
				}
				nv_conn->encoder.possible_crtcs = 0;
				for (order = 0; order < nv_dev->num_heads; order++)
					if (!heads_mask || (heads_mask & BIT(order)))
						nv_conn->encoder.possible_crtcs |=
							drm_crtc_mask(&nv_dev->crtcs[order].base);
			}
			ret = drm_encoder_init(dev, &nv_conn->encoder,
					       &nv_rs_encoder_funcs, enc_type, NULL);
			if (ret) {
				kfree(conns);
				goto err_cleanup;
			}

			ret = drm_connector_init(dev, &nv_conn->base, &nv_rs_conn_funcs,
						 nv_rs_drm_connector_type(active->type));
			if (ret) {
				kfree(conns);
				goto err_cleanup;
			}
			drm_connector_helper_add(&nv_conn->base, &nv_rs_conn_helper_funcs);
			nv_conn->base.polled = DRM_CONNECTOR_POLL_HPD;
			nv_conn->base.status = active->connected
						       ? connector_status_connected
						       : connector_status_disconnected;
			drm_connector_attach_encoder(&nv_conn->base, &nv_conn->encoder);
			out_idx++;
		}
		nv_dev->num_connectors = out_idx;
	}
	kfree(conns);

	drm_mode_config_reset(dev);
	/* drm_mode_config_reset() drops a failed state allocation (.reset and, from 7.4, .atomic_create_state), and
	 * an object without state oopses at its first atomic check (a connector's at its first duplicate). Stock
	 * nvidia-drm allocates the initial plane and CRTC state when it creates them and fails the init on -ENOMEM
	 * (nvidia-drm-crtc.c); fail it here instead, for the connectors too, before they are probed. */
	{
		struct drm_plane *plane;
		struct drm_crtc *crtc;

		for (i = 0; i < nv_dev->num_connectors; i++) {
			if (!nv_dev->connectors[i].base.state) {
				ret = -ENOMEM;
				goto err_cleanup;
			}
		}

		drm_for_each_plane(plane, dev) {
			if (!plane->state) {
				ret = -ENOMEM;
				goto err_cleanup;
			}
		}
		drm_for_each_crtc(crtc, dev) {
			if (!crtc->state) {
				ret = -ENOMEM;
				goto err_cleanup;
			}
		}
	}
	mutex_lock(&dev->mode_config.mutex);
	for (i = 0; i < nv_dev->num_connectors; i++) {
		(void)drm_helper_probe_single_connector_modes(
			&nv_dev->connectors[i].base,
			dev->mode_config.max_width,
			dev->mode_config.max_height);
	}
	mutex_unlock(&dev->mode_config.mutex);
	drm_kms_helper_poll_init(dev);
	return 0;

err_cleanup:
	drm_mode_config_cleanup(dev);
	nv_dev->mode_config_inited = false;
	return ret;
}

/* =========================================================================
 * DRM File Open/Close & Driver Struct
 * ========================================================================= */

static int nv_rs_drm_open(struct drm_device *dev, struct drm_file *file_priv)
{
	struct nv_rs_drm_file_priv *fp;

	(void)dev;
	fp = kzalloc(sizeof(*fp), GFP_KERNEL);
	if (!fp)
		return -ENOMEM;
	fp->unique_id = (u64)atomic64_inc_return(&nv_rs_drm_file_id_gen);
	file_priv->driver_priv = fp;
	return 0;
}

static void nv_rs_drm_postclose(struct drm_device *dev, struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	u64 issuer_id = nv_rs_drm_issuer_id(file_priv);

	if (nv_dev) {
		mutex_lock(&nv_dev->master_lock);
		if (nv_dev->active_master_file == file_priv) {
			nv_dev->active_master_file = NULL;
			nv_dev->active_master_filp = NULL;
			nv_rs_drm_clear_master_locked(nv_dev);
		}
		mutex_unlock(&nv_dev->master_lock);
	}
	if (issuer_id && nv_kms.release_issuer_permissions)
		nv_kms.release_issuer_permissions(issuer_id);
	kfree(file_priv->driver_priv);
	file_priv->driver_priv = NULL;
}

static void nv_rs_drm_master_set(struct drm_device *dev,
				 struct drm_file *file_priv,
				 bool from_open)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);

	if (!nv_dev)
		return;
	mutex_lock(&nv_dev->master_lock);
	if (nv_dev->active_master_file != file_priv) {
		nv_dev->active_master_file = file_priv;
		/* During initial open (from_open=true), drm_open_helper() has not yet
		 * assigned file_priv->filp; defer capture until the first post-open
		 * commit under master_lock. */
		nv_dev->active_master_filp =
			(!from_open && file_priv) ? READ_ONCE(file_priv->filp) : NULL;
		nv_rs_drm_clear_master_locked(nv_dev);
	} else if (!from_open && file_priv && !nv_dev->active_master_filp) {
		nv_dev->active_master_filp = READ_ONCE(file_priv->filp);
	}
	mutex_unlock(&nv_dev->master_lock);
}

static void nv_rs_drm_master_drop(struct drm_device *dev,
				  struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	int idx;

	if (!nv_dev)
		return;
	mutex_lock(&nv_dev->master_lock);
	if (nv_dev->active_master_file == file_priv ||
	    nv_dev->active_master_file == NULL) {
		nv_dev->active_master_file = NULL;
		nv_dev->active_master_filp = NULL;
		nv_rs_drm_clear_master_locked(nv_dev);
	}
	mutex_unlock(&nv_dev->master_lock);

	/* Without a console framebuffer nothing takes the outputs over, and they would show the last frame of the old
	 * master until the next one comes. Turn them off as stock does (nv_drm_master_drop). The commit takes
	 * master_lock, and must find no master to record. An unplug turns them off itself. */
	if (modeset && !fbdev && drm_dev_enter(dev, &idx)) {
		drm_atomic_helper_shutdown(dev);
		drm_dev_exit(idx);
	}
}

static void nv_rs_drm_release(struct drm_device *dev)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);

	if (!nv_dev)
		return;
	nv_rs_drm_clear_master(nv_dev);
	dev->dev_private = NULL;
	if (nv_dev->mode_config_inited) {
		drm_kms_helper_poll_fini(dev);
		drm_mode_config_cleanup(dev);
		nv_dev->mode_config_inited = false;
	}
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PLATFORM)
	if (nv_dev->plat_dev)
		platform_device_unregister(nv_dev->plat_dev);
#endif
	if (nv_dev->pdev)
		pci_dev_put(nv_dev->pdev);
	/* a device that never went through nv_rs_drm_detach_kms() (a registration that failed after its DRM
	 * device was allocated) still holds its KMS device here */
	if (nv_dev->kms_dev)
		nv_kms.close_device(nv_dev->kms_dev);
	kfree(nv_dev);
}

static struct drm_gem_object *nv_rs_gem_prime_import(struct drm_device *dev,
						     struct dma_buf *dma_buf)
{
	if (dma_buf->ops == &nv_rs_vidmem_dmabuf_ops) {
		struct drm_gem_object *obj = dma_buf->priv;

		if (obj && obj->dev == dev) {
			drm_gem_object_get(obj);
			return obj;
		}
	}
	return drm_gem_prime_import(dev, dma_buf);
}

DEFINE_DRM_GEM_FOPS(nv_rs_drm_fops);

static struct drm_driver nv_rs_drm_driver = {
	.driver_features           = DRIVER_GEM | DRIVER_RENDER |
				     DRIVER_SYNCOBJ | DRIVER_SYNCOBJ_TIMELINE,
	.open                      = nv_rs_drm_open,
	.postclose                 = nv_rs_drm_postclose,
	.master_set                = nv_rs_drm_master_set,
	.master_drop               = nv_rs_drm_master_drop,
	.release                   = nv_rs_drm_release,
	.fops                      = &nv_rs_drm_fops,
	.ioctls                    = nv_rs_drm_ioctls,
	.num_ioctls                = ARRAY_SIZE(nv_rs_drm_ioctls),
	.prime_handle_to_fd        = drm_gem_prime_handle_to_fd,
	.prime_fd_to_handle        = drm_gem_prime_fd_to_handle,
	.gem_prime_import          = nv_rs_gem_prime_import,
	.gem_prime_import_sg_table = nv_rs_gem_prime_import_sg_table,
	.dumb_create               = nv_rs_dumb_create,
	.name                      = "nvidia-drm",
	.desc                      = "nvdriver clean-room Rust standalone DRM/KMS/GEM/Syncobj driver",
#if defined(NV_RS_HAVE_DRM_DRIVER_DATE) || (!defined(NV_RS_KBUILD_PROBED) && LINUX_VERSION_CODE < KERNEL_VERSION(6, 14, 0))
	.date                      = "20261201",
#endif
	.major                     = 1,
	.minor                     = 0,
	.patchlevel                = 0,
#if defined(DRM_FBDEV_TTM_DRIVER_OPS)
	DRM_FBDEV_TTM_DRIVER_OPS,
#endif
};

/* =========================================================================
 * Multi-GPU Registration, Boot Aperture Handoff & KMS Callbacks
 * ========================================================================= */

static void nv_rs_drm_remove_conflicting_fb(struct pci_dev *pdev)
{
	if (!pdev)
		return;
#ifdef NV_RS_HAVE_LINUX_APERTURE_H
	aperture_remove_conflicting_pci_devices(pdev, nv_rs_drm_driver.name);
#elif defined(NV_RS_HAVE_DRM_APERTURE_H)
	drm_aperture_remove_conflicting_pci_framebuffers(pdev, &nv_rs_drm_driver);
#endif
}

static void nv_rs_drm_setup_fbdev(struct drm_device *dev)
{
	if (!modeset || !fbdev)
		return;
#if defined(NV_RS_HAVE_DRM_CLIENTS_CLIENT_SETUP_H) || defined(NV_RS_HAVE_DRM_CLIENT_SETUP_H)
	drm_client_setup(dev, NULL);
#elif defined(NV_RS_HAVE_DRM_FBDEV_TTM_H)
	drm_fbdev_ttm_setup(dev, 32);
#elif defined(NV_RS_HAVE_DRM_FBDEV_GENERIC_H)
	drm_fbdev_generic_setup(dev, 32);
#endif
}

/*
 * The KMS device ends with the GPU's removal, as stock nv_drm_remove() unloads its device at once (615.71.09
 * nvidia-drm-drv.c:2276-2285 -> nv_drm_dev_unload, :926-982 -> nvKms->freeDevice), not with the last DRM reference:
 * a client that still holds the DRM device must not keep the KMS device open, which would hold the modeset side's
 * removal (nv_rs_modeset_retire_gpu waits for its closes) and leave a session a reprobe at the same address could
 * find. Called after drm_dev_unplug() and the display shutdown: no section sees the device any more once the running
 * ones are waited for, every GEM object gives back its KMS memory, then the device is closed.
 *
 * No kernel BAR1 mapping of video memory can outlive this: nv_rs_gem_vmap() refuses one (#1525), and the removal
 * revokes the static BAR1 kernel mappings of the modeset side (kms_revoke_bar1). System memory that an exported
 * DMA-BUF's importer or a kernel vmap may still use is disowned instead of freed: it stays with the GEM object until
 * its final release, as stock keeps a GEM object's pages until then (nvidia-drm-gem-nvkms-memory.c:39-76).
 */
static void nv_rs_drm_detach_kms(struct nv_rs_drm_device *nv_dev)
{
	struct nv_rs_kms_device *kms = nv_dev->kms_dev;
	struct nv_rs_gem_object *nv_gem, *next;

	if (!kms)
		return;
	WRITE_ONCE(nv_dev->kms_dev, NULL);
	nv_rs_kms_synchronize();
	/* no ioctl arms another fence now; the armed ones give their RM waiters back before the client goes, those a last
	 * close of their context took off the list first included */
	nv_rs_cancel_device_semsurf_fences(nv_dev);
	wait_event(nv_dev->semsurf_cancels_wq, nv_rs_semsurf_cancels_idle(nv_dev));
	mutex_lock(&nv_dev->gem_lock);
	list_for_each_entry_safe(nv_gem, next, &nv_dev->gem_list, dev_link) {
		/* a CPU mapping of the KMS memory (BAR1 or its pages) goes before the memory; faulting it again
		 * finds no device and gets SIGBUS */
		if (nv_gem->kms_mem)
			nv_rs_gem_zap_mappings(&nv_gem->base);
		if (nv_gem->kms_mem && !nv_gem->kms_mem->is_vidmem && nv_gem->kms_mem->pages) {
			/* an exported DMA-BUF's importer or a kernel vmap may still use these pages: they stay with
			 * the object until its final release; the device-bound parts go now */
			nv_kms.disown_memory(kms, nv_gem->kms_mem);
			nv_gem->kms_disowned = true;
		} else {
			nv_rs_gem_release_kms(nv_gem, kms);
		}
		list_del_init(&nv_gem->dev_link);
		nv_gem->tracked = false;
	}
	mutex_unlock(&nv_dev->gem_lock);
	/* a GEM object freed meanwhile waited for this before it looked at its KMS memory */
	complete_all(&nv_dev->kms_detached);
	nv_kms.close_device(kms);
}

static void nv_rs_drm_unplug_locked(struct nv_rs_drm_device *found,
				    struct drm_device *dev)
{
	/* Keep nv_dev on nv_rs_drm_devices while unplug/shutdown run so
	 * nv_rs_drm_cb_vblank() keeps delivering vblanks to teardown commits. */
	if (dev) {
		drm_dev_unplug(dev);
		if (modeset)
			drm_atomic_helper_shutdown(dev);
		nv_rs_drm_detach_kms(found);
	}

	mutex_lock(&nv_rs_drm_list_lock);
	list_del_init(&found->link);
	mutex_unlock(&nv_rs_drm_list_lock);
}

static void nv_rs_drm_destroy_device(struct nv_rs_drm_device *nv_dev);

static int nv_rs_drm_register_gpu(u32 gpu_id, struct pci_dev *fallback_pdev)
{
	struct nv_rs_drm_device *nv_dev, *placeholder = NULL;
	struct drm_device *placeholder_dev = NULL;
	struct device *parent_dev = NULL;
	int ret;

	mutex_lock(&nv_rs_drm_reg_lock);
	if (nv_rs_drm_exiting) {
		mutex_unlock(&nv_rs_drm_reg_lock);
		return -ENODEV;
	}

	mutex_lock(&nv_rs_drm_list_lock);
	list_for_each_entry(nv_dev, &nv_rs_drm_devices, link) {
		if (nv_dev->gpu_id == gpu_id) {
			/* If nvidia_rs binds a real GPU after nvidia_rs_drm created a
			 * placeholder for it, unplug the placeholder and register the
			 * live display device in its place (#1674). */
			if (!fallback_pdev && nv_dev->is_placeholder && !nv_dev->removing) {
				nv_dev->removing = true;
				placeholder = nv_dev;
				if (nv_dev->dev) {
					drm_dev_get(nv_dev->dev);
					placeholder_dev = nv_dev->dev;
				}
				break;
			}
			mutex_unlock(&nv_rs_drm_list_lock);
			mutex_unlock(&nv_rs_drm_reg_lock);
			return 0;
		}
	}
	mutex_unlock(&nv_rs_drm_list_lock);

	if (placeholder) {
		nv_rs_drm_clear_master(placeholder);
		nv_rs_drm_unplug_locked(placeholder, placeholder_dev);
		if (placeholder_dev) {
			drm_dev_put(placeholder_dev); /* temporary ref */
			drm_dev_put(placeholder_dev); /* list ownership ref */
		} else {
			nv_rs_drm_destroy_device(placeholder);
		}
	}

	nv_dev = kzalloc(sizeof(*nv_dev), GFP_KERNEL);
	if (!nv_dev) {
		mutex_unlock(&nv_rs_drm_reg_lock);
		return -ENOMEM;
	}
	INIT_LIST_HEAD(&nv_dev->link);
	mutex_init(&nv_dev->gem_lock);
	INIT_LIST_HEAD(&nv_dev->gem_list);
	init_completion(&nv_dev->kms_detached);
	init_waitqueue_head(&nv_dev->semsurf_cancels_wq);
	mutex_init(&nv_dev->master_lock);
	atomic_set(&nv_dev->master_pid, 0);
	atomic64_set(&nv_dev->master_start_time, 0);

	nv_dev->gpu_id = gpu_id;
	ret = nv_kms.open_device(gpu_id, &nv_dev->kms_dev);
	if (ret) {
		/* Stock's render node does not depend on NVKMS: with modeset=0 nv_drm_dev_load() returns before it allocates
		 * the NVKMS device (580.178.04 nvidia-drm-drv.c:684). Any open error, -ENODEV included, can come from a GPU
		 * that is there, so ask. nv_rs_drm_reg_lock holds off nv_rs_drm_cb_gpu_remove(), and with it the end of a
		 * removal that starts now, until the device is on the list (stock divergence SD-3841). */
		if (modeset || nv_kms.query_bound_gpu(gpu_id, &nv_dev->caps))
			goto err_free;
		pr_warn("nvidia_rs_drm: no KMS device for gpu_id=0x%x (%d), registering its render node without one\n",
			gpu_id, ret);
		nv_dev->kms_dev = NULL;
		/* no KMS device to detach: the release of a GEM object must not wait for that */
		complete_all(&nv_dev->kms_detached);
	} else {
		ret = nv_kms.get_gpu_caps(nv_dev->kms_dev, &nv_dev->caps);
		if (ret)
			goto err_close_kms;
	}
	nv_dev->is_placeholder = (nv_dev->caps.os_device_ptr == 0);

	if (nv_dev->caps.os_device_ptr) {
		parent_dev = (struct device *)nv_dev->caps.os_device_ptr;
		if (parent_dev->bus == &pci_bus_type)
			nv_dev->pdev = pci_dev_get(to_pci_dev(parent_dev));
	} else if (fallback_pdev) {
		nv_dev->pdev = pci_dev_get(fallback_pdev);
		parent_dev = &nv_dev->pdev->dev;
	} else {
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PLATFORM)
		nv_dev->plat_dev = platform_device_register_simple("nvidia-rs-drm", -1, NULL, 0);
		if (IS_ERR(nv_dev->plat_dev)) {
			ret = PTR_ERR(nv_dev->plat_dev);
			nv_dev->plat_dev = NULL;
			goto err_close_kms;
		}
		parent_dev = &nv_dev->plat_dev->dev;
#else
		ret = -ENODEV;
		goto err_close_kms;
#endif
	}

	nv_dev->dev = drm_dev_alloc(&nv_rs_drm_driver, parent_dev);
	if (IS_ERR(nv_dev->dev)) {
		ret = PTR_ERR(nv_dev->dev);
		nv_dev->dev = NULL;
		goto err_parent;
	}
	nv_dev->dev->dev_private = nv_dev;

	if (modeset) {
		ret = nv_rs_setup_kms_objects(nv_dev);
		if (ret)
			goto err_drm_put;
		/* Hand off simpledrm/efifb/vesafb only after KMS setup succeeds and before
		 * drm_dev_register so failed KMS init leaves the firmware framebuffer intact.
		 * Without a connector there is nothing to show the console on instead
		 * (stock divergence SD-62). */
		if (nv_dev->pdev && nv_dev->caps.display_present && nv_dev->num_connectors)
			nv_rs_drm_remove_conflicting_fb(nv_dev->pdev);
	}

	ret = drm_dev_register(nv_dev->dev, 0);
	if (ret)
		goto err_drm_put;

	/* Publish nv_dev before fbdev setup so nv_rs_drm_cb_vblank() can deliver
	 * vblank events to CRTCs brought up by drm_client_setup(). Hold
	 * nv_rs_drm_reg_lock across fbdev setup so nv_rs_drm_cb_gpu_remove() cannot
	 * finish drm_dev_unplug() before fbdev registers its DRM client, and hold a
	 * temporary DRM device reference across setup and logging. */
	{
		struct drm_device *drm_dev = nv_dev->dev;
		u32 num_heads = nv_dev->num_heads;
		u32 num_conns = nv_dev->num_connectors;

		drm_dev_get(drm_dev);
		mutex_lock(&nv_rs_drm_list_lock);
		list_add_tail(&nv_dev->link, &nv_rs_drm_devices);
		mutex_unlock(&nv_rs_drm_list_lock);

		nv_rs_drm_setup_fbdev(drm_dev);

		pr_info("nvidia_rs_drm: registered DRM device (name=%s gpu_id=0x%x heads=%u conns=%u modeset=%u fbdev=%u)\n",
			nv_rs_drm_driver.name, gpu_id, num_heads,
			num_conns, modeset ? 1u : 0u, fbdev ? 1u : 0u);
		drm_dev_put(drm_dev);
	}
	mutex_unlock(&nv_rs_drm_reg_lock);
	return 0;

err_drm_put:
	/* nv_rs_drm_release() frees mode_config, plat_dev, pdev, kms_dev, and nv_dev. */
	drm_dev_put(nv_dev->dev);
	mutex_unlock(&nv_rs_drm_reg_lock);
	return ret;
err_parent:
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PLATFORM)
	if (nv_dev->plat_dev)
		platform_device_unregister(nv_dev->plat_dev);
#endif
	if (nv_dev->pdev)
		pci_dev_put(nv_dev->pdev);
err_close_kms:
	if (nv_dev->kms_dev)
		nv_kms.close_device(nv_dev->kms_dev);
err_free:
	kfree(nv_dev);
	mutex_unlock(&nv_rs_drm_reg_lock);
	return ret;
}

static void nv_rs_drm_destroy_device(struct nv_rs_drm_device *nv_dev)
{
	if (!nv_dev)
		return;
	nv_rs_drm_clear_master(nv_dev);
	if (nv_dev->dev) {
		drm_dev_unplug(nv_dev->dev);
		if (modeset)
			drm_atomic_helper_shutdown(nv_dev->dev);
		nv_rs_drm_detach_kms(nv_dev);
		/* Final cleanup of mode_config, pdev, plat_dev, and nv_dev
		 * runs in nv_rs_drm_release() once the last DRM reference is dropped. */
		drm_dev_put(nv_dev->dev);
		return;
	}
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PLATFORM)
	if (nv_dev->plat_dev)
		platform_device_unregister(nv_dev->plat_dev);
#endif
	if (nv_dev->pdev)
		pci_dev_put(nv_dev->pdev);
	if (nv_dev->kms_dev)
		nv_kms.close_device(nv_dev->kms_dev);
	kfree(nv_dev);
}

static void nv_rs_drm_cb_gpu_probe(u32 gpu_id)
{
	int ret = nv_rs_drm_register_gpu(gpu_id, NULL);

	if (ret && ret != -ENODEV)
		pr_warn("nvidia_rs_drm: failed to register probed gpu_id=0x%x: %d\n",
			gpu_id, ret);
}

static void nv_rs_drm_cb_gpu_remove(u32 gpu_id)
{
	struct nv_rs_drm_device *nv_dev, *found = NULL;
	struct drm_device *dev = NULL;

	/* Serialize with nv_rs_drm_register_gpu() so drm_dev_unplug() never races
	 * ahead of nv_rs_drm_setup_fbdev(). Do not hold nv_rs_drm_list_lock across
	 * unplug/shutdown because nv_rs_drm_cb_vblank() needs it for teardown flips. */
	mutex_lock(&nv_rs_drm_reg_lock);
	mutex_lock(&nv_rs_drm_list_lock);
	list_for_each_entry(nv_dev, &nv_rs_drm_devices, link) {
		if (nv_dev->gpu_id == gpu_id && !nv_dev->removing) {
			nv_dev->removing = true;
			found = nv_dev;
			if (nv_dev->dev) {
				drm_dev_get(nv_dev->dev);
				dev = nv_dev->dev;
			}
			break;
		}
	}
	mutex_unlock(&nv_rs_drm_list_lock);
	if (!found) {
		mutex_unlock(&nv_rs_drm_reg_lock);
		return;
	}
	nv_rs_drm_clear_master(found);

	nv_rs_drm_unplug_locked(found, dev);
	mutex_unlock(&nv_rs_drm_reg_lock);

	if (dev) {
		drm_dev_put(dev); /* temporary ref */
		drm_dev_put(dev); /* list ownership ref -> nv_rs_drm_release() */
		return;
	}
	nv_rs_drm_destroy_device(found);
}

/* The DRM device of a GPU with modesetting, with a reference. Callers go on without nv_rs_drm_list_lock: turning a head
 * on or off waits for a vblank, and nv_rs_drm_cb_vblank() needs that lock to deliver it. */
static struct drm_device *nv_rs_drm_get_modeset_dev(u32 gpu_id)
{
	struct nv_rs_drm_device *nv_dev;
	struct drm_device *dev = NULL;

	mutex_lock(&nv_rs_drm_list_lock);
	list_for_each_entry(nv_dev, &nv_rs_drm_devices, link) {
		if (nv_dev->gpu_id == gpu_id && modeset && nv_dev->dev) {
			dev = nv_dev->dev;
			drm_dev_get(dev);
			break;
		}
	}
	mutex_unlock(&nv_rs_drm_list_lock);
	return dev;
}

static void nv_rs_drm_cb_gpu_suspend(u32 gpu_id)
{
	struct drm_device *dev = nv_rs_drm_get_modeset_dev(gpu_id);

	if (!dev)
		return;
	drm_kms_helper_poll_disable(dev);
	drm_dev_put(dev);
}

/* With fbdev the event lights heads itself. drm_dev_unplug() waits for the section, so the device is still registered
 * throughout, and a device that is already unplugged gets no event. */
static void nv_rs_drm_send_hotplug(struct drm_device *dev)
{
	int idx;

	if (!drm_dev_enter(dev, &idx))
		return;
	drm_kms_helper_hotplug_event(dev);
	drm_dev_exit(idx);
}

static void nv_rs_drm_cb_gpu_resume(u32 gpu_id)
{
	struct drm_device *dev = nv_rs_drm_get_modeset_dev(gpu_id);

	if (!dev)
		return;
	drm_kms_helper_poll_enable(dev);
	nv_rs_drm_send_hotplug(dev);
	drm_dev_put(dev);
}

static void nv_rs_drm_cb_hotplug(u32 gpu_id, u32 dpy_mask)
{
	struct drm_device *dev = nv_rs_drm_get_modeset_dev(gpu_id);

	(void)dpy_mask;
	if (!dev)
		return;
	nv_rs_drm_send_hotplug(dev);
	drm_dev_put(dev);
}

static void nv_rs_drm_cb_vblank(u32 gpu_id, u32 head)
{
	struct nv_rs_drm_device *nv_dev;

	mutex_lock(&nv_rs_drm_list_lock);
	list_for_each_entry(nv_dev, &nv_rs_drm_devices, link) {
		if (nv_dev->gpu_id == gpu_id && head < nv_dev->num_heads)
			drm_crtc_handle_vblank(&nv_dev->crtcs[head].base);
	}
	mutex_unlock(&nv_rs_drm_list_lock);
}

static const struct nv_rs_kms_drm_callbacks nv_rs_drm_kms_callbacks = {
	.gpu_probe   = nv_rs_drm_cb_gpu_probe,
	.gpu_remove  = nv_rs_drm_cb_gpu_remove,
	.gpu_suspend = nv_rs_drm_cb_gpu_suspend,
	.gpu_resume  = nv_rs_drm_cb_gpu_resume,
	.hotplug     = nv_rs_drm_cb_hotplug,
	.vblank      = nv_rs_drm_cb_vblank,
};

static struct pci_dev *nv_rs_drm_find_gpu_pci(void)
{
    struct pci_dev *pdev = NULL;

    while ((pdev = pci_get_device(PCI_VENDOR_ID_NVIDIA, PCI_ANY_ID, pdev)) != NULL) {
        if ((pdev->class >> 16) == PCI_BASE_CLASS_DISPLAY)
            return pdev;
    }
    return NULL;
}

static int __init nv_rs_drm_init(void)
{
	u32 gpu_ids[NV_RS_KMS_MAX_GPUS];
	u32 count, i;
	int ret;

	nv_rs_drm_exiting = false;
	ret = nv_rs_kms_get_ops_v2(&nv_kms, NV_RS_KMS_ABI_VERSION,
				   sizeof(nv_kms),
				   sizeof(struct nv_rs_kms_head_commit));
	if (ret)
		return ret;

#ifdef KBUILD_MODNAME
	nv_rs_fence_wq = NV_RS_SYSTEM_PERCPU_WQ;
	nv_rs_gem_zap_wq = NV_RS_SYSTEM_PERCPU_WQ;
#else
	nv_rs_fence_wq = alloc_workqueue("nv_rs_drm_fence", WQ_UNBOUND, 0);
	if (!nv_rs_fence_wq)
		return -ENOMEM;

	nv_rs_gem_zap_wq = alloc_workqueue("nv_rs_drm_zap", WQ_UNBOUND, 0);
	if (!nv_rs_gem_zap_wq) {
		destroy_workqueue(nv_rs_fence_wq);
		nv_rs_fence_wq = NULL;
		return -ENOMEM;
	}
#endif

	if (!compat_drm_name)
		nv_rs_drm_driver.name = "nvidia-rs-drm";
	if (modeset)
		nv_rs_drm_driver.driver_features |= DRIVER_MODESET | DRIVER_ATOMIC;

	nv_kms.set_drm_callbacks(&nv_rs_drm_kms_callbacks);

	count = nv_kms.enumerate_gpus(gpu_ids, NV_RS_KMS_MAX_GPUS);
	for (i = 0; i < count; i++) {
		ret = nv_rs_drm_register_gpu(gpu_ids[i], NULL);
		if (ret)
			pr_warn("nvidia_rs_drm: failed to register gpu_id=0x%x: %d\n",
				gpu_ids[i], ret);
	}

	/* If nvidia_rs has not bound any GPU yet (e.g. headless/EDU VM), bind a PCI or platform node. */
	if (count == 0) {
		struct pci_dev *pdev = nv_rs_drm_find_gpu_pci();
		u32 fallback_id = 0;

		if (pdev)
			fallback_id = nv_rs_pci_dev_id32(pdev);
		ret = nv_rs_drm_register_gpu(fallback_id, pdev);
		if (pdev)
			pci_dev_put(pdev);
		if (ret) {
			struct workqueue_struct *zap_wq;
			unsigned long flags;

			nv_kms.set_drm_callbacks(NULL);
			spin_lock_irqsave(&nv_rs_gem_zap_lock, flags);
			nv_rs_drm_exiting = true;
			zap_wq = nv_rs_gem_zap_wq;
			nv_rs_gem_zap_wq = NULL;
			spin_unlock_irqrestore(&nv_rs_gem_zap_lock, flags);
			if (zap_wq)
				flush_workqueue(zap_wq);
			if (nv_rs_fence_wq) {
				flush_workqueue(nv_rs_fence_wq);
				nv_rs_fence_wq = NULL;
			}
			return ret;
		}
	}

	return 0;
}

static void __exit nv_rs_drm_exit(void)
{
	struct nv_rs_drm_device *nv_dev, *tmp;
	LIST_HEAD(to_free);

	mutex_lock(&nv_rs_drm_reg_lock);
	nv_rs_drm_exiting = true;
	mutex_unlock(&nv_rs_drm_reg_lock);

	/*
	 * Turn every head off while the KMS vblank callback is still connected.
	 * drm_atomic_helper_shutdown() (and the fbdev framebuffer removal done by
	 * drm_dev_unplug()) wait for vblank/flip_done on active CRTCs; once
	 * set_drm_callbacks(NULL) runs, nv_rs_drm_cb_vblank() is no longer called,
	 * the vblank counter freezes and every active CRTC costs a
	 * drm_atomic_helper_wait_for_vblanks WARN plus a 10 s flip_done timeout.
	 * Take DRM device references under the list lock and shut down without it:
	 * nv_rs_drm_cb_vblank() needs nv_rs_drm_list_lock to deliver the vblanks
	 * the shutdown commit is waiting for.
	 */
	if (modeset) {
		struct drm_device *devs[NV_RS_KMS_MAX_GPUS];
		unsigned int n = 0, i;

		mutex_lock(&nv_rs_drm_list_lock);
		list_for_each_entry(nv_dev, &nv_rs_drm_devices, link) {
			if (nv_dev->dev && n < ARRAY_SIZE(devs)) {
				drm_dev_get(nv_dev->dev);
				devs[n++] = nv_dev->dev;
			}
		}
		mutex_unlock(&nv_rs_drm_list_lock);
		for (i = 0; i < n; i++) {
			drm_atomic_helper_shutdown(devs[i]);
			drm_dev_put(devs[i]);
		}
	}

	nv_kms.set_drm_callbacks(NULL);

	mutex_lock(&nv_rs_drm_reg_lock);
	mutex_lock(&nv_rs_drm_list_lock);
	list_splice_init(&nv_rs_drm_devices, &to_free);
	mutex_unlock(&nv_rs_drm_list_lock);
	mutex_unlock(&nv_rs_drm_reg_lock);

	list_for_each_entry_safe(nv_dev, tmp, &to_free, link) {
		list_del(&nv_dev->link);
		nv_rs_drm_destroy_device(nv_dev);
	}

	/* Cancel any pending inbound waits, armed semsurf timeout works, and drain deferred fence/dmabuf releases. */
	nv_rs_cancel_pending_waits(NULL);
	nv_rs_cancel_active_fences(NULL);
#ifdef KBUILD_MODNAME
	flush_workqueue(NV_RS_SYSTEM_PERCPU_WQ);
#else
	flush_work(&nv_rs_vidmem_put_work);
#endif
	if (nv_rs_fence_wq) {
		flush_workqueue(nv_rs_fence_wq);
		nv_rs_fence_wq = NULL;
	}
	{
		struct workqueue_struct *zap_wq;
		unsigned long flags;

		spin_lock_irqsave(&nv_rs_gem_zap_lock, flags);
		zap_wq = nv_rs_gem_zap_wq;
		nv_rs_gem_zap_wq = NULL;
		spin_unlock_irqrestore(&nv_rs_gem_zap_lock, flags);
		if (zap_wq)
			flush_workqueue(zap_wq);
	}
#ifdef NV_RS_GPL_RCU
	rcu_barrier();
#endif

	pr_info("nvidia_rs_drm: unloaded\n");
}

module_init(nv_rs_drm_init);
module_exit(nv_rs_drm_exit);
MODULE_LICENSE("Dual MIT/GPL");
MODULE_DESCRIPTION("nvdriver standalone DRM Atomic KMS/GEM/PRIME/Syncobj/Explicit-Sync module");
