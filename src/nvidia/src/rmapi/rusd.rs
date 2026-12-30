//! RM User Shared Data (RUSD, class `0xde` `RM_USER_SHARED_DATA`) of a GPU run by GSP-RM 615.71.09, as the stock
//! kernel-side RM keeps it (`src/kernel/gpu/gpu_user_shared_data.c` of the 615.71.09 open kernel modules).
//!
//! One read-only system-memory buffer per GPU (`gpuCreateRusdMemory_IMPL`, from `memmgrStateInitLocked`):
//! `sizeof(NV00DE_SHARED_DATA)` bytes, cached, zeroed, handed to GSP-RM with
//! `NV2080_CTRL_CMD_INTERNAL_INIT_USER_SHARED_DATA` (`0x2080_0afe`, `{ bInit = TRUE, physAddr }`), followed by
//! `NV2080_CTRL_CMD_INTERNAL_USER_SHARED_DATA_SET_DATA_POLL` (`0x2080_0aff`) with an empty mask and the default
//! interval (`_gpushareddataInitPollingFrequency`). GSP-RM then writes the polled data (clocks, utilisation,
//! power, thermal, ECC, PCIe) into it. Every `0xde` object maps that one buffer (`memConstructCommon` on the
//! GPU's memdesc); the union of the objects' poll masks and the minimum of their intervals is what GSP-RM is told
//! to poll (`_handlePollMaskHelper`). `gpuDestroyRusdMemory_IMPL` sends `0x2080_0afe` with `bInit = FALSE` before
//! GSP-RM unloads.
//!
//! The table below is that state; the SET_DATA_POLL RPC itself is the caller's (`send`). Not modelled: the
//! permanent poll mask of `NV2080_CTRL_CMD_GPU_RUSD_SET_FEATURES` (`0x2080_01eb`, kept in the GPU database and
//! applied while user channels exist; nvdriver's own kernel-side request, [`Buffer::kernel_mask`], joins the union
//! where stock joins that mask), and the registry overrides (`RmDebugRusdPolling`, `RMRusdPollingInterval`).
//!
//! Two sections are not GSP-RM's: the stock CPU-RM writes `bar1MemoryInfo` (`kbusUpdateRusdStatistics_IMPL`, after
//! every BAR1 map and unmap and at the end of `kbusStatePostLoad_GM107`) and `pmaMemoryInfo`
//! (`_memmgrInitRUSDHeapSize` at `memmgrStatePostLoad`, then `_memmgrPmaStatsUpdateCb` on every PMA allocation and
//! free) itself, with the non-polled sequence protocol of `gpushareddataWriteStart/Finish`. The kernel side writes
//! them here with [`write_bar1_memory_info`] and [`write_pma_memory_info`].
//!
//! 580.178.04 has the same object with a different `NV00DE_SHARED_DATA` layout (2608 bytes) and a simpler poll
//! protocol (mask only; `pollFrequencyMs` left 0 after init, `gpu_user_shared_data.c` of 580.178.04). nvdriver's 580
//! mode serves 620 userspace through `r620_translate`, whose NVML reads the 3184-byte 620.73.04 layout. There a GPU's
//! buffer is a [`Buffer::shadow`] one, two pages: GSP-RM 580 writes its layout at byte [`SHADOW_GSP_OFFSET`], and
//! the `0xde` objects of R620 userspace map offset 0, which [`refresh_shadow`] fills from it in the 620 layout. 580
//! userspace keeps nvdriver's earlier path (no RUSD data).

use crate::rmapi::memory::OsToken;
use crate::rmapi::slab::{DefaultAlloc, RmAlloc, Slab};
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

/// `RM_USER_SHARED_DATA`.
pub const CLASS: u32 = 0xde;
/// `NV00DE_CTRL_CMD_REQUEST_DATA_POLL` (`{ NvU64 polledDataMask }`).
pub const CMD_REQUEST_DATA_POLL: u32 = 0x00de_0001;
/// `NV00DE_CTRL_CMD_REQUEST_POLL_INTERVAL` (`{ NvU32 pollingIntervalMs }`).
pub const CMD_REQUEST_POLL_INTERVAL: u32 = 0x00de_0002;
fn profile() -> &'static crate::profile::Rusd {
    &crate::profile::current().rusd
}
/// `NV2080_CTRL_CMD_INTERNAL_INIT_USER_SHARED_DATA` of the active driver profile (615.71.09: 0x2080_0afe).
pub fn cmd_init_user_shared_data() -> u32 {
    profile().cmd_init
}
/// `NV2080_CTRL_CMD_INTERNAL_USER_SHARED_DATA_SET_DATA_POLL` (615.71.09: 0x2080_0aff).
pub fn cmd_set_data_poll() -> u32 {
    profile().cmd_set_data_poll
}
/// `NV2080_CTRL_CMD_RUSD_GET_SUPPORTED_FEATURES` (615.71.09: 0x2080_01ea; 580 has it at `0x2080_81ea`).
pub fn cmd_get_supported_features() -> u32 {
    profile().cmd_get_supported_features
}
/// `RUSD_FEATURE_NON_POLLING | RUSD_FEATURE_POLLING`: what `subdeviceCtrlCmdRusdGetSupportedFeatures_IMPL` answers
/// for a bare-metal GSP client without confidential computing.
pub const FEATURES_GSP_CLIENT: u32 = 0x1 | 0x2;

/// `sizeof(NV00DE_SHARED_DATA)` of the active driver profile (`cl00de.h`; 3184 in 615.71.09): the length of every
/// `0xde` memory object.
pub fn shared_data_bytes() -> u64 {
    u64::from(profile().shared_data_bytes)
}
/// The pages behind it.
pub fn shared_data_pages() -> u64 {
    shared_data_bytes().div_ceil(0x1000)
}

/// `sizeof(NV00DE_SHARED_DATA)` in 580.178.04 (and 580.196.07) and in 620.73.04 (`cl00de.h`, `[A]`).
pub const SHARED_DATA_BYTES_580: usize = 2608;
pub const SHARED_DATA_BYTES_620: usize = 3184;
/// A shadow buffer: offset 0 is the 620-layout copy the `0xde` objects map, offset 0x1000 the 580 buffer GSP-RM
/// writes. The offset is in bytes, not native pages: on a 64 KiB-page kernel both sit in the first page.
pub const SHADOW_PAGES: u64 = 2;
pub const SHADOW_GSP_OFFSET: usize = 0x1000;

/// The DMA address GSP-RM 580 is given for a shadow buffer whose first byte is at DMA address `base` (the buffer is
/// one DMA-contiguous range): the byte [`refresh_shadow`] reads from, whatever the kernel's page size.
pub fn shadow_gsp_dma(base: u64) -> u64 {
    base + SHADOW_GSP_OFFSET as u64
}

