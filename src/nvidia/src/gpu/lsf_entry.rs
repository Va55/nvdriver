//! Legacy Falcon WPR/LSB headers from043182, placement043236 and the boot
//! descriptor028607. Inputs must come from the actual selected client owners;
//! this does not enumerate clients, register an ACR request, authenticate
//! signatures, or authorize publication.
//!
//! A client describes its image in one of two ways. Most hand the manager a
//! loader descriptor (the 0x28c-byte layout FECS and GPCCS build themselves
//! and the PMU and SEC2 carry as a record); the manager then reserves 256
//! bytes after the image for the 84-byte boot descriptor. NVDEC hands over a
//! segment table instead (Falcon field +3d8); its bootloader data lies inside
//! the image and nothing is reserved. Both branches of043182 and043236 are
//! here; tools/check_gpu_wpr_blob_binary.py runs the original over both.
use super::lsf_image::{Layout, Plan, Signature};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Bounds,
    Overflow,
    /// A descriptor record is too short for its format, names more segments
    /// than it holds, or selects the multi-part image the original loads from
    /// records this driver does not carry.
    Descriptor,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootstrapOwner {
    None,
    One,
    Seven,
}
impl BootstrapOwner {
    pub fn from_acr_fields(field_388: bool, field_37f: bool) -> Self {
        if field_388 {
            Self::One
        } else if field_37f {
            Self::Seven
        } else {
            Self::None
        }
    }
    fn word(self) -> u32 {
        match self {
            Self::None => 0,
            Self::One => 1,
            Self::Seven => 7,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    pub bootstrap_owner: BootstrapOwner,
    pub falcon_3a2: bool,
    pub owner_513: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub lsb_offset: u32,
    pub image_offset: u32,
    pub bootloader_data_offset: u32,
    pub next_offset: u32,
    /// Bytes of the region sub-descriptor043186 hands the Falcon: the image
    /// and, for a loader client, the reservation that follows it.
    pub span_bytes: u32,
}

impl Placement {
    pub(super) fn calculate(
        cursor: u32,
        image_bytes: u32,
        embedded_boot_data: Option<u32>,
    ) -> Result<Self, Error> {
        let lsb_offset = align(cursor, 256)?;
        let image_offset = align(lsb_offset.checked_add(240).ok_or(Error::Overflow)?, 4096)?;
        let image_end = image_offset
            .checked_add(image_bytes)
            .ok_or(Error::Overflow)?;
        Ok(match embedded_boot_data {
            None => {
                let bootloader_data_offset = align(image_end, 256)?;
                let next_offset = bootloader_data_offset
                    .checked_add(256)
                    .ok_or(Error::Overflow)?;
                Placement {
                    lsb_offset,
                    image_offset,
                    bootloader_data_offset,
                    next_offset,
                    span_bytes: next_offset - image_offset,
                }
            }
            Some(offset) => Placement {
                lsb_offset,
                image_offset,
                bootloader_data_offset: image_offset.checked_add(offset).ok_or(Error::Overflow)?,
                next_offset: image_end,
                span_bytes: image_bytes,
            },
        })
    }
}
/// The words of a loader descriptor that043182 and028607 read, named by their
/// offset in the 0x28c-byte layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Loader {
    /// +58: bootloader bytes; rounded up to 256 for the header.
    pub bootloader_size: u32,
    /// +5c: IMEM offset the bootloader is loaded at.
    pub bootloader_imem_offset: u32,
    /// +64: offset of the application in the image.
    pub app_start: u32,
    /// +68: application bytes (code and data).
    pub app_size: u32,
    /// +70: entry point handed to the bootloader.
    pub app_entry: u32,
    /// +78, +7c: code offset in the application and its size.
    pub code_offset: u32,
    pub code_size: u32,
    /// +80, +84: data offset in the application and its size.
    pub data_offset: u32,
    pub data_size: u32,
}
fn field(bytes: &[u8], offset: usize) -> Result<u32, Error> {
    crate::le::get::u32(bytes, offset).ok_or(Error::Descriptor)
}
impl Loader {
    /// A descriptor record as the driver object stores it. A record whose
    /// version word (+8) is below 4 lacks the word at +50, so its later
    /// fields sit four bytes lower;028614 inserts a zero there. A nonzero
    /// +50 selects an image in several parts, which needs further records.
    pub fn parse(record: &[u8]) -> Result<Self, Error> {
        let shift = if field(record, 8)? < 4 {
            4
        } else {
            if field(record, 0x50)? != 0 {
                return Err(Error::Descriptor);
            }
            0
        };
        let at = |offset: usize| field(record, offset - shift);
        Ok(Self {
            bootloader_size: at(0x58)?,
            bootloader_imem_offset: at(0x5c)?,
            app_start: at(0x64)?,
            app_size: at(0x68)?,
            app_entry: at(0x70)?,
            code_offset: at(0x78)?,
            code_size: at(0x7c)?,
            data_offset: at(0x80)?,
            data_size: at(0x84)?,
        })
    }
    /// The descriptor027605 and029864 build for FECS and GPCCS.
    pub fn from_layout(layout: &Layout) -> Self {
        Self {
            bootloader_size: layout.bootloader_bytes,
            bootloader_imem_offset: layout.virtual_entry,
            app_start: layout.bootloader_bytes,
            app_size: layout.code_bytes.wrapping_add(layout.data_bytes),
            app_entry: 0,
            code_offset: 0,
            code_size: layout.code_bytes,
            data_offset: layout.code_bytes,
            data_size: layout.data_bytes,
        }
    }
}
/// The header words043182 derives from a segment table (Falcon field +3d8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segments {
    pub ucode_size: u32,
    pub data_size: u32,
    pub bootloader_code_size: u32,
    /// Offset of the bootloader data inside the image.
    pub bootloader_data_offset: u32,
    pub bootloader_data_size: u32,
}
impl Segments {
    /// Word 1 is the bootloader code size, words 2 and 3 the offset and size
    /// of its data, word 4 the segment count `n`; `n` pairs follow from word
    /// 6, then `n` more, then one word. The sums are the original's, wrapping
    /// as its 32-bit arithmetic does.
    pub fn parse(record: &[u8]) -> Result<Self, Error> {
        Self::parse_inner(record, None)
    }

