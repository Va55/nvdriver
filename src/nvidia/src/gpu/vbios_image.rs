//! Shared checked view of a PROM VBIOS image and its tables.

use core::ops::RangeInclusive;

use crate::gpu::rom_bit::{BitDirHeader, BitTokenId};

const IMAGE_BYTES: u32 = 0x10_0000;
/// A header with another count is no BIT header.
const BIT_TOKENS: RangeInclusive<usize> = 1..=64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VbiosError {
    /// A read failed: nothing is known about the data.
    Unread,
    /// The VBIOS does not have it.
    Absent,
    /// A version or a size that the reader does not know.
    Version,
    /// It leaves the image or its token.
    Bounds,
}

/// `Ok(None)` for what the VBIOS does not have.
pub fn if_present<T>(result: Result<T, VbiosError>) -> Result<Option<T>, VbiosError> {
    match result {
        Err(VbiosError::Absent) => Ok(None),
        result => result.map(Some),
    }
}

/// `Ok(None)` for what the VBIOS does not have or what the reader can't use. A failed read stays an
/// error.
pub fn if_usable<T>(result: Result<T, VbiosError>) -> Result<Option<T>, VbiosError> {
    match result {
        Err(VbiosError::Unread) => Err(VbiosError::Unread),
        result => Ok(result.ok()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    pub version: u8,
    pub at: u32,
    pub size: u16,
}

/// An identity token from the BIT directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdentityToken {
    pub version: u8,
    pub at: u32,
    pub size: u16,
}

#[derive(Clone, Copy, Debug)]
pub struct TableRule {
    pub sizes: fn(u8) -> Option<(u8, u8)>,
    pub max_count: u8,
}

/// What the header bytes from 3 on hold, after the version, the header size and the entry size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// The entry count.
    Plain,
    /// The entry count, then the size and the count of the sub-entries.
    CountFirst,
    /// The size and the count of the sub-entries, then the entry count.
    CountLast,
}

/// A row has `entry_size` bytes, then `sub_count` sub-entries, then `tail` more bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Table {
    pub at: u32,
    pub version: u8,
    pub header_size: u8,
    pub entry_size: u8,
    pub count: u8,
    pub sub_size: u8,
    pub sub_count: u8,
    pub tail: u16,
}

// All sizes and counts are bytes and `at` is inside the image, so no sum here can overflow.
impl Table {
    fn stride(self) -> u32 {
        u32::from(self.entry_size)
            + u32::from(self.sub_size) * u32::from(self.sub_count)
            + u32::from(self.tail)
    }

    fn row(self, index: u8) -> u32 {
        self.at + u32::from(self.header_size) + self.stride() * u32::from(index)
    }

    /// The address of a row, `None` past the last one and when the row leaves the image.
    pub fn entry(self, index: u8) -> Option<u32> {
        let at = self.row(index);
        (index < self.count && at + self.stride() <= IMAGE_BYTES).then_some(at)
    }

    /// The rows up to the first one that leaves the image.
    pub fn entries(self) -> impl Iterator<Item = u32> {
        (0..self.count).map_while(move |index| self.entry(index))
    }

    /// The address of a sub-entry of the row at `entry`.
    pub fn sub(self, entry: u32, index: u8) -> Result<u32, VbiosError> {
        (index < self.sub_count)
            .then(|| {
                entry + u32::from(self.entry_size) + u32::from(self.sub_size) * u32::from(index)
            })
            .ok_or(VbiosError::Bounds)
    }

    /// The address of the `tail` bytes of the row at `entry`.
    pub fn tail_of(self, entry: u32) -> u32 {
        entry + self.stride() - u32::from(self.tail)
    }

    /// Refuses a table with a row that leaves the image.
    pub fn whole(self) -> Result<Self, VbiosError> {
        (self.row(self.count) <= IMAGE_BYTES)
            .then_some(self)
            .ok_or(VbiosError::Bounds)
    }

    /// Header size, entry size, entry count, sub-entry size and sub-entry count.
    pub fn form(self) -> [u8; 5] {
        [
            self.header_size,
            self.entry_size,
            self.count,
            self.sub_size,
            self.sub_count,
        ]
    }
}

/// Reads aligned 32-bit PROM words. Failed reads and PRI fault words are `None`.
pub struct VbiosImage<R> {
    read: R,
    bit: BitDirHeader,
    chain: ImageChain,
    filter_pri_faults: bool,
    scan_unread: bool,
}

