//! GP104 physical framebuffer topology from the MemorySystem and OBJBUS providers.
use super::{gr_golden::is_pri_error, gr_level, registers::RegisterIo};
use nv_rs_abi::NvStatus;

fn active_partition_mask(count: u32, disabled: u32) -> u32 {
    !disabled & 1_u32.wrapping_shl(count & 31).wrapping_sub(1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp104FramebufferGeometry {
    pub bus_width_bits: u32,
    pub fbp_count: u32,
    pub fbp_mask: u32,
    pub l2_bytes: u32,
    pub ltc_count: u32,
    pub lts_count: u32,
}

/// Refuses each read that gives an error word.
pub(crate) struct CheckedRegisterIo<'a, R>(pub(crate) &'a mut R);

impl<R: RegisterIo> RegisterIo for CheckedRegisterIo<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let value = self.0.read32(offset)?;
        if is_pri_error(value) {
            return Err(crate::rmapi::status::INVALID_STATE);
        }
        Ok(value)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.write32(offset, value)
    }
}

impl<R: gr_level::FuseDiagnostics> gr_level::FuseDiagnostics for CheckedRegisterIo<'_, R> {
    fn jtag_asserted(&mut self) -> Result<(), NvStatus> {
        self.0.jtag_asserted()
    }
}

