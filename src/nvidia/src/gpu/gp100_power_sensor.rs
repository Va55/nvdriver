//! Tesla P100 PCIe 16 GB (GP100, `10de:15f8`) board power, read by the host from the board's two
//! TI INA3221 power monitors over the PMGR I2C port's bit-bang register. The sensors are read
//! only: the bytes this code puts on the bus are a device address and the register pointer of a
//! read-only register. The port is driven through its override register, the only register this
//! code writes, which is restored to the value found (report 35). Nothing here reads a module
//! parameter yet; the mode values are defined below for the stacked power-cap PR to select.
//!
//! **Where the sensors are** (both P100 VBIOS images, 86.00.41.00.06 and 86.00.4d.00.01, have the
//! same bytes here; formats as nouveau reads them, `nvkm/subdev/bios/{dcb,i2c,extdev,iccsense}.c`):
//! - DCB 4.1 (image +0x36) → CCB (I2C table, DCB+4) v4.1: header byte 4 names the primary (bits
//!   3:0) and secondary (bits 7:4) CCB entry; entry bits 4:0 are the PMGR port. P100: primary =
//!   entry 2 = port 2.
//! - DCB+18 → external device table v4.0: entry type, 8-bit address, bus (byte 2 bit 4: 0 primary,
//!   1 secondary). P100: entries 0 and 1 are INA3221 (`0x4e`) at 0x80 and 0x82 on the primary bus.
//! - BIT `P` v2 +0x28 → power sensor table v2.0: entry byte 0 type (1 = I2C device), byte 1 the
//!   external device, then per INA3221 input a u16 shunt at +5, +7, +9. nouveau reads one byte per
//!   input there; on the P100 the u16 is the shunt in mΩ as 8.8 fixed point (0x0200 = 2.0 mΩ): the
//!   currents NVIDIA's driver reported for these inputs on our cards are whole multiples of
//!   40 µV / 2.0 mΩ = 20 mA (sensor 0) and 40 µV / 1.0 mΩ = 40 mA (sensor 1) (report 35 §1).
//! - BIT `P` v2 +0x3c → power topology table v2.0 (NVIDIA's channels; `nvidia-smi -q` reads channel
//!   0 as the board's power draw). Type-1 entries name a sensor table entry (byte 14) and input
//!   (byte 15). P100: channel 3 = sensor 0 input 1 (PCIe slot 12 V, 66 W policy limit), channel 4
//!   = sensor 0 input 3 (the 8-pin 12 V input, 240 W limit); channel 0 has 400 at +10.
//!
//! **Board power.** NVIDIA's channel 0 equals channel 3 + channel 4 + 400 mA, at the current-
//! weighted bus voltage of the two (exactly, in mA, in all six readings of NVIDIA's driver recorded
//! on our two cards, idle and under load; report 35 §1). That relation is a measured fit, not a
//! decoded table field; the code checks the table bytes it relies on and refuses any other layout.
//!
//! **The bus.** `0xd014 + port * 0x20`: bit 0 SCL out, bit 1 SDA out, bit 2 bit-bang enable, bit 4
//! SCL in, bit 5 SDA in (nouveau `nvkm/subdev/i2c/busgf119.c`, and NVIDIA's own host on port 1 in
//! our recordings: it writes only 4, 5, 6, 7 and reads 0x15, 0x37, 0x26, 0x04). Every write here
//! changes one line at a time, as NVIDIA's host does: SCL low, then SDA, then SCL high. The
//! hardware I2C controller's `CNTL` (`0xd000 + port * 0x20`) is only read, for its busy bits.

use super::registers::RegisterIo;

/// `gp100_pwr_sensor` values.
pub const MODE_OFF: u32 = 0;
pub const MODE_PROBE: u32 = 1;
pub const MODE_POLL: u32 = 2;

/// Bring-up notes (`docs/GPU_BRINGUP_GUIDE.md`).
pub mod note {
    /// Result: 0 polling, 1 probe done (mode 1), `0x1000 | stage << 8 | code` refused (stage
    /// and code as in the refusal's log line); at teardown `0x2000 | why` when polling stopped
    /// early (`why`: a [`super::BusError::code`], or 0x40 for an implausible value).
    pub const RESULT: u32 = 0x4c47_0430;
    /// Port << 16 | sensor 0 address << 8 | sensor 1 address (7-bit).
    pub const LAYOUT: u32 = 0x4c47_0431;
    /// Manufacturer << 16 | die id of sensor 0 and sensor 1 (0 when not read).
    pub const ID0: u32 = 0x4c47_0432;
    pub const ID1: u32 = 0x4c47_0433;
    /// Configuration registers: sensor 0 << 16 | sensor 1.
    pub const CONFIG: u32 = 0x4c47_0434;
    /// Board power at the probe, mW.
    pub const BOARD_MW: u32 = 0x4c47_0435;
    /// At teardown: good samples (bits 31:16, saturating) and failed ones (15:0).
    pub const SAMPLES: u32 = 0x4c47_0436;
}

// ----------------------------------------------------------------------------- VBIOS layout

