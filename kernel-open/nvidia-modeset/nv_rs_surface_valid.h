/* SPDX-License-Identifier: MIT */
/*
 * Pure NVDisplay / EVO2 scanout surface validation and modifier decoding rules
 * shared between nvidia_rs_modeset.ko, nvidia_rs_drm.ko, and host-C unit tests.
 *
 * Stock 580.178.04 provenance (open-gpu-kernel-modules-580.178.04):
 * - nvkms-hal.c:125-166 (ENTRY_EVO / ENTRY_NVD): maxPitchValue = 0x1fff (13 bits),
 *   maxWidthInBytes = 0x1fff * 64 = 0x7ffc0, maxWidthInPixels = maxHeight = 0x7fff
 *   on Volta NVC37E vs 0xffff on EVO2 and Turing+ NVC57E..NVCC7E.
 * - nvkms-evo1.c:455-474 (nvEvoGetHeadSetStoragePitchValue) + nvkms-surface.c:1254-1265
 *   + nvkms-hw-flip.c:1443-1463 (ValidateSurfaceSize): pitch-linear layer rows require
 *   256-byte alignment (max aligned 0x7ff00); block-linear rows require 64-byte GOB
 *   alignment (max 0x7ffc0 = 8191 * 64).
 * - nvkms-types.h:108 + nvkms-surface.c:211-305 (ValidatePlaneProperties): 1 KiB
 *   offset alignment (NV_SURFACE_OFFSET_ALIGNMENT_SHIFT = 10), nonzero ISO dimensions,
 *   and full pitched plane extent (height * effective_pitch) within backing object size.
 * - nvidia-drm-fb.c:197-232: 32x32 pitch=128 -> 256 cursor normalization.
 * - nvkms-kapi.c:2231-2322 (GetSurfaceParams): explicit vs implicit block-linear
 *   resolution preserving imported log2GobsPerBlock.y and pitchInBlocks.
 */
#ifndef _NV_RS_SURFACE_VALID_H_
#define _NV_RS_SURFACE_VALID_H_

#define NV_RS_SURFACE_OFFSET_ALIGN_MASK   0x3ffU
#define NV_RS_SURFACE_BL_PITCH_ALIGN_MASK 0x3fU
#define NV_RS_SURFACE_LINEAR_PITCH_MASK   0xffU
#define NV_RS_SURFACE_MAX_PITCH_BLOCKS    0x1fffU
#define NV_RS_SURFACE_MAX_BL_PITCH_BYTES  (NV_RS_SURFACE_MAX_PITCH_BLOCKS << 6)
#define NV_RS_SURFACE_MAX_LIN_PITCH_BYTES \
	(NV_RS_SURFACE_MAX_BL_PITCH_BYTES & ~NV_RS_SURFACE_LINEAR_PITCH_MASK)
#define NV_RS_SURFACE_MAX_LOG2_GOBS_Y     5U

#define NV_RS_DRM_MOD_LINEAR              0ULL
#define NV_RS_DRM_MOD_INVALID             0x00ffffffffffffffULL

#define NV_RS_SURFACE_LAYOUT_BLOCK_LINEAR 0U
#define NV_RS_SURFACE_LAYOUT_PITCH        1U

struct nv_rs_surface_backing_meta {
	bool present;
	u8   block_linear;
	u8   has_surface_params;
	u32  surface_layout;
	u32  log2_gobs_per_block_y;
	u32  pitch_in_blocks;
};

struct nv_rs_surface_resolved {
	bool is_block_linear;
	bool explicit_modifier;
	u8   log2_gobs_y;
	u32  pitch_bytes;
	u32  hw_pitch_units;
};

/* Snapshot immutable surface-layout metadata from a live KMS memory object.
 * Callers in nvidia_rs_drm must hold an nv_rs_kms_enter() SRCU section while
 * dereferencing mem. */
