//! The read-only internal NVLink controls stock's CPU-RM sends to GSP-RM, in the 580.178.04 and 620.85.02 layouts,
//! and the opt-in probe (`ga10x_nvlink=probe`) that sends them after GSP-RM is up and logs what it answers.
//!
//! Stock sends every one of them through `knvlinkExecGspRmRpc` (`kernel_nvlink.c` 580.178.04 :2635, 620.85.02 :3958):
//! a control on GSP-RM's internal client and subdevice. The layouts are those of `ctrl2080internal.h` and
//! `ctrl2080nvlink_common.h` (A = open-gpu-kernel-modules 580.178.04, B = 620.85.02; each offset was checked with a C
//! `offsetof` probe compiled from the tree's own headers):
//!
//! | Control | A | B |
//! |---|---|---|
//! | `GET_NVLINK_DEVICE_INFO` `0x20800a87` | 1056 B, `ctrl2080internal.h:4963` | 2136 B, `:5045` |
//! | `GET_IOCTRL_DEVICE_INFO` `0x20800a8e` | 32 B, `:5003` | 32 B, `:5089` |
//! | `ARE_LINKS_TRAINED` `0x20800a90` | 72 B, `:5049` | 160 B, `:5135` |
//! | `GET_LINK_AND_CLOCK_INFO` `0x20800a93` | 3616 B, `:5163` | 7728 B, `:5254` |
//!
//! B widened the link arrays from 64 to 128 (`NV2080_CTRL_INTERNAL_NVLINK_MAX_ARR_SIZE`, A `:4895`, B `:4965`) and
//! `NV2080_CTRL_NVLINK_LINK_MASK` from one word to two (`ctrl2080nvlink_common.h` A :37-42, B :38-43). Which layout
//! applies follows the GSP-RM firmware that was booted, not the caller's userspace release ([`Layout::for_firmware`]).
//!
//! None of these controls changes state in GSP-RM by its stock use (the handlers themselves are inside the GSP-RM
//! firmware, which has no source):
//! - `0x20800a87` and `0x20800a8e` are the discovery queries of `knvlinkIsPresent_IMPL` (`kernel_nvlinkstate.c` A
//!   :257-279), which copies their answers into CPU-RM's own state (`knvlinkCopyNvlinkDeviceInfo_IMPL`,
//!   `kernel_nvlink.c` A :1803-1858; `knvlinkCopyIoctrlDeviceInfo_IMPL`, :1870-1915). All fields but `ioctrlIdx` are
//!   `[Out]` (`ctrl2080internal.h` A :4943-4960, :4983-4999).
//! - `0x20800a90` is the check stock makes before and after training (`kernel_nvlinkcorelibtrain.c` A :695/:780) and
//!   in `knvlinkDetectNvswitchProxy_IMPL` (`kernel_nvlink.c` A :1360-1380, `bActiveOnly = NV_FALSE`); `linkMask` and
//!   `bActiveOnly` are `[In]`, `bIsLinkActive` is `[Out]` (`ctrl2080internal.h` A :5038-5047).
//! - `0x20800a93` is what `GET_NVLINK_STATUS` (`subdeviceCtrlCmdBusGetNvlinkStatus_IMPL`, `common_nvlinkapi.c` A
//!   :726, the control behind `nvidia-smi nvlink -s`) sends for the link state and clocks (A :922-934, with
//!   `bSublinkStateInst = NV_TRUE`); `linkMask` is `[In]`, the rest `[Out]` (`ctrl2080internal.h` A :5152-5162).

use crate::le;

/// `NV2080_CTRL_CMD_INTERNAL_NVLINK_GET_NVLINK_DEVICE_INFO` (`ctrl2080internal.h` A :4973, B :5059).
pub const CMD_GET_NVLINK_DEVICE_INFO: u32 = 0x2080_0a87;
/// `NV2080_CTRL_CMD_INTERNAL_NVLINK_GET_IOCTRL_DEVICE_INFO` (A :5013, B :5099).
pub const CMD_GET_IOCTRL_DEVICE_INFO: u32 = 0x2080_0a8e;
/// `NV2080_CTRL_CMD_INTERNAL_NVLINK_ARE_LINKS_TRAINED` (A :5055, B :5141).
pub const CMD_ARE_LINKS_TRAINED: u32 = 0x2080_0a90;
/// `NV2080_CTRL_CMD_INTERNAL_NVLINK_GET_LINK_AND_CLOCK_INFO` (A :5171, B :5263).
pub const CMD_GET_LINK_AND_CLOCK_INFO: u32 = 0x2080_0a93;

/// The only controls the probe sends, in its order.
pub const PROBE_COMMANDS: [u32; 4] = [
    CMD_GET_NVLINK_DEVICE_INFO,
    CMD_GET_IOCTRL_DEVICE_INFO,
    CMD_ARE_LINKS_TRAINED,
    CMD_GET_LINK_AND_CLOCK_INFO,
];

/// Whether `cmd` is one of [`PROBE_COMMANDS`]: the probe's transport refuses every other control.
pub fn is_probe_command(cmd: u32) -> bool {
    PROBE_COMMANDS.contains(&cmd)
}

