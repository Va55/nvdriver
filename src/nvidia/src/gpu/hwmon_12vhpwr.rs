//! Pure `no_std` 12VHPWR / 12V-2x6 per-pin current/voltage guard and PMGR multi-rail codec.
//!
//! Two hardware-safe sources for `/sys/class/hwmon` `curr1..6` and `in1..6` channels:
//! 1. **PMGR multi-rail telemetry** (zero extra GSP-RM RPCs): decodes electrical shunt channels
//!    `(currmA, voltuV)` directly from the `0x2080_a612` (`PMGR_PWR_MONITOR_GET_INFO`, 11680 B)
//!    and `0x2080_a613` (`PMGR_PWR_MONITOR_GET_STATUS`, 16916 B) replies already issued by hwmon.
//! 2. **Opt-in 6-pin 12V-2x6 monitor (`IT8915FN`)** (`hwmon_12vhpwr_pins=1` allowlisted boards,
//!    or `2` force-probe): reads 24 bytes (`0x80..=0x97`) at 7-bit I2C address `0x2b` strictly
//!    through GSP-RM's `NV40_I2C` (`0x402c`) FINN-serialized `0x402c_0105` (`I2C_BUFFER_RW`)
//!    control so host code never races GSP-RM's internal PMGR I2C controller lock.

use crate::le::{get, idx, set};

/// Maximum number of per-pin / per-rail current & voltage channels exposed to `hwmon`.
pub const PIN_COUNT: usize = 6;

/// `HwmonSample::pin_source` values.
pub const PIN_SOURCE_NONE: u8 = 0;
pub const PIN_SOURCE_PMGR_RAIL: u8 = 1;
pub const PIN_SOURCE_12VHPWR_PIN: u8 = 2;

/// `HwmonSample::pin_guard_flags` bits.
pub const PIN_GUARD_OVERCURRENT: u8 = 1 << 0;
pub const PIN_GUARD_IMBALANCE: u8 = 1 << 1;

/// Per-pin 12V-2x6 / 12VHPWR electrical specification ceiling (`9.5 A` = `9500 mA`).
pub const PIN_CURR_CRIT_MA: u32 = 9_500;
/// Pin current imbalance warning spread (`3.0 A` = `3000 mA`) when loaded (`max >= 4000 mA`).
pub const PIN_CURR_IMBALANCE_WARN_MA: u32 = 3_000;
/// Minimum peak pin current before flagging imbalance (`4.0 A`, avoids idle noise warnings).
pub const PIN_CURR_IMBALANCE_LOAD_MIN_MA: u32 = 4_000;

/// `NV40_I2C` class allocated as a child of `SubDevice` (`0x2080`) on GSP-RM.
pub const CLASS_NV40_I2C: u32 = 0x402c;
/// `NV402C_CTRL_CMD_I2C_GET_PORT_INFO` (16 B flat, unserialized).
pub const CMD_I2C_GET_PORT_INFO: u32 = 0x402c_0101;
pub const LEN_I2C_GET_PORT_INFO: usize = 16;
/// `NV402C_CTRL_CMD_I2C_TRANSACTION` (FINN-serialized over GSP-RM `RM_CONTROL`).
pub const CMD_I2C_TRANSACTION: u32 = 0x402c_0105;
/// `rpc_gsp_rm_control_v03_00.flags` bit 1 (`SERIALIZED`, verified in 580.178.04 GSP RM-control RPC header at `+0x14`).
pub const RM_CONTROL_FLAG_SERIALIZED: u32 = 0x2;

/// `NV402C_CTRL_I2C_TRANSACTION_TYPE_I2C_BUFFER_RW` (verified in `rm_i2c_transfer` `0x113a66`).
pub const I2C_TRANS_TYPE_BUFFER_RW: u32 = 3;

/// `IT8915FN` 6-pin 12V-2x6 monitor I2C parameters (ASUS ROG Astral RTX 5080 / 5090).
pub const IT8915FN_I2C_ADDR_7BIT: u8 = 0x2b;
pub const IT8915FN_REG_BASE: u8 = 0x80;
pub const IT8915FN_DATA_LEN: usize = 24;

/// Exact FINN header size (32 B: `version`, `size`, `interface`, `message` as four LE `u64`s).
pub const FINN_HEADER_BYTES: usize = 32;
/// Exact FINN serialized wire size for a 24-byte `0x402c_0105` `I2C_BUFFER_RW` transaction:
/// 32 B header + ceil((93 + 79 + 24 * 9) / 64) * 8 = 32 + 56 = 88 B.
pub const FINN_I2C_BUFFER_24_BYTES: usize = 88;
const FINN_IFACE_NV402C_01: u64 = 0x0040_2c01;
const FINN_MSG_I2C_TRANSACTION: u64 = 0x05;

/// `0x2080_a612` (`PMGR_PWR_MONITOR_GET_INFO`) per-channel descriptor layout (verified against
/// captured 580 hardware replies in `rmapi/nvml_ctrl.rs`).
const PWR_MON_INFO_CHANNELS_OFF: usize = 0x001c;
const PWR_MON_INFO_CHANNEL_STRIDE: usize = 316;
/// `NV2080_CTRL_PMGR_PWR_CHANNEL_TYPE_SUMMATION` (`0x01`, power-only aggregate without shunt V/I).
const PWR_CH_TYPE_SUMMATION: u8 = 0x01;
/// `NV2080_CTRL_PMGR_PWR_RAIL_INPUT_*` values (`0xe0..=0xff`: 12VHPWR, 8-pin, PEX12V, board input).
const PWR_RAIL_INPUT_MIN: u8 = 0xe0;

/// `0x2080_a613` (`PMGR_PWR_MONITOR_GET_STATUS`) per-channel tuple layout.
const PWR_MON_STATUS_CHANNELS_OFF: usize = 0x000c;
const PWR_MON_STATUS_CHANNEL_STRIDE: usize = 0x0204;
const PWR_MON_STATUS_CURR_MA_OFF: usize = 0x08;
const PWR_MON_STATUS_VOLT_UV_OFF: usize = 0x0c;

