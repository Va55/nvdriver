//! The WPR image the light-secure Falcon manager composes for the HS ACR:
//! a table of 24-byte WPR headers at offset 0 with a terminator, and per
//! client a 240-byte LSB header, its ucode image on a 4 KiB boundary and, for
//! clients with a loader descriptor, an 84-byte boot descriptor in the 256
//! bytes reserved after the image.
//!
//! Original: OBJLSFM InitLocked `_nv043236rm` (headers through `_nv043182rm`,
//! placement, region request), OBJLSFM Load `_nv043238rm` (a sub-descriptor
//! of the region per Falcon) and the writer `_nv043215rm` that OBJACR Load
//! reaches through `_nv016931rm`, with the boot descriptor of `_nv028607rm`
//! and the image copy of `_nv028571rm`. Header fields, placement and the boot
//! descriptor are in `lsf_entry`; this module orders the clients, writes the
//! caller's buffer and selects the GV100, GP104 or GP100 firmware records.
//!
//! Compared with the original instructions over client subsets, owner and
//! lazy-bootstrap settings, signature states, region addresses, DMEM sizes,
//! image lengths and descriptor words (tools/check_gpu_wpr_blob_binary.py,
//! reports/gpu-wpr-blob-validation.json). The image produced from the GV100
//! firmware container equals the one the original driver wrote on a Tesla
//! V100 wherever the trace recorded data.
//!
//! The caller owns the output buffer and uploads it after composition.
use super::firmware_pack::{Pack, Record};
use super::firmware_unpack::{self, Limits, Workspace};
use super::gr_images::{self, Architecture, Images};
use super::gr_netlist::{self, Netlist};
use super::lsf_entry::{
    self, AllocationRequest, BootstrapOwner, Entry, Loader, Placement, Policy, Segments,
};
use super::lsf_image::{self, Assets, Kind, Plan, Signature};
use crate::mmu::placement;

/// Most clients one image holds; the selected chip has five.
pub const MAX_CLIENTS: usize = 8;
pub const WPR_HEADER_BYTES: usize = 24;
pub const LSB_HEADER_BYTES: usize = 240;
pub const BOOT_DESCRIPTOR_BYTES: usize = 84;
/// Falcon ids of the LSF structures.
pub const FALCON_PMU: u32 = 0;
pub const FALCON_FECS: u32 = 2;
pub const FALCON_GPCCS: u32 = 3;
pub const FALCON_NVDEC: u32 = 4;
pub const FALCON_SEC2: u32 = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Entry(lsf_entry::Error),
    Placement(placement::Error),
    Image(lsf_image::Error),
    Images(gr_images::Error),
    Netlist(gr_netlist::Error),
    Unpack(firmware_unpack::Kind),
    /// The container lacks the record with this descriptor address.
    Record(u32),
    /// A record's size is not the one its consumer reads.
    RecordSize(u32),
    /// No client, more than `MAX_CLIENTS`, or two with one Falcon id.
    Clients,
    /// The output buffer is smaller than the image.
    Output,
    /// The scratch buffer is smaller than the chip's `scratch_bytes`.
    Scratch,
    /// The image bytes supplied for this Falcon id do not cover its length.
    ImageBytes(u32),
    /// A required client (PMU, SEC2) has no signature for the current mode.
    Unsigned(u32),
    /// The inputs select records the container does not carry.
    Unsupported(Unsupported),
    /// The layout record with this descriptor address places code or data outside its image or
    /// outside its Falcon's memory.
    Layout(u32),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsupported {
    /// Bit 0 of register 0x21644 is clear: the original takes the NVDEC
    /// image and descriptor from OBJBSP+0x278 and +0x2c0 instead.
    NvdecAlternateRecords,
    /// `gp100.fw` comes from an extractor that did not write the graphics records yet. The
    /// kernel log text for it is `GP100_OLD_PACK_LOG`.
    Gp100GraphicsRecords,
}
impl From<lsf_entry::Error> for Error {
    fn from(error: lsf_entry::Error) -> Self {
        Self::Entry(error)
    }
}