/// `NV2080_CTRL_INTERNAL_NVLINK_GET_IOCTRL_DEVICE_INFO_PARAMS`: 32 B in A and B.
pub const IOCTRL_INFO_BYTES: usize = 32;
/// `NVLINK_MAX_IOCTRLS_SW` (`generated/g_kernel_nvlink_nvoc.h` A :102, B :111): the IOCTRLs stock keeps a
/// `KernelIoctrl` for, so the most it asks `0x20800a8e` about.
pub const MAX_IOCTRLS: u32 = 3;
/// `NV2080_CTRL_NVLINK_STATUS_LINK_STATE_ACTIVE` (`ctrl2080nvlink.h` A :354; same value in B).
pub const LINK_STATE_ACTIVE: u32 = 3;
/// `NV_ERR_NOT_SUPPORTED`: what GSP-RM answers when NVLink is unavailable (`kernel_nvlink.c` A :1825-1829).
pub const NV_ERR_NOT_SUPPORTED: u32 = 0x56;

/// The layout of the internal NVLink controls in one GSP-RM release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// 580.178.04 (and the other 580 GSP-RM releases nvdriver boots, whose RM interface is 580.178.04's).
    R580,
    /// 620.85.02 (and the GMCAPI profiles whose export table has the same sizes for all four controls).
    R620,
}

/// Field offsets that differ between the layouts. Everything else (`DEVICE_LINK_VALUES`, the IOCTRL block and the
/// first 56 B of `GET_LINK_AND_CLOCK_VALUES`) is the same in A and B.
struct Offsets {
    /// `NV2080_CTRL_INTERNAL_NVLINK_MAX_ARR_SIZE`.
    max_links: usize,
    /// Words in `NV2080_CTRL_NVLINK_LINK_MASK.masks` (`NV2080_CTRL_NVLINK_MAX_MASK_SIZE`).
    mask_words: usize,
    di_bytes: usize,
    /// `discoveredLinks`: a plain `NvU64` in A, a `NV2080_CTRL_NVLINK_LINK_MASK` in B.
    di_discovered: usize,
    di_ip_ver_nvlink: usize,
    di_max_supported_links: usize,
    /// `linksPerSpigot` (B only).
    di_links_per_spigot: Option<usize>,
    di_link_info: usize,
    at_bytes: usize,
    at_active_only: usize,
    at_is_active: usize,
    lc_bytes: usize,
    lc_ref_clk_khz: usize,
    lc_sublink_inst: usize,
    lc_link_info: usize,
    lc_stride: usize,
}

/// A (580.178.04).
const R580: Offsets = Offsets {
    max_links: 64,
    mask_words: 1,
    di_bytes: 1056,
    di_discovered: 16,
    di_ip_ver_nvlink: 24,
    di_max_supported_links: 28,
    di_links_per_spigot: None,
    di_link_info: 32,
    at_bytes: 72,
    at_active_only: 4,
    at_is_active: 5,
    lc_bytes: 3616,
    lc_ref_clk_khz: 24,
    lc_sublink_inst: 28,
    lc_link_info: 32,
    lc_stride: 56,
};

/// B (620.85.02).
const R620: Offsets = Offsets {
    max_links: 128,
    mask_words: 2,
    di_bytes: 2136,
    di_discovered: 16,
    di_ip_ver_nvlink: 40,
    di_max_supported_links: 44,
    di_links_per_spigot: Some(48),
    di_link_info: 88,
    at_bytes: 160,
    at_active_only: 24,
    at_is_active: 25,
    lc_bytes: 7728,
    lc_ref_clk_khz: 40,
    lc_sublink_inst: 44,
    lc_link_info: 48,
    lc_stride: 60,
};

/// `NV2080_CTRL_INTERNAL_NVLINK_DEVICE_LINK_VALUES`: 16 B in A and B.
const DEVICE_LINK_BYTES: usize = 16;
/// `GET_LINK_AND_CLOCK_INFO_PARAMS.links`: the `NV2080_CTRL_NVLINK_LINK_MASK` after the `NvU64` `linkMask`.
const LC_LINKS: usize = 8;

// The arrays end each block, as the headers have them.
const _: () = {
    let mut i = 0;
    while i < 2 {
        let o = if i == 0 { &R580 } else { &R620 };
        assert!(o.di_link_info + o.max_links * DEVICE_LINK_BYTES == o.di_bytes);
        assert!((o.at_is_active + o.max_links).next_multiple_of(8) == o.at_bytes);
        assert!(o.lc_link_info + o.max_links * o.lc_stride == o.lc_bytes);
        i += 1;
    }
};

