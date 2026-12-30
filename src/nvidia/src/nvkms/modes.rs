//! Clean-room `#![no_std]` EDID 1.4 / CEA-861 mode parser and NVKMS timing
//! validator for `NVKMS_IOCTL_VALIDATE_MODE_INDEX` (`cmd = 7`) and
//! `NVKMS_IOCTL_VALIDATE_MODE` (`cmd = 8`).
//!
//! Designed for tiny kernel stack frames (`<= 256` B) with zero heap allocation
//! and zero `memcpy`/`memset` runtime dependencies.

use super::EINVAL;

/// Maximum pixel dimensions matching NVKMS / NvDisplay hardware limits.
pub const MAX_DISPLAY_WIDTH: u32 = 16384;
pub const MAX_DISPLAY_HEIGHT: u32 = 16384;
/// Maximum pixel clock in kHz (2.4 GHz covers 8K@60 / 4K@240 DSC).
pub const MAX_PIXEL_CLOCK_KHZ: u32 = 2_400_000;

/// Sync polarity / scan mode flags matching Linux DRM / NVKMS conventions.
pub const MODE_FLAG_PHSYNC: u32 = 1 << 0;
pub const MODE_FLAG_NHSYNC: u32 = 1 << 1;
pub const MODE_FLAG_PVSYNC: u32 = 1 << 2;
pub const MODE_FLAG_NVSYNC: u32 = 1 << 3;
pub const MODE_FLAG_INTERLACE: u32 = 1 << 4;

/// C-ABI mode timing descriptor shared with `nvidia_rs_modeset.c`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NvkmsModeTiming {
    pub pixel_clock_khz: u32,
    pub hdisplay: u32,
    pub hsync_start: u32,
    pub hsync_end: u32,
    pub htotal: u32,
    pub vdisplay: u32,
    pub vsync_start: u32,
    pub vsync_end: u32,
    pub vtotal: u32,
    pub flags: u32,
    pub width_mm: u32,
    pub height_mm: u32,
    /// Per-timing EDID image dimensions for NvModeTimings, in millimeters.
    pub image_size_mm: [u16; 2],
    pub refresh_mhz: u32,
    pub preferred: u8,
    pub source: u8,
    /// CTA Short Video Descriptor code for the indexed mode description, or zero.
    pub cta_vic: u8,
    pub pad: u8,
}

// NvKmsValidateModeIndexReply::NvKmsModeSource in the public 580 NVKMS ABI.
const MODE_SOURCE_EDID: u8 = 1;
const MODE_SOURCE_VESA: u8 = 2;

/// Fallback VESA modes exposed when an EDID has no parseable timings.
const FALLBACK_MODES: [NvkmsModeTiming; 5] = [
    NvkmsModeTiming {
        pixel_clock_khz: 148_500,
        hdisplay: 1920,
        hsync_start: 2008,
        hsync_end: 2052,
        htotal: 2200,
        vdisplay: 1080,
        vsync_start: 1084,
        vsync_end: 1089,
        vtotal: 1125,
        flags: MODE_FLAG_PHSYNC | MODE_FLAG_PVSYNC,
        width_mm: 530,
        height_mm: 300,
        image_size_mm: [0; 2],
        refresh_mhz: 60_000,
        preferred: 0,
        source: MODE_SOURCE_VESA,
        cta_vic: 0,
        pad: 0,
    },
    NvkmsModeTiming {
        pixel_clock_khz: 74_250,
        hdisplay: 1280,
        hsync_start: 1390,
        hsync_end: 1430,
        htotal: 1650,
        vdisplay: 720,
        vsync_start: 725,
        vsync_end: 730,
        vtotal: 750,
        flags: MODE_FLAG_PHSYNC | MODE_FLAG_PVSYNC,
        width_mm: 530,
        height_mm: 300,
        image_size_mm: [0; 2],
        refresh_mhz: 60_000,
        preferred: 0,
        source: MODE_SOURCE_VESA,
        cta_vic: 0,
        pad: 0,
    },
    NvkmsModeTiming {
        pixel_clock_khz: 65_000,
        hdisplay: 1024,
        hsync_start: 1048,
        hsync_end: 1184,
        htotal: 1344,
        vdisplay: 768,
        vsync_start: 771,
        vsync_end: 777,
        vtotal: 806,
        flags: MODE_FLAG_NHSYNC | MODE_FLAG_NVSYNC,
        width_mm: 530,
        height_mm: 300,
        image_size_mm: [0; 2],
        refresh_mhz: 60_004,
        preferred: 0,
        source: MODE_SOURCE_VESA,
        cta_vic: 0,
        pad: 0,
    },
    NvkmsModeTiming {
        pixel_clock_khz: 40_000,
        hdisplay: 800,
        hsync_start: 840,
        hsync_end: 968,
        htotal: 1056,
        vdisplay: 600,
        vsync_start: 601,
        vsync_end: 605,
        vtotal: 628,
        flags: MODE_FLAG_PHSYNC | MODE_FLAG_PVSYNC,
        width_mm: 530,
        height_mm: 300,
        image_size_mm: [0; 2],
        refresh_mhz: 60_317,
        preferred: 0,
        source: MODE_SOURCE_VESA,
        cta_vic: 0,
        pad: 0,
    },
    NvkmsModeTiming {
        pixel_clock_khz: 25_175,
        hdisplay: 640,
        hsync_start: 656,
        hsync_end: 752,
        htotal: 800,
        vdisplay: 480,
        vsync_start: 490,
        vsync_end: 492,
        vtotal: 525,
        flags: MODE_FLAG_NHSYNC | MODE_FLAG_NVSYNC,
        width_mm: 530,
        height_mm: 300,
        image_size_mm: [0; 2],
        refresh_mhz: 59_940,
        preferred: 0,
        source: MODE_SOURCE_VESA,
        cta_vic: 0,
        pad: 0,
    },
];

const fn edid_raster(
    pixel_clock_khz: u32,
    [hdisplay, hsync_start, hsync_end, htotal]: [u32; 4],
    [vdisplay, vsync_start, vsync_end, vtotal]: [u32; 4],
    flags: u32,
) -> NvkmsModeTiming {
    let fields = if flags & MODE_FLAG_INTERLACE != 0 {
        2
    } else {
        1
    };
    NvkmsModeTiming {
        pixel_clock_khz,
        hdisplay,
        hsync_start,
        hsync_end,
        htotal,
        vdisplay,
        vsync_start,
        vsync_end,
        vtotal,
        flags,
        width_mm: 0,
        height_mm: 0,
        image_size_mm: [0; 2],
        refresh_mhz: compute_refresh_mhz(pixel_clock_khz * fields, htotal, vtotal),
        preferred: 0,
        source: MODE_SOURCE_EDID,
        cta_vic: 0,
        pad: 0,
    }
}

// E-EDID A2 Table 3.18, with the raster and polarities from VESA DMT 1.0 Rev. 13.
// The mask is EDID bytes 35 and 36 in wire order. Keep the three previously
// enumerated modes first. The remaining IBM and Apple bits have no DMT entry.
#[rustfmt::skip]
const ESTABLISHED_DMT: [(u16, NvkmsModeTiming); 12] = {
    const NEG: u32 = MODE_FLAG_NHSYNC | MODE_FLAG_NVSYNC;
    const POS: u32 = MODE_FLAG_PHSYNC | MODE_FLAG_PVSYNC;
    [
        (0x0008, FALLBACK_MODES[2]), // DMT 10h
        (0x0100, FALLBACK_MODES[3]), // DMT 09h
        (0x2000, FALLBACK_MODES[4]), // DMT 04h
        // 580.178.04 _nv000614kms excludes the eight-pixel/line borders
        // from the sync positions. _nv003336kms keeps the established
        // table's 72 Hz rate instead of recomputing it from the clock.
        (0x0800, NvkmsModeTiming {
            refresh_mhz: 72_000,
            ..standard_dmt(640, 480, 72).unwrap()
        }),
        (0x0400, edid_raster(31_500, [640, 656, 720, 840], [480, 481, 484, 500], NEG)),
        (0x0200, edid_raster(36_000, [800, 824, 896, 1024], [600, 601, 603, 625], POS)),
        (0x0080, edid_raster(50_000, [800, 856, 976, 1040], [600, 637, 643, 666], POS)),
        (0x0040, edid_raster(49_500, [800, 816, 896, 1056], [600, 601, 604, 625], POS)),
        (0x0010, edid_raster(44_900, [1024, 1032, 1208, 1264], [768, 768, 776, 817], POS | MODE_FLAG_INTERLACE)),
        (0x0004, edid_raster(75_000, [1024, 1048, 1184, 1328], [768, 771, 777, 806], NEG)),
        (0x0002, edid_raster(78_750, [1024, 1040, 1136, 1312], [768, 769, 772, 800], POS)),
        (0x0001, edid_raster(135_000, [1280, 1296, 1440, 1688], [1024, 1025, 1028, 1066], POS)),
    ]
};

fn edid_block_checksum_valid(block: &[u8]) -> bool {
    block.first_chunk::<128>().is_some_and(edid_block_intact)
}

/// Validates a 128-byte EDID base block header and checksum.
pub fn edid_base_block_valid(edid: &[u8]) -> bool {
    if edid.len() < 128 {
        return false;
    }
    const HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];
    let mut i = 0;
    while i < 8 {
        if edid[i] != HEADER[i] {
            return false;
        }
        i += 1;
    }
    edid_block_checksum_valid(edid)
}

/// Rounds the refresh rate to the nearest milli-Hz from the pixel clock (kHz) and raster totals.
pub const fn compute_refresh_mhz(pclk_khz: u32, htotal: u32, vtotal: u32) -> u32 {
    if pclk_khz == 0 || htotal == 0 || vtotal == 0 {
        return 0;
    }
    let denom = (htotal as u64) * (vtotal as u64);
    let num = (pclk_khz as u64) * 1_000_000u64;
    ((num + denom / 2) / denom) as u32
}

/// Validates mode timings against hardware resolution and pixel-clock limits.
pub const fn validate_mode_timing(
    m: &NvkmsModeTiming,
    max_w: u32,
    max_h: u32,
    max_pclk_khz: u32,
) -> Result<(), i32> {
    if m.pixel_clock_khz == 0 || m.pixel_clock_khz > max_pclk_khz {
        return Err(EINVAL);
    }
    if m.hdisplay == 0 || m.hdisplay > max_w || m.vdisplay == 0 || m.vdisplay > max_h {
        return Err(EINVAL);
    }
    if m.hsync_start <= m.hdisplay || m.hsync_end <= m.hsync_start || m.htotal <= m.hsync_end {
        return Err(EINVAL);
    }
    if m.htotal > 0x7fff || m.vtotal > 0x7fff {
        return Err(EINVAL);
    }
    // Interlaced DMT 0Fh starts vertical sync at the end of the active image.
    if m.vsync_start < m.vdisplay
        || (m.vsync_start == m.vdisplay && m.flags & MODE_FLAG_INTERLACE == 0)
        || m.vsync_end <= m.vsync_start
        || m.vtotal <= m.vsync_end
    {
        return Err(EINVAL);
    }
    Ok(())
}

// A base DTD and DisplayID Type I/VII both describe vertical timing in
// field lines. Keep the odd total for the half-line in each interlaced
// field. edid_raster counts both fields when deriving the refresh.
fn detailed_raster(
    clock: u32,
    horizontal: [u32; 4],
    [active, start, end, total]: [u32; 4],
    flags: u32,
) -> NvkmsModeTiming {
    let vertical = if flags & MODE_FLAG_INTERLACE != 0 {
        [2 * active, 2 * start, 2 * end, 2 * total + 1]
    } else {
        [active, start, end, total]
    };
    edid_raster(clock, horizontal, vertical, flags)
}

/// Decodes addressable `(hactive, vactive)` from an 18-byte DTD after subtracting
/// borders, returning `None` for zero-clock, `0x01`-filled empty blocks, or non-positive
/// visible dimensions (stock `parseEdidDetailedTimingDescriptor`, `nvt_edid.c:530-548`).
fn dtd_visible_dimensions(dtd: &[u8]) -> Option<(u32, u32)> {
    if dtd.len() < 18 {
        return None;
    }
    let pclk_10khz = crate::le::idx::u16(dtd, 0);
    if pclk_10khz == 0 || (pclk_10khz == 0x0101 && dtd[2] == 1 && dtd[3] == 1 && dtd[4] == 1) {
        return None;
    }
    let raw_hactive = (dtd[2] as u32) | (((dtd[4] as u32) & 0xf0) << 4);
    let raw_vactive = (dtd[5] as u32) | (((dtd[7] as u32) & 0xf0) << 4);
    let hactive = raw_hactive.checked_sub(2 * (dtd[15] as u32))?;
    let vactive = raw_vactive.checked_sub(2 * (dtd[16] as u32))?;
    if hactive == 0 || vactive == 0 {
        return None;
    }
    Some((hactive, vactive))
}

/// Decodes an 18-byte EDID Detailed Timing Descriptor (DTD) matching stock
/// `parseEdidDetailedTimingDescriptor` (`nvt_edid.c:530-625`), prior to per-mode
/// acceptance checks (e.g. allowing zero horizontal front porch for EDID sync-limit
/// collection).
fn parse_dtd_raw(
    dtd: &[u8],
    fallback_w_mm: u32,
    fallback_h_mm: u32,
    preferred: bool,
) -> Option<NvkmsModeTiming> {
    let (hactive, vactive) = dtd_visible_dimensions(dtd)?;
    let pclk_10khz = crate::le::idx::u16(dtd, 0);
    let pixel_clock_khz = u32::from(pclk_10khz) * 10;
    let hblank = (dtd[3] as u32) | (((dtd[4] as u32) & 0x0f) << 8);
    let vblank = (dtd[6] as u32) | (((dtd[7] as u32) & 0x0f) << 8);
    let htotal = hactive + 2 * (dtd[15] as u32) + hblank;
    let vtotal = vactive + 2 * (dtd[16] as u32) + vblank;
    let hsync_off = (dtd[8] as u32) | (((dtd[11] as u32) & 0xc0) << 2);
    let hsync_width = (dtd[9] as u32) | (((dtd[11] as u32) & 0x30) << 4);
    let vsync_off = (((dtd[10] as u32) & 0xf0) >> 4) | (((dtd[11] as u32) & 0x0c) << 2);
    let vsync_width = ((dtd[10] as u32) & 0x0f) | (((dtd[11] as u32) & 0x03) << 4);
    let w_mm = (dtd[12] as u32) | (((dtd[14] as u32) & 0xf0) << 4);
    let h_mm = (dtd[13] as u32) | (((dtd[14] as u32) & 0x0f) << 8);

    let mut flags = 0u32;
    if (dtd[17] & 0x80) != 0 {
        flags |= MODE_FLAG_INTERLACE;
    }
    // E-EDID Table 3.22. Only digital sync uses the horizontal polarity bit.
    // In the 580 NVKMS raster representation, composite sync uses positive V.
    flags |= if dtd[17] & 0x10 != 0 && dtd[17] & 0x02 != 0 {
        MODE_FLAG_PHSYNC
    } else {
        MODE_FLAG_NHSYNC
    };
    flags |= if dtd[17] & 0x18 == 0x18 && dtd[17] & 0x04 == 0 {
        MODE_FLAG_NVSYNC
    } else {
        MODE_FLAG_PVSYNC
    };

    let hsync_start = hactive + hsync_off;
    let vsync_start = vactive + vsync_off;
    let mut timing = NvkmsModeTiming {
        preferred: u8::from(preferred),
        width_mm: if w_mm != 0 { w_mm } else { fallback_w_mm },
        height_mm: if h_mm != 0 { h_mm } else { fallback_h_mm },
        // 580.178.04 _nv003335kms packs both 12-bit DTD dimensions. Its
        // converter _nv000614kms suppresses these exact pairs. A raw width
        // of 1..=4 with a zero height passes through as (width, 0).
        image_size_mm: match (w_mm, h_mm) {
            (1, 1) | (5, 4) | (4, 3) | (15, 9) | (16, 9) | (16, 10) | (64, 27) | (256, 135) => {
                [0, 0]
            }
            (w, h) => [w as u16, h as u16],
        },
        ..detailed_raster(
            pixel_clock_khz,
            [hactive, hsync_start, hsync_start + hsync_width, htotal],
            [vactive, vsync_start, vsync_start + vsync_width, vtotal],
            flags,
        )
    };
    if htotal != 0 && vtotal != 0 {
        // Stock parseEdidDetailedTimingDescriptor (nvt_edid.c:598-614) computes both
        // progressive and interlaced refresh rates via split-word axb_div_c, truncating
        // the interlaced average field pixel count to an integer first.
        let total_pixels = if (flags & MODE_FLAG_INTERLACE) != 0 {
            ((htotal as u64) * (vtotal as u64) + (htotal as u64) * ((vtotal as u64) + 1)) / 2
        } else {
            (htotal as u64) * (vtotal as u64)
        };
        timing.refresh_mhz =
            stock_axb_div_c(u32::from(pclk_10khz), 10_000_000, total_pixels as u32);
    }
    Some(timing)
}

/// Accepts a parsed EDID timing only when it satisfies NVKMS selectable-mode raster limits.
fn accept_selectable_timing(timing: NvkmsModeTiming) -> Option<NvkmsModeTiming> {
    validate_mode_timing(
        &timing,
        MAX_DISPLAY_WIDTH,
        MAX_DISPLAY_HEIGHT,
        MAX_PIXEL_CLOCK_KHZ,
    )
    .ok()?;
    Some(timing)
}

/// Stock `axb_div_c` (`nvt_util.c:112-144`): split-word 32-bit unsigned `(a * b) / c`
/// with C wrapping semantics.
fn stock_axb_div_c(a: u32, b: u32, c: u32) -> u32 {
    if c == 0 {
        return u32::MAX;
    }
    let ah_x_bl = (a >> 16).wrapping_mul(b & 0xffff);
    let al_x_bh = (a & 0xffff).wrapping_mul(b >> 16);
    let mut axb_high = (a >> 16).wrapping_mul(b >> 16);
    let mut axb_low = (a & 0xffff).wrapping_mul(b & 0xffff);
    axb_high = axb_high.wrapping_add(al_x_bh >> 16);
    axb_high = axb_high.wrapping_add(ah_x_bl >> 16);
    let add1 = al_x_bh << 16;
    if axb_low.wrapping_add(add1) < axb_low {
        axb_high = axb_high.wrapping_add(1);
    }
    axb_low = axb_low.wrapping_add(add1);
    let add2 = ah_x_bl << 16;
    if axb_low.wrapping_add(add2) < axb_low {
        axb_high = axb_high.wrapping_add(1);
    }
    axb_low = axb_low.wrapping_add(add2);
    let mut res = axb_low / c;
    res = res.wrapping_add((u32::MAX / c).wrapping_mul(axb_high % c));
    let rem = (u32::MAX % c)
        .wrapping_add(1)
        .wrapping_mul(axb_high % c)
        .wrapping_add(axb_low % c)
        .wrapping_add(c / 2);
    res.wrapping_add(rem / c)
}

/// Decodes an 18-byte EDID Detailed Timing Descriptor (DTD) into `NvkmsModeTiming`.
pub fn parse_dtd(
    dtd: &[u8],
    fallback_w_mm: u32,
    fallback_h_mm: u32,
    preferred: bool,
) -> Option<NvkmsModeTiming> {
    parse_dtd_raw(dtd, fallback_w_mm, fallback_h_mm, preferred).and_then(accept_selectable_timing)
}

/// Match VESA DMT 1.0 Rev. 13 by resolution and nominal rate, including the
/// reduced-blanking 120 Hz DMTs that have no assigned two-byte timing ID.
const fn standard_dmt(hdisplay: u32, vdisplay: u32, refresh_hz: u32) -> Option<NvkmsModeTiming> {
    const PP: u32 = MODE_FLAG_PHSYNC | MODE_FLAG_PVSYNC;
    const NN: u32 = MODE_FLAG_NHSYNC | MODE_FLAG_NVSYNC;
    const NP: u32 = MODE_FLAG_NHSYNC | MODE_FLAG_PVSYNC;
    const PN: u32 = MODE_FLAG_PHSYNC | MODE_FLAG_NVSYNC;
    let (pclk_khz, hsync_start, hsync_end, htotal, vsync_start, vsync_end, vtotal, flags) =
        match (hdisplay, vdisplay, refresh_hz) {
            // NVKMS also resolves these two VGA-compatible rasters in its DMT lookup.
            (640, 400, 60) => (25_180, 656, 752, 800, 450, 452, 525, NN),
            (640, 400, 70) => (25_180, 656, 752, 800, 412, 414, 449, PN),
            (640, 400, 85) => (31_500, 672, 736, 832, 401, 404, 445, NP),
            // NVKMS's DMT lookup differs from its established VGA timing.
            (640, 480, 60) => (25_180, 648, 744, 800, 482, 484, 525, NN),
            (640, 480, 72) => (31_500, 656, 696, 832, 481, 484, 520, NN),
            (640, 480, 75) => (31_500, 656, 720, 840, 481, 484, 500, NN),
            (640, 480, 85) => (36_000, 696, 752, 832, 481, 484, 509, NN),
            (800, 600, 60) => (40_000, 840, 968, 1056, 601, 605, 628, PP),
            (800, 600, 72) => (50_000, 856, 976, 1040, 637, 643, 666, PP),
            (800, 600, 75) => (49_500, 816, 896, 1056, 601, 604, 625, PP),
            (800, 600, 85) => (56_250, 832, 896, 1048, 601, 604, 631, PP),
            (1024, 768, 60) => (65_000, 1048, 1184, 1344, 771, 777, 806, NN),
            (1024, 768, 70) => (75_000, 1048, 1184, 1328, 771, 777, 806, NN),
            (1024, 768, 75) => (78_750, 1040, 1136, 1312, 769, 772, 800, PP),
            (1024, 768, 85) => (94_500, 1072, 1168, 1376, 769, 772, 808, PP),
            (1152, 864, 75) => (108_000, 1216, 1344, 1600, 865, 868, 900, PP),
            (1280, 720, 60) => (74_250, 1390, 1430, 1650, 725, 730, 750, PP),
            (1280, 800, 60) => (83_500, 1352, 1480, 1680, 803, 809, 831, NP),
            (1280, 800, 75) => (106_500, 1360, 1488, 1696, 803, 809, 838, NP),
            (1280, 800, 85) => (122_500, 1360, 1496, 1712, 803, 809, 843, NP),
            (1280, 960, 60) => (108_000, 1376, 1488, 1800, 961, 964, 1000, PP),
            (1280, 960, 85) => (148_500, 1344, 1504, 1728, 961, 964, 1011, PP),
            (1280, 1024, 60) => (108_000, 1328, 1440, 1688, 1025, 1028, 1066, PP),
            (1280, 1024, 75) => (135_000, 1296, 1440, 1688, 1025, 1028, 1066, PP),
            (1280, 1024, 85) => (157_500, 1344, 1504, 1728, 1025, 1028, 1072, PP),
            (1400, 1050, 60) => (121_750, 1488, 1632, 1864, 1053, 1057, 1089, NP),
            (1400, 1050, 75) => (156_000, 1504, 1648, 1896, 1053, 1057, 1099, NP),
            (1400, 1050, 85) => (179_500, 1504, 1656, 1912, 1053, 1057, 1105, NP),
            (1440, 900, 60) => (106_500, 1520, 1672, 1904, 903, 909, 934, NP),
            (1440, 900, 75) => (136_750, 1536, 1688, 1936, 903, 909, 942, NP),
            (1440, 900, 85) => (157_000, 1544, 1696, 1952, 903, 909, 948, NP),
            (1600, 900, 60) => (108_000, 1624, 1704, 1800, 901, 904, 1000, PP),
            (1600, 1200, 60) => (162_000, 1664, 1856, 2160, 1201, 1204, 1250, PP),
            (1600, 1200, 65) => (175_500, 1664, 1856, 2160, 1201, 1204, 1250, PP),
            (1600, 1200, 70) => (189_000, 1664, 1856, 2160, 1201, 1204, 1250, PP),
            (1600, 1200, 75) => (202_500, 1664, 1856, 2160, 1201, 1204, 1250, PP),
            (1600, 1200, 85) => (229_500, 1664, 1856, 2160, 1201, 1204, 1250, PP),
            (1680, 1050, 60) => (146_250, 1784, 1960, 2240, 1053, 1059, 1089, NP),
            (1680, 1050, 75) => (187_000, 1800, 1976, 2272, 1053, 1059, 1099, NP),
            (1680, 1050, 85) => (214_750, 1808, 1984, 2288, 1053, 1059, 1105, NP),
            (1792, 1344, 60) => (204_750, 1920, 2120, 2448, 1345, 1348, 1394, NP),
            (1792, 1344, 75) => (261_000, 1888, 2104, 2456, 1345, 1348, 1417, NP),
            (1856, 1392, 60) => (218_250, 1952, 2176, 2528, 1393, 1396, 1439, NP),
            (1856, 1392, 75) => (288_000, 1984, 2208, 2560, 1393, 1396, 1500, NP),
            (1920, 1080, 60) => (148_500, 2008, 2052, 2200, 1084, 1089, 1125, PP),
            (1920, 1200, 60) => (193_250, 2056, 2256, 2592, 1203, 1209, 1245, NP),
            (1920, 1200, 75) => (245_250, 2056, 2264, 2608, 1203, 1209, 1255, NP),
            (1920, 1200, 85) => (281_250, 2064, 2272, 2624, 1203, 1209, 1262, NP),
            (1920, 1440, 60) => (234_000, 2048, 2256, 2600, 1441, 1444, 1500, NP),
            (1920, 1440, 75) => (297_000, 2064, 2288, 2640, 1441, 1444, 1500, NP),
            (2048, 1152, 60) => (162_000, 2074, 2154, 2250, 1153, 1156, 1200, PP),
            (800, 600, 120) => (73_250, 848, 880, 960, 603, 607, 636, PN),
            (1024, 768, 120) => (115_500, 1072, 1104, 1184, 771, 775, 813, PN),
            (1280, 800, 120) => (146_250, 1328, 1360, 1440, 803, 809, 847, PN),
            (1280, 960, 120) => (175_500, 1328, 1360, 1440, 963, 967, 1017, PN),
            (1280, 1024, 120) => (187_250, 1328, 1360, 1440, 1027, 1034, 1084, PN),
            // Both stock tables return vTotal == vVisible for DMT 2Dh.
            // The common raster validation below rejects it.
            (1400, 1050, 120) => (208_000, 1448, 1480, 1560, 1053, 1057, 1050, PN),
            (1440, 900, 120) => (182_750, 1488, 1520, 1600, 903, 909, 953, PN),
            (1600, 1200, 120) => (268_250, 1648, 1680, 1760, 1203, 1207, 1271, PN),
            (1680, 1050, 120) => (245_500, 1728, 1760, 1840, 1053, 1059, 1112, PN),
            (1792, 1344, 120) => (333_250, 1840, 1872, 1952, 1347, 1351, 1423, PN),
            (1856, 1392, 120) => (356_500, 1904, 1936, 2016, 1395, 1399, 1474, PN),
            (1920, 1200, 120) => (317_000, 1968, 2000, 2080, 1203, 1209, 1271, PN),
            (1920, 1440, 120) => (380_500, 1968, 2000, 2080, 1443, 1447, 1525, PN),
            _ => return None,
        };
    Some(edid_raster(
        pclk_khz,
        [hdisplay, hsync_start, hsync_end, htotal],
        [vdisplay, vsync_start, vsync_end, vtotal],
        flags,
    ))
}

// Stock getCVTVSync (`nvt_cvt.c:100-130`, 580.178.04 `_nv002495kms`) uses the aligned width
// and includes the eight-pixel cell approximations to 16:9 and 16:10.
fn cvt_vsync_width(width: u32, height: u32) -> u32 {
    let (w, h) = (u64::from(width), u64::from(height));
    if w * 3 == h * 4 {
        4
    } else if w * 9 <= h * 16 && w * 30 >= h * 53 {
        5
    } else if w * 5 == h * 8 || matches!((width, height), (1224, 768) | (2456, 1536)) {
        6
    } else if matches!((width, height), (1280, 768 | 1024)) {
        7
    } else {
        10
    }
}

// Stock NvTiming_CalcCVT / NvTiming_CalcCVT_RB / NvTiming_CalcCVT_RB2 minimum input guard
// (`nvt_cvt.c:149-167,265-281,348-350`), applied before 8-pixel alignment so widths 300..=303
// pass before aligning to 296 while RB2 keeps the unaligned width and RB3 applies its own rules.
fn cvt_inputs_valid(width: u32, height: u32, refresh_hz: u32) -> bool {
    width >= 300 && height >= 200 && refresh_hz >= 10
}

// Stock NvTiming_CalcCVT / NvTiming_CalcCVT_RB (`nvt_cvt.c:39-53,137-338`) for progressive modes,
// preserving 32-bit unsigned wrapping, duty-cycle /10 rescaling, and split-word `axb_div_c`.
fn calc_cvt_timing(
    width: u32,
    height: u32,
    refresh_hz: u32,
    reduced_blanking: bool,
) -> Option<NvkmsModeTiming> {
    if !cvt_inputs_valid(width, height, refresh_hz) {
        return None;
    }
    let width = width & !7;
    let x_cells = width / 8;
    let vsync = cvt_vsync_width(width, height);

    if reduced_blanking {
        let denom = 50_000u32.checked_sub(23u32.checked_mul(refresh_hz)?)?;
        if denom == 0 {
            return None;
        }
        let vbi = (23u32.wrapping_mul(height).wrapping_mul(refresh_hz) / denom)
            .wrapping_add(1)
            .max(3 + vsync + 6);
        let total_cells = x_cells.wrapping_add(20);
        let pclk_10khz = ((refresh_hz
            .wrapping_mul(height.wrapping_add(vbi))
            .wrapping_mul(total_cells)
            / 1250)
            / 25)
            .wrapping_mul(25);
        let htotal = u32::from(total_cells.wrapping_mul(8) as u16);
        let vtotal = u32::from(height.wrapping_add(vbi) as u16);
        let pclk_khz = pclk_10khz.wrapping_mul(10);
        let mut timing = edid_raster(
            pclk_khz,
            [
                width,
                width.wrapping_add(48),
                width.wrapping_add(80),
                htotal,
            ],
            [
                height,
                height.wrapping_add(3),
                height.wrapping_add(3).wrapping_add(vsync),
                vtotal,
            ],
            MODE_FLAG_PHSYNC | MODE_FLAG_NVSYNC,
        );
        timing.refresh_mhz = stock_axb_div_c(pclk_khz, 1_000_000, htotal.wrapping_mul(vtotal));
        return Some(timing);
    }

    let hperiod_num = 20_000u32.checked_sub(11u32.checked_mul(refresh_hz)?)?;
    if hperiod_num == 0 {
        return None;
    }
    let hperiod_den = refresh_hz.wrapping_mul(height.wrapping_add(3));
    let vsync_bp = (11u32.wrapping_mul(hperiod_den) / hperiod_num)
        .wrapping_add(1)
        .max(vsync + 6);
    let c_term = 30u32.wrapping_mul(hperiod_den);
    let m_term = 15u32.wrapping_mul(hperiod_num);
    let mut duty_den = hperiod_den;
    let mut duty_num = c_term.wrapping_sub(m_term);
    if duty_num < duty_den.wrapping_mul(20) || c_term < m_term {
        duty_num = 20;
        duty_den = 1;
    }
    if x_cells != 0 && u32::MAX / x_cells <= duty_num {
        duty_num /= 10;
        duty_den /= 10;
    }
    let duty_denom = 200u32
        .wrapping_mul(duty_den)
        .wrapping_sub(2u32.wrapping_mul(duty_num));
    if duty_denom == 0 {
        return None;
    }
    let hblank_cells = (x_cells.wrapping_mul(duty_num) / duty_denom).wrapping_mul(2);
    let total_cells = x_cells.wrapping_add(hblank_cells);
    let pclk_10khz = (total_cells
        .wrapping_mul(8)
        .wrapping_mul(hperiod_den)
        .wrapping_mul(2)
        / hperiod_num
        / 25)
        .wrapping_mul(25);
    let hsync_cells = total_cells.wrapping_mul(8) / 100;
    let htotal = u32::from(total_cells.wrapping_mul(8) as u16);
    let hfp = u32::from(((hblank_cells / 2).wrapping_sub(hsync_cells).wrapping_mul(8)) as u16);
    let hsync = u32::from(hsync_cells.wrapping_mul(8) as u16);
    let vtotal = u32::from(height.wrapping_add(vsync_bp).wrapping_add(3) as u16);
    let pclk_khz = pclk_10khz.wrapping_mul(10);
    let mut timing = edid_raster(
        pclk_khz,
        [
            width,
            width.wrapping_add(hfp),
            width.wrapping_add(hfp).wrapping_add(hsync),
            htotal,
        ],
        [
            height,
            height.wrapping_add(3),
            height.wrapping_add(3).wrapping_add(vsync),
            vtotal,
        ],
        MODE_FLAG_NHSYNC | MODE_FLAG_PVSYNC,
    );
    timing.refresh_mhz = stock_axb_div_c(pclk_khz, 1_000_000, htotal.wrapping_mul(vtotal));
    Some(timing)
}

// Stock NvTiming_CalcGTF (`nvt_gtf.c:45-120`) for progressive modes.
fn calc_gtf_timing(width: u32, height: u32, refresh_hz: u32) -> Option<NvkmsModeTiming> {
    if width == 0 || height == 0 || refresh_hz == 0 {
        return None;
    }
    let a_div_b = |a: u32, b: u32| a.wrapping_add(b / 2) / b;
    let x_cells = a_div_b(width, 8);
    if refresh_hz.saturating_mul(11) >= 20_000 {
        return None;
    }
    let vsync_bp = a_div_b(
        height
            .wrapping_add(1)
            .wrapping_mul(11)
            .wrapping_mul(refresh_hz),
        20_000 - 11 * refresh_hz,
    );
    let vtotal = vsync_bp.wrapping_add(height).wrapping_add(1);
    let id_d = vtotal.wrapping_mul(refresh_hz);
    if id_d <= 10_000 {
        return None;
    }
    let id_n = id_d - 10_000;
    let denom =
        2u32.wrapping_mul((300u32.wrapping_mul(id_d) / 30).wrapping_sub(id_n.wrapping_mul(3)));
    if denom == 0 {
        return None;
    }
    let hblank = stock_axb_div_c(id_n.wrapping_mul(3), x_cells, denom).wrapping_mul(16);
    let ht_cells = x_cells.wrapping_add(hblank / 8);
    let hsync = a_div_b(ht_cells.wrapping_mul(8), 100).wrapping_mul(8);
    if hsync == 0 || hsync.wrapping_mul(2) > hblank {
        return None;
    }
    let hfp = hblank / 2 - hsync;
    let hvisible = u32::from(x_cells.wrapping_mul(8) as u16);
    let htotal = u32::from(ht_cells.wrapping_mul(8) as u16);
    let vtotal_u16 = u32::from(vtotal as u16);
    let pclk_10khz = stock_axb_div_c(ht_cells.wrapping_mul(vtotal), refresh_hz, 1250);
    let pclk_khz = pclk_10khz.wrapping_mul(10);
    let mut timing = edid_raster(
        pclk_khz,
        [
            hvisible,
            hvisible.wrapping_add(hfp),
            hvisible.wrapping_add(hfp).wrapping_add(hsync),
            htotal,
        ],
        [
            height,
            height.wrapping_add(1),
            height.wrapping_add(4),
            vtotal_u16,
        ],
        MODE_FLAG_NHSYNC | MODE_FLAG_PVSYNC,
    );
    timing.refresh_mhz = stock_axb_div_c(pclk_khz, 1_000_000, htotal.wrapping_mul(vtotal_u16));
    Some(timing)
}

// Stock tries DMT first, then CVT for EDID 1.4, falling back to GTF on CVT failure
// (`nvt_edid.c:409-454`), prior to per-mode acceptance validation.
fn synthesize_standard_timing_raw(
    hdisplay: u32,
    vdisplay: u32,
    refresh_hz: u32,
    use_cvt: bool,
    w_mm: u32,
    h_mm: u32,
) -> Option<NvkmsModeTiming> {
    let mut timing = standard_dmt(hdisplay, vdisplay, refresh_hz)
        .or_else(|| {
            if use_cvt {
                calc_cvt_timing(hdisplay, vdisplay, refresh_hz, false)
            } else {
                None
            }
        })
        .or_else(|| calc_gtf_timing(hdisplay, vdisplay, refresh_hz))?;
    timing.width_mm = w_mm;
    timing.height_mm = h_mm;
    Some(timing)
}

// Selectable-mode Standard Timing synthesis with per-mode raster validation.
fn synthesize_standard_timing(
    hdisplay: u32,
    vdisplay: u32,
    refresh_hz: u32,
    use_cvt: bool,
    w_mm: u32,
    h_mm: u32,
) -> Option<NvkmsModeTiming> {
    if hdisplay < 320 || vdisplay < 200 || !(24..=240).contains(&refresh_hz) {
        return None;
    }
    synthesize_standard_timing_raw(hdisplay, vdisplay, refresh_hz, use_cvt, w_mm, h_mm)
        .and_then(accept_selectable_timing)
}

