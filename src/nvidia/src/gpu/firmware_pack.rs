//! Container of packed GPU firmware descriptors produced by
//! tools/extract_gv100_firmware.py from the user's 580.178.04 driver object.
//! The original reads these descriptors from its own read-only data; this
//! driver reads the same stored bytes from a firmware file. Parsing validates
//! layout only. The payloads stay packed and untrusted: only the GPU's own
//! authentication establishes that an image is genuine.
use super::firmware_unpack::Header;

pub const MAGIC: [u8; 8] = *b"NVRSFW01";
pub const VERSION: u32 = 1;
const PREFIX: usize = 48;
const RECORD: usize = 64;
/// Upper bound on records; the GV100 container has 81.
pub const MAX_RECORDS: u32 = 4096;

/// GP104 (`chip HAL 0x1f`, `OBJBSP+0x260` / `_nv018229rm`) NVDEC HS bundle address.
///
/// `OBJBSP+0x268` (`_nv018227rm`) and `OBJBSP+0x270` (`_nv018225rm`) return `NULL`
/// on GP104, and `MemorySystem+0xdc8` is `_nv044494rm` (no-op; `0x1180fc` is not read),
/// so GP104 uses this single bundle unconditionally.
pub const GP104_NVDEC_HS_BUNDLE: u32 = 0x114_6f18;

/// Expected 9-dword layout header (`tag 0x18`, descriptor `0x114_b330`) of [`GP104_NVDEC_HS_BUNDLE`].
///
/// Words `[0..9]` encode `[code, code_bytes, data, data_bytes, _, secure, secure_bytes, _, _]`.
pub const GP104_NVDEC_HS_LAYOUT: [u32; 9] =
    [0x0, 0x100, 0xd00, 0x100, 0x1, 0x100, 0xc00, 0x100, 0x0];

/// Expected patch location (`tag 0x31`, descriptor `0x114_b348`) and patch index (`tag 0x32`,
/// descriptor `0x114_b360`) values in [`GP104_NVDEC_HS_BUNDLE`].
pub const GP104_NVDEC_HS_PATCH_LOCATION: u32 = 0xd00;
pub const GP104_NVDEC_HS_PATCH_INDEX: u32 = 0x0;

/// Expected descriptor metadata for one tagged entry in [`GP104_NVDEC_HS_BUNDLE`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp104NvdecHsEntrySpec {
    pub tag: u32,
    pub descriptor: u32,
    pub decoded_size: u32,
    pub flags: u32,
}

/// Exact 6-descriptor specification of the GP104 NVDEC HS bundle (`0x114_6f18`).
pub const GP104_NVDEC_HS_ENTRIES: [Gp104NvdecHsEntrySpec; 6] = [
    Gp104NvdecHsEntrySpec {
        tag: 0x23,
        descriptor: 0x114_b318,
        decoded_size: 3584,
        flags: 0xb,
    },
    Gp104NvdecHsEntrySpec {
        tag: 0x18,
        descriptor: 0x114_b330,
        decoded_size: 36,
        flags: 0xb,
    },
    Gp104NvdecHsEntrySpec {
        tag: 0x31,
        descriptor: 0x114_b348,
        decoded_size: 4,
        flags: 0xa,
    },
    Gp104NvdecHsEntrySpec {
        tag: 0x32,
        descriptor: 0x114_b360,
        decoded_size: 4,
        flags: 0xa,
    },
    Gp104NvdecHsEntrySpec {
        tag: 0x0d,
        descriptor: 0x114_b378,
        decoded_size: 16,
        flags: 0xa,
    },
    Gp104NvdecHsEntrySpec {
        tag: 0x0e,
        descriptor: 0x114_b390,
        decoded_size: 16,
        flags: 0xa,
    },
];

/// Validation failure when resolving an NVDEC HS bundle from [`Pack`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NvdecHsBundleError {
    MissingTag(u32),
    DescriptorMismatch {
        tag: u32,
        expected: u32,
        actual: u32,
    },
    DecodedSizeMismatch {
        tag: u32,
        expected: u32,
        actual: u32,
    },
    FlagsMismatch {
        tag: u32,
        expected: u32,
        actual: u32,
    },
}

