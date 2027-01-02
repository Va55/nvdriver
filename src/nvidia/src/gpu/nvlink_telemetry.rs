//! NVLink 2.0–5.0 Per-Link Telemetry, Error Counters, & Low-Power L2 State (`0x208030*`).
//!
//! Reads live per-link NVLink TX/RX throughput counters and CRC/replay/recovery error
//! registers on GV100 (6× NVLink 2.0 `NVLDL` blocks at `0x00a0_0000 + link * 0x4_0000`)
//! for `nvidia-smi nvlink -g 0` and `nvidia-smi nvlink -e`.

use crate::gpu::bar0_poll::read32_checked_gpu_lost;
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// GV100 NVLink Data Link (`NVLDL`) BAR0 base & per-link stride (6 links on V100-SXM2).
pub const GV100_NVLDL_BASE: u32 = 0x00a0_0000;
pub const GV100_NVLDL_STRIDE: u32 = 0x0004_0000;
pub const GV100_MAX_LINKS: usize = 6;

/// `NVLDL` register offsets relative to link base.
pub const NVLDL_TOP_LINK_STATE: u32 = 0x0000;
pub const NVLDL_TX_ERROR_COUNT: u32 = 0x2020;
pub const NVLDL_RX_ERROR_COUNT: u32 = 0x3020;
pub const NVLDL_TP_TX_DATA_LO: u32 = 0x2200;
pub const NVLDL_TP_TX_DATA_HI: u32 = 0x2204;
pub const NVLDL_TP_RX_DATA_LO: u32 = 0x3200;
pub const NVLDL_TP_RX_DATA_HI: u32 = 0x3204;

/// Decoded NVLink link state (`NVLDL_TOP_LINK_STATE[7:0]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum NvlinkState {
    Init = 0,
    HwCfg = 1,
    SwCfg = 2,
    Active = 3,
    Fault = 4,
    SleepL2 = 5,
    Unknown = 0xff,
}

impl NvlinkState {
    pub const fn from_raw(raw: u8) -> Self {
        match raw {
            0 => Self::Init,
            1 => Self::HwCfg,
            2 => Self::SwCfg,
            3 => Self::Active,
            4 => Self::Fault,
            5 => Self::SleepL2,
            _ => Self::Unknown,
        }
    }
}

/// Live telemetry snapshot for a single NVLink link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvlinkLinkTelemetry {
    pub link_id: u8,
    pub state: NvlinkState,
    pub tx_kib: u64,
    pub rx_kib: u64,
    pub replay_errors: u32,
    pub crc_flit_errors: u32,
}

impl NvlinkLinkTelemetry {
    pub const fn empty(link_id: u8) -> Self {
        Self {
            link_id,
            state: NvlinkState::Init,
            tx_kib: 0,
            rx_kib: 0,
            replay_errors: 0,
            crc_flit_errors: 0,
        }
    }
}

/// Reads a 64-bit hardware counter (`HI`/`LO`) without 32-bit rollover tearing.
/// Counter words are kept raw because live 32-bit halves can legitimately equal any bit pattern.
fn read_counter64(io: &mut impl RegisterIo, lo_reg: u32, hi_reg: u32) -> Result<u64, NvStatus> {
    let hi1 = io.read32(hi_reg)?;
    let lo1 = io.read32(lo_reg)?;
    let hi2 = io.read32(hi_reg)?;
    if hi1 == hi2 {
        Ok(((hi1 as u64) << 32) | (lo1 as u64))
    } else {
        let lo2 = io.read32(lo_reg)?;
        Ok(((hi2 as u64) << 32) | (lo2 as u64))
    }
}

/// Reads live state, TX/RX throughput counters, and replay/CRC errors for GV100 link `0..6`.
pub fn read_gv100_link_telemetry(
    io: &mut impl RegisterIo,
    link_id: u8,
) -> Result<NvlinkLinkTelemetry, NvStatus> {
    if (link_id as usize) >= GV100_MAX_LINKS {
        return Err(NvStatus(0x1f)); // NV_ERR_INVALID_ARGUMENT
    }
    let base = GV100_NVLDL_BASE + (link_id as u32) * GV100_NVLDL_STRIDE;
    let state_word = read32_checked_gpu_lost(io, base + NVLDL_TOP_LINK_STATE)?;
    let state_raw = (state_word & 0xff) as u8;
    let tx_kib = read_counter64(io, base + NVLDL_TP_TX_DATA_LO, base + NVLDL_TP_TX_DATA_HI)?;
    let rx_kib = read_counter64(io, base + NVLDL_TP_RX_DATA_LO, base + NVLDL_TP_RX_DATA_HI)?;
    let tx_err = read32_checked_gpu_lost(io, base + NVLDL_TX_ERROR_COUNT)?;
    let rx_err = read32_checked_gpu_lost(io, base + NVLDL_RX_ERROR_COUNT)?;

    Ok(NvlinkLinkTelemetry {
        link_id,
        state: NvlinkState::from_raw(state_raw),
        tx_kib,
        rx_kib,
        replay_errors: tx_err & 0xffff,
        crc_flit_errors: rx_err & 0xffff,
    })
}