fn validated_edid_mode(
    mut timing: NvkmsModeTiming,
    w_mm: u32,
    h_mm: u32,
) -> Option<NvkmsModeTiming> {
    timing.width_mm = w_mm;
    timing.height_mm = h_mm;
    accept_selectable_timing(timing)
}

/// The CTA-861-G timing for `vic` when it fits the limits the other EDID timing sources are
/// held to. A code whose mode `NVKMS_IOCTL_VALIDATE_MODE_INDEX` can never accept is not
/// offered, so an EDID holding only such codes still gets the fallback list.
fn cta_vic_timing(vic: u8, w_mm: u32, h_mm: u32) -> Option<NvkmsModeTiming> {
    cta_vic_table(vic, w_mm, h_mm).and_then(accept_selectable_timing)
}

/// Exact CTA-861-G Short Video Descriptor (VIC `1..=127`, `193..=219`) timing table
/// matching stock 580.178.04 / 620.85.02 `EIA861B[]` + `RRx1kToPclk` + `NVT_TIMINGtoNvModeTimings`.
fn cta_vic_table(vic: u8, w_mm: u32, h_mm: u32) -> Option<NvkmsModeTiming> {
    cta_vic_table_with_clock(vic, false, w_mm, h_mm)
}

fn cta_vic_table_with_clock(
    vic: u8,
    exact_1khz: bool,
    w_mm: u32,
    h_mm: u32,
) -> Option<NvkmsModeTiming> {
    const POS: u32 = MODE_FLAG_PHSYNC | MODE_FLAG_PVSYNC;
    const NEG: u32 = MODE_FLAG_NHSYNC | MODE_FLAG_NVSYNC;
    const NEG_I: u32 = NEG | MODE_FLAG_INTERLACE;
    const POS_I: u32 = POS | MODE_FLAG_INTERLACE;

    // CTA-861 Tables 1 and 2. Wider 480p and 576p formats multiply every
    // horizontal interval. The high refresh variants change only the rate.
    let progressive_480 = |refresh_mhz, scale: u32| {
        (
            refresh_mhz,
            720 * scale,
            736 * scale,
            798 * scale,
            858 * scale,
            480,
            489,
            495,
            525,
            NEG,
        )
    };
    let sd_480 = |refresh_mhz, scale: u32, interlaced: bool, vfp: u32| {
        let v_scale = if interlaced { 2 } else { 1 };
        let vd = 240 * v_scale;
        let vss = (240 + vfp) * v_scale;
        let vt = if interlaced { 524 } else { 263 };
        (
            refresh_mhz,
            1440 * scale,
            1478 * scale,
            1602 * scale,
            1716 * scale,
            vd,
            vss,
            vss + 3 * v_scale,
            vt,
            if interlaced { NEG_I } else { NEG },
        )
    };
    let progressive_576 = |refresh_mhz, scale: u32| {
        // The stock 580/620 EIA861B table reports positive VSync only for VICs 29 and 30.
        let vpol = if scale == 2 {
            MODE_FLAG_PVSYNC
        } else {
            MODE_FLAG_NVSYNC
        };
        (
            refresh_mhz,
            720 * scale,
            732 * scale,
            796 * scale,
            864 * scale,
            576,
            581,
            586,
            625,
            MODE_FLAG_NHSYNC | vpol,
        )
    };
    let sd_576 = |refresh_mhz, scale: u32, interlaced: bool| {
        let v_scale = if interlaced { 2 } else { 1 };
        (
            refresh_mhz,
            1440 * scale,
            1464 * scale,
            1590 * scale,
            1728 * scale,
            288 * v_scale,
            290 * v_scale,
            293 * v_scale,
            312 * v_scale,
            if interlaced { NEG_I } else { NEG },
        )
    };
    let progressive_720 = |refresh_mhz, width, hfp, total, vtotal, flags| {
        let sync_start = width + hfp;
        (
            refresh_mhz,
            width,
            sync_start,
            sync_start + 40,
            total,
            720,
            725,
            730,
            vtotal,
            flags,
        )
    };
    // CTA-861 1080i formats with alternating half-lines share the field raster.
    let interlaced_1080 = |refresh_mhz, sync_start, total| {
        (
            refresh_mhz,
            1920,
            sync_start,
            sync_start + 44,
            total,
            1080,
            1084,
            1094,
            1124,
            POS_I,
        )
    };
    let progressive_1080 = |refresh_mhz, width, hfp, total, vtotal| {
        let sync_start = width + hfp;
        (
            refresh_mhz,
            width,
            sync_start,
            sync_start + 44,
            total,
            1080,
            1084,
            1089,
            vtotal,
            POS,
        )
    };
    // CTA-861-G tables 1 and 2: all 2160p formats share an 88-pixel HSync pulse,
    // VSync at lines 2168..2178, and positive sync polarity.
    let progressive_2160 = |refresh_mhz, width, hfp, total, vtotal| {
        let sync_start = width + hfp;
        (
            refresh_mhz,
            width,
            sync_start,
            sync_start + 88,
            total,
            2160,
            2168,
            2178,
            vtotal,
            POS,
        )
    };
    let progressive_4320 = |refresh_mhz, width, hfp, total, vtotal| {
        let sync_start = width + hfp;
        (
            refresh_mhz,
            width,
            sync_start,
            sync_start + 176,
            total,
            4320,
            4336,
            4356,
            vtotal,
            POS,
        )
    };
    // (refresh_mhz, hdisp, hss, hse, htot, vdisp, vss, vse, vtot, flags)
    let (refresh_mhz, hd, hss, hse, ht, vd, vss, vse, vt, flags) = match vic {
        1 => (59_940, 640, 656, 752, 800, 480, 490, 492, 525, NEG),
        2 | 3 => progressive_480(59_940, 1),
        4 | 69 => progressive_720(59_940, 1280, 110, 1650, 750, POS),
        5 => interlaced_1080(59_940, 2008, 2200),
        6 | 7 => sd_480(59_940, 1, true, 4),
        8 | 9 => sd_480(59_940, 1, false, 4),
        10 | 11 => sd_480(59_940, 2, true, 4),
        12 | 13 => sd_480(59_940, 2, false, 5),
        14 | 15 => progressive_480(59_940, 2),
        16 | 76 => progressive_1080(59_940, 1920, 88, 2200, 1125),
        17 | 18 => progressive_576(50_000, 1),
        19 | 68 => progressive_720(50_000, 1280, 440, 1980, 750, POS),
        20 => interlaced_1080(50_000, 2448, 2640),
        21 | 22 => sd_576(50_000, 1, true),
        23 | 24 => sd_576(50_000, 1, false),
        25 | 26 => sd_576(50_000, 2, true),
        27 | 28 => sd_576(50_000, 2, false),
        29 | 30 => progressive_576(50_000, 2),
        31 | 75 => progressive_1080(50_000, 1920, 528, 2640, 1125),
        32 | 72 => progressive_1080(23_976, 1920, 638, 2750, 1125),
        33 | 73 => progressive_1080(25_000, 1920, 528, 2640, 1125),
        34 | 74 => progressive_1080(29_970, 1920, 88, 2200, 1125),
        35 | 36 => progressive_480(59_940, 4),
        37 | 38 => progressive_576(50_000, 4),
        // VIC 39 uses two equal 625-line fields and negative vertical sync.
        39 => (
            50_000,
            1920,
            1952,
            2120,
            2304,
            1080,
            1126,
            1136,
            1250,
            MODE_FLAG_PHSYNC | MODE_FLAG_NVSYNC | MODE_FLAG_INTERLACE,
        ),
        40 => interlaced_1080(100_000, 2448, 2640),
        41 | 70 => progressive_720(100_000, 1280, 440, 1980, 750, POS),
        42 | 43 => progressive_576(100_000, 1),
        44 | 45 => sd_576(100_000, 1, true),
        46 => interlaced_1080(119_880, 2008, 2200),
        47 | 71 => progressive_720(119_880, 1280, 110, 1650, 750, POS),
        48 | 49 => progressive_480(119_880, 1),
        50 | 51 => sd_480(119_880, 1, true, 4),
        52 | 53 => progressive_576(200_000, 1),
        54 | 55 => sd_576(200_000, 1, true),
        56 | 57 => progressive_480(239_760, 1),
        58 | 59 => sd_480(239_760, 1, true, 4),
        60 | 65 => progressive_720(23_976, 1280, 1760, 3300, 750, POS),
        61 | 66 => progressive_720(25_000, 1280, 2420, 3960, 750, POS),
        // Stock 580/620 EIA861B encodes negative HSync on VIC 62 and positive on VIC 67.
        62 => progressive_720(
            29_970,
            1280,
            1760,
            3300,
            750,
            MODE_FLAG_NHSYNC | MODE_FLAG_PVSYNC,
        ),
        63 | 78 => progressive_1080(119_880, 1920, 88, 2200, 1125),
        64 | 77 => progressive_1080(100_000, 1920, 528, 2640, 1125),
        67 => progressive_720(29_970, 1280, 1760, 3300, 750, POS),
        79 => progressive_720(23_976, 1680, 1360, 3300, 750, POS),
        80 => progressive_720(25_000, 1680, 1228, 3168, 750, POS),
        81 => progressive_720(29_970, 1680, 700, 2640, 750, POS),
        82 => progressive_720(50_000, 1680, 260, 2200, 750, POS),
        83 => progressive_720(59_940, 1680, 260, 2200, 750, POS),
        84 => progressive_720(100_000, 1680, 60, 2000, 825, POS),
        85 => progressive_720(119_880, 1680, 60, 2000, 825, POS),
        86 => progressive_1080(23_976, 2560, 998, 3750, 1100),
        87 => progressive_1080(25_000, 2560, 448, 3200, 1125),
        88 => progressive_1080(29_970, 2560, 768, 3520, 1125),
        89 => progressive_1080(50_000, 2560, 548, 3300, 1125),
        90 => progressive_1080(59_940, 2560, 248, 3000, 1100),
        91 => progressive_1080(100_000, 2560, 218, 2970, 1250),
        92 => progressive_1080(119_880, 2560, 548, 3300, 1250),
        93 | 103 => progressive_2160(23_976, 3840, 1276, 5500, 2250),
        94 | 104 => progressive_2160(25_000, 3840, 1056, 5280, 2250),
        95 | 105 => progressive_2160(29_970, 3840, 176, 4400, 2250),
        96 | 106 => progressive_2160(50_000, 3840, 1056, 5280, 2250),
        97 | 107 => progressive_2160(59_940, 3840, 176, 4400, 2250),
        98 => progressive_2160(23_976, 4096, 1020, 5500, 2250),
        99 => progressive_2160(25_000, 4096, 968, 5280, 2250),
        100 => progressive_2160(29_970, 4096, 88, 4400, 2250),
        101 => progressive_2160(50_000, 4096, 968, 5280, 2250),
        102 => progressive_2160(59_940, 4096, 88, 4400, 2250),
        108 | 109 => progressive_720(47_950, 1280, 960, 2500, 750, POS),
        110 => progressive_720(47_950, 1680, 810, 2750, 750, POS),
        111 | 112 => progressive_1080(47_950, 1920, 638, 2750, 1125),
        113 => progressive_1080(47_950, 2560, 998, 3750, 1100),
        114 | 116 => progressive_2160(47_950, 3840, 1276, 5500, 2250),
        115 => progressive_2160(47_950, 4096, 1020, 5500, 2250),
        117 | 119 => progressive_2160(100_000, 3840, 1056, 5280, 2250),
        118 | 120 => progressive_2160(119_880, 3840, 176, 4400, 2250),
        121 => progressive_2160(23_976, 5120, 1996, 7500, 2200),
        122 => progressive_2160(25_000, 5120, 1696, 7200, 2200),
        123 => progressive_2160(29_970, 5120, 664, 6000, 2200),
        124 => progressive_2160(47_950, 5120, 746, 6250, 2475),
        125 => progressive_2160(50_000, 5120, 1096, 6600, 2250),
        126 => progressive_2160(59_940, 5120, 164, 5500, 2250),
        127 => progressive_2160(100_000, 5120, 1096, 6600, 2250),
        // Stock 580/620 EIA861B uses exact 120.000 Hz (not 119.880 Hz) for VIC 193.
        193 => progressive_2160(120_000, 5120, 164, 5500, 2250),
        194 | 202 => progressive_4320(23_976, 7680, 2552, 11_000, 4500),
        195 | 203 => progressive_4320(25_000, 7680, 2352, 10_800, 4400),
        196 | 204 => progressive_4320(29_970, 7680, 552, 9000, 4400),
        197 | 205 => progressive_4320(47_950, 7680, 2552, 11_000, 4500),
        198 | 206 => progressive_4320(50_000, 7680, 2352, 10_800, 4400),
        199 | 207 => progressive_4320(59_940, 7680, 552, 9000, 4400),
        200 | 208 => progressive_4320(100_000, 7680, 2112, 10_560, 4500),
        201 | 209 => progressive_4320(119_880, 7680, 352, 8800, 4500),
        210 => progressive_4320(23_976, 10_240, 1492, 12_500, 4950),
        211 => progressive_4320(25_000, 10_240, 2492, 13_500, 4400),
        212 => progressive_4320(29_970, 10_240, 288, 11_000, 4500),
        213 => progressive_4320(47_950, 10_240, 1492, 12_500, 4950),
        214 => progressive_4320(50_000, 10_240, 2492, 13_500, 4400),
        215 => progressive_4320(59_940, 10_240, 288, 11_000, 4500),
        216 => progressive_4320(100_000, 10_240, 2192, 13_200, 4500),
        217 => progressive_4320(119_880, 10_240, 288, 11_000, 4500),
        218 => progressive_2160(100_000, 4096, 800, 5280, 2250),
        219 => progressive_2160(119_880, 4096, 88, 4400, 2250),
        _ => return None,
    };
    // For interlaced SVDs the stock converter reports twice the integer field
    // total. Its clock calculation includes one extra line across both fields,
    // including for VIC 39. The reply retains the table's field rate.
    let interlaced = flags & MODE_FLAG_INTERLACE != 0;
    let fields = if interlaced { 2u64 } else { 1u64 };
    let frame_pixels = u64::from(ht) * u64::from(vt + u32::from(interlaced));
    let pixel_clock_khz = if exact_1khz {
        // Stock RRx1kToPclk1khz (nvt_util.c:358-363), used by parse861bShortYuv420Timing.
        let divisor = 1_000_000 * fields;
        ((frame_pixels * u64::from(refresh_mhz) + divisor / 2) / divisor) as u32
    } else {
        // Stock RRx1kToPclk * 10 (nvt_util.c:351-356), used by parse861bShortTiming / HDMI VSDB.
        let divisor = 10_000_000 * fields;
        (((frame_pixels * u64::from(refresh_mhz) + divisor / 2) / divisor) * 10) as u32
    };
    Some(NvkmsModeTiming {
        pixel_clock_khz,
        hdisplay: hd,
        hsync_start: hss,
        hsync_end: hse,
        htotal: ht,
        vdisplay: vd,
        vsync_start: vss,
        vsync_end: vse,
        vtotal: vt,
        flags,
        width_mm: w_mm,
        height_mm: h_mm,
        image_size_mm: [0; 2],
        refresh_mhz,
        preferred: 0,
        source: MODE_SOURCE_EDID,
        cta_vic: 0,
        pad: 0,
    })
}

/// Whether the bytes of an EDID block add up to 0.
fn edid_block_intact(block: &[u8; 128]) -> bool {
    block.iter().fold(0u8, |sum, &b| sum.wrapping_add(b)) == 0
}

/// One data block of a CTA-861 extension: `len` is what its header says, `data` what the collection holds of it.
struct CtaDataBlock<'a> {
    tag: u8,
    len: usize,
    data: &'a [u8],
}

/// The data blocks of a CTA-861 extension (bytes 4 up to its first timing). 580.178.04 `_nv002493kms` enters the
/// data-block decoder only for CTA revision >= 3; older revisions keep only their detailed timings.
fn cta_data_blocks(block: &[u8; 128]) -> impl Iterator<Item = CtaDataBlock<'_>> {
    let end = if block[1] >= 3 {
        usize::from(block[2]).min(127)
    } else {
        0
    };
    let mut rest = block.get(4..end).unwrap_or_default();
    core::iter::from_fn(move || {
        let (&header, tail) = rest.split_first()?;
        let len = usize::from(header & 0x1f);
        let (data, next) = tail.split_at(len.min(tail.len()));
        rest = next;
        Some(CtaDataBlock {
            tag: header >> 5,
            len,
            data,
        })
    })
}

/// Whether the display's first HDMI vendor block says that it takes 30 bits per pixel (`DC_30bit`; 615.71.09
/// `GetHDMISupportCap`, `nvkms-hdmi.c`). Stock's parser drops a block that says it is longer than the collection by
/// more than one byte (`parseCta861DataBlockInfo`, `nvt_edidext_861.c`).
fn hdmi_deep_color_30(edid: &[u8]) -> bool {
    let (blocks, _) = edid.as_chunks::<128>();
    let Some((base, extensions)) = blocks.split_first() else {
        return false;
    };
    let count = usize::from(base[126]).min(extensions.len());
    for blk in &extensions[..count] {
        if blk[0] != 0x02 || !edid_block_intact(blk) {
            continue;
        }
        for block in cta_data_blocks(blk) {
            if block.len <= block.data.len() + 1
                && block.tag == 3
                && matches!(block.data, [0x03, 0x0c, 0x00, ..])
            {
                return block.data.get(5).is_some_and(|caps| caps & 0x10 != 0);
            }
        }
    }
    false
}

/// The most bits per component of an RGB output that the display takes, of the depths 6, 8 and 10 (`rgb444.maxBpc` of
/// 615.71.09 `nvDpyGetOutputColorFormatInfo`, `nvkms-dpy.c`). `dp`: its signal is DisplayPort.
fn max_rgb_bpc(edid: &[u8], dp: bool) -> u32 {
    if !edid_base_block_valid(edid) {
        return 8;
    }
    let deep = if hdmi_deep_color_30(edid) { 10 } else { 8 };
    if !dp {
        return deep;
    }
    let input = edid[20];
    if input & 0x80 == 0 || (edid[18], edid[19]) < (1, 4) {
        return 8;
    }
    // an adapter from DisplayPort to HDMI (interface HDMI-a or HDMI-b)
    if matches!(input & 0xf, 2 | 3) && deep == 8 {
        return 8;
    }
    match input >> 4 & 7 {
        3..=6 => 10,
        2 => 8,
        // 6 bits, or a depth the EDID does not tell, which stock takes for less than 8 too
        _ => 6,
    }
}

/// The output depth that `struct NvKmsDpyOutputColorParams` of a 615 or later client asks for: `format` at 0,
/// `formatSpecified` at 4, `bpc` at 8, `bpcSpecified` at 12. `Ok(None)`: it names no depth. An error: the output cannot
/// have that color (615.71.09 `GetDpyOutputColor` and `ValidateDpyOutputColor`, `nvkms-modepool.c`): the display does
/// not take the depth, or it is not one of nvdriver's outputs, which are RGB with 8 or 10 bits (stock divergence
/// SD-3536). So RGB without a depth is an error too on a display that takes 6 bits only.
pub fn requested_output_bpc(edid: &[u8], dp: bool, color: &[u8; 16]) -> Result<Option<u32>, i32> {
    const FORMAT_RGB: u32 = 0;
    let max = max_rgb_bpc(edid, dp);
    if color[4] != 0 && (crate::le::idx::u32(color, 0) != FORMAT_RGB || max < 8) {
        return Err(EINVAL);
    }
    if color[12] == 0 {
        return Ok(None);
    }
    match crate::le::idx::u32(color, 8) {
        bpc @ (8 | 10) if bpc <= max => Ok(Some(bpc)),
        _ => Err(EINVAL),
    }
}

// CTA-861-G 8-bit VIC normalization (`NVT_GET_CTA_8BIT_VIC`, `nvtiming.h:562`):
// values <= 192 mask off the native flag bit 7; 193..=255 keep all 8 bits.
fn cta_8bit_vic(svd: u8) -> u8 {
    if svd <= 192 {
        svd & 0x7f
    } else {
        svd
    }
}

// HDMI 1.4b VSDB extended video codes 1..=4 share these CTA rasters.
// HDMI VIC 4 uses the integer 24 Hz clock for the same raster as CTA VIC 98.
const HDMI_TO_CTA: [u8; 4] = [95, 94, 93, 98];

fn hdmi_code_to_cta_vic(code: u8) -> Option<u8> {
    HDMI_TO_CTA.get(usize::from(code.wrapping_sub(1))).copied()
}

fn hdmi_vic_timing(vic: u8, selectable: bool, w_mm: u32, h_mm: u32) -> Option<NvkmsModeTiming> {
    let mut mode = if selectable {
        cta_vic_timing(vic, w_mm, h_mm)?
    } else {
        cta_vic_table_with_clock(vic, false, w_mm, h_mm)?
    };
    if vic == 98 {
        mode.pixel_clock_khz = 297_000;
        mode.refresh_mhz = 24_000;
    }
    Some(mode)
}

fn hdmi_vsdb_vic_slice(payload: &[u8]) -> &[u8] {
    // HDMI Licensing OUI, physical address, capabilities, TMDS clock and flags.
    let [0x03, 0x0c, 0x00, _, _, _, _, flags, rest @ ..] = payload else {
        return &[];
    };
    if flags & 0x20 == 0 {
        return &[];
    }
    // Interlaced latency fields can only follow the progressive pair.
    let latency_bytes = match flags & 0xc0 {
        0xc0 => 4,
        0x80 => 2,
        _ => 0,
    };
    let Some([_, lengths, data @ ..]) = rest.get(latency_bytes..) else {
        return &[];
    };
    // HDMI_VIC_LEN occupies the top three bits. Ignore any following 3D data.
    data.get(..usize::from(lengths >> 5)).unwrap_or(&[])
}

fn record_hdmi_vics(payload: &[u8], order: &mut [u8; HDMI_TO_CTA.len()]) {
    for &code in hdmi_vsdb_vic_slice(payload) {
        let Some(vic) = hdmi_code_to_cta_vic(code) else {
            continue;
        };
        // 580.178.04 _nv003348kms moves each HDMI timing to the front.
        // Keep only its first occurrence in that reversed order.
        let mut next = vic;
        for slot in order.iter_mut() {
            core::mem::swap(slot, &mut next);
            if next == vic || next == 0 {
                break;
            }
        }
    }
}

/// Fingerprint the raster and the reported rate used by NVKMS vertical range validation.
fn mode_timing_hash(m: &NvkmsModeTiming) -> u64 {
    let fields = [
        m.pixel_clock_khz,
        m.hdisplay,
        m.hsync_start,
        m.hsync_end,
        m.htotal,
        m.vdisplay,
        m.vsync_start,
        m.vsync_end,
        m.vtotal,
        m.flags,
    ];
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < fields.len() {
        let mut shift = 0u32;
        while shift < 32 {
            h ^= ((fields[i] >> shift) & 0xff) as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
            shift += 8;
        }
        i += 1;
    }
    // A fixed raster can have distinct reported rates after pixel-clock rounding.
    h ^ u64::from(m.refresh_mhz)
}

const MODE_BATCH: usize = 48;
// A base descriptor contains one DTD or up to six standard timings. Each
// CTA or DisplayID 1.x extension holds at most six detailed timings. Stock
// stages up to 128 DisplayID 2.x records across all sections before dedup.
// visit() offers each one-byte CTA VIC at most once, plus four HDMI codes
// per retained CTA extension.
const BASE_OFFERS: usize = 4 * 6 + 8 + ESTABLISHED_DMT.len();
const MAX_VIDEO_CODES: usize = 256 + 2 * HDMI_TO_CTA.len();
const MAX_DISPLAYID2_TIMINGS: usize = 128;
const MAX_OFFERS: usize =
    BASE_OFFERS + 6 * u8::MAX as usize + MAX_VIDEO_CODES + MAX_DISPLAYID2_TIMINGS;

fn batch_contains(keys: &[u64], clocks: &[u32], key: u64, clock: u32) -> bool {
    // The original selector cached fingerprints for the first 48 modes and
    // compared both the clock and the fingerprint for subsequent modes.
    if clocks.is_empty() {
        return keys.contains(&key);
    }
    keys.iter()
        .zip(clocks)
        .any(|(&previous, &pixel_clock)| previous == key && pixel_clock == clock)
}

/// Raw DisplayID Type I / Type VII 20-byte raster decoder matching stock
/// `parseDisplayIdTiming1Descriptor` (`nvt_edidext_displayid.c:515-565`) and
/// `parseDisplayId20Timing7Descriptor` (`nvt_displayid20.c:1542-1647`), narrowing raster
/// totals to stock `NvU16` widths (`nvtiming.h:175-190`) before enforcing stock's
/// `HTotal >= HVisible + HFrontPorch + HSyncWidth` check.
fn displayid_detailed_timing_raw(
    d: &[u8; 20],
    clock_unit: u32,
    revision: u8,
    w_mm: u32,
    h_mm: u32,
) -> Option<NvkmsModeTiming> {
    let word16 = |lo: u8, hi: u8| crate::le::idx::u16(&[lo, hi], 0).wrapping_add(1);
    let clock =
        ((u32::from(d[0]) | (u32::from(d[1]) << 8) | (u32::from(d[2]) << 16)) + 1) * clock_unit;
    let hdisplay = word16(d[4], d[5]);
    let htotal = hdisplay.wrapping_add(word16(d[6], d[7]));
    let hsync_start = u32::from(hdisplay) + u32::from(word16(d[8], d[9] & 0x7f));
    let hsync_end = hsync_start + u32::from(word16(d[10], d[11]));
    if u32::from(htotal) < hsync_end {
        return None;
    }
    let vdisplay = word16(d[12], d[13]);
    let vtotal = vdisplay.wrapping_add(word16(d[14], d[15]));
    let vsync_start = u32::from(vdisplay) + u32::from(word16(d[16], d[17] & 0x7f));
    let hpol = if d[9] & 0x80 != 0 {
        MODE_FLAG_PHSYNC
    } else {
        MODE_FLAG_NHSYNC
    };
    let vpol = if d[17] & 0x80 != 0 {
        MODE_FLAG_PVSYNC
    } else {
        MODE_FLAG_NVSYNC
    };
    let scan = if d[3] & 0x10 != 0 {
        MODE_FLAG_INTERLACE
    } else {
        0
    };
    let mut timing = NvkmsModeTiming {
        width_mm: w_mm,
        height_mm: h_mm,
        // Type VII revision 2 reuses bit 7 for YCbCr 4:2:0 support.
        preferred: u8::from(revision < 2 && d[3] & 0x80 != 0),
        ..detailed_raster(
            clock,
            [
                u32::from(hdisplay),
                hsync_start,
                hsync_end,
                u32::from(htotal),
            ],
            [
                u32::from(vdisplay),
                vsync_start,
                vsync_start + u32::from(word16(d[18], d[19])),
                u32::from(vtotal),
            ],
            hpol | vpol | scan,
        )
    };
    if scan != 0 {
        // Stock NvTiming_CalcRRx1k (`nvt_util.c:255-266`) forms HTotal * (2 * VTotal + 1)
        // in NvU32 with a zero guard before rounded 64-bit division (`axb_div_c_64`).
        let denom = u32::from(htotal).wrapping_mul(u32::from(vtotal) * 2 + 1);
        timing.refresh_mhz = if denom != 0 {
            let num = (u64::from(clock) * 2) * 1_000_000;
            ((num + u64::from(denom) / 2) / u64::from(denom)) as u32
        } else {
            0
        };
    }
    Some(timing)
}

/// Applies selectable-mode filtering (stereo exclusion and raster limits) to a
/// raw-decoded DisplayID Type I / Type VII timing.
fn filter_selectable_displayid_detailed(
    d: &[u8; 20],
    raw: NvkmsModeTiming,
) -> Option<NvkmsModeTiming> {
    // Both R580 DisplayID decoders read the field scan flag from bit 4.
    // Keep stereo outside the selectable enumeration path.
    if d[3] & 0x60 != 0 {
        return None;
    }
    accept_selectable_timing(raw)
}

/// DisplayID Type I and Type VII share the 20-byte raster layout. Type I
/// clocks count 10 kHz units and Type VII clocks count 1 kHz units.
#[cfg(test)]
fn displayid_detailed_timing(
    d: &[u8; 20],
    clock_unit: u32,
    revision: u8,
    w_mm: u32,
    h_mm: u32,
) -> Option<NvkmsModeTiming> {
    displayid_detailed_timing_raw(d, clock_unit, revision, w_mm, h_mm)
        .and_then(|raw| filter_selectable_displayid_detailed(d, raw))
}

/// Frames a DisplayID section inside a 128-byte EDID extension block.
/// When `check_checksum` is true (cmd-7 enumeration and DisplayID 2.0 limits), enforces
/// `5 + section_bytes < 127` and a zero sum over `blk[1..=end]`. When false (DisplayID 1.3
/// limits, `nvt_edidext_displayid.c:222`), enforces `section_bytes <= 122` (`end <= 127`).
fn displayid_section_payload(blk: &[u8; 128], check_checksum: bool) -> Option<&[u8]> {
    let end = 5 + usize::from(blk[2]);
    if check_checksum {
        if end >= 127 || blk[1..=end].iter().fold(0u8, |a, &b| a.wrapping_add(b)) != 0 {
            return None;
        }
    } else if end > 127 {
        return None;
    }
    Some(&blk[5..end])
}

// DisplayID 2.x Type IX and X share the first six bytes. In Type X,
// byte 7 extends the refresh field and supplies RB3 blanking adjustments.
// Byte 8 selects a shorter minimum blanking interval for RB2 and RB3.
fn displayid_formula_timing(d: &[u8], type_x: bool) -> Option<NvkmsModeTiming> {
    let formula = d[0] & 7;
    let extra = u32::from(d.get(6).copied().unwrap_or(0));
    let alternate = d.get(7).is_some_and(|b| b & 1 != 0);
    let width = u32::from(crate::le::idx::u16(d, 1)) + 1;
    let h = u32::from(crate::le::idx::u16(d, 3)) + 1;
    let rate = u32::from(d[5]) + ((extra & 3) << 8) + 1;
    match formula {
        // An explicit CVT / RB1 request bypasses DMT lookup and reuses
        // stock NvTiming_CalcCVT / NvTiming_CalcCVT_RB (which enforce
        // `cvt_inputs_valid()` before 8-pixel alignment and compute
        // `_nv002437kms` split-word refresh division via `stock_axb_div_c()`).
        0 => calc_cvt_timing(width, h, rate, false),
        1 => calc_cvt_timing(width, h, rate, true),
        // RB2 preserves a width between character cell boundaries.
        2 => {
            if !cvt_inputs_valid(width, h, rate) {
                return None;
            }
            cvt_reduced_blanking(width, h, rate, d[0], extra, alternate)
        }
        3 if type_x => cvt_reduced_blanking(width & !7, h, rate, d[0], extra, alternate),
        _ => None,
    }
}

fn cvt_reduced_blanking(
    w: u32,
    h: u32,
    rate: u32,
    options: u8,
    extra: u32,
    alternate: bool,
) -> Option<NvkmsModeTiming> {
    // CVT RB2 and RB3 reduced blanking (RB1 shares `calc_cvt_timing(..., true)`).
    // At most 1024 Hz and 705 us of blanking leave a positive active interval.
    // RB2 counts individual microseconds and pixels with 32-bit products; RB3 uses wide products.
    // Both reject totals that cannot fit the stock timing record.
    let totals = |hblank, vblank| {
        let ht = w + hblank;
        let vt = h + vblank;
        (ht <= u32::from(u16::MAX) && vt <= u32::from(u16::MAX)).then_some((ht, vt))
    };
    let (htotal, hfront, vtotal, vstart, vsync, clock) = match options & 7 {
        2 => {
            let blank = rate * if alternate { 300 } else { 460 };
            let vblank = (h.wrapping_mul(blank) / (1_000_000 - blank) + 1).max(15);
            let (ht, vt) = totals(80, vblank)?;
            // The 1000/1001 option scales the clock after computing totals.
            let divisor = if options & 0x10 != 0 { 1001 } else { 1000 };
            let clock = (rate * vt).wrapping_mul(ht) / divisor;
            (ht, 8, vt, vt - 14, 8, clock)
        }
        3 if h.is_multiple_of(8) => {
            // RB3 repurposes bit 4 to select the wider blanking range.
            let delta = (extra >> 2) & 7;
            let hblank = match (options & 0x10 != 0, delta) {
                (false, _) => 80 + delta * 8,
                (true, 0..=5) => 160 + delta * 8,
                (true, _) => 160 - (delta - 5) * 8,
            };
            let increment = u64::from(extra >> 5);
            let us = if alternate {
                300 + 20 * increment
            } else {
                460 + 35 * increment
            };
            // Apply the 350 ppm adjustment before rounding up blank lines.
            let adjusted = u64::from(rate) * 1_000_350;
            let blank = adjusted * us;
            let lines = (u64::from(h) * blank).div_ceil(1_000_000_000_000 - blank) as u32;
            let (ht, vt) = totals(hblank, lines.max(15))?;
            let back = if options & 8 != 0 {
                (lines / 2).min(vt - h - 9)
            } else {
                6
            };
            let hz = adjusted * u64::from(ht) * u64::from(vt) / 1_000_000;
            (ht, 8, vt, vt - back - 8, 8, hz.div_ceil(1000) as u32)
        }
        _ => return None,
    };
    Some(edid_raster(
        clock,
        [w, w + hfront, w + hfront + 32, htotal],
        [h, vstart, vstart + vsync, vtotal],
        MODE_FLAG_PHSYNC | MODE_FLAG_NVSYNC,
    ))
}

fn offer_displayid_modes(
    blk: &[u8; 128],
    remaining_v2: &mut usize,
    w_mm: u32,
    h_mm: u32,
    offer: &mut impl FnMut(NvkmsModeTiming) -> bool,
) -> bool {
    let Some(mut payload) = displayid_section_payload(blk, true) else {
        return false;
    };
    let version = blk[1] >> 4;
    while let [tag, revision, len, rest @ ..] = payload {
        let Some((data, next)) = rest.split_at_checked(usize::from(*len)) else {
            break;
        };
        payload = next;
        // _nv003328kms and _nv003322kms count complete formula records,
        // ignoring a partial final record.
        let (stride, limit) = match (version, *tag) {
            (1, 0x03) => (20, 6),
            (2, 0..=0x1f) => break, // Padding or invalid DisplayID 2.x block.
            (2, 0x22) if revision & 0x70 == 0 => (20, 6),
            // Accept Type IX and X in short payloads too (stock divergence SD-3857).
            (2, 0x24) => (6, 10),
            (2, 0x2a) => match (revision >> 4) & 7 {
                0 => (6, 18),
                1 => (7, 16),
                2 => (8, 14),
                _ => continue,
            },
            _ => continue,
        };
        let records = data.chunks_exact(stride);
        if stride == 20 {
            if !records.remainder().is_empty() {
                continue;
            }
        } else if records.len() > limit {
            // Stock stops in a full payload. In a short one, skip just this
            // block so a following detailed timing remains visible.
            if blk[2] == 121 {
                break;
            }
            continue;
        }
        for d in records {
            if version == 2 && *remaining_v2 == 0 {
                return false;
            }
            let mode = if let Some(record) = d.first_chunk::<20>() {
                let unit = if version == 1 { 10 } else { 1 };
                let Some(raw) =
                    displayid_detailed_timing_raw(record, unit, revision & 7, w_mm, h_mm)
                else {
                    continue;
                };
                // Stock stages any raw-valid Type VII record (including stereo,
                // empty back porch, or over-limit rasters) into the 128-slot
                // DisplayID 2.x budget before applying selectable-mode filters.
                filter_selectable_displayid_detailed(record, raw)
            } else {
                let Some(timing) = displayid_formula_timing(d, *tag == 0x2a) else {
                    continue;
                };
                validated_edid_mode(timing, w_mm, h_mm)
            };
            // Stock stages a decoded record before applying KMS limits
            // and before collapsing duplicate modes.
            if version == 2 {
                *remaining_v2 -= 1;
            }
            if let Some(m) = mode
                && offer(m)
            {
                return true;
            }
        }
    }
    false
}

/// Enumerates EDID modes (base DTDs, CTA and DisplayID extension timings, Standard Timings,
/// Established Timings, HDMI vendor timings, and VESA fallback) and writes mode `mode_index` into `out`.
///
/// Returns:
/// - `0` when `mode_index` is valid and written into `out`
/// - `1` when `mode_index >= total_modes` (`end = true` in `NVKMS_IOCTL_VALIDATE_MODE_INDEX`)
pub fn validate_mode_index_from_edid(
    edid: &[u8],
    mode_index: u32,
    out: &mut NvkmsModeTiming,
) -> i32 {
    select_edid_mode(edid, mode_index, out, Preference::Monitor)
}

/// Like [`validate_mode_index_from_edid`], with the command 7 `preferredMode` flag.
pub fn validate_mode_index_for_reply(
    edid: &[u8],
    mode_index: u32,
    out: &mut NvkmsModeTiming,
) -> i32 {
    select_edid_mode(edid, mode_index, out, Preference::Indexed)
}

#[derive(Clone, Copy)]
enum Preference {
    Monitor,
    Indexed,
}

