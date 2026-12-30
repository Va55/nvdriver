extern crate std;

use super::*;
use crate::gpu::hwmon_telemetry::{self as ht, HwmonSample, RusdFreshness};
use crate::le;
use crate::rmapi::rusd;
use std::vec;
use std::vec::Vec;

const GPU: u32 = 0x0100;
const OTHER: u32 = 0x0200;

/// GSP-RM stand-in: records every SET_DATA_POLL and answers `reply`.
struct Gsp {
    sent: Vec<(u32, PollRequest)>,
    reply: NvStatus,
}

impl Gsp {
    fn new() -> Self {
        Self {
            sent: Vec::new(),
            reply: status::OK,
        }
    }
    fn send(&mut self) -> impl FnMut(u32, PollRequest) -> NvStatus + '_ {
        |gpu, req| {
            self.sent.push((gpu, req));
            self.reply
        }
    }
}

fn req(mask: u64, interval_ms: u32) -> PollRequest {
    PollRequest { mask, interval_ms }
}

fn table() -> Table {
    let mut t = Table::new();
    t.add_buffer(GPU, 0x1000, false, false).unwrap();
    t
}

#[test]
fn parameter_blocks_match_the_615_headers() {
    let p = init_params(true, 0x1_2345_6000);
    assert_eq!(p[0], 1);
    assert_eq!(&p[1..8], &[0; 7]);
    assert_eq!(
        u64::from_le_bytes(p[8..16].try_into().unwrap()),
        0x1_2345_6000
    );
    assert_eq!(init_params(false, 0), [0; 16]);
    let p = set_data_poll_params(req(0x8000_0000_0000_0003, 250));
    assert_eq!(
        u64::from_le_bytes(p[0..8].try_into().unwrap()),
        0x8000_0000_0000_0003
    );
    assert_eq!(u32::from_le_bytes(p[8..12].try_into().unwrap()), 250);
    assert_eq!(&p[12..16], &[0; 4]);
    assert_eq!(shared_data_pages(), 1);
}

#[test]
fn control_sizes_and_flags_follow_the_615_tables() {
    use crate::rmapi::abi::Abi;
    use crate::rmapi::server::control_info_in;
    // (command, size, ROUTE_TO_PHYSICAL): the two internal controls go to GSP-RM, the kernel-side RM answers the rest
    for (cmd, size, physical) in [
        (
            cmd_init_user_shared_data(),
            INTERNAL_PARAMS_BYTES as u32,
            true,
        ),
        (cmd_set_data_poll(), INTERNAL_PARAMS_BYTES as u32, true),
        (CMD_REQUEST_DATA_POLL, 8, false),
        (CMD_REQUEST_POLL_INTERVAL, 4, false),
        (cmd_get_supported_features(), 4, false),
    ] {
        let m = control_info_in(Abi::Gmc, cmd).unwrap_or_else(|| panic!("{cmd:#010x}"));
        assert_eq!(m.param_size, size, "{cmd:#010x}");
        assert_eq!(m.flags & 0x40 != 0, physical, "{cmd:#010x}");
    }
    // 580 numbers the feature query differently and has no interval control
    assert!(control_info_in(Abi::R580, CMD_REQUEST_POLL_INTERVAL).is_none());
    assert_eq!(
        control_info_in(Abi::R580, 0x2080_81ea).map(|m| m.param_size),
        Some(4)
    );
}

#[test]
fn the_default_interval_follows_the_tesla_branding() {
    let mut t: Table = Table::new();
    t.add_buffer(GPU, 1, false, false).unwrap();
    t.add_buffer(OTHER, 2, true, false).unwrap();
    let mut gsp = Gsp::new();
    assert_eq!(t.link(GPU, gsp.send()), status::OK);
    assert_eq!(t.link(OTHER, gsp.send()), status::OK);
    assert_eq!(gsp.sent, [(GPU, req(0, 500)), (OTHER, req(0, 100))]);
    assert_eq!(
        t.add_buffer(GPU, 3, false, false),
        Err(status::INVALID_STATE)
    );
    assert!(t.is_buffer(GPU, 1) && !t.is_buffer(GPU, 2) && !t.is_buffer(OTHER, 1));
}

#[test]
fn an_object_without_a_buffer_is_not_supported() {
    let mut t: Table = Table::new();
    assert_eq!(t.add_object(GPU, 1, 2), status::NOT_SUPPORTED);
}

#[test]
fn allocation_masks_are_united_per_gpu() {
    let mut t = table();
    t.add_buffer(OTHER, 0x2000, false, false).unwrap();
    let mut gsp = Gsp::new();
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    // an empty mask sends nothing
    assert_eq!(t.alloc_poll(1, 0x10, 0, gsp.send()), status::OK);
    assert!(gsp.sent.is_empty());
    assert_eq!(t.add_object(GPU, 1, 0x11), status::OK);
    assert_eq!(t.alloc_poll(1, 0x11, 0x5, gsp.send()), status::OK);
    assert_eq!(t.add_object(GPU, 2, 0x10), status::OK);
    assert_eq!(t.alloc_poll(2, 0x10, 0x6, gsp.send()), status::OK);
    // the same union again: nothing to send
    assert_eq!(t.add_object(GPU, 2, 0x11), status::OK);
    assert_eq!(t.alloc_poll(2, 0x11, 0x1, gsp.send()), status::OK);
    // another GPU's object does not count here
    assert_eq!(t.add_object(OTHER, 3, 0x10), status::OK);
    assert_eq!(t.alloc_poll(3, 0x10, 0x100, gsp.send()), status::OK);
    assert_eq!(
        gsp.sent,
        [
            (GPU, req(0x5, 500)),
            (GPU, req(0x7, 500)),
            (OTHER, req(0x100, 500))
        ]
    );
    assert_eq!(t.buffer(GPU).unwrap().last_mask, 0x7);
    assert_eq!(t.object_gpu(3, 0x10), Some(OTHER));
}

/// A status GSP-RM returned (`NV_ERR_INVALID_ARGUMENT`): a rejection, unlike the transport's [`UNCONFIRMED`].
const REFUSED: NvStatus = status::INVALID_ARGUMENT;

#[test]
fn a_refused_allocation_poll_drops_the_object_without_an_update() {
    let mut t = table();
    let mut gsp = Gsp::new();
    gsp.reply = REFUSED;
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    assert_eq!(t.alloc_poll(1, 0x10, 0x3, gsp.send()), REFUSED);
    assert_eq!(t.object_gpu(1, 0x10), None);
    assert_eq!(t.buffer(GPU).unwrap().last_mask, 0);
    // the destructor of the failed object finds nothing to update
    t.remove_object(1, 0x10);
    assert!(!t.needs_reconcile());
}

#[test]
fn request_data_poll_restores_the_mask_on_failure() {
    let mut t = table();
    let mut gsp = Gsp::new();
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    assert_eq!(t.request_data_poll(1, 0x10, 0x3, gsp.send()), status::OK);
    // unchanged mask: nothing
    assert_eq!(t.request_data_poll(1, 0x10, 0x3, gsp.send()), status::OK);
    gsp.reply = REFUSED;
    assert_eq!(t.request_data_poll(1, 0x10, 0xf, gsp.send()), REFUSED);
    gsp.reply = status::OK;
    // the failed 0xf is not the object's mask: asking for 0x3 again sends nothing
    assert_eq!(t.request_data_poll(1, 0x10, 0x3, gsp.send()), status::OK);
    assert_eq!(gsp.sent, [(GPU, req(0x3, 500)), (GPU, req(0xf, 500))]);
    assert_eq!(t.buffer(GPU).unwrap().last_mask, 0x3);
    assert_eq!(
        t.request_data_poll(9, 9, 1, gsp.send()),
        status::INVALID_STATE
    );
}

