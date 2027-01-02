//! Hardware discovery, PCIe Device Serial Number (DSN) extraction, and per-family clock ladders.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Tunable GPU silicon families supported by `nvdriver-tune`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuFamily {
    /// GV100 (Tesla V100 / Quadro GV100 / CMP 100-210).
    Gv100,
    /// GP100 (Tesla P100 / CMP 100-100).
    Gp100,
    /// GA100 (A100 / CMP 170HX).
    Ga100,
    /// Any other NVIDIA GPU bound to `nvidia_rs` (inventoried without clock overrides).
    Other,
}

impl GpuFamily {
    /// Classifies an NVIDIA PCI device ID into its tuning family.
    pub const fn from_pci_device(device_id: u16) -> Self {
        match device_id {
            0x1d81 | 0x1db1..=0x1db8 | 0x1dba | 0x1df0 | 0x1df2 | 0x1df5 | 0x1df6 => Self::Gv100,
            0x15f7..=0x15f9 => Self::Gp100,
            0x20b0 | 0x20b2 | 0x20b5 | 0x20b9 => Self::Ga100,
            _ => Self::Other,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gv100 => "gv100",
            Self::Gp100 => "gp100",
            Self::Ga100 => "ga100",
            Self::Other => "other",
        }
    }

    pub fn try_parse(s: &str) -> Option<Self> {
        match s.trim() {
            "gv100" => Some(Self::Gv100),
            "gp100" => Some(Self::Gp100),
            "ga100" => Some(Self::Ga100),
            "other" => Some(Self::Other),
            _ => None,
        }
    }

    pub fn parse(s: &str) -> Self {
        Self::try_parse(s).unwrap_or(Self::Other)
    }

    /// True if the kernel exposes a live-applied clock control AND live clock readback path
    /// suitable for runtime calibration. GP100 and GA100 only consume `*_hbm_ndiv_map` at
    /// bring-up, so they remain inventory-only for calibration until live apply + readback exist.
    pub const fn supports_live_calibration(self) -> bool {
        matches!(self, Self::Gv100)
    }