impl Layout {
    const fn offsets(self) -> &'static Offsets {
        match self {
            Layout::R580 => &R580,
            Layout::R620 => &R620,
        }
    }

    /// The parameter size of `cmd` in this layout; 0 for a control the probe does not send.
    pub const fn param_bytes(self, cmd: u32) -> usize {
        let o = self.offsets();
        match cmd {
            CMD_GET_NVLINK_DEVICE_INFO => o.di_bytes,
            CMD_GET_IOCTRL_DEVICE_INFO => IOCTRL_INFO_BYTES,
            CMD_ARE_LINKS_TRAINED => o.at_bytes,
            CMD_GET_LINK_AND_CLOCK_INFO => o.lc_bytes,
            _ => 0,
        }
    }

    /// The largest parameter block of the probe's controls: the scratch buffer [`run_probe`] needs.
    pub const fn max_param_bytes(self) -> usize {
        self.offsets().lc_bytes
    }

    /// `NV2080_CTRL_INTERNAL_NVLINK_MAX_ARR_SIZE`: 64 in A, 128 in B.
    pub const fn max_links(self) -> usize {
        self.offsets().max_links
    }

    /// The layout of the GSP-RM firmware that was booted: 580 (`gmc == false`; any 580 GSP-RM nvdriver boots has
    /// 580.178.04's RM interface) or the active GMCAPI profile's. The sizes the firmware's own export table gives the
    /// four controls must all be a known layout's; a release with other sizes (615.71.09: 1072, 32, 88, 3880) has no
    /// verified layout and gets `None`.
    pub fn for_firmware(gmc: bool) -> Option<Layout> {
        let abi = if gmc {
            crate::rmapi::abi::Abi::Gmc
        } else {
            crate::rmapi::abi::Abi::R580
        };
        let size =
            |cmd| crate::rmapi::server::control_info_in(abi, cmd).map(|m| m.param_size as usize);
        [Layout::R580, Layout::R620].into_iter().find(|l| {
            PROBE_COMMANDS
                .iter()
                .all(|&c| size(c) == Some(l.param_bytes(c)))
        })
    }

    /// 0 for A, 1 for B, as the probe logs it.
    pub const fn log_id(self) -> u64 {
        match self {
            Layout::R580 => 0,
            Layout::R620 => 1,
        }
    }
}

/// A link mask of up to 128 links (`NV2080_CTRL_NVLINK_LINK_MASK` in B; A uses word 0 only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkMask(pub [u64; 2]);

impl LinkMask {
    pub const fn bit(&self, i: usize) -> bool {
        i < 128 && (self.0[i / 64] >> (i % 64)) & 1 != 0
    }

    pub fn set(&mut self, i: usize) {
        if i < 128 {
            self.0[i / 64] |= 1 << (i % 64);
        }
    }

    pub const fn is_empty(&self) -> bool {
        self.0[0] == 0 && self.0[1] == 0
    }

    /// The links below `n`.
    pub const fn below(self, n: usize) -> LinkMask {
        let lo = if n >= 64 { u64::MAX } else { (1u64 << n) - 1 };
        let hi = if n >= 128 {
            u64::MAX
        } else if n <= 64 {
            0
        } else {
            (1u64 << (n - 64)) - 1
        };
        LinkMask([self.0[0] & lo, self.0[1] & hi])
    }
}

/// Writes a `NV2080_CTRL_NVLINK_LINK_MASK` at `off`: `lenMasks` then the words at `off + 8`, as stock's
/// `convertBitVectorToLinkMasks` fills it (`common_nvlinkapi.c` A :1066-1074: `lenMasks` = the array's length).
/// Writes `lenMasks` (an `NvU32`) whole and the first `words` words; other bytes are left as they are.
pub(super) fn put_link_mask(out: &mut [u8], off: usize, words: usize, mask: LinkMask) {
    le::idx::put_u32(out, off, words as u32);
    for (w, &word) in mask.0.iter().enumerate().take(words) {
        le::idx::put_u64(out, off + 8 + 8 * w, word);
    }
}

/// Reads a `NV2080_CTRL_NVLINK_LINK_MASK` at `off`: only the words `lenMasks` says are there.
fn link_mask(buf: &[u8], off: usize, words: usize) -> LinkMask {
    let n = usize::from(buf.get(off).copied().unwrap_or(0)).min(words);
    let mut m = LinkMask::default();
    for (w, word) in m.0.iter_mut().enumerate().take(n) {
        *word = le::u64(buf, off + 8 + 8 * w);
    }
    m
}

fn flag(buf: &[u8], off: usize) -> bool {
    buf.get(off).is_some_and(|&b| b != 0)
}

fn byte(buf: &[u8], off: usize) -> u8 {
    buf.get(off).copied().unwrap_or(0)
}

/// `GET_NVLINK_DEVICE_INFO` (`0x20800a87`): no input (stock zeroes it, `kernel_nvlink.c` A :1819). Zeroes `out`
/// (at least [`Layout::param_bytes`] long) and gives the parameter size.
pub fn encode_device_info(layout: Layout, out: &mut [u8]) -> Option<usize> {
    let n = layout.offsets().di_bytes;
    le::idx::zero(out.get_mut(..n)?);
    Some(n)
}