/// Where a client's image bytes come from.
#[derive(Clone, Copy)]
pub enum Image<'a> {
    /// Decoded bytes; the first `image_bytes` of them are used.
    Bytes(&'a [u8]),
    /// A packed container record, decoded straight into the output.
    Packed(Record<'a>),
    /// A FECS or GPCCS image assembled from the netlist.
    Assembled(&'a Plan<'a>),
}

pub struct Client<'a> {
    pub entry: Entry<'a>,
    pub image: Image<'a>,
    /// Falcon field +560, the DMA context index of the boot descriptor.
    pub dma_context: u32,
    /// DMEM offset of the argument block, when the client has one.
    pub arguments: Option<u32>,
    /// The original adds the PMU and SEC2 directly and fails when their
    /// signature for the current mode is missing; any other Falcon without
    /// one is dropped from the image while those two are looked up.
    pub required: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placed {
    pub falcon_id: u32,
    pub image_bytes: u32,
    pub boot_descriptor: bool,
    pub placement: Placement,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Composed {
    /// Bytes of the image: the last client's end rounded up to 4 KiB.
    pub total_bytes: u32,
    /// The region the manager requests from OBJACR for it.
    pub request: AllocationRequest,
    pub count: usize,
    pub clients: [Option<Placed>; MAX_CLIENTS],
}

impl Composed {
    /// No client. `request` is the request of an empty image.
    pub const EMPTY: Self = Self {
        total_bytes: 0,
        request: AllocationRequest {
            logical_bytes: 0,
            allocation_bytes: 0,
            alignment: 0,
            attributes: [0, 0],
        },
        count: 0,
        clients: [None; MAX_CLIENTS],
    };
}

/// `_nv043197rm`: with the GPU not a guest device, a Falcon is managed only
/// if the 32 signature bytes of the current mode are not all zero
/// (production keys at +0, debug keys at +32).
pub(super) fn signed(signature: &Signature<'_>, debug_mode: bool) -> bool {
    let start = if debug_mode { 32 } else { 0 };
    signature.bytes()[start..start + 32]
        .iter()
        .any(|byte| *byte != 0)
}

fn limits(bytes: usize) -> Limits {
    Limits {
        max_output: bytes,
        max_blocks: 4096,
        max_symbols: 1 << 24,
    }
}

/// Not inlined, so that a kernel build holds the decoder's frame once.
#[inline(never)]
fn decode(record: &Record<'_>, target: &mut [u8], workspace: &mut Workspace) -> Result<(), Error> {
    let bytes = record.header.decoded_size as usize;
    let target = target
        .get_mut(..bytes)
        .ok_or(Error::RecordSize(record.descriptor))?;
    firmware_unpack::unpack(
        record.header,
        record.stored,
        target,
        workspace,
        limits(bytes),
    )
    .map(|_| ())
    .map_err(|failure| Error::Unpack(failure.kind))
}

/// Compose the image of `clients`, given in image order, into `output`.
///
/// `region_base` is the address of the region as the Falcons will see it; it
/// enters the boot descriptors. `debug_mode` is bit 20 of register 0x10ac08.
/// The first `total_bytes` of `output` are written completely: bytes the
/// original never stores are zero, as in a freshly allocated region.
pub fn compose(
    clients: &mut [Client<'_>],
    region_base: u64,
    debug_mode: bool,
    workspace: &mut Workspace,
    output: &mut [u8],
) -> Result<Composed, Error> {
    let mut composed = Composed::EMPTY;
    compose_into(
        clients,
        region_base,
        debug_mode,
        workspace,
        output,
        &mut composed,
    )?;
    Ok(composed)
}

/// `compose` with the description written through `composed`: no value
/// larger than a few words is moved, which the kernel module's code
/// generation rules require. `composed` is unspecified after an error.
///
/// The clients are taken through `BorrowMut`, so a caller may keep them in
/// several frames and pass references.
#[inline(never)]
pub fn compose_into<'c, C: core::borrow::BorrowMut<Client<'c>>>(
    clients: &mut [C],
    region_base: u64,
    debug_mode: bool,
    workspace: &mut Workspace,
    output: &mut [u8],
    composed: &mut Composed,
) -> Result<(), Error> {
    compose_with_region(
        clients,
        |_| Ok(region_base),
        debug_mode,
        workspace,
        output,
        composed,
    )
}

#[inline(never)]
fn compose_with_region<'c, C: core::borrow::BorrowMut<Client<'c>>>(
    clients: &mut [C],
    region: impl FnOnce(AllocationRequest) -> Result<u64, Error>,
    debug_mode: bool,
    workspace: &mut Workspace,
    output: &mut (impl ImageBuffer + ?Sized),
    composed: &mut Composed,
) -> Result<(), Error> {
    if clients.len() > MAX_CLIENTS {
        return Err(Error::Clients);
    }
    let mut kept = [false; MAX_CLIENTS];
    let mut count = 0u16;
    for (index, client) in clients.iter().enumerate() {
        let client = client.borrow();
        let signature = client.entry.signature();
        if clients[..index]
            .iter()
            .any(|other| other.borrow().entry.signature().falcon_id() == signature.falcon_id())
        {
            return Err(Error::Clients);
        }
        if signed(&signature, debug_mode) {
            kept[index] = true;
            count += 1;
        } else if client.required {
            return Err(Error::Unsigned(signature.falcon_id()));
        }
    }
    if count == 0 {
        return Err(Error::Clients);
    }
    let mut cursor = lsf_entry::initial_cursor(count, 0)?;
    for (client, _) in clients.iter_mut().zip(kept).filter(|(_, kept)| *kept) {
        cursor = client.borrow_mut().entry.place(cursor)?.next_offset;
    }
    let total_bytes = cursor
        .checked_add(4095)
        .map(|end| end & !4095)
        .ok_or(Error::Entry(lsf_entry::Error::Overflow))?;
    let request = AllocationRequest::for_lsf(total_bytes, false, false, false)?;
    let bytes = total_bytes as usize;
    let output = output
        .storage(bytes)
        .and_then(|storage| storage.get_mut(..bytes))
        .ok_or(Error::Output)?;
    let region_base = region(request)?;
    crate::le::idx::zero(output);
    composed.total_bytes = total_bytes;
    composed.request = request;
    composed.count = usize::from(count);
    for client in composed.clients.iter_mut() {
        // hygiene-allow: black_box (prevent LLVM memset lowering for Option<Placed> array in kernel object)
        *client = core::hint::black_box(None);
    }
    let mut slot = 0;
    for (client, _) in clients.iter().zip(kept).filter(|(_, kept)| *kept) {
        let client = client.borrow();
        let entry = &client.entry;
        let placement = entry.placement().ok_or(Error::Clients)?;
        let falcon_id = entry.signature().falcon_id();
        // The headers go straight into the image: the table entry lies below
        // every client's LSB header.
        let header = slot * WPR_HEADER_BYTES;
        let offset = placement.lsb_offset as usize;
        if header + WPR_HEADER_BYTES > offset || offset + LSB_HEADER_BYTES > output.len() {
            return Err(Error::Output);
        }
        let (table, rest) = output.split_at_mut(offset);
        entry.write_headers(
            &mut table[header..header + WPR_HEADER_BYTES],
            &mut rest[..LSB_HEADER_BYTES],
            true,
        )?;
        if entry.has_boot_descriptor() {
            let offset = placement.bootloader_data_offset as usize;
            entry.write_boot_descriptor(
                region_base,
                client.dma_context,
                client.arguments,
                &mut output[offset..offset + BOOT_DESCRIPTOR_BYTES],
            )?;
        }
        // `_nv028571rm` copies whole 32-bit words.
        let bytes = (entry.image_bytes() & !3) as usize;
        let start = placement.image_offset as usize;
        let target = &mut output[start..start + entry.image_bytes() as usize];
        match client.image {
            Image::Bytes(source) => {
                let source = source.get(..bytes).ok_or(Error::ImageBytes(falcon_id))?;
                crate::le::idx::copy(&mut target[..bytes], source);
            }
            Image::Packed(record) => {
                if record.header.decoded_size != entry.image_bytes() || bytes != target.len() {
                    return Err(Error::ImageBytes(falcon_id));
                }
                decode(&record, target, workspace)?;
            }
            Image::Assembled(plan) => {
                if plan.layout().total_bytes != entry.image_bytes() || bytes != target.len() {
                    return Err(Error::ImageBytes(falcon_id));
                }
                plan.assemble(target).map_err(Error::Image)?;
            }
        }
        composed.clients[slot] = Some(Placed {
            falcon_id,
            image_bytes: entry.image_bytes(),
            boot_descriptor: entry.has_boot_descriptor(),
            placement,
        });
        slot += 1;
    }
    crate::le::idx::put_u32_opaque(output, slot * WPR_HEADER_BYTES, u32::MAX);
    Ok(())
}

/// The DMEM size `_nv028454rm` and `_nv052190rm` take from a Falcon's
/// configuration register (base + 0x108).
pub fn dmem_bytes(hwcfg: u32) -> u32 {
    (hwcfg >> 1) & 0x1ff00
}

/// The IMEM size in the same register, bits 8:0 in blocks of 256 bytes.
fn imem_bytes(hwcfg: u32) -> u32 {
    (hwcfg & 0x1ff) << 8
}

/// Descriptor addresses of the GV100 records, as the original getters
/// select them on the traced board (reports/gpu-wpr-blob-original.json).
pub mod gv100 {
    pub const NETLIST: u32 = 0x1148528;
    pub const FECS_BOOTLOADER: u32 = 0x1149308;
    pub const FECS_METADATA: u32 = 0x1149410;
    pub const FECS_SIGNATURE: u32 = 0x1148cd8;
    pub const GPCCS_BOOTLOADER: u32 = 0x114a478;
    pub const GPCCS_METADATA: u32 = 0x114a568;
    pub const GPCCS_SIGNATURE: u32 = 0x1149e90;
    pub const NVDEC_IMAGE: u32 = 0x1147220;
    pub const NVDEC_SEGMENTS: u32 = 0x11471f0;
    pub const NVDEC_SIGNATURE: u32 = 0x1147610;
    pub const PMU_IMAGE: u32 = 0x114f6f8;
    pub const PMU_LOADER: u32 = 0x114f6e0;
    pub const PMU_SIGNATURE: u32 = 0x114b138;
    pub const SEC2_IMAGE: u32 = 0x1153b38;
    pub const SEC2_LOADER: u32 = 0x1153b50;
    pub const SEC2_SIGNATURE: u32 = 0x1153b68;
    /// Bytes of the PMU and SEC2 argument blocks (`_nv052149rm` for a Falcon
    /// core, `_nv055734rm`); the block sits at the top of DMEM.
    pub const PMU_ARGUMENT_BYTES: u32 = 0x30;
    pub const SEC2_ARGUMENT_BYTES: u32 = 0x78;
    /// Falcon field +560 after the engine constructors: `_nv052061rm` clears
    /// it for the PMU, FECS and GPCCS clear it in `_nv027356rm` and
    /// `_nv029623rm`, SEC2 keeps the 6 of `_nv028533rm` and `_nv055612rm`.
    pub const SEC2_DMA_CONTEXT: u32 = 6;
    /// The netlist slot the graphics engine selects on GV100.
    pub const NETLIST_SLOT: u32 = 3;
}

/// Device register values and framebuffer placement for the registered WPR clients.
///
/// The SEC2 record getter `_nv055780rm` also asks the GPU+0x20c8 object's
/// function at +0x270, but acts on the answer only when OBJSEC2+0x518 is
/// set, which the GV100 constructor leaves clear: the original composes the
/// same image for either answer, so it is not an input here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inputs {
    /// Address of the region in framebuffer memory.
    pub region_base: u64,
    /// Register 0x10ac08; bit 20 is the debug mode.
    pub pmu_debug_word: u32,
    /// Register 0x21644 for a registered NVDEC engine; bit 0 selects its records.
    pub nvdec_select_word: Option<u32>,
    /// Registers 0x10a108 and 0x87108, the PMU and SEC2 configuration words.
    pub pmu_hwcfg: u32,
    pub sec2_hwcfg: u32,
}

pub type Gv100Inputs = Inputs;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Firmware {
    Gv100,
    Gp104,
}

struct FalconRecords {
    image: u32,
    layout: u32,
    signature: u32,
}

struct Records {
    netlist: u32,
    fecs: FalconRecords,
    gpccs: FalconRecords,
    nvdec: Option<FalconRecords>,
    pmu: FalconRecords,
    sec2: Option<FalconRecords>,
}

const GV100_RECORDS: Records = Records {
    netlist: gv100::NETLIST,
    fecs: FalconRecords {
        image: gv100::FECS_BOOTLOADER,
        layout: gv100::FECS_METADATA,
        signature: gv100::FECS_SIGNATURE,
    },
    gpccs: FalconRecords {
        image: gv100::GPCCS_BOOTLOADER,
        layout: gv100::GPCCS_METADATA,
        signature: gv100::GPCCS_SIGNATURE,
    },
    nvdec: Some(FalconRecords {
        image: gv100::NVDEC_IMAGE,
        layout: gv100::NVDEC_SEGMENTS,
        signature: gv100::NVDEC_SIGNATURE,
    }),
    pmu: FalconRecords {
        image: gv100::PMU_IMAGE,
        layout: gv100::PMU_LOADER,
        signature: gv100::PMU_SIGNATURE,
    },
    sec2: Some(FalconRecords {
        image: gv100::SEC2_IMAGE,
        layout: gv100::SEC2_LOADER,
        signature: gv100::SEC2_SIGNATURE,
    }),
};

// GP104 (HAL 0x1f), verified by check_gpu_wpr_blob_binary.py --gp104.
// _nv052061rm sets the PMU engine and _nv028412rm calls _nv030167rm to
// register it. After SEC2, _nv043236rm passes GPU+0x2120 -> +0x200 -> +0x18
// to _nv043182rm directly. The signature comes from _nv052142rm via PMU+0x378
// (_nv052124rm, descriptor 0x114b120), separately from the _nv052098rm bundle.
const GP104_RECORDS: Records = Records {
    netlist: 0x11484f8,
    fecs: FalconRecords {
        image: 0x11492f0,
        layout: 0x11493f8,
        signature: 0x1148cc0,
    },
    gpccs: FalconRecords {
        image: 0x114a478,
        layout: 0x114a568,
        signature: 0x1149e60,
    },
    nvdec: Some(FalconRecords {
        image: 0x1147160,
        layout: 0x1147130,
        signature: 0x11475e0,
    }),
    pmu: FalconRecords {
        image: super::gp106_wpr::PMU_IMAGE,
        layout: super::gp106_wpr::PMU_LOADER,
        signature: super::gp106_wpr::PMU_SIGNATURE,
    },
    sec2: Some(FalconRecords {
        image: super::gp106_wpr::SEC2_IMAGE,
        layout: super::gp106_wpr::SEC2_LOADER,
        signature: super::gp106_wpr::SEC2_SIGNATURE,
    }),
};

const GP104_ALTERNATE: Records = Records {
    nvdec: Some(FalconRecords {
        image: 0x1147148,
        layout: 0x1147118,
        ..GP104_RECORDS.nvdec.unwrap()
    }),
    ..GP104_RECORDS
};

/// Graphics-engine WPR descriptors (netlist, FECS, GPCCS) for 4-client GP104 WPR1.
pub const GP104_GR_RECORDS: [u32; 7] = [
    GP104_RECORDS.netlist,
    GP104_RECORDS.fecs.image,
    GP104_RECORDS.fecs.layout,
    GP104_RECORDS.fecs.signature,
    GP104_RECORDS.gpccs.image,
    GP104_RECORDS.gpccs.layout,
    GP104_RECORDS.gpccs.signature,
];

pub fn has_any_gp104_gr_record(pack: &Pack<'_>) -> bool {
    GP104_GR_RECORDS
        .iter()
        .any(|&d| pack.descriptor(d).is_some())
}

pub fn has_all_gp104_gr_records(pack: &Pack<'_>) -> bool {
    GP104_GR_RECORDS
        .iter()
        .all(|&d| pack.descriptor(d).is_some())
}

/// The netlist of a GP100, with the register lists that PGRAPH and the golden context need.
pub const GP100_NETLIST: u32 = 0x114_7e20;
// GP100: the addresses of `GP100_WPR_DIRECT` in the P100 diagnostic patch of PR #382
// (docs/pascal-validation-2026-12-03/p100-runtime-diagnostic.patch). The patch lists them without
// their roles. The roles here follow the order of the GV100 and GP104 records, and the composer
// checks them: a signature names its Falcon, and sizes and layouts must fit. The patch also lists
// NVDEC and SEC2 records. `gp100.fw` carries those too, but this image has no such client.
const GP100_RECORDS: Records = Records {
    netlist: GP100_NETLIST,
    fecs: FalconRecords {
        image: 0x11492f0,
        layout: 0x11493f8,
        signature: 0x11486c0,
    },
    gpccs: FalconRecords {
        image: 0x114a478,
        layout: 0x114a568,
        signature: 0x1149878,
    },
    nvdec: None,
    pmu: FalconRecords {
        image: 0x114f6c8,
        layout: 0x114f6b0,
        signature: 0x114b108,
    },
    sec2: None,
};
/// Every record the GP100 image is made of.
pub const GP100_IMAGE_RECORDS: [u32; 10] = {
    let Records {
        netlist,
        fecs,
        gpccs,
        pmu,
        ..
    } = GP100_RECORDS;
    [
        netlist,
        fecs.image,
        fecs.layout,
        fecs.signature,
        gpccs.image,
        gpccs.layout,
        gpccs.signature,
        pmu.image,
        pmu.layout,
        pmu.signature,
    ]
};

impl Firmware {
    fn records(self, nvdec_select_word: Option<u32>) -> Result<&'static Records, Error> {
        match (self, nvdec_select_word.map(|word| word & 1 != 0)) {
            (Self::Gp104, None) => Ok(&Records {
                nvdec: None,
                ..GP104_RECORDS
            }),
            (Self::Gv100, None) => Ok(&Records {
                nvdec: None,
                ..GV100_RECORDS
            }),
            (Self::Gp104, Some(true)) => Ok(&GP104_RECORDS),
            (Self::Gp104, Some(false)) => Ok(&GP104_ALTERNATE),
            (Self::Gv100, Some(true)) => Ok(&GV100_RECORDS),
            (Self::Gv100, Some(false)) => {
                Err(Error::Unsupported(Unsupported::NvdecAlternateRecords))
            }
        }
    }

    pub fn scratch_bytes(
        self,
        pack: &Pack<'_>,
        nvdec_select_word: Option<u32>,
    ) -> Result<usize, Error> {
        scratch_bytes(pack, self.records(nvdec_select_word)?)
    }
}

struct Build<'a, R> {
    region: R,
    inputs: &'a Inputs,
    records: &'static Records,
}