    /// Descending HBM2/HBM2e NDIV ladder (highest unlock -> stock baseline).
    /// Matches `hbm_clock::{HBM_BACKOFF_LADDER, GP100_BACKOFF_LADDER, GA100_BACKOFF_LADDER}`.
    pub const fn hbm_ladder(self) -> &'static [u16] {
        match self {
            Self::Gv100 => &[82, 78, 74, 70, 67, 65],
            Self::Gp100 => &[66, 62, 58, 55, 53],
            Self::Ga100 => &[80, 76, 72, 70, 67, 64],
            Self::Other => &[],
        }
    }

    /// Stock/safe HBM NDIV floor (0 = leave at stock).
    pub const fn stock_hbm_ndiv(self) -> u16 {
        match self {
            Self::Gv100 => 65,
            Self::Gp100 => 53,
            Self::Ga100 => 64,
            Self::Other => 0,
        }
    }

    /// Sysfs parameter name under `/sys/module/nvidia_rs/parameters/` for per-BDF HBM overrides.
    pub const fn hbm_map_param(self) -> Option<&'static str> {
        match self {
            Self::Gv100 => Some("v100_hbm_ndiv_map"),
            Self::Gp100 => Some("p100_hbm_ndiv_map"),
            Self::Ga100 => Some("ga100_hbm_ndiv_map"),
            Self::Other => None,
        }
    }

    /// Sysfs global parameter name for HBM overrides.
    pub const fn hbm_global_param(self) -> Option<&'static str> {
        match self {
            Self::Gv100 => Some("v100_hbm_ndiv"),
            Self::Gp100 => Some("p100_hbm_ndiv"),
            Self::Ga100 => Some("ga100_hbm_ndiv"),
            Self::Other => None,
        }
    }

    /// Descending P0 GPC NDIV ladder (highest tested boost -> safe all-bin baseline).
    /// When `pmu_volt_enabled` is false on GV100, the kernel holds boot voltage (~718.75 mV)
    /// and caps open-loop clocks at 1290 MHz (`172`).
    pub const fn gpc_ladder(self, pmu_volt_enabled: bool) -> &'static [u16] {
        match self {
            Self::Gv100 if pmu_volt_enabled => &[190, 184, 180, 172],
            Self::Gv100 => &[172],
            _ => &[],
        }
    }

    /// The GPC ladder the calibrator probes on one card: [`Self::gpc_ladder`] without the rungs
    /// above the card's rated maximum boost clock (`max_boost_mhz`, from the card's own VBIOS
    /// through NVML, else [`rated_max_boost_mhz_for_device`]). The SXM2 rungs 190 (1425 MHz) and
    /// 184 stay on SXM2 boards (1530 MHz); a 1380 MHz PCIe board starts at 184. Unknown
    /// `max_boost_mhz` leaves the ladder as it is. Can be empty when the card's boost is below
    /// the safe baseline, in which case the GPC stage is skipped.
    pub fn gpc_ladder_for_card(
        self,
        pmu_volt_enabled: bool,
        max_boost_mhz: Option<u32>,
    ) -> Vec<u16> {
        self.gpc_ladder(pmu_volt_enabled)
            .iter()
            .copied()
            .filter(|&ndiv| {
                max_boost_mhz.is_none_or(|max| self.gpc_ndiv_to_mhz(ndiv) <= max as f32 + 0.5)
            })
            .collect()
    }

    /// Safe all-bin P0 GPC NDIV baseline.
    pub const fn safe_gpc_ndiv(self) -> u16 {
        match self {
            Self::Gv100 => 172,
            _ => 0,
        }
    }

    /// Sysfs parameter name under `/sys/module/nvidia_rs/parameters/` for per-BDF GPC overrides.
    pub const fn gpc_map_param(self) -> Option<&'static str> {
        match self {
            Self::Gv100 => Some("v100_p0_gpc_ndiv_map"),
            _ => None,
        }
    }

    /// Converts an HBM NDIV to approximate MHz for display/logging.
    pub const fn hbm_ndiv_to_mhz(self, ndiv: u16) -> f32 {
        match self {
            Self::Gv100 | Self::Gp100 => (ndiv as f32) * 13.5,
            Self::Ga100 => (ndiv as f32) * 27.0,
            Self::Other => 0.0,
        }
    }

    /// Converts a GV100 GPC NDIV to MHz (`7.5 MHz` per step).
    pub const fn gpc_ndiv_to_mhz(self, ndiv: u16) -> f32 {
        match self {
            Self::Gv100 => (ndiv as f32) * 7.5,
            _ => 0.0,
        }
    }

    /// Returns the next lower HBM rung strictly below `current`, or `None` if already at floor.
    pub const fn next_lower_hbm(self, current: u16) -> Option<u16> {
        let ladder = self.hbm_ladder();
        let mut i = 0;
        while i < ladder.len() {
            if ladder[i] < current {
                return Some(ladder[i]);
            }
            i += 1;
        }
        None
    }

    /// Returns the closest HBM ladder rung matching `measured_mhz` within `tol_mhz`.
    pub fn hbm_rung_for_mhz(self, measured_mhz: u32, tol_mhz: f32) -> Option<u16> {
        let mut best: Option<(u16, f32)> = None;
        for &ndiv in self.hbm_ladder() {
            let diff = (measured_mhz as f32 - self.hbm_ndiv_to_mhz(ndiv)).abs();
            if diff <= tol_mhz && best.is_none_or(|(_, d)| diff < d) {
                best = Some((ndiv, diff));
            }
        }
        best.map(|(n, _)| n)
    }

    /// Returns the next lower GPC rung strictly below `current`, or `None` if already at floor.
    pub const fn next_lower_gpc(self, current: u16, pmu_volt_enabled: bool) -> Option<u16> {
        let ladder = self.gpc_ladder(pmu_volt_enabled);
        let mut i = 0;
        while i < ladder.len() {
            if ladder[i] < current {
                return Some(ladder[i]);
            }
            i += 1;
        }
        None
    }
}

/// Rated maximum boost GPC clock for the V100 PCIe boards (`0x1db4` 16 GB, `0x1db6` 32 GB:
/// 1380 MHz, 250 W), used only when NVML cannot report the card's own VBIOS maximum. Every other
/// device returns `None` and keeps the full ladder.
pub const fn rated_max_boost_mhz_for_device(pci_device: u16) -> Option<u32> {
    match pci_device {
        0x1db4 | 0x1db6 => Some(1380),
        _ => None,
    }
}

