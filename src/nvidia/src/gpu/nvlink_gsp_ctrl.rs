//! `NV2080_CTRL_CMD_NVLINK_GET_NVLINK_CAPS` (`0x20803001`) and `NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS`
//! (`0x20803002`) answered on the kernel side for a GPU on GSP-RM, from a small KernelNvlink state, as stock's CPU-RM
//! answers them (`ga10x_nvlink=status`).
//!
//! Stock exports both without ROUTE_TO_PHYSICAL (flags `0x10118` and `0x10108`, `g_subdevice_nvoc.c` 580.178.04):
//! CPU-RM answers them from its KernelNvlink object (`common_nvlinkapi.c`; A = 580.178.04, B = 620.85.02):
//! - CAPS: `nvlinkCtrlCmdBusGetNvlinkCaps` (A :234-347) and `_calculateNvlinkCaps` (A :83-227).
//! - STATUS: `subdeviceCtrlCmdBusGetNvlinkStatus_IMPL` (A :726-985, B :739-998), which asks GSP-RM for the link
//!   state and clocks with `GET_LINK_AND_CLOCK_INFO` (`0x20800a93`), and `_getNvlinkStatus` (A :355-724).
//!
//! GSP-RM itself has no KernelNvlink: forwarded, both controls come back `NV_OK` with every link mask zero, which
//! `nvidia-smi nvlink` reports as "Device does not have or support Nvlink".
//!
//! The state ([`KernelNvlinkLite`]) is what stock's KernelNvlink holds after its StateLoad on a GA10x GeForce, built
//! from the two discovery queries of `knvlinkIsPresent_IMPL` (`kernel_nvlinkstate.c` A :257-279) and nothing else:
//! - `discoveredLinks`, `ipVerNvlink`: from `GET_NVLINK_DEVICE_INFO` (`knvlinkCopyNvlinkDeviceInfo_IMPL`,
//!   `kernel_nvlink.c` A :1803-1858).
//! - `enabledLinks` = `discoveredLinks` (`knvlinkStateLoad_IMPL`, A :511-515, no forced configuration).
//! - `bridgeSensableLinks` = the discovered links below 32 (`knvlinkFilterBridgeLinks_TU102`,
//!   `kernel_nvlink_tu102.c` A :51; GA102's HAL, `g_kernel_nvlink_nvoc.c`).
//! - `bridgedLinks` = 0: the filter marks a link bridged only once the core library's receiver detect passed
//!   (A :72-84), and no core library runs here.
//! - `PDB_PROP_KNVLINK_L2_POWER_STATE_ENABLED` off: NVLink L2 is for MODS and Windows only
//!   (`knvlinkSetPowerFeatures_IMPL`, `kernel_nvlink.c` A :1307).
//! - `PDB_PROP_KNVLINK_ENABLED` on: GA102's default (`g_kernel_nvlink_nvoc.c` A :234-237).
//! - No uncontained-error recovery, no NVLE, no MIG partitioning (GA10x GeForce).
//!
//! What stock does besides, and this does not (stock divergence SD-301): the SYNC of link masks and VBIOS info
//! (`0x20803039`) and the rest of StateLoad, so links the VBIOS or the hypervisor disables are not removed; the core
//! library's discovery that `GET_NVLINK_STATUS` runs first (A :818-838), which can bring bridged links to SAFE and
//! fill each link's remote end; the bridge filter's SYNC on every query.

use super::nvlink_gsp::{
    self as gsp, Layout, LinkClock, LinkMask, ProbeTransport, CMD_GET_IOCTRL_DEVICE_INFO,
    CMD_GET_NVLINK_DEVICE_INFO, MAX_IOCTRLS,
};
use crate::le::idx;

/// `NV2080_CTRL_CMD_NVLINK_GET_NVLINK_CAPS`.
pub const CMD_GET_NVLINK_CAPS: u32 = 0x2080_3001;
/// `NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS`.
pub const CMD_GET_NVLINK_STATUS: u32 = 0x2080_3002;

