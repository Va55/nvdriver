extern crate std;
use super::*;
use crate::le;
use std::{vec, vec::Vec};

/// A synthetic GPU location (domain 0, bus 0x0b, device 0) and the RTX 3090's PCI ID (10de:2204).
const GPU_ID: u32 = 0x0000_0b00;
const PCI_ID: u32 = 0x2204_10de;

fn ga102_device(l: Layout) -> gsp::DeviceInfo {
    gsp::DeviceInfo {
        ioctrl_mask: 1,
        ioctrl_num_entries: 1,
        ioctrl_size: 0,
        discovered: LinkMask([0xf, 0]),
        ip_ver_nvlink: version::V3_1,
        max_supported_links: 12,
        links_per_spigot: if l == Layout::R620 { 1 } else { 0 },
    }
}

/// What the probe saw on an RTX 3090 (580.178.04 GSP-RM, no bridge), as stock's StateLoad keeps it.
fn ga102(l: Layout) -> KernelNvlinkLite {
    KernelNvlinkLite::after_discovery(l, &ga102_device(l), PCI_ID)
}

/// `GET_LINK_AND_CLOCK_INFO` as GSP-RM answers it for one GA102 link: the values stock 620.85.02 copied into its
/// `GET_NVLINK_STATUS` reply on an RTX 3090 without a bridge (INIT, sublinks OFF, 25.78125 GHz link clock, no line
/// rate) or, with `active`, a trained link.
fn clock_reply(l: Layout, links: LinkMask, active: bool) -> Vec<u8> {
    let mut b = vec![0u8; l.param_bytes(gsp::CMD_GET_LINK_AND_CLOCK_INFO)];
    let (refclk, base, stride) = if l == Layout::R580 {
        (24, 32, 56)
    } else {
        (40, 48, 60)
    };
    le::idx::put_u32(&mut b, refclk, 156_250);
    if l == Layout::R620 {
        le::idx::put_u64(&mut b, 32, links.0[0]); // enabledNvlpwMask
    }
    for i in 0..l.max_links() {
        if !links.bit(i) {
            continue;
        }
        let o = base + stride * i;
        b[o + 1] = u8::from(active); // bLinkConnectedToPeer: stock's `connected` does not read it
        b[o + 3] = 4; // subLinkWidth
        le::idx::put_u32(&mut b, o + 4, if active { 3 } else { 0 });
        le::idx::put_u32(&mut b, o + 8, if active { 0 } else { 7 });
        le::idx::put_u32(&mut b, o + 12, if active { 0 } else { 7 });
        le::idx::put_u32(&mut b, o + 20, 25_781_250); // nvlinkLinkClockKHz
        if active {
            le::idx::put_u32(&mut b, o + 24, 25_781); // lineRateMbps
            le::idx::put_u32(&mut b, o + 28, 1_611); // linkClockMhz
            le::idx::put_u32(&mut b, o + 32, 14_062_500 / 1024 * 1000); // dataRateKiBps
        }
        b[o + 36] = 1; // nvlinkRefClkType
        le::idx::put_u32(&mut b, o + 40, 25_781); // nvlinkReqLinkClockMhz
        if l == Layout::R620 {
            le::idx::put_u32(&mut b, o + 56, i as u32); // nvlpwIdx
        }
    }
    b
}

// ---- expected blocks, written from stock's observed reply, independently of the encoder ----

struct UserLayout {
    links_at: usize,
    stride: usize,
    mask_words: u8,
    nvlpw: bool,
    enabled_nvlpw_at: Option<usize>,
}

const U580: UserLayout = UserLayout {
    links_at: 0x20,
    stride: 0xd0,
    mask_words: 1,
    nvlpw: false,
    enabled_nvlpw_at: None,
};
const U595: UserLayout = UserLayout {
    links_at: 0x20,
    stride: 0xd8,
    mask_words: 1,
    nvlpw: true,
    enabled_nvlpw_at: Some(13_856),
};
const U620: UserLayout = UserLayout {
    links_at: 0x28,
    stride: 0xd8,
    mask_words: 2,
    nvlpw: true,
    enabled_nvlpw_at: Some(0x6c28),
};

fn put(b: &mut [u8], at: usize, bytes: &[u8]) {
    b[at..at + bytes.len()].copy_from_slice(bytes);
}