#[test]
fn freed_objects_drop_out_of_the_union_once_reconciled() {
    let mut t = table();
    let mut gsp = Gsp::new();
    for (h, m) in [(0x10, 0x1), (0x11, 0x2)] {
        assert_eq!(t.add_object(GPU, 1, h), status::OK);
        assert_eq!(t.alloc_poll(1, h, m, gsp.send()), status::OK);
    }
    assert!(!t.needs_reconcile());
    t.remove_object(1, 0x11);
    assert!(t.needs_reconcile());
    t.reconcile(gsp.send());
    assert!(!t.needs_reconcile());
    t.remove_object(1, 0x10);
    t.reconcile(gsp.send());
    assert_eq!(
        gsp.sent,
        [
            (GPU, req(0x1, 500)),
            (GPU, req(0x3, 500)),
            (GPU, req(0x1, 500)),
            (GPU, req(0x0, 500))
        ]
    );
    // a failed reconcile update leaves the state at what GSP-RM accepted and stays pending; the next one that
    // goes through brings GSP-RM to the union (retry exhaustion: a_failed_reconcile_stays_pending_for_a_few_tries)
    assert_eq!(t.add_object(GPU, 1, 0x12), status::OK);
    assert_eq!(t.alloc_poll(1, 0x12, 0x4, gsp.send()), status::OK);
    gsp.reply = NvStatus(0x65);
    t.remove_object(1, 0x12);
    t.reconcile(gsp.send());
    assert_eq!(t.buffer(GPU).unwrap().last_mask, 0x4);
    assert!(t.needs_reconcile());
    gsp.reply = status::OK;
    t.reconcile(gsp.send());
    assert_eq!(t.buffer(GPU).unwrap().last_mask, 0x0);
    assert!(!t.needs_reconcile());
}

#[test]
fn poll_interval_requests_follow_the_stock_cases() {
    let mut t = table();
    let mut gsp = Gsp::new();
    for h in [0x10, 0x11] {
        assert_eq!(t.add_object(GPU, 1, h), status::OK);
    }
    assert_eq!(t.alloc_poll(1, 0x10, 0x1, gsp.send()), status::OK);
    // below the minimum (and not 0) is refused
    assert_eq!(
        t.request_poll_interval(1, 0x10, 99, gsp.send()),
        status::INVALID_ARGUMENT
    );
    // shorter than the global interval: sent with the last mask at once
    assert_eq!(
        t.request_poll_interval(1, 0x10, 200, gsp.send()),
        status::OK
    );
    // the other object asks for 300: the global 200 is shorter and not its own, nothing to send
    assert_eq!(
        t.request_poll_interval(1, 0x11, 300, gsp.send()),
        status::OK
    );
    // already polling at 200
    assert_eq!(
        t.request_poll_interval(1, 0x11, 200, gsp.send()),
        status::OK
    );
    // longer than the default counts as the default
    assert_eq!(
        t.request_poll_interval(1, 0x11, 5000, gsp.send()),
        status::OK
    );
    // the holder of the global interval relaxes it: the minimum over all objects again (both at default now)
    assert_eq!(t.request_poll_interval(1, 0x10, 0, gsp.send()), status::OK);
    assert_eq!(
        gsp.sent,
        [
            (GPU, req(0x1, 500)),
            (GPU, req(0x1, 200)),
            (GPU, req(0x1, 500))
        ]
    );
    // a refused shorter interval leaves the object's interval as it was
    gsp.reply = REFUSED;
    assert_eq!(t.request_poll_interval(1, 0x10, 150, gsp.send()), REFUSED);
    gsp.reply = status::OK;
    assert_eq!(
        t.request_poll_interval(1, 0x11, 150, gsp.send()),
        status::OK
    );
    t.remove_object(1, 0x11);
    t.reconcile(gsp.send());
    // 0x10 stayed at the default, so the global interval returns to it
    assert_eq!(gsp.sent.last(), Some(&(GPU, req(0x1, 500))));
}

#[test]
fn a_restarted_gsp_rm_is_linked_and_then_asked_for_the_union() {
    let mut t = table();
    let mut gsp = Gsp::new();
    // first boot: the init request only
    assert_eq!(t.link(GPU, gsp.send()), status::OK);
    assert_eq!(gsp.sent, [(GPU, req(0, 500))]);
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    assert_eq!(t.alloc_poll(1, 0x10, 0x9, gsp.send()), status::OK);
    assert_eq!(
        t.request_poll_interval(1, 0x10, 100, gsp.send()),
        status::OK
    );
    // a freed object whose update could not be sent (GSP-RM down) ...
    assert_eq!(t.add_object(GPU, 1, 0x11), status::OK);
    assert_eq!(t.alloc_poll(1, 0x11, 0x30, gsp.send()), status::OK);
    t.remove_object(1, 0x11);
    gsp.reply = NvStatus(0x40);
    t.reconcile(gsp.send());
    gsp.reply = status::OK;
    gsp.sent.clear();
    // ... is not polled again by the next GSP-RM: init, then the live objects' union
    assert_eq!(t.link(GPU, gsp.send()), status::OK);
    assert_eq!(gsp.sent, [(GPU, req(0, 500)), (GPU, req(0x9, 100))]);
    // a failed init request is ignored as in the stock init path
    gsp.sent.clear();
    gsp.reply = NvStatus(0x40);
    assert_eq!(t.link(GPU, gsp.send()), NvStatus(0x40));
    assert_eq!(t.buffer(GPU).unwrap().last_mask, 0);
    // the refused union of the live objects stays pending: the next reconcile restores their polling
    assert!(t.needs_reconcile());
    gsp.reply = status::OK;
    gsp.sent.clear();
    t.reconcile(gsp.send());
    assert_eq!(gsp.sent, [(GPU, req(0x9, 100))]);
    assert!(!t.needs_reconcile());
    let b = t.take_buffer(GPU).unwrap();
    assert_eq!(b.pages, 0x1000);
    assert_eq!(t.buffer(GPU), None);
    assert_eq!(t.link(GPU, gsp.send()), status::NOT_SUPPORTED);
}

#[test]
fn a_retired_buffer_stays_out_of_every_release_path() {
    let mut t: Table = Table::new();
    t.add_buffer(GPU, 0x1000, false, false).unwrap();
    let b = t.take_buffer(GPU).unwrap();
    // taken: no longer the GPU's buffer, so the last object mapping it may release it (GSP-RM stopped)
    assert!(!t.is_buffer(GPU, b.pages));
    // GSP-RM may still write it: retired, still seen as the buffer, while the GPU has none
    assert!(t.retire(GPU, b.pages));
    assert!(t.is_buffer(GPU, b.pages));
    assert!(!t.is_buffer(OTHER, b.pages));
    assert_eq!(t.buffer(GPU), None);
    // a new buffer of the same GPU is a separate one
    t.add_buffer(GPU, 0x2000, false, false).unwrap();
    assert!(t.is_buffer(GPU, 0x2000) && t.is_buffer(GPU, b.pages));
}

#[test]
fn a_buffer_retired_while_gsp_runs_is_never_unprotected() {
    let mut t: Table = Table::new();
    t.add_buffer(GPU, 0x1000, false, false).unwrap();
    assert!(t.retire_buffer(GPU));
    assert_eq!(t.buffer(GPU), None);
    assert!(t.is_buffer(GPU, 0x1000));
    // nothing left to retire (the host allocator never runs out, so the no-room path is not reached here)
    assert!(!t.retire_buffer(GPU));
    assert!(t.is_buffer(GPU, 0x1000));
}

#[test]
fn an_unconfirmed_poll_request_is_sent_again_even_when_it_matches() {
    let mut t: Table = Table::new();
    t.add_buffer(GPU, 0x1000, false, false).unwrap();
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    let mut sent = std::vec::Vec::new();
    assert_eq!(
        t.request_data_poll(1, 0x10, 0x4, |_, r| {
            sent.push(r.mask);
            status::OK
        }),
        status::OK
    );
    // 0x8 may have reached GSP-RM without its answer: not a rejection, the object keeps 0x4, the state is unknown
    assert_eq!(
        t.request_data_poll(1, 0x10, 0x8, |_, r| {
            sent.push(r.mask);
            UNCONFIRMED
        }),
        UNCONFIRMED
    );
    // 0x4 again matches the object and last_mask, but GSP-RM may poll 0x8: it is sent
    assert_eq!(
        t.request_data_poll(1, 0x10, 0x4, |_, r| {
            sent.push(r.mask);
            status::OK
        }),
        status::OK
    );
    assert_eq!(sent, [0x4, 0x8, 0x4]);
    // confirmed: an equal request is answered without sending
    assert_eq!(
        t.request_data_poll(1, 0x10, 0x4, |_, _| panic!("sent")),
        status::OK
    );
}