/// Diagnostic board power in milliwatts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardPower {
    Instantaneous(u32),
    /// The kernel exposes only `power1_average`, whose statistic and window are unqualified.
    LegacyUnqualified(u32),
}

/// Live hwmon telemetry snapshot for a GPU (read without opening `/dev/nvidia*`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HwmonSample {
    pub gpc_clock_mhz: Option<u32>,
    pub mem_clock_mhz: Option<u32>,
    pub gpu_util_pct: Option<u32>,
    pub mem_util_pct: Option<u32>,
    pub temp_c: Option<u32>,
    pub power: Option<BoardPower>,
}

/// Discovered NVIDIA GPU bound to `nvidia_rs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredGpu {
    /// Canonical PCI BDF, e.g. `"0000:81:00.0"`.
    pub bdf: String,
    /// Stable hardware key: `"dsn:<16-hex>"`, `"uuid:<GPU-...>"`, or `"bdf:<bdf>"`.
    pub id: String,
    /// Optional PCIe Device Serial Number (64-bit).
    pub dsn: Option<u64>,
    /// Optional GPU UUID from `/proc/driver/nvidia/gpus/<bdf>/information`.
    pub uuid: Option<String>,
    /// Optional `/dev/nvidia<minor>` device minor.
    pub minor: Option<u32>,
    /// PCI device ID (e.g. `0x1db5`).
    pub pci_device: u16,
    pub family: GpuFamily,
}

impl DiscoveredGpu {
    /// True when the card exposes a hardware-bound identity (PCIe DSN or GPU UUID) rather than
    /// falling back to its PCIe slot (`bdf:...`), so saved silicon ceilings can safely follow the
    /// physical card across reboots and slot swaps.
    pub fn has_stable_identity(&self) -> bool {
        self.dsn.is_some() || self.uuid.is_some()
    }

    /// True when `recorded_id` matches this GPU's hardware identity, including when a previously
    /// UUID-bound event is re-checked after PCIe DSN discovery recovers (so `self.id` changed from
    /// `"uuid:..."` to `"dsn:..."` while `self.uuid` still matches). Never matches solely by BDF
    /// when a hardware identity was recorded.
    pub fn matches_recorded_id(&self, recorded_id: &str) -> bool {
        if self.id == recorded_id {
            return true;
        }
        if let Some(uuid) = recorded_id.strip_prefix("uuid:") {
            return self.uuid.as_deref() == Some(uuid);
        }
        if let Some(dsn_hex) = recorded_id.strip_prefix("dsn:") {
            return self.dsn.is_some_and(|d| format!("{d:016x}") == dsn_hex);
        }
        false
    }
}

/// Parses a PCI BDF selector into `(domain_opt, bus, dev, func)`.
/// `domain_opt` is `Some(dom)` for explicit `dddd:bb:dd.f` and `None` for domainless `bb:dd.f`
/// (which matches any PCI domain in `hbm_clock::parse_bdf_clock_override_bytes`).
pub fn parse_bdf_parts(raw: &str) -> Option<(Option<u16>, u8, u8, u8)> {
    let s = raw.trim().to_ascii_lowercase();
    let parts: Vec<&str> = s.split(':').collect();
    let (dom_opt, bus, devfn) = match parts.as_slice() {
        [d, b, df] => (Some(u16::from_str_radix(d, 16).ok()?), *b, *df),
        [b, df] => (None, *b, *df),
        _ => return None,
    };
    let (dev, func) = devfn.split_once('.')?;
    let bus = u8::from_str_radix(bus, 16).ok()?;
    let dev = u8::from_str_radix(dev, 16).ok()?;
    let func = u8::from_str_radix(func, 16).ok()?;
    if dev > 31 || func > 7 {
        return None;
    }
    Some((dom_opt, bus, dev, func))
}

/// Normalizes a PCI BDF string to lowercase `"dddd:bb:dd.f"` (assuming domain 0 if omitted).
pub fn normalize_bdf(raw: &str) -> Option<String> {
    let (dom_opt, bus, dev, func) = parse_bdf_parts(raw)?;
    let dom = dom_opt.unwrap_or(0);
    Some(format!("{dom:04x}:{bus:02x}:{dev:02x}.{func:x}"))
}

