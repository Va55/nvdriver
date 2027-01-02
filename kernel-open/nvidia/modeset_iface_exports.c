// SPDX-License-Identifier: LicenseRef-MITNC-1.1
/* Export all nv_rs_modeset_* Rust FFI entry points from nvidia_rs.ko.
 *
 * Keeping these in the nv_rs_* namespace avoids colliding with stock nvidia.ko's
 * nvidia_get_rm_ops export during host Dual-GPU Parity runs, while allowing the
 * standalone nvidia_rs_modeset_bridge.ko module to expose nvidia_get_rm_ops with
 * the exact C prototype and CONFIG_MODVERSIONS CRC of the release it is built for
 * (580.178.04 or a driver profile's, NV_RS_MODESET_RELEASE) to stock
 * nvidia-modeset.ko and nvidia-drm.ko. */
#include <linux/device.h>
#include <linux/dma-mapping.h>
#include <linux/list.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/pm_runtime.h>
#include <linux/scatterlist.h>
#include <linux/slab.h>
#include <linux/string.h>
#include <linux/types.h>

#include "../nvidia-modeset/nv_rs_kms_abi.h"
#include "modeset_iface_exports.h"

#ifdef __KERNEL__
unsigned int nv_rs_modeset_audio_dynamic_power_get(struct pci_dev *hda_pdev,
						   struct device **devs,
						   unsigned int max_devs);
void nv_rs_modeset_audio_dynamic_power_put(struct device **devs,
					   unsigned int count);
#endif

struct nv_rs_retained_dma;

struct nv_rs_modeset_dma_handle {
	struct pci_dev *pdev;
	void *cpu_va;
	dma_addr_t dma_addr;
	size_t size;
	/* GPU the buffer was allocated for, kept so that the release of its retention slot can give
	 * the slot back to the right per-GPU budget; the free path has no gpu_id of its own. */
	u32 gpu_id;
	u64 session_id;
	/* Parked-descriptor reserved along with this handle, so that parking a buffer after a refused
	 * client free cannot fail for want of an allocation.  Consumed by nv_rs_modeset_dma_park() or
	 * released by nv_rs_modeset_dma_free(). */
	struct nv_rs_retained_dma *park;
};

extern u32 nv_rs_modeset_get_rm_ops(void *rm_ops);
extern u32 nv_rs_modeset_get_rm_ops_form(void *rm_ops, u32 form);
extern int nv_rs_modeset_alloc_stack(void **sp);
extern void nv_rs_modeset_free_stack(void *sp);
extern u32 nv_rs_modeset_enumerate_gpus(void *gpu_info);
extern int nv_rs_modeset_open_gpu(u32 gpu_id, void *sp);
extern void nv_rs_modeset_close_gpu(u32 gpu_id, void *sp);
extern int nv_rs_modeset_open_gpu_reset_aware(u32 gpu_id, void *sp, u8 reset_aware);
extern void nv_rs_modeset_close_gpu_reset_aware(u32 gpu_id, void *sp, u8 reset_aware);
extern u32 nv_rs_modeset_interface(void);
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
extern int nv_rs_modeset_rearm_vblank_intr(u32 gpu_id, u32 head);
extern u32 nv_rs_modeset_dispatch_irq(u32 kind, u32 gpu_id, u32 head_or_dpy,
                                      u32 extra_unplug_mask);
extern int nv_rs_modeset_vram_alloc(u32 gpu_id, u64 size, u64 align, u32 flags,
                                    struct nv_rs_modeset_vram_alloc *out);
extern void nv_rs_modeset_vram_free(u32 gpu_id, u64 token);
extern int nv_rs_modeset_vram_bar1_info(u32 gpu_id, u64 vram_offset, u64 size,
                                        u64 *out_bar1_phys);
extern int nv_rs_modeset_bar1_map(u32 gpu_id, u64 vram_offset, u64 size,
                                  u64 *out_bar1_phys, u64 *out_cookie);
extern void nv_rs_modeset_bar1_unmap(u32 gpu_id, u64 cookie);
extern int nv_rs_modeset_query_rm_mem(u32 h_client, u32 h_memory,
                                      struct nv_rs_modeset_vram_alloc *out);
extern int nv_rs_modeset_import_rm_file(u32 h_client, void *filp, u32 h_parent,
                                        u32 *h_object);
extern int nv_rs_modeset_acquire_rm_sysmem_pages_v2(u32 h_client, u32 h_memory,
                                                    struct page ***out_pages,
                                                    u32 *out_page_count,
                                                    u64 *out_size,
                                                    u32 *out_cache,
                                                    u64 *out_pin_token);
extern int nv_rs_modeset_read_semsurf(u32 h_client, u32 h_semsurf,
                                      u64 index, u64 *out_value);
extern u32 nv_rs_modeset_gsp_register_mem(u32 gpu_id, u32 h_client,
                                          u32 h_device, u32 h_memory,
                                          u32 h_class, u64 phys_addr,
                                          u64 size, u32 pte_kind, u32 flags);
extern u32 nv_rs_modeset_gsp_alloc_ctxdma(u32 gpu_id, u32 h_client,
                                          u32 h_device, u32 h_subdevice,
                                          u32 h_ctxdma, u32 h_memory,
                                          u32 flags, u64 offset, u64 limit);
extern u32 nv_rs_modeset_gsp_bind_ctxdma(u32 gpu_id, u32 h_client,
                                         u32 h_channel, u32 h_ctxdma);
extern u32 nv_rs_modeset_gsp_detach_pushbuf(u32 gpu_id, u32 h_client,
                                            u32 h_class, u32 h_instance);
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
extern int nv_rs_nvkms_validate_query_dpy_static_data(u64 address, u32 size, bool since_615, u32 device_handle,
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
extern int nv_rs_nvkms_mode_from_edid(const u8 *edid, u32 edid_len, u32 mode_index, void *out_timing);
extern int nv_rs_nvkms_output_bpc(const u8 *edid, u32 edid_len, bool dp, const u8 color[16]);
extern int nv_rs_nvkms_mode_validate(const void *timing, u32 max_w, u32 max_h, u32 max_pclk_khz);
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
extern int nv_rs_nvkms_perm_revoke_expl(u64 owner_file_id, u32 rm_device_id, u32 perm_type,
                                        const u8 *payload);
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
extern int nv_rs_nvkms_decode_crc32_notifier(const u32 *words, u32 *comp_out, u32 *rg_out, u32 *out_out);
extern void nv_rs_nvkms_state_rel_dev(u64 file_id, u32 device_handle);
extern void nv_rs_nvkms_state_rel_file(u64 file_id);
extern int nv_rs_drm_validate_gem_alloc_nvkms(u8 modeset_enabled, u16 pad0, u32 pad1,
                                              u64 memory_size, u64 page_size,
                                              u64 *out_aligned_size);
extern int nv_rs_drm_validate_gem_import_userspace(u64 address, u64 size, u64 page_size,
                                                   u64 *out_pages_count);
extern int nv_rs_drm_validate_semsurf_fence_ctx_create(u8 modeset_enabled, u32 pad,
                                                       u64 nvkms_params_ptr,
                                                       u64 nvkms_params_size);
extern int nv_rs_drm_validate_semsurf_fence_create(u8 modeset_enabled, u32 pad, u32 ctx_type);
extern int nv_rs_drm_validate_semsurf_fence_wait(u8 modeset_enabled, s32 fd, u64 pre_wait_value,
                                                 u64 post_wait_value, u32 ctx_type);
extern int nv_rs_drm_validate_semsurf_fence_attach(u8 modeset_enabled, u8 target_present,
                                                   u32 ctx_type);
extern int nv_rs_drm_validate_gem_import_nvkms(u8 modeset_enabled, u64 mem_size,
                                               u64 nvkms_params_ptr, u64 nvkms_params_size,
                                               u64 page_size, u64 *out_aligned_size);
extern int nv_rs_drm_validate_gem_export_nvkms(u8 modeset_enabled, u32 pad, u32 obj_type,
                                               u64 nvkms_params_ptr, u64 nvkms_params_size);
extern int nv_rs_drm_validate_gem_export_dmabuf(u8 modeset_enabled, u32 pad, u32 obj_type,
                                                u64 nvkms_params_ptr, u64 nvkms_params_size);
extern int nv_rs_drm_validate_prime_fence_ctx_create(u8 modeset_enabled, u32 index, u64 size,
                                                     u64 import_ptr, u64 import_size,
                                                     u64 event_ptr, u64 event_size);
extern int nv_rs_drm_validate_gem_prime_fence_attach(u8 modeset_enabled, u32 pad,
                                                     u8 target_present, u32 ctx_type);
extern int nv_rs_drm_validate_semsurf_export_to_syncobj_point(u8 modeset_enabled, u32 ctx_type,
                                                              u8 syncobj_found);
extern int nv_rs_drm_validate_syncobj_get_syncfd(u8 modeset_enabled, u8 syncobj_found);
bool nv_rs_modeset_gpu_quarantined(u32 gpu_id); /* C, in pci_driver.c */

int nv_rs_modeset_dma_alloc(u32 gpu_id, u64 size,
                            struct nv_rs_modeset_dma_buf *out);
void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *buf);

