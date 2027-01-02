//! GV100 OBJACR InitLocked and Load: the region allocations, the write of the
//! composed region image, the copy to the shadow, and the run of the HS ACR
//! image on SEC2 with the checks that follow it.
//!
//! Original call chain (chip HAL 0x23, bound by _nv005947rm and _nv005876rm):
//!
//! * InitLocked _nv016955rm: _nv016940rm (requests into region records),
//!   OBJACR+120 _nv016953rm (primary, shadow and backup descriptors),
//!   _nv016937rm (a sub-descriptor per request); on failure the class
//!   StateDestroy body _nv016954rm.
//! * Load _nv016956rm: the PMU function at +2f8 (_nv052412rm), OBJACR+180
//!   (_nv016923rm), the bootstrap OBJACR+128 (_nv016931rm), _nv016973rm.
//! * _nv016931rm: the image writer _nv043215rm, _nv016747rm, the HS runner
//!   _nv016741rm with type 1, the region check _nv016974rm (OBJACR+150
//!   _nv016745rm), MemorySystem+1058 (_nv046002rm, a constant zero).
//! * _nv016741rm: image preparation _nv016905rm (bundle of OBJACR+1f0,
//!   _nv016889rm), signature placement _nv016965rm, the region descriptor and
//!   shadow copy OBJACR+110 (_nv016753rm, whose status the runner discards),
//!   the image upload, Falcon+248 (_nv028470rm), the status check OBJACR+158
//!   (_nv016730rm).
//! * _nv028470rm: boot loader records Falcon+250 (_nv028502rm), OBJMC+198
//!   (_nv043581rm), the reset _nv028467rm three times (the SEC2 interface
//!   function at +c8 reaches _nv055882rm), _nv028746rm, the address space
//!   Falcon+260 (_nv028420rm, instance block Falcon+98 _nv028536rm), the
//!   mapping Falcon+270 (_nv028379rm), the bind Falcon+a8 (_nv028759rm with
//!   _nv013358rm), the descriptor to DMEM (_nv028457rm), the boot loader to
//!   IMEM (_nv028523rm), the start Falcon+1c8 (_nv028764rm) and the wait
//!   Falcon+268 (_nv028781rm, _nv028782rm) with its teardown (Falcon+278
//!   _nv028770rm, Falcon+a0 _nv028537rm).
//!
//! Every function here is compared with those instructions by
//! `tools/check_gpu_acr_load_binary.py` (reports/gpu-acr-load-validation.json).
//!
//! Declared deviation from the traced first open: the traced driver copies
//! the region to its shadow with a copy-engine channel. `_nv016753rm` has a
//! CPU-mapping branch, taken when OBJACR+385 is clear; the constructor
//! _nv016731rm stores bit 0 of the registry value RMAcrUseCeForShadowCopy
//! there. Only that branch is implemented; `Properties::copy_engine` set
//! returns `Unsupported`.
//!
//! Other original branches that return `Unsupported` instead of being
//! guessed: more than one registered request or region, a primary region in
//! system memory at Load, an image type other than 1 (OBJACR+37f clear, +388
//! set or a guest device), OBJACR+38e/+38f (a second image), and an MC engine
//! index `nvdec_hs_run` does not map.
//!
//! The PMU function at +2f8 (_nv052412rm), which Load calls first, is
//! reproduced with its branch into PMU+2f0 (_nv052403rm): a PMU that is not
//! halted while field 15:12 of scratch register 6 reads 1 is asked to stop
//! through bit 9 of scratch register 1 and given 10 ms to halt (the wait
//! _nv052260rm of the PMU+a00 object). Load only logs a status of that step
//! and goes on (`pmu_slot_2f8`).
//!
//! Memory and address-space services are the caller's (`Services`): this
//! module fixes their order, arguments and the bytes passed, not how a
//! descriptor is placed or mapped. `acr_load_bar2` implements them on BAR0
//! and BAR2 for a GV100 as the physical trace shows them.
use super::{
    acr_wpr_region,
    bar0_poll::read32_checked,
    clock_gating, falcon_dmem, falcon_imem,
    firmware_pack::Pack,
    firmware_signature,
    firmware_unpack::Workspace,
    nvdec_hs_run::{self as flcn, Falcon, GpuFlags},
    registers::RegisterIo,
    wpr_blob::{self, Composed, Gv100Inputs},
};
use nv_rs_abi::NvStatus;

pub const SEC2_BASE: u32 = 0x8_7000;
pub const SEC2_BASE2: u32 = 0x8_7600;
/// Engine descriptor at Falcon+5ec of the SEC2 Falcon (_nv055607rm).
pub const SEC2_ENGINE: u32 = 0x28c4_0800;
pub const PMU_BASE: u32 = 0x10_a000;
/// Bundle of OBJACR+1f0 (_nv016889rm): the HS image of type 1.
pub const BUNDLE_HS: u32 = 0x114_30c8;
/// Bundle of OBJSEC2+3a0 (_nv055663rm): the HS boot loader.
pub const BUNDLE_BOOT_LOADER: u32 = 0x114_01d8;
/// Owner tags stored at +a0 of a descriptor before its allocation.
pub const TAG_PRIMARY: u32 = 0x16;
pub const TAG_SHADOW: u32 = 0x17;
pub const TAG_BACKUP: u32 = 0x18;
pub const TAG_INSTANCE: u32 = 0x7b;
pub const TAG_HS_IMAGE: u32 = 0x82;
/// Address spaces of a descriptor.
pub const SPACE_SYSTEM: u32 = 1;
pub const SPACE_FRAMEBUFFER: u32 = 2;
/// Flags of the image writer's mapping (_nv044028rm, _nv044029rm).
pub const TRANSFER_FLAGS: u32 = 0x16;
/// `_nv016753rm` CE shadow-copy flag passed to `_nv044027rm` (`memmgrMemCopy`).
pub const TRANSFER_FLAGS_USE_CE: u32 = 0x40;
/// Flags of the unmap that removes the mapping (_nv043773rm).
pub const UNMAP_RELEASE: u32 = 0x10;
/// Falcon address space of _nv028420rm: class 0x90f1 from 0x1000 to
/// 0x20000fff with flags 0x4000000.
pub const FALCON_VA_START: u64 = 0x1000;
pub const FALCON_VA_LIMIT: u64 = 0x2000_0fff;
pub const FALCON_VA_FLAGS: u64 = 0x400_0000;
/// Mapping flag _nv028379rm passes when the descriptor's page size is unset.
pub const FALCON_MAP_FLAGS: u64 = 0x10;
/// Line _nv013358rm passes to _nv059505rm.
pub const BIND_CHECK_LINE: u32 = 0x2a5;
pub const REGION_ALIGNMENT: u32 = 0x2_0000;
/// OBJACR+148, _nv016916rm.
pub const REGION_COUNT: u32 = acr_wpr_region::REGIONS;
/// MemorySystem+ed0, _nv044821rm.
pub const STORE_GUARD: u64 = 0x200_0000;
/// Statuses the original returns on the modelled paths.
pub const NO_MEMORY: NvStatus = NvStatus(0x1a);
pub const GENERIC: NvStatus = NvStatus(0xffff);
const IRQSCLR: u32 = 0x04;
const IRQSTAT: u32 = 0x08;
const MAILBOX1: u32 = 0x44;
const INSTANCE: u32 = 0x54;
const CTXACK: u32 = 0x58;
const DEBUG1: u32 = 0x90;
const REG_A4: u32 = 0xa4;
const REG_DC: u32 = 0xdc;
const HWCFG: u32 = 0x108;
const ENGINE_RESET: u32 = 0x3c0;
const PMC_DEVICE: u32 = 0x80;
const PMC_20C: u32 = 0x20c;
const LTC_COUNT: u32 = 0x12_006c;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// A provider could not execute.
    Provider(NvStatus),
    /// An original branch this module does not implement.
    Unsupported(Unsupported),
    /// A caller buffer is too small.
    Buffer,
    /// A record or the composed image contradicts what the original reads.
    Layout,
    /// A register read during the image write differs from the value the
    /// image was composed with.
    Changed(u32),
    Falcon(flcn::Error),
    Signature(firmware_signature::Error),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsupported {
    CopyEngine,
    Requests,
    SystemPrimary,
    ImageType,
    SecondImage,
    GuestDevice,
    Preamble,
}
impl From<NvStatus> for Error {
    fn from(status: NvStatus) -> Self {
        Self::Provider(status)
    }
}
impl From<flcn::Error> for Error {
    fn from(error: flcn::Error) -> Self {
        match error {
            flcn::Error::Provider(status) => Self::Provider(status),
            other => Self::Falcon(other),
        }
    }
}

