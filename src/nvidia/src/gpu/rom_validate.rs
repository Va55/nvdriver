//! Original `_nv059839rm` / `_nv000307rm` image acceptance and metadata.
//! Unchecked original reads and nonprogressing chains are explicit safety errors.
use nv_rs_abi::NvStatus;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SafetyError {
    Bounds,
    NonProgressing,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Validation {
    pub status: NvStatus,
    pub consumed: u32,
    pub image_types: u32,
    /// Caller-initialized original 0x58-byte source diagnostic record.
    pub diagnostics: [u8; 0x58],
}
pub(super) fn read<const N: usize>(data: &[u8], offset: u32) -> Result<[u8; N], SafetyError> {
    let start = offset as usize;
    let end = start.checked_add(N).ok_or(SafetyError::Bounds)?;
    data.get(start..end)
        .ok_or(SafetyError::Bounds)?
        .try_into()
        .map_err(|_| SafetyError::Bounds)
}
pub(super) fn byte(data: &[u8], offset: u32) -> Result<u8, SafetyError> {
    Ok(read::<1>(data, offset)?[0])
}
pub(super) fn word(data: &[u8], offset: u32) -> Result<u16, SafetyError> {
    crate::le::get::u16(data, offset as usize).ok_or(SafetyError::Bounds)
}
pub(super) fn dword(data: &[u8], offset: u32) -> Result<u32, SafetyError> {
    crate::le::get::u32(data, offset as usize).ok_or(SafetyError::Bounds)
}
/// An expansion-image signature stock accepts: `55 AA`, `56 4E`, `77 BB`.
pub fn is_image_signature(word: u32) -> bool {
    [0xaa55, 0x4e56, 0xbb77].contains(&word)
}
pub(super) fn is_header_signature(signature: u32) -> bool {
    [0x52494350, 0x5344504e, 0x53494752].contains(&signature)
}
/// `NV_PCI_DATA_EXT_REV_10` / `_11`: the `NPDE` layouts stock 580 applies. Any other revision leaves the image
/// length and the last-image bit of the PCI data structure in force.
pub(super) const fn npde_revision_supported(revision: u32) -> bool {
    matches!(revision, 0x100 | 0x101)
}
pub(super) fn pcir_header_end(header: u32, length: u16) -> Option<u32> {
    // The indicator at +0x15 is the last field consumed.
    if length < 0x16 {
        return None;
    }
    header.checked_add(u32::from(length))
}
fn put(record: &mut [u8; 0x58], offset: usize, value: u32) {
    crate::le::idx::put_u32(record, offset, value);
}
/// Exact optional NPDE override in `_nv000307rm`.
pub(super) fn npde(
    data: &[u8],
    header: u32,
    blocks: u32,
    mut last: u8,
) -> Result<(u32, u8, u8), SafetyError> {
    let extension = header
        .checked_add(u32::from(word(data, header + 0xa)?))
        .and_then(|n| n.checked_add(0xf))
        .ok_or(SafetyError::Bounds)?
        & !0xf;
    if dword(data, extension)? != 0x4544504e
        || !npde_revision_supported(word(data, extension + 4)?.into())
    {
        return Ok((blocks, last, 0));
    }
    let length = word(data, extension + 6)?;
    let next_blocks = u32::from(word(data, extension + 8)?);
    let mut flags = 0;
    if length < 0xb {
        if next_blocks < blocks {
            last = 0;
        }
    } else {
        last = byte(data, extension + 0xa)? >> 7;
        if length != 0xb {
            flags = byte(data, extension + 0xb)?;
        }
    }
    Ok((next_blocks, last, flags))
}

/// Parse a CPU-owned image. `flags` and `platform_92b` must come from the
/// selected constructor source policy; they are not universal defaults.
/// `data.len()` is the declared available image length. No mutation to image
/// bytes occurs here: normalization is a separate constructor operation.
pub fn validate(
    data: &[u8],
    packed_pci: u32,
    flags: u32,
    platform_92b: bool,
    diagnostics: [u8; 0x58],
) -> Result<Validation, SafetyError> {
    if data.len() > u32::MAX as usize {
        return Err(SafetyError::Bounds);
    }
    let mut result = Validation {
        status: NvStatus(0xffff),
        consumed: 0,
        image_types: 0,
        diagnostics,
    };
    if data.is_empty() {
        return Ok(result);
    }
    let mut offset = 0u32;
    let mut suitable = false;
    let mut checksummed_end = 0;
    loop {
        result.consumed = offset;
        let signature = word(data, offset)?;
        if !is_image_signature(signature.into()) {
            result.diagnostics[0] = 0x24;
            put(&mut result.diagnostics, 0x50, u32::from(signature));
            break;
        }
        if data.len() < offset as usize + 0x200 {
            result.diagnostics[0] = 0x2a;
            break;
        }
        let header = offset
            .checked_add(u32::from(word(data, offset + 0x18)?))
            .ok_or(SafetyError::Bounds)?;
        let signature = dword(data, header)?;
        if !is_header_signature(signature) {
            result.diagnostics[0] = 0x25;
            put(&mut result.diagnostics, 0x54, signature);
            break;
        }
        let code = byte(data, header + 0x14)?;
        if code == 3 {
            result.status = NvStatus::OK;
            break;
        }
        let matching_pci = flags & 0x20 == 0 || dword(data, header + 4)? == packed_pci;
        let class = (u32::from(byte(data, header + 0xd)?) << 16)
            | (u32::from(byte(data, header + 0xe)?) << 8)
            | u32::from(byte(data, header + 0xf)?);
        if class & 0xfffdff == 3 && code < 4 && matching_pci {
            suitable = true;
            result.image_types |= 1;
        } else if code == 0x70 {
            result.image_types |= 2;
        }
        if flags & 2 != 0 && word(data, header + 4)? != 0x10de {
            result.diagnostics[0] = 0x2b;
            break;
        }
        let last = byte(data, header + 0x15)? >> 7;
        let blocks = u32::from(word(data, header + 0x10)?);
        let original_bytes = blocks * 0x200;
        let original_end = offset
            .checked_add(original_bytes)
            .ok_or(SafetyError::Bounds)?;
        if data.len() < original_end as usize {
            result.diagnostics[0] = 0x2c;
            break;
        }
        result.consumed = original_end;
        let (next_blocks, last, npde_flags) = npde(data, header, blocks, last)?;
        let count = result.diagnostics[1] as usize;
        if count < 8 {
            if dword(&result.diagnostics, 0x4c)? == 0 {
                put(&mut result.diagnostics, 0x4c, blocks);
            }
            result.diagnostics[2 + count] = last;
            put(&mut result.diagnostics, 0xc + 4 * count, offset);
            put(&mut result.diagnostics, 0x2c + 4 * count, next_blocks);
            result.diagnostics[1] += 1;
        }
        let next = offset
            .checked_add(next_blocks * 0x200)
            .ok_or(SafetyError::Bounds)?;
        let mut bad_checksum = false;
        if flags & 0x11 != 0 && checksummed_end <= offset && npde_flags & 4 == 0 {
            let bytes = data
                .get(offset as usize..original_end as usize)
                .ok_or(SafetyError::Bounds)?;
            bad_checksum = bytes.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)) != 0
                && flags & 1 != 0
                && !platform_92b;
            checksummed_end = original_end;
        }
        if bad_checksum {
            result.diagnostics[0] = 0x27;
            if flags & 4 == 0 {
                result.consumed = next;
            }
            break;
        }
        if flags & 4 != 0 {
            result.status = NvStatus::OK;
            break;
        }
        if next <= offset && last == 0 {
            return Err(SafetyError::NonProgressing);
        }
        offset = next;
        result.consumed = offset;
        if last != 0 {
            result.status = NvStatus::OK;
            break;
        }
    }
    if flags & 8 != 0 && !suitable {
        result.status = NvStatus(0xffff);
    }
    Ok(result)
}

