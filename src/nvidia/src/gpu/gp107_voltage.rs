//! Pascal voltage groups derived from the board VBIOS.
//!
//! The GP107 PMU uses the class 0x13 E32 device group at 0x1e4b50.
//! _nv000275rm reads the BIT P v2 device table and _nv051645rm calculates
//! each PWM period from the selected clock source. The PMU-facing record
//! has a different layout from the host object and the GV100 serializer.

use super::rom_validate;
use super::{pmu_pmgr::write_boardobjgrp_e32_header, rom_bit};
use crate::le;
use nv_rs_abi::NvStatus;

const CLASS_DEVICE: u8 = 0x13;
const CLASS_RAIL: u8 = 0x12;
const CLASS_POLICY: u8 = 0x14;
const RAIL_POINTER: usize = 0x68;
const DEVICE_POINTER: usize = 0x6c;
const POLICY_POINTER: usize = 0x70;
const DEVICES_OFFSET: usize = 0x10;
const DEVICE_BYTES: usize = 0x40;
pub const DEVICE_GROUP_BYTES: usize = DEVICES_OFFSET + 32 * DEVICE_BYTES;
pub const RAIL_GROUP_BYTES: usize = 0x20 + 32 * 0x50;
pub const POLICY_GROUP_BYTES: usize = 0x10 + 32 * 0x20;
pub const GROUP_BYTES: usize = DEVICE_GROUP_BYTES + RAIL_GROUP_BYTES + POLICY_GROUP_BYTES;

/// GP107 source 4 names PTHERM VID PWM channel zero.
pub const VID_PERIOD_REGISTER: u32 = 0x20340;
pub const VID_DUTY_REGISTER: u32 = 0x20344;
pub const VID_TRIGGER: u32 = 1 << 31;
const VID_COUNT: u32 = 0xfff;

pub struct ThermalVid {
    settle_us: u16,
    period: u32,
    min_uv: u32,
    max_uv: u32,
    base_uv: u32,
    scale_uv: u32,
}

impl ThermalVid {
    pub fn from_groups(groups: &[u8]) -> Result<Self, NvStatus> {
        if groups.len() != GROUP_BYTES
            || !le::idx::eq(&groups[..3], &[1, 0xff, CLASS_DEVICE])
            || !le::idx::eq(
                &groups[DEVICE_GROUP_BYTES..DEVICE_GROUP_BYTES + 3],
                &[1, 0xff, CLASS_RAIL],
            )
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let rail_slots = usize::from(le::idx::u16(groups, DEVICE_GROUP_BYTES + 4));
        let rail_mask = le::idx::u32(groups, DEVICE_GROUP_BYTES + 8);
        if rail_slots == 0 || rail_slots > 32 || rail_mask & 1 == 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let rail = DEVICE_GROUP_BYTES + 0x20;
        if groups[rail] != 2 || groups[rail + 0x3d] != 1 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let device_index = usize::from(groups[rail + 0x10]);
        let device_slots = usize::from(le::idx::u16(groups, 4));
        if device_slots == 0 || device_slots > 32 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let device_mask = le::idx::u32(groups, 8);
        let attached_mask = le::idx::u32(groups, rail + 0x18);
        if device_index >= device_slots
            || (device_mask & attached_mask) & (1u32 << device_index) == 0
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let start = DEVICES_OFFSET + device_index * DEVICE_BYTES;
        let row = groups
            .get(start..start + DEVICE_BYTES)
            .filter(|_| start < DEVICE_GROUP_BYTES)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        let read = |offset| le::idx::u32(row, offset);
        if row[0] != 3 || read(0x28) != 4 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let period = read(0x1c);
        let min_uv = read(0xc);
        let max_uv = read(0x10);
        let base_uv = read(0x20);
        let scale_uv = read(0x24);
        if period > VID_COUNT
            || valid_pwm_voltage_range(period, min_uv, max_uv, base_uv, scale_uv).is_err()
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        Ok(Self {
            settle_us: u16::try_from(read(0x08)).map_err(|_| NvStatus::INVALID_ARGUMENT)?,
            period,
            min_uv,
            max_uv,
            base_uv,
            scale_uv,
        })
    }

    /// Voltage Device Table 1.x settle_time_us for the selected PWM regulator.
    pub fn settle_us(&self) -> u32 {
        u32::from(self.settle_us)
    }

    fn duty_ceil_for_uv(&self, uv: u32) -> Result<u32, NvStatus> {
        let offset = uv
            .checked_sub(self.base_uv)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        if !(self.min_uv..=self.max_uv).contains(&uv) || offset > self.scale_uv {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        // _nv000275rm stores base + floor(duty * scale / period) for each positive-slope VID.
        let scaled = u64::from(offset) * u64::from(self.period);
        Ok(scaled.div_ceil(u64::from(self.scale_uv)) as u32)
    }

    pub fn expected_duty(&self, uv: u32) -> Result<u32, NvStatus> {
        let duty = self.duty_ceil_for_uv(uv)?;
        if self.voltage_at_duty(duty) != Some(uv) {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        Ok(duty)
    }

    /// Smallest representable PWM regulator voltage at or above `input_uv`
    /// within `[min_uv, max_uv]`, matching Pascal PMU FLL V/F point quantization
    /// (`_nv000275rm` grid: `base_uv + floor(duty * scale_uv / period)`).
    pub fn round_up_uv(&self, input_uv: u32) -> Result<u32, NvStatus> {
        let clamped = input_uv.max(self.min_uv).max(self.base_uv);
        let mut duty = self.duty_ceil_for_uv(clamped)?;
        while duty <= self.period {
            let uv = self
                .voltage_at_duty(duty)
                .ok_or(NvStatus::INVALID_ARGUMENT)?;
            if uv >= clamped {
                return if uv <= self.max_uv {
                    Ok(uv)
                } else {
                    Err(NvStatus::INVALID_ARGUMENT)
                };
            }
            duty += 1;
        }
        Err(NvStatus::INVALID_ARGUMENT)
    }

    fn voltage_at_duty(&self, duty: u32) -> Option<u32> {
        duty_to_voltage_uv(self.period, self.base_uv, self.scale_uv, duty)
    }

    pub const fn calibration(&self) -> (u32, u32, u32) {
        (self.period, self.base_uv, self.scale_uv)
    }

    /// Read the PWM command delivered to the regulator when its trigger
    /// has cleared. This is independent of the PMU's cached rail voltage.
    pub fn readback(&self, period: u32, duty: u32) -> Result<(u32, u32), NvStatus> {
        decode_vid_duty_uv(self.period, self.base_uv, self.scale_uv, period, duty)
            .ok_or(NvStatus::INVALID_ARGUMENT)
    }
}

fn decode_vid_duty_uv(
    period_cfg: u32,
    base_uv: u32,
    scale_uv: u32,
    raw_period: u32,
    raw_duty: u32,
) -> Option<(u32, u32)> {
    if period_cfg == 0
        || period_cfg > VID_COUNT
        || scale_uv == 0
        || scale_uv / period_cfg == 0
        || super::gr_golden::is_pri_error(raw_period)
        || super::gr_golden::is_pri_error(raw_duty)
        || raw_period & VID_COUNT != period_cfg
        || raw_duty & VID_TRIGGER != 0
        || raw_duty & VID_COUNT > period_cfg
    {
        return None;
    }
    let duty = raw_duty & VID_COUNT;
    let uv = duty_to_voltage_uv(period_cfg, base_uv, scale_uv, duty)?;
    Some((duty, uv))
}

fn duty_to_voltage_uv(period: u32, base_uv: u32, scale_uv: u32, duty: u32) -> Option<u32> {
    let voltage = u32::try_from(u64::from(duty) * u64::from(scale_uv) / u64::from(period)).ok()?;
    base_uv.checked_add(voltage)
}

/// Decode live PTHERM VID PWM registers (`0x20340`/`0x20344`) using cached calibration.
pub fn decode_vid_uv(
    period_cfg: u32,
    base_uv: u32,
    scale_uv: u32,
    raw_period: u32,
    raw_duty: u32,
) -> Option<u32> {
    let (_, uv) = decode_vid_duty_uv(period_cfg, base_uv, scale_uv, raw_period, raw_duty)?;
    (uv != 0).then_some(uv)
}

/// One steady Boost 3.0 tick's hwmon publication.
///
/// `volt_uv` is the `in0_input` argument: `Some` is a live VID measurement,
/// `None` is an explicit invalidation. Power and clock are published either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SteadyTickPublish {
    pub volt_uv: Option<u32>,
    pub power_mw: u32,
    pub gpc_mhz: Option<u32>,
}

/// Voltage word for `nv_rs_hwmon_update_gp10x_telemetry`.
/// `None` is 0, which that adapter treats as ENODATA (`volt_uv >= 1000` is valid).
pub fn hwmon_volt_word(measured: Option<u32>) -> u32 {
    measured.unwrap_or(0)
}

/// Publication of one steady tick.
///
/// `requested_uv` is the rail the governor asked for (`current.rail.target_uv`),
/// not a VID measurement. It is not published: doing so would revive a voltage
/// a VID decode failure already cleared. Power and clock still publish.
pub fn steady_tick_publish(
    _requested_uv: u32,
    power_mw: u32,
    gpc_mhz: Option<u32>,
) -> SteadyTickPublish {
    SteadyTickPublish {
        volt_uv: None,
        power_mw,
        gpc_mhz,
    }
}

/// Reads the PTHERM VID period and duty and decodes them.
///
/// `read` returns `None` for an access the bus refused (frozen or removed BAR0).
/// A refused word is not a register value of 0: duty 0 decodes to `base_uv`.
pub fn read_vid_uv(
    period_cfg: u32,
    base_uv: u32,
    scale_uv: u32,
    mut read: impl FnMut(u32) -> Option<u32>,
) -> Option<u32> {
    let raw_period = read(VID_PERIOD_REGISTER)?;
    let raw_duty = read(VID_DUTY_REGISTER)?;
    decode_vid_uv(period_cfg, base_uv, scale_uv, raw_period, raw_duty)
}

pub(super) fn claim_unique_bit(mask: &mut u32, id: u8) -> Result<u32, NvStatus> {
    let bit = 1u32
        .checked_shl(u32::from(id))
        .filter(|bit| *mask & bit == 0)
        .ok_or(NvStatus::INVALID_ARGUMENT)?;
    *mask |= bit;
    Ok(bit)
}

pub(super) fn clock_domain_usage(record: &[u8]) -> u8 {
    record[0] & 0x1f
}

pub(super) fn rom_slice_at(rom: &[u8], address: usize) -> Result<&[u8], NvStatus> {
    rom.get(address..)
        .filter(|_| address != 0)
        .ok_or(NvStatus::INVALID_ARGUMENT)
}

pub(super) fn table_slice<'a>(
    rom: &'a [u8],
    token: &[u8],
    pointer: usize,
) -> Result<&'a [u8], NvStatus> {
    let offset = le::get::u32(token, pointer).ok_or(NvStatus::INVALID_ARGUMENT)? as usize;
    rom_slice_at(rom, offset)
}