#[test]
fn an_unconfirmed_allocation_leaves_a_pending_update() {
    let mut t: Table = Table::new();
    t.add_buffer(GPU, 0x1000, false, false).unwrap();
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    assert_eq!(t.alloc_poll(1, 0x10, 0x4, |_, _| UNCONFIRMED), UNCONFIRMED);
    // the object is gone, but GSP-RM may poll 0x4: the GPU has an update pending without anyone's help
    assert_eq!(t.object_gpu(1, 0x10), None);
    assert!(t.needs_reconcile());
    let mut sent = std::vec::Vec::new();
    t.reconcile(|_, r| {
        sent.push(r.mask);
        status::OK
    });
    assert_eq!(sent, [0]);
    assert!(!t.needs_reconcile());
}

#[test]
fn a_failed_reconcile_stays_pending_for_a_few_tries() {
    let mut t: Table = Table::new();
    t.add_buffer(GPU, 0x1000, false, false).unwrap();
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    assert_eq!(t.alloc_poll(1, 0x10, 0x4, |_, _| status::OK), status::OK);
    t.remove_object(1, 0x10);
    let mut tries = 0u8;
    while t.needs_reconcile() {
        t.reconcile(|_, _| {
            tries += 1;
            status::INVALID_STATE
        });
        assert!(tries <= RECONCILE_RETRIES);
    }
    assert_eq!(tries, RECONCILE_RETRIES);
    // GSP-RM still polls 0x4: the next request sends the union again
    assert_eq!(t.add_object(GPU, 2, 0x20), status::OK);
    let mut sent = std::vec::Vec::new();
    assert_eq!(
        t.request_data_poll(2, 0x20, 0x8, |_, r| {
            sent.push(r.mask);
            status::OK
        }),
        status::OK
    );
    assert_eq!(sent, [0x8]);
}

#[test]
fn a_dup_is_another_reference_to_the_same_object() {
    let mut t: Table = Table::new();
    let mut gsp = Gsp::new();
    t.add_buffer(GPU, 0x1000, false, false).unwrap();
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    assert_eq!(t.add_alias(1, 0x10, 2, 0x20), status::OK);
    // the copy's controls act on the original's state
    assert_eq!(t.object_gpu(2, 0x20), Some(GPU));
    assert_eq!(t.request_data_poll(2, 0x20, 0x4, gsp.send()), status::OK);
    // the original goes: the copy carries the object on, nothing to reconcile
    t.remove_object(1, 0x10);
    assert_eq!(t.object_gpu(1, 0x10), None);
    assert_eq!(t.object_gpu(2, 0x20), Some(GPU));
    assert!(!t.needs_reconcile());
    // the last reference goes: the object leaves
    t.remove_object(2, 0x20);
    assert_eq!(t.object_gpu(2, 0x20), None);
    assert!(t.needs_reconcile());
    // a source that is no RUSD object needs no alias
    assert_eq!(t.add_alias(3, 0x30, 4, 0x40), status::OK);
    assert_eq!(t.object_gpu(4, 0x40), None);
}

/// A shadow buffer in host memory: offset 0 the 620 shadow, offset 0x1000 what GSP-RM 580 writes.
struct Pages(Vec<u64>);

impl Pages {
    fn new() -> Self {
        Self(vec![0; (SHADOW_PAGES as usize) * 0x1000 / 8])
    }
    fn gsp(&mut self, offset: usize, value: u64) {
        self.0[(0x1000 + offset) / 8] = value;
    }
    fn shadow(&self, offset: usize) -> u64 {
        self.0[offset / 8]
    }
}

impl ShadowIo for Pages {
    fn load(&self, offset: usize) -> u64 {
        self.0[offset / 8]
    }
    fn store(&mut self, offset: usize, value: u64) {
        self.0[offset / 8] = value;
    }
}

#[test]
fn shadow_blocks_follow_the_580_and_620_headers() {
    // ends of the last 580 block and the last copied 620 block, inside each release's `sizeof(NV00DE_SHARED_DATA)`
    let last = SHADOW_BLOCKS[SHADOW_BLOCKS.len() - 1];
    assert_eq!(last.0 + last.2, SHARED_DATA_BYTES_580);
    assert!(last.1 + last.2 <= SHARED_DATA_BYTES_620);
    assert_eq!(SHARED_DATA_BYTES_620 as u64, 0xc70); // the length stock 620.73.04 nvidia-smi maps
    const { assert!(SHARED_DATA_BYTES_580 <= 0x1000 && SHARED_DATA_BYTES_620 <= 0x1000) };
    for w in SHADOW_BLOCKS.windows(2) {
        // ascending and disjoint in both layouts, 8-byte aligned
        assert!(w[0].0 + w[0].2 <= w[1].0 && w[0].1 + w[0].2 <= w[1].1);
    }
    for (s, d, n) in SHADOW_BLOCKS {
        assert_eq!((s % 8, d % 8, n % 8), (0, 0, 0));
    }
    // the fields nvidia-smi's power.draw, power.draw.instant and temperature.gpu read (620.73.04 offsets)
    let dst = |src: usize| SHADOW_BLOCKS.iter().find(|b| b.0 == src).map(|b| b.1);
    assert_eq!(dst(2280), Some(2296)); // powerLimitGpu
    assert_eq!(dst(2296), Some(2312)); // temperatures[RUSD_TEMPERATURE_TYPE_GPU]
    assert_eq!(dst(2424), Some(2472)); // avgPowerUsage
    assert_eq!(dst(2448), Some(2496)); // instPowerUsage
    assert_eq!(dst(2472), Some(2520)); // powerPolicyStatus
                                       // clkPublicDomainInfos changed type: not a word-for-word block, it sits between grInfo (56, 16 bytes) and
                                       // clkThrottleInfo in both layouts
    assert!(SHADOW_BLOCKS
        .iter()
        .all(|b| b.0 != CLK_PUBLIC_DOMAIN_INFOS_580 && b.1 != CLK_PUBLIC_DOMAIN_INFOS_620));
    assert_eq!(
        (CLK_PUBLIC_DOMAIN_INFOS_580, CLK_PUBLIC_DOMAIN_INFOS_620),
        (56 + 16, 56 + 16)
    );
    assert_eq!(
        dst(CLK_PUBLIC_DOMAIN_INFOS_580 + CLK_PUBLIC_DOMAIN_INFOS_BYTES_580),
        Some(112)
    );
    assert_eq!(
        CLK_PUBLIC_DOMAIN_INFOS_620 + CLK_PUBLIC_DOMAIN_INFOS_BYTES_620,
        112
    );
    assert_eq!(
        8 + 4 * CLK_PUBLIC_DOMAINS,
        CLK_PUBLIC_DOMAIN_INFOS_BYTES_580
    );
    assert_eq!(
        8 + 8 * CLK_PUBLIC_DOMAINS,
        CLK_PUBLIC_DOMAIN_INFOS_BYTES_620
    );
    assert_eq!((buffer_pages(true), object_bytes(true)), (2, 3184));
}

#[test]
fn refresh_shadow_translates_published_blocks_only() {
    let mut p = Pages::new();
    let seq = SEQ_START + 2;
    // avgPowerUsage, instPowerUsage, temperatures[GPU]: valid sequence numbers and sentinel data
    p.gsp(2424, seq);
    p.gsp(2432, 0x1111_2222_3333_4444);
    p.gsp(2440, 0x5555);
    p.gsp(2448, seq + 2);
    p.gsp(2456, 0x0001_d4c0_0002_bf20);
    p.gsp(2296, 1234); // a plain (pre-seq) timestamp is valid too
    p.gsp(2304, 0x2e00);
    // a write in progress (odd) is not published
    p.gsp(2472, seq + 1);
    p.gsp(2480, 0x99);
    assert_eq!(refresh_shadow(&mut p), 3);
    assert_eq!(
        (p.shadow(2472), p.shadow(2480), p.shadow(2488)),
        (seq, 0x1111_2222_3333_4444, 0x5555)
    );
    assert_eq!(
        (p.shadow(2496), p.shadow(2504)),
        (seq + 2, 0x0001_d4c0_0002_bf20)
    );
    assert_eq!((p.shadow(2312), p.shadow(2320)), (1234, 0x2e00));
    assert_eq!((p.shadow(2520), p.shadow(2528)), (0, 0)); // powerPolicyStatus stays invalid
    assert_eq!((p.shadow(72), p.shadow(80)), (0, 0)); // clkPublicDomainInfos: GSP-RM wrote none
                                                      // nothing new: nothing copied; a new sequence number is copied again
    assert_eq!(refresh_shadow(&mut p), 0);
    p.gsp(2472, seq + 2);
    p.gsp(2480, 0x42);
    assert_eq!(refresh_shadow(&mut p), 1);
    assert_eq!((p.shadow(2520), p.shadow(2528)), (seq + 2, 0x42));
    // the 620-only blocks (memBankRemap at 2440, procUtil at 2656) are never written
    assert!((2440..2472).step_by(8).all(|o| p.shadow(o) == 0));
    assert!((2656..3184).step_by(8).all(|o| p.shadow(o) == 0));
}

