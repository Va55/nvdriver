#![allow(unused_unsafe)]
use std::{cell::Cell, mem::MaybeUninit};

use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{hbm_clock::*, registers::RegisterIo};

struct LockedGpuRegisters {
    counts: [Option<u32>; 3],
    sec: bool,
    ded: bool,
}

impl LockedGpuRegisters {
    fn pci_token(&self) -> u32 {
        1
    }
}

impl RegisterIo for LockedGpuRegisters {
    fn read32(&mut self, reg: u32) -> Result<u32, NvStatus> {
        let offset = reg.wrapping_sub(FBPA_ECC_BASE);
        let count = self.counts.get((offset / FBPA_ECC_STRIDE) as usize);
        Ok(match (offset % FBPA_ECC_STRIDE, count) {
            (FBPA_ECC_STATUS_OFF, Some(None)) => 0xbadf_2010,
            (FBPA_ECC_SEC_COUNT_OFF, Some(Some(count))) if self.sec => *count,
            (FBPA_ECC_DED_COUNT_OFF, Some(Some(count))) if self.ded => *count,
            _ => 0,
        })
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

const SEEDS_BRACKET_RAISE: bool = /* STARTUP_SEEDS */ false;

#[test]
fn only_comparable_ecc_counts_trigger_backoff() {
    use HbmBackoffReason::{EccDbe, EccSbe};
    for (sec, ded, reason) in [
        (true, false, EccSbe),
        (false, true, EccDbe),
        (true, true, EccDbe),
    ] {
        let mut regs = LockedGpuRegisters {
            counts: [None, Some(0), None],
            sec,
            ded,
        };
        let mut storage = MaybeUninit::uninit();
        let history = init_hbm_ecc(&mut storage);
        poll_and_publish_ecc(&mut regs, history, true);

        for (counts, rise) in [
            ([Some(9), Some(0), None], None),
            ([None, Some(1), Some(11)], Some((1, 1 << 2))),
            ([Some(12), Some(1), Some(11)], Some((3, 1))),
            ([Some(12), Some(1), Some(11)], None),
        ] {
            regs.counts = counts;
            report_hbm_ecc_backoff(&mut regs, history, 0x400, 78);
            let total: u64 = counts.into_iter().flatten().map(u64::from).sum();
            assert_eq!(TOTAL.get(), total * (u64::from(sec) + u64::from(ded)));
            assert_eq!(BACKOFF.take(), rise.map(|_| reason));
            let xid = rise.filter(|_| ded);
            assert_eq!(XID.replace((0, 0)), xid.unwrap_or((0, 0)));
        }
    }
}

#[test]
fn seeds_bracket_startup_without_masking_comparable_errors() {
    let mut regs = LockedGpuRegisters {
        counts: [None, Some(u32::from(!SEEDS_BRACKET_RAISE)), Some(0)],
        sec: false,
        ded: true,
    };
    let mut storage = MaybeUninit::uninit();
    let history = init_hbm_ecc(&mut storage);
    poll_and_publish_ecc(&mut regs, history, true);
    regs.counts = [Some(9), Some(1), Some(0)];
    if SEEDS_BRACKET_RAISE {
        poll_and_publish_ecc(&mut regs, history, true);
    }
    regs.counts[0] = Some(10);
    report_hbm_ecc_backoff(&mut regs, history, 0x400, 78);
    assert_eq!(XID.get(), (2, 1 | 1 << 2));
    assert_eq!(BACKOFF.get(), Some(HbmBackoffReason::EccDbe));
}

#[test]
fn startup_seeds_preserve_independent_single_bit_and_double_bit_rises() {
    use HbmBackoffReason::{EccDbe, EccSbe};
    for (sec, ded, reason) in [(true, false, EccSbe), (false, true, EccDbe)] {
        for (partition, before_raise, after_raise, first_poll) in
            [(0, None, 9, 9), (0, None, 9, 10), (2, Some(0), 1, 1)]
        {
            BACKOFF.set(None);
            XID.set((0, 0));
            TOTAL.set(u64::MAX);
            let mut regs = LockedGpuRegisters { counts: [Some(0); 3], sec, ded };
            let mut storage = MaybeUninit::uninit();
            let history = init_hbm_ecc(&mut storage);
            for count in [before_raise, Some(after_raise)] {
                regs.counts[partition] = count;
                poll_and_publish_ecc(&mut regs, history, true);
                assert_eq!(TOTAL.get(), u64::from(count.unwrap_or(0)));
                assert_eq!(BACKOFF.get(), None);
                assert_eq!(XID.get(), (0, 0));
            }

            regs.counts[partition] = Some(first_poll);
            report_hbm_ecc_backoff(&mut regs, history, 0x400, 78);
            let rose = before_raise.unwrap_or(after_raise) != first_poll;
            assert_eq!(BACKOFF.take(), rose.then_some(reason), "partition {partition}");
            assert_eq!(XID.get(), if ded && rose { (1, 1 << (2 * partition)) } else { (0, 0) });
        }
    }
}