/// Arguments of the descriptor creation _nv043694rm after the GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DescriptorRequest {
    pub bytes: u64,
    pub alignment: u32,
    pub contiguous: bool,
    pub space: u32,
    pub cache: u32,
    pub flags: u64,
}

/// Services of other objects. An outer `Err` is a provider that could not
/// execute; an inner status or `false` is what the original function
/// returned.
pub trait Services: flcn::Io {
    type Descriptor: Copy;
    /// _nv043694rm.
    fn descriptor_create(
        &mut self,
        request: DescriptorRequest,
    ) -> Result<Result<Self::Descriptor, NvStatus>, NvStatus>;
    /// _nv043691rm after `tag` is stored at +a0: the framebuffer address.
    fn descriptor_allocate(
        &mut self,
        descriptor: Self::Descriptor,
        tag: u32,
    ) -> Result<Result<u64, NvStatus>, NvStatus>;
    /// _nv043704rm.
    fn descriptor_free(&mut self, descriptor: Self::Descriptor) -> Result<(), NvStatus>;
    /// _nv043699rm.
    fn descriptor_destroy(&mut self, descriptor: Self::Descriptor) -> Result<(), NvStatus>;
    /// _nv043739rm(gpu, descriptor, flags): false for a null mapping.
    fn map(&mut self, descriptor: Self::Descriptor, flags: u32) -> Result<bool, NvStatus>;
    /// _nv043773rm(gpu, descriptor, flags).
    fn unmap(&mut self, descriptor: Self::Descriptor, flags: u32) -> Result<(), NvStatus>;
    /// _nv044028rm(memory manager, descriptor, flags).
    fn transfer_begin(
        &mut self,
        descriptor: Self::Descriptor,
        flags: u32,
    ) -> Result<bool, NvStatus>;
    /// _nv044029rm.
    fn transfer_end(&mut self, descriptor: Self::Descriptor, flags: u32) -> Result<(), NvStatus>;
    /// A byte copy (os_mem_copy) into the current mapping of `descriptor`.
    fn copy_to(
        &mut self,
        descriptor: Self::Descriptor,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), NvStatus>;
    /// 32-bit stores of `bytes` (a multiple of four) into the mapping.
    fn store_words(
        &mut self,
        descriptor: Self::Descriptor,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), NvStatus>;
    /// A byte copy out of the mapping.
    fn copy_from(
        &mut self,
        descriptor: Self::Descriptor,
        offset: u64,
        bytes: &mut [u8],
    ) -> Result<(), NvStatus>;
    /// _nv044030rm(memory manager, descriptor, value, 0): fill all of it.
    fn fill(&mut self, descriptor: Self::Descriptor, value: u8) -> Result<NvStatus, NvStatus>;
    /// _nv049632rm(GPU+9d8, mapping, bytes), used when GPU+91c is set.
    fn os_flush(&mut self, descriptor: Self::Descriptor, bytes: u64) -> Result<(), NvStatus>;
    /// _nv052687rm(bytes) for the copy buffer: whether memory was returned.
    /// The bytes themselves are the caller's `shadow_buffer`.
    fn copy_buffer(&mut self, bytes: u64) -> Result<bool, NvStatus>;
    /// The KernelBus function at +4c8.
    fn bus_flush(&mut self) -> Result<(), NvStatus>;
    /// _nv060601rm(…, 0x90f1, 0, gpu mask, start, limit, 0, 0, 0, flags, …).
    fn address_space_create(
        &mut self,
        start: u64,
        limit: u64,
        flags: u64,
    ) -> Result<NvStatus, NvStatus>;
    /// The address space's function at +e0.
    fn address_space_pin(&mut self) -> Result<NvStatus, NvStatus>;
    /// _nv040832rm(KernelGmmu, instance block, address space, 0xffffffff, …).
    fn instance_block_init(&mut self, instance: Self::Descriptor) -> Result<NvStatus, NvStatus>;
    /// MemoryManager+358 (gpu, memory manager, descriptor, space+50, 1).
    fn page_size(&mut self, descriptor: Self::Descriptor) -> Result<NvStatus, NvStatus>;
    /// _nv026096rm(gpu, GPU+1fb0, space, descriptor, &va, flags, 0, 0, -1).
    fn address_space_map(
        &mut self,
        descriptor: Self::Descriptor,
        flags: u64,
    ) -> Result<Result<u64, NvStatus>, NvStatus>;
    /// _nv026107rm(gpu, GPU+1fb0, space, va, descriptor, 0).
    fn address_space_unmap(
        &mut self,
        address: u64,
        descriptor: Self::Descriptor,
    ) -> Result<(), NvStatus>;
    /// The address space's function at +e8.
    fn address_space_unpin(&mut self) -> Result<(), NvStatus>;
    /// _nv060602rm.
    fn address_space_destroy(&mut self) -> Result<(), NvStatus>;
    /// The function at +100 of the GPU+1e70 object with arguments (0, 0),
    /// called when that object's byte +108 is set. Its result is only logged.
    fn gpu_1e70_slot_100(&mut self) -> Result<bool, NvStatus>;
    /// The function at +178 of the object at +11b8 of the GPU+22c8 object,
    /// called when that object's byte +234 is set.
    fn lpwr_slot_178(&mut self) -> Result<(), NvStatus>;
    /// The function at +238 of the GPU+20c8 object.
    fn vbios_slot_238(&mut self, argument: u32) -> Result<u32, NvStatus>;
    /// The function at +240 of the GPU+20c8 object (gpu, object, index,
    /// value): on a GV100 a store to scratch register `index`.
    fn vbios_slot_240(&mut self, index: u32, value: u32) -> Result<(), NvStatus>;
    /// The PMU class function at vtable +508 with argument 1, called when a
    /// wait for the PMU ends by time (the Falcon debug capture).
    fn pmu_slot_508(&mut self) -> Result<(), NvStatus>;
    /// The log call Load makes with a nonzero status of the PMU function at
    /// +2f8. Load continues whatever the status is.
    fn pmu_slot_2f8_status(&mut self, status: NvStatus) -> Result<(), NvStatus>;
    /// _nv031156rm(gpu, 0, 0), called by OBJACR+150.
    fn gpu_check(&mut self) -> Result<NvStatus, NvStatus>;
    /// `_nv016753rm` copy-engine-assisted WPR primary-to-shadow copy (`OBJACR+0x385` /
    /// `RMAcrUseCeForShadowCopy`): `_nv019039rm` acquire CE context -> `_nv019032rm` setup ->
    /// `_nv044027rm` `memmgrMemCopy(dst, src, bytes, TRANSFER_FLAGS_USE_CE)` ->
    /// `_nv019035rm` release CE context.
    fn copy_region_ce(
        &mut self,
        _dst: Self::Descriptor,
        _src: Self::Descriptor,
        _bytes: u64,
        _flags: u32,
    ) -> Result<NvStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

/// The one request OBJLSFM registers (_nv016949rm): id 1, the image size,
/// alignment 0x20000 and the two mask words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub id: u32,
    pub bytes: u32,
    pub alignment: u32,
    /// Words 3 and 4 of the request: the region's read and write masks.
    pub masks: [u32; 2],
    /// Byte 5: set, the request gets no sub-descriptor.
    pub external: bool,
}
impl Request {
    pub fn from_image(composed: &Composed) -> Self {
        Self {
            id: 1,
            bytes: composed.total_bytes,
            alignment: composed.request.alignment,
            masks: composed.request.attributes,
            external: false,
        }
    }
}