/// The scalar part of a `GET_NVLINK_DEVICE_INFO` answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    pub ioctrl_mask: u32,
    pub ioctrl_num_entries: u8,
    pub ioctrl_size: u32,
    pub discovered: LinkMask,
    /// `NV2080_CTRL_NVLINK_CAPS_NVLINK_VERSION_*` (`ctrl2080nvlink.h` A :142-149; 5 is NVLink 3.0), as stock
    /// compares it (`common_nvlinkapi.c` A :485-516).
    pub ip_ver_nvlink: u32,
    pub max_supported_links: u32,
    /// B only; 0 in A.
    pub links_per_spigot: u32,
}

pub fn decode_device_info(layout: Layout, buf: &[u8]) -> Option<DeviceInfo> {
    let o = layout.offsets();
    let b = buf.get(..o.di_bytes)?;
    let discovered = match layout {
        Layout::R580 => LinkMask([le::u64(b, o.di_discovered), 0]),
        Layout::R620 => link_mask(b, o.di_discovered, o.mask_words),
    };
    Some(DeviceInfo {
        ioctrl_mask: le::u32(b, 0),
        ioctrl_num_entries: byte(b, 4),
        ioctrl_size: le::u32(b, 8),
        discovered,
        ip_ver_nvlink: le::u32(b, o.di_ip_ver_nvlink),
        max_supported_links: le::u32(b, o.di_max_supported_links),
        links_per_spigot: o.di_links_per_spigot.map_or(0, |off| le::u32(b, off)),
    })
}

/// One `NV2080_CTRL_INTERNAL_NVLINK_DEVICE_LINK_VALUES` (`ctrl2080internal.h` A :4933, B :5006).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceLink {
    pub valid: bool,
    pub link_id: u8,
    pub ioctrl_id: u32,
    pub pll_master_link_id: u8,
    pub pll_slave_link_id: u8,
    pub ip_ver_dlpl: u32,
}

/// `linkInfo[i]` of a `GET_NVLINK_DEVICE_INFO` answer.
pub fn decode_device_link(layout: Layout, buf: &[u8], i: usize) -> Option<DeviceLink> {
    let o = layout.offsets();
    if i >= o.max_links {
        return None;
    }
    let off = o.di_link_info + i * DEVICE_LINK_BYTES;
    let b = buf.get(off..off + DEVICE_LINK_BYTES)?;
    Some(DeviceLink {
        valid: flag(b, 0),
        link_id: byte(b, 1),
        ioctrl_id: le::u32(b, 4),
        pll_master_link_id: byte(b, 8),
        pll_slave_link_id: byte(b, 9),
        ip_ver_dlpl: le::u32(b, 12),
    })
}

/// `GET_IOCTRL_DEVICE_INFO` (`0x20800a8e`) for IOCTRL `idx` (`kernel_nvlink.c` A :1884-1886); the same in A and B.
pub fn encode_ioctrl_info(idx: u32, out: &mut [u8]) -> Option<usize> {
    let b = out.get_mut(..IOCTRL_INFO_BYTES)?;
    le::idx::zero(b);
    le::idx::put_u32(b, 0, idx);
    Some(IOCTRL_INFO_BYTES)
}

/// The IOCTRL a `GET_IOCTRL_DEVICE_INFO` request names.
pub fn ioctrl_info_request(buf: &[u8]) -> Option<u32> {
    Some(le::u32(buf.get(..IOCTRL_INFO_BYTES)?, 0))
}

/// A `GET_IOCTRL_DEVICE_INFO` answer (`ctrl2080internal.h` A :5003, B :5089).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IoctrlInfo {
    pub ioctrl_idx: u32,
    pub public_id: u32,
    pub local_discovered_links: u32,
    pub local_global_link_offset: u32,
    pub discovery_size: u32,
    pub num_devices: u8,
    pub ip_ver_ioctrl: u32,
    pub ip_ver_minion: u32,
}

pub fn decode_ioctrl_info(buf: &[u8]) -> Option<IoctrlInfo> {
    let b = buf.get(..IOCTRL_INFO_BYTES)?;
    Some(IoctrlInfo {
        ioctrl_idx: le::u32(b, 0),
        public_id: le::u32(b, 4),
        local_discovered_links: le::u32(b, 8),
        local_global_link_offset: le::u32(b, 12),
        discovery_size: le::u32(b, 16),
        num_devices: byte(b, 20),
        ip_ver_ioctrl: le::u32(b, 24),
        ip_ver_minion: le::u32(b, 28),
    })
}

/// `ARE_LINKS_TRAINED` (`0x20800a90`) for `mask`: in A `linkMask` is an `NvU32` (stock passes the low 32 links,
/// `KNVLINK_GET_MASK(..., 32)`, `kernel_nvlink.c` A :1363), in B a `NV2080_CTRL_NVLINK_LINK_MASK` (B :1488-1497).
/// Gives the parameter size and the mask that was actually sent.
pub fn encode_are_links_trained(
    layout: Layout,
    mask: LinkMask,
    active_only: bool,
    out: &mut [u8],
) -> Option<(usize, LinkMask)> {
    let o = layout.offsets();
    let b = out.get_mut(..o.at_bytes)?;
    le::idx::zero(b);
    let sent = match layout {
        Layout::R580 => {
            let m = mask.below(32);
            le::idx::put_u32(b, 0, m.0[0] as u32);
            m
        }
        Layout::R620 => {
            put_link_mask(b, 0, o.mask_words, mask);
            mask
        }
    };
    b[o.at_active_only] = u8::from(active_only);
    Some((o.at_bytes, sent))
}

