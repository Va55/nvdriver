//! Controls of the client object (NV01_ROOT, class RmClientResource) that the test
//! workload issues before it allocates its first device.
//!
//! | command | original handler | body |
//! |---|---|---|
//! | 0x101 (deprecated) | converter found by `_nv000745rm`, runs 0x13e | [`build_version`] |
//! | 0x13e | `_nv019691rm` | [`build_version_v2`] |
//! | 0x1f0 | `_nv019699rm` | [`features`] |
//! | 0x201 | `_nv019623rm` -> `_nv031389rm` | [`attached_ids`] |
//! | 0x202 | `_nv019626rm` -> `_nv031409rm` | [`id_info`] |
//! | 0x205 | `_nv019625rm` -> `_nv031410rm` | [`id_info_v2`] |
//! | 0x214 | `_nv019633rm` -> `_nv031430rm` | [`probed_ids`] |
//! | 0x215 | `_nv019618rm` | [`attach_ids`] |
//! | 0x288 | `_nv019622rm` -> `_nv031370rm` | [`active_device_ids`] |
//! | 0xa04 | `_nv019686rm` -> `_nv031322rm` | [`boost_group_info`] |
//! | 0xd04 | `_nv019597rm` -> `_nv019599rm` | [`ShareList::set_inherited`] |
//! | 0x136 | `_nv019698rm` | [`fabric_status`] |
//! | 0x216 | `_nv019619rm` -> `_nv031389rm` | [`detach_ids`] |
//! | 0x27b | `_nv019630rm` | [`memop_enable`] |
//! | 0x274 | `cliresCtrlCmdGpuGetUuidInfo_IMPL` | [`gpu_uuid_info`] |
//!
//! The handlers read the GPU manager's probed table, its attached-GPU table and a few
//! fields of each attached GPU object; [`SystemView`] supplies exactly those inputs.
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

pub const MAX_GPUS: usize = 32;
pub const INVALID_ID: u32 = 0xffff_ffff;
/// `NV0000_CTRL_GPU_ATTACH_ALL_PROBED_IDS`.
pub const ATTACH_ALL_PROBED: u32 = 0xffff;
/// Default `force_p2p` override bitmask (`0x11` = PCIe BAR1 P2P Read + Write unlocked).
pub const FORCE_P2P_DEFAULT: u32 = 0x11;
/// Opt-in bit in `force_p2p` (`0x211`) to advertise PCIe P2P Atomics (`NV0000_CTRL_SYSTEM_GET_P2P_CAPS_ATOMICS_SUPPORTED`).
pub const FORCE_P2P_ATOMICS_BIT: u32 = 0x200;
/// `NV0000_CTRL_SYSTEM_GET_P2P_CAPS_ATOMICS_SUPPORTED` (bit 4).
pub const P2P_CAPS_ATOMICS_SUPPORTED: u32 = 1 << 4;

/// PCIe read/write capability status (NV0000_P2P_CAPS_STATUS_*).
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PcieP2pStatus {
    Allowed = 0,
    RootPortErratum = 3,
    Unsupported = 5,
}

pub const CMD_BUILD_VERSION: u32 = 0x101;
pub const CMD_SYSTEM_CPU_INFO: u32 = 0x102;
pub const CMD_P2P_GET_CAPS_V2: u32 = 0x127;
pub const CMD_P2P_GET_CAPS_V2_EXT: u32 = 0x12b;
pub const CMD_BUILD_VERSION_V2: u32 = 0x13e;
/// `NV0000_CTRL_CMD_GPU_GET_UUID_INFO`.
pub const CMD_GPU_UUID_INFO: u32 = 0x274;
pub const CMD_FABRIC_STATUS: u32 = 0x136;
pub const CMD_P2P_CAPS_MATRIX: u32 = 0x13a;
/// `NV0000_CTRL_CMD_SYSTEM_GET_PRIVILEGED_STATUS` (1 byte).
pub const CMD_PRIVILEGED_STATUS: u32 = 0x135;
/// `NV0000_CTRL_CMD_CLIENT_GET_HANDLE_INFO` (16 bytes).
pub const CMD_CLIENT_GET_HANDLE_INFO: u32 = 0xd02;
/// `NV0000_CTRL_CMD_CLIENT_GET_CHILD_HANDLE` (12 bytes).
pub const CMD_CLIENT_GET_CHILD_HANDLE: u32 = 0xd05;
pub const CMD_FEATURES: u32 = 0x1f0;
pub const CMD_ATTACHED_IDS: u32 = 0x201;
pub const CMD_ID_INFO: u32 = 0x202;
pub const CMD_DEVICE_IDS: u32 = 0x204;
pub const CMD_GET_DEVICE_IDS: u32 = CMD_DEVICE_IDS;
pub const CMD_ID_INFO_V2: u32 = 0x205;
pub const CMD_PROBED_IDS: u32 = 0x214;
pub const CMD_ATTACH_IDS: u32 = 0x215;
pub const CMD_DETACH_IDS: u32 = 0x216;
pub const CMD_GET_PCI_INFO: u32 = 0x21b;
pub const CMD_QUERY_DRAIN_STATE: u32 = 0x279;
pub const CMD_MEMOP_ENABLE: u32 = 0x27b;
pub const CMD_ACTIVE_DEVICE_IDS: u32 = 0x288;
pub const CMD_WAIT_ATTACH_NODES: u32 = 0x289;
pub const CMD_GSYNC_ATTACHED_IDS: u32 = 0x301;
pub const CMD_GSYNC_GET_ATTACHED_IDS: u32 = CMD_GSYNC_ATTACHED_IDS;
pub const CMD_BOOST_GROUP_INFO: u32 = 0xa04;
pub const CMD_GET_ACCOUNTING_STATE: u32 = 0xb02;
pub const CMD_GET_ACCOUNTING_PIDS: u32 = 0xb04;
/// `NV0000_CTRL_CMD_GPUACCT_GET_PROC_ACCOUNTING_INFO` (48 bytes).
pub const CMD_GET_PROC_ACCOUNTING_INFO: u32 = 0x0b03;
/// `NV0000_CTRL_CMD_GPUACCT_GET_PROC_ACCOUNTING_INFO_V2` (64 bytes, 615/620 interfaces).
pub const CMD_GET_PROC_ACCOUNTING_INFO_V2: u32 = 0x0b06;
pub const CMD_SET_INHERITED_SHARE_POLICY: u32 = 0xd04;
/// `NV0000_CTRL_CMD_SYSTEM_GET_CLASSLIST` (132 bytes).
pub const CMD_SYSTEM_CLASSLIST: u32 = 0x108;
/// `NV0000_CTRL_CMD_SYSTEM_GET_PLATFORM_TYPE` (4 bytes).
pub const CMD_PLATFORM_TYPE: u32 = 0x111;
/// `NV0000_CTRL_CMD_SYSTEM_GPS_GET_PERF_SENSORS` (148 bytes).
pub const CMD_GPS_PERF_SENSORS: u32 = 0x12c;
/// `NV0000_CTRL_CMD_SYSTEM_GPS_GET_EXTENDED_PERF_SENSORS` (148 bytes).
pub const CMD_GPS_EXTENDED_PERF_SENSORS: u32 = 0x12e;
/// `NV0000_CTRL_CMD_SYSTEM_GPS_GET_FRM_DATA` (514 bytes).
pub const CMD_GPS_FRM_DATA: u32 = 0x12f;
/// `NV0000_CTRL_CMD_SYSTEM_GET_GPUS_POWER_STATUS` (65 bytes).
pub const CMD_GPUS_POWER_STATUS: u32 = 0x134;
/// `NV0000_CTRL_CMD_GPU_GET_INIT_STATUS` (8 bytes).
pub const CMD_GPU_INIT_STATUS: u32 = 0x203;
/// `NV0000_CTRL_CMD_GPU_GET_NVLINK_BW_MODE` (2 bytes).
pub const CMD_NVLINK_BW_MODE: u32 = 0x287;
/// `NV0000_CTRL_CMD_GSYNC_GET_ID_INFO` (12 bytes).
pub const CMD_GSYNC_ID_INFO: u32 = 0x302;
/// `NV0000_CTRL_CMD_SYNC_GPU_BOOST_INFO` (1 byte).
pub const CMD_SYNC_GPU_BOOST_INFO: u32 = 0xa01;

/// Client-object commands with a body in this module.
pub const IMPLEMENTED: [u32; 22] = [
    CMD_FABRIC_STATUS,
    CMD_P2P_GET_CAPS_V2,
    CMD_P2P_CAPS_MATRIX,
    CMD_DETACH_IDS,
    CMD_GET_PCI_INFO,
    CMD_QUERY_DRAIN_STATE,
    CMD_MEMOP_ENABLE,
    CMD_BUILD_VERSION,
    CMD_BUILD_VERSION_V2,
    CMD_FEATURES,
    CMD_ATTACHED_IDS,
    CMD_ID_INFO,
    CMD_ID_INFO_V2,
    CMD_PROBED_IDS,
    CMD_ATTACH_IDS,
    CMD_ACTIVE_DEVICE_IDS,
    CMD_WAIT_ATTACH_NODES,
    CMD_BOOST_GROUP_INFO,
    CMD_GET_ACCOUNTING_STATE,
    CMD_GET_ACCOUNTING_PIDS,
    CMD_GET_PROC_ACCOUNTING_INFO,
    CMD_SET_INHERITED_SHARE_POLICY,
];

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

use crate::rmapi::abi;

/// Strings the original returns for 0x13e and 0x101 (read from its replies under emulation).
/// A driver that presents the 580.178.04 interface has to report this identity: the
/// userspace libraries compare the driver version string with their own.
pub const DRIVER_VERSION: &[u8] = b"580.178.04";
pub const VERSION: &[u8] = b"rel/gpu_drv/r580/r582_73-627";
pub const DRIVER_BRANCH: &[u8] = b"r582_73";
pub const TITLE: &[u8] = b"Private r582_73 rel/gpu_drv/r580/r582_73-627 unknown";
pub const CHANGELIST: u32 = 0x024a_e753;
/// The same three strings with their terminators, as 0x101 copies them out.
pub const DRIVER_VERSION_Z: &[u8] = b"580.178.04\0";
pub const VERSION_Z: &[u8] = b"rel/gpu_drv/r580/r582_73-627\0";
pub const TITLE_Z: &[u8] = b"Private r582_73 rel/gpu_drv/r580/r582_73-627 unknown\0";

const MAX_DRIVER_VERSION_LEN: usize = 63;

/// Returns `true` when `version` is a non-empty ASCII version string of digits and dots
/// (e.g. `"620.73.04"`, `"580.178.04"`, `"570.124.06"`), starting and ending with a digit
/// and without consecutive dots, within the 63-byte wire field limit.
pub fn is_valid_version_bytes(version: &[u8]) -> bool {
    if version.is_empty() || version.len() > MAX_DRIVER_VERSION_LEN {
        return false;
    }
    if !version[0].is_ascii_digit() || !version[version.len() - 1].is_ascii_digit() {
        return false;
    }
    let mut prev_dot = false;
    for &b in version {
        if b == b'.' {
            if prev_dot {
                return false;
            }
            prev_dot = true;
        } else if b.is_ascii_digit() {
            prev_dot = false;
        } else {
            return false;
        }
    }
    true
}

/// Validates a NUL-terminated 64-byte version string field (`NV_ESC_CHECK_VERSION_STR`)
/// and returns its byte length excluding the NUL terminator.
pub fn parse_cstr_version(field: &[u8; 64]) -> Option<usize> {
    let len = field.iter().position(|&b| b == 0)?;
    is_valid_version_bytes(&field[..len]).then_some(len)
}

/// Thread-safe driver version configuration and auto-negotiation policy store.
///
/// Uses a writer spinlock (`write_lock`) paired with an even/odd seqlock (`seq`) so
/// readers (`copy_version`, `copy_configured`) and writers (`set_override`,
/// `set_configured`) observe a complete, tear-free `(bytes, len)` snapshot in unit tests.
/// In kernel builds (`nvidia_rs.ko`, `nv_rs_edu_test.ko`), every read/write of
/// `GLOBAL_VERSION_STORE` is additionally serialized by the leaf `nv_rs_version_lock`
/// mutex (`kernel-open/nvidia/rmapi_node.c`) so a preempted writer cannot livelock a
/// same-CPU reader under `CONFIG_PREEMPT` / `PREEMPT_RT`.
pub struct VersionStore {
    seq: AtomicUsize,
    write_lock: AtomicBool,
    configured_buf: [AtomicU8; 64],
    configured_len: AtomicUsize,
    override_buf: [AtomicU8; 64],
    override_len: AtomicUsize,
    auto_mode: AtomicBool,
    strict_check: AtomicBool,
}

impl Default for VersionStore {
    fn default() -> Self {
        Self::new()
    }
}

impl VersionStore {
    pub const fn new() -> Self {
        Self {
            seq: AtomicUsize::new(0),
            write_lock: AtomicBool::new(false),
            configured_buf: [const { AtomicU8::new(0) }; 64],
            configured_len: AtomicUsize::new(0),
            override_buf: [const { AtomicU8::new(0) }; 64],
            override_len: AtomicUsize::new(0),
            auto_mode: AtomicBool::new(false),
            strict_check: AtomicBool::new(false),
        }
    }

    fn write_slot(&self, buf: &[AtomicU8; 64], len_atom: &AtomicUsize, version: &[u8]) {
        while self
            .write_lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        let mut len = 0usize;
        for &b in version.iter().take(MAX_DRIVER_VERSION_LEN) {
            if b == 0 {
                break;
            }
            len += 1;
        }
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
        core::sync::atomic::fence(Ordering::SeqCst);
        let mut i = 0usize;
        while i < len {
            buf[i].store(version[i], Ordering::Relaxed);
            i += 1;
        }
        buf[len].store(0, Ordering::Relaxed);
        len_atom.store(len, Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
        self.write_lock.store(false, Ordering::Release);
    }

    fn copy_slot(&self, buf: &[AtomicU8; 64], len_atom: &AtomicUsize, out: &mut [u8; 64]) -> usize {
        let mut tmp = [0u8; 64];
        loop {
            let s1 = self.seq.load(Ordering::Acquire);
            if (s1 & 1) != 0 {
                core::hint::spin_loop();
                continue;
            }
            let len = len_atom.load(Ordering::Relaxed).min(MAX_DRIVER_VERSION_LEN);
            let mut i = 0usize;
            while i < len {
                tmp[i] = buf[i].load(Ordering::Relaxed);
                i += 1;
            }
            core::sync::atomic::fence(Ordering::SeqCst);
            let s2 = self.seq.load(Ordering::Relaxed);
            if s1 == s2 {
                if len == 0 {
                    // nothing configured: the version of the interface presented (580.178.04 / 615.71.09)
                    let version = abi::identity(abi::current()).driver_version;
                    crate::le::idx::copy(&mut out[..version.len()], version);
                    out[version.len()] = 0;
                    return version.len();
                }
                crate::le::idx::copy(&mut out[..len], &tmp[..len]);
                out[len] = 0;
                return len;
            }
            core::hint::spin_loop();
        }
    }

    /// Sets the configured driver version (module-init `driver_version=` or `auto`
    /// default derived from `gsp_abi`) used for GSP firmware selection.
    pub fn set_configured(&self, version: &[u8]) {
        self.write_slot(&self.configured_buf, &self.configured_len, version);
    }

    /// Copies the configured driver version string (with trailing NUL) into `out` and
    /// returns its byte length excluding the NUL terminator.
    pub fn copy_configured(&self, out: &mut [u8; 64]) -> usize {
        self.copy_slot(&self.configured_buf, &self.configured_len, out)
    }

    pub fn set_override(&self, version: &[u8]) {
        self.write_slot(&self.override_buf, &self.override_len, version);
    }

    pub fn copy_version(&self, out: &mut [u8; 64]) -> usize {
        self.copy_slot(&self.override_buf, &self.override_len, out)
    }

    /// `driver_version=auto` with a pre-GSP GPU (Maxwell..Volta) present: R590+ userspace
    /// dropped those GPUs, so the only userspace that can drive one is R580. Reports
    /// [`PRE_GSP_AUTO_DRIVER_VERSION`] instead of the `gsp_abi`-derived default, but only
    /// while nothing has been negotiated (the reported version still equals the configured
    /// one and no auto-mode negotiation has run). The configured version is left alone because it also selects GSP-RM firmware.
    /// Returns whether the reported version changed.
    pub fn prefer_pre_gsp_auto_default(&self) -> bool {
        if !self.is_auto_mode() {
            return false;
        }
        let mut cur = [0u8; 64];
        let cur_len = self.copy_version(&mut cur);
        let mut cfg = [0u8; 64];
        let cfg_len = self.copy_configured(&mut cfg);
        if !crate::le::idx::eq(&cur[..cur_len], &cfg[..cfg_len])
            || crate::le::idx::eq(&cur[..cur_len], PRE_GSP_AUTO_DRIVER_VERSION)
        {
            return false;
        }
        self.set_override(PRE_GSP_AUTO_DRIVER_VERSION);
        true
    }

    pub fn sync_auto_booted(&self, version: &[u8]) {
        if !self.is_auto_mode() || version.is_empty() {
            return;
        }
        // Keep the configured firmware preference untouched so later adapter starts do not
        // inherit another card's fallback; the reported default tracks the booted
        // release. A client's negotiation is per-file (#1581) and never freezes this.
        self.set_override(version);
    }

    pub fn set_auto_mode(&self, auto: bool) {
        self.auto_mode.store(auto, Ordering::Release);
    }

    pub fn is_auto_mode(&self) -> bool {
        self.auto_mode.load(Ordering::Acquire)
    }

    pub fn set_strict_check(&self, strict: bool) {
        self.strict_check.store(strict, Ordering::Release);
    }

    pub fn is_strict_check(&self) -> bool {
        self.strict_check.load(Ordering::Acquire)
    }

    fn copy_effective_with_strict(
        &self,
        out: &mut [u8; 64],
        negotiated: Option<&[u8]>,
        strict: bool,
    ) -> usize {
        if !strict {
            if let Some(neg) = negotiated {
                let len = neg
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(neg.len())
                    .min(MAX_DRIVER_VERSION_LEN);
                if len > 0 {
                    crate::le::idx::copy(&mut out[..len], &neg[..len]);
                    out[len] = 0;
                    return len;
                }
            }
        }
        self.copy_version(out)
    }

    /// Copies `negotiated` (if present and non-empty when not in strict mode) or falls
    /// back to [`Self::copy_version`]. Returns the byte length excluding NUL.
    pub fn copy_effective(&self, out: &mut [u8; 64], negotiated: Option<&[u8]>) -> usize {
        self.copy_effective_with_strict(out, negotiated, self.is_strict_check())
    }

    fn rewrite_mismatch_reply(version_string: &mut [u8; 64], active_ver: &[u8]) {
        version_string[63] = 0;
        for byte in version_string.iter_mut() {
            if *byte == 0 {
                break;
            }
            if *byte < 0x20 || *byte == 0x7f {
                *byte = b'?';
            }
        }
        crate::le::idx::copy(&mut version_string[..active_ver.len()], active_ver);
        version_string[active_ver.len()] = 0;
    }

    /// Executes `NV_ESC_CHECK_VERSION_STR` (`0xd2`) against `bytes`.
    ///
    /// `record_negotiated` stores the per-file negotiated version before any global
    /// auto-mode fallback update or reply encoding occurs; returning `false` aborts
    /// the request with `-ENOMEM` (`-12`) leaving both the global fallback and
    /// `bytes` unchanged.
    pub fn perform_version_check(
        &self,
        bytes: &mut [u8],
        per_file_negotiated: Option<&[u8]>,
        record_negotiated: impl FnOnce(&[u8]) -> bool,
    ) -> i32 {
        let Ok(mut request) = <nv_rs_abi::RmApiVersion as nv_rs_abi::Wire>::decode(bytes) else {
            return -22; // EINVAL
        };
        request.reply = 1;
        let exact = request.cmd == 0;
        let relaxed = request.cmd == u32::from(b'1');
        let query = request.cmd == u32::from(b'2');
        let strict = self.is_strict_check();
        let mut ver_buf = [0u8; 64];
        let ver_len = self.copy_effective_with_strict(&mut ver_buf, per_file_negotiated, strict);
        let active_ver = &ver_buf[..ver_len];

        if query {
            crate::le::idx::copy(&mut request.version_string[..ver_len], active_ver);
            request.version_string[ver_len] = 0;
            if nv_rs_abi::Wire::encode(&request, bytes).is_err() {
                return -22;
            }
            return 0;
        }

        if !strict && (exact || relaxed) {
            if let Some(in_len) = parse_cstr_version(&request.version_string) {
                let mut neg = [0u8; 64];
                crate::le::idx::copy(&mut neg[..in_len], &request.version_string[..in_len]);
                let neg_slice = &neg[..in_len];
                if !record_negotiated(neg_slice) {
                    return -12; // ENOMEM
                }
                // Per-file only (#1581): the negotiation above is recorded for
                // this file; it must not change the version every later
                // process sees. The global override stays the boot-time
                // default (sync_auto_booted / pre-GSP preference), as stock
                // keeps its compiled-in version string stateless here.
                if nv_rs_abi::Wire::encode(&request, bytes).is_err() {
                    return -22;
                }
                return 0;
            }
            let matches_cstr = |expected: &[u8]| -> bool {
                let mut idx = 0usize;
                while idx < expected.len() {
                    if request.version_string[idx] != expected[idx] {
                        return false;
                    }
                    idx += 1;
                }
                request.version_string[expected.len()] == 0
            };
            let mut echoed_match = matches_cstr(active_ver);
            if !echoed_match && !self.is_auto_mode() {
                let mut cfg_buf = [0u8; 64];
                let cfg_len = self.copy_configured(&mut cfg_buf);
                echoed_match = matches_cstr(&cfg_buf[..cfg_len]);
            }
            if echoed_match {
                if nv_rs_abi::Wire::encode(&request, bytes).is_err() {
                    return -22;
                }
                return 0;
            }
            Self::rewrite_mismatch_reply(&mut request.version_string, active_ver);
            if nv_rs_abi::Wire::encode(&request, bytes).is_err() {
                return -22;
            }
            return -22;
        }

        let mut matched = false;
        // Stock NVIDIA `RmPerformVersionCheck` semantics (used when `strict_version_check=1`):
        // - `cmd == 0` (`NV_RM_API_VERSION_CMD_STRICT`): exact full-string match through `\0`.
        // - `cmd == '1'` (`NV_RM_API_VERSION_CMD_RELAXED`): major-version prefix match up to the
        //   first `'.'` (so e.g. `580.999.99` matches `580.178.04` while `570.178.04` fails).
        // - `cmd == '2'` (`NV_RM_API_VERSION_CMD_QUERY`): handled above, returns active version.
        for (i, &expected) in active_ver.iter().chain(core::iter::once(&0)).enumerate() {
            let actual = request.version_string[i];
            if actual != expected {
                break;
            }
            if expected == 0 || (relaxed && expected == b'.') {
                matched = true;
                break;
            }
        }
        if matched {
            if !record_negotiated(active_ver) {
                return -12; // ENOMEM
            }
        } else {
            Self::rewrite_mismatch_reply(&mut request.version_string, active_ver);
        }
        if nv_rs_abi::Wire::encode(&request, bytes).is_err() {
            return -22;
        }
        if matched {
            0
        } else {
            -22
        }
    }
}

/// The userspace release that still supports pre-GSP GPUs (R590+ dropped Maxwell..Volta).
pub const PRE_GSP_AUTO_DRIVER_VERSION: &[u8] = b"580.178.04";

static GLOBAL_VERSION_STORE: VersionStore = VersionStore::new();

/// See [`VersionStore::prefer_pre_gsp_auto_default`].
pub fn prefer_pre_gsp_auto_driver_version() -> bool {
    GLOBAL_VERSION_STORE.prefer_pre_gsp_auto_default()
}

pub fn global_version_store() -> &'static VersionStore {
    &GLOBAL_VERSION_STORE
}