/// Result of walking a PCI/NVIDIA (`PCIR`/`NPDS`/`RGIS` + optional `NPDE`)
/// expansion ROM chain from offset 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExpansionRomWalk {
    /// Declared byte stride of image 0 (`0` if offset 0 has no valid image header).
    pub img0_len: usize,
    /// Sum of leading UEFI (`code_type == 3`) image strides encountered after
    /// image 0 before the first non-UEFI image.
    pub uefi_skip: usize,
    /// Total declared byte extent once a terminal image (`last != 0`) is reached
    /// and every image's declared range fits inside `data`.
    pub declared_extent: Option<usize>,
}

/// Returns `true` when `npde_ext` does not hold an active NPDE (`"NPDE"`, rev
/// `0x100`/`0x101`) or its declared 16-bit structure length fits within `bound`.
pub(super) fn npde_declared_len_fits(data: &[u8], npde_ext: u32, bound: u32) -> bool {
    let Ok(sig) = dword(data, npde_ext) else {
        return false;
    };
    if sig != 0x4544_504e {
        return true;
    }
    let Ok(rev) = word(data, npde_ext + 4) else {
        return false;
    };
    if !npde_revision_supported(rev.into()) {
        return true;
    }
    let Ok(length) = word(data, npde_ext + 6) else {
        return false;
    };
    npde_ext
        .checked_add(u32::from(length))
        .is_some_and(|end| end <= bound)
}

