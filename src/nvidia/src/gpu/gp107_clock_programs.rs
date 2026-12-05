//! Pascal clock programs for the legacy CLK unit's class 0x02 group.

use super::{
    gp107_clock_domains::ClockDomains, gp107_clock_points::VF_POINT_CAPACITY,
    gp107_clock_vfe::ClockVfe, rom_bit,
};
use nv_rs_abi::NvStatus;

const CLASS: u8 = 0x02;
const ROM_HEADER_BYTES: usize = 8;
const ROM_PROGRAM_BYTES: usize = 27;
const ROM_SLAVES_OFFSET: usize = 13;
const ROM_VFE_INDEX_OFFSET: usize = 25;
const SLAVE_COUNT: u8 = 4;
const VF_ENTRY_COUNT: u8 = 1;

const SLOT_COUNT: usize = 255;
const HEADER_BYTES: usize = 0x30;
const PROGRAM_BYTES: usize = 0xb0;
pub const GROUP_BYTES: usize = HEADER_BYTES + SLOT_COUNT * PROGRAM_BYTES;

const MASTER_RATIO: u8 = 0;
const MASTER_TABLE: u8 = 1;
const SLAVE: u8 = 2;
const PLL: u8 = 0;
const FLL: u8 = 2;

pub struct ClockPrograms<'a> {
    records: &'a [[u8; ROM_PROGRAM_BYTES]],
}

#[derive(Clone, Copy)]
pub enum VfSource {
    Frequency { max_mhz: u16, step_mhz: u8 },
    FllVoltage,
}

#[derive(Clone, Copy)]
pub struct VfProgram {
    pub program_index: u8,
    pub first: u16,
    pub last: u16,
    pub source: VfSource,
}

fn invalid() -> NvStatus {
    NvStatus::INVALID_ARGUMENT
}

fn write_u16(out: &mut [u8], offset: usize, value: u16) {
    let [lo, hi] = value.to_le_bytes();
    out[offset] = core::hint::black_box(lo);
    out[offset + 1] = core::hint::black_box(hi);
}

fn clock_source(flags: u8) -> u8 {
    (flags >> 4) & 7
}

