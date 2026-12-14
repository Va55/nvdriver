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
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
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
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    /// Descriptor, bundle, tag, decoded size, flags and stored bytes.
    type Row<'a> = (u32, u32, u32, u32, u32, &'a [u8]);

    fn build(records: &[Row<'_>]) -> Vec<u8> {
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

    /// W68a: dump the decoded PMU firmware records for offline disassembly.
    /// Ignored by default; runs only when NVRS_DUMP_PACK is set.
    #[test]
    #[ignore]
    fn dump_pack_records_for_analysis() {
        use crate::gpu::firmware_unpack::{self, Limits, Role, Workspace};
        let path = match std::env::var("NVRS_DUMP_PACK") {
            Ok(p) if !p.is_empty() => p,
            _ => return,
        };
        let dir = std::env::var("NVRS_DUMP_DIR").unwrap_or_else(|_| std::string::String::from("/tmp/fw"));
        let _ = std::fs::create_dir_all(&dir);
        let bytes = std::fs::read(&path).unwrap();
        let pack = Pack::parse(&bytes).unwrap();
        let mut workspace = std::boxed::Box::new(Workspace::new());
        for record in pack.records() {
            let out = if record.header.flags & 1 == 0 {
                record.stored.to_vec()
            } else {
                let size = record.header.allocation_size(Role::Primary).unwrap();
                let mut output = std::vec![0u8; size];
                let limits = Limits { max_output: size, max_blocks: 4096, max_symbols: 1 << 24 };
                let decoded = firmware_unpack::unpack(
                    record.header, record.stored, &mut output, &mut workspace, limits,
                )
                .unwrap();
                output.truncate(decoded.bytes());
                output
            };
            let name = std::format!("{}/{:#010x}.bin", dir, record.descriptor);
            std::fs::write(&name, &out).unwrap();
            std::println!("wrote {} bytes -> {}", out.len(), name);
        }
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
}