/// `NV2080_CTRL_NVLINK_CAPS_*` (`ctrl2080nvlink.h` A :121-134; byte, bit).
mod caps {
    pub const SUPPORTED: (usize, u8) = (0, 0x01);
    pub const P2P_SUPPORTED: (usize, u8) = (0, 0x02);
    pub const SYSMEM_ACCESS: (usize, u8) = (0, 0x04);
    pub const P2P_ATOMICS: (usize, u8) = (0, 0x08);
    pub const SYSMEM_ATOMICS: (usize, u8) = (0, 0x10);
    pub const SLI_BRIDGE: (usize, u8) = (0, 0x40);
    pub const SLI_BRIDGE_SENSABLE: (usize, u8) = (0, 0x80);
    pub const POWER_STATE_L0: (usize, u8) = (1, 0x01);
    pub const POWER_STATE_L1: (usize, u8) = (1, 0x02);
    pub const POWER_STATE_L2: (usize, u8) = (1, 0x04);
    pub const VALID: (usize, u8) = (1, 0x10);
}

/// `NV2080_CTRL_NVLINK_CAPS_TBL_SIZE`: stock copies two bytes into the 4-byte `capsTbl`, the other two keep the
/// caller's.
const CAPS_TBL_SIZE: usize = 2;

/// `NV2080_CTRL_NVLINK_CAPS_NVLINK_VERSION_*` (`ctrl2080nvlink.h` A :142-149, B :144-152); the STATUS and NCI
/// versions use the same codes.
pub mod version {
    pub const V1_0: u32 = 1;
    pub const V2_0: u32 = 2;
    pub const V2_2: u32 = 4;
    pub const V3_0: u32 = 5;
    pub const V3_1: u32 = 6;
    pub const V4_0: u32 = 7;
    pub const V5_0: u32 = 8;
    /// B only.
    pub const V6_0: u32 = 9;
}

/// `NV2080_CTRL_NVLINK_DEVICE_INFO_DEVICE_TYPE_GPU` / `_NONE` (`ctrl2080nvlink.h` B :221/:224).
pub const DEVICE_TYPE_GPU: u64 = 2;
pub const DEVICE_TYPE_NONE: u64 = 0xff;

/// The kernel side's NVLink state of one GSP-RM GPU: what stock's KernelNvlink holds after StateLoad, for the parts
/// that CAPS and STATUS read. All-zero is "no KernelNvlink" (`present == false`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KernelNvlinkLite {
    /// `knvlinkIsPresent` passed: both discovery queries were answered.
    pub present: bool,
    /// The GSP-RM firmware's layout of the internal controls, for `GET_LINK_AND_CLOCK_INFO`.
    pub layout: Layout,
    /// `ipVerNvlink` (`NV2080_CTRL_NVLINK_CAPS_NVLINK_VERSION_*`).
    pub ip_ver_nvlink: u32,
    pub discovered: LinkMask,
    pub enabled: LinkMask,
    pub bridge_sensable: LinkMask,
    pub bridged: u32,
    /// `PDB_PROP_KNVLINK_ENABLED`.
    pub nvlink_enabled: bool,
    /// `PDB_PROP_KNVLINK_L2_POWER_STATE_ENABLED`.
    pub l2_power_state: bool,
    /// `pGpu->idInfo.PCIDeviceID`: device ID << 16 | vendor ID.
    pub pci_device_id: u32,
}

impl KernelNvlinkLite {
    /// No KernelNvlink.
    pub const ABSENT: KernelNvlinkLite = KernelNvlinkLite {
        present: false,
        layout: Layout::R580,
        ip_ver_nvlink: 0,
        discovered: LinkMask([0; 2]),
        enabled: LinkMask([0; 2]),
        bridge_sensable: LinkMask([0; 2]),
        bridged: 0,
        nvlink_enabled: false,
        l2_power_state: false,
        pci_device_id: 0,
    };