/// Sanity caps rejecting uninitialized/corrupt PMGR or I2C words before publishing to `hwmon`.
const PMGR_MAX_CURR_MA: u32 = 500_000;
const PMGR_MAX_VOLT_UV: u32 = 30_000_000;
const IT8915FN_MIN_VOLT_MV: u32 = 5_000;
const IT8915FN_MAX_VOLT_MV: u32 = 16_000;
const IT8915FN_MAX_CURR_MA: u32 = 25_000;

/// Discovered PMGR power-monitor channel indices mapped onto `hwmon` slots `0..6`.
/// Valid all-zero (`count == 0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PwrRailChannelMap {
    pub channels: [u8; PIN_COUNT],
    /// Slots bound so far, including temporarily absent rails.
    pub count: u8,
    descriptors: [u16; PIN_COUNT],
    confirmed: u8,
}

impl PwrRailChannelMap {
    pub const fn is_empty(&self) -> bool {
        self.confirmed == 0
    }

    /// Keep existing slots and append newly advertised shunts to unused slots.
    /// Only refresh bindings that match the latest complete R580 GET_INFO.
    pub fn rediscovered(mut self, buf: &[u8]) -> Option<(u32, Self)> {
        use super::hwmon_telemetry as ht;
        if buf.len() != ht::LEN_PMGR_PWR_MONITOR_GET_INFO {
            return None;
        }
        let mask = ht::parse_pwr_monitor_info(buf).unwrap_or(0);
        let mut unbound = mask;
        self.confirmed = 0;
        for i in 0..usize::from(self.count).min(PIN_COUNT) {
            let ch = self.channels[i];
            if shunt_descriptor(buf, mask, ch) == Some(self.descriptors[i]) {
                self.confirmed |= 1 << i;
            }
            // A changed descriptor must not gain a second slot for this channel.
            unbound &= !1u32.checked_shl(u32::from(ch)).unwrap_or(0);
        }
        append_unbound_shunts(&mut self, buf, unbound);
        Some((mask, self))
    }
}

/// Decoded per-pin or per-rail current/voltage snapshot ready to publish into `HwmonSample`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PinTelemetrySnapshot {
    pub valid_mask: u8,
    pub source: u8,
    pub guard_flags: u8,
    pub curr_ma: [u32; PIN_COUNT],
    pub volt_mv: [u32; PIN_COUNT],
}

/// Allowlisted board metadata for dedicated 12V-2x6 per-pin I2C monitors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinBoardProfile {
    pub i2c_addr_7bit: u8,
    pub reg_base: u8,
}

/// Known PCI device + subsystem IDs equipped with the `IT8915FN` 6-pin 12V-2x6 monitor
/// (ASUS ROG Astral RTX 5090 / RTX 5080 family).
const PCI_DEV_GB202_RTX5090: u16 = 0x2b85;
const PCI_DEV_GB203_RTX5080: u16 = 0x2c02;
const SUBSYS_VENDOR_ASUS: u16 = 0x1043;
const ASUS_ASTRAL_BOARDS: [(u16, u16); 8] = [
    (PCI_DEV_GB202_RTX5090, 0x89d9), // ROG Astral GeForce RTX 5090
    (PCI_DEV_GB202_RTX5090, 0x89da), // ROG Astral GeForce RTX 5090 OC
    (PCI_DEV_GB202_RTX5090, 0x89db), // ROG Astral LC GeForce RTX 5090
    (PCI_DEV_GB202_RTX5090, 0x89dc), // ROG Astral LC GeForce RTX 5090 OC
    (PCI_DEV_GB203_RTX5080, 0x89e2), // ROG Astral GeForce RTX 5080
    (PCI_DEV_GB203_RTX5080, 0x89e3), // ROG Astral GeForce RTX 5080 OC
    (PCI_DEV_GB203_RTX5080, 0x89e4), // ROG Astral GeForce RTX 5080 White
    (PCI_DEV_GB203_RTX5080, 0x89e5), // ROG Astral GeForce RTX 5080 White OC
];

/// Returns the 12V-2x6 monitor profile if `(pci_device, subsys_vendor, subsys_device)` matches
/// an exact allowlisted board tuple. Callers using `hwmon_12vhpwr_pins=2` (explicit force-probe)
/// may supply [`IT8915FN_I2C_ADDR_7BIT`] / [`IT8915FN_REG_BASE`] directly.
pub const fn lookup_12vhpwr_board(
    pci_device: u16,
    subsys_vendor: u16,
    subsys_device: u16,
) -> Option<PinBoardProfile> {
    if subsys_vendor != SUBSYS_VENDOR_ASUS {
        return None;
    }
    let mut i = 0;
    while i < ASUS_ASTRAL_BOARDS.len() {
        let (dev, sdev) = ASUS_ASTRAL_BOARDS[i];
        if dev == pci_device && sdev == subsys_device {
            return Some(PinBoardProfile {
                i2c_addr_7bit: IT8915FN_I2C_ADDR_7BIT,
                reg_base: IT8915FN_REG_BASE,
            });
        }
        i += 1;
    }
    None
}

