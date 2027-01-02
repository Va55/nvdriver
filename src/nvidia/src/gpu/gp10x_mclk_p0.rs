//! GP102 MCLK switch builders and readback decoders:
//! - GeForce GTX 1080 Ti (`10de:1b06`, GDDR5X, 11 subpartitions): P8 (405 MHz) <-> P5 (810 MHz) <-> P0 (5508 MHz).
//! - Tesla P40 (`10de:1b38`, GDDR5, 12 subpartitions): P8 (405 MHz) <-> P0 (3615 MHz).
//!
//! Evidence classes:
//! - PMU SEQ opcodes and super-surface offset (`RM_PMU_UNIT_SEQ = 0x02`,
//!   `SEQ_SURFACE_OFFSET = 0x0020_6f60`): open-source `envytools@f102b82`
//!   (`docs/nvrm/pmu/seq.rst`) and `linux-nvgpu@1ae0167` (`gp106/mclk_gp106.c`),
//!   verified live on GP102 signed PMU firmware.
//! - REFMPLL / DRAMPLL frequency decode and `dramdiv4_rec_clk1` counter:
//!   `linux-nvgpu@1ae0167` (`gp106/clk_gp106.c:146-225`), cross-checked with
//!   `gm107_clock.rs` (`FRACTION_SCALE = 8192`).
//! - Host FBIO shadow bank init, training pattern RAM, host pre/post FBPA
//!   writes, and headless `SEQ1..SEQ4` / `P40 SEQ1..SEQ3` scripts: `[O]`
//!   bare-metal stock `580.178.04` `mmiotrace` captures on GTX 1080 Ti
//!   (`10de:1b06`, Cycles 1 and 4) and Tesla P40 (`10de:1b38`, Cycles A–D,
//!   zero lost events). Deliberate headless PDISP vblank and profiler-stamp
//!   omissions are documented in `docs/STOCK_DIVERGENCES.md` (`SD-3840`).

pub use super::gp106_mclk::{FBPA_04XX_P0, FBPA_04XX_SAFE, FBPA_050_BASE, FBP_STRIDE, MCLK_P8_KHZ};
use crate::le;
use nv_rs_abi::NvStatus;

pub const SEQ_SURFACE_OFFSET: u32 = 0x0020_6f60;
pub const SEQ_MAX_BYTES: usize = 0x0020_7a00 - SEQ_SURFACE_OFFSET as usize;
pub const SEQ_MAX_WORDS: usize = SEQ_MAX_BYTES / 4;

pub const PMU_UNIT_SEQ: u8 = 0x02;
pub const FBP_COUNT: usize = 6;
/// One bit per FBP.
pub const FBP_MASK: u8 = (1 << FBP_COUNT) - 1;
pub const PATTERN_ENTRIES: usize = 96;

/// Cold-boot THERM, FBPA clock-gating (`NV_PFB_FBPA_CG`, `NV_PFB_FBPA_CG1`), and LTC init.
///
/// Evidence class: original-driver mmiotrace observation
/// (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:445543,445584,445593,445626-445627`).
pub const FBPA_CG_INIT: [(u32, u32); 4] = [
    (0x0002_06b8, 0x0000_0000),
    (0x009a_0000, 0x0000_0043),
    (0x009a_0280, 0x0000_0000),
    (0x0017_e3a0, 0x0000_0e8c),
];

/// Cold-boot `FBPA_PAD_CAL_CFG` (`0x9a0b00`) and `FBPA_MRS14` (`0x9a035c`) values
/// already present before the warm-reload trace began.
///
/// Evidence class: original-driver mmiotrace observation
/// (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:866752,874579,1044293`
/// for `0x9a0b00=0x22222206`; `:866632,874449,1044161` for `0x9a035c=0x00e00000`).
pub const PAD_CAL_CFG_STOCK: u32 = 0x2222_2206;
pub const MRS14_STOCK: u32 = 0x00e0_0000;

/// Supported GP102 MCLK P0 board/memory profiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MclkProfile {
    /// GTX 1080 Ti (`10de:1b06`, GDDR5X, 11 active subpartitions / `0x3e`, 5508 MHz P0).
    Gtx1080Ti = 0,
    /// Tesla P40 (`10de:1b38`, GDDR5, 12 active subpartitions / `0x3f`, 3615 MHz P0).
    TeslaP40 = 1,
}

pub const P40_DRAMPLL_COEFF_P0: u32 = 0x0001_0d01;
/// Nominal Tesla P40 P0 memory clock reported by stock VBIOS / nvidia-smi (3615 MHz).
pub const P40_MCLK_P0_KHZ: u32 = 3_615_000;
/// Exact kHz decoded by `mclk_khz` from the traced P40 P0 REFMPLL/DRAMPLL coefficients
/// (`0x0005_3301` / `0xf969_0000` -> 278,100 kHz * 13 = 3,615,300 kHz).
pub const P40_MCLK_P0_DECODED_KHZ: u32 = 3_615_300;

/// Cold-boot Tesla P40 (`10de:1b38`, GDDR5) FBIO delay/shadow bank init.
///
/// Evidence class: original-driver mmiotrace observation
/// (NVIDIA 580.178.04 on GP102 `10de:1b38`, `p40-mclk-mmiotrace-20261227/mmiotrace.txt:460638-460813`).
pub const P40_FBIO_SHADOW_BANK_INIT: [(u32, u32); 72] = [
    // Delay bank 0 (L460638-460656)
    (0x0098_4d98, 0x2222_2222),
    (0x0098_4d9c, 0x2222_2222),
    (0x0098_4da0, 0x2222_2222),
    (0x0098_4da4, 0x2222_2222),
    (0x0098_4da8, 0x2222_2222),
    (0x0098_4dac, 0x2222_2222),
    (0x0098_4d70, 0x0000_0000),
    (0x0098_4d74, 0x0000_0000),
    (0x0098_4d78, 0x0000_0000),
    (0x0098_4d7c, 0x0000_0000),
    (0x0098_4d80, 0x0000_0000),
    (0x0098_4d84, 0x0000_0000),
    (0x0098_4d88, 0x0000_0000),
    (0x0098_4d8c, 0x0000_0000),
    (0x0098_4d90, 0x0000_0000),
    (0x0098_4d94, 0x0000_0000),
    // Delay bank 1 (L460664-460694)
    (0x009a_08e0, 0x0000_0010),
    (0x0098_4d98, 0x2222_2222),
    (0x0098_4d9c, 0x2222_2222),
    (0x0098_4da0, 0x2222_2222),
    (0x0098_4da4, 0x2222_2222),
    (0x0098_4da8, 0x2222_2222),
    (0x0098_4dac, 0x2222_2222),
    (0x0098_4d70, 0x0000_0000),
    (0x0098_4d74, 0x0000_0000),
    (0x0098_4d78, 0x0000_0000),
    (0x0098_4d7c, 0x0000_0000),
    (0x0098_4d80, 0x0000_0000),
    (0x0098_4d84, 0x0000_0000),
    (0x0098_4d88, 0x0000_0000),
    (0x0098_4d8c, 0x0000_0000),
    (0x0098_4d90, 0x0000_0000),
    (0x0098_4d94, 0x0000_0000),
    (0x009a_08e0, 0x0000_0000),
    // FBIO_DELAY Bank 1 (L460707-460738)
    (0x009a_065c, 0x0000_0010),
    (0x0098_467c, 0xfff1_0000),
    (0x0098_4708, 0x0003_0002),
    (0x009a_070c, 0x0000_1414),
    (0x0090_06a0, 0x1010_1010),
    (0x0090_06a4, 0x1010_1010),
    (0x0090_46a0, 0x1010_1010),
    (0x0090_46a4, 0x1010_1010),
    (0x0090_86a0, 0x1010_1010),
    (0x0090_86a4, 0x1010_1010),
    (0x0090_c6a0, 0x1010_1010),
    (0x0090_c6a4, 0x1010_1010),
    (0x0091_06a0, 0x1010_1010),
    (0x0091_06a4, 0x1010_1010),
    (0x0091_46a0, 0x1010_1010),
    (0x0091_46a4, 0x1010_1010),
    (0x0098_46a8, 0x0f0f_0f0f),
    (0x0098_46ac, 0x0f0f_0f0f),
    // FBIO_DELAY Bank 2 = P0 3615 MHz (L460746-460777)
    (0x009a_065c, 0x0000_0020),
    (0x0098_467c, 0xffff_0000),
    (0x0098_4708, 0x0003_0550),
    (0x009a_070c, 0x0000_4c4c),
    (0x0090_06a0, 0x0707_0707),
    (0x0090_06a4, 0x0707_0707),
    (0x0090_46a0, 0x0707_0707),
    (0x0090_46a4, 0x0707_0707),
    (0x0090_86a0, 0x0707_0707),
    (0x0090_86a4, 0x0707_0707),
    (0x0090_c6a0, 0x0707_0707),
    (0x0090_c6a4, 0x0707_0707),
    (0x0091_06a0, 0x0707_0707),
    (0x0091_06a4, 0x0707_0707),
    (0x0091_46a0, 0x0707_0707),
    (0x0091_46a4, 0x0707_0707),
    (0x0098_46a8, 0x0101_0101),
    (0x0098_46ac, 0x0101_0101),
    // Restore bank 0 + FBIO config (L460785, L460813)
    (0x009a_065c, 0x0000_0000),
    (0x009a_0584, 0x0400_4000),
];

/// Evidence class: original-driver mmiotrace observation
/// (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:445633-445842`).
pub const FBIO_SHADOW_BANK_INIT: [(u32, u32); 72] = [
    // Delay bank 0 (L445633-445651)
    (0x0098_4d98, 0x2222_2222),
    (0x0098_4d9c, 0x2222_2222),
    (0x0098_4da0, 0x2222_2222),
    (0x0098_4da4, 0x2222_2222),
    (0x0098_4da8, 0x2222_2222),
    (0x0098_4dac, 0x2222_2222),
    (0x0098_4d70, 0x0000_0000),
    (0x0098_4d74, 0x0000_0000),
    (0x0098_4d78, 0x0000_0000),
    (0x0098_4d7c, 0x0000_0000),
    (0x0098_4d80, 0x0000_0000),
    (0x0098_4d84, 0x0000_0000),
    (0x0098_4d88, 0x0000_0000),
    (0x0098_4d8c, 0x0000_0000),
    (0x0098_4d90, 0x0000_0000),
    (0x0098_4d94, 0x0000_0000),
    // Delay bank 1 (L445659-445689)
    (0x009a_08e0, 0x0000_0010),
    (0x0098_4d98, 0x4444_4444),
    (0x0098_4d9c, 0x4444_4444),
    (0x0098_4da0, 0x4444_4444),
    (0x0098_4da4, 0x4444_4444),
    (0x0098_4da8, 0x4444_4444),
    (0x0098_4dac, 0x4444_4444),
    (0x0098_4d70, 0x2222_2222),
    (0x0098_4d74, 0x2222_2222),
    (0x0098_4d78, 0x2222_2222),
    (0x0098_4d7c, 0x2222_2222),
    (0x0098_4d80, 0x2222_2222),
    (0x0098_4d84, 0x2222_2222),
    (0x0098_4d88, 0x2222_2222),
    (0x0098_4d8c, 0x2222_2222),
    (0x0098_4d90, 0x2222_2222),
    (0x0098_4d94, 0x2222_2222),
    (0x009a_08e0, 0x0000_0000),
    // FBIO_DELAY Bank 1 = P5 (L445702-445733)
    (0x009a_065c, 0x0000_0010),
    (0x0098_467c, 0xfff1_0000),
    (0x0098_4708, 0x0003_0002),
    (0x009a_070c, 0x0000_4d4d),
    (0x0090_06a0, 0x1010_1010),
    (0x0090_06a4, 0x1010_1010),
    (0x0090_46a0, 0x1010_1010),
    (0x0090_46a4, 0x1010_1010),
    (0x0090_86a0, 0x1010_1010),
    (0x0090_86a4, 0x1010_1010),
    (0x0090_c6a0, 0x1010_1010),
    (0x0090_c6a4, 0x1010_1010),
    (0x0091_06a0, 0x1010_1010),
    (0x0091_06a4, 0x1010_1010),
    (0x0091_46a0, 0x1010_1010),
    (0x0091_46a4, 0x1010_1010),
    (0x0098_46a8, 0x0f0f_0f0f),
    (0x0098_46ac, 0x0f0f_0f0f),
    // FBIO_DELAY Bank 2 = P0 (L445741-445772)
    (0x009a_065c, 0x0000_0020),
    (0x0098_467c, 0xffff_0000),
    (0x0098_4708, 0x0003_0550),
    (0x009a_070c, 0x0000_5353),
    (0x0090_06a0, 0x0303_0303),
    (0x0090_06a4, 0x0303_0303),
    (0x0090_46a0, 0x0303_0303),
    (0x0090_46a4, 0x0303_0303),
    (0x0090_86a0, 0x0303_0303),
    (0x0090_86a4, 0x0303_0303),
    (0x0090_c6a0, 0x0303_0303),
    (0x0090_c6a4, 0x0303_0303),
    (0x0091_06a0, 0x0303_0303),
    (0x0091_06a4, 0x0303_0303),
    (0x0091_46a0, 0x0303_0303),
    (0x0091_46a4, 0x0303_0303),
    (0x0098_46a8, 0x0303_0303),
    (0x0098_46ac, 0x0303_0303),
    // Restore bank 0 + FBIO config (L445780, L445842)
    (0x009a_065c, 0x0000_0000),
    (0x009a_0584, 0x0400_4000),
];

/// Evidence class: original-driver mmiotrace observation
/// (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:865636-866595`).
pub const TRAINING_PATTERN_BYTES: [u8; PATTERN_ENTRIES] = [
    0x0f, 0xff, 0xff, 0x05, 0xfa, 0x05, 0x0a, 0xf0, 0xff, 0x05, 0xff, 0x00, 0x0a, 0xf0, 0xfa, 0x05,
    0xfa, 0x00, 0x0a, 0xf5, 0xf5, 0x00, 0xfa, 0x05, 0x0a, 0xfa, 0xf5, 0x05, 0xfa, 0x0a, 0x05, 0xf5,
    0xf5, 0x05, 0xfa, 0x0a, 0x0f, 0xf5, 0xfa, 0x00, 0xff, 0x0a, 0x05, 0xf0, 0xfa, 0x05, 0xfa, 0x05,
    0x0f, 0xff, 0xff, 0x05, 0xfa, 0x05, 0x0a, 0xf0, 0xff, 0x05, 0x0f, 0xf0, 0x0a, 0xf0, 0xfa, 0x05,
    0xfa, 0x00, 0x0a, 0xf5, 0xf5, 0x00, 0xfa, 0x05, 0x0a, 0xfa, 0xf5, 0x05, 0xfa, 0x0a, 0x05, 0xf5,
    0xf5, 0x05, 0xfa, 0x0a, 0x0f, 0xf5, 0xfa, 0x00, 0xff, 0x0a, 0x05, 0xf0, 0xfa, 0x05, 0xfa, 0x05,
];

/// Evidence class: original-driver mmiotrace observation
/// (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:1048617-1048627`).
pub const FBPA_04XX_P5: [(u32, u32); 6] = [
    (0x009a_0468, 0x39c2_7027),
    (0x009a_0420, 0x0000_0142),
    (0x009a_0400, 0x0000_1700),
    (0x009a_0410, 0x3001_8507),
    (0x009a_0440, 0x22e8_4f40),
    (0x009a_0444, 0x0466_883f),
];

pub const fn pattern_word_for_byte(pat_b: u8) -> u32 {
    match pat_b & 0x0f {
        0x0 => 0x0000_0000,
        0x5 => 0x5555_5555,
        0xa => 0xaaaa_aaaa,
        _ => 0xffff_ffff,
    }
}

/// Builds the 10 BAR0 register writes for GDDR5X training pattern RAM entry `index`,
/// or `None` for an index outside the `PATTERN_ENTRIES` entries.
///
/// Evidence class: original-driver mmiotrace observation
/// (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:865636-866595`).
pub const fn pattern_ram_writes(index: usize) -> Option<[(u32, u32); 10]> {
    if index >= PATTERN_ENTRIES {
        return None;
    }
    let idx_val = (index as u32) << 8;
    let pat_b = TRAINING_PATTERN_BYTES[index] as u32;
    let pat_w = pattern_word_for_byte(TRAINING_PATTERN_BYTES[index]);
    Some([
        (0x009a_0968, idx_val),
        (0x009a_0920, pat_b),
        (0x009a_0918, pat_w),
        (0x009a_0920, pat_b | 0x100),
        (0x009a_0918, pat_w),
        (0x009a_096c, idx_val),
        (0x009a_0924, pat_b),
        (0x009a_091c, pat_w),
        (0x009a_0924, pat_b | 0x100),
        (0x009a_091c, pat_w),
    ])
}

/// Bits of `0x900974 + fbp*0x4000` that must read 0 once GDDR5X training has passed:
/// `0x0f` for an FBP with both subpartitions, `0x0c` when its subpartition 0 is fused off.
///
/// Evidence class: original-driver mmiotrace observation
/// (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:875199`).
/// True when `fbp` is within `0..FBP_COUNT` and its subpartition 0 is active (not fused off).
pub const fn has_subp0(active_subp0: u8, fbp: usize) -> bool {
    fbp < FBP_COUNT && (active_subp0 >> fbp) & 1 != 0
}

pub const fn training_status_mask(active_subp0: u8, fbp: usize) -> u32 {
    if has_subp0(active_subp0, fbp) {
        0x0f
    } else {
        0x0c
    }
}

/// A BAR0 sample that a read-modify-write may store back.
///
/// `gr_golden::is_pri_error` (`0xbad0xxxx` or all ones) is the same failed read
/// `read_pri_status` rejects. It is not a register value: `fbpa_050_rmw` and
/// `pad_cal_rmw` would write the error pattern back. The status is the PMU
/// path's `IO_ERROR` (`NvStatus(0xffff)`).
pub const fn checked_sample(value: u32) -> Result<u32, NvStatus> {
    if super::gr_golden::is_pri_error(value) {
        Err(NvStatus(0xffff))
    } else {
        Ok(value)
    }
}

/// Word to note when a completed read of `0x132128`, after the saved configuration
/// was written back, is not that saved word. `None` when the readback matches.
///
/// The caller notes `Some` and still publishes the frequency sample. A mismatch
/// is diagnostic and does not fail the MCLK transition.
pub const fn mclk_counter_cfg_mismatch(saved: u32, readback: u32) -> Option<u32> {
    if saved == readback {
        None
    } else {
        Some(readback)
    }
}

/// `true` when every bit of `st` selected by `training_status_mask` is clear.
///
/// A PRI-error word is `Err`, not a pass (`stock divergence SD-3840c` in
/// `docs/STOCK_DIVERGENCES.md`). `0xbadf1100` has `0x0f` and `0x0c` clear, so
/// `st & mask == 0` would treat a failed read as trained and the P0 post-writes
/// would run. A real `0` stays a pass.
pub const fn training_passed(st: u32, mask: u32) -> Result<bool, NvStatus> {
    match checked_sample(st) {
        Ok(word) => Ok(word & mask == 0),
        Err(status) => Err(status),
    }
}

/// Updates per-FBP `0x900050 + fbp*0x4000` speed bits (`0x4400` safe/P8, `0x5000` P5/P0).
///
/// Evidence class: original-driver mmiotrace observation
/// (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:865556-865557,875609-875610,1044065-1044066,1050070-1050071`).
pub const fn fbpa_050_rmw(current: u32, high_speed: bool) -> u32 {
    fbpa_050_rmw_for(MclkProfile::Gtx1080Ti, current, high_speed)
}

/// Profile-aware `0x900050 + fbp*0x4000` speed bits (`0x4400`/`0x5000` GDDR5X on 1080 Ti;
/// `0x0400`/`0x1000` GDDR5 on Tesla P40, observed at L871633..L871643 and L879526..L879536).
pub const fn fbpa_050_rmw_for(profile: MclkProfile, current: u32, high_speed: bool) -> u32 {
    let speed = match (profile, high_speed) {
        (MclkProfile::Gtx1080Ti, true) => 0x0000_5000,
        (MclkProfile::Gtx1080Ti, false) => 0x0000_4400,
        (MclkProfile::TeslaP40, true) => 0x0000_1000,
        (MclkProfile::TeslaP40, false) => 0x0000_0400,
    };
    (current & 0xffff_00ff) | speed
}

/// Replaces the upper-16 pad calibration field of `0x9a0b08` / `0x9a0b18` (`0x3333` P0, `0x5555` P5/P8).
///
/// Evidence class: original-driver mmiotrace observation
/// (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:866759-866760,874586-874587,1044300-1044301`).
pub const fn pad_cal_rmw(current: u32, upper16: u16) -> u32 {
    (current & 0x0000_ffff) | ((upper16 as u32) << 16)
}

pub fn build_seq_rpc(script_bytes: u32) -> Option<[u8; 0x20]> {
    // Shortest valid SEQ script (including bare EXIT) is 2 words = 8 bytes.
    if script_bytes < 8 || !script_bytes.is_multiple_of(4) || script_bytes as usize > SEQ_MAX_BYTES
    {
        return None;
    }
    let mut rpc = [0u8; 0x20];
    rpc[0] = 0x00;
    rpc[1] = PMU_UNIT_SEQ;
    rpc[2] = 0x00;
    le::set::u32(&mut rpc, 0x18, script_bytes);
    Some(rpc)
}

/// Validate the complete SEQ reply, including timeouts retained by POLL_CONTINUE
/// even when a later poll succeeds.
///
/// Set `transport_completed` only when the transport confirms receipt of the
/// matching reply. The request itself initializes the status bytes to zero.
pub const fn seq_rpc_reply_ok(reply: &[u8], transport_completed: bool) -> bool {
    transport_completed
        && reply.len() >= 0x20
        && reply[1] == PMU_UNIT_SEQ
        && reply[2] == 0
        && reply[3] == 0
        && reply[0x10] == 0
        && reply[0x14] == 0
        && reply[0x15] == 0
        && reply[0x16] == 0
        && reply[0x17] == 0
}

pub const PLL_CFG_ENABLE: u32 = 1 << 0;
pub const PLL_STATUS_DRAMPLL_LOCK: u32 = 0x0000_0002;
pub const PLL_STATUS_REFMPLL_LOCK: u32 = 0x0002_0000;

fn decode_pll_mnp(coeff: u32) -> Option<(u64, u64, u64)> {
    let m = u64::from(coeff & 0xff);
    let n = u64::from((coeff >> 8) & 0xff);
    let pl = u64::from((coeff >> 16) & 0x3f);
    if m == 0 || n == 0 || pl == 0 {
        return None;
    }
    Some((m, n, pl))
}

pub fn refmpll_khz(coeff: u32, sdm: u32) -> Option<u32> {
    refpll_khz(27_000, coeff, sdm)
}

/// [`refmpll_khz`] for any reference clock, as the PLL Info Table gives one.
pub fn refpll_khz(input_khz: u32, coeff: u32, sdm: u32) -> Option<u32> {
    let (m, n, pl) = decode_pll_mnp(coeff)?;
    let fn_raw = (sdm & 0xffff) as i16 as i64;
    let num = i64::from(input_khz).checked_mul((n as i64) * 8192 + 4096 + fn_raw)?;
    let den = (m * pl * 8192) as i64;
    if num <= 0 || den <= 0 {
        return None;
    }
    u32::try_from(num / den).ok().filter(|&khz| khz != 0)
}

pub fn drampll_khz(ref_khz: u32, dram_coeff: u32) -> Option<u32> {
    let (m, n, pl) = decode_pll_mnp(dram_coeff)?;
    if ref_khz == 0 {
        return None;
    }
    let out = u64::from(ref_khz).checked_mul(n)? / (m * pl);
    u32::try_from(out).ok().filter(|&khz| khz != 0)
}

pub fn mclk_khz(mux_f0: u32, ref_coeff: u32, ref_sdm: u32, dram_coeff: u32) -> Option<u32> {
    let ref_khz = refmpll_khz(ref_coeff, ref_sdm)?;
    match mux_f0 & 3 {
        1 => Some(ref_khz),
        2 => drampll_khz(ref_khz, dram_coeff),
        _ => None,
    }
}

/// One live memory clock sample for telemetry, or `None` when there is none to publish:
/// a register that could not be read (`read` returned `None`, or a PRI error word), a
/// transitional mux value, an undecodable coefficient or a decode outside 200..=6500 MHz.
pub fn live_mclk_khz(mut read: impl FnMut(u32) -> Option<u32>) -> Option<u32> {
    let mut read = |reg| read(reg).filter(|&value| !super::gr_golden::is_pri_error(value));
    let mux_f0 = read(0x0013_73f0)?;
    let ref_cfg = read(0x0013_2020)?;
    let ref_coeff = read(0x0013_2024)?;
    let ref_sdm = read(0x0013_2034)?;
    let dram_cfg = read(0x0013_2000)?;
    let dram_coeff = read(0x0013_2004)?;
    let pll_status = read(0x0013_7390)?;
    let mux_src = mux_f0 & 3;
    let required_lock = match mux_src {
        1 => PLL_STATUS_REFMPLL_LOCK,
        2 => PLL_STATUS_REFMPLL_LOCK | PLL_STATUS_DRAMPLL_LOCK,
        _ => return None,
    };
    if (ref_cfg & PLL_CFG_ENABLE) == 0
        || (pll_status & required_lock) != required_lock
        || read(0x0013_73f0)? != mux_f0
        || read(0x0013_2020)? != ref_cfg
        || read(0x0013_2024)? != ref_coeff
        || read(0x0013_2034)? != ref_sdm
        || (mux_src == 2 && (read(0x0013_2000)? != dram_cfg || read(0x0013_2004)? != dram_coeff))
        || (read(0x0013_7390)? & required_lock) != required_lock
    {
        return None;
    }
    if mux_src == 1
        && !(mclk_reads_p8(mux_f0, ref_cfg, ref_coeff, ref_sdm, pll_status)
            || (ref_coeff == 0x0002_3b01 && ref_sdm == REFMPLL_SDM_P8))
    {
        return None;
    }
    if mux_src == 2
        && !(mclk_reads_p0_for(
            MclkProfile::Gtx1080Ti,
            mux_f0,
            ref_cfg,
            ref_coeff,
            ref_sdm,
            dram_cfg,
            dram_coeff,
            pll_status,
        ) || mclk_reads_p0_for(
            MclkProfile::TeslaP40,
            mux_f0,
            ref_cfg,
            ref_coeff,
            ref_sdm,
            dram_cfg,
            dram_coeff,
            pll_status,
        ))
    {
        return None;
    }
    mclk_khz(mux_f0, ref_coeff, ref_sdm, dram_coeff)
        .filter(|khz| (200_000..=6_500_000).contains(khz))
}

struct SeqBuilder<'a> {
    out: &'a mut [u32],
    len: usize,
    overflow: bool,
}

impl<'a> SeqBuilder<'a> {
    fn new(out: &'a mut [u32]) -> Self {
        Self {
            out,
            len: 0,
            overflow: false,
        }
    }

    fn push(&mut self, w: u32) {
        if self.len < self.out.len() {
            self.out[self.len] = w;
            self.len += 1;
        } else {
            self.overflow = true;
        }
    }

    fn fb_stop(&mut self, pause: bool) {
        self.push(0x0003_0020);
        self.push(u32::from(pause));
        self.push(0);
    }

    fn trigger_fbpa_training(&mut self) {
        self.wait_ns(1_000);
        self.write_list(&[(0x009a_0310, 0x0000_0001)]);
        self.wait_ns(1_000);
    }

    fn wait_ns(&mut self, ns: u32) {
        self.push(0x0002_002e);
        self.push(ns);
    }

    fn wait_ns_13(&mut self, ns: u32) {
        self.push(0x0002_0013);
        self.push(ns);
    }

    /// Emit stock 580.178.04 PMU sequencer `NV_PMU_SEQ_POLL_CONTINUE_OPC` (`0x15`),
    /// matching `gp106_mclk.rs` and the captured GP102 mmiotraces byte-for-byte.
    ///
    /// Stock intentionally uses `POLL_CONTINUE` (`0x15`) rather than `POLL_ABORT` (`0x14`)
    /// inside `fb_stop(true)..fb_stop(false)` so a timeout cannot abandon the script with
    /// `FB_STOP` still asserted (which would starve DRAM refresh and hang the GPU). The
    /// sequencer executes inside signed NVIDIA PMU firmware with stock masks; host-side
    /// fail-closed protection (including `is_pri_error` checks on PLL lock, FBPA, and
    /// training registers) is enforced after the RPC returns via `P0EntrySample::is_ready`
    /// and `P8RecoverySample::is_complete`.
    fn poll_bitmask(&mut self, reg: u32, mask: u32, val: u32, timeout_ns: u32) {
        self.push(0x0002_0000);
        self.push(val);
        self.poll_next_reg(reg, mask, timeout_ns);
    }

    fn poll_next_reg(&mut self, reg: u32, mask: u32, timeout_ns: u32) {
        self.push(0x0002_0001);
        self.push(reg);
        self.push(0x0003_0015);
        self.push(mask);
        self.push(timeout_ns);
    }

    fn program_drampll_if_needed(&mut self, dram_coeff: u32, target_coeff: u32, mux_f4: u32) {
        let mut writes = [
            (0x0013_202c, 0x0000_0300),
            (0x0013_2028, 0x1004_0010),
            (0x0013_73f4, mux_f4),
            (0x0013_2000, 0x9801_0000),
            (0x0013_2000, 0x9801_0001),
            (0x0013_2000, 0x9801_0001),
        ];
        let count = if dram_coeff == target_coeff {
            5
        } else {
            writes[4] = (0x0013_2004, target_coeff);
            6
        };
        self.write_list(&writes[..count]);
        self.poll_bitmask(0x0013_7390, 0x0000_0002, 0x0000_0002, 64_000);
    }

    fn emit_write_list_header(&mut self, pair_count: usize) {
        let words = 1 + 2 * pair_count;
        self.push(((words as u32) << 16) | 0x0021);
    }

    fn push_pairs(&mut self, pairs: &[(u32, u32)]) {
        for &(reg, val) in pairs {
            self.push(reg);
            self.push(val);
        }
    }

    fn write_list(&mut self, pairs: &[(u32, u32)]) {
        if pairs.is_empty() {
            return;
        }
        self.emit_write_list_header(pairs.len());
        self.push_pairs(pairs);
    }

    fn write_list_with_subp(
        &mut self,
        prefix: &[(u32, u32)],
        active_subp0: u8,
        subp_val: u32,
        suffix: &[(u32, u32)],
    ) {
        let mut subp_pairs = [(0u32, 0u32); 12];
        let mut n = 0usize;
        for fbp in 0..FBP_COUNT {
            let base = 0x0090_0000 + (fbp as u32) * FBP_STRIDE;
            if has_subp0(active_subp0, fbp) {
                subp_pairs[n] = (base + 0x910, subp_val);
                n += 1;
            }
            subp_pairs[n] = (base + 0x914, subp_val);
            n += 1;
        }
        self.emit_write_list_header(prefix.len() + n + suffix.len());
        self.push_pairs(prefix);
        self.push_pairs(&subp_pairs[..n]);
        self.push_pairs(suffix);
    }

    /// Poll `NV_PFB_FBPA_TRAINING_STATUS` (`0x900974 + fbp*0x4000`) with stock 580.178.04
    /// `0x0f`/`0x0c` masks via `NV_PMU_SEQ_POLL_CONTINUE_OPC` (`0x15`), matching both
    /// `gp106_mclk.rs:235-363` and the captured GP102 traces byte-for-byte.
    fn poll_training_status(&mut self, active_subp0: u8, timeout_ns: u32) {
        for fbp in 0..FBP_COUNT {
            let status_reg = 0x0090_0974 + (fbp as u32) * FBP_STRIDE;
            let mask = training_status_mask(active_subp0, fbp);
            if fbp == 0 {
                self.poll_bitmask(status_reg, mask, 0, timeout_ns);
            } else {
                self.poll_next_reg(status_reg, mask, timeout_ns);
            }
        }
    }

    fn exit(&mut self) {
        self.push(0x0002_0016);
        self.push(0);
    }

    fn fbpa_enter_training_mode(&mut self, active_subp0: u8, subp_value: u32) {
        self.write_list_with_subp(
            &[(0x009a_0200, 0x028f_9002)],
            active_subp0,
            subp_value,
            &[(0x009a_0210, 0x0000_0000)],
        );
        self.trigger_fbpa_training();
        self.write_list(&[
            (0x009a_0200, 0x828f_9002),
            (0x009a_0314, 0x0000_0001),
            (0x009a_0200, 0x028f_9002),
            (0x009a_0090, 0x0000_0061),
            (0x009a_0090, 0xc000_007f),
        ]);
        self.wait_ns(1_000);
    }

    fn gtx_finish_p8_training(mut self, active_subp0: u8) -> Option<usize> {
        self.write_list_with_subp(
            &[(0x009a_0978, 0x887a_3e4f), (0x009a_0830, 0x0027_1099)],
            active_subp0,
            0x880a_0000,
            &[],
        );
        self.finish_p8_training(active_subp0, 0x0027_1099, GTX1080TI_FBPA_0200_P8_COMPLETE)
    }

    fn p40_finish_p8_training(mut self, fbp_mask: u8) -> Option<usize> {
        self.write_list(&[
            (0x009a_0978, 0x88fa_3e0f),
            (0x009a_0830, 0x0027_1091),
            (0x009a_0910, 0x880a_0000),
            (0x009a_0914, 0x880a_0000),
        ]);
        self.finish_p8_training(fbp_mask, 0x0027_1091, P40_FBPA_0200_P8_COMPLETE)
    }

    fn finish_p8_training(
        mut self,
        active_subp0: u8,
        control: u32,
        completion: u32,
    ) -> Option<usize> {
        self.poll_training_status(active_subp0, 500_000);
        self.write_list(&[(0x009a_0830, control | 0x0100_0000), (0x009a_0830, control)]);
        self.fb_stop(false);
        self.write_list(&[(FBPA_0200_REG, completion)]);
        self.exit();
        self.finish()
    }

    fn finish(self) -> Option<usize> {
        if self.overflow || self.len > SEQ_MAX_WORDS {
            None
        } else {
            Some(self.len)
        }
    }
}

pub fn build_probe_exit(out: &mut [u32]) -> Option<usize> {
    let mut b = SeqBuilder::new(out);
    b.exit();
    b.finish()
}

pub fn build_probe_fb_stop(out: &mut [u32]) -> Option<usize> {
    let mut b = SeqBuilder::new(out);
    b.fb_stop(true);
    b.wait_ns(1_000);
    b.fb_stop(false);
    b.exit();
    b.finish()
}

/// Headless `SEQ1_init` (initial P8 405 MHz GDDR5X calibration/training).
///
/// Evidence class: `[O]` stock 580.178.04 bare-metal mmiotrace on GP102 `10de:1b06`
/// (kick `L867164`). Stock divergence `SD-3840`: headless omits PDISP vblank preamble
/// and `0x62c000` wait.
const fn is_traced_gtx_subp0(active_subp0: u8) -> bool {
    active_subp0 == TRACED_ACTIVE_SUBP0
}

pub fn build_seq1_init_p8(scope: ValidatedMclkScope, out: &mut [u32]) -> Option<usize> {
    let scope = scope.require_profile(MclkProfile::Gtx1080Ti)?;
    build_seq1_init_p8_raw(scope.topology().active_subp0, out)
}

