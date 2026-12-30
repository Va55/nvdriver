//! Stock InfoROM locate for the natively run chips (ChipHal 0x18-0x23, GM107 to GV100).
//!
//! On these chips the OBJINFOROM HAL at `+0x3a8` is `_nv037079rm` (`return 0x56`), so
//! `_nv037083rm` always takes its VBIOS path: it walks the image list built by
//! `_nv060125rm` (`rom_descriptors`) and takes the first code-type `0x70` image whose
//! record at `relative_offset + extension_offset` reads `"ISBN"` with `'R' 'I'` at
//! bytes 10 and 11. A `0x70` image with another record (`BV`) is skipped. With
//! `S = record + u32(record + 4)`, the InfoROM file system is at image offset `S + 0x10`
//! and is `u32(S + 10) - 0x10` bytes long. All arithmetic is 32-bit and wraps.
//!
//! The located offset is image relative, the PROM-window offset in the default
//! window. Stock checks it only after the Pmgr translation `_nv051772rm` (Pmgr
//! `+0x220`) has added the IFR offset field of BAR0 `0xe208` (bits 2..23; bit 0 is
//! not tested): the result must be 4 KiB aligned, else 0x40. The translated value is
//! not stored; the flash reader translates again for every access. In an nvflash
//! file the same offset is the `NVGI` image base plus the located offset.
//!
//! This module is pure: it reads through the caller's accessor and never touches a
//! register. The gates around the walk are [`Gates`]; their inputs and the mount belong
//! to the caller.
//!
//! Gate sources on GM107..GV100 (580.178.04):
//! - `gpu+0x898` is `_nv030906rm` for ChipHal 0x18-0x23 and every RM variant (OBJGPU
//!   binder `_nv005984rm`): `gpu[0x4de2] == 0`. Only `_nv031028rm` sets `0x4de2`: for a
//!   virtualization mode of 1-3, which these chips never report (`gpu+0x478` is
//!   `_nv030703rm`, `-1`, and the OS fallback `_nv049679rm` returns 0), or when
//!   `NV_PMC_BOOT_1[17:16] == 1` and a further VF register says so. See
//!   [`boot1_admits_vbios_path`].
//! - The Pmu call of `_nv037083rm` (`gpu+0x2120`, call `+0x2f8`) is a PMU HAL call on the
//!   InfoROM HAL success path only (`+0x3a8` returning 0; a nonzero result branches to the
//!   VBIOS walk at `0x068e664e`). These chips never take it (`_nv037079rm` returns 0x56),
//!   and it is not a lost check.
//! - Stock has no lost or reset gate before the walk. `_nv051772rm` (after a record has
//!   matched) and the Spi read `_nv057303rm` check only the reset-in-progress flags
//!   `gpu+0x917`, word `+0x918` and `+0x926` (status 0x10, reported as 0x40), not the lost
//!   flag `+0x91d`. A lost GPU is handled per register access: `_nv031156rm` returns all
//!   ones without access once lost is latched, and after an all-ones read `_nv031155rm`
//!   reads `NV_PMC_BOOT_0` and `_nv049706rm` latches lost when it differs from the value
//!   cached at attach. See [`gpu_lost`].
//! - GP102..GP108 and GM10x..GV100 child tables contain Pmgr (`0x894574`, `gpu+0x22e8`)
//!   and Spi (`0x824313`, `gpu+0x20f0`); for example `_nv030449rm` returns the GP102/GP104
//!   table at `0x05d804a0` with 0x48 records. `_nv057316rm` (SPI child init) returns zero
//!   on P40 and GP107. `_nv037150rm` sets `inforom+0x670`; `_nv051519rm` constructs the SPI
//!   device with a fixed descriptor, and `_nv059935rm` requires only non-null Pmgr and Spi.
//!   Pmgr and Spi child presence comes from those tables. `_nv059940rm` (`0x063caf50`)
//!   passes OBJVBIOS `+0x514` as the DCB table offset. `_nv000059rm` (`0x063bdeb0`)
//!   compares the byte stored at OBJVBIOS `+0x510` (fallback OBJDCB `+0x17c`) against
//!   `0x3f`, and calls `_nv000057rm` (`0x063bd330`) only for values >= `0x40`. Static
//!   disassembly [D]: `_nv000063rm` reads the byte at image+DCB offset, and
//!   `_nv000055rm` (`0x063bdd70`) stores it as the DCB header version. There is no
//!   dynamic confirmation of the parsed value. That version gate is
//!   [`super::rom_dcb::inforom_version`]; a mount must apply it before the walk. The
//!   Pascal corpus check found 347/354 images at DCB version 0x41 and 7/354 at 0x40
//!   [I/corpus]; this is corpus context, not stock execution evidence. The
//!   later InfoROM SPI setup path's flag/device are runtime state built during adapter
//!   bring-up; allocation and object-construction failures remain unmodelled.
//!   The reset-in-progress flags have no nvdriver equivalent (nvdriver performs no such
//!   reset); a lost GPU is refused by [`admits_mount`].
use super::rom_descriptors::{Descriptor, Descriptors};
use super::rom_validate::{byte, dword, SafetyError};
use nv_rs_abi::NvStatus;

