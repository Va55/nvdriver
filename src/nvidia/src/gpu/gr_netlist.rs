//! Bounds-checked borrowed GR netlist catalog, matching original032983's
//! first matching id lookup. Decoding, selected-firmware provenance and Falcon
//! authentication remain separate. Header word0 is deliberately uninterpreted.
#[derive(Clone, Copy)]
pub struct Limits {
    pub max_bytes: usize,
    pub max_regions: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Header,
    Budget,
    RegionBounds,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region<'a> {
    pub id: u32,
    pub offset: u32,
    pub bytes: &'a [u8],
}
pub struct Netlist<'a> {
    bytes: &'a [u8],
    count: u32,
}
fn word(bytes: &[u8], offset: usize) -> u32 {
    crate::le::idx::u32(bytes, offset)
}
impl<'a> Netlist<'a> {
    pub fn parse(bytes: &'a [u8], limits: Limits) -> Result<Self, Error> {
        if bytes.len() > limits.max_bytes {
            return Err(Error::Budget);
        }
        if bytes.len() < 8 {
            return Err(Error::Header);
        }
        let count = word(bytes, 4);
        if count > limits.max_regions {
            return Err(Error::Budget);
        }
        let header = (count as usize)
            .checked_mul(12)
            .and_then(|n| n.checked_add(8))
            .ok_or(Error::Header)?;
        if header > bytes.len() {
            return Err(Error::Header);
        }
        for index in 0..count as usize {
            let entry = 8 + index * 12;
            let size = word(bytes, entry + 4) as usize;
            let offset = word(bytes, entry + 8) as usize;
            if offset.checked_add(size).is_none_or(|end| end > bytes.len()) {
                return Err(Error::RegionBounds);
            }
        }
        Ok(Self { bytes, count })
    }
    pub fn header_word0(&self) -> u32 {
        word(self.bytes, 0)
    }
    pub fn region_count(&self) -> u32 {
        self.count
    }
    pub fn regions(&self) -> impl Iterator<Item = Region<'a>> + '_ {
        (0..self.count as usize).map(|index| {
            let entry = 8 + index * 12;
            let size = word(self.bytes, entry + 4) as usize;
            let offset = word(self.bytes, entry + 8);
            Region {
                id: word(self.bytes, entry),
                offset,
                bytes: &self.bytes[offset as usize..offset as usize + size],
            }
        })
    }
    /// Original032983 returns the first matching id, including duplicate ids.
    /// Absence corresponds to its executed0xffff status, not a null region.
    pub fn get(&self, id: u32) -> Option<Region<'a>> {
        self.regions().find(|region| region.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_catalog(
        buf: &mut [u8],
        word0: u32,
        entries: &[(u32, u32, u32)],
        payload: &[u8],
    ) -> usize {
        buf[0..4].copy_from_slice(&word0.to_le_bytes());
        buf[4..8].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        let mut pos = 8;
        for &(id, size, offset) in entries {
            buf[pos..pos + 4].copy_from_slice(&id.to_le_bytes());
            buf[pos + 4..pos + 8].copy_from_slice(&size.to_le_bytes());
            buf[pos + 8..pos + 12].copy_from_slice(&offset.to_le_bytes());
            pos += 12;
        }
        buf[pos..pos + payload.len()].copy_from_slice(payload);
        pos + payload.len()
    }

    #[test]
    fn parse_rejects_budget_header_and_region_bounds_violations() {
        let limits = Limits {
            max_bytes: 64,
            max_regions: 2,
        };

        // Total byte budget exceeded (checked even if header is too short or valid).
        assert_eq!(
            Netlist::parse(&[0u8; 65], limits).err(),
            Some(Error::Budget)
        );

        // Short header (< 8 bytes).
        assert_eq!(Netlist::parse(&[0u8; 7], limits).err(), Some(Error::Header));

        // Region count exceeds max_regions.
        let mut too_many = [0u8; 8];
        too_many[4..8].copy_from_slice(&3u32.to_le_bytes());
        assert_eq!(Netlist::parse(&too_many, limits).err(), Some(Error::Budget));

        // Header table truncated (count = 2 needs 8 + 24 = 32 bytes, only 31 supplied).
        let mut trunc_table = [0u8; 31];
        trunc_table[4..8].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            Netlist::parse(&trunc_table, limits).err(),
            Some(Error::Header)
        );

        // Region end exceeds buffer length.
        let mut buf = [0u8; 64];
        let len = write_catalog(&mut buf, 0x1234, &[(7, 5, 20)], &[1, 2, 3, 4]);
        assert_eq!(
            Netlist::parse(&buf[..len], limits).err(),
            Some(Error::RegionBounds)
        );

        // Region offset + size overflows or exceeds buffer length.
        let len = write_catalog(&mut buf, 0x1234, &[(7, u32::MAX, 16)], &[0; 4]);
        assert_eq!(
            Netlist::parse(&buf[..len], limits).err(),
            Some(Error::RegionBounds)
        );
    }

    #[test]
    fn parse_handles_empty_catalog_duplicate_ids_and_zero_length_boundary_region() {
        let limits = Limits {
            max_bytes: 256,
            max_regions: 8,
        };

        let mut buf = [0u8; 64];
        let empty_len = write_catalog(&mut buf, 0xdead_beef, &[], &[]);
        let empty = Netlist::parse(&buf[..empty_len], limits).expect("empty catalog parses");
        assert_eq!(empty.header_word0(), 0xdead_beef);
        assert_eq!(empty.region_count(), 0);
        assert_eq!(empty.regions().count(), 0);
        assert_eq!(empty.get(0), None);

        // 3 entries -> header is 8 + 36 = 44 bytes; payload starts at offset 44 (len 6 -> total 50).
        let payload = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60];
        let len = write_catalog(
            &mut buf,
            0xcafe_babe,
            &[
                (9, 2, 44),  // first entry with id 9
                (9, 4, 46),  // duplicate id 9 (must not shadow first in get())
                (12, 0, 50), // zero-length region at exact buffer end
            ],
            &payload,
        );
        let netlist = Netlist::parse(&buf[..len], limits).expect("catalog parses");
        assert_eq!(netlist.header_word0(), 0xcafe_babe);
        assert_eq!(netlist.region_count(), 3);

        let mut iter = netlist.regions();
        let r0 = iter.next().unwrap();
        let r1 = iter.next().unwrap();
        let r2 = iter.next().unwrap();
        assert_eq!(iter.next(), None);
        assert_eq!(
            r0,
            Region {
                id: 9,
                offset: 44,
                bytes: &[0x10, 0x20],
            }
        );
        assert_eq!(
            r1,
            Region {
                id: 9,
                offset: 46,
                bytes: &[0x30, 0x40, 0x50, 0x60],
            }
        );
        assert_eq!(
            r2,
            Region {
                id: 12,
                offset: 50,
                bytes: &[],
            }
        );
        assert_eq!(netlist.get(9), Some(r0));
        assert_eq!(netlist.get(12), Some(r2));
        assert_eq!(netlist.get(99), None);
    }
}