/// Validated 6-descriptor GP104 NVDEC HS bundle (`0x114_6f18`).
#[derive(Clone, Copy)]
pub struct Gp104NvdecHsBundle<'a> {
    pub image: Record<'a>,
    pub layout: Record<'a>,
    pub patch_location: Record<'a>,
    pub patch_index: Record<'a>,
    pub debug_signature: Record<'a>,
    pub production_signature: Record<'a>,
}

impl<'a> Gp104NvdecHsBundle<'a> {
    /// Validate and select the 6-record GP104 NVDEC HS bundle from `pack`.
    pub fn select(pack: &Pack<'a>) -> Result<Self, NvdecHsBundleError> {
        pack.gp104_nvdec_hs_bundle()
    }

    /// Check whether a decoded 9-dword layout header matches GP104's contiguous
    /// `[code | secure | data]` image layout and patch location.
    pub fn is_valid_layout_header(words: [u32; 9]) -> bool {
        let [code, code_bytes, data, data_bytes, count, secure, secure_bytes, app_bytes, tail] =
            words;
        let expected_image_bytes = GP104_NVDEC_HS_ENTRIES[0].decoded_size;
        code == GP104_NVDEC_HS_LAYOUT[0]
            && code_bytes == GP104_NVDEC_HS_LAYOUT[1]
            && data == GP104_NVDEC_HS_PATCH_LOCATION
            && data_bytes == GP104_NVDEC_HS_LAYOUT[3]
            && count == GP104_NVDEC_HS_LAYOUT[4]
            && secure == code + code_bytes
            && secure_bytes == GP104_NVDEC_HS_LAYOUT[6]
            && data == secure + secure_bytes
            && data + data_bytes == expected_image_bytes
            && app_bytes == GP104_NVDEC_HS_LAYOUT[7]
            && tail == GP104_NVDEC_HS_LAYOUT[8]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Truncated,
    Magic,
    Version,
    RecordCount,
    /// A record's payload leaves the file or overlaps the record table.
    Bounds(u32),
    /// Two records carry the same descriptor.
    Duplicate(u32),
    /// A stored-only record whose declared and stored sizes differ.
    Size(u32),
}

#[derive(Clone, Copy)]
pub struct Record<'a> {
    /// Original descriptor address in the analysis database.
    pub descriptor: u32,
    /// Tagged bundle address and entry tag; both zero when selected directly.
    pub bundle: u32,
    pub tag: u32,
    pub header: Header,
    /// Stored bytes exactly as the original object carries them.
    pub stored: &'a [u8],
    /// SHA-256 of `stored` recorded by the extractor. Not verified here.
    pub stored_sha256: &'a [u8; 32],
}

#[derive(Clone, Copy, Debug)]
pub struct Pack<'a> {
    bytes: &'a [u8],
    count: u32,
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    crate::le::idx::u32(bytes, offset)
}