/// Sets the module-configured driver version string (from `driver_version=` or `gsp_abi`
/// auto default), kept separate from runtime `0xd2` userspace negotiations.
pub fn set_configured_driver_version(version: &[u8]) {
    GLOBAL_VERSION_STORE.set_configured(version);
}

/// Copies the module-configured driver version string (with trailing NUL) into `out` and
/// returns its byte length excluding the NUL terminator.
pub fn copy_configured_driver_version(out: &mut [u8; 64]) -> usize {
    GLOBAL_VERSION_STORE.copy_configured(out)
}

fn version_matches_major(v: &[u8], major: &[u8]) -> bool {
    crate::le::idx::eq(v, major)
        || (v.len() > major.len()
            && crate::le::idx::eq(&v[..major.len()], major)
            && v[major.len()] == b'.')
}

/// Whether `version` names a userspace major this build has an ABI for. Empty and
/// `auto` are valid; the supported majors are 580 (R580), 615 (GMC profile), 620
/// (R620) and 621 (the compiled-in 621 profile). Unsupported majors such as 595 are
/// rejected before a device opens rather than being reported to userspace and
/// stalling it.
pub fn driver_version_major_supported(version: &[u8]) -> bool {
    let end = version
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(version.len());
    let v = &version[..end];
    if v.is_empty() || crate::le::idx::eq(v, b"auto") {
        return true;
    }
    version_matches_major(v, b"580")
        || version_matches_major(v, b"615")
        || version_matches_major(v, b"620")
        || version_matches_major(v, b"621")
}

/// Whether `version` names a userspace release a non-negotiating caller may hint at (a mapped
/// `libcuda.so.<ver>` in `driver_version=auto`, strict off): [`driver_version_major_supported`] plus
/// 610. The module serves no 610 interface of its own, but it serves 610.43.03 userspace layouts
/// (`r620_translate`'s R610 sizes; `INIT_FLAGS_MASK_R610` from 610.43.02), and a 610 libcuda on
/// the 580 GSP-RM path can open `/dev/nvidia-uvm` before (or without) a `0x101` probe, so its
/// own release is the only thing that names the open-module UVM it expects.
pub fn caller_hint_major_supported(version: &[u8]) -> bool {
    let end = version
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(version.len());
    let v = &version[..end];
    driver_version_major_supported(v) || version_matches_major(v, b"610")
}

/// Sets an optional runtime override for the reported driver version string (e.g.
/// `driver_version=580.196.07` for hosts running newer 580.x userspace). Pass an empty
/// slice to revert to the default `580.178.04`.
pub fn set_driver_version_override(version: &[u8]) {
    GLOBAL_VERSION_STORE.set_override(version);
}

/// Copies the active driver version string (with trailing NUL) into `out` and returns
/// its byte length excluding the NUL terminator.
pub fn copy_driver_version(out: &mut [u8; 64]) -> usize {
    GLOBAL_VERSION_STORE.copy_version(out)
}

pub fn set_strict_version_check(strict: bool) {
    GLOBAL_VERSION_STORE.set_strict_check(strict);
}

pub fn strict_version_check() -> bool {
    GLOBAL_VERSION_STORE.is_strict_check()
}

pub fn set_auto_driver_version(auto: bool) {
    GLOBAL_VERSION_STORE.set_auto_mode(auto);
}

pub fn is_auto_driver_version() -> bool {
    GLOBAL_VERSION_STORE.is_auto_mode()
}

/// Returns the default `driver_version=auto` string for the active GSP path.
/// When `ga10x_gsp` is enabled, GA10x GSP-RM always boots an R580 image regardless of `gsp_abi`.
pub fn default_auto_driver_version(
    ga10x_gsp_enabled: bool,
    gsp_abi: crate::gpu::gsp_rpc::GspAbiVersion,
) -> &'static [u8] {
    if ga10x_gsp_enabled {
        return PRE_GSP_AUTO_DRIVER_VERSION;
    }
    match gsp_abi {
        crate::gpu::gsp_rpc::GspAbiVersion::R580 => PRE_GSP_AUTO_DRIVER_VERSION,
        crate::gpu::gsp_rpc::GspAbiVersion::R620 => b"620.85.02",
    }
}

/// Updates the global auto-configured/reported version when GSP-RM boots a fallback 580 release.
pub fn sync_auto_booted_driver_version(version: &[u8]) {
    GLOBAL_VERSION_STORE.sync_auto_booted(version);
}

/// One entry of the GPU manager's probed table (`gpumgr+0x48`, 0x48 bytes each, 32 slots).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbedGpu {
    /// `gpuGenerate32BitId`: domain << 16 | bus << 8 | slot.
    pub gpu_id: u32,
    /// Entry field +4, returned in the third array of 0x214 (offset 0x100). It is absent
    /// from the public structure; the original returned 0 for every V100 of the capture.
    pub extra: u32,
    /// Entry byte +0x13: the GPU was excluded by the administrator.
    pub excluded: bool,
}

/// Inputs of `_nv031410rm` (gpumgrGetGpuIdInfoV2) from one attached GPU object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttachedGpu {
    /// GPU+0xca4.
    pub gpu_id: u32,
    /// GPU+0xc9c; also the bit of the attached mask.
    pub gpu_instance: u32,
    /// GPU+0xcac. The original refuses the query when this is 32.
    pub device_instance: u32,
    /// GPU+0xcb0.
    pub subdevice_instance: u32,
    /// GPU+0xca8.
    pub board_id: u32,
    /// GPU+0xcb4, reported only when `ats` is set.
    pub numa_id: u32,
    /// GPU+0x1e50.
    pub sli_status: u32,
    pub flags: IdFlags,
}

/// The conditions behind `gpuFlags`. Names follow the public
/// `NV0000_CTRL_GPU_ID_INFO_*` fields where the bit exists there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdFlags {
    /// `_nv049700rm(gpu)`: bit 6 (ATS_ENABLED) and the NUMA id.
    pub ats: bool,
    /// `_nv030934rm(gpu) & 1`: bit 0 (IN_USE).
    pub in_use: bool,
    /// `_nv031447rm(gpu) > 1`: bit 1 (LINKED_INTO_SLI_DEVICE).
    pub sli_linked: bool,
    /// GPU+0x94c: bit 2 (MOBILE).
    pub mobile: bool,
    /// GPU+0x90f: bit 3 (BOOT_MASTER).
    pub primary: bool,
    /// `_nv030277rm(gpu)` is 1 or 2 (a Quadro that is not an NVS): bit 4. The bit has no public
    /// name; the original set it for every V100 of the capture. `GpuTable::attached` sets it
    /// from [`super::brand_caps::QUADRO`].
    pub bit4: bool,
    /// GPU+0xc98 or GPU+0x92b: bit 5 (SOC).
    pub soc: bool,
    /// GPU+0x92b alone (zero framebuffer): SOC_TYPE 2 when nothing else selects a type.
    pub zero_fb: bool,
    /// GPU+0x921: SOC_TYPE 1.
    pub soc_display: bool,
    /// GPU+0x978 with GPU+0x1f58 non-null: SOC_TYPE 3.
    pub soc_display_igpu: bool,
}

impl IdFlags {
    /// R580 gpumgrGetGpuIdInfoV2: ZERO_FB implies SOC and either IGPU
    /// or, on SDM with a display engine, DISPLAY_AND_IGPU.
    pub(super) fn set_zero_fb(&mut self, display: Option<bool>) {
        self.zero_fb = display.is_some();
        self.soc_display_igpu = display == Some(true);
    }

    pub fn word(&self) -> u32 {
        let mut flags = 0;
        if self.ats {
            flags |= 0x40;
        }
        flags |= u32::from(self.in_use);
        flags |= u32::from(self.sli_linked) << 1;
        flags |= u32::from(self.mobile) << 2;
        flags |= u32::from(self.primary) << 3;
        flags |= u32::from(self.bit4) << 4;
        if self.soc || self.zero_fb {
            flags |= 0x20;
        }
        let soc_type = if self.soc_display {
            1
        } else if self.soc_display_igpu {
            3
        } else if self.zero_fb {
            2
        } else {
            0
        };
        flags | soc_type << 7
    }
}

/// Host CPU identity and cache topology for `NV0000_CTRL_CMD_SYSTEM_GET_CPU_INFO` (0x102).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostCpuInfo {
    pub cpu_type: u32,
    pub capabilities: u32,
    pub clock_mhz: u32,
    pub l1_data_cache_kb: u32,
    pub l2_data_cache_kb: u32,
    pub data_cache_line_bytes: u32,
    pub num_logical_cpus: u32,
    pub num_physical_cpus: u32,
    pub name: [u8; 52],
    pub family: u32,
    pub model: u32,
    pub stepping: u8,
    pub cores_on_die: u32,
}

impl HostCpuInfo {
    pub const fn new() -> Self {
        Self {
            cpu_type: 0,
            capabilities: 0,
            clock_mhz: 0,
            l1_data_cache_kb: 0,
            l2_data_cache_kb: 0,
            data_cache_line_bytes: 0,
            num_logical_cpus: 0,
            num_physical_cpus: 0,
            name: [0; 52],
            family: 0,
            model: 0,
            stepping: 0,
            cores_on_die: 0,
        }
    }
}

impl Default for HostCpuInfo {
    fn default() -> Self {
        Self::new()
    }
}

/// The system state the client controls report.
pub trait SystemView {
    /// Probed table in slot order; `None` ends it. At most [`MAX_GPUS`] entries are read.
    fn probed(&self, index: usize) -> Option<ProbedGpu>;
    /// Attached GPUs in ascending GPU-instance order; `None` ends it.
    fn attached(&self, index: usize) -> Option<AttachedGpu>;
    /// `os_imex_channel_count()` when `os_imex_channel_is_supported`, otherwise 0.
    fn imex_channel_count(&self) -> u32;
    /// Host CPU info reported by 0x102 (`NV0000_CTRL_CMD_SYSTEM_GET_CPU_INFO`), or `None`
    /// when host CPU facts were not probed (0x102 returns `NOT_SUPPORTED`).
    fn cpu_info(&self) -> Option<HostCpuInfo> {
        None
    }
    /// System property +0x7e (RM test-only code enabled).
    fn test_only_code(&self) -> bool {
        false
    }
    /// System property +0x67, reported by 0x27b.
    fn memop(&self) -> bool {
        false
    }
    /// `OBJSYS::rmInstanceId`, reported by 0x139.
    fn rm_instance_id(&self) -> u64 {
        0
    }
    /// Configurable PCIe P2P override (`force_p2p`, default `0x11`; `0x211` adds P2P Atomics).
    fn force_p2p(&self) -> u32 {
        FORCE_P2P_DEFAULT
    }
    /// Whether the stock RM in this GPU table's place is the open kernel module's: every probed GPU is one it
    /// drives (Turing and later; it refuses the pre-GSP families, which only the closed driver runs). A table without
    /// facts for a GPU, or without GPUs, does not count as one.
    fn open_kernel_rm(&self) -> bool {
        false
    }
    /// Whether the GPU's chip has no PCIe P2P mailbox; a GPU whose chip is not known has one.
    fn lacks_p2p_mailbox(&self, _gpu_id: u32) -> bool {
        false
    }
    /// Read/write availability of raw-BAR PCIe P2P between the two GPUs.
    fn pcie_p2p_status(&self, _gpu_a: u32, _gpu_b: u32) -> PcieP2pStatus {
        if (self.force_p2p() & FORCE_P2P_DEFAULT) != 0 {
            PcieP2pStatus::Allowed
        } else {
            PcieP2pStatus::Unsupported
        }
    }
    /// Whether PCIe P2P hardware atomics are opted in (`FORCE_P2P_ATOMICS_BIT`) and permitted between
    /// `gpu_a` and `gpu_b`, with the AtomicOp requester enabled on both.
    fn pcie_p2p_atomics_allowed(&self, gpu_a: u32, gpu_b: u32) -> bool {
        self.pcie_p2p_status(gpu_a, gpu_b) == PcieP2pStatus::Allowed
            && (self.force_p2p() & FORCE_P2P_ATOMICS_BIT) != 0
    }
    /// Whether `gpu_a` and `gpu_b` have active NVLink links in both directions.
    fn has_reciprocal_nvlink(&self, gpu_a: u32, gpu_b: u32) -> bool {
        gpu_a != gpu_b
            && self.nvlink_link_mask(gpu_a, gpu_b) != 0
            && self.nvlink_link_mask(gpu_b, gpu_a) != 0
    }
    /// 6-bit mask of active NVLink links from `local_gpu` to `remote_gpu` (0 if PCIe-only).
    fn nvlink_link_mask(&self, _local_gpu: u32, _remote_gpu: u32) -> u8 {
        0
    }
    /// The local GV100's optimal copy-engine mask for this peer. Zero means the
    /// GPU has no usable assignment. None selects the existing fixed policy,
    /// which also applies while the GV100 CE map is not loaded.
    fn nvlink_optimal_ce_mask(&self, _local_gpu: u32, _remote_gpu: u32) -> Option<u32> {
        None
    }
    /// Whether the GPU's chip has peer ids for extended GPU memory (GH100 and later).
    fn has_egm_peer_ids(&self, _gpu_id: u32) -> bool {
        false
    }
    /// System properties +0x6c, +0x6d and +0x6e, which select the fabric status of 0x136.
    fn fabric(&self) -> [bool; 3] {
        [false; 3]
    }
    /// The GID bytes of GPU `gpu_id` ([`crate::rmapi::gpu::GpuFacts::gid_uuid`]), `None` for a GPU without them.
    fn gid_uuid(&self, _gpu_id: u32) -> Option<[u8; 16]> {
        None
    }
    /// PCI `(domain, bus, slot)` for a probed GPU (`_nv031429rm`, 0x21b).
    fn pci_info(&self, gpu_id: u32) -> Option<(u32, u16, u16)> {
        (0..MAX_GPUS)
            .map_while(|index| self.probed(index))
            .find(|gpu| gpu.gpu_id == gpu_id)
            .map(|gpu| {
                (
                    gpu.gpu_id >> 16,
                    ((gpu.gpu_id >> 8) & 0xff) as u16,
                    (gpu.gpu_id & 0xff) as u16,
                )
            })
    }
    /// The probed-GPU slot `gpumgrGetGpuInitStatus` finds for `gpu_id` (620.85.02 `gpu_mgr.c:2774-2786`):
    /// `None` when no slot holds it, `Some(None)` when its init was never attempted, `Some(Some(status))`
    /// for the recorded init status. This default knows only the attached GPUs as initialized, and the id
    /// of a free slot (`INVALID_ID`) as never attempted.
    fn init_status(&self, gpu_id: u32) -> Option<Option<NvStatus>> {
        if (0..MAX_GPUS)
            .map_while(|index| self.attached(index))
            .any(|gpu| gpu.gpu_id == gpu_id)
        {
            return Some(Some(status::OK));
        }
        let mut slots = 0;
        let mut found = false;
        for gpu in (0..MAX_GPUS).map_while(|index| self.probed(index)) {
            slots += 1;
            found |= gpu.gpu_id == gpu_id;
        }
        (found || (gpu_id == INVALID_ID && slots < MAX_GPUS)).then_some(None)
    }
}

/// 0x21b `NV0000_CTRL_CMD_GPU_GET_PCI_INFO` (`_nv019632rm` -> `_nv031429rm`, 12 bytes):
/// input `gpuId` (+0), outputs `domain` (+4, u32), `bus` (+8, u16), `slot` (+10, u16).
pub fn get_pci_info<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 12 {
        return status::INVALID_PARAM_STRUCT;
    }
    let gpu_id = get(params, 0);
    let Some((domain, bus, slot)) = system.pci_info(gpu_id) else {
        return status::OBJECT_NOT_FOUND;
    };
    put(params, 4, domain);
    crate::le::idx::put_u16(params, 8, bus);
    crate::le::idx::put_u16(params, 10, slot);
    status::OK
}

/// 0x274 `NV0000_CTRL_CMD_GPU_GET_UUID_INFO` (272 bytes): `gpuUuid[256]` (+0) and `flags` (+0x100) in, `gpuId`
/// (+0x104), `deviceInstance` (+0x108) and `subdeviceInstance` (+0x10c) out.
///
/// `cliresCtrlCmdGpuGetUuidInfo_IMPL` (620.85.02 `client_resource.c:5180-5197`; 580.178.04 `:4587-4605`) takes the
/// GPU from `gpumgrGetGpuFromUuid` (620.85.02 `gpu_mgr.c:2484-2527`; 580.178.04 `:2424-2467`), which walks the
/// attached GPUs in GPU-instance order and asks each for its GID in the caller's format (`gpuGetGidInfo`,
/// `gpu.c:5391-5455`). That call refuses a SHA-256 type (flags bit 2), and a refusal ends the walk with no GPU, so
/// such a query finds nothing while any GPU is attached. A GID equal to the leading bytes of `gpuUuid` names the GPU:
/// 16 bytes for FORMAT BINARY (flags bits 1:0 == 2), otherwise the 41-byte `GPU-` text with its NUL
/// (`NV_UUID_STR_LEN`, `transformGidToUserFriendlyString`). No GPU is OBJECT_NOT_FOUND, with the outputs untouched.
pub fn gpu_uuid_info<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 272 {
        return status::INVALID_PARAM_STRUCT;
    }
    let flags = get(params, 0x100);
    for index in 0..MAX_GPUS {
        let Some(gpu) = system.attached(index) else {
            break;
        };
        if flags & 4 != 0 {
            return status::OBJECT_NOT_FOUND;
        }
        let Some(uuid) = system.gid_uuid(gpu.gpu_id) else {
            return status::OBJECT_NOT_FOUND;
        };
        // the text form's NUL is the zero byte after it
        let mut gid = [0u8; 41];
        let len = if flags & 3 == 2 {
            crate::le::idx::copy(&mut gid[..16], &uuid);
            16
        } else {
            crate::rmapi::gpu::write_uuid_text(&mut gid, b"GPU-", &uuid) + 1
        };
        if crate::le::idx::eq(&params[..len], &gid[..len]) {
            put(params, 0x104, gpu.gpu_id);
            put(params, 0x108, gpu.device_instance);
            put(params, 0x10c, gpu.subdevice_instance);
            return status::OK;
        }
    }
    status::OBJECT_NOT_FOUND
}