/* Every buffer created through nv_rs_modeset_dma_alloc() takes one of these slots, before the
 * allocation and the ctxdma binding that would make it unretainable.  One failed teardown has at most
 * ten buffers to hold back (core push buffer, notifier, and a CRC notifier and a window push buffer per
 * head), so the budget covers a run of failed teardowns across several devices rather than a single
 * one.  A slot is taken at creation and goes back only when the buffer is really freed, so the cap
 * fails closed where it can still refuse work: once the slots are gone, creating another buffer fails
 * with -ENOSPC instead of producing one that would have to be leaked for want of a slot.  The count is
 * read and written under `nv_rs_retained_dma_lock` only. */
#define NV_RS_MODESET_MAX_RETAINED 128U

/* The aggregate cap alone lets one GPU's parked buffers take every slot, and the next GPU then fails
 * its very first display allocation with -ENOSPC without owning a single retained buffer.  Each GPU
 * therefore has its own cap on top: ten is what one failed teardown of that GPU can park (core push
 * buffer, notifier, a CRC notifier and a window push buffer per head, four heads). */
#define NV_RS_MODESET_MAX_RETAINED_PER_GPU 10U
/* One budget entry per GPU id this tree can hold (`NV_RS_KMS_MAX_GPUS`, matching `NV_MAX_GPUS` of
 * the modeset ABI).  A gpu_id is a PCI domain/bus/device/function word, not an index, so entries are
 * matched by id; an entry whose count is back to zero is free for the id of a newly opened GPU. */
#define NV_RS_MODESET_GPU_BUDGETS NV_RS_KMS_MAX_GPUS

static LIST_HEAD(nv_rs_retained_dma_list);
static DEFINE_MUTEX(nv_rs_retained_dma_lock);
static unsigned int nv_rs_retained_dma_count;

/* Parked buffers exist because a client free was not confirmed, so the firmware may still write
 * through the ctxdma that binds them.  The verdict on whether the device can still do that is
 * reached by whoever tears the GPU down, not by the module that owns the list: a teardown that
 * failed to confirm quiescence leaves a device free to keep writing, and the parked buffers then
 * must not go back to the allocator.  Recorded per GPU id, next to the list it judges. */
#define NV_RS_MODESET_QUIESCED_GPUS NV_RS_KMS_MAX_GPUS
#define NV_RS_MODESET_QUIESCED_VERDICTS (NV_RS_MODESET_QUIESCED_GPUS * 4U)

/* The verdict is asked for, never assumed.  A parked buffer goes back to the allocator only when the
 * teardown of its GPU recorded that the firmware was confirmed stopped; a GPU nobody recorded, a GPU
 * recorded as still able to write and a verdict that was never stored all have the same answer, and it
 * is the safe one.  Entries are matched by id across the whole table before a free slot is taken, so a
 * verdict for one GPU can be neither overwritten by another's nor left behind in a later slot by an
 * empty one in front of it. */
enum nv_rs_dma_gpu_state {
	NV_RS_DMA_GPU_SLOT_FREE = 0,
	NV_RS_DMA_GPU_QUIESCED,
	NV_RS_DMA_GPU_MAY_WRITE,
};

struct nv_rs_dma_gpu_verdict {
	u32 gpu_id;
	u64 session_id;
	enum nv_rs_dma_gpu_state state;
};

struct nv_rs_dma_gpu_active_session {
	u32 gpu_id;
	u64 session_id;
	struct pci_dev *pdev;
};

struct nv_rs_dma_flr_verdict {
	u32 gpu_id;
	u64 before_session_id; /* 0 = before any subsequent probe; >0 = certifies sessions < before_session_id */
};
static struct nv_rs_dma_gpu_verdict nv_rs_dma_gpu[NV_RS_MODESET_QUIESCED_VERDICTS];
static struct nv_rs_dma_flr_verdict nv_rs_dma_flr_quiesced[NV_RS_MODESET_QUIESCED_GPUS];
static struct nv_rs_dma_gpu_active_session nv_rs_dma_active[NV_RS_MODESET_QUIESCED_GPUS];
static DEFINE_MUTEX(nv_rs_dma_gpu_lock);

/* Per-GPU display FE instance-memory pointer (0x610010/0x610014, SD-98).
 * Kept in nvidia_rs.ko so unloading and reloading nvidia_rs_modeset while GSP-RM
 * stays live does not lose the pointer teardown cleared, and cleared on GPU remove,
 * PM suspend teardown, or FLR when GSP-RM will re-run instmemStateInitLocked. */
struct nv_rs_saved_disp_instmem {
	bool active;
	u32 gpu_id;
	u32 cfg;
	u32 addr;
};

static struct nv_rs_saved_disp_instmem nv_rs_disp_instmem[NV_RS_KMS_MAX_GPUS];
static DEFINE_SPINLOCK(nv_rs_disp_instmem_lock);

bool nv_rs_modeset_save_disp_instmem(u32 gpu_id, u32 cfg, u32 addr)
{
	struct nv_rs_saved_disp_instmem *dst = NULL;
	unsigned long flags;
	unsigned int i;

	if (cfg == 0U)
		return true;
	spin_lock_irqsave(&nv_rs_disp_instmem_lock, flags);
	for (i = 0; i < NV_RS_KMS_MAX_GPUS; i++) {
		if (nv_rs_disp_instmem[i].active && nv_rs_disp_instmem[i].gpu_id == gpu_id) {
			dst = &nv_rs_disp_instmem[i];
			break;
		}
		if (!nv_rs_disp_instmem[i].active && !dst)
			dst = &nv_rs_disp_instmem[i];
	}
	if (dst) {
		dst->active = true;
		dst->gpu_id = gpu_id;
		dst->cfg = cfg;
		dst->addr = addr;
	}
	spin_unlock_irqrestore(&nv_rs_disp_instmem_lock, flags);
	return dst != NULL;
}

bool nv_rs_modeset_get_disp_instmem(u32 gpu_id, u32 *out_cfg, u32 *out_addr)
{
	bool found = false;
	unsigned long flags;
	unsigned int i;

	if (!out_cfg || !out_addr)
		return false;
	spin_lock_irqsave(&nv_rs_disp_instmem_lock, flags);
	for (i = 0; i < NV_RS_KMS_MAX_GPUS; i++) {
		if (nv_rs_disp_instmem[i].active && nv_rs_disp_instmem[i].gpu_id == gpu_id) {
			*out_cfg = nv_rs_disp_instmem[i].cfg;
			*out_addr = nv_rs_disp_instmem[i].addr;
			found = true;
			break;
		}
	}
	spin_unlock_irqrestore(&nv_rs_disp_instmem_lock, flags);
	return found;
}

void nv_rs_modeset_clear_disp_instmem(u32 gpu_id)
{
	unsigned long flags;
	unsigned int i;

	spin_lock_irqsave(&nv_rs_disp_instmem_lock, flags);
	for (i = 0; i < NV_RS_KMS_MAX_GPUS; i++) {
		if (nv_rs_disp_instmem[i].active && nv_rs_disp_instmem[i].gpu_id == gpu_id) {
			nv_rs_disp_instmem[i].active = false;
			nv_rs_disp_instmem[i].gpu_id = 0U;
			nv_rs_disp_instmem[i].cfg = 0U;
			nv_rs_disp_instmem[i].addr = 0U;
		}
	}
	spin_unlock_irqrestore(&nv_rs_disp_instmem_lock, flags);
}

static struct nv_rs_dma_gpu_active_session *
nv_rs_dma_find_active_locked(u32 gpu_id, struct nv_rs_dma_gpu_active_session **out_free)
{
	unsigned int i;

	for (i = 0; i < NV_RS_MODESET_QUIESCED_GPUS; i++) {
		if (nv_rs_dma_active[i].session_id != 0 && nv_rs_dma_active[i].gpu_id == gpu_id)
			return &nv_rs_dma_active[i];
		if (out_free && !*out_free && nv_rs_dma_active[i].session_id == 0)
			*out_free = &nv_rs_dma_active[i];
	}
	return NULL;
}

static struct pci_dev *nv_rs_dma_clear_active_locked(u32 gpu_id, u64 session_id)
{
	struct nv_rs_dma_gpu_active_session *s = nv_rs_dma_find_active_locked(gpu_id, NULL);
	struct pci_dev *old_pdev;

	if (!s || session_id == 0 || s->session_id != session_id)
		return NULL;
	old_pdev = s->pdev;
	memset(s, 0, sizeof(*s));
	return old_pdev;
}

static struct pci_dev *nv_rs_dma_gpu_get_active_pdev(u32 gpu_id, u64 *out_session_id, bool take_ref)
{
	struct nv_rs_dma_gpu_active_session *s;
	struct pci_dev *pdev = NULL;
	u64 session_id = 0;