/// GSP-RM rewrites a block while it is copied: the shadow is not published with the torn copy.
struct Racing {
    pages: Pages,
    /// GSP page offset whose timestamp advances on every load of `trigger`.
    seq_at: usize,
    trigger: usize,
}

impl ShadowIo for Racing {
    fn load(&self, offset: usize) -> u64 {
        self.pages.load(offset)
    }
    fn store(&mut self, offset: usize, value: u64) {
        self.pages.store(offset, value);
        if offset == self.trigger {
            let at = 0x1000 + self.seq_at;
            self.pages.0[at / 8] += 2;
        }
    }
}

#[test]
fn refresh_shadow_does_not_publish_a_torn_copy() {
    let mut r = Racing {
        pages: Pages::new(),
        seq_at: 2448,
        trigger: 2504, // the shadow's instPowerUsage data word: every copy races a GSP-RM update
    };
    r.pages.gsp(2448, SEQ_START);
    r.pages.gsp(2456, 7);
    assert_eq!(refresh_shadow(&mut r), 0);
    assert_eq!(r.pages.shadow(2496), TIMESTAMP_WRITE_IN_PROGRESS);
    assert!(!seq_valid(TIMESTAMP_WRITE_IN_PROGRESS));
    // once GSP-RM leaves it alone, the next call publishes it
    r.trigger = usize::MAX;
    assert_eq!(refresh_shadow(&mut r), 1);
    assert_eq!(r.pages.shadow(2496), r.pages.load(0x1000 + 2448));
}

/// What `libnvidia-ml.so.620.85.02` reports as a clock's current MHz from a 620 RUSD buffer (`0xf8130`): it reads the
/// `0x28` bytes of `clkPublicDomainInfos` at `0x48` (`0xf81c3`-`0xf81d7`), picks `actualClkKHz` of GRAPHICS (domain
/// bit 1), SM (2), MEMORY (4) or VIDEO (8) (`0xf81e7`-`0xf8353`) and answers it divided by 1000, or `None` (its
/// caller then asks `CLK_GET_INFO_V2`) for an unpublished section or `0xffffffff` (`0xf8210`, `0xf8360`).
fn nvml_620_rusd_clock_mhz(p: &Pages, domain: u32) -> Option<u32> {
    if !seq_valid(p.shadow(0x48)) {
        return None;
    }
    let field = match domain {
        1 => 0x0c,
        2 => 0x24,
        4 => 0x14,
        8 => 0x1c,
        _ => return None,
    };
    let word = p.shadow(0x48 + field / 8 * 8);
    let khz = (word >> (8 * (field % 8))) as u32;
    (khz != u32::MAX).then_some(khz / 1000)
}

/// GSP-RM 580 publishes `clkPublicDomainInfos` with targets only (an RTX 3090 at P8: 210 MHz graphics and SM,
/// 405 MHz memory, 555 MHz video); the shadow serves them in the 620 type, actual = target, so 620 userspace reads
/// 210 MHz where `CLK_GET_INFO_V2`'s measured GPCCLK reads 0 (stock divergence SD-286).
#[test]
fn refresh_shadow_widens_clk_public_domain_infos() {
    let mut p = Pages::new();
    let seq = SEQ_START + 2;
    // 580: info[GRAPHICS], info[MEMORY] at +8, info[VIDEO], info[SM] at +16
    p.gsp(72, seq);
    p.gsp(80, 210 | (405 << 32));
    p.gsp(88, 555 | (210 << 32));
    // the 580 block's neighbour, clkThrottleInfo at 96, is a word-for-word block of its own
    assert_eq!(refresh_shadow(&mut p), 1);
    assert_eq!(p.shadow(72), seq);
    assert_eq!(
        [p.shadow(80), p.shadow(88), p.shadow(96), p.shadow(104)],
        [
            210 | (210_000 << 32),
            405 | (405_000 << 32),
            555 | (555_000 << 32),
            210 | (210_000 << 32)
        ]
    );
    // clkThrottleInfo (620 at 112) untouched
    assert_eq!(p.shadow(112), 0);
    assert_eq!(nvml_620_rusd_clock_mhz(&p, 1), Some(210));
    assert_eq!(nvml_620_rusd_clock_mhz(&p, 2), Some(210));
    assert_eq!(nvml_620_rusd_clock_mhz(&p, 4), Some(405));
    assert_eq!(nvml_620_rusd_clock_mhz(&p, 8), Some(555));
    // unchanged: not copied again; a new sequence number with load clocks is
    assert_eq!(refresh_shadow(&mut p), 0);
    p.gsp(80, 1860 | (9501 << 32));
    p.gsp(88, 1500 | (1860 << 32));
    p.gsp(72, seq + 2);
    assert_eq!(refresh_shadow(&mut p), 1);
    assert_eq!(p.shadow(72), seq + 2);
    assert_eq!(nvml_620_rusd_clock_mhz(&p, 1), Some(1860));
    assert_eq!(nvml_620_rusd_clock_mhz(&p, 4), Some(9501));
}

/// A domain whose 580 target is no clock (0, or `0xffffffff`) gets the 620 "unavailable" actual: 620 userspace then
/// asks the control for it, as it did for every domain before the section was served.
#[test]
fn clk_public_domain_without_a_target_sends_the_reader_to_the_control() {
    assert_eq!(clk_public_domain_620(210), 210 | (210_000 << 32));
    assert_eq!(
        clk_public_domain_620(0),
        u64::from(CLK_ACTUAL_UNAVAILABLE) << 32
    );
    assert_eq!(clk_public_domain_620(u32::MAX), u64::MAX);
    // a target too large for kHz in 32 bits is no clock either
    assert_eq!(
        clk_public_domain_620(u32::MAX / 1000 + 1) >> 32,
        u64::from(CLK_ACTUAL_UNAVAILABLE)
    );
    let mut p = Pages::new();
    p.gsp(72, SEQ_START + 2);
    p.gsp(80, 210 | (405 << 32));
    p.gsp(88, 555); // SM: no target
    assert_eq!(refresh_shadow(&mut p), 1);
    assert_eq!(nvml_620_rusd_clock_mhz(&p, 1), Some(210));
    assert_eq!(nvml_620_rusd_clock_mhz(&p, 2), None);
}

/// The clock block keeps the seqlock rules of the copied blocks: a copy GSP-RM raced is not published.
#[test]
fn refresh_shadow_does_not_publish_a_torn_clock_block() {
    let mut r = Racing {
        pages: Pages::new(),
        seq_at: 72,
        trigger: 104, // the shadow's info[SM], the last word the widening writes
    };
    r.pages.gsp(72, SEQ_START);
    r.pages.gsp(80, 210 | (405 << 32));
    assert_eq!(refresh_shadow(&mut r), 0);
    assert_eq!(r.pages.shadow(72), TIMESTAMP_WRITE_IN_PROGRESS);
    r.trigger = usize::MAX;
    assert_eq!(refresh_shadow(&mut r), 1);
    assert_eq!(r.pages.shadow(72), r.pages.load(0x1000 + 72));
    assert_eq!(nvml_620_rusd_clock_mhz(&r.pages, 1), Some(210));
}

