extern crate std;
use super::*;
use std::{vec, vec::Vec};

const LAYOUTS: [Layout; 2] = [Layout::R580, Layout::R620];

struct ResetProfile;
impl Drop for ResetProfile {
    fn drop(&mut self) {
        crate::profile::set_thread_override(None);
    }
}

fn table_size(abi: crate::rmapi::abi::Abi, cmd: u32) -> usize {
    crate::rmapi::server::control_info_in(abi, cmd)
        .unwrap()
        .param_size as usize
}

/// The sizes are those of the export tables: 580.178.04's `control_table.rs` and 620.85.02's profile.
#[test]
fn sizes_match_the_export_tables() {
    let expect = [
        (CMD_GET_NVLINK_DEVICE_INFO, 1056, 2136),
        (CMD_GET_IOCTRL_DEVICE_INFO, 32, 32),
        (CMD_ARE_LINKS_TRAINED, 72, 160),
        (CMD_GET_LINK_AND_CLOCK_INFO, 3616, 7728),
    ];
    for (cmd, a, b) in expect {
        assert_eq!(Layout::R580.param_bytes(cmd), a, "{cmd:#x}");
        assert_eq!(Layout::R620.param_bytes(cmd), b, "{cmd:#x}");
        assert_eq!(table_size(crate::rmapi::abi::Abi::R580, cmd), a, "{cmd:#x}");
    }
    let _reset = ResetProfile;
    crate::profile::set_thread_override(Some(Some(&crate::profile::v620_85_02::PROFILE)));
    for (cmd, _, b) in expect {
        assert_eq!(table_size(crate::rmapi::abi::Abi::Gmc, cmd), b, "{cmd:#x}");
    }
    assert_eq!(Layout::R580.param_bytes(0x2080_0a24), 0);
    assert_eq!(Layout::R580.max_param_bytes(), 3616);
    assert_eq!(Layout::R620.max_param_bytes(), 7728);
}

/// The layout follows the firmware: 580 without GMCAPI, else the profile's table; 615.71.09 has other sizes.
#[test]
fn layout_follows_the_booted_firmware() {
    assert_eq!(Layout::for_firmware(false), Some(Layout::R580));
    let _reset = ResetProfile;
    for profile in crate::profile::PROFILES {
        crate::profile::set_thread_override(Some(Some(profile)));
        let want = if profile.version.starts_with("615.") {
            None
        } else {
            Some(Layout::R620)
        };
        assert_eq!(
            Layout::for_firmware(true),
            want,
            "profile {}",
            profile.version
        );
        // the firmware decides, not the userspace interface the profile also selects
        assert_eq!(
            Layout::for_firmware(false),
            Some(Layout::R580),
            "profile {}",
            profile.version
        );
    }
}