/// True when a fault-event PCI address matches `gpu_bdf`. Explicit `dddd:bb:dd.f` addresses match
/// exactly; functionless stock/GSP-RM Xid addresses (`dddd:bb:dd`) match any function on that
/// device. Callers with a GPU inventory must only resolve functionless addresses when unique.
pub fn fault_bdf_matches(fault_bdf: &str, gpu_bdf: &str) -> bool {
    if fault_bdf.contains('.') {
        return fault_bdf == gpu_bdf;
    }
    gpu_bdf
        .rsplit_once('.')
        .is_some_and(|(device, _)| device == fault_bdf)
}

/// Computes the driver's `nv_rs_pci_gpu_id` encoding (`(domain << 16) | (bus << 8) | dev`)
/// from a canonical BDF string, used to match `NVRM: Xid (GPU:0x%08x)` records.
pub fn pci_gpu_id_of_bdf(bdf: &str) -> Option<u32> {
    let (dom_opt, bus, dev, _func) = parse_bdf_parts(bdf)?;
    let dom = dom_opt?;
    Some((u32::from(dom) << 16) | (u32::from(bus) << 8) | u32::from(dev))
}

/// Extracts the 64-bit PCIe Device Serial Number from PCIe Extended Capability `0x0003`
/// inside raw PCI configuration space (`>= 256` bytes).
pub fn parse_pcie_dsn(config: &[u8]) -> Option<u64> {
    if config.len() < 0x104 {
        return None;
    }
    let mut off = 0x100usize;
    let mut visited = 0usize;
    while off >= 0x100 && off + 4 <= config.len() && visited < 64 {
        let hdr = u32::from_le_bytes(config[off..off + 4].try_into().ok()?);
        if hdr == 0 || hdr == u32::MAX {
            return None;
        }
        let cap_id = (hdr & 0xffff) as u16;
        let next = ((hdr >> 20) & 0xfff) as usize;
        if cap_id == 0x0003 {
            if off + 12 > config.len() {
                return None;
            }
            let lo = u32::from_le_bytes(config[off + 4..off + 8].try_into().ok()?);
            let hi = u32::from_le_bytes(config[off + 8..off + 12].try_into().ok()?);
            let dsn = (u64::from(hi) << 32) | u64::from(lo);
            return if dsn != 0 && dsn != u64::MAX {
                Some(dsn)
            } else {
                None
            };
        }
        if next == 0 || next == off {
            break;
        }
        off = next;
        visited += 1;
    }
    None
}