/// OBJACR property bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Properties {
    /// +385: copy to the shadow with the copy engine.
    pub copy_engine: bool,
    /// +386: a shadow allocation exists.
    pub shadow: bool,
    /// +392: the primary region is in system memory.
    pub system_primary: bool,
    /// +529, registry RmSwapAcrRegions: a third allocation takes the
    /// primary's place.
    pub backup: bool,
}
impl Properties {
    /// The GV100 values of _nv005809rm with the registry value
    /// RMAcrUseCeForShadowCopy = 0 applied.
    pub const GV100_CPU_COPY: Self = Self {
        copy_engine: false,
        shadow: true,
        system_primary: false,
        backup: false,
    };
}

/// Region record 1 after InitLocked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Regions<D> {
    /// +18 of the record and its address.
    pub primary: (D, u64),
    /// +20.
    pub shadow: Option<(D, u64)>,
    /// +28: with `Properties::backup`, the first allocation.
    pub backup: Option<(D, u64)>,
    /// +8, +c.
    pub bytes: u32,
    pub alignment: u32,
    /// +0, +4.
    pub masks: [u32; 2],
    /// +10: bit `id` of the request.
    pub clients: u32,
    /// Id of the request and whether it has a sub-descriptor at offset 0.
    pub request_id: u32,
    pub request_mapped: bool,
}

/// The executed result of InitLocked: no region without a request.
pub type InitResult<D> = Result<Option<Regions<D>>, NvStatus>;

/// The request the original heap sees for a framebuffer descriptor of this
/// module: none of them sets the descriptor's page size, so
/// `mmu::placement` chooses it from the size.
pub fn placement_request(request: DescriptorRequest) -> crate::mmu::placement::Request {
    crate::mmu::placement::Request {
        size: request.bytes,
        alignment: u64::from(request.alignment.max(1)),
        small_pages: false,
    }
}

/// _nv016949rm: the size a request is registered with.
pub fn registered_bytes(request: Request, properties: Properties) -> (u32, u32) {
    let alignment = if properties.system_primary {
        request.alignment
    } else {
        REGION_ALIGNMENT
    };
    (
        request.bytes.wrapping_add(alignment).wrapping_sub(1) & alignment.wrapping_neg(),
        alignment,
    )
}

pub(super) fn release<S: Services>(
    io: &mut S,
    descriptor: Option<S::Descriptor>,
) -> Result<(), Error> {
    if let Some(descriptor) = descriptor {
        io.descriptor_free(descriptor)?;
        io.descriptor_destroy(descriptor)?;
    }
    Ok(())
}

/// OBJACR InitLocked, _nv016955rm, for at most one registered request.
/// `Ok(Ok(None))`: nothing was registered, no region exists.
pub fn init_locked<S: Services>(
    io: &mut S,
    request: Option<Request>,
    properties: Properties,
) -> Result<InitResult<S::Descriptor>, Error> {
    let Some(request) = request else {
        return Ok(Ok(None));
    };
    let (bytes, alignment) = registered_bytes(request, properties);
    if alignment == 0 {
        return Err(Error::Unsupported(Unsupported::Requests));
    }
    // _nv016953rm rounds the record's size again.
    let bytes = bytes.wrapping_add(alignment).wrapping_sub(1) & alignment.wrapping_neg();
    let mut slots: [Option<(S::Descriptor, u64)>; 3] = [None; 3];
    let mut created: [Option<S::Descriptor>; 3] = [None; 3];
    let mut failure = None;
    for (index, tag) in [TAG_PRIMARY, TAG_SHADOW, TAG_BACKUP]
        .into_iter()
        .enumerate()
    {
        if index == 1 && !properties.shadow || index == 2 && !properties.backup {
            continue;
        }
        let space = if index == 0 && properties.system_primary {
            SPACE_SYSTEM
        } else {
            SPACE_FRAMEBUFFER
        };
        let descriptor = match io.descriptor_create(DescriptorRequest {
            bytes: u64::from(bytes),
            alignment,
            contiguous: true,
            space,
            cache: 1,
            flags: 4,
        })? {
            Ok(descriptor) => descriptor,
            Err(status) => {
                failure = Some(status);
                break;
            }
        };
        created[index] = Some(descriptor);
        match io.descriptor_allocate(descriptor, tag)? {
            Ok(address) => slots[index] = Some((descriptor, address)),
            Err(status) => {
                failure = Some(status);
                break;
            }
        }
    }
    if let Some(status) = failure {
        for descriptor in created {
            release(io, descriptor)?;
        }
        return Ok(Err(status));
    }
    if properties.backup {
        slots.swap(0, 2);
    }
    let primary = slots[0].ok_or(Error::Layout)?;
    Ok(Ok(Some(Regions {
        primary,
        shadow: slots[1],
        backup: slots[2],
        bytes,
        alignment,
        masks: request.masks,
        clients: 1u32.wrapping_shl(request.id),
        request_id: request.id,
        // A size that wrapped to zero gets no sub-descriptor either.
        request_mapped: !request.external && bytes != 0,
    })))
}

/// _nv043197rm reads 0x10ac08 once per registered Falcon through the match.
/// GV100 registers FECS, GPCCS, optional NVDEC, PMU, then SEC2.
fn lookups(falcon_id: u32, nvdec_registered: bool) -> Option<u32> {
    Some(match falcon_id {
        wpr_blob::FALCON_FECS => 1,
        wpr_blob::FALCON_GPCCS => 2,
        wpr_blob::FALCON_NVDEC if nvdec_registered => 3,
        wpr_blob::FALCON_PMU => 3 + u32::from(nvdec_registered),
        wpr_blob::FALCON_SEC2 => 4 + u32::from(nvdec_registered),
        _ => return None,
    })
}