/// Offsets as a C `offsetof` probe compiled from each tree's headers gives them.
#[test]
fn offsets_match_the_headers() {
    // ctrl2080internal.h A :4963 / B :5045 (GET_NVLINK_DEVICE_INFO_PARAMS); discoveredLinks at 16 in both
    // (an NvU64 in A, NV2080_CTRL_NVLINK_LINK_MASK in B: lenMasks 16, masks 24 and 32)
    assert_eq!(
        (
            R580.di_discovered,
            R580.di_ip_ver_nvlink,
            R580.di_max_supported_links
        ),
        (16, 24, 28)
    );
    assert_eq!(R580.di_link_info, 32);
    assert_eq!(
        (
            R620.di_discovered,
            R620.di_ip_ver_nvlink,
            R620.di_max_supported_links
        ),
        (16, 40, 44)
    );
    // B: linksPerSpigot 48, discoveredNvlpwMask 56, probeRequestTimeMs 80, linkStateChangeTimeMs 84
    assert_eq!(
        (R620.di_links_per_spigot, R620.di_link_info),
        (Some(48), 88)
    );
    assert_eq!(R580.di_links_per_spigot, None);
    // ARE_LINKS_TRAINED_PARAMS A :5049 (linkMask NvU32 0, bActiveOnly 4, bIsLinkActive 5) / B :5135
    // (linkMask LINK_MASK 0, bActiveOnly 24, bIsLinkActive 25)
    assert_eq!((R580.at_active_only, R580.at_is_active), (4, 5));
    assert_eq!((R620.at_active_only, R620.at_is_active), (24, 25));
    // GET_LINK_AND_CLOCK_INFO_PARAMS A :5163 (linkMask 0, links 8, nvlinkRefClkSpeedKHz 24, bSublinkStateInst 28,
    // linkInfo 32, stride 56) / B :5254 (enabledNvlpwMask 32, nvlinkRefClkSpeedKHz 40, bSublinkStateInst 44,
    // linkInfo 48, stride 60)
    assert_eq!(LC_LINKS, 8);
    assert_eq!(
        (
            R580.lc_ref_clk_khz,
            R580.lc_sublink_inst,
            R580.lc_link_info,
            R580.lc_stride
        ),
        (24, 28, 32, 56)
    );
    assert_eq!(
        (
            R620.lc_ref_clk_khz,
            R620.lc_sublink_inst,
            R620.lc_link_info,
            R620.lc_stride
        ),
        (40, 44, 48, 60)
    );
    // NV2080_CTRL_INTERNAL_NVLINK_MAX_ARR_SIZE A :4895 / B :4965; NV2080_CTRL_NVLINK_MAX_MASK_SIZE
    // (ctrl2080nvlink_common.h A :37, B :38)
    assert_eq!((R580.max_links, R580.mask_words), (64, 1));
    assert_eq!((R620.max_links, R620.mask_words), (128, 2));
    // DEVICE_LINK_VALUES A :4933 / B :5006: 16 B
    assert_eq!(DEVICE_LINK_BYTES, 16);
}

#[test]
fn link_mask_helpers() {
    let mut m = LinkMask::default();
    assert!(m.is_empty());
    m.set(3);
    m.set(70);
    m.set(200);
    assert_eq!(m, LinkMask([1 << 3, 1 << 6]));
    assert!(m.bit(3) && m.bit(70) && !m.bit(4) && !m.bit(200));
    assert_eq!(m.below(64), LinkMask([1 << 3, 0]));
    assert_eq!(m.below(4), LinkMask([1 << 3, 0]));
    assert_eq!(m.below(3), LinkMask::default());
    assert_eq!(m.below(128), m);
    assert_eq!(m.below(71), m);
    assert_eq!(m.below(70), LinkMask([1 << 3, 0]));
}