/// Reads all 6 GV100 NVLink links into `out` and returns the bitmask of `Active` links.
pub fn read_all_gv100_links(
    io: &mut impl RegisterIo,
    out: &mut [NvlinkLinkTelemetry; GV100_MAX_LINKS],
) -> Result<u32, NvStatus> {
    let mut active_mask = 0u32;
    for (link, slot) in out.iter_mut().enumerate().take(GV100_MAX_LINKS) {
        let t = read_gv100_link_telemetry(io, link as u8)?;
        if t.state == NvlinkState::Active {
            active_mask |= 1u32 << link;
        }
        *slot = t;
    }
    Ok(active_mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockNvlinkRegs;

    impl RegisterIo for MockNvlinkRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            let rel = offset.wrapping_sub(GV100_NVLDL_BASE) % GV100_NVLDL_STRIDE;
            match rel {
                NVLDL_TOP_LINK_STATE => Ok(3), // Active
                NVLDL_TP_TX_DATA_LO => Ok(1024),
                NVLDL_TP_RX_DATA_LO => Ok(2048),
                NVLDL_TX_ERROR_COUNT => Ok(0),
                NVLDL_RX_ERROR_COUNT => Ok(1),
                _ => Ok(0),
            }
        }
        fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
            Ok(())
        }
    }

    #[test]
    fn reads_all_six_gv100_nvlink_telemetry_counters() {
        let mut regs = MockNvlinkRegs;
        let mut out = [NvlinkLinkTelemetry::empty(0); GV100_MAX_LINKS];
        let mask = read_all_gv100_links(&mut regs, &mut out).unwrap();
        assert_eq!(mask, 0x3f);
        assert_eq!(out[0].tx_kib, 1024);
        assert_eq!(out[0].rx_kib, 2048);
        assert_eq!(out[0].crc_flit_errors, 1);
    }

    #[test]
    fn nvlink_counter64_handles_hi_rollover_and_detects_lost_gpu() {
        struct RolloverRegs {
            tx_hi_reads: u32,
            lost: bool,
        }
        impl RegisterIo for RolloverRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if self.lost {
                    return Ok(u32::MAX);
                }
                let rel = offset.wrapping_sub(GV100_NVLDL_BASE) % GV100_NVLDL_STRIDE;
                match rel {
                    NVLDL_TOP_LINK_STATE => Ok(3),
                    NVLDL_TP_TX_DATA_HI => {
                        self.tx_hi_reads += 1;
                        // Roll over from hi=1 to hi=2 between first and second HI read.
                        Ok(if self.tx_hi_reads == 1 { 1 } else { 2 })
                    }
                    NVLDL_TP_TX_DATA_LO => {
                        // First LO read was before rollover (0xffff_fff0); re-read after rollover is 0x10.
                        Ok(if self.tx_hi_reads == 1 {
                            0xffff_fff0
                        } else {
                            0x10
                        })
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                Ok(())
            }
        }

        let mut regs = RolloverRegs {
            tx_hi_reads: 0,
            lost: false,
        };
        let t = read_gv100_link_telemetry(&mut regs, 0).unwrap();
        assert_eq!(t.tx_kib, (2u64 << 32) | 0x10);

        regs.lost = true;
        assert_eq!(read_gv100_link_telemetry(&mut regs, 0), Err(NvStatus(0x0f)));
    }

    #[test]
    fn nvlink_telemetry_fails_closed_on_pri_errors_and_preserves_counter_words() {
        struct FaultRegs {
            state: u32,
            tx_lo: u32,
            tx_err: u32,
            rx_err: u32,
        }

        impl RegisterIo for FaultRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                let rel = offset.wrapping_sub(GV100_NVLDL_BASE) % GV100_NVLDL_STRIDE;
                match rel {
                    NVLDL_TOP_LINK_STATE => Ok(self.state),
                    NVLDL_TP_TX_DATA_LO => Ok(self.tx_lo),
                    NVLDL_TX_ERROR_COUNT => Ok(self.tx_err),
                    NVLDL_RX_ERROR_COUNT => Ok(self.rx_err),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                Ok(())
            }
        }

        let inv = crate::rmapi::status::INVALID_STATE;
        for pri in [0xbad0_0003, 0xbadf_5003] {
            // Link state PRI error with low byte 0x03 must NOT decode as NvlinkState::Active.
            let mut regs = FaultRegs {
                state: pri,
                tx_lo: 0,
                tx_err: 0,
                rx_err: 0,
            };
            assert_eq!(read_gv100_link_telemetry(&mut regs, 0), Err(inv));

            // TX/RX error count PRI errors must fail with INVALID_STATE.
            let mut regs = FaultRegs {
                state: 3,
                tx_lo: 0,
                tx_err: pri,
                rx_err: 0,
            };
            assert_eq!(read_gv100_link_telemetry(&mut regs, 0), Err(inv));

            let mut regs = FaultRegs {
                state: 3,
                tx_lo: 0,
                tx_err: 0,
                rx_err: pri,
            };
            assert_eq!(read_gv100_link_telemetry(&mut regs, 0), Err(inv));
        }

        // Bus loss on TX/RX error count continues to report NV_ERR_GPU_IS_LOST (0x0f).
        let mut regs = FaultRegs {
            state: 3,
            tx_lo: 0,
            tx_err: u32::MAX,
            rx_err: 0,
        };
        assert_eq!(read_gv100_link_telemetry(&mut regs, 0), Err(NvStatus(0x0f)));

        // Legitimate 32-bit throughput counter words matching 0xffff_ffff / 0xbadf_5003 pass.
        for counter in [u32::MAX, 0xbadf_5003] {
            let mut regs = FaultRegs {
                state: 3,
                tx_lo: counter,
                tx_err: 0,
                rx_err: 0,
            };
            let t = read_gv100_link_telemetry(&mut regs, 0).unwrap();
            assert_eq!(t.tx_kib, u64::from(counter));
        }
    }
}