/// Evaluates overcurrent (`>= 9500 mA`) and load imbalance (`max - min >= 3000 mA` when
/// `max >= 4000 mA`) across all valid pins of a 12VHPWR / 12V-2x6 snapshot.
///
/// Only applies to [`PIN_SOURCE_12VHPWR_PIN`]; multi-rail PMGR channels mix heterogeneous rails
/// (e.g. 12 V input vs 0.75 V NVVDD core current) and are not subject to per-pin imbalance checks.
pub fn evaluate_pin_guard(snap: &PinTelemetrySnapshot) -> u8 {
    if snap.source != PIN_SOURCE_12VHPWR_PIN {
        return 0;
    }
    let mut flags = 0u8;
    let mut min_ma = u32::MAX;
    let mut max_ma = 0u32;
    let mut valid_count = 0u8;
    let mut i = 0usize;
    while i < PIN_COUNT {
        if (snap.valid_mask & (1u8 << i)) != 0 {
            let ma = snap.curr_ma[i];
            if ma >= PIN_CURR_CRIT_MA {
                flags |= PIN_GUARD_OVERCURRENT;
            }
            if ma < min_ma {
                min_ma = ma;
            }
            if ma > max_ma {
                max_ma = ma;
            }
            valid_count += 1;
        }
        i += 1;
    }
    if valid_count >= 2
        && max_ma >= PIN_CURR_IMBALANCE_LOAD_MIN_MA
        && max_ma.saturating_sub(min_ma) >= PIN_CURR_IMBALANCE_WARN_MA
    {
        flags |= PIN_GUARD_IMBALANCE;
    }
    flags
}

/// The low byte is the channel type and the high byte is the power rail.
fn shunt_descriptor(buf: &[u8], mask: u32, ch: u8) -> Option<u16> {
    if !super::gv100_pmu_tables::e32_contains(mask, ch) {
        return None;
    }
    let off = PWR_MON_INFO_CHANNELS_OFF + usize::from(ch) * PWR_MON_INFO_CHANNEL_STRIDE;
    let descriptor = get::u16(buf, off)?;
    (!matches!(descriptor as u8, 0 | PWR_CH_TYPE_SUMMATION)).then_some(descriptor)
}

/// Parses up to 6 electrical sensor channels from a `0x2080_a612` (`PMGR_PWR_MONITOR_GET_INFO`)
/// reply. Prefers input power rails (`pwrRail >= 0xe0`, e.g. 12VHPWR / 8-pin / PEX12V / total
/// board input) with real electrical sensors (`type != 0 && type != SUMMATION`), then fills
/// remaining slots with other non-summation sensor channels (e.g. `OUTPUT_NVVDD` / `FBVDDQ`).
pub fn parse_pwr_monitor_rail_channels(buf: &[u8]) -> PwrRailChannelMap {
    let mut map = PwrRailChannelMap::default();
    if let Some(mask) = super::hwmon_telemetry::parse_pwr_monitor_info(buf) {
        append_unbound_shunts(&mut map, buf, mask);
    }
    map
}

fn append_unbound_shunts(map: &mut PwrRailChannelMap, buf: &[u8], mask: u32) {
    // Pass 1: input 12V / external / board-input electrical sensors.
    // Pass 2: remaining non-summation electrical sensors (e.g. NVVDD / FBVDDQ).
    let mut pass = 0u8;
    while mask != 0 && pass < 2 && usize::from(map.count) < PIN_COUNT {
        let mut ch = 0u8;
        while ch < 32 && usize::from(map.count) < PIN_COUNT {
            if let Some(descriptor) = shunt_descriptor(buf, mask, ch) {
                let is_input = (descriptor >> 8) as u8 >= PWR_RAIL_INPUT_MIN;
                if is_input == (pass == 0) {
                    let i = usize::from(map.count);
                    map.channels[i] = ch;
                    map.descriptors[i] = descriptor;
                    map.confirmed |= 1 << i;
                    map.count += 1;
                }
            }
            ch += 1;
        }
        pass += 1;
    }
}

/// Decodes multi-rail currents (mA) and voltages (mV) from a `0x2080_a613`
/// (`PMGR_PWR_MONITOR_GET_STATUS`) reply using channels discovered by
/// [`parse_pwr_monitor_rail_channels`].
pub fn decode_pwr_monitor_rail_status(buf: &[u8], map: &PwrRailChannelMap) -> PinTelemetrySnapshot {
    let mut snap = PinTelemetrySnapshot::default();
    if map.is_empty() {
        return snap;
    }
    let Some(reply_mask) = get::u32(buf, 0x04) else {
        return snap;
    };
    let n = usize::from(map.count).min(PIN_COUNT);
    let mut i = 0usize;
    while i < n {
        let ch = map.channels[i];
        // The header can supply board power without selecting any rail.
        // Only refresh a shunt from its selected status record.
        if map.confirmed & (1 << i) != 0 && super::gv100_pmu_tables::e32_contains(reply_mask, ch) {
            let base =
                PWR_MON_STATUS_CHANNELS_OFF + usize::from(ch) * PWR_MON_STATUS_CHANNEL_STRIDE;
            if let (Some(curr_ma), Some(volt_uv)) = (
                get::u32(buf, base + PWR_MON_STATUS_CURR_MA_OFF),
                get::u32(buf, base + PWR_MON_STATUS_VOLT_UV_OFF),
            ) {
                if curr_ma <= PMGR_MAX_CURR_MA
                    && volt_uv <= PMGR_MAX_VOLT_UV
                    && (curr_ma > 0 || volt_uv >= 1_000)
                {
                    snap.curr_ma[i] = curr_ma;
                    snap.volt_mv[i] = volt_uv / 1_000;
                    snap.valid_mask |= 1u8 << i;
                }
            }
        }
        i += 1;
    }
    if snap.valid_mask != 0 {
        snap.source = PIN_SOURCE_PMGR_RAIL;
    }
    snap
}