/// One INA3221 as the VBIOS places it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sensor {
    /// 7-bit I2C address.
    pub addr: u8,
    /// Shunt per input in mΩ, 8.8 fixed point; 0 = input not used.
    pub shunt_q8: [u16; 3],
}

/// One INA3221 input: `sensor` indexes [`Layout::sensors`], `input` is 0..=2.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Input {
    pub sensor: u8,
    pub input: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub port: u8,
    pub sensors: [Sensor; 2],
    /// The inputs whose sum is the board power (topology channels 3 and 4).
    pub board: [Input; 2],
    /// The fixed current added to them (topology channel 0, +10), mA.
    pub board_offset_ma: u16,
}

/// Why nothing is read. `code()` is what the log and the note carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A VBIOS byte could not be read.
    Unreadable,
    /// No BIT `P` v2 token reaching the topology pointer.
    Bit,
    /// DCB is not 4.1 with its signature.
    Dcb,
    /// CCB is not v4.1 with 4-byte entries, or the sensors' entry has no I2C port below 10.
    Ccb,
    /// External device table is not v4.0 with 4-byte entries.
    Extdev,
    /// Power sensor table is not v2.0 with entries of at least 13 bytes.
    SensorTable,
    /// Not exactly two I2C entries in the power sensor table.
    Rails,
    /// A sensor's external device is not an INA3221 (`0x4e`).
    NotIna3221,
    /// Addresses not two different ones in 0x40..=0x43, or the sensors on different buses.
    Address,
    /// The topology table is not the recorded P100 shape.
    Topology,
    /// A board input has no shunt, or one outside 0.25..=16 mΩ.
    Shunt,
    /// A table runs past the 32-bit address space.
    Overflow,
}

impl Refusal {
    pub const fn code(self) -> u32 {
        self as u32 + 1
    }
}

/// Reads one VBIOS image byte; `None` when unreadable.
pub trait Rom {
    fn byte(&mut self, offset: u32) -> Option<u8>;
}

impl<F: FnMut(u32) -> Option<u8>> Rom for F {
    fn byte(&mut self, offset: u32) -> Option<u8> {
        self(offset)
    }
}

// Not `nv_rs_core::le::u16`: that reads a slice that is already in memory, and this reads through
// the `Rom` trait, one byte at a time, where each byte can fail separately. The two-byte array
// here is a scalar conversion, not a `copy`/`fill` that LLVM would lower to `memcpy`.
fn u16_at(rom: &mut impl Rom, at: u32) -> Result<u16, Refusal> {
    let lo = rom.byte(at).ok_or(Refusal::Unreadable)?;
    let hi = rom.byte(at + 1).ok_or(Refusal::Unreadable)?;
    Ok(u16::from_le_bytes([lo, hi]))
}

fn u32_at(rom: &mut impl Rom, at: u32) -> Result<u32, Refusal> {
    let lo = u32::from(u16_at(rom, at)?);
    let hi = u32::from(u16_at(rom, at + 2)?);
    Ok(lo | hi << 16)
}

fn b(rom: &mut impl Rom, at: u32) -> Result<u8, Refusal> {
    rom.byte(at).ok_or(Refusal::Unreadable)
}

/// `(version, header, entry size, count)` of a table whose first four bytes are version,
/// header, then entry size and count (`size_first`) or count and entry size.
fn table_head(rom: &mut impl Rom, at: u32, size_first: bool) -> Result<(u8, u8, u8, u8), Refusal> {
    // The four header bytes lie at `at..=at + 3`; checked once so the reads below cannot wrap.
    at.checked_add(3).ok_or(Refusal::Overflow)?;
    let (v, h) = (b(rom, at)?, b(rom, at + 1)?);
    let (x, y) = (b(rom, at + 2)?, b(rom, at + 3)?);
    Ok(if size_first {
        (v, h, x, y)
    } else {
        (v, h, y, x)
    })
}

/// Refuses a table whose header and entries would run past 32 bits from `at`.
fn table_end(at: u32, hdr: u8, size: u8, count: u8) -> Result<(), Refusal> {
    let len = u32::from(hdr) + u32::from(count) * u32::from(size);
    at.checked_add(len).ok_or(Refusal::Overflow)?;
    Ok(())
}

/// The data offset of BIT token `P` version 2 when it is at least `min` bytes long.
fn bit_perf(rom: &mut impl Rom, min: u16) -> Result<u32, Refusal> {
    let mut off = 0u32;
    while off + 12 <= 0x1000 {
        if b(rom, off)? == 0xff
            && b(rom, off + 1)? == 0xb8
            && b(rom, off + 2)? == b'B'
            && b(rom, off + 3)? == b'I'
            && b(rom, off + 4)? == b'T'
            && b(rom, off + 5)? == 0
        {
            let header = u32::from(b(rom, off + 8)?);
            let token = u32::from(b(rom, off + 9)?);
            let count = u32::from(b(rom, off + 10)?);
            if header < 12 || token < 6 || count > 64 {
                return Err(Refusal::Bit);
            }
            for i in 0..count {
                let p = off + header + i * token;
                if b(rom, p)? == b'P' && b(rom, p + 1)? == 2 {
                    if u16_at(rom, p + 2)? < min {
                        return Err(Refusal::Bit);
                    }
                    return Ok(u32::from(u16_at(rom, p + 4)?));
                }
            }
            return Err(Refusal::Bit);
        }
        off += 1;
    }
    Err(Refusal::Bit)
}