/// The pages and the `0xde` object length of a buffer.
pub fn buffer_pages(shadow: bool) -> u64 {
    if shadow {
        SHADOW_PAGES
    } else {
        shared_data_pages()
    }
}
pub fn object_bytes(shadow: bool) -> u64 {
    if shadow {
        SHARED_DATA_BYTES_620 as u64
    } else {
        shared_data_bytes()
    }
}

/// `RUSD_TIMESTAMP_INVALID`, `RUSD_TIMESTAMP_WRITE_IN_PROGRESS` and `RUSD_SEQ_START` (`cl00de.h`, both releases).
pub const TIMESTAMP_INVALID: u64 = 0;
pub const TIMESTAMP_WRITE_IN_PROGRESS: u64 = u64::MAX;
pub const SEQ_START: u64 = 0xff00_0000_0000_0000;

/// `RUSD_SEQ_DATA_VALID` (580.178.04) / `RusdIsSeqValid` (620.73.04): a timestamp below `RUSD_SEQ_START` other than
/// 0, or an even sequence number at or above it (odd: a write is in progress).
pub fn seq_valid(seq: u64) -> bool {
    if seq >= SEQ_START {
        seq & 1 == 0
    } else {
        seq != TIMESTAMP_INVALID
    }
}

/// The blocks of `NV00DE_SHARED_DATA` whose type is the same in 580.178.04 and 620.73.04: `(580 offset, 620 offset,
/// bytes)`, each starting with its `lastModifiedTimestamp`. Offsets and sizes are `offsetof`/`sizeof` of the two
/// releases' `cl00de.h` (`[A]`; `RUSD_ECC_INFO`'s `ctrl2080ecc.h` structures are unchanged between them). Not here:
/// `clkPublicDomainInfos`, whose type changed and which [`refresh_shadow`] widens instead
/// ([`CLK_PUBLIC_DOMAIN_INFOS_580`]), and the 620-only `memBankRemap` and `procUtil`, which keep timestamp 0 so
/// readers use the controls. Not copied either: `bar1MemoryInfo` and
/// `pmaMemoryInfo` (same offsets in both), which are the kernel side's ([`write_bar1_memory_info`]) and which
/// GSP-RM never writes; a copy of GSP-RM's unwritten block would never be published, but it is not the shadow's
/// source.
pub const SHADOW_BLOCKS: [(usize, usize, usize); 18] = [
    (40, 40, 16),      // shadowErrCont
    (56, 56, 16),      // grInfo
    (96, 112, 1880),   // clkThrottleInfo (620 adds reason bits 9 and 10 only)
    (1976, 1992, 48),  // perfDevUtil
    (2024, 2040, 240), // memEcc
    (2264, 2280, 16),  // perfCurrentPstate
    (2280, 2296, 16),  // powerLimitGpu
    (2296, 2312, 16),  // temperatures[GPU]
    (2312, 2328, 16),  // temperatures[MEMORY]
    (2328, 2344, 16),  // temperatures[BOARD]
    (2344, 2360, 16),  // temperatures[POWER_SUPPLY]
    (2360, 2376, 16),  // temperatures[HBM]
    (2376, 2392, 48),  // memRowRemap
    (2424, 2472, 24),  // avgPowerUsage
    (2448, 2496, 24),  // instPowerUsage
    (2472, 2520, 16),  // powerPolicyStatus
    (2488, 2536, 48),  // pciBusData
    (2536, 2584, 72),  // fanCoolerStatus
];

/// 8-byte loads and stores into a RUSD buffer: a shadow buffer (`SHADOW_PAGES` pages, the GSP-RM page included)
/// for [`refresh_shadow`], or the buffer userspace maps for [`write_bar1_memory_info`]. The kernel's
/// implementation uses volatile accesses: GSP-RM writes the source and userspace reads the buffer concurrently.
pub trait ShadowIo {
    fn load(&self, offset: usize) -> u64;
    fn store(&mut self, offset: usize, value: u64);
}

/// How often a block is copied again when GSP-RM rewrote it during the copy.
const SHADOW_COPY_ATTEMPTS: u32 = 3;

/// `offsetof(NV00DE_SHARED_DATA, clkPublicDomainInfos)` in 580.178.04 and in 620.73.04 / 620.85.02 (`cl00de.h`,
/// `[A]`), and its size: 580's `RUSD_CLK_PUBLIC_DOMAIN_INFO` is `{ targetClkMHz }`, 620's `{ targetClkMHz,
/// actualClkKHz }`, four of each (`RUSD_CLK_PUBLIC_DOMAIN_GRAPHICS`, `_MEMORY`, `_VIDEO`, `_SM`, the same order in
/// both) after the timestamp.
pub const CLK_PUBLIC_DOMAIN_INFOS_580: usize = 72;
pub const CLK_PUBLIC_DOMAIN_INFOS_620: usize = 72;
pub const CLK_PUBLIC_DOMAIN_INFOS_BYTES_580: usize = 24;
pub const CLK_PUBLIC_DOMAIN_INFOS_BYTES_620: usize = 40;
/// `RUSD_CLK_PUBLIC_DOMAIN_MAX_TYPE`.
pub const CLK_PUBLIC_DOMAINS: usize = 4;
/// The `actualClkKHz` that makes a 620 reader leave the section for its control: `libnvidia-ml.so.620.85.02`'s
/// RUSD clock read (`0xf8130`; the compare at `0xf8210`) answers an error for `0xffffffff`, and its caller
/// (`0x128130`, the branch at `0x128370`) then asks `CLK_GET_INFO_V2` (`0x11efe0`).
pub const CLK_ACTUAL_UNAVAILABLE: u32 = u32::MAX;

/// The 620 `RUSD_CLK_PUBLIC_DOMAIN_INFO` word (`targetClkMHz` low, `actualClkKHz` high) for a 580 `targetClkMHz`.
///
/// GSP-RM 580 publishes only the target, which is what `libnvidia-ml.so.580.178.04` reports as a domain's current
/// clock (its RUSD clock read at `0xe7b30` returns `targetClkMHz` itself); 620 userspace reports `actualClkKHz / 1000`
/// (`libnvidia-ml.so.620.85.02` `0xf8210`-`0xf8224`). The target in kHz is the actual clock here (stock divergence
/// SD-286). A target of 0 or `0xffffffff` is no clock: the actual is [`CLK_ACTUAL_UNAVAILABLE`], so the reader asks the
/// control as it did before the section was served.
pub fn clk_public_domain_620(target_mhz: u32) -> u64 {
    let actual_khz = match target_mhz {
        0 | u32::MAX => CLK_ACTUAL_UNAVAILABLE,
        mhz => mhz.checked_mul(1000).unwrap_or(CLK_ACTUAL_UNAVAILABLE),
    };
    u64::from(target_mhz) | (u64::from(actual_khz) << 32)
}