/// The image writer _nv043215rm for the image `wpr_blob::compose_gv100`
/// produced with `used`: per client the 24-byte header, the 240-byte LSB
/// header, the lookup reads, the boot descriptor and the image, then the
/// terminator. The inner status is 0x1a when the mapping fails.
pub fn write_region_image<S: Services>(
    io: &mut S,
    region: S::Descriptor,
    image: &[u8],
    composed: &Composed,
    used: &Gv100Inputs,
) -> Result<NvStatus, Error> {
    let part = |offset: u32, bytes: u32| {
        image
            .get(offset as usize..)
            .and_then(|rest| rest.get(..bytes as usize))
            .ok_or(Error::Layout)
    };
    if !io.transfer_begin(region, TRANSFER_FLAGS)? {
        return Ok(NO_MEMORY);
    }
    let result = (|| -> Result<NvStatus, Error> {
        let mut count = 0u32;
        for placed in composed.clients.iter().take(composed.count) {
            let placed = placed.as_ref().ok_or(Error::Layout)?;
            let header = count * wpr_blob::WPR_HEADER_BYTES as u32;
            io.copy_to(
                region,
                u64::from(header),
                part(header, wpr_blob::WPR_HEADER_BYTES as u32)?,
            )?;
            let lsb = placed.placement.lsb_offset;
            io.copy_to(
                region,
                u64::from(lsb),
                part(lsb, wpr_blob::LSB_HEADER_BYTES as u32)?,
            )?;
            let lookups =
                lookups(placed.falcon_id, used.nvdec_select_word.is_some()).ok_or(Error::Layout)?;
            for _ in 0..lookups {
                let value = read32_checked(io, flcn::REG_10AC08)?;
                if (value ^ used.pmu_debug_word) >> 20 & 1 != 0 {
                    return Err(Error::Changed(flcn::REG_10AC08));
                }
            }
            // The argument address of the boot descriptor needs the DMEM size.
            let (register, expected) = match placed.falcon_id {
                wpr_blob::FALCON_PMU => (PMU_BASE + HWCFG, Some(used.pmu_hwcfg)),
                wpr_blob::FALCON_SEC2 => (SEC2_BASE + HWCFG, Some(used.sec2_hwcfg)),
                _ => (0, None),
            };
            if let Some(expected) = expected {
                if wpr_blob::dmem_bytes(read32_checked(io, register)?)
                    != wpr_blob::dmem_bytes(expected)
                {
                    return Err(Error::Changed(register));
                }
            }
            if placed.boot_descriptor {
                let offset = placed.placement.bootloader_data_offset;
                io.copy_to(
                    region,
                    u64::from(offset),
                    part(offset, wpr_blob::BOOT_DESCRIPTOR_BYTES as u32)?,
                )?;
            }
            io.gpu_section(true)?;
            let offset = placed.placement.image_offset;
            let written = part(offset, placed.image_bytes & !3)
                .and_then(|bytes| Ok(io.store_words(region, u64::from(offset), bytes)?));
            let section_ended = io.gpu_section(false);
            written?;
            section_ended?;
            count += 1;
        }
        let terminator = count * wpr_blob::WPR_HEADER_BYTES as u32;
        io.store_words(region, u64::from(terminator), part(terminator, 4)?)?;
        Ok(NvStatus::OK)
    })();
    let ended = io.transfer_end(region, TRANSFER_FLAGS);
    let status = result?;
    ended?;
    Ok(status)
}

/// SEC2 state bytes of the Falcon object beyond `nvdec_hs_run::Falcon`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sec2State {
    pub byte_3aa: bool,
    /// Set from the start until the wait saw the halt.
    pub byte_3b1: bool,
    /// Set: the bind does not wait for the context switch.
    pub byte_3b5: bool,
    /// The address space exists.
    pub byte_628: bool,
}

/// The SEC2 Falcon of a GV100 as _nv021629rm and _nv055607rm leave it.
pub const fn gv100_sec2(gpu_de0: u32) -> Falcon {
    let mut falcon = Falcon::gv100_nvdec(gpu_de0);
    falcon.base = SEC2_BASE;
    falcon.base2 = SEC2_BASE2;
    falcon.engine = SEC2_ENGINE;
    falcon
}

/// What the HS run reads from objects this module does not own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunInputs {
    pub properties: Properties,
    pub gpu: GpuFlags,
    /// GPU+1ea0 is set.
    pub mc_present: bool,
    /// GPU+91c: flush each region through a CPU mapping first.
    pub gpu_91c: bool,
    /// GPU+997, read by OBJMC+198.
    pub gpu_997: bool,
    /// Byte +108 of the GPU+1e70 object.
    pub gpu_1e70_108: bool,
    /// Byte +234 of the GPU+22c8 object, with its child at +11b8 present.
    pub lpwr_234: bool,
    /// Address space of the instance block after _nv043742rm applied bits
    /// 23:22 of GPU+5308 ("falcon instance"): 2 on the traced V100.
    pub instance_space: u32,
    /// Bytes 4 to 15 of the boot descriptor. The original builds the
    /// descriptor on its stack and never stores these twelve bytes; the
    /// traced driver wrote 0, 0x482c0008, 0xffff8c8f. Zero is what a
    /// caller without a reason to do otherwise passes.
    pub stale: [u32; 3],
    /// Largest number of 32-bit words one IMEM transfer may write.
    pub max_imem_words: u32,
}

/// The image descriptor _nv016905rm fills, after the signature is placed.
struct HsImage<'a> {
    bytes: u32,
    image: &'a mut [u8],
    layout: flcn::Layout,
}

/// With bit 20 of 0x10ac08 clear the original places the tag 0x3d record,
/// with it set the tag 0x39 record (compared by execution for both).
pub(super) const HS_TAGS: flcn::SignatureTags = flcn::SignatureTags {
    location: 0x3b,
    index: 0x3a,
    debug: 0x39,
    production: 0x3d,
};

/// _nv016905rm for type 1 and _nv016965rm. Both read 0x10ac08.
fn prepare_image<'a, S: Services>(
    io: &mut S,
    pack: &Pack<'_>,
    workspace: &mut Workspace,
    scratch: &'a mut [u8],
) -> Result<Result<HsImage<'a>, NvStatus>, Error> {
    let debug = read32_checked(io, flcn::REG_10AC08)? >> 20 & 1 != 0;
    let bytes = flcn::image_tags(pack, BUNDLE_HS, debug)
        .and_then(|tags| flcn::tagged(pack, BUNDLE_HS, tags.0))
        .map(|record| record.header.decoded_size)
        .ok_or(Error::Layout)?;
    let prepared = match flcn::prepare_tagged(
        pack, BUNDLE_HS, BUNDLE_HS, debug, HS_TAGS, workspace, scratch,
    )? {
        Ok(prepared) => prepared,
        Err(status) => return Ok(Err(status)),
    };
    let debug_fuse = read32_checked(io, flcn::REG_10AC08)? >> 20 & 1 != 0;
    firmware_signature::apply(
        prepared.image,
        &prepared.production_signature[..prepared.signature_bytes as usize],
        &prepared.debug_signature[..prepared.signature_bytes as usize],
        firmware_signature::Policy {
            debug_fuse,
            signature_version: 0,
            maximum_version: prepared.versions[0],
            signature_count: prepared.signature_count,
            signature_bytes: prepared.signature_bytes,
            patch_location: prepared.patch_location,
            patch_index: prepared.patch_index,
        },
    )
    .map_err(Error::Signature)?;
    Ok(Ok(HsImage {
        bytes,
        image: prepared.image,
        layout: prepared.layout,
    }))
}

pub(super) fn put(target: &mut [u8], offset: usize, value: u32) {
    crate::le::idx::put_u32_opaque(target, offset, value);
}

/// OBJACR+110, _nv016753rm on its CPU branch, for the one region: fills
/// the region fields of the 0x78-byte descriptor inside the image and copies
/// the primary to the shadow. The runner discards the status.
fn gather<S: Services>(
    io: &mut S,
    regions: &Regions<S::Descriptor>,
    properties: Properties,
    descriptor: &mut [u8],
    buffer: &mut [u8],
) -> Result<NvStatus, Error> {
    put(descriptor, 0x1c, REGION_COUNT);
    let (primary, start) = regions.primary;
    let end = start.wrapping_add(u64::from(regions.bytes));
    for (word, value) in [
        (start >> 8) as u32,
        (end >> 8) as u32,
        1,
        regions.masks[0],
        regions.masks[1],
        regions.clients,
    ]
    .into_iter()
    .enumerate()
    {
        put(descriptor, 0x20 + word * 4, value);
    }
    if !properties.shadow {
        put(descriptor, 0x38, 0);
    } else {
        let Some((shadow, address)) = regions.shadow else {
            return Ok(NvStatus(0x16));
        };
        put(descriptor, 0x38, (address >> 8) as u32);
        let bytes = u64::from(regions.bytes);
        if properties.copy_engine {
            let ce_status = io.copy_region_ce(shadow, primary, bytes, TRANSFER_FLAGS_USE_CE)?;
            if ce_status != NvStatus::OK {
                return Ok(ce_status);
            }
        } else {
            if !io.copy_buffer(bytes)? {
                return Ok(NO_MEMORY);
            }
            let buffer = buffer.get_mut(..bytes as usize).ok_or(Error::Buffer)?;
            io.gpu_section(true)?;
            for (index, descriptor) in [primary, shadow].into_iter().enumerate() {
                if !io.map(descriptor, 0)? {
                    io.gpu_section(false)?;
                    return Ok(NO_MEMORY);
                }
                if index == 0 {
                    io.copy_from(descriptor, 0, buffer)?;
                } else {
                    io.copy_to(descriptor, 0, buffer)?;
                }
                io.unmap(descriptor, UNMAP_RELEASE)?;
            }
            io.gpu_section(false)?;
        }
    }
    // OBJACR+368 (_nv016963rm) is a constant zero; _nv016932rm then looks
    // the request with id 1 up.
    put(descriptor, 0x10, 0);
    put(descriptor, 0x14, 0);
    if regions.request_id == 1 {
        put(descriptor, 0x10, 1);
    }
    Ok(NvStatus::OK)
}

