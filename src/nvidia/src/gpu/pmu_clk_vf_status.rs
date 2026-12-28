//! GV100 UNIT_CLK CLK_VF_POINT GET_STATUS request and readback.

use super::pmu_clk_groups::{ClkGroup, UNIT_CLK};
use super::pmu_surface_size::GV100_SUPER_SURFACE_BYTES;
use super::pmu_volt::{build_unit_boardobjgrp_rpc, RPC_SIZE_BOARDOBJGRP_CMD};
use crate::le::idx;

// Stock 580.178.04 RM _nv020035rm, 0x1af59c..0x1af5b2.
pub const CLK_VF_POINT_STATUS_OFFSET: usize = 0x0b_8c50;
pub const HEADER_BYTES: usize = 0x110;
pub const ENTRY_STRIDE: usize = 0xa0;
pub const RM_WINDOW_BYTES: usize = HEADER_BYTES + 2048 * ENTRY_STRIDE;

const GROUP_TYPE: u8 = 0x05;
const CLASS_ID: u8 = ClkGroup::VfPoint as u8;
const MAX_SLOTS: usize = 512;
const GPC_POINTS: usize = 128;
const DISP_POINTS: usize = 3;
const POINT_COUNT: usize = GPC_POINTS + 1 + DISP_POINTS;
const MASK_OFFSET: usize = 0x08;

pub const MIN_READ_BYTES: usize = HEADER_BYTES + POINT_COUNT * ENTRY_STRIDE;

const _: () = assert!(RM_WINDOW_BYTES == 0x5_0110);
const _: () = assert!(MIN_READ_BYTES == 0x5390);
const _: () =
    assert!((CLK_VF_POINT_STATUS_OFFSET + RM_WINDOW_BYTES) as u64 <= GV100_SUPER_SURFACE_BYTES);

/// Build the pre-submit GV100 CLK_VF_POINT GET_STATUS request.
///
/// Stock RM `_nv017936rm` passes `bCopyOut = 1` to `_nv012207rm`.
/// The request length excludes transport framing and DMEM scratch.
pub fn build_clk_vf_point_get_status_rpc() -> [u8; RPC_SIZE_BOARDOBJGRP_CMD] {
    build_unit_boardobjgrp_rpc(UNIT_CLK, CLASS_ID, true)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClkVfPoint {
    pub freq_mhz: u32,
    pub volt_uv: u32,
}

/// Borrowed, validated view of the GPC VF curve and fixed-domain LOGIC-rail floors.
pub struct ClkVfStatus<'a> {
    entries: &'a [[u8; ENTRY_STRIDE]; POINT_COUNT],
}

impl<'a> ClkVfStatus<'a> {
    /// Read the first 132 slots from a completed GET_STATUS window.
    /// The buffer starts at `CLK_VF_POINT_STATUS_OFFSET` and may be trimmed to
    /// `MIN_READ_BYTES`. GPC frequencies may plateau as voltage increases.
    pub fn parse(status: &'a [u8]) -> Option<Self> {
        let (header, entries) = status.get(..MIN_READ_BYTES)?.split_at(HEADER_BYTES);
        if header[0] != GROUP_TYPE
            || header[2] != CLASS_ID
            || !(POINT_COUNT..=MAX_SLOTS).contains(&usize::from(idx::u16(header, 4)))
        {
            return None;
        }

        let entries = entries.as_chunks::<ENTRY_STRIDE>().0.first_chunk()?;
        let mut last_freq = 0;
        let mut last_volt = 0;
        for (slot, entry) in entries.iter().enumerate() {
            let gpc = slot < GPC_POINTS;
            let expected_type = if gpc { 3 } else { 2 };
            if entry[0] != expected_type || header[MASK_OFFSET + slot / 8] & (1 << (slot % 8)) == 0
            {
                return None;
            }
            let point = decode_vf_status(entry);
            if point.freq_mhz == 0 || point.volt_uv == 0 {
                return None;
            }
            if gpc {
                if point.freq_mhz < last_freq || point.volt_uv < last_volt {
                    return None;
                }
                last_freq = point.freq_mhz;
                last_volt = point.volt_uv;
            }
        }
        Some(Self { entries })
    }

    pub fn gpc_points(&self) -> impl DoubleEndedIterator<Item = ClkVfPoint> + '_ {
        self.entries[..GPC_POINTS].iter().map(decode_vf_status)
    }

    pub fn mclk_point(&self) -> ClkVfPoint {
        decode_vf_status(&self.entries[GPC_POINTS])
    }

    pub fn disp_points(&self) -> [ClkVfPoint; DISP_POINTS] {
        core::array::from_fn(|i| decode_vf_status(&self.entries[GPC_POINTS + 1 + i]))
    }

    /// Lowest recorded voltage that provides at least `target_mhz`.
    pub fn gpc_min_voltage_uv(&self, target_mhz: u32) -> Option<u32> {
        self.gpc_points()
            .find(|point| point.freq_mhz >= target_mhz)
            .map(|point| point.volt_uv)
    }

    /// Highest recorded frequency at or below `volt_uv`.
    pub fn gpc_max_freq_mhz(&self, volt_uv: u32) -> Option<u32> {
        self.gpc_points()
            .rfind(|point| point.volt_uv <= volt_uv)
            .map(|point| point.freq_mhz)
    }

    pub fn mclk_logic_vmin_uv(&self) -> u32 {
        self.mclk_point().volt_uv
    }

    /// Apply the MCLK LOGIC-rail floor while memory is in P0.
    pub fn effective_logic_volt_uv(
        &self,
        target_gpc_mhz: u32,
        mclk_p0_active: bool,
    ) -> Option<u32> {
        let mut volt_uv = self.gpc_min_voltage_uv(target_gpc_mhz)?;
        if mclk_p0_active {
            volt_uv = volt_uv.max(self.mclk_logic_vmin_uv());
        }
        Some(volt_uv)
    }
}