/// Copies every block GSP-RM 580 has published since the last call from the GSP page into the 620-layout shadow,
/// keeping RUSD's seqlock rules for the shadow's readers (`RusdReadData`): a block's timestamp reads
/// `RUSD_TIMESTAMP_WRITE_IN_PROGRESS` while it is rewritten and its source's timestamp once the copy is known
/// consistent (the source's timestamp did not change across the copy). A source that is unwritten, being written,
/// or unchanged since its last copy is left alone; a block whose source kept changing stays marked in progress for
/// the next call. Returns how many blocks were published. [`SHADOW_BLOCKS`] are copied word for word,
/// `clkPublicDomainInfos` is widened to the 620 type ([`clk_public_domain_620`]).
pub fn refresh_shadow(io: &mut impl ShadowIo) -> u32 {
    let mut published = u32::from(publish_block(
        io,
        SHADOW_GSP_OFFSET + CLK_PUBLIC_DOMAIN_INFOS_580,
        CLK_PUBLIC_DOMAIN_INFOS_620,
        |io, src, dst| {
            for i in 0..CLK_PUBLIC_DOMAINS {
                let pair = io.load(src + 8 + 8 * (i / 2));
                let target_mhz = (pair >> (32 * (i % 2))) as u32;
                io.store(dst + 8 + 8 * i, clk_public_domain_620(target_mhz));
            }
        },
    ));
    for &(src, dst, bytes) in SHADOW_BLOCKS.iter() {
        published += u32::from(publish_block(
            io,
            SHADOW_GSP_OFFSET + src,
            dst,
            |io, src, dst| {
                for i in (8..bytes).step_by(8) {
                    let v = io.load(src + i);
                    io.store(dst + i, v);
                }
            },
        ));
    }
    published
}

/// One block of [`refresh_shadow`]: when the source at `src` (its timestamp) holds a published value the shadow at
/// `dst` does not have yet, marks `dst` in progress, has `copy` write the data words after the timestamp, and
/// publishes the source's timestamp if it did not change across the copy, retrying up to [`SHADOW_COPY_ATTEMPTS`]
/// times. Returns whether it published.
fn publish_block<I: ShadowIo>(
    io: &mut I,
    src: usize,
    dst: usize,
    copy: impl Fn(&mut I, usize, usize),
) -> bool {
    use core::sync::atomic::{fence, Ordering};
    for _ in 0..SHADOW_COPY_ATTEMPTS {
        let seq = io.load(src);
        fence(Ordering::Acquire);
        if !seq_valid(seq) || seq == io.load(dst) {
            return false;
        }
        io.store(dst, TIMESTAMP_WRITE_IN_PROGRESS);
        fence(Ordering::Release);
        copy(io, src, dst);
        fence(Ordering::Acquire);
        if io.load(src) == seq {
            fence(Ordering::Release);
            io.store(dst, seq);
            return true;
        }
    }
    false
}

/// `offsetof(NV00DE_SHARED_DATA, bar1MemoryInfo)` and `offsetof(NV00DE_SHARED_DATA, pmaMemoryInfo)`: the first two
/// sections in 580.178.04, 615.71.09 and 620.73.04 alike (`cl00de.h`), so a shadow buffer's 620 copy and a
/// GSP-RM 615 buffer hold them at the same bytes.
pub const BAR1_MEMORY_INFO: usize = 0;
pub const PMA_MEMORY_INFO: usize = 16;

/// `RUSD_BAR1_MEMORY_INFO`'s data (`bar1Size` and `bar1AvailSize`, KiB, at +8 and +12).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bar1MemoryInfo {
    pub size_kib: u32,
    pub avail_kib: u32,
}

/// `RUSD_PMA_MEMORY_INFO`'s data (`totalPmaMemory` and `freePmaMemory`, bytes, at +8 and +16).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PmaMemoryInfo {
    pub total: u64,
    pub free: u64,
}

/// `kbusUpdateRusdStatistics_IMPL`'s write of `bar1MemoryInfo` ([`write_section`]).
pub fn write_bar1_memory_info(io: &mut impl ShadowIo, info: Bar1MemoryInfo) -> bool {
    let words = [u64::from(info.size_kib) | (u64::from(info.avail_kib) << 32)];
    write_section(io, BAR1_MEMORY_INFO, &words)
}

/// `_memmgrInitRUSDHeapSize`'s and `_memmgrPmaStatsUpdateCb`'s writes of `pmaMemoryInfo` ([`write_section`]).
pub fn write_pma_memory_info(io: &mut impl ShadowIo, info: PmaMemoryInfo) -> bool {
    write_section(io, PMA_MEMORY_INFO, &[info.total, info.free])
}

/// A non-polled section write as `gpushareddataWriteStart` / `gpushareddataWriteFinish` make it
/// (`_gpushareddataUpdateSeqOpen` / `_gpushareddataUpdateSeqClose`, `gpu_user_shared_data.c` of 580.178.04 and
/// 620.85.02): the section's `lastModifiedTimestamp` at `offset` becomes `RUSD_SEQ_START + 1` on the first write
/// (0 before) or the next, odd, sequence number, then the data words after it are stored, then the next, even,
/// number publishes them; a store fence follows each sequence step. The caller is the section's only writer (the
/// RM API node's lock); readers are userspace's `RusdReadData`. Unlike stock, which writes on every event, a
/// section that is already published with these words is left alone and `false` returned: readers cannot tell the
/// two apart, and the kernel side calls this after every escape (stock divergence SD-161).
fn write_section(io: &mut impl ShadowIo, offset: usize, words: &[u64]) -> bool {
    use core::sync::atomic::{fence, Ordering};
    let seq = io.load(offset);
    if seq >= SEQ_START
        && seq_valid(seq)
        && words
            .iter()
            .enumerate()
            .all(|(i, &w)| io.load(offset + 8 + 8 * i) == w)
    {
        return false;
    }
    // an odd number at or above `RUSD_SEQ_START`: a write in progress (stock asserts it)
    let open = if seq == TIMESTAMP_INVALID || seq < SEQ_START {
        SEQ_START + 1
    } else {
        seq.wrapping_add(1) | 1
    };
    io.store(offset, open);
    fence(Ordering::Release);
    for (i, &w) in words.iter().enumerate() {
        io.store(offset + 8 + 8 * i, w);
    }
    fence(Ordering::Release);
    io.store(offset, open.wrapping_add(1));
    fence(Ordering::Release);
    true
}