fn record<'a>(pack: &Pack<'a>, descriptor: u32) -> Result<Record<'a>, Error> {
    pack.descriptor(descriptor).ok_or(Error::Record(descriptor))
}

/// A record the original stores unpacked (signatures, FECS/GPCCS metadata).
fn stored<'a>(pack: &Pack<'a>, descriptor: u32, bytes: usize) -> Result<&'a [u8], Error> {
    let record = record(pack, descriptor)?;
    if record.header.flags & 1 != 0 || record.stored.len() != bytes {
        return Err(Error::RecordSize(descriptor));
    }
    Ok(record.stored)
}

fn signature<'a>(pack: &Pack<'a>, descriptor: u32, falcon_id: u32) -> Result<Signature<'a>, Error> {
    let signature = Signature::parse(stored(pack, descriptor, 192)?).map_err(Error::Image)?;
    if signature.falcon_id() != falcon_id {
        return Err(Error::RecordSize(descriptor));
    }
    Ok(signature)
}

/// A descriptor record decoded to the start of the scratch buffer.
#[inline(never)]
fn small<'s>(
    pack: &Pack<'_>,
    descriptor: u32,
    scratch: &'s mut [u8],
    workspace: &mut Workspace,
) -> Result<&'s [u8], Error> {
    let record = record(pack, descriptor)?;
    decode(&record, scratch, workspace)?;
    Ok(&scratch[..record.header.decoded_size as usize])
}

