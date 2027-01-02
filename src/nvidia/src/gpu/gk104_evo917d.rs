//! Kepler GK104 EVO v2.1 (`NV917D`, `0x917d`) Core channel pushbuffer encoders.
//!
//! Offline clean-room `#![no_std]` module — nothing calls it yet, and Kepler
//! runtime admission remains fail-closed (`-EOPNOTSUPP`).
//!
//! Reuses [`super::display::nvdisp_pushbuf::PushBuf`], [`super::evo_pushbuf::methods`],
//! and [`super::evo_pushbuf::EvoCoreSurface`] so shared EVO framing and method
//! offsets are defined once. Adds the GK104 `NV917D` progressive modeset sequence
//! (including LUT passthrough, usage bounds, ProCamp, and scaler defaults), fast
//! primary-surface flip, and head/SOR detach.

use nv_rs_abi::NvStatus;

use super::display::nvdisp_pushbuf::{pack_sor_set_control, pack_xy15, PushBuf, PushBufError};
use super::evo_pushbuf::{
    evo_head_base, evo_sor_set_control_off, methods, push_evo_core_surface, EvoCoreSurface,
    EvoEncodeError,
};

/// `NV917D` EVO v2.1 method offsets and constants not already present in
/// [`super::evo_pushbuf::methods`] (NVIDIA `open-gpu-doc` `cl917d.h` and
/// MIT-licensed `nouveau` `dispnv50/head907d.c` / `head917d.c`).
pub mod m917d {
    pub const HEAD_SET_OVERSCAN_COLOR: u32 = 0x10;
    pub const HEAD_SET_DEFAULT_BASE_COLOR: u32 = 0x2c;
    pub const HEAD_SET_OUTPUT_LUT_LO: u32 = 0x48;
    pub const HEAD_SET_CONTEXT_DMA_LUT: u32 = 0x5c;
    pub const HEAD_SET_CONTROL_OUTPUT_SCALER: u32 = 0x94;
    pub const HEAD_SET_PROCAMP: u32 = 0x98;
    pub const HEAD_SET_VIEWPORT_POINT_IN: u32 = 0xb0;
    pub const HEAD_SET_BASE_CHANNEL_USAGE_BOUNDS: u32 = 0xd0;
    pub const HEAD_SET_OVERLAY_USAGE_BOUNDS: u32 = 0xd4;

    pub const SOR_PROTO_LVDS_CUSTOM: u32 = 0x0;
    pub const SOR_PROTO_SINGLE_TMDS_A: u32 = 0x1;
    pub const SOR_PROTO_SINGLE_TMDS_B: u32 = 0x2;
    pub const SOR_PROTO_DUAL_TMDS: u32 = 0x5;
    pub const SOR_PROTO_DP_A: u32 = 0x8;
    pub const SOR_PROTO_DP_B: u32 = 0x9;
    pub const SOR_PROTO_CUSTOM: u32 = 0xf;

    /// `HEAD_SET_CONTROL` for a progressive head; the head number goes in from
    /// bit 25 (`nouveau` `head907d_or`).
    pub const HEAD_CTRL_PROGRESSIVE: u32 = 0x31ec_6000;
    /// No base channel, so no base bounds (`head917d_base`).
    pub const HEAD_BASE_BOUNDS_NONE: u32 = 0;
    /// No overlay, 16 bpp bound (`head907d_ovly`).
    pub const HEAD_OVERLAY_BOUNDS_NONE: u32 = 0x0000_0100;
    /// `NV917D_HEAD_SET_PIXEL_CLOCK_CONFIGURATION_MODE_CLK_CUSTOM` (`2 << 20`).
    pub const HEAD_PCLK_CFG_CUSTOM: u32 = 2 << 20;
    /// `HEAD_SET_CONTROL_OUTPUT_RESOURCE`: `BPP_24_444` (`5 << 6`), no CRC.
    pub const HEAD_CTRL_OR_24BPP_RGB: u32 = 5 << 6;
    /// RGB, saturation 1.0, hue unchanged (`nouveau` connector defaults).
    pub const HEAD_PROCAMP_NEUTRAL: u32 = 0x400 << 8;
}