#[test]
fn requests_round_trip() {
    let mask = LinkMask([0xf | 1 << 40, 1 << 1]);
    for l in LAYOUTS {
        let mut b = vec![0xa5u8; l.max_param_bytes()];
        assert_eq!(
            encode_device_info(l, &mut b),
            Some(l.param_bytes(CMD_GET_NVLINK_DEVICE_INFO))
        );
        assert!(b[..l.param_bytes(CMD_GET_NVLINK_DEVICE_INFO)]
            .iter()
            .all(|&x| x == 0));

        let mut b = vec![0xa5u8; 64];
        assert_eq!(encode_ioctrl_info(2, &mut b), Some(32));
        assert_eq!(ioctrl_info_request(&b), Some(2));
        assert!(b[4..32].iter().all(|&x| x == 0));
        assert_eq!(b[32], 0xa5);

        let mut b = vec![0xa5u8; l.max_param_bytes()];
        let (n, sent) = encode_are_links_trained(l, mask, true, &mut b).unwrap();
        assert_eq!(n, l.param_bytes(CMD_ARE_LINKS_TRAINED));
        // A carries 32 links only
        let want = if l == Layout::R580 {
            LinkMask([0xf, 0])
        } else {
            mask
        };
        assert_eq!(sent, want);
        assert_eq!(are_links_trained_request(l, &b), Some((want, true)));

        let mut b = vec![0xa5u8; l.max_param_bytes()];
        assert_eq!(
            encode_link_and_clock(l, mask, &mut b),
            Some(l.param_bytes(CMD_GET_LINK_AND_CLOCK_INFO))
        );
        let want = if l == Layout::R580 {
            mask.below(64)
        } else {
            mask
        };
        assert_eq!(link_and_clock_request(l, &b), Some((want, true)));
        assert_eq!(le::u64(&b, 0), mask.0[0]);
    }
    // literal bytes of A and B
    let mut a = [0u8; 72];
    encode_are_links_trained(Layout::R580, LinkMask([0xf, 0]), false, &mut a).unwrap();
    assert_eq!(&a[..6], &[0xf, 0, 0, 0, 0, 0]);
    let mut b = [0u8; 160];
    encode_are_links_trained(Layout::R620, LinkMask([0xf, 0]), true, &mut b).unwrap();
    assert_eq!(
        (b[0], le::u64(&b, 8), le::u64(&b, 16), b[24]),
        (2, 0xf, 0, 1)
    );
    let mut c = vec![0u8; 3616];
    encode_link_and_clock(Layout::R580, LinkMask([0xf, 0]), &mut c).unwrap();
    assert_eq!(
        (le::u64(&c, 0), c[8], le::u64(&c, 16), c[28]),
        (0xf, 1, 0xf, 1)
    );
    let mut d = vec![0u8; 7728];
    encode_link_and_clock(Layout::R620, LinkMask([0xf, 0]), &mut d).unwrap();
    assert_eq!(
        (
            le::u64(&d, 0),
            d[8],
            le::u64(&d, 16),
            le::u64(&d, 24),
            d[44]
        ),
        (0xf, 2, 0xf, 0, 1)
    );
}

#[test]
fn short_buffers_are_refused() {
    for l in LAYOUTS {
        let mut b = vec![0u8; l.param_bytes(CMD_GET_NVLINK_DEVICE_INFO) - 1];
        assert_eq!(encode_device_info(l, &mut b), None);
        assert_eq!(decode_device_info(l, &b), None);
        assert_eq!(
            encode_are_links_trained(l, LinkMask([1, 0]), false, &mut b[..8]),
            None
        );
        assert_eq!(encode_link_and_clock(l, LinkMask([1, 0]), &mut b), None);
        assert_eq!(decode_device_link(l, &b, l.max_links()), None);
    }
    assert_eq!(encode_ioctrl_info(0, &mut [0u8; 31]), None);
    assert_eq!(decode_ioctrl_info(&[0u8; 31]), None);
}

// ---- replies at the header offsets, written independently of the decoders ----

fn device_reply(l: Layout, discovered: LinkMask, ioctrl_mask: u32, max_links: u32) -> Vec<u8> {
    let mut b = vec![0u8; l.param_bytes(CMD_GET_NVLINK_DEVICE_INFO)];
    le::idx::put_u32(&mut b, 0, ioctrl_mask);
    b[4] = 1; // ioctrlNumEntries
    le::idx::put_u32(&mut b, 8, 3); // ioctrlSize
    let (ip, max, link0) = match l {
        Layout::R580 => {
            le::idx::put_u64(&mut b, 16, discovered.0[0]);
            (24, 28, 32)
        }
        Layout::R620 => {
            b[16] = 2;
            le::idx::put_u64(&mut b, 24, discovered.0[0]);
            le::idx::put_u64(&mut b, 32, discovered.0[1]);
            le::idx::put_u32(&mut b, 48, 2); // linksPerSpigot
            (40, 44, 88)
        }
    };
    le::idx::put_u32(&mut b, ip, 5); // NVLINK_VERSION_3_0
    le::idx::put_u32(&mut b, max, max_links);
    for i in 0..max_links as usize {
        if discovered.bit(i) {
            let o = link0 + 16 * i;
            b[o] = 1;
            b[o + 1] = i as u8;
            le::idx::put_u32(&mut b, o + 4, 0);
            b[o + 8] = (i & !1) as u8;
            b[o + 9] = (i | 1) as u8;
            le::idx::put_u32(&mut b, o + 12, 0x0003_0000 + i as u32);
        }
    }
    b
}

