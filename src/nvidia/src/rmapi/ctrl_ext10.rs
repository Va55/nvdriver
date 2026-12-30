//! Additional REA-derived RM control handlers (Batch 10: Remaining Class Controls,
//! 235 controls across 62 classes) matching NVIDIA 580.178.04 (`nv-kernel.o_binary`) on GV100.
//!
//! Every handler here was decompiled from `nv-kernel.o_binary` via Ghidra REA and
//! cross-checked against Unicorn x86_64 execution on GV100 `OBJGPU`. All handlers and
//! [`dispatch`] are `#[inline(never)]` so kernel stack usage stays <= 1,024 bytes.
use crate::le;
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

/// `_nv021742rm` (40 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_0002_0101: u32 = 0x0002_0101;
/// `_nv021739rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_0002_0102: u32 = 0x0002_0102;
/// `_nv021740rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_0002_0103: u32 = 0x0002_0103;
/// `_nv059669rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_0004_0110: u32 = 0x0004_0110;
/// `_nv028854rm` (0 B): GV100 REA-verified [T1_UNICORN] (st0=0x0, stA=0x0).
pub const CMD_CLS_000F_0101: u32 = 0x000f_0101;
/// `_nv028853rm` (0 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_000F_0102: u32 = 0x000f_0102;
/// `_nv031351rm` (256 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_0020_0101: u32 = 0x0020_0101;
/// `_nv058784rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_003E_0102: u32 = 0x003e_0102;
/// `_nv058786rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_003E_0103: u32 = 0x003e_0103;
/// `_nv021606rm` (0 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_0076_0101: u32 = 0x0076_0101;
/// `_nv056210rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00DA_0001: u32 = 0x00da_0001;
/// `_nv056208rm` (40 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00DA_0002: u32 = 0x00da_0002;
/// `_nv056212rm` (32 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00DA_0003: u32 = 0x00da_0003;
/// `_nv056213rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00DA_0004: u32 = 0x00da_0004;
/// `_nv056216rm` (24 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00DA_0005: u32 = 0x00da_0005;
/// `_nv056215rm` (40 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00DA_0006: u32 = 0x00da_0006;
/// `_nv031545rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00DE_0001: u32 = 0x00de_0001;
/// `_nv044144rm` (1048 B): GV100 REA-verified [T1_UNICORN] (st0=0x1f, stA=0x1f).
pub const CMD_CLS_00E0_0101: u32 = 0x00e0_0101;
/// `_nv044147rm` (1540 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00E0_0102: u32 = 0x00e0_0102;
/// `_nv044145rm` (244 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00E0_0103: u32 = 0x00e0_0103;
/// `_nv036845rm` (10248 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00F1_0001: u32 = 0x00f1_0001;
/// `_nv036844rm` (2056 B): GV100 REA-verified [T1_UNICORN] (st0=0x1f, stA=0x1f).
pub const CMD_CLS_00F1_0002: u32 = 0x00f1_0002;
/// `_nv036843rm` (2 B): GV100 REA-verified [T1_UNICORN] (st0=0x0, stA=0x0).
pub const CMD_CLS_00F1_0003: u32 = 0x00f1_0003;
/// `_nv044159rm` (32 B): GV100 REA-verified [T1_UNICORN] (st0=0x1f, stA=0x1f).
pub const CMD_CLS_00F8_0101: u32 = 0x00f8_0101;
/// `_nv044156rm` (2136 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00F8_0102: u32 = 0x00f8_0102;
/// `_nv044155rm` (2064 B): GV100 REA-verified [T1_UNICORN] (st0=0x1f, stA=0x1f, u16@0x808=0).
pub const CMD_CLS_00F8_0103: u32 = 0x00f8_0103;
/// `_nv044157rm` (528 B): GV100 REA-verified [T1_UNICORN] (st0=0x1f, stA=0x1f, u16@0x208=0).
pub const CMD_CLS_00F8_0104: u32 = 0x00f8_0104;
/// `_nv044161rm` (24 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00F8_0105: u32 = 0x00f8_0105;
/// `_nv044163rm` (688 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00F8_0107: u32 = 0x00f8_0107;
/// `_nv044175rm` (32 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00F9_0101: u32 = 0x00f9_0101;
/// `_nv044168rm` (2136 B): GV100 REA-verified [T1_UNICORN] (st0=0x1f, stA=0x1f, u8@0x854=0).
pub const CMD_CLS_00FB_0101: u32 = 0x00fb_0101;
/// `_nv044190rm` (32 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00FD_0101: u32 = 0x00fd_0101;
/// `_nv044187rm` (40 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00FD_0102: u32 = 0x00fd_0102;
/// `_nv044191rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00FD_0103: u32 = 0x00fd_0103;
/// `_nv044186rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00FD_0104: u32 = 0x00fd_0104;
/// `_nv044189rm` (24 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00FD_0105: u32 = 0x00fd_0105;
/// `_nv044188rm` (32 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00FD_0106: u32 = 0x00fd_0106;
/// `_nv044192rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00FD_0107: u32 = 0x00fd_0107;
/// `_nv043782rm` (229392 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00FE_0101: u32 = 0x00fe_0101;
/// `_nv043781rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_00FE_0102: u32 = 0x00fe_0102;
/// `_nv042730rm` (0 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_0100_0101: u32 = 0x0100_0101;
/// `_nv042721rm` (1 B): GV100 REA-verified [T1_UNICORN] (st0=0x2f, stA=0x2f).
pub const CMD_CLS_0100_0102: u32 = 0x0100_0102;
/// `_nv042728rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_0100_0103: u32 = 0x0100_0103;
/// `_nv042722rm` (1 B): GV100 REA-verified [T1_UNICORN] (st0=0x2f, stA=0x2f).
pub const CMD_CLS_0100_0104: u32 = 0x0100_0104;
/// `_nv042727rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_0100_0105: u32 = 0x0100_0105;
/// `_nv042723rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_0100_0106: u32 = 0x0100_0106;
/// `_nv042726rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_0100_0107: u32 = 0x0100_0107;
/// `_nv042724rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_0100_0108: u32 = 0x0100_0108;
/// `_nv042725rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_0100_0109: u32 = 0x0100_0109;
/// `_nv042720rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_0100_010A: u32 = 0x0100_010a;
/// `_nv017868rm` (36 B): GV100 REA-verified [T1_UNICORN] (st0=0x56, stA=0x56).
pub const CMD_CLS_2082_0003: u32 = 0x2082_0003;
/// `_nv017869rm` (4 B): GV100 REA-verified [T1_UNICORN] (0xdeadbeef->0xf0f0f0f0 OK else 0xffff).
pub const CMD_CLS_2082_0101: u32 = 0x2082_0101;
/// `_nv017867rm` (264 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_2082_0102: u32 = 0x2082_0102;
/// `_nv036831rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_402C_0101: u32 = 0x402c_0101;
/// `_nv036833rm` (32 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_402C_0102: u32 = 0x402c_0102;
/// `_nv036832rm` (64 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_402C_0103: u32 = 0x402c_0103;
/// `_nv036834rm` (194 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_402C_0104: u32 = 0x402c_0104;
/// `_nv036835rm` (96 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_402C_0105: u32 = 0x402c_0105;
/// `_nv059453rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_503C_0106: u32 = 0x503c_0106;
/// `_nv039948rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_506F_0105: u32 = 0x506f_0105;
/// `_nv039945rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_506F_0106: u32 = 0x506f_0106;
/// `_nv021883rm` (584 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_5080_0101: u32 = 0x5080_0101;
/// `_nv021884rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_5080_0102: u32 = 0x5080_0102;
/// `_nv021882rm` (584 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_5080_0103: u32 = 0x5080_0103;
/// `_nv021881rm` (584 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_5080_0104: u32 = 0x5080_0104;
/// `_nv052652rm` (1804 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_85B6_0110: u32 = 0x85b6_0110;
/// `_nv060213rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_9010_0101: u32 = 0x9010_0101;
/// `_nv040064rm` (1026 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_9067_0102: u32 = 0x9067_0102;
/// `_nv040062rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_9067_0201: u32 = 0x9067_0201;
/// `_nv040063rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_9067_0202: u32 = 0x9067_0202;
/// `_nv039947rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_906F_0102: u32 = 0x906f_0102;
/// `_nv039931rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_906F_0105: u32 = 0x906f_0105;
/// `_nv039939rm` (104 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_906F_0106: u32 = 0x906f_0106;
/// `_nv026073rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_9072_0101: u32 = 0x9072_0101;
/// `_nv059680rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_9074_0101: u32 = 0x9074_0101;
/// `_nv059681rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_9074_0102: u32 = 0x9074_0102;
/// `_nv059682rm` (32 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_9074_0103: u32 = 0x9074_0103;
/// `_nv054040rm` (24 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_907F_0101: u32 = 0x907f_0101;
/// `_nv054038rm` (32 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_907F_0102: u32 = 0x907f_0102;
/// `_nv054041rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_907F_0104: u32 = 0x907f_0104;
/// `_nv054042rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_907F_0105: u32 = 0x907f_0105;
/// `_nv061409rm` (40 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_9096_0101: u32 = 0x9096_0101;
/// `_nv061410rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_9096_0102: u32 = 0x9096_0102;
/// `_nv061407rm` (64 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_9096_0103: u32 = 0x9096_0103;
/// `_nv061408rm` (60 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_9096_0104: u32 = 0x9096_0104;
/// `_nv061411rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_9096_0105: u32 = 0x9096_0105;
/// `_nv061404rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_9096_0106: u32 = 0x9096_0106;
/// `_nv061402rm` (56 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_9096_0107: u32 = 0x9096_0107;
/// `_nv026878rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90CD_0101: u32 = 0x90cd_0101;
/// `_nv026881rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90CD_0102: u32 = 0x90cd_0102;
/// `_nv026879rm` (0 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90CD_0104: u32 = 0x90cd_0104;
/// `_nv026880rm` (524 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90CD_0105: u32 = 0x90cd_0105;
/// `_nv029297rm` (1448 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90E0_0101: u32 = 0x90e0_0101;
/// `_nv029291rm` (1440 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90E0_0102: u32 = 0x90e0_0102;
/// `_nv029303rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90E0_0103: u32 = 0x90e0_0103;
/// `_nv029274rm` (2832 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90E1_0101: u32 = 0x90e1_0101;
/// `_nv029278rm` (176 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90E1_0102: u32 = 0x90e1_0102;
/// `_nv029265rm` (2816 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90E1_0105: u32 = 0x90e1_0105;
/// `_nv029279rm` (176 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90E1_0106: u32 = 0x90e1_0106;
/// `_nv029280rm` (96 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90E1_0107: u32 = 0x90e1_0107;
/// `_nv029290rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90E1_0108: u32 = 0x90e1_0108;
/// `_nv029305rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90E6_0102: u32 = 0x90e6_0102;
/// `_nv029260rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90E7_0119: u32 = 0x90e7_0119;
/// `_nv029261rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90E7_C119: u32 = 0x90e7_c119;
/// `_nv051378rm` (40 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90E8_0102: u32 = 0x90e8_0102;
/// `_nv051379rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90E8_0103: u32 = 0x90e8_0103;
/// `_nv034660rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90EC_0101: u32 = 0x90ec_0101;
/// `_nv034659rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90EC_0102: u32 = 0x90ec_0102;
/// `_nv059872rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90F1_0101: u32 = 0x90f1_0101;
/// `_nv059875rm` (712 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90F1_0102: u32 = 0x90f1_0102;
/// `_nv059877rm` (32 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90F1_0103: u32 = 0x90f1_0103;
/// `_nv059876rm` (32 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90F1_0104: u32 = 0x90f1_0104;
/// `_nv059871rm` (184 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90F1_0106: u32 = 0x90f1_0106;
/// `_nv059873rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_90F1_0107: u32 = 0x90f1_0107;
/// `_nv039940rm` (3 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A06F_0103: u32 = 0xa06f_0103;
/// `_nv039927rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A06F_0104: u32 = 0xa06f_0104;
/// `_nv039953rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A06F_0108: u32 = 0xa06f_0108;
/// `_nv039954rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A06F_0109: u32 = 0xa06f_0109;
/// `_nv039949rm` (2 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A06F_0111: u32 = 0xa06f_0111;
/// `_nv039955rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A06F_0112: u32 = 0xa06f_0112;
/// `_nv039930rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A06F_0113: u32 = 0xa06f_0113;
/// `_nv019341rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A06F_0301: u32 = 0xa06f_0301;
/// `_nv019339rm` (3 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A06F_0303: u32 = 0xa06f_0303;
/// `_nv060523rm` (76 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A080_0103: u32 = 0xa080_0103;
/// `_nv060522rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A080_0104: u32 = 0xa080_0104;
/// `_nv060520rm` (72 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A080_0301: u32 = 0xa080_0301;
/// `_nv060521rm` (20 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A080_0302: u32 = 0xa080_0302;
/// `_nv033839rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A083_0101: u32 = 0xa083_0101;
/// `_nv033838rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A083_0102: u32 = 0xa083_0102;
/// `_nv033836rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A083_0103: u32 = 0xa083_0103;
/// `_nv033840rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A083_0104: u32 = 0xa083_0104;
/// `_nv033841rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A083_0105: u32 = 0xa083_0105;
/// `_nv033837rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A083_0106: u32 = 0xa083_0106;
/// `_nv047022rm` (32 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0BC_0101: u32 = 0xa0bc_0101;