/// Decodes a 24-byte `IT8915FN` register frame (`0x80..=0x97`) into 6 per-pin `(mA, mV)` pairs.
///
/// Each 4-byte block holds big-endian `(u16 mV, u16 mA)` in reverse physical pin order
/// (`0x80..0x83` = pin 6 down to `0x94..0x97` = pin 1). Preserves fault readings on individual
/// pins (such as a `0 mV` open contact or `> 25,000 mA` severe overcurrent) so the pin guard
/// alerts instead of silencing the frame, while rejecting I2C bus-error garbage (any `0xffff`
/// word, voltage `> 20,000 mV`, or zero pins with live 12V-2x6 rail voltage `5000..=16000 mV`).
pub fn decode_it8915fn_pins(raw: &[u8]) -> Option<PinTelemetrySnapshot> {
    if raw.len() < IT8915FN_DATA_LEN {
        return None;
    }
    let mut snap = PinTelemetrySnapshot {
        valid_mask: 0x3f,
        source: PIN_SOURCE_12VHPWR_PIN,
        guard_flags: 0,
        curr_ma: [0; PIN_COUNT],
        volt_mv: [0; PIN_COUNT],
    };
    let mut live_rail_pins = 0u8;
    let mut block = 0usize;
    while block < PIN_COUNT {
        let off = block * 4;
        let mv = (u32::from(raw[off]) << 8) | u32::from(raw[off + 1]);
        let ma = (u32::from(raw[off + 2]) << 8) | u32::from(raw[off + 3]);
        if mv == 0xffff || ma == 0xffff || mv > 20_000 {
            return None;
        }
        if (IT8915FN_MIN_VOLT_MV..=IT8915FN_MAX_VOLT_MV).contains(&mv) {
            live_rail_pins += 1;
        }
        let pin_idx = (PIN_COUNT - 1) - block;
        snap.volt_mv[pin_idx] = mv;
        snap.curr_ma[pin_idx] = ma;
        block += 1;
    }
    if live_rail_pins == 0 {
        return None;
    }
    snap.guard_flags = evaluate_pin_guard(&snap);
    Some(snap)
}

/// Minimum number of pins in a 6-pin `IT8915FN` frame that must sit within nominal healthy
/// 12V-2x6 bounds (`5000..=16000 mV`, `0..=25000 mA`) to identify the monitor during discovery,
/// protecting against unrelated I2C slaves while still identifying and publishing real single- or
/// dual-pin faults (e.g., an open `0 mV` contact or `> 25 A` overcurrent pin).
const IT8915FN_PROBE_MIN_NOMINAL_PINS: u8 = 4;

/// Returns `true` when a decoded `IT8915FN` snapshot unambiguously identifies a 6-pin 12V-2x6
/// monitor (at least 4 of 6 pins within nominal `5000..=16000 mV` and `0..=25000 mA`), rejecting
/// unrelated I2C slaves while still binding real monitors reporting 1–2 faulted pins (e.g., an
/// open `0 mV` contact, sagging pin voltage, or `> 25 A` severe overcurrent).
pub fn is_it8915fn_monitor_probe(snap: &PinTelemetrySnapshot) -> bool {
    let mut nominal = 0u8;
    let mut i = 0usize;
    while i < PIN_COUNT {
        if (IT8915FN_MIN_VOLT_MV..=IT8915FN_MAX_VOLT_MV).contains(&snap.volt_mv[i])
            && snap.curr_ma[i] <= IT8915FN_MAX_CURR_MA
        {
            nominal += 1;
        }
        i += 1;
    }
    nominal >= IT8915FN_PROBE_MIN_NOMINAL_PINS
}

/// Probe validator used during initial I2C bus discovery: separates monitor identification from
/// all-pin health so unrelated I2C slaves are rejected while real monitors reporting a single- or
/// dual-pin electrical fault (open `0 mV` contact or `> 25 A` overcurrent) still bind and alert.
pub fn probe_it8915fn_pins(raw: &[u8]) -> bool {
    decode_it8915fn_pins(raw).is_some_and(|snap| is_it8915fn_monitor_probe(&snap))
}

/// Parses usable logical I2C ports from a 16-byte `0x402c_0101` (`I2C_GET_PORT_INFO`) reply.
///
/// Matches `RmI2cAddGpuPorts` (`nv-kernel.o_binary` `0x113e8a`): port `i` (`0..16`) is usable
/// when `(buf[i] & 0x11) == 0x11` (implemented and external/general-purpose accessible).
pub fn parse_i2c_usable_port_mask(buf: &[u8]) -> u16 {
    if buf.len() < LEN_I2C_GET_PORT_INFO {
        return 0;
    }
    let mut mask = 0u16;
    let mut i = 0usize;
    while i < LEN_I2C_GET_PORT_INFO {
        if (buf[i] & 0x11) == 0x11 {
            mask |= 1u16 << i;
        }
        i += 1;
    }
    mask
}

/// Little-endian bit-stream writer matching NVIDIA's `finn_write_buffer` (`0x1367f0`).
struct FinnBitWriter<'a> {
    out: &'a mut [u8],
    word_off: usize,
    acc: u64,
    used_bits: u8,
}

impl<'a> FinnBitWriter<'a> {
    fn new(out: &'a mut [u8]) -> Self {
        Self {
            out,
            word_off: FINN_HEADER_BYTES,
            acc: 0,
            used_bits: 0,
        }
    }

    fn write_bits(&mut self, value: u64, bits: u8) -> bool {
        if bits == 0 || bits > 64 {
            return false;
        }
        let masked = if bits == 64 {
            value
        } else {
            value & ((1u64 << bits) - 1)
        };
        let avail = 64 - self.used_bits;
        if bits < avail {
            self.acc |= masked << self.used_bits;
            self.used_bits += bits;
            return self.word_off + 8 <= self.out.len();
        }
        self.acc |= masked << self.used_bits;
        if self.word_off + 8 > self.out.len() {
            return false;
        }
        set::u64(self.out, self.word_off, self.acc);
        self.word_off += 8;
        let rem = bits - avail;
        self.acc = if rem > 0 { masked >> avail } else { 0 };
        self.used_bits = rem;
        true
    }

    fn write_present(&mut self, value: u64, bits: u8) -> bool {
        self.write_bits(1, 1) && self.write_bits(value, bits)
    }

    fn finish(mut self) -> Option<usize> {
        if self.used_bits > 0 {
            if self.word_off + 8 > self.out.len() {
                return None;
            }
            set::u64(self.out, self.word_off, self.acc);
            self.word_off += 8;
        }
        Some(self.word_off)
    }
}