fn ioctrl_reply(idx: u32) -> Vec<u8> {
    let mut b = vec![0u8; 32];
    for (off, v) in [
        (0, idx),
        (4, 0x33),
        (8, 0xf),
        (12, 0),
        (16, 0x40),
        (24, 0x0003_0001),
        (28, 0x0003_0002),
    ] {
        le::idx::put_u32(&mut b, off, v);
    }
    b[20] = 7;
    b
}

fn trained_reply(l: Layout, active: &[usize]) -> Vec<u8> {
    let mut b = vec![0u8; l.param_bytes(CMD_ARE_LINKS_TRAINED)];
    let base = if l == Layout::R580 { 5 } else { 25 };
    for &i in active {
        b[base + i] = 1;
    }
    b
}

/// A GA102 NV4 pair's links as the plan expects them before any training: safe mode, connected to a peer.
fn clock_reply(l: Layout, links: &[(usize, u32)]) -> Vec<u8> {
    let mut b = vec![0u8; l.param_bytes(CMD_GET_LINK_AND_CLOCK_INFO)];
    let (refclk, base, stride) = if l == Layout::R580 {
        (24, 32, 56)
    } else {
        (40, 48, 60)
    };
    le::idx::put_u32(&mut b, refclk, 156_250);
    for &(i, state) in links {
        let o = base + stride * i;
        b[o + 1] = 1; // bLinkConnectedToPeer
        b[o + 3] = 4; // subLinkWidth
        le::idx::put_u32(&mut b, o + 4, state);
        le::idx::put_u32(&mut b, o + 8, 6); // tx SAFE
        le::idx::put_u32(&mut b, o + 12, 6); // rx SAFE
        b[o + 16] = u8::from(i == 3);
        le::idx::put_u32(&mut b, o + 24, 50_000);
        le::idx::put_u32(&mut b, o + 28, 1_562);
        if l == Layout::R620 {
            le::idx::put_u32(&mut b, o + 56, 9);
        }
    }
    b
}