/// Sensor table type of an I2C sensor, external device type of an INA3221.
const RAIL_I2C: u8 = 1;
const EXTDEV_INA3221: u8 = 0x4e;
/// The topology entries the board power is made of, and the one carrying the offset.
const TOPOLOGY_BOARD: [u32; 2] = [3, 4];
const TOPOLOGY_TOTAL: u32 = 0;

/// Finds the two INA3221s, their port and shunts, and the board inputs, from the VBIOS image
/// (image 0 at offset 0, as the PROM window reads it). Reads only.
#[inline(never)]
pub fn parse_layout(rom: &mut impl Rom) -> Result<Layout, Refusal> {
    let perf = bit_perf(rom, 0x40)?;
    // DCB 4.1 with its signature.
    let dcb = u32::from(u16_at(rom, 0x36)?);
    if dcb == 0 || b(rom, dcb)? != 0x41 || u32_at(rom, dcb + 6)? != 0x4edc_bdcb {
        return Err(Refusal::Dcb);
    }
    // CCB v4.1, 4-byte entries.
    let ccb = u32::from(u16_at(rom, dcb + 4)?);
    let (ccb_ver, ccb_hdr, ccb_size, ccb_count) = table_head(rom, ccb, false)?;
    if ccb == 0 || ccb_ver != 0x41 || ccb_hdr < 5 || ccb_size != 4 {
        return Err(Refusal::Ccb);
    }
    let defaults = b(rom, ccb + 4)?;
    // External devices v4.0, 4-byte entries (header: version, header, count, size).
    let ext = u32::from(u16_at(rom, dcb + 18)?);
    let (ext_ver, ext_hdr, ext_size, ext_count) = table_head(rom, ext, false)?;
    if ext == 0 || ext_ver != 0x40 || ext_hdr < 4 || ext_size != 4 {
        return Err(Refusal::Extdev);
    }
    // Power sensor table v2.0 (header: version, header, size, count).
    let st = u32_at(rom, perf + 0x28)?;
    let (st_ver, st_hdr, st_size, st_count) = table_head(rom, st, true)?;
    if st == 0 || st_ver != 0x20 || st_size < 13 || st_count == 0 || st_count > 16 {
        return Err(Refusal::SensorTable);
    }
    // Every entry and field read below lies under this end, so the sums in `entry` cannot wrap.
    table_end(st, st_hdr, st_size, st_count)?;
    let entry = |i: u8| st + u32::from(st_hdr) + u32::from(i) * u32::from(st_size);
    let mut rails = [0u8; 2];
    let mut n = 0usize;
    for i in 0..st_count {
        if b(rom, entry(i))? == RAIL_I2C {
            if n == 2 {
                return Err(Refusal::Rails);
            }
            rails[n] = i;
            n += 1;
        }
    }
    if n != 2 {
        return Err(Refusal::Rails);
    }
    let mut sensors = [Sensor::default(); 2];
    let mut bus = [0u8; 2];
    for (k, &rail) in rails.iter().enumerate() {
        let e = entry(rail);
        let dev = b(rom, e + 1)?;
        if dev >= ext_count {
            return Err(Refusal::NotIna3221);
        }
        let d = ext + u32::from(ext_hdr) + u32::from(dev) * 4;
        if b(rom, d)? != EXTDEV_INA3221 {
            return Err(Refusal::NotIna3221);
        }
        let addr8 = b(rom, d + 1)?;
        bus[k] = (b(rom, d + 2)? >> 4) & 1;
        sensors[k].addr = addr8 >> 1;
        for (c, shunt) in (0u32..).zip(sensors[k].shunt_q8.iter_mut()) {
            *shunt = u16_at(rom, e + 5 + 2 * c)?;
        }
        if addr8 & 1 != 0 || !(0x40..=0x43).contains(&sensors[k].addr) {
            return Err(Refusal::Address);
        }
    }
    if sensors[0].addr == sensors[1].addr || bus[0] != bus[1] {
        return Err(Refusal::Address);
    }
    // The bus names the CCB entry (nouveau `nvkm_i2c_bus_find`); its bits 4:0 are the port.
    let index = if bus[0] == 0 {
        defaults & 0x0f
    } else {
        defaults >> 4
    };
    if index >= ccb_count {
        return Err(Refusal::Ccb);
    }
    let port = (u32_at(rom, ccb + u32::from(ccb_hdr) + u32::from(index) * 4)? & 0x1f) as u8;
    if port >= 10 {
        return Err(Refusal::Ccb);
    }
    // Topology v2.0 (header: version, header, size, count).
    let tp = u32_at(rom, perf + 0x3c)?;
    let (tp_ver, tp_hdr, tp_size, tp_count) = table_head(rom, tp, true)?;
    if tp == 0 || tp_ver != 0x20 || tp_size < 16 || u32::from(tp_count) <= TOPOLOGY_BOARD[1] {
        return Err(Refusal::Topology);
    }
    // As for the power sensor table: every channel and field read below lies under this end.
    table_end(tp, tp_hdr, tp_size, tp_count)?;
    let channel = |i: u32| tp + u32::from(tp_hdr) + i * u32::from(tp_size);
    let total = channel(TOPOLOGY_TOTAL);
    let board_offset_ma = u16_at(rom, total + 10)?;
    if b(rom, total)? != 2 || board_offset_ma > 2000 {
        return Err(Refusal::Topology);
    }
    let mut board = [Input::default(); 2];
    for (k, &i) in TOPOLOGY_BOARD.iter().enumerate() {
        let c = channel(i);
        let (ty, rail, input) = (b(rom, c)?, b(rom, c + 14)?, b(rom, c + 15)?);
        let sensor = rails.iter().position(|&r| r == rail);
        let sensor = sensor.ok_or(Refusal::Topology)?;
        if ty != 1 || input > 2 {
            return Err(Refusal::Topology);
        }
        let shunt = sensors[sensor].shunt_q8[usize::from(input)];
        if !(0x40..=0x1000).contains(&shunt) {
            return Err(Refusal::Shunt);
        }
        board[k] = Input {
            sensor: sensor as u8,
            input,
        };
    }
    if board[0] == board[1] {
        return Err(Refusal::Topology);
    }
    Ok(Layout {
        port,
        sensors,
        board,
        board_offset_ma,
    })
}

