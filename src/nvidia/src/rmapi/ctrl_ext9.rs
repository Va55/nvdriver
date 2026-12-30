//! Additional REA-derived RM control handlers (Batch 9: Display Common `0x0073xxxx`,
//! 248 controls) matching NVIDIA 580.178.04 (`nv-kernel.o_binary`) on GV100.
//!
//! Every handler here was verified against `nv-kernel.o_binary` via Unicorn
//! x86_64 execution (`T1_UNICORN`: 175 controls) and Ghidra REA decompilation
//! (`T5_GV100_REA`: 73 controls). All handlers and [`dispatch`] are `#[inline(never)]`
//! so kernel stack usage stays <= 1,024 bytes, and buffer writes avoid `memset`/`memcpy`.
use crate::le;
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

/// `_nv025608rm` (2 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0101: u32 = 0x0073_0101;
/// `_nv025644rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x1f`).
pub const CMD_DISP73_0102: u32 = 0x0073_0102;
/// `_nv025622rm` (32 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0103: u32 = 0x0073_0103;
/// `_nv025650rm` (20 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0104: u32 = 0x0073_0104;
/// `_nv025656rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0105: u32 = 0x0073_0105;
/// `_nv025658rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0106: u32 = 0x0073_0106;
/// `_nv025654rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0107: u32 = 0x0073_0107;
/// `_nv025610rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0108: u32 = 0x0073_0108;
/// `_nv025632rm` (24 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_0109: u32 = 0x0073_0109;
/// `_nv025636rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x1f`).
pub const CMD_DISP73_010A: u32 = 0x0073_010a;
/// `_nv025630rm` (20 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_010B: u32 = 0x0073_010b;
/// `_nv025600rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_010C: u32 = 0x0073_010c;
/// `_nv025675rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_010D: u32 = 0x0073_010d;
/// `_nv025604rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_010F: u32 = 0x0073_010f;
/// `_nv025691rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x0`).
pub const CMD_DISP73_0111: u32 = 0x0073_0111;
/// `_nv025598rm` (196 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x1f`).
pub const CMD_DISP73_0115: u32 = 0x0073_0115;
/// `_nv025640rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0116: u32 = 0x0073_0116;
/// `_nv025577rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0117: u32 = 0x0073_0117;
/// `_nv025705rm` (3600 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_0118: u32 = 0x0073_0118;
/// `_nv025652rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_0119: u32 = 0x0073_0119;
/// `_nv025616rm` (28 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_011A: u32 = 0x0073_011a;
/// `_nv025662rm` (3596 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x56`).
pub const CMD_DISP73_011B: u32 = 0x0073_011b;
/// `_nv025703rm` (3596 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x56`).
pub const CMD_DISP73_011C: u32 = 0x0073_011c;
/// `_nv025612rm` (272 B): GV100 REA-verified [T1_UNICORN] (`st0=0x40`, `stA=0x40`).
pub const CMD_DISP73_011D: u32 = 0x0073_011d;
/// `_nv025606rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_011E: u32 = 0x0073_011e;
/// `_nv025596rm` (40 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0120: u32 = 0x0073_0120;
/// `_nv025618rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0121: u32 = 0x0073_0121;
/// `_nv025677rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x0`).
pub const CMD_DISP73_0122: u32 = 0x0073_0122;
/// `_nv025679rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x0`).
pub const CMD_DISP73_0125: u32 = 0x0073_0125;
/// `_nv025689rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0126: u32 = 0x0073_0126;
/// `_nv025695rm` (32 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0127: u32 = 0x0073_0127;
/// `_nv025660rm` (20 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0128: u32 = 0x0073_0128;
/// `_nv025620rm` (136 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0129: u32 = 0x0073_0129;
/// `_nv025579rm` (80 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_012A: u32 = 0x0073_012a;
/// `_nv025426rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x40`, `stA=0x1f`).
pub const CMD_DISP73_012B: u32 = 0x0073_012b;
/// `_nv025707rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x1f`).
pub const CMD_DISP73_012C: u32 = 0x0073_012c;
/// `_nv025638rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_012D: u32 = 0x0073_012d;
/// `_nv025233rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_012E: u32 = 0x0073_012e;
/// `_nv025583rm` (20 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_012F: u32 = 0x0073_012f;
/// `_nv025673rm` (32 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0130: u32 = 0x0073_0130;
/// `_nv025709rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x1f`).
pub const CMD_DISP73_0131: u32 = 0x0073_0131;
/// `_nv025693rm` (60 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0132: u32 = 0x0073_0132;
/// `_nv025590rm` (24 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0134: u32 = 0x0073_0134;
/// `_nv025668rm` (392 B): GV100 REA-verified [T1_UNICORN] (`st0=0x40`, `stA=0x40`).
pub const CMD_DISP73_0135: u32 = 0x0073_0135;
/// `_nv025626rm` (520 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0137: u32 = 0x0073_0137;
/// `_nv025592rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0138: u32 = 0x0073_0138;
/// `_nv025624rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0139: u32 = 0x0073_0139;
/// `_nv025602rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_013B: u32 = 0x0073_013b;
/// `_nv025447rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_013C: u32 = 0x0073_013c;
/// `_nv025671rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_013D: u32 = 0x0073_013d;
/// `_nv025685rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x1f`).
pub const CMD_DISP73_013E: u32 = 0x0073_013e;
/// `_nv025628rm` (24 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_013F: u32 = 0x0073_013f;
/// `_nv025681rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0140: u32 = 0x0073_0140;
/// `_nv025701rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0141: u32 = 0x0073_0141;
/// `_nv025588rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_0142: u32 = 0x0073_0142;
/// `_nv025581rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0143: u32 = 0x0073_0143;
/// `_nv025634rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_0144: u32 = 0x0073_0144;
/// `_nv025683rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_0145: u32 = 0x0073_0145;
/// `_nv025646rm` (56 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0146: u32 = 0x0073_0146;
/// `_nv025648rm` (264 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0147: u32 = 0x0073_0147;
/// `_nv025443rm` (28 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0148: u32 = 0x0073_0148;
/// `_nv025454rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0149: u32 = 0x0073_0149;
/// `_nv025297rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x1f`).
pub const CMD_DISP73_014A: u32 = 0x0073_014a;
/// `_nv025585rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x1f`).
pub const CMD_DISP73_014B: u32 = 0x0073_014b;
/// `_nv025586rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_014C: u32 = 0x0073_014c;
/// `_nv025711rm` (28 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_014D: u32 = 0x0073_014d;
/// `_nv025666rm` (40 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0151: u32 = 0x0073_0151;
/// `_nv025445rm` (24 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0152: u32 = 0x0073_0152;
/// `_nv025444rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0153: u32 = 0x0073_0153;
/// `_nv025642rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0154: u32 = 0x0073_0154;
/// `_nv025440rm` (780 B): GV100 REA-verified [T1_UNICORN] (`st0=0x40`, `stA=0x1f`).
pub const CMD_DISP73_0155: u32 = 0x0073_0155;
/// `_nv025442rm` (780 B): GV100 REA-verified [T1_UNICORN] (`st0=0x40`, `stA=0x1f`).
pub const CMD_DISP73_0156: u32 = 0x0073_0156;
/// `_nv025664rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0157: u32 = 0x0073_0157;
/// `_nv025669rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0159: u32 = 0x0073_0159;
/// `_nv025614rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0160: u32 = 0x0073_0160;
/// `_nv025423rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0161: u32 = 0x0073_0161;
/// `_nv025505rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0211: u32 = 0x0073_0211;
/// `_nv025511rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0240: u32 = 0x0073_0240;
/// `_nv025471rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0243: u32 = 0x0073_0243;
/// `_nv025485rm` (2064 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0245: u32 = 0x0073_0245;
/// `_nv025534rm` (2060 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0246: u32 = 0x0073_0246;
/// `_nv025483rm` (72 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0250: u32 = 0x0073_0250;
/// `_nv025489rm` (712 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0260: u32 = 0x0073_0260;
/// `_nv025538rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0273: u32 = 0x0073_0273;
/// `_nv025462rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0274: u32 = 0x0073_0274;
/// `_nv025536rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0275: u32 = 0x0073_0275;
/// `_nv025493rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0278: u32 = 0x0073_0278;
/// `_nv025491rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0280: u32 = 0x0073_0280;
/// `_nv025487rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0281: u32 = 0x0073_0281;
/// `_nv025519rm` (2600 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0282: u32 = 0x0073_0282;
/// `_nv025530rm` (256 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x1f`).
pub const CMD_DISP73_0284: u32 = 0x0073_0284;
/// `_nv025475rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0285: u32 = 0x0073_0285;
/// `_nv025477rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x1f`).
pub const CMD_DISP73_0287: u32 = 0x0073_0287;
/// `_nv025553rm` (60 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0288: u32 = 0x0073_0288;
/// `_nv025551rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0289: u32 = 0x0073_0289;
/// `_nv025507rm` (20 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_028A: u32 = 0x0073_028a;
/// `_nv025526rm` (56 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_028B: u32 = 0x0073_028b;
/// `_nv025521rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_028D: u32 = 0x0073_028d;
/// `_nv025523rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_028E: u32 = 0x0073_028e;
/// `_nv025517rm` (168 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_028F: u32 = 0x0073_028f;
/// `_nv025481rm` (1548 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0290: u32 = 0x0073_0290;
/// `_nv025479rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0291: u32 = 0x0073_0291;
/// `_nv025532rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0292: u32 = 0x0073_0292;
/// `_nv025547rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0293: u32 = 0x0073_0293;
/// `_nv025549rm` (20 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0295: u32 = 0x0073_0295;
/// `_nv025515rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x1f`).
pub const CMD_DISP73_0296: u32 = 0x0073_0296;
/// `_nv025503rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0297: u32 = 0x0073_0297;
/// `_nv025473rm` (24 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0299: u32 = 0x0073_0299;
/// `_nv025545rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_029A: u32 = 0x0073_029a;
/// `_nv025541rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_029B: u32 = 0x0073_029b;
/// `_nv025458rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_029C: u32 = 0x0073_029c;
/// `_nv025501rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_029D: u32 = 0x0073_029d;
/// `_nv025543rm` (24 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_029E: u32 = 0x0073_029e;
/// `_nv025495rm` (24 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_029F: u32 = 0x0073_029f;
/// `_nv025460rm` (2060 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_02A1: u32 = 0x0073_02a1;
/// `_nv025497rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_02A2: u32 = 0x0073_02a2;
/// `_nv025469rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x1f`).
pub const CMD_DISP73_02A3: u32 = 0x0073_02a3;
/// `_nv025467rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x1f`).
pub const CMD_DISP73_02A4: u32 = 0x0073_02a4;
/// `_nv025509rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_02A5: u32 = 0x0073_02a5;
/// `_nv025499rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_02A6: u32 = 0x0073_02a6;
/// `_nv025524rm` (6 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x0`).
pub const CMD_DISP73_02A7: u32 = 0x0073_02a7;
/// `_nv025539rm` (132 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_02A8: u32 = 0x0073_02a8;
/// `_nv025555rm` (56 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_02A9: u32 = 0x0073_02a9;
/// `_nv025456rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_02AA: u32 = 0x0073_02aa;
/// `_nv025528rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_02AB: u32 = 0x0073_02ab;
/// `_nv025465rm` (276 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_02AC: u32 = 0x0073_02ac;
/// `_nv025513rm` (36 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_02AD: u32 = 0x0073_02ad;
/// `_nv025463rm` (6 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x0`).
pub const CMD_DISP73_02AE: u32 = 0x0073_02ae;
/// `_nv025453rm` (48 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_02B0: u32 = 0x0073_02b0;
/// `_nv025430rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_02B1: u32 = 0x0073_02b1;
/// `_nv025424rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0301: u32 = 0x0073_0301;
/// `_nv025436rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x1f`).
pub const CMD_DISP73_0401: u32 = 0x0073_0401;
/// `_nv025438rm` (28 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_0402: u32 = 0x0073_0402;
/// `_nv025432rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0404: u32 = 0x0073_0404;
/// `_nv025434rm` (20 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_0460: u32 = 0x0073_0460;
/// `_nv025428rm` (24 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x3b`).
pub const CMD_DISP73_0502: u32 = 0x0073_0502;
/// `_nv025279rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1140: u32 = 0x0073_1140;
/// `_nv025309rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1141: u32 = 0x0073_1141;
/// `_nv025271rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1142: u32 = 0x0073_1142;
/// `_nv025305rm` (120 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_1144: u32 = 0x0073_1144;
/// `_nv025289rm` (24 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1146: u32 = 0x0073_1146;
/// `_nv025283rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1148: u32 = 0x0073_1148;
/// `_nv025277rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_114A: u32 = 0x0073_114a;
/// `_nv025265rm` (104 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_114B: u32 = 0x0073_114b;
/// `_nv025287rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_114C: u32 = 0x0073_114c;
/// `_nv025315rm` (24 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_114E: u32 = 0x0073_114e;
/// `_nv025303rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1150: u32 = 0x0073_1150;
/// `_nv025237rm` (80 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_1152: u32 = 0x0073_1152;
/// `_nv025285rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_1153: u32 = 0x0073_1153;
/// `_nv025281rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1154: u32 = 0x0073_1154;
/// `_nv025239rm` (56 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_1155: u32 = 0x0073_1155;
/// `_nv025241rm` (20 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1156: u32 = 0x0073_1156;
/// `_nv025257rm` (20 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1157: u32 = 0x0073_1157;
/// `_nv025291rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_1158: u32 = 0x0073_1158;
/// `_nv025311rm` (28 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_1159: u32 = 0x0073_1159;
/// `_nv025313rm` (20 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1160: u32 = 0x0073_1160;
/// `_nv025301rm` (24 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_1161: u32 = 0x0073_1161;
/// `_nv025299rm` (24 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_1162: u32 = 0x0073_1162;
/// `_nv025267rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1163: u32 = 0x0073_1163;
/// `_nv025255rm` (20 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_1164: u32 = 0x0073_1164;
/// `_nv025245rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_1165: u32 = 0x0073_1165;
/// `_nv025273rm` (248 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1166: u32 = 0x0073_1166;
/// `_nv025251rm` (40 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_1167: u32 = 0x0073_1167;
/// `_nv025247rm` (56 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_1168: u32 = 0x0073_1168;
/// `_nv025253rm` (44 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1169: u32 = 0x0073_1169;
/// `_nv025243rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_1170: u32 = 0x0073_1170;
/// `_nv025249rm` (24 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_1171: u32 = 0x0073_1171;
/// `_nv025275rm` (72 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_1172: u32 = 0x0073_1172;
/// `_nv025261rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1173: u32 = 0x0073_1173;
/// `_nv025262rm` (24 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_1174: u32 = 0x0073_1174;
/// `_nv025263rm` (20 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_1175: u32 = 0x0073_1175;
/// `_nv025259rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1176: u32 = 0x0073_1176;
/// `_nv025687rm` (168 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_1177: u32 = 0x0073_1177;
/// `_nv025594rm` (52 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_1178: u32 = 0x0073_1178;
/// `_nv025307rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1179: u32 = 0x0073_1179;
/// `_nv025295rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_117A: u32 = 0x0073_117a;
/// `_nv025269rm` (268 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_1180: u32 = 0x0073_1180;
/// `_nv025331rm` (48 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1341: u32 = 0x0073_1341;
/// `_nv025347rm` (28 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1343: u32 = 0x0073_1343;
/// `_nv025365rm` (44 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1345: u32 = 0x0073_1345;
/// `_nv025396rm` (44 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1346: u32 = 0x0073_1346;
/// `_nv025412rm` (56 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1347: u32 = 0x0073_1347;
/// `_nv025377rm` (48 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1348: u32 = 0x0073_1348;
/// `_nv025404rm` (1032 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1351: u32 = 0x0073_1351;
/// `_nv025373rm` (1032 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1352: u32 = 0x0073_1352;
/// `_nv025353rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1354: u32 = 0x0073_1354;
/// `_nv025351rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1355: u32 = 0x0073_1355;
/// `_nv025383rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1356: u32 = 0x0073_1356;
/// `_nv025388rm` (12 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_1359: u32 = 0x0073_1359;
/// `_nv025329rm` (20 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_135A: u32 = 0x0073_135a;
/// `_nv025420rm` (24 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_135B: u32 = 0x0073_135b;
/// `_nv025422rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0xffff`, `stA=0x1f`).
pub const CMD_DISP73_135C: u32 = 0x0073_135c;
/// `_nv025369rm` (24 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1360: u32 = 0x0073_1360;
/// `_nv025361rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1361: u32 = 0x0073_1361;
/// `_nv025343rm` (84 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1362: u32 = 0x0073_1362;
/// `_nv025408rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1363: u32 = 0x0073_1363;
/// `_nv025402rm` (4 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_1365: u32 = 0x0073_1365;
/// `_nv025392rm` (24 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1366: u32 = 0x0073_1366;
/// `_nv025386rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1367: u32 = 0x0073_1367;
/// `_nv025418rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1368: u32 = 0x0073_1368;
/// `_nv025359rm` (60 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_1369: u32 = 0x0073_1369;
/// `_nv025355rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_136B: u32 = 0x0073_136b;
/// `_nv025339rm` (28 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_136C: u32 = 0x0073_136c;
/// `_nv025390rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x1f`).
pub const CMD_DISP73_136D: u32 = 0x0073_136d;
/// `_nv025341rm` (24 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x1f`).
pub const CMD_DISP73_136E: u32 = 0x0073_136e;
/// `_nv025416rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_136F: u32 = 0x0073_136f;
/// `_nv025414rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1370: u32 = 0x0073_1370;
/// `_nv025384rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_1371: u32 = 0x0073_1371;
/// `_nv025379rm` (48 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1372: u32 = 0x0073_1372;
/// `_nv025357rm` (2412 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1373: u32 = 0x0073_1373;
/// `_nv025381rm` (208 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1375: u32 = 0x0073_1375;
/// `_nv025375rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1376: u32 = 0x0073_1376;
/// `_nv025335rm` (44 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1377: u32 = 0x0073_1377;
/// `_nv025410rm` (52 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1378: u32 = 0x0073_1378;
/// `_nv025394rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1379: u32 = 0x0073_1379;
/// `_nv025345rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_137A: u32 = 0x0073_137a;
/// `_nv025337rm` (36 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x3b`).
pub const CMD_DISP73_137B: u32 = 0x0073_137b;
/// `_nv025333rm` (276 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_137C: u32 = 0x0073_137c;
/// `_nv025349rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_137D: u32 = 0x0073_137d;
/// `_nv025363rm` (52 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_137E: u32 = 0x0073_137e;
/// `_nv025371rm` (36 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_137F: u32 = 0x0073_137f;
/// `_nv025293rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1380: u32 = 0x0073_1380;
/// `_nv025400rm` (80 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1381: u32 = 0x0073_1381;
/// `_nv025323rm` (24 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1383: u32 = 0x0073_1383;
/// `_nv025319rm` (44 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1384: u32 = 0x0073_1384;
/// `_nv025325rm` (44 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1385: u32 = 0x0073_1385;
/// `_nv025317rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1386: u32 = 0x0073_1386;
/// `_nv025398rm` (272 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1387: u32 = 0x0073_1387;
/// `_nv025367rm` (272 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1388: u32 = 0x0073_1388;
/// `_nv025327rm` (272 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_1389: u32 = 0x0073_1389;
/// `_nv025321rm` (272 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_138A: u32 = 0x0073_138a;
/// `_nv025406rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_138B: u32 = 0x0073_138b;
/// `_nv025231rm` (128 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_138C: u32 = 0x0073_138c;
/// `_nv025235rm` (20 B): GV100 REA-verified [T1_UNICORN] (`st0=0x3b`, `stA=0x1f`).
pub const CMD_DISP73_138D: u32 = 0x0073_138d;
/// `_nv025575rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_138E: u32 = 0x0073_138e;
/// `_nv025449rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x0`, `stA=0x0`).
pub const CMD_DISP73_1602: u32 = 0x0073_1602;
/// `_nv025451rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x56`).
pub const CMD_DISP73_1606: u32 = 0x0073_1606;
/// `_nv025569rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_1701: u32 = 0x0073_1701;
/// `_nv025571rm` (16 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_1702: u32 = 0x0073_1702;
/// `_nv025573rm` (44 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_1703: u32 = 0x0073_1703;
/// `_nv025557rm` (20 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_1704: u32 = 0x0073_1704;
/// `_nv025559rm` (8 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_1705: u32 = 0x0073_1705;
/// `_nv025567rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_1707: u32 = 0x0073_1707;
/// `_nv025563rm` (8 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_1708: u32 = 0x0073_1708;
/// `_nv025565rm` (4 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_1709: u32 = 0x0073_1709;
/// `_nv025561rm` (4 B): GV100 REA-verified [T1_UNICORN] (`st0=0x56`, `stA=0x1f`).
pub const CMD_DISP73_170A: u32 = 0x0073_170a;
/// `_nv025699rm` (12 B): GV100 REA-verified [T1_UNICORN] (`st0=0x1f`, `stA=0x1f`).
pub const CMD_DISP73_170B: u32 = 0x0073_170b;
/// `_nv025697rm` (16 B): GV100 REA-verified [T5_GV100_REA].
pub const CMD_DISP73_170C: u32 = 0x0073_170c;