/// Scratch bytes `compose_gv100` needs for this container: the decoded
/// netlist, the two 512-byte bootloaders and the largest descriptor.
pub fn gv100_scratch_bytes(pack: &Pack<'_>) -> Result<usize, Error> {
    scratch_bytes(pack, &GV100_RECORDS)
}

fn scratch_bytes(pack: &Pack<'_>, records: &Records) -> Result<usize, Error> {
    let mut total = 0usize;
    for descriptor in [records.netlist, records.fecs.image, records.gpccs.image] {
        total += record(pack, descriptor)?.header.decoded_size as usize;
    }
    let mut small = 0;
    for client in [
        records.nvdec.as_ref(),
        Some(&records.pmu),
        records.sec2.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        small = small.max(record(pack, client.layout)?.header.decoded_size as usize);
    }
    Ok(total + small)
}

#[inline(never)]
fn decode_and_plan<'a>(
    pack: &Pack<'a>,
    records: &Records,
    scratch: &'a mut [u8],
    workspace: &mut Workspace,
    fecs_out: &mut Option<Plan<'a>>,
    gpccs_out: &mut Option<Plan<'a>>,
) -> Result<(), Error> {
    let netlist_record = record(pack, records.netlist)?;
    let fecs_record = record(pack, records.fecs.image)?;
    let gpccs_record = record(pack, records.gpccs.image)?;
    let (netlist_bytes, rest) = scratch.split_at_mut(netlist_record.header.decoded_size as usize);
    let (fecs_bootloader, rest) = rest.split_at_mut(fecs_record.header.decoded_size as usize);
    let gpccs_bootloader = rest
        .get_mut(..gpccs_record.header.decoded_size as usize)
        .ok_or(Error::Scratch)?;
    decode(&netlist_record, netlist_bytes, workspace)?;
    decode(&fecs_record, fecs_bootloader, workspace)?;
    decode(&gpccs_record, gpccs_bootloader, workspace)?;
    let netlist = Netlist::parse(
        netlist_bytes,
        gr_netlist::Limits {
            max_bytes: netlist_bytes.len(),
            max_regions: 4096,
        },
    )
    .map_err(Error::Netlist)?;
    let images = Images::from_selected(&netlist, gv100::NETLIST_SLOT, Architecture::Falcon)
        .map_err(Error::Images)?;
    *fecs_out = Some(
        Plan::selected_gv100(
            &images,
            Kind::Fecs,
            Assets {
                bootloader: fecs_bootloader,
                metadata: stored(pack, records.fecs.layout, 24)?,
                signature: stored(pack, records.fecs.signature, 192)?,
            },
            1,
            false,
        )
        .map_err(Error::Image)?,
    );
    *gpccs_out = Some(
        Plan::selected_gv100(
            &images,
            Kind::Gpccs,
            Assets {
                bootloader: gpccs_bootloader,
                metadata: stored(pack, records.gpccs.layout, 24)?,
                signature: stored(pack, records.gpccs.signature, 192)?,
            },
            1,
            false,
        )
        .map_err(Error::Image)?,
    );
    Ok(())
}