impl Gp104FramebufferGeometry {
    /// Read the posted physical function with the same unit-zero and fuse
    /// apertures used by `_nv041602rm` and the static configuration `_nv041632rm`.
    pub fn read<R: RegisterIo + gr_level::FuseDiagnostics>(
        io: &mut R,
        ram_type: u32,
    ) -> Result<Self, NvStatus> {
        let mut io = CheckedRegisterIo(io);
        // GP104 OBJFUSE+118 returns the low 16 bits for these disable masks.
        let max_fbios = io.read32(0x2_243c)?;
        let disabled_fbios = gr_level::fuse_read(&mut io, false, true, 0xc14)? & 0xffff;
        let active_fbios = if max_fbios >= u32::BITS {
            !disabled_fbios
        } else {
            active_partition_mask(max_fbios, disabled_fbios)
        };
        let active = active_fbios.count_ones();
        let half = if active == 0 {
            0
        } else {
            (gr_level::fuse_read(&mut io, false, true, 0xc00)? & active_fbios).count_ones()
        };
        // _nv044800rm uses 32-bit channels when any active FBIO is half-width.
        let bus_width_bits = if half != 0 {
            (2 * active - half) * 32
        } else if matches!(ram_type, 14 | 15) {
            active * 2 * 128
        } else {
            active * 2 * 32
        };
        let fbp_count = io.read32(0x12_0074)? & 31;
        let disabled_fbps = gr_level::fuse_read(&mut io, false, true, 0xd38)? & 0xffff;
        let max_fbps = io.read32(0x2_2438)? & 31;
        let ltc_count = io.read32(crate::mmu::placement::LTC_COUNT)? & 31;
        let lts_per_ltc = io.read32(0x14_0480)?;
        let lts_count = ltc_count * (lts_per_ltc >> 28);
        let cache = io.read32(0x14_058c)?;
        let slice_size_kib = cache & 0xffff;
        let slices_per_ltc = (cache >> 16) & 31;
        // _nv044942rm completes the calculation in 32-bit registers.
        let l2_bytes = slice_size_kib
            .wrapping_mul(ltc_count)
            .wrapping_mul(slices_per_ltc)
            << 10;
        Ok(Self {
            bus_width_bits,
            fbp_count,
            fbp_mask: active_partition_mask(max_fbps, disabled_fbps),
            l2_bytes,
            ltc_count,
            lts_count,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct GeometryIo {
        max_fbios: u32,
        disabled_fbios: u32,
        half_fbios: u32,
        max_fbps: u32,
        disabled_fbps: u32,
        fbp_count: u32,
        ltc_count: u32,
        ltc: u32,
        cache: u32,
        jtag: u32,
        jtag_err: Option<NvStatus>,
        fault: Option<(u32, u32)>,
        half_fuse_reads: u32,
    }

    impl Default for GeometryIo {
        fn default() -> Self {
            Self {
                max_fbios: 4,
                disabled_fbios: 0,
                half_fbios: 0,
                max_fbps: 4,
                disabled_fbps: 0,
                fbp_count: 4,
                ltc_count: 8,
                ltc: 0x201c_0062,
                cache: 0x0002_0080,
                jtag: 8,
                jtag_err: None,
                fault: None,
                half_fuse_reads: 0,
            }
        }
    }

    impl RegisterIo for GeometryIo {
        fn read32(&mut self, register: u32) -> Result<u32, NvStatus> {
            if let Some((fault_reg, val)) = self.fault
                && register == fault_reg
            {
                return Ok(val);
            }
            if register == gr_level::FUSE_BLOCK + 0xc00 {
                self.half_fuse_reads += 1;
            }
            Ok(match register {
                0x2_243c => self.max_fbios,
                x if x == gr_level::FUSE_BLOCK + 0xc14 => self.disabled_fbios,
                x if x == gr_level::FUSE_BLOCK + 0xc00 => self.half_fbios,
                0x12_0074 => self.fbp_count,
                x if x == gr_level::FUSE_BLOCK + 0xd38 => self.disabled_fbps,
                0x2_2438 => self.max_fbps,
                crate::mmu::placement::LTC_COUNT => self.ltc_count,
                0x14_0480 => self.ltc,
                0x14_058c => self.cache,
                gr_level::JTAG_REGISTER => self.jtag,
                _ => 0,
            })
        }

        fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
            unreachable!()
        }
    }

    impl gr_level::FuseDiagnostics for GeometryIo {
        fn jtag_asserted(&mut self) -> Result<(), NvStatus> {
            match self.jtag_err {
                Some(err) => Err(err),
                None => Ok(()),
            }
        }
    }

    #[test]
    fn active_partition_mask_handles_bounds_and_disable_bits() {
        assert_eq!(active_partition_mask(0, 0), 0);
        assert_eq!(active_partition_mask(4, 0), 0b1111);
        assert_eq!(active_partition_mask(4, 0b1_0101), 0b1010);
        assert_eq!(active_partition_mask(4, 0xffff), 0);
        assert_eq!(active_partition_mask(31, 0b10), 0x7fff_fffd);
    }

    #[test]
    fn reads_normal_gp104_p4_and_bus_width_variants() {
        let mut io = GeometryIo::default();
        assert_eq!(
            Gp104FramebufferGeometry::read(&mut io, 8),
            Ok(Gp104FramebufferGeometry {
                bus_width_bits: 256,
                fbp_count: 4,
                fbp_mask: 0xf,
                l2_bytes: 2 << 20,
                ltc_count: 8,
                lts_count: 16,
            })
        );
        assert_eq!(io.half_fuse_reads, 1);

        let mut hbm = GeometryIo::default();
        assert_eq!(
            Gp104FramebufferGeometry::read(&mut hbm, 15)
                .unwrap()
                .bus_width_bits,
            1024
        );

        let mut half = GeometryIo {
            disabled_fbios: 0b0010,
            half_fbios: 0b0101,
            disabled_fbps: 0b0100,
            ..Default::default()
        };
        let geom = Gp104FramebufferGeometry::read(&mut half, 15).unwrap();
        assert_eq!(geom.bus_width_bits, (2 * 3 - 2) * 32);
        assert_eq!(geom.fbp_mask, 0b1011);
    }

    #[test]
    fn skips_half_fuse_when_zero_active_and_checks_jtag_and_pri_faults() {
        let mut zero_active = GeometryIo {
            max_fbios: 0,
            ..Default::default()
        };
        let geom = Gp104FramebufferGeometry::read(&mut zero_active, 8).unwrap();
        assert_eq!(geom.bus_width_bits, 0);
        assert_eq!(zero_active.half_fuse_reads, 0);

        let mut jtag_fail = GeometryIo {
            jtag: 0,
            jtag_err: Some(NvStatus::NOT_SUPPORTED),
            ..Default::default()
        };
        assert_eq!(
            Gp104FramebufferGeometry::read(&mut jtag_fail, 8),
            Err(NvStatus::NOT_SUPPORTED)
        );

        let mut wide = GeometryIo {
            max_fbios: 32,
            disabled_fbios: 0xfffe,
            ..Default::default()
        };
        assert_eq!(
            Gp104FramebufferGeometry::read(&mut wide, 8)
                .unwrap()
                .bus_width_bits,
            17 * 2 * 32
        );

        for reg in [
            0x2_243c,
            gr_level::JTAG_REGISTER,
            gr_level::FUSE_BLOCK + 0xc14,
            gr_level::FUSE_BLOCK + 0xc00,
            0x12_0074,
            gr_level::FUSE_BLOCK + 0xd38,
            0x2_2438,
            crate::mmu::placement::LTC_COUNT,
            0x14_0480,
            0x14_058c,
        ] {
            for invalid in [0xbad0_1234, u32::MAX] {
                let mut io = GeometryIo {
                    fault: Some((reg, invalid)),
                    ..Default::default()
                };
                assert_eq!(
                    Gp104FramebufferGeometry::read(&mut io, 8),
                    Err(crate::rmapi::status::INVALID_STATE),
                    "reg={reg:#x} invalid={invalid:#x}"
                );
            }
        }
    }
}