fn select_edid_mode(
    edid: &[u8],
    mode_index: u32,
    out: &mut NvkmsModeTiming,
    preference: Preference,
) -> i32 {
    // The fallback list is fixed and its five timings are distinct.
    fn fallback(index: u32, out: &mut NvkmsModeTiming) -> i32 {
        if let Some(mode) = FALLBACK_MODES.get(index as usize) {
            *out = *mode;
            0
        } else {
            1
        }
    }
    let Some(timings) = EdidTimings::from_edid(edid) else {
        return fallback(mode_index, out);
    };
    if mode_index >= BASE_MODE_SLOTS && mode_index >= timings.upper_bound() {
        return 1;
    }
    // A target in the first batch can never require a second pass.
    let count = if mode_index < MODE_BATCH as u32 {
        timings.select::<MODE_BATCH, 0>(mode_index, out, preference, &mut [], &mut [])
    } else {
        let mut duplicates = [core::hint::black_box(0u64); MAX_OFFERS.div_ceil(64)];
        let mut clocks = [core::hint::black_box(0u32); MODE_BATCH];
        timings.select::<MODE_BATCH, _>(mode_index, out, preference, &mut duplicates, &mut clocks)
    };
    if count == 0 {
        return fallback(mode_index, out);
    }
    i32::from(mode_index >= count)
}

// Four base DTDs, eight standard timings and the supported established timings.
const BASE_MODE_SLOTS: u32 = 4 + 8 + ESTABLISHED_DMT.len() as u32;

struct EdidTimings<'a> {
    base: &'a [u8; 128],
    extensions: &'a [[u8; 128]],
}

fn decode_standard_timing(
    b0: u8,
    b1: u8,
    edid: &[u8; 128],
    w_mm: u32,
    h_mm: u32,
    filter_mode: bool,
) -> Option<NvkmsModeTiming> {
    let h = ((b0 as u32) + 31) * 8;
    let v = match (b1 >> 6) & 0x3 {
        // VESA E-EDID Table 3.19: code 00 meant 1:1 before EDID 1.3.
        0 if edid[18] == 1 && edid[19] < 3 => h,
        0 => (h * 10) / 16,
        1 => (h * 3) / 4,
        2 => (h * 4) / 5,
        _ => (h * 9) / 16,
    };
    let refresh = ((b1 & 0x3f) as u32) + 60;
    if filter_mode {
        synthesize_standard_timing(h, v, refresh, edid[19] >= 4, w_mm, h_mm)
    } else {
        synthesize_standard_timing_raw(h, v, refresh, edid[19] >= 4, w_mm, h_mm)
    }
}

impl<'a> EdidTimings<'a> {
    fn from_edid(edid: &'a [u8]) -> Option<Self> {
        if !edid_base_block_valid(edid) {
            return None;
        }
        let (blocks, _) = edid.as_chunks::<128>();
        let ext_blocks = usize::from(edid[126]).min(blocks.len() - 1);
        Some(Self {
            base: &blocks[0],
            extensions: &blocks[1..1 + ext_blocks],
        })
    }

    // E-EDID 1.1 and later can use a base descriptor for six additional
    // standard timings in place of one DTD (tag FAh, E-EDID section 3.10.3).
    fn additional_standard_descriptors(&self) -> impl Iterator<Item = &[u8; 18]> {
        self.base[54..126]
            .as_chunks::<18>()
            .0
            .iter()
            .filter(|d| self.base[18] == 1 && self.base[19] >= 1 && d[..5] == [0, 0, 0, 0xfa, 0])
    }

    fn upper_bound(&self) -> u32 {
        // Each additional descriptor occupies a DTD slot and can supply six modes.
        let mut upper = BASE_MODE_SLOTS + 5 * self.additional_standard_descriptors().count() as u32;
        let mut video_bytes = 0;
        for blk in self.extensions {
            if blk[0] == 0x02 {
                let start = u32::from(blk[2]).min(127);
                if start >= 4 {
                    // Counting headers and invalid video codes can only overestimate.
                    video_bytes += start - 4;
                    upper += (127 - start) / 18;
                }
            } else if blk[0] == 0x70 {
                // Each section needs a three-byte block header. DisplayID
                // 2.x can pack up to 19 six-byte formula records.
                let stride = if blk[1] >> 4 == 2 { 6 } else { 20 };
                upper += u32::from(blk[2].min(121).saturating_sub(3)) / stride;
            }
        }
        upper + video_bytes.min(MAX_VIDEO_CODES as u32)
    }

    fn visit(&self, emit: impl FnMut(NvkmsModeTiming) -> bool) -> bool {
        self.visit_with_preference(Preference::Monitor, emit)
    }

    // Each pass consumes 48 distinct timings or finishes the lookup. Mark
    // later occurrences of that batch by ordinal so subsequent passes can
    // skip them. At the kernel entry (2,048 bytes, 15 extensions), at most
    // BASE_OFFERS + 15 * 6 + 264 + 128 = 526 candidates need at most 11 passes.
    // This also bounds end-of-list lookups and candidates later rejected by KMS.
    #[inline(never)]
    fn select<const BATCH: usize, const WORDS: usize>(
        &self,
        target: u32,
        out: &mut NvkmsModeTiming,
        preference: Preference,
        duplicates: &mut [u64; WORDS],
        clocks: &mut [u32],
    ) -> u32 {
        // Only the occupied prefix is read. An opaque fill avoids a kernel memset.
        let mut keys = [core::hint::black_box(0u64); BATCH];
        let mut count = 0;
        let mut start = 0;
        loop {
            let mut used = 0;
            let mut ordinal = 0;
            let mut next = None;
            let consider = |mode: NvkmsModeTiming| {
                let i = ordinal;
                ordinal += 1;
                let bit = 1u64 << (i % 64);
                if i < start || (WORDS != 0 && duplicates[i / 64] & bit != 0) {
                    return false;
                }
                let key = mode_timing_hash(&mode);
                let previous_clocks = if WORDS == 0 || start == 0 {
                    &[]
                } else {
                    &clocks[..used]
                };
                if batch_contains(&keys[..used], previous_clocks, key, mode.pixel_clock_khz) {
                    if WORDS != 0 {
                        duplicates[i / 64] |= bit;
                    }
                    return false;
                }
                if WORDS != 0 && used == BATCH {
                    next.get_or_insert(i);
                    return false;
                }
                keys[used] = key;
                if WORDS != 0 && start != 0 {
                    clocks[used] = mode.pixel_clock_khz;
                }
                used += 1;
                count += 1;
                if count - 1 == target {
                    *out = mode;
                    return true;
                }
                false
            };
            let found = match preference {
                Preference::Monitor => self.visit(consider),
                Preference::Indexed => self.visit_with_preference(Preference::Indexed, consider),
            };
            if found {
                return count;
            }
            let Some(first_remaining) = next else {
                return count;
            };
            start = first_remaining;
        }
    }

    // Visit detailed and standard timings in source order for cmd-7 enumeration.
    // A repeated short video code always decodes to the same timing for this monitor.
    // Keep the extension parser's scratch space out of select's 48-entry key array frame.
    #[inline(never)]
    fn visit_with_preference(
        &self,
        preference: Preference,
        mut emit: impl FnMut(NvkmsModeTiming) -> bool,
    ) -> bool {
        #[cfg(test)]
        tests::TIMING_VISITS.set(tests::TIMING_VISITS.get() + 1);
        let mut ordinary = false;
        let edid = self.base;
        let preferred_feature = edid[24] & 0x02 != 0;
        let mut offer_edid = |mut mode: NvkmsModeTiming, first_base_dtd: bool| {
            ordinary = true;
            // Established timings may reuse a VESA raster from FALLBACK_MODES.
            mode.source = MODE_SOURCE_EDID;
            // 580 _nv003280kms and 620 nvValidateModeIndex check the physical
            // DTD sequence and feature bit even on EDID 1.4. DisplayID's own
            // preference is separate from preferredMode in command 7.
            if matches!(preference, Preference::Indexed) {
                mode.preferred = u8::from(first_base_dtd && preferred_feature);
            }
            emit(mode)
        };
        // E-EDID 1.4 Table 3.12: a single nonzero byte encodes an aspect ratio.
        let (w_mm, h_mm) = match (edid[21], edid[22]) {
            (0, _) | (_, 0) => (0, 0),
            (w, h) => (u32::from(w) * 10, u32::from(h) * 10),
        };

        // 1. Base-block Detailed Timing Descriptors (4 slots at bytes 54..126).
        // Before EDID 1.4, feature byte bit 1 marked the first DTD as preferred.
        // In 1.4 the first DTD is preferred and the bit describes its native format.
        let preferred_dtd = edid[19] >= 4 || preferred_feature;
        let mut slot = 0usize;
        while slot < 4 {
            let off = 54 + slot * 18;
            let first = slot == 0;
            if let Some(m) = parse_dtd(&edid[off..off + 18], w_mm, h_mm, first && preferred_dtd)
                && offer_edid(m, first)
            {
                return true;
            }
            slot += 1;
        }
        let mut offer = |mode| offer_edid(mode, false);

        // 2. CTA and DisplayID timings in extension order.
        let mut seen_vics = [0u64; 4];
        // 580.178.04 _nv000681kms and _nv002498kms retain the first and
        // last CTA collections, each with up to four vendor-specific blocks.
        let mut hdmi = [[0; HDMI_TO_CTA.len()]; 2];
        let mut hdmi_slot = 0;
        let mut remaining_v2 = MAX_DISPLAYID2_TIMINGS;
        for blk in self.extensions {
            let intact = edid_block_intact(blk);
            if intact
                && blk[0] == 0x70
                && offer_displayid_modes(blk, &mut remaining_v2, w_mm, h_mm, &mut offer)
            {
                return true;
            }
            if intact && blk[0] == 0x02 {
                let order = &mut hdmi[hdmi_slot];
                *order = [0; HDMI_TO_CTA.len()];
                hdmi_slot = 1;
                let mut vendors = 0;
                let dtd_start = (blk[2] as usize).min(127);
                // 2a. CTA-861 Data Block Collection (bytes 4..dtd_start): decode Video Data
                // Blocks (tag 2) Short Video Descriptors (VICs) for VIC-only modes (e.g. 4K60).
                for block in cta_data_blocks(blk) {
                    if block.tag == 2 {
                        for &svd in block.data {
                            let vic = cta_8bit_vic(svd);
                            let word = &mut seen_vics[usize::from(vic / 64)];
                            let bit = 1u64 << (vic % 64);
                            if *word & bit == 0 {
                                *word |= bit;
                                if let Some(mut mode) = cta_vic_timing(vic, w_mm, h_mm) {
                                    // HDMI vendor codes reuse these rasters without a CTA description.
                                    mode.cta_vic = vic;
                                    if offer(mode) {
                                        return true;
                                    }
                                }
                            }
                        }
                    } else if block.tag == 3 && vendors < 4 {
                        if block.len < 3 {
                            // A vendor block without an OUI invalidates the collection.
                            *order = [0; HDMI_TO_CTA.len()];
                            vendors = 4;
                        } else if block.data.len() == block.len {
                            vendors += 1;
                            record_hdmi_vics(block.data, order);
                        }
                    }
                }
                // 2b. CTA-861 extension DTDs (bytes dtd_start..127).
                let mut dtd_off = dtd_start;
                while dtd_off >= 4 && dtd_off + 18 <= 127 {
                    if let Some(m) = parse_dtd(&blk[dtd_off..dtd_off + 18], w_mm, h_mm, false) {
                        if offer(m) {
                            return true;
                        }
                    }
                    dtd_off += 18;
                }
            }
        }

        // 3. Base Standard Timings followed by additional Standard Timing descriptors.
        for pair in edid[38..54].as_chunks::<2>().0.iter().chain(
            self.additional_standard_descriptors()
                .flat_map(|d| d[5..17].as_chunks::<2>().0.iter()),
        ) {
            let b0 = pair[0];
            let b1 = pair[1];
            if !(b0 == 0x01 && b1 == 0x01)
                && b0 != 0x00
                && let Some(m) = decode_standard_timing(b0, b1, edid, w_mm, h_mm, true)
                && offer(m)
            {
                return true;
            }
        }

        // 4. DMT-backed Established Timings I and II.
        let established = u16::from_be_bytes([edid[35], edid[36]]);
        for &(mask, mut mode) in &ESTABLISHED_DMT {
            if established & mask != 0 {
                // In EDID 1.4 a zero size byte can encode an aspect ratio.
                (mode.width_mm, mode.height_mm) = if w_mm != 0 && h_mm != 0 {
                    (w_mm, h_mm)
                } else {
                    (0, 0)
                };
                if offer(mode) {
                    return true;
                }
            }
        }

        // 5. Append HDMI vendor timings in stock priority order within the
        // list. Keep existing indices and preferred DTDs on duplicate rasters.
        for &vic in hdmi.iter().rev().flatten() {
            if vic != 0
                && let Some(mode) = hdmi_vic_timing(vic, true, w_mm, h_mm)
                && emit(mode)
            {
                return true;
            }
        }
        // Command 7 checks frequency limits after selecting by index. If the
        // new vendor codes are the only EDID modes, keep the old fallback
        // list reachable for callers that cannot use 24–30 Hz.
        if !ordinary && hdmi.iter().any(|codes| codes[0] != 0) {
            return FALLBACK_MODES.iter().copied().any(emit);
        }
        false
    }
}

/// Stock `get861ExtInfo` header validity (`nvt_edidext_861.c:1653-1664`):
/// revision >= 1 and DTD offset not in 1..=3.
fn cta_ext_header_valid(blk: &[u8; 128]) -> bool {
    blk[1] >= 1 && !(1..=3).contains(&blk[2])
}

/// Checks whole-EDID eligibility matching stock 580.178.04 `ValidateEdid()`
/// (`nvkms-dpy.c:1299-1412`) and `NvTiming_EDIDValidationMask(..., TRUE)`
/// (`nvt_edid.c:2088-2244`), masking off `NVT_EDID_VALIDATION_ERR_EXT_DTD`.
fn edid_eligible_for_limits(edid: &[u8]) -> bool {
    if !edid_base_block_valid(edid) || edid[18] != 1 {
        return false;
    }
    let version = ((edid[18] as u16) << 8) | (edid[19] as u16);
    if version == 0x0103 || (version == 0x0104 && (edid[24] & 1) != 0) {
        let mut slot = 0usize;
        while slot < 4 {
            let off = 54 + slot * 18;
            // Stock NvTiming_EDIDValidationMask (nvt_edid.c:2112-2137) checks only byte 3
            // (tag == 0xFD) and breaks on the first match regardless of bytes 0..3.
            if edid[off + 3] == 0xfd {
                let rsvd2 = edid[off + 4];
                let min_v_off = if (rsvd2 & 0x01) != 0 { 255u32 } else { 0u32 };
                let max_v_off = if (rsvd2 & 0x02) != 0 { 255u32 } else { 0u32 };
                let min_h_off = if (rsvd2 & 0x04) != 0 { 255u32 } else { 0u32 };
                let max_h_off = if (rsvd2 & 0x08) != 0 { 255u32 } else { 0u32 };
                let min_v_raw = edid[off + 5] as u32;
                let max_v_raw = edid[off + 6] as u32;
                let min_h_raw = edid[off + 7] as u32;
                let max_h_raw = edid[off + 8] as u32;
                if min_v_raw + min_v_off > max_v_raw + max_v_off
                    || min_h_raw + min_h_off > max_h_raw + max_h_off
                    || max_v_raw == 0
                    || max_h_raw == 0
                {
                    return false;
                }
                break;
            }
            slot += 1;
        }
    }

    let ext_count = edid[126] as usize;
    if (ext_count + 1) * 128 > edid.len() {
        return false;
    }

    let mut slot = 0usize;
    while slot < 4 {
        let dtd = &edid[54 + slot * 18..54 + (slot + 1) * 18];
        if crate::le::idx::u16(dtd, 0) != 0 {
            if dtd_visible_dimensions(dtd).is_none() {
                return false;
            }
        } else if dtd[2] != 0 {
            return false;
        }
        slot += 1;
    }

    let mut ext_idx = 1usize;
    while ext_idx <= ext_count {
        let ext = &edid[ext_idx * 128..(ext_idx + 1) * 128];
        match ext[0] {
            // get861ExtInfo(ext, 128, NULL) + CTA checksum; invalid ext DTDs are masked.
            0x02 if !ext.first_chunk::<128>().is_some_and(cta_ext_header_valid)
                || !edid_block_checksum_valid(ext) =>
            {
                return false;
            }
            0x10 | 0x70 if !edid_block_checksum_valid(ext) => return false,
            _ => {}
        }
        ext_idx += 1;
    }
    true
}

// Stock NVT_EDID_INFO::timing[] capacity (`nvtiming.h:198,2194,2935`).
const NVT_EDID_MAX_TOTAL_TIMING: usize = 128;

// Stock EDID_EST[0..16] (`nvt_edid.c:52-75`): `(pclk_khz, htotal, vtotal, fixed_rrx1k)`.
// Zero-clock entries (IBM/Apple/1024x768@87i) are skipped by `parseEdidEstablishedTiming`.
const STOCK_EST_I_II: [(u32, u16, u16, u32); 16] = [
    (0, 0, 0, 0),
    (0, 0, 0, 0),
    (25_175, 800, 525, 60_000),
    (0, 0, 0, 0),
    (31_500, 832, 520, 72_000),
    (31_500, 840, 500, 0),
    (36_000, 1024, 625, 0),
    (40_000, 1056, 628, 0),
    (50_000, 1040, 666, 0),
    (49_500, 1056, 625, 0),
    (0, 0, 0, 0),
    (0, 0, 0, 0),
    (65_000, 1344, 806, 0),
    (75_000, 1328, 806, 0),
    (78_750, 1312, 800, 0),
    (135_000, 1688, 1066, 0),
];

// Stock EDID_ESTIII[0..44] (`nvt_edid.c:82-135`): `(pclk_10khz, htotal, vtotal)`.
const STOCK_EST_III: [(u16, u16, u16); 44] = [
    (3_150, 832, 445),
    (3_150, 832, 445),
    (3_550, 936, 446),
    (3_600, 832, 509),
    (3_375, 1088, 517),
    (5_625, 1048, 631),
    (9_450, 1376, 808),
    (10_800, 1600, 900),
    (6_825, 1440, 790),
    (7_950, 1664, 798),
    (10_225, 1696, 805),
    (11_750, 1712, 809),
    (10_800, 1800, 1000),
    (14_850, 1728, 1011),
    (10_800, 1688, 1066),
    (15_750, 1728, 1072),
    (8_550, 1792, 795),
    (8_875, 1600, 926),
    (10_650, 1904, 934),
    (13_675, 1936, 942),
    (15_700, 1952, 948),
    (10_100, 1560, 1080),
    (12_175, 1864, 1089),
    (15_600, 1896, 1099),
    (17_950, 1912, 1105),
    (11_900, 1840, 1080),
    (14_625, 2240, 1089),
    (18_700, 2272, 1099),
    (21_475, 2288, 1105),
    (16_200, 2160, 1250),
    (17_550, 2160, 1250),
    (18_900, 2160, 1250),
    (20_250, 2160, 1250),
    (22_950, 2160, 1250),
    (20_475, 2448, 1394),
    (26_100, 2456, 1417),
    (21_825, 2528, 1439),
    (28_800, 2560, 1500),
    (15_400, 2080, 1235),
    (19_325, 2592, 1245),
    (24_525, 2608, 1255),
    (28_125, 2624, 1262),
    (23_400, 2600, 1500),
    (29_700, 2640, 1500),
];

struct SyncLimitsAcc {
    min_h: u32,
    max_h: u32,
    min_v: u32,
    max_v: u32,
    collected: usize,
}

impl SyncLimitsAcc {
    const fn new() -> Self {
        Self {
            min_h: u32::MAX,
            max_h: 0,
            min_v: u32::MAX,
            max_v: 0,
            collected: 0,
        }
    }

    /// Stock `assignNextAvailableTiming` + `NvTiming_CalculateEDIDLimits` (`nvt_edid.c:2822-2834,3017-3042`).
    fn push(&mut self, pclk_khz: u32, htotal: u32, rrx1k: u32) -> bool {
        if self.collected >= NVT_EDID_MAX_TOTAL_TIMING {
            return false;
        }
        self.collected += 1;
        if rrx1k < self.min_v {
            self.min_v = rrx1k;
        }
        if rrx1k > self.max_v {
            self.max_v = rrx1k;
        }
        let h_hz = stock_axb_div_c(pclk_khz, 1_000, htotal);
        if h_hz < self.min_h {
            self.min_h = h_hz;
        }
        if h_hz > self.max_h {
            self.max_h = h_hz;
        }
        true
    }

    fn push_timing(&mut self, m: &NvkmsModeTiming) -> bool {
        self.push(m.pixel_clock_khz, m.htotal, m.refresh_mhz)
    }

    fn push_opt_timing(&mut self, m: Option<NvkmsModeTiming>) -> bool {
        match m {
            Some(ref t) => self.push_timing(t),
            None => self.push(0, 0, 0),
        }
    }
}

/// Shared stock `parseEdidCvt3ByteDescriptor` rate loop (`nvt_edid.c:231-315`) for both
/// VTB-EXT CVT3 blocks and EDID 1.4 `0xF8` long display descriptors.
#[inline(never)]
fn limits_emit_cvt3_rates(height: u32, aspect: u8, supported: u8, acc: &mut SyncLimitsAcc) {
    if height == 0 {
        return;
    }
    let width = match aspect & 0x03 {
        0 => height * 4 / 3,
        1 => height * 16 / 9,
        2 => height * 16 / 10,
        _ => height * 15 / 9,
    } & !7;
    for &(bit, rr, rb) in &[
        (0x01u8, 60u32, true),
        (0x02u8, 85u32, false),
        (0x04u8, 75u32, false),
        (0x08u8, 60u32, false),
        (0x10u8, 50u32, false),
    ] {
        if (supported & bit) != 0
            && let Some(m) = calc_cvt_timing(width, height, rr, rb)
            && !acc.push_timing(&m)
        {
            break;
        }
    }
}

#[inline(never)]
fn limits_collect_base_dtds(base: &[u8; 128], acc: &mut SyncLimitsAcc) {
    let mut slot = 0usize;
    while slot < 4 {
        let off = 54 + slot * 18;
        if let Some(m) = parse_dtd_raw(&base[off..off + 18], 0, 0, false)
            && !acc.push_timing(&m)
        {
            break;
        }
        slot += 1;
    }
}

// Stock CTA-861 descriptor array capacities (`nvtiming.h:458,556-557,812,865,889,1380`).
const NVT_CEA861_VIDEO_MAX_DESCRIPTOR: usize = 119;
const NVT_CEA861_AUDIO_MAX_DESCRIPTOR: usize = 38;
const NVT_CEA861_SPEAKER_MAX_DESCRIPTOR: usize = 38;
const NVT_CEA861_Y420VDB_MAX_DESCRIPTOR: usize = 60;

#[derive(Clone, Copy)]
struct CtaSliceRef {
    blk_idx: u8,
    start: u8,
    len: u8,
}

impl CtaSliceRef {
    fn phys(self, extensions: &[[u8; 128]]) -> &[u8] {
        &extensions[usize::from(self.blk_idx)][usize::from(self.start)..]
    }

    fn exact(self, extensions: &[[u8; 128]]) -> &[u8] {
        let s = usize::from(self.start);
        &extensions[usize::from(self.blk_idx)][s..s + usize::from(self.len)]
    }
}

/// Bounded retained state of one stock `NVT_EDID_CEA861_INFO` destination (`ext861`,
/// `ext861_2`, or `ext_displayid20.cta.cta861_info`): standalone CTA extensions call
/// `reset()` only after header validation succeeds (`nvt_edidext_861.c:1653-1675`), whereas
/// embedded DisplayID Tag `0x81` blocks preserve `svd_src` / `y420_src` unless that block kind
/// appears and preserve `total_vsdb` when a short vendor block returns an error after
/// overwriting earlier slots.
#[derive(Clone, Copy)]
struct CtaLimitsDest {
    revision: u8,
    svd_src: Option<CtaSliceRef>,
    y420_src: Option<CtaSliceRef>,
    vsdb_slots: [Option<CtaSliceRef>; 4],
    total_vsdb: u8,
}

impl CtaLimitsDest {
    const fn empty() -> Self {
        Self {
            revision: 0,
            svd_src: None,
            y420_src: None,
            vsdb_slots: [None; 4],
            total_vsdb: 0,
        }
    }

    fn reset(&mut self) {
        *self = Self::empty();
    }

    fn update_from_displayid_block(
        &mut self,
        extensions: &[[u8; 128]],
        blk_idx: usize,
        payload_off: usize,
        db_len: usize,
    ) -> CtaScanResult {
        let col = CtaSliceRef {
            blk_idx: blk_idx as u8,
            start: (5 + payload_off) as u8,
            len: db_len as u8,
        };
        self.update_from_collection(extensions, col)
    }

    fn update_from_collection(
        &mut self,
        extensions: &[[u8; 128]],
        col: CtaSliceRef,
    ) -> CtaScanResult {
        let mut saw_svd = false;
        let mut saw_y420 = false;
        let mut vendors = 0u8;
        let scan =
            walk_cta_limits_blocks(
                col.phys(extensions),
                usize::from(col.len),
                |blk| match blk {
                    CtaParsedBlock::Video(_) => saw_svd = true,
                    CtaParsedBlock::Y420Video(_) => saw_y420 = true,
                    CtaParsedBlock::Vendor { slot, offset, len } => {
                        self.vsdb_slots[slot] = Some(CtaSliceRef {
                            blk_idx: col.blk_idx,
                            start: col.start.wrapping_add(offset as u8),
                            len: len as u8,
                        });
                        vendors = (slot + 1) as u8;
                    }
                },
            );
        if saw_svd {
            self.svd_src = Some(col);
        }
        if saw_y420 {
            self.y420_src = Some(col);
        }
        if scan.ok {
            self.total_vsdb = vendors;
        }
        scan
    }
}