/// 0x279 `NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE` (`_nv019647rm` -> `_nv031472rm`, 12 bytes):
/// input `gpuId` (+0), outputs `drainState` (+4, u32) and `flags` (+8, u32) from the probed
/// GPU table (`gpumgr+0x48`, +0x59 / +0x5a). Returns `OBJECT_NOT_FOUND` (0x57) for an unknown id.
pub fn query_drain_state<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 12 {
        return status::INVALID_PARAM_STRUCT;
    }
    let gpu_id = get(params, 0);
    let found = (0..MAX_GPUS)
        .map_while(|index| system.probed(index))
        .any(|gpu| gpu.gpu_id == gpu_id);
    if !found {
        return status::OBJECT_NOT_FOUND;
    }
    put(params, 4, 0);
    put(params, 8, 0);
    status::OK
}

/// 0x289 `NV0000_CTRL_CMD_GPU_WAIT_ATTACH_NODES` (`_nv019617rm` -> `_nv031430rm`, 4 bytes):
/// validates that `gpuId` (+0) is present in the non-excluded probed GPU list; returns
/// `OK` if found or `INVALID_ARGUMENT` (0x1f) otherwise.
pub fn wait_attach_nodes<S: SystemView>(system: &S, params: &[u8]) -> NvStatus {
    if params.len() < 4 {
        return status::INVALID_PARAM_STRUCT;
    }
    let gpu_id = get(params, 0);
    if is_listed(system, gpu_id) {
        status::OK
    } else {
        status::INVALID_ARGUMENT
    }
}

/// 0x27b `NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE` (4 bytes): the system property +0x67.
pub fn memop_enable<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 4 {
        return status::INVALID_PARAM_STRUCT;
    }
    put(params, 0, u32::from(system.memop()));
    status::OK
}

/// 0x136 `NV0000_CTRL_CMD_SYSTEM_GET_FABRIC_STATUS` (4 bytes). Without property +0x6c the
/// answer is 1; with it 4 when +0x6d is set, otherwise 3 or 2 by +0x6e.
pub fn fabric_status<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 4 {
        return status::INVALID_PARAM_STRUCT;
    }
    let [manager, d, e] = system.fabric();
    let value = match (manager, d, e) {
        (false, _, _) => 1,
        (true, true, _) => 4,
        (true, false, true) => 3,
        (true, false, false) => 2,
    };
    put(params, 0, value);
    status::OK
}

/// 0x216 `NV0000_CTRL_CMD_GPU_DETACH_IDS` (128 bytes). The closed handler looks at the
/// first id only: `NV0000_CTRL_GPU_DETACH_ALL_ATTACHED_IDS` (0xffff) and the list
/// terminator pass, any other value has to be an attached GPU. Nothing is detached: on
/// Linux a GPU leaves the attached table when its device node is closed for the last time.
pub fn detach_ids<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 4 {
        return status::INVALID_PARAM_STRUCT;
    }
    let first = get(params, 0);
    if first == ATTACH_ALL_PROBED || first == INVALID_ID || find_attached(system, first).is_some() {
        status::OK
    } else {
        status::INVALID_ARGUMENT
    }
}

fn put(params: &mut [u8], offset: usize, value: u32) {
    crate::le::idx::put_u32(params, offset, value);
}

fn get(params: &[u8], offset: usize) -> u32 {
    crate::le::u32(params, offset)
}

/// `NVreg_ImexChannelCount`'s default of the active GMCAPI release (`nv-reg.h`; 2048 in 615.71.09), what
/// `os_imex_channel_count` returns in the stock open-kernel driver unless the parameter is changed.
pub fn imex_channel_count_gmc() -> u32 {
    crate::profile::current().defaults.imex_channel_count
}

/// 0x1f0 `NV0000_CTRL_CMD_SYSTEM_GET_FEATURES` (4 bytes). Bit 0 is always set by the closed 580
/// handler; bit 3 needs IMEX channels; bit 4 the test-only-code property.
///
/// The open-kernel `cliresCtrlCmdSystemGetFeatures_IMPL` starts from 0 (no SLI bit: 580.178.04 and 620.85.02
/// `client_resource.c:806-835`) and sets bit 3 when `osImexChannelIsSupported()` (always true in the open kernel
/// interface, os-interface.c) and `osImexChannelCount()` is not 0. Under 615 (`NVreg_ImexChannelCount`, default 2048,
/// as nvidia_rs has no `ImexChannelCount` parameter) the stock reply on the RTX 4090 is 8 [O]; under 580 with the
/// open module in place ([`SystemView::open_kernel_rm`]) stock 620.85.02 answers 8 on the RTX 3090 [O].
pub fn features<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 4 {
        return status::INVALID_PARAM_STRUCT;
    }
    let r615 = crate::rmapi::abi::current() == crate::rmapi::abi::Abi::Gmc;
    let imex = if r615 {
        imex_channel_count_gmc()
    } else {
        system.imex_channel_count()
    };
    let mut mask = if r615 || system.open_kernel_rm() {
        0
    } else {
        1
    };
    if imex != 0 {
        mask |= 8;
    }
    if system.test_only_code() {
        mask |= 0x10;
    }
    put(params, 0, mask);
    status::OK
}

/// 0x214 `NV0000_CTRL_CMD_GPU_GET_PROBED_IDS` (384 bytes): `gpuIds[32]`, `excludedGpuIds[32]`
/// and a third array at 0x100 that is written only for the listed GPUs.
pub fn probed_ids<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 384 {
        return status::INVALID_PARAM_STRUCT;
    }
    let (mut listed, mut excluded) = (0, 0);
    for index in 0..MAX_GPUS {
        let Some(gpu) = system.probed(index) else {
            break;
        };
        if gpu.excluded {
            put(params, 0x80 + 4 * excluded, gpu.gpu_id);
            excluded += 1;
        } else {
            put(params, 4 * listed, gpu.gpu_id);
            put(params, 0x100 + 4 * listed, gpu.extra);
            listed += 1;
        }
    }
    for index in listed..MAX_GPUS {
        put(params, 4 * index, INVALID_ID);
    }
    for index in excluded..MAX_GPUS {
        put(params, 0x80 + 4 * index, INVALID_ID);
    }
    status::OK
}

fn is_listed<S: SystemView>(system: &S, gpu_id: u32) -> bool {
    (0..MAX_GPUS)
        .map_while(|index| system.probed(index))
        .any(|gpu| !gpu.excluded && gpu.gpu_id == gpu_id)
}

/// 0x215 `NV0000_CTRL_CMD_GPU_ATTACH_IDS` (132 bytes). On Linux this only validates the
/// ids against the probed list; the adapter is initialized by opening its device node.
pub fn attach_ids<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 4 * MAX_GPUS {
        return status::INVALID_PARAM_STRUCT;
    }
    if get(params, 0) == ATTACH_ALL_PROBED {
        return status::OK;
    }
    for index in 0..MAX_GPUS {
        let gpu_id = get(params, 4 * index);
        if gpu_id == INVALID_ID {
            break;
        }
        if !is_listed(system, gpu_id) {
            return status::INVALID_ARGUMENT;
        }
    }
    status::OK
}

/// `NV0000_CTRL_P2P_CAPS_INDEX_TABLE_SIZE`: the bytes of `p2pCapsStatus` (+0x90). Stock leaves the three bytes of padding
/// behind them as the caller sent them [O].
const P2P_CAPS_STATUS_SIZE: usize = 9;

/// 0x127 `NV0000_CTRL_CMD_P2P_GET_CAPS_V2` (`_nv019707rm` [A][O], 176 bytes).
pub fn p2p_get_caps_v2<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 176 {
        return status::INVALID_PARAM_STRUCT;
    }
    let raw_count = get(params, 0x80) as usize;
    if raw_count == 0 || raw_count > MAX_GPUS {
        return status::INVALID_ARGUMENT;
    }
    for i in 0..raw_count {
        if find_attached(system, get(params, 4 * i)).is_none() {
            return status::INVALID_ARGUMENT;
        }
    }
    let gpu_count = if raw_count == 2 && get(params, 0) == get(params, 4) {
        1
    } else {
        raw_count
    };
    put(params, 0x88, 0);
    put(params, 0x8c, 0);
    if gpu_count == 1 {
        // Observed on stock Tesla V100 (`0000:1a:00.0`): caps=0x67, status[2,3,7,8]=5.
        put(params, 0x84, 0x67);
        const SINGLE_STATUS: [u8; P2P_CAPS_STATUS_SIZE] = [0, 0, 5, 5, 0, 0, 0, 5, 5];
        crate::le::idx::copy(
            &mut params[0x90..0x90 + P2P_CAPS_STATUS_SIZE],
            &SINGLE_STATUS,
        );
    } else {
        let mut all_nvlink = true;
        let mut pcie_status = PcieP2pStatus::Allowed;
        let mut all_atomics = true;
        for a in 0..raw_count {
            let id_a = get(params, 4 * a);
            for b in 0..raw_count {
                let id_b = get(params, 4 * b);
                if id_a != id_b {
                    let nvl = system.has_reciprocal_nvlink(id_a, id_b);
                    if !nvl {
                        all_nvlink = false;
                        let pair_status = system.pcie_p2p_status(id_a, id_b);
                        if pcie_status == PcieP2pStatus::Allowed
                            || pair_status == PcieP2pStatus::RootPortErratum
                        {
                            pcie_status = pair_status;
                        }
                        if !system.pcie_p2p_atomics_allowed(id_a, id_b) {
                            all_atomics = false;
                        }
                    }
                }
            }
        }
        if all_nvlink {
            // Active GV100 NVLink 2.0 P2P: READ (0x01) | WRITE (0x02) | NVLINK (0x08) | ATOMICS (0x10).
            put(params, 0x84, 0x1b);
            // _nv000117rm calls the NVLink CE HAL on the first GPU only for
            // queries of two GPUs. A larger group has no pairwise hints and
            // keeps the fixed 2-PCE mask.
            let ce_mask = if gpu_count == 2 {
                system
                    .nvlink_optimal_ce_mask(get(params, 0), get(params, 4))
                    .unwrap_or(0x30)
            } else {
                0x30
            };
            put(params, 0x88, ce_mask); // p2pOptimalReadCEs
            put(params, 0x8c, ce_mask); // p2pOptimalWriteCEs
            const NVLINK_STATUS: [u8; P2P_CAPS_STATUS_SIZE] = [0, 0, 0, 0, 0, 5, 0, 5, 5];
            crate::le::idx::copy(
                &mut params[0x90..0x90 + P2P_CAPS_STATUS_SIZE],
                &NVLINK_STATUS,
            );
        } else if pcie_status == PcieP2pStatus::Allowed {
            // Exact `_nv000117rm` PCIe BAR1 P2P path (`p2p_type == 1`):
            // READ (0x1) | WRITE (0x2) | PCI (0x4) | BAR1 (0x40) = 0x47; no LOOPBACK (0x20).
            // Opt-in `force_p2p=0x211` also sets ATOMICS_SUPPORTED (0x10 -> 0x57).
            let atomics = all_atomics;
            let peer_caps = 0x47
                | if atomics {
                    P2P_CAPS_ATOMICS_SUPPORTED
                } else {
                    0
                };
            put(params, 0x84, peer_caps);
            let mut peer_status: [u8; P2P_CAPS_STATUS_SIZE] = [0, 0, 5, 5, 0, 5, 0, 5, 5];
            if atomics {
                peer_status[3] = 0; // NV0000_CTRL_SYSTEM_GET_P2P_CAPS_ATOMICS_INDEX
            }
            crate::le::idx::copy(&mut params[0x90..0x90 + P2P_CAPS_STATUS_SIZE], &peer_status);
        } else {
            // Report the reason in read/write status, as _nv000117rm does.
            put(params, 0x84, 0);
            const NO_P2P_STATUS: [u8; P2P_CAPS_STATUS_SIZE] = [5; P2P_CAPS_STATUS_SIZE];
            crate::le::idx::copy(
                &mut params[0x90..0x90 + P2P_CAPS_STATUS_SIZE],
                &NO_P2P_STATUS,
            );
            params[0x90] = pcie_status as u8;
            params[0x91] = pcie_status as u8;
        }
    }
    status::OK
}

/// The peer id tables of 0x12b (`NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_V2`, 8348 bytes) for the GPUs that
/// [`p2p_get_caps_v2`] accepted: `busPeerIds` (+0x9c) and `busEgmPeerIds` (+0x109c), 1024 words each.
///
/// `CliGetSystemP2pCaps` (580.178.04 `client_resource.c:391-428`) writes the words `a * gpuCount + b` of both and no
/// other one. `busPeerIds` holds the peer id that GPU `a` uses for GPU `b` now (`kbusGetPeerId_GP100`, `_GM107`):
/// `INVALID_PEER` until a P2P object has made the link, whatever `p2pCaps` says. `peer_id` gives that id.
/// `busEgmPeerIds` holds 0 on every chip before GH100 (`kbusGetEgmPeerId_56cd7a`); on the later ones it is a lookup, and
/// nvdriver makes no such link.
pub fn p2p_peer_id_tables<S: SystemView>(
    system: &S,
    params: &mut [u8],
    peer_id: impl Fn(u32, u32) -> Option<u8>,
) {
    if params.len() < 8348 {
        return;
    }
    let mut count = (get(params, 0x80) as usize).min(MAX_GPUS);
    // One GPU named twice asks for its loopback, which stock answers as one GPU.
    if count == 2 && get(params, 0) == get(params, 4) {
        count = 1;
    }
    for a in 0..count {
        let local = get(params, 4 * a);
        let egm = if system.has_egm_peer_ids(local) {
            INVALID_ID
        } else {
            0
        };
        for b in 0..count {
            let id = peer_id(local, get(params, 4 * b)).map_or(INVALID_ID, u32::from);
            let word = 4 * (a * count + b);
            put(params, 0x9c + word, id);
            put(params, 0x109c + word, egm);
        }
    }
}

/// 0x201 `NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS` (128 bytes).
pub fn attached_ids<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 4 * MAX_GPUS {
        return status::INVALID_PARAM_STRUCT;
    }
    let mut count = 0;
    while count < MAX_GPUS {
        let Some(gpu) = system.attached(count) else {
            break;
        };
        put(params, 4 * count, gpu.gpu_id);
        count += 1;
    }
    for index in count..MAX_GPUS {
        put(params, 4 * index, INVALID_ID);
    }
    status::OK
}

/// `NV0000_CTRL_CMD_GPU_GET_VIDEO_LINKS` (1152 bytes).
pub const CMD_GPU_GET_VIDEO_LINKS: u32 = 0x219;

/// 0x219 `NV0000_CTRL_CMD_GPU_GET_VIDEO_LINKS` (1152 bytes): 32 rows of `gpuId` and `connectedGpuIds[8]`.
/// `cliresCtrlCmdGpuGetVideoLinks_IMPL` (620.85.02 `client_resource_sli.c:44-53`) is `gpumgrGetSliLinks`
/// (`gpu_mgr_sli.c:497-586`; 580.178.04 `gpu_mgr_sli.c:496`, the same code), which first sets every word to
/// `NV0000_CTRL_GPU_INVALID_ID` and returns OK with fewer than two attached GPUs. With two or more it writes a row per
/// attached GPU, and its peers are those of the SLI link routes that `RmInitScalability` found between NVLink P2P peers
/// at attach (`kern_gpu_gp100.c:213-306`, `sli.c:183-264`); nvdriver keeps no such routes, so it refuses that case
/// as before (stock divergence SD-204).
pub fn video_links<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    const WORDS: usize = MAX_GPUS * (1 + 8);
    if params.len() < 4 * WORDS {
        return status::INVALID_PARAM_STRUCT;
    }
    if system.attached(1).is_some() {
        return status::NOT_SUPPORTED;
    }
    for word in 0..WORDS {
        crate::le::idx::put_u32_opaque(params, 4 * word, INVALID_ID);
    }
    status::OK
}

/// `NV0000_CTRL_CMD_GPU_GET_SVM_SIZE` (8 bytes: `gpuId`, `svmSize`).
pub const CMD_GPU_GET_SVM_SIZE: u32 = 0x240;

/// 0x240 `NV0000_CTRL_CMD_GPU_GET_SVM_SIZE`. `cliresCtrlCmdGpuGetSvmSize_IMPL` (580.178.04 `client_resource.c`) gives 0
/// for every GPU that `gpumgrGetGpuFromId` finds. Another id is an invalid argument and leaves the block untouched.
pub fn svm_size<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 8 {
        return status::INVALID_PARAM_STRUCT;
    }
    if find_attached(system, get(params, 0)).is_none() {
        return status::INVALID_ARGUMENT;
    }
    put(params, 4, 0);
    status::OK
}

fn find_attached<S: SystemView>(system: &S, gpu_id: u32) -> Option<AttachedGpu> {
    (0..MAX_GPUS)
        .map_while(|index| system.attached(index))
        .find(|gpu| gpu.gpu_id == gpu_id)
}

/// The eight words of `NV0000_CTRL_GPU_GET_ID_INFO_V2_PARAMS` after `gpuId`.
fn id_words<S: SystemView>(system: &S, gpu_id: u32) -> Result<[u32; 7], NvStatus> {
    let gpu = find_attached(system, gpu_id).ok_or(status::INVALID_ARGUMENT)?;
    if gpu.device_instance == 32 {
        return Err(status::INVALID_ARGUMENT);
    }
    Ok([
        gpu.flags.word(),
        gpu.device_instance,
        gpu.subdevice_instance,
        gpu.sli_status,
        gpu.board_id,
        gpu.gpu_instance,
        if gpu.flags.ats {
            gpu.numa_id
        } else {
            INVALID_ID
        },
    ])
}

/// 0x205 `NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2` (32 bytes). A GPU that is not attached is an
/// invalid argument and leaves the block untouched.
pub fn id_info_v2<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 32 {
        return status::INVALID_PARAM_STRUCT;
    }
    match id_words(system, get(params, 0)) {
        Ok(words) => {
            for (index, word) in words.iter().enumerate() {
                put(params, 4 + 4 * index, *word);
            }
            status::OK
        }
        Err(status) => status,
    }
}

/// 0x202 `NV0000_CTRL_CMD_GPU_GET_ID_INFO` (40 bytes): the V2 answer around the unused
/// `szName` pointer at 0x10, which is left as the caller sent it.
pub fn id_info<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 40 {
        return status::INVALID_PARAM_STRUCT;
    }
    match id_words(system, get(params, 0)) {
        Ok(words) => {
            put(params, 4, words[0]);
            put(params, 8, words[1]);
            put(params, 0xc, words[2]);
            put(params, 0x18, words[3]);
            put(params, 0x1c, words[4]);
            put(params, 0x20, words[5]);
            put(params, 0x24, words[6]);
            status::OK
        }
        Err(status) => status,
    }
}

/// 0x204 `NV0000_CTRL_CMD_GPU_GET_DEVICE_IDS` (`_nv019624rm`, 4 bytes):
/// returns a 32-bit mask of valid attached device instances (bit `i` set for each
/// attached GPU with `device_instance == i`).
pub fn device_ids<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 4 {
        return status::INVALID_PARAM_STRUCT;
    }
    let mut mask = 0u32;
    for index in 0..MAX_GPUS {
        let Some(gpu) = system.attached(index) else {
            break;
        };
        if gpu.device_instance < 32 {
            mask |= 1u32 << gpu.device_instance;
        }
    }
    put(params, 0, mask);
    status::OK
}

/// 0x288 `NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS` (3076 bytes). The original walks the
/// probed list and, per GPU, its MIG instance table (`gpumgr+0x3e130`); a GPU without
/// instances gets one record with both instance ids invalid. GV100 has no MIG, so only that
/// record is produced here.
pub fn active_device_ids<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 4 + 12 * MAX_GPUS {
        return status::INVALID_PARAM_STRUCT;
    }
    let mut count = 0;
    for index in 0..MAX_GPUS {
        let Some(gpu) = system.probed(index) else {
            break;
        };
        if gpu.excluded {
            continue;
        }
        let record = 4 + 12 * count;
        put(params, record, gpu.gpu_id);
        put(params, record + 4, INVALID_ID);
        put(params, record + 8, INVALID_ID);
        count += 1;
    }
    put(params, 0, count as u32);
    status::OK
}

/// 0x102 `NV0000_CTRL_CMD_SYSTEM_GET_CPU_INFO` (`_nv019695rm`, 108 bytes):
/// reports host CPU type, cache geometry, and core topology probed from the host OS.
/// Returns `NOT_SUPPORTED` when host CPU facts are unavailable rather than fabricating data.
pub fn system_cpu_info<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 108 {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some(info) = system.cpu_info() else {
        return status::NOT_SUPPORTED;
    };
    crate::le::idx::zero(&mut params[..108]);
    put(params, 0x00, info.cpu_type);
    put(params, 0x04, info.capabilities);
    put(params, 0x08, info.clock_mhz);
    put(params, 0x0c, info.l1_data_cache_kb);
    put(params, 0x10, info.l2_data_cache_kb);
    put(params, 0x14, info.data_cache_line_bytes);
    put(params, 0x18, info.num_logical_cpus);
    put(params, 0x1c, info.num_physical_cpus);
    crate::le::idx::copy(&mut params[0x20..0x54], &info.name);
    put(params, 0x54, info.family);
    put(params, 0x58, info.model);
    params[0x5c] = info.stepping;
    put(params, 0x60, info.cores_on_die);
    status::OK
}