	mutex_lock(&nv_rs_dma_gpu_lock);
	s = nv_rs_dma_find_active_locked(gpu_id, NULL);
	if (s) {
		session_id = s->session_id;
		if (take_ref && s->pdev)
			pdev = pci_dev_get(s->pdev);
	}
	mutex_unlock(&nv_rs_dma_gpu_lock);
	if (out_session_id)
		*out_session_id = session_id;
	return pdev;
}

u64 nv_rs_modeset_dma_gpu_current_session(u32 gpu_id)
{
	u64 session_id = 0;
	(void)nv_rs_dma_gpu_get_active_pdev(gpu_id, &session_id, false);
	return session_id;
}
EXPORT_SYMBOL(nv_rs_modeset_dma_gpu_current_session);

void nv_rs_modeset_dma_note_gpu_probe(struct pci_dev *pdev, u32 gpu_id, u64 session_id)
{
	struct nv_rs_dma_gpu_active_session *s, *free_slot = NULL;
	struct pci_dev *old_pdev = NULL;
	unsigned int i;

	if (!pdev || session_id == 0) return;
	mutex_lock(&nv_rs_dma_gpu_lock);
	for (i = 0; i < NV_RS_MODESET_QUIESCED_GPUS; i++)
		if (nv_rs_dma_flr_quiesced[i].gpu_id == gpu_id &&
		    nv_rs_dma_flr_quiesced[i].before_session_id == 0)
			nv_rs_dma_flr_quiesced[i].before_session_id = session_id;
	s = nv_rs_dma_find_active_locked(gpu_id, &free_slot);
	if (!s) s = free_slot;
	if (s) {
		old_pdev = s->pdev;
		*s = (struct nv_rs_dma_gpu_active_session){ gpu_id, session_id, pci_dev_get(pdev) };
	}
	mutex_unlock(&nv_rs_dma_gpu_lock);
	if (old_pdev) pci_dev_put(old_pdev);
}

void nv_rs_modeset_dma_note_gpu_remove(u32 gpu_id, u64 session_id)
{
	struct pci_dev *old_pdev;
	mutex_lock(&nv_rs_dma_gpu_lock);
	old_pdev = nv_rs_dma_clear_active_locked(gpu_id, session_id);
	mutex_unlock(&nv_rs_dma_gpu_lock);
	if (old_pdev) pci_dev_put(old_pdev);
}

static bool nv_rs_dma_may_write_is_redundant_locked(u32 gpu_id)
{
	unsigned int i;

	for (i = 0; i < NV_RS_MODESET_QUIESCED_GPUS; i++)
		if (nv_rs_dma_flr_quiesced[i].gpu_id == gpu_id)
			return false;
	for (i = 0; i < NV_RS_MODESET_QUIESCED_VERDICTS; i++)
		if (nv_rs_dma_gpu[i].state == NV_RS_DMA_GPU_QUIESCED &&
		    nv_rs_dma_gpu[i].gpu_id == gpu_id)
			return false;
	return true;
}

/* False if the table is full: the verdict is then not recorded, which reads as "may still write". */
bool nv_rs_modeset_dma_note_gpu_quiescence(u32 gpu_id, u64 session_id, bool quiesced)
{
	enum nv_rs_dma_gpu_state state = quiesced ? NV_RS_DMA_GPU_QUIESCED : NV_RS_DMA_GPU_MAY_WRITE;
	struct nv_rs_dma_gpu_verdict *free_slot = NULL;
	struct pci_dev *old_pdev;
	bool recorded = false;
	unsigned int i;

	mutex_lock(&nv_rs_dma_gpu_lock);
	old_pdev = nv_rs_dma_clear_active_locked(gpu_id, session_id);
	if (session_id == 0 && quiesced) {
		struct nv_rs_dma_flr_verdict *flr_slot = NULL;
		for (i = 0; i < NV_RS_MODESET_QUIESCED_GPUS; i++) {
			if (nv_rs_dma_flr_quiesced[i].gpu_id == gpu_id) {
				flr_slot = &nv_rs_dma_flr_quiesced[i];
				break;
			}
			if (nv_rs_dma_flr_quiesced[i].gpu_id == 0 && !flr_slot)
				flr_slot = &nv_rs_dma_flr_quiesced[i];
		}
		/* Dedicated per-GPU FLR slot guarantees FLR recovery succeeds even when the
		 * session verdict table is full, while preserving session-bounded FLR coverage
		 * and session-specific verdicts across a later probe. */
		if (flr_slot) {
			*flr_slot = (struct nv_rs_dma_flr_verdict){ gpu_id, 0 };
			for (i = 0; i < NV_RS_MODESET_QUIESCED_VERDICTS; i++) {
				struct nv_rs_dma_gpu_verdict *v = &nv_rs_dma_gpu[i];
				if (v->state != NV_RS_DMA_GPU_SLOT_FREE && v->gpu_id == gpu_id)
					v->state = NV_RS_DMA_GPU_QUIESCED;
			}
			recorded = true;
		}
	} else {
		for (i = 0; i < NV_RS_MODESET_QUIESCED_VERDICTS; i++) {
			struct nv_rs_dma_gpu_verdict *v = &nv_rs_dma_gpu[i];
			if (v->state != NV_RS_DMA_GPU_SLOT_FREE && v->gpu_id == gpu_id &&
			    v->session_id == session_id) {
				if (v->state != NV_RS_DMA_GPU_MAY_WRITE || state == NV_RS_DMA_GPU_MAY_WRITE)
					v->state = state;
				recorded = true;
				break;
			}
			if (v->state == NV_RS_DMA_GPU_SLOT_FREE && !free_slot) free_slot = v;
		}
		if (!recorded && !free_slot && state == NV_RS_DMA_GPU_QUIESCED) {
			/* Reclaim a redundant MAY_WRITE slot (whose GPU has no QUIESCED/FLR
			 * verdict, so unrecorded == MAY_WRITE) rather than stranding QUIESCED
			 * verdicts on unrelated GPUs. */
			for (i = 0; i < NV_RS_MODESET_QUIESCED_VERDICTS; i++)
				if (nv_rs_dma_gpu[i].state == NV_RS_DMA_GPU_MAY_WRITE &&
				    nv_rs_dma_may_write_is_redundant_locked(nv_rs_dma_gpu[i].gpu_id)) {
					free_slot = &nv_rs_dma_gpu[i];
					break;
				}
		}
		if (!recorded && free_slot) {
			*free_slot = (struct nv_rs_dma_gpu_verdict){ gpu_id, session_id, state };
			recorded = true;
		}
	}
	mutex_unlock(&nv_rs_dma_gpu_lock);
	if (old_pdev) pci_dev_put(old_pdev);
	return recorded;
}

static bool nv_rs_dma_session_is_current(u64 entry_session, u64 current_session)
{
	return current_session != 0 && entry_session == current_session;
}

static bool nv_rs_dma_flr_covers_session(const struct nv_rs_dma_flr_verdict *flr,
					 u64 session_id, u64 active_sid)
{
	if (flr->before_session_id == 0)
		return session_id == 0 || active_sid == 0 || session_id != active_sid;
	return session_id != 0 && session_id < flr->before_session_id;
}

static bool nv_rs_dma_gpu_session_quiesced_locked(u32 gpu_id, u64 session_id, u64 active_sid)
{
	unsigned int i;
	bool flr_quiesced = false;

	for (i = 0; i < NV_RS_MODESET_QUIESCED_GPUS; i++)
		if (nv_rs_dma_flr_quiesced[i].gpu_id == gpu_id) {
			flr_quiesced = nv_rs_dma_flr_covers_session(&nv_rs_dma_flr_quiesced[i],
								    session_id, active_sid);
			break;
		}
	if (session_id != 0) {
		for (i = 0; i < NV_RS_MODESET_QUIESCED_VERDICTS; i++) {
			const struct nv_rs_dma_gpu_verdict *v = &nv_rs_dma_gpu[i];

			if (v->state == NV_RS_DMA_GPU_SLOT_FREE || v->gpu_id != gpu_id)
				continue;
			if (v->session_id == session_id) {
				flr_quiesced = v->state == NV_RS_DMA_GPU_QUIESCED;
				break;
			}
		}
	}
	return flr_quiesced;
}

static bool nv_rs_dma_gpu_session_quiesced(u32 gpu_id, u64 session_id)
{
	struct nv_rs_dma_gpu_active_session *active;
	u64 active_sid;
	bool flr_quiesced;

	mutex_lock(&nv_rs_dma_gpu_lock);
	active = nv_rs_dma_find_active_locked(gpu_id, NULL);
	active_sid = active ? active->session_id : 0;
	flr_quiesced = nv_rs_dma_gpu_session_quiesced_locked(gpu_id, session_id, active_sid);
	mutex_unlock(&nv_rs_dma_gpu_lock);
	return flr_quiesced;
}

