use super::*;
use crate::gpu::kchan::{Rpc, SPLIT_VAS_SIZE, SPLIT_VAS_START, VA_LIMIT_V2};
use crate::gpu::uvm_push::{self, GpfifoSync, Push};

#[test]
fn the_layout_fits_and_keeps_its_parts_apart() {
    let g = SPEC.geometry;
    assert!(g.fits_va_space(VA_LIMIT_V2, SPLIT_VAS_START, SPLIT_VAS_SIZE));
    // pushbuffer slots end where the ring begins; the ring ends where USERD's page begins
    assert_eq!(GPFIFO_ENTRIES * PUSH_SLOT_BYTES, GPFIFO_OFFSET);
    assert_eq!(GPFIFO_OFFSET + GPFIFO_ENTRIES * 8, USERD_PAGE * 0x1000);
    assert_eq!(SEMAPHORE_OFFSET, (USERD_PAGE + 1) * 0x1000);
    assert_eq!(g.channel_size, SEMAPHORE_OFFSET + 0x1000);
    assert_eq!(g.zero_word, Some(SEMAPHORE_OFFSET));
    const { assert!(SPEC.uvm_owned) };
    assert_eq!(
        SPEC.extra.map(|e| e.class),
        Some(crate::gpu::kchan::CLASS_UVM_SW)
    );
}

#[test]
fn spec_d2h_has_disjoint_handles_and_shared_geometry() {
    let d = SPEC_D2H.handles;
    let p = SPEC.handles;
    let d_extra = SPEC_D2H.extra.unwrap();
    let p_extra = SPEC.extra.unwrap();

    assert_eq!(d.client, kernel_client::UVM_D2H);
    assert!(kernel_client::contains(d.client));
    assert_eq!(SPEC_D2H.request_flags, 0);
    const { assert!(SPEC_D2H.uvm_owned) };
    assert_eq!((d_extra.handle, d_extra.class), (0xbaba_0077, CLASS_UVM_SW));
    assert_eq!(SPEC_D2H.geometry, SPEC.geometry);
    assert!(SPEC_D2H.geometry.fits());
    assert!(SPEC_D2H
        .geometry
        .fits_va_space(VA_LIMIT_V2, SPLIT_VAS_START, SPLIT_VAS_SIZE));
    assert!(Rpc::order(&SPEC_D2H).eq(Rpc::ALL));

    let d2h = [
        d.client,
        d.device,
        d.subdevice,
        d.group,
        d.vaspace,
        d.channel,
        d.copy,
        d.error_notifier,
        d.userd,
        d_extra.handle,
    ];
    // Snapshot of existing kernel client and object handles on origin/master (not auto-generated).
    let other = [
        // Reserved kernel clients on origin/master
        kernel_client::FIRST,
        kernel_client::GOLDEN,
        kernel_client::SCRUB,
        kernel_client::UVM,
        kernel_client::GR_SCRUBBER,
        kernel_client::KERNEL_SPILL,
        kernel_client::STOP,
        // Golden context / GR scrubber (ga10x_objects)
        0xcaf0_0000u32,
        0xcaf0_0001u32,
        0xcaf0_0002u32,
        0xbaba_0042u32,
        0xbaba_0045u32,
        0xbaba_0046u32,
        0xdada_0042u32,
        0xdada_0045u32,
        0xdada_0046u32,
        // Scrubber spec (kchan_tests) and kernel scrubber (ga10x_scrub)
        0xcaf0_0010u32,
        0xcaf0_0011u32,
        0xcaf0_0012u32,
        0xbaba_0052u32,
        0xbaba_0053u32,
        0xbaba_0054u32,
        0xbaba_0055u32,
        0xbaba_0056u32,
        0xcaf0_0100u32,
        0xcaf0_0101u32,
        0xcaf0_0102u32,
        0xbaba_0142u32,
        0xbaba_0145u32,
        0xbaba_0146u32,
        // ga10x_kchan unit test handles
        0xbaba_005du32,
        0xbaba_005eu32,
        0xbaba_005fu32,
        0xbaba_0060u32,
        0xbaba_0061u32,
        // Primary UVM kernel channel (SPEC)
        p.client,
        p.device,
        p.subdevice,
        p.group,
        p.vaspace,
        p.channel,
        p.copy,
        p.error_notifier,
        p.userd,
        p_extra.handle,
        // R620 fault buffer dummy handle (r620_service)
        crate::uvm::r620_service::FAULT_BUFFER_CLIENT,
        crate::uvm::r620_service::FAULT_BUFFER_OBJECT,
    ];
    for (i, x) in d2h.iter().enumerate() {
        assert!(!other.contains(x), "{x:#x} collides with existing handle");
        assert!(!d2h[i + 1..].contains(x), "{x:#x} appears twice");
    }
    assert!(d2h[1..4].iter().all(|&x| x & !0xf == 0xcaf0_0030));
    assert!(d2h[4..].iter().all(|&x| x & !0xf == 0xbaba_0070));
    // Matches primary SPEC's per-role low nibbles shifted by +0x10.
    for (dh, ph) in [
        (d.device, p.device),
        (d.subdevice, p.subdevice),
        (d.group, p.group),
        (d.vaspace, p.vaspace),
        (d.channel, p.channel),
        (d.copy, p.copy),
        (d.error_notifier, p.error_notifier),
        (d.userd, p.userd),
        (d_extra.handle, p_extra.handle),
    ] {
        assert_eq!(dh - ph, 0x10, "{dh:#x} vs {ph:#x}");
    }
}

#[test]
fn slots_follow_the_ring_and_wrap() {
    let s = slot(0).unwrap();
    assert_eq!(
        (s.pb_offset, s.pb_va, s.entry_offset, s.new_put),
        (0, PB_VA, GPFIFO_OFFSET, 1)
    );
    let last = slot(GPFIFO_ENTRIES - 1).unwrap();
    assert_eq!(last.new_put, 0);
    assert_eq!(last.pb_offset + PUSH_SLOT_BYTES, GPFIFO_OFFSET);
    assert_eq!(last.entry_offset + 8, USERD_PAGE * 0x1000);
    assert_eq!(slot(GPFIFO_ENTRIES), None);
    // every slot's GPFIFO entry is encodable (VA below 2^40, length a multiple of 4)
    for put in [0, 1, GPFIFO_ENTRIES - 1] {
        let s = slot(put).unwrap();
        assert!(uvm_push::gpfifo_entry(s.pb_va, PUSH_SLOT_BYTES, GpfifoSync::Proceed).is_some());
    }
}

#[test]
fn a_push_keeps_room_for_its_end() {
    let mut buf = [0u32; PUSH_DWORDS as usize];
    let mut p = Push::new(&mut buf[..], PUSH_DWORDS - END_DWORDS, 0xc7b5);
    while p.replay_faults(uvm_push::Replay::Start).is_ok() {}
    p.set_limit(PUSH_DWORDS);
    let before = p.dwords();
    p.end_semaphore_release(SEMAPHORE_VA, 1).unwrap();
    assert_eq!(p.dwords() - before, END_DWORDS);
    assert!(p.dwords() <= PUSH_DWORDS);
}

#[test]
fn completion_is_by_tracking_value() {
    assert!(is_completed(5, 5));
    assert!(is_completed(6, 5));
    assert!(!is_completed(4, 5));
    // the semaphore's low word wraps; the tracking value does not
    let c = uvm_push::tracking_completed(0xffff_fffe, 1).unwrap();
    assert!(is_completed(c, 0x1_0000_0001));
}