/// Dwords emitted by [`encode_evo917d_modeset`] (30 single-dword methods).
pub const MODESET_DWORDS: usize = 60;
/// Dwords emitted by [`encode_evo917d_flip`] (6 single-dword methods).
pub const FLIP_DWORDS: usize = 12;
/// Dwords emitted by [`encode_evo917d_detach`] (3 single-dword methods).
pub const DETACH_DWORDS: usize = 6;

/// Mode + linear framebuffer parameters for a GK104 EVO v2.1 (`0x917d`) head commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Evo917dHeadConfig {
    pub head: u32,
    pub sor: u32,
    pub sor_protocol: u32,
    pub pixel_clock_khz: u32,
    pub hdisplay: u16,
    pub hsync_start: u16,
    pub hsync_end: u16,
    pub htotal: u16,
    pub vdisplay: u16,
    pub vsync_start: u16,
    pub vsync_end: u16,
    pub vtotal: u16,
    pub nhsync: bool,
    pub nvsync: bool,
    /// DISP RAMHT context DMA handle for VRAM scanout.
    pub ctx_dma_iso: u32,
    /// Framebuffer byte offset within `ctx_dma_iso` (256-byte aligned, `< 1 << 40`).
    pub fb_vram_offset: u64,
    /// Framebuffer stride in bytes (256-byte aligned, `>= fb_width * 4`, `(pitch >> 8) <= 0x1fff`).
    pub fb_pitch_bytes: u32,
    pub fb_width: u16,
    pub fb_height: u16,
}

const VRAM_40BIT_LIMIT: u64 = 1u64 << 40;