fn build_seq1_init_p8_raw(active_subp0: u8, out: &mut [u32]) -> Option<usize> {
    if !is_traced_gtx_subp0(active_subp0) {
        return None;
    }
    let mut b = SeqBuilder::new(out);
    b.fb_stop(true);
    b.fbpa_enter_training_mode(active_subp0, 0x080c_0000);
    b.write_list(&[
        (0x009a_0698, 0x0000_0000),
        (0x009a_069c, 0x0000_0000),
        (0x009a_0824, 0x4087_8fe7),
        (0x009a_1f38, 0x0001_3f3f),
        (0x009a_1f34, 0x0001_0000),
        (0x009a_0d34, 0x0000_0000),
        (0x009a_0824, 0xc08f_8fe7),
        (0x009a_0824, 0x4087_8fe7),
        (0x0013_73f4, 0x0001_1111),
        (0x0013_73f4, 0x0001_1110),
        (0x0013_73f4, 0x0001_1100),
        (0x0013_73f4, 0x0001_1110),
        (0x0013_73ec, 0x0001_0000),
        (0x0013_73f4, 0x0001_1111),
        (0x0013_73f4, 0x0000_1111),
        (0x009a_065c, 0x0000_0000),
        (0x009a_0698, 0x0606_0606),
        (0x009a_069c, 0x0606_0606),
        (0x009a_0694, 0x060c_060c),
        (0x009a_0824, 0x4084_8fe7),
    ]);
    b.wait_ns_13(300);
    b.write_list(&[(0x009a_08e0, 0x0000_0000), (0x009a_0090, 0x4000_007e)]);
    b.wait_ns(2_000);
    b.write_list(&[
        (0x009a_0314, 0x0000_0001),
        (0x009a_0310, 0x0000_0001),
        (0x009a_0210, 0x8000_0000),
        (0x009a_0300, 0x0000_0025),
    ]);
    b.wait_ns(1_000);
    b.write_list(&[
        (0x009a_0200, 0x828f_9002),
        (0x009a_0318, 0x0000_0001),
        (0x009a_0200, 0x028f_9002),
    ]);
    b.wait_ns(1_000);
    b.gtx_finish_p8_training(active_subp0)
}

/// Headless `SEQ2_P8_to_P0` (P8 405 MHz -> P0 5508 MHz GDDR5X switch).
///
/// Evidence class: original-driver mmiotrace observation
/// (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:874638-874819`,
/// kick `L875081`, cross-checked against Cycle 4 `L3900813`; headless omits
/// PDISP vblank preamble and `0x62c000`).
/// Cold-boot `DRAMPLL_COEFF` (`0x132004`) target for P0 (5508 MHz = 275.4 MHz * 20).
///
/// Evidence class: original-driver mmiotrace observation
/// (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:874548`).
pub const DRAMPLL_COEFF_P0: u32 = 0x0001_1401;

pub fn build_seq2_p8_to_p0(
    scope: ValidatedMclkScope,
    pad_b00: u32,
    pad_b08: u32,
    pad_b18: u32,
    dram_coeff: u32,
    mrs14: u32,
    out: &mut [u32],
) -> Option<usize> {
    let scope = scope.require_profile(MclkProfile::Gtx1080Ti)?;
    build_seq2_p8_to_p0_raw(
        scope.topology().active_subp0,
        pad_b00,
        pad_b08,
        pad_b18,
        dram_coeff,
        mrs14,
        out,
    )
}

fn build_seq2_p8_to_p0_raw(
    active_subp0: u8,
    pad_b00: u32,
    pad_b08: u32,
    pad_b18: u32,
    dram_coeff: u32,
    mrs14: u32,
    out: &mut [u32],
) -> Option<usize> {
    if !is_traced_gtx_subp0(active_subp0)
        || [pad_b00, pad_b08, pad_b18, dram_coeff, mrs14]
            .into_iter()
            .any(super::gr_golden::is_pri_error)
    {
        return None;
    }
    let b08_p0 = pad_cal_rmw(pad_b08, 0x3333);
    let b18_p0 = pad_cal_rmw(pad_b18, 0x3333);
    let mut b = SeqBuilder::new(out);
    b.fb_stop(true);
    b.write_list(&[
        (0x009a_0330, 0x0010_0014),
        (0x0000_d638, 0x0000_6000),
        (0x0000_d604, 0x0000_0001),
    ]);
    b.wait_ns(20_000);
    b.fbpa_enter_training_mode(active_subp0, 0x080c_0000);
    b.write_list(&[
        (0x009a_0698, 0x0000_0000),
        (0x009a_069c, 0x0000_0000),
        (0x009a_0824, 0xf78c_8fe7),
        (0x009a_0d40, 0x0001_e020),
        (0x009a_0800, 0x0000_0000),
        (0x0013_73f0, 0x0000_0003),
        (0x009a_0830, 0x0067_9098),
        (0x0013_73f4, 0x0001_1111),
        (0x0013_73f4, 0x0001_1110),
        (0x0013_73f4, 0x0001_1100),
        (0x0013_2020, 0x2003_0000),
        (0x0013_7320, 0x0000_0000),
        (0x0013_2030, 0x1000_0001),
        (0x0013_2034, 0x0e5f_1000),
        (0x0013_2024, 0x0005_3201),
        (0x0013_202c, 0x0000_0100),
        (0x0013_2028, 0x1008_0010),
        (0x0013_2020, 0x2003_0001),
    ]);
    b.poll_bitmask(0x0013_7390, 0x0002_0000, 0x0002_0000, 64_000);
    b.program_drampll_if_needed(dram_coeff, DRAMPLL_COEFF_P0, 0x0000_1100);
    b.write_list(&[
        (0x0013_73f4, 0x0000_1110),
        (0x0013_73ec, 0x0003_0000),
        (0x0013_73f0, 0x0000_0002),
        (0x0013_73f4, 0x0000_1112),
        (0x0013_73f4, 0x0000_0012),
        (0x009a_0808, 0x4808_0070),
        (0x009a_0200, 0x028f_1002),
        (0x009a_0824, 0xf78c_8fe5),
        (0x009a_0808, 0x4aa8_0070),
        (0x009a_0824, 0xf78c_8f85),
        (0x009a_1f38, 0x0001_3f3f),
        (0x009a_1f34, 0x0001_0000),
        (0x009a_0d34, 0x0000_0000),
    ]);
    b.wait_ns_13(300);
    b.write_list(&[(0x009a_065c, 0x0000_0022)]);
    b.wait_ns_13(300);
    if pad_b00 != PAD_CAL_CFG_STOCK {
        b.write_list(&[(0x009a_0b00, PAD_CAL_CFG_STOCK)]);
    }
    b.write_list(&[
        (0x009a_082c, 0x0005_0000),
        (0x009a_0830, 0x0067_a098),
        (0x009a_0248, 0x1c14_4444),
        (0x009a_0290, 0x1546_9838),
        (0x009a_0294, 0x3115_c393),
        (0x009a_0298, 0x5516_0800),
        (0x009a_029c, 0x2200_314a),
        (0x009a_02a0, 0x6d83_0032),
        (0x009a_02a4, 0x7472_70b2),
        (0x009a_02a8, 0x5100_0608),
        (0x009a_02cc, 0x0a06_3400),
        (0x009a_02e8, 0x0000_0007),
        (0x009a_0200, 0x0287_1003),
        (0x009a_0614, 0x6006_6e77),
        (0x009a_0610, 0x6006_6e77),
        (0x0010_0778, 0x8200_0666),
        (0x009a_024c, 0x1c04_062b),
        (0x009a_1f30, 0x002c_1c03),
        (0x009a_0590, 0x0b02_0f08),
        (0x009a_08e0, 0x0000_0011),
        (0x009a_0390, 0x2a80_052a),
        (0x009a_0394, 0x0000_3848),
        (0x009a_0508, 0x8000_0001),
        (0x009a_082c, 0x0005_8000),
        (0x009a_0b04, 0x3333_0000),
        (0x009a_0b14, 0x3333_0000),
        (0x009a_0b08, b08_p0),
        (0x009a_0b18, b18_p0),
        (0x009a_08d0, 0x000f_000f),
        (0x009a_0090, 0x4000_007e),
    ]);

    b.wait_ns(2_000);
    b.write_list(&[
        (0x009a_0314, 0x0000_0001),
        (0x009a_0310, 0x0000_0001),
        (0x009a_0210, 0x8000_0000),
        (0x009a_0390, 0x2a80_052b),
        (0x009a_0338, 0x0030_0103),
        (0x009a_0300, 0x0000_0177),
        (0x009a_0354, 0x0080_0622),
    ]);
    b.wait_ns(1_000);
    b.write_list(&[(0x009a_0330, 0x0010_0094)]);
    b.wait_ns_13(2_000);
    let mut post_mrs = [
        (0x009a_0340, 0x0050_08c0),
        (0x009a_0348, 0x0070_0000),
        (0x009a_0200, 0x8287_1003),
        (0x009a_0318, 0x0000_0001),
        (0x009a_0200, 0x0287_1003),
        (0x009a_0200, 0x0287_1003),
    ];
    let n_mrs = if mrs14 == MRS14_STOCK {
        5
    } else {
        post_mrs[2] = (0x009a_035c, MRS14_STOCK);
        post_mrs[3] = (0x009a_0200, 0x8287_1003);
        post_mrs[4] = (0x009a_0318, 0x0000_0001);
        6
    };
    b.write_list(&post_mrs[..n_mrs]);
    b.wait_ns(1_000);
    b.write_list_with_subp(
        &[(0x009a_0978, 0x887e_1e4f)],
        active_subp0,
        0xa40e_0000,
        &[],
    );
    b.poll_training_status(active_subp0, 500_000);
    b.wait_ns(1_000);
    b.write_list_with_subp(
        &[(0x009a_0800, 0x0000_0004)],
        active_subp0,
        0x250c_0000,
        &[],
    );
    b.fb_stop(false);
    b.write_list(&[(0x0017_e298, 0x1551_1554)]);
    b.exit();
    b.finish()
}

/// Headless `SEQ3_P0_to_P5` (P0 5508 MHz -> P5 810 MHz GDDR5X step-down).
///
/// Evidence class: original-driver mmiotrace observation
/// (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:1044352-1044533`,
/// kick `L1044795`, cross-checked against Cycle 4 `L4064439`; headless omits
/// PDISP vblank preamble and `0x62c000`).
pub fn build_seq3_p0_to_p5(
    scope: ValidatedMclkScope,
    pad_b08: u32,
    pad_b18: u32,
    out: &mut [u32],
) -> Option<usize> {
    let scope = scope.require_profile(MclkProfile::Gtx1080Ti)?;
    build_seq3_p0_to_p5_raw(scope.topology().active_subp0, pad_b08, pad_b18, out)
}

fn build_seq3_p0_to_p5_raw(
    active_subp0: u8,
    pad_b08: u32,
    pad_b18: u32,
    out: &mut [u32],
) -> Option<usize> {
    if !is_traced_gtx_subp0(active_subp0)
        || super::gr_golden::is_pri_error(pad_b08)
        || super::gr_golden::is_pri_error(pad_b18)
    {
        return None;
    }
    let b08_p5 = pad_cal_rmw(pad_b08, 0x5555);
    let b18_p5 = pad_cal_rmw(pad_b18, 0x5555);
    let mut b = SeqBuilder::new(out);
    b.fb_stop(true);
    b.write_list_with_subp(
        &[],
        active_subp0,
        0x240c_0000,
        &[(0x009a_0210, 0x0000_0000)],
    );
    b.trigger_fbpa_training();
    b.write_list(&[
        (0x009a_0200, 0x8287_1003),
        (0x009a_0314, 0x0000_0001),
        (0x009a_0200, 0x0287_1003),
        (0x009a_0090, 0x0000_0061),
        (0x009a_0090, 0xc000_007f),
    ]);
    b.wait_ns(1_000);
    b.write_list(&[
        (0x009a_0698, 0x0000_0000),
        (0x009a_069c, 0x0000_0000),
        (0x009a_0824, 0xf78f_8f85),
        (0x009a_1f38, 0x0001_3f3f),
        (0x009a_1f34, 0x0001_0000),
        (0x009a_0d34, 0x0000_0000),
        (0x009a_0824, 0xf78f_8fe7),
        (0x009a_0d40, 0x0001_e000),
        (0x009a_0824, 0x4087_8fe7),
        (0x009a_0808, 0x4aa0_0070),
        (0x009a_0200, 0x0287_9003),
        (0x009a_0830, 0x0167_2098),
        (0x009a_0830, 0x0067_2098),
        (0x0013_73f4, 0x0000_1112),
        (0x0013_73f4, 0x0000_1110),
        (0x0013_73f4, 0x0000_1100),
        (0x0013_2000, 0x9803_0000),
        (0x0013_2000, 0x9803_0002),
        (0x0013_2020, 0x2003_0000),
        (0x0013_7320, 0x0000_0000),
        (0x0013_2030, 0x1000_0006),
        (0x0013_2034, 0x0667_1000),
        (0x0013_2024, 0x0002_3b01),
        (0x0013_202c, 0x0000_0100),
        (0x0013_2028, 0x1008_0010),
        (0x0013_2020, 0x2003_0001),
    ]);
    b.poll_bitmask(0x0013_7390, 0x0002_0000, 0x0002_0000, 64_000);
    b.write_list(&[
        (0x0013_202c, 0x0000_0300),
        (0x0013_2028, 0x1004_0010),
        (0x0013_73f4, 0x0001_1100),
        (0x0013_73f4, 0x0001_1110),
        (0x0013_73f0, 0x0000_0001),
        (0x0013_73ec, 0x0001_0000),
        (0x0013_73f4, 0x0001_1111),
        (0x0013_73f4, 0x0000_1111),
        (0x009a_0830, 0x0027_2099),
        (0x009a_065c, 0x0000_0011),
        (0x009a_0670, 0xb408_1306),
        (0x009a_0698, 0x0000_0000),
        (0x009a_069c, 0x0000_0000),
        (0x009a_0694, 0x060c_060c),
        (0x009a_0824, 0x4084_8fe7),
    ]);
    b.wait_ns_13(300);
    b.wait_ns(10_000);
    b.write_list(&[
        (0x009a_0670, 0x3408_1306),
        (0x009a_0590, 0x0b00_0f08),
        (0x009a_082c, 0x0015_8000),
        (0x009a_0830, 0x0027_1099),
        (0x009a_0248, 0x0914_4444),
        (0x009a_0290, 0x0716_2d12),
        (0x009a_0294, 0x2411_c289),
        (0x009a_0298, 0xaa07_0411),
        (0x009a_029c, 0x2200_194a),
        (0x009a_02a0, 0xd361_8032),
        (0x009a_02a4, 0xa6b2_70a2),
        (0x009a_02a8, 0x0100_860b),
        (0x009a_02cc, 0x0a02_3900),
        (0x009a_02e8, 0x0000_0006),
        (0x009a_0200, 0x028f_9002),
        (0x009a_0614, 0x4004_4e77),
        (0x009a_0610, 0x4004_4e77),
        (0x009a_0808, 0x4aa0_0050),
        (0x0010_0778, 0x8200_0444),
        (0x009a_024c, 0x0904_062b),
        (0x009a_1f30, 0x002c_1803),
        (0x009a_08e0, 0x0000_0000),
        (0x009a_0390, 0x0000_092a),
        (0x009a_0394, 0x0000_3041),
        (0x009a_0508, 0x8000_000a),
        (0x009a_082c, 0x0015_0000),
        (0x009a_0b04, 0x5555_0000),
        (0x009a_0b14, 0x5555_0000),
        (0x009a_0b08, b08_p5),
        (0x009a_0b18, b18_p5),
        (0x009a_08d0, 0x0033_0033),
        (0x009a_0090, 0x4000_007e),
    ]);
    b.wait_ns(2_000);
    b.write_list(&[
        (0x009a_0314, 0x0000_0001),
        (0x009a_0310, 0x0000_0001),
        (0x009a_0210, 0x8000_0000),
        (0x009a_0390, 0x0000_092a),
        (0x009a_0338, 0x0030_0123),
        (0x009a_0300, 0x0000_0325),
        (0x009a_0354, 0x0080_0400),
    ]);
    b.wait_ns(1_000);
    b.write_list(&[
        (0x009a_0330, 0x0010_0030),
        (0x009a_0340, 0x0050_02c0),
        (0x009a_0348, 0x0070_0080),
        (0x0000_d638, 0x0000_3000),
        (0x0000_d604, 0x0000_0001),
    ]);
    b.wait_ns(20_000);
    b.write_list(&[
        (0x009a_0200, 0x828f_9002),
        (0x009a_0318, 0x0000_0001),
        (0x009a_0200, 0x028f_9002),
    ]);
    b.wait_ns(1_000);
    b.write_list_with_subp(
        &[(0x009a_0978, 0x887a_1e4b), (0x009a_0830, 0x0027_1099)],
        active_subp0,
        0x980a_0000,
        &[],
    );
    b.poll_training_status(active_subp0, 500_000);
    b.write_list_with_subp(
        &[(0x009a_0830, 0x0127_1099), (0x009a_0830, 0x0027_1099)],
        active_subp0,
        0x1908_0000,
        &[],
    );
    b.fb_stop(false);
    b.write_list(&[(0x009a_0200, 0x028f_9802), (0x0017_e298, 0x0000_0000)]);
    b.exit();
    b.finish()
}

/// Headless `SEQ4_P5_to_P8` (P5 810 MHz -> P8 405 MHz boot-clock restore).
///
/// Evidence class: original-driver mmiotrace observation
/// (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:1083752-1083877`,
/// kick `L1084139`, cross-checked against Cycle 4 `L4098763`; headless omits
/// PDISP vblank preamble and `0x62c000`).
pub fn build_seq4_p5_to_p8(scope: ValidatedMclkScope, out: &mut [u32]) -> Option<usize> {
    let scope = scope.require_profile(MclkProfile::Gtx1080Ti)?;
    build_seq4_p5_to_p8_raw(scope.topology().active_subp0, out)
}

fn build_seq4_p5_to_p8_raw(active_subp0: u8, out: &mut [u32]) -> Option<usize> {
    if !is_traced_gtx_subp0(active_subp0) {
        return None;
    }
    let mut b = SeqBuilder::new(out);
    b.fb_stop(true);
    b.fbpa_enter_training_mode(active_subp0, 0x180c_0000);
    b.write_list(&[
        (0x009a_0698, 0x0000_0000),
        (0x009a_069c, 0x0000_0000),
        (0x009a_0824, 0x4087_8fe7),
        (0x009a_1f38, 0x0001_3f3f),
        (0x009a_1f34, 0x0001_0000),
        (0x009a_0d34, 0x0000_0000),
        (0x009a_0824, 0xc08f_8fe7),
        (0x009a_0824, 0x4087_8fe7),
        (0x0013_73f4, 0x0001_1111),
        (0x0013_73f4, 0x0001_1110),
        (0x0013_73f4, 0x0001_1100),
        (0x0013_2020, 0x2003_0000),
        (0x0013_7320, 0x0000_0000),
        (0x0013_2024, 0x0004_3b01),
        (0x0013_202c, 0x0000_0100),
        (0x0013_2028, 0x1008_0010),
        (0x0013_2020, 0x2003_0001),
    ]);
    b.poll_bitmask(0x0013_7390, 0x0002_0000, 0x0002_0000, 64_000);
    b.write_list(&[
        (0x0013_202c, 0x0000_0300),
        (0x0013_2028, 0x1004_0010),
        (0x0013_73f4, 0x0001_1110),
        (0x0013_73ec, 0x0001_0000),
        (0x0013_73f4, 0x0001_1111),
        (0x0013_73f4, 0x0000_1111),
        (0x009a_065c, 0x0000_0000),
        (0x009a_0698, 0x0606_0606),
        (0x009a_069c, 0x0606_0606),
        (0x009a_0694, 0x060c_060c),
        (0x009a_0824, 0x4084_8fe7),
    ]);
    b.wait_ns_13(300);
    b.write_list(&[
        (0x009a_0248, 0x0514_4444),
        (0x009a_0290, 0x040c_170a),
        (0x009a_0294, 0x2411_0289),
        (0x009a_0298, 0xaa04_0311),
        (0x009a_02cc, 0x0a01_3900),
        (0x009a_0808, 0x4800_0070),
        (0x009a_024c, 0x0504_062b),
        (0x009a_08e0, 0x0000_0000),
        (0x009a_0090, 0x4000_007e),
    ]);
    b.wait_ns(2_000);
    b.write_list(&[
        (0x009a_0314, 0x0000_0001),
        (0x009a_0310, 0x0000_0001),
        (0x009a_0210, 0x8000_0000),
        (0x009a_0338, 0x0030_0023),
        (0x009a_0300, 0x0000_0025),
    ]);
    b.wait_ns(1_000);
    b.write_list(&[
        (0x009a_0340, 0x0050_0180),
        (0x009a_0200, 0x828f_9002),
        (0x009a_0318, 0x0000_0001),
        (0x009a_0200, 0x028f_9002),
    ]);
    b.wait_ns(1_000);
    b.gtx_finish_p8_training(active_subp0)
}

/// Headless Tesla P40 (`10de:1b38`, GDDR5) cold-boot `SEQ1_init` (405 MHz P8 calibration).
///
/// Evidence class: `[O]` stock 580.178.04 bare-metal mmiotrace on GP102 `10de:1b38`
/// (Cycle A `L873250-L873660`). Stock divergence `SD-3840`: strips `0x0002_0034`
/// profiler stamps (matching `gp106_mclk`) and omits PDISP vblank wait.
pub fn build_p40_seq1_init_p8(scope: ValidatedMclkScope, out: &mut [u32]) -> Option<usize> {
    scope.require_profile(MclkProfile::TeslaP40)?;
    let mut b = SeqBuilder::new(out);
    b.fb_stop(true);
    b.write_list(&[
        (0x009a_0200, 0x02cf_9000),
        (0x009a_0910, 0x000c_0000),
        (0x009a_0914, 0x000c_0000),
        (0x009a_0210, 0x0000_0000),
    ]);
    b.trigger_fbpa_training();
    b.write_list(&[
        (0x009a_0348, 0x0070_0180),
        (0x009a_0200, 0x82cf_9000),
        (0x009a_0314, 0x0000_0001),
        (0x009a_0200, 0x02cf_9000),
        (0x009a_0090, 0x0000_0061),
        (0x009a_0090, 0xc000_007f),
    ]);
    b.wait_ns(1_000);
    b.write_list(&[
        (0x009a_0698, 0x0000_0000),
        (0x009a_069c, 0x0000_0000),
        (0x009a_0824, 0x0083_8fe7),
        (0x009a_1f38, 0x0001_0000),
        (0x009a_1f34, 0x0001_0000),
        (0x009a_0d34, 0x0000_0000),
        (0x009a_0824, 0x808b_8fe7),
        (0x009a_0824, 0x0087_8fe7),
        (0x0013_73f4, 0x0001_0011),
        (0x0013_73f4, 0x0001_0010),
        (0x0013_73f4, 0x0001_0000),
        (0x0013_2000, 0x1801_0000),
        (0x0013_2000, 0x1801_0002),
        (0x0013_73f4, 0x0001_0100),
        (0x0013_73f4, 0x0001_0110),
        (0x0013_73ec, 0x0001_0000),
        (0x0013_73f4, 0x0001_0111),
        (0x0013_73f4, 0x0000_0111),
        (0x009a_065c, 0x0000_0000),
        (0x009a_0698, 0x0606_0606),
        (0x009a_069c, 0x0606_0606),
        (0x009a_0694, 0x060c_060c),
        (0x009a_0824, 0x0080_8fe7),
    ]);
    b.wait_ns_13(300);
    b.write_list(&[
        (0x009a_1f30, 0x002c_1603),
        (0x009a_08e0, 0x0000_0000),
        (0x009a_0390, 0x0000_0000),
        (0x009a_0394, 0x0000_0000),
        (0x009a_0b00, PAD_CAL_CFG_STOCK),
        (0x009a_0090, 0x4000_007e),
    ]);
    b.wait_ns(2_000);
    b.write_list(&[
        (0x009a_0314, 0x0000_0001),
        (0x009a_0310, 0x0000_0001),
        (0x009a_0210, 0x8000_0000),
        (0x009a_0390, 0x0000_0000),
        (0x009a_0300, 0x0000_0015),
    ]);
    b.wait_ns(1_000);
    b.write_list(&[
        (0x009a_0348, 0x0070_0180),
        (0x009a_0200, 0x82cf_9000),
        (0x009a_0318, 0x0000_0001),
        (0x009a_0200, 0x02cf_9000),
    ]);
    b.wait_ns(1_000);
    b.p40_finish_p8_training(FBP_MASK)
}

/// Headless Tesla P40 (`10de:1b38`, GDDR5) `SEQ2_P8_to_P0` (405 MHz -> 3615 MHz).
///
/// Evidence class: original-driver mmiotrace observation
/// (NVIDIA 580.178.04 on GP102 `10de:1b38`, `p40-mclk-mmiotrace-20261227/mmiotrace.txt`
/// Cycle A cold `L878640-L879150`, cross-checked against Cycle B `L4989240-L4989750`
/// and Cycle D `cuCtxCreate` `L31861760-L31862400`; strips `0x0002_0034` profiler stamps).
pub fn build_p40_seq2_p8_to_p0(
    scope: ValidatedMclkScope,
    dram_coeff: u32,
    mux_f4: u32,
    out: &mut [u32],
) -> Option<usize> {
    scope.require_profile(MclkProfile::TeslaP40)?;
    if super::gr_golden::is_pri_error(dram_coeff) || super::gr_golden::is_pri_error(mux_f4) {
        return None;
    }
    let warm_f4 = (mux_f4 & 0x1000) != 0;
    let f4_hi = if warm_f4 { 0x0000_1000 } else { 0x0000_0000 };
    let mut b = SeqBuilder::new(out);
    b.fb_stop(true);
    // Raise FBVDDQ rail (DCB 0x18 GPIO) and settle 20 us.
    b.write_list(&[
        (0x009a_0330, 0x0010_0027),
        (0x0000_d638, 0x0000_6000),
        (0x0000_d604, 0x0000_0001),
    ]);
    b.wait_ns(20_000);
    b.write_list(&[
        (0x009a_0200, 0x02cf_9000),
        (0x009a_0910, 0x080c_0000),
        (0x009a_0914, 0x080c_0000),
        (0x009a_0210, 0x0000_0000),
    ]);
    b.trigger_fbpa_training();
    b.write_list(&[
        (0x009a_0200, 0x82cf_9000),
        (0x009a_0314, 0x0000_0001),
        (0x009a_0200, 0x02cf_9000),
        (0x009a_0090, 0x0000_0061),
        (0x009a_0090, 0xc000_007f),
    ]);
    b.wait_ns(1_000);
    b.write_list(&[
        (0x009a_0698, 0x0000_0000),
        (0x009a_069c, 0x0000_0000),
        (0x009a_0824, 0xf788_8fe7),
        (0x009a_0d40, 0x0001_e020),
        (0x009a_0824, 0xf78c_8fe7),
        (0x009a_0200, 0x1acf_9000),
        (0x009a_0800, 0x0000_0000),
        (0x0013_73f0, 0x0000_0003),
        (0x009a_0830, 0x0067_9090),
        (0x0013_73f4, 0x0001_0111 | f4_hi),
        (0x0013_73f4, 0x0001_0110 | f4_hi),
        (0x0013_73f4, 0x0001_0100 | f4_hi),
        (0x0013_2020, 0x2003_0000),
        (0x0013_7320, 0x0000_0000),
        (0x0013_2030, 0x0000_0004),
        (0x0013_2034, 0xf969_0000),
        (0x0013_2024, 0x0005_3301),
        (0x0013_202c, 0x0000_0100),
        (0x0013_2028, 0x1008_0010),
        (0x0013_2020, 0x2003_0001),
    ]);
    b.poll_bitmask(0x0013_7390, 0x0002_0000, 0x0002_0000, 64_000);
    b.program_drampll_if_needed(dram_coeff, P40_DRAMPLL_COEFF_P0, 0x0000_0100 | f4_hi);
    const P40_SEQ2_POST_DRAMPLL: [(u32, u32); 14] = [
        (0x0013_73f4, 0x0000_1100),
        (0x0013_73f4, 0x0000_1110),
        (0x0013_73ec, 0x0003_0000),
        (0x0013_73f0, 0x0000_0002),
        (0x0013_73f4, 0x0000_1112),
        (0x0013_73f4, 0x0000_0012),
        (0x009a_0808, 0x4808_0070),
        (0x009a_0200, 0x1acf_1000),
        (0x009a_0824, 0xf78c_8fe5),
        (0x009a_0808, 0x4aa8_0070),
        (0x009a_0824, 0xf78c_8f85),
        (0x009a_1f38, 0x0001_0000),
        (0x009a_1f34, 0x0001_0000),
        (0x009a_0d34, 0x0000_0000),
    ];
    b.write_list(&P40_SEQ2_POST_DRAMPLL[usize::from(warm_f4)..]);
    b.wait_ns_13(300);
    b.write_list(&[
        (0x009a_065c, 0x0000_0022),
        (0x009a_060c, 0xfd00_20d0),
        (0x009a_0824, 0xf788_8f85),
    ]);
    b.wait_ns_13(300);
    b.write_list(&[
        (0x009a_082c, 0x0005_0000),
        (0x009a_0830, 0x0067_a090),
        (0x009a_0248, 0x1314_4444),
        (0x009a_0290, 0x1d60_d14d),
        (0x009a_0294, 0x2d77_4294),
        (0x009a_0298, 0x881f_0a00),
        (0x009a_029c, 0x0000_38aa),
        (0x009a_02a0, 0xd583_8032),
        (0x009a_02a8, 0x0100_860f),
        (0x009a_02cc, 0x0a08_3900),
        (0x009a_0614, 0x4004_4e77),
        (0x009a_0610, 0x4004_4e77),
        (0x0010_0778, 0x8200_0444),
        (0x009a_024c, 0x1302_06ec),
        (0x009a_1f30, 0x002c_1803),
        (0x009a_08e0, 0x0000_0000),
        (0x009a_0090, 0x4000_007e),
    ]);
    b.wait_ns(2_000);
    // GDDR5 training pass 1 (WCK / write training).
    b.write_list(&[
        (0x009a_0314, 0x0000_0001),
        (0x009a_0310, 0x0000_0001),
        (0x009a_0210, 0x8000_0000),
        (0x009a_0294, 0x2577_4294),
        (0x009a_0910, 0xa401_0000),
        (0x009a_0914, 0xa401_0000),
    ]);
    b.poll_training_status(FBP_MASK, 500_000);
    b.wait_ns(1_000);
    b.write_list(&[
        (0x009a_0294, 0x2d77_4294),
        (0x009a_0338, 0x0030_0103),
        (0x009a_033c, 0x0040_01ef),
        (0x009a_0300, 0x0000_0b7d),
        (0x009a_0354, 0x0080_0002),
    ]);
    b.wait_ns(1_000);
    b.write_list(&[
        (0x009a_0330, 0x0010_0024),
        (0x009a_0340, 0x0050_0c00),
        (0x009a_0344, 0x0060_0118),
        (0x009a_0348, 0x0070_0100),
        (0x009a_0200, 0x9acf_1000),
        (0x009a_0318, 0x0000_0001),
        (0x009a_0200, 0x1acf_1000),
    ]);
    b.wait_ns(1_000);
    // GDDR5 training pass 2 (read / DQ / EDC training).
    b.write_list(&[
        (0x009a_0978, 0x88fe_1e0f),
        (0x009a_0910, 0xa40e_0000),
        (0x009a_0914, 0xa40e_0000),
    ]);
    b.poll_training_status(FBP_MASK, 500_000);
    b.wait_ns(1_000);
    b.write_list(&[
        (0x009a_0200, 0x3acf_1000),
        (0x009a_0910, 0x250c_0000),
        (0x009a_0914, 0x250c_0000),
    ]);
    b.fb_stop(false);
    b.exit();
    b.finish()
}

/// Headless Tesla P40 (`10de:1b38`, GDDR5) direct `SEQ3_P0_to_P8` (3615 MHz -> 405 MHz).
///
/// Evidence class: original-driver mmiotrace observation
/// (NVIDIA 580.178.04 on GP102 `10de:1b38`, `p40-mclk-mmiotrace-20261227/mmiotrace.txt`
/// Cycle A `L3237750-L3238220`, bit-for-bit identical to Cycle B `L6180400-L6180900`;
/// strips `0x0002_0034` profiler stamps).
pub fn build_p40_seq3_p0_to_p8(scope: ValidatedMclkScope, out: &mut [u32]) -> Option<usize> {
    scope.require_profile(MclkProfile::TeslaP40)?;
    let mut b = SeqBuilder::new(out);
    b.fb_stop(true);
    b.write_list(&[
        (0x009a_0200, 0x1acf_1000),
        (0x009a_0910, 0x240c_0000),
        (0x009a_0914, 0x240c_0000),
        (0x009a_0210, 0x0000_0000),
    ]);
    b.trigger_fbpa_training();
    b.write_list(&[
        (0x009a_0200, 0x9acf_1000),
        (0x009a_0314, 0x0000_0001),
        (0x009a_0200, 0x1acf_1000),
        (0x009a_0090, 0x0000_0061),
        (0x009a_0090, 0xc000_007f),
    ]);
    b.wait_ns(1_000);
    b.write_list(&[
        (0x009a_0698, 0x0000_0000),
        (0x009a_069c, 0x0000_0000),
        (0x009a_0824, 0xf78b_8f85),
        (0x009a_1f38, 0x0001_0000),
        (0x009a_1f34, 0x0001_0000),
        (0x009a_0d34, 0x0000_0000),
        (0x009a_0824, 0xf78b_8fe7),
        (0x009a_0d40, 0x0001_e000),
        (0x009a_0824, 0x0087_8fe7),
        (0x009a_0808, 0x4aa0_0070),
        (0x009a_0200, 0x02cf_9000),
        (0x009a_0800, 0x0000_0004),
        (0x009a_0830, 0x0167_2090),
        (0x009a_0830, 0x0067_2090),
        (0x0013_73f4, 0x0000_1112),
        (0x0013_73f4, 0x0000_1110),
        (0x0013_73f4, 0x0000_1100),
        (0x0013_2000, 0x9803_0000),
        (0x0013_2000, 0x9803_0002),
        (0x0013_2020, 0x2003_0000),
        (0x0013_7320, 0x0000_0000),
        (0x0013_2030, 0x1000_0006),
        (0x0013_2034, 0x0667_1000),
        (0x0013_2024, 0x0004_3b01),
        (0x0013_202c, 0x0000_0100),
        (0x0013_2028, 0x1008_0010),
        (0x0013_2020, 0x2003_0001),
    ]);
    b.poll_bitmask(0x0013_7390, 0x0002_0000, 0x0002_0000, 64_000);
    b.write_list(&[
        (0x0013_202c, 0x0000_0300),
        (0x0013_2028, 0x1004_0010),
        (0x0013_73f4, 0x0001_1100),
        (0x0013_73f4, 0x0001_1110),
        (0x0013_73f0, 0x0000_0001),
        (0x0013_73ec, 0x0001_0000),
        (0x0013_73f4, 0x0001_1111),
        (0x0013_73f4, 0x0000_1111),
        (0x009a_0830, 0x0027_2091),
        (0x009a_065c, 0x0000_0000),
        (0x009a_0698, 0x0606_0606),
        (0x009a_069c, 0x0606_0606),
        (0x009a_0694, 0x060c_060c),
        (0x009a_060c, 0xfd00_2050),
        (0x009a_0824, 0x0080_8fe7),
    ]);
    b.wait_ns_13(300);
    b.write_list(&[
        (0x009a_082c, 0x0015_0000),
        (0x009a_0830, 0x0027_1091),
        (0x009a_0248, 0x0314_4444),
        (0x009a_0290, 0x040c_170a),
        (0x009a_0294, 0x2411_0287),
        (0x009a_0298, 0x8804_0311),
        (0x009a_029c, 0x2200_18aa),
        (0x009a_02a0, 0xd361_8032),
        (0x009a_02a8, 0x0100_860b),
        (0x009a_02cc, 0x0a01_3900),
        (0x009a_0614, 0x3003_3e77),
        (0x009a_0610, 0x3003_3e77),
        (0x009a_0808, 0x4800_0070),
        (0x0010_0778, 0x8200_0333),
        (0x009a_024c, 0x0302_06ec),
        (0x009a_1f30, 0x002c_1603),
        (0x009a_08e0, 0x0000_0000),
        (0x009a_0090, 0x4000_007e),
    ]);
    b.wait_ns(2_000);
    b.write_list(&[
        (0x009a_0314, 0x0000_0001),
        (0x009a_0310, 0x0000_0001),
        (0x009a_0210, 0x8000_0000),
        (0x009a_0338, 0x0030_0023),
        (0x009a_033c, 0x0040_07ef),
        (0x009a_0300, 0x0000_0015),
        (0x009a_0354, 0x0080_0000),
    ]);
    b.wait_ns(1_000);
    // Lower FBVDDQ rail (DCB 0x18 GPIO) and settle 20 us.
    b.write_list(&[
        (0x009a_0330, 0x0010_0033),
        (0x009a_0340, 0x0050_0180),
        (0x009a_0344, 0x0060_0008),
        (0x009a_0348, 0x0070_0180),
        (0x0000_d638, 0x0000_3000),
        (0x0000_d604, 0x0000_0001),
    ]);
    b.wait_ns(20_000);
    b.write_list(&[
        (0x009a_0200, 0x82cf_9000),
        (0x009a_0318, 0x0000_0001),
        (0x009a_0200, 0x02cf_9000),
    ]);
    b.wait_ns(1_000);
    b.p40_finish_p8_training(FBP_MASK)
}