impl<R: FnMut(u32) -> Option<u32>> VbiosImage<R> {
    pub(crate) fn from_bit_header(read: R, bit: BitDirHeader, filter_pri_faults: bool) -> Self {
        Self {
            read,
            bit,
            chain: ImageChain::default(),
            filter_pri_faults,
            scan_unread: false,
        }
    }

    pub fn open(read: R, filter_pri_faults: bool) -> Result<Self, VbiosError> {
        Self::open_with_checksum(read, filter_pri_faults, true, true)
    }

    /// Opens an identity-only view without checksum or expansion-ROM discovery reads. The first
    /// BIT signature counts: when its sizes are not usable, there is no BIT header.
    pub fn open_identity(read: R, filter_pri_faults: bool) -> Result<Self, VbiosError> {
        Self::open_with_checksum(read, filter_pri_faults, false, false)
    }

    fn open_with_checksum(
        mut read: R,
        filter_pri_faults: bool,
        verify_checksum: bool,
        scan_chain: bool,
    ) -> Result<Self, VbiosError> {
        let unread = core::cell::Cell::new(false);
        let strict = core::cell::Cell::new(false);
        let cached_at = core::cell::Cell::new(u32::MAX);
        let cached_word = core::cell::Cell::new(None);
        let mut byte = |at: usize| -> Option<u8> {
            if at >= IMAGE_BYTES as usize {
                return None;
            }
            let aligned = (at as u32) & !3;
            let word = if cached_at.get() == aligned {
                cached_word.get()
            } else {
                let word = read(aligned);
                cached_at.set(aligned);
                cached_word.set(word);
                word
            };
            let Some(word) = word else {
                unread.set(true);
                return None;
            };
            if strict.get() && filter_pri_faults && super::bar0_poll::is_pri_error_word(word) {
                unread.set(true);
                return None;
            }
            Some((word >> ((at & 3) * 8)) as u8)
        };
        let mut bit = None;
        for at in 0..=0x1000 - 12 {
            let Some(header) = BitDirHeader::read_with(&mut byte, at, IMAGE_BYTES as usize) else {
                continue;
            };
            let header = Some(header).filter(|h| BIT_TOKENS.contains(&h.token_count));
            if verify_checksum {
                bit = header.and_then(|h| h.validate(&mut byte, IMAGE_BYTES as usize));
            } else {
                bit = header.filter(|h| h.has_valid_sizes());
            }
            if bit.is_some() || !verify_checksum {
                break;
            }
        }
        let Some(bit) = bit else {
            drop(byte);
            return Err(if unread.get() {
                VbiosError::Unread
            } else {
                VbiosError::Absent
            });
        };
        cached_at.set(u32::MAX);
        cached_word.set(None);
        strict.set(true);
        if verify_checksum && bit.validate(&mut byte, IMAGE_BYTES as usize).is_none() {
            drop(byte);
            return Err(if unread.get() {
                VbiosError::Unread
            } else {
                VbiosError::Absent
            });
        }
        let scan_unread = unread.replace(false);
        let chain = if scan_chain {
            ImageChain::read(&mut byte)
        } else {
            ImageChain::default()
        };
        drop(byte);
        if unread.get() {
            return Err(VbiosError::Unread);
        }
        Ok(Self {
            read,
            bit,
            chain,
            filter_pri_faults,
            scan_unread,
        })
    }

    /// Refuses an image with a failed read before its BIT header: an earlier header may be there.
    pub fn complete(self) -> Result<Self, VbiosError> {
        (!self.scan_unread)
            .then_some(self)
            .ok_or(VbiosError::Unread)
    }

    fn byte(&mut self, at: u32) -> Result<u8, VbiosError> {
        Ok((self.word(at)? >> ((at & 3) * 8)) as u8)
    }

    /// The aligned word that holds byte `at`, with one read.
    pub fn word(&mut self, at: u32) -> Result<u32, VbiosError> {
        if at >= IMAGE_BYTES {
            return Err(VbiosError::Bounds);
        }
        let word = (self.read)(at & !3).ok_or(VbiosError::Unread)?;
        if self.filter_pri_faults && super::bar0_poll::is_pri_error_word(word) {
            return Err(VbiosError::Unread);
        }
        Ok(word)
    }