/// `bar1MemoryInfo` and `pmaMemoryInfo` are the kernel side's: a GSP-RM page that holds published values there (it
/// never does) is not copied over them.
#[test]
fn refresh_shadow_leaves_the_cpu_rm_sections_alone() {
    let mut p = Pages::new();
    p.gsp(0, SEQ_START + 2);
    p.gsp(8, 0x1111);
    p.gsp(16, SEQ_START + 2);
    p.gsp(24, 0x2222);
    p.gsp(32, 0x3333);
    assert_eq!(refresh_shadow(&mut p), 0);
    assert!((0..40).step_by(8).all(|o| p.shadow(o) == 0));
    assert!(SHADOW_BLOCKS
        .iter()
        .all(|&(s, d, _)| s >= PMA_MEMORY_INFO + 24 && d >= PMA_MEMORY_INFO + 24));
}

/// Every store a section write makes, with the section's timestamp at the time of each data store.
struct Recorder {
    pages: Pages,
    ts_at: usize,
    stores: Vec<(usize, u64)>,
    ts_during_data: Vec<u64>,
}

impl ShadowIo for Recorder {
    fn load(&self, offset: usize) -> u64 {
        self.pages.load(offset)
    }
    fn store(&mut self, offset: usize, value: u64) {
        if offset != self.ts_at {
            self.ts_during_data.push(self.pages.load(self.ts_at));
        }
        self.stores.push((offset, value));
        self.pages.store(offset, value);
    }
}

fn recorder(ts_at: usize) -> Recorder {
    Recorder {
        pages: Pages::new(),
        ts_at,
        stores: Vec::new(),
        ts_during_data: Vec::new(),
    }
}

/// What 620.85.02's Vulkan budget query (`libnvidia-glcore`) accepts from a section before it falls back to
/// `FB_GET_INFO`: a sequence number above `0xfeff_ffff_ffff_ffff` that is even and unchanged across the copy.
fn userspace_accepts(ts: u64) -> bool {
    ts > 0xfeff_ffff_ffff_ffff && ts & 1 == 0
}

#[test]
fn bar1_memory_info_is_written_with_the_stock_sequence_protocol() {
    let mut r = recorder(BAR1_MEMORY_INFO);
    let info = Bar1MemoryInfo {
        size_kib: 262_144,
        avail_kib: 259_456,
    };
    assert!(write_bar1_memory_info(&mut r, info));
    // first write: RUSD_SEQ_START + 1 while the data goes in, RUSD_SEQ_START + 2 after
    assert_eq!(
        r.stores,
        [
            (0, SEQ_START + 1),
            (8, 262_144 | (259_456u64 << 32)),
            (0, SEQ_START + 2)
        ]
    );
    assert_eq!(r.ts_during_data, [SEQ_START + 1]);
    assert!(userspace_accepts(r.pages.shadow(0)) && seq_valid(r.pages.shadow(0)));
    // bar1Size at +8 and bar1AvailSize at +12, little endian u32s; nothing else is touched
    let word = r.pages.shadow(8).to_le_bytes();
    assert_eq!(u32::from_le_bytes(word[0..4].try_into().unwrap()), 262_144);
    assert_eq!(u32::from_le_bytes(word[4..8].try_into().unwrap()), 259_456);
    assert!((16..0x2000).step_by(8).all(|o| r.pages.shadow(o) == 0));
    // the same values again: nothing written
    r.stores.clear();
    assert!(!write_bar1_memory_info(&mut r, info));
    assert!(r.stores.is_empty());
    // a change: the next odd number while writing, the next even one after
    let less = Bar1MemoryInfo {
        avail_kib: 255_360,
        ..info
    };
    assert!(write_bar1_memory_info(&mut r, less));
    assert_eq!(
        r.stores,
        [
            (0, SEQ_START + 3),
            (8, 262_144 | (255_360u64 << 32)),
            (0, SEQ_START + 4)
        ]
    );
}

#[test]
fn pma_memory_info_is_written_with_the_stock_sequence_protocol() {
    let mut r = recorder(PMA_MEMORY_INFO);
    let info = PmaMemoryInfo {
        total: 24_000u64 << 20,
        free: 23_000u64 << 20,
    };
    assert!(write_pma_memory_info(&mut r, info));
    assert_eq!(
        r.stores,
        [
            (16, SEQ_START + 1),
            (24, 24_000u64 << 20),
            (32, 23_000u64 << 20),
            (16, SEQ_START + 2)
        ]
    );
    assert_eq!(r.ts_during_data, [SEQ_START + 1, SEQ_START + 1]);
    assert!(userspace_accepts(r.pages.shadow(16)));
    assert!((0..16).step_by(8).all(|o| r.pages.shadow(o) == 0));
    assert!((40..0x2000).step_by(8).all(|o| r.pages.shadow(o) == 0));
    r.stores.clear();
    assert!(!write_pma_memory_info(&mut r, info));
    assert!(r.stores.is_empty());
    // a section left in progress (odd) is never mistaken for published: it is written again
    r.pages.store(16, SEQ_START + 5);
    assert!(write_pma_memory_info(&mut r, info));
    assert_eq!(r.pages.shadow(16), SEQ_START + 8);
    assert_eq!(r.ts_during_data.last(), Some(&(SEQ_START + 7)));
}

/// GSP-RM writes the 580 layout where `rusd_link` points it and `refresh_shadow` reads it from there, whatever the
/// kernel's page size: the buffer is `SHADOW_PAGES` native pages of one DMA range, and the kernel resolves page `i`
/// to `base + (i << PAGE_SHIFT)` (`nv_rs_rmapi_os_page_dma`).
#[test]
fn shadow_gsp_dma_is_where_refresh_shadow_reads_for_any_page_size() {
    let base = 0x1_2340_0000u64;
    // a 4 KiB-page kernel: page 1, the address GSP-RM was given before
    assert_eq!(shadow_gsp_dma(base), base + (1 << 12));
    for page_shift in [12u32, 16] {
        let mut p = Pages(vec![0; ((SHADOW_PAGES as usize) << page_shift) / 8]);
        let at = (shadow_gsp_dma(base) - base) as usize;
        assert!(at + SHARED_DATA_BYTES_580 <= p.0.len() * 8);
        // GSP-RM publishes temperatures[GPU] at its 580 offset
        p.0[(at + 2296) / 8] = SEQ_START + 2;
        p.0[(at + 2304) / 8] = 0x2e00;
        assert_eq!(refresh_shadow(&mut p), 1, "page shift {page_shift}");
        assert_eq!((p.shadow(2312), p.shadow(2320)), (SEQ_START + 2, 0x2e00));
    }
}

#[test]
fn the_kernel_poll_mask_joins_every_request() {
    let mut t = table();
    let mut gsp = Gsp::new();
    t.add_kernel_mask(GPU, 0x1b);
    assert_eq!(t.link(GPU, gsp.send()), status::OK);
    // bits already recorded add nothing
    t.add_kernel_mask(GPU, 0x0b);
    // an object's mask is united with the kernel's, as stock unites the permanent mask
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    assert_eq!(t.alloc_poll(1, 0x10, 0x4, gsp.send()), status::OK);
    // without objects the link sends one request, with the kernel bits
    assert_eq!(gsp.sent, [(GPU, req(0x1b, 500)), (GPU, req(0x1f, 500))]);
    assert_eq!(t.buffer(GPU).unwrap().kernel_mask, 0x1b);
    // a GPU without a buffer
    t.add_kernel_mask(OTHER, 0x1b);
    assert!(t.buffer(OTHER).is_none());
    assert_eq!(t.link(OTHER, gsp.send()), status::NOT_SUPPORTED);
}

#[test]
fn an_object_request_carries_only_kernel_bits_gsp_rm_confirmed() {
    let mut t = table();
    let mut sent = Vec::new();
    // this GSP-RM refuses any request with the kernel side's bits
    let mut send = |gpu, r: PollRequest| {
        sent.push((gpu, r));
        if r.mask & 0x18 != 0 {
            REFUSED
        } else {
            status::OK
        }
    };
    // recorded, never confirmed
    t.add_kernel_mask(GPU, 0x18);
    // the object's request does not ask for the unconfirmed kernel bits, so it is not refused because of them
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    assert_eq!(t.alloc_poll(1, 0x10, 0x4, &mut send), status::OK);
    assert!(t.kernel_subscribed(GPU, 0x4) && !t.kernel_subscribed(GPU, 0x18));
    assert_eq!(t.buffer(GPU).unwrap().kernel_mask, 0x18);
    assert!(!t.needs_reconcile());
    assert_eq!(sent, [(GPU, req(0x4, 500))]);
}