/// BAR0 mirror of the PCI configuration space (word 0 = device ID << 16 | vendor ID).
///
/// Evidence class: open sources (Linux `v6.8` Nouveau `nvkm/subdev/pci/nv40.c`
/// `nv40_pci_rd32()` = `nvkm_rd32(device, 0x088000 + addr)`, used by
/// `nvkm/subdev/pci/gp100.c` `gp100_pci_func`).
pub const PCI_CONFIG_MIRROR: u32 = 0x0008_8000;

/// PCI ID word of the GTX 1080 Ti (`10de:1b06`, GP102 GDDR5X).
pub const PCI_ID_GTX_1080_TI: u32 = 0x1b06_10de;
/// PCI ID word of the Tesla P40 (`10de:1b38`, GP102GL GDDR5).
pub const PCI_ID_TESLA_P40: u32 = 0x1b38_10de;

/// `active_subp0` of the traced board: subpartition 0 fused off on FBP0 only (11 of 12).
/// The per-FBP `0x910`/`0x914` writes and training masks of `SEQ1..SEQ4` were observed
/// for this layout alone.
///
/// Evidence class: original-driver mmiotrace observation
/// (`reports/original-mmiotrace-gp102-mclk-p0-summary.json`).
pub const TRACED_ACTIVE_SUBP0: u8 = 0x3e;

/// Raw register values the scope guard decides on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScopeProbe {
    /// `0x000000` `NV_PMC_BOOT_0`.
    pub boot0: u32,
    /// `PCI_CONFIG_MIRROR` word 0.
    pub pci_id: u32,
    /// `0x101000`; the RAM configuration strap is bits 5:2 (Nouveau `nvkm_fb_bios_memtype()`).
    pub strap: u32,
    /// `0x022438` FBP count.
    pub fbp_count: u32,
    /// `0x021c00`; a set bit in 5:0 is an FBP whose subpartition 0 is fused off.
    pub fuse_subp0: u32,
    /// [`FUSE_OPT_FBPA`] (`0x021c14`, `NV_FUSE_STATUS_OPT_FBIO` via `mmu::vram` `_nv028950rm` /
    /// Linux v6.8 Nouveau `gp100.c`). On GP102 the scope guard admits ONLY exact raw `0`,
    /// matching bare-metal GTX 1080 Ti (`10de:1b06`, PR #476) and Tesla P40 (`10de:1b38`);
    /// P102-100 (`10de:1b07`, FBP0 fused off) reads `1` and is refused.
    pub fuse_fbpa: u32,
    /// [`FUSE_OPT_FBP`] (`0x021d38`, `NV_FUSE_STATUS_OPT_FBP` via `mmu::vram` `_nv029002rm` /
    /// Linux v6.8 Nouveau `gp100.c`). On GP102 the scope guard admits ONLY exact raw `0`,
    /// matching bare-metal GTX 1080 Ti (`10de:1b06`, PR #476) and Tesla P40 (`10de:1b38`);
    /// P102-100 (`10de:1b07`, FBP0 fused off) reads `1` and is refused.
    pub fuse_fbp: u32,
}

impl ScopeProbe {
    /// The strap word is a failed BAR0 access (`0xbadf....`, all ones), not a strap. Its
    /// bits 5:2 can then read as 0, the one strap in scope, so the caller reports a
    /// register access failure instead of taking the answer (and does not cache it).
    pub const fn strap_read_failed(&self) -> bool {
        super::gr_golden::is_pri_error(self.strap)
    }

    /// The first of the seven probe words that is a failed BAR0 access, in read order
    /// (`boot0`, `pci_id`, `strap`, `fbp_count`, `fuse_subp0`, `fuse_fbpa`, `fuse_fbp`).
    /// `None` when every word
    /// is a real value, including a readable layout this scope does not support.
    /// The first of the three FBP/FBPA/subpartition fuse words that is a failed BAR0 access,
    /// in read order (`fuse_subp0`, `fuse_fbpa`, `fuse_fbp`).
    pub const fn failed_fuse_word(&self) -> Option<u32> {
        if super::gr_golden::is_pri_error(self.fuse_subp0) {
            Some(self.fuse_subp0)
        } else if super::gr_golden::is_pri_error(self.fuse_fbpa) {
            Some(self.fuse_fbpa)
        } else if super::gr_golden::is_pri_error(self.fuse_fbp) {
            Some(self.fuse_fbp)
        } else {
            None
        }
    }

    pub const fn failed_word(&self) -> Option<u32> {
        if super::gr_golden::is_pri_error(self.boot0) {
            Some(self.boot0)
        } else if super::gr_golden::is_pri_error(self.pci_id) {
            Some(self.pci_id)
        } else if self.strap_read_failed() {
            Some(self.strap)
        } else if super::gr_golden::is_pri_error(self.fbp_count) {
            Some(self.fbp_count)
        } else {
            self.failed_fuse_word()
        }
    }

    /// Any probe word failed to read. That is not a board identity: the caller returns
    /// a register-access error and does not cache it.
    pub const fn read_failed(&self) -> bool {
        self.failed_word().is_some()
    }
}

/// FBPA and FBP floorsweep fuse words. The addresses and their GM10x/GM20x fuse-HAL
/// derivation (`_nv028950rm`, `_nv029002rm`) are in [`crate::mmu::vram`]; these are the
/// same constants under the names the GP102 MCLK guard uses.
pub use crate::mmu::vram::{
    MAXWELL_FUSE_OPT_FBIO as FUSE_OPT_FBPA, MAXWELL_FUSE_OPT_FBP as FUSE_OPT_FBP,
};

/// The FBP layout a [`ScopeProbe`] reads, decoded from its three fuse words. The decode is
/// shared by every board; which layouts a board may run the SEQ scripts on is a separate
/// accept rule per device ID ([`FbpTopology::is_gtx1080ti_traced`]).
///
/// A set bit in `5:0` of a fuse word names one of the [`FBP_COUNT`] FBPs (FBPAs) and means it
/// is fused off, so each mask is the inverse of its word within [`FBP_MASK`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FbpTopology {
    /// FBPs present: `!0x21d38 & FBP_MASK`.
    pub active_fbp_mask: u8,
    /// FBPAs present: `!0x21c14 & FBP_MASK`.
    pub active_fbpa_mask: u8,
    /// FBPs whose subpartition 0 is present: `!0x21c00 & FBP_MASK`.
    pub active_subp0: u8,
}

impl FbpTopology {
    /// Decodes the fuse words of a readable probe. `None` when `0x21c14` or `0x21d38` has a
    /// set bit above 5: six FBPs give those bits no meaning, so the layout is unknown.
    ///
    /// Bits above 5 of `0x21c00` are not interpreted, as in the guard before the decode was
    /// shared, so the accept rule of the traced GTX 1080 Ti is unchanged.
    pub const fn decode(probe: &ScopeProbe) -> Option<Self> {
        if probe.failed_fuse_word().is_some() {
            return None;
        }
        let high = !(FBP_MASK as u32);
        if probe.fuse_fbpa & high != 0 || probe.fuse_fbp & high != 0 {
            return None;
        }
        Some(Self {
            active_fbp_mask: active_mask(probe.fuse_fbp),
            active_fbpa_mask: active_mask(probe.fuse_fbpa),
            active_subp0: active_mask(probe.fuse_subp0),
        })
    }

    /// Accept rule of the GTX 1080 Ti (`10de:1b06`): all six FBPs and FBPAs present and the
    /// traced subpartition layout (`TRACED_ACTIVE_SUBP0`). The `SEQ1..SEQ4` scripts were
    /// observed on this layout alone. With [`Self::decode`] this is exactly "`0x21c14` and
    /// `0x21d38` read 0 and `!0x21c00 & 0x3f == 0x3e`".
    const fn has_all_fbps(&self) -> bool {
        self.active_fbp_mask == FBP_MASK && self.active_fbpa_mask == FBP_MASK
    }

    pub const fn is_gtx1080ti_traced(&self) -> bool {
        self.has_all_fbps() && is_traced_gtx_subp0(self.active_subp0)
    }

    /// Accept rule of the Tesla P40 (`10de:1b38`): all six FBPs, all six FBPAs, and all
    /// twelve subpartitions (`active_subp0 == FBP_MASK == 0x3f`) present.
    pub const fn is_tesla_p40_traced(&self) -> bool {
        self.has_all_fbps() && self.active_subp0 == FBP_MASK
    }

    /// Returns the validated [`MclkProfile`] implied by this topology, or `None` if it
    /// matches neither the traced 11-subpartition GTX 1080 Ti nor the 12-subpartition P40.
    pub const fn profile(&self) -> Option<MclkProfile> {
        if self.is_gtx1080ti_traced() {
            Some(MclkProfile::Gtx1080Ti)
        } else if self.is_tesla_p40_traced() {
            Some(MclkProfile::TeslaP40)
        } else {
            None
        }
    }
}

/// Units present in a fuse word: the clear bits of `5:0` (a set bit is fused off).
///
/// Not `mmu::vram::maxwell_fbpa_enable_mask`: that one keeps bits `15:0` of the word as the
/// stock GM10x/GM20x fuse query does and returns up to 64 FBPAs, while this guard sees every
/// bit of the raw word ([`FbpTopology::decode`] refuses the ones above 5) and needs a `u8`.
const fn active_mask(fuse: u32) -> u8 {
    !(fuse as u8) & FBP_MASK
}

/// Why [`gp102_scope`] refused a probe. The value is logged as note `4c4702a3`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum ScopeRefusal {
    /// A probe word is a failed BAR0 access ([`ScopeProbe::read_failed`]); not a layout.
    ReadFailed = 0,
    /// Not GP102 (`boot0`), RAM strap not 0, or the FBP count word is not six.
    Identity = 1,
    /// `0x21c14` or `0x21d38` has a set bit above 5 ([`FbpTopology::decode`]).
    UnknownFuseBits = 2,
    /// A device ID with no accept rule in this tree.
    Device = 3,
    /// An admitted device ID whose decoded layout is not one its accept rule names.
    Layout = 4,
}

/// Scope guard of the MCLK switch: returns the decoded [`FbpTopology`] only for a GP102
/// with RAM strap 0 and six FBPs whose device ID and fuse layout match one of the two
/// traced board rules:
/// - GeForce GTX 1080 Ti (`10de:1b06`, GDDR5X): [`FbpTopology::is_gtx1080ti_traced`] (`active_subp0 = 0x3e`).
/// - Tesla P40 (`10de:1b38`, GDDR5): [`FbpTopology::is_tesla_p40_traced`] (`active_subp0 = 0x3f`).
///
/// All public SEQ script builders (`build_seq*` for `MclkProfile::Gtx1080Ti`,
/// `build_p40_seq*` for `MclkProfile::TeslaP40`) require a matching [`ValidatedMclkScope`]
/// and return `None` if dispatched with a mismatched board profile.
///
/// Other GP102 boards (such as P102-100 `10de:1b07`, TITAN Xp `10de:1b02`) are excluded
/// by device ID. A failed BAR0 read of any probe word (`boot0`, `pci_id`, `strap`,
/// `fbp_count`, `fuse_subp0`, `fuse_fbpa`, `fuse_fbp`: `0xbad0xxxx` or all ones) returns
/// [`ScopeRefusal::ReadFailed`] so callers treat it as a register-access error and do not
/// cache it.
pub fn gp102_scope(probe: &ScopeProbe) -> Result<FbpTopology, ScopeRefusal> {
    if probe.read_failed() {
        return Err(ScopeRefusal::ReadFailed);
    }
    let chip = (probe.boot0 >> 20) & 0x1ff;
    let strap = (probe.strap & 0x3c) >> 2;
    if chip != 0x132 || strap != 0 || probe.fbp_count != FBP_COUNT as u32 {
        return Err(ScopeRefusal::Identity);
    }
    let topology = FbpTopology::decode(probe).ok_or(ScopeRefusal::UnknownFuseBits)?;
    let expected = profile_for_pci_id(probe.pci_id).ok_or(ScopeRefusal::Device)?;
    if topology.profile() == Some(expected) {
        Ok(topology)
    } else {
        Err(ScopeRefusal::Layout)
    }
}

/// [`gp102_scope`] as `Some(active_subp0)` for the SEQ script builders, `None` when refused.
pub fn gp102_strap0_scope(probe: &ScopeProbe) -> Option<u8> {
    match gp102_scope(probe) {
        Ok(topology) => Some(topology.active_subp0),
        Err(_) => None,
    }
}

/// Scope-validated GP102 MCLK profile and FBP topology, constructible only by passing
/// [`gp102_scope`] (PCI identity, GP102 boot0, strap 0, FBP count 6, readable fuses,
/// and board-matched subpartition layout).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValidatedMclkScope {
    profile: MclkProfile,
    topology: FbpTopology,
}

impl ValidatedMclkScope {
    /// Validates `probe` through [`gp102_scope`] and binds the admitted [`MclkProfile`]
    /// to its [`FbpTopology`].
    pub fn from_probe(probe: &ScopeProbe) -> Result<Self, ScopeRefusal> {
        let topology = gp102_scope(probe)?;
        let profile = topology.profile().ok_or(ScopeRefusal::Layout)?;
        Ok(Self { profile, topology })
    }

    pub const fn profile(&self) -> MclkProfile {
        self.profile
    }

    pub const fn topology(&self) -> FbpTopology {
        self.topology
    }

    /// Returns `Some(self)` only when this validated scope matches `expected`,
    /// centralizing profile admission across all GTX 1080 Ti and Tesla P40 builders.
    pub const fn require_profile(self, expected: MclkProfile) -> Option<Self> {
        if matches!(
            (self.profile, expected),
            (MclkProfile::Gtx1080Ti, MclkProfile::Gtx1080Ti)
                | (MclkProfile::TeslaP40, MclkProfile::TeslaP40)
        ) {
            Some(self)
        } else {
            None
        }
    }
}

/// Latches the fail-closed MCLK state only for a failure that follows a hardware write.
///
/// `touched` is set immediately before the first FBPA/FBIO/SEQ write of an MCLK operation.
/// A failure before that point (scope refusal, register read error, script that does not
/// fit) leaves DRAM exactly as it was, so the core clocks and the logic rail can still be
/// restored; a failure after it leaves DRAM frequency unknown and must refuse them.
pub fn settle_mclk_operation<T>(
    touched: bool,
    mclk_restore_failed: &mut bool,
    result: Result<T, NvStatus>,
) -> Result<T, NvStatus> {
    if touched && result.is_err() {
        *mclk_restore_failed = true;
    }
    result
}

/// Hardware clock, rail, and MCLK state checked to decide whether a PMU transport failure
/// left the operating point intact at boot defaults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DefaultClockState {
    pub transport_failed: bool,
    pub clock_changed: bool,
    pub voltage_changed: bool,
    pub mclk_p0_active: bool,
    pub mclk_restore_failed: bool,
}

/// True only when the PMU transport has failed while core clocks, logic rail, and DRAM
/// all remain intact at their boot defaults.
pub const fn failed_at_default_clocks(state: DefaultClockState) -> bool {
    state.transport_failed
        && !state.clock_changed
        && !state.voltage_changed
        && !state.mclk_p0_active
        && !state.mclk_restore_failed
}

/// The parameter generation a new runtime starts from. The idle tick services
/// `gp10x_mclk_p0` when the generation differs from the one it last saw, so a mode that
/// was configured before the runtime existed (at module load, or by a write before the
/// first open) must start as "not yet seen" or it is never serviced until rewritten.
/// Mode 0 needs no service and starts as seen, which keeps the default path unchanged.
///
/// A non-zero mode is therefore serviced once by every runtime that starts under it.
pub const fn initial_mclk_gen(mode: u32, current_gen: u32) -> u32 {
    if mode == 0 {
        current_gen
    } else {
        current_gen.wrapping_sub(1)
    }
}

/// Generation a new runtime has already consumed, sampled from the live parameter.
///
/// Required order: `read_gen`, then `read_mode`. The sysfs setter stores the mode,
/// `smp_wmb`, then increments the generation, and `read_gen` issues `smp_rmb` after
/// its load. Reading the mode first can pair the old mode with the new generation,
/// so [`initial_mclk_gen`] records that write as already serviced and the idle tick
/// drops it.
pub fn sample_initial_mclk_gen(
    read_gen: impl FnOnce() -> u32,
    read_mode: impl FnOnce() -> u32,
) -> MclkGenState {
    let generation = read_gen();
    let mode = read_mode();
    MclkGenState::new(mode, generation)
}

/// Maximum retries after an initial retryable pre-write error (such as a transient
/// scope-register read failure before any hardware write or latch) when servicing a
/// `gp10x_mclk_p0` generation change. Software policy bound only (not a hardware
/// constant), kept small on the same order as `LIVE_ROLLBACK_RETRIES`.
pub const MCLK_GEN_PREWRITE_RETRIES: u8 = 2;

/// Outcome of servicing one pending `gp10x_mclk_p0` generation change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MclkGenOutcome {
    /// The generation was consumed (success, terminal refusal/latch, or retry bound reached).
    Consumed,
    /// The generation remains pending for retry on the next idle tick.
    RetryPending,
}

/// Result metadata from one `service_mclk_p0` attempt, used by [`MclkGenState::record_attempt`]
/// to decide whether to consume the generation or leave it pending for a bounded retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MclkGenAttempt {
    pub result: Result<(), NvStatus>,
    pub touched: bool,
    pub mclk_restore_failed: bool,
    pub transport_failed: bool,
}

/// Tracks the last consumed `gp10x_mclk_p0` parameter generation and bounded retries for
/// retryable pre-write errors on a pending generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MclkGenState {
    consumed_gen: u32,
    retry_gen: u32,
    retries: u8,
}

impl MclkGenState {
    pub const fn new(initial_mode: u32, current_gen: u32) -> Self {
        let consumed_gen = initial_mclk_gen(initial_mode, current_gen);
        Self {
            consumed_gen,
            retry_gen: consumed_gen,
            retries: 0,
        }
    }

    pub const fn is_pending(&self, observed_gen: u32) -> bool {
        observed_gen != self.consumed_gen
    }

    /// Consumes `observed_gen` on success, terminal refusal/latch/write, or once
    /// `MCLK_GEN_PREWRITE_RETRIES` retries for that generation are exhausted; otherwise
    /// keeps `observed_gen` pending so the next idle tick retries it.
    pub fn record_attempt(&mut self, observed_gen: u32, attempt: MclkGenAttempt) -> MclkGenOutcome {
        if !self.is_pending(observed_gen) {
            self.retry_gen = observed_gen;
            self.retries = 0;
            return MclkGenOutcome::Consumed;
        }
        if observed_gen != self.retry_gen {
            self.retry_gen = observed_gen;
            self.retries = 0;
        }
        let retryable = match attempt.result {
            Ok(()) => false,
            Err(status) => {
                !attempt.touched
                    && !attempt.mclk_restore_failed
                    && !attempt.transport_failed
                    && status != NvStatus::NOT_SUPPORTED
                    && status != NvStatus::INVALID_ARGUMENT
                    && status != NvStatus(0x40)
            }
        };
        if retryable && self.retries < MCLK_GEN_PREWRITE_RETRIES {
            self.retries += 1;
            MclkGenOutcome::RetryPending
        } else {
            self.consumed_gen = observed_gen;
            self.retry_gen = observed_gen;
            self.retries = 0;
            MclkGenOutcome::Consumed
        }
    }
}

/// Scope answer for one probe, before the PMU path caches it.
///
/// `Ok(Some(active_subp0))` is the traced GTX 1080 Ti layout. `Ok(None)` is a
/// readable layout outside that scope (the caller caches it as unsupported).
/// `Err(NvStatus(0xffff))` is a failed BAR0 read of any of the seven probe words
/// (the PMU path's `IO_ERROR`): not a layout, and not cached, so the next
/// request reads the registers again.
/// Typed scope probe returning `Ok(Some((profile, active_subp0)))` when `probe` matches
/// an admitted GP102 profile, `Ok(None)` when refused, or `Err(IO_ERROR)` on BAR0 read failure.
pub fn mclk_probe_profile(probe: &ScopeProbe) -> Result<Option<(MclkProfile, u8)>, NvStatus> {
    match gp102_scope(probe) {
        Ok(topology) => Ok(topology
            .profile()
            .map(|profile| (profile, topology.active_subp0))),
        // Same status the PMU path returns as `IO_ERROR` (`NvStatus(0xffff)`).
        Err(ScopeRefusal::ReadFailed) => Err(NvStatus(0xffff)),
        Err(_) => Ok(None),
    }
}

/// Like [`mclk_probe_profile`], returning only the validated `active_subp0` mask (`0x3e`
/// for GTX 1080 Ti, `0x3f` for Tesla P40).
pub fn mclk_probe_scope(probe: &ScopeProbe) -> Result<Option<u8>, NvStatus> {
    Ok(mclk_probe_profile(probe)?.map(|(_, active_subp0)| active_subp0))
}

/// Turns the scope check into "switch MCLK with this `active_subp0`" or "leave MCLK alone".
///
/// `NOT_SUPPORTED` is the scope guard refusing the board: it is not a failure of the boost.
/// Any other error is a register access failure and is returned as such.
pub fn mclk_scope_decision(scope: Result<u8, NvStatus>) -> Result<Option<u8>, NvStatus> {
    match scope {
        Ok(active_subp0) => Ok(Some(active_subp0)),
        Err(status) if status == NvStatus::NOT_SUPPORTED => Ok(None),
        Err(status) => Err(status),
    }
}

/// Restores core clocks before lowering the logic voltage rail.
///
/// If restoring core clocks fails, leaves `*clock_changed` set and does not lower voltage.
pub fn restore_clock_and_voltage<C, F, V>(
    ctx: &mut C,
    clock_changed: &mut bool,
    voltage_changed: &mut bool,
    restore_clocks: F,
    restore_voltage: V,
) -> Result<(), NvStatus>
where
    F: FnOnce(&mut C) -> Result<(), NvStatus>,
    V: FnOnce(&mut C) -> Result<(), NvStatus>,
{
    if *clock_changed {
        restore_clocks(ctx)?;
        *clock_changed = false;
    }
    if *voltage_changed {
        restore_voltage(ctx)?;
        *voltage_changed = false;
    }
    Ok(())
}

pub struct RestoreFlags<'a> {
    pub mclk_restore_failed: &'a mut bool,
    pub mclk_p0_active: &'a mut bool,
    pub clock_changed: &'a mut bool,
    pub voltage_changed: &'a mut bool,
    pub raised: &'a mut bool,
}

/// Fail-closed restore ordering for GP102 MCLK, core FLL clocks, and logic-rail voltage.
///
/// If a prior MCLK transition failed, returns `INVALID_STATE` without touching hardware.
/// If DRAM is at P0 and the PMU transport is already poisoned, the SEQ scripts cannot run:
/// latches `mclk_restore_failed` and returns `INVALID_STATE` likewise. With DRAM at P8 a
/// poisoned transport is not an MCLK matter and the core clock and voltage restore is
/// attempted exactly as without this module.
/// Otherwise restores MCLK first; if MCLK restore fails, latches `mclk_restore_failed`
/// and refuses to lower core clocks or logic voltage while DRAM frequency is unknown.
#[allow(clippy::too_many_arguments)]
pub fn restore_mclk_clock_and_voltage<Ctx, RestoreMclk, SampleP8, RestoreClock, RestoreVoltage>(
    ctx: &mut Ctx,
    scope: Option<ValidatedMclkScope>,
    transport_failed: bool,
    flags: RestoreFlags<'_>,
    restore_mclk: RestoreMclk,
    sample_p8: SampleP8,
    restore_clock: RestoreClock,
    restore_voltage: RestoreVoltage,
) -> Result<(), NvStatus>
where
    RestoreMclk: FnOnce(&mut Ctx) -> Result<(), NvStatus>,
    SampleP8: FnOnce(&mut Ctx) -> Option<P8RecoverySample>,
    RestoreClock: FnOnce(&mut Ctx) -> Result<(), NvStatus>,
    RestoreVoltage: FnOnce(&mut Ctx) -> Result<(), NvStatus>,
{
    if *flags.mclk_restore_failed {
        return Err(NvStatus(0x40));
    }
    if transport_failed && *flags.mclk_p0_active {
        *flags.mclk_restore_failed = true;
        return Err(NvStatus(0x40));
    }
    if !*flags.mclk_p0_active && !*flags.voltage_changed && !*flags.clock_changed {
        return Ok(());
    }
    *flags.raised = false;
    if *flags.mclk_p0_active {
        let Some(scope) = scope else {
            *flags.mclk_restore_failed = true;
            return Err(NvStatus(0x40));
        };
        if let Err(err) = restore_mclk(ctx) {
            *flags.mclk_restore_failed = true;
            return Err(err);
        }
        if !sample_p8(ctx).is_some_and(|sample| sample.is_complete(scope)) {
            *flags.mclk_restore_failed = true;
            return Err(NvStatus(0x40));
        }
        *flags.mclk_p0_active = false;
    }
    if *flags.voltage_changed || *flags.clock_changed {
        restore_clock_and_voltage(
            ctx,
            flags.clock_changed,
            flags.voltage_changed,
            restore_clock,
            restore_voltage,
        )
    } else {
        Ok(())
    }
}

/// Traced P8 REFMPLL coefficient and SDM words (`0x132024=0x0004_3b01`,
/// `0x132034=0x0667_1000`, 405,000 kHz exact) observed identically on both
/// GTX 1080 Ti and Tesla P40 stock traces.
pub const REFMPLL_COEFF_P8: u32 = 0x0004_3b01;
pub const REFMPLL_SDM_P8: u32 = 0x0667_1000;

/// True only when the clock registers positively read back as the traced P8 REFMPLL
/// bundle (`0x0004_3b01`, `0x0667_1000` -> 405 MHz) with REFMPLL enabled and locked:
/// the one state in which the boot-point logic voltage is known to be enough, because
/// it is the state the board booted in.
///
/// A failed BAR0 read (`0xbadf....` or all ones) in any word, a corrupted low-half SDM
/// (`0x0667_ffff`), the DRAMPLL or a transitional mux value, an undecodable coefficient,
/// or P5 (810 MHz) all answer false.
pub fn mclk_reads_p8(
    mux_f0: u32,
    ref_cfg: u32,
    ref_coeff: u32,
    ref_sdm: u32,
    pll_status: u32,
) -> bool {
    if [mux_f0, ref_cfg, ref_coeff, ref_sdm, pll_status]
        .iter()
        .any(|&value| super::gr_golden::is_pri_error(value))
    {
        return false;
    }
    mux_f0 & 3 == 1
        && (ref_cfg & PLL_CFG_ENABLE) != 0
        && (pll_status & PLL_STATUS_REFMPLL_LOCK) != 0
        && (ref_coeff, ref_sdm) == (REFMPLL_COEFF_P8, REFMPLL_SDM_P8)
}

/// BAR0 GPIO output register controlling FBVDDQ on GP102 (`0x0000_6000` at P0,
/// `0x0000_3000` at P8 in both GTX 1080 Ti and Tesla P40 stock traces).
pub const FBVDDQ_GPIO_REG: u32 = 0x0000_d638;
/// Value written to [`FBVDDQ_GPIO_REG`] to lower FBVDDQ for P8.
pub const FBVDDQ_GPIO_P8: u32 = 0x0000_3000;
/// Value written to [`FBVDDQ_GPIO_REG`] to raise FBVDDQ for P0.
pub const FBVDDQ_GPIO_P0: u32 = 0x0000_6000;

/// Broadcast FBPA control word (`0x009a_0200`) written after `fb_stop(false)` at the end of
/// P8 recovery (`gtx_finish_p8_training` / `p40_finish_p8_training`) and at P0 steady state.
pub const FBPA_0200_REG: u32 = 0x009a_0200;
/// Per-FBP unicast FBPA subpartition-1 training control base (`0x0090_0914 + fbp * FBP_STRIDE`):
/// `0x250c_0000` at clean P0 steady state after `SEQ2` (written unicast by GTX 1080 Ti `SEQ2` and
/// via broadcast `0x009a_0914` by Tesla P40 `SEQ2`), cleared to `0x240c_0000` on entry to `SEQ3`.
pub const FBPA_0914_BASE: u32 = 0x0090_0914;
pub const FBPA_0914_P0_STEADY: u32 = 0x250c_0000;
/// Final `0x009a_0200` value written after `poll_training_status` and `fb_stop(false)` on P8 completion.
pub const GTX1080TI_FBPA_0200_P8_COMPLETE: u32 = 0x028f_9802;
pub const P40_FBPA_0200_P8_COMPLETE: u32 = 0x02cf_9800;
/// Steady-state `0x009a_0200` value left at P0 after `SEQ2` completes.
pub const GTX1080TI_FBPA_0200_P0_STEADY: u32 = 0x0287_1003;
pub const P40_FBPA_0200_P0_STEADY: u32 = 0x3acf_1000;
/// Final GTX 1080 Ti `SEQ2` register written after `fb_stop(false)` (`0x1551_1554`).
pub const GTX1080TI_P0_TAIL_REG: u32 = 0x0017_e298;
pub const GTX1080TI_P0_TAIL_COMPLETE: u32 = 0x1551_1554;