static inline void nv_rs_surface_fill_backing_meta(
	const struct nv_rs_kms_memory *mem,
	struct nv_rs_surface_backing_meta *meta)
{
	if (!meta)
		return;
	if (!mem) {
		meta->present = false;
		meta->block_linear = 0U;
		meta->has_surface_params = 0U;
		meta->surface_layout = 0U;
		meta->log2_gobs_per_block_y = 0U;
		meta->pitch_in_blocks = 0U;
		return;
	}
	meta->present = true;
	meta->block_linear = mem->block_linear;
	meta->has_surface_params = mem->has_surface_params;
	meta->surface_layout = mem->surface_layout;
	meta->log2_gobs_per_block_y = mem->log2_gobs_per_block_y;
	meta->pitch_in_blocks = mem->pitch_in_blocks;
}

/* Per-class maxWidthInPixels / maxHeight (stock nvkms-hal.c ENTRY_EVO / ENTRY_NVD). */
static inline u32 nv_rs_surface_max_dim(u32 window_channel_class)
{
	return (window_channel_class == 0xc37eU) ? 0x7fffU : 0xffffU;
}

/* Exact DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D(c, s, g, k, h) encoding (drm_fourcc.h). */
static inline u64 nv_rs_surface_encode_bl_mod(u8 c, u8 s, u8 g, u8 k, u8 h)
{
	return (0x03ULL << 56) | 0x10ULL |
	       ((u64)(h & 0xfU)) |
	       (((u64)k & 0xffULL) << 12) |
	       (((u64)(g & 0x3U)) << 20) |
	       (((u64)(s & 0x1U)) << 22) |
	       (((u64)(c & 0x7U)) << 23) |
	       (((u64)(s & 0x6U)) << 25);
}

/* Stock 580 nvidia-drm-fb.c:229-232: DRM_IOCTL_MODE_CURSOR synthesizes pitch=128
 * for a 32x32 cursor whose dumb allocation uses 256-byte rows (8192 bytes). */
static inline u32 nv_rs_surface_normalize_cursor_pitch(u32 width, u32 height, u32 pitch)
{
	if (width == 32U && height == 32U && pitch == 128U)
		return 256U;
	return pitch;
}

static inline bool nv_rs_surface_offset_aligned(u64 offset)
{
	return (offset & (u64)NV_RS_SURFACE_OFFSET_ALIGN_MASK) == 0ULL;
}

/* Full pitched plane extent check (stock nvkms-surface.c:285-296 ValidatePlaneProperties):
 * plane_bytes = (u64)height * (u64)pitch_bytes must fit in obj_size at offset without wrap. */
static inline bool nv_rs_surface_extent_fits(u32 height, u32 pitch_bytes,
					     u64 offset, u64 obj_size)
{
	u64 plane_bytes;

	if (height == 0U || pitch_bytes == 0U || obj_size == 0ULL)
		return false;
	plane_bytes = (u64)height * (u64)pitch_bytes;
	return plane_bytes <= obj_size && offset <= obj_size - plane_bytes;
}

/* Resolve effective surface layout, block height, and byte pitch once from either an
 * explicit DRM modifier (LINEAR or exact device-advertised non-compressible NVIDIA 2D
 * block-linear encoding) or the internal implicit sentinel (NV_RS_DRM_MOD_INVALID). */
static inline bool nv_rs_surface_resolve_layout(
	u64 modifier, u32 plane_index, u32 width, u32 height, u32 caller_pitch,
	u8 dev_sector, u8 dev_gen, u8 dev_kind,
	const struct nv_rs_surface_backing_meta *meta,
	struct nv_rs_surface_resolved *out)
{
	u32 norm_pitch;

	if (!out)
		return false;
	norm_pitch = (plane_index == 0U) ?
		     nv_rs_surface_normalize_cursor_pitch(width, height, caller_pitch) :
		     caller_pitch;

	if (modifier == NV_RS_DRM_MOD_LINEAR) {
		out->explicit_modifier = true;
		goto out_linear;
	}