/// PCI expansion-image code type of the image that carries the record (`'p'`).
const RECORD_IMAGE: u8 = 0x70;
/// The bytes `_nv037083rm` compares, in its order: `"ISBN"` at 0..3, `'R' 'I'` at 10, 11.
const RECORD_BYTES: [(u32, u8); 6] = [
    (0, b'I'),
    (1, b'S'),
    (2, b'B'),
    (3, b'N'),
    (10, b'R'),
    (11, b'I'),
];
/// BAR0 register whose bits 2..23 hold the byte offset of the image in the flash.
pub const IFR_OFFSET_REGISTER: u32 = 0xe208;
/// The field `_nv051772rm` adds (`v & 0xfffffc`).
pub const IFR_OFFSET_MASK: u32 = 0x00ff_fffc;
/// `_nv037083rm` returns this when the translated offset is not 4 KiB aligned.
pub const MISALIGNED: NvStatus = NvStatus(0x40);
/// `NV_PMC_BOOT_0`, compared by `_nv049706rm` with the value cached at attach.
pub const PMC_BOOT_0: u32 = 0x0;

/// `NV_PMC_BOOT_1`, read by `_nv031028rm` (`_nv053907rm` on BAR0 `0x4`).
pub const PMC_BOOT_1: u32 = 0x4;

/// Whether nvdriver mounts the `RI`-located InfoROM on this architecture (as in `GpuFacts::arch`, for
/// example `0x110`). Stock has the same locator on GM107 to GV100; GV100 keeps its own scan here.
pub const fn mounts_ri_inforom(architecture: u32) -> bool {
    matches!(architecture, 0x110 | 0x120 | 0x130)
}

/// Stock's lost-GPU signal (`_nv049706rm`, osHandleGpuLost): `NV_PMC_BOOT_0` read now
/// differs from the value cached at attach (here: read at PCI probe). An all-ones read
/// always differs. A cached 0 is not a valid identity, so it is treated as unknown, not lost.
pub const fn gpu_lost(boot0_now: u32, boot0_attach: u32) -> bool {
    boot0_attach != 0 && boot0_now != boot0_attach
}

/// The caller state `_nv037083rm` tests on its VBIOS path, in its order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gates {
    /// `gpu+0x22e8` (Pmgr) is not NULL.
    pub pmgr: bool,
    /// `gpu+0x898(gpu)` is true.
    pub vbios_path: bool,
    /// `inforom+0x670` is set.
    pub spi_flag: bool,
    /// Spi `+0x200(spi+0x1c8, 0)` returns a device.
    pub spi_device: bool,
}

impl Gates {
    /// Checked before the walk. When false stock returns `NOT_SUPPORTED` (0x56) without reading
    /// BAR0 or writing an output.
    pub const fn admit_walk(&self) -> bool {
        self.pmgr && self.vbios_path
    }

    /// Checked after a record is found and its offset and size are written. When false
    /// stock returns `NOT_SUPPORTED` (0x56) and does not write the device or reach `0xe208`.
    pub const fn admit_device(&self) -> bool {
        self.spi_flag && self.spi_device
    }
}

/// Whether `NV_PMC_BOOT_1` alone shows that `gpu+0x898` holds on GM107..GV100.
/// `_nv031028rm` can set `gpu[0x4de2]` (which makes the gate false) only when bits
/// 17:16 are 1; it then reads a VF register (`0x8f020`, or `0xf020`) that this module
/// does not model, so the answer is false there: the gate may be closed
/// (stock divergence SD-97).
pub const fn boot1_admits_vbios_path(boot1: u32) -> bool {
    (boot1 >> 16) & 3 != 1
}

/// Mount admission before the walk.
///
/// - Lost GPU: stock's signal, [`gpu_lost`] on `NV_PMC_BOOT_0`. Stock then reads all ones
///   for the whole walk and returns 0x56; refusing first gives the same result without
///   the reads.
/// - A PRI-fault or all-ones `NV_PMC_BOOT_1` also refuses. Stock only logs a `0xbad`
///   read, but this module derives the `gpu+0x898` gate from `NV_PMC_BOOT_1`
///   ([`boot1_admits_vbios_path`]) and has no valid input then. This is stricter than stock
///   (stock divergence SD-97).
/// - The DCB-version branch into stock SPI setup is a separate check
///   ([`crate::gpu::rom_dcb::inforom_version`]). Later SPI flag/device construction
///   failures are not modelled (stock divergence SD-97); stock locates once in
///   OBJINFOROM PreInitLocked (`_nv037356rm`) and caches the result until StateDestroy.
pub const fn admits_mount(boot0_now: u32, boot0_attach: u32, boot1: u32, gates: &Gates) -> bool {
    !gpu_lost(boot0_now, boot0_attach)
        && !crate::gpu::bar0_poll::is_pri_fault_word(boot1)
        && gates.admit_walk()
        && boot1_admits_vbios_path(boot1)
}