/// Stock 620.85.02's `GET_NVLINK_STATUS` on an RTX 3090 without a bridge [O] (every non-zero byte of the recorded
/// reply, with the PCI bus replaced by [`GPU_ID`]'s), laid out for `u`.
fn stock_no_bridge(u: &UserLayout, size: usize) -> Vec<u8> {
    let mut b = vec![0u8; size];
    b[0] = 0x0f; // enabledLinkMask
    b[8] = u.mask_words; // enabledLinks.lenMasks
    b[0x10] = 0x0f; // enabledLinks.masks[0]
    for i in 0..4usize {
        let o = u.links_at + u.stride * i;
        put(&mut b, o, &[0x80, 0x11]); // SLI_BRIDGE_SENSABLE; POWER_STATE_L0 | VALID
        put(&mut b, o + 0x04, &[0x01, 0x04]); // phyType NVHS, subLinkWidth 4
        put(&mut b, o + 0x0c, &[0x07, 0x07]); // rx/tx sublink OFF (linkState INIT = 0)
        put(&mut b, o + 0x0f, &[0x06, 0x06, 0x01]); // NVLink 3.1, NCI 3.1, NVHS 1.0
        put(
            &mut b,
            o + 0x14,
            &[0x02, 0x64, 0x89, 0x01, 0x40, 0x96, 0x18],
        ); // 25781250 kHz, 1611328 kHz
        put(&mut b, o + 0x1c, &[0x5a, 0x62, 0x02]); // refclk 156250 kHz
        put(&mut b, o + 0x20, &[0x4b, 0x06]); // 1611 MHz
        b[o + 0x2c] = 0x01; // nvlinkRefClkType
        put(&mut b, o + 0x34, &[0xb5, 0x64]); // 25781 MHz
        put(&mut b, o + 0x3a, &[0xff, i as u8]); // remote link invalid, local link i
        b[o + 0x78] = 0xff; // remote DEVICE_TYPE_NONE
        b[o + 0x98] = 0x01; // local deviceIdFlags PCI
        b[o + 0xa0] = 0x0b; // local bus
        put(&mut b, o + 0xa8, &[0xde, 0x10, 0x04, 0x22]); // 10de:2204
        b[o + 0xb0] = 0x02; // DEVICE_TYPE_GPU
        if u.nvlpw && i != 0 {
            b[o + 0xd0] = i as u8; // nvlpwIdx
        }
    }
    if let Some(at) = u.enabled_nvlpw_at {
        b[at] = 0x0f;
    }
    b
}

fn status(state: &KernelNvlinkLite, fw: Layout, size: usize, fill: u8) -> Vec<u8> {
    let reply = clock_reply(fw, status_links(state), false);
    let mut out = vec![fill; size];
    let lc = LinkAndClock {
        layout: fw,
        reply: &reply,
    };
    encode_status(state, GPU_ID, Some(lc), |_| None, &mut out).unwrap();
    out
}

fn diff(got: &[u8], want: &[u8]) -> Vec<(usize, u8, u8)> {
    got.iter()
        .zip(want)
        .enumerate()
        .filter(|(_, (g, w))| g != w)
        .map(|(i, (g, w))| (i, *g, *w))
        .take(8)
        .collect()
}

/// A GA102 without a bridge, both firmware layouts: the 620 block is stock 620.85.02's recorded reply byte for byte;
/// the 580 and 595 blocks are the same fields at their offsets. On 580 GSP-RM, which has no `nvlpwIdx`, the 620 and
/// 595 blocks get the index of each link and the enabled links as the NVLPW mask (stock divergence SD-301).
#[test]
fn status_of_a_ga102_without_bridge_is_stocks() {
    for fw in [Layout::R580, Layout::R620] {
        let state = ga102(fw);
        for (u, size) in [(&U620, 27_704), (&U595, 13_864), (&U580, 13_344)] {
            let got = status(&state, fw, size, 0);
            let want = stock_no_bridge(u, size);
            assert_eq!(diff(&got, &want), [], "firmware {fw:?}, {size} B");
        }
    }
}