/// `NV_REG_STR_RM_RUSD_POLLING_INTERVAL_DEFAULT` (Linux), `_TESLA` and `_MIN` (`nvrm_registry.h`; 500, 100, 100 in
/// 615.71.09).
pub fn poll_interval_default_ms() -> u32 {
    profile().poll_interval_default_ms
}
pub fn poll_interval_tesla_ms() -> u32 {
    profile().poll_interval_tesla_ms
}
pub fn poll_interval_min_ms() -> u32 {
    profile().poll_interval_min_ms
}
/// What nvdriver's hwmon needs GSP-RM to poll in GMCAPI mode (the active profile's `rusd.telemetry.poll_mask`:
/// `NV00DE_RUSD_POLL_CLOCK | _PERF | _POWER | _THERMAL`).
pub fn hwmon_poll_mask() -> u64 {
    u64::from(profile().telemetry.poll_mask)
}

/// Both internal parameter blocks are 16 bytes (`NvBool` + `NV_DECLARE_ALIGNED(NvU64)`, and `NvU64` + `NvU32`
/// padded to 8).
pub const INTERNAL_PARAMS_BYTES: usize = 16;

/// `NV2080_CTRL_INTERNAL_INIT_USER_SHARED_DATA_PARAMS`: `bInit` at 0, `physAddr` at 8.
pub fn init_params(init: bool, phys_addr: u64) -> [u8; INTERNAL_PARAMS_BYTES] {
    let mut p = [0u8; INTERNAL_PARAMS_BYTES];
    p[0] = u8::from(init);
    crate::le::idx::put_u64(&mut p, 8, phys_addr);
    p
}

/// `NV2080_CTRL_INTERNAL_USER_SHARED_DATA_SET_DATA_POLL_PARAMS`: `polledDataMask` at 0, `pollIntervalMs` at 8.
pub fn set_data_poll_params(req: PollRequest) -> [u8; INTERNAL_PARAMS_BYTES] {
    let mut p = [0u8; INTERNAL_PARAMS_BYTES];
    crate::le::idx::put_u64(&mut p, 0, req.mask);
    crate::le::idx::put_u32(&mut p, 8, req.interval_ms);
    p
}

/// What GSP-RM is asked to poll.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PollRequest {
    pub mask: u64,
    pub interval_ms: u32,
}

/// A GPU's buffer and its global poll state (`pGpu->userSharedData`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Buffer {
    pub gpu: u32,
    pub pages: OsToken,
    /// A GSP-RM 580 buffer behind a 620-layout shadow ([`SHADOW_PAGES`], [`refresh_shadow`]).
    pub shadow: bool,
    /// `defaultPollingIntervalMs`.
    pub default_interval_ms: u32,
    /// `lastPolledDataMask` and `pollingIntervalMs`: what GSP-RM last accepted.
    pub last_mask: u64,
    pub interval_ms: u32,
    /// What nvdriver's kernel side itself needs polled (hwmon in GMCAPI mode, [`Table::add_kernel_mask`]),
    /// joined to the objects' union as stock's `_handlePollMaskHelper` adds the permanent mask of
    /// `NV2080_CTRL_CMD_GPU_RUSD_SET_FEATURES` (`polledDataMask |= permanentPolledDataMask`). Stock has no such
    /// kernel client, and its subscription is optional: only [`Table::link`] asks for bits GSP-RM has not
    /// confirmed (no reader of the buffer sends a request, so none waits for GSP-RM); an update for the objects
    /// carries the confirmed ones only. Like the permanent mask it outlives GSP-RM restarts ([`Table::link`]) and
    /// goes with the buffer.
    pub kernel_mask: u64,
    /// An object went since the last [`Table::reconcile`].
    dirty: bool,
    /// A request may have reached GSP-RM without its answer ([`UNCONFIRMED`]): `last_mask`/`interval_ms` are
    /// then not known to be what GSP-RM polls, so the next request is sent even when it matches them.
    unconfirmed: bool,
    /// Consecutive [`Table::reconcile`] updates of this GPU that failed (refused or unconfirmed).
    reconcile_failures: u8,
}

/// How many consecutive failed reconcile updates of a GPU stay pending: reconcile runs after every escape, so a
/// GSP-RM that keeps refusing or timing out must not cost every later escape an RPC. After that the GPU's next
/// poll request (or a new GSP-RM link) brings the state back.
pub const RECONCILE_RETRIES: u8 = 3;

/// What a poll `send` returns when the request may or may not have reached GSP-RM (the transport failed after
/// it could have been published): unlike a status GSP-RM returned, it is no rejection.
pub const UNCONFIRMED: NvStatus = status::TIMEOUT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Object {
    gpu: u32,
    client: u32,
    handle: u32,
    /// `GpuUserSharedData::polledDataMask` and `pollingIntervalMs`.
    mask: u64,
    interval_ms: u32,
}

pub struct Table<A: RmAlloc = DefaultAlloc> {
    buffers: Slab<Buffer, 0, A>,
    objects: Slab<Object, 0, A>,
    /// `(gpu, pages)` of buffers whose GPU went while GSP-RM could still write them: never released (a leaked
    /// page set is safe, a reused one is not), so no memory object or export that maps them frees them either.
    retired: Slab<(u32, OsToken), 0, A>,
    /// `NV_ESC_RM_DUP_OBJECT` copies of a `0xde` object (`gpushareddataCanCopy_IMPL`: NV_TRUE): `(client, handle)`
    /// of the copy and `(client, handle)` of the object it shares. A copy is another reference to the same
    /// resource, so its controls act on that object, and the object's state goes only with its last reference.
    aliases: Slab<(u32, u32, u32, u32), 0, A>,
    /// The last key [`Self::add_export_ref`] handed out (client 0, which no RM client handle is).
    export_key: u32,
    /// The `0xde` allocation being constructed comes from R620 or later userspace, the only callers a shadow
    /// buffer's 620 layout is offered to (set by the RM API node around the allocation).
    pub r620_caller: bool,
}

impl<A: RmAlloc> Default for Table<A> {
    fn default() -> Self {
        Self::new()
    }
}

impl<A: RmAlloc> Table<A> {
    pub const fn new() -> Self {
        Self {
            buffers: Slab::new(),
            objects: Slab::new(),
            retired: Slab::new(),
            aliases: Slab::new(),
            export_key: 0,
            r620_caller: false,
        }
    }

    pub fn buffer(&self, gpu: u32) -> Option<Buffer> {
        self.buffers
            .iter()
            .flatten()
            .find(|b| b.gpu == gpu)
            .copied()
    }