/// Walks the PCI expansion ROM image chain from offset 0, tracking
/// `(img0_len, uefi_skip)` for Devinit logical-to-ROM translation.
///
/// - When `honor_npde` is `false` (legacy raw BAR0 PROM path), matches the
///   pre-existing PCIR-only `_nv059989rm` stride and termination walk without
///   consulting `NPDE` extensions or requiring full-chain completeness.
/// - When `honor_npde` is `true` (ACPI `_ROM` capture and ACPI Devinit parsing),
///   enforces full declared image bounds across `PCIR`/`NPDS`/`RGIS` and
///   optional `NPDE` overrides (continuing across UEFI `code_type == 3` images)
///   and populates `declared_extent` only once a terminal image (`last != 0`)
///   is reached with every image and NPDE metadata block inside `data`.
pub fn walk_expansion_rom(data: &[u8], honor_npde: bool) -> ExpansionRomWalk {
    let mut walk = ExpansionRomWalk {
        img0_len: 0,
        uefi_skip: 0,
        declared_extent: None,
    };
    if data.is_empty() || data.len() > u32::MAX as usize {
        return walk;
    }
    let mut offset = 0u32;
    let mut max_end = 0usize;
    let mut idx = 0usize;
    let mut seen_non_uefi = false;
    while let Ok(sig) = word(data, offset) {
        if honor_npde {
            if !is_image_signature(u32::from(sig)) {
                break;
            }
            if (data.len() as u64) < u64::from(offset) + 0x200 {
                break;
            }
        } else if sig != 0xaa55 || (data.len() as u64) < u64::from(offset) + 0x1a {
            break;
        }
        let Some(header_off) = offset.checked_add(0x18) else {
            break;
        };
        let Ok(header_rel) = word(data, header_off) else {
            break;
        };
        let Some(header) = offset.checked_add(u32::from(header_rel)) else {
            break;
        };
        let Ok(header_sig) = dword(data, header) else {
            break;
        };
        if honor_npde {
            if !is_header_signature(header_sig) {
                break;
            }
        } else if header_sig != 0x5249_4350 {
            break;
        }
        let (Some(len_off), Some(blocks_off), Some(ctype_off), Some(last_off), Some(header_end)) = (
            header.checked_add(0x0a),
            header.checked_add(0x10),
            header.checked_add(0x14),
            header.checked_add(0x15),
            header.checked_add(0x16),
        ) else {
            break;
        };
        let pcir_end = if honor_npde {
            let Ok(pcir_len_u16) = word(data, len_off) else {
                break;
            };
            let Some(end) = pcir_header_end(header, pcir_len_u16) else {
                break;
            };
            end
        } else {
            0
        };
        let (Ok(blocks_u16), Ok(ctype), Ok(last_byte)) = (
            word(data, blocks_off),
            byte(data, ctype_off),
            byte(data, last_off),
        ) else {
            break;
        };
        let blocks = u32::from(blocks_u16);
        let Some(original_bytes) = blocks.checked_mul(0x200) else {
            break;
        };
        let pcir_last = last_byte >> 7;
        let (stride_bytes, last, next_off) = if !honor_npde {
            (
                original_bytes,
                pcir_last,
                offset.checked_add(original_bytes),
            )
        } else {
            let Some(original_end) = offset.checked_add(original_bytes) else {
                break;
            };
            if (original_end as usize) > data.len() {
                break;
            }
            if original_bytes != 0 && pcir_end > original_end {
                break;
            }
            let Some(npde_ext) = pcir_end.checked_add(0x0f).map(|n| n & !0x0f) else {
                break;
            };
            let (next_blocks, last) = if original_bytes != 0 {
                if npde_ext.checked_add(4).is_some_and(|e| e <= original_end) {
                    let img_slice = &data[..original_end as usize];
                    let Ok((nb, nl, _)) = npde(img_slice, header, blocks, pcir_last) else {
                        break;
                    };
                    if !npde_declared_len_fits(img_slice, npde_ext, original_end) {
                        break;
                    }
                    (nb, nl)
                } else {
                    (blocks, pcir_last)
                }
            } else if npde_ext
                .checked_add(4)
                .is_some_and(|e| (e as usize) <= data.len())
            {
                let Ok((nb, nl, _)) = npde(data, header, blocks, pcir_last) else {
                    break;
                };
                (nb, nl)
            } else {
                break;
            };
            let Some(next_bytes) = next_blocks.checked_mul(0x200) else {
                break;
            };
            let Some(next_end) = offset.checked_add(next_bytes) else {
                break;
            };
            if next_bytes == 0 || (next_end as usize) > data.len() {
                break;
            }
            if original_bytes == 0
                && (pcir_end > next_end
                    || !npde_ext.checked_add(4).is_some_and(|e| e <= next_end)
                    || npde(&data[..next_end as usize], header, blocks, pcir_last).is_err()
                    || !npde_declared_len_fits(&data[..next_end as usize], npde_ext, next_end))
            {
                break;
            }
            if header_end > original_end && header_end > next_end {
                break;
            }
            max_end = max_end.max(original_end as usize).max(next_end as usize);
            (next_bytes, last, Some(next_end))
        };
        if idx == 0 {
            walk.img0_len = stride_bytes as usize;
        } else if ctype == 3 && !seen_non_uefi {
            walk.uefi_skip = walk.uefi_skip.saturating_add(stride_bytes as usize);
        } else if ctype != 3 {
            seen_non_uefi = true;
        }
        if stride_bytes == 0 || last != 0 {
            if honor_npde && last != 0 {
                walk.declared_extent = Some(max_end);
            }
            break;
        }
        let Some(next_off) = next_off else {
            break;
        };
        // `stride_bytes > 0` guarantees `next_off > offset`, bounding iterations
        // by `data.len() / 512`.
        offset = next_off;
        idx += 1;
    }
    walk
}