    pub fn u8(&mut self, at: u32) -> Result<u8, VbiosError> {
        self.byte(at)
    }
    pub fn u16(&mut self, at: u32) -> Result<u16, VbiosError> {
        let next = at.checked_add(1).ok_or(VbiosError::Bounds)?;
        Ok(u16_of(self.byte(at)?, self.byte(next)?))
    }
    pub fn u32(&mut self, at: u32) -> Result<u32, VbiosError> {
        let next = at.checked_add(2).ok_or(VbiosError::Bounds)?;
        Ok(u32::from(self.u16(at)?) | u32::from(self.u16(next)?) << 16)
    }
    pub fn bytes<const N: usize>(&mut self, at: u32) -> Result<[u8; N], VbiosError> {
        let mut bytes = [0; N];
        for (byte, at) in bytes.iter_mut().zip(at..) {
            *byte = self.byte(at)?;
        }
        Ok(bytes)
    }

    pub fn token(
        &mut self,
        id: BitTokenId,
        versions: RangeInclusive<u8>,
        min_size: u16,
    ) -> Result<Token, VbiosError> {
        let bit = self.bit;
        let mut unread = false;
        let mut rd = |at| match self.byte(at as u32) {
            Ok(value) => Some(value),
            Err(VbiosError::Unread) => {
                unread = true;
                None
            }
            Err(_) => None,
        };
        let selected = bit.find_token_of(
            &mut rd,
            IMAGE_BYTES as usize,
            (id, versions),
            usize::from(min_size),
        );
        drop(rd);
        // The last usable entry counts. One that did not read may be it, so an earlier one is no
        // answer.
        if unread {
            return Err(VbiosError::Unread);
        }
        let (version, at, size) = selected.ok_or(VbiosError::Absent)?;
        Ok(Token {
            version,
            at: at as u32,
            size: size as u16,
        })
    }

    /// Visits the tokens with this ID, one of these versions and at least `min_size` bytes in
    /// directory order, until `visit` gives false. The pointer of other tokens is not read.
    pub fn each_token(
        &mut self,
        id: u8,
        versions: RangeInclusive<u8>,
        min_size: u16,
        mut visit: impl FnMut(&mut Self, IdentityToken) -> Result<bool, VbiosError>,
    ) -> Result<(), VbiosError> {
        let bit = self.bit;
        let dir = bit.offset as u32 + bit.header_size as u32;
        for index in 0..bit.token_count as u32 {
            let entry = dir + index * bit.token_size as u32;
            if self.u8(entry)? != id {
                continue;
            }
            let version = self.u8(entry + 1)?;
            if !versions.contains(&version) {
                continue;
            }
            let size = self.u16(entry + 2)?;
            if size < min_size {
                continue;
            }
            let low = u32::from(self.u16(entry + 4)?);
            let at = if bit.token_size >= 8 {
                low | (u32::from(self.u16(entry + 6)?) << 16)
            } else {
                low
            };
            if !visit(self, IdentityToken { version, at, size })? {
                break;
            }
        }
        Ok(())
    }

    pub(crate) fn bit_header(&self) -> BitDirHeader {
        self.bit
    }

    pub fn relocate(&self, raw: u32) -> Result<u32, VbiosError> {
        self.chain.relocate(raw)
    }

    pub fn pointer(&mut self, token: &Token, slot: u32) -> Result<u32, VbiosError> {
        if slot
            .checked_add(4)
            .is_none_or(|end| end > u32::from(token.size))
        {
            return Err(VbiosError::Absent);
        }
        let raw = self.u32(token.at.checked_add(slot).ok_or(VbiosError::Bounds)?)?;
        self.relocate(raw)
    }