/// Reads the P100 layout through a 32-bit PROM-window reader: `read32(offset & !3)` returns the
/// little-endian BAR0 word at `0x30_0000 + (offset & !3)` (what NVIDIA's driver and
/// `gp100_power` read). Reads only; a dead word (`0xbad.....`) or an offset past the 1 MiB PROM
/// window is unreadable.
#[inline(never)]
pub fn parse_layout_from_prom(
    mut read32: impl FnMut(u32) -> Option<u32>,
) -> Result<Layout, Refusal> {
    let mut rom = |off: u32| -> Option<u8> {
        if off >= 0x10_0000 {
            return None;
        }
        let word = read32(off & !3)?;
        if word == u32::MAX || word >> 20 == 0xbad {
            return None;
        }
        Some((word >> ((off & 3) * 8)) as u8)
    };
    parse_layout(&mut rom)
}

// ----------------------------------------------------------------------------- INA3221

pub const REG_CONFIG: u8 = 0x00;
pub const REG_MFG_ID: u8 = 0xfe;
pub const REG_DIE_ID: u8 = 0xff;
pub const MFG_ID_TI: u16 = 0x5449;
pub const DIE_ID_INA3221: u16 = 0x3220;

/// Shunt and bus voltage registers of input 0..=2 (`0x01 + 2i`, `0x02 + 2i`).
pub const fn shunt_reg(input: u8) -> u8 {
    1 + 2 * input
}
pub const fn bus_reg(input: u8) -> u8 {
    2 + 2 * input
}

/// The only register pointers this code ever sends: configuration (read here, never written),
/// the six voltage registers and the two ID registers. All are read-only or only read.
pub const fn allowed_pointer(reg: u8) -> bool {
    matches!(reg, 0x00..=0x06 | REG_MFG_ID | REG_DIE_ID)
}

/// A configuration register this code can use: continuous shunt and bus conversion (mode 7)
/// with `input` enabled (bit 14 - input).
pub const fn config_converts(config: u16, input: u8) -> bool {
    config & 0x7 == 0x7 && config & (1 << (14 - input)) != 0
}

/// One input's reading.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reading {
    pub shunt_raw: u16,
    pub bus_raw: u16,
}

impl Reading {
    /// Shunt voltage in µV (signed, bits 15:3, 40 µV per step).
    pub const fn shunt_uv(&self) -> i32 {
        ((self.shunt_raw as i16) >> 3) as i32 * 40
    }
    /// Bus voltage in mV (bits 15:3, 8 mV per step; negative reads as 0).
    pub const fn bus_mv(&self) -> u32 {
        let v = (self.bus_raw as i16) >> 3;
        if v < 0 {
            0
        } else {
            v as u32 * 8
        }
    }
    /// Current in mA through a shunt of `shunt_q8` / 256 mΩ (negative reads as 0).
    pub const fn current_ma(&self, shunt_q8: u16) -> u32 {
        let uv = self.shunt_uv();
        if uv <= 0 || shunt_q8 == 0 {
            0
        } else {
            ((uv as u64 * 256) / shunt_q8 as u64) as u32
        }
    }
    /// Power in mW.
    pub const fn power_mw(&self, shunt_q8: u16) -> u32 {
        ((self.bus_mv() as u64 * self.current_ma(shunt_q8) as u64) / 1000) as u32
    }
}

/// Bus voltage a board input must show to be believed (12 V ± 10 %).
pub const BOARD_BUS_MV: core::ops::RangeInclusive<u32> = 10_800..=13_200;
/// Largest board power believed (the 250 W limit with margin).
pub const BOARD_MAX_MW: u32 = 350_000;

