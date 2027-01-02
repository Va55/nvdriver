// SPDX-License-Identifier: LicenseRef-MITNC-1.1
/*
 * Clean-room standalone kernel modeset module for nvdriver/nvdriver (nvidia_rs_modeset.ko).
 *
 * Implements:
 *  1. Live GSP-RM / Display RM session management via nvidia_rs.ko's exported
 *     nv_rs_modeset_* interface (0x0073 DispCommon, NvDisplay *70, DispSfUser *71,
 *     Core *7d, Window *7e channels, NV0073 connector/EDID/SOR discovery).
 *  2. Clean-room KAPI (`nv_rs_kms_get_ops_v2`) exported directly to `nvidia_rs_drm.ko`:
 *     GPU discovery, connector/EDID enumeration, real page-backed GEM/scanout
 *     memory allocation & handle sharing, atomic head/window commit + vblank
 *     dispatch, and semaphore surface explicit-sync primitives.
 *  3. Userspace `/dev/nvidia-rs-modeset` chardev (symlinked to `/dev/nvidia-modeset`)
 *     implementing the exact 580.178.04 `NVKMS_IOCTL_IOWR` wrapper + `poll()`.
 */
#include <linux/atomic.h>
#include <linux/bitmap.h>
#include <linux/delay.h>
#include <linux/dma-buf.h>
#include <linux/dma-mapping.h>
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/highmem.h>
#include <linux/idr.h>
#include <linux/io.h>
#include <linux/ioctl.h>
#include <linux/hrtimer.h>
#include <linux/ktime.h>
#include <linux/list.h>
#include <linux/miscdevice.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/pm_runtime.h>
#include <linux/poll.h>
#include <linux/random.h>
#include <linux/refcount.h>
#include <linux/rwsem.h>
#include <linux/scatterlist.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/sysfs.h>
#include <linux/uaccess.h>
#include <linux/version.h>
#include <linux/vmalloc.h>
#include <linux/wait.h>
#include <linux/workqueue.h>
#include <uapi/drm/drm_mode.h>

#if defined(__KERNEL__) && defined(KBUILD_MODNAME)
#include <linux/timer.h>
#include "../nvidia/nv_rs_wq.h"
#include "../nvidia/nv_rs_dma.h"

/* timer_delete() replaced del_timer() in 6.2; both cancel without waiting. */
#if LINUX_VERSION_CODE >= KERNEL_VERSION(6, 2, 0)
#define nv_rs_timer_delete(t) timer_delete(t)
#else
#define nv_rs_timer_delete(t) del_timer(t)
#endif

static inline struct device *nv_rs_kms_get_device(struct device *dev)
{
	if (dev)
		kobject_get(&dev->kobj);
	return dev;
}

static inline void nv_rs_kms_put_device(struct device *dev)
{
	if (dev)
		kobject_put(&dev->kobj);
}

static inline bool nv_rs_kms_mod_delayed_work(struct workqueue_struct *wq,
					      struct delayed_work *dwork,
					      unsigned long delay)
{
	cancel_delayed_work(dwork);
	if (queue_delayed_work(wq, dwork, delay))
		return true;
	/* The worker re-armed itself between the cancel and the queue, so this
	 * zero-delay request was not queued. Cancel that rearm and queue again. */
	cancel_delayed_work(dwork);
	return queue_delayed_work(wq, dwork, delay);
}

static inline u64 nv_rs_kms_ktime_get_ns(void)
{
	struct timespec64 ts;

	ktime_get_raw_ts64(&ts);
	return (u64)timespec64_to_ns(&ts);
}

static inline ktime_t nv_rs_kms_ktime_get(void)
{
	return ns_to_ktime(nv_rs_kms_ktime_get_ns());
}

#define get_device(d) nv_rs_kms_get_device(d)
#define put_device(d) nv_rs_kms_put_device(d)
#define mod_delayed_work(wq, dwork, delay) nv_rs_kms_mod_delayed_work(wq, dwork, delay)
#define dma_map_sgtable(dev, sgt, dir, attrs) nv_rs_dma_map_sgt(dev, sgt, dir, attrs)
#define ktime_get() nv_rs_kms_ktime_get()
/* The virtual hrtimer takes absolute CLOCK_MONOTONIC deadlines. A raw
 * deadline can expire before kms_virtual_tick() considers the frame due,
 * leaving no timer armed for the next vblank. The timer_list uses deltas. */
#ifndef NV_RS_GPL_HRTIMER
#define ktime_get_ns() nv_rs_kms_ktime_get_ns()
#endif
#define ktime_get_boottime_ns() nv_rs_kms_ktime_get_ns()
#ifdef CONFIG_X86
/* stock divergence SD-5246: keep WC in module builds (pgprot_writecombine is GPL-only); cachemode2protval must be usable from a module. */
#undef pgprot_writecombine
#define pgprot_writecombine(prot) \
	__pgprot((pgprot_val(prot) & ~_PAGE_CACHE_MASK) | cachemode2protval(_PAGE_CACHE_MODE_WC))
#endif
#endif

#include "../nvidia/idle_power.h"
#include "nv_rs_kms_abi.h"
#include "nv_rs_surface_valid.h"
#include "dp_sink_caps.h"
#include "hdmi_sink_caps.h"
#include "nvkms_mode_reply.h"
#include "nv_rs_trace_emit.h"

/* A display path that fails says why, named by the failing function. */
#define kms_fail(rc, fmt, ...) NV_RS_FAIL("nvidia_rs_modeset", rc, fmt, ##__VA_ARGS__)

/* Exported by nvidia_rs.ko (modeset_iface_exports.c). */
extern u32 nv_rs_modeset_get_rm_ops(void *rm_ops);
extern int nv_rs_modeset_alloc_stack(void **sp);
extern void nv_rs_modeset_free_stack(void *sp);
extern u32 nv_rs_modeset_enumerate_gpus(void *gpu_info);
extern int nv_rs_modeset_open_gpu(u32 gpu_id, void *sp);
extern void nv_rs_modeset_close_gpu(u32 gpu_id, void *sp);
extern void nv_rs_rmapi_kernel_open_lendable(u32 gpu_id, bool lendable);
extern void nv_rs_modeset_op(void *sp, void *ops_cmd);
extern int nv_rs_modeset_set_callbacks(const void *cb);
extern int nv_rs_modeset_query_gpu_caps(u32 gpu_id, void *out_caps);
extern int nv_rs_modeset_query_bound_gpu_caps(u32 gpu_id, void *out_caps);
extern int nv_rs_modeset_register_irq_callback(u32 kind, u32 gpu_id,
					       u32 head_or_dpy_mask,
					       u32 rg_line_num,
					       unsigned long callback_fn,
					       unsigned long user_data,
					       bool *out_armed);
extern bool nv_rs_modeset_unregister_irq_callback(u32 slot);
#ifdef __KERNEL__
extern int nv_rs_modeset_rearm_vblank_intr(u32 gpu_id, u32 head);
#endif
extern int nv_rs_modeset_vram_alloc(u32 gpu_id, u64 size, u64 align, u32 flags,
				    struct nv_rs_modeset_vram_alloc *out);
extern void nv_rs_modeset_vram_free(u32 gpu_id, u64 token);
extern int nv_rs_modeset_vram_bar1_info(u32 gpu_id, u64 vram_offset, u64 size,
					u64 *out_bar1_phys);
extern int nv_rs_modeset_bar1_map(u32 gpu_id, u64 vram_offset, u64 size,
				  u64 *out_bar1_phys, u64 *out_cookie);
extern void nv_rs_modeset_bar1_unmap(u32 gpu_id, u64 cookie);
extern void nv_rs_modeset_register_bar1_revoke(int (*fn)(u32 gpu_id, u32 op, bool has_deadline, unsigned long deadline));
extern int nv_rs_modeset_query_rm_mem(u32 h_client, u32 h_memory,
				      struct nv_rs_modeset_vram_alloc *out);
extern int nv_rs_modeset_import_rm_file(u32 h_client, struct file *filp, u32 h_parent,
					u32 *h_object);
extern int nv_rs_modeset_acquire_rm_sysmem_pages_v2(u32 h_client, u32 h_memory,
						    struct page ***out_pages,
						    u32 *out_page_count,
						    u64 *out_size,
						    u32 *out_cache,
						    u64 *out_pin_token);
extern int nv_rs_modeset_read_semsurf(u32 h_client, u32 h_semsurf,
				      u64 index, u64 *out_value);
extern int nv_rs_rmapi_register_kms_pages(u32 client, u32 device, u32 handle,
					  u32 gpu_id, struct page *const *pages,
					  u32 page_count);
extern void nv_rs_rmapi_os_release_kms_pages(u64 token);
extern int nv_rs_modeset_dma_alloc(u32 gpu_id, u64 size,
				   struct nv_rs_modeset_dma_buf *out);
extern void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *buf);
/* A notifier buffer the firmware may still own stays parked in the core module, which outlives
 * this one; reclaim() retries the client free and only then hands the buffer back. */
extern void nv_rs_modeset_dma_park(struct nv_rs_modeset_dma_buf *buf, u32 gpu_id,
				   u32 h_client);
extern u32 nv_rs_modeset_dma_reclaim(u32 gpu_id);
/* Settles the buffers parked for a client whose free was confirmed by another path, so they are
 * released with their retention slots instead of waiting for a second free that handle cannot
 * answer. */
extern void nv_rs_modeset_dma_release_client(u32 gpu_id, u64 session_id, u32 h_client);
/* Hands the host backing of a retained scanout entry to the core module at unload; its free follows
 * the same evidence as a parked buffer's. */
extern void nv_rs_modeset_sysmem_park(struct nv_rs_modeset_sysmem_park *p, u32 gpu_id,
				      u32 h_client);
extern u32 nv_rs_modeset_gsp_register_mem(u32 gpu_id, u32 h_client, u32 h_device,
					  u32 h_memory, u32 h_class,
					  u64 phys_addr, u64 size,
					  u32 pte_kind, u32 flags);
extern u32 nv_rs_modeset_gsp_alloc_ctxdma(u32 gpu_id, u32 h_client, u32 h_device,
					  u32 h_subdevice, u32 h_ctxdma,
					  u32 h_memory, u32 flags,
					  u64 offset, u64 limit);
extern u32 nv_rs_modeset_gsp_bind_ctxdma(u32 gpu_id, u32 h_client, u32 h_channel,
					 u32 h_ctxdma);
extern u32 nv_rs_modeset_gsp_detach_pushbuf(u32 gpu_id, u32 h_client, u32 h_class,
					    u32 h_instance);
extern bool nv_rs_modeset_save_disp_instmem(u32 gpu_id, u32 cfg, u32 addr);
extern bool nv_rs_modeset_get_disp_instmem(u32 gpu_id, u32 *out_cfg, u32 *out_addr);
extern void nv_rs_irq_stats_dump(void);
/* Exported by nvidia_rs.ko (rmapi_node.c, EXPORT_SYMBOL_GPL). */
extern void nv_rs_gpu_nice_set_drm_master(u32 gpu_id, u32 pid, u64 start_time);
extern int nv_rs_modeset_plan_dp_dsc(const u8 *dp_caps_raw, u32 dp_caps_len,
				     const u8 *sink_dpcd_60, u32 sink_dpcd_60_len,
				     const void *mode, void *out_plan);
extern int nv_rs_modeset_calc_dp_sst_watermark(const u8 *dp_caps_raw, u32 dp_caps_len,
					       u32 link_bw, u32 lanes, u64 pclk_hz,
					       u32 hactive, u32 htotal, u32 bpc,
					       u32 *out_tu_size, u32 *out_watermark,
					       u32 *out_hblank_sym, u32 *out_vblank_sym);
extern u32 nv_rs_nvkms_param_size_580(u32 cmd);
extern u32 nv_rs_nvkms_param_size(u32 cmd, u32 abi);
extern int nv_rs_nvkms_cmd_from_615(u32 cmd);
extern bool nv_rs_nvkms_cmd_size_since_615(u32 cmd, u32 size);
extern u32 nv_rs_nvkms_dpy_attr_from_615(u32 attr);
extern int nv_rs_nvkms_validate_alloc_device(u64 address, u32 size, u32 rm_device_id,
					     u32 mig_device);
extern int nv_rs_nvkms_validate_event_interest(u64 address, u32 size, u32 mask);
extern int nv_rs_nvkms_validate_alloc_swap_group(u64 address, u32 size, bool since_615,
						const u32 *head_masks);
extern int nv_rs_nvkms_validate_free_device(u64 address, u32 size, u32 device_handle);
extern int nv_rs_nvkms_validate_query_disp(u64 address, u32 size, u8 device_exists,
					   u32 disp_handle, u32 num_disps);
extern int nv_rs_nvkms_validate_query_framelock(u64 address, u32 size, u32 framelock_handle,
						u32 num_framelocks);
extern int nv_rs_nvkms_validate_get_next_event(u64 address, u32 size);
extern int nv_rs_nvkms_validate_free_swap_group(u64 address, u32 size, u32 device_handle,
						u32 swap_group_handle);
extern int nv_rs_nvkms_ownership_grab(u32 rm_device_id, u64 file_id, u32 device_handle);
extern int nv_rs_nvkms_ownership_release(u32 rm_device_id, u64 file_id, u32 device_handle);
extern u8 nv_rs_nvkms_ownership_is_owner(u32 rm_device_id, u64 file_id, u32 device_handle);
extern void nv_rs_nvkms_ownership_release_device(u64 file_id, u32 device_handle);
extern void nv_rs_nvkms_ownership_release_file(u64 file_id);
extern int nv_rs_nvkms_surface_register(u64 file_id, u32 device_handle, u32 rm_device_id,
					u8 use_fd, s32 plane0_fd, u64 plane0_offset,
					u32 plane0_pitch, u64 plane0_size, u32 width,
					u32 height, u32 layout, u32 format,
					u32 iso_type, u64 backing_token, u32 *out_surface_handle);
extern int nv_rs_nvkms_surface_unregister(u64 file_id, u32 device_handle, u32 surface_handle,
					  u8 skip_sync);
extern int nv_rs_nvkms_surface_grant(u64 owner_file_id, u32 device_handle, u32 surface_handle,
				     u64 grant_file_id);
extern int nv_rs_nvkms_surface_grant_rm_device(u64 grant_file_id, u32 *out_rm_device_id);
extern int nv_rs_nvkms_surface_acquire(u64 acquirer_file_id, u32 acquirer_device_handle,
				       u32 acquirer_rm_device_id, u64 grant_file_id,
				       u32 *out_surface_handle);
extern int nv_rs_nvkms_surface_release(u64 acquirer_file_id, u32 device_handle, u32 surface_handle);
extern void nv_rs_nvkms_surface_release_device(u64 file_id, u32 device_handle);
extern void nv_rs_nvkms_surface_release_file(u64 file_id);
extern u64 nv_rs_nvkms_surface_pop_reaped_backing(void);
extern int nv_rs_nvkms_validate_fbcon_disabled_userspace(u64 address, u32 size, u8 device_exists);
extern int nv_rs_nvkms_validate_set_cursor_image(u64 address, u32 size, u32 device_handle,
						 u32 disp_handle, u32 head);
extern int nv_rs_nvkms_validate_move_cursor(u64 address, u32 size, u32 device_handle,
					    u32 disp_handle, u32 head);
extern int nv_rs_nvkms_validate_set_lut(u64 address, u32 size, u32 device_handle,
					u32 disp_handle, u32 head);
extern int nv_rs_nvkms_validate_check_lut_notifier(u64 address, u32 size, u32 device_handle,
						   u32 disp_handle, u32 head);
extern int nv_rs_nvkms_validate_idle_base_channel(u64 address, u32 size, u32 device_handle);
extern int nv_rs_nvkms_validate_declare_dynamic_dpy_interest(u64 address, u32 size);
extern int nv_rs_nvkms_validate_grant_permissions(u64 address, u32 size, bool since_615, u32 device_handle,
						  s32 fd, u32 perm_type);
extern int nv_rs_nvkms_validate_acquire_permissions(u64 address, u32 size, bool since_615, u32 device_handle,
						    s32 fd);
extern int nv_rs_nvkms_validate_revoke_permissions(u64 address, u32 size, bool since_615, u32 device_handle,
						   u32 perm_type);
extern int nv_rs_nvkms_validate_query_dpy_crc32(u64 address, u32 size, u32 device_handle,
						u32 disp_handle, u32 dpy_id);
extern int nv_rs_nvkms_validate_join_swap_group(u64 address, u32 size, u32 device_handle,
						u32 swap_group_handle);
extern int nv_rs_nvkms_validate_leave_swap_group(u64 address, u32 size, u32 device_handle,
						 u32 swap_group_handle);
extern int nv_rs_nvkms_validate_set_swap_group_clip_list(u64 address, u32 size, u32 device_handle,
							 u32 swap_group_handle, u32 n_clip_rects);
extern int nv_rs_nvkms_validate_enable_vblank_sync_object(u64 address, u32 size, u32 device_handle,
							  u32 disp_handle, u32 head);
extern int nv_rs_nvkms_validate_disable_vblank_sync_object(u64 address, u32 size, u32 device_handle,
							   u32 disp_handle, u32 head);
extern int nv_rs_nvkms_validate_notify_vblank(u64 address, u32 size, u32 device_handle,
					      u32 disp_handle, u32 head);
extern int nv_rs_nvkms_validate_query_connector_static_data(u64 address, u32 size, u32 device_handle,
							    u32 disp_handle, u32 connector_handle);
extern int nv_rs_nvkms_validate_query_connector_dynamic_data(u64 address, u32 size, u32 device_handle,
							     u32 disp_handle, u32 connector_handle);
extern int nv_rs_nvkms_validate_query_dpy_static_data(u64 address, u32 size, bool since_615,
						      u32 device_handle,
						      u32 disp_handle, u32 dpy_id);
extern int nv_rs_nvkms_validate_query_dpy_dynamic_data(u64 address, u32 size, bool since_615,
						       u32 device_handle,
						       u32 disp_handle, u32 dpy_id);
extern int nv_rs_nvkms_validate_mode_index(u64 address, u32 size, bool since_615,
					   u32 device_handle,
					   u32 disp_handle, u32 dpy_id);
extern int nv_rs_nvkms_validate_mode(u64 address, u32 size, u32 abi, u32 device_handle,
				     u32 disp_handle, u32 dpy_id);
extern int nv_rs_nvkms_validate_set_mode(u64 address, u32 size, u32 abi, u32 device_handle,
					 u32 requested_disps_bitmask);
extern int nv_rs_nvkms_validate_set_dpy_attribute(u64 address, u32 size, u32 device_handle,
						  u32 disp_handle, u32 dpy_id);
extern int nv_rs_nvkms_validate_get_dpy_attribute(u64 address, u32 size, u32 device_handle,
						  u32 disp_handle, u32 dpy_id);
extern int nv_rs_nvkms_validate_get_dpy_attribute_valid_values(u64 address, u32 size, u32 device_handle,
							       u32 disp_handle, u32 dpy_id);
extern int nv_rs_nvkms_validate_set_disp_attribute(u64 address, u32 size, u32 device_handle,
						   u32 disp_handle);
extern int nv_rs_nvkms_validate_get_disp_attribute(u64 address, u32 size, u32 device_handle,
						   u32 disp_handle);
extern int nv_rs_nvkms_validate_get_disp_attribute_valid_values(u64 address, u32 size, u32 device_handle,
								u32 disp_handle);
extern int nv_rs_nvkms_validate_set_framelock_attribute(u64 address, u32 size, u32 framelock_handle);
extern int nv_rs_nvkms_validate_get_framelock_attribute(u64 address, u32 size, u32 framelock_handle);
extern int nv_rs_nvkms_validate_get_framelock_attr_valid_values(u64 address, u32 size,
								     u32 framelock_handle);
extern int nv_rs_nvkms_validate_clear_unicast_event(u64 address, u32 size, s32 event_fd);
extern int nv_rs_nvkms_validate_get_3dvision_dongle_param_bytes(u64 address, u32 size,
								u32 device_handle, u32 disp_handle);
extern int nv_rs_nvkms_validate_set_3dvision_aegis_params(u64 address, u32 size,
							  u32 device_handle, u32 disp_handle);
extern int nv_rs_nvkms_validate_set_layer_position(u64 address, u32 size, u32 device_handle,
						   u32 disp_handle, u32 head);
extern int nv_rs_nvkms_validate_register_deferred_request_fifo(u64 address, u32 size,
							       u32 device_handle, u32 surface_handle);
extern int nv_rs_nvkms_validate_unregister_deferred_request_fifo(u64 address, u32 size,
								 u32 device_handle, u32 fifo_handle);
extern int nv_rs_nvkms_validate_grant_swap_group(u64 address, u32 size, u32 device_handle,
						 u32 swap_group_handle, s32 fd);
extern int nv_rs_nvkms_validate_acquire_swap_group(u64 address, u32 size, u32 device_handle, s32 fd);
extern int nv_rs_nvkms_validate_release_swap_group(u64 address, u32 size, u32 device_handle,
						   u32 swap_group_handle);
extern int nv_rs_nvkms_validate_switch_mux(u64 address, u32 size, u32 device_handle, u32 disp_handle);
extern int nv_rs_nvkms_validate_get_mux_state(u64 address, u32 size, u32 device_handle, u32 disp_handle);
extern int nv_rs_nvkms_validate_vblank_sem_control(u64 address, u32 size, u32 cmd,
						   u32 device_handle, u32 disp_handle);
extern u8 nv_rs_nvkms_vblank_sem_offset_ok(u64 offset, u64 surface_size);
extern u32 nv_rs_nvkms_vblank_sem_action(u32 request_counter, u32 previous_request_counter,
					 u32 flags, u64 vblank_count, u64 previous_vblank_count);
extern int nv_rs_nvkms_validate_vrr_semaphore_request(u64 address, u32 size, u32 device_handle);
extern int nv_rs_nvkms_mode_from_edid(const u8 *edid, u32 edid_len, u32 mode_index,
				      void *out_timing);
extern int nv_rs_nvkms_output_bpc(const u8 *edid, u32 edid_len, bool dp, const u8 color[16]);
extern int nv_rs_nvkms_mode_validate(const void *timing, u32 max_w, u32 max_h,
				     u32 max_pclk_khz);
extern u32 nv_rs_nvkms_edid_name(const u8 *edid, u32 edid_len, u8 *out_name, u32 out_cap);
extern u8 nv_rs_nvkms_edid_sync_limits(const u8 *edid, u32 edid_len, u32 out_limits[4]);
extern u8 nv_rs_nvkms_surface_exists(u64 file_id, u32 device_handle, u32 surface_handle);
extern u64 nv_rs_nvkms_surface_backing(u64 file_id, u32 device_handle, u32 surface_handle);
extern int nv_rs_nvkms_validate_flip(u64 address, u32 size, u32 abi, u32 device_handle,
					 u64 p_flip_head, u32 num_flip_heads);
extern int nv_rs_nvkms_event_interest_ok(u64 address, u32 size, bool since_615, u32 mask);
extern int nv_rs_nvkms_perm_grant(u64 owner_file_id, u32 owner_device_handle, u32 rm_device_id,
				  u64 grant_file_id, u32 perm_type, const u8 *payload,
				  u8 from_sub_owner);
extern int nv_rs_nvkms_perm_grant_rm_dev(u64 grant_file_id, u32 *out_rm_device_id);
extern int nv_rs_nvkms_perm_acquire(u64 acquirer_file_id, u32 acquirer_device_handle,
				    u32 acquirer_rm_device_id, u64 grant_file_id,
				    u32 *out_perm_type, u8 *out_payload, u64 *out_pending_token);
extern int nv_rs_nvkms_perm_commit(u64 grant_file_id, u64 pending_token);
extern void nv_rs_nvkms_perm_rollback(u64 acquirer_file_id, u32 acquirer_device_handle,
				      u64 grant_file_id, u64 pending_token);
extern int nv_rs_nvkms_perm_revoke_expl(u64 owner_file_id, u32 rm_device_id,
					u32 perm_type, const u8 *payload);
extern int nv_rs_nvkms_perm_revoke(u64 owner_file_id, u32 rm_device_id,
				   u32 type_mask, u32 dpy_mask);
extern u8 nv_rs_nvkms_perm_has(u64 file_id, u32 rm_device_id, u32 perm_type);
extern u8 nv_rs_nvkms_perm_has_head(u64 file_id, u32 rm_device_id, u32 disp_idx, u32 head,
				    u32 head_dpy_mask, u8 required_layers);
extern int nv_rs_nvkms_fifo_register(u64 file_id, u32 device_handle, u32 surface_handle,
				     u32 *out_fifo_handle);
extern int nv_rs_nvkms_fifo_unregister(u64 file_id, u32 device_handle, u32 fifo_handle);
extern int nv_rs_nvkms_sg_alloc(u64 owner_file_id, u32 owner_device_handle, u32 rm_device_id,
				const u32 *head_masks, u32 num_disps, u32 num_heads,
				u32 *out_handle);
extern int nv_rs_nvkms_sg_free(u64 owner_file_id, u32 device_handle, u32 handle);
extern int nv_rs_nvkms_sg_grant(u64 owner_file_id, u32 device_handle, u32 handle,
				u64 grant_file_id);
extern int nv_rs_nvkms_sg_grant_rm_dev(u64 grant_file_id, u32 *out_rm_device_id);
extern int nv_rs_nvkms_sg_acquire(u64 acquirer_file_id, u32 acquirer_device_handle,
				  u32 acquirer_rm_device_id, u64 grant_file_id,
				  u32 *out_handle, u64 *out_pending_token);
extern void nv_rs_nvkms_sg_commit(u64 grant_file_id, u64 pending_token);
extern void nv_rs_nvkms_sg_rollback(u64 grant_file_id, u64 acquirer_file_id,
				    u32 device_handle, u32 handle, u64 pending_token);
extern int nv_rs_nvkms_sg_release(u64 acquirer_file_id, u32 device_handle, u32 handle);
extern int nv_rs_nvkms_sg_join(u64 file_id, u32 device_handle, u32 handle, u32 member_id);
extern int nv_rs_nvkms_sg_leave(u64 file_id, u32 device_handle, u32 handle, u32 member_id);
extern int nv_rs_nvkms_sg_set_clip(u64 file_id, u32 device_handle, u32 handle, u32 n_clip_rects);
extern int nv_rs_nvkms_dpy_attr_set(u32 rm_device_id, u32 dpy_id, u32 attr, s64 value);
extern int nv_rs_nvkms_dpy_attr_get(u32 rm_device_id, u32 dpy_id, u32 attr, s64 *out_val);
extern int nv_rs_nvkms_dpy_attr_valid(u32 attr, void *out_valid);
extern int nv_rs_nvkms_disp_attr_set(u32 rm_device_id, u32 disp_handle, u32 attr, s64 value);
extern int nv_rs_nvkms_disp_attr_get(u32 rm_device_id, u32 disp_handle, u32 attr, s64 *out_val);
extern int nv_rs_nvkms_disp_attr_valid(u32 attr, void *out_valid);
extern int nv_rs_nvkms_vblank_sync_en(u64 file_id, u32 device_handle, u32 rm_device_id,
				      u32 head, u32 *out_handle);
extern int nv_rs_nvkms_vblank_sync_dis(u64 file_id, u32 device_handle, u32 head, u32 handle);
extern int nv_rs_nvkms_mux_switch(u32 rm_device_id, u32 target_state);
extern int nv_rs_nvkms_mux_get(u32 rm_device_id, u32 *out_state);
extern int nv_rs_nvkms_decode_crc32_notifier(const u32 *words, u32 *comp_out,
					     u32 *rg_out, u32 *out_out);
extern void nv_rs_nvkms_state_rel_dev(u64 file_id, u32 device_handle);
extern void nv_rs_nvkms_state_rel_file(u64 file_id);
#ifdef __KERNEL__
extern unsigned int nv_rs_modeset_audio_dynamic_power_get(struct pci_dev *hda_pdev,
							  struct device **devs,
							  unsigned int max_devs);
extern void nv_rs_modeset_audio_dynamic_power_put(struct device **devs,
						  unsigned int count);
#endif

/* Matches Rust #[repr(C)] nv_rs_core::nvkms::modes::NvkmsModeTiming. */
struct nv_rs_nvkms_mode_timing {
	u32 pixel_clock_khz;
	u32 hdisplay;
	u32 hsync_start;
	u32 hsync_end;
	u32 htotal;
	u32 vdisplay;
	u32 vsync_start;
	u32 vsync_end;
	u32 vtotal;
	u32 flags;
	u32 width_mm;
	u32 height_mm;
	u16 image_size_mm[2];
	u32 refresh_mhz;
	u8  preferred;
	u8  source;
	u8  cta_vic;
	u8  pad;
};

/* Matches Rust #[repr(C)] nv_rs_core::nvkms::state::NvkmsAttrValidValues. */
struct nv_rs_nvkms_attr_valid_values {
	u32 value_type;
	u32 flags;
	s64 min_or_mask;
	s64 max_val;
};

/* Matches Rust #[repr(C)] NvRsDpDscMode in src/nvidia/kernel/modeset_ffi.rs. */
struct nv_rs_dp_dsc_mode {
	u64 pclk_hz;
	u32 core_class;
	u32 hactive;
	u32 htotal;
	u32 vactive;
	u32 bpc;
	u32 override_bpp_x16;
	u8  sink_fec_cap;
	u8  dual_mode;
	u8  sink_max_link_bw;
	u8  sink_max_lanes;
	u8  pad[4];
};

/* Matches Rust #[repr(C)] NvRsDpDscPlan in src/nvidia/kernel/modeset_ffi.rs. */
struct nv_rs_dp_dsc_plan {
	u32 dsc_enabled;
	u32 dual_mode;
	u32 bpp_x16;
	u32 slice_count;
	u32 slice_width;
	u32 slice_height;
	u32 slice_count_mask;
	u32 link_bw;
	u32 lane_count;
	u32 tu_size;
	u32 watermark;
	u32 hblank_sym;
	u32 vblank_sym;
	u32 dsc_ctrl_val;
	u32 dsc_pps_ctrl_val;
	u32 dsc_pps_head_val;
	u32 pps[32];
};

static bool ca_multi;
module_param(ca_multi, bool, 0444);
MODULE_PARM_DESC(ca_multi, "CA7D independent secondary display tiles");
static bool ca_rgb8;
module_param(ca_rgb8, bool, 0444);
MODULE_PARM_DESC(ca_rgb8, "Prefer an 8 bpc SDR link on CA7D external DP and HDMI");
static bool ca_sst;
module_param(ca_sst, bool, 0444);
MODULE_PARM_DESC(ca_sst, "CA7D firmware DisplayPort SST handover");
/* Backward compatibility for existing installations and boot profiles. */
module_param_named(hp_x34_165, ca_rgb8, bool, 0444);
module_param_named(hp_sst_trial, ca_sst, bool, 0444);

static bool virtual_display = true;
module_param(virtual_display, bool, 0444);
MODULE_PARM_DESC(virtual_display,
		 "Expose a virtual DP connector when no physical display is attached (default 1)");

static unsigned int virtual_heads = 1;
module_param(virtual_heads, uint, 0444);
MODULE_PARM_DESC(virtual_heads,
		 "Number of DisplayPort outputs on the virtual platform device (1-4, default 1)");

static unsigned int max_alloc_mb = 512;
module_param(max_alloc_mb, uint, 0644);
MODULE_PARM_DESC(max_alloc_mb,
		 "Maximum single KMS/GEM buffer allocation in MiB (default 512)");

/* Detach every display channel from its push buffer through GSP-RM before the
 * client is freed.  nouveau does the same in r535_chan_fini() ->
 * r535_disp_chan_set_pushbuf(..., NULL): the control
 * NV2080_CTRL_CMD_INTERNAL_DISPLAY_CHANNEL_PUSHBUFFER (0x20800a58) with
 * nothing bound.  Freeing the root client instead destroys the channels
 * without a per-channel destructor, leaving the FE push-buffer client armed
 * against display instance memory that goes away with our GSP-RM instance. */
static bool detach_pushbuf = true;
module_param(detach_pushbuf, bool, 0644);
MODULE_PARM_DESC(detach_pushbuf,
		 "Detach display channels from their push buffer at teardown (default 1)");

static bool modeset_sysfs_compat = true;
module_param(modeset_sysfs_compat, bool, 0444);
MODULE_PARM_DESC(modeset_sysfs_compat,
		 "Expose /sys/module/nvidia_modeset when /dev/nvidia-modeset compat node is registered (default 1)");

/* Stock sends this once from the EvoMainLink constructor (dp_evoadapter.cpp:159-165).
 * Off unless asked: it latches manual DP for the whole GPU. stock divergence SD-19. */
static bool dp_manual_at_init;
module_param(dp_manual_at_init, bool, 0644);
MODULE_PARM_DESC(dp_manual_at_init,
		 "Send SET_MANUAL_DISPLAYPORT once when a DP connector is probed (stock EvoMainLink ctor; default 0)");

/* Stock 620 brackets training with NV0073_CTRL_CMD_DP_NOTIFY_LT (dp_evoadapter.cpp
 * ~1446 and ~1676). The control is absent on 580, so it also requires the GMC ABI.
 * stock divergence SD-20. */
static bool dp_notify_lt;
module_param(dp_notify_lt, bool, 0644);
MODULE_PARM_DESC(dp_notify_lt,
		 "Bracket DP_CTRL with NV0073_CTRL_CMD_DP_NOTIFY_LT 0x73138f (stock 620 train; default 0)");
/* stock divergence SD-5246: non-GPL modeset fallbacks (sysfs/dma-buf/hrtimer/split_page). */
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_SYSFS)
static bool nv_rs_sysfs_nvidia_modeset_linked;
#endif


/* Exact rm_kernel_rmapi_op opcodes (580.178.04). */
#define NV_RM_OP_ALLOC      0x15U
#define NV_RM_OP_CONTROL    0x36U
#define NV_RM_OP_DUP_OBJECT 0x37U

/* Exact NV0073 control IDs (580.178.04 & 620.73.04 SDK headers). */
/* Hotplug event of a subdevice, as nvkms-rm.c registers it (nvRmRegisterCallback, AllocDisplays). */
#define NV01_EVENT_KERNEL_CALLBACK_EX         0x0000007eU
#define NV2080_NOTIFIERS_HOTPLUG              1U
#define NV2080_CMD_EVENT_SET_NOTIFICATION     0x20800301U
#define NV2080_EVENT_SET_NOTIFICATION_REPEAT  2U
#define NV0073_CMD_SYSTEM_GET_NUM_HEADS       0x00730102U
#define NV0073_CMD_SYSTEM_GET_SUPPORTED       0x00730107U
#define NV0073_CMD_SYSTEM_GET_CONNECT_STATE   0x00730108U
#define NV0073_CMD_SYSTEM_GET_ACTIVE          0x0073010cU
#define NV0073_CMD_SYSTEM_GET_BOOT_DISPLAYS   0x0073011eU
#define NV0073_CMD_SPECIFIC_GET_TYPE          0x00730240U
#define NV0073_CMD_SPECIFIC_GET_EDID_V2       0x00730245U
#define NV0073_CMD_SPECIFIC_GET_CONNECTOR     0x00730250U
#define NV0073_CMD_DFP_GET_INFO               0x00731140U
#define NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE   0x00730273U
#define NV0073_CMD_SPECIFIC_SET_OD_PACKET     0x00730288U
#define NVC370_CMD_GET_CHANNEL_INFO           0xc3700104U
#define NV0073_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM 0x00730275U
#define NV0073_CMD_SPECIFIC_OR_GET_INFO       0x0073028bU
#define NV0073_CMD_SPECIFIC_SET_MONITOR_POWER 0x00730295U
#define NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG  0x0073029aU
#define NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS     0x00731144U
#define NV0073_CMD_DFP_SET_AUDIO_ENABLE       0x00731150U
#define NV0073_CMD_DFP_ASSIGN_SOR             0x00731152U
#define NV0073_CMD_DP_AUXCH_CTRL              0x00731341U
#define NV0073_CMD_DP_CTRL                    0x00731343U
#define NV0073_CMD_DP_MAIN_LINK_CTRL          0x00731356U
#define NV0073_CMD_DP_SET_AUDIO_MUTESTREAM    0x00731359U
#define NV0073_CMD_DP_GET_LINK_CONFIG         0x00731360U
#define NV0073_CMD_DP_GET_EDP_DATA            0x00731361U
#define NV0073_CMD_DP_CONFIG_STREAM           0x00731362U
#define NV0073_CMD_DP_SET_MANUAL_DISPLAYPORT  0x00731365U
#define NV0073_CMD_DP_GET_CAPS                0x00731369U
#define NV0073_CMD_DP_CONFIGURE_FEC           0x0073137aU
#define NV0073_CMD_DP_NOTIFY_LT               0x0073138fU
#define NV0073_CMD_DP2X_LINK_TRAINING_CTRL    0x00731383U
#define NV5070_CMD_SET_SOR_FLUSH_MODE         0x50700457U

/* NV0073_CTRL_DP_MAIN_LINK_CTRL & GET_EDP_DATA flags (ogkm-580.178.04 ctrl0073dp.h:1055,1419). */
#define NV0073_DP_MAIN_LINK_CTRL_POWERDOWN             0x00000000U
#define NV0073_DP_MAIN_LINK_CTRL_POWERUP               0x00000001U
#define NV0073_DP_GET_EDP_DATA_PANEL_POWER_ON          (1U << 0)
#define NV0073_DP_GET_EDP_DATA_DPCD_POWER_STATE_D3     (1U << 2)

/* ABI-aware NV0073 parameter sizes (580.178.04 vs 620.73.04):
 * - DP_GET_CAPS (0x00731369): 60 B on R580, 64 B on GMCAPI/R620+ (ctrl0073dp.h:1725-1745).
 * - SYSTEM_GET_ACTIVE (0x0073010c): 16 B on R580, 20 B on GMCAPI/R620+ (ctrl0073system.h:664-670).
 */
#define NV0073_DP_GET_CAPS_SIZE_580           60U
#define NV0073_DP_GET_CAPS_SIZE_620           64U
#define NV0073_SYSTEM_GET_ACTIVE_SIZE_580     16U
#define NV0073_SYSTEM_GET_ACTIVE_SIZE_620     20U

/* NV0073 DP 1.4a DSC / FEC / AUX constants (ogkm-620.73.04 ctrl0073dp.h & dpcd14.h). */
#define NV0073_DP_CMD_ENABLE_FEC_TRUE         (1U << 15)
#define NV0073_DP_CMD_DISABLE_DOWNSPREAD      (1U << 2)
#define NV0073_DP_CMD_USE_DOWNSPREAD_FORCE    (1U << 8)
/* ctrl0073dp.h:486-489 (12:11) & :2938-2941 (20:19): fake LT programs enough
 * SOR hardware to prevent an EVO hang when leaving flush mode on an active head. */
#define NV0073_DP_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION   (1U << 11)
#define NV0073_DP_CMD_TRAIN_PHY_REPEATER      (1U << 13)
#define NV0073_DP_CMD_FALLBACK_CONFIG         (1U << 14)
#define NV0073_DP2X_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION (1U << 19)
#define NV0073_DP_ERR_ENABLE_FEC              (1U << 7)
#define NV0073_DP_AUXCH_CMD_NATIVE_WRITE      0x08U
#define NV0073_DP_AUXCH_CMD_NATIVE_READ       0x09U
#define NV_ERR_NO_MEMORY                      0x00000051U
#define NV_ERR_BUSY_RETRY                     0x00000003U
#define NV_ERR_TIMEOUT                        0x00000065U
#define NV_ERR_TIMEOUT_RETRY                  0x00000066U
#define NV_DPCD_REV                           0x00000U
#define NV_DPCD_MAX_LINK_RATE                 0x00001U
#define NV_DPCD_MAIN_LINK_CODING_CAP          0x00006U
#define NV_DPCD_MAX_LANE_COUNT                0x00002U
#define NV_DPCD14_TRAINING_AUX_RD_INTERVAL    0x0000eU
#define NV_DPCD14_EXTENDED_RX_CAP_BIT         0x80U
#define NV_DPCD14_EXTENDED_REV                0x02200U
#define NV_DPCD14_EXTENDED_MAX_LINK_RATE      0x02201U
#define NV_DPCD14_LTTPR_REV                   0xf0000U
#define NV_DPCD14_DSC_CAPS_BASE               0x00060U
#define NV_DPCD14_DSC_CAPS_LEN                16U
#define NV_DPCD14_FEC_CAPABILITY              0x00090U
#define NV_DPCD14_FEC_CONFIGURATION           0x00120U
#define NV_DPCD14_DSC_ENABLE                  0x00160U
#define NV_DPCD20_MAIN_LINK_CODING_CAP        0x02206U
#define NV_DPCD20_128B_132B_LINK_RATES        0x02215U

/* NV0073_CTRL_SPECIFIC_GET_CONNECTOR_DATA type encodings. */
#define NV0073_CONN_TYPE_VGA      0x00U
#define NV0073_CONN_TYPE_DVI_I    0x30U
#define NV0073_CONN_TYPE_DVI_D    0x31U
#define NV0073_CONN_TYPE_DP_EXT   0x46U
#define NV0073_CONN_TYPE_DP_INT   0x47U
#define NV0073_CONN_TYPE_HDMI_A   0x61U
#define NV0073_CONN_TYPE_HDMI_C   0x63U

/* NvDisplay BAR0 user-area bases & pushbuffer ring constants (REA nv-modeset-kernel.o_binary). */
#define NV_UDISP_NVDISP_CORE_BASE      0x00680000U
#define NV_UDISP_NVDISP_NONCORE_BASE   0x0068f000U
#define NV_UDISP_CHANNEL_STRIDE        0x00001000U
#define NVDISP_PB_RING_BYTES           0x00001000U
#define NVDISP_PB_PUT_LIMIT            0x00000fd0U
#define NVDISP_PB_JUMP_0               0x20000000U

/* Exact NvDisplay Core / Window / CursorImm method byte offsets (580.178.04 REA). */
#define NVDISP_CORE_UPDATE             0x0200U
#define NVDISP_CORE_SET_INTERLOCK_FLAGS 0x0218U
#define NVDISP_CORE_SET_WINDOW_INTERLOCK_FLAGS 0x021cU
#define NVDISP_CORE_SOR_SET_CTRL_BASE  0x0300U
#define NVDISP_SOR_NONE                0xffffffffU
#define NVDISP_CORE_WIN_SET_CTRL_BASE  0x1000U
#define NVDISP_CORE_WIN_FMT_BOUNDS_OFF 0x0004U
#define NVDISP_CORE_WIN_MAX_SCALE_OFF  0x000cU
#define NVDISP_CORE_WIN_USAGE_BOUNDS_OFF 0x0010U
#define NVDISP_CORE_HEAD_BASE          0x2000U
#define NVDISP_HEAD_SET_CONTROL_OR     0x0004U
#define NVDISP_HEAD_SET_CONTROL        0x0008U
#define NVDISP_HEAD_SET_PCLK_FREQ      0x000cU
#define NVDISP_HEAD_SET_OUTPUT_SCALER  0x0014U
#define NVDISP_HEAD_SET_PCLK_CFG       0x001cU
#define NVDISP_HEAD_SET_DISPLAY_ID0    0x0020U
#define NVDISP_HEAD_SET_PCLK_MAX       0x0028U
#define NVDISP_HEAD_SET_MAX_OUT_SCALE  0x002cU
#define NVDISP_HEAD_SET_USAGE_BOUNDS   0x0030U
#define NVDISP_HEAD_SET_VP_POINT_IN    0x0048U
#define NVDISP_HEAD_SET_VP_SIZE_IN     0x004cU
#define NVDISP_HEAD_SET_VP_SIZE_OUT    0x0058U
#define NVDISP_HEAD_SET_VP_OUT_ADJUST  0x005cU
#define NVDISP_HEAD_SET_RASTER_SIZE    0x0064U
#define NVDISP_HEAD_SET_RASTER_SYNC    0x0068U
#define NVDISP_HEAD_SET_RASTER_BLK_END 0x006cU
#define NVDISP_HEAD_SET_RASTER_BLK_ST  0x0070U
#define NVDISP_HEAD_SET_CTX_CURSOR0    0x0088U
#define NVDISP_HEAD_SET_CTX_CURSOR1    0x008cU
#define NVDISP_HEAD_SET_OFF_CURSOR0    0x0090U
#define NVDISP_HEAD_SET_OFF_CURSOR1    0x0094U
#define NVDISP_HEAD_SET_STORAGE_CURSOR 0x0098U
#define NVDISP_HEAD_SET_CTRL_CURSOR    0x009cU
#define NVDISP_HEAD_SET_CTRL_CURSOR_COMP 0x00a0U
#define NVDISP_HEAD_SET_PCLK_FREQ_HI   0x00c0U
#define NVDISP_HEAD_SET_PCLK_MAX_HI    0x00c4U
#define NVDISP_HEAD_SET_CUR_ADDR_HI    0x0170U
#define NVDISP_HEAD_SET_CUR_ADDR_LO    0x0178U
#define NVDISP_HEAD_SET_MIN_FRAME_IDLE 0x0218U
#define NVDISP_HEAD_SET_DSC_CONTROL    0x02d4U
#define NVDISP_HEAD_SET_DSC_PPS_CTRL   0x02d8U
#define NVDISP_HEAD_SET_DSC_PPS_HEAD   0x02dcU
#define NVDISP_HEAD_SET_DSC_PPS_DATA0  0x02e0U
#define NVDISP_HEAD_DSC_PPS_DWORDS     32U
#define NVDISP_HEAD_SET_HBLANK_DELAY   0x0364U
#define NVDISP_SCALE_FACTOR_1X_XY      0x04000400U

#define NVDISP_SOR_PROTO_SINGLE_TMDS_A 0x1U
#define NVDISP_SOR_PROTO_SINGLE_TMDS_B 0x2U
#define NVDISP_SOR_PROTO_DUAL_TMDS     0x5U
#define NVDISP_SOR_PROTO_DP_A          0x8U
#define NVDISP_SOR_PROTO_DP_B          0x9U
#define NVDISP_SOR_PROTO_HDMI_FRL      0xcU

#define NV_RS_OR_TYPE_DAC              1U
#define NV_RS_OR_TYPE_SOR              2U
#define NV_RS_OR_TYPE_PIOR             3U
#define NV_RS_OR_TYPE_DSI              5U
#define NV_RS_OR_PROTO_SOR_LVDS_CUSTOM 0U

#define NVDISP_WIN_UPDATE              0x0200U
#define NVDISP_WIN_SET_SIZE            0x0224U
#define NVDISP_WIN_SET_STORAGE         0x0228U
#define NVDISP_WIN_SET_PARAMS          0x022cU
#define NVDISP_WIN_SET_PLANAR_STRG0    0x0230U
#define NVDISP_WIN_SET_CTX_DMA_ISO0    0x0240U
#define NVDISP_WIN_SET_OFFSET_ISO0     0x0260U
#define NVDISP_WIN_SET_POINT_IN0       0x0290U /* NVC37E..NVCC7E_SET_POINT_IN(0): (y << 16) | x */
#define NVDISP_WIN_SET_CROPPED_SIZE_IN 0x0298U
#define NVDISP_WIN_SET_SIZE_OUT        0x02a4U
#define NVDISP_WIN_SET_CONTROL         0x0308U
/* NVC37E/NVC67E/NVC97E_SET_PRESENT_CONTROL (0x0308):
 * bits [3:0] = MIN_PRESENT_INTERVAL, bits [6:4] = BEGIN_MODE (0=NON_TEARING, 1=IMMEDIATE). */
#define NVDISP_WIN_PRESENT_CTRL_NON_TEARING 0x00000001U
#define NVDISP_WIN_PRESENT_CTRL_IMMEDIATE   (1U << 4)
#define NVDISP_WIN_SET_SURF_HI_ISO0    0x0658U
#define NVDISP_WIN_SET_SURF_LO_ISO0    0x0670U
/* A window channel's 4 KiB user area is 2 KiB of assembly state (what was pushed), then 2 KiB of armed
 * state (what the display uses): 580.178.04 kern_disp_0300.c:233-236. */
#define NVDISP_WIN_ARMED               0x0800U
/* Window ring space that a commit reserves. A window-off before a detach reserves the same: a detach in the middle of
 * a modeset must not use up the space of the flip that follows it. */
#define NVDISP_WIN_COMMIT_BYTES        128U

/* Standard DRM fourcc codes (inline so nvidia_rs_modeset.ko has zero DRM dependency). */
#define NV_FOURCC(a, b, c, d) \
	((u32)(a) | ((u32)(b) << 8) | ((u32)(c) << 16) | ((u32)(d) << 24))
#define NV_DRM_FMT_RGB565        NV_FOURCC('R', 'G', '1', '6')
#define NV_DRM_FMT_ARGB8888      NV_FOURCC('A', 'R', '2', '4')
#define NV_DRM_FMT_XRGB8888      NV_FOURCC('X', 'R', '2', '4')
#define NV_DRM_FMT_ABGR8888      NV_FOURCC('A', 'B', '2', '4')
#define NV_DRM_FMT_XBGR8888      NV_FOURCC('X', 'B', '2', '4')
#define NV_DRM_FMT_ABGR2101010   NV_FOURCC('A', 'B', '3', '0')
#define NV_DRM_FMT_XBGR2101010   NV_FOURCC('X', 'B', '3', '0')
#define NV_DRM_FMT_ABGR16161616F NV_FOURCC('A', 'B', '4', 'H')
#define NV_DRM_FMT_XBGR16161616F NV_FOURCC('X', 'B', '4', 'H')

/* RM handles allocated per display device. */
#define NV_KMS_H_CLIENT_BASE     0xc1d00000U
#define NV_KMS_H_DEVICE          0x00080001U
#define NV_KMS_H_SUBDEVICE       0x00080002U
#define NV_KMS_H_DISP_COMMON     0x00080003U
#define NV_KMS_H_NVDISPLAY       0x00080004U
#define NV_KMS_H_SF_USER         0x00080005U
#define NV_KMS_H_HOTPLUG_EVENT   0x00080006U
#define NV_KMS_H_CORE_PB_MEM     0x00080008U
#define NV_KMS_H_CORE_PB_CTX     0x00080009U
#define NV_KMS_H_WIN_PB_MEM_BASE 0x00080010U
#define NV_KMS_H_WIN_PB_CTX_BASE 0x00080018U
#define NV_KMS_H_CORE_CH         0x00080020U
#define NV_KMS_H_WIN_CH_BASE     0x00080030U
#define NV_KMS_H_CURSOR_CH_BASE  0x00080040U
#define NV_KMS_H_CRC_MEM_BASE    0x00080050U
#define NV_KMS_H_CRC_CTX_BASE    0x00080058U
#define NVDISP_HEAD_SET_CONTEXT_DMA_CRC 0x0180U
#define NVDISP_HEAD_SET_CRC_CONTROL     0x0184U
#define NV_KMS_H_FB_MEM_BASE     0x00090000U
#define NV_KMS_H_FB_CTX_BASE     0x000a0000U
#define NV_KMS_H_SYNC_PB_MEM     0x0040U
#define NV_KMS_H_SYNC_PB_CTX     0x0041U

#define NVDISP_NOTIFIER_SIZE     0x1000U
#define NVDISP_CORE_SET_CONTEXT_DMA_NOTIFIER 0x0208U
/* NVC37D_SET_NOTIFIER_CONTROL: OFFSET 11:4 (16-byte units), NOTIFY 12:12, MODE 0:0 (WRITE = 0). */
#define NVDISP_CORE_SET_NOTIFIER_CONTROL 0x020CU
#define NVDISP_NOTIFIER_CONTROL_NOTIFY_ENABLE (1U << 12)
#define NVDISP_NOTIFIER_SLOTS    (NVDISP_NOTIFIER_SIZE / 16U)
/* Ring room of kms_core_update_sync(): nine methods on C9+, seven before. */
#define KMS_CORE_SYNC_BYTES      72U
/* Blackwell C9+ Core channel notifier surface address: the same surface the C3..C7 classes take as
 * a ctxdma handle is a 64-bit address split over two methods
 * (EvoSetCoreNotifierSurfaceAddressAndControlC9), the split CoreEncoder::set_notifier() in
 * src/nvidia/src/gpu/nvdisp_pushbuf.rs emits. */
#define NVDISP_CORE_SET_NOTIFIER_ADDR_HI 0x0260U
#define NVDISP_CORE_SET_NOTIFIER_ADDR_LO 0x0264U
/* Blackwell C9+ surface address LO flags: aperture bits [3:2] plus VALID.  The notifier buffer is
 * dma-coherent system memory, so it carries the coherent system memory aperture. */
#define NVDISP_C9_ADDR_APERTURE_SYSMEM_COH 0x0000000cU
#define NVDISP_C9_ADDR_VALID               0x00000001U
#define NVDISP_CORE_WIN_ROTATED_FMT_BOUNDS_OFF 0x0008U

/* NV50VAIO_CHANNELDMA_ALLOCATION_PARAMETERS (40 bytes, REA RmAllocEvoChannel). */
struct nvdisp_dma_ch_alloc_params {
	u32 channel_instance;
	u32 h_object_buffer;
	u32 h_object_notify;
	u32 offset;
	u64 p_control;
	u32 flags;
	u32 initial_get_put_offset;
	u32 h_object_error;
	u32 pad;
};

/* NV50VAIO_CHANNELPIO_ALLOCATION_PARAMETERS (16 bytes, REA nvAllocCursorEvo). */
struct nvdisp_pio_ch_alloc_params {
	u32 channel_instance;
	u32 h_object_notify;
	u64 p_control;
};

/* Exact rm_kernel_rmapi_op command wrappers (580.178.04 `rm_kernel_rmapi_op`:
 * op=0x15 carries 48-byte NVOS64_PARAMETERS with `status` at +0x28). */
struct nv_rm_op_alloc_cmd {
	u32 op;
	u32 pad;
	u32 h_root;
	u32 h_parent;
	u32 h_new;
	u32 h_class;
	u64 p_alloc_params;
	u64 p_rights_requested;
	u32 params_size;
	u32 flags;
	u32 status;
	u32 pad2;
};

struct nv_rm_op_control_cmd {
	u32 op;
	u32 pad;
	u32 h_client;
	u32 h_object;
	u32 cmd;
	u32 flags;
	u64 params;
	u32 params_size;
	u32 status;
};

struct nv_rm_op_dup_cmd {
	u32 op;
	u32 pad;
	u32 h_client;
	u32 h_parent;
	u32 h_object;
	u32 h_client_src;
	u32 h_object_src;
	u32 flags;
	u32 status;
	u32 pad2;
};

/* Exact NV0073 parameter structs matching 580.178.04 control_table.rs. */
struct nv0073_get_num_heads_params {
	u32 sub_device_instance;
	u32 flags;
	u32 num_heads;
};

struct nv0073_get_supported_params {
	u32 sub_device_instance;
	u32 display_mask;
	u32 display_mask_ddc;
};

/* NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_PARAMS (0x00730108, 16 bytes, REA nvRmGetConnectedDpys). */
struct nv0073_get_connect_state_params {
	u32 sub_device_instance;
	u32 flags;
	u32 display_mask;
	u32 retry_time_ms;
};

struct nv0073_specific_get_type_params {
	u32 sub_device_instance;
	u32 display_id;
	u32 display_type;
};

struct nv0073_specific_get_edid_v2_params {
	u32 sub_device_instance;
	u32 display_id;
	u32 buffer_size;
	u32 flags;
	u8  edid_buffer[NV_RS_KMS_EDID_MAX_BYTES];
};

/* NV0073_CTRL_SPECIFIC_GET_CONNECTOR_DATA_PARAMS (0x00730250, 72 bytes, REA nvRmAllocDisplays). */
struct nv0073_connector_entry {
	u32 index;
	u32 type;
	u32 location;
};

struct nv0073_specific_get_connector_data_params {
	u32 sub_device_instance;
	u32 display_id;
	u32 flags;
	u32 ddc_partners;
	u32 count;
	struct nv0073_connector_entry data[4];
	u32 platform;
};

struct nv0073_dfp_get_info_params {
	u32 sub_device_instance;
	u32 display_id;
	u32 flags;
	u32 flags2;
};

/* Valid 128-byte VESA EDID 1.4 block for virtual/headless display testing (1920x1080@60). */
static const u8 nv_rs_virtual_edid[128] = {
#include "virtual_edid.inc"
};

struct nv_rs_kms_mem_entry {
	struct list_head link;
	struct nv_rs_kms_memory mem;
	u64 export_token;
	u32 fb_slot;
	u8 scanout_vram_valid;
	u32 unconfirmed_ctxdma_handle;
	struct sg_table *sysmem_dma_sgt;
	struct device *sysmem_dma_dev;
	bool exported;
	/* Off its device's mem_list (kms_disown_memory): only its host backing is left, freed by
	 * kms_free_memory() without a device. Under nv_rs_kms_lock. */
	bool disowned;
	/* Disowned with a scanout DMA mapping whose RM free was not confirmed: the mapping and its pages have
	 * two owners, the device's retained-memory list (then its retained session) for the RM side and the
	 * DRM consumer for the pages. `rm_pending` holds until the client's free is confirmed
	 * (kms_release_retained_mem_list), `consumer_held` until the consumer's final kms_free_memory(); the
	 * one that clears the last of them frees the backing. `link` is the RM side's then. Under
	 * nv_rs_kms_disowned_lock. */
	bool dma_unconfirmed;
	bool rm_pending;
	bool consumer_held;
	/* Filled only when this module unloads with the entry still retained (kms_park_retained_mem_list):
	 * the core module then owns the backing and the entry's allocation, and frees both. */
	struct nv_rs_modeset_sysmem_park park;
	/* Intrusive zero-allocation deferred BAR1 ref release (under kms_deferred_put_lock). */
	struct list_head bar1_put_link;
	struct nv_rs_kms_device *bar1_put_dev;
	unsigned int bar1_deferred_puts;
	bool bar1_put_queued;
	u32 quarantine_gpu_id;
	u32 quarantine_h_client;
};

static DEFINE_SPINLOCK(nv_rs_kms_disowned_lock);

#define NV_SEMSURF_CMD_REF_MEMORY        0x00da0001U
#define NV_SEMSURF_CMD_REGISTER_WAITER   0x00da0003U
#define NV_SEMSURF_CMD_SET_VALUE         0x00da0004U
#define NV_SEMSURF_CMD_UNREGISTER_WAITER 0x00da0005U
#define NV_RM_STATUS_ALREADY_SIGNALLED   0x0000007bU

/* Exact NVOS10_EVENT_KERNEL_CALLBACK_EX layout read by nvidia_rs.ko's
 * read_kernel_callback_ex() (rmapi_memory.rs) and dispatched by ga10x_events.rs. */
struct nv_rs_rm_kernel_cb_ex {
	void (*func)(void *arg, void *data, u32 h_event, u32 data_val, u32 status);
	void *arg;
};

struct nv_rs_kms_semsurf_waiter {
	struct list_head link;
	struct nv_rs_kms_semsurf *ss;
	struct nv_rs_rm_kernel_cb_ex kcb;
	refcount_t refs;
	unsigned long id;
	u64 index;
	u64 wait_value;
	u64 post;
	nv_rs_kms_semsurf_cb_t cb;
	void *ctx;
	bool armed;
	bool rm_backed;
};

static atomic_long_t nv_rs_kms_waiter_id_gen = ATOMIC_LONG_INIT(0);

struct nv_rs_kms_semsurf {
	spinlock_t lock;
	u64 *values;
	u64 count;
	u32 rm_client;
	u32 rm_semsurf_handle;
	u32 rm_sem_mem_handle;
	u32 rm_max_mem_handle;
	struct list_head waiters;
	struct nv_rs_kms_semsurf_waiter *last_advance;
};

struct nv_rs_modeset_file;

struct nv_rs_vblank_waiter {
	struct list_head link;
	struct nv_rs_modeset_file *owner_file;
	u32 owner_device_handle;
	struct file *ev_filp;
	u64 arm_seq;
	bool is_hw;
};

/* Bitmask of pending per-head audio teardown controls retained across retries. */
#define NV_KMS_AUDIO_CLEANUP_ELD        (1U << 0)
#define NV_KMS_AUDIO_CLEANUP_MUTE       (1U << 1)
#define NV_KMS_AUDIO_CLEANUP_DP_DISABLE (1U << 2)

struct nv_rs_kms_head_state {
	struct nv_rs_kms_device *dev;
	u32 head;
	u8  active;
	atomic_t vblank_enabled;
	atomic_t hw_vblank_seen;
	u32 dpy_id;
	u32 vblank_seq;
	u64 virt_vblank_seq;	/* 64-bit semaphore count on virtual heads */
	u64 sem_hw_seq;		/* last hw_vblank_seq processed for semaphore controls */
	u32 flip_seq;
	u32 lut_seq;
	u32 cursor_surface_handle;
	s32 cursor_x;
	s32 cursor_y;
	s32 layer_x;
	s32 layer_y;
	int vblank_irq_slot;
	bool vblank_irq_armed;	/* the GPU raises this head's vblank IRQ; a slot alone does not say so */
	struct delayed_work vblank_work;
	/* Platform heads only. Both fields are protected by vblank_work_lock. */
#if defined(KBUILD_MODNAME) && !defined(NV_RS_GPL_HRTIMER)
	struct timer_list virtual_timer;
#else
	struct hrtimer virtual_timer;
#endif
	u64 virtual_deadline_ns;
	u64 virtual_period_ns;
	/* Nonzero when an older NVKMS one-shot precedes the next DRM frame. */
	u64 virtual_next_frame_ns;
	struct list_head vblank_waiters;
	atomic_t vblank_waiters_count;
	atomic64_t hw_vblank_seq;
	spinlock_t vblank_work_lock;
	struct mutex vblank_deliver_lock;
	struct nv_rs_kms_mode_timings mode;
	/* Last programmed hardware display state so page flips skip full modeset/link training. */
	bool hw_active;
	u32  hw_dpy_id;
	u32  hw_sor; /* NVDISP_SOR_NONE: another head has taken the SOR this head had */
	u32  hw_sor_proto;
	u64  hw_cursor_handle_id;
	u32  hw_cursor_w;
	bool hw_10bpc; /* Actual programmed output depth after kms_validate_output_bpc_locked */
	/* The last window update sent turned the window off. False = it may hold a surface, also one from
	 * before this driver. */
	bool hw_win_off;
	bool hw_win_off_unconfirmed; /* sent, but not seen to take effect: the window may still show the old surface */
	struct nv_rs_kms_mode_timings hw_mode;
	/* Per-head DP 1.4a DSC state (stored in head_state to keep kernel stack tiny). */
	bool hw_detach_pending;          /* Core disable timed out; force quiesce + full modeset */
	bool hw_disable_cleanup_pending; /* Core detach confirmed; retry DSC teardown + DPMS off only */
	u32  hw_pending_cleanup_dpy_mask;/* Attempted displays needing DSC teardown retry */
	bool hw_dsc_enabled;
	struct nv_rs_dp_dsc_plan hw_dsc_plan;
	struct nv_rs_dp_dsc_plan pending_dsc_plan;
	/* Per-head NVDisplay CRC32 DMA notifier (clc37dcrcnotif.h / nvkms-dma.c). */
	struct nv_rs_modeset_dma_buf crc_notifier_buf;
	u32 crc_notifier_ctxdma;
	bool crc_notifier_ready;
	bool crc_stop_pending;	/* a CRC stop update did not latch; capture may still be armed */
	/* Per-head HDMI/DP HDA audio ELD state (nvkms-hdmi.c). */
	bool hw_audio_active;
	u32  hw_audio_dpy_id;
	u32  hw_audio_conn_type;
	u8   hw_audio_eld[NV_RS_KMS_ELD_MAX_BYTES];
	u8   hw_audio_eld_len;
	u8   hw_audio_max_freq;
	u32  hw_audio_cleanup_mask;
	u32  hw_audio_cleanup_dpy_id;
	u32  hw_audio_cleanup_conn_type;
};

/* Unconfirmed display session resources and unquiesced DSC cleanup bits
 * retained when root RM FREE fails at final close, so neither channel DMA
 * buffers nor sink DSC teardown run until RM confirms teardown of h_client. */
struct nv_rs_kms_retained_session {
	struct list_head link;
	struct list_head retiring_link;
	bool retiring;
	u64 seq;
	u32 gpu_id;
	u64 dma_session_id;
	u32 h_client;
	u32 unquiesced_sink_mask;
	u32 unquiesced_fec_mask;
	u32 unquiesced_fec_ready_mask;
	struct nv_rs_modeset_dma_buf core_pb;
	struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
	struct nv_rs_modeset_dma_buf crc_notifier_buf[NV_RS_KMS_MAX_HEADS];
	struct list_head retained_mem_list;
};

struct nv_rs_kms_device {
	struct list_head link;
	struct list_head closing_link;
	u32 refcount;
	u32 gpu_id;
	u64 dma_session_id;
	u32 h_client;
	bool perm_rm_inst_latched;
	u32 perm_rm_inst;
	bool rm_open;
	bool rm_open_lendable;	/* an idle sleep may lend its runtime PM reference */
	/* The removal of the GPU instance this device was opened on has begun: set by kms_set_gpu_removing for a listed
	 * device, or when the device is listed after a removal that began during its creation (kms_open_device,
	 * nv_rs_kms_creating). Never cleared: a probe that brings the GPU back gets a new device. Under nv_rs_kms_lock. */
	bool removing;
	bool is_placeholder;
	bool rm_disp_ready;
	bool hw_channels_ready;
	/* The core channel object exists, whether or not its initialization
	 * batch completed.  Teardown must free it either way: leaving it to the
	 * client cascade is exactly what wedged the display engine. */
	bool core_ch_ready;
	bool has_physical_connectors;
	u32 dp_dpy_mask;                 /* DP/eDP displayIds from the last connector probe */
	u32 edp_dpy_mask;                /* eDP displayIds from the last connector probe */
	u32 dp_link_down_mask;           /* DP/eDP displayIds powered down by DPMS (nv_rs_dp_sink_lock) */
	u32 hdmi_dpy_mask;               /* HDMI displayIds from the last connector probe */
	u32 hdmi_pending_disable_mask;   /* HDMI displayIds with unconfirmed rollback SET_HDMI_ENABLE(0) */
	bool connector_probe_ok;
	bool dp_manual_enabled;
	bool dp_uhbr_capable;
	/* Per-display sink caps. Refreshed on probe and hotplug; atomic_check
	 * and link training read this and do not issue AUX. */
	struct nv_rs_kms_dp_sink dp_sink[32];
	struct nv_rs_kms_hdmi_sink hdmi_sink[32];
	/* Observation generation from the connection sample. A later sample
	 * bumps this under conn_probe_lock; a store with an older gen is dropped.
	 * hdmi_sink_gen records the generation stored into hdmi_sink[idx]. */
	u32 dp_sink_gen[32];
	u32 hdmi_sink_gen[32];
	struct nv_rs_kms_gpu_caps caps;
	bool notify_ready;
	void __iomem *disp_bar0;
	/* BAR0 window over the NVDISP front end (0x610000..0x640000).  Diagnostic
	 * mapping: the FE registers show whether the raster and the push-buffer
	 * client are still armed when we hand the engine back.  At teardown,
	 * FE_PBCLIENT (0x10010/0x10014) stays live through detach_pushbuf and
	 * RmFree, then is saved (SD-98) and cleared before pushbuffer DMA is freed. */
	void __iomem *disp_fe;
	struct nv_rs_modeset_dma_buf core_pb;
	u32 core_put;
	struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
	u32 win_put[NV_RS_KMS_MAX_HEADS];
	bool win_ready[NV_RS_KMS_MAX_HEADS];
	bool cursor_ready[NV_RS_KMS_MAX_HEADS];
	u32 num_heads;
	u32 boot_display_mask;
	/* Captured before the first KMS client. Zero means no unique DP owner. */
	u32 ca_boot_dpy, ca_boot_head, ca_boot_sor;
	u32 dsc_teardown_sink_mask;      /* displayId bits needing DPCD 0x00160 = 0 */
	u32 dsc_teardown_fec_mask;       /* displayId bits needing DP_CONFIGURE_FEC(false) */
	u32 dsc_teardown_fec_ready_mask; /* displayId bits needing DPCD 0x00120 = 0 */
	u32 dsc_teardown_sleep_mask;     /* displayId bits needing post-teardown D3/eDP sleep restore */
	u32 dsc_disconnected_mask;       /* displayId bits confirmed disconnected by probe */
	u64 dsc_teardown_gen;            /* bumped under nv_rs_kms_lock on cleanup/reuse */
	struct mutex conn_probe_lock;    /* serializes RM GET_CONNECT_STATE sample + publish */
	struct nv_rs_kms_retained_session *session_retention;
	/* Intrusive zero-allocation deferred BAR1 ref release (under kms_deferred_put_lock). */
	struct list_head bar1_put_link;
	unsigned int bar1_deferred_puts;
	bool bar1_put_queued;
	int hotplug_irq_slot;
#ifdef KBUILD_MODNAME
	struct delayed_work hotplug_work;
#else
	struct work_struct hotplug_work;
#endif
	atomic_t hotplug_dpy_mask;       /* plug mask not yet taken by hotplug_work */
	atomic_t dp_unplug_seq[32];      /* per-displayId unplug sequence bumped on unplug IRQs */
	struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
	struct list_head mem_list;
	spinlock_t retained_mem_lock;
	struct list_head retained_mem_list;
	/* nv_rs_kms_vblank_sem.dev_link, under nv_rs_kms_lock */
	struct list_head vblank_sem_list;
	atomic_t vblank_sem_count;
	struct nv_rs_modeset_dma_buf notify_pb;
	u32 notify_slot; /* the 16-byte notifier of the next synchronous core update (kms_core_update_sync) */
	u64 bar1_revoke_epoch;
	u64 bar1_restore_pass;
	struct nv_rs_kms_mem_entry *bar1_restore_next;
	bool bar1_restore_done;
	bool bar1_restore_retry_needed;
	struct ida fb_slot_ida;
	struct mutex scanout_bind_lock;
	bool bar1_quiesced;
	/* Serializes hardware head commits per GPU so a slow commit / Core wait
	 * on one GPU never blocks global nv_rs_kms_lock or other GPUs (#1650).
	 * Lock order: nv_rs_kms_open_lock -> dev->commit_lock -> nv_rs_kms_lock. */
	struct mutex commit_lock;
	/* One per displayId bit (kms_dp_aux_mutex), held across a whole AUX sequence of that output: capability
	 * refresh, link training with its DSC/FEC enable, DSC/FEC teardown, EDID read. Never two at once.
	 * Lock order: nv_rs_kms_open_lock -> commit_lock -> dp_aux_lock -> conn_probe_lock ->
	 * nv_rs_kms_lock -> nv_rs_dp_sink_lock. Training can hold it for over a second, so no IRQ thread takes it.
	 * stock divergence SD-44: stock holds one nvkms_lock for all outputs. */
	struct mutex dp_aux_lock[32];
};

static DEFINE_MUTEX(nv_rs_kms_open_lock);
static DEFINE_MUTEX(nv_rs_kms_lock);
/* Sink slots are read from kms_validate_mode(), which already holds nv_rs_kms_lock.
 * A second lock on that mutex would deadlock, so the cache has its own. */
static DEFINE_MUTEX(nv_rs_dp_sink_lock);
/*
 * Module-wide lock guarding Rust NVKMS global state tables (OwnershipTable,
 * SurfaceRegistry, PermissionTable, DeferredFifoRegistry, SwapGroupRegistry,
 * DisplayControlState).
 * Lock ordering: nv_rs_modeset_owner_lock -> f->lock -> nv_rs_kms_lock.
 * kms_close_device() is ALWAYS invoked with none of these locks held.
 */
static DEFINE_MUTEX(nv_rs_modeset_owner_lock);
/* Lock order: nv_rs_drm_lifecycle_rwsem (outer, probe/remove/suspend/resume) ->
 * nv_rs_drm_cbs_rwsem (inner, vblank/hotplug). Splitting lifecycle from vblank
 * prevents cancel_delayed_work_sync() in gpu_remove -> kms_close_device from
 * deadlocking against kms_vblank_work_fn() when kms_set_drm_callbacks(NULL) is
 * waiting for a write lock. */
static DECLARE_RWSEM(nv_rs_drm_lifecycle_rwsem);
static DECLARE_RWSEM(nv_rs_drm_cbs_rwsem);
static LIST_HEAD(nv_rs_kms_devices);
static DEFINE_SPINLOCK(nv_rs_kms_closing_lock);
static LIST_HEAD(nv_rs_kms_closing_devices);
static DECLARE_WAIT_QUEUE_HEAD(nv_rs_kms_close_wq);
#define NV_RS_KMS_MAX_RETAINED_DSC 32U
struct nv_rs_kms_retained_dsc_cleanup {
	bool active;
	u32 gpu_id;
	u32 sink_mask;
	u32 fec_mask;
	u32 fec_ready_mask;
};
static struct nv_rs_kms_retained_dsc_cleanup
	nv_rs_retained_dsc_cleanups[NV_RS_KMS_MAX_RETAINED_DSC];

/* The display engine's instance-memory pointer, FE registers 0x610010 (enable and
 * aperture) and 0x610014 (address >> 16), as RM left it.  RM programs them once, at
 * GPU state init, through NV2080_CTRL_CMD_INTERNAL_DISPLAY_WRITE_INST_MEM
 * (620.85.02 disp_inst_mem.c:362-399 instmemStateInitLocked), and never on a channel
 * allocation.  Teardown stops the FE by clearing both, so the next display session on
 * the same GPU writes back what RM had there; without it the new core channel never
 * reads its push buffer.  Stored in nvidia_rs.ko per GPU so it survives unloading and
 * reloading nvidia_rs_modeset while GSP-RM stays live, and cleared on GPU remove,
 * PM suspend, or FLR.  stock divergence SD-98. */
struct nv_rs_kms_saved_instmem {
	u32 cfg;
	u32 addr;
};

static void kms_save_disp_instmem(u32 gpu_id, u32 cfg, u32 addr)
{
	if (cfg == 0U)
		return;
	if (!nv_rs_modeset_save_disp_instmem(gpu_id, cfg, addr))
		pr_warn("nvidia_rs_modeset: no slot to keep the display instance memory pointer of gpu_id=%u\n",
			gpu_id);
}

/* Writes back the pointer kms_save_disp_instmem() kept, when both registers still
 * read 0 (the value teardown left).  Anything else came from RM and is left alone. */
static void kms_restore_disp_instmem(struct nv_rs_kms_device *dev)
{
	struct nv_rs_kms_saved_instmem saved = { 0 };

	if (!dev->disp_fe)
		return;
	if (!nv_rs_modeset_get_disp_instmem(dev->gpu_id, &saved.cfg, &saved.addr))
		return;
	if (readl(dev->disp_fe + 0x10010U) != 0U || readl(dev->disp_fe + 0x10014U) != 0U)
		return;
	/* Address first, so the enable bit never points the engine at address 0. */
	writel(saved.addr, dev->disp_fe + 0x10014U);
	writel(saved.cfg, dev->disp_fe + 0x10010U);
	pr_info("nvidia_rs_modeset: display instance memory pointer restored: cfg 0x%08x addr 0x%08x\n",
		readl(dev->disp_fe + 0x10010U), readl(dev->disp_fe + 0x10014U));
}
static LIST_HEAD(nv_rs_retained_session_list);
static LIST_HEAD(nv_rs_kms_retiring_sessions);
static atomic64_t nv_rs_retire_seq_gen = ATOMIC64_INIT(0);
static atomic64_t nv_rs_kms_handle_gen = ATOMIC64_INIT(1);
static struct nv_rs_kms_drm_callbacks nv_rs_drm_cbs;
static bool nv_rs_drm_cbs_set;
static struct workqueue_struct *nv_rs_kms_wq;

/*
 * GPUs whose removal has begun (nv_rs_ms_cb_remove) and that no probe has brought back: no new KMS device is opened
 * for them. Their live devices carry the mark themselves (nv_rs_kms_device::removing), so no further reference to
 * one is handed out, by an open or by an ioctl's temporary hold, whatever happens to this table. The removal itself
 * retires every modeset file's reference (nv_rs_modeset_revoke_gpu_devices); the DRM device gives its own back when
 * it is unplugged (nv_rs_drm_detach_kms). Under nv_rs_kms_lock.
 */
static u32 nv_rs_kms_removing_gpus[NV_RS_KMS_MAX_GPUS];
static u32 nv_rs_kms_removing_count;

/*
 * The device kms_open_device is creating, from its decision to create one (under nv_rs_kms_lock, after the removal
 * check) until it is listed or dropped. There is at most one: creation runs under nv_rs_kms_open_lock. A removal of
 * its GPU that begins meanwhile cannot mark it on the device list, so it marks it here, and the open carries the mark
 * into the device when it lists it. This holds when a probe has brought the GPU back by then and cleared its entry
 * in the removal table: the device belongs to the removed instance either way. Under nv_rs_kms_lock.
 */
static bool nv_rs_kms_creating;
static u32 nv_rs_kms_creating_gpu;
static bool nv_rs_kms_creating_removed;

static void kms_creating_begin_locked(u32 gpu_id)
{
	lockdep_assert_held(&nv_rs_kms_lock);
	nv_rs_kms_creating = true;
	nv_rs_kms_creating_gpu = gpu_id;
	nv_rs_kms_creating_removed = false;
}

/* Ends the creation; returns whether its GPU's removal began since kms_creating_begin_locked. */
static bool kms_creating_end_locked(void)
{
	lockdep_assert_held(&nv_rs_kms_lock);
	nv_rs_kms_creating = false;
	return nv_rs_kms_creating_removed;
}

static void kms_creating_drop(void)
{
	mutex_lock(&nv_rs_kms_lock);
	(void)kms_creating_end_locked();
	mutex_unlock(&nv_rs_kms_lock);
}

static bool kms_gpu_removing_locked(u32 gpu_id)
{
	u32 i;

	lockdep_assert_held(&nv_rs_kms_lock);
	for (i = 0; i < nv_rs_kms_removing_count; i++) {
		if (nv_rs_kms_removing_gpus[i] == gpu_id)
			return true;
	}
	return false;
}

static bool kms_dev_removing_locked(const struct nv_rs_kms_device *dev)
{
	lockdep_assert_held(&nv_rs_kms_lock);
	return dev->removing || kms_gpu_removing_locked(dev->gpu_id);
}

static void kms_set_gpu_removing(u32 gpu_id, bool removing)
{
	struct nv_rs_kms_device *dev;
	u32 i;

	mutex_lock(&nv_rs_kms_lock);
	for (i = 0; i < nv_rs_kms_removing_count; i++) {
		if (nv_rs_kms_removing_gpus[i] == gpu_id)
			break;
	}
	if (removing && i == nv_rs_kms_removing_count) {
		/* full only with more removed, never reprobed GPUs than the module drives at once: the oldest goes. Its
		 * live devices keep their own mark (below); a device opened for it afterwards gets no RM open, which
		 * the core refuses for a GPU being removed (nv_rs_modeset_unregister_gpu), so it holds no removal. */
		if (nv_rs_kms_removing_count == NV_RS_KMS_MAX_GPUS) {
			memmove(&nv_rs_kms_removing_gpus[0], &nv_rs_kms_removing_gpus[1],
				(NV_RS_KMS_MAX_GPUS - 1) * sizeof(nv_rs_kms_removing_gpus[0]));
			nv_rs_kms_removing_count--;
		}
		nv_rs_kms_removing_gpus[nv_rs_kms_removing_count++] = gpu_id;
	} else if (!removing && i < nv_rs_kms_removing_count) {
		nv_rs_kms_removing_gpus[i] = nv_rs_kms_removing_gpus[--nv_rs_kms_removing_count];
	}
	if (removing) {
		list_for_each_entry(dev, &nv_rs_kms_devices, link) {
			if (dev->gpu_id == gpu_id)
				dev->removing = true;
		}
		if (nv_rs_kms_creating && nv_rs_kms_creating_gpu == gpu_id)
			nv_rs_kms_creating_removed = true;
	}
	mutex_unlock(&nv_rs_kms_lock);
}

static u32 kms_rm_control(u32 h_client, u32 h_object, u32 cmd, void *params, u32 size);
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *dev, u32 sink_bits,
				    u32 fec_bits, u32 fec_ready_bits);
static u32 kms_dp_pending_dsc_mask_locked(const struct nv_rs_kms_device *dev);
static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *dev);
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *dev, u32 dpy_id);
static bool kms_head_needs_quiesce(const struct nv_rs_kms_head_state *hs);
static int kms_hw_detach_head_core(struct nv_rs_kms_device *dev, u32 head, bool audio_returns);
static bool kms_core_update_sync(struct nv_rs_kms_device *dev, unsigned long limit);
static void kms_audio_disable_head(struct nv_rs_kms_device *dev,
				   struct nv_rs_kms_head_state *hs,
				   bool pre_modeset);

/* ---- Low-level RM kernel op helpers ---- */

static u32 kms_rm_alloc_root(u32 *out_client)
{
	struct nv_rm_op_alloc_cmd cmd;

	memset(&cmd, 0, sizeof(cmd));
	cmd.op = NV_RM_OP_ALLOC;
	cmd.h_root = 0;
	cmd.h_parent = 0;
	cmd.h_new = 0;
	cmd.h_class = 0x0000U;
	cmd.p_alloc_params = 0;
	cmd.status = 0xffffU;
	nv_rs_modeset_op(NULL, &cmd);
	if (cmd.status == 0 && out_client)
		*out_client = cmd.h_new ? cmd.h_new : cmd.h_root;
	return cmd.status;
}

static u32 kms_rm_alloc_sized(u32 h_root, u32 h_parent, u32 h_new, u32 h_class,
			      void *params, u32 params_size)
{
	struct nv_rm_op_alloc_cmd cmd;

	memset(&cmd, 0, sizeof(cmd));
	cmd.op = NV_RM_OP_ALLOC;
	cmd.h_root = h_root;
	cmd.h_parent = h_parent;
	cmd.h_new = h_new;
	cmd.h_class = h_class;
	cmd.p_alloc_params = (u64)(uintptr_t)params;
	cmd.params_size = params_size;
	cmd.status = 0xffffU;
	nv_rs_modeset_op(NULL, &cmd);
	return cmd.status;
}

static u32 kms_rm_alloc(u32 h_root, u32 h_parent, u32 h_new, u32 h_class,
			void *params)
{
	return kms_rm_alloc_sized(h_root, h_parent, h_new, h_class, params, 0);
}

static u32 kms_rm_control(u32 h_client, u32 h_object, u32 ctrl_cmd,
			  void *params, u32 params_size)
{
	struct nv_rm_op_control_cmd cmd;

	memset(&cmd, 0, sizeof(cmd));
	cmd.op = NV_RM_OP_CONTROL;
	cmd.h_client = h_client;
	cmd.h_object = h_object;
	cmd.cmd = ctrl_cmd;
	cmd.params = (u64)(uintptr_t)params;
	cmd.params_size = params_size;
	cmd.status = 0xffffU;
	nv_rs_modeset_op(NULL, &cmd);
	return cmd.status;
}

static u32 kms_rm_free_status(u32 h_root, u32 h_parent, u32 h_old)
{
	struct nv_rs_rm_free_cmd cmd;

	memset(&cmd, 0, sizeof(cmd));
	cmd.op = NV_RS_RM_OP_FREE;
	cmd.h_root = h_root;
	cmd.h_parent = h_parent;
	cmd.h_old = h_old;
	/* The status word is the only evidence that the free ran: the kernel RM
	 * op returns without touching it when the node is not usable, and a zero
	 * would then read as a confirmed free.  A failure value makes an
	 * unreachable node indistinguishable from a refused free, which is what
	 * the teardown needs -- neither may hand a bound buffer back. */
	cmd.status = 0xffffU;
	nv_rs_modeset_op(NULL, &cmd);
	return cmd.status;
}

/* Returns a firmware-bound buffer to the allocator, or parks its descriptor in the core module when the
 * client free that would release the binding never went through. */
static void kms_dma_release(struct nv_rs_modeset_dma_buf *buf, u32 gpu_id,
			    u32 client_h, bool client_freed)
{
	if (!buf->os_handle)
		return;
	if (client_freed)
		nv_rs_modeset_dma_free(buf);
	else
		nv_rs_modeset_dma_park(buf, gpu_id, client_h);
}

/* 0 = NV_OK, 0x57 = NV_ERR_OBJECT_NOT_FOUND (object already absent). */
static bool kms_rm_free_done(u32 st)
{
	return st == 0U || st == 0x57U;
}

static bool kms_rm_free_confirmed(u32 h_root, u32 h_parent, u32 h_old)
{
	return kms_rm_free_done(kms_rm_free_status(h_root, h_parent, h_old));
}

static void kms_rm_free(u32 h_root, u32 h_parent, u32 h_old)
{
	u32 st = kms_rm_free_status(h_root, h_parent, h_old);

	if (!kms_rm_free_done(st))
		kms_fail(st, "RM free of 0x%x under 0x%x: RM status 0x%x", h_old, h_parent, st);
}

/* NV01_CONTEXT_DMA over h_mem, bound to Core and every ready Window channel:
 * the surface descriptor pre-C9 windows scan out through, made for every
 * surface whatever its aperture (stock EvoAllocSurfaceDescriptorC3 + nvCtxDmaBind).
 * When a bind fails the ContextDma is freed; *freed (if given) says whether RM
 * confirmed it, so the caller can retry the same handle. */
static bool kms_alloc_bind_ctxdma(struct nv_rs_kms_device *dev, u32 h_ctx, u32 h_mem,
				  u64 limit, bool block_linear, bool *freed)
{
	/* Stock nvRmAllocAndBindSurfaceDescriptor: NVOS03 HASH_TABLE_DISABLE (29) and the
	 * surface's PTE_KIND (17:16, 1 = BL, 2 = PITCH) instead of RM guessing from the PTE. */
	u32 flags = (1U << 29) | ((block_linear ? 1U : 2U) << 16);
	bool bind_ok = true;
	u32 h, st;

	st = nv_rs_modeset_gsp_alloc_ctxdma(dev->gpu_id, dev->h_client, NV_KMS_H_DEVICE,
					    NV_KMS_H_SUBDEVICE, h_ctx, h_mem, flags, 0, limit);
	if (st != 0)
		return kms_fail(false, "ContextDma 0x%x over mem 0x%x: alloc status 0x%x",
				h_ctx, h_mem, st);
	if (dev->hw_channels_ready) {
		if (nv_rs_modeset_gsp_bind_ctxdma(dev->gpu_id, dev->h_client,
						  NV_KMS_H_CORE_CH, h_ctx) != 0)
			bind_ok = false;
		for (h = 0; h < NV_RS_KMS_MAX_HEADS && bind_ok; h++) {
			if (dev->win_ready[h] &&
			    nv_rs_modeset_gsp_bind_ctxdma(dev->gpu_id, dev->h_client,
							  NV_KMS_H_WIN_CH_BASE + h, h_ctx) != 0)
				bind_ok = false;
		}
	}
	if (!bind_ok) {
		bool ok = kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE, h_ctx);

		if (freed)
			*freed = ok;
		return kms_fail(false, "ContextDma 0x%x over mem 0x%x: bind failed", h_ctx, h_mem);
	}
	return true;
}

static u32 kms_rm_dup(u32 h_client, u32 h_parent, u32 h_object,
		      u32 h_client_src, u32 h_object_src, u32 flags)
{
	struct nv_rm_op_dup_cmd cmd;

	memset(&cmd, 0, sizeof(cmd));
	cmd.op = NV_RM_OP_DUP_OBJECT;
	cmd.h_client = h_client;
	cmd.h_parent = h_parent;
	cmd.h_object = h_object;
	cmd.h_client_src = h_client_src;
	cmd.h_object_src = h_object_src;
	cmd.flags = flags;
	cmd.status = 0xffffU;
	nv_rs_modeset_op(NULL, &cmd);
	return cmd.status;
}

static u64 kms_vblank_ticks(const struct nv_rs_kms_head_state *hs, u32 frequency)
{
	u64 clock_hz, ticks;
	u32 htotal, vtotal, flags;

	if (!hs)
		return 0;
	htotal = READ_ONCE(hs->mode.htotal);
	vtotal = READ_ONCE(hs->mode.vtotal);
	clock_hz = (u64)READ_ONCE(hs->mode.pixel_clock_khz) * 1000;
	if (!htotal || !vtotal || !clock_hz)
		return 0;

	/* DRM totals are 16-bit. This also keeps double-scan nanoseconds
	 * representable if a non-DRM caller supplies malformed timings. */
	if (htotal > U16_MAX || vtotal > U16_MAX)
		return 0;
	flags = READ_ONCE(hs->mode.flags);
	ticks = (u64)htotal * vtotal * frequency;
	if (flags & DRM_MODE_FLAG_INTERLACE)
		clock_hz *= 2;
	if (flags & DRM_MODE_FLAG_DBLSCAN)
		ticks *= 2;
	return max_t(u64, div64_u64(ticks + clock_hz / 2, clock_hz), 1);
}

static unsigned long kms_vblank_delay_jiffies(const struct nv_rs_kms_head_state *hs)
{
	return kms_vblank_ticks(hs, HZ) ?: msecs_to_jiffies(16);
}

/* gpu_id == 0 is the standalone platform device. Never substitute this
 * clock for a real GPU, even if its connectors temporarily disappear. */
static void kms_virtual_arm_locked(struct nv_rs_kms_head_state *hs, u64 deadline)
{
	hs->virtual_deadline_ns = deadline;
#if defined(KBUILD_MODNAME) && !defined(NV_RS_GPL_HRTIMER)
	{
		u64 now = ktime_get_ns();
		u64 delta_ns = deadline > now ? (deadline - now) : 0ULL;
		unsigned long delta_jiffies =
			msecs_to_jiffies((unsigned int)min_t(u64, div_u64(delta_ns + NSEC_PER_MSEC - 1, NSEC_PER_MSEC), (u64)UINT_MAX));

		mod_timer(&hs->virtual_timer, jiffies + max_t(unsigned long, delta_jiffies, 1UL));
	}
#else
	hrtimer_start(&hs->virtual_timer, ns_to_ktime(deadline), HRTIMER_MODE_ABS);
#endif
}

static void kms_start_vblank_locked(struct nv_rs_kms_head_state *hs)
{
	if (hs->dev->gpu_id)
		queue_delayed_work(nv_rs_kms_wq, &hs->vblank_work,
				   kms_vblank_delay_jiffies(hs));
	else if (!hs->virtual_deadline_ns)
		kms_virtual_arm_locked(hs, ktime_get_ns() + hs->virtual_period_ns);
}

/* A modeset may publish its timings after DRM has already enabled vblank.
 * Ordinary flips at the same rate must leave the current deadline alone. */
static void kms_virtual_set_period(struct nv_rs_kms_head_state *hs)
{
	unsigned long flags;
	u64 period;

	if (hs->dev->gpu_id)
		return;
	period = kms_vblank_ticks(hs, NSEC_PER_SEC) ?: 16 * NSEC_PER_MSEC;
	/* Even a very small synthetic mode must not run the clock above
	 * 1000 Hz. Keep sub-jiffy precision on kernels with a lower HZ. */
	period = max_t(u64, period, NSEC_PER_MSEC);
	spin_lock_irqsave(&hs->vblank_work_lock, flags);
	if (hs->virtual_period_ns != period) {
		hs->virtual_period_ns = period;
		if (hs->virtual_deadline_ns) {
			u64 next = ktime_get_ns() + period;

			/* A NOTIFY_VBLANK may already be due with its worker
			 * blocked on the KMS mutex. Never postpone it or let
			 * the old deadline signal an early DRM vblank. */
			if (atomic_read(&hs->vblank_waiters_count) &&
			    hs->virtual_deadline_ns < next) {
				hs->virtual_next_frame_ns = next;
			} else {
				hs->virtual_next_frame_ns = 0;
				kms_virtual_arm_locked(hs, next);
			}
		}
	}
	spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
}

static bool kms_vblank_sem_active(struct nv_rs_kms_head_state *hs)
{
	return atomic_read(&hs->dev->vblank_sem_count) > 0 && READ_ONCE(hs->active);
}

/* Semaphore clients need periodic frames even when DRM disables vblank. */
static bool kms_virtual_periodic(struct nv_rs_kms_head_state *hs)
{
	return atomic_read(&hs->vblank_enabled) || kms_vblank_sem_active(hs);
}

enum kms_virtual_delivery {
	KMS_VBLANK_NONE,
	KMS_VBLANK_WAITERS,
	KMS_VBLANK_FRAME,
};

/* A stale work item after disable or a mode change cannot signal an
 * early frame. Skip missed periods without firing a burst of callbacks
 * or accumulating the time spent waiting for the worker and KMS lock. */
static enum kms_virtual_delivery kms_virtual_tick(struct nv_rs_kms_head_state *hs)
{
	enum kms_virtual_delivery due = KMS_VBLANK_NONE;
	unsigned long flags;
	u64 now, late;

	if (hs->dev->gpu_id)
		return KMS_VBLANK_FRAME;
	spin_lock_irqsave(&hs->vblank_work_lock, flags);
	now = ktime_get_ns();
	if (hs->virtual_deadline_ns && now >= hs->virtual_deadline_ns) {
		u64 frame = hs->virtual_next_frame_ns ?: hs->virtual_deadline_ns;

		hs->virtual_next_frame_ns = 0;
		due = now < frame ? KMS_VBLANK_WAITERS : KMS_VBLANK_FRAME;
		if (!kms_virtual_periodic(hs)) {
			/* A one-shot NOTIFY_VBLANK is the only consumer. */
			hs->virtual_deadline_ns = 0;
		} else if (due == KMS_VBLANK_WAITERS) {
			kms_virtual_arm_locked(hs, frame);
		} else {
			div64_u64_rem(now - frame, hs->virtual_period_ns, &late);
			kms_virtual_arm_locked(hs, now + hs->virtual_period_ns - late);
		}
	}
	spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
	return due;
}

#if defined(KBUILD_MODNAME) && !defined(NV_RS_GPL_HRTIMER)
static void kms_virtual_timer_fn(struct timer_list *timer)
{
	struct nv_rs_kms_head_state *hs =
		container_of(timer, struct nv_rs_kms_head_state, virtual_timer);

	/* Delivery of DRM events and NVKMS waiters requires process context. */
	queue_delayed_work(nv_rs_kms_wq, &hs->vblank_work, 0);
}

static void kms_virtual_timer_init(struct nv_rs_kms_head_state *hs)
{
	if (hs->dev->gpu_id)
		return;
	hs->virtual_period_ns = 16 * NSEC_PER_MSEC;
	timer_setup(&hs->virtual_timer, kms_virtual_timer_fn, 0);
}
#else
static enum hrtimer_restart kms_virtual_timer_fn(struct hrtimer *timer)
{
	struct nv_rs_kms_head_state *hs =
		container_of(timer, struct nv_rs_kms_head_state, virtual_timer);

	/* Delivery of DRM events and NVKMS waiters requires process context. */
	queue_delayed_work(nv_rs_kms_wq, &hs->vblank_work, 0);
	return HRTIMER_NORESTART;
}

static void kms_virtual_timer_init(struct nv_rs_kms_head_state *hs)
{
	if (hs->dev->gpu_id)
		return;
	hs->virtual_period_ns = 16 * NSEC_PER_MSEC;
#ifdef NV_RS_HAVE_HRTIMER_SETUP
	hrtimer_setup(&hs->virtual_timer, kms_virtual_timer_fn,
		      CLOCK_MONOTONIC, HRTIMER_MODE_ABS);
#else
	hrtimer_init(&hs->virtual_timer, CLOCK_MONOTONIC, HRTIMER_MODE_ABS);
	hs->virtual_timer.function = kms_virtual_timer_fn;
#endif
}
#endif

/* Called with nv_rs_kms_lock held after the last pending one-shot was
 * removed. A queued worker rechecks the deadline under the same lock. */
static void kms_virtual_last_waiter_cancelled(struct nv_rs_kms_head_state *hs)
{
	unsigned long flags;

	spin_lock_irqsave(&hs->vblank_work_lock, flags);
	if (!kms_virtual_periodic(hs)) {
		hs->virtual_deadline_ns = 0;
#if defined(KBUILD_MODNAME) && !defined(NV_RS_GPL_HRTIMER)
		nv_rs_timer_delete(&hs->virtual_timer);
#else
		hrtimer_try_to_cancel(&hs->virtual_timer);
#endif
	} else if (hs->virtual_next_frame_ns) {
		kms_virtual_arm_locked(hs, hs->virtual_next_frame_ns);
	}
	hs->virtual_next_frame_ns = 0;
	spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
}

static void kms_virtual_timer_fini(struct nv_rs_kms_head_state *hs)
{
	unsigned long flags;

	if (hs->dev->gpu_id)
		return;
	/* Invalidate the work item's right to rearm before synchronously
	 * draining the timer, then the caller drains the work itself. */
	spin_lock_irqsave(&hs->vblank_work_lock, flags);
	hs->virtual_deadline_ns = 0;
	hs->virtual_next_frame_ns = 0;
	spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
#if defined(KBUILD_MODNAME) && !defined(NV_RS_GPL_HRTIMER)
#if LINUX_VERSION_CODE >= KERNEL_VERSION(6, 2, 0)
	timer_delete_sync(&hs->virtual_timer);
#else
	del_timer_sync(&hs->virtual_timer);
#endif
#else
	hrtimer_cancel(&hs->virtual_timer);
#endif
}

/* Stock struct NvKmsVblankSemControlDataOneHead, shared with the client and the GPU;
 * struct NvKmsVblankSemControlData is NV_MAX_HEADS of them. */
struct nv_rs_kms_vblank_sem_data_one_head {
	u32 request_counter_accel;
	u32 request_counter;
	u32 flags;
	u32 semaphore;
	u64 vblank_count;
};

/* One ENABLE_VBLANK_SEM_CONTROL (stock NVVblankSemControl with its per-head entries). */
struct nv_rs_kms_vblank_sem {
	struct list_head dev_link;	/* kms_dev->vblank_sem_list, under nv_rs_kms_lock */
	struct list_head file_link;	/* f->vblank_sems, under f->lock */
	struct nv_rs_kms_device *kms_dev;
	struct nv_rs_kms_memory *mem;
	volatile struct nv_rs_kms_vblank_sem_data_one_head *data;
	u32 device_handle;
	u32 disp_handle;
	u32 handle;
	u32 prev_request[NV_RS_KMS_MAX_HEADS];
	u64 prev_vblank[NV_RS_KMS_MAX_HEADS];
	struct nv_rs_kms_bar1_revoker bar1_revoker;
	bool bar1_revoker_attached;
};

/* Stock vblankCount is NvU64 (`nvkms-types.h`). Physical heads follow the hardware
 * IRQ sequence; virtual heads use a dedicated 64-bit timer count. */
static u64 kms_head_vblank_count(const struct nv_rs_kms_head_state *hs)
{
	if (hs->dev && hs->dev->has_physical_connectors)
		return (u64)atomic64_read(&hs->hw_vblank_seq);
	return hs->virt_vblank_seq;
}

#define NV_RS_KMS_VBLANK_SEM_UPDATE_COUNT 0u
#define NV_RS_KMS_VBLANK_SEM_RELEASE      2u

/* Starts the vblank work of a head that has semaphore controls. It stops itself while the head
 * is inactive, and without a hardware vblank IRQ (virtual heads) nothing else restarts it.
 * Caller has published the head state or the control under nv_rs_kms_lock; vblank_work_lock
 * keeps a concurrent kms_disable_vblank from cancelling the work on the state before that. */
static void kms_vblank_sem_start(struct nv_rs_kms_head_state *hs)
{
	unsigned long flags;

	spin_lock_irqsave(&hs->vblank_work_lock, flags);
	if (kms_vblank_sem_active(hs) && nv_rs_kms_wq)
		kms_start_vblank_locked(hs);
	spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
}

/* Stock VblankSemControlWrite; caller holds s->mem->bar1_lock when s->mem->is_vidmem. */
static void kms_vblank_sem_write_locked(struct nv_rs_kms_vblank_sem *s, u32 head,
					u64 vblank_count, bool accel)
{
	volatile struct nv_rs_kms_vblank_sem_data_one_head *d;
	u32 req;

	if (!s->data)
		return;
	d = &s->data[head];
	req = accel ? d->request_counter_accel : d->request_counter;

	d->vblank_count = vblank_count;
	mb();
	d->semaphore = req;
	s->prev_request[head] = req;
	s->prev_vblank[head] = vblank_count;
}

static void kms_vblank_sem_write(struct nv_rs_kms_vblank_sem *s, u32 head, u64 vblank_count,
				 bool accel)
{
	if (s->mem && s->mem->is_vidmem) {
		mutex_lock(&s->mem->bar1_lock);
		if (!s->mem->bar1_revoked && !s->mem->bar1_suspended)
			kms_vblank_sem_write_locked(s, head, vblank_count, accel);
		mutex_unlock(&s->mem->bar1_lock);
		return;
	}
	kms_vblank_sem_write_locked(s, head, vblank_count, accel);
}

/* Stock VblankSemControlCallback; caller holds nv_rs_kms_lock. */
static void kms_vblank_sem_process_locked(struct nv_rs_kms_device *dev, u32 head,
					  u64 vblank_count)
{
	struct nv_rs_kms_vblank_sem *s;

	list_for_each_entry(s, &dev->vblank_sem_list, dev_link) {
		volatile struct nv_rs_kms_vblank_sem_data_one_head *d;
		bool locked = false;
		u32 req;
		u32 action;

		if (s->mem && s->mem->is_vidmem) {
			mutex_lock(&s->mem->bar1_lock);
			if (s->mem->bar1_revoked || s->mem->bar1_suspended) {
				mutex_unlock(&s->mem->bar1_lock);
				continue;
			}
			locked = true;
		}
		if (!s->data) {
			if (locked)
				mutex_unlock(&s->mem->bar1_lock);
			continue;
		}
		d = &s->data[head];
		req = d->request_counter;
		mb();
		action = nv_rs_nvkms_vblank_sem_action(req, s->prev_request[head], d->flags,
						       vblank_count, s->prev_vblank[head]);
		if (action == NV_RS_KMS_VBLANK_SEM_UPDATE_COUNT)
			d->vblank_count = vblank_count;
		else if (action == NV_RS_KMS_VBLANK_SEM_RELEASE)
			kms_vblank_sem_write_locked(s, head, vblank_count, false);
		if (locked)
			mutex_unlock(&s->mem->bar1_lock);
	}
}

static void nv_rs_modeset_signal_unicast_file(struct file *ev_filp);

static void kms_vblank_work_fn(struct work_struct *work)
{
	struct nv_rs_kms_head_state *hs =
		container_of(to_delayed_work(work), struct nv_rs_kms_head_state, vblank_work);
	struct nv_rs_kms_device *dev = hs->dev;
	LIST_HEAD(pending);
	struct nv_rs_vblank_waiter *w, *tmp;
	enum kms_virtual_delivery tick;
	u64 cur_hw_seq;
	bool keep_running;
	bool sem_active;
	bool need_virtual_rearm = false;

	if (!dev)
		return;

	/* Hold vblank_deliver_lock across detach + delivery so FREE_DEVICE can
	 * synchronize with already-detached waiters without cancelling other clients. */
	mutex_lock(&hs->vblank_deliver_lock);
	mutex_lock(&nv_rs_kms_lock);
	tick = kms_virtual_tick(hs);
	if (tick == KMS_VBLANK_NONE) {
		mutex_unlock(&nv_rs_kms_lock);
		mutex_unlock(&hs->vblank_deliver_lock);
		return;
	}
	cur_hw_seq = (u64)atomic64_read(&hs->hw_vblank_seq);
	list_for_each_entry_safe(w, tmp, &hs->vblank_waiters, link) {
		/* On physical heads, deliver only waiters armed BEFORE the IRQ that
		 * incremented hw_vblank_seq; newer waiters stay queued for the next IRQ. */
		if (!w->is_hw || w->arm_seq < cur_hw_seq) {
			list_move_tail(&w->link, &pending);
			atomic_dec(&hs->vblank_waiters_count);
		}
	}
	keep_running = tick == KMS_VBLANK_FRAME && atomic_read(&hs->vblank_enabled);
	sem_active = tick == KMS_VBLANK_FRAME && kms_vblank_sem_active(hs);
	if (!dev->has_physical_connectors && atomic_read(&hs->vblank_waiters_count) > 0)
		need_virtual_rearm = true;
	if (!keep_running && !sem_active && list_empty(&pending)) {
		mutex_unlock(&nv_rs_kms_lock);
		mutex_unlock(&hs->vblank_deliver_lock);
		return;
	}
	if (tick == KMS_VBLANK_FRAME) {
		hs->vblank_seq++;
		if (!dev->has_physical_connectors)
			hs->virt_vblank_seq++;
	}
	/* stock runs vblank sem controls before NotifyVblank callbacks.
	 * Physical heads advance only when a hardware IRQ raised hw_vblank_seq;
	 * the work pass ENABLE starts and the watchdog must not release a
	 * swapInterval request. Virtual heads keep timer-driven progress. */
	if (sem_active) {
		if (!dev->has_physical_connectors || hs->sem_hw_seq != cur_hw_seq) {
			kms_vblank_sem_process_locked(dev, hs->head,
						      kms_head_vblank_count(hs));
			if (dev->has_physical_connectors)
				hs->sem_hw_seq = cur_hw_seq;
		}
	}
	mutex_unlock(&nv_rs_kms_lock);

	list_for_each_entry_safe(w, tmp, &pending, link) {
		list_del(&w->link);
		if (w->ev_filp) {
			nv_rs_modeset_signal_unicast_file(w->ev_filp);
			fput(w->ev_filp);
		}
		kfree(w);
	}
	mutex_unlock(&hs->vblank_deliver_lock);

	if (keep_running) {
		down_read(&nv_rs_drm_cbs_rwsem);
		if (nv_rs_drm_cbs_set && nv_rs_drm_cbs.vblank)
			nv_rs_drm_cbs.vblank(dev->gpu_id, hs->head);
		up_read(&nv_rs_drm_cbs_rwsem);
	}

	if (dev->gpu_id && nv_rs_kms_wq &&
	    (atomic_read(&hs->vblank_enabled) || sem_active || need_virtual_rearm)) {
		unsigned long delay = kms_vblank_delay_jiffies(hs);

		/* Consume hw_vblank_seen on each work pass: while real HW vblank IRQs keep
		 * arriving, back off the synthetic timer to a watchdog interval; if HW IRQs
		 * stop and the watchdog expires, resume mode-rate cadence immediately. */
		if (!need_virtual_rearm && atomic_xchg(&hs->hw_vblank_seen, 0))
			delay = max_t(unsigned long, delay * 4UL, msecs_to_jiffies(100));
		queue_delayed_work(nv_rs_kms_wq, &hs->vblank_work, delay);
	}
}

static void kms_vblank_irq_trampoline(unsigned long user_data, u32 head, u32 unplug_mask)
{
	struct nv_rs_kms_device *dev = (struct nv_rs_kms_device *)user_data;

	(void)unplug_mask;
	if (!dev || head >= NV_RS_KMS_MAX_HEADS)
		return;
	atomic_set(&dev->heads[head].hw_vblank_seen, 1);
	atomic64_inc(&dev->heads[head].hw_vblank_seq);
	smp_mb__after_atomic();
	if ((atomic_read(&dev->heads[head].vblank_enabled) ||
	     atomic_read(&dev->heads[head].vblank_waiters_count) > 0 ||
	     kms_vblank_sem_active(&dev->heads[head])) &&
	    nv_rs_kms_wq)
		mod_delayed_work(nv_rs_kms_wq, &dev->heads[head].vblank_work, 0);
}

static void nv_rs_modeset_broadcast_hotplug_event(u32 gpu_id, u32 dpy_mask);

static void kms_dp_refresh_sink_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
					   bool connected, u32 gen);
static void kms_hdmi_refresh_sink_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
					   bool connected, u32 gen);
static u32 kms_hdmi_begin_edid_obs_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
					  u32 req_len);
static void kms_hdmi_note_edid_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
				      const u8 *edid_buf, u32 edid_len, u32 req_len,
				      u32 gen);
static void kms_hdmi_sink_load(struct nv_rs_kms_device *dev, u32 dpy_id,
			       struct nv_rs_kms_hdmi_sink *out);
static bool kms_hdmi_sink_load_current(struct nv_rs_kms_device *dev, u32 dpy_id,
				       struct nv_rs_kms_hdmi_sink *out, u32 *out_gen);
static bool kms_hdmi_obs_gen_matches(struct nv_rs_kms_device *dev, u32 dpy_id,
				     u32 expected_gen);
static bool kms_set_hdmi_sink_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				       const struct nv_rs_kms_hdmi_sink *sink);
static bool kms_hdmi_drain_pending_disable(struct nv_rs_kms_device *dev,
					   u32 skip_dpy_mask);
static u32 kms_dp_sink_bump_obs_locked(struct nv_rs_kms_device *dev, u32 bit);
static u32 kms_dp_sink_begin_obs(struct nv_rs_kms_device *dev, u32 dpy_id);
static bool kms_enable_dp_manual_mode_gsp(struct nv_rs_kms_device *dev);

static void kms_hotplug_work_fn(struct work_struct *work)
{
	struct nv_rs_kms_device *dev =
#ifdef KBUILD_MODNAME
		container_of(to_delayed_work(work), struct nv_rs_kms_device, hotplug_work);
#else
		container_of(work, struct nv_rs_kms_device, hotplug_work);
#endif
	u32 dpy_mask = (u32)atomic_xchg(&dev->hotplug_dpy_mask, 0);
	u32 dp_mask, hdmi_mask, bit;

	pr_info("nvidia_rs_modeset: hotplug/IRQ_HPD gpu=%u dpy_mask=0x%x boot_ns=%llu\n",
		dev->gpu_id, dpy_mask,
		(unsigned long long)ktime_get_boottime_ns());
	/* The work item only carries the plug mask (unplug bits are consumed
	 * directly in kms_hotplug_irq_trampoline()); disconnected sinks are
	 * faked from probe. */
	if (dev->h_client && dev->rm_disp_ready && dpy_mask != 0U) {
		mutex_lock(&dev->conn_probe_lock);
		dp_mask = dev->dp_dpy_mask;
		hdmi_mask = dev->hdmi_dpy_mask;
		mutex_unlock(&dev->conn_probe_lock);
		for (bit = 0; bit < 32U; bit++) {
			u32 id = 1U << bit;
			u32 gen;

			if ((dpy_mask & id) == 0U)
				continue;
			if (hdmi_mask != 0U && (hdmi_mask & id) != 0U) {
				gen = kms_dp_sink_begin_obs(dev, id);
				kms_hdmi_refresh_sink_caps_gsp(dev, id, true, gen);
				continue;
			}
			if ((dp_mask != 0U || hdmi_mask != 0U) && (dp_mask & id) == 0U)
				continue;
			gen = kms_dp_sink_begin_obs(dev, id);
			kms_dp_refresh_sink_caps_gsp(dev, id, true, gen);
		}
	}
	nv_rs_modeset_broadcast_hotplug_event(dev->gpu_id, dpy_mask);
	down_read(&nv_rs_drm_cbs_rwsem);
	if (nv_rs_drm_cbs_set && nv_rs_drm_cbs.hotplug)
		nv_rs_drm_cbs.hotplug(dev->gpu_id, dpy_mask);
	up_read(&nv_rs_drm_cbs_rwsem);
}

/* Kernel callback of the NV2080_NOTIFIERS_HOTPLUG event. It has nothing to do: nvidia_rs.ko reads the plug
 * and unplug masks from the same GSP-RM post and delivers them through the hotplug IRQ slot, which runs
 * kms_hotplug_irq_trampoline(). The event exists because GSP-RM posts hotplugs only to a registered one. */
static void kms_rm_hotplug_event(void *arg, void *data, u32 h_event, u32 data_val, u32 status)
{
}

static struct nv_rs_rm_kernel_cb_ex kms_rm_hotplug_kcb = { .func = kms_rm_hotplug_event };

/* NV0005_ALLOC_PARAMETERS (24 bytes). */
struct nv_rs_kms_event_alloc_params {
	u32 h_parent_client;
	u32 h_src_resource;
	u32 h_class;
	u32 notify_index;
	u64 data;
};

/* Ask GSP-RM for hotplug events of the subdevice: the event object, then EVENT_SET_NOTIFICATION with
 * ACTION_REPEAT (nvkms-rm.c AllocDisplays). Without both, GSP-RM posts nothing when a monitor is plugged
 * in or pulled. A failure is logged and the session goes on without hotplug, as stock does. */
static void kms_register_hotplug_event(u32 h_client)
{
	struct nv_rs_kms_event_alloc_params ev = {
		.h_parent_client = h_client,
		.h_class = NV01_EVENT_KERNEL_CALLBACK_EX,
		.notify_index = NV2080_NOTIFIERS_HOTPLUG,
		.data = (u64)(uintptr_t)&kms_rm_hotplug_kcb,
	};
	/* NV2080_CTRL_EVENT_SET_NOTIFICATION_PARAMS (20 bytes): event, action, bNotifyState, info32, info16. */
	u32 set[5] = { NV2080_NOTIFIERS_HOTPLUG, NV2080_EVENT_SET_NOTIFICATION_REPEAT, 0, 0, 0 };
	u32 st;

	BUILD_BUG_ON(sizeof(ev) != 24);
	st = kms_rm_alloc_sized(h_client, NV_KMS_H_SUBDEVICE, NV_KMS_H_HOTPLUG_EVENT,
				NV01_EVENT_KERNEL_CALLBACK_EX, &ev, sizeof(ev));
	if (st != 0) {
		pr_warn("nvidia_rs_modeset: failed to register the display hotplug event: 0x%x\n", st);
		return;
	}
	st = kms_rm_control(h_client, NV_KMS_H_SUBDEVICE, NV2080_CMD_EVENT_SET_NOTIFICATION,
			    set, sizeof(set));
	if (st != 0)
		pr_warn("nvidia_rs_modeset: failed to enable display hotplug notifications: 0x%x\n", st);
}

/* Runs on the GPU's interrupt thread or the RM event worker, which also deliver the
 * vblanks of every head: the work item waits for dp_aux_lock instead. `unplug_mask`
 * carries every displayId unplugged in this batch (including coalesced unplug+plug
 * callbacks), bumping only those displays' dp_unplug_seq[] counters so unrelated
 * sleeping sinks keep their cached capabilities. The queue is freezable: a system
 * suspend waits for a running item and holds a queued one until the GPU has resumed,
 * as stock holds its deferred work with nvkms_pm_lock. */
static void kms_hotplug_irq_trampoline(unsigned long user_data, u32 dpy_mask,
				       u32 unplug_mask)
{
	struct nv_rs_kms_device *dev = (struct nv_rs_kms_device *)user_data;
	u32 mask = unplug_mask;

	if (!dev)
		return;
	while (mask != 0U) {
		u32 bit = __ffs(mask);

		atomic_inc(&dev->dp_unplug_seq[bit]);
		mask &= ~(1U << bit);
	}
	if (dpy_mask != 0U)
		atomic_or((int)dpy_mask, &dev->hotplug_dpy_mask);
#ifdef KBUILD_MODNAME
	queue_delayed_work(NV_RS_SYSTEM_PERCPU_WQ, &dev->hotplug_work, 0);
#else
	queue_work(system_freezable_wq, &dev->hotplug_work);
#endif
}

/* ---- Callbacks from nvidia_rs.ko ---- */

static void nv_rs_modeset_revoke_gpu_devices(u32 gpu_id);
static void kms_bar1_quiesce_reset_locked(u32 gpu_id);

static void nv_rs_ms_cb_probe(const struct nv_rs_modeset_gpu_info *info)
{
	if (!info)
		return;
	/* a GPU registered again at this address takes opens again */
	kms_set_gpu_removing(info->gpu_id, false);
	if (info->gpu_id) {
		mutex_lock(&nv_rs_kms_lock);
		kms_bar1_quiesce_reset_locked(info->gpu_id);
		mutex_unlock(&nv_rs_kms_lock);
	}
	down_read(&nv_rs_drm_lifecycle_rwsem);
	if (nv_rs_drm_cbs_set && nv_rs_drm_cbs.gpu_probe)
		nv_rs_drm_cbs.gpu_probe(info->gpu_id);
	up_read(&nv_rs_drm_lifecycle_rwsem);
}

static int kms_revoke_bar1_deadline(u32 gpu_id, bool include_static,
				    bool permanent, bool runtime_owner,
				    bool has_deadline, unsigned long deadline);

/*
 * The GPU goes (nvidia_rs's removal, before it waits for this GPU's modeset opens to be given back). No new reference
 * to its KMS device is admitted from here on, and every modeset file's device on this GPU is freed as by FREE_DEVICE,
 * so no /dev/nvidia-modeset file keeps the KMS device, and with it the GPU's RM open, after the removal. The DRM device
 * gives its own reference back when it is unplugged (nv_rs_drm_detach_kms), as stock nvidia-drm frees its device at
 * the removal. Stock NVKMS instead leaves its clients to userspace and the removal waits for them (615.71.09
 * nvidia-modeset-linux.c:889-896, nv-pci.c:2822-2858).
 */
static void nv_rs_ms_cb_remove(u32 gpu_id)
{
	unsigned long next_log = jiffies + 10 * HZ;
	int rc;

	kms_set_gpu_removing(gpu_id, true);
	/* Revoke and drain all static and dynamic BAR1 mappings (including external
	 * PRIME vidmem DMA-BUF revokers) BEFORE gpu_remove detaches GEM revokers and
	 * frees KMS memory (#1525). Keep retrying until every importer has acquired
	 * invalidation, retired its fences, and unmapped, matching native DMA-BUF
	 * removal semantics so no live BAR1 mapping can outlive GPU handoff. */
	for (;;) {
		rc = kms_revoke_bar1_deadline(gpu_id, true, true, false,
					      true, jiffies + 10 * HZ);
		if (rc != -EBUSY)
			break;
		if (time_after_eq(jiffies, next_log)) {
			pr_warn("nvidia_rs_modeset: still waiting for BAR1 drain on removed GPU 0x%08x\n",
				gpu_id);
			next_log = jiffies + 10 * HZ;
		}
		msleep(10);
	}
	if (rc) {
		pr_warn("nvidia_rs_modeset: BAR1 revoke on removed GPU 0x%08x returned %d\n",
			gpu_id, rc);
	}
	down_read(&nv_rs_drm_lifecycle_rwsem);
	if (nv_rs_drm_cbs_set && nv_rs_drm_cbs.gpu_remove)
		nv_rs_drm_cbs.gpu_remove(gpu_id);
	up_read(&nv_rs_drm_lifecycle_rwsem);
	nv_rs_modeset_revoke_gpu_devices(gpu_id);
}

static void nv_rs_ms_cb_suspend(u32 gpu_id)
{
	down_read(&nv_rs_drm_lifecycle_rwsem);
	if (nv_rs_drm_cbs_set && nv_rs_drm_cbs.gpu_suspend)
		nv_rs_drm_cbs.gpu_suspend(gpu_id);
	up_read(&nv_rs_drm_lifecycle_rwsem);
}

static void nv_rs_ms_cb_resume(u32 gpu_id)
{
	down_read(&nv_rs_drm_lifecycle_rwsem);
	if (nv_rs_drm_cbs_set && nv_rs_drm_cbs.gpu_resume)
		nv_rs_drm_cbs.gpu_resume(gpu_id);
	up_read(&nv_rs_drm_lifecycle_rwsem);
}

static const struct nv_rs_modeset_callbacks nv_rs_ms_rm_callbacks = {
	.suspend = nv_rs_ms_cb_suspend,
	.resume  = nv_rs_ms_cb_resume,
	.remove  = nv_rs_ms_cb_remove,
	.probe   = nv_rs_ms_cb_probe,
};

/* ---- KAPI Implementation ---- */

static u32 kms_enumerate_gpus(u32 *gpu_ids, u32 max_gpus)
{
	struct nv_rs_modeset_gpu_info *infos;
	u32 count, i, out_n = 0;

	if (!gpu_ids || max_gpus == 0)
		return 0;
	infos = kcalloc(NV_RS_KMS_MAX_GPUS, sizeof(*infos), GFP_KERNEL);
	if (!infos)
		return 0;
	count = nv_rs_modeset_enumerate_gpus(infos);
	if (count > NV_RS_KMS_MAX_GPUS)
		count = NV_RS_KMS_MAX_GPUS;
	for (i = 0; i < count && out_n < max_gpus; i++)
		gpu_ids[out_n++] = infos[i].gpu_id;
	kfree(infos);
	return out_n;
}

/* The core checks the start of the removal and reads the caps under its own lock: it still lists a GPU until its
 * removal is done, and a removal that begins before this module's callback is installed sets no mark here. A removal
 * that starts after that query calls the DRM gpu_remove callback later (nv_rs_ms_cb_remove). The modeset mark is
 * checked too: a probe clears it only after the core has listed the GPU again. */
static int kms_query_bound_gpu(u32 gpu_id, struct nv_rs_kms_gpu_caps *out_caps)
{
	bool removing;

	mutex_lock(&nv_rs_kms_lock);
	removing = kms_gpu_removing_locked(gpu_id);
	mutex_unlock(&nv_rs_kms_lock);
	if (removing || nv_rs_modeset_query_bound_gpu_caps(gpu_id, out_caps) != 0 ||
	    !out_caps->os_device_ptr)
		return -ENODEV;
	return 0;
}

static int kms_set_drm_callbacks(const struct nv_rs_kms_drm_callbacks *cb)
{
	/* Write-lock waits for any in-flight lifecycle (probe/remove/suspend/resume)
	 * callbacks first, then any in-flight hotplug/vblank callbacks before
	 * updating or clearing the table. */
	down_write(&nv_rs_drm_lifecycle_rwsem);
	down_write(&nv_rs_drm_cbs_rwsem);
	if (cb) {
		nv_rs_drm_cbs = *cb;
		nv_rs_drm_cbs_set = true;
	} else {
		memset(&nv_rs_drm_cbs, 0, sizeof(nv_rs_drm_cbs));
		nv_rs_drm_cbs_set = false;
	}
	up_write(&nv_rs_drm_cbs_rwsem);
	up_write(&nv_rs_drm_lifecycle_rwsem);
	if (!cb && nv_rs_kms_wq)
		flush_workqueue(nv_rs_kms_wq);
	return 0;
}

static int kms_find_device_instance_strict(u32 gpu_id, u32 *out_inst)
{
	struct nv_rs_modeset_gpu_info *infos;
	u32 count, i;
	int rc = -ENODEV;

	if (!out_inst)
		return -EINVAL;
	infos = kcalloc(NV_RS_KMS_MAX_GPUS, sizeof(*infos), GFP_KERNEL);
	if (!infos)
		return -ENOMEM;
	count = nv_rs_modeset_enumerate_gpus(infos);
	if (count > NV_RS_KMS_MAX_GPUS)
		count = NV_RS_KMS_MAX_GPUS;
	if (count == 0 && gpu_id == 0) {
		*out_inst = 0;
		rc = 0;
	} else {
		for (i = 0; i < count; i++) {
			if (infos[i].gpu_id == gpu_id) {
				*out_inst = i;
				rc = 0;
				break;
			}
		}
	}
	kfree(infos);
	return rc;
}

static u32 kms_find_device_instance(u32 gpu_id)
{
	u32 inst = 0;

	(void)kms_find_device_instance_strict(gpu_id, &inst);
	return inst;
}

/* RM's own deviceInstance/subDeviceInstance for `gpu_id`, from
 * NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 (0x00000205, 32 bytes). Returns 0 on a
 * valid answer, -ENODATA when RM does not answer (no client, or the GPU is not
 * attached yet), and -EPROTO when RM returns 0 with an out-of-range
 * deviceInstance (>= NV_RS_KMS_MAX_GPUS) so callers fail closed instead of
 * treating an invalid RM response as an offline/unattached GPU. */
static int kms_rm_query_device_instance(u32 h_client, u32 gpu_id,
					u32 *out_inst, u32 *out_sub_inst)
{
	u32 id_info[8];

	if (!out_inst)
		return -EINVAL;
	if (h_client == 0)
		return -ENODATA;
	memset(id_info, 0, sizeof(id_info));
	id_info[0] = gpu_id;
	if (kms_rm_control(h_client, h_client, 0x00000205U,
			   id_info, sizeof(id_info)) != 0)
		return -ENODATA;
	if (id_info[2] >= NV_RS_KMS_MAX_GPUS)
		return -EPROTO;
	*out_inst = id_info[2];
	if (out_sub_inst)
		*out_sub_inst = id_info[3];
	return 0;
}

/* Resolve RM's authoritative deviceInstance/subDeviceInstance for an attached
 * `gpu_id` on `h_client` via NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 (0x00000205).
 * Never falls back to PCI enumeration order: stock 580.178.04 _nv003166kms
 * (.text+0x62f1c..0x62f1e, 0x63697..0x63699) and 620.85.02 nvRmAllocDeviceEvo
 * (.text+0x89668..0x89681, 0x89f5c..0x89f72) abort session setup when RM
 * cannot identify the attached GPU rather than risking a cross-GPU 0x0080 bind. */
static int kms_resolve_rm_device_instance(u32 h_client, u32 gpu_id,
					  u32 *out_inst, u32 *out_sub_inst)
{
	if (!out_inst || h_client == 0)
		return -EINVAL;
	return kms_rm_query_device_instance(h_client, gpu_id, out_inst, out_sub_inst);
}

static u32 kms_get_boot_displays(u32 h_client)
{
	struct {
		u32 sub_device_instance;
		u32 boot_display_mask;
	} params = { 0 };

	if (kms_rm_control(h_client, NV_KMS_H_DISP_COMMON,
			   NV0073_CMD_SYSTEM_GET_BOOT_DISPLAYS, &params, sizeof(params)) != 0)
		return 0;
	return params.boot_display_mask;
}

/* Push-buffer helpers, defined below; the display-session init programs the
 * core bounds block before any flip, so it needs them early. */
static bool nvdisp_pb_make_room(void __iomem *ch_ctrl,
				struct nv_rs_modeset_dma_buf *pb,
				u32 *put, u32 need_bytes);
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put,
			    u32 method, u32 data);
static void nvdisp_pb_kickoff(void __iomem *ch_ctrl, u32 put_byte_off);
static bool nvdisp_pb_wait_idle(void __iomem *ch_ctrl, u32 target_put);

/* The Core channel class decides how a surface reaches the hardware: C3..C7 take a ctxdma
 * handle, C97D+ (Blackwell) take a 64-bit surface address.  The host-side encoder makes the same
 * cut (CoreEncoder in src/nvidia/src/gpu/nvdisp_pushbuf.rs), so every class-dependent encoding in
 * this file asks this instead of open-coding the compare. */
static inline bool nvdisp_core_is_c9_plus(const struct nv_rs_kms_device *dev)
{
	return dev->caps.core_channel_class >= 0xc97dU;
}

/* GetSurfaceAddress and EvoSetCoreNotifierSurfaceAddressAndControlC9 (620.85.02 nvkms-evo4.c): the core notifier's
 * address on C9+. 0 turns it off. */
static void kms_push_notifier_addr_c9(struct nv_rs_kms_device *dev, u64 addr)
{
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_SET_NOTIFIER_ADDR_HI, (u32)(addr >> 32));
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_SET_NOTIFIER_ADDR_LO,
			addr ? ((u32)addr & ~0xfU) | NVDISP_C9_ADDR_APERTURE_SYSMEM_COH | NVDISP_C9_ADDR_VALID : 0U);
}

/* A connector ID and a serializer index are independent of the head.
 * Only adopt an unambiguous external DP owner; never detach a guessed SOR. */
static bool ca_dp_route_matches(u32 ctrl, u32 head)
{
	u32 proto = (ctrl >> 8) & 0xfU;

	return head < 4U && (ctrl & 0xffU) == BIT(head) &&
	       (proto == NVDISP_SOR_PROTO_DP_A || proto == NVDISP_SOR_PROTO_DP_B);
}

static void ca_capture_boot_route(struct nv_rs_kms_device *dev, u32 heads)
{
	u32 dpy = dev->boot_display_mask;
	u32 count = dev->caps.max_sors ? dev->caps.max_sors : 4U;
	u32 head, sor, found = 0;
	void __iomem *bar = dev->disp_bar0;

	dev->ca_boot_dpy = 0;
	if (!ca_sst || dev->caps.core_channel_class != 0xca7dU ||
	    !bar || !dev->hw_channels_ready || !dpy || (dpy & (dpy - 1U)))
		return;
	for (sor = 0; sor < count && sor < 4U; sor++) {
		u32 ctrl = readl(bar + NVDISP_CORE_SOR_SET_CTRL_BASE + sor * 0x20U);

		for (head = 0; head < heads && head < 4U; head++) {
			u32 id;

			if (!ca_dp_route_matches(ctrl, head))
				continue;
			id = readl(bar + NVDISP_CORE_HEAD_BASE + head * 0x800U +
				   NVDISP_HEAD_SET_DISPLAY_ID0);
			if (id && id != dpy)
				continue;
			if (++found > 1U)
				return;
			dev->ca_boot_head = head;
			dev->ca_boot_sor = sor;
		}
	}
	if (found == 1U)
		dev->ca_boot_dpy = dpy;
}

/* Keep the firmware head available for its monitor even if a client lists
 * HDMI first. Other displays can use either of the two single-tile heads. */
static u32 ca_possible_heads(const struct nv_rs_kms_device *dev, u32 dpy,
			     u32 connected, u32 mask)
{
	u32 primary, others;

	if (!ca_multi || !dev->ca_boot_dpy || !(connected & dev->ca_boot_dpy))
		return mask;
	primary = BIT(dev->ca_boot_head);
	others = mask & ~primary;
	if (!(mask & primary) || !others)
		return mask;
	if (dpy == dev->ca_boot_dpy)
		return primary;
	/* Reserve only as many secondary heads as we have free tiles. */
	mask = others & -others;
	others &= ~mask;
	return mask | (others & -others);
}

/* Manual mode persists until reset. An inactive software head alone
 * does not prove its SOR detached after a failed modeset. */
static bool ca_can_switch_sst(struct nv_rs_kms_device *dev)
{
	u32 i, count = dev->caps.max_sors ? dev->caps.max_sors : 4U;

	if (dev->dp_uhbr_capable || !dev->disp_bar0 || count > 4U)
		return false;
	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++)
		if (dev->heads[i].hw_active || dev->heads[i].hw_detach_pending)
			return false;
	for (i = 0; i < count; i++)
		if (readl(dev->disp_bar0 + NVDISP_CORE_SOR_SET_CTRL_BASE + i * 0x20U) & 0xffU)
			return false;
	return true;
}

/* Core channel method base of `head`: heads are 0x800 apart from C97D on, 0x400 before. */
static inline u32 nvdisp_head_base(const struct nv_rs_kms_device *dev, u32 head)
{
	return NVDISP_CORE_HEAD_BASE + head * (nvdisp_core_is_c9_plus(dev) ? 0x800U : 0x400U);
}

/* Registers a system memory buffer with RM and creates the ctxdma a display channel uses it through.
 * Returns the RM status of the step that failed; without a GSP-RM session that is NOT_SUPPORTED (0x56). */
static u32 kms_register_sysmem_ctxdma(struct nv_rs_kms_device *dev, u32 h_client,
				      u32 h_mem, u32 h_ctxdma,
				      const struct nv_rs_modeset_dma_buf *buf)
{
	u32 st = nv_rs_modeset_gsp_register_mem(dev->gpu_id, h_client, NV_KMS_H_DEVICE,
						h_mem, 0x003eU, buf->dma_addr, buf->size,
						0, 0);

	if (st != 0)
		return st;
	return nv_rs_modeset_gsp_alloc_ctxdma(dev->gpu_id, h_client, NV_KMS_H_DEVICE,
					      NV_KMS_H_SUBDEVICE, h_ctxdma, h_mem, 0, 0,
					      buf->size - 1);
}

static void kms_init_rm_display_session(struct nv_rs_kms_device *dev)
{
	u32 h_client = 0;
	u8 dev_params[56];
	u32 enum_inst = kms_find_device_instance(dev->gpu_id);
	u32 dev_inst = 0;
	u32 sub_params = 0;
	u32 disp_params = 0;
	u32 st, h, head_count;
	struct nv0073_get_num_heads_params heads_p;
	ktime_t t_start = ktime_get(), t_mark = t_start;
	/* The first step that failed, for the last log line: its RM status, or its errno if it is no RM call.
	 * The hotplug event and the boot display query are not covered: their helpers return no status. */
	const char *fail_step = NULL;
	u32 fail_rc = 0;
	int fail_err = 0, rc = 0;

#define KMS_STEP_FAILED(step, rm_status, err) do {				\
	if (!fail_step) {							\
		fail_step = (step);						\
		fail_rc = (rm_status);						\
		fail_err = (err);						\
	}									\
} while (0)

/* A second nvdriver load in the same boot spends four seconds somewhere
 * between this entry and the first window push: name the calls that eat it,
 * one line per stage, so the next run answers it from dmesg alone. */
#define KMS_MARK(label) do {							\
	ktime_t kms_now = ktime_get();						\
	pr_info("nvidia_rs_modeset: display session mark %s %lld ms (total %lld ms)\n", \
		(label), ktime_to_ms(ktime_sub(kms_now, t_mark)),		\
		ktime_to_ms(ktime_sub(kms_now, t_start)));			\
	t_mark = kms_now;							\
} while (0)

	/* One line at entry: without it a silent early return in this function is
	 * indistinguishable from "channels were never attempted" in dmesg, which
	 * is exactly the ambiguity the teardown A/B experiment ran into. */
	pr_info("nvidia_rs_modeset: display session init: gpu_id=%u dev_inst=%u core_class=0x%x win_class=0x%x display_present=%u disp_bar0=%u\n",
		dev->gpu_id, enum_inst, dev->caps.core_channel_class,
		dev->caps.window_channel_class, dev->caps.display_present,
		dev->disp_bar0 ? 1U : 0U);
	kms_restore_disp_instmem(dev);

	/* Root client (NV01_ROOT_CLIENT = 0x0000): capture RM-assigned client handle. */
	st = kms_rm_alloc_root(&h_client);
	if (st != 0 || h_client == 0) {
		KMS_STEP_FAILED("root client", st, 0);
		goto done;
	}
	dev->h_client = h_client;
	KMS_MARK("root-client");

	/* Resolve RM's authoritative deviceInstance/subDeviceInstance for dev->gpu_id
	 * via NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 (0x00000205, 32 bytes). Matches stock
	 * 580.178.04 _nv003166kms (.text+0x62f0a..0x62f1e, 0x6366f..0x63699) and
	 * 620.85.02 nvRmAllocDeviceEvo: abort before 0x0080 if RM cannot identify the
	 * attached GPU, never substituting PCI enumeration order. */
	{
		int inst_rc = kms_resolve_rm_device_instance(h_client, dev->gpu_id,
							     &dev_inst, &sub_params);

		if (inst_rc != 0) {
			pr_warn("nvidia_rs_modeset: gpu_id=%u RM deviceInstance query failed (%d)\n",
				dev->gpu_id, inst_rc);
			if (kms_rm_free_confirmed(h_client, 0, h_client))
				dev->h_client = 0;
			KMS_STEP_FAILED("device instance query", 0, inst_rc);
			goto done;
		}
		if (dev_inst != enum_inst)
			pr_info("nvidia_rs_modeset: gpu_id=%u RM deviceInstance=%u (enum index=%u)\n",
				dev->gpu_id, dev_inst, enum_inst);
	}

	/* Device (0x0080): bind to the exact device instance matching dev->gpu_id. */
	memset(dev_params, 0, sizeof(dev_params));
	memcpy(dev_params, &dev_inst, sizeof(dev_inst));
	st = kms_rm_alloc(h_client, h_client, NV_KMS_H_DEVICE, 0x0080U, dev_params);
	if (st != 0) {
		KMS_STEP_FAILED("device", st, 0);
		goto done;
	}

	/* Subdevice (0x2080). */
	st = kms_rm_alloc(h_client, NV_KMS_H_DEVICE, NV_KMS_H_SUBDEVICE,
			  0x2080U, &sub_params);
	if (st != 0) {
		KMS_STEP_FAILED("subdevice", st, 0);
		goto done;
	}
	KMS_MARK("device+subdevice");

	/* NV04_DISPLAY_COMMON (0x0073) -> routed to GSP-RM on Turing-Blackwell. */
	st = kms_rm_alloc(h_client, NV_KMS_H_DEVICE, NV_KMS_H_DISP_COMMON,
			  0x0073U, NULL);
	if (st != 0) {
		KMS_STEP_FAILED("display common", st, 0);
		goto done;
	}

	kms_register_hotplug_event(h_client);

	/* Arch NvDisplay object (e.g. 0xc570/0xc670/0xc770/0xc970/0xca70/0xcb70; 0-byte params). */
	if (dev->caps.disp_class != 0) {
		(void)disp_params;
		u32 ast = kms_rm_alloc(h_client, NV_KMS_H_DEVICE, NV_KMS_H_NVDISPLAY,
				       dev->caps.disp_class, NULL);

		if (ast != 0U) {
			KMS_STEP_FAILED("NvDisplay class alloc", ast, 0);
			kms_fail(ast, "NvDisplay class 0x%x alloc: RM status 0x%x",
				 dev->caps.disp_class, ast);
		}
	}
	if (dev->caps.sf_user_class != 0) {
		u32 ast = kms_rm_alloc(h_client, NV_KMS_H_SUBDEVICE, NV_KMS_H_SF_USER,
				       dev->caps.sf_user_class, NULL);

		if (ast != 0U) {
			KMS_STEP_FAILED("SF user class alloc", ast, 0);
			kms_fail(ast, "SF user class 0x%x alloc: RM status 0x%x",
				 dev->caps.sf_user_class, ast);
		}
	}
	KMS_MARK("display-class-objects");

	/* Query hardware head count via NV0073_CTRL_CMD_SYSTEM_GET_NUM_HEADS. */
	memset(&heads_p, 0, sizeof(heads_p));
	st = kms_rm_control(h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_SYSTEM_GET_NUM_HEADS,
			    &heads_p, sizeof(heads_p));
	if (st == 0 && heads_p.num_heads > 0 && heads_p.num_heads <= NV_RS_KMS_MAX_HEADS)
		dev->num_heads = heads_p.num_heads;
	else if (st != 0)
		KMS_STEP_FAILED("head count query", st, 0);
	dev->boot_display_mask = kms_get_boot_displays(h_client);
	KMS_MARK("num-heads+boot-displays");

	head_count = dev->num_heads ? dev->num_heads : dev->caps.max_heads;
	if (head_count == 0 || head_count > NV_RS_KMS_MAX_HEADS)
		head_count = 1;

	/* Notifier ctxdma: nouveau corec57d_init() programs SET_CONTEXT_DMA_NOTIFIER
	 * first, before any window/head method; without it the engine rejects the
	 * channel's methods (Xid 56, runlist/chid = 0xffffffff).
	 * The buffer is sysmem, so it is registered as SYSMEM (0x003e) like stock's
	 * core notifier (nvRmAllocEvoDma, NISO sysmem): with the VIDMEM class the
	 * ctxdma targets VRAM, and a completion notification lands in VRAM at the
	 * buffer's DMA address. It is the target only while kms_core_update_sync()
	 * asks for a notification; otherwise the handle stays 0. */
	if (dev->caps.display_present) {
		rc = nv_rs_modeset_dma_alloc(dev->gpu_id, NVDISP_NOTIFIER_SIZE,
					     &dev->notify_pb);
		if (rc != 0) {
			KMS_STEP_FAILED("notifier DMA alloc", 0, rc);
			pr_warn("nvidia_rs_modeset: display notifier DMA alloc failed err=%d\n", rc);
		} else {
			st = kms_register_sysmem_ctxdma(dev, h_client, NV_KMS_H_SYNC_PB_MEM,
							NV_KMS_H_SYNC_PB_CTX, &dev->notify_pb);
			if (st == 0) {
				dev->notify_ready = true;
			} else {
				KMS_STEP_FAILED("notifier ctxdma", st, 0);
				pr_warn("nvidia_rs_modeset: display notifier ctxdma setup failed rc=0x%x\n",
					st);
			}
		}
	}
	KMS_MARK("notifier-ctxdma");

	/* Allocate DMA-coherent Core + per-head Window & CursorImm channels on display GPUs. */
	if (dev->caps.display_present && dev->caps.core_channel_class != 0 &&
	    dev->caps.window_channel_class != 0 &&
	    (rc = nv_rs_modeset_dma_alloc(dev->gpu_id, NVDISP_PB_RING_BYTES, &dev->core_pb)) == 0) {
		struct nvdisp_dma_ch_alloc_params ch_p;
		struct nvdisp_pio_ch_alloc_params cur_p;
		bool core_init_ok = false;

		st = kms_register_sysmem_ctxdma(dev, h_client, NV_KMS_H_CORE_PB_MEM,
						NV_KMS_H_CORE_PB_CTX, &dev->core_pb);
		if (st == 0) {
			memset(&ch_p, 0, sizeof(ch_p));
			ch_p.channel_instance = 0;
			ch_p.h_object_buffer = NV_KMS_H_CORE_PB_CTX;
			ch_p.p_control = dev->core_pb.dma_addr;
			st = kms_rm_alloc_sized(h_client, NV_KMS_H_NVDISPLAY, NV_KMS_H_CORE_CH,
						dev->caps.core_channel_class,
						&ch_p, sizeof(ch_p));
			KMS_MARK("core-channel-alloc");
			if (st == 0) {
				u32 bind_st;

				dev->core_ch_ready = true;
				/* Stock nvRMSetupEvoCoreChannel (nvkms-rm.c:3461-3471) binds
				 * the core notifier ctxdma to the core channel right after
				 * allocating it. SET_CONTEXT_DMA_NOTIFIER with an unbound
				 * ctxdma is a GSP-RM display exception (Xid 56, CMDre 0x208
				 * err 7). The same bind is repeated immediately before the
				 * 0x0208 push. */
				if (dev->notify_ready && nvdisp_core_is_c9_plus(dev) == false) {
					bind_st = nv_rs_modeset_gsp_bind_ctxdma(dev->gpu_id, h_client,
										NV_KMS_H_CORE_CH,
										NV_KMS_H_SYNC_PB_CTX);
					if (bind_st != 0)
						dev->notify_ready = kms_fail(false,
							"core notifier ctxdma bind: status 0x%x", bind_st);
				}
				/* Program the core window bounds the engine needs before
				 * any window channel runs (nouveau corec57d_init()).
				 * The batch is one notifier packet plus three packets per
				 * window for all eight windows, 25 * 8 bytes, and one
				 * packet more on C9+, where the notifier address takes two. */
				if (dev->notify_ready && dev->disp_bar0 &&
				    nvdisp_pb_make_room(dev->disp_bar0, &dev->core_pb,
							&dev->core_put, 208U)) {
					u32 b;
					bool notifier_ok = true;

					if (!nvdisp_core_is_c9_plus(dev)) {
						bind_st = nv_rs_modeset_gsp_bind_ctxdma(
							dev->gpu_id, h_client,
							NV_KMS_H_CORE_CH,
							NV_KMS_H_SYNC_PB_CTX);

						if (bind_st == 0) {
							/* Stock nvEvoSetNotifierC3 (nvkms-evo3.c:2756-2765,
							 * HW bug 1945716): handle 0 unless an update asks
							 * for a notification, which this driver never does. */
							nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
									NVDISP_CORE_SET_CONTEXT_DMA_NOTIFIER,
									0U);
						} else {
							KMS_STEP_FAILED("core notifier bind", bind_st, 0);
							pr_warn("nvidia_rs_modeset: failed to bind core notifier ctxdma (rc=0x%x)\n",
								bind_st);
							notifier_ok = false;
						}
					} else {
						kms_push_notifier_addr_c9(dev, dev->notify_pb.dma_addr);
					}
					if (notifier_ok) {
						for (b = 0; b < 8U; b++) {
							nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
									NVDISP_CORE_WIN_SET_CTRL_BASE + NVDISP_CORE_WIN_FMT_BOUNDS_OFF + b * 0x80U,
									0x0000000fU);
							nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
									NVDISP_CORE_WIN_SET_CTRL_BASE + NVDISP_CORE_WIN_ROTATED_FMT_BOUNDS_OFF + b * 0x80U,
									0x00000000U);
							nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
									NVDISP_CORE_WIN_SET_CTRL_BASE + NVDISP_CORE_WIN_USAGE_BOUNDS_OFF + b * 0x80U,
									0x00117fffU);
						}
						nvdisp_pb_kickoff(dev->disp_bar0, dev->core_put);
						core_init_ok = nvdisp_pb_wait_idle(dev->disp_bar0,
										  dev->core_put);
					}
				}
				if (!core_init_ok) {
					KMS_STEP_FAILED("core channel init", 0, 0);
					pr_warn("nvidia_rs_modeset: core channel init did not complete\n");
				}
				for (h = 0; core_init_ok && h < head_count; h++) {
					u32 h_pb_mem = NV_KMS_H_WIN_PB_MEM_BASE + h;
					u32 h_pb_ctx = NV_KMS_H_WIN_PB_CTX_BASE + h;

					rc = nv_rs_modeset_dma_alloc(dev->gpu_id,
								     NVDISP_PB_RING_BYTES,
								     &dev->win_pb[h]);
					if (rc != 0) {
						KMS_STEP_FAILED("window push buffer DMA alloc", 0, rc);
						break;
					}
					st = kms_register_sysmem_ctxdma(dev, h_client, h_pb_mem,
									h_pb_ctx, &dev->win_pb[h]);
					if (st != 0) {
						KMS_STEP_FAILED("window push buffer ctxdma", st, 0);
						break;
					}
					memset(&ch_p, 0, sizeof(ch_p));
					ch_p.channel_instance = h;
					ch_p.h_object_buffer = h_pb_ctx;
					/* Window channel pushbuffer base: without it the
					 * channel never runs, GET stays 0xffffffff and every
					 * flip fails with -EBUSY in nvdisp_pb_make_room(). */
					ch_p.p_control = dev->win_pb[h].dma_addr;
					st = kms_rm_alloc_sized(h_client, NV_KMS_H_NVDISPLAY,
								NV_KMS_H_WIN_CH_BASE + h,
								dev->caps.window_channel_class,
								&ch_p, sizeof(ch_p));
					if (st == 0) {
						void __iomem *wc;

						dev->win_ready[h] = true;
						KMS_MARK("win-channel-alloc");
						/* The window channel may inherit a non-zero GET
						 * from the previous owner of the physical
						 * channel (stock driver).  Align the software
						 * PUT with it, otherwise the first flips land
						 * behind GET and make_room() starves
						 * (GET=0x138 vs PUT=240).  Virtual/headless
						 * devices have no BAR0 window area at all. */
						if (!dev->disp_bar0)
							goto win_crc_notifier;
						wc = dev->disp_bar0 + 0x10000U +
						     h * NV_UDISP_CHANNEL_STRIDE;
						{
							u32 get = readl(wc + 0x004U);

							pr_info("nvidia_rs_modeset: win ch %u initial GET=0x%08x\n",
								h, get);
							if (get != 0xffffffffU &&
							    get < NVDISP_PB_PUT_LIMIT) {
								dev->win_put[h] = get;
							} else if (get != 0xffffffffU) {
								/* GET sits at/past the wrap limit:
								 * wrap before the first flip writes
								 * from 0. */
								dev->win_put[h] = 0;
								nvdisp_pb_kickoff(wc, 0);
							}
						}
win_crc_notifier:
						/* Allocate & bind per-head CRC32 DMA notifier (clc37dcrcnotif.h). */
						/* C97D/CA7D have CRC surface addresses at 0x2150/54, not
						 * SET_CONTEXT_DMA_CRC at 0x2180. Leave optional CRC off
						 * until the address-based notifier is implemented. */
						if (!nvdisp_core_is_c9_plus(dev)) {
							struct nv_rs_modeset_dma_buf *crc_buf =
								&dev->heads[h].crc_notifier_buf;
							u32 h_crc_mem = NV_KMS_H_CRC_MEM_BASE + h;
							u32 h_crc_ctx = NV_KMS_H_CRC_CTX_BASE + h;
							const char *crc_step = "CRC notifier DMA alloc";

							st = 0;
							rc = nv_rs_modeset_dma_alloc(dev->gpu_id,
										     PAGE_SIZE, crc_buf);
							if (rc == 0) {
								memset(crc_buf->cpu_va, 0, crc_buf->size);
								crc_step = "CRC notifier ctxdma";
								st = kms_register_sysmem_ctxdma(
									dev, h_client, h_crc_mem,
									h_crc_ctx, crc_buf);
								if (st == 0) {
									crc_step = "CRC notifier bind";
									st = nv_rs_modeset_gsp_bind_ctxdma(
										dev->gpu_id, h_client,
										NV_KMS_H_CORE_CH, h_crc_ctx);
								}
								if (st != 0)
									nv_rs_modeset_dma_free(crc_buf);
							}
							if (rc == 0 && st == 0) {
								dev->heads[h].crc_notifier_ctxdma =
									h_crc_ctx;
								dev->heads[h].crc_notifier_ready =
									true;
							} else {
								KMS_STEP_FAILED(crc_step, st, rc);
								pr_warn("nvidia_rs_modeset: head %u: %s failed rc=0x%x err=%d; no CRC capture\n",
									h, crc_step, st, rc);
							}
						}
					} else {
						KMS_STEP_FAILED("window channel alloc", st, 0);
						break;
					}
					if (dev->caps.cursor_channel_class != 0) {
						memset(&cur_p, 0, sizeof(cur_p));
						cur_p.channel_instance = h;
						st = kms_rm_alloc(h_client, NV_KMS_H_NVDISPLAY,
								  NV_KMS_H_CURSOR_CH_BASE + h,
								  dev->caps.cursor_channel_class,
								  &cur_p);
						if (st == 0) {
							dev->cursor_ready[h] = true;
						} else {
							KMS_STEP_FAILED("cursor channel alloc", st, 0);
							pr_warn("nvidia_rs_modeset: head %u: cursor channel alloc failed rc=0x%x\n",
								h, st);
						}
					}
				}
				/* Keep the initialized Core and each allocated Window visible
				 * to teardown even after a later allocation fails. */
				dev->hw_channels_ready = core_init_ok;
				if (core_init_ok && h == head_count)
					ca_capture_boot_route(dev, head_count);
			} else {
				KMS_STEP_FAILED("core channel alloc", st, 0);
				pr_warn("nvidia_rs_modeset: core channel alloc failed rc=0x%x\n", st);
			}
		} else {
			KMS_STEP_FAILED("core push buffer ctxdma", st, 0);
			pr_warn("nvidia_rs_modeset: core push buffer setup (register_mem/alloc_ctxdma) failed rc=0x%x\n",
				st);
		}
	} else if (dev->caps.display_present && dev->caps.core_channel_class != 0 &&
		   dev->caps.window_channel_class != 0) {
		KMS_STEP_FAILED("core push buffer DMA alloc", 0, rc);
		pr_warn("nvidia_rs_modeset: core push buffer DMA alloc failed err=%d\n", rc);
	}

	dev->rm_disp_ready = true;

done:
	pr_info("nvidia_rs_modeset: display session init done: h_client=0x%x notify=%u core=%u win=%u%u%u%u failed=%s rc=0x%x err=%d\n",
		dev->h_client, dev->notify_ready, dev->hw_channels_ready,
		dev->win_ready[0] ? 1U : 0U, dev->win_ready[1] ? 1U : 0U,
		dev->win_ready[2] ? 1U : 0U, dev->win_ready[3] ? 1U : 0U,
		fail_step ? fail_step : "none", fail_rc, fail_err);
	KMS_MARK("done");
#undef KMS_STEP_FAILED
#undef KMS_MARK
}

static struct nv_rs_kms_device *kms_dev_get(struct nv_rs_kms_device *dev)
{
	if (!dev)
		return NULL;
	mutex_lock(&nv_rs_kms_lock);
	if (dev->refcount == 0 || kms_dev_removing_locked(dev)) {
		mutex_unlock(&nv_rs_kms_lock);
		return NULL;
	}
	dev->refcount++;
	mutex_unlock(&nv_rs_kms_lock);
	return dev;
}

static void kms_cancel_vblank_waiters(struct nv_rs_kms_device *dev,
				      struct nv_rs_modeset_file *owner_file,
				      u32 owner_device_handle, bool all)
{
	LIST_HEAD(dropped);
	struct nv_rs_vblank_waiter *w, *tmp;
	int i;

	if (!dev)
		return;
	mutex_lock(&nv_rs_kms_lock);
	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
		list_for_each_entry_safe(w, tmp, &dev->heads[i].vblank_waiters, link) {
			if (all ||
			    (w->owner_file == owner_file &&
			     (owner_device_handle == 0 ||
			      w->owner_device_handle == owner_device_handle))) {
				list_move_tail(&w->link, &dropped);
				if (atomic_dec_and_test(&dev->heads[i].vblank_waiters_count) &&
				    !dev->gpu_id)
					kms_virtual_last_waiter_cancelled(&dev->heads[i]);
			}
		}
	}
	mutex_unlock(&nv_rs_kms_lock);

	list_for_each_entry_safe(w, tmp, &dropped, link) {
		list_del(&w->link);
		if (w->ev_filp)
			fput(w->ev_filp);
		kfree(w);
	}

	/* Wait for any in-flight worker delivery pass that already detached a waiter
	 * for this device handle before FREE_DEVICE returns (without disturbing other
	 * clients' queued waiters). */
	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
		mutex_lock(&dev->heads[i].vblank_deliver_lock);
		mutex_unlock(&dev->heads[i].vblank_deliver_lock);
	}
}

/* Map the NvDisplay user area (0x680000..0x6e0000: Core, Window, WindowImm,
 * CursorImm).  kms_init_rm_display_session() programs the core channel and
 * aligns the window push-buffer PUT against the inherited GET, so the mapping
 * must exist before that call -- upstream maps it later only because its
 * display session never touches disp_bar0. */
static void kms_map_disp_bar0(struct nv_rs_kms_device *dev)
{
	if (!dev->caps.display_present || dev->caps.bar0_phys == 0 ||
	    dev->caps.bar0_size < (NV_UDISP_NVDISP_CORE_BASE + 0x60000ULL))
		return;
	/* Guard each mapping by its own pointer: a retry after only one of the
	 * two ioremaps failed must not throw away the mapping that worked. */
	if (!dev->disp_bar0)
		dev->disp_bar0 = ioremap(dev->caps.bar0_phys + NV_UDISP_NVDISP_CORE_BASE,
					 0x60000UL);
	if (!dev->disp_fe)
		dev->disp_fe = ioremap(dev->caps.bar0_phys + 0x600000ULL, 0x40000UL);
}

/* Drops both mappings of kms_map_disp_bar0(). */
static void kms_unmap_disp_bar0(struct nv_rs_kms_device *dev)
{
	if (dev->disp_bar0) {
		iounmap(dev->disp_bar0);
		dev->disp_bar0 = NULL;
	}
	if (dev->disp_fe) {
		iounmap(dev->disp_fe);
		dev->disp_fe = NULL;
	}
}

static void kms_dp_retain_masks_locked(u32 gpu_id, u32 sink, u32 fec,
				       u32 fec_ready)
{
	struct nv_rs_kms_retained_dsc_cleanup *dst = NULL;
	struct nv_rs_kms_device *live;
	u32 i;

	if ((sink | fec | fec_ready) == 0U)
		return;
	/* If a live device for this GPU already holds an active RM client,
	 * deliver newly-retired masks directly so it never misses them. */
	list_for_each_entry(live, &nv_rs_kms_devices, link) {
		if (live->gpu_id == gpu_id && live->refcount > 0 && live->h_client != 0U) {
			live->dsc_teardown_sink_mask |= sink;
			live->dsc_teardown_fec_mask |= fec;
			live->dsc_teardown_fec_ready_mask |= fec_ready;
			live->heads[0].hw_pending_cleanup_dpy_mask |= sink | fec | fec_ready;
			live->dsc_teardown_gen++;
			return;
		}
	}
	for (i = 0; i < NV_RS_KMS_MAX_RETAINED_DSC; i++) {
		if (nv_rs_retained_dsc_cleanups[i].active &&
		    nv_rs_retained_dsc_cleanups[i].gpu_id == gpu_id) {
			dst = &nv_rs_retained_dsc_cleanups[i];
			break;
		}
		if (!nv_rs_retained_dsc_cleanups[i].active && !dst)
			dst = &nv_rs_retained_dsc_cleanups[i];
	}
	if (dst) {
		dst->active = true;
		dst->gpu_id = gpu_id;
		dst->sink_mask |= sink;
		dst->fec_mask |= fec;
		dst->fec_ready_mask |= fec_ready;
	}
}

static void kms_dp_retain_pending_cleanups(struct nv_rs_kms_device *dev,
					   u32 exclude_mask)
{
	u32 sink, fec, fec_ready;

	if (!dev)
		return;
	mutex_lock(&nv_rs_kms_lock);
	sink = dev->dsc_teardown_sink_mask & ~exclude_mask;
	fec = dev->dsc_teardown_fec_mask & ~exclude_mask;
	fec_ready = dev->dsc_teardown_fec_ready_mask & ~exclude_mask;
	kms_dp_retain_masks_locked(dev->gpu_id, sink, fec, fec_ready);
	dev->dsc_teardown_sink_mask &= exclude_mask;
	dev->dsc_teardown_fec_mask &= exclude_mask;
	dev->dsc_teardown_fec_ready_mask &= exclude_mask;
	mutex_unlock(&nv_rs_kms_lock);
}

/* The client is gone: either the firmware confirmed its free or the teardown of its GPU confirmed
 * the firmware stopped.  The record can go, but the sink-side work it still holds cannot: a stopped
 * firmware proves nothing about whether the monitor was told to disable DSC or FEC,
 * so those masks move to the retained-DSC table where the next device on this GPU adopts them
 * and retries the link work.  The caller has already marked the record retiring and linked it into
 * the retiring list, so a concurrent open cannot pick the same record. */
static void kms_bar1_restore_cursor_del_locked(struct nv_rs_kms_device *dev,
					       struct nv_rs_kms_mem_entry *entry)
{
	if (dev && dev->bar1_restore_next == entry)
		dev->bar1_restore_next = (entry->link.next == &dev->mem_list) ?
			NULL : list_next_entry(entry, link);
}

static void kms_bar1_restore_reset_dev_locked(struct nv_rs_kms_device *dev)
{
	dev->bar1_restore_pass = 0;
	dev->bar1_restore_next = NULL;
	dev->bar1_restore_done = false;
	dev->bar1_restore_retry_needed = false;
}

static void kms_release_retained_mem_list(struct list_head *list, u32 gpu_id);

static void kms_retained_session_release(struct nv_rs_kms_retained_session *s)
{
	unsigned long flags;
	int i;

	mutex_lock(&nv_rs_kms_lock);
	spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
	list_del_init(&s->retiring_link);
	spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
	list_del_init(&s->link);
	kms_dp_retain_masks_locked(s->gpu_id, s->unquiesced_sink_mask,
				   s->unquiesced_fec_mask,
				   s->unquiesced_fec_ready_mask);
	mutex_unlock(&nv_rs_kms_lock);
	if (s->core_pb.os_handle)
		nv_rs_modeset_dma_free(&s->core_pb);
	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
		if (s->crc_notifier_buf[i].os_handle)
			nv_rs_modeset_dma_free(&s->crc_notifier_buf[i]);
		if (s->win_pb[i].os_handle)
			nv_rs_modeset_dma_free(&s->win_pb[i]);
	}
	kms_release_retained_mem_list(&s->retained_mem_list, s->gpu_id);
	/* One free covers the whole client, so any buffer the core module still holds
	 * for it is free too: a second free of the same handle would only come back
	 * invalid and leave those buffers parked. */
	nv_rs_modeset_dma_release_client(s->gpu_id, s->dma_session_id, s->h_client);
	kfree(s);
}

/* Releases the retained records of a GPU whose teardown confirmed that the firmware stopped.  The
 * verdict means the handles of that generation are dead, so freeing one of them can only answer
 * INVALID_OBJECT_HANDLE; a record that keeps such a handle would answer -EBUSY to every reopen,
 * because local retirement gives a record up only on a confirmed free.
 *
 * The caller must hold nv_rs_kms_open_lock, and that is what binds the verdict to these records: a
 * session is created and closed only under that mutex, and the reclaimer that consumes the verdict
 * runs inside the open it belongs to, also under it.  With the mutex held no successor session can
 * start, close, or consume the verdict, so every record this scan sees predates the verdict that is
 * about to release it.
 *
 * Returns false when a record of this GPU was left behind because another caller is retiring it.
 * The caller then has to wait and scan again: a record can hold buffers without holding any sink
 * mask, so the -EBUSY gate would not see it, the open would go on to spend the verdict in the
 * reclaimer, and the stopped path would never release that record again.  Reading the verdict without the mutex, as the first version did, let a
 * second opener retire the old records, consume the verdict itself, open, close and publish a fresh
 * record while the first opener was paused -- and that fresh record was then released with DMA
 * buffers its own firmware still owned. */
static bool kms_retained_session_stop_confirmed(u32 gpu_id, u64 dma_session_id)
{
	return nv_rs_modeset_dma_gpu_session_stop_confirmed(gpu_id, dma_session_id);
}

static bool kms_release_stopped_retained_sessions(u32 gpu_id)
{
	if (gpu_id == 0U)
		return true;

	for (;;) {
		struct nv_rs_kms_retained_session *s, *victim = NULL;
		unsigned long flags;

		mutex_lock(&nv_rs_kms_lock);
		list_for_each_entry(s, &nv_rs_retained_session_list, link) {
			/* A retry on the lockless path may already be freeing this record; it
			 * holds no open lock, so the scan has to skip it instead of linking
			 * retiring_link a second time.  The skip is reported to the caller,
			 * which waits for that retry and scans again before the verdict can be
			 * spent. */
			if (s->gpu_id == gpu_id && !s->retiring &&
			    kms_retained_session_stop_confirmed(gpu_id, s->dma_session_id)) {
				victim = s;
				break;
			}
		}
		if (victim) {
			victim->retiring = true;
			spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
			list_add_tail(&victim->retiring_link,
				      &nv_rs_kms_retiring_sessions);
			spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
		}
		mutex_unlock(&nv_rs_kms_lock);
		if (!victim) {
			/* Nothing selectable, but a record of this GPU may still exist under
			 * another caller's retirement.  Report that instead of claiming the set
			 * is settled: the caller must not let the reclaimer spend the verdict
			 * while such a record can come back into the scan. */
			mutex_lock(&nv_rs_kms_lock);
			list_for_each_entry(s, &nv_rs_retained_session_list, link) {
				if (s->gpu_id == gpu_id && s->retiring &&
				    kms_retained_session_stop_confirmed(gpu_id, s->dma_session_id)) {
					mutex_unlock(&nv_rs_kms_lock);
					return false;
				}
			}
			mutex_unlock(&nv_rs_kms_lock);
			return true;
		}
		pr_info("nvidia_rs_modeset: gpu %u firmware confirmed stopped, releasing retained client 0x%x without an RM free\n",
			gpu_id, victim->h_client);
		kms_retained_session_release(victim);
		wake_up_all(&nv_rs_kms_close_wq);
	}
}

static void kms_retire_retained_sessions(u32 gpu_id, bool filter_gpu)
{
	u64 cursor_seq = 0ULL;
	u64 limit_seq = 0ULL;
	bool have_limit = false;

	for (;;) {
		struct nv_rs_kms_retained_session *s, *target = NULL;
		u64 target_seq = U64_MAX;
		u32 h_client = 0U, st;

		mutex_lock(&nv_rs_kms_lock);
		if (!have_limit) {
			list_for_each_entry(s, &nv_rs_retained_session_list, link) {
				if (s->seq == 0ULL)
					s->seq = (u64)atomic64_inc_return(&nv_rs_retire_seq_gen);
				if (s->seq > limit_seq)
					limit_seq = s->seq;
			}
			have_limit = true;
		}
		list_for_each_entry(s, &nv_rs_retained_session_list, link) {
			if (s->seq == 0ULL)
				s->seq = (u64)atomic64_inc_return(&nv_rs_retire_seq_gen);
			if (filter_gpu && s->gpu_id != gpu_id)
				continue;
			if (s->retiring || s->seq <= cursor_seq || s->seq > limit_seq)
				continue;
			if (s->seq < target_seq) {
				target = s;
				target_seq = s->seq;
			}
		}
		if (target) {
			unsigned long flags;

			target->retiring = true;
			spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
			list_add_tail(&target->retiring_link, &nv_rs_kms_retiring_sessions);
			spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
			cursor_seq = target_seq;
			h_client = target->h_client;
		}
		mutex_unlock(&nv_rs_kms_lock);
		if (!target)
			break;

		st = kms_rm_free_status(h_client, 0, h_client);
		if (st == 0U || st == 0x57U /* NV_ERR_OBJECT_NOT_FOUND */) {
			kms_retained_session_release(target);
		} else {
			unsigned long flags;

			mutex_lock(&nv_rs_kms_lock);
			spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
			list_del_init(&target->retiring_link);
			spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
			target->retiring = false;
			mutex_unlock(&nv_rs_kms_lock);
		}
		wake_up_all(&nv_rs_kms_close_wq);
	}
}

static bool kms_has_retiring_session_locked(u32 gpu_id)
{
	struct nv_rs_kms_retained_session *s;

	list_for_each_entry(s, &nv_rs_retained_session_list, link) {
		if (s->gpu_id == gpu_id && s->retiring)
			return true;
	}
	return false;
}

static bool kms_has_retiring_session(u32 gpu_id)
{
	struct nv_rs_kms_retained_session *s;
	unsigned long flags;
	bool found = false;

	spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
	list_for_each_entry(s, &nv_rs_kms_retiring_sessions, retiring_link) {
		if (s->gpu_id == gpu_id) {
			found = true;
			break;
		}
	}
	spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
	return found;
}

static bool kms_has_unquiesced_retained_session_locked(u32 gpu_id)
{
	struct nv_rs_kms_retained_session *s;

	list_for_each_entry(s, &nv_rs_retained_session_list, link) {
		if (s->gpu_id == gpu_id &&
		    (s->unquiesced_sink_mask | s->unquiesced_fec_mask |
		     s->unquiesced_fec_ready_mask) != 0U)
			return true;
	}
	return false;
}

static void kms_dp_adopt_retained_cleanups_locked(struct nv_rs_kms_device *dev)
{
	u32 i;

	if (!dev)
		return;
	for (i = 0; i < NV_RS_KMS_MAX_RETAINED_DSC; i++) {
		struct nv_rs_kms_retained_dsc_cleanup *r =
			&nv_rs_retained_dsc_cleanups[i];

		if (!r->active || r->gpu_id != dev->gpu_id)
			continue;
		dev->dsc_teardown_sink_mask |= r->sink_mask;
		dev->dsc_teardown_fec_mask |= r->fec_mask;
		dev->dsc_teardown_fec_ready_mask |= r->fec_ready_mask;
		dev->heads[0].hw_pending_cleanup_dpy_mask |=
			r->sink_mask | r->fec_mask | r->fec_ready_mask;
		if ((r->sink_mask | r->fec_mask | r->fec_ready_mask) != 0U)
			dev->dsc_teardown_gen++;
		memset(r, 0, sizeof(*r));
	}
}

static bool kms_has_closing_device(u32 gpu_id)
{
	struct nv_rs_kms_device *cdev;
	unsigned long flags;
	bool found = false;

	spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
	list_for_each_entry(cdev, &nv_rs_kms_closing_devices, closing_link) {
		if (cdev->gpu_id == gpu_id) {
			found = true;
			break;
		}
	}
	spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
	return found;
}

static void kms_put_device_locked(struct nv_rs_kms_device *dev);
static bool kms_bar1_quiesce_active_locked(u32 gpu_id);

static int kms_open_device(u32 gpu_id, struct nv_rs_kms_device **out_dev)
{
	struct nv_rs_kms_device *dev, *existing;
	struct nv_rs_kms_gpu_caps probe_caps;
	bool gpu_bound;
	bool settled;
	int i, rc;

	if (!out_dev)
		return -EINVAL;

	/* Probe outside nv_rs_kms_lock (queries nvidia_rs under nv_rs_rmapi_lock)
	 * so a GPU bound after a placeholder was opened never reuses the placeholder
	 * (#1674). */
	gpu_bound = (gpu_id != 0 &&
		     nv_rs_modeset_query_gpu_caps(gpu_id, &probe_caps) == 0);

	/* Fast path for an already-live device runs without nv_rs_kms_open_lock
	 * so opens on an active GPU never block behind another GPU's RM init or
	 * retained-session retirement. First-open retries ONLY this GPU's retained
	 * sessions outside nv_rs_kms_open_lock and refuses to publish a new device
	 * while an unretired session still holds unquiesced DSC/power-off work. */
	for (;;) {
		mutex_lock(&nv_rs_kms_lock);
		/* the GPU's removal has begun: neither the live device nor a new one is handed out */
		if (kms_gpu_removing_locked(gpu_id)) {
			mutex_unlock(&nv_rs_kms_lock);
			return -ENODEV;
		}
		list_for_each_entry(existing, &nv_rs_kms_devices, link) {
			if (existing->gpu_id == gpu_id && existing->refcount > 0 && !existing->removing &&
			    !(gpu_bound && existing->is_placeholder)) {
				if (existing->h_client != 0U)
					kms_dp_adopt_retained_cleanups_locked(existing);
				existing->refcount++;
				mutex_unlock(&nv_rs_kms_lock);
				*out_dev = existing;
				return 0;
			}
		}
		mutex_unlock(&nv_rs_kms_lock);

		kms_retire_retained_sessions(gpu_id, true);
		if (kms_has_closing_device(gpu_id) || kms_has_retiring_session(gpu_id)) {
			wait_event(nv_rs_kms_close_wq,
				   !kms_has_closing_device(gpu_id) &&
				   !kms_has_retiring_session(gpu_id));
			continue;
		}

		mutex_lock(&nv_rs_kms_open_lock);
		settled = kms_release_stopped_retained_sessions(gpu_id);
		mutex_lock(&nv_rs_kms_lock);
		if (kms_gpu_removing_locked(gpu_id)) {
			mutex_unlock(&nv_rs_kms_lock);
			mutex_unlock(&nv_rs_kms_open_lock);
			return -ENODEV;
		}
		list_for_each_entry(existing, &nv_rs_kms_devices, link) {
			if (existing->gpu_id == gpu_id && existing->refcount > 0 && !existing->removing &&
			    !(gpu_bound && existing->is_placeholder)) {
				if (existing->h_client != 0U)
					kms_dp_adopt_retained_cleanups_locked(existing);
				existing->refcount++;
				mutex_unlock(&nv_rs_kms_lock);
				mutex_unlock(&nv_rs_kms_open_lock);
				*out_dev = existing;
				return 0;
			}
		}
		if (!settled || kms_has_closing_device(gpu_id) ||
		    kms_has_retiring_session_locked(gpu_id)) {
			mutex_unlock(&nv_rs_kms_lock);
			mutex_unlock(&nv_rs_kms_open_lock);
			wait_event(nv_rs_kms_close_wq,
				   !kms_has_closing_device(gpu_id) &&
				   !kms_has_retiring_session(gpu_id));
			continue;
		}
		if (kms_has_unquiesced_retained_session_locked(gpu_id)) {
			mutex_unlock(&nv_rs_kms_lock);
			mutex_unlock(&nv_rs_kms_open_lock);
			return -EBUSY;
		}
		break;
	}
	kms_creating_begin_locked(gpu_id);
	mutex_unlock(&nv_rs_kms_lock);

	dev = kzalloc(sizeof(*dev), GFP_KERNEL);
	if (!dev) {
		kms_creating_drop();
		mutex_unlock(&nv_rs_kms_open_lock);
		return -ENOMEM;
	}
	dev->session_retention = kzalloc(sizeof(*dev->session_retention), GFP_KERNEL);
	if (!dev->session_retention) {
		kfree(dev);
		kms_creating_drop();
		mutex_unlock(&nv_rs_kms_open_lock);
		return -ENOMEM;
	}
	INIT_LIST_HEAD(&dev->bar1_put_link);

	INIT_LIST_HEAD(&dev->closing_link);
	mutex_init(&dev->conn_probe_lock);
	ida_init(&dev->fb_slot_ida);
	mutex_init(&dev->scanout_bind_lock);
	mutex_init(&dev->commit_lock);
	for (i = 0; i < (int)ARRAY_SIZE(dev->dp_aux_lock); i++)
		mutex_init(&dev->dp_aux_lock[i]);
#ifdef KBUILD_MODNAME
	INIT_DELAYED_WORK(&dev->hotplug_work, kms_hotplug_work_fn);
#else
	INIT_WORK(&dev->hotplug_work, kms_hotplug_work_fn);
#endif
	INIT_LIST_HEAD(&dev->link); /* Also valid for rollback before publication. */
	dev->refcount = 1;
	dev->gpu_id = gpu_id;
	dev->hotplug_irq_slot = -1;
	INIT_LIST_HEAD(&dev->mem_list);
	spin_lock_init(&dev->retained_mem_lock);
	INIT_LIST_HEAD(&dev->retained_mem_list);
	INIT_LIST_HEAD(&dev->vblank_sem_list);
	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
		dev->heads[i].dev = dev;
		dev->heads[i].head = (u32)i;
		atomic_set(&dev->heads[i].vblank_enabled, 0);
		atomic_set(&dev->heads[i].vblank_waiters_count, 0);
		atomic64_set(&dev->heads[i].hw_vblank_seq, 0);
		dev->heads[i].virt_vblank_seq = 0;
		dev->heads[i].sem_hw_seq = 0;
		spin_lock_init(&dev->heads[i].vblank_work_lock);
		mutex_init(&dev->heads[i].vblank_deliver_lock);
		dev->heads[i].vblank_irq_slot = -1;
		INIT_LIST_HEAD(&dev->heads[i].vblank_waiters);
		INIT_DELAYED_WORK(&dev->heads[i].vblank_work, kms_vblank_work_fn);
		kms_virtual_timer_init(&dev->heads[i]);
	}

	if (gpu_id != 0) {
		rc = nv_rs_modeset_query_gpu_caps(gpu_id, &dev->caps);
		if (rc == 0) {
			/* The display session programs the core channel and aligns the
			 * window PUT against the inherited GET, so the user area has to be
			 * mapped before it runs.  A display device whose mapping did not
			 * come up can never submit a commit, and no later call redoes the
			 * channel setup, so it is refused here -- while no RM object exists
			 * to unwind.  Publishing it instead would answer -EIO to every flip
			 * for the rest of the device's life. */
			kms_map_disp_bar0(dev);
			if (dev->caps.display_present && dev->caps.bar0_phys != 0 &&
			    !dev->disp_bar0) {
				pr_warn("nvidia_rs_modeset: display user area unmappable, refusing to open gpu_id=%u\n",
					gpu_id);
				/* The front-end mapping is separate and may have come
				 * up while the user area did not; nothing else owns it
				 * once the device is dropped here. */
				kms_unmap_disp_bar0(dev);
				ida_destroy(&dev->fb_slot_ida);
				mutex_destroy(&dev->scanout_bind_lock);
				mutex_destroy(&dev->commit_lock);
				for (i = 0; i < (int)ARRAY_SIZE(dev->dp_aux_lock); i++)
					mutex_destroy(&dev->dp_aux_lock[i]);
				kfree(dev->session_retention);
				kfree(dev);
				kms_creating_drop();
				mutex_unlock(&nv_rs_kms_open_lock);
				return -ENODEV;
			}
			if (nv_rs_modeset_open_gpu(gpu_id, NULL) == 0) {
				dev->rm_open = true;
				dev->dma_session_id = nv_rs_modeset_dma_gpu_current_session(gpu_id);
				/* A teardown whose client free GSP-RM refused parked its
				 * buffers in the core module.  Retry that free here: the RM
				 * path is alive again, and no client of this open exists yet,
				 * so the numeric handle the parked entry names cannot belong
				 * to a live client of ours. */
				nv_rs_modeset_dma_reclaim(gpu_id);
				kms_init_rm_display_session(dev);
			} else {
				/* The device is published without a display session, so a
				 * failed RM open costs no DRM node. It holds no power
				 * reference: the GPU may sleep (rtd3_enable), and the
				 * teardown reads whatever is still mapped. */
				kms_unmap_disp_bar0(dev);
			}
		} else {
			/* Fallback defaults for non-registered / synthetic PCI device. */
			dev->is_placeholder = true;
			dev->caps.gpu_id = gpu_id;
			dev->caps.display_present = 1;
			dev->caps.max_heads = 2;
			dev->caps.max_sors = 4;
			dev->caps.max_windows = 4;
			dev->caps.generic_page_kind = 0x06;
			dev->caps.page_kind_generation = 2;
			dev->caps.sector_layout = 1;
		}
	} else {
		/* Headless / QEMU platform fallback device. */
		dev->caps.gpu_id = 0;
		dev->caps.display_present = 1;
		dev->caps.max_heads = virtual_heads;
		dev->caps.max_sors = virtual_heads;
		dev->caps.max_windows = 2 * virtual_heads;
		dev->caps.generic_page_kind = 0x06;
		dev->caps.page_kind_generation = 2;
		dev->caps.sector_layout = 1;
	}

	if (dev->num_heads == 0) {
		dev->num_heads = dev->caps.max_heads;
		if (dev->num_heads == 0 || dev->num_heads > NV_RS_KMS_MAX_HEADS)
			dev->num_heads = 1;
	}

	/* 580.178.04 _nv003147kms -> _nv002625kms: a failed Window
	 * allocation tears down the whole session. Once RM has granted Core,
	 * every exposed head needs its primary Window. Keep software and
	 * non-Core devices on their existing paths. Never publish or register
	 * callbacks for a partial session: another open must be able to retry. */
	if (dev->core_ch_ready) {
		for (i = 0; i < (int)dev->num_heads; i++) {
			if (!dev->win_ready[i]) {
				pr_warn("nvidia_rs_modeset: gpu_id=%u missing Window for head %d\n",
					gpu_id, i);
				break;
			}
		}
		if (!dev->hw_channels_ready || i != (int)dev->num_heads) {
			kms_put_device_locked(dev);
			kms_creating_drop();
			mutex_unlock(&nv_rs_kms_open_lock);
			return -EIO;
		}
	}

	/* NvDisplay user area (0x680000..0x6e0000: Core, Window, WindowImm,
	 * CursorImm) is already mapped above, before the display session that needs
	 * it; the mapping is idempotent and gated on its own pointers. */

	if (dev->rm_open) {
		dev->hotplug_irq_slot = nv_rs_modeset_register_irq_callback(
			1, gpu_id, 0xffffffffU, 0,
			(unsigned long)kms_hotplug_irq_trampoline,
			(unsigned long)dev, NULL);
		for (i = 0; i < (int)dev->num_heads && i < NV_RS_KMS_MAX_HEADS; i++) {
			dev->heads[i].vblank_irq_slot = nv_rs_modeset_register_irq_callback(
				2, gpu_id, (u32)i, 0,
				(unsigned long)kms_vblank_irq_trampoline,
				(unsigned long)dev, &dev->heads[i].vblank_irq_armed);
		}
	}

	mutex_lock(&nv_rs_kms_lock);
	dev->bar1_quiesced = kms_bar1_quiesce_active_locked(gpu_id);
	if (dev->h_client != 0U)
		kms_dp_adopt_retained_cleanups_locked(dev);
	/* A removal that began while this device was being set up found it on no list: it marked the creation
	 * (kms_set_gpu_removing), and the device takes that mark here, under the same lock, before anything can reach
	 * it. ALLOC_DEVICE and kms_dev_get then refuse it, whether the GPU's table entry is still there, was evicted,
	 * or was cleared by a probe that brought the GPU back. */
	if (kms_creating_end_locked())
		dev->removing = true;
	list_add_tail(&dev->link, &nv_rs_kms_devices);
	mutex_unlock(&nv_rs_kms_lock);
	/* Only now does kms_idle_blockers() see the device: the setup above needs the GPU awake. */
	if (dev->rm_open) {
		nv_rs_rmapi_kernel_open_lendable(gpu_id, true);
		dev->rm_open_lendable = true;
	}
	mutex_unlock(&nv_rs_kms_open_lock);

	*out_dev = dev;
	return 0;
}

static void kms_init_mem_entry_sync(struct nv_rs_kms_mem_entry *entry)
{
	mutex_init(&entry->mem.bar1_lock);
	mutex_init(&entry->mem.bar1_revoke_lock);
	INIT_LIST_HEAD(&entry->mem.bar1_revokers);
	INIT_LIST_HEAD(&entry->bar1_put_link);
}

static void kms_destroy_mem_entry_sync(struct nv_rs_kms_mem_entry *entry)
{
	mutex_destroy(&entry->mem.bar1_lock);
	mutex_destroy(&entry->mem.bar1_revoke_lock);
}

static bool kms_mutex_lock_until(struct mutex *lock, unsigned long deadline);

static int kms_zap_mem_bar1_revokers_until(struct nv_rs_kms_memory *mem,
					   unsigned long deadline,
					   bool permanent)
{
	struct nv_rs_kms_bar1_revoker *rev;
	void __iomem *unmap_io = NULL;
	int ret = 0;

	/* Mark revoked or peer-suspended under bar1_lock. Reversible prepare
	 * (`!permanent`) only sets bar1_peer_suspended so DRM GEM CPU clients
	 * remain unaffected while waiting for peer DMA-BUF drains. */
	if (!time_after(deadline, jiffies) ||
	    !kms_mutex_lock_until(&mem->bar1_lock, deadline))
		return -EBUSY;
	if (permanent) {
		mem->bar1_revoked = true;
		mem->bar1_suspended = false;
		mem->bar1_peer_suspended = false;
	} else {
		mem->bar1_peer_suspended = true;
	}
	mutex_unlock(&mem->bar1_lock);

	if (!time_after(deadline, jiffies) ||
	    !kms_mutex_lock_until(&mem->bar1_revoke_lock, deadline))
		return -EBUSY;
	list_for_each_entry(rev, &mem->bar1_revokers, link) {
		if (rev->revoke) {
			int err = rev->revoke(rev, deadline, permanent);

			if (err && !ret)
				ret = err;
		}
	}
	mutex_unlock(&mem->bar1_revoke_lock);

	/* Keep mem->kmap_addr mapped until every revoker confirms it dropped
	 * its cached pointer (e.g. s->data); retries or free own the unmap. */
	if (permanent && ret == 0) {
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&mem->bar1_lock, deadline))
			return -EBUSY;
		if (mem->is_vidmem && mem->kmap_addr) {
			unmap_io = (void __iomem __force *)mem->kmap_addr;
			mem->kmap_addr = NULL;
		}
		mutex_unlock(&mem->bar1_lock);
		if (unmap_io)
			iounmap(unmap_io);
	}
	return ret;
}

static int kms_commit_mem_bar1_revokers(struct nv_rs_kms_memory *mem,
					bool permanent,
					bool has_deadline,
					unsigned long deadline)
{
	struct nv_rs_kms_bar1_revoker *rev;
	void __iomem *unmap_io = NULL;
	int ret = 0;

	if (!mem)
		return 0;
	if (has_deadline) {
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&mem->bar1_lock, deadline))
			return -EBUSY;
	} else {
		mutex_lock(&mem->bar1_lock);
	}
	if (permanent) {
		mem->bar1_revoked = true;
		mem->bar1_suspended = false;
		mem->bar1_peer_suspended = false;
	} else if (!mem->bar1_revoked) {
		mem->bar1_suspended = true;
		mem->bar1_peer_suspended = false;
	}
	mutex_unlock(&mem->bar1_lock);

	if (has_deadline) {
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&mem->bar1_revoke_lock, deadline))
			return -EBUSY;
	} else {
		mutex_lock(&mem->bar1_revoke_lock);
	}
	list_for_each_entry(rev, &mem->bar1_revokers, link) {
		if (rev->commit) {
			int err = rev->commit(rev, permanent, has_deadline, deadline);

			if (err && !ret)
				ret = err;
		}
	}
	mutex_unlock(&mem->bar1_revoke_lock);

	if (permanent && ret == 0) {
		if (has_deadline) {
			if (!time_after(deadline, jiffies) ||
			    !kms_mutex_lock_until(&mem->bar1_lock, deadline))
				return -EBUSY;
		} else {
			mutex_lock(&mem->bar1_lock);
		}
		if (mem->is_vidmem && mem->kmap_addr) {
			unmap_io = (void __iomem __force *)mem->kmap_addr;
			mem->kmap_addr = NULL;
		}
		mutex_unlock(&mem->bar1_lock);
		if (unmap_io)
			iounmap(unmap_io);
	}
	return ret;
}

static bool kms_restore_mem_bar1_revokers(u32 gpu_id, struct nv_rs_kms_memory *mem,
					  bool has_deadline, unsigned long deadline)
{
	struct nv_rs_kms_bar1_revoker *rev;
	bool keep_revoked;

	if (!mem)
		return true;
	/* Recheck quiesce state under nv_rs_kms_lock -> bar1_lock so a deferred
	 * rollback worker can never clear a hold installed by a later suspend/commit. */
	if (has_deadline) {
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&nv_rs_kms_lock, deadline))
			return false;
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&mem->bar1_lock, deadline)) {
			mutex_unlock(&nv_rs_kms_lock);
			return false;
		}
	} else {
		mutex_lock(&nv_rs_kms_lock);
		mutex_lock(&mem->bar1_lock);
	}
	keep_revoked = mem->bar1_revoked || kms_bar1_quiesce_active_locked(gpu_id);
	if (!keep_revoked) {
		mem->bar1_suspended = false;
		mem->bar1_peer_suspended = false;
	}
	mutex_unlock(&mem->bar1_lock);
	mutex_unlock(&nv_rs_kms_lock);
	if (keep_revoked)
		return true;

	if (has_deadline) {
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&mem->bar1_revoke_lock, deadline))
			return false;
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&mem->bar1_lock, deadline)) {
			mutex_unlock(&mem->bar1_revoke_lock);
			return false;
		}
	} else {
		mutex_lock(&mem->bar1_revoke_lock);
		mutex_lock(&mem->bar1_lock);
	}
	keep_revoked = mem->bar1_revoked || mem->bar1_suspended ||
		       mem->bar1_peer_suspended;
	mutex_unlock(&mem->bar1_lock);
	if (!keep_revoked) {
		list_for_each_entry(rev, &mem->bar1_revokers, link) {
			if (rev->restore &&
			    rev->restore(rev, has_deadline, deadline) != 0) {
				mutex_unlock(&mem->bar1_revoke_lock);
				return false;
			}
		}
	}
	mutex_unlock(&mem->bar1_revoke_lock);
	return true;
}

static bool kms_release_entry_rm_handles(struct nv_rs_kms_device *dev,
					 struct nv_rs_kms_mem_entry *entry,
					 bool free_vram)
{
	bool slot_free_ok = true;
	u32 h_ctx = entry->mem.rm_ctxdma_handle ?
		    entry->mem.rm_ctxdma_handle :
		    entry->unconfirmed_ctxdma_handle;

	if (h_ctx) {
		if (dev && dev->h_client &&
		    kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE, h_ctx)) {
			entry->mem.rm_ctxdma_handle = 0;
			entry->unconfirmed_ctxdma_handle = 0;
		} else {
			slot_free_ok = false;
			entry->mem.rm_ctxdma_handle = 0;
			entry->unconfirmed_ctxdma_handle = h_ctx;
		}
	}
	if (entry->mem.rm_mem_handle) {
		if (dev && dev->h_client &&
		    kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE,
					  entry->mem.rm_mem_handle)) {
			entry->mem.rm_mem_handle = 0;
		} else {
			slot_free_ok = false;
		}
	}
	/* otherwise the caller retains the entry with its memory */
	if (free_vram && slot_free_ok && dev && entry->mem.vram_token) {
		nv_rs_modeset_vram_free(dev->gpu_id, entry->mem.vram_token);
		entry->mem.vram_token = 0;
	}
	if (dev && entry->fb_slot != 0 && slot_free_ok) {
		ida_free(&dev->fb_slot_ida, entry->fb_slot);
		entry->fb_slot = 0;
	}
	return slot_free_ok;
}

static void kms_release_sysmem_pages(struct nv_rs_kms_mem_entry *entry)
{
	u32 i;

	if (entry->mem.pages) {
		for (i = 0; i < entry->mem.page_count; i++) {
			if (entry->mem.pages[i])
				put_page(entry->mem.pages[i]);
		}
		kvfree(entry->mem.pages);
		entry->mem.pages = NULL;
	}
	if (entry->mem.sysmem_pin_token) {
		nv_rs_rmapi_os_release_kms_pages(entry->mem.sysmem_pin_token);
		entry->mem.sysmem_pin_token = 0;
	}
}

static void kms_release_sysmem_dma(struct nv_rs_kms_mem_entry *entry)
{
	if (entry->sysmem_dma_sgt) {
		dma_unmap_sgtable(entry->sysmem_dma_dev,
				  entry->sysmem_dma_sgt,
				  DMA_TO_DEVICE, 0);
		sg_free_table(entry->sysmem_dma_sgt);
		kfree(entry->sysmem_dma_sgt);
		entry->sysmem_dma_sgt = NULL;
	}
	if (entry->sysmem_dma_dev) {
		put_device(entry->sysmem_dma_dev);
		entry->sysmem_dma_dev = NULL;
	}
}

/* Keeps an entry whose RM free was not confirmed, as GSP-RM may still use its memory, until the free of
 * the device's client is confirmed (stock divergence SD-73). */
static void kms_retain_mem_entry(struct nv_rs_kms_device *dev,
				 struct nv_rs_kms_mem_entry *entry)
{
	unsigned long flags;

	spin_lock_irqsave(&dev->retained_mem_lock, flags);
	list_add_tail(&entry->link, &dev->retained_mem_list);
	spin_unlock_irqrestore(&dev->retained_mem_lock, flags);
}

static void kms_release_retained_mem_list(struct list_head *list, u32 gpu_id)
{
	struct nv_rs_kms_mem_entry *entry, *tmp;

	list_for_each_entry_safe(entry, tmp, list, link) {
		list_del_init(&entry->link);
		if (entry->dma_unconfirmed) {
			unsigned long flags;
			bool held;

			/* the client's free is confirmed: a consumer still using the pages frees them at its release */
			spin_lock_irqsave(&nv_rs_kms_disowned_lock, flags);
			entry->rm_pending = false;
			held = entry->consumer_held;
			spin_unlock_irqrestore(&nv_rs_kms_disowned_lock, flags);
			if (held)
				continue;
		}
		if (entry->mem.vram_token)
			nv_rs_modeset_vram_free(gpu_id, entry->mem.vram_token);
		kms_release_sysmem_dma(entry);
		kms_release_sysmem_pages(entry);
		kms_destroy_mem_entry_sync(entry);
		kfree(entry);
	}
}

/* This module is unloading while a retained session's client free is still unconfirmed, so the
 * backings on its list cannot be released yet and nothing here outlives the unload to release them
 * later.  The core module takes each over (nv_rs_modeset_sysmem_park) with the entry that embeds its
 * record, and releases it on the evidence the session would have waited for: a confirmed free of the
 * client on the next open of the GPU, or the GPU's stop verdict.  No DRM consumer can still hold one
 * here: nvidia_rs_drm links against this module, so it is gone and its last kms_free_memory() has
 * cleared `consumer_held`.  An entry that still claims a consumer is left alone; it leaks, but
 * nothing is freed under a holder. */
static void kms_park_retained_mem_list(struct list_head *list, u32 gpu_id, u32 h_client,
				       u64 dma_session_id)
{
	struct nv_rs_kms_mem_entry *entry, *tmp;

	list_for_each_entry_safe(entry, tmp, list, link) {
		struct nv_rs_modeset_sysmem_park *p = &entry->park;

		list_del_init(&entry->link);
		if (entry->dma_unconfirmed) {
			unsigned long flags;
			bool held;

			spin_lock_irqsave(&nv_rs_kms_disowned_lock, flags);
			held = entry->consumer_held;
			spin_unlock_irqrestore(&nv_rs_kms_disowned_lock, flags);
			if (WARN_ON_ONCE(held))
				continue;
		}
		INIT_LIST_HEAD(&p->link);
		p->pages = entry->mem.pages;
		p->page_count = entry->mem.page_count;
		p->pin_token = entry->mem.sysmem_pin_token;
		p->sgt = entry->sysmem_dma_sgt;
		p->dma_dev = entry->sysmem_dma_dev;
		p->owner = entry;
		p->vram_token = entry->mem.vram_token;
		entry->mem.pages = NULL;
		entry->mem.sysmem_pin_token = 0;
		entry->mem.vram_token = 0;
		entry->sysmem_dma_sgt = NULL;
		entry->sysmem_dma_dev = NULL;
		kms_destroy_mem_entry_sync(entry);
		p->session_id = dma_session_id;
		nv_rs_modeset_sysmem_park(p, gpu_id, h_client);
	}
}

static DEFINE_SPINLOCK(nv_rs_kms_quarantined_lock);
static LIST_HEAD(nv_rs_kms_quarantined_vidmem);
static bool kms_quarantine_exiting;
static void kms_quarantine_work_fn(struct work_struct *work);
static DECLARE_DELAYED_WORK(kms_quarantine_work, kms_quarantine_work_fn);

static void kms_quarantine_reclaim_one_drained(struct nv_rs_kms_mem_entry *entry)
{
	void __iomem *kmap_io = NULL;

	mutex_lock(&entry->mem.bar1_lock);
	if (entry->mem.kmap_addr) {
		kmap_io = (void __iomem __force *)entry->mem.kmap_addr;
		entry->mem.kmap_addr = NULL;
	}
	mutex_unlock(&entry->mem.bar1_lock);
	if (kmap_io)
		iounmap(kmap_io);
	if (entry->quarantine_gpu_id && entry->mem.bar1_cookie) {
		nv_rs_modeset_bar1_unmap(entry->quarantine_gpu_id, entry->mem.bar1_cookie);
		entry->mem.bar1_cookie = 0;
		entry->mem.bar1_phys = 0;
	}
	if (entry->quarantine_h_client) {
		u32 h_ctx = entry->mem.rm_ctxdma_handle ?
			    entry->mem.rm_ctxdma_handle :
			    entry->unconfirmed_ctxdma_handle;

		if (h_ctx && kms_rm_free_confirmed(entry->quarantine_h_client,
						   NV_KMS_H_DEVICE, h_ctx)) {
			entry->mem.rm_ctxdma_handle = 0;
			entry->unconfirmed_ctxdma_handle = 0;
		}
		if (entry->mem.rm_mem_handle &&
		    kms_rm_free_confirmed(entry->quarantine_h_client,
					  NV_KMS_H_DEVICE,
					  entry->mem.rm_mem_handle)) {
			entry->mem.rm_mem_handle = 0;
		}
	}
	if (entry->quarantine_gpu_id && entry->mem.vram_token &&
	    !entry->mem.rm_mem_handle && !entry->mem.rm_ctxdma_handle &&
	    !entry->unconfirmed_ctxdma_handle) {
		nv_rs_modeset_vram_free(entry->quarantine_gpu_id, entry->mem.vram_token);
		entry->mem.vram_token = 0;
	}
}

static void kms_quarantine_work_fn(struct work_struct *work)
{
	LIST_HEAD(pending);
	LIST_HEAD(still_busy);
	struct nv_rs_kms_mem_entry *entry, *tmp;
	unsigned long flags;
	bool requeue = false;

	(void)work;
	spin_lock_irqsave(&nv_rs_kms_quarantined_lock, flags);
	list_splice_init(&nv_rs_kms_quarantined_vidmem, &pending);
	spin_unlock_irqrestore(&nv_rs_kms_quarantined_lock, flags);

	list_for_each_entry_safe(entry, tmp, &pending, link) {
		list_del_init(&entry->link);
		if (!entry->mem.bar1_phys || entry->mem.bar1_zap_done ||
		    kms_zap_mem_bar1_revokers_until(&entry->mem, jiffies + HZ,
						    true) == 0) {
			entry->mem.bar1_zap_done = true;
			entry->mem.bar1_drain_failed = false;
			kms_quarantine_reclaim_one_drained(entry);
			if (!entry->mem.bar1_cookie && !entry->mem.rm_mem_handle &&
			    !entry->mem.rm_ctxdma_handle &&
			    !entry->unconfirmed_ctxdma_handle &&
			    !entry->mem.vram_token) {
				kms_destroy_mem_entry_sync(entry);
				kfree(entry);
				continue;
			}
		}
		list_add_tail(&entry->link, &still_busy);
	}

	if (!list_empty(&still_busy)) {
		spin_lock_irqsave(&nv_rs_kms_quarantined_lock, flags);
		list_splice_tail(&still_busy, &nv_rs_kms_quarantined_vidmem);
		requeue = !kms_quarantine_exiting && nv_rs_kms_wq != NULL;
		if (requeue)
			queue_delayed_work(nv_rs_kms_wq, &kms_quarantine_work,
					   msecs_to_jiffies(1000));
		spin_unlock_irqrestore(&nv_rs_kms_quarantined_lock, flags);
	}
}

static void kms_quarantined_vidmem_free_all(void)
{
	LIST_HEAD(reclaim);
	struct nv_rs_kms_mem_entry *entry, *tmp;
	unsigned long flags;

	/* At module exit all DRM/NVKMS consumers are gone; attempt a final drain
	 * before reclaiming descriptors, and warn if a backing remained undrained. */
	spin_lock_irqsave(&nv_rs_kms_quarantined_lock, flags);
	list_splice_init(&nv_rs_kms_quarantined_vidmem, &reclaim);
	spin_unlock_irqrestore(&nv_rs_kms_quarantined_lock, flags);

	list_for_each_entry_safe(entry, tmp, &reclaim, link) {
		list_del_init(&entry->link);
		if (entry->mem.bar1_phys && !entry->mem.bar1_zap_done &&
		    kms_zap_mem_bar1_revokers_until(&entry->mem,
						    jiffies + 2 * HZ,
						    true) == 0) {
			entry->mem.bar1_zap_done = true;
			entry->mem.bar1_drain_failed = false;
		}
		if (entry->mem.bar1_zap_done || !entry->mem.bar1_phys)
			kms_quarantine_reclaim_one_drained(entry);
		else
			pr_err("nvidia_rs_modeset: unloading with undrained quarantined BAR1/VRAM handle 0x%llx on GPU 0x%08x\n",
			       entry->mem.handle_id, entry->quarantine_gpu_id);
		kms_destroy_mem_entry_sync(entry);
		kfree(entry);
	}
}

static void kms_free_memory_entry(struct nv_rs_kms_device *dev,
				  struct nv_rs_kms_mem_entry *entry)
{
	if (!entry)
		return;
	if (entry->mem.is_vidmem) {
		void __iomem *kmap_io = NULL;
		bool drain_failed = READ_ONCE(entry->mem.bar1_drain_failed);
		bool bar1_drained = !entry->mem.bar1_phys || entry->mem.bar1_zap_done;

		/* Never treat an already-failed drain (possibly with an empty revoker
		 * list after GEM detach) as drained. */
		if (!bar1_drained && !drain_failed) {
			unsigned long zap_deadline = jiffies + 10 * HZ;

			if (kms_zap_mem_bar1_revokers_until(&entry->mem, zap_deadline,
							    true) == 0) {
				entry->mem.bar1_zap_done = true;
				bar1_drained = true;
			}
		}
		if (bar1_drained) {
			mutex_lock(&entry->mem.bar1_lock);
			if (entry->mem.kmap_addr) {
				kmap_io = (void __iomem __force *)entry->mem.kmap_addr;
				entry->mem.kmap_addr = NULL;
			}
			mutex_unlock(&entry->mem.bar1_lock);
			if (kmap_io)
				iounmap(kmap_io);
			if (dev && entry->mem.bar1_cookie) {
				nv_rs_modeset_bar1_unmap(dev->gpu_id, entry->mem.bar1_cookie);
				entry->mem.bar1_cookie = 0;
				entry->mem.bar1_phys = 0;
			}
			if (!kms_release_entry_rm_handles(dev, entry, true) &&
			    dev && entry->mem.vram_token) {
				kms_retain_mem_entry(dev, entry);
				return;
			}
			kms_destroy_mem_entry_sync(entry);
			kfree(entry);
		} else {
			unsigned long qflags;

			/* Removal drain timed out with live peer DMA-BUF mappings/fences:
			 * retain the full entry (bar1_cookie, rm_mem_handle, vram_token,
			 * and sync state) rather than freeing the RM object or entry while
			 * its BAR1 window is still live. */
			pr_err("nvidia_rs_modeset: retaining undrained BAR1/VRAM backing for handle 0x%llx on GPU 0x%08x\n",
			       entry->mem.handle_id, dev ? dev->gpu_id : 0U);
			entry->quarantine_gpu_id = dev ? dev->gpu_id : 0U;
			entry->quarantine_h_client = dev ? dev->h_client : 0U;
			spin_lock_irqsave(&nv_rs_kms_quarantined_lock, qflags);
			list_add_tail(&entry->link, &nv_rs_kms_quarantined_vidmem);
			if (!kms_quarantine_exiting && nv_rs_kms_wq)
				queue_delayed_work(nv_rs_kms_wq, &kms_quarantine_work,
						   msecs_to_jiffies(250));
			spin_unlock_irqrestore(&nv_rs_kms_quarantined_lock, qflags);
		}
		return;
	}
	if (entry->mem.kmap_addr) {
		vunmap(entry->mem.kmap_addr);
		entry->mem.kmap_addr = NULL;
	}
	if (entry->sysmem_dma_sgt) {
		/* A GSP-mirrored pre-C9 scanout sysmem handle holds a live GPU DMA
		 * mapping. Confirm the RM/GSP free before unmapping DMA or releasing
		 * page references; on refusal, transfer ownership to the GPU session's
		 * retained-memory list so cleanup runs once client teardown is confirmed. */
		if (entry->dma_unconfirmed) {
			unsigned long flags;
			bool pending;

			/* the consumer's final release: until the client's free is confirmed, the RM side's owner
			 * (the retained-memory list) keeps the entry and frees it then */
			spin_lock_irqsave(&nv_rs_kms_disowned_lock, flags);
			entry->consumer_held = false;
			pending = entry->rm_pending;
			spin_unlock_irqrestore(&nv_rs_kms_disowned_lock, flags);
			if (pending)
				return;
			kms_release_sysmem_dma(entry);
			kms_release_sysmem_pages(entry);
			kms_destroy_mem_entry_sync(entry);
			kfree(entry);
			return;
		}
		if (!kms_release_entry_rm_handles(dev, entry, false)) {
			if (dev)
				kms_retain_mem_entry(dev, entry);
			return;
		}
		kms_release_sysmem_dma(entry);
		kms_release_sysmem_pages(entry);
	} else {
		/* Release KMS page references before dropping the RM allocation retention / handle
		 * so an imported 0x003e allocation cannot return pages to the sysmem reuse pool
		 * while KMS still holds page references. */
		kms_release_sysmem_pages(entry);
		(void)kms_release_entry_rm_handles(dev, entry, false);
	}
	kms_destroy_mem_entry_sync(entry);
	kfree(entry);
}

/* Called with nv_rs_kms_open_lock held throughout close or open rollback. */
static void kms_put_device_locked(struct nv_rs_kms_device *dev)
{
	struct nv_rs_kms_mem_entry *entry, *tmp;
	bool client_freed = true;
	u32 client_h = 0;
	int i;

	mutex_lock(&nv_rs_kms_lock);
	if (dev->refcount > 1) {
		dev->refcount--;
		mutex_unlock(&nv_rs_kms_lock);
		return;
	}
	dev->refcount = 0;
	list_del_init(&dev->link);
	{
		unsigned long flags;

		spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
		list_add_tail(&dev->closing_link, &nv_rs_kms_closing_devices);
		spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
	}
	mutex_unlock(&nv_rs_kms_lock);

	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
		atomic_set(&dev->heads[i].vblank_enabled, 0);
		kms_virtual_timer_fini(&dev->heads[i]);
		if (dev->heads[i].vblank_irq_slot >= 0) {
			nv_rs_modeset_unregister_irq_callback(
				(u32)dev->heads[i].vblank_irq_slot);
			dev->heads[i].vblank_irq_slot = -1;
		}
	}
	if (dev->hotplug_irq_slot >= 0) {
		nv_rs_modeset_unregister_irq_callback((u32)dev->hotplug_irq_slot);
		dev->hotplug_irq_slot = -1;
	}
	/* Safe under nv_rs_kms_open_lock: the work and the DRM callback it runs
	 * neither open nor close a KMS device. */
#ifdef KBUILD_MODNAME
	cancel_delayed_work_sync(&dev->hotplug_work);
#else
	cancel_work_sync(&dev->hotplug_work);
#endif
	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++)
		cancel_delayed_work_sync(&dev->heads[i].vblank_work);
	kms_cancel_vblank_waiters(dev, NULL, 0, true);

	mutex_lock(&nv_rs_kms_lock);
	list_for_each_entry_safe(entry, tmp, &dev->mem_list, link) {
		kms_bar1_restore_cursor_del_locked(dev, entry);
		list_del(&entry->link);
		kms_free_memory_entry(dev, entry);
	}
	mutex_unlock(&nv_rs_kms_lock);

	/* Quiesce the display engine before the DMA-backed push buffers are
	 * freed.  A ring left with in-flight methods keeps the display PBDMA
	 * reading memory that we are about to hand back to the allocator; the
	 * engine then wedges and the next driver (stock nvidia) times out
	 * allocating its own display push buffer (NV_ERR_TIMEOUT 0x65).
	 * nouveau only destroys the channels once GET has reached PUT. */
	if (dev->disp_bar0 && dev->hw_channels_ready) {
		for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
			void __iomem *wctrl;
			u32 tries;

			if (!dev->win_ready[i])
				continue;
			wctrl = dev->disp_bar0 + 0x10000U + i * NV_UDISP_CHANNEL_STRIDE;
			for (tries = 0; tries < 4000U; tries++) {
				if (readl(wctrl + 0x004U) == dev->win_put[i])
					break;
				udelay(5);
			}
			if (tries == 4000U)
				pr_warn_ratelimited("nvidia_rs_modeset: win ch %u not drained at teardown (put=%u get=0x%08x)\n",
						    i, dev->win_put[i], readl(wctrl + 0x004U));
		}
		for (i = 0; i < 4000; i++) {
			if (readl(dev->disp_bar0 + 0x004U) == dev->core_put)
				break;
			udelay(5);
		}
		if (i == 4000)
			pr_warn_ratelimited("nvidia_rs_modeset: core ch not drained at teardown (put=%u get=0x%08x)\n",
					    dev->core_put, readl(dev->disp_bar0 + 0x004U));
	}

	if (dev->disp_bar0) {
		u32 s, hh;

		/* Snapshot the display engine exactly as we hand it back, so the
		 * next driver's alloc timeout can be correlated with what we left
		 * behind (SOR still clocking, head raster armed, PUT/GET skew). */
		pr_info("nvidia_rs_modeset: teardown core put=%u get=0x%08x\n",
			dev->core_put, readl(dev->disp_bar0 + 0x004U));
		for (hh = 0; hh < NV_RS_KMS_MAX_HEADS; hh++) {
			void __iomem *wctrl = dev->disp_bar0 + 0x10000U +
					      hh * NV_UDISP_CHANNEL_STRIDE;

			if (dev->win_ready[hh])
				pr_info("nvidia_rs_modeset: teardown win %u put=%u get=0x%08x\n",
					hh, dev->win_put[hh], readl(wctrl + 0x004U));
		}
		for (s = 0; s < 4U; s++)
			pr_info("nvidia_rs_modeset: teardown SOR[%u] ctrl=0x%08x\n", s,
				readl(dev->disp_bar0 + 0x0300U + s * 0x20U));
		for (hh = 0; hh < NV_RS_KMS_MAX_HEADS; hh++) {
			void __iomem *hb = dev->disp_bar0 + 0x2000U + hh * 0x400U;

			pr_info("nvidia_rs_modeset: teardown head %u r00=0x%08x r04=0x%08x r08=0x%08x r20=0x%08x r74=0x%08x\n",
				hh, readl(hb + 0x0000U), readl(hb + 0x0004U),
				readl(hb + 0x0008U), readl(hb + 0x0020U),
				readl(hb + 0x0074U));
		}
		if (dev->disp_fe && dev->rm_disp_ready) {
			pr_info("nvidia_rs_modeset: teardown FE pbclient cfg=0x%08x addr=0x%08x\n",
				readl(dev->disp_fe + 0x10010U),
				readl(dev->disp_fe + 0x10014U));
		}
	}

	/* Vblank provenance: hw counts interrupts delivered by the engine
	 * through nv_rs_modeset_irq, sw counts deliveries made by the synthetic
	 * timer in kms_vblank_deliver_work().  hw == sw means every flip
	 * completion we reported came from the fallback timer, not from the
	 * display engine.  Logged outside the disp_bar0 block so it also shows
	 * up for virtual display sessions. */
	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
		struct nv_rs_kms_head_state *hs = &dev->heads[i];

		pr_info("nvidia_rs_modeset: teardown vblank head %d hw=%llu sw=%u enabled=%d\n",
			i,
			(unsigned long long)atomic64_read(&hs->hw_vblank_seq),
			hs->vblank_seq,
			atomic_read(&hs->vblank_enabled));
	}

	/* Per-vector IRQ accounting for the same session: separates "the engine
	 * never raised the display interrupt" from "it was raised and the top
	 * half returned IRQ_NONE". */
	nv_rs_irq_stats_dump();

	{
		u32 unquiesced_mask = 0U;
		u32 h_client = dev->h_client;
		bool root_freed = true;

		if (h_client != 0U) {
			u32 pending_mask;
			bool need_quiesce = (kms_dp_pending_dsc_mask(dev) != 0U);

			for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
				kms_audio_disable_head(dev, &dev->heads[i], false);
				if (kms_head_needs_quiesce(&dev->heads[i])) {
					need_quiesce = true;
					if (kms_hw_detach_head_core(dev, (u32)i, false) == 0) {
						dev->heads[i].hw_active = false;
						dev->heads[i].hw_detach_pending = false;
					} else if (dev->heads[i].hw_dsc_enabled &&
						   dev->heads[i].hw_dpy_id != 0) {
						unquiesced_mask |= dev->heads[i].hw_dpy_id;
					}
				}
				if (dev->heads[i].hw_dsc_enabled && dev->heads[i].hw_dpy_id != 0) {
					u32 dpy = dev->heads[i].hw_dpy_id;

					kms_dp_mark_dsc_cleanup(dev, dpy, dpy, dpy);
					dev->heads[i].hw_dsc_enabled = false;
				}
			}
			if (dev->disp_bar0) {
				iounmap(dev->disp_bar0);
				dev->disp_bar0 = NULL;
			}
			/* Unbind every display channel from its push buffer while both the
			 * channel and the display instance memory it reads still exist, then
			 * free each channel as its own RM object the way upstream does it
			 * (`r535_chan_fini` -> `nvkm_gsp_rm_free(&chan->rm.object)`).  Client
			 * destroy cascades to the children, but the cascade is what leaves the
			 * display engine wedged for the next driver: after a session that really
			 * scanned out, the stock driver's own core-channel alloc (class 0xc57d)
			 * fails with NV_ERR_TIMEOUT 0x65.  Channels are allocated with fixed
			 * pseudo handles, so they can be freed by handle without a descriptor. */
			if (detach_pushbuf && dev->rm_disp_ready) {
				u32 rc;

				rc = nv_rs_modeset_gsp_detach_pushbuf(dev->gpu_id, h_client,
								      dev->caps.core_channel_class, 0U);
				pr_info("nvidia_rs_modeset: teardown detach core class=0x%x rc=0x%x\n",
					dev->caps.core_channel_class, rc);
				for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
					if (dev->win_ready[i]) {
						rc = nv_rs_modeset_gsp_detach_pushbuf(
							dev->gpu_id, h_client,
							dev->caps.window_channel_class, (u32)i);
						pr_info("nvidia_rs_modeset: teardown detach win %d rc=0x%x\n", i, rc);
					}
					if (dev->cursor_ready[i]) {
						rc = nv_rs_modeset_gsp_detach_pushbuf(
							dev->gpu_id, h_client,
							dev->caps.cursor_channel_class, (u32)i);
						pr_info("nvidia_rs_modeset: teardown detach cursor %d rc=0x%x\n", i, rc);
					}
				}
			}
			if (dev->rm_disp_ready) {
				u32 rc;

				for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
					if (dev->cursor_ready[i]) {
						rc = kms_rm_free_status(h_client, NV_KMS_H_NVDISPLAY,
									NV_KMS_H_CURSOR_CH_BASE + (u32)i);
						pr_info("nvidia_rs_modeset: teardown free cursor %d rc=0x%x\n",
							i, rc);
					}
					if (dev->win_ready[i]) {
						rc = kms_rm_free_status(h_client, NV_KMS_H_NVDISPLAY,
								    NV_KMS_H_WIN_CH_BASE + (u32)i);
						pr_info("nvidia_rs_modeset: teardown free win %d rc=0x%x\n",
							i, rc);
					}
				}
				if (dev->core_ch_ready) {
					rc = kms_rm_free_status(h_client, NV_KMS_H_NVDISPLAY,
								NV_KMS_H_CORE_CH);
					pr_info("nvidia_rs_modeset: teardown free core rc=0x%x\n", rc);
				}
			}
			pending_mask = kms_dp_pending_dsc_mask(dev);
			if (need_quiesce && dev->hw_channels_ready && dev->caps.disp_class != 0) {
				/* Free NvDisplay (parent of Core/Window/Cursor channels) before
				 * mutating DP sink DSC/FEC via NV_KMS_H_DISP_COMMON so even a
				 * stalled Core channel cannot still be scanning out compressed pixels. */
				u32 disp_st = kms_rm_free_status(h_client, NV_KMS_H_DEVICE,
								 NV_KMS_H_NVDISPLAY);

				if (disp_st == 0U || disp_st == 0x57U /* NV_ERR_OBJECT_NOT_FOUND */) {
					dev->hw_channels_ready = false;
					unquiesced_mask = 0U;
				}
			}
			pending_mask &= ~unquiesced_mask;
			for (i = 0; i < 32 && pending_mask != 0U; i++) {
				u32 dpy_bit = 1U << i;

				if (pending_mask & dpy_bit) {
					kms_dp_teardown_dsc_gsp(dev, dpy_bit);
					pending_mask &= ~dpy_bit;
				}
			}
			(void)kms_hdmi_drain_pending_disable(dev, 0U);
			{
				u32 root_st = 0xffffU;
				u32 tries = 0;

				/* A channel still mid-flip made the cascading client destroy
				 * time out (NV_ERR_TIMEOUT 0x65), and the client then stayed in
				 * GSP-RM with its channels pinned.  The channels are freed above;
				 * keep a retry here for the client object itself and log the
				 * status so a leftover stays visible. */
				for (tries = 0; tries < 40U; tries++) {
					root_st = kms_rm_free_status(h_client, 0, h_client);
					if (root_st != 0x65U)
						break;
					usleep_range(5000, 10000);
				}
				pr_info("nvidia_rs_modeset: teardown client free rc=0x%x tries=%u\n",
					root_st, tries);
				root_freed = (root_st == 0U ||
					      root_st == 0x57U /* NV_ERR_OBJECT_NOT_FOUND */);
				if (root_freed)
					unquiesced_mask = 0U;
				client_freed = root_freed;
				client_h = h_client;
			}
			dev->h_client = 0;
		} else if (dev->disp_bar0) {
			iounmap(dev->disp_bar0);
			dev->disp_bar0 = NULL;
		}
		/* Already-quiesced displays remain eligible for successor adoption; any
		 * displays still unquiesced after a failed root FREE stay gated until RM
		 * confirms teardown of h_client. */
		kms_dp_retain_pending_cleanups(dev, root_freed ? 0U : unquiesced_mask);
		kms_retire_retained_sessions(dev->gpu_id, true);
		/* Keep FE_PBCLIENT live while GSP-RM executes detach_pushbuf and RmFree
		 * on display channels (prevents 0xffffff92 teardown RPC timeouts on TU102,
		 * refs #2048), then save (SD-98) and stop it before pushbuffer DMA is freed. */
		if (dev->disp_fe && dev->rm_disp_ready) {
			u32 cfg_before = readl(dev->disp_fe + 0x10010U);
			u32 addr_before = readl(dev->disp_fe + 0x10014U);

			kms_save_disp_instmem(dev->gpu_id, cfg_before, addr_before);
			writel(0U, dev->disp_fe + 0x10010U);
			writel(0U, dev->disp_fe + 0x10014U);
			/* Read back: the write is posted only once the
			 * register returns the new value. */
			(void)readl(dev->disp_fe + 0x10014U);
			usleep_range(200, 500);
			pr_info("nvidia_rs_modeset: teardown FE pbclient cfg 0x%08x->0x%08x addr 0x%08x->0x%08x\n",
				cfg_before,
				readl(dev->disp_fe + 0x10010U),
				addr_before,
				readl(dev->disp_fe + 0x10014U));
		}
		if (dev->disp_fe) {
			iounmap(dev->disp_fe);
			dev->disp_fe = NULL;
		}
		if (root_freed) {
			LIST_HEAD(retained_mem);
			unsigned long flags;

			if (dev->core_pb.os_handle)
				nv_rs_modeset_dma_free(&dev->core_pb);
			for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
				dev->heads[i].crc_notifier_ready = false;
				dev->heads[i].crc_notifier_ctxdma = 0;
				dev->heads[i].crc_stop_pending = false;
				if (dev->heads[i].crc_notifier_buf.os_handle)
					nv_rs_modeset_dma_free(&dev->heads[i].crc_notifier_buf);
				if (dev->win_pb[i].os_handle)
					nv_rs_modeset_dma_free(&dev->win_pb[i]);
			}
			spin_lock_irqsave(&dev->retained_mem_lock, flags);
			list_splice_init(&dev->retained_mem_list, &retained_mem);
			spin_unlock_irqrestore(&dev->retained_mem_lock, flags);
			kms_release_retained_mem_list(&retained_mem, dev->gpu_id);
		} else {
			LIST_HEAD(retained_mem);
			unsigned long flags;
			bool has_unconfirmed;

			spin_lock_irqsave(&dev->retained_mem_lock, flags);
			list_splice_init(&dev->retained_mem_list, &retained_mem);
			spin_unlock_irqrestore(&dev->retained_mem_lock, flags);

			has_unconfirmed = (unquiesced_mask != 0U) ||
					  (dev->core_pb.os_handle != NULL) ||
					  !list_empty(&retained_mem);

			for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
				dev->heads[i].crc_notifier_ready = false;
				dev->heads[i].crc_notifier_ctxdma = 0;
				dev->heads[i].crc_stop_pending = false;
				if (dev->heads[i].crc_notifier_buf.os_handle ||
				    dev->win_pb[i].os_handle)
					has_unconfirmed = true;
			}
			if (has_unconfirmed) {
				struct nv_rs_kms_retained_session *ret = dev->session_retention;

				dev->session_retention = NULL;
				pr_warn("nvidia_rs_modeset: root RM FREE failed for client 0x%x; retaining channel DMA and unquiesced DSC mask 0x%x\n",
					h_client, unquiesced_mask);
				if (ret) {
					INIT_LIST_HEAD(&ret->link);
					INIT_LIST_HEAD(&ret->retiring_link);
					INIT_LIST_HEAD(&ret->retained_mem_list);
					list_splice_init(&retained_mem, &ret->retained_mem_list);
					ret->seq = (u64)atomic64_inc_return(&nv_rs_retire_seq_gen);
					ret->gpu_id = dev->gpu_id;
					ret->dma_session_id = dev->dma_session_id;
					ret->h_client = h_client;
					ret->unquiesced_sink_mask =
						dev->dsc_teardown_sink_mask & unquiesced_mask;
					ret->unquiesced_fec_mask =
						dev->dsc_teardown_fec_mask & unquiesced_mask;
					ret->unquiesced_fec_ready_mask =
						dev->dsc_teardown_fec_ready_mask & unquiesced_mask;
					ret->core_pb = dev->core_pb;
					memset(&dev->core_pb, 0, sizeof(dev->core_pb));
					for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
						ret->crc_notifier_buf[i] =
							dev->heads[i].crc_notifier_buf;
						memset(&dev->heads[i].crc_notifier_buf, 0,
						       sizeof(dev->heads[i].crc_notifier_buf));
						ret->win_pb[i] = dev->win_pb[i];
						memset(&dev->win_pb[i], 0,
						       sizeof(dev->win_pb[i]));
					}
					mutex_lock(&nv_rs_kms_lock);
					list_add_tail(&ret->link, &nv_rs_retained_session_list);
					mutex_unlock(&nv_rs_kms_lock);
				}
			}
			dev->dsc_teardown_sink_mask = 0U;
			dev->dsc_teardown_fec_mask = 0U;
			dev->dsc_teardown_fec_ready_mask = 0U;
			dev->dsc_teardown_sleep_mask = 0U;
		}
		/* notify_pb is not part of the upstream retained-session set: GSP-RM
		 * reaches it through a ctxdma of the client that is going away, so it
		 * is parked when the client free is unconfirmed and freed when it is. */
		kms_dma_release(&dev->notify_pb, dev->gpu_id, client_h, client_freed);
		kfree(dev->session_retention);
		dev->session_retention = NULL;
	}
	if (dev->rm_open) {
		if (dev->rm_open_lendable)
			nv_rs_rmapi_kernel_open_lendable(dev->gpu_id, false);
		nv_rs_modeset_close_gpu(dev->gpu_id, NULL);
		dev->rm_open = false;
	}
	{
		unsigned long flags;

		spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
		list_del_init(&dev->closing_link);
		spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
	}
	wake_up_all(&nv_rs_kms_close_wq);
	ida_destroy(&dev->fb_slot_ida);
	mutex_destroy(&dev->scanout_bind_lock);
	mutex_destroy(&dev->commit_lock);
	for (i = 0; i < (int)ARRAY_SIZE(dev->dp_aux_lock); i++)
		mutex_destroy(&dev->dp_aux_lock[i]);
	kfree(dev);
}

static void kms_close_device(struct nv_rs_kms_device *dev)
{
	u32 awake;

	if (!dev)
		return;
	/* Before the lock, which a wake-up may need. Without an RM open there is nothing to wake for, and a runtime suspend
	 * may be what closes the device. */
	awake = dev->rm_open ? nv_rs_idle_get(dev->gpu_id) : 0;

	/* Final close programs the same display registers a concurrent open
	 * would initialize for a new session on this GPU.  The device is off the
	 * list by then, so the open side cannot see it; holding the open lock
	 * across the whole teardown makes the next open wait until the hardware
	 * is quiet.  Openers take this lock first, and close is always entered
	 * with no other nv_rs lock held. */
	mutex_lock(&nv_rs_kms_open_lock);
	kms_put_device_locked(dev);
	mutex_unlock(&nv_rs_kms_open_lock);
	nv_rs_idle_put_all(awake);
}

static int kms_get_gpu_caps(struct nv_rs_kms_device *dev,
			    struct nv_rs_kms_gpu_caps *out_caps)
{
	if (!dev || !out_caps)
		return -EINVAL;
	*out_caps = dev->caps;
	out_caps->max_heads = (u8)dev->num_heads;
	return 0;
}

/* NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO (0x0073028b, 56 bytes): type +0x0c, protocol +0x10,
 * location +0x1c. Stock nvkms reads it once per display ID when it allocates the connector
 * (nvRmGetConnectorORInfo) and derives signalFormat, isDP, isLvds and locationOnChip from it.
 * A display ID on a DP++ port has its own OR protocol: DP_A/B for the DP one, SINGLE_TMDS
 * for the TMDS one, under the same connector type. */
static void kms_query_connector_or_info(struct nv_rs_kms_device *dev,
					struct nv_rs_kms_connector_info *c)
{
	u8 params[56];

	c->or_type = 0;
	c->or_protocol = U32_MAX;
	c->or_location = 0;
	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &c->dpy_id, sizeof(c->dpy_id));
	if (kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			   NV0073_CMD_SPECIFIC_OR_GET_INFO, params, sizeof(params)) != 0)
		return;
	memcpy(&c->or_type, params + 0x0c, sizeof(c->or_type));
	memcpy(&c->or_protocol, params + 0x10, sizeof(c->or_protocol));
	memcpy(&c->or_location, params + 0x1c, sizeof(c->or_location));
}

/* Stock AllocConnector (ogkm-580.178.04 nvkms-rm.c:610-616): a connector uses
 * DPLib iff its OR is a SOR carrying DP_A or DP_B. The TMDS displayId of a DP++
 * connector reports SOR + TMDS and stays on the non-DP path; without OR info
 * (or_type == 0), fall back to the connector type. */
static bool kms_connector_is_dp_signal(const struct nv_rs_kms_connector_info *c)
{
	if (c->or_type != 0U)
		return c->or_type == NV_RS_OR_TYPE_SOR &&
		       (c->or_protocol == NVDISP_SOR_PROTO_DP_A ||
			c->or_protocol == NVDISP_SOR_PROTO_DP_B);
	return c->type == NV_RS_KMS_CONN_DP || c->type == NV_RS_KMS_CONN_EDP;
}

static u32 kms_map_nv0073_connector_type(u32 nv0073_type, u32 disp_type,
					 u8 *out_internal)
{
	*out_internal = 0;
	switch (nv0073_type) {
	case NV0073_CONN_TYPE_DP_INT:
		*out_internal = 1;
		return NV_RS_KMS_CONN_EDP;
	case NV0073_CONN_TYPE_DP_EXT:
		return NV_RS_KMS_CONN_DP;
	case NV0073_CONN_TYPE_HDMI_A:
	case NV0073_CONN_TYPE_HDMI_C:
		return NV_RS_KMS_CONN_HDMI;
	case NV0073_CONN_TYPE_DVI_I:
	case NV0073_CONN_TYPE_DVI_D:
		return NV_RS_KMS_CONN_DVI;
	case NV0073_CONN_TYPE_VGA:
		return NV_RS_KMS_CONN_VGA;
	default:
		if (disp_type == 1)
			return NV_RS_KMS_CONN_VGA;
		return NV_RS_KMS_CONN_DP;
	}
}

/* A registered GPU keeps its single headless fallback. Only the platform device
 * exposes the configurable virtual topology. */
static u32 kms_virtual_connector_count(const struct nv_rs_kms_device *dev)
{
	if (!virtual_display || dev->has_physical_connectors)
		return 0;
	return dev->gpu_id == 0 ? dev->num_heads : 1;
}

static int kms_query_connectors(struct nv_rs_kms_device *dev,
				struct nv_rs_kms_connector_info *out_conns,
				u32 max_conns, u32 *out_count)
{
	u32 supported_mask = 0;
	u32 connected_mask = 0;
	u32 count = 0;
	u32 head_mask;
	u32 bit, dp_mask = 0, edp_mask = 0, hdmi_mask = 0;
	u32 sink_obs_gen[32];
	bool probe_ok = false;

	memset(sink_obs_gen, 0, sizeof(sink_obs_gen));

	if (!dev || !out_conns || !out_count || max_conns == 0)
		return -EINVAL;

	head_mask = (dev->num_heads >= 32) ? 0xffffffffU : ((1U << dev->num_heads) - 1U);

	if (dev->rm_disp_ready) {
		struct nv0073_get_supported_params sup;
		struct nv0073_get_connect_state_params conn;

		memset(&sup, 0, sizeof(sup));
		if (kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
				   NV0073_CMD_SYSTEM_GET_SUPPORTED,
				   &sup, sizeof(sup)) == 0) {
			supported_mask = sup.display_mask;
			probe_ok = true;
		} else {
			bool had_phys;

			mutex_lock(&dev->conn_probe_lock);
			had_phys = dev->has_physical_connectors;
			mutex_unlock(&dev->conn_probe_lock);
			if (had_phys) {
				/* Preserve physical-display classification on transient RM probe failure
				 * so DRM hardware commits are never silently disabled. */
				*out_count = 0;
				return -EIO;
			}
		}
		/* Without the Core and Window channels no commit can reach a monitor (kms_hw_commit_head() returns -EIO).
		 * Report no connector, and no virtual one in place of a real display.
		 * stock divergence SD-62: stock does not register the DRM device at all. */
		if (supported_mask != 0 && !dev->hw_channels_ready) {
			mutex_lock(&dev->conn_probe_lock);
			dev->has_physical_connectors = true;
			dev->connector_probe_ok = true;
			mutex_unlock(&dev->conn_probe_lock);
			pr_warn("nvidia_rs_modeset: no display channels, so displays 0x%x are not offered\n",
				supported_mask);
			*out_count = 0;
			return 0;
		}
		if (supported_mask != 0) {
			u32 retries;
			bool conn_state_ok = false;
			u64 probe_gen;

			/* Record physical-connector presence as soon as GET_SUPPORTED reports
			 * hardware displays so a transient GET_CONNECT_STATE failure never leaves
			 * has_physical_connectors == false on a new device. */
			mutex_lock(&dev->conn_probe_lock);
			dev->has_physical_connectors = true;
			mutex_unlock(&dev->conn_probe_lock);
			for (retries = 0; retries < 5; retries++) {
				u32 st;

				/* Serialize each device's RM GET_CONNECT_STATE sample with its
				 * publication so observations always follow RM sample order,
				 * while dsc_teardown_gen still catches intervening modesets. */
				mutex_lock(&dev->conn_probe_lock);
				mutex_lock(&nv_rs_kms_lock);
				probe_gen = dev->dsc_teardown_gen;
				mutex_unlock(&nv_rs_kms_lock);
				memset(&conn, 0, sizeof(conn));
				conn.display_mask = supported_mask;
				st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
						    NV0073_CMD_SYSTEM_GET_CONNECT_STATE,
						    &conn, sizeof(conn));
				if (st == 0) {
					u32 disconnected;

					connected_mask = conn.display_mask;
					conn_state_ok = true;
					disconnected = supported_mask & ~connected_mask;
					/* Update confirmed disconnect observation and retire stale
					 * absent-sink AUX bits ONLY if no DSC commit/reuse
					 * interleaved; preserve source-side GPU FEC cleanup until
					 * DP_CONFIGURE_FEC(false) succeeds. */
					mutex_lock(&nv_rs_kms_lock);
					if (dev->dsc_teardown_gen == probe_gen) {
						dev->dsc_disconnected_mask =
							(dev->dsc_disconnected_mask & ~connected_mask) |
							disconnected;
						if (disconnected != 0U) {
							dev->dsc_teardown_sink_mask &= ~disconnected;
							dev->dsc_teardown_fec_ready_mask &= ~disconnected;
							dev->dsc_teardown_sleep_mask &= ~disconnected;
						}
					}
					mutex_unlock(&nv_rs_kms_lock);
					/* Generation follows sample order so a later refresh
					 * cannot publish an older connected_mask. The lock is
					 * already held, so this cannot call begin_obs. */
					for (bit = 0; bit < 32U; bit++) {
						u32 id = 1U << bit;

						if ((supported_mask & id) == 0U)
							continue;
						sink_obs_gen[bit] =
							kms_dp_sink_bump_obs_locked(dev, bit);
					}
					mutex_unlock(&dev->conn_probe_lock);
					break;
				}
				mutex_unlock(&dev->conn_probe_lock);
				if (st != 0x55U) /* NV_ERR_NOT_READY */
					break;
				msleep(conn.retry_time_ms ? min_t(u32, conn.retry_time_ms, 100U) : 20U);
			}
			if (!conn_state_ok) {
				*out_count = 0;
				return -EIO;
			}
		}
	}

	for (bit = 0; bit < 32 && count < max_conns; bit++) {
		u32 dpy_id = 1U << bit;
		struct nv_rs_kms_connector_info *c;
		struct nv0073_specific_get_type_params tp;
		struct nv0073_specific_get_connector_data_params cd;
		u32 nv_conn_type = 0;

		if (!(supported_mask & dpy_id))
			continue;

		c = &out_conns[count];
		memset(c, 0, sizeof(*c));
		c->dpy_id = dpy_id;
		c->physical_index = U32_MAX; /* GET_CONNECTOR may not supply an index. */
		c->physical_location = U32_MAX;
		c->sor_index = count % (dev->caps.max_sors ? dev->caps.max_sors : 4);
		/* The encoder mask is immutable after registration. Atomic
		 * validation applies the current firmware-route restrictions. */
		c->possible_heads = head_mask;
		c->connected = (connected_mask & dpy_id) ? 1 : 0;

		memset(&tp, 0, sizeof(tp));
		tp.display_id = dpy_id;
		if (kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
				   NV0073_CMD_SPECIFIC_GET_TYPE, &tp, sizeof(tp)) == 0)
			c->display_type = (u8)tp.display_type;

		memset(&cd, 0, sizeof(cd));
		cd.display_id = dpy_id;
		if (kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
				   NV0073_CMD_SPECIFIC_GET_CONNECTOR,
				   &cd, sizeof(cd)) == 0) {
			c->ddc_partners = cd.ddc_partners;
			if (cd.count > 0) {
				nv_conn_type = cd.data[0].type;
				c->physical_index = cd.data[0].index;
				c->physical_location = cd.data[0].location;
			}
		}
		c->type = kms_map_nv0073_connector_type(nv_conn_type,
							tp.display_type,
							&c->internal);
		static_assert(NVDISP_SOR_PROTO_SINGLE_TMDS_A == NV_RS_KMS_SOR_PROTO_SINGLE_TMDS_A);
		static_assert(NVDISP_SOR_PROTO_SINGLE_TMDS_B == NV_RS_KMS_SOR_PROTO_SINGLE_TMDS_B);
		static_assert(NVDISP_SOR_PROTO_DUAL_TMDS == NV_RS_KMS_SOR_PROTO_DUAL_TMDS);
		static_assert(NVDISP_SOR_PROTO_DP_A == NV_RS_KMS_SOR_PROTO_DP_A);
		static_assert(NVDISP_SOR_PROTO_DP_B == NV_RS_KMS_SOR_PROTO_DP_B);
		static_assert(NV_RS_OR_TYPE_SOR == NV_RS_KMS_OR_TYPE_SOR);
		kms_query_connector_or_info(dev, c);
		if (kms_connector_is_dp_signal(c)) {
			dp_mask |= dpy_id;
			if (c->type == NV_RS_KMS_CONN_EDP)
				edp_mask |= dpy_id;
		} else if (c->type == NV_RS_KMS_CONN_HDMI) {
			hdmi_mask |= dpy_id;
		}
		count++;
	}

	if (!dev->rm_disp_ready || probe_ok) {
		mutex_lock(&dev->conn_probe_lock);
		dev->has_physical_connectors = (count > 0);
		WRITE_ONCE(dev->dp_dpy_mask, dp_mask);
		WRITE_ONCE(dev->edp_dpy_mask, edp_mask);
		dev->hdmi_dpy_mask = hdmi_mask;
		dev->connector_probe_ok = true;
		mutex_unlock(&dev->conn_probe_lock);
	}

	if (dev->rm_disp_ready && !probe_ok) {
		*out_count = 0;
		return -EIO;
	}

	/* Physical DP/eDP only. Virtual fallback connectors are not sinks.
	 * stock divergence SD-19: SET_MANUAL_DISPLAYPORT stays off unless
	 * dp_manual_at_init=1. Stock sends it from the EvoMainLink ctor. */
	if (probe_ok && dev->rm_disp_ready && dp_mask != 0U) {
		u32 id;

		if (dp_manual_at_init) {
			u32 h;
			bool heads_busy = false;

			/* Latch under commit_lock so an SST commit cannot skip
			 * DP_CONFIG_STREAM and then lose RM auto-watermarks.
			 * Heads already attached in automatic mode keep that mode. */
			mutex_lock(&dev->commit_lock);
			for (h = 0; h < dev->num_heads && h < NV_RS_KMS_MAX_HEADS; h++) {
				if (dev->heads[h].hw_active ||
				    dev->heads[h].hw_detach_pending ||
				    dev->heads[h].hw_disable_cleanup_pending) {
					heads_busy = true;
					break;
				}
			}
			if (!heads_busy)
				(void)kms_enable_dp_manual_mode_gsp(dev);
			else
				pr_warn("nvidia_rs_modeset: skip SET_MANUAL_DISPLAYPORT at probe; a head is already attached in automatic DP\n");
			mutex_unlock(&dev->commit_lock);
		}
		for (bit = 0; bit < 32U; bit++) {
			id = 1U << bit;
			if (dp_mask & id)
				kms_dp_refresh_sink_caps_gsp(dev, id,
							     (connected_mask & id) != 0U,
							     sink_obs_gen[bit]);
		}
	}
	if (probe_ok && dev->rm_disp_ready && hdmi_mask != 0U) {
		for (bit = 0; bit < 32U; bit++) {
			u32 id = 1U << bit;

			if (hdmi_mask & id)
				kms_hdmi_refresh_sink_caps_gsp(dev, id,
							       (connected_mask & id) != 0U,
							       sink_obs_gen[bit]);
		}
	}

	/* Headless/VM virtual display fallback when no physical display connectors exist. */
	if (count == 0) {
		u32 virtual_count = min(max_conns, kms_virtual_connector_count(dev));

		for (; count < virtual_count; count++) {
			struct nv_rs_kms_connector_info *c = &out_conns[count];

			memset(c, 0, sizeof(*c));
			c->dpy_id = BIT(count);
			c->physical_index = count;
			c->sor_index = count;
			c->possible_heads = head_mask;
			c->type = NV_RS_KMS_CONN_DP;
			c->display_type = 2u; /* NV0073_CTRL_SPECIFIC_DISPLAY_TYPE_DFP */
			c->connected = 1;
		}
	}

	*out_count = count;
	return 0;
}

static struct mutex *kms_dp_aux_mutex(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	return &dev->dp_aux_lock[dpy_id ? __ffs(dpy_id) : 0];
}

static void kms_dp_sink_record_edid_war(struct nv_rs_kms_device *dev, u32 dpy_id,
					const u8 *edid, u32 len);

/* Shared RM EDID v2 fetch under already-held dp_aux_lock (used by kms_get_edid,
 * kms_dp_fetch_edid_war_locked, and kms_dp_edid_identity_matches_locked). When
 * hdr16_out is NULL, records Stock's EDID disableDpcdPowerOff WAR and 8-byte sink
 * identity on dev->dp_sink; when hdr16_out is non-NULL, copies the first 16 bytes
 * to hdr16_out without mutating dev->dp_sink directly. When note_hdmi is true,
 * also refreshes HDMI Forum SCDS sink caps under the same dp_aux_lock window. */
static int kms_fetch_edid_rm_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
				    u8 *buf, u32 buf_len, u32 min_len,
				    u32 *out_len, u8 *hdr16_out, bool note_hdmi)
{
	struct nv0073_specific_get_edid_v2_params *edid;
	u32 hdmi_gen = 0U;
	u32 st;
	int rc = -ENODATA;

	edid = kzalloc(sizeof(*edid), GFP_KERNEL);
	if (!edid)
		return -ENOMEM;
	if (note_hdmi)
		hdmi_gen = kms_hdmi_begin_edid_obs_locked(dev, dpy_id, buf_len);
	edid->display_id = dpy_id;
	edid->buffer_size = min_t(u32, buf_len, NV_RS_KMS_EDID_MAX_BYTES);
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_SPECIFIC_GET_EDID_V2,
			    edid, sizeof(*edid));
	if (st == 0U && edid->buffer_size >= min_len &&
	    edid->buffer_size <= buf_len &&
	    edid->buffer_size <= NV_RS_KMS_EDID_MAX_BYTES) {
		if (hdmi_gen != 0U)
			kms_hdmi_note_edid_locked(dev, dpy_id, edid->edid_buffer,
						  edid->buffer_size, buf_len,
						  hdmi_gen);
		if (hdr16_out) {
			if (edid->buffer_size >= 16U)
				memcpy(hdr16_out, edid->edid_buffer, 16U);
		} else if (edid->buffer_size >= 12U) {
			kms_dp_sink_record_edid_war(dev, dpy_id, edid->edid_buffer,
						    edid->buffer_size);
		}
		if (buf)
			memcpy(buf, edid->edid_buffer, edid->buffer_size);
		if (out_len)
			*out_len = edid->buffer_size;
		rc = 0;
	} else if (hdmi_gen != 0U) {
		kms_hdmi_note_edid_locked(dev, dpy_id, NULL, 0U, buf_len, hdmi_gen);
	}
	kfree(edid);
	return rc;
}

static int kms_get_edid(struct nv_rs_kms_device *dev, u32 dpy_id,
			u8 *buf, u32 buf_len, u32 *out_len)
{
	int rc;

	if (!dev || !buf || !out_len || buf_len < 128)
		return -EINVAL;
	*out_len = 0;

	if (dev->rm_disp_ready && dev->has_physical_connectors) {
		mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
		rc = kms_fetch_edid_rm_locked(dev, dpy_id, buf, buf_len, 128U,
					      out_len, NULL, true);
		mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
		return rc;
	}

	if (is_power_of_2(dpy_id) && dpy_id < BIT(kms_virtual_connector_count(dev))) {
		memcpy(buf, nv_rs_virtual_edid, sizeof(nv_rs_virtual_edid));
		*out_len = sizeof(nv_rs_virtual_edid);
		return 0;
	}
	return -ENODATA;
}

extern int nv_rs_rmapi_register_external_sgt(u32 client, u32 device, u32 handle,
					     u32 gpu_id,
					     const struct sg_table *sgt,
					     u64 size,
					     void (*release_fn)(void *),
					     void *release_priv,
					     struct module *release_owner);

/* Registers a page-backed fallback buffer under `dev->h_client` (class 0x0071) so
 * `0x00003d05` (`EXPORT_OBJECT_TO_FD`) and `0x00003d06` (`IMPORT_OBJECT_FROM_FD`)
 * preserve both RM-exportable ownership and recoverable CPU `struct page *` backing
 * when dynamic BAR1 cannot map a VRAM buffer. Coherency/no-bounce is enforced by
 * `nv_rs_rmapi_register_kms_pages()` (rejecting non-coherent or SWIOTLB-bounced
 * devices so GEM CPU mmap writes can never diverge from GPU DMA views). */
static bool kms_bind_fb_ctxdma(struct nv_rs_kms_device *dev,
			       struct nv_rs_kms_mem_entry *entry,
			       u32 h_mem, u32 h_ctx, bool *ctx_freed_out)
{
	if (dev->caps.window_channel_class >= 0xc97eU ||
	    !kms_alloc_bind_ctxdma(dev, h_ctx, h_mem, entry->mem.size - 1,
				   entry->mem.block_linear, ctx_freed_out))
		return false;
	entry->mem.rm_ctxdma_handle = h_ctx;
	return true;
}

static bool kms_sgt_dma_contiguous(struct sg_table *sgt, u64 expected_size,
				   dma_addr_t *base_out)
{
	struct scatterlist *sg;
	unsigned int i;
	dma_addr_t base = 0, cursor = 0;
	u64 total = 0;

	if (!sgt || sgt->nents == 0 || !base_out)
		return false;
	for_each_sg(sgt->sgl, sg, sgt->nents, i) {
		dma_addr_t addr = sg_dma_address(sg);
		unsigned int len = sg_dma_len(sg);

		if (len == 0)
			continue;
		if (total == 0) {
			base = addr;
			cursor = addr + len;
		} else {
			if (addr != cursor)
				return false;
			cursor += len;
		}
		total += len;
	}
	if (total != expected_size)
		return false;
	*base_out = base;
	return true;
}

static int kms_attach_sysmem_rm_handle(struct nv_rs_kms_device *dev,
				       struct nv_rs_kms_mem_entry *entry)
{
	int slot_id = ida_alloc_range(&dev->fb_slot_ida, 1, 0xffff, GFP_KERNEL);
	u32 h_mem, h_ctx;
	int ret;

	if (slot_id < 0)
		return slot_id;
	h_mem = NV_KMS_H_FB_MEM_BASE + (u32)slot_id;
	h_ctx = NV_KMS_H_FB_CTX_BASE + (u32)slot_id;
	ret = nv_rs_rmapi_register_kms_pages(dev->h_client, NV_KMS_H_DEVICE, h_mem,
					     dev->gpu_id, entry->mem.pages,
					     entry->mem.page_count);
	if (ret) {
		ida_free(&dev->fb_slot_ida, (u32)slot_id);
		return ret;
	}
	entry->fb_slot = (u32)slot_id;
	entry->mem.rm_mem_handle = h_mem;
	if (!entry->mem.no_scanout && dev->caps.window_channel_class < 0xc97eU &&
	    dev->caps.os_device_ptr && entry->mem.pages && entry->mem.page_count > 0) {
		struct device *dma_dev = (struct device *)dev->caps.os_device_ptr;
		struct sg_table *sgt = kzalloc(sizeof(*sgt), GFP_KERNEL);

		if (sgt) {
			dma_addr_t dma_base = 0;

			if (sg_alloc_table_from_pages(sgt, entry->mem.pages,
						      entry->mem.page_count, 0,
						      entry->mem.size,
						      GFP_KERNEL) == 0) {
				if (dma_map_sgtable(dma_dev, sgt, DMA_TO_DEVICE, 0) == 0) {
					if (kms_sgt_dma_contiguous(sgt, entry->mem.size,
								   &dma_base) &&
					    nv_rs_modeset_gsp_register_mem(
						    dev->gpu_id, dev->h_client,
						    NV_KMS_H_DEVICE, h_mem, 0x003eU,
						    (u64)dma_base, entry->mem.size,
						    0, 0) == 0) {
						bool ctx_freed = true;

						entry->sysmem_dma_sgt = sgt;
						entry->sysmem_dma_dev = get_device(dma_dev);
						if (!kms_bind_fb_ctxdma(dev, entry, h_mem,
									h_ctx, &ctx_freed) &&
						    !ctx_freed)
							entry->unconfirmed_ctxdma_handle = h_ctx;
						return 0;
					}
					dma_unmap_sgtable(dma_dev, sgt, DMA_TO_DEVICE, 0);
				}
				sg_free_table(sgt);
			}
			kfree(sgt);
		}
	}
	return 0;
}

/* is_vidmem of an import starts as what userspace asked for: only a video memory address that RM or the allocator
 * returned may be scanned out or mapped. Offset 0 is such an address, fbdev's buffer gets it on GB203 and GB206. */
static bool kms_scanout_vram_unresolved(const struct nv_rs_kms_memory *mem)
{
	return mem && mem->is_vidmem &&
	       !container_of(mem, struct nv_rs_kms_mem_entry, mem)->scanout_vram_valid;
}

/*
 * Gives vidmem a BAR1 address on first CPU access (drm mmap, prime fence context), as stock
 * NVKMS maps surface memory only when a CPU mapping is requested; scanout reads VRAM
 * through the ContextDma and needs none. Order: RM's own BAR1 mapping, the static BAR1
 * window, then the dynamic arena. The arena pages stay until the memory is freed.
 * No lock is held across the RM calls; the result is published under nv_rs_kms_lock ->
 * bar1_lock, and of two callers the second gives its arena mapping back.
 * shortcut: no unmap on the last CPU unmap (stock drops it then); add when the arena fills
 * (stock divergence SD-1964).
 */
static int kms_map_bar1(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem)
{
	struct nv_rs_modeset_vram_alloc q;
	u64 phys = 0, cookie = 0, epoch;
	bool done;
	int rc = 0;

	if (!dev || !mem || !mem->is_vidmem || kms_scanout_vram_unresolved(mem))
		return -EINVAL;
	mutex_lock(&mem->bar1_lock);
	done = mem->bar1_phys != 0;
	if (mem->bar1_revoked)
		rc = -ENODEV;
	mutex_unlock(&mem->bar1_lock);
	if (done || rc)
		return rc;

	epoch = READ_ONCE(dev->bar1_revoke_epoch);
	memset(&q, 0, sizeof(q));
	if (mem->rm_mem_handle && dev->h_client &&
	    nv_rs_modeset_query_rm_mem(dev->h_client, mem->rm_mem_handle, &q) == 0)
		phys = q.bar1_phys;
	if (!phys && nv_rs_modeset_vram_bar1_info(dev->gpu_id, mem->vram_offset, mem->size, &phys) != 0)
		phys = 0;
	if (!phys) {
		rc = nv_rs_modeset_bar1_map(dev->gpu_id, mem->vram_offset, mem->size, &phys, &cookie);
		if (rc == 0 && (!phys || !cookie))
			rc = -ENOMEM;
		if (rc)
			kms_fail(0, "vidmem 0x%llx at 0x%llx: no BAR1 mapping (rc %d)",
				 mem->size, mem->vram_offset, rc);
	}
	if (rc == 0) {
		/* kms_revoke_bar1 bumps the epoch under nv_rs_kms_lock before it picks the
		 * mappings to revoke; one published after that would be missed. */
		mutex_lock(&nv_rs_kms_lock);
		mutex_lock(&mem->bar1_lock);
		if (mem->bar1_revoked || kms_dev_removing_locked(dev) ||
		    (cookie && (dev->bar1_quiesced || dev->bar1_revoke_epoch != epoch))) {
			rc = -ENODEV;
		} else if (!mem->bar1_phys) {
			mem->bar1_cookie = cookie;
			mem->bar1_phys = phys;
			cookie = 0;
			/* the restore after the quiesce clears both */
			if (dev->bar1_quiesced) {
				mem->bar1_suspended = true;
				mem->bar1_peer_suspended = true;
			}
		}
		mutex_unlock(&mem->bar1_lock);
		mutex_unlock(&nv_rs_kms_lock);
	}
	if (cookie)
		nv_rs_modeset_bar1_unmap(dev->gpu_id, cookie);
	return rc;
}

static struct nv_rs_kms_memory *kms_alloc_memory(struct nv_rs_kms_device *dev,
						 u64 size, u8 block_linear,
						 u8 compressible, u32 flags)
{
	struct nv_rs_kms_mem_entry *entry;
	u64 aligned_size, max_bytes;
	u32 page_count, i;

	if (!dev || size == 0)
		return NULL;
	/* A program that imports the buffer could never free it again (stock divergence SD-182), and a compositor
	 * asks for new ones until the memory is full. */
	if (nv_rs_modeset_gpu_quarantined(dev->gpu_id))
		return NULL;

	/* All three paths below allocate uncompressed memory; callers read back
	 * entry->mem.compressible == 0 (DRM GEM_ALLOC_NVKMS_MEMORY IN/OUT). */
	(void)compressible;

	max_bytes = (u64)max_alloc_mb << 20;
	aligned_size = PAGE_ALIGN(size);
	if (aligned_size == 0 || aligned_size > max_bytes)
		return NULL;

	page_count = (u32)(aligned_size >> PAGE_SHIFT);
	entry = kzalloc(sizeof(*entry), GFP_KERNEL);
	if (!entry)
		return NULL;
	kms_init_mem_entry_sync(entry);

	/*
	 * Prefer RM-owned BAR1-mappable GPU VRAM (`0x0040` NV01_MEMORY_LOCAL_USER) when an
	 * active RM display client is open so `0x00003d05` (`EXPORT_OBJECT_TO_FD`) finds the
	 * object in Node's RM handle table, falling back to `nv_rs_modeset_vram_alloc` or
	 * page-backed sysmem.
	 */
	if (dev->rm_disp_ready && dev->h_client != 0 && dev->caps.bar1_phys != 0 &&
	    !(flags & (1U | NV_RS_KMS_ALLOC_FORCE_SYSMEM | NV_RS_KMS_ALLOC_STATIC_BAR1))) {
		int slot_id = ida_alloc_range(&dev->fb_slot_ida, 1, 0xffff, GFP_KERNEL);

		if (slot_id >= 0) {
			u64 hid = (u64)atomic64_inc_return(&nv_rs_kms_handle_gen);
			u32 slot = (u32)slot_id;
			u32 h_mem = NV_KMS_H_FB_MEM_BASE + slot;
			u32 h_ctx = NV_KMS_H_FB_CTX_BASE + slot;
			u8 mp[128];
			/* NV_MEMORY_ALLOCATION_PARAMS of stock nvKmsKapiAllocateVideoMemory for
			 * NVKMS_KAPI_ALLOCATION_TYPE_SCANOUT (OGKM 580.178.04 nvkms-kapi.c): owner
			 * NVKMS_RM_HEAP_ID, type NVOS32_TYPE_PRIMARY, flags ALIGNMENT_FORCE |
			 * FORCE_MEM_GROWS_UP, attr FORMAT | VIDMEM | PHYSICALITY_CONTIGUOUS, attr2
			 * GPU_CACHEABLE_NO | ISO_YES, alignment NV_EVO_SURFACE_ALIGNMENT. The kind hint
			 * for block linear, which rules out compression, is nvdriver's own (stock
			 * divergence SD-1964b). */
			u32 owner_tag = 0xdcbaU;
			u32 alloc_type = 8U;
			u32 alloc_flags = 0x00000102U;
			u32 alloc_attr = (2U << 27) | (block_linear ? 2U << 16 : 0U);
			u32 alloc_attr2 = (2U << 2) | (1U << 18);
			u32 req_pte_kind = block_linear ? dev->caps.generic_page_kind : 0U;
			u64 req_align = 0x1000ULL;
			u32 st;

			memset(mp, 0, sizeof(mp));
			memcpy(mp + 0x00, &owner_tag, 4);
			memcpy(mp + 0x04, &alloc_type, 4);
			memcpy(mp + 0x08, &alloc_flags, 4);
			memcpy(mp + 0x18, &alloc_attr, 4);
			memcpy(mp + 0x1c, &alloc_attr2, 4);
			memcpy(mp + 0x20, &req_pte_kind, 4);
			memcpy(mp + 0x40, &aligned_size, 8);
			memcpy(mp + 0x48, &req_align, 8);
			st = kms_rm_alloc_sized(dev->h_client, NV_KMS_H_DEVICE, h_mem, 0x0040U,
						mp, sizeof(mp));
			if (st != 0) {
				ida_free(&dev->fb_slot_ida, slot);
				kms_fail(0, "RM video memory 0x%llx (attr 0x%x, kind 0x%x): status 0x%x; falling back",
					 aligned_size, alloc_attr, req_pte_kind, st);
			} else {
				u64 vram_size = aligned_size;
				u64 vram_off = 0;
				bool ctx_freed = true;

				memcpy(&vram_size, mp + 0x40, 8);
				memcpy(&vram_off, mp + 0x50, 8);
				if (vram_size < aligned_size)
					vram_size = aligned_size;

				/* BAR1 comes later, from kms_map_bar1() on the first CPU mapping. */
				entry->fb_slot = slot;
				entry->scanout_vram_valid = 1;
				entry->mem.handle_id = hid;
				entry->mem.size = vram_size;
				entry->mem.page_count = (u32)(vram_size >> PAGE_SHIFT);
				entry->mem.block_linear = block_linear;
				entry->mem.compressible = 0;
				entry->mem.is_vidmem = 1;
				entry->mem.no_scanout = 0;
				entry->mem.vram_offset = vram_off;
				entry->mem.vram_token = 0;
				entry->mem.rm_mem_handle = h_mem;
				entry->mem.refcount = 1;

				if (dev->caps.window_channel_class < 0xc97eU &&
				    !(nv_rs_modeset_gsp_register_mem(
					      dev->gpu_id, dev->h_client, NV_KMS_H_DEVICE,
					      h_mem, 0x0040U, vram_off, vram_size,
					      req_pte_kind, 0) == 0 &&
				      kms_bind_fb_ctxdma(dev, entry, h_mem, h_ctx, &ctx_freed))) {
					if (ctx_freed &&
					    kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE, h_mem))
						ida_free(&dev->fb_slot_ida, slot);
					entry->fb_slot = 0;
					kms_destroy_mem_entry_sync(entry);
					kfree(entry);
					return NULL;
				}

				mutex_lock(&nv_rs_kms_lock);
				list_add_tail(&entry->link, &dev->mem_list);
				mutex_unlock(&nv_rs_kms_lock);
				return &entry->mem;
			}
		}
	}

	if (dev->rm_open && dev->caps.bar1_phys != 0 &&
	    !(flags & (1U | NV_RS_KMS_ALLOC_FORCE_SYSMEM))) {
		struct nv_rs_modeset_vram_alloc va;
		int va_rc;

		memset(&va, 0, sizeof(va));
		va_rc = nv_rs_modeset_vram_alloc(dev->gpu_id, aligned_size, 65536ULL,
						 1U | (block_linear ? 2U : 0U), &va);
		if (va_rc != 0 || va.size < aligned_size)
			kms_fail(0, "BAR1-mappable video memory 0x%llx: rc %d, size 0x%llx; falling back",
				 aligned_size, va_rc, va.size);
		if (va_rc == 0 && va.size >= aligned_size) {
			u64 hid = (u64)atomic64_inc_return(&nv_rs_kms_handle_gen);

			entry->scanout_vram_valid = 1;
			entry->mem.handle_id = hid;
			entry->mem.size = va.size;
			entry->mem.page_count = (u32)(va.size >> PAGE_SHIFT);
			entry->mem.block_linear = block_linear;
			entry->mem.compressible = 0;
			entry->mem.is_vidmem = 1;
			entry->mem.no_scanout = 0;
			entry->mem.vram_offset = va.vram_offset;
			entry->mem.vram_token = va.token;
			entry->mem.bar1_phys = va.bar1_phys;
			entry->mem.refcount = 1;

			if (dev->rm_disp_ready && dev->h_client != 0) {
				int slot_id = ida_alloc_range(&dev->fb_slot_ida, 1, 0xffff, GFP_KERNEL);
				u32 slot, h_mem, h_ctx;
				bool ctx_ok = false;
				bool ctx_freed = true;

				if (slot_id < 0) {
					nv_rs_modeset_vram_free(dev->gpu_id, va.token);
					kms_destroy_mem_entry_sync(entry);
					kfree(entry);
					return NULL;
				}
				slot = (u32)slot_id;
				h_mem = NV_KMS_H_FB_MEM_BASE + slot;
				h_ctx = NV_KMS_H_FB_CTX_BASE + slot;
				entry->fb_slot = slot;

				if (nv_rs_modeset_gsp_register_mem(
					    dev->gpu_id, dev->h_client, NV_KMS_H_DEVICE,
					    h_mem, 0x0040U, va.vram_offset, va.size,
					    va.pte_kind, 0) == 0) {
					entry->mem.rm_mem_handle = h_mem;
					ctx_ok = kms_bind_fb_ctxdma(dev, entry, h_mem, h_ctx,
								    &ctx_freed);
				}
				if (!ctx_ok && dev->caps.window_channel_class < 0xc97eU) {
					bool mem_freed = true;

					if (entry->mem.rm_mem_handle)
						mem_freed = kms_rm_free_confirmed(
							dev->h_client, NV_KMS_H_DEVICE,
							entry->mem.rm_mem_handle);
					if (!ctx_freed || !mem_freed) {
						kms_retain_mem_entry(dev, entry);
						return NULL;
					}
					ida_free(&dev->fb_slot_ida, slot);
					nv_rs_modeset_vram_free(dev->gpu_id, va.token);
					kms_destroy_mem_entry_sync(entry);
					kfree(entry);
					return NULL;
				}
			}

			mutex_lock(&nv_rs_kms_lock);
			if (dev->bar1_quiesced && entry->mem.is_vidmem &&
			    entry->mem.bar1_phys) {
				entry->mem.bar1_suspended = true;
				entry->mem.bar1_peer_suspended = true;
			}
			list_add_tail(&entry->link, &dev->mem_list);
			mutex_unlock(&nv_rs_kms_lock);
			return &entry->mem;
		}
	}

	if (!(flags & NV_RS_KMS_ALLOC_STATIC_BAR1))
		entry->mem.pages = kvcalloc(page_count, sizeof(struct page *), GFP_KERNEL);
	if (!entry->mem.pages) {
		kms_destroy_mem_entry_sync(entry);
		kfree(entry);
		return NULL;
	}

#ifndef KBUILD_MODNAME
#ifdef MAX_PAGE_ORDER
	if ((flags & NV_RS_KMS_ALLOC_FORCE_SYSMEM) &&
	    get_order(aligned_size) <= MAX_PAGE_ORDER) {
#else
	if ((flags & NV_RS_KMS_ALLOC_FORCE_SYSMEM) &&
	    get_order(aligned_size) < MAX_ORDER) {
#endif
		unsigned int order = get_order(aligned_size);
		struct page *base_page = alloc_pages(GFP_KERNEL | __GFP_ZERO | __GFP_NOWARN, order);

		if (base_page) {
			unsigned int total_pages = 1U << order;

			split_page(base_page, order);
			for (i = 0; i < page_count; i++)
				entry->mem.pages[i] = base_page + i;
			for (; i < total_pages; i++)
				__free_page(base_page + i);
		}
	}
#endif
	/* Non-GPL: split_page() is EXPORT_SYMBOL_GPL; allocate order-0 pages directly in module builds. */
	if (!entry->mem.pages[0]) {
		for (i = 0; i < page_count; i++) {
			entry->mem.pages[i] = alloc_page(GFP_KERNEL | __GFP_ZERO);
			if (!entry->mem.pages[i]) {
				entry->mem.page_count = i;
				kms_free_memory_entry(dev, entry);
				return NULL;
			}
		}
	}

	entry->mem.handle_id = (u64)atomic64_inc_return(&nv_rs_kms_handle_gen);
	entry->mem.size = aligned_size;
	entry->mem.page_count = page_count;
	entry->mem.block_linear = block_linear;
	entry->mem.compressible = 0;
	entry->mem.no_scanout = (flags & 1U) ? 1 : 0;
	entry->mem.refcount = 1;

	/* Preserve RM-exportable ownership (`0x00003d05`) on an active RM display client even
	 * when dynamic BAR1 fell back to system pages. For forced-sysmem pre-C9 scanout
	 * (fbdev=1), require a bound display ctxdma so commits never silently skip ISO0. */
	if (dev->rm_disp_ready && dev->h_client != 0) {
		(void)kms_attach_sysmem_rm_handle(dev, entry);
		if ((flags & NV_RS_KMS_ALLOC_FORCE_SYSMEM) && !entry->mem.no_scanout &&
		    dev->caps.window_channel_class < 0xc97eU &&
		    entry->mem.rm_ctxdma_handle == 0U) {
			kms_free_memory_entry(dev, entry);
			return NULL;
		}
	}

	mutex_lock(&nv_rs_kms_lock);
	list_add_tail(&entry->link, &dev->mem_list);
	mutex_unlock(&nv_rs_kms_lock);

	return &entry->mem;
}

static struct nv_rs_kms_memory *kms_import_memory(struct nv_rs_kms_device *dev,
						  u64 handle_id, u64 size)
{
	struct nv_rs_kms_mem_entry *entry;

	(void)size;
	if (!dev || handle_id == 0)
		return NULL;

	mutex_lock(&nv_rs_kms_lock);
	list_for_each_entry(entry, &dev->mem_list, link) {
		if (entry->exported && entry->export_token == handle_id) {
			entry->mem.refcount++;
			mutex_unlock(&nv_rs_kms_lock);
			return &entry->mem;
		}
	}
	mutex_unlock(&nv_rs_kms_lock);
	return NULL;
}

/* Exact 580.178.04 ImportMemory (`nv-modeset-kernel.o_binary`):
 * issues NV0000_CTRL_CMD_OS_UNIX_IMPORT_OBJECT_FROM_FD (0x00003d06, 20 bytes)
 * so the imported memory object owns a real RM handle in `dev->h_client` and can
 * later be re-exported via `0x00003d05` (`EXPORT_OBJECT_TO_FD`) or bound to display. */
static struct nv_rs_kms_memory *kms_import_memory_fd_ex(struct nv_rs_kms_device *dev,
							u32 fd, struct file *rm_filp, u64 size,
							u8 is_vidmem)
{
	struct nv_rs_kms_mem_entry *entry;
	u64 hid, aligned_size;
	u32 slot, h_mem, h_dev, type_rm, st;
	int slot_id;
	u8 p[20];

	if (!dev || !dev->h_client || size == 0)
		return NULL;

	aligned_size = PAGE_ALIGN(size);
	if (aligned_size == 0)
		return NULL;

	slot_id = ida_alloc_range(&dev->fb_slot_ida, 1, 0xffff, GFP_KERNEL);
	if (slot_id < 0)
		return NULL;

	hid = (u64)atomic64_inc_return(&nv_rs_kms_handle_gen);
	slot = (u32)slot_id;
	h_mem = NV_KMS_H_FB_MEM_BASE + slot;
	h_dev = NV_KMS_H_DEVICE;
	type_rm = 1U;

	if (rm_filp) {
		if (nv_rs_modeset_import_rm_file(dev->h_client, rm_filp, h_dev, &h_mem) != 0) {
			ida_free(&dev->fb_slot_ida, slot);
			return NULL;
		}
	} else {
		memset(p, 0, sizeof(p));
		memcpy(p + 0x00, &fd, 4);
		memcpy(p + 0x04, &type_rm, 4);
		memcpy(p + 0x08, &h_dev, 4);
		memcpy(p + 0x0c, &h_dev, 4);
		memcpy(p + 0x10, &h_mem, 4);
		st = kms_rm_control(dev->h_client, dev->h_client, 0x00003d06U, p, sizeof(p));
		if (st != 0) {
			ida_free(&dev->fb_slot_ida, slot);
			return NULL;
		}
	}

	entry = kzalloc(sizeof(*entry), GFP_KERNEL);
	if (!entry) {
		if (kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE, h_mem))
			ida_free(&dev->fb_slot_ida, slot);
		return NULL;
	}
	kms_init_mem_entry_sync(entry);
	entry->fb_slot = slot;
	entry->mem.handle_id = hid;
	entry->mem.size = aligned_size;
	entry->mem.page_count = (u32)(aligned_size >> PAGE_SHIFT);
	entry->mem.is_vidmem = is_vidmem ? 1 : 0;
	entry->mem.rm_mem_handle = h_mem;
	entry->mem.refcount = 1;

	/* Resolve imported VRAM backing; defer NV01_CONTEXT_DMA allocation and
	 * display channel binding to kms_prepare_scanout() on FB creation. */
	{
		struct nv_rs_modeset_vram_alloc va;
		int q_rc;

		memset(&va, 0, sizeof(va));
		q_rc = nv_rs_modeset_query_rm_mem(dev->h_client, h_mem, &va);
		if (q_rc == 0) {
			/* RM's allocation size is authoritative: reject callers asking for a
			 * larger extent so GEM/BAR1 mmap cannot reach beyond the exported object. */
			if (va.size == 0 || aligned_size > va.size) {
				kms_destroy_mem_entry_sync(entry);
				kfree(entry);
				if (kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE, h_mem))
					ida_free(&dev->fb_slot_ida, slot);
				return NULL;
			}
			/* Without RM's own BAR1 mapping, kms_map_bar1() maps on first CPU use. */
			entry->mem.is_vidmem = 1;
			entry->mem.vram_offset = va.vram_offset;
			entry->mem.bar1_phys = va.bar1_phys;
			entry->mem.block_linear = (va.pte_kind != 0) ? 1 : 0;
			entry->mem.size = va.size;
			entry->mem.page_count = (u32)(va.size >> PAGE_SHIFT);
			entry->scanout_vram_valid = 1;
		} else if (q_rc == -ENODEV) {
			struct page **sys_pages = NULL;
			u32 sys_page_count = 0;
			u64 sys_size = 0;
			u32 sys_cache = 0;
			u64 sys_pin_token = 0;
			int sys_rc = nv_rs_modeset_acquire_rm_sysmem_pages_v2(
				dev->h_client, h_mem, &sys_pages, &sys_page_count,
				&sys_size, &sys_cache, &sys_pin_token);

			if (sys_rc == 0) {
				if (sys_size == 0 || aligned_size > sys_size) {
					u32 i;

					for (i = 0; i < sys_page_count; i++) {
						if (sys_pages[i])
							put_page(sys_pages[i]);
					}
					kvfree(sys_pages);
					nv_rs_rmapi_os_release_kms_pages(sys_pin_token);
					kms_destroy_mem_entry_sync(entry);
					kfree(entry);
					if (kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE, h_mem))
						ida_free(&dev->fb_slot_ida, slot);
					return NULL;
				}
				entry->mem.is_vidmem = 0;
				entry->mem.pages = sys_pages;
				entry->mem.page_count = sys_page_count;
				entry->mem.size = sys_size;
				entry->mem.cpu_cache = sys_cache;
				entry->mem.sysmem_pin_token = sys_pin_token;
			} else if (sys_rc == -ENOMEM || sys_rc == -EBUSY) {
				kms_destroy_mem_entry_sync(entry);
				kfree(entry);
				if (kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE, h_mem))
					ida_free(&dev->fb_slot_ida, slot);
				return NULL;
			} else {
				kms_fail(0, "fd %u: no sysmem pages (%d)", fd, sys_rc);
				entry->mem.is_vidmem = 0;
			}
		}
	}

	mutex_lock(&nv_rs_kms_lock);
	if (dev->bar1_quiesced && entry->mem.is_vidmem && entry->mem.bar1_phys) {
		entry->mem.bar1_suspended = true;
		entry->mem.bar1_peer_suspended = true;
	}
	list_add_tail(&entry->link, &dev->mem_list);
	mutex_unlock(&nv_rs_kms_lock);
	return &entry->mem;
}

static struct nv_rs_kms_memory *kms_import_memory_fd(struct nv_rs_kms_device *dev,
						     u32 fd, u64 size, u8 is_vidmem)
{
	return kms_import_memory_fd_ex(dev, fd, NULL, size, is_vidmem);
}

static int kms_export_memory(struct nv_rs_kms_device *dev,
			     struct nv_rs_kms_memory *mem, u64 *out_handle_id)
{
	struct nv_rs_kms_mem_entry *entry, *target = NULL;
	u64 token;

	if (!dev || !mem || !out_handle_id)
		return -EINVAL;

	mutex_lock(&nv_rs_kms_lock);
	list_for_each_entry(entry, &dev->mem_list, link) {
		if (&entry->mem == mem) {
			target = entry;
			break;
		}
	}
	if (!target) {
		mutex_unlock(&nv_rs_kms_lock);
		return -ENOENT;
	}
	if (!target->exported) {
		for (;;) {
			bool collision = false;

			token = get_random_u64();
			if (token == 0)
				continue;
			list_for_each_entry(entry, &dev->mem_list, link) {
				if (entry->exported && entry->export_token == token) {
					collision = true;
					break;
				}
			}
			if (!collision)
				break;
		}
		target->export_token = token;
		target->exported = true;
	}
	*out_handle_id = target->export_token;
	mutex_unlock(&nv_rs_kms_lock);
	return 0;
}

/* Exact 580.178.04 ExportMemory (`nv-modeset-kernel.o_binary`):
 * issues NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECT_TO_FD (0x00003d05, 24 bytes). */
static int kms_export_memory_fd(struct nv_rs_kms_device *dev,
				struct nv_rs_kms_memory *mem, u32 fd)
{
	u8 p[24];
	u32 type_rm = 1U;
	u32 h_dev = NV_KMS_H_DEVICE;
	u32 st;

	if (!dev || !mem)
		return -EINVAL;
	if (!dev->h_client)
		return 0; /* Synthetic/guest mode without RM client. */
	if (!mem->rm_mem_handle)
		return -EINVAL; /* CPU-backed buffer has no RM memory handle to export via 0x3d05. */
	memset(p, 0, sizeof(p));
	memcpy(p + 0x00, &type_rm, 4);
	memcpy(p + 0x04, &h_dev, 4);
	memcpy(p + 0x08, &h_dev, 4);
	memcpy(p + 0x0c, &mem->rm_mem_handle, 4);
	memcpy(p + 0x10, &fd, 4);
	st = kms_rm_control(dev->h_client, dev->h_client, 0x00003d05U, p, sizeof(p));
	return (st == 0) ? 0 : -EINVAL;
}

/* Exact 580.178.04 GetSystemMemoryHandleFromSgt + ExportMemory + FreeMemory
 * (`nvkms-kapi.c:1939-2013`, `nvidia-drm-gem-dma-buf.c:168-249`):
 * wraps `sgt` in a temporary RM 0x0071 handle, binds it to RM export FD `fd`
 * via 0x00003d05, and frees the temporary handle (the export FD pin keeps the
 * DMA-BUF attachment alive until the FD and all imported RM handles close).
 * Always consumes `(release_priv, release_owner)` on both success and error. */
static int kms_export_dmabuf_sgt_fd(struct nv_rs_kms_device *dev,
				    const struct sg_table *sgt, u64 size, u32 fd,
				    void (*release_fn)(void *),
				    void *release_priv,
				    struct module *release_owner)
{
	u8 p[24];
	u32 slot = 0, h_tmp, type_rm = 1U, h_dev = NV_KMS_H_DEVICE, st;
	int slot_id, ret;

	if (!dev || !dev->h_client || !sgt || size == 0 || (size & (PAGE_SIZE - 1))) {
		ret = -EINVAL;
		goto err_release;
	}
	/* as in kms_alloc_memory(): the import would keep the buffer for good */
	if (nv_rs_modeset_gpu_quarantined(dev->gpu_id)) {
		ret = -ENODEV;
		goto err_release;
	}

	slot_id = ida_alloc_range(&dev->fb_slot_ida, 1, 0xffff, GFP_KERNEL);
	if (slot_id < 0) {
		ret = slot_id;
		goto err_release;
	}
	slot = (u32)slot_id;
	h_tmp = NV_KMS_H_FB_MEM_BASE + slot;

	ret = nv_rs_rmapi_register_external_sgt(dev->h_client, NV_KMS_H_DEVICE,
						h_tmp, dev->gpu_id, sgt, size,
						release_fn, release_priv,
						release_owner);
	if (ret != 0)
		goto err_release;

	/* Ownership of `(release_priv, release_owner)` is now held by `h_tmp`. */
	memset(p, 0, sizeof(p));
	memcpy(p + 0x00, &type_rm, 4);
	memcpy(p + 0x04, &h_dev, 4);
	memcpy(p + 0x08, &h_dev, 4);
	memcpy(p + 0x0c, &h_tmp, 4);
	memcpy(p + 0x10, &fd, 4);
	st = kms_rm_control(dev->h_client, dev->h_client, 0x00003d05U, p, sizeof(p));

	/* Always drop the temporary handle to avoid circular refcounting:
	 * on success, the export FD holds the pin; on failure, freeing `h_tmp`
	 * releases the backing and schedules `release_fn(release_priv)`. */
	if (kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE, h_tmp))
		ida_free(&dev->fb_slot_ida, slot);
	return (st == 0) ? 0 : -EINVAL;

err_release:
	if (slot != 0)
		ida_free(&dev->fb_slot_ida, slot);
	if (release_fn)
		release_fn(release_priv);
	if (release_owner)
		module_put(release_owner);
	return ret;
}

/* Lazy scanout ContextDma allocation & channel binding (matches ogkm-620.73.04
 * nvkms-kapi.c:1677-1804): offscreen Vulkan/DMA-BUF imports never consume
 * MODESET_CTXS or display channel bindings unless promoted to a DRM FB. */
static int kms_prepare_scanout(struct nv_rs_kms_device *dev,
			       struct nv_rs_kms_memory *mem)
{
	struct nv_rs_kms_mem_entry *entry;
	u32 h_ctx;

	if (!dev || !mem)
		return -EINVAL;
	if (smp_load_acquire(&mem->rm_ctxdma_handle) != 0U)
		return 0;
	if (!dev->rm_disp_ready || dev->caps.window_channel_class >= 0xc97eU)
		return 0;
	if (!mem->is_vidmem) {
		/* As stock: ADDFB2 succeeds and the plane check returns -EINVAL (no NVKMS surface: nvidia-drm-fb.c:167,236,
		 * nvidia-drm-crtc.c:1241). No ContextDma is tried: a TU104 binds one and then refuses the window update. */
		mutex_lock(&dev->scanout_bind_lock);
		WRITE_ONCE(mem->no_scanout, 1);
		mutex_unlock(&dev->scanout_bind_lock);
		return 0;
	}

	/* Lock order: scanout_bind_lock -> nv_rs_rm_api_lock -> nv_rs_rmapi_lock
	 * (never hold nv_rs_kms_lock across GSP/RM calls). */
	mutex_lock(&dev->scanout_bind_lock);
	if (READ_ONCE(mem->rm_ctxdma_handle) != 0U) {
		mutex_unlock(&dev->scanout_bind_lock);
		return 0;
	}

	entry = container_of(mem, struct nv_rs_kms_mem_entry, mem);
	if (!entry->scanout_vram_valid || !mem->rm_mem_handle ||
	    !entry->fb_slot || !mem->size) {
		mutex_unlock(&dev->scanout_bind_lock);
		return -EINVAL;
	}

	/* If a previous failed bind left context cleanup unconfirmed, confirm the
	 * old handle is absent before allocating the same handle again. */
	if (entry->unconfirmed_ctxdma_handle) {
		if (!kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE,
					   entry->unconfirmed_ctxdma_handle)) {
			mutex_unlock(&dev->scanout_bind_lock);
			return -ENOMEM;
		}
		entry->unconfirmed_ctxdma_handle = 0;
	}

	h_ctx = NV_KMS_H_FB_CTX_BASE + entry->fb_slot;
	{
		bool freed = true;

		if (!kms_alloc_bind_ctxdma(dev, h_ctx, mem->rm_mem_handle, mem->size - 1,
					   mem->block_linear, &freed)) {
			if (!freed)
				entry->unconfirmed_ctxdma_handle = h_ctx;
			mutex_unlock(&dev->scanout_bind_lock);
			return -ENOMEM;
		}
	}

	entry->unconfirmed_ctxdma_handle = 0;
	smp_store_release(&mem->rm_ctxdma_handle, h_ctx);
	mutex_unlock(&dev->scanout_bind_lock);
	return 0;
}

static void kms_free_memory(struct nv_rs_kms_device *dev,
			    struct nv_rs_kms_memory *mem)
{
	struct nv_rs_kms_mem_entry *entry;
	bool disowned;

	if (!mem)
		return;

	entry = container_of(mem, struct nv_rs_kms_mem_entry, mem);
	mutex_lock(&nv_rs_kms_lock);
	disowned = entry->disowned;
	/* only a disowned entry is freed without its device */
	if (!dev && !disowned) {
		mutex_unlock(&nv_rs_kms_lock);
		return;
	}
	if (entry->mem.refcount > 1) {
		entry->mem.refcount--;
		mutex_unlock(&nv_rs_kms_lock);
		return;
	}
	/* a disowned entry with an unconfirmed DMA mapping is linked on the RM side's list, which it leaves there */
	if (!entry->dma_unconfirmed) {
		if (!disowned)
			kms_bar1_restore_cursor_del_locked(dev, entry);
		list_del_init(&entry->link);
	}
	mutex_unlock(&nv_rs_kms_lock);
	kms_free_memory_entry(disowned ? NULL : dev, entry);
}

/*
 * The GPU goes while the DRM side still holds `mem`: a PRIME importer or a kernel vmap may still use a system-memory
 * object's pages and kernel mapping, which have to stay valid until that consumer lets go (stock nvidia-drm keeps a
 * GEM object's pages until the object's final release, nvidia-drm-gem-nvkms-memory.c:39-76). The entry leaves the
 * device's list, so the device's final close does not free it, and its RM handles are freed now, while the device's
 * client is still there (the display is shut down, so nothing scans out of them). The page retention stays with the
 * entry and keeps the RM allocation's pages until kms_free_memory(NULL, mem) frees the host backing (pages, kernel
 * mapping, page retention, and a scanout DMA mapping, which holds its own device reference). A handle whose free is
 * not confirmed is left to the client's free, and its framebuffer slot to the device's slot table. A scanout DMA
 * mapping behind such a handle goes on the device's retained-memory list as well (dma_unconfirmed): it is unmapped
 * once both the client's free is confirmed and the consumer has let go, whichever comes last. Video memory has no
 * host backing and is freed at once, or kept if that free is not confirmed (SD-73). Called under no nv_rs lock.
 */
static void kms_disown_memory(struct nv_rs_kms_device *dev,
			      struct nv_rs_kms_memory *mem)
{
	struct nv_rs_kms_mem_entry *entry;

	if (!dev || !mem)
		return;
	if (mem->is_vidmem) {
		kms_free_memory(dev, mem);
		return;
	}
	entry = container_of(mem, struct nv_rs_kms_mem_entry, mem);
	mutex_lock(&nv_rs_kms_lock);
	if (!entry->disowned) {
		kms_bar1_restore_cursor_del_locked(dev, entry);
		list_del_init(&entry->link);
		entry->disowned = true;
		if (!kms_release_entry_rm_handles(dev, entry, false)) {
			/* left to the device's RM client free at its final close */
			if (entry->sysmem_dma_sgt) {
				unsigned long flags;

				spin_lock_irqsave(&nv_rs_kms_disowned_lock, flags);
				entry->dma_unconfirmed = true;
				entry->rm_pending = true;
				entry->consumer_held = true;
				spin_unlock_irqrestore(&nv_rs_kms_disowned_lock, flags);
				kms_retain_mem_entry(dev, entry);
			}
			entry->mem.rm_ctxdma_handle = 0;
			entry->unconfirmed_ctxdma_handle = 0;
			entry->mem.rm_mem_handle = 0;
			entry->fb_slot = 0;
		}
	}
	mutex_unlock(&nv_rs_kms_lock);
}

/* ---- NvDisplay Core / Window / CursorImm hardware pushbuffer commit (REA 580.178.04) ---- */

/* Polls BAR0 GET (ch_ctrl + 0x04) to ensure `need_bytes` of pushbuffer space
 * are free ahead of `*put` (clean-room equivalent of `nvEvoMakeRoom`).
 * Returns false if hardware GET did not advance within the timeout window. */
static bool nvdisp_pb_make_room(void __iomem *ch_ctrl,
				struct nv_rs_modeset_dma_buf *pb,
				u32 *put, u32 need_bytes)
{
	u32 *ring = (u32 *)pb->cpu_va;
	u32 tries;
	bool ready = false;

	if (!ring || !ch_ctrl)
		return false;
	if (*put + need_bytes + 4U > NVDISP_PB_PUT_LIMIT) {
		/* Wait until GPU GET has crossed any prior wrap (get <= *put) AND cleared
		 * [0 .. need_bytes + 16] before writing JUMP_0 or mutating *put. */
		for (tries = 0; tries < 4000; tries++) {
			u32 get = readl(ch_ctrl + 0x004U);

			if (get != 0xffffffffU && get <= *put && get > need_bytes + 16U) {
				ready = true;
				break;
			}
			udelay(5);
		}
		if (!ready) {
			pr_info_ratelimited("nvidia_rs_modeset: pb wrap timeout put=%u need=%u get=0x%08x\n",
					    *put, need_bytes,
					    readl(ch_ctrl + 0x004U));
			return false;
		}
		WRITE_ONCE(ring[*put >> 2], NVDISP_PB_JUMP_0);
		*put = 0;
		/* Commit the wrap to hardware immediately.  Otherwise the stale PUT
		 * keeps GET reading the old lap past the new software PUT (GET=0x138
		 * vs PUT=240) and the next flip starves in make_room.  Mirrors
		 * nouveau nv50_dmac_wind() -> nv50_dmac_kick(PUT=0). */
		nvdisp_pb_kickoff(ch_ctrl, 0);
		return true;
	}
	ready = false;
	for (tries = 0; tries < 4000; tries++) {
		u32 get = readl(ch_ctrl + 0x004U);

		if (get != 0xffffffffU) {
			/* Free space ahead of put: (RING_BYTES - put + get) % RING_BYTES.
			 * Must cover need_bytes + 16 (header/overhead). */
			int free_space = (NVDISP_PB_RING_BYTES - *put + get) %
					 NVDISP_PB_RING_BYTES;

			if ((get <= *put) || (free_space >= (int)need_bytes + 16)) {
				ready = true;
				break;
			}
		}
		udelay(5);
	}
	if (!ready)
		pr_info_ratelimited("nvidia_rs_modeset: pb make_room timeout put=%u need=%u get=0x%08x\n",
				    *put, need_bytes,
				    readl(ch_ctrl + 0x004U));
	return ready;
}

static inline void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put,
				   u32 method_byte_off, u32 data)
{
	u32 *ring = (u32 *)pb->cpu_va;

	if (!ring)
		return;
	if (*put + 8U > NVDISP_PB_PUT_LIMIT) {
		WRITE_ONCE(ring[*put >> 2], NVDISP_PB_JUMP_0);
		*put = 0;
	}
	WRITE_ONCE(ring[*put >> 2], (1U << 18) | (method_byte_off & 0xfffcU));
	*put += 4U;
	WRITE_ONCE(ring[*put >> 2], data);
	*put += 4U;
}

static inline void nvdisp_pb_kickoff(void __iomem *ch_ctrl, u32 put_byte_off)
{
	/* Flush DMA-coherent pushbuffer writes before ringing BAR0 PUT (byte offset). */
	wmb();
	writel(put_byte_off, ch_ctrl);
}

static bool nvdisp_poll_eq(void __iomem *reg, u32 want, u32 tries)
{
	while (tries--) {
		if (readl(reg) == want)
			return true;
		usleep_range(200, 500);
	}
	return false;
}

static bool nvdisp_pb_wait_idle(void __iomem *ch_ctrl, u32 target_put)
{
	if (!ch_ctrl)
		return true;
	/* GET can be ahead of target only by wrapping to a new lap, which
	 * happens exactly when a disable batch starts at a low PUT while
	 * the engine is still finishing the previous lap.  Treating that
	 * as "already consumed" let the disable return before the batch
	 * ran, so wait for the counters to meet. */
	return nvdisp_poll_eq(ch_ctrl + 4U, target_put, 200U);
}

/* GET == PUT only says that the channel has read its methods; a non-tearing UPDATE takes effect at the next
 * frame. The window has let go of its surface when the armed surface is zero. At least 100 ms: two frames at 24 Hz.
 * stock divergence SD-53: stock asks RM, and forces a stuck channel idle. */
static bool nvdisp_win_wait_off(struct nv_rs_kms_device *dev, void __iomem *win_ctrl)
{
	u32 iso0 = dev->caps.window_channel_class >= 0xc97eU ? NVDISP_WIN_SET_SURF_LO_ISO0 :
							       NVDISP_WIN_SET_CTX_DMA_ISO0;

	return nvdisp_poll_eq(win_ctrl + NVDISP_WIN_ARMED + iso0, 0U, 500U);
}

static bool kms_hw_window_usable(const struct nv_rs_kms_device *dev, u32 head)
{
	return dev->win_ready[head] && dev->win_pb[head].cpu_va;
}

static void kms_hw_push_window_off(struct nv_rs_kms_device *dev, u32 head)
{
	bool addr = dev->caps.window_channel_class >= 0xc97eU;

	nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
			addr ? NVDISP_WIN_SET_SURF_HI_ISO0 : NVDISP_WIN_SET_CTX_DMA_ISO0, 0U);
	nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
			addr ? NVDISP_WIN_SET_SURF_LO_ISO0 : NVDISP_WIN_SET_OFFSET_ISO0, 0U);
}

static void kms_hw_kick_window_update(struct nv_rs_kms_device *dev, u32 head, void __iomem *win_ctrl, bool win_off)
{
	struct nv_rs_kms_head_state *hs = &dev->heads[head];

	/* stock divergence SD-51: no SW_SET_MCLK_SWITCH around the UPDATE when a surface comes or goes. */
	nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head], NVDISP_WIN_UPDATE, 0x1U);
	nvdisp_pb_kickoff(win_ctrl, dev->win_put[head]);
	/* Set when sent, not when latched: after a timed out wait the methods are still in the ring. */
	hs->hw_win_off = win_off;
	hs->hw_win_off_unconfirmed = win_off;
}

/* Turns the window of a head off before the core detaches the head, as stock does (580.178.04 nvkms-evo.c
 * nvEvoDetachConnector -> BlankHeadEvo). DRM frees the framebuffer after a disable, and the window would keep it armed.
 * The window keeps its owner: stock writes it only in EvoInitWindowMapping3 (nvkms-evo3.c:1268), because a window must
 * not change heads while its head is active (nvkms-modeset.c:3471).
 * stock divergence SD-89: two updates where stock interlocks them. The head is detached even when the window does not
 * go off in time, because that is what ends its scanout. */
static void kms_hw_detach_window(struct nv_rs_kms_device *dev, u32 head)
{
	void __iomem *win_ctrl = dev->disp_bar0 + 0x10000U + head * NV_UDISP_CHANNEL_STRIDE;
	struct nv_rs_kms_head_state *hs = &dev->heads[head];

	if (!kms_hw_window_usable(dev, head))
		return;
	if (!hs->hw_win_off &&
	    nvdisp_pb_make_room(win_ctrl, &dev->win_pb[head], &dev->win_put[head], NVDISP_WIN_COMMIT_BYTES)) {
		kms_hw_push_window_off(dev, head);
		kms_hw_kick_window_update(dev, head, win_ctrl, true);
	}
	if (hs->hw_win_off && hs->hw_win_off_unconfirmed)
		hs->hw_win_off_unconfirmed = !nvdisp_pb_wait_idle(win_ctrl, dev->win_put[head]) ||
					     !nvdisp_win_wait_off(dev, win_ctrl);
	if (!hs->hw_win_off || hs->hw_win_off_unconfirmed)
		pr_warn_ratelimited("nvidia_rs_modeset: head %u: window not off before the detach (put=%u get=0x%08x)\n",
				    head, dev->win_put[head], readl(win_ctrl + 0x004U));
}

static u32 kms_sor_protocol_for_conn(u32 conn_type)
{
	switch (conn_type) {
	case NV_RS_KMS_CONN_HDMI:
	case NV_RS_KMS_CONN_DVI:
		return NVDISP_SOR_PROTO_SINGLE_TMDS_A;
	case NV_RS_KMS_CONN_DP:
	case NV_RS_KMS_CONN_EDP:
	default:
		return NVDISP_SOR_PROTO_DP_A;
	}
}

/* Issues NV0073_CTRL_CMD_DFP_ASSIGN_SOR (0x00731152, 80 bytes, REA nvAssignSOREvo &
 * RefreshSORAssignments) so GSP-RM assigns the SOR crossbar for `dpy_id`, and returns
 * the assigned primary SOR index from `sorAssignList[4]` at +0x28 (stride 8:
 * `{ u32 displayMask, u32 sorType }`, sorType 1=primary / 2=secondary), or `fallback`. */
static u32 kms_assign_sor_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, u32 fallback)
{
	u8 params[80];
	u32 st, sor;

	if (!dev || !dev->h_client || dpy_id == 0)
		return fallback;
	memset(params, 0, sizeof(params));
	/* +0x00 subDeviceInstance = 0, +0x04 displayId = dpy_id, +0x08 sorExcludeMask = 0 */
	memcpy(params + 4, &dpy_id, sizeof(dpy_id));
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DFP_ASSIGN_SOR, params, sizeof(params));
	if (st != 0)
		return fallback;
	for (sor = 0; sor < 4U; sor++) {
		u32 dpy_mask = 0, sor_type = 0;

		memcpy(&dpy_mask, params + 0x28 + sor * 8U, sizeof(dpy_mask));
		memcpy(&sor_type, params + 0x2c + sor * 8U, sizeof(sor_type));
		if ((dpy_mask & dpy_id) == dpy_id && (sor_type == 1U || sor_type == 2U))
			return sor;
	}
	return fallback;
}

/* Issues NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_SINK_CAPS (0x00730293, 12 bytes, REA
 * _nv003229kms / _nv025547rm) so GSP-RM configures SCDC/scrambling (>340 MHz) and
 * FRL limits from the sink's HF-VSDB/HF-SCDB before HDMI modeset. */
static bool kms_set_hdmi_sink_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				       const struct nv_rs_kms_hdmi_sink *sink)
{
	u8 params[12];
	u32 caps, st;
	bool gpu_frl;

	if (!dev || !dev->caps.is_gsp_rm || !dev->h_client ||
	    !is_power_of_2(dpy_id))
		return true;
	gpu_frl = (dev->caps.core_channel_class >= 0xc67dU);
	caps = kms_pack_hdmi_sink_caps(sink, gpu_frl);
	memset(params, 0, sizeof(params));
	/* +0x00 u32 subDeviceInstance = 0, +0x04 u32 displayId, +0x08 u32 caps */
	memcpy(params + 4, &dpy_id, sizeof(dpy_id));
	memcpy(params + 8, &caps, sizeof(caps));
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS,
			    params, sizeof(params));
	if (st != 0U) {
		kms_fail(st, "HDMI sink caps (0x%x) for display 0x%x: RM status 0x%x",
			 caps, dpy_id, st);
		return false;
	}
	return true;
}

/* Validates the current (non-pending) HDMI sink snapshot against `tmds_hz` and
 * publishes SET_HDMI_SINK_CAPS to GSP-RM while holding `kms_dp_aux_mutex`.
 * Returns 0 on success, -EBUSY when a newer hotplug/connector observation is
 * pending or arrives during publication, -EINVAL when sink caps disallow
 * `tmds_hz`, and -EIO when RM refuses SET_HDMI_SINK_CAPS for a mode requiring
 * >340 MHz scrambling or FRL. */
static int kms_hdmi_validate_and_publish_locked(struct nv_rs_kms_device *dev,
						u32 dpy_id, u64 tmds_hz,
						u32 *out_gen)
{
	struct nv_rs_kms_hdmi_sink hdmi_sink;
	u32 obs_gen = 0U;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	if (!kms_hdmi_sink_load_current(dev, dpy_id, &hdmi_sink, &obs_gen)) {
		kms_fail(0, "HDMI display 0x%x: sink observation pending, retry commit",
			 dpy_id);
		return -EBUSY;
	}
	if (tmds_hz != 0ULL &&
	    !kms_hdmi_mode_allowed(&hdmi_sink, dev->caps.core_channel_class,
				   tmds_hz)) {
		kms_fail(0, "HDMI display 0x%x rejected: sink caps disallow tmds %llu Hz (scdc=%u max_tmds=%u MHz frl=%u)",
			 dpy_id, (unsigned long long)tmds_hz,
			 hdmi_sink.scdc_present ? 1U : 0U,
			 hdmi_sink.max_tmds_mhz,
			 hdmi_sink.max_frl_rate);
		return -EINVAL;
	}
	if (hdmi_sink.probed) {
		bool caps_ok = kms_set_hdmi_sink_caps_gsp(dev, dpy_id, &hdmi_sink);

		/* Only modes > 340 MHz depend on RM accepting SCDC/scrambling/FRL caps;
		 * standard HDMI 1.4 modes (<= 340 MHz) log the refusal and continue. */
		if (!caps_ok && (tmds_hz == 0ULL || tmds_hz > KMS_HDMI_14_MAX_TMDS_HZ))
			return -EIO;
	}
	if (!kms_hdmi_obs_gen_matches(dev, dpy_id, obs_gen)) {
		kms_fail(0, "HDMI display 0x%x: sink observation changed during caps publish, retry commit",
			 dpy_id);
		return -EBUSY;
	}
	if (out_gen)
		*out_gen = obs_gen;
	return 0;
}

/* Pre-commit HDMI sink-caps gate run before head quiesce or audio teardown so
 * a pending hotplug observation (-EBUSY), downgraded sink (-EINVAL), or RM
 * refusal of required >340 MHz caps (-EIO) never mutes active outgoing audio. */
static int kms_hdmi_precheck_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				 u64 tmds_hz)
{
	int rc;

	if (!dev || !dev->caps.is_gsp_rm || !dev->h_client ||
	    !is_power_of_2(dpy_id))
		return 0;
	mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
	rc = kms_hdmi_validate_and_publish_locked(dev, dpy_id, tmds_hz, NULL);
	mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
	return rc;
}

/* Issues NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_ENABLE (0x00730273, 12 bytes, REA
 * nvDpyUpdateHdmiPreModesetEvo). Returns 0 on success, -EINVAL on invalid
 * arguments, or -EIO on RM refusal. */
static int kms_set_hdmi_enable_rm(struct nv_rs_kms_device *dev, u32 dpy_id,
				  bool enable)
{
	u8 params[12];
	u32 st;

	if (!dev || !dev->h_client || dpy_id == 0U)
		return -EINVAL;
	memset(params, 0, sizeof(params));
	/* +0x00 u8 subDeviceInstance = 0, +0x04 u32 displayId, +0x08 u8 enable */
	memcpy(params + 4, &dpy_id, sizeof(dpy_id));
	params[8] = enable ? 1U : 0U;
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE,
			    params, sizeof(params));
	if (st != 0U) {
		kms_fail(st, "HDMI %s of display 0x%x: RM status 0x%x",
			 enable ? "enable" : "disable", dpy_id, st);
		return -EIO;
	}
	return 0;
}

static void kms_hdmi_unlock_aux(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
}

static void kms_hdmi_rollback_disable_locked(struct nv_rs_kms_device *dev,
					     u32 dpy_id, const char *reason,
					     int rc)
{
	if (kms_set_hdmi_enable_rm(dev, dpy_id, false) != 0) {
		dev->hdmi_pending_disable_mask |= dpy_id;
		kms_fail(0, "HDMI display 0x%x: rollback disable failed (%s, rc=%d)",
			 dpy_id, reason, rc);
	} else {
		dev->hdmi_pending_disable_mask &= ~dpy_id;
	}
}

/* Issues NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_ENABLE (0x00730273, 12 bytes, REA
 * nvDpyUpdateHdmiPreModesetEvo) before Core modeset kickoff on HDMI connectors.
 * On GSP-RM with a single displayId bit, acquires the per-display AUX mutex
 * across snapshot/generation check, revalidation against `tmds_hz`,
 * SET_HDMI_SINK_CAPS publication, SET_HDMI_ENABLE, and a post-enable
 * observation-generation recheck. When `out_aux_held != NULL` and this call
 * returns 0, keeps the AUX mutex held (`*out_aux_held = true`) so the caller
 * can hold it through FRL training and the Core modeset kickoff before
 * releasing it with `kms_hdmi_unlock_aux()`. Returns 0 on success, -EBUSY when
 * a newer sink observation is pending or arrives during enable (rolling back
 * SET_HDMI_ENABLE(0) and recording `hdmi_pending_disable_mask` if the rollback
 * itself fails), -EINVAL when sink caps disallow `tmds_hz`, or -EIO on RM
 * refusal. */
static int kms_enable_hdmi_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
			       bool enable, u64 tmds_hz, bool *out_aux_held)
{
	int rc;

	if (out_aux_held)
		*out_aux_held = false;
	if (!dev || !dev->h_client || dpy_id == 0U)
		return -EINVAL;

	if (enable && dev->caps.is_gsp_rm && is_power_of_2(dpy_id)) {
		u32 obs_gen = 0U;

		mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
		rc = kms_hdmi_validate_and_publish_locked(dev, dpy_id, tmds_hz,
							  &obs_gen);
		if (rc != 0) {
			mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
			return rc;
		}
		rc = kms_set_hdmi_enable_rm(dev, dpy_id, true);
		if (rc != 0) {
			mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
			return rc;
		}
		if (!kms_hdmi_obs_gen_matches(dev, dpy_id, obs_gen)) {
			kms_fail(0, "HDMI enable for display 0x%x aborted: sink observation changed during enable",
				 dpy_id);
			kms_hdmi_rollback_disable_locked(dev, dpy_id,
							 "observation changed",
							 -EBUSY);
			mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
			return -EBUSY;
		}
		dev->hdmi_pending_disable_mask &= ~dpy_id;
		if (out_aux_held)
			*out_aux_held = true;
		else
			mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
		return 0;
	}

	if (!enable && dev->caps.is_gsp_rm && is_power_of_2(dpy_id)) {
		mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
		rc = kms_set_hdmi_enable_rm(dev, dpy_id, false);
		if (rc == 0)
			dev->hdmi_pending_disable_mask &= ~dpy_id;
		mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
		return rc;
	}

	rc = kms_set_hdmi_enable_rm(dev, dpy_id, enable);
	if (rc == 0)
		dev->hdmi_pending_disable_mask &= ~dpy_id;
	return rc;
}

/* Retries any unconfirmed rollback SET_HDMI_ENABLE(0) recorded in
 * `dev->hdmi_pending_disable_mask` (excluding `skip_dpy_mask`). Caller holds
 * `dev->commit_lock` (or runs during final device teardown). */
static bool kms_hdmi_drain_pending_disable(struct nv_rs_kms_device *dev,
					   u32 skip_dpy_mask)
{
	u32 pending;
	bool all_ok = true;
	u32 bit;

	if (!dev || !dev->h_client)
		return true;
	pending = dev->hdmi_pending_disable_mask & ~skip_dpy_mask;
	for (bit = 0; bit < 32U && pending != 0U; bit++) {
		u32 dpy = 1U << bit;

		if (!(pending & dpy))
			continue;
		pending &= ~dpy;
		if (kms_enable_hdmi_gsp(dev, dpy, false, 0ULL, NULL) != 0)
			all_ok = false;
	}
	return all_ok;
}

/* Waits for RM to report the Core channel idle, as stock nvEvoIsChannelIdleC3. Until then the
 * new SOR route is not live and RM refuses packet and audio controls for it. A failed query and a
 * timeout are logged, as in stock's GetChannelState and EvoInitWindowMapping3 (580.178.04
 * nvkms-evo3.c): the refusals that follow do not say that the Core update is what hangs. */
static bool kms_wait_core_idle_gsp(struct nv_rs_kms_device *dev)
{
	u32 tries, st, state = 0U;

	for (tries = 0; tries < 250U; tries++) {
		/* subDevice, channelClass, channelInstance, bIsChannelInDebugMode, channelState */
		u32 params[5] = { 0, dev->caps.core_channel_class };

		st = kms_rm_control(dev->h_client, NV_KMS_H_NVDISPLAY,
				    NVC370_CMD_GET_CHANNEL_INFO, params, sizeof(params));
		if (st != 0U) {
			kms_fail(st, "Core channel state query: RM status 0x%x", st);
			return false;
		}
		state = params[4];
		if (state == 1U) /* STATE_IDLE */
			return true;
		usleep_range(1000, 2000);
	}
	kms_fail(-ETIMEDOUT, "timed out waiting for the Core channel to go idle (state 0x%x)", state);
	return false;
}

/* SET_OD_PACKET (60 bytes): the packet starts at +0x15, after the bUsePsrHead byte.
 * [D] 580.178.04 source: NV0073_CTRL_SPECIFIC_SET_OD_PACKET_PARAMS in
 * ctrl0073specific.h:805-819 (ID 0x730288, packet limit 36 bytes); stock callers
 * hdmiPacketWrite0073() and nvkms-hdmi.c:704-731. RM handler: _nv025553rm. */
static u32 kms_set_od_packet_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, u32 head,
				 const u8 *pkt, u32 len)
{
	u8 params[60] = { 0 };
	/* subDevice, displayId, transmitControl = ENABLE (every frame), packetSize, targetHead */
	u32 hdr[5] = { 0, dpy_id, 1U, len, head };

	memcpy(params, hdr, sizeof(hdr));
	memcpy(params + 0x15, pkt, len);
	return kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			      NV0073_CMD_SPECIFIC_SET_OD_PACKET, params, sizeof(params));
}

/* Without an AVI InfoFrame a sink may decode the link as DVI and show the guard band. */
static void kms_send_hdmi_packets_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, u32 head)
{
	/* AVI v2, 13 bytes, checksum 0x6f: RGB, no VIC, default range. */
	static const u8 avi[17] = { 0x82, 0x02, 0x0d, 0x6f };
	/* General Control Packet: clear AVMUTE. */
	static const u8 gcp[10] = { 0x03, 0x00, 0x00, 0x10 };
	u32 st_avi = kms_set_od_packet_gsp(dev, dpy_id, head, avi, sizeof(avi));
	u32 st_gcp = kms_set_od_packet_gsp(dev, dpy_id, head, gcp, sizeof(gcp));

	if (st_avi || st_gcp)
		pr_warn_ratelimited("nvidia_rs_modeset: head %u HDMI packets failed (avi=0x%x gcp=0x%x)\n",
				    head, st_avi, st_gcp);
}

/* Locate the GPU's sibling function-1 HDA audio PCI device (if present) so
 * runtime PM keeps it awake while RM writes the ELD buffer (matching stock
 * nvkms-hdmi.c:RmSetELDAudioCaps + NV2080_CTRL_CMD_OS_UNIX_AUDIO_DYNAMIC_POWER). */
static struct pci_dev *kms_hda_sibling_get(struct nv_rs_kms_device *dev)
{
	struct device *os_dev;
	struct pci_dev *gpu_pdev, *hda_pdev;

	if (!dev || !dev->caps.os_device_ptr)
		return NULL;
	os_dev = (struct device *)dev->caps.os_device_ptr;
	if (!dev_is_pci(os_dev))
		return NULL;
	gpu_pdev = to_pci_dev(os_dev);
	if (!gpu_pdev->bus)
		return NULL;
	hda_pdev = pci_get_slot(gpu_pdev->bus,
				PCI_DEVFN(PCI_SLOT(gpu_pdev->devfn), 1));
	if (!hda_pdev)
		return NULL;
	if ((hda_pdev->class >> 8) != PCI_CLASS_MULTIMEDIA_HD_AUDIO) {
		pci_dev_put(hda_pdev);
		return NULL;
	}
	return hda_pdev;
}

/* Issues NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM (0x00730275, 12 bytes,
 * ctrl0073specific.h: u8 subDeviceInstance, pad[3], u32 displayId, u8 mute, pad[3]). */
static u32 kms_set_hdmi_audio_mute_gsp(struct nv_rs_kms_device *dev,
				       u32 dpy_id, bool mute)
{
	u8 params[12];

	if (!dev || !dev->h_client || dpy_id == 0)
		return 0;
	memset(params, 0, sizeof(params));
	memcpy(params + 4, &dpy_id, sizeof(dpy_id));
	params[8] = mute ? 1U : 0U;
	return kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			      NV0073_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM,
			      params, sizeof(params));
}

/* Issues NV0073_CTRL_CMD_DP_SET_AUDIO_MUTESTREAM (0x00731359, 12 bytes,
 * ctrl0073dp.h: u32 subDeviceInstance, u32 displayId, u32 mute). */
static u32 kms_set_dp_audio_mute_gsp(struct nv_rs_kms_device *dev,
				     u32 dpy_id, bool mute)
{
	u32 params[3];

	if (!dev || !dev->h_client || dpy_id == 0)
		return 0;
	params[0] = 0U;
	params[1] = dpy_id;
	params[2] = mute ? 1U : 0U;
	return kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			      NV0073_CMD_DP_SET_AUDIO_MUTESTREAM,
			      params, sizeof(params));
}

/* Issues NV0073_CTRL_CMD_DFP_SET_AUDIO_ENABLE (0x00731150, 12 bytes,
 * ctrl0073dfp.h: u32 subDeviceInstance, u32 displayId, u8 enable, pad[3]). */
static u32 kms_set_dfp_audio_enable_gsp(struct nv_rs_kms_device *dev,
					u32 dpy_id, bool enable)
{
	u8 params[12];

	if (!dev || !dev->h_client || dpy_id == 0)
		return 0;
	memset(params, 0, sizeof(params));
	memcpy(params + 4, &dpy_id, sizeof(dpy_id));
	params[8] = enable ? 1U : 0U;
	return kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			      NV0073_CMD_DFP_SET_AUDIO_ENABLE,
			      params, sizeof(params));
}

/* Issues NV0073_CTRL_CMD_DFP_SET_ELD_AUDIO_CAPS (0x00731144, 120 bytes,
 * ctrl0073dfp.h: subDeviceInstance, displayId, numELDSize, bufferELD[96],
 * maxFreqSupported, ctrl(bit0=PD, bit1=ELDV), deviceEntry). */
static u32 kms_set_eld_audio_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				      const u8 *eld, u32 eld_len, u32 max_freq,
				      u32 ctrl, u32 device_entry)
{
	u8 params[120];
	struct pci_dev *hda_pdev;
#ifdef __KERNEL__
	struct device *hda_codecs[8] = { NULL };
	unsigned int n_codecs = 0U;
#endif
	u32 clamped_len = min_t(u32, eld_len, NV_RS_KMS_ELD_MAX_BYTES);
	u32 st;

	if (!dev || !dev->h_client || dpy_id == 0)
		return 0;
	memset(params, 0, sizeof(params));
	/* +0x00 subDeviceInstance = 0 */
	memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
	if ((ctrl & 0x2U) && eld && clamped_len > 0U) {
		memcpy(params + 0x08, &clamped_len, sizeof(clamped_len));
		memcpy(params + 0x0c, eld, clamped_len);
		memcpy(params + 0x6c, &max_freq, sizeof(max_freq));
	}
	memcpy(params + 0x70, &ctrl, sizeof(ctrl));
	memcpy(params + 0x74, &device_entry, sizeof(device_entry));

	hda_pdev = kms_hda_sibling_get(dev);
	if (hda_pdev) {
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME)
		int pm_rc = pm_runtime_resume_and_get(&hda_pdev->dev);

		if (pm_rc < 0) {
			pci_dev_put(hda_pdev);
			return 0x00000059U; /* NV_ERR_OPERATING_SYSTEM */
		}
#endif
#ifdef __KERNEL__
		n_codecs = nv_rs_modeset_audio_dynamic_power_get(
			hda_pdev, hda_codecs,
			(unsigned int)(sizeof(hda_codecs) / sizeof(hda_codecs[0])));
#endif
	}

	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS,
			    params, sizeof(params));

	if (hda_pdev) {
#ifdef __KERNEL__
		if (n_codecs > 0U)
			nv_rs_modeset_audio_dynamic_power_put(hda_codecs, n_codecs);
#endif
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME)
		pm_runtime_put_autosuspend(&hda_pdev->dev);
#endif
		pci_dev_put(hda_pdev);
	}
	return st;
}

static void kms_audio_disable_head(struct nv_rs_kms_device *dev,
				   struct nv_rs_kms_head_state *hs,
				   bool pre_modeset)
{
	u32 dpy_id, conn_type, mask;

	if (!dev || !hs)
		return;
	if (hs->hw_audio_active && hs->hw_audio_dpy_id != 0U) {
		hs->hw_audio_cleanup_dpy_id = hs->hw_audio_dpy_id;
		hs->hw_audio_cleanup_conn_type = hs->hw_audio_conn_type;
		hs->hw_audio_cleanup_mask |= NV_KMS_AUDIO_CLEANUP_ELD |
					     NV_KMS_AUDIO_CLEANUP_MUTE;
		if (hs->hw_audio_conn_type == NV_RS_KMS_CONN_DP)
			hs->hw_audio_cleanup_mask |= NV_KMS_AUDIO_CLEANUP_DP_DISABLE;
		hs->hw_audio_active = false;
		hs->hw_audio_dpy_id = 0U;
		hs->hw_audio_conn_type = NV_RS_KMS_CONN_UNKNOWN;
		hs->hw_audio_eld_len = 0U;
		hs->hw_audio_max_freq = 0U;
	}

	mask = hs->hw_audio_cleanup_mask;
	dpy_id = hs->hw_audio_cleanup_dpy_id;
	conn_type = hs->hw_audio_cleanup_conn_type;
	if (mask == 0U || dpy_id == 0U)
		return;

	/* Stock nvkms-hdmi.c:nvHdmiDpEnableDisableAudio(FALSE): invalidate ELD
	 * first (PD=1,ELDV=0 pre-modeset or PD=0,ELDV=0 on power-off/detach),
	 * then mute/disable stream on DP or mute stream on HDMI. Clear each
	 * pending bit only once RM confirms it so failed controls are retried.
	 * During pre-modeset (`pre_modeset == true`), PD stays asserted (ctrl=1),
	 * so retain NV_KMS_AUDIO_CLEANUP_ELD until either kms_audio_enable_head
	 * succeeds or a final disable sends ctrl=0 (PD=0,ELDV=0). */
	if ((mask & NV_KMS_AUDIO_CLEANUP_ELD) &&
	    kms_set_eld_audio_caps_gsp(dev, dpy_id, NULL, 0U, 0U,
				       pre_modeset ? 0x1U : 0x0U, 0U) == 0U &&
	    !pre_modeset)
		mask &= ~NV_KMS_AUDIO_CLEANUP_ELD;

	if (conn_type == NV_RS_KMS_CONN_DP) {
		if ((mask & NV_KMS_AUDIO_CLEANUP_MUTE) &&
		    kms_set_dp_audio_mute_gsp(dev, dpy_id, true) == 0U)
			mask &= ~NV_KMS_AUDIO_CLEANUP_MUTE;
		if ((mask & NV_KMS_AUDIO_CLEANUP_DP_DISABLE) &&
		    kms_set_dfp_audio_enable_gsp(dev, dpy_id, false) == 0U)
			mask &= ~NV_KMS_AUDIO_CLEANUP_DP_DISABLE;
	} else if (conn_type == NV_RS_KMS_CONN_HDMI) {
		if ((mask & NV_KMS_AUDIO_CLEANUP_MUTE) &&
		    kms_set_hdmi_audio_mute_gsp(dev, dpy_id, true) == 0U)
			mask &= ~NV_KMS_AUDIO_CLEANUP_MUTE;
		mask &= ~NV_KMS_AUDIO_CLEANUP_DP_DISABLE;
	} else {
		mask = 0U;
	}

	hs->hw_audio_cleanup_mask = mask;
	if (mask == 0U) {
		hs->hw_audio_cleanup_dpy_id = 0U;
		hs->hw_audio_cleanup_conn_type = NV_RS_KMS_CONN_UNKNOWN;
	}
}

static void kms_audio_enable_head(struct nv_rs_kms_device *dev, u32 head,
				  struct nv_rs_kms_head_state *hs,
				  const struct nv_rs_kms_head_commit *commit)
{
	u32 st_stream = 0U, st_eld = 0U, progressed_mask = 0U;
	u32 max_freq, i;

	if (!dev || !hs || !commit || commit->dpy_id == 0U)
		return;
	if (commit->audio_eld_len == 0U ||
	    (commit->connector_type != NV_RS_KMS_CONN_HDMI &&
	     commit->connector_type != NV_RS_KMS_CONN_DP)) {
		/* Incoming commit owns commit->dpy_id without audio: drain or adopt
		 * any leftover display-scoped audio obligations from other heads so
		 * later disables on this head do not leave them orphaned. */
		for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
			struct nv_rs_kms_head_state *other = &dev->heads[i];

			if (other == hs)
				continue;
			if ((other->hw_audio_active &&
			     other->hw_audio_dpy_id == commit->dpy_id) ||
			    (other->hw_audio_cleanup_mask != 0U &&
			     other->hw_audio_cleanup_dpy_id == commit->dpy_id)) {
				kms_audio_disable_head(dev, other, false);
				if (other->hw_audio_cleanup_mask != 0U &&
				    other->hw_audio_cleanup_dpy_id == commit->dpy_id &&
				    (hs->hw_audio_cleanup_mask == 0U ||
				     hs->hw_audio_cleanup_dpy_id == commit->dpy_id)) {
					hs->hw_audio_cleanup_dpy_id = other->hw_audio_cleanup_dpy_id;
					hs->hw_audio_cleanup_conn_type =
						other->hw_audio_cleanup_conn_type;
					hs->hw_audio_cleanup_mask |= other->hw_audio_cleanup_mask;
					other->hw_audio_cleanup_mask = 0U;
					other->hw_audio_cleanup_dpy_id = 0U;
					other->hw_audio_cleanup_conn_type = NV_RS_KMS_CONN_UNKNOWN;
				}
			}
		}
		return;
	}

	if ((hs->hw_audio_active && hs->hw_audio_dpy_id != commit->dpy_id) ||
	    (hs->hw_audio_cleanup_mask != 0U &&
	     hs->hw_audio_cleanup_dpy_id != commit->dpy_id)) {
		kms_audio_disable_head(dev, hs, false);
		/* Keep unresolved cleanup associated with the previous display
		 * rather than overwriting its display ID or clearing source heads. */
		if (hs->hw_audio_cleanup_mask != 0U &&
		    hs->hw_audio_cleanup_dpy_id != commit->dpy_id)
			return;
	}

	/* Retiring/handing off the same connector to another head transfers any active
	 * or pending cleanup obligations to this head before clearing the previous head,
	 * so an immediate enable failure here never drops outstanding teardown work. */
	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
		struct nv_rs_kms_head_state *other = &dev->heads[i];

		if (other == hs)
			continue;
		if (other->hw_audio_active && other->hw_audio_dpy_id == commit->dpy_id) {
			progressed_mask |= NV_KMS_AUDIO_CLEANUP_ELD | NV_KMS_AUDIO_CLEANUP_MUTE;
			if (other->hw_audio_conn_type == NV_RS_KMS_CONN_DP)
				progressed_mask |= NV_KMS_AUDIO_CLEANUP_DP_DISABLE;
			other->hw_audio_active = false;
			other->hw_audio_dpy_id = 0U;
			other->hw_audio_conn_type = NV_RS_KMS_CONN_UNKNOWN;
			other->hw_audio_eld_len = 0U;
			other->hw_audio_max_freq = 0U;
		}
		if (other->hw_audio_cleanup_mask != 0U &&
		    other->hw_audio_cleanup_dpy_id == commit->dpy_id) {
			progressed_mask |= other->hw_audio_cleanup_mask;
			other->hw_audio_cleanup_mask = 0U;
			other->hw_audio_cleanup_dpy_id = 0U;
			other->hw_audio_cleanup_conn_type = NV_RS_KMS_CONN_UNKNOWN;
		}
	}

	/* If this display already had active audio (e.g. live ELD refresh), retain
	 * full teardown obligations if the refresh fails partway through. */
	if (hs->hw_audio_active && hs->hw_audio_dpy_id == commit->dpy_id) {
		progressed_mask |= NV_KMS_AUDIO_CLEANUP_ELD | NV_KMS_AUDIO_CLEANUP_MUTE;
		if (hs->hw_audio_conn_type == NV_RS_KMS_CONN_DP)
			progressed_mask |= NV_KMS_AUDIO_CLEANUP_DP_DISABLE;
	}

	max_freq = (commit->audio_max_freq >= 1U && commit->audio_max_freq <= 7U) ?
		   (u32)commit->audio_max_freq : 3U;

	/* Stock nvkms-hdmi.c:nvHdmiDpEnableDisableAudio(TRUE): unmute/enable
	 * audio stream, then push ELD with PD=1 | ELDV=1 (0x3). Mark audio
	 * active only after every required control succeeds; record any
	 * partial progress in hw_audio_cleanup_mask so teardown/retries undo it. */
	if (commit->connector_type == NV_RS_KMS_CONN_HDMI) {
		st_stream = kms_set_hdmi_audio_mute_gsp(dev, commit->dpy_id, false);
		if (st_stream == 0U)
			progressed_mask |= NV_KMS_AUDIO_CLEANUP_MUTE;
	} else {
		u32 st_en = kms_set_dfp_audio_enable_gsp(dev, commit->dpy_id, true);

		if (st_en == 0U) {
			progressed_mask |= NV_KMS_AUDIO_CLEANUP_DP_DISABLE;
			st_stream = kms_set_dp_audio_mute_gsp(dev, commit->dpy_id, false);
			if (st_stream == 0U)
				progressed_mask |= NV_KMS_AUDIO_CLEANUP_MUTE;
		} else {
			st_stream = st_en;
		}
	}

	if (st_stream == 0U) {
		st_eld = kms_set_eld_audio_caps_gsp(dev, commit->dpy_id,
						    commit->audio_eld,
						    commit->audio_eld_len,
						    max_freq, 0x3U, 0U);
		if (st_eld == 0U)
			progressed_mask |= NV_KMS_AUDIO_CLEANUP_ELD;
	}

	if (st_stream == 0U && st_eld == 0U) {
		hs->hw_audio_active = true;
		hs->hw_audio_dpy_id = commit->dpy_id;
		hs->hw_audio_conn_type = commit->connector_type;
		hs->hw_audio_eld_len = min_t(u8, commit->audio_eld_len,
					     (u8)NV_RS_KMS_ELD_MAX_BYTES);
		memcpy(hs->hw_audio_eld, commit->audio_eld, hs->hw_audio_eld_len);
		hs->hw_audio_max_freq = (u8)max_freq;
		if (hs->hw_audio_cleanup_dpy_id == commit->dpy_id) {
			hs->hw_audio_cleanup_mask = 0U;
			hs->hw_audio_cleanup_dpy_id = 0U;
			hs->hw_audio_cleanup_conn_type = NV_RS_KMS_CONN_UNKNOWN;
		}
		pr_info("nvidia_rs_modeset: head %u %s audio ELD programmed (dpy=0x%x max_freq=%u)\n",
			head,
			commit->connector_type == NV_RS_KMS_CONN_DP ? "DP" : "HDMI",
			commit->dpy_id, max_freq);
	} else {
		hs->hw_audio_active = false;
		hs->hw_audio_dpy_id = 0U;
		hs->hw_audio_conn_type = NV_RS_KMS_CONN_UNKNOWN;
		hs->hw_audio_eld_len = 0U;
		hs->hw_audio_max_freq = 0U;
		if (progressed_mask != 0U) {
			hs->hw_audio_cleanup_dpy_id = commit->dpy_id;
			hs->hw_audio_cleanup_conn_type = commit->connector_type;
			hs->hw_audio_cleanup_mask |= progressed_mask;
		}
		pr_warn_ratelimited("nvidia_rs_modeset: head %u %s audio enable failed (dpy=0x%x stream_rc=0x%x eld_rc=0x%x)\n",
				    head,
				    commit->connector_type == NV_RS_KMS_CONN_DP ? "DP" : "HDMI",
				    commit->dpy_id, st_stream, st_eld);
	}
}

/* Issues NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO (0x0073028b, 56 bytes, REA _nv003197kms)
 * to discover the board-wired SOR sublink protocol (SINGLE_TMDS_A/B, DUAL_TMDS, DP_A/B).
 * Promotes HDMI whose effective TMDS character clock (`pclk * bpc / 8`) exceeds 600 MHz
 * to SOR_PROTOCOL_HDMI_FRL (0xc). */
static u32 kms_query_or_protocol_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				     u32 conn_type, u64 tmds_hz)
{
	u8 params[56];
	u32 proto = kms_sor_protocol_for_conn(conn_type);

	if (conn_type == NV_RS_KMS_CONN_HDMI && tmds_hz > 600000000ULL)
		return NVDISP_SOR_PROTO_HDMI_FRL;

	if (!dev || !dev->h_client || dpy_id == 0)
		return proto;

	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
	if (kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			   NV0073_CMD_SPECIFIC_OR_GET_INFO, params, sizeof(params)) == 0) {
		u32 or_type = 0, or_proto = 0;

		memcpy(&or_type, params + 0x0c, sizeof(or_type));
		memcpy(&or_proto, params + 0x10, sizeof(or_proto));
		if (or_type == 2U) { /* SOR */
			switch (or_proto) {
			case NVDISP_SOR_PROTO_SINGLE_TMDS_A:
			case NVDISP_SOR_PROTO_SINGLE_TMDS_B:
			case NVDISP_SOR_PROTO_DUAL_TMDS:
			case NVDISP_SOR_PROTO_DP_A:
			case NVDISP_SOR_PROTO_DP_B:
				proto = or_proto;
				break;
			default:
				break;
			}
		}
	}
	return proto;
}

/* Issues NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_FRL_CONFIG (0x0073029a, 16 bytes)
 * to train an HDMI 2.1 FRL link for >600 MHz effective TMDS clocks (4K@120/144Hz, 10bpc, 8K).
 * Returns true if FRL training succeeded. */
static bool kms_train_hdmi_frl_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, u64 eff_pclk_hz)
{
	u8 params[16];
	u32 frl_rate;

	if (!dev || !dev->h_client || dpy_id == 0)
		return false;
	frl_rate = kms_hdmi_frl_required_rate(eff_pclk_hz);
	if (frl_rate == 0U)
		return false;
	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
	memcpy(params + 0x08, &frl_rate, sizeof(frl_rate));
	return kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			      NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG,
			      params, sizeof(params)) == 0;
}

/* Issues NV5070_CTRL_CMD_SET_SOR_FLUSH_MODE (0x50700457, 20 bytes, ctrl5070or.h)
 * around DisplayPort link training. Exiting flush mode MUST set bImmediate=1 (+0x09)
 * because RM does not support exit flush in LoadV mode. */
static bool kms_set_sor_flush_mode_gsp(struct nv_rs_kms_device *dev, u32 sor,
				       u32 head, bool enable)
{
	u8 params[20];
	u32 head_mask = (head < NV_RS_KMS_MAX_HEADS) ? (1U << head) : 0U;

	if (!dev || !dev->h_client)
		return false;
	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &sor, sizeof(sor));
	params[0x08] = enable ? 1U : 0U;
	params[0x09] = enable ? 0U : 1U; /* bImmediate=1 required on flush exit */
	memcpy(params + 0x0c, &head_mask, sizeof(head_mask));
	return kms_rm_control(dev->h_client, NV_KMS_H_NVDISPLAY,
			      NV5070_CMD_SET_SOR_FLUSH_MODE, params, sizeof(params)) == 0;
}

static bool kms_dp2x_uhbr_has_rate(u32 uhbr_mask, u32 lanes, u64 req_mbps)
{
	if (lanes != 1U && lanes != 2U && lanes != 4U)
		return false;
	if ((uhbr_mask & 0x1U) && req_mbps <= (38680ULL * lanes) / 4ULL)
		return true;
	if ((uhbr_mask & 0x2U) && req_mbps <= (52220ULL * lanes) / 4ULL)
		return true;
	if ((uhbr_mask & 0x4U) && req_mbps <= (77370ULL * lanes) / 4ULL)
		return true;
	return false;
}

static inline bool kms_dp_head_is_live(const struct nv_rs_kms_device *dev, u32 head)
{
	return dev && head < NV_RS_KMS_MAX_HEADS && dev->heads[head].hw_active;
}

static bool kms_dp2x_run_stages_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				    u32 data, u32 extra_cmd)
{
	static const u32 stages[4] = {
		0x00000003U, /* SETTING_TRUE | SET_PRE_LT  (1 << 1) */
		0x00000005U, /* SETTING_TRUE | SET_CHNL_EQ (2 << 1) */
		0x00000007U, /* SETTING_TRUE | SET_CDS     (3 << 1) */
		0x00000009U, /* SETTING_TRUE | SET_POST_LT (4 << 1) */
	};
	const bool is_fake =
		(extra_cmd & NV0073_DP2X_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION) != 0U;
	u32 i;

	for (i = 0; i < ARRAY_SIZE(stages); i++) {
		u8 params[24];
		u32 cmd = stages[i] | extra_cmd;
		u32 st, err = 0;

		memset(params, 0, sizeof(params));
		memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
		memcpy(params + 0x08, &cmd, sizeof(cmd));
		memcpy(params + 0x0c, &data, sizeof(data));
		st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
				    NV0073_CMD_DP2X_LINK_TRAINING_CTRL,
				    params, sizeof(params));
		memcpy(&err, params + 0x14, sizeof(err));
		/* Stock dp_evoadapter2x.cpp:631-635, 675-785: during fake training (force),
		 * polling short-circuits to success so only RM status != 0 stops the sequence. */
		if (st != 0 || (!is_fake && err != 0))
			return false;
	}
	return true;
}

/* Issues 4-stage NV0073_CTRL_CMD_DP2X_LINK_TRAINING_CTRL (0x00731383, 24 bytes) for
 * Blackwell RTX 50 DP 2.1 UHBR10 / UHBR13.5 / UHBR20 (128b/132b channel coding).
 * Tries each GPU-supported UHBR rate that carries req_mbps on `lanes` in ascending
 * order so a sink lacking an intermediate rate (e.g. UHBR13.5) cleanly falls through
 * to a higher mutually supported rate (e.g. UHBR20). Checks both RM control status
 * and the reply `err` field (+0x14) after every normal stage. On a failed retrain while
 * `head` is live, sends stock fake link training (DONOT_TOGGLE_TRANSMISSION) at the
 * highest supported UHBR rate before leaving flush mode (dp_connectorimpl.cpp:4611,
 * dp_evoadapter2x.cpp:631-635), checking only RM status per stage. Returns true only
 * when SOR flush entry, all four training stages for a candidate rate, and SOR flush
 * exit succeed. */
static bool kms_train_dp2x_uhbr_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				    u32 sor, u32 head, u32 lanes, u64 req_mbps,
				    u32 uhbr_mask)
{
	static const struct {
		u32 mask_bit;
		u32 bw_code;
		u64 max_mbps;
	} uhbr_rates[3] = {
		{ 0x1U, 0x0aU, 38680ULL }, /* UHBR10.0 (~38680 Mbps usable, 4 lanes) */
		{ 0x2U, 0x0bU, 52220ULL }, /* UHBR13.5 (~52220 Mbps usable, 4 lanes) */
		{ 0x4U, 0x0cU, 77370ULL }, /* UHBR20.0 (~77370 Mbps usable, 4 lanes) */
	};
	bool has_candidate = false;
	bool trained = false;
	bool flush_ok;
	u32 max_fake_data = 0U;
	u32 c;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	if (lanes != 1U && lanes != 2U && lanes != 4U)
		return false;

	for (c = 0; c < ARRAY_SIZE(uhbr_rates); c++) {
		if ((uhbr_mask & uhbr_rates[c].mask_bit) != 0U) {
			max_fake_data = ((uhbr_rates[c].bw_code & 0xfU) << 4) | (lanes & 0xfU);
			if (req_mbps <= (uhbr_rates[c].max_mbps * lanes) / 4ULL)
				has_candidate = true;
		}
	}
	if (!has_candidate)
		return false;

	if (!kms_set_sor_flush_mode_gsp(dev, sor, head, true))
		return false;

	for (c = 0; c < ARRAY_SIZE(uhbr_rates); c++) {
		u32 data;

		if (!(uhbr_mask & uhbr_rates[c].mask_bit) ||
		    req_mbps > (uhbr_rates[c].max_mbps * lanes) / 4ULL)
			continue;

		data = ((uhbr_rates[c].bw_code & 0xfU) << 4) | (lanes & 0xfU);
		if (kms_dp2x_run_stages_gsp(dev, dpy_id, data, 0U)) {
			trained = true;
			break;
		}
	}

	if (!trained && kms_dp_head_is_live(dev, head) && max_fake_data != 0U)
		(void)kms_dp2x_run_stages_gsp(dev, dpy_id, max_fake_data,
					      NV0073_DP2X_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION);

	flush_ok = kms_set_sor_flush_mode_gsp(dev, sor, head, false);
	return trained && flush_ok;
}

static inline u32 kms_dp_get_caps_param_size(const struct nv_rs_kms_device *dev)
{
	return (dev && (dev->caps.rm_abi_flags & NV_RS_KMS_ABI_FLAG_GMC)) ?
		NV0073_DP_GET_CAPS_SIZE_620 : NV0073_DP_GET_CAPS_SIZE_580;
}

static inline u32 kms_system_get_active_param_size(const struct nv_rs_kms_device *dev)
{
	return (dev && (dev->caps.rm_abi_flags & NV_RS_KMS_ABI_FLAG_GMC)) ?
		NV0073_SYSTEM_GET_ACTIVE_SIZE_620 : NV0073_SYSTEM_GET_ACTIVE_SIZE_580;
}

/* Queries NV0073_CTRL_CMD_DP_GET_CAPS (0x00731369), trying the R620+ 64-byte layout
 * first and falling back to the R580 60-byte layout so both GSP-RM ABIs succeed. */
static bool kms_query_dp_caps_gsp(struct nv_rs_kms_device *dev, u32 sor,
				  u8 caps_out[NV0073_DP_GET_CAPS_SIZE_620],
				  u32 *out_len)
{
	static const u32 sizes[2] = {
		NV0073_DP_GET_CAPS_SIZE_620,
		NV0073_DP_GET_CAPS_SIZE_580,
	};
	u32 i;

	if (!dev || !dev->h_client || !caps_out || !out_len)
		return false;

	for (i = 0; i < ARRAY_SIZE(sizes); i++) {
		memset(caps_out, 0, NV0073_DP_GET_CAPS_SIZE_620);
		memcpy(caps_out + 0x04, &sor, sizeof(sor));
		if (kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
				   NV0073_CMD_DP_GET_CAPS, caps_out,
				   sizes[i]) == 0) {
			*out_len = sizes[i];
			return true;
		}
	}
	*out_len = 0U;
	return false;
}

/* After a non-zero AUXCH or DP_CTRL, ask whether that display is still up.
 * Burst of 8 per display, then one line a second, so a retry loop cannot flood
 * dmesg and the ~40 ms 0x25 window stays visible. Not called for this query. */
static void kms_dp_log_connect_state(struct nv_rs_kms_device *dev, u32 dpy_id,
				     u32 ctrl_cmd, u32 ctrl_st)
{
	static u32 gate_dpy;
	static u32 gate_n;
	static u64 gate_ns;
	u64 now = ktime_get_boottime_ns();
	u32 st;

	u8 params[16];
	u32 mask = 0U, retry_ms = 0U;

	if (!dev || !dev->h_client || dpy_id == 0U)
		return;
	if (gate_dpy != dpy_id || gate_ns == 0ULL ||
	    now - gate_ns >= 1000000000ULL) {
		gate_dpy = dpy_id;
		gate_n = 0U;
		gate_ns = now ? now : 1ULL;
	}
	if (gate_n >= 8U)
		return;
	gate_n++;
	/* NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE_PARAMS, 16 bytes: displayMask
	 * at +8, retryTimeMs at +12. One display bit in, the connected subset out. */
	memset(params, 0, sizeof(params));
	memcpy(params + 8, &dpy_id, sizeof(dpy_id));
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_SYSTEM_GET_CONNECT_STATE,
			    params, sizeof(params));
	memcpy(&mask, params + 8, sizeof(mask));
	memcpy(&retry_ms, params + 12, sizeof(retry_ms));
	pr_info("nvidia_rs_modeset: DP ctrl 0x%x dpy=0x%x st=0x%x connect_state st=0x%x mask=0x%x dpy_up=%u retry_ms=%u\n",
		ctrl_cmd, dpy_id, ctrl_st, st, mask,
		(mask & dpy_id) ? 1U : 0U, retry_ms);
}

/* Same display and same bytes inside one second: keep the first line. */
static void kms_dp_log_caps(u32 dpy_id, u8 aux_rd, bool ext_block,
			    u8 base_bw, u8 base_lanes, bool base_ok,
			    u8 ext_bw, u8 ext_lanes, bool ext_ok,
			    u32 bw, u32 lanes, bool live)
{
	static u32 last_dpy, last_sig;
	static u64 last_ns;
	u32 sig;
	u64 now = ktime_get_boottime_ns();

	sig = (u32)aux_rd |
	      ((u32)base_bw << 8) | ((u32)base_lanes << 16) |
	      ((u32)ext_bw << 20) | ((u32)ext_lanes << 28) |
	      (base_ok ? 0x2U : 0U) | (ext_ok ? 0x4U : 0U) |
	      (ext_block ? 0x8U : 0U) | (live ? 0x10U : 0U) |
	      (bw << 1);
	if (last_dpy == dpy_id && last_sig == sig && last_ns != 0ULL &&
	    now - last_ns < 1000000000ULL)
		return;
	last_dpy = dpy_id;
	last_sig = sig;
	last_ns = now ? now : 1ULL;
	pr_info("nvidia_rs_modeset: dpy 0x%x DPCD caps: 0x000e=0x%02x ext_block=%s base 0x%02x/0x%02x%s ext 0x%02x/0x%02x%s -> bw 0x%02x lanes %u %s\n",
		dpy_id, aux_rd, ext_block ? "read" : "skipped",
		base_bw, base_lanes, base_ok ? "" : (ext_block ? " (skipped)" : " (read failed)"),
		ext_bw, ext_lanes, ext_ok ? "" : (ext_block ? " (read failed)" : " (skipped)"),
		bw, lanes, live ? "live" : "fake");
}

static int kms_dp_sink_index(u32 dpy_id)
{
	u32 bit;

	if (dpy_id == 0U || (dpy_id & (dpy_id - 1U)) != 0U)
		return -1;
	for (bit = 0; bit < 32U; bit++) {
		if (dpy_id & (1U << bit))
			return (int)bit;
	}
	return -1;
}

static void kms_dp_sink_make_fake(struct nv_rs_kms_dp_sink *slot)
{
	memset(slot, 0, sizeof(*slot));
	slot->state = KMS_DP_SINK_FAKE;
	slot->bw = KMS_DP_FAKE_LINK_BW;
	slot->lanes = KMS_DP_FAKE_LANES;
	slot->dpcd_rev = KMS_DP_FAKE_DPCD_REV;
}

/* Caller holds conn_probe_lock. Generation 0 is reserved so a store can reject
 * an unset observation. */
static u32 kms_dp_sink_bump_obs_locked(struct nv_rs_kms_device *dev, u32 bit)
{
	dev->dp_sink_gen[bit]++;
	if (dev->dp_sink_gen[bit] == 0U)
		dev->dp_sink_gen[bit] = 1U;
	return dev->dp_sink_gen[bit];
}

/* Bump the observation generation under conn_probe_lock. Callers that already
 * sampled connection state under that lock copy the generation out instead. */
static u32 kms_dp_sink_begin_obs(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	int idx = kms_dp_sink_index(dpy_id);
	u32 gen = 0U;

	if (!dev || idx < 0)
		return 0U;
	mutex_lock(&dev->conn_probe_lock);
	gen = kms_dp_sink_bump_obs_locked(dev, (u32)idx);
	mutex_unlock(&dev->conn_probe_lock);
	return gen;
}

static inline bool kms_dp_link_down_test(const struct nv_rs_kms_device *dev, u32 dpy_id)
{
	bool down;

	mutex_lock(&nv_rs_dp_sink_lock);
	down = (dev->dp_link_down_mask & dpy_id) != 0U;
	mutex_unlock(&nv_rs_dp_sink_lock);
	return down;
}

static inline void kms_dp_link_down_set(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	mutex_lock(&nv_rs_dp_sink_lock);
	dev->dp_link_down_mask |= dpy_id;
	mutex_unlock(&nv_rs_dp_sink_lock);
}

static inline void kms_dp_link_down_clear(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	mutex_lock(&nv_rs_dp_sink_lock);
	dev->dp_link_down_mask &= ~dpy_id;
	mutex_unlock(&nv_rs_dp_sink_lock);
}

/* Publishes a sink slot under conn_probe_lock -> nv_rs_dp_sink_lock when `gen`
 * is still current. When `check_unplug` is true (preserving sleeping-sink fields),
 * refuses to publish and returns false if `dp_unplug_seq[idx]` changed since
 * `expected_unplug_seq`, preventing a mid-refresh unplug IRQ from leaving stale
 * preserved capabilities published. */
static bool kms_dp_sink_store_checked(struct nv_rs_kms_device *dev, u32 dpy_id,
				      const struct nv_rs_kms_dp_sink *slot, u32 gen,
				      bool check_unplug, u32 expected_unplug_seq)
{
	int idx = kms_dp_sink_index(dpy_id);

	if (!dev || !slot || idx < 0 || gen == 0U)
		return false;
	mutex_lock(&dev->conn_probe_lock);
	if (dev->dp_sink_gen[idx] != gen) {
		mutex_unlock(&dev->conn_probe_lock);
		return true;
	}
	mutex_lock(&nv_rs_dp_sink_lock);
	if (check_unplug &&
	    (u32)atomic_read(&dev->dp_unplug_seq[idx]) != expected_unplug_seq) {
		mutex_unlock(&nv_rs_dp_sink_lock);
		mutex_unlock(&dev->conn_probe_lock);
		return false;
	}
	dev->dp_sink[idx] = *slot;
	/* Clear dp_link_down_mask on disconnect ONLY when this observation is current. */
	if (!slot->connected)
		dev->dp_link_down_mask &= ~dpy_id;
	mutex_unlock(&nv_rs_dp_sink_lock);
	mutex_unlock(&dev->conn_probe_lock);
	return true;
}

/* silent-ok: without the unplug check, false only means nothing to publish. */
static void kms_dp_sink_store(struct nv_rs_kms_device *dev, u32 dpy_id,
			      const struct nv_rs_kms_dp_sink *slot, u32 gen)
{
	(void)kms_dp_sink_store_checked(dev, dpy_id, slot, gen, false, 0U);
}

static void kms_dp_sink_load(struct nv_rs_kms_device *dev, u32 dpy_id,
			     struct nv_rs_kms_dp_sink *out)
{
	int idx = kms_dp_sink_index(dpy_id);

	if (!out)
		return;
	if (!dev || idx < 0) {
		kms_dp_sink_make_fake(out);
		return;
	}
	mutex_lock(&nv_rs_dp_sink_lock);
	*out = dev->dp_sink[idx];
	mutex_unlock(&nv_rs_dp_sink_lock);
	if (out->state != KMS_DP_SINK_LIVE && out->state != KMS_DP_SINK_FAKE)
		kms_dp_sink_make_fake(out);
}

static bool kms_hdmi_sink_store(struct nv_rs_kms_device *dev, u32 dpy_id,
				const struct nv_rs_kms_hdmi_sink *slot, u32 gen)
{
	int idx = kms_dp_sink_index(dpy_id);

	if (!dev || !slot || idx < 0 || gen == 0U)
		return false;
	mutex_lock(&dev->conn_probe_lock);
	if (dev->dp_sink_gen[idx] != gen) {
		mutex_unlock(&dev->conn_probe_lock);
		return false;
	}
	mutex_lock(&nv_rs_dp_sink_lock);
	dev->hdmi_sink[idx] = *slot;
	dev->hdmi_sink_gen[idx] = gen;
	mutex_unlock(&nv_rs_dp_sink_lock);
	mutex_unlock(&dev->conn_probe_lock);
	return true;
}

static void kms_hdmi_sink_load(struct nv_rs_kms_device *dev, u32 dpy_id,
			       struct nv_rs_kms_hdmi_sink *out)
{
	int idx = kms_dp_sink_index(dpy_id);

	if (!out)
		return;
	memset(out, 0, sizeof(*out));
	if (!dev || idx < 0)
		return;
	mutex_lock(&nv_rs_dp_sink_lock);
	*out = dev->hdmi_sink[idx];
	mutex_unlock(&nv_rs_dp_sink_lock);
}

static bool kms_hdmi_sink_load_current(struct nv_rs_kms_device *dev, u32 dpy_id,
				       struct nv_rs_kms_hdmi_sink *out, u32 *out_gen)
{
	int idx = kms_dp_sink_index(dpy_id);
	u32 cur_gen, stored_gen;

	if (out)
		memset(out, 0, sizeof(*out));
	if (out_gen)
		*out_gen = 0U;
	if (!dev || !out || idx < 0)
		return false;
	mutex_lock(&dev->conn_probe_lock);
	cur_gen = dev->dp_sink_gen[idx];
	mutex_lock(&nv_rs_dp_sink_lock);
	*out = dev->hdmi_sink[idx];
	stored_gen = dev->hdmi_sink_gen[idx];
	mutex_unlock(&nv_rs_dp_sink_lock);
	mutex_unlock(&dev->conn_probe_lock);
	if (cur_gen != 0U && stored_gen != cur_gen)
		return false;
	if (out_gen)
		*out_gen = cur_gen;
	return true;
}

static bool kms_hdmi_obs_gen_matches(struct nv_rs_kms_device *dev, u32 dpy_id,
				     u32 expected_gen)
{
	int idx = kms_dp_sink_index(dpy_id);
	bool match;

	if (!dev || idx < 0)
		return false;
	mutex_lock(&dev->conn_probe_lock);
	match = (dev->dp_sink_gen[idx] == expected_gen);
	mutex_unlock(&dev->conn_probe_lock);
	return match;
}

static void kms_hdmi_refresh_sink_caps_locked(struct nv_rs_kms_device *dev,
					      u32 dpy_id, bool connected,
					      u32 gen)
{
	struct nv_rs_kms_hdmi_sink slot;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	memset(&slot, 0, sizeof(slot));
	slot.probed = true;

	if (connected && dev->rm_disp_ready && dev->h_client != 0U) {
		struct nv0073_specific_get_edid_v2_params *edid;
		u32 st;

		edid = kzalloc(sizeof(*edid), GFP_KERNEL);
		if (edid) {
			edid->display_id = dpy_id;
			edid->buffer_size = NV_RS_KMS_EDID_MAX_BYTES;
			st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
					    NV0073_CMD_SPECIFIC_GET_EDID_V2,
					    edid, sizeof(*edid));
			if (st == 0U && edid->buffer_size >= 128U &&
			    edid->buffer_size <= NV_RS_KMS_EDID_MAX_BYTES)
				kms_parse_hdmi_sink_caps_from_edid(edid->edid_buffer,
								   edid->buffer_size,
								   &slot);
			kfree(edid);
		}
	}
	if (kms_hdmi_sink_store(dev, dpy_id, &slot, gen))
		(void)kms_set_hdmi_sink_caps_gsp(dev, dpy_id, &slot);
}

static void kms_hdmi_refresh_sink_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
					   bool connected, u32 gen)
{
	if (!dev || !dev->caps.is_gsp_rm || !is_power_of_2(dpy_id))
		return;
	mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
	kms_hdmi_refresh_sink_caps_locked(dev, dpy_id, connected, gen);
	mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
}

static u32 kms_hdmi_begin_edid_obs_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
					  u32 req_len)
{
	u32 gen = 0U;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	/* Short-buffer EDID requests may truncate CTA extension blocks; leave
	 * dp_sink_gen untouched so they never invalidate a pending full refresh. */
	if (!dev || !dev->caps.is_gsp_rm || !is_power_of_2(dpy_id) ||
	    req_len < NV_RS_KMS_EDID_MAX_BYTES)
		return 0U;
	mutex_lock(&dev->conn_probe_lock);
	if ((dev->hdmi_dpy_mask & dpy_id) != 0U)
		gen = kms_dp_sink_bump_obs_locked(dev, __ffs(dpy_id));
	mutex_unlock(&dev->conn_probe_lock);
	return gen;
}

static void kms_hdmi_note_edid_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
				      const u8 *edid_buf, u32 edid_len, u32 req_len,
				      u32 gen)
{
	struct nv_rs_kms_hdmi_sink slot;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	if (!dev || !dev->caps.is_gsp_rm || !is_power_of_2(dpy_id) || gen == 0U)
		return;
	/* Do not overwrite full cached caps when a caller requested only a truncated slice
	 * smaller than both NV_RS_KMS_EDID_MAX_BYTES and the EDID's declared block count. */
	if (edid_buf && edid_len >= 128U &&
	    req_len < NV_RS_KMS_EDID_MAX_BYTES &&
	    req_len < (1U + (u32)edid_buf[0x7e]) * 128U)
		return;
	memset(&slot, 0, sizeof(slot));
	slot.probed = true;
	if (edid_buf && edid_len >= 128U)
		kms_parse_hdmi_sink_caps_from_edid(edid_buf, edid_len, &slot);
	if (kms_hdmi_sink_store(dev, dpy_id, &slot, gen))
		(void)kms_set_hdmi_sink_caps_gsp(dev, dpy_id, &slot);
}

static void kms_dp_sink_record_edid_war(struct nv_rs_kms_device *dev, u32 dpy_id,
					const u8 *edid, u32 len)
{
	int idx = kms_dp_sink_index(dpy_id);

	if (!dev || idx < 0 || !edid || len < 12U)
		return;
	mutex_lock(&nv_rs_dp_sink_lock);
	kms_dp_sink_apply_edid(&dev->dp_sink[idx], edid, len);
	mutex_unlock(&nv_rs_dp_sink_lock);
}

static inline bool kms_dp_aux_is_ack(u32 st, u32 reply_type, u32 sz_out)
{
	return st == 0U && (reply_type & 0xfU) == 0U && sz_out > 0U;
}

static inline bool kms_dp_aux_status_retryable(u32 st)
{
	return st == 0U || st == NV_ERR_BUSY_RETRY ||
	       st == NV_ERR_TIMEOUT || st == NV_ERR_TIMEOUT_RETRY;
}

/* Single native DP AUX transaction via NV0073_CTRL_CMD_DP_AUXCH_CTRL (0x00731341, 48 B).
 * Stock dp_evoadapter.cpp:1100 passes 0-based `size = len - 1` on input and receives
 * 1-based bytes completed on output (`replyType == 0` = ACK). */
static u32 kms_dp_aux_xfer_once_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				    u32 addr, u8 *data, u32 len, bool is_write,
				    u32 *out_sz, u32 *out_reply, u32 *out_retry_ms)
{
	u8 params[48];
	u32 cmd = is_write ? NV0073_DP_AUXCH_CMD_NATIVE_WRITE
			   : NV0073_DP_AUXCH_CMD_NATIVE_READ;
	u32 sz_in = len - 1U;
	u32 sz_out = 0U, reply_type = 0xffU, retry_ms = 0U;
	u32 st;

	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
	memcpy(params + 0x0c, &cmd, sizeof(cmd));
	memcpy(params + 0x10, &addr, sizeof(addr));
	if (is_write)
		memcpy(params + 0x14, data, len);
	memcpy(params + 0x24, &sz_in, sizeof(sz_in));

	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DP_AUXCH_CTRL, params, sizeof(params));
	memcpy(&sz_out, params + 0x24, sizeof(sz_out));
	memcpy(&reply_type, params + 0x28, sizeof(reply_type));
	memcpy(&retry_ms, params + 0x2c, sizeof(retry_ms));

	if (kms_dp_aux_is_ack(st, reply_type, sz_out)) {
		if (sz_out > len)
			sz_out = len;
		if (!is_write)
			memcpy(data, params + 0x14, sz_out);
	}
	if (out_sz)
		*out_sz = sz_out;
	if (out_reply)
		*out_reply = reply_type;
	if (out_retry_ms)
		*out_retry_ms = retry_ms;
	return st;
}

/* Native DP AUX read/write via NV0073_CTRL_CMD_DP_AUXCH_CTRL (0x00731341, 48 bytes).
 * Stock dp_evoadapter.cpp:1100 passes 0-based `size = len - 1` on input and receives
 * 1-based bytes completed on output (`replyType == 0` = ACK). */
static bool kms_dp_aux_transfer_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				    u32 addr, u8 *data, u32 len, bool is_write)
{
	u32 done = 0U;

	if (!dev || !dev->h_client || dpy_id == 0 || !data || len == 0 || len > 16U)
		return false;
	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));

	/* Per ctrl0073dp.h:113, sinks may return fewer bytes than requested; advance
	 * through remaining chunks until all `len` bytes complete. */
	while (done < len) {
		u32 chunk = len - done;
		u32 attempt;
		u32 got = 0U;

		for (attempt = 0; attempt < 5U; attempt++) {
			u32 cur_addr = addr + done;
			u32 sz_out = 0U, reply_type = 0xffU, retry_ms = 0U;
			u32 st;

			st = kms_dp_aux_xfer_once_gsp(dev, dpy_id, cur_addr,
						      data + done, chunk, is_write,
						      &sz_out, &reply_type, &retry_ms);
			if (kms_dp_aux_is_ack(st, reply_type, sz_out)) {
				got = sz_out;
				break;
			}
			/* Stock dp_evoadapter.cpp:1152-1164 treats NV_ERR_TIMEOUT as AUX defer/retry
			 * alongside NV_ERR_BUSY_RETRY and NV_ERR_TIMEOUT_RETRY; stop on hard errors. */
			if (!kms_dp_aux_status_retryable(st)) {
				pr_warn("nvidia_rs_modeset: DP AUX %s addr=0x%x len=%u dpy=0x%x failed st=0x%x reply=0x%x sz=%u\n",
					is_write ? "wr" : "rd", cur_addr, chunk, dpy_id,
					st, reply_type, sz_out);
				kms_dp_log_connect_state(dev, dpy_id,
							 NV0073_CMD_DP_AUXCH_CTRL, st);
				return false;
			}
			if (retry_ms > 0U && attempt + 1U < 5U) {
				if (retry_ms > 50U)
					retry_ms = 50U;
				msleep(retry_ms);
			}
		}
		if (got == 0U) {
			pr_warn("nvidia_rs_modeset: DP AUX %s addr=0x%x len=%u dpy=0x%x exhausted retries\n",
				is_write ? "wr" : "rd", addr + done, chunk, dpy_id);
			kms_dp_log_connect_state(dev, dpy_id,
						 NV0073_CMD_DP_AUXCH_CTRL,
						 NV_ERR_TIMEOUT_RETRY);
			return false;
		}
		done += got;
	}
	return true;
}

/* Issues NV0073_CTRL_CMD_DP_MAIN_LINK_CTRL (0x00731356, 12 bytes, ogkm-580.178.04
 * dp_evoadapter.cpp:1330 EvoMainLink::configurePowerState). */
static u32 kms_dp_main_link_ctrl_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, bool power_up)
{
	u32 params[3];

	params[0] = 0U; /* subDeviceInstance */
	params[1] = dpy_id;
	params[2] = power_up ? NV0073_DP_MAIN_LINK_CTRL_POWERUP
			     : NV0073_DP_MAIN_LINK_CTRL_POWERDOWN;
	return kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			      NV0073_CMD_DP_MAIN_LINK_CTRL, params, sizeof(params));
}

/* Issues NV0073_CTRL_CMD_DP_GET_EDP_DATA (0x00731361, 12 bytes, ogkm-580.178.04
 * dp_evoadapter.cpp:221-255 EvoMainLink::getEdpPowerData). Decodes only panel power
 * and DPCD D0/D3; on error assumes panel off and D3. */
static bool kms_dp_get_edp_data_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				    bool *panel_on, bool *dpcd_d0)
{
	u32 params[3] = { 0U, dpy_id, 0U };
	u32 st;

	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DP_GET_EDP_DATA, params, sizeof(params));
	if (st != 0U) {
		*panel_on = false;
		*dpcd_d0 = false;
		return false;
	}
	*panel_on = (params[2] & NV0073_DP_GET_EDP_DATA_PANEL_POWER_ON) != 0U;
	*dpcd_d0 = (params[2] & NV0073_DP_GET_EDP_DATA_DPCD_POWER_STATE_D3) == 0U;
	return true;
}

/* Single-attempt DPCD 0x00600 read matching DPCDHALImpl::getPowerState
 * (ogkm-580.178.04 dp_configcaps.cpp:2096-2120): unreadable sink counts as D3. */
static bool kms_dp_read_power_state_d0_locked(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	u8 data = 0U;
	u32 sz_out = 0U, reply = 0xffU, st;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	st = kms_dp_aux_xfer_once_gsp(dev, dpy_id, NV_DPCD_SET_POWER, &data, 1U,
				      false, &sz_out, &reply, NULL);
	if (!kms_dp_aux_is_ack(st, reply, sz_out))
		return false;
	return (data & NV_DPCD_SET_POWER_VAL_MASK) == NV_DPCD_SET_POWER_VAL_D0_NORMAL;
}

/* Stock DPCDHALImpl::setPowerState (ogkm-580.178.04 dp_configcaps.cpp:1822-1895):
 * grants extended DPRX wake timeout (0x00119) before D3 when requested, then writes
 * DPCD 0x00600 (D0=1 / D3=2), retrying EVERY non-ACK result (including NACK, zero-byte
 * ACK, and RM errors such as 0x25) until ACK or both >= 40 retries and the wake timeout
 * have elapsed (stock divergence SD-4854: honors full u16 wake_timeout_ms up to 5100 ms
 * instead of stock's NvU8 timeout variable, and uses a single-layer loop with a 6000-try
 * runaway-clock guard instead of nested AuxRetry). */
static bool kms_dp_write_power_state_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
					    bool on, u16 wake_timeout_ms,
					    bool honor_removing)
{
	u16 timeout_ms = kms_dp_power_timeout_ms(on, wake_timeout_ms);
	u8 data = on ? NV_DPCD_SET_POWER_VAL_D0_NORMAL
		     : NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
	u64 start_ns, deadline_ns;
	u32 retries = 0U, last_st = 0U, last_reply = 0xffU;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));

	if (!on && wake_timeout_ms > 1U) {
		u8 grant = NV_DPCD_EXTENDED_DPRX_WAKE_TIMEOUT_PERIOD_GRANTED;

		if (!kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD_EXTENDED_DPRX_WAKE_TIMEOUT,
					     &grant, 1U, true))
			pr_warn("nvidia_rs_modeset: DP dpy 0x%x extended wake-timeout grant (0x119) failed\n",
				dpy_id);
	}

	start_ns = ktime_get_boottime_ns();
	deadline_ns = start_ns + (u64)timeout_ms * 1000000ULL;

	for (;;) {
		u32 sz_out = 0U, reply = 0xffU, retry_ms = 0U;
		u64 now_ns;

		last_st = kms_dp_aux_xfer_once_gsp(dev, dpy_id, NV_DPCD_SET_POWER,
						   &data, 1U, true,
						   &sz_out, &reply, &retry_ms);
		last_reply = reply;
		if (kms_dp_aux_is_ack(last_st, reply, sz_out))
			return true;
		retries++;
		if (honor_removing && READ_ONCE(dev->removing))
			break;
		now_ns = ktime_get_boottime_ns();
		if ((retries >= 40U && now_ns >= deadline_ns) || retries >= 6000U)
			break;
		if (retry_ms > 0U) {
			msleep(retry_ms > 20U ? 20U : retry_ms);
		} else if (retries >= 40U && now_ns < deadline_ns) {
			u64 rem_ms = div_u64(deadline_ns - now_ns + 999999ULL, 1000000ULL);

			msleep(rem_ms > 10U ? 10U : (u32)rem_ms);
		} else {
			usleep_range(500, 1000);
		}
	}

	pr_warn("nvidia_rs_modeset: DPCD SET_POWER dpy 0x%x %s failed after %u tries (st=0x%x reply=0x%x)\n",
		dpy_id, on ? "D0" : "D3", retries, last_st, last_reply);
	return false;
}

/* Stock ConnectorImpl::isLinkLost() + DPCDHALImpl::fetchLinkStatusLegacy()
 * (ogkm-580.178.04 dp_connectorimpl.cpp:4862-4897, dp_configcaps.cpp:1711-1752):
 * checks RM link laneCount (NV0073_CTRL_CMD_DP_GET_LINK_CONFIG, 0x00731360, 24 B)
 * and sink DPCD 0x00202..0x00204 (CR/EQ/SL per active lane + INTERLANE_ALIGN_DONE). */
static bool kms_dp_link_is_lost_locked(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	u32 params[6];
	u8 lane_status[3];
	u32 st, lanes, i;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	memset(params, 0, sizeof(params));
	params[1] = dpy_id;
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DP_GET_LINK_CONFIG, params, sizeof(params));
	if (st != 0U)
		return true;
	lanes = params[2] & 0xfU;
	if (lanes == 0U)
		return true;
	if (lanes > 4U)
		lanes = 4U;

	memset(lane_status, 0, sizeof(lane_status));
	if (!kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD_LANE0_1_STATUS,
				     lane_status, sizeof(lane_status), false))
		return true;
	if ((lane_status[2] & 0x01U) == 0U)
		return true;
	for (i = 0U; i < lanes; i++) {
		u32 bits = (lane_status[i >> 1] >> (4U * (i & 1U))) & 0x07U;

		if (bits != 0x07U)
			return true;
	}
	return false;
}

/* Fetches EDID under already-held dp_aux_lock via kms_fetch_edid_rm_locked() to
 * populate Stock's EDID disableDpcdPowerOff WAR when DPMS OFF runs before any
 * kms_get_edid() call. */
static bool kms_dp_fetch_edid_war_locked(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	struct nv_rs_kms_dp_sink sink;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	if (!dev->rm_disp_ready || !dev->has_physical_connectors)
		return false;
	if (kms_fetch_edid_rm_locked(dev, dpy_id, NULL, NV_RS_KMS_EDID_MAX_BYTES,
				     12U, NULL, NULL, false) != 0)
		return false;
	kms_dp_sink_load(dev, dpy_id, &sink);
	return sink.edid_war_valid && sink.bypass_dpcd_off != 0U;
}

/* Issues NV0073_CTRL_CMD_DP_CONFIGURE_FEC (0x0073137a, 12 bytes, dp_connectorimpl.cpp:7350). */
static bool kms_dp_configure_fec_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				     bool enable)
{
	u8 params[12];

	if (!dev || !dev->h_client || dpy_id == 0)
		return false;
	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
	params[0x08] = enable ? 1U : 0U;
	return kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			      NV0073_CMD_DP_CONFIGURE_FEC, params,
			      sizeof(params)) == 0;
}

/* Writes Sink DPCD 0x00160 (DSC_ENABLE: bit 0 = DECOMPRESSION_ENABLE, dp_deviceimpl.cpp:3069). */
static bool kms_dp_set_sink_dsc_enable_gsp(struct nv_rs_kms_device *dev,
					   u32 dpy_id, bool enable)
{
	u8 val = enable ? 0x01U : 0x00U;

	return kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD14_DSC_ENABLE,
				       &val, 1U, true);
}

/* Clears Sink DPCD 0x00120 (FEC_CONFIGURATION: bit 0 = FEC_READY, dpcd14.h:257)
 * set by RM when NV0073_CTRL_CMD_DP_CTRL runs with ENABLE_FEC_TRUE. */
static bool kms_dp_clear_sink_fec_ready_gsp(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	u8 val = 0x00U;

	return kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD14_FEC_CONFIGURATION,
				       &val, 1U, true);
}

/* Issues NV0073_CTRL_CMD_DP_SET_MANUAL_DISPLAYPORT (0x00731365, 4 bytes; stock
 * dp_evoadapter.cpp:162-165). GSP-RM requires pDisp->bManualDisplayPort == 1 before
 * accepting NV0073_CTRL_CMD_DP_CONFIG_STREAM (0x00731362); otherwise headConfigDpStream
 * rejects it with NV_ERR_ILLEGAL_ACTION (0x16). Once enabled, RM disables automatic DP
 * watermark programming so every DP 1.4a SST stream (both DSC and uncompressed) must be
 * configured via 0x00731362. */
static bool kms_enable_dp_manual_mode_gsp(struct nv_rs_kms_device *dev)
{
	u32 subdev = 0U;
	u32 st;

	if (!dev || !dev->h_client)
		return false;
	if (dev->dp_manual_enabled)
		return true;
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DP_SET_MANUAL_DISPLAYPORT,
			    &subdev, sizeof(subdev));
	if (st == 0U) {
		dev->dp_manual_enabled = true;
		return true;
	}
	pr_warn("nvidia_rs_modeset: DP_SET_MANUAL_DISPLAYPORT (0x00731365) failed st=0x%x\n", st);
	return false;
}

/* Issues NV0073_CTRL_CMD_DP_CONFIG_STREAM (0x00731362, 84 bytes, dp_connectorimpl.cpp:8045)
 * for Single-Stream Transport (SST) DSC and uncompressed TU/watermark/HBlankSym/VBlankSym
 * overrides. */
static bool kms_dp_config_stream_sst_gsp(struct nv_rs_kms_device *dev, u32 head,
					 u32 sor, u32 sor_proto,
					 u32 tu_size, u32 watermark,
					 u32 hblank_sym, u32 vblank_sym,
					 bool dual_mode, u32 *out_st)
{
	u8 params[84];
	u32 dp_link = (sor_proto == NVDISP_SOR_PROTO_DP_B) ? 1U : 0U;
	u32 color_fmt = 0U; /* RGB */
	u32 st;

	if (out_st)
		*out_st = 0xffffffffU;
	if (!dev || !dev->h_client)
		return false;
	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &head, sizeof(head));
	memcpy(params + 0x08, &sor, sizeof(sor));
	memcpy(params + 0x0c, &dp_link, sizeof(dp_link));
	params[0x10] = 1U; /* bEnableOverride = TRUE */
	params[0x11] = 0U; /* bMST = FALSE (SST) */
	memcpy(params + 0x18, &hblank_sym, sizeof(hblank_sym));
	memcpy(params + 0x1c, &vblank_sym, sizeof(vblank_sym));
	memcpy(params + 0x20, &color_fmt, sizeof(color_fmt));
	params[0x24] = dual_mode ? 1U : 0U; /* bEnableTwoHeadOneOr */
	params[0x44] = 1U; /* SST.bEnhancedFraming = TRUE */
	memcpy(params + 0x48, &tu_size, sizeof(tu_size));
	memcpy(params + 0x4c, &watermark, sizeof(watermark));
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DP_CONFIG_STREAM, params,
			    sizeof(params));
	if (out_st)
		*out_st = st;
	return st == 0U;
}

static u32 kms_dp14_norm_link_bw(u8 raw)
{
	if (raw >= 0x1eU)
		return 0x1eU;
	if (raw >= 0x14U)
		return 0x14U;
	if (raw >= 0x0aU)
		return 0x0aU;
	if (raw >= 0x06U)
		return 0x06U;
	return 0U;
}

static u64 kms_dp14_uncomp_cap_mbps(u32 link_bw, u32 lanes)
{
	if ((link_bw != 0x06U && link_bw != 0x0aU &&
	     link_bw != 0x14U && link_bw != 0x1eU) ||
	    (lanes != 1U && lanes != 2U && lanes != 4U))
		return 0ULL;
	return (u64)link_bw * 216ULL * (u64)lanes;
}

static u64 kms_dp14_uncomp_cap_bps_margin(u32 link_bw, u32 lanes)
{
	/* Exact margin-adjusted capacity in bps: mbps * 10^6 * 994 / 1000 = mbps * 1000 * 994. */
	return kms_dp14_uncomp_cap_mbps(link_bw, lanes) * 1000ULL * 994ULL;
}

static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *dev, u32 sink_bits,
				    u32 fec_bits, u32 fec_ready_bits)
{
	u32 disconn;

	if (!dev || (sink_bits | fec_bits | fec_ready_bits) == 0U)
		return;
	/* Never re-arm absent-sink AUX writes once GET_CONNECT_STATE confirmed a
	 * disconnect on that display; keep source-side GPU FEC cleanup active. */
	mutex_lock(&nv_rs_kms_lock);
	disconn = dev->dsc_disconnected_mask;
	dev->dsc_teardown_sink_mask |= (sink_bits & ~disconn);
	dev->dsc_teardown_fec_mask |= fec_bits;
	dev->dsc_teardown_fec_ready_mask |= (fec_ready_bits & ~disconn);
	dev->dsc_teardown_gen++;
	mutex_unlock(&nv_rs_kms_lock);
}

static u32 kms_dp_pending_dsc_mask_locked(const struct nv_rs_kms_device *dev)
{
	return dev->dsc_teardown_sink_mask |
	       dev->dsc_teardown_fec_mask |
	       dev->dsc_teardown_fec_ready_mask |
	       dev->dsc_teardown_sleep_mask;
}

/* Commit-side update of the retry mask: a closing device sets bits in it under the same lock. */
static void kms_dp_update_head_cleanup(struct nv_rs_kms_head_state *hs, u32 set, u32 clear)
{
	mutex_lock(&nv_rs_kms_lock);
	hs->hw_pending_cleanup_dpy_mask = (hs->hw_pending_cleanup_dpy_mask | set) & ~clear;
	mutex_unlock(&nv_rs_kms_lock);
}

static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *dev)
{
	u32 mask;

	mutex_lock(&nv_rs_kms_lock);
	mask = kms_dp_pending_dsc_mask_locked(dev);
	mutex_unlock(&nv_rs_kms_lock);
	return mask;
}

static bool kms_dp_is_disconnected(const struct nv_rs_kms_device *dev, u32 dpy_id)
{
	bool disconnected;

	mutex_lock(&nv_rs_kms_lock);
	disconnected = (dev->dsc_disconnected_mask & dpy_id) != 0U;
	mutex_unlock(&nv_rs_kms_lock);
	return disconnected;
}

static void kms_dp_clear_disconnected(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	mutex_lock(&nv_rs_kms_lock);
	dev->dsc_disconnected_mask &= ~dpy_id;
	dev->dsc_teardown_gen++;
	mutex_unlock(&nv_rs_kms_lock);
}

/* Records that a modeset woke a DPMS-OFF sink and then aborted before scanout,
 * arming dsc_teardown_sleep_mask so rollback cleanup restores D3/eDP sleep (and
 * retains a retry obligation on failure). When rearm_link_down is true (the
 * modeset aborted after link training already cleared dp_link_down_mask),
 * re-arms dp_link_down_mask unless a disconnect was observed. */
static void kms_dp_mark_sleep_restore(struct nv_rs_kms_device *dev, u32 dpy_id,
				      bool rearm_link_down)
{
	if (!dev || dpy_id == 0U)
		return;
	mutex_lock(&nv_rs_kms_lock);
	if ((dev->dsc_disconnected_mask & dpy_id) == 0U) {
		if (rearm_link_down)
			kms_dp_link_down_set(dev, dpy_id);
		if (kms_dp_link_down_test(dev, dpy_id))
			dev->dsc_teardown_sleep_mask |= dpy_id;
	}
	mutex_unlock(&nv_rs_kms_lock);
}

/* Wakes a DPMS-powered-down sink (dp_link_down_mask set) back to D0 before AUX
 * or link-training traffic. Returns true if it powered up eDP or issued a D0 write.
 * Caller holds kms_dp_aux_mutex(dev, dpy_id). */
static bool kms_dp_wake_if_down_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
				       bool power_up_edp, bool honor_removing)
{
	struct nv_rs_kms_dp_sink sink;
	bool woke = false;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	if (!kms_dp_link_down_test(dev, dpy_id))
		return false;
	kms_dp_sink_load(dev, dpy_id, &sink);
	if (power_up_edp && (READ_ONCE(dev->edp_dpy_mask) & dpy_id) != 0U) {
		(void)kms_dp_main_link_ctrl_gsp(dev, dpy_id, true);
		woke = true;
	}
	if (kms_dp_supports_power_state(sink.state, sink.dpcd_rev)) {
		(void)kms_dp_write_power_state_locked(dev, dpy_id, true,
						      sink.wake_timeout_ms, honor_removing);
		woke = true;
	}
	return woke;
}

/* Restores DPMS sleep state (DPCD 0x00600 D3 and eDP main-link powerdown) after
 * post-detach DSC teardown temporarily woke a DPMS-OFF sink to D0. Returns false
 * if D3 write or eDP powerdown failed so teardown preserves a retry obligation.
 * Caller holds kms_dp_aux_mutex(dev, dpy_id). */
static bool kms_dp_restore_sleep_locked(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	struct nv_rs_kms_dp_sink sink;
	bool ok = true;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	if (!kms_dp_link_down_test(dev, dpy_id))
		return true;
	kms_dp_sink_load(dev, dpy_id, &sink);
	if (sink.edid_war_valid && sink.bypass_dpcd_off)
		return true;
	if (kms_dp_supports_power_state(sink.state, sink.dpcd_rev))
		ok = kms_dp_write_power_state_locked(dev, dpy_id, false,
						     sink.wake_timeout_ms, true);
	if ((READ_ONCE(dev->edp_dpy_mask) & dpy_id) != 0U) {
		u32 st = kms_dp_main_link_ctrl_gsp(dev, dpy_id, false);

		if (st != 0U) {
			pr_warn("nvidia_rs_modeset: DP_MAIN_LINK_CTRL dpy 0x%x restore powerdown: st=0x%x\n",
				dpy_id, st);
			ok = false;
		}
	}
	return ok;
}

/* Cleanly disables Sink DPCD 0x00160 DSC decompression, GPU FEC (dp_connectorimpl.cpp:4941),
 * and Sink DPCD 0x00120 FEC_READY. Preserves per-displayId pending cleanup masks on failure
 * so unfinished steps are retried before reusing the link, on head disable retry, or on device
 * close until confirmed or a fresh disconnect probe retires them. When restore_sleep is true
 * (post-detach/close cleanup), restores D3 and eDP main-link powerdown if teardown woke a
 * DPMS-OFF sink and retains dsc_teardown_sleep_mask on failure so subsequent cleanup retries
 * restoration even after the DSC masks clear; link-training callers pass false to keep the
 * sink awake and retire any pending sleep-restore obligation. */
static bool kms_dp_teardown_dsc_locked_ex(struct nv_rs_kms_device *dev, u32 dpy_id,
					  bool restore_sleep)
{
	bool sink_ok = true, fec_ok = true, fec_ready_ok = true, sleep_ok = true;
	bool need_sink, need_fec, need_fec_ready, need_sleep, woke = false;

	if (!dev || !dev->h_client || dpy_id == 0)
		return false;

	mutex_lock(&nv_rs_kms_lock);
	need_sink = (dev->dsc_teardown_sink_mask & dpy_id) != 0U;
	need_fec = (dev->dsc_teardown_fec_mask & dpy_id) != 0U;
	need_fec_ready = (dev->dsc_teardown_fec_ready_mask & dpy_id) != 0U;
	need_sleep = (dev->dsc_teardown_sleep_mask & dpy_id) != 0U;
	mutex_unlock(&nv_rs_kms_lock);
	if (!need_sink && !need_fec && !need_fec_ready && !need_sleep)
		return true;

	/* If the sink was put to sleep via DPMS D3 (possibly with an extended wake
	 * timeout of up to 5.1 s), wake it to D0 before issuing the 5-try AUX clears
	 * for DPCD 0x00160 / 0x00120 so head disable and close do not fail -EBUSY. */
	if (need_sink || need_fec_ready)
		woke = kms_dp_wake_if_down_locked(dev, dpy_id, true, false);

	if (need_sink) {
		sink_ok = kms_dp_set_sink_dsc_enable_gsp(dev, dpy_id, false);
		if (sink_ok) {
			mutex_lock(&nv_rs_kms_lock);
			dev->dsc_teardown_sink_mask &= ~dpy_id;
			mutex_unlock(&nv_rs_kms_lock);
		}
	}
	if (need_fec) {
		fec_ok = kms_dp_configure_fec_gsp(dev, dpy_id, false);
		if (fec_ok) {
			mutex_lock(&nv_rs_kms_lock);
			dev->dsc_teardown_fec_mask &= ~dpy_id;
			mutex_unlock(&nv_rs_kms_lock);
		}
	}
	if (need_fec_ready) {
		fec_ready_ok = kms_dp_clear_sink_fec_ready_gsp(dev, dpy_id);
		if (fec_ready_ok) {
			mutex_lock(&nv_rs_kms_lock);
			dev->dsc_teardown_fec_ready_mask &= ~dpy_id;
			mutex_unlock(&nv_rs_kms_lock);
		}
	}
	if (restore_sleep) {
		if (woke || need_sleep) {
			sleep_ok = kms_dp_restore_sleep_locked(dev, dpy_id);
			mutex_lock(&nv_rs_kms_lock);
			if (sleep_ok)
				dev->dsc_teardown_sleep_mask &= ~dpy_id;
			else
				dev->dsc_teardown_sleep_mask |= dpy_id;
			mutex_unlock(&nv_rs_kms_lock);
		}
	} else if (need_sleep) {
		mutex_lock(&nv_rs_kms_lock);
		dev->dsc_teardown_sleep_mask &= ~dpy_id;
		mutex_unlock(&nv_rs_kms_lock);
	}
	if (!(sink_ok && fec_ok && fec_ready_ok && sleep_ok))
		return kms_fail(false, "dpy 0x%x: sink DSC off %d, FEC off %d, sink FEC-ready clear %d, sleep restore %d",
				dpy_id, sink_ok, fec_ok, fec_ready_ok, sleep_ok);
	return true;
}

static bool kms_dp_teardown_dsc_locked(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	return kms_dp_teardown_dsc_locked_ex(dev, dpy_id, false);
}

static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	bool ok;

	mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
	ok = kms_dp_teardown_dsc_locked_ex(dev, dpy_id, true);
	mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
	return ok;
}

/* Issues NV0073_CTRL_CMD_DP_CTRL (0x00731343, 28 bytes, REA _nv000100kms / DPSerializerLinkTrain)
 * with NV5070_CTRL_CMD_SET_SOR_FLUSH_MODE bracketing, DP 2.1 UHBR10/13.5/20 (0x00731383) on
 * Blackwell+ when stream bitrate exceeds 4-lane HBR3 (25920 Mbps), DP 1.4a DSC + FEC
 * (`0x00731341` DPCD + `nv_rs_modeset_plan_dp_dsc` + `0x00731343` ENABLE_FEC +
 * `0x0073137a` CONFIGURE_FEC + DPCD `0x00160` + `0x00731362` CONFIG_STREAM) when
 * `req_mbps` exceeds available uncompressed source/sink DP 1.4a link capacity on Turing+
 * (`core_channel_class >= 0xc57d`), DP 1.4a rate/lane selection via 64B/60B `DP_GET_CAPS`
 * (`0x00731369`) + Sink DPCD `0x00001..0x00002`, and `FALLBACK_CONFIG` retry (`0x4000`).
 * Returns true only when link training (and DSC/FEC stream setup when used) and SOR flush exit succeed. */
static bool kms_dp_select_sst_rate(const u8 *caps, u32 caps_len,
				   bool manual_enabled, bool legacy_fallback,
				   u32 eff_max_bw, u32 eff_max_lanes,
				   const struct nv_rs_kms_mode_timings *mode,
				   u64 pclk_hz, u64 req_bps, bool is_10bpc,
				   u32 *out_bw, u32 *out_tu, u32 *out_wm,
				   u32 *out_hb, u32 *out_vb, int *out_last_wm_rc)
{
	static const u32 sst_rates[4] = { 0x06U, 0x0aU, 0x14U, 0x1eU };
	u32 r_idx;
	int last_wm_rc = 0;

	if (out_last_wm_rc)
		*out_last_wm_rc = 0;
	if (manual_enabled && !mode)
		return false;

	for (r_idx = 0; r_idx < ARRAY_SIZE(sst_rates); r_idx++) {
		u32 cand_bw = sst_rates[r_idx];
		u32 tu = 0U, wm = 0U, hb = 0U, vb = 0U;
		u64 cand_cap_bps;
		bool cand_exceeded;

		if (cand_bw > eff_max_bw)
			break;
		cand_cap_bps = legacy_fallback
			? (kms_dp14_uncomp_cap_mbps(cand_bw, eff_max_lanes) * 1000000ULL)
			: kms_dp14_uncomp_cap_bps_margin(cand_bw, eff_max_lanes);
		cand_exceeded = legacy_fallback ? (req_bps > cand_cap_bps)
						: (req_bps >= cand_cap_bps);
		if (cand_exceeded)
			continue;
		if (manual_enabled) {
			last_wm_rc = nv_rs_modeset_calc_dp_sst_watermark(
				caps, caps_len,
				cand_bw, eff_max_lanes, pclk_hz,
				mode->hdisplay, mode->htotal,
				is_10bpc ? 10U : 8U,
				&tu, &wm, &hb, &vb);
			if (last_wm_rc != 0)
				continue;
		}
		if (out_bw)
			*out_bw = cand_bw;
		if (out_tu)
			*out_tu = tu;
		if (out_wm)
			*out_wm = wm;
		if (out_hb)
			*out_hb = hb;
		if (out_vb)
			*out_vb = vb;
		if (out_last_wm_rc)
			*out_last_wm_rc = 0;
		return true;
	}
	if (out_last_wm_rc)
		*out_last_wm_rc = last_wm_rc;
	return false;
}

/* NV0073_CTRL_CMD_DP_CTRL (NV0073_CTRL_DP_CTRL_PARAMS, 28 bytes): cmd at +0x08, data at +0x0c,
 * which RM rewrites with the trained lane count / link bw, err at +0x10, retryTimeMs at +0x14. */
static u32 kms_dp_ctrl_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, u32 cmd, u32 data,
			   u32 *out_data, u32 *err, u32 *out_retry_ms)
{
	u8 params[28];
	u32 st, retry_ms = 0U;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
	memcpy(params + 0x08, &cmd, sizeof(cmd));
	memcpy(params + 0x0c, &data, sizeof(data));
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DP_CTRL, params, sizeof(params));
	memcpy(out_data, params + 0x0c, sizeof(*out_data));
	memcpy(err, params + 0x10, sizeof(*err));
	memcpy(&retry_ms, params + 0x14, sizeof(retry_ms));
	if (out_retry_ms)
		*out_retry_ms = retry_ms;
	if (st == 0U) {
		pr_info("nvidia_rs_modeset: DP_CTRL ok dpy=0x%x cmd=0x%x trained bw=0x%02x lanes=%u data=0x%x err=0x%x\n",
			dpy_id, cmd, (*out_data >> 8) & 0xffU, *out_data & 0x1fU,
			*out_data, *err);
	} else {
		kms_dp_log_connect_state(dev, dpy_id, NV0073_CMD_DP_CTRL, st);
	}
	return st;
}

/* NV0073_CTRL_CMD_DP_NOTIFY_LT (0x73138f, 12 bytes): subdevice, displayId, bLTInProgress. */
static bool kms_dp_notify_lt_send(struct nv_rs_kms_device *dev, u32 dpy_id,
				  bool in_progress)
{
	u8 params[12];
	u32 st;

	if (!dev || !dev->h_client || dpy_id == 0U)
		return false;
	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
	params[0x08] = in_progress ? 1U : 0U;
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DP_NOTIFY_LT, params, sizeof(params));
	if (st != 0U)
		pr_warn("nvidia_rs_modeset: DP_NOTIFY_LT dpy=0x%x in_progress=%u st=0x%x\n",
			dpy_id, in_progress ? 1U : 0U, st);
	return st == 0U;
}

/* Downspread bits when a successful GET_CAPS says the GPU has no downspread.
 * PHY-repeater bit when that flag is set and the DPCD count equals the DFP count
 * (0 == 0 included). A failed LTTPR read leaves the DPCD count at 0, which is
 * stock's value before the read (dp_configcaps.cpp parseAndReadCaps). */
static u32 kms_dp_ornament_cmd(u32 cmd, const u8 *caps, u32 caps_len,
			       const struct nv_rs_kms_dp_sink *sink)
{
	if (caps && caps_len > 0x1dU && caps[0x1d] == 0U)
		cmd |= NV0073_DP_CMD_DISABLE_DOWNSPREAD |
		       NV0073_DP_CMD_USE_DOWNSPREAD_FORCE;
	if (caps && caps_len > 0x1aU && caps[0x1a] != 0U && sink &&
	    sink->phy_dpcd_ok && sink->phy_rm_ok &&
	    sink->phy_dpcd == sink->phy_rm)
		cmd |= NV0073_DP_CMD_TRAIN_PHY_REPEATER;
	return cmd;
}

/* Stock EvoMainLink::train inner loop: up to 3 DP_CTRL calls while RM returns
 * retryTimeMs, then one FALLBACK_CONFIG retry at the same bw/lanes.
 * stock divergence SD-21: stock then walks lowerConfig / CR_DONE_LANE. */
static u32 kms_dp_ctrl_train(struct nv_rs_kms_device *dev, u32 dpy_id,
			     u32 cmd, u32 bw, u32 lanes,
			     const struct nv_rs_kms_dp_sink *sink,
			     const u8 *caps, u32 caps_len,
			     u32 *out_data, u32 *err)
{
	u32 target = 0U;
	u32 st = 0xffffffffU;
	bool phy;
	bool notified;

	cmd = kms_dp_ornament_cmd(cmd, caps, caps_len, sink);
	phy = (cmd & NV0073_DP_CMD_TRAIN_PHY_REPEATER) != 0U;
	if (phy && sink)
		target = sink->phy_dpcd;
	/* stock divergence SD-20: NOTIFY_LT only when dp_notify_lt=1 and the
	 * GMC ABI is selected. Stock 620 always brackets training. */
	notified = false;
	if (dp_notify_lt && dev->caps.rm_abi_flags & NV_RS_KMS_ABI_FLAG_GMC)
		notified = kms_dp_notify_lt_send(dev, dpy_id, true);

	for (;;) {
		u32 attempt;
		u32 data = (bw << 8) | (lanes & 0x1fU) | ((target & 0xfU) << 19);
		u32 try_cmd = cmd & ~NV0073_DP_CMD_FALLBACK_CONFIG;
		bool fec_bad = false;

		for (attempt = 0U; attempt < 3U; attempt++) {
			u32 retry_ms = 0U;

			st = kms_dp_ctrl_gsp(dev, dpy_id, try_cmd, data,
					     out_data, err, &retry_ms);
			fec_bad = (try_cmd & NV0073_DP_CMD_ENABLE_FEC_TRUE) != 0U &&
				  err && (*err & NV0073_DP_ERR_ENABLE_FEC) != 0U;
			if (st == 0U && !fec_bad)
				break;
			/* A completed call that only failed FEC is not an RM retry. */
			if (st == 0U || retry_ms == 0U || attempt + 1U >= 3U)
				break;
			msleep(retry_ms);
		}
		if (st != 0U || fec_bad) {
			kms_fail(st, "dpy 0x%x: DP_CTRL bw=0x%x lanes=%u refused st=0x%x err=0x%x; retrying with fallback",
				 dpy_id, bw, lanes, st, err ? *err : 0U);
			try_cmd |= NV0073_DP_CMD_FALLBACK_CONFIG;
			st = kms_dp_ctrl_gsp(dev, dpy_id, try_cmd, data, out_data, err, NULL);
			fec_bad = (try_cmd & NV0073_DP_CMD_ENABLE_FEC_TRUE) != 0U &&
				  err && (*err & NV0073_DP_ERR_ENABLE_FEC) != 0U;
			if (st == 0U && fec_bad)
				st = 0xffffffffU;
		}
		if (st != 0U || fec_bad)
			break;
		if (!phy || target == 0U)
			break;
		target--;
	}
	if (notified && !kms_dp_notify_lt_send(dev, dpy_id, false))
		notified = false;
	return st;
}

/* Stock dp_connectorimpl.cpp:4611-4613 & dp_evoadapter.cpp:1020-1021: before
 * exiting flush mode on a live head after failed link training, send fake link
 * training (DONOT_TOGGLE_TRANSMISSION) at max link config so RM programs enough
 * SOR hardware to prevent an EVO hang (ctrl0073dp.h:308-312). */
static void kms_dp_fake_train_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
				     u32 bw, u32 lanes,
				     const struct nv_rs_kms_dp_sink *sink,
				     const u8 *caps, u32 caps_len)
{
	u32 fake_data = 0U, fake_err = 0U;
	u32 fake_cmd = 0x00000083U |
		       NV0073_DP_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION;

	(void)kms_dp_ctrl_train(dev, dpy_id, fake_cmd, bw, lanes, sink,
				caps, caps_len, &fake_data, &fake_err);
}

static bool kms_train_dp_link_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
				     u32 sor, u32 head, u32 sor_proto,
				     const struct nv_rs_kms_mode_timings *mode,
				     u64 pclk_hz, bool is_10bpc,
				     bool prev_dsc_enabled,
				     struct nv_rs_dp_dsc_plan *out_plan)
{
	u8 caps[NV0073_DP_GET_CAPS_SIZE_620];
	struct nv_rs_kms_dp_sink sink;
	struct kms_dp_ceiling ceil;
	u32 caps_len = 0U;
	bool caps_ok;
	/* SET_LANE_COUNT_ENABLE | SET_LINK_BW_ENABLE | SET_ENHANCED_FRAMING (0x83). */
	u32 cmd = 0x00000083U;
	u32 max_bw = 0x1eU; /* Allow HBR3 (8.1G) on DP 1.4a GPUs (Ada/Ampere/Turing/Blackwell). */
	u32 eff_max_bw, eff_max_lanes = 4U;
	u32 sink_max_bw = 0U, sink_max_lanes = 0U;
	u32 dp_vers = 0U, uhbr_mask = 0U;
	u64 req_bps, req_mbps, max_uncomp_bps;
	u32 link_bw;
	u32 st;
	bool flush_entered, flush_ok = true, attached = true;
	bool head_live = kms_dp_head_is_live(dev, head);
	bool legacy_fallback, uncomp_exceeded;

	if (out_plan)
		memset(out_plan, 0, sizeof(*out_plan));
	if (!dev || !dev->h_client || dpy_id == 0)
		return false;
	lockdep_assert_held(&dev->commit_lock);

	/* Reusing the display link invalidates any prior disconnect observation. */
	kms_dp_clear_disconnected(dev, dpy_id);

	caps_ok = kms_query_dp_caps_gsp(dev, sor, caps, &caps_len);
	if (caps_ok) {
		u32 cap_rate = 0;

		/* NV0073_CTRL_CMD_DP_GET_CAPS (+0x08) returns maxLinkRate as enum 1..4
		 * (1=RBR 1.62G, 2=HBR 2.7G, 3=HBR2 5.4G, 4=HBR3 8.1G; REA _nv001208kms). */
		memcpy(&cap_rate, caps + 0x08, sizeof(cap_rate));
		memcpy(&dp_vers, caps + 0x0c, sizeof(dp_vers));
		memcpy(&uhbr_mask, caps + 0x10, sizeof(uhbr_mask));
		switch (cap_rate & 0x7U) {
		case 1U:
			max_bw = 0x06U;
			break;
		case 2U:
			max_bw = 0x0aU;
			break;
		case 3U:
			max_bw = 0x14U;
			break;
		case 4U:
			max_bw = 0x1eU;
			break;
		default:
			break;
		}
	}

	/* Cache only. An empty or unreadable slot is the stock fake DPCD
	 * (HBR3 x4), then min'd with this SOR. Never the raw GPU maximum. */
	kms_dp_sink_load(dev, dpy_id, &sink);
	ceil = kms_dp_ceiling(sink.state, sink.bw, sink.lanes, max_bw, 4U);
	sink_max_bw = ceil.bw;
	sink_max_lanes = ceil.lanes;
	eff_max_bw = sink_max_bw;
	eff_max_lanes = sink_max_lanes;
	legacy_fallback = false;

	/* Required stream bitrate (bps) = pclk_hz * (3 * bpc). The 0.6% margin
	 * applies to the sink-or-fake ceiling. allow_rm_nominal_sst below still
	 * accepts a mode that fits the unmargined ceiling when manual mode is off. */
	req_bps = pclk_hz * (is_10bpc ? 30ULL : 24ULL);
	req_mbps = div_u64(req_bps + 999999ULL, 1000000ULL);
	max_uncomp_bps = kms_dp14_uncomp_cap_bps_margin(eff_max_bw, eff_max_lanes);
	uncomp_exceeded = req_bps >= max_uncomp_bps;

	if ((dp_vers & 0x4U) && uhbr_mask != 0U)
		dev->dp_uhbr_capable = true;

	/* UHBR only when the cached sink advertised it. An unreadable sink UHBR
	 * byte is not the GPU mask. */
	{
		u32 sink_uhbr = (sink.state == KMS_DP_SINK_LIVE && sink.uhbr_known) ?
			sink.uhbr_mask : 0U;
		u32 eff_uhbr = uhbr_mask & sink_uhbr;

		if (!dev->dp_manual_enabled && uncomp_exceeded &&
		    (dp_vers & 0x4U) && eff_uhbr != 0U) {
			if (prev_dsc_enabled)
				kms_dp_mark_dsc_cleanup(dev, dpy_id, dpy_id, dpy_id);
			if (((kms_dp_pending_dsc_mask(dev) & dpy_id) == 0U ||
			     kms_dp_teardown_dsc_locked(dev, dpy_id)) &&
			    kms_train_dp2x_uhbr_gsp(dev, dpy_id, sor, head, eff_max_lanes,
						    req_mbps, eff_uhbr)) {
				kms_dp_link_down_clear(dev, dpy_id);
				return true;
			}
		}
	}

	if (uncomp_exceeded) {
		u8 dpcd_60[NV_DPCD14_DSC_CAPS_LEN];
		u8 fec_cap = 0U;
		struct nv_rs_dp_dsc_mode dsc_mode;
		u32 err = 0U, stream_st = 0U, trained_data = 0U;
		bool manual_ok = false, lt_ok = false, fec_ok = false;
		bool sink_dsc_ok = false, stream_ok = false;
		u64 nominal_uncomp_bps =
			kms_dp14_uncomp_cap_mbps(eff_max_bw, eff_max_lanes) * 1000000ULL;
		bool allow_rm_nominal_sst = !dev->dp_manual_enabled &&
					    req_bps <= nominal_uncomp_bps;

		/* NV0073_CTRL_CMD_DP_SET_MANUAL_DISPLAYPORT (0x00731365) irreversibly
		 * disables RM automatic DP stream/watermark programming device-wide.
		 * Without 128b/132b manual MTP programming, refuse latching manual mode
		 * on DP 2.1 UHBR-capable GPUs so a DSC attempt on output A can never
		 * disable RM-managed UHBR on output B. */
		if (!dev->dp_manual_enabled && dev->dp_uhbr_capable) {
			if (allow_rm_nominal_sst) {
				legacy_fallback = true;
				goto try_uncomp_sst;
			}
			pr_warn("nvidia_rs_modeset: refusing device-wide manual DP mode (0x00731365) on DP 2.1 UHBR-capable GPU (dpy=0x%x uhbr_mask=0x%x) to preserve RM-managed UHBR\n",
				dpy_id, uhbr_mask);
			if (out_plan)
				memset(out_plan, 0, sizeof(*out_plan));
			return false;
		}

		if (dev->caps.core_channel_class < 0xc57dU || !caps_ok ||
		    sink_max_bw == 0U || sink_max_lanes == 0U ||
		    !mode || !out_plan || mode->hdisplay == 0 ||
		    mode->vdisplay == 0 || mode->htotal <= mode->hdisplay) {
			if (allow_rm_nominal_sst) {
				legacy_fallback = true;
				goto try_uncomp_sst;
			}
			pr_warn("nvidia_rs_modeset: DSC precheck fail dpy=0x%x class=0x%x caps_ok=%u sink_state=%u sink_bw=0x%x sink_lanes=%u\n",
				dpy_id, dev->caps.core_channel_class, caps_ok ? 1U : 0U,
				sink.state, sink_max_bw, sink_max_lanes);
			return false;
		}

		if (sink.state != KMS_DP_SINK_LIVE || !sink.dsc_ok) {
			if (allow_rm_nominal_sst) {
				legacy_fallback = true;
				goto try_uncomp_sst;
			}
			pr_warn("nvidia_rs_modeset: DSC DPCD not cached dpy=0x%x state=%u\n",
				dpy_id, sink.state);
			return false;
		}
		memcpy(dpcd_60, sink.dsc, sizeof(dpcd_60));
		fec_cap = sink.fec_cap;

		memset(&dsc_mode, 0, sizeof(dsc_mode));
		dsc_mode.pclk_hz = pclk_hz;
		dsc_mode.core_class = dev->caps.core_channel_class;
		dsc_mode.hactive = mode->hdisplay;
		dsc_mode.htotal = mode->htotal;
		dsc_mode.vactive = mode->vdisplay;
		dsc_mode.bpc = is_10bpc ? 10U : 8U;
		dsc_mode.override_bpp_x16 = 0U;
		dsc_mode.sink_fec_cap = fec_cap;
		dsc_mode.dual_mode = 0U;
		dsc_mode.sink_max_link_bw = (u8)sink_max_bw;
		dsc_mode.sink_max_lanes = (u8)sink_max_lanes;

		{
			int plan_rc = nv_rs_modeset_plan_dp_dsc(caps, caps_len, dpcd_60,
								sizeof(dpcd_60), &dsc_mode,
								out_plan);
			if (plan_rc != 0 ||
			    !out_plan->dsc_enabled || out_plan->link_bw > eff_max_bw ||
			    out_plan->lane_count > eff_max_lanes) {
				memset(out_plan, 0, sizeof(*out_plan));
				if (allow_rm_nominal_sst) {
					legacy_fallback = true;
					goto try_uncomp_sst;
				}
				pr_warn("nvidia_rs_modeset: DSC plan fail dpy=0x%x rc=%d en=%u bw=0x%x/0x%x lanes=%u/%u caps_len=%u fec_cap=0x%x dpcd60=%02x,%02x,%02x,%02x,%02x,%02x,%02x,%02x\n",
					dpy_id, plan_rc, out_plan->dsc_enabled,
					out_plan->link_bw, eff_max_bw,
					out_plan->lane_count, eff_max_lanes, caps_len, fec_cap,
					dpcd_60[0], dpcd_60[1], dpcd_60[2], dpcd_60[3],
					dpcd_60[4], dpcd_60[5], dpcd_60[6], dpcd_60[7]);
				return false;
			}
		}

		manual_ok = kms_enable_dp_manual_mode_gsp(dev);
		if (!manual_ok) {
			memset(out_plan, 0, sizeof(*out_plan));
			return kms_fail(false, "dpy 0x%x: RM refused manual DP mode (0x00731365)", dpy_id);
		}

		cmd = 0x00000083U | NV0073_DP_CMD_ENABLE_FEC_TRUE;

		if (!kms_set_sor_flush_mode_gsp(dev, sor, head, true)) {
			memset(out_plan, 0, sizeof(*out_plan));
			return kms_fail(false, "dpy 0x%x: SOR %u flush mode not entered (DSC path)", dpy_id, sor);
		}

		/* NV0073_DP_CMD_ENABLE_FEC_TRUE causes RM to write Sink DPCD 0x00120 FEC_READY
		 * before link training; track it immediately so any abort/rejection clears it. */
		kms_dp_mark_dsc_cleanup(dev, 0U, 0U, dpy_id);
		st = kms_dp_ctrl_train(dev, dpy_id, cmd, out_plan->link_bw,
				       out_plan->lane_count, &sink, caps_ok ? caps : NULL,
				       caps_len, &trained_data, &err);
		lt_ok = (st == 0) && ((err & NV0073_DP_ERR_ENABLE_FEC) == 0U);

		/* Verify actual trained link rate & lane count returned in DP_CTRL params.data
		 * (ctrl0073dp.h:383-394); recompute PPS/watermarks if RM fell back. */
		if (lt_ok) {
			u32 trained_bw, trained_lanes;

			trained_lanes = trained_data & 0x1fU;
			trained_bw = (trained_data >> 8) & 0xffU;
			if ((trained_lanes != 1U && trained_lanes != 2U && trained_lanes != 4U) ||
			    kms_dp14_norm_link_bw((u8)trained_bw) != trained_bw ||
			    trained_bw > eff_max_bw || trained_lanes > eff_max_lanes) {
				lt_ok = false;
			} else if (trained_bw != out_plan->link_bw ||
				   trained_lanes != out_plan->lane_count) {
				dsc_mode.sink_max_link_bw = (u8)trained_bw;
				dsc_mode.sink_max_lanes = (u8)trained_lanes;
				if (nv_rs_modeset_plan_dp_dsc(caps, caps_len, dpcd_60,
							      sizeof(dpcd_60), &dsc_mode,
							      out_plan) != 0 ||
				    !out_plan->dsc_enabled ||
				    out_plan->link_bw != trained_bw ||
				    out_plan->lane_count != trained_lanes) {
					lt_ok = false;
				}
			}
		}

		if (lt_ok) {
			kms_dp_mark_dsc_cleanup(dev, 0U, dpy_id, 0U);
			fec_ok = kms_dp_configure_fec_gsp(dev, dpy_id, true);
		} else if (head_live) {
			kms_dp_fake_train_locked(dev, dpy_id, eff_max_bw, eff_max_lanes,
						 &sink, caps_ok ? caps : NULL, caps_len);
		}

		/* Stock dp_connectorimpl.cpp:6762 -> 4510 -> 4524: exit SOR flush mode after
		 * link training + FEC enable, then enable sink DSC (DPCD 0x00160) and call
		 * DP_CONFIG_STREAM (0x00731362). */
		flush_ok = kms_set_sor_flush_mode_gsp(dev, sor, head, false);

		if (fec_ok && flush_ok) {
			kms_dp_mark_dsc_cleanup(dev, dpy_id, 0U, 0U);
			sink_dsc_ok = kms_dp_set_sink_dsc_enable_gsp(dev, dpy_id, true);
		}
		if (sink_dsc_ok)
			stream_ok = kms_dp_config_stream_sst_gsp(dev, head, sor, sor_proto,
								 out_plan->tu_size,
								 out_plan->watermark,
								 out_plan->hblank_sym,
								 out_plan->vblank_sym,
								 out_plan->dual_mode != 0U,
								 &stream_st);

		if (!(lt_ok && fec_ok && sink_dsc_ok && stream_ok && flush_ok)) {
			pr_warn("nvidia_rs_modeset: DSC link/stream fail dpy=0x%x head=%u sor=%u proto=0x%x lt=%u(st=0x%x err=0x%x) fec=%u flush=%u sink_dsc=%u stream=%u(st=0x%x tu=%u wm=%u hb=%u vb=%u)\n",
				dpy_id, head, sor, sor_proto, lt_ok ? 1U : 0U, st, err,
				fec_ok ? 1U : 0U, flush_ok ? 1U : 0U,
				sink_dsc_ok ? 1U : 0U, stream_ok ? 1U : 0U, stream_st,
				out_plan->tu_size, out_plan->watermark,
				out_plan->hblank_sym, out_plan->vblank_sym);
			kms_dp_teardown_dsc_locked(dev, dpy_id);
			memset(out_plan, 0, sizeof(*out_plan));
			return false;
		}
		pr_info("nvidia_rs_modeset: DP 1.4a DSC head=%u dpy=0x%x %ux%u pclk=%lluHz %ubpc bpp=%u.%04u slices=%u bw=0x%x lanes=%u tu=%u wm=%u hblank=%u vblank=%u\n",
			head, dpy_id, mode->hdisplay, mode->vdisplay,
			(unsigned long long)pclk_hz, is_10bpc ? 10U : 8U,
			out_plan->bpp_x16 >> 4, (out_plan->bpp_x16 & 0xfU) * 625U,
			out_plan->slice_count, out_plan->link_bw, out_plan->lane_count,
			out_plan->tu_size, out_plan->watermark,
			out_plan->hblank_sym, out_plan->vblank_sym);
		kms_dp_link_down_clear(dev, dpy_id);
		return true;
	}

try_uncomp_sst:
	/* Only the firmware display can request a global SST transition. */
#ifdef __KERNEL__
	if (dev->ca_boot_dpy && dev->ca_boot_dpy == dpy_id &&
	    head == dev->ca_boot_head && !dev->dp_manual_enabled &&
	    !prev_dsc_enabled && mode && sink.state == KMS_DP_SINK_LIVE && caps_ok &&
	    !uncomp_exceeded &&
	    (((sink.ext_block ? sink.ext_lanes : sink.base_lanes) & 0x80U) != 0U) &&
	    ca_can_switch_sst(dev)) {
		u32 bw = 0, tu = 0, wm = 0, hb = 0, vb = 0;
		int rc = 0;
		u8 power = 0;

		if (!kms_dp_select_sst_rate(caps, caps_len, true, false,
					    eff_max_bw, eff_max_lanes, mode,
					    pclk_hz, req_bps, is_10bpc,
					    &bw, &tu, &wm, &hb, &vb, &rc)) {
			pr_warn_once("ca-sst: keeping RM link control after preflight rc=%d\n", rc);
			goto rm_sst;
		}
		if (kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD_SET_POWER, &power, 1, false)) {
			u8 pwr_state = power & NV_DPCD_SET_POWER_VAL_MASK;

			if (pwr_state == NV_DPCD_SET_POWER_VAL_D3_PWRDWN ||
			    pwr_state == NV_DPCD_SET_POWER_VAL_D3_AUX_ON) {
				if (!kms_dp_write_power_state_locked(dev, dpy_id, true,
								     sink.wake_timeout_ms, true))
					return false;
				usleep_range(1000, 2000);
			}
		}
		/* Success latches device-wide manual mode until device reset, even
		 * if later training fails and Core bindings are restored. On rejection
		 * DP_CTRL below still has RM-managed stream programming. */
		(void)kms_enable_dp_manual_mode_gsp(dev);
	}
rm_sst:
#endif
	if (prev_dsc_enabled)
		kms_dp_mark_dsc_cleanup(dev, dpy_id, dpy_id, dpy_id);
	if ((kms_dp_pending_dsc_mask(dev) & dpy_id) != 0U &&
	    !kms_dp_teardown_dsc_locked(dev, dpy_id))
		return kms_fail(false, "dpy 0x%x: pending DSC teardown failed", dpy_id);

	/* Once manual DP mode has been latched (e.g. by a prior DSC commit), RM disables
	 * automatic DP watermark programming for the device, so every subsequent SST stream
	 * must validate and submit NV0073_CTRL_CMD_DP_CONFIG_STREAM (0x00731362). When the
	 * lowest bitrate-fitting rate fails watermark/blanking checks (e.g. tight HBlank at
	 * RBR), step up through higher supported rates before rejecting the mode. Uncompressed
	 * sessions without boot takeover keep RM auto-watermarks. */
	{
		u32 tu = 0U, wm = 0U, hb = 0U, vb = 0U;
		u32 trained_data = 0U, dp_err = 0U;
		bool have_wm;
		int last_wm_rc = 0;

		if (dev->dp_manual_enabled && !mode) {
			pr_warn("nvidia_rs_modeset: DP SST missing mode timings in manual mode dpy=0x%x\n",
				dpy_id);
			return false;
		}

		link_bw = 0U;
		if (!kms_dp_select_sst_rate(caps_ok ? caps : NULL, caps_len,
					    dev->dp_manual_enabled, legacy_fallback,
					    eff_max_bw, eff_max_lanes, mode,
					    pclk_hz, req_bps, is_10bpc,
					    &link_bw, &tu, &wm, &hb, &vb,
					    &last_wm_rc)) {
			if (dev->dp_manual_enabled && last_wm_rc != 0)
				pr_warn("nvidia_rs_modeset: DP SST precheck fail dpy=0x%x max_bw=0x%x lanes=%u w=%u htot=%u rc=%d\n",
					dpy_id, eff_max_bw, eff_max_lanes,
					mode->hdisplay, mode->htotal, last_wm_rc);
			return false;
		}
		have_wm = dev->dp_manual_enabled;

		/* NVIDIA DP SST only flushes an attached head. After the
		 * separate firmware detach, there is no active SOR to flush. */
#ifdef __KERNEL__
		if (dev->ca_boot_dpy && (ca_multi || dev->ca_boot_dpy == dpy_id) &&
		    sor < 4U && !dev->heads[head].hw_active &&
		    !dev->heads[head].hw_detach_pending &&
		    !(readl(dev->disp_bar0 + NVDISP_CORE_SOR_SET_CTRL_BASE + sor * 0x20U) & 0xffU))
			attached = false;
#endif
		flush_entered = attached && kms_set_sor_flush_mode_gsp(dev, sor, head, true);
		/* Stock dp_connectorimpl.cpp:6001: never train a live head if flush mode
		 * could not be entered (nor under manual DP mode). */
		if ((dev->dp_manual_enabled || head_live) && attached && !flush_entered)
			return kms_fail(false, "dpy 0x%x: SOR %u flush mode not entered", dpy_id, sor);

		st = kms_dp_ctrl_train(dev, dpy_id, cmd, link_bw, eff_max_lanes, &sink,
				       caps_ok ? caps : NULL, caps_len,
				       &trained_data, &dp_err);

		if (st != 0U && flush_entered && head_live)
			kms_dp_fake_train_locked(dev, dpy_id, eff_max_bw, eff_max_lanes,
						 &sink, caps_ok ? caps : NULL, caps_len);

		if (flush_entered)
			flush_ok = kms_set_sor_flush_mode_gsp(dev, sor, head, false);

		if (st == 0U && flush_ok && dev->dp_manual_enabled) {
			u32 trained_bw, trained_lanes;
			u32 stream_st = 0U;
			int wm_rc = 0;

			trained_lanes = trained_data & 0x1fU;
			trained_bw = (trained_data >> 8) & 0xffU;
			if ((trained_lanes != 1U && trained_lanes != 2U && trained_lanes != 4U) ||
			    kms_dp14_norm_link_bw((u8)trained_bw) != trained_bw) {
				trained_bw = link_bw;
				trained_lanes = eff_max_lanes;
			}
			if (!have_wm || trained_bw != link_bw || trained_lanes != eff_max_lanes) {
				wm_rc = nv_rs_modeset_calc_dp_sst_watermark(caps_ok ? caps : NULL,
									    caps_len, trained_bw,
									    trained_lanes, pclk_hz,
									    mode->hdisplay,
									    mode->htotal,
									    is_10bpc ? 10U : 8U,
									    &tu, &wm, &hb, &vb);
			}
			if (wm_rc != 0 ||
			    !kms_dp_config_stream_sst_gsp(dev, head, sor, sor_proto,
							  tu, wm, hb, vb, false, &stream_st)) {
				pr_warn("nvidia_rs_modeset: DP SST config_stream fail dpy=0x%x head=%u sor=%u bw=0x%x lanes=%u wm_rc=%d st=0x%x tu=%u wm=%u hb=%u vb=%u\n",
					dpy_id, head, sor, trained_bw, trained_lanes,
					wm_rc, stream_st, tu, wm, hb, vb);
				return false;
			}
		}
		if (st != 0U || !flush_ok) {
			/* NV0073_CTRL_DP_CTRL_PARAMS.err: bit 4 CLOCK_RECOVERY, 5
			 * CHANNEL_EQUALIZATION, 11:8 CR_DONE_LANE, 15:12 EQ_DONE_LANE, 29
			 * LINK_STATUS_DISCONNECTED, 30 INVALID_PARAMETER, 31 LINK_TRAINING. */
			return kms_fail(false, "dpy 0x%x: DP_CTRL train bw=0x%x lanes=%u st=0x%x err=0x%x flush=%d",
					dpy_id, link_bw, eff_max_lanes, st, dp_err, flush_ok);
		}
	}
	kms_dp_link_down_clear(dev, dpy_id);
	return true;
}

/* Stock dp_connectorimpl.cpp:3420-3422 powers up the eDP main link on every
 * attach; also wakes any DPMS-powered-down DP/eDP sink to D0 before training
 * when a modeset follows DPMS OFF directly. Returns true if it woke a DPMS-OFF
 * sink (eDP power-up while down or DPCD D0 write). */
static bool kms_dp_prepare_modeset_power_locked(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	bool woke = false;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	if ((READ_ONCE(dev->edp_dpy_mask) & dpy_id) != 0U) {
		bool was_down = kms_dp_link_down_test(dev, dpy_id);

		(void)kms_dp_main_link_ctrl_gsp(dev, dpy_id, true);
		if (was_down)
			woke = true;
	}
	if (kms_dp_wake_if_down_locked(dev, dpy_id, false, true))
		woke = true;
	return woke;
}

static bool kms_train_dp_link_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				  u32 sor, u32 head, u32 sor_proto,
				  const struct nv_rs_kms_mode_timings *mode,
				  u64 pclk_hz, bool is_10bpc,
				  bool prev_dsc_enabled,
				  struct nv_rs_dp_dsc_plan *out_plan)
{
	bool woke, ok;

	mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
	woke = kms_dp_prepare_modeset_power_locked(dev, dpy_id);
	ok = kms_train_dp_link_locked(dev, dpy_id, sor, head, sor_proto, mode, pclk_hz,
				      is_10bpc, prev_dsc_enabled, out_plan);
	if (!ok && woke)
		kms_dp_mark_sleep_restore(dev, dpy_id, false);
	mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
	return ok;
}

static u32 nvdisp_cursor_size_code(u32 w)
{
	if (w <= 32U)
		return 0U; /* 32x32 */
	if (w <= 64U)
		return 1U; /* 64x64 */
	if (w <= 128U)
		return 2U; /* 128x128 */
	return 3U;         /* 256x256 */
}

static bool nvdisp_fourcc_is_10bpc(u32 fourcc)
{
	switch (fourcc) {
	case NV_DRM_FMT_ABGR2101010:
	case NV_DRM_FMT_XBGR2101010:
	case NV_DRM_FMT_ABGR16161616F:
	case NV_DRM_FMT_XBGR16161616F:
		return true;
	default:
		return false;
	}
}

static void kms_dp_refresh_sink_caps_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
					    bool connected, u32 gen);

/* Guards DP_MAIN_LINK_CTRL(POWERDOWN) against powering down an SOR still driving
 * another active display on a different head (stock divergence SD-4854).
 * Caller holds dev->commit_lock. */
static bool kms_dp_sor_shared_with_other_dpy_locked(const struct nv_rs_kms_device *dev,
						    u32 dpy_id)
{
	u32 h, other;

	for (h = 0U; h < dev->num_heads && h < NV_RS_KMS_MAX_HEADS; h++) {
		const struct nv_rs_kms_head_state *hs = &dev->heads[h];

		if (!hs->hw_active || hs->hw_dpy_id != dpy_id ||
		    hs->hw_sor == NVDISP_SOR_NONE)
			continue;
		for (other = 0U; other < dev->num_heads && other < NV_RS_KMS_MAX_HEADS; other++) {
			const struct nv_rs_kms_head_state *oh = &dev->heads[other];

			if (other != h && oh->hw_active &&
			    oh->hw_dpy_id != dpy_id && oh->hw_sor == hs->hw_sor)
				return true;
		}
	}
	return false;
}

static bool kms_dp_head_active_on_dpy(const struct nv_rs_kms_head_state *hs, u32 dpy_id)
{
	return hs->hw_active && !hs->hw_detach_pending &&
	       hs->hw_dpy_id == dpy_id &&
	       hs->hw_sor != NVDISP_SOR_NONE &&
	       (hs->hw_sor_proto == NVDISP_SOR_PROTO_DP_A ||
		hs->hw_sor_proto == NVDISP_SOR_PROTO_DP_B) &&
	       hs->hw_mode.hdisplay != 0U &&
	       hs->hw_mode.pixel_clock_khz != 0U;
}

/* Stock nvDPDeviceSetPowerState -> DeviceImpl::setPanelPowerParams (ogkm-580.178.04
 * nvdp-device.cpp:34, dp_deviceimpl.cpp:1240-1370). Routes DisplayPort/eDP DPMS to
 * DPCD 0x00600 (D0/D3) and NV0073_CTRL_CMD_DP_MAIN_LINK_CTRL instead of
 * SET_MONITOR_POWER (0x00730295), and retrains active heads when waking from D3 or
 * when the link was lost. See stock divergence SD-4854 for error propagation,
 * shared-SOR guard, retry ceiling, and Adaptive-Sync omission.
 * Caller holds dev->commit_lock (lock order: commit_lock -> dp_aux_lock -> conn_probe_lock -> dp_sink_lock). */
static int kms_dp_set_power_state_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, bool on)
{
	struct nv_rs_kms_dp_sink sink;
	bool is_edp, can_dpcd_power, edp_data_ok = false;
	bool has_active_head = false, has_pending_detach_head = false;
	bool panel_power_on = true, bypass_dpcd_off = false, dpcd_was_d0 = true;
	u32 h;
	int rc = 0;

	lockdep_assert_held(&dev->commit_lock);
	if (READ_ONCE(dev->removing))
		return -ENODEV;
	if (kms_dp_sink_index(dpy_id) < 0)
		return -EINVAL;

	for (h = 0U; h < dev->num_heads && h < NV_RS_KMS_MAX_HEADS; h++) {
		if (kms_dp_head_active_on_dpy(&dev->heads[h], dpy_id))
			has_active_head = true;
		else if (dev->heads[h].hw_active && dev->heads[h].hw_detach_pending &&
			 dev->heads[h].hw_dpy_id == dpy_id)
			has_pending_detach_head = true;
	}

	/* Load the cached sink state first so a replugged monitor (sink.connected == 1
	 * refreshed by kms_hotplug_work_fn while dsc_disconnected_mask is still set until
	 * the next probe/modeset) does not falsely early-return 0 without 0x600/retrain.
	 * Stock nvdp-device.cpp:39-41: a truly disconnected display returns 0 immediately
	 * with zero AUX/RM/Core traffic (even if a head is still attached). */
	mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
	kms_dp_sink_load(dev, dpy_id, &sink);
	mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
	if (!sink.connected &&
	    (kms_dp_is_disconnected(dev, dpy_id) ||
	     (!has_active_head && !has_pending_detach_head)))
		return 0;

	if (dev->core_ch_ready)
		(void)kms_wait_core_idle_gsp(dev);

	mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
	kms_dp_sink_load(dev, dpy_id, &sink);
	is_edp = (READ_ONCE(dev->edp_dpy_mask) & dpy_id) != 0U;
	can_dpcd_power = kms_dp_supports_power_state(sink.state, sink.dpcd_rev);

	if (is_edp)
		edp_data_ok = kms_dp_get_edp_data_gsp(dev, dpy_id, &panel_power_on, &dpcd_was_d0);
	else if (can_dpcd_power)
		dpcd_was_d0 = kms_dp_read_power_state_d0_locked(dev, dpy_id);
	else
		/* stock divergence SD-4854: DP 1.0 sinks skip 0x00600 read on ON. */
		dpcd_was_d0 = true;

	if (!on) {
		bool wrote_dpcd = false;

		/* Stock dp_deviceimpl.cpp:1267-1271 & dp_wardatabase.cpp:273,401:
		 * EDID-matched AUO/HP panels bypass DPCD 0x00600 power-off and return
		 * early without powering down the main link. */
		bypass_dpcd_off = sink.edid_war_valid
			? (sink.bypass_dpcd_off != 0U)
			: kms_dp_fetch_edid_war_locked(dev, dpy_id);
		if (bypass_dpcd_off) {
			rc = 0;
			goto out_unlock;
		}

		/* Stock dp_configcaps.cpp:1841-1893: DP 1.0 sinks skip 0x00600 but still
		 * power down the main link below. */
		if (can_dpcd_power) {
			if (!is_edp || (panel_power_on && dpcd_was_d0)) {
				if (!kms_dp_write_power_state_locked(dev, dpy_id, false,
								     sink.wake_timeout_ms, true)) {
					/* stock divergence SD-4854: return -EIO and skip
					 * MAIN_LINK_CTRL(POWERDOWN) so attribute rollback matches HW. */
					rc = -EIO;
					goto out_unlock;
				}
				wrote_dpcd = true;
			}
		}
		if (wrote_dpcd || (is_edp && edp_data_ok && (!panel_power_on || !dpcd_was_d0)))
			kms_dp_link_down_set(dev, dpy_id);
		/* stock divergence SD-4854: guard against blanking another active head on a shared SOR. */
		if (!kms_dp_sor_shared_with_other_dpy_locked(dev, dpy_id)) {
			u32 st = kms_dp_main_link_ctrl_gsp(dev, dpy_id, false);

			if (st == 0U) {
				kms_dp_link_down_set(dev, dpy_id);
			} else {
				pr_warn("nvidia_rs_modeset: DP_MAIN_LINK_CTRL dpy 0x%x powerdown: st=0x%x\n",
					dpy_id, st);
				if (!wrote_dpcd && (!can_dpcd_power || (is_edp && !edp_data_ok))) {
					/* stock divergence SD-4854: propagate MAIN_LINK_CTRL(POWERDOWN)
					 * failure as -EIO when 0x00600 was not written and GET_EDP_DATA
					 * did not confirm the panel was already off or in D3. */
					rc = -EIO;
				}
			}
		}
	} else {
		if (is_edp && !panel_power_on) {
			u32 st = kms_dp_main_link_ctrl_gsp(dev, dpy_id, true);

			if (st != 0U) {
				pr_warn("nvidia_rs_modeset: DP_MAIN_LINK_CTRL dpy 0x%x powerup: st=0x%x\n",
					dpy_id, st);
				/* stock divergence SD-4854: propagate eDP power-up failure as -EIO. */
				rc = -EIO;
				goto out_unlock;
			}
		}
		if (can_dpcd_power &&
		    !kms_dp_write_power_state_locked(dev, dpy_id, true,
						     sink.wake_timeout_ms, true)) {
			/* stock divergence SD-4854: propagate D0 wake failure as -EIO. */
			rc = -EIO;
			goto out_unlock;
		}
		/* If cached capabilities fell back to fake while asleep or on an earlier
		 * transient probe error, refresh them now that the sink is awake in D0
		 * so DSC/UHBR/wake-timeout data are present before link training. */
		if (sink.state != KMS_DP_SINK_LIVE) {
			u32 gen = kms_dp_sink_begin_obs(dev, dpy_id);

			kms_dp_refresh_sink_caps_locked(dev, dpy_id, true, gen);
			kms_dp_sink_load(dev, dpy_id, &sink);
		}
		/* A head whose earlier DSC wake failed or changed plan still has its sink
		 * DSC decoder torn down until a full modeset recovers it; keep returning
		 * -EIO with dp_link_down_mask armed instead of falsely reporting ON. */
		if (has_pending_detach_head) {
			kms_dp_link_down_set(dev, dpy_id);
			rc = -EIO;
			goto out_unlock;
		}
		/* Stock dp_deviceimpl.cpp:1338-1365: when waking a sleeping sink, an
		 * eDP panel that was off, a link powered down by DPMS, or any link
		 * reported lost by RM/DPCD lane status while an active DP head drives
		 * it, retrain the DP link in place. */
		if (has_active_head &&
		    (!dpcd_was_d0 || (is_edp && !panel_power_on) ||
		     kms_dp_link_down_test(dev, dpy_id) ||
		     kms_dp_link_is_lost_locked(dev, dpy_id))) {
			/* Latch the retrain obligation before attempting link training so
			 * an externally sleeping sink whose D0 write succeeds still retrains
			 * on the next ON request if retraining fails here. */
			kms_dp_link_down_set(dev, dpy_id);
			for (h = 0U; h < dev->num_heads && h < NV_RS_KMS_MAX_HEADS; h++) {
				struct nv_rs_kms_head_state *hs = &dev->heads[h];
				u64 pclk_hz;
				bool is_10bpc;

				if (!kms_dp_head_active_on_dpy(hs, dpy_id))
					continue;
				pclk_hz = (u64)hs->hw_mode.pixel_clock_khz * 1000ULL;
				is_10bpc = hs->hw_10bpc;
				if (!kms_train_dp_link_locked(dev, dpy_id, hs->hw_sor, h,
							      hs->hw_sor_proto, &hs->hw_mode,
							      pclk_hz, is_10bpc,
							      hs->hw_dsc_enabled,
							      &hs->pending_dsc_plan)) {
					pr_warn("nvidia_rs_modeset: DPMS wake link retrain failed dpy=0x%x head=%u\n",
						dpy_id, h);
					if (hs->hw_dsc_enabled) {
						kms_dp_teardown_dsc_locked(dev, dpy_id);
						hs->hw_detach_pending = true;
					}
					kms_dp_link_down_set(dev, dpy_id);
					rc = -EIO;
					break;
				}
				if ((hs->pending_dsc_plan.dsc_enabled != 0U) != hs->hw_dsc_enabled ||
				    (hs->hw_dsc_enabled &&
				     memcmp(&hs->pending_dsc_plan, &hs->hw_dsc_plan,
					    sizeof(hs->hw_dsc_plan)) != 0)) {
					pr_warn("nvidia_rs_modeset: DPMS wake DSC plan changed dpy=0x%x head=%u; forcing full modeset\n",
						dpy_id, h);
					if (hs->hw_dsc_enabled ||
					    hs->pending_dsc_plan.dsc_enabled != 0U)
						kms_dp_teardown_dsc_locked(dev, dpy_id);
					hs->hw_detach_pending = true;
					kms_dp_link_down_set(dev, dpy_id);
					rc = -EIO;
					break;
				}
			}
		}
		if (rc == 0)
			kms_dp_link_down_clear(dev, dpy_id);
	}

out_unlock:
	mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
	return rc;
}

/* Stock nvRmSetDpmsEvo (ogkm-580.178.04 nvkms-rm.c:2333): routes DP/eDP displays to
 * DPLib DPCD 0x00600 D0/D3 + DP_MAIN_LINK_CTRL and non-DP displays to
 * NV0073_CTRL_CMD_SPECIFIC_SET_MONITOR_POWER (0x00730295, 20 bytes). A modeset never
 * sends 0x00730295: RM refuses ON before the Core update, so an OFF at detach would
 * leave the SOR dark. Caller holds dev->commit_lock. */
static int kms_set_monitor_power_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, bool on)
{
	u8 params[20];
	u32 pwr = on ? 1U : 0U;
	u32 st;

	if (!dev || !dev->h_client || dpy_id == 0 || READ_ONCE(dev->removing))
		return -ENODEV;
	lockdep_assert_held(&dev->commit_lock);
	if (READ_ONCE(dev->dp_dpy_mask) & dpy_id)
		return kms_dp_set_power_state_gsp(dev, dpy_id, on);
	memset(params, 0, sizeof(params));
	memcpy(params + 4, &dpy_id, sizeof(dpy_id));
	memcpy(params + 8, &pwr, sizeof(pwr));
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_SPECIFIC_SET_MONITOR_POWER, params, sizeof(params));
	if (st != 0)
		pr_warn("nvidia_rs_modeset: SET_MONITOR_POWER dpy 0x%x %s: st=0x%x\n",
			dpy_id, on ? "on" : "off", st);
	return st == 0 ? 0 : -EIO;
}

/* Map the nine single-plane RGB formats advertised by nvidia_rs_drm onto
 * NVC37E..NVCC7E SET_PARAMS.FORMAT codes; YUV and 1555 formats are not yet
 * implemented and return 0 so callers reject them cleanly (stock divergence SD-4866). */
static u32 nvdisp_fourcc_to_hw_fmt(u32 win_class, u32 fourcc)
{
	switch (fourcc) {
	case NV_DRM_FMT_RGB565:
		return 0xe8U;
	case NV_DRM_FMT_ARGB8888:
		return 0xcfU;
	case NV_DRM_FMT_XRGB8888:
		return 0xe6U;
	case NV_DRM_FMT_ABGR8888:
		return 0xd5U;
	case NV_DRM_FMT_XBGR8888:
		return 0xf9U;
	case NV_DRM_FMT_ABGR2101010:
		return 0xd1U;
	case NV_DRM_FMT_XBGR2101010:
		return (win_class == 0xc37eU) ? 0x22U : 0xd1U;
	case NV_DRM_FMT_ABGR16161616F:
	case NV_DRM_FMT_XBGR16161616F:
		return 0xcaU;
	default:
		return 0U;
	}
}

static u32 nvdisp_cursor_ctrl_disabled(const struct nv_rs_kms_device *dev)
{
	/* C57D+ (Turing) and C67D/C77D+ still validate FORMAT with ENABLE clear: the
	 * class rejects the cursor method outright when it is sent as 0. */
	return dev->caps.core_channel_class >= 0xc57dU ? 0xcfU : 0U;
}

static void kms_hw_push_cursor_core(struct nv_rs_kms_device *dev, u32 hbase,
				    const struct nv_rs_kms_head_commit *commit)
{
	bool cur_valid = false;

	if (commit->cursor_mem && commit->cursor_w > 0) {
		u32 sz_code = nvdisp_cursor_size_code(commit->cursor_w);
		/* ENABLE=1 (bit 31) | SIZE (sz_code << 8, bits 9:8) | FORMAT=A8R8G8B8 (0xcf, bits 7:0). */
		u32 cur_ctrl_val = 0x800000cfU | ((sz_code & 0x3U) << 8);

		if (nvdisp_core_is_c9_plus(dev)) {
			/* Blackwell C9/CA: only enable HW cursor when backed by a real VRAM
			 * offset (never program VRAM address 0x0 for non-vidmem buffers). */
			if (commit->cursor_mem->is_vidmem && commit->cursor_mem->vram_offset != 0ULL) {
				u64 caddr = commit->cursor_mem->vram_offset;
				u32 clo = ((u32)(caddr & ~0xfULL)) | 0x5U; /* VIDMEM | VALID */

				nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
						hbase + NVDISP_HEAD_SET_CUR_ADDR_HI,
						(u32)(caddr >> 32));
				nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
						hbase + NVDISP_HEAD_SET_CUR_ADDR_LO, clo);
				cur_valid = true;
			}
		} else if (commit->cursor_mem->rm_ctxdma_handle != 0) {
			u32 hctx = commit->cursor_mem->rm_ctxdma_handle;

			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_CTX_CURSOR0, hctx);
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_CTX_CURSOR1, hctx);
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_OFF_CURSOR0, 0U);
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_OFF_CURSOR1, 0U);
			cur_valid = true;
		}
		if (cur_valid) {
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_STORAGE_CURSOR, 0U);
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_CTRL_CURSOR, cur_ctrl_val);
			/* Premultiplied alpha cursor blend (EvoSetCursorImageC3):
			 * K1=255 | CURSOR_COLOR_FACTOR=K1 (2<<8) |
			 * VIEWPORT_COLOR_FACTOR=NEG_K1_TIMES_SRC (7<<12) | MODE=BLEND (0). */
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_CTRL_CURSOR_COMP, 0x000072ffU);
		}
	}
	if (!cur_valid) {
		if (!nvdisp_core_is_c9_plus(dev)) {
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_CTX_CURSOR0, 0U);
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_CTX_CURSOR1, 0U);
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_OFF_CURSOR0, 0U);
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_OFF_CURSOR1, 0U);
		}
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_CTRL_CURSOR,
				nvdisp_cursor_ctrl_disabled(dev));
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_CTRL_CURSOR_COMP, 0x000072ffU);
	}
}

/* Emits EVO3/EVO4 Core channel per-head DSC methods matching EvoSetDscParamsC5
 * (nvkms-evo3.c:7312-7398) and EvoSetDscParamsC9 (nvkms-evo4.c:1450-1535).
 * Guarded by core_channel_class >= 0xc57d so Volta (C37D) never receives DSC methods.
 * Enabled emits 35 push1 calls (280 bytes); disabled emits 2 push1 calls (16 bytes). */
static void kms_hw_push_dsc_core(struct nv_rs_kms_device *dev, u32 hbase,
				 const struct nv_rs_dp_dsc_plan *plan)
{
	u32 i;

	if (dev->caps.core_channel_class < 0xc57dU)
		return;

	if (plan && plan->dsc_enabled) {
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_DSC_CONTROL,
				plan->dsc_ctrl_val);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_DSC_PPS_CTRL,
				plan->dsc_pps_ctrl_val);
		for (i = 0; i < NVDISP_HEAD_DSC_PPS_DWORDS; i++) {
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_DSC_PPS_DATA0 + i * 4U,
					plan->pps[i]);
		}
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_DSC_PPS_HEAD,
				plan->dsc_pps_head_val);
	} else {
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_DSC_CONTROL, 0U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_DSC_PPS_CTRL, 0U);
	}
}

static bool kms_head_needs_quiesce(const struct nv_rs_kms_head_state *hs)
{
	return hs->hw_dsc_enabled || hs->hw_detach_pending;
}

/* The GOP can leave a core-to-window interlock set. Our independent
 * updates have no matching interlocked window update (NVCA7D 0x218/21c).
 * Clear both fields before the first detach and the following modeset. */
static void ca_independent_core_update(struct nv_rs_kms_device *dev, u32 head)
{
#ifdef __KERNEL__
	if (dev->ca_boot_dpy && (head == dev->ca_boot_head || ca_multi)) {
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put, 0x218U, 0U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put, 0x21cU, 0U);
	}
#else
	(void)dev;
	(void)head;
#endif
}

/* The boot head of the opt-in takeover (ca_sst) before the takeover: its window shows the firmware's surface. Not a head
 * this driver has set a mode on (hw_mode stays after a failed link training) or turned off (hw_win_off). */
static bool ca_firmware_head(const struct nv_rs_kms_device *dev, u32 head)
{
	const struct nv_rs_kms_head_state *hs = &dev->heads[head];

	return dev->ca_boot_dpy && head == dev->ca_boot_head && !dev->dp_manual_enabled &&
	       !hs->hw_active && !hs->hw_mode.hdisplay && !hs->hw_win_off;
}

/* Submits Core channel head detach (window detach, cursor off, CRC off, DISPLAY_ID0=0,
 * CORE_UPDATE) and waits until the update has latched, as stock's heads-off update does (nvEvoUpdateAndKickOff with
 * sync, 620.85.02 nvkms-evo.c), so scanout is confirmed quiesced before the caller touches DP sink DSC / GPU FEC link
 * controls or frees the display channels. -EBUSY may be tried again at once; -ETIMEDOUT has already waited 3 s.
 * `audio_returns`: the mode set that follows turns this head's audio on again, so the sound device stays present
 * (NV_ELD_PRE_MODESET in stock's nvHdmiDpEnableDisableAudio). */
static int kms_hw_detach_head_core(struct nv_rs_kms_device *dev, u32 head, bool audio_returns)
{
	u32 hbase, win = head;
	void __iomem *core_ctrl;
	struct nv_rs_kms_head_state *hs;
	bool firmware_head;

	if (!dev || head >= NV_RS_KMS_MAX_HEADS || !dev->hw_channels_ready ||
	    !dev->disp_bar0 || !dev->core_pb.cpu_va)
		return -EBUSY;

	hbase = nvdisp_head_base(dev, head);
	core_ctrl = dev->disp_bar0;
	hs = &dev->heads[head];

	/* ca_restore_boot() can give the firmware's window its owner back, but not its surface. The window goes off before
	 * the core is asked for room: DRM frees the old framebuffer after a refused commit too. */
	firmware_head = ca_firmware_head(dev, head);
	if (!firmware_head)
		kms_hw_detach_window(dev, head);

	if (!nvdisp_pb_make_room(core_ctrl, &dev->core_pb, &dev->core_put, 80U + KMS_CORE_SYNC_BYTES))
		return -EBUSY;
	/* Tear down head audio only after confirming Core ring space for detach. */
	kms_audio_disable_head(dev, hs, audio_returns);
	/* Detach the SOR as well: nouveau does it in
	 * nv50_sor_atomic_disable() -> nv_encoder->update(..., NULL, ...)
	 * -> SOR_SET_CONTROL = 0.  Leaving the SOR enabled keeps the output
	 * clocking after the driver is gone, and a freshly booted GSP-RM then
	 * fails to allocate the display core push buffer with NV_ERR_TIMEOUT
	 * (0x65) when the next driver loads.  Only a head that was assigned a
	 * display owns an SOR: an unassigned one still has hw_sor == 0 from its
	 * initial state, and writing SOR[0] there would detach whatever head
	 * currently drives it.  hw_dpy_id survives a timed-out disable, so a
	 * retry still detaches the SOR it was left owning, unless RM has given
	 * that SOR to another head since (580.178.04 nvkms-evo.c:5614). */
	if (hs->hw_dpy_id != 0 && hs->hw_sor != NVDISP_SOR_NONE)
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				NVDISP_CORE_SOR_SET_CTRL_BASE + hs->hw_sor * 0x20U, 0U);
	if (firmware_head)
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				NVDISP_CORE_WIN_SET_CTRL_BASE + win * 0x80U, 0x0fU);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
			hbase + NVDISP_HEAD_SET_CTRL_CURSOR,
			nvdisp_cursor_ctrl_disabled(dev));
	if (hs->crc_notifier_ready) {
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_CRC_CONTROL, 0U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_CONTEXT_DMA_CRC, 0U);
	}
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
			hbase + NVDISP_HEAD_SET_DISPLAY_ID0, 0U);
	ca_independent_core_update(dev, head);
	/* An empty push buffer only means that the engine took the methods. With the head still on, GSP-RM stalls when it
	 * frees the window channel. hw_channels_ready means that there is a notifier.
	 * stock divergence SD-57: a lost notification is an error here; stock logs it and goes on. */
	return kms_core_update_sync(dev, jiffies + msecs_to_jiffies(3000U)) ? 0 : -ETIMEDOUT;
}

static bool kms_dp_dpy_owned_by_other_head(const struct nv_rs_kms_device *dev,
					   const struct nv_rs_kms_head_state *hs,
					   u32 dpy_id)
{
	u32 h;

	for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++) {
		const struct nv_rs_kms_head_state *oh = &dev->heads[h];

		if (oh != hs && (oh->hw_active || oh->hw_detach_pending) &&
		    oh->hw_dpy_id == dpy_id)
			return true;
	}
	return false;
}

static bool kms_dp_drain_head_pending_mask(struct nv_rs_kms_device *dev,
					   struct nv_rs_kms_head_state *hs,
					   u32 skip_dpy_mask)
{
	u32 pending = hs->hw_pending_cleanup_dpy_mask & ~skip_dpy_mask;
	bool all_ok = true;
	u32 bit;

	for (bit = 0; bit < 32 && pending != 0U; bit++) {
		u32 dpy = 1U << bit;

		if (!(pending & dpy))
			continue;
		pending &= ~dpy;
		if (kms_dp_dpy_owned_by_other_head(dev, hs, dpy)) {
			kms_dp_update_head_cleanup(hs, 0U, dpy);
		} else if ((kms_dp_pending_dsc_mask(dev) & dpy) == 0U ||
			   kms_dp_teardown_dsc_gsp(dev, dpy)) {
			kms_dp_update_head_cleanup(hs, 0U, dpy);
		} else {
			all_ok = false;
		}
	}
	return all_ok;
}

static void kms_dp_record_rollback_cleanup(struct nv_rs_kms_device *dev,
					   struct nv_rs_kms_head_state *hs,
					   u32 dpy_id)
{
	if (kms_dp_dpy_owned_by_other_head(dev, hs, dpy_id)) {
		kms_dp_update_head_cleanup(hs, 0U, dpy_id);
		return;
	}
	if ((kms_dp_pending_dsc_mask(dev) & dpy_id) != 0U) {
		if (!kms_dp_teardown_dsc_gsp(dev, dpy_id))
			kms_dp_update_head_cleanup(hs, dpy_id, 0U);
		else
			kms_dp_update_head_cleanup(hs, 0U, dpy_id);
	} else {
		kms_dp_update_head_cleanup(hs, 0U, dpy_id);
	}
}

static bool kms_audio_returns(const struct nv_rs_kms_head_state *hs, u32 dpy_id, bool eligible)
{
	return eligible && (hs->hw_audio_active ? hs->hw_audio_dpy_id : hs->hw_audio_cleanup_dpy_id) == dpy_id;
}

/* Turns off `head` and any other head still referencing `new_dpy_id`, if it is on or its
 * prior detach is unconfirmed, before SOR/DP link controls
 * or sink DSC/FEC state are mutated. Returns 0 once safe to proceed. */
static int kms_hw_quiesce_heads_for_enable(struct nv_rs_kms_device *dev,
					   u32 head, u32 new_dpy_id, bool audio_returns)
{
	u32 h;

	for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++) {
		struct nv_rs_kms_head_state *oh = &dev->heads[h];

		if (h != head && oh->hw_dpy_id != new_dpy_id)
			continue;
		/* GSP-RM refuses to train the link of a head that is on (0xffff). Stock turns a DisplayPort head off in an
		 * update of its own first (IsProposedModeSetStateOneApiHeadIncompatible, 620.85.02 nvkms-modeset.c).
		 * stock divergence SD-2334: here this goes for every output. */
		if (oh->hw_active || kms_head_needs_quiesce(oh)) {
			int rc = kms_hw_detach_head_core(dev, h, kms_audio_returns(oh, new_dpy_id, audio_returns));

			if (rc) {
				oh->hw_detach_pending = true;
				if (oh->hw_dsc_enabled && oh->hw_dpy_id != 0)
					kms_dp_mark_dsc_cleanup(dev, oh->hw_dpy_id,
								oh->hw_dpy_id,
								oh->hw_dpy_id);
				return rc;
			}
			oh->hw_active = false;
			oh->hw_detach_pending = false;
			if (oh->hw_dsc_enabled && oh->hw_dpy_id != 0) {
				kms_dp_mark_dsc_cleanup(dev, oh->hw_dpy_id,
							oh->hw_dpy_id,
							oh->hw_dpy_id);
				if (h != head)
					oh->hw_disable_cleanup_pending = true;
			}
			oh->hw_dsc_enabled = false;
			memset(&oh->hw_dsc_plan, 0, sizeof(oh->hw_dsc_plan));
		}
		/* Preserve oh->hw_disable_cleanup_pending and oh->hw_dpy_id on h != head
		 * until the enabling head completes link cleanup or takes Core ownership. */
	}
	return 0;
}

/* Reads sink DP 2.0/2.1 128b/132b UHBR capability (DPCD 0x02206/0x00006 bit 1 +
 * 0x02215 bits [2:0]) and maps it to NV0073_CTRL_CMD_DP_GET_CAPS::uhbr_mask
 * layout (bit 0 = UHBR10, bit 1 = UHBR13.5, bit 2 = UHBR20).
 * Returns 0 with `*out_mask` populated when DPCD reads succeeded (including a
 * confirmed zero mask for non-UHBR sinks), or -EIO when AUX reads failed. */
static int kms_dp_read_rx_uhbr_mask_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
					u32 *out_mask)
{
	u8 coding_cap = 0U, rates = 0U;
	u32 mask = 0U;
	bool coding_ok;

	if (!out_mask)
		return -EINVAL;
	*out_mask = 0U;

	coding_ok = kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD20_MAIN_LINK_CODING_CAP,
					    &coding_cap, 1U, false);
	if (!coding_ok || coding_cap == 0U) {
		u8 base_cap = 0U;

		coding_ok = kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD_MAIN_LINK_CODING_CAP,
						    &base_cap, 1U, false);
		if (coding_ok)
			coding_cap = base_cap;
	}
	if (!coding_ok)
		return -EIO;
	if ((coding_cap & 0x02U) == 0U)
		return 0;
	if (!kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD20_128B_132B_LINK_RATES,
				     &rates, 1U, false))
		return -EIO;
	if (rates & 0x01U)
		mask |= 0x1U; /* UHBR10 */
	if (rates & 0x04U)
		mask |= 0x2U; /* UHBR13.5 */
	if (rates & 0x02U)
		mask |= 0x4U; /* UHBR20 */
	*out_mask = mask;
	return 0;
}

/* An explicit wire format policy must agree at validation and submission.
 * The framebuffer format and the link depth are independent. */
static bool ca_use_rgb8(const struct nv_rs_kms_device *dev, u32 dpy, u32 type)
{
	if (!dev->ca_boot_dpy || !ca_rgb8)
		return false;
	if (dpy == dev->ca_boot_dpy)
		return type == NV_RS_KMS_CONN_DP;
	return ca_multi && (type == NV_RS_KMS_CONN_DP || type == NV_RS_KMS_CONN_HDMI);
}

/* CA7D has four tiles. Keep the firmware pair reserved and select a free
 * tile from the other two, taking both head and window ownership into account.
 * Never base this choice on connector order or a display ID. */
static int ca_secondary_tile(void __iomem *bar, u32 head, u32 win)
{
	u32 j, used = 0;

	for (j = 0; j < 4U; j++)
		if (j != head)
			used |= readl(bar + NVDISP_CORE_HEAD_BASE + j * 0x800U + 0x60U);
	for (j = 0; j < 8U; j++)
		if (j != win)
			used |= readl(bar + NVDISP_CORE_WIN_SET_CTRL_BASE + j * 0x80U + 0x14U);
	if (!(used & BIT(2)))
		return 2;
	if (!(used & BIT(3)))
		return 3;
	return -EBUSY;
}

/* Only the hardware commit requires a running boot head. Atomic
 * validation checks the proposed state, including simultaneous enables.
 * After boot-DP reconnect, existing side scanout may continue, but the next
 * modeset must enable the boot output too or disable all heads. */
static int ca_check_route(const struct nv_rs_kms_device *dev, u32 dpy, u32 head)
{
	u32 primary = dev->ca_boot_head;
	u32 mask;

	if (!ca_multi || !dev->ca_boot_dpy || kms_dp_is_disconnected(dev, dev->ca_boot_dpy))
		return 0;
	mask = ca_possible_heads(dev, dpy, dev->ca_boot_dpy, BIT(dev->num_heads) - 1U);
	if (head >= NV_RS_KMS_MAX_HEADS || !(mask & BIT(head)))
		return -EINVAL;
	if (dpy == dev->ca_boot_dpy)
		return 0;
	if (!dev->heads[primary].hw_active || dev->heads[primary].hw_detach_pending ||
	    dev->heads[primary].hw_dpy_id != dev->ca_boot_dpy)
		return -EINVAL;
	return 0;
}

/* The boot binding is immutable. Sample disconnect state once per
 * transaction so the allowed heads and dependency cannot disagree. */
void nv_rs_kms_boot_route(struct nv_rs_kms_device *dev, u32 *head,
			  u32 *dpy, u32 *side_mask)
{
	*head = 0;
	*dpy = 0;
	*side_mask = 0;
	if (!dev || !ca_multi || !dev->ca_boot_dpy)
		return;
	*head = dev->ca_boot_head;
	if (kms_dp_is_disconnected(dev, dev->ca_boot_dpy))
		return;
	*dpy = dev->ca_boot_dpy;
	*side_mask = ca_possible_heads(dev, 0, *dpy, BIT(dev->num_heads) - 1U) &
		     ~BIT(*head);
}
EXPORT_SYMBOL(nv_rs_kms_boot_route);

struct ca_boot_state {
	u32 sor, window, display, cursor;
};

/* Best effort only. Restoring the old Core bindings cannot undo a lost
 * physical link. Keep the binding pending for detach on the next attempt.
 */
static void ca_restore_boot(struct nv_rs_kms_device *dev, u32 head,
			    const struct ca_boot_state *boot)
{
	u32 hbase = NVDISP_CORE_HEAD_BASE + head * 0x800U;
	u32 sor = NVDISP_CORE_SOR_SET_CTRL_BASE + dev->ca_boot_sor * 0x20U;

	dev->heads[head].hw_detach_pending = true;
	if (!nvdisp_pb_make_room(dev->disp_bar0, &dev->core_pb, &dev->core_put, 64U))
		return;
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, sor, boot->sor);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
			NVDISP_CORE_WIN_SET_CTRL_BASE + head * 0x80U, boot->window);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
			hbase + NVDISP_HEAD_SET_CTRL_CURSOR, boot->cursor);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
			hbase + NVDISP_HEAD_SET_DISPLAY_ID0, boot->display);
	ca_independent_core_update(dev, head);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_UPDATE, 0U);
	nvdisp_pb_kickoff(dev->disp_bar0, dev->core_put);
	if (!nvdisp_pb_wait_idle(dev->disp_bar0, dev->core_put))
		pr_warn_ratelimited("nvidia_rs_modeset: firmware head %u restore timed out\n", head);
}

/* Loads the previous live sink slot when the display is currently asleep in DPMS D3
 * (dp_link_down_mask set) and no hotplug unplug IRQ has hit this displayId since that
 * slot was sampled, so probe/hotplug AUX failures during sleep do not overwrite cached
 * receiver capabilities with fake defaults without merging stale caps across a monitor
 * swap or invalidating unrelated sleeping displays (stock divergence SD-22). */
static bool kms_dp_load_asleep_live_sink(struct nv_rs_kms_device *dev, u32 dpy_id,
					 struct nv_rs_kms_dp_sink *out)
{
	int idx = kms_dp_sink_index(dpy_id);

	if (!dev || idx < 0 || !kms_dp_link_down_test(dev, dpy_id))
		return false;
	kms_dp_sink_load(dev, dpy_id, out);
	return out->state == KMS_DP_SINK_LIVE &&
	       out->unplug_seq == (u32)atomic_read(&dev->dp_unplug_seq[idx]);
}

static bool kms_dp_keep_live_caps_while_asleep(struct nv_rs_kms_device *dev,
					       u32 dpy_id, u32 gen)
{
	struct nv_rs_kms_dp_sink prev;

	if (!kms_dp_load_asleep_live_sink(dev, dpy_id, &prev))
		return false;
	prev.connected = 1U;
	return kms_dp_sink_store_checked(dev, dpy_id, &prev, gen, true, prev.unplug_seq);
}

/* Verifies that a connected sink's EDID identity (ManufID, ProductID, Serial: bytes
 * 8..15) does not conflict with a sleeping sink slot when the 16-byte primary DPCD
 * block matched. Populates the candidate slot's EDID fields when readable without
 * mutating dev->dp_sink directly (preserving generation-check safety). If EDID is
 * unreadable while the same monitor sleeps in D3, returns true so sleeping caps stay
 * intact. Caller holds kms_dp_aux_mutex(dev, dpy_id). */
static bool kms_dp_edid_identity_matches_locked(struct nv_rs_kms_device *dev,
						u32 dpy_id,
						const struct nv_rs_kms_dp_sink *prev,
						struct nv_rs_kms_dp_sink *slot)
{
	u8 hdr[16];

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	if (!prev->edid_id_valid || !dev->rm_disp_ready || !dev->has_physical_connectors)
		return true;
	if (kms_fetch_edid_rm_locked(dev, dpy_id, NULL, NV_RS_KMS_EDID_MAX_BYTES,
				     sizeof(hdr), NULL, hdr, false) != 0)
		return true;
	kms_dp_sink_apply_edid(slot, hdr, sizeof(hdr));
	return slot->edid_id_valid &&
	       memcmp(slot->edid_id, prev->edid_id, sizeof(slot->edid_id)) == 0;
}

/* Probe and hotplug. Reads 0x000e, then the 16-byte block at 0x2200 when bit 7
 * is set and at 0x0000 otherwise (parseAndReadCaps). Diagnostic rate/lane bytes
 * come from that same block; the unused side is not read on this path.
 * A failure of either read installs populateFakeDpcd's HBR3 x4 and drops a
 * previous sink, except while dp_link_down_mask is set (DPMS D3 sleep) with an
 * unchanged unplug sequence, where a previously live sink slot and its optional
 * 0x02211/DSC/FEC/UHBR/EDID-WAR fields are preserved across failed probes only
 * when the sink identity (16-byte primary DPCD block + readable EDID bytes 8..15)
 * matches so replacement monitors never inherit stale caps. DSC, FEC, UHBR and
 * LTTPR land in the same slot, so atomic_check and training do not read
 * capabilities again; a failed read of one of those keeps the slot live. A failed
 * LTTPR read leaves the DPCD count at 0. A failed DFP_GET_INFO leaves the RM count
 * unknown, so training will not set TRAIN_PHY_REPEATER. A store whose generation
 * is older than the latest connection observation is dropped.
 * stock divergence SD-22: notifyHPD(true) now retries primary DPCD reads up to
 * 3 times (4 total attempts, matching stock dp_configcaps.cpp faultyRetries=3),
 * while notifyHPD(false) still stores fake DPCD without probing REV. */
static void kms_dp_refresh_sink_caps_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
					    bool connected, u32 gen)
{
	struct nv_rs_kms_dp_sink slot, prev;
	bool keep_asleep = false;
	int idx = kms_dp_sink_index(dpy_id);
	u32 unplug_seq, attempt;
	u8 aux_rd = 0U, block[16];
	u8 lttpr[3];
	bool aux_rd_ok = false, base_ok = false, ext_ok = false, block_ok = false, ext_block = false;
	u32 bw, lanes;

	kms_dp_sink_make_fake(&slot);
	if (!dev || !dev->h_client || idx < 0 || !connected) {
		kms_dp_sink_store(dev, dpy_id, &slot, gen);
		return;
	}
	unplug_seq = (u32)atomic_read(&dev->dp_unplug_seq[idx]);
	slot.connected = 1U;

	/* Stock DPCDHALImpl::notifyHPD(true) (580/620 dp_configcaps.cpp): initial
	 * parseAndReadCaps() plus up to 3 retries while dpcdOffline so eDP/LG panels
	 * whose AUX link settles slowly after HPD are not demoted to fake DPCD. */
	for (attempt = 0U; attempt < 4U; attempt++) {
		aux_rd = 0U;
		ext_block = false;
		base_ok = false;
		ext_ok = false;
		block_ok = false;
		memset(block, 0, sizeof(block));
		aux_rd_ok = kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD14_TRAINING_AUX_RD_INTERVAL,
						    &aux_rd, 1U, false);
		if (aux_rd_ok) {
			ext_block = kms_dp_ext_block_present(aux_rd);
			block_ok = kms_dp_aux_transfer_gsp(dev, dpy_id,
							   ext_block ? NV_DPCD14_EXTENDED_REV : NV_DPCD_REV,
							   block, sizeof(block), false);
			if (block_ok)
				break;
		}
		if (kms_dp_keep_live_caps_while_asleep(dev, dpy_id, gen))
			return;
	}
	if (!aux_rd_ok) {
		kms_dp_log_caps(dpy_id, 0U, false, 0U, 0U, false, 0U, 0U, false,
				KMS_DP_FAKE_LINK_BW, KMS_DP_FAKE_LANES, false);
		kms_dp_sink_store(dev, dpy_id, &slot, gen);
		return;
	}
	slot.aux_rd = aux_rd;
	slot.ext_block = ext_block ? 1U : 0U;
	if (!block_ok) {
		kms_dp_log_caps(dpy_id, aux_rd, ext_block, slot.base_bw, slot.base_lanes,
				base_ok, slot.ext_bw, slot.ext_lanes, ext_ok,
				KMS_DP_FAKE_LINK_BW, KMS_DP_FAKE_LANES, false);
		kms_dp_sink_make_fake(&slot);
		slot.connected = 1U;
		slot.aux_rd = aux_rd;
		slot.ext_block = ext_block ? 1U : 0U;
		kms_dp_sink_store(dev, dpy_id, &slot, gen);
		return;
	}
	if (ext_block) {
		slot.ext_bw = block[1];
		slot.ext_lanes = block[2];
		slot.ext_ok = 1U;
		ext_ok = true;
	} else {
		slot.base_bw = block[1];
		slot.base_lanes = block[2];
		slot.base_ok = 1U;
		base_ok = true;
	}

	memcpy(slot.cap_block, block, sizeof(slot.cap_block));
	slot.unplug_seq = unplug_seq;
	{
		u8 preserved_mask = 0U;

		keep_asleep = kms_dp_load_asleep_live_sink(dev, dpy_id, &prev) &&
			      kms_dp_sink_identity_matches(&prev, aux_rd, slot.ext_block, block) &&
			      kms_dp_edid_identity_matches_locked(dev, dpy_id, &prev, &slot);
		if (keep_asleep) {
			if (!slot.edid_war_valid && prev.edid_war_valid) {
				slot.edid_war_valid = 1U;
				slot.bypass_dpcd_off = prev.bypass_dpcd_off;
				preserved_mask |= 0x01U;
			}
			if (!slot.edid_id_valid && prev.edid_id_valid) {
				slot.edid_id_valid = 1U;
				memcpy(slot.edid_id, prev.edid_id, sizeof(slot.edid_id));
				preserved_mask |= 0x02U;
			}
		}

		bw = kms_dp_exact_link_bw(block[1]);
		lanes = kms_dp_exact_lanes(block[2]);
		slot.state = KMS_DP_SINK_LIVE;
		slot.connected = 1U;
		slot.bw = (u8)bw;
		slot.lanes = (u8)lanes;
		slot.dpcd_rev = block[0];
		/* Stock dp_configcaps.cpp:440-455 reads 0x02211 unconditionally on every live sink. */
		{
			u8 wake_req = 0U;
			u32 wake_sz = 0U, wake_reply = 0xffU, wake_st;

			wake_st = kms_dp_aux_xfer_once_gsp(dev, dpy_id,
							   NV_DPCD14_EXTENDED_DPRX_SLEEP_WAKE_TIMEOUT_REQUEST,
							   &wake_req, 1U, false,
							   &wake_sz, &wake_reply, NULL);
			if (kms_dp_aux_is_ack(wake_st, wake_reply, wake_sz)) {
				slot.wake_timeout_ms = kms_dp_parse_wake_timeout_ms(wake_req);
			} else if (keep_asleep) {
				slot.wake_timeout_ms = prev.wake_timeout_ms;
				preserved_mask |= 0x04U;
			}
		}
		{
			u8 fec = 0U;

			if (kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD14_DSC_CAPS_BASE,
						    slot.dsc, sizeof(slot.dsc), false) &&
			    kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD14_FEC_CAPABILITY,
						    &fec, 1U, false)) {
				slot.dsc_ok = 1U;
				slot.fec_cap = fec;
			} else if (keep_asleep && prev.dsc_ok) {
				memcpy(slot.dsc, prev.dsc, sizeof(slot.dsc));
				slot.dsc_ok = 1U;
				slot.fec_cap = prev.fec_cap;
				preserved_mask |= 0x08U;
			}
		}
		{
			u32 uhbr = 0U;

			if (kms_dp_read_rx_uhbr_mask_gsp(dev, dpy_id, &uhbr) == 0) {
				slot.uhbr_known = 1U;
				slot.uhbr_mask = (u8)uhbr;
			} else if (keep_asleep && prev.uhbr_known) {
				slot.uhbr_known = 1U;
				slot.uhbr_mask = prev.uhbr_mask;
				preserved_mask |= 0x10U;
			}
		}
		/* Stock resets phyRepeaterCount to 0 and only overwrites it after a
		 * successful LTTPR read. A NACK therefore compares as count 0. */
		slot.phy_dpcd = 0U;
		slot.phy_dpcd_ok = 1U;
		memset(lttpr, 0, sizeof(lttpr));
		if (kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD14_LTTPR_REV,
					    lttpr, sizeof(lttpr), false))
			slot.phy_dpcd = (u8)kms_dp_map_phy_repeater(lttpr[2]);
		{
			u8 params[16];
			u32 flags = 0U;

			memset(params, 0, sizeof(params));
			memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
			if (kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
					   NV0073_CMD_DFP_GET_INFO, params,
					   sizeof(params)) == 0) {
				memcpy(&flags, params + 0x08, sizeof(flags));
				slot.phy_rm = (u8)((flags >> 26) & 0xfU);
				slot.phy_rm_ok = 1U;
			}
		}
		kms_dp_log_caps(dpy_id, aux_rd, ext_block, slot.base_bw, slot.base_lanes,
				base_ok, slot.ext_bw, slot.ext_lanes, ext_ok, bw, lanes, true);
		/* Recheck dp_unplug_seq at publication so an unplug IRQ arriving mid-refresh
		 * invalidates any fields preserved from the previous sleeping sink. */
		if (preserved_mask != 0U) {
			if (!kms_dp_sink_store_checked(dev, dpy_id, &slot, gen, true, unplug_seq)) {
				if (preserved_mask & 0x01U) {
					slot.edid_war_valid = 0U;
					slot.bypass_dpcd_off = 0U;
				}
				if (preserved_mask & 0x02U) {
					slot.edid_id_valid = 0U;
					memset(slot.edid_id, 0, sizeof(slot.edid_id));
				}
				if (preserved_mask & 0x04U)
					slot.wake_timeout_ms = 0U;
				if (preserved_mask & 0x08U) {
					slot.dsc_ok = 0U;
					memset(slot.dsc, 0, sizeof(slot.dsc));
					slot.fec_cap = 0U;
				}
				if (preserved_mask & 0x10U) {
					slot.uhbr_known = 0U;
					slot.uhbr_mask = 0U;
				}
				kms_dp_sink_store(dev, dpy_id, &slot, gen);
			}
		} else {
			kms_dp_sink_store(dev, dpy_id, &slot, gen);
		}
	}
}

static void kms_dp_refresh_sink_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
					 bool connected, u32 gen)
{
	mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
	kms_dp_refresh_sink_caps_locked(dev, dpy_id, connected, gen);
	mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
}

/* Side-effect-free mode validation shared between DRM mode_valid / atomic_check
 * and kms_hw_commit_head() (before quiescing any active head). Evaluates across
 * all eligible GPU SORs so a fallback connector sor_index with lower capability
 * never causes a false rejection when another eligible SOR can carry the mode.
 * Rejects pre-C97D >31-bit pixel clocks and DP modes requiring unavailable DSC
 * (including on DP 2.1 UHBR-capable GPUs where manual DP mode is refused to
 * preserve RM-managed UHBR across outputs when the sink lacks a fitting rate). */
static int kms_validate_mode_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
				    u32 connector_type, u32 sor_index,
				    const struct nv_rs_kms_mode_timings *mode,
				    const struct nv_rs_kms_dp_sink *sink,
				    bool is_10bpc)
{
	u64 pclk_hz, tmds_hz, req_bps, req_mbps;
	u32 max_sors, n_sors, pref_sor, sor_proto, s, idx;
	u8 sor_caps[4][NV0073_DP_GET_CAPS_SIZE_620];
	u32 sor_caps_len[4];
	bool sor_caps_ok[4];
	u32 sor_max_bw[4], sor_dp_vers[4], sor_uhbr_mask[4];
	u32 sink_max_bw = 0U, sink_max_lanes = 0U, eff_max_lanes = 4U;
	bool legacy_fallback;
	u8 dpcd_60[NV_DPCD14_DSC_CAPS_LEN];
	u8 fec_cap = 0U;
	struct nv_rs_dp_dsc_plan *plan = NULL;
	int rc = -EINVAL;

	if (!dev || !mode || mode->pixel_clock_khz == 0U ||
	    mode->hdisplay == 0U || mode->vdisplay == 0U)
		return -EINVAL;

	pclk_hz = (u64)mode->pixel_clock_khz * 1000ULL;
	if (dev->caps.core_channel_class != 0U &&
	    dev->caps.core_channel_class < 0xc97dU && pclk_hz > 0x7fffffffULL)
		return -EINVAL;

	if (!dev->rm_disp_ready || dev->h_client == 0U ||
	    !dev->has_physical_connectors || dpy_id == 0U)
		return 0;
	tmds_hz = is_10bpc ? div_u64(pclk_hz * 5ULL, 4U) : pclk_hz;
	if (connector_type == NV_RS_KMS_CONN_HDMI) {
		struct nv_rs_kms_hdmi_sink hdmi_sink;

		if (is_10bpc &&
		    !kms_hdmi_tmds_10bpc_allowed(dev->caps.core_channel_class,
						 pclk_hz, tmds_hz))
			return -EINVAL;
		kms_hdmi_sink_load(dev, dpy_id, &hdmi_sink);
		if (!kms_hdmi_mode_allowed(&hdmi_sink, dev->caps.core_channel_class,
					   tmds_hz)) {
			if (!is_10bpc)
				kms_fail(0, "dpy 0x%x: HDMI sink rejects %ux%u tmds %llu Hz (scdc=%u max_tmds=%u MHz frl=%u)",
					 dpy_id, mode->hdisplay, mode->vdisplay,
					 (unsigned long long)tmds_hz,
					 hdmi_sink.scdc_present ? 1U : 0U,
					 hdmi_sink.max_tmds_mhz,
					 hdmi_sink.max_frl_rate);
			return -EINVAL;
		}
		return 0;
	}
	if (connector_type != NV_RS_KMS_CONN_DP &&
	    connector_type != NV_RS_KMS_CONN_EDP)
		return 0;

	sor_proto = kms_query_or_protocol_gsp(dev, dpy_id, connector_type, tmds_hz);
	if (sor_proto != NVDISP_SOR_PROTO_DP_A && sor_proto != NVDISP_SOR_PROTO_DP_B)
		return 0;

	/* No AUX. Probe and hotplug filled the slot; empty is the fake ceiling.
	 * The caller supplies one snapshot so a 10-to-8 bpc retry cannot mix slots. */
	if (!sink)
		return -EINVAL;
	sink_max_bw = sink->bw;
	sink_max_lanes = sink->lanes;
	eff_max_lanes = sink_max_lanes;
	legacy_fallback = false;
	req_bps = pclk_hz * (is_10bpc ? 30ULL : 24ULL);
	req_mbps = div_u64(req_bps + 999999ULL, 1000000ULL);

	max_sors = dev->caps.max_sors ? dev->caps.max_sors : 4U;
	n_sors = (max_sors > 4U) ? 4U : max_sors;
	pref_sor = (sor_index < n_sors) ? sor_index : 0U;

	for (s = 0U; s < n_sors; s++) {
		u32 cap_rate = 0U, dp_vers = 0U, uhbr_mask = 0U, max_bw = 0x1eU;

		sor_caps_len[s] = 0U;
		sor_caps_ok[s] = kms_query_dp_caps_gsp(dev, s, sor_caps[s], &sor_caps_len[s]);
		if (sor_caps_ok[s]) {
			memcpy(&cap_rate, sor_caps[s] + 0x08, sizeof(cap_rate));
			memcpy(&dp_vers, sor_caps[s] + 0x0c, sizeof(dp_vers));
			memcpy(&uhbr_mask, sor_caps[s] + 0x10, sizeof(uhbr_mask));
			switch (cap_rate & 0x7U) {
			case 1U: max_bw = 0x06U; break;
			case 2U: max_bw = 0x0aU; break;
			case 3U: max_bw = 0x14U; break;
			case 4U: max_bw = 0x1eU; break;
			default: break;
			}
			if ((dp_vers & 0x4U) && uhbr_mask != 0U)
				dev->dp_uhbr_capable = true;
		}
		sor_max_bw[s] = max_bw;
		sor_dp_vers[s] = dp_vers;
		sor_uhbr_mask[s] = uhbr_mask;
	}

	for (idx = 0U; idx < n_sors; idx++) {
		u32 sor = (pref_sor + idx) % n_sors;
		bool is_alt_sor = (sor != pref_sor);
		u32 eff_max_bw = sor_max_bw[sor];
		u64 max_uncomp_bps, nominal_uncomp_bps;
		bool uncomp_exceeded;

		/* Only a verified capability read on an alternate SOR may override a
		 * preferred-SOR rejection; keep fallback defaults for pref_sor only. */
		if (is_alt_sor && !sor_caps_ok[sor])
			continue;

		if (sink_max_bw != 0U && sink_max_bw < eff_max_bw)
			eff_max_bw = sink_max_bw;

		max_uncomp_bps = kms_dp14_uncomp_cap_bps_margin(eff_max_bw, eff_max_lanes);
		uncomp_exceeded = req_bps >= max_uncomp_bps;
		if (!uncomp_exceeded) {
			if (!dev->dp_manual_enabled) {
				rc = 0;
				break;
			}
			if (kms_dp_select_sst_rate(sor_caps_ok[sor] ? sor_caps[sor] : NULL,
						   sor_caps_ok[sor] ? sor_caps_len[sor] : 0U,
						   true, legacy_fallback,
						   eff_max_bw, eff_max_lanes, mode,
						   pclk_hz, req_bps, is_10bpc,
						   NULL, NULL, NULL, NULL, NULL, NULL)) {
				rc = 0;
				break;
			}
			continue;
		}

		nominal_uncomp_bps =
			kms_dp14_uncomp_cap_mbps(eff_max_bw, eff_max_lanes) * 1000000ULL;

		if (!dev->dp_manual_enabled && dev->dp_uhbr_capable) {
			u32 sink_uhbr = (sink->state == KMS_DP_SINK_LIVE && sink->uhbr_known) ?
				sink->uhbr_mask : 0U;
			u32 eff_uhbr_mask = sor_uhbr_mask[sor] & sink_uhbr;

			if (((sor_dp_vers[sor] & 0x4U) &&
			     kms_dp2x_uhbr_has_rate(eff_uhbr_mask, eff_max_lanes, req_mbps)) ||
			    req_bps <= nominal_uncomp_bps) {
				rc = 0;
				break;
			}
			continue;
		}

		if (dev->caps.core_channel_class < 0xc57dU || !sor_caps_ok[sor] ||
		    sink_max_bw == 0U || sink_max_lanes == 0U ||
		    mode->htotal <= mode->hdisplay) {
			if (!dev->dp_manual_enabled && req_bps <= nominal_uncomp_bps) {
				rc = 0;
				break;
			}
			continue;
		}

		if (sink->state == KMS_DP_SINK_LIVE && sink->dsc_ok) {
			memcpy(dpcd_60, sink->dsc, sizeof(dpcd_60));
			fec_cap = sink->fec_cap;
		} else {
			fec_cap = 0U;
		}
		if (sink->state != KMS_DP_SINK_LIVE || !sink->dsc_ok) {
			if (!dev->dp_manual_enabled && req_bps <= nominal_uncomp_bps) {
				rc = 0;
				break;
			}
			continue;
		}
		if (!plan) {
			plan = kzalloc(sizeof(*plan), GFP_KERNEL);
			if (!plan) {
				rc = -ENOMEM;
				break;
			}
		}
		{
			struct nv_rs_dp_dsc_mode dsc_mode;
			int plan_rc;

			memset(&dsc_mode, 0, sizeof(dsc_mode));
			dsc_mode.pclk_hz = pclk_hz;
			dsc_mode.core_class = dev->caps.core_channel_class;
			dsc_mode.hactive = mode->hdisplay;
			dsc_mode.htotal = mode->htotal;
			dsc_mode.vactive = mode->vdisplay;
			dsc_mode.bpc = is_10bpc ? 10U : 8U;
			dsc_mode.sink_fec_cap = fec_cap;
			dsc_mode.sink_max_link_bw = (u8)sink_max_bw;
			dsc_mode.sink_max_lanes = (u8)sink_max_lanes;
			plan_rc = nv_rs_modeset_plan_dp_dsc(sor_caps[sor], sor_caps_len[sor],
							    dpcd_60, sizeof(dpcd_60),
							    &dsc_mode, plan);
			if ((plan_rc == 0 && plan->dsc_enabled &&
			     plan->link_bw <= eff_max_bw &&
			     plan->lane_count <= eff_max_lanes) ||
			    (!dev->dp_manual_enabled && req_bps <= nominal_uncomp_bps)) {
				rc = 0;
				break;
			}
		}
	}

	kfree(plan);
	/* A 10 bpc refusal is routine: the caller retries at 8 bpc, and only that failing is an error. */
	if (rc == -EINVAL && !is_10bpc)
		kms_fail(0, "dpy 0x%x: no SOR carries %ux%u pclk %llu at 8 bpc (%llu Mbps, sink bw 0x%x lanes %u, state %u, manual %d)",
			 dpy_id, mode->hdisplay, mode->vdisplay, pclk_hz,
			 req_mbps, sink_max_bw, sink_max_lanes, sink ? sink->state : 0U,
			 dev->dp_manual_enabled);
	return rc;
}

/* The output starts at the framebuffer's depth and, as stock nvDowngradeColorBpc after a failed
 * DP IsModePossible, drops from 10 to 8 bpc when the link cannot carry 10.
 * shortcut: stock goes on to 6 bpc for RGB; nothing here programs a 6 bpc PIXEL_DEPTH yet. */
static int kms_validate_output_bpc_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
					  u32 connector_type, u32 sor_index,
					  const struct nv_rs_kms_mode_timings *mode,
					  u32 fb_format, bool *out_10bpc)
{
	bool is_10bpc = nvdisp_fourcc_is_10bpc(fb_format) &&
			!ca_use_rgb8(dev, dpy_id, connector_type);
	struct nv_rs_kms_dp_sink sink;
	int rc;

	kms_dp_sink_load(dev, dpy_id, &sink);
	rc = kms_validate_mode_locked(dev, dpy_id, connector_type, sor_index, mode,
				      &sink, is_10bpc);

	if (rc == -EINVAL && is_10bpc) {
		is_10bpc = false;
		rc = kms_validate_mode_locked(dev, dpy_id, connector_type, sor_index, mode,
					      &sink, false);
	}
	if (rc == 0 && out_10bpc)
		*out_10bpc = is_10bpc;
	return rc;
}

static int kms_validate_mode(struct nv_rs_kms_device *dev, u32 dpy_id,
			     u32 connector_type, u32 sor_index,
			     const struct nv_rs_kms_mode_timings *mode,
			     u32 fb_format)
{
	int rc;

	if (!dev)
		return -EINVAL;
	mutex_lock(&nv_rs_kms_lock);
	rc = kms_validate_output_bpc_locked(dev, dpy_id, connector_type, sor_index,
					    mode, fb_format, NULL);
	mutex_unlock(&nv_rs_kms_lock);
	return rc;
}

/* Write CursorImm PIO hotspot coordinates and trigger immediate update (no Core/Window push). */
static void kms_hw_cursor_imm_move(struct nv_rs_kms_device *dev, u32 head, s32 x, s32 y)
{
	void __iomem *cur_ctrl = dev->disp_bar0 + 0x58000U +
				 head * NV_UDISP_CHANNEL_STRIDE;
	u32 pos = (((u32)y & 0xffffU) << 16) | ((u32)x & 0xffffU);
	int tries;

	for (tries = 0; tries < 10 && readl(cur_ctrl + 0x008U) < 2U; tries++)
		udelay(1);
	if (readl(cur_ctrl + 0x008U) >= 2U) {
		writel(pos, cur_ctrl + 0x208U);
		writel(0U, cur_ctrl + 0x200U);
	}
}

static int nvdisp_win_resolve_src_rect(const struct nv_rs_kms_head_commit *commit,
				       u32 *out_point_in, u32 *out_crop_wh)
{
	u32 src_x, src_y, src_w, src_h;

	if (!commit || !out_point_in || !out_crop_wh)
		return -EINVAL;
	src_x = commit->src_x;
	src_y = commit->src_y;
	src_w = commit->src_w ? commit->src_w : commit->fb_width;
	src_h = commit->src_h ? commit->src_h : commit->fb_height;

	if (commit->fb_width == 0U || commit->fb_height == 0U ||
	    commit->fb_width > 0xffffU || commit->fb_height > 0xffffU ||
	    src_w == 0U || src_h == 0U ||
	    src_x >= commit->fb_width || src_y >= commit->fb_height ||
	    src_w > commit->fb_width - src_x || src_h > commit->fb_height - src_y ||
	    src_x > 0xffffU || src_y > 0xffffU ||
	    src_w > 0x7fffU || src_h > 0x7fffU)
		return -EINVAL;

	*out_point_in = ((src_y & 0xffffU) << 16) | (src_x & 0xffffU);
	*out_crop_wh = ((src_h & 0x7fffU) << 16) | (src_w & 0x7fffU);
	return 0;
}

/* Verifies/re-arms a physical head's HW vblank IRQ and publishes the result to
 * hs->vblank_irq_armed so callers never trust stale armed state or stay wedged
 * after a transient re-arm failure. */
static bool kms_rearm_head_vblank_irq(struct nv_rs_kms_device *dev, u32 head)
{
	struct nv_rs_kms_head_state *hs;

	if (!dev || head >= dev->num_heads || head >= NV_RS_KMS_MAX_HEADS)
		return false;
	hs = &dev->heads[head];
#ifdef __KERNEL__
	if (dev->rm_open && hs->vblank_irq_slot >= 0)
		WRITE_ONCE(hs->vblank_irq_armed,
			   nv_rs_modeset_rearm_vblank_intr(dev->gpu_id, head) == 0);
#endif
	return READ_ONCE(hs->vblank_irq_armed);
}

static int kms_hw_commit_head(struct nv_rs_kms_device *dev,
			      const struct nv_rs_kms_head_commit *commit,
			      void __iomem **out_wait_win_ctrl,
			      u32 *out_wait_win_put)
{
	u32 head = commit->head;
	u32 hbase = nvdisp_head_base(dev, head);
	u32 win = head;
	void __iomem *core_ctrl = dev->disp_bar0;
	void __iomem *win_ctrl = dev->disp_bar0 + 0x10000U + win * NV_UDISP_CHANNEL_STRIDE;
	struct nv_rs_kms_head_state *hs;
	u64 cur_handle_id;
	u32 crop_xy = 0U, crop_wh = 0U, hw_fmt = 0U;
	struct nv_rs_surface_resolved surf = { 0 };
	bool needs_modeset, cursor_changed, win_usable, will_flip, win_off;
	bool have_backing, have_surface, audio_returns;

	if (dev->rm_disp_ready && !dev->connector_probe_ok && !dev->has_physical_connectors)
		return -EIO;
	if (!dev->disp_bar0 || !dev->has_physical_connectors)
		return 0;
	/* On a GPU with real connectors nothing below can be submitted without the
	 * core channel, so a failed core initialization must not turn every commit
	 * into a silent success: userspace would wait for a vblank for a frame the
	 * hardware never received. */
	if (!dev->hw_channels_ready)
		return -EIO;
	if (head >= NV_RS_KMS_MAX_HEADS || !dev->core_pb.cpu_va)
		return 0;

	hs = &dev->heads[head];

	if (!commit->enable) {
		u32 prev_dpy = hs->hw_dpy_id;
		bool prev_dsc = hs->hw_dsc_enabled;

		if (!hs->hw_active && !hs->hw_detach_pending && prev_dpy == 0U &&
		    (hs->hw_pending_cleanup_dpy_mask != 0U ||
		     dev->hdmi_pending_disable_mask != 0U)) {
			/* Failed first enable never started active scanout: retry pending audio,
			 * DSC, and HDMI rollback cleanup directly without detaching Core. */
			bool dp_ok, hdmi_ok;

			kms_audio_disable_head(dev, hs, false);
			dp_ok = kms_dp_drain_head_pending_mask(dev, hs, 0U);
			hdmi_ok = kms_hdmi_drain_pending_disable(dev, 0U);
			if (!dp_ok || !hdmi_ok)
				return -EBUSY;
			return 0;
		}

		if (!hs->hw_disable_cleanup_pending) {
			int rc = kms_hw_detach_head_core(dev, head, false);

			if (rc) {
				/* Detach is unconfirmed; force quiesce + full Core modeset if
				 * re-enabled. Keep compressed link controls armed while Core may
				 * still be scanning out compressed pixels (`prev_dsc`), but when
				 * Core never started compressed scanout finish any leftover
				 * uncommitted DSC cleanup. */
				hs->hw_detach_pending = true;
				if (prev_dsc && prev_dpy != 0) {
					kms_dp_mark_dsc_cleanup(dev, prev_dpy, prev_dpy, prev_dpy);
				} else if ((kms_dp_pending_dsc_mask(dev) & prev_dpy) != 0U) {
					kms_dp_teardown_dsc_gsp(dev, prev_dpy);
				}
				return rc;
			}
			hs->hw_active = false;
			hs->hw_detach_pending = false;
			hs->hw_disable_cleanup_pending = true;
		} else {
			/* Retry unresolved audio cleanup independently of Core detach. */
			kms_audio_disable_head(dev, hs, false);
		}
		/* Core detach is confirmed (now or on a prior attempt). Stock
		 * ApplyProposedModeSetHwStateOneHeadShutDown does NOT push HEAD_SET_DSC_*
		 * during head disable; Sink DPCD 0x00160, GPU FEC, and 0x00120 tear down
		 * post-detach without resubmitting Core detach on cleanup-only retries. */
		if (prev_dpy != 0 &&
		    (prev_dsc || (kms_dp_pending_dsc_mask(dev) & prev_dpy) != 0U)) {
			if (prev_dsc)
				kms_dp_mark_dsc_cleanup(dev, prev_dpy, prev_dpy, prev_dpy);
			if (!kms_dp_teardown_dsc_gsp(dev, prev_dpy)) {
				kms_dp_update_head_cleanup(hs, prev_dpy, 0U);
				hs->hw_dsc_enabled = false;
				memset(&hs->hw_dsc_plan, 0, sizeof(hs->hw_dsc_plan));
				return -EBUSY;
			}
			kms_dp_update_head_cleanup(hs, 0U, prev_dpy);
		}
		hs->hw_active = false;
		hs->hw_detach_pending = false;
		hs->hw_disable_cleanup_pending = false;
		hs->hw_dpy_id = 0;
		hs->hw_dsc_enabled = false;
		memset(&hs->hw_dsc_plan, 0, sizeof(hs->hw_dsc_plan));
		hs->hw_cursor_handle_id = 0;
		hs->hw_cursor_w = 0;
		hs->hw_10bpc = false;
		memset(&hs->hw_mode, 0, sizeof(hs->hw_mode));
		{
			bool dp_ok = kms_dp_drain_head_pending_mask(dev, hs, prev_dpy);
			bool hdmi_ok = kms_hdmi_drain_pending_disable(dev, 0U);

			return (dp_ok && hdmi_ok) ? 0 : -EBUSY;
		}
	}

	cur_handle_id = commit->cursor_mem ? commit->cursor_mem->handle_id : 0ULL;
	have_backing = (commit->primary_mem != NULL || commit->primary_dma_addr != 0ULL);
	if (have_backing && (commit->fb_width == 0U || commit->fb_height == 0U))
		return -EINVAL;
	have_surface = have_backing;
	needs_modeset = !hs->hw_active ||
			hs->hw_detach_pending ||
			hs->hw_dpy_id != commit->dpy_id ||
			memcmp(&hs->hw_mode, &commit->mode, sizeof(hs->hw_mode)) != 0;
	/* No modeset for a surface format change: DRM treats it as a plane update and never disables
	 * the CRTC around it, and retraining the DP link of a live head makes GSP-RM refuse DP_CTRL
	 * (NV_ERR_GENERIC) and stop answering. The window converts the surface format; the OR depth
	 * stays what the last modeset chose, as stock nvkms leaves it to the modeset.
	 * shortcut: that depth follows the surface at modeset time; stock derives it from the dpy
	 * (stock divergence SD-1964c). */
	cursor_changed = (hs->hw_cursor_handle_id != cur_handle_id) ||
			 (hs->hw_cursor_w != commit->cursor_w);
	if (have_surface) {
		/* Stock 580 nvkms-hal.c (ENTRY_NVD), nvkms-hw-flip.c (ValidateSurfaceSize),
		 * nvkms-evo1.c (nvEvoGetHeadSetStoragePitchValue), nvkms-evo3.c
		 * (EvoValidateWindowFormat*), and nvkms-surface.c (ValidatePlaneProperties):
		 * resolve layout/pitch/block-height once and validate format, class-specific
		 * dimensions (0x7fff on Volta NVC37E, 0xffff on Turing+ NVC57E..NVCC7E),
		 * crop rect, 256B linear / 64B BL pitch alignment and caps, 1 KiB offset
		 * alignment, and full pitched backing extent before modifying Core/Window
		 * state. Foreign primary_dma_addr-only direct commits without primary_mem
		 * rely on DRM registration bounds (stock divergence SD-4866c). */
		u32 max_dim = nv_rs_surface_max_dim(dev->caps.window_channel_class);
		struct nv_rs_surface_backing_meta meta = { 0 };
		u64 min_row_bytes;
		u32 bpp;

		hw_fmt = nvdisp_fourcc_to_hw_fmt(dev->caps.window_channel_class,
						 commit->fb_format);
		if (hw_fmt == 0U ||
		    commit->fb_width > max_dim || commit->fb_height > max_dim ||
		    nvdisp_win_resolve_src_rect(commit, &crop_xy, &crop_wh) != 0 ||
		    !nv_rs_surface_offset_aligned((u64)commit->fb_offset))
			return -EINVAL;
		nv_rs_surface_fill_backing_meta(commit->primary_mem, &meta);
		bpp = (hw_fmt == 0xe8U) ? 2U : ((hw_fmt == 0xcaU) ? 8U : 4U);
		min_row_bytes = (u64)commit->fb_width * (u64)bpp;
		if (!nv_rs_surface_resolve_layout(commit->fb_modifier, 0U,
						  commit->fb_width, commit->fb_height,
						  commit->fb_pitch,
						  dev->caps.sector_layout,
						  dev->caps.page_kind_generation,
						  dev->caps.generic_page_kind,
						  &meta, &surf) ||
		    !nv_rs_surface_pitch_valid_for_layer(surf.is_block_linear,
							 surf.pitch_bytes,
							 min_row_bytes))
			return -EINVAL;
		if (commit->primary_mem &&
		    !nv_rs_surface_extent_fits(commit->fb_height, surf.pitch_bytes,
					       (u64)commit->fb_offset,
					       commit->primary_mem->size))
			return -EINVAL;
	}
	win_usable = kms_hw_window_usable(dev, head);
	will_flip = win_usable && have_surface;
	/* Only once: a later commit without a surface, such as a cursor change, does not need the window. */
	win_off = win_usable && !have_surface && !hs->hw_win_off;
	/* A commit that carries a scanout surface has to go through the head's
	 * Window channel.  When that channel is not there nothing below submits
	 * the surface, and a zero return would have kms_commit_head() report the
	 * frame as flipped and advance flip_seq for content the hardware never
	 * received.  The core channel is checked the same way above. */
	if (have_surface && !will_flip) {
		pr_warn_ratelimited("nvidia_rs_modeset: head %u flip not programmed: %s\n",
				    head, dev->win_ready[head] ?
				    "window channel push buffer missing" :
				    "window channel not allocated");
		return -EIO;
	}

	if (have_surface && dev->caps.window_channel_class >= 0xc97eU &&
	    kms_scanout_vram_unresolved(commit->primary_mem)) {
		pr_warn_ratelimited("nvidia_rs_modeset: head %u flip not programmed: no video memory address\n",
				    head);
		return -EIO;
	}

	/* Reserve Window pushbuffer space up front so Core modeset/cursor submission is never
	 * split from a Window update that times out with -EBUSY. */
	if ((will_flip || win_off) &&
	    !nvdisp_pb_make_room(win_ctrl, &dev->win_pb[head], &dev->win_put[head], NVDISP_WIN_COMMIT_BYTES))
		return -EBUSY;

	/* 1. Full Core modeset (ONLY on off->on, mode change, or connector change).
	 * Programming Core FIRST guarantees window ownership, format/usage bounds, SOR crossbar,
	 * and DP/HDMI link training are active before the first Window channel flip. */
	if (needs_modeset && commit->mode.hdisplay > 0 && commit->mode.vdisplay > 0) {
		const struct nv_rs_kms_mode_timings *m = &commit->mode;
		bool is_c67d_plus = dev->caps.core_channel_class >= 0xc67dU;
		/* Turing (C57D) already validates the format, usage and usage-bounds
		 * words the way C67D does: the older encodings below are rejected with a
		 * display command error on TU106, so the new ones must not be gated on
		 * C67D. */
		bool is_c57d_plus = dev->caps.core_channel_class >= 0xc57dU;
		struct ca_boot_state boot = {0};
		int secondary_tile = 0;
		int quiesce_rc;
		bool adopted = false;
		bool rgb8 = ca_use_rgb8(dev, commit->dpy_id, commit->connector_type);
		bool is_10bpc = false;
		u64 pclk_hz = (u64)m->pixel_clock_khz * 1000ULL;
		u32 pclk_lo = (u32)(pclk_hz & 0x7fffffffULL);
		u32 pclk_hi = (u32)((pclk_hz >> 31) & 0xfULL);
		u64 tmds_hz;
		u32 sync_w = (m->hsync_end > m->hsync_start) ?
			     (m->hsync_end - m->hsync_start) : 1U;
		u32 sync_h = (m->vsync_end > m->vsync_start) ?
			     (m->vsync_end - m->vsync_start) : 1U;
		u32 h_blank_end = (m->htotal > m->hsync_start) ?
				  (m->htotal - m->hsync_start) : sync_w;
		u32 v_blank_end = (m->vtotal > m->vsync_start) ?
				  (m->vtotal - m->vsync_start) : sync_h;
		u32 h_blank_start = h_blank_end + m->hdisplay;
		u32 v_blank_start = v_blank_end + m->vdisplay;
		u32 min_idle_lead = v_blank_end;
		u32 min_idle_trail = (m->vtotal > v_blank_start) ?
				     (m->vtotal - v_blank_start) : 0U;
		u32 vp = ((m->vdisplay & 0x7fffU) << 16) | (m->hdisplay & 0x7fffU);
		u32 max_sors = dev->caps.max_sors ? dev->caps.max_sors : 4U;
		u32 fallback_sor = (commit->sor_index < max_sors) ? commit->sor_index : (head % max_sors);
		u32 sor;
		u32 sor_proto;
		int link_rc = 0;
		bool dp_was_link_down = false;
		bool hdmi_aux_held = false;
		bool hdmi_enabled_by_commit = false;
		/* NVC57D/NVC67D/NVC77D/NVC97D/NVCA7D_HEAD_SET_CONTROL_OUTPUT_RESOURCE:
		 * bits [1:0]=COMPLETE_RASTER (1), bit 2=NHSYNC, bit 3=NVSYNC,
		 * bits [7:4]=PIXEL_DEPTH (4=BPP_24_444 8bpc, 5=BPP_30_444 10bpc),
		 * bits [31:26]=EXT_PACKET_WIN_NONE (0x3f on C57D+; 0 selects WIN0 and faults). */
		u32 ctrl_or;

		{
			int vrc = kms_validate_output_bpc_locked(dev, commit->dpy_id,
								 commit->connector_type,
								 commit->sor_index, m,
								 commit->fb_format, &is_10bpc);

			if (vrc != 0) {
				pr_warn("nvidia_rs_modeset: head %u mode validation failed dpy=0x%x pclk=%lluHz core=0x%x rc=%d\n",
					head, commit->dpy_id, (unsigned long long)pclk_hz,
					dev->caps.core_channel_class, vrc);
				return vrc;
			}
		}
		tmds_hz = is_10bpc ? div_u64(pclk_hz * 5ULL, 4U) : pclk_hz;
		ctrl_or = 0x00000001U |
			  (is_10bpc ? 0x50U : 0x40U) |
			  ((m->flags & (1U << 1)) ? (1U << 2) : 0U) |
			  ((m->flags & (1U << 3)) ? (1U << 3) : 0U) |
			  ((dev->caps.core_channel_class >= 0xc57dU) ? (0x3fU << 26) : 0U);
		if (ca_check_route(dev, commit->dpy_id, head))
			return -EINVAL;
		if (commit->connector_type == NV_RS_KMS_CONN_HDMI) {
			int pre_rc = kms_hdmi_precheck_gsp(dev, commit->dpy_id, tmds_hz);

			if (pre_rc != 0)
				return pre_rc;
		}
		if (ca_firmware_head(dev, head) && commit->connector_type == NV_RS_KMS_CONN_DP &&
		    commit->dpy_id == dev->ca_boot_dpy && !hs->hw_dpy_id &&
		    !hs->hw_detach_pending && dev->ca_boot_sor < max_sors) {
			u32 boot_id = readl(core_ctrl + hbase + NVDISP_HEAD_SET_DISPLAY_ID0);
			u32 ctrl = readl(core_ctrl + NVDISP_CORE_SOR_SET_CTRL_BASE +
					 dev->ca_boot_sor * 0x20U);
			u32 owner = readl(core_ctrl + NVDISP_CORE_WIN_SET_CTRL_BASE + win * 0x80U);

			/* Recheck ownership immediately before the first detach. */
			if ((!boot_id || boot_id == commit->dpy_id) &&
			    ca_dp_route_matches(ctrl, head) && (owner & 0xfU) == head) {
				/* Reserve detach plus the largest follow-up before blanking. */
				if (!nvdisp_pb_make_room(core_ctrl, &dev->core_pb, &dev->core_put, 800U))
					return -EBUSY;
				boot.sor = ctrl;
				boot.window = owner;
				boot.display = boot_id;
				boot.cursor = readl(core_ctrl + hbase + NVDISP_HEAD_SET_CTRL_CURSOR);
				hs->hw_sor = dev->ca_boot_sor;
				hs->hw_dpy_id = commit->dpy_id;
				hs->hw_detach_pending = true;
				adopted = true;
			}
		}
		if (ca_multi && dev->ca_boot_dpy && head != dev->ca_boot_head) {
			secondary_tile = ca_secondary_tile(core_ctrl, head, win);
			if (secondary_tile < 0)
				return secondary_tile;
		}
		pr_info("nvidia_rs_modeset: head %u modeset dpy 0x%x %ux%u pclk %llu fb %p4cc -> %u bpc (hw_active %d, hw_dpy 0x%x)\n",
			head, commit->dpy_id, m->hdisplay, m->vdisplay, pclk_hz, &commit->fb_format,
			is_10bpc ? 10U : 8U, hs->hw_active, hs->hw_dpy_id);
		audio_returns = commit->audio_eld_len > 0U &&
				(commit->connector_type == NV_RS_KMS_CONN_HDMI ||
				 commit->connector_type == NV_RS_KMS_CONN_DP);
		quiesce_rc = kms_hw_quiesce_heads_for_enable(dev, head, commit->dpy_id, audio_returns);
		if (quiesce_rc)
			return quiesce_rc;
		/* Only on CA7D. The detach has waited for its notifier; the pause stays until that has run on such a core. */
		if (adopted)
			msleep(40);
		/* A detach may have turned the window off already. */
		win_off = win_off && !hs->hw_win_off;
		if (!adopted && !nvdisp_pb_make_room(core_ctrl, &dev->core_pb, &dev->core_put, 352U))
			return -EBUSY;
		/* The quiesce above stopped the audio of a running head. This retries what a failed RM control left, and
		 * sends the PRE_MODESET ELD once more when the audio returns: its cleanup bit stays set until then. */
		if (hs->hw_audio_active || hs->hw_audio_cleanup_mask != 0U)
			kms_audio_disable_head(dev, hs, kms_audio_returns(hs, commit->dpy_id, audio_returns));
		/* Reusing commit->dpy_id invalidates any prior disconnect observation. */
		if (commit->dpy_id != 0U)
			kms_dp_clear_disconnected(dev, commit->dpy_id);
		memset(&hs->pending_dsc_plan, 0, sizeof(hs->pending_dsc_plan));
		if (!hs->hw_active && hs->hw_dpy_id != 0 && hs->hw_dpy_id != commit->dpy_id) {
			u32 old_dpy = hs->hw_dpy_id;

			if ((kms_dp_pending_dsc_mask(dev) & old_dpy) != 0U &&
			    !kms_dp_teardown_dsc_gsp(dev, old_dpy)) {
				kms_dp_update_head_cleanup(hs, old_dpy, 0U);
			} else {
				kms_dp_update_head_cleanup(hs, 0U, old_dpy);
			}
			hs->hw_dpy_id = 0;
			hs->hw_disable_cleanup_pending = false;
		} else if (hs->hw_dpy_id == commit->dpy_id) {
			hs->hw_disable_cleanup_pending = false;
		}
		(void)kms_dp_drain_head_pending_mask(dev, hs, commit->dpy_id);
		(void)kms_hdmi_drain_pending_disable(dev, commit->dpy_id);
		sor = kms_assign_sor_gsp(dev, commit->dpy_id, fallback_sor);
		if (sor >= max_sors)
			sor = fallback_sor;
		sor_proto = kms_query_or_protocol_gsp(dev, commit->dpy_id,
						      commit->connector_type, tmds_hz);
		/* Tear down any stale DP DSC state on commit->dpy_id before the HDMI
		 * branch acquires the per-display AUX mutex through Core kickoff. */
		if (!(sor_proto == NVDISP_SOR_PROTO_DP_A || sor_proto == NVDISP_SOR_PROTO_DP_B) &&
		    (kms_dp_pending_dsc_mask(dev) & commit->dpy_id) != 0U) {
			if (!kms_dp_teardown_dsc_gsp(dev, commit->dpy_id)) {
				kms_dp_update_head_cleanup(hs, commit->dpy_id, 0U);
				hs->hw_active = false;
				hs->hw_dsc_enabled = false;
				hs->hw_10bpc = false;
				memset(&hs->hw_dsc_plan, 0, sizeof(hs->hw_dsc_plan));
				return -EIO;
			}
			kms_dp_update_head_cleanup(hs, 0U, commit->dpy_id);
		}
		dp_was_link_down = kms_dp_link_down_test(dev, commit->dpy_id);
		if (commit->connector_type == NV_RS_KMS_CONN_HDMI) {
			link_rc = kms_enable_hdmi_gsp(dev, commit->dpy_id, true, tmds_hz,
						      &hdmi_aux_held);
			if (link_rc == 0) {
				hdmi_enabled_by_commit = true;
				if (sor_proto == NVDISP_SOR_PROTO_HDMI_FRL &&
				    !kms_train_hdmi_frl_gsp(dev, commit->dpy_id, tmds_hz))
					link_rc = -EIO;
			}
		} else if ((commit->connector_type == NV_RS_KMS_CONN_DP ||
			    commit->connector_type == NV_RS_KMS_CONN_EDP) &&
			   (sor_proto == NVDISP_SOR_PROTO_DP_A || sor_proto == NVDISP_SOR_PROTO_DP_B)) {
			/* A passive dual-mode adapter carries TMDS over the physical DP port. */
			if (!kms_train_dp_link_gsp(dev, commit->dpy_id, sor, head,
						   sor_proto, m, pclk_hz, is_10bpc,
						   hs->hw_dsc_enabled, &hs->pending_dsc_plan))
				link_rc = -EIO;
		}
		if (link_rc == 0 && !adopted &&
		    !nvdisp_pb_make_room(core_ctrl, &dev->core_pb, &dev->core_put,
					 hs->pending_dsc_plan.dsc_enabled ? 720U : 400U)) {
			if (dp_was_link_down &&
			    !kms_dp_link_down_test(dev, commit->dpy_id) &&
			    !kms_dp_dpy_owned_by_other_head(dev, hs, commit->dpy_id))
				kms_dp_mark_sleep_restore(dev, commit->dpy_id, true);
			link_rc = -EBUSY;
		}
		if (link_rc != 0) {
			if (hdmi_enabled_by_commit) {
				if (hdmi_aux_held) {
					kms_hdmi_rollback_disable_locked(dev, commit->dpy_id,
									 "commit rollback",
									 link_rc);
				} else if (kms_enable_hdmi_gsp(dev, commit->dpy_id, false, 0ULL,
							       NULL) != 0) {
					dev->hdmi_pending_disable_mask |= commit->dpy_id;
					kms_fail(0, "HDMI display 0x%x: rollback disable failed (rc=%d)",
						 commit->dpy_id, link_rc);
				}
			}
			if (hdmi_aux_held) {
				kms_hdmi_unlock_aux(dev, commit->dpy_id);
				hdmi_aux_held = false;
			}
			if (adopted)
				ca_restore_boot(dev, head, &boot);
			/* Any prior active/pending-detach compressed head was already quiesced
			 * above; tear down any remaining pending sink/FEC cleanup for this display,
			 * and keep its bit armed in hw_pending_cleanup_dpy_mask if rollback fails
			 * without clobbering any other display still queued on this head. */
			kms_dp_record_rollback_cleanup(dev, hs, commit->dpy_id);
			hs->hw_active = false;
			hs->hw_dsc_enabled = false;
			hs->hw_10bpc = false;
			memset(&hs->hw_dsc_plan, 0, sizeof(hs->hw_dsc_plan));
			return link_rc;
		}
		if (secondary_tile > 0) {
			u32 tile = (u32)secondary_tile;

			nvdisp_pb_push1(&dev->core_pb, &dev->core_put, hbase + 0x60U, BIT(tile));
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put, 0x1014U + win * 0x80U, BIT(tile));
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put, 0x6000U + tile * 0x200U,
							(u32)m->hdisplay << 16);
		}
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				NVDISP_CORE_WIN_SET_CTRL_BASE + win * 0x80U, head & 0xfU);
		/* The primary plane advertises packed RGB at 2, 4 and 8 bytes per pixel. */
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				NVDISP_CORE_WIN_SET_CTRL_BASE + NVDISP_CORE_WIN_FMT_BOUNDS_OFF +
				win * 0x80U, is_c57d_plus ? 0x0eU : 0x0003ffffU);
		if (dev->caps.core_channel_class >= 0xc57dU) {
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					NVDISP_CORE_WIN_SET_CTRL_BASE + NVDISP_CORE_WIN_MAX_SCALE_OFF +
					win * 0x80U, NVDISP_SCALE_FACTOR_1X_XY);
		}
		/* C57D+ unscaled viewport: allow ILUT/TMO LUT and two input taps.
		 * At unity scale nvGetMaxPixelsFetchedPerLine is width + 14 + 8. */
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				NVDISP_CORE_WIN_SET_CTRL_BASE + NVDISP_CORE_WIN_USAGE_BOUNDS_OFF +
				win * 0x80U, is_c57d_plus ? 0x10110000U | ((m->hdisplay + 22U) & 0x7fffU)
							  : 0x00120000U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				NVDISP_CORE_SOR_SET_CTRL_BASE + sor * 0x20U,
				((sor_proto & 0xfU) << 8) | (1U << head));
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_CONTROL_OR, ctrl_or);
#ifdef __KERNEL__
		if (dev->ca_boot_dpy && ca_rgb8 && (head == dev->ca_boot_head || ca_multi)) {
			/* NVCA7D_HEAD_SET_DITHER_CONTROL: 8-bit dynamic error accumulation. */
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put, hbase + 0x18U,
							rgb8 && nvdisp_fourcc_is_10bpc(commit->fb_format) ? 0x11U : 0U);
		}
#endif
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_CONTROL, 0U);
		/* [D] VERTICAL_TAPS (2:0) and HORIZONTAL_TAPS (6:4) = TAPS_2, as stock 580.178.04
		 * EvoSetOutputScalerC3 (nvkms-evo3.c) writes for up to two taps; clc37d.h:671-677. */
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_OUTPUT_SCALER, 0x00000011U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_PCLK_CFG, 0U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_DISPLAY_ID0, commit->dpy_id);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_PCLK_FREQ, pclk_lo);
		if (nvdisp_core_is_c9_plus(dev)) {
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_PCLK_FREQ_HI, pclk_hi);
		}
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_PCLK_MAX, pclk_lo);
		if (nvdisp_core_is_c9_plus(dev)) {
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_PCLK_MAX_HI, pclk_hi);
		}
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_MAX_OUT_SCALE, NVDISP_SCALE_FACTOR_1X_XY);
		/* C57D+ and C67D/C77D+: cursor up to 256x256, OLUT allowed, two output
		 * scaler taps. */
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_USAGE_BOUNDS, is_c57d_plus ? 0x1014U : 0x4U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_RASTER_SIZE,
				((m->vtotal & 0x7fffU) << 16) |
				(m->htotal & 0x7fffU));
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_RASTER_SYNC,
				(((sync_h - 1U) & 0x7fffU) << 16) |
				((sync_w - 1U) & 0x7fffU));
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_RASTER_BLK_END,
				(((v_blank_end - 1U) & 0x7fffU) << 16) |
				((h_blank_end - 1U) & 0x7fffU));
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_RASTER_BLK_ST,
				(((v_blank_start - 1U) & 0x7fffU) << 16) |
				((h_blank_start - 1U) & 0x7fffU));
		if (min_idle_lead < 2U) {
			min_idle_lead = 2U;
			min_idle_trail = 1U;
		}
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_MIN_FRAME_IDLE,
				((min_idle_trail & 0x7fffU) << 16) |
				(min_idle_lead & 0x7fffU));
		if (is_c67d_plus) {
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_HBLANK_DELAY, 0U);
		}
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_VP_POINT_IN, 0U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_VP_SIZE_IN, vp);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_VP_OUT_ADJUST, 0U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_VP_SIZE_OUT, vp);
		/* CRC capture is not armed here: the engine appends one 32-byte entry per frame until
		 * capture stops, so an armed head runs past the 4 KiB notifier after 128 frames. */
		kms_hw_push_dsc_core(dev, hbase, &hs->pending_dsc_plan);
		kms_hw_push_cursor_core(dev, hbase, commit);

		ca_independent_core_update(dev, head);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				NVDISP_CORE_UPDATE, 0x1U);
		nvdisp_pb_kickoff(core_ctrl, dev->core_put);
		if (hdmi_aux_held) {
			kms_hdmi_unlock_aux(dev, commit->dpy_id);
			hdmi_aux_held = false;
		}

		hs->hw_active = true;
		hs->hw_detach_pending = false;
		hs->hw_disable_cleanup_pending = false;
		hs->hw_dpy_id = commit->dpy_id;
		kms_dp_update_head_cleanup(hs, 0U, commit->dpy_id);
		{
			u32 oh_idx;

			for (oh_idx = 0; oh_idx < NV_RS_KMS_MAX_HEADS; oh_idx++) {
				struct nv_rs_kms_head_state *oh = &dev->heads[oh_idx];

				if (oh_idx != head) {
					kms_dp_update_head_cleanup(oh, 0U, commit->dpy_id);
					/* SOR_SET_CTRL now names this head alone (stock or.ownerHeadMask). */
					if (oh->hw_sor == sor)
						oh->hw_sor = NVDISP_SOR_NONE;
					if (!oh->hw_active && oh->hw_dpy_id == commit->dpy_id) {
						oh->hw_disable_cleanup_pending = false;
						oh->hw_dpy_id = 0;
					}
				}
			}
		}
		hs->hw_sor = sor;
		hs->hw_sor_proto = sor_proto;
		hs->hw_dsc_enabled = (hs->pending_dsc_plan.dsc_enabled != 0U);
		hs->hw_dsc_plan = hs->pending_dsc_plan;
		hs->hw_mode = commit->mode;
		hs->hw_10bpc = is_10bpc;
		hs->hw_cursor_handle_id = cur_handle_id;
		hs->hw_cursor_w = commit->cursor_w;
		if (dev->caps.is_gsp_rm) {
			if (commit->connector_type == NV_RS_KMS_CONN_HDMI) {
				(void)kms_wait_core_idle_gsp(dev);
				kms_send_hdmi_packets_gsp(dev, commit->dpy_id, head);
			} else if (commit->connector_type == NV_RS_KMS_CONN_DP &&
				   commit->audio_eld_len > 0U) {
				/* Stock 580.178.04 DFP_SET_AUDIO_ENABLE (0x00731150, _nv025303rm)
				 * matches the armed head displayId and DP_SET_AUDIO_MUTESTREAM
				 * (0x00731359, _nv026574rm) requires the SOR to be active (else 0x1f),
				 * so wait for the Core UPDATE to settle before enabling DP audio too. */
				(void)kms_wait_core_idle_gsp(dev);
			}
		}
		kms_audio_enable_head(dev, head, hs, commit);
		(void)kms_rearm_head_vblank_irq(dev, head);
	} else {
		if (cursor_changed) {
			/* Fast Core update for cursor image/enable change without modeset or link retrain. */
			if (!nvdisp_pb_make_room(core_ctrl, &dev->core_pb, &dev->core_put, 64U))
				return -EBUSY;
			kms_hw_push_cursor_core(dev, hbase, commit);
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					NVDISP_CORE_UPDATE, 0x1U);
			nvdisp_pb_kickoff(core_ctrl, dev->core_put);
			hs->hw_cursor_handle_id = cur_handle_id;
			hs->hw_cursor_w = commit->cursor_w;
		}
		if (hs->hw_active) {
			bool want_audio = (commit->audio_eld_len > 0U &&
					   (commit->connector_type == NV_RS_KMS_CONN_HDMI ||
					    commit->connector_type == NV_RS_KMS_CONN_DP));
			if (!want_audio &&
			    (hs->hw_audio_active || hs->hw_audio_cleanup_mask != 0U)) {
				kms_audio_disable_head(dev, hs, false);
			} else if (want_audio &&
				   (!hs->hw_audio_active ||
				    hs->hw_audio_dpy_id != commit->dpy_id ||
				    hs->hw_audio_eld_len != commit->audio_eld_len ||
				    hs->hw_audio_max_freq != commit->audio_max_freq ||
				    memcmp(hs->hw_audio_eld, commit->audio_eld,
					   min_t(u32, commit->audio_eld_len,
						 NV_RS_KMS_ELD_MAX_BYTES)) != 0)) {
				kms_audio_enable_head(dev, head, hs, commit);
			}
		}
	}

	/* 2. Program Window[head] channel surface geometry, format, storage & address (fast flip path). */
	if (will_flip) {
		u32 wh = ((commit->fb_height & 0xffffU) << 16) |
			 (commit->fb_width & 0xffffU);
		bool is_bl = surf.is_block_linear;
		bool is_vid = commit->primary_mem ? (commit->primary_mem->is_vidmem != 0) : false;
		u32 storage;
		u64 addr = is_vid ? (commit->primary_mem->vram_offset + commit->fb_offset)
				  : (commit->primary_dma_addr + commit->fb_offset);

		/* Never emit a Blackwell C9/CA VALID=1 surface descriptor pointing at DMA 0x0.
		 * Video memory offset 0 is a valid address. */
		if (dev->caps.window_channel_class >= 0xc97eU && !is_vid && addr == 0ULL)
			goto out_cursor_imm;

		if (is_bl) {
			storage = surf.log2_gobs_y & 0xfU;
		} else {
			/* Pitch storage: 0x10 on C3/C5 (Volta/Turing), 0x00 on C6+ (Ampere/Ada+). */
			storage = (dev->caps.window_channel_class >= 0xc67eU) ? 0x00U : 0x10U;
		}

		nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
				NVDISP_WIN_SET_SIZE, wh);
		nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
				NVDISP_WIN_SET_STORAGE, storage);
		nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
				NVDISP_WIN_SET_PARAMS, hw_fmt);
		nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
				NVDISP_WIN_SET_PLANAR_STRG0,
				surf.hw_pitch_units & 0x1fffU);
		if (dev->caps.window_channel_class >= 0xc97eU) {
			/* Blackwell C9+ aperture: VIDMEM = 0x4, SYSMEM_COH = 0xc (nvdisp_pushbuf.rs). */
			u32 aperture = is_vid ? 0x4U : 0xcU;
			u32 lo = ((u32)(addr & ~0xfULL)) |
				 (is_bl ? 0x2U : 0x0U) | aperture | 0x1U;
			nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
					NVDISP_WIN_SET_SURF_HI_ISO0, (u32)(addr >> 32));
			nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
					NVDISP_WIN_SET_SURF_LO_ISO0, lo);
		} else if (commit->primary_mem && commit->primary_mem->rm_ctxdma_handle != 0) {
			nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
					NVDISP_WIN_SET_CTX_DMA_ISO0,
					commit->primary_mem->rm_ctxdma_handle);
			nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
					NVDISP_WIN_SET_OFFSET_ISO0,
					(u32)(commit->fb_offset >> 8));
		} else {
			/* Pre-C9 windows take the surface only through a ContextDma; without
			 * one the window keeps scanning out the previous surface. */
			const struct nv_rs_kms_memory *m = commit->primary_mem;

			kms_fail(0, "head %u: flip without ContextDma (vidmem %d, no_scanout %d, pages %d, rm_mem 0x%x, dma 0x%llx): old surface stays",
				 head, is_vid, m ? m->no_scanout : -1, m ? m->pages != NULL : -1,
				 m ? m->rm_mem_handle : 0, (unsigned long long)commit->primary_dma_addr);
		}
		nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
				NVDISP_WIN_SET_POINT_IN0, crop_xy);
		nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
				NVDISP_WIN_SET_CROPPED_SIZE_IN, crop_wh);
		nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
				NVDISP_WIN_SET_SIZE_OUT, crop_wh);
		/* Program NVC37E..NVC97E_SET_PRESENT_CONTROL (0x0308, EvoFlipC3Common):
		 * - async/tearing flip: BEGIN_MODE=IMMEDIATE (1<<4), MIN_PRESENT_INTERVAL=0
		 * - vsync flip:         BEGIN_MODE=NON_TEARING (0),  MIN_PRESENT_INTERVAL=1
		 * UPDATE (0x0200) is always the flip trigger (0x1). */
		nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
				NVDISP_WIN_SET_CONTROL,
				commit->tearing ? NVDISP_WIN_PRESENT_CTRL_IMMEDIATE
						: NVDISP_WIN_PRESENT_CTRL_NON_TEARING);
	} else if (win_off) {
		/* No primary framebuffer: turn the window off (stock EvoFlipC3Common, nvkms-evo3.c).
		 * DRM frees the previous framebuffer after this commit, so the window must let go of it. */
		kms_hw_push_window_off(dev, head);
	}
	if (will_flip || win_off) {
		kms_hw_kick_window_update(dev, head, win_ctrl, win_off);
		/* For immediate tearing flips, defer the window-channel idle wait until
		 * after dev->commit_lock is released so a slow flip on one head does not
		 * block commits on other heads (#1650). A window-off waits there too. */
		if ((commit->tearing || win_off) && out_wait_win_ctrl && out_wait_win_put) {
			*out_wait_win_ctrl = win_ctrl;
			*out_wait_win_put = dev->win_put[head];
		}
	} else if (win_usable && hs->hw_win_off_unconfirmed && out_wait_win_ctrl && out_wait_win_put) {
		/* An earlier wait for the window-off timed out: wait again, or this commit would report success while the
		 * window may still show the old surface. */
		*out_wait_win_ctrl = win_ctrl;
		*out_wait_win_put = dev->win_put[head];
	}

	/* 3. Update CursorImm PIO hotspot position if a hardware cursor is attached. */
out_cursor_imm:
	if (commit->cursor_mem && dev->cursor_ready[head] &&
	    dev->caps.cursor_channel_class != 0)
		kms_hw_cursor_imm_move(dev, head, commit->cursor_x, commit->cursor_y);
	return 0;
}

static int kms_move_cursor(struct nv_rs_kms_device *dev, u32 head, s32 x, s32 y)
{
	struct nv_rs_kms_head_state *hs;

	if (!dev || head >= dev->num_heads)
		return -EINVAL;

	mutex_lock(&nv_rs_kms_lock);
	hs = &dev->heads[head];
	if (!dev->disp_bar0 || !dev->cursor_ready[head] ||
	    dev->caps.cursor_channel_class == 0 ||
	    !hs->hw_active || hs->hw_cursor_handle_id == 0) {
		mutex_unlock(&nv_rs_kms_lock);
		return -EINVAL;
	}
	kms_hw_cursor_imm_move(dev, head, x, y);
	mutex_unlock(&nv_rs_kms_lock);
	return 0;
}

static int kms_commit_head(struct nv_rs_kms_device *dev,
			   const struct nv_rs_kms_head_commit *commit)
{
	struct nv_rs_kms_head_state *hs;
	void __iomem *wait_win_ctrl = NULL;
	u32 wait_win_put = 0, i;
	bool win_off;
	int ret;

	if (!dev || !commit || commit->head >= dev->num_heads)
		return -EINVAL;

	hs = &dev->heads[commit->head];
	mutex_lock(&dev->commit_lock);
	if (dev->h_client != 0U) {
		mutex_lock(&nv_rs_kms_lock);
		kms_dp_adopt_retained_cleanups_locked(dev);
		mutex_unlock(&nv_rs_kms_lock);
	}
	ret = kms_hw_commit_head(dev, commit, &wait_win_ctrl, &wait_win_put);
	win_off = hs->hw_win_off;
	/* A detach keeps the sound device for the audio that this mode set turns on again. It has failed, so remove it. */
	for (i = 0; ret < 0 && commit->enable && i < NV_RS_KMS_MAX_HEADS; i++) {
		if (!dev->heads[i].hw_audio_active && dev->heads[i].hw_audio_cleanup_mask != 0U)
			kms_audio_disable_head(dev, &dev->heads[i], false);
	}
	if (ret == 0) {
		mutex_lock(&nv_rs_kms_lock);
		hs->active = commit->enable;
		hs->dpy_id = commit->dpy_id;
		if (commit->enable) {
			hs->mode = commit->mode;
			kms_virtual_set_period(hs);
			kms_vblank_sem_start(hs);
			hs->flip_seq++;
		}
		mutex_unlock(&nv_rs_kms_lock);
	}
	mutex_unlock(&dev->commit_lock);
	if (ret != 0 || !wait_win_ctrl)
		return ret;
	if (!nvdisp_pb_wait_idle(wait_win_ctrl, wait_win_put) ||
	    (win_off && !nvdisp_win_wait_off(dev, wait_win_ctrl)))
		return kms_fail(-ETIMEDOUT, "head %u: window channel did not go idle%s", commit->head,
				win_off ? " or did not let go of its surface" : "");
	if (win_off) {
		mutex_lock(&dev->commit_lock);
		if (dev->win_put[commit->head] == wait_win_put) /* nothing newer was sent while we waited unlocked */
			hs->hw_win_off_unconfirmed = false;
		mutex_unlock(&dev->commit_lock);
	}
	return 0;
}

static int kms_enable_vblank(struct nv_rs_kms_device *dev, u32 head)
{
	struct nv_rs_kms_head_state *hs;
	unsigned long flags;

	if (!dev || head >= dev->num_heads)
		return -EINVAL;

	hs = &dev->heads[head];
	spin_lock_irqsave(&hs->vblank_work_lock, flags);
	atomic_set(&hs->hw_vblank_seen, 0);
	if (atomic_xchg(&hs->vblank_enabled, 1) == 0 && nv_rs_kms_wq)
		kms_start_vblank_locked(hs);
	spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
	(void)kms_rearm_head_vblank_irq(dev, head);
	return 0;
}

static void kms_disable_vblank(struct nv_rs_kms_device *dev, u32 head)
{
	struct nv_rs_kms_head_state *hs;
	unsigned long flags;

	if (!dev || head >= dev->num_heads)
		return;

	hs = &dev->heads[head];
	/* Use irq-safe spinlock (never sleeping mutex) because DRM core invokes
	 * disable_vblank from its softirq vblank-disable timer with IRQs disabled. */
	spin_lock_irqsave(&hs->vblank_work_lock, flags);
	atomic_set(&hs->vblank_enabled, 0);
	if (atomic_read(&hs->vblank_waiters_count) == 0 && !kms_vblank_sem_active(hs)) {
		if (!dev->gpu_id) {
			hs->virtual_deadline_ns = 0;
			hs->virtual_next_frame_ns = 0;
#if defined(KBUILD_MODNAME) && !defined(NV_RS_GPL_HRTIMER)
			nv_rs_timer_delete(&hs->virtual_timer);
#else
			hrtimer_try_to_cancel(&hs->virtual_timer);
#endif
		}
		cancel_delayed_work(&hs->vblank_work);
	}
	spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
}

/* Waits up to 3 s (NV_EVO_NOTIFIER_SHORT_TIMEOUT_USEC, EvoCheckNotifier), and not past `limit`
 * (jiffies), until `done` holds for word 0 of a notifier the display engine writes; false on
 * timeout (the caller reports it). */
static bool kms_notifier_wait(volatile u32 *word, bool (*done)(u32), unsigned long limit)
{
	unsigned long deadline = jiffies + msecs_to_jiffies(3000);

	if (time_after(deadline, limit))
		deadline = limit;
	while (!done(READ_ONCE(word[0]))) {
		if (time_after(jiffies, deadline))
			return false;
		usleep_range(1000, 2000);
	}
	return true;
}

/* NV_DISP_NOTIFIER__0_STATUS (31:30) FINISHED. */
static bool kms_core_notifier_finished(u32 w)
{
	return (w >> 30) == 2U;
}

/* NVC37D_NOTIFIER_CRC_STATUS_0_DONE (0:0). */
static bool kms_crc_notifier_done(u32 w)
{
	return w & 1U;
}

/* Stock EvoUpdateAndKickOffWithNotifier(sync) (nvEvoSetNotifierC3,
 * nvEvoWaitForCompNotifierC3): mark the core notifier NOT_BEGUN, point SET_CONTEXT_DMA_NOTIFIER at
 * it (C9+: its address, which includes the slot) with SET_NOTIFIER_CONTROL NOTIFY_ENABLE for this one update, kick off, wait for STATUS
 * FINISHED, then put handle 0 back (HW bug 1945716). The push buffer draining only means the
 * engine took the methods; FINISHED means the update latched. As stock UpdateCoreC3, the update
 * writes both interlock words: the channel keeps them, and a window left interlocked by an earlier
 * update would hold this one back. Caller holds commit_lock and has made KMS_CORE_SYNC_BYTES of ring room. */
static bool kms_core_update_sync(struct nv_rs_kms_device *dev, unsigned long limit)
{
	bool c9 = nvdisp_core_is_c9_plus(dev);
	u32 slot = dev->notify_slot;
	volatile u32 *notifier = (volatile u32 *)dev->notify_pb.cpu_va + slot * 4U;
	bool finished;

	WRITE_ONCE(notifier[0], 0U);
	wmb();
	/* stock divergence SD-57: without stock's interrupt (MODE_WRITE_AWAKEN), as the wait below polls */
	if (c9)
		kms_push_notifier_addr_c9(dev, dev->notify_pb.dma_addr + slot * 16U);
	else
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_SET_CONTEXT_DMA_NOTIFIER,
				NV_KMS_H_SYNC_PB_CTX);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_SET_NOTIFIER_CONTROL,
			NVDISP_NOTIFIER_CONTROL_NOTIFY_ENABLE | (c9 ? 0U : slot << 4));
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_SET_INTERLOCK_FLAGS, 0U);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_SET_WINDOW_INTERLOCK_FLAGS, 0U);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_UPDATE, 0x1U);
	nvdisp_pb_kickoff(dev->disp_bar0, dev->core_put);
	finished = kms_notifier_wait(notifier, kms_core_notifier_finished, limit);
	/* This update may still finish later and must not pass for the next one (stock always uses slot 0). */
	if (!finished)
		dev->notify_slot = (slot + 1U) % NVDISP_NOTIFIER_SLOTS;
	if (c9)
		kms_push_notifier_addr_c9(dev, 0U);
	else
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_SET_CONTEXT_DMA_NOTIFIER, 0U);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_SET_NOTIFIER_CONTROL, 0U);
	nvdisp_pb_kickoff(dev->disp_bar0, dev->core_put);
	return finished;
}

/* EvoStopHeadCRC32CaptureC3 (unselect the output, drop the CRC ctxdma) and a synchronous core
 * update; false when the update did not latch in time. */
static bool kms_crc_stop(struct nv_rs_kms_device *dev, u32 hbase, unsigned long limit)
{
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, hbase + NVDISP_HEAD_SET_CRC_CONTROL, 0U);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, hbase + NVDISP_HEAD_SET_CONTEXT_DMA_CRC, 0U);
	return kms_core_update_sync(dev, limit);
}

/* Stock nvReadCRC32Evo: point the head at the CRC notifier and select the output
 * (EvoStartHeadCRC32CaptureC3), one synchronous core update (it produces one entry), then
 * unselect it and drop the notifier (EvoStopHeadCRC32CaptureC3) with a second synchronous update,
 * and wait up to 3 s for STATUS_0 DONE before copying 336 words out. The engine writes STATUS_0
 * only when capture stops, and on nvdisplay it appends one 32-byte entry per frame with no cap
 * for as long as capture stays armed, past the end of the notifier; both updates
 * must therefore complete, a drained push buffer is not enough. C97D+ has no CRC ctxdma method.
 * Caller holds commit_lock. The notifier words are copied by the caller under nv_rs_kms_lock
 * after this returns, so a concurrent close that frees the buffer is observed there. */
static int kms_capture_crc32(struct nv_rs_kms_device *dev, u32 head)
{
	struct nv_rs_kms_head_state *hs = &dev->heads[head];
	u32 hbase = nvdisp_head_base(dev, head);
	volatile u32 *src;
	u32 crc_src;
	bool started, stopped;
	/* commit_lock stalls flips on every head. Stock holds nvkms_lock over the same steps, for at most
	 * three notifier timeouts: start, stop and DONE. The retries below share that budget. */
	unsigned long limit = jiffies + msecs_to_jiffies(3U * 3000U);

	if (nvdisp_core_is_c9_plus(dev))
		return -EOPNOTSUPP;
	if (!dev->disp_bar0 || !dev->hw_channels_ready || !dev->core_pb.cpu_va ||
	    !dev->notify_ready || !hs->hw_active || !hs->crc_notifier_ready ||
	    !hs->crc_notifier_ctxdma || !hs->crc_notifier_buf.cpu_va)
		return -ENODEV;
	/* Worst path: pending stop, start, stop. Each start or stop with its update is 72 bytes. */
	if (!nvdisp_pb_make_room(dev->disp_bar0, &dev->core_pb, &dev->core_put, 216U))
		{
		pr_warn_ratelimited("nvidia_rs_modeset: head %u: no core ring space for CRC capture\n", head);
		return -EBUSY;
	}
	/* stock divergence SD-42: stock logs a lost notification and frees its per-query notifier
	 * (EvoCheckNotifier, nvReadCRC32Evo). Ours is per head and reused, so an unconfirmed stop
	 * is retried here, and capture is not armed again or the notifier cleared until it latches. */
	if (hs->crc_stop_pending) {
		stopped = kms_crc_stop(dev, hbase, limit);
		if (!stopped) {
			pr_warn_ratelimited("nvidia_rs_modeset: head %u: pending CRC stop still not FINISHED; not capturing\n",
					head);
			return -ETIMEDOUT;
		}
		hs->crc_stop_pending = false;
	}
	src = (volatile u32 *)hs->crc_notifier_buf.cpu_va;
	memset(hs->crc_notifier_buf.cpu_va, 0, hs->crc_notifier_buf.size);
	wmb();
	/* PRIMARY_CRC_SF (0x30) for DP, PRIMARY_CRC_SOR(sor) (0x50 + sor) otherwise;
	 * CONTROLLING_CHANNEL = the head's window (win = head). */
	crc_src = (hs->hw_sor_proto == NVDISP_SOR_PROTO_DP_A ||
		   hs->hw_sor_proto == NVDISP_SOR_PROTO_DP_B) ?
		  0x30U : (0x50U + (hs->hw_sor & 0x7U));
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
			hbase + NVDISP_HEAD_SET_CONTEXT_DMA_CRC, hs->crc_notifier_ctxdma);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
			hbase + NVDISP_HEAD_SET_CRC_CONTROL, (crc_src << 12) | (head & 0x1fU));
	started = kms_core_update_sync(dev, limit);
	/* Stop even when the start did not complete: an armed head never stops writing. */
	stopped = kms_crc_stop(dev, hbase, limit);
	hs->crc_stop_pending = !stopped;
	if (!started)
		{
		pr_warn_ratelimited("nvidia_rs_modeset: head %u: CRC start update not FINISHED in time\n", head);
		if (!stopped)
			pr_warn_ratelimited("nvidia_rs_modeset: head %u: CRC stop update not FINISHED in time; capture may still run\n",
					head);
		return -ETIMEDOUT;
	}
	if (!stopped)
		{
		pr_warn_ratelimited("nvidia_rs_modeset: head %u: CRC stop update not FINISHED in time; capture may still run\n",
				head);
		return -ETIMEDOUT;
	}
	if (!kms_notifier_wait(src, kms_crc_notifier_done, limit))
		{
		pr_warn_ratelimited("nvidia_rs_modeset: head %u: CRC notifier not DONE in time (status 0x%08x)\n",
				head, READ_ONCE(src[0]));
		return -ETIMEDOUT;
	}
	return 0;
}

/* True when this head can still supply a CRC notifier. Caller holds nv_rs_kms_lock.
 * `removing` is master's name for the GPU-removal mark (#2000 called it gpu_removed). */
static bool kms_crc32_ready_locked(struct nv_rs_kms_device *dev,
				   struct nv_rs_kms_head_state *hs)
{
	lockdep_assert_held(&nv_rs_kms_lock);
	return !kms_dev_removing_locked(dev) && dev->disp_bar0 &&
	       dev->hw_channels_ready && hs->crc_notifier_ready &&
	       hs->crc_notifier_buf.cpu_va;
}

/* The caller holds a device reference (nv_rs_modeset_get_device_info() took it), so the last put, which frees the CRC
 * notifier, cannot run during the capture below, where nv_rs_kms_lock is not held. */
static int kms_get_crc32(struct nv_rs_kms_device *dev, u32 head,
			 u32 *comp_crc, u32 *rg_crc, u32 *out_crc)
{
	struct nv_rs_kms_head_state *hs;
	const u32 *src;
	u32 *words;
	int i, rc;

	if (!dev || head >= dev->num_heads)
		return -EINVAL;
	if (comp_crc)
		*comp_crc = 0;
	if (rg_crc)
		*rg_crc = 0;
	if (out_crc)
		*out_crc = 0;
	hs = &dev->heads[head];
	words = kmalloc_array(336u, sizeof(u32), GFP_KERNEL);
	if (!words)
		return -ENOMEM;
	/* Capture waits for Core completion, which is too slow to hold nv_rs_kms_lock.
	 * Validate and copy the notifier under that lock; commit_lock serializes the
	 * Core submissions with modesets. Lock order: commit_lock -> nv_rs_kms_lock. */
	mutex_lock(&dev->commit_lock);
	mutex_lock(&nv_rs_kms_lock);
	if (!dev->disp_bar0 || !dev->hw_channels_ready ||
	    kms_dev_removing_locked(dev)) {
		mutex_unlock(&nv_rs_kms_lock);
		mutex_unlock(&dev->commit_lock);
		kfree(words);
		return -ENODEV;
	}
	if (nvdisp_core_is_c9_plus(dev)) {
		rc = READ_ONCE(hs->hw_active) ? -EOPNOTSUPP : -ENODEV;
		mutex_unlock(&nv_rs_kms_lock);
		mutex_unlock(&dev->commit_lock);
		kfree(words);
		return rc;
	}
	if (!hs->crc_notifier_ready || !hs->crc_notifier_buf.cpu_va) {
		mutex_unlock(&nv_rs_kms_lock);
		mutex_unlock(&dev->commit_lock);
		kfree(words);
		return -ENODEV;
	}
	mutex_unlock(&nv_rs_kms_lock);
	rc = kms_capture_crc32(dev, head);
	mutex_lock(&nv_rs_kms_lock);
	if (rc == 0) {
		if (!kms_crc32_ready_locked(dev, hs)) {
			rc = -ENODEV;
		} else {
			src = (const u32 *)hs->crc_notifier_buf.cpu_va;
			rmb();
			for (i = 0; i < 336; i++)
				words[i] = READ_ONCE(src[i]);
		}
	}
	mutex_unlock(&nv_rs_kms_lock);
	mutex_unlock(&dev->commit_lock);
	if (rc == 0)
		rc = nv_rs_nvkms_decode_crc32_notifier(words, comp_crc, rg_crc, out_crc);
	kfree(words);
	return rc;
}

/* ---- Semaphore Surface Explicit Sync Engine ---- */

static struct nv_rs_kms_semsurf *kms_semsurf_create(struct nv_rs_kms_device *dev,
						    u64 size)
{
	struct nv_rs_kms_semsurf *ss;
	u64 count;

	(void)dev;
	if (size < sizeof(u64))
		size = PAGE_SIZE;
	count = min_t(u64, size / sizeof(u64), 4096ULL);

	ss = kzalloc(sizeof(*ss), GFP_KERNEL);
	if (!ss)
		return NULL;
	ss->values = kvcalloc(count, sizeof(u64), GFP_KERNEL);
	if (!ss->values) {
		kfree(ss);
		return NULL;
	}
	ss->count = count;
	spin_lock_init(&ss->lock);
	INIT_LIST_HEAD(&ss->waiters);
	return ss;
}

static void kms_semsurf_destroy(struct nv_rs_kms_device *dev,
				struct nv_rs_kms_semsurf *ss);

static struct nv_rs_kms_semsurf *kms_semsurf_import(struct nv_rs_kms_device *dev,
						    u32 rm_client, u32 rm_object,
						    u64 size)
{
	struct nv_rs_kms_semsurf *ss;

	ss = kms_semsurf_create(dev, size);
	if (!ss)
		return NULL;
	if (rm_client != 0 || rm_object != 0) {
		u32 h_dup;
		u32 ref_mem[2] = { 0, 0 };

		if (!dev || !dev->h_client || rm_client == 0 || rm_object == 0 ||
		    rm_client == dev->h_client) {
			kms_semsurf_destroy(dev, ss);
			return NULL;
		}
		h_dup = 0x000b0000U +
			((u32)atomic64_inc_return(&nv_rs_kms_handle_gen) & 0xffffU);
		/* Exact `nvKmsKapiImportSemaphoreSurface` sequence:
		 * 1. DupObject (0x37) the user's 0x00da NV_SEMAPHORE_SURFACE under h_subdevice
		 *    (RM enforces requester share policy on non-modeset source clients).
		 * 2. NV_SEMSURF_CTRL_CMD_REF_MEMORY (0x00da0001, 8 bytes) to verify class 0x00da
		 *    and acquire backing memory handles. */
		if (kms_rm_dup(dev->h_client, NV_KMS_H_SUBDEVICE, h_dup,
			       rm_client, rm_object, 0) != 0) {
			kms_semsurf_destroy(dev, ss);
			return NULL;
		}
		ss->rm_client = dev->h_client;
		ss->rm_semsurf_handle = h_dup;
		if (kms_rm_control(dev->h_client, h_dup, NV_SEMSURF_CMD_REF_MEMORY,
				   ref_mem, sizeof(ref_mem)) != 0) {
			kms_semsurf_destroy(dev, ss);
			return NULL;
		}
		ss->rm_sem_mem_handle = ref_mem[0];
		ss->rm_max_mem_handle = ref_mem[1];
	}
	return ss;
}

static void kms_semsurf_waiter_put(struct nv_rs_kms_semsurf_waiter *w)
{
	if (w && refcount_dec_and_test(&w->refs))
		kfree(w);
}

static void kms_semsurf_rm_callback_ex(void *arg, void *data, u32 h_event,
				       u32 data_val, u32 status)
{
	struct nv_rs_kms_semsurf_waiter *w = arg;
	struct nv_rs_kms_semsurf *ss;
	nv_rs_kms_semsurf_cb_t cb = NULL;
	void *ctx = NULL;
	unsigned long flags;

	(void)data;
	(void)h_event;
	(void)data_val;

	if (w)
		nv_rs_trace_semsurf(NV_RS_SEMSURF_WAITER_FIRE, w->ss ? w->ss->rm_semsurf_handle : 0,
				    w->index, w->wait_value, w->id, (s32)status);
	if (!w || !w->ss)
		return;
	ss = w->ss;
	spin_lock_irqsave(&ss->lock, flags);
	if (w->armed) {
		w->armed = false;
		list_del_init(&w->link);
		cb = w->cb;
		ctx = w->ctx;
	}
	spin_unlock_irqrestore(&ss->lock, flags);

	/* RM reports a status only for a waiter it gives up because the GPU goes away (stock divergence SD-181). */
	if (cb)
		cb(ctx, status ? -ENODEV : 0);
	kms_semsurf_waiter_put(w);
}

static void kms_semsurf_destroy(struct nv_rs_kms_device *dev,
				struct nv_rs_kms_semsurf *ss)
{
	struct nv_rs_kms_semsurf_waiter *w, *tmp;
	LIST_HEAD(pending);
	unsigned long flags;

	if (!ss)
		return;

	/* Free the RM 0x00da object BEFORE freeing waiters/ss: kms_rm_free()
	 * purges queued kernel callbacks and waits for any in-flight callback
	 * on this handle to return, preventing use-after-free. */
	if (dev && ss->rm_client != 0) {
		if (ss->rm_semsurf_handle)
			kms_rm_free(ss->rm_client, NV_KMS_H_SUBDEVICE, ss->rm_semsurf_handle);
		if (ss->rm_max_mem_handle &&
		    ss->rm_max_mem_handle != ss->rm_sem_mem_handle)
			kms_rm_free(ss->rm_client, NV_KMS_H_DEVICE, ss->rm_max_mem_handle);
		if (ss->rm_sem_mem_handle)
			kms_rm_free(ss->rm_client, NV_KMS_H_DEVICE, ss->rm_sem_mem_handle);
	}

	spin_lock_irqsave(&ss->lock, flags);
	list_splice_init(&ss->waiters, &pending);
	spin_unlock_irqrestore(&ss->lock, flags);

	list_for_each_entry_safe(w, tmp, &pending, link) {
		list_del_init(&w->link);
		kms_semsurf_waiter_put(w);
	}
	kvfree(ss->values);
	kfree(ss);
}

static int kms_semsurf_read(struct nv_rs_kms_semsurf *ss, u64 index, u64 *value)
{
	unsigned long flags;

	if (!ss)
		return -EINVAL;
	if (ss->rm_client != 0U && ss->rm_semsurf_handle != 0U)
		return nv_rs_modeset_read_semsurf(ss->rm_client, ss->rm_semsurf_handle, index, value);
	if (index >= ss->count)
		return -EINVAL;
	spin_lock_irqsave(&ss->lock, flags);
	*value = ss->values[index];
	spin_unlock_irqrestore(&ss->lock, flags);
	return 0;
}

/* Sort software advances by threshold ahead of the FIFO of ordinary
 * callbacks. The subsequence for any index is then monotonic, so even
 * reverse-armed chains need only one pass with interrupts disabled.
 */
static void kms_semsurf_link_local(struct nv_rs_kms_semsurf *ss,
				   struct nv_rs_kms_semsurf_waiter *w)
{
	struct nv_rs_kms_semsurf_waiter *pos, *tmp;
	struct list_head *before = &ss->waiters;

	if (w->post) {
		struct nv_rs_kms_semsurf_waiter *last = ss->last_advance;

		/* Monotonic submissions append directly, before callbacks. */
		if (!last || last->wait_value <= w->wait_value) {
			before = last ? last->link.next : ss->waiters.next;
			ss->last_advance = w;
		} else {
			list_for_each_entry_safe(pos, tmp, &ss->waiters, link) {
				if (pos->wait_value > w->wait_value) {
					before = &pos->link;
					break;
				}
			}
		}
	}
	list_add_tail(&w->link, before);
}

static void kms_semsurf_unlink_local(struct nv_rs_kms_semsurf *ss,
				     struct nv_rs_kms_semsurf_waiter *w)
{
	if (ss->last_advance == w)
		ss->last_advance = w->link.prev == &ss->waiters ? NULL :
			container_of(w->link.prev, struct nv_rs_kms_semsurf_waiter, link);
	w->armed = false;
	list_del_init(&w->link);
}

/* Enter with ss->lock held and release it before notifying callbacks. */
static void kms_semsurf_publish_unlock(struct nv_rs_kms_semsurf *ss, u64 index,
				       u64 value, unsigned long flags)
{
	struct nv_rs_kms_semsurf_waiter *w, *tmp;
	LIST_HEAD(ready);

	list_for_each_entry_safe(w, tmp, &ss->waiters, link) {
		if (w->index != index || value < w->wait_value)
			continue;
		if (w->post > value)
			value = w->post;
		kms_semsurf_unlink_local(ss, w);
		list_add_tail(&w->link, &ready);
	}
	ss->values[index] = value;
	spin_unlock_irqrestore(&ss->lock, flags);

	list_for_each_entry_safe(w, tmp, &ready, link) {
		nv_rs_kms_semsurf_cb_t cb = w->cb;
		void *ctx = w->ctx;

		list_del_init(&w->link);
		kms_semsurf_waiter_put(w);
		if (cb)
			cb(ctx, 0);
	}
}

static int kms_semsurf_signal(struct nv_rs_kms_semsurf *ss, u64 index, u64 value)
{
	unsigned long flags;

	if (!ss)
		return -EINVAL;

	if (ss->rm_client != 0U && ss->rm_semsurf_handle != 0U) {
		u64 params[2] = { index, value };
		u32 st = kms_rm_control(ss->rm_client, ss->rm_semsurf_handle,
					NV_SEMSURF_CMD_SET_VALUE,
					params, sizeof(params));
		nv_rs_trace_semsurf(NV_RS_SEMSURF_SET_VALUE, ss->rm_semsurf_handle, index, value, 0,
				    (s32)st);
		if (st == NV_ERR_BUSY_RETRY)
			return -EAGAIN;
		if (st != 0U)
			return -EIO;
		return 0;
	}

	if (index >= ss->count)
		return -EINVAL;

	spin_lock_irqsave(&ss->lock, flags);
	kms_semsurf_publish_unlock(ss, index, value, flags);
	return 0;
}

static int kms_semsurf_arm(struct nv_rs_kms_semsurf *ss,
				       u64 index, u64 wait_value, u64 post,
				       nv_rs_kms_semsurf_cb_t cb, void *ctx,
				       struct nv_rs_kms_semsurf_waiter **out_waiter)
{
	struct nv_rs_kms_semsurf_waiter *w;
	unsigned long flags;
	unsigned long id;
	bool rm_backed;

	if (!ss || !out_waiter)
		return -EINVAL;
	rm_backed = (ss->rm_client != 0U && ss->rm_semsurf_handle != 0U);
	if (!rm_backed && index >= ss->count)
		return -EINVAL;
	*out_waiter = NULL;

	w = kzalloc(sizeof(*w), GFP_KERNEL);
	if (!w)
		return -ENOMEM;

	do {
		id = (unsigned long)atomic_long_inc_return(&nv_rs_kms_waiter_id_gen);
	} while (id == 0);

	INIT_LIST_HEAD(&w->link);
	w->ss = ss;
	w->id = id;
	w->index = index;
	w->wait_value = wait_value;
	w->post = post;
	w->cb = cb;
	w->ctx = ctx;
	w->armed = true;
	w->rm_backed = rm_backed;

	if (rm_backed) {
		u64 params[4];
		u32 st;

		/* Ref 1: RM callback/list ownership. Ref 2: local register_waiter
		 * ownership so an immediate callback on another CPU cannot free w
		 * before we inspect st below. */
		refcount_set(&w->refs, 2);
		w->kcb.func = kms_semsurf_rm_callback_ex;
		w->kcb.arg = w;

		spin_lock_irqsave(&ss->lock, flags);
		list_add_tail(&w->link, &ss->waiters);
		spin_unlock_irqrestore(&ss->lock, flags);

		*out_waiter = (struct nv_rs_kms_semsurf_waiter *)(uintptr_t)id;
		params[0] = index;
		params[1] = wait_value;
		params[2] = post;
		params[3] = (u64)(uintptr_t)&w->kcb;
		st = kms_rm_control(ss->rm_client, ss->rm_semsurf_handle,
				    NV_SEMSURF_CMD_REGISTER_WAITER,
				    params, sizeof(params));
		nv_rs_trace_semsurf(NV_RS_SEMSURF_WAITER_REGISTER, ss->rm_semsurf_handle, index,
				    wait_value, id, (s32)st);
		if (st == 0U) {
			kms_semsurf_waiter_put(w); /* Drop local ref; RM owns remaining ref. */
			return 0;
		}

		/* Not registered in RM (already signaled or error): unlink & free. */
		*out_waiter = NULL;
		spin_lock_irqsave(&ss->lock, flags);
		if (w->armed) {
			w->armed = false;
			list_del_init(&w->link);
		}
		spin_unlock_irqrestore(&ss->lock, flags);
		kms_semsurf_waiter_put(w); /* Drop RM/list ref. */
		kms_semsurf_waiter_put(w); /* Drop local ref. */

		if (st == NV_RM_STATUS_ALREADY_SIGNALLED)
			return 1;
		if (post && st == NV_ERR_NO_MEMORY)
			return -ENOMEM;
		if (st == NV_ERR_BUSY_RETRY)
			return -EAGAIN;
		return -EIO;
	}

	refcount_set(&w->refs, 1);
	spin_lock_irqsave(&ss->lock, flags);
	if (ss->values[index] >= wait_value) {
		if (post > ss->values[index]) {
			kfree(w);
			kms_semsurf_publish_unlock(ss, index, post, flags);
			return 1;
		}
		spin_unlock_irqrestore(&ss->lock, flags);
		kfree(w);
		return 1; /* Already signaled. */
	}
	*out_waiter = (struct nv_rs_kms_semsurf_waiter *)(uintptr_t)id;
	kms_semsurf_link_local(ss, w);
	spin_unlock_irqrestore(&ss->lock, flags);

	return 0;
}

static int kms_semsurf_register_waiter(struct nv_rs_kms_semsurf *ss,
				       u64 index, u64 wait_value,
				       nv_rs_kms_semsurf_cb_t cb, void *ctx,
				       struct nv_rs_kms_semsurf_waiter **out_waiter)
{
	return kms_semsurf_arm(ss, index, wait_value, 0, cb, ctx, out_waiter);
}

/* Use a distinct callback identity even for automatic advances. Other
 * imports can keep the same RM surface alive after our last handle closes.
 */
int nv_rs_kms_semsurf_advance(struct nv_rs_kms_semsurf *ss, u64 index,
			      u64 pre, u64 post)
{
	struct nv_rs_kms_semsurf_waiter *cookie;
	int ret;

	if (pre >= post)
		return -EINVAL;
	ret = kms_semsurf_arm(ss, index, pre, post, NULL, NULL, &cookie);
	return ret == 1 ? 0 : ret;
}
EXPORT_SYMBOL(nv_rs_kms_semsurf_advance);

static bool kms_semsurf_cancel_waiter(struct nv_rs_kms_semsurf *ss,
				      struct nv_rs_kms_semsurf_waiter *waiter)
{
	struct nv_rs_kms_semsurf_waiter *w, *tmp, *matched = NULL;
	unsigned long target_id = (unsigned long)(uintptr_t)waiter;
	unsigned long flags;
	u64 index = 0, wait_value = 0, notify_handle = 0;
	bool rm_backed = false;

	if (!ss || target_id == 0)
		return false;

	spin_lock_irqsave(&ss->lock, flags);
	list_for_each_entry_safe(w, tmp, &ss->waiters, link) {
		if (w->id == target_id && w->armed) {
			matched = w;
			rm_backed = w->rm_backed;
			if (rm_backed) {
				refcount_inc(&w->refs);
				index = w->index;
				wait_value = w->wait_value;
				notify_handle = (u64)(uintptr_t)&w->kcb;
			} else {
				kms_semsurf_unlink_local(ss, w);
			}
			break;
		}
	}
	spin_unlock_irqrestore(&ss->lock, flags);

	if (!matched)
		return false;

	if (!rm_backed) {
		kms_semsurf_waiter_put(matched);
		return true;
	}

	{
		u64 params[3] = { index, wait_value, notify_handle };
		u32 st;
		bool canceled = false;

		/* Keep the lookup ref across a claimed write. A rolled-back write
		 * can then be removed, without waiting for a future KCB. */
		for (;;) {
			st = kms_rm_control(ss->rm_client, ss->rm_semsurf_handle,
					    NV_SEMSURF_CMD_UNREGISTER_WAITER,
					    params, sizeof(params));
			if (!matched->post || st != NV_ERR_BUSY_RETRY)
				break;
			usleep_range(50, 100);
		}

		if (st == 0U) {
			spin_lock_irqsave(&ss->lock, flags);
			if (matched->armed) {
				matched->armed = false;
				list_del_init(&matched->link);
				canceled = true;
			}
			spin_unlock_irqrestore(&ss->lock, flags);
			if (canceled)
				kms_semsurf_waiter_put(matched); /* Drop RM/list ref. */
		} else if (matched->post && st == 0x57U /* NV_ERR_OBJECT_NOT_FOUND */) {
			/* The write is retired. RM still owns the callback reference. */
			spin_lock_irqsave(&ss->lock, flags);
			matched->post = 0;
			spin_unlock_irqrestore(&ss->lock, flags);
		}
		kms_semsurf_waiter_put(matched); /* Drop temporary lookup ref. */
		return canceled;
	}
}

/* The caller has drained all producers for this handle generation. */
bool nv_rs_kms_semsurf_cancel_advances(struct nv_rs_kms_semsurf *ss)
{
	struct nv_rs_kms_semsurf_waiter *w, *tmp;
	unsigned long flags, id, failed = 0;

	while (ss) {
		id = 0;
		spin_lock_irqsave(&ss->lock, flags);
		list_for_each_entry_safe(w, tmp, &ss->waiters, link) {
			if (w->armed && w->post) {
				id = w->id;
				break;
			}
		}
		spin_unlock_irqrestore(&ss->lock, flags);
		if (!id)
			break;
		if (id == failed)
			return false;
		if (!kms_semsurf_cancel_waiter(ss,
				(struct nv_rs_kms_semsurf_waiter *)(uintptr_t)id))
			failed = id;
	}
	return true;
}
EXPORT_SYMBOL(nv_rs_kms_semsurf_cancel_advances);

/* Resolve and latch a KMS device's permission-table RM device key once so
 * kms_grant_permissions and kms_revoke_permissions always address the exact
 * same key across the lifetime of `dev`. The enumeration index is the key only
 * of a clientless software device that never attached to RM (`!rm_open &&
 * h_client == 0`, stock divergence SD-242); any failed or invalid query on an
 * RM-attached device is refused, not latched. */
static int kms_device_perm_rm_inst(struct nv_rs_kms_device *dev, u32 *out_inst)
{
	u32 resolved = 0;
	int rc;

	if (!dev || !out_inst)
		return -EINVAL;
	if (smp_load_acquire(&dev->perm_rm_inst_latched)) {
		*out_inst = READ_ONCE(dev->perm_rm_inst);
		return 0;
	}
	rc = kms_rm_query_device_instance(dev->h_client, dev->gpu_id, &resolved, NULL);
	if (rc != 0) {
		if (rc != -ENODATA || dev->h_client != 0 || dev->rm_open)
			return rc;
		/* stock divergence SD-242: clientless software KMS devices (!dev->rm_open)
		 * never attach to RM, so key permissions by enumeration index. */
		rc = kms_find_device_instance_strict(dev->gpu_id, &resolved);
		if (rc != 0)
			return rc;
	}
	mutex_lock(&nv_rs_modeset_owner_lock);
	if (!dev->perm_rm_inst_latched) {
		WRITE_ONCE(dev->perm_rm_inst, resolved);
		smp_store_release(&dev->perm_rm_inst_latched, true);
	}
	*out_inst = dev->perm_rm_inst;
	mutex_unlock(&nv_rs_modeset_owner_lock);
	return 0;
}

/* Check already-live KMS devices whose RM attachment (`rm_open`), active RM
 * client (`h_client != 0`), and RM-verified latched `perm_rm_inst` are pinned,
 * avoiding a temporary RM root client when opening an additional handle to an
 * active KMS session while ignoring clientless enumeration-latched devices. */
static bool kms_live_gpu_id_for_rm_instance(u32 rm_device_id, u32 *out_gpu_id)
{
	struct nv_rs_kms_device *existing;
	bool found = false;

	mutex_lock(&nv_rs_kms_lock);
	list_for_each_entry(existing, &nv_rs_kms_devices, link) {
		if (existing->gpu_id != 0U && existing->refcount > 0U &&
		    !existing->removing && !existing->is_placeholder &&
		    existing->rm_open && existing->h_client != 0U &&
		    smp_load_acquire(&existing->perm_rm_inst_latched) &&
		    READ_ONCE(existing->perm_rm_inst) == rm_device_id) {
			*out_gpu_id = existing->gpu_id;
			found = true;
			break;
		}
	}
	mutex_unlock(&nv_rs_kms_lock);
	return found;
}

/* Open `gpu_id` and require a pinned RM attachment (`dev->rm_open`) plus a live
 * RM client (`dev->h_client != 0`) whose pinned `deviceInstance` matches
 * `rm_device_id`, failing closed if attachment churned, was never pinned, or
 * root-client creation failed. On the SD-242 sole-GPU fallback
 * (`allow_offline_mock`), a pure clientless offline device
 * (`!rm_open && h_client == 0`) is permitted, while any device with `rm_open`
 * or `h_client != 0` must be fully pinned and match `rm_device_id`. */
static int kms_open_verified_rm_device(u32 gpu_id, u32 rm_device_id,
				       bool allow_offline_mock,
				       struct nv_rs_kms_device **out_dev)
{
	u32 pinned_inst = 0;
	int rc = kms_open_device(gpu_id, out_dev);

	if (rc != 0 || !*out_dev)
		return rc;
	if (allow_offline_mock && !(*out_dev)->rm_open && (*out_dev)->h_client == 0U)
		return 0;
	if (!(*out_dev)->rm_open || (*out_dev)->h_client == 0U ||
	    kms_device_perm_rm_inst(*out_dev, &pinned_inst) != 0 ||
	    pinned_inst != rm_device_id) {
		kms_close_device(*out_dev);
		*out_dev = NULL;
		return -ENODEV;
	}
	return 0;
}

static void kms_free_or_retain_temp_root(u32 h_client,
					 struct nv_rs_kms_retained_session *ret)
{
	u32 tries;

	for (tries = 0; tries < 8U; tries++) {
		if (kms_rm_free_confirmed(h_client, 0, h_client)) {
			kfree(ret);
			return;
		}
		usleep_range(1000, 2000);
	}
	pr_warn("nvidia_rs_modeset: temporary root RM FREE unconfirmed for client 0x%x; retaining for later teardown\n",
		h_client);
	INIT_LIST_HEAD(&ret->link);
	INIT_LIST_HEAD(&ret->retiring_link);
	INIT_LIST_HEAD(&ret->retained_mem_list);
	ret->seq = (u64)atomic64_inc_return(&nv_rs_retire_seq_gen);
	ret->gpu_id = 0U;
	ret->h_client = h_client;
	mutex_lock(&nv_rs_kms_lock);
	list_add_tail(&ret->link, &nv_rs_retained_session_list);
	mutex_unlock(&nv_rs_kms_lock);
}

/* The enumerated GPU whose RM deviceInstance is `rm_device_id`, asked through a
 * root client of its own because no device session exists before the open.
 * Matches stock 580.178.04 nv-modeset-kernel.o_binary _nv003166kms
 * (.text+0x62e47..0x62f5b) and 620.85.02 nvRmAllocDeviceEvo (.text+0x89567..0x8969a).
 *
 * Returns 0 on match (`*out_gpu_id` set), -ENOENT when RM answered 0x00000205
 * validly for at least one attached GPU without matching `rm_device_id`,
 * -EPROTO if RM returned an out-of-range deviceInstance (>= NV_RS_KMS_MAX_GPUS),
 * -ENODATA when no GPU answered 0x00000205 (or 0 GPUs enumerated), -ENOMEM if
 * preallocating the fallback retention record failed, and -EIO if allocating
 * the temporary root client failed. */
static int kms_gpu_id_for_rm_instance(const u32 *gpu_ids, u32 count,
				      u32 rm_device_id, u32 *out_gpu_id)
{
	struct nv_rs_kms_retained_session *ret;
	u32 h_client = 0;
	u32 i;
	int rc = -ENODATA;

	if (count == 0)
		return -ENODATA;
	kms_retire_retained_sessions(0U, true);
	ret = kzalloc(sizeof(*ret), GFP_KERNEL);
	if (!ret)
		return -ENOMEM;
	if (kms_rm_alloc_root(&h_client) != 0 || h_client == 0) {
		kfree(ret);
		return -EIO;
	}
	for (i = 0; i < count; i++) {
		u32 inst = 0;
		int qrc = kms_rm_query_device_instance(h_client, gpu_ids[i], &inst, NULL);

		if (qrc == 0) {
			rc = -ENOENT;
			if (inst == rm_device_id) {
				*out_gpu_id = gpu_ids[i];
				rc = 0;
				break;
			}
		} else if (qrc != -ENODATA) {
			rc = qrc;
			break;
		}
	}
	kms_free_or_retain_temp_root(h_client, ret);
	return rc;
}

static int kms_open_for_rm_device(u32 rm_device_id,
				  struct nv_rs_kms_device **out_dev)
{
	u32 gpu_ids[NV_RS_KMS_MAX_GPUS];
	u32 count;
	u32 gpu_id = 0;
	int match_rc;

	if (!out_dev)
		return -EINVAL;
	*out_dev = NULL;

	if (kms_live_gpu_id_for_rm_instance(rm_device_id, &gpu_id))
		return kms_open_verified_rm_device(gpu_id, rm_device_id, false, out_dev);

	count = kms_enumerate_gpus(gpu_ids, NV_RS_KMS_MAX_GPUS);
	/* A client names its device by RM's deviceInstance (stock 580.178.04
	 * _nv003166kms .text+0x62e47..0x62fd3; 620.85.02 nvRmAllocDeviceEvo), the
	 * number the grant paths key by (kms_grant_permissions) and the display
	 * session binds its 0x0080 device to. Where RM answers for at least one
	 * GPU that number decides (-ENOENT if unmatched, -EPROTO if invalid), and
	 * the opened device re-verifies its pinned rm_open + instance. When RM
	 * answers for none (-ENODATA), index 0 stands in only for a sole
	 * enumerated clientless offline GPU (stock divergence SD-242; any RM
	 * session created by the open still verifies pinned rm_open + instance 0),
	 * while any nonzero sole-GPU request, multi-GPU -ENODATA, invalid RM
	 * response, or root-client error fails closed; only count == 0 reaches
	 * virtual_display. */
	match_rc = kms_gpu_id_for_rm_instance(gpu_ids, count, rm_device_id, &gpu_id);
	if (match_rc == 0)
		return kms_open_verified_rm_device(gpu_id, rm_device_id, false, out_dev);
	if (match_rc != -ENODATA)
		return match_rc;
	/* stock divergence SD-242 */
	if (count == 1 && rm_device_id == 0)
		return kms_open_verified_rm_device(gpu_ids[0], 0U, true, out_dev);
	if (count != 0)
		return -ENODATA;
	if (!virtual_display)
		return 0;

	if (kms_open_device(0U, out_dev) != 0)
		*out_dev = NULL;
	return 0;
}

static int kms_publish_perm_grant_fd(s32 fd, u64 owner_id, u32 owner_dev_handle,
				     u32 rm_dev_id, u32 gpu_id, u32 perm_type,
				     const u8 *payload);

static int kms_grant_permissions(struct nv_rs_kms_device *dev, u64 issuer_id,
				 s32 fd, u32 dpy_id, u32 type)
{
	u8 payload[128];
	u32 eff_dpy = dpy_id ? dpy_id : 1u;
	u32 rm_inst = 0;
	int rc;

	/* Stock 580.178.04 nvidia-drm-drv.c:1375 admits MODESET (2) and SUB_OWNER (3)
	 * on DRM_IOCTL_NVIDIA_GRANT_PERMISSIONS (NV_DRM_PERMISSIONS_TYPE_MODESET/SUB_OWNER). */
	if (!dev || issuer_id == 0 || fd < 0 || (type != 2U && type != 3U))
		return -EINVAL;
	rc = kms_device_perm_rm_inst(dev, &rm_inst);
	if (rc != 0)
		return rc;
	memset(payload, 0, sizeof(payload));
	if (type == 2U) {
		u32 h;

		for (h = 0; h < 4U; h++)
			memcpy(payload + h * sizeof(eff_dpy), &eff_dpy, sizeof(eff_dpy));
	} else {
		memcpy(payload, &eff_dpy, sizeof(eff_dpy));
	}
	return kms_publish_perm_grant_fd(fd, issuer_id, 1u, rm_inst,
					 dev->gpu_id, type, payload);
}

static int kms_revoke_permissions(struct nv_rs_kms_device *dev, u64 issuer_id,
				  u32 dpy_id, u32 type)
{
	u32 rm_inst = 0;
	int rc;

	if (!dev || issuer_id == 0 || (type != 2U && type != 3U))
		return -EINVAL;
	rc = kms_device_perm_rm_inst(dev, &rm_inst);
	if (rc != 0)
		return rc;
	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_perm_revoke(issuer_id, rm_inst, 1u << type, dpy_id);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	return rc;
}

static void kms_release_issuer_permissions(u64 issuer_id)
{
	if (issuer_id == 0)
		return;
	mutex_lock(&nv_rs_modeset_owner_lock);
	nv_rs_nvkms_state_rel_file(issuer_id);
	mutex_unlock(&nv_rs_modeset_owner_lock);
}

static void kms_set_drm_master(u32 gpu_id, u32 pid, u64 start_time)
{
	nv_rs_gpu_nice_set_drm_master(gpu_id, pid, start_time);
}

/* The operations of the DRM module that reach the GPU keep it awake meanwhile, or bring it back first
 * (../nvidia/idle_power.h). The others use host state only, or need a lit head, which keeps the GPU awake
 * (kms_idle_blockers). semsurf_read may not sleep: a fence that waits is read again after the wake-up. All but those that
 * free something fail when the GPU is not back. */

static int kms_wake(struct nv_rs_kms_device *dev, u32 *awake)
{
	*awake = 0;
	return dev ? nv_rs_idle_enter_gpu(dev->gpu_id, awake) : 0;
}

static int kms_awake_query_connectors(struct nv_rs_kms_device *dev,
		struct nv_rs_kms_connector_info *out_conns, u32 max_conns, u32 *out_count)
{
	u32 awake;
	int result = kms_wake(dev, &awake) ? -EIO :
		kms_query_connectors(dev, out_conns, max_conns, out_count);

	nv_rs_idle_put_all(awake);
	return result;
}

static int kms_awake_get_edid(struct nv_rs_kms_device *dev, u32 dpy_id, u8 *buf, u32 buf_len,
		u32 *out_len)
{
	u32 awake;
	int result = kms_wake(dev, &awake) ? -EIO :
		kms_get_edid(dev, dpy_id, buf, buf_len, out_len);

	nv_rs_idle_put_all(awake);
	return result;
}

static struct nv_rs_kms_memory *kms_awake_alloc_memory(struct nv_rs_kms_device *dev, u64 size,
		u8 block_linear, u8 compressible, u32 flags)
{
	u32 awake;
	struct nv_rs_kms_memory *result = kms_wake(dev, &awake) ? NULL :
		kms_alloc_memory(dev, size, block_linear, compressible, flags);

	nv_rs_idle_put_all(awake);
	return result;
}

static struct nv_rs_kms_memory *kms_awake_import_memory(struct nv_rs_kms_device *dev,
		u64 handle_id, u64 size)
{
	u32 awake;
	struct nv_rs_kms_memory *result = kms_wake(dev, &awake) ? NULL :
		kms_import_memory(dev, handle_id, size);

	nv_rs_idle_put_all(awake);
	return result;
}

static struct nv_rs_kms_memory *kms_awake_import_memory_fd(struct nv_rs_kms_device *dev,
		u32 fd, u64 size, u8 is_vidmem)
{
	u32 awake;
	struct nv_rs_kms_memory *result = kms_wake(dev, &awake) ? NULL :
		kms_import_memory_fd(dev, fd, size, is_vidmem);

	nv_rs_idle_put_all(awake);
	return result;
}

static int kms_awake_export_memory(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem,
		u64 *out_handle_id)
{
	u32 awake;
	int result = kms_wake(dev, &awake) ? -EIO :
		kms_export_memory(dev, mem, out_handle_id);

	nv_rs_idle_put_all(awake);
	return result;
}

static int kms_awake_export_memory_fd(struct nv_rs_kms_device *dev,
		struct nv_rs_kms_memory *mem, u32 fd)
{
	u32 awake;
	int result = kms_wake(dev, &awake) ? -EIO :
		kms_export_memory_fd(dev, mem, fd);

	nv_rs_idle_put_all(awake);
	return result;
}

static int kms_awake_export_dmabuf_sgt_fd(struct nv_rs_kms_device *dev,
		const struct sg_table *sgt, u64 size, u32 fd, void (*release_fn)(void *), void *release_priv,
		struct module *release_owner)
{
	u32 awake;
	int result = kms_wake(dev, &awake) ? -EIO :
		kms_export_dmabuf_sgt_fd(dev, sgt, size, fd, release_fn, release_priv, release_owner);

	nv_rs_idle_put_all(awake);
	return result;
}

static void kms_awake_free_memory(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem)
{
	u32 awake = dev ? nv_rs_idle_get(dev->gpu_id) : 0;

	kms_free_memory(dev, mem);
	nv_rs_idle_put_all(awake);
}

static void kms_awake_disown_memory(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem)
{
	u32 awake = dev ? nv_rs_idle_get(dev->gpu_id) : 0;

	kms_disown_memory(dev, mem);
	nv_rs_idle_put_all(awake);
}

static int kms_awake_map_bar1(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem)
{
	u32 awake;
	int result = kms_wake(dev, &awake) ? -EIO :
		kms_map_bar1(dev, mem);

	nv_rs_idle_put_all(awake);
	return result;
}

static int kms_awake_commit_head(struct nv_rs_kms_device *dev,
		const struct nv_rs_kms_head_commit *commit)
{
	u32 awake;
	int result = kms_wake(dev, &awake) ? -EIO :
		kms_commit_head(dev, commit);

	nv_rs_idle_put_all(awake);
	return result;
}

static int kms_awake_move_cursor(struct nv_rs_kms_device *dev, u32 head, s32 x, s32 y)
{
	u32 awake;
	int result = kms_wake(dev, &awake) ? -EIO :
		kms_move_cursor(dev, head, x, y);

	nv_rs_idle_put_all(awake);
	return result;
}

static int kms_awake_validate_mode(struct nv_rs_kms_device *dev, u32 dpy_id,
		u32 connector_type, u32 sor_index, const struct nv_rs_kms_mode_timings *mode, u32 fb_format)
{
	u32 awake;
	int result = kms_wake(dev, &awake) ? -EIO :
		kms_validate_mode(dev, dpy_id, connector_type, sor_index, mode, fb_format);

	nv_rs_idle_put_all(awake);
	return result;
}

static int kms_awake_get_crc32(struct nv_rs_kms_device *dev, u32 head, u32 *comp_crc,
		u32 *rg_crc, u32 *out_crc)
{
	u32 awake;
	int result = kms_wake(dev, &awake) ? -EIO :
		kms_get_crc32(dev, head, comp_crc, rg_crc, out_crc);

	nv_rs_idle_put_all(awake);
	return result;
}

static struct nv_rs_kms_semsurf *kms_awake_semsurf_create(struct nv_rs_kms_device *dev,
		u64 size)
{
	u32 awake;
	struct nv_rs_kms_semsurf *result = kms_wake(dev, &awake) ? NULL :
		kms_semsurf_create(dev, size);

	nv_rs_idle_put_all(awake);
	return result;
}

static struct nv_rs_kms_semsurf *kms_awake_semsurf_import(struct nv_rs_kms_device *dev,
		u32 rm_client, u32 rm_object, u64 size)
{
	u32 awake;
	struct nv_rs_kms_semsurf *result = kms_wake(dev, &awake) ? NULL :
		kms_semsurf_import(dev, rm_client, rm_object, size);

	nv_rs_idle_put_all(awake);
	return result;
}

static void kms_awake_semsurf_destroy(struct nv_rs_kms_device *dev,
		struct nv_rs_kms_semsurf *ss)
{
	u32 awake = dev ? nv_rs_idle_get(dev->gpu_id) : 0;

	kms_semsurf_destroy(dev, ss);
	nv_rs_idle_put_all(awake);
}

static int kms_awake_prepare_scanout(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem)
{
	u32 awake;
	int result = kms_wake(dev, &awake) ? -EIO :
		kms_prepare_scanout(dev, mem);

	nv_rs_idle_put_all(awake);
	return result;
}

/* The reasons of this module against an idle sleep of the GPU. A CPU mapping of a buffer in BAR1 would read ones from a
 * GPU that is off, and lose what is written. */
static u32 kms_idle_blockers(u32 gpu_id)
{
	struct nv_rs_kms_device *dev;
	struct nv_rs_kms_mem_entry *entry;
	u32 blockers = 0, h;

	mutex_lock(&nv_rs_kms_lock);
	list_for_each_entry(dev, &nv_rs_kms_devices, link) {
		if (dev->gpu_id != gpu_id)
			continue;
		for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++)
			if (READ_ONCE(dev->heads[h].active) || READ_ONCE(dev->heads[h].hw_active))
				blockers |= NV_RS_IDLE_BLOCK_DISPLAY;
		list_for_each_entry(entry, &dev->mem_list, link)
			if (entry->mem.is_vidmem && entry->mem.bar1_phys)
				blockers |= NV_RS_IDLE_BLOCK_KMS_BAR1;
	}
	mutex_unlock(&nv_rs_kms_lock);
	return blockers;
}

int nv_rs_kms_get_ops_v2(struct nv_rs_kms_ops *out_ops, u32 abi_version,
			 size_t ops_size, size_t head_commit_size)
{
	if (!out_ops || abi_version != NV_RS_KMS_ABI_VERSION ||
	    ops_size != sizeof(*out_ops) ||
	    head_commit_size != sizeof(struct nv_rs_kms_head_commit)) {
		pr_err("nvidia_rs_modeset: KMS ABI mismatch (got v%u ops=%zu commit=%zu, want v%u ops=%zu commit=%zu)\n",
		       abi_version, ops_size, head_commit_size,
		       NV_RS_KMS_ABI_VERSION, sizeof(*out_ops),
		       sizeof(struct nv_rs_kms_head_commit));
		return -EINVAL;
	}
	memset(out_ops, 0, sizeof(*out_ops));
	out_ops->enumerate_gpus          = kms_enumerate_gpus;
	out_ops->set_drm_callbacks       = kms_set_drm_callbacks;
	out_ops->open_device             = kms_open_device;
	out_ops->close_device            = kms_close_device;
	out_ops->get_gpu_caps            = kms_get_gpu_caps;
	out_ops->query_connectors        = kms_awake_query_connectors;
	out_ops->get_edid                = kms_awake_get_edid;
	out_ops->alloc_memory            = kms_awake_alloc_memory;
	out_ops->import_memory           = kms_awake_import_memory;
	out_ops->import_memory_fd        = kms_awake_import_memory_fd;
	out_ops->export_memory           = kms_awake_export_memory;
	out_ops->export_memory_fd        = kms_awake_export_memory_fd;
	out_ops->export_dmabuf_sgt_fd    = kms_awake_export_dmabuf_sgt_fd;
	out_ops->free_memory             = kms_awake_free_memory;
	out_ops->disown_memory           = kms_awake_disown_memory;
	out_ops->map_bar1                = kms_awake_map_bar1;
	out_ops->commit_head             = kms_awake_commit_head;
	out_ops->move_cursor             = kms_awake_move_cursor;
	out_ops->validate_mode           = kms_awake_validate_mode;
	out_ops->enable_vblank           = kms_enable_vblank;
	out_ops->disable_vblank          = kms_disable_vblank;
	out_ops->get_crc32               = kms_awake_get_crc32;
	out_ops->semsurf_create          = kms_awake_semsurf_create;
	out_ops->semsurf_import          = kms_awake_semsurf_import;
	out_ops->semsurf_destroy         = kms_awake_semsurf_destroy;
	out_ops->semsurf_read            = kms_semsurf_read;
	out_ops->semsurf_signal          = kms_semsurf_signal;
	out_ops->semsurf_register_waiter = kms_semsurf_register_waiter;
	out_ops->semsurf_cancel_waiter   = kms_semsurf_cancel_waiter;
	out_ops->grant_permissions       = kms_grant_permissions;
	out_ops->revoke_permissions      = kms_revoke_permissions;
	out_ops->release_issuer_permissions = kms_release_issuer_permissions;
	out_ops->prepare_scanout         = kms_awake_prepare_scanout;
	out_ops->set_drm_master          = kms_set_drm_master;
	out_ops->query_bound_gpu         = kms_query_bound_gpu;
	return 0;
}
EXPORT_SYMBOL(nv_rs_kms_get_ops_v2);

/* ---- Userspace /dev/nvidia-rs-modeset (/dev/nvidia-modeset) chardev ---- */

/* Exact NvKmsIoctlParams UAPI from 580.178.04 nvkms-ioctl.h. */
struct nv_rs_kms_ioctl_params {
	u32 cmd;
	u32 size;
	u64 address;
};

#define NV_RS_KMS_IOCTL_MAGIC 'm'
#define NV_RS_KMS_IOCTL_CMD   0
#define NV_RS_KMS_IOCTL_IOWR \
	_IOWR(NV_RS_KMS_IOCTL_MAGIC, NV_RS_KMS_IOCTL_CMD, struct nv_rs_kms_ioctl_params)

/*
 * Exact NvKmsIoctlCommand values verified directly from stock 580.178.04
 * nvidia-modeset.ko nvKmsIoctl dispatch table (.rodata+0x25ee0, 66 entries,
 * which retains NVKMS_IOCTL_CHECK_LUT_NOTIFIER at index 13).
 */
#define NV_RS_KMS_CMD_ALLOC_DEVICE                 0u
#define NV_RS_KMS_CMD_FREE_DEVICE                  1u
#define NV_RS_KMS_CMD_QUERY_DISP                   2u
#define NV_RS_KMS_CMD_QUERY_CONNECTOR_STATIC_DATA  3u
#define NV_RS_KMS_CMD_QUERY_CONNECTOR_DYNAMIC_DATA 4u
#define NV_RS_KMS_CMD_QUERY_DPY_STATIC_DATA        5u
#define NV_RS_KMS_CMD_QUERY_DPY_DYNAMIC_DATA       6u
#define NV_RS_KMS_CMD_VALIDATE_MODE_INDEX          7u
#define NV_RS_KMS_CMD_VALIDATE_MODE                8u
#define NV_RS_KMS_CMD_SET_MODE                     9u
#define NV_RS_KMS_CMD_SET_CURSOR_IMAGE             10u
#define NV_RS_KMS_CMD_MOVE_CURSOR                  11u
#define NV_RS_KMS_CMD_SET_LUT                      12u
#define NV_RS_KMS_CMD_CHECK_LUT_NOTIFIER           13u
#define NV_RS_KMS_CMD_IDLE_BASE_CHANNEL            14u
#define NV_RS_KMS_CMD_FLIP                         15u
#define NV_RS_KMS_CMD_DECLARE_DYNAMIC_DPY_INTEREST 16u
#define NV_RS_KMS_CMD_REGISTER_SURFACE             17u
#define NV_RS_KMS_CMD_UNREGISTER_SURFACE           18u
#define NV_RS_KMS_CMD_GRANT_SURFACE                19u
#define NV_RS_KMS_CMD_ACQUIRE_SURFACE              20u
#define NV_RS_KMS_CMD_RELEASE_SURFACE              21u
#define NV_RS_KMS_CMD_SET_DPY_ATTRIBUTE            22u
#define NV_RS_KMS_CMD_GET_DPY_ATTRIBUTE            23u
#define NV_RS_KMS_CMD_GET_DPY_ATTRIBUTE_VALID_VALUES 24u
#define NV_RS_KMS_CMD_SET_DISP_ATTRIBUTE           25u
#define NV_RS_KMS_CMD_GET_DISP_ATTRIBUTE           26u
#define NV_RS_KMS_CMD_GET_DISP_ATTRIBUTE_VALID_VALUES 27u
#define NV_RS_KMS_CMD_QUERY_FRAMELOCK              28u
#define NV_RS_KMS_CMD_SET_FRAMELOCK_ATTRIBUTE      29u
#define NV_RS_KMS_CMD_GET_FRAMELOCK_ATTRIBUTE      30u
#define NV_RS_KMS_CMD_GET_FRAMELOCK_ATTRIBUTE_VALID_VALUES 31u
#define NV_RS_KMS_CMD_GET_NEXT_EVENT               32u
#define NV_RS_KMS_CMD_DECLARE_EVENT_INTEREST       33u
#define NV_RS_KMS_CMD_CLEAR_UNICAST_EVENT          34u
#define NV_RS_KMS_CMD_GET_3DVISION_DONGLE_PARAM_BYTES 35u
#define NV_RS_KMS_CMD_SET_3DVISION_AEGIS_PARAMS    36u
#define NV_RS_KMS_CMD_SET_LAYER_POSITION           37u
#define NV_RS_KMS_CMD_GRAB_OWNERSHIP               38u
#define NV_RS_KMS_CMD_RELEASE_OWNERSHIP            39u
#define NV_RS_KMS_CMD_GRANT_PERMISSIONS            40u
#define NV_RS_KMS_CMD_ACQUIRE_PERMISSIONS          41u
#define NV_RS_KMS_CMD_REVOKE_PERMISSIONS           42u
#define NV_RS_KMS_CMD_QUERY_DPY_CRC32              43u
#define NV_RS_KMS_CMD_REGISTER_DEFERRED_REQUEST_FIFO 44u
#define NV_RS_KMS_CMD_UNREGISTER_DEFERRED_REQUEST_FIFO 45u
#define NV_RS_KMS_CMD_ALLOC_SWAP_GROUP             46u
#define NV_RS_KMS_CMD_FREE_SWAP_GROUP              47u
#define NV_RS_KMS_CMD_JOIN_SWAP_GROUP              48u
#define NV_RS_KMS_CMD_LEAVE_SWAP_GROUP             49u
#define NV_RS_KMS_CMD_SET_SWAP_GROUP_CLIP_LIST     50u
#define NV_RS_KMS_CMD_GRANT_SWAP_GROUP             51u
#define NV_RS_KMS_CMD_ACQUIRE_SWAP_GROUP           52u
#define NV_RS_KMS_CMD_RELEASE_SWAP_GROUP           53u
#define NV_RS_KMS_CMD_SWITCH_MUX                   54u
#define NV_RS_KMS_CMD_GET_MUX_STATE                55u
#define NV_RS_KMS_CMD_EXPORT_VRR_SEMAPHORE_SURFACE 56u
#define NV_RS_KMS_CMD_ENABLE_VBLANK_SYNC_OBJECT    57u
#define NV_RS_KMS_CMD_DISABLE_VBLANK_SYNC_OBJECT   58u
#define NV_RS_KMS_CMD_NOTIFY_VBLANK                59u
#define NV_RS_KMS_CMD_SET_FLIPLOCK_GROUP           60u
#define NV_RS_KMS_CMD_ENABLE_VBLANK_SEM_CONTROL    61u
#define NV_RS_KMS_CMD_DISABLE_VBLANK_SEM_CONTROL   62u
#define NV_RS_KMS_CMD_ACCEL_VBLANK_SEM_CONTROLS    63u
#define NV_RS_KMS_CMD_VRR_SIGNAL_SEMAPHORE         64u
#define NV_RS_KMS_CMD_FRAMEBUFFER_CONSOLE_DISABLED 65u
#define NV_RS_KMS_CMD_MAX                          66u
#define NV_RS_KMS_VERSION_LEN                      32u
#define NV_RS_KMS_ALLOC_DEVICE_REPLY_OFFSET        624u
#define NV_RS_KMS_ALLOC_DEVICE_STATUS_SUCCESS      0u
/* The NVKMS interface a client speaks, by the first release that has it. 615.71.09 renumbered the commands and changed
 * layouts; 620.73.04 kept those numbers, dropped subDeviceMask and the dispHandle of events, and finds a display
 * without its dispHandle. 620.85.02 and 621.73.03 are identical to it. */
#define NV_RS_KMS_CLIENT_580                       0u
#define NV_RS_KMS_CLIENT_615                       1u
#define NV_RS_KMS_CLIENT_620                       2u
#define NV_RS_KMS_MAX_DEVICES_PER_FILE             16u
#define NV_RS_KMS_MAX_RM_DEVICES                   32u
#define NV_RS_KMS_MAX_SWAP_GROUPS_PER_FILE         16u
#define NV_RS_KMS_MAX_SURFACE_BACKINGS_PER_FILE    64u
#define NV_RS_KMS_REGISTER_SURFACE_SIZE            152u
#define NV_RS_KMS_REGISTER_SURFACE_REPLY_OFFSET    144u
#define NV_RS_KMS_UNREGISTER_SURFACE_SIZE          16u
#define NV_RS_KMS_GRANT_SURFACE_SIZE               16u
#define NV_RS_KMS_ACQUIRE_SURFACE_SIZE             12u
#define NV_RS_KMS_RELEASE_SURFACE_SIZE             12u
#define NV_RS_FD_ROLE_FRESH                        0
#define NV_RS_FD_ROLE_CLIENT                       1
#define NV_RS_FD_ROLE_GRANT                        2
#define NV_RS_FD_ROLE_GRANT_PERM                   3
#define NV_RS_FD_ROLE_GRANT_SG                     4
#define NV_RS_FD_ROLE_UNICAST_EVENT                5
#define NV_RS_FD_ROLE_RESERVING                    6
#define NV_RS_KMS_EVENT_QUEUE_CAP                  16u
#define NV_RS_KMS_GET_NEXT_EVENT_SIZE              48u
#define NV_RS_KMS_GET_NEXT_EVENT_REPLY_OFFSET      8u
#define NV_RS_KMS_GET_NEXT_EVENT_REPLY_SIZE        40u
#define NV_RS_KMS_SIMPLE_8B_SIZE                   8u
#define NV_RS_KMS_ALLOC_SWAP_GROUP_REPLY_OFFSET    36u
#define NV_RS_KMS_FREE_SWAP_GROUP_SIZE             12u
#define NV_RS_KMS_FREE_SWAP_GROUP_REPLY_OFFSET     8u

/*
 * Exact 580.178.04 sizeof(struct NvKms*Params) table lives in Rust
 * (nv_rs_core::nvkms::NVKMS_PARAM_SIZES_580) and is queried via
 * nv_rs_nvkms_param_size_580().
 */

struct nv_rs_kms_alloc_device_req_head {
	char version_string[NV_RS_KMS_VERSION_LEN];
	u32 rm_device_id;
	u32 mig_device;
};

struct nv_rs_kms_alloc_device_reply_head {
	u32 status;
	u32 device_handle;
	u32 subdevice_mask;
	u32 num_heads;
	u32 num_disps;
	u32 disp_handles[8];
};

struct nv_rs_kms_free_device_req {
	u32 device_handle;
};

struct nv_rs_kms_device_slot {
	bool in_use;
	bool has_ownership;
	bool conns_valid;
	u32 handle;
	u32 rm_device_id;
	u32 gpu_id;
	u32 mig_device;
	u32 num_disps;
	u32 num_heads;
	u32 num_conns;
	/* Set once ALLOC_DEVICE's reply has reached the client. Until then no event names the handle: each
	 * change waits here, in order and as many as f->events takes. An unplug's mask is empty. */
	bool handle_returned;
	u32 num_early;
	u32 early_dpy_mask[NV_RS_KMS_EVENT_QUEUE_CAP - 1u];
	struct nv_rs_kms_device *kms_dev;
	struct nv_rs_kms_connector_info conns[NV_RS_KMS_MAX_CONNECTORS];
};

/* One worker notification can cover several displays. Keep it in one slot until the last ID is read. */
struct nv_rs_kms_dpy_change {
	u32 device_handle;
	u32 dpy_mask;
};

/* struct NvKmsEvent of 580 and 615 (32 bytes): its union starts at +8. */
struct nv_rs_kms_event_item {
	u32 type;
	u32 reserved0;
	u32 device_handle;
	u32 disp_handle; /* absent since 620: nv_rs_modeset_get_next_event */
	u32 dpy_id;
	u32 reserved1[3];
};

struct nv_rs_kms_surface_backing {
	struct dma_buf *dmabuf;
	struct file *rm_filp;
	u64 size;	/* plane 0 rmObjectSizeInBytes */
};

struct nv_rs_modeset_file {
	struct list_head open_link;
	struct mutex lock;
	wait_queue_head_t event_wq;
	atomic_t fd_role;
	u32 grant_gpu_id;
	u32 next_handle;
	/* NV_RS_KMS_CLIENT_*, from the version string of the client; fixed by its first successful
	 * ALLOC_DEVICE and kept until fd close, even after the last FREE_DEVICE. abi_committed is set
	 * only after that first allocation's reply has been copied out; until then the
	 * allocations still copying theirs (abi_replies) hold the ABI. */
	u32 abi;
	bool abi_committed;
	u32 abi_replies;
	u32 event_interest_mask;
	bool unicast_event_pending;
	u32 ev_head;
	u32 ev_tail;
	struct nv_rs_kms_dpy_change events[NV_RS_KMS_EVENT_QUEUE_CAP];
	struct nv_rs_kms_device_slot devices[NV_RS_KMS_MAX_DEVICES_PER_FILE];
	struct list_head vblank_sems;	/* nv_rs_kms_vblank_sem.file_link */
};

static u32 nv_rs_kms_client_abi(const char *version)
{
	if (strncmp(version, "615.", 4) == 0)
		return NV_RS_KMS_CLIENT_615;
	if (strncmp(version, "620.", 4) == 0 || strncmp(version, "621.", 4) == 0)
		return NV_RS_KMS_CLIENT_620;
	return NV_RS_KMS_CLIENT_580;
}

static bool nv_rs_kms_client_since_615(const struct nv_rs_modeset_file *f)
{
	return READ_ONCE(f->abi) != NV_RS_KMS_CLIENT_580;
}

/* Stock 620 finds a display by deviceHandle and dpyId alone (GetPerOpenDpy) and ignores the dispHandle that its
 * requests still carry. A device here has the one disp 1. */
static u32 nv_rs_kms_client_disp(const struct nv_rs_modeset_file *f, u32 disp_handle)
{
	return READ_ONCE(f->abi) == NV_RS_KMS_CLIENT_620 ? 1u : disp_handle;
}

/* The bytes of NvKmsPermissions after its type. 580 has a layer mask byte or a dpy list word per head for each of
 * 8 disps; 615 dropped the disps, so its bytes are those of 580's disp 0, the one disp a device has here. */
#define NV_RS_KMS_PERM_BYTES_580                   128u
static u32 nv_rs_kms_client_perm_bytes(const struct nv_rs_modeset_file *f)
{
	return nv_rs_kms_client_since_615(f) ? 16u : NV_RS_KMS_PERM_BYTES_580;
}

/* Turns the display and attribute of a dpy attribute request into those the 580 tables know. */
static void nv_rs_kms_client_dpy_attr(const struct nv_rs_modeset_file *f, u32 *disp_handle, u32 *attr)
{
	*disp_handle = nv_rs_kms_client_disp(f, *disp_handle);
	if (nv_rs_kms_client_since_615(f))
		*attr = nv_rs_nvkms_dpy_attr_from_615(*attr);
}

static DEFINE_SPINLOCK(nv_rs_modeset_files_lock);
/* Held, outside nv_rs_modeset_files_lock, wherever a file joins or leaves nv_rs_modeset_open_files, so a GPU's removal
 * can walk the files and take each one's lock (nv_rs_modeset_revoke_gpu_devices).
 * Lock order: nv_rs_modeset_files_mutex -> nv_rs_modeset_owner_lock -> f->lock -> nv_rs_kms_lock. */
static DEFINE_MUTEX(nv_rs_modeset_files_mutex);
static LIST_HEAD(nv_rs_modeset_open_files);

/* Producers hold nv_rs_modeset_files_lock. The bounded ring drops a whole mask when full
 * (stock divergence SD-3438). Pair the head load with the reader releasing its slot. */
static void nv_rs_modeset_queue_dpy_changed(struct nv_rs_modeset_file *f, u32 device_handle, u32 dpy_mask)
{
	u32 tail = f->ev_tail;
	u32 next_tail = (tail + 1u) % NV_RS_KMS_EVENT_QUEUE_CAP;
	struct nv_rs_kms_dpy_change *change = &f->events[tail];

	if (next_tail == smp_load_acquire(&f->ev_head))
		return;
	change->device_handle = device_handle;
	change->dpy_mask = dpy_mask;
	smp_store_release(&f->ev_tail, next_tail);
	wake_up_interruptible(&f->event_wq);
}

static void nv_rs_modeset_broadcast_hotplug_event(u32 gpu_id, u32 dpy_mask)
{
	struct nv_rs_modeset_file *f;
	unsigned long flags;

	spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
	list_for_each_entry(f, &nv_rs_modeset_open_files, open_link) {
		u32 i;

		if (!(f->event_interest_mask & (1u << 0)))
			continue;
		for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
			struct nv_rs_kms_device_slot *slot = &f->devices[i];

			if (!slot->in_use || slot->gpu_id == 0U || slot->gpu_id != gpu_id)
				continue;
			if (slot->handle_returned)
				nv_rs_modeset_queue_dpy_changed(f, slot->handle, dpy_mask);
			else if (slot->num_early < ARRAY_SIZE(slot->early_dpy_mask))
				slot->early_dpy_mask[slot->num_early++] = dpy_mask;
		}
	}
	spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
}

static const struct file_operations nv_rs_modeset_fops;

static void nv_rs_modeset_drain_reaped_backings_locked(void)
{
	u64 tok;

	while ((tok = nv_rs_nvkms_surface_pop_reaped_backing()) != 0) {
		struct nv_rs_kms_surface_backing *b =
			(struct nv_rs_kms_surface_backing *)(uintptr_t)tok;

#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_DMABUF)
		if (b->dmabuf)
			dma_buf_put(b->dmabuf);
#endif
		if (b->rm_filp)
			fput(b->rm_filp);
		kfree(b);
	}
}

static int kms_vblank_sem_revoke_bar1(struct nv_rs_kms_bar1_revoker *rev,
				      unsigned long deadline, bool permanent)
{
	struct nv_rs_kms_vblank_sem *s =
		container_of(rev, struct nv_rs_kms_vblank_sem, bar1_revoker);

	if (!permanent)
		return 0;
	if (!time_after(deadline, jiffies) ||
	    !kms_mutex_lock_until(&nv_rs_kms_lock, deadline))
		return -EBUSY;
	s->data = NULL;
	mutex_unlock(&nv_rs_kms_lock);
	return 0;
}

static void kms_vblank_sem_detach_bar1_revoker(struct nv_rs_kms_vblank_sem *s)
{
	if (!s->bar1_revoker_attached || !s->mem)
		return;
	mutex_lock(&s->mem->bar1_revoke_lock);
	list_del_init(&s->bar1_revoker.link);
	s->bar1_revoker_attached = false;
	mutex_unlock(&s->mem->bar1_revoke_lock);
}

/* Stock nvEvoDisableVblankSemControl; caller holds f->lock. A control is on the device list
 * from its publication until here, also after a BAR1 revocation cleared s->data; a handle an
 * ENABLE has only reserved is not. */
static void kms_vblank_sem_free(struct nv_rs_kms_vblank_sem *s)
{
	struct nv_rs_kms_device *dev = s->kms_dev;
	u32 h;

	mutex_lock(&nv_rs_kms_lock);
	if (!list_empty(&s->dev_link)) {
		/* accelerate pending releases before disabling; no-op once the mapping is revoked */
		for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++)
			kms_vblank_sem_write(s, h, kms_head_vblank_count(&dev->heads[h]), true);
		list_del_init(&s->dev_link);
		atomic_dec(&dev->vblank_sem_count);
	}
	mutex_unlock(&nv_rs_kms_lock);
	list_del(&s->file_link);
	kms_vblank_sem_detach_bar1_revoker(s);
	kms_free_memory(dev, s->mem);
	kfree(s);
}

/* Stock FreeDeviceAndDisps implicit disable; caller holds owner_lock and f->lock. */
static void kms_vblank_sem_release_locked(struct nv_rs_modeset_file *f, u32 device_handle,
					  bool all_for_file)
{
	struct nv_rs_kms_vblank_sem *s, *tmp;

	list_for_each_entry_safe(s, tmp, &f->vblank_sems, file_link) {
		if (all_for_file || s->device_handle == device_handle)
			kms_vblank_sem_free(s);
	}
}

static void nv_rs_modeset_release_owner_locked(struct nv_rs_modeset_file *f,
					       u32 device_handle,
					       bool all_for_file)
{
	u64 file_id = (u64)(uintptr_t)f;

	kms_vblank_sem_release_locked(f, device_handle, all_for_file);
	if (all_for_file) {
		nv_rs_nvkms_ownership_release_file(file_id);
		nv_rs_nvkms_surface_release_file(file_id);
		nv_rs_nvkms_state_rel_file(file_id);
	} else {
		nv_rs_nvkms_ownership_release_device(file_id, device_handle);
		nv_rs_nvkms_surface_release_device(file_id, device_handle);
		nv_rs_nvkms_state_rel_dev(file_id, device_handle);
	}
	nv_rs_modeset_drain_reaped_backings_locked();
}

static bool nv_rs_modeset_is_owner_locked(const struct nv_rs_modeset_file *f,
					  const struct nv_rs_kms_device_slot *dev)
{
	if (!dev)
		return false;
	return nv_rs_nvkms_ownership_is_owner(dev->rm_device_id,
					      (u64)(uintptr_t)f,
					      dev->handle) != 0;
}

static int nv_rs_modeset_open(struct inode *inode, struct file *file)
{
	struct nv_rs_modeset_file *f;

	(void)inode;
	f = kzalloc(sizeof(*f), GFP_KERNEL);
	if (!f)
		return -ENOMEM;
	mutex_init(&f->lock);
	INIT_LIST_HEAD(&f->vblank_sems);
	init_waitqueue_head(&f->event_wq);
	f->next_handle = 1;
	{
		unsigned long flags;

		mutex_lock(&nv_rs_modeset_files_mutex);
		spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
		list_add_tail(&f->open_link, &nv_rs_modeset_open_files);
		spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
		mutex_unlock(&nv_rs_modeset_files_mutex);
	}
	file->private_data = f;
	return 0;
}

static int nv_rs_modeset_release(struct inode *inode, struct file *file)
{
	struct nv_rs_modeset_file *f = file->private_data;
	struct nv_rs_kms_device *to_close[NV_RS_KMS_MAX_DEVICES_PER_FILE];
	u32 n_close = 0;
	u32 i;

	(void)inode;
	if (f) {
		{
			unsigned long flags;

			mutex_lock(&nv_rs_modeset_files_mutex);
			spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
			list_del_init(&f->open_link);
			spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
			mutex_unlock(&nv_rs_modeset_files_mutex);
		}
		mutex_lock(&nv_rs_modeset_owner_lock);
		mutex_lock(&f->lock);
		for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
			if (f->devices[i].in_use && f->devices[i].kms_dev) {
				to_close[n_close++] = f->devices[i].kms_dev;
				f->devices[i].kms_dev = NULL;
			}
			f->devices[i].in_use = false;
			f->devices[i].gpu_id = 0;
		}
		nv_rs_modeset_release_owner_locked(f, 0, true);
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);

		for (i = 0; i < n_close; i++) {
			kms_cancel_vblank_waiters(to_close[i], f, 0, false);
			kms_close_device(to_close[i]);
		}
	}
	file->private_data = NULL;
	kfree(f);
	return 0;
}

/*
 * Frees, as FREE_DEVICE would, the next device of any modeset file that holds a KMS device of `gpu_id`, and returns
 * the reference it held (the caller closes it with no lock held), or NULL when none is left. The slot's handle is
 * gone afterwards, so the file's later requests on it fail as on any unknown handle.
 */
static struct nv_rs_kms_device *nv_rs_modeset_revoke_one_locked(u32 gpu_id, struct nv_rs_modeset_file **out_f,
								  u32 *out_handle)
{
	struct nv_rs_modeset_file *f;
	u32 i;

	lockdep_assert_held(&nv_rs_modeset_files_mutex);
	list_for_each_entry(f, &nv_rs_modeset_open_files, open_link) {
		mutex_lock(&nv_rs_modeset_owner_lock);
		mutex_lock(&f->lock);
		for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
			struct nv_rs_kms_device_slot *slot = &f->devices[i];
			struct nv_rs_kms_device *dev = slot->kms_dev;
			u32 handle = slot->handle;
			unsigned long flags;

			if (!slot->in_use || !dev || dev->gpu_id != gpu_id)
				continue;
			spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
			slot->kms_dev = NULL;
			slot->in_use = false;
			slot->gpu_id = 0;
			slot->has_ownership = false;
			slot->conns_valid = false;
			slot->handle = 0;
			slot->rm_device_id = 0;
			slot->mig_device = 0;
			slot->num_disps = 0;
			slot->num_heads = 0;
			slot->num_conns = 0;
			spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
			nv_rs_modeset_release_owner_locked(f, handle, false);
			mutex_unlock(&f->lock);
			mutex_unlock(&nv_rs_modeset_owner_lock);
			*out_f = f;
			*out_handle = handle;
			return dev;
		}
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
	}
	return NULL;
}

static void nv_rs_modeset_revoke_gpu_devices(u32 gpu_id)
{
	struct nv_rs_kms_device *dev;
	struct nv_rs_modeset_file *f;
	u32 handle;

	for (;;) {
		mutex_lock(&nv_rs_modeset_files_mutex);
		dev = nv_rs_modeset_revoke_one_locked(gpu_id, &f, &handle);
		mutex_unlock(&nv_rs_modeset_files_mutex);
		if (!dev)
			break;
		pr_info("nvidia_rs_modeset: gpu_id=0x%x removed: freeing device handle %u of an open modeset file\n",
			gpu_id, handle);
		/* `f` only names the waiters to drop; it is not dereferenced, and may be released by now */
		kms_cancel_vblank_waiters(dev, f, handle, false);
		kms_close_device(dev);
	}
}

static void nv_rs_modeset_signal_unicast_file(struct file *ev_filp)
{
	struct nv_rs_modeset_file *ev_f;

	if (!ev_filp || !ev_filp->private_data)
		return;
	ev_f = ev_filp->private_data;
	mutex_lock(&ev_f->lock);
	ev_f->unicast_event_pending = true;
	wake_up_interruptible(&ev_f->event_wq);
	mutex_unlock(&ev_f->lock);
}

/* Settles the role of a grant fd reserved for a grant on `gpu_id` that ended with `rc`. */
static void kms_settle_grant_fd(struct nv_rs_modeset_file *grant_f, u32 gpu_id, int rc)
{
	grant_f->grant_gpu_id = rc == 0 ? gpu_id : 0U;
	atomic_set(&grant_f->fd_role, rc == 0 ? NV_RS_FD_ROLE_GRANT_PERM : NV_RS_FD_ROLE_FRESH);
}

static int kms_publish_perm_grant_fd(s32 fd, u64 owner_id, u32 owner_dev_handle,
				     u32 rm_dev_id, u32 gpu_id, u32 perm_type,
				     const u8 *payload)
{
	struct file *filp;
	struct nv_rs_modeset_file *grant_f;
	int rc;

	if (fd < 0 || !payload)
		return -EINVAL;
	filp = fget(fd);
	if (!filp)
		return -EBADF;
	if (filp->f_op != &nv_rs_modeset_fops || !filp->private_data) {
		fput(filp);
		return -EINVAL;
	}
	grant_f = filp->private_data;
	if (atomic_cmpxchg(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH,
			   NV_RS_FD_ROLE_RESERVING) != NV_RS_FD_ROLE_FRESH) {
		fput(filp);
		return -EINVAL;
	}
	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_perm_grant(owner_id, owner_dev_handle, rm_dev_id,
				    (u64)(uintptr_t)grant_f, perm_type, payload, 0u);
	kms_settle_grant_fd(grant_f, gpu_id, rc);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	fput(filp);
	return rc;
}

/* An ALLOC_DEVICE could not deliver its reply. The last such call drops the ABI, unless an
 * allocation succeeded before or another one, which may yet succeed, is copying its reply. */
static void kms_alloc_reply_failed_locked(struct nv_rs_modeset_file *f)
{
	if (--f->abi_replies == 0 && !f->abi_committed)
		WRITE_ONCE(f->abi, NV_RS_KMS_CLIENT_580);
}

static long nv_rs_modeset_alloc_device(struct nv_rs_modeset_file *f,
				       const struct nv_rs_kms_ioctl_params *p)
{
	struct nv_rs_kms_alloc_device_req_head req;
	struct nv_rs_kms_alloc_device_reply_head head;
	struct nv_rs_kms_device_slot *slot = NULL;
	struct nv_rs_kms_device *kms_dev = NULL;
	struct nv_rs_kms_connector_info *conns = NULL;
	u32 num_conns = 0;
	bool conns_valid = false;
	u32 num_heads = 0;
	u32 num_disps = 0;
	u32 abi;
	bool mixed_abi;
	bool gpu_conflict = false;
	u32 new_gpu_id;
	size_t reply_len;
	u8 *zeros;
	u32 i;
	u32 handle = 0;

	if (!p->address || p->size < NV_RS_KMS_ALLOC_DEVICE_REPLY_OFFSET + sizeof(head))
		return -EINVAL;
	if (p->size > 65536u || p->address > U64_MAX - p->size)
		return -EINVAL;
	if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	{
		int rc = nv_rs_nvkms_validate_alloc_device(p->address, p->size,
							   req.rm_device_id, req.mig_device);
		if (rc)
			return rc;
	}

	conns = kcalloc(NV_RS_KMS_MAX_CONNECTORS, sizeof(*conns), GFP_KERNEL);
	if (!conns)
		return -ENOMEM;

	{
		int open_rc = kms_open_for_rm_device(req.rm_device_id, &kms_dev);

		if (open_rc != 0) {
			kfree(conns);
			return open_rc;
		}
	}
	if (kms_dev) {
		if (kms_query_connectors(kms_dev, conns, NV_RS_KMS_MAX_CONNECTORS,
					 &num_conns) == 0)
			conns_valid = true;
		if (kms_dev->caps.display_present || num_conns > 0) {
			num_heads = kms_dev->num_heads ? kms_dev->num_heads : 1u;
			if (num_heads > NV_RS_KMS_MAX_HEADS)
				num_heads = NV_RS_KMS_MAX_HEADS;
			num_disps = 1u;
		}
	}

	abi = nv_rs_kms_client_abi(req.version_string);
	new_gpu_id = kms_dev ? kms_dev->gpu_id : 0U;
	mutex_lock(&f->lock);
	for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
		if (!f->devices[i].in_use) {
			if (!slot)
				slot = &f->devices[i];
			continue;
		}
		if (f->devices[i].rm_device_id == req.rm_device_id &&
		    f->devices[i].gpu_id != new_gpu_id) {
			gpu_conflict = true;
			break;
		}
	}
	mixed_abi = (f->abi_committed || f->abi_replies) && f->abi != abi;
	if (!slot || mixed_abi || gpu_conflict) {
		mutex_unlock(&f->lock);
		kfree(conns);
		if (kms_dev)
			kms_close_device(kms_dev);
		return (mixed_abi || gpu_conflict) ? -EINVAL : -ENOSPC;
	}
	/* The GPU's removal may have begun since the open: it marks the GPU before it walks the files under their
	 * locks, so either it finds this slot below or this sees the mark and does not publish the device. */
	if (kms_dev && kms_dev->gpu_id != 0) {
		bool removing;

		mutex_lock(&nv_rs_kms_lock);
		removing = kms_dev_removing_locked(kms_dev);
		mutex_unlock(&nv_rs_kms_lock);
		if (removing) {
			mutex_unlock(&f->lock);
			kfree(conns);
			kms_close_device(kms_dev);
			return -ENODEV;
		}
	}
	WRITE_ONCE(f->abi, abi);
	f->abi_replies++;
	handle = f->next_handle++;
	if (handle == 0)
		handle = f->next_handle++;
	{
		unsigned long flags;

		spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
		slot->has_ownership = false;
		slot->conns_valid = conns_valid;
		slot->handle = handle;
		slot->rm_device_id = req.rm_device_id;
		slot->gpu_id = kms_dev ? kms_dev->gpu_id : 0U;
		slot->mig_device = req.mig_device;
		slot->num_disps = num_disps;
		slot->num_heads = num_heads;
		slot->num_conns = num_conns;
		slot->handle_returned = false;
		slot->num_early = 0;
		slot->kms_dev = kms_dev;
		if (num_conns > 0)
			memcpy(slot->conns, conns, num_conns * sizeof(*conns));
		slot->in_use = true;
		spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
	}
	mutex_unlock(&f->lock);
	kfree(conns);

	memset(&head, 0, sizeof(head));
	head.status = NV_RS_KMS_ALLOC_DEVICE_STATUS_SUCCESS;
	head.device_handle = handle;
	head.subdevice_mask = 1u;
	head.num_heads = num_heads;
	head.num_disps = num_disps;
	if (num_disps > 0)
		head.disp_handles[0] = 1u;
	if (abi == NV_RS_KMS_CLIENT_620) {
		/* 620 dropped subDeviceMask: the fields after it move up 4 bytes. */
		u32 *w = (u32 *)&head;
		u32 k;

		for (k = 2; k < sizeof(head) / sizeof(u32) - 1; k++)
			w[k] = w[k + 1];
		w[k] = 0;
	}

	reply_len = p->size - NV_RS_KMS_ALLOC_DEVICE_REPLY_OFFSET;
	zeros = kzalloc(reply_len, GFP_KERNEL);
	if (!zeros) {
		struct nv_rs_kms_device *drop_dev = NULL;

		mutex_lock(&nv_rs_modeset_owner_lock);
		mutex_lock(&f->lock);
		if (slot->in_use && slot->handle == handle) {
			unsigned long flags;

			spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
			drop_dev = slot->kms_dev;
			slot->kms_dev = NULL;
			slot->in_use = false;
			slot->has_ownership = false;
			slot->conns_valid = false;
			slot->handle = 0;
			slot->rm_device_id = 0;
			slot->gpu_id = 0;
			spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
			nv_rs_modeset_release_owner_locked(f, handle, false);
		}
		kms_alloc_reply_failed_locked(f);
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		if (drop_dev)
			kms_close_device(drop_dev);
		return -ENOMEM;
	}
	memcpy(zeros, &head, sizeof(head));
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + NV_RS_KMS_ALLOC_DEVICE_REPLY_OFFSET,
			 zeros, reply_len)) {
		struct nv_rs_kms_device *drop_dev = NULL;

		kfree(zeros);
		mutex_lock(&nv_rs_modeset_owner_lock);
		mutex_lock(&f->lock);
		if (slot->in_use && slot->handle == handle) {
			unsigned long flags;

			spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
			drop_dev = slot->kms_dev;
			slot->kms_dev = NULL;
			slot->in_use = false;
			slot->has_ownership = false;
			slot->conns_valid = false;
			slot->handle = 0;
			slot->rm_device_id = 0;
			slot->gpu_id = 0;
			spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
			nv_rs_modeset_release_owner_locked(f, handle, false);
		}
		kms_alloc_reply_failed_locked(f);
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		if (drop_dev) {
			kms_cancel_vblank_waiters(drop_dev, f, handle, false);
			kms_close_device(drop_dev);
		}
		return -EFAULT;
	}
	kfree(zeros);
	mutex_lock(&f->lock);
	if (slot->in_use && slot->handle == handle) {
		unsigned long flags;

		spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
		slot->handle_returned = true;
		for (i = 0; i < slot->num_early; i++)
			nv_rs_modeset_queue_dpy_changed(f, handle, slot->early_dpy_mask[i]);
		spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
	}
	f->abi_replies--;
	f->abi_committed = true;
	mutex_unlock(&f->lock);
	return 0;
}

static long nv_rs_modeset_free_device(struct nv_rs_modeset_file *f,
				      const struct nv_rs_kms_ioctl_params *p)
{
	struct nv_rs_kms_free_device_req req;
	struct nv_rs_kms_device *drop_dev = NULL;
	u32 i;
	bool found = false;

	if (!p->address || p->size < sizeof(req))
		return -EINVAL;
	if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	{
		int rc = nv_rs_nvkms_validate_free_device(p->address, p->size, req.device_handle);
		if (rc)
			return rc;
	}

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
		if (f->devices[i].in_use && f->devices[i].handle == req.device_handle) {
			unsigned long flags;

			spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
			drop_dev = f->devices[i].kms_dev;
			f->devices[i].kms_dev = NULL;
			f->devices[i].in_use = false;
			f->devices[i].gpu_id = 0;
			f->devices[i].has_ownership = false;
			f->devices[i].conns_valid = false;
			f->devices[i].handle = 0;
			f->devices[i].rm_device_id = 0;
			f->devices[i].gpu_id = 0;
			f->devices[i].mig_device = 0;
			f->devices[i].num_disps = 0;
			f->devices[i].num_heads = 0;
			f->devices[i].num_conns = 0;
			spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
			nv_rs_modeset_release_owner_locked(f, req.device_handle, false);
			found = true;
			break;
		}
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (drop_dev) {
		kms_cancel_vblank_waiters(drop_dev, f, req.device_handle, false);
		kms_close_device(drop_dev);
	}
	return found ? 0 : -EINVAL;
}

static struct nv_rs_kms_device_slot *
nv_rs_modeset_find_device_locked(struct nv_rs_modeset_file *f, u32 handle)
{
	u32 i;

	if (handle == 0)
		return NULL;
	for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
		if (f->devices[i].in_use && f->devices[i].handle == handle)
			return &f->devices[i];
	}
	return NULL;
}

static long nv_rs_modeset_register_surface(struct nv_rs_modeset_file *f,
					   const struct nv_rs_kms_ioctl_params *p)
{
	u8 *buf;
	u32 device_handle;
	u8 use_fd;
	s32 plane0_fd;
	u64 plane0_offset;
	u32 plane0_pitch;
	u64 plane0_size;
	u32 width;
	u32 height;
	u32 layout;
	u32 format;
	u32 iso_type; /* NvKmsMemoryIsoType: 0 ISO, 1 NISO */
	u32 rm_device_id = 0;
	u32 surface_handle = 0;
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_surface_backing *backing;
	struct dma_buf *dmabuf = NULL;
	struct file *rm_filp = NULL;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_REGISTER_SURFACE_SIZE)
		return -EINVAL;
	buf = kmalloc(NV_RS_KMS_REGISTER_SURFACE_SIZE, GFP_KERNEL);
	if (!buf)
		return -ENOMEM;
	if (copy_from_user(buf, (const void __user *)(uintptr_t)p->address,
			   NV_RS_KMS_REGISTER_SURFACE_SIZE)) {
		kfree(buf);
		return -EFAULT;
	}

	/* Exact 580.178.04 NvKmsRegisterSurfaceParams byte offsets (152 bytes). */
	memcpy(&device_handle, buf + 0, sizeof(device_handle));
	use_fd = buf[4];
	memcpy(&plane0_fd, buf + 16, sizeof(plane0_fd));
	memcpy(&plane0_offset, buf + 24, sizeof(plane0_offset));
	memcpy(&plane0_pitch, buf + 32, sizeof(plane0_pitch));
	memcpy(&plane0_size, buf + 40, sizeof(plane0_size));
	memcpy(&width, buf + 112, sizeof(width));
	memcpy(&height, buf + 116, sizeof(height));
	memcpy(&layout, buf + 120, sizeof(layout));
	memcpy(&format, buf + 124, sizeof(format));
	memcpy(&iso_type, buf + 132, sizeof(iso_type));
	kfree(buf);

	if (!use_fd || plane0_fd < 0)
		return -EINVAL;

#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_DMABUF)
	dmabuf = dma_buf_get(plane0_fd);
#else
	dmabuf = ERR_PTR(-EOPNOTSUPP);
#endif
	if (IS_ERR(dmabuf)) {
		struct file *cand = fget(plane0_fd);
		long dmabuf_err = PTR_ERR(dmabuf);

		dmabuf = NULL;
		if (!cand)
			return -EBADF;
		if (!S_ISCHR(file_inode(cand)->i_mode) || imajor(file_inode(cand)) != 195) {
			fput(cand);
			/* Module builds compile DMA-BUF import out; report that, not a bad FD. */
			return dmabuf_err == -EOPNOTSUPP ? -EOPNOTSUPP : -EINVAL;
		}
		rm_filp = cand;
	}
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_DMABUF)
	else if (plane0_size > dmabuf->size) {
		dma_buf_put(dmabuf);
		return -EINVAL;
	}
#endif

	backing = kzalloc(sizeof(*backing), GFP_KERNEL);
	if (!backing) {
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_DMABUF)
		if (dmabuf)
			dma_buf_put(dmabuf);
#endif
		if (rm_filp)
			fput(rm_filp);
		return -ENOMEM;
	}
	backing->dmabuf = dmabuf;
	backing->rm_filp = rm_filp;
	backing->size = plane0_size;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_DMABUF)
		if (dmabuf)
			dma_buf_put(dmabuf);
#endif
		if (rm_filp)
			fput(rm_filp);
		kfree(backing);
		return -EINVAL;
	}
	rm_device_id = dev->rm_device_id;
	rc = nv_rs_nvkms_surface_register((u64)(uintptr_t)f, device_handle, rm_device_id,
					  use_fd, plane0_fd, plane0_offset, plane0_pitch,
					  plane0_size, width, height, layout, format, iso_type,
					  (u64)(uintptr_t)backing, &surface_handle);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc) {
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_DMABUF)
		if (dmabuf)
			dma_buf_put(dmabuf);
#endif
		if (rm_filp)
			fput(rm_filp);
		kfree(backing);
		return rc;
	}

	if (copy_to_user((u8 __user *)(uintptr_t)p->address +
			     NV_RS_KMS_REGISTER_SURFACE_REPLY_OFFSET,
			 &surface_handle, sizeof(surface_handle))) {
		mutex_lock(&nv_rs_modeset_owner_lock);
		nv_rs_nvkms_surface_unregister((u64)(uintptr_t)f, device_handle, surface_handle, 0);
		nv_rs_modeset_drain_reaped_backings_locked();
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EFAULT;
	}
	return 0;
}

static long nv_rs_modeset_unregister_surface(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	struct {
		u32 device_handle;
		u32 surface_handle;
		u8 skip_sync;
	} req;
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_UNREGISTER_SURFACE_SIZE)
		return -EINVAL;
	if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	if (!nv_rs_modeset_find_device_locked(f, req.device_handle)) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_surface_unregister((u64)(uintptr_t)f, req.device_handle,
					    req.surface_handle, req.skip_sync);
	if (rc == 0)
		nv_rs_modeset_drain_reaped_backings_locked();
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;

	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 12u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_grant_surface(struct nv_rs_modeset_file *f,
					const struct nv_rs_kms_ioctl_params *p)
{
	struct {
		u32 device_handle;
		u32 surface_handle;
		s32 fd;
	} req;
	u32 zero = 0;
	struct file *grant_filp;
	struct nv_rs_modeset_file *grant_f;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_GRANT_SURFACE_SIZE)
		return -EINVAL;
	if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	if (req.fd < 0)
		return -EBADF;

	grant_filp = fget(req.fd);
	if (!grant_filp)
		return -EBADF;
	if (grant_filp->f_op != &nv_rs_modeset_fops || !grant_filp->private_data) {
		fput(grant_filp);
		return -EINVAL;
	}
	grant_f = grant_filp->private_data;
	/* Stock nvkms-api.h:2689-2693: grant fd must be fresh (never used for ioctl or prior grant). */
	if (atomic_cmpxchg(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH, NV_RS_FD_ROLE_GRANT) !=
	    NV_RS_FD_ROLE_FRESH) {
		fput(grant_filp);
		return -EINVAL;
	}

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	if (!nv_rs_modeset_find_device_locked(f, req.device_handle)) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		atomic_set(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH);
		fput(grant_filp);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_surface_grant((u64)(uintptr_t)f, req.device_handle, req.surface_handle,
				       (u64)(uintptr_t)grant_f);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc) {
		atomic_set(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH);
		fput(grant_filp);
		return rc;
	}
	fput(grant_filp);

	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 12u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_acquire_surface(struct nv_rs_modeset_file *f,
					  const struct nv_rs_kms_ioctl_params *p)
{
	s32 grant_fd = -1;
	struct file *grant_filp;
	struct nv_rs_modeset_file *grant_f;
	u32 rm_device_id = 0;
	u32 reply[2] = { 0, 0 }; /* deviceHandle, surfaceHandle */
	u32 i;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_ACQUIRE_SURFACE_SIZE)
		return -EINVAL;
	if (copy_from_user(&grant_fd, (const void __user *)(uintptr_t)p->address, sizeof(grant_fd)))
		return -EFAULT;
	if (grant_fd < 0)
		return -EBADF;

	grant_filp = fget(grant_fd);
	if (!grant_filp)
		return -EBADF;
	if (grant_filp->f_op != &nv_rs_modeset_fops || !grant_filp->private_data) {
		fput(grant_filp);
		return -EINVAL;
	}
	grant_f = grant_filp->private_data;

	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_surface_grant_rm_device((u64)(uintptr_t)grant_f, &rm_device_id);
	if (rc) {
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(grant_filp);
		return rc;
	}

	mutex_lock(&f->lock);
	for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
		if (f->devices[i].in_use && f->devices[i].rm_device_id == rm_device_id) {
			reply[0] = f->devices[i].handle;
			break;
		}
	}
	if (reply[0] == 0) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(grant_filp);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_surface_acquire((u64)(uintptr_t)f, reply[0], rm_device_id,
					 (u64)(uintptr_t)grant_f, &reply[1]);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	fput(grant_filp);
	if (rc)
		return rc;

	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 4u, reply, sizeof(reply))) {
		mutex_lock(&nv_rs_modeset_owner_lock);
		nv_rs_nvkms_surface_release((u64)(uintptr_t)f, reply[0], reply[1]);
		nv_rs_modeset_drain_reaped_backings_locked();
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EFAULT;
	}
	return 0;
}

static long nv_rs_modeset_release_surface(struct nv_rs_modeset_file *f,
					  const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[2] = { 0, 0 }; /* deviceHandle, surfaceHandle */
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_RELEASE_SURFACE_SIZE)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	if (!nv_rs_modeset_find_device_locked(f, req[0])) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_surface_release((u64)(uintptr_t)f, req[0], req[1]);
	if (rc == 0)
		nv_rs_modeset_drain_reaped_backings_locked();
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;

	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 8u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

/* QUERY_DISP and both QUERY_CONNECTOR commands have a fixed-size request followed by a reply.
 * Stock 620 takes the first disp of the device and looks up connectors on that device, ignoring
 * the dispHandle word still present at +4. Translate only our copy, as for the dpy queries. */
static bool nv_rs_modeset_discovery_request(const struct nv_rs_modeset_file *f,
					    const struct nv_rs_kms_ioctl_params *p,
					    u32 *req, size_t req_size, size_t reply_size)
{
	if (!p->address || p->size != req_size + reply_size ||
	    copy_from_user(req, (const void __user *)(uintptr_t)p->address, req_size))
		return false;
	req[1] = nv_rs_kms_client_disp(f, req[1]);
	return true;
}

/* [D] nvKmsIoctl (580.178.04 .text+0x51f7 and 620.85.02 +0x88673) copies the zeroed reply
 * even after a failed lookup. Size and copy-in failures skip that step. nvkms_ioctl_common
 * maps FALSE to -EPERM in both cases. */
static long nv_rs_modeset_discovery_reply(const struct nv_rs_kms_ioctl_params *p,
					  const u8 *reply, size_t size, bool found)
{
	u8 __user *dst = (u8 __user *)(uintptr_t)p->address + (p->size - size);

	if (copy_to_user(dst, reply, size))
		return -EPERM;
	return found ? 0 : -EPERM;
}

static long nv_rs_modeset_query_disp(struct nv_rs_modeset_file *f,
				     const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[2] = { 0, 0 }; /* deviceHandle, dispHandle */
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_device *kms_dev = NULL;
	struct nv_rs_kms_connector_info *conns = NULL;
	u32 num_conns = 0;
	u32 num_disps = 0;
	bool exists = false;
	u8 reply[164] = { 0 };
	u32 valid_dpys = 0;
	u32 boot_dpys = 0;
	u32 i;
	int rc;

	if (!nv_rs_modeset_discovery_request(f, p, req, sizeof(req), sizeof(reply)))
		return -EPERM;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, req[0]);
	if (dev) {
		num_disps = dev->num_disps;
		kms_dev = kms_dev_get(dev->kms_dev);
		/* Removal can refuse the reference before it revokes the file slot. */
		exists = kms_dev != NULL;
	}
	mutex_unlock(&f->lock);

	rc = nv_rs_nvkms_validate_query_disp(p->address, p->size, exists ? 1 : 0, req[1],
					     num_disps);
	if (rc) {
		if (kms_dev)
			kms_close_device(kms_dev);
		goto out;
	}

	conns = kcalloc(NV_RS_KMS_MAX_CONNECTORS, sizeof(*conns), GFP_KERNEL);
	if (!conns) {
		if (kms_dev)
			kms_close_device(kms_dev);
		return -ENOMEM;
	}

	if (kms_dev) {
		int qrc = kms_query_connectors(kms_dev, conns, NV_RS_KMS_MAX_CONNECTORS, &num_conns);

		boot_dpys = kms_dev->boot_display_mask;
		kms_close_device(kms_dev);
		kms_dev = NULL;
		mutex_lock(&f->lock);
		dev = nv_rs_modeset_find_device_locked(f, req[0]);
		if (dev) {
			if (qrc == 0) {
				dev->num_conns = num_conns;
				dev->conns_valid = true;
				if (num_conns > 0)
					memcpy(dev->conns, conns, num_conns * sizeof(*conns));
			} else if (dev->conns_valid) {
				/* Keep previously cached connectors (including a confirmed empty
				 * result) on transient RM probe failure. */
				num_conns = dev->num_conns;
				if (num_conns > 0)
					memcpy(conns, dev->conns, num_conns * sizeof(*conns));
				qrc = 0;
			}
		}
		mutex_unlock(&f->lock);
		if (qrc != 0) {
			kfree(conns);
			return qrc;
		}
	}

	if (num_conns > 16u)
		num_conns = 16u;
	for (i = 0; i < num_conns; i++) {
		u32 conn_h = i + 1u;

		valid_dpys |= conns[i].dpy_id;
		memcpy(reply + 0x14u + i * 4u, &conn_h, sizeof(conn_h));
	}
	kfree(conns);

	/* Exact 580 NvKmsQueryDispReply starting at +0x08 (164 bytes):
	 * +0x00 validDpys, +0x04 bootDpys, +0x08 muxDpys, +0x0c frameLockHandle,
	 * +0x10 numConnectors, +0x14 connectorHandles[16], +0x54 gpuString[80]. */
	memcpy(reply + 0x00u, &valid_dpys, 4);
	memcpy(reply + 0x04u, &boot_dpys, 4);
	memcpy(reply + 0x10u, &num_conns, 4);
	strscpy((char *)(reply + 0x54u), "NVIDIA Clean-Room KMS", 80);

out:
	return nv_rs_modeset_discovery_reply(p, reply, sizeof(reply), !rc);
}

static long nv_rs_modeset_query_framelock(const struct nv_rs_kms_ioctl_params *p)
{
	u32 fl_handle = 0;

	if (!p->address || p->size != 20u)
		return -EINVAL;
	if (copy_from_user(&fl_handle, (const void __user *)(uintptr_t)p->address, sizeof(fl_handle)))
		return -EFAULT;
	/* No Quadro Sync / framelock boards attached (numFrameLocks == 0). */
	return nv_rs_nvkms_validate_query_framelock(p->address, p->size, fl_handle, 0);
}

static long nv_rs_modeset_get_next_event(struct nv_rs_modeset_file *f,
					 const struct nv_rs_kms_ioctl_params *p)
{
	u8 reply[NV_RS_KMS_GET_NEXT_EVENT_REPLY_SIZE];
	struct nv_rs_kms_event_item ev = { 0 };
	bool has_ev = false;
	int rc = nv_rs_nvkms_validate_get_next_event(p->address, p->size);

	if (rc)
		return rc;

	memset(reply, 0, sizeof(reply));
	mutex_lock(&f->lock);
	if (f->ev_head != smp_load_acquire(&f->ev_tail)) {
		struct nv_rs_kms_dpy_change *change = &f->events[f->ev_head];

		/* DPY_CHANGED takes one NVDpyId. Return the lowest pending bit in the order of
		 * nvNextDpyIdInDpyIdListUnsorted. A zero mask still reports one unplug (SD-3438). */
		ev.device_handle = change->device_handle;
		ev.disp_handle = 1u;
		ev.dpy_id = change->dpy_mask & -change->dpy_mask;
		change->dpy_mask ^= ev.dpy_id;
		if (!change->dpy_mask)
			smp_store_release(&f->ev_head, (f->ev_head + 1u) % NV_RS_KMS_EVENT_QUEUE_CAP);
		has_ev = true;
	}
	mutex_unlock(&f->lock);

	if (has_ev) {
		if (READ_ONCE(f->abi) == NV_RS_KMS_CLIENT_620) { /* deviceHandle, dpyId */
			ev.disp_handle = ev.dpy_id;
			ev.dpy_id = 0;
		}
		reply[0] = 1u; /* +0x08 valid = TRUE */
		memcpy(reply + 8u, &ev, sizeof(ev)); /* +0x10 struct NvKmsEvent */
	}
	if (copy_to_user((u8 __user *)(uintptr_t)p->address +
			     NV_RS_KMS_GET_NEXT_EVENT_REPLY_OFFSET,
			 reply, sizeof(reply)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_declare_event_interest(struct nv_rs_modeset_file *f,
						 const struct nv_rs_kms_ioctl_params *p,
						 bool since_615)
{
	u32 mask = 0;
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_SIMPLE_8B_SIZE)
		return -EINVAL;
	if (copy_from_user(&mask, (const void __user *)(uintptr_t)p->address, sizeof(mask)))
		return -EFAULT;
	rc = nv_rs_nvkms_event_interest_ok(p->address, p->size, since_615, mask);
	if (rc)
		return rc;
	{
		unsigned long flags;

		spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
		f->event_interest_mask = mask;
		spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
	}
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 4u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_clear_unicast_event(const struct nv_rs_kms_ioctl_params *p)
{
	s32 event_fd = -1;
	u32 zero = 0;
	struct file *filp;
	struct nv_rs_modeset_file *ev_f;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_SIMPLE_8B_SIZE)
		return -EINVAL;
	if (copy_from_user(&event_fd, (const void __user *)(uintptr_t)p->address,
			   sizeof(event_fd)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_clear_unicast_event(p->address, p->size, event_fd);
	if (rc)
		return rc;
	filp = fget(event_fd);
	if (!filp)
		return -EBADF;
	if (filp->f_op != &nv_rs_modeset_fops || !filp->private_data) {
		fput(filp);
		return -EINVAL;
	}
	ev_f = filp->private_data;
	if (atomic_read(&ev_f->fd_role) != NV_RS_FD_ROLE_UNICAST_EVENT) {
		fput(filp);
		return -EINVAL;
	}
	mutex_lock(&ev_f->lock);
	ev_f->unicast_event_pending = false;
	mutex_unlock(&ev_f->lock);
	fput(filp);
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 4u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_fbcon_disabled(struct nv_rs_modeset_file *f,
					 const struct nv_rs_kms_ioctl_params *p)
{
	u32 device_handle = 0;
	bool exists;

	if (!p->address || p->size != NV_RS_KMS_SIMPLE_8B_SIZE)
		return -EINVAL;
	if (copy_from_user(&device_handle, (const void __user *)(uintptr_t)p->address,
			   sizeof(device_handle)))
		return -EFAULT;
	mutex_lock(&f->lock);
	exists = nv_rs_modeset_find_device_locked(f, device_handle) != NULL;
	mutex_unlock(&f->lock);
	return nv_rs_nvkms_validate_fbcon_disabled_userspace(p->address, p->size, exists ? 1 : 0);
}

static long nv_rs_modeset_ownership(struct nv_rs_modeset_file *f,
				    const struct nv_rs_kms_ioctl_params *p,
				    bool grab)
{
	u32 device_handle = 0;
	u32 zero = 0;
	struct nv_rs_kms_device_slot *dev;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_SIMPLE_8B_SIZE)
		return -EINVAL;
	if (copy_from_user(&device_handle, (const void __user *)(uintptr_t)p->address,
			   sizeof(device_handle)))
		return -EFAULT;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}

	if (grab) {
		rc = nv_rs_nvkms_ownership_grab(dev->rm_device_id, (u64)(uintptr_t)f, device_handle);
		if (rc == 0)
			dev->has_ownership = true;
	} else {
		rc = nv_rs_nvkms_ownership_release(dev->rm_device_id, (u64)(uintptr_t)f, device_handle);
		if (rc == 0) {
			/* Stock ownership release frees swap groups allocated on this device. */
			nv_rs_nvkms_state_rel_dev((u64)(uintptr_t)f, device_handle);
			dev->has_ownership = false;
		}
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;

	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 4u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_alloc_swap_group(struct nv_rs_modeset_file *f,
					   const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[9] = { 0 }; /* deviceHandle + headMask[8] (36 bytes) */
	const bool since_615 = nv_rs_kms_client_since_615(f);
	/* 615 has one headMask, for its one disp: deviceHandle, headMask, reply. */
	const u32 req_len = since_615 ? 8u : NV_RS_KMS_ALLOC_SWAP_GROUP_REPLY_OFFSET;
	u32 sg_handle = 0;
	struct nv_rs_kms_device_slot *dev;
	int rc;

	/* 580.178.04 NvKmsAllocSwapGroupParams: 40 bytes (deviceHandle + headMask[8] + reply). */
	if (!p->address || p->size != req_len + sizeof(sg_handle))
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, req_len))
		return -EFAULT;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, req[0]);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	if (dev->num_disps == 0) {
		rc = nv_rs_nvkms_validate_alloc_swap_group(p->address, p->size, since_615, &req[1]);
		if (rc) {
			mutex_unlock(&f->lock);
			mutex_unlock(&nv_rs_modeset_owner_lock);
			return rc;
		}
	}
	if (!nv_rs_modeset_is_owner_locked(f, dev)) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EPERM;
	}
	rc = nv_rs_nvkms_sg_alloc((u64)(uintptr_t)f, req[0], dev->rm_device_id,
				  &req[1], dev->num_disps, dev->num_heads, &sg_handle);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;

	if (copy_to_user((u8 __user *)(uintptr_t)p->address + req_len,
			 &sg_handle, sizeof(sg_handle))) {
		mutex_lock(&nv_rs_modeset_owner_lock);
		(void)nv_rs_nvkms_sg_free((u64)(uintptr_t)f, req[0], sg_handle);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EFAULT;
	}
	return 0;
}

static long nv_rs_modeset_free_swap_group(struct nv_rs_modeset_file *f,
					  const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[2] = { 0, 0 };
	u32 zero = 0;
	struct nv_rs_kms_device_slot *dev;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_FREE_SWAP_GROUP_SIZE)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_free_swap_group(p->address, p->size, req[0], req[1]);
	if (rc)
		return rc;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, req[0]);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	if (!nv_rs_modeset_is_owner_locked(f, dev)) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EPERM;
	}
	rc = nv_rs_nvkms_sg_free((u64)(uintptr_t)f, req[0], req[1]);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address +
			     NV_RS_KMS_FREE_SWAP_GROUP_REPLY_OFFSET,
			 &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static bool nv_rs_modeset_get_device_info(struct nv_rs_modeset_file *f,
					  u32 device_handle,
					  u32 *out_rm_dev_id,
					  u32 *out_num_disps,
					  u32 *out_num_heads,
					  struct nv_rs_kms_device **out_kms_dev)
{
	struct nv_rs_kms_device_slot *dev;
	bool found = false;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	if (dev) {
		if (out_rm_dev_id)
			*out_rm_dev_id = dev->rm_device_id;
		if (out_num_disps)
			*out_num_disps = dev->num_disps;
		if (out_num_heads)
			*out_num_heads = dev->num_heads;
		found = true;
		if (out_kms_dev) {
			*out_kms_dev = kms_dev_get(dev->kms_dev);
			/* kms_dev_get refuses a device whose GPU's removal has begun, before the removal revokes this
			 * slot: the handle then reads as already revoked, not as a device without display hardware
			 * (a NULL kms_dev), which IDLE_BASE_CHANNEL would answer with an empty success reply. */
			if (dev->kms_dev && !*out_kms_dev)
				found = false;
		}
	}
	mutex_unlock(&f->lock);
	return found;
}

static bool nv_rs_modeset_find_conn_type(struct nv_rs_modeset_file *f,
					 u32 device_handle, u32 disp_handle,
					 u32 dpy_id, u32 *out_rm_dev_id,
					 u32 *out_conn_type)
{
	struct nv_rs_kms_device_slot *dev;
	bool found = false;
	u32 i;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	if (dev && disp_handle >= 1u && disp_handle <= dev->num_disps) {
		for (i = 0; i < dev->num_conns; i++) {
			if (dev->conns[i].dpy_id == dpy_id) {
				if (out_rm_dev_id)
					*out_rm_dev_id = dev->rm_device_id;
				if (out_conn_type)
					*out_conn_type = dev->conns[i].type;
				found = true;
				break;
			}
		}
	}
	mutex_unlock(&f->lock);
	return found;
}

static bool nv_rs_modeset_has_disp(struct nv_rs_modeset_file *f,
				   u32 device_handle, u32 disp_handle)
{
	struct nv_rs_kms_device_slot *dev;
	bool found = false;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	if (dev && disp_handle >= 1u && disp_handle <= dev->num_disps)
		found = true;
	mutex_unlock(&f->lock);
	return found;
}

static bool nv_rs_modeset_has_disp_head(struct nv_rs_modeset_file *f,
					u32 device_handle, u32 disp_handle, u32 head)
{
	struct nv_rs_kms_device_slot *dev;
	bool found = false;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	if (dev && disp_handle >= 1u && disp_handle <= dev->num_disps &&
	    head < dev->num_heads)
		found = true;
	mutex_unlock(&f->lock);
	return found;
}

/* Caller must hold f->lock. */
static struct nv_rs_kms_device_slot *nv_rs_modeset_find_disp_head_locked(
	struct nv_rs_modeset_file *f, u32 device_handle, u32 disp_handle, u32 head)
{
	struct nv_rs_kms_device_slot *dev;

	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	if (!dev || disp_handle < 1u || disp_handle > dev->num_disps ||
	    head >= dev->num_heads || head >= NV_RS_KMS_MAX_HEADS)
		return NULL;
	return dev;
}

/* Caller must hold nv_rs_modeset_owner_lock and f->lock in that order. */
static int nv_rs_modeset_authorize_disp_head_locked(struct nv_rs_modeset_file *f,
						    u32 device_handle, u32 disp_handle,
						    u32 head, bool allow_layer_perms,
						    struct nv_rs_kms_device **out_kms_dev)
{
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_device *kms_dev;
	bool authorized = false;
	bool removing = false;
	u32 head_dpy_mask = 0;

	dev = nv_rs_modeset_find_disp_head_locked(f, device_handle, disp_handle, head);
	if (!dev)
		return -EINVAL;
	kms_dev = dev->kms_dev;
	if (kms_dev) {
		mutex_lock(&nv_rs_kms_lock);
		removing = kms_dev_removing_locked(kms_dev);
		head_dpy_mask = kms_dev->heads[head].hw_dpy_id ?
				kms_dev->heads[head].hw_dpy_id :
				kms_dev->heads[head].dpy_id;
		mutex_unlock(&nv_rs_kms_lock);
	}
	if (nv_rs_modeset_is_owner_locked(f, dev)) {
		authorized = true;
	} else if (allow_layer_perms) {
		if (nv_rs_nvkms_perm_has_head((u64)(uintptr_t)f, dev->rm_device_id,
					      disp_handle - 1u, head, head_dpy_mask,
					      1u /* main layer */) != 0)
			authorized = true;
	}
	if (!authorized)
		return -EPERM;
	if (!kms_dev || removing)
		return -ENODEV;
	if (out_kms_dev)
		*out_kms_dev = kms_dev;
	return 0;
}

static long nv_rs_modeset_set_cursor_image(struct nv_rs_modeset_file *f,
					   const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[4] = { 0, 0, 0, 0 }; /* deviceHandle, dispHandle, head, surfaceHandle */
	struct nv_rs_kms_device *kms_dev = NULL;
	bool removing = false;
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != 52u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_set_cursor_image(p->address, p->size, req[0], req[1], req[2]);
	if (rc)
		return rc;
	/* Hold owner_lock -> f->lock -> commit_lock -> nv_rs_kms_lock continuously across
	 * authorization, surface lookup, and Core cursor submission to prevent ownership TOCTOU. */
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	rc = nv_rs_modeset_authorize_disp_head_locked(f, req[0], req[1], req[2], false, &kms_dev);
	if (rc) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return rc;
	}
	if (req[3] != 0 && !nv_rs_nvkms_surface_exists((u64)(uintptr_t)f, req[0], req[3])) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	mutex_lock(&kms_dev->commit_lock);
	mutex_lock(&nv_rs_kms_lock);
	removing = kms_dev_removing_locked(kms_dev);
	mutex_unlock(&nv_rs_kms_lock);
	if (removing || !kms_dev->disp_bar0 || !kms_dev->hw_channels_ready ||
	    !kms_dev->cursor_ready[req[2]]) {
		rc = -ENODEV;
	} else if (req[3] == 0) {
		struct nv_rs_kms_head_commit c;
		void __iomem *core_ctrl = kms_dev->disp_bar0 + 0x000U;
		u32 head_stride = nvdisp_core_is_c9_plus(kms_dev) ? 0x800U : 0x400U;

		if (!kms_dev->core_pb.cpu_va ||
		    !nvdisp_pb_make_room(core_ctrl, &kms_dev->core_pb,
					 &kms_dev->core_put, 64U)) {
			rc = -EBUSY;
		} else {
			memset(&c, 0, sizeof(c));
			c.head = req[2];
			kms_hw_push_cursor_core(kms_dev,
						NVDISP_CORE_HEAD_BASE + req[2] * head_stride, &c);
			nvdisp_pb_push1(&kms_dev->core_pb, &kms_dev->core_put,
					NVDISP_CORE_UPDATE, 0x1U);
			nvdisp_pb_kickoff(core_ctrl, kms_dev->core_put);
			mutex_lock(&nv_rs_kms_lock);
			kms_dev->heads[req[2]].cursor_surface_handle = 0;
			kms_dev->heads[req[2]].hw_cursor_handle_id = 0;
			kms_dev->heads[req[2]].hw_cursor_w = 0;
			mutex_unlock(&nv_rs_kms_lock);
			rc = 0;
		}
	} else {
		rc = -ENODEV;
	}
	mutex_unlock(&kms_dev->commit_lock);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 48u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_move_cursor(struct nv_rs_modeset_file *f,
				      const struct nv_rs_kms_ioctl_params *p)
{
	struct {
		u32 device_handle;
		u32 disp_handle;
		u32 head;
		s16 x;
		s16 y;
	} req;
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_device *kms_dev = NULL;
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != 20u)
		return -EINVAL;
	if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_move_cursor(p->address, p->size, req.device_handle,
					      req.disp_handle, req.head);
	if (rc)
		return rc;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, req.device_handle);
	if (!dev || req.disp_handle < 1u || req.disp_handle > dev->num_disps ||
	    req.head >= dev->num_heads) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	/* Require exclusive display-control ownership before programming shared CursorImm MMIO. */
	if (!nv_rs_modeset_is_owner_locked(f, dev)) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EPERM;
	}
	kms_dev = dev->kms_dev;
	if (!kms_dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EOPNOTSUPP;
	}
	mutex_lock(&nv_rs_kms_lock);
	if (kms_dev->disp_bar0 && kms_dev->cursor_ready[req.head] &&
	    kms_dev->caps.cursor_channel_class != 0) {
		void __iomem *cur_ctrl = kms_dev->disp_bar0 + 0x58000U +
					 req.head * NV_UDISP_CHANNEL_STRIDE;
		u32 pos = (((u32)(s32)req.y & 0xffffU) << 16) |
			  ((u32)(s32)req.x & 0xffffU);

		if (readl(cur_ctrl + 0x008U) >= 2U) {
			writel(pos, cur_ctrl + 0x208U);
			writel(0U, cur_ctrl + 0x200U);
			kms_dev->heads[req.head].cursor_x = req.x;
			kms_dev->heads[req.head].cursor_y = req.y;
			rc = 0;
		} else {
			rc = -EBUSY;
		}
	} else {
		rc = -EOPNOTSUPP;
	}
	mutex_unlock(&nv_rs_kms_lock);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 16u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_set_lut(struct nv_rs_modeset_file *f,
				  const struct nv_rs_kms_ioctl_params *p)
{
	u8 req_buf[68];
	u32 req[3] = { 0, 0, 0 };
	u32 in_surf = 0, out_surf = 0;
	u8 in_en = 0, out_en = 0;
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_device *kms_dev = NULL;
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != 72u)
		return -EINVAL;
	if (copy_from_user(req_buf, (const void __user *)(uintptr_t)p->address, sizeof(req_buf)))
		return -EFAULT;
	memcpy(req, req_buf, sizeof(req));
	rc = nv_rs_nvkms_validate_set_lut(p->address, p->size, req[0], req[1], req[2]);
	if (rc)
		return rc;
	/* NvKmsSetLutCommonParams starts at +0x0c: inputLut/outputLut surface handles & enable flags. */
	memcpy(&in_surf, req_buf + 12u, 4u);
	in_en = req_buf[24u];
	memcpy(&out_surf, req_buf + 40u, 4u);
	out_en = req_buf[52u];
	/* Hold owner_lock -> f->lock -> commit_lock -> nv_rs_kms_lock continuously across
	 * head/display-scoped authorization, removal check, surface lookup, and Core LUT update. */
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_disp_head_locked(f, req[0], req[1], req[2]);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	kms_dev = dev->kms_dev;
	if (!kms_dev) {
		rc = nv_rs_modeset_authorize_disp_head_locked(f, req[0], req[1], req[2],
							      true, NULL);
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return rc ? rc : -ENODEV;
	}
	/* Reject callers with no candidate ownership or head layer permission before waiting
	 * on commit_lock so an unprivileged client cannot stall unrelated GPUs under owner_lock. */
	if (!nv_rs_modeset_is_owner_locked(f, dev) &&
	    nv_rs_nvkms_perm_has_head((u64)(uintptr_t)f, dev->rm_device_id,
				      req[1] - 1u, req[2], ~0u, 1u /* main layer */) == 0) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EPERM;
	}
	/* Serialize with concurrent DRM commits before reading the head's display binding so
	 * a delegated caller is judged against the post-commit binding and removal state. */
	mutex_lock(&kms_dev->commit_lock);
	rc = nv_rs_modeset_authorize_disp_head_locked(f, req[0], req[1], req[2], true, NULL);
	if (rc == 0) {
		if ((in_surf != 0 &&
		     !nv_rs_nvkms_surface_exists((u64)(uintptr_t)f, req[0], in_surf)) ||
		    (out_surf != 0 &&
		     !nv_rs_nvkms_surface_exists((u64)(uintptr_t)f, req[0], out_surf))) {
			rc = -EINVAL;
		} else if (!kms_dev->disp_bar0 || !kms_dev->hw_channels_ready ||
			   !kms_dev->core_pb.cpu_va) {
			rc = -ENODEV;
		} else if (in_en != 0 || out_en != 0 || in_surf != 0 || out_surf != 0) {
			/* Active LUT surface DMA upload requires LUT ctxdma binding; do not report fake success. */
			rc = -ENODEV;
		} else {
			void __iomem *core_ctrl = kms_dev->disp_bar0 + 0x000U;

			if (!nvdisp_pb_make_room(core_ctrl, &kms_dev->core_pb,
						 &kms_dev->core_put, 8U)) {
				rc = -EBUSY;
			} else {
				nvdisp_pb_push1(&kms_dev->core_pb, &kms_dev->core_put,
						NVDISP_CORE_UPDATE, 0x1U);
				nvdisp_pb_kickoff(core_ctrl, kms_dev->core_put);
				mutex_lock(&nv_rs_kms_lock);
				kms_dev->heads[req[2]].lut_seq++;
				mutex_unlock(&nv_rs_kms_lock);
				rc = 0;
			}
		}
	}
	mutex_unlock(&kms_dev->commit_lock);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 68u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_check_lut_notifier(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 };
	struct nv_rs_kms_device *kms_dev = NULL;
	u8 done = 0;
	int rc;

	if (!p->address || p->size != 20u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_check_lut_notifier(p->address, p->size, req[0], req[1], req[2]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp_head(f, req[0], req[1], req[2]))
		return -EINVAL;
	if (!nv_rs_modeset_get_device_info(f, req[0], NULL, NULL, NULL, &kms_dev) || !kms_dev)
		return -ENODEV;
	mutex_lock(&nv_rs_kms_lock);
	if (!kms_dev->disp_bar0 || !kms_dev->hw_channels_ready) {
		mutex_unlock(&nv_rs_kms_lock);
		kms_close_device(kms_dev);
		return -ENODEV;
	}
	done = (readl(kms_dev->disp_bar0 + 0x000U) == readl(kms_dev->disp_bar0 + 0x004U)) ? 1u : 0u;
	mutex_unlock(&nv_rs_kms_lock);
	kms_close_device(kms_dev);
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 16u, &done, sizeof(done)))
		return -EFAULT;
	return 0;
}

/* Also the rule of QUERY_DPY_CRC32 (nvKmsOpenDevHasSubOwnerPermissionOrBetter in stock's QueryDpyCRC32).
 * [D] stock IdleBaseChannel (.text+0x1cb0, 580.178.04) returns FALSE, which nvkms_ioctl_common maps to -EPERM,
 * for an unknown device handle (handle 0 included) or a caller that is neither the modeset owner
 * (pDevEvo[0x4e]) nor the sub-owner. nv_rs_nvkms_perm_has is called under f->lock, as the other
 * SUB_OWNER-admitting gates do; it matches a committed SUB_OWNER acquire by this file on this GPU, where stock
 * matches the device handle (pDevEvo's sub-owner is one open device). Stock also admits a
 * privileged open (pOpenDev byte +0xe50), but only NVKMS's internal one has that flag, never an ioctl client. */
static bool nv_rs_modeset_file_is_owner(struct nv_rs_modeset_file *f, u32 device_handle)
{
	struct nv_rs_kms_device_slot *dev;
	bool owner;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	owner = dev && (nv_rs_modeset_is_owner_locked(f, dev) ||
			nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 3u /* SUB_OWNER */));
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	return owner;
}

/* [D] stock 580.178.04 (.text+0x1cb0) skips heads whose committed activeDpys is empty and polls every selected
 * head until all are idle or 2 s passed. hs->active is that committed state. A head without a window channel
 * (win_ready false) has no main layer to wait on; stock never has an active head in that state, so it is skipped. */
static bool kms_head_base_idle(struct nv_rs_kms_device *dev, u32 head)
{
	void __iomem *ctrl = dev->disp_bar0 + 0x10000U + head * NV_UDISP_CHANNEL_STRIDE;
	u32 get = readl(ctrl + 0x000U);

	/* An all-ones read means the device is gone: never idle. */
	return get != ~0U && get == readl(ctrl + 0x004U);
}

#define NV_RS_KMS_IDLE_TIMEOUT_US 2000000LL

/* NvKmsIdleBaseChannelParams, 36 bytes: request {deviceHandle, subDevicesPerHead[4]} at +0, reply
 * {stopSubDevicesPerHead[4]} at +20, the heads still busy at the timeout. The ioctl succeeds either way.
 * [D] Stock waits 200 s instead of 2 s when pDevEvo field 0x272 is neither 0 nor 7 (a simulation platform
 * in nvExceedsTimeoutUSec; not applicable to real GPUs).
 * [D] Stock does not stop the busy channels: IdleBaseChannelAll() only reports them, whatever its comment says.
 * [D] Stock decides "busy" per hw head from RM NVC370 GET_CHANNEL_INFO (state != IDLE) on the main layer
 * channel, and an RM failure counts as idle; a head with a headSurface channel (this driver has none) is
 * judged by its flip queue alone. Here the window channel's PUT (+0x000) != GET (+0x004) is used,
 * the offsets of NVC37E/NVC57E/NVC67E_PUT/GET and of this file's own nvdisp_pb_wait_idle(); a failed
 * (all-ones) read counts as busy instead. */
static long nv_rs_modeset_idle_base_channel(struct nv_rs_modeset_file *f,
					    const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[5] = { 0, 0, 0, 0, 0 }, stop[4];
	struct nv_rs_kms_device *kms_dev = NULL;
	ktime_t deadline;
	bool all_idle;
	u32 head;
	int rc;

	if (!p->address || p->size != 36u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_idle_base_channel(p->address, p->size, req[0]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_file_is_owner(f, req[0]))
		return -EPERM;
	/* The handle was freed since the owner check: unknown handle, as above. */
	if (!nv_rs_modeset_get_device_info(f, req[0], NULL, NULL, NULL, &kms_dev))
		return -EPERM;
	/* [D] stock returns TRUE with the reply zeroed when the device has no display (no pDispEvo). */
	if (!kms_dev) {
		memset(stop, 0, sizeof(stop));
		goto reply;
	}
	deadline = ktime_add_us(ktime_get(), NV_RS_KMS_IDLE_TIMEOUT_US);
	for (;;) {
		all_idle = true;
		memset(stop, 0, sizeof(stop));
		mutex_lock(&nv_rs_kms_lock);
		/* Stock reports success with an empty reply when there is no display hardware to poll. */
		if (!kms_dev->disp_bar0 || !kms_dev->hw_channels_ready) {
			mutex_unlock(&nv_rs_kms_lock);
			break;
		}
		for (head = 0; head < kms_dev->num_heads && head < 4u; head++) {
			if (!(req[1 + head] & 1u) || !kms_dev->heads[head].active ||
			    !kms_dev->win_ready[head])
				continue;
			if (!kms_head_base_idle(kms_dev, head)) {
				stop[head] = 1u;
				all_idle = false;
			}
		}
		/* The lock is dropped while waiting so a busy channel does not stall other ioctls. */
		mutex_unlock(&nv_rs_kms_lock);
		if (all_idle || ktime_after(ktime_get(), deadline))
			break;
		usleep_range(100, 200);
	}
	kms_close_device(kms_dev);
	/* shortcut: PUT/GET stands in for the RM channel state; switch to NVC370 GET_CHANNEL_INFO once the
	 * display RM control object (NVC372_DISPLAY_SW) is allocated by this driver. */
reply:
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 20u, stop, sizeof(stop)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_declare_dynamic_dpy_interest(const struct nv_rs_kms_ioctl_params *p)
{
	u32 zero = 0;
	/* Stock's handler does nothing and succeeds in every release (DeclareDynamicDpyInterest in nvkms.c of
	 * 580.178.04, 615.71.09 and 620.85.02): only DECLARE_EVENT_INTEREST selects events. */
	int rc = nv_rs_nvkms_validate_declare_dynamic_dpy_interest(p->address, p->size);

	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 16u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_grant_permissions(struct nv_rs_modeset_file *f,
					    const struct nv_rs_kms_ioctl_params *p)
{
	/* NvKmsGrantPermissionsRequest: +0x00 s32 fd, +0x04 u32 deviceHandle,
	 * +0x08 NvKmsPermissions { u32 type, u8 payload[] }. */
	const bool since_615 = nv_rs_kms_client_since_615(f);
	const u32 req_len = 12u + nv_rs_kms_client_perm_bytes(f);
	u8 req_buf[12u + NV_RS_KMS_PERM_BYTES_580] = { 0 };
	s32 grant_fd = -1;
	u32 dev_handle = 0, perm_type = 0;
	u32 zero = 0;
	struct file *filp;
	struct nv_rs_modeset_file *grant_f;
	struct nv_rs_kms_device_slot *dev;
	bool authorized = false;
	bool via_sub_owner = false;
	int rc;

	if (!p->address || p->size != req_len + sizeof(zero))
		return -EINVAL;
	if (copy_from_user(req_buf, (const void __user *)(uintptr_t)p->address, req_len))
		return -EFAULT;
	memcpy(&grant_fd, req_buf + 0x00, 4);
	memcpy(&dev_handle, req_buf + 0x04, 4);
	memcpy(&perm_type, req_buf + 0x08, 4);
	rc = nv_rs_nvkms_validate_grant_permissions(p->address, p->size, since_615, dev_handle,
						    grant_fd, perm_type);
	if (rc)
		return rc;
	filp = fget(grant_fd);
	if (!filp)
		return -EBADF;
	if (filp->f_op != &nv_rs_modeset_fops || !filp->private_data) {
		fput(filp);
		return -EINVAL;
	}
	grant_f = filp->private_data;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, dev_handle);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return -EINVAL;
	}
	/* Enforce stock 580 issuer authority: device owner may grant FLIPPING/MODESET/SUB_OWNER;
	 * SUB_OWNER may grant FLIPPING/MODESET; unauthorized clients receive -EPERM. */
	if (nv_rs_modeset_is_owner_locked(f, dev))
		authorized = true;
	else if ((perm_type == 1u || perm_type == 2u) &&
		 nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 3u /* SUB_OWNER */))
		authorized = true;
	if (!authorized) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return -EPERM;
	}
	if (atomic_cmpxchg(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH, NV_RS_FD_ROLE_RESERVING) !=
	    NV_RS_FD_ROLE_FRESH) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return -EINVAL;
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);

	/* Write the 4-byte zero reply BEFORE publishing the grant so a reply fault leaves
	 * zero grant published and restores grant_f to NV_RS_FD_ROLE_FRESH for retry. */
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + req_len, &zero, sizeof(zero))) {
		atomic_set(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH);
		fput(filp);
		return -EFAULT;
	}

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, dev_handle);
	authorized = false;
	via_sub_owner = false;
	if (dev) {
		if (nv_rs_modeset_is_owner_locked(f, dev))
			authorized = true;
		else if ((perm_type == 1u || perm_type == 2u) &&
			 nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 3u)) {
			authorized = true;
			via_sub_owner = true;
		}
	}
	if (!dev) {
		rc = -EINVAL;
	} else if (!authorized) {
		rc = -EPERM;
	} else {
		rc = nv_rs_nvkms_perm_grant((u64)(uintptr_t)f, dev_handle, dev->rm_device_id,
					    (u64)(uintptr_t)grant_f, perm_type, req_buf + 0x0c,
					    via_sub_owner ? 1u : 0u);
	}
	kms_settle_grant_fd(grant_f, dev ? dev->gpu_id : 0U, rc);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	fput(filp);
	return rc;
}

static long nv_rs_modeset_acquire_permissions(struct nv_rs_modeset_file *f,
					      const struct nv_rs_kms_ioctl_params *p)
{
	s32 grant_fd = -1;
	struct file *filp;
	struct nv_rs_modeset_file *grant_f;
	u32 rm_device_id = 0;
	u32 grant_gpu_id = 0;
	u32 dev_handle = 0;
	u32 perm_type = 0;
	u64 pending_token = 0;
	/* +0 deviceHandle, +4 NvKmsPermissions { u32 type, u8 payload[] } */
	u8 reply[8u + NV_RS_KMS_PERM_BYTES_580];
	const bool since_615 = nv_rs_kms_client_since_615(f);
	const u32 reply_len = 8u + nv_rs_kms_client_perm_bytes(f);
	u32 i;
	int rc;

	if (!p->address || p->size != sizeof(grant_fd) + reply_len)
		return -EINVAL;
	if (copy_from_user(&grant_fd, (const void __user *)(uintptr_t)p->address,
			   sizeof(grant_fd)))
		return -EFAULT;
	if (grant_fd < 0)
		return -EBADF;
	filp = fget(grant_fd);
	if (!filp)
		return -EBADF;
	if (filp->f_op != &nv_rs_modeset_fops || !filp->private_data) {
		fput(filp);
		return -EINVAL;
	}
	grant_f = filp->private_data;
	if (atomic_read(&grant_f->fd_role) != NV_RS_FD_ROLE_GRANT_PERM) {
		fput(filp);
		return -EINVAL;
	}

	memset(reply, 0, sizeof(reply));
	mutex_lock(&nv_rs_modeset_owner_lock);
	grant_gpu_id = grant_f->grant_gpu_id;
	rc = nv_rs_nvkms_perm_grant_rm_dev((u64)(uintptr_t)grant_f, &rm_device_id);
	if (rc) {
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return rc;
	}
	mutex_lock(&f->lock);
	for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
		if (f->devices[i].in_use &&
		    f->devices[i].rm_device_id == rm_device_id &&
		    f->devices[i].gpu_id == grant_gpu_id) {
			dev_handle = f->devices[i].handle;
			break;
		}
	}
	if (dev_handle == 0) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_validate_acquire_permissions(p->address, p->size, since_615, dev_handle,
						      grant_fd);
	if (rc == 0) {
		rc = nv_rs_nvkms_perm_acquire((u64)(uintptr_t)f, dev_handle, rm_device_id,
					      (u64)(uintptr_t)grant_f,
					      &perm_type, reply + 8u, &pending_token);
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc) {
		fput(filp);
		return rc;
	}

	memcpy(reply + 0u, &dev_handle, 4);
	memcpy(reply + 4u, &perm_type, 4);
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 4u, reply, reply_len)) {
		/* Un-reserve the held grant slot and remove acquisition so retry succeeds. */
		mutex_lock(&nv_rs_modeset_owner_lock);
		nv_rs_nvkms_perm_rollback((u64)(uintptr_t)f, dev_handle,
					  (u64)(uintptr_t)grant_f, pending_token);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return -EFAULT;
	}
	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_perm_commit((u64)(uintptr_t)grant_f, pending_token);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	fput(filp);
	return rc;
}

static long nv_rs_modeset_revoke_permissions(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	/* NvKmsRevokePermissionsRequest: +0x00 deviceHandle, +0x04 typeMask,
	 * +0x08 NvKmsPermissions { u32 type, u8 payload[] }. */
	const bool since_615 = nv_rs_kms_client_since_615(f);
	const u32 req_len = 12u + nv_rs_kms_client_perm_bytes(f);
	u8 req_buf[12u + NV_RS_KMS_PERM_BYTES_580] = { 0 };
	u32 dev_handle = 0, type_mask = 0, perm_type = 0;
	u32 zero = 0;
	struct nv_rs_kms_device_slot *dev;
	int rc;

	if (!p->address || p->size != req_len + sizeof(zero))
		return -EINVAL;
	if (copy_from_user(req_buf, (const void __user *)(uintptr_t)p->address, req_len))
		return -EFAULT;
	memcpy(&dev_handle, req_buf + 0x00, 4);
	memcpy(&type_mask, req_buf + 0x04, 4);
	memcpy(&perm_type, req_buf + 0x08, 4);
	rc = nv_rs_nvkms_validate_revoke_permissions(p->address, p->size, since_615, dev_handle,
						     type_mask);
	if (rc)
		return rc;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, dev_handle);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	if (type_mask == 0) {
		rc = nv_rs_nvkms_perm_revoke_expl((u64)(uintptr_t)f, dev->rm_device_id,
						  perm_type, req_buf + 0x0c);
	} else {
		/* Non-zero typeMask selects permission types only; ignore unused explicit payload. */
		rc = nv_rs_nvkms_perm_revoke((u64)(uintptr_t)f, dev->rm_device_id,
					     type_mask, 0u);
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + req_len, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_query_dpy_crc32(struct nv_rs_modeset_file *f,
					  const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* deviceHandle, dispHandle, head (0..=3) */
	struct nv_rs_kms_device *kms_dev = NULL;
	u32 comp_crc = 0, rg_crc = 0, out_crc = 0;
	u8 reply[24];
	int rc, crc_rc = -EOPNOTSUPP;

	if (!p->address || p->size != 36u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_query_dpy_crc32(p->address, p->size, req[0], req[1], req[2]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp_head(f, req[0], req[1], req[2]))
		return -EINVAL;
	/* Stock QueryDpyCRC32: only the modeset owner or sub-owner, as a query writes to the core channel. The
	 * lock is not held over the capture, which waits for the display engine: a file that loses
	 * ownership meanwhile finishes this one query. */
	if (!nv_rs_modeset_file_is_owner(f, req[0]))
		return -EPERM;
	if (nv_rs_modeset_get_device_info(f, req[0], NULL, NULL, NULL, &kms_dev) && kms_dev) {
		crc_rc = kms_get_crc32(kms_dev, req[2], &comp_crc, &rg_crc, &out_crc);
		kms_close_device(kms_dev);
	}

	/* Exact 580 reply at +0x0c (24 bytes): 3x { u32 value; u8 supported; u8 pad[3]; }.
	 * Only mark sources supported when backed by actual hardware CRC readout. */
	memset(reply, 0, sizeof(reply));
	if (crc_rc == 0) {
		memcpy(reply + 0u, &comp_crc, 4);
		reply[4] = 1u;
		memcpy(reply + 8u, &rg_crc, 4);
		reply[12] = 1u;
		memcpy(reply + 16u, &out_crc, 4);
		reply[20] = 1u;
	}
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 12u, reply, sizeof(reply)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_join_swap_group(struct nv_rs_modeset_file *f,
					  const struct nv_rs_kms_ioctl_params *p)
{
	/* Stock 580 NvKmsJoinSwapGroupRequest: +0x00 u32 numMembers,
	 * +0x04 member[128], each 20 B: deviceHandle, swapGroupHandle, fifoHandle, fd, specified. */
	u8 *buf;
	u8 newly_added[128];
	u32 num_members = 0, i, j;
	u32 zero = 0;
	int rc = 0;

	if (!p->address || p->size != 2568u)
		return -EINVAL;
	memset(newly_added, 0, sizeof(newly_added));
	buf = kzalloc(2564u, GFP_KERNEL);
	if (!buf)
		return -ENOMEM;
	if (copy_from_user(buf, (const void __user *)(uintptr_t)p->address, 2564u)) {
		kfree(buf);
		return -EFAULT;
	}
	memcpy(&num_members, buf, 4u);
	if (num_members == 0 || num_members > 128u) {
		kfree(buf);
		return -EINVAL;
	}
	/* Validate all declared members before mutating registry state. */
	for (i = 0; i < num_members; i++) {
		u32 m_dev = 0, m_sg = 0, m_fifo = 0;
		const u8 *mp = buf + 4u + i * 20u;

		memcpy(&m_dev, mp + 0u, 4u);
		memcpy(&m_sg, mp + 4u, 4u);
		memcpy(&m_fifo, mp + 8u, 4u);
		rc = nv_rs_nvkms_validate_join_swap_group(p->address, p->size, m_dev, m_sg);
		if (rc || m_fifo == 0) {
			kfree(buf);
			return rc ? rc : -EINVAL;
		}
	}
	mutex_lock(&nv_rs_modeset_owner_lock);
	for (i = 0; i < num_members; i++) {
		u32 m_dev = 0, m_sg = 0, m_fifo = 0;
		const u8 *mp = buf + 4u + i * 20u;

		memcpy(&m_dev, mp + 0u, 4u);
		memcpy(&m_sg, mp + 4u, 4u);
		memcpy(&m_fifo, mp + 8u, 4u);
		rc = nv_rs_nvkms_sg_join((u64)(uintptr_t)f, m_dev, m_sg, m_fifo);
		if (rc < 0) {
			for (j = 0; j < i; j++) {
				u32 r_dev = 0, r_sg = 0, r_fifo = 0;
				const u8 *rp = buf + 4u + j * 20u;

				if (!newly_added[j])
					continue;
				memcpy(&r_dev, rp + 0u, 4u);
				memcpy(&r_sg, rp + 4u, 4u);
				memcpy(&r_fifo, rp + 8u, 4u);
				(void)nv_rs_nvkms_sg_leave((u64)(uintptr_t)f, r_dev, r_sg, r_fifo);
			}
			break;
		}
		newly_added[i] = (rc == 0) ? 1u : 0u;
		rc = 0;
	}
	mutex_unlock(&nv_rs_modeset_owner_lock);
	kfree(buf);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 2564u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_leave_swap_group(struct nv_rs_modeset_file *f,
					   const struct nv_rs_kms_ioctl_params *p)
{
	/* Stock 580 NvKmsLeaveSwapGroupRequest: +0x00 u32 numMembers,
	 * +0x04 member[128], each 8 B: deviceHandle, deferredRequestFifoHandle. */
	u8 *buf;
	u32 num_members = 0, i;
	u32 zero = 0;
	int rc = 0;

	if (!p->address || p->size != 1032u)
		return -EINVAL;
	buf = kzalloc(1028u, GFP_KERNEL);
	if (!buf)
		return -ENOMEM;
	if (copy_from_user(buf, (const void __user *)(uintptr_t)p->address, 1028u)) {
		kfree(buf);
		return -EFAULT;
	}
	memcpy(&num_members, buf, 4u);
	if (num_members == 0 || num_members > 128u) {
		kfree(buf);
		return -EINVAL;
	}
	for (i = 0; i < num_members; i++) {
		u32 m_dev = 0, m_fifo = 0;
		const u8 *mp = buf + 4u + i * 8u;

		memcpy(&m_dev, mp + 0u, 4u);
		memcpy(&m_fifo, mp + 4u, 4u);
		rc = nv_rs_nvkms_validate_leave_swap_group(p->address, p->size, m_dev, m_fifo);
		if (rc) {
			kfree(buf);
			return rc;
		}
	}
	mutex_lock(&nv_rs_modeset_owner_lock);
	for (i = 0; i < num_members; i++) {
		u32 m_dev = 0, m_fifo = 0;
		const u8 *mp = buf + 4u + i * 8u;

		memcpy(&m_dev, mp + 0u, 4u);
		memcpy(&m_fifo, mp + 4u, 4u);
		/* Resolve recorded swap-group membership by FIFO handle (handle=0). */
		rc = nv_rs_nvkms_sg_leave((u64)(uintptr_t)f, m_dev, 0u, m_fifo);
		if (rc)
			break;
	}
	mutex_unlock(&nv_rs_modeset_owner_lock);
	kfree(buf);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 1028u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_set_swap_group_clip_list(struct nv_rs_modeset_file *f,
						   const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* deviceHandle, swapGroupHandle, nClipRects */
	struct nv_rs_kms_device_slot *dev;
	int rc;

	if (!p->address || p->size != 32u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_set_swap_group_clip_list(p->address, p->size,
							   req[0], req[1], req[2]);
	if (rc)
		return rc;
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, req[0]);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	if (!nv_rs_modeset_is_owner_locked(f, dev)) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EPERM;
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	/* Requires active hardware swap-group scanout channels. */
	return -ENODEV;
}

static long nv_rs_modeset_enable_vblank_sync_object(struct nv_rs_modeset_file *f,
						    const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* deviceHandle, dispHandle, head */
	int rc;

	if (!p->address || p->size != 20u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_enable_vblank_sync_object(p->address, p->size,
							    req[0], req[1], req[2]);
	if (rc)
		return rc;
	/* Stock EnableVblankSyncObject: GetPerOpenDisp, then !supportsSyncpts (Tegra-only) fails
	 * the call on a discrete GPU; nvKmsIoctl turns FALSE into -EINVAL. */
	return -EINVAL;
}

static long nv_rs_modeset_disable_vblank_sync_object(struct nv_rs_modeset_file *f,
						     const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[4] = { 0, 0, 0, 0 }; /* deviceHandle, dispHandle, head, handle */
	int rc;

	if (!p->address || p->size != 20u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_disable_vblank_sync_object(p->address, p->size,
							     req[0], req[1], req[2]);
	if (rc)
		return rc;
	/* Stock DisableVblankSyncObject fails on !supportsSyncpts like ENABLE. */
	return -EINVAL;
}

/* Two 12-byte stock commands with deviceHandle first; returns the device lookup result. */
static long kms_vrr_semaphore_request(struct nv_rs_modeset_file *f,
				      const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[2] = { 0, 0 }; /* deviceHandle, memFd / vrrSemaphoreIndex */
	int rc;

	if (!p->address || p->size != 12u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_vrr_semaphore_request(p->address, p->size, req[0]);
	if (rc)
		return rc;
	return nv_rs_modeset_get_device_info(f, req[0], NULL, NULL, NULL, NULL) ? 0 : -EINVAL;
}

/* Stock ExportVrrSemaphoreSurface: nvdisplay (C3 and later) sets supportsDisplayRate, so
 * nvAllocVrrEvo allocates no VRR semaphore surface and nvExportVrrSemaphoreSurface fails. */
static long nv_rs_modeset_export_vrr_semaphore_surface(struct nv_rs_modeset_file *f,
						       const struct nv_rs_kms_ioctl_params *p)
{
	long rc = kms_vrr_semaphore_request(f, p);

	return rc ? rc : -EINVAL;
}

/* Stock VrrSignalSemaphore: nvVrrSignalSemaphore is a no-op without the VRR semaphore surface. */
static long nv_rs_modeset_vrr_signal_semaphore(struct nv_rs_modeset_file *f,
					       const struct nv_rs_kms_ioctl_params *p)
{
	return kms_vrr_semaphore_request(f, p);
}

static long nv_rs_modeset_notify_vblank(struct nv_rs_modeset_file *f,
					const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[4] = { 0, 0, 0, 0 }; /* deviceHandle, dispHandle, head, eventFd */
	struct nv_rs_kms_device *kms_dev = NULL;
	struct nv_rs_kms_device_slot *dev;
	struct file *filp = NULL;
	struct nv_rs_modeset_file *ev_f = NULL;
	struct nv_rs_vblank_waiter *waiter = NULL;
	u32 zero = 0;
	s32 ev_fd;
	int rc, role;

	if (!p->address || p->size != 20u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_notify_vblank(p->address, p->size, req[0], req[1], req[2]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp_head(f, req[0], req[1], req[2]))
		return -EINVAL;

	ev_fd = (s32)req[3];
	if (ev_fd < 0)
		return -EBADF;
	filp = fget(ev_fd);
	if (!filp)
		return -EBADF;
	if (filp->f_op != &nv_rs_modeset_fops || !filp->private_data) {
		fput(filp);
		return -EINVAL;
	}
	ev_f = filp->private_data;
	role = atomic_read(&ev_f->fd_role);
	if (role != NV_RS_FD_ROLE_FRESH && role != NV_RS_FD_ROLE_UNICAST_EVENT) {
		fput(filp);
		return -EINVAL;
	}

	/* Write the zero reply before mutating ev_f->fd_role or linking the waiter so a
	 * fault here leaves zero side effects and cannot clobber concurrent registrations.
	 * It also goes before the KMS reference: the GPU's removal waits for every one of
	 * them, and a user page that faults or never resolves must not hold it. The device
	 * is taken afterwards and revalidated under f->lock below. */
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 16u, &zero, sizeof(zero))) {
		fput(filp);
		return -EFAULT;
	}

	if (!nv_rs_modeset_get_device_info(f, req[0], NULL, NULL, NULL, &kms_dev) || !kms_dev) {
		fput(filp);
		return -EINVAL;
	}

	waiter = kzalloc(sizeof(*waiter), GFP_KERNEL);
	if (!waiter) {
		kms_close_device(kms_dev);
		fput(filp);
		return -ENOMEM;
	}
	waiter->owner_file = f;
	waiter->owner_device_handle = req[0];
	waiter->ev_filp = filp;

	/* Follow lock order (f->lock -> nv_rs_kms_lock) and revalidate the device slot so
	 * concurrent FREE_DEVICE either removes our linked waiter or causes us to reject. */
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, req[0]);
	if (!dev || dev->kms_dev != kms_dev || req[1] < 1u || req[1] > dev->num_disps ||
	    req[2] >= dev->num_heads) {
		mutex_unlock(&f->lock);
		kfree(waiter);
		kms_close_device(kms_dev);
		fput(filp);
		return -EINVAL;
	}
	/* Reject physical-display NOTIFY_VBLANK when the head's HW IRQ is not armed so the
	 * caller never blocks forever waiting on an IRQ that is never raised. */
	if (kms_dev->has_physical_connectors &&
	    !kms_rearm_head_vblank_irq(kms_dev, req[2])) {
		mutex_unlock(&f->lock);
		kfree(waiter);
		kms_close_device(kms_dev);
		fput(filp);
		return -EOPNOTSUPP;
	}
	role = atomic_cmpxchg(&ev_f->fd_role,
			      NV_RS_FD_ROLE_FRESH,
			      NV_RS_FD_ROLE_UNICAST_EVENT);
	if (role != NV_RS_FD_ROLE_FRESH && role != NV_RS_FD_ROLE_UNICAST_EVENT) {
		mutex_unlock(&f->lock);
		kfree(waiter);
		kms_close_device(kms_dev);
		fput(filp);
		return -EINVAL;
	}
	mutex_lock(&nv_rs_kms_lock);
	{
		struct nv_rs_kms_head_state *hs = &kms_dev->heads[req[2]];
		unsigned long flags;

		waiter->is_hw = kms_dev->has_physical_connectors;
		waiter->arm_seq = (u64)atomic64_read(&hs->hw_vblank_seq);
		list_add_tail(&waiter->link, &hs->vblank_waiters);
		spin_lock_irqsave(&hs->vblank_work_lock, flags);
		atomic_inc(&hs->vblank_waiters_count);
		smp_mb__after_atomic();
		/* On physical displays, real HW vblank IRQs wake vblank_work via kms_vblank_irq_trampoline;
		 * re-check hw_vblank_seq after publishing the waiter so an IRQ racing between arm_seq
		 * and vblank_waiters_count still delivers promptly. As in the IRQ path, bring
		 * forward any watchdog still pending after the last semaphore control was freed. */
		if (kms_dev->has_physical_connectors) {
			if ((u64)atomic64_read(&hs->hw_vblank_seq) > waiter->arm_seq &&
			    nv_rs_kms_wq)
				mod_delayed_work(nv_rs_kms_wq, &hs->vblank_work, 0);
		} else if (nv_rs_kms_wq) {
			kms_start_vblank_locked(hs);
		}
		spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
	}
	mutex_unlock(&nv_rs_kms_lock);
	mutex_unlock(&f->lock);
	kms_close_device(kms_dev);
	return 0;
}

struct nv_rs_connector_class {
	u32 type;
	u32 signal;
	const char *name;
};

static struct nv_rs_connector_class nv_rs_connector_class(u32 type)
{
	/* NvKmsConnectorType and NvKmsConnectorSignalFormat from nvkms-api-types.h. */
	switch (type) {
	case NV_RS_KMS_CONN_DP:
	case NV_RS_KMS_CONN_EDP:
		return (struct nv_rs_connector_class){ 0, 3, "DP" };
	case NV_RS_KMS_CONN_VGA:
		return (struct nv_rs_connector_class){ 1, 0, "VGA" };
	case NV_RS_KMS_CONN_DVI:
		return (struct nv_rs_connector_class){ 3, 2, "DVI-D" };
	case NV_RS_KMS_CONN_HDMI:
		return (struct nv_rs_connector_class){ 6, 2, "HDMI" };
	default:
		return (struct nv_rs_connector_class){ 10, 5, "Unknown" };
	}
}

static u32 nv_rs_connector_group(u32 type, bool legacy)
{
	u32 connector_type = nv_rs_connector_class(type).type;

	/* The legacy namespace numbers CRT and DFP connectors independently. */
	return legacy ? (connector_type == 1) : connector_type;
}

/* Stock nvkms (AllocConnector in nvkms-rm.c) makes one connector per display ID and numbers
 * them in display-ID order: typeIndex per NvKmsConnectorType, legacyTypeIndex per CRT/DFP.
 * The two display IDs of a DP++ port are two connectors with consecutive DP indices. */
static u32 nv_rs_connector_index(const struct nv_rs_kms_device_slot *dev, u32 index, bool legacy)
{
	u32 group = nv_rs_connector_group(dev->conns[index].type, legacy);
	u32 i, ordinal = 0;

	for (i = 0; i < index; i++)
		if (nv_rs_connector_group(dev->conns[i].type, legacy) == group)
			ordinal++;
	return ordinal;
}

/* GetSignalFormat (nvkms-rm.c): the OR type and protocol, not the connector type, so the
 * TMDS display ID of a DP++ port reports TMDS. Without OR info, the connector's class. */
static u32 nv_rs_connector_signal(const struct nv_rs_kms_connector_info *ci)
{
	switch (ci->or_type) {
	case NV_RS_OR_TYPE_DAC:
		return 0u; /* VGA */
	case NV_RS_OR_TYPE_SOR:
		if (ci->or_protocol == NV_RS_OR_PROTO_SOR_LVDS_CUSTOM)
			return 1u; /* LVDS */
		if (ci->or_protocol == NVDISP_SOR_PROTO_DP_A ||
		    ci->or_protocol == NVDISP_SOR_PROTO_DP_B)
			return 3u; /* DP */
		return 2u; /* TMDS */
	case NV_RS_OR_TYPE_PIOR:
		return 2u; /* TMDS */
	case NV_RS_OR_TYPE_DSI:
		return 4u; /* DSI */
	default:
		return nv_rs_connector_class(ci->type).signal;
	}
}

/* Display and connector handles are one-based indices in the inventory protected by f->lock. */
static struct nv_rs_kms_device_slot *
nv_rs_modeset_discovery_connector_locked(struct nv_rs_modeset_file *f, const u32 req[3])
{
	struct nv_rs_kms_device_slot *dev = nv_rs_modeset_find_device_locked(f, req[0]);

	if (!dev || !req[1] || req[1] > dev->num_disps || !req[2] || req[2] > dev->num_conns)
		return NULL;
	return dev;
}

static long nv_rs_modeset_query_connector_static_data(struct nv_rs_modeset_file *f,
						      const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* deviceHandle, dispHandle, connectorHandle (1-based) */
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_connector_info ci;
	bool found = false;
	u8 reply[32] = { 0 };
	struct nv_rs_connector_class cls;
	u32 type_index = 0, legacy_index = 0, signal;
	int rc;

	if (!nv_rs_modeset_discovery_request(f, p, req, sizeof(req), sizeof(reply)))
		return -EPERM;
	rc = nv_rs_nvkms_validate_query_connector_static_data(p->address, p->size,
							      req[0], req[1], req[2]);
	if (rc)
		goto out;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_discovery_connector_locked(f, req);
	if (dev) {
		ci = dev->conns[req[2] - 1u];
		type_index = nv_rs_connector_index(dev, req[2] - 1u, false);
		legacy_index = nv_rs_connector_index(dev, req[2] - 1u, true);
		if (ci.physical_index == U32_MAX)
			ci.physical_index = req[2] - 1u; /* Public fallback for this handle. */
		if (ci.physical_location == U32_MAX)
			ci.physical_location = 0u;
		found = true;
	}
	mutex_unlock(&f->lock);
	if (!found)
		goto out;

	cls = nv_rs_connector_class(ci.type);
	signal = nv_rs_connector_signal(&ci);

	/* Exact 580 NvKmsQueryConnectorStaticDataReply at +0x0c (32 bytes):
	 * dpyId(+0), isDP(+4), isLvds(+5), locationOnChip(+6), legacyTypeIndex(+8),
	 * type(+12), typeIndex(+16), signalFormat(+20), physicalIndex(+24),
	 * physicalLocation(+28). Internal eDP is DP (isDP=1, isLvds=0). */
	memcpy(reply + 0u, &ci.dpy_id, 4);
	/* QueryConnectorStaticData (nvkms.c): isDP when the connector uses the DP library, which
	 * stock binds only to a display ID whose OR protocol is DP; isLvds and locationOnChip
	 * from the OR too. */
	reply[4] = (signal == 3u &&
		    (ci.type == NV_RS_KMS_CONN_DP || ci.type == NV_RS_KMS_CONN_EDP)) ? 1u : 0u;
	reply[5] = signal == 1u ? 1u : 0u; /* isLvds */
	reply[6] = ci.or_location == 0u ? 1u : 0u; /* locationOnChip */
	memcpy(reply + 8u, &legacy_index, 4);        /* legacyTypeIndex */
	memcpy(reply + 12u, &cls.type, 4);         /* type */
	memcpy(reply + 16u, &type_index, 4);         /* typeIndex */
	memcpy(reply + 20u, &signal, 4);            /* signalFormat */
	memcpy(reply + 24u, &ci.physical_index, 4); /* physicalIndex */
	memcpy(reply + 28u, &ci.physical_location, 4); /* physicalLocation */
out:
	return nv_rs_modeset_discovery_reply(p, reply, sizeof(reply), found);
}

static long nv_rs_modeset_query_connector_dynamic_data(struct nv_rs_modeset_file *f,
						       const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 };
	bool found = false;
	u8 reply[8] = { 0 };
	int rc;

	if (!nv_rs_modeset_discovery_request(f, p, req, sizeof(req), sizeof(reply)))
		return -EPERM;
	rc = nv_rs_nvkms_validate_query_connector_dynamic_data(p->address, p->size,
							       req[0], req[1], req[2]);
	if (rc)
		goto out;
	mutex_lock(&f->lock);
	found = nv_rs_modeset_discovery_connector_locked(f, req) != NULL;
	mutex_unlock(&f->lock);

	reply[0] = found; /* detectComplete */
out:
	return nv_rs_modeset_discovery_reply(p, reply, sizeof(reply), found);
}

/* nvGetDpyEvoFromDispEvo takes the first entry that intersects the
 * supplied ID. Use that entry's own ID for the EDID. Hold f->lock. */
static int nv_rs_modeset_dpy_index_locked(const struct nv_rs_kms_device_slot *dev,
					 u32 disp_handle, u32 dpy_id)
{
	u32 i;

	if (!dev || disp_handle < 1u || disp_handle > dev->num_disps)
		return -EINVAL;
	for (i = 0; i < dev->num_conns; i++) {
		if (dev->conns[i].dpy_id & dpy_id)
			return (int)i;
	}
	return -EINVAL;
}

static long nv_rs_modeset_query_dpy_static_data(struct nv_rs_modeset_file *f,
						const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* deviceHandle, dispHandle, dpyId */
	struct nv_rs_kms_device_slot *dev;
	/* Stock NvKmsQueryDpyStaticDataReply (nvkms-api.h). isHDRCapable came with 615; it stays FALSE, like supportsHDR
	 * in the reply of QUERY_DPY_DYNAMIC_DATA. */
	struct {
		u32 connector_handle;
		u32 type;
		char dp_address[64];
		u8 mobile_internal;
		u8 is_dp_mst;
		u32 head_mask;
		u8 is_hdr_capable;
		u8 pad[3];
	} reply = { 0 };
	const bool since_615 = nv_rs_kms_client_since_615(f);
	const u32 reply_len = since_615 ? 84u : 80u;
	int index, rc;

	static_assert(sizeof(reply) == 84);
	if (!p->address || p->size != 12u + reply_len)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	req[1] = nv_rs_kms_client_disp(f, req[1]);
	rc = nv_rs_nvkms_validate_query_dpy_static_data(p->address, p->size, since_615,
							req[0], req[1], req[2]);
	if (rc)
		return rc;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, req[0]);
	index = nv_rs_modeset_dpy_index_locked(dev, req[1], req[2]);
	if (index >= 0) {
		const struct nv_rs_kms_connector_info *ci = &dev->conns[index];

		reply.connector_handle = (u32)index + 1u;
		reply.type = ci->display_type;
		reply.mobile_internal = ci->internal;
		reply.is_dp_mst = ci->is_dp_mst;
		reply.head_mask = ci->possible_heads;
	}
	mutex_unlock(&f->lock);
	if (!reply.connector_handle)
		return -EINVAL;

	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 12u, &reply, reply_len))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_query_dpy_dynamic_data(struct nv_rs_modeset_file *f,
						 const struct nv_rs_kms_ioctl_params *p)
{
	u8 req_hdr[22];
	u32 dev_h, disp_h, dpy_id;
	u8 force_conn, force_disconn, override_edid, ignore_edid;
	u16 ov_edid_len = 0;
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_device *kms_dev = NULL;
	struct nv_rs_kms_connector_info ci;
	u8 *edid_buf = NULL;
	u8 *reply = NULL;
	u32 edid_len = 0;
	u32 max_pclk_khz = 1620000u; /* 1.62 GHz display max pixel clock */
	u8 connected;
	u8 monitor_name[14] = { 0 }; /* E-EDID monitor name is at most 13 bytes. */
	u32 type_index = 0;
	struct nv_rs_connector_class cls;
	int index, rc;

	/* 615 adds maxWidthInPixels/maxHeightInPixels before vrrType (620 also allmCapable before
	 * supportsHDR, in padding) and edid.isNativeDID before edid.buffer: edid.bufferSize and edid.valid
	 * move up 8 bytes, edid.buffer 9. */
	const bool since_615 = nv_rs_kms_client_since_615(f);
	const u32 edid_off = since_615 ? 0x0d6u : 0x0ceu;
	const u32 edid_buf_off = since_615 ? 0x0dau : 0x0d1u;
	const u32 reply_len = since_615 ? 0x8918u : 0x8910u;

	if (!p->address || p->size != 0x818u + reply_len)
		return -EINVAL;
	if (copy_from_user(req_hdr, (const void __user *)(uintptr_t)p->address, sizeof(req_hdr)))
		return -EFAULT;
	memcpy(&dev_h, req_hdr + 0u, 4);
	memcpy(&disp_h, req_hdr + 4u, 4);
	disp_h = nv_rs_kms_client_disp(f, disp_h);
	memcpy(&dpy_id, req_hdr + 8u, 4);
	force_conn = req_hdr[12];
	force_disconn = req_hdr[13];
	override_edid = req_hdr[14];
	ignore_edid = req_hdr[15];
	memcpy(&ov_edid_len, req_hdr + 20u, sizeof(ov_edid_len));

	rc = nv_rs_nvkms_validate_query_dpy_dynamic_data(p->address, p->size, since_615,
							 dev_h, disp_h, dpy_id);
	if (rc)
		return rc;
	if (override_edid && (ov_edid_len < 128u || ov_edid_len > 2048u))
		return -EINVAL;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, dev_h);
	index = nv_rs_modeset_dpy_index_locked(dev, disp_h, dpy_id);
	if (index >= 0) {
		kms_dev = kms_dev_get(dev->kms_dev);
		ci = dev->conns[index];
		type_index = nv_rs_connector_index(dev, index, false);
	}
	mutex_unlock(&f->lock);
	if (!kms_dev)
		return -EINVAL;

	edid_buf = kzalloc(NV_RS_KMS_EDID_MAX_BYTES, GFP_KERNEL);
	if (!edid_buf) {
		kms_close_device(kms_dev);
		return -ENOMEM;
	}
	reply = kvzalloc(reply_len, GFP_KERNEL);
	if (!reply) {
		kfree(edid_buf);
		kms_close_device(kms_dev);
		return -ENOMEM;
	}

	connected = ci.connected ? 1u : 0u;
	if (force_conn)
		connected = 1u;
	if (force_disconn)
		connected = 0u;

	/* Only the sink's own EDID is read from the device. An override comes from the caller's memory, so the KMS
	 * reference goes before that copy: a user page that faults or never resolves must not hold the GPU's removal,
	 * which waits for every reference of the device. */
	if (kms_dev && (!connected || ignore_edid || override_edid)) {
		kms_close_device(kms_dev);
		kms_dev = NULL;
	}

	if (connected) {
		if (ignore_edid) {
			edid_len = 0;
		} else if (override_edid) {
			if (copy_from_user(edid_buf,
					   (const u8 __user *)(uintptr_t)p->address + 22u,
					   ov_edid_len)) {
				kvfree(reply);
				kfree(edid_buf);
				return -EFAULT;
			}
			edid_len = ov_edid_len;
		} else if (kms_dev) {
			(void)kms_get_edid(kms_dev, ci.dpy_id, edid_buf,
					   NV_RS_KMS_EDID_MAX_BYTES, &edid_len);
		}
	}
	if (kms_dev) {
		kms_close_device(kms_dev);
		kms_dev = NULL;
	}

	/* shortcut: maxWidth/HeightInPixels (615) and allmCapable (620) stay 0, like the
	 * device caps in this driver's ALLOC_DEVICE reply; fill them once caps are reported.
	 * edid.isNativeDID (615 reply+0x0d9) stays 0: only an EDID passes the header check below.
	 * Exact 580 NvKmsQueryDpyDynamicDataReply starting at +0x818 (0x8910 bytes):
	 * reply+0x000 name[128], reply+0x080 maxPixelClockKHz(u32), reply+0x084 connected(u8),
	 * reply+0x086 physicalDimensions{heightInCM,widthInCM},
	 * reply+0x0ce edid.bufferSize(u16), reply+0x0d0 edid.valid(u8), reply+0x0d1 edid.buffer[]. */
	if (edid_len >= 128u && edid_len <= 2048u) {
		static const u8 edid_hdr[8] = { 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00 };
		u8 csum = 0;
		u32 b;
		bool base_valid = (memcmp(edid_buf, edid_hdr, sizeof(edid_hdr)) == 0);

		for (b = 0; b < 128u && base_valid; b++)
			csum += edid_buf[b];
		if (base_valid && csum == 0u) {
			u16 bsz = (u16)edid_len;

			(void)nv_rs_nvkms_edid_name(edid_buf, edid_len, monitor_name,
						    sizeof(monitor_name));
			reply[0x086u] = edid_buf[22]; /* heightInCM */
			reply[0x087u] = edid_buf[21]; /* widthInCM */
			memcpy(reply + edid_off, &bsz, sizeof(bsz));
			reply[edid_off + 2u] = 1u; /* edid.valid */
			memcpy(reply + edid_buf_off, edid_buf, edid_len);
		}
	}
	cls = nv_rs_connector_class(ci.type);
	if (monitor_name[0])
		snprintf((char *)reply, 128, "%s (%s-%u)", monitor_name, cls.name, type_index);
	else
		snprintf((char *)reply, 128, "%s-%u", cls.name, type_index);
	memcpy(reply + 0x080u, &max_pclk_khz, sizeof(max_pclk_khz));
	reply[0x084u] = connected;
	/* E-EDID 1.4 Table 3.12 requires both values for a physical size. */
	if (!reply[0x086u] || !reply[0x087u])
		memset(reply + 0x086u, 0, 2);

	rc = copy_to_user((u8 __user *)(uintptr_t)p->address + 0x818u, reply, reply_len) ? -EFAULT : 0;
	kvfree(reply);
	kfree(edid_buf);
	return rc;
}

/* Validate stock 580 NvKmsModeValidationParams (176 bytes at req+12) against a candidate timing.
 * Returns true if the mode satisfies all supplied constraints, false otherwise. */
static bool nv_rs_frequency_in_ranges(const u8 *ranges, u64 frequency)
{
	u32 count, i;

	memcpy(&count, ranges + 4u, sizeof(count));
	if (!count)
		return true;
	if (count > 8u)
		return false;
	for (i = 0; i < count; i++) {
		u32 high, low;

		memcpy(&high, ranges + 8u + i * 8u, sizeof(high));
		memcpy(&low, ranges + 12u + i * 8u, sizeof(low));
		/* ValidateMode uses strict bounds and a rounded one-percent tolerance. */
		if (frequency > div_u64((u64)low * 99u + 50u, 100u) &&
		    frequency < div_u64((u64)high * 101u + 50u, 100u))
			return true;
	}
	return false;
}

static bool nv_rs_modeset_check_mode_validation(const u8 *mv,
						const u8 *resolved_syncs,
						const struct nv_rs_nvkms_mode_timing *mt,
						u64 pclk_hz, u32 refresh_mhz,
						bool hdmi3d,
						const char **out_reason)
{
	u32 stereo_mode, dsc_mode, dsc_bpp, overrides;
	u64 hsync_hz;
	bool h_ok, v_ok;

	if (out_reason)
		*out_reason = NULL;
	if (!mv || !resolved_syncs || !mt || mt->htotal == 0 || mt->vtotal == 0)
		return false;
	/* Stock ValidateModeTimings (nvkms-modepool.c:1535-1539): unconditionally
	 * reject interlaced frame-packed HDMI 3D modes. Stock's reason string ends
	 * with a period so LogModeValidationEnd (nvkms-modepool.c:917-929) emits
	 * "supported..\n". */
	if (hdmi3d && (mt->flags & 0x10u)) {
		if (out_reason)
			*out_reason = "Interlaced frame packed HDMI 3D modes are not supported.";
		return false;
	}
	if (nv_rs_nvkms_mode_validate(mt, 16384u, 16384u, 2400000u) != 0)
		return false;

	/* NvKmsModeValidationParams offsets (stock 580 nvkms-api.h):
	 * +4 stereoMode(u32), +12 validSyncs { +0 ignoreEdid(u8), +4 horizSyncHz(72 B),
	 * +76 vertRefreshHz1k(72 B) }, +160 dscMode(u32), +164 dscOverrideBitsPerPixelX16(u32). */
	memcpy(&stereo_mode, mv + 4u, 4);
	memcpy(&overrides, mv + 8u, 4);
	memcpy(&dsc_mode, mv + 160u, 4);
	memcpy(&dsc_bpp, mv + 164u, 4);
	if (stereo_mode != 0u || dsc_mode > 2u)
		return false;
	if (dsc_bpp != 0u && (dsc_bpp < 128u || dsc_bpp > 512u))
		return false;

	/* Clock per horizontal period, rounded as in stock axb_div_c(pixelClockHz, 1, hTotal).
	 * Enforce only resolved, validated client sync ranges (CLIENT_BEFORE_EDID, or
	 * CLIENT_AFTER_EDID when it won priority); deferring EDID/conservative enforcement
	 * is intentional (stock divergence SD-4863). */
	hsync_hz = (pclk_hz <= (~(u64)0) - (u64)(mt->htotal / 2u)) ?
		   div_u64(pclk_hz + (u64)(mt->htotal / 2u), mt->htotal) :
		   div_u64(pclk_hz, mt->htotal);
	h_ok = (overrides & (1u << 2)) ||
	       !nvkms_sync_source_is_client(resolved_syncs + 4u) ||
	       nv_rs_frequency_in_ranges(resolved_syncs + 4u, hsync_hz);
	v_ok = (overrides & (1u << 3)) ||
	       !nvkms_sync_source_is_client(resolved_syncs + 76u) ||
	       nv_rs_frequency_in_ranges(resolved_syncs + 76u, refresh_mhz);
	return h_ok && v_ok;
}

/* Encode nv_rs_nvkms_mode_timing into NvModeTimings (580.178.04,
 * src/common/unix/common/inc/nv_mode_timings.h). _nv000614kms clears 48
 * bytes and stores sizeMM.w and sizeMM.h at 0x1e and 0x20, respectively. */
static void nv_rs_modeset_encode_nv_mode_timings(u8 dst[48],
						 const struct nv_rs_nvkms_mode_timing *mt,
						 u32 abi)
{
	/* R580 _nv000614kms and R615 use the rounded 10 kHz clock. R620
	 * NVT_TIMINGtoNvModeTimings uses kHz but still tests VGA in 10 kHz. */
	u32 pclk_10khz = (mt->pixel_clock_khz + 5u) / 10u;
	u64 pclk_hz = abi == NV_RS_KMS_CLIENT_620 ? (u64)mt->pixel_clock_khz * 1000ULL :
						    (u64)pclk_10khz * 10000ULL;
	u32 refresh_mhz = mt->refresh_mhz;
	u16 hv = (u16)mt->hdisplay;
	u16 hss = (u16)mt->hsync_start;
	u16 hse = (u16)mt->hsync_end;
	u16 ht = (u16)mt->htotal;
	u16 vv = (u16)mt->vdisplay;
	u16 vss = (u16)mt->vsync_start;
	u16 vse = (u16)mt->vsync_end;
	u16 vt = (u16)mt->vtotal;
	u8 interlaced = (mt->flags & 0x10u) ? 1u : 0u;

	/* R580 NVT_TIMINGtoNvModeTimings doubles the whole lines per field.
	 * Keep the half-lines in the timing used for refresh calculations. */
	if (interlaced)
		vt &= ~1u;
	/* IsEdid640x480_60_NVT_TIMING restores the precise VGA clock. */
	if (pclk_10khz == 2518u && (mt->flags & 0x1fu) == 0x0au &&
	    hv == 640 && hss == 656 && hse == 752 && ht == 800 &&
	    vv == 480 && vss == 490 && vse == 492 && vt == 525 &&
	    (refresh_mhz == 60000u || refresh_mhz == 59940u)) {
		pclk_hz = 25175000ULL;
		refresh_mhz = 59940u;
	}
	memset(dst, 0, 48);
	memcpy(dst + 0u, &pclk_hz, 8);
	memcpy(dst + 8u, &refresh_mhz, 4);
	memcpy(dst + 12u, &hv, 2);
	memcpy(dst + 14u, &hss, 2);
	memcpy(dst + 16u, &hse, 2);
	memcpy(dst + 18u, &ht, 2);
	memcpy(dst + 22u, &vv, 2);
	memcpy(dst + 24u, &vss, 2);
	memcpy(dst + 26u, &vse, 2);
	memcpy(dst + 28u, &vt, 2);
	memcpy(dst + 30u, mt->image_size_mm, sizeof(mt->image_size_mm));
	dst[34] = interlaced;
	dst[36] = (mt->flags & 0x01u) ? 1u : 0u; /* hSyncPos */
	dst[37] = (mt->flags & 0x02u) ? 1u : 0u; /* hSyncNeg */
	dst[38] = (mt->flags & 0x04u) ? 1u : 0u; /* vSyncPos */
	dst[39] = (mt->flags & 0x08u) ? 1u : 0u; /* vSyncNeg */
}

/* The display that a request names (nv_rs_modeset_dpy_index_locked), with a reference on its device that the caller
 * gives back with kms_close_device(), or NULL. */
static struct nv_rs_kms_device *nv_rs_modeset_get_dpy(struct nv_rs_modeset_file *f, u32 device_handle,
						      u32 disp_handle, u32 dpy_id,
						      struct nv_rs_kms_connector_info *out_ci)
{
	struct nv_rs_kms_device *kms_dev = NULL;
	struct nv_rs_kms_device_slot *dev;
	int index;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	index = nv_rs_modeset_dpy_index_locked(dev, disp_handle, dpy_id);
	if (index >= 0) {
		*out_ci = dev->conns[index];
		kms_dev = kms_dev_get(dev->kms_dev);
	}
	mutex_unlock(&f->lock);
	return kms_dev;
}

/* NvKmsDpyOutputColorParams, 16 bytes behind modeValidation in both VALIDATE_MODE requests since 615: format,
 * formatSpecified at +4, bpc at +8, bpcSpecified at +12. */
#define NV_RS_KMS_OUTPUT_COLOR_AT                  (12u + 176u)

/* 615's ValidateDpyOutputColor: a mode is not valid when the output cannot have the color the client asks for with it.
 * nvdriver's outputs are RGB with 8 or 10 bits per component (stock divergence SD-3536), and the link has to carry
 * the mode with the depth asked for. */
static bool nv_rs_modeset_output_color_valid(struct nv_rs_kms_device *kms_dev,
					     const struct nv_rs_kms_connector_info *ci,
					     const u8 *edid, u32 edid_len, const u8 color[16],
					     const struct nv_rs_nvkms_mode_timing *mt)
{
	struct nv_rs_kms_mode_timings mode;
	struct nv_rs_kms_dp_sink sink;
	int bpc = nv_rs_nvkms_output_bpc(edid, edid_len, nv_rs_connector_signal(ci) == 3u /* DP */, color);
	int rc;

	if (bpc <= 0)
		return bpc == 0;
	if (bpc == 10 && ca_use_rgb8(kms_dev, ci->dpy_id, ci->type))
		return false;
	BUILD_BUG_ON(offsetof(struct nv_rs_nvkms_mode_timing, width_mm) != sizeof(mode));
	memcpy(&mode, mt, sizeof(mode));
	mutex_lock(&nv_rs_kms_lock);
	kms_dp_sink_load(kms_dev, ci->dpy_id, &sink);
	rc = kms_validate_mode_locked(kms_dev, ci->dpy_id, ci->type, ci->sor_index, &mode, &sink, bpc == 10);
	mutex_unlock(&nv_rs_kms_lock);
	return rc == 0;
}

struct nv_rs_modeset_validate_ctx {
	u8 *req_buf;
	u8 *edid_buf;
	u8 *reply;
	char *info_buf;
	struct nv_rs_kms_device *kms_dev;
	struct nv_rs_kms_connector_info ci;
	u32 edid_len;
	u32 edid_limits[4];
	u32 core_class;
	u32 info_size;
	u32 info_len_written;
	u64 p_info;
};

/*
 * Stock InfoStringDoneUserCommon + nvKmsIoctl reply copyout + nvkms_ioctl_common
 * (nvkms.c:1933-1963, 5195-5222; nvidia-modeset-linux.c:1495-1515):
 * on any pInfoString copy residual (or NULL when bytes are due), zero the
 * reply's infoStringLenWritten, still attempt the main reply copy, and map any
 * failed dispatch/copyout to -EPERM.
 */
static long nv_rs_modeset_copy_validate_reply(u64 req_addr, u32 req_len,
					      u8 *reply, u32 reply_len,
					      u32 info_len_off,
					      u64 p_info, const char *info_buf,
					      u32 info_len, bool proc_ok)
{
	bool ok = proc_ok;

	if (info_buf && info_len > 0u) {
		if (!p_info ||
		    copy_to_user((void __user *)(uintptr_t)p_info, info_buf, info_len)) {
			u32 zero = 0u;

			memcpy(reply + info_len_off, &zero, sizeof(zero));
			ok = false;
		}
	}
	if (copy_to_user((u8 __user *)(uintptr_t)req_addr + req_len, reply, reply_len))
		ok = false;
	return ok ? 0 : -EPERM;
}

/* Shared prep for VALIDATE_MODE_INDEX (cmd 7) and VALIDATE_MODE (cmd 8): preserves
 * pre-existing -EINVAL/-EFAULT/-ENOMEM returns on envelope validation, request copy,
 * and kernel allocations (stock divergence SD-4863). */
static long nv_rs_modeset_validate_begin(struct nv_rs_modeset_file *f,
					 const struct nv_rs_kms_ioctl_params *p,
					 bool is_index, u32 abi,
					 u32 req_len, u32 reply_len,
					 struct nv_rs_modeset_validate_ctx *ctx)
{
	u32 dev_h = 0, disp_h = 0, dpy_id = 0;
	int rc;

	memset(ctx, 0, sizeof(*ctx));
	if (!p->address || p->size != req_len + reply_len)
		return -EINVAL;
	ctx->req_buf = kzalloc(req_len, GFP_KERNEL);
	if (!ctx->req_buf)
		return -ENOMEM;
	if (copy_from_user(ctx->req_buf, (const void __user *)(uintptr_t)p->address, req_len)) {
		kfree(ctx->req_buf);
		ctx->req_buf = NULL;
		return -EFAULT;
	}
	memcpy(&dev_h, ctx->req_buf + 0u, 4);
	memcpy(&disp_h, ctx->req_buf + 4u, 4);
	memcpy(&dpy_id, ctx->req_buf + 8u, 4);
	disp_h = nv_rs_kms_client_disp(f, disp_h);
	if (is_index)
		rc = nv_rs_nvkms_validate_mode_index(p->address, p->size,
						     abi != NV_RS_KMS_CLIENT_580,
						     dev_h, disp_h, dpy_id);
	else
		rc = nv_rs_nvkms_validate_mode(p->address, p->size, abi,
					       dev_h, disp_h, dpy_id);
	if (!rc)
		rc = nvkms_parse_info_string_req(ctx->req_buf, req_len,
						 &ctx->info_size, &ctx->p_info);
	if (rc) {
		kfree(ctx->req_buf);
		ctx->req_buf = NULL;
		return rc;
	}
	ctx->reply = kzalloc(reply_len, GFP_KERNEL);
	if (!ctx->reply) {
		kfree(ctx->req_buf);
		ctx->req_buf = NULL;
		return -ENOMEM;
	}
	ctx->kms_dev = nv_rs_modeset_get_dpy(f, dev_h, disp_h, dpy_id, &ctx->ci);
	if (!ctx->kms_dev)
		return 0;

	ctx->edid_buf = kzalloc(NV_RS_KMS_EDID_MAX_BYTES, GFP_KERNEL);
	if (!ctx->edid_buf) {
		kms_close_device(ctx->kms_dev);
		ctx->kms_dev = NULL;
		kfree(ctx->reply);
		ctx->reply = NULL;
		kfree(ctx->req_buf);
		ctx->req_buf = NULL;
		return -ENOMEM;
	}
	ctx->core_class = ctx->kms_dev->caps.core_channel_class;
	(void)kms_get_edid(ctx->kms_dev, ctx->ci.dpy_id, ctx->edid_buf,
			   NV_RS_KMS_EDID_MAX_BYTES, &ctx->edid_len);
	(void)nv_rs_nvkms_edid_sync_limits(ctx->edid_buf, ctx->edid_len, ctx->edid_limits);
	return 0;
}

/* Allocates the optional pInfoString staging buffer for both VALIDATE_MODE handlers,
 * releasing all ctx resources (including a live kms_dev ref in cmd 8) on OOM
 * (stock divergence SD-4863: returns -ENOMEM instead of stock -EPERM). */
static int nv_rs_modeset_validate_alloc_info(struct nv_rs_modeset_validate_ctx *ctx)
{
	if (ctx->info_size == 0u)
		return 0;
	ctx->info_buf = kzalloc(ctx->info_size, GFP_KERNEL);
	if (ctx->info_buf)
		return 0;
	if (ctx->kms_dev) {
		kms_close_device(ctx->kms_dev);
		ctx->kms_dev = NULL;
	}
	kfree(ctx->edid_buf);
	ctx->edid_buf = NULL;
	kfree(ctx->req_buf);
	ctx->req_buf = NULL;
	kfree(ctx->reply);
	ctx->reply = NULL;
	return -ENOMEM;
}

static long nv_rs_modeset_validate_finish(const struct nv_rs_kms_ioctl_params *p,
					  u32 req_len, u32 reply_len, u32 info_len_off,
					  struct nv_rs_modeset_validate_ctx *ctx,
					  bool proc_ok)
{
	long rc;

	kfree(ctx->edid_buf);
	kfree(ctx->req_buf);
	rc = nv_rs_modeset_copy_validate_reply(p->address, req_len,
					       ctx->reply, reply_len, info_len_off,
					       ctx->p_info, ctx->info_buf,
					       ctx->info_len_written, proc_ok);
	kfree(ctx->info_buf);
	kfree(ctx->reply);
	return rc;
}

static long nv_rs_modeset_validate_mode_index(struct nv_rs_modeset_file *f,
					      const struct nv_rs_kms_ioctl_params *p)
{
	struct nv_rs_modeset_validate_ctx ctx;
	struct nv_rs_nvkms_mode_timing mt;
	u8 wire_timings[48];
	u32 mode_idx = 0;
	int mrc;
	long rc;
	bool color_ok;
	/* 615 inserts a 16-byte dpyOutputColor before modeIndex, so its reply starts at
	 * +0xe0; inside the reply only yuv420Mode moved (in 620), and it stays 0 (NONE) here. */
	const u32 abi = READ_ONCE(f->abi);
	const bool since_615 = abi != NV_RS_KMS_CLIENT_580;
	const u32 req_len = since_615 ? 0xe0u : 0xd0u;

	rc = nv_rs_modeset_validate_begin(f, p, true, abi, req_len, 0x200u, &ctx);
	if (rc)
		return rc;
	if (!ctx.kms_dev)
		return nv_rs_modeset_validate_finish(p, req_len, 0x200u,
						     NVKMS_VAL_IDX_REP_INFO_LEN, &ctx, false);

	/* Stock NvKmsValidateModeIndexRequest: modeValidation is 176 B at +12; modeIndex is
	 * the u32 20 bytes before the reply (580 +0xbc, 615 +0xcc). */
	memcpy(&mode_idx, ctx.req_buf + req_len - 20u, 4);
	memset(&mt, 0, sizeof(mt));
	mrc = nv_rs_nvkms_mode_from_edid(ctx.edid_buf, ctx.edid_len, mode_idx, &mt);
	color_ok = mrc == 0 &&
		   (!since_615 ||
		    nv_rs_modeset_output_color_valid(ctx.kms_dev, &ctx.ci,
						     ctx.edid_buf, ctx.edid_len,
						     ctx.req_buf + NV_RS_KMS_OUTPUT_COLOR_AT,
						     &mt));
	kms_close_device(ctx.kms_dev);
	ctx.kms_dev = NULL;

	/* Exact 580/615/620 NvKmsValidateModeIndexReply (512 bytes):
	 * +0 end(u8), +1 valid(u8), +8 NvKmsMode { timings(48 B), name[32] },
	 * +88 validSyncs(148 B), +236 preferredMode(u8), +237 description[64],
	 * +304 source(u32), +308 infoStringLenWritten(u32), +312 modeUsage(192 B). */
	if (mrc == 0) {
		u32 source = mt.source;
		u64 wire_pclk_hz = 0;
		u32 wire_refresh_mhz = 0;
		bool valid;

		if (nv_rs_modeset_validate_alloc_info(&ctx))
			return -ENOMEM;
		nv_rs_modeset_encode_nv_mode_timings(wire_timings, &mt, abi);
		memcpy(&wire_pclk_hz, wire_timings + 0u, sizeof(wire_pclk_hz));
		memcpy(&wire_refresh_mhz, wire_timings + 8u, sizeof(wire_refresh_mhz));
		nvkms_fill_valid_syncs(ctx.reply + NVKMS_VAL_IDX_REP_VALID_SYNCS,
				       ctx.req_buf + 12u + NVKMS_MV_VALID_SYNCS_OFF,
				       ctx.edid_limits);
		valid = color_ok &&
			nv_rs_modeset_check_mode_validation(ctx.req_buf + 12u,
							    ctx.reply + NVKMS_VAL_IDX_REP_VALID_SYNCS,
							    &mt, wire_pclk_hz, wire_refresh_mhz,
							    false, NULL);
		ctx.reply[0] = 0u; /* end = FALSE */
		ctx.reply[1] = valid ? 1u : 0u;
		ctx.reply[236] = mt.preferred ? 1u : 0u;
		/* 580 _nv003280kms copies the CTA description even on failed
		 * validation. _nv003297kms leaves the VGA VIC without a CEA format. */
		if (mt.cta_vic > 1u)
			scnprintf((char *)(ctx.reply + 237u), 64,
				  "CTA-861G:#%3u:%5ux%4ux%3u.%03uHz/%c",
				  mt.cta_vic, mt.hdisplay, mt.vdisplay,
				  mt.refresh_mhz / 1000u, mt.refresh_mhz % 1000u,
				  (mt.flags & 0x10u) ? 'I' : 'P');
		memcpy(ctx.reply + 304u, &source, sizeof(source));
		/* 580 _nv003280kms and 620 nvValidateModeIndex return the selected
		 * timing and name even when validation fails. */
		memcpy(ctx.reply + 8u, wire_timings, sizeof(wire_timings));
		scnprintf((char *)(ctx.reply + 8u + 48u), 32, "%ux%u",
			  mt.hdisplay, mt.vdisplay);
		nvkms_fill_validate_reply_tail(
			ctx.reply, NVKMS_VAL_IDX_REP_INFO_LEN, NVKMS_VAL_IDX_REP_MODE_USAGE,
			ctx.req_buf + 12u, ctx.core_class, valid, wire_timings,
			ctx.info_buf, ctx.info_size, true,
			!color_ok ? "Requested output color is unsupported" :
				    "Mode validation constraints failed",
			&ctx.info_len_written);
	} else {
		ctx.reply[0] = 1u; /* end = TRUE */
		ctx.reply[1] = 0u; /* valid = FALSE */
	}

	return nv_rs_modeset_validate_finish(p, req_len, 0x200u,
					     NVKMS_VAL_IDX_REP_INFO_LEN, &ctx, true);
}

static long nv_rs_modeset_validate_mode(struct nv_rs_modeset_file *f,
					const struct nv_rs_kms_ioctl_params *p)
{
	struct nv_rs_modeset_validate_ctx ctx;
	struct nv_rs_nvkms_mode_timing mt;
	struct nvkms_wire_mode_timings wt;
	/* 615 inserts a 16-byte dpyOutputColor between modeValidation and mode; 620 adds yuv420Mode at the end of the
	 * reply, 0 (NONE) here. */
	const u32 abi = READ_ONCE(f->abi);
	const u32 mode_at = abi == NV_RS_KMS_CLIENT_580 ? 0xc0u : 0xd0u;
	const u32 req_len = mode_at + 0x60u;
	const u32 reply_len = abi == NV_RS_KMS_CLIENT_620 ? 0x168u : 0x160u;
	bool timings_valid, color_valid, valid;
	long rc;

	rc = nv_rs_modeset_validate_begin(f, p, false, abi, req_len, reply_len, &ctx);
	if (rc)
		return rc;
	if (!ctx.kms_dev)
		return nv_rs_modeset_validate_finish(p, req_len, reply_len,
						     NVKMS_VAL_MODE_REP_INFO_LEN, &ctx, false);

	if (nv_rs_modeset_validate_alloc_info(&ctx))
		return -ENOMEM;

	/* Stock NvKmsValidateModeRequest: modeValidation at +12 (176 B), mode (NvKmsMode: 48 B
	 * NvModeTimings + 32 B name) at mode_at, infoStringSize and pInfoString after it. */
	memset(&mt, 0, sizeof(mt));
	nvkms_read_wire_mode_timings(ctx.req_buf + mode_at, &wt);
	{
		u64 pclk_khz = nvkms_hz_to_khz(wt.pclk_hz);

		mt.pixel_clock_khz = (pclk_khz > 2400000ULL) ? 0u : (u32)pclk_khz;
	}
	mt.refresh_mhz = wt.refresh_mhz;
	mt.hdisplay = wt.hvisible;
	mt.hsync_start = wt.hsync_start;
	mt.hsync_end = wt.hsync_end;
	mt.htotal = wt.htotal;
	mt.vdisplay = wt.vvisible;
	mt.vsync_start = wt.vsync_start;
	mt.vsync_end = wt.vsync_end;
	mt.vtotal = wt.vtotal;
	if (ctx.req_buf[mode_at + 34u])
		mt.flags |= 0x10u;
	if (ctx.req_buf[mode_at + 36u])
		mt.flags |= 0x01u;
	if (ctx.req_buf[mode_at + 37u])
		mt.flags |= 0x02u;
	if (ctx.req_buf[mode_at + 38u])
		mt.flags |= 0x04u;
	if (ctx.req_buf[mode_at + 39u])
		mt.flags |= 0x08u;

	{
		const char *reject_reason = NULL;

		nvkms_fill_valid_syncs(ctx.reply + NVKMS_VAL_MODE_REP_VALID_SYNCS,
				       ctx.req_buf + 12u + NVKMS_MV_VALID_SYNCS_OFF,
				       ctx.edid_limits);
		timings_valid = (mt.pixel_clock_khz != 0u) &&
				nv_rs_modeset_check_mode_validation(ctx.req_buf + 12u,
								    ctx.reply + NVKMS_VAL_MODE_REP_VALID_SYNCS,
								    &mt, wt.pclk_hz, mt.refresh_mhz,
								    ctx.req_buf[mode_at + 40u] != 0u,
								    &reject_reason);
		color_valid = true;
		if (timings_valid && abi != NV_RS_KMS_CLIENT_580 &&
		    (ctx.req_buf[NV_RS_KMS_OUTPUT_COLOR_AT + 4u] ||
		     ctx.req_buf[NV_RS_KMS_OUTPUT_COLOR_AT + 12u]))
			color_valid = nv_rs_modeset_output_color_valid(
				ctx.kms_dev, &ctx.ci, ctx.edid_buf, ctx.edid_len,
				ctx.req_buf + NV_RS_KMS_OUTPUT_COLOR_AT, &mt);
		kms_close_device(ctx.kms_dev);
		ctx.kms_dev = NULL;

		/* Exact 580/615/620 NvKmsValidateModeReply:
		 * +0 valid(u8), +4 validSyncs(148 B), +152 infoStringLenWritten(u32),
		 * +160 modeUsage(192 B). */
		valid = timings_valid && color_valid;
		ctx.reply[0] = valid ? 1u : 0u;
		nvkms_fill_validate_reply_tail(
			ctx.reply, NVKMS_VAL_MODE_REP_INFO_LEN, NVKMS_VAL_MODE_REP_MODE_USAGE,
			ctx.req_buf + 12u, ctx.core_class, valid, ctx.req_buf + mode_at,
			ctx.info_buf, ctx.info_size, false,
			!timings_valid ? (reject_reason ? reject_reason :
					  "Mode validation constraints failed") :
					 "Requested output color is unsupported",
			&ctx.info_len_written);
	}

	return nv_rs_modeset_validate_finish(p, req_len, reply_len,
					     NVKMS_VAL_MODE_REP_INFO_LEN, &ctx, true);
}

struct nv_rs_kms_set_mode_targets {
	u32 heads;
	u32 dpys[4];
};

/* R580 NvKmsSetModeParams has the same layout on 32- and 64-bit clients. */
enum {
	NV_RS_SET_MODE_REQ_SIZE = 155992u,
	NV_RS_SET_MODE_REPLY_SIZE = 15944u,
	NV_RS_SET_MODE_DISP_SIZE = 0x4c28u,
};

/* Read the complete R580 request exactly once, including unused fields.
 * Only the target masks need to survive the copy. The first chunk includes
 * four bytes after the header, and the last includes eight trailing bytes.
 * R580 nvKmsIoctl returns FALSE on allocation, user copy or validation
 * failure. nvkms_ioctl_common maps that to -EPERM (nvidia-modeset-linux.c). */
static int nv_rs_modeset_read_set_mode_targets(const u8 __user *src, u8 *buf,
					       struct nv_rs_kms_set_mode_targets *targets)
{
	u32 sd, offset = 12u;

	for (sd = 0; sd < 8u; sd++) {
		u32 start = 16u + sd * NV_RS_SET_MODE_DISP_SIZE;
		u32 end = sd == 7u ? NV_RS_SET_MODE_REQ_SIZE : start + NV_RS_SET_MODE_DISP_SIZE;
		const u8 *disp = buf + (start - offset);
		u32 head;

		if (copy_from_user(buf, src + offset, end - offset))
			return -EPERM;
		memcpy(&targets[sd].heads, disp, sizeof(u32));
		/* dpyIdList starts NvKmsSetModeOneHeadRequest. */
		for (head = 0; head < 4u; head++)
			memcpy(&targets[sd].dpys[head], disp + 8u + head * 0x1308u, sizeof(u32));
		offset = end;
	}
	return 0;
}

/* The existing head query with no layers tests for any overlapping
 * modeset grant. A commit needs all requested IDs, or any grant at all
 * to disable a head. The owner lock keeps the grants stable throughout. */
static bool nv_rs_modeset_commit_head_allowed_locked(const struct nv_rs_modeset_file *f,
						     u32 rm_device_id, u32 sd, u32 head, u32 dpys)
{
	do {
		u32 mask = dpys ? dpys & -dpys : ~0u;

		if (!nv_rs_nvkms_perm_has_head((u64)(uintptr_t)f, rm_device_id, sd, head, mask, 0u))
			return false;
		dpys &= ~mask;
	} while (dpys);
	return true;
}

/* R580 nvSetDispModeEvo -> ValidateRequest, _nv003237kms at 0x5ab64.
 * Check every requested display and head, even after an earlier failure.
 * The caller holds nv_rs_modeset_owner_lock and f->lock. A
 * delegated MODESET commit needs to check individual grants. */
static int nv_rs_modeset_set_mode_targets(const struct nv_rs_kms_device_slot *dev,
					 const struct nv_rs_kms_set_mode_targets *targets,
					 u32 disps, u8 *reply, const struct nv_rs_modeset_file *grantee)
{
	u32 valid_dpys = 0, sd, i;
	int rc = 0;

	for (i = 0; i < dev->num_conns && i < NV_RS_KMS_MAX_CONNECTORS; i++)
		valid_dpys |= dev->conns[i].dpy_id;

	if (disps & ~0xffu) {
		*(u32 *)reply = 1u; /* INVALID_REQUESTED_DISPS_BITMASK */
		rc = -EPERM;
	}
	for (sd = 0; sd < 8u; sd++) {
		/* NvKmsSetModeOneDispReply stride in nvkms-api.h. */
		u8 *out = reply + 8u + sd * 0x7c8u;
		u32 heads, head;

		if (!(disps & (1u << sd)))
			continue;
		if (sd >= dev->num_disps) {
			*(u32 *)reply = 1u;
			rc = -EPERM;
			continue;
		}
		heads = targets[sd].heads;
		if (heads & ~0xfu) {
			*(u32 *)out = 1u; /* INVALID_REQUESTED_HEADS_BITMASK */
			rc = -EPERM;
		}
		for (head = 0; head < 4u; head++) {
			u32 *status = (u32 *)(out + 8u + head * 0x1f0u);
			u32 dpys;

			if (!(heads & (1u << head)))
				continue;
			if (head >= dev->num_heads) {
				*(u32 *)out = 1u;
				rc = -EPERM;
				continue;
			}
			dpys = targets[sd].dpys[head];
			if (grantee && !nv_rs_modeset_commit_head_allowed_locked(grantee, dev->rm_device_id,
									    sd, head, dpys)) {
				*status = 7u; /* INVALID_PERMISSIONS */
				rc = -EPERM;
				continue;
			}
			if (!dpys)
				continue;
			if (!dev->conns_valid) {
				/* Keep checking targets. A known invalid display or
				 * head takes precedence and needs its status copied. */
				if (!rc)
					rc = -ENODEV;
				continue;
			}
			if (dpys & ~valid_dpys) {
				*status = 2u; /* INVALID_DPY */
				rc = -EPERM;
			}
		}
	}
	return rc;
}

/* Caller holds nv_rs_modeset_owner_lock and f->lock. */
static int nv_rs_modeset_set_mode_access_locked(struct nv_rs_modeset_file *f,
					       const struct nv_rs_kms_device_slot *dev, u32 abi,
					       bool *limited)
{
	if (!dev || f->abi != abi)
		return -EINVAL;
	/* AssignFullNvKmsPermissions covers both the owner and SUB_OWNER. */
	*limited = false;
	if (nv_rs_modeset_is_owner_locked(f, dev))
		return 0;
	if (nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 3u /* SUB_OWNER */))
		return 0;
	*limited = nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 2u /* MODESET */);
	return *limited ? 0 : -EPERM;
}

static long nv_rs_modeset_set_mode(struct nv_rs_modeset_file *f,
				   const struct nv_rs_kms_ioctl_params *p)
{
	const u32 abi = READ_ONCE(f->abi);
	const u8 __user *src = (const u8 __user *)(uintptr_t)p->address;
	struct nv_rs_kms_set_mode_targets targets[8];
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_device *kms_dev = NULL;
	u8 *buf = NULL, *reply = NULL;
	u32 header[3]; /* deviceHandle, commit + padding, requestedDispsBitMask */
	bool limited;
	int rc;

	if (!p->address || p->size != nv_rs_nvkms_param_size(NV_RS_KMS_CMD_SET_MODE, abi))
		return -EINVAL;
	if (copy_from_user(header, src, sizeof(header)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_set_mode(p->address, p->size, abi, header[0], header[2]);
	if (rc)
		return rc;

	/* Only R580 uses the target and reply layout above. Reject unauthorized
	 * requests before allocating a display-sized buffer or reading the body. */
	if (abi == NV_RS_KMS_CLIENT_580) {
		mutex_lock(&nv_rs_modeset_owner_lock);
		mutex_lock(&f->lock);
		dev = nv_rs_modeset_find_device_locked(f, header[0]);
		rc = nv_rs_modeset_set_mode_access_locked(f, dev, abi, &limited);
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		if (rc)
			return rc;

		buf = kvmalloc(NV_RS_SET_MODE_DISP_SIZE + 8u, GFP_KERNEL_ACCOUNT);
		if (!buf)
			return -EPERM;
		rc = nv_rs_modeset_read_set_mode_targets(src, buf, targets);
		if (rc)
			goto out;
		memset(buf, 0, NV_RS_SET_MODE_REPLY_SIZE);
	}

	/* Check the current slot and permissions after any user copy. The slot
	 * still describes invalid targets when removal refuses a new KMS ref. */
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, header[0]);
	rc = nv_rs_modeset_set_mode_access_locked(f, dev, abi, &limited);
	if (!rc && abi == NV_RS_KMS_CLIENT_580) {
		reply = buf;
		rc = nv_rs_modeset_set_mode_targets(dev, targets, header[2], reply,
						    limited && (u8)header[1] ? f : NULL);
	}
	if (!rc) {
		kms_dev = kms_dev_get(dev->kms_dev);
		if (!kms_dev)
			rc = -ENODEV;
		else if (abi != NV_RS_KMS_CLIENT_580 &&
			 (!dev->num_disps || (header[2] & ~((1u << dev->num_disps) - 1u))))
			rc = -EINVAL;
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);

	if (!rc) {
		mutex_lock(&nv_rs_kms_lock);
		/* Commits still require DRM atomic/KAPI. Never acknowledge
		 * a chardev modeset that has not been applied. */
		if ((u8)header[1] || !kms_dev->disp_bar0 || !kms_dev->hw_channels_ready ||
		    !kms_dev->core_pb.cpu_va)
			rc = -ENODEV;
		mutex_unlock(&nv_rs_kms_lock);
	}
	if (kms_dev)
		kms_close_device(kms_dev);

	/* Stock nvKmsIoctl also copies out a failed validation's status.
	 * A user fault must never retain a KMS reference during removal. */
	if (reply && (rc == 0 || rc == -EPERM) &&
	    copy_to_user((u8 __user *)(uintptr_t)p->address + NV_RS_SET_MODE_REQ_SIZE,
			 reply, NV_RS_SET_MODE_REPLY_SIZE))
		rc = -EPERM;
out:
	kvfree(buf);
	return rc;
}

/*
 * The heads that a client's pFlipHead array names, as a mask. FlipPrepUser copies the complete array, so all entries
 * come from one snapshot; the layer and LUT payload of an entry stays opaque until FLIP can commit. ValidateFlipHeads
 * (_nv000399kms) rejects repeated (sd, head) pairs even on a validation-only flip. Only subdevice 0 exists here, and
 * 620 dropped the leading sd. An entry that names no such head leaves the mask empty: the caller refuses it when it
 * compares the mask with the device's heads.
 */
static int nv_rs_modeset_read_flip_heads(u64 p_flip_head, u32 num_flip_heads, u32 entry_size, bool has_sd,
					 u32 *out_heads)
{
	size_t bytes = (size_t)num_flip_heads * entry_size;
	u32 i, heads = 0;
	u8 *entries;

	*out_heads = 0;
	entries = kvzalloc(bytes, GFP_KERNEL);
	if (!entries)
		return -ENOMEM;
	if (copy_from_user(entries, (const void __user *)(uintptr_t)p_flip_head, bytes)) {
		kvfree(entries);
		return -EFAULT;
	}
	for (i = 0; i < num_flip_heads; i++) {
		u32 hdr[2]; /* NvKmsFlipRequestOneHead: sd, head; since 620: head, padding */
		u32 head;

		memcpy(hdr, entries + (size_t)i * entry_size, sizeof(hdr));
		head = has_sd ? hdr[1] : hdr[0];
		if ((has_sd && hdr[0] != 0) || head >= NV_RS_KMS_MAX_HEADS || (heads & (1u << head)))
			break;
		heads |= 1u << head;
	}
	kvfree(entries);
	if (i == num_flip_heads)
		*out_heads = heads;
	return 0;
}

static long nv_rs_modeset_flip(struct nv_rs_modeset_file *f,
			       const struct nv_rs_kms_ioctl_params *p)
{
	struct {
		u32 device_handle;
		u32 pad;
		u64 p_flip_head;
		u32 num_flip_heads;
		u8  commit;
		u8  pad2[3];
	} req;
	const u32 abi = READ_ONCE(f->abi);
	struct nv_rs_kms_device_slot *dev;
	bool authorized = false;
	int entry_size, rc;

	if (!p->address || p->size != nv_rs_nvkms_param_size(NV_RS_KMS_CMD_FLIP, abi))
		return -EINVAL;
	if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	entry_size = nv_rs_nvkms_validate_flip(p->address, p->size, abi, req.device_handle, req.p_flip_head,
					       req.num_flip_heads);
	if (entry_size < 0)
		return entry_size;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, req.device_handle);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	if (nv_rs_modeset_is_owner_locked(f, dev) ||
	    nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 1u /* FLIPPING */) ||
	    nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 2u /* MODESET */) ||
	    nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 3u /* SUB_OWNER */))
		authorized = true;
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);

	if (!authorized)
		return -EPERM;

	{
		struct nv_rs_kms_device *kms_dev = NULL;
		u32 num_heads = 0;
		u32 flip_heads;

		/* Read before the KMS reference: the GPU's removal waits for every one of them, and
		 * a user page that faults or never resolves must not hold it. */
		rc = nv_rs_modeset_read_flip_heads(req.p_flip_head, req.num_flip_heads, entry_size,
						   abi != NV_RS_KMS_CLIENT_620, &flip_heads);
		if (rc)
			return rc;
		if (!nv_rs_modeset_get_device_info(f, req.device_handle, NULL, NULL, &num_heads,
						   &kms_dev) ||
		    !kms_dev) {
			return -ENODEV;
		}
		if (!flip_heads || flip_heads >> num_heads) {
			kms_close_device(kms_dev);
			return -EINVAL;
		}
		mutex_lock(&nv_rs_kms_lock);
		if (!kms_dev->disp_bar0 || !kms_dev->hw_channels_ready ||
		    !kms_dev->core_pb.cpu_va) {
			mutex_unlock(&nv_rs_kms_lock);
			kms_close_device(kms_dev);
			return -ENODEV;
		}
		if (req.commit != 0) {
			/* Full per-head surface flip commit is served via DRM atomic/KAPI;
			 * do not report fake success without programming the requested surface. */
			mutex_unlock(&nv_rs_kms_lock);
			kms_close_device(kms_dev);
			return -ENODEV;
		}
		mutex_unlock(&nv_rs_kms_lock);
		kms_close_device(kms_dev);
	}
	return 0;
}

/* Caller must hold nv_rs_modeset_owner_lock and f->lock in that order. */
static bool nv_rs_modeset_perm_has_dpy_locked(struct nv_rs_modeset_file *f,
					      const struct nv_rs_kms_device_slot *dev,
					      u32 disp_handle, u32 dpy_id)
{
	u32 h, max_heads;

	if (!dev || disp_handle < 1u || disp_handle > dev->num_disps || dpy_id == 0u)
		return false;
	max_heads = dev->num_heads < NV_RS_KMS_MAX_HEADS ? dev->num_heads : NV_RS_KMS_MAX_HEADS;
	for (h = 0u; h < max_heads; h++) {
		if (nv_rs_nvkms_perm_has_head((u64)(uintptr_t)f, dev->rm_device_id,
					      disp_handle - 1u, h, dpy_id, 0u) != 0)
			return true;
	}
	return false;
}

static long nv_rs_modeset_set_dpy_attribute(struct nv_rs_modeset_file *f,
					    const struct nv_rs_kms_ioctl_params *p)
{
	struct {
		u32 device_handle;
		u32 disp_handle;
		u32 dpy_id;
		u32 attr;
		s64 value;
	} req;
	u32 rm_dev_id = 0;
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != 32u)
		return -EINVAL;
	if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	nv_rs_kms_client_dpy_attr(f, &req.disp_handle, &req.attr);
	rc = nv_rs_nvkms_validate_set_dpy_attribute(p->address, p->size, req.device_handle,
						    req.disp_handle, req.dpy_id);
	if (rc)
		return rc;
	if (!nv_rs_modeset_find_conn_type(f, req.device_handle, req.disp_handle,
					  req.dpy_id, &rm_dev_id, NULL))
		return -EINVAL;
	{
		struct nv_rs_nvkms_attr_valid_values vv;

		memset(&vv, 0, sizeof(vv));
		rc = nv_rs_nvkms_dpy_attr_valid(req.attr, &vv);
		if (rc)
			return rc;
		if (!(vv.flags & 2u))
			return -EPERM;
		if (req.value < vv.min_or_mask || req.value > vv.max_val)
			return -EINVAL;
	}
	if (req.attr == 29u) {
		/* NV_KMS_DPY_ATTRIBUTE_DPMS (29): hold owner_lock across authorization,
		 * hardware power control, and readable-state update (lock order:
		 * nv_rs_modeset_owner_lock -> f->lock -> nv_rs_kms_lock). */
		struct nv_rs_kms_device *kms_dev = NULL;
		struct nv_rs_kms_device_slot *dev_slot;
		bool authorized = false;
		s64 old_value = 0;

		mutex_lock(&nv_rs_modeset_owner_lock);
		mutex_lock(&f->lock);
		dev_slot = nv_rs_modeset_find_device_locked(f, req.device_handle);
		if (dev_slot &&
		    (nv_rs_modeset_is_owner_locked(f, dev_slot) ||
		     nv_rs_modeset_perm_has_dpy_locked(f, dev_slot, req.disp_handle,
						       req.dpy_id))) {
			authorized = true;
			kms_dev = dev_slot->kms_dev;
		}
		if (!authorized) {
			mutex_unlock(&f->lock);
			mutex_unlock(&nv_rs_modeset_owner_lock);
			return -EPERM;
		}
		if (!kms_dev) {
			mutex_unlock(&f->lock);
			mutex_unlock(&nv_rs_modeset_owner_lock);
			return -ENODEV;
		}
		/* Serialize DPMS with kms_hw_commit_head() (lock order: owner -> f->lock -> commit_lock). */
		mutex_lock(&kms_dev->commit_lock);
		rc = nv_rs_nvkms_dpy_attr_get(rm_dev_id, req.dpy_id, 29u, &old_value);
		/* Recorded first: with no room left for the value, the monitor's power must not change. Putting the
		 * old value back cannot fail: its entry exists by then, or it is the default and frees the new one. */
		if (!rc)
			rc = nv_rs_nvkms_dpy_attr_set(rm_dev_id, req.dpy_id, 29u, req.value);
		if (!rc) {
			rc = kms_set_monitor_power_gsp(kms_dev, req.dpy_id, req.value == 0);
			if (rc)
				(void)nv_rs_nvkms_dpy_attr_set(rm_dev_id, req.dpy_id, 29u, old_value);
		}
		mutex_unlock(&kms_dev->commit_lock);
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		if (rc)
			return rc;
		if (copy_to_user((u8 __user *)(uintptr_t)p->address + 24u, &zero, sizeof(zero)))
			return -EFAULT;
		return 0;
	}
	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_dpy_attr_set(rm_dev_id, req.dpy_id, req.attr, req.value);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc == -EOPNOTSUPP ? -ENODEV : rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 24u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_get_dpy_attribute(struct nv_rs_modeset_file *f,
					    const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[4] = { 0, 0, 0, 0 }; /* dev, disp, dpyId, attr */
	u32 rm_dev_id = 0, conn_type = NV_RS_KMS_CONN_DP;
	s64 val = 0;
	int rc;

	if (!p->address || p->size != 24u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	nv_rs_kms_client_dpy_attr(f, &req[1], &req[3]);
	rc = nv_rs_nvkms_validate_get_dpy_attribute(p->address, p->size, req[0], req[1], req[2]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_find_conn_type(f, req[0], req[1], req[2], &rm_dev_id, &conn_type))
		return -EINVAL;

	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_dpy_attr_get(rm_dev_id, req[2], req[3], &val);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	/* Resolve DigitalSignal (stock enum ID 19) from the actual queried connector type.
	 * Stock enum NvKmsDpyAttributeDigitalSignalValue: LVDS=0, TMDS=1, DISPLAYPORT=2. */
	if (req[3] == 19u) {
		switch (conn_type) {
		case NV_RS_KMS_CONN_HDMI:
		case NV_RS_KMS_CONN_DVI:
			val = 1; /* NV_KMS_DPY_ATTRIBUTE_DIGITAL_SIGNAL_TMDS */
			break;
		case NV_RS_KMS_CONN_VGA:
			val = 0;
			break;
		default:
			val = 2; /* NV_KMS_DPY_ATTRIBUTE_DIGITAL_SIGNAL_DISPLAYPORT */
			break;
		}
	}
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 16u, &val, sizeof(val)))
		return -EFAULT;
	return 0;
}

/* Encode internal Rust NvkmsAttrValidValues into stock 580 24-byte
 * NvKmsAttributeValidValuesCommonReply: readable(+0), writable(+1), type(+4),
 * range{min(+8), max(+16)} or bits.ints(+8). */
static void nv_rs_modeset_encode_attr_valid_values(
	const struct nv_rs_nvkms_attr_valid_values *vv, u8 out[24])
{
	u32 api_type;

	memset(out, 0, 24);
	out[0] = (vv->flags & 1u) ? 1u : 0u; /* readable */
	out[1] = (vv->flags & 2u) ? 1u : 0u; /* writable */
	switch (vv->value_type) {
	case 1u:
		api_type = 2u; /* NV_KMS_ATTRIBUTE_TYPE_INTBITS */
		break;
	case 2u:
		api_type = 1u; /* NV_KMS_ATTRIBUTE_TYPE_BOOLEAN */
		break;
	case 0u:
	default:
		api_type = 3u; /* NV_KMS_ATTRIBUTE_TYPE_RANGE */
		break;
	}
	memcpy(out + 4u, &api_type, sizeof(api_type));
	if (api_type == 3u) {
		memcpy(out + 8u, &vv->min_or_mask, sizeof(vv->min_or_mask));
		memcpy(out + 16u, &vv->max_val, sizeof(vv->max_val));
	} else if (api_type == 2u) {
		u32 bits = (u32)vv->min_or_mask;

		memcpy(out + 8u, &bits, sizeof(bits));
	}
}

static long nv_rs_modeset_get_dpy_attribute_valid_values(struct nv_rs_modeset_file *f,
							 const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[4] = { 0, 0, 0, 0 }; /* dev, disp, dpyId, attr */
	struct nv_rs_nvkms_attr_valid_values vv;
	u8 reply[24];
	int rc;

	if (!p->address || p->size != 40u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	nv_rs_kms_client_dpy_attr(f, &req[1], &req[3]);
	rc = nv_rs_nvkms_validate_get_dpy_attribute_valid_values(p->address, p->size,
								 req[0], req[1], req[2]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_find_conn_type(f, req[0], req[1], req[2], NULL, NULL))
		return -EINVAL;
	memset(&vv, 0, sizeof(vv));
	rc = nv_rs_nvkms_dpy_attr_valid(req[3], &vv);
	if (rc)
		return rc;
	nv_rs_modeset_encode_attr_valid_values(&vv, reply);
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 16u, reply, sizeof(reply)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_set_disp_attribute(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	struct {
		u32 device_handle;
		u32 disp_handle;
		u32 attr;
		u32 pad;
		s64 value;
	} req;
	u32 rm_dev_id = 0;
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != 32u)
		return -EINVAL;
	if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_set_disp_attribute(p->address, p->size, req.device_handle,
						     req.disp_handle);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp(f, req.device_handle, req.disp_handle))
		return -EINVAL;
	if (!nv_rs_modeset_get_device_info(f, req.device_handle, &rm_dev_id, NULL, NULL, NULL))
		return -EINVAL;
	{
		struct nv_rs_nvkms_attr_valid_values vv;

		memset(&vv, 0, sizeof(vv));
		rc = nv_rs_nvkms_disp_attr_valid(req.attr, &vv);
		if (rc)
			return rc;
		if (!(vv.flags & 2u))
			return -EPERM;
		if (req.value < vv.min_or_mask || req.value > vv.max_val)
			return -EINVAL;
	}
	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_disp_attr_set(rm_dev_id, req.disp_handle, req.attr, req.value);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc == -EOPNOTSUPP ? -ENODEV : rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 24u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_get_disp_attribute(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* dev, disp, attr */
	u32 rm_dev_id = 0;
	s64 val = 0;
	int rc;

	if (!p->address || p->size != 24u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_get_disp_attribute(p->address, p->size, req[0], req[1]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp(f, req[0], req[1]))
		return -EINVAL;
	if (!nv_rs_modeset_get_device_info(f, req[0], &rm_dev_id, NULL, NULL, NULL))
		return -EINVAL;

	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_disp_attr_get(rm_dev_id, req[1], req[2], &val);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 16u, &val, sizeof(val)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_get_disp_attribute_valid_values(struct nv_rs_modeset_file *f,
							  const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* dev, disp, attr */
	struct nv_rs_nvkms_attr_valid_values vv;
	u8 reply[24];
	int rc;

	if (!p->address || p->size != 40u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_get_disp_attribute_valid_values(p->address, p->size,
								  req[0], req[1]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp(f, req[0], req[1]))
		return -EINVAL;
	memset(&vv, 0, sizeof(vv));
	rc = nv_rs_nvkms_disp_attr_valid(req[2], &vv);
	if (rc)
		return rc;
	nv_rs_modeset_encode_attr_valid_values(&vv, reply);
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 16u, reply, sizeof(reply)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_set_framelock_attribute(const struct nv_rs_kms_ioctl_params *p)
{
	u32 fl_handle = 0;
	int rc;

	if (!p->address || p->size != 24u)
		return -EINVAL;
	if (copy_from_user(&fl_handle, (const void __user *)(uintptr_t)p->address, sizeof(fl_handle)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_set_framelock_attribute(p->address, p->size, fl_handle);
	if (rc)
		return rc;
	/* No Quadro Sync / framelock boards attached (numFrameLocks == 0). */
	return -EINVAL;
}

static long nv_rs_modeset_get_framelock_attribute(const struct nv_rs_kms_ioctl_params *p)
{
	u32 fl_handle = 0;
	int rc;

	if (!p->address || p->size != 16u)
		return -EINVAL;
	if (copy_from_user(&fl_handle, (const void __user *)(uintptr_t)p->address, sizeof(fl_handle)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_get_framelock_attribute(p->address, p->size, fl_handle);
	if (rc)
		return rc;
	/* No Quadro Sync / framelock boards attached (numFrameLocks == 0). */
	return -EINVAL;
}

static long nv_rs_modeset_get_framelock_attribute_valid_values(
	const struct nv_rs_kms_ioctl_params *p)
{
	u32 fl_handle = 0;
	int rc;

	if (!p->address || p->size != 32u)
		return -EINVAL;
	if (copy_from_user(&fl_handle, (const void __user *)(uintptr_t)p->address, sizeof(fl_handle)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_get_framelock_attr_valid_values(p->address, p->size, fl_handle);
	if (rc)
		return rc;
	/* No Quadro Sync / framelock boards attached (numFrameLocks == 0). */
	return -EINVAL;
}

static long nv_rs_modeset_get_3dvision_dongle_param_bytes(struct nv_rs_modeset_file *f,
							  const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* dev, disp, dpyId */
	int rc;

	if (!p->address || p->size != 32u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_get_3dvision_dongle_param_bytes(p->address, p->size,
								  req[0], req[1]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp(f, req[0], req[1]))
		return -EINVAL;
	return -ENODEV;
}

static long nv_rs_modeset_set_3dvision_aegis_params(struct nv_rs_modeset_file *f,
						    const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 };
	int rc;

	if (!p->address || p->size != 24u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_set_3dvision_aegis_params(p->address, p->size, req[0], req[1]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp(f, req[0], req[1]))
		return -EINVAL;
	return -ENODEV;
}

static long nv_rs_modeset_set_layer_position(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	/* Exact 580.178.04 NvKmsSetLayerPositionRequest (1192 B + 4 B reply = 1196 B):
	 * +0x00 u32 deviceHandle
	 * +0x04 u32 requestedDispsBitMask
	 * +0x08 disp[8] (each 148 B: +0x00 requestedHeadsBitMask,
	 *        +0x04 head[4] (each 36 B: s16 layerPosition[8][2] + u32 requestedLayerBitMask)). */
	u8 *buf;
	u32 dev_handle = 0, disps_mask = 0;
	u32 num_disps = 0, num_heads = 0;
	struct nv_rs_kms_device *kms_dev = NULL;
	u32 d, h;
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != 1196u)
		return -EINVAL;
	buf = kzalloc(1192u, GFP_KERNEL);
	if (!buf)
		return -ENOMEM;
	if (copy_from_user(buf, (const void __user *)(uintptr_t)p->address, 1192u)) {
		kfree(buf);
		return -EFAULT;
	}
	memcpy(&dev_handle, buf + 0u, 4u);
	memcpy(&disps_mask, buf + 4u, 4u);
	rc = nv_rs_nvkms_validate_set_layer_position(p->address, p->size, dev_handle,
						     disps_mask, 0u);
	if (rc) {
		kfree(buf);
		return rc;
	}
	if (!nv_rs_modeset_get_device_info(f, dev_handle, NULL, &num_disps, &num_heads,
					   &kms_dev) ||
	    !kms_dev) {
		kfree(buf);
		return -EINVAL;
	}
	/* Validate all selected disps, heads, and layers before any hardware write. */
	if (disps_mask == 0 || (disps_mask & ~((1u << num_disps) - 1u)) != 0 ||
	    num_disps > 8u || num_heads > NV_RS_KMS_MAX_HEADS) {
		kms_close_device(kms_dev);
		kfree(buf);
		return -EINVAL;
	}
	for (d = 0; d < num_disps; d++) {
		u32 hmask = 0;
		const u8 *disp_p;

		if (!(disps_mask & BIT(d)))
			continue;
		disp_p = buf + 8u + d * 148u;
		memcpy(&hmask, disp_p, 4u);
		if ((hmask & ~((1u << num_heads) - 1u)) != 0) {
			kms_close_device(kms_dev);
			kfree(buf);
			return -EINVAL;
		}
		for (h = 0; h < num_heads; h++) {
			u32 lmask = 0;

			if (!(hmask & BIT(h)))
				continue;
			memcpy(&lmask, disp_p + 4u + h * 36u + 32u, 4u);
			/* Only primary layer 0 has an allocated Window channel per head. */
			if ((lmask & ~1u) != 0) {
				kms_close_device(kms_dev);
				kfree(buf);
				return -EINVAL;
			}
		}
	}
	mutex_lock(&nv_rs_kms_lock);
	if (!kms_dev->disp_bar0 || !kms_dev->hw_channels_ready) {
		mutex_unlock(&nv_rs_kms_lock);
		kms_close_device(kms_dev);
		kfree(buf);
		return -ENODEV;
	}
	/* Verify every targeted head has an allocated Window channel before any write. */
	for (d = 0; d < num_disps; d++) {
		u32 hmask = 0;
		const u8 *disp_p;

		if (!(disps_mask & BIT(d)))
			continue;
		disp_p = buf + 8u + d * 148u;
		memcpy(&hmask, disp_p, 4u);
		for (h = 0; h < num_heads; h++) {
			u32 lmask = 0;

			if (!(hmask & BIT(h)))
				continue;
			memcpy(&lmask, disp_p + 4u + h * 36u + 32u, 4u);
			if ((lmask & 1u) && !kms_dev->win_ready[h]) {
				mutex_unlock(&nv_rs_kms_lock);
				kms_close_device(kms_dev);
				kfree(buf);
				return -ENODEV;
			}
		}
	}
	for (d = 0; d < num_disps; d++) {
		u32 hmask = 0;
		const u8 *disp_p;

		if (!(disps_mask & BIT(d)))
			continue;
		disp_p = buf + 8u + d * 148u;
		memcpy(&hmask, disp_p, 4u);
		for (h = 0; h < num_heads; h++) {
			u32 lmask = 0;
			const u8 *head_p;

			if (!(hmask & BIT(h)))
				continue;
			head_p = disp_p + 4u + h * 36u;
			memcpy(&lmask, head_p + 32u, 4u);
			if (lmask & 1u) {
				s16 lx = 0, ly = 0;
				void __iomem *win_imm;
				u32 pos;

				memcpy(&lx, head_p, 2u);
				memcpy(&ly, head_p + 2u, 2u);
				win_imm = kms_dev->disp_bar0 + 0x38000U +
					  h * NV_UDISP_CHANNEL_STRIDE;
				pos = (((u32)(s32)ly & 0xffffU) << 16) |
				      ((u32)(s32)lx & 0xffffU);
				writel(pos, win_imm + 0x208U);
				writel(0U, win_imm + 0x200U);
				kms_dev->heads[h].layer_x = lx;
				kms_dev->heads[h].layer_y = ly;
			}
		}
	}
	mutex_unlock(&nv_rs_kms_lock);
	kms_close_device(kms_dev);
	kfree(buf);
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 1192u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_register_deferred_request_fifo(struct nv_rs_modeset_file *f,
							 const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[2] = { 0, 0 }; /* deviceHandle, surfaceHandle */
	u32 fifo_handle = 0;
	int rc;

	if (!p->address || p->size != 12u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_register_deferred_request_fifo(p->address, p->size,
								 req[0], req[1]);
	if (rc)
		return rc;
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	if (!nv_rs_modeset_find_device_locked(f, req[0])) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	if (!nv_rs_nvkms_surface_exists((u64)(uintptr_t)f, req[0], req[1])) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_fifo_register((u64)(uintptr_t)f, req[0], req[1], &fifo_handle);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 8u, &fifo_handle,
			 sizeof(fifo_handle))) {
		mutex_lock(&nv_rs_modeset_owner_lock);
		(void)nv_rs_nvkms_fifo_unregister((u64)(uintptr_t)f, req[0], fifo_handle);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EFAULT;
	}
	return 0;
}

static long nv_rs_modeset_unregister_deferred_request_fifo(struct nv_rs_modeset_file *f,
							   const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[2] = { 0, 0 }; /* deviceHandle, fifoHandle */
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != 12u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_unregister_deferred_request_fifo(p->address, p->size,
								   req[0], req[1]);
	if (rc)
		return rc;
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	if (!nv_rs_modeset_find_device_locked(f, req[0])) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_fifo_unregister((u64)(uintptr_t)f, req[0], req[1]);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 8u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_grant_swap_group(struct nv_rs_modeset_file *f,
					   const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* deviceHandle, swapGroupHandle, fd */
	u32 zero = 0;
	struct file *filp;
	struct nv_rs_modeset_file *grant_f;
	int rc;

	if (!p->address || p->size != 16u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_grant_swap_group(p->address, p->size,
						   req[0], req[1], (s32)req[2]);
	if (rc)
		return rc;
	filp = fget((s32)req[2]);
	if (!filp)
		return -EBADF;
	if (filp->f_op != &nv_rs_modeset_fops || !filp->private_data) {
		fput(filp);
		return -EINVAL;
	}
	grant_f = filp->private_data;
	if (atomic_cmpxchg(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH, NV_RS_FD_ROLE_RESERVING) !=
	    NV_RS_FD_ROLE_FRESH) {
		fput(filp);
		return -EINVAL;
	}

	/* Write the 4-byte zero reply BEFORE publishing the swap-group grant so a reply
	 * fault leaves zero grant published and restores grant_f to NV_RS_FD_ROLE_FRESH. */
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 12u, &zero, sizeof(zero))) {
		atomic_set(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH);
		fput(filp);
		return -EFAULT;
	}

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	if (!nv_rs_modeset_find_device_locked(f, req[0])) {
		rc = -EINVAL;
	} else {
		rc = nv_rs_nvkms_sg_grant((u64)(uintptr_t)f, req[0], req[1],
					  (u64)(uintptr_t)grant_f);
	}
	if (rc == 0)
		atomic_set(&grant_f->fd_role, NV_RS_FD_ROLE_GRANT_SG);
	else
		atomic_set(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	fput(filp);
	return rc;
}

static long nv_rs_modeset_acquire_swap_group(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	s32 grant_fd = -1;
	struct file *filp;
	struct nv_rs_modeset_file *grant_f;
	u32 rm_device_id = 0;
	u64 pending_token = 0;
	u32 reply[2] = { 0, 0 }; /* deviceHandle, swapGroupHandle */
	u32 i;
	int rc;

	if (!p->address || p->size != 12u)
		return -EINVAL;
	if (copy_from_user(&grant_fd, (const void __user *)(uintptr_t)p->address,
			   sizeof(grant_fd)))
		return -EFAULT;
	if (grant_fd < 0)
		return -EBADF;
	filp = fget(grant_fd);
	if (!filp)
		return -EBADF;
	if (filp->f_op != &nv_rs_modeset_fops || !filp->private_data) {
		fput(filp);
		return -EINVAL;
	}
	grant_f = filp->private_data;
	if (atomic_read(&grant_f->fd_role) != NV_RS_FD_ROLE_GRANT_SG) {
		fput(filp);
		return -EINVAL;
	}

	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_sg_grant_rm_dev((u64)(uintptr_t)grant_f, &rm_device_id);
	if (rc) {
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return rc;
	}
	mutex_lock(&f->lock);
	for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
		if (f->devices[i].in_use && f->devices[i].rm_device_id == rm_device_id) {
			reply[0] = f->devices[i].handle;
			break;
		}
	}
	if (reply[0] == 0) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_validate_acquire_swap_group(p->address, p->size, reply[0], grant_fd);
	if (rc == 0) {
		rc = nv_rs_nvkms_sg_acquire((u64)(uintptr_t)f, reply[0], rm_device_id,
					    (u64)(uintptr_t)grant_f, &reply[1], &pending_token);
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc) {
		fput(filp);
		return rc;
	}

	/* Keep filp reference alive until commit/rollback finishes so grant_f's address
	 * cannot be freed and reused before the terminal state transition completes. */
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 4u, reply, sizeof(reply))) {
		mutex_lock(&nv_rs_modeset_owner_lock);
		nv_rs_nvkms_sg_rollback((u64)(uintptr_t)grant_f, (u64)(uintptr_t)f,
					reply[0], reply[1], pending_token);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return -EFAULT;
	}
	mutex_lock(&nv_rs_modeset_owner_lock);
	nv_rs_nvkms_sg_commit((u64)(uintptr_t)grant_f, pending_token);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	fput(filp);
	return 0;
}

static long nv_rs_modeset_release_swap_group(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[2] = { 0, 0 }; /* deviceHandle, swapGroupHandle */
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != 12u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_release_swap_group(p->address, p->size, req[0], req[1]);
	if (rc)
		return rc;
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	if (!nv_rs_modeset_find_device_locked(f, req[0])) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_sg_release((u64)(uintptr_t)f, req[0], req[1]);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 8u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_switch_mux(struct nv_rs_modeset_file *f,
				     const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[4] = { 0, 0, 0, 0 }; /* dev, disp, dpyId, targetState */
	int rc;

	if (!p->address || p->size != 24u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_switch_mux(p->address, p->size, req[0], req[1]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp(f, req[0], req[1]))
		return -EINVAL;
	/* No ACPI Optimus display MUX present on discrete PCIe GPUs. */
	return -ENODEV;
}

static long nv_rs_modeset_get_mux_state(struct nv_rs_modeset_file *f,
					const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* dev, disp, dpyId */
	u32 state = 2; /* NV_KMS_MUX_STATE_DISCRETE */
	int rc;

	if (!p->address || p->size != 16u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_get_mux_state(p->address, p->size, req[0], req[1]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp(f, req[0], req[1]))
		return -EINVAL;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 12u, &state, sizeof(state)))
		return -EFAULT;
	return 0;
}

/* shortcut: stock SetFlipLockGroup validates the 580 request and programs hardware fliplock
 * across the requested heads; nothing here drives fliplock, so every request is refused
 * (stock divergence SD-15). */
static long nv_rs_modeset_set_fliplock_group(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	if (p->address && p->size == (nv_rs_kms_client_since_615(f) ? 72u : 328u))
		pr_warn_once("nvidia_rs_modeset: SET_FLIPLOCK_GROUP by %s refused: fliplock is not implemented (SD-15)\n",
			     current->comm);
	return -EINVAL;
}

/* Stock GetPerOpenDevAndDisp; caller holds f->lock. */
static struct nv_rs_kms_device_slot *kms_vblank_sem_disp_locked(struct nv_rs_modeset_file *f,
								 u32 device_handle,
								 u32 disp_handle)
{
	struct nv_rs_kms_device_slot *dev = nv_rs_modeset_find_device_locked(f, device_handle);

	if (!dev || !dev->kms_dev || disp_handle < 1u || disp_handle > dev->num_disps)
		return NULL;
	return dev;
}

/* Physical heads need an armed vblank IRQ before ENABLE can succeed. */
static bool kms_vblank_sem_physical_irq_ok(struct nv_rs_kms_device *kdev)
{
	u32 h;

	if (!kdev->has_physical_connectors)
		return true;
	for (h = 0; h < kdev->num_heads && h < NV_RS_KMS_MAX_HEADS; h++) {
		if (!kms_rearm_head_vblank_irq(kdev, h))
			return false;
	}
	return true;
}

/* The control `handle` of a disp, published or only reserved; caller holds f->lock. */
static struct nv_rs_kms_vblank_sem *kms_vblank_sem_find_locked(struct nv_rs_modeset_file *f,
							       u32 device_handle,
							       u32 disp_handle, u32 handle)
{
	struct nv_rs_kms_vblank_sem *s;

	list_for_each_entry(s, &f->vblank_sems, file_link) {
		if (s->device_handle == device_handle && s->disp_handle == disp_handle &&
		    s->handle == handle)
			return s;
	}
	return NULL;
}

/* Copies the request head of a vblank sem control command after the stock size check. */
static long kms_vblank_sem_request(const struct nv_rs_kms_ioctl_params *p, u32 cmd, void *req,
				   u32 req_size)
{
	const u32 *words = req;

	if (!p->address || p->size != nv_rs_nvkms_param_size_580(cmd))
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, req_size))
		return -EFAULT;
	if (nv_rs_nvkms_validate_vblank_sem_control(p->address, p->size, cmd, words[0], words[1]))
		return -EINVAL;
	return 0;
}

/* Stock nv_alloc_kernel_mapping: the same caching as the linear map (mem->cpu_cache). */
static pgprot_t kms_sysmem_prot(u32 cpu_cache)
{
	switch (cpu_cache) {
	case 0:
		return PAGE_KERNEL;
	case 2:
		return pgprot_writecombine(PAGE_KERNEL);
	default:
		return pgprot_noncached(PAGE_KERNEL);
	}
}

/*
 * shortcut: stock imports a useFd surface's RM object at REGISTER_SURFACE
 * (`nvkms-surface.c:506-526`); here the retained export file is imported at
 * ENABLE time (stock divergence SD-99). Vidmem uses an existing BAR1 mapping
 * only; ENABLE does not create a new one.
 */
static struct nv_rs_kms_memory *kms_vblank_sem_map(struct nv_rs_kms_device *dev,
						   struct file *rm_filp, u64 size)
{
	struct nv_rs_kms_memory *mem;

	mem = kms_import_memory_fd_ex(dev, 0, rm_filp, size, 0);
	if (!mem) {
		pr_warn_ratelimited("nvidia_rs_modeset: vblank sem surface import (0x3d06) failed\n");
		return NULL;
	}
	if (!mem->kmap_addr) {
		if (mem->is_vidmem && mem->bar1_phys)
			mem->kmap_addr = (void __force *)ioremap_wc(mem->bar1_phys, mem->size);
		else if (!mem->is_vidmem && mem->pages)
			mem->kmap_addr = vmap(mem->pages, mem->page_count, VM_MAP,
					      kms_sysmem_prot(mem->cpu_cache));
	}
	if (!mem->kmap_addr) {
		pr_warn_ratelimited("nvidia_rs_modeset: vblank sem surface not CPU-mappable (vidmem %u bar1 %d pages %d)\n",
				    mem->is_vidmem, mem->bar1_phys != 0, mem->pages != NULL);
		kms_free_memory(dev, mem);
		return NULL;
	}
	return mem;
}

/* Stock EnableVblankSemControl / nvEvoEnableVblankSemControl. */
static long nv_rs_modeset_enable_vblank_sem_control(struct nv_rs_modeset_file *f,
						    const struct nv_rs_kms_ioctl_params *p)
{
	struct {
		u32 device_handle;
		u32 disp_handle;
		u32 surface_handle;
		u32 pad;
		u64 surface_offset;
	} req;
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_surface_backing *b;
	struct nv_rs_kms_vblank_sem *s;
	struct nv_rs_kms_device *kdev, *held_dev = NULL;
	const char *why = "device/disp";
	u32 handle = 0;
	u32 h;
	bool reserved = false;
	long rc;

	BUILD_BUG_ON(sizeof(struct nv_rs_kms_vblank_sem_data_one_head) != 24);
	BUILD_BUG_ON(sizeof(req) != 24);
	rc = kms_vblank_sem_request(p, NV_RS_KMS_CMD_ENABLE_VBLANK_SEM_CONTROL, &req, sizeof(req));
	if (rc)
		return rc;
	s = kzalloc(sizeof(*s), GFP_KERNEL);
	if (!s)
		return -ENOMEM;

	rc = -EINVAL;
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = kms_vblank_sem_disp_locked(f, req.device_handle, req.disp_handle);
	if (!dev)
		goto out_unlock;
	b = (struct nv_rs_kms_surface_backing *)(uintptr_t)nv_rs_nvkms_surface_backing(
		(u64)(uintptr_t)f, req.device_handle, req.surface_handle);
	why = "surface/offset";
	if (!b || !b->rm_filp || !nv_rs_nvkms_vblank_sem_offset_ok(req.surface_offset, b->size))
		goto out_unlock;
	kdev = dev->kms_dev;
	/* Physical heads advance semaphore controls only from the vblank IRQ.
	 * Stock EnableVblankSemControlOneHead fails ENABLE when the head callback
	 * cannot be registered (`nvkms-vblank-sem-control.c:138-148`). */
	if (!kms_vblank_sem_physical_irq_ok(kdev)) {
		why = "irq";
		rc = -EOPNOTSUPP;
		goto out_unlock;
	}
	s->kms_dev = kdev;
	s->device_handle = req.device_handle;
	s->disp_handle = req.disp_handle;

	/* stock nvEvoCreateApiHandle: lowest free handle of the disp, from 1 */
	handle = 1;
	while (kms_vblank_sem_find_locked(f, req.device_handle, req.disp_handle, handle))
		handle++;
	s->handle = handle;
	INIT_LIST_HEAD(&s->dev_link);
	INIT_LIST_HEAD(&s->file_link);
	list_add_tail(&s->file_link, &f->vblank_sems);
	reserved = true;
	s = NULL;
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);

	/* Reply copy runs with both modeset locks dropped and before the KMS
	 * reference: a userfaultfd page must not stall GPU removal or other
	 * owner-locked display operations. The device is taken afterwards and
	 * revalidated under the same locks below. DISABLE does not see the reservation,
	 * so until this call publishes or frees it, only the release of the device
	 * handle, which is not reused, can take it off the list: the lookups below find
	 * this call's own reservation or none. */
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 24u, &handle, sizeof(handle))) {
		rc = -EFAULT;
		why = "reply";
		mutex_lock(&nv_rs_modeset_owner_lock);
		mutex_lock(&f->lock);
		goto out_unlock;
	}

	if (!nv_rs_modeset_get_device_info(f, req.device_handle, NULL, NULL, NULL, &held_dev) ||
	    !held_dev) {
		why = "device/disp";
		mutex_lock(&nv_rs_modeset_owner_lock);
		mutex_lock(&f->lock);
		goto out_unlock;
	}

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = kms_vblank_sem_disp_locked(f, req.device_handle, req.disp_handle);
	b = (struct nv_rs_kms_surface_backing *)(uintptr_t)nv_rs_nvkms_surface_backing(
		(u64)(uintptr_t)f, req.device_handle, req.surface_handle);
	s = kms_vblank_sem_find_locked(f, req.device_handle, req.disp_handle, handle);
	why = "revalidate";
	if (!dev || dev->kms_dev != held_dev || !b || !b->rm_filp ||
	    !nv_rs_nvkms_vblank_sem_offset_ok(req.surface_offset, b->size) || !s ||
	    s->kms_dev != held_dev)
		goto out_unlock;
	if (!kms_vblank_sem_physical_irq_ok(held_dev)) {
		why = "irq";
		rc = -EOPNOTSUPP;
		goto out_unlock;
	}
	why = "map";
	s->mem = kms_vblank_sem_map(held_dev, b->rm_filp, b->size);
	if (!s->mem)
		goto out_unlock;
	if (s->mem->is_vidmem) {
		mutex_lock(&s->mem->bar1_lock);
		if (s->mem->bar1_revoked || !s->mem->kmap_addr) {
			mutex_unlock(&s->mem->bar1_lock);
			goto out_unlock;
		}
		mutex_unlock(&s->mem->bar1_lock);
		INIT_LIST_HEAD(&s->bar1_revoker.link);
		s->bar1_revoker.revoke = kms_vblank_sem_revoke_bar1;
		mutex_lock(&s->mem->bar1_revoke_lock);
		if (s->mem->bar1_revoked) {
			mutex_unlock(&s->mem->bar1_revoke_lock);
			goto out_unlock;
		}
		list_add_tail(&s->bar1_revoker.link, &s->mem->bar1_revokers);
		s->bar1_revoker_attached = true;
		mutex_unlock(&s->mem->bar1_revoke_lock);
	}

	/* Publish s->data under nv_rs_kms_lock so BAR1 revocation cannot unmap
	 * the surface between the mapping check and the first semaphore write. */
	mutex_lock(&nv_rs_kms_lock);
	if (s->mem->is_vidmem) {
		mutex_lock(&s->mem->bar1_lock);
		if (s->mem->bar1_revoked || !s->mem->kmap_addr) {
			mutex_unlock(&s->mem->bar1_lock);
			mutex_unlock(&nv_rs_kms_lock);
			goto out_unlock;
		}
		s->data = (void *)((u8 *)s->mem->kmap_addr + req.surface_offset);
		mutex_unlock(&s->mem->bar1_lock);
	} else {
		s->data = (void *)((u8 *)s->mem->kmap_addr + req.surface_offset);
	}
	for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++)
		s->prev_vblank[h] = kms_head_vblank_count(&held_dev->heads[h]);
	list_add(&s->dev_link, &held_dev->vblank_sem_list);
	atomic_inc(&held_dev->vblank_sem_count);
	mutex_unlock(&nv_rs_kms_lock);
	for (h = 0; h < held_dev->num_heads && h < NV_RS_KMS_MAX_HEADS; h++)
		kms_vblank_sem_start(&held_dev->heads[h]);
	s = NULL;
	reserved = false;
	rc = 0;
out_unlock:
	if (reserved) {
		s = kms_vblank_sem_find_locked(f, req.device_handle, req.disp_handle, handle);
		if (s)
			kms_vblank_sem_free(s);
		s = NULL;
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (held_dev)
		kms_close_device(held_dev);
	kfree(s);
	if (rc)
		pr_warn_ratelimited("nvidia_rs_modeset: ENABLE_VBLANK_SEM_CONTROL failed at %s (surface %u offset 0x%llx)\n",
				    why, req.surface_handle, req.surface_offset);
	return rc;
}

/* Stock DisableVblankSemControl. */
static long nv_rs_modeset_disable_vblank_sem_control(struct nv_rs_modeset_file *f,
						     const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3]; /* device, disp, vblankSemControlHandle */
	struct nv_rs_kms_vblank_sem *s;
	long rc;

	rc = kms_vblank_sem_request(p, NV_RS_KMS_CMD_DISABLE_VBLANK_SEM_CONTROL, req, sizeof(req));
	if (rc)
		return rc;
	rc = -EINVAL;
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	if (kms_vblank_sem_disp_locked(f, req[0], req[1])) {
		s = kms_vblank_sem_find_locked(f, req[0], req[1], req[2]);
		/* A handle an ENABLE has only reserved (dev_link not linked yet) is not
		 * valid until that ENABLE returns. */
		if (s && !list_empty(&s->dev_link)) {
			kms_vblank_sem_free(s);
			rc = 0;
		}
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	return rc;
}

/* Stock AccelVblankSemControls / nvEvoAccelVblankSemControls. */
static long nv_rs_modeset_accel_vblank_sem_controls(struct nv_rs_modeset_file *f,
						    const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3]; /* device, disp, headMask */
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_vblank_sem *s;
	struct nv_rs_kms_device *kdev;
	u32 h;
	long rc;

	rc = kms_vblank_sem_request(p, NV_RS_KMS_CMD_ACCEL_VBLANK_SEM_CONTROLS, req, sizeof(req));
	if (rc)
		return rc;
	rc = -EINVAL;
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = kms_vblank_sem_disp_locked(f, req[0], req[1]);
	if (dev && (nv_rs_modeset_is_owner_locked(f, dev) ||
		    nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 3u /* SUB_OWNER */))) {
		kdev = dev->kms_dev;
		mutex_lock(&nv_rs_kms_lock);
		for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++) {
			if (!(req[2] & (1u << h)))
				continue;
			list_for_each_entry(s, &kdev->vblank_sem_list, dev_link)
				kms_vblank_sem_write(s, h, kms_head_vblank_count(&kdev->heads[h]), true);
		}
		mutex_unlock(&nv_rs_kms_lock);
		rc = 0;
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	return rc;
}

static long nv_rs_modeset_headless_disp_cmd(struct nv_rs_modeset_file *f,
					    const struct nv_rs_kms_ioctl_params *p)
{
	u32 expected;
	u32 device_handle = 0;

	expected = nv_rs_nvkms_param_size_580(p->cmd);
	if (expected == 0 || !p->address || p->size != expected)
		return -EINVAL;
	if (copy_from_user(&device_handle, (const void __user *)(uintptr_t)p->address,
			   sizeof(device_handle)))
		return -EFAULT;
	mutex_lock(&f->lock);
	if (!nv_rs_modeset_find_device_locked(f, device_handle)) {
		mutex_unlock(&f->lock);
		return -EINVAL;
	}
	mutex_unlock(&f->lock);
	return -EINVAL;
}

/* Whether p.cmd is a number of 615 or later. The first ALLOC_DEVICE tells the client's release; the size of the params
 * tells it for the commands before, such as DECLARE_EVENT_INTEREST. */
static bool nv_rs_kms_cmd_since_615(struct nv_rs_modeset_file *f, const struct nv_rs_kms_ioctl_params *p)
{
	bool since_615;

	if (p->cmd == NV_RS_KMS_CMD_ALLOC_DEVICE)
		return false;
	if (nv_rs_kms_client_since_615(f))
		return true;
	if (!nv_rs_nvkms_cmd_size_since_615(p->cmd, p->size))
		return false;
	mutex_lock(&f->lock);
	since_615 = nv_rs_kms_client_since_615(f) || !(f->abi_committed || f->abi_replies);
	mutex_unlock(&f->lock);
	return since_615;
}

static long nv_rs_modeset_ioctl(struct file *file, unsigned int cmd,
				unsigned long arg)
{
	struct nv_rs_modeset_file *f = file->private_data;
	struct nv_rs_kms_ioctl_params p;
	bool since_615;
	int role;

	if (!f)
		return -EINVAL;
	role = atomic_cmpxchg(&f->fd_role, NV_RS_FD_ROLE_FRESH, NV_RS_FD_ROLE_CLIENT);
	if (role == NV_RS_FD_ROLE_RESERVING || role == NV_RS_FD_ROLE_GRANT ||
	    role == NV_RS_FD_ROLE_GRANT_PERM || role == NV_RS_FD_ROLE_GRANT_SG)
		return -EINVAL;
	if (cmd != NV_RS_KMS_IOCTL_IOWR)
		return -ENOTTY;
	if (copy_from_user(&p, (void __user *)arg, sizeof(p)))
		return -EFAULT;

	pr_debug("nvidia_rs_modeset: nvkms ioctl cmd=%u size=%u\n", p.cmd, p.size);
	since_615 = nv_rs_kms_cmd_since_615(f, &p);
	if (since_615) {
		int cmd580 = nv_rs_nvkms_cmd_from_615(p.cmd);

		if (cmd580 < 0) {
			/* Once per command: the list of what 615 and later clients still need ported. */
			static DECLARE_BITMAP(refused, 128);

			if (p.cmd >= 128) {
				static atomic_t refused_oor = ATOMIC_INIT(0);

				if (atomic_cmpxchg(&refused_oor, 0, 1) == 0)
					pr_warn("nvidia_rs_modeset: NVKMS cmd %u of 615+ (size %u) by %s[%d] not ported: %d (out of range)\n",
						p.cmd, p.size, current->comm, task_pid_nr(current), cmd580);
			} else if (!test_and_set_bit(p.cmd, refused)) {
				pr_warn("nvidia_rs_modeset: NVKMS cmd %u of 615+ (size %u) by %s[%d] not ported: %d (first time)\n",
					p.cmd, p.size, current->comm, task_pid_nr(current), cmd580);
			}
			return cmd580;
		}
		p.cmd = cmd580;
	}
	switch (p.cmd) {
	case NV_RS_KMS_CMD_ALLOC_DEVICE:
		return nv_rs_modeset_alloc_device(f, &p);
	case NV_RS_KMS_CMD_FREE_DEVICE:
		return nv_rs_modeset_free_device(f, &p);
	case NV_RS_KMS_CMD_QUERY_DISP:
		return nv_rs_modeset_query_disp(f, &p);
	case NV_RS_KMS_CMD_QUERY_CONNECTOR_STATIC_DATA:
		return nv_rs_modeset_query_connector_static_data(f, &p);
	case NV_RS_KMS_CMD_QUERY_CONNECTOR_DYNAMIC_DATA:
		return nv_rs_modeset_query_connector_dynamic_data(f, &p);
	case NV_RS_KMS_CMD_QUERY_DPY_STATIC_DATA:
		return nv_rs_modeset_query_dpy_static_data(f, &p);
	case NV_RS_KMS_CMD_QUERY_DPY_DYNAMIC_DATA:
		return nv_rs_modeset_query_dpy_dynamic_data(f, &p);
	case NV_RS_KMS_CMD_VALIDATE_MODE_INDEX:
		return nv_rs_modeset_validate_mode_index(f, &p);
	case NV_RS_KMS_CMD_VALIDATE_MODE:
		return nv_rs_modeset_validate_mode(f, &p);
	case NV_RS_KMS_CMD_SET_MODE:
		return nv_rs_modeset_set_mode(f, &p);
	case NV_RS_KMS_CMD_SET_CURSOR_IMAGE:
		return nv_rs_modeset_set_cursor_image(f, &p);
	case NV_RS_KMS_CMD_MOVE_CURSOR:
		return nv_rs_modeset_move_cursor(f, &p);
	case NV_RS_KMS_CMD_SET_LUT:
		return nv_rs_modeset_set_lut(f, &p);
	case NV_RS_KMS_CMD_CHECK_LUT_NOTIFIER:
		return nv_rs_modeset_check_lut_notifier(f, &p);
	case NV_RS_KMS_CMD_IDLE_BASE_CHANNEL:
		return nv_rs_modeset_idle_base_channel(f, &p);
	case NV_RS_KMS_CMD_FLIP:
		return nv_rs_modeset_flip(f, &p);
	case NV_RS_KMS_CMD_DECLARE_DYNAMIC_DPY_INTEREST:
		return nv_rs_modeset_declare_dynamic_dpy_interest(&p);
	case NV_RS_KMS_CMD_REGISTER_SURFACE:
		return nv_rs_modeset_register_surface(f, &p);
	case NV_RS_KMS_CMD_UNREGISTER_SURFACE:
		return nv_rs_modeset_unregister_surface(f, &p);
	case NV_RS_KMS_CMD_GRANT_SURFACE:
		return nv_rs_modeset_grant_surface(f, &p);
	case NV_RS_KMS_CMD_ACQUIRE_SURFACE:
		return nv_rs_modeset_acquire_surface(f, &p);
	case NV_RS_KMS_CMD_RELEASE_SURFACE:
		return nv_rs_modeset_release_surface(f, &p);
	case NV_RS_KMS_CMD_SET_DPY_ATTRIBUTE:
		return nv_rs_modeset_set_dpy_attribute(f, &p);
	case NV_RS_KMS_CMD_GET_DPY_ATTRIBUTE:
		return nv_rs_modeset_get_dpy_attribute(f, &p);
	case NV_RS_KMS_CMD_GET_DPY_ATTRIBUTE_VALID_VALUES:
		return nv_rs_modeset_get_dpy_attribute_valid_values(f, &p);
	case NV_RS_KMS_CMD_SET_DISP_ATTRIBUTE:
		return nv_rs_modeset_set_disp_attribute(f, &p);
	case NV_RS_KMS_CMD_GET_DISP_ATTRIBUTE:
		return nv_rs_modeset_get_disp_attribute(f, &p);
	case NV_RS_KMS_CMD_GET_DISP_ATTRIBUTE_VALID_VALUES:
		return nv_rs_modeset_get_disp_attribute_valid_values(f, &p);
	case NV_RS_KMS_CMD_QUERY_FRAMELOCK:
		return nv_rs_modeset_query_framelock(&p);
	case NV_RS_KMS_CMD_SET_FRAMELOCK_ATTRIBUTE:
		return nv_rs_modeset_set_framelock_attribute(&p);
	case NV_RS_KMS_CMD_GET_FRAMELOCK_ATTRIBUTE:
		return nv_rs_modeset_get_framelock_attribute(&p);
	case NV_RS_KMS_CMD_GET_FRAMELOCK_ATTRIBUTE_VALID_VALUES:
		return nv_rs_modeset_get_framelock_attribute_valid_values(&p);
	case NV_RS_KMS_CMD_GET_NEXT_EVENT:
		return nv_rs_modeset_get_next_event(f, &p);
	case NV_RS_KMS_CMD_DECLARE_EVENT_INTEREST:
		return nv_rs_modeset_declare_event_interest(f, &p, since_615);
	case NV_RS_KMS_CMD_CLEAR_UNICAST_EVENT:
		return nv_rs_modeset_clear_unicast_event(&p);
	case NV_RS_KMS_CMD_GET_3DVISION_DONGLE_PARAM_BYTES:
		return nv_rs_modeset_get_3dvision_dongle_param_bytes(f, &p);
	case NV_RS_KMS_CMD_SET_3DVISION_AEGIS_PARAMS:
		return nv_rs_modeset_set_3dvision_aegis_params(f, &p);
	case NV_RS_KMS_CMD_SET_LAYER_POSITION:
		return nv_rs_modeset_set_layer_position(f, &p);
	case NV_RS_KMS_CMD_FRAMEBUFFER_CONSOLE_DISABLED:
		return nv_rs_modeset_fbcon_disabled(f, &p);
	case NV_RS_KMS_CMD_GRAB_OWNERSHIP:
		return nv_rs_modeset_ownership(f, &p, true);
	case NV_RS_KMS_CMD_RELEASE_OWNERSHIP:
		return nv_rs_modeset_ownership(f, &p, false);
	case NV_RS_KMS_CMD_GRANT_PERMISSIONS:
		return nv_rs_modeset_grant_permissions(f, &p);
	case NV_RS_KMS_CMD_ACQUIRE_PERMISSIONS:
		return nv_rs_modeset_acquire_permissions(f, &p);
	case NV_RS_KMS_CMD_REVOKE_PERMISSIONS:
		return nv_rs_modeset_revoke_permissions(f, &p);
	case NV_RS_KMS_CMD_QUERY_DPY_CRC32:
		return nv_rs_modeset_query_dpy_crc32(f, &p);
	case NV_RS_KMS_CMD_REGISTER_DEFERRED_REQUEST_FIFO:
		return nv_rs_modeset_register_deferred_request_fifo(f, &p);
	case NV_RS_KMS_CMD_UNREGISTER_DEFERRED_REQUEST_FIFO:
		return nv_rs_modeset_unregister_deferred_request_fifo(f, &p);
	case NV_RS_KMS_CMD_ALLOC_SWAP_GROUP:
		return nv_rs_modeset_alloc_swap_group(f, &p);
	case NV_RS_KMS_CMD_FREE_SWAP_GROUP:
		return nv_rs_modeset_free_swap_group(f, &p);
	case NV_RS_KMS_CMD_JOIN_SWAP_GROUP:
		return nv_rs_modeset_join_swap_group(f, &p);
	case NV_RS_KMS_CMD_LEAVE_SWAP_GROUP:
		return nv_rs_modeset_leave_swap_group(f, &p);
	case NV_RS_KMS_CMD_SET_SWAP_GROUP_CLIP_LIST:
		return nv_rs_modeset_set_swap_group_clip_list(f, &p);
	case NV_RS_KMS_CMD_GRANT_SWAP_GROUP:
		return nv_rs_modeset_grant_swap_group(f, &p);
	case NV_RS_KMS_CMD_ACQUIRE_SWAP_GROUP:
		return nv_rs_modeset_acquire_swap_group(f, &p);
	case NV_RS_KMS_CMD_RELEASE_SWAP_GROUP:
		return nv_rs_modeset_release_swap_group(f, &p);
	case NV_RS_KMS_CMD_SWITCH_MUX:
		return nv_rs_modeset_switch_mux(f, &p);
	case NV_RS_KMS_CMD_GET_MUX_STATE:
		return nv_rs_modeset_get_mux_state(f, &p);
	case NV_RS_KMS_CMD_EXPORT_VRR_SEMAPHORE_SURFACE:
		return nv_rs_modeset_export_vrr_semaphore_surface(f, &p);
	case NV_RS_KMS_CMD_ENABLE_VBLANK_SYNC_OBJECT:
		return nv_rs_modeset_enable_vblank_sync_object(f, &p);
	case NV_RS_KMS_CMD_DISABLE_VBLANK_SYNC_OBJECT:
		return nv_rs_modeset_disable_vblank_sync_object(f, &p);
	case NV_RS_KMS_CMD_NOTIFY_VBLANK:
		return nv_rs_modeset_notify_vblank(f, &p);
	case NV_RS_KMS_CMD_SET_FLIPLOCK_GROUP:
		return nv_rs_modeset_set_fliplock_group(f, &p);
	case NV_RS_KMS_CMD_ENABLE_VBLANK_SEM_CONTROL:
		return nv_rs_modeset_enable_vblank_sem_control(f, &p);
	case NV_RS_KMS_CMD_DISABLE_VBLANK_SEM_CONTROL:
		return nv_rs_modeset_disable_vblank_sem_control(f, &p);
	case NV_RS_KMS_CMD_ACCEL_VBLANK_SEM_CONTROLS:
		return nv_rs_modeset_accel_vblank_sem_controls(f, &p);
	case NV_RS_KMS_CMD_VRR_SIGNAL_SEMAPHORE:
		return nv_rs_modeset_vrr_signal_semaphore(f, &p);
	default:
		return nv_rs_modeset_headless_disp_cmd(f, &p);
	}
}

static __poll_t nv_rs_modeset_poll(struct file *file, poll_table *wait)
{
	struct nv_rs_modeset_file *f = file->private_data;
	__poll_t mask = 0;

	if (!f)
		return EPOLLERR;
	poll_wait(file, &f->event_wq, wait);
	mutex_lock(&f->lock);
	if (f->ev_head != smp_load_acquire(&f->ev_tail) || f->unicast_event_pending)
		mask = EPOLLIN | EPOLLRDNORM;
	mutex_unlock(&f->lock);
	return mask;
}

static long nv_rs_modeset_ioctl_entry(struct file *file, unsigned int cmd, unsigned long arg)
{
	u32 awake;
	long result = nv_rs_idle_enter(&awake);

	if (result)
		return result;
	result = nv_rs_modeset_ioctl(file, cmd, arg);
	nv_rs_idle_put_all(awake);
	return result;
}

static int nv_rs_modeset_release_entry(struct inode *inode, struct file *file)
{
	u32 awake = nv_rs_idle_get_all();
	int result = nv_rs_modeset_release(inode, file);

	nv_rs_idle_put_all(awake);
	return result;
}

static const struct file_operations nv_rs_modeset_fops = {
	.owner          = THIS_MODULE,
	.open           = nv_rs_modeset_open,
	.release        = nv_rs_modeset_release_entry,
	.poll           = nv_rs_modeset_poll,
	.unlocked_ioctl = nv_rs_modeset_ioctl_entry,
#ifdef CONFIG_COMPAT
	.compat_ioctl   = compat_ptr_ioctl,
#endif
};

static struct miscdevice nv_rs_modeset_misc = {
	.minor = MISC_DYNAMIC_MINOR,
	.name  = "nvidia-rs-modeset",
	.fops  = &nv_rs_modeset_fops,
};

static struct miscdevice nv_rs_modeset_compat_misc = {
	.minor = MISC_DYNAMIC_MINOR,
	.name  = "nvidia-modeset",
	.fops  = &nv_rs_modeset_fops,
};

static bool nv_rs_modeset_compat_registered;

struct nv_rs_modeset_rm_ops_layout {
	unsigned long version_string;
	u8 system_info[8];
	unsigned long alloc_stack;
	unsigned long free_stack;
	unsigned long enumerate_gpus;
	unsigned long open_gpu;
	unsigned long close_gpu;
	unsigned long op;
	unsigned long set_callbacks;
};

static const char nv_rs_modeset_version[] = "580.178.04";
static struct nv_rs_modeset_rm_ops_layout nv_rs_rm_ops;

/* Revokes BAR1 KMS/DRM mappings on `gpu_id`. During reversible suspend and runtime
 * teardown (`OP_QUIESCE_*` / `OP_COMMIT_*`), dynamic BAR1 mappings (`bar1_cookie != 0`)
 * are permanently revoked at commit while static BAR1 allocations (`bar1_cookie == 0`)
 * have peers drained and access suspended without setting `bar1_revoked`, so surviving
 * static BAR1 allocations remain usable after PM resume / runtime restart (`OP_RESTORE_*`).
 * On `OP_REVOKE_DYN`, only dynamic BAR1 mappings are permanently revoked. On permanent
 * PCI removal (`OP_REVOKE_LOST`), static BAR1 mappings are also permanently revoked and drained (#1525). */
static u64 kms_bar1_revoke_pass;

struct nv_rs_kms_bar1_quiesce_state {
	struct list_head link;
	u32 gpu_id;
	bool pm_quiesced;
	bool runtime_quiesced;
	u64 pm_seq;
	u64 runtime_seq;
};
static LIST_HEAD(nv_rs_kms_bar1_quiesce_list);
static u64 kms_bar1_quiesce_seq_gen;

#define KMS_BAR1_ROLLBACK_SLOTS 16
struct kms_bar1_rollback_slot {
	struct work_struct work;
	u32 gpu_id;
	bool runtime_owner;
	bool resume_only;
	u64 seq;
	bool queued;
};
static DEFINE_SPINLOCK(kms_bar1_rollback_lock);
static struct kms_bar1_rollback_slot kms_bar1_rollback_slots[KMS_BAR1_ROLLBACK_SLOTS];

static struct nv_rs_kms_bar1_quiesce_state *kms_bar1_quiesce_find_locked(u32 gpu_id)
{
	struct nv_rs_kms_bar1_quiesce_state *st;

	list_for_each_entry(st, &nv_rs_kms_bar1_quiesce_list, link) {
		if (st->gpu_id == gpu_id)
			return st;
	}
	return NULL;
}

static void kms_bar1_quiesce_reset_locked(u32 gpu_id)
{
	struct nv_rs_kms_bar1_quiesce_state *st = kms_bar1_quiesce_find_locked(gpu_id);
	struct nv_rs_kms_device *dev;

	if (st) {
		list_del(&st->link);
		kfree(st);
	}
	list_for_each_entry(dev, &nv_rs_kms_devices, link) {
		if (dev->gpu_id == gpu_id)
			dev->bar1_quiesced = false;
	}
}

static void kms_bar1_quiesce_free_all(void)
{
	struct nv_rs_kms_bar1_quiesce_state *st, *tmp;

	mutex_lock(&nv_rs_kms_lock);
	list_for_each_entry_safe(st, tmp, &nv_rs_kms_bar1_quiesce_list, link) {
		list_del(&st->link);
		kfree(st);
	}
	mutex_unlock(&nv_rs_kms_lock);
}

static bool kms_bar1_quiesce_active_locked(u32 gpu_id)
{
	struct nv_rs_kms_bar1_quiesce_state *st = kms_bar1_quiesce_find_locked(gpu_id);

	return st && (st->pm_quiesced || st->runtime_quiesced);
}

static int kms_bar1_quiesce_update_locked(u32 gpu_id, bool set, bool runtime_owner,
					  struct nv_rs_kms_bar1_quiesce_state **spare,
					  bool *out_active, bool *out_prev_owner,
					  u64 *out_seq)
{
	struct nv_rs_kms_bar1_quiesce_state *st = kms_bar1_quiesce_find_locked(gpu_id);
	struct nv_rs_kms_device *dev;
	bool active, prev_owner = false;
	u64 seq = 0;

	if (st)
		prev_owner = runtime_owner ? st->runtime_quiesced : st->pm_quiesced;
	if (!st && set) {
		if (!spare || !*spare)
			return -ENOMEM;
		st = *spare;
		*spare = NULL;
		st->gpu_id = gpu_id;
		list_add_tail(&st->link, &nv_rs_kms_bar1_quiesce_list);
	}
	if (st) {
		if (set || prev_owner) {
			seq = ++kms_bar1_quiesce_seq_gen;
			if (runtime_owner)
				st->runtime_seq = seq;
			else
				st->pm_seq = seq;
		} else {
			seq = runtime_owner ? st->runtime_seq : st->pm_seq;
		}
		if (runtime_owner)
			st->runtime_quiesced = set;
		else
			st->pm_quiesced = set;
		active = st->pm_quiesced || st->runtime_quiesced;
		if (!active) {
			list_del(&st->link);
			kfree(st);
		}
	} else {
		active = false;
	}
	list_for_each_entry(dev, &nv_rs_kms_devices, link) {
		if (dev->gpu_id == gpu_id) {
			dev->bar1_quiesced = active;
			if (set)
				kms_bar1_restore_reset_dev_locked(dev);
		}
	}
	if (out_active)
		*out_active = active;
	if (out_prev_owner)
		*out_prev_owner = prev_owner;
	if (out_seq)
		*out_seq = seq;
	return 0;
}

static bool kms_mutex_lock_until(struct mutex *lock, unsigned long deadline)
{
	while (!mutex_trylock(lock)) {
		if (!time_after(deadline, jiffies))
			return false;
		schedule_timeout_uninterruptible(1);
	}
	return true;
}

static DEFINE_SPINLOCK(kms_deferred_put_lock);
static LIST_HEAD(kms_deferred_put_mem_list);
static LIST_HEAD(kms_deferred_put_dev_list);

static void kms_deferred_put_work_fn(struct work_struct *work)
{
	(void)work;
	for (;;) {
		struct nv_rs_kms_mem_entry *entry;
		struct nv_rs_kms_device *dev;
		unsigned int puts, i;
		unsigned long flags;
		u32 awake;

		spin_lock_irqsave(&kms_deferred_put_lock, flags);
		entry = list_first_entry_or_null(&kms_deferred_put_mem_list,
						 struct nv_rs_kms_mem_entry,
						 bar1_put_link);
		if (entry) {
			list_del_init(&entry->bar1_put_link);
			dev = entry->bar1_put_dev;
			puts = entry->bar1_deferred_puts;
			entry->bar1_put_dev = NULL;
			entry->bar1_deferred_puts = 0;
			entry->bar1_put_queued = false;
			spin_unlock_irqrestore(&kms_deferred_put_lock, flags);
			awake = dev ? nv_rs_idle_get(dev->gpu_id) : 0;
			for (i = 0; i < puts; i++) {
				kms_free_memory(dev, &entry->mem);
				if (dev)
					kms_close_device(dev);
			}
			nv_rs_idle_put_all(awake);
			continue;
		}
		dev = list_first_entry_or_null(&kms_deferred_put_dev_list,
					       struct nv_rs_kms_device,
					       bar1_put_link);
		if (!dev) {
			spin_unlock_irqrestore(&kms_deferred_put_lock, flags);
			break;
		}
		list_del_init(&dev->bar1_put_link);
		puts = dev->bar1_deferred_puts;
		dev->bar1_deferred_puts = 0;
		dev->bar1_put_queued = false;
		spin_unlock_irqrestore(&kms_deferred_put_lock, flags);
		while (puts--)
			kms_close_device(dev);
	}
}

static DECLARE_WORK(kms_deferred_put_work, kms_deferred_put_work_fn);

/* Release BAR1 revoker loop references without blocking past `deadline`: fast-path
 * non-final decrements under bounded nv_rs_kms_lock, and defer final teardown or
 * contended lock waits to nv_rs_kms_wq via intrusive links (zero allocation) while
 * retaining full ownership. */
static void kms_release_bar1_refs(struct nv_rs_kms_device *dev,
				  struct nv_rs_kms_mem_entry *entry,
				  bool has_deadline, unsigned long deadline)
{
	unsigned long flags;

	if (!has_deadline) {
		if (entry)
			kms_free_memory(dev, &entry->mem);
		if (dev)
			kms_close_device(dev);
		return;
	}
	if (time_after(deadline, jiffies) &&
	    kms_mutex_lock_until(&nv_rs_kms_lock, deadline)) {
		if (entry && entry->mem.refcount > 1 &&
		    (dev || entry->disowned)) {
			entry->mem.refcount--;
			entry = NULL;
		}
		if (!entry && dev && dev->refcount > 1) {
			dev->refcount--;
			dev = NULL;
		}
		mutex_unlock(&nv_rs_kms_lock);
		if (!entry && !dev)
			return;
	}
	if (nv_rs_kms_wq) {
		spin_lock_irqsave(&kms_deferred_put_lock, flags);
		if (entry) {
			if (!entry->bar1_put_dev)
				entry->bar1_put_dev = dev;
			entry->bar1_deferred_puts++;
			if (!entry->bar1_put_queued) {
				entry->bar1_put_queued = true;
				list_add_tail(&entry->bar1_put_link,
					      &kms_deferred_put_mem_list);
			}
		} else if (dev) {
			dev->bar1_deferred_puts++;
			if (!dev->bar1_put_queued) {
				dev->bar1_put_queued = true;
				list_add_tail(&dev->bar1_put_link,
					      &kms_deferred_put_dev_list);
			}
		}
		spin_unlock_irqrestore(&kms_deferred_put_lock, flags);
		queue_work(nv_rs_kms_wq, &kms_deferred_put_work);
		return;
	}
	pr_warn("nvidia_rs_modeset: BAR1 deferred-put workqueue unavailable; releasing synchronously\n");
	if (entry)
		kms_free_memory(dev, &entry->mem);
	if (dev)
		kms_close_device(dev);
}

static DEFINE_MUTEX(kms_bar1_restore_lock);

static bool kms_restore_bar1_until(u32 gpu_id, bool runtime_owner,
				   bool has_deadline, unsigned long deadline,
				   u64 expected_seq, bool resume_only,
				   bool *out_hold_cleared)
{
	u64 pass;
	bool still_quiesced = false;
	bool ret = true;

	if (out_hold_cleared)
		*out_hold_cleared = resume_only;
	if (has_deadline) {
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&kms_bar1_restore_lock, deadline))
			return false;
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&nv_rs_kms_lock, deadline)) {
			mutex_unlock(&kms_bar1_restore_lock);
			return false;
		}
	} else {
		mutex_lock(&kms_bar1_restore_lock);
		mutex_lock(&nv_rs_kms_lock);
	}
	if (!resume_only) {
		if (expected_seq != 0) {
			struct nv_rs_kms_bar1_quiesce_state *st =
				kms_bar1_quiesce_find_locked(gpu_id);
			u64 cur_seq = st ? (runtime_owner ? st->runtime_seq : st->pm_seq) : 0;

			if (!st || cur_seq != expected_seq) {
				mutex_unlock(&nv_rs_kms_lock);
				mutex_unlock(&kms_bar1_restore_lock);
				return true;
			}
		}
		(void)kms_bar1_quiesce_update_locked(gpu_id, false, runtime_owner, NULL,
						     &still_quiesced, NULL, NULL);
		if (still_quiesced) {
			mutex_unlock(&nv_rs_kms_lock);
			mutex_unlock(&kms_bar1_restore_lock);
			return true;
		}
		if (out_hold_cleared)
			*out_hold_cleared = true;
	} else if (kms_bar1_quiesce_active_locked(gpu_id)) {
		mutex_unlock(&nv_rs_kms_lock);
		mutex_unlock(&kms_bar1_restore_lock);
		return true;
	}
	struct nv_rs_kms_device *scan_dev;

	pass = 0;
	list_for_each_entry(scan_dev, &nv_rs_kms_devices, link) {
		if (scan_dev->gpu_id == gpu_id && scan_dev->bar1_restore_pass != 0) {
			pass = scan_dev->bar1_restore_pass;
			break;
		}
	}
	if (!pass) {
		pass = ++kms_bar1_revoke_pass;
		if (!pass)
			pass = ++kms_bar1_revoke_pass;
	}
	list_for_each_entry(scan_dev, &nv_rs_kms_devices, link) {
		if (scan_dev->gpu_id == gpu_id && scan_dev->bar1_restore_pass != pass) {
			scan_dev->bar1_restore_pass = pass;
			scan_dev->bar1_restore_next = list_first_entry_or_null(
				&scan_dev->mem_list, struct nv_rs_kms_mem_entry, link);
			scan_dev->bar1_restore_done = false;
			scan_dev->bar1_restore_retry_needed = false;
		}
	}
	mutex_unlock(&nv_rs_kms_lock);

	for (;;) {
		struct nv_rs_kms_device *dev, *target_dev = NULL;
		struct nv_rs_kms_mem_entry *entry, *target_entry = NULL;

		if (has_deadline) {
			if (!time_after(deadline, jiffies) ||
			    !kms_mutex_lock_until(&nv_rs_kms_lock, deadline)) {
				ret = false;
				break;
			}
		} else {
			mutex_lock(&nv_rs_kms_lock);
		}
		if (kms_bar1_quiesce_active_locked(gpu_id)) {
			list_for_each_entry(dev, &nv_rs_kms_devices, link) {
				if (dev->gpu_id == gpu_id)
					kms_bar1_restore_reset_dev_locked(dev);
			}
			mutex_unlock(&nv_rs_kms_lock);
			break;
		}
		list_for_each_entry(dev, &nv_rs_kms_devices, link) {
			if (dev->gpu_id != gpu_id)
				continue;
			if (dev->bar1_restore_pass != pass) {
				dev->bar1_restore_pass = pass;
				dev->bar1_restore_next = list_first_entry_or_null(
					&dev->mem_list, struct nv_rs_kms_mem_entry, link);
				dev->bar1_restore_done = false;
				dev->bar1_restore_retry_needed = false;
			} else if (dev->bar1_restore_retry_needed) {
				dev->bar1_restore_next = list_first_entry_or_null(
					&dev->mem_list, struct nv_rs_kms_mem_entry, link);
				dev->bar1_restore_done = false;
				dev->bar1_restore_retry_needed = false;
			}
			if (dev->bar1_restore_done)
				continue;
			entry = dev->bar1_restore_next;
			while (entry) {
				struct nv_rs_kms_mem_entry *next =
					(entry->link.next == &dev->mem_list) ?
					NULL : list_next_entry(entry, link);

				dev->bar1_restore_next = next;
				if (entry->mem.is_vidmem && !entry->mem.bar1_revoked &&
				    entry->mem.bar1_restore_done_pass != pass) {
					entry->mem.refcount++;
					dev->refcount++;
					target_dev = dev;
					target_entry = entry;
					break;
				}
				entry = next;
			}
			if (target_entry)
				break;
			dev->bar1_restore_next = NULL;
			dev->bar1_restore_done = true;
		}
		if (!target_entry) {
			list_for_each_entry(dev, &nv_rs_kms_devices, link) {
				if (dev->gpu_id == gpu_id && dev->bar1_restore_pass == pass)
					kms_bar1_restore_reset_dev_locked(dev);
			}
			mutex_unlock(&nv_rs_kms_lock);
			break;
		}
		mutex_unlock(&nv_rs_kms_lock);

		if (!kms_restore_mem_bar1_revokers(gpu_id, &target_entry->mem,
						   has_deadline, deadline)) {
			if (!has_deadline ||
			    (time_after(deadline, jiffies) &&
			     kms_mutex_lock_until(&nv_rs_kms_lock, deadline))) {
				if (!has_deadline)
					mutex_lock(&nv_rs_kms_lock);
				if (target_dev->bar1_restore_pass == pass &&
				    !target_entry->disowned) {
					target_dev->bar1_restore_next = target_entry;
					target_dev->bar1_restore_done = false;
				} else if (target_dev->bar1_restore_pass == pass) {
					target_dev->bar1_restore_retry_needed = true;
					target_dev->bar1_restore_done = false;
				}
				mutex_unlock(&nv_rs_kms_lock);
			} else {
				target_dev->bar1_restore_retry_needed = true;
				target_dev->bar1_restore_done = false;
			}
			kms_release_bar1_refs(target_dev, target_entry,
					      has_deadline, deadline);
			ret = false;
			break;
		}
		target_entry->mem.bar1_restore_done_pass = pass;
		kms_release_bar1_refs(target_dev, target_entry,
				      has_deadline, deadline);
	}
	mutex_unlock(&kms_bar1_restore_lock);
	return ret;
}

static void kms_bar1_rollback_work_fn(struct work_struct *work)
{
	struct kms_bar1_rollback_slot *slot =
		container_of(work, struct kms_bar1_rollback_slot, work);
	unsigned long flags;
	u32 gpu_id;
	bool runtime_owner, resume_only;
	u64 seq;

	spin_lock_irqsave(&kms_bar1_rollback_lock, flags);
	gpu_id = slot->gpu_id;
	runtime_owner = slot->runtime_owner;
	resume_only = slot->resume_only;
	seq = slot->seq;
	slot->gpu_id = 0;
	slot->resume_only = false;
	slot->seq = 0;
	slot->queued = false;
	spin_unlock_irqrestore(&kms_bar1_rollback_lock, flags);

	if (gpu_id)
		(void)kms_restore_bar1_until(gpu_id, runtime_owner, false, 0, seq,
					     resume_only, NULL);
}

static void kms_schedule_bar1_rollback(u32 gpu_id, bool runtime_owner, u64 seq,
				       bool resume_only)
{
	unsigned long flags;
	bool queued = false;
	unsigned int i;

	spin_lock_irqsave(&kms_bar1_rollback_lock, flags);
	if (nv_rs_kms_wq) {
		for (i = 0; i < KMS_BAR1_ROLLBACK_SLOTS; i++) {
			struct kms_bar1_rollback_slot *s = &kms_bar1_rollback_slots[i];

			if (!s->queued) {
				s->gpu_id = gpu_id;
				s->runtime_owner = runtime_owner;
				s->resume_only = resume_only;
				s->seq = seq;
				s->queued = true;
				queue_work(nv_rs_kms_wq, &s->work);
				queued = true;
				break;
			}
		}
	}
	spin_unlock_irqrestore(&kms_bar1_rollback_lock, flags);

	if (!queued)
		pr_warn("nvidia_rs_modeset: BAR1 quiesce rollback queue unavailable for gpu_id=0x%08x; retaining containment\n",
			gpu_id);
}

static int kms_revoke_bar1_deadline(u32 gpu_id, bool include_static,
				    bool permanent, bool runtime_owner,
				    bool has_deadline, unsigned long deadline)
{
	struct nv_rs_kms_bar1_quiesce_state *spare = NULL;
	bool quiesce_set = false;
	u64 quiesce_seq = 0;
	int ret = 0;
	u64 pass;

	if (has_deadline && !time_after(deadline, jiffies))
		return -EBUSY;

	if (has_deadline) {
		if (!kms_mutex_lock_until(&nv_rs_kms_lock, deadline))
			return -EBUSY;
	} else {
		mutex_lock(&nv_rs_kms_lock);
	}
	if (!permanent) {
		bool prev_owner = false;

		if (!kms_bar1_quiesce_find_locked(gpu_id)) {
			if (has_deadline) {
				spare = kzalloc(sizeof(*spare), GFP_NOWAIT | __GFP_NOWARN);
				if (!spare) {
					mutex_unlock(&nv_rs_kms_lock);
					return -EBUSY;
				}
			} else {
				mutex_unlock(&nv_rs_kms_lock);
				spare = kzalloc(sizeof(*spare), GFP_KERNEL);
				mutex_lock(&nv_rs_kms_lock);
			}
		}
		ret = kms_bar1_quiesce_update_locked(gpu_id, true, runtime_owner,
						     &spare, NULL, &prev_owner,
						     &quiesce_seq);
		if (ret) {
			mutex_unlock(&nv_rs_kms_lock);
			kfree(spare);
			return ret;
		}
		/* Only roll back a hold this call transitioned from false to true;
		 * preserve an earlier failed stop's containment on retry. */
		quiesce_set = !prev_owner;
	}
	pass = ++kms_bar1_revoke_pass;
	{
		struct nv_rs_kms_device *dev;

		list_for_each_entry(dev, &nv_rs_kms_devices, link) {
			if (dev->gpu_id == gpu_id) {
				dev->bar1_revoke_epoch++;
				kms_bar1_restore_reset_dev_locked(dev);
			}
		}
	}
	mutex_unlock(&nv_rs_kms_lock);
	kfree(spare);

	for (;;) {
		struct nv_rs_kms_device *dev, *target_dev = NULL;
		struct nv_rs_kms_mem_entry *entry, *target_entry = NULL;
		int err;

		if (has_deadline) {
			if (!time_after(deadline, jiffies) ||
			    !kms_mutex_lock_until(&nv_rs_kms_lock, deadline)) {
				if (!ret)
					ret = -EBUSY;
				break;
			}
		} else {
			mutex_lock(&nv_rs_kms_lock);
		}
		list_for_each_entry(dev, &nv_rs_kms_devices, link) {
			if (dev->gpu_id != gpu_id)
				continue;
			list_for_each_entry(entry, &dev->mem_list, link) {
				/* a lost GPU also revokes what kms_map_bar1 has not mapped yet */
				bool match = include_static
					? (entry->mem.is_vidmem && (permanent || entry->mem.bar1_phys != 0))
					: (entry->mem.bar1_cookie != 0);

				if (match && !entry->mem.bar1_zap_done &&
				    entry->mem.bar1_revoke_pass != pass) {
					entry->mem.bar1_revoke_pass = pass;
					entry->mem.refcount++;
					dev->refcount++;
					target_dev = dev;
					target_entry = entry;
					break;
				}
			}
			if (target_entry)
				break;
		}
		mutex_unlock(&nv_rs_kms_lock);

		if (!target_entry)
			break;
		err = kms_zap_mem_bar1_revokers_until(&target_entry->mem, deadline,
						      permanent);
		if (err == 0 && permanent) {
			if (has_deadline) {
				if (kms_mutex_lock_until(&nv_rs_kms_lock, deadline)) {
					target_entry->mem.bar1_zap_done = true;
					mutex_unlock(&nv_rs_kms_lock);
				} else if (!ret) {
					ret = -EBUSY;
				}
			} else {
				mutex_lock(&nv_rs_kms_lock);
				target_entry->mem.bar1_zap_done = true;
				mutex_unlock(&nv_rs_kms_lock);
			}
		} else if (err && !ret) {
			ret = err;
		}
		kms_release_bar1_refs(target_dev, target_entry,
				      has_deadline, deadline);
	}
	if (ret && !permanent && quiesce_set) {
		bool hold_cleared = false;

		if (!kms_restore_bar1_until(gpu_id, runtime_owner, has_deadline,
					    deadline, quiesce_seq, false,
					    &hold_cleared) && has_deadline)
			kms_schedule_bar1_rollback(gpu_id, runtime_owner,
						   hold_cleared ? 0 : quiesce_seq,
						   hold_cleared);
	}
	return ret;
}

/* Commit after NV_RS_BAR1_OP_QUIESCE_{SUSPEND,RUNTIME} has drained peers:
 * dynamic BAR1 (`bar1_cookie != 0`) is permanently revoked and surviving static BAR1 CPU
 * VMAs are zapped/suspended until the corresponding OP_RESTORE_* clears quiesce ownership.
 * Returns -EBUSY when `has_deadline` expires before acquiring `nv_rs_kms_lock`. */
static int kms_commit_bar1_suspend(u32 gpu_id, bool has_deadline,
				   unsigned long deadline)
{
	int ret = 0;
	u64 pass;

	if (has_deadline) {
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&nv_rs_kms_lock, deadline))
			return -EBUSY;
	} else {
		mutex_lock(&nv_rs_kms_lock);
	}
	pass = ++kms_bar1_revoke_pass;
	{
		struct nv_rs_kms_device *dev;

		list_for_each_entry(dev, &nv_rs_kms_devices, link) {
			if (dev->gpu_id == gpu_id) {
				dev->bar1_revoke_epoch++;
				kms_bar1_restore_reset_dev_locked(dev);
			}
		}
	}
	mutex_unlock(&nv_rs_kms_lock);

	for (;;) {
		struct nv_rs_kms_device *dev, *target_dev = NULL;
		struct nv_rs_kms_mem_entry *entry, *target_entry = NULL;
		bool permanent = false;

		if (has_deadline) {
			if (!time_after(deadline, jiffies) ||
			    !kms_mutex_lock_until(&nv_rs_kms_lock, deadline))
				return -EBUSY;
		} else {
			mutex_lock(&nv_rs_kms_lock);
		}
		list_for_each_entry(dev, &nv_rs_kms_devices, link) {
			if (dev->gpu_id != gpu_id)
				continue;
			list_for_each_entry(entry, &dev->mem_list, link) {
				bool match = entry->mem.is_vidmem && entry->mem.bar1_phys != 0;

				if (match && !entry->mem.bar1_zap_done &&
				    entry->mem.bar1_revoke_pass != pass) {
					entry->mem.bar1_revoke_pass = pass;
					permanent = entry->mem.bar1_cookie != 0;
					entry->mem.refcount++;
					dev->refcount++;
					target_dev = dev;
					target_entry = entry;
					break;
				}
			}
			if (target_entry)
				break;
		}
		mutex_unlock(&nv_rs_kms_lock);

		if (!target_entry)
			break;
		{
			int err = kms_commit_mem_bar1_revokers(&target_entry->mem,
							       permanent,
							       has_deadline,
							       deadline);

			if (err) {
				if (!ret)
					ret = err;
			} else if (permanent) {
				if (has_deadline) {
					if (kms_mutex_lock_until(&nv_rs_kms_lock, deadline)) {
						target_entry->mem.bar1_zap_done = true;
						mutex_unlock(&nv_rs_kms_lock);
					} else if (!ret) {
						ret = -EBUSY;
					}
				} else {
					mutex_lock(&nv_rs_kms_lock);
					target_entry->mem.bar1_zap_done = true;
					mutex_unlock(&nv_rs_kms_lock);
				}
			}
		}
		kms_release_bar1_refs(target_dev, target_entry,
				      has_deadline, deadline);
	}
	return ret;
}

/* Matches enum nv_rs_bar1_op in kernel-open/nvidia/rmapi_node.h. */
static int kms_bar1_op(u32 gpu_id, u32 op, bool has_deadline, unsigned long deadline)
{
	unsigned long dl = has_deadline ? deadline : (jiffies + 10 * HZ);

	switch (op) {
	case 0U: /* NV_RS_BAR1_OP_QUIESCE_SUSPEND: reversible PM peer drain (dyn + static) */
		return kms_revoke_bar1_deadline(gpu_id, true, false, false,
						has_deadline, dl);
	case 1U: /* NV_RS_BAR1_OP_COMMIT_PM_SUSPEND: commit dyn permanent + suspend static */
		return kms_commit_bar1_suspend(gpu_id, has_deadline, dl);
	case 2U: /* NV_RS_BAR1_OP_RESTORE_SUSPEND: clear PM quiesce + reopen if unquiesced */
		return kms_restore_bar1_until(gpu_id, false, has_deadline, deadline,
					      0, false, NULL) ? 0 : -EBUSY;
	case 3U: /* NV_RS_BAR1_OP_REVOKE_LOST: permanent revoke on lost GPU */
		return kms_revoke_bar1_deadline(gpu_id, true, true, false,
						has_deadline, dl);
	case 4U: /* NV_RS_BAR1_OP_REVOKE_DYN: full dynamic BAR1 revoke outside quiesce */
		return kms_revoke_bar1_deadline(gpu_id, false, true, false,
						has_deadline, dl);
	case 5U: /* NV_RS_BAR1_OP_QUIESCE_RUNTIME: reversible runtime peer drain (dyn + static) */
		return kms_revoke_bar1_deadline(gpu_id, true, false, true,
						has_deadline, dl);
	case 6U: /* NV_RS_BAR1_OP_COMMIT_RUNTIME: commit dyn permanent + suspend static */
		return kms_commit_bar1_suspend(gpu_id, has_deadline, dl);
	case 7U: /* NV_RS_BAR1_OP_RESTORE_RUNTIME: clear runtime quiesce + reopen if unquiesced */
		return kms_restore_bar1_until(gpu_id, true, has_deadline, deadline,
					      0, false, NULL) ? 0 : -EBUSY;
	default:
		return -EINVAL;
	}
}

static int __init nv_rs_modeset_init(void)
{
	int ret;
	u32 ops_st;
	umode_t devnode_mode;

	if (virtual_heads < 1 || virtual_heads > NV_RS_KMS_MAX_HEADS) {
		pr_err("nvidia_rs_modeset: virtual_heads must be between 1 and %u\n",
		       NV_RS_KMS_MAX_HEADS);
		return -EINVAL;
	}

	/* Verify RM ops handshake with nvidia_rs.ko & register hotplug/PM callbacks (#466). */
	memset(&nv_rs_rm_ops, 0, sizeof(nv_rs_rm_ops));
	nv_rs_rm_ops.version_string = (unsigned long)nv_rs_modeset_version;
	ops_st = nv_rs_modeset_get_rm_ops(&nv_rs_rm_ops);
	if (ops_st != 0)
		pr_warn("nvidia_rs_modeset: nv_rs_modeset_get_rm_ops returned 0x%x\n", ops_st);
#ifdef KBUILD_MODNAME
	nv_rs_kms_wq = NV_RS_SYSTEM_PERCPU_WQ;
#else
	nv_rs_kms_wq = alloc_workqueue("nv_rs_kms_wq", WQ_HIGHPRI | WQ_UNBOUND, 0);
	if (!nv_rs_kms_wq)
		return -ENOMEM;
#endif
	{
		unsigned int i;

		for (i = 0; i < KMS_BAR1_ROLLBACK_SLOTS; i++)
			INIT_WORK(&kms_bar1_rollback_slots[i].work,
				  kms_bar1_rollback_work_fn);
	}
	nv_rs_modeset_set_callbacks(&nv_rs_ms_rm_callbacks);
	nv_rs_modeset_register_bar1_revoke(kms_bar1_op);
	nv_rs_idle_register_kms_blockers(kms_idle_blockers);

	devnode_mode = nv_rs_device_file_initial_mode();
	nv_rs_modeset_misc.mode = devnode_mode;
	nv_rs_modeset_compat_misc.mode = devnode_mode;
	ret = misc_register(&nv_rs_modeset_misc);
	if (ret) {
		nv_rs_idle_register_kms_blockers(NULL);
		nv_rs_modeset_register_bar1_revoke(NULL);
		nv_rs_modeset_set_callbacks(NULL);
#ifndef KBUILD_MODNAME
		destroy_workqueue(nv_rs_kms_wq);
#endif
		nv_rs_kms_wq = NULL;
		kms_bar1_quiesce_free_all();
		return ret;
	}
	if (misc_register(&nv_rs_modeset_compat_misc) == 0)
		nv_rs_modeset_compat_registered = true;
/* stock divergence SD-5246: non-GPL modeset fallbacks (sysfs/dma-buf/hrtimer/split_page). */
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_SYSFS)
	if (modeset_sysfs_compat && nv_rs_modeset_compat_registered &&
	    THIS_MODULE->mkobj.kobj.parent)
		nv_rs_sysfs_nvidia_modeset_linked =
			sysfs_create_link_nowarn(THIS_MODULE->mkobj.kobj.parent,
						 &THIS_MODULE->mkobj.kobj,
						 "nvidia_modeset") == 0;
#endif

	pr_info("nvidia_rs_modeset: registered /dev/nvidia-rs-modeset%s (standalone KAPI, virtual_display=%u)\n",
		nv_rs_modeset_compat_registered ? " and /dev/nvidia-modeset" : "",
		virtual_display ? 1u : 0u);
	return 0;
}

static void __exit nv_rs_modeset_exit(void)
{
	nv_rs_idle_register_kms_blockers(NULL);
	nv_rs_modeset_register_bar1_revoke(NULL);
	nv_rs_modeset_set_callbacks(NULL);
	/* Drains kms_deferred_put_work and BAR1 rollback work before sessions are parked. */
	if (nv_rs_kms_wq)
		flush_workqueue(nv_rs_kms_wq);
	/* Buffers and scanout backings whose client free never confirmed stay parked in the core
	 * module: it owns them after this unload and releases them once the GPU itself is gone. */
/* stock divergence SD-5246: non-GPL modeset fallbacks (sysfs/dma-buf/hrtimer/split_page). */
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_SYSFS)
	if (nv_rs_sysfs_nvidia_modeset_linked) {
		sysfs_remove_link(THIS_MODULE->mkobj.kobj.parent, "nvidia_modeset");
		nv_rs_sysfs_nvidia_modeset_linked = false;
	}
#endif
	kms_retire_retained_sessions(0U, false);
	/* A session whose root free never confirmed still owns buffers the firmware may be writing
	 * through.  Upstream leaves them on this module's list, which the unload then destroys while
	 * their retention slots stay consumed in the core module.  Parking hands them to that module
	 * instead: it outlives this unload, retries the free on the next open of the GPU, and keeps
	 * them allocated when the GPU itself is gone. */
	for (;;) {
		struct nv_rs_kms_retained_session *s;
		int i;

		mutex_lock(&nv_rs_kms_lock);
		if (list_empty(&nv_rs_retained_session_list)) {
			mutex_unlock(&nv_rs_kms_lock);
			break;
		}
		s = list_first_entry(&nv_rs_retained_session_list,
				     struct nv_rs_kms_retained_session, link);
		list_del_init(&s->link);
		mutex_unlock(&nv_rs_kms_lock);
		pr_warn("nvidia_rs_modeset: parking the buffers of retained client 0x%x\n",
			s->h_client);
		if (s->core_pb.os_handle)
			nv_rs_modeset_dma_park(&s->core_pb, s->gpu_id, s->h_client);
		for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
			if (s->crc_notifier_buf[i].os_handle)
				nv_rs_modeset_dma_park(&s->crc_notifier_buf[i],
						       s->gpu_id, s->h_client);
			if (s->win_pb[i].os_handle)
				nv_rs_modeset_dma_park(&s->win_pb[i], s->gpu_id,
						       s->h_client);
		}
		/* The scanout backings the session retained go the same way: freeing the session
		 * without them would leave their DMA mappings and pages unreachable. */
		kms_park_retained_mem_list(&s->retained_mem_list, s->gpu_id, s->h_client,
					   s->dma_session_id);
		kfree(s);
	}
	if (nv_rs_modeset_compat_registered) {
		misc_deregister(&nv_rs_modeset_compat_misc);
		nv_rs_modeset_compat_registered = false;
	}
	misc_deregister(&nv_rs_modeset_misc);
	{
		unsigned long qflags;

		spin_lock_irqsave(&nv_rs_kms_quarantined_lock, qflags);
		kms_quarantine_exiting = true;
		spin_unlock_irqrestore(&nv_rs_kms_quarantined_lock, qflags);
	}
	cancel_delayed_work_sync(&kms_quarantine_work);
	if (nv_rs_kms_wq) {
#ifdef KBUILD_MODNAME
		flush_workqueue(nv_rs_kms_wq);
#else
		destroy_workqueue(nv_rs_kms_wq);
#endif
		nv_rs_kms_wq = NULL;
	}
	kms_bar1_quiesce_free_all();
	kms_quarantined_vidmem_free_all();
	pr_info("nvidia_rs_modeset: unloaded\n");
}

module_init(nv_rs_modeset_init);
module_exit(nv_rs_modeset_exit);
MODULE_LICENSE("Dual MIT/GPL");
MODULE_DESCRIPTION("nvdriver standalone modeset & KAPI module (/dev/nvidia-rs-modeset)");
#if defined(NV_RS_HAVE_MODULE_IMPORT_NS_STR) || LINUX_VERSION_CODE >= KERNEL_VERSION(6, 13, 0)
MODULE_IMPORT_NS("DMA_BUF");
#elif LINUX_VERSION_CODE >= KERNEL_VERSION(5, 16, 0) || defined(RHEL_RELEASE_CODE)
MODULE_IMPORT_NS(DMA_BUF);
#endif