impl<'a> ClockPrograms<'a> {
    /// Parse the GP107 single-rail clock programming table.
    pub fn from_rom(rom: &'a [u8]) -> Result<Self, NvStatus> {
        let bit = rom_bit::locate(rom, 0).map_err(|_| invalid())?;
        if bit.status != NvStatus::OK {
            return Err(bit.status);
        }
        let token = rom_bit::find_bit_token(rom, bit.offset, rom_bit::BitTokenId::Clock)?
            .filter(|token| token.data_version == 2)
            .ok_or(NvStatus::NOT_SUPPORTED)?;
        let address = rom_bit::parse_bit_clock_ptrs(rom, &token)?.clock_programming_ptr as usize;
        let table = rom
            .get(address..)
            .filter(|_| address != 0)
            .ok_or_else(invalid)?;
        let &[0x10, 8, 13, count, 3, SLAVE_COUNT, 2, VF_ENTRY_COUNT, ..] = table else {
            return Err(NvStatus::NOT_SUPPORTED);
        };
        if count == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let records_end = ROM_HEADER_BYTES + usize::from(count) * ROM_PROGRAM_BYTES;
        let records = table
            .get(ROM_HEADER_BYTES..records_end)
            .ok_or_else(invalid)?
            .as_chunks::<ROM_PROGRAM_BYTES>()
            .0;
        for record in records {
            let source = clock_source(record[0]);
            // `vbios_clock_programming_table_1x_entry` (0x0d B) types bytes 5..13 as
            // `u32 rsvd; u32 rsvd1;` and ignores them for FLL entries
            // (`CTCaer/switch-l4t-kernel-nvgpu@1ae0167` `include/nvgpu/bios.h:258-267`,
            // `clk/clk_prog.c:271-273`; no public source maps their VBIOS bitfields,
            // though `ctrl/ctrlclk.h:86-94` defines `ctrl_clk_clk_prog_1x_master_source_fll`
            // with `base_vfsmooth_volt_uv`, `max_vf_ramprate`, `max_freq_stepsize_mhz`).
            // Keep the zero check for all non-FLL rows.
            let unexpected_tail =
                source != FLL && record[5..ROM_SLAVES_OFFSET].iter().any(|&byte| byte != 0);
            if record[0] & 0x0f > SLAVE || source > FLL || unexpected_tail {
                return Err(NvStatus::NOT_SUPPORTED);
            }
        }
        Ok(Self { records })
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn validate_vfe(&self, vfe: &ClockVfe<'_>) -> Result<(), NvStatus> {
        for record in self.records {
            let index = record[ROM_VFE_INDEX_OFFSET];
            if record[0] & 0x0f != SLAVE && index != u8::MAX && !vfe.has_equation(index) {
                return Err(NvStatus::NOT_SUPPORTED);
            }
        }
        Ok(())
    }

    pub fn slave_ratio(&self, program: u8, domain: u8) -> Option<u8> {
        let record = self.records.get(usize::from(program))?;
        if record[0] & 0x0f != MASTER_RATIO {
            return None;
        }
        record[ROM_SLAVES_OFFSET..ROM_VFE_INDEX_OFFSET]
            .as_chunks::<3>()
            .0
            .iter()
            .find(|entry| entry[0] == domain && entry[1] != 0)
            .map(|entry| entry[1])
    }

    /// Visit V/F point ranges in their PMU allocation order. The class 0x05
    /// group must use the same order, including the ranges allocated by FLL.
    pub fn visit_vf_programs(
        &self,
        domains: &ClockDomains<'_>,
        fll_point_count: u8,
        mut visitor: impl FnMut(VfProgram) -> Result<(), NvStatus>,
    ) -> Result<(), NvStatus> {
        let mut next = 0u16;
        let mut visited = [0u8; SLOT_COUNT.div_ceil(8)];
        for domain in domains
            .domains()
            .filter(|domain| domain.master_index.is_none())
        {
            let Some((first, last)) = domain.program_range else {
                continue;
            };
            let mut previous_max = 0u16;
            for program_index in first..=last {
                let index = usize::from(program_index);
                let record = self.records.get(index).ok_or_else(invalid)?;
                let bit = 1 << (index % 8);
                if record[0] & 0x0f == SLAVE || visited[index / 8] & bit != 0 {
                    return Err(NvStatus::NOT_SUPPORTED);
                }
                visited[index / 8] |= bit;

                let max_mhz = u16::from_le_bytes([record[1], record[2]]);
                let lower_bound = previous_max;
                previous_max = max_mhz;
                if record[ROM_VFE_INDEX_OFFSET] == u8::MAX {
                    continue;
                }
                let source = clock_source(record[0]);
                let (point_source, count) = if source == FLL {
                    (VfSource::FllVoltage, u16::from(fll_point_count))
                } else {
                    let step_mhz = if source == PLL { record[4] } else { 0 };
                    let count = if step_mhz == 0 {
                        1
                    } else {
                        let span = max_mhz
                            .checked_sub(lower_bound)
                            .and_then(|span| span.checked_sub(1))
                            .ok_or(NvStatus::NOT_SUPPORTED)?;
                        1 + span / u16::from(step_mhz)
                    };
                    (VfSource::Frequency { max_mhz, step_mhz }, count)
                };
                if count == 0 || usize::from(next) + usize::from(count) > VF_POINT_CAPACITY {
                    return Err(NvStatus::NOT_SUPPORTED);
                }
                visitor(VfProgram {
                    program_index,
                    first: next,
                    last: next + count - 1,
                    source: point_source,
                })?;
                next += count;
            }
        }
        Ok(())
    }

    pub fn serialize_group(
        &self,
        domains: &ClockDomains<'_>,
        fll_point_count: u8,
        out: &mut [u8],
    ) -> Result<(), NvStatus> {
        if out.len() != GROUP_BYTES {
            return Err(invalid());
        }
        let zero = core::hint::black_box(0);
        for byte in out.iter_mut() {
            *byte = core::hint::black_box(zero);
        }

        out[0] = CLASS;
        out[1] = u8::MAX;
        out[2] = CLASS;
        write_u16(out, 4, self.records.len() as u16);
        out[0x28] = SLAVE_COUNT;
        out[0x29] = VF_ENTRY_COUNT;
        for (index, record) in self.records.iter().enumerate() {
            out[8 + index / 8] |= 1 << (index % 8);
            let start = HEADER_BYTES + index * PROGRAM_BYTES;
            let row = &mut out[start..start + PROGRAM_BYTES];
            let usage = record[0] & 0x0f;
            row[0] = match usage {
                MASTER_RATIO => 3,
                MASTER_TABLE => 4,
                _ => 1,
            };
            row[6] = clock_source(record[0]);
            row[8] = record[1];
            row[9] = record[2];
            if row[6] == PLL {
                row[0x0a] = record[3];
                row[0x0b] = record[4];
            }
            if usage == SLAVE {
                continue;
            }
            row[0x0d] = record[0] >> 7;
            row[0x0e] = record[ROM_VFE_INDEX_OFFSET];
            // The firmware consumes a byte-sized VFE index and two aligned
            // 16-bit V/F point indices. Byte 0x0f is alignment padding.
            write_u16(row, 0x10, u16::MAX);
            write_u16(row, 0x12, u16::MAX);
            for (slot, entry) in record[ROM_SLAVES_OFFSET..ROM_VFE_INDEX_OFFSET]
                .as_chunks::<3>()
                .0
                .iter()
                .enumerate()
            {
                if usage == MASTER_RATIO {
                    let offset = 0x5d + slot * 2;
                    row[offset] = entry[0];
                    row[offset + 1] = entry[1];
                } else {
                    let offset = 0x5e + slot * 4;
                    row[offset] = entry[0];
                    write_u16(
                        row,
                        offset + 2,
                        u16::from_le_bytes([entry[1], entry[2]]) & 0x3fff,
                    );
                }
            }
        }

        self.visit_vf_programs(domains, fll_point_count, |program| {
            let start = HEADER_BYTES + usize::from(program.program_index) * PROGRAM_BYTES;
            write_u16(out, start + 0x10, program.first);
            write_u16(out, start + 0x12, program.last);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn vf_point_allocator_uses_the_class_05_capacity() {
        let mut rom = [0u8; 0x100];
        let bit = 0x20;
        let header = &mut rom[bit..bit + 12];
        header.copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 1, 12, 6, 1, 0]);
        header[11] = 0u8.wrapping_sub(header.iter().fold(0u8, |sum, &b| sum.wrapping_add(b)));
        rom[bit + 12..bit + 18].copy_from_slice(&[b'C', 2, 16, 0, 0x50, 0]);
        rom[0x58..0x5c].copy_from_slice(&0x80u32.to_le_bytes());
        rom[0x80..0x87].copy_from_slice(&[0x10, 7, 9, 9, 2, 0, 0]);
        for (record, (usage, program)) in rom[0x87..0xd8].as_chunks_mut::<9>().0.iter_mut().zip([
            (1, 0),
            (2, 0),
            (1, 1),
            (2, 0),
            (2, 0),
            (0, 0),
            (0, 0),
            (1, 2),
            (2, 0),
        ]) {
            record[0] = usage;
            record[1] = program;
            record[2] = program;
        }
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let mut records = [[0; ROM_PROGRAM_BYTES]; 3];
        records[0][4] = 1;
        records[1][ROM_VFE_INDEX_OFFSET] = u8::MAX;

        for (first_count, second_count, expected) in [
            (256u16, 1u16, Ok(())),
            (2047, 1, Ok(())),
            (2047, 2, Err(NvStatus::NOT_SUPPORTED)),
        ] {
            records[0][1..3].copy_from_slice(&first_count.to_le_bytes());
            records[2][1..3].copy_from_slice(&second_count.to_le_bytes());
            records[2][4] = 1;
            let mut next = 0;
            let actual =
                ClockPrograms { records: &records }.visit_vf_programs(&domains, 1, |program| {
                    assert_eq!(program.first, next);
                    next = program.last + 1;
                    Ok(())
                });
            assert_eq!(actual, expected);
            if actual.is_ok() {
                assert_eq!(next, first_count + second_count);
            }
        }
    }

    fn make_clock_programs_rom(records: &[[u8; ROM_PROGRAM_BYTES]]) -> std::vec::Vec<u8> {
        let mut rom = std::vec![0u8; 0x600];
        let bit = 0x20usize;
        let header = &mut rom[bit..bit + 12];
        header.copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 1, 12, 6, 1, 0]);
        header[11] = 0u8.wrapping_sub(header.iter().fold(0u8, |sum, &b| sum.wrapping_add(b)));
        rom[bit + 12..bit + 18].copy_from_slice(&[b'C', 2, 16, 0, 0x50, 0]);
        // BIT 'C' +0x08 -> ClockDomains @ 0x80, +0x0c -> ClockPrograms @ 0x100.
        rom[0x58..0x5c].copy_from_slice(&0x80u32.to_le_bytes());
        rom[0x5c..0x60].copy_from_slice(&0x100u32.to_le_bytes());
        rom[0x80..0x87].copy_from_slice(&[0x10, 7, 9, 9, 2, 0, 0]);
        for (record, (usage, first, last, master)) in
            rom[0x87..0xd8].as_chunks_mut::<9>().0.iter_mut().zip([
                (1u8, 0u8, 0u8, 0u8), // 0 GPC2 -> prog 0 (FLL master)
                (2, 1, 1, 0),         // 1 XBAR2 -> prog 1 (FLL slave, master 0)
                (1, 3, 3, 0),         // 2 MCLK -> prog 3 (PLL master)
                (2, 2, 2, 0),         // 3 SYS2 -> prog 2 (FLL slave, master 0)
                (2, 4, 4, 7),         // 4 -> prog 4 (ONE_SOURCE slave)
                (0, 0, 0, 0),
                (0, 0, 0, 0),
                (1, 5, 5, 0), // 7 -> prog 5 (ONE_SOURCE master)
                (2, 4, 4, 2),
            ])
        {
            record[0] = usage;
            record[1] = first;
            record[2] = last;
            record[3] = master;
        }

        rom[0x100..0x108].copy_from_slice(&[
            0x10,
            ROM_HEADER_BYTES as u8,
            ROM_SLAVES_OFFSET as u8,
            records.len() as u8,
            3,
            SLAVE_COUNT,
            2,
            VF_ENTRY_COUNT,
        ]);
        for (idx, rec) in records.iter().enumerate() {
            let off = 0x108 + idx * ROM_PROGRAM_BYTES;
            rom[off..off + ROM_PROGRAM_BYTES].copy_from_slice(rec);
        }
        rom
    }