	if (modifier == NV_RS_DRM_MOD_INVALID) {
		out->explicit_modifier = false;
		if (meta && meta->present && meta->has_surface_params) {
			if (meta->surface_layout == NV_RS_SURFACE_LAYOUT_BLOCK_LINEAR) {
				if (meta->log2_gobs_per_block_y > NV_RS_SURFACE_MAX_LOG2_GOBS_Y ||
				    meta->pitch_in_blocks == 0U ||
				    meta->pitch_in_blocks > (0xffffffffU >> 6))
					return false;
				out->is_block_linear = true;
				out->log2_gobs_y = (u8)meta->log2_gobs_per_block_y;
				out->pitch_bytes = meta->pitch_in_blocks << 6;
				out->hw_pitch_units = meta->pitch_in_blocks;
				return true;
			}
			if (meta->surface_layout == NV_RS_SURFACE_LAYOUT_PITCH)
				goto out_linear;
			return false;
		}
		if (meta && meta->present && meta->block_linear != 0U) {
			/* Locally allocated BL memory without imported NvKmsKapiPrivSurfaceParams
			 * defaults to 16-GOB block height and caller pitch (stock divergence SD-4866b). */
			out->is_block_linear = true;
			out->log2_gobs_y = 4U;
			out->pitch_bytes = norm_pitch;
			out->hw_pitch_units = out->pitch_bytes >> 6;
			return true;
		}
		goto out_linear;
	}

	/* Explicit non-linear modifier: match exact advertised non-compressible NVIDIA BL 2D
	 * encoding (vendor, layout bit, sector, generation, page kind, c=0, reserved bits=0, h<=5). */
	{
		u8 h = (u8)(modifier & 0xfU);

		if (h > NV_RS_SURFACE_MAX_LOG2_GOBS_Y || dev_kind == 0U ||
		    modifier != nv_rs_surface_encode_bl_mod(0U, dev_sector, dev_gen, dev_kind, h))
			return false;
		out->is_block_linear = true;
		out->explicit_modifier = true;
		out->log2_gobs_y = h;
		out->pitch_bytes = norm_pitch;
		out->hw_pitch_units = out->pitch_bytes >> 6;
		return true;
	}

out_linear:
	out->is_block_linear = false;
	out->log2_gobs_y = 0U;
	out->pitch_bytes = norm_pitch;
	out->hw_pitch_units = out->pitch_bytes >> 6;
	return true;
}

/* Layer/window channel pitch validation (stock nvkms-evo1.c:455-474 + nvkms-hw-flip.c:1460):
 * - Pitch-linear: 256-byte aligned, <= 0x7ff00 (max 256B-aligned value <= 0x7ffc0).
 * - Block-linear: 64-byte GOB aligned, <= 0x7ffc0 (8191 * 64).
 * Both layouts must be non-zero and cover min_row_bytes (fb_width * bpp). */
static inline bool nv_rs_surface_pitch_valid_for_layer(bool is_block_linear,
						       u32 pitch_bytes,
						       u64 min_row_bytes)
{
	if (pitch_bytes == 0U || (u64)pitch_bytes < min_row_bytes)
		return false;
	if (is_block_linear)
		return (pitch_bytes & NV_RS_SURFACE_BL_PITCH_ALIGN_MASK) == 0U &&
		       pitch_bytes <= NV_RS_SURFACE_MAX_BL_PITCH_BYTES;
	return (pitch_bytes & NV_RS_SURFACE_LINEAR_PITCH_MASK) == 0U &&
	       pitch_bytes <= NV_RS_SURFACE_MAX_LIN_PITCH_BYTES;
}

/* Hardware cursor surface validation (stock nvkms-evo3.c:6511-6567, 6705-6709 +
 * nvkms-surface.c:1254-1265 + nvkms-evo1.c:455-474):
 * - Must be pitch-linear (block-linear cursors are always rejected).
 * - Nonzero 256-byte multiple covering min_row_bytes with (pitch >> 8) <= 0x1fff. */
static inline bool nv_rs_surface_pitch_valid_for_cursor(bool is_block_linear,
							u32 pitch_bytes,
							u64 min_row_bytes)
{
	if (is_block_linear || pitch_bytes == 0U || (u64)pitch_bytes < min_row_bytes)
		return false;
	return (pitch_bytes & NV_RS_SURFACE_LINEAR_PITCH_MASK) == 0U &&
	       (pitch_bytes >> 8) <= NV_RS_SURFACE_MAX_PITCH_BLOCKS;
}

#endif /* _NV_RS_SURFACE_VALID_H_ */