fn decode_vf_status(entry: &[u8; ENTRY_STRIDE]) -> ClkVfPoint {
    // Falcon pmu-23.bin, 0x27001 and 0x27007.
    ClkVfPoint {
        freq_mhz: idx::u32(entry, 0x0c),
        volt_uv: idx::u32(entry, 0x10),
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::{vec, vec::Vec};

    #[test]
    fn get_status_rpc_matches_stock_pre_submit_bytes() {
        assert_eq!(
            build_clk_vf_point_get_status_rpc(),
            [
                0x00, 0x0d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x05, 0x01, 0x00, 0x00,
            ],
        );
    }

    fn entry_start(slot: usize) -> usize {
        HEADER_BYTES + slot * ENTRY_STRIDE
    }

    fn fixture(mclk: (u32, u32), bytes: usize) -> Vec<u8> {
        let mut status = vec![0; bytes];
        status[0] = 5;
        status[2] = 5;
        idx::put_u16(&mut status, 4, 132);
        let gpc = (0..128u32).map(|i| (405 + 15 * i.saturating_sub(1), 450_000 + 6250 * i));
        let fixed = [mclk, (810, 643_750), (1080, 693_750), (1325, 768_750)];
        for (slot, (freq, volt)) in gpc.chain(fixed).enumerate() {
            status[8 + slot / 8] |= 1 << (slot % 8);
            let start = entry_start(slot);
            status[start] = if slot < 128 { 3 } else { 2 };
            idx::put_u32(&mut status, start + 0x0c, freq);
            idx::put_u32(&mut status, start + 0x10, volt);
        }
        status
    }

    #[test]
    fn readback_and_p0_memory_floor() {
        for (mclk, bytes) in [
            ((850, 618_750), MIN_READ_BYTES),
            ((877, 693_750), RM_WINDOW_BYTES),
        ] {
            let status = fixture(mclk, bytes);
            let vf = ClkVfStatus::parse(&status).unwrap();
            assert_eq!(vf.gpc_points().count(), 128);
            let point = vf.mclk_point();
            assert_eq!((point.freq_mhz, point.volt_uv), mclk);
            assert_eq!(vf.mclk_logic_vmin_uv(), mclk.1);
            assert_eq!(
                vf.disp_points().map(|p| (p.freq_mhz, p.volt_uv)),
                [(810, 643_750), (1080, 693_750), (1325, 768_750)]
            );
            assert_eq!(vf.effective_logic_volt_uv(405, false), Some(450_000));
            assert_eq!(vf.effective_logic_volt_uv(405, true), Some(mclk.1));
            assert_eq!(vf.effective_logic_volt_uv(2295, true), Some(1_243_750));
            assert_eq!(vf.effective_logic_volt_uv(2296, true), None);
        }
    }

    #[test]
    fn gpc_lookup_boundaries_and_plateaus() {
        let status = fixture((877, 693_750), MIN_READ_BYTES);
        let vf = ClkVfStatus::parse(&status).unwrap();
        for (mhz, uv) in [
            (0, Some(450_000)),
            (405, Some(450_000)),
            (406, Some(462_500)),
            (420, Some(462_500)),
            (2295, Some(1_243_750)),
            (2296, None),
        ] {
            assert_eq!(vf.gpc_min_voltage_uv(mhz), uv);
        }
        for (uv, mhz) in [
            (449_999, None),
            (450_000, Some(405)),
            (462_499, Some(405)),
            (462_500, Some(420)),
            (u32::MAX, Some(2295)),
        ] {
            assert_eq!(vf.gpc_max_freq_mhz(uv), mhz);
        }
    }

    #[test]
    fn rejects_short_reads_and_invalid_headers() {
        let mut status = fixture((877, 693_750), MIN_READ_BYTES);
        assert!(ClkVfStatus::parse(&status[..MIN_READ_BYTES - 1]).is_none());
        for (offset, bad) in [(0, 4), (2, 4), (8, 0xfe), (24, 0x07)] {
            let saved = status[offset];
            status[offset] = bad;
            assert!(
                ClkVfStatus::parse(&status).is_none(),
                "header byte {offset}"
            );
            status[offset] = saved;
        }
        for slots in [131, 513] {
            idx::put_u16(&mut status, 4, slots);
            assert!(ClkVfStatus::parse(&status).is_none());
        }
        idx::put_u16(&mut status, 4, 512);
        assert!(ClkVfStatus::parse(&status).is_some());
    }

    #[test]
    fn rejects_invalid_entry_types_values_and_order() {
        let mut status = fixture((877, 693_750), MIN_READ_BYTES);
        for slot in [0, 128, 131] {
            let start = entry_start(slot);
            status[start] ^= 1;
            assert!(ClkVfStatus::parse(&status).is_none(), "type at slot {slot}");
            status[start] ^= 1;
            for field in [0x0c, 0x10] {
                let saved = idx::u32(&status, start + field);
                idx::put_u32(&mut status, start + field, 0);
                assert!(
                    ClkVfStatus::parse(&status).is_none(),
                    "slot {slot}, field {field}"
                );
                idx::put_u32(&mut status, start + field, saved);
            }
        }
        // VOLT_DEVICE rounding can produce equal voltages (0x22783).
        for (field, bad) in [(0x0c, 404), (0x10, 450_000), (0x10, 449_999)] {
            let offset = entry_start(1) + field;
            let saved = idx::u32(&status, offset);
            idx::put_u32(&mut status, offset, bad);
            assert_eq!(ClkVfStatus::parse(&status).is_some(), bad == 450_000);
            idx::put_u32(&mut status, offset, saved);
        }
    }
}