/// 0x301 `NV0000_CTRL_CMD_GSYNC_GET_ATTACHED_IDS` (`_nv019653rm`, 16 bytes):
/// fills `gsyncIds[4]` with `NV0000_CTRL_GSYNC_INVALID_ID` (`0xffffffff`) when no
/// Quadro Sync / G-Sync hardware board is attached.
pub fn gsync_attached_ids(params: &mut [u8]) -> NvStatus {
    if params.len() < 16 {
        return status::INVALID_PARAM_STRUCT;
    }
    for i in 0..4 {
        put(params, 4 * i, INVALID_ID);
    }
    status::OK
}

/// 0xa04 `NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO` (2244 bytes): the group count followed
/// by one record per defined group. This driver defines no boost groups, so only the count
/// is written, as the original does for an empty manager.
pub fn boost_group_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 4 {
        return status::INVALID_PARAM_STRUCT;
    }
    put(params, 0, 0);
    status::OK
}

/// 0xa01 `NV0000_CTRL_CMD_SYNC_GPU_BOOST_INFO` (1 byte): `bEnabled` is whether the system has a GPU boost
/// manager (`cliresCtrlCmdSyncGpuBoostInfo_IMPL`, 620.85.02 `client_resource.c:5391-5411`). `sysCreateChildObjects`
/// always creates one (`pGpuBoostMgr` is a dynamic child, `system.c:99`), so the answer is 1.
pub fn sync_gpu_boost_info(params: &mut [u8]) -> NvStatus {
    let Some(enabled) = params.first_mut() else {
        return status::INVALID_PARAM_STRUCT;
    };
    *enabled = 1;
    status::OK
}

/// 0x108 `NV0000_CTRL_CMD_SYSTEM_GET_CLASSLIST` (132 bytes): `numClasses` (+0) and `classes[32]` (+4), the
/// external class of every resource whose only parent is the client, in the resource list's order
/// (`classGetSystemClasses`, 620.85.02 `client_resource.c:1204-1233`). `RsResInfoInitialize` sorts that list by
/// external class (`resource_desc.c`). The reply is built in a zeroed copy, so a 33rd class fails with
/// INVALID_STATE before anything is written.
pub fn system_classlist(interface: abi::Abi, params: &mut [u8]) -> NvStatus {
    const MAX: usize = 32;
    if params.len() < 4 + 4 * MAX {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some(client) = abi::resource_in(interface, 0) else {
        return status::NOT_SUPPORTED;
    };
    let mut classes = [0u32; MAX];
    let mut count = 0;
    for resource in abi::tables(interface).resources {
        if !matches!(resource.parents, [parent] if *parent == client.internal_class) {
            continue;
        }
        if count == MAX {
            return status::INVALID_STATE;
        }
        // Insertion sort: the slot is the first class above this one.
        let mut slot = count;
        while slot > 0 && classes[slot - 1] > resource.class {
            classes[slot] = classes[slot - 1];
            slot -= 1;
        }
        classes[slot] = resource.class;
        count += 1;
    }
    crate::le::idx::zero(&mut params[..4 + 4 * MAX]);
    put(params, 0, count as u32);
    for (index, class) in classes[..count].iter().enumerate() {
        put(params, 4 + 4 * index, *class);
    }
    status::OK
}

/// 0x134 `NV0000_CTRL_CMD_SYSTEM_GET_GPUS_POWER_STATUS` (65 bytes): `gpuCount` (+0), `gpuBus[32]` (+1),
/// `gpuExternalPowerStatus[32]` (+33). `cliresCtrlCmdSystemGetGpusPowerStatus_IMPL` (620.85.02
/// `client_resource.c:5067-5113`) clears the reply, lists the GPUs the probe found without external power
/// (none here), then one `CONNECTED` (0) entry per attached GPU, in attach order, whose bus is not listed yet.
pub fn gpus_power_status<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    const MAX: usize = 32;
    if params.len() < 1 + 2 * MAX {
        return status::INVALID_PARAM_STRUCT;
    }
    crate::le::idx::zero(&mut params[..1 + 2 * MAX]);
    let mut count = 0;
    for gpu in (0..MAX_GPUS).map_while(|index| system.attached(index)) {
        // gpuGetBus: the low byte of the bus number.
        let bus = system
            .pci_info(gpu.gpu_id)
            .map_or(0, |(_, bus, _)| bus as u8);
        if count < MAX && !params[1..1 + count].contains(&bus) {
            params[1 + count] = bus;
            count += 1;
        }
    }
    params[0] = count as u8;
    status::OK
}

/// 0x203 `NV0000_CTRL_CMD_GPU_GET_INIT_STATUS` (8 bytes): `gpuId` (+0), `status` (+4).
/// `gpumgrGetGpuInitStatus` (620.85.02 `gpu_mgr.c:2765-2800`) searches the 32 probed-GPU slots for `gpuId`.
/// A GPU whose state init was attempted answers its init status ([`SystemView::init_status`]); this driver
/// records one when it first attaches a GPU, which initializes it (status OK), and keeps it while the GPU
/// stays probed, after its last file closes too, as the slot keeps `bInitAttempted` (`gpu_mgr.c:2845-2864`).
/// A probed GPU without an attempt, or `gpuId` `INVALID_ID` while a slot without one is free (a free slot
/// holds that id), is INVALID_STATE; any other id is INVALID_ARGUMENT.
pub fn gpu_init_status<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 8 {
        return status::INVALID_PARAM_STRUCT;
    }
    match system.init_status(get(params, 0)) {
        Some(Some(init)) => {
            put(params, 4, init.0);
            status::OK
        }
        Some(None) => status::INVALID_STATE,
        None => status::INVALID_ARGUMENT,
    }
}

/// `NV0000_CTRL_CMD_SYSTEM_GET_RM_INSTANCE_ID`.
pub const CMD_RM_INSTANCE_ID: u32 = 0x139;

/// 0x139 `NV0000_CTRL_CMD_SYSTEM_GET_RM_INSTANCE_ID` (8 bytes): `rm_instance_id` (+0).
/// `cliresCtrlCmdSystemGetRmInstanceId_IMPL` (620.85.02 `client_resource.c:1444-1454`) returns `OBJSYS::rmInstanceId`,
/// which `sysConstruct` sets once, when the module loads, from `osGetSystemTime` as seconds * 1000000 + microseconds
/// (`system.c:202-204`; on Linux `os_get_system_time`, `ktime_get_real_ts64`, `os-interface.c:773-786`).
pub fn rm_instance_id<S: SystemView>(system: &S, params: &mut [u8]) -> NvStatus {
    if params.len() < 8 {
        return status::INVALID_PARAM_STRUCT;
    }
    crate::le::idx::put_u64(params, 0, system.rm_instance_id());
    status::OK
}

/// The value [`rm_instance_id`] reports for a load at `seconds` and `microseconds` of wall-clock time: `sysConstruct`'s
/// `(NvU64)sec * 1000000 + (NvU64)uSec`.
pub const fn rm_instance_id_at(seconds: u32, microseconds: u32) -> u64 {
    seconds as u64 * 1_000_000 + microseconds as u64
}

/// `NV0000_CTRL_CMD_NVD_GET_TIMESTAMP`.
pub const CMD_NVD_GET_TIMESTAMP: u32 = 0x603;

/// 0x603 `NV0000_CTRL_CMD_NVD_GET_TIMESTAMP` (16 bytes): `timestamp` (+0, u64), `cpuClkId` (+8, u8).
/// `cliresCtrlCmdNvdGetTimestamp_IMPL` (620.85.02 `client_resource.c:4121-4165`, 580.178.04 `client_resource.c:3528`,
/// the same code) switches on `cpuClkId` first: DEFAULT (0) and OSTIME (1) are `osGetSystemTime` as seconds * 1000000 +
/// microseconds (`os_get_system_time`, `ktime_get_real_ts64`, `os-interface.c:773-786`), TSC (2) the CPU's time stamp
/// counter (`portUtilExReadTimestampCounter`), PLATFORM_API (3) `osGetPerformanceCounter` (`os.c:125-129`,
/// `ktime_get_raw_ns`); any other id is INVALID_ARGUMENT and leaves `timestamp`. The ids are those of
/// [`crate::rmapi::channel::Engine::cpu_clock`] (1 OS time in microseconds, 2 TSC, 3 monotonic raw nanoseconds), which
/// `cpu_clock` reads. A clock it does not have is NOT_SUPPORTED, stock's answer for TSC without
/// `portUtilExReadTimestampCounter`; the kernel's adapter has no TSC off x86 (stock divergence SD-201).
pub fn nvd_timestamp(params: &mut [u8], mut cpu_clock: impl FnMut(u8) -> Option<u64>) -> NvStatus {
    if params.len() < 16 {
        return status::INVALID_PARAM_STRUCT;
    }
    let clock = match params[8] {
        0 | 1 => 1,
        id @ (2 | 3) => id,
        _ => return status::INVALID_ARGUMENT,
    };
    match cpu_clock(clock) {
        Some(time) => {
            crate::le::idx::put_u64(params, 0, time);
            status::OK
        }
        None => status::NOT_SUPPORTED,
    }
}

fn optimal_nvlink_ce_mask(system: &dyn SystemView, local: u32, remote: u32) -> u32 {
    system
        .nvlink_optimal_ce_mask(local, remote)
        .unwrap_or_else(|| {
            if system.nvlink_link_mask(local, remote).count_ones() >= 6 {
                0x10
            } else {
                0x30
            }
        })
}

fn put_p2p_matrix_cell(params: &mut [u8], row: usize, col: usize, caps: u32, a2b: u32, b2a: u32) {
    let offset = 4 * (row * 8 + col);
    for (base, value) in [(72, caps), (328, a2b), (584, a2b), (840, b2a), (1096, b2a)] {
        put(params, base + offset, value);
    }
}

/// 0x13a `NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX` (`_nv019705rm`, 1352 bytes):
/// `grpACount` (+0), `grpBCount` (+4), `gpuIdGrpA[8]` (+8), `gpuIdGrpB[8]` (+40),
/// Five `u32[8][8]` arrays hold `p2pCaps` (+72), `a2bOptimalReadCes` (+328),
/// `a2bOptimalWriteCes` (+584), `b2aOptimalReadCes` (+840), and `b2aOptimalWriteCes` (+1096).
/// Self-entries report loopback caps (`0x67` on GV100), and 0 on a
/// chip without the P2P mailbox: there stock's KernelBif turns P2P reads and writes off
/// (`_nv005789rm`), and `_nv049874rm` then gives no caps.
pub fn p2p_caps_matrix(system: &dyn SystemView, params: &mut [u8]) -> NvStatus {
    if params.len() < 1352 {
        return status::INVALID_PARAM_STRUCT;
    }
    let count_a = get(params, 0) as usize;
    let count_b = get(params, 4) as usize;
    if count_a == 0 || count_a > 8 || count_b > 8 {
        return status::INVALID_ARGUMENT;
    }
    let is_attached = |id: u32| {
        (0..MAX_GPUS)
            .filter_map(|i| system.attached(i))
            .any(|g| g.gpu_id == id)
    };
    // Validate all requested GPU IDs before clearing or mutating the output arrays so
    // an invalid group leaves the caller's parameter block untouched.
    for a in 0..count_a {
        if !is_attached(get(params, 8 + 4 * a)) {
            return status::INVALID_ARGUMENT;
        }
    }
    for b in 0..count_b {
        if !is_attached(get(params, 40 + 4 * b)) {
            return status::INVALID_ARGUMENT;
        }
    }
    crate::le::idx::zero(&mut params[72..1352]);
    let symmetric = count_b == 0;
    for a in 0..count_a {
        let id_a = get(params, 8 + 4 * a);
        for b in 0..if symmetric { a + 1 } else { count_b } {
            let id_b = get(params, (if symmetric { 8 } else { 40 }) + 4 * b);
            let (caps, a2b, b2a) = if id_a == id_b {
                let loopback = if system.lacks_p2p_mailbox(id_a) {
                    0
                } else {
                    0x67
                };
                (loopback, 0, 0)
            } else if system.has_reciprocal_nvlink(id_a, id_b)
                && system.nvlink_link_mask(id_a, id_b) != 0
            {
                (
                    0x1b, // READ | WRITE | NVLINK | ATOMICS
                    optimal_nvlink_ce_mask(system, id_a, id_b),
                    optimal_nvlink_ce_mask(system, id_b, id_a),
                )
            } else if system.pcie_p2p_status(id_a, id_b) == PcieP2pStatus::Allowed {
                let atomics = if system.pcie_p2p_atomics_allowed(id_a, id_b) {
                    P2P_CAPS_ATOMICS_SUPPORTED
                } else {
                    0
                };
                (0x47 | atomics, 0, 0)
            } else {
                continue;
            };
            put_p2p_matrix_cell(params, a, b, caps, a2b, b2a);
            if symmetric && a != b {
                put_p2p_matrix_cell(params, b, a, caps, b2a, a2b);
            }
        }
    }
    status::OK
}

/// 0x0b02 `_nv019613rm` -> `_nv031290rm` (`NV0000_CTRL_CMD_GPU_GET_ACCOUNTING_STATE`,
/// 12 bytes): `gpuId` (+0), `pid` (+4), `state` (+8; 1 = Disabled when GPU+0x95c == 0).
pub fn get_accounting_state(system: &dyn SystemView, params: &mut [u8]) -> NvStatus {
    if params.len() < 12 {
        return status::INVALID_PARAM_STRUCT;
    }
    let gpu_id = get(params, 0);
    let attached = (0..MAX_GPUS)
        .filter_map(|i| system.attached(i))
        .any(|g| g.gpu_id == gpu_id);
    if !attached {
        return status::INVALID_ARGUMENT;
    }
    put(params, 8, 1); // Disabled
    status::OK
}

/// 0x0b03 `_nv019614rm` (`NV0000_CTRL_CMD_GPUACCT_GET_PROC_ACCOUNTING_INFO`, 48 bytes): `gpuId` (+0), `pid` (+4).
/// Accounting is always disabled here, so no process has an entry: `OBJECT_NOT_FOUND`, parameters untouched, as stock
/// 580.178.04 answers on a Quadro RTX 6000 with accounting disabled [O].
pub fn get_proc_accounting_info(system: &dyn SystemView, params: &[u8]) -> NvStatus {
    if params.len() != 48 {
        return status::INVALID_ARGUMENT;
    }
    let gpu_id = get(params, 0);
    let attached = (0..MAX_GPUS)
        .filter_map(|i| system.attached(i))
        .any(|g| g.gpu_id == gpu_id);
    if !attached {
        return status::INVALID_ARGUMENT;
    }
    status::OBJECT_NOT_FOUND
}

/// 0x0b06 (`NV0000_CTRL_CMD_GPUACCT_GET_PROC_ACCOUNTING_INFO_V2`, 64 bytes, 615/620 interfaces): `gpuId` (+0),
/// `pid` (+4), `subPid` (+8), then the V1 fields with `sampleCount`, `sumGpuUtil` and `sumFbUtil` added.
/// `cliresCtrlCmdGpuAcctGetProcAccountingInfo_v2_IMPL` and `_gpuacctGetProcAcctInfo` (620.85.02 open RM
/// `client_resource.c`, `gpu_acct.c:1239-`) answer an unknown `gpuId` with INVALID_ARGUMENT and a process without an
/// entry with OBJECT_NOT_FOUND. Accounting is always disabled here, so no process has one: OBJECT_NOT_FOUND,
/// parameters untouched, as stock 620.85.02 answers on an RTX 3090 with accounting disabled [O].
pub fn get_proc_accounting_info_v2(system: &dyn SystemView, params: &[u8]) -> NvStatus {
    if params.len() != 64 {
        return status::INVALID_ARGUMENT;
    }
    let gpu_id = get(params, 0);
    let attached = (0..MAX_GPUS)
        .filter_map(|i| system.attached(i))
        .any(|g| g.gpu_id == gpu_id);
    if !attached {
        return status::INVALID_ARGUMENT;
    }
    status::OBJECT_NOT_FOUND
}

/// 0x0b04 `_nv019612rm` (`NV0000_CTRL_CMD_GPU_GET_ACCOUNTING_PIDS`, 16012 bytes):
/// `gpuId` (+0), caller-owned payload through +16004, and the PID count at +16008. The
/// original requires this exact size; an attached GPU returns OK and writes only the
/// zero count (accounting is disabled), leaving the rest of the buffer untouched.
pub fn get_accounting_pids(system: &dyn SystemView, params: &mut [u8]) -> NvStatus {
    if params.len() != 16012 {
        return status::INVALID_ARGUMENT;
    }
    let gpu_id = get(params, 0);
    let attached = (0..MAX_GPUS)
        .filter_map(|i| system.attached(i))
        .any(|g| g.gpu_id == gpu_id);
    if !attached {
        return status::INVALID_ARGUMENT;
    }
    put(params, 16008, 0);
    status::OK
}

/// The destination is already zero, which terminates the string.
fn put_string(params: &mut [u8], offset: usize, text: &[u8]) {
    let dst = &mut params[offset..];
    let len = dst.len().min(text.len());
    crate::le::idx::copy(&mut dst[..len], &text[..len]);
}

/// 0x13e `NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2` (1032 bytes). The original clears
/// the block before filling the four 256-byte strings and the two changelist numbers.
pub fn build_version_v2(params: &mut [u8]) -> NvStatus {
    build_version_v2_with_version(params, &GLOBAL_VERSION_STORE, None)
}

/// [`build_version_v2`] using an explicit [`VersionStore`] and optional per-file negotiated
/// driver version override.
pub fn build_version_v2_with_version(
    params: &mut [u8],
    store: &VersionStore,
    negotiated: Option<&[u8]>,
) -> NvStatus {
    if params.len() < 1032 {
        return status::INVALID_PARAM_STRUCT;
    }
    crate::le::idx::zero(params);
    let mut ver = [0u8; 64];
    let ver_len = store.copy_effective(&mut ver, negotiated);
    let id = abi::identity(abi::current());
    put_string(params, 0, &ver[..ver_len]);
    put_string(params, 256, id.version);
    put_string(params, 512, id.branch);
    put_string(params, 768, id.title);
    put(params, 1024, id.changelist);
    put(params, 1028, id.official_changelist);
    status::OK
}

/// `NV0000_CTRL_CMD_VGPU_GET_VGPU_VERSION` (16 bytes).
pub const CMD_VGPU_GET_VGPU_VERSION: u32 = 0x137;

/// Client-object controls whose reply depends on the release the caller is served: the issuing file's negotiated
/// version, else the driver's ([`VersionStore::copy_effective`]). The control node loads the negotiated version only
/// for these, and the kernel adapter takes the version lock around them.
pub const fn serves_negotiated_version(cmd: u32) -> bool {
    matches!(
        cmd,
        CMD_BUILD_VERSION | CMD_BUILD_VERSION_V2 | CMD_VGPU_GET_VGPU_VERSION
    )
}

/// The host's supported vGPU range of each release whose source was read: `GRIDSW_VERSION_EXTERNAL(major, minor)`
/// (major in bits 31:16, minor in 15:0) of `NV_VGPU_MIN/MAX_SUPPORTED_GRIDSW_VERSION_EXTERNAL_*`
/// (580.178.04 `src/nvidia/inc/kernel/vgpu/vgpu_version.h:106-121`: 0x12.1 to 0x1a.1; 620.85.02 `vgpu_version.h:108-123`:
/// 0x1a.1 to 0x1f.1).
const VGPU_VERSION_RANGES: [(&[u8], u32, u32); 2] = [
    (b"580.178.04", 0x0012_0001, 0x001a_0001),
    (b"620.85.02", 0x001a_0001, 0x001f_0001),
];

