//! DisplayPort AUX Channel & DPCD Link Training (`OBJDPAUX`).
//!
//! Implements `RMUnifiedDpAuxEnable`, `RMEnableNvPhyDpAux`, hardware 16-byte AUX
//! transactions (`NV_PMGR_DP_AUXCTL`/`AUXSTAT`/`AUXDATA`), DPCD capability parsing,
//! and DisplayPort Clock Recovery (CR) + Channel Equalization (EQ) link training.

use crate::gpu::bar0_poll::{poll_register, read32_checked};
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// `NV_PMGR_DP_AUX_BASE` for AUX port `port` (`0..4`, stride `0x80`).
pub const NV_PMGR_DP_AUX_BASE: u32 = 0x0000_e400;
pub const NV_PMGR_DP_AUX_STRIDE: u32 = 0x80;
pub const DP_AUX_DATA_OUT_0: u32 = 0x00;
pub const DP_AUX_DATA_IN_0: u32 = 0x10;
pub const DP_AUX_ADDR: u32 = 0x20;
pub const DP_AUX_CTRL: u32 = 0x24;
pub const DP_AUX_STAT: u32 = 0x28;

pub const DP_AUX_CTRL_CMD_AUXRD: u32 = 9 << 12;
pub const DP_AUX_CTRL_CMD_AUXWR: u32 = 8 << 12;
pub const DP_AUX_CTRL_TRANSACTREQ: u32 = 1 << 31;
pub const DP_AUX_STAT_REPLY_ACK: u32 = 0x0;
pub const DP_AUX_STAT_REPLY_MASK: u32 = 0xf;
pub const DP_AUX_STAT_TIMEOUT: u32 = 1 << 24;

/// Decoded DisplayPort DPCD capability block (`0x00000..0x00003`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpcdCaps {
    pub dpcd_rev: u8,
    pub max_link_rate_270mhz: u8, // 0x06=1.62G, 0x0a=2.7G, 0x14=5.4G, 0x1e=8.1G
    pub max_lane_count: u8,
    pub enhanced_framing: bool,
}

impl DpcdCaps {
    pub const fn parse(raw: &[u8; 4]) -> Self {
        Self {
            dpcd_rev: raw[0],
            max_link_rate_270mhz: raw[1],
            max_lane_count: raw[2] & 0x1f,
            enhanced_framing: (raw[2] & 0x80) != 0,
        }
    }
}

fn dp_aux_wait_complete(io: &mut impl RegisterIo, base: u32) -> Result<(), NvStatus> {
    poll_register(
        io,
        base + DP_AUX_CTRL,
        256,
        0,
        |_| {},
        |ctrl| (ctrl & DP_AUX_CTRL_TRANSACTREQ) == 0,
    )?;
    let stat = read32_checked(io, base + DP_AUX_STAT)?;
    if (stat & DP_AUX_STAT_TIMEOUT) != 0 {
        return Err(NvStatus(0x65)); // NV_ERR_TIMEOUT
    }
    if (stat & DP_AUX_STAT_REPLY_MASK) != DP_AUX_STAT_REPLY_ACK {
        return Err(NvStatus(0x25)); // NV_ERR_INVALID_DATA
    }
    Ok(())
}

/// Executes a bounded 1..=16 byte DisplayPort AUX native read on `port` (`0..4`).
pub fn dp_aux_read(
    io: &mut impl RegisterIo,
    port: u8,
    dpcd_addr: u32,
    out: &mut [u8],
) -> Result<usize, NvStatus> {
    if port >= 4 || out.is_empty() || out.len() > 16 || dpcd_addr >= (1 << 20) {
        return Err(NvStatus(0x1f)); // NV_ERR_INVALID_ARGUMENT
    }
    let base = NV_PMGR_DP_AUX_BASE + (port as u32) * NV_PMGR_DP_AUX_STRIDE;
    io.write32(base + DP_AUX_ADDR, dpcd_addr)?;
    let ctrl = DP_AUX_CTRL_TRANSACTREQ | DP_AUX_CTRL_CMD_AUXRD | ((out.len() as u32 - 1) << 16);
    io.write32(base + DP_AUX_CTRL, ctrl)?;
    dp_aux_wait_complete(io, base)?;

    for (idx, chunk) in out.chunks_mut(4).enumerate() {
        // DPCD payload bytes may legitimately match any 32-bit word (including 0xffff_ffff / 0xbad0_xxxx).
        let w = io.read32(base + DP_AUX_DATA_IN_0 + (idx as u32) * 4)?;
        let mut b = [0u8; 4];
        crate::le::idx::put_u32(&mut b, 0, w);
        crate::le::idx::copy(chunk, &b);
    }
    Ok(out.len())
}