impl<'a> Pack<'a> {
    /// Validate the whole table once so later lookups cannot leave the file.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.len() < PREFIX {
            return Err(Error::Truncated);
        }
        if bytes[..8] != MAGIC {
            return Err(Error::Magic);
        }
        if word(bytes, 8) != VERSION {
            return Err(Error::Version);
        }
        let count = word(bytes, 12);
        if count == 0 || count > MAX_RECORDS {
            return Err(Error::RecordCount);
        }
        let table_end = PREFIX + RECORD * count as usize;
        if bytes.len() < table_end {
            return Err(Error::Truncated);
        }
        let pack = Self { bytes, count };
        for index in 0..count {
            let base = PREFIX + RECORD * index as usize;
            let descriptor = word(bytes, base);
            let decoded = word(bytes, base + 12) as usize;
            let stored = word(bytes, base + 16) as usize;
            let flags = word(bytes, base + 20);
            let offset = word(bytes, base + 24) as usize;
            let end = offset
                .checked_add(stored)
                .ok_or(Error::Bounds(descriptor))?;
            if offset < table_end || end > bytes.len() {
                return Err(Error::Bounds(descriptor));
            }
            if flags & 1 == 0 && decoded != stored {
                return Err(Error::Size(descriptor));
            }
            for earlier in 0..index {
                if word(bytes, PREFIX + RECORD * earlier as usize) == descriptor {
                    return Err(Error::Duplicate(descriptor));
                }
            }
        }
        Ok(pack)
    }

    /// SHA-256 of the kernel object the payloads were copied from.
    pub fn source_sha256(&self) -> &'a [u8] {
        &self.bytes[16..PREFIX]
    }

    pub fn len(&self) -> u32 {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn record(&self, index: u32) -> Option<Record<'a>> {
        if index >= self.count {
            return None;
        }
        let base = PREFIX + RECORD * index as usize;
        let offset = word(self.bytes, base + 24) as usize;
        let stored = word(self.bytes, base + 16) as usize;
        Some(Record {
            descriptor: word(self.bytes, base),
            bundle: word(self.bytes, base + 4),
            tag: word(self.bytes, base + 8),
            header: Header {
                decoded_size: word(self.bytes, base + 12),
                flags: word(self.bytes, base + 20),
            },
            stored: &self.bytes[offset..offset + stored],
            stored_sha256: self.bytes[base + 32..base + 64].try_into().ok()?,
        })
    }

    pub fn records(&self) -> impl Iterator<Item = Record<'a>> + '_ {
        (0..self.count).filter_map(|index| self.record(index))
    }

    /// The descriptor the original selects directly by address.
    pub fn descriptor(&self, descriptor: u32) -> Option<Record<'a>> {
        self.records()
            .find(|record| record.descriptor == descriptor)
    }

    /// The entry with `tag` in the tagged bundle at `bundle`.
    pub fn tagged(&self, bundle: u32, tag: u32) -> Option<Record<'a>> {
        self.records()
            .find(|record| record.bundle == bundle && record.tag == tag)
    }

    /// Resolve and validate all 6 records of the GP104 NVDEC HS bundle (`0x114_6f18`).
    pub fn gp104_nvdec_hs_bundle(&self) -> Result<Gp104NvdecHsBundle<'a>, NvdecHsBundleError> {
        let [image, layout, patch_location, patch_index, debug_signature, production_signature] =
            GP104_NVDEC_HS_ENTRIES;
        Ok(Gp104NvdecHsBundle {
            image: validate_entry(self, image)?,
            layout: validate_entry(self, layout)?,
            patch_location: validate_entry(self, patch_location)?,
            patch_index: validate_entry(self, patch_index)?,
            debug_signature: validate_entry(self, debug_signature)?,
            production_signature: validate_entry(self, production_signature)?,
        })
    }

    /// Return whether `self` carries a complete, matching GP104 NVDEC HS bundle.
    pub fn has_gp104_nvdec_hs_bundle(&self) -> bool {
        self.gp104_nvdec_hs_bundle().is_ok()
    }
}

fn validate_entry<'a>(
    pack: &Pack<'a>,
    spec: Gp104NvdecHsEntrySpec,
) -> Result<Record<'a>, NvdecHsBundleError> {
    let record = pack
        .tagged(GP104_NVDEC_HS_BUNDLE, spec.tag)
        .ok_or(NvdecHsBundleError::MissingTag(spec.tag))?;
    if record.descriptor != spec.descriptor {
        return Err(NvdecHsBundleError::DescriptorMismatch {
            tag: spec.tag,
            expected: spec.descriptor,
            actual: record.descriptor,
        });
    }
    if record.header.decoded_size != spec.decoded_size {
        return Err(NvdecHsBundleError::DecodedSizeMismatch {
            tag: spec.tag,
            expected: spec.decoded_size,
            actual: record.header.decoded_size,
        });
    }
    if record.header.flags != spec.flags {
        return Err(NvdecHsBundleError::FlagsMismatch {
            tag: spec.tag,
            expected: spec.flags,
            actual: record.header.flags,
        });
    }
    Ok(record)
}