/// Board power as NVIDIA's channel 0 computes it: both inputs plus `offset_ma` at their
/// current-weighted bus voltage. `None` when a bus voltage is not 12 V or the result is above
/// [`BOARD_MAX_MW`].
pub fn board_mw(layout: &Layout, readings: [Reading; 2]) -> Option<u32> {
    let mut mw = 0u64;
    let mut ma = 0u64;
    for (k, r) in readings.iter().enumerate() {
        if !BOARD_BUS_MV.contains(&r.bus_mv()) {
            return None;
        }
        let q8 = layout.sensors[usize::from(layout.board[k].sensor)].shunt_q8
            [usize::from(layout.board[k].input)];
        mw += u64::from(r.power_mw(q8));
        ma += u64::from(r.current_ma(q8));
    }
    // The current-weighted bus voltage; with no current, the second input's.
    let fallback = u64::from(readings[1].bus_mv());
    let mv = (mw * 1000).checked_div(ma).unwrap_or(fallback);
    let total = mw + u64::from(layout.board_offset_ma) * mv / 1000;
    (total <= u64::from(BOARD_MAX_MW)).then_some(total as u32)
}

// ----------------------------------------------------------------------------- the bus

pub const CNTL_BASE: u32 = 0x0000_d000;
pub const OVERRIDE_BASE: u32 = 0x0000_d014;
pub const PORT_STRIDE: u32 = 0x20;
pub const SCL_OUT: u32 = 1 << 0;
pub const SDA_OUT: u32 = 1 << 1;
pub const ENABLE: u32 = 1 << 2;
pub const SCL_IN: u32 = 1 << 4;
pub const SDA_IN: u32 = 1 << 5;
/// The bits NVIDIA's host and nouveau use; any other bit set refuses the port.
pub const KNOWN_BITS: u32 = SCL_OUT | SDA_OUT | ENABLE | SCL_IN | SDA_IN;
/// The hardware controller's busy bits in `CNTL`.
pub const CNTL_BUSY: u32 = 0x6000_0000;
/// Half a clock period, µs (NVIDIA's host on port 1 writes about every 5 µs).
pub const HALF_PERIOD_US: u32 = 5;
/// Longest clock stretch accepted, in [`HALF_PERIOD_US`] steps (1 ms).
const STRETCH_STEPS: u32 = 200;

pub const fn override_reg(port: u8) -> u32 {
    OVERRIDE_BASE + port as u32 * PORT_STRIDE
}
pub const fn cntl_reg(port: u8) -> u32 {
    CNTL_BASE + port as u32 * PORT_STRIDE
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusError {
    /// A register access failed or read as a dead GPU.
    Io,
    /// Not a pointer or address this code sends; nothing was put on the bus.
    Refused,
    /// The override register has a bit nobody documented (value).
    Unknown(u32),
    /// The hardware controller is busy (CNTL).
    Busy(u32),
    /// A line was low before we started (override value).
    NotIdle(u32),
    /// Our START did not pull SDA low: the port does not follow the register. `enable`: the
    /// override register read back after the first write (7), `start`: after the START write.
    NoControl { enable: u32, start: u32 },
    /// SCL was held low longer than 1 ms.
    Stretch,
    /// SDA was low where we released it: another master is on the bus.
    Arbitration,
    /// No ACK for the byte at this position (0 address, 1 pointer, 2 read address).
    NoAck(u8),
    /// The override register could not be written back: the port may still be driven.
    Unrestored,
}

impl BusError {
    pub const fn code(self) -> u32 {
        match self {
            Self::Io => 1,
            Self::Refused => 2,
            Self::Unknown(_) => 3,
            Self::Busy(_) => 4,
            Self::NotIdle(_) => 5,
            Self::NoControl { .. } => 6,
            Self::Stretch => 7,
            Self::Arbitration => 8,
            Self::NoAck(n) => 0x10 + n as u32,
            Self::Unrestored => 9,
        }
    }
    /// Errors that mean someone else may be using the bus, or the port may still be driven:
    /// stop at once.
    pub const fn contention(self) -> bool {
        matches!(
            self,
            Self::Unknown(_)
                | Self::Busy(_)
                | Self::NotIdle(_)
                | Self::Arbitration
                | Self::NoControl { .. }
                | Self::Unrestored
        )
    }
}

const fn bad(v: u32) -> bool {
    v == u32::MAX || v >> 20 == 0xbad
}

/// The bit-bang lines of one port while a transfer owns them.
struct Lines<'a, R: RegisterIo, D: FnMut(u32)> {
    regs: &'a mut R,
    reg: u32,
    delay: &'a mut D,
    scl: bool,
    sda: bool,
}