/// `(linkMask, bActiveOnly)` of an `ARE_LINKS_TRAINED` request.
pub fn are_links_trained_request(layout: Layout, buf: &[u8]) -> Option<(LinkMask, bool)> {
    let o = layout.offsets();
    let b = buf.get(..o.at_bytes)?;
    let mask = match layout {
        Layout::R580 => LinkMask([u64::from(le::u32(b, 0)), 0]),
        Layout::R620 => link_mask(b, 0, o.mask_words),
    };
    Some((mask, flag(b, o.at_active_only)))
}

/// The links of `mask` whose `bIsLinkActive` is set in an `ARE_LINKS_TRAINED` answer.
pub fn decode_links_trained(layout: Layout, buf: &[u8], mask: LinkMask) -> Option<LinkMask> {
    let o = layout.offsets();
    let b = buf.get(..o.at_bytes)?;
    let mut trained = LinkMask::default();
    for i in 0..o.max_links {
        if mask.bit(i) && flag(b, o.at_is_active + i) {
            trained.set(i);
        }
    }
    Some(trained)
}

/// `GET_LINK_AND_CLOCK_INFO` (`0x20800a93`) for `mask`, filled as stock's `GET_NVLINK_STATUS` fills it
/// (`common_nvlinkapi.c` A :922-932): `linkMask` gets the low 64 links, `links` the whole mask, and
/// `bSublinkStateInst = NV_TRUE`.
pub fn encode_link_and_clock(layout: Layout, mask: LinkMask, out: &mut [u8]) -> Option<usize> {
    let o = layout.offsets();
    let b = out.get_mut(..o.lc_bytes)?;
    le::idx::zero(b);
    le::idx::put_u64(b, 0, mask.0[0]);
    put_link_mask(b, LC_LINKS, o.mask_words, mask.below(o.max_links));
    b[o.lc_sublink_inst] = 1;
    Some(o.lc_bytes)
}

/// `(links, bSublinkStateInst)` of a `GET_LINK_AND_CLOCK_INFO` request (the `links` mask, which covers all links).
pub fn link_and_clock_request(layout: Layout, buf: &[u8]) -> Option<(LinkMask, bool)> {
    let o = layout.offsets();
    let b = buf.get(..o.lc_bytes)?;
    Some((
        link_mask(b, LC_LINKS, o.mask_words),
        flag(b, o.lc_sublink_inst),
    ))
}

/// `nvlinkRefClkSpeedKHz` of a `GET_LINK_AND_CLOCK_INFO` answer.
pub fn decode_ref_clk_khz(layout: Layout, buf: &[u8]) -> Option<u32> {
    let o = layout.offsets();
    Some(le::u32(buf.get(..o.lc_bytes)?, o.lc_ref_clk_khz))
}

/// `enabledNvlpwMask` of a `GET_LINK_AND_CLOCK_INFO` answer: B only (`ctrl2080internal.h` B :5257, after the `links`
/// mask); `None` in A, which has no such field.
pub fn decode_enabled_nvlpw_mask(layout: Layout, buf: &[u8]) -> Option<u64> {
    let o = layout.offsets();
    match layout {
        Layout::R580 => None,
        Layout::R620 => Some(le::u64(
            buf.get(..o.lc_bytes)?,
            LC_LINKS + 8 + 8 * o.mask_words,
        )),
    }
}

/// One `NV2080_CTRL_INTERNAL_NVLINK_GET_LINK_AND_CLOCK_VALUES` (`ctrl2080internal.h` A :5131, B :5219).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkClock {
    pub connected_to_system: bool,
    pub connected_to_peer: bool,
    pub reset: bool,
    pub sublink_width: u8,
    /// `NV2080_CTRL_NVLINK_STATUS_LINK_STATE_*` (stock copies it to `GET_NVLINK_STATUS` unchanged,
    /// `common_nvlinkapi.c` A :478): 0 INIT, 1 HWCFG, 2 SWCFG (safe), 3 ACTIVE, 4 FAULT.
    pub link_state: u32,
    /// `NV2080_CTRL_NVLINK_STATUS_SUBLINK_TX_STATE_*`: 0 HS, 5 TRAINING, 6 SAFE, 7 OFF.
    pub tx_sublink_state: u32,
    pub rx_sublink_state: u32,
    pub lane_reversal: bool,
    pub link_clock_khz: u32,
    pub line_rate_mbps: u32,
    pub link_clock_mhz: u32,
    pub data_rate_kibps: u32,
    pub ref_clk_type: u8,
    pub req_link_clock_mhz: u32,
    pub min_l1_threshold: u32,
    pub max_l1_threshold: u32,
    pub l1_threshold_units: u32,
    /// B only; 0 in A.
    pub nvlpw_idx: u32,
}

