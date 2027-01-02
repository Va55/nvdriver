//! GP102 (GTX 1080 Ti / Tesla P40) GPU Boost 3.0 VBIOS table parsers (`gp10x_boost3_vbios`).
//!
//! Standalone `no_std` core parser module extracting and structurally validating the BIT `P` v2
//! and DCB 4.1 VBIOS inputs consumed by [`super::gp10x_boost3_governor`]:
//! - Factory OC GPC2CLK delta (`BIT 'P' +0x98`)
//! - Voltage Rail `relLimitVfeEquIdx` (`BIT 'P' +0x68`)
//! - Power Policy v3.0 `TOTAL_GPU` envelope (`BIT 'P' +0x2c`)
//! - Thermal Policy v1.0 target temperature (`BIT 'P' +0x50`)
//! - DCB 4.1 I2C / EXTDEV v4.0 + Power Sensors / ICCSENSE v2.0 INA3221 coordinates (`BIT 'P' +0x28`)
//!
//! Evidence classes (paired with [`super::gp10x_boost3_governor`] under documented stock
//! divergence `SD-5596` (paired with `SD-3973`) in `docs/STOCK_DIVERGENCES.md`, where host-side Boost 3.0 admission
//! validates these VBIOS tables before enabling host-regulated power/thermal boost):
//! - Open source:
//!   - Linux v6.8 / v7.3 Nouveau (MIT): `nvkm/subdev/bios/{dcb,extdev,i2c,iccsense}.c`
//!     (DCB 4.1 header/signature `0x4edcbdcb`, I2C v4.1 port mapping, EXTDEV v4.0 INA3221
//!     `0x4e`, ICCSENSE v2.0)
//!   - `NVIDIA/open-gpu-doc` `BIOS-Information-Table.html`: BIT `P` v2 pointers
//!     `+0x28` (Power Sensors), `+0x2c` (Power Policy), `+0x50` (Thermal Policy),
//!     `+0x68` (Voltage Rail)
//! - Original-driver mmiotrace observation (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt`,
//!   NVIDIA 580.178.04 on GP102 `10de:1b06`, VBIOS `86.02.39.00.90`):
//!   - `CLK_01` `dom[0]+0x24 = 0x000251c0` (+152,000 kHz GPC2CLK factory offset from BIT `P` +0x98)
//!   - `PMGR_2A` / `PMGR_27` (L753760-L759629): INA3221 at port 2, 7-bit addr `0x40`,
//!     3 channels at `0x0500` UFXP8.8 = 5.0 mOhm each.
//! - Refusal ordering, strict structural extent checks, and Tesla P40 absent-thermal
//!   fallback belong to the host-side `SD-5596` admission gate (see `docs/STOCK_DIVERGENCES.md`).

use super::{
    gp107_voltage,
    gp10x_boost3_governor::{
        gp102_boost3_in_scope, power_envelope_mw, Ina3221Config, DEFAULT_THERMAL_TARGET_C,
        MAX_FACTORY_DELTA_KHZ, MIN_THERMAL_TARGET_C, PCI_ID_TESLA_P40,
    },
    pmgr_i2c::PMGR_I2C_MAX_PORTS,
    rom_bit,
};
use crate::le;

const BIT_P_ICCSENSE_PTR: usize = 0x28;
const BIT_P_POWER_POLICY_PTR: usize = 0x2c;
const BIT_P_THERM_POLICY_PTR: usize = 0x50;
const BIT_P_VOLT_RAIL_PTR: usize = 0x68;
const BIT_P_FACTORY_OC_PTR: usize = 0x98;

const DCB_SIGNATURE: u32 = 0x4edc_bdcb;
const EXTDEV_TYPE_INA3221: u8 = 0x4e;
const POWER_POLICY_TYPE_TOTAL_GPU: u8 = 0x21;

/// Diagnostic code emitted on clean GP102 Boost 3.0 VBIOS/bring-up refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Boost3Refusal {
    UnsupportedDevice = 1,
    BitOrPerfToken = 2,
    VoltRailTable = 3,
    PowerPolicyTable = 4,
    ThermalPolicyTable = 5,
    Ina3221Vbios = 6,
    FactoryOcTable = 7,
    Ina3221LiveProbe = 8,
    PmuVfeMonitor = 9,
    LadderBuild = 10,
}

/// Validated VBIOS configuration for GP102 GPU Boost 3.0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Boost3VbiosConfig {
    pub factory_delta_khz: i32,
    pub rel_vfe_idx: u8,
    pub min_power_mw: u32,
    pub rated_power_mw: u32,
    pub max_power_mw: u32,
    pub thermal_target_c: u32,
    pub ina3221: Ina3221Config,
}

#[derive(Clone, Copy)]
enum TableHeaderLayout {
    /// BIT `P` VBIOS table header `[version, header_size, entry_size, count]`.
    SizeThenCount,
    /// DCB sub-table header `[version, header_size, count, entry_size]`.
    CountThenSize,
}

fn slice_checked_table(
    tbl: &[u8],
    layout: TableHeaderLayout,
    version: u8,
    min_hsz: usize,
    min_esz: usize,
    allow_empty: bool,
    err: Boost3Refusal,
) -> Result<(&[u8], &[u8], usize, usize), Boost3Refusal> {
    if tbl.len() < 4 || tbl.len() < min_hsz || tbl[0] != version {
        return Err(err);
    }
    let hsz = usize::from(tbl[1]);
    let (esz, cnt) = match layout {
        TableHeaderLayout::SizeThenCount => (usize::from(tbl[2]), usize::from(tbl[3])),
        TableHeaderLayout::CountThenSize => (usize::from(tbl[3]), usize::from(tbl[2])),
    };
    if hsz < min_hsz || esz < min_esz || (!allow_empty && cnt == 0) {
        return Err(err);
    }
    let header = tbl.get(..hsz).ok_or(err)?;
    let total = cnt
        .checked_mul(esz)
        .and_then(|n| hsz.checked_add(n))
        .ok_or(err)?;
    let entries = tbl.get(hsz..total).ok_or(err)?;
    Ok((header, entries, esz, cnt))
}

/// Validate a standard BIT `P` VBIOS table (`[version, header_size, entry_size, count]`)
/// covering the full declared header and entry array.
fn checked_vbios_table(
    tbl: &[u8],
    version: u8,
    min_hsz: usize,
    min_esz: usize,
    allow_empty: bool,
    err: Boost3Refusal,
) -> Result<(&[u8], &[u8], usize), Boost3Refusal> {
    let (header, entries, esz, _) = slice_checked_table(
        tbl,
        TableHeaderLayout::SizeThenCount,
        version,
        min_hsz,
        min_esz,
        allow_empty,
        err,
    )?;
    Ok((header, entries, esz))
}

/// Validate a DCB sub-table (`[version, header_size, count, entry_size]`) covering the full
/// declared header and entry array.
fn checked_dcb_table(
    tbl: &[u8],
    version: u8,
    min_hsz: usize,
    min_esz: usize,
    allow_empty: bool,
    err: Boost3Refusal,
) -> Result<(&[u8], &[u8], usize, usize), Boost3Refusal> {
    slice_checked_table(
        tbl,
        TableHeaderLayout::CountThenSize,
        version,
        min_hsz,
        min_esz,
        allow_empty,
        err,
    )
}

fn required_dcb_subtable<'a>(
    rom: &'a [u8],
    src: &[u8],
    ptr_offset: usize,
    err: Boost3Refusal,
) -> Result<&'a [u8], Boost3Refusal> {
    let ptr = usize::from(
        le::get::u16(src, ptr_offset)
            .filter(|&p| p != 0)
            .ok_or(err)?,
    );
    rom.get(ptr..).ok_or(err)
}

fn required_bit_table<'a>(
    rom: &'a [u8],
    perf: &[u8],
    ptr_offset: usize,
    err: Boost3Refusal,
) -> Result<&'a [u8], Boost3Refusal> {
    optional_bit_table(rom, perf, ptr_offset, err)?.ok_or(err)
}

fn optional_bit_table<'a>(
    rom: &'a [u8],
    perf: &[u8],
    ptr_offset: usize,
    err: Boost3Refusal,
) -> Result<Option<&'a [u8]>, Boost3Refusal> {
    if perf.len() <= ptr_offset {
        return Ok(None);
    }
    let ptr = le::get::u32(perf, ptr_offset).ok_or(err)?;
    if ptr == 0 {
        return Ok(None);
    }
    rom.get(ptr as usize..).map(Some).ok_or(err)
}

/// Read the GPC2CLK (domain 0) signed factory-OC MHz range from the `BIT 'C'` v2 Clock Domains
/// table (`_nv059905rm` / `nvml_ctrl::factory_oc_deltas`).
///
/// Returns `Ok(None)` when domain 0 is not a `MASTER` domain (`usage != 1`) or declares a `(0, 0)`
/// OC range (meaning domain 0 consumes no Factory OC delta row, so row 0 belongs to a later
/// domain such as MCLK). Fails closed with `FactoryOcTable` if `BIT 'C'` or the Clock Domains
/// table is missing or malformed.
fn parse_gpc_clock_domain_oc_range(rom: &[u8]) -> Result<Option<(i32, i32)>, Boost3Refusal> {
    const BIT_C_CLOCK_DOMAINS_PTR: usize = 8;
    const MAX_CLOCK_DOMAINS: usize = 32;
    let clock = gp107_voltage::locate_token_v2(rom, rom_bit::BitTokenId::Clock)
        .map_err(|_| Boost3Refusal::FactoryOcTable)?;
    let tbl = required_bit_table(
        rom,
        clock,
        BIT_C_CLOCK_DOMAINS_PTR,
        Boost3Refusal::FactoryOcTable,
    )?;
    let version = *tbl.first().ok_or(Boost3Refusal::FactoryOcTable)?;
    if !matches!(version, 0x10 | 0x35) {
        return Err(Boost3Refusal::FactoryOcTable);
    }
    let (header, entries, esz) =
        checked_vbios_table(tbl, version, 5, 7, false, Boost3Refusal::FactoryOcTable)?;
    if usize::from(header[3]) > MAX_CLOCK_DOMAINS || !matches!(header[4], 0..=2) {
        return Err(Boost3Refusal::FactoryOcTable);
    }
    let dom0 = &entries[..esz];
    let usage = dom0[0] & 0x1f;
    let min_mhz = i32::from(le::get::u16(dom0, 3).ok_or(Boost3Refusal::FactoryOcTable)? as i16);
    let max_mhz = i32::from(le::get::u16(dom0, 5).ok_or(Boost3Refusal::FactoryOcTable)? as i16);
    if usage != 1 || (min_mhz, max_mhz) == (0, 0) {
        return Ok(None);
    }
    if min_mhz > max_mhz {
        return Err(Boost3Refusal::FactoryOcTable);
    }
    Ok(Some((min_mhz, max_mhz)))
}