/// True only when memory has positively completed P8 recovery for a validated [`FbpTopology`]:
/// 1. `topology.profile()` matches a traced GP102 profile (unvalidated subpartition masks are rejected);
/// 2. [`mclk_reads_p8`] confirms REFMPLL is enabled, locked, mux-selected, and at 405 MHz;
/// 3. [`FBVDDQ_GPIO_REG`] (`0x0000_d638`) reads back [`FBVDDQ_GPIO_P8`] (`0x0000_3000`);
/// 4. [`FBPA_0200_REG`] (`0x009a_0200`) reads back the profile's post-`fb_stop(false)` completion
///    word (`0x02cf_9800` for Tesla P40, `0x028f_9802` for GTX 1080 Ti), which is written ONLY
///    after final training passes and framebuffer stop is released (rejecting scripts halted
///    after FBVDDQ with stale zero training status); and
/// 5. every FBP's training status register (`0x0090_0974 + fbp * 0x4000`) passes
///    [`training_passed`] for `topology.active_subp0`.
fn all_fbp_training_passed(active_subp0: u8, training_status: [u32; FBP_COUNT]) -> bool {
    for (fbp, &st) in training_status.iter().enumerate() {
        let mask = training_status_mask(active_subp0, fbp);
        if training_passed(st, mask) != Ok(true) {
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub fn mclk_p8_recovery_complete(
    scope: ValidatedMclkScope,
    seq_rpc_reply: &[u8],
    seq_rpc_transport_completed: bool,
    fb_running: bool,
    mux_f0: u32,
    ref_cfg: u32,
    ref_coeff: u32,
    ref_sdm: u32,
    pll_status: u32,
    fbvddq_gpio: u32,
    fbpa_0200: u32,
    training_status: [u32; FBP_COUNT],
) -> bool {
    if !seq_rpc_reply_ok(seq_rpc_reply, seq_rpc_transport_completed) || !fb_running {
        return false;
    }
    if !mclk_reads_p8(mux_f0, ref_cfg, ref_coeff, ref_sdm, pll_status) {
        return false;
    }
    let expected_0200 = match scope.profile() {
        MclkProfile::Gtx1080Ti => GTX1080TI_FBPA_0200_P8_COMPLETE,
        MclkProfile::TeslaP40 => P40_FBPA_0200_P8_COMPLETE,
    };
    checked_sample(fbvddq_gpio).ok() == Some(FBVDDQ_GPIO_P8)
        && checked_sample(fbpa_0200).ok() == Some(expected_0200)
        && all_fbp_training_passed(scope.topology().active_subp0, training_status)
}

/// True only when hardware is in the clean P0 steady state that `SEQ3` expects at entry:
/// scope-validated [`ValidatedMclkScope`], complete PMU SEQ reply passing [`seq_rpc_reply_ok`]
/// (which retains any `POLL_CONTINUE` timeout from pass 1 or pass 2 in `reply[3]`, `reply[0x10]`,
/// and `reply[0x14..0x18]` even when pass 2 overwrites `0x900974`), `fb_running == true`,
/// verified profile P0 PLL bundle ([`mclk_reads_p0_for`]), [`FBVDDQ_GPIO_REG`] at [`FBVDDQ_GPIO_P0`],
/// clean per-FBP training status across all active subpartitions, steady-state [`FBPA_0200_REG`],
/// steady-state per-FBP unicast `0x910` (all active subp0 FBPs) and [`FBPA_0914_BASE`] (`0x250c_0000`
/// on all 6 FBPs), and (on GTX 1080 Ti) post-`fb_stop(false)` tail
/// [`GTX1080TI_P0_TAIL_REG`] == [`GTX1080TI_P0_TAIL_COMPLETE`].
///
/// Rejects a partially executed `SEQ2`/`SEQ3` that left FBVDDQ, training status, SEQ reply
/// timeout fields, or active `0x910`/`0x914` FBPA control words dirty, preventing
/// [`teardown_last_resort`] from replaying `SEQ3` from a corrupted mid-script state.
#[allow(clippy::too_many_arguments)]
pub fn mclk_p0_entry_ready(
    scope: ValidatedMclkScope,
    seq_rpc_reply: &[u8],
    seq_rpc_transport_completed: bool,
    fb_running: bool,
    mux_f0: u32,
    ref_cfg: u32,
    ref_coeff: u32,
    ref_sdm: u32,
    dram_cfg: u32,
    dram_coeff: u32,
    pll_status: u32,
    fbvddq_gpio: u32,
    fbpa_0200: u32,
    fbpa_0910: [u32; FBP_COUNT],
    fbpa_0914: [u32; FBP_COUNT],
    training_status: [u32; FBP_COUNT],
    gtx_p0_tail: Option<u32>,
) -> bool {
    if !seq_rpc_reply_ok(seq_rpc_reply, seq_rpc_transport_completed) || !fb_running {
        return false;
    }
    let profile = scope.profile();
    if !mclk_reads_p0_for(
        profile, mux_f0, ref_cfg, ref_coeff, ref_sdm, dram_cfg, dram_coeff, pll_status,
    ) {
        return false;
    }
    let (expected_0200, tail_ok) = match profile {
        MclkProfile::Gtx1080Ti => (
            GTX1080TI_FBPA_0200_P0_STEADY,
            gtx_p0_tail.and_then(|v| checked_sample(v).ok()) == Some(GTX1080TI_P0_TAIL_COMPLETE),
        ),
        // P40 SEQ2 runs both GDDR5 training passes inside one atomic PMU SEQ script;
        // seq_rpc_reply_ok() above validates the PMU's retained POLL_CONTINUE timeout
        // fields across pass 1 and pass 2 without requiring a host read mid-script.
        MclkProfile::TeslaP40 => (P40_FBPA_0200_P0_STEADY, true),
    };
    let active_subp0 = scope.topology().active_subp0;
    let subp0_ok = fbpa_0910.into_iter().enumerate().all(|(fbp, v)| {
        !has_subp0(active_subp0, fbp) || checked_sample(v).ok() == Some(FBPA_0914_P0_STEADY)
    });
    tail_ok
        && subp0_ok
        && checked_sample(fbvddq_gpio).ok() == Some(FBVDDQ_GPIO_P0)
        && checked_sample(fbpa_0200).ok() == Some(expected_0200)
        && fbpa_0914
            .into_iter()
            .all(|v| checked_sample(v).ok() == Some(FBPA_0914_P0_STEADY))
        && all_fbp_training_passed(active_subp0, training_status)
}

/// Live BAR0 register snapshot sampled after an MCLK P8 recovery attempt so
/// [`restore_mclk_clock_and_voltage`] and [`teardown_last_resort`] evaluate
/// [`mclk_p8_recovery_complete`] directly against fresh hardware readback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct P8RecoverySample {
    /// Complete 32-byte PMU SEQ RPC reply validated via [`seq_rpc_reply_ok`].
    pub seq_rpc_reply: [u8; 0x20],
    /// `true` only when the PMU FBQ transport confirmed delivery of `seq_rpc_reply`.
    pub seq_rpc_transport_completed: bool,
    pub fb_running: bool,
    pub mux_f0: u32,
    pub ref_cfg: u32,
    pub ref_coeff: u32,
    pub ref_sdm: u32,
    pub pll_status: u32,
    pub fbvddq_gpio: u32,
    pub fbpa_0200: u32,
    pub training_status: [u32; FBP_COUNT],
}

impl P8RecoverySample {
    pub fn is_complete(self, scope: ValidatedMclkScope) -> bool {
        mclk_p8_recovery_complete(
            scope,
            &self.seq_rpc_reply,
            self.seq_rpc_transport_completed,
            self.fb_running,
            self.mux_f0,
            self.ref_cfg,
            self.ref_coeff,
            self.ref_sdm,
            self.pll_status,
            self.fbvddq_gpio,
            self.fbpa_0200,
            self.training_status,
        )
    }
}

/// Live BAR0 register snapshot sampled before last-resort teardown replay so
/// [`teardown_last_resort`] evaluates [`mclk_p0_entry_ready`] directly against
/// fresh hardware readback for the validated board scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct P0EntrySample {
    /// Complete 32-byte PMU SEQ RPC reply validated via [`seq_rpc_reply_ok`],
    /// including any `POLL_CONTINUE` timeout retained across multi-pass scripts.
    pub seq_rpc_reply: [u8; 0x20],
    /// `true` only when the PMU FBQ transport confirmed delivery of `seq_rpc_reply`.
    pub seq_rpc_transport_completed: bool,
    pub fb_running: bool,
    pub mux_f0: u32,
    pub ref_cfg: u32,
    pub ref_coeff: u32,
    pub ref_sdm: u32,
    pub dram_cfg: u32,
    pub dram_coeff: u32,
    pub pll_status: u32,
    pub fbvddq_gpio: u32,
    pub fbpa_0200: u32,
    /// Per-FBP unicast subpartition-0 training control (`0x900910 + fbp*0x4000`);
    /// checked for every FBP with an active subpartition 0 in `scope.topology().active_subp0`.
    pub fbpa_0910: [u32; FBP_COUNT],
    pub fbpa_0914: [u32; FBP_COUNT],
    pub training_status: [u32; FBP_COUNT],
    pub gtx_p0_tail: Option<u32>,
}

impl P0EntrySample {
    pub fn is_ready(self, scope: ValidatedMclkScope) -> bool {
        mclk_p0_entry_ready(
            scope,
            &self.seq_rpc_reply,
            self.seq_rpc_transport_completed,
            self.fb_running,
            self.mux_f0,
            self.ref_cfg,
            self.ref_coeff,
            self.ref_sdm,
            self.dram_cfg,
            self.dram_coeff,
            self.pll_status,
            self.fbvddq_gpio,
            self.fbpa_0200,
            self.fbpa_0910,
            self.fbpa_0914,
            self.training_status,
            self.gtx_p0_tail,
        )
    }
}

/// P0 memory clock: DRAMPLL at 5508 MHz, the state SEQ2 leaves and SEQ3 was traced from.
///
/// Evidence class: original-driver mmiotrace observation (P0 bundle `0x132024=0x00053201`,
/// `0x132034=0x0e5f1000`, `0x132004=0x00011401`), decoded with `mclk_khz`.
pub const MCLK_P0_KHZ: u32 = 5_508_000;

/// True only when the clock registers positively read back as "DRAM on DRAMPLL at P0"
/// (within 1 %): the one state the P0 -> P5 script (SEQ3) was observed to start from.
///
/// A failed BAR0 read, REFMPLL (P8 or P5), a transitional mux value and an undecodable
/// coefficient all answer false.
/// Maps a verified GP102 PCI ID word (`device << 16 | vendor`) to its [`MclkProfile`],
/// returning `None` for any unsupported board or failed PCI mirror read (`0xffff_ffff` /
/// `0xbadf....`).
pub const fn profile_for_pci_id(pci_id: u32) -> Option<MclkProfile> {
    match pci_id {
        PCI_ID_GTX_1080_TI => Some(MclkProfile::Gtx1080Ti),
        PCI_ID_TESLA_P40 => Some(MclkProfile::TeslaP40),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn mclk_reads_p0_for(
    profile: MclkProfile,
    mux_f0: u32,
    ref_cfg: u32,
    ref_coeff: u32,
    ref_sdm: u32,
    dram_cfg: u32,
    dram_coeff: u32,
    pll_status: u32,
) -> bool {
    if [
        mux_f0, ref_cfg, ref_coeff, ref_sdm, dram_cfg, dram_coeff, pll_status,
    ]
    .iter()
    .any(|&value| super::gr_golden::is_pri_error(value))
    {
        return false;
    }
    let expected = match profile {
        MclkProfile::Gtx1080Ti => (0x0005_3201, 0x0e5f_1000, DRAMPLL_COEFF_P0),
        MclkProfile::TeslaP40 => (0x0005_3301, 0xf969_0000, P40_DRAMPLL_COEFF_P0),
    };
    const BOTH_LOCKED: u32 = PLL_STATUS_REFMPLL_LOCK | PLL_STATUS_DRAMPLL_LOCK;
    mux_f0 & 3 == 2
        && (ref_cfg & PLL_CFG_ENABLE) != 0
        && (dram_cfg & PLL_CFG_ENABLE) != 0
        && (pll_status & BOTH_LOCKED) == BOTH_LOCKED
        && (ref_coeff, ref_sdm, dram_coeff) == expected
}

#[allow(clippy::too_many_arguments)]
pub fn mclk_reads_p0(
    mux_f0: u32,
    ref_cfg: u32,
    ref_coeff: u32,
    ref_sdm: u32,
    dram_cfg: u32,
    dram_coeff: u32,
    pll_status: u32,
) -> bool {
    mclk_reads_p0_for(
        MclkProfile::Gtx1080Ti,
        mux_f0,
        ref_cfg,
        ref_coeff,
        ref_sdm,
        dram_cfg,
        dram_coeff,
        pll_status,
    )
}

/// How the teardown last resort for a latched MCLK failure ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TeardownOutcome {
    /// DRAM read back at P8 and the core clocks and the logic rail are at the boot point.
    Restored,
    /// The PMU transport is poisoned: neither a SEQ script nor the clock and voltage
    /// requests can run. Nothing was attempted.
    TransportPoisoned,
    /// The P0 -> P8 scripts failed again. The rail was left raised.
    MclkRestoreFailed(NvStatus),
    /// The memory clock did not read back at P8. The rail was left raised.
    MclkNotAtP8,
    /// DRAM is at P8 but the core clock or the voltage restore failed. After a failed clock
    /// restore the rail was left raised.
    CoreRestoreFailed(NvStatus),
}

impl TeardownOutcome {
    /// Value of the teardown note: outcome in bits 31:28, status in the low bits.
    pub const fn note(self) -> u32 {
        match self {
            Self::Restored => 0,
            Self::TransportPoisoned => 0x1000_0000,
            Self::MclkRestoreFailed(status) => 0x2000_0000 | (status.0 & 0x0fff_ffff),
            Self::MclkNotAtP8 => 0x3000_0000,
            Self::CoreRestoreFailed(status) => 0x4000_0000 | (status.0 & 0x0fff_ffff),
        }
    }
}

pub struct TeardownFlags<'a> {
    pub transport_failed: bool,
    /// The bookkeeping says DRAM was left at P0 by a failure that predates this teardown.
    /// The registers have the last word: see `teardown_last_resort` step 1.
    pub retry_mclk: bool,
    pub clock_changed: &'a mut bool,
    pub voltage_changed: &'a mut bool,
}

/// Last resort at teardown once `mclk_restore_failed` is latched, so the next owner of
/// the GPU does not inherit a raised rail when that can be shown to be avoidable.
///
/// Order, with every step conditional on the one before:
/// 1. `retry_mclk` (DRAM was left at P0 by an earlier failure) and hardware positively
///    reads back in clean P0 script-entry state via [`mclk_p0_entry_ready`] (validated
///    topology, profile P0 PLL bundle, and steady-state `0x9a0200`/`0x9a0914` proving no
///    prior `SEQ3` entered training mode): run the profile's P0 -> P8 scripts once more.
///    A failure stops here. Without a positive clean P0 entry reading no script runs and
///    step 2 decides.
/// 2. Verify completed P8 memory recovery via [`mclk_p8_recovery_complete`] (405 MHz REFMPLL
///    plus lowered FBVDDQ and passing per-FBP training status). Anything else stops here.
/// 3. Only then lower the core clocks and the logic rail to the boot point, clocks first
///    (`restore_clock_and_voltage`); a failed clock restore stops
///    here.
///
/// The rail is therefore never lowered while the memory clock may be above P8 or the core
/// clocks may be above the boot point.
#[allow(clippy::too_many_arguments)]
pub fn teardown_last_resort<Ctx, SampleP0, RestoreMclk, SampleP8, RestoreClock, RestoreVoltage>(
    ctx: &mut Ctx,
    scope: ValidatedMclkScope,
    flags: TeardownFlags<'_>,
    sample_p0: SampleP0,
    restore_mclk: RestoreMclk,
    sample_p8: SampleP8,
    restore_clock: RestoreClock,
    restore_voltage: RestoreVoltage,
) -> TeardownOutcome
where
    SampleP0: FnOnce(&mut Ctx) -> Option<P0EntrySample>,
    RestoreMclk: FnOnce(&mut Ctx) -> Result<(), NvStatus>,
    SampleP8: FnOnce(&mut Ctx) -> Option<P8RecoverySample>,
    RestoreClock: FnOnce(&mut Ctx) -> Result<(), NvStatus>,
    RestoreVoltage: FnOnce(&mut Ctx) -> Result<(), NvStatus>,
{
    if flags.transport_failed {
        return TeardownOutcome::TransportPoisoned;
    }
    if flags.retry_mclk && sample_p0(ctx).is_some_and(|sample| sample.is_ready(scope)) {
        if let Err(status) = restore_mclk(ctx) {
            return TeardownOutcome::MclkRestoreFailed(status);
        }
    }
    if !sample_p8(ctx).is_some_and(|sample| sample.is_complete(scope)) {
        return TeardownOutcome::MclkNotAtP8;
    }
    match restore_clock_and_voltage(
        ctx,
        flags.clock_changed,
        flags.voltage_changed,
        restore_clock,
        restore_voltage,
    ) {
        Ok(()) => TeardownOutcome::Restored,
        Err(status) => TeardownOutcome::CoreRestoreFailed(status),
    }
}

/// How `Session::stop` should shut down the PMU after the GP102 runtime-clock teardown tail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TeardownStop {
    /// VFE was deactivated over the healthy transport; `Session::stop` may detach cleanly.
    Detach,
    /// The transport failed or could not retire a reply, and hardware readback confirmed
    /// saved clocks, VID, and safe P8 MCLK; `Session::stop` must reset the Falcon.
    ResetOnStop,
}

/// Transport liveness observed around the GP102 teardown tail.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransportStatus {
    pub failed: bool,
    pub unretired_reply: bool,
}

impl TransportStatus {
    pub const fn unusable(self) -> bool {
        self.failed || self.unretired_reply
    }
}

/// Finishes GP102 runtime-clock teardown after `restore` (or a `Restored` last resort).
///
/// Mirrors the GP107 stop path while requiring safe-MCLK readback alongside saved clocks
/// and VID before choosing a Falcon reset:
/// - If `restored` failed on a healthy transport, returns that error without touching VFE
///   or resetting the Falcon.
/// - If `restored` failed on an unusable transport (failed or unretired reply), skips VFE
///   and verifies saved clocks, VID, and safe P8 MCLK by readback; succeeds with
///   [`TeardownStop::ResetOnStop`] only when readback passes.
/// - If `restored` succeeded and the transport has already failed (e.g. default-clock PMU
///   death where `restore` issued no RPC), skips the poisoned VFE RPC, verifies saved
///   clocks, VID, and safe P8 MCLK by readback, and succeeds with
///   [`TeardownStop::ResetOnStop`] only when readback passes.
/// - Otherwise disables VFE. On success returns [`TeardownStop::Detach`]. On failure with
///   an unusable transport, verifies readback and returns [`TeardownStop::ResetOnStop`]
///   only when readback passes; on failure with a healthy transport, returns that error.
pub fn finish_gp102_teardown<Ctx, TransportState, DisableVfe, VerifyReadback>(
    ctx: &mut Ctx,
    restored: Result<(), NvStatus>,
    mut transport_state: TransportState,
    disable_vfe: DisableVfe,
    verify_readback: VerifyReadback,
) -> Result<TeardownStop, NvStatus>
where
    TransportState: FnMut(&Ctx) -> TransportStatus,
    DisableVfe: FnOnce(&mut Ctx) -> Result<(), NvStatus>,
    VerifyReadback: FnOnce(&mut Ctx) -> Result<(), NvStatus>,
{
    let before = transport_state(ctx);
    if let Err(status) = restored {
        if !before.unusable() {
            return Err(status);
        }
    } else if !before.failed {
        let vfe_result = disable_vfe(ctx);
        if !transport_state(ctx).unusable() {
            return vfe_result.map(|()| TeardownStop::Detach);
        }
    }
    verify_readback(ctx)?;
    Ok(TeardownStop::ResetOnStop)
}

/// Pascal GPU diode temperature register (`NV_THERM_TEMP1_SENSOR_TSENSE(0)`).
pub const GP100_THERM_SENSOR_REG: u32 = super::thermal_power::DieSensor::Indexed.register();

/// VBIOS BIT P+0x50 thermal policy limits (cross-checked against traced THERM class 0x24
/// payload: 0x5400=84 C, 0x5a00=90 C, 0x5b00=91 C).
pub const THERMAL_COOLDOWN_DEFAULT_C: u32 = 84;
pub const THERMAL_STEPDOWN_DEFAULT_C: u32 = 90;
pub const THERMAL_HARD_LATCH_C: u32 = 91;
/// Lowest accepted `gp10x_thermal_trip_c` test override (driver policy, not a VBIOS value).
pub const THERMAL_TRIP_OVERRIDE_MIN_C: u32 = 30;
const THERMAL_COOLDOWN_GAP_C: u32 = THERMAL_STEPDOWN_DEFAULT_C - THERMAL_COOLDOWN_DEFAULT_C;
pub const THERMAL_STEPDOWN_SAMPLES: u32 = 3;
pub const THERMAL_COOLDOWN_SAMPLES: u32 = 30;
pub const THERMAL_SAMPLE_INTERVAL_NS: u64 = 1_000_000_000;