static bool nv_rs_dma_gpu_session_current_or_quiesced(u32 gpu_id, u64 session_id)
{
	struct nv_rs_dma_gpu_active_session *active;
	u64 active_sid;
	bool releasable;

	mutex_lock(&nv_rs_dma_gpu_lock);
	active = nv_rs_dma_find_active_locked(gpu_id, NULL);
	active_sid = active ? active->session_id : 0;
	releasable = nv_rs_dma_session_is_current(session_id, active_sid) ||
		     nv_rs_dma_gpu_session_quiesced_locked(gpu_id, session_id, active_sid);
	mutex_unlock(&nv_rs_dma_gpu_lock);
	return releasable;
}

static unsigned int nv_rs_dma_gpu_take_quiesced(u32 gpu_id, u64 *out_sessions,
						unsigned int max_sessions,
						struct nv_rs_dma_flr_verdict *out_flr,
						u64 *out_active_session)
{
	struct nv_rs_dma_gpu_active_session *active;
	unsigned int i, count = 0;

	if (out_flr)
		*out_flr = (struct nv_rs_dma_flr_verdict){0};
	if (out_active_session)
		*out_active_session = 0;
	mutex_lock(&nv_rs_dma_gpu_lock);
	if (out_active_session) {
		active = nv_rs_dma_find_active_locked(gpu_id, NULL);
		*out_active_session = active ? active->session_id : 0;
	}
	if (out_flr) {
		for (i = 0; i < NV_RS_MODESET_QUIESCED_GPUS; i++)
			if (nv_rs_dma_flr_quiesced[i].gpu_id == gpu_id) {
				*out_flr = nv_rs_dma_flr_quiesced[i];
				nv_rs_dma_flr_quiesced[i] = (struct nv_rs_dma_flr_verdict){0};
				break;
			}
	}
	for (i = 0; i < NV_RS_MODESET_QUIESCED_VERDICTS && count < max_sessions; i++)
		if (nv_rs_dma_gpu[i].state == NV_RS_DMA_GPU_QUIESCED &&
		    nv_rs_dma_gpu[i].gpu_id == gpu_id) {
			out_sessions[count++] = nv_rs_dma_gpu[i].session_id;
			nv_rs_dma_gpu[i] = (struct nv_rs_dma_gpu_verdict){0};
		}
	mutex_unlock(&nv_rs_dma_gpu_lock);
	return count;
}

bool nv_rs_modeset_dma_gpu_session_stop_confirmed(u32 gpu_id, u64 session_id)
{
	return nv_rs_dma_gpu_session_quiesced(gpu_id, session_id);
}
EXPORT_SYMBOL(nv_rs_modeset_dma_gpu_session_stop_confirmed);

bool nv_rs_modeset_dma_gpu_stop_confirmed(u32 gpu_id)
{
	unsigned int i;
	bool saw_quiesced = false;

	mutex_lock(&nv_rs_dma_gpu_lock);
	for (i = 0; i < NV_RS_MODESET_QUIESCED_GPUS; i++)
		if (nv_rs_dma_flr_quiesced[i].gpu_id == gpu_id &&
		    nv_rs_dma_flr_quiesced[i].before_session_id == 0) {
			saw_quiesced = true;
			break;
		}
	for (i = 0; i < NV_RS_MODESET_QUIESCED_VERDICTS; i++) {
		if (nv_rs_dma_gpu[i].state == NV_RS_DMA_GPU_SLOT_FREE ||
		    nv_rs_dma_gpu[i].gpu_id != gpu_id)
			continue;
		if (nv_rs_dma_gpu[i].state == NV_RS_DMA_GPU_MAY_WRITE) {
			saw_quiesced = false;
			break;
		}
		saw_quiesced = true;
	}
	mutex_unlock(&nv_rs_dma_gpu_lock);
	return saw_quiesced;
}
EXPORT_SYMBOL(nv_rs_modeset_dma_gpu_stop_confirmed);

struct nv_rs_retained_gpu_budget {
	u32 gpu_id;
	unsigned int count;
};

static struct nv_rs_retained_gpu_budget
	nv_rs_retained_gpu[NV_RS_MODESET_GPU_BUDGETS];

/* Callers hold `nv_rs_retained_dma_lock`.  `create` lets the caller claim a released entry for a
 * GPU that has none yet; without it the lookup only reports an existing budget. */
static struct nv_rs_retained_gpu_budget *
nv_rs_retained_gpu_budget(u32 gpu_id, bool create)
{
	struct nv_rs_retained_gpu_budget *released = NULL;
	unsigned int i;

	for (i = 0; i < NV_RS_MODESET_GPU_BUDGETS; i++) {
		struct nv_rs_retained_gpu_budget *e = &nv_rs_retained_gpu[i];

		if (e->count == 0) {
			if (!released)
				released = e;
			continue;
		}
		if (e->gpu_id == gpu_id)
			return e;
	}
	if (!create || !released)
		return NULL;
	released->gpu_id = gpu_id;
	return released;
}

static bool nv_rs_retained_slot_take(u32 gpu_id)
{
	struct nv_rs_retained_gpu_budget *e;
	bool taken = false;

	mutex_lock(&nv_rs_retained_dma_lock);
	e = nv_rs_retained_gpu_budget(gpu_id, true);
	if (!e) {
		mutex_unlock(&nv_rs_retained_dma_lock);
		pr_err("nvidia_rs: no per-GPU retention budget left for GPU 0x%x\n", gpu_id);
		return false;
	}
	if (nv_rs_retained_dma_count >= NV_RS_MODESET_MAX_RETAINED) {
		pr_err("nvidia_rs: retention budget exhausted (%u buffers in total), refusing a buffer of GPU 0x%x\n",
		       nv_rs_retained_dma_count, gpu_id);
	} else if (e->count >= NV_RS_MODESET_MAX_RETAINED_PER_GPU) {
		pr_err("nvidia_rs: retention budget of GPU 0x%x exhausted (%u buffers), refusing another\n",
		       gpu_id, e->count);
	} else {
		nv_rs_retained_dma_count++;
		e->count++;
		taken = true;
	}
	mutex_unlock(&nv_rs_retained_dma_lock);
	return taken;
}

static void nv_rs_retained_slot_drop(u32 gpu_id)
{
	struct nv_rs_retained_gpu_budget *e;

	mutex_lock(&nv_rs_retained_dma_lock);
	if (nv_rs_retained_dma_count)
		nv_rs_retained_dma_count--;
	e = nv_rs_retained_gpu_budget(gpu_id, false);
	if (e && e->count)
		e->count--;
	mutex_unlock(&nv_rs_retained_dma_lock);
}

/* One entry of the parked list.  It is allocated together with the buffer it will describe, never at
 * park time: after a refused client free the buffer must stay reachable, and an allocation there could
 * fail exactly when nothing else is left to name it with. */
struct nv_rs_retained_dma {
	struct nv_rs_modeset_dma_buf buf;
	u32 gpu_id;
	u64 session_id;
	u32 h_client;
	struct list_head link;
};

int nv_rs_modeset_dma_alloc(u32 gpu_id, u64 size,
                            struct nv_rs_modeset_dma_buf *out)
{
	struct pci_dev *pdev;
	struct nv_rs_modeset_dma_handle *h;
	dma_addr_t dma_addr = 0;
	void *cpu_va;
	size_t aligned_size;
	u64 session_id = 0;

	if (!out || size == 0 || size > (64ULL << 20))
		return -EINVAL;
	memset(out, 0, sizeof(*out));
	/* The slot is taken before anything is allocated: a buffer that could not be held back has to
	 * be refused here, while refusing still costs nothing. */
	if (!nv_rs_retained_slot_take(gpu_id))
		return -ENOSPC;

	aligned_size = (size_t)PAGE_ALIGN(size);
	if (aligned_size == 0) {
		nv_rs_retained_slot_drop(gpu_id);
		return -EINVAL;
	}

	/* Acquire pdev and session_id atomically so remove+reprobe cannot mispair them. */
	pdev = nv_rs_dma_gpu_get_active_pdev(gpu_id, &session_id, true);
	if (!pdev) {
		nv_rs_retained_slot_drop(gpu_id);
		return -ENODEV;
	}

	h = kzalloc(sizeof(*h), GFP_KERNEL);
	if (!h) {
		pci_dev_put(pdev);
		nv_rs_retained_slot_drop(gpu_id);
		return -ENOMEM;
	}
	/* The parked-list entry is reserved here, while the buffer is still being built, so that
	 * parking it later cannot fail for want of memory. */
	h->park = kzalloc(sizeof(*h->park), GFP_KERNEL);
	if (!h->park) {
		kfree(h);
		pci_dev_put(pdev);
		nv_rs_retained_slot_drop(gpu_id);
		return -ENOMEM;
	}

	cpu_va = dma_alloc_coherent(&pdev->dev, aligned_size, &dma_addr,
				    GFP_KERNEL | __GFP_ZERO);
	if (!cpu_va) {
		kfree(h->park);
		kfree(h);
		pci_dev_put(pdev);
		nv_rs_retained_slot_drop(gpu_id);
		return -ENOMEM;
	}

	h->pdev = pdev;
	h->cpu_va = cpu_va;
	h->dma_addr = dma_addr;
	h->size = aligned_size;
	h->gpu_id = gpu_id;
	h->session_id = session_id;