    /// The state stock's StateLoad leaves on a GA10x GeForce after discovery (module comment): every discovered link
    /// enabled and bridge-sensable, none bridged, NVLink enabled, no L2.
    pub fn after_discovery(
        layout: Layout,
        dev: &gsp::DeviceInfo,
        pci_device_id: u32,
    ) -> KernelNvlinkLite {
        // A's `discoveredLinks` is one `NvU64`; `KNVLINK_GET_MASK(..., 64)` keeps the enabled links below 64
        let discovered = dev.discovered.below(layout.max_links());
        KernelNvlinkLite {
            present: true,
            layout,
            ip_ver_nvlink: dev.ip_ver_nvlink,
            discovered,
            enabled: discovered,
            bridge_sensable: discovered.below(32),
            bridged: 0,
            nvlink_enabled: true,
            l2_power_state: false,
            pci_device_id,
        }
    }
}

impl Default for KernelNvlinkLite {
    fn default() -> Self {
        Self::ABSENT
    }
}

/// Why [`discover`] found no KernelNvlink: the command that failed, and its RM status (or the negated errno of a
/// transport error, or 0 for a short reply or no room).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Absent {
    pub cmd: u32,
    pub status: u64,
}

/// `knvlinkIsPresent_IMPL` for a GSP client (`kernel_nvlinkstate.c` A :257-279): `GET_NVLINK_DEVICE_INFO`, then
/// `GET_IOCTRL_DEVICE_INFO` for each IOCTRL of `ioctrlMask` (`knvlinkCopyIoctrlDeviceInfo_IMPL`, `kernel_nvlink.c`
/// A :1870-1915); any failure leaves NVLink absent. IOCTRLs above stock's three objects (`NVLINK_MAX_IOCTRLS_SW`) are
/// not asked about, as [`gsp::run_probe`] does. `scratch` holds the largest of the two blocks.
pub fn discover<T: ProbeTransport>(
    layout: Option<Layout>,
    t: &mut T,
    scratch: &mut [u8],
    pci_device_id: u32,
) -> Result<KernelNvlinkLite, Absent> {
    let Some(layout) = layout else {
        return Err(Absent { cmd: 0, status: 0 });
    };
    let absent = |cmd, status| Absent { cmd, status };
    let n =
        gsp::encode_device_info(layout, scratch).ok_or(absent(CMD_GET_NVLINK_DEVICE_INFO, 0))?;
    let block = &mut scratch[..n];
    match t.control(CMD_GET_NVLINK_DEVICE_INFO, block) {
        Ok((0, true)) => {}
        Ok((st, _)) => return Err(absent(CMD_GET_NVLINK_DEVICE_INFO, u64::from(st))),
        Err(e) => return Err(absent(CMD_GET_NVLINK_DEVICE_INFO, e as i64 as u64)),
    }
    let dev =
        gsp::decode_device_info(layout, block).ok_or(absent(CMD_GET_NVLINK_DEVICE_INFO, 0))?;
    for idx in 0..MAX_IOCTRLS {
        if dev.ioctrl_mask & (1 << idx) == 0 {
            continue;
        }
        let m =
            gsp::encode_ioctrl_info(idx, scratch).ok_or(absent(CMD_GET_IOCTRL_DEVICE_INFO, 0))?;
        match t.control(CMD_GET_IOCTRL_DEVICE_INFO, &mut scratch[..m]) {
            Ok((0, true)) => {}
            Ok((st, _)) => return Err(absent(CMD_GET_IOCTRL_DEVICE_INFO, u64::from(st))),
            Err(e) => return Err(absent(CMD_GET_IOCTRL_DEVICE_INFO, e as i64 as u64)),
        }
    }
    Ok(KernelNvlinkLite::after_discovery(
        layout,
        &dev,
        pci_device_id,
    ))
}

/// The caller's layout of `GET_NVLINK_CAPS`, by its size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapsLayout {
    /// 48 B: 580 and 595 userspace (`NV2080_CTRL_NVLINK_MAX_MASK_SIZE` 1).
    Mask1,
    /// 64 B: 620 userspace (mask size 2, `ctrl2080nvlink.h` B :68-81).
    Mask2,
}

impl CapsLayout {
    pub const fn for_len(len: usize) -> Option<CapsLayout> {
        match len {
            48 => Some(CapsLayout::Mask1),
            64 => Some(CapsLayout::Mask2),
            _ => None,
        }
    }

    const fn mask_words(self) -> usize {
        match self {
            CapsLayout::Mask1 => 1,
            CapsLayout::Mask2 => 2,
        }
    }