    /// The GPUs with a live buffer.
    pub fn buffer_gpus(&self) -> impl Iterator<Item = u32> + '_ {
        self.buffers.iter().flatten().map(|b| b.gpu)
    }

    /// Whether `pages` is `gpu`'s buffer, live or retired (objects that map it never release it).
    pub fn is_buffer(&self, gpu: u32, pages: OsToken) -> bool {
        self.buffers
            .iter()
            .flatten()
            .any(|b| b.gpu == gpu && b.pages == pages)
            || self
                .retired
                .iter()
                .flatten()
                .any(|&(g, p)| g == gpu && p == pages)
    }

    /// A buffer taken with [`Self::take_buffer`] that GSP-RM may still write: kept out of every release path.
    /// `false` when there is no room to remember it (the caller then must not free it either).
    pub fn retire(&mut self, gpu: u32, pages: OsToken) -> bool {
        self.retired.insert((gpu, pages)).is_some()
    }

    /// The GPU's buffer leaves the live table while GSP-RM may still write it: it is retired first and only then
    /// taken, so it is never in neither table. Without room to retire it the live record stays (still the buffer
    /// for every release path; a new buffer for the GPU is then refused). `true` when it was retired.
    pub fn retire_buffer(&mut self, gpu: u32) -> bool {
        let Some(b) = self.buffer(gpu) else {
            return false;
        };
        if !self.retire(gpu, b.pages) {
            return false;
        }
        let _ = self.take_buffer(gpu);
        true
    }

    /// The buffer `gpuCreateRusdMemory_IMPL` made for `gpu`; `tesla` is the GPU's `bIsTesla` branding
    /// (`_gpushareddataInitPollingFrequency`: 100 ms for Tesla boards, otherwise the 500 ms default); `shadow` for a
    /// GSP-RM 580 buffer behind a 620-layout shadow.
    pub fn add_buffer(
        &mut self,
        gpu: u32,
        pages: OsToken,
        tesla: bool,
        shadow: bool,
    ) -> Result<(), NvStatus> {
        if self.buffer(gpu).is_some() {
            return Err(status::INVALID_STATE);
        }
        let interval = if tesla {
            poll_interval_tesla_ms()
        } else {
            poll_interval_default_ms()
        };
        self.buffers
            .insert(Buffer {
                gpu,
                pages,
                shadow,
                default_interval_ms: interval,
                last_mask: 0,
                interval_ms: interval,
                kernel_mask: 0,
                dirty: false,
                unconfirmed: false,
                reconcile_failures: 0,
            })
            .map(|_| ())
            .ok_or(status::INSUFFICIENT_RESOURCES)
    }

    /// The GPU went: its buffer leaves the table, the caller releases the pages once nothing maps them.
    pub fn take_buffer(&mut self, gpu: u32) -> Option<Buffer> {
        let slot = self
            .buffers
            .iter()
            .position(|b| b.is_some_and(|b| b.gpu == gpu))?;
        self.buffers.clear_slot(slot)
    }

    /// The poll state of a GSP-RM just linked to the buffer (`_gpushareddataInitPollingFrequency`): it starts from
    /// the empty mask and the default interval, sent as such (the stock init path ignores the result). A GSP-RM
    /// started again under live objects (nvdriver unloads GSP-RM on suspend) is then asked for their union; when it
    /// does not take that request, the update stays pending for [`Self::reconcile`], as a failed one of freed objects.
    /// The kernel side's subscription starts here. Without live objects its bits go in that first request, so the
    /// link sends one request, as without them: a refused one is followed by the empty one (no kernel subscription
    /// then), an unanswered one leaves the subscription in doubt until the next link.
    pub fn link(
        &mut self,
        gpu: u32,
        mut send: impl FnMut(u32, PollRequest) -> NvStatus,
    ) -> NvStatus {
        let objects = self.objects.iter().flatten().any(|o| o.gpu == gpu);
        let Some(b) = self.buffer_mut(gpu) else {
            return status::NOT_SUPPORTED;
        };
        b.last_mask = 0;
        b.interval_ms = b.default_interval_ms;
        b.dirty = false;
        b.unconfirmed = false; // a GSP-RM just linked has no earlier request
        b.reconcile_failures = 0;
        let (kernel, interval_ms) = (
            if objects { 0 } else { b.kernel_mask },
            b.default_interval_ms,
        );
        let first = send(
            gpu,
            PollRequest {
                mask: kernel,
                interval_ms,
            },
        );
        // the kernel side's subscription: the whole kernel mask, not only bits GSP-RM confirmed
        let mut all_kernel = true;
        let mut in_doubt = false;
        if kernel != 0 {
            if first == status::OK {
                if let Some(b) = self.buffer_mut(gpu) {
                    b.last_mask = kernel;
                }
            } else if first == UNCONFIRMED {
                all_kernel = false;
                in_doubt = true;
            } else {
                if let Some(b) = self.buffer_mut(gpu) {
                    b.kernel_mask = 0;
                }
                let _ = send(
                    gpu,
                    PollRequest {
                        mask: 0,
                        interval_ms,
                    },
                );
            }
        }
        let st = self.update(gpu, send, all_kernel);
        // a refused update stays pending; an unconfirmed one is pending when it changed the objects' state
        // (`send_rpc`), not when only the kernel side's subscription is in doubt (the next link asks again)
        if st != status::OK && st != UNCONFIRMED {
            if let Some(b) = self.buffer_mut(gpu) {
                b.dirty = true;
            }
        }
        if in_doubt && st == status::OK {
            return UNCONFIRMED;
        }
        st
    }

    fn buffer_mut(&mut self, gpu: u32) -> Option<&mut Buffer> {
        self.buffers.iter_mut().flatten().find(|b| b.gpu == gpu)
    }

    fn alias_slot(&self, client: u32, handle: u32) -> Option<usize> {
        self.aliases
            .iter()
            .position(|a| a.is_some_and(|(c, h, _, _)| c == client && h == handle))
    }

    /// The object a handle refers to: itself, or the object a copy of it shares.
    fn resolve(&self, client: u32, handle: u32) -> (u32, u32) {
        match self.alias_slot(client, handle) {
            Some(i) => {
                let (_, _, c, h) = self.aliases.as_slice()[i].expect("alias slot is live");
                (c, h)
            }
            None => (client, handle),
        }
    }

    fn object_slot(&self, client: u32, handle: u32) -> Option<usize> {
        let (client, handle) = self.resolve(client, handle);
        self.objects
            .iter()
            .position(|o| o.is_some_and(|o| o.client == client && o.handle == handle))
    }

    /// `NV_ESC_RM_DUP_OBJECT` of a `0xde` object: `(dst_client, dst_handle)` becomes another reference to the object
    /// `(src_client, src_handle)` refers to. A source that is no RUSD object here needs nothing.
    pub fn add_alias(
        &mut self,
        src_client: u32,
        src_handle: u32,
        dst_client: u32,
        dst_handle: u32,
    ) -> NvStatus {
        let (client, handle) = self.resolve(src_client, src_handle);
        if self.object_slot(client, handle).is_none() {
            return status::OK;
        }
        match self
            .aliases
            .insert((dst_client, dst_handle, client, handle))
        {
            Some(_) => status::OK,
            None => status::INSUFFICIENT_RESOURCES,
        }
    }

    /// The reference an export (`NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECT_TO_FD`) holds on a `0xde` object, like the
    /// stock export's own reference to the resource: an alias under a key of its own (client 0), so imports reach
    /// the exported object after its handle was freed or reused. `Ok(None)` for no RUSD object here; the key goes
    /// with [`Self::remove_object`] when the export is replaced or its file closes.
    pub fn add_export_ref(
        &mut self,
        client: u32,
        handle: u32,
    ) -> Result<Option<(u32, u32)>, NvStatus> {
        if self.object_slot(client, handle).is_none() {
            return Ok(None);
        }
        let mut key = self.export_key;
        for _ in 0..=self.aliases.len() + self.objects.len() {
            key = key.wrapping_add(1).max(1);
            let used = self.alias_slot(0, key).is_some()
                || self
                    .objects
                    .iter()
                    .flatten()
                    .any(|o| o.client == 0 && o.handle == key);
            if !used {
                self.export_key = key;
                return match self.add_alias(client, handle, 0, key) {
                    status::OK => Ok(Some((0, key))),
                    st => Err(st),
                };
            }
        }
        Err(status::INSUFFICIENT_RESOURCES)
    }

    /// The GPU of a `0xde` object that maps a buffer.
    pub fn object_gpu(&self, client: u32, handle: u32) -> Option<u32> {
        let slot = self.object_slot(client, handle)?;
        self.objects.as_slice()[slot].map(|o| o.gpu)
    }

    /// `gpushareddataConstruct_IMPL` up to `memConstructCommon`: the object maps the buffer with an empty mask and
    /// the default interval. Its poll mask follows in [`Self::alloc_poll`].
    pub fn add_object(&mut self, gpu: u32, client: u32, handle: u32) -> NvStatus {
        let Some(b) = self.buffer(gpu) else {
            return status::NOT_SUPPORTED;
        };
        match self.objects.insert(Object {
            gpu,
            client,
            handle,
            mask: 0,
            interval_ms: b.default_interval_ms,
        }) {
            Some(_) => status::OK,
            None => status::INSUFFICIENT_RESOURCES,
        }
    }

    /// `gpushareddataDestruct_IMPL`: the object's mask and interval go back to the defaults and the poll state is
    /// computed again, by [`Self::reconcile`] once the free is complete.
    pub fn remove_object(&mut self, client: u32, handle: u32) {
        // a copy goes: the object keeps its other references
        if let Some(i) = self.alias_slot(client, handle) {
            let _ = self.aliases.clear_slot(i);
            return;
        }
        let Some(slot) = self.object_slot(client, handle) else {
            return;
        };
        // the original goes while copies remain: the first copy carries the object on, the others follow it
        let heir = self
            .aliases
            .iter()
            .position(|a| a.is_some_and(|(_, _, c, h)| c == client && h == handle));
        if let Some(i) = heir {
            let (new_client, new_handle, _, _) =
                self.aliases.clear_slot(i).expect("alias slot is live");
            if let Some(o) = self.objects.as_mut_slice()[slot].as_mut() {
                o.client = new_client;
                o.handle = new_handle;
            }
            for a in self.aliases.iter_mut().flatten() {
                if a.2 == client && a.3 == handle {
                    a.2 = new_client;
                    a.3 = new_handle;
                }
            }
            return;
        }
        if let Some(o) = self.objects.clear_slot(slot) {
            if let Some(b) = self.buffer_mut(o.gpu) {
                b.dirty = true;
            }
        }
    }

    /// The allocation's `polledDataMask` (`NV00DE_ALLOC_PARAMETERS`): a non-zero one is stored and sent
    /// (`_handlePollMaskHelper(pGpu, FALSE, FALSE)`). A failure fails the construction; the stock destructor then
    /// returns early (`!bConstructed`), so the object leaves without a poll update.
    pub fn alloc_poll(
        &mut self,
        client: u32,
        handle: u32,
        mask: u64,
        send: impl FnMut(u32, PollRequest) -> NvStatus,
    ) -> NvStatus {
        let Some(slot) = self.object_slot(client, handle) else {
            return status::INVALID_STATE;
        };
        if mask == 0 {
            return status::OK;
        }
        let gpu = match self.objects.as_mut_slice()[slot].as_mut() {
            Some(o) => {
                o.mask = mask;
                o.gpu
            }
            None => return status::INVALID_STATE,
        };
        let st = self.helper(gpu, send);
        if st != status::OK {
            let _ = self.objects.clear_slot(slot);
        }
        st
    }

    /// `gpushareddataCtrlCmdRequestDataPoll_IMPL` (`0xde0001`).
    pub fn request_data_poll(
        &mut self,
        client: u32,
        handle: u32,
        mask: u64,
        send: impl FnMut(u32, PollRequest) -> NvStatus,
    ) -> NvStatus {
        let Some(slot) = self.object_slot(client, handle) else {
            return status::INVALID_STATE;
        };
        let Some(o) = self.objects.as_slice()[slot] else {
            return status::INVALID_STATE;
        };
        // an unchanged mask goes through the helper too: `send_rpc` sends nothing while GSP-RM's confirmed state
        // is the aggregate, and repairs it otherwise (an unconfirmed request, a cleanup out of retries)
        let (gpu, original) = (o.gpu, o.mask);
        if let Some(o) = self.objects.as_mut_slice()[slot].as_mut() {
            o.mask = mask;
        }
        let st = self.helper(gpu, send);
        if st != status::OK {
            if let Some(o) = self.objects.as_mut_slice()[slot].as_mut() {
                o.mask = original;
            }
        }
        st
    }

    /// `gpushareddataCtrlCmdRequestPollInterval_IMPL` (`0xde0002`).
    pub fn request_poll_interval(
        &mut self,
        client: u32,
        handle: u32,
        interval_ms: u32,
        send: impl FnMut(u32, PollRequest) -> NvStatus,
    ) -> NvStatus {
        let Some(slot) = self.object_slot(client, handle) else {
            return status::INVALID_STATE;
        };
        let Some(o) = self.objects.as_slice()[slot] else {
            return status::INVALID_STATE;
        };
        let Some(b) = self.buffer(o.gpu) else {
            return status::NOT_SUPPORTED;
        };
        // 0 resets the object to the default; below the minimum is refused
        if interval_ms < poll_interval_min_ms() && interval_ms != 0 {
            return status::INVALID_ARGUMENT;
        }
        // longer than the default is satisfied by the default
        let input = if interval_ms > b.default_interval_ms || interval_ms == 0 {
            b.default_interval_ms
        } else {
            interval_ms
        };
        let client_original = o.interval_ms;
        self.set_object_interval(slot, input);
        // the minimum over all objects and the union of their masks: with GSP-RM's state confirmed this is the
        // stock request (a shorter interval is sent with `lastPolledDataMask`, which is then the union; otherwise
        // `send_rpc` sends nothing when nothing changes), and it repairs a state a failed cleanup left behind
        let st = self.helper(o.gpu, send);
        if st != status::OK {
            self.set_object_interval(slot, client_original);
        }
        st
    }

    fn set_object_interval(&mut self, slot: usize, interval_ms: u32) {
        if let Some(o) = self.objects.as_mut_slice()[slot].as_mut() {
            o.interval_ms = interval_ms;
        }
    }

    /// The poll update the destructors of freed objects ask for (`_handlePollMaskHelper(pGpu, FALSE, TRUE)`, errors
    /// only logged), once per GPU an object left.
    /// A failed update stays pending for the GPU (up to [`RECONCILE_RETRIES`] in a row): the objects' owners have
    /// let go of them, so no later request of theirs would repair GSP-RM's poll state.
    pub fn reconcile(&mut self, send: impl FnMut(u32, PollRequest) -> NvStatus) {
        self.reconcile_except(&[], send);
    }

    fn reconcile_buffer_at(
        &mut self,
        i: usize,
        gpu: u32,
        consume_budget: bool,
        send: &mut impl FnMut(u32, PollRequest) -> NvStatus,
    ) {
        if let Some(b) = self.buffers.as_mut_slice()[i].as_mut() {
            b.dirty = false;
        }
        let st = self.helper(gpu, send);
        if let Some(b) = self.buffers.as_mut_slice()[i].as_mut() {
            if st == status::OK {
                b.reconcile_failures = 0;
            } else if consume_budget {
                b.reconcile_failures = b.reconcile_failures.saturating_add(1);
                b.dirty = b.reconcile_failures < RECONCILE_RETRIES;
            } else {
                // Deferred attempts track their own bounded worker budget; keep the buffer
                // eligible for foreground reconciliation until a poll is confirmed.
                b.dirty = true;
            }
        }
    }

    /// Same as [`Self::reconcile`], except any dirty buffer whose `gpu` is in `skip_gpus` is left
    /// dirty and untouched so a later close can retry it without sending another synchronous RPC
    /// to a GPU that already timed out during this close.
    pub fn reconcile_except(
        &mut self,
        skip_gpus: &[u32],
        mut send: impl FnMut(u32, PollRequest) -> NvStatus,
    ) {
        for i in 0..self.buffers.len() {
            let gpu = match self.buffers.as_slice()[i] {
                Some(b) if b.dirty && !skip_gpus.contains(&b.gpu) => b.gpu,
                _ => continue,
            };
            self.reconcile_buffer_at(i, gpu, true, &mut send);
        }
    }

    fn reconcile_gpu_inner(
        &mut self,
        gpu: u32,
        consume_budget: bool,
        mut send: impl FnMut(u32, PollRequest) -> NvStatus,
    ) {
        for i in 0..self.buffers.len() {
            if matches!(self.buffers.as_slice()[i], Some(b) if b.dirty && b.gpu == gpu) {
                self.reconcile_buffer_at(i, gpu, consume_budget, &mut send);
                break;
            }
        }
    }

    /// Reconciles only `gpu`'s dirty buffer, leaving other GPUs' dirty buffers untouched.
    pub fn reconcile_gpu(&mut self, gpu: u32, send: impl FnMut(u32, PollRequest) -> NvStatus) {
        self.reconcile_gpu_inner(gpu, true, send);
    }

    /// Reconciles only `gpu`'s dirty buffer on behalf of a deferred worker without consuming the
    /// foreground [`RECONCILE_RETRIES`] budget. A confirmed poll still clears `dirty` and resets
    /// failure accounting; an unconfirmed/failed poll leaves the buffer dirty for foreground
    /// escapes even if the caller's deferred retry budget expires.
    pub fn reconcile_gpu_deferred(
        &mut self,
        gpu: u32,
        send: impl FnMut(u32, PollRequest) -> NvStatus,
    ) {
        self.reconcile_gpu_inner(gpu, false, send);
    }

    /// nvdriver's kernel side needs `mask` polled on `gpu` (hwmon in GMCAPI mode), recorded without a request: the
    /// next [`Self::link`] (or any later update) sends it as part of the union.
    pub fn add_kernel_mask(&mut self, gpu: u32, mask: u64) {
        if let Some(b) = self.buffer_mut(gpu) {
            b.kernel_mask |= mask;
        }
    }

    /// Whether GSP-RM has confirmed a request that includes `mask` for `gpu`: what it polls, as opposed to what the
    /// kernel side has only asked for ([`Buffer::kernel_mask`]).
    pub fn kernel_subscribed(&self, gpu: u32, mask: u64) -> bool {
        self.buffer(gpu)
            .is_some_and(|b| !b.unconfirmed && b.last_mask & mask == mask)
    }

    /// The shadow buffers some `0xde` object maps, which [`refresh_shadow`] keeps current.
    pub fn mapped_shadows(&self) -> impl Iterator<Item = Buffer> + '_ {
        self.buffers
            .iter()
            .flatten()
            .filter(|b| b.shadow && self.objects.iter().flatten().any(|o| o.gpu == b.gpu))
            .copied()
    }

    /// Whether [`Self::reconcile`] has work.
    pub fn needs_reconcile(&self) -> bool {
        self.buffers.iter().flatten().any(|b| b.dirty)
    }

    /// Whether [`Self::reconcile_gpu`] has work for `gpu`.
    pub fn needs_reconcile_gpu(&self, gpu: u32) -> bool {
        self.buffers
            .iter()
            .flatten()
            .any(|b| b.gpu == gpu && b.dirty)
    }

    /// `_handlePollMaskHelper`: the union of the objects' masks and the minimum of their intervals, starting from the
    /// default (`_gpushareddataGetPollDataUnion`), with the kernel side's own mask ([`Buffer::kernel_mask`]) where
    /// stock adds the permanent one. Stock's permanent mask is its own, which GSP-RM takes; the kernel side's is not
    /// stock's and is optional, so an update for the objects neither waits for it nor fails because of it: it carries
    /// only the kernel bits GSP-RM has confirmed (new ones are asked for by [`Self::link`] alone), so an
    /// unchanged object request sends nothing while the kernel side's subscription is in doubt; and when GSP-RM
    /// refuses the union and the kernel side's bits add to the objects', the objects' union is sent alone and,
    /// taken, the kernel side's mask is dropped (the next link records and asks for it again). With no
    /// object left (the last one freed) the objects' union is stock's empty mask, sent after a refused or an
    /// unanswered kernel mask, so neither can keep GSP-RM on freed objects' bits.
    fn helper(&mut self, gpu: u32, send: impl FnMut(u32, PollRequest) -> NvStatus) -> NvStatus {
        self.update(gpu, send, false)
    }

    /// [`Self::helper`]. `all_kernel` sends the whole kernel mask (a link) instead of the bits GSP-RM confirmed.
    fn update(
        &mut self,
        gpu: u32,
        mut send: impl FnMut(u32, PollRequest) -> NvStatus,
        all_kernel: bool,
    ) -> NvStatus {
        let Some(b) = self.buffer(gpu) else {
            return status::NOT_SUPPORTED;
        };
        let kernel = b.kernel_mask;
        let confirmed = PollRequest {
            mask: b.last_mask,
            interval_ms: b.interval_ms,
        };
        let objects_confirmed = !b.unconfirmed;
        let mut objects = PollRequest {
            mask: 0,
            interval_ms: b.default_interval_ms,
        };
        for o in self.objects.iter().flatten().filter(|o| o.gpu == gpu) {
            objects.mask |= o.mask;
            objects.interval_ms = objects.interval_ms.min(o.interval_ms);
        }
        // what an update for the objects asks for: their union with the kernel bits GSP-RM confirmed
        let for_objects_req = PollRequest {
            mask: objects.mask | (kernel & confirmed.mask),
            ..objects
        };
        let union = if all_kernel {
            PollRequest {
                mask: objects.mask | kernel,
                ..objects
            }
        } else {
            for_objects_req
        };
        // a request that adds only kernel bits to a state of the objects GSP-RM has confirmed: a lost answer puts
        // only the kernel side's subscription in doubt
        let kernel_only =
            union != for_objects_req && for_objects_req == confirmed && objects_confirmed;
        let mut st = self.send_rpc(gpu, union, &mut send, kernel_only);
        // With no object left on the GPU an unanswered request falls back too: nobody else would correct a
        // subscription GSP-RM may keep for freed objects' bits, and the empty mask is stock's request here.
        let no_objects = !self.objects.iter().flatten().any(|o| o.gpu == gpu);
        if st != status::OK && (st != UNCONFIRMED || no_objects) && union.mask & !objects.mask != 0
        {
            st = self.send_rpc(gpu, objects, &mut send, false);
            if st == status::OK {
                if let Some(b) = self.buffer_mut(gpu) {
                    b.kernel_mask = 0;
                }
            }
        }
        if st == status::OK {
            // GSP-RM holds the live aggregate: a later failed cleanup starts with a fresh retry budget, and the
            // update an unanswered first request left owed (the fallback's) is settled
            if let Some(b) = self.buffer_mut(gpu) {
                b.reconcile_failures = 0;
                b.dirty = false;
            }
        }
        st
    }

    /// `_gpushareddataSendDataPollRpc`: nothing to send when GSP-RM already polls exactly this; the global state
    /// follows only an accepted request. `kernel_only`: the request adds only kernel bits to the objects' confirmed
    /// state, so a lost answer leaves the objects' state as confirmed (GSP-RM polls it, or it and the kernel bits)
    /// and owes GSP-RM no update.
    fn send_rpc(
        &mut self,
        gpu: u32,
        req: PollRequest,
        send: &mut impl FnMut(u32, PollRequest) -> NvStatus,
        kernel_only: bool,
    ) -> NvStatus {
        if req.interval_ms == 0 {
            return status::INVALID_ARGUMENT;
        }
        let Some(b) = self.buffer(gpu) else {
            return status::NOT_SUPPORTED;
        };
        if req.mask == b.last_mask && req.interval_ms == b.interval_ms && !b.unconfirmed {
            return status::OK;
        }
        let st = send(gpu, req);
        if st != status::OK {
            if st == UNCONFIRMED && !kernel_only {
                // GSP-RM may poll what was asked although the caller undoes it (a failed allocation drops its
                // object, a failed control keeps the old mask): the GPU owes GSP-RM an update
                if let Some(b) = self.buffer_mut(gpu) {
                    b.unconfirmed = true;
                    b.dirty = true;
                }
            }
            return st;
        }
        if let Some(b) = self.buffer_mut(gpu) {
            b.last_mask = req.mask;
            b.interval_ms = req.interval_ms;
            b.unconfirmed = false;
        }
        status::OK
    }
}