	out->cpu_va = cpu_va;
	out->dma_addr = (u64)dma_addr;
	out->size = (u64)aligned_size;
	out->os_handle = h;
	out->retained = true;
	return 0;
}

void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *buf)
{
	struct nv_rs_modeset_dma_handle *h;
	u32 gpu_id;

	if (!buf || !buf->os_handle)
		return;
	h = (struct nv_rs_modeset_dma_handle *)buf->os_handle;
	gpu_id = h->gpu_id;
	buf->os_handle = NULL;
	buf->cpu_va = NULL;
	buf->dma_addr = 0;
	buf->size = 0;
	if (h->pdev && h->cpu_va && h->size)
		dma_free_coherent(&h->pdev->dev, h->size, h->cpu_va,
				  h->dma_addr);
	if (h->pdev)
		pci_dev_put(h->pdev);
	/* A descriptor still reserved here means the buffer was never parked; a parked one was handed
	 * to the list and is freed by the reclaim or drain that releases it. */
	kfree(h->park);
	kfree(h);
	/* The buffer is really gone: the slot it held can serve the next one.  A parked descriptor runs
	 * through here too, once the firmware confirmed the client free. */
	if (buf->retained) {
		buf->retained = false;
		nv_rs_retained_slot_drop(gpu_id);
	}
}

/* A firmware-bound buffer whose client free GSP-RM refused cannot go back to the allocator while the
 * firmware may still own the ctxdma that binds it.  The descriptor is parked here, in the core module,
 * rather than in the modeset device that is freed along with it: ownership then survives the modeset
 * unload, the next KMS open of the same GPU retries the free and hands the buffers back once the client
 * is really gone, and nvidia_rs exit releases whatever is left after the GPU itself is gone.  A parked
 * entry is never returned to the allocator without a confirmed free. */
void nv_rs_modeset_dma_park(struct nv_rs_modeset_dma_buf *buf, u32 gpu_id, u32 h_client);
u32 nv_rs_modeset_dma_reclaim(u32 gpu_id);
void nv_rs_modeset_dma_release_client(u32 gpu_id, u64 session_id, u32 h_client);
void nv_rs_modeset_dma_drain(void);
void nv_rs_modeset_sysmem_park(struct nv_rs_modeset_sysmem_park *p, u32 gpu_id, u32 h_client);

/* Scanout backings a retained session still held when the modeset module unloaded.  The
 * firmware may still read them through the ctxdma whose free was refused, so they follow the parked
 * buffers' rule exactly: released on a confirmed free of their client or on the stop verdict of
 * their GPU, never otherwise.  Under `nv_rs_retained_dma_lock`. */
static LIST_HEAD(nv_rs_retained_sysmem_list);

void nv_rs_rmapi_os_release_kms_pages(u64 token);

/* The release the modeset module would have run (kms_release_retained_mem_list), in its order: the
 * video memory and the DMA mapping first, then the page references, then the RM page pin.
 * `release_pin` is false only at nvidia_rs exit, where the RM node is already down and has destroyed
 * every allocation, the one the pin held included, so neither token names anything any more. */
static void nv_rs_sysmem_park_release(struct nv_rs_modeset_sysmem_park *p, bool release_pin)
{
	u32 i;

	if (release_pin && p->vram_token)
		nv_rs_modeset_vram_free(p->gpu_id, p->vram_token);
	if (p->sgt) {
		dma_unmap_sgtable(p->dma_dev, p->sgt, DMA_TO_DEVICE, 0);
		sg_free_table(p->sgt);
		kfree(p->sgt);
		p->sgt = NULL;
	}
	if (p->dma_dev) {
#ifdef KBUILD_MODNAME
		kobject_put(&p->dma_dev->kobj);
#else
		put_device(p->dma_dev);
#endif
		p->dma_dev = NULL;
	}
	if (p->pages) {
		for (i = 0; i < p->page_count; i++) {
			if (p->pages[i])
				put_page(p->pages[i]);
		}
		kvfree(p->pages);
		p->pages = NULL;
	}
	if (release_pin && p->pin_token)
		nv_rs_rmapi_os_release_kms_pages(p->pin_token);
	p->pin_token = 0;
	/* The record is embedded in `owner`, so nothing of it may be touched after this. */
	kfree(p->owner);
}

/* Takes over a backing from a modeset unload.  The record is embedded in the entry it describes, so
 * this cannot fail; the modeset module has already let go of the entry and never touches it again. */
void nv_rs_modeset_sysmem_park(struct nv_rs_modeset_sysmem_park *p, u32 gpu_id, u32 h_client)
{
	if (!p)
		return;
	p->gpu_id = gpu_id;
	p->h_client = h_client;
	mutex_lock(&nv_rs_retained_dma_lock);
	list_add_tail(&p->link, &nv_rs_retained_sysmem_list);
	mutex_unlock(&nv_rs_retained_dma_lock);
	pr_warn("nvidia_rs: scanout backing parked for client 0x%x\n", h_client);
}

void nv_rs_modeset_dma_park(struct nv_rs_modeset_dma_buf *buf, u32 gpu_id, u32 h_client)
{
	struct nv_rs_modeset_dma_handle *h;
	struct nv_rs_retained_dma *r;

	if (!buf || !buf->os_handle)
		return;
	h = (struct nv_rs_modeset_dma_handle *)buf->os_handle;
	r = h->park;
	if (!r) {
		/* Unreachable by construction: every handle is created with a descriptor already
		 * reserved.  A buffer that lost it cannot be listed, so keeping it allocated and
		 * unreachable is still better than freeing it while the firmware may own the ctxdma. */
		pr_err("nvidia_rs: no reserved descriptor to park a buffer of client 0x%x, keeping it alive\n",
		       h_client);
		return;
	}
	h->park = NULL;
	/* The slot travels with the copy: the descriptor below keeps it and hands it back through
	 * nv_rs_modeset_dma_free() once the firmware confirms the client free. */
	r->buf = *buf;
	r->gpu_id = gpu_id;
	r->session_id = h->session_id;
	r->h_client = h_client;
	/* The descriptor is only cleared once its copy is on the list. */
	memset(buf, 0, sizeof(*buf));
	mutex_lock(&nv_rs_retained_dma_lock);
	list_add_tail(&r->link, &nv_rs_retained_dma_list);
	mutex_unlock(&nv_rs_retained_dma_lock);
	pr_warn("nvidia_rs: buffer parked for client 0x%x\n", h_client);
}

#define NV_RS_DMA_QUIESCED_BATCH 16U

static bool nv_rs_dma_session_in_batch(u64 sid, u64 current_session,
				       const struct nv_rs_dma_flr_verdict *flr,
				       const u64 *sids, unsigned int n)
{
	unsigned int i;
	if (flr && flr->gpu_id != 0 && nv_rs_dma_flr_covers_session(flr, sid, current_session))
		return true;
	for (i = 0; i < n; i++)
		if (sids[i] == sid)
			return true;
	return false;
}

static u64 nv_rs_reclaim_quiesced_sessions[NV_RS_MODESET_QUIESCED_VERDICTS]; /* under nv_rs_retained_dma_lock */

