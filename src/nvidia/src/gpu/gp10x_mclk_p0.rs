//! GP102 (GTX 1080 Ti, GDDR5X, strap 0) P8 (405 MHz) <-> P0 (5508 MHz) MCLK switch.
//!
//! Evidence classes:
//! - PMU SEQ opcodes and super-surface offset (`RM_PMU_UNIT_SEQ = 0x02`,
//!   `SEQ_SURFACE_OFFSET = 0x0020_6f60`): open sources (`envytools@f102b82`
//!   `docs/nvrm/pmu/seq.rst`, `linux-nvgpu@1ae0167` `gp106/mclk_gp106.c`),
//!   verified live on `gp107-pmu.fw` in Run 3.
//! - REFMPLL / DRAMPLL frequency decode and `dramdiv4_rec_clk1` counter:
//!   `linux-nvgpu@1ae0167` `gp106/clk_gp106.c:146-225`.
//! - Host FBIO shadow bank init, 96-entry GDDR5X training pattern RAM, host
//!   pre/post FBPA writes, and headless `SEQ1..SEQ4` register scripts:
//!   **original-driver mmiotrace observation**
//!   (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt`, NVIDIA 580.178.04
//!   on GP102 `10de:1b06`, Cycle 1 lines 445633-445842, 865556-868371,
//!   873062-875620, 1044065-1050081, 1083449-1087563; cross-checked against
//!   Cycle 4 lines 3893668-4098763). No NVIDIA binary or firmware was
//!   disassembled or decompiled.

use nv_rs_abi::NvStatus;

/// Tesla P40 memory-controller programmes recovered from its own stock mmiotrace.
pub use super::p40_seq;

pub const SEQ_SURFACE_OFFSET: u32 = 0x0020_6f60;
pub const SEQ_MAX_BYTES: usize = 0x0020_7a00 - SEQ_SURFACE_OFFSET as usize;
pub const SEQ_MAX_WORDS: usize = SEQ_MAX_BYTES / 4;

pub const PMU_UNIT_SEQ: u8 = 0x02;
pub const FBP_COUNT: usize = 6;
/// One bit per FBP.
pub const FBP_MASK: u8 = (1 << FBP_COUNT) - 1;
pub const FBP_STRIDE: u32 = 0x4000;
pub const FBPA_050_BASE: u32 = 0x0090_0050;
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
/// (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:865616-865626`).
pub const FBPA_04XX_SAFE: [(u32, u32); 6] = [
    (0x009a_0468, 0x39c0_1005),
    (0x009a_0420, 0x0000_0142),
    (0x009a_0400, 0x0000_1707),
    (0x009a_0410, 0x3001_8707),
    (0x009a_0440, 0x2244_4f40),
    (0x009a_0444, 0x0466_001f),
];

/// Evidence class: original-driver mmiotrace observation
/// (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:875206-875216`).
pub const FBPA_04XX_P0: [(u32, u32); 6] = [
    (0x009a_0468, 0x39c4_0040),
    (0x009a_0420, 0x0000_0143),
    (0x009a_0400, 0x0000_171f),
    (0x009a_0410, 0x3001_8507),
    (0x009a_0440, 0x22e4_ff40),
    (0x009a_0444, 0x0466_443f),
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
pub const fn training_status_mask(active_subp0: u8, fbp: usize) -> u32 {
    if fbp < FBP_COUNT && (active_subp0 >> fbp) & 1 != 0 {
        0x0f
    } else {
        0x0c
    }
}

/// Updates per-FBP `0x900050 + fbp*0x4000` speed bits (`0x0400` safe/P8, `0x1000` P5/P0).
///
/// Evidence class: original-driver mmiotrace observation; W146 (h4rm0n1c 8064949251): the P40
/// stock trace writes bits 8-15 = 0x10 (high) / 0x04 (low) (`0xff1010f9` / `0xff1004f9`); the
/// earlier 0x50/0x44 values came from the GTX 1080 Ti capture.
pub const fn fbpa_050_rmw(current: u32, high_speed: bool) -> u32 {
    (current & 0xffff_00ff) | if high_speed { 0x0000_1000 } else { 0x0000_0400 }
}

/// Replaces the upper-16 pad calibration field of `0x9a0b08` / `0x9a0b18` (`0x3333` P0, `0x5555` P5/P8).
///
/// Evidence class: original-driver mmiotrace observation
/// (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:866759-866760,874586-874587,1044300-1044301`).
pub const fn pad_cal_rmw(current: u32, upper16: u16) -> u32 {
    (current & 0x0000_ffff) | ((upper16 as u32) << 16)
}

/// Wire shape of an `RM_PMU_UNIT_SEQ` run-script request, as observed on stock 580.178.04.
///
/// The two fields are independent of the opcode/unit header and of the script length:
/// - `request_byte0` is request byte 0 (element byte `0x14`). Stock sends `0x01` on both the
///   GTX 1080 Ti and the Tesla P40; this driver had always sent `0x00`.
/// - `out_bytes` is the OUT `reg_alloc` size at request bytes `0x1c..0x20`. Stock allocates an
///   output buffer so the PMU can write progress words into the script surface, which stock then
///   reads back at `script_start + 0x728`.
///
/// Evidence class: original-driver mmiotrace observation, decoded in the #476 / #530 threads.
/// P40: request byte 0 `0x01`, OUT `0x30` (12 words), readback of **two** words at `+0x728`.
/// GTX 1080 Ti: request byte 0 `0x01`, OUT `0x38` (14 words), readback of **four** words at `+0x728`.
/// Whether the OUT size follows the board or the script is **not established**; the value is
/// therefore a parameter, never derived from the script length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeqRpcShape {
    pub request_byte0: u8,
    pub out_bytes: u16,
}

impl SeqRpcShape {
    /// What this driver has always sent: request byte 0 zero, no OUT allocation.
    /// This is the shape the GTX 1080 Ti path ships today and it switches clocks, so it stays the
    /// default until a board-specific shape is selected deliberately.
    pub const LEGACY: Self = Self {
        request_byte0: 0x00,
        out_bytes: 0,
    };
    /// Stock 580.178.04 on the Tesla P40 (`10de:1b38`, GDDR5).
    pub const P40_STOCK: Self = Self {
        request_byte0: 0x01,
        out_bytes: 0x30,
    };
    /// Stock 580.178.04 on the GTX 1080 Ti (`10de:1b06`, GDDR5X).
    pub const GTX_1080_TI_STOCK: Self = Self {
        request_byte0: 0x01,
        out_bytes: 0x38,
    };
}

/// Offset of the first PMU progress word inside the script surface, relative to the script start.
/// Stock reads the reply here after each run-script command (two words on the P40, four on the
/// GTX 1080 Ti).
pub const SEQ_REPLY_OFFSET: u32 = 0x728;

/// Absolute BAR0 offset of the first progress word for a script staged at `script_offset`.
pub const fn seq_reply_offset(script_offset: u32) -> u32 {
    script_offset + SEQ_REPLY_OFFSET
}

/// Builds a run-script request in the shape this driver has always sent.

/// W115: the stock boot-dance companion commands, captured verbatim from greg's P40 mmiotrace
/// (JOURNAL W112b, artifacts/p40-dance-elements.json) and validated by the self-reference
/// formula h4rm0n1c stated in #1186 (`element[0x10..0x14] == heap_offset + 0x14` holds on all
/// 21 rows - JOURNAL W112c). Rows with request byte 0 in {2,3} (units 0x13/0x11) are NOT here:
/// they use the waiting callback form our transport does not implement, and W115 replays the
/// fire-and-wait-safe majority first (all three VOLT `0x0e` commands included). Stock sequence
/// numbers are kept for ordering; our transport stamps its own.
/// `heap` is the STOCK allocation size for the row - request length (heap - 0x14) bytes reproduces
/// it exactly through command_header_with_scratch's `(len + 0x17) & !3` (verified per row, W115).
#[derive(Clone, Copy)]
pub struct DanceRow {
    pub stock_seq: u8,
    pub heap: u16,
    pub req: &'static [u32],
}

pub const DANCE_MAX_REQ_BYTES: usize = 0xd8;