/// Stock writes the fields it reports and nothing else: the caller's `bSublinkStateInst`, `capsTbl`'s upper bytes,
/// the SIDs, UUIDs and fabric fields of an unconnected link, and the records of the links it does not report stay.
#[test]
fn status_keeps_the_callers_other_bytes() {
    let state = ga102(Layout::R620);
    let got = status(&state, Layout::R620, 27_704, 0xa5);
    let u = &U620;
    // the masks were cleared before they were written
    assert_eq!(&got[0..4], &[0xf, 0, 0, 0]);
    assert_eq!(
        &got[8..0x20],
        &[2, 0, 0, 0, 0, 0, 0, 0, 0xf, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
    );
    assert_eq!(got[0x20], 0xa5, "bSublinkStateInst");
    assert_eq!(&got[0x21..0x23], &[0, 0], "NVLE enabled, selective");
    assert_eq!(got[0x6c30], 0, "bNvleModeReady");
    let o = u.links_at;
    assert_eq!(
        &got[o + 2..o + 4],
        &[0xa5, 0xa5],
        "capsTbl beyond NV2080_CTRL_NVLINK_CAPS_TBL_SIZE"
    );
    assert_eq!(got[o + 0x39], 0xa5, "loopProperty of an unconnected link");
    assert_eq!(
        &got[o + 0x40..o + 0x50],
        &[0xa5; 16],
        "remote and local SID"
    );
    assert_eq!(&got[o + 0x60..o + 0x78], &[0xa5; 0x18], "remote PCI fields");
    assert_eq!(
        &got[o + 0x98 + 0x20..o + 0x98 + 0x30],
        &[0xa5; 16],
        "local UUID"
    );
    let link4 = u.links_at + 4 * u.stride;
    assert_eq!(
        &got[link4..link4 + u.stride],
        &vec![0xa5; u.stride][..],
        "link 4 is not enabled"
    );
}

/// No KernelNvlink: the enabled masks are cleared and nothing else is written; CAPS clears its four masks.
#[test]
fn absent_nvlink_clears_the_masks_only() {
    let absent = KernelNvlinkLite::default();
    assert_eq!(absent, KernelNvlinkLite::ABSENT);
    let mut out = vec![0xa5u8; 27_704];
    encode_status(&absent, GPU_ID, None, |_| None, &mut out).unwrap();
    assert_eq!(&out[..4], &[0; 4]);
    assert_eq!(&out[4..8], &[0xa5; 4]);
    assert_eq!(&out[8..0x20], &[0; 24]);
    assert!(out[0x20..].iter().all(|&b| b == 0xa5));
    let mut caps = vec![0xa5u8; 64];
    encode_caps(&absent, &mut caps).unwrap();
    assert_eq!(&caps[..8], &[0xa5; 8]);
    assert_eq!(&caps[8..], &[0; 56]);
    assert_eq!(status_links(&absent), LinkMask::default());
}

/// Other sizes are not answered.
#[test]
fn other_sizes_are_refused() {
    let state = ga102(Layout::R580);
    for n in [0, 24, 47, 49, 13_343, 27_703] {
        assert_eq!(encode_caps(&state, &mut vec![0; n]), None, "{n}");
        assert_eq!(
            encode_status(&state, GPU_ID, None, |_| None, &mut vec![0; n]),
            None,
            "{n}"
        );
    }
}

/// CAPS on a GA102 without a bridge, from `_calculateNvlinkCaps`: SUPPORTED, P2P, SYSMEM access and atomics,
/// bridge-sensable links; L0 and L2 for NVLink 3.1, VALID (0x159f, the word stock answers on a TU102 [O]); 3.1
/// throughout; four links discovered and enabled.
#[test]
fn caps_of_a_ga102_without_bridge() {
    let state = ga102(Layout::R580);
    let mut c620 = vec![0u8; 64];
    encode_caps(&state, &mut c620).unwrap();
    let mut want = vec![0u8; 64];
    put(
        &mut want,
        0,
        &[0x9f, 0x15, 0, 0, 6, 6, 6, 6, 0xf, 0, 0, 0, 0xf],
    );
    want[0x10] = 2;
    want[0x18] = 0xf;
    want[0x28] = 2;
    want[0x30] = 0xf;
    assert_eq!(c620, want);
    let mut c580 = vec![0xa5u8; 48];
    encode_caps(&state, &mut c580).unwrap();
    let mut want = vec![0u8; 48];
    put(
        &mut want,
        0,
        &[0x9f, 0x15, 0xa5, 0xa5, 6, 6, 6, 6, 0xf, 0, 0, 0, 0xf],
    );
    want[0x10] = 1;
    want[0x18] = 0xf;
    want[0x20] = 1;
    want[0x28] = 0xf;
    assert_eq!(c580, want);
}

/// The caps word follows `ipVerNvlink` and the bridge masks as `_calculateNvlinkCaps` does.
#[test]
fn caps_follow_version_and_bridge() {
    let word = |ip: u32, sensable: bool, bridged: u32, size: usize| {
        let mut s = ga102(Layout::R580);
        s.ip_ver_nvlink = ip;
        if !sensable {
            s.bridge_sensable = LinkMask::default();
        }
        s.bridged = bridged;
        let mut out = vec![0u8; size];
        encode_caps(&s, &mut out).unwrap();
        (u16::from_le_bytes([out[0], out[1]]), out[4])
    };
    assert_eq!(word(version::V3_1, true, 0xf, 48), (0x15df, 6));
    assert_eq!(word(version::V3_0, false, 0, 48), (0x151f, 5));
    assert_eq!(word(version::V2_2, true, 0, 48), (0x159f, 4));
    assert_eq!(word(version::V2_0, true, 0, 48), (0x119f, 2));
    assert_eq!(word(version::V1_0, true, 0, 48), (0x118f, 1));
    assert_eq!(word(version::V4_0, true, 0, 48), (0x139f, 7));
    assert_eq!(word(version::V5_0, true, 0, 48), (0x179f, 8));
    // 6.0 is 620's only; 580 has no case for it
    assert_eq!(word(version::V6_0, true, 0, 64), (0x179f, 9));
    assert_eq!(word(version::V6_0, true, 0, 48), (0x119f, 1));
}

/// For later (S5): four trained links of an NV4 bridge to another GA102, as the core library would record them.
/// Per link P2P and atomics, bridge-sensable and bridged, L0, VALID (0x11ca); the far end's PCI location; no loop.
#[test]
fn status_of_four_active_links_to_a_peer() {
    let mut state = ga102(Layout::R620);
    state.bridged = 0xf;
    let reply = clock_reply(Layout::R620, state.enabled, true);
    let peer = |i: usize| {
        Some(RemoteEnd {
            link_number: i as u8,
            device_type: DEVICE_TYPE_GPU,
            chip_sid: 0x1234_0000 + i as u64,
            domain: 0,
            bus: 0x0c,
            device: 0,
            function: 0,
            pci_device_id: PCI_ID,
            loopback_supported: false,
        })
    };
    let mut out = vec![0u8; 27_704];
    let lc = LinkAndClock {
        layout: Layout::R620,
        reply: &reply,
    };
    encode_status(&state, GPU_ID, Some(lc), peer, &mut out).unwrap();
    let mut want = stock_no_bridge(&U620, 27_704);
    for i in 0..4usize {
        let o = U620.links_at + U620.stride * i;
        put(&mut want, o, &[0xca, 0x11]);
        want[o + 0x08] = 3; // ACTIVE
        put(&mut want, o + 0x0c, &[0, 0]); // HS
        put(&mut want, o + 0x24, &25_781u32.to_le_bytes());
        put(&mut want, o + 0x28, &1_611u32.to_le_bytes());
        put(
            &mut want,
            o + 0x30,
            &(14_062_500u32 / 1024 * 1000).to_le_bytes(),
        );
        want[o + 0x38] = 1; // connected
        want[o + 0x39] = 0; // LOOP_PROPERTY_NONE: a PCI peer without loopback
        want[o + 0x3a] = i as u8;
        put(
            &mut want,
            o + 0x40,
            &(0x1234_0000u64 + i as u64).to_le_bytes(),
        );
        want[o + 0x60] = 1; // remote deviceIdFlags PCI
        want[o + 0x68] = 0x0c;
        put(&mut want, o + 0x70, &PCI_ID.to_le_bytes());
        want[o + 0x78] = 2; // remote GPU
    }
    assert_eq!(diff(&out, &want), []);
    // a loopback-capable far end on the same link number is a loopback
    let mut out = vec![0u8; 13_344];
    let loopback = |i: usize| {
        peer(i).map(|r| RemoteEnd {
            loopback_supported: true,
            ..r
        })
    };
    let reply = clock_reply(Layout::R580, state.enabled, true);
    let lc = LinkAndClock {
        layout: Layout::R580,
        reply: &reply,
    };
    encode_status(&state, GPU_ID, Some(lc), loopback, &mut out).unwrap();
    assert_eq!(out[0x20 + 0x39], 1);
}

// ---- discovery ----

enum Reply {
    Ok(Vec<u8>),
    Status(u32),
    Transport(i32),
}

struct Mock {
    replies: Vec<Reply>,
    sent: Vec<(u32, usize, u32)>,
}

impl ProbeTransport for Mock {
    fn control(&mut self, cmd: u32, params: &mut [u8]) -> Result<(u32, bool), i32> {
        self.sent.push((cmd, params.len(), le::idx::u32(params, 0)));
        match self.replies.remove(0) {
            Reply::Ok(b) => {
                params.copy_from_slice(&b);
                Ok((0, true))
            }
            Reply::Status(s) => Ok((s, false)),
            Reply::Transport(e) => Err(e),
        }
    }
}

fn device_reply(l: Layout) -> Vec<u8> {
    let mut b = vec![0u8; l.param_bytes(gsp::CMD_GET_NVLINK_DEVICE_INFO)];
    le::idx::put_u32(&mut b, 0, 1); // ioctrlMask
    let (ip, max) = match l {
        Layout::R580 => {
            le::idx::put_u64(&mut b, 16, 0xf);
            (24, 28)
        }
        Layout::R620 => {
            b[16] = 2;
            le::idx::put_u64(&mut b, 24, 0xf);
            (40, 44)
        }
    };
    le::idx::put_u32(&mut b, ip, version::V3_1);
    le::idx::put_u32(&mut b, max, 12);
    b
}

fn discover_with(l: Layout, replies: Vec<Reply>) -> (Result<KernelNvlinkLite, Absent>, Mock) {
    let mut t = Mock {
        replies,
        sent: Vec::new(),
    };
    let mut scratch = vec![0u8; l.max_param_bytes()];
    let r = discover(Some(l), &mut t, &mut scratch, PCI_ID);
    assert!(t.replies.is_empty());
    (r, t)
}

/// `knvlinkIsPresent`: device info, then IOCTRL 0; the state is stock's after StateLoad.
#[test]
fn discovery_asks_device_and_ioctrl_info() {
    for l in [Layout::R580, Layout::R620] {
        let (r, t) = discover_with(l, vec![Reply::Ok(device_reply(l)), Reply::Ok(vec![0; 32])]);
        assert_eq!(
            t.sent,
            [
                (
                    gsp::CMD_GET_NVLINK_DEVICE_INFO,
                    l.param_bytes(gsp::CMD_GET_NVLINK_DEVICE_INFO),
                    0
                ),
                (gsp::CMD_GET_IOCTRL_DEVICE_INFO, 32, 0),
            ]
        );
        let s = r.unwrap();
        assert!(s.present && s.nvlink_enabled && !s.l2_power_state);
        assert_eq!(s.layout, l);
        assert_eq!(s.ip_ver_nvlink, version::V3_1);
        assert_eq!(
            (s.discovered, s.enabled, s.bridge_sensable),
            (LinkMask([0xf, 0]), LinkMask([0xf, 0]), LinkMask([0xf, 0]))
        );
        assert_eq!((s.bridged, s.pci_device_id), (0, PCI_ID));
        assert_eq!(s, ga102(l));
    }
}

/// Either query failing leaves NVLink absent, as `knvlinkIsPresent` returns false.
#[test]
fn a_failed_discovery_leaves_nvlink_absent() {
    let l = Layout::R580;
    let (r, t) = discover_with(l, vec![Reply::Status(0x56)]);
    assert_eq!(
        r,
        Err(Absent {
            cmd: gsp::CMD_GET_NVLINK_DEVICE_INFO,
            status: 0x56
        })
    );
    assert_eq!(t.sent.len(), 1);
    let (r, _) = discover_with(l, vec![Reply::Ok(device_reply(l)), Reply::Status(0x1f)]);
    assert_eq!(
        r,
        Err(Absent {
            cmd: gsp::CMD_GET_IOCTRL_DEVICE_INFO,
            status: 0x1f
        })
    );
    let (r, _) = discover_with(l, vec![Reply::Transport(-5)]);
    assert_eq!(
        r,
        Err(Absent {
            cmd: gsp::CMD_GET_NVLINK_DEVICE_INFO,
            status: -5i64 as u64
        })
    );
    let mut t = Mock {
        replies: Vec::new(),
        sent: Vec::new(),
    };
    assert_eq!(
        discover(None, &mut t, &mut [0u8; 8], PCI_ID),
        Err(Absent { cmd: 0, status: 0 })
    );
    let mut small = [0u8; 8];
    assert_eq!(
        discover(Some(l), &mut t, &mut small, PCI_ID),
        Err(Absent {
            cmd: gsp::CMD_GET_NVLINK_DEVICE_INFO,
            status: 0
        })
    );
    assert!(t.sent.is_empty());
}

/// Firmware without `enabledNvlpwMask` (A) gives none.
#[test]
fn nvlpw_mask_is_620_only() {
    let b = clock_reply(Layout::R620, LinkMask([0x5, 0]), false);
    assert_eq!(gsp::decode_enabled_nvlpw_mask(Layout::R620, &b), Some(0x5));
    let b = clock_reply(Layout::R580, LinkMask([0x5, 0]), false);
    assert_eq!(gsp::decode_enabled_nvlpw_mask(Layout::R580, &b), None);
}