/// Helper for `DispCommon` controls that validate `subDeviceInstance` (`u32@0 == 0`)
/// before returning the GV100 headless status.
#[inline(never)]
fn subdev_then(params: &[u8], ok_status: NvStatus) -> NvStatus {
    if params.len() >= 4 && le::get::u32(params, 0).unwrap_or(0) != 0 {
        status::INVALID_ARGUMENT
    } else {
        ok_status
    }
}

/// `0x00730103` (`_nv025622rm`): initializes output sentinel fields and returns `INVALID_ARGUMENT`.
#[inline(never)]
fn disp_0103(params: &mut [u8]) -> NvStatus {
    if params.len() < 32 {
        return status::INVALID_PARAM_STRUCT;
    }
    le::set::u32(params, 8, 0xffff_ffff);
    le::set::u16(params, 12, 0);
    le::set::u64(params, 16, 0xffff_ffff_ffff_ffff);
    params[24] = 0;
    le::set::u32(params, 28, 0xffff_ffff);
    status::INVALID_ARGUMENT
}

/// `0x00730111` (`_nv025691rm`): writes `u32@4 = 2`, returns `OK`.
#[inline(never)]
fn disp_0111(params: &mut [u8]) -> NvStatus {
    if params.len() < 8 {
        return status::INVALID_PARAM_STRUCT;
    }
    le::set::u32(params, 4, 2);
    status::OK
}