/// Parses `GPU UUID:` and `Device Minor:` from `/proc/driver/nvidia/gpus/<bdf>/information`.
pub fn parse_proc_gpu_info(text: &str) -> (Option<String>, Option<u32>) {
    let mut uuid = None;
    let mut minor = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("GPU UUID:") {
            let val = rest.trim();
            if val.starts_with("GPU-") && !val.contains('?') {
                uuid = Some(val.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("Device Minor:") {
            if let Ok(m) = rest.trim().parse::<u32>() {
                minor = Some(m);
            }
        }
    }
    (uuid, minor)
}

/// Builds the canonical hardware identity string for a GPU.
pub fn build_gpu_id(dsn: Option<u64>, uuid: Option<&str>, bdf: &str) -> String {
    if let Some(d) = dsn {
        format!("dsn:{d:016x}")
    } else if let Some(u) = uuid {
        format!("uuid:{u}")
    } else {
        format!("bdf:{bdf}")
    }
}

fn read_hex_u16(path: &Path) -> Option<u16> {
    let s = fs::read_to_string(path).ok()?;
    let trimmed = s.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    u16::from_str_radix(hex, 16).ok()
}

fn read_u32_file(path: &Path) -> io::Result<u32> {
    fs::read_to_string(path)?
        .trim()
        .parse()
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn read_board_power(mut read: impl FnMut(&str) -> io::Result<u32>) -> Option<BoardPower> {
    match read("power1_input") {
        Ok(uw) => Some(BoardPower::Instantaneous(uw / 1000)),
        // ENODATA (including expiry) and failed reads preserve an instantaneous gap.
        Err(err) if err.kind() == io::ErrorKind::NotFound => Some(BoardPower::LegacyUnqualified(
            read("power1_average").ok()? / 1000,
        )),
        Err(_) => None,
    }
}

/// Discovers all NVIDIA GPUs currently bound to `nvidia_rs` under `sys_pci_root`
/// (typically `/sys/bus/pci/devices`) and enriches them from `proc_gpus_root`
/// (typically `/proc/driver/nvidia/gpus`).
pub fn discover_gpus_in(sys_pci_root: &Path, proc_gpus_root: &Path) -> Vec<DiscoveredGpu> {
    let Ok(entries) = fs::read_dir(sys_pci_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some(bdf) = normalize_bdf(&name) else {
            continue;
        };
        // Only touch devices bound to `nvidia_rs`.
        let Ok(driver_target) = fs::read_link(dir.join("driver")) else {
            continue;
        };
        if driver_target.file_name().and_then(|n| n.to_str()) != Some("nvidia_rs") {
            continue;
        }
        if read_hex_u16(&dir.join("vendor")) != Some(0x10de) {
            continue;
        }
        let Some(pci_device) = read_hex_u16(&dir.join("device")) else {
            continue;
        };
        let dsn = fs::read(dir.join("config"))
            .ok()
            .and_then(|cfg| parse_pcie_dsn(&cfg));
        let (uuid, minor) = fs::read_to_string(proc_gpus_root.join(&bdf).join("information"))
            .ok()
            .map(|t| parse_proc_gpu_info(&t))
            .unwrap_or((None, None));
        let id = build_gpu_id(dsn, uuid.as_deref(), &bdf);
        out.push(DiscoveredGpu {
            bdf,
            id,
            dsn,
            uuid,
            minor,
            pci_device,
            family: GpuFamily::from_pci_device(pci_device),
        });
    }
    drop_colliding_identities(&mut out);
    out.sort_by(|a, b| a.bdf.cmp(&b.bdf));
    out
}

fn pci_device_part(bdf: &str) -> &str {
    bdf.rsplit_once('.').map_or(bdf, |(device, _)| device)
}

/// A DSN or UUID only identifies a physical card when no other PCI device reports the same
/// value. Boards with a constant or blank-programmed serial, or a hypervisor that synthesizes
/// one, would otherwise make two cards share one saved profile. A value seen on more than one
/// PCI device is dropped from every card that reports it (DSN first, then UUID), which leaves
/// those cards on the next identity or on `bdf:` (inventory-only). Functions of one PCI device
/// may share a DSN and keep it.
pub fn drop_colliding_identities(gpus: &mut [DiscoveredGpu]) {
    fn shared_across_devices(
        gpus: &[DiscoveredGpu],
        key: fn(&DiscoveredGpu) -> Option<String>,
    ) -> Vec<bool> {
        gpus.iter()
            .map(|g| {
                key(g).is_some_and(|k| {
                    gpus.iter().any(|o| {
                        pci_device_part(&o.bdf) != pci_device_part(&g.bdf)
                            && key(o).as_deref() == Some(k.as_str())
                    })
                })
            })
            .collect()
    }

    let dup_dsn = shared_across_devices(gpus, |g| g.dsn.map(|d| format!("{d:016x}")));
    for (g, dup) in gpus.iter_mut().zip(dup_dsn) {
        if dup {
            g.dsn = None;
        }
    }
    let dup_uuid = shared_across_devices(gpus, |g| g.uuid.clone());
    for (g, dup) in gpus.iter_mut().zip(dup_uuid) {
        if dup {
            g.uuid = None;
        }
    }
    for g in gpus.iter_mut() {
        g.id = build_gpu_id(g.dsn, g.uuid.as_deref(), &g.bdf);
    }
}

/// Reads live hwmon telemetry for `bdf` under `sys_pci_root` without opening `/dev/nvidia*`.
pub fn read_hwmon_sample(sys_pci_root: &Path, bdf: &str) -> HwmonSample {
    let hwmon_root = sys_pci_root.join(bdf).join("hwmon");
    let Ok(entries) = fs::read_dir(&hwmon_root) else {
        return HwmonSample::default();
    };
    let mut hwmon_dir: Option<PathBuf> = None;
    for e in entries.flatten() {
        if e.file_name()
            .to_str()
            .is_some_and(|n| n.starts_with("hwmon"))
        {
            hwmon_dir = Some(e.path());
            break;
        }
    }
    let Some(dir) = hwmon_dir else {
        return HwmonSample::default();
    };
    HwmonSample {
        gpc_clock_mhz: read_u32_file(&dir.join("gpc_clock_mhz")).ok(),
        mem_clock_mhz: read_u32_file(&dir.join("mem_clock_mhz")).ok(),
        gpu_util_pct: read_u32_file(&dir.join("gpu_util_pct")).ok(),
        mem_util_pct: read_u32_file(&dir.join("mem_util_pct")).ok(),
        temp_c: read_u32_file(&dir.join("temp1_input"))
            .ok()
            .map(|mc| mc / 1000),
        power: read_board_power(|file| read_u32_file(&dir.join(file))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_reader_prefers_input_and_only_falls_back_on_absence() {
        use BoardPower::{Instantaneous, LegacyUnqualified};

        let missing = || Err(io::ErrorKind::NotFound.into());
        let legacy = || Ok(166_000_000);
        let cases = [
            (missing(), legacy(), Some(LegacyUnqualified(166_000)), true),
            (
                Ok(211_300_999),
                missing(),
                Some(Instantaneous(211_300)),
                false,
            ),
            (
                Ok(211_300_000),
                legacy(),
                Some(Instantaneous(211_300)),
                false,
            ),
            (Ok(0), legacy(), Some(Instantaneous(0)), false),
            (
                Err(io::ErrorKind::InvalidData.into()),
                legacy(),
                None,
                false,
            ),
            (Err(io::Error::from_raw_os_error(61)), legacy(), None, false), // Linux ENODATA
            (
                Err(io::ErrorKind::PermissionDenied.into()),
                legacy(),
                None,
                false,
            ),
            (missing(), Err(io::Error::from_raw_os_error(61)), None, true),
            (missing(), missing(), None, true),
        ];
        for (input, average, expected, uses_legacy) in cases {
            let mut input = Some(input);
            let mut average = Some(average);
            assert_eq!(
                read_board_power(|file| match file {
                    "power1_input" => input.take().unwrap(),
                    "power1_average" => average.take().unwrap(),
                    _ => panic!("unexpected channel {file}"),
                }),
                expected,
            );
            assert!(input.is_none());
            assert_eq!(average.is_none(), uses_legacy);
        }
    }

    #[test]
    fn parse_pcie_dsn_walks_ext_cap_chain() {
        let mut cfg = vec![0u8; 0x200];
        // ExtCap at 0x100: cap_id=0x0001 (AER), next=0x140
        cfg[0x100..0x104].copy_from_slice(&(0x0001u32 | (0x140u32 << 20)).to_le_bytes());
        // ExtCap at 0x140: cap_id=0x0003 (DSN), next=0x000
        cfg[0x140..0x144].copy_from_slice(&0x0003u32.to_le_bytes());
        cfg[0x144..0x148].copy_from_slice(&0x89ab_cdefu32.to_le_bytes());
        cfg[0x148..0x14c].copy_from_slice(&0x0123_4567u32.to_le_bytes());
        assert_eq!(parse_pcie_dsn(&cfg), Some(0x0123_4567_89ab_cdef));
    }

    #[test]
    fn parse_pcie_dsn_handles_cycles_and_missing_cap() {
        let mut cfg = vec![0u8; 0x120];
        cfg[0x100..0x104].copy_from_slice(&(0x0001u32 | (0x100u32 << 20)).to_le_bytes());
        assert_eq!(parse_pcie_dsn(&cfg), None);
    }

    #[test]
    fn normalize_bdf_and_ladders() {
        assert_eq!(normalize_bdf("81:00.0").as_deref(), Some("0000:81:00.0"));
        assert_eq!(
            normalize_bdf("0000:B3:00.0").as_deref(),
            Some("0000:b3:00.0")
        );
        assert_eq!(normalize_bdf("bad"), None);
        assert_eq!(GpuFamily::from_pci_device(0x1db5), GpuFamily::Gv100);
        assert!(GpuFamily::Gv100.supports_live_calibration());
        assert!(!GpuFamily::Gp100.supports_live_calibration());
        assert!(!GpuFamily::Ga100.supports_live_calibration());
        assert_eq!(GpuFamily::Ga100.stock_hbm_ndiv(), 64);
        assert_eq!(GpuFamily::Ga100.hbm_ladder(), &[80, 76, 72, 70, 67, 64]);
        assert_eq!(GpuFamily::Gp100.stock_hbm_ndiv(), 53);
        assert_eq!(GpuFamily::Gp100.hbm_ladder(), &[66, 62, 58, 55, 53]);
        assert_eq!(GpuFamily::Gv100.next_lower_hbm(82), Some(78));
        assert_eq!(GpuFamily::Gv100.next_lower_hbm(65), None);
        assert_eq!(GpuFamily::Gv100.next_lower_gpc(190, true), Some(184));
        assert_eq!(GpuFamily::Gv100.next_lower_gpc(172, true), None);
        assert_eq!(GpuFamily::Gv100.gpc_ladder(false), &[172]);
        assert_eq!(pci_gpu_id_of_bdf("0000:81:00.0"), Some(0x0000_8100));
        assert_eq!(pci_gpu_id_of_bdf("0001:b3:04.0"), Some(0x0001_b304));
        assert_eq!(parse_bdf_parts("81:00.0"), Some((None, 0x81, 0, 0)));
        assert_eq!(parse_bdf_parts("0000:81:00.0"), Some((Some(0), 0x81, 0, 0)));
    }

    #[test]
    fn fault_bdf_matches_explicit_and_functionless_devices() {
        assert!(fault_bdf_matches("0000:81:00.1", "0000:81:00.1"));
        assert!(!fault_bdf_matches("0000:81:00.1", "0000:81:00.0"));
        assert!(fault_bdf_matches("0000:81:00", "0000:81:00.1"));
        assert!(!fault_bdf_matches("0000:81:00", "0000:81:01.0"));
    }

    #[test]
    fn parse_proc_info_extracts_uuid_and_minor() {
        let txt = "Model: \t\t NVIDIA GPU (0x1db5)\n\
                   GPU UUID: \t GPU-11223344-5566-7788-99aa-bbccddeeff00\n\
                   Device Minor: \t 3\n";
        let (uuid, minor) = parse_proc_gpu_info(txt);
        assert_eq!(
            uuid.as_deref(),
            Some("GPU-11223344-5566-7788-99aa-bbccddeeff00")
        );
        assert_eq!(minor, Some(3));
    }

    #[test]
    fn parse_proc_info_ignores_uninitialized_placeholder_uuid() {
        let txt = "Model: \t\t Tesla V100-SXM2-32GB\n\
                   GPU UUID: \t GPU-????????-????-????-????-????????????\n\
                   Device Minor: \t 0\n";
        let (uuid, minor) = parse_proc_gpu_info(txt);
        assert_eq!(uuid, None);
        assert_eq!(minor, Some(0));
    }

    #[test]
    fn pcie_v100_ladder_stops_at_its_rated_boost() {
        let gv = GpuFamily::Gv100;
        // V100-PCIE-16GB (10de:1db4): 1380 MHz rated boost -> 184 is the top rung.
        assert_eq!(rated_max_boost_mhz_for_device(0x1db4), Some(1380));
        assert_eq!(rated_max_boost_mhz_for_device(0x1db6), Some(1380));
        assert_eq!(
            gv.gpc_ladder_for_card(true, Some(1380)),
            vec![184, 180, 172]
        );
        // SXM2 (1530 MHz) and unknown boost keep the full ladder.
        assert_eq!(rated_max_boost_mhz_for_device(0x1db5), None);
        assert_eq!(
            gv.gpc_ladder_for_card(true, Some(1530)),
            vec![190, 184, 180, 172]
        );
        assert_eq!(gv.gpc_ladder_for_card(true, None), vec![190, 184, 180, 172]);
        // Exactly at a rung counts as allowed; below the baseline leaves nothing to probe.
        assert_eq!(
            gv.gpc_ladder_for_card(true, Some(1425)),
            vec![190, 184, 180, 172]
        );
        assert_eq!(gv.gpc_ladder_for_card(true, Some(1379)), vec![180, 172]);
        assert!(gv.gpc_ladder_for_card(true, Some(1200)).is_empty());
        // `v100_pmu_volt=0` still caps at 172 whatever the boost.
        assert_eq!(gv.gpc_ladder_for_card(false, Some(1530)), vec![172]);
    }

    fn gpu_with(bdf: &str, dsn: Option<u64>, uuid: Option<&str>) -> DiscoveredGpu {
        DiscoveredGpu {
            bdf: bdf.into(),
            id: build_gpu_id(dsn, uuid, bdf),
            dsn,
            uuid: uuid.map(str::to_string),
            minor: Some(0),
            pci_device: 0x1db4,
            family: GpuFamily::Gv100,
        }
    }

    #[test]
    fn colliding_dsn_or_uuid_is_not_used_as_card_identity() {
        // Two cards behind one PCIe switch in a VFIO guest reporting the same DSN fall back to
        // their (distinct) UUIDs; a third card with a unique DSN keeps it.
        let mut gpus = vec![
            gpu_with("0000:04:00.0", Some(0x1234), Some("GPU-aaaa")),
            gpu_with("0000:05:00.0", Some(0x1234), Some("GPU-bbbb")),
            gpu_with("0000:06:00.0", Some(0x5678), Some("GPU-cccc")),
        ];
        drop_colliding_identities(&mut gpus);
        assert_eq!(gpus[0].id, "uuid:GPU-aaaa");
        assert_eq!(gpus[1].id, "uuid:GPU-bbbb");
        assert_eq!(gpus[2].id, "dsn:0000000000005678");

        // Same DSN and same UUID on two devices: neither is a card identity, both are BDF-only.
        let mut gpus = vec![
            gpu_with("0000:04:00.0", Some(0x1234), Some("GPU-aaaa")),
            gpu_with("0000:05:00.0", Some(0x1234), Some("GPU-aaaa")),
        ];
        drop_colliding_identities(&mut gpus);
        assert_eq!(gpus[0].id, "bdf:0000:04:00.0");
        assert_eq!(gpus[1].id, "bdf:0000:05:00.0");
        assert!(!gpus[0].has_stable_identity() && !gpus[1].has_stable_identity());

        // Functions of one PCI device may share a DSN and keep it.
        let mut gpus = vec![
            gpu_with("0000:81:00.0", Some(0x42), None),
            gpu_with("0000:81:00.1", Some(0x42), None),
        ];
        drop_colliding_identities(&mut gpus);
        assert_eq!(gpus[0].id, "dsn:0000000000000042");
        assert_eq!(gpus[1].id, "dsn:0000000000000042");
    }

    #[test]
    fn discovery_drops_a_dsn_shared_by_two_cards() {
        let root = std::env::temp_dir().join(format!("nvdriver-tune-dsn-{}", std::process::id()));
        let pci = root.join("pci");
        let procfs = root.join("proc");
        let mut cfg = vec![0u8; 0x200];
        cfg[0x100..0x104].copy_from_slice(&0x0003u32.to_le_bytes());
        cfg[0x104..0x108].copy_from_slice(&0x0000_0001u32.to_le_bytes());
        for (bdf, uuid) in [("0000:04:00.0", "GPU-aaaa"), ("0000:05:00.0", "GPU-bbbb")] {
            let dev = pci.join(bdf);
            fs::create_dir_all(&dev).unwrap();
            fs::create_dir_all(root.join("drivers/nvidia_rs")).unwrap();
            std::os::unix::fs::symlink(root.join("drivers/nvidia_rs"), dev.join("driver")).unwrap();
            fs::write(dev.join("vendor"), "0x10de\n").unwrap();
            fs::write(dev.join("device"), "0x1db4\n").unwrap();
            fs::write(dev.join("config"), &cfg).unwrap();
            fs::create_dir_all(procfs.join(bdf)).unwrap();
            fs::write(
                procfs.join(bdf).join("information"),
                format!("GPU UUID: \t {uuid}\nDevice Minor: \t 0\n"),
            )
            .unwrap();
        }
        let gpus = discover_gpus_in(&pci, &procfs);
        let ids: Vec<&str> = gpus.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(ids, ["uuid:GPU-aaaa", "uuid:GPU-bbbb"]);
        fs::remove_dir_all(root).unwrap();
    }
}