/// Parse the Factory OC v1.0 GPC delta (`BIT 'P' +0x98`), matching the dual-array table layout
/// and Clock Domains domain-0 ownership rule decoded by stock `nvml_ctrl::factory_oc_deltas`
/// (`[ver=0x10, hsz>=6, delta_esz, delta_cnt, target_esz, target_cnt]` followed by `deltas` then
/// `targets`).
fn parse_factory_oc_delta_khz(rom: &[u8], perf: &[u8]) -> Result<i32, Boost3Refusal> {
    const MAX_FACTORY_OC_ROWS: usize = 32;
    let Some(tbl) = optional_bit_table(
        rom,
        perf,
        BIT_P_FACTORY_OC_PTR,
        Boost3Refusal::FactoryOcTable,
    )?
    else {
        return Ok(0);
    };
    if tbl.len() < 6 || tbl[0] != 0x10 {
        return Err(Boost3Refusal::FactoryOcTable);
    }
    let hsz = usize::from(tbl[1]);
    let delta_esz = usize::from(tbl[2]);
    let delta_cnt = usize::from(tbl[3]);
    let target_esz = usize::from(tbl[4]);
    let target_cnt = usize::from(tbl[5]);
    if hsz < 6
        || delta_cnt > MAX_FACTORY_OC_ROWS
        || target_cnt > MAX_FACTORY_OC_ROWS
        || (delta_cnt > 0 && delta_esz < 5)
        || (target_cnt > 0 && target_esz < 5)
    {
        return Err(Boost3Refusal::FactoryOcTable);
    }
    let deltas_bytes = delta_cnt
        .checked_mul(delta_esz)
        .ok_or(Boost3Refusal::FactoryOcTable)?;
    let targets_bytes = target_cnt
        .checked_mul(target_esz)
        .ok_or(Boost3Refusal::FactoryOcTable)?;
    let total_bytes = hsz
        .checked_add(deltas_bytes)
        .and_then(|n| n.checked_add(targets_bytes))
        .ok_or(Boost3Refusal::FactoryOcTable)?;
    if total_bytes > tbl.len() {
        return Err(Boost3Refusal::FactoryOcTable);
    }
    let deltas = &tbl[hsz..hsz + deltas_bytes];
    let targets = &tbl[hsz + deltas_bytes..total_bytes];
    // Match stock `nvml_ctrl::factory_oc`: after validating both array extents, treat wholly
    // unused zero rows as absent (0 delta) before requiring the `BIT 'C'` Clock Domains table.
    let row_used = |row: &[u8]| row[0] > 1 || le::get::u32(row, 1).is_none_or(|v| v != 0);
    let any_used = (delta_cnt > 0 && deltas.chunks_exact(delta_esz).any(row_used))
        || (target_cnt > 0 && targets.chunks_exact(target_esz).any(row_used));
    if !any_used || delta_cnt == 0 {
        return Ok(0);
    }
    let Some((min_mhz, max_mhz)) = parse_gpc_clock_domain_oc_range(rom)? else {
        return Ok(0);
    };
    let entry0 = &tbl[hsz..hsz + delta_esz];
    if entry0[0] == 0 {
        return Ok(0);
    }
    if entry0[0] != 1 {
        return Err(Boost3Refusal::FactoryOcTable);
    }
    let delta_khz = le::get::u32(entry0, 1)
        .map(|raw| raw as i32)
        .ok_or(Boost3Refusal::FactoryOcTable)?;
    if !(min_mhz * 1000..=max_mhz * 1000).contains(&delta_khz)
        || !(0..=MAX_FACTORY_DELTA_KHZ).contains(&delta_khz)
        || delta_khz % 1000 != 0
    {
        return Err(Boost3Refusal::FactoryOcTable);
    }
    Ok(delta_khz)
}

const MAX_VOLT_RAIL_ENTRIES: usize = 4;
const MAX_POWER_POLICY_ENTRIES: usize = 32;
const MAX_THERMAL_POLICY_ENTRIES: usize = 16;
const MAX_ICCSENSE_ENTRIES: usize = 16;

fn parse_volt_rail_rel_vfe(rom: &[u8], perf: &[u8]) -> Result<u8, Boost3Refusal> {
    let tbl = required_bit_table(rom, perf, BIT_P_VOLT_RAIL_PTR, Boost3Refusal::VoltRailTable)?;
    let (header, entries, esz) =
        checked_vbios_table(tbl, 0x10, 5, 11, false, Boost3Refusal::VoltRailTable)?;
    if usize::from(header[3]) > MAX_VOLT_RAIL_ENTRIES || !matches!(header[4], 0 | 1) {
        return Err(Boost3Refusal::VoltRailTable);
    }
    let rel_vfe = entries[..esz][4];
    if rel_vfe == u8::MAX {
        return Err(Boost3Refusal::VoltRailTable);
    }
    Ok(rel_vfe)
}

/// Parse the Total GPU Power (TGP) policy envelope `(min_mw, rated_mw, max_mw)` from Power
/// Policy Table v3.0 (`BIT 'P' +0x2c`), selecting the row indexed by header `+0x0a`
/// (`tgpPolicyIdx`, matching `gv100_pmu_tables::pwr_policy_tgp_limits` and verified on GP102
/// `10de:1b06` ROM where `tgpPolicyIdx = 2` points to `type = 0x21, ch = 0`).
fn parse_power_limits_mw(rom: &[u8], perf: &[u8]) -> Result<(u32, u32, u32), Boost3Refusal> {
    const POWER_POLICY_TGP_IDX_OFF: usize = 0x0a;
    let tbl = required_bit_table(
        rom,
        perf,
        BIT_P_POWER_POLICY_PTR,
        Boost3Refusal::PowerPolicyTable,
    )?;
    let (header, entries, esz) =
        checked_vbios_table(tbl, 0x30, 38, 46, false, Boost3Refusal::PowerPolicyTable)?;
    let cnt = usize::from(header[3]);
    let tgp_idx = usize::from(header[POWER_POLICY_TGP_IDX_OFF]);
    if cnt > MAX_POWER_POLICY_ENTRIES || tgp_idx >= cnt {
        return Err(Boost3Refusal::PowerPolicyTable);
    }
    let entry = &entries[tgp_idx * esz..(tgp_idx + 1) * esz];
    if entry[0] != POWER_POLICY_TYPE_TOTAL_GPU || entry[1] != 0 {
        return Err(Boost3Refusal::PowerPolicyTable);
    }
    let min_mw = le::get::u32(entry, 2).ok_or(Boost3Refusal::PowerPolicyTable)?;
    let rated_mw = le::get::u32(entry, 6).ok_or(Boost3Refusal::PowerPolicyTable)?;
    let max_mw = le::get::u32(entry, 10).ok_or(Boost3Refusal::PowerPolicyTable)?;
    power_envelope_mw(min_mw, rated_mw, max_mw).ok_or(Boost3Refusal::PowerPolicyTable)
}

/// Parse the Thermal Policy v1.0 target temperature (`BIT 'P' +0x50`, stock `_nv013046rm`
/// layout: header `>= 6` bytes, entries `>= 24` bytes, `header[4]` target index, entry bytes
/// `0` class and `2..4` signed 11.5 °C rated target).
///
/// Validates the full declared table extent before returning `Ok(None)` when the VBIOS
/// explicitly omits a thermal policy target (`BIT 'P' +0x50 == 0`, zero entries, or
/// `target_idx == 0xff`, as on passive datacenter Tesla P40 boards). Note that
/// [`Boost3VbiosConfig::from_rom`] requires the mandatory `VoltRailTable` pointer at
/// `BIT 'P' +0x68`, so shortened BIT `'P'` tokens (`len < 0x6c`) fail earlier with
/// [`Boost3Refusal::VoltRailTable`]. Enforces the scaled S11.5 fixed-point range
/// `[MIN_THERMAL_TARGET_C << 5, DEFAULT_THERMAL_TARGET_C << 5]` before converting to whole degrees.
fn parse_thermal_target_c(rom: &[u8], perf: &[u8]) -> Result<Option<u32>, Boost3Refusal> {
    let Some(tbl) = optional_bit_table(
        rom,
        perf,
        BIT_P_THERM_POLICY_PTR,
        Boost3Refusal::ThermalPolicyTable,
    )?
    else {
        return Ok(None);
    };
    let (header, entries, esz) =
        checked_vbios_table(tbl, 0x10, 6, 24, true, Boost3Refusal::ThermalPolicyTable)?;
    let cnt = usize::from(header[3]);
    if cnt > MAX_THERMAL_POLICY_ENTRIES {
        return Err(Boost3Refusal::ThermalPolicyTable);
    }
    let target_idx_raw = header[4];
    if cnt == 0 || target_idx_raw == u8::MAX {
        return Ok(None);
    }
    let target_idx = usize::from(target_idx_raw);
    if target_idx >= cnt {
        return Err(Boost3Refusal::ThermalPolicyTable);
    }
    let off = target_idx * esz;
    let entry = &entries[off..off + esz];
    if entry[0] != 1 {
        return Err(Boost3Refusal::ThermalPolicyTable);
    }
    let raw = le::get::u16(entry, 2).ok_or(Boost3Refusal::ThermalPolicyTable)?;
    let min_raw = (MIN_THERMAL_TARGET_C << 5) as u16;
    let max_raw = (DEFAULT_THERMAL_TARGET_C << 5) as u16;
    if raw >= 0x8000 || !(min_raw..=max_raw).contains(&raw) {
        return Err(Boost3Refusal::ThermalPolicyTable);
    }
    Ok(Some(u32::from(raw >> 5)))
}