#[test]
fn a_link_falls_back_to_the_objects_union_when_the_kernel_mask_is_refused() {
    let mut t = table();
    let mut sent = Vec::new();
    // a restarted GSP-RM that refuses the kernel side's bits
    let mut send = |gpu, r: PollRequest| {
        sent.push((gpu, r));
        if r.mask & 0x18 != 0 {
            REFUSED
        } else {
            status::OK
        }
    };
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    assert_eq!(t.alloc_poll(1, 0x10, 0x4, &mut send), status::OK);
    t.add_kernel_mask(GPU, 0x18);
    assert_eq!(t.link(GPU, &mut send), status::OK);
    assert_eq!(t.buffer(GPU).unwrap().kernel_mask, 0);
    assert!(t.kernel_subscribed(GPU, 0x4));
    assert!(!t.needs_reconcile());
    assert_eq!(
        sent,
        [
            (GPU, req(0x4, 500)),
            (GPU, req(0, 500)),
            (GPU, req(0x1c, 500)),
            (GPU, req(0x4, 500))
        ]
    );
}

#[test]
fn freeing_the_last_object_falls_back_to_the_empty_mask_when_the_kernel_mask_is_refused() {
    let mut t = table();
    let mut sent = Vec::new();
    // this GSP-RM takes the kernel side's bits with an object's but refuses them alone
    let mut send = |gpu, r: PollRequest| {
        sent.push((gpu, r));
        if r.mask == 0x18 {
            REFUSED
        } else {
            status::OK
        }
    };
    t.add_kernel_mask(GPU, 0x18);
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    assert_eq!(t.alloc_poll(1, 0x10, 0x4, &mut send), status::OK);
    // the link subscribes the kernel side: confirmed, so the objects' updates carry it from now on
    assert_eq!(t.link(GPU, &mut send), status::OK);
    assert!(t.kernel_subscribed(GPU, 0x18));
    t.remove_object(1, 0x10);
    t.reconcile(&mut send);
    // GSP-RM no longer polls the freed object's bit; the kernel side asks again later
    assert!(!t.needs_reconcile());
    assert_eq!(t.buffer(GPU).unwrap().last_mask, 0);
    assert_eq!(t.buffer(GPU).unwrap().kernel_mask, 0);
    assert_eq!(
        sent,
        [
            (GPU, req(0x4, 500)),
            (GPU, req(0, 500)),
            (GPU, req(0x1c, 500)),
            (GPU, req(0x18, 500)),
            (GPU, req(0, 500))
        ]
    );
}

#[test]
fn freeing_the_last_object_falls_back_to_the_empty_mask_when_the_kernel_mask_goes_unanswered() {
    let mut t = table();
    let mut sent = Vec::new();
    // this GSP-RM takes the kernel side's bits with an object's but never answers them alone
    let mut send = |gpu, r: PollRequest| {
        sent.push((gpu, r));
        if r.mask == 0x18 {
            UNCONFIRMED
        } else {
            status::OK
        }
    };
    t.add_kernel_mask(GPU, 0x18);
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    assert_eq!(t.alloc_poll(1, 0x10, 0x4, &mut send), status::OK);
    assert_eq!(t.link(GPU, &mut send), status::OK);
    assert!(t.kernel_subscribed(GPU, 0x18));
    t.remove_object(1, 0x10);
    t.reconcile(&mut send);
    // the empty request is taken right after the unanswered one: nothing left to retry
    assert!(!t.needs_reconcile());
    assert_eq!(t.buffer(GPU).unwrap().last_mask, 0);
    assert!(!t.buffer(GPU).unwrap().unconfirmed);
    assert_eq!(t.buffer(GPU).unwrap().kernel_mask, 0);
    assert_eq!(
        sent,
        [
            (GPU, req(0x4, 500)),
            (GPU, req(0, 500)),
            (GPU, req(0x1c, 500)),
            (GPU, req(0x18, 500)),
            (GPU, req(0, 500))
        ]
    );
}

#[test]
fn an_unconfirmed_link_subscription_leaves_the_objects_agreement_alone() {
    let mut t = table();
    let mut gsp = Gsp::new();
    t.add_kernel_mask(GPU, 0x18);
    // the kernel side's subscription is not answered
    gsp.reply = UNCONFIRMED;
    assert_eq!(t.link(GPU, gsp.send()), UNCONFIRMED);
    // no reconcile retry: only the next link asks for the kernel bits again
    assert!(!t.needs_reconcile());
    assert!(!t.kernel_subscribed(GPU, 0x18));
    // the objects' requests carry only what GSP-RM confirmed, and an unchanged one is a local success
    gsp.reply = status::OK;
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    assert_eq!(t.alloc_poll(1, 0x10, 0x4, gsp.send()), status::OK);
    assert_eq!(t.request_data_poll(1, 0x10, 0x4, gsp.send()), status::OK);
    assert!(t.kernel_subscribed(GPU, 0x4) && !t.kernel_subscribed(GPU, 0x18));
    // GSP-RM started again: its link asks for the whole kernel mask with the objects'
    assert_eq!(t.link(GPU, gsp.send()), status::OK);
    assert!(t.kernel_subscribed(GPU, 0x1c));
    assert!(!t.needs_reconcile());
    // the first link, without objects, sent one request; the second, under an object, the empty one and the union
    assert_eq!(
        gsp.sent,
        [
            (GPU, req(0x18, 500)),
            (GPU, req(0x4, 500)),
            (GPU, req(0, 500)),
            (GPU, req(0x1c, 500))
        ]
    );
}

#[test]
fn a_kernel_mask_recorded_before_the_link_is_part_of_its_request() {
    let mut t = table();
    let mut gsp = Gsp::new();
    t.add_kernel_mask(GPU, 0x1b);
    assert!(!t.kernel_subscribed(GPU, 0x1b));
    assert_eq!(t.link(GPU, gsp.send()), status::OK);
    assert!(t.kernel_subscribed(GPU, 0x1b));
    // one request, as a link without the kernel bits: nothing else runs under the node's lock at bring-up
    assert_eq!(gsp.sent, [(GPU, req(0x1b, 500))]);
}

#[test]
fn a_refused_first_request_is_followed_by_the_empty_one() {
    let mut t = table();
    let mut sent = Vec::new();
    let mut send = |gpu, r: PollRequest| {
        sent.push((gpu, r));
        if r.mask != 0 {
            REFUSED
        } else {
            status::OK
        }
    };
    t.add_kernel_mask(GPU, 0x1b);
    assert_eq!(t.link(GPU, &mut send), status::OK);
    assert_eq!(t.buffer(GPU).unwrap().kernel_mask, 0);
    assert!(!t.kernel_subscribed(GPU, 0x1b));
    assert!(!t.needs_reconcile());
    assert_eq!(sent, [(GPU, req(0x1b, 500)), (GPU, req(0, 500))]);
}

/// A RUSD buffer: `timestamps` answers the timestamp loads in turn (then the buffer's own value).
struct View {
    mem: Vec<u8>,
    timestamps: Vec<u64>,
    copies: u32,
}

impl View {
    fn zeroed(bytes: usize) -> Self {
        Self {
            mem: vec![0; bytes],
            timestamps: Vec::new(),
            copies: 0,
        }
    }

    fn new(ts: u64) -> Self {
        let mut view = Self::zeroed(64);
        view.store(0, ts);
        view.store(8, 0x1122_3344_5566_7788);
        view
    }
}

impl SectionAccess for View {
    fn timestamp(&mut self, offset: u64) -> Result<u64, NvStatus> {
        if !self.timestamps.is_empty() {
            return Ok(self.timestamps.remove(0));
        }
        le::get::u64(&self.mem, offset as usize).ok_or(status::INVALID_STATE)
    }
    fn copy(&mut self, offset: u64, out: &mut [u8]) -> NvStatus {
        self.copies += 1;
        let o = offset as usize;
        let Some(bytes) = self.mem.get(o..o + out.len()) else {
            return status::INVALID_STATE;
        };
        out.copy_from_slice(bytes);
        status::OK
    }
}