    /// Checked variant of [`Self::parse`] that rejects 32-bit wrap-around in the
    /// accumulated ucode/data sizes and verifies every segment `(offset, size)` range
    /// fits within `image_bytes` (including zero-sized offsets).
    ///
    /// Intentional hardening (stock divergence SD-3844): stock `_nv043182rm` uses wrapping
    /// 32-bit addition (`Self::parse`), whereas WPR preflight rejects overflow/OOB descriptors.
    pub fn parse_checked(record: &[u8], image_bytes: u32) -> Result<Self, Error> {
        Self::parse_inner(record, Some(image_bytes))
    }

    fn parse_inner(record: &[u8], image_bytes: Option<u32>) -> Result<Self, Error> {
        let word = |index: usize| field(record, index * 4);
        let add = |acc: u32, term: u32| {
            if image_bytes.is_some() {
                acc.checked_add(term).ok_or(Error::Descriptor)
            } else {
                Ok(acc.wrapping_add(term))
            }
        };
        let check_range = |offset: u32, size: u32| -> Result<(), Error> {
            if let Some(limit) = image_bytes {
                if offset.checked_add(size).is_none_or(|end| end > limit) {
                    return Err(Error::Descriptor);
                }
            }
            Ok(())
        };
        let count = word(4)? as usize;
        let last = count
            .checked_mul(4)
            .and_then(|n| n.checked_add(6))
            .filter(|index| index.checked_mul(4).is_some_and(|end| end < record.len()))
            .ok_or(Error::Descriptor)?;
        // Intentional hardening (SD-3844): cap checked application descriptors so the
        // pairwise overlap check below is bounded: at most 3 + 2 * 32 = 67 segments, i.e.
        // at most 2,211 pair comparisons. The check is O(n^2) in the segment count, not O(1).
        const MAX_CHECKED_APPLICATIONS: usize = 32;
        if image_bytes.is_some() && count > MAX_CHECKED_APPLICATIONS {
            return Err(Error::Descriptor);
        }
        let seg_at = |k: usize| -> Result<(u32, u32), Error> {
            match k {
                0 => Ok((word(0)?, word(1)?)),
                1 => Ok((word(2)?, word(3)?)),
                n if n < 2 + 2 * count => {
                    let i = n - 2;
                    Ok((word(5 + 2 * i)?, word(6 + 2 * i)?))
                }
                n if n == 2 + 2 * count => Ok((word(last - 1)?, word(last)?)),
                _ => Err(Error::Descriptor),
            }
        };
        let (bootloader_code_offset, bootloader_code_size) = seg_at(0)?;
        let (bootloader_data_offset, bootloader_data_size) = seg_at(1)?;
        if image_bytes.is_some() && (bootloader_code_offset != 0 || bootloader_code_size == 0) {
            return Err(Error::Descriptor);
        }
        check_range(bootloader_code_offset, bootloader_code_size)?;
        check_range(bootloader_data_offset, bootloader_data_size)?;
        let mut ucode_size = bootloader_code_size;
        let mut data_size = bootloader_data_size;
        for index in 0..count {
            let (code_off, code_size) = seg_at(2 + index)?;
            check_range(code_off, code_size)?;
            ucode_size = add(ucode_size, code_size)?;
            let (data_off, seg_data_size) = seg_at(2 + count + index)?;
            check_range(data_off, seg_data_size)?;
            data_size = add(data_size, seg_data_size)?;
        }
        // Range-check the trailing segment here; tail_size is added to ucode_size once in Ok(Self).
        let (tail_off, tail_size) = seg_at(2 + 2 * count)?;
        check_range(tail_off, tail_size)?;
        if image_bytes.is_some() {
            // Intentional hardening (SD-3844): reject overlapping non-empty segments in
            // preflight so malformed descriptors cannot alias bootloader and application ranges.
            let total_segs = 3 + 2 * count;
            for a in 0..total_segs {
                let (a_off, a_sz) = seg_at(a)?;
                if a_sz == 0 {
                    continue;
                }
                let a_end = a_off.checked_add(a_sz).ok_or(Error::Descriptor)?;
                for b in (a + 1)..total_segs {
                    let (b_off, b_sz) = seg_at(b)?;
                    if b_sz == 0 {
                        continue;
                    }
                    let b_end = b_off.checked_add(b_sz).ok_or(Error::Descriptor)?;
                    if a_off < b_end && b_off < a_end {
                        return Err(Error::Descriptor);
                    }
                }
            }
        }
        Ok(Self {
            ucode_size: add(ucode_size, tail_size)?,
            data_size,
            bootloader_code_size,
            bootloader_data_offset,
            bootloader_data_size,
        })
    }
}
#[derive(Clone, Copy)]
enum Format {
    Loader(Loader),
    Segments(Segments),
}
pub struct Entry<'a> {
    signature: Signature<'a>,
    format: Format,
    image_bytes: u32,
    policy: Policy,
    placement: Option<Placement>,
}
pub(super) fn align(value: u32, alignment: u32) -> Result<u32, Error> {
    value
        .checked_add(alignment - 1)
        .map(|n| n & !(alignment - 1))
        .ok_or(Error::Overflow)
}
/// Selected LSFM100=043212 returns512. Includes both list terminators and the
/// shared-header reservation even when no shared objects were constructed.
pub fn initial_cursor(client_count: u16, shared_count: u16) -> Result<u32, Error> {
    let clients = (u32::from(client_count) + 1) * 24;
    let shared = (u32::from(shared_count) + 1) * 12;
    align(align(clients, 512)?, 256)?
        .checked_add(shared)
        .ok_or(Error::Overflow)
}
impl<'a> Entry<'a> {
    pub fn from_plan(plan: &Plan<'a>, policy: Policy) -> Self {
        let layout = plan.layout();
        Self::from_loader(
            plan.signature(),
            Loader::from_layout(&layout),
            layout.total_bytes,
            policy,
        )
    }
    /// A client with a loader descriptor; `image_bytes` is Falcon field +400.
    pub fn from_loader(
        signature: Signature<'a>,
        loader: Loader,
        image_bytes: u32,
        policy: Policy,
    ) -> Self {
        Self {
            signature,
            format: Format::Loader(loader),
            image_bytes,
            policy,
            placement: None,
        }
    }
    /// A client with a segment table (NVDEC on the selected chip).
    pub fn from_segments(
        signature: Signature<'a>,
        segments: Segments,
        image_bytes: u32,
        policy: Policy,
    ) -> Self {
        Self {
            signature,
            format: Format::Segments(segments),
            image_bytes,
            policy,
            placement: None,
        }
    }
    pub fn signature(&self) -> Signature<'a> {
        self.signature
    }
    pub fn image_bytes(&self) -> u32 {
        self.image_bytes
    }
    pub fn placement(&self) -> Option<Placement> {
        self.placement
    }
    /// The manager writes a boot descriptor for this client.
    pub fn has_boot_descriptor(&self) -> bool {
        matches!(self.format, Format::Loader(_))
    }
    /// Both placement branches of043236. A loader client gets a separate
    /// 256-byte bootloader-data area after its image; a segment-table client
    /// keeps the bootloader data inside the image and reserves nothing.
    pub fn place(&mut self, cursor: u32) -> Result<Placement, Error> {
        let embedded = match self.format {
            Format::Loader(_) => None,
            Format::Segments(segments) => Some(segments.bootloader_data_offset),
        };
        let placement = Placement::calculate(cursor, self.image_bytes, embedded)?;
        self.placement = Some(placement);
        Ok(placement)
    }
    /// Serializes the original043182 header fields. populate=true is
    ///043215's later binary-version assignment; no signature check is implied.
    pub fn write_headers(
        &self,
        wpr: &mut [u8],
        lsb: &mut [u8],
        populate: bool,
    ) -> Result<(), Error> {
        let wpr = wpr.get_mut(..24).ok_or(Error::Bounds)?;
        let lsb = lsb.get_mut(..240).ok_or(Error::Bounds)?;
        for byte in lsb.iter_mut() {
            *byte = core::hint::black_box(0);
        }
        for (d, s) in lsb.iter_mut().zip(self.signature.bytes()) {
            *d = core::hint::black_box(*s);
        }
        let id = self.signature.falcon_id();
        let placement = self.placement;
        let version = if populate {
            if self.signature.supports_versioning() != 0 {
                self.signature.version()
            } else {
                u32::MAX
            }
        } else {
            0
        };
        for (offset, value) in [
            (0, id),
            (4, placement.map_or(0, |p| p.lsb_offset)),
            (8, self.policy.bootstrap_owner.word()),
            (
                12,
                u32::from(self.policy.falcon_3a2 || self.policy.owner_513),
            ),
            (16, version),
            (20, 1),
        ] {
            word(wpr, offset, value);
        }
        let image_offset = placement.map_or(0, |p| p.image_offset);
        let bootloader_data_offset = placement.map_or(0, |p| p.bootloader_data_offset);
        let fields = match self.format {
            Format::Loader(loader) => {
                let bootloader = loader.bootloader_size.wrapping_add(255) & !255;
                let code = (loader.data_offset.wrapping_add(255) >> 8) << 8;
                [
                    image_offset,
                    bootloader.wrapping_add(code),
                    (loader.app_size.wrapping_add(255) & !255).wrapping_sub(code),
                    bootloader,
                    loader.bootloader_imem_offset,
                    bootloader_data_offset,
                    if placement.is_some() { 256 } else { 0 },
                    loader.code_offset.wrapping_add(loader.app_start),
                    loader.code_size,
                    loader.data_offset.wrapping_add(loader.app_start),
                    loader.data_size,
                    match id {
                        3 => 8,
                        0 => 4,
                        _ => 0,
                    },
                ]
            }
            Format::Segments(segments) => [
                image_offset,
                segments.ucode_size,
                segments.data_size,
                segments.bootloader_code_size,
                0,
                // Before placement the field holds the offset inside the image.
                placement.map_or(segments.bootloader_data_offset, |p| {
                    p.bootloader_data_offset
                }),
                segments.bootloader_data_size,
                0,
                0,
                0,
                0,
                5,
            ],
        };
        for (index, value) in fields.into_iter().enumerate() {
            word(lsb, 192 + 4 * index, value);
        }
        Ok(())
    }
    /// The 84-byte structure028607 builds for a placed loader client.
    /// `region_base` is the address of the region the image is placed in
    /// (the original takes the address of the Falcon's sub-descriptor, which
    /// starts at the image). `dma_context` is Falcon field +560. `arguments`
    /// is the DMEM offset of the argument block when the client's interface
    /// reports one (functions +28 and +40), else None.
    pub fn write_boot_descriptor(
        &self,
        region_base: u64,
        dma_context: u32,
        arguments: Option<u32>,
        output: &mut [u8],
    ) -> Result<(), Error> {
        let (Format::Loader(loader), Some(placement)) = (self.format, self.placement) else {
            return Err(Error::Bounds);
        };
        let image = region_base
            .checked_add(u64::from(placement.image_offset))
            .ok_or(Error::Overflow)?;
        loader_boot_descriptor(&loader, image, dma_context, arguments, output)
    }
}
fn word(bytes: &mut [u8], offset: usize, value: u32) {
    crate::le::idx::put_u32(bytes, offset, value);
}