impl LinkClock {
    /// The four flags as the probe logs them: bit 0 `bLinkConnectedToSystem`, 1 `bLinkConnectedToPeer`,
    /// 2 `bLinkReset`, 3 `bLaneReversal`.
    pub const fn flags(&self) -> u64 {
        (self.connected_to_system as u64)
            | (self.connected_to_peer as u64) << 1
            | (self.reset as u64) << 2
            | (self.lane_reversal as u64) << 3
    }
}

/// `linkInfo[i]` of a `GET_LINK_AND_CLOCK_INFO` answer.
pub fn decode_link_clock(layout: Layout, buf: &[u8], i: usize) -> Option<LinkClock> {
    let o = layout.offsets();
    if i >= o.max_links {
        return None;
    }
    let off = o.lc_link_info + i * o.lc_stride;
    let b = buf.get(off..off + o.lc_stride)?;
    Some(LinkClock {
        connected_to_system: flag(b, 0),
        connected_to_peer: flag(b, 1),
        reset: flag(b, 2),
        sublink_width: byte(b, 3),
        link_state: le::u32(b, 4),
        tx_sublink_state: le::u32(b, 8),
        rx_sublink_state: le::u32(b, 12),
        lane_reversal: flag(b, 16),
        link_clock_khz: le::u32(b, 20),
        line_rate_mbps: le::u32(b, 24),
        link_clock_mhz: le::u32(b, 28),
        data_rate_kibps: le::u32(b, 32),
        ref_clk_type: byte(b, 36),
        req_link_clock_mhz: le::u32(b, 40),
        min_l1_threshold: le::u32(b, 44),
        max_l1_threshold: le::u32(b, 48),
        l1_threshold_units: le::u32(b, 52),
        nvlpw_idx: if o.lc_stride > 56 { le::u32(b, 56) } else { 0 },
    })
}

/// `ga10x_nvlink`: what the GA10x path does with NVLink on GSP-RM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Nothing (the default): no NVLink control is sent.
    Off,
    /// [`run_probe`] once after GSP-RM is up.
    Probe,
    /// Discovery once after GSP-RM is up, kept, and `GET_NVLINK_CAPS`/`GET_NVLINK_STATUS` answered on the kernel side
    /// from it (`nvlink_gsp_ctrl`).
    Status,
}

impl Mode {
    /// The module parameter's value: `off` (or empty, or `0`), `probe` and `status`; anything else is `None`.
    pub fn parse(value: &[u8]) -> Option<Mode> {
        let v = value.trim_ascii();
        if v.is_empty() || le::idx::eq(v, b"off") || le::idx::eq(v, b"0") {
            Some(Mode::Off)
        } else if le::idx::eq(v, b"probe") {
            Some(Mode::Probe)
        } else if le::idx::eq(v, b"status") {
            Some(Mode::Status)
        } else {
            None
        }
    }
}

/// The controls of the probe: one on GSP-RM's internal client and subdevice.
pub trait ProbeTransport {
    /// Sends `cmd` with `params` and gives `(RM status, whether the whole block was copied back)`, or a transport
    /// error (an errno).
    fn control(&mut self, cmd: u32, params: &mut [u8]) -> Result<(u32, bool), i32>;
}

/// Where the probe writes its lines: a static NUL-terminated text and four values.
pub trait ProbeLog {
    fn note(&mut self, what: &'static [u8], a: u64, b: u64, c: u64, d: u64);
}

/// What the probe found, for the caller and the tests; the log has the rest, links 64 to 127 included. Kept small
/// (links 0 to 63 only) so that the kernel object moves it without a `memcpy` call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProbeReport {
    pub layout: Option<Layout>,
    /// A transport error stopped the probe.
    pub transport_error: bool,
    /// `GET_NVLINK_DEVICE_INFO` and `ARE_LINKS_TRAINED` were answered.
    pub device_answered: bool,
    pub trained_answered: bool,
    /// Controls sent, and of them refused, short or failed.
    pub sent: u32,
    pub failed: u32,
    /// `GET_NVLINK_DEVICE_INFO`: `discoveredLinks`.
    pub discovered: u64,
    /// `ARE_LINKS_TRAINED`: the links asked about and those that answered trained.
    pub trained_asked: u64,
    pub trained: u64,
    /// `GET_LINK_AND_CLOCK_INFO`: links in `LINK_STATE_ACTIVE`, and links connected to a peer or to the system.
    pub active: u64,
    pub peer: u64,
    pub sysmem: u64,
}

const FAILED: &[u8] = b"nvlink probe: control failed (command, RM status, no copy-back, 0)\0";

enum Sent {
    Answered,
    Failed,
    Stop,
}

/// Sends one control and logs a failure. A transport error stops the probe; an RM error, or an answer not copied
/// back in full (an RM error also leaves the parameters uncopied), is logged as [`Sent::Failed`], and the caller
/// decides: a refused discovery query ends the probe, a refused later query does not ([`run_probe`]).
fn send<T: ProbeTransport, L: ProbeLog>(
    t: &mut T,
    log: &mut L,
    r: &mut ProbeReport,
    cmd: u32,
    params: &mut [u8],
) -> Sent {
    r.sent += 1;
    match t.control(cmd, params) {
        Ok((0, true)) => Sent::Answered,
        Ok((status, copied)) => {
            r.failed += 1;
            log.note(
                FAILED,
                u64::from(cmd),
                u64::from(status),
                u64::from(!copied),
                0,
            );
            Sent::Failed
        }
        Err(e) => {
            r.failed += 1;
            r.transport_error = true;
            log.note(
                b"nvlink probe: transport error, probe stops (command, errno, 0, 0)\0",
                u64::from(cmd),
                e as i64 as u64,
                0,
                0,
            );
            Sent::Stop
        }
    }
}

