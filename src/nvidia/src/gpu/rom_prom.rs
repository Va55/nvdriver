//! Physical source3 metadata probe: original054392/059939/060125, PF monolithic
//! GM107..GV100 (the chips `PromSelection::select` admits).
//! Reads retain original alignment/order; bounded failures publish no list.
use super::{
    registers::RegisterIo,
    rom::{PromSelection, PROM_BASE},
    rom_descriptors::{self, Descriptor, Descriptors},
    rom_validate::{self, npde_revision_supported, SafetyError},
};
use crate::le;
use nv_rs_abi::NvStatus;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Io(NvStatus),
    Unsupported(NvStatus),
    Bounds,
    NonProgressing,
    Capacity,
    InvalidData(u8),
}
impl From<SafetyError> for Error {
    fn from(value: SafetyError) -> Self {
        match value {
            SafetyError::Bounds => Self::Bounds,
            SafetyError::NonProgressing => Self::NonProgressing,
        }
    }
}
/// Per-entry integrity audit collected alongside [`Reader::descriptors_into_with_audit`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DescriptorAudit {
    /// Bit `i` is set iff entry `i` passed full 8-bit image checksum validation (`code_type != 3`,
    /// NPDE bit 2 clear, non-overlapped, `blocks > 0 && blocks == next_blocks`), carries an
    /// accepted expansion-image signature (`55 AA`, `56 4E`, `77 BB`), and its discovery control
    /// metadata (`relative`, PCI header, `NPDE`, `last`, `extension_offset`, and for `0x70`
    /// images the 12-byte `"ISBN"` header + partition tag) matched the exact checksum-verified
    /// bytes.
    pub checksummed_mask: u64,
    /// Bit `i` is set iff entry `i`'s PCI header (`PCIR`/`NPDS`/`RGIS`, length >= 0x18) and any
    /// active `NPDE` extension (`length >= 0xa`) lie completely within
    /// `[offset, offset + next_blocks * 512)`.
    pub metadata_in_extent_mask: u64,
    /// Bit `i` (`i < 8`) is set iff entry `i` (`code_type == 0x70`) had its 12-byte `"ISBN"`
    /// record and 16-bit partition kind captured directly from checksum-verified bytes.
    pub isbn_kind_mask: u8,
    /// Checksum-verified 16-bit `"ISBN"` partition kind (`rec + 10`) for `0x70` entries `0..8`.
    pub isbn_kinds: [u16; 8],
}

impl DescriptorAudit {
    pub const fn entry_checksummed(self, index: usize) -> bool {
        index < 64 && (self.checksummed_mask & (1u64 << index)) != 0
    }

    pub const fn metadata_in_extent(self, index: usize) -> bool {
        index < 64 && (self.metadata_in_extent_mask & (1u64 << index)) != 0
    }

    pub const fn isbn_kind(self, index: usize) -> Option<u16> {
        if index < 8 && (self.isbn_kind_mask & (1u8 << index)) != 0 {
            Some(self.isbn_kinds[index])
        } else {
            None
        }
    }
}

/// The formatted PROM read of `_nv054392rm`, and of `s_romImgReadGeneric` (`_nv055437rm`) in the GSP VBIOS
/// extraction: `width` bytes at `offset`, little-endian, from the one or two aligned 32-bit words that hold
/// them. `read32` takes the aligned PROM offset. A width other than 1, 2 or 4, and a word that ends past
/// `max_bytes`, are `bounds` before any read.
pub(super) fn read_formatted<E>(
    max_bytes: usize,
    offset: u32,
    width: u32,
    bounds: E,
    mut read32: impl FnMut(u32) -> Result<u32, E>,
) -> Result<u32, E> {
    if ![1, 2, 4].contains(&width) {
        return Err(bounds);
    }
    let aligned = offset & !3;
    let extent = (offset & 3) + width;
    let size = if extent > 4 { 8 } else { 4 };
    if (aligned as usize)
        .checked_add(size)
        .is_none_or(|n| n > max_bytes)
    {
        return Err(bounds);
    }
    let low = read32(aligned)? as u64;
    let high = if extent > 4 {
        read32(aligned + 4)? as u64
    } else {
        0
    };
    let value = (low | (high << 32)) >> ((offset & 3) * 8);
    Ok((value
        & if width == 4 {
            u32::MAX as u64
        } else {
            (1u64 << (width * 8)) - 1
        }) as u32)
}

