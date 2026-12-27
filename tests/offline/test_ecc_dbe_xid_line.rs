#![allow(unused_unsafe)]
use std::{cell::Cell, mem::MaybeUninit};

use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{hbm_clock::*, registers::RegisterIo};

struct LockedGpuRegisters {
    counts: [Option<u32>; 3],
    counter: u32,
}

impl LockedGpuRegisters {
    fn pci_token(&self) -> u32 {
        1
    }
}

impl RegisterIo for LockedGpuRegisters {
    fn read32(&mut self, reg: u32) -> Result<u32, NvStatus> {
        for (i, count) in self.counts.into_iter().enumerate() {
            let base = FBPA_ECC_BASE + i as u32 * FBPA_ECC_STRIDE;
            if reg == base + FBPA_ECC_STATUS_OFF && count.is_none() {
                return Ok(0xbadf_2010);
            }
            if reg == base + self.counter {
                return Ok(count.unwrap_or(0));
            }
        }
        Ok(0)
    }

    fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
        panic!("ECC sampling writes no register")
    }
}

thread_local! {
    static BACKOFF: Cell<Option<HbmBackoffReason>> = const { Cell::new(None) };
    static XID: Cell<(u64, u32)> = const { Cell::new((0, 0)) };
    static TOTAL: Cell<u64> = const { Cell::new(0) };
}

fn nv_rs_ecc_dbe_xid_log(_: u32, delta: u64, _: u64, _: u64, _: u32, places: u32) {
    XID.set((delta, places));
}

mod rmapi_node {
    use super::*;
    pub fn live_ecc_needs_expected_mask(_: u32) -> bool {
        false
    }
    pub fn ensure_live_ecc_expected_mask_for_pci(_: u32, _: u32) {}
    pub fn update_live_ecc(_: u32, ecc: &FbpaEccSnapshot) {
        TOTAL.set(ecc.total_sbe + ecc.total_dbe);
    }
    pub fn signal_hbm_instability(_: u32, reason: HbmBackoffReason) {
        BACKOFF.set(Some(reason));
    }
}

/* POLL */

const SEED_BEFORE_RAISE: bool = /* PRESEED */ false;

#[test]
fn only_comparable_ecc_counts_trigger_backoff() {
    for (counter, reason) in [
        (FBPA_ECC_SEC_COUNT_OFF, HbmBackoffReason::EccSbe),
        (FBPA_ECC_DED_COUNT_OFF, HbmBackoffReason::EccDbe),
    ] {
        let mut regs = LockedGpuRegisters {
            counts: [None, Some(0), None],
            counter,
        };
        let mut storage = MaybeUninit::uninit();
        let history = init_hbm_ecc(&mut storage);
        poll_and_publish_ecc(&mut regs, history);

        for (counts, rise) in [
            ([Some(9), Some(0), None], None),
            ([None, Some(1), Some(11)], Some((1, 1 << 2))),
            ([Some(12), Some(1), Some(11)], Some((3, 1))),
            ([Some(12), Some(1), Some(11)], None),
        ] {
            regs.counts = counts;
            report_hbm_ecc_backoff(&mut regs, history, 0x400, 78);
            let total = counts.into_iter().flatten().map(u64::from).sum();
            assert_eq!(TOTAL.get(), total);
            assert_eq!(BACKOFF.take(), rise.map(|_| reason));
            let xid = rise.filter(|_| reason == HbmBackoffReason::EccDbe);
            assert_eq!(XID.replace((0, 0)), xid.unwrap_or((0, 0)));
        }
    }
}

#[test]
fn the_first_dbe_from_a_raised_clock_is_not_part_of_the_seed() {
    let mut regs = LockedGpuRegisters {
        counts: [Some(0), Some(u32::from(!SEED_BEFORE_RAISE)), Some(0)],
        counter: FBPA_ECC_DED_COUNT_OFF,
    };
    let mut storage = MaybeUninit::uninit();
    let history = init_hbm_ecc(&mut storage);
    poll_and_publish_ecc(&mut regs, history);
    regs.counts[1] = Some(1);
    report_hbm_ecc_backoff(&mut regs, history, 0x400, 78);
    assert_eq!(XID.get(), (1, 1 << 2));
    assert_eq!(BACKOFF.get(), Some(HbmBackoffReason::EccDbe));
}