#[test]
fn replies_decode_at_the_header_offsets() {
    for l in LAYOUTS {
        let d = device_reply(l, LinkMask([0xf, 0]), 1, 4);
        let dev = decode_device_info(l, &d).unwrap();
        assert_eq!(
            dev,
            DeviceInfo {
                ioctrl_mask: 1,
                ioctrl_num_entries: 1,
                ioctrl_size: 3,
                discovered: LinkMask([0xf, 0]),
                ip_ver_nvlink: 5,
                max_supported_links: 4,
                links_per_spigot: if l == Layout::R620 { 2 } else { 0 },
            }
        );
        assert_eq!(
            decode_device_link(l, &d, 3),
            Some(DeviceLink {
                valid: true,
                link_id: 3,
                ioctrl_id: 0,
                pll_master_link_id: 2,
                pll_slave_link_id: 3,
                ip_ver_dlpl: 0x0003_0003,
            })
        );
        assert!(!decode_device_link(l, &d, 4).unwrap().valid);

        let t = trained_reply(l, &[1, 2, 9]);
        assert_eq!(
            decode_links_trained(l, &t, LinkMask([0xf, 0])),
            Some(LinkMask([0b0110, 0]))
        );

        let c = clock_reply(l, &[(0, 2), (3, 3)]);
        assert_eq!(decode_ref_clk_khz(l, &c), Some(156_250));
        let link3 = decode_link_clock(l, &c, 3).unwrap();
        assert_eq!(
            (
                link3.link_state,
                link3.tx_sublink_state,
                link3.rx_sublink_state,
                link3.sublink_width
            ),
            (3, 6, 6, 4)
        );
        assert_eq!(
            (link3.line_rate_mbps, link3.link_clock_mhz),
            (50_000, 1_562)
        );
        assert_eq!(link3.flags(), 0b1010);
        assert_eq!(link3.nvlpw_idx, if l == Layout::R620 { 9 } else { 0 });
        assert_eq!(decode_link_clock(l, &c, 1).unwrap(), LinkClock::default());
    }
    // B's discoveredLinks honours lenMasks
    let mut d = device_reply(Layout::R620, LinkMask([0xf, 0x3]), 1, 4);
    assert_eq!(
        decode_device_info(Layout::R620, &d).unwrap().discovered,
        LinkMask([0xf, 0x3])
    );
    d[16] = 1;
    assert_eq!(
        decode_device_info(Layout::R620, &d).unwrap().discovered,
        LinkMask([0xf, 0])
    );
    let io = decode_ioctrl_info(&ioctrl_reply(0)).unwrap();
    assert_eq!(
        (
            io.public_id,
            io.local_discovered_links,
            io.discovery_size,
            io.num_devices
        ),
        (0x33, 0xf, 0x40, 7)
    );
    assert_eq!(
        (io.ip_ver_ioctrl, io.ip_ver_minion),
        (0x0003_0001, 0x0003_0002)
    );
}

#[test]
fn mode_parses_the_parameter() {
    for v in [&b""[..], b"off", b"0", b" off\n"] {
        assert_eq!(Mode::parse(v), Some(Mode::Off), "{v:?}");
    }
    assert_eq!(Mode::parse(b"probe"), Some(Mode::Probe));
    assert_eq!(Mode::parse(b"probe\n"), Some(Mode::Probe));
    assert_eq!(Mode::parse(b"status"), Some(Mode::Status));
    assert_eq!(Mode::parse(b" status\n"), Some(Mode::Status));
    for v in [
        &b"1"[..],
        b"on",
        b"Probe",
        b"train",
        b"Status",
        b"probe,status",
    ] {
        assert_eq!(Mode::parse(v), None, "{v:?}");
    }
}

// ---- the probe against a recorded transport ----

enum Reply {
    Ok(Vec<u8>),
    Status(u32),
    Short,
    Transport(i32),
}

struct Mock {
    layout: Layout,
    replies: Vec<Reply>,
    sent: Vec<(u32, Vec<u8>)>,
}

impl ProbeTransport for Mock {
    fn control(&mut self, cmd: u32, params: &mut [u8]) -> Result<(u32, bool), i32> {
        assert!(is_probe_command(cmd), "{cmd:#x}");
        assert_eq!(params.len(), self.layout.param_bytes(cmd), "{cmd:#x}");
        self.sent.push((cmd, params.to_vec()));
        match self.replies.remove(0) {
            Reply::Ok(b) => {
                assert_eq!(b.len(), params.len());
                params.copy_from_slice(&b);
                Ok((0, true))
            }
            Reply::Status(s) => Ok((s, false)),
            Reply::Short => Ok((0, false)),
            Reply::Transport(e) => Err(e),
        }
    }
}