/// `RUSD_READ_DATA`'s attempt count (`cl00de.h`: `RUSD_READ_DATA_ATTEMPTS(..., 10)`).
pub const READ_ATTEMPTS: u32 = 10;

/// Access to a GPU's RUSD buffer for [`read_section`]; each access is ordered against the next (the kernel's
/// accessors take the allocation lock).
pub trait SectionAccess {
    /// One aligned 64-bit load at `offset` (a section's `lastModifiedTimestamp`).
    fn timestamp(&mut self, offset: u64) -> Result<u64, NvStatus>;
    /// Copies `out.len()` bytes from `offset`.
    fn copy(&mut self, offset: u64, out: &mut [u8]) -> NvStatus;
}

/// `RusdReadData` (`cl00de.h`) on one polled section whose `lastModifiedTimestamp` is at `ts_offset` of the buffer:
/// `out` (the whole section, timestamp included) is filled from a read that begins and ends on the same valid
/// timestamp. `false` for a section without data (`RUSD_TIMESTAMP_INVALID`), a write still in progress after
/// [`READ_ATTEMPTS`] tries, or a failed access; stock's reader then reports its last timestamp, which nobody here
/// needs. Validity is [`seq_valid`]'s rule. This is the reader's side of the seqlock and is not shared with
/// [`refresh_shadow`], the writer of the 620 shadow: that one copies word by word through [`ShadowIo`], marks the
/// destination in progress and skips unchanged blocks, none of which a reader does.
pub fn read_section(buf: &mut impl SectionAccess, ts_offset: u64, out: &mut [u8]) -> bool {
    let Ok(mut second) = buf.timestamp(ts_offset) else {
        return false;
    };
    for _ in 0..READ_ATTEMPTS {
        let first = second;
        if first == TIMESTAMP_INVALID {
            break;
        }
        if !seq_valid(first) {
            // a sequence number while a write is in progress (`RUSD_TIMESTAMP_WRITE_IN_PROGRESS` is one too)
            match buf.timestamp(ts_offset) {
                Ok(ts) => second = ts,
                Err(_) => return false,
            }
            continue;
        }
        if buf.copy(ts_offset, out) != status::OK {
            return false;
        }
        match buf.timestamp(ts_offset) {
            Ok(ts) => second = ts,
            Err(_) => return false,
        }
        if second == first {
            return true;
        }
    }
    false
}

#[cfg(test)]
#[path = "rusd_tests.rs"]
mod tests;