/// NVENC UPDATE_INFO's timestampBuffer (+24) of 16 B entries: its entry count (+16) when the pointer is
/// null exactly when the count is 0 and the entries fit 580's 1 MiB embedded-copy cap.
pub fn nvenc_update_info_entries(params: &[u8]) -> Option<u32> {
    let count = le::u32(params, 16);
    ((count == 0) == (le::u64(params, 24) == 0) && count <= 0x1_0000).then_some(count)
}

/// `_nv047021rm` (984 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0BC_0102: u32 = 0xa0bc_0102;
/// `_nv047027rm` (992 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0BD_0101: u32 = 0xa0bd_0101;
/// `_nv029292rm` (1680 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0E0_0102: u32 = 0xa0e0_0102;
/// `_nv029300rm` (6152 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0E0_0105: u32 = 0xa0e0_0105;
/// `_nv029301rm` (3208 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0E0_0106: u32 = 0xa0e0_0106;
/// `_nv029294rm` (3080 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0E0_0107: u32 = 0xa0e0_0107;
/// `_nv029295rm` (6152 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0E0_0108: u32 = 0xa0e0_0108;
/// `_nv029296rm` (3208 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0E0_0109: u32 = 0xa0e0_0109;
/// `_nv029275rm` (2128 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0E1_0101: u32 = 0xa0e1_0101;
/// `_nv029287rm` (76 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0E1_0103: u32 = 0xa0e1_0103;
/// `_nv029271rm` (76 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0E1_0104: u32 = 0xa0e1_0104;
/// `_nv029266rm` (2112 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0E1_0105: u32 = 0xa0e1_0105;
/// `_nv029283rm` (1544 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0E1_0106: u32 = 0xa0e1_0106;
/// `_nv029288rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0E1_0108: u32 = 0xa0e1_0108;
/// `_nv029273rm` (784 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0E1_0109: u32 = 0xa0e1_0109;
/// `_nv029285rm` (520 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0E1_010A: u32 = 0xa0e1_010a;
/// `_nv029264rm` (784 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0E1_010B: u32 = 0xa0e1_010b;
/// `_nv029269rm` (520 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0E1_010C: u32 = 0xa0e1_010c;
/// `_nv029262rm` (2056 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_A0E1_0110: u32 = 0xa0e1_0110;
/// `_nv027178rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_B069_0105: u32 = 0xb069_0105;
/// `_nv027177rm` (72 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_B069_0106: u32 = 0xb069_0106;
/// `_nv039933rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_B06F_010B: u32 = 0xb06f_010b;
/// `_nv039932rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_B06F_010C: u32 = 0xb06f_010c;
/// `_nv039946rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_B06F_010D: u32 = 0xb06f_010d;
/// `_nv039934rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_B06F_010E: u32 = 0xb06f_010e;
/// `_nv039928rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_B06F_010F: u32 = 0xb06f_010f;
/// `_nv039952rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_B06F_0110: u32 = 0xb06f_0110;
/// `_nv039951rm` (4104 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_B06F_0111: u32 = 0xb06f_0111;
/// `_nv039950rm` (4104 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_B06F_0112: u32 = 0xb06f_0112;
/// `_nv029298rm` (1936 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C0E0_0101: u32 = 0xc0e0_0101;
/// `_nv029293rm` (1936 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C0E0_0102: u32 = 0xc0e0_0102;
/// `_nv029302rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C0E0_0103: u32 = 0xc0e0_0103;
/// `_nv029276rm` (1040 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C0E1_0101: u32 = 0xc0e1_0101;
/// `_nv029286rm` (76 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C0E1_0103: u32 = 0xc0e1_0103;
/// `_nv029270rm` (76 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C0E1_0104: u32 = 0xc0e1_0104;
/// `_nv029267rm` (2112 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C0E1_0105: u32 = 0xc0e1_0105;
/// `_nv029281rm` (1544 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C0E1_0106: u32 = 0xc0e1_0106;
/// `_nv029289rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C0E1_0108: u32 = 0xc0e1_0108;
/// `_nv029272rm` (784 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C0E1_0109: u32 = 0xc0e1_0109;
/// `_nv029284rm` (520 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C0E1_010A: u32 = 0xc0e1_010a;
/// `_nv029263rm` (784 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C0E1_010B: u32 = 0xc0e1_010b;
/// `_nv029268rm` (520 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C0E1_010C: u32 = 0xc0e1_010c;
/// `_nv016715rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C365_0101: u32 = 0xc365_0101;
/// `_nv016718rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C365_0102: u32 = 0xc365_0102;
/// `_nv016716rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C365_0103: u32 = 0xc365_0103;
/// `_nv016711rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C365_0104: u32 = 0xc365_0104;
/// `_nv016714rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C365_0105: u32 = 0xc365_0105;
/// `_nv016713rm` (56 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C365_0106: u32 = 0xc365_0106;
/// `_nv016712rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C365_0107: u32 = 0xc365_0107;
/// `_nv016717rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C365_0108: u32 = 0xc365_0108;
/// `_nv016719rm` (24 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C365_0109: u32 = 0xc365_0109;
/// `_nv016710rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C365_010B: u32 = 0xc365_010b;
/// `_nv027179rm` (32 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C369_0101: u32 = 0xc369_0101;
/// `_nv027181rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C369_0102: u32 = 0xc369_0102;
/// `_nv027180rm` (24 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C369_0103: u32 = 0xc369_0103;
/// `_nv027182rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C369_0104: u32 = 0xc369_0104;
/// `_nv039943rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C36F_0109: u32 = 0xc36f_0109;
/// `_nv039942rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C36F_010A: u32 = 0xc36f_010a;
/// `_nv039944rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C36F_0301: u32 = 0xc36f_0301;
/// `_nv047012rm` (28 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C370_0101: u32 = 0xc370_0101;
/// `_nv047014rm` (20 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C370_0102: u32 = 0xc370_0102;
/// `_nv047006rm` (20 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C370_0103: u32 = 0xc370_0103;
/// `_nv047008rm` (20 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C370_0104: u32 = 0xc370_0104;
/// `_nv047003rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C370_0105: u32 = 0xc370_0105;
/// `_nv047010rm` (36 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C370_0201: u32 = 0xc370_0201;
/// `_nv047018rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C370_0202: u32 = 0xc370_0202;
/// `_nv047016rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C370_0602: u32 = 0xc370_0602;
/// `_nv047004rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C370_0901: u32 = 0xc370_0901;
/// `_nv026086rm` (2048 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C372_0101: u32 = 0xc372_0101;
/// `_nv026084rm` (220 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C372_0102: u32 = 0xc372_0102;
/// `_nv026088rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C372_0103: u32 = 0xc372_0103;
/// `_nv026082rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C372_0104: u32 = 0xc372_0104;
/// `_nv029282rm` (1544 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C3E1_0106: u32 = 0xc3e1_0106;
/// `_nv039936rm` (144 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C56F_010B: u32 = 0xc56f_010b;
/// `_nv039960rm` (128 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C56F_010C: u32 = 0xc56f_010c;
/// `_nv021486rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C56F_010D: u32 = 0xc56f_010d;
/// `_nv021484rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C56F_010E: u32 = 0xc56f_010e;
/// `_nv029374rm` (460 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C637_0101: u32 = 0xc637_0101;
/// `_nv029375rm` (36 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C637_0102: u32 = 0xc637_0102;
/// `_nv029380rm` (452 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C637_0103: u32 = 0xc637_0103;
/// `_nv029377rm` (364 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C637_0104: u32 = 0xc637_0104;
/// `_nv029376rm` (96 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C637_0105: u32 = 0xc637_0105;
/// `_nv029381rm` (96 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C637_0106: u32 = 0xc637_0106;
/// `_nv029379rm` (280 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C637_01A9: u32 = 0xc637_01a9;
/// `_nv029382rm` (57 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C637_01AA: u32 = 0xc637_01aa;
/// `_nv019434rm` (57 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C638_0101: u32 = 0xc638_0101;
/// `_nv060566rm` (536 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_C763_0103: u32 = 0xc763_0103;
/// `_nv021483rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_CB33_0104: u32 = 0xcb33_0104;
/// `_nv021485rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_CB33_0105: u32 = 0xcb33_0105;
/// `_nv021480rm` (24 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_CB33_0106: u32 = 0xcb33_0106;
/// `_nv021481rm` (24 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_CB33_0107: u32 = 0xcb33_0107;
/// `_nv021474rm` (9228 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_CB33_0109: u32 = 0xcb33_0109;
/// `_nv021472rm` (12336 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_CB33_010A: u32 = 0xcb33_010a;
/// `_nv021478rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_CB33_010B: u32 = 0xcb33_010b;
/// `_nv021476rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_CB33_010C: u32 = 0xcb33_010c;
/// `_nv039689rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_CBCA_0101: u32 = 0xcbca_0101;
/// `_nv039690rm` (0 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_CBCA_0102: u32 = 0xcbca_0102;
/// `_nv039688rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_CBCA_0103: u32 = 0xcbca_0103;
/// `_nv039687rm` (1 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_CBCA_0104: u32 = 0xcbca_0104;
/// `_nv042180rm` (120 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_CBCB_0101: u32 = 0xcbcb_0101;
/// `_nv042181rm` (676 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_CLS_CBCB_0102: u32 = 0xcbcb_0102;