/// The read-only NVLink probe: after GSP-RM is up, the discovery stock's `knvlinkIsPresent_IMPL` makes
/// (`0x20800a87`, then `0x20800a8e` for each IOCTRL), `ARE_LINKS_TRAINED` (`0x20800a90`) and
/// `GET_LINK_AND_CLOCK_INFO` (`0x20800a93`) for the discovered links, each answer logged. It sends nothing else, and
/// nothing at all without a known layout. Stock stops when discovery (`0x20800a87` or any `0x20800a8e`) fails
/// (`knvlinkIsPresent` is then false); so does this. A refused `0x20800a90` or `0x20800a93` is logged and the next
/// query is still sent; a transport error stops it. It never fails:
/// the caller's boot goes on whatever it finds. `scratch` must hold [`Layout::max_param_bytes`].
///
/// stock divergence SD-300: stock sends `0x20800a90` and `0x20800a93` for the links its StateLoad enabled and after
/// its own discovery and bridge filter; this sends them for every discovered link, with nothing before them.
pub fn run_probe<T: ProbeTransport, L: ProbeLog>(
    layout: Option<Layout>,
    t: &mut T,
    scratch: &mut [u8],
    log: &mut L,
) -> ProbeReport {
    let mut r = ProbeReport {
        layout,
        ..ProbeReport::default()
    };
    let Some(layout) = layout else {
        log.note(
            b"nvlink probe: this GSP-RM release has no verified NVLink control layout; nothing sent\0",
            0,
            0,
            0,
            0,
        );
        return r;
    };
    if scratch.len() < layout.max_param_bytes() {
        log.note(
            b"nvlink probe: no room for the parameters; nothing sent (bytes, needed, 0, 0)\0",
            scratch.len() as u64,
            layout.max_param_bytes() as u64,
            0,
            0,
        );
        return r;
    }
    log.note(
        b"nvlink probe: read-only NVLink queries on GSP-RM's internal client (layout 580 = 0, 620 = 1)\0",
        layout.log_id(),
        0,
        0,
        0,
    );

    // discovery (`knvlinkCopyNvlinkDeviceInfo_IMPL`)
    let Some(n) = encode_device_info(layout, scratch) else {
        return r;
    };
    match send(
        t,
        log,
        &mut r,
        CMD_GET_NVLINK_DEVICE_INFO,
        &mut scratch[..n],
    ) {
        Sent::Answered => {}
        Sent::Failed | Sent::Stop => {
            log.note(
                b"nvlink probe: no NVLink device info, so no link to ask about (stock: KernelNvlink absent)\0",
                0,
                0,
                0,
                0,
            );
            return done(log, &r);
        }
    }
    let Some(dev) = decode_device_info(layout, &scratch[..n]) else {
        return done(log, &r);
    };
    r.device_answered = true;
    r.discovered = dev.discovered.0[0];
    log.note(
        b"nvlink probe: device (ioctrlMask, discoveredLinks 0-63, ipVerNvlink, maxSupportedLinks)\0",
        u64::from(dev.ioctrl_mask),
        dev.discovered.0[0],
        u64::from(dev.ip_ver_nvlink),
        u64::from(dev.max_supported_links),
    );
    log.note(
        b"nvlink probe: device (ioctrlNumEntries, ioctrlSize, discoveredLinks 64-127, linksPerSpigot)\0",
        u64::from(dev.ioctrl_num_entries),
        u64::from(dev.ioctrl_size),
        dev.discovered.0[1],
        u64::from(dev.links_per_spigot),
    );
    // stock copies `linkInfo[i]` for `i < maxSupportedLinks` (`kernel_nvlink.c` A :1844)
    let links = (dev.max_supported_links as usize).min(layout.max_links());
    for i in 0..links {
        let Some(l) = decode_device_link(layout, &scratch[..n], i) else {
            break;
        };
        if l.valid {
            log.note(
                b"nvlink probe: link (index, linkId | ioctrlId << 8, pllMaster | pllSlave << 8, ipVerDlPl)\0",
                i as u64,
                u64::from(l.link_id) | u64::from(l.ioctrl_id) << 8,
                u64::from(l.pll_master_link_id) | u64::from(l.pll_slave_link_id) << 8,
                u64::from(l.ip_ver_dlpl),
            );
        }
    }

    // `knvlinkCopyIoctrlDeviceInfo_IMPL`: each IOCTRL of the mask that stock keeps an object for
    if dev.ioctrl_mask >> MAX_IOCTRLS != 0 {
        log.note(
            b"nvlink probe: IOCTRLs above stock's 3 not asked about (ioctrlMask, 0, 0, 0)\0",
            u64::from(dev.ioctrl_mask),
            0,
            0,
            0,
        );
    }
    for idx in 0..MAX_IOCTRLS {
        if dev.ioctrl_mask & (1 << idx) == 0 {
            continue;
        }
        let Some(m) = encode_ioctrl_info(idx, scratch) else {
            break;
        };
        match send(
            t,
            log,
            &mut r,
            CMD_GET_IOCTRL_DEVICE_INFO,
            &mut scratch[..m],
        ) {
            Sent::Answered => {}
            // part of `knvlinkIsPresent_IMPL`: a refusal is a failed discovery
            Sent::Failed | Sent::Stop => return done(log, &r),
        }
        if let Some(io) = decode_ioctrl_info(&scratch[..m]) {
            log.note(
                b"nvlink probe: IOCTRL (index | numDevices << 8 | discoverySize << 32, PublicId, localDiscoveredLinks | localGlobalLinkOffset << 32, ipVerIoctrl | ipVerMinion << 32)\0",
                u64::from(idx) | u64::from(io.num_devices) << 8 | u64::from(io.discovery_size) << 32,
                u64::from(io.public_id),
                u64::from(io.local_discovered_links) | u64::from(io.local_global_link_offset) << 32,
                u64::from(io.ip_ver_ioctrl) | u64::from(io.ip_ver_minion) << 32,
            );
        }
    }

    let mask = dev.discovered.below(layout.max_links());
    if mask.is_empty() {
        log.note(
            b"nvlink probe: no link discovered; nothing more to ask\0",
            0,
            0,
            0,
            0,
        );
        return done(log, &r);
    }

    // `ARE_LINKS_TRAINED`, as `knvlinkDetectNvswitchProxy_IMPL` asks it (`bActiveOnly = NV_FALSE`)
    let Some((m, asked)) = encode_are_links_trained(layout, mask, false, scratch) else {
        return done(log, &r);
    };
    r.trained_asked = asked.0[0];
    match send(t, log, &mut r, CMD_ARE_LINKS_TRAINED, &mut scratch[..m]) {
        Sent::Answered => {
            if let Some(trained) = decode_links_trained(layout, &scratch[..m], asked) {
                r.trained_answered = true;
                r.trained = trained.0[0];
                log.note(
                    b"nvlink probe: links trained (asked 0-63, trained 0-63, asked 64-127, trained 64-127)\0",
                    asked.0[0],
                    trained.0[0],
                    asked.0[1],
                    trained.0[1],
                );
            }
        }
        Sent::Failed => {}
        Sent::Stop => return done(log, &r),
    }

    // `GET_LINK_AND_CLOCK_INFO`, as `GET_NVLINK_STATUS` asks it
    let Some(m) = encode_link_and_clock(layout, mask, scratch) else {
        return done(log, &r);
    };
    match send(
        t,
        log,
        &mut r,
        CMD_GET_LINK_AND_CLOCK_INFO,
        &mut scratch[..m],
    ) {
        Sent::Answered => {}
        Sent::Failed | Sent::Stop => return done(log, &r),
    }
    log.note(
        b"nvlink probe: link and clock (nvlinkRefClkSpeedKHz, 0, 0, 0)\0",
        u64::from(decode_ref_clk_khz(layout, &scratch[..m]).unwrap_or(0)),
        0,
        0,
        0,
    );
    for i in 0..layout.max_links() {
        if !mask.bit(i) {
            continue;
        }
        let Some(c) = decode_link_clock(layout, &scratch[..m], i) else {
            break;
        };
        // the report keeps links 0 to 63; the log line below has every link
        let bit = 1u64.checked_shl(i as u32).unwrap_or(0);
        if c.link_state == LINK_STATE_ACTIVE {
            r.active |= bit;
        }
        if c.connected_to_peer {
            r.peer |= bit;
        }
        if c.connected_to_system {
            r.sysmem |= bit;
        }
        log.note(
            b"nvlink probe: link state (index, linkState, txSublink | rxSublink << 8 | subLinkWidth << 16 | flags (1 sysmem, 2 peer, 4 reset, 8 lane reversal) << 24, lineRateMbps | linkClockMhz << 32)\0",
            i as u64,
            u64::from(c.link_state),
            u64::from(c.tx_sublink_state & 0xff)
                | u64::from(c.rx_sublink_state & 0xff) << 8
                | u64::from(c.sublink_width) << 16
                | c.flags() << 24,
            u64::from(c.line_rate_mbps) | u64::from(c.link_clock_mhz) << 32,
        );
    }
    done(log, &r);
    r
}

fn done<L: ProbeLog>(log: &mut L, r: &ProbeReport) -> ProbeReport {
    log.note(
        b"nvlink probe: done (controls sent, failed, links active 0-63, links connected to a peer 0-63)\0",
        u64::from(r.sent),
        u64::from(r.failed),
        r.active,
        r.peer,
    );
    *r
}

#[cfg(test)]
#[path = "nvlink_gsp_tests.rs"]
mod tests;
