//! Orchestrator for profile application, idle-only calibration, and live fault ratcheting.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::bench::{self, ProbeOutcome};
use crate::gpu::{
    discover_gpus_in, fault_bdf_matches, normalize_bdf, pci_gpu_id_of_bdf,
    rated_max_boost_mhz_for_device, read_hwmon_sample, DiscoveredGpu, GpuFamily, HwmonSample,
};
use crate::kmsg::{FaultEvent, FaultKind, KmsgTail};
use crate::profile::{
    canonicalize_hardware_id, now_epoch, ClockDomain, GpuProfile, PendingReset, ProfileStatus,
    ProfileStore, RestoreTarget, SaveAtomicError, StateLock,
};
use crate::sys;
use crate::sysfs::{
    is_gpu_open_by_other_process, load_modprobe_overrides, read_param, read_v100_pmu_volt,
    write_param_classified, BdfClockMap, ManualOverrides, SysfsWriteError, MODPROBE_DIR,
    SYSFS_PARAMS_DIR,
};

pub const MAX_PROBE_TEMP_C: u32 = 80;
pub const MAX_IDLE_UTIL_PCT: u32 = 5;
/// Half of the smallest GV100 HBM rung gap (`67 - 65 = 27 MHz`) is 13.5 MHz -> ±10 MHz uniquely
/// distinguishes every HBM rung.
pub const HBM_CLOCK_TOL_MHZ: f32 = 10.0;
/// Half of the smallest GV100 GPC rung gap (`184 - 180 = 30 MHz`) is 15 MHz -> ±12 MHz uniquely
/// distinguishes every GPC rung.
pub const GPC_CLOCK_TOL_MHZ: f32 = 12.0;

fn hbm_clock_matches_target(family: GpuFamily, live_mhz: u32, target_ndiv: u16) -> bool {
    let expected = family.hbm_ndiv_to_mhz(target_ndiv);
    (live_mhz as f32 - expected).abs() <= HBM_CLOCK_TOL_MHZ
}

/// Returns true if `gpu` matches an optional `--gpu <bdf|id>` CLI filter.
pub fn matches_gpu_filter(gpu: &DiscoveredGpu, filter: Option<&str>) -> bool {
    let Some(target) = filter else {
        return true;
    };
    if gpu.id == target || gpu.bdf == target {
        return true;
    }
    if canonicalize_hardware_id(target).is_some_and(|cid| cid.eq_ignore_ascii_case(&gpu.id)) {
        return true;
    }
    normalize_bdf(target).is_some_and(|b| b == gpu.bdf)
}

/// Returns true if persisted `prof` matches an optional `--gpu <bdf|id>` filter given the current
/// discovered GPU inventory.
///
/// Explicit hardware ID filters (`dsn:...` / `uuid:...`) always select that profile even if the
/// card moved or is offline. BDF filters resolve to the current occupant of that slot first so a
/// historical `last_bdf` cannot match a moved-away card when another GPU now occupies that slot;
/// only when the slot is currently empty does a BDF filter fall back to `prof.last_bdf`.
pub fn matches_profile_filter(
    prof: &GpuProfile,
    gpus: &[DiscoveredGpu],
    filter: Option<&str>,
) -> bool {
    let Some(target) = filter else {
        return true;
    };
    if prof.id == target
        || canonicalize_hardware_id(target).is_some_and(|cid| cid.eq_ignore_ascii_case(&prof.id))
    {
        return true;
    }
    if let Some(norm_bdf) = normalize_bdf(target) {
        if let Some(occupant) = gpus.iter().find(|g| g.bdf == norm_bdf) {
            return prof.id == occupant.id;
        }
        return normalize_bdf(&prof.last_bdf).as_deref() == Some(norm_bdf.as_str());
    }
    gpus.iter()
        .any(|g| g.id == prof.id && matches_gpu_filter(g, Some(target)))
}

/// Injectable system/hardware backend so every calibration & ratchet path is 100% unit-testable.
pub trait TuneBackend {
    fn discover_gpus(&self) -> Vec<DiscoveredGpu>;
    fn manual_overrides(&self) -> ManualOverrides;
    fn v100_pmu_volt_enabled(&self) -> bool;
    fn read_hwmon(&self, bdf: &str) -> HwmonSample;
    fn is_gpu_busy(&self, gpu: &DiscoveredGpu) -> bool;
    fn read_sysfs_map(&self, param: &str) -> io::Result<BdfClockMap>;
    fn write_sysfs_map(
        &mut self,
        param: &str,
        entries: &BdfClockMap,
    ) -> Result<(), SysfsWriteError>;
    fn drain_kmsg_events(&mut self) -> Vec<FaultEvent>;
    fn requeue_kmsg_events(&mut self, events: Vec<FaultEvent>);
    fn settle_clock_change(&mut self, gpu: &DiscoveredGpu, domain: ClockDomain, target_ndiv: u16);
    fn probe_hbm(&mut self, gpu: &DiscoveredGpu, ndiv: u16, multi_gv100: bool) -> ProbeOutcome;
    fn probe_gpc(&mut self, gpu: &DiscoveredGpu, ndiv: u16, multi_gv100: bool) -> ProbeOutcome;
    /// The card's rated maximum SM clock in MHz as the driver reports it through NVML (from the
    /// card's own VBIOS), or `None` when NVML cannot say.
    fn nvml_max_sm_clock_mhz(&self, _gpu: &DiscoveredGpu) -> Option<u32> {
        None
    }
    fn current_boot_id(&self) -> Option<String> {
        sys::read_boot_id()
    }
    fn current_kmsg_ts_us(&self) -> Option<u64> {
        sys::monotonic_us()
    }
}

/// Real Linux backend backed by sysfs, procfs, `/dev/kmsg`, and dynamic `libcuda.so.1`.
pub struct LinuxBackend {
    pub sys_pci_root: PathBuf,
    pub proc_root: PathBuf,
    pub params_dir: PathBuf,
    pub modprobe_dir: PathBuf,
    pub dry_run: bool,
    pub hbm_probe_duration: Duration,
    pub sm_probe_duration: Duration,
    pub settle_duration: Duration,
    kmsg: Option<KmsgTail>,
    kmsg_open_err: Option<String>,
    /// Events drained during a probe that belong to other GPUs (or unattributed multi-GPU events)
    /// and must be forwarded to the live fault handler instead of dropped.
    pending_kmsg: VecDeque<FaultEvent>,
    my_pid: u32,
}

impl LinuxBackend {
    pub fn new(dry_run: bool) -> Self {
        let (kmsg, kmsg_open_err) = match KmsgTail::open_at_end() {
            Ok(tail) => (Some(tail), None),
            Err(e) => (None, Some(e.to_string())),
        };
        Self {
            sys_pci_root: PathBuf::from("/sys/bus/pci/devices"),
            proc_root: PathBuf::from("/proc"),
            params_dir: PathBuf::from(SYSFS_PARAMS_DIR),
            modprobe_dir: PathBuf::from(MODPROBE_DIR),
            dry_run,
            hbm_probe_duration: Duration::from_millis(1500),
            sm_probe_duration: Duration::from_millis(2000),
            settle_duration: Duration::from_millis(2500),
            kmsg,
            kmsg_open_err,
            pending_kmsg: VecDeque::new(),
            my_pid: sys::current_pid(),
        }
    }

    /// Ensures `/dev/kmsg` is open for live watch mode, failing with the open error if unavailable.
    pub fn ensure_kmsg(&mut self) -> io::Result<()> {
        if self.kmsg.is_some() {
            return Ok(());
        }
        match KmsgTail::open_at_end() {
            Ok(tail) => {
                self.kmsg = Some(tail);
                self.kmsg_open_err = None;
                Ok(())
            }
            Err(e) => {
                self.kmsg_open_err = Some(e.to_string());
                Err(io::Error::new(
                    e.kind(),
                    format!("cannot open /dev/kmsg for live fault monitoring: {e}"),
                ))
            }
        }
    }

    fn pull_raw_kmsg(&mut self) -> Vec<FaultEvent> {
        let mut out: Vec<FaultEvent> = self.pending_kmsg.drain(..).collect();
        if let Some(tail) = self.kmsg.as_mut() {
            out.extend(tail.drain_events());
        }
        out
    }

    /// Checks for a fault matching the active probe on `bdf` while preserving any events for other
    /// GPUs (or unattributed multi-GPU events) in `self.pending_kmsg` for the live handler.
    #[cfg(test)]
    fn check_gpu_fault(
        &mut self,
        bdf: &str,
        domain: ClockDomain,
        multi_gv100: bool,
    ) -> Option<String> {
        self.check_probe_fault(bdf, domain, multi_gv100, None)
    }

    /// `probe` names the probed card, the rung and the card's memory clock after the settle,
    /// which lets an unnamed HBM2 backoff line count when the card's own clock confirms it (see
    /// [`hbm_fault_confirmed_by_clock`]).
    fn check_probe_fault(
        &mut self,
        bdf: &str,
        domain: ClockDomain,
        multi_gv100: bool,
        probe: Option<(&DiscoveredGpu, u16, Option<u32>)>,
    ) -> Option<String> {
        let events = self.pull_raw_kmsg();
        let target_gpu_id = pci_gpu_id_of_bdf(bdf);
        let mut iter = events.into_iter();
        let mut fault_reason = None;

        let mut cached_gpus: Option<Vec<DiscoveredGpu>> = None;

        while let Some(mut ev) = iter.next() {
            let confirmed_by_clock = probe.filter(|(gpu, ndiv, settled_mhz)| {
                multi_gv100
                    && domain == ClockDomain::Hbm
                    && is_unattributed(&ev)
                    && hbm_fault_confirmed_by_clock(
                        &ev.kind,
                        gpu.family,
                        *ndiv,
                        *settled_mhz,
                        self.read_hwmon(bdf).mem_clock_mhz,
                    )
            });
            let attribution = if let Some((gpu, _, _)) = confirmed_by_clock {
                ev.bound_gpu_id = Some(gpu.id.clone());
                ProbeAttribution::ThisGpu
            } else {
                bind_kmsg_event(
                    &mut ev,
                    Some(bdf),
                    target_gpu_id,
                    domain,
                    multi_gv100,
                    &mut cached_gpus,
                    || self.discover_gpus(),
                )
            };
            match attribution {
                ProbeAttribution::Discard => continue,
                ProbeAttribution::Other => {
                    self.pending_kmsg.push_back(ev);
                    continue;
                }
                ProbeAttribution::ThisGpu => {}
            }

            let matched = match ev.kind {
                FaultKind::SmFault { xid } => {
                    Some(format!("kernel Xid {xid} (SM fault) during probe"))
                }
                FaultKind::HbmEccXid { xid } => {
                    Some(format!("kernel Xid {xid} (HBM ECC) during probe"))
                }
                FaultKind::HbmAdaptiveBackoff { from_ndiv, to_ndiv }
                    if domain == ClockDomain::Hbm =>
                {
                    Some(format!(
                        "kernel HBM adaptive backoff ({from_ndiv} -> {to_ndiv})"
                    ))
                }
                FaultKind::HbmLockFailed { ndiv } if domain == ClockDomain::Hbm => {
                    Some(format!("kernel HBM PLL lock failed at NDIV {ndiv}"))
                }
                _ => None,
            };

            if let Some(reason) = matched {
                fault_reason = Some(reason);
                // Resolve and bind the remaining tail against the same discovery snapshot so
                // ambiguous or absent-slot tail events are discarded consistently instead of
                // surviving unbound until a later flush.
                for mut tail_ev in iter {
                    match bind_kmsg_event(
                        &mut tail_ev,
                        None,
                        target_gpu_id,
                        domain,
                        multi_gv100,
                        &mut cached_gpus,
                        || self.discover_gpus(),
                    ) {
                        ProbeAttribution::Discard => {}
                        ProbeAttribution::Other | ProbeAttribution::ThisGpu => {
                            self.pending_kmsg.push_back(tail_ev);
                        }
                    }
                }
                break;
            } else {
                // Event belonged to another domain on this GPU; keep for the live handler.
                self.pending_kmsg.push_back(ev);
            }
        }
        fault_reason
    }
}

impl TuneBackend for LinuxBackend {
    fn discover_gpus(&self) -> Vec<DiscoveredGpu> {
        discover_gpus_in(
            &self.sys_pci_root,
            &self.proc_root.join("driver/nvidia/gpus"),
        )
    }

    fn manual_overrides(&self) -> ManualOverrides {
        load_modprobe_overrides(&self.modprobe_dir)
    }

    fn v100_pmu_volt_enabled(&self) -> bool {
        read_v100_pmu_volt(&self.params_dir)
    }

    fn read_hwmon(&self, bdf: &str) -> HwmonSample {
        read_hwmon_sample(&self.sys_pci_root, bdf)
    }

    /// Distinguishes unknown from idle: missing device minor, unreadable `/proc`, missing
    /// temperature, or missing GPU utilization are treated as busy (unsafe to probe).
    fn is_gpu_busy(&self, gpu: &DiscoveredGpu) -> bool {
        if bench::is_gpu_teardown_pending(&gpu.bdf) {
            return true;
        }
        let Some(minor) = gpu.minor else {
            return true;
        };
        if is_gpu_open_by_other_process(&self.proc_root, minor, self.my_pid) {
            return true;
        }
        let hw = self.read_hwmon(&gpu.bdf);
        let Some(temp_c) = hw.temp_c else {
            return true;
        };
        if temp_c >= MAX_PROBE_TEMP_C {
            return true;
        }
        let Some(util_pct) = hw.gpu_util_pct else {
            return true;
        };
        util_pct > MAX_IDLE_UTIL_PCT
    }

    fn read_sysfs_map(&self, param: &str) -> io::Result<BdfClockMap> {
        let raw = read_param(&self.params_dir, param)?;
        Ok(BdfClockMap::parse(&raw))
    }

    fn write_sysfs_map(
        &mut self,
        param: &str,
        entries: &BdfClockMap,
    ) -> Result<(), SysfsWriteError> {
        let formatted = entries
            .format_checked()
            .map_err(SysfsWriteError::rejected)?;
        if self.dry_run {
            eprintln!("nvdriver-tune [dry-run]: {param} = \"{formatted}\"");
            return Ok(());
        }
        write_param_classified(&self.params_dir, param, &formatted)
    }

    fn drain_kmsg_events(&mut self) -> Vec<FaultEvent> {
        self.pull_raw_kmsg()
    }

    fn requeue_kmsg_events(&mut self, events: Vec<FaultEvent>) {
        // Prepend preserved events ahead of any newer queued events to maintain chronological order.
        for ev in events.into_iter().rev() {
            self.pending_kmsg.push_front(ev);
        }
    }

    fn settle_clock_change(&mut self, gpu: &DiscoveredGpu, domain: ClockDomain, target_ndiv: u16) {
        if self.dry_run || self.settle_duration.is_zero() {
            return;
        }
        match domain {
            ClockDomain::Hbm => {
                // GV100 applies live HBM map writes on its next quiescent 1 Hz tick; poll hwmon
                // up to `settle_duration` so we catch the applied clock without wasting time.
                let deadline = Instant::now() + self.settle_duration;
                while Instant::now() < deadline {
                    if let Some(mhz) = self.read_hwmon(&gpu.bdf).mem_clock_mhz {
                        if hbm_clock_matches_target(gpu.family, mhz, target_ndiv) {
                            break;
                        }
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
            ClockDomain::Gpc => {
                // P0 GPC takes effect when the SM probe wakes the GPU from idle; short settle only.
                thread::sleep(self.settle_duration.min(Duration::from_millis(250)));
            }
            ClockDomain::None => {}
        }
    }

    fn probe_hbm(&mut self, gpu: &DiscoveredGpu, ndiv: u16, multi_gv100: bool) -> ProbeOutcome {
        self.run_probe_domain(gpu, ndiv, ClockDomain::Hbm, multi_gv100)
    }

    fn probe_gpc(&mut self, gpu: &DiscoveredGpu, ndiv: u16, multi_gv100: bool) -> ProbeOutcome {
        self.run_probe_domain(gpu, ndiv, ClockDomain::Gpc, multi_gv100)
    }

    fn nvml_max_sm_clock_mhz(&self, gpu: &DiscoveredGpu) -> Option<u32> {
        bench::read_max_sm_clock_mhz(&gpu.bdf)
    }
}

fn probe_busy_guard(
    proc_root: &Path,
    sys_pci: &Path,
    bdf: &str,
    minor: Option<u32>,
    my_pid: u32,
) -> bool {
    minor.is_none_or(|m| is_gpu_open_by_other_process(proc_root, m, my_pid))
        || read_hwmon_sample(sys_pci, bdf)
            .temp_c
            .is_none_or(|t| t >= MAX_PROBE_TEMP_C)
}

impl LinuxBackend {
    fn run_probe_domain(
        &mut self,
        gpu: &DiscoveredGpu,
        ndiv: u16,
        domain: ClockDomain,
        multi_gv100: bool,
    ) -> ProbeOutcome {
        if self.dry_run {
            return ProbeOutcome::Passed { metric: 0.0 };
        }
        // Do NOT discard kmsg here: faults emitted during `settle_clock_change` (such as PLL
        // lock failures) must be seen by `check_gpu_fault`.
        let sys_pci = self.sys_pci_root.clone();
        let proc_root = self.proc_root.clone();
        let minor = gpu.minor;
        let my_pid = self.my_pid;
        let bdf = gpu.bdf.clone();
        let clk_sys_pci = self.sys_pci_root.clone();
        let clk_bdf = gpu.bdf.clone();
        let is_busy = || probe_busy_guard(&proc_root, &sys_pci, &bdf, minor, my_pid);
        // The memory clock after the settle: an unnamed backoff only counts for this card if the
        // card was running the probed rung before it dropped.
        let settled_mem_mhz = match domain {
            ClockDomain::Hbm => self.read_hwmon(&gpu.bdf).mem_clock_mhz,
            ClockDomain::Gpc | ClockDomain::None => None,
        };
        match domain {
            ClockDomain::Hbm => bench::run_hbm_probe(
                &bdf,
                self.hbm_probe_duration,
                gpu.family.hbm_ndiv_to_mhz(ndiv),
                HBM_CLOCK_TOL_MHZ,
                is_busy,
                || {
                    self.check_probe_fault(
                        &bdf,
                        ClockDomain::Hbm,
                        multi_gv100,
                        Some((gpu, ndiv, settled_mem_mhz)),
                    )
                },
                || read_hwmon_sample(&clk_sys_pci, &clk_bdf).mem_clock_mhz,
            ),
            ClockDomain::Gpc => bench::run_sm_probe(
                &bdf,
                self.sm_probe_duration,
                gpu.family.gpc_ndiv_to_mhz(ndiv),
                GPC_CLOCK_TOL_MHZ,
                is_busy,
                || {
                    self.check_probe_fault(
                        &bdf,
                        ClockDomain::Gpc,
                        multi_gv100,
                        Some((gpu, ndiv, None)),
                    )
                },
                || read_hwmon_sample(&clk_sys_pci, &clk_bdf).gpc_clock_mhz,
            ),
            ClockDomain::None => ProbeOutcome::Unavailable,
        }
    }
}

/// Summary of actions taken by an apply / calibrate / watch cycle.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunReport {
    pub reconciled_crashes: usize,
    pub applied_gpus: usize,
    pub calibrated_gpus: usize,
    pub skipped_busy: usize,
    pub demotions: usize,
    /// Hardware IDs whose calibration ended without a verdict (clock not confirmed, probe setup
    /// error, timeout, or CUDA unavailable). `watch` backs off before trying them again.
    pub deferred: Vec<String>,
}

fn save_if_enabled(store: &ProfileStore, state_path: Option<&Path>) -> io::Result<()> {
    if let Some(p) = state_path {
        store.save_atomic(p)?;
    }
    Ok(())
}

fn save_if_enabled_classified(
    store: &ProfileStore,
    state_path: Option<&Path>,
) -> Result<(), SaveAtomicError> {
    if let Some(p) = state_path {
        store.save_atomic_classified(p)?;
    }
    Ok(())
}

/// Applies `target` (`RestoreTarget::Set(v)` preserves explicit `0`, `RestoreTarget::Remove`
/// deletes the exact BDF entry) into `param`, preserving all other entries and skipping no-op
/// writes unless `force_write`.
fn update_single_gpu_param_classified<B: TuneBackend>(
    backend: &mut B,
    param: &str,
    bdf: &str,
    target: RestoreTarget,
    force_write: bool,
) -> Result<(), SysfsWriteError> {
    let mut map = backend
        .read_sysfs_map(param)
        .map_err(SysfsWriteError::rejected)?;
    let before = map.clone();
    match target {
        RestoreTarget::Set(v) => map.set_exact(bdf, v).map_err(SysfsWriteError::rejected)?,
        RestoreTarget::Remove => {
            map.remove_exact(bdf);
        }
    }
    if !force_write && map == before {
        return Ok(());
    }
    backend.write_sysfs_map(param, &map)
}

fn update_single_gpu_param<B: TuneBackend>(
    backend: &mut B,
    param: &str,
    bdf: &str,
    target: RestoreTarget,
    force_write: bool,
) -> io::Result<()> {
    update_single_gpu_param_classified(backend, param, bdf, target, force_write)
        .map_err(|e| e.io_error)
}

fn restore_target_from_opt(val: Option<u16>) -> RestoreTarget {
    match val {
        Some(v) => RestoreTarget::Set(v),
        None => RestoreTarget::Remove,
    }
}

/// Reconciles any crash breadcrumbs left from an interrupted probe, retries pending restores,
/// retires stale BDF map entries when a profiled card moved slots, updates metadata for GPUs
/// with stable hardware identity, and applies saved per-GPU ceilings without overriding driver
/// autonomous HBM backoff.
pub fn reconcile_and_apply<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    state_path: Option<&Path>,
) -> io::Result<RunReport> {
    reconcile_and_apply_filtered(backend, store, state_path, None)
}

/// Same as [`reconcile_and_apply`], scoped strictly to `filter_gpu` when provided so a single-GPU
/// `calibrate --gpu` / `watch --gpu` invocation never alters other GPUs' profiles or sysfs entries.
pub fn reconcile_and_apply_filtered<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    state_path: Option<&Path>,
    filter_gpu: Option<&str>,
) -> io::Result<RunReport> {
    let mut report = RunReport::default();
    let gpus = backend.discover_gpus();
    let overrides = backend.manual_overrides();
    let pmu_volt = backend.v100_pmu_volt_enabled();

    let mut dirty = false;
    for prof in store.profiles.values_mut() {
        if !matches_profile_filter(prof, &gpus, filter_gpu) {
            continue;
        }
        if prof.reconcile_crash_breadcrumb(pmu_volt) {
            report.reconciled_crashes += 1;
            dirty = true;
            eprintln!(
                "nvdriver-tune: recovered crash breadcrumb for {} (status={}, hbm_ndiv={}, gpc_ndiv={})",
                prof.id,
                prof.status.as_str(),
                prof.hbm_ndiv,
                prof.gpc_ndiv
            );
        }
    }

    // Persist old BDFs durably in `pending_retire_bdfs` (appending, never overwriting unfinished
    // retirements across repeated moves) so retries still retire every stale entry.
    for gpu in &gpus {
        if !matches_gpu_filter(gpu, filter_gpu) {
            continue;
        }
        // Never persist or restore silicon profiles keyed solely by PCI slot (`bdf:...`).
        if !gpu.has_stable_identity() {
            continue;
        }
        let dsn_key = gpu.dsn.map(|d| format!("dsn:{d:016x}"));
        let rejected: Vec<(u16, u16)> = gpu.uuid.as_deref().map_or_else(Vec::new, |uuid| {
            store
                .profiles
                .values()
                .filter(|p| {
                    p.id != gpu.id
                        && p.uuid.as_deref() == Some(uuid)
                        && profile_may_be_card(p, dsn_key.as_deref(), &store.profiles)
                })
                .map(|p| (p.hbm_min_bad_ndiv, p.gpc_min_bad_ndiv))
                .collect()
        });
        let entry = store.profiles.entry(gpu.id.clone()).or_insert_with(|| {
            dirty = true;
            GpuProfile::new_for_gpu(gpu)
        });
        if merge_rejected_rungs(entry, &rejected) {
            dirty = true;
        }
        if entry.last_bdf != gpu.bdf || entry.pci_device != gpu.pci_device {
            if !entry.last_bdf.is_empty()
                && entry.last_bdf != gpu.bdf
                && !entry
                    .pending_retire_bdfs
                    .iter()
                    .any(|b| b == &entry.last_bdf)
            {
                entry.pending_retire_bdfs.push(entry.last_bdf.clone());
            }
            // If card moved back into a BDF that was pending retirement, cancel that retirement.
            entry.pending_retire_bdfs.retain(|b| b != &gpu.bdf);
            entry.touch_metadata(gpu);
            dirty = true;
        }
    }

    if dirty {
        save_if_enabled(store, state_path)?;
    }

    let (applied, synced_dirty) = apply_profiles_to_sysfs_inner(
        backend, store, &gpus, &overrides, pmu_volt, state_path, filter_gpu,
    )?;
    if synced_dirty {
        save_if_enabled(store, state_path)?;
    }
    report.applied_gpus = applied;
    Ok(report)
}

/// Whether saved profile `p` can be the card whose DSN key is `dsn_key` (`None` when the card
/// reports no DSN). A UUID alone does not prove that two profiles are one card: a profile keyed by
/// another DSN is another card's silicon, even when both report the same UUID. For a card without
/// a DSN, a DSN-keyed profile is only its own when it is the single DSN-keyed profile saved under
/// that UUID: two of them mean the UUID was shared by two cards, so it proves nothing about either.
fn profile_may_be_card(
    p: &GpuProfile,
    dsn_key: Option<&str>,
    profiles: &BTreeMap<String, GpuProfile>,
) -> bool {
    if !p.id.starts_with("dsn:") {
        return true;
    }
    match dsn_key {
        Some(key) => p.id == key,
        None => !uuid_saved_under_several_dsns(profiles, p.uuid.as_deref()),
    }
}

/// True when saved profiles keyed by two or more different DSNs record `uuid`.
fn uuid_saved_under_several_dsns(
    profiles: &BTreeMap<String, GpuProfile>,
    uuid: Option<&str>,
) -> bool {
    let Some(uuid) = uuid else {
        return false;
    };
    profiles
        .values()
        .filter(|p| p.id.starts_with("dsn:") && p.uuid.as_deref() == Some(uuid))
        .nth(1)
        .is_some()
}

/// One physical card can have saved profiles under two keys: its DSN, and its UUID after the
/// DSN turned out to be shared (`gpu::drop_colliding_identities`), or back again. Every rung any
/// of them rejected stays rejected for the key in use (`record_bad_*` only lowers the limit), and
/// a saved ceiling those rejections now forbid is dropped, so the card recalibrates below them
/// instead of running a rung that already failed on it. Ceilings are never copied between keys.
/// Returns true when `entry` changed.
fn merge_rejected_rungs(entry: &mut GpuProfile, rejected: &[(u16, u16)]) -> bool {
    let before = entry.clone();
    for &(hbm_bad, gpc_bad) in rejected {
        entry.record_bad_hbm(hbm_bad);
        entry.record_bad_gpc(gpc_bad);
    }
    let mut dropped_ceiling = false;
    // The pending restore makes the apply pass remove the live map entry of the dropped rung.
    if entry.hbm_ndiv != 0 && !entry.is_hbm_allowed(entry.hbm_ndiv) {
        entry.hbm_ndiv = 0;
        entry.pending_restore_hbm = Some(RestoreTarget::Remove);
        dropped_ceiling = true;
    }
    if entry.gpc_ndiv != 0 && !entry.is_gpc_allowed(entry.gpc_ndiv) {
        entry.gpc_ndiv = 0;
        entry.pending_restore_gpc = Some(RestoreTarget::Remove);
        dropped_ceiling = true;
    }
    if dropped_ceiling && entry.status == ProfileStatus::Calibrated {
        entry.status = ProfileStatus::Unprofiled;
    }
    *entry != before
}

/// Writes active saved ceilings of currently discovered GPUs with stable hardware identity into
/// the corresponding sysfs `*_ndiv_map` parameters while:
/// - Respecting manual `/etc/modprobe.d` overrides (including domainless wildcards & `gpc=0`).
/// - Skipping GPUs without stable identity (`bdf:...`) or live-calibration support (GP100/GA100).
/// - Durably retiring stale BDF entries from moved cards per domain so an unprofiled successor never inherits them.
/// - Detecting autonomous driver HBM backoff (live clock < already-submitted map ceiling),
///   persisting the downward sync BEFORE writing sysfs and re-checking live clock before write.
/// - Tracking pending sysfs synchronization per clock domain (`pending_sync_hbm` / `pending_sync_gpc`).
/// - Skipping no-op map writes so `v100_hbm_ndiv_map_gen` is not bumped unnecessarily.
pub fn apply_profiles_to_sysfs<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    gpus: &[DiscoveredGpu],
    overrides: &ManualOverrides,
    pmu_volt_enabled: bool,
) -> io::Result<()> {
    let _ = apply_profiles_to_sysfs_inner(
        backend,
        store,
        gpus,
        overrides,
        pmu_volt_enabled,
        None,
        None,
    )?;
    Ok(())
}

fn cap_gpc_ndiv(family: GpuFamily, ndiv: u16, pmu_volt_enabled: bool) -> u16 {
    if !pmu_volt_enabled {
        ndiv.min(family.safe_gpc_ndiv())
    } else {
        ndiv
    }
}

fn effective_hbm_restore(prof: &GpuProfile, restore_target: RestoreTarget) -> RestoreTarget {
    match restore_target {
        RestoreTarget::Set(v) if v > 0 && !prof.is_hbm_allowed(v) => {
            if prof.hbm_ndiv > 0 && prof.is_hbm_allowed(prof.hbm_ndiv) {
                RestoreTarget::Set(prof.hbm_ndiv)
            } else {
                RestoreTarget::Remove
            }
        }
        other => other,
    }
}

fn effective_gpc_restore(
    prof: &GpuProfile,
    family: GpuFamily,
    restore_target: RestoreTarget,
    pmu_volt_enabled: bool,
) -> RestoreTarget {
    match restore_target {
        RestoreTarget::Set(v) if v > 0 && !prof.is_gpc_allowed(v) => {
            if prof.gpc_ndiv > 0 && prof.is_gpc_allowed(prof.gpc_ndiv) {
                RestoreTarget::Set(cap_gpc_ndiv(family, prof.gpc_ndiv, pmu_volt_enabled))
            } else {
                RestoreTarget::Remove
            }
        }
        RestoreTarget::Set(v) if v > 0 => {
            RestoreTarget::Set(cap_gpc_ndiv(family, v, pmu_volt_enabled))
        }
        other => other,
    }
}

fn expected_gpu_map_value(
    prof: &GpuProfile,
    family: GpuFamily,
    domain: ClockDomain,
    pmu_volt_enabled: bool,
) -> Option<u16> {
    match domain {
        ClockDomain::Hbm => {
            if let Some(rt) = prof.pending_restore_hbm {
                match effective_hbm_restore(prof, rt) {
                    RestoreTarget::Set(v) => Some(v),
                    RestoreTarget::Remove => None,
                }
            } else if prof.hbm_ndiv != 0 {
                Some(prof.hbm_ndiv)
            } else {
                None
            }
        }
        ClockDomain::Gpc => {
            if let Some(rt) = prof.pending_restore_gpc {
                match effective_gpc_restore(prof, family, rt, pmu_volt_enabled) {
                    RestoreTarget::Set(v) => Some(v),
                    RestoreTarget::Remove => None,
                }
            } else if prof.gpc_ndiv != 0 {
                Some(cap_gpc_ndiv(family, prof.gpc_ndiv, pmu_volt_enabled))
            } else {
                None
            }
        }
        ClockDomain::None => None,
    }
}

/// Returns the discovered GPU other than `owner_id` (if any) currently occupying
/// `canonical_bdf` that holds an active persisted override in the same kernel map parameter.
fn successor_owner_for_slot<'a>(
    gpus: &'a [DiscoveredGpu],
    store: &ProfileStore,
    owner_id: Option<&str>,
    family: GpuFamily,
    canonical_bdf: &str,
    domain: ClockDomain,
) -> Option<&'a DiscoveredGpu> {
    gpus.iter().find(|g| {
        g.bdf == canonical_bdf
            && owner_id != Some(g.id.as_str())
            && g.has_stable_identity()
            && match domain {
                ClockDomain::Hbm => {
                    g.family.hbm_map_param() == family.hbm_map_param()
                        && store
                            .profiles
                            .get(&g.id)
                            .is_some_and(|p| p.hbm_ndiv != 0 || p.pending_restore_hbm.is_some())
                }
                ClockDomain::Gpc => {
                    g.family.gpc_map_param() == family.gpc_map_param()
                        && store
                            .profiles
                            .get(&g.id)
                            .is_some_and(|p| p.gpc_ndiv != 0 || p.pending_restore_gpc.is_some())
                }
                ClockDomain::None => false,
            }
    })
}