/// Strict GP102 Boost 3.0 INA3221 admission parser over an assembled `&[u8]` ROM slice.
///
/// Separate from `rmapi::nvml_ctrl::read_prom_vbios_ina3221` (which streams 32-bit words from
/// `PROM_BASE` and returns the first <=100 mOhm sensor for NVML telemetry): Boost 3.0 admission
/// must walk the full declared table extents, fail closed on duplicate INA3221 records, dangling
/// `0xff` EXTDEV slots, fractional UFXP8.8 shunts, and shunts > 20 mOhm (`SD-5596`).
fn parse_ina3221_vbios(rom: &[u8], perf: &[u8]) -> Result<Ina3221Config, Boost3Refusal> {
    // DCB 4.1 header -> I2C table (+0x04) and EXTDEV table (+0x12) (Nouveau bios/{i2c,extdev}.c).
    let dcb_tail = required_dcb_subtable(rom, rom, 0x36, Boost3Refusal::Ina3221Vbios)?;
    // Root DCB 4.1 may legitimately have zero display output entries on display-less boards
    // (such as Tesla P40); only the header pointers (+0x04 CCB, +0x12 EXTDEV) are consumed.
    let (dcb, _, _, _) =
        checked_dcb_table(dcb_tail, 0x41, 0x16, 8, true, Boost3Refusal::Ina3221Vbios)?;
    if le::get::u32(dcb, 6) != Some(DCB_SIGNATURE) {
        return Err(Boost3Refusal::Ina3221Vbios);
    }
    let i2c_tail = required_dcb_subtable(rom, dcb, 4, Boost3Refusal::Ina3221Vbios)?;
    let ext_tail = required_dcb_subtable(rom, dcb, 0x12, Boost3Refusal::Ina3221Vbios)?;
    // CCB v4.1 uses a 6-byte header (`_nv059935rm` 0x25fdc0..0x25fe10; `nvml_ctrl.rs:14499`):
    // byte 4 holds the primary index (low nibble) and byte 5 holds the secondary index (low nibble).
    let (i2c_hdr, i2c_entries, ccb_esz, i2c_cnt) =
        checked_dcb_table(i2c_tail, 0x41, 6, 4, false, Boost3Refusal::Ina3221Vbios)?;
    // EXTDEV v4.0 minimum header is 4 bytes (`gp100_power_sensor.rs:236`, `gv100_pmu_tables.rs:810`).
    let (_, ext_entries, ext_esz, ext_cnt) =
        checked_dcb_table(ext_tail, 0x40, 4, 4, false, Boost3Refusal::Ina3221Vbios)?;

    // BIT 'P' +0x28 Power Sensors / ICCSENSE v2.0 (Nouveau bios/iccsense.c + PMGR_27 mmiotrace).
    let ps = required_bit_table(rom, perf, BIT_P_ICCSENSE_PTR, Boost3Refusal::Ina3221Vbios)?;
    let (ps_hdr, ps_entries, ps_esz) =
        checked_vbios_table(ps, 0x20, 8, 13, false, Boost3Refusal::Ina3221Vbios)?;
    if usize::from(ps_hdr[3]) > MAX_ICCSENSE_ENTRIES {
        return Err(Boost3Refusal::Ina3221Vbios);
    }

    let mut found: Option<Ina3221Config> = None;
    for entry in ps_entries.chunks_exact(ps_esz) {
        // ICCSENSE v2.0 stores the power-device class in the low nibble (`nvml_ctrl.rs:14534`).
        if (entry[0] & 0x0f) != 1 {
            continue;
        }
        let ext_id = usize::from(entry[1]);
        if ext_id >= ext_cnt {
            return Err(Boost3Refusal::Ina3221Vbios);
        }
        let ext_row = &ext_entries[ext_id * ext_esz..(ext_id + 1) * ext_esz];
        if ext_row[0] == u8::MAX {
            return Err(Boost3Refusal::Ina3221Vbios);
        }
        if ext_row[0] != EXTDEV_TYPE_INA3221 {
            continue;
        }
        if ext_row[1] & 1 != 0 {
            return Err(Boost3Refusal::Ina3221Vbios);
        }
        let addr_7bit = ext_row[1] >> 1;
        if !(0x40..=0x43).contains(&addr_7bit) {
            return Err(Boost3Refusal::Ina3221Vbios);
        }
        // DCB I2C (CCB) v4.1 header bytes 4 (primary) and 5 (secondary) hold the 4-bit CCB
        // entry indices (`0x0f` = absent), matching stock `_nv059935rm` / `nvml_ctrl::read_prom_vbios_ina3221`.
        let bus_sel = (ext_row[2] >> 4) & 1;
        let ccb_idx_raw = i2c_hdr[4 + usize::from(bus_sel)] & 0x0f;
        let ccb_idx = usize::from(ccb_idx_raw);
        if ccb_idx_raw == 0x0f || ccb_idx >= i2c_cnt {
            return Err(Boost3Refusal::Ina3221Vbios);
        }
        let ccb_row = &i2c_entries[ccb_idx * ccb_esz..(ccb_idx + 1) * ccb_esz];
        let drive_port =
            u32::from(le::get::u16(ccb_row, 0).ok_or(Boost3Refusal::Ina3221Vbios)? & 0x1f);
        if drive_port >= PMGR_I2C_MAX_PORTS {
            return Err(Boost3Refusal::Ina3221Vbios);
        }
        // ICCSENSE v2.0 bit 0 of entry[2] selects UFXP8.8 mOhm (`1`, Pascal/Volta: fractional
        // byte at 5+2*i, integer mOhm at 6+2*i) vs integer u16 mOhm (`0`, `_nv013039rm` /
        // `nvml_ctrl.rs:14576-14593`).
        let use_fxp8_8 = (entry[2] & 0x01) != 0;
        let mut shunt_mohm = [0u32; 3];
        let mut any_nonzero = false;
        for (ch, dst) in shunt_mohm.iter_mut().enumerate() {
            let whole = if use_fxp8_8 {
                let frac = entry[5 + ch * 2];
                if frac != 0 {
                    return Err(Boost3Refusal::Ina3221Vbios);
                }
                u32::from(entry[6 + ch * 2])
            } else {
                u32::from(le::get::u16(entry, 5 + ch * 2).ok_or(Boost3Refusal::Ina3221Vbios)?)
            };
            if whole > 20 {
                return Err(Boost3Refusal::Ina3221Vbios);
            }
            *dst = whole;
            if whole != 0 {
                any_nonzero = true;
            }
        }
        if !any_nonzero {
            return Err(Boost3Refusal::Ina3221Vbios);
        }
        let cfg = Ina3221Config {
            port: drive_port,
            addr_7bit,
            shunt_mohm,
        };
        if found.is_some() {
            return Err(Boost3Refusal::Ina3221Vbios);
        }
        found = Some(cfg);
    }
    found.ok_or(Boost3Refusal::Ina3221Vbios)
}