/// Firmware selected by the GP104 OBJMSENC HAL for a non-light-secure
/// encoder. The two physical instances share these immutable records.
#[derive(Clone, Copy)]
pub struct Gp104Nvenc<'a> {
    pub image: Record<'a>,
    pub segments: Record<'a>,
}

impl<'a> Gp104Nvenc<'a> {
    /// _nv046393rm dispatches to OBJMSENC+0x218 and +0x230. On GP104 those
    /// getters (_nv046336rm and _nv046326rm) return the direct descriptors;
    /// OBJMSENC+0x248 returns a null auxiliary descriptor.
    pub fn non_light_secure(pack: Pack<'a>, instance: u32) -> Option<Self> {
        if instance > 1 {
            return None;
        }
        let image = pack.descriptor(0x114_aca0)?;
        let segments = pack.descriptor(0x114_add8)?;
        if (image.bundle, image.tag, image.header.decoded_size) != (0, 0, 110_336)
            || (segments.bundle, segments.tag, segments.header.decoded_size) != (0, 0, 236)
        {
            return None;
        }
        Some(Self { image, segments })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    /// Descriptor, bundle, tag, decoded size, flags and stored bytes.
    pub(crate) type Row<'a> = (u32, u32, u32, u32, u32, &'a [u8]);