    /// Reads the header of the table at `at`. `sizes` gives the smallest header and entry size of a
    /// known version. The rows may leave the image, see [`Table::whole`].
    pub fn header(
        &mut self,
        at: u32,
        shape: Shape,
        sizes: fn(u8) -> Option<(u8, u8)>,
    ) -> Result<Table, VbiosError> {
        // Nothing else is read of a table with an unknown version.
        let version = self.u8(at)?;
        let (min_header, min_entry) = sizes(version).ok_or(VbiosError::Version)?;
        let [header_size, entry_size, third] = self.bytes(at + 1)?;
        // Header bytes 4 and 5 are only read of a header that has them.
        let min_header = match shape {
            Shape::Plain => min_header,
            Shape::CountFirst | Shape::CountLast => min_header.max(6),
        };
        if header_size < min_header || entry_size < min_entry {
            return Err(VbiosError::Version);
        }
        if at + u32::from(header_size) > IMAGE_BYTES {
            return Err(VbiosError::Bounds);
        }
        let (count, sub_size, sub_count) = match (shape, third) {
            (Shape::Plain, count) => (count, 0, 0),
            (Shape::CountFirst, count) => (count, self.u8(at + 4)?, self.u8(at + 5)?),
            (Shape::CountLast, size) => (self.u8(at + 5)?, size, self.u8(at + 4)?),
        };
        Ok(Table {
            at,
            version,
            header_size,
            entry_size,
            count,
            sub_size,
            sub_count,
            tail: 0,
        })
    }

    /// The second kind of rows of a table: they follow the first ones, and header bytes 4 and 5 are
    /// their size and count.
    pub fn second_rows(&mut self, first: Table) -> Result<Table, VbiosError> {
        let [entry_size, count] = self.bytes(first.at + 4)?;
        Ok(Table {
            at: first.row(first.count),
            header_size: 0,
            entry_size,
            count,
            ..first
        })
    }

    /// The first row with this first byte, of those before a cut.
    pub fn find(&mut self, table: Table, id: u8) -> Result<u32, VbiosError> {
        for row in table.entries() {
            if self.u8(row)? == id {
                return Ok(row);
            }
        }
        Err(VbiosError::Absent)
    }

    pub fn table(&mut self, at: u32, rule: &TableRule) -> Result<Table, VbiosError> {
        let table = self.header(at, Shape::Plain, rule.sizes)?.whole()?;
        if table.count > rule.max_count {
            return Err(VbiosError::Bounds);
        }
        Ok(table)
    }

    pub fn perf_table(&mut self, slot: u32, rule: &TableRule) -> Result<Option<Table>, VbiosError> {
        let min_size = slot
            .checked_add(4)
            .and_then(|size| u16::try_from(size).ok())
            .ok_or(VbiosError::Bounds)?;
        let token = self.token(BitTokenId::Perf, 2..=2, min_size)?;
        let at = if_present(self.pointer(&token, slot))?;
        at.map(|at| self.table(at, rule)).transpose()
    }
}

fn u16_of(low: u8, high: u8) -> u16 {
    u16::from(low) | u16::from(high) << 8
}

/// The chain of PCI images: a VBIOS pointer past the first image counts without the expansion images
/// between them (`_nv060069rm`).
#[derive(Clone, Copy, Default)]
pub(crate) struct ImageChain {
    first_end: u32,
    expansion: u32,
}

impl ImageChain {
    pub(crate) fn read(read: &mut impl FnMut(usize) -> Option<u8>) -> Self {
        let (mut off, mut first, mut delta) = (0u32, 0u32, 0u32);
        for idx in 0..4 {
            if off.checked_add(0x1c).is_none_or(|end| end > IMAGE_BYTES)
                || read(off as usize) != Some(0x55)
                || read((off + 1) as usize) != Some(0xaa)
            {
                break;
            }
            let pcir = match read((off + 0x18) as usize).zip(read((off + 0x19) as usize)) {
                Some((a, b)) => off.saturating_add(u32::from(u16_of(a, b))),
                None => break,
            };
            if pcir.checked_add(0x18).is_none_or(|end| end > IMAGE_BYTES)
                || b"PCIR"
                    .iter()
                    .enumerate()
                    .any(|(i, b)| read((pcir + i as u32) as usize) != Some(*b))
            {
                break;
            }
            let len = match read((pcir + 0x10) as usize).zip(read((pcir + 0x11) as usize)) {
                Some((a, b)) => u32::from(u16_of(a, b)).saturating_mul(512),
                None => break,
            };
            if len == 0 {
                break;
            }
            let code = read((pcir + 0x14) as usize).unwrap_or(0);
            let end = match off.checked_add(len) {
                Some(v) => v,
                None => break,
            };
            if idx == 0 {
                first = len;
            } else if code == 3 {
                delta = delta.saturating_add(len);
            }
            if read((pcir + 0x15) as usize).is_some_and(|v| v & 0x80 != 0) {
                break;
            }
            off = end;
        }
        Self {
            first_end: first,
            expansion: delta,
        }
    }