impl Boost3VbiosConfig {
    /// Parse and structurally validate all VBIOS inputs required for GP102 Boost 3.0.
    ///
    /// `rom` must be the assembled runtime VBIOS image (that is, already passed through
    /// `gp107_voltage::assemble_prom_image` when sourced from a multi-image PROM dump so BIT
    /// pointers index directly into `rom`).
    pub fn from_rom(rom: &[u8], boot0: u32, pci_id: u32) -> Result<Self, Boost3Refusal> {
        if !gp102_boost3_in_scope(boot0, pci_id) {
            return Err(Boost3Refusal::UnsupportedDevice);
        }
        let perf = gp107_voltage::locate_token_v2(rom, rom_bit::BitTokenId::Perf)
            .map_err(|_| Boost3Refusal::BitOrPerfToken)?;
        let factory_delta_khz = parse_factory_oc_delta_khz(rom, perf)?;
        let rel_vfe_idx = parse_volt_rail_rel_vfe(rom, perf)?;
        let (min_power_mw, rated_power_mw, max_power_mw) = parse_power_limits_mw(rom, perf)?;
        let thermal_target_c = match parse_thermal_target_c(rom, perf)? {
            Some(target_c) => target_c,
            // Passive datacenter Tesla P40 VBIOS omits Thermal Policy target entry ("N/A");
            // fall back to 84 C (8 C below 92 C slowdown). Active-cooled boards require a target.
            None if pci_id == PCI_ID_TESLA_P40 => DEFAULT_THERMAL_TARGET_C,
            None => return Err(Boost3Refusal::ThermalPolicyTable),
        };
        let ina3221 = parse_ina3221_vbios(rom, perf)?;
        Ok(Self {
            factory_delta_khz,
            rel_vfe_idx,
            min_power_mw,
            rated_power_mw,
            max_power_mw,
            thermal_target_c,
            ina3221,
        })
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::gp10x_boost3_governor::PCI_ID_GTX_1080_TI;

    const GP102_BOOT0: u32 = 0x1320_00a1;

    fn update_bit_header_checksum(rom: &mut [u8], bit_off: usize) {
        let sum = rom[bit_off..bit_off + 11]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        rom[bit_off + 11] = 0u8.wrapping_sub(sum);
    }

    fn write_bit_perf_header(rom: &mut [u8], bit_off: usize, perf_off: u16, perf_len: u16) {
        rom[bit_off..bit_off + 6].copy_from_slice(b"\xff\xb8BIT\x00");
        rom[bit_off + 6..bit_off + 8].copy_from_slice(&0x0100u16.to_le_bytes());
        rom[bit_off + 8] = 12;
        rom[bit_off + 9] = 6;
        rom[bit_off + 10] = 1;
        update_bit_header_checksum(rom, bit_off);
        let tok = bit_off + 12;
        rom[tok] = b'P';
        rom[tok + 1] = 2;
        rom[tok + 2..tok + 4].copy_from_slice(&perf_len.to_le_bytes());
        rom[tok + 4..tok + 6].copy_from_slice(&perf_off.to_le_bytes());
    }

    fn append_bit_clock_domains(
        rom: &mut [u8],
        bit_off: usize,
        clock_off: u16,
        clk_dom_off: u32,
        gpc_range_mhz: (i16, i16),
        mclk_range_mhz: (i16, i16),
    ) {
        let idx = usize::from(rom[bit_off + 10]);
        rom[bit_off + 10] = (idx + 1) as u8;
        update_bit_header_checksum(rom, bit_off);
        let tok = bit_off + 12 + idx * 6;
        rom[tok] = b'C';
        rom[tok + 1] = 2;
        rom[tok + 2..tok + 4].copy_from_slice(&0x1cu16.to_le_bytes());
        rom[tok + 4..tok + 6].copy_from_slice(&clock_off.to_le_bytes());
        let co = usize::from(clock_off);
        rom[co + 8..co + 12].copy_from_slice(&clk_dom_off.to_le_bytes());
        // Clock Domains v0x10 (HAL 2 = GP102): hsz=7, esz=9, cnt=3 (0=GPC2CLK, 1=XBAR, 2=MCLK).
        let cd = clk_dom_off as usize;
        rom[cd..cd + 7].copy_from_slice(&[0x10, 7, 9, 3, 2, 0xe8, 0x03]);
        // Domain 0: GPC2CLK MASTER
        rom[cd + 7] = 1;
        rom[cd + 7 + 3..cd + 7 + 5].copy_from_slice(&gpc_range_mhz.0.to_le_bytes());
        rom[cd + 7 + 5..cd + 7 + 7].copy_from_slice(&gpc_range_mhz.1.to_le_bytes());
        // Domain 1: XBAR SLAVE
        rom[cd + 7 + 9] = 2;
        // Domain 2: MCLK MASTER
        rom[cd + 7 + 18] = 1;
        rom[cd + 7 + 18 + 3..cd + 7 + 18 + 5].copy_from_slice(&mclk_range_mhz.0.to_le_bytes());
        rom[cd + 7 + 18 + 5..cd + 7 + 18 + 7].copy_from_slice(&mclk_range_mhz.1.to_le_bytes());
    }

    fn make_synthetic_gp102_rom(
        factory_delta_khz: i32,
        rated_power_mw: u32,
        thermal_target_c: u16,
        shunt_mohm: u8,
    ) -> std::vec::Vec<u8> {
        let mut rom = std::vec![0u8; 0x1000];
        write_bit_perf_header(&mut rom, 0x100, 0x0200, 0x9c);
        append_bit_clock_domains(&mut rom, 0x100, 0x02c0, 0x0340, (-400, 2400), (-1000, 1000));

        rom[0x200 + BIT_P_ICCSENSE_PTR..0x200 + BIT_P_ICCSENSE_PTR + 4]
            .copy_from_slice(&0x0400u32.to_le_bytes());
        rom[0x200 + BIT_P_POWER_POLICY_PTR..0x200 + BIT_P_POWER_POLICY_PTR + 4]
            .copy_from_slice(&0x0500u32.to_le_bytes());
        rom[0x200 + BIT_P_THERM_POLICY_PTR..0x200 + BIT_P_THERM_POLICY_PTR + 4]
            .copy_from_slice(&0x0700u32.to_le_bytes());
        rom[0x200 + BIT_P_VOLT_RAIL_PTR..0x200 + BIT_P_VOLT_RAIL_PTR + 4]
            .copy_from_slice(&0x0800u32.to_le_bytes());
        rom[0x200 + BIT_P_FACTORY_OC_PTR..0x200 + BIT_P_FACTORY_OC_PTR + 4]
            .copy_from_slice(&0x0880u32.to_le_bytes());

        // DCB 4.1 @ 0x0900, I2C @ 0x0940, EXTDEV @ 0x0980.
        rom[0x36..0x38].copy_from_slice(&0x0900u16.to_le_bytes());
        rom[0x0900] = 0x41;
        rom[0x0901] = 0x23;
        rom[0x0902] = 1; // 1 DCB device entry
        rom[0x0903] = 8; // 8-byte DCB 4.1 entry stride
        rom[0x0904..0x0906].copy_from_slice(&0x0940u16.to_le_bytes());
        rom[0x0906..0x090a].copy_from_slice(&DCB_SIGNATURE.to_le_bytes());
        rom[0x0912..0x0914].copy_from_slice(&0x0980u16.to_le_bytes());
        // DCB I2C (CCB) v4.1 (6B header per `_nv059935rm`): byte 4 = 0x02 (primary 2 -> port 2),
        // byte 5 = 0x03 (secondary 3 -> port 4). High nibble of byte 4 is 0 (distinct from byte 5)
        // so secondary-bus tests verify byte 5 is read rather than byte 4 >> 4.
        rom[0x0940..0x0946].copy_from_slice(&[0x41, 6, 4, 4, 0x02, 0x03]);
        rom[0x0946 + 2 * 4..0x0946 + 2 * 4 + 4].copy_from_slice(&[0xe2, 0x03, 0x00, 0x30]);
        rom[0x0946 + 3 * 4..0x0946 + 3 * 4 + 4].copy_from_slice(&[0xe4, 0x03, 0x00, 0x30]);
        // DCB EXTDEV v4.0: entry 0 = INA3221 @ 0x80 (7-bit 0x40), primary bus (0).
        rom[0x0980..0x0985].copy_from_slice(&[0x40, 5, 2, 4, 1]);
        rom[0x0985..0x0989].copy_from_slice(&[0x4e, 0x80, 0x00, 0x00]);

        // ICCSENSE v2.0 @ 0x0400: mode=1, extdev=0, unit_bit=1 (UFXP8.8), 3x shunt_mohm.
        rom[0x0400..0x0408].copy_from_slice(&[0x20, 8, 21, 1, 0, 0, 0, 0]);
        rom[0x0408] = 1;
        rom[0x0409] = 0;
        rom[0x040a] = 1;
        rom[0x0408 + 6] = shunt_mohm;
        rom[0x0408 + 8] = shunt_mohm;
        rom[0x0408 + 10] = shunt_mohm;

        // Power Policy v3.0 @ 0x0500: 1 entry, type=0x21 ch=0.
        rom[0x0500..0x0504].copy_from_slice(&[0x30, 38, 46, 1]);
        let pp = 0x0500 + 38;
        rom[pp] = 0x21;
        rom[pp + 1] = 0;
        rom[pp + 2..pp + 6].copy_from_slice(&125_000u32.to_le_bytes());
        rom[pp + 6..pp + 10].copy_from_slice(&rated_power_mw.to_le_bytes());
        rom[pp + 10..pp + 14].copy_from_slice(&300_000u32.to_le_bytes());

        // Thermal Policy v1.0 @ 0x0700: target_idx=0, active entry target_c << 5.
        rom[0x0700..0x0706].copy_from_slice(&[0x10, 6, 28, 1, 0, 0xff]);
        let tp = 0x0706;
        rom[tp] = 1;
        rom[tp + 2..tp + 4].copy_from_slice(&(thermal_target_c << 5).to_le_bytes());

        // VoltRail v1.0 @ 0x0800: rel_vfe=0.
        rom[0x0800..0x0805].copy_from_slice(&[0x10, 5, 11, 1, 0]);
        rom[0x0805..0x0809].copy_from_slice(&800_000u32.to_le_bytes());
        rom[0x0809] = 0;

        // Factory OC v1.0 @ 0x0880: entry 0 = type 1, delta_khz.
        rom[0x0880..0x0886].copy_from_slice(&[0x10, 6, 5, 1, 5, 0]);
        rom[0x0886] = 1;
        rom[0x0887..0x088b].copy_from_slice(&factory_delta_khz.to_le_bytes());
        rom
    }

    #[test]
    fn vbios_config_parses_valid_and_rejects_bad_limits() {
        let rom = make_synthetic_gp102_rom(152_000, 250_000, 84, 5);
        let cfg = Boost3VbiosConfig::from_rom(&rom, GP102_BOOT0, PCI_ID_GTX_1080_TI).unwrap();
        assert_eq!(cfg.factory_delta_khz, 152_000);
        assert_eq!(cfg.rel_vfe_idx, 0);
        assert_eq!(cfg.min_power_mw, 125_000);
        assert_eq!(cfg.rated_power_mw, 250_000);
        assert_eq!(cfg.max_power_mw, 300_000);
        assert_eq!(cfg.thermal_target_c, 84);
        assert_eq!(
            cfg.ina3221,
            Ina3221Config {
                port: 2,
                addr_7bit: 0x40,
                shunt_mohm: [5, 5, 5],
            }
        );

        // Wrong PCI ID or non-GP102 boot0 rejected.
        assert_eq!(
            Boost3VbiosConfig::from_rom(&rom, GP102_BOOT0, 0x1b00_10de),
            Err(Boost3Refusal::UnsupportedDevice)
        );
        assert_eq!(
            Boost3VbiosConfig::from_rom(&rom, 0x1340_00a1, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::UnsupportedDevice)
        );
        // Excessive or non-MHz-aligned factory OC rejected; absent pointer yields 0.
        let bad_oc = make_synthetic_gp102_rom(300_000, 250_000, 84, 5);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_oc, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::FactoryOcTable)
        );
        let unaligned_oc = make_synthetic_gp102_rom(152_500, 250_000, 84, 5);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&unaligned_oc, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::FactoryOcTable)
        );
        let mut no_oc = rom.clone();
        no_oc[0x200 + BIT_P_FACTORY_OC_PTR..0x200 + BIT_P_FACTORY_OC_PTR + 4].fill(0);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&no_oc, GP102_BOOT0, PCI_ID_GTX_1080_TI)
                .unwrap()
                .factory_delta_khz,
            0
        );
        // Excessive or fractional-above-ceiling thermal target rejected on all boards.
        let bad_th = make_synthetic_gp102_rom(152_000, 250_000, 92, 5);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_th, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::ThermalPolicyTable)
        );
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_th, GP102_BOOT0, PCI_ID_TESLA_P40),
            Err(Boost3Refusal::ThermalPolicyTable)
        );
        let mut frac_over_th = rom.clone();
        // 84.5 C in S11.5 = (84 << 5) | 0x10 = 0x0a90 > 84.0 C ceiling.
        frac_over_th[0x0706 + 2..0x0706 + 4].copy_from_slice(&0x0a90u16.to_le_bytes());
        assert_eq!(
            Boost3VbiosConfig::from_rom(&frac_over_th, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::ThermalPolicyTable)
        );
        assert_eq!(
            Boost3VbiosConfig::from_rom(&frac_over_th, GP102_BOOT0, PCI_ID_TESLA_P40),
            Err(Boost3Refusal::ThermalPolicyTable)
        );
        // Zero shunts, odd 8-bit I2C addr, fractional shunt, or bad VoltRail rel_vfe rejected.
        let bad_sh = make_synthetic_gp102_rom(152_000, 250_000, 84, 0);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_sh, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );
        let mut odd_addr = rom.clone();
        odd_addr[0x0986] = 0x81;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&odd_addr, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );
        let mut frac_shunt = rom.clone();
        frac_shunt[0x0408 + 5] = 0x80;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&frac_shunt, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );
        // Shunt unit bit clear (`entry[2] & 1 == 0`) decodes integer u16 mOhm (rejecting raw
        // UFXP8.8 `0x0500` = 1280 mOhm > 20 and accepting plain integer `[5, 10, 0]`).
        let mut int_shunt_bad = rom.clone();
        int_shunt_bad[0x040a] = 0; // unit bit clear, shunts still 0x0500 -> 1280 mOhm > 20
        assert_eq!(
            Boost3VbiosConfig::from_rom(&int_shunt_bad, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );
        let mut int_shunt_ok = rom.clone();
        int_shunt_ok[0x040a] = 0;
        int_shunt_ok[0x0408 + 5..0x0408 + 11].copy_from_slice(&[5, 0, 10, 0, 0, 0]);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&int_shunt_ok, GP102_BOOT0, PCI_ID_GTX_1080_TI)
                .unwrap()
                .ina3221
                .shunt_mohm,
            [5, 10, 0]
        );
        let mut bad_rail = rom.clone();
        bad_rail[0x0809] = 0xff;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_rail, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::VoltRailTable)
        );
        // ICCSENSE class low nibble `1` with upper flags set (`0x11`) is accepted per stock reader.
        let mut flagged_icc = rom.clone();
        flagged_icc[0x0408] = 0x11;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&flagged_icc, GP102_BOOT0, PCI_ID_GTX_1080_TI)
                .unwrap()
                .ina3221
                .shunt_mohm,
            [5, 5, 5]
        );
        // Missing BIT signature, unsupported Perf token version, and truncated Perf payload
        // all return `BitOrPerfToken`.
        let mut no_bit = rom.clone();
        no_bit[0x100..0x106].fill(0);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&no_bit, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::BitOrPerfToken)
        );
        let mut bad_perf_ver = rom.clone();
        bad_perf_ver[0x10d] = 1; // BIT 'P' v1 instead of v2
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_perf_ver, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::BitOrPerfToken)
        );
        let mut trunc_perf = rom.clone();
        trunc_perf.truncate(0x220); // Perf token at 0x200 declares 0x9c bytes past EOF
        assert_eq!(
            Boost3VbiosConfig::from_rom(&trunc_perf, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::BitOrPerfToken)
        );

        // VoltRail table HAL byte (header[4]): HAL 1 is accepted, unknown HAL 2 is rejected.
        let mut vr_hal1 = rom.clone();
        vr_hal1[0x0804] = 1;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&vr_hal1, GP102_BOOT0, PCI_ID_GTX_1080_TI)
                .unwrap()
                .rel_vfe_idx,
            0
        );
        let mut vr_hal2 = rom.clone();
        vr_hal2[0x0804] = 2;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&vr_hal2, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::VoltRailTable)
        );

        // Factory OC row-0 ownership via Clock Domains table:
        // (a) When GPC2CLK domain 0 has a zero OC range (0, 0) and MCLK has a nonzero range,
        //     row 0 belongs to MCLK (not GPC2CLK), so `factory_delta_khz` MUST return 0.
        let mut mclk_only_oc = make_synthetic_gp102_rom(100_000, 250_000, 84, 5);
        mclk_only_oc[0x0347 + 3..0x0347 + 7].fill(0); // GPC2CLK range = (0, 0)
        assert_eq!(
            Boost3VbiosConfig::from_rom(&mclk_only_oc, GP102_BOOT0, PCI_ID_GTX_1080_TI)
                .unwrap()
                .factory_delta_khz,
            0
        );
        // (b) Non-MASTER domain 0 also consumes no Factory OC row -> 0.
        let mut slave_dom0 = make_synthetic_gp102_rom(100_000, 250_000, 84, 5);
        slave_dom0[0x0347] = 2; // SLAVE instead of MASTER
        assert_eq!(
            Boost3VbiosConfig::from_rom(&slave_dom0, GP102_BOOT0, PCI_ID_GTX_1080_TI)
                .unwrap()
                .factory_delta_khz,
            0
        );
        // (c) Delta outside GPC2CLK's declared Clock Domains range fails closed.
        let mut narrow_dom0 = make_synthetic_gp102_rom(152_000, 250_000, 84, 5);
        narrow_dom0[0x0347 + 5..0x0347 + 7].copy_from_slice(&100i16.to_le_bytes()); // max +100 MHz
        assert_eq!(
            Boost3VbiosConfig::from_rom(&narrow_dom0, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::FactoryOcTable)
        );
        // (d) Inverted domain-0 range, unsupported Clock Domains HAL, or missing BIT 'C'
        //     when Factory OC has delta rows all fail closed with `FactoryOcTable`.
        let mut inv_dom0 = rom.clone();
        inv_dom0[0x0347 + 3..0x0347 + 5].copy_from_slice(&200i16.to_le_bytes());
        inv_dom0[0x0347 + 5..0x0347 + 7].copy_from_slice(&100i16.to_le_bytes());
        assert_eq!(
            Boost3VbiosConfig::from_rom(&inv_dom0, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::FactoryOcTable)
        );
        let mut bad_cd_hal = rom.clone();
        bad_cd_hal[0x0344] = 3; // GV100 HAL instead of Pascal 0..=2
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_cd_hal, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::FactoryOcTable)
        );
        let mut no_bit_c = rom.clone();
        no_bit_c[0x112] = b'X'; // rename BIT 'C' token while keeping BIT header checksum valid
        assert_eq!(
            Boost3VbiosConfig::from_rom(&no_bit_c, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::FactoryOcTable)
        );
        // Wholly unused zero Factory OC arrays return 0 even without a `BIT 'C'` token.
        let mut unused_oc_no_bit_c = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        unused_oc_no_bit_c[0x112] = b'X';
        unused_oc_no_bit_c[0x0886] = 0; // type=0, delta=0
        assert_eq!(
            Boost3VbiosConfig::from_rom(&unused_oc_no_bit_c, GP102_BOOT0, PCI_ID_GTX_1080_TI)
                .unwrap()
                .factory_delta_khz,
            0
        );

        // Table-driven refusal precedence when multiple tables are broken simultaneously:
        // UnsupportedDevice -> BitOrPerfToken -> FactoryOcTable -> VoltRailTable ->
        // PowerPolicyTable -> ThermalPolicyTable -> Ina3221Vbios.
        let mut multi_bad = rom.clone();
        multi_bad[0x0880] = 0x20; // bad FactoryOcTable
        multi_bad[0x0804] = 9; // bad VoltRailTable HAL
        multi_bad[0x0500] = 0x20; // bad PowerPolicyTable
        multi_bad[0x0700] = 0x20; // bad ThermalPolicyTable
        multi_bad[0x0400] = 0x10; // bad Ina3221Vbios
        let precedence: [(u32, Option<(usize, u8)>, Boost3Refusal); 7] = [
            (0x1b00_10de, None, Boost3Refusal::UnsupportedDevice),
            (
                PCI_ID_GTX_1080_TI,
                Some((0x10d, 1)),
                Boost3Refusal::BitOrPerfToken,
            ),
            (PCI_ID_GTX_1080_TI, None, Boost3Refusal::FactoryOcTable),
            (
                PCI_ID_GTX_1080_TI,
                Some((0x0880, 0x10)),
                Boost3Refusal::VoltRailTable,
            ),
            (
                PCI_ID_GTX_1080_TI,
                Some((0x0804, 0)),
                Boost3Refusal::PowerPolicyTable,
            ),
            (
                PCI_ID_GTX_1080_TI,
                Some((0x0500, 0x30)),
                Boost3Refusal::ThermalPolicyTable,
            ),
            (
                PCI_ID_GTX_1080_TI,
                Some((0x0700, 0x10)),
                Boost3Refusal::Ina3221Vbios,
            ),
        ];
        for (pci_id, patch, expected) in precedence {
            let mut probe = multi_bad.clone();
            if let Some((off, val)) = patch {
                probe[off] = val;
                if off != 0x10d {
                    multi_bad[off] = val;
                }
            }
            assert_eq!(
                Boost3VbiosConfig::from_rom(&probe, GP102_BOOT0, pci_id),
                Err(expected)
            );
        }
    }

    #[test]
    fn truncated_table_extents_and_corrupt_headers_fail_closed() {
        // Truncated VoltRail table: header declares 2x11B entries at end of ROM with only 1 present.
        let mut trunc_rail = make_synthetic_gp102_rom(152_000, 250_000, 84, 5);
        let rail_pos = trunc_rail.len() - 16; // 5B header + 11B entry0 (missing entry1)
        trunc_rail[0x200 + BIT_P_VOLT_RAIL_PTR..0x200 + BIT_P_VOLT_RAIL_PTR + 4]
            .copy_from_slice(&(rail_pos as u32).to_le_bytes());
        trunc_rail[rail_pos..rail_pos + 5].copy_from_slice(&[0x10, 5, 11, 2, 0]);
        trunc_rail[rail_pos + 5..rail_pos + 9].copy_from_slice(&800_000u32.to_le_bytes());
        trunc_rail[rail_pos + 9] = 0;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&trunc_rail, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::VoltRailTable)
        );

        // Truncated Factory OC table: header declares 2x5B entries with only 1 present.
        let mut trunc_oc = make_synthetic_gp102_rom(152_000, 250_000, 84, 5);
        let oc_pos = trunc_oc.len() - 11; // 6B header + 5B entry0 (missing entry1)
        trunc_oc[0x200 + BIT_P_FACTORY_OC_PTR..0x200 + BIT_P_FACTORY_OC_PTR + 4]
            .copy_from_slice(&(oc_pos as u32).to_le_bytes());
        trunc_oc[oc_pos..oc_pos + 6].copy_from_slice(&[0x10, 6, 5, 2, 5, 0]);
        trunc_oc[oc_pos + 6] = 1;
        trunc_oc[oc_pos + 7..oc_pos + 11].copy_from_slice(&152_000i32.to_le_bytes());
        assert_eq!(
            Boost3VbiosConfig::from_rom(&trunc_oc, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::FactoryOcTable)
        );

        // Truncated Thermal Policy header (declares 255B header at ROM tail with target_idx=0xff)
        // must fail closed even on Tesla P40 instead of triggering the absence fallback.
        let mut trunc_th = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        let th_pos = trunc_th.len() - 6;
        trunc_th[0x200 + BIT_P_THERM_POLICY_PTR..0x200 + BIT_P_THERM_POLICY_PTR + 4]
            .copy_from_slice(&(th_pos as u32).to_le_bytes());
        trunc_th[th_pos..th_pos + 6].copy_from_slice(&[0x10, 255, 28, 0, 0xff, 0xff]);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&trunc_th, GP102_BOOT0, PCI_ID_TESLA_P40),
            Err(Boost3Refusal::ThermalPolicyTable)
        );

        // Corrupt DCB signature and truncated declared DCB header must fail closed.
        let mut bad_dcb_sig = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        bad_dcb_sig[0x0906..0x090a].fill(0);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_dcb_sig, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );
        let mut trunc_dcb = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        let dcb_pos = trunc_dcb.len() - 0x16;
        trunc_dcb[0x36..0x38].copy_from_slice(&(dcb_pos as u16).to_le_bytes());
        trunc_dcb[dcb_pos] = 0x41;
        trunc_dcb[dcb_pos + 1] = 0x23; // declares 0x23B header but only 0x16B remain
        trunc_dcb[dcb_pos + 2] = 1;
        trunc_dcb[dcb_pos + 3] = 8;
        trunc_dcb[dcb_pos + 4..dcb_pos + 6].copy_from_slice(&0x0940u16.to_le_bytes());
        trunc_dcb[dcb_pos + 6..dcb_pos + 10].copy_from_slice(&DCB_SIGNATURE.to_le_bytes());
        trunc_dcb[dcb_pos + 0x12..dcb_pos + 0x14].copy_from_slice(&0x0980u16.to_le_bytes());
        assert_eq!(
            Boost3VbiosConfig::from_rom(&trunc_dcb, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );
        // DCB declaring an entry array extending past the ROM (count=0xff, esz=0xff) fails closed
        // even when its header, signature, and I2C/EXTDEV subtable pointers remain intact.
        let mut bad_dcb_extent = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        bad_dcb_extent[0x0902] = 0xff;
        bad_dcb_extent[0x0903] = 0xff;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_dcb_extent, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );
        // DCB 4.1 undersized entry stride (< 8 bytes) fails closed even if total size fits.
        let mut bad_dcb_stride = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        bad_dcb_stride[0x0903] = 4;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_dcb_stride, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );

        // Truncated EXTDEV table leaving referenced entry 0 intact but dropping declared trailing
        // entry 1 (ROM truncated to 0x0989 bytes) must fail closed.
        let mut trunc_ext = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        trunc_ext.truncate(0x0989);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&trunc_ext, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );

        // BIT 'P' token wholly omitting the optional factory OC pointer (len 0x98) yields 0,
        // whereas a partially truncated 2-byte pointer (len 0x9a) fails closed.
        let mut short_ok = make_synthetic_gp102_rom(152_000, 250_000, 84, 5);
        short_ok[0x10e..0x110].copy_from_slice(&0x98u16.to_le_bytes());
        assert_eq!(
            Boost3VbiosConfig::from_rom(&short_ok, GP102_BOOT0, PCI_ID_GTX_1080_TI)
                .unwrap()
                .factory_delta_khz,
            0
        );
        let mut partial_oc = make_synthetic_gp102_rom(152_000, 250_000, 84, 5);
        partial_oc[0x10e..0x110].copy_from_slice(&0x9au16.to_le_bytes());
        assert_eq!(
            Boost3VbiosConfig::from_rom(&partial_oc, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::FactoryOcTable)
        );
    }

    #[test]
    fn ina3221_secondary_bus_nonzero_extdev_and_bounds_failures() {
        // Secondary bus + nonzero EXTDEV index (entry 0 is non-INA3221, entry 1 is INA3221 @ 0x42).
        let mut rom = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        rom[0x0985..0x0989].copy_from_slice(&[0x20, 0x80, 0x00, 0x00]); // non-INA3221
        rom[0x0989..0x098d].copy_from_slice(&[0x4e, 0x84, 0x10, 0x00]); // INA3221 @ 0x42, secondary bus
                                                                        // ICCSENSE entry 0 -> disabled (mode 0), entry 1 -> extdev 1, shunts [5, 10, 0].
        rom[0x0400..0x0408].copy_from_slice(&[0x20, 8, 21, 2, 0, 0, 0, 0]);
        rom[0x0408] = 0;
        let e1 = 0x0408 + 21;
        rom[e1] = 1;
        rom[e1 + 1] = 1;
        rom[e1 + 2] = 1;
        rom[e1 + 6] = 5;
        rom[e1 + 8] = 10;
        rom[e1 + 10] = 0;

        let cfg = Boost3VbiosConfig::from_rom(&rom, GP102_BOOT0, PCI_ID_GTX_1080_TI).unwrap();
        assert_eq!(
            cfg.ina3221,
            Ina3221Config {
                port: 4,
                addr_7bit: 0x42,
                shunt_mohm: [5, 10, 0],
            }
        );

        // Real GP102 primary-only CCB 4.1 header (byte 4 = 0x02 primary 2, byte 5 = 0x0f
        // secondary absent): primary bus succeeds while secondary bus refuses.
        let mut pri_only = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        pri_only[0x0944] = 0x02;
        pri_only[0x0945] = 0x0f;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&pri_only, GP102_BOOT0, PCI_ID_GTX_1080_TI)
                .unwrap()
                .ina3221
                .port,
            2
        );

        // Absent (0x0f) secondary index in byte 5 rejected when sensor selects secondary bus.
        let mut bad_ccb = rom.clone();
        bad_ccb[0x0945] = 0x0f;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_ccb, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );

        // 5-byte CCB v4.1 header is rejected (v4.1 requires >= 6 bytes).
        let mut short_ccb = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        short_ccb[0x0941] = 5;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&short_ccb, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );

        // 4-byte EXTDEV v4.0 header (minimum per gp100_power_sensor / gv100_pmu_tables) parses cleanly.
        let mut ext4 = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        ext4[0x0980..0x0984].copy_from_slice(&[0x40, 4, 2, 4]);
        ext4[0x0984..0x0988].copy_from_slice(&[0x4e, 0x80, 0x00, 0x00]);
        ext4[0x0988..0x098c].copy_from_slice(&[0xff, 0x00, 0x00, 0x00]);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&ext4, GP102_BOOT0, PCI_ID_GTX_1080_TI)
                .unwrap()
                .ina3221
                .port,
            2
        );

        // Out-of-range drive port (>= PMGR_I2C_MAX_PORTS) rejected.
        let mut bad_port = rom.clone();
        bad_port[0x0946 + 3 * 4] = 0xef; // 0xef & 0x1f = 15 >= PMGR_I2C_MAX_PORTS (10)
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_port, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );

        // Truncated I2C row referenced by CCB index rejected.
        let mut trunc_i2c = rom.clone();
        let i2c_pos = trunc_i2c.len() - 10; // 6B header + 4B (entry 0 only, missing entries 1..3)
        trunc_i2c[0x0904..0x0906].copy_from_slice(&(i2c_pos as u16).to_le_bytes());
        trunc_i2c[i2c_pos..i2c_pos + 6].copy_from_slice(&[0x41, 6, 4, 4, 0x02, 0x03]);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&trunc_i2c, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );

        // Mixed-validity ICCSENSE: enabled entry 0 referencing out-of-range EXTDEV index fails
        // closed instead of silently falling through to valid entry 1.
        let mut mixed_icc = rom.clone();
        mixed_icc[0x0408] = 1; // enable entry 0
        mixed_icc[0x0409] = 9; // out-of-range EXTDEV id (>= ext_cnt == 2)
        assert_eq!(
            Boost3VbiosConfig::from_rom(&mixed_icc, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );

        // Order independence: valid INA3221 entry 0 followed by malformed enabled entry 1 must
        // still fail closed instead of early-returning entry 0.
        let mut trailing_bad_icc = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        trailing_bad_icc[0x0403] = 2; // 2 ICCSENSE entries
        let e1_bad = 0x0408 + 21;
        trailing_bad_icc[e1_bad] = 1; // enabled
        trailing_bad_icc[e1_bad + 1] = 9; // out-of-range EXTDEV id
        assert_eq!(
            Boost3VbiosConfig::from_rom(&trailing_bad_icc, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );

        // Dangling enabled ICCSENSE entry referencing an unused EXTDEV slot (type 0xff) MUST
        // fail closed in both record orders (before or after a valid INA3221 entry).
        for (slot0_ext, slot1_ext) in [(0u8, 1u8), (1u8, 0u8)] {
            let mut dangling = make_synthetic_gp102_rom(0, 250_000, 84, 5);
            dangling[0x0989] = u8::MAX; // EXTDEV entry 1 = unused sentinel 0xff
            dangling[0x0403] = 2; // 2 ICCSENSE entries
            let e0 = 0x0408usize;
            let e1 = 0x0408usize + 21;
            dangling[e0] = 1;
            dangling[e0 + 1] = slot0_ext;
            dangling[e0 + 6] = 5;
            dangling[e1] = 1;
            dangling[e1 + 1] = slot1_ext;
            dangling[e1 + 2] = 1;
            dangling[e1 + 6] = 5;
            assert_eq!(
                Boost3VbiosConfig::from_rom(&dangling, GP102_BOOT0, PCI_ID_GTX_1080_TI),
                Err(Boost3Refusal::Ina3221Vbios)
            );
        }

        // Conflicting/duplicate INA3221 entries (e.g. [5,5,5] vs [10,10,10]) fail closed in both orders.
        for (shunt0, shunt1) in [(5u8, 10u8), (10u8, 5u8)] {
            let mut dup_ina = make_synthetic_gp102_rom(0, 250_000, 84, shunt0);
            dup_ina[0x0403] = 2;
            let e1 = 0x0408 + 21;
            dup_ina[e1] = 1;
            dup_ina[e1 + 1] = 0; // same INA3221 EXTDEV 0
            dup_ina[e1 + 2] = 1; // UFXP8.8 unit bit so record 1 is independently valid
            dup_ina[e1 + 6] = shunt1;
            dup_ina[e1 + 8] = shunt1;
            dup_ina[e1 + 10] = shunt1;
            // Prove entry 0 alone and entry 1 alone are each independently valid before testing the pair.
            let mut only0 = dup_ina.clone();
            only0[e1] = 0;
            assert_eq!(
                Boost3VbiosConfig::from_rom(&only0, GP102_BOOT0, PCI_ID_GTX_1080_TI)
                    .unwrap()
                    .ina3221
                    .shunt_mohm,
                [u32::from(shunt0); 3]
            );
            let mut only1 = dup_ina.clone();
            only1[0x0408] = 0;
            assert_eq!(
                Boost3VbiosConfig::from_rom(&only1, GP102_BOOT0, PCI_ID_GTX_1080_TI)
                    .unwrap()
                    .ina3221
                    .shunt_mohm,
                [u32::from(shunt1); 3]
            );
            assert_eq!(
                Boost3VbiosConfig::from_rom(&dup_ina, GP102_BOOT0, PCI_ID_GTX_1080_TI),
                Err(Boost3Refusal::Ina3221Vbios)
            );
        }
    }

    #[test]
    fn tesla_p40_absent_thermal_target_falls_back_to_default_while_1080ti_refuses() {
        let mut rom = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        // Case 1: Thermal Policy table pointer is 0 (absent).
        rom[0x200 + BIT_P_THERM_POLICY_PTR..0x200 + BIT_P_THERM_POLICY_PTR + 4].fill(0);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&rom, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::ThermalPolicyTable)
        );
        let p40 = Boost3VbiosConfig::from_rom(&rom, GP102_BOOT0, PCI_ID_TESLA_P40).unwrap();
        assert_eq!(p40.thermal_target_c, DEFAULT_THERMAL_TARGET_C);

        // Case 2: Thermal Policy header present with target_idx = 0xff ("N/A").
        let mut rom_na = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        rom_na[0x0704] = 0xff;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&rom_na, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::ThermalPolicyTable)
        );
        let p40_na = Boost3VbiosConfig::from_rom(&rom_na, GP102_BOOT0, PCI_ID_TESLA_P40).unwrap();
        assert_eq!(p40_na.thermal_target_c, DEFAULT_THERMAL_TARGET_C);

        // Case 3: Structurally valid zero-entry-count Thermal Policy table with non-sentinel
        // target_idx falls back on Tesla P40 and refuses on GTX 1080 Ti.
        let mut rom_zero_cnt = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        rom_zero_cnt[0x0703] = 0; // cnt = 0, target_idx stays 0
        assert_eq!(
            Boost3VbiosConfig::from_rom(&rom_zero_cnt, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::ThermalPolicyTable)
        );
        let p40_zero =
            Boost3VbiosConfig::from_rom(&rom_zero_cnt, GP102_BOOT0, PCI_ID_TESLA_P40).unwrap();
        assert_eq!(p40_zero.thermal_target_c, DEFAULT_THERMAL_TARGET_C);

        // Case 4: Nonempty Thermal Policy table with out-of-range target_idx refuses on both.
        let mut rom_oob_idx = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        rom_oob_idx[0x0704] = 2; // target_idx 2 >= cnt 1
        assert_eq!(
            Boost3VbiosConfig::from_rom(&rom_oob_idx, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::ThermalPolicyTable)
        );
        assert_eq!(
            Boost3VbiosConfig::from_rom(&rom_oob_idx, GP102_BOOT0, PCI_ID_TESLA_P40),
            Err(Boost3Refusal::ThermalPolicyTable)
        );

        // Case 5: Shortened BIT 'P' tokens (< 0x6c, including 0x50 and 0x52) cannot satisfy the
        // mandatory VoltRailTable pointer at +0x68 and fail closed with VoltRailTable through
        // `from_rom` (both GTX 1080 Ti and Tesla P40).
        for short_len in [0x50u16, 0x52u16] {
            let mut rom_short_p = make_synthetic_gp102_rom(0, 250_000, 84, 5);
            rom_short_p[0x010e..0x0110].copy_from_slice(&short_len.to_le_bytes());
            assert_eq!(
                Boost3VbiosConfig::from_rom(&rom_short_p, GP102_BOOT0, PCI_ID_GTX_1080_TI),
                Err(Boost3Refusal::VoltRailTable)
            );
            assert_eq!(
                Boost3VbiosConfig::from_rom(&rom_short_p, GP102_BOOT0, PCI_ID_TESLA_P40),
                Err(Boost3Refusal::VoltRailTable)
            );
        }
        // Complete 24-byte Thermal Policy v1.0 entries (stock `_nv013046rm` minimum) parse cleanly.
        let mut rom_th24 = make_synthetic_gp102_rom(0, 250_000, 82, 5);
        rom_th24[0x0702] = 24;
        let cfg_th24 =
            Boost3VbiosConfig::from_rom(&rom_th24, GP102_BOOT0, PCI_ID_GTX_1080_TI).unwrap();
        assert_eq!(cfg_th24.thermal_target_c, 82);

        // Case 6: Corrupt Thermal Policy header fails closed even on Tesla P40.
        let mut rom_corrupt = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        rom_corrupt[0x0700] = 0x20;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&rom_corrupt, GP102_BOOT0, PCI_ID_TESLA_P40),
            Err(Boost3Refusal::ThermalPolicyTable)
        );

        // Case 7: Thermal lower boundary (exact MIN_THERMAL_TARGET_C = 65.0 C accepted;
        // 1 S11.5 unit below = 64.96875 C and negative S11.5 values rejected on BOTH 1080 Ti and
        // Tesla P40 without triggering the P40 absence fallback).
        let rom_min_th = make_synthetic_gp102_rom(0, 250_000, 65, 5);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&rom_min_th, GP102_BOOT0, PCI_ID_GTX_1080_TI)
                .unwrap()
                .thermal_target_c,
            65
        );
        for raw_s11_5 in [(65i16 << 5) - 1, -1i16, -(5i16 << 5)] {
            let mut bad_low_th = make_synthetic_gp102_rom(0, 250_000, 84, 5);
            bad_low_th[0x0706 + 2..0x0706 + 4].copy_from_slice(&raw_s11_5.to_le_bytes());
            assert_eq!(
                Boost3VbiosConfig::from_rom(&bad_low_th, GP102_BOOT0, PCI_ID_GTX_1080_TI),
                Err(Boost3Refusal::ThermalPolicyTable)
            );
            assert_eq!(
                Boost3VbiosConfig::from_rom(&bad_low_th, GP102_BOOT0, PCI_ID_TESLA_P40),
                Err(Boost3Refusal::ThermalPolicyTable)
            );
        }

        // Case 8: Tesla P40 with complete Thermal Policy header, `target_idx == 0xff`, and a
        // declared nonempty entry array extending past ROM EOF must fail closed rather than
        // returning the 84 C fallback.
        let mut trunc_p40_th = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        let th_eof = trunc_p40_th.len() - 10; // fits 6B header + 4B (< 28B declared entry)
        trunc_p40_th[0x200 + BIT_P_THERM_POLICY_PTR..0x200 + BIT_P_THERM_POLICY_PTR + 4]
            .copy_from_slice(&(th_eof as u32).to_le_bytes());
        trunc_p40_th[th_eof..th_eof + 6].copy_from_slice(&[0x10, 6, 28, 1, 0xff, 0xff]);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&trunc_p40_th, GP102_BOOT0, PCI_ID_TESLA_P40),
            Err(Boost3Refusal::ThermalPolicyTable)
        );
    }

    #[test]
    fn power_policy_clamps_rated_to_max_rated_and_rejects_invalid_envelope() {
        let rom = make_synthetic_gp102_rom(0, 270_000, 84, 5);
        let cfg = Boost3VbiosConfig::from_rom(&rom, GP102_BOOT0, PCI_ID_GTX_1080_TI).unwrap();
        assert_eq!(cfg.min_power_mw, 125_000);
        assert_eq!(cfg.rated_power_mw, 250_000);
        assert_eq!(cfg.max_power_mw, 300_000);

        let bad = make_synthetic_gp102_rom(0, 350_000, 84, 5);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::PowerPolicyTable)
        );

        // When two matching TOTAL_GPU ch-0 rows exist, header `tgpPolicyIdx` (+0x0a) selects
        // which row supplies the power limits (here row 1 = 220 W, not first-match row 0 = 250 W).
        let mut two_tgp = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        two_tgp[0x0503] = 2; // 2 power policy entries
        two_tgp[0x050a] = 1; // tgpPolicyIdx = 1
        let pp1 = 0x0500 + 38 + 46;
        two_tgp[pp1] = POWER_POLICY_TYPE_TOTAL_GPU;
        two_tgp[pp1 + 1] = 0;
        two_tgp[pp1 + 2..pp1 + 6].copy_from_slice(&125_000u32.to_le_bytes());
        two_tgp[pp1 + 6..pp1 + 10].copy_from_slice(&220_000u32.to_le_bytes());
        two_tgp[pp1 + 10..pp1 + 14].copy_from_slice(&280_000u32.to_le_bytes());
        let cfg_idx1 =
            Boost3VbiosConfig::from_rom(&two_tgp, GP102_BOOT0, PCI_ID_GTX_1080_TI).unwrap();
        assert_eq!(cfg_idx1.rated_power_mw, 220_000);
        assert_eq!(cfg_idx1.max_power_mw, 280_000);

        // Unset (0xff), out-of-range, non-TOTAL_GPU, or nonzero-channel `tgpPolicyIdx` fails closed.
        for bad_idx in [0xffu8, 2] {
            let mut bad_tgp_idx = two_tgp.clone();
            bad_tgp_idx[0x050a] = bad_idx;
            assert_eq!(
                Boost3VbiosConfig::from_rom(&bad_tgp_idx, GP102_BOOT0, PCI_ID_GTX_1080_TI),
                Err(Boost3Refusal::PowerPolicyTable)
            );
        }
        let mut wrong_type = two_tgp.clone();
        wrong_type[pp1] = 0x04;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&wrong_type, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::PowerPolicyTable)
        );
        let mut wrong_ch = two_tgp.clone();
        wrong_ch[pp1 + 1] = 1;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&wrong_ch, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::PowerPolicyTable)
        );

        // Truncated declared Power Policy array: `tgpPolicyIdx = 0` selects a complete first row,
        // while a declared trailing row (`cnt = 2`) extends past EOF -> fails closed.
        let mut trunc_pp = make_synthetic_gp102_rom(0, 250_000, 84, 5);
        let pp_eof = trunc_pp.len() - (38 + 46 + 10); // fits header + row 0 + partial row 1
        trunc_pp[0x200 + BIT_P_POWER_POLICY_PTR..0x200 + BIT_P_POWER_POLICY_PTR + 4]
            .copy_from_slice(&(pp_eof as u32).to_le_bytes());
        trunc_pp[pp_eof..pp_eof + 4].copy_from_slice(&[0x30, 38, 46, 2]);
        trunc_pp[pp_eof + 0x0a] = 0;
        let row0 = pp_eof + 38;
        trunc_pp[row0] = POWER_POLICY_TYPE_TOTAL_GPU;
        trunc_pp[row0 + 1] = 0;
        trunc_pp[row0 + 2..row0 + 6].copy_from_slice(&125_000u32.to_le_bytes());
        trunc_pp[row0 + 6..row0 + 10].copy_from_slice(&250_000u32.to_le_bytes());
        trunc_pp[row0 + 10..row0 + 14].copy_from_slice(&300_000u32.to_le_bytes());
        assert_eq!(
            Boost3VbiosConfig::from_rom(&trunc_pp, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::PowerPolicyTable)
        );
    }

    #[test]
    fn non_default_values_and_factory_oc_dual_array_validation() {
        // Non-default thermal target (82 C != DEFAULT_THERMAL_TARGET_C 84 C) and non-zero
        // VoltRail rel_vfe_idx (3 != 0) confirm neither field is hardcoded.
        let mut rom = make_synthetic_gp102_rom(152_000, 250_000, 82, 5);
        rom[0x0809] = 3;
        let cfg = Boost3VbiosConfig::from_rom(&rom, GP102_BOOT0, PCI_ID_GTX_1080_TI).unwrap();
        assert_eq!(cfg.thermal_target_c, 82);
        assert_eq!(cfg.rel_vfe_idx, 3);

        // Complete empty Factory OC delta array `[0x10, 6, 5, 0, 5, 0]` returns 0 instead of failing.
        let mut empty_oc = rom.clone();
        empty_oc[0x0880..0x0886].copy_from_slice(&[0x10, 6, 5, 0, 5, 0]);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&empty_oc, GP102_BOOT0, PCI_ID_GTX_1080_TI)
                .unwrap()
                .factory_delta_khz,
            0
        );

        // Truncated secondary Factory OC target array (header bytes 4..6) must fail closed even
        // when the primary delta array is empty or complete.
        let mut trunc_sec = rom.clone();
        let oc_pos = trunc_sec.len() - 11; // 6B header + 5B delta0, missing 2x5B targets
        trunc_sec[0x200 + BIT_P_FACTORY_OC_PTR..0x200 + BIT_P_FACTORY_OC_PTR + 4]
            .copy_from_slice(&(oc_pos as u32).to_le_bytes());
        trunc_sec[oc_pos..oc_pos + 6].copy_from_slice(&[0x10, 6, 5, 1, 5, 2]);
        trunc_sec[oc_pos + 6] = 1;
        trunc_sec[oc_pos + 7..oc_pos + 11].copy_from_slice(&152_000i32.to_le_bytes());
        assert_eq!(
            Boost3VbiosConfig::from_rom(&trunc_sec, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::FactoryOcTable)
        );
        // Undersized secondary target stride (< 5 when target_cnt > 0) fails closed.
        let mut bad_sec_stride = rom.clone();
        bad_sec_stride[0x0880..0x0886].copy_from_slice(&[0x10, 6, 5, 0, 4, 1]);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&bad_sec_stride, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::FactoryOcTable)
        );
    }

    #[test]
    fn vbios_image_and_nvml_ctrl_cross_check_gp102_multi_entry_layout() {
        use super::super::vbios_image::{Shape, TableRule, VbiosImage};

        // Synthetic cross-check fixture reproducing the multi-entry GP102 (10de:1b06) table
        // geometry (ICCSENSE v2.0 7x21B, Power Policy v3.0 20x46B with TOTAL_GPU at entry[2],
        // Thermal Policy v1.0 4x28B with target_idx=2, VoltRail v1.0 1x11B, Factory OC v1.0
        // 2x5B deltas + 2x5B targets, DCB 4.1 hsz=0x23, CCB 4.1 15x4B pri=2/sec=0x0f, EXTDEV 4.0
        // 15x4B), cross-checked against `vbios_image::VbiosImage` and stock
        // `rmapi::nvml_ctrl::read_prom_vbios_ina3221`.
        let mut rom = std::vec![0u8; 0x3000];
        rom[0..2].copy_from_slice(&[0x55, 0xaa]);
        rom[0x18..0x1a].copy_from_slice(&0x0040u16.to_le_bytes());
        rom[0x36..0x38].copy_from_slice(&0x0a00u16.to_le_bytes());
        // Minimal PCIR header at 0x40 (image length = 0x3000 / 512 = 24 blocks, last_image = 0x80).
        rom[0x40..0x44].copy_from_slice(b"PCIR");
        rom[0x44..0x46].copy_from_slice(&0x10deu16.to_le_bytes());
        rom[0x46..0x48].copy_from_slice(&0x1b06u16.to_le_bytes());
        rom[0x4a..0x4c].copy_from_slice(&0x001cu16.to_le_bytes());
        rom[0x50..0x52].copy_from_slice(&24u16.to_le_bytes());
        rom[0x55] = 0x80;
        write_bit_perf_header(&mut rom, 0x01e0, 0x02ee, 0x9c);
        append_bit_clock_domains(
            &mut rom,
            0x01e0,
            0x03a0,
            0x0d00,
            (-400, 2400),
            (-1000, 1000),
        );

        let perf_off = 0x02eeusize;
        rom[perf_off + 0x28..perf_off + 0x2c].copy_from_slice(&0x1000u32.to_le_bytes());
        rom[perf_off + 0x2c..perf_off + 0x30].copy_from_slice(&0x1200u32.to_le_bytes());
        rom[perf_off + 0x50..perf_off + 0x54].copy_from_slice(&0x1800u32.to_le_bytes());
        rom[perf_off + 0x68..perf_off + 0x6c].copy_from_slice(&0x1900u32.to_le_bytes());
        rom[perf_off + 0x98..perf_off + 0x9c].copy_from_slice(&0x1a00u32.to_le_bytes());

        // DCB 4.1 @ 0x0a00 (hsz=0x23, 1x8B entry), CCB 4.1 @ 0x0b00 (hsz=6, 15x4B, defs=0x02),
        // EXTDEV 4.0 @ 0x0c00 (hsz=5, 15x4B, ext[0]=INA3221 @ 0x80 bus 0).
        rom[0x0a00..0x0a04].copy_from_slice(&[0x41, 0x23, 1, 8]);
        rom[0x0a04..0x0a06].copy_from_slice(&0x0b00u16.to_le_bytes());
        rom[0x0a06..0x0a0a].copy_from_slice(&DCB_SIGNATURE.to_le_bytes());
        rom[0x0a12..0x0a14].copy_from_slice(&0x0c00u16.to_le_bytes());
        rom[0x0b00..0x0b06].copy_from_slice(&[0x41, 6, 15, 4, 0x02, 0x0f]);
        for idx in 0..15usize {
            let o = 0x0b06 + idx * 4;
            let word = if idx == 2 {
                0x3000_03e2u32
            } else {
                0x1000_03ffu32
            };
            rom[o..o + 4].copy_from_slice(&word.to_le_bytes());
        }
        rom[0x0c00..0x0c05].copy_from_slice(&[0x40, 5, 15, 4, 0]);
        rom[0x0c05..0x0c09].copy_from_slice(&[EXTDEV_TYPE_INA3221, 0x80, 0x00, 0x00]);
        for idx in 1..15usize {
            rom[0x0c05 + idx * 4] = 0xff;
        }

        // ICCSENSE v2.0 @ 0x1000: 7x21B entries; entry[0]=I2C extdev 0 shunts [5,5,5];
        // entry[5..7]=type 2 (non-I2C).
        rom[0x1000..0x1008].copy_from_slice(&[0x20, 8, 21, 7, 0, 0, 0, 0]);
        rom[0x1008..0x1008 + 11].copy_from_slice(&[1, 0, 1, 0, 0, 0, 5, 0, 5, 0, 5]);
        rom[0x1008 + 5 * 21] = 2;
        rom[0x1008 + 6 * 21] = 2;

        // Power Policy v3.0 @ 0x1200: hsz=38, esz=46, cnt=20, tgpPolicyIdx=2 -> entry[2].
        rom[0x1200..0x1204].copy_from_slice(&[0x30, 38, 46, 20]);
        rom[0x120a] = 2;
        let pp2 = 0x1200 + 38 + 2 * 46;
        rom[pp2] = POWER_POLICY_TYPE_TOTAL_GPU;
        rom[pp2 + 1] = 0;
        rom[pp2 + 2..pp2 + 6].copy_from_slice(&125_000u32.to_le_bytes());
        rom[pp2 + 6..pp2 + 10].copy_from_slice(&250_000u32.to_le_bytes());
        rom[pp2 + 10..pp2 + 14].copy_from_slice(&300_000u32.to_le_bytes());

        // Thermal Policy v1.0 @ 0x1800: hsz=6, esz=28, cnt=4, target_idx=2 -> 83 C.
        rom[0x1800..0x1806].copy_from_slice(&[0x10, 6, 28, 4, 2, 0xff]);
        let tp2 = 0x1806 + 2 * 28;
        rom[tp2] = 1;
        rom[tp2 + 2..tp2 + 4].copy_from_slice(&(83u16 << 5).to_le_bytes());

        // VoltRail v1.0 @ 0x1900: hsz=5, esz=11, cnt=1, entry0[4]=2.
        rom[0x1900..0x1905].copy_from_slice(&[0x10, 5, 11, 1, 0]);
        rom[0x1905..0x1905 + 11].copy_from_slice(&[0, 53, 12, 0, 2, 1, 3, 0, 2, 4, 0xff]);

        // Factory OC v1.0 @ 0x1a00: 2x5B deltas + 2x5B targets; delta0 = +152_000 kHz.
        rom[0x1a00..0x1a06].copy_from_slice(&[0x10, 6, 5, 2, 5, 2]);
        rom[0x1a06] = 1;
        rom[0x1a07..0x1a0b].copy_from_slice(&152_000i32.to_le_bytes());

        // Independently decode the ROM through `vbios_image::VbiosImage` (stock table engine).
        let read_word = |off: u32| -> Option<u32> {
            let i = off as usize;
            Some(u32::from_le_bytes(rom.get(i..i + 4)?.try_into().ok()?))
        };
        let mut img = VbiosImage::open(read_word, false).expect("VbiosImage::open");
        let th_rule = TableRule {
            sizes: |v| (v == 0x10).then_some((6, 24)),
            max_count: 16,
        };
        let th_tbl = img
            .perf_table(0x50, &th_rule)
            .expect("perf_table(0x50)")
            .expect("thermal policy present");
        let th_idx = img.u8(th_tbl.at + 4).unwrap();
        let th_row = th_tbl.entry(th_idx).unwrap();
        let oracle_temp_c = u32::try_from((img.u16(th_row + 2).unwrap() as i16) >> 5).unwrap();

        let vr_rule = TableRule {
            sizes: |v| (v == 0x10).then_some((5, 11)),
            max_count: 4,
        };
        let vr_tbl = img
            .perf_table(0x68, &vr_rule)
            .expect("perf_table(0x68)")
            .expect("volt rail present");
        let oracle_rel_vfe = img.u8(vr_tbl.entry(0).unwrap() + 4).unwrap();

        let perf_tok = img.token(rom_bit::BitTokenId::Perf, 2..=2, 0x9c).unwrap();
        let foc_at = img.pointer(&perf_tok, 0x98).unwrap();
        let foc_deltas = img
            .header(foc_at, Shape::Plain, |v| (v == 0x10).then_some((6, 0)))
            .unwrap();
        let foc_targets = img.second_rows(foc_deltas).unwrap().whole().unwrap();
        assert_eq!((foc_deltas.count, foc_targets.count), (2, 2));
        let oracle_delta_khz = img.u32(foc_deltas.entry(0).unwrap() + 1).unwrap() as i32;

        let pp_rule = TableRule {
            sizes: |v| (v == 0x30).then_some((38, 46)),
            max_count: 32,
        };
        let pp_tbl = img
            .perf_table(0x2c, &pp_rule)
            .expect("perf_table(0x2c)")
            .expect("power policy present");
        let pp_row = pp_tbl.entry(2).unwrap();
        let oracle_power = (
            img.u32(pp_row + 2).unwrap(),
            img.u32(pp_row + 6).unwrap(),
            img.u32(pp_row + 10).unwrap(),
        );

        let icc_rule = TableRule {
            sizes: |v| (v == 0x20).then_some((8, 13)),
            max_count: 16,
        };
        let icc_tbl = img
            .perf_table(0x28, &icc_rule)
            .expect("perf_table(0x28)")
            .expect("iccsense present");
        let icc_row = icc_tbl.entry(0).unwrap();
        let oracle_shunts = [
            u32::from(img.u8(icc_row + 6).unwrap()),
            u32::from(img.u8(icc_row + 8).unwrap()),
            u32::from(img.u8(icc_row + 10).unwrap()),
        ];

        let cfg = Boost3VbiosConfig::from_rom(&rom, GP102_BOOT0, PCI_ID_GTX_1080_TI).unwrap();
        assert_eq!(cfg.thermal_target_c, oracle_temp_c);
        assert_eq!(cfg.rel_vfe_idx, oracle_rel_vfe);
        assert_eq!(cfg.factory_delta_khz, oracle_delta_khz);
        assert_eq!(
            (cfg.min_power_mw, cfg.rated_power_mw, cfg.max_power_mw),
            oracle_power
        );
        let stock_ina = crate::rmapi::nvml_ctrl::read_prom_vbios_ina3221(|reg| {
            reg.checked_sub(0x0030_0000)
                .and_then(|off| rom.get(off as usize..off as usize + 4))
                .and_then(|s| s.try_into().ok())
                .map_or(0, u32::from_le_bytes)
        })
        .expect("stock read_prom_vbios_ina3221");
        assert_eq!(cfg.ina3221.shunt_mohm, oracle_shunts);
        assert_eq!(cfg.ina3221.port, u32::from(stock_ina.port));
        assert_eq!(cfg.ina3221.addr_7bit, stock_ina.addr_7bit);
        assert_eq!(
            cfg.ina3221.shunt_mohm,
            stock_ina.shunts_fxp8_8.map(|fxp| u32::from(fxp >> 8))
        );

        // VoltRail entry count exceeding MAX_VOLT_RAIL_ENTRIES (5 > 4) fails closed even when
        // all 5 complete 11-byte entries fit inside the ROM.
        let mut too_many_rails = rom.clone();
        too_many_rails[0x1903] = 5;
        assert_eq!(
            Boost3VbiosConfig::from_rom(&too_many_rails, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::VoltRailTable)
        );

        // Thermal Policy entry count exceeding MAX_THERMAL_POLICY_ENTRIES (17 > 16) fails closed
        // on both GTX 1080 Ti and Tesla P40 (including when target_idx == 0xff), even when all
        // 17 complete entries fit inside the ROM.
        for target_idx in [0u8, 0xffu8] {
            let mut too_many_th = rom.clone();
            let th_pos = 0x2000usize; // 6 + 17 * 28 = 482 bytes, well inside 0x3000 ROM
            too_many_th[perf_off + 0x50..perf_off + 0x54]
                .copy_from_slice(&(th_pos as u32).to_le_bytes());
            too_many_th[th_pos..th_pos + 6].copy_from_slice(&[0x10, 6, 28, 17, target_idx, 0xff]);
            too_many_th[th_pos + 6] = 1;
            too_many_th[th_pos + 8..th_pos + 10].copy_from_slice(&(82u16 << 5).to_le_bytes());
            assert_eq!(
                Boost3VbiosConfig::from_rom(&too_many_th, GP102_BOOT0, PCI_ID_GTX_1080_TI),
                Err(Boost3Refusal::ThermalPolicyTable)
            );
            assert_eq!(
                Boost3VbiosConfig::from_rom(&too_many_th, GP102_BOOT0, PCI_ID_TESLA_P40),
                Err(Boost3Refusal::ThermalPolicyTable)
            );
        }

        // Display-less Tesla P40 image (root DCB 4.1 output count == 0, thermal policy omitted)
        // MUST be admitted cleanly with the 84 C thermal fallback and intact INA3221 config.
        let mut p40_headless = rom.clone();
        p40_headless[0x0a02] = 0; // DCB output count = 0
        p40_headless[perf_off + 0x50..perf_off + 0x54].fill(0); // Thermal Policy omitted
        let p40_cfg =
            Boost3VbiosConfig::from_rom(&p40_headless, GP102_BOOT0, PCI_ID_TESLA_P40).unwrap();
        assert_eq!(p40_cfg.thermal_target_c, DEFAULT_THERMAL_TARGET_C);
        assert_eq!(
            p40_cfg.ina3221,
            Ina3221Config {
                port: 2,
                addr_7bit: 0x40,
                shunt_mohm: [5, 5, 5],
            }
        );

        // Power Policy entry count exceeding MAX_POWER_POLICY_ENTRIES (33 > 32) fails closed
        // even when all 33 complete 46-byte entries fit inside the ROM with a valid TOTAL_GPU row.
        let mut too_many_pp = rom.clone();
        let pp_pos = 0x2000usize; // 38 + 33 * 46 = 1556 bytes (fits inside 0x3000 ROM)
        too_many_pp[perf_off + 0x2c..perf_off + 0x30]
            .copy_from_slice(&(pp_pos as u32).to_le_bytes());
        too_many_pp[pp_pos..pp_pos + 4].copy_from_slice(&[0x30, 38, 46, 33]);
        let pp_row0 = pp_pos + 38;
        too_many_pp[pp_row0] = POWER_POLICY_TYPE_TOTAL_GPU;
        too_many_pp[pp_row0 + 1] = 0;
        too_many_pp[pp_row0 + 2..pp_row0 + 6].copy_from_slice(&125_000u32.to_le_bytes());
        too_many_pp[pp_row0 + 6..pp_row0 + 10].copy_from_slice(&250_000u32.to_le_bytes());
        too_many_pp[pp_row0 + 10..pp_row0 + 14].copy_from_slice(&300_000u32.to_le_bytes());
        assert_eq!(
            Boost3VbiosConfig::from_rom(&too_many_pp, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::PowerPolicyTable)
        );

        // ICCSENSE entry count exceeding MAX_ICCSENSE_ENTRIES (17 > 16) fails closed even when
        // all 17 complete 21-byte entries fit inside the ROM with one valid INA3221 row.
        let mut too_many_icc = rom.clone();
        let icc_pos = 0x2800usize; // 8 + 17 * 21 = 365 bytes (fits inside 0x3000 ROM)
        too_many_icc[perf_off + 0x28..perf_off + 0x2c]
            .copy_from_slice(&(icc_pos as u32).to_le_bytes());
        too_many_icc[icc_pos..icc_pos + 8].copy_from_slice(&[0x20, 8, 21, 17, 0, 0, 0, 0]);
        too_many_icc[icc_pos + 8..icc_pos + 8 + 11]
            .copy_from_slice(&[1, 0, 1, 0, 0, 0, 5, 0, 5, 0, 5]);
        assert_eq!(
            Boost3VbiosConfig::from_rom(&too_many_icc, GP102_BOOT0, PCI_ID_GTX_1080_TI),
            Err(Boost3Refusal::Ina3221Vbios)
        );
    }

    #[test]
    #[ignore = "requires local captured GP102 ROM via NVDRIVER_TEST_GP102_ROM"]
    fn real_gp102_rom_fixture_parses_when_present() {
        let path = std::env::var_os("NVDRIVER_TEST_GP102_ROM")
            .expect("NVDRIVER_TEST_GP102_ROM must be set when running this ignored test");
        let raw = std::fs::read(&path).expect("read NVDRIVER_TEST_GP102_ROM");
        // Distinguish raw multi-image PROM dumps (`NVDRIVER_TEST_GP102_RAW_PROM=1`, requiring
        // `assemble_prom_image` to succeed) from already-assembled runtime VBIOS images.
        let mut buf = std::vec![0u8; raw.len()];
        let assembled = if std::env::var_os("NVDRIVER_TEST_GP102_RAW_PROM").is_some() {
            let len = gp107_voltage::assemble_prom_image(&raw, &mut buf)
                .expect("assemble raw multi-image GP102 PROM dump");
            &buf[..len]
        } else {
            &raw[..]
        };
        let expect = std::env::var("NVDRIVER_TEST_GP102_EXPECT").ok();
        let pci_id = match expect.as_deref() {
            None | Some("1080ti-msi") => PCI_ID_GTX_1080_TI,
            Some("p40") => PCI_ID_TESLA_P40,
            Some(other) => panic!("unrecognized NVDRIVER_TEST_GP102_EXPECT value: {other}"),
        };
        let cfg = Boost3VbiosConfig::from_rom(assembled, GP102_BOOT0, pci_id)
            .expect("parse real GP102 ROM");
        assert!(cfg.min_power_mw <= cfg.rated_power_mw);
        assert!(cfg.rated_power_mw <= cfg.max_power_mw);
        assert!(cfg.thermal_target_c <= DEFAULT_THERMAL_TARGET_C);
        assert!((0x40..=0x43).contains(&cfg.ina3221.addr_7bit));
        assert!(cfg.ina3221.shunt_mohm.iter().any(|&s| s != 0));
        match expect.as_deref() {
            Some("1080ti-msi") => assert_eq!(
                cfg,
                Boost3VbiosConfig {
                    factory_delta_khz: 152_000,
                    rel_vfe_idx: 0,
                    min_power_mw: 125_000,
                    rated_power_mw: 250_000,
                    max_power_mw: 300_000,
                    thermal_target_c: 84,
                    ina3221: Ina3221Config {
                        port: 2,
                        addr_7bit: 0x40,
                        shunt_mohm: [5, 5, 5],
                    },
                }
            ),
            Some("p40") => {
                let perf = gp107_voltage::locate_token_v2(assembled, rom_bit::BitTokenId::Perf)
                    .expect("BIT 'P' token");
                assert_eq!(parse_thermal_target_c(assembled, perf), Ok(None));
                assert_eq!(cfg.thermal_target_c, DEFAULT_THERMAL_TARGET_C);
            }
            None => {}
            Some(other) => panic!("unrecognized NVDRIVER_TEST_GP102_EXPECT value: {other}"),
        }
    }
}