struct Sec2Engine;
impl<S: Services> flcn::Engine<S> for Sec2Engine {
    /// _nv055882rm: the reset register pulse of OBJSEC2+268, then Falcon+1a0.
    fn slot_c8(
        &mut self,
        io: &mut S,
        falcon: &Falcon,
        inputs: &flcn::Inputs,
    ) -> Result<(), flcn::Error> {
        let value = flcn::rd(io, falcon, ENGINE_RESET)?;
        flcn::wr(io, falcon, ENGINE_RESET, value | 1)?;
        let value = flcn::rd(io, falcon, ENGINE_RESET)?;
        flcn::wr(io, falcon, ENGINE_RESET, value & !1)?;
        flcn::scrub_wait(io, falcon, inputs.gpu)
    }
    /// _nv028827rm is empty.
    fn slot_68(&mut self, _: &mut S, _: &flcn::Inputs) -> Result<(), flcn::Error> {
        Ok(())
    }
}

/// _nv013358rm(gpu, falcon, mode): mode 5 waits for the context request,
/// mode 0 for its end.
fn bind_wait<S: Services>(io: &mut S, falcon: &Falcon, request: bool) -> Result<NvStatus, Error> {
    let mut timeout = io.timeout_start(0, 0)?;
    loop {
        let done = if request {
            let pending = flcn::rd(io, falcon, IRQSTAT)? >> 3 & 1 != 0;
            let state = flcn::rd(io, falcon, REG_DC)? >> 12 & 7;
            pending && state == 5
        } else {
            flcn::rd(io, falcon, REG_DC)? & 0x7000 == 0
        };
        let status = io.timeout_check(&mut timeout, BIND_CHECK_LINE)?;
        if status == flcn::TIMEOUT {
            // Read for the diagnostic.
            flcn::rd(io, falcon, REG_A4)?;
            flcn::rd(io, falcon, IRQSTAT)?;
            flcn::rd(io, falcon, REG_DC)?;
            return Ok(status);
        }
        if done {
            if request {
                let value = flcn::rd(io, falcon, IRQSCLR)?;
                flcn::wr(io, falcon, IRQSCLR, value | 8)?;
            }
            return Ok(status);
        }
    }
}

/// Falcon+a8, _nv028759rm(gpu, falcon, index).
fn bind<S: Services>(
    io: &mut S,
    falcon: &Falcon,
    state: &Sec2State,
    instance: u64,
    space: u32,
    index: u32,
) -> Result<(), Error> {
    let value = flcn::rd(io, falcon, flcn::ITFEN)?;
    flcn::wr(io, falcon, flcn::ITFEN, value | 1)?;
    let register = falcon.base2.wrapping_add(index * 4);
    let value = io.read32(register)?;
    io.write32(register, value & !4)?;
    // The original tests the address space for 2 and then the address space
    // and the cache word after it together for 1. The cache word is 1 here
    // (GPU+914 clear), so every space but the framebuffer gives target 3.
    let target = if space == SPACE_FRAMEBUFFER {
        0
    } else {
        0x3000_0000
    };
    flcn::wr(
        io,
        falcon,
        INSTANCE,
        (instance >> 12) as u32 & 0x0fff_ffff | target | 0x4000_0000,
    )?;
    let value = flcn::rd(io, falcon, DEBUG1)?;
    flcn::wr(io, falcon, DEBUG1, value | 0x1_0000)?;
    let value = flcn::rd(io, falcon, REG_A4)?;
    flcn::wr(io, falcon, REG_A4, value | 8)?;
    if !state.byte_3b5 && bind_wait(io, falcon, true)? != flcn::TIMEOUT {
        let value = flcn::rd(io, falcon, CTXACK)?;
        flcn::wr(io, falcon, CTXACK, value | 2)?;
        bind_wait(io, falcon, false)?;
    }
    Ok(())
}

/// Falcon+1e0, _nv028457rm, for a Falcon with byte +621 set and word +650
/// equal to 1: the boundary of base+0x268 selects the control word. At or
/// above the boundary the original reads the control word back after every
/// data word (Falcon+200, _nv028551rm) and stops with 0x3f when bit 31 or
/// one of bits 30:29 is set. That branch is compared by execution through
/// the PMU cases of `acr_unload`; both Falcons are bound to the same bodies.
pub(super) fn dmem<S: Services>(
    io: &mut S,
    falcon: &Falcon,
    destination: u32,
    source: &[u8],
) -> Result<NvStatus, Error> {
    falcon_dmem::write(
        io,
        falcon_dmem::Port::extended(falcon.base),
        destination,
        source,
    )
    .map_err(Error::Provider)
}

pub(super) fn put_u64(target: &mut [u8], offset: usize, value: u64) {
    put(target, offset, value as u32);
    put(target, offset + 4, (value >> 32) as u32);
}

/// OBJMC+198, _nv043581rm. Compared by execution only for a 0x80 value whose
/// bits 6:4 are not all set (0x8f on the traced V100); the other branch and
/// GPU+997 follow the pseudocode.
/// stock divergence SD-5331: a PRI or bus-loss word read from PMC_DEVICE or
/// PMC_20C fails closed here instead of being used.
pub(super) fn mc_gate<S: Services>(io: &mut S, gpu_997: bool) -> Result<(), Error> {
    if (read32_checked(io, PMC_DEVICE)? ^ 0x70) & 0x70 == 0 {
        let value = read32_checked(io, PMC_20C)?;
        io.write32(PMC_20C, value | 0x2000_000c)?;
        io.delay_us(2)?;
    } else if !gpu_997 {
        io.read32(PMC_20C)?;
    }
    Ok(())
}