    /// The place in the ROM of a VBIOS pointer. 0 is no pointer.
    pub(crate) fn relocate(self, raw: u32) -> Result<u32, VbiosError> {
        if raw == 0 {
            return Err(VbiosError::Absent);
        }
        let at = if self.first_end != 0 && raw >= self.first_end {
            raw.checked_add(self.expansion).ok_or(VbiosError::Bounds)?
        } else {
            raw
        };
        if at >= IMAGE_BYTES {
            Err(VbiosError::Bounds)
        } else {
            Ok(at)
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    fn rom() -> std::vec::Vec<u8> {
        let mut r = std::vec![0xff; 0x1000];
        r[0x100..0x106].copy_from_slice(b"\xff\xb8BIT\0");
        r[0x108] = 12;
        r[0x109] = 8;
        r[0x10a] = 1;
        r[0x10c] = b'P';
        r[0x10d] = 2;
        r[0x10e] = 8;
        r[0x10f] = 0;
        r[0x110] = 0x00;
        r[0x111] = 0x03;
        r[0x112] = 0;
        r[0x113] = 0;
        let sum = r[0x100..0x10b].iter().fold(0u8, |a, b| a.wrapping_add(*b));
        r[0x10b] = 0u8.wrapping_sub(sum);
        r[0x300..0x308].copy_from_slice(&[0x00, 0x04, 0, 0, 0, 0, 0, 0]);
        r[0x400..0x408].copy_from_slice(&[0x20, 4, 2, 1, 1, 2, 3, 4]);
        r
    }

    fn words(r: &[u8], fail: Option<u32>) -> impl FnMut(u32) -> Option<u32> + '_ {
        move |at| {
            if fail == Some(at) {
                return None;
            }
            let a = at as usize;
            Some(u32::from_le_bytes([
                *r.get(a)?,
                *r.get(a + 1)?,
                *r.get(a + 2)?,
                *r.get(a + 3)?,
            ]))
        }
    }

    fn words_fail_call(
        r: &[u8],
        target: u32,
        fail_call: usize,
    ) -> impl FnMut(u32) -> Option<u32> + '_ {
        let calls = core::cell::Cell::new(0usize);
        move |at| {
            if at == target {
                let call = calls.get();
                calls.set(call + 1);
                if call == fail_call {
                    return None;
                }
            }
            let a = at as usize;
            Some(u32::from_le_bytes([
                *r.get(a)?,
                *r.get(a + 1)?,
                *r.get(a + 2)?,
                *r.get(a + 3)?,
            ]))
        }
    }