/// The GV100 image for GPCCS, FECS, PMU and SEC2, with NVDEC when registered.
///
/// Order: `_nv043236rm` adds SEC2, then the PMU, then every other registered
/// Falcon, each at the head of its list; the Falcons are registered in the
/// order FECS, GPCCS, NVDEC, PMU, SEC2. Every client but the PMU is marked
/// for lazy bootstrap (interface byte +0x13 set by `_nv003365rm`, copied by
/// the engine constructors; the PMU constructor clears it) and the bootstrap
/// owner is SEC2 (OBJACR+0x37f set, +0x388 clear).
pub fn compose_gv100(
    pack: &Pack<'_>,
    inputs: &Gv100Inputs,
    workspace: &mut Workspace,
    scratch: &mut [u8],
    output: &mut [u8],
) -> Result<Composed, Error> {
    let mut composed = Composed::EMPTY;
    compose_gv100_into(pack, inputs, workspace, scratch, output, &mut composed)?;
    Ok(composed)
}

/// `compose_gv100` with the description written through `composed` (see
/// `compose_into`).
#[inline(never)]
pub fn compose_gv100_into(
    pack: &Pack<'_>,
    inputs: &Gv100Inputs,
    workspace: &mut Workspace,
    scratch: &mut [u8],
    output: &mut [u8],
    composed: &mut Composed,
) -> Result<(), Error> {
    Firmware::Gv100.compose_into(pack, inputs, workspace, scratch, output, composed)
}

impl Firmware {
    /// Build the WPR image with this chip's signed firmware records.
    pub fn compose_into(
        self,
        pack: &Pack<'_>,
        inputs: &Inputs,
        workspace: &mut Workspace,
        scratch: &mut [u8],
        output: &mut [u8],
        composed: &mut Composed,
    ) -> Result<(), Error> {
        let mut build = Build {
            region: |_| Ok(inputs.region_base),
            inputs,
            records: self.records(inputs.nvdec_select_word)?,
        };
        compose_selected(pack, &mut build, workspace, scratch, output, composed)
    }
}