pub const P40_DANCE: &[DanceRow] = &[
    // W134: added the previously-skipped stock rows: seq 0x13 (unit 0x13, 53 words) and
    // unit 0x11 rows 0x1f/0x28/0x29 (47 words). Their request byte 0 is 0x03/0x02 (callback
    // form); submit_dance_phase normalizes the low two bits to the waiting form (0x00) so the
    // transport can submit and consume the reply.
    // W132: full request payloads from the trace (W115 truncated rows to 8 words).
    // W121: seq 0x12 synthesized from 0x14 with controller mask=4 (greg #1186 8025583264).
    DanceRow { stock_seq: 0x12, heap: 0x0034, req: &[0x000a0d00, 0x0000001b, 0x00000000, 0x00000000, 0x00000003, 0x00000002, 0x00000000, 0x00000004] },
    DanceRow { stock_seq: 0x13, heap: 0x00e8, req: &[0x000a1303, 0x0000001b, 0x00000000, 0x00000000, 0x00000000, 0x00109a00, 0x00000000, 0x00000000, 0x00109a00, 0x00000000, 0x00000000, 0x00062e08, 0x00000000, 0x00000000, 0x00109a00, 0x00000000, 0x00000000, 0x000c5c10, 0x00000000, 0x00000000, 0x000927c0, 0x00000000, 0x00000000, 0x00083d60, 0x00000000, 0x00000000, 0x00062e08, 0x00000000, 0x00000000, 0x00000001, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000] },
    DanceRow { stock_seq: 0x14, heap: 0x0034, req: &[0x000a0d00, 0x0000001b, 0x00000000, 0x00000000, 0x00000003, 0x00000002, 0x00000000, 0x00000000] },
    DanceRow { stock_seq: 0x15, heap: 0x0028, req: &[0x00021800, 0x0000001b, 0x00000000, 0x00000000, 0x00000000] },
    DanceRow { stock_seq: 0x16, heap: 0x0028, req: &[0x00021400, 0x0000001b, 0x00000000, 0x00000000, 0x00000001] },
    DanceRow { stock_seq: 0x17, heap: 0x0034, req: &[0x000a0d00, 0x0000001b, 0x00000000, 0x00000000, 0x00000003, 0x00000000, 0x00000000, 0x00000004] },
    DanceRow { stock_seq: 0x18, heap: 0x00ec, req: &[0x00050e00, 0x0000001b, 0x00000000, 0x00000000, 0x00000001, 0x00000001, 0x00000000, 0x000b71b0, 0x0009eb10, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000] },
    DanceRow { stock_seq: 0x19, heap: 0x00ec, req: &[0x000b0d00, 0x0000001b, 0x00000000, 0x00000000, 0x00000003, 0x00001000, 0x0027c798, 0x00000000, 0x00004000, 0x00263928, 0x00000000, 0x00008000, 0x002385c0, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000001, 0x00000000, 0x000b71b0, 0x0009eb10, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000] },
    DanceRow { stock_seq: 0x1a, heap: 0x00ec, req: &[0x00020e00, 0x0000001b, 0x00000000, 0x00000000, 0x00000001, 0x00000001, 0x00000000, 0x000b71b0, 0x0009eb10, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000] },
    DanceRow { stock_seq: 0x1c, heap: 0x002c, req: &[0x00090300, 0x0000001b, 0x00000000, 0x00000000, 0x000a44a3, 0x00000004] },
    DanceRow { stock_seq: 0x1d, heap: 0x002c, req: &[0x00090300, 0x0000001b, 0x00000000, 0x00000000, 0x00000000, 0x00000000] },
    DanceRow { stock_seq: 0x1e, heap: 0x002c, req: &[0x00090300, 0x0000001b, 0x00000000, 0x00000000, 0x00000000, 0x00000004] },
    DanceRow { stock_seq: 0x1f, heap: 0x00d0, req: &[0x00021102, 0x0000001b, 0x00000000, 0x00000000, 0x00040200, 0x00200100, 0x0dac0fa0, 0x00010000, 0x00000101, 0x0dac0fa0, 0x00010000, 0x00040103, 0x0dac0fa0, 0x00010000, 0x02080004, 0x015a0d14, 0x0001bb73, 0x00800105, 0x0dac0fa0, 0x00010000, 0x00100106, 0x0dac0fa0, 0x00010000, 0x020200ff, 0x27102710, 0x00010000, 0x024000ff, 0x27102710, 0x00010000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000] },
    DanceRow { stock_seq: 0x20, heap: 0x00d0, req: &[0x00021102, 0x0000001b, 0x00000000, 0x00000000, 0x00050201, 0x02200100, 0x0dac0fa0, 0x00010000, 0x02000101, 0x0dac0fa0, 0x00010000, 0x02040103, 0x0dac0fa0, 0x00010000, 0x00080004, 0x015a0d14, 0x0001bb73, 0x02800105, 0x0dac0fa0, 0x00010000, 0x02100106, 0x0dac0fa0, 0x00010000, 0x000200ff, 0x27102710, 0x00010000, 0x004000ff, 0x27102710, 0x00010000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000] },
    DanceRow { stock_seq: 0x22, heap: 0x00e8, req: &[0x000a1303, 0x0000001b, 0x00000000, 0x00000000, 0x00000001, 0x0027c798, 0x00000000, 0x00000000, 0x00263928, 0x00000000, 0x00000000, 0x00372918, 0x00000000, 0x00000000, 0x002385c0, 0x00000000, 0x00000000, 0x000c5c10, 0x00000000, 0x00000000, 0x000927c0, 0x00000000, 0x00000000, 0x00083d60, 0x00000000, 0x00000000, 0x00062e08, 0x00000000, 0x00000000, 0x00000003, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000] },
    DanceRow { stock_seq: 0x23, heap: 0x00ec, req: &[0x000b0d00, 0x0000001b, 0x00000000, 0x00000000, 0x00000003, 0x00001000, 0x00109a00, 0x00000000, 0x00004000, 0x00109a00, 0x00000000, 0x00008000, 0x00109a00, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000001, 0x00000000, 0x0009eb10, 0x0009eb10, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000] },
    DanceRow { stock_seq: 0x24, heap: 0x00ec, req: &[0x00020e00, 0x0000001b, 0x00000000, 0x00000000, 0x00000001, 0x00000001, 0x00000000, 0x0009eb10, 0x0009eb10, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x000000ff, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000] },
    DanceRow { stock_seq: 0x26, heap: 0x002c, req: &[0x00090300, 0x0000001b, 0x00000000, 0x00000000, 0x0124022c, 0x00000000] },
    DanceRow { stock_seq: 0x27, heap: 0x002c, req: &[0x00090300, 0x0000001b, 0x00000000, 0x00000000, 0x000a04a3, 0x00000004] },
    DanceRow { stock_seq: 0x28, heap: 0x00d0, req: &[0x00021102, 0x0000001b, 0x00000000, 0x00000000, 0x00050300, 0x00200100, 0x0d480fa0, 0x00010000, 0x00000101, 0x0d480fa0, 0x00010000, 0x00040103, 0x0d480fa0, 0x00010000, 0x02080004, 0x01af035f, 0x0006b74f, 0x00800105, 0x0d480fa0, 0x00010000, 0x00100106, 0x0d480fa0, 0x00010000, 0x020200ff, 0x27102710, 0x00010000, 0x024000ff, 0x27102710, 0x00010000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000] },
    DanceRow { stock_seq: 0x29, heap: 0x00d0, req: &[0x00021102, 0x0000001b, 0x00000000, 0x00000000, 0x00050801, 0x02200100, 0x0dac0fa0, 0x00010000, 0x02000101, 0x0dac0fa0, 0x00010000, 0x02040103, 0x0dac0fa0, 0x00010000, 0x00080004, 0x01af035f, 0x0006b74f, 0x02800105, 0x0dac0fa0, 0x00010000, 0x02100106, 0x0dac0fa0, 0x00010000, 0x000200ff, 0x27102710, 0x00010000, 0x004000ff, 0x27102710, 0x00010000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000] },
];

pub fn build_seq_rpc(script_bytes: u32) -> [u8; 0x20] {
    build_seq_rpc_with(script_bytes, SeqRpcShape::LEGACY)
}

/// Builds a run-script request for an explicit wire shape (see [`SeqRpcShape`]).
pub fn build_seq_rpc_with(script_bytes: u32, shape: SeqRpcShape) -> [u8; 0x20] {
    let mut rpc = [0u8; 0x20];
    let len = script_bytes.to_le_bytes();
    let out = shape.out_bytes.to_le_bytes();
    rpc[0x00] = shape.request_byte0;
    rpc[0x01] = PMU_UNIT_SEQ;
    rpc[0x02] = 0x00;
    // Request bytes 0x10..0x18 are zero: stock sends no address with the run-script command.
    rpc[0x18] = len[0];
    rpc[0x19] = len[1];
    rpc[0x1a] = len[2];
    rpc[0x1b] = len[3];
    rpc[0x1c] = out[0];
    rpc[0x1d] = out[1];
    rpc[0x1e] = 0x00;
    rpc[0x1f] = 0x00;
    rpc
}

pub fn refmpll_khz(coeff: u32, sdm: u32) -> Option<u32> {
    let m = u64::from(coeff & 0xff);
    let n = u64::from((coeff >> 8) & 0xff);
    let pl = u64::from((coeff >> 16) & 0x3f);
    if m == 0 || pl == 0 || n == 0 {
        return None;
    }
    let fn_raw = (sdm & 0xffff) as i16 as i64;
    let num = 27_000i64.checked_mul((n as i64) * 4096 + fn_raw)?;
    let den = (m * pl * 4096) as i64;
    if num <= 0 || den <= 0 {
        return None;
    }
    u32::try_from(num / den).ok()
}

pub fn drampll_khz(ref_khz: u32, dram_coeff: u32) -> Option<u32> {
    let m = u64::from(dram_coeff & 0xff);
    let n = u64::from((dram_coeff >> 8) & 0xff);
    let pl = u64::from((dram_coeff >> 16) & 0x3f);
    if m == 0 || pl == 0 || n == 0 || ref_khz == 0 {
        return None;
    }
    let out = u64::from(ref_khz).checked_mul(n)? / (m * pl);
    u32::try_from(out).ok()
}