enum CtaParsedBlock<'a> {
    Video(&'a [u8]),
    Y420Video(&'a [u8]),
    Vendor {
        slot: usize,
        offset: usize,
        len: usize,
    },
}

struct CtaScanResult {
    ok: bool,
    hfeeodb: Option<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LimitsEmitOutcome {
    Continue,
    CapReached,
    Overflow,
}

/// Immediate destination adapter for standalone CTA and DisplayID 1.3 (`pInfo->timing[]`).
fn limits_push_immediate(acc: &mut SyncLimitsAcc, m: &NvkmsModeTiming) -> LimitsEmitOutcome {
    if acc.push_timing(m) {
        LimitsEmitOutcome::Continue
    } else {
        LimitsEmitOutcome::CapReached
    }
}

/// Deferred destination adapter for DisplayID 2.0 (`pDisplayID20->timing[]` -> `pInfo->timing[]`).
fn limits_push_did20_staged(
    staged: &mut usize,
    acc: &mut SyncLimitsAcc,
    m: &NvkmsModeTiming,
) -> LimitsEmitOutcome {
    if *staged >= NVT_EDID_MAX_TOTAL_TIMING {
        LimitsEmitOutcome::CapReached
    } else {
        *staged += 1;
        if acc.push_timing(m) {
            LimitsEmitOutcome::Continue
        } else {
            LimitsEmitOutcome::Overflow
        }
    }
}

/// Shared stock `parseCta861DataBlockInfo` walker (`nvt_edidext_861.c:1726-2180`) used across
/// CTA-861 extensions and DisplayID 1.3 / 2.0 Tag `0x81` collections.
/// Matches stock pre-header bounds (`i + payload <= size && <= 122`), physical bounds
/// (`i + 1 + payload <= phys.len()`), per-handler byte consumption (including 3-byte audio and
/// speaker triples, 4-VSDB retention cap where a 5th vendor header advances by 1, short vendor
/// block `tag == 3 && payload < 3` returning `ok = false` before `total_vsdb` publication),
/// and extended-tag length breaks (NVRDB tag `8`, CTA DisplayID tags `34`/`35`/`42`).
fn walk_cta_limits_blocks<'a>(
    phys: &'a [u8],
    size: usize,
    mut on_block: impl FnMut(CtaParsedBlock<'a>),
) -> CtaScanResult {
    let mut i = 0usize;
    let mut video_index = 0usize;
    let mut audio_index = 0usize;
    let mut speaker_index = 0usize;
    let mut vendors = 0usize;
    let mut vsvdb_index = 0usize;
    let mut svr_index = 0usize;
    let mut y420_index = 0usize;
    let mut y420cmdb_index = 0usize;
    let mut hfeeodb = None;
    while i < size && i < phys.len() {
        let header = phys[i];
        let tag = header >> 5;
        let payload = usize::from(header & 0x1f);
        if i + payload > size || i + payload > 122 || i + 1 + payload > phys.len() {
            break;
        }
        i += 1;
        match tag {
            2 => {
                let take = payload.min(NVT_CEA861_VIDEO_MAX_DESCRIPTOR - video_index);
                on_block(CtaParsedBlock::Video(&phys[i..i + take]));
                video_index += take;
                i += take;
            }
            1 | 4 => {
                let (idx, cap) = if tag == 1 {
                    (&mut audio_index, NVT_CEA861_AUDIO_MAX_DESCRIPTOR)
                } else {
                    (&mut speaker_index, NVT_CEA861_SPEAKER_MAX_DESCRIPTOR)
                };
                let entries = (payload / 3).min(cap - *idx);
                *idx += entries;
                i += entries * 3;
            }
            3 => {
                if vendors < 4 {
                    if payload < 3 {
                        return CtaScanResult { ok: false, hfeeodb };
                    }
                    on_block(CtaParsedBlock::Vendor {
                        slot: vendors,
                        offset: i,
                        len: payload,
                    });
                    vendors += 1;
                    i += payload;
                }
            }
            6 => {
                if payload > 0 {
                    let vfd_len = usize::from(phys[i] & 0x03) + 1;
                    let total_vfd = (payload - 1) / vfd_len;
                    i += 1;
                    if total_vfd != 0 {
                        i += payload - 1;
                    }
                }
            }
            7 => {
                if payload >= 1 {
                    let ext_tag = phys[i];
                    match ext_tag {
                        0 if payload >= 2 => i += payload,
                        5 if payload >= 3 => i += payload,
                        13 if payload >= 2 => {
                            i += 1;
                            let take = (payload - 1).min(16 - svr_index);
                            svr_index += take;
                            i += take;
                        }
                        14 if payload >= 2 => {
                            i += 1;
                            let take =
                                (payload - 1).min(NVT_CEA861_Y420VDB_MAX_DESCRIPTOR - y420_index);
                            on_block(CtaParsedBlock::Y420Video(&phys[i..i + take]));
                            y420_index += take;
                            i += take;
                        }
                        15 => {
                            i += 1;
                            let take = (payload - 1).min(60 - y420cmdb_index);
                            y420cmdb_index += take;
                            i += take;
                        }
                        6 if payload >= 3 => i += payload.min(6),
                        1 => {
                            if vsvdb_index < 2 && payload >= 4 {
                                let ieee = u32::from(phys[i + 1])
                                    | (u32::from(phys[i + 2]) << 8)
                                    | (u32::from(phys[i + 3]) << 16);
                                if ieee == 0x00d046 || ieee == 0x90848b {
                                    vsvdb_index += 1;
                                }
                            }
                            i += payload;
                        }
                        // NVT_CTA861_EXT_TAG_NATIVE_VIDEO_RESOLUTION == 8 (`nvtiming.h:493`,
                        // `nvt_edidext_861.c:2043-2059`).
                        8 => {
                            if payload != 2 && payload != 3 && payload != 7 {
                                break;
                            }
                            i += 2;
                            if payload > 2 {
                                let img_size = phys[i] & 0x01;
                                i += 1;
                                if img_size == 1 {
                                    i += payload - 3;
                                }
                            }
                        }
                        34 => {
                            if payload != 22 {
                                break;
                            }
                            i += payload;
                        }
                        35 => {
                            if payload <= 2 {
                                break;
                            }
                            i += payload;
                        }
                        42 => {
                            if payload < 8 || ((payload - 2) % 6 != 0 && (payload - 2) % 7 != 0) {
                                break;
                            }
                            i += payload;
                        }
                        120 if payload == 2 => {
                            hfeeodb = Some(phys[i + 1]);
                            i += payload;
                        }
                        _ => i += payload,
                    }
                }
            }
            _ => i += payload,
        }
    }
    CtaScanResult { ok: true, hfeeodb }
}

/// Emits ordinary SVDs then Y420-only SVDs from a retained `CtaLimitsDest`
/// (`nvt_edidext_861.c:610-707,838-972`):
/// - `break_on_y420_success` matches stock `nvt_edidext_861.c:965-971`, where DisplayID 2.0
///   breaks after its first new Y420 insertion (after skipping invalid/merged entries) while
///   standalone CTA and DisplayID 1.3 break only on capacity failure.
/// - Returns `true` if emitting overflowed a deferred transfer into `acc`.
#[inline(never)]
fn limits_emit_from_cta_dest(
    extensions: &[[u8; 128]],
    dest: &CtaLimitsDest,
    mut list_nonempty: bool,
    break_on_y420_success: bool,
    mut emit: impl FnMut(&NvkmsModeTiming) -> LimitsEmitOutcome,
) -> bool {
    let mut ordinary_raw_inserted = [0u64; 4];
    let mut stop_svd = false;
    let mut overflow = false;
    if let Some(svd_ref) = dest.svd_src {
        let _ = walk_cta_limits_blocks(svd_ref.phys(extensions), usize::from(svd_ref.len), |blk| {
            let CtaParsedBlock::Video(svds) = blk else {
                return;
            };
            if stop_svd || overflow {
                return;
            }
            for &svd in svds {
                let vic = cta_8bit_vic(svd);
                if let Some(m) = cta_vic_table_with_clock(vic, false, 0, 0) {
                    match emit(&m) {
                        LimitsEmitOutcome::Continue => {
                            list_nonempty = true;
                            ordinary_raw_inserted[usize::from(svd / 64)] |= 1u64 << (svd % 64);
                        }
                        LimitsEmitOutcome::CapReached => {
                            stop_svd = true;
                            break;
                        }
                        LimitsEmitOutcome::Overflow => {
                            overflow = true;
                            break;
                        }
                    }
                }
            }
        });
    }
    if overflow {
        return true;
    }
    if list_nonempty && let Some(y420_ref) = dest.y420_src {
        let mut stop_y420 = false;
        let _ = walk_cta_limits_blocks(
            y420_ref.phys(extensions),
            usize::from(y420_ref.len),
            |blk| {
                let CtaParsedBlock::Y420Video(y420s) = blk else {
                    return;
                };
                if stop_y420 || overflow {
                    return;
                }
                for &raw in y420s {
                    let vic = cta_8bit_vic(raw);
                    if (ordinary_raw_inserted[usize::from(vic / 64)] & (1u64 << (vic % 64))) != 0 {
                        continue;
                    }
                    if let Some(m) = cta_vic_table_with_clock(vic, true, 0, 0) {
                        match emit(&m) {
                            LimitsEmitOutcome::Continue => {
                                if break_on_y420_success {
                                    stop_y420 = true;
                                    break;
                                }
                            }
                            LimitsEmitOutcome::CapReached => {
                                stop_y420 = true;
                                break;
                            }
                            LimitsEmitOutcome::Overflow => {
                                overflow = true;
                                break;
                            }
                        }
                    }
                }
            },
        );
    }
    overflow
}

/// Stock CTA-861 limits order (`nvt_edid.c:1039-1087`, `nvt_edidext_861.c:560-593,630-698,
/// 861-961,1653-1695`): updates destination `ext861`/`ext861_2` only when `get861ExtInfo` header
/// validation succeeds (retaining prior destination state on header failure, e.g. beyond the
/// declared span via HF-EEODB), emits SVDs when the retained revision >= 3, and then parses
/// extension DTDs independently whenever `blk[1] != 0 && blk[2] != 0`.
#[inline(never)]
fn limits_collect_cta_block(
    extensions: &[[u8; 128]],
    blk_idx: usize,
    dest: &mut CtaLimitsDest,
    acc: &mut SyncLimitsAcc,
) -> Option<u8> {
    let blk = &extensions[blk_idx];
    let mut hfeeodb = None;
    if cta_ext_header_valid(blk) {
        dest.reset();
        dest.revision = blk[1];
        if blk[1] >= 3 && blk[2] > 4 {
            let col = CtaSliceRef {
                blk_idx: blk_idx as u8,
                start: 4,
                len: blk[2] - 4,
            };
            hfeeodb = dest.update_from_collection(extensions, col).hfeeodb;
        }
    }
    if dest.revision >= 3 {
        let _ = limits_emit_from_cta_dest(extensions, dest, acc.collected > 0, false, |m| {
            limits_push_immediate(acc, m)
        });
    }
    if blk[1] != 0 && blk[2] != 0 {
        let mut off = usize::from(blk[2]);
        while off + 18 < 128 {
            if crate::le::idx::u16(&blk[off..off + 2], 0) == 0 {
                break;
            }
            if let Some(m) = parse_dtd_raw(&blk[off..off + 18], 0, 0, false)
                && !acc.push_timing(&m)
            {
                break;
            }
            off += 18;
        }
    }
    hfeeodb
}

#[inline(never)]
fn limits_collect_vtb_block(blk: &[u8; 128], base: &[u8; 128], acc: &mut SyncLimitsAcc) {
    if blk[1] == 0 {
        return;
    }
    let num_dtd = usize::from(blk[2]);
    let num_cvt = usize::from(blk[3]);
    let num_std = usize::from(blk[4]);
    if 18 * num_dtd + 3 * num_cvt + 2 * num_std > 122 {
        return;
    }
    let mut off = 5usize;
    let mut i = 0usize;
    while i < num_dtd {
        if let Some(m) = parse_dtd_raw(&blk[off..off + 18], 0, 0, false) {
            if !acc.push_timing(&m) {
                break;
            }
            off += 18;
        }
        i += 1;
    }
    let mut c = 0usize;
    while c < num_cvt {
        let raw = crate::le::idx::u16(&blk[off..off + 2], 0);
        let height = u32::from(raw & 0x3fff);
        let aspect = ((raw >> 14) & 0x03) as u8;
        let supported = (blk[off + 2] >> 3) & 0x1f;
        limits_emit_cvt3_rates(height, aspect, supported, acc);
        off += 3;
        c += 1;
    }
    let mut j = 0usize;
    while j < num_std {
        let m = decode_standard_timing(blk[off], blk[off + 1], base, 0, 0, false);
        if !acc.push_opt_timing(m) {
            break;
        }
        off += 2;
        j += 1;
    }
}

enum DisplayIdBlockStep {
    Block {
        tag: u8,
        rev: u8,
        len: usize,
        payload_off: usize,
    },
    EndOk,
    EndErr,
}

/// Shared DisplayID 1.3 / 2.0 section block stepper (`nvt_edidext_displayid.c:226-256`,
/// `nvt_edidext_displayid20.c:135-190`): verifies trailing zero padding on type-0 padding,
/// distinguishes valid end (`EndOk`) from padding/truncation/tag errors (`EndErr`), and
/// returns the next block header and payload offset.
fn displayid_next_block(data: &[u8], loc: &mut usize, min_type: u8) -> DisplayIdBlockStep {
    let cur = *loc;
    if cur >= data.len() {
        return DisplayIdBlockStep::EndOk;
    }
    let rem = data.len() - cur;
    let db_type = data[cur];
    let db_rev = if rem > 1 { data[cur + 1] } else { 0 };
    let db_len = if rem > 2 {
        usize::from(data[cur + 2])
    } else {
        0
    };
    let is_first_zero = rem > 3 && cur == 0 && db_type == 0 && db_len > 0;
    if db_type == 0 && !is_first_zero {
        let ok = data[cur + 1..].iter().all(|&b| b == 0);
        *loc = data.len();
        return if ok {
            DisplayIdBlockStep::EndOk
        } else {
            DisplayIdBlockStep::EndErr
        };
    }
    if rem <= 3 || db_len > rem - 3 || db_type < min_type {
        *loc = data.len();
        return DisplayIdBlockStep::EndErr;
    }
    let payload_off = cur + 3;
    *loc = payload_off + db_len;
    DisplayIdBlockStep::Block {
        tag: db_type,
        rev: db_rev,
        len: db_len,
        payload_off,
    }
}

/// Stock DisplayID 1.3 extension limits parser (`nvt_edidext_displayid.c:78-94,212-260,350-351,
/// 469-498,1273-1308`): checks product type (`<= 6`) and section length (`<= 122`) without an
/// inner section checksum, inserting Type I (`0x03`) and embedded CTA (`0x81`, reusing `ext861`
/// without clearing) immediately.
#[inline(never)]
fn limits_collect_displayid13_block(
    extensions: &[[u8; 128]],
    blk_idx: usize,
    ext861: &mut CtaLimitsDest,
    acc: &mut SyncLimitsAcc,
) {
    let blk = &extensions[blk_idx];
    if blk[3] > 6 {
        return;
    }
    let Some(data) = displayid_section_payload(blk, false) else {
        return;
    };
    let mut loc = 0usize;
    while let DisplayIdBlockStep::Block {
        tag: db_type,
        rev: db_rev,
        len: db_len,
        payload_off,
    } = displayid_next_block(data, &mut loc, 0)
    {
        match db_type {
            0x03 if db_len % 20 == 0 => {
                let (timings, _) = data[payload_off..payload_off + db_len].as_chunks::<20>();
                for d in timings {
                    if let Some(m) = displayid_detailed_timing_raw(d, 10, db_rev & 7, 0, 0)
                        && !acc.push_timing(&m)
                    {
                        break;
                    }
                }
            }
            0x81 => {
                ext861.revision = db_rev;
                let _ =
                    ext861.update_from_displayid_block(extensions, blk_idx, payload_off, db_len);
                let _ =
                    limits_emit_from_cta_dest(extensions, ext861, acc.collected > 0, false, |m| {
                        limits_push_immediate(acc, m)
                    });
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DisplayId20SectionOutcome {
    Ok,
    SectionErr,
    TransferOverflow,
}

/// Parses one DisplayID 2.0 EDID extension section (`nvt_edidext_displayid20.c:91-215`,
/// `nvt_displayid20.c:433-435,602-659,1379-1418,1542-1647`) into the shared DisplayID 2.0
/// staged state (`did20_cta`, `staged`) and transfers staged timings directly into `acc`.
/// Distinguishes clean completion (`Ok`), section/padding/block errors (`SectionErr`, keeping
/// earlier staged timings), and 128-entry transfer overflow (`TransferOverflow`).
#[inline(never)]
fn limits_collect_displayid20_section(
    extensions: &[[u8; 128]],
    blk_idx: usize,
    did20_cta: &mut CtaLimitsDest,
    staged: &mut usize,
    acc: &mut SyncLimitsAcc,
) -> DisplayId20SectionOutcome {
    let blk = &extensions[blk_idx];
    if blk[2] != 121 {
        return DisplayId20SectionOutcome::SectionErr;
    }
    let Some(data) = displayid_section_payload(blk, true) else {
        return DisplayId20SectionOutcome::SectionErr;
    };
    let mut loc = 0usize;
    loop {
        match displayid_next_block(data, &mut loc, 0x20) {
            DisplayIdBlockStep::EndOk => return DisplayId20SectionOutcome::Ok,
            DisplayIdBlockStep::EndErr => return DisplayId20SectionOutcome::SectionErr,
            DisplayIdBlockStep::Block {
                tag: db_type,
                rev: db_rev,
                len: db_len,
                payload_off,
            } => match db_type {
                0x22 => {
                    if (db_rev & 0x70) == 0 {
                        let count = db_len / 20;
                        if db_len % 20 != 0 || count == 0 || count > 12 {
                            return DisplayId20SectionOutcome::SectionErr;
                        }
                        let (timings, _) =
                            data[payload_off..payload_off + db_len].as_chunks::<20>();
                        for d in timings {
                            if let Some(m) = displayid_detailed_timing_raw(d, 1, db_rev & 7, 0, 0) {
                                match limits_push_did20_staged(staged, acc, &m) {
                                    LimitsEmitOutcome::Continue => {}
                                    LimitsEmitOutcome::CapReached => break,
                                    LimitsEmitOutcome::Overflow => {
                                        return DisplayId20SectionOutcome::TransferOverflow;
                                    }
                                }
                            }
                        }
                    }
                }
                0x81 => {
                    if !did20_cta
                        .update_from_displayid_block(extensions, blk_idx, payload_off, db_len)
                        .ok
                    {
                        return DisplayId20SectionOutcome::SectionErr;
                    }
                    if limits_emit_from_cta_dest(extensions, did20_cta, *staged > 0, true, |m| {
                        limits_push_did20_staged(staged, acc, m)
                    }) {
                        return DisplayId20SectionOutcome::TransferOverflow;
                    }
                }
                // Known non-timing / intentionally omitted DisplayID 2.0 tags (`SD-4863`).
                0x20 | 0x21 | 0x23..=0x2e | 0x7e => {}
                // Unknown DisplayID 2.0 block type returns NVT_STATUS_ERR and stops the section.
                _ => return DisplayId20SectionOutcome::SectionErr,
            },
        }
    }
}

/// Deferred DisplayID 2.0 transfer pass (`nvt_edid.c:1159-1166`).
/// Returns `false` if transferring any staged timing overflows the 128-entry cap.
#[inline(never)]
fn limits_transfer_displayid20(extensions: &[[u8; 128]], acc: &mut SyncLimitsAcc) -> bool {
    let mut staged = 0usize;
    let mut did20_cta = CtaLimitsDest::empty();
    let mut blk_idx = 0usize;
    while blk_idx < extensions.len() {
        let blk = &extensions[blk_idx];
        if blk[0] == 0x70
            && (blk[1] & 0xf0) == 0x20
            && limits_collect_displayid20_section(
                extensions,
                blk_idx,
                &mut did20_cta,
                &mut staged,
                acc,
            ) == DisplayId20SectionOutcome::TransferOverflow
        {
            return false;
        }
        blk_idx += 1;
    }
    true
}

/// Iterates the 4 base EDID 18-byte descriptor slots matching `00 00 00 <tag>`, optionally gated
/// on EDID 1.4+ (`base[19] >= 4`).
fn base_long_descriptors(
    base: &[u8; 128],
    tag: u8,
    require_v14: bool,
) -> impl Iterator<Item = &[u8; 18]> {
    let allowed = !require_v14 || base[19] >= 4;
    base[54..126]
        .as_chunks::<18>()
        .0
        .iter()
        .filter(move |d| allowed && d[0] == 0 && d[1] == 0 && d[2] == 0 && d[3] == tag)
}

/// Stock `parseEdidCvtTiming` for EDID 1.4 `0xF8` descriptors (`nvt_edid.c:319-338,821-840`).
#[inline(never)]
fn limits_collect_base_cvt(base: &[u8; 128], acc: &mut SyncLimitsAcc) {
    for d in base_long_descriptors(base, 0xf8, true) {
        let mut i = 0usize;
        while i < 4 {
            let b = &d[6 + i * 3..9 + i * 3];
            if b[0] != 0 {
                let lines_12 = u32::from(b[0]) | (u32::from(b[1] & 0xf0) << 4);
                let height = (lines_12 + 1) << 1;
                let aspect = (b[1] & 0x0c) >> 2;
                let supported = b[2] & 0x1f;
                limits_emit_cvt3_rates(height, aspect, supported, acc);
            }
            i += 1;
        }
    }
}

/// Stock `parseEdidStandardTiming` (`nvt_edid.c:465-512`): base 8 pairs (skipping low byte
/// `0x01` or `0x0000`) followed on EDID >= 1.4 by `0xFA` descriptors (skipping low byte `0x00`).
#[inline(never)]
fn limits_collect_standard_timings(base: &[u8; 128], acc: &mut SyncLimitsAcc) {
    for pair in base[38..54].as_chunks::<2>().0 {
        let (b0, b1) = (pair[0], pair[1]);
        if b0 != 0x01 && !(b0 == 0x00 && b1 == 0x00) {
            let m = decode_standard_timing(b0, b1, base, 0, 0, false);
            if !acc.push_opt_timing(m) {
                break;
            }
        }
    }
    for d in base_long_descriptors(base, 0xfa, true) {
        for pair in d[5..17].as_chunks::<2>().0 {
            if pair[0] != 0x00 {
                let m = decode_standard_timing(pair[0], pair[1], base, 0, 0, false);
                if !acc.push_opt_timing(m) {
                    break;
                }
            }
        }
    }
}

/// Stock `parseEdidEstablishedTiming` (`nvt_edid.c:342-405`): high-bit-first nonzero
/// Established I/II entries followed on EDID >= 1.4 by the first `0xF7` Established III block.
#[inline(never)]
fn limits_collect_established_timings(base: &[u8; 128], acc: &mut SyncLimitsAcc) {
    let est12 = (u16::from(base[35]) << 8) | u16::from(base[36]);
    let mut j = 0usize;
    while j < 16 {
        let mask = 1u16 << (15 - j);
        let (pclk_khz, ht, vt, fixed_rr) = STOCK_EST_I_II[j];
        if (est12 & mask) != 0 && pclk_khz != 0 {
            let rrx1k = if fixed_rr != 0 {
                fixed_rr
            } else {
                compute_refresh_mhz(pclk_khz, u32::from(ht), u32::from(vt))
            };
            if !acc.push(pclk_khz, u32::from(ht), rrx1k) {
                break;
            }
        }
        j += 1;
    }
    if let Some(d) = base_long_descriptors(base, 0xf7, true).next() {
        let mut byte_idx = 0usize;
        while byte_idx < 6 {
            let byte = d[6 + byte_idx];
            let mut bit = 0usize;
            while bit < 8 {
                let idx = byte_idx * 8 + bit;
                if (byte & (0x80u8 >> bit)) != 0 && idx < STOCK_EST_III.len() {
                    let (pclk_10khz, ht, vt) = STOCK_EST_III[idx];
                    let pclk_khz = u32::from(pclk_10khz) * 10;
                    let rrx1k = compute_refresh_mhz(pclk_khz, u32::from(ht), u32::from(vt));
                    if !acc.push(pclk_khz, u32::from(ht), rrx1k) {
                        break;
                    }
                }
                bit += 1;
            }
            byte_idx += 1;
        }
    }
}

/// Stock `getEdidHDM1_4bVsdbTiming` (`nvt_edidext_861.c:1614-1639,3551-3569`): replays HDMI 1.4b
/// VSDB extended VICs (`1..=4`) in wire order from retained `ext861` / `ext861_2` vendor slots
/// `0..total_vsdb` (reflecting partial slot overwrites before a short-vendor error).
#[inline(never)]
fn limits_collect_hdmi_vsdb(
    extensions: &[[u8; 128]],
    cta_dests: &[CtaLimitsDest; 2],
    acc: &mut SyncLimitsAcc,
) {
    for dest in cta_dests {
        let count = usize::from(dest.total_vsdb).min(dest.vsdb_slots.len());
        let mut s = 0usize;
        while s < count {
            if let Some(vsdb_ref) = dest.vsdb_slots[s] {
                for &code in hdmi_vsdb_vic_slice(vsdb_ref.exact(extensions)) {
                    let Some(vic) = hdmi_code_to_cta_vic(code) else {
                        continue;
                    };
                    if let Some(m) = hdmi_vic_timing(vic, false, 0, 0)
                        && !acc.push_timing(&m)
                    {
                        return;
                    }
                }
            }
            s += 1;
        }
    }
}

fn normalize_sync_pair(min: u32, max: u32) -> (u32, u32) {
    if min != u32::MAX && min != 0 && max != 0 {
        (min, max)
    } else {
        (0, 0)
    }
}

/// Extracts EDID HSync (Hz) and VRefresh (1/1000 Hz) limits `[min_h, max_h, min_v, max_v]`
/// matching stock 580.178.04 `ValidateEdid` (`nvkms-dpy.c:1299-1412`), `NvTiming_ParseEDIDInfo`
/// (`nvt_edid.c:1015-1206`), `NvTiming_CalculateEDIDLimits` (`nvt_edid.c:3005-3077`), and
/// `parseEdidLongDisplayDescriptor` (`nvt_edid.c:707-740`).
///
/// Whole-EDID eligibility runs before endpoint extraction so invalid EDIDs cannot displace
/// a `CLIENT_AFTER_EDID` fallback; once an EDID is eligible, individual nonzero endpoints
/// are returned without an extra `min <= max` rejection (`nvkms-dpy.c:1083-1091`).
/// Stock divergence `SD-4863`: omits CTA-861-H VFDB/Type-VII..X/NVRDB (ext tag 8) and DisplayID
/// non-Type-I/VII timing blocks (Type II–V, VESA/CEA standard, Type VIII–X).
#[inline(never)]
pub fn extract_edid_sync_limits(edid: &[u8]) -> Option<[u32; 4]> {
    if !edid_eligible_for_limits(edid) {
        return None;
    }
    let (blocks, _) = edid.as_chunks::<128>();
    let (base, all_extensions) = blocks.split_first()?;
    let mut ext_limit = usize::from(base[126]).min(all_extensions.len());
    let mut acc = SyncLimitsAcc::new();

    // 1. Base DTDs.
    limits_collect_base_dtds(base, &mut acc);

    // 2. Extension blocks in wire order (CTA with EDID 1.3 HF-EEODB extension-count override,
    //    VTB-EXT, DisplayID 1.3; DisplayID 2.0 deferred).
    let mut cta_dests = [CtaLimitsDest::empty(); 2];
    let mut cta_seen = 0usize;
    let mut has_did20 = false;
    let mut idx = 0usize;
    while idx < ext_limit {
        let blk = &all_extensions[idx];
        match blk[0] {
            0x02 => {
                let slot = usize::from(cta_seen > 0);
                cta_seen += 1;
                let hfeeodb =
                    limits_collect_cta_block(all_extensions, idx, &mut cta_dests[slot], &mut acc);
                if idx == 0
                    && base[18] == 1
                    && base[19] == 3
                    && let Some(override_cnt) = hfeeodb
                {
                    ext_limit = usize::from(override_cnt).min(all_extensions.len());
                }
            }
            0x10 => limits_collect_vtb_block(blk, base, &mut acc),
            0x70 if (blk[1] & 0xf0) == 0x20 => has_did20 = true,
            0x70 => {
                limits_collect_displayid13_block(all_extensions, idx, &mut cta_dests[0], &mut acc);
            }
            _ => {}
        }
        idx += 1;
    }
    let effective_exts = &all_extensions[..idx];

    // 3. Deferred DisplayID 2.0 Type VII + Tag 0x81 CTA transfer (overflow fails whole EDID parse).
    if has_did20 && !limits_transfer_displayid20(effective_exts, &mut acc) {
        return None;
    }

    // 4. Base EDID 1.4 0xF8 CVT3, Standard Timings (base + 0xFA), Established I/II/III, HDMI VSDB.
    limits_collect_base_cvt(base, &mut acc);
    limits_collect_standard_timings(base, &mut acc);
    limits_collect_established_timings(base, &mut acc);
    limits_collect_hdmi_vsdb(effective_exts, &cta_dests, &mut acc);

    // 5. First 0xFD Display Range Limits descriptor overrides each nonzero endpoint independently.
    if let Some(d) = base_long_descriptors(base, 0xfd, false).next() {
        let flags = d[4];
        let mut drl_min_v = d[5] as u32;
        let mut drl_max_v = d[6] as u32;
        let mut drl_min_h = d[7] as u32;
        let mut drl_max_h = d[8] as u32;
        // EDID 1.4 255-offsets (nvt_edid.c:720-738): min offset applies only when max is
        // also offset; upper nibble bits are not a parse rejection condition.
        if base[19] >= 4 {
            if (flags & 0x02) != 0 {
                drl_max_v += 255;
                if (flags & 0x01) != 0 {
                    drl_min_v += 255;
                }
            }
            if (flags & 0x08) != 0 {
                drl_max_h += 255;
                if (flags & 0x04) != 0 {
                    drl_min_h += 255;
                }
            }
        }
        if drl_min_v != 0 {
            acc.min_v = drl_min_v * 1_000;
        }
        if drl_max_v != 0 {
            acc.max_v = drl_max_v * 1_000;
        }
        if drl_min_h != 0 {
            acc.min_h = drl_min_h * 1_000;
        }
        if drl_max_h != 0 {
            acc.max_h = drl_max_h * 1_000;
        }
    }

    let (out_min_h, out_max_h) = normalize_sync_pair(acc.min_h, acc.max_h);
    let (out_min_v, out_max_v) = normalize_sync_pair(acc.min_v, acc.max_v);
    Some([out_min_h, out_max_h, out_min_v, out_max_v])
}

/// Extracts monitor name string (EDID descriptor tag `0xfc`) into `out_name`.
pub fn extract_edid_monitor_name(edid: &[u8], out_name: &mut [u8]) -> usize {
    if !edid_base_block_valid(edid) || out_name.is_empty() {
        return 0;
    }
    let Some(base) = edid.first_chunk::<128>() else {
        return 0;
    };
    if let Some(d) = base_long_descriptors(base, 0xfc, false).next() {
        let src = &d[5..18];
        let mut len = 0usize;
        while len < src.len() && len + 1 < out_name.len() {
            let ch = src[len];
            if ch == b'\n' || ch == b'\r' || ch == 0 {
                break;
            }
            out_name[len] = ch;
            len += 1;
        }
        while len > 0 && out_name[len - 1] == b' ' {
            len -= 1;
        }
        out_name[len] = 0;
        return len;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    extern crate std;
    std::thread_local! {
        pub(super) static TIMING_VISITS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    }

    // Exercise the bytes returned by the standalone modeset module.
    fn virtual_edid() -> [u8; 128] {
        let mut bytes = include_str!("../../../../kernel-open/nvidia-modeset/virtual_edid.inc")
            .trim_end()
            .trim_end_matches(',')
            .split(',')
            .map(|byte| u8::from_str_radix(byte.trim().strip_prefix("0x").unwrap(), 16).unwrap());
        let edid = core::array::from_fn(|_| bytes.next().expect("short virtual EDID"));
        assert!(bytes.next().is_none(), "long virtual EDID");
        edid
    }

    fn established_edid(bitmap: [u8; 3]) -> [u8; 128] {
        let mut edid = virtual_edid();
        edid[19] = 2; // An EDID 1.2 display can omit a preferred timing.
        edid[21..23].copy_from_slice(&[37, 23]);
        edid[24] &= !0x02;
        edid[35..38].copy_from_slice(&bitmap);
        edid[38..54].fill(1); // Unused standard timing slots.
        edid[54..72].fill(0); // No preferred DTD to mask the established timing.
        edid[57] = 0x10;
        update_block_checksum(&mut edid);
        edid
    }

    fn update_block_checksum(edid: &mut [u8; 128]) {
        edid[127] = 0u8.wrapping_sub(edid[..127].iter().copied().fold(0u8, u8::wrapping_add));
    }

    #[test]
    fn established_1280x1024_75_is_the_only_mode_when_only_its_bit_is_set() {
        let edid = established_edid([0, 0x01, 0]);
        let mut mode = NvkmsModeTiming::default();
        assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
        assert_eq!(mode.pixel_clock_khz, 135_000);
        assert_eq!(
            [mode.hdisplay, mode.hsync_start, mode.hsync_end, mode.htotal],
            [1280, 1296, 1440, 1688]
        );
        assert_eq!(
            [mode.vdisplay, mode.vsync_start, mode.vsync_end, mode.vtotal],
            [1024, 1025, 1028, 1066]
        );
        assert_eq!(mode.flags, MODE_FLAG_PHSYNC | MODE_FLAG_PVSYNC);
        assert_eq!(
            (mode.width_mm, mode.height_mm, mode.preferred),
            (370, 230, 0)
        );
        assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut mode), 1);
    }

    #[test]
    fn established_dmt_bits_select_their_own_raster_and_monitor_size() {
        // EDID bytes 35 and 36 in wire order, pixel clocks in kHz and horizontal totals.
        let cases = [
            (0x2000u16, 25_175, 800),
            (0x0800, 31_500, 832),
            (0x0400, 31_500, 840),
            (0x0200, 36_000, 1024),
            (0x0100, 40_000, 1056),
            (0x0080, 50_000, 1040),
            (0x0040, 49_500, 1056),
            (0x0010, 44_900, 1264),
            (0x0008, 65_000, 1344),
            (0x0004, 75_000, 1328),
            (0x0002, 78_750, 1312),
            (0x0001, 135_000, 1688),
        ];
        let mut mode = NvkmsModeTiming::default();
        for (bit, clock, htotal) in cases {
            let [first, second] = bit.to_be_bytes();
            let edid = established_edid([first, second, 0x7f]); // Manufacturer-reserved bits.
            assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
            assert_eq!(
                (mode.pixel_clock_khz, mode.width_mm, mode.height_mm),
                (clock, 370, 230),
                "{bit:04x}"
            );
            assert_eq!(mode.htotal, htotal);
            assert_eq!(mode.image_size_mm, [0, 0], "{bit:04x}");
            let validate = |m: &NvkmsModeTiming| {
                validate_mode_timing(
                    m,
                    MAX_DISPLAY_WIDTH,
                    MAX_DISPLAY_HEIGHT,
                    MAX_PIXEL_CLOCK_KHZ,
                )
            };
            assert_eq!(validate(&mode), Ok(()));
            if bit == 0x0010 {
                assert_eq!(
                    mode.flags,
                    MODE_FLAG_PHSYNC | MODE_FLAG_PVSYNC | MODE_FLAG_INTERLACE
                );
                assert_eq!(
                    [mode.vdisplay, mode.vsync_start, mode.vsync_end, mode.vtotal],
                    [768, 768, 776, 817]
                );
                assert!((86_957..=86_958).contains(&mode.refresh_mhz));
                let mut invalid = mode;
                invalid.flags &= !MODE_FLAG_INTERLACE;
                assert_eq!(validate(&invalid), Err(EINVAL));
                invalid = mode;
                invalid.vsync_start -= 1;
                assert_eq!(validate(&invalid), Err(EINVAL));
            }
            assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut mode), 1);
        }
    }

    #[test]
    fn established_mode_has_unknown_size_when_edid_only_specifies_aspect_ratio() {
        let mut edid = established_edid([0, 1, 0]);
        edid[19] = 4;
        edid[21..23].copy_from_slice(&[79, 0]); // EDID 1.4 landscape aspect ratio.
        update_block_checksum(&mut edid);
        let mut mode = NvkmsModeTiming::default();
        assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
        assert_eq!((mode.width_mm, mode.height_mm), (0, 0));
    }

    #[test]
    fn established_and_standard_timings_enumerate_past_fifteen_modes() {
        let mut edid = established_edid([0x2f, 0xdf, 0]);
        let (standard_timings, _) = edid[38..54].as_chunks_mut::<2>();
        for (i, slot) in standard_timings.iter_mut().enumerate() {
            *slot = [0x91, 0x40 + i as u8];
        }
        update_block_checksum(&mut edid);
        let mut mode = NvkmsModeTiming::default();
        for (index, clock) in [(8, 65_000), (9, 40_000), (10, 25_175)] {
            assert_eq!(validate_mode_index_from_edid(&edid, index, &mut mode), 0);
            assert_eq!(mode.pixel_clock_khz, clock);
        }
        assert_eq!(validate_mode_index_from_edid(&edid, 19, &mut mode), 0);
        assert_eq!(validate_mode_index_from_edid(&edid, 20, &mut mode), 1);
    }

    #[test]
    fn cta_short_video_blocks_require_revision_three_or_later() {
        // Stock 580.178.04 _nv002493kms returns before entering the
        // _nv003302kms data-block decoder for revisions 0, 1 and 2.
        for revision in [0u8, 1, 2, 3, 4, 255] {
            let mut edid = [0u8; 256];
            edid[..128].copy_from_slice(&virtual_edid());
            edid[126] = 1;
            edid[127] = edid[..127].iter().fold(0u8, |sum, &b| sum.wrapping_sub(b));
            edid[128..134].copy_from_slice(&[2, revision, 6, 0, 0x41, 97]);
            edid[255] = edid[128..255]
                .iter()
                .fold(0u8, |sum, &b| sum.wrapping_sub(b));
            let mut found = false;
            let mut mode = NvkmsModeTiming::default();
            for index in 0..128 {
                if validate_mode_index_from_edid(&edid, index, &mut mode) != 0 {
                    break;
                }
                if mode.hdisplay == 3840 && mode.vdisplay == 2160 && mode.pixel_clock_khz == 593_410
                {
                    found = true;
                }
            }
            assert_eq!(found, revision >= 3, "CTA revision {revision}");
        }
    }

    fn cta_video_edid(vics: &[u8]) -> std::vec::Vec<u8> {
        assert!(vics.len() <= 31);
        let mut base = established_edid([0; 3]);
        base[126] = 1;
        update_block_checksum(&mut base);
        let mut ext = [0u8; 128];
        let len = vics.len() as u8;
        ext[..5].copy_from_slice(&[2, 3, 5 + len, 0, 0x40 | len]);
        ext[5..5 + vics.len()].copy_from_slice(vics);
        update_block_checksum(&mut ext);
        [base, ext].concat()
    }

    #[test]
    fn cta_480p_and_576p_aspect_pairs_select_their_wire_rasters() {
        let v480 = [480, 489, 495, 525];
        let v576 = [576, 581, 586, 625];
        let h480 = [720, 736, 798, 858];
        let h576 = [720, 732, 796, 864];
        let neg = MODE_FLAG_NHSYNC | MODE_FLAG_NVSYNC;
        let pos_v = MODE_FLAG_NHSYNC | MODE_FLAG_PVSYNC;
        // The two picture aspect ratios encode the same timings.
        #[rustfmt::skip]
        let cases = [
            ([17, 18], 27_000, 50_000, h576, v576, neg),
            ([2, 3], 27_000, 59_940, h480, v480, neg),
            ([14, 15], 54_000, 59_940, [1440, 1472, 1596, 1716], v480, neg),
            ([29, 30], 54_000, 50_000, [1440, 1464, 1592, 1728], v576, pos_v),
            ([35, 36], 108_000, 59_940, [2880, 2944, 3192, 3432], v480, neg),
            ([37, 38], 108_000, 50_000, [2880, 2928, 3184, 3456], v576, neg),
            ([42, 43], 54_000, 100_000, h576, v576, neg),
            ([48, 49], 54_000, 119_880, h480, v480, neg),
            ([52, 53], 108_000, 200_000, h576, v576, neg),
            ([56, 57], 108_000, 239_760, h480, v480, neg),
        ];
        let mut mode = NvkmsModeTiming::default();
        for ([a, b], clock, rate, h, v, flags) in cases {
            for edid in [
                cta_video_edid(&[a]),
                cta_video_edid(&[b]),
                cta_video_edid(&[a | 0x80, b]),
            ] {
                assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
                assert_eq!(
                    (mode.pixel_clock_khz, mode.refresh_mhz),
                    (clock, rate),
                    "VICs {a}/{b}"
                );
                assert_eq!(
                    [mode.hdisplay, mode.hsync_start, mode.hsync_end, mode.htotal],
                    h
                );
                assert_eq!(
                    [mode.vdisplay, mode.vsync_start, mode.vsync_end, mode.vtotal],
                    v
                );
                assert_eq!(mode.flags, flags);
                assert_eq!(mode.source, MODE_SOURCE_EDID);
                assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut mode), 1);
            }
        }
    }

    #[test]
    fn cta_1080i_video_codes_report_the_wire_raster_and_field_rate() {
        let edid = cta_video_edid(&[0x85, 20, 39, 40, 46]);
        let mut mode = NvkmsModeTiming::default();
        let pos = MODE_FLAG_PHSYNC | MODE_FLAG_PVSYNC | MODE_FLAG_INTERLACE;
        let neg_v = MODE_FLAG_PHSYNC | MODE_FLAG_NVSYNC | MODE_FLAG_INTERLACE;
        // Stock mode-index replies for CTA VIC 5, 20, 39, 40 and 46.
        let rows = [
            (74_180, 59_940, [2008, 2052, 2200], [1084, 1094, 1124], pos),
            (74_250, 50_000, [2448, 2492, 2640], [1084, 1094, 1124], pos),
            (
                72_060,
                50_000,
                [1952, 2120, 2304],
                [1126, 1136, 1250],
                neg_v,
            ),
            (
                148_500,
                100_000,
                [2448, 2492, 2640],
                [1084, 1094, 1124],
                pos,
            ),
            (
                148_350,
                119_880,
                [2008, 2052, 2200],
                [1084, 1094, 1124],
                pos,
            ),
        ];
        for (i, (clock, rate, h, v, flags)) in rows.into_iter().enumerate() {
            assert_eq!(validate_mode_index_from_edid(&edid, i as u32, &mut mode), 0);
            assert_eq!((mode.hdisplay, mode.vdisplay), (1920, 1080));
            assert_eq!((mode.pixel_clock_khz, mode.refresh_mhz), (clock, rate));
            assert_eq!([mode.hsync_start, mode.hsync_end, mode.htotal], h);
            assert_eq!([mode.vsync_start, mode.vsync_end, mode.vtotal], v);
            assert_eq!(mode.flags, flags);
            assert_eq!(mode.source, MODE_SOURCE_EDID);
            assert!(validate_mode_timing(
                &mode,
                MAX_DISPLAY_WIDTH,
                MAX_DISPLAY_HEIGHT,
                MAX_PIXEL_CLOCK_KHZ
            )
            .is_ok());
        }
        assert_eq!(validate_mode_index_from_edid(&edid, 5, &mut mode), 1);
    }

    #[test]
    fn cta_720p_and_1080p_video_codes_match_stock_rasters_and_polarities() {
        let pos = MODE_FLAG_PHSYNC | MODE_FLAG_PVSYNC;
        let neg_h = MODE_FLAG_NHSYNC | MODE_FLAG_PVSYNC;
        let v720 = [720, 725, 730, 750];
        let v1080 = [1080, 1084, 1089, 1125];
        #[rustfmt::skip]
        let cases: &[(&[u8], u32, u32, [u32; 4], [u32; 4], u32)] = &[
            // 1280x720p (16:9 and 64:27 pairs plus VIC 62 negative-HSync quirk)
            (&[4, 69], 74_180, 59_940, [1280, 1390, 1430, 1650], v720, pos),
            (&[19, 68], 74_250, 50_000, [1280, 1720, 1760, 1980], v720, pos),
            (&[41, 70], 148_500, 100_000, [1280, 1720, 1760, 1980], v720, pos),
            (&[47, 71], 148_350, 119_880, [1280, 1390, 1430, 1650], v720, pos),
            (&[60, 65], 59_340, 23_976, [1280, 3040, 3080, 3300], v720, pos),
            (&[61, 66], 74_250, 25_000, [1280, 3700, 3740, 3960], v720, pos),
            (&[62], 74_180, 29_970, [1280, 3040, 3080, 3300], v720, neg_h),
            (&[67], 74_180, 29_970, [1280, 3040, 3080, 3300], v720, pos),
            (&[108, 109], 89_910, 47_950, [1280, 2240, 2280, 2500], v720, pos),
            // 1680x720p (64:27)
            (&[79], 59_340, 23_976, [1680, 3040, 3080, 3300], v720, pos),
            (&[80], 59_400, 25_000, [1680, 2908, 2948, 3168], v720, pos),
            (&[81], 59_340, 29_970, [1680, 2380, 2420, 2640], v720, pos),
            (&[82], 82_500, 50_000, [1680, 1940, 1980, 2200], v720, pos),
            (&[83], 98_900, 59_940, [1680, 1940, 1980, 2200], v720, pos),
            (&[84], 165_000, 100_000, [1680, 1740, 1780, 2000], [720, 725, 730, 825], pos),
            (&[85], 197_800, 119_880, [1680, 1740, 1780, 2000], [720, 725, 730, 825], pos),
            (&[110], 98_900, 47_950, [1680, 2490, 2530, 2750], v720, pos),
            // 1920x1080p (16:9 and 64:27 pairs, including VIC 33 25 Hz and VIC 64 100 Hz)
            (&[32, 72], 74_180, 23_976, [1920, 2558, 2602, 2750], v1080, pos),
            (&[33, 73], 74_250, 25_000, [1920, 2448, 2492, 2640], v1080, pos),
            (&[34, 74], 74_180, 29_970, [1920, 2008, 2052, 2200], v1080, pos),
            (&[111, 112], 148_350, 47_950, [1920, 2558, 2602, 2750], v1080, pos),
            (&[31, 75], 148_500, 50_000, [1920, 2448, 2492, 2640], v1080, pos),
            (&[16, 76], 148_350, 59_940, [1920, 2008, 2052, 2200], v1080, pos),
            (&[64, 77], 297_000, 100_000, [1920, 2448, 2492, 2640], v1080, pos),
            (&[63, 78], 296_700, 119_880, [1920, 2008, 2052, 2200], v1080, pos),
            // 2560x1080p (64:27 ultrawide)
            (&[86], 98_900, 23_976, [2560, 3558, 3602, 3750], [1080, 1084, 1089, 1100], pos),
            (&[87], 90_000, 25_000, [2560, 3008, 3052, 3200], v1080, pos),
            (&[88], 118_680, 29_970, [2560, 3328, 3372, 3520], v1080, pos),
            (&[113], 197_790, 47_950, [2560, 3558, 3602, 3750], [1080, 1084, 1089, 1100], pos),
            (&[89], 185_630, 50_000, [2560, 3108, 3152, 3300], v1080, pos),
            (&[90], 197_800, 59_940, [2560, 2808, 2852, 3000], [1080, 1084, 1089, 1100], pos),
            (&[91], 371_250, 100_000, [2560, 2778, 2822, 2970], [1080, 1084, 1089, 1250], pos),
            (&[92], 494_510, 119_880, [2560, 3108, 3152, 3300], [1080, 1084, 1089, 1250], pos),
        ];
        let mut mode = NvkmsModeTiming::default();
        for &(vics, clock, rate, h, v, flags) in cases {
            let edid = cta_video_edid(vics);
            assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
            assert_eq!(
                (mode.pixel_clock_khz, mode.refresh_mhz),
                (clock, rate),
                "VICs {vics:?}"
            );
            assert_eq!(
                [mode.hdisplay, mode.hsync_start, mode.hsync_end, mode.htotal],
                h,
                "VICs {vics:?}"
            );
            assert_eq!(
                [mode.vdisplay, mode.vsync_start, mode.vsync_end, mode.vtotal],
                v,
                "VICs {vics:?}"
            );
            assert_eq!(mode.flags, flags, "VICs {vics:?}");
            assert_eq!(
                validate_mode_timing(
                    &mode,
                    MAX_DISPLAY_WIDTH,
                    MAX_DISPLAY_HEIGHT,
                    MAX_PIXEL_CLOCK_KHZ
                ),
                Ok(())
            );
            assert_eq!(
                validate_mode_index_from_edid(&edid, 1, &mut mode),
                1,
                "VICs {vics:?} should collapse identical aspect-pair rasters"
            );
        }
    }

    #[test]
    fn cta_480i_240p_576i_288p_and_5k_8k_video_codes_match_stock_table() {
        let neg = MODE_FLAG_NHSYNC | MODE_FLAG_NVSYNC;
        let neg_i = neg | MODE_FLAG_INTERLACE;
        let pos = MODE_FLAG_PHSYNC | MODE_FLAG_PVSYNC;
        let h1440_480 = [1440, 1478, 1602, 1716];
        let h2880_480 = [2880, 2956, 3204, 3432];
        let v480i = [480, 488, 494, 524];
        let h1440_576 = [1440, 1464, 1590, 1728];
        let h2880_576 = [2880, 2928, 3180, 3456];
        let v576i = [576, 580, 586, 624];
        let v288p = [288, 290, 293, 312];
        #[rustfmt::skip]
        let cases: &[(&[u8], u32, u32, [u32; 4], [u32; 4], u32)] = &[
            // 480i and 240p (note VIC 12/13 use vfp=5 while VIC 8/9 use vfp=4)
            (&[6, 7], 27_000, 59_940, h1440_480, v480i, neg_i),
            (&[8, 9], 27_050, 59_940, h1440_480, [240, 244, 247, 263], neg),
            (&[10, 11], 54_000, 59_940, h2880_480, v480i, neg_i),
            (&[12, 13], 54_100, 59_940, h2880_480, [240, 245, 248, 263], neg),
            (&[50, 51], 54_000, 119_880, h1440_480, v480i, neg_i),
            (&[58, 59], 108_000, 239_760, h1440_480, v480i, neg_i),
            // 576i and 288p
            (&[21, 22], 27_000, 50_000, h1440_576, v576i, neg_i),
            (&[23, 24], 26_960, 50_000, h1440_576, v288p, neg),
            (&[25, 26], 54_000, 50_000, h2880_576, v576i, neg_i),
            (&[27, 28], 53_910, 50_000, h2880_576, v288p, neg),
            (&[44, 45], 54_000, 100_000, h1440_576, v576i, neg_i),
            (&[54, 55], 108_000, 200_000, h1440_576, v576i, neg_i),
            // 5120x2160p (5K2K; VIC 193 reports exact 120.000 Hz in stock EIA861B)
            (&[121], 395_600, 23_976, [5120, 7116, 7204, 7500], [2160, 2168, 2178, 2200], pos),
            (&[122], 396_000, 25_000, [5120, 6816, 6904, 7200], [2160, 2168, 2178, 2200], pos),
            (&[123], 395_600, 29_970, [5120, 5784, 5872, 6000], [2160, 2168, 2178, 2200], pos),
            (&[124], 741_730, 47_950, [5120, 5866, 5954, 6250], [2160, 2168, 2178, 2475], pos),
            (&[125], 742_500, 50_000, [5120, 6216, 6304, 6600], [2160, 2168, 2178, 2250], pos),
            (&[126], 741_760, 59_940, [5120, 5284, 5372, 5500], [2160, 2168, 2178, 2250], pos),
            (&[127], 1_485_000, 100_000, [5120, 6216, 6304, 6600], [2160, 2168, 2178, 2250], pos),
            (&[193], 1_485_000, 120_000, [5120, 5284, 5372, 5500], [2160, 2168, 2178, 2250], pos),
            // 7680x4320p (8K) and 10240x4320p (10K)
            (&[194, 202], 1_186_810, 23_976, [7680, 10_232, 10_408, 11_000], [4320, 4336, 4356, 4500], pos),
            (&[195, 203], 1_188_000, 25_000, [7680, 10_032, 10_208, 10_800], [4320, 4336, 4356, 4400], pos),
            (&[196, 204], 1_186_810, 29_970, [7680, 8232, 8408, 9000], [4320, 4336, 4356, 4400], pos),
            (&[197, 205], 2_373_530, 47_950, [7680, 10_232, 10_408, 11_000], [4320, 4336, 4356, 4500], pos),
            (&[198, 206], 2_376_000, 50_000, [7680, 10_032, 10_208, 10_800], [4320, 4336, 4356, 4400], pos),
            (&[199, 207], 2_373_620, 59_940, [7680, 8232, 8408, 9000], [4320, 4336, 4356, 4400], pos),
            (&[200, 208], 4_752_000, 100_000, [7680, 9792, 9968, 10_560], [4320, 4336, 4356, 4500], pos),
            (&[201, 209], 4_747_250, 119_880, [7680, 8032, 8208, 8800], [4320, 4336, 4356, 4500], pos),
            (&[210], 1_483_520, 23_976, [10_240, 11_732, 11_908, 12_500], [4320, 4336, 4356, 4950], pos),
            (&[211], 1_485_000, 25_000, [10_240, 12_732, 12_908, 13_500], [4320, 4336, 4356, 4400], pos),
            (&[212], 1_483_520, 29_970, [10_240, 10_528, 10_704, 11_000], [4320, 4336, 4356, 4500], pos),
            (&[213], 2_966_910, 47_950, [10_240, 11_732, 11_908, 12_500], [4320, 4336, 4356, 4950], pos),
            (&[214], 2_970_000, 50_000, [10_240, 12_732, 12_908, 13_500], [4320, 4336, 4356, 4400], pos),
            (&[215], 2_967_030, 59_940, [10_240, 10_528, 10_704, 11_000], [4320, 4336, 4356, 4500], pos),
            (&[216], 5_940_000, 100_000, [10_240, 12_432, 12_608, 13_200], [4320, 4336, 4356, 4500], pos),
            (&[217], 5_934_060, 119_880, [10_240, 10_528, 10_704, 11_000], [4320, 4336, 4356, 4500], pos),
        ];
        let mut mode = NvkmsModeTiming::default();
        for &(vics, clock, rate, h, v, flags) in cases {
            let edid = cta_video_edid(vics);
            if clock > MAX_PIXEL_CLOCK_KHZ {
                // In the table, but not offered: the ioctl could never accept it.
                for &vic in vics {
                    assert!(cta_vic_timing(vic, 0, 0).is_none(), "VIC {vic}");
                }
                mode = cta_vic_table(vics[0], 0, 0).unwrap_or_else(|| panic!("VICs {vics:?}"));
            } else {
                assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
                assert_eq!(
                    validate_mode_index_from_edid(&edid, 1, &mut NvkmsModeTiming::default()),
                    1,
                    "VICs {vics:?}"
                );
            }
            assert_eq!(
                (mode.pixel_clock_khz, mode.refresh_mhz),
                (clock, rate),
                "VICs {vics:?}"
            );
            assert_eq!(
                [mode.hdisplay, mode.hsync_start, mode.hsync_end, mode.htotal],
                h,
                "VICs {vics:?}"
            );
            assert_eq!(
                [mode.vdisplay, mode.vsync_start, mode.vsync_end, mode.vtotal],
                v,
                "VICs {vics:?}"
            );
            assert_eq!(mode.flags, flags, "VICs {vics:?}");
        }
    }

    #[test]
    fn cta_video_codes_above_the_clock_limit_do_not_replace_the_fallback_list() {
        let mut mode = NvkmsModeTiming::default();
        // VIC 200 (7680x4320 at 100 Hz) needs 4,752 MHz, above MAX_PIXEL_CLOCK_KHZ.
        let only_over_limit = cta_video_edid(&[200]);
        let fallback_count = FALLBACK_MODES.len() as u32;
        for index in 0..fallback_count {
            assert_eq!(
                validate_mode_index_from_edid(&only_over_limit, index, &mut mode),
                0
            );
            assert_eq!(mode.source, MODE_SOURCE_VESA, "index {index}");
        }
        assert_eq!(
            validate_mode_index_from_edid(&only_over_limit, fallback_count, &mut mode),
            1
        );

        // A usable code beside it is the only mode offered.
        let mixed = cta_video_edid(&[200, 16]);
        assert_eq!(validate_mode_index_from_edid(&mixed, 0, &mut mode), 0);
        assert_eq!(
            (mode.hdisplay, mode.vdisplay, mode.source),
            (1920, 1080, MODE_SOURCE_EDID)
        );
        assert_eq!(validate_mode_index_from_edid(&mixed, 1, &mut mode), 1);
    }

    #[test]
    fn cta_vic_table_covers_every_valid_code_and_rejects_forbidden_and_reserved() {
        let mut valid_count = 0usize;
        let mut offered_count = 0usize;
        for vic in 0u8..=255 {
            let expected_some = (1..=127).contains(&vic) || (193..=219).contains(&vic);
            let res = cta_vic_table(vic, 600, 340);
            assert_eq!(res.is_some(), expected_some, "VIC {vic}");
            let offered = cta_vic_timing(vic, 600, 340);
            assert_eq!(
                offered.is_some(),
                res.is_some_and(|m| m.pixel_clock_khz <= MAX_PIXEL_CLOCK_KHZ),
                "VIC {vic}"
            );
            offered_count += usize::from(offered.is_some());
            if let Some(m) = res {
                valid_count += 1;
                assert!(
                    m.hdisplay < m.hsync_start
                        && m.hsync_start < m.hsync_end
                        && m.hsync_end < m.htotal
                );
                assert!(
                    m.vdisplay < m.vsync_start
                        && m.vsync_start < m.vsync_end
                        && m.vsync_end < m.vtotal
                );
                assert!(m.htotal <= 0x7fff && m.vtotal <= 0x7fff);
                assert!(m.pixel_clock_khz > 0 && m.refresh_mhz > 0);
            }
        }
        assert_eq!(valid_count, 154);
        // 200, 201, 208, 209 and 213..=217 are above MAX_PIXEL_CLOCK_KHZ.
        assert_eq!(offered_count, 145);

        // A real desktop monitor's CTA Video Data Block (15 SVDs including VIC 7, 22, 33).
        let edid = cta_video_edid(&[1, 3, 4, 5, 7, 16, 18, 19, 20, 22, 31, 32, 33, 34, 63]);
        let mut mode = NvkmsModeTiming::default();
        let mut count = 0u32;
        let mut saw_1080p25 = false;
        while validate_mode_index_from_edid(&edid, count, &mut mode) == 0 {
            if mode.hdisplay == 1920 && mode.vdisplay == 1080 && mode.refresh_mhz == 25_000 {
                saw_1080p25 = true;
            }
            count += 1;
        }
        assert_eq!(count, 15);
        assert!(saw_1080p25);
    }

    #[test]
    fn cta_short_video_descriptors_select_the_stock_clock_and_refresh() {
        let mut edid = [0u8; 256];
        edid[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        edid[18..20].copy_from_slice(&[1, 4]);
        edid[38..54].fill(0x01);
        edid[126] = 1;
        edid[127] = edid[..127].iter().fold(0u8, |sum, &b| sum.wrapping_sub(b));
        edid[128..133].copy_from_slice(&[2, 3, 6, 0, 0x41]);

        for (vic, clock_khz, refresh_mhz) in [
            (63, 296_700, 119_880),
            (63 | 0x80, 296_700, 119_880),
            (1, 25_170, 59_940),
            (2, 27_000, 59_940),
            (3, 27_000, 59_940),
            (4, 74_180, 59_940),
            (16, 148_350, 59_940),
            (19, 74_250, 50_000),
            (31, 148_500, 50_000),
            (32, 74_180, 23_976),
            (34, 74_180, 29_970),
            (93, 296_700, 23_976),
            (95, 296_700, 29_970),
            (96, 594_000, 50_000),
            (97, 593_410, 59_940),
            (117, 1_188_000, 100_000),
            (118, 1_186_810, 119_880),
        ] {
            edid[133] = vic;
            edid[255] = edid[128..255]
                .iter()
                .fold(0u8, |sum, &b| sum.wrapping_sub(b));
            let mut mode = NvkmsModeTiming::default();
            assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
            assert_eq!(
                (mode.pixel_clock_khz, mode.refresh_mhz),
                (clock_khz, refresh_mhz),
                "SVD {vic}"
            );
            assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut mode), 1);
        }
    }

    #[test]
    fn dtd_sync_types_use_their_own_polarity_bits() {
        // 2000x1000 from the v4l-utils Dell UP2715K / Optomedia CMV535 capture.
        let mut dtd = [
            0xf1, 0x40, 0xd0, 0xa0, 0x72, 0xe8, 0x26, 0x30, 0x80, 0xd0, 0x3a, 0x00, 0x58, 0x54,
            0x21, 0x00, 0x00, 0x14,
        ];
        let mode = parse_dtd(&dtd, 0, 0, false).unwrap();
        assert_eq!((mode.hdisplay, mode.vdisplay), (2000, 1000));
        assert_eq!(mode.flags, MODE_FLAG_NHSYNC | MODE_FLAG_PVSYNC);
        for (sync_type, expected) in [
            (0x00, [6, 6, 6, 6]),  // analog composite
            (0x08, [6, 6, 6, 6]),  // bipolar analog composite
            (0x10, [6, 5, 6, 5]),  // digital composite, with/without serrations
            (0x18, [10, 9, 6, 5]), // digital separate
        ] {
            for (control, flags) in expected.into_iter().enumerate() {
                dtd[17] = sync_type | (control as u8) << 1;
                let mode = parse_dtd(&dtd, 0, 0, false).unwrap();
                assert_eq!(mode.flags, flags, "DTD flags {:#04x}", dtd[17]);
            }
        }
    }

    #[test]
    fn fixed_mode_virtual_edid_advertises_range_limits_only() {
        let edid = virtual_edid();
        assert_eq!(edid[24] & 1, 0, "continuous frequencies advertised");
        let (descriptors, _) = edid[54..126].as_chunks::<18>();
        let range = descriptors
            .iter()
            .find(|d| d[..4] == [0, 0, 0, 0xfd])
            .expect("display range limits descriptor");
        assert_eq!(range[10], 0x01, "fixed-mode display timing support");
    }

    #[test]
    fn dtd_image_dimensions_are_independent_of_monitor_size() {
        let edid = virtual_edid();
        let mut dtd = [0; 18];
        dtd.copy_from_slice(&edid[54..72]);
        for (width, height, image) in [
            (0u16, 0u16, [0, 0]),
            (587, 330, [587, 330]),
            (0, 300, [0, 300]),
            (470, 0, [470, 0]),
            (1, 0, [1, 0]),
            (2, 0, [2, 0]),
            (3, 0, [3, 0]),
            (4, 0, [4, 0]),
            (1, 1, [0, 0]),
            (5, 4, [0, 0]),
            (4, 3, [0, 0]),
            (15, 9, [0, 0]),
            (16, 9, [0, 0]),
            (16, 10, [0, 0]),
            (64, 27, [0, 0]),
            (256, 135, [0, 0]),
            (32, 9, [32, 9]),
        ] {
            dtd[12] = width as u8;
            dtd[13] = height as u8;
            dtd[14] = (((width >> 8) << 4) | (height >> 8)) as u8;
            let mode = parse_dtd(&dtd, 530, 300, false).unwrap();
            assert_eq!(mode.image_size_mm, image, "{width} by {height}");
        }

        let mut mode = NvkmsModeTiming::default();
        assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut mode), 0);
        assert_eq!(mode.image_size_mm, [0, 0]);
        assert_eq!((mode.width_mm, mode.height_mm), (530, 300));
    }

    #[test]
    fn edid_size_requires_both_axes_unless_the_dtd_supplies_its_own() {
        for (size, expected) in [
            ([79, 0], (0, 0)),
            ([0, 79], (0, 0)),
            ([0, 0], (0, 0)),
            ([53, 30], (530, 300)),
        ] {
            let mut edid = virtual_edid();
            edid[21..23].copy_from_slice(&size);
            for (image_size, dtd_expected) in [([0, 0, 0], expected), ([8, 41, 0x21], (520, 297))] {
                edid[66..69].copy_from_slice(&image_size);
                edid[127] =
                    0u8.wrapping_sub(edid[..127].iter().fold(0u8, |a, b| a.wrapping_add(*b)));
                let mut mode = NvkmsModeTiming::default();
                assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
                assert_eq!((mode.width_mm, mode.height_mm), dtd_expected);
                assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut mode), 0);
                assert_eq!((mode.width_mm, mode.height_mm), expected);
            }
        }
    }

    #[test]
    fn virtual_edid_parses_1080p_preferred_and_standard_modes() {
        let edid = virtual_edid();
        assert!(edid_base_block_valid(&edid));
        let mut mode = NvkmsModeTiming::default();
        assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
        assert_eq!(mode.hdisplay, 1920);
        assert_eq!(mode.vdisplay, 1080);
        assert_eq!(mode.pixel_clock_khz, 148_500);
        assert_eq!(mode.htotal, 2200);
        assert_eq!(mode.vtotal, 1125);
        assert_eq!(mode.preferred, 1);

        let mut count = 0u32;
        while validate_mode_index_from_edid(&edid, count, &mut mode) == 0 {
            assert_eq!(
                validate_mode_timing(
                    &mode,
                    MAX_DISPLAY_WIDTH,
                    MAX_DISPLAY_HEIGHT,
                    MAX_PIXEL_CLOCK_KHZ
                ),
                Ok(())
            );
            count += 1;
            assert!(count < 32);
        }
        assert!(count >= 5);

        let mut name = [0u8; 32];
        let nlen = extract_edid_monitor_name(&edid, &mut name);
        assert_eq!(&name[..nlen], b"NVDRIVER DP");
    }

    fn finalize_displayid_block(blk: &mut [u8; 128], end: usize) {
        blk[end] = blk[1..end].iter().fold(0u8, |a, b| a.wrapping_sub(*b));
        update_block_checksum(blk);
    }

    fn displayid2_extension(blocks: &[u8]) -> [u8; 128] {
        let mut ext = [0; 128];
        let end = 5 + blocks.len();
        ext[..5].copy_from_slice(&[0x70, 0x20, blocks.len() as u8, 2, 0]);
        ext[5..end].copy_from_slice(blocks);
        finalize_displayid_block(&mut ext, end);
        ext
    }

    fn formula_base(extensions: u8) -> [u8; 128] {
        let mut base = established_edid([0; 3]);
        base[19] = 4;
        base[126] = extensions;
        update_block_checksum(&mut base);
        base
    }

    #[test]
    fn displayid_formula_accepts_single_record_sections() {
        for tag in [0x24, 0x2a] {
            let ext = displayid2_extension(&[tag, 0, 6, 2, 0xff, 9, 0x9f, 5, 239]);
            let edid = [formula_base(1), ext].concat();
            let mut mode = NvkmsModeTiming::default();
            assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
            assert_eq!(mode.refresh_mhz, 240_000);
        }
    }

    #[test]
    fn displayid_formula_rasters_are_available_by_mode_index() {
        // 580.178.04 _nv000681kms with synthetic DisplayID 2.x sections.
        // The first four Type IX descriptors describe 2560x1440 at 240 Hz.
        // Type X adds RB3, 10-bit refresh rates and alternate blanking.
        #[rustfmt::skip]
        let ext = displayid2_extension(&[
            0x24, 0, 24,
            0, 0xff, 9, 0x9f, 5, 239,
            1, 0xff, 9, 0x9f, 5, 239,
            2, 0xff, 9, 0x9f, 5, 239,
            0x12, 0xff, 9, 0x9f, 5, 239,
            0x2a, 0, 6, 3, 0xff, 9, 0x9f, 5, 239,
            0x2a, 0x10, 7, 2, 0x7f, 7, 0x37, 4, 103, 1,
            0x2a, 0x20, 16,
            0x1b, 0x7f, 7, 0x37, 4, 103, 0x7d, 1,
            0x12, 0x7f, 7, 0x37, 4, 239, 0, 1,
        ]);
        let edid = [formula_base(1), ext].concat();
        let normal = MODE_FLAG_NHSYNC | MODE_FLAG_PVSYNC;
        let reduced = MODE_FLAG_PHSYNC | MODE_FLAG_NVSYNC;
        #[rustfmt::skip]
        let expected = [
            (1_442_500, 239_881, [2560, 2800, 3088, 3616], [1440, 1443, 1448, 1663], normal),
            (1_056_750, 239_970, [2560, 2608, 2640, 2720], [1440, 1443, 1448, 1619], reduced),
            (1_025_798, 240_000, [2560, 2568, 2600, 2640], [1440, 1605, 1613, 1619], reduced),
            (1_024_773, 239_760, [2560, 2568, 2600, 2640], [1440, 1605, 1613, 1619], reduced),
            (1_026_158, 240_084, [2560, 2568, 2600, 2640], [1440, 1605, 1613, 1619], reduced),
            (932_400, 360_000, [1920, 1928, 1960, 2000], [1080, 1281, 1289, 1295], reduced),
            (922_436, 360_126, [1920, 1928, 1960, 2064], [1080, 1153, 1161, 1241], reduced),
            (558_161, 239_760, [1920, 1928, 1960, 2000], [1080, 1150, 1158, 1164], reduced),
        ];
        let mut mode = NvkmsModeTiming::default();
        for (i, (clock, refresh, horizontal, vertical, flags)) in expected.into_iter().enumerate() {
            assert_eq!(validate_mode_index_from_edid(&edid, i as u32, &mut mode), 0);
            let mut reference = edid_raster(clock, horizontal, vertical, flags);
            reference.width_mm = 370;
            reference.height_mm = 230;
            assert_eq!(mode, reference, "index {i}");
            assert_eq!(mode.refresh_mhz, refresh);
        }
        assert_eq!(
            validate_mode_index_from_edid(&edid, expected.len() as u32, &mut mode),
            1
        );
    }

    #[test]
    fn displayid_formula_rejects_bad_records_without_losing_valid_neighbors() {
        #[rustfmt::skip]
        let ext = displayid2_extension(&[
            0x24, 0, 13,
            3, 0xff, 9, 0x9f, 5, 239, // RB3 requires Type X.
            2, 0xff, 9, 0x9f, 5, 239, 0, // A trailing byte cannot start another record.
            0x2a, 0x30, 9, 2, 0x7f, 7, 0x37, 4, 143, 0, 0, 0, // Unsupported stride.
            0x2a, 0x10, 28,
            2, 0x7f, 7, 0x37, 4, 255, 3, // Above the clock limit.
            3, 0x7f, 7, 0x38, 4, 143, 0, // RB3 needs a multiple of eight lines.
            2, 0xff, 0xff, 0xff, 0xff, 255, 3, // Out of range.
            2, 0x7f, 7, 0x37, 4, 143, 0,
            0x24, 0, 5, 2, 0xff, 9, 0x9f, 5, // Incomplete block.
            0x24, 0, 6, 1, 0xff, 9, 0x9f, 5, 239,
            0x2a, 0, 5, 2, 0xff, 9, 0x9f, 5,
            0x22, 0, 20, // Type VII 1920x1080 at 60 Hz
            0x13, 0x44, 2, 0, 0x7f, 7, 0x17, 1, 87, 0x80, 43, 0,
            0x37, 4, 44, 0, 3, 0x80, 4, 0,
        ]);
        let edid = [formula_base(1), ext].concat();
        let mut mode = NvkmsModeTiming::default();
        for (index, rate) in [(0, 240_000), (1, 144_000), (2, 239_970), (3, 60_000)] {
            assert_eq!(validate_mode_index_from_edid(&edid, index, &mut mode), 0);
            assert_eq!(mode.refresh_mhz, rate);
        }
        assert_eq!(validate_mode_index_from_edid(&edid, 4, &mut mode), 1);
        let mut bad = ext;
        bad[5 + usize::from(ext[2])] ^= 1;
        update_block_checksum(&mut bad);
        assert_eq!(
            validate_mode_index_from_edid(&[formula_base(1), bad].concat(), 0, &mut mode),
            0
        );
        assert_eq!(mode, FALLBACK_MODES[0]);
    }

    #[test]
    fn displayid_skips_oversized_type_ix_before_type_vii() {
        let mut blocks = std::vec::Vec::from([0x24, 0, 66]);
        for _ in 0..11 {
            blocks.extend_from_slice(&[2, 0xff, 9, 0x9f, 5, 239]); // 2560x1440 at 240 Hz
        }
        let mut full = blocks.clone();
        full.extend_from_slice(&[0x24, 0, 6, 1, 0xff, 9, 0x9f, 5, 239]);
        full.resize(121, 0);
        #[rustfmt::skip]
        blocks.extend_from_slice(&[
            0x22, 0, 20, // Type VII 1920x1080 at 60 Hz
            0x13, 0x44, 2, 0, 0x7f, 7, 0x17, 1, 87, 0x80, 43, 0,
            0x37, 4, 44, 0, 3, 0x80, 4, 0,
        ]);
        let edid = [formula_base(1), displayid2_extension(&blocks)].concat();
        let mut mode = NvkmsModeTiming::default();
        assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
        assert_eq!(
            (mode.hdisplay, mode.vdisplay, mode.refresh_mhz, mode.source),
            (1920, 1080, 60_000, MODE_SOURCE_EDID)
        );
        assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut mode), 1);

        // 580.178.04 stops before the next Type IX in a full payload.
        let edid = [formula_base(1), displayid2_extension(&full)].concat();
        assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
        assert_eq!(mode, FALLBACK_MODES[0]);
    }

    #[test]
    fn displayid_cvt_preserves_stock_rounding_at_high_pixel_clocks() {
        // _nv000652kms scales the blanking ratio when it exceeds one word.
        // Both normal CVT and RB1 report refresh through _nv002437kms.
        #[rustfmt::skip]
        let ext = displayid2_extension(&[
            0x24, 0, 18,
            0, 0x6f, 13, 0x9f, 5, 247, // 3440x1440 at 248 Hz
            0, 0xff, 14, 0x6f, 8, 143, // 3840x2160 at 144 Hz
            1, 0xff, 14, 0x6f, 8, 244, // 3840x2160 at 245 Hz
        ]);
        let edid = [formula_base(1), ext].concat();
        for (i, expected) in [
            (0, (4864, 2_015_500, 247_978)),
            (1, (5408, 1_829_250, 143_598)),
            (2, (4000, 2_386_250, 244_554)),
        ] {
            let mut mode = NvkmsModeTiming::default();
            assert_eq!(validate_mode_index_from_edid(&edid, i, &mut mode), 0);
            assert_eq!(
                (mode.htotal, mode.pixel_clock_khz, mode.refresh_mhz),
                expected
            );
        }
    }

    #[test]
    fn displayid_formula_reports_the_clock_from_stock_word_arithmetic() {
        // _nv000652kms and _nv000654kms form the clock numerator in a
        // 32-bit register. Even when it wraps, validate the resulting raster.
        #[rustfmt::skip]
        let ext = displayid2_extension(&[
            0x24, 0, 6, 0, 0xff, 19, 0x6f, 8, 139,
            0x2a, 0x10, 7, 2, 0xff, 14, 0x6f, 8, 243, 1,
        ]);
        let edid = [formula_base(1), ext].concat();
        for (i, expected) in [(0, (40_750, 2_409)), (1, (1_204_792, 109_531))] {
            let mut mode = NvkmsModeTiming::default();
            assert_eq!(validate_mode_index_from_edid(&edid, i, &mut mode), 0);
            assert_eq!((mode.pixel_clock_khz, mode.refresh_mhz), expected);
        }
    }

    #[test]
    fn displayid_formula_stops_at_padding_and_reserved_tags() {
        for tag in [0, 0x1f] {
            let ext = displayid2_extension(&[tag, 0, 0, 0x24, 0, 6, 2, 0xff, 9, 0x9f, 5, 239]);
            let mut mode = NvkmsModeTiming::default();
            assert_eq!(
                validate_mode_index_from_edid(&[formula_base(1), ext].concat(), 0, &mut mode),
                0
            );
            assert_eq!(mode, FALLBACK_MODES[0]);
        }
    }

    fn push_type9_1080p_rb2_blocks(out: &mut std::vec::Vec<u8>, first_rate_byte: u8, count: u8) {
        let mut written = 0u8;
        while written < count {
            let chunk = (count - written).min(10);
            out.extend_from_slice(&[0x24, 0, chunk * 6]);
            for i in 0..chunk {
                out.extend_from_slice(&[2, 0x7f, 7, 0x37, 4, first_rate_byte + written + i]);
            }
            written += chunk;
        }
    }

    #[test]
    fn displayid_formula_selection_crosses_batches_and_stops_at_128() {
        let mut edid = std::vec::Vec::from(formula_base(7));
        for block in 0..7u8 {
            let mut data = std::vec::Vec::new();
            push_type9_1080p_rb2_blocks(&mut data, 9 + 19 * block, 19);
            edid.extend_from_slice(&displayid2_extension(&data));
        }
        let mut mode = NvkmsModeTiming::default();
        for i in [0, 47, 48, 96, 127] {
            assert_eq!(validate_mode_index_from_edid(&edid, i, &mut mode), 0);
            assert_eq!(mode.refresh_mhz, (10 + i) * 1000);
        }
        assert_eq!(validate_mode_index_from_edid(&edid, 128, &mut mode), 1);

        // Fill every remaining extension with the same six CTA DTDs.
        // Each candidate needs a duplicate bit, even on the last pass.
        let detailed = many_detailed_timings_edid();
        edid[..128].copy_from_slice(&formula_base(u8::MAX));
        for _ in 7..u8::MAX {
            edid.extend_from_slice(&detailed[256..384]);
        }
        let (blocks, _) = edid.as_chunks::<128>();
        let timings = EdidTimings {
            base: &blocks[0],
            extensions: &blocks[1..],
        };
        let mut offered = 0;
        timings.visit(|_| {
            offered += 1;
            false
        });
        assert_eq!(offered, 128 + (255 - 7) * 6);
        assert!(offered <= MAX_OFFERS && offered as u32 <= timings.upper_bound());
        assert_eq!(validate_mode_index_from_edid(&edid, 133, &mut mode), 0);
        assert_eq!(validate_mode_index_from_edid(&edid, 134, &mut mode), 1);

        // Stock stages a decoded record before the KMS limit check. An
        // unsupported formula skips the record without consuming a slot.
        edid.truncate(8 * 128);
        edid[..128].copy_from_slice(&formula_base(7));
        let mut first = edid[133..254].to_vec();
        for (descriptor, count) in [
            ([2, 0xff, 14, 0x6f, 8, 255], 127), // 4K256 exceeds the pixel clock limit.
            ([2, 0, 64, 0xcf, 2, 59], 127),     // Wider than the display limit.
            ([7, 0xff, 9, 0x9f, 5, 239], 128),  // Reserved formula.
            ([2, 0xff, 0xff, 0xff, 0xff, 239], 128), // Unrepresentable RB2 totals.
        ] {
            first[3..9].copy_from_slice(&descriptor);
            edid[128..256].copy_from_slice(&displayid2_extension(&first));
            assert_eq!(
                validate_mode_index_from_edid(&edid, count - 1, &mut mode),
                0
            );
            assert_eq!(validate_mode_index_from_edid(&edid, count, &mut mode), 1);
        }
    }

    #[test]
    fn displayid2_rejected_type7_slot_accounting_and_cvt_min_inputs() {
        // Build 7 DisplayID 2.0 extensions: ext 1 holds 1 Type VII (20 B) + 15 Type IX
        // formulas (10 + 5 = 119 B <= 121 B); exts 2..=7 hold 19 Type IX formulas each
        // (114 formulas; 129 distinct formulas total at 10..=138 Hz).
        let build_edid = |type7: [u8; 20]| {
            let mut edid = std::vec::Vec::from(formula_base(7));
            let mut ext1 = std::vec::Vec::new();
            ext1.extend_from_slice(&[0x22, 0x00, 20]);
            ext1.extend_from_slice(&type7);
            push_type9_1080p_rb2_blocks(&mut ext1, 9, 15);
            edid.extend_from_slice(&displayid2_extension(&ext1));
            for blk in 0..6u8 {
                let mut data = std::vec::Vec::new();
                push_type9_1080p_rb2_blocks(&mut data, 9 + 15 + blk * 19, 19);
                edid.extend_from_slice(&displayid2_extension(&data));
            }
            edid
        };
        // Valid 1920x1080@60 base Type VII (148,500 kHz, H=1920+280 fp=88 sync=44, V=1080+45 fp=4 sync=5).
        let base_t7 = [
            0x13, 0x44, 0x02, 0x00, 0x7f, 0x07, 0x17, 0x01, 0x57, 0x80, 0x2b, 0x00, 0x37, 0x04,
            0x2c, 0x00, 0x03, 0x80, 0x04, 0x00,
        ];
        // 1. Raw-valid stereo Type VII (d[3] & 0x60 != 0) consumes 1 slot -> 127 formulas fit.
        let mut stereo_t7 = base_t7;
        stereo_t7[3] = 0x20;
        // 2. Raw-valid empty-back-porch Type VII (hblank == hfp + hsync: 80 == 48 + 32)
        //    passes non-strict raw decode and consumes 1 slot -> 127 formulas fit.
        let mut empty_bp_t7 = base_t7;
        empty_bp_t7[6..12].copy_from_slice(&[79, 0, 47, 0x80, 31, 0]);
        // 3. Raw-valid over-limit Type VII (2,400,001 kHz > MAX_PIXEL_CLOCK_KHZ) consumes 1 slot.
        let mut over_clock_t7 = base_t7;
        over_clock_t7[0..3].copy_from_slice(&[0x00, 0x9f, 0x24]);
        // 4. Raw-invalid Type VII (hblank < hfp + hsync: 79 < 48 + 32) skips without consuming a slot -> 128 fit.
        let mut raw_invalid_t7 = empty_bp_t7;
        raw_invalid_t7[6] = 78;

        let mut mode = NvkmsModeTiming::default();
        for (rec, expected_count, last_refresh) in [
            (stereo_t7, 127u32, 136_000u32),
            (empty_bp_t7, 127u32, 136_000u32),
            (over_clock_t7, 127u32, 136_000u32),
            (raw_invalid_t7, 128u32, 137_000u32),
        ] {
            let edid = build_edid(rec);
            assert_eq!(
                validate_mode_index_from_edid(&edid, expected_count - 1, &mut mode),
                0
            );
            assert_eq!(mode.refresh_mhz, last_refresh);
            assert_eq!(
                validate_mode_index_from_edid(&edid, expected_count, &mut mode),
                1
            );
        }

        // CVT minimum inputs checked before 8-pixel alignment: width 300 passes (aligning
        // to 296 for CVT/RB1 and staying 300 for RB2), width 299 fails all three, and RB3
        // applies its own rules independently.
        let rec = |opts: u8, w: u16, h: u16, rr: u8| {
            let w_enc = (w - 1).to_le_bytes();
            let h_enc = (h - 1).to_le_bytes();
            [opts, w_enc[0], w_enc[1], h_enc[0], h_enc[1], rr - 1]
        };
        for (f, expected_w) in [(0u8, 296u32), (1, 296), (2, 300)] {
            assert_eq!(
                displayid_formula_timing(&rec(f, 300, 200, 60), false).map(|m| m.hdisplay),
                Some(expected_w)
            );
            assert_eq!(
                displayid_formula_timing(&rec(f, 300, 200, 10), false).map(|m| m.hdisplay),
                Some(expected_w)
            );
            assert!(displayid_formula_timing(&rec(f, 299, 200, 60), false).is_none());
            assert!(displayid_formula_timing(&rec(f, 300, 199, 60), false).is_none());
            assert!(displayid_formula_timing(&rec(f, 300, 200, 9), false).is_none());
        }
        assert_eq!(
            displayid_formula_timing(&rec(3, 256, 160, 60), true).map(|m| m.hdisplay),
            Some(256)
        );
    }

    #[test]
    fn displayid_detailed_rasters_are_available_by_mode_index() {
        // Type I timing from the v4l-utils lg-34gn850b-dp capture.
        let lg = [
            0x66, 0x38, 0x01, 0x86, 0x6f, 0x0d, 0xef, 0x00, 0x2f, 0x80, 0x1f, 0x00, 0x9f, 0x05,
            0x45, 0x00, 0x02, 0x00, 0x09, 0x00,
        ];
        for (version, tag, revision, clock, preferred) in [
            (0x12, 0x03, 1, 799_750u32, 1),
            (0x20, 0x22, 1, 799_751, 1),
            (0x20, 0x22, 2, 799_751, 0),
        ] {
            let mut edid = [0u8; 256];
            edid[..128].copy_from_slice(&virtual_edid());
            edid[35..126].fill(0);
            edid[126] = 1;
            let checksum =
                |b: &[u8]| 0u8.wrapping_sub(b.iter().fold(0u8, |a, v| a.wrapping_add(*v)));
            edid[127] = checksum(&edid[..127]);
            let ext = &mut edid[128..];
            ext[..8].copy_from_slice(&[0x70, version, 23, 0, 0, tag, revision, 20]);
            ext[8..28].copy_from_slice(&lg);
            if tag == 0x22 {
                ext[8..11].copy_from_slice(&(clock - 1).to_le_bytes()[..3]);
            }
            ext[28] = checksum(&ext[1..28]);
            ext[127] = checksum(&ext[..127]);
            let mut mode = NvkmsModeTiming::default();
            assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
            assert_eq!((mode.pixel_clock_khz, mode.preferred), (clock, preferred));
            let mut reply = NvkmsModeTiming::default();
            assert_eq!(validate_mode_index_for_reply(&edid, 0, &mut reply), 0);
            let mut expected = mode;
            expected.preferred = 0;
            assert_eq!(reply, expected);

            // A clock without a usable raster does not promote DisplayID to base DTD 1.
            let mut invalid = edid;
            invalid[24] |= 2;
            invalid[54] = 1;
            invalid[127] = checksum(&invalid[..127]);
            assert_eq!(validate_mode_index_for_reply(&invalid, 0, &mut reply), 0);
            assert_eq!(reply, expected);
            assert_eq!(
                (mode.hdisplay, mode.hsync_start, mode.hsync_end, mode.htotal),
                (3440, 3488, 3520, 3680)
            );
            assert_eq!(
                (mode.vdisplay, mode.vsync_start, mode.vsync_end, mode.vtotal),
                (1440, 1443, 1453, 1510)
            );
            assert_eq!(mode.flags, MODE_FLAG_PHSYNC | MODE_FLAG_NVSYNC);
            assert_eq!(
                validate_mode_timing(
                    &mode,
                    MAX_DISPLAY_WIDTH,
                    MAX_DISPLAY_HEIGHT,
                    MAX_PIXEL_CLOCK_KHZ
                ),
                Ok(())
            );
            assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut mode), 1);

            // 580.178.04 Type I and Type VII decode 540-line fields. Both
            // produce a 1080-line frame and 60,000 mHz at 74.25 MHz.
            let field = [
                0x09, 0x22, 0x01, 0x14, 0x7f, 0x07, 0x17, 0x01, 0x57, 0x80, 0x2b, 0x00, 0x1b, 0x02,
                0x15, 0x00, 0x01, 0x80, 0x04, 0x00,
            ];
            let ext = &mut edid[128..];
            ext[8..28].copy_from_slice(&field);
            if tag == 0x03 {
                ext[8..11].copy_from_slice(&[0x00, 0x1d, 0x00]);
            }
            ext[28] = checksum(&ext[1..28]);
            ext[127] = checksum(&ext[..127]);
            assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
            assert_eq!(
                mode.flags,
                MODE_FLAG_PHSYNC | MODE_FLAG_PVSYNC | MODE_FLAG_INTERLACE
            );
            assert_eq!((mode.pixel_clock_khz, mode.refresh_mhz), (74_250, 60_000));
            assert_eq!(
                (mode.vdisplay, mode.vsync_start, mode.vsync_end, mode.vtotal),
                (1080, 1084, 1094, 1125)
            );
            assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut mode), 1);

            let unit = if tag == 0x03 { 10 } else { 1 };
            for (offset, value) in [(3, 0x34), (3, 0x54), (13, 0x7f), (15, 0x7f)] {
                let mut invalid = field;
                invalid[offset] = value;
                assert!(displayid_detailed_timing(&invalid, unit, revision, 0, 0).is_none());
            }
        }
    }

    #[test]
    fn preferred_dtd_follows_the_feature_byte_for_legacy_edids() {
        let mut edid = virtual_edid();
        // Make room for a second DTD. CTA 1080p120 uses the 1080p60 raster at twice the clock.
        edid.copy_within(54..108, 72);
        edid[72..74].copy_from_slice(&29_700u16.to_le_bytes()); // 297 MHz in 10 kHz units.
        for (revision, feature, first_preferred) in [
            (1, 0, 0),
            (1, 2, 1),
            (2, 0, 0),
            (2, 2, 1),
            (3, 0, 0),
            (3, 2, 1),
            (4, 0, 1),
            (4, 2, 1),
        ] {
            edid[19] = revision;
            edid[24] = feature;
            update_block_checksum(&mut edid);
            for (index, refresh_mhz, preferred, reply_preferred) in [
                (0, 60_000, first_preferred, u8::from(feature & 2 != 0)),
                (1, 120_000, 0, 0),
            ] {
                let mut mode = NvkmsModeTiming::default();
                assert_eq!(validate_mode_index_from_edid(&edid, index, &mut mode), 0);
                assert_eq!(
                    (mode.hdisplay, mode.vdisplay, mode.refresh_mhz),
                    (1920, 1080, refresh_mhz)
                );
                assert_eq!(
                    mode.preferred, preferred,
                    "EDID 1.{revision}, feature {feature:#04x}, mode index {index}"
                );
                let mut reply = NvkmsModeTiming::default();
                assert_eq!(validate_mode_index_for_reply(&edid, index, &mut reply), 0);
                mode.preferred = reply_preferred;
                assert_eq!(reply, mode);
            }
        }
    }

    #[test]
    fn indexed_preference_follows_the_base_dtd_slot() {
        let mut base = virtual_edid();
        base[24] |= 2;
        base[35..54].fill(0);
        let dtd: [u8; 18] = base[54..72].try_into().unwrap();
        // HDMI VIC 1 precedes base DTDs on stock. Check the actual timing,
        // independent of whether the selector places the vendor mode first.
        for vendor in [false, true] {
            for slot in 0..4 {
                base[54..126].fill(0);
                base[54 + slot * 18..72 + slot * 18].copy_from_slice(&dtd);
                update_block_checksum(&mut base);
                let mut edid = base.to_vec();
                if vendor {
                    let block = [0x6b, 3, 0x0c, 0, 0x10, 0, 0, 0x3c, 0x20, 0, 0x20, 1];
                    edid = with_cta_data(edid, &block);
                }
                let mut mode = NvkmsModeTiming::default();
                let mut seen = 0;
                let count = 1 + u32::from(vendor);
                for i in 0..count {
                    assert_eq!(validate_mode_index_for_reply(&edid, i, &mut mode), 0);
                    match mode.pixel_clock_khz {
                        148_500 => {
                            assert_eq!(mode.preferred, u8::from(slot == 0));
                            seen += 1;
                        }
                        296_700 => assert_eq!(mode.preferred, 0),
                        _ => panic!("unexpected mode {mode:?}"),
                    }
                }
                assert_eq!(seen, 1);
                let last = mode;
                assert_eq!(validate_mode_index_for_reply(&edid, count, &mut mode), 1);
                assert_eq!(mode, last);
            }
        }
    }

    #[test]
    fn impossible_indices_leave_output_untouched() {
        let base_edid = virtual_edid();
        let sentinel = NvkmsModeTiming {
            pixel_clock_khz: 17,
            ..Default::default()
        };
        for index in [15, 63, u32::MAX] {
            let mut out = sentinel;
            assert_eq!(
                validate_mode_index_from_edid(&base_edid, index, &mut out),
                1
            );
            assert_eq!(out.pixel_clock_khz, 17);
        }
        let mut edid = [0u8; 256];
        edid[..128].copy_from_slice(&base_edid);
        edid[126] = 1;
        edid[127] = edid[127].wrapping_sub(1);
        edid[128] = 2;
        // Each possible DTD start byte, including malformed/truncated data.
        for start in 0..=255u8 {
            edid[130] = start;
            edid[255] = 0;
            edid[255] =
                0u8.wrapping_sub(edid[128..255].iter().fold(0u8, |a, &b| a.wrapping_add(b)));
            let mut out = sentinel;
            assert_eq!(validate_mode_index_from_edid(&edid, u32::MAX, &mut out), 1);
            assert_eq!(out.pixel_clock_khz, 17);
        }
    }

    #[test]
    fn selected_mode_source_distinguishes_edid_from_builtin_timings() {
        let mut mode = NvkmsModeTiming::default();
        let mut edid = virtual_edid();
        assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
        assert_eq!((mode.source, mode.preferred), (MODE_SOURCE_EDID, 1));

        edid[35..126].fill(0);
        edid[127] = edid[..127].iter().fold(0u8, |sum, &b| sum.wrapping_sub(b));
        for timing in [&[][..], &edid[..]] {
            for index in 0..5 {
                assert_eq!(validate_mode_index_from_edid(timing, index, &mut mode), 0);
                assert_eq!((mode.source, mode.preferred), (MODE_SOURCE_VESA, 0));
            }
        }

        // The same 1024x768 timing comes from EDID when its established bit is set.
        edid[36] = 0x08;
        edid[127] = edid[127].wrapping_sub(0x08);
        assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
        assert_eq!((mode.hdisplay, mode.vdisplay), (1024, 768));
        assert_eq!((mode.source, mode.preferred), (MODE_SOURCE_EDID, 0));
    }

    #[test]
    fn fallback_modes_activate_when_edid_empty_or_corrupt() {
        let mut mode = NvkmsModeTiming::default();
        assert_eq!(validate_mode_index_from_edid(&[], 0, &mut mode), 0);
        assert_eq!(mode.hdisplay, 1920);
        assert_eq!(mode.vdisplay, 1080);
        assert_eq!(validate_mode_index_from_edid(&[], 5, &mut mode), 1);

        let mut bad = virtual_edid();
        bad[127] ^= 0xff;
        assert!(!edid_base_block_valid(&bad));
        assert_eq!(validate_mode_index_from_edid(&bad, 0, &mut mode), 0);
    }

    #[test]
    fn detailed_timing_reports_the_nearest_millihertz() {
        let mut edid = virtual_edid();
        let mut mode = NvkmsModeTiming::default();
        // Use the fixture's 2200 by 1125 raster with clocks on either side
        // of a half-millihertz boundary and one exact integer refresh.
        for (clock_10khz, expected) in [(14_838u16, 59_952), (14_837, 59_947), (14_850, 60_000)] {
            edid[54..56].copy_from_slice(&clock_10khz.to_le_bytes());
            edid[127] = edid[..127].iter().fold(0u8, |sum, &b| sum.wrapping_sub(b));
            assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
            assert_eq!(mode.refresh_mhz, expected);
        }
    }

    #[test]
    fn validate_mode_timing_rejects_invalid_rasters() {
        let good = FALLBACK_MODES[0];
        assert_eq!(
            validate_mode_timing(
                &good,
                MAX_DISPLAY_WIDTH,
                MAX_DISPLAY_HEIGHT,
                MAX_PIXEL_CLOCK_KHZ
            ),
            Ok(())
        );
        let mut bad = good;
        bad.pixel_clock_khz = 0;
        assert_eq!(
            validate_mode_timing(
                &bad,
                MAX_DISPLAY_WIDTH,
                MAX_DISPLAY_HEIGHT,
                MAX_PIXEL_CLOCK_KHZ
            ),
            Err(EINVAL)
        );
        let mut bad_h = good;
        bad_h.hsync_start = bad_h.hdisplay;
        assert_eq!(
            validate_mode_timing(
                &bad_h,
                MAX_DISPLAY_WIDTH,
                MAX_DISPLAY_HEIGHT,
                MAX_PIXEL_CLOCK_KHZ
            ),
            Err(EINVAL)
        );
        let mut bad_tot = good;
        bad_tot.htotal = 0x8000;
        assert_eq!(
            validate_mode_timing(
                &bad_tot,
                MAX_DISPLAY_WIDTH,
                MAX_DISPLAY_HEIGHT,
                MAX_PIXEL_CLOCK_KHZ
            ),
            Err(EINVAL)
        );
    }

    #[test]
    fn distinct_refresh_rates_interlaced_dtd_and_cta_vic_modes_enumerate() {
        // A repeated preferred DTD collapses; a 62 Hz raster stays distinct.
        let mut edid = virtual_edid();
        edid.copy_within(54..72, 72);
        edid.copy_within(54..72, 90);
        edid[90..92].copy_from_slice(&15_345u16.to_le_bytes());
        update_block_checksum(&mut edid);
        let mut selected = NvkmsModeTiming::default();
        assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut selected), 0);
        assert_eq!((selected.pixel_clock_khz, selected.preferred), (153_450, 0));

        // 2. Interlaced 1080i DTD (540 field lines) normalizes to 1080 frame lines.
        let dtd_1080i: [u8; 18] = [
            0x01, 0x1d, // 74.25 MHz
            0x80, 0x18, 0x71, // hactive=1920, hblank=280
            0x1c, 0x16, 0x20, // vactive=540 (field), vblank=22 (field)
            0x58, 0x2c, // hsync_off=88, hsync_w=44
            0x25, 0x00, // vsync_off=2, vsync_w=5
            0x0f, 0x28, 0x21, 0x00, 0x00, 0x9e, // interlaced | digital separate +H +V
        ];
        let m1080i = parse_dtd(&dtd_1080i, 530, 300, false).expect("1080i DTD");
        assert_eq!(m1080i.hdisplay, 1920);
        assert_eq!(m1080i.vdisplay, 1080);
        assert_eq!(m1080i.vtotal, 1125);
        assert_eq!(m1080i.refresh_mhz, 60_000);
        assert_ne!(m1080i.flags & MODE_FLAG_INTERLACE, 0);

        // 3. CTA-861 Video Data Block VIC-only 4K60 (VIC 97) enumerates even when base block has 1080p60.
        let mut edid = [0u8; 256];
        edid[..128].copy_from_slice(&virtual_edid());
        edid[126] = 1; // 1 extension block
        let mut sum: u8 = 0;
        for b in &edid[..127] {
            sum = sum.wrapping_add(*b);
        }
        edid[127] = 0u8.wrapping_sub(sum);
        // CTA extension block with Video Data Block containing VIC 97 (3840x2160@60Hz).
        edid[128] = 0x02; // CTA tag
        edid[129] = 0x03; // rev 3
        edid[130] = 6; // DTDs start at byte 6
        edid[131] = 0x00;
        edid[132] = (2 << 5) | 1; // Video Data Block, length 1
        edid[133] = 97; // VIC 97 = 3840x2160@60
        let mut esum: u8 = 0;
        for b in &edid[128..255] {
            esum = esum.wrapping_add(*b);
        }
        edid[255] = 0u8.wrapping_sub(esum);

        let mut found_4k = false;
        let mut idx = 0u32;
        let mut mode = NvkmsModeTiming::default();
        while validate_mode_index_from_edid(&edid, idx, &mut mode) == 0 && idx < 32 {
            if mode.hdisplay == 3840 && mode.vdisplay == 2160 && mode.pixel_clock_khz == 593_410 {
                found_4k = true;
            }
            idx += 1;
        }
        assert!(found_4k, "CTA VIC-only 4K60 must be enumerated");
    }

    #[test]
    fn cta_2160p_video_codes_enumerate_valid_rasters() {
        let mut edid = [0u8; 256];
        edid[..128].copy_from_slice(&virtual_edid());
        edid[126] = 1;
        edid[127] = edid[127].wrapping_sub(1);
        edid[128..133].copy_from_slice(&[2, 3, 6, 0, 0x41]);
        for (rate, stock_clock_and_rate, (total, wide_sync, cinema_sync), [wide, cinema, ultra]) in [
            (24, (296_700, 23_976), (5500, 5116, 5116), [93, 98, 103]),
            (25, (297_000, 25_000), (5280, 4896, 5064), [94, 99, 104]),
            (30, (296_700, 29_970), (4400, 4016, 4184), [95, 100, 105]),
            (48, (593_380, 47_950), (5500, 5116, 5116), [114, 115, 116]),
            (50, (594_000, 50_000), (5280, 4896, 5064), [96, 101, 106]),
            (60, (593_410, 59_940), (4400, 4016, 4184), [97, 102, 107]),
            (
                100,
                (1_188_000, 100_000),
                (5280, 4896, 4896),
                [117, 218, 119],
            ),
            (
                120,
                (1_186_810, 119_880),
                (4400, 4016, 4184),
                [118, 219, 120],
            ),
        ] {
            for (vic, width, sync) in [
                (wide, 3840, wide_sync),
                (cinema, 4096, cinema_sync),
                (ultra, 3840, wide_sync),
            ] {
                edid[133] = vic;
                edid[255] = edid[128..255]
                    .iter()
                    .fold(0u8, |sum, &b| sum.wrapping_sub(b));
                let mut mode = NvkmsModeTiming::default();
                assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut mode), 0);
                assert_eq!(
                    (mode.hdisplay, mode.hsync_start, mode.hsync_end, mode.htotal),
                    (width, sync, sync + 88, total),
                    "VIC {vic}"
                );
                assert_eq!(
                    (mode.vdisplay, mode.vsync_start, mode.vsync_end, mode.vtotal),
                    (2160, 2168, 2178, 2250)
                );
                assert_eq!(mode.flags, MODE_FLAG_PHSYNC | MODE_FLAG_PVSYNC);
                let integer_clock_and_rate = (total * 2250 * rate / 1000, rate * 1000);
                assert!(
                    [integer_clock_and_rate, stock_clock_and_rate]
                        .contains(&(mode.pixel_clock_khz, mode.refresh_mhz)),
                    "VIC {vic}"
                );
                assert_eq!(
                    validate_mode_timing(
                        &mode,
                        MAX_DISPLAY_WIDTH,
                        MAX_DISPLAY_HEIGHT,
                        MAX_PIXEL_CLOCK_KHZ
                    ),
                    Ok(())
                );
            }
        }
    }

    /// `struct NvKmsDpyOutputColorParams` as a client fills it.
    fn color(format: Option<u32>, bpc: Option<u32>) -> [u8; 16] {
        let mut color = [0u8; 16];
        for (at, field) in [(0, format), (8, bpc)] {
            color[at..at + 4].copy_from_slice(&field.unwrap_or(0x55).to_le_bytes());
            color[at + 4] = field.is_some().into();
        }
        color
    }

    /// An EDID 1.4 whose display input byte is `input`, with `data` in a CTA extension.
    fn edid_with_input(input: u8, data: &[u8]) -> std::vec::Vec<u8> {
        let mut base = virtual_edid();
        (base[18], base[19], base[20], base[126]) = (1, 4, input, 0);
        update_block_checksum(&mut base);
        with_cta_data(base.to_vec(), data)
    }

    /// The HDMI vendor block: OUI, physical address and the byte with the deep color bits.
    const fn hdmi_block(caps: u8) -> [u8; 7] {
        [3 << 5 | 6, 0x03, 0x0c, 0x00, 0x10, 0x00, caps]
    }

    /// #3536 review (JoshyDo): a request that names an output color is answered for that color.
    #[test]
    fn a_requested_output_color_has_to_be_one_the_output_can_have() {
        let edid = edid_with_input(0xb5, &[]); // DisplayPort, 10 bits
        for (format, bpc, answer) in [
            (None, None, Ok(None)),
            (Some(0), None, Ok(None)),
            (None, Some(8), Ok(Some(8))),
            (Some(0), Some(10), Ok(Some(10))),
            // no output of nvdriver: YCbCr 4:2:2, 4:4:4, an unknown format, and the depths 6, 12 and 0
            (Some(1), None, Err(EINVAL)),
            (Some(2), Some(8), Err(EINVAL)),
            (Some(3), None, Err(EINVAL)),
            (Some(0), Some(6), Err(EINVAL)),
            (None, Some(12), Err(EINVAL)),
            (None, Some(0), Err(EINVAL)),
        ] {
            assert_eq!(
                requested_output_bpc(&edid, true, &color(format, bpc)),
                answer,
                "{format:?} {bpc:?}"
            );
        }
    }

    /// #3536 review: a DisplayPort display that takes 6 bits only has no RGB output of nvdriver, whether or not the
    /// request names a depth. Without a color there is nothing to refuse.
    #[test]
    fn a_6_bit_display_refuses_rgb_without_a_depth_too() {
        let edid = edid_with_input(0x95, &[]);
        assert_eq!(max_rgb_bpc(&edid, true), 6);
        for (format, bpc, answer) in [
            (Some(0), None, Err(EINVAL)),
            (Some(0), Some(6), Err(EINVAL)),
            (Some(0), Some(8), Err(EINVAL)),
            (None, Some(8), Err(EINVAL)),
            (None, None, Ok(None)),
        ] {
            assert_eq!(
                requested_output_bpc(&edid, true, &color(format, bpc)),
                answer,
                "{format:?} {bpc:?}"
            );
        }
        // 8 bits are enough for RGB without a depth
        let edid = edid_with_input(0xa5, &[]);
        assert_eq!(
            requested_output_bpc(&edid, true, &color(Some(0), None)),
            Ok(None)
        );
    }

    /// The limits of 615.71.09 `nvDpyGetOutputColorFormatInfo` for RGB.
    #[test]
    fn the_display_limits_the_depth_as_in_stock() {
        let (plain, deep) = (hdmi_block(0), hdmi_block(0x10));
        // the same block, said to be one byte and two bytes longer than the collection holds
        let longer = |by: u8| {
            let mut block = deep;
            block[0] += by;
            block
        };
        for (dp, input, data, max) in [
            // DisplayPort: the depth in the EDID's input byte
            (true, 0x95, &[][..], 6),
            (true, 0x85, &[], 6),
            (true, 0xa5, &[], 8),
            (true, 0xb5, &[], 10),
            (true, 0xc5, &[], 10),
            (true, 0x05, &[], 8), // an analog input
            // behind an adapter to HDMI the vendor block has to allow more than 8
            (true, 0xb2, &plain, 8),
            (true, 0xb2, &deep, 10),
            (true, 0xa2, &deep, 8),
            // HDMI and DVI: the vendor block alone
            (false, 0xb2, &[], 8),
            (false, 0xb2, &plain, 8),
            (false, 0xa2, &deep, 10),
            (false, 0xa2, &longer(1), 10),
            (false, 0xa2, &longer(2), 8),
        ] {
            let edid = edid_with_input(input, data);
            assert_eq!(
                max_rgb_bpc(&edid, dp),
                max,
                "dp {dp}, input {input:#x}, {data:x?}"
            );
        }
        // a dropped block does not hide the one of a later extension
        let two = with_cta_data(edid_with_input(0xa2, &longer(2)), &deep);
        assert_eq!(max_rgb_bpc(&two, false), 10);
        // EDID 1.3 does not tell a depth, and a damaged one nothing
        let mut old = edid_with_input(0xb5, &[]);
        let base = &mut old.as_chunks_mut::<128>().0[0];
        base[19] = 3;
        update_block_checksum(base);
        assert_eq!(max_rgb_bpc(&old, true), 8);
        assert_eq!(max_rgb_bpc(&[], true), 8);
        let mut damaged = edid_with_input(0xa2, &deep);
        damaged[200] ^= 1;
        assert_eq!(max_rgb_bpc(&damaged, false), 8);
    }

    #[test]
    fn cta_data_blocks_stop_at_the_first_timing() {
        let mut ext = [0u8; 128];
        ext[..9].copy_from_slice(&[2, 3, 9, 0, 0x41, 16, 0x64, 1, 2]);
        let blocks = |ext: &[u8; 128]| -> std::vec::Vec<(u8, usize, std::vec::Vec<u8>)> {
            cta_data_blocks(ext)
                .map(|b| (b.tag, b.len, b.data.to_vec()))
                .collect()
        };
        // the last block says more than the collection holds
        assert_eq!(
            blocks(&ext),
            [(2, 1, [16].to_vec()), (3, 4, [1, 2].to_vec())]
        );
        for (at, value) in [(1, 2), (2, 4), (2, 0)] {
            let mut none = ext;
            none[at] = value;
            assert!(blocks(&none).is_empty(), "{at} {value}");
        }
    }

    fn with_cta_data(mut edid: std::vec::Vec<u8>, data: &[u8]) -> std::vec::Vec<u8> {
        let base = &mut edid.as_chunks_mut::<128>().0[0];
        base[126] += 1;
        update_block_checksum(base);
        let mut ext = [0u8; 128];
        let end = 4 + data.len();
        ext[..4].copy_from_slice(&[2, 3, end as u8, 0]);
        ext[4..end].copy_from_slice(data);
        update_block_checksum(&mut ext);
        edid.extend_from_slice(&ext);
        edid
    }

    #[test]
    fn hdmi_vendor_codes_select_the_four_4k_timings() {
        // HDMI LLC block from the v4l-utils LG OLED C9 HDMI capture.
        let data = [
            0x6e, 3, 0x0c, 0, 0x10, 0, 0xb8, 0x3c, 0x20, 0, 0x80, 1, 2, 3, 4,
        ];
        let edid = with_cta_data(established_edid([0; 3]).to_vec(), &data);
        let mut mode = NvkmsModeTiming::default();
        for (index, clock, rate, h) in [
            (0, 297_000, 24_000, [4096, 5116, 5204, 5500]),
            (1, 296_700, 23_976, [3840, 5116, 5204, 5500]),
            (2, 297_000, 25_000, [3840, 4896, 4984, 5280]),
            (3, 296_700, 29_970, [3840, 4016, 4104, 4400]),
        ] {
            assert_eq!(validate_mode_index_from_edid(&edid, index, &mut mode), 0);
            assert_eq!((mode.pixel_clock_khz, mode.refresh_mhz), (clock, rate));
            assert_eq!(
                [mode.hdisplay, mode.hsync_start, mode.hsync_end, mode.htotal],
                h
            );
            assert_eq!(
                [mode.vdisplay, mode.vsync_start, mode.vsync_end, mode.vtotal],
                [2160, 2168, 2178, 2250]
            );
            assert_eq!(mode.flags, MODE_FLAG_PHSYNC | MODE_FLAG_PVSYNC);
            assert_eq!(
                (mode.source, mode.preferred, mode.image_size_mm),
                (MODE_SOURCE_EDID, 0, [0; 2])
            );
        }
        // A 60 Hz-only validation request rejects all four vendor modes.
        // Its previous VESA choices must still be reachable after them.
        for (i, fallback) in FALLBACK_MODES.iter().enumerate() {
            assert_eq!(
                validate_mode_index_from_edid(&edid, 4 + i as u32, &mut mode),
                0
            );
            assert_eq!(&mode, fallback);
        }
        assert_eq!(validate_mode_index_from_edid(&edid, 9, &mut mode), 1);
    }

    #[test]
    fn hdmi_vendor_codes_do_not_add_fallbacks_to_an_ordinary_mode_list() {
        let data = [0x6b, 3, 0x0c, 0, 0x10, 0, 0, 0x3c, 0x20, 0, 0x20, 1];
        // Established 640x480 at 60 Hz also uses a raster from FALLBACK_MODES.
        let edid = with_cta_data(established_edid([0x20, 0, 0]).to_vec(), &data);
        let mut mode = NvkmsModeTiming::default();
        for (index, width) in [(0, 640), (1, 3840)] {
            assert_eq!(validate_mode_index_from_edid(&edid, index, &mut mode), 0);
            assert_eq!((mode.hdisplay, mode.source), (width, MODE_SOURCE_EDID));
        }
        assert_eq!(validate_mode_index_from_edid(&edid, 2, &mut mode), 1);
    }

    #[test]
    fn hdmi_vendor_modes_follow_existing_indices_and_skip_duplicates() {
        let prefix = many_detailed_timings_edid();
        let video = [0x44, 95, 94, 93, 98];
        let old = with_cta_data(prefix.to_vec(), &video);
        // Both latency pairs precede the video list. VIC 4 repeats, VIC 5 is reserved.
        let vendor = [
            0x74, 3, 0x0c, 0, 0x20, 0, 0, 0x3c, 0xe0, 1, 2, 3, 4, 0, 0xc0, 1, 2, 3, 4, 4, 5,
        ];
        let edid = with_cta_data(old.clone(), &vendor);
        let mut mode = NvkmsModeTiming::default();
        let mut previous = NvkmsModeTiming::default();
        let mut index = 0;
        while validate_mode_index_from_edid(&old, index, &mut previous) == 0 {
            assert_eq!(validate_mode_index_from_edid(&edid, index, &mut mode), 0);
            assert_eq!(mode, previous);
            index += 1;
        }
        assert!(index > MODE_BATCH as u32);
        assert_eq!(validate_mode_index_from_edid(&edid, index, &mut mode), 0);
        // HDMI VIC 4 is integer 24 Hz, distinct from CTA VIC 98 at 23.976 Hz.
        assert_eq!((mode.hdisplay, mode.refresh_mhz), (4096, 24_000));
        assert_eq!(
            validate_mode_index_from_edid(&edid, index + 1, &mut mode),
            1
        );
    }

    #[test]
    fn hdmi_vendor_duplicate_retains_the_preferred_dtd_and_image_size() {
        let mut base = established_edid([0; 3]);
        base[19] = 4;
        // HDMI VIC 1 as a 3840x2160 DTD at 296.700 MHz with a 600x334 mm image.
        base[54..72].copy_from_slice(&[
            0xe6, 0x73, 0, 0x30, 0xf2, 0x70, 0x5a, 0x80, 0xb0, 0x58, 0x8a, 0, 0x58, 0x4e, 0x21, 0,
            0, 0x1e,
        ]);
        let data = [0x6d, 3, 0x0c, 0, 0x10, 0, 0, 0x3c, 0x20, 0, 0x60, 1, 2, 1];
        let edid = with_cta_data(base.to_vec(), &data);
        let mut mode = NvkmsModeTiming::default();
        assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
        assert_eq!((mode.refresh_mhz, mode.preferred), (29_970, 1));
        assert_eq!(mode.image_size_mm, [600, 334]);
        assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut mode), 0);
        assert_eq!((mode.refresh_mhz, mode.preferred), (25_000, 0));
        assert_eq!(validate_mode_index_from_edid(&edid, 2, &mut mode), 1);
    }

    #[test]
    fn hdmi_vendor_codes_stay_within_the_declared_video_list() {
        let base = established_edid([0; 3]);
        let mut mode = NvkmsModeTiming::default();
        // One latency pair, one VIC and two bytes of trailing 3D data.
        let valid = [
            0x6f, 3, 0x0c, 0, 0x10, 0, 0, 0x3c, 0xa0, 1, 2, 0x80, 0x22, 3, 1, 4,
        ];
        let edid = with_cta_data(base.to_vec(), &valid);
        assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
        assert_eq!((mode.hdisplay, mode.refresh_mhz), (3840, 23_976));
        assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut mode), 0);
        assert_eq!(mode, FALLBACK_MODES[0]);
        for (byte, value) in [
            (0, 0x70),  // Vendor block extends past the start of the DTDs.
            (1, 0x04),  // Unrelated OUI.
            (8, 0x80),  // HDMI video absent.
            (12, 0x02), // Only 3D data.
            (12, 0x80), // Four VICs requested, only three bytes left.
            (13, 0x83), // HDMI VICs have no native bit.
        ] {
            let mut data = valid;
            data[byte] = value;
            let edid = with_cta_data(base.to_vec(), &data);
            assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
            assert_eq!(mode.source, MODE_SOURCE_VESA, "byte {byte}");
        }
    }

    #[test]
    fn standard_timing_aspect_zero_depends_on_edid_revision() {
        let mut edid = [0u8; 128];
        edid[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        edid[18] = 1;
        edid[38..54].fill(0x01);
        edid[38] = 0x81; // 1280 horizontal pixels
        let mut mode = NvkmsModeTiming::default();
        for (revision, aspect, height) in [
            (2, 0x00, 1280),
            (3, 0x00, 800),
            (4, 0x00, 800),
            (2, 0x40, 960),
        ] {
            edid[19] = revision;
            edid[39] = aspect; // 60 Hz
            edid[127] = edid[..127].iter().fold(0u8, |sum, &b| sum.wrapping_sub(b));
            assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
            assert_eq!((mode.hdisplay, mode.vdisplay), (1280, height));
        }
    }

    #[test]
    fn additional_standard_timings_follow_the_base_entries() {
        let mut edid = virtual_edid();
        edid[35..37].copy_from_slice(&[0x2f, 0xdf]); // All twelve supported established timings.
        for (index, pair) in edid[38..54].as_chunks_mut::<2>().0.iter_mut().enumerate() {
            pair.copy_from_slice(&[0x81, 0xc0 + index as u8]); // 1280x720, 60..67 Hz
        }
        let descriptor = &mut edid[108..126];
        descriptor[..5].copy_from_slice(&[0, 0, 0, 0xfa, 0]);
        for (index, pair) in descriptor[5..17]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .enumerate()
        {
            pair.copy_from_slice(&[0x81, 0xc8 + index as u8]); // 68..73 Hz
        }
        descriptor[17] = 0x0a;
        update_block_checksum(&mut edid);
        let mut mode = NvkmsModeTiming::default();
        for index in 1..=14 {
            assert_eq!(validate_mode_index_from_edid(&edid, index, &mut mode), 0);
            assert_eq!(
                (mode.hdisplay, mode.vdisplay, mode.preferred),
                (1280, 720, 0)
            );
            assert_eq!((mode.refresh_mhz + 500) / 1000, 59 + index);
        }
        // The final established timing lies beyond the base-only bound of 24.
        assert_eq!(validate_mode_index_from_edid(&edid, 26, &mut mode), 0);
        assert_eq!((mode.hdisplay, mode.vdisplay), (1280, 1024));
        assert_eq!(validate_mode_index_from_edid(&edid, 27, &mut mode), 1);
        // A duplicate and an unused pair neither add modes nor truncate later entries.
        edid[113..117].copy_from_slice(&[0x81, 0xc0, 0x01, 0x01]);
        update_block_checksum(&mut edid);
        assert_eq!(validate_mode_index_from_edid(&edid, 9, &mut mode), 0);
        assert_eq!((mode.refresh_mhz + 500) / 1000, 70);
        assert_eq!(validate_mode_index_from_edid(&edid, 25, &mut mode), 1);
    }

    #[test]
    fn overflow_fingerprints_retain_the_pixel_clock_check() {
        let keys = [7, 7];
        let clocks = [40_000, 65_000];
        assert!(batch_contains(&keys, &[], 7, 72_000));
        assert!(batch_contains(&keys, &clocks, 7, 65_000));
        assert!(!batch_contains(&keys, &clocks, 7, 72_000));
    }

    #[test]
    fn repeated_vics_are_decoded_once_across_cta_blocks() {
        let mut base = virtual_edid();
        base[35..126].fill(0);
        base[126] = 2;
        update_block_checksum(&mut base);
        let mut extensions = [[0u8; 128]; 2];
        for (block, vic) in extensions.iter_mut().zip([16, 0x90]) {
            block[..6].copy_from_slice(&[2, 3, 6, 0, 0x41, vic]);
            update_block_checksum(block);
        }
        let edid = EdidTimings {
            base: &base,
            extensions: &extensions,
        };
        let mut offered = 0;
        edid.visit(|mode| {
            assert_eq!((mode.hdisplay, mode.vdisplay), (1920, 1080));
            offered += 1;
            false
        });
        assert_eq!(offered, 1);
    }

    fn many_detailed_timings_edid() -> [u8; 9 * 128] {
        let mut edid = [0u8; 9 * 128];
        let (base, extensions) = edid.split_at_mut(128);
        base.copy_from_slice(&virtual_edid());
        base[12..16].fill(0);
        base[35..38].copy_from_slice(&[0x21, 0, 0]); // Established 800x600 and 640x480.
        base[38..54].fill(1);
        // 800x600 twice, followed by 1024x768, all at 60 Hz.
        base[108..126].copy_from_slice(&[
            0, 0, 0, 0xfa, 0, 0x45, 0x40, 0x45, 0x40, 0x61, 0x40, 1, 1, 1, 1, 1, 1, 0x0a,
        ]);
        base[126] = 8;
        for (i, ext) in extensions.as_chunks_mut::<128>().0.iter_mut().enumerate() {
            // VIC 16, Video Capability and sRGB Colorimetry in the first CTA block.
            let data: &[u8] = if i == 0 {
                &[0x41, 16, 0xe2, 0, 0x4a, 0xe3, 5, 0, 0x20]
            } else {
                &[]
            };
            let start = 4 + data.len();
            ext[..4].copy_from_slice(&[2, 3, start as u8, 0x81]);
            ext[4..start].copy_from_slice(data);
            let (dtds, _) = ext[start..127].as_chunks_mut::<18>();
            for (j, dtd) in dtds.iter_mut().enumerate() {
                dtd.copy_from_slice(&base[54..72]);
                let clock = 15_000 + (6 * i + j) as u16 * 200;
                dtd[..2].copy_from_slice(&clock.to_le_bytes());
            }
        }
        for block in edid.as_chunks_mut::<128>().0 {
            update_block_checksum(block);
        }
        edid
    }

    #[test]
    fn short_and_detailed_timings_with_different_reported_rates_both_enumerate() {
        // VIC 4 reports the table rate; the DTD derives its rate from the same
        // 74.180 MHz clock and 1650 x 750 totals. Mode validation uses that rate.
        let dtd = [
            0xfa, 0x1c, 0x00, 0x72, 0x51, 0xd0, 0x1e, 0x20, 0x6e, 0x28, 0x55, 0x00, 0, 0, 0, 0, 0,
            0x1e,
        ];
        let mut cta = [0u8; 128];
        cta[..6].copy_from_slice(&[2, 3, 6, 0, 0x41, 4]);
        cta[6..24].copy_from_slice(&dtd);
        cta[24..42].copy_from_slice(&dtd);
        update_block_checksum(&mut cta);

        let prefix = many_detailed_timings_edid();
        for (prefix_blocks, first) in [(9, 50), (1, 1)] {
            let mut edid = prefix[..prefix_blocks * 128].to_vec();
            let base = &mut edid.as_chunks_mut::<128>().0[0];
            base[126] = prefix_blocks as u8;
            update_block_checksum(base);
            edid.extend_from_slice(&cta);

            let mut mode = NvkmsModeTiming::default();
            for (index, rate) in [(first, 59_940), (first + 1, 59_943)] {
                assert_eq!(validate_mode_index_from_edid(&edid, index, &mut mode), 0);
                assert_eq!((mode.pixel_clock_khz, mode.refresh_mhz), (74_180, rate));
            }
            // The identical second DTD contributes no extra index.
            assert_eq!(
                validate_mode_index_from_edid(&edid, first + 2, &mut mode),
                0
            );
            assert_eq!(mode.pixel_clock_khz, 40_000);
        }
    }

    #[test]
    fn repeated_standard_timings_after_many_detailed_modes_enumerate_once() {
        let edid = many_detailed_timings_edid();
        // The base DTD, VIC and 48 CTA DTDs precede the additional timings.
        // The last established VGA timing must remain reachable after both duplicates.
        let mut mode = NvkmsModeTiming::default();
        for (index, clock, preferred) in [
            (0, 148_500, 1),
            (49, 244_000, 0),
            (50, 40_000, 0),
            (51, 65_000, 0),
            (52, 25_175, 0),
        ] {
            TIMING_VISITS.set(0);
            assert_eq!(validate_mode_index_from_edid(&edid, index, &mut mode), 0);
            assert!(
                TIMING_VISITS.get() <= 2,
                "index {index} took {} passes",
                TIMING_VISITS.get()
            );
            assert_eq!(
                (mode.pixel_clock_khz, mode.preferred),
                (clock, preferred),
                "index {index}"
            );
        }
        let last = mode;
        TIMING_VISITS.set(0);
        assert_eq!(validate_mode_index_from_edid(&edid, 53, &mut mode), 1);
        assert!(
            TIMING_VISITS.get() <= 2,
            "end-of-list took {} passes",
            TIMING_VISITS.get()
        );
        assert_eq!(mode, last);

        // The same monitor crosses a third pass with a 24-entry batch.
        let (blocks, _) = edid.as_chunks::<128>();
        let timings = EdidTimings {
            base: &blocks[0],
            extensions: &blocks[1..],
        };
        let mut duplicates = [0; MAX_OFFERS.div_ceil(64)];
        let mut clocks = [0; 24];
        let mut third = NvkmsModeTiming::default();
        TIMING_VISITS.set(0);
        assert_eq!(
            timings.select::<24, _>(
                52,
                &mut third,
                Preference::Monitor,
                &mut duplicates,
                &mut clocks
            ),
            53
        );
        assert_eq!(third, last);
        assert_eq!(TIMING_VISITS.get(), 3);
    }

    #[test]
    fn standard_and_established_vga_keep_their_distinct_rasters() {
        let mut edid = [0u8; 128];
        edid[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        edid[18..20].copy_from_slice(&[1, 4]);
        edid[35] = 0x20; // Established 640x480 at 60 Hz
        edid[38..54].fill(0x01);
        edid[38..40].copy_from_slice(&[0x31, 0x40]); // Standard 640x480 at 60 Hz
        edid[127] = edid[..127].iter().fold(0u8, |sum, &b| sum.wrapping_sub(b));

        let mut mode = NvkmsModeTiming::default();
        for (index, clock, hstart, hend, vstart, vend, refresh) in [
            (0, 25_180, 648, 744, 482, 484, 59_952),
            (1, 25_175, 656, 752, 490, 492, 59_940),
        ] {
            assert_eq!(validate_mode_index_from_edid(&edid, index, &mut mode), 0);
            assert_eq!((mode.hdisplay, mode.vdisplay), (640, 480));
            assert_eq!((mode.htotal, mode.vtotal), (800, 525));
            assert_eq!(mode.flags, MODE_FLAG_NHSYNC | MODE_FLAG_NVSYNC);
            assert_eq!(
                (
                    mode.pixel_clock_khz,
                    mode.hsync_start,
                    mode.hsync_end,
                    mode.vsync_start,
                    mode.vsync_end,
                    mode.refresh_mhz
                ),
                (clock, hstart, hend, vstart, vend, refresh)
            );
        }
        assert_eq!(validate_mode_index_from_edid(&edid, 2, &mut mode), 1);
    }

    #[test]
    fn established_vga_72_keeps_its_rate_alongside_the_standard_timing() {
        let mut edid = established_edid([0x08, 0, 0]);
        edid[38..40].copy_from_slice(&[0x31, 0x4c]); // Also request 640x480 at 72 Hz via DMT.
        update_block_checksum(&mut edid);

        let mut standard = NvkmsModeTiming::default();
        let mut established = NvkmsModeTiming::default();
        assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut standard), 0);
        assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut established), 0);
        assert_eq!(standard.refresh_mhz, 72_809);
        assert_eq!(established.refresh_mhz, 72_000);
        // Both replies have the same raster, including the border-free sync positions.
        assert_eq!([established.hsync_start, established.hsync_end], [656, 696]);
        assert_eq!([established.vsync_start, established.vsync_end], [481, 484]);
        established.refresh_mhz = standard.refresh_mhz;
        assert_eq!(established, standard);
        assert_eq!(validate_mode_index_from_edid(&edid, 2, &mut established), 1);
    }

    #[test]
    fn standard_timings_use_dmt_then_the_edid_revisions_timing_formula() {
        let mut edid = established_edid([0; 3]);
        let mut mode = NvkmsModeTiming::default();
        let np = MODE_FLAG_NHSYNC | MODE_FLAG_PVSYNC;
        let pn = MODE_FLAG_PHSYNC | MODE_FLAG_NVSYNC;
        // LG 32UD99-W HDMI and DP both advertise 1152x864 at 60 Hz. The
        // different EDID revisions select GTF and CVT respectively.
        for (revision, pair, clock, rate, h, v, flags) in [
            (
                3,
                [0x71, 0x40],
                81_620,
                59_997,
                [1152, 1216, 1336, 1520],
                [864, 865, 868, 895],
                np,
            ),
            (
                4,
                [0x71, 0x40],
                81_750,
                59_959,
                [1152, 1216, 1336, 1520],
                [864, 867, 871, 897],
                np,
            ),
            // NVKMS has two fixed VGA-compatible 640x400 standard timings.
            (
                4,
                [0x31, 0x00],
                25_180,
                59_952,
                [640, 656, 752, 800],
                [400, 450, 452, 525],
                MODE_FLAG_NHSYNC | MODE_FLAG_NVSYNC,
            ),
            (
                3,
                [0x31, 0x0a],
                25_180,
                70_100,
                [640, 656, 752, 800],
                [400, 412, 414, 449],
                pn,
            ),
            (
                4,
                [0x31, 0x4c],
                31_500,
                72_809,
                [640, 656, 696, 832],
                [480, 481, 484, 520],
                MODE_FLAG_NHSYNC | MODE_FLAG_NVSYNC,
            ),
            // AOC C24G1 advertises DMT 0Dh as an ordinary two-byte timing.
            (
                3,
                [0x45, 0x7c],
                73_250,
                119_972,
                [800, 848, 880, 960],
                [600, 603, 607, 636],
                pn,
            ),
            (
                4,
                [0x45, 0x7c],
                73_250,
                119_972,
                [800, 848, 880, 960],
                [600, 603, 607, 636],
                pn,
            ),
        ] {
            edid[19] = revision;
            edid[38..40].copy_from_slice(&pair);
            update_block_checksum(&mut edid);
            assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
            assert_eq!((mode.pixel_clock_khz, mode.refresh_mhz), (clock, rate));
            assert_eq!(
                [mode.hdisplay, mode.hsync_start, mode.hsync_end, mode.htotal],
                h
            );
            assert_eq!(
                [mode.vdisplay, mode.vsync_start, mode.vsync_end, mode.vtotal],
                v
            );
            assert_eq!(mode.flags, flags);
            assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut mode), 1);
        }
    }

    #[test]
    fn standard_timing_uses_the_assigned_dmt_raster() {
        let mut edid = virtual_edid();
        edid[35..126].fill(0);
        edid[38..40].copy_from_slice(&[0x81, 0x8f]); // DMT 0x24
        edid[127] = edid[..127].iter().fold(0u8, |sum, &b| sum.wrapping_sub(b));
        let mut mode = NvkmsModeTiming::default();
        assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
        assert_eq!(mode.pixel_clock_khz, 135_000);
        assert_eq!(
            [mode.hdisplay, mode.hsync_start, mode.hsync_end, mode.htotal],
            [1280, 1296, 1440, 1688]
        );
        assert_eq!(
            [mode.vdisplay, mode.vsync_start, mode.vsync_end, mode.vtotal],
            [1024, 1025, 1028, 1066]
        );
        assert_eq!(mode.flags, MODE_FLAG_PHSYNC | MODE_FLAG_PVSYNC);
        assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut mode), 1);

        // The DMT 0x10 standard code and established bit describe one identical mode.
        edid[38..40].copy_from_slice(&[0x61, 0x40]);
        edid[36] = 0x08;
        edid[127] = edid[..127].iter().fold(0u8, |sum, &b| sum.wrapping_sub(b));
        assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
        assert_eq!(mode.pixel_clock_khz, 65_000);
        assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut mode), 1);
    }

    #[test]
    fn extract_edid_sync_limits_interlaced_dtd_and_drl_parity() {
        #[allow(clippy::too_many_arguments)]
        fn encode_dtd(
            dst: &mut [u8],
            pclk_10khz: u16,
            hactive: u16,
            hblank: u16,
            vactive: u16,
            vblank: u16,
            hsync_off: u16,
            hsync_w: u16,
            vsync_off: u16,
            vsync_w: u16,
            flags: u8,
        ) {
            dst[0] = (pclk_10khz & 0xff) as u8;
            dst[1] = (pclk_10khz >> 8) as u8;
            dst[2] = (hactive & 0xff) as u8;
            dst[3] = (hblank & 0xff) as u8;
            dst[4] = (((hactive >> 4) & 0xf0) | ((hblank >> 8) & 0x0f)) as u8;
            dst[5] = (vactive & 0xff) as u8;
            dst[6] = (vblank & 0xff) as u8;
            dst[7] = (((vactive >> 4) & 0xf0) | ((vblank >> 8) & 0x0f)) as u8;
            dst[8] = (hsync_off & 0xff) as u8;
            dst[9] = (hsync_w & 0xff) as u8;
            dst[10] = (((vsync_off & 0x0f) << 4) | (vsync_w & 0x0f)) as u8;
            dst[11] = ((((hsync_off >> 8) & 0x03) << 6)
                | (((hsync_w >> 8) & 0x03) << 4)
                | (((vsync_off >> 4) & 0x03) << 2)
                | ((vsync_w >> 4) & 0x03)) as u8;
            dst[17] = flags;
        }

        // 1. Clean single interlaced 1920x1080i DTD (74.25 MHz, 2200 x 562 field -> 60000 mHz).
        let mut edid = [0u8; 128];
        edid[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        edid[18] = 1;
        edid[19] = 4;
        encode_dtd(
            &mut edid[54..72],
            7425,
            1920,
            280,
            540,
            22,
            88,
            44,
            2,
            5,
            0x9e,
        );
        // Valid dummy display descriptors (tag 0x10) in unused slots.
        edid[72..76].copy_from_slice(&[0, 0, 0, 0x10]);
        edid[90..94].copy_from_slice(&[0, 0, 0, 0x10]);
        edid[108..112].copy_from_slice(&[0, 0, 0, 0x10]);
        update_block_checksum(&mut edid);

        let mut mode = NvkmsModeTiming::default();
        assert_eq!(validate_mode_index_from_edid(&edid, 0, &mut mode), 0);
        assert_eq!(validate_mode_index_from_edid(&edid, 1, &mut mode), 1);
        assert_eq!(mode.refresh_mhz, 60_000);
        assert_eq!(
            extract_edid_sync_limits(&edid),
            Some([33_750, 33_750, 60_000, 60_000])
        );

        // 1b. Odd HTotal interlaced DTD (73.70 MHz, 2201 x 562 field) truncates average field
        //     pixels to 1,238,062 before rounding -> 59,529 mHz (nvt_edid.c:598-614).
        let mut odd_edid = edid;
        encode_dtd(
            &mut odd_edid[54..72],
            7370,
            1920,
            281,
            540,
            22,
            88,
            44,
            2,
            5,
            0x9e,
        );
        update_block_checksum(&mut odd_edid);
        assert_eq!(validate_mode_index_from_edid(&odd_edid, 0, &mut mode), 0);
        assert_eq!(mode.refresh_mhz, 59_529);
        assert_eq!(
            extract_edid_sync_limits(&odd_edid),
            Some([33_485, 33_485, 59_529, 59_529])
        );

        // 1c. Separate malformed base-block fixture: low-level parse_dtd / mode enumeration skips
        //     0x01 empty blocks and excessive borders, but whole-EDID eligibility rejects them
        //     (nvt_edid.c:531-545, 2148-2169).
        let mut bad_base = edid;
        bad_base[72..90].fill(1); // empty 0x01 descriptor
        encode_dtd(
            &mut bad_base[90..108],
            14850,
            100,
            100,
            100,
            20,
            10,
            10,
            2,
            2,
            0x1e,
        );
        bad_base[90 + 15] = 50; // 2 * hborder == raw_hactive -> hvisible == 0
        update_block_checksum(&mut bad_base);
        assert_eq!(validate_mode_index_from_edid(&bad_base, 0, &mut mode), 0);
        assert_eq!(validate_mode_index_from_edid(&bad_base, 1, &mut mode), 1);
        assert_eq!(extract_edid_sync_limits(&bad_base), None);

        // Display descriptor with nonzero rsvd byte (byte 2) fails strong base validation.
        let mut bad_rsvd = edid;
        bad_rsvd[74] = 1;
        update_block_checksum(&mut bad_rsvd);
        assert_eq!(extract_edid_sync_limits(&bad_rsvd), None);

        // 2. EDID 1.4 0xFD with upper nibble set (0x1e): stock still applies low 4 bits.
        edid[72..90].fill(0);
        edid[72..76].copy_from_slice(&[0, 0, 0, 0xfd]);
        edid[76] = 0x1e; // V_MAX+255 (bit 1), H_MAX+255 (bit 3), H_MIN+255 (bit 2), upper bit 4 set
        edid[77] = 48;
        edid[78] = 100;
        edid[79] = 152;
        edid[80] = 152;
        update_block_checksum(&mut edid);
        assert_eq!(
            extract_edid_sync_limits(&edid),
            Some([407_000, 407_000, 48_000, 355_000])
        );

        // 3. Min-only offset flags (0x05) without max offset bits are ignored per nvt_edid.c:722-737.
        edid[76] = 0x05;
        update_block_checksum(&mut edid);
        assert_eq!(
            extract_edid_sync_limits(&edid),
            Some([152_000, 152_000, 48_000, 100_000])
        );

        // 4. Same 0xFD (V 50-120, H 0-0, no offsets) across EDID 1.4 bit-0 clear vs set vs EDID 1.3:
        //    - EDID 1.4 bit 0 clear: strong range check skipped, V overridden & DTD H kept.
        //    - EDID 1.4 bit 0 set (continuous frequency): strong check rejects whole EDID (None).
        //    - EDID 1.3: strong check rejects whole EDID (None).
        edid[19] = 4;
        edid[24] = 0x00;
        edid[76] = 0x00;
        edid[77] = 50;
        edid[78] = 120;
        edid[79] = 0;
        edid[80] = 0;
        update_block_checksum(&mut edid);
        assert_eq!(
            extract_edid_sync_limits(&edid),
            Some([33_750, 33_750, 50_000, 120_000])
        );

        let mut edid_14_cont = edid;
        edid_14_cont[24] = 0x01;
        update_block_checksum(&mut edid_14_cont);
        assert_eq!(extract_edid_sync_limits(&edid_14_cont), None);

        let mut edid_13 = edid;
        edid_13[19] = 3;
        edid_13[24] = 0x00;
        update_block_checksum(&mut edid_13);
        assert_eq!(extract_edid_sync_limits(&edid_13), None);

        // 5. Inverted nonzero 0xFD (V 120-50, H 30-80):
        //    - EDID 1.4 bit 0 clear: accepted & published verbatim without extra min <= max reject.
        //    - EDID 1.4 bit 0 set / EDID 1.3: rejected by strong DRL check.
        edid[77] = 120;
        edid[78] = 50;
        edid[79] = 30;
        edid[80] = 80;
        update_block_checksum(&mut edid);
        assert_eq!(
            extract_edid_sync_limits(&edid),
            Some([30_000, 80_000, 120_000, 50_000])
        );
        let mut inv_14_cont = edid;
        inv_14_cont[24] = 0x01;
        update_block_checksum(&mut inv_14_cont);
        assert_eq!(extract_edid_sync_limits(&inv_14_cont), None);
        let mut inv_13 = edid;
        inv_13[19] = 3;
        update_block_checksum(&mut inv_13);
        assert_eq!(extract_edid_sync_limits(&inv_13), None);

        // 6. Extension checks: invalid extension DTD alone is masked (ValidateEdid accepts),
        //    whereas truncated extension count or bad CTA checksum / offset rejects.
        let mut ext_edid = [0u8; 256];
        ext_edid[..128].copy_from_slice(&edid);
        ext_edid[77] = 50;
        ext_edid[78] = 120;
        ext_edid[126] = 1;
        update_block_checksum((&mut ext_edid[..128]).try_into().unwrap());
        assert_eq!(extract_edid_sync_limits(&ext_edid[..128]), None); // truncated
        ext_edid[128] = 0x02; // CTA-861
        ext_edid[129] = 0x03; // rev 3
        ext_edid[130] = 4; // DTD offset 4

        // Excessive-border DTD inside CTA extension block -> ERR_EXT_DTD is masked.
        encode_dtd(
            &mut ext_edid[132..150],
            14850,
            100,
            100,
            100,
            20,
            10,
            10,
            2,
            2,
            0x1e,
        );
        ext_edid[132 + 15] = 50;
        update_block_checksum((&mut ext_edid[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&ext_edid),
            Some([30_000, 80_000, 50_000, 120_000])
        );
        ext_edid[130] = 2; // invalid CTA DTD offset (1..=3)
        update_block_checksum((&mut ext_edid[128..256]).try_into().unwrap());
        assert_eq!(extract_edid_sync_limits(&ext_edid), None);
        ext_edid[130] = 4;
        ext_edid[255] = ext_edid[255].wrapping_add(1); // bad CTA checksum
        assert_eq!(extract_edid_sync_limits(&ext_edid), None);

        // 7. MAJOR 1: Strong validation checks byte 3 == 0xFD tag-only (first match + break)
        //    even on a nonzero-clock DTD slot whose hblank low byte is 0xFD (253), whereas
        //    endpoint extraction keeps the 00 00 00 FD prefix check (nvt_edid.c:2112-2137).
        let mut tag_edid = [0u8; 128];
        tag_edid[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        tag_edid[18] = 1;
        tag_edid[19] = 4;
        tag_edid[24] = 0x01; // continuous frequency bit set
        encode_dtd(
            &mut tag_edid[54..72],
            14850,
            1920,
            280,
            1080,
            45,
            88,
            44,
            4,
            5,
            0x1e,
        );
        // Second slot: nonzero 10 MHz clock, 240x320 active, 253x20 blanking -> bytes 3..6 = FD 00 40 14
        // (minV=64 > maxV=20 under strong DRL tag check, but valid DTD when bit 0 is clear).
        encode_dtd(
            &mut tag_edid[72..90],
            1000,
            240,
            253,
            320,
            20,
            16,
            32,
            3,
            5,
            0x1e,
        );
        assert_eq!(&tag_edid[75..79], &[0xfd, 0x00, 0x40, 0x14]);
        tag_edid[90..94].copy_from_slice(&[0, 0, 0, 0x10]);
        tag_edid[108..112].copy_from_slice(&[0, 0, 0, 0x10]);
        update_block_checksum(&mut tag_edid);
        assert_eq!(extract_edid_sync_limits(&tag_edid), None); // EDID 1.4 bit 0 set -> rejected

        let mut tag_edid_13 = tag_edid;
        tag_edid_13[19] = 3;
        tag_edid_13[24] = 0x00;
        update_block_checksum(&mut tag_edid_13);
        assert_eq!(extract_edid_sync_limits(&tag_edid_13), None); // EDID 1.3 -> rejected

        let mut tag_edid_14_clear = tag_edid;
        tag_edid_14_clear[24] = 0x00; // EDID 1.4 bit 0 clear -> skips strong DRL, keeps both DTDs
        update_block_checksum(&mut tag_edid_14_clear);
        // 10 MHz / 493 = 20,284 Hz; 10e9 / (493*340=167,620) = 59,659 mHz; 1080p60 = 67,500 Hz / 60,000 mHz.
        assert_eq!(
            extract_edid_sync_limits(&tag_edid_14_clear),
            Some([20_284, 67_500, 59_659, 60_000])
        );

        // 8. MAJOR 2a: Zero horizontal front porch DTD (hsync_off = 0) passes stock DTD parsing
        //    for sync limits (67,500 Hz / 60,000 mHz) while cmd-7 enumeration keeps its existing
        //    validate_mode_timing filter.
        let mut zero_hfp = [0u8; 128];
        zero_hfp[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        zero_hfp[18] = 1;
        zero_hfp[19] = 4;
        encode_dtd(
            &mut zero_hfp[54..72],
            14850,
            1920,
            280,
            1080,
            45,
            0, // zero horizontal front porch
            44,
            4,
            5,
            0x1e,
        );
        zero_hfp[72..76].copy_from_slice(&[0, 0, 0, 0x10]);
        zero_hfp[90..94].copy_from_slice(&[0, 0, 0, 0x10]);
        zero_hfp[108..112].copy_from_slice(&[0, 0, 0, 0x10]);
        update_block_checksum(&mut zero_hfp);
        assert_eq!(
            extract_edid_sync_limits(&zero_hfp),
            Some([67_500, 67_500, 60_000, 60_000])
        );
        assert_eq!(validate_mode_index_from_edid(&zero_hfp, 0, &mut mode), 0);
        assert_ne!(mode.source, MODE_SOURCE_EDID); // cmd-7 keeps per-mode HFP filter

        // 9. MAJOR 2b: VTB-EXT block (10 01 01 00 00 + 720p50 DTD at byte 5) contributes to
        //    sync limits ([37,500, 67,500, 50,000, 60,000]) while preserving cmd-7 enumeration.
        let mut vtb_edid = [0u8; 256];
        vtb_edid[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        vtb_edid[18] = 1;
        vtb_edid[19] = 4;
        encode_dtd(
            &mut vtb_edid[54..72],
            14850,
            1920,
            280,
            1080,
            45,
            88,
            44,
            4,
            5,
            0x1e,
        );
        vtb_edid[72..76].copy_from_slice(&[0, 0, 0, 0x10]);
        vtb_edid[90..94].copy_from_slice(&[0, 0, 0, 0x10]);
        vtb_edid[108..112].copy_from_slice(&[0, 0, 0, 0x10]);
        vtb_edid[126] = 1;
        update_block_checksum((&mut vtb_edid[..128]).try_into().unwrap());
        vtb_edid[128..133].copy_from_slice(&[0x10, 0x01, 0x01, 0x00, 0x00]);
        // 720p50 DTD: 74.25 MHz, 1280+700=1980, 720+30=750 -> 37,500 Hz / 50,000 mHz.
        encode_dtd(
            &mut vtb_edid[133..151],
            7425,
            1280,
            700,
            720,
            30,
            440,
            40,
            5,
            5,
            0x1e,
        );
        update_block_checksum((&mut vtb_edid[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&vtb_edid),
            Some([37_500, 67_500, 50_000, 60_000])
        );
        // cmd-7 enumeration remains unchanged (base 1080p60 only).
        assert_eq!(validate_mode_index_from_edid(&vtb_edid, 0, &mut mode), 0);
        assert_eq!((mode.hdisplay, mode.vdisplay), (1920, 1080));
        assert_eq!(validate_mode_index_from_edid(&vtb_edid, 1, &mut mode), 1);

        // VTB rev 0 or over-length payload (> 122 B) is ignored per parseVTBExtension.
        let mut vtb_rev0 = vtb_edid;
        vtb_rev0[129] = 0;
        update_block_checksum((&mut vtb_rev0[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&vtb_rev0),
            Some([67_500, 67_500, 60_000, 60_000])
        );
        let mut vtb_over = vtb_edid;
        vtb_over[130] = 7; // 7 * 18 = 126 > 122
        update_block_checksum((&mut vtb_over[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&vtb_over),
            Some([67_500, 67_500, 60_000, 60_000])
        );

        // 10. VTB CVT 3-byte entries (stock raw NVT_EDID_DD_CVT_3BYTE_BLOCK view):
        //     - Normal CVT: 10 01 00 01 00 00 04 10 -> 1360x1024@85 (168.5 MHz, 1840x1078)
        //       extends limits to [67,500, 91,576, 60,000, 84,950].
        //     - Reduced blanking CVT-RB: 1920x1080@60 RB (0x4438, b2=0x08 -> 138.5 MHz, 2080x1111)
        //       extends limits to [66,587, 67,500, 59,934, 60,000].
        //     - CVT-RB followed by a VTB Standard Timing (81 C0 = 1280x720@60 -> 45,000 Hz)
        //       advances cursor by 3 bytes and yields [45,000, 67,500, 59,934, 60,000].
        let mut vtb_cvt = [0u8; 256];
        vtb_cvt[..128].copy_from_slice(&vtb_edid[..128]);
        vtb_cvt[128..136].copy_from_slice(&[0x10, 0x01, 0x00, 0x01, 0x00, 0x00, 0x04, 0x10]);
        update_block_checksum((&mut vtb_cvt[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&vtb_cvt),
            Some([67_500, 91_576, 60_000, 84_950])
        );

        let mut vtb_rb = [0u8; 256];
        vtb_rb[..128].copy_from_slice(&vtb_edid[..128]);
        vtb_rb[128..136].copy_from_slice(&[0x10, 0x01, 0x00, 0x01, 0x00, 0x38, 0x44, 0x08]);
        update_block_checksum((&mut vtb_rb[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&vtb_rb),
            Some([66_587, 67_500, 59_934, 60_000])
        );

        let mut vtb_rb_std = [0u8; 256];
        vtb_rb_std[..128].copy_from_slice(&vtb_edid[..128]);
        vtb_rb_std[128..138]
            .copy_from_slice(&[0x10, 0x01, 0x00, 0x01, 0x01, 0x38, 0x44, 0x08, 0x81, 0xc0]);
        update_block_checksum((&mut vtb_rb_std[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&vtb_rb_std),
            Some([45_000, 67_500, 59_934, 60_000])
        );

        // 11. Raw Standard Timing synthesis bypasses validate_mode_timing() on the limits path
        //     while cmd-7 enumeration keeps its existing filter (DMT 2Dh: 1400x1050@120, 90 7C,
        //     208 MHz, 1560x1050 -> [67,500, 133,333, 60,000, 126,984]).
        let mut vtb_dmt2d = [0u8; 256];
        vtb_dmt2d[..128].copy_from_slice(&vtb_edid[..128]);
        vtb_dmt2d[128..135].copy_from_slice(&[0x10, 0x01, 0x00, 0x00, 0x01, 0x90, 0x7c]);
        update_block_checksum((&mut vtb_dmt2d[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&vtb_dmt2d),
            Some([67_500, 133_333, 60_000, 126_984])
        );
        // Same DMT 2Dh in base Standard Timings contributes to limits but is filtered from cmd-7.
        let mut base_dmt2d = [0u8; 128];
        base_dmt2d.copy_from_slice(&vtb_edid[..128]);
        base_dmt2d[126] = 0;
        base_dmt2d[38] = 0x90;
        base_dmt2d[39] = 0x7c;
        update_block_checksum(&mut base_dmt2d);
        assert_eq!(
            extract_edid_sync_limits(&base_dmt2d),
            Some([67_500, 133_333, 60_000, 126_984])
        );
        assert_eq!(validate_mode_index_from_edid(&base_dmt2d, 0, &mut mode), 0);
        assert_eq!((mode.hdisplay, mode.vdisplay), (1920, 1080));
        assert_eq!(validate_mode_index_from_edid(&base_dmt2d, 1, &mut mode), 1);

        fn fill_vtb_std_blocks(
            edid: &mut [u8],
            specs: &[(usize, usize)],
            override_entry: Option<(usize, usize, [u8; 2])>,
        ) {
            for &(blk_idx, count) in specs {
                let b = &mut edid[blk_idx * 128..(blk_idx + 1) * 128];
                b[0..5].copy_from_slice(&[0x10, 0x01, 0x00, 0x00, count as u8]);
                for k in 0..count {
                    b[5 + k * 2] = 0xd1;
                    b[5 + k * 2 + 1] = 0xc0;
                }
                if let Some((ov_blk, ov_idx, pair)) = override_entry
                    && ov_blk == blk_idx
                {
                    b[5 + ov_idx * 2] = pair[0];
                    b[5 + ov_idx * 2 + 1] = pair[1];
                }
                update_block_checksum(b.try_into().unwrap());
            }
        }

        // 12. Stock 128-timing capacity cap (NVT_EDID_MAX_TOTAL_TIMING = 128) across sources:
        //     1 base DTD + 3 VTB blocks (61 + 61 + 6 STs): 127x D1 C0 (1080p60) + 1x 81 C0
        //     (720p60) as entry #129 stops at [67,500, 67,500, 60,000, 60,000]; putting 81 C0
        //     at entry #128 lowers min_h to 45,000.
        let mut cap_edid = [0u8; 512];
        cap_edid[..128].copy_from_slice(&vtb_edid[..128]);
        cap_edid[126] = 3;
        update_block_checksum((&mut cap_edid[..128]).try_into().unwrap());
        fill_vtb_std_blocks(
            &mut cap_edid,
            &[(1, 61), (2, 61), (3, 6)],
            Some((3, 5, [0x81, 0xc0])),
        );
        assert_eq!(
            extract_edid_sync_limits(&cap_edid),
            Some([67_500, 67_500, 60_000, 60_000])
        );
        // Move 81 C0 to entry #128 (index 4 of block 3): now included -> min_h drops to 45,000.
        fill_vtb_std_blocks(&mut cap_edid, &[(3, 6)], Some((3, 4, [0x81, 0xc0])));
        assert_eq!(
            extract_edid_sync_limits(&cap_edid),
            Some([45_000, 67_500, 60_000, 60_000])
        );

        // 13. CTA limits parity (recheck 4 Finding 1 & recheck 5 Finding 6):
        //     - Y420-only SVD VIC 96 (02 03 07 00 E2 0E 60 -> 594 MHz, 5280x2250@50):
        //       [67,500, 112,500, 50,000, 60,000].
        //     - Raw VIC 200 (>2400 MHz: 02 03 06 00 41 C8 -> 4752 MHz, 10560x4500@100):
        //       [67,500, 450,000, 60,000, 100,000], while cmd-7 still filters VIC 200 out.
        //     - Y420-only 1 kHz clock rounding (VIC 95 -> 296,703 kHz -> 67,433 Hz) vs
        //       ordinary+Y420 merge (no base DTD -> [67,432, 67,432, 29,970, 29,970] so an
        //       appended 67,433 Hz entry would raise max_h; and at the 128-entry cap, merging
        //       preserves slot #128 for 81 C0 -> min_h 45,000).
        //     - CTA DTD stops at first zero clock (bytes 4..21 zero, 720p50 DTD at byte 22 -> B).
        let mut cta_y420 = [0u8; 256];
        cta_y420[..128].copy_from_slice(&vtb_edid[..128]);
        cta_y420[128..135].copy_from_slice(&[0x02, 0x03, 0x07, 0x00, 0xe2, 0x0e, 0x60]);
        update_block_checksum((&mut cta_y420[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&cta_y420),
            Some([67_500, 112_500, 50_000, 60_000])
        );

        let mut cta_vic200 = [0u8; 256];
        cta_vic200[..128].copy_from_slice(&vtb_edid[..128]);
        cta_vic200[128..134].copy_from_slice(&[0x02, 0x03, 0x06, 0x00, 0x41, 0xc8]);
        update_block_checksum((&mut cta_vic200[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&cta_vic200),
            Some([67_500, 450_000, 60_000, 100_000])
        );
        assert_eq!(validate_mode_index_from_edid(&cta_vic200, 0, &mut mode), 0);
        assert_eq!((mode.hdisplay, mode.vdisplay), (1920, 1080));
        assert_eq!(validate_mode_index_from_edid(&cta_vic200, 1, &mut mode), 1);

        let mut cta_y420_95 = [0u8; 256];
        cta_y420_95[..128].copy_from_slice(&vtb_edid[..128]);
        cta_y420_95[128..135].copy_from_slice(&[0x02, 0x03, 0x07, 0x00, 0xe2, 0x0e, 0x5f]);
        update_block_checksum((&mut cta_y420_95[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&cta_y420_95),
            Some([67_433, 67_500, 29_970, 60_000])
        );
        // Without a masking 1080p60 base DTD, appending Y420 VIC 95 (67,433 Hz) would raise max_h.
        let mut cta_merge_95_bare = [0u8; 256];
        cta_merge_95_bare[..128].copy_from_slice(&vtb_edid[..128]);
        cta_merge_95_bare[54..72].fill(0);
        cta_merge_95_bare[57] = 0x10;
        for i in (38..54).step_by(2) {
            cta_merge_95_bare[i] = 0x01;
            cta_merge_95_bare[i + 1] = 0x01;
        }
        update_block_checksum((&mut cta_merge_95_bare[..128]).try_into().unwrap());
        cta_merge_95_bare[128..137]
            .copy_from_slice(&[0x02, 0x03, 0x09, 0x00, 0x41, 0x5f, 0xe2, 0x0e, 0x5f]);
        update_block_checksum((&mut cta_merge_95_bare[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&cta_merge_95_bare),
            Some([67_432, 67_432, 29_970, 29_970])
        );
        // At the 128-slot boundary, merged VIC 95 consumes 1 slot so 81 C0 fits at #128.
        let mut cta_merge_95_cap = [0u8; 640];
        cta_merge_95_cap[..128].copy_from_slice(&vtb_edid[..128]);
        cta_merge_95_cap[126] = 4;
        update_block_checksum((&mut cta_merge_95_cap[..128]).try_into().unwrap());
        cta_merge_95_cap[128..137]
            .copy_from_slice(&[0x02, 0x03, 0x09, 0x00, 0x41, 0x5f, 0xe2, 0x0e, 0x5f]);
        update_block_checksum((&mut cta_merge_95_cap[128..256]).try_into().unwrap());
        fill_vtb_std_blocks(
            &mut cta_merge_95_cap,
            &[(2, 61), (3, 61), (4, 4)],
            Some((4, 3, [0x81, 0xc0])),
        );
        assert_eq!(
            extract_edid_sync_limits(&cta_merge_95_cap),
            Some([45_000, 67_500, 29_970, 60_000])
        );

        let mut cta_zero_dtd = [0u8; 256];
        cta_zero_dtd[..128].copy_from_slice(&vtb_edid[..128]);
        cta_zero_dtd[128..132].copy_from_slice(&[0x02, 0x03, 0x04, 0x00]);
        cta_zero_dtd[128 + 22..128 + 40].copy_from_slice(&vtb_edid[133..151]);
        update_block_checksum((&mut cta_zero_dtd[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&cta_zero_dtd),
            Some([67_500, 67_500, 60_000, 60_000])
        );

        // 14. Base 0xF8 CVT3, 0xF7 Established III, and zero-clock Established II skip (Finding 2):
        let mut base_f8 = [0u8; 128];
        base_f8.copy_from_slice(&vtb_edid[..128]);
        base_f8[126] = 0;
        base_f8[72..90].fill(0);
        base_f8[72..81].copy_from_slice(&[0x00, 0x00, 0x00, 0xf8, 0x00, 0x01, 0xff, 0x10, 0x62]);
        update_block_checksum(&mut base_f8);
        assert_eq!(
            extract_edid_sync_limits(&base_f8),
            Some([67_500, 91_576, 60_000, 84_950])
        );

        let mut base_f7 = [0u8; 128];
        base_f7.copy_from_slice(&vtb_edid[..128]);
        base_f7[126] = 0;
        base_f7[72..90].fill(0);
        base_f7[72..79].copy_from_slice(&[0x00, 0x00, 0x00, 0xf7, 0x00, 0x0a, 0x80]);
        update_block_checksum(&mut base_f7);
        assert_eq!(
            extract_edid_sync_limits(&base_f7),
            Some([37_861, 67_500, 60_000, 85_080])
        );

        let mut base_est_zero = [0u8; 128];
        base_est_zero.copy_from_slice(&vtb_edid[..128]);
        base_est_zero[126] = 0;
        base_est_zero[36] = 0x10; // 1024x768@87i (zero clock in stock EDID_EST)
        update_block_checksum(&mut base_est_zero);
        assert_eq!(
            extract_edid_sync_limits(&base_est_zero),
            Some([67_500, 67_500, 60_000, 60_000])
        );

        // 15. Raw ST <320 cutoff removal and 0xFA EDID 1.4 revision gate (Finding 3):
        let mut base_st_304 = [0u8; 128];
        base_st_304.copy_from_slice(&vtb_edid[..128]);
        base_st_304[126] = 0;
        base_st_304[38] = 0x07;
        base_st_304[39] = 0x40;
        update_block_checksum(&mut base_st_304);
        assert_eq!(
            extract_edid_sync_limits(&base_st_304),
            Some([14_266, 67_500, 59_196, 60_000])
        );
        assert_eq!(validate_mode_index_from_edid(&base_st_304, 0, &mut mode), 0);
        assert_eq!((mode.hdisplay, mode.vdisplay), (1920, 1080));
        assert_eq!(validate_mode_index_from_edid(&base_st_304, 1, &mut mode), 1);

        let mut vtb_st_304 = [0u8; 256];
        vtb_st_304[..128].copy_from_slice(&vtb_edid[..128]);
        vtb_st_304[128..135].copy_from_slice(&[0x10, 0x01, 0x00, 0x00, 0x01, 0x07, 0x40]);
        update_block_checksum((&mut vtb_st_304[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&vtb_st_304),
            Some([14_266, 67_500, 59_196, 60_000])
        );

        let mut edid13_fa = [0u8; 128];
        edid13_fa.copy_from_slice(&vtb_edid[..128]);
        edid13_fa[19] = 3;
        edid13_fa[126] = 0;
        edid13_fa[72..90].fill(0);
        edid13_fa[72..79].copy_from_slice(&[0x00, 0x00, 0x00, 0xfa, 0x00, 0x81, 0xc0]);
        update_block_checksum(&mut edid13_fa);
        assert_eq!(
            extract_edid_sync_limits(&edid13_fa),
            Some([67_500, 67_500, 60_000, 60_000])
        );
        edid13_fa[19] = 4;
        update_block_checksum(&mut edid13_fa);
        assert_eq!(
            extract_edid_sync_limits(&edid13_fa),
            Some([45_000, 67_500, 60_000, 60_000])
        );

        // 16. Mixed-source 128-cap order without early VIC dedup or HDMI/EST reordering (Finding 4):
        //     - CTA repeated VIC 31 (42 1F 1F) consumes 2 slots + 1 base + 125 VTB STs = 128;
        //       81 C0 at #129 does not enter -> [56,250, 67,500, 50,000, 60,000].
        let mut cap_cta_dup = [0u8; 640];
        cap_cta_dup[..128].copy_from_slice(&vtb_edid[..128]);
        cap_cta_dup[126] = 4;
        update_block_checksum((&mut cap_cta_dup[..128]).try_into().unwrap());
        cap_cta_dup[128..135].copy_from_slice(&[0x02, 0x03, 0x07, 0x00, 0x42, 0x1f, 0x1f]);
        update_block_checksum((&mut cap_cta_dup[128..256]).try_into().unwrap());
        fill_vtb_std_blocks(
            &mut cap_cta_dup,
            &[(2, 61), (3, 61), (4, 4)],
            Some((4, 3, [0x81, 0xc0])),
        );
        assert_eq!(
            extract_edid_sync_limits(&cap_cta_dup),
            Some([56_250, 67_500, 50_000, 60_000])
        );

        //     - 127 entries (1 base + 126 VTB STs) + CTA HDMI VSDB with VIC 2 then VIC 4:
        //       wire order picks HDMI VIC 2 (25,000 mHz) for slot #128, not VIC 4 (24,000 mHz).
        let mut cap_hdmi_order = [0u8; 640];
        cap_hdmi_order[..128].copy_from_slice(&vtb_edid[..128]);
        cap_hdmi_order[126] = 4;
        update_block_checksum((&mut cap_hdmi_order[..128]).try_into().unwrap());
        fill_vtb_std_blocks(&mut cap_hdmi_order, &[(1, 61), (2, 61), (3, 4)], None);
        cap_hdmi_order[512..529].copy_from_slice(&[
            0x02, 0x03, 0x11, 0x00, 0x6c, 0x03, 0x0c, 0x00, 0x10, 0x00, 0x00, 0x00, 0x20, 0x00,
            0x40, 0x02, 0x04,
        ]);
        update_block_checksum((&mut cap_hdmi_order[512..640]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&cap_hdmi_order),
            Some([56_250, 67_500, 25_000, 60_000])
        );

        //     - 127 entries (1 base + 126 VTB STs) + Established 20 08 (640x480@60 & 1024x768@60):
        //       stock high-bit-first order picks 640x480@60 (H=31,469 Hz) before 1024x768@60.
        let mut cap_est_order = [0u8; 512];
        cap_est_order[..512].copy_from_slice(&cap_hdmi_order[..512]);
        cap_est_order[126] = 3;
        cap_est_order[35] = 0x20;
        cap_est_order[36] = 0x08;
        update_block_checksum((&mut cap_est_order[..128]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&cap_est_order),
            Some([31_469, 67_500, 60_000, 60_000])
        );

        // 17. Large VTB CVT 32-bit wrapping + /10 duty rescale (Finding 5 & recheck 5 Finding 6):
        //     10 01 00 01 00 E0 50 10 -> 7680x4320@85 -> stock wraps to 1,928,750 kHz /
        //     [67,500, 177,798, 39,110, 60,000] (39,110 mHz vs wide 39,197 mHz).
        let mut vtb_cvt_8k = [0u8; 256];
        vtb_cvt_8k[..128].copy_from_slice(&vtb_edid[..128]);
        vtb_cvt_8k[128..136].copy_from_slice(&[0x10, 0x01, 0x00, 0x01, 0x00, 0xe0, 0x50, 0x10]);
        update_block_checksum((&mut vtb_cvt_8k[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&vtb_cvt_8k),
            Some([67_500, 177_798, 39_110, 60_000])
        );

        // 18. DisplayID 2.0 section length contract, deferred Type VII transfer, and overflow -> None:
        let did20_t7: [u8; 20] = [
            0x09, 0x22, 0x01, 0x04, 0xff, 0x04, 0x71, 0x01, 0x6d, 0x80, 0x27, 0x00, 0xcf, 0x02,
            0x1d, 0x00, 0x04, 0x80, 0x04, 0x00,
        ];
        let mut did20_full = [0u8; 128];
        did20_full[0..8].copy_from_slice(&[0x70, 0x20, 0x79, 0x02, 0x00, 0x22, 0x00, 0x14]);
        did20_full[8..28].copy_from_slice(&did20_t7);
        finalize_displayid_block(&mut did20_full, 126);

        // DisplayID 2.0 alone with base DTD widens H min to 45,000 Hz.
        let mut did20_ok = [0u8; 256];
        did20_ok[..128].copy_from_slice(&vtb_edid[..128]);
        did20_ok[128..256].copy_from_slice(&did20_full);
        assert_eq!(
            extract_edid_sync_limits(&did20_ok),
            Some([45_000, 67_500, 60_000, 60_000])
        );

        // DisplayID 2.0 followed by 127 VTB STs fills 128 before deferred transfer -> overflow returns None!
        let mut did20_overflow = [0u8; 640];
        did20_overflow[..128].copy_from_slice(&vtb_edid[..128]);
        did20_overflow[126] = 4;
        update_block_checksum((&mut did20_overflow[..128]).try_into().unwrap());
        did20_overflow[128..256].copy_from_slice(&did20_full);
        fill_vtb_std_blocks(&mut did20_overflow, &[(2, 61), (3, 61), (4, 5)], None);
        assert_eq!(extract_edid_sync_limits(&did20_overflow), None);

        // Short DisplayID 2.0 section length (0x17 != 0x79) with valid section checksum at byte 28 is skipped -> B.
        let mut did20_short = [0u8; 256];
        did20_short[..128].copy_from_slice(&vtb_edid[..128]);
        did20_short[128..136].copy_from_slice(&[0x70, 0x20, 0x17, 0x02, 0x00, 0x22, 0x00, 0x14]);
        did20_short[136..156].copy_from_slice(&did20_t7);
        finalize_displayid_block((&mut did20_short[128..256]).try_into().unwrap(), 28);
        assert_eq!(
            extract_edid_sync_limits(&did20_short),
            Some([67_500, 67_500, 60_000, 60_000])
        );

        // 19. Horizontal-only 0xFD on an empty timing list preserves [30,000, 80,000, 0, 0]:
        let mut h_only_drl = [0u8; 128];
        h_only_drl[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        h_only_drl[18] = 1;
        h_only_drl[19] = 4;
        for i in (38..54).step_by(2) {
            h_only_drl[i] = 0x01;
            h_only_drl[i + 1] = 0x01;
        }
        h_only_drl[54..63].copy_from_slice(&[0x00, 0x00, 0x00, 0xfd, 0x00, 0x00, 0x00, 0x1e, 0x50]);
        for s in 1..4 {
            h_only_drl[54 + s * 18 + 3] = 0x10;
        }
        update_block_checksum(&mut h_only_drl);
        assert_eq!(
            extract_edid_sync_limits(&h_only_drl),
            Some([30_000, 80_000, 0, 0])
        );

        // 20. Embedded CTA (Tag 0x81) in DisplayID 1.3 & 2.0 (recheck 5 Finding 1):
        //     - DisplayID 2.0 Tag 0x81 VIC 31 -> [56,250, 67,500, 50,000, 60,000].
        //     - DisplayID 2.0 Y420-only uses DID2.0's own staged count (skipped when 0 despite
        //       base DTD; included once ordinary VIC 31 stages).
        //     - DisplayID 1.3 Tag 0x81 VIC 31 -> [56,250, 67,500, 50,000, 60,000].
        //     - DisplayID 2.0 Tag 0x81 + 127 VTB STs overflows deferred transfer -> None.
        let mut did20_cta = [0u8; 128];
        did20_cta[0..10]
            .copy_from_slice(&[0x70, 0x20, 0x79, 0x02, 0x00, 0x81, 0x00, 0x02, 0x41, 0x1f]);
        finalize_displayid_block(&mut did20_cta, 126);
        let mut did20_cta_edid = [0u8; 256];
        did20_cta_edid[..128].copy_from_slice(&vtb_edid[..128]);
        did20_cta_edid[128..256].copy_from_slice(&did20_cta);
        assert_eq!(
            extract_edid_sync_limits(&did20_cta_edid),
            Some([56_250, 67_500, 50_000, 60_000])
        );

        let mut did20_y420_empty = [0u8; 128];
        did20_y420_empty[0..11].copy_from_slice(&[
            0x70, 0x20, 0x79, 0x02, 0x00, 0x81, 0x00, 0x03, 0xe2, 0x0e, 0x60,
        ]);
        finalize_displayid_block(&mut did20_y420_empty, 126);
        let mut did20_y420_edid = [0u8; 256];
        did20_y420_edid[..128].copy_from_slice(&vtb_edid[..128]);
        did20_y420_edid[128..256].copy_from_slice(&did20_y420_empty);
        assert_eq!(
            extract_edid_sync_limits(&did20_y420_edid),
            Some([67_500, 67_500, 60_000, 60_000])
        );
        let mut did20_y420_nonempty = [0u8; 128];
        did20_y420_nonempty[0..13].copy_from_slice(&[
            0x70, 0x20, 0x79, 0x02, 0x00, 0x81, 0x00, 0x05, 0x41, 0x1f, 0xe2, 0x0e, 0x60,
        ]);
        finalize_displayid_block(&mut did20_y420_nonempty, 126);
        did20_y420_edid[128..256].copy_from_slice(&did20_y420_nonempty);
        assert_eq!(
            extract_edid_sync_limits(&did20_y420_edid),
            Some([56_250, 112_500, 50_000, 60_000])
        );

        let mut did13_cta_edid = [0u8; 256];
        did13_cta_edid[..128].copy_from_slice(&vtb_edid[..128]);
        did13_cta_edid[128..138]
            .copy_from_slice(&[0x70, 0x13, 0x05, 0x02, 0x00, 0x81, 0x03, 0x02, 0x41, 0x1f]);
        finalize_displayid_block((&mut did13_cta_edid[128..256]).try_into().unwrap(), 10);
        assert_eq!(
            extract_edid_sync_limits(&did13_cta_edid),
            Some([56_250, 67_500, 50_000, 60_000])
        );

        let mut did20_cta_overflow = did20_overflow;
        did20_cta_overflow[128..256].copy_from_slice(&did20_cta);
        assert_eq!(extract_edid_sync_limits(&did20_cta_overflow), None);

        // 21. CTA 119-SVD capacity, pre-header 1-byte over-collection SVD, and delayed HDMI VSDB
        //     replay on malformed short vendor block (recheck 5 Finding 2):
        let mut cta_119 = [0u8; 256];
        cta_119[..128].copy_from_slice(&vtb_edid[..128]);
        cta_119[128..132].copy_from_slice(&[0x02, 0x03, 0x7f, 0x00]);
        let mut pos = 132usize;
        for _ in 0..3 {
            cta_119[pos] = 0x5f;
            cta_119[pos + 1..pos + 32].fill(0x1f);
            pos += 32;
        }
        cta_119[pos] = 0x5a;
        cta_119[pos + 1..pos + 26].fill(0x1f);
        cta_119[pos + 26] = 0x60; // SVD #119 -> overall slot #120 -> VIC 96
        update_block_checksum((&mut cta_119[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&cta_119),
            Some([56_250, 112_500, 50_000, 60_000])
        );

        let mut cta_over1 = [0u8; 256];
        cta_over1[..128].copy_from_slice(&vtb_edid[..128]);
        cta_over1[128..135].copy_from_slice(&[0x02, 0x03, 0x05, 0x00, 0x41, 0x1f, 0x00]);
        update_block_checksum((&mut cta_over1[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&cta_over1),
            Some([56_250, 67_500, 50_000, 60_000])
        );

        let mut cta_short_vsdb = [0u8; 256];
        cta_short_vsdb[..128].copy_from_slice(&vtb_edid[..128]);
        cta_short_vsdb[128..147].copy_from_slice(&[
            0x02, 0x03, 0x13, 0x00, 0x6c, 0x03, 0x0c, 0x00, 0x10, 0x00, 0x00, 0x00, 0x20, 0x00,
            0x40, 0x02, 0x04, 0x61, 0x00,
        ]);
        update_block_checksum((&mut cta_short_vsdb[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&cta_short_vsdb),
            Some([67_500, 67_500, 60_000, 60_000])
        );

        // 22. EDID 1.3 HF-EEODB extension-count override (recheck 5 Finding 3):
        //     384 bytes, rev 1.3, base[126]=1, ext 1 = E2 78 02, ext 2 = 41 1F -> visits ext 2.
        let mut eeodb_edid = [0u8; 384];
        eeodb_edid[..128].copy_from_slice(&vtb_edid[..128]);
        eeodb_edid[19] = 3;
        eeodb_edid[126] = 1;
        update_block_checksum((&mut eeodb_edid[..128]).try_into().unwrap());
        eeodb_edid[128..135].copy_from_slice(&[0x02, 0x03, 0x07, 0x00, 0xe2, 0x78, 0x02]);
        update_block_checksum((&mut eeodb_edid[128..256]).try_into().unwrap());
        eeodb_edid[256..262].copy_from_slice(&[0x02, 0x03, 0x06, 0x00, 0x41, 0x1f]);
        update_block_checksum((&mut eeodb_edid[256..384]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&eeodb_edid),
            Some([56_250, 67_500, 50_000, 60_000])
        );
        // cmd-7 keeps its base[126] slice and does not pull ext 2.
        assert_eq!(validate_mode_index_from_edid(&eeodb_edid, 0, &mut mode), 0);
        assert_eq!(validate_mode_index_from_edid(&eeodb_edid, 1, &mut mode), 1);

        // 23. DisplayID 1.3 no inner checksum, DisplayID 2.0 block-error stop, and u16 blanking
        //     width narrowing in both DisplayID 1.3 and 2.0 (recheck 5 Finding 4):
        let mut did13_t1 = did20_t7;
        did13_t1[0..3].copy_from_slice(&[0x00, 0x1d, 0x00]); // 7425 * 10 kHz = 74,250 kHz
        let mut did13_bad_inner = [0u8; 256];
        did13_bad_inner[..128].copy_from_slice(&vtb_edid[..128]);
        did13_bad_inner[128..136]
            .copy_from_slice(&[0x70, 0x13, 0x17, 0x02, 0x00, 0x03, 0x00, 0x14]);
        did13_bad_inner[136..156].copy_from_slice(&did13_t1);
        // Leave inner checksum byte 28 = 0 (nonzero inner sum 0x63); repair outer EDID checksum.
        update_block_checksum((&mut did13_bad_inner[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&did13_bad_inner),
            Some([45_000, 67_500, 60_000, 60_000])
        );
        // cmd-7 keeps its inner section-checksum policy and skips the block.
        assert_eq!(
            validate_mode_index_from_edid(&did13_bad_inner, 0, &mut mode),
            0
        );
        assert_eq!(
            validate_mode_index_from_edid(&did13_bad_inner, 1, &mut mode),
            1
        );

        // DisplayID 2.0 malformed Type VII block (22 00 01 00) before valid 22 00 14 stops section -> B.
        let mut did20_err_stop = [0u8; 128];
        did20_err_stop[0..12].copy_from_slice(&[
            0x70, 0x20, 0x79, 0x02, 0x00, 0x22, 0x00, 0x01, 0x00, 0x22, 0x00, 0x14,
        ]);
        did20_err_stop[12..32].copy_from_slice(&did20_t7);
        finalize_displayid_block(&mut did20_err_stop, 126);
        let mut did20_err_edid = [0u8; 256];
        did20_err_edid[..128].copy_from_slice(&vtb_edid[..128]);
        did20_err_edid[128..256].copy_from_slice(&did20_err_stop);
        assert_eq!(
            extract_edid_sync_limits(&did20_err_edid),
            Some([67_500, 67_500, 60_000, 60_000])
        );

        // Blanking bytes 6..7 = FF FF wrap NvU16 HTotal to HVisible (1280 < 1430) -> rejected in both 2.0 & 1.3.
        let mut did20_wrap_t7 = did20_t7;
        did20_wrap_t7[6] = 0xff;
        did20_wrap_t7[7] = 0xff;
        let mut did20_wrap_blk = [0u8; 128];
        did20_wrap_blk[0..8].copy_from_slice(&[0x70, 0x20, 0x79, 0x02, 0x00, 0x22, 0x00, 0x14]);
        did20_wrap_blk[8..28].copy_from_slice(&did20_wrap_t7);
        finalize_displayid_block(&mut did20_wrap_blk, 126);
        let mut did20_wrap_edid = [0u8; 256];
        did20_wrap_edid[..128].copy_from_slice(&vtb_edid[..128]);
        did20_wrap_edid[128..256].copy_from_slice(&did20_wrap_blk);
        assert_eq!(
            extract_edid_sync_limits(&did20_wrap_edid),
            Some([67_500, 67_500, 60_000, 60_000])
        );

        let mut did13_wrap_t1 = did13_t1;
        did13_wrap_t1[6] = 0xff;
        did13_wrap_t1[7] = 0xff;
        let mut did13_wrap_edid = [0u8; 256];
        did13_wrap_edid[..128].copy_from_slice(&vtb_edid[..128]);
        did13_wrap_edid[128..136]
            .copy_from_slice(&[0x70, 0x13, 0x17, 0x02, 0x00, 0x03, 0x00, 0x14]);
        did13_wrap_edid[136..156].copy_from_slice(&did13_wrap_t1);
        update_block_checksum((&mut did13_wrap_edid[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&did13_wrap_edid),
            Some([67_500, 67_500, 60_000, 60_000])
        );

        // 24. Progressive DTD refresh via stock split-word axb_div_c (recheck 5 Finding 5):
        //     600 MHz, 3200+3200 x 3200+3200 -> 40,960,000 px -> stock wraps to 14,544 mHz
        //     (vs wide 14,648 mHz) and H=93,750 Hz -> [67,500, 93,750, 14,544, 60,000].
        let mut prog_wrap = [0u8; 128];
        prog_wrap.copy_from_slice(&vtb_edid[..128]);
        prog_wrap[126] = 0;
        encode_dtd(
            &mut prog_wrap[72..90],
            60_000,
            3200,
            3200,
            3200,
            3200,
            88,
            44,
            4,
            5,
            0x1e,
        );
        update_block_checksum(&mut prog_wrap);
        assert_eq!(
            extract_edid_sync_limits(&prog_wrap),
            Some([67_500, 93_750, 14_544, 60_000])
        );
        // cmd-7 shares parse_dtd_raw(), so this selectable progressive DTD also reports 14,544 mHz
        // and stays distinct in duplicate suppression from a matching DisplayID Type VII at 14,648 mHz.
        assert_eq!(validate_mode_index_from_edid(&prog_wrap, 1, &mut mode), 0);
        assert_eq!(
            (mode.hdisplay, mode.vdisplay, mode.refresh_mhz),
            (3200, 3200, 14_544)
        );
        let prog_did20_t7: [u8; 20] = [
            0xbf, 0x27, 0x09, 0x00, 0x7f, 0x0c, 0x7f, 0x0c, 0x57, 0x80, 0x2b, 0x00, 0x7f, 0x0c,
            0x7f, 0x0c, 0x03, 0x80, 0x04, 0x00,
        ];
        let mut prog_pair_did20 = [0u8; 128];
        prog_pair_did20[0..8].copy_from_slice(&[0x70, 0x20, 0x79, 0x02, 0x00, 0x22, 0x00, 0x14]);
        prog_pair_did20[8..28].copy_from_slice(&prog_did20_t7);
        finalize_displayid_block(&mut prog_pair_did20, 126);
        let mut prog_pair = [0u8; 256];
        prog_pair[..128].copy_from_slice(&prog_wrap);
        prog_pair[126] = 1;
        update_block_checksum((&mut prog_pair[..128]).try_into().unwrap());
        prog_pair[128..256].copy_from_slice(&prog_pair_did20);
        assert_eq!(validate_mode_index_from_edid(&prog_pair, 1, &mut mode), 0);
        assert_eq!(
            (mode.hdisplay, mode.vdisplay, mode.refresh_mhz),
            (3200, 3200, 14_544)
        );
        assert_eq!(validate_mode_index_from_edid(&prog_pair, 2, &mut mode), 0);
        assert_eq!(
            (mode.hdisplay, mode.vdisplay, mode.refresh_mhz),
            (3200, 3200, 14_648)
        );
        assert_eq!(validate_mode_index_from_edid(&prog_pair, 3, &mut mode), 1);

        // 25. DisplayID 2.0 Y420 break-on-success (recheck 6 Finding 1):
        //     - 70 20 79 02 00 81 00 06 41 1F E3 0E 5F 60 stages VIC 31 + Y420 VIC 95 and stops
        //       before VIC 96 -> [56,250, 67,500, 29,970, 60,000].
        //     - With 125 VTB STs (2 slots left), transfers 2 timings and keeps the range (not None).
        //     - A merged Y420 entry before the first new Y420 entry does not stop early.
        let mut did20_y420_two = [0u8; 128];
        did20_y420_two[0..14].copy_from_slice(&[
            0x70, 0x20, 0x79, 0x02, 0x00, 0x81, 0x00, 0x06, 0x41, 0x1f, 0xe3, 0x0e, 0x5f, 0x60,
        ]);
        finalize_displayid_block(&mut did20_y420_two, 126);
        let mut did20_y420_two_edid = [0u8; 256];
        did20_y420_two_edid[..128].copy_from_slice(&vtb_edid[..128]);
        did20_y420_two_edid[128..256].copy_from_slice(&did20_y420_two);
        assert_eq!(
            extract_edid_sync_limits(&did20_y420_two_edid),
            Some([56_250, 67_500, 29_970, 60_000])
        );

        let mut did20_y420_125 = [0u8; 640];
        did20_y420_125[..128].copy_from_slice(&vtb_edid[..128]);
        did20_y420_125[126] = 4;
        update_block_checksum((&mut did20_y420_125[..128]).try_into().unwrap());
        did20_y420_125[128..256].copy_from_slice(&did20_y420_two);
        fill_vtb_std_blocks(&mut did20_y420_125, &[(2, 61), (3, 61), (4, 3)], None);
        assert_eq!(
            extract_edid_sync_limits(&did20_y420_125),
            Some([56_250, 67_500, 29_970, 60_000])
        );

        let mut did20_y420_merge_first = [0u8; 128];
        did20_y420_merge_first[0..15].copy_from_slice(&[
            0x70, 0x20, 0x79, 0x02, 0x00, 0x81, 0x00, 0x07, 0x41, 0x5f, 0xe4, 0x0e, 0x5f, 0x1f,
            0x60,
        ]);
        finalize_displayid_block(&mut did20_y420_merge_first, 126);
        did20_y420_two_edid[128..256].copy_from_slice(&did20_y420_merge_first);
        assert_eq!(
            extract_edid_sync_limits(&did20_y420_two_edid),
            Some([56_250, 67_500, 29_970, 60_000])
        );

        // 26. Successive embedded CTA blocks retain descriptor arrays (recheck 6 Finding 2):
        //     - DisplayID 2.0 81(41 1F) then 81(E2 0E 60) + 125 VTB STs stages 31, then 31 again
        //       + 96 (3 entries > 2 slots) -> None.
        //     - Bare base + DisplayID 1.3 81(41 5F) then 81(E2 0E 5F) replays ordinary VIC 95
        //       and merges Y420 VIC 95 -> [67,432, 67,432, 29,970, 29,970].
        let mut did20_succ_cta = [0u8; 128];
        did20_succ_cta[0..16].copy_from_slice(&[
            0x70, 0x20, 0x79, 0x02, 0x00, 0x81, 0x00, 0x02, 0x41, 0x1f, 0x81, 0x00, 0x03, 0xe2,
            0x0e, 0x60,
        ]);
        finalize_displayid_block(&mut did20_succ_cta, 126);
        let mut did20_succ_125 = did20_y420_125;
        did20_succ_125[128..256].copy_from_slice(&did20_succ_cta);
        assert_eq!(extract_edid_sync_limits(&did20_succ_125), None);

        let mut did13_succ_cta = [0u8; 256];
        did13_succ_cta[..128].copy_from_slice(&cta_merge_95_bare[..128]);
        did13_succ_cta[128..144].copy_from_slice(&[
            0x70, 0x13, 0x0b, 0x02, 0x00, 0x81, 0x03, 0x02, 0x41, 0x5f, 0x81, 0x03, 0x03, 0xe2,
            0x0e, 0x5f,
        ]);
        finalize_displayid_block((&mut did13_succ_cta[128..256]).try_into().unwrap(), 16);
        assert_eq!(
            extract_edid_sync_limits(&did13_succ_cta),
            Some([67_432, 67_432, 29_970, 29_970])
        );

        // 27. NVRDB extended tag is 8, not InfoFrame tag 32 (recheck 6 Finding 3):
        let mut cta_ext32 = [0u8; 256];
        cta_ext32[..128].copy_from_slice(&vtb_edid[..128]);
        cta_ext32[128..136].copy_from_slice(&[0x02, 0x03, 0x08, 0x00, 0xe1, 0x20, 0x41, 0x1f]);
        update_block_checksum((&mut cta_ext32[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&cta_ext32),
            Some([56_250, 67_500, 50_000, 60_000])
        );
        let mut cta_ext08 = [0u8; 256];
        cta_ext08[..128].copy_from_slice(&vtb_edid[..128]);
        cta_ext08[128..136].copy_from_slice(&[0x02, 0x03, 0x08, 0x00, 0xe1, 0x08, 0x41, 0x1f]);
        update_block_checksum((&mut cta_ext08[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&cta_ext08),
            Some([67_500, 67_500, 60_000, 60_000])
        );

        // 28. CTA cursor consumption (audio triples), 4-VSDB retention cap, and DisplayID 1.3
        //     slot-0 vendor overwrite before short-block error (recheck 6 Finding 4):
        let mut cta_5th_vsdb = [0u8; 256];
        cta_5th_vsdb[..128].copy_from_slice(&vtb_edid[..128]);
        cta_5th_vsdb[128..161].copy_from_slice(&[
            0x02, 0x03, 0x21, 0x00, 0x63, 0x00, 0x00, 0x00, 0x63, 0x00, 0x00, 0x00, 0x63, 0x00,
            0x00, 0x00, 0x63, 0x00, 0x00, 0x00, 0x6c, 0x03, 0x0c, 0x00, 0x10, 0x00, 0x00, 0x00,
            0x20, 0x00, 0x40, 0x02, 0x04,
        ]);
        update_block_checksum((&mut cta_5th_vsdb[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&cta_5th_vsdb),
            Some([67_500, 67_500, 60_000, 60_000])
        );

        let mut cta_short_audio = [0u8; 256];
        cta_short_audio[..128].copy_from_slice(&vtb_edid[..128]);
        cta_short_audio[128..136]
            .copy_from_slice(&[0x02, 0x03, 0x08, 0x00, 0x21, 0x1f, 0x41, 0x1f]);
        update_block_checksum((&mut cta_short_audio[128..256]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&cta_short_audio),
            Some([67_500, 67_500, 60_000, 60_000])
        );

        let mut did13_vsdb_overwrite = [0u8; 384];
        did13_vsdb_overwrite[..128].copy_from_slice(&vtb_edid[..128]);
        did13_vsdb_overwrite[126] = 2;
        update_block_checksum((&mut did13_vsdb_overwrite[..128]).try_into().unwrap());
        did13_vsdb_overwrite[128..145].copy_from_slice(&[
            0x02, 0x03, 0x11, 0x00, 0x6c, 0x03, 0x0c, 0x00, 0x10, 0x00, 0x00, 0x00, 0x20, 0x00,
            0x40, 0x02, 0x04,
        ]);
        update_block_checksum((&mut did13_vsdb_overwrite[128..256]).try_into().unwrap());
        did13_vsdb_overwrite[256..270].copy_from_slice(&[
            0x70, 0x13, 0x09, 0x02, 0x00, 0x81, 0x03, 0x06, 0x63, 0x00, 0x00, 0x00, 0x61, 0x00,
        ]);
        finalize_displayid_block(
            (&mut did13_vsdb_overwrite[256..384]).try_into().unwrap(),
            14,
        );
        assert_eq!(
            extract_edid_sync_limits(&did13_vsdb_overwrite),
            Some([67_500, 67_500, 60_000, 60_000])
        );

        // 29. Interlaced DisplayID u32 denominator wrap before wide division (recheck 6 Finding 5):
        //     1,000,000 kHz, interlaced, 50000 x 50000 -> 50000 * 100001 wraps to 705,082,704 ->
        //     [20,000, 67,500, 2,837, 60,000].
        let mut did20_i_wrap_t7 = did20_t7;
        did20_i_wrap_t7[0..4].copy_from_slice(&[0x3f, 0x42, 0x0f, 0x14]);
        did20_i_wrap_t7[6..8].copy_from_slice(&[0x4f, 0xbe]);
        did20_i_wrap_t7[14..16].copy_from_slice(&[0x7f, 0xc0]);
        let mut did20_i_wrap_blk = [0u8; 128];
        did20_i_wrap_blk[0..8].copy_from_slice(&[0x70, 0x20, 0x79, 0x02, 0x00, 0x22, 0x00, 0x14]);
        did20_i_wrap_blk[8..28].copy_from_slice(&did20_i_wrap_t7);
        finalize_displayid_block(&mut did20_i_wrap_blk, 126);
        let mut did20_i_wrap_edid = [0u8; 256];
        did20_i_wrap_edid[..128].copy_from_slice(&vtb_edid[..128]);
        did20_i_wrap_edid[128..256].copy_from_slice(&did20_i_wrap_blk);
        assert_eq!(
            extract_edid_sync_limits(&did20_i_wrap_edid),
            Some([20_000, 67_500, 2_837, 60_000])
        );

        // 30. DisplayID 2.0 bad trailing padding status + retention and short-vendor error
        //     inside DisplayID 2.0 Tag 0x81 (recheck 6 Finding 6):
        let mut did20_bad_pad = [0u8; 128];
        did20_bad_pad[0..8].copy_from_slice(&[0x70, 0x20, 0x79, 0x02, 0x00, 0x22, 0x00, 0x14]);
        did20_bad_pad[8..28].copy_from_slice(&did20_t7); // 720p60 (45,000 Hz)
        did20_bad_pad[28..30].copy_from_slice(&[0x00, 0x01]); // type-0 padding with nonzero byte
        did20_bad_pad[30..35].copy_from_slice(&[0x81, 0x00, 0x02, 0x41, 0x1f]); // skipped 50 Hz
        finalize_displayid_block(&mut did20_bad_pad, 126);
        let mut pad_acc = SyncLimitsAcc::new();
        let mut pad_cta = CtaLimitsDest::empty();
        let mut pad_staged = 0usize;
        assert_eq!(
            limits_collect_displayid20_section(
                &[did20_full],
                0,
                &mut pad_cta,
                &mut pad_staged,
                &mut pad_acc,
            ),
            DisplayId20SectionOutcome::Ok
        );
        assert_eq!(
            limits_collect_displayid20_section(
                &[did20_bad_pad],
                0,
                &mut pad_cta,
                &mut pad_staged,
                &mut pad_acc,
            ),
            DisplayId20SectionOutcome::SectionErr
        );
        let mut did20_bad_pad_edid = [0u8; 256];
        did20_bad_pad_edid[..128].copy_from_slice(&vtb_edid[..128]);
        did20_bad_pad_edid[128..256].copy_from_slice(&did20_bad_pad);
        assert_eq!(
            extract_edid_sync_limits(&did20_bad_pad_edid),
            Some([45_000, 67_500, 60_000, 60_000])
        );

        let mut did20_short_vsdb = [0u8; 128];
        did20_short_vsdb[0..15].copy_from_slice(&[
            0x70, 0x20, 0x79, 0x02, 0x00, 0x81, 0x00, 0x04, 0x41, 0x1f, 0x61, 0x00, 0x22, 0x00,
            0x14,
        ]);
        did20_short_vsdb[15..35].copy_from_slice(&did20_t7);
        finalize_displayid_block(&mut did20_short_vsdb, 126);
        let mut did20_short_vsdb_edid = [0u8; 256];
        did20_short_vsdb_edid[..128].copy_from_slice(&vtb_edid[..128]);
        did20_short_vsdb_edid[128..256].copy_from_slice(&did20_short_vsdb);
        assert_eq!(
            extract_edid_sync_limits(&did20_short_vsdb_edid),
            Some([67_500, 67_500, 60_000, 60_000])
        );

        // 31. Invalid CTA header reached through EDID 1.3 HF-EEODB retains destination state and
        //     checks extension DTDs independently (recheck 7 Finding 1):
        //     - 1024-byte EDID 1.3 (byte 126 = 1): Ext 1 E2 78 07, Ext 2 41 1F, Ext 3 02 00 00 00
        //       (retains ext861_2 -> re-emits VIC 31), Ext 4-6 125 VTB STs (total 128), Ext 7
        //       720p60 DisplayID 2.0 Type VII -> deferred transfer overflows -> None.
        let mut eeodb_bad_cta = [0u8; 1024];
        eeodb_bad_cta[..128].copy_from_slice(&eeodb_edid[..128]);
        eeodb_bad_cta[128..135].copy_from_slice(&[0x02, 0x03, 0x07, 0x00, 0xe2, 0x78, 0x07]);
        update_block_checksum((&mut eeodb_bad_cta[128..256]).try_into().unwrap());
        eeodb_bad_cta[256..262].copy_from_slice(&[0x02, 0x03, 0x06, 0x00, 0x41, 0x1f]);
        update_block_checksum((&mut eeodb_bad_cta[256..384]).try_into().unwrap());
        eeodb_bad_cta[384..388].copy_from_slice(&[0x02, 0x00, 0x00, 0x00]);
        update_block_checksum((&mut eeodb_bad_cta[384..512]).try_into().unwrap());
        fill_vtb_std_blocks(&mut eeodb_bad_cta, &[(4, 61), (5, 61), (6, 3)], None);
        eeodb_bad_cta[896..1024].copy_from_slice(&did20_full);
        assert_eq!(extract_edid_sync_limits(&eeodb_bad_cta), None);

        //     - Control: HF-EEODB count 2 with Ext 2 `02 03 03` + 720p50 DTD at offset 3 parses
        //       the DTD independently -> [37,500, 67,500, 50,000, 60,000]; the same `02 03 03`
        //       inside the declared byte-126 span still fails strong validation -> None.
        let mut eeodb_off3_dtd = [0u8; 384];
        eeodb_off3_dtd[..256].copy_from_slice(&eeodb_edid[..256]);
        eeodb_off3_dtd[256..259].copy_from_slice(&[0x02, 0x03, 0x03]);
        eeodb_off3_dtd[259..277].copy_from_slice(&vtb_edid[133..151]);
        update_block_checksum((&mut eeodb_off3_dtd[256..384]).try_into().unwrap());
        assert_eq!(
            extract_edid_sync_limits(&eeodb_off3_dtd),
            Some([37_500, 67_500, 50_000, 60_000])
        );
        let mut declared_off3_dtd = [0u8; 256];
        declared_off3_dtd[..128].copy_from_slice(&eeodb_edid[..128]);
        declared_off3_dtd[128..256].copy_from_slice(&eeodb_off3_dtd[256..384]);
        assert_eq!(extract_edid_sync_limits(&declared_off3_dtd), None);

        // 32. DisplayID 1.3 embedded CTA final-byte SVD at bytes 126..=127 (recheck 7 Finding 2):
        //     70 13 7A 02 00 81 03 77 01 A5 + zeros 10..125 + 41 1F at 126..127 (byte sum 768)
        //     -> [56,250, 67,500, 50,000, 60,000].
        let mut did13_end_svd = [0u8; 256];
        did13_end_svd[..128].copy_from_slice(&vtb_edid[..128]);
        did13_end_svd[128..138]
            .copy_from_slice(&[0x70, 0x13, 0x7a, 0x02, 0x00, 0x81, 0x03, 0x77, 0x01, 0xa5]);
        did13_end_svd[254..256].copy_from_slice(&[0x41, 0x1f]);
        assert_eq!(
            did13_end_svd[128..256]
                .iter()
                .fold(0u8, |a, &b| a.wrapping_add(b)),
            0
        );
        assert_eq!(
            extract_edid_sync_limits(&did13_end_svd),
            Some([56_250, 67_500, 50_000, 60_000])
        );
    }
}