    pub(crate) fn build(records: &[Row<'_>]) -> Vec<u8> {
        let table_end = PREFIX + RECORD * records.len();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.extend_from_slice(&(records.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&[0x5a; 32]);
        let mut payload = Vec::new();
        for (descriptor, bundle, tag, decoded, flags, stored) in records {
            let offset = (table_end + payload.len()) as u32;
            for value in [
                *descriptor,
                *bundle,
                *tag,
                *decoded,
                stored.len() as u32,
                *flags,
                offset,
                0,
            ] {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            bytes.extend_from_slice(&[0xa5; 32]);
            payload.extend_from_slice(stored);
        }
        bytes.extend_from_slice(&payload);
        bytes
    }

    #[test]
    fn lookups_return_the_stored_bytes_and_header() {
        let bytes = build(&[
            (0x114fd58, 0x11430c8, 0x26, 18176, 0xb, &[1, 2, 3]),
            (0x1149410, 0, 0, 4, 0x2, &[9, 8, 7, 6]),
        ]);
        let pack = Pack::parse(&bytes).unwrap();
        assert_eq!(pack.len(), 2);
        assert_eq!(pack.source_sha256(), &[0x5a; 32]);
        let acr = pack.tagged(0x11430c8, 0x26).unwrap();
        assert_eq!(acr.descriptor, 0x114fd58);
        assert_eq!(acr.stored, &[1, 2, 3]);
        assert_eq!((acr.header.decoded_size, acr.header.flags), (18176, 0xb));
        assert_eq!(pack.descriptor(0x1149410).unwrap().stored, &[9, 8, 7, 6]);
        assert!(pack.descriptor(0x1234).is_none());
        assert!(pack.tagged(0x11430c8, 0x24).is_none());
        assert!(pack.record(2).is_none());
    }

    #[test]
    fn gp104_nvenc_non_light_secure_validates_instance_and_descriptors() {
        let good = build(&[
            (0x114_aca0, 0, 0, 110_336, 0xb, &[1, 2, 3]),
            (0x114_add8, 0, 0, 236, 0xb, &[4, 5, 6]),
        ]);
        let pack = Pack::parse(&good).unwrap();
        for inst in [0, 1] {
            let fw = Gp104Nvenc::non_light_secure(pack, inst).unwrap();
            assert_eq!(
                (fw.image.descriptor, fw.segments.descriptor),
                (0x114_aca0, 0x114_add8)
            );
        }
        assert!(Gp104Nvenc::non_light_secure(pack, 2).is_none());
        // Missing either descriptor or wrong size/bundle/tag on either descriptor -> None.
        let cases: &[&[Row<'_>]] = &[
            &[(0x114_aca0, 0, 0, 110_336, 0xb, &[1])],
            &[(0x114_add8, 0, 0, 236, 0xb, &[4])],
            &[
                (0x114_aca0, 0, 0, 110_332, 0xb, &[1]),
                (0x114_add8, 0, 0, 236, 0xb, &[4]),
            ],
            &[
                (0x114_aca0, 1, 0, 110_336, 0xb, &[1]),
                (0x114_add8, 0, 0, 236, 0xb, &[4]),
            ],
            &[
                (0x114_aca0, 0, 1, 110_336, 0xb, &[1]),
                (0x114_add8, 0, 0, 236, 0xb, &[4]),
            ],
            &[
                (0x114_aca0, 0, 0, 110_336, 0xb, &[1]),
                (0x114_add8, 0, 0, 232, 0xb, &[4]),
            ],
            &[
                (0x114_aca0, 0, 0, 110_336, 0xb, &[1]),
                (0x114_add8, 1, 0, 236, 0xb, &[4]),
            ],
            &[
                (0x114_aca0, 0, 0, 110_336, 0xb, &[1]),
                (0x114_add8, 0, 1, 236, 0xb, &[4]),
            ],
        ];
        for rows in cases {
            assert!(Gp104Nvenc::non_light_secure(Pack::parse(&build(rows)).unwrap(), 0).is_none());
        }
    }

    #[test]
    fn malformed_containers_are_rejected() {
        let good = build(&[(1, 0, 0, 3, 0xb, &[1, 2, 3])]);
        assert_eq!(Pack::parse(&good[..40]).unwrap_err(), Error::Truncated);
        assert_eq!(Pack::parse(&good[..80]).unwrap_err(), Error::Truncated);
        let mut bytes = good.clone();
        bytes[0] ^= 1;
        assert_eq!(Pack::parse(&bytes).unwrap_err(), Error::Magic);
        let mut bytes = good.clone();
        bytes[8] = 2;
        assert_eq!(Pack::parse(&bytes).unwrap_err(), Error::Version);
        for count in [0u32, MAX_RECORDS + 1] {
            let mut bytes = good.clone();
            bytes[12..16].copy_from_slice(&count.to_le_bytes());
            assert_eq!(Pack::parse(&bytes).unwrap_err(), Error::RecordCount);
        }
        // Payload past the end, inside the table, and an overflowing range.
        for (offset, stored) in [(good.len() as u32 - 2, 3u32), (48, 3), (u32::MAX, 3)] {
            let mut bytes = good.clone();
            bytes[PREFIX + 16..PREFIX + 20].copy_from_slice(&stored.to_le_bytes());
            bytes[PREFIX + 24..PREFIX + 28].copy_from_slice(&offset.to_le_bytes());
            assert_eq!(Pack::parse(&bytes).unwrap_err(), Error::Bounds(1));
        }
        let duplicate = build(&[(7, 0, 0, 1, 0xb, &[1]), (7, 0, 0, 1, 0xb, &[2])]);
        assert_eq!(Pack::parse(&duplicate).unwrap_err(), Error::Duplicate(7));
        let unequal = build(&[(7, 0, 0, 5, 0x2, &[1])]);
        assert_eq!(Pack::parse(&unequal).unwrap_err(), Error::Size(7));
    }

    #[test]
    #[ignore = "requires the extracted GV100 firmware container"]
    fn extracted_container_decodes_with_the_production_unpacker() {
        use crate::gpu::firmware_unpack::{self, Limits, Role, Workspace};
        use std::boxed::Box;
        let path = std::env::var_os("NV_RS_GV100_FIRMWARE").expect("extract the container first");
        let bytes = std::fs::read(path).unwrap();
        let pack = Pack::parse(&bytes).unwrap();
        assert_eq!(pack.len(), 81);
        let mut workspace = Box::new(Workspace::new());
        let mut packed = 0;
        for record in pack.records() {
            if record.header.flags & 1 == 0 {
                assert_eq!(record.stored.len(), record.header.decoded_size as usize);
                continue;
            }
            let bytes = record.header.allocation_size(Role::Primary).unwrap();
            let mut output = std::vec![0u8; bytes];
            let limits = Limits {
                max_output: bytes,
                max_blocks: 4096,
                max_symbols: 1 << 24,
            };
            let decoded = firmware_unpack::unpack(
                record.header,
                record.stored,
                &mut output,
                &mut workspace,
                limits,
            )
            .unwrap_or_else(|failure| panic!("{:#x}: {failure:?}", record.descriptor));
            assert!(decoded.bytes() <= bytes);
            assert!(decoded.input_consumed() <= record.stored.len());
            packed += 1;
        }
        assert!(packed > 20);
        // The selected production ACR image and its metadata are present.
        assert!(pack.tagged(0x11430c8, 0x26).is_some());
        assert!(pack.tagged(0x11430c8, 0x1a).is_some());
        // The 59 records of the first container keep their positions.
        assert_eq!(pack.record(0).unwrap().descriptor, 0x114fd40);
        assert_eq!(pack.record(58).unwrap().descriptor, 0x11545e8);
        // Images the original loads on a GV100 that were appended later:
        // the NVDEC HS bundles, the PMU and SEC2 LS bundles, the NVDEC LS image.
        for (bundle, tag, descriptor, size) in [
            (0x1146eb0, 0x23, 0x114b3a8, 3840),
            (0x1146eb0, 0x18, 0x114b3c0, 36),
            (0x1146eb0, 0x31, 0x114b3d8, 4),
            (0x1146eb0, 0x32, 0x114b3f0, 4),
            (0x1146eb0, 0x0d, 0x114b408, 16),
            (0x1146eb0, 0x0e, 0x114b420, 16),
            (0x1143718, 0x12, 0x114f6e0, 900),
            (0x1143718, 0x23, 0x114f6f8, 288512),
            (0x1140490, 0x23, 0x1153b38, 204544),
            (0x1140490, 0x12, 0x1153b50, 656),
            (0x1140490, 0x27, 0x1153b68, 192),
            // The NVDEC HS bundle of chips whose 0x1180fc field is at most 6.
            (0x1146be8, 0x23, 0x114b798, 3584),
            (0x1146be8, 0x18, 0x114b7b0, 36),
            (0x1146be8, 0x31, 0x114b7c8, 4),
            (0x1146be8, 0x32, 0x114b7e0, 4),
            (0x1146be8, 0x0d, 0x114b7f8, 16),
            (0x1146be8, 0x0e, 0x114b810, 16),
        ] {
            let record = pack.tagged(bundle, tag).unwrap();
            assert_eq!(record.descriptor, descriptor);
            assert_eq!(record.header.decoded_size, size);
        }
        let nvdec_ls = pack.descriptor(0x1147220).unwrap();
        assert_eq!((nvdec_ls.bundle, nvdec_ls.tag), (0, 0));
        assert_eq!(nvdec_ls.header.decoded_size, 230144);
        // Appended for the WPR image builder: the NVDEC LS descriptor and
        // signature and the PMU LS signature, after the 77 earlier records.
        assert_eq!(pack.record(76).unwrap().descriptor, 0x1147220);
        for (index, descriptor, size) in [
            (77, 0x11471f0, 364),
            (78, 0x1147610, 192),
            (79, 0x114b138, 192),
        ] {
            let record = pack.record(index).unwrap();
            assert_eq!(record.descriptor, descriptor);
            assert_eq!((record.bundle, record.tag), (0, 0));
            assert_eq!(record.header.decoded_size, size);
        }
    }

    fn gp104_nvdec_hs_test_rows() -> [Row<'static>; 6] {
        [
            (
                0x114_b318,
                GP104_NVDEC_HS_BUNDLE,
                0x23,
                3584,
                0xb,
                &[0x11; 16],
            ),
            (0x114_b330, GP104_NVDEC_HS_BUNDLE, 0x18, 36, 0xb, &[0x22; 8]),
            (
                0x114_b348,
                GP104_NVDEC_HS_BUNDLE,
                0x31,
                4,
                0xa,
                &[0x00, 0x0d, 0x00, 0x00],
            ),
            (0x114_b360, GP104_NVDEC_HS_BUNDLE, 0x32, 4, 0xa, &[0x00; 4]),
            (
                0x114_b378,
                GP104_NVDEC_HS_BUNDLE,
                0x0d,
                16,
                0xa,
                &[0xdd; 16],
            ),
            (
                0x114_b390,
                GP104_NVDEC_HS_BUNDLE,
                0x0e,
                16,
                0xa,
                &[0xee; 16],
            ),
        ]
    }

    #[test]
    fn gp104_nvdec_hs_bundle_resolves_all_six_descriptors() {
        let rows = gp104_nvdec_hs_test_rows();
        let bytes = build(&rows);
        let pack = Pack::parse(&bytes).unwrap();
        assert!(pack.has_gp104_nvdec_hs_bundle());

        let bundle = pack.gp104_nvdec_hs_bundle().unwrap();
        let via_select = Gp104NvdecHsBundle::select(&pack).unwrap();
        let selected = [
            (bundle.image, via_select.image),
            (bundle.layout, via_select.layout),
            (bundle.patch_location, via_select.patch_location),
            (bundle.patch_index, via_select.patch_index),
            (bundle.debug_signature, via_select.debug_signature),
            (bundle.production_signature, via_select.production_signature),
        ];
        for ((rec, sel), spec) in selected.into_iter().zip(GP104_NVDEC_HS_ENTRIES) {
            assert_eq!(rec.bundle, GP104_NVDEC_HS_BUNDLE);
            assert_eq!(rec.tag, spec.tag);
            assert_eq!(rec.descriptor, spec.descriptor);
            assert_eq!(rec.header.decoded_size, spec.decoded_size);
            assert_eq!(rec.header.flags, spec.flags);
            assert_eq!(sel.descriptor, rec.descriptor);
        }
        assert_eq!(
            crate::le::idx::u32(bundle.patch_location.stored, 0),
            GP104_NVDEC_HS_PATCH_LOCATION
        );
        assert_eq!(
            crate::le::idx::u32(bundle.patch_index.stored, 0),
            GP104_NVDEC_HS_PATCH_INDEX
        );
        assert!(Gp104NvdecHsBundle::is_valid_layout_header(
            GP104_NVDEC_HS_LAYOUT
        ));
        for idx in 0..GP104_NVDEC_HS_LAYOUT.len() {
            let mut bad = GP104_NVDEC_HS_LAYOUT;
            bad[idx] ^= 0x10;
            assert!(!Gp104NvdecHsBundle::is_valid_layout_header(bad));
        }
    }

    #[test]
    fn gp104_nvdec_hs_bundle_rejects_missing_or_mismatched_records() {
        let base = gp104_nvdec_hs_test_rows();
        for missing_idx in 0..base.len() {
            let mut rows = Vec::new();
            for (idx, row) in base.iter().enumerate() {
                if idx != missing_idx {
                    rows.push(*row);
                }
            }
            let bytes = build(&rows);
            let pack = Pack::parse(&bytes).unwrap();
            assert!(!pack.has_gp104_nvdec_hs_bundle());
            assert_eq!(
                pack.gp104_nvdec_hs_bundle().err(),
                Some(NvdecHsBundleError::MissingTag(base[missing_idx].2))
            );
        }

        for (idx, spec) in GP104_NVDEC_HS_ENTRIES.into_iter().enumerate() {
            let mut rows = base;
            rows[idx].0 ^= 0x4;
            let bytes = build(&rows);
            let pack = Pack::parse(&bytes).unwrap();
            assert!(!pack.has_gp104_nvdec_hs_bundle());
            assert_eq!(
                pack.gp104_nvdec_hs_bundle().err(),
                Some(NvdecHsBundleError::DescriptorMismatch {
                    tag: spec.tag,
                    expected: spec.descriptor,
                    actual: rows[idx].0,
                })
            );

            let mut rows = base;
            let bad_size = spec.decoded_size + 4;
            let bad_stored = [0x77; 20];
            rows[idx].3 = bad_size;
            if spec.flags & 1 == 0 {
                rows[idx].5 = &bad_stored[..bad_size as usize];
            }
            let bytes = build(&rows);
            let pack = Pack::parse(&bytes).unwrap();
            assert_eq!(
                pack.gp104_nvdec_hs_bundle().err(),
                Some(NvdecHsBundleError::DecodedSizeMismatch {
                    tag: spec.tag,
                    expected: spec.decoded_size,
                    actual: bad_size,
                })
            );

            let mut rows = base;
            let bad_flags = spec.flags | 0x4;
            rows[idx].4 = bad_flags;
            let bytes = build(&rows);
            let pack = Pack::parse(&bytes).unwrap();
            assert_eq!(
                pack.gp104_nvdec_hs_bundle().err(),
                Some(NvdecHsBundleError::FlagsMismatch {
                    tag: spec.tag,
                    expected: spec.flags,
                    actual: bad_flags,
                })
            );
        }
    }

    #[test]
    fn gp104_nvdec_hs_bundle_ignores_other_bundles_in_pack() {
        let gv100_only = build(&[
            (0x114_b3a8, 0x114_6eb0, 0x23, 3840, 0xb, &[1; 8]),
            (0x114_b3c0, 0x114_6eb0, 0x18, 36, 0xb, &[2; 8]),
            (0x114_b3d8, 0x114_6eb0, 0x31, 4, 0xa, &[0, 0xe, 0, 0]),
            (0x114_b3f0, 0x114_6eb0, 0x32, 4, 0xa, &[0; 4]),
            (0x114_b408, 0x114_6eb0, 0x0d, 16, 0xa, &[3; 16]),
            (0x114_b420, 0x114_6eb0, 0x0e, 16, 0xa, &[4; 16]),
            (0x114_b798, 0x114_6be8, 0x23, 3584, 0xb, &[5; 8]),
            (0x114_b7b0, 0x114_6be8, 0x18, 36, 0xb, &[6; 8]),
            (0x114_b7c8, 0x114_6be8, 0x31, 4, 0xa, &[0, 0xd, 0, 0]),
            (0x114_b7e0, 0x114_6be8, 0x32, 4, 0xa, &[0; 4]),
            (0x114_b7f8, 0x114_6be8, 0x0d, 16, 0xa, &[7; 16]),
            (0x114_b810, 0x114_6be8, 0x0e, 16, 0xa, &[8; 16]),
        ]);
        let pack = Pack::parse(&gv100_only).unwrap();
        assert!(!pack.has_gp104_nvdec_hs_bundle());
        assert_eq!(
            pack.gp104_nvdec_hs_bundle().err(),
            Some(NvdecHsBundleError::MissingTag(0x23))
        );

        let mut mixed_rows = Vec::from([
            (0x114_b3a8, 0x114_6eb0, 0x23, 3840, 0xb, &[1u8; 8][..]),
            (0x114_b798, 0x114_6be8, 0x23, 3584, 0xb, &[5u8; 8][..]),
            (0x114_7220, 0, 0, 4, 0xa, &[9u8; 4][..]),
        ]);
        mixed_rows.extend_from_slice(&gp104_nvdec_hs_test_rows());
        let mixed = build(&mixed_rows);
        let pack = Pack::parse(&mixed).unwrap();
        let bundle = pack.gp104_nvdec_hs_bundle().unwrap();
        assert_eq!(bundle.image.descriptor, 0x114_b318);
        assert_eq!(bundle.layout.descriptor, 0x114_b330);
        assert_eq!(bundle.patch_location.descriptor, 0x114_b348);
        assert_eq!(bundle.patch_index.descriptor, 0x114_b360);
        assert_eq!(bundle.debug_signature.descriptor, 0x114_b378);
        assert_eq!(bundle.production_signature.descriptor, 0x114_b390);
    }
}