impl<R: RegisterIo, D: FnMut(u32)> Lines<'_, R, D> {
    fn read(&mut self) -> Result<u32, BusError> {
        let v = self.regs.read32(self.reg).map_err(|_| BusError::Io)?;
        if bad(v) {
            return Err(BusError::Io);
        }
        Ok(v)
    }

    /// Drives the lines (`true` = released high) with the bit-bang enable set, reads the register
    /// back (posting the write), and waits half a period. Only one line changes per call.
    fn set(&mut self, scl: bool, sda: bool) -> Result<u32, BusError> {
        let v = ENABLE | if scl { SCL_OUT } else { 0 } | if sda { SDA_OUT } else { 0 };
        self.regs.write32(self.reg, v).map_err(|_| BusError::Io)?;
        self.scl = scl;
        self.sda = sda;
        let back = self.read()?;
        (self.delay)(HALF_PERIOD_US);
        Ok(back)
    }

    /// Releases SCL and waits until it is high (a slave may stretch it); returns the sample.
    fn clock_high(&mut self) -> Result<u32, BusError> {
        let mut v = self.set(true, self.sda)?;
        let mut steps = 0;
        while v & SCL_IN == 0 {
            steps += 1;
            if steps > STRETCH_STEPS {
                return Err(BusError::Stretch);
            }
            (self.delay)(HALF_PERIOD_US);
            v = self.read()?;
        }
        Ok(v)
    }

    /// One bit out: SCL low, SDA to the bit, SCL high. A released 1 that reads low is another
    /// master (arbitration lost).
    fn bit_out(&mut self, one: bool) -> Result<(), BusError> {
        if self.scl {
            self.set(false, self.sda)?;
        }
        if self.sda != one {
            self.set(false, one)?;
        }
        let v = self.clock_high()?;
        if one && v & SDA_IN == 0 {
            return Err(BusError::Arbitration);
        }
        Ok(())
    }

    /// One bit in with SDA released.
    fn bit_in(&mut self) -> Result<bool, BusError> {
        if self.scl {
            self.set(false, self.sda)?;
        }
        if !self.sda {
            self.set(false, true)?;
        }
        Ok(self.clock_high()? & SDA_IN != 0)
    }

    /// START. From idle both lines are high; for a repeated START (after the slave's ACK, which
    /// it holds on SDA while SCL is high) SCL goes low first, SDA is released, SCL goes high.
    fn start(&mut self, repeated: bool) -> Result<(), BusError> {
        if repeated {
            if self.scl {
                self.set(false, self.sda)?;
            }
            if !self.sda {
                self.set(false, true)?;
            }
            let v = self.clock_high()?;
            if v & SDA_IN == 0 {
                return Err(BusError::Arbitration);
            }
        }
        // SDA falls while SCL is high. It must read low, or the port does not follow us.
        let v = self.set(true, false)?;
        if v & SDA_IN != 0 {
            let start = v;
            return Err(BusError::NoControl { enable: 0, start });
        }
        self.set(false, false)?;
        Ok(())
    }

    /// A byte out, MSB first, then the slave's ACK bit (`true` when acknowledged).
    fn byte_out(&mut self, byte: u8) -> Result<bool, BusError> {
        for bit in (0..8).rev() {
            self.bit_out(byte >> bit & 1 != 0)?;
        }
        Ok(!self.bit_in()?)
    }

    /// A byte in, then our ACK (`ack`) or NACK.
    fn byte_in(&mut self, ack: bool) -> Result<u8, BusError> {
        let mut v = 0u8;
        for _ in 0..8 {
            v = v << 1 | u8::from(self.bit_in()?);
        }
        if self.scl {
            self.set(false, self.sda)?;
        }
        if ack {
            self.set(false, false)?;
            self.clock_high()?;
        } else {
            // A NACK is a 1 bit out: SDA is released and must read high.
            self.bit_out(true)?;
        }
        Ok(v)
    }

    /// STOP: SCL low, SDA low, SCL high, SDA high. Every step is tried, even after one fails;
    /// the first error is returned.
    fn stop(&mut self) -> Result<(), BusError> {
        let mut first: Result<(), BusError> = Ok(());
        if self.scl {
            first = first.and(self.set(false, self.sda).map(|_| ()));
        }
        if self.sda {
            first = first.and(self.set(false, false).map(|_| ()));
        }
        first = first.and(self.clock_high().map(|_| ()));
        first.and(self.set(true, true).map(|_| ()))
    }

    /// Lets go of both lines without driving anything low (after an arbitration loss).
    fn release(&mut self) {
        if !self.sda {
            let _ = self.set(self.scl, true);
        }
        if !self.scl {
            let _ = self.set(true, true);
        }
    }
}

