//! Bounded translation of original016965 signature-word placement. This copies
//! a selected signature; it does not validate that signature or authenticate
//! firmware. Real PMU debug-fuse and ACR signature-version services are required.
#[derive(Clone, Copy)]
pub struct Policy {
    pub debug_fuse: bool,
    pub signature_version: u32,
    pub maximum_version: u32,
    pub signature_count: u8,
    pub signature_bytes: u32,
    pub patch_location: u32,
    pub patch_index: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    ZeroCount,
    SourceBounds,
    DestinationBounds,
    Overflow,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Applied {
    pub words: usize,
    pub version_above_maximum: bool,
}
/// Selected original006035(chip35)+3d8=052308 reads one PMU register.
/// The caller must own the selected PMU and register aperture lifecycle; this
/// read by itself does not authorize Falcon reset or authentication.
pub fn read_debug_fuse<B: super::registers::RegisterIo>(
    io: &mut B,
) -> Result<bool, nv_rs_abi::NvStatus> {
    io.read32(0x10ac08).map(|value| value >> 20 & 1 != 0)
}
/// Preflight all source/destination bounds before any write. Original silently
/// truncates patch_location to a word and signature_bytes to whole signature
/// words; those operations are preserved. Unsafe wrapped indices are rejected.
pub fn apply(
    image: &mut [u8],
    production: &[u8],
    debug: &[u8],
    policy: Policy,
) -> Result<Applied, Error> {
    let count = u32::from(policy.signature_count);
    if count == 0 {
        return Err(Error::ZeroCount);
    }
    let words = policy.signature_bytes / (count * 4);
    let above = count > 1
        && policy.signature_version > policy.maximum_version
        && policy.signature_version != 0;
    let selection = if count <= 1 {
        0
    } else if policy.signature_version == 0 {
        count - 1
    } else if above {
        0
    } else {
        (policy.maximum_version & 255).wrapping_sub(policy.signature_version) & 255
    };
    let source_words = policy
        .patch_index
        .checked_add(selection)
        .and_then(|i| i.checked_mul(words))
        .ok_or(Error::Overflow)?;
    let source_start = (source_words as usize)
        .checked_mul(4)
        .ok_or(Error::Overflow)?;
    let source_len = (words as usize).checked_mul(4).ok_or(Error::Overflow)?;
    let source_end = source_start
        .checked_add(source_len)
        .ok_or(Error::Overflow)?;
    let destination_start = (policy.patch_location >> 2) as usize * 4;
    let destination_end = destination_start
        .checked_add(source_len)
        .ok_or(Error::Overflow)?;
    let source = if policy.debug_fuse { debug } else { production };
    let bytes = source
        .get(source_start..source_end)
        .ok_or(Error::SourceBounds)?;
    let destination = image
        .get_mut(destination_start..destination_end)
        .ok_or(Error::DestinationBounds)?;
    crate::le::idx::copy(destination, bytes);
    Ok(Applied {
        words: words as usize,
        version_above_maximum: above,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::registers::RegisterIo;
    use nv_rs_abi::NvStatus;

    struct StubIo {
        expected_offset: u32,
        result: Result<u32, NvStatus>,
        reads: usize,
    }

    impl RegisterIo for StubIo {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            assert_eq!(offset, self.expected_offset);
            self.reads += 1;
            self.result
        }

        fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
            unreachable!("read_debug_fuse must not write registers")
        }
    }

    #[test]
    fn read_debug_fuse_extracts_bit_20_and_propagates_io_error() {
        let mut io = StubIo {
            expected_offset: 0x10ac08,
            result: Ok(0xffe0_0000 | 0x000f_ffff), // bit 20 is clear
            reads: 0,
        };
        assert_eq!(read_debug_fuse(&mut io), Ok(false));
        assert_eq!(io.reads, 1);

        io.result = Ok(1 << 20);
        assert_eq!(read_debug_fuse(&mut io), Ok(true));
        assert_eq!(io.reads, 2);

        io.result = Err(NvStatus(0x40));
        assert_eq!(read_debug_fuse(&mut io), Err(NvStatus(0x40)));
        assert_eq!(io.reads, 3);
    }

    #[test]
    fn apply_selects_production_or_debug_slot_and_truncates_alignment_and_words() {
        // 3 signatures * 8 bytes each (2 words per signature), plus 1 extra signature for patch_index.
        let prod: [u8; 32] = [
            0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, // slot 0
            0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, // slot 1
            0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, // slot 2
            0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, // slot 3
        ];
        let dbg: [u8; 32] = [
            0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, // slot 0
            0xb0, 0xb1, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, // slot 1
            0xc0, 0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, // slot 2
            0xd0, 0xd1, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, // slot 3
        ];

        // signature_count == 1 always selects slot 0 even if version > maximum_version.
        let mut image = [0xeeu8; 16];
        let applied = apply(
            &mut image,
            &prod,
            &dbg,
            Policy {
                debug_fuse: false,
                signature_version: 5,
                maximum_version: 2,
                signature_count: 1,
                signature_bytes: 11, // truncates to 11 / 4 = 2 words (8 bytes)
                patch_location: 7,   // truncates to (7 >> 2) * 4 = 4
                patch_index: 1,      // slot 1 + selection 0 = slot 1
            },
        )
        .unwrap();
        assert_eq!(
            applied,
            Applied {
                words: 2,
                version_above_maximum: false,
            }
        );
        assert_eq!(&image[0..4], &[0xee; 4]);
        assert_eq!(&image[4..12], &prod[8..16]);
        assert_eq!(&image[12..16], &[0xee; 4]);

        // count > 1, signature_version == 0 selects count - 1 (slot 2) from debug table.
        let mut image = [0u8; 12];
        let applied = apply(
            &mut image,
            &prod,
            &dbg,
            Policy {
                debug_fuse: true,
                signature_version: 0,
                maximum_version: 5,
                signature_count: 3,
                signature_bytes: 24, // 2 words per signature
                patch_location: 0,
                patch_index: 0,
            },
        )
        .unwrap();
        assert_eq!(
            applied,
            Applied {
                words: 2,
                version_above_maximum: false,
            }
        );
        assert_eq!(&image[0..8], &dbg[16..24]);

        // count > 1, signature_version > maximum_version selects slot 0 and reports above=true.
        let mut image = [0u8; 8];
        let applied = apply(
            &mut image,
            &prod,
            &dbg,
            Policy {
                debug_fuse: false,
                signature_version: 6,
                maximum_version: 4,
                signature_count: 3,
                signature_bytes: 24,
                patch_location: 0,
                patch_index: 0,
            },
        )
        .unwrap();
        assert_eq!(
            applied,
            Applied {
                words: 2,
                version_above_maximum: true,
            }
        );
        assert_eq!(&image[..], &prod[0..8]);

        // count > 1, 0 < signature_version <= maximum_version selects (max & 255) - ver.
        // max=4, ver=3 -> selection=1, patch_index=1 -> source slot 2.
        let mut image = [0u8; 8];
        let applied = apply(
            &mut image,
            &prod,
            &dbg,
            Policy {
                debug_fuse: true,
                signature_version: 3,
                maximum_version: 4,
                signature_count: 3,
                signature_bytes: 24,
                patch_location: 0,
                patch_index: 1,
            },
        )
        .unwrap();
        assert_eq!(
            applied,
            Applied {
                words: 2,
                version_above_maximum: false,
            }
        );
        assert_eq!(&image[..], &dbg[16..24]);
    }

    #[test]
    fn apply_rejects_zero_count_overflow_and_bounds_without_mutating_image() {
        let prod = [0x11u8; 16];
        let dbg = [0x22u8; 16];
        let mut image = [0xaau8; 8];

        assert_eq!(
            apply(
                &mut image,
                &prod,
                &dbg,
                Policy {
                    debug_fuse: false,
                    signature_version: 0,
                    maximum_version: 0,
                    signature_count: 0,
                    signature_bytes: 8,
                    patch_location: 0,
                    patch_index: 0,
                },
            ),
            Err(Error::ZeroCount)
        );
        assert_eq!(image, [0xaa; 8]);

        assert_eq!(
            apply(
                &mut image,
                &prod,
                &dbg,
                Policy {
                    debug_fuse: false,
                    signature_version: 0,
                    maximum_version: 0,
                    signature_count: 2,
                    signature_bytes: 8,
                    patch_location: 0,
                    patch_index: u32::MAX,
                },
            ),
            Err(Error::Overflow)
        );
        assert_eq!(image, [0xaa; 8]);

        // Source out of bounds (needs slot 2 = bytes 16..24 from 16-byte buffer).
        assert_eq!(
            apply(
                &mut image,
                &prod,
                &dbg,
                Policy {
                    debug_fuse: false,
                    signature_version: 0,
                    maximum_version: 0,
                    signature_count: 1,
                    signature_bytes: 8,
                    patch_location: 0,
                    patch_index: 2,
                },
            ),
            Err(Error::SourceBounds)
        );
        assert_eq!(image, [0xaa; 8]);

        // Destination out of bounds (needs bytes 4..12 in 8-byte image).
        assert_eq!(
            apply(
                &mut image,
                &prod,
                &dbg,
                Policy {
                    debug_fuse: false,
                    signature_version: 0,
                    maximum_version: 0,
                    signature_count: 1,
                    signature_bytes: 8,
                    patch_location: 4,
                    patch_index: 0,
                },
            ),
            Err(Error::DestinationBounds)
        );
        assert_eq!(image, [0xaa; 8]);
    }
}