// Synthetic firmware offsets are independent of the implementation.
// See tests/firmware_rusd.md for the layout sources.
const CLIENT: u32 = 1;
const OBJECT: u32 = 0x10;
const R580_BYTES: usize = 2_608;
const R620_BYTES: usize = 3_184;
const R580_SOURCE: usize = 0x1000;
const R580_TEMP: usize = 0x8f8;
const R620_TEMP: usize = 0x908;
const GMC615_TEMP: usize = 0x908;
const TEMP_BYTES: usize = 16;
const CLOCKS: usize = 0x48;
const SEQUENCE: u64 = 0xff00_0000_0000_0002;
const NS_PER_MS: u64 = 1_000_000;

impl ShadowIo for View {
    fn load(&self, offset: usize) -> u64 {
        le::idx::u64(&self.mem, offset)
    }

    fn store(&mut self, offset: usize, value: u64) {
        le::idx::put_u64(&mut self.mem, offset, value);
    }
}

fn read_temperature_words(view: &mut View, offset: usize) -> Option<(u64, u32)> {
    let mut out = [0; TEMP_BYTES];
    rusd::read_section(view, offset as u64, &mut out)
        .then(|| (le::idx::u64(&out, 0), le::idx::u32(&out, 8)))
}

#[test]
fn native_r580_firmware_section_has_its_own_offsets_and_sequence() {
    assert_eq!(rusd::SHARED_DATA_BYTES_580, R580_BYTES);
    let mut firmware = View::zeroed(R580_BYTES);
    // Payload bytes alone confer no validity, including after an incomplete write.
    firmware.store(R580_TEMP + 8, 42 << 8);
    assert_eq!(read_temperature_words(&mut firmware, R580_TEMP), None);
    firmware.store(R580_TEMP, SEQUENCE + 1);
    assert_eq!(read_temperature_words(&mut firmware, R580_TEMP), None);
    firmware.store(R580_TEMP, SEQUENCE + 2);
    assert_eq!(
        read_temperature_words(&mut firmware, R580_TEMP),
        Some((SEQUENCE + 2, 42 << 8))
    );
    assert_eq!(read_temperature_words(&mut firmware, R620_TEMP), None);
}

#[test]
fn native_r580_hwmon_needs_a_valid_rpc_reply() {
    // THERMAL_CHANNEL_GET_STATUS: mask at +4, channel zero's NvTemp at +0x2c.
    let mut reply = [0; ht::LEN_THERMAL_CHANNEL_GET_STATUS];
    le::idx::put_u32(&mut reply, 0x2c, 42 << 8);
    let map = ht::ThermalChannelMap {
        gpu_edge: Some(0),
        ..Default::default()
    };
    let mut sample = HwmonSample::default();
    assert!(!ht::decode_thermal_channels_status(
        &reply,
        map,
        &mut sample
    ));
    assert_eq!(sample.valid_mask, 0);
    reply[4] = 1;
    assert!(ht::decode_thermal_channels_status(&reply, map, &mut sample));
    assert_eq!(
        (sample.valid_mask, sample.temp_mc),
        (ht::VALID_TEMP, 42_000)
    );
}

#[test]
fn gmcapi_615_reports_actual_clock_from_its_own_layout() {
    assert_eq!(crate::profile::current().version, "615.71.09");
    let mut pages = View::zeroed(3_184);
    let mut fresh = RusdFreshness::new();
    // 615.71.09: graphics target MHz at +0x50 and actual kHz at +0x54.
    pages.store(CLOCKS + 8, (1_470_000u64 << 32) | 1_500);
    pages.store(CLOCKS, 0x100);
    let first = ht::sample_from_rusd(&mut pages, &mut fresh, 10 * NS_PER_MS, 100 * NS_PER_MS);
    assert_eq!(first.valid_mask, ht::VALID_LIMITS_LIVE);
    pages.store(CLOCKS, 0x200);
    let sampled = ht::sample_from_rusd(&mut pages, &mut fresh, 20 * NS_PER_MS, 100 * NS_PER_MS);
    assert_eq!(
        sampled.valid_mask,
        ht::VALID_GPC_CLK | ht::VALID_LIMITS_LIVE | ht::VALID_SOURCE_AGE
    );
    assert_eq!(sampled.gpc_mhz, 1_470);
}

#[test]
fn translated_r580_preserves_source_epochs_across_stale_mapping_and_remap() {
    assert_eq!(rusd::shadow_gsp_dma(0), R580_SOURCE as u64);
    assert_eq!(
        (rusd::buffer_pages(true), rusd::object_bytes(true)),
        (2, R620_BYTES as u64)
    );
    let mut table: Table = Table::new();
    table.add_buffer(GPU, 1, false, true).unwrap();
    assert_eq!(
        table.link(GPU, |_, req| {
            assert_eq!(req.mask, 0);
            status::OK
        }),
        status::OK
    );
    assert!(table.mapped_shadows().next().is_none());

    let mut pages = View::zeroed(2 * R580_SOURCE);
    let src_temp = R580_SOURCE + R580_TEMP;
    let src_clk = R580_SOURCE + CLOCKS;
    let read_shadow_temp = |pages: &mut View| read_temperature_words(pages, R620_TEMP);
    assert_eq!(table.add_object(GPU, CLIENT, OBJECT), status::OK);
    assert_eq!(table.mapped_shadows().next().unwrap().gpu, GPU);
    assert_eq!(rusd::refresh_shadow(&mut pages), 0);
    assert_eq!(read_shadow_temp(&mut pages), None);

    pages.store(src_temp, 0x100); // a producer timestamp, below the sequence range
    pages.store(src_temp + 8, 43 << 8);
    pages.store(src_clk, SEQUENCE);
    pages.store(src_clk + 8, 1_500); // graphics target MHz, memory target absent
    assert_eq!(rusd::refresh_shadow(&mut pages), 2);
    assert_eq!(pages.load(CLOCKS), SEQUENCE);
    assert_eq!(pages.load(CLOCKS + 8), (1_500_000u64 << 32) | 1_500);
    assert_eq!(pages.load(CLOCKS + 16), u64::from(u32::MAX) << 32);
    let old = Some((0x100, 43 << 8));
    assert_eq!(read_shadow_temp(&mut pages), old);

    // A stopped, busy, or unchanged producer leaves the old mapping's epoch intact.
    pages.store(src_temp + 8, 99 << 8);
    for timestamp in [0, SEQUENCE + 1, u64::MAX, 0x100] {
        pages.store(src_temp, timestamp);
        assert_eq!(rusd::refresh_shadow(&mut pages), 0);
        assert_eq!(read_shadow_temp(&mut pages), old);
    }
    table.remove_object(CLIENT, OBJECT);
    assert!(table.mapped_shadows().next().is_none());
    assert_eq!(table.add_object(GPU, CLIENT, OBJECT + 1), status::OK);
    assert_eq!(rusd::refresh_shadow(&mut pages), 0);
    assert_eq!(read_shadow_temp(&mut pages), old);

    // The same temperature with a new producer timestamp does advance the mapping.
    pages.store(src_temp + 8, 43 << 8);
    pages.store(src_temp, 0x200);
    assert_eq!(rusd::refresh_shadow(&mut pages), 1);
    assert_eq!(read_shadow_temp(&mut pages), Some((0x200, 43 << 8)));
}