/// Reads a 16-bit register of the INA3221 at `addr` on `port`. On the bus, exactly:
/// START, `addr << 1` (write), `reg`, repeated START, `addr << 1 | 1` (read), two bytes in
/// (ACK, NACK), STOP. A NACK ends it with a STOP at once. Before anything is written the port is
/// checked: CNTL not busy, no unknown override bit, both lines high. The override register is
/// written back to the value found (bits 2:0) at the end, whatever happened.
#[inline(never)]
pub fn read_reg<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    port: u8,
    addr: u8,
    reg: u8,
    delay: &mut D,
) -> Result<u16, BusError> {
    if !allowed_pointer(reg) || !(0x40..=0x43).contains(&addr) || port >= 10 {
        return Err(BusError::Refused);
    }
    let cntl = regs.read32(cntl_reg(port)).map_err(|_| BusError::Io)?;
    if bad(cntl) {
        return Err(BusError::Io);
    }
    if cntl & CNTL_BUSY != 0 {
        return Err(BusError::Busy(cntl));
    }
    let reg_ovr = override_reg(port);
    let found = regs.read32(reg_ovr).map_err(|_| BusError::Io)?;
    if bad(found) {
        return Err(BusError::Io);
    }
    if found & !KNOWN_BITS != 0 {
        return Err(BusError::Unknown(found));
    }
    if found & (SCL_IN | SDA_IN) != SCL_IN | SDA_IN {
        return Err(BusError::NotIdle(found));
    }
    let mut lines = Lines {
        regs,
        reg: reg_ovr,
        delay,
        scl: true,
        sda: true,
    };
    // Take the pads with both lines released (NVIDIA's host writes 7 first, too).
    let result = match lines.set(true, true) {
        Ok(v) if v & (SCL_IN | SDA_IN) == SCL_IN | SDA_IN => transfer(&mut lines, addr, reg)
            .map_err(|e| match e {
                BusError::NoControl { start, .. } => BusError::NoControl { enable: v, start },
                e => e,
            }),
        Ok(v) => Err(BusError::NotIdle(v)),
        Err(e) => Err(e),
    };
    match result {
        Ok(_) => {}
        // Another master holds a line (or the port does not follow us): release, and clock
        // nothing, as after an arbitration loss.
        Err(BusError::Arbitration | BusError::NoControl { .. } | BusError::NotIdle(_)) => {
            lines.release()
        }
        // Best effort: the transfer's error is what the caller sees.
        Err(_) => {
            let _ = lines.stop();
        }
    }
    // The value found (read before any write) is put back whatever happened. A failed write
    // leaves the port driven, and that outranks the transfer's own error.
    let restore = found & (ENABLE | SCL_OUT | SDA_OUT);
    if lines.regs.write32(reg_ovr, restore).is_err() {
        return Err(BusError::Unrestored);
    }
    result
}

fn transfer<R: RegisterIo, D: FnMut(u32)>(
    lines: &mut Lines<'_, R, D>,
    addr: u8,
    reg: u8,
) -> Result<u16, BusError> {
    lines.start(false)?;
    if !lines.byte_out(addr << 1)? {
        return Err(BusError::NoAck(0));
    }
    if !lines.byte_out(reg)? {
        return Err(BusError::NoAck(1));
    }
    lines.start(true)?;
    if !lines.byte_out(addr << 1 | 1)? {
        return Err(BusError::NoAck(2));
    }
    let msb = lines.byte_in(true)?;
    let lsb = lines.byte_in(false)?;
    lines.stop()?;
    Ok(u16::from(msb) << 8 | u16::from(lsb))
}

// ----------------------------------------------------------------------------- probe and poll

/// What a read-only watch of the port saw before anything was written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Watch {
    pub override_reg: u32,
    pub cntl: u32,
    pub samples: u32,
    /// Samples where a line was low, the override or CNTL changed, or CNTL was busy.
    pub active: u32,
}

impl Watch {
    pub const fn quiet(&self) -> bool {
        self.samples > 0
            && self.active == 0
            && self.override_reg & !KNOWN_BITS == 0
            && self.override_reg & (SCL_IN | SDA_IN) == SCL_IN | SDA_IN
            && self.cntl & CNTL_BUSY == 0
    }
}

/// Samples the port's override and CNTL registers `bursts` times `per_burst` reads, calling
/// `gap` between bursts. Reads only.
#[inline(never)]
pub fn watch<R: RegisterIo, G: FnMut()>(
    regs: &mut R,
    port: u8,
    bursts: u32,
    per_burst: u32,
    mut gap: G,
) -> Result<Watch, BusError> {
    let mut rd = |r: u32| -> Result<u32, BusError> {
        let v = regs.read32(r).map_err(|_| BusError::Io)?;
        if bad(v) {
            Err(BusError::Io)
        } else {
            Ok(v)
        }
    };
    let mut w = Watch {
        override_reg: rd(override_reg(port))?,
        cntl: rd(cntl_reg(port))?,
        ..Watch::default()
    };
    for i in 0..bursts {
        if i > 0 {
            gap();
        }
        for _ in 0..per_burst {
            let o = rd(override_reg(port))?;
            let c = rd(cntl_reg(port))?;
            w.samples += 1;
            let lines_high = o & (SCL_IN | SDA_IN) == SCL_IN | SDA_IN;
            if o != w.override_reg || c != w.cntl || !lines_high || c & CNTL_BUSY != 0 {
                w.active += 1;
            }
        }
    }
    Ok(w)
}

/// One sensor at the probe.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SensorProbe {
    pub mfg: u16,
    pub die: u16,
    pub config: u16,
    /// Readings of the inputs with a shunt (others stay 0).
    pub inputs: [Reading; 3],
    /// The first bus error on this sensor, if any.
    pub error: Option<BusError>,
}