fn valid_pwm_voltage_range(
    period: u32,
    min_uv: u32,
    max_uv: u32,
    base_uv: u32,
    scale_uv: u32,
) -> Result<u32, NvStatus> {
    if period == 0 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    if min_uv == 0
        || min_uv > base_uv
        || base_uv > max_uv
        || scale_uv == 0
        || scale_uv > max_uv - base_uv
    {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let step_uv = scale_uv / period;
    if step_uv == 0 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    Ok(step_uv)
}

pub(super) fn token_bytes(
    rom: &[u8],
    bit: u32,
    id: rom_bit::BitTokenId,
    version: u8,
) -> Result<&[u8], NvStatus> {
    let token = rom_bit::find_bit_token(rom, bit, id)?
        .filter(|token| token.data_version == version)
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    let start = token.data_ptr as usize;
    rom.get(start..start.saturating_add(usize::from(token.data_size)))
        .ok_or(NvStatus::INVALID_ARGUMENT)
}

pub(super) fn locate_token_bytes(
    rom: &[u8],
    id: rom_bit::BitTokenId,
    version: u8,
) -> Result<&[u8], NvStatus> {
    let bit = rom_bit::locate(rom, 0).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
    if bit.status != NvStatus::OK {
        return Err(bit.status);
    }
    token_bytes(rom, bit.offset, id, version)
}

pub(super) fn locate_token_v2(rom: &[u8], id: rom_bit::BitTokenId) -> Result<&[u8], NvStatus> {
    locate_token_bytes(rom, id, 2)
}

pub(super) fn table_v10<'a>(
    rom: &'a [u8],
    power: &[u8],
    pointer: usize,
    min_header: usize,
    min_record: usize,
) -> Result<(&'a [u8], &'a [u8], usize), NvStatus> {
    let data = table_slice(rom, power, pointer)?;
    let &[0x10, header, stride, count, ..] = data else {
        return Err(NvStatus::NOT_SUPPORTED);
    };
    let (header, stride, count) = (usize::from(header), usize::from(stride), usize::from(count));
    if header < min_header || stride < min_record || count == 0 || count > 32 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let end = header + stride * count;
    Ok((
        data.get(..header).ok_or(NvStatus::INVALID_ARGUMENT)?,
        data.get(header..end).ok_or(NvStatus::INVALID_ARGUMENT)?,
        stride,
    ))
}

// 24-bit little-endian VBIOS field; shift-or avoids raw from_le_bytes in kernel code.
fn le24(field: &[u8]) -> u32 {
    u32::from(field[0]) | (u32::from(field[1]) << 8) | (u32::from(field[2]) << 16)
}

pub(super) fn write_boardobj_header(
    out: &mut [u8],
    header_type: u8,
    version: u8,
    class: u8,
    slots: u16,
) {
    out[0] = header_type;
    out[1] = version;
    out[2] = class;
    le::idx::put_u16(out, 4, slots);
}

pub(super) fn init_boardobj_header(
    out: &mut [u8],
    header_type: u8,
    version: u8,
    class: u8,
    slots: u16,
) {
    le::idx::zero(out);
    write_boardobj_header(out, header_type, version, class, slots);
}

pub(super) fn finalize_e32_header(
    out: &mut [u8],
    class: u8,
    version: u8,
    mask: u32,
    empty_err: NvStatus,
) -> Result<(), NvStatus> {
    if mask == 0 {
        return Err(empty_err);
    }
    let slots = (32 - mask.leading_zeros()) as u8;
    write_boardobjgrp_e32_header(out, class, slots, mask);
    out[1] = version;
    Ok(())
}

fn has_thermal_vid_pwm(rom: &[u8]) -> Result<bool, NvStatus> {
    let dcb = usize::from(le::get::u16(rom, 0x36).ok_or(NvStatus::INVALID_ARGUMENT)?);
    let header = rom.get(dcb..dcb + 12).ok_or(NvStatus::INVALID_ARGUMENT)?;
    if header[0] != 0x41
        || header[1] < 12
        || !le::idx::eq(&header[6..10], &[0xcb, 0xbd, 0xdc, 0x4e])
    {
        return Ok(false);
    }
    let gpio = usize::from(le::idx::u16(header, 10));
    let table = rom_slice_at(rom, gpio)?;
    let &[0x41, header, count, 5, ..] = table else {
        return Ok(false);
    };
    let start = usize::from(header);
    let rows = table
        .get(start..start + 5 * usize::from(count))
        .ok_or(NvStatus::INVALID_ARGUMENT)?;
    if header < 6 {
        return Ok(false);
    }
    // GP107 uses the GPIO fallback. _nv059995rm converts DCB tag 0x81
    // to the internal VID selector 0x78. Pin 0 with the PWM_1 mux is
    // the board wiring that selects the thermal VID PWM source.
    let mut vid = rows.as_chunks::<5>().0.iter().filter(|row| row[1] == 0x81);
    Ok(vid
        .next()
        .is_some_and(|row| row[0] & 0x7f == 0 && row[2] == 0x5d && row[3] & 0x80 != 0)
        && vid.next().is_none())
}

fn pwm_device(record: &[u8], row: &mut [u8]) -> Result<(), NvStatus> {
    // Logic rail, direct VID sources and positive PWM slopes. Other rail
    // types and external GPIO selection require their own board providers.
    if record[0] != 2 || record[1] != 0 || record[7] != 0xff || record[15] != 0 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let (source, source_hz) = match record[11] {
        0 => (4, 108_000_000u32),
        1 => (14, 27_000_000),
        2 => (16, 27_000_000),
        _ => return Err(NvStatus::NOT_SUPPORTED),
    };
    let requested_hz = le24(&record[4..7]);
    let period = source_hz
        .checked_div(requested_hz)
        // Source 4 is read back through the 12-bit thermal VID counter.
        .filter(|n| *n != 0 && (source != 4 || *n <= VID_COUNT))
        .ok_or(NvStatus::INVALID_ARGUMENT)?;
    let delay = u32::from(le::idx::u16(record, 2));
    let min_uv = le24(&record[8..11]);
    let max_uv = le24(&record[12..15]);
    let base_uv = le24(&record[16..19]);
    let scale_uv = le::get::u32(record, 20).ok_or(NvStatus::INVALID_ARGUMENT)?;
    if record[19] > 1 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let step_uv = valid_pwm_voltage_range(period, min_uv, max_uv, base_uv, scale_uv)?;
    row[0] = 3;
    le::idx::put_u32(row, 0x08, delay);
    le::idx::put_u32(row, 0x0c, min_uv);
    le::idx::put_u32(row, 0x10, max_uv);
    le::idx::put_u32(row, 0x14, step_uv);
    le::idx::put_u32(row, 0x1c, period);
    le::idx::put_u32(row, 0x20, base_uv);
    le::idx::put_u32(row, 0x24, scale_uv);
    le::idx::put_u32(row, 0x28, source);
    row[0x2c] = 0xff;
    le::idx::put_u32(row, 0x30, u32::MAX);
    Ok(())
}