/// Writable CPU storage for a complete WPR image. The writer determines the
/// byte count after placing the signed clients and before reserving framebuffer.
pub trait ImageBuffer {
    fn storage(&mut self, bytes: usize) -> Option<&mut [u8]>;
}

impl<T: AsMut<[u8]> + ?Sized> ImageBuffer for T {
    fn storage(&mut self, bytes: usize) -> Option<&mut [u8]> {
        self.as_mut().get_mut(..bytes)
    }
}

/// Contiguous framebuffer allocations held until the P4 has retired both images.
#[must_use = "keep the reservations with their heap until retirement completes"]
#[derive(Debug, PartialEq, Eq)]
pub struct Gp104Regions<'heap, const N: usize> {
    heap: &'heap mut placement::InternalHeap<N>,
    primary: placement::Allocation,
    shadow: placement::Allocation,
    pending: u8,
}

impl<'heap, const N: usize> Gp104Regions<'heap, N> {
    fn new(
        heap: &'heap mut placement::InternalHeap<N>,
        primary: placement::Allocation,
        shadow: placement::Allocation,
    ) -> Self {
        Self {
            heap,
            primary,
            shadow,
            pending: 2,
        }
    }

    /// Address used by the primary boot descriptors during staging.
    pub fn primary_address(&self) -> u64 {
        self.primary.address
    }

    /// Address of the shadow image during staging.
    pub fn shadow_address(&self) -> u64 {
        self.shadow.address
    }

    /// Reborrow the allocating heap for PMU or FIFO allocations during staging.
    /// Keep its existing grants intact until retirement. Replacing or resetting
    /// this heap would invalidate all outstanding allocations.
    pub fn heap_mut(&mut self) -> &mut placement::InternalHeap<N> {
        self.heap
    }

    /// After cancellation or hardware retirement, return the grants to their
    /// originating heap. On Capacity the owner must retain this object and
    /// retry when free-list space becomes available. A successful release is
    /// recorded before attempting the next grant, even across retries.
    pub fn release(&mut self) -> Result<(), placement::Error> {
        if self.pending == 2 {
            self.heap.release(self.shadow)?;
            self.pending = 1;
        }
        if self.pending == 1 {
            self.heap.release(self.primary)?;
            self.pending = 0;
        }
        Ok(())
    }
}

/// Reserve both regions from the internal framebuffer heap for the selected
/// signed clients. Boot descriptors use the granted primary address. Publish
/// the allocations only after the image is complete.
pub fn stage_gp104<'heap, const N: usize>(
    heap: &'heap mut placement::InternalHeap<N>,
    pack: &Pack<'_>,
    inputs: &Inputs,
    workspace: &mut Workspace,
    scratch: &mut [u8],
    output: &mut (impl ImageBuffer + ?Sized),
    composed: &mut Composed,
) -> Result<Gp104Regions<'heap, N>, Error> {
    let mut regions = None;
    let mut build = Build {
        inputs,
        records: Firmware::Gp104.records(inputs.nvdec_select_word)?,
        region: |request: AllocationRequest| {
            let request = placement::Request {
                size: u64::from(request.allocation_bytes),
                alignment: u64::from(request.alignment),
                small_pages: false,
            };
            let primary = heap.allocate(request).map_err(Error::Placement)?;
            let shadow = match heap.allocate(request) {
                Ok(shadow) => shadow,
                Err(error) => {
                    heap.release(primary).map_err(Error::Placement)?;
                    return Err(Error::Placement(error));
                }
            };
            regions = Some((primary, shadow));
            Ok(primary.address)
        },
    };
    if let Err(error) = compose_selected(pack, &mut build, workspace, scratch, output, composed) {
        if let Some((primary, shadow)) = regions {
            // No other allocator can use the borrowed heap during composition.
            // Reverse the grants to restore its original free ranges.
            Gp104Regions::new(heap, primary, shadow)
                .release()
                .map_err(Error::Placement)?;
        }
        return Err(error);
    }
    let (primary, shadow) = regions.ok_or(Error::Clients)?;
    Ok(Gp104Regions::new(heap, primary, shadow))
}

#[inline(never)]
fn compose_selected(
    pack: &Pack<'_>,
    build: &mut Build<'_, impl FnMut(AllocationRequest) -> Result<u64, Error>>,
    workspace: &mut Workspace,
    scratch: &mut [u8],
    output: &mut (impl ImageBuffer + ?Sized),
    composed: &mut Composed,
) -> Result<(), Error> {
    let records = build.records;
    if scratch.len() < scratch_bytes(pack, records)? {
        return Err(Error::Scratch);
    }
    // Small descriptors first: their fields are copied out of the scratch.
    let nvdec = if let Some(video) = &records.nvdec {
        let segments = Segments::parse(small(pack, video.layout, scratch, workspace)?)?;
        Some((video, segments))
    } else {
        None
    };
    let pmu_loader = Loader::parse(small(pack, records.pmu.layout, scratch, workspace)?)?;
    let sec2 = records.sec2.as_ref().ok_or(Error::Clients)?;
    let sec2_loader = Loader::parse(small(pack, sec2.layout, scratch, workspace)?)?;

    let mut fecs = None;
    let mut gpccs = None;
    decode_and_plan(pack, records, scratch, workspace, &mut fecs, &mut gpccs)?;
    let (Some(fecs), Some(gpccs)) = (fecs.as_ref(), gpccs.as_ref()) else {
        return Err(Error::Clients);
    };

    compose_clients(
        pack,
        build,
        ClientParts {
            nvdec,
            pmu_loader,
            sec2_loader,
            fecs,
            gpccs,
        },
        workspace,
        output,
        composed,
    )
}

/// What the client stage of `compose_selected` takes from the stage
/// before it.
struct ClientParts<'a> {
    nvdec: Option<(&'static FalconRecords, Segments)>,
    pmu_loader: Loader,
    sec2_loader: Loader,
    fecs: &'a Plan<'a>,
    gpccs: &'a Plan<'a>,
}

