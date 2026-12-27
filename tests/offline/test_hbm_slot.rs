#![allow(dead_code)] // The real slot also holds PFIFO state, which this fixture leaves clear.
use core::sync::atomic::{AtomicU32, Ordering};
use nv_rs_core::gpu::hbm_clock::HbmBackoffReason;

struct Gpus { live: Option<u32> }
impl Gpus {
    fn facts(&self, gpu_id: u32) -> Option<()> {
        (self.live == Some(gpu_id)).then_some(())
    }
}
pub struct Node {
    gpus: Gpus,
}
fn valid(node: *mut Node) -> bool {
    !node.is_null()
}

/* SLOTS */

#[test]
fn a_zero_pci_key_owns_a_slot_and_reclaims_it_on_removal() {
    assert!(reserve_hbm_instability_slot(0));
    signal_hbm_instability(0, HbmBackoffReason::EccDbe);
    assert_eq!(hbm_instability_epoch(0), 1);
    assert_eq!(hbm_instability_epoch(1), 0);
    for id in 1..HBM_INSTABILITY_SLOTS as u32 {
        assert!(reserve_hbm_instability_slot(id));
    }
    assert!(!reserve_hbm_instability_slot(HBM_INSTABILITY_SLOTS as u32));
    let mut node = Node { gpus: Gpus { live: Some(0) } };
    // SAFETY: the fixture owns the node and all test operations use one thread.
    unsafe { nv_rs_rmapi_hbm_slot_reclaim(&mut node, 0) };
    assert_eq!(hbm_instability_epoch(0), 1);
    assert!(!reserve_hbm_instability_slot(HBM_INSTABILITY_SLOTS as u32));

    set_hbm_clock_unknown(0, true);
    // SAFETY: the fixture owns the node and all test operations use one thread.
    unsafe { nv_rs_rmapi_hbm_slot_reclaim(&mut node, 0) };
    assert!(hbm_clock_unknown(0));
    assert_eq!(hbm_instability_epoch(0), 1);

    node.gpus.live = None;
    // SAFETY: the fixture owns the node and all test operations use one thread.
    unsafe { nv_rs_rmapi_hbm_slot_reclaim(&mut node, 0) };
    assert!(hbm_clock_unknown(0));
    assert_eq!(hbm_instability_epoch(0), 0);
    assert!(!reserve_hbm_instability_slot(HBM_INSTABILITY_SLOTS as u32));

    set_hbm_clock_unknown(0, false);
    // SAFETY: the fixture owns the node and all test operations use one thread.
    unsafe { nv_rs_rmapi_hbm_slot_reclaim(&mut node, 0) };
    assert_eq!(hbm_instability_epoch(0), 0);
    assert!(reserve_hbm_instability_slot(HBM_INSTABILITY_SLOTS as u32));
    assert!(!reserve_hbm_instability_slot(0));
    for id in 1..=HBM_INSTABILITY_SLOTS as u32 {
        reset_hbm_instability_slot(id);
    }
}

#[test]
fn a_missing_pci_token_does_not_get_a_slot() {
    assert!(!reserve_hbm_instability_slot(u32::MAX));
}