#[derive(Clone, Copy)]
struct RailDevices {
    normal: u8,
    attached: u32,
}

fn serialize_devices(rom: &[u8], power: &[u8], out: &mut [u8]) -> Result<RailDevices, NvStatus> {
    let (_, records, stride) = table_v10(rom, power, DEVICE_POINTER, 4, 24)?;
    if stride != 24 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let mut mask = 0u32;
    let mut indices = [u8::MAX; 3];
    for (index, record) in records.chunks_exact(stride).enumerate() {
        if record[0] == 0 {
            continue;
        }
        let start = DEVICES_OFFSET + index * DEVICE_BYTES;
        pwm_device(record, &mut out[start..start + DEVICE_BYTES])?;
        let slot = &mut indices[usize::from(record[11])];
        if *slot != u8::MAX {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        *slot = index as u8;
        mask |= 1 << index;
    }
    let [normal, _, boot] = indices;
    if normal == u8::MAX {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    finalize_e32_header(out, CLASS_DEVICE, 0xff, mask, NvStatus::INVALID_ARGUMENT)?;
    Ok(RailDevices {
        normal,
        attached: mask & !1u32.checked_shl(u32::from(boot)).unwrap_or(0),
    })
}

fn programmable_clocks(rom: &[u8]) -> Result<u32, NvStatus> {
    let mask = super::gp107_clock_domains::ClockDomains::from_rom(rom)?.programmable_mask();
    if mask == 0 {
        Err(NvStatus::NOT_SUPPORTED)
    } else {
        Ok(mask)
    }
}

fn serialize_rail(
    rom: &[u8],
    power: &[u8],
    devices: RailDevices,
    clocks: u32,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    let (header, record, stride) = table_v10(rom, power, RAIL_POINTER, 5, 11)?;
    if record.len() != 11 || stride != 11 || header[4] != 0 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    le::idx::zero(out);
    finalize_e32_header(out, CLASS_RAIL, 0xff, 1, NvStatus::INVALID_ARGUMENT)?;
    le::idx::put_u32(out, 0x10, 1);
    let row = &mut out[0x20..0x70];
    row[0] = 2;
    let selectors = [4usize, 5, 6, 9, 10];
    let vfe = if selectors.iter().any(|&s| record[s] != u8::MAX) {
        Some(super::gp107_clock_vfe::ClockVfe::from_rom(rom)?)
    } else {
        None
    };
    for (offset, selector) in selectors.into_iter().enumerate() {
        let value = record[selector];
        if value != u8::MAX && !vfe.as_ref().is_some_and(|v| v.has_equation(value)) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        row[6 + 2 * offset] = value;
        if value == u8::MAX {
            row[7 + 2 * offset] = u8::MAX;
        }
    }
    row[0x10] = devices.normal;
    row[0x11] = devices.normal;
    row[0x12] = u8::MAX;
    row[0x13] = u8::MAX;
    // The legacy PMU rail serializer retains the operation-2 device
    // association in the mask and leaves the two optional indices unset.
    le::idx::put_u32(row, 0x18, devices.attached);
    le::idx::put_u32(row, 0x1c, clocks);
    row[0x3d] = 1; // LOGIC
    le::idx::put_u32(row, 0x46, u32::MAX);
    Ok(())
}

fn serialize_policy(rom: &[u8], power: &[u8], out: &mut [u8]) -> Result<(), NvStatus> {
    let (header, record, stride) = table_v10(rom, power, POLICY_POINTER, 5, 9)?;
    // One single-rail policy for LOGIC. The PERF core policy selects slot 0.
    if record.len() != 9 || stride != 9 || header[4] != 0 || !le::idx::eq(&record[..2], &[1, 0]) {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    finalize_e32_header(out, CLASS_POLICY, 0xff, 1, NvStatus::INVALID_ARGUMENT)?;
    out[0x10] = 1;
    Ok(())
}

/// Serialize the legacy device, rail and policy groups for a single LOGIC
/// rail with the GP107 thermal VID GPIO wiring.
pub fn serialize_groups(rom: &[u8], out: &mut [u8]) -> Result<(), NvStatus> {
    if out.len() != GROUP_BYTES {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    if !has_thermal_vid_pwm(rom)? {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let power = locate_token_v2(rom, rom_bit::BitTokenId::Perf)?;
    let clocks = programmable_clocks(rom)?;
    le::idx::zero(out);
    let (device, rest) = out.split_at_mut(DEVICE_GROUP_BYTES);
    let (rail, policy) = rest.split_at_mut(RAIL_GROUP_BYTES);
    let devices = serialize_devices(rom, power, device)?;
    serialize_rail(rom, power, devices, clocks, rail)?;
    serialize_policy(rom, power, policy)?;
    Ok(())
}

/// Assemble a runtime VBIOS image from a raw PROM dump by walking the PCI ROM /
/// NPDS / NPDE image chain. The output is image 0 followed by everything from the first
/// `0xe0` extension image to the end of the chain. Only the images between image 0 and
/// that `0xe0` image (the `0x03` UEFI image on the GTX 1080 Ti) are skipped; an image of
/// any type after it is appended, as Nouveau's `imaged_addr` mapping addresses it. Follows
/// Linux v6.8 Nouveau
/// `nvkm/subdev/bios/{pcir.c:27-69,npde.c:28-59,image.c:29-83,base.c:31-47,170-178}`.
pub fn assemble_prom_image(prom: &[u8], out: &mut [u8]) -> Result<usize, NvStatus> {
    let mut base = 0usize;
    let mut image0_size = 0usize;
    let mut imaged_addr = None;
    let mut total_end = 0usize;
    let mut saw_last = false;

    for idx in 0..16 {
        let sig = le::get::u16(prom, base).ok_or(NvStatus::INVALID_ARGUMENT)?;
        if !rom_validate::is_image_signature(u32::from(sig)) {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let pcir_rel =
            usize::from(le::get::u16(prom, base + 0x18).ok_or(NvStatus::INVALID_ARGUMENT)?);
        if pcir_rel == 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let pcir = base
            .checked_add(pcir_rel)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        // rom_validate::pcir_header_end accepts 22-byte headers; +0x15 is the last byte read.
        const PCIR_MIN_LEN: usize = 0x16;
        let header = prom
            .get(pcir..pcir + PCIR_MIN_LEN)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        if !rom_validate::is_header_signature(le::idx::u32(header, 0)) {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let hdr_len = le::idx::u16(header, 0x0a);
        let pcir_u32 = u32::try_from(pcir).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        let declared_end = rom_validate::pcir_header_end(pcir_u32, hdr_len)
            .ok_or(NvStatus::INVALID_ARGUMENT)? as usize;
        let mut size = usize::from(le::idx::u16(header, 0x10)) * 512;
        let image_type = header[0x14];
        let mut last = header[0x15] & 0x80 != 0;

        if idx == 0 && (!le::idx::eq(&header[4..6], &[0xde, 0x10]) || image_type != 0) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        // The runtime image must contain both the fixed prefix and the declared header.
        let headers_end = (pcir + PCIR_MIN_LEN).max(declared_end);
        let pcir_blocks = u32::from(le::idx::u16(header, 0x10));
        let pcir_end = base.checked_add(size).ok_or(NvStatus::INVALID_ARGUMENT)?;
        if image_type == 0x70 {
            last = true;
        } else if let Some(npde_ext) = declared_end.checked_add(0x0f).map(|end| end & !0x0f)
            && let Ok(npde_u32) = u32::try_from(npde_ext)
        {
            let finalize_npde = |nb: u32,
                                 nl: u8,
                                 blocks: u32,
                                 recheck_upper: Option<usize>|
             -> Result<(usize, bool), NvStatus> {
                let next_size = (nb as usize)
                    .checked_mul(512)
                    .ok_or(NvStatus::INVALID_ARGUMENT)?;
                let next_end = base
                    .checked_add(next_size)
                    .ok_or(NvStatus::INVALID_ARGUMENT)?;
                let must_recheck = match recheck_upper {
                    Some(upper) => next_end < upper,
                    None => {
                        if next_size == 0 || next_end > prom.len() || headers_end > next_end {
                            return Err(NvStatus::INVALID_ARGUMENT);
                        }
                        true
                    }
                };
                if must_recheck
                    && (!npde_ext.checked_add(4).is_some_and(|e| e <= next_end)
                        || rom_validate::npde(&prom[..next_end], pcir_u32, blocks, u8::from(last))
                            .is_err()
                        || !rom_validate::npde_declared_len_fits(
                            &prom[..next_end],
                            npde_u32,
                            next_end as u32,
                        ))
                {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                Ok((next_size, nl != 0))
            };
            if size > 0 {
                if pcir_end > prom.len() || headers_end > pcir_end {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                if npde_ext.checked_add(4).is_some_and(|e| e <= pcir_end) {
                    let img_slice = &prom[..pcir_end];
                    let (nb, nl, _) =
                        rom_validate::npde(img_slice, pcir_u32, pcir_blocks, u8::from(last))
                            .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
                    if !rom_validate::npde_declared_len_fits(img_slice, npde_u32, pcir_end as u32) {
                        return Err(NvStatus::INVALID_ARGUMENT);
                    }
                    (size, last) = finalize_npde(nb, nl, pcir_blocks, Some(pcir_end))?;
                }
            } else if npde_ext.checked_add(4).is_some_and(|e| e <= prom.len()) {
                let (nb, nl, _) = rom_validate::npde(prom, pcir_u32, 0, u8::from(last))
                    .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
                (size, last) = finalize_npde(nb, nl, 0, None)?;
            }
        }

        let end = base.checked_add(size).ok_or(NvStatus::INVALID_ARGUMENT)?;
        // An image is sized and terminated by its own headers only: one that lies past the
        // image's end belongs to a later block of the flash.
        if size == 0 || end > prom.len() || headers_end > end {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        if idx == 0 {
            image0_size = size;
        } else if image_type == 0xe0 && imaged_addr.is_none() {
            imaged_addr = Some(base);
        }
        total_end = end;
        if last {
            saw_last = true;
            break;
        }
        base = end;
    }

    if !saw_last || image0_size == 0 || total_end == 0 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let tail_len = imaged_addr.map_or(0, |addr| total_end.saturating_sub(addr));
    let total = image0_size
        .checked_add(tail_len)
        .ok_or(NvStatus::INVALID_ARGUMENT)?;
    if total > out.len() {
        return Err(NvStatus::INSUFFICIENT_RESOURCES);
    }
    le::idx::copy(&mut out[..image0_size], &prom[..image0_size]);
    if let Some(addr) = imaged_addr {
        le::idx::copy(&mut out[image0_size..total], &prom[addr..total_end]);
    }
    Ok(total)
}

#[cfg(test)]
pub(crate) mod test_rom {
    extern crate std;
    use std::vec;
    use std::vec::Vec;

    /// Build a synthetic ROM with a valid checksummed BIT header at `bit_offset`
    /// and the requested `(id, data_version, data_size, data_ptr)` tokens.
    pub(crate) fn synthetic_bit_rom(
        size: usize,
        bit_offset: usize,
        tokens: &[(u8, u8, u16, u16)],
    ) -> Vec<u8> {
        let mut rom = vec![0u8; size];
        rom[bit_offset..bit_offset + 6].copy_from_slice(b"\xff\xb8BIT\x00");
        rom[bit_offset + 6..bit_offset + 8].copy_from_slice(&0x0100u16.to_le_bytes());
        rom[bit_offset + 8] = 12;
        rom[bit_offset + 9] = 6;
        rom[bit_offset + 10] = tokens.len() as u8;
        let sum = rom[bit_offset..bit_offset + 11]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        rom[bit_offset + 11] = 0u8.wrapping_sub(sum);
        for (i, &(id, ver, len, ptr)) in tokens.iter().enumerate() {
            let tok = bit_offset + 12 + i * 6;
            rom[tok] = id;
            rom[tok + 1] = ver;
            rom[tok + 2..tok + 4].copy_from_slice(&len.to_le_bytes());
            rom[tok + 4..tok + 6].copy_from_slice(&ptr.to_le_bytes());
        }
        rom
    }

    fn init_clock_domains(rom: &mut [u8]) {
        // ClockDomains table @ 0x300 (token + 0x08).
        rom[0x208..0x20c].copy_from_slice(&0x0300u32.to_le_bytes());
        rom[0x300..0x307].copy_from_slice(&[0x10, 7, 9, 9, 2, 0xc8, 0x00]);
        let usages = [1u8, 2, 1, 2, 2, 0, 0, 1, 2];
        for (idx, usage) in usages.into_iter().enumerate() {
            let off = 0x307 + idx * 9;
            rom[off] = usage;
            if usage != 0 {
                rom[off + 1] = 0;
                rom[off + 2] = 1;
            }
        }
        // Default 1-slot active VIN table @ 0x3b0 (Clock token + 0x14): slot 0 active (type 1, id 0).
        rom[0x214..0x218].copy_from_slice(&0x03b0u32.to_le_bytes());
        rom[0x3b0..0x3b9].copy_from_slice(&[0x10, 9, 3, 1, 0, 0, 0, 0, 0]);
        rom[0x3b9..0x3bc].copy_from_slice(&[1, 0, 0]);
    }

    pub(crate) fn synthetic_thermal_vid(
        period: u32,
        min_uv: u32,
        max_uv: u32,
        base_uv: u32,
        scale_uv: u32,
    ) -> super::ThermalVid {
        let mut groups = std::vec![0u8; super::GROUP_BYTES];
        super::finalize_e32_header(
            &mut groups[..super::DEVICE_GROUP_BYTES],
            super::CLASS_DEVICE,
            0xff,
            1,
            super::NvStatus::INVALID_ARGUMENT,
        )
        .unwrap();
        let row = &mut groups[super::DEVICES_OFFSET..super::DEVICES_OFFSET + super::DEVICE_BYTES];
        row[0] = 3;
        row[0x08..0x0c].copy_from_slice(&100u32.to_le_bytes());
        row[0x0c..0x10].copy_from_slice(&min_uv.to_le_bytes());
        row[0x10..0x14].copy_from_slice(&max_uv.to_le_bytes());
        row[0x1c..0x20].copy_from_slice(&period.to_le_bytes());
        row[0x20..0x24].copy_from_slice(&base_uv.to_le_bytes());
        row[0x24..0x28].copy_from_slice(&scale_uv.to_le_bytes());
        row[0x28..0x2c].copy_from_slice(&4u32.to_le_bytes());
        let rail_start = super::DEVICE_GROUP_BYTES;
        super::finalize_e32_header(
            &mut groups[rail_start..],
            super::CLASS_RAIL,
            0xff,
            1,
            super::NvStatus::INVALID_ARGUMENT,
        )
        .unwrap();
        let rail = rail_start + 0x20;
        groups[rail] = 2;
        groups[rail + 0x10] = 0;
        groups[rail + 0x18..rail + 0x1c].copy_from_slice(&1u32.to_le_bytes());
        groups[rail + 0x3d] = 1;
        super::ThermalVid::from_groups(&groups).expect("synthetic ThermalVid")
    }

    /// Builds a minimal valid Pascal BIT ROM containing a v2 Clock token at `0x200`
    /// and a v1.0 ClockDomains table at `0x300` (with GPC2CLK at index 0).
    pub(crate) fn synthetic_pascal_clock_rom() -> Vec<u8> {
        let mut rom = synthetic_bit_rom(0x600, 0x100, &[(b'C', 2, 0x20, 0x0200)]);
        init_clock_domains(&mut rom);
        rom
    }

    pub(crate) fn synthetic_pascal_clock_and_perf_rom(perf_len: u16) -> Vec<u8> {
        let mut rom = synthetic_bit_rom(
            0x600,
            0x100,
            &[(b'C', 2, 0x20, 0x0200), (b'P', 2, perf_len, 0x0240)],
        );
        init_clock_domains(&mut rom);
        rom
    }

    /// Builds a self-contained synthetic VFE ROM with `total` equation slots where each
    /// index in `active` is an active quadratic equation and all others are disabled.
    pub(crate) fn synthetic_vfe_rom(total: u8, active: &[u8]) -> Vec<u8> {
        let eq_base = 0x407usize + 0x19;
        let len = (eq_base + usize::from(total) * 0x18).max(0x800);
        let mut rom =
            synthetic_bit_rom(len, 0x100, &[(b'P', 2, 0x40, 0x0200), (b'V', 1, 4, 0x0280)]);
        rom[0x280..0x282].copy_from_slice(&0x0300u16.to_le_bytes());
        rom[0x282..0x284].copy_from_slice(&0x0320u16.to_le_bytes());
        rom[0x300..0x303].copy_from_slice(&[0x10, 3, 0]);
        rom[0x320..0x323].copy_from_slice(&[0x10, 13, 0]);
        rom[0x220..0x224].copy_from_slice(&0x0400u32.to_le_bytes());
        rom[0x400..0x407].copy_from_slice(&[0x30, 7, 0x19, 1, 0x18, total, 50]);
        rom[0x407] = 1; // FREQUENCY variable 0
        for &idx in active {
            let off = eq_base + usize::from(idx) * 0x18;
            rom[off] = 1; // QUADRATIC
            rom[off + 1] = 0; // variable 0
            rom[off + 2] = u8::MAX; // no secondary equation
        }
        rom
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn cleared_voltage_stays_invalid_across_a_steady_tick() {
        // 843_750 µV and 120_000 mW are rails and power samples already used by
        // the Boost 3.0 telemetry tests. 1582 MHz is a GP10x hwmon clock sample.
        let requested_uv = 843_750;
        let tick = steady_tick_publish(requested_uv, 120_000, Some(1582));
        assert_eq!(hwmon_volt_word(tick.volt_uv), 0);
        assert_eq!(tick.power_mw, 120_000);
        assert_eq!(tick.gpc_mhz, Some(1582));
        // A live VID sample is what validates in0_input. 850_000 µV is the
        // decode of period 160, duty 64 in the Boost 3.0 VID test.
        assert_eq!(hwmon_volt_word(Some(850_000)), 850_000);
    }

    #[test]
    fn refused_vid_duty_read_decodes_to_none() {
        // Calibration from the GP10x telemetry test: duty 0 is base_uv, in range.
        const PERIOD: u32 = 120;
        const BASE: u32 = 500_000;
        const SCALE: u32 = 700_000;
        let regs = |duty: Option<u32>| {
            move |reg: u32| match reg {
                VID_PERIOD_REGISTER => Some(PERIOD),
                VID_DUTY_REGISTER => duty,
                _ => None,
            }
        };
        assert_eq!(
            read_vid_uv(PERIOD, BASE, SCALE, regs(Some(0))),
            decode_vid_uv(PERIOD, BASE, SCALE, PERIOD, 0),
        );
        assert_eq!(read_vid_uv(PERIOD, BASE, SCALE, regs(None)), None);
    }

    #[test]
    fn thermal_vid_accepts_only_voltages_in_the_pwm_table() {
        for scale_uv in [1_000_000u32, 1_000_001, 1_000_119] {
            let vid = ThermalVid {
                settle_us: 0,
                period: 160,
                min_uv: 300_000,
                max_uv: 300_000 + scale_uv,
                base_uv: 300_000,
                scale_uv,
            };
            for duty in 0..=vid.period {
                let uv = vid.base_uv + duty * scale_uv / vid.period;
                assert_eq!(vid.readback(vid.period, duty), Ok((duty, uv)));
                assert_eq!(vid.expected_duty(uv), Ok(duty));
                assert_eq!(vid.expected_duty(uv + 1), Err(NvStatus::INVALID_ARGUMENT));
            }
        }
    }

    #[test]
    fn thermal_vid_pwm_period_must_fit_its_register() {
        let mut record = [0u8; 24];
        let mut row = [0; DEVICE_BYTES];
        record[0] = 2;
        record[7] = 0xff;
        record[8..11].copy_from_slice(&300_000u32.to_le_bytes()[..3]);
        record[12..15].copy_from_slice(&1_300_000u32.to_le_bytes()[..3]);
        record[16..19].copy_from_slice(&300_000u32.to_le_bytes()[..3]);
        record[20..24].copy_from_slice(&1_000_000u32.to_le_bytes());
        for (frequency, expected) in [
            (26_368u32, Ok(())),
            (26_367, Err(NvStatus::INVALID_ARGUMENT)),
        ] {
            record[4..7].copy_from_slice(&frequency.to_le_bytes()[..3]);
            assert_eq!(pwm_device(&record, &mut row), expected);
        }
        assert_eq!(le::idx::u32(&row, 0x1c), VID_COUNT);
    }

    #[test]
    #[ignore = "requires the GP107 board ROM and a PMU capture from NVIDIA's driver"]
    fn gp107_vbios_groups_match_stock() {
        let rom = std::fs::read(std::env::var("GP107_BOARD_ROM").unwrap()).unwrap();
        let dir = std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let mut output = [0u8; GROUP_BYTES];
        assert_eq!(serialize_groups(&rom, &mut output), Ok(()));
        let vid = ThermalVid::from_groups(&output).unwrap();
        assert_eq!(vid.settle_us(), 128);
        for (uv, duty) in [(668_750, 59), (706_250, 65), (743_750, 71)] {
            assert_eq!(vid.expected_duty(uv), Ok(duty));
            assert_eq!(vid.readback(160, duty), Ok((duty, uv)));
        }
        assert_eq!(
            vid.readback(160, VID_TRIGGER | 65),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            vid.readback(0xbadf_1100, 0xbadf_1100),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        let (devices, rest) = output.split_at(DEVICE_GROUP_BYTES);
        let (rail, policy) = rest.split_at(RAIL_GROUP_BYTES);
        for (name, output) in [
            ("group_0e_13_1e4b50.bin", devices),
            ("group_0e_12_1e5770.bin", rail),
            ("group_0e_14_1e5360.bin", policy),
        ] {
            let capture = std::fs::read(dir.join(name)).unwrap();
            assert_eq!(output.len(), capture.len());
            for (offset, (actual, stock)) in output.iter().zip(capture).enumerate() {
                assert_eq!(*actual, stock, "{name} at {offset:#x}");
            }
        }
    }

    #[test]
    fn assemble_prom_image_skips_uefi_and_appends_nv_data() {
        let mut prom = std::vec![0u8; 4 * 512];
        // Image 0: PC-AT (type 0x00, 512 B, not last via NPDE)
        prom[0..2].copy_from_slice(&0xaa55u16.to_le_bytes());
        prom[0x18..0x1a].copy_from_slice(&0x20u16.to_le_bytes());
        prom[0x20..0x24].copy_from_slice(b"PCIR");
        prom[0x24..0x28].copy_from_slice(&[0xde, 0x10, 0x06, 0x1b]);
        prom[0x2a..0x2c].copy_from_slice(&0x18u16.to_le_bytes());
        prom[0x30..0x32].copy_from_slice(&1u16.to_le_bytes());
        prom[0x34] = 0x00;
        prom[0x35] = 0x00;
        prom[0x40..0x44].copy_from_slice(b"NPDE");
        prom[0x44..0x46].copy_from_slice(&0x0100u16.to_le_bytes());
        prom[0x46..0x48].copy_from_slice(&0x000cu16.to_le_bytes());
        prom[0x48..0x4a].copy_from_slice(&1u16.to_le_bytes());
        prom[0x4a] = 0x00;
        prom[0x100] = 0xaa;

        // Image 1: UEFI (type 0x03, 512 B, pcir last=1 but NPDE last=0)
        let i1 = 512;
        prom[i1..i1 + 2].copy_from_slice(&0xaa55u16.to_le_bytes());
        prom[i1 + 0x18..i1 + 0x1a].copy_from_slice(&0x20u16.to_le_bytes());
        prom[i1 + 0x20..i1 + 0x24].copy_from_slice(b"PCIR");
        prom[i1 + 0x2a..i1 + 0x2c].copy_from_slice(&0x18u16.to_le_bytes());
        prom[i1 + 0x30..i1 + 0x32].copy_from_slice(&1u16.to_le_bytes());
        prom[i1 + 0x34] = 0x03;
        prom[i1 + 0x35] = 0x80;
        prom[i1 + 0x40..i1 + 0x44].copy_from_slice(b"NPDE");
        prom[i1 + 0x44..i1 + 0x46].copy_from_slice(&0x0100u16.to_le_bytes());
        prom[i1 + 0x46..i1 + 0x48].copy_from_slice(&0x000cu16.to_le_bytes());
        prom[i1 + 0x48..i1 + 0x4a].copy_from_slice(&1u16.to_le_bytes());
        prom[i1 + 0x4a] = 0x00;
        prom[i1 + 0x100] = 0xbb;

        // Image 2: NV data (type 0xe0, 512 B)
        let i2 = 1024;
        prom[i2..i2 + 2].copy_from_slice(&0x4e56u16.to_le_bytes());
        prom[i2 + 0x18..i2 + 0x1a].copy_from_slice(&0x20u16.to_le_bytes());
        prom[i2 + 0x20..i2 + 0x24].copy_from_slice(b"NPDS");
        prom[i2 + 0x2a..i2 + 0x2c].copy_from_slice(&0x18u16.to_le_bytes());
        prom[i2 + 0x30..i2 + 0x32].copy_from_slice(&1u16.to_le_bytes());
        prom[i2 + 0x34] = 0xe0;
        prom[i2 + 0x40..i2 + 0x44].copy_from_slice(b"NPDE");
        prom[i2 + 0x44..i2 + 0x46].copy_from_slice(&0x0100u16.to_le_bytes());
        prom[i2 + 0x46..i2 + 0x48].copy_from_slice(&0x000cu16.to_le_bytes());
        prom[i2 + 0x48..i2 + 0x4a].copy_from_slice(&1u16.to_le_bytes());
        prom[i2 + 0x4a] = 0x00;
        prom[i2 + 0x100] = 0xcc;

        // Image 3: NV tail (type 0x70, 512 B -> always last)
        let i3 = 1536;
        prom[i3..i3 + 2].copy_from_slice(&0x4e56u16.to_le_bytes());
        prom[i3 + 0x18..i3 + 0x1a].copy_from_slice(&0x20u16.to_le_bytes());
        prom[i3 + 0x20..i3 + 0x24].copy_from_slice(b"NPDS");
        prom[i3 + 0x2a..i3 + 0x2c].copy_from_slice(&0x18u16.to_le_bytes());
        prom[i3 + 0x30..i3 + 0x32].copy_from_slice(&1u16.to_le_bytes());
        prom[i3 + 0x34] = 0x70;
        prom[i3 + 0x100] = 0xdd;

        let mut out = std::vec![0u8; 4 * 512];
        assert_eq!(assemble_prom_image(&prom, &mut out), Ok(3 * 512));
        assert_eq!(out[0x100], 0xaa);
        assert_eq!(out[512 + 0x100], 0xcc);
        assert_eq!(out[1024 + 0x100], 0xdd);
    }

    #[test]
    fn assemble_prom_image_single_image_and_rejects_non_nvidia() {
        let mut prom = std::vec![0u8; 512];
        prom[0..2].copy_from_slice(&0xaa55u16.to_le_bytes());
        prom[0x18..0x1a].copy_from_slice(&0x20u16.to_le_bytes());
        prom[0x20..0x24].copy_from_slice(b"PCIR");
        prom[0x24..0x28].copy_from_slice(&[0xde, 0x10, 0xba, 0x1c]);
        prom[0x2a..0x2c].copy_from_slice(&0x18u16.to_le_bytes());
        prom[0x30..0x32].copy_from_slice(&1u16.to_le_bytes());
        prom[0x34] = 0x00;
        prom[0x35] = 0x80;
        prom[0x80] = 0x5a;

        let mut out = std::vec![0u8; 512];
        assert_eq!(assemble_prom_image(&prom, &mut out), Ok(512));
        assert_eq!(out[0x80], 0x5a);

        for length in [0x10, 0x15, 0x16] {
            prom[0x2a] = length;
            assert_eq!(
                assemble_prom_image(&prom, &mut out),
                if length < 0x16 {
                    Err(NvStatus::INVALID_ARGUMENT)
                } else {
                    Ok(512)
                }
            );
        }

        prom[0x24..0x26].copy_from_slice(&[0x02, 0x10]);
        assert_eq!(
            assemble_prom_image(&prom, &mut out),
            Err(NvStatus::NOT_SUPPORTED)
        );
    }

    #[test]
    fn assemble_prom_image_honors_stock_npde_zero_block_revision_and_length_rules() {
        // 1. Zero-block PCIR image sized by a valid NPDE inside the resulting 512-byte extent.
        let mut prom = std::vec![0u8; 512];
        prom[0..2].copy_from_slice(&0xaa55u16.to_le_bytes());
        prom[0x18..0x1a].copy_from_slice(&0x40u16.to_le_bytes());
        prom[0x40..0x44].copy_from_slice(b"PCIR");
        prom[0x44..0x46].copy_from_slice(&[0xde, 0x10]);
        prom[0x4a..0x4c].copy_from_slice(&0x18u16.to_le_bytes());
        prom[0x50..0x52].copy_from_slice(&0u16.to_le_bytes()); // 0 PCIR blocks
        prom[0x55] = 0; // non-terminal in PCIR
        prom[0x60..0x64].copy_from_slice(b"NPDE");
        prom[0x64..0x66].copy_from_slice(&0x0100u16.to_le_bytes());
        prom[0x66..0x68].copy_from_slice(&0x000cu16.to_le_bytes());
        prom[0x68..0x6a].copy_from_slice(&1u16.to_le_bytes()); // 1 block = 512 B
        prom[0x6a] = 0x80; // terminal in NPDE
        let mut out = std::vec![0u8; 512];
        assert_eq!(assemble_prom_image(&prom, &mut out), Ok(512));

        // 2. Unsupported NPDE revision (0x200) is ignored; PCIR size (512 B) and last flag stay.
        let mut rev_prom = std::vec![0u8; 1024];
        rev_prom[0..2].copy_from_slice(&0xaa55u16.to_le_bytes());
        rev_prom[0x18..0x1a].copy_from_slice(&0x40u16.to_le_bytes());
        rev_prom[0x40..0x44].copy_from_slice(b"PCIR");
        rev_prom[0x44..0x46].copy_from_slice(&[0xde, 0x10]);
        rev_prom[0x4a..0x4c].copy_from_slice(&0x18u16.to_le_bytes());
        rev_prom[0x50..0x52].copy_from_slice(&1u16.to_le_bytes());
        rev_prom[0x55] = 0x80;
        rev_prom[0x60..0x64].copy_from_slice(b"NPDE");
        rev_prom[0x64..0x66].copy_from_slice(&0x0200u16.to_le_bytes());
        rev_prom[0x66..0x68].copy_from_slice(&0x000cu16.to_le_bytes());
        rev_prom[0x68..0x6a].copy_from_slice(&2u16.to_le_bytes());
        rev_prom[0x6a] = 0;
        let mut rev_out = std::vec![0u8; 1024];
        assert_eq!(assemble_prom_image(&rev_prom, &mut rev_out), Ok(512));

        // 3. Short NPDE (length 0x0a < 0x0b) does not consult byte +10 for chain-end termination.
        let mut short_prom = rev_prom.clone();
        short_prom[0x55] = 0; // PCIR says non-terminal
        short_prom[0x64..0x66].copy_from_slice(&0x0100u16.to_le_bytes());
        short_prom[0x66..0x68].copy_from_slice(&0x000au16.to_le_bytes()); // length < 0x0b
        short_prom[0x68..0x6a].copy_from_slice(&1u16.to_le_bytes());
        short_prom[0x6a] = 0x80; // must NOT terminate the chain because length < 0x0b
        assert_eq!(
            assemble_prom_image(&short_prom, &mut rev_out),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        // 4. Shrinking NPDE: 2-block PCIR image with NPDE at 0x200 declaring 1 block (512 B)
        //    would leave the terminating NPDE outside the resulting 512 B image -> rejected.
        let mut shrink_prom = std::vec![0u8; 1024];
        shrink_prom[0..2].copy_from_slice(&0xaa55u16.to_le_bytes());
        shrink_prom[0x18..0x1a].copy_from_slice(&0x1e8u16.to_le_bytes());
        shrink_prom[0x1e8..0x1ec].copy_from_slice(b"PCIR");
        shrink_prom[0x1ec..0x1ee].copy_from_slice(&[0xde, 0x10]);
        shrink_prom[0x1f2..0x1f4].copy_from_slice(&0x18u16.to_le_bytes());
        shrink_prom[0x1f8..0x1fa].copy_from_slice(&2u16.to_le_bytes());
        shrink_prom[0x200..0x204].copy_from_slice(b"NPDE");
        shrink_prom[0x204..0x206].copy_from_slice(&0x0100u16.to_le_bytes());
        shrink_prom[0x206..0x208].copy_from_slice(&0x000cu16.to_le_bytes());
        shrink_prom[0x208..0x20a].copy_from_slice(&1u16.to_le_bytes());
        shrink_prom[0x20a] = 0x80;
        assert_eq!(
            assemble_prom_image(&shrink_prom, &mut rev_out),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn assemble_prom_image_rejects_npde_outside_pcir_image_extent() {
        // 512-byte PCIR image (blocks=1, last=0) with a spoofed NPDE placed at 0x200
        // (outside the PCIR image) declaring blocks=2, last=1 across a 1024-byte PROM.
        let mut prom = std::vec![0u8; 1024];
        prom[0..2].copy_from_slice(&0xaa55u16.to_le_bytes());
        prom[0x18..0x1a].copy_from_slice(&0x01e0u16.to_le_bytes());
        let pcir = 0x01e0usize;
        prom[pcir..pcir + 4].copy_from_slice(b"PCIR");
        prom[pcir + 4..pcir + 6].copy_from_slice(&[0xde, 0x10]);
        prom[pcir + 0x0a..pcir + 0x0c].copy_from_slice(&0x0020u16.to_le_bytes());
        prom[pcir + 0x10..pcir + 0x12].copy_from_slice(&1u16.to_le_bytes()); // 512B
        prom[pcir + 0x14] = 0x00; // x86 image 0
        prom[pcir + 0x15] = 0x00; // not last
                                  // Spoofed NPDE at pcir + 0x20 = 0x200 (past PCIR image end 0x200).
        prom[0x200..0x204].copy_from_slice(b"NPDE");
        prom[0x204..0x206].copy_from_slice(&0x0100u16.to_le_bytes());
        prom[0x206..0x208].copy_from_slice(&0x000cu16.to_le_bytes());
        prom[0x208..0x20a].copy_from_slice(&2u16.to_le_bytes());
        prom[0x20a] = 0x80; // last
        let mut out = std::vec![0u8; 1024];
        assert_eq!(
            assemble_prom_image(&prom, &mut out),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn serialize_rail_validates_vfe_equation_selectors() {
        let mut rom = test_rom::synthetic_vfe_rom(16, &[3]);
        // Place a 1-entry v1.0 Voltage Rail table at 0x680 pointed to by a fake power token slice.
        rom.resize(0x700, 0);
        let mut power = [0u8; 0x70];
        power[RAIL_POINTER..RAIL_POINTER + 4].copy_from_slice(&0x0680u32.to_le_bytes());
        rom[0x680..0x685].copy_from_slice(&[0x10, 5, 11, 1, 0]);
        let mut out = [0u8; RAIL_GROUP_BYTES];
        let devices = RailDevices {
            normal: 0,
            attached: 1,
        };
        // All-sentinel (0xff) selectors succeed and widen high byte to 0xff.
        rom[0x685..0x685 + 11].fill(u8::MAX);
        assert_eq!(serialize_rail(&rom, &power, devices, 1, &mut out), Ok(()));
        assert_eq!(out[0x20 + 6..0x20 + 8], [0xff, 0xff]);
        // Active equation 3 succeeds.
        rom[0x685 + 4] = 3;
        assert_eq!(serialize_rail(&rom, &power, devices, 1, &mut out), Ok(()));
        assert_eq!(out[0x20 + 6..0x20 + 8], [3, 0]);
        // Disabled equation 2 and out-of-range 0xfe fail closed.
        for bad in [2u8, 0xfe] {
            rom[0x685 + 4] = bad;
            assert_eq!(
                serialize_rail(&rom, &power, devices, 1, &mut out),
                Err(NvStatus::NOT_SUPPORTED),
                "bad rail VFE selector {bad}"
            );
        }
    }

    #[test]
    fn assemble_prom_image_rejects_headers_outside_their_image() {
        // One 512-byte image whose PCIR pointer leads into the next block of the flash.
        let mut prom = std::vec![0u8; 2 * 512];
        prom[0..2].copy_from_slice(&0xaa55u16.to_le_bytes());
        prom[0x18..0x1a].copy_from_slice(&0x220u16.to_le_bytes());
        prom[0x220..0x224].copy_from_slice(b"PCIR");
        prom[0x224..0x228].copy_from_slice(&[0xde, 0x10, 0x06, 0x1b]);
        prom[0x22a..0x22c].copy_from_slice(&0x18u16.to_le_bytes());
        prom[0x230..0x232].copy_from_slice(&1u16.to_le_bytes());
        prom[0x235] = 0x80;
        let mut out = std::vec![0u8; 2 * 512];
        assert_eq!(
            assemble_prom_image(&prom, &mut out),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        // A PCIR at the very end of image 0 whose NPDE header falls into the next block.
        let mut prom = std::vec![0u8; 2 * 512];
        prom[0..2].copy_from_slice(&0xaa55u16.to_le_bytes());
        prom[0x18..0x1a].copy_from_slice(&0x1e8u16.to_le_bytes());
        prom[0x1e8..0x1ec].copy_from_slice(b"PCIR");
        prom[0x1ec..0x1f0].copy_from_slice(&[0xde, 0x10, 0x06, 0x1b]);
        prom[0x1f2..0x1f4].copy_from_slice(&0x18u16.to_le_bytes());
        prom[0x1f8..0x1fa].copy_from_slice(&1u16.to_le_bytes());
        prom[0x200..0x204].copy_from_slice(b"NPDE");
        prom[0x204..0x206].copy_from_slice(&0x0100u16.to_le_bytes());
        prom[0x206..0x208].copy_from_slice(&0x000cu16.to_le_bytes());
        prom[0x208..0x20a].copy_from_slice(&1u16.to_le_bytes());
        prom[0x20a] = 0x80;
        assert_eq!(
            assemble_prom_image(&prom, &mut out),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        // The same NPDE inside the image is accepted.
        prom[0x18..0x1a].copy_from_slice(&0x20u16.to_le_bytes());
        prom.copy_within(0x1e8..0x200, 0x20);
        prom.copy_within(0x200..0x20c, 0x40);
        assert_eq!(assemble_prom_image(&prom, &mut out), Ok(512));

        // A declared PCIR length of 0x400 runs past this 512-byte image.
        let mut prom = std::vec![0u8; 512];
        prom[0..2].copy_from_slice(&0xaa55u16.to_le_bytes());
        prom[0x18..0x1a].copy_from_slice(&0x20u16.to_le_bytes());
        prom[0x20..0x24].copy_from_slice(b"PCIR");
        prom[0x24..0x28].copy_from_slice(&[0xde, 0x10, 0x06, 0x1b]);
        prom[0x2a..0x2c].copy_from_slice(&0x400u16.to_le_bytes());
        prom[0x30..0x32].copy_from_slice(&1u16.to_le_bytes());
        prom[0x34] = 0x00;
        prom[0x35] = 0x80;
        assert_eq!(
            assemble_prom_image(&prom, &mut out),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        // The same image with the 0x18-byte PCIR length is accepted.
        prom[0x2a..0x2c].copy_from_slice(&0x18u16.to_le_bytes());
        assert_eq!(assemble_prom_image(&prom, &mut out), Ok(512));
    }

    #[test]
    fn assemble_prom_image_rejects_unterminated_chain() {
        let mut prom = std::vec![0u8; 16 * 512];
        for i in 0..16 {
            let b = i * 512;
            prom[b..b + 2].copy_from_slice(&0xaa55u16.to_le_bytes());
            prom[b + 0x18..b + 0x1a].copy_from_slice(&0x20u16.to_le_bytes());
            prom[b + 0x20..b + 0x24].copy_from_slice(b"PCIR");
            prom[b + 0x24..b + 0x28].copy_from_slice(&[0xde, 0x10, 0x06, 0x1b]);
            prom[b + 0x2a..b + 0x2c].copy_from_slice(&0x18u16.to_le_bytes());
            prom[b + 0x30..b + 0x32].copy_from_slice(&1u16.to_le_bytes());
            prom[b + 0x34] = 0x00;
            prom[b + 0x35] = 0x00;
        }
        let mut out = std::vec![0u8; 16 * 512];
        assert_eq!(
            assemble_prom_image(&prom, &mut out),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    #[ignore = "requires a captured GP102 PROM dump"]
    fn gp102_prom_parses_all_pmu_board_groups() {
        let prom = std::fs::read(std::env::var_os("GP102_PROM_ROM").unwrap()).unwrap();
        let mut rom = std::vec![0u8; prom.len()];
        let len = assemble_prom_image(&prom, &mut rom).unwrap();
        let rom = &rom[..len];

        let mut voltage = std::vec![0u8; GROUP_BYTES];
        assert_eq!(serialize_groups(rom, &mut voltage), Ok(()));
        let vid = ThermalVid::from_groups(&voltage).unwrap();
        assert_eq!(vid.readback(0xa0, 0x40), Ok((0x40, 700_000)));

        let domains = super::super::gp107_clock_domains::ClockDomains::from_rom(rom).unwrap();
        let mut buf = std::vec![0u8; super::super::gp107_clock_domains::GROUP_BYTES];
        assert_eq!(domains.serialize_group(&mut buf), Ok(()));

        let vfe = super::super::gp107_clock_vfe::ClockVfe::from_rom(rom).unwrap();
        let programs = super::super::gp107_clock_programs::ClockPrograms::from_rom(rom).unwrap();
        let mut buf = std::vec![0u8; super::super::gp107_clock_programs::GROUP_BYTES];
        assert_eq!(
            programs.serialize_group(
                &domains,
                &vfe,
                super::super::gp107_clock_fll::LUT_POINTS,
                &mut buf
            ),
            Ok(())
        );

        let fuses = super::super::gp107_clock_vin::Fuses {
            revision: 1,
            gpc0: 0x01d3_6917,
            gpc1: 0x0000_988f,
            gpc2: 0x0046_f88f,
            gpc3: 0x0044_98ba,
            gpc4: 0x0042_0890,
            gpc5: 0x0042_5843,
            shared: 0x0044_f87b,
            sram: 0x0043_5986,
        };
        let mut buf = std::vec![0u8; super::super::gp107_clock_vin::GROUP_BYTES];
        assert_eq!(
            super::super::gp107_clock_vin::serialize_group(rom, &fuses, &mut buf),
            Ok(())
        );

        let mut fll = std::vec![0u8; super::super::gp107_clock_fll::GROUP_BYTES];
        assert_eq!(
            super::super::gp107_clock_fll::serialize_group(rom, &domains, &vfe, &mut fll),
            Ok(())
        );
        for id in 3..=8 {
            let scale = super::super::gp107_clock_fll::frequency_scale(
                &fll,
                super::super::gp107_clock_transition::GPC2CLK,
                Some(id),
            )
            .unwrap();
            assert_eq!(scale.coefficient_mhz(48), 1215);
        }

        let mut pts = std::vec![0u8; super::super::gp107_clock_points::GROUP_BYTES];
        assert_eq!(
            super::super::gp107_clock_points::serialize_group(&programs, &domains, &mut pts),
            Ok(())
        );
        let mut status = std::vec![0u8; super::super::gp107_clock_points::STATUS_BYTES];
        assert_eq!(
            super::super::gp107_clock_points::serialize_status(&pts, &mut status),
            Ok(())
        );

        let mut ctrl = std::vec![0u8; super::super::gp107_clock_control::GROUP_BYTES];
        assert_eq!(
            super::super::gp107_clock_control::serialize_group(rom, &domains, &mut ctrl),
            Ok(())
        );

        let vfe = super::super::gp107_clock_vfe::ClockVfe::from_rom(rom).unwrap();
        let mut vars = std::vec![0u8; super::super::gp107_clock_vfe::VARIABLE_GROUP_BYTES];
        let mut eqs = std::vec![0u8; super::super::gp107_clock_vfe::EQUATION_GROUP_BYTES];
        assert_eq!(vfe.serialize_variables(&mut vars), Ok(()));
        assert_eq!(vfe.serialize_equations(&mut eqs), Ok(()));

        let therm = super::super::gp107_clock_thermal::ClockThermal::from_rom(rom).unwrap();
        let mut tdev = std::vec![0u8; super::super::gp107_clock_thermal::DEVICE_GROUP_BYTES];
        let mut tch = std::vec![0u8; super::super::gp107_clock_thermal::CHANNEL_GROUP_BYTES];
        assert_eq!(therm.serialize_devices(&mut tdev), Ok(()));
        assert_eq!(therm.serialize_channels(&mut tch), Ok(()));

        let pstates = super::super::gp107_clock_pstate::ClockPstates::from_rom(rom).unwrap();
        assert_eq!(pstates.initial_id(), 8);
        assert_eq!(pstates.highest_target(), 3);
        let boost = pstates.boost_clock(0).unwrap();
        assert_eq!(boost.pstate_id, 0);
        assert_eq!(boost.frequency_mhz, 2961);
        let turbo = pstates.turbo_boost_clock(0).unwrap();
        assert_eq!(turbo.pstate_id, 0);
        assert_eq!(turbo.frequency_mhz, 3164);
    }

    #[test]
    fn thermal_vid_from_groups_validates_rail_header_and_device_membership() {
        let mut groups = std::vec![0u8; GROUP_BYTES];
        groups[..3].copy_from_slice(&[1, 0xff, CLASS_DEVICE]);
        groups[4..6].copy_from_slice(&1u16.to_le_bytes());
        groups[8..12].copy_from_slice(&1u32.to_le_bytes());
        groups[DEVICE_GROUP_BYTES..DEVICE_GROUP_BYTES + 3].copy_from_slice(&[1, 0xff, CLASS_RAIL]);
        groups[DEVICE_GROUP_BYTES + 4..DEVICE_GROUP_BYTES + 6].copy_from_slice(&1u16.to_le_bytes());
        groups[DEVICE_GROUP_BYTES + 8..DEVICE_GROUP_BYTES + 12]
            .copy_from_slice(&1u32.to_le_bytes());
        groups[DEVICE_GROUP_BYTES + 0x20 + 0x10] = 0;
        groups[DEVICE_GROUP_BYTES + 0x20] = 2;
        groups[DEVICE_GROUP_BYTES + 0x20 + 0x3d] = 1;
        groups[DEVICE_GROUP_BYTES + 0x20 + 0x18..DEVICE_GROUP_BYTES + 0x20 + 0x1c]
            .copy_from_slice(&1u32.to_le_bytes());
        let row = &mut groups[DEVICES_OFFSET..DEVICES_OFFSET + DEVICE_BYTES];
        row[0] = 3;
        row[0x08..0x0c].copy_from_slice(&64u32.to_le_bytes());
        row[0x0c..0x10].copy_from_slice(&600_000u32.to_le_bytes());
        row[0x10..0x14].copy_from_slice(&1_250_000u32.to_le_bytes());
        row[0x1c..0x20].copy_from_slice(&160u32.to_le_bytes());
        row[0x20..0x24].copy_from_slice(&600_000u32.to_le_bytes());
        row[0x24..0x28].copy_from_slice(&625_000u32.to_le_bytes());
        row[0x28..0x2c].copy_from_slice(&4u32.to_le_bytes());

        assert!(ThermalVid::from_groups(&groups).is_ok());

        let mut disabled_dev = groups.clone();
        disabled_dev[8..12].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            ThermalVid::from_groups(&disabled_dev).err(),
            Some(NvStatus::INVALID_ARGUMENT)
        );

        let mut oob_slot = groups.clone();
        oob_slot[4..6].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(
            ThermalVid::from_groups(&oob_slot).err(),
            Some(NvStatus::INVALID_ARGUMENT)
        );

        let mut bad_rail = groups.clone();
        bad_rail[DEVICE_GROUP_BYTES + 2] = 0;
        assert_eq!(
            ThermalVid::from_groups(&bad_rail).err(),
            Some(NvStatus::INVALID_ARGUMENT)
        );

        let mut unattached = groups.clone();
        unattached[DEVICE_GROUP_BYTES + 0x20 + 0x18..DEVICE_GROUP_BYTES + 0x20 + 0x1c]
            .copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            ThermalVid::from_groups(&unattached).err(),
            Some(NvStatus::INVALID_ARGUMENT)
        );

        let mut zero_step = groups.clone();
        zero_step[DEVICES_OFFSET + 0x1c..DEVICES_OFFSET + 0x20]
            .copy_from_slice(&160u32.to_le_bytes());
        zero_step[DEVICES_OFFSET + 0x24..DEVICES_OFFSET + 0x28]
            .copy_from_slice(&100u32.to_le_bytes());
        assert_eq!(
            ThermalVid::from_groups(&zero_step).err(),
            Some(NvStatus::INVALID_ARGUMENT)
        );

        let mut disabled_rail = groups.clone();
        disabled_rail[DEVICE_GROUP_BYTES + 8..DEVICE_GROUP_BYTES + 12]
            .copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            ThermalVid::from_groups(&disabled_rail).err(),
            Some(NvStatus::INVALID_ARGUMENT)
        );
        // Public live VID decoder must also reject zero scale and sub-1 uV/step calibration.
        assert_eq!(decode_vid_uv(160, 800_000, 0, 160, 64), None);
        assert_eq!(decode_vid_uv(160, 800_000, 100, 160, 64), None);
        // Valid calibrated voltages above 1.2 V (stock VF points reach 1_243_750 uV) and
        // below 0.5 V must decode cleanly instead of being clipped.
        assert_eq!(
            decode_vid_uv(160, 300_000, 1_000_000, 160, 151),
            Some(1_243_750)
        );
        assert_eq!(
            decode_vid_uv(160, 300_000, 1_000_000, 160, 24),
            Some(450_000)
        );
        // Clearing rail object type or domain fails closed even with valid masks & device references.
        let mut zero_type = groups.clone();
        zero_type[DEVICE_GROUP_BYTES + 0x20] = 0;
        assert_eq!(
            ThermalVid::from_groups(&zero_type).err(),
            Some(NvStatus::NOT_SUPPORTED)
        );
        let mut bad_domain = groups.clone();
        bad_domain[DEVICE_GROUP_BYTES + 0x20 + 0x3d] = 0;
        assert_eq!(
            ThermalVid::from_groups(&bad_domain).err(),
            Some(NvStatus::NOT_SUPPORTED)
        );
        // Oversized E32 slot count (> 32) on either rail or device group fails closed independently.
        let mut bad_rail_slots = groups.clone();
        bad_rail_slots[DEVICE_GROUP_BYTES + 4..DEVICE_GROUP_BYTES + 6]
            .copy_from_slice(&33u16.to_le_bytes());
        assert_eq!(
            ThermalVid::from_groups(&bad_rail_slots).err(),
            Some(NvStatus::INVALID_ARGUMENT)
        );
        let mut bad_dev_slots = groups.clone();
        bad_dev_slots[4..6].copy_from_slice(&33u16.to_le_bytes());
        assert_eq!(
            ThermalVid::from_groups(&bad_dev_slots).err(),
            Some(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn assemble_prom_image_accepts_22_byte_pcir_at_end_of_512_byte_image() {
        let mut prom = [0u8; 0x200];
        prom[0..2].copy_from_slice(&[0x55, 0xaa]);
        let pcir: usize = 0x1ea; // 0x200 - 0x16 (22 bytes)
        prom[0x18..0x1a].copy_from_slice(&(pcir as u16).to_le_bytes());
        prom[pcir..pcir + 4].copy_from_slice(b"PCIR");
        prom[pcir + 4..pcir + 6].copy_from_slice(&[0xde, 0x10]);
        prom[pcir + 0x0a..pcir + 0x0c].copy_from_slice(&0x16u16.to_le_bytes());
        prom[pcir + 0x10..pcir + 0x12].copy_from_slice(&1u16.to_le_bytes()); // 1 * 512B
        prom[pcir + 0x14] = 0x00; // x86 image 0
        prom[pcir + 0x15] = 0x80; // last image

        let mut out = [0u8; 0x200];
        assert_eq!(assemble_prom_image(&prom, &mut out), Ok(0x200));
        assert_eq!(&out[..], &prom[..]);
    }

    #[test]
    fn round_up_uv_clamps_to_base_uv_when_min_uv_is_below_base_uv() {
        let reg = test_rom::synthetic_thermal_vid(120, 500_000, 1_200_000, 600_000, 600_000);
        assert_eq!(reg.round_up_uv(550_000), Ok(600_000));
        assert_eq!(reg.round_up_uv(600_000), Ok(600_000));
        assert_eq!(reg.round_up_uv(601_000), Ok(605_000));
    }
}