fn can_force_write_hbm(filter_gpu: Option<&str>, map: &BdfClockMap, bdf: &str) -> bool {
    filter_gpu.is_none() || map.entries.iter().all(|(sel, _)| sel.is_exact_bdf(bdf))
}

fn matches_pending_reset_filter(
    entry: &PendingReset,
    gpus: &[DiscoveredGpu],
    filter: Option<&str>,
) -> bool {
    let Some(f) = filter else {
        return true;
    };
    let canonical = normalize_bdf(&entry.bdf);
    let canonical_filter_id = canonicalize_hardware_id(f);
    entry.gpu_ids.iter().any(|id| {
        id.eq_ignore_ascii_case(f)
            || canonical_filter_id
                .as_deref()
                .is_some_and(|cid| id.eq_ignore_ascii_case(cid))
    }) || canonical
        .as_deref()
        .is_some_and(|b| normalize_bdf(f).as_deref() == Some(b))
        || canonical.as_deref().is_some_and(|b| {
            gpus.iter()
                .any(|g| g.bdf == b && matches_gpu_filter(g, Some(f)))
        })
}

#[allow(clippy::too_many_arguments)]
fn apply_profiles_to_sysfs_inner<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    gpus: &[DiscoveredGpu],
    overrides: &ManualOverrides,
    pmu_volt_enabled: bool,
    state_path: Option<&Path>,
    filter_gpu: Option<&str>,
) -> io::Result<(usize, bool)> {
    let mut initial_maps: BTreeMap<&'static str, BdfClockMap> = BTreeMap::new();
    let mut pending_maps: BTreeMap<&'static str, BdfClockMap> = BTreeMap::new();
    let mut force_write_params: BTreeSet<&'static str> = BTreeSet::new();
    let mut applied = 0usize;
    let mut store_dirty = false;
    let mut pre_write_dirty = false;
    #[derive(Clone, Copy)]
    enum ConfirmHbmPostCommit {
        None,
        Clear,
        Stamp { pre_baseline_ndiv: u16 },
    }
    struct ClearedMarkers {
        gpu_id: String,
        gpu_bdf: String,
        gpu_family: GpuFamily,
        clear_hbm_restore: bool,
        clear_gpc_restore: bool,
        clear_sync_hbm: bool,
        clear_sync_gpc: bool,
        confirm_hbm: ConfirmHbmPostCommit,
        hbm_param: Option<&'static str>,
        gpc_param: Option<&'static str>,
    }
    let mut cleared_markers: Vec<ClearedMarkers> = Vec::new();
    // Autonomous backoff sync targets to re-check against live clock BEFORE mutating `pending_maps`.
    let mut backoff_sync_rechecks: Vec<(String, String, &'static str, u16, GpuFamily)> = Vec::new();

    let load_map = |param: &'static str,
                    initial: &mut BTreeMap<&'static str, BdfClockMap>,
                    pending: &mut BTreeMap<&'static str, BdfClockMap>,
                    backend: &B|
     -> io::Result<()> {
        if !pending.contains_key(param) {
            let cur = backend.read_sysfs_map(param)?;
            initial.insert(param, cur.clone());
            pending.insert(param, cur);
        }
        Ok(())
    };

    let stage_retire_domain = |owner_id: Option<&str>,
                               family: GpuFamily,
                               canonical_bdf: &str,
                               domain: ClockDomain,
                               initial: &mut BTreeMap<&'static str, BdfClockMap>,
                               pending: &mut BTreeMap<&'static str, BdfClockMap>,
                               store: &ProfileStore|
     -> io::Result<()> {
        let (global_param, map_param) = match domain {
            ClockDomain::Hbm => (family.hbm_global_param(), family.hbm_map_param()),
            ClockDomain::Gpc => (Some("v100_p0_gpc_ndiv"), family.gpc_map_param()),
            ClockDomain::None => return Ok(()),
        };
        let Some(param) = map_param else {
            return Ok(());
        };
        if overrides.is_locked(global_param, Some(param), canonical_bdf) {
            return Ok(());
        }
        load_map(param, initial, pending, backend)?;
        if successor_owner_for_slot(gpus, store, owner_id, family, canonical_bdf, domain).is_some()
        {
            // Keep the successor's slot untouched here; completion is verified AFTER step 2,
            // HBM recheck, and step 3 commit so deferred successor writes keep the intent alive.
            return Ok(());
        }
        if let Some(map) = pending.get_mut(param) {
            map.remove_exact(canonical_bdf);
        }
        Ok(())
    };

    // 1a. Stage removal of durable `pending_retire_bdfs` entries per domain.
    let retire_targets: Vec<(String, GpuFamily, String)> = store
        .profiles
        .values()
        .filter(|p| matches_profile_filter(p, gpus, filter_gpu))
        .flat_map(|p| {
            p.pending_retire_bdfs
                .iter()
                .map(move |old| (p.id.clone(), p.family, old.clone()))
        })
        .collect();
    for (id, family, raw_old_bdf) in &retire_targets {
        if let Some(old_bdf) = normalize_bdf(raw_old_bdf) {
            for domain in [ClockDomain::Hbm, ClockDomain::Gpc] {
                stage_retire_domain(
                    Some(id.as_str()),
                    *family,
                    &old_bdf,
                    domain,
                    &mut initial_maps,
                    &mut pending_maps,
                    store,
                )?;
            }
        }
    }

    // 1b. Stage removal of any durable `pending_reset_bdfs` left by an interrupted/failed `reset`.
    let pending_resets: Vec<PendingReset> = store.pending_reset_bdfs.clone();
    let mut reset_candidates: Vec<PendingReset> = Vec::new();
    for entry in &pending_resets {
        let Some(reset_bdf) = normalize_bdf(&entry.bdf) else {
            reset_candidates.push(entry.clone());
            continue;
        };
        if !matches_pending_reset_filter(entry, gpus, filter_gpu) {
            continue;
        }
        reset_candidates.push(entry.clone());
        for domain in [ClockDomain::Hbm, ClockDomain::Gpc] {
            stage_retire_domain(
                None,
                entry.family,
                &reset_bdf,
                domain,
                &mut initial_maps,
                &mut pending_maps,
                store,
            )?;
        }
    }

    // 2. Apply pending restores and verified saved ceilings for discovered GPUs.
    for gpu in gpus {
        if !matches_gpu_filter(gpu, filter_gpu) {
            continue;
        }
        if !gpu.has_stable_identity() || !gpu.family.supports_live_calibration() {
            continue;
        }
        let Some(prof) = store.profiles.get_mut(&gpu.id) else {
            continue;
        };
        if !prof.has_stable_identity() {
            continue;
        }

        let mut clear_hbm_restore = false;
        let mut clear_gpc_restore = false;
        let mut clear_sync_hbm = false;
        let mut clear_sync_gpc = false;
        let mut confirm_hbm = ConfirmHbmPostCommit::None;
        let mut gpu_applied = false;

        if let Some(hbm_param) = gpu.family.hbm_map_param() {
            if !overrides.is_locked(gpu.family.hbm_global_param(), Some(hbm_param), &gpu.bdf) {
                if let Some(restore_target) = prof.pending_restore_hbm {
                    // Revalidate pending restore target against the post-recovery blacklist so
                    // crash recovery never reinstates a now-blacklisted rung (preserving Set(0)).
                    let effective_restore = effective_hbm_restore(prof, restore_target);
                    load_map(hbm_param, &mut initial_maps, &mut pending_maps, backend)?;
                    let map = pending_maps.get_mut(hbm_param).expect("loaded above");
                    match effective_restore {
                        RestoreTarget::Remove => {
                            map.remove_exact(&gpu.bdf);
                            if prof.pending_confirm_hbm {
                                confirm_hbm = ConfirmHbmPostCommit::Clear;
                            }
                        }
                        RestoreTarget::Set(v) => {
                            map.set_exact(&gpu.bdf, v)?;
                            if prof.pending_confirm_hbm {
                                if v == 0 {
                                    confirm_hbm = ConfirmHbmPostCommit::Clear;
                                } else {
                                    let pre_baseline_ndiv = backend
                                        .read_hwmon(&gpu.bdf)
                                        .mem_clock_mhz
                                        .and_then(|mhz| {
                                            gpu.family.hbm_rung_for_mhz(mhz, HBM_CLOCK_TOL_MHZ)
                                        })
                                        .unwrap_or(0);
                                    confirm_hbm = ConfirmHbmPostCommit::Stamp { pre_baseline_ndiv };
                                }
                            }
                        }
                    }
                    // Never force a rewrite of an identical shared HBM map during a filtered
                    // single-GPU run when other GPUs have entries in the map, as writing the
                    // identical map bumps `v100_hbm_ndiv_map_gen` for unselected GPUs too.
                    if can_force_write_hbm(filter_gpu, map, &gpu.bdf) {
                        force_write_params.insert(hbm_param);
                    }
                    clear_hbm_restore = true;
                    if prof.pending_sync_hbm {
                        clear_sync_hbm = true;
                    }
                    gpu_applied = true;
                } else if prof.hbm_ndiv != 0 {
                    load_map(hbm_param, &mut initial_maps, &mut pending_maps, backend)?;
                    let cur_effective = initial_maps
                        .get(hbm_param)
                        .and_then(|m| m.effective_value(&gpu.bdf));
                    // Detect autonomous driver backoff when the kernel's effective sysfs map
                    // entry (last matching selector, matching `hbm_clock.rs`) is at or above
                    // `prof.hbm_ndiv`. While `pending_confirm_hbm` is active (crash recovery
                    // stepped down to an untested rung), require two-sided confirmation before
                    // clearing protection, and end protection to allow backoff only when the
                    // live clock moved off this boot's baseline to a rung below target.
                    let mut observed_backoff = false;
                    let mut allow_backoff_check = !prof.pending_confirm_hbm;
                    let mut sampled_live_mhz: Option<u32> = None;
                    if prof.pending_confirm_hbm {
                        sampled_live_mhz = backend.read_hwmon(&gpu.bdf).mem_clock_mhz;
                        if let Some(live_mhz) = sampled_live_mhz {
                            if hbm_clock_matches_target(gpu.family, live_mhz, prof.hbm_ndiv) {
                                prof.clear_pending_confirm_hbm();
                                store_dirty = true;
                            } else if cur_effective == Some(prof.hbm_ndiv) {
                                let expected = gpu.family.hbm_ndiv_to_mhz(prof.hbm_ndiv);
                                if (live_mhz as f32) < expected - HBM_CLOCK_TOL_MHZ {
                                    let live_rung =
                                        gpu.family.hbm_rung_for_mhz(live_mhz, HBM_CLOCK_TOL_MHZ);
                                    let cur_boot = backend.current_boot_id();
                                    if prof.pending_confirm_hbm_same_boot(cur_boot.as_deref()) {
                                        // Only treat a same-boot live clock below target as
                                        // backoff of `prof.hbm_ndiv` when it rose strictly above
                                        // the recorded baseline (`baseline < live < target`, e.g.
                                        // stock 65 -> driver applied 78 -> backed off to 74). A
                                        // drop below `baseline` (e.g. 74 -> 65 DBE cancellation
                                        // or 82 -> 65 before 78 ran) cannot be attributed to
                                        // `prof.hbm_ndiv`, so lower the baseline without
                                        // blacklisting `prof.hbm_ndiv`.
                                        let climbed_then_backed_off = prof
                                            .pending_confirm_hbm_baseline
                                            != 0
                                            && prof.pending_confirm_hbm_baseline < prof.hbm_ndiv
                                            && live_rung.is_some_and(|r| {
                                                r > prof.pending_confirm_hbm_baseline
                                                    && r < prof.hbm_ndiv
                                            });
                                        if climbed_then_backed_off {
                                            prof.clear_pending_confirm_hbm();
                                            store_dirty = true;
                                            allow_backoff_check = true;
                                        } else if let Some(rung) = live_rung {
                                            if prof.pending_confirm_hbm_baseline == 0
                                                || rung < prof.pending_confirm_hbm_baseline
                                            {
                                                prof.pending_confirm_hbm_baseline = rung;
                                                store_dirty = true;
                                            }
                                        }
                                    } else if cur_boot.as_deref().is_some_and(|b| !b.is_empty()) {
                                        // Never compare against a previous boot's baseline (e.g.
                                        // an interrupted apply after reboot); record this boot's
                                        // observed baseline without demoting.
                                        prof.stamp_pending_confirm_hbm(
                                            live_rung.unwrap_or(0),
                                            cur_boot,
                                        );
                                        store_dirty = true;
                                    }
                                }
                            }
                        }
                    }
                    if allow_backoff_check
                        && cur_effective.is_some_and(|cur| {
                            cur == prof.hbm_ndiv || (prof.pending_sync_hbm && cur >= prof.hbm_ndiv)
                        })
                    {
                        let live_mhz_opt =
                            sampled_live_mhz.or_else(|| backend.read_hwmon(&gpu.bdf).mem_clock_mhz);
                        if let Some(live_mhz) = live_mhz_opt {
                            let expected = gpu.family.hbm_ndiv_to_mhz(prof.hbm_ndiv);
                            if (live_mhz as f32) < expected - HBM_CLOCK_TOL_MHZ {
                                observed_backoff = true;
                                if let Some(live_rung) =
                                    gpu.family.hbm_rung_for_mhz(live_mhz, HBM_CLOCK_TOL_MHZ)
                                {
                                    if live_rung < prof.hbm_ndiv {
                                        let old = prof.hbm_ndiv;
                                        if let Some(next) =
                                            prof.demote_hbm(Some(old), Some(live_rung))
                                        {
                                            eprintln!(
                                                "nvdriver-tune: detected autonomous driver HBM backoff on {} ({old} -> {next}, live {live_mhz} MHz); syncing profile downward",
                                                gpu.bdf
                                            );
                                            prof.pending_sync_hbm = true;
                                            pre_write_dirty = true;
                                            store_dirty = true;
                                            clear_sync_hbm = true;
                                            if next == 0 {
                                                let map = pending_maps
                                                    .get_mut(hbm_param)
                                                    .expect("loaded above");
                                                map.remove_exact(&gpu.bdf);
                                            } else {
                                                // Defer staging `set_exact` until AFTER the
                                                // post-save live-clock recheck so a deferred write
                                                // preserves original selector order & precedence.
                                                backoff_sync_rechecks.push((
                                                    gpu.id.clone(),
                                                    gpu.bdf.clone(),
                                                    hbm_param,
                                                    next,
                                                    gpu.family,
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if !observed_backoff {
                        let map = pending_maps.get_mut(hbm_param).expect("loaded above");
                        map.set_exact(&gpu.bdf, prof.hbm_ndiv)?;
                        if prof.pending_confirm_hbm && cur_effective != Some(prof.hbm_ndiv) {
                            let pre_baseline_ndiv = sampled_live_mhz
                                .and_then(|mhz| gpu.family.hbm_rung_for_mhz(mhz, HBM_CLOCK_TOL_MHZ))
                                .unwrap_or(0);
                            confirm_hbm = ConfirmHbmPostCommit::Stamp { pre_baseline_ndiv };
                        }
                        if prof.pending_sync_hbm {
                            if can_force_write_hbm(filter_gpu, map, &gpu.bdf) {
                                force_write_params.insert(hbm_param);
                            }
                            clear_sync_hbm = true;
                        }
                        gpu_applied = true;
                    }
                }
            }
        }

        if let Some(gpc_param) = gpu.family.gpc_map_param() {
            if !overrides.is_locked(Some("v100_p0_gpc_ndiv"), Some(gpc_param), &gpu.bdf) {
                if let Some(restore_target) = prof.pending_restore_gpc {
                    let effective_restore =
                        effective_gpc_restore(prof, gpu.family, restore_target, pmu_volt_enabled);
                    load_map(gpc_param, &mut initial_maps, &mut pending_maps, backend)?;
                    let map = pending_maps.get_mut(gpc_param).expect("loaded above");
                    match effective_restore {
                        RestoreTarget::Remove => {
                            map.remove_exact(&gpu.bdf);
                        }
                        RestoreTarget::Set(v) => {
                            map.set_exact(&gpu.bdf, v)?;
                        }
                    }
                    force_write_params.insert(gpc_param);
                    clear_gpc_restore = true;
                    if prof.pending_sync_gpc {
                        clear_sync_gpc = true;
                    }
                    gpu_applied = true;
                } else if prof.gpc_ndiv != 0 {
                    let capped = cap_gpc_ndiv(gpu.family, prof.gpc_ndiv, pmu_volt_enabled);
                    load_map(gpc_param, &mut initial_maps, &mut pending_maps, backend)?;
                    let map = pending_maps.get_mut(gpc_param).expect("loaded above");
                    map.set_exact(&gpu.bdf, capped)?;
                    if prof.pending_sync_gpc {
                        force_write_params.insert(gpc_param);
                        clear_sync_gpc = true;
                    }
                    gpu_applied = true;
                }
            }
        }

        if gpu_applied {
            applied += 1;
        }
        if clear_hbm_restore
            || clear_gpc_restore
            || clear_sync_hbm
            || clear_sync_gpc
            || !matches!(confirm_hbm, ConfirmHbmPostCommit::None)
        {
            cleared_markers.push(ClearedMarkers {
                gpu_id: gpu.id.clone(),
                gpu_bdf: gpu.bdf.clone(),
                gpu_family: gpu.family,
                clear_hbm_restore,
                clear_gpc_restore,
                clear_sync_hbm,
                clear_sync_gpc,
                confirm_hbm,
                hbm_param: gpu.family.hbm_map_param(),
                gpc_param: gpu.family.gpc_map_param(),
            });
        }
    }

    // Persist any detected autonomous backoff demotion BEFORE changing the live sysfs map, so
    // an interruption or failed save cannot leave a lower map with a stale higher profile.
    if pre_write_dirty {
        save_if_enabled(store, state_path)?;
    }

    // Re-check live HBM clock BEFORE staging an autonomous-backoff sync write: if the driver
    // backed off even further while we were saving, leave the BDF's original entries untouched
    // (preserving selector order and wildcard precedence) and keep `pending_sync_hbm` active.
    let mut deferred_hbm_params: BTreeSet<&'static str> = BTreeSet::new();
    for (gpu_id, bdf, param, next_ndiv, family) in &backoff_sync_rechecks {
        let stepped_lower = backend
            .read_hwmon(bdf)
            .mem_clock_mhz
            .is_some_and(|live_mhz| {
                let planned_mhz = family.hbm_ndiv_to_mhz(*next_ndiv);
                (live_mhz as f32) < planned_mhz - HBM_CLOCK_TOL_MHZ
            });
        if stepped_lower {
            deferred_hbm_params.insert(*param);
            for m in &mut cleared_markers {
                if m.gpu_id == *gpu_id {
                    m.clear_sync_hbm = false;
                }
            }
        } else if let Some(pending) = pending_maps.get_mut(param) {
            pending.set_exact(bdf, *next_ndiv)?;
        }
    }

    // 3. Commit only maps that actually changed (or have a pending sync/restore).
    // When any GPU on a shared HBM map deferred its backoff update, suppress identical forced
    // rewrites on that map so the kernel does not treat the generation bump as a fresh explicit
    // request for the deferred GPU, and retain the HBM sync/restore markers that depended on it.
    // Record per-parameter success/failure so a later map write failure (e.g. GPC) still
    // acknowledges an already-committed map (e.g. HBM) without clearing the failed map's markers.
    let mut committed_params: BTreeSet<&'static str> = BTreeSet::new();
    let mut failed_params: BTreeSet<&'static str> = BTreeSet::new();
    let mut first_write_err: Option<io::Error> = None;
    for (param, map) in &pending_maps {
        let unchanged = initial_maps.get(param).is_some_and(|orig| orig == map);
        if unchanged && (!force_write_params.contains(param) || deferred_hbm_params.contains(param))
        {
            if force_write_params.contains(param) && deferred_hbm_params.contains(param) {
                for m in &mut cleared_markers {
                    if m.hbm_param == Some(*param) {
                        m.clear_hbm_restore = false;
                        m.clear_sync_hbm = false;
                    }
                }
            }
            continue;
        }
        match backend.write_sysfs_map(param, map) {
            Ok(()) => {
                committed_params.insert(param);
            }
            Err(e) => {
                failed_params.insert(param);
                if first_write_err.is_none() {
                    first_write_err = Some(e.io_error);
                }
            }
        }
    }

    // Verify retirement and reset completion AFTER the HBM recheck and map commit so a deferred
    // successor replacement keeps the retirement/reset intent alive while the stale entry remains.
    let slot_retirement_done =
        |owner_id: Option<&str>, family: GpuFamily, canonical_bdf: &str, store: &ProfileStore| {
            for domain in [ClockDomain::Hbm, ClockDomain::Gpc] {
                let (global_param, map_param) = match domain {
                    ClockDomain::Hbm => (family.hbm_global_param(), family.hbm_map_param()),
                    ClockDomain::Gpc => (Some("v100_p0_gpc_ndiv"), family.gpc_map_param()),
                    ClockDomain::None => continue,
                };
                let Some(param) = map_param else {
                    continue;
                };
                if overrides.is_locked(global_param, Some(param), canonical_bdf) {
                    continue;
                }
                let final_map = if committed_params.contains(param) {
                    pending_maps.get(param)
                } else {
                    initial_maps.get(param)
                };
                let final_val = final_map.and_then(|m| m.exact_value(canonical_bdf));
                if let Some(succ) =
                    successor_owner_for_slot(gpus, store, owner_id, family, canonical_bdf, domain)
                {
                    let succ_expected = store.profiles.get(&succ.id).and_then(|p| {
                        expected_gpu_map_value(p, succ.family, domain, pmu_volt_enabled)
                    });
                    if !(final_val.is_none() || final_val == succ_expected) {
                        return false;
                    }
                } else if final_val.is_some() {
                    return false;
                }
            }
            true
        };

    // Only clear pending recovery/sync/retirement/reset markers AFTER ALL sysfs writes succeeded.
    for (id, family, raw_old_bdf) in retire_targets {
        let done = match normalize_bdf(&raw_old_bdf) {
            Some(old_bdf) => slot_retirement_done(Some(id.as_str()), family, &old_bdf, store),
            None => true,
        };
        if done {
            if let Some(prof) = store.profiles.get_mut(&id) {
                let before = prof.pending_retire_bdfs.len();
                prof.pending_retire_bdfs.retain(|b| b != &raw_old_bdf);
                if prof.pending_retire_bdfs.len() != before {
                    store_dirty = true;
                }
            }
        }
    }
    let mut reset_targets_done: Vec<PendingReset> = Vec::new();
    for entry in reset_candidates {
        let done = match normalize_bdf(&entry.bdf) {
            Some(reset_bdf) => slot_retirement_done(None, entry.family, &reset_bdf, store),
            None => true,
        };
        if done {
            reset_targets_done.push(entry);
        }
    }
    if !reset_targets_done.is_empty() {
        let before = store.pending_reset_bdfs.len();
        store
            .pending_reset_bdfs
            .retain(|item| !reset_targets_done.contains(item));
        if store.pending_reset_bdfs.len() != before {
            store_dirty = true;
        }
    }
    for m in cleared_markers {
        let hbm_ok = m.hbm_param.is_none_or(|p| !failed_params.contains(p));
        let gpc_ok = m.gpc_param.is_none_or(|p| !failed_params.contains(p));
        let hbm_write_info = m.hbm_param.map(|p| {
            let orig_map = initial_maps.get(p);
            let new_map = pending_maps.get(p);
            let orig_eff = orig_map.and_then(|map| map.effective_value(&m.gpu_bdf));
            let new_eff = new_map.and_then(|map| map.effective_value(&m.gpu_bdf));
            let committed = committed_params.contains(p);
            // If the raw map contained malformed tokens (e.g. `,garbage`) that `format_checked()`
            // stripped while keeping this GPU's effective entry identical, the kernel saw a hash
            // change rather than an explicit targeted write for this GPU. Keep restore/sync
            // retryable so the next pass (now on a clean map) delivers the targeted write.
            let stripped_malformed_only = committed
                && orig_eff == new_eff
                && orig_map.is_some_and(|o| o.has_malformed_tokens);
            // Mirror `HbmWriteTracker::observe`: only consider the committed map as targeting this
            // GPU when its effective entry changed OR the kernel's raw-map hash stayed identical.
            let targeted_gpu = committed
                && (orig_eff != new_eff
                    || orig_map.is_some_and(|o| {
                        new_map.is_some_and(|n| o.same_kernel_hbm_hash_for_bdf(n, &m.gpu_bdf))
                    }));
            (orig_eff, targeted_gpu, stripped_malformed_only)
        });
        let stripped_malformed_only = hbm_write_info.is_some_and(|(_, _, s)| s);
        if let Some(prof) = store.profiles.get_mut(&m.gpu_id) {
            if m.clear_hbm_restore && hbm_ok && !stripped_malformed_only {
                prof.pending_restore_hbm = None;
                store_dirty = true;
            }
            if m.clear_gpc_restore && gpc_ok {
                prof.pending_restore_gpc = None;
                store_dirty = true;
            }
            if m.clear_sync_hbm && hbm_ok && !stripped_malformed_only {
                prof.pending_sync_hbm = false;
                store_dirty = true;
            }
            if m.clear_sync_gpc && gpc_ok {
                prof.pending_sync_gpc = false;
                store_dirty = true;
            }
            if hbm_ok {
                match m.confirm_hbm {
                    ConfirmHbmPostCommit::None => {}
                    ConfirmHbmPostCommit::Clear => {
                        if m.clear_hbm_restore && !stripped_malformed_only {
                            prof.clear_pending_confirm_hbm();
                            store_dirty = true;
                        }
                    }
                    ConfirmHbmPostCommit::Stamp { pre_baseline_ndiv } => {
                        let (orig_eff, hbm_targeted_gpu) = hbm_write_info
                            .map_or((None, false), |(orig, targeted, _)| (orig, targeted));
                        if hbm_targeted_gpu {
                            let post_mhz = backend.read_hwmon(&m.gpu_bdf).mem_clock_mhz;
                            if post_mhz.is_some_and(|mhz| {
                                prof.hbm_ndiv != 0
                                    && hbm_clock_matches_target(m.gpu_family, mhz, prof.hbm_ndiv)
                            }) {
                                prof.clear_pending_confirm_hbm();
                            } else {
                                // Raise `pre_baseline_ndiv` to any lower pre-write effective
                                // request (`orig < target`, e.g. a previously queued 74) so a
                                // rise explainable by that pre-write request is never mistaken
                                // for backoff from `prof.hbm_ndiv`. Then keep the lower of
                                // `effective_pre` and `post_rung` so a fast `65 -> 78 -> 74`
                                // backoff before `post_mhz` keeps baseline 65 while a pre-write
                                // `82 -> 65` drop still re-baselines down to 65.
                                let effective_pre = match orig_eff {
                                    Some(orig) if orig < prof.hbm_ndiv => {
                                        pre_baseline_ndiv.max(orig)
                                    }
                                    _ => pre_baseline_ndiv,
                                };
                                let post_rung = post_mhz
                                    .and_then(|mhz| {
                                        m.gpu_family.hbm_rung_for_mhz(mhz, HBM_CLOCK_TOL_MHZ)
                                    })
                                    .unwrap_or(0);
                                let baseline_ndiv = match (effective_pre, post_rung) {
                                    (0, p) => p,
                                    (pre, 0) => pre,
                                    (pre, p) => pre.min(p),
                                };
                                prof.stamp_pending_confirm_hbm(
                                    baseline_ndiv,
                                    backend.current_boot_id(),
                                );
                            }
                            store_dirty = true;
                        }
                    }
                }
            }
        }
    }

    if let Some(err) = first_write_err {
        // Persist any partial progress (e.g. HBM succeeded before GPC failed) before returning
        // the write error so retry does not re-issue already-acknowledged map requests; if that
        // save also fails, report both errors.
        if store_dirty {
            if let Err(save_err) = save_if_enabled(store, state_path) {
                return Err(io::Error::new(
                    err.kind(),
                    format!(
                        "{err}; additionally failed to save partial sysfs acknowledgment: {save_err}"
                    ),
                ));
            }
        }
        return Err(err);
    }

    Ok((applied, store_dirty))
}

/// Removes retired GPU BDF entries from live sysfs `*_ndiv_map` parameters (e.g. during `reset`),
/// skipping admin-locked entries and ignoring `NotFound` when `nvidia_rs` is not loaded.
pub fn clear_sysfs_entries_for_profiles<B: TuneBackend>(
    backend: &mut B,
    removed: &[(GpuFamily, String)],
) -> io::Result<()> {
    let overrides = backend.manual_overrides();
    for (family, raw_bdf) in removed {
        let Some(bdf) = normalize_bdf(raw_bdf) else {
            continue;
        };
        if let Some(hbm_param) = family.hbm_map_param() {
            if !overrides.is_locked(family.hbm_global_param(), Some(hbm_param), &bdf) {
                match update_single_gpu_param(
                    backend,
                    hbm_param,
                    &bdf,
                    RestoreTarget::Remove,
                    false,
                ) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
        }
        if let Some(gpc_param) = family.gpc_map_param() {
            if !overrides.is_locked(Some("v100_p0_gpc_ndiv"), Some(gpc_param), &bdf) {
                match update_single_gpu_param(
                    backend,
                    gpc_param,
                    &bdf,
                    RestoreTarget::Remove,
                    false,
                ) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
        }
    }
    Ok(())
}

/// The discovered cards a `reset --gpu <target>` selects: those `matches_gpu_filter` matches, and a
/// card named by the UUID it reports (`uuid:GPU-...`) while discovery keys it by its DSN. Discovery
/// drops UUIDs two present cards share, so a reported UUID names one card. Only when no present card
/// matches that way, a card that reports no DSN is selected when its UUID is recorded by the one
/// DSN-keyed profile the target names (the card `reconcile` would merge that profile into). A
/// present card that reports the DSN itself wins, so a stale UUID in its profile cannot pull in
/// another card.
fn reset_selected_gpus(
    profiles: &BTreeMap<String, GpuProfile>,
    discovered: &[DiscoveredGpu],
    target: &str,
) -> Vec<DiscoveredGpu> {
    let canonical = canonicalize_hardware_id(target);
    let direct: Vec<DiscoveredGpu> = discovered
        .iter()
        .filter(|g| {
            matches_gpu_filter(g, Some(target))
                || canonical
                    .as_deref()
                    .is_some_and(|id| id.starts_with("uuid:") && g.matches_recorded_id(id))
        })
        .cloned()
        .collect();
    if !direct.is_empty() {
        return direct;
    }
    let named_dsn_uuids: Vec<&str> = profiles
        .values()
        .filter(|p| p.id.starts_with("dsn:") && matches_profile_filter(p, discovered, Some(target)))
        .filter_map(|p| p.uuid.as_deref())
        .filter(|u| !uuid_saved_under_several_dsns(profiles, Some(u)))
        .collect();
    discovered
        .iter()
        .filter(|g| {
            g.dsn.is_none()
                && g.uuid
                    .as_deref()
                    .is_some_and(|u| named_dsn_uuids.contains(&u))
        })
        .cloned()
        .collect()
}

/// Resets saved profile(s) and clears matching live sysfs map entries with durable reset intent.
///
/// When `state_path` is `Some(path)`, profile deletion and `pending_reset_bdfs` are committed
/// atomically to disk BEFORE mutating any live sysfs map. If live cleanup fails or is interrupted,
/// the old profile cannot be replayed and the next `apply`/`watch` cycle finishes clearing sysfs.
/// Returns the number of persisted profiles removed.
pub fn reset_profiles<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    state_path: Option<&Path>,
    filter: Option<&str>,
) -> io::Result<usize> {
    let discovered = backend.discover_gpus();
    let mut removed_bdfs: Vec<PendingReset> = Vec::new();
    let mut reset_gpu_ids: Vec<String> = Vec::new();
    let mut push_unique = |family: GpuFamily, raw_bdf: &str, gpu_id: Option<&str>| {
        ProfileStore::record_reset_target(&mut removed_bdfs, family, raw_bdf, gpu_id);
    };
    let mut push_reset_id = |id: &str| {
        if let Some(canonical) = canonicalize_hardware_id(id) {
            if !reset_gpu_ids.iter().any(|x| x == &canonical) {
                reset_gpu_ids.push(canonical);
            }
        }
    };
    let before = store.profiles.len();
    if let Some(target) = filter {
        // A card's profiles under its other key (DSN vs UUID, see `merge_rejected_rungs`) go too,
        // so the next reconcile cannot bring back rungs the operator just reset. A UUID that another
        // discovered card reports is not this card's, and a profile keyed by another DSN is not either.
        let selected = reset_selected_gpus(&store.profiles, &discovered, target);
        let target_dsn_key: Option<String> = selected
            .iter()
            .find_map(|g| g.dsn)
            .map(|d| format!("dsn:{d:016x}"))
            .or_else(|| canonicalize_hardware_id(target).filter(|id| id.starts_with("dsn:")));
        let reset_uuids: BTreeSet<String> = store
            .profiles
            .values()
            .filter(|p| matches_profile_filter(p, &discovered, Some(target)))
            .filter_map(|p| p.uuid.clone())
            .chain(selected.iter().filter_map(|g| g.uuid.clone()))
            .filter(|u| {
                !discovered.iter().any(|g| {
                    g.uuid.as_deref() == Some(u.as_str())
                        && !selected.iter().any(|s| s.bdf == g.bdf)
                })
            })
            .collect();
        let alias_ids: BTreeSet<String> = store
            .profiles
            .values()
            .filter(|p| {
                p.uuid.as_ref().is_some_and(|u| reset_uuids.contains(u))
                    && profile_may_be_card(p, target_dsn_key.as_deref(), &store.profiles)
            })
            .map(|p| p.id.clone())
            .collect();
        store.profiles.retain(|id, p| {
            let matches =
                matches_profile_filter(p, &discovered, Some(target)) || alias_ids.contains(id);
            if matches {
                push_reset_id(id);
                // Canonicalize historical BDFs BEFORE checking successor occupancy so a
                // noncanonical address (e.g. `0000:81:0.0`) cannot bypass the occupancy check
                // and remove another GPU's canonical override.
                for raw_bdf in std::iter::once(p.last_bdf.as_str())
                    .chain(p.pending_retire_bdfs.iter().map(String::as_str))
                {
                    let Some(bdf) = normalize_bdf(raw_bdf) else {
                        continue;
                    };
                    let occupied_by_other = discovered.iter().any(|g| g.bdf == bdf && g.id != *id);
                    if !occupied_by_other {
                        push_unique(p.family, &bdf, Some(id.as_str()));
                    }
                }
            }
            !matches
        });
        // Also retire any live sysfs entry for a matching discovered GPU even if no profile existed.
        for g in &selected {
            push_reset_id(&g.id);
            push_unique(g.family, &g.bdf, Some(g.id.as_str()));
        }
        // If `target` is a valid explicit hardware ID (`dsn:` / `uuid:` / `pci:`) for an offline
        // GPU whose profile was already absent, advance its per-GPU reset generation/boundary
        // without accepting malformed selectors that could corrupt `profiles.conf`.
        if let Some(canonical_id) = canonicalize_hardware_id(target) {
            push_reset_id(&canonical_id);
        }
    } else {
        for p in store.profiles.values() {
            push_unique(p.family, &p.last_bdf, Some(p.id.as_str()));
            for old_bdf in &p.pending_retire_bdfs {
                push_unique(p.family, old_bdf, Some(p.id.as_str()));
            }
        }
        for g in &discovered {
            push_unique(g.family, &g.bdf, Some(g.id.as_str()));
        }
        store.profiles.clear();
    }
    let cleared = before.saturating_sub(store.profiles.len());

    // Persist profile deletion + durable reset intent BEFORE editing live sysfs maps so no
    // mid-cleanup failure or interruption can leave live state cleared with an authoritative old
    // profile that the watcher would replay.
    if let Some(path) = state_path {
        let boot_id = backend.current_boot_id();
        let reset_ts_us = backend.current_kmsg_ts_us();
        for entry in &removed_bdfs {
            if entry.gpu_ids.is_empty() {
                store.record_pending_reset(entry.family, &entry.bdf, None);
            } else {
                for id in &entry.gpu_ids {
                    store.record_pending_reset(entry.family, &entry.bdf, Some(id.as_str()));
                }
            }
        }
        if filter.is_none() {
            // Advance global reset generation & kmsg boundary on EVERY persisted unfiltered reset,
            // even when no profiles/GPUs were present locally (e.g. offline card with queued fault).
            store.record_global_reset(boot_id.as_deref(), reset_ts_us);
        } else if !reset_gpu_ids.is_empty() {
            store.record_gpu_resets(
                reset_gpu_ids.iter().map(String::as_str),
                boot_id.as_deref(),
                reset_ts_us,
            );
        }
        store.save_atomic(path)?;
    }

    // Collect cleanup targets: both newly removed BDFs AND any pre-existing durable
    // `pending_reset_bdfs` matching `filter` (so a second `reset` retries failed cleanup even
    // when the profile was already deleted and the slot is empty or the GPU went offline).
    let mut cleanup_targets = removed_bdfs.clone();
    for entry in &store.pending_reset_bdfs {
        let Some(bdf) = normalize_bdf(&entry.bdf) else {
            continue;
        };
        if matches_pending_reset_filter(entry, &discovered, filter)
            && !cleanup_targets
                .iter()
                .any(|e| e.family == entry.family && e.bdf == bdf)
        {
            cleanup_targets.push(PendingReset {
                family: entry.family,
                bdf,
                gpu_ids: entry.gpu_ids.clone(),
            });
        }
    }

    let overrides = backend.manual_overrides();
    let pmu_volt_enabled = backend.v100_pmu_volt_enabled();
    let mut completed_targets: Vec<(GpuFamily, String)> = Vec::new();
    for entry in &cleanup_targets {
        let family = entry.family;
        let bdf = &entry.bdf;
        let mut all_domains_done = true;
        for domain in [ClockDomain::Hbm, ClockDomain::Gpc] {
            let (global_param, map_param) = match domain {
                ClockDomain::Hbm => (family.hbm_global_param(), family.hbm_map_param()),
                ClockDomain::Gpc => (Some("v100_p0_gpc_ndiv"), family.gpc_map_param()),
                ClockDomain::None => continue,
            };
            let Some(param) = map_param else {
                continue;
            };
            if overrides.is_locked(global_param, Some(param), bdf) {
                continue;
            }
            if let Some(succ) =
                successor_owner_for_slot(&discovered, store, None, family, bdf, domain)
            {
                // Preserve a kept successor's override; acknowledge completion only if the live
                // map is absent/unloaded or already matches the successor's expected target.
                match backend.read_sysfs_map(param) {
                    Ok(map) => {
                        let cur_val = map.exact_value(bdf);
                        let succ_expected = store.profiles.get(&succ.id).and_then(|p| {
                            expected_gpu_map_value(p, succ.family, domain, pmu_volt_enabled)
                        });
                        if !(cur_val.is_none() || cur_val == succ_expected) {
                            all_domains_done = false;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
                continue;
            }
            match update_single_gpu_param(backend, param, bdf, RestoreTarget::Remove, false) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        if all_domains_done {
            completed_targets.push((family, bdf.clone()));
        }
    }

    if let Some(path) = state_path {
        if !completed_targets.is_empty() {
            let before_pending = store.pending_reset_bdfs.len();
            store.pending_reset_bdfs.retain(|e| {
                let norm = normalize_bdf(&e.bdf).unwrap_or_else(|| e.bdf.clone());
                !completed_targets
                    .iter()
                    .any(|(cf, cb)| *cf == e.family && cb == &norm)
            });
            if store.pending_reset_bdfs.len() != before_pending {
                store.save_atomic(path)?;
            }
        }
    }

    Ok(cleared)
}

enum LadderResult {
    Completed,
    YieldedBusy,
    Unavailable,
    AbortedNonFault,
    Exhausted,
}

fn non_probing_status(st: ProfileStatus) -> ProfileStatus {
    if st == ProfileStatus::Probing {
        ProfileStatus::Unprofiled
    } else {
        st
    }
}

#[allow(clippy::too_many_arguments)]
fn restore_after_interrupt<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    state_path: Option<&Path>,
    gpu: &DiscoveredGpu,
    domain: ClockDomain,
    param: &str,
    prior_target: RestoreTarget,
    prev_status: ProfileStatus,
) -> io::Result<()> {
    let saved_status = non_probing_status(prev_status);
    match update_single_gpu_param(backend, param, &gpu.bdf, prior_target, true) {
        Ok(()) => {
            if let Some(prof) = store.profiles.get_mut(&gpu.id) {
                prof.testing_domain = ClockDomain::None;
                prof.testing_ndiv = 0;
                match domain {
                    ClockDomain::Hbm => prof.pending_restore_hbm = None,
                    ClockDomain::Gpc => prof.pending_restore_gpc = None,
                    ClockDomain::None => {}
                }
                prof.status = saved_status;
                prof.updated_epoch = now_epoch();
            }
            save_if_enabled(store, state_path)?;
            Ok(())
        }
        Err(restore_err) => {
            // Do NOT clear recovery state or treat workload arrival as a stability fault:
            // record explicit pending restoration so startup/next tick retries the restore.
            if let Some(prof) = store.profiles.get_mut(&gpu.id) {
                prof.testing_domain = ClockDomain::None;
                prof.testing_ndiv = 0;
                match domain {
                    ClockDomain::Hbm => prof.pending_restore_hbm = Some(prior_target),
                    ClockDomain::Gpc => prof.pending_restore_gpc = Some(prior_target),
                    ClockDomain::None => {}
                }
                prof.status = saved_status;
                prof.updated_epoch = now_epoch();
            }
            let _ = save_if_enabled(store, state_path);
            Err(restore_err)
        }
    }
}

/// Drains queued kmsg events before a probe step so pre-existing faults are processed by the live
/// ratchet instead of discarded, while leaving post-write settle faults intact for the probe.
/// If a fault demotion cannot be delivered to sysfs (or fails before save), preserves all
/// unprocessed events back on the backend queue and defers probing.
fn flush_kmsg_before_probe<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    state_path: Option<&Path>,
    filter_gpu: Option<&str>,
) -> io::Result<()> {
    let events = backend.drain_kmsg_events();
    let mut iter = events.into_iter();
    while let Some(ev) = iter.next() {
        match handle_fault_event_detailed(backend, store, state_path, &ev, filter_gpu) {
            Ok(FaultApplyOutcome::Applied | FaultApplyOutcome::Unchanged) => {}
            Ok(FaultApplyOutcome::DurablePendingSync(e)) => {
                // Already durably committed: do NOT requeue `ev`, only preserve remaining events.
                let remaining: Vec<FaultEvent> = iter.collect();
                if !remaining.is_empty() {
                    backend.requeue_kmsg_events(remaining);
                }
                return Err(e);
            }
            Err(e) => {
                // Failed before durable commit: preserve `ev` AND all remaining events.
                let mut remaining = Vec::with_capacity(1 + iter.len());
                remaining.push(ev);
                remaining.extend(iter);
                backend.requeue_kmsg_events(remaining);
                return Err(e);
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn probe_domain_ladder<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    state_path: Option<&Path>,
    gpu: &DiscoveredGpu,
    domain: ClockDomain,
    param: &str,
    ladder: &[u16],
    _pmu_volt: bool,
    multi_gv100: bool,
    filter_gpu: Option<&str>,
) -> io::Result<LadderResult> {
    // Drain pre-existing kmsg events BEFORE taking eligibility and restoration baselines so a
    // queued fault that demotes this GPU/domain governs both candidate selection and restore.
    flush_kmsg_before_probe(backend, store, state_path, filter_gpu)?;

    let mut prev_status = non_probing_status(
        store
            .profiles
            .get(&gpu.id)
            .map_or(ProfileStatus::Unprofiled, |p| p.status),
    );
    let mut prior_entry = backend.read_sysfs_map(param)?.exact_value(&gpu.bdf);
    let mut passed_rung: Option<(u16, f32)> = None;
    let mut failed_rung_active = false;

    for &ndiv in ladder {
        // Re-flush any newly queued faults before evaluating each rung, and refresh baseline if
        // a queued fault updated this GPU's profile/blacklist.
        let prev_demotions = store.profiles.get(&gpu.id).map_or(0, |p| p.demotions);
        flush_kmsg_before_probe(backend, store, state_path, filter_gpu)?;
        let cur_demotions = store.profiles.get(&gpu.id).map_or(0, |p| p.demotions);
        if cur_demotions != prev_demotions {
            prev_status = non_probing_status(
                store
                    .profiles
                    .get(&gpu.id)
                    .map_or(ProfileStatus::Unprofiled, |p| p.status),
            );
            prior_entry = backend.read_sysfs_map(param)?.exact_value(&gpu.bdf);
        }

        let allowed = store.profiles.get(&gpu.id).is_none_or(|p| match domain {
            ClockDomain::Hbm => p.is_hbm_allowed(ndiv),
            ClockDomain::Gpc => p.is_gpc_allowed(ndiv),
            ClockDomain::None => true,
        });
        if !allowed {
            continue;
        }
        // Ensure our restore target preserves explicit `Some(0)` while never re-applying a rung
        // that has since been blacklisted.
        let safe_prior = restore_target_from_opt(prior_entry.filter(|&v| {
            v == 0
                || store.profiles.get(&gpu.id).is_none_or(|p| match domain {
                    ClockDomain::Hbm => p.is_hbm_allowed(v),
                    ClockDomain::Gpc => p.is_gpc_allowed(v),
                    ClockDomain::None => true,
                })
        }));
        if backend.is_gpu_busy(gpu) {
            restore_after_interrupt(
                backend,
                store,
                state_path,
                gpu,
                domain,
                param,
                safe_prior,
                prev_status,
            )?;
            return Ok(LadderResult::YieldedBusy);
        }

        // Persist crash breadcrumb BEFORE applying the candidate clock rung.
        if let Some(prof) = store.profiles.get_mut(&gpu.id) {
            prof.status = ProfileStatus::Probing;
            prof.testing_domain = domain;
            prof.testing_ndiv = ndiv;
            prof.updated_epoch = now_epoch();
        }
        save_if_enabled(store, state_path)?;

        if let Err(write_err) = update_single_gpu_param_classified(
            backend,
            param,
            &gpu.bdf,
            RestoreTarget::Set(ndiv),
            true,
        ) {
            if write_err.confirmed_not_applied {
                // Candidate never reached the driver: clear breadcrumb so recovery does not
                // falsely blacklist this untested rung. If an earlier rung ALREADY failed and
                // remains in the live map, keep `pending_restore_*` set so reconciliation replaces it.
                if let Some(prof) = store.profiles.get_mut(&gpu.id) {
                    prof.testing_domain = ClockDomain::None;
                    prof.testing_ndiv = 0;
                    prof.status = prev_status;
                    if failed_rung_active {
                        match domain {
                            ClockDomain::Hbm => prof.pending_restore_hbm = Some(safe_prior),
                            ClockDomain::Gpc => prof.pending_restore_gpc = Some(safe_prior),
                            ClockDomain::None => {}
                        }
                    }
                    prof.updated_epoch = now_epoch();
                }
                let _ = save_if_enabled(store, state_path);
            }
            return Err(write_err.io_error);
        }
        // New rung reached sysfs; clear any prior failed-rung pending restore while testing it.
        if failed_rung_active {
            if let Some(prof) = store.profiles.get_mut(&gpu.id) {
                match domain {
                    ClockDomain::Hbm => prof.pending_restore_hbm = None,
                    ClockDomain::Gpc => prof.pending_restore_gpc = None,
                    ClockDomain::None => {}
                }
            }
        }

        backend.settle_clock_change(gpu, domain, ndiv);

        let outcome = match domain {
            ClockDomain::Hbm => backend.probe_hbm(gpu, ndiv, multi_gv100),
            ClockDomain::Gpc => backend.probe_gpc(gpu, ndiv, multi_gv100),
            ClockDomain::None => ProbeOutcome::Unavailable,
        };
        match outcome {
            ProbeOutcome::Passed { metric } => {
                passed_rung = Some((ndiv, metric));
                if let Some(prof) = store.profiles.get_mut(&gpu.id) {
                    prof.testing_domain = ClockDomain::None;
                    prof.testing_ndiv = 0;
                    prof.status = prev_status;
                    match domain {
                        ClockDomain::Hbm => {
                            prof.hbm_ndiv = ndiv;
                            prof.hbm_bw_gbps = metric;
                            prof.pending_restore_hbm = None;
                            prof.clear_pending_confirm_hbm();
                        }
                        ClockDomain::Gpc => {
                            prof.gpc_ndiv = ndiv;
                            prof.sm_gflops = metric;
                            prof.pending_restore_gpc = None;
                        }
                        ClockDomain::None => {}
                    }
                    prof.updated_epoch = now_epoch();
                }
                save_if_enabled(store, state_path)?;
                break;
            }
            ProbeOutcome::Failed { reason } => {
                let mhz = match domain {
                    ClockDomain::Hbm => gpu.family.hbm_ndiv_to_mhz(ndiv),
                    ClockDomain::Gpc => gpu.family.gpc_ndiv_to_mhz(ndiv),
                    ClockDomain::None => 0.0,
                };
                eprintln!(
                    "nvdriver-tune: {} {} NDIV {} ({:.1} MHz) failed: {reason}",
                    gpu.bdf,
                    domain.as_str().to_ascii_uppercase(),
                    ndiv,
                    mhz
                );
                failed_rung_active = true;
                if let Some(prof) = store.profiles.get_mut(&gpu.id) {
                    prof.testing_domain = ClockDomain::None;
                    prof.testing_ndiv = 0;
                    prof.status = prev_status;
                    // Never store an unpassed lower rung as a validated ceiling, AND keep a
                    // pending recovery target recorded until the failed rung is replaced in sysfs.
                    match domain {
                        ClockDomain::Hbm => {
                            prof.record_bad_hbm(ndiv);
                            if prof.hbm_ndiv != 0 && !prof.is_hbm_allowed(prof.hbm_ndiv) {
                                prof.hbm_ndiv = 0;
                                prof.clear_pending_confirm_hbm();
                            }
                            let fallback = restore_target_from_opt(
                                prior_entry.filter(|&v| v == 0 || prof.is_hbm_allowed(v)),
                            );
                            prof.pending_restore_hbm = Some(fallback);
                        }
                        ClockDomain::Gpc => {
                            prof.record_bad_gpc(ndiv);
                            if prof.gpc_ndiv != 0 && !prof.is_gpc_allowed(prof.gpc_ndiv) {
                                prof.gpc_ndiv = 0;
                            }
                            let fallback = restore_target_from_opt(
                                prior_entry.filter(|&v| v == 0 || prof.is_gpc_allowed(v)),
                            );
                            prof.pending_restore_gpc = Some(fallback);
                        }
                        ClockDomain::None => {}
                    }
                    prof.updated_epoch = now_epoch();
                }
                save_if_enabled(store, state_path)?;
            }
            // The driver can hold GPC at a lower rung (the #1676 1290 MHz cap), which can still be
            // confirmed. Nothing is certified or blacklisted for this one. A clock between rungs is
            // not a cap: throttling causes that, and must not certify a lower rung for good.
            ProbeOutcome::ClockNotApplied {
                requested_mhz,
                observed_mhz: Some(observed),
            } if domain == ClockDomain::Gpc
                && ladder.iter().any(|&lower| {
                    lower < ndiv
                        && (gpu.family.gpc_ndiv_to_mhz(lower) - observed as f32).abs() < 1.0
                }) =>
            {
                eprintln!(
                    "nvdriver-tune: {} GPC requested NDIV {ndiv} ({requested_mhz:.1} MHz) was not confirmed on hwmon (observed {observed} MHz); trying a lower rung",
                    gpu.bdf,
                );
                // The unconfirmed rung stays in the live map until something replaces it.
                failed_rung_active = true;
                if let Some(prof) = store.profiles.get_mut(&gpu.id) {
                    prof.testing_domain = ClockDomain::None;
                    prof.testing_ndiv = 0;
                    prof.status = prev_status;
                    prof.pending_restore_gpc = Some(safe_prior);
                    prof.updated_epoch = now_epoch();
                }
                save_if_enabled(store, state_path)?;
            }
            other => {
                let result = match other {
                    ProbeOutcome::YieldedBusy => LadderResult::YieldedBusy,
                    ProbeOutcome::Unavailable => LadderResult::Unavailable,
                    ProbeOutcome::SetupError { reason } => {
                        eprintln!(
                            "nvdriver-tune: {} {} probe setup failed (not blacklisting NDIV {}): {reason}",
                            gpu.bdf,
                            domain.as_str().to_ascii_uppercase(),
                            ndiv,
                        );
                        LadderResult::AbortedNonFault
                    }
                    ProbeOutcome::ClockNotApplied {
                        requested_mhz,
                        observed_mhz,
                    } => {
                        eprintln!(
                            "nvdriver-tune: {} {} requested NDIV {} ({:.1} MHz) was not confirmed on hwmon (observed {:?} MHz); not certifying",
                            gpu.bdf,
                            domain.as_str().to_ascii_uppercase(),
                            ndiv,
                            requested_mhz,
                            observed_mhz,
                        );
                        LadderResult::AbortedNonFault
                    }
                    ProbeOutcome::TimedOut { reason } => {
                        eprintln!(
                            "nvdriver-tune: {} {} NDIV {} timed out: {reason}",
                            gpu.bdf,
                            domain.as_str().to_ascii_uppercase(),
                            ndiv,
                        );
                        LadderResult::AbortedNonFault
                    }
                    ProbeOutcome::Passed { .. } | ProbeOutcome::Failed { .. } => unreachable!(),
                };
                restore_after_interrupt(
                    backend,
                    store,
                    state_path,
                    gpu,
                    domain,
                    param,
                    safe_prior,
                    prev_status,
                )?;
                return Ok(result);
            }
        }
    }

    if let Some((chosen, chosen_metric)) = passed_rung {
        update_single_gpu_param(backend, param, &gpu.bdf, RestoreTarget::Set(chosen), false)?;
        if let Some(prof) = store.profiles.get_mut(&gpu.id) {
            match domain {
                ClockDomain::Hbm => {
                    prof.hbm_ndiv = chosen;
                    prof.pending_restore_hbm = None;
                    prof.clear_pending_confirm_hbm();
                    if chosen_metric > 0.0 {
                        prof.hbm_bw_gbps = chosen_metric;
                    }
                }
                ClockDomain::Gpc => {
                    prof.gpc_ndiv = chosen;
                    prof.pending_restore_gpc = None;
                    if chosen_metric > 0.0 {
                        prof.sm_gflops = chosen_metric;
                    }
                }
                ClockDomain::None => {}
            }
        }
        return Ok(LadderResult::Completed);
    }

    // No rung passed (ladder exhausted or all rungs blacklisted): revert per-BDF override to
    // driver default and mark profile `Failed` rather than `Calibrated`.
    let revert_res =
        update_single_gpu_param(backend, param, &gpu.bdf, RestoreTarget::Remove, false);
    if let Some(prof) = store.profiles.get_mut(&gpu.id) {
        prof.testing_domain = ClockDomain::None;
        prof.testing_ndiv = 0;
        prof.status = ProfileStatus::Failed;
        match domain {
            ClockDomain::Hbm => {
                prof.hbm_ndiv = 0;
                prof.pending_restore_hbm = revert_res.is_err().then_some(RestoreTarget::Remove);
                prof.clear_pending_confirm_hbm();
            }
            ClockDomain::Gpc => {
                prof.gpc_ndiv = 0;
                prof.pending_restore_gpc = revert_res.is_err().then_some(RestoreTarget::Remove);
            }
            ClockDomain::None => {}
        }
        prof.updated_epoch = now_epoch();
    }
    save_if_enabled(store, state_path)?;
    revert_res?;
    Ok(LadderResult::Exhausted)
}

/// Restores a GPC isolation setting applied before Stage 1 (HBM) if Stage 1 exits early,
/// honoring any newer GPC-specific demotion that occurred while Stage 1 drained queued faults
/// (while preserving `orig_gpc_entry`, including `Set(0)`, after an HBM-only demotion).
#[allow(clippy::too_many_arguments)]
fn restore_gpc_isolation<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    state_path: Option<&Path>,
    gpu: &DiscoveredGpu,
    gpc_param: &str,
    orig_gpc_entry: Option<u16>,
    gpc_state_before: (u16, u16),
) -> io::Result<()> {
    let (gpc_ndiv_before, gpc_min_bad_before) = gpc_state_before;
    let target = match store.profiles.get(&gpu.id) {
        Some(prof)
            if prof.gpc_ndiv != gpc_ndiv_before
                || prof.gpc_min_bad_ndiv != gpc_min_bad_before
                || orig_gpc_entry.is_some_and(|v| v != 0 && !prof.is_gpc_allowed(v)) =>
        {
            if prof.gpc_ndiv > 0 {
                RestoreTarget::Set(prof.gpc_ndiv)
            } else {
                RestoreTarget::Remove
            }
        }
        _ => restore_target_from_opt(orig_gpc_entry),
    };
    if let Err(err) = update_single_gpu_param(backend, gpc_param, &gpu.bdf, target, true) {
        if let Some(prof) = store.profiles.get_mut(&gpu.id) {
            prof.pending_restore_gpc = Some(target);
            prof.updated_epoch = now_epoch();
        }
        let _ = save_if_enabled(store, state_path);
        return Err(err);
    }
    Ok(())
}

/// Calibrates unprofiled (or `force`d) idle GPUs one by one, persisting crash breadcrumbs before
/// each probe step and yielding immediately if a user opens a GPU mid-probe.
pub fn calibrate_gpus<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    state_path: Option<&Path>,
    filter_gpu: Option<&str>,
    force: bool,
) -> io::Result<RunReport> {
    calibrate_gpus_skipping(
        backend,
        store,
        state_path,
        filter_gpu,
        force,
        &BTreeSet::new(),
    )
}

/// The GPC ladder to probe on `gpu`: the family ladder without rungs above the card's rated
/// boost (NVML first, the PCI device ID second). Logs when rungs were removed.
fn gpc_ladder_for<B: TuneBackend>(backend: &B, gpu: &DiscoveredGpu, pmu_volt: bool) -> Vec<u16> {
    let nvml_max = backend.nvml_max_sm_clock_mhz(gpu);
    let (max_boost, source) = match nvml_max {
        Some(mhz) => (Some(mhz), "NVML max SM clock"),
        None => (
            rated_max_boost_mhz_for_device(gpu.pci_device),
            "rated boost of the PCI device ID",
        ),
    };
    let ladder = gpu.family.gpc_ladder_for_card(pmu_volt, max_boost);
    if let Some(max) = max_boost.filter(|_| ladder.len() < gpu.family.gpc_ladder(pmu_volt).len()) {
        eprintln!(
            "nvdriver-tune: {} GPC ladder capped at the card's rated boost {max} MHz ({source}): {ladder:?}",
            gpu.bdf
        );
    }
    ladder
}

/// [`calibrate_gpus`] that leaves the GPUs whose hardware ID is in `skip` alone (the `watch`
/// backoff after a calibration without a verdict).
///
/// Running cards above their VBIOS HBM2 clock and below or at their rated boost is stock
/// divergence SD-5491.
pub fn calibrate_gpus_skipping<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    state_path: Option<&Path>,
    filter_gpu: Option<&str>,
    force: bool,
    skip: &BTreeSet<String>,
) -> io::Result<RunReport> {
    let mut report = reconcile_and_apply_filtered(backend, store, state_path, filter_gpu)?;
    let gpus = backend.discover_gpus();
    let overrides = backend.manual_overrides();
    let pmu_volt = backend.v100_pmu_volt_enabled();
    let multi_gv100 = gpus.iter().filter(|g| g.family == GpuFamily::Gv100).count() > 1;

    for gpu in &gpus {
        if !matches_gpu_filter(gpu, filter_gpu) {
            continue;
        }
        // Only calibrate GPUs with hardware-bound identity (DSN/UUID) and live-applied clock
        // controls + readback (currently GV100). GP100, GA100, Other, and BDF-only devices remain
        // inventory-only so untested or slot-swapped ceilings are never saved.
        if !gpu.has_stable_identity() || !gpu.family.supports_live_calibration() {
            continue;
        }
        if skip.contains(&gpu.id) {
            continue;
        }
        let needs_cal = store
            .profiles
            .get(&gpu.id)
            .is_none_or(|p| force || p.status == ProfileStatus::Unprofiled);
        if !needs_cal {
            continue;
        }
        if backend.is_gpu_busy(gpu) {
            report.skipped_busy += 1;
            continue;
        }

        // If `force`, clear previous blacklists so the user explicitly re-tests the full ladder.
        if force {
            if let Some(prof) = store.profiles.get_mut(&gpu.id) {
                prof.hbm_min_bad_ndiv = 0;
                prof.gpc_min_bad_ndiv = 0;
            }
        }

        // Hold GPC at safe baseline while probing HBM so memory and core stability stay isolated.
        // Record the original GPC entry & GPC-specific profile state so any early HBM exit restores safely.
        let mut isolated_gpc: Option<(&'static str, Option<u16>, (u16, u16))> = None;
        if let Some(gpc_param) = gpu.family.gpc_map_param() {
            if !overrides.is_locked(Some("v100_p0_gpc_ndiv"), Some(gpc_param), &gpu.bdf) {
                let orig_gpc = backend.read_sysfs_map(gpc_param)?.exact_value(&gpu.bdf);
                let gpc_state_before = store
                    .profiles
                    .get(&gpu.id)
                    .map_or((0, 0), |p| (p.gpc_ndiv, p.gpc_min_bad_ndiv));
                update_single_gpu_param(
                    backend,
                    gpc_param,
                    &gpu.bdf,
                    RestoreTarget::Set(gpu.family.safe_gpc_ndiv()),
                    true,
                )?;
                isolated_gpc = Some((gpc_param, orig_gpc, gpc_state_before));
            }
        }

        // --- Stage 1: HBM ladder ---
        if let Some(hbm_param) = gpu.family.hbm_map_param() {
            if !overrides.is_locked(gpu.family.hbm_global_param(), Some(hbm_param), &gpu.bdf) {
                let stage1 = probe_domain_ladder(
                    backend,
                    store,
                    state_path,
                    gpu,
                    ClockDomain::Hbm,
                    hbm_param,
                    gpu.family.hbm_ladder(),
                    pmu_volt,
                    multi_gv100,
                    filter_gpu,
                );
                let result = match stage1 {
                    Ok(r) => r,
                    Err(e) => {
                        if let Some((gpc_param, orig_gpc, dem_before)) = isolated_gpc {
                            let _ = restore_gpc_isolation(
                                backend, store, state_path, gpu, gpc_param, orig_gpc, dem_before,
                            );
                        }
                        return Err(e);
                    }
                };
                match result {
                    LadderResult::Completed => {}
                    other => {
                        if let Some((gpc_param, orig_gpc, dem_before)) = isolated_gpc {
                            restore_gpc_isolation(
                                backend, store, state_path, gpu, gpc_param, orig_gpc, dem_before,
                            )?;
                        }
                        match other {
                            LadderResult::YieldedBusy => report.skipped_busy += 1,
                            LadderResult::Unavailable | LadderResult::AbortedNonFault => {
                                report.deferred.push(gpu.id.clone());
                            }
                            LadderResult::Completed | LadderResult::Exhausted => {}
                        }
                        continue;
                    }
                }
            }
        }

        // --- Stage 2: P0 GPC / SM LRF ladder ---
        if let Some(gpc_param) = gpu.family.gpc_map_param() {
            let gpc_locked =
                overrides.is_locked(Some("v100_p0_gpc_ndiv"), Some(gpc_param), &gpu.bdf);
            let gpc_ladder = if gpc_locked {
                Vec::new()
            } else {
                gpc_ladder_for(backend, gpu, pmu_volt)
            };
            if gpc_ladder.is_empty() {
                // Locked by the operator, or the card's rated boost is below every rung: leave
                // the driver's own GPC clock, but undo the Stage 1 isolation first.
                if let Some((param, orig_gpc, dem_before)) = isolated_gpc {
                    restore_gpc_isolation(
                        backend, store, state_path, gpu, param, orig_gpc, dem_before,
                    )?;
                }
            } else {
                // Restore original GPC entry before starting Stage 2 so `probe_domain_ladder`
                // sees the pre-calibration GPC entry as its restore target if Stage 2 yields.
                if let Some((param, orig_gpc, dem_before)) = isolated_gpc {
                    restore_gpc_isolation(
                        backend, store, state_path, gpu, param, orig_gpc, dem_before,
                    )?;
                }
                match probe_domain_ladder(
                    backend,
                    store,
                    state_path,
                    gpu,
                    ClockDomain::Gpc,
                    gpc_param,
                    &gpc_ladder,
                    pmu_volt,
                    multi_gv100,
                    filter_gpu,
                )? {
                    LadderResult::Completed => {}
                    LadderResult::YieldedBusy => {
                        report.skipped_busy += 1;
                        continue;
                    }
                    LadderResult::Unavailable | LadderResult::AbortedNonFault => {
                        report.deferred.push(gpu.id.clone());
                        continue;
                    }
                    LadderResult::Exhausted => continue,
                }
            }
        }

        if let Some(prof) = store.profiles.get_mut(&gpu.id) {
            prof.status = ProfileStatus::Calibrated;
            prof.testing_domain = ClockDomain::None;
            prof.testing_ndiv = 0;
            prof.updated_epoch = now_epoch();
            eprintln!(
                "nvdriver-tune: calibrated {} ({}) -> HBM NDIV {} ({:.1} MHz, {:.1} GB/s), GPC NDIV {} ({:.1} MHz, {:.1} GFLOPS)",
                gpu.bdf,
                gpu.id,
                prof.hbm_ndiv,
                gpu.family.hbm_ndiv_to_mhz(prof.hbm_ndiv),
                prof.hbm_bw_gbps,
                prof.gpc_ndiv,
                gpu.family.gpc_ndiv_to_mhz(prof.gpc_ndiv),
                prof.sm_gflops,
            );
        }
        save_if_enabled(store, state_path)?;
        report.calibrated_gpus += 1;
    }

    Ok(report)
}

fn is_unattributed(ev: &FaultEvent) -> bool {
    ev.bdf.is_none() && ev.gpu_id.is_none() && ev.bound_gpu_id.is_none()
}

/// The kernel's HBM2 backoff line names no card. On a host with several GV100s such a line is
/// still this probe's fault when this card's own memory clock shows it: the card was running
/// the probed rung after the settle (`settled_mem_mhz`), the line backs off from that rung, and
/// the card now runs the line's lower rung. A card still at its pre-request clock proves nothing,
/// so lock-failure lines (the kernel rolls the card back to its old clock) are never matched this
/// way and stay with the live handler. Without this, the probe on a multi-GPU host never sees
/// the kernel back off, reports only "clock not confirmed", and the rung is neither rejected nor
/// passed.
fn hbm_fault_confirmed_by_clock(
    kind: &FaultKind,
    family: GpuFamily,
    probe_ndiv: u16,
    settled_mem_mhz: Option<u32>,
    live_mem_mhz: Option<u32>,
) -> bool {
    let (Some(settled), Some(live)) = (settled_mem_mhz, live_mem_mhz) else {
        return false;
    };
    match *kind {
        FaultKind::HbmAdaptiveBackoff { from_ndiv, to_ndiv } => {
            from_ndiv == probe_ndiv
                && to_ndiv != probe_ndiv
                && hbm_clock_matches_target(family, settled, probe_ndiv)
                && hbm_clock_matches_target(family, live, to_ndiv)
        }
        FaultKind::HbmLockFailed { .. }
        | FaultKind::SmFault { .. }
        | FaultKind::HbmEccXid { .. } => false,
    }
}

fn unique_gpu<'a>(
    mut matches: impl Iterator<Item = &'a DiscoveredGpu>,
) -> Option<&'a DiscoveredGpu> {
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(first)
}

enum ProbeAttribution {
    Discard,
    Other,
    ThisGpu,
}

/// Resolves and binds a drained `/dev/kmsg` event against `cached_gpus` (populating it lazily via
/// `discover`). When `probe_bdf` is `Some`, also classifies whether the event attributes to the
/// active probe; when `None` (tail binding after a probe fault already matched), binds or discards
/// the event for `pending_kmsg` with the same policy.
fn bind_kmsg_event(
    ev: &mut FaultEvent,
    probe_bdf: Option<&str>,
    target_gpu_id: Option<u32>,
    domain: ClockDomain,
    multi_gv100: bool,
    cached_gpus: &mut Option<Vec<DiscoveredGpu>>,
    discover: impl FnOnce() -> Vec<DiscoveredGpu>,
) -> ProbeAttribution {
    if let Some(ref bound_id) = ev.bound_gpu_id {
        let Some(bdf) = probe_bdf else {
            return ProbeAttribution::Other;
        };
        let gpus = cached_gpus.get_or_insert_with(discover);
        return if resolve_bound_gpu(gpus, bound_id, ev.bdf.as_deref()).is_some_and(|g| g.bdf == bdf)
        {
            ProbeAttribution::ThisGpu
        } else {
            ProbeAttribution::Other
        };
    }

    if let Some(ref ev_bdf) = ev.bdf {
        let gpus = cached_gpus.get_or_insert_with(discover);
        if ev_bdf.contains('.') {
            return match resolve_fault_bdf(gpus, ev_bdf) {
                Some(g) => {
                    let resolved_bdf = g.bdf.clone();
                    ev.bound_gpu_id = Some(g.id.clone());
                    if probe_bdf == Some(resolved_bdf.as_str()) {
                        ProbeAttribution::ThisGpu
                    } else {
                        ProbeAttribution::Other
                    }
                }
                None if probe_bdf == Some(ev_bdf.as_str()) => ProbeAttribution::ThisGpu,
                None => ProbeAttribution::Discard,
            };
        }
        return match resolve_fault_bdf(gpus, ev_bdf) {
            Some(g) => {
                let resolved_bdf = g.bdf.clone();
                ev.bdf = Some(resolved_bdf.clone());
                ev.bound_gpu_id = Some(g.id.clone());
                if probe_bdf == Some(resolved_bdf.as_str()) {
                    ProbeAttribution::ThisGpu
                } else {
                    ProbeAttribution::Other
                }
            }
            None => ProbeAttribution::Discard,
        };
    }

    if probe_bdf.is_none() {
        return ProbeAttribution::Other;
    }

    if let Some(ev_gid) = ev.gpu_id {
        return if target_gpu_id.is_some_and(|gid| gid == ev_gid) {
            ProbeAttribution::ThisGpu
        } else {
            ProbeAttribution::Other
        };
    }

    // Unattributed HBM backoff / PLL lock failure: only attribute to this card when
    // it is the sole GV100 in the system.
    if !multi_gv100 && domain == ClockDomain::Hbm {
        ProbeAttribution::ThisGpu
    } else {
        ProbeAttribution::Other
    }
}

/// Resolves a GPU from `gpus` matching `bound_id` (primary `id`, `dsn`, or `uuid`).
/// When multiple discovered functions share the same bound ID (e.g. a multi-function PCI device
/// sharing a single PCIe DSN), disambiguates using the event's explicit `dddd:bb:dd.f` BDF or
/// rejects the ambiguous match. Also prevents an explicit `.f` event from falling back to a
/// different function on the same PCI device if the original function disappeared.
fn resolve_bound_gpu<'a>(
    gpus: &'a [DiscoveredGpu],
    bound_id: &str,
    event_bdf: Option<&str>,
) -> Option<&'a DiscoveredGpu> {
    let matches: Vec<&DiscoveredGpu> = gpus
        .iter()
        .filter(|g| g.matches_recorded_id(bound_id))
        .collect();
    match matches.as_slice() {
        [] => None,
        [only] => {
            if let Some(bdf) = event_bdf.filter(|b| b.contains('.')) {
                if let (Some((ev_dev, ev_fn)), Some((g_dev, g_fn))) =
                    (bdf.rsplit_once('.'), only.bdf.rsplit_once('.'))
                {
                    if ev_dev == g_dev && ev_fn != g_fn {
                        return None;
                    }
                }
            }
            Some(*only)
        }
        _ => {
            let bdf = event_bdf.filter(|b| b.contains('.'))?;
            unique_gpu(matches.into_iter().filter(|g| g.bdf == bdf))
        }
    }
}

/// Resolves a fault event PCI address: explicit `dddd:bb:dd.f` addresses match exactly, while
/// functionless stock/GSP-RM `dddd:bb:dd` addresses resolve only when exactly one GPU is on that
/// PCI device.
fn resolve_fault_bdf<'a>(gpus: &'a [DiscoveredGpu], bdf: &str) -> Option<&'a DiscoveredGpu> {
    if bdf.contains('.') {
        return gpus.iter().find(|g| g.bdf == bdf);
    }
    unique_gpu(gpus.iter().filter(|g| fault_bdf_matches(bdf, &g.bdf)))
}

/// Resolves the target GPU for a [`FaultEvent`] using explicit identity (`bdf` or `gpu_id`),
/// falling back to a sole GV100 only for unattributed GV100 HBM events on single-GV100 hosts.
fn resolve_fault_gpu<'a>(
    gpus: &'a [DiscoveredGpu],
    event: &FaultEvent,
) -> Option<&'a DiscoveredGpu> {
    if let Some(ref bound_id) = event.bound_gpu_id {
        return resolve_bound_gpu(gpus, bound_id, event.bdf.as_deref());
    }
    if let Some(ref bdf) = event.bdf {
        return resolve_fault_bdf(gpus, bdf);
    }
    if let Some(gid) = event.gpu_id {
        return unique_gpu(
            gpus.iter()
                .filter(|g| pci_gpu_id_of_bdf(&g.bdf) == Some(gid)),
        );
    }
    match event.kind {
        FaultKind::HbmAdaptiveBackoff { .. } | FaultKind::HbmLockFailed { .. } => {
            let gv100s: Vec<&DiscoveredGpu> = gpus
                .iter()
                .filter(|g| g.family == GpuFamily::Gv100)
                .collect();
            if gv100s.len() == 1 {
                Some(gv100s[0])
            } else {
                if gv100s.len() > 1 {
                    eprintln!(
                        "nvdriver-tune: ignoring unattributed GV100 HBM fault on multi-GPU host ({} GV100s); event lacked PCI BDF",
                        gv100s.len()
                    );
                }
                None
            }
        }
        FaultKind::SmFault { .. } | FaultKind::HbmEccXid { .. } => None,
    }
}

/// Outcome of applying a live fault event, separating a pre-commit save error from a post-commit
/// sysfs delivery failure so the watcher retries synchronization instead of double-demoting.
#[derive(Debug)]
pub enum FaultApplyOutcome {
    Unchanged,
    Applied,
    /// Demotion was durably saved with `pending_sync_* = true`, but live sysfs application failed.
    /// Retry `reconcile_and_apply` rather than replaying the `FaultEvent`.
    DurablePendingSync(io::Error),
}

/// Persists a fault demotion to `profiles.conf` BEFORE writing sysfs so a failed sysfs write or
/// restart can never lose the demotion or replay the old higher ceiling.
#[allow(clippy::too_many_arguments)]
fn persist_and_apply_demotion<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    state_path: Option<&Path>,
    gpu_id: &str,
    domain: ClockDomain,
    param: &str,
    bdf: &str,
    next_ndiv: u16,
) -> io::Result<FaultApplyOutcome> {
    if let Some(prof) = store.profiles.get_mut(gpu_id) {
        match domain {
            ClockDomain::Hbm => prof.pending_sync_hbm = true,
            ClockDomain::Gpc => prof.pending_sync_gpc = true,
            ClockDomain::None => {}
        }
    }
    // Distinguish pre-rename failures (safe to retry the fault event) from post-rename directory
    // sync failures (the new demoted profile is ALREADY visible on disk, so do not replay the event).
    if let Err(save_err) = save_if_enabled_classified(store, state_path) {
        if save_err.committed_rename {
            return Ok(FaultApplyOutcome::DurablePendingSync(save_err.io_error));
        }
        return Err(save_err.io_error);
    }
    // Once saved durably, a sysfs failure returns `DurablePendingSync` so the watcher retries
    // sysfs synchronization of this target instead of re-interpreting the event a second time.
    let target = if next_ndiv > 0 {
        RestoreTarget::Set(next_ndiv)
    } else {
        RestoreTarget::Remove
    };
    if let Err(e) = update_single_gpu_param(backend, param, bdf, target, false) {
        return Ok(FaultApplyOutcome::DurablePendingSync(e));
    }
    if let Some(prof) = store.profiles.get_mut(gpu_id) {
        match domain {
            ClockDomain::Hbm => {
                prof.pending_sync_hbm = false;
                if next_ndiv == 0 {
                    prof.pending_restore_hbm = None;
                }
            }
            ClockDomain::Gpc => {
                prof.pending_sync_gpc = false;
                if next_ndiv == 0 {
                    prof.pending_restore_gpc = None;
                }
            }
            ClockDomain::None => {}
        }
    }
    let _ = save_if_enabled(store, state_path);
    Ok(FaultApplyOutcome::Applied)
}

/// Processes a single live `/dev/kmsg` fault event, returning [`FaultApplyOutcome`] so callers can
/// distinguish pre-commit errors from post-commit sysfs delivery failures.
pub fn handle_fault_event_detailed<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    state_path: Option<&Path>,
    event: &FaultEvent,
    filter_gpu: Option<&str>,
) -> io::Result<FaultApplyOutcome> {
    handle_fault_event_detailed_bound(backend, store, state_path, event, filter_gpu, None)
}

/// Returns `true` when `event` carries a `/dev/kmsg` monotonic timestamp emitted at or before
/// the persisted reset boundary for `gpu_id` in the current boot.
fn is_fault_before_reset(
    store: &ProfileStore,
    gpu_id: &str,
    event: &FaultEvent,
    current_boot_id: Option<&str>,
) -> bool {
    event.kmsg_ts_us.is_some_and(|ev_ts| {
        store
            .effective_reset_ts_us(gpu_id, current_boot_id)
            .is_some_and(|rst_ts| ev_ts <= rst_ts)
    })
}

/// Same as [`handle_fault_event_detailed`], but when `expected_gpu_id` is `Some(id)`, binds the
/// fault strictly to that hardware ID in a single discovery snapshot (so a moved card still
/// receives its demotion and a replacement card in the old slot can never receive it).
fn handle_fault_event_detailed_bound<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    state_path: Option<&Path>,
    event: &FaultEvent,
    filter_gpu: Option<&str>,
    expected_gpu_id: Option<&str>,
) -> io::Result<FaultApplyOutcome> {
    let gpus = backend.discover_gpus();
    let gpu = match (expected_gpu_id, event.bound_gpu_id.as_deref()) {
        (Some(expected), Some(bound)) => resolve_bound_gpu(&gpus, expected, event.bdf.as_deref())
            .filter(|g| g.matches_recorded_id(bound)),
        (Some(id), None) | (None, Some(id)) => resolve_bound_gpu(&gpus, id, event.bdf.as_deref()),
        (None, None) => resolve_fault_gpu(&gpus, event),
    };
    let Some(gpu) = gpu else {
        return Ok(FaultApplyOutcome::Unchanged);
    };
    if !matches_gpu_filter(gpu, filter_gpu)
        || !gpu.has_stable_identity()
        || !gpu.family.supports_live_calibration()
    {
        return Ok(FaultApplyOutcome::Unchanged);
    }
    let boot_id = backend.current_boot_id();
    if is_fault_before_reset(store, &gpu.id, event, boot_id.as_deref()) {
        return Ok(FaultApplyOutcome::Unchanged);
    }
    let overrides = backend.manual_overrides();
    let pmu_volt = backend.v100_pmu_volt_enabled();

    match event.kind {
        FaultKind::SmFault { xid } => {
            let Some(gpc_param) = gpu.family.gpc_map_param() else {
                return Ok(FaultApplyOutcome::Unchanged);
            };
            if overrides.is_locked(Some("v100_p0_gpc_ndiv"), Some(gpc_param), &gpu.bdf) {
                return Ok(FaultApplyOutcome::Unchanged);
            }
            let next_opt = {
                let prof = store
                    .profiles
                    .entry(gpu.id.clone())
                    .or_insert_with(|| GpuProfile::new_for_gpu(gpu));
                prof.demote_gpc(pmu_volt)
            };
            if let Some(next) = next_opt {
                eprintln!(
                    "nvdriver-tune: live Xid {xid} on {} -> demoting GPC NDIV to {next} ({:.1} MHz)",
                    gpu.bdf,
                    gpu.family.gpc_ndiv_to_mhz(next)
                );
                return persist_and_apply_demotion(
                    backend,
                    store,
                    state_path,
                    &gpu.id,
                    ClockDomain::Gpc,
                    gpc_param,
                    &gpu.bdf,
                    next,
                );
            }
        }
        FaultKind::HbmEccXid { xid } => {
            let Some(hbm_param) = gpu.family.hbm_map_param() else {
                return Ok(FaultApplyOutcome::Unchanged);
            };
            if overrides.is_locked(gpu.family.hbm_global_param(), Some(hbm_param), &gpu.bdf) {
                return Ok(FaultApplyOutcome::Unchanged);
            }
            let next_opt = {
                let prof = store
                    .profiles
                    .entry(gpu.id.clone())
                    .or_insert_with(|| GpuProfile::new_for_gpu(gpu));
                prof.demote_hbm(None, None)
            };
            if let Some(next) = next_opt {
                eprintln!(
                    "nvdriver-tune: live HBM Xid {xid} on {} -> demoting HBM NDIV to {next} ({:.1} MHz)",
                    gpu.bdf,
                    gpu.family.hbm_ndiv_to_mhz(next)
                );
                return persist_and_apply_demotion(
                    backend,
                    store,
                    state_path,
                    &gpu.id,
                    ClockDomain::Hbm,
                    hbm_param,
                    &gpu.bdf,
                    next,
                );
            }
        }
        FaultKind::HbmAdaptiveBackoff { from_ndiv, to_ndiv } => {
            let Some(hbm_param) = gpu.family.hbm_map_param() else {
                return Ok(FaultApplyOutcome::Unchanged);
            };
            if overrides.is_locked(gpu.family.hbm_global_param(), Some(hbm_param), &gpu.bdf) {
                return Ok(FaultApplyOutcome::Unchanged);
            }
            let next_opt = {
                let prof = store
                    .profiles
                    .entry(gpu.id.clone())
                    .or_insert_with(|| GpuProfile::new_for_gpu(gpu));
                if prof.hbm_ndiv == from_ndiv || prof.hbm_ndiv == 0 || prof.hbm_ndiv > to_ndiv {
                    prof.demote_hbm(Some(from_ndiv), Some(to_ndiv))
                } else {
                    None
                }
            };
            if let Some(next) = next_opt {
                eprintln!(
                    "nvdriver-tune: persisting kernel HBM backoff on {} ({from_ndiv} -> {next})",
                    gpu.bdf
                );
                return persist_and_apply_demotion(
                    backend,
                    store,
                    state_path,
                    &gpu.id,
                    ClockDomain::Hbm,
                    hbm_param,
                    &gpu.bdf,
                    next,
                );
            }
        }
        FaultKind::HbmLockFailed { ndiv } => {
            let Some(hbm_param) = gpu.family.hbm_map_param() else {
                return Ok(FaultApplyOutcome::Unchanged);
            };
            if overrides.is_locked(gpu.family.hbm_global_param(), Some(hbm_param), &gpu.bdf) {
                return Ok(FaultApplyOutcome::Unchanged);
            }
            let next_opt = {
                let prof = store
                    .profiles
                    .entry(gpu.id.clone())
                    .or_insert_with(|| GpuProfile::new_for_gpu(gpu));
                if prof.hbm_ndiv == ndiv || prof.hbm_ndiv == 0 {
                    prof.demote_hbm(Some(ndiv), None)
                } else {
                    None
                }
            };
            if let Some(next) = next_opt {
                return persist_and_apply_demotion(
                    backend,
                    store,
                    state_path,
                    &gpu.id,
                    ClockDomain::Hbm,
                    hbm_param,
                    &gpu.bdf,
                    next,
                );
            }
        }
    }

    Ok(FaultApplyOutcome::Unchanged)
}

/// Processes a single live `/dev/kmsg` fault event, persisting the demotion durably first and
/// then stepping down the affected GPU's ceiling live via sysfs.
pub fn handle_fault_event<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    state_path: Option<&Path>,
    event: &FaultEvent,
    filter_gpu: Option<&str>,
) -> io::Result<bool> {
    match handle_fault_event_detailed(backend, store, state_path, event, filter_gpu)? {
        FaultApplyOutcome::Unchanged => Ok(false),
        FaultApplyOutcome::Applied => Ok(true),
        FaultApplyOutcome::DurablePendingSync(e) => Err(e),
    }
}

/// Queued fault bound to the stable hardware identity and per-GPU reset generation observed
/// under `StateLock` when the batch was drained, so a deferred retry follows that physical card
/// across moves, never demotes a replacement occupant, and cannot reverse or corrupt a reset
/// even if calibration later rebuilds that GPU's profile.
struct BoundFaultEvent {
    gpu_id: String,
    event: FaultEvent,
    observed_reset_gen: u64,
}

/// Drains pending `/dev/kmsg` fault events and stamps the entire batch with each GPU's current
/// effective reset generation from the locked `store` snapshot so events behind a failing queue
/// head never inherit a post-reset generation on a later retry.
fn drain_and_stamp_faults<B: TuneBackend>(
    backend: &mut B,
    store: &ProfileStore,
    retry_events: &mut VecDeque<BoundFaultEvent>,
    filter_gpu: Option<&str>,
) {
    let drained = backend.drain_kmsg_events();
    if drained.is_empty() {
        return;
    }
    let gpus = backend.discover_gpus();
    let boot_id = backend.current_boot_id();
    for event in drained {
        // Only enqueue events that resolve to a stable hardware identity at drain time;
        // never defer unbound/unattributed events that could later match a new occupant.
        if let Some(gpu) = resolve_fault_gpu(&gpus, &event) {
            if gpu.has_stable_identity()
                && gpu.family.supports_live_calibration()
                && matches_gpu_filter(gpu, filter_gpu)
            {
                if is_fault_before_reset(store, &gpu.id, &event, boot_id.as_deref()) {
                    continue;
                }
                let observed_reset_gen = store.effective_reset_gen(&gpu.id);
                retry_events.push_back(BoundFaultEvent {
                    gpu_id: gpu.id.clone(),
                    event,
                    observed_reset_gen,
                });
            }
        }
    }
}

fn process_retry_events<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    persist_path: Option<&Path>,
    retry_events: &mut VecDeque<BoundFaultEvent>,
    needs_sysfs_resync: &mut bool,
    filter_gpu: Option<&str>,
) {
    if *needs_sysfs_resync {
        match reconcile_and_apply_filtered(backend, store, persist_path, filter_gpu) {
            Ok(_) => *needs_sysfs_resync = false,
            Err(e) => {
                eprintln!("nvdriver-tune: pending sysfs synchronization failed (retrying): {e}");
                return;
            }
        }
    }
    while let Some(item) = retry_events.pop_front() {
        let cur_gpu_gen = store.effective_reset_gen(&item.gpu_id);
        if cur_gpu_gen != item.observed_reset_gen {
            eprintln!(
                "nvdriver-tune: discarding pre-reset deferred fault for {} (gpu_reset_gen {} -> {})",
                item.gpu_id, item.observed_reset_gen, cur_gpu_gen
            );
            continue;
        }
        match handle_fault_event_detailed_bound(
            backend,
            store,
            persist_path,
            &item.event,
            filter_gpu,
            Some(&item.gpu_id),
        ) {
            Ok(FaultApplyOutcome::Applied | FaultApplyOutcome::Unchanged) => {}
            Ok(FaultApplyOutcome::DurablePendingSync(e)) => {
                // Demotion is already durably saved with `pending_sync_* = true`:
                // do NOT requeue `item` (which would double-demote), schedule sysfs resync instead!
                eprintln!(
                    "nvdriver-tune: demotion persisted; live sysfs write failed (will retry sync): {e}"
                );
                *needs_sysfs_resync = true;
                break;
            }
            Err(e) => {
                eprintln!("nvdriver-tune: fault demotion failed before save (retrying): {e}");
                retry_events.push_front(item);
                break;
            }
        }
    }
}

/// First wait before `watch` tries again to calibrate a card whose last calibration ended
/// without a verdict; doubles on every further such attempt up to [`CAL_RETRY_MAX`].
pub const CAL_RETRY_FIRST: Duration = Duration::from_secs(10 * 60);
pub const CAL_RETRY_MAX: Duration = Duration::from_secs(6 * 60 * 60);

/// Per-card wait between calibration attempts that end without a verdict (the clock did not
/// read back at a rung, for example under the power limit of a 250 W PCIe board, or the probe
/// could not be set up). Without it `watch` would load an idle card with the full HBM and GPC
/// probes every 30 s for ever. Kept in memory: a restart of the service tries once more, and so
/// does `nvdriver-tune reset` of the card (its reset generation changes).
#[derive(Debug, Default)]
pub struct CalibrationBackoff {
    /// Attempts without a verdict, retry time, and the card's reset generation when recorded.
    cards: BTreeMap<String, (u32, Instant, u64)>,
}

impl CalibrationBackoff {
    /// Records the cards of `report.deferred` at `now` and forgets the cards that calibrated.
    pub fn record(&mut self, report: &RunReport, store: &ProfileStore, now: Instant) {
        self.cards.retain(|id, _| {
            store
                .profiles
                .get(id)
                .is_none_or(|p| p.status == ProfileStatus::Unprofiled)
        });
        for id in &report.deferred {
            let attempts = self
                .cards
                .get(id)
                .map_or(0, |(n, _, _)| *n)
                .saturating_add(1);
            let wait = CAL_RETRY_FIRST
                .saturating_mul(1u32 << (attempts - 1).min(16))
                .min(CAL_RETRY_MAX);
            self.cards.insert(
                id.clone(),
                (attempts, now + wait, store.effective_reset_gen(id)),
            );
        }
    }

    /// Hardware IDs that must not be calibrated at `now`. `store` is the store the caller just
    /// loaded: a card reset since it was recorded is forgotten, so it calibrates again at once.
    pub fn waiting(&mut self, now: Instant, store: &ProfileStore) -> BTreeSet<String> {
        self.cards
            .retain(|id, (_, _, reset_gen)| store.effective_reset_gen(id) == *reset_gen);
        self.cards
            .iter()
            .filter(|(_, (_, until, _))| now < *until)
            .map(|(id, _)| id.clone())
            .collect()
    }
}

pub fn run_watch_loop(
    state_path: &Path,
    dry_run: bool,
    filter_gpu: Option<&str>,
) -> io::Result<()> {
    let mut backend = LinuxBackend::new(dry_run);
    if !dry_run {
        backend.ensure_kmsg()?;
    }

    let mut dry_store = if dry_run {
        Some(ProfileStore::load(state_path)?)
    } else {
        None
    };

    let mut last_cal_attempt = Instant::now() - Duration::from_secs(600);
    let cal_interval = Duration::from_secs(30);
    let mut backoff = CalibrationBackoff::default();
    let mut retry_events: VecDeque<BoundFaultEvent> = VecDeque::new();
    let mut needs_sysfs_resync = false;

    loop {
        let exhausted = bench::exhausted_teardown_gpus();
        if !exhausted.is_empty() {
            return Err(io::Error::other(format!(
                "unconfirmed CUDA context teardown exhausted retries on {}; exiting so service can restart cleanly",
                exhausted.join(", ")
            )));
        }
        if last_cal_attempt.elapsed() >= cal_interval {
            if let Some(store) = dry_store.as_mut() {
                let skip = backoff.waiting(Instant::now(), store);
                let rep =
                    calibrate_gpus_skipping(&mut backend, store, None, filter_gpu, false, &skip)?;
                backoff.record(&rep, store, Instant::now());
            } else {
                let _lock = StateLock::acquire(state_path)?;
                let mut store = ProfileStore::load(state_path)?;
                let skip = backoff.waiting(Instant::now(), &store);
                let rep = calibrate_gpus_skipping(
                    &mut backend,
                    &mut store,
                    Some(state_path),
                    filter_gpu,
                    false,
                    &skip,
                )?;
                backoff.record(&rep, &store, Instant::now());
            }
            needs_sysfs_resync = false;
            last_cal_attempt = Instant::now();
        }

        // Drain, stamp every fault in the batch against the locked store's per-GPU reset
        // generation, and process retries under one `StateLock` snapshot so a concurrent `reset`
        // can never interleave between drain and stamping.
        if let Some(store) = dry_store.as_mut() {
            drain_and_stamp_faults(&mut backend, store, &mut retry_events, filter_gpu);
            if !retry_events.is_empty() || needs_sysfs_resync {
                process_retry_events(
                    &mut backend,
                    store,
                    None,
                    &mut retry_events,
                    &mut needs_sysfs_resync,
                    filter_gpu,
                );
            }
        } else {
            let _lock = StateLock::acquire(state_path)?;
            let mut store = ProfileStore::load(state_path)?;
            drain_and_stamp_faults(&mut backend, &store, &mut retry_events, filter_gpu);
            if !retry_events.is_empty() || needs_sysfs_resync {
                process_retry_events(
                    &mut backend,
                    &mut store,
                    Some(state_path),
                    &mut retry_events,
                    &mut needs_sysfs_resync,
                    filter_gpu,
                );
            }
        }

        thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::BoardPower;
    use std::fs;

    #[test]
    fn power_observation_does_not_change_probe_guard() {
        let root = std::env::temp_dir().join(format!("nvdriver-tune-power-{}", std::process::id()));
        let proc_root = root.join("proc");
        let pci = root.join("pci");
        let bdf = "0000:81:00.0";
        let hwmon = pci.join(bdf).join("hwmon/hwmon9");
        fs::create_dir_all(&hwmon).unwrap();
        fs::create_dir_all(&proc_root).unwrap();
        fs::write(hwmon.join("power1_average"), "42000000\n").unwrap();
        let busy = || probe_busy_guard(&proc_root, &pci, bdf, Some(0), std::process::id());

        fs::write(hwmon.join("temp1_input"), "40000\n").unwrap();
        assert!(!busy());
        fs::write(hwmon.join("power1_input"), "1900000000\n").unwrap();
        assert!(!busy());
        for malformed in ["123 W\n", "-1\n", "4294967296\n"] {
            fs::write(hwmon.join("power1_input"), malformed).unwrap();
            assert_eq!(read_hwmon_sample(&pci, bdf).power, None);
            assert!(!busy());
        }
        fs::write(hwmon.join("temp1_input"), "80000\n").unwrap();
        assert!(busy());
        fs::remove_file(hwmon.join("temp1_input")).unwrap();
        assert!(busy());
        fs::remove_dir_all(root).unwrap();
    }

    struct MockBackend {
        gpus: Vec<DiscoveredGpu>,
        overrides: ManualOverrides,
        pmu_volt: bool,
        busy_bdfs: Vec<String>,
        maps: BTreeMap<String, BdfClockMap>,
        hwmon: BTreeMap<String, HwmonSample>,
        /// Optional sequence of hwmon readings popped per `read_hwmon(bdf)` before falling back to `hwmon`.
        hwmon_seq: std::cell::RefCell<BTreeMap<String, VecDeque<HwmonSample>>>,
        /// Max passing HBM NDIV per BDF (anything strictly above fails).
        max_good_hbm: BTreeMap<String, u16>,
        /// Max passing GPC NDIV per BDF (anything strictly above fails).
        max_good_gpc: BTreeMap<String, u16>,
        /// If true, next `probe_hbm` yields busy.
        yield_on_hbm: bool,
        /// Optional forced HBM probe outcome override.
        forced_hbm_outcome: Option<ProbeOutcome>,
        /// Highest GPC NDIV the driver applies; higher requests read back at this clock.
        gpc_applied_cap: Option<u16>,
        /// Optional forced GPC probe outcome override.
        forced_gpc_outcome: Option<ProbeOutcome>,
        /// What `nvml_max_sm_clock_mhz` answers.
        nvml_max_mhz: Option<u32>,
        /// Every GPC NDIV handed to `probe_gpc`, in order.
        probed_gpc: Vec<u16>,
        /// Optional forced write failure on next `write_sysfs_map` for a param.
        fail_next_write: Option<(String, bool)>,
        /// Optional forced read failure on `read_sysfs_map` for a param.
        fail_read_param: Option<String>,
        /// Number of actual `write_sysfs_map` calls per parameter.
        write_counts: BTreeMap<String, usize>,
        kmsg: Vec<FaultEvent>,
        boot_id: Option<String>,
        kmsg_clock_us: Option<u64>,
    }

    impl MockBackend {
        fn with_v100(bdf: &str, dsn: u64, max_hbm: u16, max_gpc: u16) -> Self {
            let mut max_good_hbm = BTreeMap::new();
            max_good_hbm.insert(bdf.to_string(), max_hbm);
            let mut max_good_gpc = BTreeMap::new();
            max_good_gpc.insert(bdf.to_string(), max_gpc);
            Self {
                gpus: vec![DiscoveredGpu {
                    bdf: bdf.to_string(),
                    id: format!("dsn:{dsn:016x}"),
                    dsn: Some(dsn),
                    uuid: None,
                    minor: Some(0),
                    pci_device: 0x1db5,
                    family: GpuFamily::Gv100,
                }],
                overrides: ManualOverrides::default(),
                pmu_volt: true,
                busy_bdfs: Vec::new(),
                maps: BTreeMap::new(),
                hwmon: BTreeMap::new(),
                hwmon_seq: std::cell::RefCell::new(BTreeMap::new()),
                max_good_hbm,
                max_good_gpc,
                yield_on_hbm: false,
                forced_hbm_outcome: None,
                gpc_applied_cap: None,
                forced_gpc_outcome: None,
                nvml_max_mhz: None,
                probed_gpc: Vec::new(),
                fail_next_write: None,
                fail_read_param: None,
                write_counts: BTreeMap::new(),
                kmsg: Vec::new(),
                boot_id: Some("mock-boot-1".into()),
                kmsg_clock_us: Some(1_000_000),
            }
        }
    }

    impl TuneBackend for MockBackend {
        fn discover_gpus(&self) -> Vec<DiscoveredGpu> {
            self.gpus.clone()
        }
        fn manual_overrides(&self) -> ManualOverrides {
            self.overrides.clone()
        }
        fn v100_pmu_volt_enabled(&self) -> bool {
            self.pmu_volt
        }
        fn read_hwmon(&self, bdf: &str) -> HwmonSample {
            if let Some(q) = self.hwmon_seq.borrow_mut().get_mut(bdf) {
                if let Some(sample) = q.pop_front() {
                    return sample;
                }
            }
            self.hwmon.get(bdf).copied().unwrap_or_default()
        }
        fn is_gpu_busy(&self, gpu: &DiscoveredGpu) -> bool {
            self.busy_bdfs.iter().any(|b| b == &gpu.bdf)
        }
        fn read_sysfs_map(&self, param: &str) -> io::Result<BdfClockMap> {
            if self.fail_read_param.as_deref() == Some(param) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "simulated read error",
                ));
            }
            Ok(self.maps.get(param).cloned().unwrap_or_default())
        }
        fn write_sysfs_map(
            &mut self,
            param: &str,
            entries: &BdfClockMap,
        ) -> Result<(), SysfsWriteError> {
            let formatted = entries
                .format_checked()
                .map_err(SysfsWriteError::rejected)?;
            if let Some((ref target, confirmed)) = self.fail_next_write.clone() {
                if target == param {
                    self.fail_next_write = None;
                    let err = io::Error::other("simulated write error");
                    return Err(if confirmed {
                        SysfsWriteError::rejected(err)
                    } else {
                        SysfsWriteError::uncertain(err)
                    });
                }
            }
            *self.write_counts.entry(param.to_string()).or_insert(0) += 1;
            self.maps
                .insert(param.to_string(), BdfClockMap::parse(&formatted));
            Ok(())
        }
        fn drain_kmsg_events(&mut self) -> Vec<FaultEvent> {
            std::mem::take(&mut self.kmsg)
        }
        fn requeue_kmsg_events(&mut self, mut events: Vec<FaultEvent>) {
            events.append(&mut self.kmsg);
            self.kmsg = events;
        }
        fn current_boot_id(&self) -> Option<String> {
            self.boot_id.clone()
        }
        fn current_kmsg_ts_us(&self) -> Option<u64> {
            self.kmsg_clock_us
        }
        fn settle_clock_change(&mut self, _gpu: &DiscoveredGpu, _domain: ClockDomain, _ndiv: u16) {}
        fn nvml_max_sm_clock_mhz(&self, _gpu: &DiscoveredGpu) -> Option<u32> {
            self.nvml_max_mhz
        }
        fn probe_hbm(
            &mut self,
            gpu: &DiscoveredGpu,
            ndiv: u16,
            _multi_gv100: bool,
        ) -> ProbeOutcome {
            if let Some(ref forced) = self.forced_hbm_outcome {
                return forced.clone();
            }
            if self.yield_on_hbm {
                return ProbeOutcome::YieldedBusy;
            }
            let ceiling = self.max_good_hbm.get(&gpu.bdf).copied().unwrap_or(65);
            if ndiv <= ceiling {
                ProbeOutcome::Passed {
                    metric: f32::from(ndiv) * 11.5,
                }
            } else {
                ProbeOutcome::Failed {
                    reason: format!("ECC delta at NDIV {ndiv}"),
                }
            }
        }
        fn probe_gpc(
            &mut self,
            gpu: &DiscoveredGpu,
            ndiv: u16,
            _multi_gv100: bool,
        ) -> ProbeOutcome {
            self.probed_gpc.push(ndiv);
            if let Some(ref forced) = self.forced_gpc_outcome {
                return forced.clone();
            }
            if let Some(cap) = self.gpc_applied_cap.filter(|&cap| ndiv > cap) {
                return ProbeOutcome::ClockNotApplied {
                    requested_mhz: gpu.family.gpc_ndiv_to_mhz(ndiv),
                    observed_mhz: Some(gpu.family.gpc_ndiv_to_mhz(cap) as u32),
                };
            }
            let ceiling = self.max_good_gpc.get(&gpu.bdf).copied().unwrap_or(172);
            if ndiv <= ceiling {
                ProbeOutcome::Passed {
                    metric: f32::from(ndiv) * 75.0,
                }
            } else {
                ProbeOutcome::Failed {
                    reason: format!("SM LRF Xid 48 at NDIV {ndiv}"),
                }
            }
        }
    }

    #[test]
    fn marginal_v100_bins_down_to_stock_hbm_and_1290_core() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0xdead_beef_0001, 65, 172);
        let mut store = ProfileStore::new();
        let rep = calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();
        assert_eq!(rep.calibrated_gpus, 1);

        let prof = store.profiles.get("dsn:0000deadbeef0001").unwrap();
        assert_eq!(prof.status, ProfileStatus::Calibrated);
        assert_eq!(prof.hbm_ndiv, 65);
        assert_eq!(prof.hbm_min_bad_ndiv, 67);
        assert_eq!(prof.gpc_ndiv, 172);
        assert_eq!(prof.gpc_min_bad_ndiv, 180);
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.effective_value("0000:81:00.0")),
            Some(65)
        );
        assert_eq!(
            backend
                .maps
                .get("v100_p0_gpc_ndiv_map")
                .and_then(|m| m.effective_value("0000:81:00.0")),
            Some(172)
        );
    }

    #[test]
    fn pcie_v100_never_probes_above_its_rated_boost() {
        // V100-PCIE-16GB (10de:1db4), golden silicon, NVML silent: the device ID gives 1380 MHz.
        let mut backend = MockBackend::with_v100("0000:04:00.0", 0x1db4_0001, 82, 204);
        backend.gpus[0].pci_device = 0x1db4;
        let mut store = ProfileStore::new();
        let rep = calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();
        assert_eq!(rep.calibrated_gpus, 1);
        assert_eq!(backend.probed_gpc, vec![184]);
        let prof = store.profiles.get("dsn:000000001db40001").unwrap();
        assert_eq!(prof.gpc_ndiv, 184);
        assert_eq!(
            prof.gpc_min_bad_ndiv, 0,
            "a rung never probed is not blacklisted"
        );
        assert_eq!(
            backend
                .maps
                .get("v100_p0_gpc_ndiv_map")
                .and_then(|m| m.effective_value("0000:04:00.0")),
            Some(184)
        );

        // NVML's answer wins over the device ID, in both directions.
        let mut backend = MockBackend::with_v100("0000:04:00.0", 0x1db4_0002, 82, 204);
        backend.nvml_max_mhz = Some(1380);
        let mut store = ProfileStore::new();
        calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();
        assert_eq!(
            backend.probed_gpc,
            vec![184],
            "SXM2 ID but a 1380 MHz VBIOS"
        );

        let mut backend = MockBackend::with_v100("0000:04:00.0", 0x1db4_0003, 82, 204);
        backend.gpus[0].pci_device = 0x1db4;
        backend.nvml_max_mhz = Some(1530);
        let mut store = ProfileStore::new();
        calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();
        assert_eq!(backend.probed_gpc, vec![190]);
    }

    #[test]
    fn card_with_boost_below_every_rung_skips_gpc_and_restores_isolation() {
        let mut backend = MockBackend::with_v100("0000:04:00.0", 0x1db4_0004, 82, 204);
        backend.nvml_max_mhz = Some(1200);
        let mut store = ProfileStore::new();
        let rep = calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();
        assert_eq!(rep.calibrated_gpus, 1);
        assert!(backend.probed_gpc.is_empty());
        let prof = store.profiles.get("dsn:000000001db40004").unwrap();
        assert_eq!(prof.status, ProfileStatus::Calibrated);
        assert_eq!((prof.hbm_ndiv, prof.gpc_ndiv), (82, 0));
        // The 172 isolation entry written for the HBM stage is gone again.
        assert_eq!(
            backend
                .maps
                .get("v100_p0_gpc_ndiv_map")
                .and_then(|m| m.effective_value("0000:04:00.0")),
            None
        );
    }

    #[test]
    fn calibration_without_a_verdict_is_deferred_and_backed_off() {
        let mut backend = MockBackend::with_v100("0000:04:00.0", 0x1db4_0005, 82, 204);
        backend.gpus[0].pci_device = 0x1db4;
        // Power-limited PCIe board: the SM probe reads back between rungs.
        backend.forced_gpc_outcome = Some(ProbeOutcome::ClockNotApplied {
            requested_mhz: 1380.0,
            observed_mhz: Some(1312),
        });
        let id = "dsn:000000001db40005".to_string();
        let mut store = ProfileStore::new();
        let rep = calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();
        assert_eq!(rep.calibrated_gpus, 0);
        assert_eq!(rep.deferred, vec![id.clone()]);
        assert_eq!(store.profiles[&id].status, ProfileStatus::Unprofiled);
        assert_eq!(store.profiles[&id].gpc_min_bad_ndiv, 0);

        let t0 = Instant::now();
        let mut backoff = CalibrationBackoff::default();
        backoff.record(&rep, &store, t0);
        assert!(backoff.waiting(t0, &store).contains(&id));
        assert!(backoff
            .waiting(t0 + CAL_RETRY_FIRST - Duration::from_secs(1), &store)
            .contains(&id));
        assert!(backoff.waiting(t0 + CAL_RETRY_FIRST, &store).is_empty());

        // While waiting, `watch` leaves the card alone: no probe, no map write.
        let writes_before = backend.write_counts.clone();
        backend.probed_gpc.clear();
        let skip = backoff.waiting(t0, &store);
        let rep2 =
            calibrate_gpus_skipping(&mut backend, &mut store, None, None, false, &skip).unwrap();
        assert!(rep2.deferred.is_empty());
        assert!(backend.probed_gpc.is_empty());
        assert_eq!(backend.write_counts, writes_before);

        // A second attempt without a verdict doubles the wait, capped at CAL_RETRY_MAX.
        let t1 = t0 + CAL_RETRY_FIRST;
        backoff.record(&rep, &store, t1);
        assert!(backoff.waiting(t1 + CAL_RETRY_FIRST, &store).contains(&id));
        assert!(backoff.waiting(t1 + CAL_RETRY_FIRST * 2, &store).is_empty());
        let t = t1;
        for _ in 0..20 {
            backoff.record(&rep, &store, t);
        }
        assert!(backoff.waiting(t + CAL_RETRY_MAX, &store).is_empty());
        assert!(backoff
            .waiting(t + CAL_RETRY_MAX - Duration::from_secs(1), &store)
            .contains(&id));

        // `nvdriver-tune reset` of the card ends the wait at once.
        let mut reset_store = store.clone();
        let state = std::env::temp_dir().join(format!(
            "nvdriver-tune-backoff-reset-{}.conf",
            std::process::id()
        ));
        let cleared = reset_profiles(
            &mut backend,
            &mut reset_store,
            Some(&state),
            Some(id.as_str()),
        )
        .unwrap();
        let _ = fs::remove_file(&state);
        assert_eq!(cleared, 1);
        let mut after_reset = CalibrationBackoff::default();
        after_reset.record(&rep, &store, t);
        assert!(after_reset.waiting(t, &store).contains(&id));
        assert!(after_reset.waiting(t, &reset_store).is_empty());
        assert!(
            after_reset.waiting(t, &store).is_empty(),
            "forgotten, not hidden"
        );

        // Once it calibrates, the card is forgotten.
        backend.forced_gpc_outcome = None;
        let rep3 = calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();
        assert_eq!(rep3.calibrated_gpus, 1);
        backoff.record(&rep3, &store, t);
        assert!(backoff.waiting(t, &store).is_empty());
    }

    #[test]
    fn unnamed_hbm_fault_is_the_probe_s_only_when_its_own_clock_shows_it() {
        let gv = GpuFamily::Gv100;
        let backoff = FaultKind::HbmAdaptiveBackoff {
            from_ndiv: 82,
            to_ndiv: 78,
        };
        // 82 * 13.5 = 1107 MHz, 78 * 13.5 = 1053 MHz, 65 * 13.5 = 877.5 MHz.
        let confirmed = |kind: &FaultKind, ndiv, settled, live| {
            hbm_fault_confirmed_by_clock(kind, gv, ndiv, settled, live)
        };
        assert!(confirmed(&backoff, 82, Some(1107), Some(1053)));
        assert!(
            !confirmed(&backoff, 82, Some(1107), Some(1107)),
            "another card backed off"
        );
        assert!(
            !confirmed(&backoff, 82, Some(1053), Some(1053)),
            "the card never ran 82: its clock is unchanged, not backed off"
        );
        assert!(
            !confirmed(&backoff, 82, Some(877), Some(877)),
            "still at the pre-request clock"
        );
        assert!(
            !confirmed(&backoff, 78, Some(1053), Some(1053)),
            "not from the probed rung"
        );
        assert!(
            !confirmed(&backoff, 82, None, Some(1053)),
            "no settle reading"
        );
        assert!(!confirmed(&backoff, 82, Some(1107), None), "no telemetry");
        // The kernel rolls a failed lock back to the old clock, so the clock cannot name the card.
        let lock = FaultKind::HbmLockFailed { ndiv: 82 };
        assert!(!confirmed(&lock, 82, Some(877), Some(877)));
        assert!(!confirmed(&lock, 82, Some(1107), Some(877)));
        assert!(!confirmed(
            &FaultKind::HbmEccXid { xid: 48 },
            82,
            Some(1107),
            Some(1053)
        ));
        let named = FaultEvent {
            bdf: Some("0000:05:00.0".into()),
            gpu_id: None,
            bound_gpu_id: None,
            kmsg_ts_us: None,
            kind: backoff.clone(),
        };
        assert!(!is_unattributed(&named));
        assert!(is_unattributed(&FaultEvent { bdf: None, ..named }));
    }

    /// A saved profile of `gpu` re-keyed to `id`, recording `uuid`.
    fn profile_keyed(gpu: &DiscoveredGpu, id: &str, uuid: &str) -> GpuProfile {
        let mut p = GpuProfile::new_for_gpu(gpu);
        p.id = id.into();
        p.uuid = Some(uuid.into());
        p
    }

    #[test]
    fn reset_by_the_uuid_of_a_dsn_keyed_card_removes_both_of_its_profiles() {
        // The card is discovered by its DSN; it also has a profile from when it was keyed by UUID.
        let mut backend = MockBackend::with_v100("0000:04:00.0", 0x77, 78, 184);
        backend.gpus[0].uuid = Some("GPU-aaaa".into());
        let gpu = backend.gpus[0].clone();
        let mut store = ProfileStore::new();
        for id in ["dsn:0000000000000077", "uuid:GPU-aaaa"] {
            store
                .profiles
                .insert(id.into(), profile_keyed(&gpu, id, "GPU-aaaa"));
        }

        let removed =
            reset_profiles(&mut backend, &mut store, None, Some("uuid:GPU-aaaa")).unwrap();
        assert_eq!(removed, 2);
        assert!(store.profiles.is_empty(), "{:?}", store.profiles.keys());
    }

    #[test]
    fn reset_by_the_dsn_of_a_card_now_keyed_by_uuid_removes_both_of_its_profiles() {
        // The card's DSN is shared with another board, so discovery keys it by UUID now.
        let mut backend = MockBackend::with_v100("0000:04:00.0", 0x77, 78, 184);
        backend.gpus[0].dsn = None;
        backend.gpus[0].uuid = Some("GPU-aaaa".into());
        backend.gpus[0].id = "uuid:GPU-aaaa".into();
        let gpu = backend.gpus[0].clone();
        let mut store = ProfileStore::new();
        for id in ["dsn:0000000000000077", "uuid:GPU-aaaa"] {
            store
                .profiles
                .insert(id.into(), profile_keyed(&gpu, id, "GPU-aaaa"));
        }

        let removed = reset_profiles(&mut backend, &mut store, None, Some("dsn:77")).unwrap();
        assert_eq!(removed, 2);
        assert!(store.profiles.is_empty(), "{:?}", store.profiles.keys());
    }

    #[test]
    fn reset_of_a_card_by_its_dsn_leaves_another_card_named_by_a_stale_uuid() {
        // Card A saved dsn:77 with UUID GPU-aaaa, lost its DSN readback and is keyed by that UUID.
        // Card B now reports DSN 77 (UUID GPU-bbbb); the dsn:77 profile still records GPU-aaaa.
        let mut backend = MockBackend::with_v100("0000:04:00.0", 0x77, 78, 184);
        backend.gpus[0].uuid = Some("GPU-bbbb".into());
        let mut a = backend.gpus[0].clone();
        a.bdf = "0000:05:00.0".into();
        a.dsn = None;
        a.uuid = Some("GPU-aaaa".into());
        a.id = "uuid:GPU-aaaa".into();
        a.minor = Some(1);
        backend.gpus.push(a.clone());
        let mut store = ProfileStore::new();
        let mut stale = profile_keyed(&backend.gpus[0], "dsn:0000000000000077", "GPU-aaaa");
        stale.last_bdf = "0000:04:00.0".into();
        store.profiles.insert(stale.id.clone(), stale);
        let mut own = profile_keyed(&a, "uuid:GPU-aaaa", "GPU-aaaa");
        own.record_bad_gpc(190);
        store.profiles.insert(own.id.clone(), own);

        for selector in ["0000:04:00.0", "dsn:77"] {
            let mut store = store.clone();
            reset_profiles(&mut backend, &mut store, None, Some(selector)).unwrap();
            assert!(!store.profiles.contains_key("dsn:0000000000000077"));
            assert_eq!(
                store.profiles["uuid:GPU-aaaa"].gpc_min_bad_ndiv, 190,
                "{selector}: card A keeps its profile"
            );
        }
    }

    #[test]
    fn uuid_saved_under_two_dsns_is_not_merged_into_or_reset_with_a_card_without_dsn() {
        // Two cards with different DSNs once reported the same UUID. A card that reports that UUID
        // and no DSN cannot be told to be either of them.
        let mut backend = MockBackend::with_v100("0000:04:00.0", 0x77, 78, 184);
        backend.gpus[0].dsn = None;
        backend.gpus[0].uuid = Some("GPU-aaaa".into());
        backend.gpus[0].id = "uuid:GPU-aaaa".into();
        let gpu = backend.gpus[0].clone();
        let mut store = ProfileStore::new();
        for (id, bad_gpc) in [("dsn:0000000000000077", 184), ("dsn:0000000000000088", 190)] {
            let mut p = profile_keyed(&gpu, id, "GPU-aaaa");
            p.last_bdf = "0000:05:00.0".into();
            p.record_bad_gpc(bad_gpc);
            store.profiles.insert(id.into(), p);
        }

        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        let own = &store.profiles["uuid:GPU-aaaa"];
        assert_eq!(
            (own.hbm_min_bad_ndiv, own.gpc_min_bad_ndiv),
            (0, 0),
            "neither DSN card's rejections apply"
        );

        reset_profiles(&mut backend, &mut store, None, Some("0000:04:00.0")).unwrap();
        assert!(!store.profiles.contains_key("uuid:GPU-aaaa"));
        assert!(store.profiles.contains_key("dsn:0000000000000077"));
        assert!(store.profiles.contains_key("dsn:0000000000000088"));
    }

    #[test]
    fn shared_uuid_of_another_dsn_card_neither_clears_nor_resets_this_card() {
        let mut backend = MockBackend::with_v100("0000:04:00.0", 0x77, 78, 184);
        backend.gpus[0].uuid = Some("GPU-aaaa".into());
        let mut store = ProfileStore::new();
        // A different card (DSN 0x88) saved a profile under the same UUID, with rungs rejected.
        let mut other = GpuProfile::new_for_gpu(&backend.gpus[0]);
        other.id = "dsn:0000000000000088".into();
        other.uuid = Some("GPU-aaaa".into());
        other.last_bdf = "0000:05:00.0".into();
        other.record_bad_hbm(82);
        other.record_bad_gpc(190);
        store.profiles.insert(other.id.clone(), other);

        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        let a = &store.profiles["dsn:0000000000000077"];
        assert_eq!(
            (a.hbm_min_bad_ndiv, a.gpc_min_bad_ndiv),
            (0, 0),
            "the other card's rejections do not apply"
        );
        assert!(store.profiles.contains_key("dsn:0000000000000088"));

        reset_profiles(&mut backend, &mut store, None, Some("0000:04:00.0")).unwrap();
        assert!(
            store.profiles.contains_key("dsn:0000000000000088"),
            "reset of this card leaves the other card's profile"
        );
    }

    #[test]
    fn card_rekeyed_after_a_dsn_collision_keeps_its_rejected_rungs() {
        // Card A was calibrated under its DSN (UUID recorded), HBM 82 and GPC 190 rejected.
        let mut backend = MockBackend::with_v100("0000:04:00.0", 0x77, 78, 184);
        backend.gpus[0].uuid = Some("GPU-aaaa".into());
        let mut store = ProfileStore::new();
        calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();
        let old = &store.profiles["dsn:0000000000000077"];
        assert_eq!((old.hbm_min_bad_ndiv, old.gpc_min_bad_ndiv), (82, 190));
        assert_eq!(old.uuid.as_deref(), Some("GPU-aaaa"));

        // A second card with the same DSN appears: both fall back to their UUIDs.
        let mut b = backend.gpus[0].clone();
        b.bdf = "0000:05:00.0".into();
        b.uuid = Some("GPU-bbbb".into());
        b.minor = Some(1);
        backend.gpus.push(b);
        crate::gpu::drop_colliding_identities(&mut backend.gpus);
        assert_eq!(backend.gpus[0].id, "uuid:GPU-aaaa");
        reconcile_and_apply(&mut backend, &mut store, None).unwrap();

        let a = &store.profiles["uuid:GPU-aaaa"];
        assert_eq!(
            a.status,
            ProfileStatus::Unprofiled,
            "ceilings are not copied"
        );
        assert_eq!((a.hbm_min_bad_ndiv, a.gpc_min_bad_ndiv), (82, 190));
        assert!(!a.is_hbm_allowed(82) && a.is_hbm_allowed(78));
        let b = &store.profiles["uuid:GPU-bbbb"];
        assert_eq!(
            (b.hbm_min_bad_ndiv, b.gpc_min_bad_ndiv),
            (0, 0),
            "the other card inherits nothing"
        );

        // Under its UUID, A now also rejects GPC 184. Then the second card leaves and A is keyed by
        // its DSN again: the old profile's 184 ceiling is now rejected, so it is dropped.
        store
            .profiles
            .get_mut("uuid:GPU-aaaa")
            .unwrap()
            .record_bad_gpc(184);
        backend.gpus.truncate(1);
        backend.gpus[0].dsn = Some(0x77);
        backend.gpus[0].id = "dsn:0000000000000077".into();
        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        let back = &store.profiles["dsn:0000000000000077"];
        assert_eq!(back.gpc_min_bad_ndiv, 184);
        assert_eq!(
            back.gpc_ndiv, 0,
            "the rejected 184 ceiling is not applied again"
        );
        assert_eq!(
            back.hbm_ndiv, 78,
            "the HBM ceiling is still allowed and kept"
        );
        assert_eq!(back.status, ProfileStatus::Unprofiled);
        assert_ne!(
            backend
                .maps
                .get("v100_p0_gpc_ndiv_map")
                .and_then(|m| m.effective_value("0000:04:00.0")),
            Some(184)
        );

        // `reset --gpu` removes the card's profiles under both keys.
        let cleared = reset_profiles(&mut backend, &mut store, None, Some("0000:04:00.0")).unwrap();
        assert_eq!(cleared, 2);
        assert!(!store.profiles.contains_key("uuid:GPU-aaaa"));
        assert!(!store.profiles.contains_key("dsn:0000000000000077"));
        assert!(store.profiles.contains_key("uuid:GPU-bbbb"));
    }

    #[test]
    fn golden_v100_follows_slot_move_and_retires_old_bdf_map_entry() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0xaaaa_bbbb_0002, 82, 190);
        let mut store = ProfileStore::new();
        calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();

        let prof = store.profiles.get("dsn:0000aaaabbbb0002").unwrap();
        assert_eq!(prof.hbm_ndiv, 82);
        assert_eq!(prof.gpc_ndiv, 190);

        // Move the physical GPU to a different PCIe slot while module remains loaded:
        // old BDF entry MUST be retired so a successor card in 81:00.0 never inherits 82/190!
        backend.gpus[0].bdf = "0000:b3:00.0".into();
        let rep = reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        assert_eq!(rep.applied_gpus, 1);
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.effective_value("0000:81:00.0")),
            None
        );
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.effective_value("0000:b3:00.0")),
            Some(82)
        );
        assert_eq!(
            backend
                .maps
                .get("v100_p0_gpc_ndiv_map")
                .and_then(|m| m.effective_value("0000:81:00.0")),
            None
        );
        assert_eq!(
            backend
                .maps
                .get("v100_p0_gpc_ndiv_map")
                .and_then(|m| m.effective_value("0000:b3:00.0")),
            Some(190)
        );
    }

    #[test]
    fn yield_on_user_open_restores_gpc_isolation_and_does_not_blacklist() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1111_2222_3333, 82, 190);
        // Simulate forced recalibration of a card already running GPC 190.
        let mut gpc_map = BdfClockMap::default();
        gpc_map.set_exact("0000:81:00.0", 190).unwrap();
        backend.maps.insert("v100_p0_gpc_ndiv_map".into(), gpc_map);
        backend.yield_on_hbm = true;

        let mut store = ProfileStore::new();
        let rep = calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();
        assert_eq!(rep.calibrated_gpus, 0);
        assert_eq!(rep.skipped_busy, 1);

        // GPC isolation (`172`) must be restored back to `190` on early HBM yield!
        assert_eq!(
            backend
                .maps
                .get("v100_p0_gpc_ndiv_map")
                .and_then(|m| m.effective_value("0000:81:00.0")),
            Some(190)
        );
        let prof = store.profiles.get("dsn:0000111122223333").unwrap();
        assert_eq!(prof.status, ProfileStatus::Unprofiled);
        assert_eq!(prof.hbm_min_bad_ndiv, 0);
        assert_eq!(prof.testing_domain, ClockDomain::None);

        // Once user finishes and GPU goes idle, calibration succeeds at full 82/190.
        backend.yield_on_hbm = false;
        let rep2 = calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();
        assert_eq!(rep2.calibrated_gpus, 1);
        let prof2 = store.profiles.get("dsn:0000111122223333").unwrap();
        assert_eq!(prof2.hbm_ndiv, 82);
        assert_eq!(prof2.gpc_ndiv, 190);
    }

    #[test]
    fn exhausted_ladder_marks_failed_not_calibrated() {
        // Max good HBM is 0 -> even floor (65) fails!
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x5555, 0, 190);
        let mut store = ProfileStore::new();
        let rep = calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();
        assert_eq!(rep.calibrated_gpus, 0);

        let prof = store.profiles.get("dsn:0000000000005555").unwrap();
        assert_eq!(prof.status, ProfileStatus::Failed);
        assert_eq!(prof.hbm_ndiv, 0);
        assert_eq!(prof.hbm_min_bad_ndiv, 65);
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.effective_value("0000:81:00.0")),
            None
        );
    }

    #[test]
    fn setup_error_and_clock_not_applied_do_not_blacklist_or_certify() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x6666, 82, 190);
        backend.forced_hbm_outcome = Some(ProbeOutcome::SetupError {
            reason: "cuInit failed: 100".into(),
        });
        let mut store = ProfileStore::new();
        let rep = calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();
        assert_eq!(rep.calibrated_gpus, 0);
        let prof = store.profiles.get("dsn:0000000000006666").unwrap();
        assert_eq!(prof.status, ProfileStatus::Unprofiled);
        assert_eq!(prof.hbm_min_bad_ndiv, 0);

        backend.forced_hbm_outcome = Some(ProbeOutcome::ClockNotApplied {
            requested_mhz: 1107.0,
            observed_mhz: Some(877),
        });
        let rep2 = calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();
        assert_eq!(rep2.calibrated_gpus, 0);
        let prof2 = store.profiles.get("dsn:0000000000006666").unwrap();
        assert_eq!(prof2.status, ProfileStatus::Unprofiled);
        assert_eq!(prof2.hbm_min_bad_ndiv, 0);
    }

    #[test]
    fn capped_gpc_clock_steps_down_to_the_rung_the_driver_applies() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x6667, 82, 190);
        backend.gpc_applied_cap = Some(172);
        let mut store = ProfileStore::new();
        let rep = calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();
        assert_eq!(rep.calibrated_gpus, 1);
        let prof = store.profiles.get("dsn:0000000000006667").unwrap();
        assert_eq!(prof.gpc_ndiv, 172);
        assert_eq!(prof.gpc_min_bad_ndiv, 0);
        assert_eq!(prof.pending_restore_gpc, None);
        assert_eq!(
            backend.maps["v100_p0_gpc_ndiv_map"].exact_value("0000:81:00.0"),
            Some(172)
        );
    }

    #[test]
    fn gpc_clock_between_rungs_is_neither_certified_nor_failed() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x6668, 82, 190);
        backend.gpc_applied_cap = Some(182);
        let mut store = ProfileStore::new();
        let rep = calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();
        assert_eq!(rep.calibrated_gpus, 0);
        let prof = store.profiles.get("dsn:0000000000006668").unwrap();
        assert_eq!(prof.status, ProfileStatus::Unprofiled);
        assert_eq!(prof.gpc_ndiv, 0);
        assert_eq!(prof.gpc_min_bad_ndiv, 0);
        assert_eq!(prof.pending_restore_gpc, None);
        assert_eq!(
            backend
                .maps
                .get("v100_p0_gpc_ndiv_map")
                .and_then(|m| m.exact_value("0000:81:00.0")),
            None
        );
    }

    #[test]
    fn gp100_ga100_and_bdf_only_devices_are_not_calibrated_or_restored() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1, 82, 190);
        backend.gpus = vec![
            DiscoveredGpu {
                bdf: "0000:01:00.0".into(),
                id: "dsn:00000000000000a1".into(),
                dsn: Some(0xa1),
                uuid: None,
                minor: Some(0),
                pci_device: 0x20b0,
                family: GpuFamily::Ga100,
            },
            DiscoveredGpu {
                bdf: "0000:02:00.0".into(),
                id: "dsn:00000000000000b1".into(),
                dsn: Some(0xb1),
                uuid: None,
                minor: Some(1),
                pci_device: 0x15f8,
                family: GpuFamily::Gp100,
            },
            DiscoveredGpu {
                bdf: "0000:03:00.0".into(),
                id: "bdf:0000:03:00.0".into(),
                dsn: None,
                uuid: None,
                minor: Some(2),
                pci_device: 0x1db5,
                family: GpuFamily::Gv100,
            },
        ];
        // Pre-populate a stale BDF-only profile to prove startup never applies it.
        let mut store = ProfileStore::new();
        let mut stale = GpuProfile::new_for_gpu(&backend.gpus[2]);
        stale.hbm_ndiv = 82;
        stale.status = ProfileStatus::Calibrated;
        store.profiles.insert(stale.id.clone(), stale);

        let rep = calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();
        assert_eq!(rep.calibrated_gpus, 0);
        assert_eq!(rep.applied_gpus, 0);
        assert!(backend.maps.is_empty());
    }

    #[test]
    fn live_xid_and_gpu_id_xid48_and_backoff_demote_and_persist() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x4444_5555_6666, 82, 190);
        let mut store = ProfileStore::new();
        // Also test filtering by DSN ID!
        calibrate_gpus(
            &mut backend,
            &mut store,
            None,
            Some("dsn:0000444455556666"),
            false,
        )
        .unwrap();

        // Live SM Xid 48 demotes GPC 190 -> 184 immediately.
        let sm_ev = FaultEvent {
            bdf: Some("0000:81:00.0".into()),
            gpu_id: None,
            bound_gpu_id: None,
            kmsg_ts_us: None,
            kind: FaultKind::SmFault { xid: 48 },
        };
        assert!(handle_fault_event(&mut backend, &mut store, None, &sm_ev, None).unwrap());
        let prof = store.profiles.get("dsn:0000444455556666").unwrap();
        assert_eq!(prof.gpc_ndiv, 184);
        assert_eq!(prof.gpc_min_bad_ndiv, 190);
        assert_eq!(prof.demotions, 1);

        // Live GPU-ID HBM Xid 48 (as emitted by `nv_rs_ecc_dbe_xid_log`) demotes HBM 82 -> 78.
        let gpu_id_ev = FaultEvent {
            bdf: None,
            gpu_id: Some(0x0000_8100),
            bound_gpu_id: None,
            kmsg_ts_us: None,
            kind: FaultKind::HbmEccXid { xid: 48 },
        };
        assert!(handle_fault_event(&mut backend, &mut store, None, &gpu_id_ev, None).unwrap());
        let prof = store.profiles.get("dsn:0000444455556666").unwrap();
        assert_eq!(prof.hbm_ndiv, 78);
        assert_eq!(prof.hbm_min_bad_ndiv, 82);

        // Sole GV100 unattributed HBM adaptive backoff 78 -> 74 persists 74.
        let hbm_ev = FaultEvent {
            bdf: None,
            gpu_id: None,
            bound_gpu_id: None,
            kmsg_ts_us: None,
            kind: FaultKind::HbmAdaptiveBackoff {
                from_ndiv: 78,
                to_ndiv: 74,
            },
        };
        assert!(handle_fault_event(&mut backend, &mut store, None, &hbm_ev, None).unwrap());
        let prof = store.profiles.get("dsn:0000444455556666").unwrap();
        assert_eq!(prof.hbm_ndiv, 74);
        assert_eq!(prof.hbm_min_bad_ndiv, 78);
        assert_eq!(prof.demotions, 3);
    }

    #[test]
    fn functionless_xid_resolves_to_unique_nonzero_function_gpu() {
        let mut backend = MockBackend::with_v100("0000:81:00.1", 0x7777, 82, 190);
        let mut store = ProfileStore::new();
        calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();

        let ev = FaultEvent {
            bdf: Some("0000:81:00".into()),
            gpu_id: None,
            bound_gpu_id: None,
            kmsg_ts_us: None,
            kind: FaultKind::SmFault { xid: 48 },
        };
        assert!(handle_fault_event(&mut backend, &mut store, None, &ev, None).unwrap());
        assert_eq!(
            store.profiles.get("dsn:0000000000007777").unwrap().gpc_ndiv,
            184
        );
    }

    #[test]
    fn functionless_xid_on_shared_device_requires_unique_match() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x8880, 82, 190);
        backend.gpus.push(DiscoveredGpu {
            bdf: "0000:81:00.1".into(),
            id: "dsn:0000000000008881".into(),
            dsn: Some(0x8881),
            uuid: None,
            minor: Some(1),
            pci_device: 0x1db5,
            family: GpuFamily::Gv100,
        });
        backend.max_good_hbm.insert("0000:81:00.1".into(), 82);
        backend.max_good_gpc.insert("0000:81:00.1".into(), 190);
        let mut store = ProfileStore::new();
        calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();

        // Both functions share `0000:81:00`, so a functionless Xid must not guess `.0`.
        let functionless = FaultEvent {
            bdf: Some("0000:81:00".into()),
            gpu_id: None,
            bound_gpu_id: None,
            kmsg_ts_us: None,
            kind: FaultKind::SmFault { xid: 48 },
        };
        assert!(!handle_fault_event(&mut backend, &mut store, None, &functionless, None).unwrap());
        assert_eq!(store.profiles["dsn:0000000000008880"].gpc_ndiv, 190);
        assert_eq!(store.profiles["dsn:0000000000008881"].gpc_ndiv, 190);

        // An explicit non-zero function address still demotes only that function.
        let explicit_func1 = FaultEvent {
            bdf: Some("0000:81:00.1".into()),
            gpu_id: None,
            bound_gpu_id: None,
            kmsg_ts_us: None,
            kind: FaultKind::SmFault { xid: 48 },
        };
        assert!(handle_fault_event(&mut backend, &mut store, None, &explicit_func1, None).unwrap());
        assert_eq!(store.profiles["dsn:0000000000008880"].gpc_ndiv, 190);
        assert_eq!(store.profiles["dsn:0000000000008881"].gpc_ndiv, 184);
    }

    #[test]
    fn multi_gpu_unattributed_hbm_fault_does_not_guess_or_demote() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1001, 82, 190);
        backend.gpus.push(DiscoveredGpu {
            bdf: "0000:82:00.0".into(),
            id: "dsn:0000000000001002".into(),
            dsn: Some(0x1002),
            uuid: None,
            minor: Some(1),
            pci_device: 0x1db5,
            family: GpuFamily::Gv100,
        });
        backend.max_good_hbm.insert("0000:82:00.0".into(), 82);
        backend.max_good_gpc.insert("0000:82:00.0".into(), 190);

        let mut store = ProfileStore::new();
        calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();

        // Unattributed backoff (bdf: None) on a 2-GV100 host MUST NOT guess or demote either GPU.
        let unattr = FaultEvent {
            bdf: None,
            gpu_id: None,
            bound_gpu_id: None,
            kmsg_ts_us: None,
            kind: FaultKind::HbmAdaptiveBackoff {
                from_ndiv: 82,
                to_ndiv: 78,
            },
        };
        assert!(!handle_fault_event(&mut backend, &mut store, None, &unattr, None).unwrap());
        assert_eq!(
            store.profiles.get("dsn:0000000000001001").unwrap().hbm_ndiv,
            82
        );
        assert_eq!(
            store.profiles.get("dsn:0000000000001002").unwrap().hbm_ndiv,
            82
        );

        // Attributed backoff (bdf: Some) demotes ONLY the named GPU.
        let attr = FaultEvent {
            bdf: Some("0000:82:00.0".into()),
            gpu_id: None,
            bound_gpu_id: None,
            kmsg_ts_us: None,
            kind: FaultKind::HbmAdaptiveBackoff {
                from_ndiv: 82,
                to_ndiv: 78,
            },
        };
        assert!(handle_fault_event(&mut backend, &mut store, None, &attr, None).unwrap());
        assert_eq!(
            store.profiles.get("dsn:0000000000001001").unwrap().hbm_ndiv,
            82
        );
        assert_eq!(
            store.profiles.get("dsn:0000000000001002").unwrap().hbm_ndiv,
            78
        );
    }

    #[test]
    fn apply_detects_autonomous_driver_backoff_and_skips_noop_rewrites() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x9999, 82, 190);
        let mut store = ProfileStore::new();
        calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();

        // No-op apply when hwmon matches 82 (1107 MHz): must NOT write sysfs map again!
        backend.hwmon.insert(
            "0000:81:00.0".into(),
            HwmonSample {
                mem_clock_mhz: Some(1107),
                ..Default::default()
            },
        );
        let writes_before = backend
            .write_counts
            .get("v100_hbm_ndiv_map")
            .copied()
            .unwrap_or(0);
        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        assert_eq!(
            backend
                .write_counts
                .get("v100_hbm_ndiv_map")
                .copied()
                .unwrap_or(0),
            writes_before
        );

        // Now simulate driver autonomous backoff to NDIV 78 (1053 MHz) while watch was down:
        // startup apply must sync profile downward to 78 instead of re-applying 82!
        backend.hwmon.insert(
            "0000:81:00.0".into(),
            HwmonSample {
                mem_clock_mhz: Some(1053),
                ..Default::default()
            },
        );
        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        let prof = store.profiles.get("dsn:0000000000009999").unwrap();
        assert_eq!(prof.hbm_ndiv, 78);
        assert_eq!(prof.hbm_min_bad_ndiv, 82);
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.effective_value("0000:81:00.0")),
            Some(78)
        );
    }

    #[test]
    fn failed_sysfs_write_during_fault_demotion_persists_lower_ceiling_first() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x8888, 82, 190);
        let mut store = ProfileStore::new();
        calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();

        let tmp_state = std::env::temp_dir().join(format!(
            "nvdriver_tune_demote_test_{}.conf",
            crate::sys::current_pid()
        ));
        store.save_atomic(&tmp_state).unwrap();

        backend.fail_next_write = Some(("v100_hbm_ndiv_map".into(), true));
        let ev = FaultEvent {
            bdf: Some("0000:81:00.0".into()),
            gpu_id: None,
            bound_gpu_id: None,
            kmsg_ts_us: None,
            kind: FaultKind::HbmEccXid { xid: 63 },
        };
        assert!(handle_fault_event(&mut backend, &mut store, Some(&tmp_state), &ev, None).is_err());

        // Even though the sysfs write failed, the demoted ceiling (78) + pending_sync_hbm
        // were persisted to disk first, so restart applies 78 rather than replaying 82!
        let mut reloaded = ProfileStore::load(&tmp_state).unwrap();
        let prof = reloaded.profiles.get("dsn:0000000000008888").unwrap();
        assert_eq!(prof.hbm_ndiv, 78);
        assert!(prof.pending_sync_hbm);
        assert!(!prof.pending_sync_gpc);

        reconcile_and_apply(&mut backend, &mut reloaded, Some(&tmp_state)).unwrap();
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.effective_value("0000:81:00.0")),
            Some(78)
        );
        assert!(
            !reloaded
                .profiles
                .get("dsn:0000000000008888")
                .unwrap()
                .pending_sync_hbm
        );

        let _ = std::fs::remove_file(&tmp_state);
    }

    #[test]
    fn retry_after_sysfs_write_failure_syncs_without_double_demoting() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x8899, 82, 190);
        let mut store = ProfileStore::new();
        calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();

        backend.fail_next_write = Some(("v100_hbm_ndiv_map".into(), true));
        let mut retry_events = VecDeque::from([BoundFaultEvent {
            gpu_id: "dsn:0000000000008899".into(),
            event: FaultEvent {
                bdf: Some("0000:81:00.0".into()),
                gpu_id: None,
                bound_gpu_id: None,
                kmsg_ts_us: None,
                kind: FaultKind::HbmEccXid { xid: 63 },
            },
            observed_reset_gen: store.effective_reset_gen("dsn:0000000000008899"),
        }]);
        let mut needs_resync = false;

        // First call commits 82 -> 78 durably, fails sysfs write, and marks `needs_resync = true`
        // WITHOUT putting the FaultEvent back on `retry_events`.
        process_retry_events(
            &mut backend,
            &mut store,
            None,
            &mut retry_events,
            &mut needs_resync,
            None,
        );
        assert!(retry_events.is_empty());
        assert!(needs_resync);
        assert_eq!(
            store.profiles.get("dsn:0000000000008899").unwrap().hbm_ndiv,
            78
        );

        // Second call retries ONLY sysfs sync and leaves the GPU at 78 (not double-demoted to 74!).
        process_retry_events(
            &mut backend,
            &mut store,
            None,
            &mut retry_events,
            &mut needs_resync,
            None,
        );
        assert!(!needs_resync);
        let prof = store.profiles.get("dsn:0000000000008899").unwrap();
        assert_eq!(prof.hbm_ndiv, 78);
        assert_eq!(prof.demotions, 1);
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.effective_value("0000:81:00.0")),
            Some(78)
        );
    }

    #[test]
    fn durable_pending_retire_bdf_survives_failed_map_write_and_retries() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x9901, 82, 190);
        let mut store = ProfileStore::new();
        calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();

        // Card moves to 0000:b3:00.0, and the first map write fails.
        backend.gpus[0].bdf = "0000:b3:00.0".into();
        backend.fail_next_write = Some(("v100_p0_gpc_ndiv_map".into(), true));
        assert!(reconcile_and_apply(&mut backend, &mut store, None).is_err());

        // `pending_retire_bdfs` MUST retain all unfinished old slots across repeated moves.
        assert_eq!(
            store
                .profiles
                .get("dsn:0000000000009901")
                .unwrap()
                .pending_retire_bdfs,
            vec!["0000:81:00.0".to_string()]
        );

        // Move a second time before the first retirement finishes: BOTH old slots must be retained!
        backend.gpus[0].bdf = "0000:c4:00.0".into();
        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        assert!(store
            .profiles
            .get("dsn:0000000000009901")
            .unwrap()
            .pending_retire_bdfs
            .is_empty());
        assert_eq!(
            backend
                .maps
                .get("v100_p0_gpc_ndiv_map")
                .and_then(|m| m.effective_value("0000:81:00.0")),
            None
        );
        assert_eq!(
            backend
                .maps
                .get("v100_p0_gpc_ndiv_map")
                .and_then(|m| m.effective_value("0000:b3:00.0")),
            None
        );
        assert_eq!(
            backend
                .maps
                .get("v100_p0_gpc_ndiv_map")
                .and_then(|m| m.effective_value("0000:c4:00.0")),
            Some(190)
        );
    }

    #[test]
    fn queued_fault_drained_before_probe_prevents_writing_blacklisted_candidate() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x9902, 82, 190);
        // Queue an attributed backoff 82 -> 78 before calibration starts.
        backend.kmsg.push(FaultEvent {
            bdf: Some("0000:81:00.0".into()),
            gpu_id: None,
            bound_gpu_id: None,
            kmsg_ts_us: None,
            kind: FaultKind::HbmAdaptiveBackoff {
                from_ndiv: 82,
                to_ndiv: 78,
            },
        });
        let mut store = ProfileStore::new();
        calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();

        // Candidate 82 must have been skipped (blacklisted by the queued fault); 78 selected.
        let prof = store.profiles.get("dsn:0000000000009902").unwrap();
        assert_eq!(prof.hbm_min_bad_ndiv, 82);
        assert_eq!(prof.hbm_ndiv, 78);
    }

    #[test]
    fn respects_manual_modprobe_overrides_and_pmu_volt_cap() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x7777_8888_9999, 82, 190);
        backend.pmu_volt = false;
        backend.overrides.global_params.push("v100_hbm_ndiv".into());
        let mut store = ProfileStore::new();
        calibrate_gpus(&mut backend, &mut store, None, None, false).unwrap();

        assert!(!backend.maps.contains_key("v100_hbm_ndiv_map"));
        assert_eq!(
            backend
                .maps
                .get("v100_p0_gpc_ndiv_map")
                .and_then(|m| m.effective_value("0000:81:00.0")),
            Some(172)
        );
    }

    #[test]
    fn confirmed_write_rejection_clears_crash_breadcrumb() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x7777, 82, 190);
        let mut store = ProfileStore::new();
        backend.fail_next_write = Some(("v100_hbm_ndiv_map".into(), true));

        assert!(calibrate_gpus(&mut backend, &mut store, None, None, false).is_err());
        let prof = store.profiles.get("dsn:0000000000007777").unwrap();
        assert_eq!(prof.testing_domain, ClockDomain::None);
        assert_eq!(prof.testing_ndiv, 0);
        assert_eq!(prof.hbm_min_bad_ndiv, 0);
    }

    #[test]
    fn uncertain_write_failure_retains_crash_breadcrumb() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x7778, 82, 190);
        let mut store = ProfileStore::new();
        backend.fail_next_write = Some(("v100_hbm_ndiv_map".into(), false));

        assert!(calibrate_gpus(&mut backend, &mut store, None, None, false).is_err());
        let prof = store.profiles.get("dsn:0000000000007778").unwrap();
        assert_eq!(prof.testing_domain, ClockDomain::Hbm);
        assert_eq!(prof.testing_ndiv, 82);
    }

    #[test]
    fn crash_recovery_pending_sync_without_map_entry_applies_target_without_blacklisting() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x7779, 82, 190);
        // Simulate process death after saving NDIV 82 breadcrumb and BEFORE writing sysfs map:
        // live sysfs map has no entry for 0000:81:00.0, and hwmon reports stock 877 MHz.
        backend.hwmon.insert(
            "0000:81:00.0".into(),
            HwmonSample {
                mem_clock_mhz: Some(877),
                gpc_clock_mhz: Some(1290),
                gpu_util_pct: Some(0),
                mem_util_pct: Some(0),
                temp_c: Some(40),
                power: Some(BoardPower::LegacyUnqualified(50_000)),
            },
        );
        let mut store = ProfileStore::new();
        let mut prof = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof.status = ProfileStatus::Probing;
        prof.testing_domain = ClockDomain::Hbm;
        prof.testing_ndiv = 82;
        store.profiles.insert(prof.id.clone(), prof);

        let rep = reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        assert_eq!(rep.reconciled_crashes, 1);
        let prof = store.profiles.get("dsn:0000000000007779").unwrap();
        // Must apply 78 (NOT falsely treat stock 877 MHz as backoff from 78 and blacklist 78!).
        assert_eq!(prof.hbm_ndiv, 78);
        assert_eq!(prof.hbm_min_bad_ndiv, 82);
        assert!(!prof.pending_sync_hbm);
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.exact_value("0000:81:00.0")),
            Some(78)
        );
    }

    #[test]
    fn gpc_restore_fallback_applies_disabled_pmu_cap_and_preserves_enabled_pmu() {
        // Case 1: PMU voltage disabled -> fallback from blacklisted Set(190) must cap 184 -> 172.
        let mut backend_off = MockBackend::with_v100("0000:81:00.0", 0x777a, 82, 190);
        backend_off.pmu_volt = false;
        let mut store_off = ProfileStore::new();
        let mut prof_off = GpuProfile::new_for_gpu(&backend_off.gpus[0]);
        prof_off.gpc_ndiv = 184;
        prof_off.gpc_min_bad_ndiv = 190;
        prof_off.pending_restore_gpc = Some(RestoreTarget::Set(190));
        store_off.profiles.insert(prof_off.id.clone(), prof_off);

        reconcile_and_apply(&mut backend_off, &mut store_off, None).unwrap();
        assert_eq!(
            backend_off
                .maps
                .get("v100_p0_gpc_ndiv_map")
                .and_then(|m| m.exact_value("0000:81:00.0")),
            Some(172)
        );
        assert_eq!(
            store_off
                .profiles
                .get("dsn:000000000000777a")
                .unwrap()
                .pending_restore_gpc,
            None
        );

        // Case 2: PMU voltage enabled -> fallback preserves uncapped 184.
        let mut backend_on = MockBackend::with_v100("0000:81:00.0", 0x777b, 82, 190);
        backend_on.pmu_volt = true;
        let mut store_on = ProfileStore::new();
        let mut prof_on = GpuProfile::new_for_gpu(&backend_on.gpus[0]);
        prof_on.gpc_ndiv = 184;
        prof_on.gpc_min_bad_ndiv = 190;
        prof_on.pending_restore_gpc = Some(RestoreTarget::Set(190));
        store_on.profiles.insert(prof_on.id.clone(), prof_on);

        reconcile_and_apply(&mut backend_on, &mut store_on, None).unwrap();
        assert_eq!(
            backend_on
                .maps
                .get("v100_p0_gpc_ndiv_map")
                .and_then(|m| m.exact_value("0000:81:00.0")),
            Some(184)
        );
    }

    #[test]
    fn reset_normalizes_historical_bdfs_before_successor_occupancy_check() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0xaaaa, 82, 190);
        backend.gpus.push(DiscoveredGpu {
            bdf: "0000:82:00.0".into(),
            id: "dsn:000000000000bbbb".into(),
            dsn: Some(0xbbbb),
            uuid: None,
            minor: Some(1),
            pci_device: 0x1db5,
            family: GpuFamily::Gv100,
        });
        let mut hbm_map = BdfClockMap::default();
        hbm_map.set_exact("0000:81:00.0", 78).unwrap();
        hbm_map.set_exact("0000:82:00.0", 82).unwrap();
        backend.maps.insert("v100_hbm_ndiv_map".into(), hbm_map);

        let mut store = ProfileStore::new();
        let mut prof_a = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof_a.hbm_ndiv = 78;
        let mut prof_b = GpuProfile::new_for_gpu(&backend.gpus[1]);
        prof_b.hbm_ndiv = 82;
        // Noncanonical historical BDFs pointing at GPU A's current slot `0000:81:00.0`.
        prof_b.last_bdf = "0000:81:0.0".into();
        prof_b.pending_retire_bdfs = vec!["0000:81:0.0".into()];
        store.profiles.insert(prof_a.id.clone(), prof_a);
        store.profiles.insert(prof_b.id.clone(), prof_b);

        let cleared = reset_profiles(&mut backend, &mut store, None, Some("0000:82:00.0")).unwrap();
        assert_eq!(cleared, 1);
        assert!(store.profiles.contains_key("dsn:000000000000aaaa"));
        assert!(!store.profiles.contains_key("dsn:000000000000bbbb"));
        // GPU A's override at 0000:81:00.0 MUST remain untouched; GPU B's at 0000:82:00.0 cleared.
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.exact_value("0000:81:00.0")),
            Some(78)
        );
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.exact_value("0000:82:00.0")),
            None
        );
    }

    #[test]
    fn reset_commits_durable_intent_before_sysfs_and_recovers_after_failed_cleanup() {
        let state_path = std::env::temp_dir().join(format!(
            "nvdriver_tune_reset_durable_test_{}.conf",
            crate::sys::current_pid()
        ));
        let _ = std::fs::remove_file(&state_path);

        let mut backend = MockBackend::with_v100("0000:81:00.0", 0xcccc, 82, 190);
        let mut hbm_map = BdfClockMap::default();
        hbm_map.set_exact("0000:81:00.0", 82).unwrap();
        backend.maps.insert("v100_hbm_ndiv_map".into(), hbm_map);

        let mut store = ProfileStore::new();
        let mut prof = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof.status = ProfileStatus::Calibrated;
        prof.hbm_ndiv = 82;
        store.profiles.insert(prof.id.clone(), prof);
        store.save_atomic(&state_path).unwrap();

        // Fail the sysfs write during reset: profile deletion + durable reset intent MUST already
        // be persisted on disk so the watcher cannot replay the old profile.
        backend.fail_next_write = Some(("v100_hbm_ndiv_map".into(), false));
        assert!(reset_profiles(
            &mut backend,
            &mut store,
            Some(&state_path),
            Some("0000:81:00.0"),
        )
        .is_err());

        let reloaded = ProfileStore::load(&state_path).unwrap();
        assert!(reloaded.profiles.is_empty());
        assert_eq!(
            reloaded.pending_reset_bdfs,
            vec![PendingReset {
                family: GpuFamily::Gv100,
                bdf: "0000:81:00.0".to_string(),
                gpu_ids: vec!["dsn:000000000000cccc".to_string()],
            }]
        );

        // Next reconcile/apply cycle completes live cleanup and clears durable reset intent.
        let mut store2 = reloaded;
        reconcile_and_apply(&mut backend, &mut store2, Some(&state_path)).unwrap();
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.exact_value("0000:81:00.0")),
            None
        );
        let after = ProfileStore::load(&state_path).unwrap();
        let prof_after = after.profiles.get("dsn:000000000000cccc").unwrap();
        assert_eq!(prof_after.status, ProfileStatus::Unprofiled);
        assert_eq!(prof_after.hbm_ndiv, 0);
        assert!(after.pending_reset_bdfs.is_empty());

        let _ = std::fs::remove_file(&state_path);
    }

    #[test]
    fn filtered_watch_keeps_slot_retirement_pending_until_successor_replaces_stale_entry() {
        // V100 A moved from 0000:81:00.0 -> 0000:82:00.0; V100 B now sits at 0000:81:00.0 with
        // saved GPC ceiling 172, while A's stale 190 entry is still live at 0000:81:00.0.
        let mut backend = MockBackend::with_v100("0000:82:00.0", 0x1001, 82, 190);
        backend.gpus.push(DiscoveredGpu {
            bdf: "0000:81:00.0".into(),
            id: "dsn:0000000000001002".into(),
            dsn: Some(0x1002),
            uuid: None,
            minor: Some(1),
            pci_device: 0x1db5,
            family: GpuFamily::Gv100,
        });
        let mut gpc_map = BdfClockMap::default();
        gpc_map.set_exact("0000:81:00.0", 190).unwrap();
        backend.maps.insert("v100_p0_gpc_ndiv_map".into(), gpc_map);

        let mut store = ProfileStore::new();
        let mut prof_a = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof_a.gpc_ndiv = 190;
        prof_a.pending_retire_bdfs = vec!["0000:81:00.0".into()];
        let mut prof_b = GpuProfile::new_for_gpu(&backend.gpus[1]);
        prof_b.gpc_ndiv = 172;
        store.profiles.insert(prof_a.id.clone(), prof_a);
        store.profiles.insert(prof_b.id.clone(), prof_b);

        // Filtered apply targeting ONLY A must NOT clear A's retirement marker while 190 remains
        // live at B's slot (since B was filtered out and did not deliver 172).
        reconcile_and_apply_filtered(&mut backend, &mut store, None, Some("dsn:0000000000001001"))
            .unwrap();
        assert_eq!(
            store
                .profiles
                .get("dsn:0000000000001001")
                .unwrap()
                .pending_retire_bdfs,
            vec!["0000:81:00.0".to_string()]
        );

        // Unfiltered apply delivers B's 172 and clears A's retirement marker.
        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        assert!(store
            .profiles
            .get("dsn:0000000000001001")
            .unwrap()
            .pending_retire_bdfs
            .is_empty());
        assert_eq!(
            backend
                .maps
                .get("v100_p0_gpc_ndiv_map")
                .and_then(|m| m.exact_value("0000:81:00.0")),
            Some(172)
        );
    }

    #[test]
    fn allowed_pending_gpc_restore_applies_disabled_pmu_cap_and_preserves_zero() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1003, 82, 190);
        backend.pmu_volt = false;
        let mut store = ProfileStore::new();
        let mut prof = GpuProfile::new_for_gpu(&backend.gpus[0]);
        // Allowed (not blacklisted) Set(184) persisted while PMU volt was enabled; now PMU is off.
        prof.pending_restore_gpc = Some(RestoreTarget::Set(184));
        store.profiles.insert(prof.id.clone(), prof);

        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        assert_eq!(
            backend
                .maps
                .get("v100_p0_gpc_ndiv_map")
                .and_then(|m| m.exact_value("0000:81:00.0")),
            Some(172)
        );

        // Explicit Set(0) stays distinct from Remove and is preserved verbatim.
        store
            .profiles
            .get_mut("dsn:0000000000001003")
            .unwrap()
            .pending_restore_gpc = Some(RestoreTarget::Set(0));
        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        assert_eq!(
            backend
                .maps
                .get("v100_p0_gpc_ndiv_map")
                .and_then(|m| m.exact_value("0000:81:00.0")),
            Some(0)
        );
    }

    #[test]
    fn deferred_hbm_backoff_recheck_preserves_original_selector_order_and_wildcard_precedence() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1004, 82, 190);
        // Live map has exact 78 followed by domainless wildcard 82 (so effective request is 82).
        let orig_map = BdfClockMap::parse("0000:81:00.0=78,81:00.0=82");
        backend
            .maps
            .insert("v100_hbm_ndiv_map".into(), orig_map.clone());
        // First read sees 1053 MHz (NDIV 78 -> genuine backoff from effective 82 -> 78),
        // recheck sees 999 MHz (NDIV 74 -> defer!).
        let sample = |mhz| HwmonSample {
            mem_clock_mhz: Some(mhz),
            gpc_clock_mhz: Some(1290),
            gpu_util_pct: Some(0),
            mem_util_pct: Some(0),
            temp_c: Some(40),
            power: Some(BoardPower::LegacyUnqualified(50_000)),
        };
        backend.hwmon_seq.borrow_mut().insert(
            "0000:81:00.0".into(),
            VecDeque::from([sample(1053), sample(999)]),
        );

        let mut store = ProfileStore::new();
        let mut prof = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof.hbm_ndiv = 82;
        store.profiles.insert(prof.id.clone(), prof);

        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        // Map must NOT be rewritten or reordered; effective value remains 82 and sync stays pending.
        assert_eq!(
            backend
                .write_counts
                .get("v100_hbm_ndiv_map")
                .copied()
                .unwrap_or(0),
            0
        );
        assert_eq!(backend.maps.get("v100_hbm_ndiv_map"), Some(&orig_map));
        assert_eq!(orig_map.effective_value("0000:81:00.0"), Some(82));
        assert!(
            store
                .profiles
                .get("dsn:0000000000001004")
                .unwrap()
                .pending_sync_hbm
        );
    }

    #[test]
    fn hidden_exact_hbm_entry_does_not_trigger_false_backoff_when_effective_entry_matches_live() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1010, 82, 190);
        // Kernel selects the LAST matching entry (81:00.0=78); live 1053 MHz matches 78.
        let orig_map = BdfClockMap::parse("0000:81:00.0=82,81:00.0=78");
        backend.maps.insert("v100_hbm_ndiv_map".into(), orig_map);
        backend.hwmon_seq.borrow_mut().insert(
            "0000:81:00.0".into(),
            VecDeque::from([HwmonSample {
                mem_clock_mhz: Some(1053),
                gpc_clock_mhz: Some(1290),
                gpu_util_pct: Some(0),
                mem_util_pct: Some(0),
                temp_c: Some(40),
                power: Some(BoardPower::LegacyUnqualified(50_000)),
            }]),
        );

        let mut store = ProfileStore::new();
        let mut prof = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof.hbm_ndiv = 82;
        store.profiles.insert(prof.id.clone(), prof);

        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        let p = store.profiles.get("dsn:0000000000001010").unwrap();
        assert_eq!(p.hbm_ndiv, 82, "82 must not be falsely demoted");
        assert_eq!(p.hbm_min_bad_ndiv, 0, "82 must not be falsely blacklisted");
    }

    #[test]
    fn deferred_successor_hbm_write_keeps_retirement_and_reset_intents_pending() {
        // GPU B sits at A's former slot (0000:81:00.0) where stale map entry 82 still lives.
        // B has saved hbm_ndiv=78 + pending_sync_hbm=true, reads 999 MHz (74), then rechecks at
        // 945 MHz (70) -> defers its HBM write! Stale 82 remains, so BOTH pending_retire_bdfs AND
        // pending_reset_bdfs MUST remain pending.
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1011, 82, 190);
        let mut hbm_map = BdfClockMap::default();
        hbm_map.set_exact("0000:81:00.0", 82).unwrap();
        backend.maps.insert("v100_hbm_ndiv_map".into(), hbm_map);
        let sample = |mhz| HwmonSample {
            mem_clock_mhz: Some(mhz),
            gpc_clock_mhz: Some(1290),
            gpu_util_pct: Some(0),
            mem_util_pct: Some(0),
            temp_c: Some(40),
            power: Some(BoardPower::LegacyUnqualified(50_000)),
        };
        backend.hwmon_seq.borrow_mut().insert(
            "0000:81:00.0".into(),
            VecDeque::from([sample(999), sample(945)]),
        );

        let mut store = ProfileStore::new();
        let mut prof_a = GpuProfile::new_for_gpu(&DiscoveredGpu {
            bdf: "0000:82:00.0".into(),
            id: "dsn:0000000000001012".into(),
            dsn: Some(0x1012),
            uuid: None,
            minor: None,
            pci_device: 0x1db5,
            family: GpuFamily::Gv100,
        });
        prof_a.pending_retire_bdfs = vec!["0000:81:00.0".into()];
        let mut prof_b = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof_b.hbm_ndiv = 78;
        prof_b.pending_sync_hbm = true;
        store.profiles.insert(prof_a.id.clone(), prof_a);
        store.profiles.insert(prof_b.id.clone(), prof_b);
        store.record_pending_reset(GpuFamily::Gv100, "0000:81:00.0", None);

        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.exact_value("0000:81:00.0")),
            Some(82)
        );
        assert_eq!(
            store
                .profiles
                .get("dsn:0000000000001012")
                .unwrap()
                .pending_retire_bdfs,
            vec!["0000:81:00.0".to_string()]
        );
        assert_eq!(store.pending_reset_bdfs.len(), 1);
    }

    #[test]
    fn shared_hbm_identical_forced_write_is_suppressed_when_another_gpu_defers() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1013, 82, 190);
        backend.gpus.push(DiscoveredGpu {
            bdf: "0000:82:00.0".into(),
            id: "dsn:0000000000001014".into(),
            dsn: Some(0x1014),
            uuid: None,
            minor: Some(1),
            pci_device: 0x1db5,
            family: GpuFamily::Gv100,
        });
        let mut hbm_map = BdfClockMap::default();
        hbm_map.set_exact("0000:81:00.0", 82).unwrap();
        hbm_map.set_exact("0000:82:00.0", 78).unwrap();
        backend.maps.insert("v100_hbm_ndiv_map".into(), hbm_map);

        let sample = |mhz| HwmonSample {
            mem_clock_mhz: Some(mhz),
            gpc_clock_mhz: Some(1290),
            gpu_util_pct: Some(0),
            mem_util_pct: Some(0),
            temp_c: Some(40),
            power: Some(BoardPower::LegacyUnqualified(50_000)),
        };
        // A backs off 82 -> 78 (1053 MHz), then rechecks at 999 MHz (74) -> defers!
        backend.hwmon_seq.borrow_mut().insert(
            "0000:81:00.0".into(),
            VecDeque::from([sample(1053), sample(999)]),
        );
        // B is healthy at 1053 MHz (78) with pending_sync_hbm -> would force an identical write.
        backend
            .hwmon_seq
            .borrow_mut()
            .insert("0000:82:00.0".into(), VecDeque::from([sample(1053)]));

        let mut store = ProfileStore::new();
        let mut prof_a = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof_a.hbm_ndiv = 82;
        let mut prof_b = GpuProfile::new_for_gpu(&backend.gpus[1]);
        prof_b.hbm_ndiv = 78;
        prof_b.pending_sync_hbm = true;
        store.profiles.insert(prof_a.id.clone(), prof_a);
        store.profiles.insert(prof_b.id.clone(), prof_b);

        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        assert_eq!(
            backend
                .write_counts
                .get("v100_hbm_ndiv_map")
                .copied()
                .unwrap_or(0),
            0,
            "identical shared HBM write must be suppressed when A defers"
        );
        assert!(
            store
                .profiles
                .get("dsn:0000000000001013")
                .unwrap()
                .pending_sync_hbm
        );
        assert!(
            store
                .profiles
                .get("dsn:0000000000001014")
                .unwrap()
                .pending_sync_hbm,
            "B's pending_sync_hbm must be retained when its forced identical write is suppressed"
        );
    }

    #[test]
    fn second_reset_retries_pending_durable_cleanup_even_when_slot_is_empty() {
        let state_path = std::env::temp_dir().join(format!(
            "nvdriver_tune_reset_retry_test_{}.conf",
            crate::sys::current_pid()
        ));
        let _ = std::fs::remove_file(&state_path);

        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1005, 82, 190);
        let mut hbm_map = BdfClockMap::default();
        hbm_map.set_exact("0000:81:00.0", 82).unwrap();
        backend.maps.insert("v100_hbm_ndiv_map".into(), hbm_map);

        let mut store = ProfileStore::new();
        let mut prof = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof.hbm_ndiv = 82;
        store.profiles.insert(prof.id.clone(), prof);
        store.save_atomic(&state_path).unwrap();

        // First reset deletes profile & saves pending_reset_bdfs, then fails sysfs clear.
        backend.fail_next_write = Some(("v100_hbm_ndiv_map".into(), false));
        assert!(reset_profiles(
            &mut backend,
            &mut store,
            Some(&state_path),
            Some("0000:81:00.0"),
        )
        .is_err());

        // Card is now offline/empty slot; second reset by hardware ID MUST still retry pending cleanup!
        backend.gpus.clear();
        let mut store2 = ProfileStore::load(&state_path).unwrap();
        let cleared2 = reset_profiles(
            &mut backend,
            &mut store2,
            Some(&state_path),
            Some("dsn:0000000000001005"),
        )
        .unwrap();
        assert_eq!(cleared2, 0);
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.exact_value("0000:81:00.0")),
            None
        );
        let final_store = ProfileStore::load(&state_path).unwrap();
        assert!(final_store.pending_reset_bdfs.is_empty());
        let _ = std::fs::remove_file(&state_path);
    }

    #[test]
    fn filtered_single_gpu_recovery_does_not_force_rewrite_identical_shared_hbm_map() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1006, 82, 190);
        backend.gpus.push(DiscoveredGpu {
            bdf: "0000:82:00.0".into(),
            id: "dsn:0000000000001007".into(),
            dsn: Some(0x1007),
            uuid: None,
            minor: Some(1),
            pci_device: 0x1db5,
            family: GpuFamily::Gv100,
        });
        // Shared HBM map ALREADY has 0000:81:00.0=78 and unselected 0000:82:00.0=82.
        let mut hbm_map = BdfClockMap::default();
        hbm_map.set_exact("0000:81:00.0", 78).unwrap();
        hbm_map.set_exact("0000:82:00.0", 82).unwrap();
        backend.maps.insert("v100_hbm_ndiv_map".into(), hbm_map);

        let mut store = ProfileStore::new();
        let mut prof_a = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof_a.hbm_ndiv = 78;
        prof_a.pending_sync_hbm = true;
        store.profiles.insert(prof_a.id.clone(), prof_a);

        // Filtered apply for GPU A sees map is unchanged and shared with unselected GPU B ->
        // must NOT force-write the identical shared HBM map!
        reconcile_and_apply_filtered(&mut backend, &mut store, None, Some("0000:81:00.0")).unwrap();
        assert_eq!(
            backend
                .write_counts
                .get("v100_hbm_ndiv_map")
                .copied()
                .unwrap_or(0),
            0
        );
        assert!(
            !store
                .profiles
                .get("dsn:0000000000001006")
                .unwrap()
                .pending_sync_hbm
        );
    }

    #[test]
    fn deferred_pre_reset_fault_is_discarded_after_reset_advances_reset_gen() {
        let state_path = std::env::temp_dir().join(format!(
            "nvdriver_tune_pre_reset_fault_test_{}.conf",
            crate::sys::current_pid()
        ));
        let _ = std::fs::remove_file(&state_path);

        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1008, 82, 190);
        let mut store = ProfileStore::new();
        let mut prof = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof.status = ProfileStatus::Calibrated;
        prof.hbm_ndiv = 82;
        store.profiles.insert(prof.id.clone(), prof);
        store.save_atomic(&state_path).unwrap();

        // Simulate a deferred pre-commit fault captured via `drain_and_stamp_faults` at `gen == 0`.
        backend.kmsg.push(FaultEvent {
            bdf: Some("0000:81:00.0".into()),
            gpu_id: None,
            bound_gpu_id: None,
            kmsg_ts_us: Some(500_000),
            kind: FaultKind::HbmAdaptiveBackoff {
                from_ndiv: 82,
                to_ndiv: 78,
            },
        });
        let mut retry_events = VecDeque::new();
        drain_and_stamp_faults(&mut backend, &store, &mut retry_events, None);
        assert_eq!(retry_events.len(), 1);
        assert_eq!(retry_events[0].observed_reset_gen, 0);
        let mut needs_resync = false;

        // Operator runs `reset` in the interval before retry executes.
        reset_profiles(
            &mut backend,
            &mut store,
            Some(&state_path),
            Some("0000:81:00.0"),
        )
        .unwrap();
        let mut reloaded = ProfileStore::load(&state_path).unwrap();
        assert!(reloaded.effective_reset_gen("dsn:0000000000001008") > 0);
        assert!(reloaded.profiles.is_empty());

        // Watcher retry MUST discard the pre-reset fault instead of recreating a demoted profile!
        process_retry_events(
            &mut backend,
            &mut reloaded,
            Some(&state_path),
            &mut retry_events,
            &mut needs_resync,
            None,
        );
        assert!(retry_events.is_empty());
        assert!(!needs_resync);
        assert!(reloaded.profiles.is_empty());
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.exact_value("0000:81:00.0")),
            None
        );

        let _ = std::fs::remove_file(&state_path);
    }

    #[test]
    fn per_gpu_reset_gen_isolates_sibling_gpus_and_survives_recalibration() {
        let state_path = std::env::temp_dir().join(format!(
            "nvdriver_tune_per_gpu_reset_gen_test_{}.conf",
            crate::sys::current_pid()
        ));
        let _ = std::fs::remove_file(&state_path);

        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1020, 82, 190);
        backend.gpus.push(DiscoveredGpu {
            bdf: "0000:82:00.0".into(),
            id: "dsn:0000000000001021".into(),
            dsn: Some(0x1021),
            uuid: None,
            minor: Some(1),
            pci_device: 0x1db5,
            family: GpuFamily::Gv100,
        });
        let mut store = ProfileStore::new();
        let mut prof_a = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof_a.status = ProfileStatus::Calibrated;
        prof_a.hbm_ndiv = 82;
        let mut prof_b = GpuProfile::new_for_gpu(&backend.gpus[1]);
        prof_b.status = ProfileStatus::Calibrated;
        prof_b.hbm_ndiv = 82;
        store.profiles.insert(prof_a.id.clone(), prof_a);
        store.profiles.insert(prof_b.id.clone(), prof_b);
        store.save_atomic(&state_path).unwrap();

        // Drain a batch containing faults for BOTH GPU A and GPU B at generation 0.
        backend.kmsg.push(FaultEvent {
            bdf: Some("0000:81:00.0".into()),
            gpu_id: None,
            bound_gpu_id: None,
            kmsg_ts_us: Some(500_000),
            kind: FaultKind::HbmAdaptiveBackoff {
                from_ndiv: 82,
                to_ndiv: 78,
            },
        });
        backend.kmsg.push(FaultEvent {
            bdf: Some("0000:82:00.0".into()),
            gpu_id: None,
            bound_gpu_id: None,
            kmsg_ts_us: Some(500_000),
            kind: FaultKind::HbmAdaptiveBackoff {
                from_ndiv: 82,
                to_ndiv: 78,
            },
        });
        let mut retry_events = VecDeque::new();
        drain_and_stamp_faults(&mut backend, &store, &mut retry_events, None);
        assert_eq!(retry_events.len(), 2);

        // Reset ONLY GPU B, then immediately recreate B's calibrated profile (simulating
        // scheduled calibration running before retry processing).
        reset_profiles(
            &mut backend,
            &mut store,
            Some(&state_path),
            Some("dsn:0000000000001021"),
        )
        .unwrap();
        let mut reloaded = ProfileStore::load(&state_path).unwrap();
        let mut rebuilt_b = GpuProfile::new_for_gpu(&backend.gpus[1]);
        rebuilt_b.status = ProfileStatus::Calibrated;
        rebuilt_b.hbm_ndiv = 82;
        reloaded.profiles.insert(rebuilt_b.id.clone(), rebuilt_b);
        reloaded.save_atomic(&state_path).unwrap();

        let mut needs_resync = false;
        process_retry_events(
            &mut backend,
            &mut reloaded,
            Some(&state_path),
            &mut retry_events,
            &mut needs_resync,
            None,
        );
        // GPU A was NOT reset -> its fault MUST still apply (82 -> 78).
        assert_eq!(
            reloaded.profiles["dsn:0000000000001020"].hbm_ndiv, 78,
            "resetting GPU B must not discard GPU A's deferred fault"
        );
        // GPU B WAS reset -> its pre-reset fault MUST be discarded even though B was recalibrated!
        assert_eq!(
            reloaded.profiles["dsn:0000000000001021"].hbm_ndiv, 82,
            "pre-reset fault for GPU B must not demote B's freshly recalibrated profile"
        );

        let _ = std::fs::remove_file(&state_path);
    }

    #[test]
    fn crash_recovery_step_down_applies_78_without_blacklisting_over_stock_clock() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1030, 78, 190);
        // Live sysfs still holds 82 from the interrupted probe, while hardware is still at stock 877 MHz.
        let mut hbm_map = BdfClockMap::default();
        hbm_map.set_exact("0000:81:00.0", 82).unwrap();
        backend.maps.insert("v100_hbm_ndiv_map".into(), hbm_map);
        backend.hwmon.insert(
            "0000:81:00.0".into(),
            HwmonSample {
                mem_clock_mhz: Some(877),
                gpc_clock_mhz: Some(1290),
                gpu_util_pct: Some(0),
                mem_util_pct: Some(0),
                temp_c: Some(40),
                power: Some(BoardPower::LegacyUnqualified(50_000)),
            },
        );

        let mut store = ProfileStore::new();
        let mut prof = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof.status = ProfileStatus::Probing;
        prof.testing_domain = ClockDomain::Hbm;
        prof.testing_ndiv = 82;
        store.profiles.insert(prof.id.clone(), prof);

        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        let p = store.profiles.get("dsn:0000000000001030").unwrap();
        assert_eq!(p.hbm_min_bad_ndiv, 82, "only crashed 82 may be blacklisted");
        assert_eq!(p.hbm_ndiv, 78, "78 must be applied, not falsely demoted");
        assert_eq!(p.pending_restore_hbm, None);
        assert!(
            p.pending_confirm_hbm,
            "78 must remain pending confirmation until live hardware reaches 1053 MHz"
        );
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.effective_value("0000:81:00.0")),
            Some(78)
        );

        // A second apply BEFORE the driver's quiescent tick still sees stock 877 MHz ->
        // MUST NOT blacklist 78 or demote to 65!
        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        let p2 = store.profiles.get("dsn:0000000000001030").unwrap();
        assert_eq!(p2.hbm_min_bad_ndiv, 82);
        assert_eq!(p2.hbm_ndiv, 78);
        assert!(p2.pending_confirm_hbm);

        // Once hardware actually reaches 1053 MHz (NDIV 78), confirmation clears.
        backend.hwmon.get_mut("0000:81:00.0").unwrap().mem_clock_mhz = Some(1053);
        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        let p3 = store.profiles.get("dsn:0000000000001030").unwrap();
        assert!(!p3.pending_confirm_hbm);
        assert_eq!(p3.hbm_ndiv, 78);
    }

    #[test]
    fn unpadded_dsn_selector_clears_profile_and_missing_boot_id_preserves_other_boundaries() {
        let state_path = std::env::temp_dir().join(format!(
            "nvdriver_tune_unpadded_dsn_test_{}.conf",
            crate::sys::current_pid()
        ));
        let _ = std::fs::remove_file(&state_path);

        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1050, 82, 190);
        backend.gpus.push(DiscoveredGpu {
            bdf: "0000:82:00.0".into(),
            id: "dsn:0000000000001051".into(),
            dsn: Some(0x1051),
            uuid: None,
            minor: Some(1),
            pci_device: 0x1db5,
            family: GpuFamily::Gv100,
        });
        let mut hbm_map = BdfClockMap::default();
        hbm_map.set_exact("0000:81:00.0", 82).unwrap();
        hbm_map.set_exact("0000:82:00.0", 82).unwrap();
        backend.maps.insert("v100_hbm_ndiv_map".into(), hbm_map);

        let mut store = ProfileStore::new();
        let mut prof_a = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof_a.hbm_ndiv = 82;
        let mut prof_b = GpuProfile::new_for_gpu(&backend.gpus[1]);
        prof_b.hbm_ndiv = 82;
        store.profiles.insert(prof_a.id.clone(), prof_a);
        store.profiles.insert(prof_b.id.clone(), prof_b);
        store.save_atomic(&state_path).unwrap();

        // Reset GPU B with a known boot ID first -> records B's kmsg timestamp boundary.
        backend.kmsg_clock_us = Some(3_000_000);
        assert_eq!(
            reset_profiles(
                &mut backend,
                &mut store,
                Some(&state_path),
                Some("dsn:1051"),
            )
            .unwrap(),
            1,
            "unpadded dsn:1051 must clear the padded dsn:0000000000001051 profile"
        );
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.exact_value("0000:82:00.0")),
            None
        );

        // Now simulate missing boot_id during targeted reset of GPU A (`dsn:1050`):
        // MUST clear A's profile & advance A's reset_gen WITHOUT erasing B's timestamp boundary!
        backend.boot_id = None;
        let mut store2 = ProfileStore::load(&state_path).unwrap();
        assert_eq!(
            reset_profiles(
                &mut backend,
                &mut store2,
                Some(&state_path),
                Some("dsn:1050"),
            )
            .unwrap(),
            1
        );
        let reloaded = ProfileStore::load(&state_path).unwrap();
        assert!(reloaded.profiles.is_empty());
        assert_eq!(
            reloaded.effective_reset_ts_us("dsn:0000000000001051", Some("mock-boot-1")),
            Some(3_000_000),
            "missing boot_id on GPU A reset must not erase GPU B's kmsg boundary"
        );
        assert_eq!(
            reloaded.effective_reset_ts_us("dsn:0000000000001050", None),
            None,
            "timestamp boundary must never match when boot_id is None"
        );

        let _ = std::fs::remove_file(&state_path);
    }

    #[test]
    fn shared_hbm_deferral_does_not_rewrite_map_on_noop_selector_order() {
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1031, 82, 190);
        backend.gpus.push(DiscoveredGpu {
            bdf: "0000:82:00.0".into(),
            id: "dsn:0000000000001032".into(),
            dsn: Some(0x1032),
            uuid: None,
            minor: Some(1),
            pci_device: 0x1db5,
            family: GpuFamily::Gv100,
        });
        // B already has exact=78 followed by wildcard=78 (effective 78); staging B=78 must be a no-op!
        let orig_map = BdfClockMap::parse("0000:81:00.0=82,0000:82:00.0=78,82:00.0=78");
        backend
            .maps
            .insert("v100_hbm_ndiv_map".into(), orig_map.clone());
        let sample = |mhz| HwmonSample {
            mem_clock_mhz: Some(mhz),
            gpc_clock_mhz: Some(1290),
            gpu_util_pct: Some(0),
            mem_util_pct: Some(0),
            temp_c: Some(40),
            power: Some(BoardPower::LegacyUnqualified(50_000)),
        };
        backend.hwmon_seq.borrow_mut().insert(
            "0000:81:00.0".into(),
            VecDeque::from([sample(1053), sample(999)]),
        );
        backend
            .hwmon_seq
            .borrow_mut()
            .insert("0000:82:00.0".into(), VecDeque::from([sample(1053)]));

        let mut store = ProfileStore::new();
        let mut prof_a = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof_a.hbm_ndiv = 82;
        let mut prof_b = GpuProfile::new_for_gpu(&backend.gpus[1]);
        prof_b.hbm_ndiv = 78;
        store.profiles.insert(prof_a.id.clone(), prof_a);
        store.profiles.insert(prof_b.id.clone(), prof_b);

        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        assert_eq!(
            backend
                .write_counts
                .get("v100_hbm_ndiv_map")
                .copied()
                .unwrap_or(0),
            0,
            "no-op selector reorder for B must not trigger a shared HBM write while A defers"
        );
        assert_eq!(backend.maps.get("v100_hbm_ndiv_map"), Some(&orig_map));
    }

    #[test]
    fn unfiltered_reset_advances_global_gen_even_when_empty_and_rejects_unread_pre_reset_kmsg() {
        let state_path = std::env::temp_dir().join(format!(
            "nvdriver_tune_kmsg_boundary_test_{}.conf",
            crate::sys::current_pid()
        ));
        let _ = std::fs::remove_file(&state_path);

        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1033, 82, 190);
        backend.gpus.clear();
        backend.kmsg_clock_us = Some(2_000_000);
        let mut store = ProfileStore::new();
        store.save_atomic(&state_path).unwrap();

        // Unfiltered reset with NO profiles, NO discovered GPUs, NO pending intents MUST still
        // advance `global_reset_gen` and persist the kmsg timestamp boundary.
        let cleared = reset_profiles(&mut backend, &mut store, Some(&state_path), None).unwrap();
        assert_eq!(cleared, 0);
        let mut reloaded = ProfileStore::load(&state_path).unwrap();
        assert!(reloaded.global_reset_gen > 0);
        assert_eq!(
            reloaded.effective_reset_ts_us("dsn:0000000000001033", Some("mock-boot-1")),
            Some(2_000_000)
        );

        // GPU returns online; an UNREAD pre-reset kmsg fault (ts=1_500_000 <= 2_000_000) must be
        // rejected by BOTH watcher drain AND pre-probe flush, while a post-reset fault (2_500_000)
        // must still be accepted.
        backend.gpus.push(DiscoveredGpu {
            bdf: "0000:81:00.0".into(),
            id: "dsn:0000000000001033".into(),
            dsn: Some(0x1033),
            uuid: None,
            minor: Some(0),
            pci_device: 0x1db5,
            family: GpuFamily::Gv100,
        });
        let stale_ev = FaultEvent {
            bdf: Some("0000:81:00.0".into()),
            gpu_id: None,
            bound_gpu_id: None,
            kmsg_ts_us: Some(1_500_000),
            kind: FaultKind::HbmAdaptiveBackoff {
                from_ndiv: 82,
                to_ndiv: 78,
            },
        };
        backend.kmsg.push(stale_ev.clone());
        let mut retry_events = VecDeque::new();
        drain_and_stamp_faults(&mut backend, &reloaded, &mut retry_events, None);
        assert!(
            retry_events.is_empty(),
            "unread pre-reset kmsg fault must be dropped at drain"
        );

        // Pre-probe flush must also reject the unread pre-reset kmsg fault.
        backend.kmsg.push(stale_ev);
        flush_kmsg_before_probe(&mut backend, &mut reloaded, Some(&state_path), None).unwrap();
        assert!(reloaded.profiles.is_empty());

        // Post-reset fault (ts=2_500_000 > 2_000_000) MUST still be processed.
        let fresh_ev = FaultEvent {
            bdf: Some("0000:81:00.0".into()),
            gpu_id: None,
            bound_gpu_id: None,
            kmsg_ts_us: Some(2_500_000),
            kind: FaultKind::HbmAdaptiveBackoff {
                from_ndiv: 82,
                to_ndiv: 78,
            },
        };
        assert!(handle_fault_event(
            &mut backend,
            &mut reloaded,
            Some(&state_path),
            &fresh_ev,
            None
        )
        .unwrap());
        assert_eq!(reloaded.profiles["dsn:0000000000001033"].hbm_ndiv, 78);

        let _ = std::fs::remove_file(&state_path);
    }

    #[test]
    fn shared_slot_resets_retain_both_hardware_ids_and_reject_malformed_selector() {
        let state_path = std::env::temp_dir().join(format!(
            "nvdriver_tune_shared_slot_reset_test_{}.conf",
            crate::sys::current_pid()
        ));
        let _ = std::fs::remove_file(&state_path);

        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1040, 82, 190);
        let mut hbm_map = BdfClockMap::default();
        hbm_map.set_exact("0000:81:00.0", 82).unwrap();
        backend.maps.insert("v100_hbm_ndiv_map".into(), hbm_map);

        let mut store = ProfileStore::new();
        let mut prof_a = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof_a.hbm_ndiv = 82;
        store.profiles.insert(prof_a.id.clone(), prof_a);
        store.save_atomic(&state_path).unwrap();

        // Reset A fails sysfs write -> saves pending reset with A's ID.
        backend.fail_next_write = Some(("v100_hbm_ndiv_map".into(), false));
        assert!(reset_profiles(
            &mut backend,
            &mut store,
            Some(&state_path),
            Some("dsn:0000000000001040"),
        )
        .is_err());

        // B moves into the same slot 0000:81:00.0; reset B also fails sysfs write -> BOTH A and B
        // hardware IDs MUST remain attached to the slot's PendingReset.
        backend.gpus[0].id = "dsn:0000000000001041".into();
        backend.gpus[0].dsn = Some(0x1041);
        let mut store_b = ProfileStore::load(&state_path).unwrap();
        let mut prof_b = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof_b.hbm_ndiv = 78;
        store_b.profiles.insert(prof_b.id.clone(), prof_b);
        store_b.save_atomic(&state_path).unwrap();

        backend.fail_next_write = Some(("v100_hbm_ndiv_map".into(), false));
        assert!(reset_profiles(
            &mut backend,
            &mut store_b,
            Some(&state_path),
            Some("dsn:0000000000001041"),
        )
        .is_err());

        // Malformed selector with comma MUST NOT corrupt `profiles.conf`.
        let mut store_mal = ProfileStore::load(&state_path).unwrap();
        assert_eq!(
            reset_profiles(
                &mut backend,
                &mut store_mal,
                Some(&state_path),
                Some("dsn:1234,5678"),
            )
            .unwrap(),
            0
        );
        let mut store_retry = ProfileStore::load(&state_path).unwrap();
        assert_eq!(store_retry.pending_reset_bdfs.len(), 1);
        assert_eq!(
            store_retry.pending_reset_bdfs[0].gpu_ids,
            vec![
                "dsn:0000000000001040".to_string(),
                "dsn:0000000000001041".to_string(),
            ]
        );

        // B goes offline; retrying reset by B's hardware ID MUST match and clear the map entry.
        backend.gpus.clear();
        assert_eq!(
            reset_profiles(
                &mut backend,
                &mut store_retry,
                Some(&state_path),
                Some("dsn:0000000000001041"),
            )
            .unwrap(),
            0
        );
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.exact_value("0000:81:00.0")),
            None
        );
        let final_store = ProfileStore::load(&state_path).unwrap();
        assert!(final_store.pending_reset_bdfs.is_empty());

        let _ = std::fs::remove_file(&state_path);
    }

    #[test]
    fn pending_confirm_hbm_requires_two_sided_match_and_detects_stopped_backoff() {
        // 1. Two-sided confirmation: hardware still at old NDIV 82 (1107 MHz) after crash recovery
        //    submitted NDIV 78 (1053 MHz) MUST NOT clear `pending_confirm_hbm`.
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1060, 82, 190);
        let mut hbm_map = BdfClockMap::default();
        hbm_map.set_exact("0000:81:00.0", 82).unwrap();
        backend.maps.insert("v100_hbm_ndiv_map".into(), hbm_map);
        backend.hwmon.insert(
            "0000:81:00.0".into(),
            HwmonSample {
                mem_clock_mhz: Some(1107),
                gpc_clock_mhz: Some(1290),
                gpu_util_pct: Some(0),
                mem_util_pct: Some(0),
                temp_c: Some(40),
                power: Some(BoardPower::LegacyUnqualified(50_000)),
            },
        );

        let mut store = ProfileStore::new();
        let mut prof = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof.status = ProfileStatus::Probing;
        prof.testing_domain = ClockDomain::Hbm;
        prof.testing_ndiv = 82;
        store.profiles.insert(prof.id.clone(), prof);

        // Run 1: crash recovery submits 78 and stamps pre-apply baseline = 82.
        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        let p1 = store.profiles.get("dsn:0000000000001060").unwrap();
        assert_eq!(p1.hbm_ndiv, 78);
        assert!(p1.pending_confirm_hbm);
        assert_eq!(p1.pending_confirm_hbm_baseline, 82);

        // Run 2: hardware is STILL at 1107 MHz (54 MHz above 1053 MHz) -> must stay pending!
        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        let p2 = store.profiles.get("dsn:0000000000001060").unwrap();
        assert!(
            p2.pending_confirm_hbm,
            "1107 MHz must not clear pending_confirm_hbm for target 78 (1053 MHz)"
        );
        assert_eq!(p2.hbm_ndiv, 78);

        // Run 3: if 82 backed off to 74 (999 MHz) before 78 ran, baseline was >= target (82), so
        // re-baseline to 74 without blacklisting 78. Then if a DBE cancels queued 78 and drops
        // 74 -> stock 65 (877 MHz), 65 < 74 cannot be attributed to 78 -> re-baseline to 65
        // without blacklisting 78!
        backend.hwmon.get_mut("0000:81:00.0").unwrap().mem_clock_mhz = Some(999);
        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        let p3a = store.profiles.get("dsn:0000000000001060").unwrap();
        assert!(p3a.pending_confirm_hbm);
        assert_eq!(p3a.hbm_min_bad_ndiv, 82);
        assert_eq!(p3a.hbm_ndiv, 78);
        assert_eq!(p3a.pending_confirm_hbm_baseline, 74);

        backend.hwmon.get_mut("0000:81:00.0").unwrap().mem_clock_mhz = Some(877);
        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        let p3 = store.profiles.get("dsn:0000000000001060").unwrap();
        assert!(p3.pending_confirm_hbm);
        assert_eq!(p3.hbm_min_bad_ndiv, 82);
        assert_eq!(p3.hbm_ndiv, 78);
        assert_eq!(p3.pending_confirm_hbm_baseline, 65);

        // Run 4: now that baseline is 65 (< 78), observing 74 (999 MHz, 65 < 74 < 78) proves the
        // driver applied 78 and backed off to 74 while the tuner was stopped -> MUST end
        // confirmation protection and demote 78 -> 74.
        backend.hwmon.get_mut("0000:81:00.0").unwrap().mem_clock_mhz = Some(999);
        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        let p4 = store.profiles.get("dsn:0000000000001060").unwrap();
        assert!(!p4.pending_confirm_hbm);
        assert_eq!(p4.hbm_min_bad_ndiv, 78);
        assert_eq!(p4.hbm_ndiv, 74);
        assert_eq!(
            backend
                .maps
                .get("v100_hbm_ndiv_map")
                .and_then(|m| m.effective_value("0000:81:00.0")),
            Some(74)
        );
    }

    #[test]
    fn pending_confirm_hbm_isolates_cross_boot_baseline_suppressed_write_and_probe_pass() {
        // 1. Cross-boot interrupted apply: Boot A saved baseline 82; Boot B wrote 78 to the map
        //    while live clock is stock 65 (877 MHz) and crashed before saving Boot B's baseline.
        //    The next apply in Boot B MUST NOT compare stock 65 against Boot A's baseline 82!
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1061, 78, 190);
        backend.boot_id = Some("boot-b".into());
        let mut hbm_map = BdfClockMap::default();
        hbm_map.set_exact("0000:81:00.0", 78).unwrap();
        backend.maps.insert("v100_hbm_ndiv_map".into(), hbm_map);
        backend.hwmon.insert(
            "0000:81:00.0".into(),
            HwmonSample {
                mem_clock_mhz: Some(877),
                gpc_clock_mhz: Some(1290),
                gpu_util_pct: Some(0),
                mem_util_pct: Some(0),
                temp_c: Some(40),
                power: Some(BoardPower::LegacyUnqualified(50_000)),
            },
        );

        let mut store = ProfileStore::new();
        let mut prof = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof.status = ProfileStatus::Demoted;
        prof.hbm_ndiv = 78;
        prof.hbm_min_bad_ndiv = 82;
        prof.stamp_pending_confirm_hbm(82, Some("boot-a".into()));
        store.profiles.insert(prof.id.clone(), prof);

        // Must establish Boot B's observed baseline (65) without demoting or blacklisting 78.
        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        let p_b = store.profiles.get("dsn:0000000000001061").unwrap();
        assert!(p_b.pending_confirm_hbm);
        assert_eq!(p_b.hbm_ndiv, 78);
        assert_eq!(p_b.hbm_min_bad_ndiv, 82);
        assert_eq!(p_b.pending_confirm_hbm_baseline, 65);
        assert_eq!(p_b.pending_confirm_hbm_boot_id.as_deref(), Some("boot-b"));

        // Staying at stock 877 MHz later in Boot B (even after monotonic time advances, e.g. a
        // light job keeping quiescent apply queued) MUST keep confirmation pending without
        // blacklisting 78.
        backend.kmsg_clock_us = Some(60_000_000);
        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        let p_still = store.profiles.get("dsn:0000000000001061").unwrap();
        assert!(p_still.pending_confirm_hbm);
        assert_eq!(p_still.hbm_ndiv, 78);
        assert_eq!(p_still.hbm_min_bad_ndiv, 82);

        // 2. Filtered recovery that skips an identical shared-map write MUST NOT record a fresh
        //    submission baseline/boot_id when no sysfs write occurred.
        backend.gpus.push(DiscoveredGpu {
            bdf: "0000:82:00.0".into(),
            id: "dsn:0000000000001062".into(),
            dsn: Some(0x1062),
            uuid: None,
            minor: Some(1),
            pci_device: 0x1db5,
            family: GpuFamily::Gv100,
        });
        backend
            .maps
            .get_mut("v100_hbm_ndiv_map")
            .unwrap()
            .set_exact("0000:82:00.0", 82)
            .unwrap();
        let mut store_suppressed = ProfileStore::new();
        let mut prof_sup = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof_sup.status = ProfileStatus::Probing;
        prof_sup.testing_domain = ClockDomain::Hbm;
        prof_sup.testing_ndiv = 82;
        store_suppressed
            .profiles
            .insert(prof_sup.id.clone(), prof_sup);
        let writes_before = *backend.write_counts.get("v100_hbm_ndiv_map").unwrap_or(&0);
        reconcile_and_apply_filtered(
            &mut backend,
            &mut store_suppressed,
            None,
            Some("0000:81:00.0"),
        )
        .unwrap();
        assert_eq!(
            *backend.write_counts.get("v100_hbm_ndiv_map").unwrap_or(&0),
            writes_before,
            "identical shared-map write must stay suppressed"
        );
        let p_sup = store_suppressed
            .profiles
            .get("dsn:0000000000001061")
            .unwrap();
        assert!(p_sup.pending_confirm_hbm);
        assert_eq!(p_sup.pending_confirm_hbm_baseline, 0);
        assert_eq!(p_sup.pending_confirm_hbm_boot_id, None);

        // 3. Passed HBM probe MUST clear `pending_confirm_hbm` and its baseline/boot metadata.
        backend.gpus.truncate(1);
        let mut store_cal = ProfileStore::new();
        let mut prof_cal = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof_cal.status = ProfileStatus::Demoted;
        prof_cal.hbm_ndiv = 78;
        prof_cal.stamp_pending_confirm_hbm(65, Some("boot-b".into()));
        store_cal.profiles.insert(prof_cal.id.clone(), prof_cal);
        // Set hwmon to 1107 MHz so apply_saved_profiles inside calibrate_gpus does not clear it
        // first; the passed HBM probe itself must clear `pending_confirm_hbm`.
        backend.hwmon.get_mut("0000:81:00.0").unwrap().mem_clock_mhz = Some(1107);
        calibrate_gpus(&mut backend, &mut store_cal, None, None, true).unwrap();
        let p_cal = store_cal.profiles.get("dsn:0000000000001061").unwrap();
        assert_eq!(p_cal.hbm_ndiv, 78);
        assert!(!p_cal.pending_confirm_hbm);
        assert_eq!(p_cal.pending_confirm_hbm_baseline, 0);
        assert_eq!(p_cal.pending_confirm_hbm_boot_id, None);
    }

    #[test]
    fn hbm_acknowledgment_survives_gpc_write_failure_and_ignores_sibling_map_mutation() {
        let state_path = std::env::temp_dir().join(format!(
            "nvdriver_tune_partial_ack_test_{}.conf",
            crate::sys::current_pid()
        ));
        let _ = std::fs::remove_file(&state_path);

        // 1. HBM restore succeeds, then GPC map write fails -> HBM restore MUST be cleared,
        //    HBM confirmation baseline stamped, and persisted to disk while GPC restore stays
        //    pending so retry does not re-issue the acknowledged HBM write.
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1063, 78, 190);
        let mut hbm_map = BdfClockMap::default();
        hbm_map.set_exact("0000:81:00.0", 82).unwrap();
        backend.maps.insert("v100_hbm_ndiv_map".into(), hbm_map);
        let mut gpc_map = BdfClockMap::default();
        gpc_map.set_exact("0000:81:00.0", 190).unwrap();
        backend.maps.insert("v100_p0_gpc_ndiv_map".into(), gpc_map);
        backend.hwmon.insert(
            "0000:81:00.0".into(),
            HwmonSample {
                mem_clock_mhz: Some(877),
                gpc_clock_mhz: Some(1290),
                gpu_util_pct: Some(0),
                mem_util_pct: Some(0),
                temp_c: Some(40),
                power: Some(BoardPower::LegacyUnqualified(50_000)),
            },
        );
        backend.fail_next_write = Some(("v100_p0_gpc_ndiv_map".into(), false));

        let mut store = ProfileStore::new();
        let mut prof = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof.status = ProfileStatus::Demoted;
        prof.hbm_ndiv = 78;
        prof.hbm_min_bad_ndiv = 82;
        prof.pending_restore_hbm = Some(RestoreTarget::Set(78));
        prof.pending_confirm_hbm = true;
        prof.gpc_ndiv = 184;
        prof.pending_restore_gpc = Some(RestoreTarget::Set(184));
        store.profiles.insert(prof.id.clone(), prof);

        assert!(reconcile_and_apply(&mut backend, &mut store, Some(&state_path)).is_err());
        let persisted = ProfileStore::load(&state_path).unwrap();
        let p = persisted.profiles.get("dsn:0000000000001063").unwrap();
        assert_eq!(
            p.pending_restore_hbm, None,
            "HBM restore must be acknowledged"
        );
        assert!(p.pending_confirm_hbm);
        assert_eq!(p.pending_confirm_hbm_baseline, 65);
        assert_eq!(
            p.pending_restore_gpc,
            Some(RestoreTarget::Set(184)),
            "failed GPC restore must remain pending"
        );

        // 2. Sibling GPU mutation on shared HBM map: GPU A already has 78 in the map while GPU B
        //    changes 82 -> 78 -> committing the shared map targets only B, NOT A.
        backend.gpus.push(DiscoveredGpu {
            bdf: "0000:82:00.0".into(),
            id: "dsn:0000000000001064".into(),
            dsn: Some(0x1064),
            uuid: None,
            minor: Some(1),
            pci_device: 0x1db5,
            family: GpuFamily::Gv100,
        });
        backend
            .maps
            .get_mut("v100_hbm_ndiv_map")
            .unwrap()
            .set_exact("0000:82:00.0", 82)
            .unwrap();
        backend.hwmon.insert(
            "0000:82:00.0".into(),
            HwmonSample {
                mem_clock_mhz: Some(877),
                gpc_clock_mhz: Some(1290),
                gpu_util_pct: Some(0),
                mem_util_pct: Some(0),
                temp_c: Some(40),
                power: Some(BoardPower::LegacyUnqualified(50_000)),
            },
        );
        let mut store_shared = ProfileStore::new();
        let mut prof_a = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof_a.status = ProfileStatus::Demoted;
        prof_a.hbm_ndiv = 78;
        prof_a.pending_restore_hbm = Some(RestoreTarget::Set(78));
        prof_a.pending_confirm_hbm = true;
        let mut prof_b = GpuProfile::new_for_gpu(&backend.gpus[1]);
        prof_b.status = ProfileStatus::Demoted;
        prof_b.hbm_ndiv = 78;
        prof_b.pending_restore_hbm = Some(RestoreTarget::Set(78));
        prof_b.pending_confirm_hbm = true;
        store_shared.profiles.insert(prof_a.id.clone(), prof_a);
        store_shared.profiles.insert(prof_b.id.clone(), prof_b);

        reconcile_and_apply(&mut backend, &mut store_shared, None).unwrap();
        let pa = store_shared.profiles.get("dsn:0000000000001063").unwrap();
        let pb = store_shared.profiles.get("dsn:0000000000001064").unwrap();
        assert_eq!(
            pa.pending_confirm_hbm_baseline, 0,
            "GPU A was not targeted by sibling GPU B's map change"
        );
        assert_eq!(pa.pending_confirm_hbm_boot_id, None);
        assert_eq!(
            pb.pending_confirm_hbm_baseline, 65,
            "GPU B's effective entry changed so B must be stamped"
        );
        assert_eq!(
            pb.pending_confirm_hbm_boot_id.as_deref(),
            Some("mock-boot-1")
        );

        let _ = std::fs::remove_file(&state_path);
    }

    #[test]
    fn order_independent_map_hash_and_fast_post_write_backoff_preserve_baseline() {
        // 1. Reordering GPU B's exact `82` past wildcard `82:00.0=78` preserves the kernel's
        //    order-independent map hash, so the kernel treats the commit as an explicit request
        //    for unchanged GPU A as well -> GPU A MUST be stamped.
        let mut backend = MockBackend::with_v100("0000:81:00.0", 0x1065, 78, 190);
        backend.gpus.push(DiscoveredGpu {
            bdf: "0000:82:00.0".into(),
            id: "dsn:0000000000001066".into(),
            dsn: Some(0x1066),
            uuid: None,
            minor: Some(1),
            pci_device: 0x1db5,
            family: GpuFamily::Gv100,
        });
        let map = BdfClockMap::parse("0000:81:00.0=78,0000:82:00.0=82,82:00.0=78");
        backend.maps.insert("v100_hbm_ndiv_map".into(), map);
        let sample_stock = HwmonSample {
            mem_clock_mhz: Some(877),
            gpc_clock_mhz: Some(1290),
            gpu_util_pct: Some(0),
            mem_util_pct: Some(0),
            temp_c: Some(40),
            power: Some(BoardPower::LegacyUnqualified(50_000)),
        };
        backend.hwmon.insert("0000:81:00.0".into(), sample_stock);
        backend.hwmon.insert("0000:82:00.0".into(), sample_stock);

        let mut store = ProfileStore::new();
        let mut prof_a = GpuProfile::new_for_gpu(&backend.gpus[0]);
        prof_a.status = ProfileStatus::Demoted;
        prof_a.hbm_ndiv = 78;
        prof_a.pending_restore_hbm = Some(RestoreTarget::Set(78));
        prof_a.pending_confirm_hbm = true;
        let mut prof_b = GpuProfile::new_for_gpu(&backend.gpus[1]);
        prof_b.status = ProfileStatus::Calibrated;
        prof_b.hbm_ndiv = 82;
        store.profiles.insert(prof_a.id.clone(), prof_a);
        store.profiles.insert(prof_b.id.clone(), prof_b);

        reconcile_and_apply(&mut backend, &mut store, None).unwrap();
        let pa = store.profiles.get("dsn:0000000000001065").unwrap();
        assert_eq!(
            pa.pending_confirm_hbm_baseline, 65,
            "order-independent kernel hash matched, so GPU A must be stamped"
        );
        assert_eq!(
            pa.pending_confirm_hbm_boot_id.as_deref(),
            Some("mock-boot-1")
        );

        // 2. If `65 -> 78 -> 74` completes between the pre-submit read (877 MHz) and the
        //    post-submit read (999 MHz), baseline MUST remain 65 (not 74) so the next apply
        //    demotes 78 -> 74.
        let mut backend2 = MockBackend::with_v100("0000:81:00.0", 0x1067, 78, 190);
        let mut map2 = BdfClockMap::default();
        map2.set_exact("0000:81:00.0", 82).unwrap();
        backend2.maps.insert("v100_hbm_ndiv_map".into(), map2);
        backend2.hwmon.insert(
            "0000:81:00.0".into(),
            HwmonSample {
                mem_clock_mhz: Some(999),
                gpc_clock_mhz: Some(1290),
                gpu_util_pct: Some(0),
                mem_util_pct: Some(0),
                temp_c: Some(40),
                power: Some(BoardPower::LegacyUnqualified(50_000)),
            },
        );
        backend2.hwmon_seq.borrow_mut().insert(
            "0000:81:00.0".into(),
            VecDeque::from([
                HwmonSample {
                    mem_clock_mhz: Some(877),
                    gpc_clock_mhz: Some(1290),
                    gpu_util_pct: Some(0),
                    mem_util_pct: Some(0),
                    temp_c: Some(40),
                    power: Some(BoardPower::LegacyUnqualified(50_000)),
                },
                HwmonSample {
                    mem_clock_mhz: Some(999),
                    gpc_clock_mhz: Some(1290),
                    gpu_util_pct: Some(0),
                    mem_util_pct: Some(0),
                    temp_c: Some(40),
                    power: Some(BoardPower::LegacyUnqualified(50_000)),
                },
            ]),
        );

        let mut store2 = ProfileStore::new();
        let mut prof2 = GpuProfile::new_for_gpu(&backend2.gpus[0]);
        prof2.status = ProfileStatus::Probing;
        prof2.testing_domain = ClockDomain::Hbm;
        prof2.testing_ndiv = 82;
        store2.profiles.insert(prof2.id.clone(), prof2);

        reconcile_and_apply(&mut backend2, &mut store2, None).unwrap();
        let p_fast = store2.profiles.get("dsn:0000000000001067").unwrap();
        assert_eq!(p_fast.pending_confirm_hbm_baseline, 65);

        // Next apply reads 999 MHz (74) -> 65 < 74 < 78 -> demotes 78 -> 74.
        reconcile_and_apply(&mut backend2, &mut store2, None).unwrap();
        let p_demoted = store2.profiles.get("dsn:0000000000001067").unwrap();
        assert!(!p_demoted.pending_confirm_hbm);
        assert_eq!(p_demoted.hbm_ndiv, 74);
        assert_eq!(p_demoted.hbm_min_bad_ndiv, 78);

        // 3. If the pre-write map ALREADY requested 74 (queued) while live was 65, and that
        //    queued 74 completes between pre-submit (65) and post-submit (74) when writing 78,
        //    baseline MUST be 74 (not 65) so the next apply reading 74 does NOT blacklist 78!
        let mut backend3 = MockBackend::with_v100("0000:81:00.0", 0x1068, 78, 190);
        let mut map3 = BdfClockMap::default();
        map3.set_exact("0000:81:00.0", 74).unwrap();
        backend3.maps.insert("v100_hbm_ndiv_map".into(), map3);
        backend3.hwmon.insert(
            "0000:81:00.0".into(),
            HwmonSample {
                mem_clock_mhz: Some(999),
                gpc_clock_mhz: Some(1290),
                gpu_util_pct: Some(0),
                mem_util_pct: Some(0),
                temp_c: Some(40),
                power: Some(BoardPower::LegacyUnqualified(50_000)),
            },
        );
        backend3.hwmon_seq.borrow_mut().insert(
            "0000:81:00.0".into(),
            VecDeque::from([
                HwmonSample {
                    mem_clock_mhz: Some(877),
                    gpc_clock_mhz: Some(1290),
                    gpu_util_pct: Some(0),
                    mem_util_pct: Some(0),
                    temp_c: Some(40),
                    power: Some(BoardPower::LegacyUnqualified(50_000)),
                },
                HwmonSample {
                    mem_clock_mhz: Some(999),
                    gpc_clock_mhz: Some(1290),
                    gpu_util_pct: Some(0),
                    mem_util_pct: Some(0),
                    temp_c: Some(40),
                    power: Some(BoardPower::LegacyUnqualified(50_000)),
                },
            ]),
        );
        let mut store3 = ProfileStore::new();
        let mut prof3 = GpuProfile::new_for_gpu(&backend3.gpus[0]);
        prof3.status = ProfileStatus::Probing;
        prof3.testing_domain = ClockDomain::Hbm;
        prof3.testing_ndiv = 82;
        store3.profiles.insert(prof3.id.clone(), prof3);

        reconcile_and_apply(&mut backend3, &mut store3, None).unwrap();
        let p3_after = store3.profiles.get("dsn:0000000000001068").unwrap();
        assert_eq!(p3_after.pending_confirm_hbm_baseline, 74);

        reconcile_and_apply(&mut backend3, &mut store3, None).unwrap();
        let p3_next = store3.profiles.get("dsn:0000000000001068").unwrap();
        assert!(p3_next.pending_confirm_hbm);
        assert_eq!(p3_next.hbm_ndiv, 78);
        assert_eq!(p3_next.hbm_min_bad_ndiv, 82);

        // 4. Raw sysfs map with a malformed token (`,garbage`): stripping `,garbage` changes the
        //    kernel hash without targeting the GPU when its effective entry stays 78, so Pass 1
        //    cleans the map while keeping `pending_restore_hbm` retryable (and unstamped), and
        //    Pass 2 delivers the clean identical rewrite and stamps the baseline.
        let mut backend4 = MockBackend::with_v100("0000:81:00.0", 0x1069, 78, 190);
        backend4.maps.insert(
            "v100_hbm_ndiv_map".into(),
            BdfClockMap::parse("0000:81:00.0=78,garbage"),
        );
        backend4.hwmon.insert(
            "0000:81:00.0".into(),
            HwmonSample {
                mem_clock_mhz: Some(877),
                gpc_clock_mhz: Some(1290),
                gpu_util_pct: Some(0),
                mem_util_pct: Some(0),
                temp_c: Some(40),
                power: Some(BoardPower::LegacyUnqualified(50_000)),
            },
        );
        let mut store4 = ProfileStore::new();
        let mut prof4 = GpuProfile::new_for_gpu(&backend4.gpus[0]);
        prof4.status = ProfileStatus::Demoted;
        prof4.hbm_ndiv = 78;
        prof4.pending_restore_hbm = Some(RestoreTarget::Set(78));
        prof4.pending_confirm_hbm = true;
        store4.profiles.insert(prof4.id.clone(), prof4);

        reconcile_and_apply(&mut backend4, &mut store4, None).unwrap();
        assert!(!backend4.maps["v100_hbm_ndiv_map"].has_malformed_tokens);
        let p4_pass1 = store4.profiles.get("dsn:0000000000001069").unwrap();
        assert_eq!(p4_pass1.pending_restore_hbm, Some(RestoreTarget::Set(78)));
        assert_eq!(p4_pass1.pending_confirm_hbm_baseline, 0);

        reconcile_and_apply(&mut backend4, &mut store4, None).unwrap();
        let p4_pass2 = store4.profiles.get("dsn:0000000000001069").unwrap();
        assert_eq!(p4_pass2.pending_restore_hbm, None);
        assert_eq!(p4_pass2.pending_confirm_hbm_baseline, 65);
    }

    struct SyntheticPciFixture {
        tmp: PathBuf,
        sys_pci: PathBuf,
        proc_root: PathBuf,
        driver_target: PathBuf,
    }

    impl SyntheticPciFixture {
        fn new(tag: &str) -> Self {
            use std::fs;
            let tmp = std::env::temp_dir().join(format!(
                "nvdriver_tune_{tag}_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            let sys_pci = tmp.join("sys_pci");
            let proc_root = tmp.join("proc");
            let params_dir = tmp.join("params");
            let driver_target = tmp.join("nvidia_rs");
            fs::create_dir_all(&sys_pci).unwrap();
            fs::create_dir_all(&proc_root).unwrap();
            fs::create_dir_all(&params_dir).unwrap();
            fs::create_dir_all(&driver_target).unwrap();
            fs::write(params_dir.join("v100_p0_gpc_ndiv_map"), "\n").unwrap();
            fs::write(params_dir.join("v100_hbm_ndiv_map"), "\n").unwrap();
            Self {
                tmp,
                sys_pci,
                proc_root,
                driver_target,
            }
        }

        fn write_gpu(&self, bdf: &str, dsn: Option<u64>, uuid: Option<&str>) {
            use std::fs;
            use std::os::unix::fs::symlink;
            let dir = self.sys_pci.join(bdf);
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            symlink(&self.driver_target, dir.join("driver")).unwrap();
            fs::write(dir.join("vendor"), "0x10de\n").unwrap();
            fs::write(dir.join("device"), "0x1db4\n").unwrap();
            if let Some(dsn) = dsn {
                let mut cfg = vec![0u8; 0x120];
                cfg[0x100..0x104].copy_from_slice(&0x0003u32.to_le_bytes());
                cfg[0x104..0x108].copy_from_slice(&(dsn as u32).to_le_bytes());
                cfg[0x108..0x10c].copy_from_slice(&((dsn >> 32) as u32).to_le_bytes());
                fs::write(dir.join("config"), &cfg).unwrap();
            }
            let proc_dir = self.proc_root.join("driver/nvidia/gpus").join(bdf);
            let _ = fs::remove_dir_all(&proc_dir);
            if let Some(uuid) = uuid {
                fs::create_dir_all(&proc_dir).unwrap();
                fs::write(
                    proc_dir.join("information"),
                    format!("GPU UUID: {uuid}\nDevice Minor: 0\n"),
                )
                .unwrap();
            }
        }

        fn remove_gpu(&self, bdf: &str) {
            let _ = std::fs::remove_dir_all(self.sys_pci.join(bdf));
            let _ = std::fs::remove_dir_all(self.proc_root.join("driver/nvidia/gpus").join(bdf));
        }

        fn backend(&self, pending: Vec<FaultEvent>) -> LinuxBackend {
            LinuxBackend {
                sys_pci_root: self.sys_pci.clone(),
                proc_root: self.proc_root.clone(),
                params_dir: self.tmp.join("params"),
                modprobe_dir: self.tmp.join("modprobe"),
                dry_run: true,
                hbm_probe_duration: Duration::from_millis(1),
                sm_probe_duration: Duration::from_millis(1),
                settle_duration: Duration::from_millis(1),
                kmsg: None,
                kmsg_open_err: None,
                pending_kmsg: VecDeque::from(pending),
                my_pid: 1,
            }
        }
    }

    impl Drop for SyntheticPciFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.tmp);
        }
    }

    #[test]
    fn check_gpu_fault_discards_ambiguous_and_binds_resolved_functionless_events() {
        let fx = SyntheticPciFixture::new("kmsg_resolve");
        fx.write_gpu("0000:81:00.0", None, None);
        fx.write_gpu("0000:81:00.1", None, None);
        fx.write_gpu("0000:82:00.0", None, None);

        let mut backend = fx.backend(vec![
            // Ambiguous across .0 and .1: must be discarded on first processing.
            FaultEvent {
                bdf: Some("0000:81:00".to_string()),
                gpu_id: None,
                bound_gpu_id: None,
                kind: FaultKind::SmFault { xid: 13 },
                kmsg_ts_us: Some(1),
            },
            // Uniquely resolves to 0000:82:00.0: must remain queued with bound full BDF.
            FaultEvent {
                bdf: Some("0000:82:00".to_string()),
                gpu_id: None,
                bound_gpu_id: None,
                kind: FaultKind::SmFault { xid: 31 },
                kmsg_ts_us: Some(2),
            },
        ]);

        assert_eq!(
            backend.check_gpu_fault("0000:81:00.0", ClockDomain::Gpc, true),
            None
        );
        // Only the resolved event for 0000:82:00.0 remains queued, with its full BDF bound.
        assert_eq!(backend.pending_kmsg.len(), 1);
        assert_eq!(backend.pending_kmsg[0].bdf.as_deref(), Some("0000:82:00.0"));

        // Even if sibling 0000:81:00.1 disappears later, the discarded ambiguous event cannot
        // falsely attribute to 0000:81:00.0.
        fx.remove_gpu("0000:81:00.1");
        assert_eq!(
            backend.check_gpu_fault("0000:81:00.0", ClockDomain::Gpc, true),
            None
        );

        // And the bound event still matches 0000:82:00.0 even if a sibling .1 appears later.
        fx.write_gpu("0000:82:00.1", None, None);
        let reason = backend
            .check_gpu_fault("0000:82:00.0", ClockDomain::Gpc, true)
            .expect("bound event should still attribute to 0000:82:00.0");
        assert!(reason.contains("31"), "unexpected reason: {reason}");
        assert!(backend.pending_kmsg.is_empty());
    }

    #[test]
    fn queued_fault_bound_to_gpu_id_does_not_demote_replacement_gpu() {
        let fx = SyntheticPciFixture::new("replacement_gpu");
        fx.write_gpu("0000:81:00.0", Some(0xaaaa), None);
        fx.write_gpu("0000:82:00.0", Some(0xbbbb), None);

        let mut backend = fx.backend(vec![
            FaultEvent {
                bdf: Some("0000:82:00".to_string()),
                gpu_id: None,
                bound_gpu_id: None,
                kind: FaultKind::SmFault { xid: 13 },
                kmsg_ts_us: Some(10),
            },
            FaultEvent {
                bdf: Some("0000:82:00.0".to_string()),
                gpu_id: None,
                bound_gpu_id: None,
                kind: FaultKind::SmFault { xid: 31 },
                kmsg_ts_us: Some(11),
            },
        ]);

        assert_eq!(
            backend.check_gpu_fault("0000:81:00.0", ClockDomain::Gpc, true),
            None
        );
        assert_eq!(backend.pending_kmsg.len(), 2);
        assert_eq!(
            backend.pending_kmsg[0].bound_gpu_id.as_deref(),
            Some("dsn:000000000000bbbb")
        );
        assert_eq!(
            backend.pending_kmsg[1].bound_gpu_id.as_deref(),
            Some("dsn:000000000000bbbb")
        );

        // Replace GPU B with GPU C (different DSN) at the same BDF 0000:82:00.0.
        fx.write_gpu("0000:82:00.0", Some(0xcccc), None);
        let mut store = ProfileStore::default();
        let gpu_c = backend
            .discover_gpus()
            .into_iter()
            .find(|g| g.bdf == "0000:82:00.0")
            .unwrap();
        assert_eq!(gpu_c.id, "dsn:000000000000cccc");
        let mut prof_c = GpuProfile::new_for_gpu(&gpu_c);
        prof_c.gpc_ndiv = 128;
        store.profiles.insert(gpu_c.id.clone(), prof_c);

        // Neither probe-time check nor live flush may demote replacement GPU C.
        assert_eq!(
            backend.check_gpu_fault("0000:82:00.0", ClockDomain::Gpc, true),
            None
        );
        flush_kmsg_before_probe(&mut backend, &mut store, None, None).unwrap();
        assert_eq!(store.profiles["dsn:000000000000cccc"].gpc_ndiv, 128);
    }

    #[test]
    fn duplicate_dsn_functions_preserve_explicit_function_attribution() {
        let fx = SyntheticPciFixture::new("dup_dsn");
        fx.write_gpu("0000:81:00.0", Some(0xaaaa), None);
        fx.write_gpu("0000:81:00.1", Some(0xaaaa), None);
        fx.write_gpu("0000:82:00.0", Some(0xbbbb), None);

        let mut backend = fx.backend(vec![FaultEvent {
            bdf: Some("0000:81:00.1".to_string()),
            gpu_id: None,
            bound_gpu_id: None,
            kind: FaultKind::SmFault { xid: 13 },
            kmsg_ts_us: Some(20),
        }]);

        // Checking another device binds the explicit .1 event to the shared DSN.
        assert_eq!(
            backend.check_gpu_fault("0000:82:00.0", ClockDomain::Gpc, true),
            None
        );
        assert_eq!(backend.pending_kmsg.len(), 1);
        assert_eq!(
            backend.pending_kmsg[0].bound_gpu_id.as_deref(),
            Some("dsn:000000000000aaaa")
        );

        // Checking .0 must NOT receive .1's fault.
        assert_eq!(
            backend.check_gpu_fault("0000:81:00.0", ClockDomain::Gpc, true),
            None
        );
        assert_eq!(backend.pending_kmsg.len(), 1);

        // `resolve_fault_gpu` and `handle_fault_event_detailed_bound` must also select .1,
        // and reject a bound event with no explicit function when two functions share the DSN.
        let gpus = backend.discover_gpus();
        let queued = backend.pending_kmsg[0].clone();
        assert_eq!(
            resolve_fault_gpu(&gpus, &queued).map(|g| g.bdf.as_str()),
            Some("0000:81:00.1")
        );
        let ambiguous_bound = FaultEvent {
            bdf: None,
            gpu_id: None,
            bound_gpu_id: Some("dsn:000000000000aaaa".to_string()),
            kind: FaultKind::SmFault { xid: 13 },
            kmsg_ts_us: Some(21),
        };
        assert_eq!(resolve_fault_gpu(&gpus, &ambiguous_bound), None);

        // Checking .1 DOES receive its own fault.
        let reason = backend
            .check_gpu_fault("0000:81:00.1", ClockDomain::Gpc, true)
            .expect("explicit .1 fault should match .1");
        assert!(reason.contains("13"), "unexpected reason: {reason}");
        assert!(backend.pending_kmsg.is_empty());

        // If .1 disappears, a bound .1 fault must not fall back to sibling .0 on the same device.
        fx.remove_gpu("0000:81:00.1");
        let gpus_after = backend.discover_gpus();
        assert_eq!(resolve_fault_gpu(&gpus_after, &queued), None);
    }

    #[test]
    fn check_gpu_fault_binds_and_filters_tail_before_returning_match() {
        let fx = SyntheticPciFixture::new("tail_bind");
        fx.write_gpu("0000:81:00.0", Some(0xaaaa), None);
        fx.write_gpu("0000:81:00.1", Some(0xdddd), None);
        fx.write_gpu("0000:82:00.0", Some(0xbbbb), None);

        let mut backend = fx.backend(vec![
            // First event matches active probe on 0000:81:00.0 (Xid 13).
            FaultEvent {
                bdf: Some("0000:81:00.0".to_string()),
                gpu_id: None,
                bound_gpu_id: None,
                kind: FaultKind::SmFault { xid: 13 },
                kmsg_ts_us: Some(30),
            },
            // Tail event 1: ambiguous functionless event on 0000:81:00 -> must be discarded now.
            FaultEvent {
                bdf: Some("0000:81:00".to_string()),
                gpu_id: None,
                bound_gpu_id: None,
                kind: FaultKind::SmFault { xid: 48 },
                kmsg_ts_us: Some(31),
            },
            // Tail event 2: uniquely resolves to 0000:82:00.0 -> must be bound in pending_kmsg.
            FaultEvent {
                bdf: Some("0000:82:00".to_string()),
                gpu_id: None,
                bound_gpu_id: None,
                kind: FaultKind::SmFault { xid: 48 },
                kmsg_ts_us: Some(32),
            },
            // Tail event 3: second matching fault for 0000:81:00.0 -> must remain queued (not consumed).
            FaultEvent {
                bdf: Some("0000:81:00.0".to_string()),
                gpu_id: None,
                bound_gpu_id: None,
                kind: FaultKind::SmFault { xid: 48 },
                kmsg_ts_us: Some(33),
            },
        ]);

        let reason = backend
            .check_gpu_fault("0000:81:00.0", ClockDomain::Gpc, true)
            .expect("first fault should match");
        assert!(reason.contains("13"), "must preserve first match: {reason}");

        // Ambiguous tail event was discarded; the two resolvable tail events are bound.
        assert_eq!(backend.pending_kmsg.len(), 2);
        assert_eq!(backend.pending_kmsg[0].bdf.as_deref(), Some("0000:82:00.0"));
        assert_eq!(
            backend.pending_kmsg[0].bound_gpu_id.as_deref(),
            Some("dsn:000000000000bbbb")
        );
        assert_eq!(backend.pending_kmsg[1].bdf.as_deref(), Some("0000:81:00.0"));
        assert_eq!(
            backend.pending_kmsg[1].bound_gpu_id.as_deref(),
            Some("dsn:000000000000aaaa")
        );

        // Removing sibling 0000:81:00.1 does NOT resurrect the discarded ambiguous tail event.
        fx.remove_gpu("0000:81:00.1");
        let second = backend
            .check_gpu_fault("0000:81:00.0", ClockDomain::Gpc, true)
            .expect("second explicit fault on .0 should still be preserved");
        assert!(second.contains("48"));
        assert_eq!(backend.pending_kmsg.len(), 1);
        assert_eq!(backend.pending_kmsg[0].bdf.as_deref(), Some("0000:82:00.0"));
    }

    #[test]
    fn uuid_bound_event_still_matches_after_dsn_identity_recovers() {
        let fx = SyntheticPciFixture::new("uuid_to_dsn");
        // Initially PCI config is unreadable on 0000:82:00.0, so discovery binds via UUID.
        fx.write_gpu(
            "0000:81:00.0",
            Some(0xaaaa),
            Some("GPU-11111111-1111-1111-1111-111111111111"),
        );
        fx.write_gpu(
            "0000:82:00.0",
            None,
            Some("GPU-22222222-2222-2222-2222-222222222222"),
        );

        let mut backend = fx.backend(vec![FaultEvent {
            bdf: Some("0000:82:00".to_string()),
            gpu_id: None,
            bound_gpu_id: None,
            kind: FaultKind::SmFault { xid: 13 },
            kmsg_ts_us: Some(40),
        }]);

        assert_eq!(
            backend.check_gpu_fault("0000:81:00.0", ClockDomain::Gpc, true),
            None
        );
        assert_eq!(backend.pending_kmsg.len(), 1);
        assert_eq!(
            backend.pending_kmsg[0].bound_gpu_id.as_deref(),
            Some("uuid:GPU-22222222-2222-2222-2222-222222222222")
        );

        // PCI config recovers on the same physical card: primary `id` is now DSN-based while
        // `uuid` still matches the recorded UUID.
        fx.write_gpu(
            "0000:82:00.0",
            Some(0xbbbb),
            Some("GPU-22222222-2222-2222-2222-222222222222"),
        );
        let gpus = backend.discover_gpus();
        let gpu_b = gpus.iter().find(|g| g.bdf == "0000:82:00.0").unwrap();
        assert_eq!(gpu_b.id, "dsn:000000000000bbbb");
        assert_eq!(
            resolve_fault_gpu(&gpus, &backend.pending_kmsg[0]).map(|g| g.id.as_str()),
            Some("dsn:000000000000bbbb")
        );

        let mut store = ProfileStore::default();
        let mut prof_b = GpuProfile::new_for_gpu(gpu_b);
        prof_b.gpc_ndiv = 190;
        store.profiles.insert(gpu_b.id.clone(), prof_b);

        // Both pre-probe flush (expected_gpu_id = None) and watch retry (expected_gpu_id = DSN)
        // must recognize the UUID-bound fault and demote GPC 190 -> 184.
        let ev_copy = backend.pending_kmsg[0].clone();
        flush_kmsg_before_probe(&mut backend, &mut store, None, None).unwrap();
        assert_eq!(store.profiles["dsn:000000000000bbbb"].gpc_ndiv, 184);

        let outcome = handle_fault_event_detailed_bound(
            &mut backend,
            &mut store,
            None,
            &ev_copy,
            None,
            Some("dsn:000000000000bbbb"),
        )
        .unwrap();
        assert!(matches!(outcome, FaultApplyOutcome::Applied));
        assert!(store.profiles["dsn:000000000000bbbb"].gpc_ndiv < 184);

        // Replacement GPU at the same BDF with a different UUID/DSN must NOT match.
        fx.write_gpu(
            "0000:82:00.0",
            Some(0xcccc),
            Some("GPU-33333333-3333-3333-3333-333333333333"),
        );
        let gpu_c = backend
            .discover_gpus()
            .into_iter()
            .find(|g| g.bdf == "0000:82:00.0")
            .unwrap();
        let mut prof_c = GpuProfile::new_for_gpu(&gpu_c);
        prof_c.gpc_ndiv = 190;
        store.profiles.insert(gpu_c.id.clone(), prof_c);
        let repl_outcome =
            handle_fault_event_detailed_bound(&mut backend, &mut store, None, &ev_copy, None, None)
                .unwrap();
        assert!(matches!(repl_outcome, FaultApplyOutcome::Unchanged));
        assert_eq!(store.profiles["dsn:000000000000cccc"].gpc_ndiv, 190);
    }
}