/// Original043236 request1 plus016949 registration arithmetic. These are
/// allocation requirements, not proof that the required client set is complete
/// or that a physical suballocation/region has been registered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AllocationRequest {
    pub logical_bytes: u32,
    pub allocation_bytes: u32,
    pub alignment: u32,
    /// Original request fields3/4; permission interpretation is not assumed.
    pub attributes: [u32; 2],
}
impl AllocationRequest {
    pub fn for_lsf(
        total_bytes: u32,
        acr_392: bool,
        gpu_4de4: bool,
        acr_387: bool,
    ) -> Result<Self, Error> {
        if total_bytes == 0 {
            return Err(Error::Bounds);
        }
        let alignment = if acr_392 && !gpu_4de4 { 4096 } else { 0x20000 };
        let attributes = if acr_387 { [8, 8] } else { [12, 12] };
        Ok(Self {
            logical_bytes: total_bytes,
            allocation_bytes: align(total_bytes, alignment)?,
            alignment,
            attributes,
        })
    }
    /// Neutral record at the newly registered016949 node+8, excluding links.
    /// Physical allocation/state remain zero until their actual owning stage.
    pub fn write_registered_fields(&self, record: &mut [u8]) -> Result<(), Error> {
        let record = record.get_mut(..48).ok_or(Error::Bounds)?;
        for b in record.iter_mut() {
            *b = core::hint::black_box(0);
        }
        for (offset, value) in [
            (0, 1),
            (4, self.allocation_bytes),
            (8, self.alignment),
            (12, self.attributes[0]),
            (16, self.attributes[1]),
        ] {
            word(record, offset, value);
        }
        Ok(())
    }
}