/// Falcon+248, _nv028470rm(gpu, falcon, descriptor, 1, 2, 1, 1, 1, image, 0).
/// `scratch` holds the two boot loader records.
#[allow(clippy::too_many_arguments)]
fn launch<S: Services>(
    io: &mut S,
    pack: &Pack<'_>,
    workspace: &mut Workspace,
    scratch: &mut [u8],
    falcon: &mut Falcon,
    state: &mut Sec2State,
    inputs: &RunInputs,
    descriptor: &mut [u8; 0x54],
    image: S::Descriptor,
) -> Result<NvStatus, Error> {
    const INDEX: u32 = 1;
    if !inputs.mc_present {
        return Ok(NvStatus::NOT_SUPPORTED);
    }
    if falcon.word_582 & 0xff != 0 {
        return Ok(NvStatus(99));
    }
    // Falcon+250, _nv028502rm.
    let metadata = flcn::tagged(pack, BUNDLE_BOOT_LOADER, 0x12).ok_or(Error::Layout)?;
    let code = flcn::tagged(pack, BUNDLE_BOOT_LOADER, 0x23).ok_or(Error::Layout)?;
    let code_bytes = code.header.decoded_size as usize;
    let (code_area, rest) = scratch
        .split_at_mut_checked(code_bytes)
        .ok_or(Error::Buffer)?;
    let small = rest
        .get_mut(..flcn::SMALL_RECORD_BYTES)
        .ok_or(Error::Buffer)?;
    let header: [u32; 4] = flcn::words(flcn::small::<16>(&metadata, workspace, small)?);
    flcn::decode(&code, code_area, code_bytes, workspace)?;
    let (entry, bytes) = (header[0], header[3]);
    if bytes & 0xff != 0 {
        return Ok(NvStatus(0x40));
    }
    if bytes as usize > code_bytes || bytes >> 2 > inputs.max_imem_words {
        return Err(Error::Buffer);
    }
    let saved = (falcon.byte_3a5, falcon.byte_3a7, state.byte_3aa);
    falcon.byte_3a7 = false;
    state.byte_3aa = false;
    falcon.byte_3a5 = true;
    if let Err(error) = mc_gate(io, inputs.gpu_997) {
        // The Falcon has not been reset yet, so restore the saved flags,
        // release the image here, and preserve the original read error;
        // callers return without a second release.
        falcon.byte_3a5 = saved.0;
        falcon.byte_3a7 = saved.1;
        state.byte_3aa = saved.2;
        let _ = release(io, Some(image));
        return Err(error);
    }
    let reset = flcn::Inputs {
        nvdec: None,
        gpu: inputs.gpu,
        clock: clock_gating::Inputs {
            gpu_22c8: None,
            gpu_6d41: false,
        },
        clock_table: clock_gating::ChipTable::Gv100,
        load_flags: 0,
        max_imem_words: inputs.max_imem_words,
        max_vpr_index_writes: 0,
    };
    for hold in [true, false, true] {
        flcn::reset_phase_with(io, falcon, &reset, hold, &mut Sec2Engine)?;
    }
    falcon.byte_3a5 = saved.0;
    flcn::interrupt_clear(io, falcon)?;
    let saved_register = flcn::rd(io, falcon, INDEX * 4)?;
    state.byte_628 = true;
    flcn::wr(io, falcon, INDEX * 4, 0)?;
    // Falcon+260, _nv028420rm, with the instance block of Falcon+98
    // (_nv028536rm, which tests neither the creation nor the allocation).
    let instance = match io.descriptor_create(DescriptorRequest {
        bytes: 0x1000,
        alignment: 0,
        contiguous: true,
        space: inputs.instance_space,
        cache: 1,
        flags: 0,
    })? {
        Ok(instance) => instance,
        Err(_) => return Err(Error::Layout),
    };
    let Ok(instance_address) = io.descriptor_allocate(instance, TAG_INSTANCE)? else {
        return Err(Error::Layout);
    };
    let mut status = io.fill(instance, 0)?;
    let mut space = false;
    if status == NvStatus::OK {
        status = io.address_space_create(FALCON_VA_START, FALCON_VA_LIMIT, FALCON_VA_FLAGS)?;
        if status == NvStatus::OK {
            space = true;
            status = io.address_space_pin()?;
            if status == NvStatus::OK {
                status = io.instance_block_init(instance)?;
            }
        }
    }
    if status != NvStatus::OK {
        return Ok(status);
    }
    // Falcon+270, _nv028379rm.
    if io.page_size(image)? != NvStatus::OK {
        return Ok(NvStatus::INVALID_ARGUMENT);
    }
    let address = match io.address_space_map(image, FALCON_MAP_FLAGS)? {
        Ok(address) => address,
        Err(status) => return Ok(status),
    };
    put_u64(descriptor, 0x24, address);
    let data = crate::le::idx::u64(descriptor, 0x40).wrapping_add(address);
    put_u64(descriptor, 0x40, data);
    if space {
        bind(
            io,
            falcon,
            state,
            instance_address,
            inputs.instance_space,
            INDEX,
        )?;
    }
    // The status of the descriptor transfer is only logged.
    dmem(io, falcon, 0, descriptor)?;
    let hardware = flcn::rd(io, falcon, HWCFG)?;
    flcn::imem(
        io,
        falcon,
        code_area,
        falcon_imem::Transfer {
            destination: (hardware & 0x1ff)
                .wrapping_sub(bytes >> 8)
                .wrapping_mul(0x100),
            bytes,
            secure: 0,
            tag: entry << 8,
            port: 0,
        },
        inputs.max_imem_words,
    )?;
    flcn::wr(io, falcon, flcn::MAILBOX0, 0xfe)?;
    flcn::wr(io, falcon, flcn::BOOTVEC, entry << 8)?;
    // Falcon+1c8, _nv028764rm.
    super::falcon_cpu::start(io, falcon.base)?;
    state.byte_3b1 = true;
    // Falcon+268, _nv028781rm: only a halt in time removes the address space.
    let status = flcn::wait_halt_for(io, falcon, 0, 0)?;
    if status == NvStatus::OK {
        flcn::wr(io, falcon, IRQSCLR, 0)?;
        io.address_space_unmap(address, image)?;
        state.byte_628 = false;
        io.address_space_unpin()?;
        io.address_space_destroy()?;
        release(io, Some(instance))?;
        state.byte_3b1 = false;
    }
    flcn::wr(io, falcon, INDEX * 4, saved_register)?;
    falcon.byte_3a7 = saved.1;
    state.byte_3aa = saved.2;
    Ok(status)
}

/// Replacement-only cleanup, not a call site of the original: the disable
/// phase of the Falcon reset `_nv028467rm(gpu, falcon, 0)` on SEC2, which is
/// the second of the three phases every launch starts with (`launch`; the
/// rows of the load oracle cover it there). With SEC2 enabled in PMC it masks
/// and clears the Falcon's interrupts, clears the engine's PMC enable bit,
/// pulses the engine reset register and waits for the memory scrub; with the
/// bit already clear it writes nothing.
///
/// The original has no such step after a launch whose halt wait timed out:
/// it returns the timeout with Falcon+3b1 still set and the next launch or
/// the shutdown resets the Falcon. A bring-up level that samples the region
/// registers right after such a launch must stop the Falcon first, or the
/// image can set a region after the sample.
pub fn stop_sec2<S: Services>(
    io: &mut S,
    falcon: &mut Falcon,
    inputs: &RunInputs,
) -> Result<(), Error> {
    let reset = flcn::Inputs {
        nvdec: None,
        gpu: inputs.gpu,
        clock: clock_gating::Inputs {
            gpu_22c8: None,
            gpu_6d41: false,
        },
        clock_table: clock_gating::ChipTable::Gv100,
        load_flags: 0,
        max_imem_words: inputs.max_imem_words,
        max_vpr_index_writes: 0,
    };
    let saved = falcon.byte_3a5;
    falcon.byte_3a5 = true;
    let result = flcn::reset_phase_with(io, falcon, &reset, false, &mut Sec2Engine);
    falcon.byte_3a5 = saved;
    Ok(result?)
}

/// OBJACR+158, _nv016730rm: the mailboxes after the run. Any value of
/// MAILBOX0 but zero is a failure the original only names in its log; for
/// 0xb it calls OBJACR+1a0 (_nv016938rm), which reads MAILBOX1 again.
///
/// The nonzero values are compared by execution through `acr_unload` only:
/// the Load harness never delivers its nonzero MAILBOX0 values to this read.
pub(super) fn run_status<S: Services>(io: &mut S, falcon: &Falcon) -> Result<NvStatus, Error> {
    let first = flcn::rd(io, falcon, flcn::MAILBOX0)?;
    flcn::rd(io, falcon, MAILBOX1)?;
    if first == 0 {
        return Ok(NvStatus::OK);
    }
    if first == 0xb {
        flcn::rd(io, falcon, MAILBOX1)?;
    }
    Ok(GENERIC)
}