    /// `NV2080_CTRL_NVLINK_LINK_MASK`: `lenMasks` and the words, aligned to 8.
    const fn mask_bytes(self) -> usize {
        8 + 8 * self.mask_words()
    }

    const fn len(self) -> usize {
        16 + 2 * self.mask_bytes()
    }
}

fn set(tbl: &mut [u8; CAPS_TBL_SIZE], cap: (usize, u8)) {
    tbl[cap.0] |= cap.1;
}

/// `nvlinkCtrlCmdBusGetNvlinkCaps` (A :234-347, B :217-313) on a GPU of the given state. MIG NVLink P2P counts as
/// supported (`kmigmgrIsMIGNvlinkP2PSupported` with MIG off). Fields stock does not write keep the caller's bytes.
/// `None` for a block of another size.
pub fn encode_caps(state: &KernelNvlinkLite, out: &mut [u8]) -> Option<()> {
    let layout = CapsLayout::for_len(out.len())?;
    let words = layout.mask_words();
    let (discovered_at, enabled_at) = (16, 16 + layout.mask_bytes());
    // "Initialize link masks to 0"
    idx::zero(&mut out[0x0c..0x10]);
    idx::zero(&mut out[enabled_at..enabled_at + layout.mask_bytes()]);
    idx::zero(&mut out[0x08..0x0c]);
    idx::zero(&mut out[discovered_at..discovered_at + layout.mask_bytes()]);
    if !state.present {
        return Some(());
    }
    // `_calculateNvlinkCaps` with bMIGNvLinkP2PSupported
    let mut tbl = [0u8; CAPS_TBL_SIZE];
    set(&mut tbl, caps::SUPPORTED);
    set(&mut tbl, caps::SYSMEM_ACCESS);
    set(&mut tbl, caps::P2P_SUPPORTED);
    set(&mut tbl, caps::P2P_ATOMICS);
    if !state.bridge_sensable.is_empty() {
        set(&mut tbl, caps::SLI_BRIDGE_SENSABLE);
    }
    if state.bridged != 0 {
        set(&mut tbl, caps::SLI_BRIDGE);
    }
    if state.ip_ver_nvlink != version::V1_0 {
        set(&mut tbl, caps::SYSMEM_ATOMICS);
    }
    let (ver, states): (u32, &[(usize, u8)]) = match state.ip_ver_nvlink {
        version::V6_0 if layout == CapsLayout::Mask2 => (
            version::V6_0,
            &[
                caps::POWER_STATE_L0,
                caps::POWER_STATE_L1,
                caps::POWER_STATE_L2,
            ],
        ),
        version::V5_0 => (
            version::V5_0,
            &[
                caps::POWER_STATE_L0,
                caps::POWER_STATE_L1,
                caps::POWER_STATE_L2,
            ],
        ),
        version::V4_0 => (version::V4_0, &[caps::POWER_STATE_L0, caps::POWER_STATE_L1]),
        v @ (version::V3_1 | version::V3_0 | version::V2_2) => {
            (v, &[caps::POWER_STATE_L0, caps::POWER_STATE_L2])
        }
        version::V2_0 => (version::V2_0, &[caps::POWER_STATE_L0]),
        _ => (version::V1_0, &[caps::POWER_STATE_L0]),
    };
    for &s in states {
        set(&mut tbl, s);
    }
    if state.nvlink_enabled {
        set(&mut tbl, caps::VALID);
    }
    // lowest and highest NVLink version, lowest and highest NCI version (the same codes)
    out[4] = ver as u8;
    out[5] = ver as u8;
    out[6] = ver as u8;
    out[7] = ver as u8;
    out[0] = tbl[0];
    out[1] = tbl[1];
    let discovered = state.discovered;
    idx::put_u32(out, 0x08, discovered.0[0] as u32);
    gsp::put_link_mask(out, discovered_at, words, discovered);
    idx::put_u32(out, 0x0c, state.enabled.0[0] as u32);
    gsp::put_link_mask(out, enabled_at, words, state.enabled);
    debug_assert_eq!(layout.len(), out.len());
    Some(())
}

