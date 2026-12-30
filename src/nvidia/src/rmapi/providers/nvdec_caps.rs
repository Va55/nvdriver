//! The capability table of a video decoder (OBJBSP), `NV0080_CTRL_CMD_NVDEC_GET_CAPS_V2` (`0x801c02`).
//!
//! 580.178.04 builds the table once for each decoder object (`_nv018405rm`) and copies it for the control
//! (`_nv022147rm`). GM107 and GM200..GV100 have one decoder, GM108 has none.
use crate::gpu::bar0_poll::is_pri_fault_word;
use crate::gpu::legacy_hal::chip::ChipId;
use crate::rmapi::gpu::GpuFacts;
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

pub const TABLE_BYTES: usize = 8;

/// The answer for chips whose registers are not established here (Kepler, virtual GPUs, the GPUs of GSP-RM): GV100's.
const DEFAULT: [u8; TABLE_BYTES] = [0x01, 0, 0, 0, 0x16, 0, 0, 0];

/// Byte 4: the VP8 bit, and the bit stock sets on GP102..GP108 when VP8 is absent.
const VP8: u32 = 1 << 2;
const NO_VP8: u32 = 1 << 4;

/// The R580 selector addresses NVDEC0..7. Larger selectors request decoder zero.
pub const fn decoder_instance(id: u32) -> u32 {
    if id < 8 {
        id
    } else {
        0
    }
}

