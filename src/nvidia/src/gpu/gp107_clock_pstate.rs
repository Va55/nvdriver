//! GP107 performance bounds and power base-clock requests from BIT P v2.

use super::{gp107_voltage, rom_bit};
use crate::le;
use nv_rs_abi::NvStatus;

const CLOCK_DOMAINS: usize = 8;
const DOMAIN_SLOTS: usize = CLOCK_DOMAINS + 1;
const PSTATE_HEADER_BYTES: usize = 10;
const PSTATE_BASE_BYTES: usize = 3;
const CLOCK_BYTES: usize = 6;
const PSTATE_BYTES: usize = PSTATE_BASE_BYTES + DOMAIN_SLOTS * CLOCK_BYTES;
// BIT 'P' v2 +0x38: Nouveau v6.8 vpstate.c:28-39. 16-byte v2.0 header observed on GP102 only.
const BASE_CLOCK_POINTER: usize = 0x38;
const BASE_CLOCK_HEADER_GP102: u8 = 0x10;
const BASE_CLOCK_HEADER_GP107: u8 = 0x12;
// VPState 2.0 row: a base entry (header byte 2), then header byte 5 clock entries of
// header byte 4 bytes each. `from_rom` admits only the 1 / 4 / 10 layout.
const BASE_CLOCK_BASE_BYTES: usize = 1;
const BASE_CLOCK_ENTRY_BYTES: usize = 4;
const BASE_CLOCK_COUNT: usize = 10;
const BASE_CLOCK_RECORD_BYTES: usize =
    BASE_CLOCK_BASE_BYTES + BASE_CLOCK_COUNT * BASE_CLOCK_ENTRY_BYTES;