/// Executes a bounded 1..=16 byte DisplayPort AUX native write on `port` (`0..4`).
pub fn dp_aux_write(
    io: &mut impl RegisterIo,
    port: u8,
    dpcd_addr: u32,
    data: &[u8],
) -> Result<usize, NvStatus> {
    if port >= 4 || data.is_empty() || data.len() > 16 || dpcd_addr >= (1 << 20) {
        return Err(NvStatus(0x1f)); // NV_ERR_INVALID_ARGUMENT
    }
    let base = NV_PMGR_DP_AUX_BASE + (port as u32) * NV_PMGR_DP_AUX_STRIDE;
    for (idx, chunk) in data.chunks(4).enumerate() {
        io.write32(
            base + DP_AUX_DATA_OUT_0 + (idx as u32) * 4,
            crate::le::u32(chunk, 0),
        )?;
    }
    io.write32(base + DP_AUX_ADDR, dpcd_addr)?;
    let ctrl = DP_AUX_CTRL_TRANSACTREQ | DP_AUX_CTRL_CMD_AUXWR | ((data.len() as u32 - 1) << 16);
    io.write32(base + DP_AUX_CTRL, ctrl)?;
    dp_aux_wait_complete(io, base)?;
    Ok(data.len())
}

/// Evaluates DPCD lane status bytes (`0x00202..0x00204`) for CR + EQ link training completion.
pub fn is_link_trained(lane_count: u8, lane0_1: u8, lane2_3: u8, align_status: u8) -> bool {
    if (align_status & 0x01) == 0 {
        return false; // INTERLANE_ALIGN_DONE not set
    }
    let mask = 0x07u8; // CR_DONE | CHANNEL_EQ_DONE | SYMBOL_LOCKED
    match lane_count {
        1 => (lane0_1 & mask) == mask,
        2 => (lane0_1 & mask) == mask && ((lane0_1 >> 4) & mask) == mask,
        4 => {
            (lane0_1 & mask) == mask
                && ((lane0_1 >> 4) & mask) == mask
                && (lane2_3 & mask) == mask
                && ((lane2_3 >> 4) & mask) == mask
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockDpAuxRegs {
        data_in0: u32,
    }

    impl RegisterIo for MockDpAuxRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                x if x == NV_PMGR_DP_AUX_BASE + DP_AUX_CTRL => Ok(0), // completed
                x if x == NV_PMGR_DP_AUX_BASE + DP_AUX_STAT => Ok(DP_AUX_STAT_REPLY_ACK),
                x if x == NV_PMGR_DP_AUX_BASE + DP_AUX_DATA_IN_0 => Ok(self.data_in0),
                _ => Ok(0),
            }
        }
        fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
            Ok(())
        }
    }

    #[test]
    fn dp_aux_reads_dpcd_14_hbr3_x4_and_verifies_link_training() {
        // DPCD 1.4, HBR3 (0x1e = 8.1 Gbps), 4 lanes + enhanced framing (0x84)
        let mut regs = MockDpAuxRegs {
            data_in0: u32::from_le_bytes([0x14, 0x1e, 0x84, 0x01]),
        };
        let mut raw = [0u8; 4];
        assert_eq!(dp_aux_read(&mut regs, 0, 0x00000, &mut raw).unwrap(), 4);
        let caps = DpcdCaps::parse(&raw);
        assert_eq!(caps.dpcd_rev, 0x14);
        assert_eq!(caps.max_link_rate_270mhz, 0x1e);
        assert_eq!(caps.max_lane_count, 4);
        assert!(caps.enhanced_framing);
        assert!(is_link_trained(4, 0x77, 0x77, 0x01));
        assert!(!is_link_trained(4, 0x77, 0x71, 0x01));
    }

    #[test]
    fn dp_aux_ignores_stale_stat_until_transactreq_clears_and_supports_write() {
        struct SequencedDpAuxRegs {
            busy_polls_left: u32,
            stale_stat: u32,
            final_stat: u32,
            data_out: [u32; 4],
            data_in0: u32,
            last_addr: u32,
            last_ctrl: u32,
        }

        impl RegisterIo for SequencedDpAuxRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                let base = NV_PMGR_DP_AUX_BASE + NV_PMGR_DP_AUX_STRIDE; // port 1
                match offset {
                    x if x == base + DP_AUX_CTRL => {
                        if self.busy_polls_left > 0 {
                            self.busy_polls_left -= 1;
                            Ok(DP_AUX_CTRL_TRANSACTREQ)
                        } else {
                            Ok(0)
                        }
                    }
                    x if x == base + DP_AUX_STAT => {
                        if self.busy_polls_left > 0 {
                            Ok(self.stale_stat)
                        } else {
                            Ok(self.final_stat)
                        }
                    }
                    x if x == base + DP_AUX_DATA_IN_0 => Ok(self.data_in0),
                    _ => Ok(0),
                }
            }

            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                let base = NV_PMGR_DP_AUX_BASE + NV_PMGR_DP_AUX_STRIDE; // port 1
                if offset == base + DP_AUX_ADDR {
                    self.last_addr = value;
                } else if offset == base + DP_AUX_CTRL {
                    self.last_ctrl = value;
                } else if offset >= base + DP_AUX_DATA_OUT_0
                    && offset < base + DP_AUX_DATA_OUT_0 + 16
                {
                    let idx = ((offset - (base + DP_AUX_DATA_OUT_0)) / 4) as usize;
                    self.data_out[idx] = value;
                }
                Ok(())
            }
        }

        // Stale TIMEOUT from a prior transaction while TRANSACTREQ=1 must not abort a clean read.
        let mut regs = SequencedDpAuxRegs {
            busy_polls_left: 2,
            stale_stat: DP_AUX_STAT_TIMEOUT,
            final_stat: DP_AUX_STAT_REPLY_ACK,
            data_out: [0; 4],
            data_in0: u32::from_le_bytes([0x12, 0x0a, 0x04, 0x00]),
            last_addr: 0,
            last_ctrl: 0,
        };
        let mut raw = [0u8; 4];
        assert_eq!(dp_aux_read(&mut regs, 1, 0x00000, &mut raw).unwrap(), 4);
        assert_eq!(raw, [0x12, 0x0a, 0x04, 0x00]);

        // Native 5-byte AUX write packs DATA_OUT_0/1 little-endian and issues AUXWR.
        regs.busy_polls_left = 1;
        let payload = [0x01, 0x02, 0x03, 0x04, 0x05];
        assert_eq!(dp_aux_write(&mut regs, 1, 0x00100, &payload).unwrap(), 5);
        assert_eq!(regs.last_addr, 0x00100);
        assert_eq!(
            regs.last_ctrl,
            DP_AUX_CTRL_TRANSACTREQ | DP_AUX_CTRL_CMD_AUXWR | (4 << 16)
        );
        assert_eq!(
            regs.data_out[0],
            u32::from_le_bytes([0x01, 0x02, 0x03, 0x04])
        );
        assert_eq!(
            regs.data_out[1],
            u32::from_le_bytes([0x05, 0x00, 0x00, 0x00])
        );

        // NACK reply returns NV_ERR_INVALID_DATA (0x25); invalid args return 0x1f.
        regs.final_stat = 0x1;
        assert_eq!(
            dp_aux_write(&mut regs, 1, 0x00100, &payload),
            Err(NvStatus(0x25))
        );
        assert_eq!(
            dp_aux_write(&mut regs, 4, 0x00100, &payload),
            Err(NvStatus(0x1f))
        );
        assert_eq!(
            dp_aux_write(&mut regs, 0, 0x00100, &[]),
            Err(NvStatus(0x1f))
        );
    }

    #[test]
    fn dp_aux_fails_closed_on_pri_fault_and_bus_loss_in_ctrl_and_stat() {
        struct FaultDpAuxRegs {
            ctrl: u32,
            stat: u32,
            data_in0: u32,
            ctrl_reads: u32,
            stat_reads: u32,
            data_reads: u32,
        }

        impl RegisterIo for FaultDpAuxRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    x if x == NV_PMGR_DP_AUX_BASE + DP_AUX_CTRL => {
                        self.ctrl_reads += 1;
                        Ok(self.ctrl)
                    }
                    x if x == NV_PMGR_DP_AUX_BASE + DP_AUX_STAT => {
                        self.stat_reads += 1;
                        Ok(self.stat)
                    }
                    x if x == NV_PMGR_DP_AUX_BASE + DP_AUX_DATA_IN_0 => {
                        self.data_reads += 1;
                        Ok(self.data_in0)
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                Ok(())
            }
        }

        // PRI fault or bus loss on DP_AUX_CTRL must fail on poll 1 with INVALID_STATE
        // without spinning 256 iterations or touching DP_AUX_STAT / DP_AUX_DATA_IN_0.
        for bad in [u32::MAX, 0xbad0_0000, 0xbadf_5000, 0xbadf_5040] {
            let mut regs = FaultDpAuxRegs {
                ctrl: bad,
                stat: DP_AUX_STAT_REPLY_ACK,
                data_in0: 0x1234_5678,
                ctrl_reads: 0,
                stat_reads: 0,
                data_reads: 0,
            };
            let mut out = [0u8; 4];
            assert_eq!(
                dp_aux_read(&mut regs, 0, 0x00000, &mut out),
                Err(crate::rmapi::status::INVALID_STATE)
            );
            assert_eq!(regs.ctrl_reads, 1);
            assert_eq!(regs.stat_reads, 0);
            assert_eq!(regs.data_reads, 0);

            regs.ctrl_reads = 0;
            assert_eq!(
                dp_aux_write(&mut regs, 0, 0x00100, &[0x01]),
                Err(crate::rmapi::status::INVALID_STATE)
            );
            assert_eq!(regs.ctrl_reads, 1);
            assert_eq!(regs.stat_reads, 0);
        }

        // PRI fault or bus loss on DP_AUX_STAT must fail with INVALID_STATE
        // (including 0xbad0_0000 and 0xbadf_5000 whose TIMEOUT and REPLY bits are 0).
        for bad in [u32::MAX, 0xbad0_0000, 0xbadf_5000, 0xbadf_5040] {
            let mut regs = FaultDpAuxRegs {
                ctrl: 0,
                stat: bad,
                data_in0: 0x1234_5678,
                ctrl_reads: 0,
                stat_reads: 0,
                data_reads: 0,
            };
            let mut out = [0u8; 4];
            assert_eq!(
                dp_aux_read(&mut regs, 0, 0x00000, &mut out),
                Err(crate::rmapi::status::INVALID_STATE)
            );
            assert_eq!(regs.ctrl_reads, 1);
            assert_eq!(regs.stat_reads, 1);
            assert_eq!(regs.data_reads, 0);

            regs.ctrl_reads = 0;
            regs.stat_reads = 0;
            assert_eq!(
                dp_aux_write(&mut regs, 0, 0x00100, &[0x01]),
                Err(crate::rmapi::status::INVALID_STATE)
            );
            assert_eq!(regs.ctrl_reads, 1);
            assert_eq!(regs.stat_reads, 1);
        }

        // Legitimate DPCD payload bytes matching 0xffff_ffff or 0xbad0_xxxx / 0xbadf_xxxx must pass.
        for payload in [u32::MAX, 0xbad0_0000, 0xbadf_5000] {
            let mut regs = FaultDpAuxRegs {
                ctrl: 0,
                stat: DP_AUX_STAT_REPLY_ACK,
                data_in0: payload,
                ctrl_reads: 0,
                stat_reads: 0,
                data_reads: 0,
            };
            let mut out = [0u8; 4];
            assert_eq!(dp_aux_read(&mut regs, 0, 0x00000, &mut out), Ok(4));
            assert_eq!(out, payload.to_le_bytes());
        }
    }
}