u32 nv_rs_modeset_dma_reclaim(u32 gpu_id)
{
	LIST_HEAD(todo);
	LIST_HEAD(todo_sys);
	LIST_HEAD(batch_dma);
	LIST_HEAD(batch_sys);
	struct nv_rs_retained_dma *r, *tmp;
	struct nv_rs_modeset_sysmem_park *p, *ptmp;
	struct nv_rs_dma_flr_verdict flr = {0};
	u64 current_session = 0;
	u32 released = 0;
	unsigned int n;

	/* Take the full quiesced verdict snapshot and active session in a single nv_rs_dma_gpu_lock
	 * hold under nv_rs_retained_dma_lock so concurrent post-entry verdicts and remove/reprobe
	 * transitions cannot mismatch current_session against the FLR verdict. */
	mutex_lock(&nv_rs_retained_dma_lock);
	n = nv_rs_dma_gpu_take_quiesced(gpu_id, nv_rs_reclaim_quiesced_sessions,
					NV_RS_MODESET_QUIESCED_VERDICTS, &flr, &current_session);
	if (n > 0 || flr.gpu_id != 0) {
		list_for_each_entry_safe(r, tmp, &nv_rs_retained_dma_list, link) {
			if (r->gpu_id != gpu_id ||
			    !nv_rs_dma_session_in_batch(r->session_id, current_session, &flr,
							nv_rs_reclaim_quiesced_sessions, n))
				continue;
			list_del(&r->link);
			list_add_tail(&r->link, &batch_dma);
		}
		list_for_each_entry_safe(p, ptmp, &nv_rs_retained_sysmem_list, link) {
			if (p->gpu_id != gpu_id ||
			    !nv_rs_dma_session_in_batch(p->session_id, current_session, &flr,
							nv_rs_reclaim_quiesced_sessions, n))
				continue;
			list_del(&p->link);
			list_add_tail(&p->link, &batch_sys);
		}
	}
	list_for_each_entry_safe(r, tmp, &nv_rs_retained_dma_list, link) {
		if (r->gpu_id != gpu_id || !nv_rs_dma_session_is_current(r->session_id, current_session))
			continue;
		list_del(&r->link);
		list_add_tail(&r->link, &todo);
	}
	list_for_each_entry_safe(p, ptmp, &nv_rs_retained_sysmem_list, link) {
		if (p->gpu_id != gpu_id || !nv_rs_dma_session_is_current(p->session_id, current_session))
			continue;
		list_del(&p->link);
		list_add_tail(&p->link, &todo_sys);
	}
	mutex_unlock(&nv_rs_retained_dma_lock);

	list_for_each_entry_safe(r, tmp, &batch_dma, link) {
		list_del(&r->link);
		pr_info("nvidia_rs: released the parked buffer of client 0x%x, its GPU session was confirmed stopped\n",
			r->h_client);
		nv_rs_modeset_dma_free(&r->buf);
		kfree(r);
		released++;
	}
	list_for_each_entry_safe(p, ptmp, &batch_sys, link) {
		list_del(&p->link);
		pr_info("nvidia_rs: released the parked scanout backing of client 0x%x, its GPU session was confirmed stopped\n",
			p->h_client);
		nv_rs_sysmem_park_release(p, true);
		released++;
	}

	/* One free covers the whole client, so the retry runs client by client: each pass takes
	 * one distinct handle out of `todo`, sends it to the firmware once and settles every buffer
	 * parked for it.  A client whose free is refused goes back on the parked list, but this
	 * pass has already moved on to the next handle, so a client that keeps failing cannot keep
	 * another one from being retried. */
	while (!list_empty(&todo) || !list_empty(&todo_sys)) {
		struct nv_rs_rm_free_cmd cmd;
		u32 h_client;
		bool freed;

		/* A client can have parked backings and no parked buffer, so either list names it. */
		if (!list_empty(&todo))
			h_client = list_first_entry(&todo, struct nv_rs_retained_dma, link)->h_client;
		else
			h_client = list_first_entry(&todo_sys, struct nv_rs_modeset_sysmem_park,
						    link)->h_client;
		memset(&cmd, 0, sizeof(cmd));
		cmd.op = NV_RS_RM_OP_FREE;
		cmd.h_root = h_client;
		cmd.h_old = h_client;
		/* The kernel RM op leaves the word untouched when the node is not
		 * usable, so only a status the free itself wrote may confirm it.
		 * OBJECT_NOT_FOUND means the client is already gone, which is the
		 * same retirement the session list accepts. */
		cmd.status = 0xffffU;
		nv_rs_modeset_op(NULL, &cmd);
		freed = cmd.status == 0U || cmd.status == 0x57U;
		if (!freed)
			pr_warn("nvidia_rs: retained client 0x%x free rc=0x%x, buffer stays parked\n",
				h_client, cmd.status);

		list_for_each_entry_safe(r, tmp, &todo, link) {
			if (r->h_client != h_client)
				continue;
			list_del(&r->link);
			if (!freed) {
				mutex_lock(&nv_rs_retained_dma_lock);
				list_add_tail(&r->link, &nv_rs_retained_dma_list);
				mutex_unlock(&nv_rs_retained_dma_lock);
				continue;
			}
			pr_info("nvidia_rs: released the parked buffer of client 0x%x\n", h_client);
			nv_rs_modeset_dma_free(&r->buf);
			kfree(r);
			released++;
		}
		list_for_each_entry_safe(p, ptmp, &todo_sys, link) {
			if (p->h_client != h_client)
				continue;
			list_del(&p->link);
			if (!freed) {
				mutex_lock(&nv_rs_retained_dma_lock);
				list_add_tail(&p->link, &nv_rs_retained_sysmem_list);
				mutex_unlock(&nv_rs_retained_dma_lock);
				continue;
			}
			pr_info("nvidia_rs: released the parked scanout backing of client 0x%x\n", h_client);
			nv_rs_sysmem_park_release(p, true);
			released++;
		}
	}

	return released;
}

/* A free confirmed elsewhere settles the parked buffers of that client too.  Local retirement can
 * free the root itself, and a client whose handle is already gone answers the reclaimer with
 * OBJECT_NOT_FOUND; a second free would then only fail again and leave the buffers parked forever,
 * holding their slots against the per-GPU budget.  The caller has already established that the client
 * no longer exists, so the buffers are released here without touching the firmware. */
void nv_rs_modeset_dma_release_client(u32 gpu_id, u64 session_id, u32 h_client)
{
	LIST_HEAD(todo);
	LIST_HEAD(todo_sys);
	struct nv_rs_retained_dma *r, *tmp;
	struct nv_rs_modeset_sysmem_park *p, *ptmp;
	unsigned int released = 0;

	if (h_client == 0U)
		return;
	mutex_lock(&nv_rs_retained_dma_lock);
	list_for_each_entry_safe(r, tmp, &nv_rs_retained_dma_list, link) {
		if (r->gpu_id != gpu_id || r->h_client != h_client ||
		    r->session_id != session_id)
			continue;
		if (!nv_rs_dma_gpu_session_current_or_quiesced(gpu_id, r->session_id))
			continue;
		list_del(&r->link);
		list_add_tail(&r->link, &todo);
	}
	list_for_each_entry_safe(p, ptmp, &nv_rs_retained_sysmem_list, link) {
		if (p->gpu_id != gpu_id || p->h_client != h_client ||
		    p->session_id != session_id)
			continue;
		if (!nv_rs_dma_gpu_session_current_or_quiesced(gpu_id, p->session_id))
			continue;
		list_del(&p->link);
		list_add_tail(&p->link, &todo_sys);
	}
	mutex_unlock(&nv_rs_retained_dma_lock);

	list_for_each_entry_safe(r, tmp, &todo, link) {
		list_del(&r->link);
		nv_rs_modeset_dma_free(&r->buf);
		kfree(r);
		released++;
	}
	list_for_each_entry_safe(p, ptmp, &todo_sys, link) {
		list_del(&p->link);
		nv_rs_sysmem_park_release(p, true);
		released++;
	}
	if (released)
		pr_info("nvidia_rs: released %u parked buffer(s) of client 0x%x after a confirmed free\n",
			released, h_client);
}

void nv_rs_modeset_dma_drain(void)
{
	LIST_HEAD(todo);
	LIST_HEAD(todo_sys);
	struct nv_rs_retained_dma *r, *tmp;
	struct nv_rs_modeset_sysmem_park *p, *ptmp;
	unsigned int drained = 0, kept = 0, i;

	mutex_lock(&nv_rs_retained_dma_lock);
	list_splice_init(&nv_rs_retained_dma_list, &todo);
	list_splice_init(&nv_rs_retained_sysmem_list, &todo_sys);
	mutex_unlock(&nv_rs_retained_dma_lock);

	list_for_each_entry_safe(r, tmp, &todo, link) {
		list_del(&r->link);
		/* A parked buffer is released only when the teardown of its GPU recorded that the
		 * firmware was confirmed stopped.  Anything else -- a GPU recorded as still able to
		 * write, a GPU nobody recorded, a verdict that could not be stored -- leaves it
		 * allocated: returning it to the allocator would hand that memory to whoever allocates
		 * next while the device may still reach it through the ctxdma that binds it, and an
		 * unrecoverable leak is the smaller fault.  The module is leaving, so nothing can
		 * retry them. */
		if (!nv_rs_dma_gpu_session_quiesced(r->gpu_id, r->session_id)) {
			kept++;
			continue;
		}
		pr_warn("nvidia_rs: releasing the parked buffer of client 0x%x, the GPU is gone\n",
			r->h_client);
		nv_rs_modeset_dma_free(&r->buf);
		kfree(r);
		drained++;
	}
	/* The same verdict settles the parked scanout backings. */
	list_for_each_entry_safe(p, ptmp, &todo_sys, link) {
		list_del(&p->link);
		if (!nv_rs_dma_gpu_session_quiesced(p->gpu_id, p->session_id)) {
			kept++;
			continue;
		}
		pr_warn("nvidia_rs: releasing the parked scanout backing of client 0x%x, the GPU is gone\n",
			p->h_client);
		nv_rs_sysmem_park_release(p, false);
		drained++;
	}
	if (kept)
		pr_err("nvidia_rs: leaving %u parked buffer(s) and backing(s) allocated, their GPU teardown never confirmed the firmware stopped\n",
		       kept);
	if (drained)
		pr_warn("nvidia_rs: drained %u parked buffer(s) and backing(s), the GPU is gone\n", drained);
	for (i = 0; i < NV_RS_MODESET_QUIESCED_GPUS; i++) {
		struct pci_dev *old_pdev;
		mutex_lock(&nv_rs_dma_gpu_lock);
		old_pdev = nv_rs_dma_active[i].pdev;
		nv_rs_dma_active[i] = (struct nv_rs_dma_gpu_active_session){0};
		mutex_unlock(&nv_rs_dma_gpu_lock);
		if (old_pdev) pci_dev_put(old_pdev);
	}
}