/// The caller's layout of `GET_NVLINK_STATUS`, by its size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatusLayout {
    pub bytes: usize,
    /// Words of `enabledLinks.masks`.
    mask_words: usize,
    /// `linkInfo[]`, its record size and length.
    links_at: usize,
    stride: usize,
    max_links: usize,
    nvle_enabled_at: usize,
    nvle_selective_at: Option<usize>,
    /// `nvlpwIdx` in a link record.
    nvlpw_idx: Option<usize>,
    enabled_nvlpw_at: Option<usize>,
    nvle_ready_at: Option<usize>,
}

impl StatusLayout {
    /// 580.178.04 (`ctrl2080nvlink.h` A :292-348, :438-444): 13,344 B.
    pub const R580: StatusLayout = StatusLayout {
        bytes: 13_344,
        mask_words: 1,
        links_at: 0x20,
        stride: 0xd0,
        max_links: 64,
        nvle_enabled_at: 0x19,
        nvle_selective_at: None,
        nvlpw_idx: None,
        enabled_nvlpw_at: None,
        nvle_ready_at: None,
    };
    /// 595.112.07: the 580 block with `nvlpwIdx` after each 208-byte link record and `enabledNvlpwMask` after the
    /// links (`r620_translate`): 13,864 B.
    pub const R595: StatusLayout = StatusLayout {
        bytes: 13_864,
        mask_words: 1,
        links_at: 0x20,
        stride: 0xd8,
        max_links: 64,
        nvle_enabled_at: 0x19,
        nvle_selective_at: None,
        nvlpw_idx: Some(0xd0),
        enabled_nvlpw_at: Some(0x20 + 64 * 0xd8),
        nvle_ready_at: None,
    };
    /// 620.85.02 (`ctrl2080nvlink.h` B :300-358, :451-460): 27,704 B.
    pub const R620: StatusLayout = StatusLayout {
        bytes: 27_704,
        mask_words: 2,
        links_at: 0x28,
        stride: 0xd8,
        max_links: 128,
        nvle_enabled_at: 0x21,
        nvle_selective_at: Some(0x22),
        nvlpw_idx: Some(0xd0),
        enabled_nvlpw_at: Some(0x28 + 128 * 0xd8),
        nvle_ready_at: Some(0x28 + 128 * 0xd8 + 8),
    };

    pub const fn for_len(len: usize) -> Option<StatusLayout> {
        match len {
            13_344 => Some(Self::R580),
            13_864 => Some(Self::R595),
            27_704 => Some(Self::R620),
            _ => None,
        }
    }
}

// The link arrays and trailers end each block, as the headers have them.
const _: () = {
    let l = StatusLayout::R580;
    assert!(l.links_at + l.max_links * l.stride == l.bytes);
    let l = StatusLayout::R595;
    assert!(l.links_at + l.max_links * l.stride + 8 == l.bytes);
    let l = StatusLayout::R620;
    assert!(l.links_at + l.max_links * l.stride + 16 == l.bytes);
};

/// The links `GET_NVLINK_STATUS` reports and asks `GET_LINK_AND_CLOCK_INFO` about: the enabled links (all of them
/// once the core library is ready, A :840-852), none without KernelNvlink.
pub fn status_links(state: &KernelNvlinkLite) -> LinkMask {
    if state.present {
        state.enabled
    } else {
        LinkMask::default()
    }
}

/// The far end of a link, as the core library's discovery leaves it (`remoteEndInfo`, A :951-961). Nothing gives
/// one yet on the GSP route: the core library does not run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RemoteEnd {
    pub link_number: u8,
    pub device_type: u64,
    pub chip_sid: u64,
    pub domain: u32,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
    pub pci_device_id: u32,
    /// `knvlinkIsP2pLoopbackSupportedPerLink`.
    pub loopback_supported: bool,
}

/// GSP-RM's answer to `GET_LINK_AND_CLOCK_INFO`, in the firmware's layout.
#[derive(Clone, Copy)]
pub struct LinkAndClock<'a> {
    pub layout: Layout,
    pub reply: &'a [u8],
}

impl LinkAndClock<'_> {
    fn link(&self, i: usize) -> LinkClock {
        gsp::decode_link_clock(self.layout, self.reply, i).unwrap_or_default()
    }
}