    #[test]
    fn fll_rows_accept_p40_source_specific_bytes_while_non_fll_rows_still_reject() {
        let p40_fll_tail = [0x20u8, 0xa1, 0x07, 0x00, 0x2e, 0x00, 0x00, 0x00];
        let mut base = [[0u8; ROM_PROGRAM_BYTES]; 6];

        // 0: P40 GPC master-ratio FLL (flags 0xa0, max 3822 MHz, 500000 / 46, XBAR 97%, SYS 90%).
        base[0][0] = 0xa0;
        base[0][1..3].copy_from_slice(&3822u16.to_le_bytes());
        base[0][5..13].copy_from_slice(&p40_fll_tail);
        base[0][13..16].copy_from_slice(&[1, 97, 0]);
        base[0][16..19].copy_from_slice(&[3, 90, 0]);
        base[0][19..25].fill(0xff);
        base[0][25..27].copy_from_slice(&[0x07, 0x4a]);

        // 1: P40 XBAR slave FLL (flags 0x22, max 3695 MHz, 500000 / 46).
        base[1][0] = 0x22;
        base[1][1..3].copy_from_slice(&3695u16.to_le_bytes());
        base[1][5..13].copy_from_slice(&p40_fll_tail);
        base[1][13..27].fill(0xff);

        // 2: P40 SYS slave FLL (flags 0x22, max 3417 MHz, 500000 / 46).
        base[2][0] = 0x22;
        base[2][1..3].copy_from_slice(&3417u16.to_le_bytes());
        base[2][5..13].copy_from_slice(&p40_fll_tail);
        base[2][13..27].fill(0xff);

        // 3: MCLK master-table PLL (flags 0x81, max 3615 MHz, zero tail).
        base[3][0] = 0x81;
        base[3][1..3].copy_from_slice(&3615u16.to_le_bytes());
        base[3][13..25].fill(0xff);
        base[3][25..27].copy_from_slice(&[0x33, 0xff]);

        // 4: Slave ONE_SOURCE (flags 0x12, zero tail).
        base[4][0] = 0x12;
        base[4][1..3].copy_from_slice(&810u16.to_le_bytes());
        base[4][13..27].fill(0xff);

        // 5: Master-table ONE_SOURCE (flags 0x11, max 405 MHz, zero tail).
        base[5][0] = 0x11;
        base[5][1..3].copy_from_slice(&405u16.to_le_bytes());
        base[5][13..25].fill(0xff);
        base[5][25..27].copy_from_slice(&[0x16, 0xff]);

        let rom = make_clock_programs_rom(&base);
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let programs = ClockPrograms::from_rom(&rom).unwrap();
        assert_eq!(programs.len(), 6);
        assert_eq!(programs.slave_ratio(0, 1), Some(97));
        assert_eq!(programs.slave_ratio(0, 3), Some(90));

        let mut total_points = 0u16;
        programs
            .visit_vf_programs(&domains, 80, |prog| {
                total_points += prog.last - prog.first + 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(total_points, 82); // 80 FLL + 1 MCLK PLL + 1 ONE_SOURCE

        // Any nonzero byte in 5..13 on PLL, ONE_SOURCE, or empty rows must still be rejected.
        for (row_idx, flags) in [(3usize, 0x81u8), (4, 0x12), (5, 0x11), (5, 0x00)] {
            for tail_offset in 5..ROM_SLAVES_OFFSET {
                let mut bad = base;
                bad[row_idx][0] = flags;
                bad[row_idx][tail_offset] = 1;
                let bad_rom = make_clock_programs_rom(&bad);
                assert_eq!(
                    ClockPrograms::from_rom(&bad_rom).err(),
                    Some(NvStatus::NOT_SUPPORTED),
                    "expected non-FLL row flags={flags:#x} offset={tail_offset} to fail"
                );
            }
        }
    }

    #[test]
    #[ignore = "requires the GP107 board ROM and a PMU capture from NVIDIA's driver"]
    fn gp107_clock_programs_match_stock() {
        let rom = std::fs::read(std::env::var_os("GP107_BOARD_ROM").unwrap()).unwrap();
        let dir = std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let capture = std::fs::read(dir.join("group_0d_02_07f3f0.bin")).unwrap();
        let fll_capture = std::fs::read(dir.join("group_0d_04_07ebc0.bin")).unwrap();
        let programs = ClockPrograms::from_rom(&rom).unwrap();
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let mut output = std::vec![0u8; GROUP_BYTES];
        programs
            .serialize_group(&domains, fll_capture[0x18], &mut output)
            .unwrap();
        assert_eq!(output.len(), capture.len());
        for (offset, (&actual, stock)) in output.iter().zip(capture).enumerate() {
            if offset >= HEADER_BYTES {
                let within_row = (offset - HEADER_BYTES) % PROGRAM_BYTES;
                let row_type = output[offset - within_row];
                let master_padding = matches!(row_type, 3 | 4) && within_row == 0x0f;
                let table_padding =
                    row_type == 4 && matches!(within_row, 0x5f | 0x63 | 0x67 | 0x6b);
                if master_padding || table_padding {
                    assert_eq!(actual, 0, "CLK class 0x02 padding offset {offset:#x}");
                    continue;
                }
            }
            assert_eq!(actual, stock, "CLK class 0x02 offset {offset:#x}");
        }
    }
}