struct nv_rs_hda_wake_ctx {
	struct device **devs;
	unsigned int max_devs;
	unsigned int count;
};

/* stock divergence SD-5247: HDA codec dynamic-power wake gated behind -DNV_RS_GPL_PM_RUNTIME=1. */
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME)
static int nv_rs_wake_hda_child(struct device *child, void *data)
{
	struct nv_rs_hda_wake_ctx *ctx = data;

	if (!child->bus || !child->bus->name ||
	    strcmp(child->bus->name, "hdaudio") != 0)
		return 0;
	if (ctx->count >= ctx->max_devs)
		return 1;
	get_device(child);
	if (pm_runtime_resume_and_get(child) == 0)
		ctx->devs[ctx->count++] = child;
	else
		put_device(child);
	return 0;
}

unsigned int nv_rs_modeset_audio_dynamic_power_get(struct pci_dev *hda_pdev,
						   struct device **devs,
						   unsigned int max_devs)
{
	struct nv_rs_hda_wake_ctx ctx = {
		.devs = devs,
		.max_devs = max_devs,
		.count = 0U,
	};
	bool hda_ready = false;

	if (!hda_pdev || !devs || max_devs == 0U)
		return 0U;
	if ((hda_pdev->class >> 8) != PCI_CLASS_MULTIMEDIA_HD_AUDIO)
		return 0U;

	device_lock(&hda_pdev->dev);
	if (hda_pdev->dev.driver && hda_pdev->dev.driver->name &&
	    strcmp(hda_pdev->dev.driver->name, "snd_hda_intel") == 0) {
#ifdef CONFIG_PM_SLEEP
		if (!hda_pdev->dev.power.is_suspended)
			hda_ready = true;
#else
		hda_ready = true;
#endif
	}
	device_unlock(&hda_pdev->dev);

	if (hda_ready)
		(void)device_for_each_child(&hda_pdev->dev, &ctx,
					    nv_rs_wake_hda_child);

	return ctx.count;
}

void nv_rs_modeset_audio_dynamic_power_put(struct device **devs,
					   unsigned int count)
{
	unsigned int i;

	if (!devs)
		return;
	for (i = 0U; i < count; i++) {
		if (devs[i] != NULL) {
			pm_runtime_put_autosuspend(devs[i]);
			put_device(devs[i]);
			devs[i] = NULL;
		}
	}
}
#else
/* Non-GPL module builds omit HDA child runtime-PM waking because pm_runtime_* and
 * device_for_each_child are EXPORT_SYMBOL_GPL. Build with -DNV_RS_GPL_PM_RUNTIME=1
 * to restore immediate codec wake before ELD updates. */
unsigned int nv_rs_modeset_audio_dynamic_power_get(struct pci_dev *hda_pdev,
						   struct device **devs,
						   unsigned int max_devs)
{
	(void)hda_pdev;
	(void)devs;
	(void)max_devs;
	return 0U;
}

void nv_rs_modeset_audio_dynamic_power_put(struct device **devs,
					   unsigned int count)
{
	(void)devs;
	(void)count;
}
#endif

EXPORT_SYMBOL(nv_rs_modeset_audio_dynamic_power_get);
EXPORT_SYMBOL(nv_rs_modeset_audio_dynamic_power_put);

EXPORT_SYMBOL(nv_rs_modeset_dma_park);
EXPORT_SYMBOL(nv_rs_modeset_dma_reclaim);
EXPORT_SYMBOL(nv_rs_modeset_dma_release_client);
EXPORT_SYMBOL(nv_rs_modeset_sysmem_park);