/// The first three clients, then `compose_last`: the five clients do not fit
/// one kernel stack frame.
#[inline(never)]
fn compose_clients(
    pack: &Pack<'_>,
    build: &mut Build<'_, impl FnMut(AllocationRequest) -> Result<u64, Error>>,
    parts: ClientParts<'_>,
    workspace: &mut Workspace,
    output: &mut (impl ImageBuffer + ?Sized),
    composed: &mut Composed,
) -> Result<(), Error> {
    let mut nvdec = if let Some((video, segments)) = parts.nvdec {
        let image = record(pack, video.image)?;
        Some(Client {
            entry: Entry::from_segments(
                signature(pack, video.signature, FALCON_NVDEC)?,
                segments,
                image.header.decoded_size,
                LAZY_BOOTSTRAP,
            ),
            image: Image::Packed(image),
            dma_context: 0,
            arguments: None,
            required: false,
        })
    } else {
        None
    };
    let mut gpccs = Client {
        entry: Entry::from_plan(parts.gpccs, LAZY_BOOTSTRAP),
        image: Image::Assembled(parts.gpccs),
        dma_context: 0,
        arguments: None,
        required: false,
    };
    let mut fecs = Client {
        entry: Entry::from_plan(parts.fecs, LAZY_BOOTSTRAP),
        image: Image::Assembled(parts.fecs),
        dma_context: 0,
        arguments: None,
        required: false,
    };
    compose_last(
        pack,
        build,
        (parts.pmu_loader, parts.sec2_loader),
        (nvdec.as_mut(), [&mut gpccs, &mut fecs]),
        workspace,
        output,
        composed,
    )
}

/// Every client but the PMU is marked for lazy bootstrap.
const LAZY_BOOTSTRAP: Policy = Policy {
    bootstrap_owner: BootstrapOwner::Seven,
    falcon_3a2: true,
    owner_513: false,
};

/// Add PMU and SEC2 and write the registered clients in order.
#[inline(never)]
fn compose_last<'a>(
    pack: &Pack<'a>,
    build: &mut Build<'_, impl FnMut(AllocationRequest) -> Result<u64, Error>>,
    loaders: (Loader, Loader),
    first: (Option<&mut Client<'a>>, [&mut Client<'a>; 2]),
    workspace: &mut Workspace,
    output: &mut (impl ImageBuffer + ?Sized),
    composed: &mut Composed,
) -> Result<(), Error> {
    let Build {
        inputs,
        records,
        region,
    } = build;
    let pmu_image = record(pack, records.pmu.image)?;
    let sec2_records = records.sec2.as_ref().ok_or(Error::Clients)?;
    let sec2_image = record(pack, sec2_records.image)?;
    let mut pmu = Client {
        entry: Entry::from_loader(
            signature(pack, records.pmu.signature, FALCON_PMU)?,
            loaders.0,
            pmu_image.header.decoded_size,
            Policy {
                falcon_3a2: false,
                ..LAZY_BOOTSTRAP
            },
        ),
        image: Image::Packed(pmu_image),
        dma_context: 0,
        arguments: Some(dmem_bytes(inputs.pmu_hwcfg).wrapping_sub(gv100::PMU_ARGUMENT_BYTES)),
        required: true,
    };
    let mut sec2 = Client {
        entry: Entry::from_loader(
            signature(pack, sec2_records.signature, FALCON_SEC2)?,
            loaders.1,
            sec2_image.header.decoded_size,
            LAZY_BOOTSTRAP,
        ),
        image: Image::Packed(sec2_image),
        dma_context: gv100::SEC2_DMA_CONTEXT,
        arguments: Some(dmem_bytes(inputs.sec2_hwcfg).wrapping_sub(gv100::SEC2_ARGUMENT_BYTES)),
        required: true,
    };
    let (nvdec, [gpccs, fecs]) = first;
    let mut video_clients;
    let mut compute_clients;
    let clients: &mut [&mut Client<'_>] = if let Some(nvdec) = nvdec {
        video_clients = [nvdec, gpccs, fecs, &mut pmu, &mut sec2];
        &mut video_clients
    } else {
        compute_clients = [gpccs, fecs, &mut pmu, &mut sec2];
        &mut compute_clients
    };
    compose_with_region(
        clients,
        region,
        inputs.pmu_debug_word & 0x10_0000 != 0,
        workspace,
        output,
        composed,
    )
}

/// `dev_err` text, NUL terminated, for `Unsupported::Gp100GraphicsRecords`.
pub const GP100_OLD_PACK_LOG: &[u8] = b"pre-gsp firmware: nvidia-rs/580.178.04/gp100.fw is from an older extractor and has no graphics records; extract again with tools/extract_gv100_firmware.py --family gp100, then copy target/firmware/nvidia-rs to /lib/firmware (docs/INSTALL.md)\0";

/// Values the GP100 image takes from the device and from the framebuffer placement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp100Inputs {
    /// Address of the protected region in framebuffer memory, as the Falcons see it.
    pub region_base: u64,
    /// Register 0x10ac08; bit 20 is the debug mode.
    pub pmu_debug_word: u32,
    /// Register 0x10a108, the PMU configuration word.
    pub pmu_hwcfg: u32,
}

/// The PMU owns the bootstrap (Falcon id 0) and is not lazy itself.
const GP100_PMU: Policy = Policy {
    bootstrap_owner: BootstrapOwner::None,
    falcon_3a2: false,
    owner_513: false,
};
/// FECS and GPCCS are lazy: the ACR leaves them alone and the PMU firmware starts them when it is
/// asked to. Nouveau sets the same bit for every Falcon but the RTOS (`gm200_acr_wpr_build`).
const GP100_GRAPHICS: Policy = Policy {
    falcon_3a2: true,
    ..GP100_PMU
};