/// The actual selected GPIO+198 must exist; on every admitted chip it is
/// callback057325, which is true.
/// No reader is constructible without an admitted physical PROM selection.
pub struct Reader<'a, I> {
    selection: PromSelection,
    io: &'a mut I,
}
impl<'a, I: RegisterIo> Reader<'a, I> {
    pub fn new(selection: PromSelection, io: &'a mut I) -> Self {
        Self { selection, io }
    }
    /// Exact little-endian formatted accessor, with one/two aligned32 reads.
    pub fn read(&mut self, offset: u32, width: u32) -> Result<u32, Error> {
        read_formatted(
            self.selection.max_bytes(),
            offset,
            width,
            Error::Bounds,
            |aligned| self.io.read32(PROM_BASE + aligned).map_err(Error::Io),
        )
    }
    /// `read` as the shared decoders' accessor.
    fn accessor(&mut self) -> impl FnMut(u32, u32) -> Result<u32, Error> + '_ {
        move |offset, width| self.read(offset, width)
    }
    /// Actual059939 always reads0,4,8, including non-NVGI images.
    /// Returned NVstatus is separate from OS/MMIO/safety errors.
    pub fn lookup_base(&mut self) -> Result<Result<u32, NvStatus>, Error> {
        rom_descriptors::lookup_base(true, &mut self.accessor())
    }
    /// Original constructor's separate header check after the size probe.
    pub fn copy_base(&mut self) -> Result<Option<u32>, Error> {
        Ok(rom_descriptors::signed_base(true, &mut self.accessor())?.ok())
    }
    fn npde(&mut self, header: u32, blocks: u32, mut last: u8) -> Result<NpdeInfo, Error> {
        let pcir_len = self.read(add(header, 0xa)?, 2)?;
        let extension = add(add(header, pcir_len)?, 0xf)? & !0xf;
        let pcir_end = header.checked_add(pcir_len);
        if self.read(extension, 4)? != 0x4544504e
            || !npde_revision_supported(self.read(add(extension, 4)?, 2)?)
        {
            return Ok(NpdeInfo {
                next_blocks: blocks,
                last,
                flags: 0,
                pcir_len,
                extension,
                present: false,
                length: 0,
                meta_end: pcir_end,
            });
        }
        let length = self.read(add(extension, 6)?, 2)?;
        let next = self.read(add(extension, 8)?, 2)?;
        let mut flags = 0;
        if length < 0xb {
            if next < blocks {
                last = 0
            }
        } else {
            last = (self.read(add(extension, 0xa)?, 1)? >> 7) as u8;
            if length != 0xb {
                flags = self.read(add(extension, 0xb)?, 1)? as u8
            }
        }
        let meta_end = if length < 0xa {
            None
        } else {
            pcir_end
                .zip(extension.checked_add(length))
                .map(|(pe, ne)| pe.max(ne))
        };
        Ok(NpdeInfo {
            next_blocks: next,
            last,
            flags,
            pcir_len,
            extension,
            present: true,
            length,
            meta_end,
        })
    }
    /// Fresh list only. Caller must implement existing-list/GPU921 bypass
    /// before calling. Selected VBIOS168=060195 is false on this binding.
    pub fn descriptors<const N: usize>(&mut self) -> Result<Descriptors<N>, Error> {
        let mut result = Descriptors::EMPTY;
        self.descriptors_into(&mut result)?;
        Ok(result)
    }

    /// Fills caller-owned descriptor storage, avoiding a by-value array on bounded
    /// kernel paths. Errors leave `count` zero or a partial list that must not be used.
    pub fn descriptors_into<const N: usize>(
        &mut self,
        result: &mut Descriptors<N>,
    ) -> Result<(), Error> {
        self.descriptors_into_with_audit(result, None)
    }

    /// Like [`Self::descriptors_into`], optionally recording per-entry checksum and
    /// PCI/NPDE metadata-extent audit masks without altering [`Descriptors`] or stock reads.
    pub fn descriptors_into_with_audit<const N: usize>(
        &mut self,
        result: &mut Descriptors<N>,
        audit: Option<&mut DescriptorAudit>,
    ) -> Result<(), Error> {
        self.descriptors_into_inner(result, audit, true)
    }

    /// Reads expansion-image headers and metadata without walking payloads for checksums. Stock
    /// `_nv060125rm` checksums eligible images; Maxwell's InfoROM locator deliberately skips those
    /// slow payload reads and examines the ISBN records directly (SD-4959).
    /// `audit` gets the metadata extents only.
    pub fn descriptors_into_headers<const N: usize>(
        &mut self,
        result: &mut Descriptors<N>,
        audit: &mut DescriptorAudit,
    ) -> Result<(), Error> {
        self.descriptors_into_inner(result, Some(audit), false)
    }

    fn descriptors_into_inner<const N: usize>(
        &mut self,
        result: &mut Descriptors<N>,
        mut audit: Option<&mut DescriptorAudit>,
        verify_checksums: bool,
    ) -> Result<(), Error> {
        result.count = 0;
        if let Some(a) = audit.as_deref_mut() {
            *a = DescriptorAudit::default();
        }
        let signed = rom_descriptors::signed_base(true, &mut self.accessor())?;
        let base = match signed {
            Ok(base) => base,
            Err(base) => {
                // Original error path still performs these metadata reads.
                let relative = self.read(add(base, 0x18)?, 2)?;
                let header = add(base, relative)?;
                self.read(header, 4)?;
                self.read(add(header, 0x10)?, 2)?;
                return Err(Error::InvalidData(0x24));
            }
        };
        result.image_base = base;
        let mut offset = base;
        let mut checksummed_end = 0;
        let mut relative = self.read(add(offset, 0x18)?, 2)?;
        let mut header = add(offset, relative)?;
        let mut header_sig = self.read(header, 4)?;
        if !rom_validate::is_header_signature(header_sig) {
            self.read(add(header, 0x10)?, 2)?;
            return Err(Error::InvalidData(0x26));
        }
        self.read(add(header, 0x10)?, 2)?; // initial image size, even though168=false
        loop {
            let blocks = self.read(add(header, 0x10)?, 2)?;
            let pcir_last = (self.read(add(header, 0x15)?, 1)? >> 7) as u8;
            let npde = self.npde(header, blocks, pcir_last)?;
            let code_type = self.read(add(header, 0x14)?, 1)? as u8;
            let mut entry_checksummed = false;
            let mut csum_img_sig = 0u32;
            let mut csum_fallback = 0u32;
            let mut csum_relative = 0u32;
            let mut pcir_bytes = [0u8; 22];
            let mut npde_bytes = [0u8; 12];
            let mut ext_default_rec = [0u8; 12];
            let mut ext_fallback_rec = [0u8; 12];
            if verify_checksums
                && code_type != 3
                && npde.flags & 4 == 0
                && checksummed_end <= offset
            {
                let end = add(offset, blocks * 512)?;
                let mut at = offset;
                let mut sum = 0u8;
                while at < end {
                    let word = self.read(at, 4)?;
                    sum = sum
                        .wrapping_add(word as u8)
                        .wrapping_add((word >> 8) as u8)
                        .wrapping_add((word >> 16) as u8)
                        .wrapping_add((word >> 24) as u8);
                    if audit.is_some() {
                        if at == offset {
                            csum_img_sig = word & 0xffff;
                        } else if at == offset + 0x14 {
                            csum_fallback = (word >> 16) & 0xffff;
                        } else if at == offset + 0x18 {
                            csum_relative = word & 0xffff;
                        }
                        capture_window(at, word, header, &mut pcir_bytes);
                        capture_window(at, word, npde.extension, &mut npde_bytes);
                        if code_type == 0x70 {
                            if let Some(ext_abs) = header.checked_add(npde.pcir_len) {
                                capture_window(at, word, ext_abs, &mut ext_default_rec);
                            }
                            if at >= offset + 0x18
                                && csum_fallback >= 0x1a
                                && let Some(fb_abs) = offset.checked_add(csum_fallback)
                            {
                                capture_window(at, word, fb_abs, &mut ext_fallback_rec);
                            }
                        }
                    }
                    at = add(at, 4)?;
                }
                if sum != 0 {
                    return Err(Error::InvalidData(0x27));
                }
                checksummed_end = end;
                entry_checksummed = blocks > 0 && blocks == npde.next_blocks;
            }
            if result.count == N {
                return Err(Error::Capacity);
            }
            let mut extension = add(relative, self.read(add(header, 0xa)?, 2)?)?;
            if self.read(add(header, 0x14)?, 1)? == 0x70 {
                let fallback = self.read(add(offset, 0x16)?, 2)?;
                if self.read(add(offset, extension)?, 4)? != 0x4e425349 {
                    extension = fallback;
                    if self.read(add(offset, extension)?, 4)? != 0x4e425349 {
                        return Err(Error::InvalidData(0x28));
                    }
                }
            }
            result.entries[result.count] = Descriptor {
                relative_offset: offset - base,
                bytes: npde.next_blocks * 512,
                extension_offset: extension,
                code_type,
            };
            if result.count < 64
                && let Some(a) = audit.as_deref_mut()
            {
                let bit = 1u64 << result.count;
                let img_end = npde
                    .next_blocks
                    .checked_mul(512)
                    .and_then(|bytes| offset.checked_add(bytes));
                let meta_ok = relative >= 0x1a
                    && npde.pcir_len >= 0x18
                    && blocks > 0
                    && npde.next_blocks > 0
                    && header >= offset
                    && npde.meta_end.zip(img_end).is_some_and(|(m, e)| m <= e);
                if meta_ok {
                    a.metadata_in_extent_mask |= bit;
                }
                if entry_checksummed
                    && meta_ok
                    && (offset & 3) == 0
                    && let Some(end) = img_end
                    && let Some(isbn_kind) = checksum_bytes_match_metadata(
                        offset,
                        end,
                        csum_img_sig,
                        csum_fallback,
                        csum_relative,
                        relative,
                        header_sig,
                        blocks,
                        pcir_last,
                        code_type,
                        extension,
                        &npde,
                        &pcir_bytes,
                        &npde_bytes,
                        &ext_default_rec,
                        &ext_fallback_rec,
                    )
                {
                    a.checksummed_mask |= bit;
                    if let Some(kind) = isbn_kind
                        && result.count < 8
                    {
                        a.isbn_kind_mask |= 1u8 << result.count;
                        a.isbn_kinds[result.count] = kind;
                    }
                }
            }
            result.count += 1;
            if npde.last != 0 {
                return Ok(());
            }
            let next = add(offset, npde.next_blocks * 512)?;
            if next <= offset {
                return Err(Error::NonProgressing);
            }
            offset = next;
            relative = self.read(add(offset, 0x18)?, 2)?;
            header = add(offset, relative)?;
            header_sig = self.read(header, 4)?;
            if !rom_validate::is_header_signature(header_sig) {
                return Err(Error::InvalidData(0x26));
            }
        }
    }

    /// Directly verifies a `code_type == 3` (UEFI GOP) descriptor's live expansion-image
    /// signature, PCI Data Structure header, optional NPDE bounds/length, `last` indicator,
    /// absence of an `"ISBN"` record at its extension/fallback offsets (guarding against a
    /// `0x70` image whose `code_type` byte flipped to `3`), and—when terminal—erased/zeroed
    /// flash immediately after `end` (guarding against a `last=1` bit-flip truncating a
    /// following `0x70 RI` image).
    pub fn verify_uefi_code3_descriptor(
        &mut self,
        d: &Descriptor,
        is_last: bool,
        end: u32,
    ) -> bool {
        let offset = d.relative_offset;
        if d.code_type != 3 || (offset & 3) != 0 {
            return false;
        }
        let Ok(img_sig) = self.read(offset, 2) else {
            return false;
        };
        if !rom_validate::is_image_signature(img_sig) {
            return false;
        }
        let Ok(fallback) = self.read(offset + 0x16, 2) else {
            return false;
        };
        let Ok(relative) = self.read(offset + 0x18, 2) else {
            return false;
        };
        let Some(header) = offset.checked_add(relative) else {
            return false;
        };
        if relative < 0x1a {
            return false;
        }
        let Ok(header_sig) = self.read(header, 4) else {
            return false;
        };
        if !rom_validate::is_header_signature(header_sig) {
            return false;
        }
        let Ok(blocks) = self.read(header + 0x10, 2) else {
            return false;
        };
        let Ok(code_type) = self.read(header + 0x14, 1) else {
            return false;
        };
        let Ok(pcir_ind) = self.read(header + 0x15, 1) else {
            return false;
        };
        if blocks == 0 || code_type != 3 {
            return false;
        }
        let Ok(npde) = self.npde(header, blocks, (pcir_ind >> 7) as u8) else {
            return false;
        };
        if npde.pcir_len < 0x18
            || npde.next_blocks == 0
            || relative.checked_add(npde.pcir_len) != Some(d.extension_offset)
            || !npde.meta_end.is_some_and(|me| me <= end)
            || npde.next_blocks.checked_mul(512) != Some(d.bytes)
            || (npde.last != 0) != is_last
        {
            return false;
        }
        // Reject a `0x70` NVGI/ISBN image whose `code_type` byte flipped to `3`.
        let Some(ext_rec) = offset.checked_add(d.extension_offset) else {
            return false;
        };
        if ext_rec.checked_add(4).is_none_or(|e| e > end)
            || !matches!(self.read(ext_rec, 4), Ok(v) if v != 0x4e42_5349)
        {
            return false;
        }
        if fallback >= 0x1a
            && let Some(fb_rec) = offset.checked_add(fallback)
            && fb_rec.checked_add(4).is_some_and(|e| e <= end)
            && !matches!(self.read(fb_rec, 4), Ok(v) if v != 0x4e42_5349)
        {
            return false;
        }
        // When an unchecksummed `code_type == 3` image claims `last == 1`, verify the boundary
        // immediately following `end` is erased (`0xffff_ffff`) or zeroed (`0x0000_0000`) flash
        // rather than a prematurely truncated trailing PCI ROM / `0x70 RI` image.
        if is_last {
            let max_bytes = self.selection.max_bytes();
            let mut probe = end;
            let mut checked = 0u32;
            while checked < 4 && (probe as usize).saturating_add(4) <= max_bytes {
                match self.read(probe, 4) {
                    Ok(0xffff_ffff) | Ok(0x0000_0000) => {}
                    _ => return false,
                }
                probe = probe.wrapping_add(4);
                checked += 1;
            }
            if checked != 4 {
                return false;
            }
        }
        true
    }
}
struct NpdeInfo {
    next_blocks: u32,
    last: u8,
    flags: u8,
    pcir_len: u32,
    extension: u32,
    present: bool,
    length: u32,
    meta_end: Option<u32>,
}
fn capture_window(at: u32, word: u32, base: u32, dst: &mut [u8]) {
    let Some(end) = base.checked_add(dst.len() as u32) else {
        return;
    };
    if at + 4 <= base || at >= end {
        return;
    }
    let mut b = 0u32;
    while b < 4 {
        let pos = at + b;
        if pos >= base && pos < end {
            dst[(pos - base) as usize] = (word >> (b * 8)) as u8;
        }
        b += 1;
    }
}
/// Returns `Some(Some(kind))` for a verified `0x70` image (binding `kind` to the checksummed
/// 12-byte `"ISBN"` record), `Some(None)` for a verified non-`0x70` image, or `None` on mismatch.
#[allow(clippy::too_many_arguments)]
fn checksum_bytes_match_metadata(
    offset: u32,
    end: u32,
    csum_img_sig: u32,
    csum_fallback: u32,
    csum_relative: u32,
    relative: u32,
    header_sig: u32,
    blocks: u32,
    pcir_last: u8,
    code_type: u8,
    extension: u32,
    npde: &NpdeInfo,
    pcir_bytes: &[u8; 22],
    npde_bytes: &[u8; 12],
    ext_default_rec: &[u8; 12],
    ext_fallback_rec: &[u8; 12],
) -> Option<Option<u16>> {
    if !rom_validate::is_image_signature(csum_img_sig)
        || csum_relative != relative
        || le::idx::u32(pcir_bytes, 0) != header_sig
        || u32::from(le::idx::u16(pcir_bytes, 0x0a)) != npde.pcir_len
        || u32::from(le::idx::u16(pcir_bytes, 0x10)) != blocks
        || pcir_bytes[0x14] != code_type
        || (pcir_bytes[0x15] >> 7) != pcir_last
    {
        return None;
    }
    let ext_default = relative.wrapping_add(npde.pcir_len);
    let isbn_kind = if code_type == 0x70 {
        let csum_default_is_isbn = ext_default
            .checked_add(4)
            .and_then(|e| offset.checked_add(e))
            .is_some_and(|e| e <= end)
            && le::idx::u32(ext_default_rec, 0) == 0x4e42_5349;
        let (expected_ext, rec_bytes) = if csum_default_is_isbn {
            (ext_default, ext_default_rec)
        } else {
            if csum_fallback < 0x1a {
                return None;
            }
            (csum_fallback, ext_fallback_rec)
        };
        if extension != expected_ext
            || expected_ext
                .checked_add(12)
                .and_then(|e| offset.checked_add(e))
                .is_none_or(|e| e > end)
            || le::idx::u32(rec_bytes, 0) != 0x4e42_5349
        {
            return None;
        }
        Some(le::idx::u16(rec_bytes, 10))
    } else {
        if extension != ext_default {
            return None;
        }
        None
    };
    let csum_has_npde = npde.extension.checked_add(6).is_some_and(|e| e <= end)
        && le::idx::u32(npde_bytes, 0) == 0x4544_504e
        && npde_revision_supported(u32::from(le::idx::u16(npde_bytes, 4)));
    let npde_ok = if npde.present {
        let len_ok = npde.length >= 0xa
            && npde
                .extension
                .checked_add(npde.length)
                .is_some_and(|e| e <= end)
            && u32::from(le::idx::u16(npde_bytes, 6)) == npde.length
            && u32::from(le::idx::u16(npde_bytes, 8)) == npde.next_blocks;
        let last_flags_ok = if npde.length < 0xb {
            let expected_last = if npde.next_blocks < blocks {
                0
            } else {
                pcir_last
            };
            npde.last == expected_last && npde.flags == 0
        } else {
            (npde_bytes[0x0a] >> 7) == npde.last
                && if npde.length == 0xb {
                    npde.flags == 0
                } else {
                    npde_bytes[0x0b] == npde.flags
                }
        };
        csum_has_npde && len_ok && last_flags_ok
    } else {
        !csum_has_npde
    };
    npde_ok.then_some(isbn_kind)
}
fn add(a: u32, b: u32) -> Result<u32, Error> {
    a.checked_add(b).ok_or(Error::Bounds)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;
    struct Io {
        reads: Vec<u32>,
    }
    impl RegisterIo for Io {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.reads.push(offset);
            Ok(if offset == PROM_BASE {
                0x44332211
            } else {
                0x88776655
            })
        }
        fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
            panic!("no writes")
        }
    }
    #[test]
    fn formatted_access_crossing_and_bounds_do_not_invent_narrow_mmio() {
        let selection =
            PromSelection::select(0x14, 0, crate::gpu::RuntimeVariant::PfMonolithic).unwrap();
        for width in [1, 2, 4] {
            for offset in 0..4 {
                let mut io = Io { reads: Vec::new() };
                let result = Reader::new(selection, &mut io).read(offset, width).unwrap();
                let bytes = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
                let expected = bytes[offset as usize..(offset + width) as usize]
                    .iter()
                    .enumerate()
                    .fold(0u32, |sum, (i, b)| sum | (*b as u32) << (8 * i));
                assert_eq!(result, expected);
                assert_eq!(
                    io.reads,
                    if offset + width > 4 {
                        std::vec![PROM_BASE, PROM_BASE + 4]
                    } else {
                        std::vec![PROM_BASE]
                    }
                );
            }
        }
        let mut io = Io { reads: Vec::new() };
        for (offset, width) in [(u32::MAX, 4), (0x7ffff, 2), (0, 3)] {
            assert_eq!(
                Reader::new(selection, &mut io).read(offset, width),
                Err(Error::Bounds)
            );
        }
        assert!(io.reads.is_empty());
    }

    /// PROM window built from `(offset, word)` pairs; every other word reads as erased flash.
    struct View {
        words: &'static [(u32, u32)],
        reads: Vec<u32>,
    }
    impl RegisterIo for View {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            let offset = offset - PROM_BASE;
            self.reads.push(offset);
            Ok(self
                .words
                .iter()
                .find(|(at, _)| *at == offset)
                .map_or(u32::MAX, |(_, word)| *word))
        }
        fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
            panic!("no writes")
        }
    }
    fn gm107() -> PromSelection {
        PromSelection::select(0x11, 7, crate::gpu::RuntimeVariant::PfMonolithic).unwrap()
    }
    /// IFR header words of the GTX 750 Ti nvflash file: `NVGI`, fixed1 v1 with data
    /// size 0x10, and the image base 0x600 at data size + 4.
    const IFR: [(u32, u32); 3] = [(0, 0x4947_564e), (4, 0x0010_0192), (0x14, 0x600)];
    const fn at(base: u32, word: (u32, u32)) -> (u32, u32) {
        (base + word.0, word.1)
    }

    #[test]
    fn gm107_window_image_at_zero_resolves_base_zero_with_one_read() {
        // GTX 750 Ti window under stock 580 (mmiotrace 2026-12-06): `55 AA` at 0, and the
        // IFR seen 0x600 below 0x40000. The base is 0 and nothing reads the IFR.
        static WORDS: [(u32, u32); 4] = [
            (0, 0xeb7b_aa55),
            at(0x3fa00, IFR[0]),
            at(0x3fa00, IFR[1]),
            at(0x3fa00, IFR[2]),
        ];
        let mut io = View {
            words: &WORDS,
            reads: Vec::new(),
        };
        assert_eq!(Reader::new(gm107(), &mut io).copy_base(), Ok(Some(0)));
        assert_eq!(io.reads, [0]);
        // The IFR copy is still inside the GM107 read bound, so the reader can see it.
        io.reads.clear();
        let mut reader = Reader::new(gm107(), &mut io);
        assert_eq!(reader.read(0x3fa00, 4), Ok(0x4947_564e));
        assert_eq!(reader.read(0x3fffc, 4), Ok(u32::MAX));
    }

    #[test]
    fn nvgi_first_window_resolves_the_ifr_image_base() {
        // A window that starts at the flash start (the nvflash file layout).
        static WORDS: [(u32, u32); 4] = [IFR[0], IFR[1], IFR[2], (0x600, 0xeb7b_aa55)];
        let mut io = View {
            words: &WORDS,
            reads: Vec::new(),
        };
        assert_eq!(Reader::new(gm107(), &mut io).copy_base(), Ok(Some(0x600)));
        // signature(0), the 0/4/8 header reads, the fixed1 base, then signature(base).
        assert_eq!(io.reads, [0, 0, 4, 8, 0x14, 0x600]);
    }

    #[test]
    fn ri_mount_view_accepts_only_zero_based_descriptors() {
        let mut descriptors = rom_descriptors::Descriptors::<8>::EMPTY;
        assert!(descriptors.is_zero_based());
        descriptors.image_base = 0x600;
        assert!(!descriptors.is_zero_based());
    }

    #[test]
    fn nvgi_first_window_without_an_image_at_the_base_has_no_copy_base() {
        static WORDS: [(u32, u32); 3] = [IFR[0], IFR[1], IFR[2]];
        let mut io = View {
            words: &WORDS,
            reads: Vec::new(),
        };
        assert_eq!(Reader::new(gm107(), &mut io).copy_base(), Ok(None));
        assert_eq!(io.reads, [0, 0, 4, 8, 0x14, 0x600]);
    }

    #[test]
    fn maxwell_reads_stop_at_the_selected_bound() {
        // The bound is the +0x158 value. Stock itself can read past it (see `MAXWELL_PASCAL_MAX_BYTES`);
        // this checks that our reader refuses rather than reads beyond the selected bound.
        static WORDS: [(u32, u32); 0] = [];
        let mut io = View {
            words: &WORDS,
            reads: Vec::new(),
        };
        let mut reader = Reader::new(gm107(), &mut io);
        assert_eq!(reader.read(0x3fffc, 4), Ok(u32::MAX));
        assert_eq!(reader.read(0x3fffe, 4), Err(Error::Bounds));
        assert_eq!(reader.read(0x40000, 1), Err(Error::Bounds));
        assert_eq!(io.reads, [0x3fffc]);
    }

    #[test]
    fn descriptor_inforom_audit_rejects_transient_terminal_bit_and_bad_secondary_signature() {
        struct SliceIo {
            rom: Vec<u8>,
            glitch_off: Option<u32>,
            glitch_or: u32,
            glitched: bool,
        }
        impl RegisterIo for SliceIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                let rel = (offset - PROM_BASE) as usize;
                let mut w = if rel + 4 <= self.rom.len() {
                    u32::from_le_bytes([
                        self.rom[rel],
                        self.rom[rel + 1],
                        self.rom[rel + 2],
                        self.rom[rel + 3],
                    ])
                } else {
                    u32::MAX
                };
                if self.glitch_off == Some(rel as u32) && !self.glitched {
                    self.glitched = true;
                    w |= self.glitch_or;
                }
                Ok(w)
            }
            fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
                panic!("no writes")
            }
        }
        let make_two_img = |sig1: [u8; 2]| -> Vec<u8> {
            let mut rom = std::vec![0u8; 0x1000];
            for (at, sig, last) in [(0usize, [0x55, 0xaa], 0u8), (0x800usize, sig1, 0x80u8)] {
                rom[at..at + 2].copy_from_slice(&sig);
                rom[at + 0x18..at + 0x1a].copy_from_slice(&0x40u16.to_le_bytes());
                let h = at + 0x40;
                rom[h..h + 4].copy_from_slice(b"PCIR");
                rom[h + 0x0a..h + 0x0c].copy_from_slice(&0x18u16.to_le_bytes());
                rom[h + 0x10..h + 0x12].copy_from_slice(&4u16.to_le_bytes());
                rom[h + 0x14] = 0x00;
                rom[h + 0x15] = last;
                let sum = rom[at..at + 0x7ff]
                    .iter()
                    .fold(0u8, |acc, &b| acc.wrapping_add(b));
                rom[at + 0x7ff] = 0u8.wrapping_sub(sum);
            }
            rom
        };

        // 1. Clean 2-image chain with accepted signatures passes both audit masks.
        let mut clean_io = SliceIo {
            rom: make_two_img([0x55, 0xaa]),
            glitch_off: None,
            glitch_or: 0,
            glitched: false,
        };
        let mut desc = rom_descriptors::Descriptors::<8>::EMPTY;
        let mut audit = DescriptorAudit::default();
        Reader::new(gm107(), &mut clean_io)
            .descriptors_into_with_audit(&mut desc, Some(&mut audit))
            .unwrap();
        assert_eq!(desc.count, 2);
        assert!(audit.entry_checksummed(0) && audit.metadata_in_extent(0));
        assert!(audit.entry_checksummed(1) && audit.metadata_in_extent(1));

        // 2. Transient terminal bit on ONLY the first discovery read at 0x54 (`header + 0x15`
        //    is byte 1 of dword 0x54) truncates discovery to 1 image, but mismatches the
        //    checksum-pass bytes so entry 0 fails audit.entry_checksummed(0).
        let mut glitch_io = SliceIo {
            rom: make_two_img([0x55, 0xaa]),
            glitch_off: Some(0x54),
            glitch_or: 0x0000_8000,
            glitched: false,
        };
        let mut desc2 = rom_descriptors::Descriptors::<8>::EMPTY;
        let mut audit2 = DescriptorAudit::default();
        Reader::new(gm107(), &mut glitch_io)
            .descriptors_into_with_audit(&mut desc2, Some(&mut audit2))
            .unwrap();
        assert_eq!(desc2.count, 1);
        assert!(!audit2.entry_checksummed(0));

        // 3. Invalid secondary image signature (`0x1234`) with valid PCIR and valid checksum
        //    is still accepted by stock discovery (`count == 2`) but refused by audit.
        let mut bad_sig_io = SliceIo {
            rom: make_two_img([0x34, 0x12]),
            glitch_off: None,
            glitch_or: 0,
            glitched: false,
        };
        let mut desc3 = rom_descriptors::Descriptors::<8>::EMPTY;
        let mut audit3 = DescriptorAudit::default();
        Reader::new(gm107(), &mut bad_sig_io)
            .descriptors_into_with_audit(&mut desc3, Some(&mut audit3))
            .unwrap();
        assert_eq!(desc3.count, 2);
        assert!(audit3.entry_checksummed(0));
        assert!(!audit3.entry_checksummed(1));

        // 4. 0x70 image with default ISBN/RI at 0x58 and fallback ISBN/BV at 0x80: a transient
        //    all-ones read on the post-checksum default-ISBN check forces discovery to pick the
        //    fallback (0x80), but audit sees ISBN at 0x58 during the checksum pass and refuses.
        struct NthGlitchIo {
            rom: Vec<u8>,
            target: u32,
            hits: usize,
            glitch_hit: usize,
            reads: usize,
        }
        impl RegisterIo for NthGlitchIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.reads += 1;
                let rel = (offset - PROM_BASE) as usize;
                if rel as u32 == self.target {
                    self.hits += 1;
                    if self.hits == self.glitch_hit {
                        return Ok(u32::MAX);
                    }
                }
                Ok(if rel + 4 <= self.rom.len() {
                    u32::from_le_bytes([
                        self.rom[rel],
                        self.rom[rel + 1],
                        self.rom[rel + 2],
                        self.rom[rel + 3],
                    ])
                } else {
                    u32::MAX
                })
            }
            fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
                panic!("no writes")
            }
        }
        let mut rom70 = std::vec![0u8; 0x800];
        rom70[0..2].copy_from_slice(&[0x55, 0xaa]);
        rom70[0x16..0x18].copy_from_slice(&0x80u16.to_le_bytes());
        rom70[0x18..0x1a].copy_from_slice(&0x40u16.to_le_bytes());
        rom70[0x40..0x44].copy_from_slice(b"PCIR");
        rom70[0x4a..0x4c].copy_from_slice(&0x18u16.to_le_bytes());
        rom70[0x50..0x52].copy_from_slice(&4u16.to_le_bytes());
        rom70[0x54] = 0x70;
        rom70[0x55] = 0x80;
        rom70[0x58..0x5c].copy_from_slice(b"ISBN");
        rom70[0x62..0x64].copy_from_slice(b"RI");
        rom70[0x80..0x84].copy_from_slice(b"ISBN");
        rom70[0x8a..0x8c].copy_from_slice(b"BV");
        let sum70 = rom70[..0x7ff]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        rom70[0x7ff] = 0u8.wrapping_sub(sum70);

        // Read #1 at 0x58 is the checksum pass; read #2 is the post-checksum ISBN selection check.
        // Wait: npde() reads align16(0x40 + 0x18) = 0x60 (not 0x58), so hit #1 = checksum, #2 = ISBN check.
        let mut g70 = NthGlitchIo {
            rom: rom70.clone(),
            target: 0x58,
            hits: 0,
            glitch_hit: 2,
            reads: 0,
        };
        let mut desc4 = rom_descriptors::Descriptors::<8>::EMPTY;
        let mut audit4 = DescriptorAudit::default();
        Reader::new(gm107(), &mut g70)
            .descriptors_into_with_audit(&mut desc4, Some(&mut audit4))
            .unwrap();
        assert_eq!(desc4.count, 1);
        assert_eq!(desc4.entries[0].extension_offset, 0x80);
        assert!(!audit4.entry_checksummed(0));

        // Without the glitch, discovery picks default 0x58 and audit binds `"RI"` (`0x4952`).
        let mut ok70 = NthGlitchIo {
            rom: rom70.clone(),
            target: 0x58,
            hits: 0,
            glitch_hit: usize::MAX,
            reads: 0,
        };
        let mut desc5 = rom_descriptors::Descriptors::<8>::EMPTY;
        let mut audit5 = DescriptorAudit::default();
        Reader::new(gm107(), &mut ok70)
            .descriptors_into_with_audit(&mut desc5, Some(&mut audit5))
            .unwrap();
        assert_eq!(desc5.entries[0].extension_offset, 0x58);
        assert!(audit5.entry_checksummed(0));
        assert_eq!(audit5.isbn_kind(0), Some(u16::from_le_bytes(*b"RI")));

        // 5. Fallback-only 0x70 image (non-ISBN bytes at 0x58, valid ISBN/BV at 0x80) binds `"BV"`.
        let mut fb_only = rom70;
        fb_only[0x58..0x5c].copy_from_slice(&[0u8; 4]);
        let sum_fb = fb_only[..0x7ff]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        fb_only[0x7ff] = 0u8.wrapping_sub(sum_fb);
        let mut fb_io = NthGlitchIo {
            rom: fb_only,
            target: 0x58,
            hits: 0,
            glitch_hit: usize::MAX,
            reads: 0,
        };
        let mut desc6 = rom_descriptors::Descriptors::<8>::EMPTY;
        let mut audit6 = DescriptorAudit::default();
        Reader::new(gm107(), &mut fb_io)
            .descriptors_into_with_audit(&mut desc6, Some(&mut audit6))
            .unwrap();
        assert_eq!(desc6.entries[0].extension_offset, 0x80);
        assert!(audit6.entry_checksummed(0));
        assert_eq!(audit6.isbn_kind(0), Some(u16::from_le_bytes(*b"BV")));

        // Maxwell's header walk accepts a valid descriptor chain without reading image payloads
        // for checksums. Two 0x800-byte images save exactly 1,024 32-bit PROM reads.
        let rom = make_two_img([0x55, 0xaa]);
        let mut full = NthGlitchIo {
            rom: rom.clone(),
            target: u32::MAX,
            hits: 0,
            glitch_hit: usize::MAX,
            reads: 0,
        };
        let mut headers = NthGlitchIo {
            rom,
            target: u32::MAX,
            hits: 0,
            glitch_hit: usize::MAX,
            reads: 0,
        };
        let mut full_desc = rom_descriptors::Descriptors::<8>::EMPTY;
        let mut header_desc = rom_descriptors::Descriptors::<8>::EMPTY;
        Reader::new(gm107(), &mut full)
            .descriptors_into(&mut full_desc)
            .unwrap();
        Reader::new(gm107(), &mut headers)
            .descriptors_into_headers(&mut header_desc, &mut DescriptorAudit::default())
            .unwrap();
        assert_eq!(full_desc, header_desc);
        assert_eq!(full.reads - headers.reads, 1024);
    }
}