/// One located InfoROM file system, as `_nv037083rm` writes it to its out-parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Location {
    /// Image-relative offset of the `ISBN` record.
    pub record: u32,
    /// Image-relative offset of the file system (`*offset`, `S + 0x10`).
    pub offset: u32,
    /// Size of the file system (`*size`, `u32(S + 10) - 0x10`).
    pub size: u32,
}

impl Location {
    /// The flash offset of the file system: `offset + prefix`, where `prefix` is the
    /// image's offset in the flash ([`ifr_prefix`] of BAR0 `0xe208` on the card, the
    /// `NVGI` image base in a file). `Err(MISALIGNED)` when it is not 4 KiB aligned.
    pub fn flash_offset(&self, prefix: u32) -> Result<u32, NvStatus> {
        let flash = self.offset.wrapping_add(prefix);
        if flash & 0xfff != 0 {
            return Err(MISALIGNED);
        }
        Ok(flash)
    }

    /// [`Self::flash_offset`] with the prefix from a live read of BAR0 `0xe208`. A bus-loss
    /// or PRI-fault word is not an offset, and its low bits can pass the alignment check,
    /// so it is refused first. Stock does not classify the word (`_nv051772rm`,
    /// stock divergence SD-97).
    pub fn flash_offset_on_card(&self, ifr_offset_register: u32) -> Result<u32, NvStatus> {
        if crate::gpu::bar0_poll::is_pri_fault_word(ifr_offset_register) {
            return Err(MISALIGNED);
        }
        self.flash_offset(ifr_prefix(ifr_offset_register))
    }
}

/// The image's flash offset from a BAR0 `0xe208` value, as `_nv051772rm` takes it.
pub const fn ifr_prefix(ifr_offset_register: u32) -> u32 {
    ifr_offset_register & IFR_OFFSET_MASK
}

/// `_nv037083rm` VBIOS path over the descriptor list. `read(offset, width)` reads 1 or
/// 4 little-endian bytes at an image-relative offset (stock `_nv054392rm` mode 3, the
/// default PROM window; `rom_prom::Reader::read` on the card). `Ok(None)` is stock's
/// 0x56: no `0x70` image holds an `ISBN`/`RI` record.
pub fn locate<E>(
    descriptors: &[Descriptor],
    read: &mut impl FnMut(u32, u32) -> Result<u32, E>,
) -> Result<Option<Location>, E> {
    for descriptor in descriptors {
        if descriptor.code_type != RECORD_IMAGE {
            continue;
        }
        let record = descriptor
            .relative_offset
            .wrapping_add(descriptor.extension_offset);
        if !is_record(record, read)? {
            continue;
        }
        let start = record.wrapping_add(read(record.wrapping_add(4), 4)?);
        let size = read(start.wrapping_add(10), 4)?;
        return Ok(Some(Location {
            record,
            offset: start.wrapping_add(0x10),
            size: size.wrapping_sub(0x10),
        }));
    }
    Ok(None)
}

/// The six byte compares, stopping at the first mismatch as stock does.
fn is_record<E>(record: u32, read: &mut impl FnMut(u32, u32) -> Result<u32, E>) -> Result<bool, E> {
    for (at, expected) in RECORD_BYTES {
        if read(record.wrapping_add(at), 1)? != u32::from(expected) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// [`locate`] over a CPU image: `data` is the whole image as parsed by
/// `rom_descriptors::parse_owned_gv100`, so offsets are taken from its `image_base`.
/// A read outside `data` is `SafetyError::Bounds` where stock's MMIO read would not
/// fail. The file view's flash offset is `location.flash_offset(descriptors.image_base)`.
pub fn locate_in_image<const N: usize>(
    data: &[u8],
    descriptors: &Descriptors<N>,
) -> Result<Option<Location>, SafetyError> {
    let base = descriptors.image_base;
    locate(descriptors.entries(), &mut |offset, width| {
        let at = base.checked_add(offset).ok_or(SafetyError::Bounds)?;
        if width == 1 {
            byte(data, at).map(u32::from)
        } else {
            dword(data, at)
        }
    })
}

#[cfg(test)]
#[path = "inforom_locate_tests.rs"]
mod tests;
