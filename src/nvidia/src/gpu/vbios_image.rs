//! Shared checked view of a PROM VBIOS image and its tables.

use core::ops::RangeInclusive;

use crate::gpu::rom_bit::{BitDirHeader, BitTokenId};

const IMAGE_BYTES: u32 = 0x10_0000;
/// A header with another count is no BIT header.
const BIT_TOKENS: RangeInclusive<usize> = 1..=64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VbiosError {
    Unread,
    Absent,
    Version,
    Bounds,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    pub version: u8,
    pub at: u32,
    pub size: u16,
}

#[derive(Clone, Copy, Debug)]
pub struct TableRule {
    pub sizes: fn(u8) -> Option<(u8, u8)>,
    pub max_count: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Table {
    pub at: u32,
    pub version: u8,
    pub header_size: u8,
    pub entry_size: u8,
    pub count: u8,
}

impl Table {
    pub fn entry(self, index: u8) -> Option<u32> {
        if index >= self.count {
            return None;
        }
        self.at
            .checked_add(u32::from(self.header_size))?
            .checked_add(u32::from(self.entry_size).checked_mul(u32::from(index))?)
    }
}

/// Reads aligned 32-bit PROM words. Failed reads and PRI fault words are `None`.
pub struct VbiosImage<R> {
    read: R,
    bit: BitDirHeader,
    image0_end: u32,
    expansion_delta: u32,
    filter_pri_faults: bool,
}

impl<R: FnMut(u32) -> Option<u32>> VbiosImage<R> {
    pub fn open(mut read: R, filter_pri_faults: bool) -> Result<Self, VbiosError> {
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
            if strict.get() && filter_pri_faults && is_fault_word(word) {
                unread.set(true);
                return None;
            }
            Some((word >> ((at & 3) * 8)) as u8)
        };
        let mut bit = None;
        for at in 0..=0x1000 - 12 {
            if let Some(header) = BitDirHeader::read_with(&mut byte, at, IMAGE_BYTES as usize)
                .filter(|h| BIT_TOKENS.contains(&h.token_count))
                .and_then(|h| h.validate(&mut byte, IMAGE_BYTES as usize))
            {
                bit = Some(header);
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
        if bit.validate(&mut byte, IMAGE_BYTES as usize).is_none() {
            drop(byte);
            return Err(if unread.get() {
                VbiosError::Unread
            } else {
                VbiosError::Absent
            });
        }
        unread.set(false);
        let (image0_end, expansion_delta) = image_chain(&mut byte);
        drop(byte);
        if unread.get() {
            return Err(VbiosError::Unread);
        }
        Ok(Self {
            read,
            bit,
            image0_end,
            expansion_delta,
            filter_pri_faults,
        })
    }

    fn byte(&mut self, at: u32) -> Result<u8, VbiosError> {
        if at >= IMAGE_BYTES {
            return Err(VbiosError::Bounds);
        }
        let word = (self.read)(at & !3).ok_or(VbiosError::Unread)?;
        if self.filter_pri_faults && is_fault_word(word) {
            return Err(VbiosError::Unread);
        }
        Ok((word >> ((at & 3) * 8)) as u8)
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

    pub(crate) fn bit_header(&self) -> BitDirHeader {
        self.bit
    }

    pub fn pointer(&mut self, token: &Token, slot: u32) -> Result<u32, VbiosError> {
        if slot
            .checked_add(4)
            .is_none_or(|end| end > u32::from(token.size))
        {
            return Err(VbiosError::Absent);
        }
        let raw = self.u32(token.at.checked_add(slot).ok_or(VbiosError::Bounds)?)?;
        if raw == 0 {
            return Err(VbiosError::Absent);
        }
        let at = if self.image0_end != 0 && raw >= self.image0_end {
            raw.checked_add(self.expansion_delta)
                .ok_or(VbiosError::Bounds)?
        } else {
            raw
        };
        if at >= IMAGE_BYTES {
            Err(VbiosError::Bounds)
        } else {
            Ok(at)
        }
    }

    pub fn table(&mut self, at: u32, rule: &TableRule) -> Result<Table, VbiosError> {
        let version = self.u8(at)?;
        let (min_header, min_entry) = (rule.sizes)(version).ok_or(VbiosError::Version)?;
        let header_size = self.u8(at.checked_add(1).ok_or(VbiosError::Bounds)?)?;
        let entry_size = self.u8(at.checked_add(2).ok_or(VbiosError::Bounds)?)?;
        let count = self.u8(at.checked_add(3).ok_or(VbiosError::Bounds)?)?;
        if header_size < min_header || entry_size < min_entry || count > rule.max_count {
            return Err(VbiosError::Bounds);
        }
        let end = at
            .checked_add(u32::from(header_size))
            .and_then(|v| v.checked_add(u32::from(entry_size).checked_mul(u32::from(count))?))
            .ok_or(VbiosError::Bounds)?;
        if end > IMAGE_BYTES {
            return Err(VbiosError::Bounds);
        }
        Ok(Table {
            at,
            version,
            header_size,
            entry_size,
            count,
        })
    }

    pub fn perf_table(&mut self, slot: u32, rule: &TableRule) -> Result<Option<Table>, VbiosError> {
        let min_size = slot
            .checked_add(4)
            .and_then(|size| u16::try_from(size).ok())
            .ok_or(VbiosError::Bounds)?;
        let token = self.token(BitTokenId::Perf, 2..=2, min_size)?;
        match self.pointer(&token, slot) {
            Ok(at) => self.table(at, rule).map(Some),
            Err(VbiosError::Absent) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn u16_of(low: u8, high: u8) -> u16 {
    u16::from(low) | u16::from(high) << 8
}

fn is_fault_word(word: u32) -> bool {
    word & 0xfff0_0000 == 0xbad0_0000
}

fn image_chain(read: &mut impl FnMut(usize) -> Option<u8>) -> (u32, u32) {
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
    (first, delta)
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