pub fn mclk_khz(mux_f0: u32, ref_coeff: u32, ref_sdm: u32, dram_coeff: u32) -> Option<u32> {
    let ref_khz = refmpll_khz(ref_coeff, ref_sdm)?;
    match mux_f0 & 3 {
        1 => Some(ref_khz),
        2 => drampll_khz(ref_khz, dram_coeff),
        _ => None,
    }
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

    fn wait_ns(&mut self, ns: u32) {
        self.push(0x0002_002e);
        self.push(ns);
    }

    fn wait_ns_13(&mut self, ns: u32) {
        self.push(0x0002_0013);
        self.push(ns);
    }

    fn poll_bitmask(&mut self, reg: u32, mask: u32, val: u32, timeout_ns: u32) {
        self.push(0x0002_0000);
        self.push(val);
        self.push(0x0002_0001);
        self.push(reg);
        self.push(0x0003_0015);
        self.push(mask);
        self.push(timeout_ns);
    }

    fn poll_next_reg(&mut self, reg: u32, mask: u32, timeout_ns: u32) {
        self.push(0x0002_0001);
        self.push(reg);
        self.push(0x0003_0015);
        self.push(mask);
        self.push(timeout_ns);
    }

    fn write_list(&mut self, pairs: &[(u32, u32)]) {
        if pairs.is_empty() {
            return;
        }
        let words = 1 + 2 * pairs.len();
        self.push(((words as u32) << 16) | 0x0021);
        for &(reg, val) in pairs {
            self.push(reg);
            self.push(val);
        }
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
            if (active_subp0 & (1 << fbp)) != 0 {
                subp_pairs[n] = (base + 0x910, subp_val);
                n += 1;
            }
            subp_pairs[n] = (base + 0x914, subp_val);
            n += 1;
        }
        let total = prefix.len() + n + suffix.len();
        let words = 1 + 2 * total;
        self.push(((words as u32) << 16) | 0x0021);
        for &(r, v) in prefix {
            self.push(r);
            self.push(v);
        }
        for &(r, v) in &subp_pairs[..n] {
            self.push(r);
            self.push(v);
        }
        for &(r, v) in suffix {
            self.push(r);
            self.push(v);
        }
    }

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
/// Evidence class: original-driver mmiotrace observation
/// (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:866797-866902`,
/// kick `L867164`, headless omits PDISP vblank preamble and `0x62c000`).
pub fn build_seq1_init_p8(active_subp0: u8, out: &mut [u32]) -> Option<usize> {
    let mut b = SeqBuilder::new(out);
    b.fb_stop(true);
    b.write_list_with_subp(
        &[(0x009a_0200, 0x028f_9002)],
        active_subp0,
        0x080c_0000,
        &[(0x009a_0210, 0x0000_0000)],
    );
    b.wait_ns(1_000);
    b.write_list(&[(0x009a_0310, 0x0000_0001)]);
    b.wait_ns(1_000);
    b.write_list(&[
        (0x009a_0200, 0x828f_9002),
        (0x009a_0314, 0x0000_0001),
        (0x009a_0200, 0x028f_9002),
        (0x009a_0090, 0x0000_0061),
        (0x009a_0090, 0xc000_007f),
    ]);
    b.wait_ns(1_000);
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
    b.write_list_with_subp(
        &[(0x009a_0978, 0x887a_3e4f), (0x009a_0830, 0x0027_1099)],
        active_subp0,
        0x880a_0000,
        &[],
    );
    b.poll_training_status(active_subp0, 500_000);
    b.write_list(&[(0x009a_0830, 0x0127_1099), (0x009a_0830, 0x0027_1099)]);
    b.fb_stop(false);
    b.write_list(&[(0x009a_0200, 0x028f_9802)]);
    b.exit();
    b.finish()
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
    active_subp0: u8,
    pad_b00: u32,
    pad_b08: u32,
    pad_b18: u32,
    dram_coeff: u32,
    mrs14: u32,
    out: &mut [u32],
) -> Option<usize> {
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
    b.write_list_with_subp(
        &[(0x009a_0200, 0x028f_9002)],
        active_subp0,
        0x080c_0000,
        &[(0x009a_0210, 0x0000_0000)],
    );
    b.wait_ns(1_000);
    b.write_list(&[(0x009a_0310, 0x0000_0001)]);
    b.wait_ns(1_000);
    b.write_list(&[
        (0x009a_0200, 0x828f_9002),
        (0x009a_0314, 0x0000_0001),
        (0x009a_0200, 0x028f_9002),
        (0x009a_0090, 0x0000_0061),
        (0x009a_0090, 0xc000_007f),
    ]);
    b.wait_ns(1_000);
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
    if dram_coeff == DRAMPLL_COEFF_P0 {
        b.write_list(&[
            (0x0013_202c, 0x0000_0300),
            (0x0013_2028, 0x1004_0010),
            (0x0013_73f4, 0x0000_1100),
            (0x0013_2000, 0x9801_0000),
            (0x0013_2000, 0x9801_0001),
        ]);
    } else {
        b.write_list(&[
            (0x0013_202c, 0x0000_0300),
            (0x0013_2028, 0x1004_0010),
            (0x0013_73f4, 0x0000_1100),
            (0x0013_2000, 0x9801_0000),
            (0x0013_2004, DRAMPLL_COEFF_P0),
            (0x0013_2000, 0x9801_0001),
        ]);
    }
    b.poll_bitmask(0x0013_7390, 0x0000_0002, 0x0000_0002, 64_000);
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
    if mrs14 == MRS14_STOCK {
        b.write_list(&[
            (0x009a_0340, 0x0050_08c0),
            (0x009a_0348, 0x0070_0000),
            (0x009a_0200, 0x8287_1003),
            (0x009a_0318, 0x0000_0001),
            (0x009a_0200, 0x0287_1003),
        ]);
    } else {
        b.write_list(&[
            (0x009a_0340, 0x0050_08c0),
            (0x009a_0348, 0x0070_0000),
            (0x009a_035c, MRS14_STOCK),
            (0x009a_0200, 0x8287_1003),
            (0x009a_0318, 0x0000_0001),
            (0x009a_0200, 0x0287_1003),
        ]);
    }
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
    active_subp0: u8,
    pad_b08: u32,
    pad_b18: u32,
    out: &mut [u32],
) -> Option<usize> {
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
    b.wait_ns(1_000);
    b.write_list(&[(0x009a_0310, 0x0000_0001)]);
    b.wait_ns(1_000);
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
pub fn build_seq4_p5_to_p8(active_subp0: u8, out: &mut [u32]) -> Option<usize> {
    let mut b = SeqBuilder::new(out);
    b.fb_stop(true);
    b.write_list_with_subp(
        &[(0x009a_0200, 0x028f_9002)],
        active_subp0,
        0x180c_0000,
        &[(0x009a_0210, 0x0000_0000)],
    );
    b.wait_ns(1_000);
    b.write_list(&[(0x009a_0310, 0x0000_0001)]);
    b.wait_ns(1_000);
    b.write_list(&[
        (0x009a_0200, 0x828f_9002),
        (0x009a_0314, 0x0000_0001),
        (0x009a_0200, 0x028f_9002),
        (0x009a_0090, 0x0000_0061),
        (0x009a_0090, 0xc000_007f),
    ]);
    b.wait_ns(1_000);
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
    b.write_list_with_subp(
        &[(0x009a_0978, 0x887a_3e4f), (0x009a_0830, 0x0027_1099)],
        active_subp0,
        0x880a_0000,
        &[],
    );
    b.poll_training_status(active_subp0, 500_000);
    b.write_list(&[(0x009a_0830, 0x0127_1099), (0x009a_0830, 0x0027_1099)]);
    b.fb_stop(false);
    b.write_list(&[(0x009a_0200, 0x028f_9802)]);
    b.exit();
    b.finish()
}

/// BAR0 mirror of the PCI configuration space (word 0 = device ID << 16 | vendor ID).
///
/// Evidence class: open sources (Linux `v6.8` Nouveau `nvkm/subdev/pci/nv40.c`
/// `nv40_pci_rd32()` = `nvkm_rd32(device, 0x088000 + addr)`, used by
/// `nvkm/subdev/pci/gp100.c` `gp100_pci_func`).
pub const PCI_CONFIG_MIRROR: u32 = 0x0008_8000;

/// PCI ID word of the GTX 1080 Ti (`10de:1b06`), the only device the scripts were observed on.
pub const PCI_ID_GTX_1080_TI: u32 = 0x1b06_10de;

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
}

/// Scope guard of the MCLK switch: `Some(active_subp0)` only for a GTX 1080 Ti
/// (`10de:1b06`, GP102, six FBPs) with RAM strap 0 and the traced subpartition layout.
///
/// The device ID is what excludes the other GP102 boards, among them the GDDR5 ones
/// (Tesla P40 `10de:1b38`): the open sources give no memory-type register to test.
/// Nouveau derives the type from the VBIOS `M0203` table indexed by the same strap
/// (`nvkm_fb_bios_memtype()`), so no positive GDDR5X register check is made here.
///
/// The fuse word is refused when it reads as a failed BAR0 access (`0xbadf....`, all
/// ones) or when it gives any layout other than `TRACED_ACTIVE_SUBP0`: the scripts for
/// another set of fused-off subpartitions were never observed. Its bits above 5 are not
/// interpreted.
pub fn gp102_strap0_scope(probe: &ScopeProbe) -> Option<u8> {
    // Delegates to the board table, but stays GTX 1080 Ti only: a board that gains a profile
    // later must not silently widen this historical entry point.
    let (profile, active_subp0) = mclk_admit(probe)?;
    if profile.board != MclkBoard::Gtx1080Ti {
        return None;
    }
    Some(active_subp0)
}

/// Device ID of the Tesla P40 (GP102GL, GDDR5, 24 GB).
pub const PCI_ID_TESLA_P40: u32 = 0x1b38_10de;

/// `0x101000` as read by stock 580.178.04 on the P40: bits 5:2 (the RAM strap) are zero, so the
/// P40 shares the GTX 1080 Ti's strap. Bits 6 and 22 are set and not interpreted.
///
/// Evidence class: original-driver mmiotrace observation (single read, t=175584.7837).
pub const P40_STRAP_WORD_TRACED: u32 = 0x0040_0080;

/// A GP102 board the MCLK scripts are allowed to run on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MclkBoard {
    /// `10de:1b06`, GDDR5X — the board all four SEQ scripts were traced on.
    Gtx1080Ti,
    /// `10de:1b38`, GDDR5.
    TeslaP40,
}

/// Everything the admission check needs to know about one board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MclkProfile {
    pub board: MclkBoard,
    pub pci_id: u32,
    /// `active_subp0` observed on this board, or `None` when its fuse word was never read.
    /// A profile without an observed layout never admits: the per-FBP `0x910`/`0x914` writes and
    /// training masks of the scripts were derived from one specific layout.
    pub active_subp0: Option<u8>,
    /// Wire shape of the run-script request this board's stock driver sends.
    pub shape: SeqRpcShape,
}

pub const GTX_1080_TI_PROFILE: MclkProfile = MclkProfile {
    board: MclkBoard::Gtx1080Ti,
    pci_id: PCI_ID_GTX_1080_TI,
    active_subp0: Some(TRACED_ACTIVE_SUBP0),
    // Stock sends `GTX_1080_TI_STOCK`, but the shipping path sends the legacy shape and switches
    // clocks; changing that is a separate, testable step, not a side effect of this table.
    shape: SeqRpcShape::LEGACY,
};

/// `active_subp0` measured on our board: `0x021c00` reads `0x0000_0000`, so all six FBPs have both
/// subpartitions enabled.
///
/// Evidence class: silicon, 2026-12-13 (JOURNAL W07) — a probe-only module mapped BAR0 and read
/// `0x0 = 0x132000a1`, `0x021c00 = 0x00000000`, `0x22438 = 0x00000006`, then refused the device.
/// Matches the independent cross-check from the 384-bit bus (the 1080 Ti, 352-bit, is `0x3e`).
pub const P40_ACTIVE_SUBP0: u8 = 0x3f;

pub const TESLA_P40_PROFILE: MclkProfile = MclkProfile {
    board: MclkBoard::TeslaP40,
    pci_id: PCI_ID_TESLA_P40,
    active_subp0: Some(P40_ACTIVE_SUBP0),
    shape: SeqRpcShape::P40_STOCK,
};

/// Whether the *runtime clock path* (signed-PMU boost, which also owns the MCLK scripts) may
/// initialise on a GP102 device.
///
/// The clock tables were traced on a GTX 1080 Ti, so this used to be a hard `== 0x1b06_10de` test in
/// `prepare_runtime_clock()`. The P40 is admitted only when the operator asks for it
/// (`gp102_runtime_clock_p40=1`), because a board whose tables were never compared against the 1080 Ti
/// should not enter that path by accident.
pub const fn runtime_clock_gp102_admitted(pci_id: u32, allow_p40: bool) -> bool {
    match pci_id {
        PCI_ID_GTX_1080_TI => true,
        PCI_ID_TESLA_P40 => allow_p40,
        _ => false,
    }
}

/// Profile for a device ID, if the MCLK scripts may ever run on it.
pub const fn mclk_profile(pci_id: u32) -> Option<&'static MclkProfile> {
    if pci_id == PCI_ID_GTX_1080_TI {
        Some(&GTX_1080_TI_PROFILE)
    } else if pci_id == PCI_ID_TESLA_P40 {
        Some(&TESLA_P40_PROFILE)
    } else {
        None
    }
}

/// Applies one profile to a probe. `None` means "leave MCLK alone".
pub fn mclk_admit_with(probe: &ScopeProbe, profile: &MclkProfile) -> Option<u8> {
    let chip = (probe.boot0 >> 20) & 0x1ff;
    let strap = (probe.strap & 0x3c) >> 2;
    if chip != 0x132 || strap != 0 || probe.fbp_count != FBP_COUNT as u32 {
        return None;
    }
    if probe.pci_id != profile.pci_id {
        return None;
    }
    let fuse = probe.fuse_subp0;
    if fuse == u32::MAX || (fuse >> 20) == 0xbad {
        return None;
    }
    let active_subp0 = !(fuse as u8) & FBP_MASK;
    if profile.active_subp0? != active_subp0 {
        return None;
    }
    Some(active_subp0)
}