/// Little-endian bit-stream reader matching NVIDIA's `finn_read_buffer` (`0x136750`).
struct FinnBitReader<'a> {
    buf: &'a [u8],
    word_off: usize,
    cur: u64,
    avail_bits: u8,
}

impl<'a> FinnBitReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self {
            buf,
            word_off: FINN_HEADER_BYTES,
            cur: 0,
            avail_bits: 0,
        }
    }

    fn read_bits(&mut self, bits: u8) -> Option<u64> {
        if bits == 0 || bits > 64 {
            return None;
        }
        let mut out = 0u64;
        let mut out_shift = 0u8;
        let mut left = bits;
        while left > 0 {
            if self.avail_bits == 0 {
                self.cur = get::u64(self.buf, self.word_off)?;
                self.word_off += 8;
                self.avail_bits = 64;
            }
            let take = left.min(self.avail_bits);
            let chunk = if take == 64 {
                self.cur
            } else {
                self.cur & ((1u64 << take) - 1)
            };
            out |= chunk << out_shift;
            self.cur = if take == 64 { 0 } else { self.cur >> take };
            self.avail_bits -= take;
            out_shift += take;
            left -= take;
        }
        Some(out)
    }

    fn read_present(&mut self, bits: u8) -> Option<u64> {
        if self.read_bits(1)? == 0 {
            return None;
        }
        self.read_bits(bits)
    }
}

/// Returns the exact FINN serialized payload size (multiple of 8 bytes) for a `0x402c_0105`
/// `I2C_BUFFER_RW` transaction of `data_len` bytes.
pub const fn finn_i2c_buffer_rw_size(data_len: usize) -> usize {
    // Common header bits (93) + union transType=3 header bits (79) + 9 bits per payload byte.
    let total_bits = 93 + 79 + data_len * 9;
    let words = total_bits.div_ceil(64);
    FINN_HEADER_BYTES + words * 8
}

/// Encodes a FINN-serialized `0x402c_0105` (`NV402C_CTRL_CMD_I2C_TRANSACTION`,
/// `transType = I2C_BUFFER_RW`) read request for `data_len` bytes starting at register `reg` on
/// 7-bit address `addr_7bit` via logical port `port_id`.
///
/// Exact bitstream verified against `finnSerializeInternal_FINN_RM_API` (`0x1392d0`),
/// `finnSerializeRoot_FINN_RM_API` (`0x137980..0x137a96`), and
/// `finnSerializeUnion_NV402C_CTRL_I2C_TRANSACTION_DATA` (`0x137070..0x1371b0`).
pub fn encode_i2c_buffer_read_finn(
    port_id: u8,
    addr_7bit: u8,
    reg: u8,
    data_len: usize,
    out: &mut [u8],
) -> Option<usize> {
    if data_len == 0 || data_len > 64 {
        return None;
    }
    let needed = finn_i2c_buffer_rw_size(data_len);
    if out.len() < needed {
        return None;
    }
    idx::zero(&mut out[..needed]);
    set::u64(out, 0x00, 0);
    set::u64(out, 0x08, needed as u64);
    set::u64(out, 0x10, FINN_IFACE_NV402C_01);
    set::u64(out, 0x18, FINN_MSG_I2C_TRANSACTION);

    let mut w = FinnBitWriter::new(&mut out[..needed]);
    // Top-level NV402C_CTRL_I2C_TRANSACTION_PARAMS fields.
    if !w.write_present(u64::from(port_id), 8)
        || !w.write_present(0, 32) // flags = 0
        || !w.write_present(u64::from(addr_7bit) << 1, 16) // 8-bit shifted deviceAddress
        || !w.write_present(u64::from(I2C_TRANS_TYPE_BUFFER_RW), 32)
        || !w.write_bits(1, 1) // transData union present
        || !w.write_bits(1, 1) // i2cBufferData variant present
        || !w.write_present(0, 1) // bWrite = 0 (read)
        || !w.write_present(0, 32) // transFlags = 0
        || !w.write_present(u64::from(reg), 8) // registerAddress
        || !w.write_present(data_len as u64, 32) // messageLength
        || !w.write_bits(1, 1)
    // pMessage != NULL
    {
        return None;
    }
    let mut i = 0usize;
    while i < data_len {
        if !w.write_present(0, 8) {
            return None;
        }
        i += 1;
    }
    let written = w.finish()?;
    if written != needed {
        return None;
    }
    set::u64(out, 0x08, written as u64);
    Some(written)
}

/// Decodes the returned payload bytes from a FINN-serialized `0x402c_0105` `I2C_BUFFER_RW` reply.
///
/// Exact bitstream verified against `finnDeserializeInternal_FINN_RM_API` (`0x1395b8..0x1396bb`,
/// `0x13b79a..0x13b8c3`). Returns the number of bytes written to `out`.
pub fn decode_i2c_buffer_read_finn(buf: &[u8], out: &mut [u8]) -> Option<usize> {
    if buf.len() < FINN_HEADER_BYTES {
        return None;
    }
    let version = get::u64(buf, 0x00)?;
    let size = get::u64(buf, 0x08)? as usize;
    let iface = get::u64(buf, 0x10)?;
    let msg = get::u64(buf, 0x18)?;
    if version != 0
        || size < FINN_HEADER_BYTES
        || size > buf.len()
        || iface != FINN_IFACE_NV402C_01
        || msg != FINN_MSG_I2C_TRANSACTION
    {
        return None;
    }
    let mut r = FinnBitReader::new(&buf[..size]);
    let _port_id = r.read_present(8)?;
    let _flags = r.read_present(32)?;
    let _dev_addr = r.read_present(16)?;
    let trans_type = r.read_present(32)? as u32;
    if trans_type != I2C_TRANS_TYPE_BUFFER_RW {
        return None;
    }
    if r.read_bits(1)? == 0 || r.read_bits(1)? == 0 {
        return None;
    }
    let _b_write = r.read_present(1)?;
    let _trans_flags = r.read_present(32)?;
    let _reg = r.read_present(8)?;
    let msg_len = r.read_present(32)? as usize;
    if msg_len == 0 || msg_len > out.len() {
        return None;
    }
    if r.read_bits(1)? == 0 {
        return None;
    }
    let mut i = 0usize;
    while i < msg_len {
        out[i] = r.read_present(8)? as u8;
        i += 1;
    }
    Some(msg_len)
}