impl SensorProbe {
    pub const fn identified(&self) -> bool {
        self.mfg == MFG_ID_TI && self.die == DIE_ID_INA3221
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Probe {
    pub sensors: [SensorProbe; 2],
    pub board_mw: Option<u32>,
}

/// Why polling cannot start after a probe (`None`: it can).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollRefusal {
    /// A board sensor did not answer with TI / INA3221 ids (sensor index).
    NotIdentified(u8),
    /// A board input is not converting in the power-on configuration (sensor index).
    Config(u8),
    /// The board power was not believable at the probe.
    Implausible,
}

impl PollRefusal {
    pub const fn code(self) -> u32 {
        match self {
            Self::NotIdentified(s) => 0x10 | s as u32,
            Self::Config(s) => 0x20 | s as u32,
            Self::Implausible => 0x30,
        }
    }
}

/// Reads both sensors once: the IDs first, and only on a sensor whose IDs match, its
/// configuration and the inputs that have a shunt. The first bus error ends the probe.
#[inline(never)]
pub fn probe<R: RegisterIo, D: FnMut(u32)>(regs: &mut R, layout: &Layout, delay: &mut D) -> Probe {
    let mut p = Probe::default();
    'sensors: for (k, s) in layout.sensors.iter().enumerate() {
        let out = &mut p.sensors[k];
        let mut rd = |reg: u8, out: &mut SensorProbe| -> Option<u16> {
            match read_reg(regs, layout.port, s.addr, reg, delay) {
                Ok(v) => Some(v),
                Err(e) => {
                    out.error = Some(e);
                    None
                }
            }
        };
        let Some(mfg) = rd(REG_MFG_ID, out) else {
            break 'sensors;
        };
        out.mfg = mfg;
        let Some(die) = rd(REG_DIE_ID, out) else {
            break 'sensors;
        };
        out.die = die;
        if !out.identified() {
            continue;
        }
        let Some(config) = rd(REG_CONFIG, out) else {
            break 'sensors;
        };
        out.config = config;
        for input in 0..3u8 {
            if s.shunt_q8[usize::from(input)] == 0 {
                continue;
            }
            let Some(shunt_raw) = rd(shunt_reg(input), out) else {
                break 'sensors;
            };
            let Some(bus_raw) = rd(bus_reg(input), out) else {
                break 'sensors;
            };
            out.inputs[usize::from(input)] = Reading { shunt_raw, bus_raw };
        }
    }
    let reading = |i: Input| p.sensors[usize::from(i.sensor)].inputs[usize::from(i.input)];
    let board = layout.board.map(reading);
    p.board_mw = board_mw(layout, board);
    p
}

/// Whether the probe allows polling.
pub fn poll_refusal(layout: &Layout, p: &Probe) -> Option<PollRefusal> {
    // A bus error on either sensor, board input or not, means the port is not trustworthy.
    if let Some(k) = p.sensors.iter().position(|s| s.error.is_some()) {
        return Some(PollRefusal::NotIdentified(k as u8));
    }
    for i in layout.board {
        let s = &p.sensors[usize::from(i.sensor)];
        if !s.identified() || s.error.is_some() {
            return Some(PollRefusal::NotIdentified(i.sensor));
        }
        if !config_converts(s.config, i.input) {
            return Some(PollRefusal::Config(i.sensor));
        }
    }
    p.board_mw.map_or(Some(PollRefusal::Implausible), |_| None)
}

/// One poll: the shunt and bus registers of the two board inputs (four transactions).
#[inline(never)]
pub fn poll<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    layout: &Layout,
    delay: &mut D,
) -> Result<Option<u32>, BusError> {
    let mut r = [Reading::default(); 2];
    for (k, i) in layout.board.iter().enumerate() {
        let addr = layout.sensors[usize::from(i.sensor)].addr;
        r[k].shunt_raw = read_reg(regs, layout.port, addr, shunt_reg(i.input), delay)?;
        r[k].bus_raw = read_reg(regs, layout.port, addr, bus_reg(i.input), delay)?;
    }
    Ok(board_mw(layout, r))
}

/// Consecutive failed polls (errors or implausible values) after which polling stops.
pub const POLL_FAIL_LIMIT: u32 = 3;

/// Poll bookkeeping: counts, and when to stop for good.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Poller {
    pub good: u32,
    pub failed: u32,
    pub in_a_row: u32,
    /// Why polling stopped (a [`BusError::code`], or 0x40 for implausible values).
    pub stopped: Option<u32>,
}

impl Poller {
    /// Books one poll result; returns the power to publish.
    pub fn book(&mut self, result: Result<Option<u32>, BusError>) -> Option<u32> {
        if self.stopped.is_some() {
            return None;
        }
        match result {
            Ok(Some(mw)) => {
                self.good = self.good.saturating_add(1);
                self.in_a_row = 0;
                return Some(mw);
            }
            Ok(None) => {
                self.failed = self.failed.saturating_add(1);
                self.in_a_row += 1;
                if self.in_a_row >= POLL_FAIL_LIMIT {
                    self.stopped = Some(0x40);
                }
            }
            Err(e) => {
                self.failed = self.failed.saturating_add(1);
                self.in_a_row += 1;
                if e.contention() || self.in_a_row >= POLL_FAIL_LIMIT {
                    self.stopped = Some(e.code());
                }
            }
        }
        None
    }

    /// The [`note::SAMPLES`] word.
    pub fn samples_word(&self) -> u32 {
        self.good.min(0xffff) << 16 | self.failed.min(0xffff)
    }
}

#[cfg(test)]
#[path = "gp100_power_sensor_tests.rs"]
mod tests;