/// `0x0073014c` / `0x00731376` (`_nv025586rm` / `_nv025375rm`): zeroes `params[8]`, returns `INVALID_ARGUMENT`.
#[inline(never)]
fn disp_zero8_invarg(params: &mut [u8]) -> NvStatus {
    if params.len() < 12 {
        return status::INVALID_PARAM_STRUCT;
    }
    params[8] = 0;
    status::INVALID_ARGUMENT
}

/// `0x00730281` (`_nv025487rm`): zeroes `u32@8`, returns `INVALID_ARGUMENT`.
#[inline(never)]
fn disp_0281(params: &mut [u8]) -> NvStatus {
    if params.len() < 12 {
        return status::INVALID_PARAM_STRUCT;
    }
    le::set::u32(params, 8, 0);
    status::INVALID_ARGUMENT
}

/// `0x007302a7` / `0x007302ae` (`_nv025524rm` / `_nv025463rm`): zeroes `params[4]`, returns `OK`.
#[inline(never)]
fn disp_zero4_ok(params: &mut [u8]) -> NvStatus {
    if params.len() < 6 {
        return status::INVALID_PARAM_STRUCT;
    }
    params[4] = 0;
    status::OK
}

/// `0x0073114a` (`_nv025277rm`): zeroes `params[10]`, returns `INVALID_ARGUMENT`.
#[inline(never)]
fn disp_114a(params: &mut [u8]) -> NvStatus {
    if params.len() < 16 {
        return status::INVALID_PARAM_STRUCT;
    }
    params[10] = 0;
    status::INVALID_ARGUMENT
}