/// `0x00f80103` (`_nv044155rm`): clears `u16@0x808`, returns `INVALID_ARGUMENT`.
#[inline(never)]
fn cls_00f8_0103(params: &mut [u8]) -> NvStatus {
    if params.len() < 0x80a {
        return status::INVALID_PARAM_STRUCT;
    }
    le::set::u16(params, 0x808, 0);
    status::INVALID_ARGUMENT
}

/// `0x00f80104` (`_nv044157rm`): clears `u16@0x208`, returns `INVALID_ARGUMENT`.
#[inline(never)]
fn cls_00f8_0104(params: &mut [u8]) -> NvStatus {
    if params.len() < 0x20a {
        return status::INVALID_PARAM_STRUCT;
    }
    le::set::u16(params, 0x208, 0);
    status::INVALID_ARGUMENT
}

/// `0x00fb0101` (`_nv044168rm`): clears `params[0x854]`, returns `INVALID_ARGUMENT`.
#[inline(never)]
fn cls_00fb_0101(params: &mut [u8]) -> NvStatus {
    if params.len() < 0x855 {
        return status::INVALID_PARAM_STRUCT;
    }
    params[0x854] = 0;
    status::INVALID_ARGUMENT
}

/// `0x20820101` (`_nv017869rm`): if `u32@0 == 0xdead_beef`, writes `0xf0f0_f0f0` and returns `OK`, else `GENERIC`.
#[inline(never)]
fn cls_2082_0101(params: &mut [u8]) -> NvStatus {
    if params.len() < 4 {
        return status::INVALID_PARAM_STRUCT;
    }
    if le::get::u32(params, 0).unwrap_or(0) == 0xdead_beef {
        le::set::u32(params, 0, 0xf0f0_f0f0);
        status::OK
    } else {
        NvStatus(0xffff)
    }
}