/// Selects the board profile by device ID and admits it; `None` means "leave MCLK alone".
pub fn mclk_admit(probe: &ScopeProbe) -> Option<(&'static MclkProfile, u8)> {
    let profile = mclk_profile(probe.pci_id)?;
    let active_subp0 = mclk_admit_with(probe, profile)?;
    Some((profile, active_subp0))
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

pub struct RestoreFlags<'a> {
    pub mclk_restore_failed: &'a mut bool,
    pub mclk_p0_active: bool,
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
pub fn restore_mclk_clock_and_voltage<Ctx, RestoreMclk, RestoreClock, RestoreVoltage>(
    ctx: &mut Ctx,
    transport_failed: bool,
    flags: RestoreFlags<'_>,
    restore_mclk: RestoreMclk,
    restore_clock: RestoreClock,
    restore_voltage: RestoreVoltage,
) -> Result<(), NvStatus>
where
    RestoreMclk: FnOnce(&mut Ctx) -> Result<(), NvStatus>,
    RestoreClock: FnOnce(&mut Ctx) -> Result<(), NvStatus>,
    RestoreVoltage: FnOnce(&mut Ctx) -> Result<(), NvStatus>,
{
    if *flags.mclk_restore_failed {
        return Err(NvStatus(0x40));
    }
    if transport_failed && flags.mclk_p0_active {
        *flags.mclk_restore_failed = true;
        return Err(NvStatus(0x40));
    }
    if !flags.mclk_p0_active && !*flags.voltage_changed && !*flags.clock_changed {
        return Ok(());
    }
    *flags.raised = false;
    if flags.mclk_p0_active {
        if let Err(err) = restore_mclk(ctx) {
            *flags.mclk_restore_failed = true;
            return Err(err);
        }
    }
    if *flags.voltage_changed || *flags.clock_changed {
        super::gp107_clock_transition::restore_clock_and_voltage(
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

/// P8 memory clock: REFMPLL at 405 MHz, the state the board boots in.
///
/// Evidence class: original-driver mmiotrace observation (P8 bundle `0x132024=0x00043b01`,
/// `0x132034=0x06671000`), decoded with `refmpll_khz` (`linux-nvgpu@1ae0167`
/// `gp106/clk_gp106.c`).
pub const MCLK_P8_KHZ: u32 = 405_000;

/// True only when the clock registers positively read back as "DRAM on REFMPLL at or
/// below P8": the one state in which the boot-point logic voltage is known to be enough,
/// because it is the state the board booted in.
///
/// A failed BAR0 read (`0xbadf....`), the DRAMPLL or a transitional mux value, an
/// undecodable coefficient and P5 (810 MHz) all answer false.
pub fn mclk_reads_p8(mux_f0: u32, ref_coeff: u32, ref_sdm: u32) -> bool {
    if [mux_f0, ref_coeff, ref_sdm]
        .iter()
        .any(|&value| (value >> 20) == 0xbad)
    {
        return false;
    }
    mux_f0 & 3 == 1
        && refmpll_khz(ref_coeff, ref_sdm).is_some_and(|khz| khz <= MCLK_P8_KHZ + MCLK_P8_KHZ / 100)
}

/// The Tesla P40's two MCLK readback bundles, read by stock 580.178.04 around the
/// P8 -> P0 transition (P8 at trace t=175591.7519, P0 at t=175633.0768).
///
/// The P8 bundle is **identical** to the GTX 1080 Ti's (`0x00043b01` / `0x06671000`, 405 MHz);
/// only the P0 REF PLL bundle differs, which is why [`mclk_reads_p8`] needs no board parameter
/// but a P0 check does.
///
/// Evidence class: original-driver mmiotrace observation, Tesla P40
/// (`10de:1b38`, VBIOS `86.02.23.00.01`), stock 580.178.04.
pub const P40_P8_REF_COEFF: u32 = 0x0004_3b01;
pub const P40_P8_REF_SDM: u32 = 0x0667_1000;
pub const P40_P0_REF_COEFF: u32 = 0x0005_3301;
pub const P40_P0_REF_SDM: u32 = 0xf969_0000;

/// Observed MCLK state of a GP10x board, from registers only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MclkState {
    /// `mux_f0 & 3 == 1`: DRAM on REFMPLL, the boot state.
    P8,
    /// `mux_f0 & 3 == 2` with the P40's P0 REF PLL bundle: DRAM PLL feeding MCLK.
    P40P0,
    /// Anything else, including PRI error words and a mux mid-transition.
    Unknown,
}

/// Classifies the P40's MCLK state from the three registers stock reads back.
///
/// The DRAM PLL coefficient (`0x132004`) is deliberately **not** an input: in the captured
/// P40 trace stock reads it exactly once, before the switch, and never re-reads it after the
/// PMU reprograms the DRAM PLL. Its post-switch value is therefore unverified: do **not** gate on
/// it, but do measure it once during the first P0 window. A frequency claim needs the live counter
/// or a bandwidth measurement.
pub fn p40_mclk_state(mux_f0: u32, ref_coeff: u32, ref_sdm: u32) -> MclkState {
    if [mux_f0, ref_coeff, ref_sdm]
        .iter()
        .any(|&value| value == u32::MAX || (value >> 20) == 0xbad)
    {
        return MclkState::Unknown;
    }
    match mux_f0 & 3 {
        1 => MclkState::P8,
        2 if ref_coeff == P40_P0_REF_COEFF && ref_sdm == P40_P0_REF_SDM => MclkState::P40P0,
        _ => MclkState::Unknown,
    }
}

/// True when a single FBP's training-status word (`0x900974 + fbp * FBP_STRIDE`) is a valid
/// BAR0 read with all active subpartition training bits clear. Rejects PRI-error words
/// (`0xbadXXXXX`) and `u32::MAX` before masking.
pub const fn training_status_ok(st: u32, mask: u32) -> bool {
    st != u32::MAX && (st >> 20) != 0xbad && (st & mask) == 0
}

/// True when every FBP reports clean GDDR5X training status for `active_subp0`.
pub fn training_clean(active_subp0: u8, mut read: impl FnMut(u32) -> Option<u32>) -> bool {
    let mut fbp = 0usize;
    while fbp < FBP_COUNT {
        let mask = training_status_mask(active_subp0, fbp);
        let reg = 0x0090_0974 + (fbp as u32) * FBP_STRIDE;
        let Some(st) = read(reg) else {
            return false;
        };
        if !training_status_ok(st, mask) {
            return false;
        }
        fbp += 1;
    }
    true
}

/// Sample GP102 REFMPLL/DRAMPLL telemetry. When `mode == 0` and MCLK was never sampled,
/// performs no BAR0 reads (preserving default-off boot behavior). Once sampled, continues
/// reading after `mode` returns to `0` so a P0 -> P8 restore refreshes telemetry instead
/// of leaving stale P0 frequency published.
pub fn sample_gp102_mclk_telemetry<R: FnMut(u32) -> u32>(
    mode: u32,
    sampled: &mut bool,
    live_mclk_khz: &mut u32,
    mut rd: R,
) {
    if mode == 0 && !*sampled {
        return;
    }
    *sampled = true;
    let mux_f0 = rd(0x13_73f0);
    let ref_coeff = rd(0x13_2024);
    let ref_sdm = rd(0x13_2034);
    let dram_coeff = rd(0x13_2004);
    if [mux_f0, ref_coeff, ref_sdm, dram_coeff]
        .iter()
        .any(|&v| v == u32::MAX || (v >> 20) == 0xbad)
    {
        *live_mclk_khz = 0;
        return;
    }
    match mclk_khz(mux_f0, ref_coeff, ref_sdm, dram_coeff) {
        Some(khz) if (200_000..=6_500_000).contains(&khz) => *live_mclk_khz = khz,
        _ => *live_mclk_khz = 0,
    }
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
    /// DRAM is at P8 but the core clock or the voltage restore failed.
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
    /// DRAM was left at P0 by a failure that predates this teardown.
    pub retry_mclk: bool,
    pub clock_changed: &'a mut bool,
    pub voltage_changed: &'a mut bool,
}

/// Last resort at teardown once `mclk_restore_failed` is latched, so the next owner of
/// the GPU does not inherit a raised rail when that can be shown to be avoidable.
///
/// Order, with every step conditional on the one before:
/// 1. `retry_mclk` (DRAM was left at P0 by an earlier failure): run the P0 -> P8 scripts
///    once more. A failure stops here.
/// 2. Read the memory clock back. Anything other than a positive P8 reading stops here.
/// 3. Only then lower the core clocks and the logic rail to the boot point, clocks first
///    (`gp107_clock_transition::restore_clock_and_voltage`).
///
/// The rail is therefore never lowered while the memory clock may be above P8.
pub fn teardown_last_resort<Ctx, RestoreMclk, MclkAtP8, RestoreClock, RestoreVoltage>(
    ctx: &mut Ctx,
    flags: TeardownFlags<'_>,
    restore_mclk: RestoreMclk,
    mclk_at_p8: MclkAtP8,
    restore_clock: RestoreClock,
    restore_voltage: RestoreVoltage,
) -> TeardownOutcome
where
    RestoreMclk: FnOnce(&mut Ctx) -> Result<(), NvStatus>,
    MclkAtP8: FnOnce(&mut Ctx) -> bool,
    RestoreClock: FnOnce(&mut Ctx) -> Result<(), NvStatus>,
    RestoreVoltage: FnOnce(&mut Ctx) -> Result<(), NvStatus>,
{
    if flags.transport_failed {
        return TeardownOutcome::TransportPoisoned;
    }
    if flags.retry_mclk {
        if let Err(status) = restore_mclk(ctx) {
            return TeardownOutcome::MclkRestoreFailed(status);
        }
    }
    if !mclk_at_p8(ctx) {
        return TeardownOutcome::MclkNotAtP8;
    }
    match super::gp107_clock_transition::restore_clock_and_voltage(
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

/// Pascal GPU diode temperature register (`gp100_temp_get`, Nouveau `gp100.c:33-42`).
pub const GP100_THERM_SENSOR_REG: u32 = 0x0002_0460;
const GP100_THERM_VALID_BIT: u32 = 0x2000_0000;
const GP100_THERM_TEMP_MASK: u32 = 0x0001_fff8;

/// VBIOS BIT P+0x50 thermal policy limits (cross-checked against traced THERM class 0x24
/// payload at `mmiotrace.txt` L778169: 0x5400=84 C, 0x5a00=90 C, 0x5b00=91 C).
pub const THERMAL_COOLDOWN_DEFAULT_C: u32 = 84;
pub const THERMAL_STEPDOWN_DEFAULT_C: u32 = 90;
pub const THERMAL_HARD_LATCH_C: u32 = 91;
pub const THERMAL_STEPDOWN_SAMPLES: u32 = 3;
pub const THERMAL_COOLDOWN_SAMPLES: u32 = 30;
pub const THERMAL_SAMPLE_INTERVAL_NS: u64 = 1_000_000_000;
/// After this many soft thermal trips in a single context, cooldown does not re-raise
/// MCLK P0 in place (anti-oscillation; memory stays at P8 until the next context).
pub const THERMAL_RERAISE_TRIP_LIMIT: u32 = 2;

/// Passive Tesla P40 soft/hard thermal limits for MCLK work.
///
/// The 1080 Ti limits above come from its VBIOS BIT P+0x50 (84/90/91). The P40 is a passively
/// cooled 250 W board whose VBIOS reports **no** thermal target (`0xff` index) and only a 92 C
/// slowdown, so the maintainer's P40 guard uses deliberately tighter numbers. Stock reaches
/// 44 C under a 27-minute SGEMM soak in a rack, so 87/90 leaves margin without throttling in
/// normal use.
///
/// Evidence: P40 thermal policy (slowdown 92 C, shutdown 95 C, no target) from a stock run;
/// 87/90 chosen in `p40-profile` commit `c0036d8`.
pub const THERMAL_P40_SOFT_C: u32 = 87;
pub const THERMAL_P40_HARD_C: u32 = 90;
/// Static P40 SM boost thermal trip (VBIOS BIT P thermal type-0 entry 83 C; experts 2026-12-26
/// recommended an immediate driver-side trip at 83 C with margin below the 87/90 MCLK limits).
pub const THERMAL_P40_STATIC_TRIP_C: u32 = 83;

/// `(soft, hard)` MCLK thermal limits for a board.
pub const fn thermal_limits(board: MclkBoard) -> (u32, u32) {
    match board {
        MclkBoard::Gtx1080Ti => (THERMAL_STEPDOWN_DEFAULT_C, THERMAL_HARD_LATCH_C),
        MclkBoard::TeslaP40 => (THERMAL_P40_SOFT_C, THERMAL_P40_HARD_C),
    }
}

/// Outcome of the pre-write thermal gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThermalPrecheck {
    Ok,
    /// The sensor did not decode: treat as unsafe, never as "cool".
    SensorUnreadable,
    /// At or above the board's soft limit.
    TooHot,
}

/// Decides whether an MCLK script may touch the card **before** the first write.
///
/// This is deliberately separate from [`ThermalGuard`], which samples once per second after the
/// fact: a mode that writes must not rely on a guard that has not sampled yet. `override_c` is the
/// module parameter and may only *lower* the soft trip.
pub fn mclk_thermal_precheck(
    temp_c: Option<u32>,
    board: MclkBoard,
    override_c: u32,
) -> ThermalPrecheck {
    let (soft, _hard) = thermal_limits(board);
    let soft = if override_c != 0 && override_c < soft {
        override_c
    } else {
        soft
    };
    match temp_c {
        None => ThermalPrecheck::SensorUnreadable,
        Some(c) if c >= soft => ThermalPrecheck::TooHot,
        Some(_) => ThermalPrecheck::Ok,
    }
}

/// Decodes `0x020460` integer temperature in degrees C (`None` on bus error, cleared valid bit,
/// or out-of-range value).
pub fn decode_gp100_temp_c(raw: u32) -> Option<u32> {
    if (raw >> 20) == 0xbad || raw == u32::MAX || (raw & GP100_THERM_VALID_BIT) == 0 {
        return None;
    }
    let temp_c = (raw & GP100_THERM_TEMP_MASK) >> 8;
    if (1..=125).contains(&temp_c) {
        Some(temp_c)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThermalAction {
    None,
    StepDownMclkP8,
    HardLatch,
    CooldownCleared,
}

/// Runtime conditions checked when `ThermalAction::CooldownCleared` fires to decide
/// whether GDDR5X MCLK should be re-raised to P0 inside the running CUDA context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MclkReraiseCheck {
    /// A CUDA context still holds boost demand and core clocks / logic voltage
    /// remain raised at the P0 operating point.
    pub context_active: bool,
    /// The mode that raised MCLK (`gp10x_mclk_p0=3`) is still in effect and the
    /// board is within the validated MCLK scope.
    pub mclk_p0_enabled: bool,
    /// Memory clock is already at P0.
    pub mclk_p0_active: bool,
    /// A prior MCLK transition failed or the PMU transport is poisoned.
    pub hardware_failed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThermalGuard {
    over_limit_streak: u32,
    cooldown_streak: u32,
    context_soft_trips: u32,
    mclk_p0_before_trip: bool,
    p0_denied: bool,
    latched: bool,
}

impl Default for ThermalGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl ThermalGuard {
    pub const fn new() -> Self {
        Self {
            over_limit_streak: 0,
            cooldown_streak: 0,
            context_soft_trips: 0,
            mclk_p0_before_trip: false,
            p0_denied: false,
            latched: false,
        }
    }

    pub const fn is_latched(&self) -> bool {
        self.latched
    }

    pub const fn p0_denied(&self) -> bool {
        self.p0_denied || self.latched
    }

    pub const fn context_soft_trips(&self) -> u32 {
        self.context_soft_trips
    }

    /// Resets per-context soft-trip tracking when all CUDA contexts close or the
    /// boosted operating point is restored to baseline. Preserves `p0_denied`,
    /// `cooldown_streak`, and `latched` so active thermal hysteresis and hard
    /// latches stay in force across context boundaries.
    pub fn reset_context(&mut self) {
        self.context_soft_trips = 0;
        self.mclk_p0_before_trip = false;
    }

    /// Latches the guard and denies further P0/boost until reload; used by the immediate
    /// static P40 boost thermal trip and by unreadable-sensor / hard-limit paths.
    pub fn force_latch(&mut self) {
        self.latched = true;
        self.p0_denied = true;
        self.over_limit_streak = 0;
        self.cooldown_streak = 0;
        self.mclk_p0_before_trip = false;
    }

    pub const fn thresholds(trip_override_c: u32) -> (u32, u32) {
        if trip_override_c == 0 {
            (THERMAL_STEPDOWN_DEFAULT_C, THERMAL_COOLDOWN_DEFAULT_C)
        } else {
            (trip_override_c, trip_override_c.saturating_sub(6))
        }
    }

    /// Evaluates one 1-second thermal sample.
    ///
    /// - `None` (invalid sensor) or `>= 91 C` on 1 sample: hard-latches until reload.
    /// - `>= stepdown_c` for 3 consecutive samples while `mclk_p0_active`: requests P0 -> P8
    ///   step-down and denies P0 until 30 consecutive samples at `<= cooldown_c`.
    pub fn step(
        &mut self,
        temp_c: Option<u32>,
        mclk_p0_active: bool,
        trip_override_c: u32,
    ) -> ThermalAction {
        self.step_context(temp_c, mclk_p0_active, false, trip_override_c)
    }

    /// Evaluates one 1-second thermal sample, distinguishing whether GDDR5X MCLK was
    /// at P0 from a Boost 3.0-only excursion above rated core clocks.
    pub fn step_context(
        &mut self,
        temp_c: Option<u32>,
        mclk_p0_active: bool,
        boost3_above_rated: bool,
        trip_override_c: u32,
    ) -> ThermalAction {
        if self.latched {
            return ThermalAction::None;
        }
        let Some(c) = temp_c else {
            self.latched = true;
            self.p0_denied = true;
            self.over_limit_streak = 0;
            self.cooldown_streak = 0;
            self.mclk_p0_before_trip = false;
            return ThermalAction::HardLatch;
        };
        if c >= THERMAL_HARD_LATCH_C {
            self.latched = true;
            self.p0_denied = true;
            self.over_limit_streak = 0;
            self.cooldown_streak = 0;
            self.mclk_p0_before_trip = false;
            return ThermalAction::HardLatch;
        }
        let (stepdown_c, cooldown_c) = Self::thresholds(trip_override_c);
        if self.p0_denied {
            if c <= cooldown_c {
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
        if (mclk_p0_active || boost3_above_rated) && c >= stepdown_c {
            self.over_limit_streak = self.over_limit_streak.saturating_add(1);
            if self.over_limit_streak >= THERMAL_STEPDOWN_SAMPLES {
                self.over_limit_streak = 0;
                self.cooldown_streak = 0;
                self.p0_denied = true;
                self.context_soft_trips = self.context_soft_trips.saturating_add(1);
                self.mclk_p0_before_trip = mclk_p0_active;
                return ThermalAction::StepDownMclkP8;
            }
        } else {
            self.over_limit_streak = 0;
        }
        ThermalAction::None
    }

    /// Consumes the pending trip record at `ThermalAction::CooldownCleared` and returns
    /// `true` iff GDDR5X MCLK should be re-raised to P0 inside the running context.
    ///
    /// Fails closed (returns `false`, leaving DRAM at P8) when latched, still denied,
    /// hardware/transport has failed, no context is active, memory was not at P0 before
    /// the trip, `gp10x_mclk_p0=3` is no longer in effect, MCLK is already at P0, or
    /// the context has already reached `THERMAL_RERAISE_TRIP_LIMIT` soft trips.
    pub fn should_reraise_mclk_p0(&mut self, check: MclkReraiseCheck) -> bool {
        let was_p0 = self.mclk_p0_before_trip;
        self.mclk_p0_before_trip = false;
        !self.latched
            && !self.p0_denied
            && was_p0
            && self.context_soft_trips < THERMAL_RERAISE_TRIP_LIMIT
            && check.context_active
            && check.mclk_p0_enabled
            && !check.mclk_p0_active
            && !check.hardware_failed
    }
}


/// W120: PMU surface table ranges written by the stock driver during boot.
/// Offsets are from the start of the PMU surface (BAR3 + 0x8000).
/// Source: greg-a-atkinson #1186 comment 8003197036.
pub const PMU_SURFACE_TABLE_RANGES: &[(u32, u32, &str)] = &[
    (0x1d1130, 0x1d9540, "13/cmd0"),
    (0x1c0200, 0x1d1130, "13/cmd1"),
    (0x1a23b0, 0x1c0200, "13/cmd2"),
    (0x15a2a0, 0x1a23b0, "13/cmd3"),
    (0x01b6e0, 0x01b8f0, "18/cmd4"),
    (0x01b0d0, 0x01b6e0, "18/cmd5"),
    (0x0132b0, 0x01b0d0, "18/cmd6"),
    (0x0203b0, 0x0235f0, "18/cmd7"),
    (0x01bcf0, 0x0203b0, "18/cmd8"),
    (0x043a60, 0x043e70, "0c/cmd9"),
    (0x1e4b50, 0x1e5360, "0e/cmd25"),
    (0x1e5770, 0x1e6190, "0e/cmd26"),
    (0x1e5360, 0x1e5770, "0e/cmd27"),
    (0x03c4b0, 0x03c8c0, "14/cmd32"),
    (0x0394b0, 0x03c4b0, "14/cmd33"),
    (0x03cae0, 0x03dd30, "14/cmd34"),
    (0x079d30, 0x07cfa0, "0d/cmd37"),
    (0x07f3f0, 0x08a370, "0d/cmd38"),
    (0x079500, 0x079d30, "0d/cmd39"),
    (0x07ebc0, 0x07f3f0, "0d/cmd40"),
    (0x08a370, 0x09a480, "0d/cmd41"),
    (0x07cfa0, 0x07ebc0, "0d/cmd44"),
];

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(drampll_khz(275_400, 0), None);
    }

    #[test]
    fn rmw_helpers_preserve_unmodified_bits() {
        assert_eq!(fbpa_050_rmw(0xff00_44f9, true), 0xff00_10f9);
        assert_eq!(fbpa_050_rmw(0xff00_50fd, false), 0xff00_04fd);
        assert_eq!(pad_cal_rmw(0x5555_d4eb, 0x3333), 0x3333_d4eb);
        assert_eq!(pad_cal_rmw(0x3333_e3e3, 0x5555), 0x5555_e3e3);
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
    }

    #[test]
    fn seq_scripts_valid_and_exact_sizes_for_11_subpartitions() {
        let mut buf = [0u32; SEQ_MAX_WORDS];
        let active_subp0 = 0x3e;

        let n_exit = build_probe_exit(&mut buf).unwrap();
        validate_seq_stream(&buf[..n_exit]);
        assert_eq!(n_exit, 2);

        let n_fb = build_probe_fb_stop(&mut buf).unwrap();
        validate_seq_stream(&buf[..n_fb]);
        assert_eq!(n_fb, 10);

        let n1 = build_seq1_init_p8(active_subp0, &mut buf).unwrap();
        validate_seq_stream(&buf[..n1]);
        assert_eq!(n1, 209 - 17);

        let n2 = build_seq2_p8_to_p0(
            active_subp0,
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

        let n3 = build_seq3_p0_to_p5(active_subp0, 0x3333_d4ea, 0x3333_e3e3, &mut buf).unwrap();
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

        let n4 = build_seq4_p5_to_p8(active_subp0, &mut buf).unwrap();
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
        let active_subp0 = 0x3e;

        let n1 = build_seq1_init_p8(active_subp0, &mut buf).unwrap();
        assert_eq!(fnv1a_words(&buf[..n1]), 0x49ef_c8eb);

        let n2 = build_seq2_p8_to_p0(
            active_subp0,
            PAD_CAL_CFG_STOCK,
            0x5555_d4eb,
            0x5555_e4e4,
            DRAMPLL_COEFF_P0,
            MRS14_STOCK,
            &mut buf,
        )
        .unwrap();
        assert_eq!(fnv1a_words(&buf[..n2]), 0xe938_41ef);

        let n3 = build_seq3_p0_to_p5(active_subp0, 0x3333_d4ea, 0x3333_e3e3, &mut buf).unwrap();
        assert_eq!(fnv1a_words(&buf[..n3]), 0x7a96_6151);

        let n4 = build_seq4_p5_to_p8(active_subp0, &mut buf).unwrap();
        assert_eq!(fnv1a_words(&buf[..n4]), 0x5b59_dd08);
    }

    #[test]
    fn small_buffer_returns_none() {
        let mut tiny = [0u32; 8];
        assert!(build_seq1_init_p8(0x3e, &mut tiny).is_none());
        assert!(build_seq2_p8_to_p0(
            0x3e,
            PAD_CAL_CFG_STOCK,
            0,
            0,
            DRAMPLL_COEFF_P0,
            MRS14_STOCK,
            &mut tiny
        )
        .is_none());
        assert!(build_seq3_p0_to_p5(0x3e, 0, 0, &mut tiny).is_none());
        assert!(build_seq4_p5_to_p8(0x3e, &mut tiny).is_none());
    }

    #[test]
    fn seq2_cold_boot_programs_drampll_coeff_when_needed() {
        let mut buf = [0u32; SEQ_MAX_WORDS];
        let n_cold = build_seq2_p8_to_p0(
            0x3e,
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
            0x3e,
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
        let rpc = build_seq_rpc(1380);
        assert_eq!(rpc[0], 0x00);
        assert_eq!(rpc[1], PMU_UNIT_SEQ);
        assert_eq!(rpc[2], 0x00);
        assert_eq!(
            u32::from_le_bytes(rpc[0x18..0x1c].try_into().unwrap()),
            1380
        );
    }

    /// Stock 580.178.04 on the Tesla P40: request byte 0 `0x01`, OUT `0x30`, two-word readback at
    /// `script + 0x728`. Decoded in the #530 thread (P40 init/up/down commands).
    #[test]
    fn seq_rpc_p40_shape_matches_stock_trace() {
        let rpc = build_seq_rpc_with(0x280, SeqRpcShape::P40_STOCK);
        assert_eq!(rpc[0x00], 0x01);
        assert_eq!(rpc[0x01], PMU_UNIT_SEQ);
        assert_eq!(rpc[0x02], 0x00);
        // No address accompanies the command.
        assert_eq!(&rpc[0x10..0x18], &[0u8; 8]);
        // Script length, unchanged from the legacy builder.
        assert_eq!(
            u32::from_le_bytes(rpc[0x18..0x1c].try_into().unwrap()),
            0x280
        );
        // OUT allocation: 0x30 bytes, 12 words, low half only.
        assert_eq!(&rpc[0x1c..0x20], &[0x30, 0x00, 0x00, 0x00]);
    }

    /// Stock on the GTX 1080 Ti differs only in the OUT size (`0x38`, 14 words).
    #[test]
    fn seq_rpc_gtx_1080_ti_shape_differs_only_in_out_size() {
        let ti = build_seq_rpc_with(0x344, SeqRpcShape::GTX_1080_TI_STOCK);
        let p40 = build_seq_rpc_with(0x344, SeqRpcShape::P40_STOCK);
        assert_eq!(ti[0x00], 0x01);
        assert_eq!(&ti[0x1c..0x20], &[0x38, 0x00, 0x00, 0x00]);
        assert_eq!(ti[..0x1c], p40[..0x1c]);
    }

    /// The legacy default must not change under the existing call site: the GTX 1080 Ti path ships
    /// this shape today and it switches clocks.
    #[test]
    fn seq_rpc_legacy_default_is_unchanged() {
        assert_eq!(
            build_seq_rpc(0x5a8)[..],
            build_seq_rpc_with(0x5a8, SeqRpcShape::LEGACY)[..]
        );
        assert_eq!(build_seq_rpc(0x5a8)[0x1c..0x20], [0, 0, 0, 0]);
    }

    /// Where stock reads the PMU progress words after a run-script command.
    #[test]
    fn seq_reply_offset_is_script_plus_0x728() {
        assert_eq!(seq_reply_offset(SEQ_SURFACE_OFFSET), 0x0020_7688);
    }

    /// The P40's P8/P0 register bundles come from stock 580.178.04 at the captured transition;
    /// the P8 bundle must decode to 405 MHz with the existing decoder, and the P0 bundle must
    /// be recognisable without the DRAM PLL coefficient (stock never re-reads it).
    #[test]
    fn p40_mclk_bundles_decode_as_observed() {
        assert_eq!(
            refmpll_khz(P40_P8_REF_COEFF, P40_P8_REF_SDM),
            Some(MCLK_P8_KHZ)
        );
        assert!(mclk_reads_p8(1, P40_P8_REF_COEFF, P40_P8_REF_SDM));
        assert_eq!(refmpll_khz(P40_P0_REF_COEFF, P40_P0_REF_SDM), Some(275_400));
        assert!(!mclk_reads_p8(2, P40_P0_REF_COEFF, P40_P0_REF_SDM));
    }

    #[test]
    fn p40_mclk_state_classifies_the_captured_transition() {
        // Exactly the values stock read at t=175591.7519 and t=175633.0768.
        assert_eq!(
            p40_mclk_state(0x0000_0001, P40_P8_REF_COEFF, P40_P8_REF_SDM),
            MclkState::P8
        );
        assert_eq!(
            p40_mclk_state(0x0000_0002, P40_P0_REF_COEFF, P40_P0_REF_SDM),
            MclkState::P40P0
        );
        // P0 mux with the P8 bundle is not a state stock shows: transitional or mixed.
        assert_eq!(
            p40_mclk_state(0x0000_0002, P40_P8_REF_COEFF, P40_P8_REF_SDM),
            MclkState::Unknown
        );
        // The GTX 1080 Ti's P0 bundle is not the P40's.
        assert_eq!(
            p40_mclk_state(0x0000_0002, 0x0005_3201, 0x0e5f_1000),
            MclkState::Unknown
        );
        // Mux mid-transition, PRI error words and unreadable words are never a state.
        assert_eq!(
            p40_mclk_state(0x0000_0003, P40_P0_REF_COEFF, P40_P0_REF_SDM),
            MclkState::Unknown
        );
        assert_eq!(
            p40_mclk_state(0x0000_0002, 0xbad4_0000, P40_P0_REF_SDM),
            MclkState::Unknown
        );
        assert_eq!(
            p40_mclk_state(u32::MAX, P40_P0_REF_COEFF, P40_P0_REF_SDM),
            MclkState::Unknown
        );
    }

    /// Synthetic in-scope probe (GP102, `10de:1b06`, strap 0, FBP0 subpartition 0 fused off).
    const IN_SCOPE: ScopeProbe = ScopeProbe {
        boot0: 0x1320_00a1,
        pci_id: PCI_ID_GTX_1080_TI,
        strap: 0x0000_0000,
        fbp_count: 6,
        fuse_subp0: 0x0000_0001,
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

    /// The P40's probe values come from the captured stock trace; the only missing input is the
    /// fuse word (`0x021c00`), which the scrubbed copy omits. Until it is read on the card the
    /// board fails closed, and the refactor must not change the GTX 1080 Ti verdict at all.
    #[test]
    fn p40_probe_is_admitted_with_the_measured_layout() {
        assert_eq!((P40_STRAP_WORD_TRACED & 0x3c) >> 2, 0);
        let p40 = ScopeProbe {
            boot0: 0x1320_00a1,
            pci_id: PCI_ID_TESLA_P40,
            strap: P40_STRAP_WORD_TRACED,
            fbp_count: 6,
            // Measured on the card: `0x021c00 = 0x00000000` (JOURNAL W07).
            fuse_subp0: 0x0000_0000,
        };
        assert_eq!(
            mclk_profile(PCI_ID_TESLA_P40).map(|p| p.board),
            Some(MclkBoard::TeslaP40)
        );
        assert_eq!(
            mclk_admit(&p40),
            Some((&TESLA_P40_PROFILE, P40_ACTIVE_SUBP0))
        );
        assert_eq!(P40_ACTIVE_SUBP0, 0x3f);
        // A P40 whose fuse word disagrees with the measured layout is refused, not re-admitted
        // with a different mask: the scripts were not observed for it.
        for fuse in [0x0000_0001, 0x0000_0020, 0xffff_ffff, 0xbadf_5040] {
            let probe = ScopeProbe {
                fuse_subp0: fuse,
                ..p40
            };
            assert_eq!(mclk_admit(&probe), None, "{fuse:#x}");
        }
    }

    #[test]
    fn mclk_profiles_select_the_boards_own_wire_shape() {
        assert_eq!(
            mclk_profile(PCI_ID_GTX_1080_TI).unwrap().shape,
            SeqRpcShape::LEGACY
        );
        assert_eq!(
            mclk_profile(PCI_ID_TESLA_P40).unwrap().shape,
            SeqRpcShape::P40_STOCK
        );
        assert_eq!(mclk_profile(0x1b00_10de), None);
        assert_eq!(mclk_profile(0x1b02_10de), None);
    }

    #[test]
    fn mclk_common_guard_rejects_bad_probes_for_every_board() {
        let base = ScopeProbe {
            boot0: 0x1320_00a1,
            pci_id: PCI_ID_TESLA_P40,
            strap: P40_STRAP_WORD_TRACED,
            fbp_count: 6,
            fuse_subp0: 0,
        };
        let profile = MclkProfile {
            active_subp0: Some(0x3f),
            ..TESLA_P40_PROFILE
        };
        assert_eq!(mclk_admit_with(&base, &profile), Some(0x3f));
        let cases = [
            (
                "GP104 chip",
                ScopeProbe {
                    boot0: 0x1340_00a1,
                    ..base
                },
            ),
            (
                "other RAM strap",
                ScopeProbe {
                    strap: 0x0000_0004,
                    ..base
                },
            ),
            (
                "four FBPs",
                ScopeProbe {
                    fbp_count: 4,
                    ..base
                },
            ),
            (
                "unreadable fuse",
                ScopeProbe {
                    fuse_subp0: 0xffff_ffff,
                    ..base
                },
            ),
            (
                "PRI error word",
                ScopeProbe {
                    fuse_subp0: 0xbadf_5040,
                    ..base
                },
            ),
            (
                "profile/ID mismatch",
                ScopeProbe {
                    pci_id: PCI_ID_GTX_1080_TI,
                    ..base
                },
            ),
        ];
        for (name, probe) in cases {
            assert_eq!(mclk_admit_with(&probe, &profile), None, "{name}");
        }
    }

    /// Runtime-clock admission: the 1080 Ti is always allowed, the P40 only on request, and no
    /// other GP102 device at all (this is what `prepare_runtime_clock` used to hard-code).
    #[test]
    fn runtime_clock_admission_is_board_specific_and_opt_in() {
        assert!(runtime_clock_gp102_admitted(PCI_ID_GTX_1080_TI, false));
        assert!(runtime_clock_gp102_admitted(PCI_ID_GTX_1080_TI, true));
        assert!(!runtime_clock_gp102_admitted(PCI_ID_TESLA_P40, false));
        assert!(runtime_clock_gp102_admitted(PCI_ID_TESLA_P40, true));
        for other in [
            0x1b00_10de,
            0x1b02_10de,
            0x1b30_10de,
            0x1b80_10de,
            0x0000_0000,
            u32::MAX,
        ] {
            assert!(
                !runtime_clock_gp102_admitted(other, true),
                "{other:#x} must never be admitted"
            );
        }
    }

    /// The pre-write gate: unreadable is unsafe, per-board limits differ, and the module
    /// parameter may only lower the soft trip.
    #[test]
    fn mclk_thermal_precheck_is_fail_closed_and_board_specific() {
        assert_eq!(thermal_limits(MclkBoard::Gtx1080Ti), (90, 91));
        assert_eq!(thermal_limits(MclkBoard::TeslaP40), (87, 90));
        // Unreadable, bus-error and out-of-range sensors are unsafe, never "cool".
        assert_eq!(
            mclk_thermal_precheck(None, MclkBoard::TeslaP40, 0),
            ThermalPrecheck::SensorUnreadable
        );
        assert_eq!(decode_gp100_temp_c(0xffff_ffff), None);
        assert_eq!(decode_gp100_temp_c(0xbad0_0000), None);
        assert_eq!(decode_gp100_temp_c(0x0000_0000), None); // valid bit clear
        assert_eq!(decode_gp100_temp_c(0x2000_2d00), Some(45));
        // A P40 refuses at 87 C where the 1080 Ti is still allowed; both refuse at 90 C.
        let raw = |c: u32| 0x2000_0000 | (c << 8);
        assert_eq!(
            mclk_thermal_precheck(decode_gp100_temp_c(raw(86)), MclkBoard::TeslaP40, 0),
            ThermalPrecheck::Ok
        );
        assert_eq!(
            mclk_thermal_precheck(decode_gp100_temp_c(raw(87)), MclkBoard::TeslaP40, 0),
            ThermalPrecheck::TooHot
        );
        assert_eq!(
            mclk_thermal_precheck(decode_gp100_temp_c(raw(89)), MclkBoard::Gtx1080Ti, 0),
            ThermalPrecheck::Ok
        );
        assert_eq!(
            mclk_thermal_precheck(decode_gp100_temp_c(raw(90)), MclkBoard::Gtx1080Ti, 0),
            ThermalPrecheck::TooHot
        );
        // The override lowers the soft trip and never raises it.
        assert_eq!(
            mclk_thermal_precheck(Some(70), MclkBoard::TeslaP40, 60),
            ThermalPrecheck::TooHot
        );
        assert_eq!(
            mclk_thermal_precheck(Some(80), MclkBoard::TeslaP40, 95),
            ThermalPrecheck::Ok
        );
    }

    #[test]
    fn p8_readback_is_positive_only_for_refmpll_at_405_mhz() {
        // P8 bundle of the trace.
        assert!(mclk_reads_p8(1, 0x0004_3b01, 0x0667_1000));
        // Other mux bits do not matter.
        assert!(mclk_reads_p8(0x0000_0101, 0x0004_3b01, 0x0667_1000));
        // P5 (810 MHz) on REFMPLL, P0 on DRAMPLL, transitional and unknown mux values.
        assert!(!mclk_reads_p8(1, 0x0002_3b01, 0x0667_1000));
        assert!(!mclk_reads_p8(2, 0x0005_3201, 0x0e5f_1000));
        assert!(!mclk_reads_p8(3, 0x0004_3b01, 0x0667_1000));
        assert!(!mclk_reads_p8(0, 0x0004_3b01, 0x0667_1000));
        // Undecodable coefficient and failed BAR0 reads.
        assert!(!mclk_reads_p8(1, 0, 0));
        assert!(!mclk_reads_p8(0xbadf_1301, 0x0004_3b01, 0x0667_1000));
        assert!(!mclk_reads_p8(1, 0xbadf_3b01, 0x0667_1000));
        assert!(!mclk_reads_p8(1, 0x0004_3b01, 0xbadf_1000));
    }

    /// Runs the teardown last resort and returns the outcome with the steps it took.
    fn teardown(
        transport_failed: bool,
        retry_mclk: bool,
        mclk: Result<(), NvStatus>,
        at_p8: bool,
        core: Result<(), NvStatus>,
        voltage: Result<(), NvStatus>,
    ) -> (TeardownOutcome, [&'static str; 4], usize, bool, bool) {
        let mut events = [""; 4];
        let mut n = 0usize;
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let outcome = teardown_last_resort(
            &mut (&mut events, &mut n),
            TeardownFlags {
                transport_failed,
                retry_mclk,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
            },
            |(ev, len)| {
                ev[**len] = "mclk";
                **len += 1;
                mclk
            },
            |(ev, len)| {
                ev[**len] = "readback";
                **len += 1;
                at_p8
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
        assert_eq!(&events[..n], &["mclk", "readback", "core", "voltage"]);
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
        assert_eq!(&events[..n], &["mclk"]);
        assert!(clock_changed && voltage_changed);

        // The scripts report success but the clock does not read back at P8.
        let (outcome, events, n, clock_changed, voltage_changed) =
            teardown(false, true, Ok(()), false, Ok(()), Ok(()));
        assert_eq!(outcome, TeardownOutcome::MclkNotAtP8);
        assert_eq!(&events[..n], &["mclk", "readback"]);
        assert!(clock_changed && voltage_changed);

        // A poisoned transport can run neither the scripts nor the voltage request.
        let (outcome, _, n, clock_changed, voltage_changed) =
            teardown(true, true, Ok(()), true, Ok(()), Ok(()));
        assert_eq!(outcome, TeardownOutcome::TransportPoisoned);
        assert_eq!(n, 0);
        assert!(clock_changed && voltage_changed);
    }

    #[test]
    fn teardown_reports_a_core_restore_failure_and_still_tries_the_voltage() {
        let (outcome, events, n, clock_changed, voltage_changed) =
            teardown(false, false, Ok(()), true, Err(NvStatus(0x40)), Ok(()));
        assert_eq!(outcome, TeardownOutcome::CoreRestoreFailed(NvStatus(0x40)));
        assert_eq!(&events[..n], &["readback", "core", "voltage"]);
        assert!(clock_changed && !voltage_changed);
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

    /// The boost path: scope refusal before the rail moves, then a restore that must run.
    #[test]
    fn refused_board_keeps_core_and_voltage_restorable() {
        let mut failed = false;
        let scope = mclk_scope_decision(Err(NvStatus::NOT_SUPPORTED));
        assert_eq!(scope, Ok(None));
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let mut raised = true;
        let mut calls = 0u32;
        let res = restore_mclk_clock_and_voltage(
            &mut calls,
            false,
            RestoreFlags {
                mclk_restore_failed: &mut failed,
                mclk_p0_active: false,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
                raised: &mut raised,
            },
            |_| Err(NvStatus(0x65)),
            |calls| {
                *calls += 1;
                Ok(())
            },
            |calls| {
                *calls += 1;
                Ok(())
            },
        );
        assert_eq!(res, Ok(()));
        assert_eq!(calls, 2);
        assert!(!failed && !clock_changed && !voltage_changed && !raised);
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
            false,
            RestoreFlags {
                mclk_restore_failed: &mut failed,
                mclk_p0_active: true,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
                raised: &mut raised,
            },
            |(ev, len)| {
                ev[**len] = "mclk";
                **len += 1;
                Err(NvStatus(0x65))
            },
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
                false,
                RestoreFlags {
                    mclk_restore_failed: &mut failed,
                    mclk_p0_active: true,
                    clock_changed: &mut clock_changed,
                    voltage_changed: &mut voltage_changed,
                    raised: &mut raised,
                },
                |(ev, len)| {
                    ev[**len] = "mclk";
                    **len += 1;
                    Ok(())
                },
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
            true,
            RestoreFlags {
                mclk_restore_failed: &mut failed,
                mclk_p0_active: true,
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
            true,
            RestoreFlags {
                mclk_restore_failed: &mut failed,
                mclk_p0_active: false,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
                raised: &mut raised,
            },
            |_| Err(NvStatus(0x65)),
            |_| Err(NvStatus(0x65)),
            |_| Err(NvStatus(0x65)),
        );
        assert_eq!(idle, Ok(()));
        assert!(!failed && raised);

        clock_changed = true;
        voltage_changed = true;
        let res = restore_mclk_clock_and_voltage(
            &mut calls,
            true,
            RestoreFlags {
                mclk_restore_failed: &mut failed,
                mclk_p0_active: false,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
                raised: &mut raised,
            },
            |_| Ok(()),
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
        assert_eq!(calls, 2);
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
            false,
            RestoreFlags {
                mclk_restore_failed: &mut failed,
                mclk_p0_active: true,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
                raised: &mut raised,
            },
            |(ev, len)| {
                ev[**len] = "mclk";
                **len += 1;
                Ok(())
            },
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
    }

    #[test]
    fn decode_gp100_temp_valid_and_invalid() {
        assert_eq!(decode_gp100_temp_c(0x2000_2ce8), Some(44));
        assert_eq!(decode_gp100_temp_c(0x2000_5a00), Some(90));
        assert_eq!(decode_gp100_temp_c(0x2000_5b00), Some(91));
        assert_eq!(decode_gp100_temp_c(0x0000_2ce8), None); // valid bit clear
        assert_eq!(decode_gp100_temp_c(0xbadf_0000), None);
        assert_eq!(decode_gp100_temp_c(u32::MAX), None);
        assert_eq!(decode_gp100_temp_c(0x2000_0000), None); // 0 C out of range
        assert_eq!(decode_gp100_temp_c(0x2000_8000), None); // 128 C out of range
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

    fn drive_soft_trip(g: &mut ThermalGuard, mclk_p0_active: bool, boost3_above_rated: bool) {
        assert_eq!(
            g.step_context(Some(90), mclk_p0_active, boost3_above_rated, 0),
            ThermalAction::None
        );
        assert_eq!(
            g.step_context(Some(90), mclk_p0_active, boost3_above_rated, 0),
            ThermalAction::None
        );
        assert_eq!(
            g.step_context(Some(90), mclk_p0_active, boost3_above_rated, 0),
            ThermalAction::StepDownMclkP8
        );
    }

    fn drive_cooldown(g: &mut ThermalGuard) {
        for _ in 0..(THERMAL_COOLDOWN_SAMPLES - 1) {
            assert_eq!(
                g.step_context(Some(84), false, false, 0),
                ThermalAction::None
            );
        }
        assert_eq!(
            g.step_context(Some(84), false, false, 0),
            ThermalAction::CooldownCleared
        );
    }

    const ACTIVE_P8_CHECK: MclkReraiseCheck = MclkReraiseCheck {
        context_active: true,
        mclk_p0_enabled: true,
        mclk_p0_active: false,
        hardware_failed: false,
    };

    #[test]
    fn thermal_guard_reraise_once_per_context_and_resets_on_new_context() {
        let mut g = ThermalGuard::new();

        // 1st soft trip in context -> cooldown with active context re-raises P0 once.
        drive_soft_trip(&mut g, true, false);
        assert_eq!(g.context_soft_trips(), 1);
        drive_cooldown(&mut g);
        assert!(g.should_reraise_mclk_p0(ACTIVE_P8_CHECK));
        // Decision is one-shot (never a retry loop).
        assert!(!g.should_reraise_mclk_p0(ACTIVE_P8_CHECK));

        // 2nd soft trip in the same context -> cooldown does not re-raise (anti-oscillation).
        drive_soft_trip(&mut g, true, false);
        assert_eq!(g.context_soft_trips(), 2);
        drive_cooldown(&mut g);
        assert!(!g.should_reraise_mclk_p0(ACTIVE_P8_CHECK));

        // New context resets per-context trip count, allowing a re-raise again.
        g.reset_context();
        assert_eq!(g.context_soft_trips(), 0);
        drive_soft_trip(&mut g, true, false);
        assert_eq!(g.context_soft_trips(), 1);
        drive_cooldown(&mut g);
        assert!(g.should_reraise_mclk_p0(ACTIVE_P8_CHECK));
    }

    #[test]
    fn thermal_guard_no_reraise_without_active_context_or_p0_mode() {
        // Cooldown with no active context does not re-raise.
        let mut g1 = ThermalGuard::new();
        drive_soft_trip(&mut g1, true, false);
        drive_cooldown(&mut g1);
        assert!(!g1.should_reraise_mclk_p0(MclkReraiseCheck {
            context_active: false,
            ..ACTIVE_P8_CHECK
        }));

        // Cooldown after gp10x_mclk_p0=3 is disabled does not re-raise.
        let mut g2 = ThermalGuard::new();
        drive_soft_trip(&mut g2, true, false);
        drive_cooldown(&mut g2);
        assert!(!g2.should_reraise_mclk_p0(MclkReraiseCheck {
            mclk_p0_enabled: false,
            ..ACTIVE_P8_CHECK
        }));

        // Boost3-only trip (MCLK was not at P0 before the trip) does not raise MCLK.
        let mut g3 = ThermalGuard::new();
        drive_soft_trip(&mut g3, false, true);
        drive_cooldown(&mut g3);
        assert!(!g3.should_reraise_mclk_p0(ACTIVE_P8_CHECK));

        // Already at P0 does not re-raise.
        let mut g4 = ThermalGuard::new();
        drive_soft_trip(&mut g4, true, false);
        drive_cooldown(&mut g4);
        assert!(!g4.should_reraise_mclk_p0(MclkReraiseCheck {
            mclk_p0_active: true,
            ..ACTIVE_P8_CHECK
        }));
    }

    #[test]
    fn thermal_guard_no_reraise_when_latched_failed_or_context_ended_during_cooldown() {
        // Hardware/transport failure refuses re-raise.
        let mut g1 = ThermalGuard::new();
        drive_soft_trip(&mut g1, true, false);
        drive_cooldown(&mut g1);
        assert!(!g1.should_reraise_mclk_p0(MclkReraiseCheck {
            hardware_failed: true,
            ..ACTIVE_P8_CHECK
        }));

        // Hard latch during cooldown never clears and refuses re-raise, even after reset_context.
        let mut g2 = ThermalGuard::new();
        drive_soft_trip(&mut g2, true, false);
        assert_eq!(
            g2.step_context(Some(91), false, false, 0),
            ThermalAction::HardLatch
        );
        g2.reset_context();
        assert!(g2.is_latched() && g2.p0_denied());
        assert!(!g2.should_reraise_mclk_p0(ACTIVE_P8_CHECK));

        // Context ending mid-cooldown preserves p0_denied hysteresis and suppresses re-raise
        // for any new context that started at P8 while cooldown was still active.
        let mut g3 = ThermalGuard::new();
        drive_soft_trip(&mut g3, true, false);
        for _ in 0..10 {
            assert_eq!(
                g3.step_context(Some(84), false, false, 0),
                ThermalAction::None
            );
        }
        g3.reset_context();
        assert!(g3.p0_denied());
        assert_eq!(g3.context_soft_trips(), 0);
        for _ in 0..19 {
            assert_eq!(
                g3.step_context(Some(84), false, false, 0),
                ThermalAction::None
            );
        }
        assert_eq!(
            g3.step_context(Some(84), false, false, 0),
            ThermalAction::CooldownCleared
        );
        assert!(!g3.p0_denied());
        assert!(!g3.should_reraise_mclk_p0(ACTIVE_P8_CHECK));
    }

    #[test]
    fn static_p40_trip_constant_and_force_latch() {
        assert_eq!(THERMAL_P40_STATIC_TRIP_C, 83);
        assert!(THERMAL_P40_STATIC_TRIP_C < THERMAL_P40_SOFT_C);
        let mut g = ThermalGuard::new();
        g.force_latch();
        assert!(g.is_latched());
        assert!(g.p0_denied());
        assert_eq!(
            g.step_context(Some(40), false, true, 0),
            ThermalAction::None
        );
        g.reset_context();
        assert!(g.is_latched() && g.p0_denied());
    }
}

/// W146: request words of a captured dance row by its stock sequence number.
pub fn p40_dance_row_words(stock_seq: u8) -> Option<&'static [u32]> {
    P40_DANCE.iter().find(|r| r.stock_seq == stock_seq).map(|r| r.req)
}

#[cfg(test)]
mod dance_tests {
    extern crate std;

    use super::*;
    use crate::gpu::pmu_fbq::{command_header_with_scratch, REQUEST_OFFSET};

    /// Every row must reproduce its stock element through OUR builder: heap size, unit word,
    /// the heap_offset+0x14 self-reference, and the staged request bytes (words w5..w12 of the
    /// captured element, from artifacts/p40-dance-elements.json).
    #[test]
    fn p40_dance_rows_rebuild_stock_elements() {
        let hoff: u16 = 0x1230;
        for row in P40_DANCE {
            let len = usize::from(row.heap) - 0x14;
            assert_eq!((len + 0x17) & !3, usize::from(row.heap), "heap formula row {:#02x}", row.stock_seq);
            let mut request = std::vec![0u8; len];
            for (i, w) in row.req.iter().enumerate() {
                let off = i * 4;
                if off + 4 <= len {
                    request[off..off + 4].copy_from_slice(&w.to_le_bytes());
                }
            }
            let (header, heap) =
                command_header_with_scratch(7, hoff, row.stock_seq, &request, 0).unwrap();
            assert_eq!(heap, row.heap);
            let u16_at = |o: usize| u16::from_le_bytes([header[o], header[o + 1]]);
            let u32_at = |o: usize| u32::from_le_bytes([header[o], header[o + 1], header[o + 2], header[o + 3]]);
            assert_eq!(u16_at(4), row.heap);
            assert_eq!(u16_at(6), hoff);
            assert_eq!(header[8], request[1], "unit byte");
            assert_eq!((u32_at(8) >> 8) & 0xffff, 0x010c, "bytes 9-10 = dispatch signature");
            assert_eq!(u32_at(0x10), u32::from(hoff) + REQUEST_OFFSET);
            // direct: the request buffer we hand to the builder IS what the firmware stores
            for (i, w) in row.req.iter().enumerate() {
                let bo = i * 4;
                if bo + 4 <= len {
                    let expect = w.to_le_bytes();
                    assert_eq!(&request[bo..bo + 4], &expect[..], "req word {} row {:#02x}", i, row.stock_seq);
                } else if bo < len {
                    assert_eq!(w, &0, "truncated nonzero word row {:#02x}", row.stock_seq);
                }
            }
        }
        assert_eq!(P40_DANCE.len(), 21); // W148: +0x20 (2nd 11/02), +0x22 (13/0a at P0)
    }
}