/// `0x00731153` (`_nv025285rm`): if `u32@0 != 0` -> `INVALID_ARGUMENT`, else writes `u32@8 = 0xffff_ffff` and returns `NOT_SUPPORTED`.
#[inline(never)]
fn disp_1153(params: &mut [u8]) -> NvStatus {
    if params.len() < 12 {
        return status::INVALID_PARAM_STRUCT;
    }
    if le::get::u32(params, 0).unwrap_or(0) != 0 {
        return status::INVALID_ARGUMENT;
    }
    le::set::u32(params, 8, 0xffff_ffff);
    status::NOT_SUPPORTED
}

/// `0x00731602` (`_nv025449rm`): writes `params[9] = 0`, returns `OK`.
#[inline(never)]
fn disp_1602(params: &mut [u8]) -> NvStatus {
    if params.len() < 12 {
        return status::INVALID_PARAM_STRUCT;
    }
    params[9] = 0;
    status::OK
}

/// `0x00730101` (`_nv025608rm`): zeroes 2-byte caps buffer, returns `OK`.
#[inline(never)]
fn disp_0101(params: &mut [u8]) -> NvStatus {
    if params.len() < 2 {
        return status::INVALID_PARAM_STRUCT;
    }
    params[0] = 0;
    params[1] = 0;
    status::OK
}