/// `NV2080_CTRL_NVLINK_DEVICE_INFO` fields (`ctrl2080nvlink.h` B :193-212).
mod dev {
    pub const ID_FLAGS: usize = 0x00;
    pub const DOMAIN: usize = 0x04;
    pub const BUS: usize = 0x08;
    pub const DEVICE: usize = 0x0a;
    pub const FUNCTION: usize = 0x0c;
    pub const PCI_DEVICE_ID: usize = 0x10;
    pub const DEVICE_TYPE: usize = 0x18;
    /// `NV2080_CTRL_NVLINK_DEVICE_INFO_DEVICE_ID_FLAGS_PCI`.
    pub const FLAGS_PCI: u32 = 1;
}

/// `NV2080_CTRL_NVLINK_LINK_STATUS_INFO` fields (`ctrl2080nvlink.h` A :292-348): the same in A and B but for B's
/// trailing `nvlpwIdx`.
mod link {
    pub const CAPS_TBL: usize = 0x00;
    pub const PHY_TYPE: usize = 0x04;
    pub const SUBLINK_WIDTH: usize = 0x05;
    pub const LINK_STATE: usize = 0x08;
    pub const RX_SUBLINK: usize = 0x0c;
    pub const TX_SUBLINK: usize = 0x0d;
    pub const LANE_REVERSAL: usize = 0x0e;
    pub const NVLINK_VERSION: usize = 0x0f;
    pub const NCI_VERSION: usize = 0x10;
    pub const PHY_VERSION: usize = 0x11;
    pub const LINK_CLOCK_KHZ: usize = 0x14;
    pub const COMMON_CLOCK_KHZ: usize = 0x18;
    pub const REF_CLK_KHZ: usize = 0x1c;
    pub const COMMON_CLOCK_MHZ: usize = 0x20;
    pub const LINE_RATE_MBPS: usize = 0x24;
    pub const LINK_CLOCK_MHZ: usize = 0x28;
    pub const REF_CLK_TYPE: usize = 0x2c;
    pub const DATA_RATE_KIBPS: usize = 0x30;
    pub const REF_CLK_MHZ: usize = 0x34;
    pub const CONNECTED: usize = 0x38;
    pub const LOOP_PROPERTY: usize = 0x39;
    pub const REMOTE_LINK_NUMBER: usize = 0x3a;
    pub const LOCAL_LINK_NUMBER: usize = 0x3b;
    pub const REMOTE_LINK_SID: usize = 0x40;
    pub const LANE_RXDET: usize = 0x50;
    pub const MIN_L1: usize = 0x54;
    pub const MAX_L1: usize = 0x58;
    pub const L1_UNITS: usize = 0x5c;
    pub const REMOTE: usize = 0x60;
    /// `NV2080_CTRL_NVLINK_STATUS_PHY_NVHS`, `NV2080_CTRL_NVLINK_STATUS_NVHS_VERSION_1_0`.
    pub const PHY_NVHS: u8 = 1;
    pub const NVHS_VERSION_1_0: u8 = 1;
    /// `NV2080_CTRL_NVLINK_STATUS_REMOTE_LINK_NUMBER_INVALID`.
    pub const REMOTE_LINK_INVALID: u8 = 0xff;
    /// `NV2080_CTRL_NVLINK_STATUS_LOOP_PROPERTY_*`.
    pub const LOOP_NONE: u8 = 0;
    pub const LOOP_LOOPBACK: u8 = 1;
    pub const LOOP_LOOPOUT: u8 = 2;
}

/// The NVLink version a STATUS link record reports for `ipVerNvlink` (A :519-555, B :528-570): the same code, 1.0 for
/// an unknown one; 6.0 is B's only.
const fn status_version(ip: u32, layout: &StatusLayout) -> u8 {
    match ip {
        version::V2_0
        | version::V2_2
        | version::V3_0
        | version::V3_1
        | version::V4_0
        | version::V5_0 => ip as u8,
        version::V6_0 if layout.nvle_selective_at.is_some() => ip as u8,
        _ => version::V1_0 as u8,
    }
}