/// The table of decoder `instance` of `gpu`, from its fuses, VBIOS BIT `'B'` v2 flags,
/// `0x22408` strap bits (Pascal/GV100), and the capability register of the decoder.
///
/// A register that does not answer (the decoder is held in reset: `0xbadf1201` on a GTX 750 Ti)
/// or an unrecovered VBIOS PROM read failure gives `NOT_SUPPORTED` (stock divergence SD-126).
pub fn table(
    gpu: &GpuFacts,
    instance: u32,
    mut read32: impl FnMut(u32) -> Result<u32, NvStatus>,
) -> Result<[u8; TABLE_BYTES], NvStatus> {
    let chip = gpu.maxwell_pascal_chip().map(|profile| profile.id);
    if gpu.props.is_virtual || (chip.is_none() && !gpu.is_gv100()) {
        return Ok(DEFAULT);
    }
    if chip == Some(ChipId::Gm108) || decoder_instance(instance) != 0 {
        return Err(status::NOT_SUPPORTED);
    }
    // Fail closed if the VBIOS BIT 'B' v2 PROM read failed and has not been recovered yet.
    if gpu.vbios_nvenc_flags.is_none() && gpu.vbios_nvenc_flags_failed {
        return Err(status::NOT_SUPPORTED);
    }
    let mut read = |register| match read32(register)? {
        word if is_pri_fault_word(word) => Err(status::NOT_SUPPORTED),
        word => Ok(word),
    };
    let gm107 = chip == Some(ChipId::Gm107);
    // The fuse bit has the opposite sense on GM107.
    let mut flags = u8::from((read(0x2_1500)? & 1 != 0) == gm107);
    let bit6 = if gm107 {
        read(0x2_1218)? & 1 != 0
    } else {
        read(0x2_1644)? & 1 == 0
    };
    flags |= u8::from(bit6) << 6;
    // `_nv018405rm` bytes 1..=3 come from OBJVBIOS+0x1690/0x1691/0x1694/0x1695 (`_nv037435rm`:
    // BIT 'B' v2 flags + `gpu+0x608` strap bits from `0x22408` on Pascal `_nv031120rm` and GV100
    // `_nv031121rm`; Maxwell `_nv031119rm` returns 0 for `0x22408` bits 28/30). Fuse options
    // `0xff000090`/`0x99..=0x9c` exist only on Turing (`_nv029007rm`) and later.
    let vbios = gpu.vbios_nvenc_flags.unwrap_or(0);
    let strap = if gpu.has_video_strap_bits() {
        read(0x2_2408)?
    } else {
        0
    };
    let bit = |word: u32, at: u32| ((word >> at) & 1) as u8;
    let b1 = bit(vbios, 2) | bit(strap, 30);
    let b2 = bit(vbios, 0) | bit(strap, 28);
    let b3 = bit(vbios, 13) | (bit(vbios, 12) << 1);
    let mut codecs = read(if gm107 { 0x8_4644 } else { 0x8_5304 })?;
    let device = (gpu.pci_device_id >> 16) as u16;
    let fused = match chip {
        // Stock does not look at the fuses on these GP106 boards.
        Some(ChipId::Gp106) if matches!(device & !0x40, 0x1c21 | 0x1c22) => false,
        Some(ChipId::Gp104 | ChipId::Gp106) => (read(0x2_1ea8)? | read(0x2_1eac)?) & 1 != 0,
        _ => false,
    };
    if fused {
        codecs &= !(VP8 | NO_VP8);
    } else if codecs & VP8 == 0
        && matches!(
            chip,
            Some(ChipId::Gp102 | ChipId::Gp104 | ChipId::Gp106 | ChipId::Gp107 | ChipId::Gp108)
        )
    {
        codecs |= NO_VP8;
    }
    let mut table = [flags, b1, b2, b3, 0, 0, 0, 0];
    crate::le::idx::put_u32(&mut table, 4, codecs);
    Ok(table)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::le::idx::u32 as get_u32;

    #[test]
    fn default_virtual_gm108_instance_bounds_and_pri_fault_handling() {
        // Virtual GV100 returns DEFAULT without touching BAR0.
        let mut vgpu = GpuFacts::new(0x1400_00a1, 0x1db5_10de, 0, 0xa1);
        vgpu.props.is_virtual = true;
        assert_eq!(table(&vgpu, 0, |_| panic!("must not read")), Ok(DEFAULT));

        // Turing (GSP-RM) returns DEFAULT without touching BAR0.
        let tu104 = GpuFacts::new(0x1640_00a1, 0x1e87_10de, 0, 0xa1);
        assert_eq!(table(&tu104, 0, |_| panic!("must not read")), Ok(DEFAULT));

        // GM108 has no decoder -> NOT_SUPPORTED without touching BAR0.
        let gm108 = GpuFacts::new(0x1180_00a2, 0x1341_10de, 0, 0xa2);
        assert_eq!(
            table(&gm108, 0, |_| panic!("must not read")),
            Err(status::NOT_SUPPORTED)
        );

        // Instances 1..=7 are rejected; instance >= 8 is treated as 0.
        let gv100 = GpuFacts::new(0x1400_00a1, 0x1db5_10de, 0, 0xa1);
        for inst in 1..=7 {
            assert_eq!(
                table(&gv100, inst, |_| panic!("must not read")),
                Err(status::NOT_SUPPORTED)
            );
        }
        let res = table(&gv100, 8, |reg| match reg {
            0x2_1500 | 0x2_1644 | 0x2_2408 => Ok(0),
            0x8_5304 => Ok(0x0000_0016),
            _ => panic!("unexpected reg {reg:#x}"),
        });
        assert_eq!(res, Ok([0x41, 0, 0, 0, 0x16, 0, 0, 0]));

        // PRI fault (e.g. decoder held in reset) maps to NOT_SUPPORTED; transport error propagates.
        assert_eq!(
            table(&gv100, 0, |_| Ok(0xbadf_1201)),
            Err(status::NOT_SUPPORTED)
        );
        assert_eq!(
            table(&gv100, 0, |_| Err(NvStatus(0x22))),
            Err(NvStatus(0x22))
        );
    }

    #[test]
    fn gm107_and_gv100_use_opposite_fuse_polarity_and_distinct_registers() {
        // GM107: fuse bits are active-high (1 -> set), codec reg is 0x84644, no NO_VP8 added.
        let gm107 = GpuFacts::new(0x1170_00a2, 0x1380_10de, 0, 0xa2);
        let t_high = table(&gm107, 0, |reg| match reg {
            0x2_1500 => Ok(1),
            0x2_1218 => Ok(1),
            0x8_4644 => Ok(0x0000_0003), // VP8 bit (1<<2) is 0
            _ => panic!("unexpected GM107 reg {reg:#x}"),
        })
        .unwrap();
        assert_eq!(t_high[0], 0x41);
        assert_eq!(get_u32(&t_high, 4), 0x0000_0003);

        let t_low = table(&gm107, 0, |reg| match reg {
            0x2_1500 => Ok(0),
            0x2_1218 => Ok(0),
            0x8_4644 => Ok(0x0000_0003),
            _ => panic!("unexpected GM107 reg {reg:#x}"),
        })
        .unwrap();
        assert_eq!(t_low[0], 0x00);

        // GV100: fuse bits are active-low (0 -> set), codec reg is 0x85304, no NO_VP8 added.
        let gv100 = GpuFacts::new(0x1400_00a1, 0x1db5_10de, 0, 0xa1);
        let t_gv_low = table(&gv100, 0, |reg| match reg {
            0x2_1500 | 0x2_1644 | 0x2_2408 => Ok(0),
            0x8_5304 => Ok(0x0000_0003),
            _ => panic!("unexpected GV100 reg {reg:#x}"),
        })
        .unwrap();
        assert_eq!(t_gv_low[0], 0x41);
        assert_eq!(get_u32(&t_gv_low, 4), 0x0000_0003);

        let t_gv_high = table(&gv100, 0, |reg| match reg {
            0x2_1500 | 0x2_1644 => Ok(1),
            0x2_2408 => Ok(0),
            0x8_5304 => Ok(0x0000_0003),
            _ => panic!("unexpected GV100 reg {reg:#x}"),
        })
        .unwrap();
        assert_eq!(t_gv_high[0], 0x00);
    }

    #[test]
    fn gp104_and_gp106_apply_vp8_fuse_clearing_board_exception_and_no_vp8_bit() {
        let gp104 = GpuFacts::new(0x1340_00a1, 0x1b80_10de, 0, 0xa1);

        // Fused via 0x21ea8 clears both VP8 and NO_VP8.
        let fused = table(&gp104, 0, |reg| match reg {
            0x2_1500 | 0x2_1644 | 0x2_2408 => Ok(0),
            0x8_5304 => Ok(0x0000_00ff),
            0x2_1ea8 => Ok(1),
            0x2_1eac => Ok(0),
            _ => panic!("unexpected reg {reg:#x}"),
        })
        .unwrap();
        assert_eq!(get_u32(&fused, 4), 0x0000_00ff & !(VP8 | NO_VP8));

        // Unfused with VP8 absent sets NO_VP8.
        let no_vp8 = table(&gp104, 0, |reg| match reg {
            0x2_1500 | 0x2_1644 | 0x2_2408 => Ok(0),
            0x8_5304 => Ok(0x0000_0003),
            0x2_1ea8 | 0x2_1eac => Ok(0),
            _ => panic!("unexpected reg {reg:#x}"),
        })
        .unwrap();
        assert_eq!(get_u32(&no_vp8, 4), 0x0000_0003 | NO_VP8);

        // Unfused with VP8 present leaves NO_VP8 clear.
        let with_vp8 = table(&gp104, 0, |reg| match reg {
            0x2_1500 | 0x2_1644 | 0x2_2408 => Ok(0),
            0x8_5304 => Ok(0x0000_0003 | VP8),
            0x2_1ea8 | 0x2_1eac => Ok(0),
            _ => panic!("unexpected reg {reg:#x}"),
        })
        .unwrap();
        assert_eq!(get_u32(&with_vp8, 4), 0x0000_0003 | VP8);

        // GP106 exempted board (0x1c61 & !0x40 == 0x1c21) skips reading 0x21ea8/0x21eac.
        let gp106_exempt = GpuFacts::new(0x1360_00a1, 0x1c61_10de, 0, 0xa1);
        let exempt = table(&gp106_exempt, 0, |reg| match reg {
            0x2_1500 | 0x2_1644 | 0x2_2408 => Ok(0),
            0x8_5304 => Ok(0x0000_0002),
            _ => panic!("exempt GP106 must not read {reg:#x}"),
        })
        .unwrap();
        assert_eq!(get_u32(&exempt, 4), 0x0000_0002 | NO_VP8);

        // Regular GP106 (0x1c03) checks 0x21ea8 | 0x21eac and clears VP8 | NO_VP8 when 0x21eac bit 0 is set.
        let gp106_regular = GpuFacts::new(0x1360_00a1, 0x1c03_10de, 0, 0xa1);
        let reg_fused = table(&gp106_regular, 0, |reg| match reg {
            0x2_1500 | 0x2_1644 | 0x2_2408 => Ok(0),
            0x8_5304 => Ok(VP8 | NO_VP8 | 0x2),
            0x2_1ea8 => Ok(0),
            0x2_1eac => Ok(1),
            _ => panic!("unexpected reg {reg:#x}"),
        })
        .unwrap();
        assert_eq!(get_u32(&reg_fused, 4), 0x2);
    }
}