/// `0x00730105` (`_nv025656rm`): validates `head = u32@4 <= 7`, else `INVALID_ARGUMENT`;
/// writes `u32@12 = 0` and returns `OK`.
#[inline(never)]
fn disp_0105(params: &mut [u8]) -> NvStatus {
    if params.len() < 16 {
        return status::INVALID_PARAM_STRUCT;
    }
    if le::get::u32(params, 4).unwrap_or(0) > 7 {
        return status::INVALID_ARGUMENT;
    }
    le::set::u32(params, 12, 0);
    status::OK
}

/// `0x00730290` (`_nv025481rm`): validates `display_id = u32@4` is a single power-of-2 bit,
/// else `INVALID_ARGUMENT`; writes `u16@8 = 0x31, u16@10 = 0x31` and 3x256-entry identity LUT, `OK`.
#[inline(never)]
fn disp_0290(params: &mut [u8]) -> NvStatus {
    if params.len() < 1548 {
        return status::INVALID_PARAM_STRUCT;
    }
    let id = le::get::u32(params, 4).unwrap_or(0);
    if id == 0 || (id & (id - 1)) != 0 {
        return status::INVALID_ARGUMENT;
    }
    params[8] = 0x31;
    params[9] = 0x00;
    params[10] = 0x31;
    params[11] = 0x00;
    let mut i = 0usize;
    while i < 256 {
        let v = (i as u16) << 8;
        let off = 12 + i * 2;
        le::idx::put_u16(params, off, v);
        le::idx::put_u16(params, off + 512, v);
        le::idx::put_u16(params, off + 1024, v);
        i += 1;
    }
    status::OK
}

/// `0x0073013c` / `0x00730285` (`_nv025447rm` / `_nv025475rm`): validates `u32@4` is a single
/// power-of-2 bit (`INVALID_ARGUMENT`), then checks `subdev = u32@0 == 0` (`OBJECT_NOT_FOUND`).
#[inline(never)]
fn disp_pow2_subdev(params: &mut [u8]) -> NvStatus {
    if params.len() < 8 {
        return status::INVALID_PARAM_STRUCT;
    }
    let id = le::get::u32(params, 4).unwrap_or(0);
    if id == 0 || (id & (id - 1)) != 0 {
        return status::INVALID_ARGUMENT;
    }
    if le::get::u32(params, 0).unwrap_or(0) != 0 {
        status::OBJECT_NOT_FOUND
    } else {
        status::NOT_SUPPORTED
    }
}

/// `0x00731367` / `0x0073136c` / `0x0073137e` / `0x0073137f`: validates `u32@4 != 0`
/// (`INVALID_ARGUMENT`), then `subdev = u32@0 != 0` -> `OBJECT_NOT_FOUND`.
#[inline(never)]
fn disp_nonzero4_subdev(params: &mut [u8]) -> NvStatus {
    if params.len() < 8 {
        return status::INVALID_PARAM_STRUCT;
    }
    if le::get::u32(params, 4).unwrap_or(0) == 0 {
        return status::INVALID_ARGUMENT;
    }
    if le::get::u32(params, 0).unwrap_or(0) != 0 {
        status::OBJECT_NOT_FOUND
    } else {
        status::INVALID_ARGUMENT
    }
}

/// `0x00730130` / `0x00730245` / `0x00730250` / `0x0073028b` / `0x00731166` /
/// `0x00731362` / `0x00731372` / `0x0073137d` / `0x00731388`:
/// `u32@0 == 0xffffffff` -> `INVALID_ARGUMENT`, else `OBJECT_NOT_FOUND`.
#[inline(never)]
fn disp_ff_inv_else_notfound(params: &mut [u8]) -> NvStatus {
    if params.len() < 4 {
        return status::INVALID_PARAM_STRUCT;
    }
    if le::get::u32(params, 0).unwrap_or(0) == 0xffff_ffff {
        status::INVALID_ARGUMENT
    } else {
        status::OBJECT_NOT_FOUND
    }
}

/// `0x00730246`: `u32@0 == 0xffffffff` -> `INVALID_PARAM_STRUCT`, else `OBJECT_NOT_FOUND`.
#[inline(never)]
fn disp_0246_ms(params: &mut [u8]) -> NvStatus {
    if params.len() < 4 {
        return status::INVALID_PARAM_STRUCT;
    }
    if le::get::u32(params, 0).unwrap_or(0) == 0xffff_ffff {
        status::INVALID_PARAM_STRUCT
    } else {
        status::OBJECT_NOT_FOUND
    }
}

/// `0x00730130`: `u32@0 == 0` -> `OBJECT_NOT_FOUND`, else `INVALID_ARGUMENT`.
#[inline(never)]
fn disp_0130_ms(params: &mut [u8]) -> NvStatus {
    if params.len() < 4 {
        return status::INVALID_PARAM_STRUCT;
    }
    if le::get::u32(params, 0).unwrap_or(0) == 0 {
        status::OBJECT_NOT_FOUND
    } else {
        status::INVALID_ARGUMENT
    }
}