/// Returns the total declared byte extent of `data` when its PCI/NPDE expansion
/// ROM chain reaches a terminal image (`last != 0`) and fits within `data`.
pub fn declared_extent(data: &[u8]) -> Option<usize> {
    walk_expansion_rom(data, true).declared_extent
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    struct Case {
        spec: [u32; 18],
        status: u32,
        consumed: u32,
        types: u32,
        diagnostics: [u8; 88],
    }
    include!("rom_validate_vectors.rs");
    fn put16(data: &mut [u8], offset: usize, value: u32) {
        data[offset..offset + 2].copy_from_slice(&(value as u16).to_le_bytes());
    }
    fn put32(data: &mut [u8], offset: usize, value: u32) {
        data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    pub(in crate::gpu) fn fixture(s: &[u32; 18]) -> [u8; 2048] {
        let mut data = [0u8; 2048];
        for index in 0..s[15] as usize {
            let off = index * 512;
            put16(&mut data, off, s[2]);
            put16(&mut data, off + 0x18, 0x40);
            put32(&mut data, off + 0x40, s[3]);
            put32(&mut data, off + 0x44, 0x1db5_0000 | s[4]);
            data[off + 0x4d] = (s[6] >> 16) as u8;
            data[off + 0x4e] = (s[6] >> 8) as u8;
            data[off + 0x4f] = s[6] as u8;
            put16(&mut data, off + 0x50, s[7]);
            data[off + 0x54] = s[5] as u8;
            data[off + 0x55] = if index == s[15] as usize - 1 {
                (s[8] << 7) as u8
            } else {
                0
            };
            if s[10] != 0 {
                put16(&mut data, off + 0x4a, 0x20);
                put32(&mut data, off + 0x60, 0x4544504e);
                put16(&mut data, off + 0x64, s[10]);
                put16(&mut data, off + 0x66, s[11]);
                put16(&mut data, off + 0x68, s[12]);
                data[off + 0x6a] = (s[13] << 7) as u8;
                data[off + 0x6b] = s[14] as u8;
            }
            let sum = data[off..off + 511]
                .iter()
                .fold(0u8, |sum, b| sum.wrapping_add(*b));
            data[off + 511] = 0u8.wrapping_sub(sum).wrapping_add(u8::from(s[9] == 0));
        }
        data
    }
    fn diagnostics(count: u8) -> [u8; 88] {
        let mut data = [0; 88];
        data[0] = 0x34;
        data[1] = count;
        put32(&mut data, 0x50, 0xaabbccdd);
        put32(&mut data, 0x54, 0x11223344);
        data
    }
    /// The original validator's outputs for a physical PROM capture
    /// (reports/physical-prom-b3.json), including the diagnostic record.
    #[test]
    #[ignore = "requires a physical PROM capture"]
    fn physical_prom_image_matches_original_validator() {
        extern crate std;
        let path = std::env::var_os("NV_RS_PHYSICAL_PROM").expect("capture the PROM first");
        let data = std::fs::read(path).unwrap();
        assert!(!PHYSICAL_CASES.is_empty());
        for (flags, platform, status, consumed, types, expected) in PHYSICAL_CASES {
            let actual = validate(&data, 0x1db510de, *flags, *platform, diagnostics(0)).unwrap();
            assert_eq!(
                (actual.status.0, actual.consumed, actual.image_types),
                (*status, *consumed, *types),
                "flags={flags:#x} platform={platform}"
            );
            assert_eq!(&actual.diagnostics, expected, "flags={flags:#x}");
        }
    }
    #[test]
    fn original_instruction_cases_match_all_output_bytes() {
        for (index, case) in CASES.iter().enumerate() {
            let data = fixture(&case.spec);
            let actual = validate(
                &data[..case.spec[1] as usize],
                0x1db510de,
                case.spec[0],
                case.spec[16] != 0,
                diagnostics(case.spec[17] as u8),
            )
            .unwrap_or_else(|err| panic!("case {index} {:?}: {err:?}", case.spec));
            assert_eq!(actual.status.0, case.status, "case {index} {:?}", case.spec);
            assert_eq!(
                actual.consumed, case.consumed,
                "case {index} {:?}",
                case.spec
            );
            assert_eq!(
                actual.image_types, case.types,
                "case {index} {:?}",
                case.spec
            );
            assert_eq!(
                actual.diagnostics, case.diagnostics,
                "case {index} {:?}",
                case.spec
            );
        }
    }
    #[test]
    fn untrusted_offsets_and_zero_length_chains_fail_safely() {
        assert_eq!(
            validate(&[0x55], 0, 0, false, [0; 88]),
            Err(SafetyError::Bounds)
        );
        let mut data = fixture(&CASES[0].spec);
        put16(&mut data, 0x18, 0xffff);
        assert_eq!(
            validate(&data[..512], 0, 0, false, [0; 88]),
            Err(SafetyError::Bounds)
        );
        put16(&mut data, 0x18, 0x40);
        put16(&mut data, 0x50, 0);
        data[0x55] = 0;
        assert_eq!(
            validate(&data[..512], 0, 0, false, [0; 88]),
            Err(SafetyError::NonProgressing)
        );
    }

    #[test]
    fn declared_extent_validates_complete_chains_and_rejects_truncated_prefixes() {
        extern crate std;
        let mut rom = std::vec![0u8; 4096 * 2 + 2048 + 512]; // 10,752 B = 21 * 512
                                                             // Image 0 (x86, 4096 B = 8 blocks, last=0)
        put16(&mut rom, 0x00, 0xaa55);
        put16(&mut rom, 0x18, 0x40);
        put32(&mut rom, 0x40, 0x5249_4350); // PCIR
        put16(&mut rom, 0x4a, 0x18);
        put16(&mut rom, 0x50, 8);
        rom[0x54] = 0x00;
        rom[0x55] = 0x00;
        // Image 1 (UEFI code_type=3, PCIR blocks=6 last=1 overridden by NPDE stride=8 last=0)
        let img1 = 4096;
        put16(&mut rom, img1, 0xaa55);
        put16(&mut rom, img1 + 0x18, 0x40);
        put32(&mut rom, img1 + 0x40, 0x5249_4350); // PCIR
        put16(&mut rom, img1 + 0x4a, 0x18);
        put16(&mut rom, img1 + 0x50, 6);
        rom[img1 + 0x54] = 0x03; // UEFI
        rom[img1 + 0x55] = 0x80; // PCIR marks last, NPDE clears it and sets stride=8 to Image 2
        put32(&mut rom, img1 + 0x60, 0x4544_504e); // NPDE
        put16(&mut rom, img1 + 0x64, 0x0100);
        put16(&mut rom, img1 + 0x66, 0x000c);
        put16(&mut rom, img1 + 0x68, 8);
        rom[img1 + 0x6a] = 0x00; // NPDE last=0
                                 // Image 2 (NVFW, 2560 B = 5 blocks, non-4K tail, last=1)
        let img2 = 8192;
        put16(&mut rom, img2, 0xaa55);
        put16(&mut rom, img2 + 0x18, 0x40);
        put32(&mut rom, img2 + 0x40, 0x5249_4350); // PCIR
        put16(&mut rom, img2 + 0x4a, 0x18);
        put16(&mut rom, img2 + 0x50, 5);
        rom[img2 + 0x54] = 0xe0;
        rom[img2 + 0x55] = 0x80;

        // Truncated prefixes at 4K, 8K (missing NVFW after UEFI+NPDE), and 10K must be rejected.
        assert_eq!(declared_extent(&rom[..512]), None);
        assert_eq!(declared_extent(&rom[..4096]), None);
        assert_eq!(declared_extent(&rom[..8192]), None);
        assert_eq!(declared_extent(&rom[..10240]), None);
        // Complete non-4K-aligned image and 4K-padded buffer resolve to exact declared extent
        // and carry the NPDE-derived UEFI skip (`4096`), while legacy PCIR-only mode (`false`)
        // preserves PCIR's own stride (`3072`) without consulting NPDE.
        assert_eq!(
            walk_expansion_rom(&rom, true),
            ExpansionRomWalk {
                img0_len: 4096,
                uefi_skip: 4096,
                declared_extent: Some(10752),
            }
        );
        assert_eq!(
            walk_expansion_rom(&rom, false),
            ExpansionRomWalk {
                img0_len: 4096,
                uefi_skip: 3072,
                declared_extent: None,
            }
        );
        let mut padded = rom.clone();
        padded.resize(12288, 0xff);
        assert_eq!(declared_extent(&padded), Some(10752));
        // Out-of-image `pcir_len` fails ACPI NPDE validation (`true`) while legacy PCIR-only
        // mode (`false`) still extracts `(img0_len, uefi_skip)` for raw BAR0 callers.
        let mut unread_npde = std::vec![0u8; 8192];
        put16(&mut unread_npde, 0x00, 0xaa55);
        put16(&mut unread_npde, 0x18, 0x40);
        put32(&mut unread_npde, 0x40, 0x5249_4350);
        put16(&mut unread_npde, 0x4a, 0x18);
        put16(&mut unread_npde, 0x50, 8);
        unread_npde[0x55] = 0x00;
        put16(&mut unread_npde, 4096, 0xaa55);
        put16(&mut unread_npde, 4096 + 0x18, 0x40);
        put32(&mut unread_npde, 4096 + 0x40, 0x5249_4350);
        put16(&mut unread_npde, 4096 + 0x4a, 0x1000); // pcir_end > original_end
        put16(&mut unread_npde, 4096 + 0x50, 8);
        unread_npde[4096 + 0x54] = 0x03; // UEFI
        unread_npde[4096 + 0x55] = 0x80;
        assert_eq!(declared_extent(&unread_npde), None);
        assert_eq!(
            walk_expansion_rom(&unread_npde, false),
            ExpansionRomWalk {
                img0_len: 4096,
                uefi_skip: 4096,
                declared_extent: None,
            }
        );
        // Zero-block image with NPDE past its returned extent (at 0x200 for a 512 B image)
        // must be rejected so retained slices cannot fail re-validation.
        let mut zero_npde_past = std::vec![0u8; 1024];
        put16(&mut zero_npde_past, 0x00, 0xaa55);
        put16(&mut zero_npde_past, 0x18, 0x40);
        put32(&mut zero_npde_past, 0x40, 0x5249_4350);
        put16(&mut zero_npde_past, 0x4a, 0x1c0); // npde_ext = 0x200 == next_end
        put16(&mut zero_npde_past, 0x50, 0);
        zero_npde_past[0x55] = 0x80;
        put32(&mut zero_npde_past, 0x200, 0x4544_504e);
        put16(&mut zero_npde_past, 0x204, 0x0100);
        put16(&mut zero_npde_past, 0x206, 0x000c);
        put16(&mut zero_npde_past, 0x208, 1);
        zero_npde_past[0x20a] = 0x80;
        assert_eq!(
            walk_expansion_rom(&zero_npde_past, true),
            ExpansionRomWalk {
                img0_len: 0,
                uefi_skip: 0,
                declared_extent: None,
            }
        );
        // Zero-block image whose NPDE fits inside its 512 B extent is accepted and idempotent.
        let mut zero_npde_ok = std::vec![0u8; 1024];
        put16(&mut zero_npde_ok, 0x00, 0xaa55);
        put16(&mut zero_npde_ok, 0x18, 0x40);
        put32(&mut zero_npde_ok, 0x40, 0x5249_4350);
        put16(&mut zero_npde_ok, 0x4a, 0x18); // npde_ext = 0x60 < 0x200
        put16(&mut zero_npde_ok, 0x50, 0);
        zero_npde_ok[0x55] = 0x80;
        put32(&mut zero_npde_ok, 0x60, 0x4544_504e);
        put16(&mut zero_npde_ok, 0x64, 0x0100);
        put16(&mut zero_npde_ok, 0x66, 0x000c);
        put16(&mut zero_npde_ok, 0x68, 1);
        zero_npde_ok[0x6a] = 0x80;
        let expected_ok = ExpansionRomWalk {
            img0_len: 512,
            uefi_skip: 0,
            declared_extent: Some(512),
        };
        assert_eq!(walk_expansion_rom(&zero_npde_ok, true), expected_ok);
        assert_eq!(walk_expansion_rom(&zero_npde_ok[..512], true), expected_ok);
        // Zero-length terminal image is rejected.
        let mut zero_blocks = std::vec![0u8; 512];
        put16(&mut zero_blocks, 0x00, 0xaa55);
        put16(&mut zero_blocks, 0x18, 0x40);
        put32(&mut zero_blocks, 0x40, 0x5249_4350);
        put16(&mut zero_blocks, 0x4a, 0x18);
        put16(&mut zero_blocks, 0x50, 0);
        zero_blocks[0x55] = 0x80;
        assert_eq!(declared_extent(&zero_blocks), None);

        // Malformed PCIR structure length below the 0x16 bytes consumed by the walker
        // (e.g. 0x00, 0x10, 0x15) must be rejected in strict mode even when bytes at +0x10/+0x15
        // look like a valid terminal image, while legacy PCIR-only BAR0 mode preserves its walk.
        for bad_len in [0x00u32, 0x10, 0x15] {
            let mut short_pcir = std::vec![0u8; 512];
            put16(&mut short_pcir, 0x00, 0xaa55);
            put16(&mut short_pcir, 0x18, 0x40);
            put32(&mut short_pcir, 0x40, 0x5249_4350);
            put16(&mut short_pcir, 0x4a, bad_len);
            put16(&mut short_pcir, 0x50, 1);
            short_pcir[0x55] = 0x80;
            assert_eq!(declared_extent(&short_pcir), None);
            assert_eq!(
                walk_expansion_rom(&short_pcir, true),
                ExpansionRomWalk {
                    img0_len: 0,
                    uefi_skip: 0,
                    declared_extent: None,
                }
            );
            assert_eq!(
                walk_expansion_rom(&short_pcir, false),
                ExpansionRomWalk {
                    img0_len: 512,
                    uefi_skip: 0,
                    declared_extent: None,
                }
            );
        }
        // Minimum valid PCIR structure length (0x16) and standard length (0x18) are accepted.
        for ok_len in [0x16u32, 0x18] {
            let mut valid_pcir = std::vec![0u8; 512];
            put16(&mut valid_pcir, 0x00, 0xaa55);
            put16(&mut valid_pcir, 0x18, 0x40);
            put32(&mut valid_pcir, 0x40, 0x5249_4350);
            put16(&mut valid_pcir, 0x4a, ok_len);
            put16(&mut valid_pcir, 0x50, 1);
            valid_pcir[0x55] = 0x80;
            assert_eq!(declared_extent(&valid_pcir), Some(512));
        }

        // Trailing UEFI image (`x86 -> NVFW (0xe0) -> UEFI (0x03)`) must NOT inflate `uefi_skip`
        // for logical offsets inside the preceding NVFW image in either BAR0 or ACPI mode.
        let mut trailing_uefi = std::vec![0u8; 4096 * 3];
        for (off, blocks, ctype, last) in [
            (0usize, 8u32, 0x00u8, 0x00u8),
            (4096, 8, 0xe0, 0x00),
            (8192, 8, 0x03, 0x80),
        ] {
            put16(&mut trailing_uefi, off, 0xaa55);
            put16(&mut trailing_uefi, off + 0x18, 0x40);
            put32(&mut trailing_uefi, off + 0x40, 0x5249_4350);
            put16(&mut trailing_uefi, off + 0x4a, 0x18);
            put16(&mut trailing_uefi, off + 0x50, blocks);
            trailing_uefi[off + 0x54] = ctype;
            trailing_uefi[off + 0x55] = last;
        }
        assert_eq!(
            walk_expansion_rom(&trailing_uefi, true),
            ExpansionRomWalk {
                img0_len: 4096,
                uefi_skip: 0,
                declared_extent: Some(12288),
            }
        );
        assert_eq!(
            walk_expansion_rom(&trailing_uefi, false),
            ExpansionRomWalk {
                img0_len: 4096,
                uefi_skip: 0,
                declared_extent: None,
            }
        );

        // Leading + trailing UEFI (`x86 -> UEFI (4K) -> NVFW (4K) -> UEFI (4K)`) skips only the
        // leading UEFI image preceding NVFW.
        let mut sandwiched_nvfw = std::vec![0u8; 4096 * 4];
        for (off, blocks, ctype, last) in [
            (0usize, 8u32, 0x00u8, 0x00u8),
            (4096, 8, 0x03, 0x00),
            (8192, 8, 0xe0, 0x00),
            (12288, 8, 0x03, 0x80),
        ] {
            put16(&mut sandwiched_nvfw, off, 0xaa55);
            put16(&mut sandwiched_nvfw, off + 0x18, 0x40);
            put32(&mut sandwiched_nvfw, off + 0x40, 0x5249_4350);
            put16(&mut sandwiched_nvfw, off + 0x4a, 0x18);
            put16(&mut sandwiched_nvfw, off + 0x50, blocks);
            sandwiched_nvfw[off + 0x54] = ctype;
            sandwiched_nvfw[off + 0x55] = last;
        }
        assert_eq!(
            walk_expansion_rom(&sandwiched_nvfw, true),
            ExpansionRomWalk {
                img0_len: 4096,
                uefi_skip: 4096,
                declared_extent: Some(16384),
            }
        );
        assert_eq!(
            walk_expansion_rom(&sandwiched_nvfw, false),
            ExpansionRomWalk {
                img0_len: 4096,
                uefi_skip: 4096,
                declared_extent: None,
            }
        );

        // Strict walk rejects an active NPDE whose declared structure length extends past its
        // image bound (both nonzero-block `original_end` and zero-block `next_end`), while
        // `validate()` and the legacy BAR0 walk (`honor_npde = false`) keep their behavior.
        for pcir_blocks in [1u32, 0] {
            let mut oversized_npde = std::vec![0u8; 512];
            put16(&mut oversized_npde, 0x00, 0xaa55);
            put16(&mut oversized_npde, 0x18, 0x40);
            put32(&mut oversized_npde, 0x40, 0x5249_4350);
            put16(&mut oversized_npde, 0x4a, 0x18); // npde_ext = 0x60
            put16(&mut oversized_npde, 0x50, pcir_blocks);
            oversized_npde[0x55] = 0x80;
            put32(&mut oversized_npde, 0x60, 0x4544_504e); // "NPDE"
            put16(&mut oversized_npde, 0x64, 0x0100); // rev 0x0100
            put16(&mut oversized_npde, 0x66, 0x01a1); // 0x60 + 0x1a1 = 0x201 > 0x200
            put16(&mut oversized_npde, 0x68, 1);
            oversized_npde[0x6a] = 0x80;
            assert_eq!(declared_extent(&oversized_npde), None);
            assert_eq!(
                walk_expansion_rom(&oversized_npde, true),
                ExpansionRomWalk {
                    img0_len: 0,
                    uefi_skip: 0,
                    declared_extent: None,
                }
            );
            assert_eq!(
                walk_expansion_rom(&oversized_npde, false).img0_len,
                (pcir_blocks as usize) * 512
            );
        }
    }
}