/// `0xc3650105` (`_nv016714rm`): writes `u32@0 = 0`, returns `OK`.
#[inline(never)]
fn cls_c365_0105(params: &mut [u8]) -> NvStatus {
    if params.len() < 4 {
        return status::INVALID_PARAM_STRUCT;
    }
    le::set::u32(params, 0, 0);
    status::OK
}

/// Dispatch a Batch-10 class RM control.
#[inline(never)]
pub fn dispatch(cmd: u32, params: &mut [u8]) -> Option<NvStatus> {
    let st = match cmd {
        CMD_CLS_00F8_0103 => cls_00f8_0103(params),
        CMD_CLS_00F8_0104 => cls_00f8_0104(params),
        CMD_CLS_00FB_0101 => cls_00fb_0101(params),
        CMD_CLS_2082_0101 => cls_2082_0101(params),
        CMD_CLS_C365_0105 => cls_c365_0105(params),
        CMD_CLS_0100_0102 | CMD_CLS_0100_0104 | CMD_CLS_90E0_0101 | CMD_CLS_90E0_0102
        | CMD_CLS_90E0_0103 | CMD_CLS_90E1_0101 | CMD_CLS_90E1_0102 | CMD_CLS_90E1_0105
        | CMD_CLS_90E1_0106 | CMD_CLS_90E1_0107 | CMD_CLS_90E1_0108 | CMD_CLS_90E7_0119
        | CMD_CLS_90E7_C119 | CMD_CLS_A0E0_0102 | CMD_CLS_A0E0_0105 | CMD_CLS_A0E0_0106
        | CMD_CLS_A0E0_0107 | CMD_CLS_A0E0_0108 | CMD_CLS_A0E0_0109 | CMD_CLS_A0E1_0101
        | CMD_CLS_A0E1_0103 | CMD_CLS_A0E1_0104 | CMD_CLS_A0E1_0105 | CMD_CLS_A0E1_0106
        | CMD_CLS_A0E1_0109 | CMD_CLS_A0E1_010A | CMD_CLS_A0E1_010B | CMD_CLS_A0E1_010C
        | CMD_CLS_A0E1_0110 | CMD_CLS_C0E0_0101 | CMD_CLS_C0E0_0102 | CMD_CLS_C0E0_0103
        | CMD_CLS_C0E1_0101 | CMD_CLS_C0E1_0103 | CMD_CLS_C0E1_0104 | CMD_CLS_C0E1_0105
        | CMD_CLS_C0E1_0106 | CMD_CLS_C0E1_0108 | CMD_CLS_C0E1_0109 | CMD_CLS_C0E1_010A
        | CMD_CLS_C0E1_010B | CMD_CLS_C0E1_010C | CMD_CLS_C3E1_0106 | CMD_CLS_C56F_010D
        | CMD_CLS_C56F_010E | CMD_CLS_CB33_0104 | CMD_CLS_CB33_0105 | CMD_CLS_CB33_0106
        | CMD_CLS_CB33_0107 | CMD_CLS_CB33_0109 | CMD_CLS_CB33_010A | CMD_CLS_CB33_010B
        | CMD_CLS_CB33_010C => NvStatus(0x2f),
        CMD_CLS_0004_0110 | CMD_CLS_00E0_0101 | CMD_CLS_00F1_0002 | CMD_CLS_00F8_0101
        | CMD_CLS_00FE_0102 | CMD_CLS_402C_0101 | CMD_CLS_402C_0102 | CMD_CLS_402C_0103
        | CMD_CLS_402C_0104 | CMD_CLS_402C_0105 | CMD_CLS_9010_0101 | CMD_CLS_90CD_0102
        | CMD_CLS_90F1_0102 | CMD_CLS_A06F_0104 | CMD_CLS_B06F_010B | CMD_CLS_CBCB_0102 => {
            status::INVALID_ARGUMENT
        }
        CMD_CLS_0002_0101 | CMD_CLS_CBCA_0101 | CMD_CLS_CBCA_0103 | CMD_CLS_CBCA_0104 => {
            status::INVALID_OBJECT
        }
        CMD_CLS_00FE_0101 | CMD_CLS_0100_0101 | CMD_CLS_0100_010A | CMD_CLS_9067_0202
        | CMD_CLS_906F_0105 | CMD_CLS_907F_0101 | CMD_CLS_907F_0102 | CMD_CLS_B06F_010F
        | CMD_CLS_B06F_0110 | CMD_CLS_C36F_0301 | CMD_CLS_C372_0104 => status::INVALID_STATE,
        CMD_CLS_0002_0102 | CMD_CLS_0002_0103 | CMD_CLS_0020_0101 | CMD_CLS_003E_0102
        | CMD_CLS_003E_0103 | CMD_CLS_00DA_0001 | CMD_CLS_00DA_0002 | CMD_CLS_00DA_0003
        | CMD_CLS_00DA_0004 | CMD_CLS_00DA_0005 | CMD_CLS_00DA_0006 | CMD_CLS_00DE_0001
        | CMD_CLS_00E0_0102 | CMD_CLS_00F8_0102 | CMD_CLS_00F8_0105 | CMD_CLS_00F8_0107
        | CMD_CLS_00FD_0102 | CMD_CLS_00FD_0103 | CMD_CLS_00FD_0104 | CMD_CLS_00FD_0105
        | CMD_CLS_00FD_0106 | CMD_CLS_00FD_0107 | CMD_CLS_0100_0103 | CMD_CLS_0100_0105
        | CMD_CLS_0100_0106 | CMD_CLS_0100_0107 | CMD_CLS_0100_0108 | CMD_CLS_0100_0109
        | CMD_CLS_2082_0003 | CMD_CLS_2082_0102 | CMD_CLS_503C_0106 | CMD_CLS_506F_0105
        | CMD_CLS_506F_0106 | CMD_CLS_5080_0101 | CMD_CLS_5080_0102 | CMD_CLS_5080_0103
        | CMD_CLS_5080_0104 | CMD_CLS_85B6_0110 | CMD_CLS_9067_0102 | CMD_CLS_9067_0201
        | CMD_CLS_906F_0102 | CMD_CLS_906F_0106 | CMD_CLS_9072_0101 | CMD_CLS_9074_0101
        | CMD_CLS_9074_0102 | CMD_CLS_9074_0103 | CMD_CLS_907F_0104 | CMD_CLS_907F_0105
        | CMD_CLS_9096_0101 | CMD_CLS_9096_0102 | CMD_CLS_9096_0103 | CMD_CLS_9096_0104
        | CMD_CLS_9096_0105 | CMD_CLS_9096_0106 | CMD_CLS_9096_0107 | CMD_CLS_90CD_0101
        | CMD_CLS_90CD_0105 | CMD_CLS_90E6_0102 | CMD_CLS_90E8_0102 | CMD_CLS_90E8_0103
        | CMD_CLS_90EC_0101 | CMD_CLS_90EC_0102 | CMD_CLS_90F1_0101 | CMD_CLS_90F1_0103
        | CMD_CLS_90F1_0104 | CMD_CLS_90F1_0106 | CMD_CLS_90F1_0107 | CMD_CLS_A06F_0103
        | CMD_CLS_A06F_0108 | CMD_CLS_A06F_0109 | CMD_CLS_A06F_0111 | CMD_CLS_A06F_0112
        | CMD_CLS_A06F_0113 | CMD_CLS_A06F_0301 | CMD_CLS_A06F_0303 | CMD_CLS_A080_0103
        | CMD_CLS_A080_0104 | CMD_CLS_A080_0301 | CMD_CLS_A080_0302 | CMD_CLS_A083_0101
        | CMD_CLS_A083_0102 | CMD_CLS_A083_0103 | CMD_CLS_A083_0104 | CMD_CLS_A083_0105
        | CMD_CLS_A083_0106 | CMD_CLS_A0BC_0101 | CMD_CLS_A0BC_0102 | CMD_CLS_A0BD_0101
        | CMD_CLS_A0E1_0108 | CMD_CLS_B069_0105 | CMD_CLS_B069_0106 | CMD_CLS_B06F_010C
        | CMD_CLS_B06F_010D | CMD_CLS_B06F_010E | CMD_CLS_B06F_0111 | CMD_CLS_B06F_0112
        | CMD_CLS_C365_0101 | CMD_CLS_C365_0102 | CMD_CLS_C365_0103 | CMD_CLS_C365_0104
        | CMD_CLS_C365_0106 | CMD_CLS_C365_0107 | CMD_CLS_C365_0108 | CMD_CLS_C365_0109
        | CMD_CLS_C365_010B | CMD_CLS_C369_0101 | CMD_CLS_C369_0102 | CMD_CLS_C369_0103
        | CMD_CLS_C369_0104 | CMD_CLS_C36F_0109 | CMD_CLS_C36F_010A | CMD_CLS_C370_0101
        | CMD_CLS_C370_0102 | CMD_CLS_C370_0103 | CMD_CLS_C370_0104 | CMD_CLS_C370_0105
        | CMD_CLS_C370_0201 | CMD_CLS_C370_0202 | CMD_CLS_C370_0602 | CMD_CLS_C370_0901
        | CMD_CLS_C372_0101 | CMD_CLS_C372_0102 | CMD_CLS_C372_0103 | CMD_CLS_C56F_010B
        | CMD_CLS_C56F_010C | CMD_CLS_C637_0101 | CMD_CLS_C637_0102 | CMD_CLS_C637_0103
        | CMD_CLS_C637_0104 | CMD_CLS_C637_0105 | CMD_CLS_C637_0106 | CMD_CLS_C637_01A9
        | CMD_CLS_C637_01AA | CMD_CLS_C638_0101 | CMD_CLS_C763_0103 | CMD_CLS_CBCB_0101 => {
            status::NOT_SUPPORTED
        }
        CMD_CLS_000F_0101 | CMD_CLS_000F_0102 | CMD_CLS_0076_0101 | CMD_CLS_00E0_0103
        | CMD_CLS_00F1_0001 | CMD_CLS_00F1_0003 | CMD_CLS_00F9_0101 | CMD_CLS_00FD_0101
        | CMD_CLS_90CD_0104 | CMD_CLS_CBCA_0102 => status::OK,
        _ => return None,
    };
    Some(st)
}