EXPORT_SYMBOL(nv_rs_modeset_gpu_quarantined);
EXPORT_SYMBOL(nv_rs_modeset_get_rm_ops);
EXPORT_SYMBOL(nv_rs_modeset_get_rm_ops_form);
EXPORT_SYMBOL(nv_rs_modeset_alloc_stack);
EXPORT_SYMBOL(nv_rs_modeset_free_stack);
EXPORT_SYMBOL(nv_rs_modeset_enumerate_gpus);
EXPORT_SYMBOL(nv_rs_modeset_open_gpu);
EXPORT_SYMBOL(nv_rs_modeset_close_gpu);
EXPORT_SYMBOL(nv_rs_modeset_open_gpu_reset_aware);
EXPORT_SYMBOL(nv_rs_modeset_close_gpu_reset_aware);
EXPORT_SYMBOL(nv_rs_modeset_interface);
EXPORT_SYMBOL(nv_rs_modeset_op);
EXPORT_SYMBOL(nv_rs_modeset_set_callbacks);
EXPORT_SYMBOL(nv_rs_modeset_query_gpu_caps);
EXPORT_SYMBOL(nv_rs_modeset_query_bound_gpu_caps);
EXPORT_SYMBOL(nv_rs_modeset_register_irq_callback);
EXPORT_SYMBOL(nv_rs_modeset_unregister_irq_callback);
EXPORT_SYMBOL(nv_rs_modeset_rearm_vblank_intr);
EXPORT_SYMBOL(nv_rs_modeset_dispatch_irq);
EXPORT_SYMBOL(nv_rs_modeset_vram_alloc);
EXPORT_SYMBOL(nv_rs_modeset_vram_free);
EXPORT_SYMBOL(nv_rs_modeset_vram_bar1_info);
EXPORT_SYMBOL(nv_rs_modeset_bar1_map);
EXPORT_SYMBOL(nv_rs_modeset_bar1_unmap);
EXPORT_SYMBOL(nv_rs_modeset_query_rm_mem);
EXPORT_SYMBOL(nv_rs_modeset_import_rm_file);
EXPORT_SYMBOL(nv_rs_modeset_acquire_rm_sysmem_pages_v2);
EXPORT_SYMBOL(nv_rs_modeset_read_semsurf);
EXPORT_SYMBOL(nv_rs_modeset_dma_alloc);
EXPORT_SYMBOL(nv_rs_modeset_dma_free);
EXPORT_SYMBOL(nv_rs_modeset_gsp_register_mem);
EXPORT_SYMBOL(nv_rs_modeset_gsp_alloc_ctxdma);
EXPORT_SYMBOL(nv_rs_modeset_gsp_bind_ctxdma);
EXPORT_SYMBOL(nv_rs_modeset_gsp_detach_pushbuf);
EXPORT_SYMBOL(nv_rs_modeset_plan_dp_dsc);
EXPORT_SYMBOL(nv_rs_modeset_calc_dp_sst_watermark);
EXPORT_SYMBOL(nv_rs_nvkms_param_size_580);
EXPORT_SYMBOL(nv_rs_nvkms_param_size);
EXPORT_SYMBOL(nv_rs_nvkms_cmd_from_615);
EXPORT_SYMBOL(nv_rs_nvkms_cmd_size_since_615);
EXPORT_SYMBOL(nv_rs_nvkms_dpy_attr_from_615);
EXPORT_SYMBOL(nv_rs_nvkms_validate_alloc_device);
EXPORT_SYMBOL(nv_rs_nvkms_validate_event_interest);
EXPORT_SYMBOL(nv_rs_nvkms_validate_alloc_swap_group);
EXPORT_SYMBOL(nv_rs_nvkms_validate_free_device);
EXPORT_SYMBOL(nv_rs_nvkms_validate_query_disp);
EXPORT_SYMBOL(nv_rs_nvkms_validate_query_framelock);
EXPORT_SYMBOL(nv_rs_nvkms_validate_get_next_event);
EXPORT_SYMBOL(nv_rs_nvkms_validate_free_swap_group);
EXPORT_SYMBOL(nv_rs_nvkms_ownership_grab);
EXPORT_SYMBOL(nv_rs_nvkms_ownership_release);
EXPORT_SYMBOL(nv_rs_nvkms_ownership_is_owner);
EXPORT_SYMBOL(nv_rs_nvkms_ownership_release_device);
EXPORT_SYMBOL(nv_rs_nvkms_ownership_release_file);
EXPORT_SYMBOL(nv_rs_nvkms_surface_register);
EXPORT_SYMBOL(nv_rs_nvkms_surface_unregister);
EXPORT_SYMBOL(nv_rs_nvkms_surface_grant);
EXPORT_SYMBOL(nv_rs_nvkms_surface_grant_rm_device);
EXPORT_SYMBOL(nv_rs_nvkms_surface_acquire);
EXPORT_SYMBOL(nv_rs_nvkms_surface_release);
EXPORT_SYMBOL(nv_rs_nvkms_surface_release_device);
EXPORT_SYMBOL(nv_rs_nvkms_surface_release_file);
EXPORT_SYMBOL(nv_rs_nvkms_surface_pop_reaped_backing);
EXPORT_SYMBOL(nv_rs_nvkms_validate_fbcon_disabled_userspace);
EXPORT_SYMBOL(nv_rs_nvkms_validate_set_cursor_image);
EXPORT_SYMBOL(nv_rs_nvkms_validate_move_cursor);
EXPORT_SYMBOL(nv_rs_nvkms_validate_set_lut);
EXPORT_SYMBOL(nv_rs_nvkms_validate_check_lut_notifier);
EXPORT_SYMBOL(nv_rs_nvkms_validate_idle_base_channel);
EXPORT_SYMBOL(nv_rs_nvkms_validate_declare_dynamic_dpy_interest);
EXPORT_SYMBOL(nv_rs_nvkms_validate_grant_permissions);
EXPORT_SYMBOL(nv_rs_nvkms_validate_acquire_permissions);
EXPORT_SYMBOL(nv_rs_nvkms_validate_revoke_permissions);
EXPORT_SYMBOL(nv_rs_nvkms_validate_query_dpy_crc32);
EXPORT_SYMBOL(nv_rs_nvkms_validate_join_swap_group);
EXPORT_SYMBOL(nv_rs_nvkms_validate_leave_swap_group);
EXPORT_SYMBOL(nv_rs_nvkms_validate_set_swap_group_clip_list);
EXPORT_SYMBOL(nv_rs_nvkms_validate_enable_vblank_sync_object);
EXPORT_SYMBOL(nv_rs_nvkms_validate_disable_vblank_sync_object);
EXPORT_SYMBOL(nv_rs_nvkms_validate_notify_vblank);
EXPORT_SYMBOL(nv_rs_nvkms_validate_query_connector_static_data);
EXPORT_SYMBOL(nv_rs_nvkms_validate_query_connector_dynamic_data);
EXPORT_SYMBOL(nv_rs_nvkms_validate_query_dpy_static_data);
EXPORT_SYMBOL(nv_rs_nvkms_validate_query_dpy_dynamic_data);
EXPORT_SYMBOL(nv_rs_nvkms_validate_mode_index);
EXPORT_SYMBOL(nv_rs_nvkms_validate_mode);
EXPORT_SYMBOL(nv_rs_nvkms_validate_set_mode);
EXPORT_SYMBOL(nv_rs_nvkms_validate_flip);
EXPORT_SYMBOL(nv_rs_nvkms_validate_set_dpy_attribute);
EXPORT_SYMBOL(nv_rs_nvkms_validate_get_dpy_attribute);
EXPORT_SYMBOL(nv_rs_nvkms_validate_get_dpy_attribute_valid_values);
EXPORT_SYMBOL(nv_rs_nvkms_validate_set_disp_attribute);
EXPORT_SYMBOL(nv_rs_nvkms_validate_get_disp_attribute);
EXPORT_SYMBOL(nv_rs_nvkms_validate_get_disp_attribute_valid_values);
EXPORT_SYMBOL(nv_rs_nvkms_validate_set_framelock_attribute);
EXPORT_SYMBOL(nv_rs_nvkms_validate_get_framelock_attribute);
EXPORT_SYMBOL(nv_rs_nvkms_validate_get_framelock_attr_valid_values);
EXPORT_SYMBOL(nv_rs_nvkms_validate_clear_unicast_event);
EXPORT_SYMBOL(nv_rs_nvkms_validate_get_3dvision_dongle_param_bytes);
EXPORT_SYMBOL(nv_rs_nvkms_validate_set_3dvision_aegis_params);
EXPORT_SYMBOL(nv_rs_nvkms_validate_set_layer_position);
EXPORT_SYMBOL(nv_rs_nvkms_validate_register_deferred_request_fifo);
EXPORT_SYMBOL(nv_rs_nvkms_validate_unregister_deferred_request_fifo);
EXPORT_SYMBOL(nv_rs_nvkms_validate_grant_swap_group);
EXPORT_SYMBOL(nv_rs_nvkms_validate_acquire_swap_group);
EXPORT_SYMBOL(nv_rs_nvkms_validate_release_swap_group);
EXPORT_SYMBOL(nv_rs_nvkms_validate_switch_mux);
EXPORT_SYMBOL(nv_rs_nvkms_validate_get_mux_state);
EXPORT_SYMBOL(nv_rs_nvkms_validate_vblank_sem_control);
EXPORT_SYMBOL(nv_rs_nvkms_vblank_sem_offset_ok);
EXPORT_SYMBOL(nv_rs_nvkms_vblank_sem_action);
EXPORT_SYMBOL(nv_rs_nvkms_validate_vrr_semaphore_request);
EXPORT_SYMBOL(nv_rs_nvkms_mode_from_edid);
EXPORT_SYMBOL(nv_rs_nvkms_output_bpc);
EXPORT_SYMBOL(nv_rs_nvkms_mode_validate);
EXPORT_SYMBOL(nv_rs_nvkms_edid_name);
EXPORT_SYMBOL(nv_rs_nvkms_edid_sync_limits);
EXPORT_SYMBOL(nv_rs_nvkms_surface_exists);
EXPORT_SYMBOL(nv_rs_nvkms_surface_backing);
EXPORT_SYMBOL(nv_rs_nvkms_event_interest_ok);
EXPORT_SYMBOL(nv_rs_nvkms_perm_grant);
EXPORT_SYMBOL(nv_rs_nvkms_perm_grant_rm_dev);
EXPORT_SYMBOL(nv_rs_nvkms_perm_acquire);
EXPORT_SYMBOL(nv_rs_nvkms_perm_commit);
EXPORT_SYMBOL(nv_rs_nvkms_perm_rollback);
EXPORT_SYMBOL(nv_rs_nvkms_perm_revoke_expl);
EXPORT_SYMBOL(nv_rs_nvkms_perm_revoke);
EXPORT_SYMBOL(nv_rs_nvkms_perm_has);
EXPORT_SYMBOL(nv_rs_nvkms_perm_has_head);
EXPORT_SYMBOL(nv_rs_nvkms_fifo_register);
EXPORT_SYMBOL(nv_rs_nvkms_fifo_unregister);
EXPORT_SYMBOL(nv_rs_nvkms_sg_alloc);
EXPORT_SYMBOL(nv_rs_nvkms_sg_free);
EXPORT_SYMBOL(nv_rs_nvkms_sg_grant);
EXPORT_SYMBOL(nv_rs_nvkms_sg_grant_rm_dev);
EXPORT_SYMBOL(nv_rs_nvkms_sg_acquire);
EXPORT_SYMBOL(nv_rs_nvkms_sg_commit);
EXPORT_SYMBOL(nv_rs_nvkms_sg_rollback);
EXPORT_SYMBOL(nv_rs_nvkms_sg_release);
EXPORT_SYMBOL(nv_rs_nvkms_sg_join);
EXPORT_SYMBOL(nv_rs_nvkms_sg_leave);
EXPORT_SYMBOL(nv_rs_nvkms_sg_set_clip);
EXPORT_SYMBOL(nv_rs_nvkms_dpy_attr_set);
EXPORT_SYMBOL(nv_rs_nvkms_dpy_attr_get);
EXPORT_SYMBOL(nv_rs_nvkms_dpy_attr_valid);
EXPORT_SYMBOL(nv_rs_nvkms_disp_attr_set);
EXPORT_SYMBOL(nv_rs_nvkms_disp_attr_get);
EXPORT_SYMBOL(nv_rs_nvkms_disp_attr_valid);
EXPORT_SYMBOL(nv_rs_nvkms_vblank_sync_en);
EXPORT_SYMBOL(nv_rs_nvkms_vblank_sync_dis);
EXPORT_SYMBOL(nv_rs_nvkms_mux_switch);
EXPORT_SYMBOL(nv_rs_nvkms_mux_get);
EXPORT_SYMBOL(nv_rs_nvkms_decode_crc32_notifier);
EXPORT_SYMBOL(nv_rs_nvkms_state_rel_dev);
EXPORT_SYMBOL(nv_rs_nvkms_state_rel_file);
EXPORT_SYMBOL(nv_rs_drm_validate_gem_alloc_nvkms);
EXPORT_SYMBOL(nv_rs_drm_validate_gem_import_userspace);
EXPORT_SYMBOL(nv_rs_drm_validate_semsurf_fence_ctx_create);
EXPORT_SYMBOL(nv_rs_drm_validate_semsurf_fence_create);
EXPORT_SYMBOL(nv_rs_drm_validate_semsurf_fence_wait);
EXPORT_SYMBOL(nv_rs_drm_validate_semsurf_fence_attach);
EXPORT_SYMBOL(nv_rs_drm_validate_gem_import_nvkms);
EXPORT_SYMBOL(nv_rs_drm_validate_gem_export_nvkms);
EXPORT_SYMBOL(nv_rs_drm_validate_gem_export_dmabuf);
EXPORT_SYMBOL(nv_rs_drm_validate_prime_fence_ctx_create);
EXPORT_SYMBOL(nv_rs_drm_validate_gem_prime_fence_attach);
EXPORT_SYMBOL(nv_rs_drm_validate_semsurf_export_to_syncobj_point);
EXPORT_SYMBOL(nv_rs_drm_validate_syncobj_get_syncfd);
EXPORT_SYMBOL(nv_rs_modeset_save_disp_instmem);
EXPORT_SYMBOL(nv_rs_modeset_get_disp_instmem);
