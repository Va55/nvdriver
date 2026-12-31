//! Legacy PERF temperature input for the GP107 voltage-frequency curve.

use super::{gp107_voltage, rom_bit};
use crate::le;
use nv_rs_abi::NvStatus;

const DEVICE_POINTER: usize = 0x14;
const CHANNEL_POINTER: usize = 0x48;
const VBIOS_DEVICE_BYTES: usize = 3;
const VBIOS_CHANNEL_BYTES: usize = 5;
const DEVICE_HEADER_BYTES: usize = 0x10;
const CHANNEL_HEADER_BYTES: usize = 0x30;
const DEVICE_BYTES: usize = 0x20;
const CHANNEL_BYTES: usize = 0x30;
pub const DEVICE_GROUP_BYTES: usize = DEVICE_HEADER_BYTES + 32 * DEVICE_BYTES;
pub const CHANNEL_GROUP_BYTES: usize = CHANNEL_HEADER_BYTES + 255 * CHANNEL_BYTES;

const DISABLED: u8 = 0;
const GPU_DEVICE: u8 = 1;
const DEVICE_CHANNEL: u8 = 1;
const SCALE_ONE: u16 = 1 << 8;

pub struct ClockThermal<'a> {
    devices: &'a [[u8; VBIOS_DEVICE_BYTES]],
    channels: &'a [[u8; VBIOS_CHANNEL_BYTES]],
}