#[cfg(test)]
mod multistate_oracle_bridge {
    extern crate std;
    use super::*;
    use crate::rmapi::{
        ctrl_ext, ctrl_ext2, ctrl_ext3, ctrl_ext4, ctrl_ext5, ctrl_ext6, ctrl_ext7, ctrl_ext8,
        ctrl_ext9,
    };
    use std::env;
    use std::fs;
    use std::io::{BufRead, BufReader, BufWriter, Write};
    use std::vec;
    use std::vec::Vec;

    fn dispatch_all_ext(cmd: u32, params: &mut [u8]) -> Option<NvStatus> {
        ctrl_ext::dispatch(cmd, params)
            .or_else(|| ctrl_ext2::dispatch(cmd, params))
            .or_else(|| ctrl_ext3::dispatch(cmd, params))
            .or_else(|| ctrl_ext4::dispatch(cmd, params))
            .or_else(|| ctrl_ext5::dispatch(cmd, params))
            .or_else(|| ctrl_ext6::dispatch(cmd, params))
            .or_else(|| ctrl_ext7::dispatch(cmd, params))
            .or_else(|| ctrl_ext8::dispatch(cmd, params))
            .or_else(|| ctrl_ext9::dispatch(cmd, params))
            .or_else(|| dispatch(cmd, params))
    }