/// _nv016747rm.
fn flush_regions<S: Services>(
    io: &mut S,
    regions: &Regions<S::Descriptor>,
    inputs: &RunInputs,
) -> Result<NvStatus, Error> {
    if inputs.gpu_91c {
        if !io.map(regions.primary.0, 0)? {
            return Ok(NO_MEMORY);
        }
        io.os_flush(regions.primary.0, u64::from(regions.bytes))?;
        io.unmap(regions.primary.0, 0)?;
    }
    Ok(NvStatus::OK)
}

/// Whether the container holds every record `load` reads: both image and
/// layout choices and the signature records of the HS bundle, and the two
/// boot loader records.
pub fn records_present(pack: &Pack<'_>) -> bool {
    [
        0x26,
        0x1a,
        0x24,
        0x19,
        HS_TAGS.location,
        HS_TAGS.index,
        HS_TAGS.debug,
        HS_TAGS.production,
    ]
    .into_iter()
    .all(|tag| flcn::tagged(pack, BUNDLE_HS, tag).is_some())
        && [0x12, 0x23]
            .into_iter()
            .all(|tag| flcn::tagged(pack, BUNDLE_BOOT_LOADER, tag).is_some())
}

/// Scratch `run_hs` needs: the decoded image rounded up to 256 bytes with
/// the tail `nvdec_hs_run::prepare` uses, or the boot loader code and one
/// small record, whichever is larger.
pub fn scratch_bytes(pack: &Pack<'_>) -> Result<usize, Error> {
    let image = [0x26, 0x24, 0x23]
        .into_iter()
        .filter_map(|tag| flcn::tagged(pack, BUNDLE_HS, tag))
        .map(|record| record.header.decoded_size as usize)
        .max()
        .ok_or(Error::Layout)?;
    let loader = flcn::tagged(pack, BUNDLE_BOOT_LOADER, 0x23)
        .ok_or(Error::Layout)?
        .header
        .decoded_size as usize;
    Ok(((image + 255) & !255) + flcn::SCRATCH_TAIL_BYTES + loader + flcn::SMALL_RECORD_BYTES)
}

/// The HS runner _nv016741rm(gpu, acr, 1, 0): prepares the image, fills its
/// region descriptor, copies the region to the shadow, uploads the image and
/// runs it on SEC2.
///
/// `scratch` needs `scratch_bytes`; `shadow_buffer` the region's size when a
/// shadow exists.
#[allow(clippy::too_many_arguments)]
pub fn run_hs<S: Services>(
    io: &mut S,
    pack: &Pack<'_>,
    workspace: &mut Workspace,
    scratch: &mut [u8],
    shadow_buffer: &mut [u8],
    regions: &Regions<S::Descriptor>,
    falcon: &mut Falcon,
    state: &mut Sec2State,
    inputs: &RunInputs,
) -> Result<NvStatus, Error> {
    let loader = flcn::tagged(pack, BUNDLE_BOOT_LOADER, 0x23)
        .ok_or(Error::Layout)?
        .header
        .decoded_size as usize;
    let split = scratch
        .len()
        .checked_sub(loader + flcn::SMALL_RECORD_BYTES)
        .ok_or(Error::Buffer)?;
    let (scratch, loader_scratch) = scratch.split_at_mut(split);
    let prepared = match prepare_image(io, pack, workspace, scratch)? {
        Ok(prepared) => prepared,
        Err(status) => return Ok(status),
    };
    let layout = prepared.layout.0;
    let at = 0x200usize
        .checked_add(layout[2] as usize)
        .ok_or(Error::Layout)?;
    let record = prepared
        .image
        .get_mut(at..)
        .and_then(|rest| rest.get_mut(..0x78))
        .ok_or(Error::Layout)?;
    // The status of OBJACR+110 is discarded.
    gather(io, regions, inputs.properties, record, shadow_buffer)?;
    put(record, 0x58, 0);
    put(record, 0x60, 0);
    put(record, 0x64, 0);
    let bytes = prepared.bytes.wrapping_add(0xff) & !0xff;
    let source = prepared.image.get(..bytes as usize).ok_or(Error::Layout)?;
    let image = match io.descriptor_create(DescriptorRequest {
        bytes: u64::from(bytes),
        alignment: 0x100,
        contiguous: true,
        space: SPACE_FRAMEBUFFER,
        cache: 1,
        flags: 0,
    })? {
        Ok(image) => image,
        Err(status) => return Ok(status),
    };
    let mut status = match io.descriptor_allocate(image, TAG_HS_IMAGE)? {
        Ok(_) => NvStatus::OK,
        Err(status) => status,
    };
    if status == NvStatus::OK {
        io.gpu_section(true)?;
        let mapped = io.map(image, 0)?;
        if mapped {
            io.copy_to(image, 0, source)?;
            io.unmap(image, UNMAP_RELEASE)?;
        }
        io.gpu_section(false)?;
        io.bus_flush()?;
        if !mapped {
            status = NO_MEMORY;
        }
    }
    if status == NvStatus::OK {
        let mut descriptor = [0u8; 0x54];
        for (index, value) in inputs.stale.into_iter().enumerate() {
            put(&mut descriptor, 4 + index * 4, value);
        }
        for (offset, value) in [
            (0x20, 1),
            (0x2c, layout[0]),
            (0x30, layout[1]),
            (0x34, layout[5]),
            (0x38, layout[6]),
            (0x40, layout[2]),
            (0x48, layout[3]),
        ] {
            put(&mut descriptor, offset, value);
        }
        if inputs.lpwr_234 {
            io.lpwr_slot_178()?;
        }
        if inputs.gpu_1e70_108 {
            io.gpu_1e70_slot_100()?;
        }
        status = launch(
            io,
            pack,
            workspace,
            loader_scratch,
            falcon,
            state,
            inputs,
            &mut descriptor,
            image,
        )?;
        if status == NvStatus::OK {
            status = run_status(io, falcon)?;
        }
    }
    release(io, Some(image))?;
    Ok(status)
}

/// The region check _nv016974rm: both regions as OBJACR+150 reads them
/// against the primary allocation of region 1 and its write mask; region 2
/// has no allocation and must read as empty.
pub fn check_regions<S>(
    io: &mut S,
    regions: &Regions<S::Descriptor>,
    properties: Properties,
) -> Result<NvStatus, Error>
where
    S: Services + acr_wpr_region::Services,
{
    for region in 1..=REGION_COUNT {
        let read = match acr_wpr_region::read_region(io, region)? {
            Ok(read) => read,
            Err(status) => return Ok(status),
        };
        let (start, end, masks) = if region == 1 {
            let start = regions.primary.1;
            (
                start,
                start.wrapping_add(u64::from(regions.bytes)).wrapping_sub(1),
                regions.masks,
            )
        } else {
            (0, 0, [0, 0])
        };
        let equal = if properties.system_primary {
            masks[0] == read.third && masks[1] == read.fourth
        } else {
            read.start == start && read.end == end && masks[1] == read.fourth
        };
        if !equal {
            return Ok(GENERIC);
        }
    }
    Ok(NvStatus::OK)
}

/// _nv016948rm, OBJACR+198: an index of 0x100cd4, written until it reads back.
fn region_word<S: Services>(io: &mut S, index: u32, bound: u32) -> Result<u32, Error> {
    for _ in 0..bound {
        io.write32(acr_wpr_region::INDEXED_REGISTER, index & 0xf)?;
        let value = io.read32(acr_wpr_region::INDEXED_REGISTER)?;
        if value & 0xf == index {
            return Ok(value >> 4);
        }
    }
    Err(Error::Falcon(flcn::Error::VprIndex))
}