/// Scratch bytes `compose_gp100_into` needs for this container.
pub fn gp100_scratch_bytes(pack: &Pack<'_>) -> Result<usize, Error> {
    let complete = GP100_IMAGE_RECORDS
        .iter()
        .all(|&descriptor| pack.descriptor(descriptor).is_some());
    if !complete {
        return Err(Error::Unsupported(Unsupported::Gp100GraphicsRecords));
    }
    scratch_bytes(pack, &GP100_RECORDS)
}

/// Whether `compose_gp100_into` can use the GP100 records that are stored unpacked: the layouts of
/// FECS and GPCCS and the three signatures. The container's checksums cover the bytes of a record,
/// not its header and not whose bytes they are.
pub fn check_gp100_stored_records(pack: &Pack<'_>) -> Result<(), Error> {
    let Records {
        fecs, gpccs, pmu, ..
    } = &GP100_RECORDS;
    stored(pack, fecs.layout, 24)?;
    stored(pack, gpccs.layout, 24)?;
    signature(pack, fecs.signature, FALCON_FECS)?;
    signature(pack, gpccs.signature, FALCON_GPCCS)?;
    signature(pack, pmu.signature, FALCON_PMU)?;
    Ok(())
}

/// The PMU layout, refused unless the boot loader and the application lie in the image, code and
/// data lie in the application, the boot loader ends within the IMEM when it is placed at its
/// offset in the 256-byte blocks its header states, and the data fits below the argument block at
/// the end of the DMEM. `hwcfg` is the PMU's `0x108`.
fn gp100_pmu_loader(layout: &[u8], image_bytes: u32, hwcfg: u32) -> Result<Loader, Error> {
    let loader = Loader::parse(layout)?;
    let within = |offset: u32, size: u32, limit: u32| {
        offset.checked_add(size).is_some_and(|end| end <= limit)
    };
    let fits = loader.bootloader_size != 0
        && loader.bootloader_size <= image_bytes
        && loader
            .bootloader_size
            .checked_next_multiple_of(256)
            .is_some_and(|bytes| within(loader.bootloader_imem_offset, bytes, imem_bytes(hwcfg)))
        && loader.app_size != 0
        && within(loader.app_start, loader.app_size, image_bytes)
        && within(loader.code_offset, loader.code_size, loader.app_size)
        && within(loader.data_offset, loader.data_size, loader.app_size)
        && within(
            loader.data_size,
            gv100::PMU_ARGUMENT_BYTES,
            dmem_bytes(hwcfg),
        );
    if !fits {
        return Err(Error::Layout(GP100_RECORDS.pmu.layout));
    }
    Ok(loader)
}

/// The GP100 image with the clients GPCCS, FECS and PMU, from the 580.178.04 records of
/// `gp100.fw`. Unlike GV100 and GP104 the PMU owns the bootstrap, and NVDEC and SEC2 are left
/// out: they are not needed to start graphics. All three clients are required, so a missing
/// signature is an error and never a smaller image.
#[inline(never)]
pub fn compose_gp100_into(
    pack: &Pack<'_>,
    inputs: &Gp100Inputs,
    workspace: &mut Workspace,
    scratch: &mut [u8],
    output: &mut [u8],
    composed: &mut Composed,
) -> Result<(), Error> {
    if scratch.len() < gp100_scratch_bytes(pack)? {
        return Err(Error::Scratch);
    }
    // The layout first: its fields are copied out of the scratch.
    let pmu_loader = gp100_pmu_loader(
        small(pack, GP100_RECORDS.pmu.layout, scratch, workspace)?,
        record(pack, GP100_RECORDS.pmu.image)?.header.decoded_size,
        inputs.pmu_hwcfg,
    )?;
    let mut fecs = None;
    let mut gpccs = None;
    decode_and_plan(
        pack,
        &GP100_RECORDS,
        scratch,
        workspace,
        &mut fecs,
        &mut gpccs,
    )?;
    let (Some(fecs), Some(gpccs)) = (fecs.as_ref(), gpccs.as_ref()) else {
        return Err(Error::Clients);
    };
    compose_gp100_clients(
        pack,
        inputs,
        pmu_loader,
        [gpccs, fecs],
        workspace,
        output,
        composed,
    )
}

/// The client stage of `compose_gp100_into`, in a stack frame of its own.
#[inline(never)]
fn compose_gp100_clients(
    pack: &Pack<'_>,
    inputs: &Gp100Inputs,
    pmu_loader: Loader,
    [gpccs, fecs]: [&Plan<'_>; 2],
    workspace: &mut Workspace,
    output: &mut [u8],
    composed: &mut Composed,
) -> Result<(), Error> {
    let pmu_records = &GP100_RECORDS.pmu;
    let pmu_image = record(pack, pmu_records.image)?;
    let pmu_arguments = dmem_bytes(inputs.pmu_hwcfg)
        .checked_sub(gv100::PMU_ARGUMENT_BYTES)
        .ok_or(Error::Layout(pmu_records.layout))?;
    let mut gpccs = Client {
        entry: Entry::from_plan(gpccs, GP100_GRAPHICS),
        image: Image::Assembled(gpccs),
        dma_context: 0,
        arguments: None,
        required: true,
    };
    let mut fecs = Client {
        entry: Entry::from_plan(fecs, GP100_GRAPHICS),
        image: Image::Assembled(fecs),
        dma_context: 0,
        arguments: None,
        required: true,
    };
    let mut pmu = Client {
        entry: Entry::from_loader(
            signature(pack, pmu_records.signature, FALCON_PMU)?,
            pmu_loader,
            pmu_image.header.decoded_size,
            GP100_PMU,
        ),
        image: Image::Packed(pmu_image),
        dma_context: 0,
        arguments: Some(pmu_arguments),
        required: true,
    };
    compose_into(
        &mut [&mut gpccs, &mut fecs, &mut pmu],
        inputs.region_base,
        inputs.pmu_debug_word & 0x10_0000 != 0,
        workspace,
        output,
        composed,
    )
}

#[cfg(test)]
#[path = "wpr_blob_tests.rs"]
pub(crate) mod tests;