#[cfg(test)]
#[path = "power_provenance_tests.rs"]
mod power_provenance;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rmapi::nvml_ctrl;
    use nv_rs_abi::NvStatus;

    #[test]
    fn parses_captured_580_pmgr_rails_and_decodes_current_voltage() {
        use crate::gpu::hwmon_telemetry as ht;

        let mut info = [0u8; 11_680];
        assert_eq!(nvml_ctrl::pmgr_pwr_monitor_info(&mut info), NvStatus(0));
        let map = parse_pwr_monitor_rail_channels(&info);
        // Channel 0 is INPUT_TOTAL_BOARD_POWER (0xf5, type=0x03);
        // Channel 1 is OUTPUT_NVVDD (0x01, type=0x03);
        // Channel 7 is SUMMATION (0xf1, type=0x01) -> skipped as non-shunt summation.
        assert_eq!(map.count, 2);
        assert_eq!(map.channels[0], 0);
        assert_eq!(map.channels[1], 1);

        let mut status = [0u8; 16_916];
        assert_eq!(
            nvml_ctrl::pmgr_pwr_monitor_status_with_mw(39_500, &mut status),
            NvStatus(0)
        );
        let snap = decode_pwr_monitor_rail_status(&status, &map);
        assert_eq!(snap.source, PIN_SOURCE_PMGR_RAIL);
        assert_eq!(snap.valid_mask, 0b11);
        assert_eq!(snap.guard_flags, 0);
        // Captured hardware values: ch0 = 0x0c8a (3210 mA) @ 0xbb8000 (12288 mV);
        // ch1 = 0xbfc8 (49096 mA) @ 0x0b71b0 (750 mV).
        assert_eq!(snap.curr_ma[0], 3_210);
        assert_eq!(snap.volt_mv[0], 12_288);
        assert_eq!(snap.curr_ma[1], 49_096);
        assert_eq!(snap.volt_mv[1], 750);

        // The mirror must carry board power and both shunts in the same sample.
        let mut sample = ht::HwmonSample::default();
        assert!(ht::mirror_control_reply_with_rails(
            ht::CMD_PMGR_PWR_MONITOR_GET_STATUS,
            &status,
            ht::ThermalChannelMap::default(),
            None,
            Some(&map),
            &mut sample,
        ));
        assert_eq!(sample.valid_mask, ht::VALID_POWER | ht::VALID_PIN_TELEMETRY);
        assert_eq!(sample.power_uw, 39_500_000);
        assert_eq!(sample.pin_source, PIN_SOURCE_PMGR_RAIL);
        assert_eq!(sample.pin_valid_mask, 0b11);
        assert_eq!(sample.curr_pin_ma, snap.curr_ma);
        assert_eq!(sample.in_pin_mv, snap.volt_mv);

        // Vary only the reply mask, leaving both shunts populated. A partial
        // reply keeps the selected rail in its original hwmon slot.
        set::u32(&mut status, 4, 0x02);
        let partial = decode_pwr_monitor_rail_status(&status, &map);
        assert_eq!(partial.valid_mask, 0b10);
        assert_eq!(&partial.curr_ma[..2], &[0, 49_096]);
        assert_eq!(&partial.volt_mv[..2], &[0, 750]);

        // Neither the summation channel alone nor an empty selection supplies
        // a rail sample. The independent board total remains available.
        for mask in [0x80, 0] {
            set::u32(&mut status, 4, mask);
            let mut sample = ht::HwmonSample::default();
            assert!(ht::mirror_control_reply_with_rails(
                ht::CMD_PMGR_PWR_MONITOR_GET_STATUS,
                &status,
                ht::ThermalChannelMap::default(),
                None,
                Some(&map),
                &mut sample,
            ));
            assert_eq!(sample.valid_mask, ht::VALID_POWER, "mask {mask:#x}");
            assert_eq!(sample.power_uw, 39_500_000);
            assert_eq!(sample.pin_source, PIN_SOURCE_NONE);
            assert_eq!(sample.pin_valid_mask, 0);
        }
    }

    #[test]
    fn pmgr_rediscovery_adds_only_unbound_channels() {
        use crate::gpu::hwmon_telemetry as ht;

        // AD102 R580 shunt descriptors and readings. The narrower discovery
        // masks and the temporary change of rail at channel 19 are synthetic.
        let mut info = [0u8; ht::LEN_PMGR_PWR_MONITOR_GET_INFO];
        let mut status = [0u8; ht::LEN_PMGR_PWR_MONITOR_GET_STATUS];
        for (ch, descriptor, ma, uv) in [
            (3, 0xf705, 0, 0),
            (4, 0xff05, 0, 0),
            (5, 0xda05, 200, 0),
            (9, 0xe005, 0, 0),
            (10, 0xfe02, 0, 12_000_000),
            (18, 0x0103, 28_486, 975_000),
            (19, 0x0103, 28_616, 975_000),
        ] {
            set::u16(&mut info, 0x1c + ch * 316, descriptor);
            let base = 0x0c + ch * 0x204;
            set::u32(&mut status, base + 8, ma);
            set::u32(&mut status, base + 12, uv);
        }
        set::u32(&mut info, 8, 1 << 19);
        let first = parse_pwr_monitor_rail_channels(&info);
        set::u32(&mut info, 8, (1 << 19) | (1 << 10));
        let rail = 0x1c + 19 * 316 + 1;
        info[rail] = 2;
        let (_, next) = first.rediscovered(&info).unwrap();
        assert_eq!(next.count, 2);
        assert_eq!(&next.channels[..2], &[19, 10]);
        assert_eq!(next.confirmed, 0b10);

        // Restoring 19 must not move it or let 18 with the same descriptor
        // take its place. Fill only the four remaining slots, inputs first.
        info[rail] = 1;
        let shunts = 0xc0638;
        set::u32(&mut info, 8, shunts);
        let (_, full) = next.rediscovered(&info).unwrap();
        assert_eq!(full.channels, [19, 10, 3, 4, 9, 5]);
        set::u32(&mut status, 4, shunts);
        let snap = decode_pwr_monitor_rail_status(&status, &full);
        assert_eq!(snap.valid_mask, 0b100011);
        assert_eq!(snap.curr_ma, [28_616, 0, 0, 0, 0, 200]);
        assert_eq!(snap.volt_mv, [975, 12_000, 0, 0, 0, 0]);
        set::u32(&mut status, 4, 1 << 18);
        assert_eq!(decode_pwr_monitor_rail_status(&status, &full).valid_mask, 0);

        // Even with a waiting seventh channel, absence does not free a slot.
        let subset = shunts & !(1 << 19);
        set::u32(&mut info, 8, subset);
        let (mask, reduced) = full.rediscovered(&info).unwrap();
        assert_eq!(mask, subset);
        assert_eq!(reduced.channels, full.channels);
        assert_eq!(reduced.confirmed, 0x3e);
        set::u32(&mut info, 8, shunts);
        assert_eq!(reduced.rediscovered(&info), Some((shunts, full)));
    }

    #[test]
    fn decodes_it8915fn_pins_in_reversed_order_and_evaluates_guard() {
        // Pins 6..=1 in big-endian (mV, mA). Pin 1 carries 9,600 mA (overcurrent + imbalance).
        let pins_phy: [(u16, u16); 6] = [
            (12_050, 9_600), // pin 1 (block 5)
            (12_080, 6_200), // pin 2 (block 4)
            (12_090, 6_100), // pin 3 (block 3)
            (12_100, 6_000), // pin 4 (block 2)
            (12_110, 5_900), // pin 5 (block 1)
            (12_120, 5_800), // pin 6 (block 0)
        ];
        let mut raw = [0u8; IT8915FN_DATA_LEN];
        for block in 0..PIN_COUNT {
            let (mv, ma) = pins_phy[(PIN_COUNT - 1) - block];
            raw[block * 4] = (mv >> 8) as u8;
            raw[block * 4 + 1] = mv as u8;
            raw[block * 4 + 2] = (ma >> 8) as u8;
            raw[block * 4 + 3] = ma as u8;
        }
        let snap = decode_it8915fn_pins(&raw).expect("valid frame");
        assert_eq!(snap.source, PIN_SOURCE_12VHPWR_PIN);
        assert_eq!(snap.valid_mask, 0x3f);
        assert_eq!(snap.volt_mv[0], 12_050);
        assert_eq!(snap.curr_ma[0], 9_600);
        assert_eq!(snap.volt_mv[5], 12_120);
        assert_eq!(snap.curr_ma[5], 5_800);
        assert_eq!(
            snap.guard_flags,
            PIN_GUARD_OVERCURRENT | PIN_GUARD_IMBALANCE
        );

        // Balanced load under 9.5 A clears all guard flags.
        let mut balanced = [0u8; IT8915FN_DATA_LEN];
        for block in 0..PIN_COUNT {
            balanced[block * 4] = (12_000u16 >> 8) as u8;
            balanced[block * 4 + 1] = (12_000u16 & 0xff) as u8;
            balanced[block * 4 + 2] = (7_500u16 >> 8) as u8;
            balanced[block * 4 + 3] = (7_500u16 & 0xff) as u8;
        }
        let ok = decode_it8915fn_pins(&balanced).expect("balanced");
        assert_eq!(ok.guard_flags, 0);

        // Reject all-0x00 and all-0xff bus-error frames.
        assert!(decode_it8915fn_pins(&[0u8; 24]).is_none());
        assert!(decode_it8915fn_pins(&[0xffu8; 24]).is_none());

        // Extreme single-pin fault (open 0 mV contact + severe 30 A overcurrent on another pin)
        // must preserve the frame and trigger guard alerts instead of silencing the monitor.
        let mut fault_raw = raw;
        // block 4 = pin 2 -> 0 mV / 0 mA (open contact)
        fault_raw[16] = 0;
        fault_raw[17] = 0;
        fault_raw[18] = 0;
        fault_raw[19] = 0;
        // block 5 = pin 1 -> 11,800 mV / 30,000 mA (> 25 A severe overcurrent)
        fault_raw[20] = (11_800u16 >> 8) as u8;
        fault_raw[21] = (11_800u16 & 0xff) as u8;
        fault_raw[22] = (30_000u16 >> 8) as u8;
        fault_raw[23] = (30_000u16 & 0xff) as u8;
        let fault = decode_it8915fn_pins(&fault_raw).expect("fault frame preserved for alerting");
        assert_eq!(fault.volt_mv[1], 0);
        assert_eq!(fault.curr_ma[0], 30_000);
        assert_eq!(
            fault.guard_flags,
            PIN_GUARD_OVERCURRENT | PIN_GUARD_IMBALANCE
        );
        assert!(probe_it8915fn_pins(&fault_raw));
        assert!(probe_it8915fn_pins(&balanced));
        // Unrelated I2C slave data (e.g. only 2 words in 12V range or arbitrary non-12V voltages)
        // must still be rejected during discovery.
        let mut bogus = [0u8; IT8915FN_DATA_LEN];
        bogus[0] = (12_000u16 >> 8) as u8;
        bogus[1] = (12_000u16 & 0xff) as u8;
        bogus[4] = (3_300u16 >> 8) as u8;
        bogus[5] = (3_300u16 & 0xff) as u8;
        assert!(!probe_it8915fn_pins(&bogus));
    }

    #[test]
    fn allowlists_asus_rog_astral_5090_and_5080_only() {
        let p5090 = lookup_12vhpwr_board(PCI_DEV_GB202_RTX5090, SUBSYS_VENDOR_ASUS, 0x89da)
            .expect("Astral 5090 OC allowlisted");
        assert_eq!(p5090.i2c_addr_7bit, IT8915FN_I2C_ADDR_7BIT);
        assert_eq!(p5090.reg_base, IT8915FN_REG_BASE);
        assert!(lookup_12vhpwr_board(PCI_DEV_GB203_RTX5080, SUBSYS_VENDOR_ASUS, 0x89e3).is_some());
        // Cross-SKU tuples (5080 GPU with 5090 subsystem ID or vice versa) must be rejected.
        assert!(lookup_12vhpwr_board(PCI_DEV_GB203_RTX5080, SUBSYS_VENDOR_ASUS, 0x89da).is_none());
        assert!(lookup_12vhpwr_board(PCI_DEV_GB202_RTX5090, SUBSYS_VENDOR_ASUS, 0x89e3).is_none());
        assert!(lookup_12vhpwr_board(PCI_DEV_GB202_RTX5090, 0x10de, 0x2035).is_none());
        assert!(lookup_12vhpwr_board(0x2684, SUBSYS_VENDOR_ASUS, 0x89da).is_none());
    }

    #[test]
    fn parses_i2c_port_info_mask_matching_rm_i2c_add_gpu_ports() {
        let mut info = [0u8; LEN_I2C_GET_PORT_INFO];
        info[0] = 0x11;
        info[2] = 0x01; // implemented only, missing 0x10
        info[5] = 0x31; // 0x11 bits set -> usable
        info[15] = 0x11;
        assert_eq!(
            parse_i2c_usable_port_mask(&info),
            (1 << 0) | (1 << 5) | (1 << 15)
        );
    }

    #[test]
    fn finn_i2c_buffer_rw_round_trips_exact_88_byte_wire_frame() {
        assert_eq!(
            finn_i2c_buffer_rw_size(IT8915FN_DATA_LEN),
            FINN_I2C_BUFFER_24_BYTES
        );
        let mut wire = [0u8; FINN_I2C_BUFFER_24_BYTES];
        let n = encode_i2c_buffer_read_finn(
            3,
            IT8915FN_I2C_ADDR_7BIT,
            IT8915FN_REG_BASE,
            IT8915FN_DATA_LEN,
            &mut wire,
        )
        .expect("encode");
        assert_eq!(n, FINN_I2C_BUFFER_24_BYTES);
        // Verify exact FINN header words.
        assert_eq!(get::u64(&wire, 0x00), Some(0));
        assert_eq!(get::u64(&wire, 0x08), Some(88));
        assert_eq!(get::u64(&wire, 0x10), Some(0x0040_2c01));
        assert_eq!(get::u64(&wire, 0x18), Some(5));

        // Verify exact bit offsets in word 0:
        // bit 0 = 1, bits 1..=8 = portId (3), bit 9 = 1, bits 10..=41 = flags (0),
        // bit 42 = 1, bits 43..=58 = deviceAddress (0x56), bit 59 = 1, bits 60..=63 = transType low 4 bits (3).
        let w0 = get::u64(&wire, 0x20).unwrap();
        assert_eq!(w0 & 1, 1);
        assert_eq!((w0 >> 1) & 0xff, 3);
        assert_eq!((w0 >> 9) & 1, 1);
        assert_eq!((w0 >> 10) & 0xffff_ffff, 0);
        assert_eq!((w0 >> 42) & 1, 1);
        assert_eq!((w0 >> 43) & 0xffff, 0x56);
        assert_eq!((w0 >> 59) & 1, 1);
        assert_eq!((w0 >> 60) & 0xf, 3);

        // Simulate GSP-RM writing 24 reply bytes into a FINN reply bitstream and decode it.
        let expected: [u8; 24] = [
            0x2f, 0x44, 0x16, 0xa8, 0x2f, 0x3a, 0x17, 0x0c, 0x2f, 0x30, 0x17, 0x70, 0x2f, 0x26,
            0x17, 0xd4, 0x2f, 0x1c, 0x18, 0x38, 0x2f, 0x12, 0x18, 0x9c,
        ];
        let mut reply = [0u8; FINN_I2C_BUFFER_24_BYTES];
        set::u64(&mut reply, 0x00, 0);
        set::u64(&mut reply, 0x08, 88);
        set::u64(&mut reply, 0x10, 0x0040_2c01);
        set::u64(&mut reply, 0x18, 5);
        let mut w = FinnBitWriter::new(&mut reply);
        assert!(w.write_present(3, 8));
        assert!(w.write_present(0, 32));
        assert!(w.write_present(0x56, 16));
        assert!(w.write_present(3, 32));
        assert!(w.write_bits(1, 1));
        assert!(w.write_bits(1, 1));
        assert!(w.write_present(0, 1));
        assert!(w.write_present(0, 32));
        assert!(w.write_present(0x80, 8));
        assert!(w.write_present(24, 32));
        assert!(w.write_bits(1, 1));
        for &b in &expected {
            assert!(w.write_present(u64::from(b), 8));
        }
        assert_eq!(w.finish(), Some(88));

        let mut decoded = [0u8; 24];
        assert_eq!(decode_i2c_buffer_read_finn(&reply, &mut decoded), Some(24));
        assert_eq!(decoded, expected);
        let snap = decode_it8915fn_pins(&decoded).expect("decoded pins valid");
        assert_eq!(snap.volt_mv[5], 0x2f44);
        assert_eq!(snap.curr_ma[5], 0x16a8);
    }
}