/// 0x137 `NV0000_CTRL_CMD_VGPU_GET_VGPU_VERSION` (16 bytes): `host_min_supported_version` (+0),
/// `host_max_supported_version` (+4), `user_min_supported_version` (+8), `user_max_supported_version` (+12).
/// `cliresCtrlCmdVgpuGetVgpuVersion_IMPL` (620.85.02 `client_resource.c:5509-5528`, 580.178.04 `client_resource.c:4918-4937`)
/// writes the release's host range and the user range of `KernelVgpuMgr` (`kvgpumgrGetHostVgpuVersion`,
/// `kernel_vgpu_mgr.c:1992-2003`, 580.178.04 `:1950`), which `kvgpumgrConstruct_IMPL` (`kernel_vgpu_mgr.c:80-85`) sets to the
/// host range.
/// Only `NV0000_CTRL_CMD_VGPU_SET_VGPU_VERSION` (0x138) and the registry overrides of a vGPU host or guest
/// (`vgpuInitRegistryOverWrite`, `objvgpu.c:226-253`, called from `gpu.c:530-533`) change it; nvdriver has neither, so
/// both ranges are the host's. The range is that of the release the caller is served (the version `0x101` reports:
/// the negotiated one, else the driver's); a release whose range was not read is refused as before
/// (stock divergence SD-244).
pub fn vgpu_version(
    params: &mut [u8],
    store: &VersionStore,
    negotiated: Option<&[u8]>,
) -> NvStatus {
    if params.len() < 16 {
        return status::INVALID_PARAM_STRUCT;
    }
    let mut ver = [0u8; 64];
    let len = store.copy_effective(&mut ver, negotiated);
    let Some(&(_, min, max)) = VGPU_VERSION_RANGES
        .iter()
        .find(|(release, _, _)| crate::le::idx::eq(release, &ver[..len]))
    else {
        return status::NOT_SUPPORTED;
    };
    put(params, 0, min);
    put(params, 4, max);
    put(params, 8, min);
    put(params, 12, max);
    status::OK
}

/// A buffer the caller named inside its parameter block and that the adapter must write.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UserWrite {
    pub address: u64,
    pub text: &'static [u8],
    pub is_driver_version: bool,
}

/// The three string copies of 0x101. Each `text` ends with its terminator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UserWrites {
    pub writes: [UserWrite; 3],
    pub count: usize,
    pub driver_version: [u8; 64],
    pub driver_version_len: usize,
}

impl UserWrites {
    pub const fn new() -> Self {
        Self {
            writes: [UserWrite {
                address: 0,
                text: &[],
                is_driver_version: false,
            }; 3],
            count: 0,
            driver_version: [0; 64],
            driver_version_len: 0,
        }
    }

    pub fn text(&self, index: usize) -> &[u8] {
        if self.writes[index].is_driver_version && self.driver_version_len != 0 {
            let len = self.driver_version_len.min(MAX_DRIVER_VERSION_LEN);
            &self.driver_version[..=len]
        } else {
            self.writes[index].text
        }
    }
}

impl Default for UserWrites {
    fn default() -> Self {
        Self::new()
    }
}

/// 0x101 `NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION` (40 bytes, deprecated): `sizeOfStrings`,
/// three user buffers, two changelist numbers. With any buffer null the call is a size
/// query: it stores the longest string's length with its terminator and nothing else. A
/// smaller `sizeOfStrings` is INVALID_PARAM_STRUCT and nothing is written. Otherwise the
/// three strings are copied and the changelist numbers stored.
pub fn build_version(params: &mut [u8], writes: &mut UserWrites) -> NvStatus {
    build_version_with_version(params, writes, &GLOBAL_VERSION_STORE, None)
}

/// [`build_version`] using an explicit [`VersionStore`] and optional per-file negotiated
/// driver version override.
pub fn build_version_with_version(
    params: &mut [u8],
    writes: &mut UserWrites,
    store: &VersionStore,
    negotiated: Option<&[u8]>,
) -> NvStatus {
    writes.count = 0;
    writes.driver_version_len = 0;
    if params.len() < 40 {
        return status::INVALID_PARAM_STRUCT;
    }
    let mut ver = [0u8; 64];
    let ver_len = store.copy_effective(&mut ver, negotiated);
    crate::le::idx::copy(&mut writes.driver_version[..ver_len], &ver[..ver_len]);
    writes.driver_version[ver_len] = 0;
    writes.driver_version_len = ver_len;
    let id = abi::identity(abi::current());
    let texts = [id.driver_version_z, id.version_z, id.title_z];
    let required = id.title_z.len().max(id.version_z.len()).max(ver_len + 1);
    let mut addresses = [0u64; 3];
    for (index, address) in addresses.iter_mut().enumerate() {
        let field = 8 + 8 * index;
        *address = crate::le::u64(params, field);
    }
    if addresses.contains(&0) {
        writes.driver_version_len = 0;
        // In permissive mode (`!strict_check`), any caller (auto-mode or fixed-permissive,
        // whether unnegotiated or already negotiated) may later negotiate or renegotiate a
        // longer (up to 63-byte + NUL) version before its write call. Report the 64-byte
        // upper bound so callers allocate enough space across renegotiations.
        let query_size = if !store.is_strict_check() {
            required.max(MAX_DRIVER_VERSION_LEN + 1)
        } else {
            required
        };
        put(params, 0, query_size as u32);
        return status::OK;
    }
    if (get(params, 0) as usize) < required {
        writes.driver_version_len = 0;
        return status::INVALID_PARAM_STRUCT;
    }
    for (index, text) in texts.into_iter().enumerate() {
        writes.writes[index] = UserWrite {
            address: addresses[index],
            text,
            is_driver_version: index == 0,
        };
    }
    writes.count = 3;
    put(params, 32, id.changelist);
    put(params, 36, id.official_changelist);
    status::OK
}

/// `RS_SHARE_TYPE_ALL` (rs_access.h).
pub const SHARE_TYPE_ALL: u16 = 1;
/// `RS_SHARE_TYPE_OS_SECURITY_TOKEN` (rs_access.h).
pub const SHARE_TYPE_OS_SECURITY_TOKEN: u16 = 2;
pub const SHARE_TYPE_CLIENT: u16 = 3;
/// `RS_SHARE_TYPE_PID` (rs_access.h).
pub const SHARE_TYPE_PID: u16 = 4;
/// `RS_SHARE_TYPE_SMC_PARTITION` (rs_access.h).
pub const SHARE_TYPE_SMC_PARTITION: u16 = 5;
/// `RS_SHARE_TYPE_GPU` (rs_access.h).
pub const SHARE_TYPE_GPU: u16 = 6;
pub const SHARE_TYPE_MAX: u16 = 8;
/// `RS_ACCESS_MASK` bit of `RS_ACCESS_DUP_OBJECT` (0, `rs_access.h`): duplicate the object into another client.
pub const ACCESS_DUP_OBJECT: u32 = 1 << 0;
/// `RS_ACCESS_MASK` bit of `RS_ACCESS_DEBUG` (2, `rs_access.h`): open a debugger session on the object
/// (`ksmdbgssnConstruct_IMPL` checks it, kernel_sm_debugger_session.c).
pub const ACCESS_DEBUG: u32 = 1 << 2;
pub const SHARE_ACTION_REVOKE: u8 = 1;
pub const SHARE_ACTION_REQUIRE: u8 = 2;
pub const SHARE_ACTION_COMPOSE: u8 = 4;
pub const SHARE_ENTRIES: usize = 8;
/// `serverInitGlobalSharePolicies` (sharing.c:346-353): the server's default inherited list, one RS_SHARE_TYPE_PID
/// policy sharing RS_ACCESS_DUP_OBJECT. It is the active list of an object while neither the object, an ancestor nor
/// its client has modified one (`rsAccessGetActiveShareList`, rs_access_map.c).
pub const DEFAULT_SHARE_POLICY: SharePolicy = SharePolicy {
    target: 0,
    access_mask: ACCESS_DUP_OBJECT,
    kind: SHARE_TYPE_PID,
    action: 0,
    retired: 0,
};

/// The rights a share list gives a caller, as `_rsAccessGetSharedRights` (rs_access_map.c) computes them: an allow
/// policy that `matches` selects grants its rights, and a REQUIRE policy that it does not select withholds its rights
/// from every grant of the list. The rights of a requirement whose client went away ([`SharePolicy::retired`]) are
/// withheld from every caller.
pub fn shared_rights(
    policies: impl IntoIterator<Item = SharePolicy>,
    matches: impl Fn(&SharePolicy) -> bool,
) -> u32 {
    let mut granted = 0;
    let mut denied = 0;
    for policy in policies {
        let hit = matches(&policy);
        if policy.action & SHARE_ACTION_REQUIRE == 0 {
            if hit {
                granted |= policy.access_mask;
            }
        } else {
            denied |= if hit {
                policy.retired
            } else {
                policy.access_mask
            };
        }
    }
    granted & !denied
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SharePolicy {
    pub target: u32,
    pub access_mask: u32,
    pub kind: u16,
    pub action: u8,
    /// Of a CLIENT REQUIRE, the rights it held when its client went away ([`SharePolicy::forget_client`]): no caller
    /// meets the requirement for them, whoever takes the handle later. The policy keeps its target, so a revoke
    /// naming that client still finds it; only the rights the owner names again apply to a client with the handle.
    pub retired: u32,
}

impl SharePolicy {
    pub fn decode(params: &[u8]) -> Self {
        Self {
            target: get(params, 0),
            access_mask: get(params, 4),
            kind: crate::le::idx::u16(params, 8),
            action: params[10],
            retired: 0,
        }
    }
    /// `rsSharePolicyEquals` (rs_access_map.c): the same type and REQUIRE flag; the target counts only for
    /// RS_SHARE_TYPE_CLIENT.
    /// `clientFreeAccessBackRefs_IMPL` (rs_client.c) for a client that goes away: whether the policy goes with it.
    /// Its CLIENT grants are revoked with a plain REVOKE policy, which `rsSharePolicyEquals` never finds equal to a
    /// REQUIRE policy, so a requirement naming the client stays and keeps withholding its rights. It is marked
    /// retired, so a client that later takes the handle does not meet it either (stock keeps the bare handle); its
    /// target stays, so a revoke naming the client still finds and removes it.
    pub(crate) fn forget_client(&mut self, client: u32) -> bool {
        if self.kind != SHARE_TYPE_CLIENT || self.target != client {
            return false;
        }
        if self.action & SHARE_ACTION_REQUIRE != 0 {
            self.retired = self.access_mask;
            return false;
        }
        true
    }
    /// `rsShareListInsert` merging `other` into this equal policy: the rights add up. The retired rights the owner
    /// names again (the target is a live client by then) apply to that client; those it does not stay withheld from
    /// every caller.
    pub(crate) fn merge(&mut self, other: &Self) {
        self.access_mask |= other.access_mask;
        self.retired &= !other.access_mask;
    }
    /// `rsShareListRemove` taking `mask` away: whether the policy is left with no right (it is erased then).
    pub(crate) fn revoke(&mut self, mask: u32) -> bool {
        self.access_mask &= !mask;
        self.retired &= !mask;
        self.access_mask == 0
    }
    pub(crate) fn same_key(&self, other: &Self) -> bool {
        self.kind == other.kind
            && (self.kind != SHARE_TYPE_CLIENT || self.target == other.target)
            && (self.action ^ other.action) & SHARE_ACTION_REQUIRE == 0
    }
}

/// The share list of the client object itself (`sharePolicyList` and `bSharePolicyListModified` of its resource
/// reference), as `clientShareResource_IMPL` and `rsShareListInsert`/`rsShareListRemove` keep it: 0xd04 and
/// `NV_ESC_RM_SHARE` on the client handle change it. It is the active list of every object of the client that has no
/// modified list on itself or an ancestor; while it is unmodified, the server default is ([`DEFAULT_SHARE_POLICY`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShareList {
    entries: [Option<SharePolicy>; SHARE_ENTRIES],
    modified: bool,
}

impl ShareList {
    pub const fn new() -> Self {
        Self {
            entries: [None; SHARE_ENTRIES],
            modified: false,
        }
    }
    pub fn entries(&self) -> impl Iterator<Item = &SharePolicy> {
        self.entries.iter().flatten()
    }
    /// The policies of the list `rsAccessGetActiveShareList` returns for the client object: its own once modified,
    /// else the server default.
    pub fn active(&self) -> impl Iterator<Item = SharePolicy> + '_ {
        let default = (!self.modified).then_some(DEFAULT_SHARE_POLICY);
        self.entries
            .iter()
            .flatten()
            .copied()
            .filter(|_| self.modified)
            .chain(default)
    }
    /// The rights the client object's active list shares with a caller ([`shared_rights`]).
    pub fn shared_rights(&self, matches: impl Fn(&SharePolicy) -> bool) -> u32 {
        shared_rights(self.active(), matches)
    }
    /// The client `client` goes away ([`SharePolicy::forget_client`]).
    pub fn remove_client(&mut self, client: u32) {
        for slot in &mut self.entries {
            if slot.as_mut().is_some_and(|p| p.forget_client(client)) {
                *slot = None;
            }
        }
    }
    /// `clientShareResource_IMPL` (rs_client.c) on the client object, after its checks: the first change starts the
    /// list from the active one when it composes (the server default: the client object has no parent), else from
    /// none; a plain share then clears the list, and the policy is removed or inserted.
    pub(crate) fn apply(&mut self, policy: &SharePolicy) -> NvStatus {
        if !self.modified {
            if policy.action & SHARE_ACTION_COMPOSE != 0 {
                self.entries[0] = Some(DEFAULT_SHARE_POLICY);
            }
            self.modified = true;
        }
        if policy.action & SHARE_ACTION_COMPOSE == 0 {
            for entry in self.entries.iter_mut() {
                *entry = core::hint::black_box(None);
            }
        }
        let found = self
            .entries
            .iter_mut()
            .find(|slot| slot.is_some_and(|entry| entry.same_key(policy)));
        if policy.action & SHARE_ACTION_REVOKE != 0 {
            // `rsShareListRemove`: a policy left with no right is erased from the list
            if let Some(slot) = found {
                if slot
                    .as_mut()
                    .is_some_and(|entry| entry.revoke(policy.access_mask))
                {
                    *slot = None;
                }
            }
            return status::OK;
        }
        if let Some(entry) = found.and_then(|slot| slot.as_mut()) {
            entry.merge(policy);
            return status::OK;
        }
        match self.entries.iter_mut().find(|entry| entry.is_none()) {
            Some(slot) => {
                *slot = Some(*policy);
                status::OK
            }
            None => status::NO_MEMORY,
        }
    }
    /// 0xd04 `NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY` (12 bytes) on the client
    /// `own`. `client_exists` answers whether a handle names a live client: a policy of
    /// type CLIENT that is not a revocation and targets another client needs that client
    /// (the original takes a back reference on it), otherwise INVALID_OBJECT_HANDLE.
    pub fn set_inherited(
        &mut self,
        own: u32,
        params: &[u8],
        client_exists: impl Fn(u32) -> bool,
    ) -> NvStatus {
        if params.len() < 12 {
            return status::INVALID_PARAM_STRUCT;
        }
        let policy = SharePolicy::decode(params);
        if policy.kind >= SHARE_TYPE_MAX {
            return status::INVALID_ARGUMENT;
        }
        if policy.kind == SHARE_TYPE_CLIENT
            && policy.action & SHARE_ACTION_REVOKE == 0
            && policy.target != own
            && !client_exists(policy.target)
        {
            return status::INVALID_OBJECT_HANDLE;
        }
        self.apply(&policy)
    }
}

impl Default for ShareList {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    pub struct Table {
        pub probed: &'static [ProbedGpu],
        pub attached: &'static [AttachedGpu],
        pub imex: u32,
    }
    impl SystemView for Table {
        fn probed(&self, index: usize) -> Option<ProbedGpu> {
            self.probed.get(index).copied()
        }
        fn attached(&self, index: usize) -> Option<AttachedGpu> {
            self.attached.get(index).copied()
        }
        fn imex_channel_count(&self) -> u32 {
            self.imex
        }
    }
    const ONE: Table = Table {
        probed: &[ProbedGpu {
            gpu_id: 0xb300,
            extra: 0,
            excluded: false,
        }],
        attached: &[],
        imex: 0,
    };
    /// `gpumgrGetSliLinks` (620.85.02 `gpu_mgr_sli.c:497-586`): every word INVALID_ID and OK with no or one attached
    /// GPU, whatever the caller's buffer held (0xa5 in the control sweep); two attached GPUs need SLI link routes
    /// nvdriver does not keep, so it stays NOT_SUPPORTED (SD-204) and the buffer is left.
    #[test]
    fn video_links_are_all_invalid_with_fewer_than_two_attached_gpus() {
        const fn gpu(gpu_id: u32, gpu_instance: u32) -> AttachedGpu {
            AttachedGpu {
                gpu_id,
                gpu_instance,
                device_instance: gpu_instance,
                subdevice_instance: 0,
                board_id: 0,
                numa_id: INVALID_ID,
                sli_status: 0,
                flags: IdFlags {
                    ats: false,
                    in_use: false,
                    sli_linked: false,
                    mobile: false,
                    primary: false,
                    bit4: false,
                    soc: false,
                    zero_fb: false,
                    soc_display: false,
                    soc_display_igpu: false,
                },
            }
        }
        const ATTACHED: [AttachedGpu; 2] = [gpu(0xb300, 0), gpu(0x1700, 1)];
        for attached in [&ATTACHED[..0], &ATTACHED[..1]] {
            let table = Table {
                probed: &[],
                attached,
                imex: 0,
            };
            let mut links = [0xa5u8; 1152];
            assert_eq!(video_links(&table, &mut links), status::OK);
            assert!(links.iter().all(|byte| *byte == 0xff));
            let mut links = [0u8; 1152];
            assert_eq!(video_links(&table, &mut links), status::OK);
            assert!(links.iter().all(|byte| *byte == 0xff));
            assert_eq!(
                video_links(&table, &mut [0u8; 1151]),
                status::INVALID_PARAM_STRUCT
            );
        }
        let two = Table {
            probed: &[],
            attached: &ATTACHED,
            imex: 0,
        };
        let mut links = [0xa5u8; 1152];
        assert_eq!(video_links(&two, &mut links), status::NOT_SUPPORTED);
        assert!(links.iter().all(|byte| *byte == 0xa5));
    }