const fn validate_surface(surf: &EvoCoreSurface) -> Result<(), NvStatus> {
    if surf.ctx_dma_iso == 0
        || surf.width == 0
        || surf.height == 0
        || surf.width > 0x7fff
        || surf.height > 0x7fff
        || surf.params != methods::EVO_HEAD_PARAMS_A8R8G8B8
    {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    // Linear pitch layout only: bit 24 = 1 (PITCH), bits [20:8] = pitch >> 8 (256-byte blocks).
    const LINEAR_STORAGE_ALLOWED: u32 = (1 << 24) | (0x1fff << 8);
    if (surf.storage & (1 << 24)) == 0 || (surf.storage & !LINEAR_STORAGE_ALLOWED) != 0 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let pitch_bytes = ((surf.storage >> 8) & 0x1fff) << 8;
    if pitch_bytes == 0 || (surf.width as u32) * 4 > pitch_bytes {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    // Full framebuffer must stay within the 40-bit VRAM address space.
    let start = (surf.offset_256b as u64) << 8;
    let span = (surf.height as u64 - 1) * (pitch_bytes as u64) + (surf.width as u64) * 4;
    if start > VRAM_40BIT_LIMIT || span > VRAM_40BIT_LIMIT - start {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    Ok(())
}

/// Validates and builds a linear `A8R8G8B8` [`EvoCoreSurface`] for `NV917D`.
pub const fn encode_linear_surface(
    ctx_dma_iso: u32,
    fb_vram_offset: u64,
    fb_pitch_bytes: u32,
    fb_width: u16,
    fb_height: u16,
) -> Result<EvoCoreSurface, NvStatus> {
    if (fb_vram_offset & 0xff) != 0
        || (fb_vram_offset >> 40) != 0
        || (fb_pitch_bytes & 0xff) != 0
        || (fb_pitch_bytes >> 8) > 0x1fff
    {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    // Linear pitch layout: bit 24 = 1 (PITCH), bits [20:8] = pitch >> 8 (256-byte blocks).
    let storage = (1 << 24) | ((fb_pitch_bytes >> 8) << 8);
    let surf = EvoCoreSurface {
        ctx_dma_iso,
        offset_256b: (fb_vram_offset >> 8) as u32,
        width: fb_width,
        height: fb_height,
        storage,
        params: methods::EVO_HEAD_PARAMS_A8R8G8B8,
    };
    match validate_surface(&surf) {
        Ok(()) => Ok(surf),
        Err(e) => Err(e),
    }
}

/// Atomically encodes a complete `NV917D` Core channel progressive modeset + linear
/// `A8R8G8B8` scanout + `UPDATE` into `pb`, returning the new byte offset (`PUT`).
///
/// Validates all fields and checks pushbuffer capacity before emitting any words so
/// failures leave `pb` untouched.
pub fn encode_evo917d_modeset(
    pb: &mut PushBuf<'_>,
    cfg: &Evo917dHeadConfig,
) -> Result<u32, EvoEncodeError> {
    let head_base = evo_head_base(cfg.head).ok_or(EvoEncodeError::InvalidHead)?;
    let sor_off = evo_sor_set_control_off(cfg.sor).ok_or(EvoEncodeError::InvalidSor)?;
    if !matches!(
        cfg.sor_protocol,
        m917d::SOR_PROTO_LVDS_CUSTOM
            | m917d::SOR_PROTO_SINGLE_TMDS_A
            | m917d::SOR_PROTO_SINGLE_TMDS_B
            | m917d::SOR_PROTO_DUAL_TMDS
            | m917d::SOR_PROTO_DP_A
            | m917d::SOR_PROTO_DP_B
            | m917d::SOR_PROTO_CUSTOM
    ) {
        return Err(EvoEncodeError::InvalidSor);
    }
    let pclk_hz = cfg
        .pixel_clock_khz
        .checked_mul(1000)
        .filter(|&hz| hz > 0 && hz <= 0x7fff_ffff)
        .ok_or(EvoEncodeError::InvalidTiming)?;
    if cfg.hdisplay == 0
        || cfg.vdisplay == 0
        || cfg.hsync_start < cfg.hdisplay
        || cfg.hsync_end <= cfg.hsync_start
        || cfg.htotal < cfg.hsync_end
        || cfg.htotal > 0x7fff
        || cfg.vsync_start < cfg.vdisplay
        || cfg.vsync_end <= cfg.vsync_start
        || cfg.vtotal < cfg.vsync_end
        || cfg.vtotal > 0x7fff
        || cfg.fb_width < cfg.hdisplay
        || cfg.fb_height < cfg.vdisplay
    {
        return Err(EvoEncodeError::InvalidTiming);
    }
    let surf = encode_linear_surface(
        cfg.ctx_dma_iso,
        cfg.fb_vram_offset,
        cfg.fb_pitch_bytes,
        cfg.fb_width,
        cfg.fb_height,
    )
    .map_err(|_| EvoEncodeError::InvalidTiming)?;

    if pb.remaining_dwords() < MODESET_DWORDS {
        return Err(EvoEncodeError::PushBuf(PushBufError::Full));
    }

    let sync_w = cfg.hsync_end - cfg.hsync_start;
    let sync_h = cfg.vsync_end - cfg.vsync_start;
    let h_blank_end = cfg.htotal - cfg.hsync_start;
    let v_blank_end = cfg.vtotal - cfg.vsync_start;
    let h_blank_start = h_blank_end + cfg.hdisplay;
    let v_blank_start = v_blank_end + cfg.vdisplay;

    let ctrl_or = m917d::HEAD_CTRL_OR_24BPP_RGB
        | if cfg.nhsync { 1 << 3 } else { 0 }
        | if cfg.nvsync { 1 << 4 } else { 0 };
    let vp = pack_xy15(cfg.hdisplay, cfg.vdisplay);

    // 1. Attach SOR to head with target protocol.
    pb.push_one(
        sor_off,
        pack_sor_set_control(1u8 << cfg.head, cfg.sor_protocol),
    )?;

    // 2. Head output resource, control, LUT passthrough, usage bounds, timings, viewport.
    pb.push_one(
        head_base + methods::EVO_HEAD_SET_CONTROL_OUTPUT_RESOURCE,
        ctrl_or,
    )?;
    pb.push_one(
        head_base + methods::EVO_HEAD_SET_CONTROL,
        m917d::HEAD_CTRL_PROGRESSIVE | (cfg.head << 25),
    )?;
    pb.push_one(head_base + m917d::HEAD_SET_OVERSCAN_COLOR, 0)?;
    pb.push_one(head_base + m917d::HEAD_SET_OUTPUT_LUT_LO, 0)?;
    pb.push_one(head_base + m917d::HEAD_SET_CONTEXT_DMA_LUT, 0)?;
    pb.push_one(
        head_base + m917d::HEAD_SET_BASE_CHANNEL_USAGE_BOUNDS,
        m917d::HEAD_BASE_BOUNDS_NONE,
    )?;
    pb.push_one(
        head_base + m917d::HEAD_SET_OVERLAY_USAGE_BOUNDS,
        m917d::HEAD_OVERLAY_BOUNDS_NONE,
    )?;
    pb.push_one(
        head_base + methods::EVO_HEAD_SET_RASTER_SIZE,
        pack_xy15(cfg.htotal, cfg.vtotal),
    )?;
    pb.push_one(
        head_base + methods::EVO_HEAD_SET_RASTER_SYNC_END,
        pack_xy15(sync_w - 1, sync_h - 1),
    )?;
    pb.push_one(
        head_base + methods::EVO_HEAD_SET_RASTER_BLANK_END,
        pack_xy15(h_blank_end - 1, v_blank_end - 1),
    )?;
    pb.push_one(
        head_base + methods::EVO_HEAD_SET_RASTER_BLANK_START,
        pack_xy15(h_blank_start - 1, v_blank_start - 1),
    )?;
    pb.push_one(
        head_base + methods::EVO_HEAD_SET_RASTER_VERT_BLANK2,
        methods::EVO_VERT_BLANK2_PROGRESSIVE,
    )?;
    pb.push_one(head_base + m917d::HEAD_SET_DEFAULT_BASE_COLOR, 0)?;
    pb.push_one(head_base + methods::EVO_HEAD_SET_PIXEL_CLOCK_FREQ, pclk_hz)?;
    pb.push_one(
        head_base + methods::EVO_HEAD_SET_PIXEL_CLOCK_CFG,
        m917d::HEAD_PCLK_CFG_CUSTOM,
    )?;
    pb.push_one(
        head_base + methods::EVO_HEAD_SET_PIXEL_CLOCK_FREQ_MAX,
        pclk_hz,
    )?;
    pb.push_one(
        head_base + m917d::HEAD_SET_PROCAMP,
        m917d::HEAD_PROCAMP_NEUTRAL,
    )?;
    pb.push_one(head_base + m917d::HEAD_SET_CONTROL_OUTPUT_SCALER, 0)?;
    pb.push_one(head_base + m917d::HEAD_SET_VIEWPORT_POINT_IN, 0)?;
    pb.push_one(head_base + methods::EVO_HEAD_SET_VIEWPORT_SIZE_IN, vp)?;
    pb.push_one(head_base + methods::EVO_HEAD_SET_VIEWPORT_SIZE_OUT, vp)?;
    pb.push_one(head_base + methods::EVO_HEAD_SET_VIEWPORT_SIZE_OUT_MIN, vp)?;
    pb.push_one(head_base + methods::EVO_HEAD_SET_VIEWPORT_SIZE_OUT_MAX, vp)?;

    // 3. Primary ISO scanout surface and atomic commit.
    push_surface_and_update(pb, head_base, &surf)?;
    Ok(pb.byte_offset())
}

/// Atomically encodes a fast `NV917D` Core channel primary-surface page flip + `UPDATE`.
///
/// Accepts linear `A8R8G8B8` ([`methods::EVO_HEAD_PARAMS_A8R8G8B8`]) surfaces with
/// a non-zero `ctx_dma_iso` handle and enforces the 4-byte-per-pixel pitch invariant.
/// Callers must ensure `surf.width` and `surf.height` cover the head's active viewport.
pub fn encode_evo917d_flip(
    pb: &mut PushBuf<'_>,
    head: u32,
    surf: &EvoCoreSurface,
) -> Result<u32, EvoEncodeError> {
    let head_base = evo_head_base(head).ok_or(EvoEncodeError::InvalidHead)?;
    validate_surface(surf).map_err(|_| EvoEncodeError::InvalidTiming)?;
    if pb.remaining_dwords() < FLIP_DWORDS {
        return Err(EvoEncodeError::PushBuf(PushBufError::Full));
    }
    push_surface_and_update(pb, head_base, surf)?;
    Ok(pb.byte_offset())
}

fn push_surface_and_update(
    pb: &mut PushBuf<'_>,
    head_base: u32,
    surf: &EvoCoreSurface,
) -> Result<(), PushBufError> {
    push_evo_core_surface(pb, head_base, surf)?;
    pb.push_one(methods::EVO_CORE_UPDATE, 0)
}

/// Atomically encodes an `NV917D` Core channel head/SOR detach + `UPDATE`.
pub fn encode_evo917d_detach(
    pb: &mut PushBuf<'_>,
    head: u32,
    sor: u32,
) -> Result<u32, EvoEncodeError> {
    let head_base = evo_head_base(head).ok_or(EvoEncodeError::InvalidHead)?;
    let sor_off = evo_sor_set_control_off(sor).ok_or(EvoEncodeError::InvalidSor)?;
    if pb.remaining_dwords() < DETACH_DWORDS {
        return Err(EvoEncodeError::PushBuf(PushBufError::Full));
    }
    pb.push_one(sor_off, 0)?;
    pb.push_one(head_base + methods::EVO_HEAD_SET_CONTEXT_DMA_ISO, 0)?;
    pb.push_one(methods::EVO_CORE_UPDATE, 0)?;
    Ok(pb.byte_offset())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::display::nvdisp_pushbuf::inc_method_hdr;

    fn sample_cfg() -> Evo917dHeadConfig {
        Evo917dHeadConfig {
            head: 0,
            sor: 2,
            sor_protocol: m917d::SOR_PROTO_DP_A,
            pixel_clock_khz: 154_000,
            hdisplay: 1920,
            hsync_start: 1968,
            hsync_end: 2000,
            htotal: 2080,
            vdisplay: 1200,
            vsync_start: 1203,
            vsync_end: 1209,
            vtotal: 1235,
            nhsync: false,
            nvsync: true,
            ctx_dma_iso: 0xfeed_0001,
            fb_vram_offset: 0x0100_0000,
            fb_pitch_bytes: 1920 * 4,
            fb_width: 1920,
            fb_height: 1200,
        }
    }

    #[test]
    fn modeset_flip_and_detach_encode_verified_cl917d_methods() {
        let cfg = sample_cfg();
        let mut raw = [0u32; MODESET_DWORDS];
        let mut pb = PushBuf::new(&mut raw);
        let bytes = encode_evo917d_modeset(&mut pb, &cfg).expect("modeset encode");
        assert_eq!(bytes, (MODESET_DWORDS * 4) as u32);
        // First method: SOR2_SET_CONTROL (0x240) = DP_A (8 << 8) | HEAD0 (1).
        assert_eq!(raw[0], inc_method_hdr(0x0240, 1));
        assert_eq!(raw[1], 0x0000_0801);
        // Intermediate head control, raster timing, clock, viewport, and storage words.
        assert_eq!(raw[2], inc_method_hdr(0x0404, 1));
        assert_eq!(raw[3], m917d::HEAD_CTRL_OR_24BPP_RGB | (1 << 4));
        assert_eq!(raw[4], inc_method_hdr(0x0408, 1));
        assert_eq!(raw[5], m917d::HEAD_CTRL_PROGRESSIVE);
        assert_eq!(raw[16], inc_method_hdr(0x0414, 1));
        assert_eq!(raw[17], pack_xy15(2080, 1235));
        assert_eq!(raw[18], inc_method_hdr(0x0418, 1));
        assert_eq!(raw[19], pack_xy15(31, 5));
        assert_eq!(raw[20], inc_method_hdr(0x041c, 1));
        assert_eq!(raw[21], pack_xy15(111, 31));
        assert_eq!(raw[22], inc_method_hdr(0x0420, 1));
        assert_eq!(raw[23], pack_xy15(2031, 1231));
        assert_eq!(raw[28], inc_method_hdr(0x0450, 1));
        assert_eq!(raw[29], 154_000_000);
        assert_eq!(raw[40], inc_method_hdr(0x04b8, 1));
        assert_eq!(raw[41], pack_xy15(1920, 1200));
        assert_eq!(raw[48], inc_method_hdr(0x0474, 1));
        assert_eq!(raw[49], 0xfeed_0001);
        assert_eq!(raw[50], inc_method_hdr(0x0460, 1));
        assert_eq!(raw[51], 0x0001_0000);
        assert_eq!(raw[54], inc_method_hdr(0x046c, 1));
        assert_eq!(raw[55], (1 << 24) | (((1920 * 4) >> 8) << 8));
        // Final method: EVO_CORE_UPDATE (0x0080) = 0.
        assert_eq!(
            raw[MODESET_DWORDS - 2],
            inc_method_hdr(methods::EVO_CORE_UPDATE, 1)
        );
        assert_eq!(raw[MODESET_DWORDS - 1], 0);

        let surf = encode_linear_surface(0xfeed_0001, 0x0200_0000, 1920 * 4, 1920, 1200).unwrap();
        let mut flip_raw = [0u32; FLIP_DWORDS];
        let mut flip_pb = PushBuf::new(&mut flip_raw);
        let fbytes = encode_evo917d_flip(&mut flip_pb, 0, &surf).expect("flip encode");
        assert_eq!(fbytes, (FLIP_DWORDS * 4) as u32);
        assert_eq!(flip_raw[2], inc_method_hdr(0x0460, 1));
        assert_eq!(flip_raw[3], 0x0002_0000); // 0x0200_0000 >> 8
        assert_eq!(
            flip_raw[FLIP_DWORDS - 2],
            inc_method_hdr(methods::EVO_CORE_UPDATE, 1)
        );

        // Nonzero head (head 1 -> base 0x0700) encodes head-offset methods.
        let mut flip1_raw = [0u32; FLIP_DWORDS];
        let mut flip1_pb = PushBuf::new(&mut flip1_raw);
        assert_eq!(
            encode_evo917d_flip(&mut flip1_pb, 1, &surf),
            Ok((FLIP_DWORDS * 4) as u32)
        );
        assert_eq!(flip1_raw[0], inc_method_hdr(0x0774, 1));
        assert_eq!(flip1_raw[2], inc_method_hdr(0x0760, 1));

        let mut det_raw = [0u32; DETACH_DWORDS];
        let mut det_pb = PushBuf::new(&mut det_raw);
        let dbytes = encode_evo917d_detach(&mut det_pb, 0, 2).expect("detach encode");
        assert_eq!(dbytes, (DETACH_DWORDS * 4) as u32);
        assert_eq!(det_raw[0], inc_method_hdr(0x0240, 1));
        assert_eq!(det_raw[1], 0);
        assert_eq!(det_raw[2], inc_method_hdr(0x0474, 1));
        assert_eq!(det_raw[3], 0);
        assert_eq!(det_raw[4], inc_method_hdr(methods::EVO_CORE_UPDATE, 1));
        assert_eq!(det_raw[5], 0);

        let mut det1_raw = [0u32; DETACH_DWORDS];
        let mut det1_pb = PushBuf::new(&mut det1_raw);
        assert_eq!(
            encode_evo917d_detach(&mut det1_pb, 1, 2),
            Ok((DETACH_DWORDS * 4) as u32)
        );
        assert_eq!(det1_raw[2], inc_method_hdr(0x0774, 1));

        // Nonzero-head modeset pins head << 25 in HEAD_SET_CONTROL and nhsync polarity bit 3.
        let mut cfg1 = cfg;
        cfg1.head = 1;
        cfg1.nhsync = true;
        cfg1.nvsync = false;
        let mut raw1 = [0u32; MODESET_DWORDS];
        let mut pb1 = PushBuf::new(&mut raw1);
        assert_eq!(
            encode_evo917d_modeset(&mut pb1, &cfg1),
            Ok((MODESET_DWORDS * 4) as u32)
        );
        assert_eq!(raw1[1], 0x0000_0802); // DP_A | HEAD1
        assert_eq!(raw1[2], inc_method_hdr(0x0704, 1));
        assert_eq!(raw1[3], m917d::HEAD_CTRL_OR_24BPP_RGB | (1 << 3));
        assert_eq!(raw1[4], inc_method_hdr(0x0708, 1));
        assert_eq!(raw1[5], m917d::HEAD_CTRL_PROGRESSIVE | (1 << 25));
    }

    #[test]
    fn encoders_reject_bad_addresses_pitches_timings_and_short_buffers_atomically() {
        // Null ctx_dma_iso, unencodable VRAM offsets (>= 1 << 40 or misaligned), and bad pitches.
        assert_eq!(
            encode_linear_surface(0, 0x1000, 1920 * 4, 1920, 1200),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            encode_linear_surface(1, 1u64 << 40, 1920 * 4, 1920, 1200),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            encode_linear_surface(1, 0x104, 1920 * 4, 1920, 1200),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            encode_linear_surface(1, 0x1000, 1920 * 4 - 256, 1920, 1200),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            encode_linear_surface(1, 0x1000, 0x20_0000, 1920, 1200),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        // 40-bit end-of-framebuffer boundary: exact fit succeeds; 1-line and 4-byte overflows fail.
        let exact_fit =
            encode_linear_surface(1, (1u64 << 40) - 512, 256, 64, 2).expect("exact 40-bit fit");
        let mut exact_flip = [0u32; FLIP_DWORDS];
        assert_eq!(
            encode_evo917d_flip(&mut PushBuf::new(&mut exact_flip), 0, &exact_fit),
            Ok((FLIP_DWORDS * 4) as u32)
        );
        assert_eq!(
            encode_linear_surface(1, (1u64 << 40) - 256, 256, 64, 2),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            encode_linear_surface(1, (1u64 << 40) - 256, 512, 65, 1),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        let overflow_flip_surf = EvoCoreSurface {
            ctx_dma_iso: 1,
            offset_256b: (((1u64 << 40) - 256) >> 8) as u32,
            width: 64,
            height: 2,
            storage: (1 << 24) | (1 << 8),
            params: methods::EVO_HEAD_PARAMS_A8R8G8B8,
        };
        assert_eq!(
            encode_evo917d_flip(&mut PushBuf::new(&mut exact_flip), 0, &overflow_flip_surf),
            Err(EvoEncodeError::InvalidTiming)
        );

        // Short buffer leaves PushBuf cursor untouched.
        let cfg = sample_cfg();
        let mut short = [0u32; MODESET_DWORDS - 1];
        let mut pb = PushBuf::new(&mut short);
        assert_eq!(
            encode_evo917d_modeset(&mut pb, &cfg),
            Err(EvoEncodeError::PushBuf(PushBufError::Full))
        );
        assert_eq!(pb.byte_offset(), 0);

        // Invalid head, SOR, protocol, clock, and timing ordering.
        let mut full = [0u32; MODESET_DWORDS];
        let mut bad = cfg;
        bad.head = 4;
        assert_eq!(
            encode_evo917d_modeset(&mut PushBuf::new(&mut full), &bad),
            Err(EvoEncodeError::InvalidHead)
        );

        for bad_proto in [3, 0x10] {
            let mut bad = cfg;
            bad.sor_protocol = bad_proto;
            assert_eq!(
                encode_evo917d_modeset(&mut PushBuf::new(&mut full), &bad),
                Err(EvoEncodeError::InvalidSor)
            );
        }

        let mut bad = cfg;
        bad.pixel_clock_khz = 0;
        assert_eq!(
            encode_evo917d_modeset(&mut PushBuf::new(&mut full), &bad),
            Err(EvoEncodeError::InvalidTiming)
        );

        let mut bad = cfg;
        bad.hsync_end = bad.hsync_start;
        assert_eq!(
            encode_evo917d_modeset(&mut PushBuf::new(&mut full), &bad),
            Err(EvoEncodeError::InvalidTiming)
        );

        // Framebuffer smaller than active viewport is rejected.
        for (fb_w, fb_h) in [(640, 480), (640, 1200), (1920, 480)] {
            let mut bad = cfg;
            bad.fb_width = fb_w;
            bad.fb_height = fb_h;
            assert_eq!(
                encode_evo917d_modeset(&mut PushBuf::new(&mut full), &bad),
                Err(EvoEncodeError::InvalidTiming)
            );
        }

        // Flip validates linear-surface pitch invariants even on manually built structs.
        let mut flip_buf = [0u32; FLIP_DWORDS];
        let zero_pitch = EvoCoreSurface {
            ctx_dma_iso: 1,
            offset_256b: 0x100,
            width: 1920,
            height: 1200,
            storage: 1 << 24,
            params: methods::EVO_HEAD_PARAMS_A8R8G8B8,
        };
        assert_eq!(
            encode_evo917d_flip(&mut PushBuf::new(&mut flip_buf), 0, &zero_pitch),
            Err(EvoEncodeError::InvalidTiming)
        );
        let narrow_pitch = EvoCoreSurface {
            storage: (1 << 24) | (((1920 * 4 - 256) >> 8) << 8),
            ..zero_pitch
        };
        assert_eq!(
            encode_evo917d_flip(&mut PushBuf::new(&mut flip_buf), 0, &narrow_pitch),
            Err(EvoEncodeError::InvalidTiming)
        );
        let non_argb = EvoCoreSurface {
            storage: (1 << 24) | (((1920 * 4) >> 8) << 8),
            params: 0x0000_e800,
            ..zero_pitch
        };
        assert_eq!(
            encode_evo917d_flip(&mut PushBuf::new(&mut flip_buf), 0, &non_argb),
            Err(EvoEncodeError::InvalidTiming)
        );
        let null_ctx_dma = EvoCoreSurface {
            ctx_dma_iso: 0,
            storage: (1 << 24) | (((1920 * 4) >> 8) << 8),
            ..zero_pitch
        };
        assert_eq!(
            encode_evo917d_flip(&mut PushBuf::new(&mut flip_buf), 0, &null_ctx_dma),
            Err(EvoEncodeError::InvalidTiming)
        );
        let zero_storage = EvoCoreSurface {
            storage: 0,
            ..zero_pitch
        };
        assert_eq!(
            encode_evo917d_flip(&mut PushBuf::new(&mut flip_buf), 0, &zero_storage),
            Err(EvoEncodeError::InvalidTiming)
        );

        // Short buffers for flip and detach leave the PushBuf cursor untouched.
        let surf = encode_linear_surface(0xfeed_0001, 0x0200_0000, 1920 * 4, 1920, 1200).unwrap();
        let mut short_flip = [0u32; FLIP_DWORDS - 1];
        let mut short_flip_pb = PushBuf::new(&mut short_flip);
        assert_eq!(
            encode_evo917d_flip(&mut short_flip_pb, 0, &surf),
            Err(EvoEncodeError::PushBuf(PushBufError::Full))
        );
        assert_eq!(short_flip_pb.byte_offset(), 0);

        let mut short_det = [0u32; DETACH_DWORDS - 1];
        let mut short_det_pb = PushBuf::new(&mut short_det);
        assert_eq!(
            encode_evo917d_detach(&mut short_det_pb, 0, 2),
            Err(EvoEncodeError::PushBuf(PushBufError::Full))
        );
        assert_eq!(short_det_pb.byte_offset(), 0);
    }
}