const FREQUENCY_MASK: u32 = 0x3fff;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClockBounds {
    pub nominal_mhz: u16,
    pub min_mhz: u16,
    pub max_mhz: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PcieBounds {
    pub nominal: u16,
    pub min: u16,
    pub max: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Pstate {
    pub id: u8,
    pub clocks: [ClockBounds; CLOCK_DOMAINS],
    /// The last GP107 domain stores a PCIe rate code instead of MHz.
    pub pcie: PcieBounds,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BoostClock {
    pub pstate_id: u8,
    pub frequency_mhz: u32,
}

pub struct ClockPstates<'a> {
    records: &'a [[u8; PSTATE_BYTES]],
    boost_record: &'a [u8; BASE_CLOCK_RECORD_BYTES],
    turbo_record: Option<&'a [u8; BASE_CLOCK_RECORD_BYTES]>,
    initial_id: u8,
}

fn decode_bounds(record: &[u8; PSTATE_BYTES], domain: usize) -> (u16, u16, u16) {
    let offset = PSTATE_BASE_BYTES + domain * CLOCK_BYTES;
    let nominal = le::idx::u16(record, offset);
    let limits = le::idx::u32(record, offset + 2);
    (
        nominal & FREQUENCY_MASK as u16,
        (limits & FREQUENCY_MASK) as u16,
        ((limits >> 14) & FREQUENCY_MASK) as u16,
    )
}

impl<'a> ClockPstates<'a> {
    pub fn from_rom(rom: &'a [u8]) -> Result<Self, NvStatus> {
        let power = gp107_voltage::locate_token_v2(rom, rom_bit::BitTokenId::Perf)?;
        let pstates = gp107_voltage::table_slice(rom, power, 0)?;
        let &[0x50, 10, 3, count, 6, 9, _, initial_level, ..] = pstates else {
            return Err(NvStatus::NOT_SUPPORTED);
        };
        let last = PSTATE_HEADER_BYTES + usize::from(count) * PSTATE_BYTES;
        let records = pstates
            .get(PSTATE_HEADER_BYTES..last)
            .ok_or(NvStatus::INVALID_ARGUMENT)?
            .as_chunks::<PSTATE_BYTES>()
            .0;
        let mut levels = 0u16;
        for record in records.iter().filter(|record| record[0] != u8::MAX) {
            let bit = 1u16
                .checked_shl(u32::from(record[0]))
                .filter(|bit| levels & bit == 0)
                .ok_or(NvStatus::INVALID_ARGUMENT)?;
            levels |= bit;
            for domain in 0..DOMAIN_SLOTS {
                let (nominal, min, max) = decode_bounds(record, domain);
                if min > nominal || nominal > max {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
            }
        }
        if levels & 1u16.checked_shl(u32::from(initial_level)).unwrap_or(0) == 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }

        let base = gp107_voltage::table_slice(rom, power, BASE_CLOCK_POINTER)?;
        // Byte 6 = base boost index, byte 7 = factory boost index on 16-byte GP102
        // VPState 2.0 header (observed on GP102 only; Nouveau vpstate.c:52-72 is v1.0).
        let &[0x20, header_len @ (BASE_CLOCK_HEADER_GP102 | BASE_CLOCK_HEADER_GP107), 1, count, 4, 10, boost_index, turbo_index, ..] =
            base
        else {
            return Err(NvStatus::NOT_SUPPORTED);
        };
        let header_bytes = usize::from(header_len);
        let last = header_bytes + usize::from(count) * BASE_CLOCK_RECORD_BYTES;
        let rows = base
            .get(header_bytes..last)
            .ok_or(NvStatus::INVALID_ARGUMENT)?
            .as_chunks::<BASE_CLOCK_RECORD_BYTES>()
            .0;
        let boost_record = rows
            .get(usize::from(boost_index))
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        if levels & 1u16.checked_shl(u32::from(boost_record[0])).unwrap_or(0) == 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let turbo_record = if header_len == BASE_CLOCK_HEADER_GP102 && turbo_index != u8::MAX {
            let row = rows
                .get(usize::from(turbo_index))
                .filter(|row| row[0] == boost_record[0])
                .ok_or(NvStatus::INVALID_ARGUMENT)?;
            Some(row)
        } else {
            None
        };

        Ok(Self {
            records,
            boost_record,
            turbo_record,
            initial_id: 0xf - initial_level,
        })
    }

    pub fn initial_id(&self) -> u8 {
        self.initial_id
    }

    /// The performance engine indexes the enabled states in ROM order.
    pub fn highest_target(&self) -> u32 {
        self.records
            .iter()
            .filter(|record| record[0] != u8::MAX)
            .count() as u32
            - 1
    }

    pub fn state_by_id(&self, id: u8) -> Option<Pstate> {
        let level = 0xfu8.checked_sub(id)?;
        let index = self.records.iter().position(|record| record[0] == level)?;
        self.state(index as u8)
    }

    /// Index the original table, whose reserved rows still occupy a slot.
    pub fn state(&self, rom_index: u8) -> Option<Pstate> {
        let record = self.records.get(usize::from(rom_index))?;
        if record[0] == u8::MAX {
            return None;
        }
        let (nominal, min, max) = decode_bounds(record, CLOCK_DOMAINS);
        Some(Pstate {
            id: 0xf - record[0],
            clocks: core::array::from_fn(|domain| {
                let (nominal_mhz, min_mhz, max_mhz) = decode_bounds(record, domain);
                ClockBounds {
                    nominal_mhz,
                    min_mhz,
                    max_mhz,
                }
            }),
            pcie: PcieBounds { nominal, min, max },
        })
    }

    /// Clock `clock_slot` of a VPState 2.0 row: the dword after the base entry at
    /// `4 * clock_slot`, bits 13:0 in MHz. A zero value means the clock is absent.
    ///
    /// Evidence class: static analysis of 580.178.04 `_nv013055rm` (reported on
    /// PR #530): it reads the dword at base entry size + 4 * k and keeps bits 13:0
    /// as the clock and its presence test. Bits 27:14 hold a second 14-bit value,
    /// which this reader does not use.
    fn decode_vpstate_slot(
        record: &[u8; BASE_CLOCK_RECORD_BYTES],
        clock_slot: usize,
    ) -> Option<BoostClock> {
        if clock_slot >= BASE_CLOCK_COUNT {
            return None;
        }
        let offset = BASE_CLOCK_BASE_BYTES + clock_slot * BASE_CLOCK_ENTRY_BYTES;
        let value = le::idx::u32(record, offset) & FREQUENCY_MASK;
        (value != 0).then_some(BoostClock {
            pstate_id: 0xf - record[0],
            frequency_mhz: value,
        })
    }

    /// Return the requested base clock in a slot of the selected boost row.
    pub fn boost_clock(&self, clock_slot: usize) -> Option<BoostClock> {
        Self::decode_vpstate_slot(self.boost_record, clock_slot)
    }

    /// Return the VBIOS factory boost clock from the GP102 VPState 2.0 boost index, when present.
    pub fn turbo_boost_clock(&self, clock_slot: usize) -> Option<BoostClock> {
        Self::decode_vpstate_slot(self.turbo_record?, clock_slot)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    #[ignore = "requires the board ROM and a transition descriptor log from NVIDIA's driver"]
    fn stock_board_pstate_clock_bounds() {
        let rom = std::fs::read(std::env::var_os("GP107_BOARD_ROM").unwrap()).unwrap();
        let capture =
            std::fs::read_to_string(std::env::var_os("GP107_STOCK_CLOCK_DESCRIPTORS").unwrap())
                .unwrap();
        let pstates = ClockPstates::from_rom(&rom).unwrap();
        assert_eq!(pstates.highest_target(), 3);
        let mut phases = capture.split("clock apply target=").skip(1);
        let mut next_phase = || {
            let phase = phases.next().unwrap();
            let mut words = phase
                .lines()
                .skip(1)
                .filter_map(|line| line.split_once(':'))
                .flat_map(|(_, data)| data.split_whitespace())
                .map(|word| u32::from_str_radix(word.trim_start_matches("0x"), 16).unwrap());
            let index = u8::try_from(words.next().unwrap()).unwrap();
            let _ = words.next().unwrap();
            let _ = words.next().unwrap();
            assert_eq!(words.next(), Some(0x1ff));
            let frequencies: [u32; CLOCK_DOMAINS] = core::array::from_fn(|_| words.next().unwrap());
            (index, frequencies, words.next().unwrap())
        };

        let (boot_index, boot_khz, boot_pcie) = next_phase();
        let boot = pstates.state(boot_index).unwrap();
        assert_eq!(boot.id, 8);
        assert_eq!(boot.id, pstates.initial_id());
        assert_eq!(
            boot.clocks.map(|clock| u32::from(clock.min_mhz) * 1000),
            boot_khz
        );
        assert_eq!(u32::from(boot.pcie.min), boot_pcie);

        let (active_index, active_khz, active_pcie) = next_phase();
        let active = pstates.state(active_index).unwrap();
        assert_eq!(active.id, 0);
        assert_eq!(active.clocks[0].max_mhz, 3088);
        assert_eq!(
            u32::from(active.clocks[2].nominal_mhz) * 1000,
            active_khz[2]
        );
        assert_eq!(u32::from(active.clocks[7].max_mhz) * 1000, active_khz[7]);
        assert_eq!(u32::from(active.pcie.nominal), active_pcie);

        let (reset_index, reset_khz, reset_pcie) = next_phase();
        assert_eq!(reset_index, boot_index);
        assert_eq!(
            boot.clocks.map(|clock| u32::from(clock.nominal_mhz) * 1000),
            reset_khz,
        );
        assert_eq!(u32::from(boot.pcie.nominal), reset_pcie);
        assert!(pstates.state(3).is_none());
        assert!(pstates.state(6).is_none());
        assert_eq!(
            pstates.boost_clock(0),
            Some(BoostClock {
                pstate_id: active.id,
                frequency_mhz: 2428,
            }),
        );
        assert_eq!(pstates.boost_clock(1), None);
    }

    #[test]
    fn gp102_16_byte_vpstate_header_selects_factory_boost_clock() {
        let make_rom = |header_len: u8, turbo_idx: u8, vp2_lvl: u8| {
            let mut rom = super::super::gp107_voltage::test_rom::synthetic_bit_rom(
                0x1000,
                0x100,
                &[(b'P', 2, 0x40, 0x0200)],
            );
            rom[0x200..0x204].copy_from_slice(&0x0300u32.to_le_bytes());
            rom[0x238..0x23c].copy_from_slice(&0x0500u32.to_le_bytes());

            // PState 5.0: P8 (lvl 7) and P0 (lvl 15), initial_level = 7.
            rom[0x300..0x30a].copy_from_slice(&[0x50, 10, 3, 2, 6, 9, 0, 7, 0, 5]);
            let mut write_pstate = |slot: usize, lvl: u8, mhz: u16| {
                let off = 0x30a + slot * PSTATE_BYTES;
                rom[off] = lvl;
                for d in 0..DOMAIN_SLOTS {
                    let co = off + PSTATE_BASE_BYTES + d * CLOCK_BYTES;
                    rom[co..co + 2].copy_from_slice(&mhz.to_le_bytes());
                    let lim = u32::from(mhz) | (u32::from(mhz) << 14);
                    rom[co + 2..co + 6].copy_from_slice(&lim.to_le_bytes());
                }
            };
            write_pstate(0, 7, 1215);
            write_pstate(1, 15, 3822);

            // VPState 2.0 at 0x500: 3 records, base=0 (2960 MHz), turbo=turbo_idx.
            let h = usize::from(header_len);
            rom[0x500..0x508].copy_from_slice(&[0x20, header_len, 1, 3, 4, 10, 0, turbo_idx]);
            for b in &mut rom[0x508..0x500 + h] {
                *b = 0xff;
            }
            let mut write_vp = |idx: usize, lvl: u8, mhz: u32| {
                let off = 0x500 + h + idx * BASE_CLOCK_RECORD_BYTES;
                rom[off] = lvl;
                // Both 14-bit fields equal, as in the GP10x images in the PR #530 survey.
                let word = mhz | (mhz << 14);
                rom[off + 1..off + 5].copy_from_slice(&word.to_le_bytes());
            };
            write_vp(0, 15, 2960);
            write_vp(1, 15, 2960);
            write_vp(2, vp2_lvl, 3164);
            rom
        };

        let rom102 = make_rom(0x10, 2, 15);
        let ps = ClockPstates::from_rom(&rom102).unwrap();
        assert_eq!(ps.initial_id(), 8);
        assert_eq!(ps.highest_target(), 1);
        assert_eq!(
            ps.boost_clock(0),
            Some(BoostClock {
                pstate_id: 0,
                frequency_mhz: 2960,
            })
        );
        assert_eq!(
            ps.turbo_boost_clock(0),
            Some(BoostClock {
                pstate_id: 0,
                frequency_mhz: 3164,
            })
        );

        // 18-byte GP107 header leaves turbo_boost_clock disabled.
        let rom107 = make_rom(0x12, 2, 15);
        let ps107 = ClockPstates::from_rom(&rom107).unwrap();
        assert_eq!(ps107.boost_clock(0).unwrap().frequency_mhz, 2960);
        assert_eq!(ps107.turbo_boost_clock(0), None);

        // 0xff sentinel explicitly denotes absent factory turbo boost (None).
        let rom_none = make_rom(0x10, 0xff, 15);
        assert_eq!(
            ClockPstates::from_rom(&rom_none)
                .unwrap()
                .turbo_boost_clock(0),
            None
        );
        // Non-0xff mismatched P-state level or out-of-range turbo index fails closed.
        let rom_mismatch = make_rom(0x10, 2, 7);
        assert_eq!(
            ClockPstates::from_rom(&rom_mismatch).err(),
            Some(NvStatus::INVALID_ARGUMENT)
        );
        let rom_oob = make_rom(0x10, 9, 15);
        assert_eq!(
            ClockPstates::from_rom(&rom_oob).err(),
            Some(NvStatus::INVALID_ARGUMENT)
        );
    }

    fn vpstate_row(lvl: u8, clocks: &[u32]) -> [u8; BASE_CLOCK_RECORD_BYTES] {
        let mut row = [0u8; BASE_CLOCK_RECORD_BYTES];
        row[0] = lvl;
        for (k, word) in clocks.iter().enumerate() {
            let off = BASE_CLOCK_BASE_BYTES + k * BASE_CLOCK_ENTRY_BYTES;
            row[off..off + 4].copy_from_slice(&word.to_le_bytes());
        }
        row
    }

    #[test]
    fn vpstate_clock_is_the_low_14_bits_of_its_dword() {
        let mhz = |row: &[u8; BASE_CLOCK_RECORD_BYTES], k| {
            ClockPstates::decode_vpstate_slot(row, k).map(|clock| clock.frequency_mhz)
        };
        // GTX 1080 Ti: 2960 and 3164 MHz GPC2CLK, both fields equal.
        let row = vpstate_row(15, &[2960 | (2960 << 14), 3164 | (3164 << 14)]);
        assert_eq!(
            ClockPstates::decode_vpstate_slot(&row, 0),
            Some(BoostClock {
                pstate_id: 0,
                frequency_mhz: 2960,
            })
        );
        assert_eq!(mhz(&row, 1), Some(3164));
        // 2961 is not a multiple of 4: the u16 at slot offset 2, times 4, read 2960.
        let row = vpstate_row(15, &[2961 | (2961 << 14)]);
        assert_eq!(mhz(&row, 0), Some(2961));
        // Bits 14 and 15 (and the rest above 13) are not part of the clock.
        let row = vpstate_row(15, &[2960 | 0x0000_c000]);
        assert_eq!(mhz(&row, 0), Some(2960));
        let row = vpstate_row(15, &[2960 | 0xffff_c000]);
        assert_eq!(mhz(&row, 0), Some(2960));
        // Bits 13:0 decide presence: only the upper field set is an absent clock.
        let row = vpstate_row(15, &[2960 << 14]);
        assert_eq!(mhz(&row, 0), None);
        // Every clock of the row is addressable; past the last one is not.
        let mut words = [0u32; BASE_CLOCK_COUNT];
        words[BASE_CLOCK_COUNT - 1] = 1215;
        let row = vpstate_row(15, &words);
        assert_eq!(mhz(&row, BASE_CLOCK_COUNT - 1), Some(1215));
        assert_eq!(mhz(&row, BASE_CLOCK_COUNT), None);
    }
}