    fn decode_hex(s: &str) -> Vec<u8> {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len() / 2);
        let mut i = 0;
        while i + 1 < b.len() {
            let hi = (b[i] as char).to_digit(16).unwrap() as u8;
            let lo = (b[i + 1] as char).to_digit(16).unwrap() as u8;
            out.push((hi << 4) | lo);
            i += 2;
        }
        out
    }

    fn encode_hex(bytes: &[u8]) -> std::string::String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = std::string::String::with_capacity(bytes.len() * 2);
        for &byte in bytes {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
        out
    }

    /// Batch oracle bridge for `tools/oracle_rm_multistate.py`.
    /// When `NV_RS_ORACLE_BATCH_IN` and `NV_RS_ORACLE_BATCH_OUT` are set, executes
    /// every `cmd size hex_in` line against the real compiled `ctrl_ext*::dispatch`
    /// chain and writes `cmd handled status hex_out` lines.
    #[test]
    fn oracle_multistate_batch_dispatch() {
        let Ok(in_path) = env::var("NV_RS_ORACLE_BATCH_IN") else {
            // Fast self-check when run under `make test`.
            let mut buf = vec![0u8; 4];
            assert_eq!(
                dispatch_all_ext(CMD_CLS_2082_0101, &mut buf),
                Some(NvStatus(0xffff))
            );
            buf.copy_from_slice(&0xdead_beefu32.to_le_bytes());
            assert_eq!(
                dispatch_all_ext(CMD_CLS_2082_0101, &mut buf),
                Some(status::OK)
            );
            assert_eq!(buf, 0xf0f0_f0f0u32.to_le_bytes());
            return;
        };
        let out_path = env::var("NV_RS_ORACLE_BATCH_OUT").expect("NV_RS_ORACLE_BATCH_OUT");
        let fin = fs::File::open(&in_path).expect("open batch in");
        let fout = fs::File::create(&out_path).expect("create batch out");
        let mut writer = BufWriter::new(fout);
        for line in BufReader::new(fin).lines() {
            let line = line.expect("read line");
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut parts = trimmed.split(' ');
            let cmd = u32::from_str_radix(parts.next().unwrap(), 16).unwrap();
            let psz: usize = parts.next().unwrap().parse().unwrap();
            let hex_in = parts.next().unwrap_or("");
            let mut buf = if hex_in == "-" {
                vec![0u8; psz]
            } else {
                let mut v = decode_hex(hex_in);
                if v.len() < psz {
                    v.resize(psz, 0);
                }
                v
            };
            match dispatch_all_ext(cmd, &mut buf) {
                Some(st) => {
                    // Only emit up to 256 bytes of prefix + full hash/bytes for comparison
                    let out_hex = if buf.is_empty() {
                        std::string::String::from("-")
                    } else {
                        encode_hex(&buf)
                    };
                    writeln!(writer, "{cmd:08x} 1 {:08x} {out_hex}", st.0).unwrap();
                }
                None => {
                    writeln!(writer, "{cmd:08x} 0 00000000 -").unwrap();
                }
            }
        }
        writer.flush().unwrap();
    }

    #[test]
    fn ctrl_ext10_handlers_validate_lengths_and_outputs() {
        let mut short_f8_3 = vec![0xaa; 0x809];
        assert_eq!(
            dispatch(CMD_CLS_00F8_0103, &mut short_f8_3),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut f8_3 = vec![0xaa; 0x80a];
        assert_eq!(
            dispatch(CMD_CLS_00F8_0103, &mut f8_3),
            Some(status::INVALID_ARGUMENT)
        );
        assert_eq!(f8_3[0x807], 0xaa);
        assert_eq!(le::get::u16(&f8_3, 0x808), Some(0));

        let mut short_f8_4 = vec![0xbb; 0x209];
        assert_eq!(
            dispatch(CMD_CLS_00F8_0104, &mut short_f8_4),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut f8_4 = vec![0xbb; 0x20a];
        assert_eq!(
            dispatch(CMD_CLS_00F8_0104, &mut f8_4),
            Some(status::INVALID_ARGUMENT)
        );
        assert_eq!(f8_4[0x207], 0xbb);
        assert_eq!(le::get::u16(&f8_4, 0x208), Some(0));

        let mut short_fb = vec![0xcc; 0x854];
        assert_eq!(
            dispatch(CMD_CLS_00FB_0101, &mut short_fb),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut fb = vec![0xcc; 0x856];
        assert_eq!(
            dispatch(CMD_CLS_00FB_0101, &mut fb),
            Some(status::INVALID_ARGUMENT)
        );
        assert_eq!(fb[0x853], 0xcc);
        assert_eq!(fb[0x854], 0);
        assert_eq!(fb[0x855], 0xcc);

        assert_eq!(
            dispatch(CMD_CLS_2082_0101, &mut [0u8; 3]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        assert_eq!(
            dispatch(CMD_CLS_C365_0105, &mut [0u8; 3]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut c365 = [0xffu8; 8];
        assert_eq!(dispatch(CMD_CLS_C365_0105, &mut c365), Some(status::OK));
        assert_eq!(le::get::u32(&c365, 0), Some(0));
        assert_eq!(le::get::u32(&c365, 4), Some(0xffff_ffff));
    }

    #[test]
    fn ctrl_ext10_dispatch_covers_static_status_groups_and_unknown() {
        assert_eq!(dispatch(CMD_CLS_0100_0102, &mut []), Some(NvStatus(0x2f)));
        assert_eq!(
            dispatch(CMD_CLS_0004_0110, &mut []),
            Some(status::INVALID_ARGUMENT)
        );
        assert_eq!(
            dispatch(CMD_CLS_0002_0101, &mut []),
            Some(status::INVALID_OBJECT)
        );
        assert_eq!(
            dispatch(CMD_CLS_00FE_0101, &mut []),
            Some(status::INVALID_STATE)
        );
        assert_eq!(
            dispatch(CMD_CLS_0002_0102, &mut []),
            Some(status::NOT_SUPPORTED)
        );
        assert_eq!(dispatch(CMD_CLS_000F_0101, &mut []), Some(status::OK));
        assert_eq!(dispatch(0xdead_beef, &mut []), None);
    }
}