#[test]
fn gmcapi_615_no_client_sampling_expires_and_recovers_after_link_loss() {
    assert_eq!(rusd::object_bytes(false), 3_184);
    let mut table: Table = Table::new();
    table.add_buffer(GPU, 1, false, false).unwrap();
    let mask = rusd::hwmon_poll_mask();
    table.add_kernel_mask(GPU, mask);
    let mut requests = Vec::new();
    assert_eq!(
        table.link(GPU, |gpu, req| {
            requests.push((gpu, req));
            status::OK
        }),
        status::OK
    );
    assert_eq!(
        requests,
        [(
            GPU,
            PollRequest {
                mask: 0x1b,
                interval_ms: 500
            }
        )]
    );
    assert!(table.kernel_subscribed(GPU, mask));

    // No user object is created. The transport has confirmed polling, and the DMA
    // contents and host observation clock are scripted independently of that reply.
    let max_age = 2_000 * NS_PER_MS;
    let mut pages = View::zeroed(3_184);
    pages.store(GMC615_TEMP + 8, 44 << 8);
    let mut fresh = RusdFreshness::new();
    let sample = |view: &mut View, fresh: &mut RusdFreshness, ms| {
        ht::sample_from_rusd(view, fresh, ms * NS_PER_MS, max_age)
    };
    let no_fields = ht::VALID_LIMITS_LIVE;
    let temp_dated = no_fields | ht::VALID_TEMP | ht::VALID_SOURCE_AGE;
    assert_eq!(sample(&mut pages, &mut fresh, 10).valid_mask, no_fields);
    pages.store(GMC615_TEMP, SEQUENCE);
    assert_eq!(sample(&mut pages, &mut fresh, 100).valid_mask, no_fields);
    pages.store(GMC615_TEMP, SEQUENCE + 2);
    let first = sample(&mut pages, &mut fresh, 200);
    assert_eq!((first.valid_mask, first.temp_mc), (temp_dated, 44_000));
    assert_eq!(
        (first.source_time_ms, first.source_deadline_ms),
        (100, 2_100)
    );
    let before_expiry = sample(&mut pages, &mut fresh, 2_099);
    assert_eq!(
        (before_expiry.valid_mask, before_expiry.source_deadline_ms),
        (temp_dated, 2_100)
    );
    assert_eq!(sample(&mut pages, &mut fresh, 2_101).valid_mask, no_fields);

    // Resume updates, then lose access *within* the new sample's allowed age.
    pages.store(GMC615_TEMP, SEQUENCE + 4);
    assert_eq!(sample(&mut pages, &mut fresh, 2_200).valid_mask, temp_dated);
    let mut lost = View::zeroed(0);
    assert_eq!(sample(&mut lost, &mut fresh, 2_201).valid_mask, no_fields);

    // A relink resets observation state but can expose the same retained bytes.
    assert_eq!(
        table.link(GPU, |_, req| {
            assert_eq!(req.mask, 0x1b);
            status::OK
        }),
        status::OK
    );
    let mut fresh = RusdFreshness::new();
    assert_eq!(sample(&mut pages, &mut fresh, 2_300).valid_mask, no_fields);
    pages.store(GMC615_TEMP, SEQUENCE + 6);
    let recovered = sample(&mut pages, &mut fresh, 2_400);
    assert_eq!(
        (recovered.valid_mask, recovered.temp_mc),
        (temp_dated, 44_000)
    );
    assert_eq!(
        (recovered.source_time_ms, recovered.source_deadline_ms),
        (2_300, 4_300)
    );
}

#[test]
fn read_section_takes_a_copy_between_equal_timestamps() {
    let mut out = [0u8; 16];
    // a polled timestamp that holds across the copy
    let mut v = View::new(0x1234);
    assert!(read_section(&mut v, 0, &mut out));
    assert_eq!(&out[8..16], &0x1122_3344_5566_7788u64.to_le_bytes());
    assert_eq!(v.copies, 1);
    // no data yet: nothing copied
    let mut v = View::new(TIMESTAMP_INVALID);
    assert!(!read_section(&mut v, 0, &mut out));
    assert_eq!(v.copies, 0);
    // a sequence number while a write is in progress, then a settled one
    let mut v = View::new(SEQ_START + 2);
    v.timestamps = std::vec![SEQ_START + 1, SEQ_START + 2];
    assert!(read_section(&mut v, 0, &mut out));
    assert_eq!(v.copies, 1);
    // RUSD_TIMESTAMP_WRITE_IN_PROGRESS is an odd sequence number
    let mut v = View::new(0x10);
    v.timestamps = std::vec![u64::MAX];
    assert!(read_section(&mut v, 0, &mut out));
    // a timestamp that moves on every read: the attempts run out
    let mut v = View::new(0x10);
    v.timestamps = (1..=2 * u64::from(READ_ATTEMPTS) + 2).collect();
    assert!(!read_section(&mut v, 0, &mut out));
    assert_eq!(v.copies, READ_ATTEMPTS);
}

#[test]
fn reconcile_except_skips_matching_gpu_and_keeps_buffer_dirty() {
    let mut t: Table = Table::new();
    t.add_buffer(GPU, 0x1000, false, false).unwrap();
    t.add_buffer(OTHER, 0x2000, false, false).unwrap();
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    assert_eq!(t.add_object(OTHER, 2, 0x20), status::OK);
    assert_eq!(t.alloc_poll(1, 0x10, 0x4, |_, _| UNCONFIRMED), UNCONFIRMED);
    assert_eq!(t.alloc_poll(2, 0x20, 0x8, |_, _| UNCONFIRMED), UNCONFIRMED);
    assert!(t.needs_reconcile());

    let mut sent = std::vec::Vec::new();
    t.reconcile_except(&[GPU], |gpu, r| {
        sent.push((gpu, r.mask));
        status::OK
    });
    assert_eq!(sent, [(OTHER, 0)]);
    assert!(
        t.needs_reconcile(),
        "skipped GPU buffer must remain dirty for a later close"
    );

    sent.clear();
    t.reconcile_except(&[], |gpu, r| {
        sent.push((gpu, r.mask));
        status::OK
    });
    assert_eq!(sent, [(GPU, 0)]);
    assert!(!t.needs_reconcile());
}

#[test]
fn reconcile_gpu_polls_only_requested_gpu_and_preserves_other_dirty_buffers() {
    let mut t: Table = Table::new();
    t.add_buffer(GPU, 0x1000, false, false).unwrap();
    t.add_buffer(OTHER, 0x2000, false, false).unwrap();
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    assert_eq!(t.add_object(OTHER, 2, 0x20), status::OK);
    assert_eq!(t.alloc_poll(1, 0x10, 0x4, |_, _| UNCONFIRMED), UNCONFIRMED);
    assert_eq!(t.alloc_poll(2, 0x20, 0x8, |_, _| UNCONFIRMED), UNCONFIRMED);
    assert!(t.needs_reconcile_gpu(GPU));
    assert!(t.needs_reconcile_gpu(OTHER));

    let mut sent = std::vec::Vec::new();
    t.reconcile_gpu(GPU, |gpu, r| {
        sent.push((gpu, r.mask));
        status::OK
    });
    assert_eq!(sent, [(GPU, 0)]);
    assert!(!t.needs_reconcile_gpu(GPU));
    assert!(t.needs_reconcile_gpu(OTHER));
}

#[test]
fn reconcile_gpu_deferred_preserves_foreground_budget_and_clears_on_ok() {
    let mut t: Table = Table::new();
    t.add_buffer(GPU, 0x1000, false, false).unwrap();
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    assert_eq!(t.alloc_poll(1, 0x10, 0x4, |_, _| UNCONFIRMED), UNCONFIRMED);
    assert!(t.needs_reconcile_gpu(GPU));

    // Repeated deferred failures must not consume the foreground retry budget.
    for _ in 0..(RECONCILE_RETRIES + 2) {
        t.reconcile_gpu_deferred(GPU, |_, _| UNCONFIRMED);
        assert!(t.needs_reconcile_gpu(GPU));
    }

    // Foreground reconcile still has its full retry budget and succeeds once the GPU responds.
    let mut sent = std::vec::Vec::new();
    t.reconcile(|gpu, r| {
        sent.push((gpu, r.mask));
        status::OK
    });
    assert_eq!(sent, [(GPU, 0)]);
    assert!(!t.needs_reconcile_gpu(GPU));

    // A confirmed deferred poll also clears the outstanding update.
    assert_eq!(t.add_object(GPU, 1, 0x10), status::OK);
    assert_eq!(t.alloc_poll(1, 0x10, 0x8, |_, _| UNCONFIRMED), UNCONFIRMED);
    assert!(t.needs_reconcile_gpu(GPU));
    t.reconcile_gpu_deferred(GPU, |_, _| status::OK);
    assert!(!t.needs_reconcile_gpu(GPU));
}