#[derive(Default)]
struct Lines(Vec<(&'static [u8], [u64; 4])>);

impl ProbeLog for Lines {
    fn note(&mut self, what: &'static [u8], a: u64, b: u64, c: u64, d: u64) {
        assert_eq!(what.last(), Some(&0), "NUL-terminated");
        assert!(what.starts_with(b"nvlink probe: "));
        self.0.push((what, [a, b, c, d]));
    }
}

impl Lines {
    fn find(&self, prefix: &[u8]) -> Vec<[u64; 4]> {
        self.0
            .iter()
            .filter(|(w, _)| w.starts_with(prefix))
            .map(|(_, v)| *v)
            .collect()
    }
}

fn run(layout: Layout, replies: Vec<Reply>) -> (ProbeReport, Mock, Lines) {
    let mut t = Mock {
        layout,
        replies,
        sent: Vec::new(),
    };
    let mut log = Lines::default();
    let mut scratch = vec![0u8; layout.max_param_bytes()];
    let r = run_probe(Some(layout), &mut t, &mut scratch, &mut log);
    assert!(t.replies.is_empty(), "every recorded reply was asked for");
    (r, t, log)
}

fn cmds(m: &Mock) -> Vec<u32> {
    m.sent.iter().map(|(c, _)| *c).collect()
}

/// A GA102 with an NV4 bridge, untrained: 4 links, one IOCTRL, links in safe mode and connected to a peer.
#[test]
fn probe_sends_the_four_reads_in_stock_order_and_decodes_them() {
    for l in LAYOUTS {
        let (r, m, log) = run(
            l,
            vec![
                Reply::Ok(device_reply(l, LinkMask([0xf, 0]), 1, 4)),
                Reply::Ok(ioctrl_reply(0)),
                Reply::Ok(trained_reply(l, &[])),
                Reply::Ok(clock_reply(l, &[(0, 2), (1, 2), (2, 2), (3, 2)])),
            ],
        );
        assert_eq!(cmds(&m), PROBE_COMMANDS.to_vec());
        // the requests: ioctrlIdx 0, the discovered links, bActiveOnly 0, bSublinkStateInst 1
        assert_eq!(ioctrl_info_request(&m.sent[1].1), Some(0));
        assert_eq!(
            are_links_trained_request(l, &m.sent[2].1),
            Some((LinkMask([0xf, 0]), false))
        );
        assert_eq!(
            link_and_clock_request(l, &m.sent[3].1),
            Some((LinkMask([0xf, 0]), true))
        );
        assert_eq!((r.sent, r.failed, r.transport_error), (4, 0, false));
        assert_eq!(r.layout, Some(l));
        assert!(r.device_answered && r.trained_answered);
        assert_eq!((r.discovered, r.trained), (0xf, 0));
        assert_eq!((r.active, r.peer, r.sysmem), (0, 0xf, 0));

        assert_eq!(
            log.find(b"nvlink probe: read-only"),
            vec![[l.log_id(), 0, 0, 0]]
        );
        assert_eq!(
            log.find(b"nvlink probe: device (ioctrlMask"),
            vec![[1, 0xf, 5, 4]]
        );
        assert_eq!(log.find(b"nvlink probe: link (index").len(), 4);
        assert_eq!(
            log.find(b"nvlink probe: link (index")[3],
            [3, 3, 2 | 3 << 8, 0x0003_0003]
        );
        assert_eq!(
            log.find(b"nvlink probe: IOCTRL"),
            vec![[
                7 << 8 | 0x40 << 32,
                0x33,
                0xf,
                0x0003_0001 | 0x0003_0002 << 32
            ]]
        );
        assert_eq!(
            log.find(b"nvlink probe: links trained"),
            vec![[0xf, 0, 0, 0]]
        );
        assert_eq!(
            log.find(b"nvlink probe: link and clock"),
            vec![[156_250, 0, 0, 0]]
        );
        let states = log.find(b"nvlink probe: link state");
        assert_eq!(states.len(), 4);
        assert_eq!(
            states[0],
            [0, 2, 6 | 6 << 8 | 4 << 16 | 2 << 24, 50_000 | 1_562 << 32]
        );
        assert_eq!(states[3][2] >> 24, 0b1010);
        assert_eq!(log.find(b"nvlink probe: done"), vec![[4, 0, 0, 0xf]]);
        assert!(log.find(b"nvlink probe: control failed").is_empty());
    }
}

#[test]
fn trained_links_are_reported_active() {
    let l = Layout::R580;
    let (r, _, log) = run(
        l,
        vec![
            Reply::Ok(device_reply(l, LinkMask([0xf, 0]), 1, 4)),
            Reply::Ok(ioctrl_reply(0)),
            Reply::Ok(trained_reply(l, &[0, 1, 2, 3])),
            Reply::Ok(clock_reply(l, &[(0, 3), (1, 3), (2, 3), (3, 3)])),
        ],
    );
    assert_eq!((r.trained_answered, r.trained, r.active), (true, 0xf, 0xf));
    assert_eq!(log.find(b"nvlink probe: done"), vec![[4, 0, 0xf, 0xf]]);
}

/// Stock treats a failed discovery as KernelNvlink absent: nothing else is asked.
#[test]
fn failed_discovery_stops_after_one_control() {
    for reply in [
        Reply::Status(NV_ERR_NOT_SUPPORTED),
        Reply::Short,
        Reply::Transport(-110),
    ] {
        let (r, m, log) = run(Layout::R580, vec![reply]);
        assert_eq!(cmds(&m), vec![CMD_GET_NVLINK_DEVICE_INFO]);
        assert_eq!((r.sent, r.failed), (1, 1));
        assert!(!r.device_answered);
        assert_eq!(log.find(b"nvlink probe: no NVLink device info").len(), 1);
        assert_eq!(log.find(b"nvlink probe: done"), vec![[1, 1, 0, 0]]);
    }
    let (_, _, log) = run(Layout::R580, vec![Reply::Status(NV_ERR_NOT_SUPPORTED)]);
    assert_eq!(
        log.find(b"nvlink probe: control failed"),
        vec![[u64::from(CMD_GET_NVLINK_DEVICE_INFO), 0x56, 1, 0]]
    );
}

#[test]
fn no_discovered_link_stops_after_the_ioctrls() {
    let l = Layout::R620;
    let (r, m, log) = run(
        l,
        vec![
            Reply::Ok(device_reply(l, LinkMask::default(), 1, 4)),
            Reply::Ok(ioctrl_reply(0)),
        ],
    );
    assert_eq!(
        cmds(&m),
        vec![CMD_GET_NVLINK_DEVICE_INFO, CMD_GET_IOCTRL_DEVICE_INFO]
    );
    assert!(!r.trained_answered);
    assert_eq!(log.find(b"nvlink probe: no link discovered").len(), 1);
}

/// A refused IOCTRL query is a failed discovery (`knvlinkIsPresent_IMPL`): the probe ends there.
#[test]
fn an_ioctrl_refusal_ends_the_probe() {
    let l = Layout::R580;
    let (r, m, log) = run(
        l,
        vec![
            Reply::Ok(device_reply(l, LinkMask([0xf, 0]), 0b101, 4)),
            Reply::Status(0x1f),
        ],
    );
    assert_eq!(
        cmds(&m),
        vec![CMD_GET_NVLINK_DEVICE_INFO, CMD_GET_IOCTRL_DEVICE_INFO]
    );
    assert_eq!((r.sent, r.failed, r.transport_error), (2, 1, false));
    assert!(!r.trained_answered);
    assert_eq!(log.find(b"nvlink probe: done"), vec![[2, 1, 0, 0]]);
}

/// An RM error after discovery is logged and the next read is still sent.
#[test]
fn later_failures_are_logged_and_the_probe_goes_on() {
    let l = Layout::R580;
    let (r, m, log) = run(
        l,
        vec![
            Reply::Ok(device_reply(l, LinkMask([0xf, 0]), 0b101, 4)),
            Reply::Ok(ioctrl_reply(0)),
            Reply::Ok(ioctrl_reply(2)),
            Reply::Status(0x1f),
            Reply::Status(0x1f),
        ],
    );
    assert_eq!(
        cmds(&m),
        vec![
            CMD_GET_NVLINK_DEVICE_INFO,
            CMD_GET_IOCTRL_DEVICE_INFO,
            CMD_GET_IOCTRL_DEVICE_INFO,
            CMD_ARE_LINKS_TRAINED,
            CMD_GET_LINK_AND_CLOCK_INFO,
        ]
    );
    assert_eq!(ioctrl_info_request(&m.sent[2].1), Some(2));
    assert_eq!((r.sent, r.failed, r.transport_error), (5, 2, false));
    assert!(!r.trained_answered);
    assert_eq!(log.find(b"nvlink probe: control failed").len(), 2);
    assert_eq!(log.find(b"nvlink probe: done"), vec![[5, 2, 0, 0]]);
}

#[test]
fn a_transport_error_stops_the_probe() {
    let l = Layout::R580;
    let (r, m, log) = run(
        l,
        vec![
            Reply::Ok(device_reply(l, LinkMask([0xf, 0]), 1, 4)),
            Reply::Ok(ioctrl_reply(0)),
            Reply::Transport(-5),
        ],
    );
    assert_eq!(cmds(&m), PROBE_COMMANDS[..3].to_vec());
    assert!(r.transport_error);
    assert_eq!(
        log.find(b"nvlink probe: transport error"),
        vec![[u64::from(CMD_ARE_LINKS_TRAINED), (-5i64) as u64, 0, 0]]
    );
}

/// IOCTRLs beyond stock's three are named in the log and not asked about.
#[test]
fn ioctrls_above_three_are_not_asked() {
    let l = Layout::R580;
    let (_, m, log) = run(
        l,
        vec![
            Reply::Ok(device_reply(l, LinkMask::default(), 0b1001, 4)),
            Reply::Ok(ioctrl_reply(0)),
        ],
    );
    assert_eq!(
        cmds(&m),
        vec![CMD_GET_NVLINK_DEVICE_INFO, CMD_GET_IOCTRL_DEVICE_INFO]
    );
    assert_eq!(
        log.find(b"nvlink probe: IOCTRLs above"),
        vec![[0b1001, 0, 0, 0]]
    );
}

/// Links above 32 exist only in B's ARE_LINKS_TRAINED mask; A's asks the low 32 as stock does.
#[test]
fn are_links_trained_mask_follows_the_layout() {
    for l in LAYOUTS {
        let disc = LinkMask([0xf | 1 << 40, 0]);
        let (r, m, _) = run(
            l,
            vec![
                Reply::Ok(device_reply(l, disc, 0, 64)),
                Reply::Ok(trained_reply(l, &[])),
                Reply::Ok(clock_reply(l, &[])),
            ],
        );
        let want = if l == Layout::R580 {
            LinkMask([0xf, 0])
        } else {
            disc
        };
        assert_eq!(r.trained_asked, want.0[0]);
        assert_eq!(are_links_trained_request(l, &m.sent[1].1).unwrap().0, want);
        assert_eq!(link_and_clock_request(l, &m.sent[2].1).unwrap().0, disc);
    }
}

#[test]
fn nothing_is_sent_without_a_layout_or_room() {
    let mut t = Mock {
        layout: Layout::R580,
        replies: Vec::new(),
        sent: Vec::new(),
    };
    let mut log = Lines::default();
    let mut scratch = vec![0u8; 8000];
    let r = run_probe(None, &mut t, &mut scratch, &mut log);
    assert_eq!((r.sent, r.layout), (0, None));
    assert_eq!(log.find(b"nvlink probe: this GSP-RM release").len(), 1);
    let r = run_probe(Some(Layout::R620), &mut t, &mut scratch[..7727], &mut log);
    assert_eq!(r.sent, 0);
    assert_eq!(log.find(b"nvlink probe: no room"), vec![[7727, 7728, 0, 0]]);
    assert!(t.sent.is_empty());
}