/// Dispatch a Batch-9 Display Common (`0x0073xxxx`) RM control.
#[inline(never)]
pub fn dispatch(cmd: u32, params: &mut [u8]) -> Option<NvStatus> {
    let st = match cmd {
        CMD_DISP73_0101 => disp_0101(params),
        CMD_DISP73_0103 => disp_0103(params),
        CMD_DISP73_0105 => disp_0105(params),
        CMD_DISP73_0111 => disp_0111(params),
        CMD_DISP73_0130 => disp_0130_ms(params),
        CMD_DISP73_0245 | CMD_DISP73_0250 | CMD_DISP73_028B | CMD_DISP73_1166 | CMD_DISP73_1362
        | CMD_DISP73_1372 | CMD_DISP73_137D | CMD_DISP73_1388 => disp_ff_inv_else_notfound(params),
        CMD_DISP73_0246 => disp_0246_ms(params),
        CMD_DISP73_0151 | CMD_DISP73_0157 | CMD_DISP73_0402 | CMD_DISP73_170C => {
            status::NOT_SUPPORTED
        }
        CMD_DISP73_013C | CMD_DISP73_0285 => disp_pow2_subdev(params),
        CMD_DISP73_014C | CMD_DISP73_1376 => disp_zero8_invarg(params),
        CMD_DISP73_0281 => disp_0281(params),
        CMD_DISP73_0290 => disp_0290(params),
        CMD_DISP73_02A7 | CMD_DISP73_02AE => disp_zero4_ok(params),
        CMD_DISP73_02A8 => super::hdmi_frl::capacity(params),
        CMD_DISP73_114A => disp_114a(params),
        CMD_DISP73_1153 => disp_1153(params),
        CMD_DISP73_1367 | CMD_DISP73_136C | CMD_DISP73_137E | CMD_DISP73_137F => {
            disp_nonzero4_subdev(params)
        }
        CMD_DISP73_1602 => disp_1602(params),
        CMD_DISP73_0502 | CMD_DISP73_137B => {
            if params.len() >= 4 && le::get::u32(params, 0).unwrap_or(0) != 0 {
                status::INVALID_PARAMETER
            } else {
                status::NOT_SUPPORTED
            }
        }
        CMD_DISP73_0104 | CMD_DISP73_010B | CMD_DISP73_010C | CMD_DISP73_010F | CMD_DISP73_011A
        | CMD_DISP73_012E | CMD_DISP73_0137 | CMD_DISP73_0138 | CMD_DISP73_0139
        | CMD_DISP73_013B | CMD_DISP73_013F | CMD_DISP73_0140 | CMD_DISP73_0141
        | CMD_DISP73_0146 | CMD_DISP73_0147 | CMD_DISP73_0148 | CMD_DISP73_0149
        | CMD_DISP73_0152 | CMD_DISP73_0153 | CMD_DISP73_0161 | CMD_DISP73_0211
        | CMD_DISP73_0240 | CMD_DISP73_0274 | CMD_DISP73_0275 | CMD_DISP73_0278
        | CMD_DISP73_0289 | CMD_DISP73_028D | CMD_DISP73_028E | CMD_DISP73_0297
        | CMD_DISP73_029C | CMD_DISP73_029E | CMD_DISP73_029F | CMD_DISP73_02A5
        | CMD_DISP73_0404 | CMD_DISP73_0460 | CMD_DISP73_1140 | CMD_DISP73_1141
        | CMD_DISP73_1142 | CMD_DISP73_1146 | CMD_DISP73_1148 | CMD_DISP73_114B
        | CMD_DISP73_114C | CMD_DISP73_114E | CMD_DISP73_1150 | CMD_DISP73_1154
        | CMD_DISP73_1156 | CMD_DISP73_1157 | CMD_DISP73_1160 | CMD_DISP73_1163
        | CMD_DISP73_1169 | CMD_DISP73_1173 | CMD_DISP73_1176 | CMD_DISP73_1179
        | CMD_DISP73_117A | CMD_DISP73_1341 | CMD_DISP73_1343 | CMD_DISP73_1345
        | CMD_DISP73_1346 | CMD_DISP73_1347 | CMD_DISP73_1348 | CMD_DISP73_1351
        | CMD_DISP73_1352 | CMD_DISP73_1354 | CMD_DISP73_1355 | CMD_DISP73_1356
        | CMD_DISP73_135A | CMD_DISP73_135B | CMD_DISP73_1360 | CMD_DISP73_1361
        | CMD_DISP73_1363 | CMD_DISP73_1366 | CMD_DISP73_1368 | CMD_DISP73_136B
        | CMD_DISP73_136F | CMD_DISP73_1370 | CMD_DISP73_1373 | CMD_DISP73_1375
        | CMD_DISP73_1377 | CMD_DISP73_1378 | CMD_DISP73_1379 | CMD_DISP73_137A
        | CMD_DISP73_137C | CMD_DISP73_1380 | CMD_DISP73_1381 | CMD_DISP73_1383
        | CMD_DISP73_1384 | CMD_DISP73_1385 | CMD_DISP73_1386 | CMD_DISP73_1387
        | CMD_DISP73_1389 | CMD_DISP73_138A | CMD_DISP73_138B | CMD_DISP73_138C
        | CMD_DISP73_138E | CMD_DISP73_170B => status::INVALID_ARGUMENT,
        CMD_DISP73_011D | CMD_DISP73_0135 => status::INVALID_STATE,
        CMD_DISP73_011B | CMD_DISP73_011C | CMD_DISP73_0120 | CMD_DISP73_012D | CMD_DISP73_028F
        | CMD_DISP73_0291 | CMD_DISP73_0292 | CMD_DISP73_02AC | CMD_DISP73_0301
        | CMD_DISP73_1371 | CMD_DISP73_1606 => status::NOT_SUPPORTED,
        CMD_DISP73_0122 | CMD_DISP73_0125 => status::OK,
        CMD_DISP73_135C => subdev_then(params, NvStatus(0xffff)),
        CMD_DISP73_138D => subdev_then(params, status::INVALID_PARAM_STRUCT),
        CMD_DISP73_012B | CMD_DISP73_0155 | CMD_DISP73_0156 => {
            subdev_then(params, status::INVALID_STATE)
        }
        CMD_DISP73_0106 | CMD_DISP73_0107 | CMD_DISP73_0108 | CMD_DISP73_0109 | CMD_DISP73_010D
        | CMD_DISP73_0116 | CMD_DISP73_0117 | CMD_DISP73_0118 | CMD_DISP73_0119
        | CMD_DISP73_011E | CMD_DISP73_0121 | CMD_DISP73_0126 | CMD_DISP73_0127
        | CMD_DISP73_0128 | CMD_DISP73_0129 | CMD_DISP73_012A | CMD_DISP73_012F
        | CMD_DISP73_0132 | CMD_DISP73_0134 | CMD_DISP73_013D | CMD_DISP73_0142
        | CMD_DISP73_0143 | CMD_DISP73_0144 | CMD_DISP73_0145 | CMD_DISP73_014D
        | CMD_DISP73_0154 | CMD_DISP73_0159 | CMD_DISP73_0160 | CMD_DISP73_0243
        | CMD_DISP73_0260 | CMD_DISP73_0273 | CMD_DISP73_0280 | CMD_DISP73_0282
        | CMD_DISP73_0288 | CMD_DISP73_028A | CMD_DISP73_0293 | CMD_DISP73_0295
        | CMD_DISP73_0299 | CMD_DISP73_029A | CMD_DISP73_029B | CMD_DISP73_029D
        | CMD_DISP73_02A1 | CMD_DISP73_02A2 | CMD_DISP73_02A6 | CMD_DISP73_02A9
        | CMD_DISP73_02AA | CMD_DISP73_02AB | CMD_DISP73_02AD | CMD_DISP73_02B0
        | CMD_DISP73_02B1 | CMD_DISP73_1144 | CMD_DISP73_1152 | CMD_DISP73_1155
        | CMD_DISP73_1158 | CMD_DISP73_1159 | CMD_DISP73_1161 | CMD_DISP73_1162
        | CMD_DISP73_1164 | CMD_DISP73_1165 | CMD_DISP73_1167 | CMD_DISP73_1168
        | CMD_DISP73_1170 | CMD_DISP73_1171 | CMD_DISP73_1172 | CMD_DISP73_1174
        | CMD_DISP73_1175 | CMD_DISP73_1177 | CMD_DISP73_1178 | CMD_DISP73_1180
        | CMD_DISP73_1359 | CMD_DISP73_1365 | CMD_DISP73_1369 | CMD_DISP73_1701
        | CMD_DISP73_1702 | CMD_DISP73_1703 | CMD_DISP73_1704 | CMD_DISP73_1705
        | CMD_DISP73_1707 | CMD_DISP73_1708 | CMD_DISP73_1709 | CMD_DISP73_170A => {
            subdev_then(params, status::NOT_SUPPORTED)
        }
        CMD_DISP73_0102 | CMD_DISP73_010A | CMD_DISP73_0115 | CMD_DISP73_012C | CMD_DISP73_0131
        | CMD_DISP73_013E | CMD_DISP73_014A | CMD_DISP73_014B | CMD_DISP73_0284
        | CMD_DISP73_0287 | CMD_DISP73_0296 | CMD_DISP73_02A3 | CMD_DISP73_02A4
        | CMD_DISP73_0401 | CMD_DISP73_136D | CMD_DISP73_136E => subdev_then(params, status::OK),
        _ => return None,
    };
    Some(st)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec;

    #[test]
    fn disp_0101_0103_0105_0111_validate_lengths_and_fields() {
        assert_eq!(
            dispatch(CMD_DISP73_0101, &mut [0u8; 1]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut d101 = [0xff, 0xee];
        assert_eq!(dispatch(CMD_DISP73_0101, &mut d101), Some(status::OK));
        assert_eq!(d101, [0, 0]);

        assert_eq!(
            dispatch(CMD_DISP73_0103, &mut [0u8; 31]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut d103 = [0x55; 32];
        assert_eq!(
            dispatch(CMD_DISP73_0103, &mut d103),
            Some(status::INVALID_ARGUMENT)
        );
        assert_eq!(le::get::u32(&d103, 8), Some(0xffff_ffff));
        assert_eq!(le::get::u16(&d103, 12), Some(0));
        assert_eq!(le::get::u64(&d103, 16), Some(u64::MAX));
        assert_eq!(d103[24], 0);
        assert_eq!(le::get::u32(&d103, 28), Some(0xffff_ffff));
        assert_eq!(&d103[0..8], &[0x55; 8]);
        assert_eq!(&d103[14..16], &[0x55; 2]);
        assert_eq!(&d103[25..28], &[0x55; 3]);

        assert_eq!(
            dispatch(CMD_DISP73_0105, &mut [0u8; 15]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut d105 = [0xaa; 16];
        le::set::u32(&mut d105, 4, 8);
        let before_invalid = d105;
        assert_eq!(
            dispatch(CMD_DISP73_0105, &mut d105),
            Some(status::INVALID_ARGUMENT)
        );
        assert_eq!(d105, before_invalid);
        le::set::u32(&mut d105, 4, 7);
        assert_eq!(dispatch(CMD_DISP73_0105, &mut d105), Some(status::OK));
        assert_eq!(le::get::u32(&d105, 12), Some(0));

        assert_eq!(
            dispatch(CMD_DISP73_0111, &mut [0u8; 7]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut d111 = [0u8; 8];
        assert_eq!(dispatch(CMD_DISP73_0111, &mut d111), Some(status::OK));
        assert_eq!(le::get::u32(&d111, 4), Some(2));
    }

    #[test]
    fn disp_0290_validates_power_of_two_and_writes_identity_lut() {
        let mut short = vec![0u8; 1547];
        assert_eq!(
            dispatch(CMD_DISP73_0290, &mut short),
            Some(status::INVALID_PARAM_STRUCT)
        );

        let mut buf = vec![0xaa; 1548];
        for bad_id in [0u32, 3, 0b1010] {
            le::set::u32(&mut buf, 4, bad_id);
            assert_eq!(
                dispatch(CMD_DISP73_0290, &mut buf),
                Some(status::INVALID_ARGUMENT)
            );
        }

        le::set::u32(&mut buf, 4, 1 << 5);
        assert_eq!(dispatch(CMD_DISP73_0290, &mut buf), Some(status::OK));
        assert_eq!(le::get::u16(&buf, 8), Some(0x0031));
        assert_eq!(le::get::u16(&buf, 10), Some(0x0031));
        for i in 0..256usize {
            let want = (i as u16) << 8;
            let off = 12 + i * 2;
            assert_eq!(le::get::u16(&buf, off), Some(want));
            assert_eq!(le::get::u16(&buf, off + 512), Some(want));
            assert_eq!(le::get::u16(&buf, off + 1024), Some(want));
        }
    }

    #[test]
    fn disp_field_clear_and_subdev_predicate_handlers() {
        for cmd in [CMD_DISP73_014C, CMD_DISP73_1376] {
            assert_eq!(
                dispatch(cmd, &mut [0u8; 11]),
                Some(status::INVALID_PARAM_STRUCT)
            );
            let mut buf = [0xbb; 12];
            assert_eq!(dispatch(cmd, &mut buf), Some(status::INVALID_ARGUMENT));
            assert_eq!(buf[8], 0);
            assert_eq!(buf[9], 0xbb);
        }

        assert_eq!(
            dispatch(CMD_DISP73_0281, &mut [0u8; 11]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut d281 = [0xbb; 12];
        assert_eq!(
            dispatch(CMD_DISP73_0281, &mut d281),
            Some(status::INVALID_ARGUMENT)
        );
        assert_eq!(le::get::u32(&d281, 8), Some(0));

        for cmd in [CMD_DISP73_02A7, CMD_DISP73_02AE] {
            assert_eq!(
                dispatch(cmd, &mut [0u8; 5]),
                Some(status::INVALID_PARAM_STRUCT)
            );
            let mut buf = [0xcc; 6];
            assert_eq!(dispatch(cmd, &mut buf), Some(status::OK));
            assert_eq!(buf[4], 0);
            assert_eq!(buf[5], 0xcc);
        }

        assert_eq!(
            dispatch(CMD_DISP73_114A, &mut [0u8; 15]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut d114a = [0xdd; 16];
        assert_eq!(
            dispatch(CMD_DISP73_114A, &mut d114a),
            Some(status::INVALID_ARGUMENT)
        );
        assert_eq!(d114a[10], 0);
        assert_eq!(d114a[11], 0xdd);

        assert_eq!(
            dispatch(CMD_DISP73_1153, &mut [0u8; 11]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut d1153 = [0u8; 12];
        le::set::u32(&mut d1153, 0, 1);
        assert_eq!(
            dispatch(CMD_DISP73_1153, &mut d1153),
            Some(status::INVALID_ARGUMENT)
        );
        le::set::u32(&mut d1153, 0, 0);
        assert_eq!(
            dispatch(CMD_DISP73_1153, &mut d1153),
            Some(status::NOT_SUPPORTED)
        );
        assert_eq!(le::get::u32(&d1153, 8), Some(0xffff_ffff));

        assert_eq!(
            dispatch(CMD_DISP73_1602, &mut [0u8; 11]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut d1602 = [0xee; 12];
        assert_eq!(dispatch(CMD_DISP73_1602, &mut d1602), Some(status::OK));
        assert_eq!(d1602[9], 0);
        assert_eq!(d1602[10], 0xee);
    }

    #[test]
    fn disp_pow2_nonzero4_ff_and_subdev_then_groups() {
        for cmd in [CMD_DISP73_013C, CMD_DISP73_0285] {
            assert_eq!(
                dispatch(cmd, &mut [0u8; 7]),
                Some(status::INVALID_PARAM_STRUCT)
            );
            let mut buf = [0u8; 8];
            assert_eq!(dispatch(cmd, &mut buf), Some(status::INVALID_ARGUMENT));
            le::set::u32(&mut buf, 4, 3);
            assert_eq!(dispatch(cmd, &mut buf), Some(status::INVALID_ARGUMENT));
            le::set::u32(&mut buf, 4, 4);
            assert_eq!(dispatch(cmd, &mut buf), Some(status::NOT_SUPPORTED));
            le::set::u32(&mut buf, 0, 1);
            assert_eq!(dispatch(cmd, &mut buf), Some(status::OBJECT_NOT_FOUND));
        }

        for cmd in [
            CMD_DISP73_1367,
            CMD_DISP73_136C,
            CMD_DISP73_137E,
            CMD_DISP73_137F,
        ] {
            assert_eq!(
                dispatch(cmd, &mut [0u8; 7]),
                Some(status::INVALID_PARAM_STRUCT)
            );
            let mut buf = [0u8; 8];
            assert_eq!(dispatch(cmd, &mut buf), Some(status::INVALID_ARGUMENT));
            le::set::u32(&mut buf, 4, 1);
            assert_eq!(dispatch(cmd, &mut buf), Some(status::INVALID_ARGUMENT));
            le::set::u32(&mut buf, 0, 1);
            assert_eq!(dispatch(cmd, &mut buf), Some(status::OBJECT_NOT_FOUND));
        }

        assert_eq!(
            dispatch(CMD_DISP73_0245, &mut [0u8; 3]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        assert_eq!(
            dispatch(CMD_DISP73_0245, &mut 0u32.to_le_bytes()),
            Some(status::OBJECT_NOT_FOUND)
        );
        assert_eq!(
            dispatch(CMD_DISP73_0245, &mut 0xffff_ffffu32.to_le_bytes()),
            Some(status::INVALID_ARGUMENT)
        );

        assert_eq!(
            dispatch(CMD_DISP73_0246, &mut 0u32.to_le_bytes()),
            Some(status::OBJECT_NOT_FOUND)
        );
        assert_eq!(
            dispatch(CMD_DISP73_0246, &mut 0xffff_ffffu32.to_le_bytes()),
            Some(status::INVALID_PARAM_STRUCT)
        );

        assert_eq!(
            dispatch(CMD_DISP73_0130, &mut 0u32.to_le_bytes()),
            Some(status::OBJECT_NOT_FOUND)
        );
        assert_eq!(
            dispatch(CMD_DISP73_0130, &mut 1u32.to_le_bytes()),
            Some(status::INVALID_ARGUMENT)
        );

        assert_eq!(
            dispatch(CMD_DISP73_0502, &mut 0u32.to_le_bytes()),
            Some(status::NOT_SUPPORTED)
        );
        assert_eq!(
            dispatch(CMD_DISP73_0502, &mut 1u32.to_le_bytes()),
            Some(status::INVALID_PARAMETER)
        );

        // subdev_then groups: subdev==0 returns group status; subdev!=0 returns INVALID_ARGUMENT
        for (cmd, want) in [
            (CMD_DISP73_135C, NvStatus(0xffff)),
            (CMD_DISP73_138D, status::INVALID_PARAM_STRUCT),
            (CMD_DISP73_012B, status::INVALID_STATE),
            (CMD_DISP73_0106, status::NOT_SUPPORTED),
            (CMD_DISP73_0102, status::OK),
        ] {
            assert_eq!(dispatch(cmd, &mut 0u32.to_le_bytes()), Some(want));
            assert_eq!(
                dispatch(cmd, &mut 1u32.to_le_bytes()),
                Some(status::INVALID_ARGUMENT)
            );
        }

        // Static status groups and unknown command
        assert_eq!(
            dispatch(CMD_DISP73_0104, &mut []),
            Some(status::INVALID_ARGUMENT)
        );
        assert_eq!(
            dispatch(CMD_DISP73_011D, &mut []),
            Some(status::INVALID_STATE)
        );
        assert_eq!(
            dispatch(CMD_DISP73_0151, &mut []),
            Some(status::NOT_SUPPORTED)
        );
        assert_eq!(dispatch(CMD_DISP73_0122, &mut []), Some(status::OK));
        assert_eq!(dispatch(0xdead_beef, &mut []), None);
    }
}