/// Decodes `0x020460` signed integer temperature in degrees C (`None` on PRI/bus fault,
/// cleared validity bits `[30:29]`, or outside `-40.0..=125.0` °C), delegating to the canonical
/// `thermal_power` Pascal TSENSE decoder (`stock divergence SD-3840b`).
pub fn decode_gp100_temp_c(raw: u32) -> Option<i32> {
    super::thermal_power::die_temperature_celsius(
        Some(super::thermal_power::DieSensor::Indexed),
        |_| raw,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThermalAction {
    None,
    StepDownMclkP8,
    HardLatch,
    CooldownCleared,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Driver-side fail-closed MCLK thermal governor (`stock divergence SD-3840b` in
/// `docs/STOCK_DIVERGENCES.md`).
pub struct ThermalGuard {
    over_limit_streak: u32,
    /// Consecutive samples at >= THERMAL_STEPDOWN_DEFAULT_C while P0 is active; never reset by
    /// `trip_override_c` changes so threshold churn cannot suppress the default 90 C protection.
    default_over_limit_streak: u32,
    cooldown_streak: u32,
    p0_denied: bool,
    latched: bool,
    retire: bool,
    /// Effective soft-trip pair the override streaks were counted against.
    stepdown_c: u32,
    cooldown_c: u32,
}

impl Default for ThermalGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl ThermalGuard {
    pub const fn new() -> Self {
        Self::from_persisted_latch(false)
    }

    /// Creates a guard for a new runtime, seeding the hard latch from per-GPU state that
    /// outlives runtime restarts (e.g. suspend/resume). Soft-trip, cooldown, and retirement
    /// state start fresh for the new runtime.
    pub const fn from_persisted_latch(latched: bool) -> Self {
        Self {
            over_limit_streak: 0,
            default_over_limit_streak: 0,
            cooldown_streak: 0,
            p0_denied: latched,
            latched,
            retire: false,
            stepdown_c: THERMAL_STEPDOWN_DEFAULT_C,
            cooldown_c: THERMAL_COOLDOWN_DEFAULT_C,
        }
    }

    /// True once a trip could not be acted on and the runtime has to be stopped; see
    /// [`Self::settle`]. It stays set for the life of the guard.
    pub const fn retirement_requested(&self) -> bool {
        self.retire
    }

    /// One sample for the tick. A latched MCLK failure means the memory clock is unverified,
    /// so the soft trip counts it as possibly at P0 and the guard keeps running while the
    /// latch refuses every transition.
    pub fn sample(
        &mut self,
        temp_c: Option<i32>,
        mclk_p0_active: bool,
        mclk_latched: bool,
        trip_override_c: u32,
    ) -> ThermalAction {
        self.step(temp_c, mclk_p0_active || mclk_latched, trip_override_c)
    }

    /// Records what came of acting on `action`. A step-down or hard-latch restore that failed
    /// (or was refused by a latch or a dead transport) while the operating point is not known
    /// to be the baseline leaves the GPU above the temperature limit with nothing the tick may
    /// still do, so it requests retirement: teardown runs the readback-gated last resort.
    /// Returns whether this call made the request.
    pub fn settle(
        &mut self,
        action: ThermalAction,
        acted: Result<(), NvStatus>,
        at_baseline: bool,
    ) -> bool {
        let tripped = matches!(
            action,
            ThermalAction::StepDownMclkP8 | ThermalAction::HardLatch
        );
        if !tripped || acted.is_ok() || at_baseline || self.retire {
            return false;
        }
        self.retire = true;
        self.p0_denied = true;
        self.cooldown_streak = 0;
        true
    }

    pub const fn is_latched(&self) -> bool {
        self.latched
    }

    pub const fn p0_denied(&self) -> bool {
        self.p0_denied || self.latched || self.retire
    }

    /// Soft-trip and cooldown thresholds. An override outside
    /// `THERMAL_TRIP_OVERRIDE_MIN_C..=THERMAL_STEPDOWN_DEFAULT_C` is ignored: a lower one
    /// puts the cooldown threshold below any temperature the die reaches, so a trip would
    /// never clear, and a higher one would put the soft trip behind the 91 C hard latch.
    pub const fn thresholds(trip_override_c: u32) -> (u32, u32) {
        if trip_override_c < THERMAL_TRIP_OVERRIDE_MIN_C
            || trip_override_c > THERMAL_STEPDOWN_DEFAULT_C
        {
            (THERMAL_STEPDOWN_DEFAULT_C, THERMAL_COOLDOWN_DEFAULT_C)
        } else {
            (trip_override_c, trip_override_c - THERMAL_COOLDOWN_GAP_C)
        }
    }

    /// Evaluates one 1-second thermal sample.
    ///
    /// - `None` (invalid sensor) or `>= 91 C` on 1 sample: hard-latches until reload.
    /// - `>= stepdown_c` for 3 consecutive samples while `mclk_p0_active`: requests P0 -> P8
    ///   step-down and denies P0 until 30 consecutive samples at `<= cooldown_c`.
    ///
    /// The cooldown only lifts the denial. It does not raise the memory clock again: a boost
    /// that is still held stays at P8, and P0 returns with the next boost acquisition. A
    /// re-raise under load is a P8 -> P0 transition the stock trace does not show.
    ///
    /// When the effective `(stepdown_c, cooldown_c)` pair changes, both streaks restart.
    /// The denial and the hard latch do not.
    pub fn step(
        &mut self,
        temp_c: Option<i32>,
        mclk_p0_active: bool,
        trip_override_c: u32,
    ) -> ThermalAction {
        if self.latched && (self.retire || !mclk_p0_active) {
            self.over_limit_streak = 0;
            self.default_over_limit_streak = 0;
            return ThermalAction::None;
        }
        let Some(c) = temp_c.filter(|&c| {
            (super::thermal_power::DIE_TEMP_MIN_C..THERMAL_HARD_LATCH_C as i32).contains(&c)
        }) else {
            self.latched = true;
            self.p0_denied = true;
            self.over_limit_streak = 0;
            self.default_over_limit_streak = 0;
            self.cooldown_streak = 0;
            return ThermalAction::HardLatch;
        };
        let (stepdown_c, cooldown_c) = Self::thresholds(trip_override_c);
        // A streak counted against the previous pair must not finish against this one.
        if self.stepdown_c != stepdown_c || self.cooldown_c != cooldown_c {
            self.over_limit_streak = 0;
            self.cooldown_streak = 0;
            self.stepdown_c = stepdown_c;
            self.cooldown_c = cooldown_c;
        }
        if self.p0_denied && !mclk_p0_active {
            self.over_limit_streak = 0;
            self.default_over_limit_streak = 0;
            if !self.latched && !self.retire && c <= cooldown_c as i32 {
                self.cooldown_streak = self.cooldown_streak.saturating_add(1);
                if self.cooldown_streak >= THERMAL_COOLDOWN_SAMPLES {
                    self.p0_denied = false;
                    self.cooldown_streak = 0;
                    return ThermalAction::CooldownCleared;
                }
            } else {
                self.cooldown_streak = 0;
            }
            return ThermalAction::None;
        }
        if self.retire {
            return ThermalAction::None;
        }
        self.cooldown_streak = 0;
        let update_streak = |streak: &mut u32, over_limit: bool| {
            *streak = if over_limit {
                streak.saturating_add(1)
            } else {
                0
            };
        };
        update_streak(
            &mut self.default_over_limit_streak,
            mclk_p0_active && c >= THERMAL_STEPDOWN_DEFAULT_C as i32,
        );
        update_streak(
            &mut self.over_limit_streak,
            mclk_p0_active && c >= stepdown_c as i32,
        );
        if self.over_limit_streak >= THERMAL_STEPDOWN_SAMPLES
            || self.default_over_limit_streak >= THERMAL_STEPDOWN_SAMPLES
        {
            self.over_limit_streak = 0;
            self.default_over_limit_streak = 0;
            self.cooldown_streak = 0;
            self.p0_denied = true;
            return ThermalAction::StepDownMclkP8;
        }
        ThermalAction::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p40_scope() -> ValidatedMclkScope {
        ValidatedMclkScope::from_probe(&ScopeProbe {
            boot0: 0x1320_00a1,
            pci_id: 0x1b38_10de,
            strap: 0x0000_0000,
            fbp_count: 6,
            fuse_subp0: 0,
            fuse_fbpa: 0,
            fuse_fbp: 0,
        })
        .unwrap()
    }

    fn gtx_scope() -> ValidatedMclkScope {
        ValidatedMclkScope::from_probe(&IN_SCOPE).unwrap()
    }

    fn test_ok_seq_reply() -> [u8; 0x20] {
        let mut reply = [0u8; 0x20];
        reply[1] = PMU_UNIT_SEQ;
        reply
    }

    fn test_p8_sample() -> P8RecoverySample {
        P8RecoverySample {
            seq_rpc_reply: test_ok_seq_reply(),
            seq_rpc_transport_completed: true,
            fb_running: true,
            mux_f0: 1,
            ref_cfg: PLL_CFG_ENABLE,
            ref_coeff: REFMPLL_COEFF_P8,
            ref_sdm: REFMPLL_SDM_P8,
            pll_status: PLL_STATUS_REFMPLL_LOCK,
            fbvddq_gpio: FBVDDQ_GPIO_P8,
            fbpa_0200: GTX1080TI_FBPA_0200_P8_COMPLETE,
            training_status: [0u32; FBP_COUNT],
        }
    }

    fn test_p0_sample() -> P0EntrySample {
        P0EntrySample {
            seq_rpc_reply: test_ok_seq_reply(),
            seq_rpc_transport_completed: true,
            fb_running: true,
            mux_f0: 2,
            ref_cfg: PLL_CFG_ENABLE,
            ref_coeff: 0x0005_3201,
            ref_sdm: 0x0e5f_1000,
            dram_cfg: PLL_CFG_ENABLE,
            dram_coeff: DRAMPLL_COEFF_P0,
            pll_status: PLL_STATUS_REFMPLL_LOCK | PLL_STATUS_DRAMPLL_LOCK,
            fbvddq_gpio: FBVDDQ_GPIO_P0,
            fbpa_0200: GTX1080TI_FBPA_0200_P0_STEADY,
            fbpa_0910: [FBPA_0914_P0_STEADY; FBP_COUNT],
            fbpa_0914: [FBPA_0914_P0_STEADY; FBP_COUNT],
            training_status: [0u32; FBP_COUNT],
            gtx_p0_tail: Some(GTX1080TI_P0_TAIL_COMPLETE),
        }
    }

    fn validate_seq_stream(words: &[u32]) {
        assert!(!words.is_empty());
        assert!(words.len() <= SEQ_MAX_WORDS);
        let mut i = 0;
        let mut saw_exit = false;
        while i < words.len() {
            let hdr = words[i];
            let opc = hdr & 0xff;
            let sz = (hdr >> 16) as usize;
            assert!(sz >= 2, "invalid SEQ instruction size {sz} at {i}");
            assert_ne!(opc, 0x34, "profiler stamp opcode 0x34 forbidden at {i}");
            assert!(i + sz <= words.len(), "truncated SEQ instruction at {i}");
            if opc == 0x16 {
                assert_eq!(i + sz, words.len(), "EXIT must be last instruction");
                saw_exit = true;
            }
            i += sz;
        }
        assert!(saw_exit, "SEQ stream missing EXIT");
    }

    #[test]
    fn live_sample_needs_every_register_read_to_succeed() {
        let p8 = |reg| match reg {
            0x0013_73f0 => Some(1),
            0x0013_2024 => Some(0x0004_3b01),
            0x0013_2034 => Some(0x0667_1000),
            0x0013_2020 => Some(0x2003_0001),
            0x0013_2000 => Some(0x9801_0001),
            0x0013_7390 => Some(0x0002_0002),
            0x0013_2004 => Some(0x0001_1401),
            _ => None,
        };
        assert_eq!(live_mclk_khz(p8), Some(405_000));
        let p5 = |reg| match reg {
            0x0013_73f0 => Some(1),
            0x0013_2020 => Some(PLL_CFG_ENABLE),
            0x0013_2024 => Some(0x0002_3b01),
            0x0013_2034 => Some(0x0667_1000),
            0x0013_2000 => Some(0),
            0x0013_2004 => Some(0x0001_1401),
            0x0013_7390 => Some(PLL_STATUS_REFMPLL_LOCK),
            _ => None,
        };
        assert_eq!(live_mclk_khz(p5), Some(810_000));
        let gtx_p0 = |reg| match reg {
            0x0013_73f0 => Some(2),
            0x0013_2020 => Some(PLL_CFG_ENABLE),
            0x0013_2024 => Some(0x0005_3201),
            0x0013_2034 => Some(0x0e5f_1000),
            0x0013_2000 => Some(PLL_CFG_ENABLE),
            0x0013_2004 => Some(DRAMPLL_COEFF_P0),
            0x0013_7390 => Some(PLL_STATUS_REFMPLL_LOCK | PLL_STATUS_DRAMPLL_LOCK),
            _ => None,
        };
        assert_eq!(live_mclk_khz(gtx_p0), Some(MCLK_P0_KHZ));
        let p40_p0 = |reg| match reg {
            0x0013_73f0 => Some(2),
            0x0013_2020 => Some(PLL_CFG_ENABLE),
            0x0013_2024 => Some(0x0005_3301),
            0x0013_2034 => Some(0xf969_0000),
            0x0013_2000 => Some(PLL_CFG_ENABLE),
            0x0013_2004 => Some(P40_DRAMPLL_COEFF_P0),
            0x0013_7390 => Some(PLL_STATUS_REFMPLL_LOCK | PLL_STATUS_DRAMPLL_LOCK),
            _ => None,
        };
        assert_eq!(live_mclk_khz(p40_p0), Some(3_615_300));
        // A failed read of any one register yields no sample. A failed SDM read used to
        // be taken as 0 and published as 398250 kHz.
        for failed in [
            0x0013_73f0,
            0x0013_2020,
            0x0013_2024,
            0x0013_2034,
            0x0013_2000,
            0x0013_2004,
            0x0013_7390,
        ] {
            assert_eq!(
                live_mclk_khz(|reg| if reg == failed { None } else { p8(reg) }),
                None
            );
            for word in [0xbadf_1100, u32::MAX] {
                assert_eq!(
                    live_mclk_khz(|reg| if reg == failed { Some(word) } else { p8(reg) }),
                    None,
                    "{failed:#x} {word:#x}"
                );
            }
        }
        // Transitional mux value.
        assert_eq!(
            live_mclk_khz(|reg| if reg == 0x0013_73f0 { Some(0) } else { p8(reg) }),
            None
        );
    }

    #[test]
    fn clock_decoders_match_p8_p5_p0_trace_bundles() {
        assert_eq!(
            mclk_khz(1, 0x0004_3b01, 0x0667_1000, 0x0001_1401),
            Some(405_000)
        );
        assert_eq!(
            mclk_khz(1, 0x0002_3b01, 0x0667_1000, 0x0001_1401),
            Some(810_000)
        );
        assert_eq!(
            mclk_khz(2, 0x0005_3201, 0x0e5f_1000, 0x0001_1401),
            Some(5_508_000)
        );
        assert_eq!(mclk_khz(0, 0x0004_3b01, 0x0667_1000, 0x0001_1401), None);
        assert_eq!(refmpll_khz(0, 0), None);
        // M 2, N 53, P 1 without a fraction (0x1000 + 0xf000 is 0 in 16 bits): 53 / 2 of the reference.
        for (reference, khz) in [(27_000, 715_500), (25_000, 662_500), (100_000, 2_650_000)] {
            assert_eq!(refpll_khz(reference, 0x0001_3502, 0xf000), Some(khz));
        }
        assert_eq!(drampll_khz(275_400, 0), None);
    }

    #[test]
    fn rmw_helpers_preserve_unmodified_bits() {
        assert_eq!(fbpa_050_rmw(0xff00_44f9, true), 0xff00_50f9);
        assert_eq!(fbpa_050_rmw(0xff00_50fd, false), 0xff00_44fd);
        assert_eq!(pad_cal_rmw(0x5555_d4eb, 0x3333), 0x3333_d4eb);
        assert_eq!(pad_cal_rmw(0x3333_e3e3, 0x5555), 0x5555_e3e3);
    }

    #[test]
    fn mclk_counter_cfg_mismatch_notes_a_mock_readback_that_differs() {
        // Stand-in for the `0x132128` programming the diagnostic saved, and the
        // word a later read of that register returns. Both images are values the
        // counter sequence already writes.
        struct MockCfg {
            saved: u32,
            readback: u32,
        }
        let restored = MockCfg {
            saved: 0x0100_0000,
            readback: 0x0100_0000,
        };
        assert_eq!(
            mclk_counter_cfg_mismatch(restored.saved, restored.readback),
            None
        );
        // The armed measurement word is still present: the restore did not stick.
        // One flipped bit is also a mismatch; the compare is the whole word.
        let drifted = MockCfg {
            saved: 0x0100_0000,
            readback: 0x3011_6978,
        };
        assert_eq!(
            mclk_counter_cfg_mismatch(drifted.saved, drifted.readback),
            Some(drifted.readback)
        );
        assert_eq!(
            mclk_counter_cfg_mismatch(drifted.saved, drifted.saved | 1),
            Some(drifted.saved | 1)
        );
    }

    #[test]
    fn pattern_ram_writes_match_first_and_last_trace_entries() {
        let w0 = pattern_ram_writes(0).unwrap();
        assert_eq!(
            w0,
            [
                (0x009a_0968, 0x0000_0000),
                (0x009a_0920, 0x0000_000f),
                (0x009a_0918, 0xffff_ffff),
                (0x009a_0920, 0x0000_010f),
                (0x009a_0918, 0xffff_ffff),
                (0x009a_096c, 0x0000_0000),
                (0x009a_0924, 0x0000_000f),
                (0x009a_091c, 0xffff_ffff),
                (0x009a_0924, 0x0000_010f),
                (0x009a_091c, 0xffff_ffff),
            ]
        );
        let w95 = pattern_ram_writes(95).unwrap();
        assert_eq!(pattern_ram_writes(PATTERN_ENTRIES), None);
        assert_eq!(pattern_ram_writes(usize::MAX), None);
        assert_eq!(w95[0], (0x009a_0968, 0x0000_5f00));
        assert_eq!(w95[1], (0x009a_0920, 0x0000_0005));
        assert_eq!(w95[2], (0x009a_0918, 0x5555_5555));
        assert_eq!(w95[8], (0x009a_0924, 0x0000_0105));
        assert_eq!(w95[9], (0x009a_091c, 0x5555_5555));

        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut total_writes = 0usize;
        for index in 0..PATTERN_ENTRIES {
            for (reg, val) in pattern_ram_writes(index).unwrap() {
                total_writes += 1;
                for b in reg.to_le_bytes().into_iter().chain(val.to_le_bytes()) {
                    h ^= u64::from(b);
                    h = h.wrapping_mul(0x0100_0000_01b3);
                }
            }
        }
        assert_eq!(total_writes, 960);
        assert_eq!(h, 0x6a36_fccb_a6a2_0ac5);
    }

    #[test]
    fn seq_scripts_valid_and_exact_sizes_for_11_subpartitions() {
        let mut buf = [0u32; SEQ_MAX_WORDS];

        let n_exit = build_probe_exit(&mut buf).unwrap();
        validate_seq_stream(&buf[..n_exit]);
        assert_eq!(n_exit, 2);

        let n_fb = build_probe_fb_stop(&mut buf).unwrap();
        validate_seq_stream(&buf[..n_fb]);
        assert_eq!(n_fb, 10);

        let n1 = build_seq1_init_p8(gtx_scope(), &mut buf).unwrap();
        validate_seq_stream(&buf[..n1]);
        assert_eq!(n1, 209 - 17);

        let n2 = build_seq2_p8_to_p0(
            gtx_scope(),
            PAD_CAL_CFG_STOCK,
            0x5555_d4eb,
            0x5555_e4e4,
            DRAMPLL_COEFF_P0,
            MRS14_STOCK,
            &mut buf,
        )
        .unwrap();
        validate_seq_stream(&buf[..n2]);
        assert_eq!(n2, 362 - 17);
        assert!(buf[..n2]
            .windows(2)
            .any(|w| w == [0x0013_2024, 0x0005_3201]));
        assert!(buf[..n2]
            .windows(2)
            .any(|w| w == [0x0000_d638, 0x0000_6000]));
        assert!(buf[..n2]
            .windows(2)
            .any(|w| w == [0x0013_2000, 0x9801_0001]));
        assert!(buf[..n2]
            .windows(2)
            .any(|w| w == [0x009a_0b18, 0x3333_e4e4]));
        assert!(buf[..n2]
            .windows(2)
            .any(|w| w == [0x0017_e298, 0x1551_1554]));
        for fbp in 0..FBP_COUNT {
            let reg = FBPA_0914_BASE + (fbp as u32) * FBP_STRIDE;
            assert!(
                buf[..n2]
                    .windows(2)
                    .any(|w| w == [reg, FBPA_0914_P0_STEADY]),
                "GTX SEQ2 must program unicast FBPA_0914 {reg:#x} to P0 steady state"
            );
        }

        let n3 = build_seq3_p0_to_p5(gtx_scope(), 0x3333_d4ea, 0x3333_e3e3, &mut buf).unwrap();
        validate_seq_stream(&buf[..n3]);
        assert_eq!(n3, 362 - 17);
        assert!(buf[..n3]
            .windows(2)
            .any(|w| w == [0x0013_2024, 0x0002_3b01]));
        assert!(buf[..n3]
            .windows(2)
            .any(|w| w == [0x0000_d638, 0x0000_3000]));
        assert!(buf[..n3]
            .windows(2)
            .any(|w| w == [0x009a_0b18, 0x5555_e3e3]));
        assert!(buf[..n3]
            .windows(2)
            .any(|w| w == [0x0017_e298, 0x0000_0000]));

        let n4 = build_seq4_p5_to_p8(gtx_scope(), &mut buf).unwrap();
        validate_seq_stream(&buf[..n4]);
        assert_eq!(n4, 251 - 17);
        assert!(buf[..n4]
            .windows(2)
            .any(|w| w == [0x0013_2024, 0x0004_3b01]));
    }

    fn fnv1a_words(words: &[u32]) -> u32 {
        let mut h: u32 = 0x811c_9dc5;
        for &w in words {
            for b in w.to_le_bytes() {
                h ^= u32::from(b);
                h = h.wrapping_mul(0x0100_0193);
            }
        }
        h
    }

    #[test]
    fn seq_scripts_are_bit_identical_to_trace_cycle1() {
        let mut buf = [0u32; SEQ_MAX_WORDS];

        let n1 = build_seq1_init_p8(gtx_scope(), &mut buf).unwrap();
        assert_eq!(fnv1a_words(&buf[..n1]), 0x49ef_c8eb);

        let n2 = build_seq2_p8_to_p0(
            gtx_scope(),
            PAD_CAL_CFG_STOCK,
            0x5555_d4eb,
            0x5555_e4e4,
            DRAMPLL_COEFF_P0,
            MRS14_STOCK,
            &mut buf,
        )
        .unwrap();
        assert_eq!(fnv1a_words(&buf[..n2]), 0xe938_41ef);

        let n3 = build_seq3_p0_to_p5(gtx_scope(), 0x3333_d4ea, 0x3333_e3e3, &mut buf).unwrap();
        assert_eq!(fnv1a_words(&buf[..n3]), 0x7a96_6151);

        let n4 = build_seq4_p5_to_p8(gtx_scope(), &mut buf).unwrap();
        assert_eq!(fnv1a_words(&buf[..n4]), 0x5b59_dd08);
    }

    #[test]
    fn small_buffer_returns_none() {
        let mut tiny = [0u32; 8];
        assert!(build_seq1_init_p8(gtx_scope(), &mut tiny).is_none());
        assert!(build_seq2_p8_to_p0(
            gtx_scope(),
            PAD_CAL_CFG_STOCK,
            0,
            0,
            DRAMPLL_COEFF_P0,
            MRS14_STOCK,
            &mut tiny
        )
        .is_none());
        assert!(build_seq3_p0_to_p5(gtx_scope(), 0, 0, &mut tiny).is_none());
        assert!(build_seq4_p5_to_p8(gtx_scope(), &mut tiny).is_none());

        // Tesla P40 builders: verify exact-capacity succeeds and one-word-short returns None
        // without touching any sentinel word beyond the supplied slice.
        let mut full = [0u32; SEQ_MAX_WORDS];
        let p40_cases: [(&str, usize, fn(&mut [u32]) -> Option<usize>); 4] = [
            (
                "p40_seq1",
                build_p40_seq1_init_p8(p40_scope(), &mut full).unwrap(),
                |b| build_p40_seq1_init_p8(p40_scope(), b),
            ),
            (
                "p40_seq2_cold",
                build_p40_seq2_p8_to_p0(p40_scope(), 0, 0x0001_0801, &mut full).unwrap(),
                |b| build_p40_seq2_p8_to_p0(p40_scope(), 0, 0x0001_0801, b),
            ),
            (
                "p40_seq2_warm",
                {
                    let len = build_p40_seq2_p8_to_p0(
                        p40_scope(),
                        P40_DRAMPLL_COEFF_P0,
                        0x0000_1111,
                        &mut full,
                    )
                    .unwrap();
                    assert_eq!(len, 312);
                    len
                },
                |b| build_p40_seq2_p8_to_p0(p40_scope(), P40_DRAMPLL_COEFF_P0, 0x0000_1111, b),
            ),
            (
                "p40_seq3",
                build_p40_seq3_p0_to_p8(p40_scope(), &mut full).unwrap(),
                |b| build_p40_seq3_p0_to_p8(p40_scope(), b),
            ),
        ];
        for (name, exact_len, builder) in p40_cases {
            let mut exact = [0xdead_beefu32; SEQ_MAX_WORDS + 1];
            assert_eq!(builder(&mut exact[..exact_len]), Some(exact_len), "{name}");
            assert_eq!(exact[exact_len], 0xdead_beef, "{name} guard word");

            let mut short = [0xdead_beefu32; SEQ_MAX_WORDS + 1];
            assert!(
                builder(&mut short[..exact_len - 1]).is_none(),
                "{name} short"
            );
            assert_eq!(short[exact_len - 1], 0xdead_beef, "{name} short guard word");
        }
    }

    #[test]
    fn seq2_cold_boot_programs_drampll_coeff_when_needed() {
        let mut buf = [0u32; SEQ_MAX_WORDS];
        let n_cold = build_seq2_p8_to_p0(
            gtx_scope(),
            PAD_CAL_CFG_STOCK,
            0x5555_0000,
            0x5555_0000,
            0x0001_0801,
            MRS14_STOCK,
            &mut buf,
        )
        .unwrap();
        validate_seq_stream(&buf[..n_cold]);
        assert_eq!(n_cold, (362 - 17) + 2);
        assert!(buf[..n_cold].windows(6).any(|w| w
            == [
                0x0013_2000,
                0x9801_0000,
                0x0013_2004,
                DRAMPLL_COEFF_P0,
                0x0013_2000,
                0x9801_0001,
            ]));
    }

    #[test]
    fn seq2_cold_boot_programs_pad_cal_cfg_and_mrs14_when_needed() {
        let mut buf = [0u32; SEQ_MAX_WORDS];
        let n_cold = build_seq2_p8_to_p0(
            gtx_scope(),
            0x0122_2206,
            0x5555_0000,
            0x5555_0000,
            0x0001_0801,
            0x00e0_0802,
            &mut buf,
        )
        .unwrap();
        validate_seq_stream(&buf[..n_cold]);
        assert_eq!(n_cold, (362 - 17) + 2 + 3 + 2);
        let pos_b00 = buf[..n_cold]
            .windows(2)
            .position(|w| w == [0x009a_0b00, PAD_CAL_CFG_STOCK])
            .expect("missing cold-boot 0x9a0b00 write");
        let pos_b04 = buf[..n_cold]
            .windows(2)
            .position(|w| w == [0x009a_0b04, 0x3333_0000])
            .expect("missing 0x9a0b04 write");
        assert!(
            pos_b00 < pos_b04,
            "0x9a0b00 must be programmed before 0x9a0b04..b18"
        );
        assert!(buf[..n_cold]
            .windows(4)
            .any(|w| w == [0x009a_0348, 0x0070_0000, 0x009a_035c, MRS14_STOCK]));
    }

    #[test]
    fn seq_rpc_encodes_unit_and_length() {
        let rpc = build_seq_rpc(1380).expect("valid aligned length");
        assert_eq!(rpc[0], 0x00);
        assert_eq!(rpc[1], PMU_UNIT_SEQ);
        assert_eq!(rpc[2], 0x00);
        assert_eq!(le::idx::u32(&rpc, 0x18), 1380);
        assert!(build_seq_rpc(SEQ_MAX_BYTES as u32).is_some());
        assert_eq!(build_seq_rpc(0), None);
        assert_eq!(build_seq_rpc(4), None);
        assert_eq!(build_seq_rpc(6), None);
        assert!(build_seq_rpc(8).is_some());
        assert_eq!(build_seq_rpc(SEQ_MAX_BYTES as u32 + 4), None);
        assert!(!seq_rpc_reply_ok(&rpc, false));
        // A successful transport can return identical bytes.
        let mut reply = rpc;
        assert!(seq_rpc_reply_ok(&reply, true));
        assert!(!seq_rpc_reply_ok(&reply[..4], true));
        assert!(!seq_rpc_reply_ok(&reply[..0x1f], true));
        for offset in [2, 3, 0x10, 0x14, 0x15, 0x16, 0x17] {
            reply[offset] = 1;
            assert!(!seq_rpc_reply_ok(&reply, true));
            reply[offset] = 0;
        }
        reply[1] = 0x0d;
        assert!(!seq_rpc_reply_ok(&reply, true));

        // Regression: P40 SEQ2 pass-1 POLL_CONTINUE timeout (reply[3] = 0x1b or reply[0x14] = 1) followed
        // by clean pass-2 0x900974=[0;6] must still be rejected by P0EntrySample::is_ready.
        let p40_scope = ValidatedMclkScope::from_probe(&ScopeProbe {
            pci_id: PCI_ID_TESLA_P40,
            fuse_subp0: 0,
            ..IN_SCOPE
        })
        .unwrap();
        let mut p40_sample = P0EntrySample {
            seq_rpc_reply: test_ok_seq_reply(),
            seq_rpc_transport_completed: true,
            fb_running: true,
            mux_f0: 2,
            ref_cfg: PLL_CFG_ENABLE,
            ref_coeff: 0x0005_3301,
            ref_sdm: 0xf969_0000,
            dram_cfg: PLL_CFG_ENABLE,
            dram_coeff: P40_DRAMPLL_COEFF_P0,
            pll_status: PLL_STATUS_REFMPLL_LOCK | PLL_STATUS_DRAMPLL_LOCK,
            fbvddq_gpio: FBVDDQ_GPIO_P0,
            fbpa_0200: P40_FBPA_0200_P0_STEADY,
            fbpa_0910: [FBPA_0914_P0_STEADY; FBP_COUNT],
            fbpa_0914: [FBPA_0914_P0_STEADY; FBP_COUNT],
            training_status: [0u32; FBP_COUNT],
            gtx_p0_tail: None,
        };
        assert!(p40_sample.is_ready(p40_scope));
        // Retained POLL_CONTINUE timeout with header reply[3] == 0 and reply[0x14] == 1
        // must fail both is_ready() and teardown_last_resort() without replaying SEQ3.
        p40_sample.seq_rpc_reply[0x14] = 1;
        assert!(!p40_sample.is_ready(p40_scope));
        {
            let mut clk_ch = true;
            let mut volt_ch = true;
            let mut replayed = false;
            let td = teardown_last_resort(
                &mut replayed,
                p40_scope,
                TeardownFlags {
                    transport_failed: false,
                    retry_mclk: true,
                    clock_changed: &mut clk_ch,
                    voltage_changed: &mut volt_ch,
                },
                |_| Some(p40_sample),
                |r| {
                    *r = true;
                    Ok(())
                },
                |_| None,
                |_| Ok(()),
                |_| Ok(()),
            );
            assert_eq!(td, TeardownOutcome::MclkNotAtP8);
            assert!(!replayed && clk_ch && volt_ch);
        }
        p40_sample.seq_rpc_reply[0x14] = 0;
        p40_sample.seq_rpc_transport_completed = false;
        assert!(!p40_sample.is_ready(p40_scope));
        p40_sample.seq_rpc_transport_completed = true;
        p40_sample.seq_rpc_reply[3] = 0x1b; // FLCN_ERR_TIMEOUT from pass-1 POLL_CONTINUE
        assert!(!p40_sample.is_ready(p40_scope));

        // Regression: dirty or PRI-error active subpartition-0 register (0x904910 on GTX 1080 Ti FBP1)
        // must fail P0 readiness even when all six 0x914 words are at 0x250c_0000; inactive fused-off
        // FBP0 subp0 (0x900910) is ignored.
        let mut gtx_0910 = test_p0_sample();
        gtx_0910.fbpa_0910[0] = 0xbadf_1100; // FBP0 subp0 fused off on IN_SCOPE (fuse_subp0 = 1)
        assert!(gtx_0910.is_ready(gtx_scope()));
        gtx_0910.fbpa_0910[1] = 0x240c_0000; // active FBP1 subp0 dirty
        assert!(!gtx_0910.is_ready(gtx_scope()));
        gtx_0910.fbpa_0910[1] = 0xbadf_1100; // active FBP1 subp0 PRI error
        assert!(!gtx_0910.is_ready(gtx_scope()));

        // Stable corrupted REFMPLL SDM (0x0667_ffff) is rejected by live_mclk_khz consistently with mclk_reads_p8.
        let bad_ref = live_mclk_khz(|reg| {
            Some(match reg {
                0x0013_73f0 => 1,
                0x0013_2020 => PLL_CFG_ENABLE,
                0x0013_2024 => REFMPLL_COEFF_P8,
                0x0013_2034 => 0x0667_ffff,
                0x0013_2000 => 0,
                0x0013_2004 => 0,
                0x0013_7390 => PLL_STATUS_REFMPLL_LOCK,
                _ => 0,
            })
        });
        assert_eq!(bad_ref, None);

        // Regression (both GTX 1080 Ti and Tesla P40): a recorded P8 SEQ RPC FLCN_ERR_TIMEOUT
        // (0x1b) followed by otherwise clean final P8 registers (0x900974=[0;6] + completion marker)
        // must keep teardown_last_resort and restore_mclk_clock_and_voltage fail-closed without
        // invoking core-clock or voltage restoration.
        for (scope, fbpa_0200) in [
            (gtx_scope(), GTX1080TI_FBPA_0200_P8_COMPLETE),
            (p40_scope, P40_FBPA_0200_P8_COMPLETE),
        ] {
            let mut clk_ch = true;
            let mut volt_ch = true;
            let mut core_called = false;
            let mut volt_called = false;
            let mut retained_timeout_reply = test_ok_seq_reply();
            retained_timeout_reply[0x14] = 1; // reply[3] == 0, retained POLL_CONTINUE timeout at 0x14
            let timed_out_p8 = P8RecoverySample {
                seq_rpc_reply: retained_timeout_reply,
                seq_rpc_transport_completed: true,
                fb_running: true,
                mux_f0: 1,
                ref_cfg: PLL_CFG_ENABLE,
                ref_coeff: REFMPLL_COEFF_P8,
                ref_sdm: REFMPLL_SDM_P8,
                pll_status: PLL_STATUS_REFMPLL_LOCK,
                fbvddq_gpio: FBVDDQ_GPIO_P8,
                fbpa_0200,
                training_status: [0u32; FBP_COUNT],
            };
            assert!(!timed_out_p8.is_complete(scope));
            let td = teardown_last_resort(
                &mut (&mut core_called, &mut volt_called),
                scope,
                TeardownFlags {
                    transport_failed: false,
                    retry_mclk: false,
                    clock_changed: &mut clk_ch,
                    voltage_changed: &mut volt_ch,
                },
                |_| None,
                |_| Ok(()),
                |_| Some(timed_out_p8),
                |(c, _)| {
                    **c = true;
                    Ok(())
                },
                |(_, v)| {
                    **v = true;
                    Ok(())
                },
            );
            assert_eq!(td, TeardownOutcome::MclkNotAtP8);
            assert!(!core_called && !volt_called && clk_ch && volt_ch);

            // Also verify restore_mclk_clock_and_voltage fails closed and preserves raised rail.
            let mut mclk_failed = false;
            let mut mclk_active = true;
            let mut raised = true;
            let mut counts = (0u32, 0u32, 0u32);
            let res = restore_mclk_clock_and_voltage(
                &mut counts,
                Some(scope),
                false,
                RestoreFlags {
                    mclk_restore_failed: &mut mclk_failed,
                    mclk_p0_active: &mut mclk_active,
                    clock_changed: &mut clk_ch,
                    voltage_changed: &mut volt_ch,
                    raised: &mut raised,
                },
                |c| {
                    c.0 += 1;
                    Ok(())
                },
                |_| Some(timed_out_p8),
                |c| {
                    c.1 += 1;
                    Ok(())
                },
                |c| {
                    c.2 += 1;
                    Ok(())
                },
            );
            assert_eq!(res, Err(NvStatus(0x40)));
            assert!(mclk_failed && mclk_active && clk_ch && volt_ch);
            assert_eq!(counts, (1, 0, 0));

            // Positive control: FLCN_OK (0) with the exact same sample restores cleanly.
            let mut ok_p8 = timed_out_p8;
            ok_p8.seq_rpc_reply = test_ok_seq_reply();
            assert!(ok_p8.is_complete(scope));
            ok_p8.seq_rpc_reply[3] = 0x1b;
            assert!(!ok_p8.is_complete(scope));
        }
    }

    /// Synthetic in-scope probe (GP102, `10de:1b06`, strap 0, FBP0 subpartition 0 fused off).
    const IN_SCOPE: ScopeProbe = ScopeProbe {
        boot0: 0x1320_00a1,
        pci_id: PCI_ID_GTX_1080_TI,
        strap: 0x0000_0000,
        fbp_count: 6,
        fuse_subp0: 0x0000_0001,
        fuse_fbpa: 0,
        fuse_fbp: 0,
    };

    #[test]
    fn scope_guard_accepts_only_gtx_1080_ti_strap0() {
        assert_eq!(gp102_strap0_scope(&IN_SCOPE), Some(0x3e));
        // Bits of 0x101000 outside the RAM strap do not matter.
        let other_straps = ScopeProbe {
            strap: 0xffff_ffc3,
            ..IN_SCOPE
        };
        assert_eq!(gp102_strap0_scope(&other_straps), Some(0x3e));
        for refused in [
            // Tesla P40 (GP102, GDDR5), TITAN X, TITAN Xp, Quadro P6000: same chip, other device.
            ScopeProbe {
                pci_id: 0x1b38_10de,
                ..IN_SCOPE
            },
            ScopeProbe {
                pci_id: 0x1b00_10de,
                ..IN_SCOPE
            },
            ScopeProbe {
                pci_id: 0x1b02_10de,
                ..IN_SCOPE
            },
            ScopeProbe {
                pci_id: 0x1b30_10de,
                ..IN_SCOPE
            },
            // A failed read of the configuration mirror.
            ScopeProbe {
                pci_id: 0xbadf_1100,
                ..IN_SCOPE
            },
            // GP104 and GP107 chips.
            ScopeProbe {
                boot0: 0x1340_00a1,
                ..IN_SCOPE
            },
            ScopeProbe {
                boot0: 0x1370_00a1,
                ..IN_SCOPE
            },
            // Another RAM strap.
            ScopeProbe {
                strap: 0x0000_0004,
                ..IN_SCOPE
            },
            ScopeProbe {
                fbp_count: 4,
                ..IN_SCOPE
            },
        ] {
            assert_eq!(gp102_strap0_scope(&refused), None, "{refused:x?}");
        }
    }

    #[test]
    fn a_mode_configured_before_the_runtime_starts_unserviced() {
        // Mode 0: nothing to service, the current generation counts as seen.
        assert_eq!(initial_mclk_gen(0, 0), 0);
        assert_eq!(initial_mclk_gen(0, 7), 7);
        // Modes 1..=3 set at load (generation 1) or never rewritten since (any value,
        // including the wrapping case) differ from the current generation.
        for mode in 1..=3 {
            for current in [0, 1, 7, u32::MAX] {
                assert_ne!(initial_mclk_gen(mode, current), current, "{mode} {current}");
            }
        }
        assert_eq!(initial_mclk_gen(2, 0), u32::MAX);
    }

    #[test]
    fn sample_initial_mclk_gen_reads_generation_before_mode() {
        use core::cell::Cell;
        // A sysfs write lands between the two reads: mode 0 -> 3, generation 4 -> 5.
        // Whichever read runs first observes the old value and then publishes, so the
        // second read observes the write. Generation-first keeps mode 3 pending;
        // mode-first pairs mode 0 with generation 5 and drops the write.
        let mode = Cell::new(0u32);
        let generation = Cell::new(4u32);
        let published = Cell::new(false);
        let order = Cell::new([0u8; 2]);
        let n = Cell::new(0usize);
        let note = |tag: u8| {
            let i = n.get();
            let mut seen = order.get();
            seen[i] = tag;
            order.set(seen);
            n.set(i + 1);
        };
        let publish = || {
            if !published.replace(true) {
                mode.set(3);
                generation.set(5);
            }
        };
        let state = sample_initial_mclk_gen(
            || {
                let seen = generation.get();
                note(1);
                publish();
                seen
            },
            || {
                let seen = mode.get();
                note(2);
                publish();
                seen
            },
        );
        assert_eq!(order.get(), [1, 2], "generation must be read before mode");
        assert_eq!(state, MclkGenState::new(3, 4));
        assert!(state.is_pending(generation.get()));
    }

    #[test]
    fn mclk_gen_retryable_prewrite_error_keeps_pending_up_to_bound_then_consumes() {
        let mut state = MclkGenState::new(3, 1);
        assert!(state.is_pending(1));

        let prewrite_io_err = MclkGenAttempt {
            result: Err(NvStatus(0xffff)),
            touched: false,
            mclk_restore_failed: false,
            transport_failed: false,
        };

        // Initial attempt + (MCLK_GEN_PREWRITE_RETRIES - 1) retries stay pending.
        for _ in 0..MCLK_GEN_PREWRITE_RETRIES {
            assert_eq!(
                state.record_attempt(1, prewrite_io_err),
                MclkGenOutcome::RetryPending
            );
            assert!(state.is_pending(1));
        }

        // The final retry at the bound consumes the generation so retries stay bounded.
        assert_eq!(
            state.record_attempt(1, prewrite_io_err),
            MclkGenOutcome::Consumed
        );
        assert!(!state.is_pending(1));

        // A later rewrite to a new generation gets a fresh retry budget.
        assert!(state.is_pending(2));
        assert_eq!(
            state.record_attempt(2, prewrite_io_err),
            MclkGenOutcome::RetryPending
        );
        assert!(state.is_pending(2));
        assert_eq!(
            state.record_attempt(
                2,
                MclkGenAttempt {
                    result: Ok(()),
                    touched: false,
                    mclk_restore_failed: false,
                    transport_failed: false,
                }
            ),
            MclkGenOutcome::Consumed
        );
        assert!(!state.is_pending(2));
    }

    #[test]
    fn mclk_gen_new_generation_resets_retry_budget() {
        let mut state = MclkGenState::new(0, 5);
        assert!(!state.is_pending(5));

        let prewrite_io_err = MclkGenAttempt {
            result: Err(NvStatus(0xffff)),
            touched: false,
            mclk_restore_failed: false,
            transport_failed: false,
        };

        // Exhaust all retries short of consumption on generation 6.
        for _ in 0..MCLK_GEN_PREWRITE_RETRIES {
            assert_eq!(
                state.record_attempt(6, prewrite_io_err),
                MclkGenOutcome::RetryPending
            );
        }
        // Before the final attempt on gen 6, the parameter is rewritten to gen 7:
        // gen 7 gets its own full retry budget.
        for _ in 0..MCLK_GEN_PREWRITE_RETRIES {
            assert_eq!(
                state.record_attempt(7, prewrite_io_err),
                MclkGenOutcome::RetryPending
            );
            assert!(state.is_pending(7));
        }
        assert_eq!(
            state.record_attempt(7, prewrite_io_err),
            MclkGenOutcome::Consumed
        );
        assert!(!state.is_pending(7));
    }

    #[test]
    fn mclk_gen_consumes_immediately_on_success_or_terminal_failure() {
        let cases = [
            // Success.
            MclkGenAttempt {
                result: Ok(()),
                touched: false,
                mclk_restore_failed: false,
                transport_failed: false,
            },
            // Terminal pre-write refusals: board out of scope, unknown mode, invalid state.
            MclkGenAttempt {
                result: Err(NvStatus::NOT_SUPPORTED),
                touched: false,
                mclk_restore_failed: false,
                transport_failed: false,
            },
            MclkGenAttempt {
                result: Err(NvStatus::INVALID_ARGUMENT),
                touched: false,
                mclk_restore_failed: false,
                transport_failed: false,
            },
            MclkGenAttempt {
                result: Err(NvStatus(0x40)),
                touched: false,
                mclk_restore_failed: false,
                transport_failed: false,
            },
            // Hardware was written, failure was latched, or PMU transport is poisoned.
            MclkGenAttempt {
                result: Err(NvStatus(0xffff)),
                touched: true,
                mclk_restore_failed: false,
                transport_failed: false,
            },
            MclkGenAttempt {
                result: Err(NvStatus(0xffff)),
                touched: false,
                mclk_restore_failed: true,
                transport_failed: false,
            },
            MclkGenAttempt {
                result: Err(NvStatus(0xffff)),
                touched: false,
                mclk_restore_failed: false,
                transport_failed: true,
            },
        ];

        for (idx, attempt) in cases.into_iter().enumerate() {
            let generation = (idx as u32) + 1;
            let mut state = MclkGenState::new(0, 0);
            assert!(state.is_pending(generation));
            assert_eq!(
                state.record_attempt(generation, attempt),
                MclkGenOutcome::Consumed,
                "case {idx}: {attempt:?}"
            );
            assert!(!state.is_pending(generation), "case {idx}: {attempt:?}");
        }
    }

    #[test]
    fn scope_guard_refuses_a_failed_strap_read() {
        // Bits 5:2 of these PRI error words are 0, the in-scope strap.
        for strap in [0xbadf_1100, 0xbadf_0000, 0xbad0_0200] {
            let probe = ScopeProbe { strap, ..IN_SCOPE };
            assert_eq!((strap & 0x3c) >> 2, 0);
            assert!(probe.strap_read_failed(), "{strap:#x}");
            assert_eq!(gp102_strap0_scope(&probe), None, "{strap:#x}");
        }
        let probe = ScopeProbe {
            strap: u32::MAX,
            ..IN_SCOPE
        };
        assert!(probe.strap_read_failed());
        assert_eq!(gp102_strap0_scope(&probe), None);
        // A real strap word, in scope or not, is not a read failure.
        assert!(!IN_SCOPE.strap_read_failed());
        assert!(!ScopeProbe {
            strap: IN_SCOPE.strap | 0x4,
            ..IN_SCOPE
        }
        .strap_read_failed());
    }

    #[test]
    fn probe_read_failure_is_an_error_and_unsupported_layout_is_none() {
        // `0xbad0xxxx` (including a low half that aliases an in-scope field) and all ones.
        for bad in [0xbad0_0000u32, 0xbad0_0006, 0xbad0_0200, 0xffff_ffff] {
            for probe in [
                ScopeProbe {
                    fuse_subp0: bad,
                    ..IN_SCOPE
                },
                ScopeProbe {
                    fbp_count: bad,
                    ..IN_SCOPE
                },
                ScopeProbe {
                    pci_id: bad,
                    ..IN_SCOPE
                },
                ScopeProbe {
                    boot0: bad,
                    ..IN_SCOPE
                },
                ScopeProbe {
                    strap: bad,
                    ..IN_SCOPE
                },
                ScopeProbe {
                    fuse_fbpa: bad,
                    ..IN_SCOPE
                },
                ScopeProbe {
                    fuse_fbp: bad,
                    ..IN_SCOPE
                },
            ] {
                let decision = mclk_probe_scope(&probe);
                assert_eq!(decision, Err(NvStatus(0xffff)), "{probe:x?}");
                assert_ne!(decision, Ok(None), "{probe:x?}");
            }
        }
        // Readable words with an untraced layout stay a cacheable refusal.
        for probe in [
            ScopeProbe {
                pci_id: 0x1b38_10de,
                ..IN_SCOPE
            },
            ScopeProbe {
                boot0: 0x1340_00a1,
                ..IN_SCOPE
            },
            ScopeProbe {
                strap: 0x0000_0004,
                ..IN_SCOPE
            },
            ScopeProbe {
                fbp_count: 4,
                ..IN_SCOPE
            },
            ScopeProbe {
                fuse_subp0: 0,
                ..IN_SCOPE
            },
        ] {
            assert_eq!(mclk_probe_scope(&probe), Ok(None), "{probe:x?}");
        }
        assert_eq!(mclk_probe_scope(&IN_SCOPE), Ok(Some(TRACED_ACTIVE_SUBP0)));
    }

    #[test]
    fn scope_guard_checks_the_fbp_and_fbpa_fuse_words() {
        // GTX 1080 Ti as read on PR #476: 0x21c00 = 1, 0x21c14 = 0, 0x21d38 = 0.
        assert_eq!(IN_SCOPE.fuse_subp0, 1);
        assert_eq!(mclk_probe_scope(&IN_SCOPE), Ok(Some(TRACED_ACTIVE_SUBP0)));
        // A set FBPA or FBP fuse bit is a readable, refused layout.
        for (fuse_fbpa, fuse_fbp) in [(1, 0), (0, 1), (1, 1), (0x20, 0), (0, 0x8000)] {
            let probe = ScopeProbe {
                fuse_fbpa,
                fuse_fbp,
                ..IN_SCOPE
            };
            assert!(!probe.read_failed(), "{probe:x?}");
            assert_eq!(gp102_strap0_scope(&probe), None, "{probe:x?}");
            assert_eq!(mclk_probe_scope(&probe), Ok(None), "{probe:x?}");
        }
        // P102-100 (10de:1b07) as read on PR #476: FBP0 fused off; 0x21c00 still reads 1.
        let p102_100 = ScopeProbe {
            pci_id: 0x1b07_10de,
            fuse_fbpa: 1,
            fuse_fbp: 1,
            ..IN_SCOPE
        };
        assert_eq!(mclk_probe_scope(&p102_100), Ok(None));
        // Refused by its device ID alone, as before the fuse check.
        let p102_100_id_only = ScopeProbe {
            pci_id: 0x1b07_10de,
            ..IN_SCOPE
        };
        assert_eq!(mclk_probe_scope(&p102_100_id_only), Ok(None));
        // Tesla P40 reads 0 / 0 in the FBP and FBPA fuse words and is refused by its device
        // ID alone: every other word here is in scope (its real 0x21c00 reads 0).
        let p40 = ScopeProbe {
            pci_id: 0x1b38_10de,
            ..IN_SCOPE
        };
        assert_eq!((p40.fuse_fbpa, p40.fuse_fbp), (0, 0));
        assert_eq!(mclk_probe_scope(&p40), Ok(None));
        assert_eq!(
            mclk_probe_scope(&ScopeProbe {
                pci_id: PCI_ID_GTX_1080_TI,
                ..p40
            }),
            Ok(Some(TRACED_ACTIVE_SUBP0))
        );
        // A failed read of either word is a register-access error, reported as that word.
        for bad in [0xbad0_0000u32, 0xbadf_1100, 0xffff_ffff] {
            for probe in [
                ScopeProbe {
                    fuse_fbpa: bad,
                    ..IN_SCOPE
                },
                ScopeProbe {
                    fuse_fbp: bad,
                    ..IN_SCOPE
                },
            ] {
                assert!(probe.read_failed(), "{probe:x?}");
                assert_eq!(probe.failed_word(), Some(bad), "{probe:x?}");
                assert_eq!(gp102_strap0_scope(&probe), None, "{probe:x?}");
                assert_eq!(
                    mclk_probe_scope(&probe),
                    Err(NvStatus(0xffff)),
                    "{probe:x?}"
                );
            }
        }
    }

    #[test]
    fn scope_guard_refuses_unusable_subpartition_fuse_word() {
        for fuse in [0xffff_ffff, 0xbadf_5040, 0x0000_003f, 0x0000_00ff] {
            let probe = ScopeProbe {
                fuse_subp0: fuse,
                ..IN_SCOPE
            };
            assert_eq!(gp102_strap0_scope(&probe), None, "{fuse:#x}");
        }
        // Untraced layouts: all twelve subpartitions, or a different FBP fused off.
        for fuse in [0x0000_0000, 0x0000_0020, 0x0000_0002, 0x0000_0003] {
            let probe = ScopeProbe {
                fuse_subp0: fuse,
                ..IN_SCOPE
            };
            assert_eq!(gp102_strap0_scope(&probe), None, "{fuse:#x}");
        }
        // Bits above the six FBPs are not interpreted.
        let probe = ScopeProbe {
            fuse_subp0: 0x0000_0041,
            ..IN_SCOPE
        };
        assert_eq!(gp102_strap0_scope(&probe), Some(TRACED_ACTIVE_SUBP0));
    }

    /// P102-100 (`10de:1b07`) with FBP0 fused off, as read on Andy-Mask's three cards
    /// (PR #476): `0x21c00 = 1`, `0x21c14 = 1`, `0x21d38 = 1`.
    const P102_FBP0_OFF: ScopeProbe = ScopeProbe {
        pci_id: 0x1b07_10de,
        fuse_subp0: 1,
        fuse_fbpa: 1,
        fuse_fbp: 1,
        ..IN_SCOPE
    };

    /// P102-100 with FBP5 fused off instead (skoroneos's card, PR #1580): all three words `0x20`.
    const P102_FBP5_OFF: ScopeProbe = ScopeProbe {
        fuse_subp0: 0x20,
        fuse_fbpa: 0x20,
        fuse_fbp: 0x20,
        ..P102_FBP0_OFF
    };

    #[test]
    fn topology_decode_gives_the_active_masks() {
        assert_eq!(
            FbpTopology::decode(&IN_SCOPE),
            Some(FbpTopology {
                active_fbp_mask: 0x3f,
                active_fbpa_mask: 0x3f,
                active_subp0: 0x3e,
            })
        );
        assert_eq!(
            FbpTopology::decode(&P102_FBP0_OFF),
            Some(FbpTopology {
                active_fbp_mask: 0x3e,
                active_fbpa_mask: 0x3e,
                active_subp0: 0x3e,
            })
        );
        assert_eq!(
            FbpTopology::decode(&P102_FBP5_OFF),
            Some(FbpTopology {
                active_fbp_mask: 0x1f,
                active_fbpa_mask: 0x1f,
                active_subp0: 0x1f,
            })
        );
        // The decode does not depend on the device ID.
        assert_eq!(
            FbpTopology::decode(&ScopeProbe {
                pci_id: PCI_ID_GTX_1080_TI,
                ..P102_FBP0_OFF
            }),
            FbpTopology::decode(&P102_FBP0_OFF)
        );
        // A set bit above 5 of 0x21c14 or 0x21d38 is an unknown layout.
        for (fuse_fbpa, fuse_fbp) in [
            (0x40, 0),
            (0, 0x40),
            (0x8000, 0),
            (0, 0x8000),
            (0xffff, 0xffff),
        ] {
            let probe = ScopeProbe {
                fuse_fbpa,
                fuse_fbp,
                ..IN_SCOPE
            };
            assert!(!probe.read_failed(), "{probe:x?}");
            assert_eq!(FbpTopology::decode(&probe), None, "{probe:x?}");
        }
        // Bits above 5 of 0x21c00 are not interpreted (unchanged from the guard before).
        assert_eq!(
            FbpTopology::decode(&ScopeProbe {
                fuse_subp0: 0x41,
                ..IN_SCOPE
            }),
            FbpTopology::decode(&IN_SCOPE)
        );
    }

    #[test]
    fn scope_guard_accepts_the_gtx_1080_ti_layout_from_the_fuse_words() {
        let topology = gp102_scope(&IN_SCOPE).unwrap();
        assert_eq!(topology.active_fbp_mask, FBP_MASK);
        assert_eq!(topology.active_fbpa_mask, FBP_MASK);
        assert_eq!(topology.active_subp0, TRACED_ACTIVE_SUBP0);
        assert!(topology.is_gtx1080ti_traced());
        assert_eq!(gp102_strap0_scope(&IN_SCOPE), Some(TRACED_ACTIVE_SUBP0));
        assert_eq!(mclk_probe_scope(&IN_SCOPE), Ok(Some(TRACED_ACTIVE_SUBP0)));
    }

    #[test]
    fn scope_guard_refuses_p102_layouts_with_a_reason() {
        for layout in [P102_FBP0_OFF, P102_FBP5_OFF] {
            // Decodes, but this tree has no accept rule for 10de:1b07.
            assert!(FbpTopology::decode(&layout).is_some(), "{layout:x?}");
            assert_eq!(
                gp102_scope(&layout),
                Err(ScopeRefusal::Device),
                "{layout:x?}"
            );
            assert_eq!(gp102_strap0_scope(&layout), None, "{layout:x?}");
            assert_eq!(mclk_probe_scope(&layout), Ok(None), "{layout:x?}");
            // The same layout under the GTX 1080 Ti ID is not the 1080 Ti layout.
            let as_1080ti = ScopeProbe {
                pci_id: PCI_ID_GTX_1080_TI,
                ..layout
            };
            assert!(!FbpTopology::decode(&as_1080ti)
                .unwrap()
                .is_gtx1080ti_traced());
            assert_eq!(
                gp102_scope(&as_1080ti),
                Err(ScopeRefusal::Layout),
                "{layout:x?}"
            );
            assert_eq!(mclk_probe_scope(&as_1080ti), Ok(None), "{layout:x?}");
        }
    }

    #[test]
    fn scope_guard_refuses_unknown_fuse_values_with_a_reason() {
        for pci_id in [PCI_ID_GTX_1080_TI, 0x1b07_10de] {
            for (fuse_fbpa, fuse_fbp) in [(0x40, 0), (0, 0x8000), (0x41, 0x41), (0xffff, 0xffff)] {
                let probe = ScopeProbe {
                    pci_id,
                    fuse_fbpa,
                    fuse_fbp,
                    ..IN_SCOPE
                };
                assert_eq!(
                    gp102_scope(&probe),
                    Err(ScopeRefusal::UnknownFuseBits),
                    "{probe:x?}"
                );
                assert_eq!(mclk_probe_scope(&probe), Ok(None), "{probe:x?}");
            }
        }
        // Readable but untraced on the GTX 1080 Ti: FBPA and FBP words that disagree, or any
        // FBP or FBPA fused off.
        for (fuse_fbpa, fuse_fbp) in [(1, 0), (0, 1), (0x20, 0), (0, 0x20), (0x3f, 0x3f)] {
            let probe = ScopeProbe {
                fuse_fbpa,
                fuse_fbp,
                ..IN_SCOPE
            };
            assert_eq!(gp102_scope(&probe), Err(ScopeRefusal::Layout), "{probe:x?}");
        }
        // The other refusal reasons.
        for (probe, reason) in [
            (
                ScopeProbe {
                    boot0: 0x1340_00a1,
                    ..IN_SCOPE
                },
                ScopeRefusal::Identity,
            ),
            (
                ScopeProbe {
                    strap: 0x4,
                    ..IN_SCOPE
                },
                ScopeRefusal::Identity,
            ),
            (
                ScopeProbe {
                    fbp_count: 5,
                    ..IN_SCOPE
                },
                ScopeRefusal::Identity,
            ),
            (
                ScopeProbe {
                    pci_id: 0x1b38_10de,
                    ..IN_SCOPE
                },
                ScopeRefusal::Layout,
            ),
            (
                ScopeProbe {
                    fuse_fbp: 0xbadf_1100,
                    ..IN_SCOPE
                },
                ScopeRefusal::ReadFailed,
            ),
        ] {
            assert_eq!(gp102_scope(&probe), Err(reason), "{probe:x?}");
        }
        // The note values are fixed: they are read back from logs.
        assert_eq!(
            [
                ScopeRefusal::ReadFailed as u32,
                ScopeRefusal::Identity as u32,
                ScopeRefusal::UnknownFuseBits as u32,
                ScopeRefusal::Device as u32,
                ScopeRefusal::Layout as u32,
            ],
            [0, 1, 2, 3, 4]
        );
    }

    /// The guard of 408533716, before the decode was shared: kept here only as the reference
    /// the shared decode plus the GTX 1080 Ti rule must match on every input.
    fn guard_before_topology(probe: &ScopeProbe) -> Option<u8> {
        if probe.read_failed() {
            return None;
        }
        let chip = (probe.boot0 >> 20) & 0x1ff;
        let strap = (probe.strap & 0x3c) >> 2;
        if chip != 0x132
            || probe.pci_id != PCI_ID_GTX_1080_TI
            || strap != 0
            || probe.fbp_count != FBP_COUNT as u32
            || probe.fuse_fbpa != 0
            || probe.fuse_fbp != 0
        {
            return None;
        }
        let active_subp0 = !(probe.fuse_subp0 as u8) & FBP_MASK;
        if !is_traced_gtx_subp0(active_subp0) {
            return None;
        }
        Some(active_subp0)
    }

    #[test]
    fn shared_decode_keeps_the_gtx_1080_ti_answer_on_every_input() {
        let fuse_words = [
            0u32,
            1,
            2,
            0x1f,
            0x20,
            0x21,
            0x3e,
            0x3f,
            0x40,
            0x41,
            0xff,
            0x101,
            0x8000,
            0xffff,
            0x0001_0000,
            0x8000_0000,
            0xbad0_0000,
            0xbadf_1100,
            0xffff_ffff,
        ];
        let mut accepted = 0;
        for pci_id in [PCI_ID_GTX_1080_TI, 0x1b07_10de, 0x1b00_10de] {
            for boot0 in [0x1320_00a1u32, 0x1340_00a1] {
                for strap in [0u32, 0x4, 0xffff_ffc3, 0xbadf_1100] {
                    for fbp_count in [6u32, 5, 0xffff_ffff] {
                        for &fuse_subp0 in &fuse_words {
                            for &fuse_fbpa in &fuse_words {
                                for &fuse_fbp in &fuse_words {
                                    let probe = ScopeProbe {
                                        boot0,
                                        pci_id,
                                        strap,
                                        fbp_count,
                                        fuse_subp0,
                                        fuse_fbpa,
                                        fuse_fbp,
                                    };
                                    let before = guard_before_topology(&probe);
                                    assert_eq!(gp102_strap0_scope(&probe), before, "{probe:x?}");
                                    accepted += usize::from(before.is_some());
                                }
                            }
                        }
                    }
                }
            }
        }
        // 1b06, GP102, strap 0 or 0xffff_ffc3, six FBPs, 0x21c14 = 0x21d38 = 0, and the
        // 0x21c00 words whose bits 5:0 read 1 (1, 0x41, 0x101, 0xffff_ffff is a read error).
        assert_eq!(accepted, 2 * 3);

        // Tesla P40 (10de:1b38) accepts exclusively GP102 + strap 0 + 6 FBPs + all 12 subpartitions
        // (fuse_subp0 & 0x3f == 0, fuse_fbpa == 0, fuse_fbp == 0), never GTX 1080 Ti's 11-subp layout.
        let mut p40_accepted = 0;
        for boot0 in [0x1320_00a1u32, 0x1340_00a1] {
            for strap in [0u32, 0x4, 0xffff_ffc3, 0xbadf_1100] {
                for fbp_count in [6u32, 5, 0xffff_ffff] {
                    for &fuse_subp0 in &fuse_words {
                        for &fuse_fbpa in &fuse_words {
                            for &fuse_fbp in &fuse_words {
                                let probe = ScopeProbe {
                                    boot0,
                                    pci_id: PCI_ID_TESLA_P40,
                                    strap,
                                    fbp_count,
                                    fuse_subp0,
                                    fuse_fbpa,
                                    fuse_fbp,
                                };
                                let valid_p40 = (boot0 >> 20) & 0x1ff == 0x132
                                    && !super::super::gr_golden::is_pri_error(strap)
                                    && ((strap >> 2) & 0xf) == 0
                                    && fbp_count == 6
                                    && !super::super::gr_golden::is_pri_error(fuse_subp0)
                                    && (fuse_subp0 & 0x3f) == 0
                                    && fuse_fbpa == 0
                                    && fuse_fbp == 0;
                                let expected = valid_p40.then_some(0x3fu8);
                                assert_eq!(gp102_strap0_scope(&probe), expected, "{probe:x?}");
                                p40_accepted += usize::from(valid_p40);
                            }
                        }
                    }
                }
            }
        }
        // strap 0 or 0xffff_ffc3; fuse_subp0 words with bits 5:0 == 0 (0, 0x40, 0x8000, 0x0001_0000, 0x8000_0000).
        assert_eq!(p40_accepted, 2 * 5);
    }

    #[test]
    fn p8_readback_is_positive_only_for_refmpll_at_405_mhz() {
        // P8 bundle of the trace.
        assert!(mclk_reads_p8(
            1,
            0x2003_0001,
            0x0004_3b01,
            0x0667_1000,
            0x0002_0002
        ));
        // Other mux bits do not matter.
        assert!(mclk_reads_p8(
            0x0000_0101,
            0x2003_0001,
            0x0004_3b01,
            0x0667_1000,
            0x0002_0002
        ));
        // P5 (810 MHz) on REFMPLL, P0 on DRAMPLL, transitional and unknown mux values.
        assert!(!mclk_reads_p8(
            1,
            0x2003_0001,
            0x0002_3b01,
            0x0667_1000,
            0x0002_0002
        ));
        assert!(!mclk_reads_p8(
            2,
            0x2003_0001,
            0x0005_3201,
            0x0e5f_1000,
            0x0002_0002
        ));
        assert!(!mclk_reads_p8(
            3,
            0x2003_0001,
            0x0004_3b01,
            0x0667_1000,
            0x0002_0002
        ));
        assert!(!mclk_reads_p8(
            0,
            0x2003_0001,
            0x0004_3b01,
            0x0667_1000,
            0x0002_0002
        ));
        // Undecodable coefficient and failed BAR0 reads.
        assert!(!mclk_reads_p8(1, 0x2003_0001, 0, 0, 0x0002_0002));
        assert!(!mclk_reads_p8(
            0xbadf_1301,
            0x2003_0001,
            0x0004_3b01,
            0x0667_1000,
            0x0002_0002
        ));
        assert!(!mclk_reads_p8(
            1,
            0x2003_0001,
            0xbadf_3b01,
            0x0667_1000,
            0x0002_0002
        ));
        assert!(!mclk_reads_p8(
            1,
            0x2003_0001,
            0x0004_3b01,
            0xbadf_1000,
            0x0002_0002
        ));
        // All ones in one word only: the coefficient then decodes to about 430 kHz and the
        // SDM to 398248 kHz, both "at or below P8" and neither a P8 reading.
        assert!(!mclk_reads_p8(
            1,
            0x2003_0001,
            0xffff_ffff,
            0x0667_1000,
            0x0002_0002
        ));
        assert!(!mclk_reads_p8(
            1,
            0x2003_0001,
            0x0004_3b01,
            0xffff_ffff,
            0x0002_0002
        ));
        // A decode far below P8 is not a P8 reading either (N 29 instead of 59: about 199 MHz).
        assert!(!mclk_reads_p8(
            1,
            0x2003_0001,
            0x0004_1d01,
            0x0667_1000,
            0x0002_0002
        ));
        // Corrupted SDM low halves (0x0667_f000 -> 398250 kHz and 0x0667_ffff -> 401624 kHz,
        // neither of which is a PRI error word) must both be rejected.
        for bad_sdm in [0x0667_f000u32, 0x0667_ffff] {
            assert!(!mclk_reads_p8(
                1,
                0x2003_0001,
                0x0004_3b01,
                bad_sdm,
                0x0002_0002
            ));
        }
        // End-to-end teardown regression: ref_sdm = 0x0667_ffff with otherwise valid P8 state
        // must return MclkNotAtP8 and invoke neither core-clock nor voltage restoration.
        let p40_scope = ValidatedMclkScope::from_probe(&ScopeProbe {
            pci_id: PCI_ID_TESLA_P40,
            fuse_subp0: 0,
            ..IN_SCOPE
        })
        .unwrap();
        let mut clk_ch = true;
        let mut volt_ch = true;
        let mut core_called = false;
        let mut volt_called = false;
        let outcome = teardown_last_resort(
            &mut (&mut core_called, &mut volt_called),
            p40_scope,
            TeardownFlags {
                transport_failed: false,
                retry_mclk: true,
                clock_changed: &mut clk_ch,
                voltage_changed: &mut volt_ch,
            },
            |_| None,
            |_| Ok(()),
            |_| {
                Some(P8RecoverySample {
                    seq_rpc_reply: test_ok_seq_reply(),
                    seq_rpc_transport_completed: true,
                    fb_running: true,
                    mux_f0: 1,
                    ref_cfg: PLL_CFG_ENABLE,
                    ref_coeff: REFMPLL_COEFF_P8,
                    ref_sdm: 0x0667_ffff,
                    pll_status: PLL_STATUS_REFMPLL_LOCK,
                    fbvddq_gpio: FBVDDQ_GPIO_P8,
                    fbpa_0200: P40_FBPA_0200_P8_COMPLETE,
                    training_status: [0u32; FBP_COUNT],
                })
            },
            |(core_called, _)| {
                **core_called = true;
                Ok(())
            },
            |(_, volt_called)| {
                **volt_called = true;
                Ok(())
            },
        );
        assert_eq!(outcome, TeardownOutcome::MclkNotAtP8);
        assert!(!core_called && !volt_called);
        assert!(clk_ch && volt_ch);
    }

    /// Runs the teardown last resort and returns the outcome with the steps it took.
    fn teardown(
        transport_failed: bool,
        retry_mclk: bool,
        mclk: Result<(), NvStatus>,
        at_p8: bool,
        core: Result<(), NvStatus>,
        voltage: Result<(), NvStatus>,
    ) -> (TeardownOutcome, [&'static str; 5], usize, bool, bool) {
        teardown_from(
            transport_failed,
            retry_mclk,
            true,
            mclk,
            at_p8,
            core,
            voltage,
        )
    }

    /// As `teardown`, with the P0 reading that gates the script replay given explicitly.
    fn teardown_from(
        transport_failed: bool,
        retry_mclk: bool,
        at_p0: bool,
        mclk: Result<(), NvStatus>,
        at_p8: bool,
        core: Result<(), NvStatus>,
        voltage: Result<(), NvStatus>,
    ) -> (TeardownOutcome, [&'static str; 5], usize, bool, bool) {
        let mut events = [""; 5];
        let mut n = 0usize;
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let outcome = teardown_last_resort(
            &mut (&mut events, &mut n),
            gtx_scope(),
            TeardownFlags {
                transport_failed,
                retry_mclk,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
            },
            |(ev, len)| {
                ev[**len] = "phase";
                **len += 1;
                at_p0.then(test_p0_sample)
            },
            |(ev, len)| {
                ev[**len] = "mclk";
                **len += 1;
                mclk
            },
            |(ev, len)| {
                ev[**len] = "readback";
                **len += 1;
                at_p8.then(test_p8_sample)
            },
            |(ev, len)| {
                ev[**len] = "core";
                **len += 1;
                core
            },
            |(ev, len)| {
                ev[**len] = "voltage";
                **len += 1;
                voltage
            },
        );
        (outcome, events, n, clock_changed, voltage_changed)
    }

    #[test]
    fn teardown_lowers_the_rail_only_after_a_positive_p8_readback() {
        let (outcome, events, n, clock_changed, voltage_changed) =
            teardown(false, true, Ok(()), true, Ok(()), Ok(()));
        assert_eq!(outcome, TeardownOutcome::Restored);
        assert_eq!(
            &events[..n],
            &["phase", "mclk", "readback", "core", "voltage"]
        );
        assert!(!clock_changed && !voltage_changed);

        // DRAM was never taken to P0: no script, but the readback still decides.
        let (outcome, events, n, ..) = teardown(false, false, Ok(()), true, Ok(()), Ok(()));
        assert_eq!(outcome, TeardownOutcome::Restored);
        assert_eq!(&events[..n], &["readback", "core", "voltage"]);
    }

    #[test]
    fn teardown_leaves_the_rail_raised_when_mclk_is_not_shown_at_p8() {
        // The scripts fail again: no readback, no core, no voltage.
        let (outcome, events, n, clock_changed, voltage_changed) =
            teardown(false, true, Err(NvStatus(0x65)), true, Ok(()), Ok(()));
        assert_eq!(outcome, TeardownOutcome::MclkRestoreFailed(NvStatus(0x65)));
        assert_eq!(&events[..n], &["phase", "mclk"]);
        assert!(clock_changed && voltage_changed);

        // The scripts report success but the clock does not read back at P8.
        let (outcome, events, n, clock_changed, voltage_changed) =
            teardown(false, true, Ok(()), false, Ok(()), Ok(()));
        assert_eq!(outcome, TeardownOutcome::MclkNotAtP8);
        assert_eq!(&events[..n], &["phase", "mclk", "readback"]);
        assert!(clock_changed && voltage_changed);

        // A poisoned transport can run neither the scripts nor the voltage request.
        let (outcome, _, n, clock_changed, voltage_changed) =
            teardown(true, true, Ok(()), true, Ok(()), Ok(()));
        assert_eq!(outcome, TeardownOutcome::TransportPoisoned);
        assert_eq!(n, 0);
        assert!(clock_changed && voltage_changed);
    }

    #[test]
    fn teardown_replays_the_scripts_only_from_a_positive_p0_readback() {
        // A restore that failed after SEQ3 left the flag set with DRAM already at P8: no
        // script runs and the P8 readback lets the rail down.
        let (outcome, events, n, clock_changed, voltage_changed) =
            teardown_from(false, true, false, Ok(()), true, Ok(()), Ok(()));
        assert_eq!(outcome, TeardownOutcome::Restored);
        assert_eq!(&events[..n], &["phase", "readback", "core", "voltage"]);
        assert!(!clock_changed && !voltage_changed);

        // The same failure with DRAM at P5 (or unreadable): no script, and the rail stays.
        let (outcome, events, n, clock_changed, voltage_changed) =
            teardown_from(false, true, false, Ok(()), false, Ok(()), Ok(()));
        assert_eq!(outcome, TeardownOutcome::MclkNotAtP8);
        assert_eq!(&events[..n], &["phase", "readback"]);
        assert!(clock_changed && voltage_changed);
    }

    #[test]
    fn p0_readback_is_positive_only_for_drampll_at_5508_mhz() {
        // P0 bundle of the trace.
        assert!(mclk_reads_p0(
            2,
            0x2003_0001,
            0x0005_3201,
            0x0e5f_1000,
            0x9801_0001,
            0x0001_1401,
            0x0002_0002
        ));
        // P8 and P5 on REFMPLL, and transitional or unset mux values.
        assert!(!mclk_reads_p0(
            1,
            0x2003_0001,
            0x0004_3b01,
            0x0667_1000,
            0x9801_0001,
            0x0001_1401,
            0x0002_0002
        ));
        assert!(!mclk_reads_p0(
            1,
            0x2003_0001,
            0x0002_3b01,
            0x0667_1000,
            0x9801_0001,
            0x0001_1401,
            0x0002_0002
        ));
        assert!(!mclk_reads_p0(
            3,
            0x2003_0001,
            0x0005_3201,
            0x0e5f_1000,
            0x9801_0001,
            0x0001_1401,
            0x0002_0002
        ));
        assert!(!mclk_reads_p0(
            0,
            0x2003_0001,
            0x0005_3201,
            0x0e5f_1000,
            0x9801_0001,
            0x0001_1401,
            0x0002_0002
        ));
        // DRAMPLL selected but not at the P0 frequency (N halved), or undecodable.
        assert!(!mclk_reads_p0(
            2,
            0x2003_0001,
            0x0005_3201,
            0x0e5f_1000,
            0x9801_0001,
            0x0001_0a01,
            0x0002_0002
        ));
        assert!(!mclk_reads_p0(
            2,
            0x2003_0001,
            0x0005_3201,
            0x0e5f_1000,
            0x9801_0001,
            0,
            0x0002_0002
        ));
        // Failed BAR0 reads in any of the four words.
        assert!(!mclk_reads_p0(
            0xbadf_1302,
            0x2003_0001,
            0x0005_3201,
            0x0e5f_1000,
            0x9801_0001,
            0x0001_1401,
            0x0002_0002
        ));
        assert!(!mclk_reads_p0(
            2,
            0x2003_0001,
            0xbadf_3201,
            0x0e5f_1000,
            0x9801_0001,
            0x0001_1401,
            0x0002_0002
        ));
        assert!(!mclk_reads_p0(
            2,
            0x2003_0001,
            0x0005_3201,
            0xffff_ffff,
            0x9801_0001,
            0x0001_1401,
            0x0002_0002
        ));
        assert!(!mclk_reads_p0(
            2,
            0x2003_0001,
            0x0005_3201,
            0x0e5f_1000,
            0x9801_0001,
            0xffff_ffff,
            0x0002_0002
        ));
    }

    #[test]
    fn teardown_reports_a_core_restore_failure_and_leaves_the_rail_raised() {
        // The baseline clocks were not confirmed, so the rail must not be lowered under them.
        let (outcome, events, n, clock_changed, voltage_changed) =
            teardown(false, false, Ok(()), true, Err(NvStatus(0x40)), Ok(()));
        assert_eq!(outcome, TeardownOutcome::CoreRestoreFailed(NvStatus(0x40)));
        assert_eq!(&events[..n], &["readback", "core"]);
        assert!(clock_changed && voltage_changed);
    }

    #[test]
    fn teardown_notes_are_distinct_per_outcome() {
        assert_eq!(TeardownOutcome::Restored.note(), 0);
        assert_eq!(TeardownOutcome::TransportPoisoned.note(), 0x1000_0000);
        assert_eq!(
            TeardownOutcome::MclkRestoreFailed(NvStatus(0x65)).note(),
            0x2000_0065
        );
        assert_eq!(TeardownOutcome::MclkNotAtP8.note(), 0x3000_0000);
        assert_eq!(
            TeardownOutcome::CoreRestoreFailed(NvStatus(0x40)).note(),
            0x4000_0040
        );
    }

    #[test]
    fn training_status_mask_follows_active_subpartitions() {
        for fbp in 0..FBP_COUNT {
            let expected = if fbp == 0 { 0x0c } else { 0x0f };
            assert_eq!(training_status_mask(0x3e, fbp), expected);
            assert_eq!(training_status_mask(0x3f, fbp), 0x0f);
            assert_eq!(training_status_mask(0x00, fbp), 0x0c);
        }
        // Out of range FBP indexes neither shift out of range nor claim a subpartition.
        assert_eq!(training_status_mask(0xff, FBP_COUNT), 0x0c);
        assert_eq!(training_status_mask(0xff, usize::MAX), 0x0c);
    }

    #[test]
    fn training_passed_rejects_pri_errors_and_keeps_a_real_zero() {
        // `0xbadf1100 & 0x0f == 0` and `& 0x0c == 0`: a mask test alone accepts it.
        for mask in [0x0f, 0x0c] {
            assert_eq!(
                training_passed(0xbadf_1100, mask),
                Err(NvStatus(0xffff)),
                "{mask:#x}"
            );
            assert_eq!(
                training_passed(0xffff_ffff, mask),
                Err(NvStatus(0xffff)),
                "{mask:#x}"
            );
            assert_eq!(training_passed(0, mask), Ok(true), "{mask:#x}");
            assert_eq!(training_passed(0x4, mask), Ok(false), "{mask:#x}");
        }
    }

    #[test]
    fn checked_sample_rejects_pri_error_rmw_inputs() {
        for word in [0xbadf_1100, 0xffff_ffff] {
            assert_eq!(checked_sample(word), Err(NvStatus(0xffff)), "{word:#x}");
        }
        // Traced FBPA `0x900050` and pad-cal samples, plus a real zero.
        for word in [0xff00_44f9, 0xff00_50fd, 0x5555_d4eb, 0x3333_e3e3, 0] {
            assert_eq!(checked_sample(word), Ok(word), "{word:#x}");
        }
    }

    #[test]
    fn scope_refusal_skips_mclk_and_other_errors_propagate() {
        assert_eq!(mclk_scope_decision(Ok(0x3e)), Ok(Some(0x3e)));
        assert_eq!(mclk_scope_decision(Err(NvStatus::NOT_SUPPORTED)), Ok(None));
        assert_eq!(
            mclk_scope_decision(Err(NvStatus(0x40))),
            Err(NvStatus(0x40))
        );
    }

    #[test]
    fn untouched_failure_does_not_latch_and_touched_failure_does() {
        let mut failed = false;
        assert_eq!(
            settle_mclk_operation::<()>(false, &mut failed, Err(NvStatus::NOT_SUPPORTED)),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert!(!failed);
        assert_eq!(settle_mclk_operation(true, &mut failed, Ok(7)), Ok(7));
        assert!(!failed);
        assert_eq!(
            settle_mclk_operation::<()>(true, &mut failed, Err(NvStatus(0x65))),
            Err(NvStatus(0x65))
        );
        assert!(failed);
        // The latch is sticky: a later success or untouched failure does not clear it.
        assert_eq!(settle_mclk_operation(false, &mut failed, Ok(())), Ok(()));
        assert!(failed);
    }

    #[test]
    fn failed_at_default_clocks_stays_false_when_mclk_latched_or_active() {
        // Read-only PMU transport failure at boot defaults disables runtime clock control.
        let base = DefaultClockState {
            transport_failed: true,
            ..DefaultClockState::default()
        };
        assert!(failed_at_default_clocks(base));
        assert!(!failed_at_default_clocks(DefaultClockState {
            transport_failed: false,
            ..base
        }));
        assert!(!failed_at_default_clocks(DefaultClockState {
            clock_changed: true,
            ..base
        }));
        assert!(!failed_at_default_clocks(DefaultClockState {
            voltage_changed: true,
            ..base
        }));

        // Failed mode-2 probe: touched hardware, transport failed, core clock/voltage untouched,
        // MCLK latched. Must return false so the caller keeps clock_available=true and the 1 Hz
        // tick armed.
        let mut mclk_restore_failed = false;
        let _ = settle_mclk_operation::<()>(true, &mut mclk_restore_failed, Err(NvStatus(0x65)));
        assert!(mclk_restore_failed);
        assert!(!failed_at_default_clocks(DefaultClockState {
            mclk_restore_failed,
            ..base
        }));

        // Active P0 memory clock is also not at default clocks.
        assert!(!failed_at_default_clocks(DefaultClockState {
            mclk_p0_active: true,
            ..base
        }));

        // A successful mode-2 probe leaves DRAM at P8 unlatched; a later read-only transport
        // failure is still at default clocks.
        let mut clean_latch = false;
        assert_eq!(
            settle_mclk_operation(true, &mut clean_latch, Ok(())),
            Ok(())
        );
        assert!(!clean_latch);
        assert!(failed_at_default_clocks(DefaultClockState {
            mclk_restore_failed: clean_latch,
            ..base
        }));
    }

    /// The boost path: scope refusal before the rail moves, then a restore that must run.
    #[test]
    fn refused_board_keeps_core_and_voltage_restorable() {
        let mut failed = false;
        let refused_probe = ScopeProbe {
            pci_id: 0x1b00, // unsupported Titan X Pascal
            ..IN_SCOPE
        };
        let validated_scope = ValidatedMclkScope::from_probe(&refused_probe).ok();
        assert!(validated_scope.is_none());
        let scope_decision = mclk_scope_decision(Err(NvStatus::NOT_SUPPORTED));
        assert_eq!(scope_decision, Ok(None));
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let mut raised = true;
        let mut mclk_calls = 0u32;
        let mut sample_calls = 0u32;
        let mut restore_calls = 0u32;
        let res = restore_mclk_clock_and_voltage(
            &mut (&mut mclk_calls, &mut sample_calls, &mut restore_calls),
            validated_scope,
            false,
            RestoreFlags {
                mclk_restore_failed: &mut failed,
                mclk_p0_active: &mut false,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
                raised: &mut raised,
            },
            |(m, _, _)| {
                **m += 1;
                Err(NvStatus(0x65))
            },
            |(_, s, _)| {
                **s += 1;
                Some(test_p8_sample())
            },
            |(_, _, r)| {
                **r += 1;
                Ok(())
            },
            |(_, _, r)| {
                **r += 1;
                Ok(())
            },
        );
        assert_eq!(res, Ok(()));
        assert_eq!((mclk_calls, sample_calls, restore_calls), (0, 0, 2));
        assert!(!failed && !clock_changed && !voltage_changed && !raised);

        // Missing scope while mclk_p0_active is true must fail closed without invoking any callback.
        let mut active = true;
        let mut failed2 = false;
        let mut clk2 = true;
        let mut volt2 = true;
        let mut raised2 = true;
        let mut counts2 = (0u32, 0u32, 0u32);
        let err = restore_mclk_clock_and_voltage(
            &mut counts2,
            None,
            false,
            RestoreFlags {
                mclk_restore_failed: &mut failed2,
                mclk_p0_active: &mut active,
                clock_changed: &mut clk2,
                voltage_changed: &mut volt2,
                raised: &mut raised2,
            },
            |c| {
                c.0 += 1;
                Ok(())
            },
            |c| {
                c.1 += 1;
                Some(test_p8_sample())
            },
            |c| {
                c.2 += 1;
                Ok(())
            },
            |c| {
                c.2 += 1;
                Ok(())
            },
        );
        assert_eq!(err, Err(NvStatus(0x40)));
        assert!(failed2 && active && clk2 && volt2 && !raised2);
        assert_eq!(counts2, (0, 0, 0));

        // Post-SEQ PRI error word 0xbadf_1100 (low nibble 0, passes 0x0f/0x0c SEQ poll mask)
        // must still be rejected by restore_mclk_clock_and_voltage via sample_p8 so the rail stays safe.
        let mut active3 = true;
        let mut failed3 = false;
        let mut clk3 = true;
        let mut volt3 = true;
        let mut raised3 = true;
        let mut counts3 = (0u32, 0u32, 0u32);
        let pri_err = restore_mclk_clock_and_voltage(
            &mut counts3,
            Some(gtx_scope()),
            false,
            RestoreFlags {
                mclk_restore_failed: &mut failed3,
                mclk_p0_active: &mut active3,
                clock_changed: &mut clk3,
                voltage_changed: &mut volt3,
                raised: &mut raised3,
            },
            |c| {
                c.0 += 1;
                Ok(())
            },
            |_| {
                let mut sample = test_p8_sample();
                sample.training_status[2] = 0xbadf_1100;
                Some(sample)
            },
            |c| {
                c.1 += 1;
                Ok(())
            },
            |c| {
                c.2 += 1;
                Ok(())
            },
        );
        assert_eq!(pri_err, Err(NvStatus(0x40)));
        assert!(failed3 && active3 && clk3 && volt3 && !raised3);
        assert_eq!(counts3, (1, 0, 0));

        // Nonzero PLL numerator truncating below 1 kHz returns None rather than Some(0).
        assert_eq!(drampll_khz(1, 0x003f_01ff), None);
        assert_eq!(refmpll_khz(0x003f_01ff, 0x8000), None);
    }

    #[test]
    fn restore_fail_closed_latches_and_skips_core_and_voltage() {
        let mut events = [""; 8];
        let mut n = 0usize;
        let mut failed = false;
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let mut raised = true;

        let res = restore_mclk_clock_and_voltage(
            &mut (&mut events, &mut n),
            Some(gtx_scope()),
            false,
            RestoreFlags {
                mclk_restore_failed: &mut failed,
                mclk_p0_active: &mut true,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
                raised: &mut raised,
            },
            |(ev, len)| {
                ev[**len] = "mclk";
                **len += 1;
                Err(NvStatus(0x65))
            },
            |_| Some(test_p8_sample()),
            |(ev, len)| {
                ev[**len] = "core";
                **len += 1;
                Ok(())
            },
            |(ev, len)| {
                ev[**len] = "voltage";
                **len += 1;
                Ok(())
            },
        );
        assert_eq!(res, Err(NvStatus(0x65)));
        assert!(failed);
        assert!(clock_changed && voltage_changed);
        assert_eq!(&events[..n], &["mclk"]);

        for _ in 0..3 {
            let replay = restore_mclk_clock_and_voltage(
                &mut (&mut events, &mut n),
                Some(gtx_scope()),
                false,
                RestoreFlags {
                    mclk_restore_failed: &mut failed,
                    mclk_p0_active: &mut true,
                    clock_changed: &mut clock_changed,
                    voltage_changed: &mut voltage_changed,
                    raised: &mut raised,
                },
                |(ev, len)| {
                    ev[**len] = "mclk";
                    **len += 1;
                    Ok(())
                },
                |_| Some(test_p8_sample()),
                |(ev, len)| {
                    ev[**len] = "core";
                    **len += 1;
                    Ok(())
                },
                |(ev, len)| {
                    ev[**len] = "voltage";
                    **len += 1;
                    Ok(())
                },
            );
            assert_eq!(replay, Err(NvStatus(0x40)));
        }
        assert_eq!(&events[..n], &["mclk"]);
    }

    #[test]
    fn restore_refuses_when_transport_poisoned() {
        let mut touched = false;
        let mut failed = false;
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let mut raised = true;
        let res = restore_mclk_clock_and_voltage(
            &mut touched,
            Some(gtx_scope()),
            true,
            RestoreFlags {
                mclk_restore_failed: &mut failed,
                mclk_p0_active: &mut true,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
                raised: &mut raised,
            },
            |t| {
                *t = true;
                Ok(())
            },
            |t| {
                *t = true;
                Some(test_p8_sample())
            },
            |t| {
                *t = true;
                Ok(())
            },
            |t| {
                *t = true;
                Ok(())
            },
        );
        assert_eq!(res, Err(NvStatus(0x40)));
        assert!(failed);
        assert!(!touched);
    }

    /// With DRAM at P8 a poisoned transport must not latch or pre-empt the restore attempts.
    #[test]
    fn poisoned_transport_with_mclk_at_p8_keeps_the_plain_restore() {
        let mut failed = false;
        let mut raised = true;
        let mut calls = 0u32;

        let mut clock_changed = false;
        let mut voltage_changed = false;
        let idle = restore_mclk_clock_and_voltage(
            &mut calls,
            Some(gtx_scope()),
            true,
            RestoreFlags {
                mclk_restore_failed: &mut failed,
                mclk_p0_active: &mut false,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
                raised: &mut raised,
            },
            |_| Err(NvStatus(0x65)),
            |_| None,
            |_| Err(NvStatus(0x65)),
            |_| Err(NvStatus(0x65)),
        );
        assert_eq!(idle, Ok(()));
        assert!(!failed && raised);

        clock_changed = true;
        voltage_changed = true;
        let res = restore_mclk_clock_and_voltage(
            &mut calls,
            Some(gtx_scope()),
            true,
            RestoreFlags {
                mclk_restore_failed: &mut failed,
                mclk_p0_active: &mut false,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
                raised: &mut raised,
            },
            |_| Ok(()),
            |_| Some(test_p8_sample()),
            |calls| {
                *calls += 1;
                Err(NvStatus(0x40))
            },
            |calls| {
                *calls += 1;
                Err(NvStatus(0x40))
            },
        );
        assert_eq!(res, Err(NvStatus(0x40)));
        // The failed clock restore stops the restore before the rail.
        assert_eq!(calls, 1);
        assert!(!failed && !raised && clock_changed && voltage_changed);
    }

    #[test]
    fn restore_success_orders_mclk_core_then_voltage() {
        let mut events = [""; 4];
        let mut n = 0usize;
        let mut failed = false;
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let mut raised = true;
        let res = restore_mclk_clock_and_voltage(
            &mut (&mut events, &mut n),
            Some(gtx_scope()),
            false,
            RestoreFlags {
                mclk_restore_failed: &mut failed,
                mclk_p0_active: &mut true,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
                raised: &mut raised,
            },
            |(ev, len)| {
                ev[**len] = "mclk";
                **len += 1;
                Ok(())
            },
            |_| Some(test_p8_sample()),
            |(ev, len)| {
                ev[**len] = "core";
                **len += 1;
                Ok(())
            },
            |(ev, len)| {
                ev[**len] = "voltage";
                **len += 1;
                Ok(())
            },
        );
        assert_eq!(res, Ok(()));
        assert!(!failed && !clock_changed && !voltage_changed && !raised);
        assert_eq!(&events[..n], &["mclk", "core", "voltage"]);

        // Regression: when MCLK restore succeeds (clearing mclk_p0_active) and core-clock
        // restore fails, retrying with the same caller flags must NOT replay MCLK restore
        // against DRAM already at P8, and must finish core + voltage restore.
        let mut mclk_p0_active = true;
        let mut failed2 = false;
        let mut clk2 = true;
        let mut volt2 = true;
        let mut raised2 = true;
        let mut mclk_calls = 0u32;
        let mut core_calls = 0u32;
        let mut volt_calls = 0u32;
        let err = restore_mclk_clock_and_voltage(
            &mut (&mut mclk_calls, &mut core_calls, &mut volt_calls),
            Some(gtx_scope()),
            false,
            RestoreFlags {
                mclk_restore_failed: &mut failed2,
                mclk_p0_active: &mut mclk_p0_active,
                clock_changed: &mut clk2,
                voltage_changed: &mut volt2,
                raised: &mut raised2,
            },
            |(m, _, _)| {
                **m += 1;
                Ok(())
            },
            |_| Some(test_p8_sample()),
            |(_, c, _)| {
                **c += 1;
                Err(NvStatus(0x40))
            },
            |(_, _, v)| {
                **v += 1;
                Ok(())
            },
        );
        assert_eq!(err, Err(NvStatus(0x40)));
        assert!(!failed2 && !mclk_p0_active && clk2 && volt2 && !raised2);
        assert_eq!((mclk_calls, core_calls, volt_calls), (1, 1, 0));

        let retry = restore_mclk_clock_and_voltage(
            &mut (&mut mclk_calls, &mut core_calls, &mut volt_calls),
            Some(gtx_scope()),
            false,
            RestoreFlags {
                mclk_restore_failed: &mut failed2,
                mclk_p0_active: &mut mclk_p0_active,
                clock_changed: &mut clk2,
                voltage_changed: &mut volt2,
                raised: &mut raised2,
            },
            |(m, _, _)| {
                **m += 1;
                Ok(())
            },
            |_| Some(test_p8_sample()),
            |(_, c, _)| {
                **c += 1;
                Ok(())
            },
            |(_, _, v)| {
                **v += 1;
                Ok(())
            },
        );
        assert_eq!(retry, Ok(()));
        assert!(!failed2 && !mclk_p0_active && !clk2 && !volt2 && !raised2);
        assert_eq!((mclk_calls, core_calls, volt_calls), (1, 2, 1));

        // Regression: PMU script returns Ok(()), but post-script P8 recovery verification fails
        // (e.g. DRAM still at P5 or fb_running=false): must latch mclk_restore_failed, leave
        // mclk_p0_active set, and refuse to lower core clocks or logic rail.
        let mut p0_3 = true;
        let mut failed3 = false;
        let mut clk3 = true;
        let mut volt3 = true;
        let mut raised3 = true;
        let mut counts3 = (0u32, 0u32, 0u32);
        let unverified = restore_mclk_clock_and_voltage(
            &mut counts3,
            Some(gtx_scope()),
            false,
            RestoreFlags {
                mclk_restore_failed: &mut failed3,
                mclk_p0_active: &mut p0_3,
                clock_changed: &mut clk3,
                voltage_changed: &mut volt3,
                raised: &mut raised3,
            },
            |c| {
                c.0 += 1;
                Ok(())
            },
            |_| None,
            |c| {
                c.1 += 1;
                Ok(())
            },
            |c| {
                c.2 += 1;
                Ok(())
            },
        );
        assert_eq!(unverified, Err(NvStatus(0x40)));
        assert!(failed3 && p0_3 && clk3 && volt3 && !raised3);
        assert_eq!(counts3, (1, 0, 0));
    }

    #[test]
    fn gp102_teardown_resets_falcon_after_default_clock_pmu_death_when_readback_passes() {
        let mut mclk_restore_failed = false;
        let mut clock_changed = false;
        let mut voltage_changed = false;
        let mut raised = false;
        assert!(failed_at_default_clocks(DefaultClockState {
            transport_failed: true,
            clock_changed,
            voltage_changed,
            mclk_p0_active: false,
            mclk_restore_failed,
        }));

        // Default-clock PMU death: restore succeeds without issuing any PMU request.
        let mut restore_calls = 0u32;
        let restored = restore_mclk_clock_and_voltage(
            &mut restore_calls,
            Some(gtx_scope()),
            true,
            RestoreFlags {
                mclk_restore_failed: &mut mclk_restore_failed,
                mclk_p0_active: &mut false,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
                raised: &mut raised,
            },
            |c| {
                *c += 1;
                Err(NvStatus(0x40))
            },
            |c| {
                *c += 1;
                Some(test_p8_sample())
            },
            |c| {
                *c += 1;
                Err(NvStatus(0x40))
            },
            |c| {
                *c += 1;
                Err(NvStatus(0x40))
            },
        );
        assert_eq!(restored, Ok(()));
        assert_eq!(restore_calls, 0);
        assert!(!mclk_restore_failed);

        // Passing readback (clocks, VID, safe P8 MCLK) reaches ResetOnStop without calling
        // set_vfe_active(false) on the poisoned FBQ.
        let mut events = [""; 4];
        let mut n = 0usize;
        let mut status = TransportStatus {
            failed: true,
            unretired_reply: false,
        };
        let stop = finish_gp102_teardown(
            &mut (&mut events, &mut n, &mut status),
            restored,
            |(_, _, st)| **st,
            |(ev, len, _)| {
                ev[**len] = "vfe";
                **len += 1;
                Err(NvStatus(0x40))
            },
            |(ev, len, _)| {
                ev[**len] = "readback";
                **len += 1;
                assert!(mclk_reads_p8(
                    1,
                    0x2003_0001,
                    0x0004_3b01,
                    0x0667_1000,
                    0x0002_0002
                ));
                Ok(())
            },
        );
        assert_eq!(stop, Ok(TeardownStop::ResetOnStop));
        assert_eq!(&events[..n], &["readback"]);

        // A failed readback (e.g. MCLK not at P8, FLL/VID mismatch, or BAR0 I/O error)
        // must never be bypassed.
        for readback_err in [NvStatus(0x40), NvStatus(0xffff)] {
            let mut n = 0usize;
            let stop = finish_gp102_teardown(
                &mut (&mut events, &mut n, &mut status),
                Ok(()),
                |(_, _, st)| **st,
                |(ev, len, _)| {
                    ev[**len] = "vfe";
                    **len += 1;
                    Err(NvStatus(0x40))
                },
                |(ev, len, _)| {
                    ev[**len] = "readback";
                    **len += 1;
                    Err(readback_err)
                },
            );
            assert_eq!(stop, Err(readback_err));
            assert_eq!(&events[..n], &["readback"]);
        }
    }

    #[test]
    fn gp102_teardown_mirrors_gp107_for_vfe_and_restore_failures() {
        let mut events = [""; 4];

        // Healthy transport: VFE disable succeeds -> clean detach, no extra readback.
        let mut n = 0usize;
        let mut st = TransportStatus::default();
        let stop = finish_gp102_teardown(
            &mut (&mut events, &mut n, &mut st),
            Ok(()),
            |(_, _, st)| **st,
            |(ev, len, _)| {
                ev[**len] = "vfe";
                **len += 1;
                Ok(())
            },
            |(ev, len, _)| {
                ev[**len] = "readback";
                **len += 1;
                Ok(())
            },
        );
        assert_eq!(stop, Ok(TeardownStop::Detach));
        assert_eq!(&events[..n], &["vfe"]);

        // VFE disable poisons transport or leaves an unretired reply -> readback decides.
        for after in [
            TransportStatus {
                failed: true,
                unretired_reply: false,
            },
            TransportStatus {
                failed: false,
                unretired_reply: true,
            },
        ] {
            let mut n = 0usize;
            let mut st = TransportStatus::default();
            let stop = finish_gp102_teardown(
                &mut (&mut events, &mut n, &mut st),
                Ok(()),
                |(_, _, st)| **st,
                |(ev, len, st)| {
                    ev[**len] = "vfe";
                    **len += 1;
                    **st = after;
                    Err(NvStatus(0x65))
                },
                |(ev, len, _)| {
                    ev[**len] = "readback";
                    **len += 1;
                    Ok(())
                },
            );
            assert_eq!(stop, Ok(TeardownStop::ResetOnStop));
            assert_eq!(&events[..n], &["vfe", "readback"]);

            let mut n = 0usize;
            let mut st = TransportStatus::default();
            let stop = finish_gp102_teardown(
                &mut (&mut events, &mut n, &mut st),
                Ok(()),
                |(_, _, st)| **st,
                |(ev, len, st)| {
                    ev[**len] = "vfe";
                    **len += 1;
                    **st = after;
                    Err(NvStatus(0x65))
                },
                |(ev, len, _)| {
                    ev[**len] = "readback";
                    **len += 1;
                    Err(NvStatus(0x40))
                },
            );
            assert_eq!(stop, Err(NvStatus(0x40)));
            assert_eq!(&events[..n], &["vfe", "readback"]);
        }

        // VFE disable fails over a healthy transport -> error propagates, no readback.
        let mut n = 0usize;
        let mut st = TransportStatus::default();
        let stop = finish_gp102_teardown(
            &mut (&mut events, &mut n, &mut st),
            Ok(()),
            |(_, _, st)| **st,
            |(ev, len, _)| {
                ev[**len] = "vfe";
                **len += 1;
                Err(NvStatus(0x22))
            },
            |(ev, len, _)| {
                ev[**len] = "readback";
                **len += 1;
                Ok(())
            },
        );
        assert_eq!(stop, Err(NvStatus(0x22)));
        assert_eq!(&events[..n], &["vfe"]);

        // Restore failed on a healthy transport -> error propagates, no VFE or readback.
        let mut n = 0usize;
        let mut st = TransportStatus::default();
        let stop = finish_gp102_teardown(
            &mut (&mut events, &mut n, &mut st),
            Err(NvStatus(0x65)),
            |(_, _, st)| **st,
            |(ev, len, _)| {
                ev[**len] = "vfe";
                **len += 1;
                Ok(())
            },
            |(ev, len, _)| {
                ev[**len] = "readback";
                **len += 1;
                Ok(())
            },
        );
        assert_eq!(stop, Err(NvStatus(0x65)));
        assert_eq!(n, 0);

        // Restore failed on an unusable transport (lost reply) -> skips VFE, readback decides.
        for before in [
            TransportStatus {
                failed: true,
                unretired_reply: false,
            },
            TransportStatus {
                failed: false,
                unretired_reply: true,
            },
        ] {
            let mut n = 0usize;
            let mut st = before;
            let stop = finish_gp102_teardown(
                &mut (&mut events, &mut n, &mut st),
                Err(NvStatus(0x65)),
                |(_, _, st)| **st,
                |(ev, len, _)| {
                    ev[**len] = "vfe";
                    **len += 1;
                    Ok(())
                },
                |(ev, len, _)| {
                    ev[**len] = "readback";
                    **len += 1;
                    Ok(())
                },
            );
            assert_eq!(stop, Ok(TeardownStop::ResetOnStop));
            assert_eq!(&events[..n], &["readback"]);

            let mut n = 0usize;
            let mut st = before;
            let stop = finish_gp102_teardown(
                &mut (&mut events, &mut n, &mut st),
                Err(NvStatus(0x65)),
                |(_, _, st)| **st,
                |(ev, len, _)| {
                    ev[**len] = "vfe";
                    **len += 1;
                    Ok(())
                },
                |(ev, len, _)| {
                    ev[**len] = "readback";
                    **len += 1;
                    Err(NvStatus(0x40))
                },
            );
            assert_eq!(stop, Err(NvStatus(0x40)));
            assert_eq!(&events[..n], &["readback"]);
        }

        // Unretired reply (not failed) after successful restore still lets VFE retire cleanly.
        let mut n = 0usize;
        let mut st = TransportStatus {
            failed: false,
            unretired_reply: true,
        };
        let stop = finish_gp102_teardown(
            &mut (&mut events, &mut n, &mut st),
            Ok(()),
            |(_, _, st)| **st,
            |(ev, len, st)| {
                ev[**len] = "vfe";
                **len += 1;
                st.unretired_reply = false;
                Ok(())
            },
            |(ev, len, _)| {
                ev[**len] = "readback";
                **len += 1;
                Ok(())
            },
        );
        assert_eq!(stop, Ok(TeardownStop::Detach));
        assert_eq!(&events[..n], &["vfe"]);

        // If unretired_reply persists (or transport becomes unusable) even when disable_vfe
        // returns Ok(()), teardown must still verify readback and require ResetOnStop.
        for readback in [Ok(()), Err(NvStatus(0x40))] {
            let mut n = 0usize;
            let mut st = TransportStatus {
                failed: false,
                unretired_reply: true,
            };
            let stop = finish_gp102_teardown(
                &mut (&mut events, &mut n, &mut st),
                Ok(()),
                |(_, _, st)| **st,
                |(ev, len, _)| {
                    ev[**len] = "vfe";
                    **len += 1;
                    Ok(())
                },
                |(ev, len, _)| {
                    ev[**len] = "readback";
                    **len += 1;
                    readback
                },
            );
            assert_eq!(
                stop,
                readback.map(|()| TeardownStop::ResetOnStop),
                "{readback:?}"
            );
            assert_eq!(&events[..n], &["vfe", "readback"]);
        }
    }

    #[test]
    fn decode_gp100_temp_valid_and_invalid() {
        assert_eq!(decode_gp100_temp_c(0x2000_2ce8), Some(44));
        assert_eq!(decode_gp100_temp_c(0x2000_5a00), Some(90));
        assert_eq!(decode_gp100_temp_c(0x2000_5b00), Some(91));
        assert_eq!(decode_gp100_temp_c(0x2000_7d00), Some(125));
        assert_eq!(decode_gp100_temp_c(0x2000_0000), Some(0)); // 0.0 C valid
        assert_eq!(decode_gp100_temp_c(0x2000_00e0), Some(0)); // +0.875 C rounds down to 0 C
        assert_eq!(decode_gp100_temp_c(0x4000_0000), Some(0)); // bit 30 validity also accepted
        assert_eq!(decode_gp100_temp_c(0x2001_ff00), Some(-1)); // -1.0 C signed S9.5
        assert_eq!(decode_gp100_temp_c(0x2001_f5c0), Some(-11)); // -10.25 C rounds down to -11 C
        assert_eq!(decode_gp100_temp_c(0x2001_d800), Some(-40)); // -40.0 C lower bound
        assert_eq!(decode_gp100_temp_c(0x2001_d7f8), None); // -40.03125 C below -40.0 C bound
        assert_eq!(decode_gp100_temp_c(0x2001_d700), None); // -41.0 C out of range
        assert_eq!(decode_gp100_temp_c(0x2000_7d08), None); // +125.03125 C above +125.0 C bound
        assert_eq!(decode_gp100_temp_c(0x2000_8000), None); // 128 C out of range
        assert_eq!(decode_gp100_temp_c(0x0000_2ce8), None); // valid bits [30:29] clear
        assert_eq!(decode_gp100_temp_c(0x0000_0000), None); // uninitialized zero word
        assert_eq!(decode_gp100_temp_c(0xbadf_0000), None);
        assert_eq!(decode_gp100_temp_c(u32::MAX), None);
    }

    #[test]
    fn thermal_guard_allows_cold_zero_and_subzero_readings() {
        let mut g = ThermalGuard::new();
        for temp in [Some(0), Some(-1), Some(-15), Some(-40)] {
            assert_eq!(g.step(temp, true, 0), ThermalAction::None);
            assert!(!g.is_latched());
            assert!(!g.p0_denied());
        }
        // Cold readings also satisfy cooldown after a soft step-down.
        for _ in 0..2 {
            assert_eq!(g.step(Some(90), true, 0), ThermalAction::None);
        }
        assert_eq!(g.step(Some(90), true, 0), ThermalAction::StepDownMclkP8);
        assert!(g.p0_denied());
        for _ in 0..29 {
            assert_eq!(g.step(Some(-5), false, 0), ThermalAction::None);
        }
        assert_eq!(g.step(Some(0), false, 0), ThermalAction::CooldownCleared);
        assert!(!g.p0_denied());
        assert!(!g.is_latched());

        // Out-of-range negative reading (< -40 C) passed directly to ThermalGuard must hard-latch
        // both during normal operation and during cooldown (never clearing P0 denial).
        let mut g_cold = ThermalGuard::new();
        assert_eq!(g_cold.step(Some(-41), true, 0), ThermalAction::HardLatch);
        assert!(g_cold.is_latched());
        assert!(g_cold.p0_denied());

        let mut g_cool = ThermalGuard::new();
        for _ in 0..3 {
            let _ = g_cool.step(Some(90), true, 0);
        }
        assert!(g_cool.p0_denied() && !g_cool.is_latched());
        assert_eq!(g_cool.step(Some(-41), false, 0), ThermalAction::HardLatch);
        assert!(g_cool.is_latched());
        assert!(g_cool.p0_denied());
    }

    #[test]
    fn thermal_guard_soft_stepdown_and_30s_cooldown_hysteresis() {
        let mut g = ThermalGuard::new();
        // Does not trip when MCLK is not at P0.
        for _ in 0..5 {
            assert_eq!(g.step(Some(90), false, 0), ThermalAction::None);
        }
        assert!(!g.p0_denied());

        // Streak resets if a sample drops below 90 C before 3 consecutive samples.
        assert_eq!(g.step(Some(90), true, 0), ThermalAction::None);
        assert_eq!(g.step(Some(90), true, 0), ThermalAction::None);
        assert_eq!(g.step(Some(89), true, 0), ThermalAction::None);
        assert_eq!(g.step(Some(90), true, 0), ThermalAction::None);
        assert_eq!(g.step(Some(90), true, 0), ThermalAction::None);
        assert_eq!(g.step(Some(90), true, 0), ThermalAction::StepDownMclkP8);
        assert!(g.p0_denied());
        assert!(!g.is_latched());

        // Cooldown requires 30 consecutive samples at <= 84 C; 85 C resets streak.
        for _ in 0..29 {
            assert_eq!(g.step(Some(84), false, 0), ThermalAction::None);
        }
        assert_eq!(g.step(Some(85), false, 0), ThermalAction::None);
        assert!(g.p0_denied());
        for _ in 0..29 {
            assert_eq!(g.step(Some(84), false, 0), ThermalAction::None);
        }
        assert_eq!(g.step(Some(84), false, 0), ThermalAction::CooldownCleared);
        assert!(!g.p0_denied());
    }

    #[test]
    fn thermal_guard_hard_latch_at_91c_and_invalid_sensor() {
        let mut g1 = ThermalGuard::new();
        assert_eq!(g1.step(Some(91), false, 0), ThermalAction::HardLatch);
        assert!(g1.is_latched());
        assert!(g1.p0_denied());
        // Never clears after cooldown.
        for _ in 0..60 {
            assert_eq!(g1.step(Some(40), false, 0), ThermalAction::None);
        }
        assert!(g1.is_latched());
        assert!(g1.p0_denied());

        let mut g2 = ThermalGuard::new();
        assert_eq!(g2.step(None, true, 0), ThermalAction::HardLatch);
        assert!(g2.is_latched());
        assert!(g2.p0_denied());
        assert_eq!(g2.step(Some(40), false, 0), ThermalAction::None);
    }

    #[test]
    fn thermal_guard_test_override_lowers_soft_trip_only() {
        let mut g = ThermalGuard::new();
        assert_eq!(ThermalGuard::thresholds(0), (90, 84));
        assert_eq!(ThermalGuard::thresholds(60), (60, 54));
        assert_eq!(ThermalGuard::thresholds(30), (30, 24));
        assert_eq!(ThermalGuard::thresholds(90), (90, 84));
        // Out of range: 6 would need a cooldown at 0 C, 95 lies behind the hard latch.
        for ignored in [1, 6, 29, 91, 95, u32::MAX] {
            assert_eq!(ThermalGuard::thresholds(ignored), (90, 84));
        }

        assert_eq!(g.step(Some(60), true, 60), ThermalAction::None);
        assert_eq!(g.step(Some(60), true, 60), ThermalAction::None);
        assert_eq!(g.step(Some(60), true, 60), ThermalAction::StepDownMclkP8);
        assert!(g.p0_denied() && !g.is_latched());

        // Clearing override back to 0 allows recovery at <= 84 C after 30 s.
        for _ in 0..29 {
            assert_eq!(g.step(Some(60), false, 0), ThermalAction::None);
        }
        assert_eq!(g.step(Some(60), false, 0), ThermalAction::CooldownCleared);
        assert!(!g.p0_denied());

        // 91 C hard latch still fires immediately under override.
        assert_eq!(g.step(Some(91), true, 60), ThermalAction::HardLatch);
        assert!(g.is_latched());
    }

    #[test]
    fn thermal_guard_override_change_does_not_finish_old_cooldown() {
        let mut g = ThermalGuard::new();
        let old_override = 60;
        let (old_stepdown, old_cooldown) = ThermalGuard::thresholds(old_override);
        for _ in 0..2 {
            assert_eq!(
                g.step(Some(old_stepdown as i32), true, old_override),
                ThermalAction::None
            );
        }
        assert_eq!(
            g.step(Some(old_stepdown as i32), true, old_override),
            ThermalAction::StepDownMclkP8
        );
        assert!(g.p0_denied() && !g.is_latched());

        // 29 samples at the old cooldown. The 30th at that pair would clear.
        for _ in 0..29 {
            assert_eq!(
                g.step(Some(old_cooldown as i32), false, old_override),
                ThermalAction::None
            );
        }
        assert!(g.p0_denied());

        // Raising the override moves cooldown 54 C -> 84 C. This sample is still
        // at or under the new cooldown, so a carried streak would clear the denial.
        let new_override = 90;
        let (_, new_cooldown) = ThermalGuard::thresholds(new_override);
        assert!(old_cooldown <= new_cooldown);
        assert_eq!(
            g.step(Some(old_cooldown as i32), false, new_override),
            ThermalAction::None
        );
        assert!(g.p0_denied());
        assert!(!g.is_latched());
    }

    #[test]
    fn thermal_guard_override_change_does_not_finish_old_stepdown() {
        let mut g = ThermalGuard::new();
        // Two samples at a 60 C override. A third at >= 60 C would step down.
        assert_eq!(g.step(Some(60), true, 60), ThermalAction::None);
        assert_eq!(g.step(Some(60), true, 60), ThermalAction::None);
        assert!(!g.p0_denied());

        // Change to 90 C. One sample at the new threshold must not step down.
        assert_eq!(g.step(Some(90), true, 90), ThermalAction::None);
        assert!(!g.p0_denied());
        assert!(!g.is_latched());

        // Alternating trip_override_c between 89 C and 90 C while continuously at 90 C must
        // NOT postpone the default 90 C soft-trip protection past 3 consecutive samples.
        let mut g2 = ThermalGuard::new();
        assert_eq!(g2.step(Some(90), true, 89), ThermalAction::None);
        assert_eq!(g2.step(Some(90), true, 90), ThermalAction::None);
        assert_eq!(g2.step(Some(90), true, 89), ThermalAction::StepDownMclkP8);
        assert!(g2.p0_denied());
    }

    /// Models the tick: the step-down and the restore are refused while an MCLK failure is
    /// latched, as `ClockHardware::restore_mclk_p8` and `restore` do.
    fn thermal_tick(
        g: &mut ThermalGuard,
        temp_c: Option<i32>,
        mclk_p0_active: bool,
        mclk_latched: &mut bool,
        step_down: Result<(), NvStatus>,
    ) -> bool {
        let action = g.sample(temp_c, mclk_p0_active, *mclk_latched, 0);
        let acted = match action {
            ThermalAction::StepDownMclkP8 | ThermalAction::HardLatch => {
                if *mclk_latched {
                    Err(NvStatus(0x40))
                } else {
                    if step_down.is_err() {
                        *mclk_latched = true;
                    }
                    step_down
                }
            }
            _ => Ok(()),
        };
        g.settle(action, acted, !mclk_p0_active && !*mclk_latched)
    }

    #[test]
    fn thermal_guard_requests_retirement_when_the_step_down_fails() {
        let mut g = ThermalGuard::new();
        let mut latched = false;
        assert!(!thermal_tick(&mut g, Some(90), true, &mut latched, Ok(())));
        assert!(!thermal_tick(&mut g, Some(90), true, &mut latched, Ok(())));
        let failed = Err(NvStatus(0x65));
        assert!(thermal_tick(&mut g, Some(90), true, &mut latched, failed));
        assert!(g.retirement_requested());

        // A step-down that works is not a reason to stop the runtime.
        let mut g = ThermalGuard::new();
        let mut latched = false;
        for _ in 0..3 {
            assert!(!thermal_tick(&mut g, Some(90), true, &mut latched, Ok(())));
        }
        assert!(g.p0_denied() && !g.retirement_requested());

        // Neither is a failed restore with the operating point already at the baseline.
        let mut g = ThermalGuard::new();
        let action = g.sample(Some(91), false, false, 0);
        assert_eq!(action, ThermalAction::HardLatch);
        assert!(!g.settle(action, Err(NvStatus(0x40)), true));
        assert!(!g.retirement_requested());
    }

    #[test]
    fn thermal_guard_stays_armed_while_an_mclk_failure_is_latched() {
        // Latched and cool: sampled every tick, never a retirement.
        let mut g = ThermalGuard::new();
        let mut latched = true;
        for _ in 0..120 {
            assert!(!thermal_tick(&mut g, Some(70), false, &mut latched, Ok(())));
        }
        assert!(!g.retirement_requested() && !g.p0_denied());

        // Latched, then a soft trip: the memory clock is unverified, so it counts as P0, and
        // the step-down the latch refuses becomes a retirement request.
        assert!(!thermal_tick(&mut g, Some(90), false, &mut latched, Ok(())));
        assert!(!thermal_tick(&mut g, Some(90), false, &mut latched, Ok(())));
        assert!(thermal_tick(&mut g, Some(90), false, &mut latched, Ok(())));
        assert!(g.retirement_requested());
        // The request is made once and stays.
        assert!(!thermal_tick(&mut g, Some(91), false, &mut latched, Ok(())));
        assert!(g.retirement_requested() && g.is_latched());

        // Latched, then the 91 C hard latch (or an unreadable sensor) directly.
        for temp_c in [Some(91), None] {
            let mut g = ThermalGuard::new();
            let mut latched = true;
            assert!(thermal_tick(&mut g, temp_c, false, &mut latched, Ok(())));
            assert!(g.retirement_requested() && g.is_latched());
        }
    }

    #[test]
    fn thermal_guard_hard_latch_survives_restart_while_cooldown_resets() {
        // 1) Soft trip + partial cooldown: does not set the per-GPU hard latch, so a
        // runtime restart resets p0_denied, over-limit streak, and cooldown counters.
        let mut gpu_hard_latched = false;
        let mut g = ThermalGuard::from_persisted_latch(gpu_hard_latched);
        for _ in 0..2 {
            assert_eq!(g.sample(Some(90), true, false, 0), ThermalAction::None);
        }
        assert_eq!(
            g.sample(Some(90), true, false, 0),
            ThermalAction::StepDownMclkP8
        );
        assert!(g.p0_denied() && !g.is_latched());
        assert!(!gpu_hard_latched);
        // Partial cooldown (10 of 30 samples) before a runtime restart.
        for _ in 0..10 {
            assert_eq!(g.sample(Some(84), false, false, 0), ThermalAction::None);
        }
        assert!(g.p0_denied());

        // Simulated restart (e.g. suspend/resume): new ThermalGuard from per-GPU latch.
        let mut g = ThermalGuard::from_persisted_latch(gpu_hard_latched);
        assert!(!g.is_latched());
        assert!(!g.p0_denied());
        assert!(!g.retirement_requested());
        // Over-limit streak also started fresh (2 samples do not trip, 3rd does).
        assert_eq!(g.sample(Some(90), true, false, 0), ThermalAction::None);
        assert_eq!(g.sample(Some(90), true, false, 0), ThermalAction::None);
        assert_eq!(
            g.sample(Some(90), true, false, 0),
            ThermalAction::StepDownMclkP8
        );
        // Cooldown requires the full 30 samples, not 20 leftover from the prior runtime.
        for _ in 0..29 {
            assert_eq!(g.sample(Some(84), false, false, 0), ThermalAction::None);
        }
        assert_eq!(
            g.sample(Some(84), false, false, 0),
            ThermalAction::CooldownCleared
        );

        // 2) Partial over-limit streak before restart resets to 0.
        assert_eq!(g.sample(Some(90), true, false, 0), ThermalAction::None);
        assert_eq!(g.sample(Some(90), true, false, 0), ThermalAction::None);
        let mut g = ThermalGuard::from_persisted_latch(gpu_hard_latched);
        assert_eq!(g.sample(Some(90), true, false, 0), ThermalAction::None);
        assert_eq!(g.sample(Some(90), true, false, 0), ThermalAction::None);
        assert!(!g.p0_denied());

        // 3) Hard latch (both 91 C and invalid sensor) survives a runtime restart, while
        // the old runtime's retirement request does not carry over.
        for trigger in [Some(91), None] {
            gpu_hard_latched = false;
            let mut g = ThermalGuard::from_persisted_latch(gpu_hard_latched);
            let action = g.sample(trigger, true, false, 0);
            assert_eq!(action, ThermalAction::HardLatch);
            if action == ThermalAction::HardLatch {
                gpu_hard_latched = true;
            }
            assert!(g.settle(action, Err(NvStatus(0x40)), false));
            assert!(g.retirement_requested() && g.is_latched());

            // Simulated restart (suspend/resume or post-retirement restart).
            let mut g = ThermalGuard::from_persisted_latch(gpu_hard_latched);
            assert!(g.is_latched());
            assert!(g.p0_denied());
            assert!(!g.retirement_requested());
            // At baseline (P8, unlatched MCLK): never clears after cooldown and never re-emits HardLatch.
            for _ in 0..60 {
                assert_eq!(g.sample(Some(40), false, false, 0), ThermalAction::None);
            }
            assert_eq!(g.sample(Some(91), false, false, 0), ThermalAction::None);
            assert_eq!(g.sample(None, false, false, 0), ThermalAction::None);
            assert!(g.is_latched() && g.p0_denied() && !g.retirement_requested());

            // With active OR MCLK-failure-latched state after a persisted hard-latch restart,
            // sustained 90 C must still emit StepDownMclkP8 after 3 samples (and never clear
            // the persisted latch on cooldown), and >=91 C / None must emit HardLatch.
            for (active, latched_mclk) in [(true, false), (false, true)] {
                let mut g90 = ThermalGuard::from_persisted_latch(true);
                assert_eq!(
                    g90.sample(Some(90), active, latched_mclk, 0),
                    ThermalAction::None
                );
                assert_eq!(
                    g90.sample(Some(90), active, latched_mclk, 0),
                    ThermalAction::None
                );
                assert_eq!(
                    g90.sample(Some(90), active, latched_mclk, 0),
                    ThermalAction::StepDownMclkP8
                );
                // Even if step-down succeeds and temperature drops, persisted latch never clears.
                assert!(!g90.settle(ThermalAction::StepDownMclkP8, Ok(()), false));
                for _ in 0..60 {
                    assert_eq!(g90.sample(Some(40), false, false, 0), ThermalAction::None);
                }
                assert!(g90.is_latched() && g90.p0_denied());
            }

            let action2 = g.sample(trigger, false, true, 0);
            assert_eq!(action2, ThermalAction::HardLatch);
            assert!(g.settle(action2, Err(NvStatus(0x40)), false));
            assert!(g.retirement_requested() && g.is_latched() && g.p0_denied());
            assert_eq!(g.sample(Some(91), true, true, 0), ThermalAction::None);
        }
    }

    #[test]
    fn thermal_guard_keeps_p0_denied_across_cooldown_after_failed_soft_stepdown() {
        let mut g = ThermalGuard::new();
        assert_eq!(g.step(Some(90), true, 0), ThermalAction::None);
        assert_eq!(g.step(Some(90), true, 0), ThermalAction::None);
        let action = g.step(Some(90), true, 0);
        assert_eq!(action, ThermalAction::StepDownMclkP8);
        assert!(g.settle(action, Err(NvStatus(0x40)), false));
        assert!(g.retirement_requested());
        assert!(g.p0_denied());
        for _ in 0..(THERMAL_COOLDOWN_SAMPLES + 5) {
            assert_eq!(g.step(Some(84), false, 0), ThermalAction::None);
            assert!(g.retirement_requested());
            assert!(g.p0_denied());
        }

        // If a soft step-down succeeded (entering cooldown with p0_denied=true) and a later
        // MCLK failure latches during cooldown, 3 samples at 90 C with mclk_latched=true must
        // still trigger StepDownMclkP8 so settle() can request retirement.
        let mut g2 = ThermalGuard::new();
        assert_eq!(g2.sample(Some(90), true, false, 0), ThermalAction::None);
        assert_eq!(g2.sample(Some(90), true, false, 0), ThermalAction::None);
        let first = g2.sample(Some(90), true, false, 0);
        assert_eq!(first, ThermalAction::StepDownMclkP8);
        assert!(!g2.settle(first, Ok(()), false));
        assert!(g2.p0_denied() && !g2.retirement_requested());
        // Partial cooldown at 80 C, then MCLK latches and temperature rises to 90 C.
        assert_eq!(g2.sample(Some(80), false, false, 0), ThermalAction::None);
        assert_eq!(g2.sample(Some(90), false, true, 0), ThermalAction::None);
        assert_eq!(g2.sample(Some(90), false, true, 0), ThermalAction::None);
        let second = g2.sample(Some(90), false, true, 0);
        assert_eq!(second, ThermalAction::StepDownMclkP8);
        assert!(g2.settle(second, Err(NvStatus(0x40)), false));
        assert!(g2.retirement_requested() && g2.p0_denied());
    }

    #[test]
    fn tesla_p40_scope_and_clocks_and_scripts() {
        let p40 = ScopeProbe {
            boot0: 0x1320_00a1,
            pci_id: PCI_ID_TESLA_P40,
            strap: 0,
            fbp_count: 6,
            fuse_subp0: 0,
            fuse_fbpa: 0,
            fuse_fbp: 0,
        };
        assert_eq!(gp102_strap0_scope(&p40), Some(0x3f));
        assert_eq!(
            profile_for_pci_id(PCI_ID_TESLA_P40),
            Some(MclkProfile::TeslaP40)
        );
        assert_eq!(
            profile_for_pci_id(PCI_ID_GTX_1080_TI),
            Some(MclkProfile::Gtx1080Ti)
        );
        // Unsupported GP102 boards (e.g. P102-100 0x1b07) and bus/PRI errors fail closed.
        for bad in [0x1b07_10de, 0x0000_0000, u32::MAX, 0xbadf_5040] {
            assert_eq!(profile_for_pci_id(bad), None, "{bad:#x}");
        }
        // Wrong subp0 layout on P40 is refused with Layout.
        let bad_p40 = ScopeProbe {
            fuse_subp0: 1,
            ..p40
        };
        assert_eq!(gp102_scope(&bad_p40), Err(ScopeRefusal::Layout));
        // P40 P0 3615 MHz decode (REFMPLL 278.1 MHz * DRAMPLL 13 = 3615.3 MHz).
        assert_eq!(
            mclk_khz(2, 0x0005_3301, 0xf969_0000, P40_DRAMPLL_COEFF_P0),
            Some(3_615_300)
        );
        assert!(mclk_reads_p0_for(
            MclkProfile::TeslaP40,
            2,
            0x2003_0001,
            0x0005_3301,
            0xf969_0000,
            0x9801_0001,
            P40_DRAMPLL_COEFF_P0,
            0x0002_0002
        ));
        assert!(!mclk_reads_p0_for(
            MclkProfile::Gtx1080Ti,
            2,
            0x2003_0001,
            0x0005_3301,
            0xf969_0000,
            0x9801_0001,
            P40_DRAMPLL_COEFF_P0,
            0x0002_0002
        ));
        // Verify all P40 SEQ scripts fit SEQ_MAX_WORDS, end with EXIT (0x0002_0016),
        // omit profiler opcode 0x34, and emit the exact trace-derived GPIO, PLL, and
        // 6-FBP training register sequences.
        let has_write = |words: &[u32], reg: u32, val: u32| -> bool {
            words.windows(2).any(|w| w[0] == reg && w[1] == val)
        };
        let poll_count = |words: &[u32], reg: u32, mask: u32| -> usize {
            words
                .windows(5)
                .filter(|w| {
                    w[0] == 0x0002_0001 && w[1] == reg && w[2] == 0x0003_0015 && w[3] == mask
                })
                .count()
        };
        let fnv1a64 = |words: &[u32]| -> u64 {
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for &w in words {
                for b in w.to_le_bytes() {
                    h ^= u64::from(b);
                    h = h.wrapping_mul(0x0100_0000_01b3);
                }
            }
            h
        };
        // Cross-profile safety: P40's active_subp0 (0x3f) must be rejected by GTX 1080 Ti builders,
        // and mclk_probe_profile preserves the validated profile.
        assert_eq!(
            mclk_probe_profile(&p40),
            Ok(Some((MclkProfile::TeslaP40, 0x3f)))
        );
        let mut buf = [0u32; SEQ_MAX_WORDS];
        assert_eq!(build_seq1_init_p8_raw(0x3f, &mut buf), None);
        assert_eq!(
            build_seq2_p8_to_p0_raw(
                0x3f,
                PAD_CAL_CFG_STOCK,
                0x3333_d4ea,
                0x3333_e3e3,
                DRAMPLL_COEFF_P0,
                MRS14_STOCK,
                &mut buf
            ),
            None
        );
        assert_eq!(build_seq3_p0_to_p5_raw(0x3f, 0, 0, &mut buf), None);
        assert_eq!(build_seq4_p5_to_p8_raw(0x3f, &mut buf), None);

        // Torn live_mclk_khz read across a concurrent P8<->P0 mux switch returns None.
        let mut mux_reads = 0u32;
        assert_eq!(
            live_mclk_khz(|reg| match reg {
                0x0013_73f0 => {
                    mux_reads += 1;
                    Some(if mux_reads == 1 { 1 } else { 2 })
                }
                0x0013_2024 => Some(0x0004_3b01),
                0x0013_2034 => Some(0x0667_1000),
                0x0013_2020 => Some(0x2003_0001),
                0x0013_2000 => Some(0x9801_0001),
                0x0013_7390 => Some(0x0002_0002),
                0x0013_2004 => Some(P40_DRAMPLL_COEFF_P0),
                _ => None,
            }),
            None
        );

        // SEQ1 init (cold P8 calibration): bit-identical to stock 580.178.04 P40 trace burst 0.
        let n1 = build_p40_seq1_init_p8(p40_scope(), &mut buf).unwrap();
        let s1 = &buf[..n1];
        validate_seq_stream(s1);
        assert_eq!(n1, 176);
        assert_eq!(fnv1a64(s1), 0xf376_a683_43dd_ff17);
        assert_eq!(&s1[0..3], &[0x0003_0020, 1, 0]);
        assert!(has_write(s1, 0x009a_0200, 0x02cf_9000));
        assert!(has_write(s1, 0x0013_73f4, 0x0001_0000));

        // SEQ2 P8->P0 (cold): bit-identical to stock 580.178.04 P40 trace burst 1,
        // including FBVDDQ GPIO raise, REFMPLL/DRAMPLL programming, and BOTH 6-FBP training passes.
        let n2_cold =
            build_p40_seq2_p8_to_p0(p40_scope(), 0x0001_0801, 0x0000_0111, &mut buf).unwrap();
        let s2_cold = &buf[..n2_cold];
        validate_seq_stream(s2_cold);
        assert_eq!(n2_cold, 316);
        assert_eq!(fnv1a64(s2_cold), 0x6dd4_8059_660a_dbda);
        assert!(has_write(s2_cold, 0x0000_d638, 0x0000_6000));
        assert!(has_write(s2_cold, 0x0000_d604, 0x0000_0001));
        assert!(has_write(s2_cold, 0x0013_2024, 0x0005_3301));
        assert!(has_write(s2_cold, 0x0013_2034, 0xf969_0000));
        assert!(has_write(s2_cold, 0x0013_2004, P40_DRAMPLL_COEFF_P0));
        assert!(has_write(s2_cold, 0x0013_73f0, 0x0000_0002));
        for fbp in 0..FBP_COUNT as u32 {
            assert_eq!(
                poll_count(s2_cold, 0x0090_0974 + fbp * FBP_STRIDE, 0x0f),
                2,
                "FBP {fbp} must be polled in both GDDR5 training passes"
            );
        }

        // SEQ2 P8->P0 (warm): bit-identical to stock 580.178.04 P40 trace bursts 4 & 7.
        let n2_warm =
            build_p40_seq2_p8_to_p0(p40_scope(), P40_DRAMPLL_COEFF_P0, 0x0000_1111, &mut buf)
                .unwrap();
        let s2_warm = &buf[..n2_warm];
        validate_seq_stream(s2_warm);
        assert_eq!(n2_warm, 312);
        assert_eq!(fnv1a64(s2_warm), 0x1a2f_bc4e_2ad8_9b2f);

        assert!(!has_write(s2_warm, 0x0013_2004, P40_DRAMPLL_COEFF_P0));
        assert!(has_write(s2_warm, 0x0000_d638, 0x0000_6000));
        for fbp in 0..FBP_COUNT as u32 {
            assert_eq!(
                poll_count(s2_warm, 0x0090_0974 + fbp * FBP_STRIDE, 0x0f),
                2,
                "warm SEQ2 FBP {fbp} must be polled in both training passes"
            );
        }

        // Cover the other two (warm_f4, dram_coeff_matches) combinations:
        // (a) cold mux (0x111) + matching DRAMPLL coeff -> omits 0x132004 write (314 words, no 0x1000 bit)
        let n2_cold_match =
            build_p40_seq2_p8_to_p0(p40_scope(), P40_DRAMPLL_COEFF_P0, 0x0000_0111, &mut buf)
                .unwrap();
        let s2_cm = &buf[..n2_cold_match];
        validate_seq_stream(s2_cm);
        assert_eq!(n2_cold_match, 314);
        assert!(!has_write(s2_cm, 0x0013_2004, P40_DRAMPLL_COEFF_P0));
        assert!(has_write(s2_cm, 0x0013_73f4, 0x0001_0111));
        // (b) warm mux (0x1111) + mismatched DRAMPLL coeff -> includes 0x132004 write (314 words, 0x1000 bit set)
        let n2_warm_mismatch =
            build_p40_seq2_p8_to_p0(p40_scope(), 0x0001_0801, 0x0000_1111, &mut buf).unwrap();
        let s2_wm = &buf[..n2_warm_mismatch];
        validate_seq_stream(s2_wm);
        assert_eq!(n2_warm_mismatch, 314);
        assert!(has_write(s2_wm, 0x0013_2004, P40_DRAMPLL_COEFF_P0));
        assert!(has_write(s2_wm, 0x0013_73f4, 0x0001_1111));

        // SEQ3 P0->P8: bit-identical to stock 580.178.04 P40 trace bursts 2, 5, and 8.
        let n3 = build_p40_seq3_p0_to_p8(p40_scope(), &mut buf).unwrap();
        let s3 = &buf[..n3];
        validate_seq_stream(s3);
        assert_eq!(n3, 261);
        assert_eq!(fnv1a64(s3), 0x2a9f_9104_d17f_a139);
        assert!(has_write(s3, 0x0000_d638, 0x0000_3000));
        assert!(has_write(s3, 0x0000_d604, 0x0000_0001));
        assert!(has_write(s3, 0x0013_73f4, 0x0000_1111));
        assert_eq!(
            fbpa_050_rmw_for(MclkProfile::TeslaP40, 0xff10_04f9, true),
            0xff10_10f9
        );
        assert_eq!(
            fbpa_050_rmw_for(MclkProfile::TeslaP40, 0xff10_10f9, false),
            0xff10_04f9
        );
    }

    #[test]
    fn live_mclk_khz_rejects_torn_p5_to_p8_with_unchanged_mux() {
        let mut ref_reads = 0usize;
        let sample = live_mclk_khz(|reg| match reg {
            0x0013_73f0 => Some(1), // mux stays on REFMPLL throughout P5 -> P8
            0x0013_2024 => {
                ref_reads += 1;
                Some(if ref_reads == 1 {
                    0x0002_3b01
                } else {
                    0x0004_3b01
                })
            }
            0x0013_2034 => Some(0x0667_1000),
            0x0013_2020 => Some(0x2003_0001),
            0x0013_2000 => Some(0x9801_0001),
            0x0013_7390 => Some(0x0002_0002),
            0x0013_2004 => Some(DRAMPLL_COEFF_P0),
            _ => None,
        });
        assert_eq!(sample, None);
    }

    #[test]
    fn seq_builders_reject_pri_error_register_samples() {
        let mut buf = [0u32; SEQ_MAX_WORDS];
        for bad in [u32::MAX, 0xbad0_0000, 0xbadf_1100] {
            assert_eq!(
                build_seq2_p8_to_p0(
                    gtx_scope(),
                    bad,
                    0x1111_0000,
                    0x2222_0000,
                    DRAMPLL_COEFF_P0,
                    0,
                    &mut buf
                ),
                None
            );
            assert_eq!(
                build_seq2_p8_to_p0(
                    gtx_scope(),
                    0,
                    bad,
                    0x2222_0000,
                    DRAMPLL_COEFF_P0,
                    0,
                    &mut buf
                ),
                None
            );
            assert_eq!(
                build_seq2_p8_to_p0(
                    gtx_scope(),
                    0,
                    0x1111_0000,
                    bad,
                    DRAMPLL_COEFF_P0,
                    0,
                    &mut buf
                ),
                None
            );
            assert_eq!(
                build_seq2_p8_to_p0(gtx_scope(), 0, 0x1111_0000, 0x2222_0000, bad, 0, &mut buf),
                None
            );
            assert_eq!(
                build_seq2_p8_to_p0(
                    gtx_scope(),
                    0,
                    0x1111_0000,
                    0x2222_0000,
                    DRAMPLL_COEFF_P0,
                    bad,
                    &mut buf
                ),
                None
            );
            assert_eq!(
                build_seq3_p0_to_p5(gtx_scope(), bad, 0x2222_0000, &mut buf),
                None
            );
            assert_eq!(
                build_seq3_p0_to_p5(gtx_scope(), 0x1111_0000, bad, &mut buf),
                None
            );
            assert_eq!(
                build_p40_seq2_p8_to_p0(p40_scope(), bad, 0x0000_1111, &mut buf),
                None
            );
            assert_eq!(
                build_p40_seq2_p8_to_p0(p40_scope(), P40_DRAMPLL_COEFF_P0, bad, &mut buf),
                None
            );
        }
    }

    #[test]
    fn shadow_bank_init_tables_match_trace_digests() {
        let hash_table = |table: &[(u32, u32)]| -> u64 {
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            for &(reg, val) in table {
                h ^= u64::from(reg);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
                h ^= u64::from(val);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
            h
        };
        assert_eq!(FBIO_SHADOW_BANK_INIT.len(), 72);
        assert_eq!(P40_FBIO_SHADOW_BANK_INIT.len(), 72);
        assert_eq!(hash_table(&FBIO_SHADOW_BANK_INIT), 0xa760061e36596069);
        assert_eq!(hash_table(&P40_FBIO_SHADOW_BANK_INIT), 0x970b1e7674eb3677);
    }

    #[test]
    fn teardown_last_resort_handles_tesla_p40_p0_and_p8_predicates() {
        let p40_probe = ScopeProbe {
            pci_id: PCI_ID_TESLA_P40,
            fuse_subp0: 0,
            ..IN_SCOPE
        };
        // FbpTopology::decode and ValidatedMclkScope::from_probe must reject PRI errors
        // (such as fuse_subp0 = 0xbadf_1100 whose low 6 bits invert to 0x3f) and unsupported devices.
        let bad_subp0_probe = ScopeProbe {
            fuse_subp0: 0xbadf_1100,
            ..p40_probe
        };
        assert_eq!(FbpTopology::decode(&bad_subp0_probe), None);
        assert_eq!(
            ValidatedMclkScope::from_probe(&bad_subp0_probe),
            Err(ScopeRefusal::ReadFailed)
        );
        let unsupported_dev_probe = ScopeProbe {
            pci_id: 0x1b02_10de, // TITAN Xp (same 0x3f fuses as P40, unsupported PCI ID)
            ..p40_probe
        };
        assert_eq!(
            ValidatedMclkScope::from_probe(&unsupported_dev_probe),
            Err(ScopeRefusal::Device)
        );
        let p40_scope = ValidatedMclkScope::from_probe(&p40_probe).unwrap();
        let gtx_scope = ValidatedMclkScope::from_probe(&IN_SCOPE).unwrap();

        // 1. Complete P40 P0 -> P8 teardown from clean P0 script-entry state (fb_running = true).
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let mut at_p0 = true;
        let mut fb_running = true;
        let mut fbvddq = FBVDDQ_GPIO_P0;
        let mut fbpa_0200 = P40_FBPA_0200_P0_STEADY;
        let mut fbpa_0914 = [FBPA_0914_P0_STEADY; FBP_COUNT];
        let mut training = [0u32; FBP_COUNT];
        let mut restore_runs = 0u32;
        let outcome = teardown_last_resort(
            &mut (
                &mut at_p0,
                &mut fb_running,
                &mut fbvddq,
                &mut fbpa_0200,
                &mut fbpa_0914,
                &mut training,
                &mut restore_runs,
            ),
            p40_scope,
            TeardownFlags {
                transport_failed: false,
                retry_mclk: true,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
            },
            |(at_p0, fb_running, fbvddq, fbpa_0200, fbpa_0914, training, _)| {
                (**at_p0).then_some(P0EntrySample {
                    seq_rpc_reply: test_ok_seq_reply(),
                    seq_rpc_transport_completed: true,
                    fb_running: **fb_running,
                    mux_f0: 2,
                    ref_cfg: PLL_CFG_ENABLE,
                    ref_coeff: 0x0005_3301,
                    ref_sdm: 0xf969_0000,
                    dram_cfg: PLL_CFG_ENABLE,
                    dram_coeff: P40_DRAMPLL_COEFF_P0,
                    pll_status: PLL_STATUS_REFMPLL_LOCK | PLL_STATUS_DRAMPLL_LOCK,
                    fbvddq_gpio: **fbvddq,
                    fbpa_0200: **fbpa_0200,
                    fbpa_0910: **fbpa_0914,
                    fbpa_0914: **fbpa_0914,
                    training_status: **training,
                    gtx_p0_tail: None,
                })
            },
            |(at_p0, fb_running, fbvddq, fbpa_0200, fbpa_0914, training, runs)| {
                **runs += 1;
                **at_p0 = false;
                **fb_running = true;
                **fbvddq = FBVDDQ_GPIO_P8;
                **fbpa_0200 = P40_FBPA_0200_P8_COMPLETE;
                **fbpa_0914 = [0x880a_0000; FBP_COUNT];
                **training = [0u32; FBP_COUNT];
                Ok(())
            },
            |(at_p0, fb_running, fbvddq, fbpa_0200, _, training, _)| {
                let mux = if **at_p0 { 2 } else { 1 };
                Some(P8RecoverySample {
                    seq_rpc_reply: test_ok_seq_reply(),
                    seq_rpc_transport_completed: true,
                    fb_running: **fb_running,
                    mux_f0: mux,
                    ref_cfg: PLL_CFG_ENABLE,
                    ref_coeff: 0x0004_3b01,
                    ref_sdm: 0x0667_1000,
                    pll_status: PLL_STATUS_REFMPLL_LOCK,
                    fbvddq_gpio: **fbvddq,
                    fbpa_0200: **fbpa_0200,
                    training_status: **training,
                })
            },
            |_| Ok(()),
            |_| Ok(()),
        );
        assert_eq!(outcome, TeardownOutcome::Restored);
        assert_eq!(restore_runs, 1);
        assert!(!clock_changed && !voltage_changed);

        // 2. Regression: SEQ3 interrupted after fb_stop(true) (fb_running = false, exact P0 PLL
        //    + FBPA steady words still intact) OR after modifying 0x9a0200/0x9a0914 before PLL writes.
        //    Both GTX 1080 Ti and Tesla P40 must refuse replay.
        for (scope, ref_c, ref_s, dram_c, steady_0200) in [
            (
                p40_scope,
                0x0005_3301u32,
                0xf969_0000u32,
                P40_DRAMPLL_COEFF_P0,
                P40_FBPA_0200_P0_STEADY,
            ),
            (
                gtx_scope,
                0x0005_3201u32,
                0x0e5f_1000u32,
                DRAMPLL_COEFF_P0,
                GTX1080TI_FBPA_0200_P0_STEADY,
            ),
        ] {
            let mut fbp5_fail = [0u32; FBP_COUNT];
            fbp5_fail[5] = 0x0000_0004;
            for (fb_run, reg_fbvddq, reg_0200, reg_0914, reg_train) in [
                (
                    false,
                    FBVDDQ_GPIO_P0,
                    steady_0200,
                    [FBPA_0914_P0_STEADY; FBP_COUNT],
                    [0u32; FBP_COUNT],
                ),
                (
                    true,
                    FBVDDQ_GPIO_P8,
                    steady_0200,
                    [FBPA_0914_P0_STEADY; FBP_COUNT],
                    [0u32; FBP_COUNT],
                ),
                (
                    true,
                    0xbadf_1100,
                    steady_0200,
                    [FBPA_0914_P0_STEADY; FBP_COUNT],
                    [0u32; FBP_COUNT],
                ),
                (
                    true,
                    FBVDDQ_GPIO_P0,
                    0x1acf_1000,
                    [FBPA_0914_P0_STEADY; FBP_COUNT],
                    [0u32; FBP_COUNT],
                ),
                (
                    true,
                    FBVDDQ_GPIO_P0,
                    steady_0200,
                    [0x240c_0000; FBP_COUNT],
                    [0u32; FBP_COUNT],
                ),
                (
                    true,
                    FBVDDQ_GPIO_P0,
                    0xbadf_1100,
                    [FBPA_0914_P0_STEADY; FBP_COUNT],
                    [0u32; FBP_COUNT],
                ),
                (
                    true,
                    FBVDDQ_GPIO_P0,
                    steady_0200,
                    [FBPA_0914_P0_STEADY; FBP_COUNT],
                    fbp5_fail,
                ),
            ] {
                let mut clk_ch = true;
                let mut volt_ch = true;
                let mut replayed = false;
                let outcome = teardown_last_resort(
                    &mut replayed,
                    scope,
                    TeardownFlags {
                        transport_failed: false,
                        retry_mclk: true,
                        clock_changed: &mut clk_ch,
                        voltage_changed: &mut volt_ch,
                    },
                    |_| {
                        Some(P0EntrySample {
                            seq_rpc_reply: test_ok_seq_reply(),
                            seq_rpc_transport_completed: true,
                            fb_running: fb_run,
                            mux_f0: 2,
                            ref_cfg: PLL_CFG_ENABLE,
                            ref_coeff: ref_c,
                            ref_sdm: ref_s,
                            dram_cfg: PLL_CFG_ENABLE,
                            dram_coeff: dram_c,
                            pll_status: PLL_STATUS_REFMPLL_LOCK | PLL_STATUS_DRAMPLL_LOCK,
                            fbvddq_gpio: reg_fbvddq,
                            fbpa_0200: reg_0200,
                            fbpa_0910: reg_0914,
                            fbpa_0914: reg_0914,
                            training_status: reg_train,
                            gtx_p0_tail: Some(GTX1080TI_P0_TAIL_COMPLETE),
                        })
                    },
                    |replayed| {
                        *replayed = true;
                        Ok(())
                    },
                    |_| None,
                    |_| Ok(()),
                    |_| Ok(()),
                );
                assert_eq!(outcome, TeardownOutcome::MclkNotAtP8);
                assert!(!replayed);
                assert!(clk_ch && volt_ch);
            }
        }

        // 3. Regression: SEQ2 interrupted right after fb_stop(true) (fb_running = false, all P8
        //    registers still hold stale P8 completion values) on BOTH profiles, plus SEQ3 halted
        //    before FBVDDQ/fb_stop(false)/training or mismatched cross-profile 0x9a0200.
        for (scope, fb_run, fbvddq_state, reg_0200, training_state) in [
            (
                p40_scope,
                false,
                FBVDDQ_GPIO_P8,
                P40_FBPA_0200_P8_COMPLETE,
                [0u32; FBP_COUNT],
            ),
            (
                gtx_scope,
                false,
                FBVDDQ_GPIO_P8,
                GTX1080TI_FBPA_0200_P8_COMPLETE,
                [0u32; FBP_COUNT],
            ),
            (
                p40_scope,
                true,
                FBVDDQ_GPIO_P0,
                P40_FBPA_0200_P8_COMPLETE,
                [0u32; FBP_COUNT],
            ),
            (
                p40_scope,
                true,
                0xbadf_1100,
                P40_FBPA_0200_P8_COMPLETE,
                [0u32; FBP_COUNT],
            ),
            (
                p40_scope,
                true,
                FBVDDQ_GPIO_P8,
                0x02cf_9000,
                [0u32; FBP_COUNT],
            ),
            (
                p40_scope,
                true,
                FBVDDQ_GPIO_P8,
                0xbadf_1100,
                [0u32; FBP_COUNT],
            ),
            (
                p40_scope,
                true,
                FBVDDQ_GPIO_P8,
                GTX1080TI_FBPA_0200_P8_COMPLETE,
                [0u32; FBP_COUNT],
            ),
            (
                gtx_scope,
                true,
                FBVDDQ_GPIO_P8,
                P40_FBPA_0200_P8_COMPLETE,
                [0u32; FBP_COUNT],
            ),
            (
                p40_scope,
                true,
                FBVDDQ_GPIO_P8,
                P40_FBPA_0200_P8_COMPLETE,
                [0, 0, 0, 0, 0, 0x0000_0001],
            ),
            (
                p40_scope,
                true,
                FBVDDQ_GPIO_P8,
                P40_FBPA_0200_P8_COMPLETE,
                [0, 0, 0xbadf_1100, 0, 0, 0],
            ),
        ] {
            let mut clk_ch = true;
            let mut volt_ch = true;
            let mut core_called = false;
            let mut volt_called = false;
            let outcome = teardown_last_resort(
                &mut (&mut core_called, &mut volt_called),
                scope,
                TeardownFlags {
                    transport_failed: false,
                    retry_mclk: true,
                    clock_changed: &mut clk_ch,
                    voltage_changed: &mut volt_ch,
                },
                |_| None,
                |_| Ok(()),
                |_| {
                    Some(P8RecoverySample {
                        seq_rpc_reply: test_ok_seq_reply(),
                        seq_rpc_transport_completed: true,
                        fb_running: fb_run,
                        mux_f0: 1,
                        ref_cfg: PLL_CFG_ENABLE,
                        ref_coeff: 0x0004_3b01,
                        ref_sdm: 0x0667_1000,
                        pll_status: PLL_STATUS_REFMPLL_LOCK,
                        fbvddq_gpio: fbvddq_state,
                        fbpa_0200: reg_0200,
                        training_status: training_state,
                    })
                },
                |(core_called, _)| {
                    **core_called = true;
                    Ok(())
                },
                |(_, volt_called)| {
                    **volt_called = true;
                    Ok(())
                },
            );
            assert_eq!(outcome, TeardownOutcome::MclkNotAtP8);
            assert!(!core_called && !volt_called);
            assert!(clk_ch && volt_ch);
        }
        // Regression: GTX 1080 Ti SEQ2 stopped between fb_stop(false) and 0x0017_e298 = 0x1551_1554
        // (fb_running = true and PLL/FBVDDQ/training/0x9a0200/0x9a0914 match P0, but tail write never landed).
        let ok_reply = test_ok_seq_reply();
        for bad_tail in [None, Some(0x0000_0000), Some(0xbadf_1100)] {
            assert!(!mclk_p0_entry_ready(
                gtx_scope,
                &ok_reply,
                true,
                true,
                2,
                PLL_CFG_ENABLE,
                0x0005_3201,
                0x0e5f_1000,
                PLL_CFG_ENABLE,
                DRAMPLL_COEFF_P0,
                PLL_STATUS_REFMPLL_LOCK | PLL_STATUS_DRAMPLL_LOCK,
                FBVDDQ_GPIO_P0,
                GTX1080TI_FBPA_0200_P0_STEADY,
                [FBPA_0914_P0_STEADY; FBP_COUNT],
                [FBPA_0914_P0_STEADY; FBP_COUNT],
                [0u32; FBP_COUNT],
                bad_tail,
            ));
        }
        assert!(mclk_p0_entry_ready(
            gtx_scope,
            &ok_reply,
            true,
            true,
            2,
            PLL_CFG_ENABLE,
            0x0005_3201,
            0x0e5f_1000,
            PLL_CFG_ENABLE,
            DRAMPLL_COEFF_P0,
            PLL_STATUS_REFMPLL_LOCK | PLL_STATUS_DRAMPLL_LOCK,
            FBVDDQ_GPIO_P0,
            GTX1080TI_FBPA_0200_P0_STEADY,
            [FBPA_0914_P0_STEADY; FBP_COUNT],
            [FBPA_0914_P0_STEADY; FBP_COUNT],
            [0u32; FBP_COUNT],
            Some(GTX1080TI_P0_TAIL_COMPLETE),
        ));
        assert!(mclk_p8_recovery_complete(
            gtx_scope,
            &ok_reply,
            true,
            true,
            1,
            PLL_CFG_ENABLE,
            0x0004_3b01,
            0x0667_1000,
            PLL_STATUS_REFMPLL_LOCK,
            FBVDDQ_GPIO_P8,
            GTX1080TI_FBPA_0200_P8_COMPLETE,
            [0u32; FBP_COUNT],
        ));
    }
    #[test]
    fn live_mclk_khz_rejects_torn_p40_p0_to_p8_when_refmpll_changes_under_drampll_mux() {
        let mut sdm_reads = 0usize;
        let sample = live_mclk_khz(|reg| match reg {
            0x0013_73f0 => Some(2), // mux still on DRAMPLL while REFMPLL is reprogrammed
            0x0013_2024 => Some(0x0005_3301),
            0x0013_2034 => {
                sdm_reads += 1;
                Some(if sdm_reads == 1 {
                    0xf969_0000
                } else {
                    0x0667_1000
                })
            }
            0x0013_2020 => Some(0x2003_0001),
            0x0013_2000 => Some(0x9801_0001),
            0x0013_7390 => Some(0x0002_0002),
            0x0013_2004 => Some(P40_DRAMPLL_COEFF_P0),
            _ => None,
        });
        assert_eq!(sample, None);
    }

    #[test]
    fn live_mclk_khz_rejects_stable_intermediate_p40_p0_to_p8_bundle() {
        // Stable mid-SEQ3 P40 state: REFMPLL already at 405 MHz while mux_f0 is still 2 (DRAMPLL).
        let sample = live_mclk_khz(|reg| match reg {
            0x0013_73f0 => Some(2),
            0x0013_2024 => Some(0x0004_3b01),
            0x0013_2034 => Some(0x0667_1000),
            0x0013_2020 => Some(0x2003_0001),
            0x0013_2000 => Some(0x9801_0001),
            0x0013_7390 => Some(0x0002_0002),
            0x0013_2004 => Some(P40_DRAMPLL_COEFF_P0),
            _ => None,
        });
        assert_eq!(sample, None);
    }

    #[test]
    fn mid_seq3_p40_sdm_updated_bundle_is_rejected_by_telemetry_p0_predicate_and_teardown() {
        // Stable state between SEQ3 writing 0x132034=0x0667_1000 and 0x132024=0x0004_3b01:
        // mux_f0=2, ref_coeff=0x0005_3301, ref_sdm=0x0667_1000, dram_coeff=P40_DRAMPLL_COEFF_P0.
        let sample = live_mclk_khz(|reg| match reg {
            0x0013_73f0 => Some(2),
            0x0013_2024 => Some(0x0005_3301),
            0x0013_2034 => Some(0x0667_1000),
            0x0013_2020 => Some(0x2003_0001),
            0x0013_2000 => Some(0x9801_0001),
            0x0013_7390 => Some(0x0002_0002),
            0x0013_2004 => Some(P40_DRAMPLL_COEFF_P0),
            _ => None,
        });
        assert_eq!(sample, None);
        assert!(!mclk_reads_p0_for(
            MclkProfile::TeslaP40,
            2,
            0x2003_0001,
            0x0005_3301,
            0x0667_1000,
            0x9801_0001,
            P40_DRAMPLL_COEFF_P0,
            0x0002_0002
        ));
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let mut replay_called = false;
        let p40_scope = ValidatedMclkScope::from_probe(&ScopeProbe {
            pci_id: PCI_ID_TESLA_P40,
            fuse_subp0: 0,
            ..IN_SCOPE
        })
        .unwrap();
        let mut ctx = ();
        let outcome = teardown_last_resort(
            &mut ctx,
            p40_scope,
            TeardownFlags {
                transport_failed: false,
                retry_mclk: true,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
            },
            |_| {
                Some(P0EntrySample {
                    seq_rpc_reply: test_ok_seq_reply(),
                    seq_rpc_transport_completed: true,
                    fb_running: true,
                    mux_f0: 2,
                    ref_cfg: 0x2003_0001,
                    ref_coeff: 0x0005_3301,
                    ref_sdm: 0x0667_1000,
                    dram_cfg: 0x9801_0001,
                    dram_coeff: P40_DRAMPLL_COEFF_P0,
                    pll_status: 0x0002_0002,
                    fbvddq_gpio: FBVDDQ_GPIO_P0,
                    fbpa_0200: P40_FBPA_0200_P0_STEADY,
                    fbpa_0910: [FBPA_0914_P0_STEADY; FBP_COUNT],
                    fbpa_0914: [FBPA_0914_P0_STEADY; FBP_COUNT],
                    training_status: [0u32; FBP_COUNT],
                    gtx_p0_tail: None,
                })
            },
            |_| {
                replay_called = true;
                Ok(())
            },
            |_| {
                Some(P8RecoverySample {
                    seq_rpc_reply: test_ok_seq_reply(),
                    seq_rpc_transport_completed: true,
                    fb_running: true,
                    mux_f0: 2,
                    ref_cfg: 0x2003_0001,
                    ref_coeff: 0x0005_3301,
                    ref_sdm: 0x0667_1000,
                    pll_status: 0x0002_0002,
                    fbvddq_gpio: FBVDDQ_GPIO_P8,
                    fbpa_0200: P40_FBPA_0200_P8_COMPLETE,
                    training_status: [0u32; FBP_COUNT],
                })
            },
            |_| Ok(()),
            |_| Ok(()),
        );
        assert_eq!(outcome, TeardownOutcome::MclkNotAtP8);
        assert!(!replay_called);
        assert!(clock_changed && voltage_changed);
    }

    #[test]
    fn pll_enable_and_lock_are_required_for_p8_and_p0_readback() {
        assert!(mclk_reads_p8(
            1,
            0x2003_0001,
            0x0004_3b01,
            0x0667_1000,
            0x0002_0000
        ));
        assert!(!mclk_reads_p8(
            1,
            0x2003_0000,
            0x0004_3b01,
            0x0667_1000,
            0x0002_0000
        ));
        assert!(!mclk_reads_p8(
            1,
            0x2003_0001,
            0x0004_3b01,
            0x0667_1000,
            0x0000_0002
        ));
        assert!(!mclk_reads_p8(
            1,
            0xbadf_0001,
            0x0004_3b01,
            0x0667_1000,
            0x0002_0000
        ));
        assert!(!mclk_reads_p8(
            1,
            0x2003_0001,
            0x0004_3b01,
            0x0667_1000,
            0xffff_ffff
        ));

        for (profile, ref_coeff, ref_sdm, dram_coeff) in [
            (
                MclkProfile::Gtx1080Ti,
                0x0005_3201,
                0x0e5f_1000,
                DRAMPLL_COEFF_P0,
            ),
            (
                MclkProfile::TeslaP40,
                0x0005_3301,
                0xf969_0000,
                P40_DRAMPLL_COEFF_P0,
            ),
        ] {
            assert!(mclk_reads_p0_for(
                profile,
                2,
                0x2003_0001,
                ref_coeff,
                ref_sdm,
                0x9801_0001,
                dram_coeff,
                0x0002_0002
            ));
            assert!(!mclk_reads_p0_for(
                profile,
                2,
                0x2003_0001,
                ref_coeff,
                ref_sdm,
                0x9803_0002,
                dram_coeff,
                0x0002_0002
            ));
            assert!(!mclk_reads_p0_for(
                profile,
                2,
                0x2003_0001,
                ref_coeff,
                ref_sdm,
                0x9801_0001,
                dram_coeff,
                0x0002_0000
            ));
            assert!(!mclk_reads_p0_for(
                profile,
                2,
                0x2003_0000,
                ref_coeff,
                ref_sdm,
                0x9801_0001,
                dram_coeff,
                0x0002_0002
            ));
            assert!(!mclk_reads_p0_for(
                profile,
                2,
                0x2003_0001,
                ref_coeff,
                ref_sdm,
                0x9801_0001,
                dram_coeff,
                0x0000_0002
            ));
        }
    }

    #[test]
    fn live_mclk_khz_requires_both_pll_locks_in_same_verification_read() {
        let mut status_reads = 0usize;
        let sample = live_mclk_khz(|reg| match reg {
            0x0013_73f0 => Some(2),
            0x0013_2020 => Some(0x2003_0001),
            0x0013_2024 => Some(0x0005_3301),
            0x0013_2034 => Some(0xf969_0000),
            0x0013_2000 => Some(0x9801_0001),
            0x0013_2004 => Some(P40_DRAMPLL_COEFF_P0),
            0x0013_7390 => {
                status_reads += 1;
                Some(match status_reads {
                    1 => 0x0002_0002,
                    2 => 0x0002_0000, // REFMPLL locked only, DRAMPLL lost lock
                    _ => 0x0000_0002, // DRAMPLL locked only
                })
            }
            _ => None,
        });
        assert_eq!(sample, None);
        assert_eq!(
            mclk_khz(2, 0x0005_3301, 0xf969_0000, P40_DRAMPLL_COEFF_P0),
            Some(P40_MCLK_P0_DECODED_KHZ)
        );
        assert_eq!(P40_MCLK_P0_DECODED_KHZ.abs_diff(P40_MCLK_P0_KHZ), 300);
    }

    #[test]
    fn builders_reject_cross_profile_scopes_in_both_directions() {
        let mut buf = [0u32; SEQ_MAX_WORDS];
        let gtx = gtx_scope();
        let p40 = p40_scope();

        // GTX 1080 Ti scope must be refused by all Tesla P40 GDDR5 builders.
        assert_eq!(build_p40_seq1_init_p8(gtx, &mut buf), None);
        assert_eq!(
            build_p40_seq2_p8_to_p0(gtx, 0x0001_0801, 0x0000_0111, &mut buf),
            None
        );
        assert_eq!(
            build_p40_seq2_p8_to_p0(gtx, P40_DRAMPLL_COEFF_P0, 0x0000_1111, &mut buf),
            None
        );
        assert_eq!(build_p40_seq3_p0_to_p8(gtx, &mut buf), None);

        // Tesla P40 scope must be refused by all GTX 1080 Ti GDDR5X builders.
        assert_eq!(build_seq1_init_p8(p40, &mut buf), None);
        assert_eq!(
            build_seq2_p8_to_p0(
                p40,
                PAD_CAL_CFG_STOCK,
                0x5555_d4eb,
                0x5555_e4e4,
                DRAMPLL_COEFF_P0,
                MRS14_STOCK,
                &mut buf,
            ),
            None
        );
        assert_eq!(
            build_seq3_p0_to_p5(p40, 0x3333_d4ea, 0x3333_e3e3, &mut buf),
            None
        );
        assert_eq!(build_seq4_p5_to_p8(p40, &mut buf), None);
    }

    #[test]
    fn p0_entry_ready_checks_every_unicast_fbpa_0914_register() {
        let gtx = gtx_scope();
        let base = test_p0_sample();
        assert!(base.is_ready(gtx));
        for fbp in 0..FBP_COUNT {
            let mut dirty = base;
            dirty.fbpa_0914[fbp] = 0x240c_0000;
            assert!(
                !dirty.is_ready(gtx),
                "dirty unicast FBPA_0914 on FBP {fbp} must fail closed"
            );
            let mut fault = base;
            fault.fbpa_0914[fbp] = 0xbadf_0000;
            assert!(
                !fault.is_ready(gtx),
                "PRI fault on unicast FBPA_0914 FBP {fbp} must fail closed"
            );
        }
    }
}