impl<'a> ClockThermal<'a> {
    pub fn from_rom(rom: &'a [u8]) -> Result<Self, NvStatus> {
        let token = gp107_voltage::locate_token_v2(rom, rom_bit::BitTokenId::Perf)?;
        let device_table = gp107_voltage::table_slice(rom, token, DEVICE_POINTER)?;
        let channel_table = gp107_voltage::table_slice(rom, token, CHANNEL_POINTER)?;
        let &[0x10, 4, 3, device_count, ..] = device_table else {
            return Err(NvStatus::NOT_SUPPORTED);
        };
        let &[0x10, 9, 5, channel_count, ..] = channel_table else {
            return Err(NvStatus::NOT_SUPPORTED);
        };
        if device_count == 0 || device_count > 32 || channel_count == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let devices = device_table
            .get(4..4 + usize::from(device_count) * VBIOS_DEVICE_BYTES)
            .ok_or(NvStatus::INVALID_ARGUMENT)?
            .as_chunks::<VBIOS_DEVICE_BYTES>()
            .0;
        let channels = channel_table
            .get(9..9 + usize::from(channel_count) * VBIOS_CHANNEL_BYTES)
            .ok_or(NvStatus::INVALID_ARGUMENT)?
            .as_chunks::<VBIOS_CHANNEL_BYTES>()
            .0;
        if !le::idx::eq(&devices[0], &[GPU_DEVICE, 0, 0])
            || devices[1..].iter().any(|row| row[0] != DISABLED)
            || channels[0][0] != DEVICE_CHANNEL
        {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        for row in channels.iter().filter(|row| row[0] != DISABLED) {
            let &[DEVICE_CHANNEL, 0, provider @ 0..=3, sensor, flags] = row else {
                return Err(NvStatus::NOT_SUPPORTED);
            };
            if sensor > 0x0f || flags & 0x3f != 1 {
                return Err(NvStatus::NOT_SUPPORTED);
            }
            // The direct GPU provider selected by the device channel owns the
            // limits and calibration. Only this VBIOS channel format is used.
            if provider != sensor {
                return Err(NvStatus::NOT_SUPPORTED);
            }
        }
        Ok(Self { devices, channels })
    }

    /// True when `index` addresses an enabled thermal channel in this ROM.
    pub(super) fn has_channel(&self, index: u8) -> bool {
        self.channels
            .get(usize::from(index))
            .is_some_and(|row| row[0] != DISABLED)
    }

    /// Serialize GPU thermal devices (SD-3845: zeroes extended type-1 fields
    /// that stock leaves uninitialized).
    pub fn serialize_devices(&self, out: &mut [u8]) -> Result<(), NvStatus> {
        if out.len() != DEVICE_GROUP_BYTES {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        gp107_voltage::init_boardobj_header(out, 1, 1, 0x22, 1);
        out[8] = 1;
        out[DEVICE_HEADER_BYTES] = self.devices[0][0];
        // The stride-three VBIOS entry has no extended GPU device fields.
        // NVIDIA's parser leaves those fields uninitialized, and the
        // firmware's type-one constructor consumes only the base object.
        Ok(())
    }

    pub fn serialize_channels(&self, out: &mut [u8]) -> Result<(), NvStatus> {
        if out.len() != CHANNEL_GROUP_BYTES {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let slots = self
            .channels
            .iter()
            .rposition(|row| row[0] != DISABLED)
            .ok_or(NvStatus::NOT_SUPPORTED)?
            + 1;
        gp107_voltage::init_boardobj_header(out, 2, 1, 0x23, slots as u16);
        for (index, channel) in self.channels.iter().enumerate() {
            if channel[0] == DISABLED {
                continue;
            }
            out[8 + index / 8] |= 1 << (index % 8);
            let start = CHANNEL_HEADER_BYTES + index * CHANNEL_BYTES;
            let row = &mut out[start..start + CHANNEL_BYTES];
            let provider = channel[2];
            row[0] = DEVICE_CHANNEL;
            row[4] = 1; // Apply the channel scale and offset.
            le::idx::put_u16(row, 6, SCALE_ONE);
            row[0x0a] = 1; // Clamp to the provider's physical range.
                           // GP107's GPU temperature HAL supplies one range for the
                           // aggregate provider and the signed sensor range for the others.
            let (min, max) = if provider == 0 {
                (-40i32 * 256, 135i32 * 256)
            } else {
                (-256i32 * 256, 256i32 * 256 - 8)
            };
            le::idx::put_u32(row, 0x0c, min as u32);
            le::idx::put_u32(row, 0x10, max as u32);
            row[0x1c] = channel[3];
            row[0x24] = channel[1];
            row[0x25] = provider;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    #[ignore = "requires the GP107 board ROM and a PMU capture from NVIDIA's drivers"]
    fn gp107_clock_thermal_matches_stock() {
        let rom = std::fs::read(std::env::var_os("GP107_BOARD_ROM").unwrap()).unwrap();
        let dir = std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let thermal = ClockThermal::from_rom(&rom).unwrap();
        let mut devices = std::vec![0; DEVICE_GROUP_BYTES];
        let mut channels = std::vec![0; CHANNEL_GROUP_BYTES];
        thermal.serialize_devices(&mut devices).unwrap();
        thermal.serialize_channels(&mut channels).unwrap();
        let stock_devices = std::fs::read(dir.join("group_14_22_03c4b0.bin")).unwrap();
        assert_eq!(devices.len(), stock_devices.len());
        for (offset, (actual, stock)) in devices.into_iter().zip(stock_devices).enumerate() {
            // The native GPU serializer writes the old ROM's uninitialized
            // extended fields at 6..9 and 0xa..0x18 in its one device row.
            let row = offset.wrapping_sub(DEVICE_HEADER_BYTES);
            if matches!(row, 6..=8 | 0x0a..=0x17) {
                assert_eq!(actual, 0, "THERM class 0x22 unused offset {offset:#x}");
                continue;
            }
            assert_eq!(actual, stock, "THERM class 0x22 offset {offset:#x}");
        }
        let stock_channels = std::fs::read(dir.join("group_14_23_0394b0.bin")).unwrap();
        assert_eq!(channels.len(), stock_channels.len());
        for (offset, (actual, stock)) in channels.into_iter().zip(stock_channels).enumerate() {
            assert_eq!(actual, stock, "THERM class 0x23 offset {offset:#x}");
        }
    }

    #[test]
    fn serialize_devices_zeroes_extended_bytes_in_nonzero_buffer() {
        let mut rom =
            super::super::gp107_voltage::test_rom::synthetic_pascal_clock_and_perf_rom(0x50);

        rom[0x240 + DEVICE_POINTER..0x240 + DEVICE_POINTER + 4]
            .copy_from_slice(&0x0400u32.to_le_bytes());
        rom[0x240 + CHANNEL_POINTER..0x240 + CHANNEL_POINTER + 4]
            .copy_from_slice(&0x0420u32.to_le_bytes());
        rom[0x400..0x407].copy_from_slice(&[0x10, 4, 3, 1, GPU_DEVICE, 0, 0]);
        rom[0x420..0x429].copy_from_slice(&[0x10, 9, 5, 1, 0, 0, 0, 0, 0]);
        rom[0x429..0x42e].copy_from_slice(&[DEVICE_CHANNEL, 0, 0, 0, 1]);

        let thermal = ClockThermal::from_rom(&rom).unwrap();
        let mut devices = std::vec![0xaau8; DEVICE_GROUP_BYTES];
        thermal.serialize_devices(&mut devices).unwrap();
        let row = &devices[DEVICE_HEADER_BYTES..DEVICE_HEADER_BYTES + DEVICE_BYTES];
        assert!(row[6..=8].iter().all(|&b| b == 0));
        assert!(row[0x0a..=0x17].iter().all(|&b| b == 0));
    }
}