/// `subdeviceCtrlCmdBusGetNvlinkStatus_IMPL` (A :726-985, B :739-998) for a bare-metal GPU without MIG, after its
/// `GET_LINK_AND_CLOCK_INFO` (for [`status_links`]) was answered: writes what stock writes and keeps the caller's
/// other bytes (`bSublinkStateInst`, the UUIDs, the SIDs of unconnected links, records of other links). `remote`
/// gives the far end of a link the core library found connected. `None` for a block of another size.
///
/// Where the firmware's `GET_LINK_AND_CLOCK_INFO` has no `nvlpwIdx` (A) and the caller's block does (595, 620), each
/// link's `nvlpwIdx` is its index and `enabledNvlpwMask` the enabled links, as 620.85.02 GSP-RM answered on a GA102
/// (stock divergence SD-301).
pub fn encode_status(
    state: &KernelNvlinkLite,
    gpu_id: u32,
    lc: Option<LinkAndClock<'_>>,
    remote: impl Fn(usize) -> Option<RemoteEnd>,
    out: &mut [u8],
) -> Option<()> {
    let l = StatusLayout::for_len(out.len())?;
    let mask_bytes = 8 + 8 * l.mask_words;
    // "Initialize link mask to 0"
    idx::zero(&mut out[0x00..0x04]);
    idx::zero(&mut out[0x08..0x08 + mask_bytes]);
    if !state.present {
        return Some(());
    }
    let links = status_links(state).below(l.max_links);
    idx::put_u32(out, 0x00, links.0[0] as u32);
    gsp::put_link_mask(out, 0x08, l.mask_words, links);
    // NVLE is off on GA10x (`PDB_PROP_KNVLINK_ENCRYPTION_ENABLED` and the others)
    out[l.nvle_enabled_at] = 0;
    if let Some(at) = l.nvle_selective_at {
        out[at] = 0;
    }
    if let Some(at) = l.nvle_ready_at {
        out[at] = 0;
    }
    let Some(lc) = lc else {
        return Some(());
    };
    let ref_clk_khz = gsp::decode_ref_clk_khz(lc.layout, lc.reply).unwrap_or(0);
    let fw_nvlpw = lc.layout == Layout::R620;
    if let Some(at) = l.enabled_nvlpw_at {
        let mask = if fw_nvlpw {
            gsp::decode_enabled_nvlpw_mask(lc.layout, lc.reply).unwrap_or(0)
        } else {
            links.0[0]
        };
        idx::put_u64(out, at, mask);
    }
    for i in 0..l.max_links {
        if !links.bit(i) {
            continue;
        }
        let v = lc.link(i);
        let at = l.links_at + i * l.stride;
        let rec = &mut out[at..at + l.stride];
        let rem = remote(i);
        let mut tbl = [0u8; CAPS_TBL_SIZE];
        if state.nvlink_enabled {
            set(&mut tbl, caps::VALID);
        }
        if v.connected_to_system {
            set(&mut tbl, caps::SYSMEM_ACCESS);
            if state.ip_ver_nvlink != version::V1_0 {
                set(&mut tbl, caps::SYSMEM_ATOMICS);
            }
        }
        if rem.is_some() {
            set(&mut tbl, caps::P2P_SUPPORTED);
            set(&mut tbl, caps::P2P_ATOMICS);
        }
        if state.bridge_sensable.bit(i) {
            set(&mut tbl, caps::SLI_BRIDGE_SENSABLE);
        }
        if i < 32 && state.bridged & (1 << i) != 0 {
            set(&mut tbl, caps::SLI_BRIDGE);
        }
        set(&mut tbl, caps::POWER_STATE_L0);
        let l2_versions = matches!(
            state.ip_ver_nvlink,
            version::V2_2
                | version::V3_0
                | version::V3_1
                | version::V4_0
                | version::V5_0
                | version::V6_0
        );
        if l2_versions && state.l2_power_state {
            set(&mut tbl, caps::POWER_STATE_L2);
        }
        rec[link::CAPS_TBL] = tbl[0];
        rec[link::CAPS_TBL + 1] = tbl[1];
        rec[link::PHY_TYPE] = link::PHY_NVHS;
        rec[link::SUBLINK_WIDTH] = v.sublink_width;
        idx::put_u32(rec, link::LINK_STATE, v.link_state);
        rec[link::TX_SUBLINK] = v.tx_sublink_state as u8;
        rec[link::RX_SUBLINK] = v.rx_sublink_state as u8;
        if let Some(n) = l.nvlpw_idx {
            idx::put_u32(rec, n, if fw_nvlpw { v.nvlpw_idx } else { i as u32 });
        }
        rec[link::LANE_REVERSAL] = u8::from(v.lane_reversal);
        let ver = status_version(state.ip_ver_nvlink, &l);
        rec[link::NVLINK_VERSION] = ver;
        rec[link::NCI_VERSION] = ver;
        rec[link::PHY_VERSION] = link::NVHS_VERSION_1_0;
        rec[link::CONNECTED] = 0;
        rec[link::REMOTE_LINK_NUMBER] = link::REMOTE_LINK_INVALID;
        idx::put_u64(rec, link::REMOTE + dev::DEVICE_TYPE, DEVICE_TYPE_NONE);
        rec[link::LOCAL_LINK_NUMBER] = i as u8;
        // the core library's receiver-detect lanes: none without it
        idx::put_u32(rec, link::LANE_RXDET, 0);
        super::nvlink::put_local_device_info(rec, 0, gpu_id, state.pci_device_id);
        idx::put_u32(rec, link::LINK_CLOCK_KHZ, v.link_clock_khz);
        idx::put_u32(rec, link::REF_CLK_KHZ, ref_clk_khz);
        let common_khz = v.link_clock_khz / 16;
        idx::put_u32(rec, link::COMMON_CLOCK_KHZ, common_khz);
        idx::put_u32(rec, link::COMMON_CLOCK_MHZ, common_khz / 1000);
        idx::put_u32(rec, link::LINE_RATE_MBPS, v.line_rate_mbps);
        idx::put_u32(rec, link::LINK_CLOCK_MHZ, v.link_clock_mhz);
        idx::put_u32(rec, link::DATA_RATE_KIBPS, v.data_rate_kibps);
        rec[link::REF_CLK_TYPE] = v.ref_clk_type;
        idx::put_u32(rec, link::REF_CLK_MHZ, v.req_link_clock_mhz);
        idx::put_u32(rec, link::MIN_L1, v.min_l1_threshold);
        idx::put_u32(rec, link::MAX_L1, v.max_l1_threshold);
        idx::put_u32(rec, link::L1_UNITS, v.l1_threshold_units);
        let Some(r) = rem else {
            continue;
        };
        rec[link::CONNECTED] = 1;
        rec[link::REMOTE_LINK_NUMBER] = r.link_number;
        idx::put_u64(rec, link::REMOTE_LINK_SID, r.chip_sid);
        let remote_at = link::REMOTE;
        idx::put_u32(rec, remote_at + dev::DOMAIN, r.domain);
        idx::put_u16(rec, remote_at + dev::BUS, u16::from(r.bus));
        idx::put_u16(rec, remote_at + dev::DEVICE, u16::from(r.device));
        idx::put_u16(rec, remote_at + dev::FUNCTION, u16::from(r.function));
        idx::put_u32(rec, remote_at + dev::PCI_DEVICE_ID, r.pci_device_id);
        idx::put_u64(rec, remote_at + dev::DEVICE_TYPE, r.device_type);
        if r.pci_device_id != 0 {
            let flags = idx::u32(rec, remote_at + dev::ID_FLAGS) | dev::FLAGS_PCI;
            idx::put_u32(rec, remote_at + dev::ID_FLAGS, flags);
        }
        if idx::u32(rec, remote_at + dev::ID_FLAGS) & dev::FLAGS_PCI != 0 && !r.loopback_supported {
            rec[link::LOOP_PROPERTY] = link::LOOP_NONE;
            continue;
        }
        rec[link::LOOP_PROPERTY] = if usize::from(r.link_number) == i {
            link::LOOP_LOOPBACK
        } else {
            link::LOOP_LOOPOUT
        };
    }
    Some(())
}

#[cfg(test)]
#[path = "nvlink_gsp_ctrl_tests.rs"]
mod tests;