/// The original logs an assertion and continues when the image address, the
/// application offset, the data offset or the code offset is not a multiple
/// of 256; here such a descriptor is rejected.
fn loader_boot_descriptor(
    loader: &Loader,
    image_gpu_base: u64,
    dma_context: u32,
    arguments: Option<u32>,
    output: &mut [u8],
) -> Result<(), Error> {
    if image_gpu_base & 255 != 0
        || (loader.app_start | loader.data_offset | loader.code_offset) & 255 != 0
    {
        return Err(Error::Bounds);
    }
    let code = image_gpu_base
        .checked_add(u64::from(loader.app_start))
        .ok_or(Error::Overflow)?;
    let data = code
        .checked_add(u64::from(loader.data_offset))
        .ok_or(Error::Overflow)?;
    let output = output.get_mut(..84).ok_or(Error::Bounds)?;
    for b in output.iter_mut() {
        *b = core::hint::black_box(0);
    }
    word(output, 0x20, dma_context);
    crate::le::idx::put_u64(output, 0x24, code);
    word(output, 0x2c, loader.code_offset);
    word(output, 0x30, loader.code_size);
    word(output, 0x3c, loader.app_entry);
    crate::le::idx::put_u64(output, 0x40, data);
    word(output, 0x48, loader.data_size);
    if let Some(offset) = arguments {
        word(output, 0x4c, 1);
        word(output, 0x50, offset);
    }
    Ok(())
}

/// Selected FECS/GPCCS interface70=028829 ->028607. Their actual interface28
/// is028812(return0), so argv/argc remainzero. GPU base and DMA context must be
/// supplied by the real image/Falcon owners; this function creates no mapping.
pub fn write_boot_descriptor(
    plan: &Plan<'_>,
    image_gpu_base: u64,
    dma_context: u32,
    output: &mut [u8],
) -> Result<(), Error> {
    // Selected027605/029864 zero-initialize layout70/78 and never mutate them.
    loader_boot_descriptor(
        &Loader::from_layout(&plan.layout()),
        image_gpu_base,
        dma_context,
        None,
        output,
    )
}