    #[test]
    fn one_probed_gpu_that_is_not_attached() {
        let mut block = [0xa5u8; 384];
        assert_eq!(probed_ids(&ONE, &mut block), status::OK);
        assert_eq!(get(&block, 0), 0xb300);
        assert_eq!(get(&block, 4), INVALID_ID);
        assert_eq!(get(&block, 0x80), INVALID_ID);
        assert_eq!(get(&block, 0x100), 0);
        assert_eq!(get(&block, 0x104), 0xa5a5_a5a5);
        let mut ids = [0xa5u8; 128];
        assert_eq!(attached_ids(&ONE, &mut ids), status::OK);
        assert!(ids.iter().all(|byte| *byte == 0xff));
        let mut info = [0u8; 32];
        put(&mut info, 0, 0xb300);
        assert_eq!(id_info_v2(&ONE, &mut info), status::INVALID_ARGUMENT);
        let mut active = [0xa5u8; 3076];
        assert_eq!(active_device_ids(&ONE, &mut active), status::OK);
        assert_eq!(get(&active, 0), 1);
        assert_eq!(get(&active, 4), 0xb300);
        assert_eq!(get(&active, 8), INVALID_ID);
        let mut attach = [0xffu8; 132];
        put(&mut attach, 0, 0xb300);
        assert_eq!(attach_ids(&ONE, &mut attach), status::OK);
        put(&mut attach, 4, 0x1a00);
        assert_eq!(attach_ids(&ONE, &mut attach), status::INVALID_ARGUMENT);
        let mut mask = [0u8; 4];
        assert_eq!(features(&ONE, &mut mask), status::OK);
        assert_eq!(mask, [1, 0, 0, 0]);
    }
    #[test]
    fn features_of_the_580_open_kernel_rm() {
        // stock 620.85.02 (open kernel module) on the RTX 3090 answers 8: no SLI bit, IMEX channels [O]
        struct Open;
        impl SystemView for Open {
            fn probed(&self, index: usize) -> Option<ProbedGpu> {
                ONE.probed(index)
            }
            fn attached(&self, index: usize) -> Option<AttachedGpu> {
                ONE.attached(index)
            }
            fn imex_channel_count(&self) -> u32 {
                2048
            }
            fn open_kernel_rm(&self) -> bool {
                true
            }
        }
        crate::rmapi::abi::set_thread_override(Some(crate::rmapi::abi::Abi::R580));
        let mut mask = [0xa5u8; 4];
        let st = features(&Open, &mut mask);
        crate::rmapi::abi::set_thread_override(None);
        assert_eq!(st, status::OK);
        assert_eq!(mask, [8, 0, 0, 0]);
    }
    #[test]
    fn features_of_the_615_open_kernel_rm() {
        // stock 615.71.09 on the RTX 4090 answers 8: no SLI bit, IMEX channels at the default count [O]
        crate::rmapi::abi::set_thread_override(Some(crate::rmapi::abi::Abi::Gmc));
        let mut mask = [0xa5u8; 4];
        let st = features(&ONE, &mut mask);
        crate::rmapi::abi::set_thread_override(None);
        assert_eq!(st, status::OK);
        assert_eq!(mask, [8, 0, 0, 0]);
    }
    #[test]
    fn id_flags_of_the_captured_v100() {
        // The capture shows gpuFlags 0x10 before any client uses the GPU and 0x11 after.
        let mut flags = IdFlags {
            bit4: true,
            ..IdFlags::default()
        };
        assert_eq!(flags.word(), 0x10);
        flags.in_use = true;
        assert_eq!(flags.word(), 0x11);
    }
    #[test]
    fn build_version_buffer_rules() {
        let mut block = [0u8; 40];
        put(&mut block, 0, 0x50);
        for index in 0..3 {
            block[8 + 8 * index..16 + 8 * index]
                .copy_from_slice(&(0x1000u64 * (index as u64 + 1)).to_le_bytes());
        }
        let mut writes = UserWrites::default();
        assert_eq!(build_version(&mut block, &mut writes), status::OK);
        assert_eq!(writes.count, 3);
        assert_eq!(writes.writes[2].text, TITLE_Z);
        for (text, terminated) in [
            (DRIVER_VERSION, DRIVER_VERSION_Z),
            (VERSION, VERSION_Z),
            (TITLE, TITLE_Z),
        ] {
            assert_eq!(terminated.split_last(), Some((&0, text)));
        }
        assert_eq!(DRIVER_VERSION, nv_rs_abi::DRIVER_VERSION);
        assert_eq!(get(&block, 32), CHANGELIST);
        let mut short = block;
        put(&mut short, 0, 52);
        put(&mut short, 32, 0);
        assert_eq!(
            build_version(&mut short, &mut writes),
            status::INVALID_PARAM_STRUCT
        );
        assert_eq!(writes.count, 0);
        assert_eq!(get(&short, 32), 0);
        let mut query = block;
        query[16..24].fill(0);
        put(&mut query, 0, 4);
        put(&mut query, 32, 0);
        assert_eq!(build_version(&mut query, &mut writes), status::OK);
        assert_eq!((get(&query, 0), get(&query, 32), writes.count), (64, 0, 0));

        let strict = VersionStore::new();
        strict.set_strict_check(true);
        let mut strict_query = block;
        strict_query[16..24].fill(0);
        put(&mut strict_query, 0, 4);
        put(&mut strict_query, 32, 0);
        assert_eq!(
            build_version_with_version(&mut strict_query, &mut writes, &strict, None),
            status::OK
        );
        assert_eq!(
            (get(&strict_query, 0), get(&strict_query, 32), writes.count),
            (53, 0, 0)
        );
    }
    /// The 12 bytes of `NV0000_CTRL_CLIENT_SET_INHERITED_SHARE_POLICY_PARAMS` (an `RS_SHARE_POLICY`).
    fn share_block(target: u32, mask: u32, kind: u16, action: u8) -> [u8; 12] {
        let mut bytes = [0u8; 12];
        put(&mut bytes, 0, target);
        put(&mut bytes, 4, mask);
        bytes[8..10].copy_from_slice(&kind.to_le_bytes());
        bytes[10] = action;
        bytes
    }
    #[test]
    fn share_policy_statuses() {
        let mut list = ShareList::new();
        let own = 0xc1d0_0000;
        let block = share_block;
        assert_eq!(
            list.set_inherited(own, &block(own, 1, 4, 0), |_| false),
            status::OK
        );
        assert_eq!(
            list.set_inherited(own, &block(own, 4, 4, 4), |_| false),
            status::OK
        );
        assert_eq!(list.entries().count(), 1);
        assert_eq!(list.entries().next().unwrap().access_mask, 5);
        assert_eq!(
            list.set_inherited(own, &block(0, 1, 3, 0), |_| false),
            status::INVALID_OBJECT_HANDLE
        );
        assert_eq!(list.entries().count(), 1);
        assert_eq!(
            list.set_inherited(own, &block(0, 1, 3, 1), |_| false),
            status::OK
        );
        assert_eq!(
            list.set_inherited(own, &block(own, 1, 8, 0), |_| true),
            status::INVALID_ARGUMENT
        );
    }
    // `rsShareListRemove` erases a policy a revoke leaves with no right, so a full list takes a new grant again;
    // `rsSharePolicyEquals` keys a CLIENT policy by its target and every other type without one. The first COMPOSE
    // copies the server default into the list, which takes one of its entries.
    #[test]
    fn a_revoke_that_leaves_no_right_frees_the_entry() {
        let mut list = ShareList::new();
        let own = 0xc1d0_0000;
        let set = |list: &mut ShareList, target: u32, mask: u32, kind: u16, action: u8| {
            list.set_inherited(own, &share_block(target, mask, kind, action), |_| true)
        };
        for target in 1..SHARE_ENTRIES as u32 {
            assert_eq!(set(&mut list, target, 1, SHARE_TYPE_CLIENT, 4), status::OK);
        }
        assert_eq!(
            set(&mut list, 100, 1, SHARE_TYPE_CLIENT, 4),
            status::NO_MEMORY
        );
        for target in 1..SHARE_ENTRIES as u32 {
            assert_eq!(set(&mut list, target, 1, SHARE_TYPE_CLIENT, 5), status::OK);
        }
        assert_eq!(list.entries().count(), 1);
        assert_eq!(set(&mut list, 100, 1, SHARE_TYPE_CLIENT, 4), status::OK);
        // two PID policies with different targets are one policy, and the default's PID policy is that one
        assert_eq!(set(&mut list, 7, 1, 4, 4), status::OK);
        assert_eq!(set(&mut list, 8, 4, 4, 4), status::OK);
        assert_eq!(list.entries().filter(|p| p.kind == 4).count(), 1);
        assert_eq!(list.entries().count(), 2);
    }
    // `rsAccessGetActiveShareList`: an unmodified client object answers with the server default; the first change
    // starts from it when it composes and from none when it does not (`clientShareResource_IMPL`).
    #[test]
    fn the_first_compose_starts_from_the_server_default() {
        let own = 0xc1d0_0000;
        let pid = |p: &SharePolicy| p.kind == SHARE_TYPE_PID;
        let mut list = ShareList::new();
        assert_eq!(list.entries().count(), 0);
        assert_eq!(list.shared_rights(pid), ACCESS_DUP_OBJECT);
        assert_eq!(
            list.set_inherited(
                own,
                &share_block(0, ACCESS_DEBUG, SHARE_TYPE_ALL, 4),
                |_| true
            ),
            status::OK
        );
        assert_eq!(list.entries().count(), 2);
        assert_eq!(list.shared_rights(pid), ACCESS_DUP_OBJECT);
        let mut list = ShareList::new();
        assert_eq!(
            list.set_inherited(
                own,
                &share_block(0, ACCESS_DEBUG, SHARE_TYPE_ALL, 0),
                |_| true
            ),
            status::OK
        );
        assert_eq!(list.entries().count(), 1);
        assert_eq!(list.shared_rights(pid), 0);
    }
    // `_rsAccessGetSharedRights`: allow policies that match grant, REQUIRE policies that do not match withhold.
    #[test]
    fn a_require_that_is_not_met_withholds_its_rights() {
        let mut list = ShareList::new();
        let own = 0xc1d0_0000;
        assert_eq!(
            list.set_inherited(own, &share_block(0, 5, 1, 0), |_| true),
            status::OK
        );
        assert_eq!(
            list.set_inherited(own, &share_block(100, 4, SHARE_TYPE_CLIENT, 6), |_| true),
            status::OK
        );
        let to = |dst: u32| {
            list.shared_rights(|p| p.kind == 1 || (p.kind == SHARE_TYPE_CLIENT && p.target == dst))
        };
        assert_eq!(to(100), 5);
        assert_eq!(to(101), 1);
        // the client the REQUIRE names goes away: its requirement stays, so the others are still withheld, also
        // from a client that takes the handle later
        list.remove_client(100);
        assert_eq!(list.entries().count(), 2);
        let to = |list: &ShareList, dst: u32| {
            list.shared_rights(|p| p.kind == 1 || (p.kind == SHARE_TYPE_CLIENT && p.target == dst))
        };
        assert_eq!(to(&list, 101), 1);
        assert_eq!(to(&list, 100), 1);
        // a revoke naming the client still finds the requirement
        assert_eq!(
            list.set_inherited(own, &share_block(100, 4, SHARE_TYPE_CLIENT, 7), |_| true),
            status::OK
        );
        assert_eq!(list.entries().count(), 1);
        assert_eq!(to(&list, 101), 5);
    }
    // The owner names a retired requirement's handle again for some of its rights: those apply to the client that has
    // the handle now, the others stay withheld from every caller until they are named or revoked.
    #[test]
    fn a_retired_requirement_named_again_applies_only_the_named_rights() {
        let mut list = ShareList::new();
        let own = 0xc1d0_0000;
        let set = |list: &mut ShareList, target: u32, mask: u32, kind: u16, action: u8| {
            list.set_inherited(own, &share_block(target, mask, kind, action), |_| true)
        };
        let to = |list: &ShareList, dst: u32| {
            list.shared_rights(|p| p.kind == 1 || (p.kind == SHARE_TYPE_CLIENT && p.target == dst))
        };
        assert_eq!(set(&mut list, 0, 7, 1, 0), status::OK);
        assert_eq!(set(&mut list, 100, 6, SHARE_TYPE_CLIENT, 6), status::OK);
        list.remove_client(100);
        assert_eq!(to(&list, 100), 1);
        // a new client 100 meets the requirement for the right named again (4), not for the other one (2)
        assert_eq!(set(&mut list, 100, 4, SHARE_TYPE_CLIENT, 6), status::OK);
        assert_eq!(to(&list, 100), 5);
        assert_eq!(to(&list, 101), 1);
        // revoking the retired right leaves the named one required
        assert_eq!(set(&mut list, 100, 2, SHARE_TYPE_CLIENT, 7), status::OK);
        assert_eq!(list.entries().count(), 2);
        assert_eq!(to(&list, 100), 7);
        assert_eq!(to(&list, 101), 3);
    }
    // Two requirements of clients that both went away keep their own keys: revoking one leaves the other withholding.
    #[test]
    fn retired_requirements_keep_their_own_targets() {
        let mut list = ShareList::new();
        let own = 0xc1d0_0000;
        let set = |list: &mut ShareList, target: u32, mask: u32, kind: u16, action: u8| {
            list.set_inherited(own, &share_block(target, mask, kind, action), |_| true)
        };
        assert_eq!(set(&mut list, 0, 5, 1, 0), status::OK);
        assert_eq!(set(&mut list, 100, 4, SHARE_TYPE_CLIENT, 6), status::OK);
        assert_eq!(set(&mut list, 101, 4, SHARE_TYPE_CLIENT, 6), status::OK);
        list.remove_client(100);
        list.remove_client(101);
        assert_eq!(list.entries().count(), 3);
        let all = |list: &ShareList| list.shared_rights(|p| p.kind == 1);
        assert_eq!(all(&list), 1);
        assert_eq!(set(&mut list, 100, 4, SHARE_TYPE_CLIENT, 7), status::OK);
        assert_eq!(all(&list), 1);
        assert_eq!(set(&mut list, 101, 4, SHARE_TYPE_CLIENT, 7), status::OK);
        assert_eq!(all(&list), 5);
        assert_eq!(list.entries().count(), 1);
    }
    #[test]
    fn p2p_get_caps_v2_matches_nv019707rm_and_stock_v100() {
        struct OneGpu;
        impl SystemView for OneGpu {
            fn probed(&self, _: usize) -> Option<ProbedGpu> {
                None
            }
            fn attached(&self, i: usize) -> Option<AttachedGpu> {
                if i == 0 {
                    Some(AttachedGpu {
                        gpu_id: 0x1a00,
                        gpu_instance: 0,
                        device_instance: 0,
                        subdevice_instance: 0,
                        board_id: 0,
                        numa_id: INVALID_ID,
                        sli_status: 0,
                        flags: IdFlags::default(),
                    })
                } else {
                    None
                }
            }
            fn imex_channel_count(&self) -> u32 {
                0
            }
        }
        let mut buf = [0u8; 176];
        // gpuCount = 0 -> INVALID_ARGUMENT
        assert_eq!(p2p_get_caps_v2(&OneGpu, &mut buf), status::INVALID_ARGUMENT);
        // gpuCount = 1, unknown GPU -> INVALID_ARGUMENT
        put(&mut buf, 0, 0x9999);
        put(&mut buf, 0x80, 1);
        assert_eq!(p2p_get_caps_v2(&OneGpu, &mut buf), status::INVALID_ARGUMENT);
        // gpuCount = 1, attached GPU -> exact stock V100 reply
        put(&mut buf, 0, 0x1a00);
        assert_eq!(p2p_get_caps_v2(&OneGpu, &mut buf), status::OK);
        assert_eq!(get(&buf, 0x84), 0x67);
        assert_eq!(
            &buf[0x90..0xa0],
            &[0, 0, 5, 5, 0, 0, 0, 5, 5, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn p2p_get_caps_v2_and_matrix_two_gpus_pcie_bar1() {
        struct TwoGpus;
        impl SystemView for TwoGpus {
            fn probed(&self, _: usize) -> Option<ProbedGpu> {
                None
            }
            fn attached(&self, i: usize) -> Option<AttachedGpu> {
                match i {
                    0 => Some(AttachedGpu {
                        gpu_id: 0x0100,
                        gpu_instance: 0,
                        device_instance: 0,
                        subdevice_instance: 0,
                        board_id: 0,
                        numa_id: INVALID_ID,
                        sli_status: 0,
                        flags: IdFlags::default(),
                    }),
                    1 => Some(AttachedGpu {
                        gpu_id: 0x0200,
                        gpu_instance: 1,
                        device_instance: 1,
                        subdevice_instance: 0,
                        board_id: 0,
                        numa_id: INVALID_ID,
                        sli_status: 0,
                        flags: IdFlags::default(),
                    }),
                    _ => None,
                }
            }
            fn imex_channel_count(&self) -> u32 {
                0
            }
        }
        let mut buf = [0u8; 176];
        put(&mut buf, 0, 0x0100);
        put(&mut buf, 4, 0x0200);
        put(&mut buf, 0x80, 2);
        assert_eq!(p2p_get_caps_v2(&TwoGpus, &mut buf), status::OK);
        assert_eq!(get(&buf, 0x84), 0x47);
        assert_eq!(
            &buf[0x90..0xa0],
            &[0, 0, 5, 5, 0, 5, 0, 5, 5, 0, 0, 0, 0, 0, 0, 0]
        );

        // Matrix query (0x13a)
        let mut mat = [0u8; 1352];
        put(&mut mat, 0, 2);
        put(&mut mat, 4, 0);
        put(&mut mat, 8, 0x0100);
        put(&mut mat, 12, 0x0200);
        assert_eq!(p2p_caps_matrix(&TwoGpus, &mut mat), status::OK);
        assert_eq!(get(&mat, 72), 0x67); // (0,0) loopback
        assert_eq!(get(&mat, 72 + 4), 0x47); // (0,1) PCIe BAR1 P2P
        assert_eq!(get(&mat, 72 + 4 * 8), 0x47); // (1,0) PCIe BAR1 P2P
        assert_eq!(get(&mat, 72 + 4 * 9), 0x67); // (1,1) loopback
    }

    #[test]
    fn p2p_get_caps_v2_three_gpu_nvlink_ce_mask_stays_fixed() {
        struct ThreeGpus;
        impl SystemView for ThreeGpus {
            fn probed(&self, _: usize) -> Option<ProbedGpu> {
                None
            }
            fn attached(&self, i: usize) -> Option<AttachedGpu> {
                (i < 3).then(|| AttachedGpu {
                    gpu_id: 0x0100 + 0x100 * i as u32,
                    gpu_instance: i as u32,
                    device_instance: i as u32,
                    subdevice_instance: 0,
                    board_id: 0,
                    numa_id: INVALID_ID,
                    sli_status: 0,
                    flags: IdFlags::default(),
                })
            }
            fn imex_channel_count(&self) -> u32 {
                0
            }
            fn nvlink_link_mask(&self, local: u32, remote: u32) -> u8 {
                if local != remote {
                    2
                } else {
                    0
                }
            }
        }
        let mut buf = [0u8; 176];
        put(&mut buf, 0, 0x0100);
        put(&mut buf, 4, 0x0200);
        put(&mut buf, 8, 0x0300);
        put(&mut buf, 0x80, 3);
        assert_eq!(p2p_get_caps_v2(&ThreeGpus, &mut buf), status::OK);
        assert_eq!(get(&buf, 0x84), 0x1b);
        assert_eq!(get(&buf, 0x88), 0x30);
        assert_eq!(get(&buf, 0x8c), 0x30);
    }

    #[test]
    fn p2p_get_caps_v2_and_matrix_force_p2p_atomics_opt_in() {
        struct TwoGpusAtomics {
            requester: bool,
        }
        impl SystemView for TwoGpusAtomics {
            fn probed(&self, _: usize) -> Option<ProbedGpu> {
                None
            }
            fn attached(&self, index: usize) -> Option<AttachedGpu> {
                let ids = [0x0100, 0x0200];
                ids.get(index).map(|&gpu_id| AttachedGpu {
                    gpu_id,
                    gpu_instance: index as u32,
                    device_instance: index as u32,
                    subdevice_instance: 0,
                    board_id: 0,
                    numa_id: INVALID_ID,
                    sli_status: 0,
                    flags: IdFlags::default(),
                })
            }
            fn imex_channel_count(&self) -> u32 {
                0
            }
            fn force_p2p(&self) -> u32 {
                0x211
            }
            fn pcie_p2p_atomics_allowed(&self, _gpu_a: u32, _gpu_b: u32) -> bool {
                self.requester
            }
        }
        let mut buf = [0u8; 176];
        put(&mut buf, 0, 0x0100);
        put(&mut buf, 4, 0x0200);
        put(&mut buf, 0x80, 2);
        assert_eq!(
            p2p_get_caps_v2(&TwoGpusAtomics { requester: true }, &mut buf),
            status::OK
        );
        assert_eq!(get(&buf, 0x84), 0x57); // 0x47 | ATOMICS (0x10)
        assert_eq!(buf[0x93], 0); // ATOMICS status OK

        let mut mat = [0u8; 1352];
        put(&mut mat, 0, 2);
        put(&mut mat, 4, 0);
        put(&mut mat, 8, 0x0100);
        put(&mut mat, 12, 0x0200);
        assert_eq!(
            p2p_caps_matrix(&TwoGpusAtomics { requester: true }, &mut mat),
            status::OK
        );
        assert_eq!(get(&mat, 72), 0x67);
        assert_eq!(get(&mat, 72 + 4), 0x57);
        assert_eq!(get(&mat, 72 + 4 * 8), 0x57);
        assert_eq!(get(&mat, 72 + 4 * 9), 0x67);

        // With the AtomicOp requester not enabled on the device (a refused enable), ATOMICS is
        // neither reported in the caps nor in the matrix, and its status stays NOT_SUPPORTED.
        let no_requester = TwoGpusAtomics { requester: false };
        let mut buf = [0u8; 176];
        put(&mut buf, 0, 0x0100);
        put(&mut buf, 4, 0x0200);
        put(&mut buf, 0x80, 2);
        assert_eq!(p2p_get_caps_v2(&no_requester, &mut buf), status::OK);
        assert_eq!(get(&buf, 0x84), 0x47);
        assert_eq!(buf[0x93], 5);

        let mut mat = [0u8; 1352];
        put(&mut mat, 0, 2);
        put(&mut mat, 4, 0);
        put(&mut mat, 8, 0x0100);
        put(&mut mat, 12, 0x0200);
        assert_eq!(p2p_caps_matrix(&no_requester, &mut mat), status::OK);
        assert_eq!(get(&mat, 72 + 4), 0x47);
        assert_eq!(get(&mat, 72 + 4 * 8), 0x47);
    }

    #[test]
    fn p2p_caps_respect_force_p2p_zero_and_translating_iommu() {
        struct TwoGpusNoPcie {
            nvlink: bool,
        }
        impl SystemView for TwoGpusNoPcie {
            fn probed(&self, _: usize) -> Option<ProbedGpu> {
                None
            }
            fn attached(&self, index: usize) -> Option<AttachedGpu> {
                let ids = [0x0100, 0x0200];
                ids.get(index).map(|&gpu_id| AttachedGpu {
                    gpu_id,
                    gpu_instance: index as u32,
                    device_instance: index as u32,
                    subdevice_instance: 0,
                    board_id: 0,
                    numa_id: INVALID_ID,
                    sli_status: 0,
                    flags: IdFlags::default(),
                })
            }
            fn imex_channel_count(&self) -> u32 {
                0
            }
            fn force_p2p(&self) -> u32 {
                0
            }
            fn nvlink_link_mask(&self, local_gpu: u32, remote_gpu: u32) -> u8 {
                if self.nvlink && local_gpu != remote_gpu {
                    0x3
                } else {
                    0
                }
            }
        }
        // Without NVLink and with force_p2p=0 (or translating IOMMU), PCIe P2P reports 0 caps.
        let mut buf = [0xa5u8; 8348];
        put(&mut buf, 0, 0x0100);
        put(&mut buf, 4, 0x0200);
        put(&mut buf, 0x80, 2);
        assert_eq!(
            p2p_get_caps_v2(&TwoGpusNoPcie { nvlink: false }, &mut buf),
            status::OK
        );
        assert_eq!(get(&buf, 0x84), 0);
        assert_eq!(buf[0x90], 5);

        // Every answer writes the nine status bytes and not the padding behind them, as stock 580.196.11 does [O].
        for (nvlink, count) in [(false, 2), (true, 2), (false, 1)] {
            let mut buf = [0xa5u8; 8348];
            put(&mut buf, 0, 0x0100);
            put(&mut buf, 4, 0x0200);
            put(&mut buf, 0x80, count);
            assert_eq!(
                p2p_get_caps_v2(&TwoGpusNoPcie { nvlink }, &mut buf),
                status::OK
            );
            assert!(buf[0x90..0x99].iter().all(|&byte| byte != 0xa5));
            assert_eq!(buf[0x99..0x9c], [0xa5; 3], "nvlink {nvlink} count {count}");
        }

        let mut mat = [0u8; 1352];
        put(&mut mat, 0, 2);
        put(&mut mat, 4, 0);
        put(&mut mat, 8, 0x0100);
        put(&mut mat, 12, 0x0200);
        assert_eq!(
            p2p_caps_matrix(&TwoGpusNoPcie { nvlink: false }, &mut mat),
            status::OK
        );
        assert_eq!(get(&mat, 72), 0x67); // self
        assert_eq!(get(&mat, 72 + 4), 0); // peer disabled
        assert_eq!(get(&mat, 72 + 4 * 8), 0); // peer disabled
        assert_eq!(get(&mat, 72 + 4 * 9), 0x67); // self

        // Active NVLink peers are still advertised even when PCIe P2P is disabled.
        assert_eq!(
            p2p_get_caps_v2(&TwoGpusNoPcie { nvlink: true }, &mut buf),
            status::OK
        );
        assert_eq!(get(&buf, 0x84), 0x1b);
    }

    /// `CliGetSystemP2pCaps` (580.178.04 `client_resource.c:391-428`): `gpuCount * gpuCount` words of each table, the
    /// peer id of a link that is there, and nothing else.
    #[test]
    fn peer_id_tables_hold_the_links_of_the_gpus_asked_for() {
        struct Chips {
            egm: &'static [u32],
        }
        impl SystemView for Chips {
            fn probed(&self, _: usize) -> Option<ProbedGpu> {
                None
            }
            fn attached(&self, _: usize) -> Option<AttachedGpu> {
                None
            }
            fn imex_channel_count(&self) -> u32 {
                0
            }
            fn has_egm_peer_ids(&self, gpu_id: u32) -> bool {
                self.egm.contains(&gpu_id)
            }
        }
        const SENT: u32 = 0xa5a5_a5a5;
        const NO: u32 = INVALID_ID;
        // GPU 0x100 uses id 3 for 0x200, which uses id 5 for it; 0x300 has no link.
        let link = |local: u32, remote: u32| match (local, remote) {
            (0x100, 0x200) => Some(3),
            (0x200, 0x100) => Some(5),
            _ => None,
        };
        let check = |ids: &[u32], egm: &'static [u32], bus: &[u32], egm_ids: &[u32]| {
            let mut params = [0xa5u8; 8348];
            for (i, &id) in ids.iter().enumerate() {
                put(&mut params, 4 * i, id);
            }
            put(&mut params, 0x80, ids.len() as u32);
            let sent = params;
            p2p_peer_id_tables(&Chips { egm }, &mut params, link);
            assert_eq!(params[..0x9c], sent[..0x9c], "{ids:x?}");
            for (table, expected) in [(0x9c, bus), (0x109c, egm_ids)] {
                for word in 0..1024 {
                    assert_eq!(
                        get(&params, table + 4 * word),
                        expected.get(word).copied().unwrap_or(SENT),
                        "{ids:x?} table {table:#x} word {word}"
                    );
                }
            }
        };
        check(&[0x100, 0x200], &[], &[NO, 3, 5, NO], &[0; 4]);
        check(&[0x200, 0x100], &[], &[NO, 5, 3, NO], &[0; 4]);
        check(&[0x100, 0x300], &[], &[NO; 4], &[0; 4]);
        check(
            &[0x100, 0x300, 0x200],
            &[],
            &[NO, NO, 3, NO, NO, NO, 5, NO, NO],
            &[0; 9],
        );
        // One GPU, alone or named twice, is one word.
        check(&[0x100], &[], &[NO], &[0]);
        check(&[0x100, 0x100], &[], &[NO], &[0]);
        // GH100 and later look the second table up, per local GPU.
        check(&[0x100, 0x200], &[0x200], &[NO, 3, 5, NO], &[0, 0, NO, NO]);
        // All 32 GPUs fill both tables.
        let ids: [u32; MAX_GPUS] = core::array::from_fn(|i| 0x1000 + i as u32);
        check(&ids, &[], &[NO; 1024], &[0; 1024]);

        // 0x127 has no tables.
        let mut short = [0xa5u8; 176];
        put(&mut short, 0x80, 1);
        let sent = short;
        p2p_peer_id_tables(&Chips { egm: &[] }, &mut short, link);
        assert_eq!(short, sent);
    }

    #[test]
    fn short_param_buffers_return_invalid_param_struct() {
        let mut short = [0u8; 3];
        let mut writes = UserWrites::default();
        assert_eq!(
            get_pci_info(&ONE, &mut [0u8; 11]),
            status::INVALID_PARAM_STRUCT
        );
        assert_eq!(
            query_drain_state(&ONE, &mut [0u8; 11]),
            status::INVALID_PARAM_STRUCT
        );
        assert_eq!(
            wait_attach_nodes(&ONE, &short),
            status::INVALID_PARAM_STRUCT
        );
        assert_eq!(memop_enable(&ONE, &mut short), status::INVALID_PARAM_STRUCT);
        assert_eq!(
            fabric_status(&ONE, &mut short),
            status::INVALID_PARAM_STRUCT
        );
        assert_eq!(detach_ids(&ONE, &mut short), status::INVALID_PARAM_STRUCT);
        assert_eq!(features(&ONE, &mut short), status::INVALID_PARAM_STRUCT);
        assert_eq!(
            probed_ids(&ONE, &mut [0u8; 383]),
            status::INVALID_PARAM_STRUCT
        );
        // R470's 256-byte layout is not admitted on the R580 interface (stock 580 refuses it)
        assert_eq!(
            probed_ids(&ONE, &mut [0u8; 256]),
            status::INVALID_PARAM_STRUCT
        );
        assert_eq!(
            attach_ids(&ONE, &mut [0u8; 127]),
            status::INVALID_PARAM_STRUCT
        );
        assert_eq!(
            attached_ids(&ONE, &mut [0u8; 127]),
            status::INVALID_PARAM_STRUCT
        );
        assert_eq!(
            id_info_v2(&ONE, &mut [0u8; 31]),
            status::INVALID_PARAM_STRUCT
        );
        assert_eq!(id_info(&ONE, &mut [0u8; 39]), status::INVALID_PARAM_STRUCT);
        assert_eq!(
            active_device_ids(&ONE, &mut [0u8; 387]),
            status::INVALID_PARAM_STRUCT
        );
        assert_eq!(boost_group_info(&mut short), status::INVALID_PARAM_STRUCT);
        assert_eq!(
            p2p_caps_matrix(&ONE, &mut [0u8; 1351]),
            status::INVALID_PARAM_STRUCT
        );
        assert_eq!(
            build_version_v2(&mut [0u8; 1031]),
            status::INVALID_PARAM_STRUCT
        );
        assert_eq!(
            build_version(&mut [0u8; 39], &mut writes),
            status::INVALID_PARAM_STRUCT
        );
        let mut shares = ShareList::new();
        assert_eq!(
            shares.set_inherited(1, &[0u8; 11], |_| true),
            status::INVALID_PARAM_STRUCT
        );
    }

    #[test]
    fn p2p_caps_matrix_leaves_output_untouched_on_invalid_gpu_id() {
        struct OneAttached;
        impl SystemView for OneAttached {
            fn probed(&self, _: usize) -> Option<ProbedGpu> {
                None
            }
            fn attached(&self, i: usize) -> Option<AttachedGpu> {
                (i == 0).then_some(AttachedGpu {
                    gpu_id: 0x0100,
                    gpu_instance: 0,
                    device_instance: 0,
                    subdevice_instance: 0,
                    board_id: 0,
                    numa_id: INVALID_ID,
                    sli_status: 0,
                    flags: IdFlags::default(),
                })
            }
            fn imex_channel_count(&self) -> u32 {
                0
            }
        }
        let mut mat = [0xa5u8; 1352];
        put(&mut mat, 0, 1);
        put(&mut mat, 4, 2);
        put(&mut mat, 8, 0x0100);
        put(&mut mat, 40, 0x0100);
        put(&mut mat, 44, 0x9999); // unattached GPU in grpB
        assert_eq!(
            p2p_caps_matrix(&OneAttached, &mut mat),
            status::INVALID_ARGUMENT
        );
        assert!(
            mat[72..1352].iter().all(|&b| b == 0xa5),
            "failed p2p_caps_matrix must not clobber output arrays"
        );
    }

    /// `cliresCtrlCmdGpuGetUuidInfo_IMPL` / `gpumgrGetGpuFromUuid` (620.85.02 `client_resource.c:5180`,
    /// `gpu_mgr.c:2484`): attached GPUs in instance order, each GID in the caller's format compared with the leading
    /// bytes of `gpuUuid`; a SHA-256 type or no match is OBJECT_NOT_FOUND with the outputs untouched.
    #[test]
    fn gpu_uuid_info_finds_the_attached_gpu_by_its_gid() {
        struct TwoAttached;
        const UUIDS: [[u8; 16]; 2] = [
            [
                0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d,
                0x1e, 0x1f,
            ],
            [
                0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xab, 0xac, 0xad,
                0xae, 0xaf,
            ],
        ];
        const IDS: [u32; 2] = [0x0100, 0x4200];
        impl SystemView for TwoAttached {
            fn probed(&self, _: usize) -> Option<ProbedGpu> {
                None
            }
            fn attached(&self, i: usize) -> Option<AttachedGpu> {
                (i < 2).then(|| AttachedGpu {
                    gpu_id: IDS[i],
                    gpu_instance: i as u32,
                    device_instance: 3 + i as u32,
                    subdevice_instance: 0,
                    board_id: 0,
                    numa_id: INVALID_ID,
                    sli_status: 0,
                    flags: IdFlags::default(),
                })
            }
            fn imex_channel_count(&self) -> u32 {
                0
            }
            fn gid_uuid(&self, gpu_id: u32) -> Option<[u8; 16]> {
                IDS.iter().position(|&id| id == gpu_id).map(|i| UUIDS[i])
            }
        }
        let query = |uuid: &[u8], flags: u32| {
            let mut p = [0xa5u8; 272];
            p[..uuid.len()].copy_from_slice(uuid);
            put(&mut p, 0x100, flags);
            let st = gpu_uuid_info(&TwoAttached, &mut p);
            (st, p)
        };
        // binary: the second GPU's 16 bytes; whatever follows them in gpuUuid is not compared
        let (st, p) = query(&UUIDS[1], 2);
        assert_eq!(st, status::OK);
        assert_eq!(
            [get(&p, 0x104), get(&p, 0x108), get(&p, 0x10c)],
            [0x4200, 4, 0]
        );
        // ASCII (format 0, and 1 and 3, which are not BINARY): the text with its NUL
        let mut text = [0u8; 41];
        crate::rmapi::gpu::write_uuid_text(&mut text, b"GPU-", &UUIDS[0]);
        for flags in [0, 1, 3] {
            let (st, p) = query(&text, flags);
            assert_eq!(st, status::OK, "flags {flags}");
            assert_eq!(
                [get(&p, 0x104), get(&p, 0x108), get(&p, 0x10c)],
                [0x0100, 3, 0]
            );
        }
        // the text without its NUL does not match
        let (st, p) = query(&text[..40], 0);
        assert_eq!(st, status::OBJECT_NOT_FOUND);
        assert!(p[0x104..].iter().all(|&b| b == 0xa5));
        // binary bytes asked for as text, and SHA-256 (bit 2) even with a matching GID
        assert_eq!(query(&UUIDS[0], 0).0, status::OBJECT_NOT_FOUND);
        assert_eq!(query(&UUIDS[0], 6).0, status::OBJECT_NOT_FOUND);
        assert_eq!(query(&text, 4).0, status::OBJECT_NOT_FOUND);
        // the sweep's input: every byte 0xa5
        let mut p = [0xa5u8; 272];
        assert_eq!(
            gpu_uuid_info(&TwoAttached, &mut p),
            status::OBJECT_NOT_FOUND
        );
        assert!(p.iter().all(|&b| b == 0xa5));
        assert_eq!(
            gpu_uuid_info(&TwoAttached, &mut [0u8; 271]),
            status::INVALID_PARAM_STRUCT
        );
    }

    fn make_version_ioctl(cmd: u32, text: &[u8]) -> [u8; 72] {
        use nv_rs_abi::{RmApiVersion, Wire};
        let mut version_string = [0u8; 64];
        let copy_len = text.len().min(64);
        version_string[..copy_len].copy_from_slice(&text[..copy_len]);
        let req = RmApiVersion {
            cmd,
            reply: 0,
            version_string,
        };
        let mut buf = [0u8; 72];
        req.encode(&mut buf).unwrap();
        buf
    }

    fn read_cstr(bytes: &[u8]) -> &[u8] {
        let len = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        &bytes[..len]
    }

    #[test]
    fn version_validation_accepts_valid_and_rejects_garbage() {
        for valid in [
            &b"620.73.04"[..],
            b"580.178.04",
            b"570.124.06",
            b"550.54.14",
            b"620.73",
        ] {
            assert!(is_valid_version_bytes(valid), "expected valid: {:?}", valid);
        }
        for invalid in [
            &b""[..],
            b"XXXX",
            b"bad\x01",
            b"580.178.04 ",
            b".580",
            b"580.",
            b"580..1",
            b"...",
            b"v580.178.04",
        ] {
            assert!(
                !is_valid_version_bytes(invalid),
                "expected invalid: {:?}",
                invalid
            );
        }
        let unterminated = [b'5'; 64];
        assert_eq!(parse_cstr_version(&unterminated), None);
    }

    #[test]
    fn auto_negotiation_stays_per_file() {
        use nv_rs_abi::{RmApiVersion, Wire};
        // #1581: one client's 0xd2 negotiation must not change the version
        // later, unnegotiated processes see (libcuda never sends 0xd2).
        let store = VersionStore::new();
        store.set_auto_mode(true);
        store.set_override(b"580.196.07");
        let mut buf = make_version_ioctl(0, b"620.73.04");
        let mut recorded = [0u8; 64];
        let mut recorded_len = 0usize;
        assert_eq!(
            store.perform_version_check(&mut buf, None, |neg| {
                recorded[..neg.len()].copy_from_slice(neg);
                recorded_len = neg.len();
                true
            }),
            0
        );
        assert_eq!(&recorded[..recorded_len], b"620.73.04");
        // Global reported version unchanged for the next process.
        let mut out = [0u8; 64];
        let len = store.copy_version(&mut out);
        assert_eq!(&out[..len], b"580.196.07");
        // The negotiating file still reads its own negotiated version...
        let mut qbuf = make_version_ioctl(u32::from(b'2'), b"");
        assert_eq!(
            store.perform_version_check(&mut qbuf, Some(b"620.73.04"), |_| true),
            0
        );
        let qdec = RmApiVersion::decode(&qbuf).unwrap();
        assert_eq!(read_cstr(&qdec.version_string), b"620.73.04");
        // ...while an unnegotiated file reads the boot-time default.
        let mut qbuf = make_version_ioctl(u32::from(b'2'), b"");
        assert_eq!(store.perform_version_check(&mut qbuf, None, |_| true), 0);
        let qdec = RmApiVersion::decode(&qbuf).unwrap();
        assert_eq!(read_cstr(&qdec.version_string), b"580.196.07");
    }

    #[test]
    fn pre_gsp_auto_default_reports_580_until_boot_sync() {
        let read = |store: &VersionStore| {
            let mut out = [0u8; 64];
            let len = store.copy_version(&mut out);
            out[..len].to_vec()
        };
        let configured = |store: &VersionStore| {
            let mut out = [0u8; 64];
            let len = store.copy_configured(&mut out);
            out[..len].to_vec()
        };
        // auto, gsp_abi=620 default, nothing negotiated: switches, configured untouched.
        let store = VersionStore::new();
        store.set_auto_mode(true);
        store.set_configured(b"620.73.04");
        store.set_override(b"620.73.04");
        assert!(store.prefer_pre_gsp_auto_default());
        assert_eq!(read(&store), b"580.178.04");
        assert_eq!(configured(&store), b"620.73.04");
        assert!(!store.prefer_pre_gsp_auto_default());
        // auto, a client negotiated exactly the configured version: the negotiation
        // is per-file, so the global default still switches pre-GSP.
        {
            let store = VersionStore::new();
            store.set_auto_mode(true);
            store.set_configured(b"620.73.04");
            store.set_override(b"620.73.04");
            let mut buf = make_version_ioctl(0, b"620.73.04");
            assert_eq!(store.perform_version_check(&mut buf, None, |_| true), 0);
            assert!(store.prefer_pre_gsp_auto_default());
            assert_eq!(read(&store), b"580.178.04");
        }
        // auto, a client already negotiated something else: left alone.
        let store = VersionStore::new();
        store.set_auto_mode(true);
        store.set_configured(b"620.73.04");
        store.set_override(b"580.196.07");
        assert!(!store.prefer_pre_gsp_auto_default());
        assert_eq!(read(&store), b"580.196.07");
        // explicit driver_version=: never changed.
        let store = VersionStore::new();
        store.set_auto_mode(false);
        store.set_configured(b"620.73.04");
        store.set_override(b"620.73.04");
        assert!(!store.prefer_pre_gsp_auto_default());
        assert_eq!(read(&store), b"620.73.04");
    }

    /// The 620.85.02 userspace version negotiates in permissive and strict modes.
    #[test]
    fn latest_620_85_02_release_negotiates() {
        use nv_rs_abi::{RmApiVersion, Wire};
        assert!(
            is_valid_version_bytes(b"620.85.02"),
            "620.85.02 must be accepted"
        );
        for valid in [&b"620.85.02"[..], b"620.85", b"620.100.07"] {
            assert!(is_valid_version_bytes(valid), "expected valid: {:?}", valid);
        }
        let store = VersionStore::new();
        store.set_strict_check(false);
        store.set_auto_mode(true);
        store.set_override(b"620.85.02");
        for ver in [&b"620.85.02"[..], b"570.124.06"] {
            for cmd in [0u32, u32::from(b'1')] {
                let mut buf = make_version_ioctl(cmd, ver);
                let rc = store.perform_version_check(&mut buf, None, |_| true);
                assert_eq!(rc, 0);
                let dec = RmApiVersion::decode(&buf).unwrap();
                assert_eq!(dec.reply, 1);
                assert_eq!(read_cstr(&dec.version_string), ver);
                let mut v2 = [0u8; 1032];
                assert_eq!(
                    build_version_v2_with_version(&mut v2, &store, Some(ver)),
                    status::OK
                );
                assert_eq!(read_cstr(&v2[..256]), ver);
            }
        }
        // A driver pinned to 620.85.02 must refuse a strict client from another line and
        // accept the same release in strict mode.
        let strict = VersionStore::new();
        strict.set_strict_check(true);
        strict.set_auto_mode(false);
        strict.set_override(b"620.85.02");
        let mut mismatch = make_version_ioctl(0, b"620.73.04");
        assert_eq!(
            strict.perform_version_check(&mut mismatch, None, |_| true),
            -22
        );
        let mut exact = make_version_ioctl(0, b"620.85.02");
        assert_eq!(strict.perform_version_check(&mut exact, None, |_| true), 0);
    }

    #[test]
    fn permissive_auto_negotiation_and_strict_mode_behave_correctly() {
        use nv_rs_abi::{RmApiVersion, Wire};
        let store = VersionStore::new();
        store.set_strict_check(false);
        store.set_auto_mode(true);
        store.set_override(b"620.73.04");

        for ver in [
            &b"620.73.04"[..],
            b"580.178.04",
            b"570.124.06",
            b"550.54.14",
        ] {
            for cmd in [0u32, u32::from(b'1')] {
                let mut buf = make_version_ioctl(cmd, ver);
                let mut recorded = [0u8; 64];
                let mut recorded_len = 0usize;
                let rc = store.perform_version_check(&mut buf, None, |neg| {
                    recorded[..neg.len()].copy_from_slice(neg);
                    recorded_len = neg.len();
                    true
                });
                assert_eq!(rc, 0);
                let dec = RmApiVersion::decode(&buf).unwrap();
                assert_eq!(dec.reply, 1);
                assert_eq!(read_cstr(&dec.version_string), ver);
                assert_eq!(&recorded[..recorded_len], ver);

                let mut qbuf = make_version_ioctl(u32::from(b'2'), b"");
                assert_eq!(
                    store.perform_version_check(&mut qbuf, Some(ver), |_| true),
                    0
                );
                let qdec = RmApiVersion::decode(&qbuf).unwrap();
                assert_eq!(qdec.reply, 1);
                assert_eq!(read_cstr(&qdec.version_string), ver);

                let mut v2 = [0u8; 1032];
                assert_eq!(
                    build_version_v2_with_version(&mut v2, &store, Some(ver)),
                    status::OK
                );
                assert_eq!(read_cstr(&v2[..256]), ver);
            }
        }

        for bad in [&b""[..], b"XXXX", b"bad\x01"] {
            let mut buf = make_version_ioctl(0, bad);
            let rc = store.perform_version_check(&mut buf, None, |_| {
                panic!("invalid version must not negotiate");
            });
            assert_eq!(rc, -22);
            let dec = RmApiVersion::decode(&buf).unwrap();
            assert_eq!(dec.reply, 1);
            assert_eq!(read_cstr(&dec.version_string), b"620.73.04");
        }

        let strict_store = VersionStore::new();
        strict_store.set_strict_check(true);
        strict_store.set_auto_mode(false);
        strict_store.set_override(b"580.178.04");

        let mut mismatch = make_version_ioctl(0, b"620.73.04");
        assert_eq!(
            strict_store.perform_version_check(&mut mismatch, None, |_| true),
            -22
        );
        let dec = RmApiVersion::decode(&mismatch).unwrap();
        assert_eq!(dec.reply, 1);
        assert_eq!(read_cstr(&dec.version_string), b"580.178.04");

        let mut exact_ok = make_version_ioctl(0, b"580.178.04");
        assert_eq!(
            strict_store.perform_version_check(&mut exact_ok, None, |_| true),
            0
        );
        // Stock `NV_RM_API_VERSION_CMD_RELAXED` ('1') compares only up to the first '.',
        // so strict mode accepts a matching major version with a different minor/patch,
        // and rejects a mismatched major version.
        let mut relaxed_ok = make_version_ioctl(u32::from(b'1'), b"580.999.99");
        assert_eq!(
            strict_store.perform_version_check(&mut relaxed_ok, None, |_| true),
            0
        );
        let mut relaxed_bad = make_version_ioctl(u32::from(b'1'), b"570.178.04");
        assert_eq!(
            strict_store.perform_version_check(&mut relaxed_bad, None, |_| true),
            -22
        );
        let rdec = RmApiVersion::decode(&relaxed_bad).unwrap();
        assert_eq!(rdec.reply, 1);
        assert_eq!(read_cstr(&rdec.version_string), b"580.178.04");

        // Verify `UserWrite::is_driver_version` marks slot 0 explicitly without relying on
        // constant pointer identity.
        let mut writes = UserWrites::default();
        let mut bver = [0u8; 40];
        put(&mut bver, 0, 0x50);
        for index in 0..3 {
            bver[8 + 8 * index..16 + 8 * index]
                .copy_from_slice(&(0x1000u64 * (index as u64 + 1)).to_le_bytes());
        }
        assert_eq!(
            build_version_with_version(&mut bver, &mut writes, &store, Some(b"620.73.04")),
            status::OK
        );
        assert!(writes.writes[0].is_driver_version);
        assert!(!writes.writes[1].is_driver_version);
        assert!(!writes.writes[2].is_driver_version);
        assert_eq!(read_cstr(writes.text(0)), b"620.73.04");
    }

    #[test]
    fn version_store_seqlock_snapshot_and_empty_fallback() {
        extern crate std;
        let store = VersionStore::new();
        let mut buf = [0u8; 64];
        let len = store.copy_version(&mut buf);
        assert_eq!(&buf[..len], DRIVER_VERSION);

        store.set_override(b"620.73.04");
        let len = store.copy_version(&mut buf);
        assert_eq!(&buf[..len], b"620.73.04");

        // Clearing the override restores the stock fallback.
        store.set_override(b"");
        let len = store.copy_version(&mut buf);
        assert_eq!(&buf[..len], DRIVER_VERSION);

        std::thread::scope(|s| {
            s.spawn(|| {
                for i in 0..2000 {
                    let v = match i % 3 {
                        0 => &b"580.178.04"[..],
                        1 => b"620.73.04",
                        _ => b"",
                    };
                    store.set_override(v);
                }
            });
            for _ in 0..2 {
                s.spawn(|| {
                    let mut out = [0u8; 64];
                    for _ in 0..4000 {
                        let n = store.copy_version(&mut out);
                        assert_eq!(out[n], 0);
                        let got = &out[..n];
                        assert!(
                            got == b"580.178.04" || got == b"620.73.04",
                            "torn version observed: {:?}",
                            got
                        );
                    }
                });
            }
        });
    }

    /// `cliresCtrlCmdSystemGetRmInstanceId_IMPL` (620.85.02 `client_resource.c:1444`): the 8-byte load-time id,
    /// `sec * 1000000 + uSec` (`system.c:204`).
    #[test]
    fn rm_instance_id_is_the_load_time_in_microseconds() {
        struct Loaded;
        impl SystemView for Loaded {
            fn probed(&self, _: usize) -> Option<ProbedGpu> {
                None
            }
            fn attached(&self, _: usize) -> Option<AttachedGpu> {
                None
            }
            fn imex_channel_count(&self) -> u32 {
                0
            }
            fn rm_instance_id(&self) -> u64 {
                rm_instance_id_at(0xffff_ffff, 999_999)
            }
        }
        assert_eq!(rm_instance_id_at(7, 8), 7_000_008);
        let mut p = [0xa5u8; 8];
        assert_eq!(rm_instance_id(&Loaded, &mut p), status::OK);
        assert_eq!(u64::from_le_bytes(p), 0xffff_ffff * 1_000_000 + 999_999);
        assert_eq!(
            rm_instance_id(&Loaded, &mut [0u8; 7]),
            status::INVALID_PARAM_STRUCT
        );
    }

    /// `cliresCtrlCmdNvdGetTimestamp_IMPL` (620.85.02 `client_resource.c:4121-4165`): DEFAULT and OSTIME read the OS
    /// time, TSC and PLATFORM_API their own clocks; any other id is INVALID_ARGUMENT before a clock is read, and the
    /// buffer is left as it was.
    #[test]
    fn nvd_timestamp_maps_the_clock_ids_like_stock() {
        for (id, clock) in [(0u8, 1u8), (1, 1), (2, 2), (3, 3)] {
            let mut p = [0xa5u8; 16];
            p[8] = id;
            let mut asked = (0, 0u8);
            let st = nvd_timestamp(&mut p, |c| {
                asked = (asked.0 + 1, c);
                Some(0x1122_3344_5566_7700 | u64::from(c))
            });
            assert_eq!(st, status::OK, "id {id}");
            assert_eq!(asked, (1, clock), "id {id}");
            assert_eq!(
                u64::from_le_bytes(p[..8].try_into().unwrap()),
                0x1122_3344_5566_7700 | u64::from(clock)
            );
            assert_eq!(p[8..], [id, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5]);
        }
        for id in [4u8, 0x7f, 0xa5, 0xff] {
            let mut p = [0xa5u8; 16];
            p[8] = id;
            let st = nvd_timestamp(&mut p, |_| panic!("no clock is read for id {id:#x}"));
            assert_eq!(st, status::INVALID_ARGUMENT);
            assert_eq!(p[..8], [0xa5; 8]);
        }
        let mut p = [0xa5u8; 16];
        p[8] = 2;
        assert_eq!(nvd_timestamp(&mut p, |_| None), status::NOT_SUPPORTED);
        assert_eq!(p[..8], [0xa5; 8]);
        assert_eq!(
            nvd_timestamp(&mut [0u8; 15], |_| Some(1)),
            status::INVALID_PARAM_STRUCT
        );
    }

    #[test]
    fn configured_version_is_isolated_from_negotiated_overrides() {
        let store = VersionStore::new();
        let mut buf = [0u8; 64];
        let n = store.copy_configured(&mut buf);
        assert_eq!(&buf[..n], DRIVER_VERSION);

        // Auto mode configured with 620.73.04; userspace 0xd2 negotiates 580.196.07.
        store.set_strict_check(false);
        store.set_auto_mode(true);
        store.set_configured(b"620.73.04");
        store.set_override(b"620.73.04");

        let mut req = make_version_ioctl(0, b"580.196.07");
        assert_eq!(store.perform_version_check(&mut req, None, |_| true), 0);
        // #1581: the negotiation is per-file; the global reported version
        // stays the preset override for later, unnegotiated processes.
        let n = store.copy_version(&mut buf);
        assert_eq!(&buf[..n], b"620.73.04");
        let n = store.copy_configured(&mut buf);
        assert_eq!(&buf[..n], b"620.73.04");

        // Direct set_override also leaves configured untouched.
        store.set_override(b"570.124.06");
        let n = store.copy_version(&mut buf);
        assert_eq!(&buf[..n], b"570.124.06");
        let n = store.copy_configured(&mut buf);
        assert_eq!(&buf[..n], b"620.73.04");

        // Explicit configured version (e.g. driver_version=580.196.07) is preserved.
        store.set_configured(b"580.196.07");
        let n = store.copy_configured(&mut buf);
        assert_eq!(&buf[..n], b"580.196.07");
    }

    #[test]
    fn mismatch_reply_sanitizes_control_bytes_past_active_version() {
        use nv_rs_abi::{RmApiVersion, Wire};
        for strict in [false, true] {
            let store = VersionStore::new();
            store.set_strict_check(strict);
            store.set_auto_mode(false);
            store.set_override(b"580.178.04");
            let mut input = [0u8; 64];
            input[..23].copy_from_slice(b"bad_version_01234567\x01ab");
            let mut buf = [0u8; 72];
            RmApiVersion {
                cmd: 0,
                reply: 0,
                version_string: input,
            }
            .encode(&mut buf)
            .unwrap();
            assert_eq!(store.perform_version_check(&mut buf, None, |_| true), -22);
            let dec = RmApiVersion::decode(&buf).unwrap();
            assert_eq!(read_cstr(&dec.version_string), b"580.178.04");
            // Control byte 0x01 at index 20 (past active_ver NUL at 10) must be sanitized to '?'.
            assert_eq!(dec.version_string[20], b'?');
        }
    }

    /// `cliresCtrlCmdVgpuGetVgpuVersion_IMPL` (620.85.02 `client_resource.c:5509-5528`, 580.178.04
    /// `client_resource.c:4918-4937`): the host range of the release and the user range, which is the host range until
    /// SET_VGPU_VERSION. The caller's 0xa5 input is overwritten. The release is the one the caller is served: the
    /// negotiated version, else the driver's; one whose range was not read stays NOT_SUPPORTED (SD-244).
    #[test]
    fn vgpu_version_is_the_served_release_host_range() {
        let words = |p: &[u8; 16]| [get(p, 0), get(p, 4), get(p, 8), get(p, 12)];
        let store = VersionStore::new();
        store.set_strict_check(false);
        let r580 = [0x0012_0001, 0x001a_0001, 0x0012_0001, 0x001a_0001];
        let r620 = [0x001a_0001, 0x001f_0001, 0x001a_0001, 0x001f_0001];
        let cases: [(&[u8], Option<&[u8]>, Option<[u32; 4]>); 6] = [
            (b"580.178.04", None, Some(r580)),
            (b"620.85.02", None, Some(r620)),
            (b"580.178.04", Some(b"620.85.02\0\xa5"), Some(r620)),
            (b"620.85.02", Some(b"580.178.04"), Some(r580)),
            (b"620.73.04", None, None),
            (b"580.178.04", Some(b"615.71.09"), None),
        ];
        for (configured, negotiated, want) in cases {
            store.set_override(configured);
            let mut p = [0xa5u8; 16];
            let st = vgpu_version(&mut p, &store, negotiated);
            match want {
                Some(want) => {
                    assert_eq!(st, status::OK, "{negotiated:?}");
                    assert_eq!(words(&p), want, "{negotiated:?}");
                }
                None => {
                    assert_eq!(st, status::NOT_SUPPORTED, "{negotiated:?}");
                    assert_eq!(p, [0xa5; 16]);
                }
            }
        }
        // The prefix of a known release is not that release.
        store.set_override(b"620.85.0");
        assert_eq!(
            vgpu_version(&mut [0u8; 16], &store, None),
            status::NOT_SUPPORTED
        );
        store.set_override(DRIVER_VERSION);
        assert_eq!(
            vgpu_version(&mut [0u8; 15], &store, None),
            status::INVALID_PARAM_STRUCT
        );
    }

    #[test]
    fn permissive_accepts_exact_echo_of_custom_configured_version() {
        use nv_rs_abi::{RmApiVersion, Wire};
        let store = VersionStore::new();
        store.set_strict_check(false);
        store.set_auto_mode(false);
        store.set_configured(b"580.178.04-custom");
        store.set_override(b"580.178.04-custom");

        // Exact echo of the non-grammar configured version succeeds without recording.
        let mut req = make_version_ioctl(0, b"580.178.04-custom");
        let mut recorded = false;
        assert_eq!(
            store.perform_version_check(&mut req, None, |_| {
                recorded = true;
                true
            }),
            0
        );
        assert!(!recorded);
        let dec = RmApiVersion::decode(&req).unwrap();
        assert_eq!(dec.reply, 1);
        assert_eq!(read_cstr(&dec.version_string), b"580.178.04-custom");

        // Exact echo of the configured custom version still succeeds even after the
        // file has already negotiated a numeric version, leaving the per-file record intact.
        let mut req_after_neg = make_version_ioctl(0, b"580.178.04-custom");
        let mut recorded_after_neg = false;
        assert_eq!(
            store.perform_version_check(&mut req_after_neg, Some(b"580.999.99"), |_| {
                recorded_after_neg = true;
                true
            }),
            0
        );
        assert!(!recorded_after_neg);
        let dec_after = RmApiVersion::decode(&req_after_neg).unwrap();
        assert_eq!(dec_after.reply, 1);
        assert_eq!(read_cstr(&dec_after.version_string), b"580.178.04-custom");

        // Malformed non-matching string still returns -EINVAL.
        let mut bad = make_version_ioctl(0, b"580.178.04-other");
        assert_eq!(
            store.perform_version_check(&mut bad, Some(b"580.999.99"), |_| true),
            -22
        );
    }

    #[test]
    fn auto_default_tracks_ga10x_gsp_and_sync_booted_release() {
        use crate::gpu::gsp_rpc::GspAbiVersion;

        assert_eq!(
            default_auto_driver_version(true, GspAbiVersion::R620),
            b"580.178.04"
        );
        assert_eq!(
            default_auto_driver_version(false, GspAbiVersion::R620),
            b"620.85.02"
        );
        assert_eq!(
            default_auto_driver_version(false, GspAbiVersion::R580),
            b"580.178.04"
        );

        let store = VersionStore::new();
        store.set_auto_mode(true);
        store.set_configured(b"580.178.04");
        store.set_override(b"580.178.04");
        store.sync_auto_booted(b"580.196.07");
        let mut buf = [0u8; 64];
        let n = store.copy_version(&mut buf);
        assert_eq!(&buf[..n], b"580.196.07");
        let cn = store.copy_configured(&mut buf);
        assert_eq!(&buf[..cn], b"580.178.04");

        // A client's negotiation is per-file (#1581) and does not freeze the boot
        // sync: syncing the booted release still updates the reported default,
        // and the configured firmware preference is untouched either way.
        let mut req = make_version_ioctl(0, b"580.180.01");
        assert_eq!(store.perform_version_check(&mut req, None, |_| true), 0);
        store.sync_auto_booted(b"580.178.04");
        let n2 = store.copy_version(&mut buf);
        assert_eq!(&buf[..n2], b"580.178.04");
        let cn2 = store.copy_configured(&mut buf);
        assert_eq!(&buf[..cn2], b"580.178.04");
    }
    #[test]
    fn driver_version_major_supported_rejects_unknown_majors() {
        for ok in [
            &b""[..],
            b"auto",
            b"580",
            b"580.178.04",
            b"580.196.07",
            b"615",
            b"615.71.09",
            b"620",
            b"620.73.04",
            b"621",
            b"621.73.03",
        ] {
            assert!(super::driver_version_major_supported(ok), "{ok:?}");
        }
        for bad in [
            &b"595.99.02"[..],
            b"590.0",
            b"570.178.04",
            b"619.0",
            b"580x",
            b"1620.1",
        ] {
            assert!(!super::driver_version_major_supported(bad), "{bad:?}");
        }
        // A caller hint also accepts 610 (R610 layouts via r620_translate), not other majors.
        for ok in [&b"610"[..], b"610.43.03"] {
            assert!(super::caller_hint_major_supported(ok), "{ok:?}");
        }
        for bad in [&b"595.44.02"[..], b"570.124.06", b"619.0", b"610x"] {
            assert!(!super::caller_hint_major_supported(bad), "{bad:?}");
        }
    }

    const fn attached_gpu(gpu_id: u32, gpu_instance: u32) -> AttachedGpu {
        AttachedGpu {
            gpu_id,
            gpu_instance,
            device_instance: gpu_instance,
            subdevice_instance: 0,
            board_id: 0,
            numa_id: INVALID_ID,
            sli_status: 0,
            flags: IdFlags {
                ats: false,
                in_use: false,
                sli_linked: false,
                mobile: false,
                primary: false,
                bit4: false,
                soc: false,
                zero_fb: false,
                soc_display: false,
                soc_display_igpu: false,
            },
        }
    }
    const fn probed_gpu(gpu_id: u32) -> ProbedGpu {
        ProbedGpu {
            gpu_id,
            extra: 0,
            excluded: false,
        }
    }
    /// Two attached GPUs on bus 0xb3 (slots 0 and 0x10) and one on bus 0x1a; 0x6500 is probed only.
    const THREE: Table = Table {
        probed: &[
            probed_gpu(0xb300),
            probed_gpu(0x1a00),
            probed_gpu(0xb310),
            probed_gpu(0x6500),
        ],
        attached: &[
            attached_gpu(0xb300, 0),
            attached_gpu(0xb310, 1),
            attached_gpu(0x1a00, 2),
        ],
        imex: 0,
    };

    /// `classGetSystemClasses` (620.85.02 `client_resource.c:1204`): the 580.178.04 table's 17 client-parented
    /// classes, sorted, behind a zeroed reply.
    #[test]
    fn system_classlist_lists_the_client_children_sorted() {
        let mut block = [0xa5u8; 132];
        assert_eq!(system_classlist(abi::Abi::R580, &mut block), status::OK);
        let expected = [
            0x0f, 0x20, 0x60, 0x80, 0xe0, 0xf1, 0xf9, 0xfb, 0xfd, 0x30f1, 0x503b, 0x900e, 0x90cd,
            0x90ce, 0xc639, 0xc640, 0xcb33,
        ];
        assert_eq!(get(&block, 0), expected.len() as u32);
        for (index, class) in expected.iter().enumerate() {
            assert_eq!(get(&block, 4 + 4 * index), *class, "entry {index}");
        }
        assert!(block[4 + 4 * expected.len()..]
            .iter()
            .all(|byte| *byte == 0));
        let mut short = [0xa5u8; 131];
        assert_eq!(
            system_classlist(abi::Abi::R580, &mut short),
            status::INVALID_PARAM_STRUCT
        );
    }

    /// `cliresCtrlCmdSystemGetGpusPowerStatus_IMPL` (620.85.02 `client_resource.c:5067`): one CONNECTED entry per
    /// attached GPU bus, in attach order, each bus once.
    #[test]
    fn gpus_power_status_lists_each_attached_bus_once() {
        let mut block = [0xa5u8; 65];
        assert_eq!(gpus_power_status(&THREE, &mut block), status::OK);
        assert_eq!(block[0], 2);
        assert_eq!(&block[1..3], &[0xb3, 0x1a]);
        assert!(block[3..].iter().all(|byte| *byte == 0));
        let mut none = [0xa5u8; 65];
        assert_eq!(gpus_power_status(&ONE, &mut none), status::OK);
        assert!(none.iter().all(|byte| *byte == 0));
    }

    /// `gpumgrGetGpuInitStatus` (620.85.02 `gpu_mgr.c:2765`): attached GPUs initialized with OK, probed ones
    /// without an attempt and the id of a free slot are INVALID_STATE, other ids INVALID_ARGUMENT, and only an
    /// answer writes `status`.
    #[test]
    fn gpu_init_status_follows_the_probed_slots() {
        for (gpu_id, expected, written) in [
            (0xb310u32, status::OK, Some(0u32)),
            (0x6500, status::INVALID_STATE, None),
            (INVALID_ID, status::INVALID_STATE, None),
            (0xa5a5_a5a5, status::INVALID_ARGUMENT, None),
        ] {
            let mut block = [0xa5u8; 8];
            put(&mut block, 0, gpu_id);
            assert_eq!(gpu_init_status(&THREE, &mut block), expected, "{gpu_id:#x}");
            assert_eq!(
                get(&block, 4),
                written.unwrap_or(0xa5a5_a5a5),
                "{gpu_id:#x}"
            );
        }
    }

    /// `cliresCtrlCmdSyncGpuBoostInfo_IMPL` (620.85.02 `client_resource.c:5391`): the boost manager always exists.
    #[test]
    fn sync_gpu_boost_info_is_enabled() {
        let mut block = [0xa5u8; 1];
        assert_eq!(sync_gpu_boost_info(&mut block), status::OK);
        assert_eq!(block, [1]);
        assert_eq!(sync_gpu_boost_info(&mut []), status::INVALID_PARAM_STRUCT);
    }
}
