//! GP104 posted physical function, single memory group (580.178.04).
use super::{find_bit_token, locate, table_slice, BitTokenEntry, BitTokenId};
use crate::gpu::{
    display::REG_PDISP_FUSE_1373A0, gddr5x_timings::DramType, gddr5x_timings::FBPA_FBIO_BROADCAST,
    gr_golden::is_pri_error, registers::RegisterIo,
};
use crate::le;
use nv_rs_abi::NvStatus;

const STRAP: u32 = 0x10ebb0;
const BOUNDS: NvStatus = NvStatus(0x37);
fn token_data(rom: &[u8], token: BitTokenEntry, packed_bytes: usize) -> Option<&[u8]> {
    rom.get(token.data_ptr as usize..)?.get(..packed_bytes)
}
struct VirtualFields<'a> {
    records: &'a [u8],
    stride: usize,
    count: usize,
}
impl<'a> VirtualFields<'a> {
    fn at(rom: &'a [u8], pointer: u32) -> Option<Self> {
        let data = rom.get(pointer as usize..)?;
        let header = data.get(..3)?;
        (pointer != 0).then_some(Self {
            records: &data[3..],
            stride: usize::from(header[1]),
            count: usize::from(header[2]),
        })
    }
    // Packed read size is independent of VBIOS stride; `index < self.count` guards trailing ROM.
    fn record(&self, index: usize, width: usize) -> Option<&[u8]> {
        let off = (index < self.count).then(|| index.checked_mul(self.stride))??;
        self.records.get(off..)?.get(..width)
    }
}
fn read_register(io: &mut impl RegisterIo, address: u32) -> Result<u32, NvStatus> {
    let v = io.read32(address)?;
    (!is_pri_error(v))
        .then_some(v)
        .ok_or(crate::rmapi::status::INVALID_STATE)
}
// _nv000354rm reads the V1 Virtual Fields token. With no decoded selector 5,
// the GP104 HAL _nv060177rm returns the low five bits of the memory strap.
fn read_strap(
    rom: &[u8],
    token: Option<BitTokenEntry>,
    io: &mut impl RegisterIo,
) -> Result<u32, NvStatus> {
    let direct = |io: &mut _| read_register(io, STRAP).map(|word| word & 31);
    // _nv037435rm reads the packed payload even when V1 declares fewer bytes.
    let pointers = token.and_then(|t| match (t.data_version, t.data_size) {
        (1, _) => token_data(rom, t, 6)
            .map(|d| (u32::from(le::idx::u16(d, 0)), u32::from(le::idx::u16(d, 2)))),
        (2, 12..) => token_data(rom, t, 12).map(|d| (le::idx::u32(d, 0), le::idx::u32(d, 4))),
        _ => None,
    });
    let Some((field_ptr, register_ptr)) = pointers else {
        return direct(io);
    };
    let Some((fields, registers)) =
        VirtualFields::at(rom, field_ptr).zip(VirtualFields::at(rom, register_ptr))
    else {
        return direct(io);
    };
    let mut value: Option<u32> = None;
    for i in 0..fields.count {
        let Some(field) = fields.record(i, 3) else {
            break;
        };
        let bits = le::idx::u16(field, 1);
        // _nv000354rm (0x266349..0x26638f) unpacks reg before filtering field[0], breaking on OOB.
        let Some(reg) = registers.record(usize::from(bits >> 10), 13) else {
            break;
        };
        if field[0] != 5 {
            continue;
        }
        let (low, high) = (u32::from(bits & 31), u32::from((bits >> 5) & 31));
        if high < low {
            continue;
        }
        let word = match (reg[0] >> 5, (reg[0] >> 3) & 3) {
            (1, 2) => {
                let addr = le::idx::u32(reg, 1);
                // _nv029027rm / _nv029045rm: check JTAG status before reading FUSE aperture.
                if (0x21001..0x22000).contains(&addr) {
                    read_register(io, REG_PDISP_FUSE_1373A0)?;
                }
                read_register(io, addr)?
            }
            // Selectors that return 0 in _nv000919rm.
            (0 | 3 | 6 | 7, _) | (_, 3) | (4 | 5, 1 | 2) => 0,
            // stock divergence SD-3222: narrow, indexed, and VGA virtual-register descriptors unimplemented.
            _ => return Err(NvStatus::NOT_SUPPORTED),
        };
        let width = high - low + 1;
        let field_value = (word >> low) & (((1u64 << width) - 1) as u32);
        value = Some(value.unwrap_or(0).checked_shl(width).unwrap_or(0) | field_value);
    }
    value.map_or_else(|| direct(io), Ok)
}
/// RAM technology cached by MemorySystem PreInitLocked for the posted P4.
/// Falls back to GP104's FBIO decoder if the memory table is missing; unknown is 0.
pub fn gp104_ram_type(rom: &[u8], io: &mut impl RegisterIo) -> Result<u32, NvStatus> {
    let location = locate(rom, 0).map_err(|_| BOUNDS)?;
    if location.status != NvStatus::OK {
        return Err(location.status);
    }
    let virtual_token = find_bit_token(rom, location.offset, BitTokenId::Virtual)?;
    let memory_token = find_bit_token(rom, location.offset, BitTokenId::Memory)?;
    // _nv037435rm token errors propagated by _nv060116rm before MemorySystem RAM probe.
    if memory_token.is_some_and(|t| t.data_version == 3 && t.data_size < 33)
        || virtual_token.is_some_and(|t| t.data_version == 2 && t.data_size < 12)
    {
        return Err(NvStatus(0x40));
    }
    let table = memory_token.and_then(|m| {
        // _nv037435rm (0x261bf4..0x261c15): v3 requires data_size >= 33, then unpacks "1b11d" (45 B).
        let packed = match (m.data_version, m.data_size) {
            (2, 13..15) => 13,
            (2, 15..29) => 15,
            (2, 29..) => 29,
            (3, 33..) => 45,
            _ => return None,
        };
        let d = token_data(rom, m, packed)?;
        let ptr = if m.data_version == 2 {
            u32::from(le::idx::u16(d, 3))
        } else {
            le::idx::u32(d, 5)
        };
        parse_memory_table((ptr != 0).then(|| rom.get(ptr as usize..)).flatten()?)
    });
    if let Some((entries, stride)) = table {
        let strap = read_strap(rom, virtual_token, io)?;
        return Ok(group_zero_ram_type(entries, stride, strap));
    }
    let mode = (read_register(io, FBPA_FBIO_BROADCAST)? & 15) as u8;
    // The GP104 binder stops at _nv045288rm; later chips add modes 12..15.
    Ok(if mode < 12 {
        DramType::from_fbio_ddr_mode(mode).nv2080_ram_type()
    } else {
        0
    })
}
// _nv000180rm packed format validation; invalid/OOB/unpopulated tables fall back to FBIO.
fn parse_memory_table(table: &[u8]) -> Option<(&[u8], usize)> {
    let h = table.get(..5)?;
    if h[0] != 0x10 || h[1] < 5 || !matches!(h[2], 4 | 5 | 7..=12 | 14) {
        return None;
    }
    let (start, stride) = (usize::from(h[1]), usize::from(h[2]));
    let entries = table_slice(table, 0, start, stride, usize::from(h[3]))?.get(start..)?;
    let has_entry = entries.chunks_exact(stride).any(|r| r[0] & 15 != 15);
    has_entry.then_some((entries, stride))
}
fn group_zero_ram_type(entries: &[u8], stride: usize, strap: u32) -> u32 {
    const TYPES: [u32; 16] = [3, 7, 11, 8, 12, 14, 15, 13, 16, 17, 18, 22, 20, 21, 0, 0];
    let mut selected = 0;
    for record in entries.chunks_exact(stride) {
        let kind = usize::from(record[0] & 15);
        let group_and_strap = record.get(4).copied().unwrap_or(0);
        let number = (record[0] >> 4) | (group_and_strap & 16);
        if kind != 15 && group_and_strap & 15 == 0 && u32::from(number) == strap {
            selected = TYPES[kind];
        }
    }
    selected
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::rmapi::status::INVALID_STATE;
    struct MockIo<'a>(&'a [(u32, u32)]);
    impl RegisterIo for MockIo<'_> {
        fn read32(&mut self, addr: u32) -> Result<u32, NvStatus> {
            let (&(want, val), rest) = self.0.split_first().expect("unexpected read");
            assert_eq!(addr, want, "read order mismatch");
            self.0 = rest;
            Ok(val)
        }
        fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
            panic!("unexpected write");
        }
    }
    fn run_io(
        reads: &[(u32, u32)],
        f: impl FnOnce(&mut MockIo<'_>) -> Result<u32, NvStatus>,
    ) -> Result<u32, NvStatus> {
        let mut io = MockIo(reads);
        let res = f(&mut io);
        assert!(io.0.is_empty(), "unconsumed reads: {:?}", io.0);
        res
    }
    fn build_rom(tokens: &[(BitTokenId, u8, u16, u16)]) -> [u8; 256] {
        let mut rom = [0u8; 256];
        le::set::u16(&mut rom, 0x10, 0xb8ff);
        le::set::u32(&mut rom, 0x12, 0x0054_4942);
        le::idx::copy(&mut rom[0x18..0x1b], &[12, 6, tokens.len() as u8]);
        let sum = (0x10..0x1b).fold(0u8, |a, i| a.wrapping_add(rom[i]));
        rom[0x1b] = sum.wrapping_neg();
        for (i, &(id, ver, size, ptr)) in tokens.iter().enumerate() {
            let o = 0x1c + i * 6;
            le::idx::copy(&mut rom[o..o + 2], &[id as u8, ver]);
            le::set::u16(&mut rom, o + 2, size);
            le::set::u16(&mut rom, o + 4, ptr);
        }
        rom
    }
    fn vtok(data_version: u8, data_size: u16, data_ptr: u32) -> Option<BitTokenEntry> {
        Some(BitTokenEntry {
            id: b'V',
            data_version,
            data_size,
            data_ptr,
        })
    }
    #[test]
    fn direct_and_virtual_straps_stride_and_faults() {
        let (vreg, fuse, jtag, tok) = (0x1234, 0x21004, REG_PDISP_FUSE_1373A0, vtok(1, 6, 1));
        let cp = |b: &mut [u8], i: usize, d: &[u8]| le::idx::copy(&mut b[i..i + d.len()], d);
        let s = |r: &[u8], t, io: &[(u32, u32)]| run_io(io, |m| read_strap(r, t, m));
        let mut rom = [0u8; 80];
        cp(&mut rom, 1, &[8, 0, 24, 0]);
        cp(&mut rom, 8, &[1, 3, 1, 5, 0x80, 0]);
        cp(&mut rom, 24, &[1, 13, 1, 0x30]);
        le::set::u32(&mut rom, 28, vreg);
        for (t, addr) in [(None, STRAP), (tok, vreg)] {
            for err in [0xbad0_0103, u32::MAX] {
                assert_eq!(s(&rom, t, &[(addr, err)]), Err(INVALID_STATE));
            }
            assert_eq!(s(&rom, t, &[(addr, 3)]), Ok(3));
        }
        // Virtual v2 token (u32 pointers at +0/+4) & out-of-count register index guard.
        le::set::u32(&mut rom, 64, 8);
        le::set::u32(&mut rom, 68, 24);
        assert_eq!(s(&rom, vtok(2, 12, 64), &[(vreg, 6)]), Ok(6));
        rom[40] = 0x30;
        le::set::u32(&mut rom, 41, 0xdead_beef);
        cp(&mut rom, 8, &[1, 3, 1, 5, 0x80, 0x04]);
        assert_eq!(s(&rom, tok, &[(STRAP, 9)]), Ok(9));
        // Nonzero-index wider stride (field 5>3, reg 15>13) locks JTAG-before-fuse order.
        let wide = [1, 5, 2, 1, 0, 0, 0, 0, 5, 0x82, 0x04, 0xaa, 0xbb];
        cp(&mut rom, 8, &wide);
        cp(&mut rom, 24, &[1, 15, 2]);
        rom[42] = 0x30;
        le::set::u32(&mut rom, 43, fuse);
        assert_eq!(s(&rom, tok, &[(jtag, 0), (fuse, 0b1_0100)]), Ok(5));
        assert_eq!(s(&rom, tok, &[(jtag, 0xbad0_0001)]), Err(INVALID_STATE));
        // Multi-selector-5 concat (2+3b, high<low skipped, and 32b shift-out) + OOB reg break.
        cp(&mut rom, 24, &[1, 13, 1, 0x30]);
        le::set::u32(&mut rom, 28, vreg);
        cp(&mut rom, 8, &[1, 3, 3, 5, 0x20, 0, 5, 0x01, 0, 5, 0x40, 0]);
        assert_eq!(s(&rom, tok, &[(vreg, 0b10), (vreg, 0b101)]), Ok(0b10101));
        cp(&mut rom, 8, &[1, 3, 2, 5, 0x20, 0, 5, 0xe0, 0x03]);
        let x = 0x1234_5678;
        assert_eq!(s(&rom, tok, &[(vreg, 0b11), (vreg, x)]), Ok(x));
        cp(&mut rom, 8, &[1, 3, 2, 1, 0x00, 0xfc, 5, 0x80, 0x00]);
        assert_eq!(s(&rom, tok, &[(STRAP, 7)]), Ok(7));
    }
    #[test]
    fn ram_type_table_mapping_fallback_and_errors() {
        let fbio = FBPA_FBIO_BROADCAST;
        let ram = |r: &[u8], io: &[(u32, u32)]| run_io(io, |m| gp104_ram_type(r, m));
        assert_eq!(ram(&[0u8; 2], &[]), Err(BOUNDS));
        use BitTokenId::{Memory, Virtual};
        for tok in [(Virtual, 2, 11, 0x40), (Memory, 3, 32, 0x40)] {
            assert_eq!(ram(&build_rom(&[tok]), &[]), Err(NvStatus(0x40)));
        }
        // Group 0 wins without reading FBIO: GDDR5 (3->8), HBM2 (6->15), GDDR5X (8->16).
        let mut rom = build_rom(&[(Memory, 2, 13, 0x40)]);
        le::set::u16(&mut rom, 0x43, 0x80);
        let rows = [
            0x10, 5, 5, 4, 0, 0x13, 0, 0, 0, 0, 0x26, 0, 0, 0, 0, 0x38, 0, 0, 0, 0, 0x48, 0, 0, 0,
            1,
        ];
        le::idx::copy(&mut rom[0x80..0x99], &rows);
        for (strap, want) in [(1, 8), (2, 15), (3, 16), (4, 0)] {
            assert_eq!(ram(&rom, &[(STRAP, strap)]), Ok(want));
        }
        // Memory v3 (data_size=33, u32 ptr at +5): 45 B decodes, 44 B skips strap -> FBIO.
        let mut v3 = build_rom(&[(Memory, 3, 33, 211)]);
        le::set::u32(&mut v3, 216, 0x80);
        le::idx::copy(&mut v3[0x80..0x99], &rows);
        assert_eq!(ram(&v3, &[(STRAP, 3)]), Ok(16));
        assert_eq!(ram(&v3[..255], &[(fbio, 4)]), Ok(8));
        // Unpopulated, invalid-header, OOB, and missing tables skip strap read -> FBIO (< 12).
        for (hdr, mode, want) in [
            (&[0x10, 5, 5, 1, 0, 0x1f][..], 4, 8),
            (&[0x20, 5, 5, 1], 7, 15),
            (&[0x10, 5, 5, 255], 8, 16),
            (&[0x10, 5, 5, 255], 12, 0),
        ] {
            le::idx::copy(&mut rom[0x80..0x80 + hdr.len()], hdr);
            assert_eq!(ram(&rom, &[(fbio, mode)]), Ok(want));
        }
        assert_eq!(ram(&build_rom(&[]), &[(fbio, 8)]), Ok(16));
    }
}