    fn opened(r: &[u8]) -> VbiosImage<impl FnMut(u32) -> Option<u32> + '_> {
        VbiosImage::open(words(r, None), false).unwrap()
    }

    fn image_chain(r: &mut [u8]) {
        for (off, next_len, code, last) in [
            (0usize, 1u16, 0u8, 0u8),
            (0x200, 1, 3, 0),
            (0x400, 1, 0, 0x80),
        ] {
            r[off..off + 2].copy_from_slice(&[0x55, 0xaa]);
            r[off + 0x18..off + 0x1a].copy_from_slice(&0x20u16.to_le_bytes());
            let pcir = off + 0x20;
            r[pcir..pcir + 4].copy_from_slice(b"PCIR");
            r[pcir + 0x10..pcir + 0x12].copy_from_slice(&next_len.to_le_bytes());
            r[pcir + 0x14] = code;
            r[pcir + 0x15] = last;
        }
    }

    #[test]
    fn opens_past_a_decoy_and_rejects_bad_checksum() {
        let mut r = rom();
        r[0x20..0x26].copy_from_slice(b"\xff\xb8BIT\0");
        r[0x28] = 12;
        r[0x29] = 6;
        r[0x2a] = 0;
        let mut image = opened(&r);
        assert_eq!(image.token(BitTokenId::Perf, 2..=2, 8).unwrap().at, 0x300);
        drop(image);
        // The same with a correct checksum, but without a token or with too many.
        for count in [0u8, 65] {
            r[0x2a] = count;
            r[0x2b] = 0;
            let sum = r[0x20..0x2c].iter().fold(0u8, |a, b| a.wrapping_add(*b));
            r[0x2b] = 0u8.wrapping_sub(sum);
            let mut image = opened(&r);
            let token = image.token(BitTokenId::Perf, 2..=2, 8);
            assert_eq!(token.map(|t| t.at), Ok(0x300), "{count}");
        }
        r[0x10b] ^= 1;
        assert_eq!(
            VbiosImage::open(words(&r, None), false).err(),
            Some(VbiosError::Absent)
        );
    }

    #[test]
    fn token_pointer_bounds_and_tables() {
        let mut r = rom();
        let token = opened(&r).token(BitTokenId::Perf, 2..=2, 8).unwrap();
        let mut image = opened(&r);
        assert_eq!(image.pointer(&token, 0), Ok(0x400));
        assert_eq!(image.pointer(&token, 4), Err(VbiosError::Absent));
        drop(image);
        r[0x300..0x304].fill(0);
        let mut image = opened(&r);
        let token = image.token(BitTokenId::Perf, 2..=2, 8).unwrap();
        assert_eq!(image.pointer(&token, 0), Err(VbiosError::Absent));
        drop(image);
        let rule = TableRule {
            sizes: |v| (v == 0x20).then_some((4, 2)),
            max_count: 4,
        };
        let mut image = opened(&r);
        assert_eq!(image.table(0x400, &rule).unwrap().entry(0), Some(0x404));
        assert_eq!(image.table(0x400, &rule).unwrap().entry(1), None);
        drop(image);
        r[0x10e..0x110].copy_from_slice(&6u16.to_le_bytes());
        let mut image = opened(&r);
        let short = image.token(BitTokenId::Perf, 2..=2, 6).unwrap();
        assert_eq!(image.pointer(&short, 4), Err(VbiosError::Absent));
    }

    #[test]
    fn headers_give_rows_and_sub_entries() {
        let mut r = rom();
        r.resize(0x10_0000, 0xff);
        r[0x400..0x408].copy_from_slice(&[0x50, 8, 3, 2, 6, 9, 4, 5]);
        let any = |_| Some((8, 1));
        let mut image = opened(&r);
        let plain = image.header(0x400, Shape::Plain, any).unwrap();
        assert_eq!(plain.form(), [8, 3, 2, 0, 0]);
        assert!(plain.entries().eq([0x408, 0x40b]));
        assert_eq!(plain.sub(0x408, 0), Err(VbiosError::Bounds));
        let second = image.second_rows(plain).unwrap();
        assert_eq!(
            (second.entry(0), second.entry(1)),
            (Some(0x40e), Some(0x414))
        );
        let mut rows = image.header(0x400, Shape::CountFirst, any).unwrap();
        assert_eq!(rows.form(), [8, 3, 2, 6, 9]);
        assert!(rows.entries().eq([0x408, 0x441]));
        assert_eq!(rows.sub(0x441, 8), Ok(0x474));
        assert_eq!(rows.sub(0x441, 9), Err(VbiosError::Bounds));
        rows.tail = 20;
        assert!(rows.entries().eq([0x408, 0x455]));
        let last = image.header(0x400, Shape::CountLast, any).unwrap();
        assert_eq!(last.form(), [8, 3, 9, 2, 6]);
        for sizes in [|_| None, |_| Some((9, 0)), |_| Some((0, 4))] {
            let refused = image.header(0x400, Shape::Plain, sizes);
            assert_eq!(refused, Err(VbiosError::Version));
        }
    }

    #[test]
    fn a_header_that_is_too_short_is_refused_before_its_later_bytes_are_read() {
        let mut r = rom();
        r.resize(0x10_0000, 0xff);
        for shape in [Shape::CountFirst, Shape::CountLast] {
            // The word with header bytes 4 to 7 does not read.
            let mut read = |header: [u8; 4], sizes| {
                r[0x400..0x404].copy_from_slice(&header);
                VbiosImage::open(words(&r, Some(0x404)), false)
                    .unwrap()
                    .header(0x400, shape, sizes)
            };
            let sizes: fn(u8) -> Option<(u8, u8)> = |_| Some((8, 3));
            assert_eq!(read([0x50, 7, 3, 2], sizes), Err(VbiosError::Version));
            assert_eq!(read([0x50, 8, 2, 2], sizes), Err(VbiosError::Version));
            assert_eq!(read([0x50, 8, 3, 2], sizes), Err(VbiosError::Unread));
            // A caller that asks for less than the bytes of this shape.
            assert_eq!(
                read([0x50, 5, 3, 2], |_| Some((4, 3))),
                Err(VbiosError::Version)
            );
        }
        // At the end of the image.
        r[0xf_fffc..].copy_from_slice(&[0x50, 8, 3, 2]);
        let cut = opened(&r).header(0xf_fffc, Shape::CountFirst, |_| Some((8, 3)));
        assert_eq!(cut, Err(VbiosError::Bounds));
    }

    #[test]
    fn rows_before_a_cut_stay_usable() {
        let mut r = rom();
        r.resize(0x10_0000, 0);
        r[0xf_fff4..].copy_from_slice(&[0x20, 4, 4, 3, 7, 0, 0, 0, 8, 0, 0, 0]);
        let mut image = opened(&r);
        let sizes = |_| Some((4, 4));
        let table = image.header(0xf_fff4, Shape::Plain, sizes).unwrap();
        assert!(table.entries().eq([0xf_fff8, 0xf_fffc]));
        assert_eq!(table.entry(2), None);
        assert_eq!(table.whole(), Err(VbiosError::Bounds));
        assert_eq!(image.find(table, 8), Ok(0xf_fffc));
        assert_eq!(image.find(table, 9), Err(VbiosError::Absent));
    }

    #[test]
    fn a_failed_read_is_not_absence() {
        let r = rom();
        // Before the header, and the header itself.
        for (word, opens) in [(0x40, true), (0xfc, true), (0x100, false), (0x108, false)] {
            let image = VbiosImage::open(words(&r, Some(word)), false);
            assert_eq!(image.is_ok(), opens, "{word:#x}");
            let image = image.and_then(VbiosImage::complete);
            assert_eq!(image.err(), Some(VbiosError::Unread), "{word:#x}");
        }
        assert!(opened(&r).complete().is_ok());
        let results = [Ok(1), Err(VbiosError::Absent), Err(VbiosError::Version)];
        assert_eq!(results.map(if_usable), [Ok(Some(1)), Ok(None), Ok(None)]);
        assert_eq!(
            results.map(if_present),
            [Ok(Some(1)), Ok(None), Err(VbiosError::Version)]
        );
        let unread = Err::<u8, _>(VbiosError::Unread);
        assert_eq!(if_usable(unread), Err(VbiosError::Unread));
        assert_eq!(if_present(unread), Err(VbiosError::Unread));
    }

    #[test]
    fn a_later_token_that_does_not_read_is_no_reason_to_take_an_earlier_one() {
        let mut r = rom();
        // A second PERF entry, at 0x114, with its data at 0x308.
        r[0x10a] = 2;
        r[0x114..0x11c].copy_from_slice(&[b'P', 2, 8, 0, 0x08, 0x03, 0, 0]);
        r[0x10b] = 0;
        let sum = r[0x100..0x10b].iter().fold(0u8, |a, b| a.wrapping_add(*b));
        r[0x10b] = 0u8.wrapping_sub(sum);
        let token = |fail| {
            VbiosImage::open(words(&r, fail), false)
                .unwrap()
                .token(BitTokenId::Perf, 2..=2, 8)
                .map(|t| t.at)
        };
        assert_eq!(token(None), Ok(0x308));
        for word in [0x114, 0x118] {
            assert_eq!(token(Some(word)), Err(VbiosError::Unread), "{word:#x}");
        }
        // The later entry reads but is no PERF entry of version 2: the earlier one counts.
        r[0x115] = 1;
        let mut image = opened(&r);
        let token = image.token(BitTokenId::Perf, 2..=2, 8);
        assert_eq!(token.map(|t| t.at), Ok(0x300));
    }

    #[test]
    fn perf_table_distinguishes_zero_pointer_and_short_slot() {
        let rule = TableRule {
            sizes: |version| (version == 0x20).then_some((4, 2)),
            max_count: 4,
        };
        let r = rom();
        let mut image = opened(&r);
        assert_eq!(image.perf_table(4, &rule), Ok(None));

        let mut r = rom();
        r[0x10e] = 4;
        let mut image = opened(&r);
        assert_eq!(
            image.token(BitTokenId::Perf, 2..=2, 8),
            Err(VbiosError::Absent)
        );
        assert_eq!(image.perf_table(4, &rule), Err(VbiosError::Absent));
    }

    #[test]
    fn reads_a_32_bit_bit_directory_pointer() {
        let mut r = rom();
        r.resize(0x10_0000, 0xff);
        r[0x110..0x114].copy_from_slice(&0x12345u32.to_le_bytes());
        let mut image = opened(&r);
        assert_eq!(image.token(BitTokenId::Perf, 2..=2, 8).unwrap().at, 0x12345);
    }

    #[test]
    fn pri_fault_filter_is_selected_by_the_reader() {
        let mut r = rom();
        r[0x400..0x404].copy_from_slice(&0xbadf_5040u32.to_le_bytes());
        let mut image = opened(&r);
        assert_eq!(image.u32(0x400), Ok(0xbadf_5040));
        let mut filtered = VbiosImage::open(words(&r, None), true).unwrap();
        assert_eq!(filtered.u32(0x400), Err(VbiosError::Unread));
    }

    #[test]
    fn relocates_image_zero_end_through_a_three_image_chain() {
        let mut r = rom();
        image_chain(&mut r);
        r[0x300..0x304].copy_from_slice(&0x200u32.to_le_bytes());
        let mut image = opened(&r);
        let token = image.token(BitTokenId::Perf, 2..=2, 8).unwrap();
        assert_eq!(image.pointer(&token, 0), Ok(0x400));
        assert_eq!(image.relocate(0), Err(VbiosError::Absent));
        assert_eq!(image.relocate(0x180), Ok(0x180));
        assert_eq!(image.relocate(0x200), Ok(0x400));
        assert_eq!(image.relocate(0xfff00), Err(VbiosError::Bounds));
        assert_eq!(image.relocate(u32::MAX), Err(VbiosError::Bounds));
        drop(image);
        r[0x300..0x304].copy_from_slice(&0x10_0000u32.to_le_bytes());
        let mut image = opened(&r);
        let token = image.token(BitTokenId::Perf, 2..=2, 8).unwrap();
        assert_eq!(image.pointer(&token, 0), Err(VbiosError::Bounds));
    }

    #[test]
    fn rejects_table_ending_past_image_and_propagates_each_word_failure() {
        let mut r = rom();
        r.resize(0x10_0000, 0xff);
        r[0x400..0x404].copy_from_slice(&[0x20, 4, 4, 0]);
        let rule = TableRule {
            sizes: |v| (v == 0x20).then_some((4, 4)),
            max_count: 8,
        };
        r[0xffffd..0x100000].copy_from_slice(&[0x20, 4, 4]);
        let mut image = opened(&r);
        assert_eq!(image.table(0xffffd, &rule), Err(VbiosError::Bounds));
        for fail in 0..4 {
            let mut image = VbiosImage::open(words_fail_call(&r, 0x400, fail), false).unwrap();
            assert_eq!(image.table(0x400, &rule), Err(VbiosError::Unread));
        }
    }

    #[test]
    fn pri_filter_checks_the_bit_and_every_image_chain_word() {
        let mut r = rom();
        image_chain(&mut r);
        r[0x40..0x44].copy_from_slice(&0xbadf_1234u32.to_le_bytes());
        assert!(VbiosImage::open(words(&r, None), true).is_ok());

        let chain_words = [
            0x000, 0x018, 0x020, 0x030, 0x034, 0x200, 0x218, 0x220, 0x230, 0x234, 0x400, 0x418,
            0x420, 0x430, 0x434,
        ];
        for at in chain_words {
            let mut fault = r.clone();
            fault[at as usize..at as usize + 4].copy_from_slice(&0xbadf_5040u32.to_le_bytes());
            assert_eq!(
                VbiosImage::open(words(&fault, None), true).err(),
                Some(VbiosError::Unread),
                "fault at {at:#x}"
            );
            assert_eq!(
                VbiosImage::open(words(&r, Some(at)), true).err(),
                Some(VbiosError::Unread),
                "failed read at {at:#x}"
            );
        }

        let mut token_fault = rom();
        token_fault[0x10c..0x110].copy_from_slice(&0xbadf_5040u32.to_le_bytes());
        let mut image = VbiosImage::open(words(&token_fault, None), true).unwrap();
        assert_eq!(
            image.token(BitTokenId::Perf, 2..=2, 8),
            Err(VbiosError::Unread)
        );

        let token_read_fault = rom();
        let mut image =
            VbiosImage::open(words_fail_call(&token_read_fault, 0x10c, 0), true).unwrap();
        assert_eq!(
            image.token(BitTokenId::Perf, 2..=2, 8),
            Err(VbiosError::Unread)
        );
    }
}