/// What _nv016973rm reads from the memory system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AfterInputs {
    /// OBJACR+382.
    pub acr_382: bool,
    /// MemorySystem+8cef.
    pub memory_8cef: bool,
    /// Address of the allocation at MemorySystem+13c8, when one exists.
    pub store: Option<u64>,
    /// Largest number of writes of one index before `VprIndex`.
    pub max_index_writes: u32,
}

/// _nv016973rm, called by Load after the bootstrap: the two regions as the
/// register reports them must keep `STORE_GUARD` bytes away from the
/// allocation at MemorySystem+13c8.
pub fn check_after<S: Services>(io: &mut S, inputs: AfterInputs) -> Result<NvStatus, Error> {
    if inputs.memory_8cef || !inputs.acr_382 {
        return Ok(NvStatus::OK);
    }
    // MemorySystem+ec8 (_nv044823rm) reads the LTC count through +b10.
    io.read32(LTC_COUNT)?;
    let store = inputs.store.unwrap_or(0);
    for region in 0..2 {
        let start = u64::from(region_word(io, region * 2 + 2, inputs.max_index_writes)?) << 12;
        let end =
            u64::from(region_word(io, region * 2 + 3, inputs.max_index_writes)?) << 12 | 0x1_ffff;
        if start > end {
            continue;
        }
        let bad = if store < start {
            start < STORE_GUARD && end < store || start - store < STORE_GUARD
        } else {
            store <= end || start < STORE_GUARD
        };
        if bad {
            return Ok(NvStatus(0x40));
        }
    }
    Ok(NvStatus::OK)
}

/// Scratch register 6 (OBJVBIOS+238 argument): field 15:12 equal to 1 is
/// the state in which the PMU function at +2f8 asks a running PMU to stop.
pub const SCRATCH_PMU_STATE: u32 = 6;
pub const PMU_STATE_RUNNING: u32 = 1;
/// Scratch register 1 and the bit PMU+2f0 sets in it.
pub const SCRATCH_PMU_REQUEST: u32 = 1;
pub const PMU_STOP_REQUEST: u32 = 0x200;
/// GV100 `_nv028552rm` reads PMU Falcon `+0x548` (`0x10a000`) plus `0x100`.
pub const PMU_HALT_STATUS_REGISTER: u32 = 0x10a100;
/// `_nv028552rm` accepts the PMU halt status only when bit 4 is set.
pub const PMU_HALT_STATUS_BIT: u32 = 1 << 4;
/// Interval _nv052403rm passes to the wait, in microseconds.
pub const PMU_STOP_WAIT_US: u32 = 10_000;
/// Line _nv052260rm passes to _nv059505rm.
pub const PMU_WAIT_CHECK_LINE: u32 = 0x101;

/// `_nv028552rm(gpu, PMU Falcon)`: test the configured GV100 halt register.
/// As in stock, only bit 4 counts: an all-ones word ends the PREOS wait. The release of the Devinit
/// DMA uses `flcn::cpuctl_is_halted`, which refuses error words.
pub fn pmu_falcon_halted<I: RegisterIo>(io: &mut I) -> Result<bool, NvStatus> {
    Ok(io.read32(PMU_HALT_STATUS_REGISTER)? & PMU_HALT_STATUS_BIT != 0)
}

fn pmu_halted<S: Services>(io: &mut S) -> Result<bool, Error> {
    Ok(pmu_falcon_halted(io)?)
}

/// PMU+2f0, _nv052403rm(gpu, pmu): bit 9 of scratch register 1 is set
/// through OBJVBIOS+238 and +240, then the function at +d0 of the PMU+a00
/// object (_nv052260rm on a GV100) waits up to 10 ms for the PMU to read as
/// halted. A wait that ends by time calls the PMU class function at vtable
/// +508 and returns 0x65; a time check that returns another status does not
/// end the wait, and that status is returned once the PMU reads as halted.
/// `_nv052403rm` sets scratch 1 before the wait without a CPUCTL precondition.
pub fn pmu_slot_2f0<S: Services>(io: &mut S) -> Result<NvStatus, Error> {
    let word = io.vbios_slot_238(SCRATCH_PMU_REQUEST)?;
    io.vbios_slot_240(SCRATCH_PMU_REQUEST, word | PMU_STOP_REQUEST)?;
    let mut timeout = io.timeout_start(PMU_STOP_WAIT_US, 0)?;
    let mut status = NvStatus::OK;
    loop {
        if pmu_halted(io)? {
            return Ok(status);
        }
        if status == flcn::TIMEOUT {
            io.pmu_slot_508()?;
            return Ok(status);
        }
        status = io.timeout_check(&mut timeout, PMU_WAIT_CHECK_LINE)?;
    }
}

/// PMU+2f8, _nv052412rm(gpu, pmu): scratch register 6 is read first, then
/// the PMU's CPUCTL. Only a PMU that is not halted while field 15:12 of the
/// scratch word is 1 reaches PMU+2f0, whose status is returned; every other
/// state returns zero without a write.
pub fn pmu_slot_2f8<S: Services>(io: &mut S) -> Result<NvStatus, Error> {
    let word = io.vbios_slot_238(SCRATCH_PMU_STATE)?;
    if pmu_halted(io)? || word >> 12 & 0xf != PMU_STATE_RUNNING {
        return Ok(NvStatus::OK);
    }
    pmu_slot_2f0(io)
}

/// Everything Load needs beside the services.
pub struct LoadInputs<'a, D> {
    pub regions: &'a Regions<D>,
    /// The image `wpr_blob::compose_gv100` wrote, its description and the
    /// register values it was composed with.
    pub image: &'a [u8],
    pub composed: &'a Composed,
    pub used: &'a Gv100Inputs,
    pub run: RunInputs,
    pub after: AfterInputs,
    /// GPU+4de5 or GPU+90e is set: MemorySystem+1058 is not called.
    pub skip_memory_1058: bool,
}

/// OBJACR Load, _nv016956rm, on the path a GV100 takes at first open with
/// the properties of `Properties::GV100_CPU_COPY`.
#[allow(clippy::too_many_arguments)]
pub fn load<S>(
    io: &mut S,
    pack: &Pack<'_>,
    workspace: &mut Workspace,
    scratch: &mut [u8],
    shadow_buffer: &mut [u8],
    falcon: &mut Falcon,
    state: &mut Sec2State,
    inputs: &LoadInputs<'_, S::Descriptor>,
) -> Result<NvStatus, Error>
where
    S: Services + acr_wpr_region::Services,
{
    let properties = inputs.run.properties;
    if properties.system_primary || properties.backup {
        return Err(Error::Unsupported(Unsupported::SystemPrimary));
    }
    if !inputs.regions.request_mapped || inputs.regions.request_id != 1 {
        return Err(Error::Unsupported(Unsupported::Requests));
    }
    // The PMU function at +2f8, _nv052412rm: its status is only logged.
    let status = pmu_slot_2f8(io)?;
    if status != NvStatus::OK {
        io.pmu_slot_2f8_status(status)?;
    }
    // OBJACR+128, _nv016931rm.
    let status = write_region_image(
        io,
        inputs.regions.primary.0,
        inputs.image,
        inputs.composed,
        inputs.used,
    )?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    let status = flush_regions(io, inputs.regions, &inputs.run)?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    let status = run_hs(
        io,
        pack,
        workspace,
        scratch,
        shadow_buffer,
        inputs.regions,
        falcon,
        state,
        &inputs.run,
    )?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    let status = check_regions(io, inputs.regions, properties)?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    // MemorySystem+1058 (_nv046002rm) is a constant zero.
    let _ = inputs.skip_memory_1058;
    check_after(io, inputs.after)
}

#[cfg(test)]
#[path = "acr_load_tests.rs"]
pub(crate) mod tests;
