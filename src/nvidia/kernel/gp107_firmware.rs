//! Linux firmware ownership and image preparation for the GP107 ACR loader.
use core::{cell::UnsafeCell, ffi::c_void, num::NonZeroUsize, ptr::NonNull};
use nv_rs_core::dma::{Backend, Backing, DeviceMapping};
use nv_rs_core::gpu::{
    acr_inputs::{FLUSH_ADDRESS_REGISTER, FLUSH_ADDRESS_SHIFT, FLUSH_BYTES},
    firmware_pack::Pack,
    firmware_unpack::{Limits, Role},
    gp107_acr::{self, AcrFirmware, StockLoad},
    gp107_pmu_init::Framebuffer,
    gp107_sec2::{self, GP107_SEC2 as SEC2},
    gp107_wpr::{
        self, AuxiliaryWprClients, GraphicsFirmware, PmuFirmware, PmuWprClients, Sec2Firmware,
    },
};

use crate::{
    dma::LinuxDma,
    firmware::Firmware,
    firmware_pack::{self, FirmwareBytes, LoadedPack},
    gp107_gr::{NonContextInit, BUNDLE_BYTES, GOLDEN_BUFFER_BYTES, PAGEPOOL_BYTES},
    gpu::{GpuLease, LockedGpuRegisters},
};

#[path = "gp107_pmu.rs"]
mod pmu;

const REGION_BYTES: u32 = 0x40000;
const PMU_REGION_BYTES: u32 = 0x100000;
const ACR_CODE_BYTES: usize = 0x10000;

unsafe extern "C" {
    fn nv_rs_bringup_note(pci: *mut c_void, stage: u32, value: u32);
    fn nv_rs_pci_bus_master(pci: *mut c_void, enabled: bool) -> i32;
    fn nv_rs_pci_quiesce_dma(pci: *mut c_void) -> i32;
    fn nv_rs_pci_bar1_bytes(pci: *mut c_void, bytes: *mut u64) -> i32;
    fn nv_rs_pci_bar1_map(pci: *mut c_void, offset: u64, bytes: u64) -> i32;
    fn nv_rs_pci_bar1_read32(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_bar1_write32(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_pci_bar1_unmap(pci: *mut c_void);
    fn nv_rs_pci_pramin_lock(pci: *mut c_void);
    fn nv_rs_pci_pramin_unlock(pci: *mut c_void);
    fn nv_rs_os_busy_us(microseconds: u32);
    fn nv_rs_os_schedule_tick();
    fn nv_rs_rom_buffer_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_rom_buffer_free(buffer: *mut c_void);
    fn nv_rs_gpu_registry_lock() -> usize;
    fn nv_rs_gpu_registry_unlock(flags: usize);
}

pub(crate) struct ImageBuffer {
    ptr: NonNull<u8>,
    size: usize,
}

impl ImageBuffer {
    fn allocate(size: usize) -> Result<Self, i32> {
        let ptr = unsafe { nv_rs_rom_buffer_alloc(size) };
        Ok(Self {
            ptr: NonNull::new(ptr.cast()).ok_or(-12)?,
            size,
        })
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), self.size) }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.size) }
    }
}

impl Drop for ImageBuffer {
    fn drop(&mut self) {
        unsafe { nv_rs_rom_buffer_free(self.ptr.as_ptr().cast()) };
    }
}

use nv_rs_core::{gp10x_firmware_file, gpu::legacy_hal::chip::ChipId};

struct Graphics {
    boot: FirmwareBytes,
    instructions: FirmwareBytes,
    data: FirmwareBytes,
    signature: FirmwareBytes,
}

impl Graphics {
    unsafe fn request(pci: *mut c_void, paths: [&[u8]; 4]) -> Result<Self, i32> {
        unsafe {
            Ok(Self {
                boot: FirmwareBytes::request(pci, paths[0])?,
                instructions: FirmwareBytes::request(pci, paths[1])?,
                data: FirmwareBytes::request(pci, paths[2])?,
                signature: FirmwareBytes::request(pci, paths[3])?,
            })
        }
    }

    fn borrow(&self) -> GraphicsFirmware<'_> {
        GraphicsFirmware {
            bootloader: self.boot.bytes(),
            instructions: self.instructions.bytes(),
            data: self.data.bytes(),
            signature: self.signature.bytes(),
        }
    }
}

pub(crate) struct PreparedFirmware {
    load_ucode: LoadUcode,
    load_boot: FirmwareBytes,
    shadow: ImageBuffer,
    load: ImageBuffer,
    unload: FirmwareBytes,
    unload_boot: FirmwareBytes,
}

const SIGNED_ACR_RECORDS: [(u32, usize); 6] = [
    (0x114fcb0, 0x4300),
    (0x114fcc8, 0x24),
    (0x114fce0, 0x10),
    (0x114fcf8, 0x10),
    (0x114fd10, 0x04),
    (0x114fd28, 0x04),
];

enum LoadUcode {
    Linux(FirmwareBytes),
    Nvidia(ImageBuffer),
}

impl LoadUcode {
    #[inline(never)]
    fn parse<'a>(&'a self, boot: &'a FirmwareBytes) -> Result<AcrFirmware<'a>, i32> {
        let acr = match self {
            Self::Linux(image) => AcrFirmware::parse(image.bytes(), boot.bytes()),
            Self::Nvidia(records) => {
                let mut rest = records.bytes();
                let [image, layout, production, debug, patch_location, patch_index] =
                    SIGNED_ACR_RECORDS.map(|(_, size)| {
                        let (record, tail) = rest.split_at(size);
                        rest = tail;
                        record
                    });
                AcrFirmware::parse_stock_load(
                    &StockLoad {
                        image,
                        layout,
                        production,
                        debug,
                        patch_location,
                        patch_index,
                    },
                    boot.bytes(),
                )
            }
        };
        acr.map_err(|_| -22)
    }
}

#[derive(Clone, Copy)]
struct PmuFirmwareRegisters {
    pub pmu_hwcfg: u32,
    pub sec2_hwcfg: u32,
    pub dpu_hwcfg: u32,
}

fn validate_acr_dma(acr: &AcrFirmware<'_>) -> Result<(), i32> {
    // The descriptor rounds the secure-code offset up in 256-byte units.
    // Validate that effective DMA range as well as the serialized image.
    let secure_bytes = acr.secure_code().end - acr.secure_code().start;
    let secure_end = acr
        .secure_code()
        .start
        .checked_next_multiple_of(0x100)
        .and_then(|offset| offset.checked_add(secure_bytes))
        .ok_or(-22)?;
    let image_bytes = acr.image_size();
    if image_bytes > ACR_CODE_BYTES || image_bytes % 4 != 0 || secure_end as usize > image_bytes {
        return Err(-22);
    }
    Ok(())
}

impl PreparedFirmware {
    pub(crate) fn sizes(&self) -> Result<(u32, u32, u32), i32> {
        let unload =
            AcrFirmware::parse(self.unload.bytes(), self.unload_boot.bytes()).map_err(|_| -22)?;
        Ok((
            self.shadow.size as u32,
            self.load.size as u32,
            unload.image_size() as u32,
        ))
    }
}

/// The addresses describe reserved, adjacent framebuffer ranges supplied by the caller.
/// This stage only writes CPU buffers. The hardware owner must establish GPU residency
/// and an address space before starting SEC2 and must retain the prepared unload image.
#[inline(never)]
pub(crate) unsafe fn prepare(
    chip: ChipId,
    pci: *mut c_void,
    shadow_address: u64,
    protected_address: u64,
    debug_device: bool,
) -> Result<PreparedFirmware, i32> {
    unsafe { prepare_image(chip, pci, shadow_address, protected_address, debug_device, None) }
}

#[inline(never)]
unsafe fn prepare_image(
    chip: ChipId,
    pci: *mut c_void,
    shadow_address: u64,
    protected_address: u64,
    debug: bool,
    pmu: Option<PmuFirmwareRegisters>,
) -> Result<PreparedFirmware, i32> {
    unsafe {
        let fecs = Graphics::request(
            pci,
            [
                gp10x_firmware_file!(chip, "gr/fecs_bl"),
                gp10x_firmware_file!(chip, "gr/fecs_inst"),
                gp10x_firmware_file!(chip, "gr/fecs_data"),
                gp10x_firmware_file!(chip, "gr/fecs_sig"),
            ],
        )?;
        let gpccs = Graphics::request(
            pci,
            [
                gp10x_firmware_file!(chip, "gr/gpccs_bl"),
                gp10x_firmware_file!(chip, "gr/gpccs_inst"),
                gp10x_firmware_file!(chip, "gr/gpccs_data"),
                gp10x_firmware_file!(chip, "gr/gpccs_sig"),
            ],
        )?;
        let (shadow, load_ucode) = if let Some(registers) = pmu {
            (
                compose_pmu_shadow(
                    pci,
                    fecs.borrow(),
                    gpccs.borrow(),
                    registers,
                    protected_address,
                )?,
                request_nvidia_acr(pci)?,
            )
        } else {
            let descriptor = FirmwareBytes::request(pci, gp10x_firmware_file!(chip, "sec2/desc-1"))?;
            let image = FirmwareBytes::request(pci, gp10x_firmware_file!(chip, "sec2/image-1"))?;
            let signature = FirmwareBytes::request(pci, gp10x_firmware_file!(chip, "sec2/sig-1"))?;
            let mut shadow = ImageBuffer::allocate(REGION_BYTES as usize)?;
            let used = gp107_wpr::compose(
                fecs.borrow(),
                gpccs.borrow(),
                Sec2Firmware {
                    descriptor: descriptor.bytes(),
                    image: image.bytes(),
                    signature: signature.bytes(),
                },
                protected_address,
                shadow.bytes_mut(),
            )
            .map_err(|_| -22)?;
            if used != REGION_BYTES {
                return Err(-22);
            }
            let load = FirmwareBytes::request(pci, gp10x_firmware_file!(chip, "acr/ucode_load"))?;
            (shadow, LoadUcode::Linux(load))
        };
        let load_boot = FirmwareBytes::request(pci, gp10x_firmware_file!(chip, "acr/bl"))?;
        let acr = load_ucode.parse(&load_boot)?;
        validate_acr_dma(&acr)?;
        let mut load = ImageBuffer::allocate(acr.image_size())?;
        acr.prepare_load(
            shadow_address,
            protected_address,
            shadow.size as u32,
            debug,
            load.bytes_mut(),
        )
        .map_err(|_| -22)?;

        let unload = FirmwareBytes::request(pci, gp10x_firmware_file!(chip, "acr/ucode_unload"))?;
        let unload_boot = FirmwareBytes::request(pci, gp10x_firmware_file!(chip, "acr/unload_bl"))?;
        let recovery = AcrFirmware::parse(unload.bytes(), unload_boot.bytes()).map_err(|_| -22)?;
        validate_acr_dma(&recovery)?;
        Ok(PreparedFirmware {
            load_ucode,
            load_boot,
            shadow,
            load,
            unload,
            unload_boot,
        })
    }
}

#[inline(never)]
unsafe fn request_nvidia_acr(pci: *mut c_void) -> Result<LoadUcode, i32> {
    unsafe {
        let loaded = LoadedPack::request_named(pci, b"nvidia-rs/580.178.04/gp107-acr.fw\0")
            .map_err(|error| match error {
                firmware_pack::Error::Request(errno) => errno,
                firmware_pack::Error::Format(_) => -22,
            })?;
        let pack = loaded.pack().map_err(|_| -22)?;
        let mut records =
            ImageBuffer::allocate(SIGNED_ACR_RECORDS.iter().map(|entry| entry.1).sum())?;
        let mut output = records.bytes_mut();
        for (key, size) in SIGNED_ACR_RECORDS {
            let record = decode_firmware_record(&pack, key)?;
            let record = record
                .bytes()
                .filter(|bytes| bytes.len() == size)
                .ok_or(-22)?;
            let (target, tail) = output.split_at_mut(size);
            for (byte, source) in target.iter_mut().zip(record) {
                *byte = core::hint::black_box(*source);
            }
            output = tail;
        }
        Ok(LoadUcode::Nvidia(records))
    }
}

#[inline(never)]
fn decode_firmware_record(pack: &Pack<'_>, descriptor: u32) -> Result<Firmware, i32> {
    let record = pack.descriptor(descriptor).ok_or(-22)?;
    Firmware::unpack(
        record.header,
        Role::Primary,
        record.stored,
        Limits {
            max_output: 0x49500,
            max_blocks: 2048,
            max_symbols: 1_000_000,
        },
        NonZeroUsize::new(0x49500).unwrap(),
    )
    .map_err(|failure| match failure.error {
        crate::firmware::Error::Allocation => -12,
        _ => -22,
    })
}

#[inline(never)]
unsafe fn compose_pmu_shadow(
    pci: *mut c_void,
    fecs: GraphicsFirmware<'_>,
    gpccs: GraphicsFirmware<'_>,
    registers: PmuFirmwareRegisters,
    protected: u64,
) -> Result<ImageBuffer, i32> {
    unsafe {
        let loaded = LoadedPack::request_named(pci, b"nvidia-rs/580.178.04/gp107-pmu.fw\0")
            .map_err(|error| match error {
                firmware_pack::Error::Request(errno) => errno,
                firmware_pack::Error::Format(_) => -22,
            })?;
        let pack = loaded.pack().map_err(|_| -22)?;
        if pack.len() != 12 {
            return Err(-22);
        }
        let mut shadow = ImageBuffer::allocate(PMU_REGION_BYTES as usize)?;
        let pmu_layout = decode_firmware_record(&pack, 0x114f680)?;
        let pmu_image = decode_firmware_record(&pack, 0x114f698)?;
        let pmu_signature = decode_firmware_record(&pack, 0x114b120)?;
        let sec2_layout = decode_firmware_record(&pack, 0x1153b08)?;
        let sec2_image = decode_firmware_record(&pack, 0x1153af0)?;
        let sec2_signature = decode_firmware_record(&pack, 0x1153b20)?;
        let controllers = PmuWprClients {
            pmu: PmuFirmware {
                layout: pmu_layout.bytes().ok_or(-22)?,
                image: pmu_image.bytes().ok_or(-22)?,
                signature: pmu_signature.bytes().ok_or(-22)?,
            },
            sec2: Sec2Firmware {
                descriptor: sec2_layout.bytes().ok_or(-22)?,
                image: sec2_image.bytes().ok_or(-22)?,
                signature: sec2_signature.bytes().ok_or(-22)?,
            },
            pmu_hwcfg: registers.pmu_hwcfg,
            sec2_hwcfg: registers.sec2_hwcfg,
        };
        let used = compose_full_pmu(
            &pack,
            fecs,
            gpccs,
            controllers,
            registers.dpu_hwcfg,
            protected,
            shadow.bytes_mut(),
        )?;
        if used != PMU_REGION_BYTES {
            return Err(-22);
        }
        Ok(shadow)
    }
}

#[inline(never)]
fn compose_full_pmu(
    pack: &Pack<'_>,
    fecs: GraphicsFirmware<'_>,
    gpccs: GraphicsFirmware<'_>,
    controllers: PmuWprClients<'_>,
    dpu_hwcfg: u32,
    protected: u64,
    shadow: &mut [u8],
) -> Result<u32, i32> {
    let dpu_layout = decode_firmware_record(pack, 0x114c290)?;
    let dpu_image = decode_firmware_record(pack, 0x114c278)?;
    let dpu_signature = decode_firmware_record(pack, 0x1147a60)?;
    let nvdec_segments = decode_firmware_record(pack, 0x1147190)?;
    let nvdec_image = decode_firmware_record(pack, 0x11471c0)?;
    let nvdec_signature = decode_firmware_record(pack, 0x11475f8)?;
    let auxiliary = AuxiliaryWprClients {
        dpu: PmuFirmware {
            layout: dpu_layout.bytes().ok_or(-22)?,
            image: dpu_image.bytes().ok_or(-22)?,
            signature: dpu_signature.bytes().ok_or(-22)?,
        },
        nvdec_segments: nvdec_segments.bytes().ok_or(-22)?,
        nvdec_image: nvdec_image.bytes().ok_or(-22)?,
        nvdec_signature: nvdec_signature.bytes().ok_or(-22)?,
        dpu_hwcfg,
    };
    gp107_wpr::compose_pmu_clients(
        fecs,
        gpccs,
        controllers,
        Some(&auxiliary),
        protected,
        shadow,
    )
    .map_err(|_| -22)
}

const PRAMIN_WINDOW: u32 = 0x1700;
const PRAMIN: u32 = 0x70_0000;
const WPR_INDEX: u32 = 0x10_0cd4;
const PAGE: u64 = 0x1000;
const CODE_VA: u64 = 0x10000;
const GRAPHICS_VA: u64 = 0x400000;
const CONTEXT_PREFIX: usize = 0x80000;
/// Header fields for a GP107 FECS clone that keeps the golden global buffer VAs.
/// Matches the context used by the inline GR DMA verification.
pub(crate) const CLONED_CONTEXT_HEADER: [(usize, u32); 9] = [
    (0x10, 0),
    (0x14, 0),
    (0x18, 0),
    (0x1c, 1),
    (0x20, 0),
    (0x28, 0),
    (0x2c, 0),
    (0xf4, 0),
    (0xf8, 0),
];
const CONTEXT_LIMIT: usize = 0x2c0000; // original + clone of a GP102 main image (0x146500 measured on a GTX 1080 Ti; GP104 0xb8b00)
const GPFIFO_BYTES: usize = 2 * PAGE as usize;
const GOLDEN_BUFFER_OFFSET: usize = CONTEXT_PREFIX + CONTEXT_LIMIT + GPFIFO_BYTES;
const SCRATCH_MAPPED_BYTES: usize = GOLDEN_BUFFER_OFFSET + GOLDEN_BUFFER_BYTES;
const INSTANCE_BYTES: usize = 6 * PAGE as usize;
const GRAPHICS_INSTANCE_BYTES: usize = nv_rs_core::gpu::gp10x_gr_buffers::instance_bytes(SCRATCH_MAPPED_BYTES, GRAPHICS_VA);
const GRAPHICS_LEAVES: u64 = (GRAPHICS_INSTANCE_BYTES / PAGE as usize - 5) as u64;
const MMU_BUFFER_BYTES: usize = 0x20000;
const USERD_CHANNELS: u32 = 4096;
const USERD_POOL_BYTES: usize = USERD_CHANNELS as usize * USERD_STRIDE as usize;
const USERD_INSTANCE_BYTES: usize = INSTANCE_BYTES + PAGE as usize;
const SCRATCH_BYTES: usize = GRAPHICS_INSTANCE_BYTES
    + SCRATCH_MAPPED_BYTES
    + PAGE as usize
    + USERD_INSTANCE_BYTES
    + 2 * MMU_BUFFER_BYTES
    + USERD_POOL_BYTES;
const BAR1_BLOCK: u32 = 0x1704;
const BAR_BIND_STATUS: u32 = 0x1710;
const FIFO_USERD_BAR: u32 = 0x2254;
const USERD_STRIDE: u64 = 0x200;
const FB_MMU_CTRL: u32 = 0x100c80;
const FB_MMU_BUFFER_SIZE: u32 = 0x100cc4;
const FB_MMU_WRITE: u32 = 0x100cc8;
const FB_MMU_READ: u32 = 0x100ccc;

const PCI_COMMAND: u32 = 0x88004;
const PCI_BUS_MASTER: u32 = 0x4;

/// The framebuffer's SYS_MEMBAR target must remain mapped through GR and
/// FIFO teardown. Match the original's zeroed, 32-bit-addressable page.
struct ContextFlushPage {
    dma: LinuxDma,
    backing: Backing,
    mapping: DeviceMapping,
    previous_address: u32,
    mastering_was_enabled: bool,
}

impl ContextFlushPage {
    #[inline(never)]
    fn allocate(guard: &mut LockedGpuRegisters) -> Result<Self, i32> {
        let pci = guard.pci_token();
        let previous_address = guard.read(FLUSH_ADDRESS_REGISTER)?;
        let mastering_was_enabled = read_pri_status(guard, PCI_COMMAND)? & PCI_BUS_MASTER != 0;
        let mut dma = unsafe { LinuxDma::from_owned_pci(pci, 32) }.map_err(|error| error.0)?;
        let backing = match dma.allocate(FLUSH_BYTES, PAGE) {
            Ok(backing) => backing,
            Err(error) => {
                return dma
                    .close_in_place()
                    .map_err(|error| error.0)
                    .and(Err(error.0))
            }
        };
        let mapping = match dma.map(&backing) {
            Ok(mapping) => mapping,
            Err(error) => {
                dma.release(&backing).map_err(|error| error.0)?;
                dma.close_in_place().map_err(|error| error.0)?;
                return Err(error.0);
            }
        };
        if mapping.address == 0
            || mapping.address % FLUSH_BYTES != 0
            || mapping
                .address
                .checked_add(FLUSH_BYTES)
                .is_none_or(|end| end > 1u64 << 32)
        {
            dma.unmap(&backing, &mapping).map_err(|error| error.0)?;
            dma.release(&backing).map_err(|error| error.0)?;
            dma.close_in_place().map_err(|error| error.0)?;
            return Err(-22);
        }
        Ok(Self {
            dma,
            backing,
            mapping,
            previous_address,
            mastering_was_enabled,
        })
    }

    #[inline(never)]
    fn program(&self, guard: &mut LockedGpuRegisters) -> Result<(), i32> {
        let pci = guard.pci_token();
        let address = (self.mapping.address >> FLUSH_ADDRESS_SHIFT) as u32;
        guard.write(FLUSH_ADDRESS_REGISTER, address)?;
        if guard.read(FLUSH_ADDRESS_REGISTER)? != address {
            return Err(-5);
        }
        if !self.mastering_was_enabled {
            let error = unsafe { nv_rs_pci_bus_master(pci, true) };
            if error != 0 {
                return Err(error);
            }
        }
        if read_pri_status(guard, PCI_COMMAND)? & PCI_BUS_MASTER == 0 {
            return Err(-5);
        }
        unsafe { nv_rs_bringup_note(pci, 0x4c47_00b7, address) };
        Ok(())
    }

    #[inline(never)]
    fn restore(&mut self, guard: &mut LockedGpuRegisters) -> Result<(), i32> {
        let pci = guard.pci_token();
        let error = unsafe { nv_rs_pci_quiesce_dma(pci) };
        if error != 0 {
            return Err(error);
        }
        guard.write(FLUSH_ADDRESS_REGISTER, self.previous_address)?;
        if guard.read(FLUSH_ADDRESS_REGISTER)? != self.previous_address
            || read_pri_status(guard, PCI_COMMAND)? & PCI_BUS_MASTER != 0
        {
            // LinuxDma retains the mapping when the device can still reach it.
            return Err(-5);
        }
        self.dma
            .unmap(&self.backing, &self.mapping)
            .map_err(|error| error.0)?;
        self.dma.release(&self.backing).map_err(|error| error.0)?;
        self.dma.close_in_place().map_err(|error| error.0)?;
        if self.mastering_was_enabled {
            let error = unsafe { nv_rs_pci_bus_master(pci, true) };
            if error != 0 {
                return Err(error);
            }
            if read_pri_status(guard, PCI_COMMAND)? & PCI_BUS_MASTER == 0 {
                return Err(-5);
            }
        }
        unsafe { nv_rs_bringup_note(pci, 0x4c47_00b9, 1) };
        Ok(())
    }
}

struct PraminLockGuard(*mut c_void);

impl PraminLockGuard {
    #[inline]
    fn lock(pci: *mut c_void) -> Self {
        if !pci.is_null() {
            unsafe { nv_rs_pci_pramin_lock(pci) };
        }
        Self(pci)
    }
}

impl Drop for PraminLockGuard {
    #[inline]
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { nv_rs_pci_pramin_unlock(self.0) };
        }
    }
}

struct Aperture<'a> {
    guard: &'a mut LockedGpuRegisters,
    original: u32,
    window: Option<u32>,
    shared: bool,
    restore_failed: bool,
}

impl<'a> Aperture<'a> {
    fn open(guard: &'a mut LockedGpuRegisters) -> Result<Self, i32> {
        let original = read_pri_status(guard, PRAMIN_WINDOW)?;
        Ok(Self {
            guard,
            original,
            window: None,
            shared: false,
            restore_failed: false,
        })
    }

    /// Runtime-shared aperture: does not hold `PRAMIN_WINDOW` across PMU waits.
    /// Instead each PRAMIN transaction acquires `pci->pramin_lock`, saves/selects/restores
    /// `PRAMIN_WINDOW`, and releases `pramin_lock`, allowing concurrent RM/UVM ioctls.
    fn open_shared(guard: &'a mut LockedGpuRegisters) -> Self {
        Self {
            guard,
            original: 0,
            window: None,
            shared: true,
            restore_failed: false,
        }
    }

    fn with_pramin<T>(&mut self, f: impl FnOnce(&mut Aperture<'_>) -> Result<T, i32>) -> Result<T, i32> {
        if !self.shared {
            return f(self);
        }
        let pci = self.guard.pci_token();
        let _lock = PraminLockGuard::lock(pci);
        let original = read_pri_status(self.guard, PRAMIN_WINDOW)?;
        let mut inner = Aperture {
            guard: self.guard,
            original,
            window: None,
            shared: false,
            restore_failed: false,
        };
        let res = f(&mut inner);
        let restored = inner.close();
        if restored.is_err() {
            self.restore_failed = true;
        }
        res.and_then(|val| restored.map(|()| val))
    }

    fn register(&mut self, address: u64) -> Result<u32, i32> {
        let window = u32::try_from(address >> 16).map_err(|_| -22)?;
        if self.window != Some(window) {
            self.window = None;
            self.guard.write(PRAMIN_WINDOW, window)?;
            if read_pri_status(self.guard, PRAMIN_WINDOW)? != window {
                return Err(-5);
            }
            self.window = Some(window);
        }
        Ok(PRAMIN + (address as u32 & 0xffff))
    }

    fn read(&mut self, address: u64) -> Result<u32, i32> {
        self.with_pramin(|ap| {
            let register = ap.register(address)?;
            ap.guard.read(register)
        })
    }

    fn write(&mut self, address: u64, value: u32) -> Result<(), i32> {
        self.with_pramin(|ap| {
            let register = ap.register(address)?;
            ap.guard.write(register, value)
        })
    }

    fn close(self) -> Result<(), i32> {
        if self.shared {
            return if self.restore_failed { Err(-5) } else { Ok(()) };
        }
        self.guard.write(PRAMIN_WINDOW, self.original)?;
        if self.guard.read(PRAMIN_WINDOW)? != self.original {
            return Err(-5);
        }
        Ok(())
    }
}

fn get_word(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

pub(crate) fn read_snapshot(aperture: &mut Aperture<'_>, address: u64, bytes: &mut [u8]) -> Result<(), i32> {
    aperture.with_pramin(|ap| {
        for (index, word) in bytes.chunks_exact_mut(4).enumerate() {
            word.copy_from_slice(&ap.read(address + index as u64 * 4)?.to_le_bytes());
        }
        Ok(())
    })
}

pub(crate) fn write_image(aperture: &mut Aperture<'_>, address: u64, bytes: &[u8]) -> Result<(), i32> {
    aperture.with_pramin(|ap| {
        for (index, word) in bytes.chunks_exact(4).enumerate() {
            ap.write(address + index as u64 * 4, get_word(word))?;
        }
        Ok(())
    })
}

fn check_image(aperture: &mut Aperture<'_>, address: u64, bytes: &[u8]) -> Result<(), i32> {
    for (index, word) in bytes.chunks_exact(4).enumerate() {
        if aperture.read(address + index as u64 * 4)? != get_word(word) {
            return Err(-5);
        }
    }
    Ok(())
}

const PMU: u32 = 0x10_a000;
const PMC_ENABLE: u32 = 0x200;
const PMC_ENABLE_FIFO: u32 = 1 << 8;
const FECS: u32 = 0x40_9000;
const GPCCS: u32 = 0x41_a000;

fn masked_write(
    guard: &mut LockedGpuRegisters,
    reg: u32,
    mask: u32,
    value: u32,
) -> Result<(), i32> {
    let previous = read_pri_status(guard, reg)?;
    guard.write(reg, (previous & !mask) | (value & mask))
}

// Reset bit from the device's TOP table, as decoded by Linux v6.8 Nouveau
// nvkm/subdev/top/gk104.c. SEC2 register sequence: nvkm/falcon/{gm200,gp102}.c.
fn engine_pmc_mask(guard: &mut LockedGpuRegisters, engine: u32) -> Result<u32, i32> {
    let mut reset = None;
    let mut kind = None;
    for index in 0..64 {
        let entry = guard.read(0x22700 + index * 4)?;
        match entry & 3 {
            0 => continue,
            2 if entry & 4 != 0 => reset = Some((entry >> 9) & 31),
            3 => kind = Some((entry & 0x7fff_fffc) >> 2),
            _ => {}
        }
        if entry & (1 << 31) == 0 {
            if kind == Some(engine) {
                return reset.map(|bit| 1 << bit).ok_or(-19);
            }
            reset = None;
            kind = None;
        }
    }
    Err(-19)
}

fn reset_falcon(guard: &mut LockedGpuRegisters, base: u32) -> Result<(), i32> {
    masked_write(guard, base + 0x3c0, 1, 1)?;
    unsafe { nv_rs_os_busy_us(10) };
    masked_write(guard, base + 0x3c0, 1, 0)?;
    for _ in 0..1000 {
        if read_pri_status(guard, base + 0x10c)? & 6 == 0 {
            return Ok(());
        }
        unsafe { nv_rs_os_busy_us(10) };
    }
    Err(-110)
}

/// Reset the GP102 PMU Falcon via `NV_PPWR_FALCON_ENGINE` (`0x10a3c0`) and wait for
/// IMEM/DMEM scrub (`0x10a10c` bits 2:1 clear), matching stock 580.178.04 GP102 cold
/// POST observation and Nouveau `gp102_flcn_reset_eng`.
#[inline(never)]
pub(crate) fn reset_pmu_for_cold_post(guard: &mut LockedGpuRegisters) -> Result<(), i32> {
    guard.write(PMU + 0x014, u32::MAX)?;
    reset_falcon(guard, PMU)
}

fn bind_falcon_instance(guard: &mut LockedGpuRegisters, instance: u64) -> Result<(), i32> {
    masked_write(guard, SEC2 + 0x048, 1, 1)?;
    masked_write(guard, SEC2 + 0x604, 7, 0)?;
    guard.write(SEC2 + 0x054, (1 << 30) | (instance >> 12) as u32)?;
    masked_write(guard, SEC2 + 0x090, 1 << 16, 1 << 16)?;
    masked_write(guard, SEC2 + 0x0a4, 8, 8)?;
    wait_bind(guard, SEC2, 5, true)?;
    guard.write(SEC2 + 0x004, 8)?;
    masked_write(guard, SEC2 + 0x058, 2, 2)?;
    wait_bind(guard, SEC2, 0, false)
}

fn wait_bind(
    guard: &mut LockedGpuRegisters,
    base: u32,
    state: u32,
    interrupt: bool,
) -> Result<(), i32> {
    for _ in 0..1000 {
        if (!interrupt || read_pri_status(guard, base + 0x008)? & 8 != 0)
            && (read_pri_status(guard, base + 0x0dc)? >> 12) & 7 == state
        {
            return Ok(());
        }
        unsafe { nv_rs_os_busy_us(10) };
    }
    Err(-110)
}

// Falcon v1 PIO ports; Linux v6.8 Nouveau nvkm/falcon/gm200.c.
#[inline(never)]
fn stage_falcon_bootloader(
    guard: &mut LockedGpuRegisters,
    base: u32,
    acr: &AcrFirmware<'_>,
) -> Result<(), i32> {
    let code_capacity = (guard.read(base + 0x108)? & 0x1ff) << 8;
    let boot_len = u32::try_from(acr.bootloader.len()).map_err(|_| -22)?;
    if boot_len == 0 || boot_len & 0xff != 0 {
        return Err(-22);
    }
    let boot_offset = code_capacity.checked_sub(boot_len).ok_or(-22)?;
    guard.write(base + 0x180, (1 << 24) | boot_offset)?;
    for (index, block) in acr.bootloader.chunks_exact(0x100).enumerate() {
        guard.write(base + 0x188, (acr.boot_address >> 8) + index as u32)?;
        for word in block.chunks_exact(4) {
            guard.write(base + 0x184, get_word(word))?;
        }
    }

    let mut storage = [0; 0x54];
    let descriptor = &mut storage[..acr.boot_descriptor_bytes()];
    acr.boot_descriptor(CODE_VA, descriptor).map_err(|_| -22)?;
    guard.write(base + 0x1c0, 1 << 24)?;
    for word in descriptor.chunks_exact(4) {
        guard.write(base + 0x1c4, get_word(word))?;
    }
    guard.write(base + 0x1c0, 1 << 25)?;
    for word in descriptor.chunks_exact(4) {
        if guard.read(base + 0x1c4)? != get_word(word) {
            return Err(-5);
        }
    }
    Ok(())
}

/// GP107 uses the GP100 small-page layout. The instance block, root, three
/// intermediate directories and 4 KiB PTE table occupy six contiguous pages.
/// The firmware and temporary context each get their own low-VA address space.
fn instance_image(
    instance: u64,
    data: u64,
    virtual_base: u64,
    bytes: usize,
    engine_pointer: u64,
    image: &mut [u8],
) -> Result<(), i32> {
    const REGION: u64 = 0x200000;
    let offset = virtual_base % REGION;
    let leaves = (offset + bytes as u64).div_ceil(REGION);
    let first_leaf = virtual_base / REGION % 256;
    if (instance | data | virtual_base) & (PAGE - 1) != 0
        || virtual_base >= 1 << 49 || bytes == 0 || leaves > GRAPHICS_LEAVES
        || first_leaf + leaves > 256
        || image.len() != (5 + leaves as usize) * PAGE as usize
    {
        return Err(-22);
    }
    let store = |image: &mut [u8], offset: usize, value: u64| {
        image[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    };
    let root = instance + PAGE;
    store(image, 0x200, root | (1 << 10) | (1 << 11));
    store(image, 0x208, (1u64 << 49) - 1);
    store(image, 0x210, engine_pointer);
    let entries = nv_rs_core::gpu::gp107_userd::directory_entries(virtual_base);
    for (page, entry) in (1..=3).zip(entries) {
        let next = instance + (page + 1) * PAGE;
        store(image, (page * PAGE + entry * 8) as usize, (next >> 4) | 2);
    }
    for leaf in 0..leaves {
        let entry = (first_leaf + leaf) * 16 + 8;
        let next = instance + (5 + leaf) * PAGE;
        store(image, (4 * PAGE + entry) as usize, (next >> 4) | 2);
    }
    for page in 0..bytes.div_ceil(PAGE as usize) {
        let address = data + page as u64 * PAGE;
        let index = (offset / PAGE) as usize + page;
        store(image, (5 * PAGE) as usize + index * 8, (address >> 4) | 1);
    }
    Ok(())
}

fn avoid_protected(guard: &mut LockedGpuRegisters, start: u64, end: u64) -> Result<(), i32> {
    let selector = guard.read(WPR_INDEX)? & 0xf;
    let result = (|| {
        for index in [2, 4] {
            guard.write(WPR_INDEX, index)?;
            let lo = u64::from(guard.read(WPR_INDEX)? & 0xffff_ff00) << 8;
            guard.write(WPR_INDEX, index + 1)?;
            let hi = u64::from(guard.read(WPR_INDEX)? & 0xffff_ff00) << 8;
            if hi >= lo && start < hi + 0x20000 && lo < end {
                return Err(-16);
            }
        }
        Ok(())
    })();
    guard.write(WPR_INDEX, selector).and(result)
}

impl PreparedFirmware {
}

struct ScrubIo<'a> {
    guard: &'a mut LockedGpuRegisters,
    error: i32,
}

impl nv_rs_core::gpu::registers::RegisterIo for ScrubIo<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, nv_rs_abi::NvStatus> {
        self.guard.read(offset).map_err(|error| {
            self.error = error;
            nv_rs_abi::NvStatus(0x40)
        })
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), nv_rs_abi::NvStatus> {
        self.guard.write(offset, value).map_err(|error| {
            self.error = error;
            nv_rs_abi::NvStatus(0x40)
        })
    }
}

impl nv_rs_core::gpu::gp10x_vpr_scrub::Io for ScrubIo<'_> {
    fn delay_us(&mut self, microseconds: u32) {
        unsafe { nv_rs_os_busy_us(microseconds) };
    }
}

/// Runs the NVDEC scrubber when the VBIOS left the video protected region locked, before the
/// ACR cycle reads the WPR bounds. Nothing is touched when it is not locked. Unlike Nouveau,
/// a locked region without the scrubber file is an error: the ACR cycle cannot run under it.
#[inline(never)]
pub(crate) unsafe fn scrub_protected_video(lease: &GpuLease, chip: ChipId) -> Result<(), i32> {
    use nv_rs_core::gpu::gp10x_vpr_scrub::{self as scrub, Error};
    let mut guard = unsafe { lease.lock_register_io()? };
    let pci = guard.pci_token();
    let mut io = ScrubIo { guard: &mut guard, error: -5 };
    let required = scrub::scrub_required(&mut io);
    if !required.map_err(|_| io.error)? {
        return Ok(());
    }
    drop(guard);
    let blob = unsafe { FirmwareBytes::request(pci, gp10x_firmware_file!(chip, "nvdec/scrubber"))? };
    let mut guard = unsafe { lease.lock_register_io()? };
    let mut io = ScrubIo { guard: &mut guard, error: -5 };
    let result = scrub::scrub(&mut io, blob.bytes());
    let (code, error) = match result {
        Ok(()) => (0, 0),
        Err(Error::Register(_)) => (1, io.error),
        Err(Error::Image) => (2, -22),
        Err(Error::NoEngine) => (3, -19),
        Err(Error::Timeout) => (4, -110),
        Err(Error::Mailbox(mailbox)) => {
            unsafe { nv_rs_bringup_note(pci, 0x4c47_0231, mailbox) };
            (5, -5)
        }
        Err(Error::StillLocked) => (6, -5),
    };
    unsafe { nv_rs_bringup_note(pci, 0x4c47_0230, code) };
    if error == 0 { Ok(()) } else { Err(error) }
}


// Linux v6.8 Nouveau subdev/pmu/{gm200,gp102}.c uses the PMU-specific
// context trigger and the common Falcon state register without an IRQ gate.
fn bind_pmu_instance(guard: &mut LockedGpuRegisters, instance: u64) -> Result<(), i32> {
    masked_write(guard, PMU + 0x048, 1, 1)?;
    for (offset, value) in [(0xe00, 4), (0xe04, 0), (0xe08, 4), (0xe0c, 5), (0xe10, 6)] {
        guard.write(PMU + offset, value)?;
    }
    masked_write(guard, PMU + 0x090, 1 << 16, 1 << 16)?;
    guard.write(PMU + 0x480, (1 << 30) | (instance >> 12) as u32)?;
    wait_bind(guard, PMU, 5, false)?;
    guard.write(PMU + 0x004, 8)?;
    masked_write(guard, PMU + 0x058, 2, 2)?;
    wait_bind(guard, PMU, 0, false)
}

#[inline(never)]
fn run_falcon_bootloader(
    guard: &mut LockedGpuRegisters,
    base: u32,
    boot: u32,
    expected: u32,
) -> Result<(), i32> {
    let pci = guard.pci_token();
    guard.write(base + 0x040, 0xcafe_beef)?;
    guard.write(base + 0x104, boot)?;
    guard.write(base + 0x100, 2)?;
    let mut clock = crate::clock::LinuxClock;
    let start = clock.monotonic_ns();
    while clock.monotonic_ns().wrapping_sub(start) < 2_000_000_000 {
        if guard.read(base + 0x100)? & 0x10 != 0 {
            let mailbox = guard.read(base + 0x040)?;
            unsafe { nv_rs_bringup_note(pci, 0x4c47_0032 + u32::from(base == PMU), mailbox) };
            guard.write(base + 0x004, 0x10)?;
            return if mailbox == expected { Ok(()) } else { Err(-5) };
        }
        unsafe { nv_rs_os_schedule_tick() };
    }
    Err(-110)
}

fn wpr_bounds(guard: &mut LockedGpuRegisters) -> Result<[(u64, u64); 2], i32> {
    let original = guard.read(WPR_INDEX)? & 0xf;
    let result = (|| {
        let mut bounds = [(0, 0); 2];
        for (offset, (lo, hi)) in bounds.iter_mut().enumerate() {
            let selector = 2 + 2 * offset as u32;
            guard.write(WPR_INDEX, selector)?;
            *lo = u64::from(guard.read(WPR_INDEX)? & 0xffff_ff00) << 8;
            guard.write(WPR_INDEX, selector + 1)?;
            *hi = u64::from(guard.read(WPR_INDEX)? & 0xffff_ff00) << 8;
            // Stock RM treats an inverted range as disabled. Normalize it so
            // the VBIOS and ACR unload can use different disabled bounds.
            if *hi < *lo {
                *lo = 0;
                *hi = 0;
            }
        }
        Ok(bounds)
    })();
    guard.write(WPR_INDEX, original)?;
    result
}

#[inline(never)]
fn unload_protection(
    aperture: &mut Aperture<'_>,
    code: u64,
    instance: u64,
    unload: &AcrFirmware<'_>,
    image: &[u8],
) -> Result<(), i32> {
    let status = (|| {
        write_image(aperture, code, image)?;
        check_image(aperture, code, image)?;
        reset_falcon(aperture.guard, PMU)?;
        bind_pmu_instance(aperture.guard, instance)?;
        stage_falcon_bootloader(aperture.guard, PMU, unload)?;
        run_falcon_bootloader(aperture.guard, PMU, unload.boot_address, 0x1d)
    })();
    reset_falcon(aperture.guard, PMU).and(status)
}

fn start_falcon(guard: &mut LockedGpuRegisters, base: u32) -> Result<(), i32> {
    // The staged secure Falcon advertises that it requires the alternate start
    // doorbell via CPUCTL bit 6. Nouveau nvkm_falcon_v1_start uses this test.
    let doorbell = if guard.read(base + 0x100)? & 0x40 != 0 {
        0x130
    } else {
        0x100
    };
    guard.write(base + doorbell, 2)
}

#[inline(never)]
fn verify_graphics_falcons(guard: &mut LockedGpuRegisters) -> Result<usize, i32> {
    let pci = guard.pci_token();
    let note = |step, value| unsafe { nv_rs_bringup_note(pci, step, value) };
    guard.write(SEC2 + 0x014, u32::MAX)?;
    start_falcon(guard, SEC2)?;
    let seq = gp107_sec2::bootstrap_graphics(guard, 250, || unsafe { nv_rs_os_schedule_tick() });
    if let Err(error) = seq {
        let (stage, reason) = match error {
            gp107_sec2::Error::Io(status) => (1, status.0),
            gp107_sec2::Error::Malformed => (2, 0),
            gp107_sec2::Error::Timeout => (3, 0),
            gp107_sec2::Error::Rejected(gp107_acr::BootstrapReplyError::UnexpectedReply) => (4, 0),
            gp107_sec2::Error::Rejected(gp107_acr::BootstrapReplyError::Firmware(code)) => {
                (5, code)
            }
        };
        note(0x4c47_0040, stage);
        note(0x4c47_0041, reason);
        note(0x4c47_0042, guard.read(SEC2 + 0x100)?);
        note(0x4c47_0043, guard.read(SEC2 + 0xa30)?);
        note(0x4c47_0044, guard.read(SEC2 + 0xa34)?);
        return Err(if stage == 3 { -110 } else { -5 });
    }
    note(0x4c47_0045, 2);

    start_graphics_falcons(guard)
}

#[inline(never)]
fn start_graphics_falcons(guard: &mut LockedGpuRegisters) -> Result<usize, i32> {
    let pci = guard.pci_token();
    let note = |step, value| unsafe { nv_rs_bringup_note(pci, step, value) };
    let mailbox = FECS + 0x800;
    guard.write(mailbox, 0)?;
    guard.write(GPCCS + 0x10c, 0)?;
    guard.write(FECS + 0x10c, 0)?;
    start_falcon(guard, GPCCS)?;
    start_falcon(guard, FECS)?;
    let mut clock = crate::clock::LinuxClock;
    let start = clock.monotonic_ns();
    while clock.monotonic_ns().wrapping_sub(start) < 2_000_000_000 {
        let value = guard.read(mailbox)?;
        if value & 1 != 0 {
            note(0x4c47_0046, value);
            return verify_context_sizes(guard);
        }
        unsafe { nv_rs_os_schedule_tick() };
    }
    note(0x4c47_0047, guard.read(mailbox)?);
    note(0x4c47_0048, guard.read(FECS + 0x100)?);
    note(0x4c47_0049, guard.read(GPCCS + 0x100)?);
    Err(-110)
}

// After the ready message, query the firmware instead of assuming the
// context sizes from a later GPU. Nouveau v6.8 nvkm/engine/gr/gf100.c.
#[inline(never)]
fn verify_context_sizes(guard: &mut LockedGpuRegisters) -> Result<usize, i32> {
    use nv_rs_core::gpu::gr_golden::{FECS_MAILBOX0, FECS_METHOD_DATA, FECS_METHOD_PUSH};
    // A P106-100 (GP106) FECS raises its host interrupt during boot (ucode code 0x18 in mailbox 6);
    // GR_STATUS stays busy until the host acknowledges it, as a GR interrupt handler would. A GTX 1070
    // (GP104) and the GP107 path leave it clear, so this is a no-op there.
    let pending = guard.read(0x409c18)?;
    if pending != 0 {
        let code = guard.read(FECS + 0x818)?;
        unsafe { nv_rs_bringup_note(guard.pci_token(), 0x4c47_0224, code) };
        guard.write(0x409c20, pending)?;
        guard.write(FECS + 0x858, u32::MAX)?;
        guard.write(0x400100, 0x0008_0000)?;
    }
    guard.write(FECS_MAILBOX0, 0)?;
    guard.write(FECS_METHOD_DATA, 0x7fff_ffff)?;
    guard.write(FECS_METHOD_PUSH, 0x21)?;
    let pci = guard.pci_token();
    let mut main_bytes = 0;
    for (method, note) in [
        (0x10, 0x4c47_004a),
        (0x16, 0x4c47_004b),
        (0x25, 0x4c47_004c),
    ] {
        guard.write(FECS_MAILBOX0, 0)?;
        guard.write(FECS_METHOD_DATA, 0)?;
        guard.write(FECS_METHOD_PUSH, method)?;
        let mut clock = crate::clock::LinuxClock;
        let start = clock.monotonic_ns();
        let size = loop {
            let reply = guard.read(FECS_MAILBOX0)?;
            if reply != 0 {
                break reply;
            }
            if clock.monotonic_ns().wrapping_sub(start) >= 2_000_000_000 {
                return Err(-110);
            }
            unsafe { nv_rs_os_schedule_tick() };
        };
        unsafe { nv_rs_bringup_note(pci, note, size) };
        if method == 0x10 {
            main_bytes = size as usize;
        }
    }
    Ok(main_bytes)
}

// Submit a FECS method against an isolated instance and require a method-specific
// acknowledgement. The GP107 firmware reports bind and save with different masks.
fn context_method(
    guard: &mut LockedGpuRegisters,
    method: u32,
    instance_word: u32,
    done: u32,
    failed: u32,
) -> Result<(), i32> {
    use nv_rs_core::gpu::gr_golden::{FECS_MAILBOX0, FECS_METHOD_DATA, FECS_METHOD_PUSH};

    masked_write(guard, FECS_MAILBOX0, done | failed, 0)?;
    guard.write(FECS_METHOD_DATA, instance_word)?;
    guard.write(FECS_METHOD_PUSH, method)?;
    let mut clock = crate::clock::LinuxClock;
    let start = clock.monotonic_ns();
    loop {
        let reply = guard.read(FECS_MAILBOX0)?;
        if reply & (done | failed) != 0 || clock.monotonic_ns().wrapping_sub(start) >= 2_000_000_000
        {
            unsafe { nv_rs_bringup_note(guard.pci_token(), 0x4c47_0050 | method, reply) };
            if reply & failed != 0 {
                return Err(-5);
            }
            return if reply & done != 0 { Ok(()) } else { Err(-110) };
        }
        unsafe { nv_rs_os_schedule_tick() };
    }
}

pub(super) fn read_pri_status(guard: &mut LockedGpuRegisters, register: u32) -> Result<u32, i32> {
    let value = guard.read(register)?;
    if value == u32::MAX || value & 0xfff0_0000 == 0xbad0_0000 {
        return Err(-5);
    }
    Ok(value)
}

fn wait_register(
    guard: &mut LockedGpuRegisters,
    register: u32,
    accept: impl Fn(u32) -> bool,
) -> Result<(), i32> {
    let mut clock = crate::clock::LinuxClock;
    let start = clock.monotonic_ns();
    while clock.monotonic_ns().wrapping_sub(start) < 2_000_000_000 {
        if accept(read_pri_status(guard, register)?) {
            return Ok(());
        }
        unsafe { nv_rs_os_schedule_tick() };
    }
    Err(-110)
}

// Serialize the Pascal PDB invalidate with the same GPU register lease used
// for page-table setup. The address is packed in units of 256 bytes.
#[inline(never)]
fn invalidate_context_table(
    guard: &mut LockedGpuRegisters,
    root: u64,
    hub_only: bool,
) -> Result<(), i32> {
    wait_register(guard, 0x100c80, |value| value & 0x00ff_0000 != 0)?;
    let pdb = root >> 8;
    guard.write(0x100cb8, pdb as u32)?;
    guard.write(0x100cec, (pdb >> 32) as u32)?;
    guard.write(0x100cbc, 0x8000_0001 | (u32::from(hub_only) << 2))?;
    wait_register(guard, 0x100c80, |value| value & 0x8000 != 0)
}

/// An empty RAMFC and runlist entry owned by this diagnostic. Every address
/// lies in the framebuffer area already backed up by the ACR transaction.
struct ScratchChannel {
    instance: u64,
    data: u64,
    chid: u32,
    userd_bar_va: u64,
    runlist: u32,
    runlist_address: u64,
    previous_runlist_base: u32,
    previous_runlist_block: u32,
    previous_bar1: u32,
    previous_userd_bar: u32,
    previous_mmu: [u32; 4],
}

impl ScratchChannel {
    fn locate(guard: &mut LockedGpuRegisters, instance: u64) -> Result<Self, i32> {
        let (runlist, runlists) = gr_runlists(guard)?;
        let mut aperture_bytes = 0;
        let status = unsafe { nv_rs_pci_bar1_bytes(guard.pci_token(), &mut aperture_bytes) };
        if status != 0 {
            return Err(status);
        }
        let userd_bar_va =
            nv_rs_core::gpu::gp107_userd::bar1_address(aperture_bytes, USERD_POOL_BYTES as u64)
                .ok_or(-95)?;
        // CCSR instances with any value set belong to existing hardware state;
        // the probe borrows only an unused slot. No existing queue is reused.
        let mut chid = None;
        for candidate in 1..128 {
            let control = 0x800000 + candidate * 8;
            if guard.read(control)? == 0 && guard.read(control + 4)? & 1 == 0 {
                chid = Some(candidate);
                break;
            }
        }
        let data = instance + GRAPHICS_INSTANCE_BYTES as u64;
        let runlist_address = data + SCRATCH_MAPPED_BYTES as u64;
        let previous_runlist_base = guard.read(0x2270)?;
        let previous_runlist_block = guard.read(0x2630)?;
        let previous_bar1 = guard.read(BAR1_BLOCK)?;
        let previous_userd_bar = guard.read(FIFO_USERD_BAR)?;
        if previous_bar1 & (1 << 31) != 0 || previous_userd_bar & (1 << 28) != 0 {
            return Err(-16);
        }
        let previous_mmu = [
            guard.read(FB_MMU_CTRL)?,
            guard.read(FB_MMU_BUFFER_SIZE)?,
            guard.read(FB_MMU_WRITE)?,
            guard.read(FB_MMU_READ)?,
        ];
        unsafe {
            nv_rs_bringup_note(guard.pci_token(), 0x4c47_0064, previous_runlist_block);
            nv_rs_bringup_note(guard.pci_token(), 0x4c47_0065, guard.read(0x204)?);
            nv_rs_bringup_note(guard.pci_token(), 0x4c47_0066, guard.read(PMC_ENABLE)?);
        }
        // USERD snooping uses one FIFO-wide BAR1 base. Borrow it only when
        // every runlist described by TOP is idle.
        for id in 0..16 {
            if runlists & (1 << id) != 0 {
                let status = guard.read(0x2284 + id * 8)?;
                if id == runlist || status & 0x0010_ffff != 0 {
                    unsafe { nv_rs_bringup_note(guard.pci_token(), 0x4c47_0061, status) };
                }
                if status & 0x0010_ffff != 0 {
                    return Err(-16);
                }
            }
        }
        Ok(Self {
            instance,
            data,
            chid: chid.ok_or(-16)?,
            userd_bar_va,
            runlist,
            runlist_address,
            previous_runlist_base,
            previous_runlist_block,
            previous_bar1,
            previous_userd_bar,
            previous_mmu,
        })
    }

    fn userd_offset(&self) -> u64 {
        u64::from(self.chid) * USERD_STRIDE
    }

    fn userd_pool(&self) -> u64 {
        self.mmu_buffers().1 + MMU_BUFFER_BYTES as u64
    }

    #[inline(never)]
    fn stage(&self, aperture: &mut Aperture<'_>) -> Result<(), i32> {
        let mut memory = ImageBuffer::allocate(SCRATCH_MAPPED_BYTES + PAGE as usize)?;
        let mut tables = ImageBuffer::allocate(GRAPHICS_INSTANCE_BYTES)?;
        let context_pointer = (GRAPHICS_VA + CONTEXT_PREFIX as u64) | 4;
        instance_image(
            self.instance,
            self.data,
            GRAPHICS_VA,
            SCRATCH_MAPPED_BYTES,
            context_pointer,
            tables.bytes_mut(),
        )?;

        // The GPFIFO precedes the graphics buffers. The runlist and the
        // FIFO-wide USERD pool use separate physical allocations.
        let gpfifo_va = GRAPHICS_VA + (GOLDEN_BUFFER_OFFSET - GPFIFO_BYTES) as u64;
        let userd = self.userd_pool() + self.userd_offset();
        let ramfc = tables.bytes_mut();
        // The working GP107 Nouveau channel uses this RAMFC variant with
        // the same signed graphics firmware as the probe.
        for (offset, value) in [
            (0x08, userd as u32),
            (0x0c, (userd >> 32) as u32),
            (0x10, 0xface),
            (0x30, 0xffff_f902),
            (0x48, gpfifo_va as u32),
            (0x4c, ((gpfifo_va >> 32) as u32) | (10 << 16)),
            (0x84, 0x2040_0000),
            (0x94, 0x3000_0001),
            (0x9c, 0x100),
            (0xac, 0x1f),
            (0xb8, 0xf800_0000),
            (0xe8, self.chid),
            (0xf8, 0x1000_3080),
            (0xfc, 0x1000_0010),
        ] {
            ramfc[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }

        let list = &mut memory.bytes_mut()[SCRATCH_MAPPED_BYTES..];
        use nv_rs_core::gpu::legacy_hal::fifo::encode_pascal_runlist_tsg;
        let group = encode_pascal_runlist_tsg(self.chid, 1, 3, 128).ok_or(-22)?;
        let entry = self.runlist_entry(self.instance)?;
        for (slot, value) in list[..16]
            .chunks_exact_mut(4)
            .zip(group.into_iter().chain(entry))
        {
            slot.copy_from_slice(&value.to_le_bytes());
        }
        write_image(aperture, self.data, memory.bytes())?;
        write_image(aperture, self.instance, tables.bytes())?;
        check_image(aperture, self.instance, tables.bytes())?;
        check_image(
            aperture,
            self.runlist_address,
            &memory.bytes()[SCRATCH_MAPPED_BYTES..][..16],
        )?;

        drop(tables);
        let bar_instance = self.runlist_address + PAGE;
        let mut bar_tables = ImageBuffer::allocate(USERD_INSTANCE_BYTES)?;
        instance_image(
            bar_instance,
            self.userd_pool(),
            self.userd_bar_va,
            USERD_POOL_BYTES,
            0,
            bar_tables.bytes_mut(),
        )?;
        write_image(aperture, bar_instance, bar_tables.bytes())?;
        check_image(aperture, bar_instance, bar_tables.bytes())?;

        let zero = ImageBuffer::allocate(MMU_BUFFER_BYTES)?;
        let (write, read) = self.mmu_buffers();
        write_image(aperture, write, zero.bytes())?;
        write_image(aperture, read, zero.bytes())?;
        check_image(aperture, write, zero.bytes())?;
        check_image(aperture, read, zero.bytes())?;
        for offset in (0..USERD_POOL_BYTES).step_by(MMU_BUFFER_BYTES) {
            let address = self.userd_pool() + offset as u64;
            write_image(aperture, address, zero.bytes())?;
            check_image(aperture, address, zero.bytes())?;
        }
        Ok(())
    }

    fn mmu_buffers(&self) -> (u64, u64) {
        let write = self.runlist_address + PAGE + USERD_INSTANCE_BYTES as u64;
        (write, write + MMU_BUFFER_BYTES as u64)
    }

    fn runlist_entry(&self, instance: u64) -> Result<[u32; 2], i32> {
        if instance == 0 || instance & (PAGE - 1) != 0 || instance >> 40 != 0 {
            return Err(-22);
        }
        nv_rs_core::gpu::legacy_hal::fifo::encode_pascal_runlist_channel([
            0,
            0,
            instance as u32 | self.chid,
            (instance >> 32) as u32,
        ])
        .ok_or(-22)
    }

    /// GP107's gm200 framebuffer initializes a read buffer and a write
    /// buffer before GR copies their addresses. The two 128 KiB buffers and
    /// per-instance big-page policy are the working Nouveau defaults for
    /// this firmware. Do not direct GPU transactions to the prior owner's
    /// buffers.
    #[inline(never)]
    fn configure_mmu(&self, guard: &mut LockedGpuRegisters) -> Result<(), i32> {
        let (write, read) = self.mmu_buffers();
        masked_write(guard, FB_MMU_CTRL, 0x1800, 0x1800)?;
        guard.write(FB_MMU_WRITE, (write >> 8) as u32)?;
        guard.write(FB_MMU_READ, (read >> 8) as u32)?;
        let size = ((MMU_BUFFER_BYTES >> 16) as u32) << 17;
        masked_write(guard, FB_MMU_BUFFER_SIZE, 0x60000, size)?;
        if guard.read(FB_MMU_CTRL)? & 0x1800 != 0x1800
            || guard.read(FB_MMU_WRITE)? != (write >> 8) as u32
            || guard.read(FB_MMU_READ)? != (read >> 8) as u32
            || guard.read(FB_MMU_BUFFER_SIZE)? & 0x60000 != size
        {
            return Err(-5);
        }
        unsafe { nv_rs_bringup_note(guard.pci_token(), 0x4c47_00b4, size) };
        invalidate_context_table(guard, self.instance + PAGE, false)
    }

    #[inline(never)]
    fn restore_mmu(&self, guard: &mut LockedGpuRegisters) -> Result<(), i32> {
        let [control, size, write, read] = self.previous_mmu;
        let write_back = guard.write(FB_MMU_WRITE, write);
        let read_back = guard.write(FB_MMU_READ, read);
        let size_back = masked_write(guard, FB_MMU_BUFFER_SIZE, 0x60000, size);
        let control_back = masked_write(guard, FB_MMU_CTRL, 0x1800, control);
        write_back.and(read_back).and(size_back).and(control_back)?;
        if guard.read(FB_MMU_CTRL)? & 0x1800 != control & 0x1800
            || guard.read(FB_MMU_WRITE)? != write
            || guard.read(FB_MMU_READ)? != read
            || guard.read(FB_MMU_BUFFER_SIZE)? & 0x60000 != size & 0x60000
        {
            return Err(-5);
        }
        unsafe { nv_rs_bringup_note(guard.pci_token(), 0x4c47_00b5, 1) };
        Ok(())
    }

    fn activate_bar1(aperture: &mut Aperture<'_>, instance: u64) -> Result<(), i32> {
        let block = 0x8000_0000 | (instance >> 12) as u32;
        aperture.guard.write(BAR1_BLOCK, block)?;
        wait_register(aperture.guard, BAR_BIND_STATUS, |value| value & 3 == 0)?;
        if aperture.guard.read(BAR1_BLOCK)? != block {
            return Err(-5);
        }
        invalidate_context_table(aperture.guard, instance + PAGE, true)
    }

    #[inline(never)]
    fn verify_bar1_word(
        aperture: &mut Aperture<'_>,
        page: u64,
        offset: u64,
        physical: u64,
        note: u32,
    ) -> Result<(), i32> {
        const MARKER: u32 = 0x719a_53ef;
        let pci = aperture.guard.pci_token();
        aperture.write(physical, MARKER)?;
        if aperture.read(physical)? != MARKER {
            return Err(-5);
        }
        let error = unsafe { nv_rs_pci_bar1_map(pci, page, PAGE) };
        if error != 0 {
            return Err(error);
        }
        let mut observed = 0;
        let error = unsafe { nv_rs_pci_bar1_read32(pci, offset, &mut observed) };
        unsafe {
            nv_rs_pci_bar1_unmap(pci);
            nv_rs_bringup_note(pci, note, observed);
        }
        aperture.write(physical, 0)?;
        if error != 0 {
            return Err(error);
        }
        if aperture.read(physical)? != 0 || observed != MARKER {
            return Err(-5);
        }
        Ok(())
    }

    #[inline(never)]
    fn bind_userd_bar(&self, aperture: &mut Aperture<'_>) -> Result<(), i32> {
        // Prove that the hub can walk the actual graphics PDB and read the
        // context page before asking FECS to access the same mapping.
        Self::activate_bar1(aperture, self.instance)?;
        let context_va = GRAPHICS_VA + CONTEXT_PREFIX as u64;
        let context = self.data + CONTEXT_PREFIX as u64;
        Self::verify_bar1_word(aperture, context_va, 0, context, 0x4c47_00b6)?;
        let last_page = SCRATCH_MAPPED_BYTES as u64 - PAGE;
        Self::verify_bar1_word(
            aperture,
            GRAPHICS_VA + last_page,
            0,
            self.data + last_page,
            0x4c47_00ba,
        )?;

        Self::activate_bar1(aperture, self.runlist_address + PAGE)?;
        let userd_bar = 0x1000_0000 | (self.userd_bar_va >> 12) as u32;
        aperture.guard.write(FIFO_USERD_BAR, userd_bar)?;
        if aperture.guard.read(FIFO_USERD_BAR)? != userd_bar {
            return Err(-5);
        }
        // Verify the active channel and the first and last slot of the pool.
        for (offset, note) in [
            (self.userd_offset(), 0x4c47_0069),
            (0, 0x4c47_00c1),
            (u64::from(USERD_CHANNELS - 1) * USERD_STRIDE, 0x4c47_00c2),
        ] {
            let marker = offset + USERD_STRIDE - 4;
            Self::verify_bar1_word(
                aperture,
                self.userd_bar_va + (marker & !(PAGE - 1)),
                marker % PAGE,
                self.userd_pool() + marker,
                note,
            )?;
        }
        Ok(())
    }

    fn publish(&self, guard: &mut LockedGpuRegisters) -> Result<(), i32> {
        self.publish_instance(guard, self.instance)
    }

    fn publish_instance(&self, guard: &mut LockedGpuRegisters, instance: u64) -> Result<(), i32> {
        use nv_rs_core::gpu::gr_golden::inst_block_word_vidmem;

        let control = 0x800000 + self.chid * 8;
        // The outgoing driver may leave the graphics runlist blocked. Enable
        // only this runlist while the probe owns it (Nouveau gk104_runl_allow).
        masked_write(guard, 0x2630, 1 << self.runlist, 0)?;
        let _ = guard.read(0x2630)?;
        self.note_fifo_state(guard, 0x4c47_0070)?;
        guard.write(control, inst_block_word_vidmem(instance))?;
        self.note_fifo_state(guard, 0x4c47_0080)?;
        if guard.read(control)? & 0x8000_0000 == 0 {
            return Err(-5);
        }
        masked_write(guard, control + 4, 0x400, 0x400)?;
        let submitted = self.submit(guard, 2);
        if submitted.is_err() {
            self.note_fifo_state(guard, 0x4c47_0090)?;
            unsafe {
                nv_rs_bringup_note(
                    guard.pci_token(),
                    0x4c47_0067,
                    guard.read(0x2284 + self.runlist * 8)?,
                );
                nv_rs_bringup_note(guard.pci_token(), 0x4c47_0068, guard.read(0x2100)?);
            }
        }
        submitted?;
        let status = guard.read(0x2284 + self.runlist * 8)?;
        unsafe { nv_rs_bringup_note(guard.pci_token(), 0x4c47_0063, status) };
        if status & 0xffff != 2 || guard.read(control)? & 0x8000_0000 == 0 {
            return Err(-5);
        }
        unsafe {
            nv_rs_bringup_note(
                guard.pci_token(),
                0x4c47_0060,
                self.runlist << 16 | self.chid,
            )
        };
        Ok(())
    }

    fn note_fifo_state(&self, guard: &mut LockedGpuRegisters, code: u32) -> Result<(), i32> {
        let control = 0x800000 + self.chid * 8;
        for (index, register) in [
            0x2100,
            0x252c,
            control,
            control + 4,
            0x2a04,
            0x2270,
            0x2280 + self.runlist * 8,
            0x2284 + self.runlist * 8,
        ]
        .into_iter()
        .enumerate()
        {
            let value = guard.read(register)?;
            unsafe { nv_rs_bringup_note(guard.pci_token(), code + index as u32, value) };
        }
        Ok(())
    }

    fn submit(&self, guard: &mut LockedGpuRegisters, entries: u32) -> Result<(), i32> {
        let pending = 0x2284 + self.runlist * 8;
        wait_register(guard, pending, |value| value & 0x0010_0000 == 0)?;
        guard.write(0x2270, (self.runlist_address >> 12) as u32)?;
        guard.write(0x2274, (self.runlist << 20) | entries)?;
        wait_register(guard, pending, |value| value & 0x0010_0000 == 0)
    }

    #[inline(never)]
    fn stop(&self, guard: &mut LockedGpuRegisters) -> Result<(), i32> {
        self.preempt_and_detach(guard)?;
        let mask = 1 << self.runlist;
        guard.write(0x2270, self.previous_runlist_base)?;
        masked_write(guard, 0x2630, mask, self.previous_runlist_block)?;
        if guard.read(0x2270)? != self.previous_runlist_base
            || guard.read(0x2630)? & mask != self.previous_runlist_block & mask
        {
            return Err(-5);
        }
        guard.write(FIFO_USERD_BAR, self.previous_userd_bar)?;
        guard.write(BAR1_BLOCK, self.previous_bar1)?;
        wait_register(guard, BAR_BIND_STATUS, |value| value & 3 == 0)?;
        if guard.read(FIFO_USERD_BAR)? != self.previous_userd_bar
            || guard.read(BAR1_BLOCK)? != self.previous_bar1
        {
            return Err(-5);
        }
        unsafe { nv_rs_bringup_note(guard.pci_token(), 0x4c47_006a, 1) };
        Ok(())
    }

    fn preempt_and_detach(&self, guard: &mut LockedGpuRegisters) -> Result<(), i32> {
        let control = 0x800000 + self.chid * 8;
        if guard.read(control)? & 0x8000_0000 == 0
            && guard.read(0x2284 + self.runlist * 8)? & 0x0010_ffff == 0
        {
            guard.write(control, 0)?;
            return if guard.read(control)? == 0 {
                Ok(())
            } else {
                Err(-5)
            };
        }
        masked_write(guard, control + 4, 0x800, 0x800)?;
        // GP100 uses hardware channel groups. Preempt this TSG and wait for
        // Host to drain it before removing the runlist and clearing CCSR.
        let preempt = guard
            .write(0x2634, 0x0100_0000 | self.chid)
            .and_then(|()| wait_register(guard, 0x2634, |value| value & 0x0010_0000 == 0));
        self.submit(guard, 0)?;
        preempt?;
        guard.write(control, 0)?;
        let detached = guard.read(control)? & 0x8000_0000 == 0;
        let empty = guard.read(0x2284 + self.runlist * 8)? & 0x0010_ffff == 0;
        guard.write(0x2270, self.previous_runlist_base)?;
        if !detached || !empty {
            return Err(-5);
        }
        unsafe { nv_rs_bringup_note(guard.pci_token(), 0x4c47_0062, self.chid) };
        Ok(())
    }
}

/// Parse the GP107 TOP engine records the same way as Nouveau's gk104 TOP reader.
fn gr_runlists(guard: &mut LockedGpuRegisters) -> Result<(u32, u32), i32> {
    let mut runlist = None;
    let mut engine = None;
    let mut graphics = None;
    let mut runlists = 0;
    for index in 0..64 {
        let entry = guard.read(0x22700 + index * 4)?;
        match entry & 3 {
            0 => continue,
            2 if entry & 0x10 != 0 => runlist = Some((entry >> 21) & 15),
            3 => engine = Some((entry >> 2) & 0x1fff_ffff),
            _ => (),
        }
        if entry & 0x8000_0000 == 0 {
            if let Some(id) = runlist {
                runlists |= 1 << id;
                if engine == Some(0) {
                    graphics = Some(id);
                }
            }
            runlist = None;
            engine = None;
        }
    }
    Ok((graphics.ok_or(-19)?, runlists))
}

/// GP107 uses the gf100 FECS reset sequence under the GR front-end power
/// override, as observed during Nouveau context generation on this device.
#[inline(never)]
fn reset_context_switch(guard: &mut LockedGpuRegisters) -> Result<(), i32> {
    const FRONT_END_POWER: u32 = 0x404170;
    const CONTEXT_RESET: u32 = FECS + 0x614;
    guard.write(FRONT_END_POWER, 0x12)?;
    let reset = (|| {
        wait_register(guard, FRONT_END_POWER, |value| value & 0x10 == 0)?;
        guard.write(CONTEXT_RESET, 0x70)?;
        unsafe { nv_rs_os_busy_us(10) };
        masked_write(guard, CONTEXT_RESET, 0x700, 0x700)?;
        unsafe { nv_rs_os_busy_us(10) };
        let readback = guard.read(CONTEXT_RESET)?;
        unsafe { nv_rs_bringup_note(guard.pci_token(), 0x4c47_006c, readback) };
        if readback & 0x770 != 0x770 {
            return Err(-5);
        }
        Ok(())
    })();
    let automatic = guard
        .write(FRONT_END_POWER, 0x10)
        .and_then(|()| wait_register(guard, FRONT_END_POWER, |value| value & 0x10 == 0));
    reset.and(automatic)
}

/// Bind and save the inactive context. The caller owns the empty channel and
/// stops both FIFO and GR before restoring this instance and backing pages.

#[inline(never)]
fn verify_context_transfer(
    aperture: &mut Aperture<'_>,
    channel: &ScratchChannel,
    main_bytes: usize,
    graphics: &NonContextInit,
) -> Result<ImageBuffer, i32> {
    use nv_rs_core::gpu::gr_fecs_start::FECS_HOST_INTERRUPT_ENABLE;
    use nv_rs_core::gpu::gr_golden::{
        inst_block_word_vidmem, FECS_METHOD_BIND, FECS_METHOD_GOLDEN_SAVE,
    };
    if !(0x1000..=CONTEXT_LIMIT).contains(&main_bytes) || main_bytes & 3 != 0 {
        return Err(-22);
    }

    let pci = aperture.guard.pci_token();
    unsafe { nv_rs_bringup_note(pci, 0x4c47_0051, main_bytes as u32) };
    aperture.guard.write(0x70000, 1)?;
    wait_register(aperture.guard, 0x70000, |value| value & 2 == 0)?;
    unsafe {
        nv_rs_bringup_note(
            pci,
            0x4c47_006f,
            (GRAPHICS_VA + CONTEXT_PREFIX as u64) as u32,
        )
    };
    reset_context_switch(aperture.guard)?;
    aperture.guard.write(0x40802c, 1)?;
    unsafe { nv_rs_bringup_note(pci, 0x4c47_0052, 1) };
    let interrupt = aperture.guard.read(FECS_HOST_INTERRUPT_ENABLE)?;
    unsafe { nv_rs_bringup_note(pci, 0x4c47_006e, interrupt) };
    let instance_word = inst_block_word_vidmem(channel.instance);
    context_method(aperture.guard, FECS_METHOD_BIND, instance_word, 0x10, 0x20)?;
    aperture.write(channel.data + 0x1c, 1)?;
    if aperture.read(channel.data + 0x1c)? != 1 {
        return Err(-5);
    }
    graphics.initialize_context(aperture.guard, GRAPHICS_VA + GOLDEN_BUFFER_OFFSET as u64)?;
    context_method(aperture.guard, FECS_METHOD_GOLDEN_SAVE, instance_word, 1, 2)?;
    masked_write(aperture.guard, FECS + 0xb00, 0x8000_0000, 0)?;

    let mut changed = 0;
    let image = channel.data + CONTEXT_PREFIX as u64;
    for offset in (0..main_bytes).step_by(4) {
        if aperture.read(image + offset as u64)? != 0 {
            changed += 1;
        }
    }
    unsafe { nv_rs_bringup_note(pci, 0x4c47_005a, changed) };
    if changed == 0 {
        return Err(-5);
    }
    verify_context_reuse(aperture, channel, main_bytes)
}

/// Exercise a real GR operation using a private copy of the saved MAIN image.
/// The second instance reuses the scratch VMM, keeping its global buffer VAs
/// unchanged. The transaction owns both instances and preempts their shared
/// channel slot before restoring the framebuffer.
#[inline(never)]
fn verify_context_reuse(
    aperture: &mut Aperture<'_>,
    channel: &ScratchChannel,
    main_bytes: usize,
) -> Result<ImageBuffer, i32> {
    const REUSE_INSTANCE_OFFSET: u64 = 0x20000;
    const PUSH_OFFSET: u64 = 0x40000;
    const OUTPUT_OFFSET: u64 = 0x41000;
    const MARKER: u32 = 0x51c0_da42;
    let image = channel.data + CONTEXT_PREFIX as u64;
    let clone_offset = CONTEXT_PREFIX as u64 + (main_bytes as u64).div_ceil(PAGE) * PAGE;
    let ring_offset = (GOLDEN_BUFFER_OFFSET - GPFIFO_BYTES) as u64;
    if clone_offset + main_bytes as u64 > ring_offset {
        return Err(-22);
    }

    channel.preempt_and_detach(aperture.guard)?;
    let mut original = ImageBuffer::allocate(main_bytes)?;
    read_snapshot(aperture, image, original.bytes_mut())?;
    let mut clone = ImageBuffer::allocate(main_bytes)?;
    read_snapshot(aperture, image, clone.bytes_mut())?;
    // Signed-firmware header fields from Nouveau gf100_gr_chan_bind. This
    // scratch VMM retains the original global buffer addresses, so the
    // graphics context needs no per-channel register patches.
    for &(field, value) in &CLONED_CONTEXT_HEADER {
        clone.bytes_mut()[field..field + 4].copy_from_slice(&value.to_le_bytes());
    }
    write_image(aperture, channel.data + clone_offset, clone.bytes())?;
    check_image(aperture, channel.data + clone_offset, clone.bytes())?;

    let instance = channel.data + REUSE_INSTANCE_OFFSET;
    let mut ramin = ImageBuffer::allocate(PAGE as usize)?;
    read_snapshot(aperture, channel.instance, ramin.bytes_mut())?;
    let context = (GRAPHICS_VA + clone_offset) | 4;
    ramin.bytes_mut()[0x210..0x218].copy_from_slice(&context.to_le_bytes());
    write_image(aperture, instance, ramin.bytes())?;
    check_image(aperture, instance, ramin.bytes())?;
    let [id, pointer] = channel.runlist_entry(instance)?;
    aperture.write(channel.runlist_address + 8, id)?;
    aperture.write(channel.runlist_address + 12, pointer)?;
    if aperture.read(channel.runlist_address + 8)? != id
        || aperture.read(channel.runlist_address + 12)? != pointer
    {
        return Err(-5);
    }

    let output = channel.data + OUTPUT_OFFSET;
    if aperture.read(output)? != 0 {
        return Err(-5);
    }
    // C1C0 on compute subchannel 1. Set the object, write one pitched DMA
    // line from inline data, then wait for the engine to go idle.
    let push = [
        0x2001_2000,
        0xc1c0,
        0x2001_2040,
        0,
        0x2005_2060,
        4,
        1,
        0,
        (GRAPHICS_VA + OUTPUT_OFFSET) as u32,
        4,
        0x2002_206c,
        0x11,
        MARKER,
        0x2001_2044,
        0,
    ];
    for (index, word) in push.iter().enumerate() {
        aperture.write(channel.data + PUSH_OFFSET + index as u64 * 4, *word)?;
    }
    let ring = channel.data + ring_offset;
    aperture.write(ring, (GRAPHICS_VA + PUSH_OFFSET) as u32)?;
    aperture.write(ring + 4, (push.len() as u32) << 10)?;
    aperture.guard.write(0x70000, 1)?;
    wait_register(aperture.guard, 0x70000, |value| value & 2 == 0)?;
    channel.publish_instance(aperture.guard, instance)?;
    submit_context_probe(aperture, channel, instance, output, MARKER)?;
    check_image(aperture, image, original.bytes())?;
    unsafe { nv_rs_bringup_note(aperture.guard.pci_token(), 0x4c47_00bf, MARKER) };
    Ok(original)
}

#[inline(never)]
fn submit_context_probe(
    aperture: &mut Aperture<'_>,
    channel: &ScratchChannel,
    instance: u64,
    output: u64,
    marker: u32,
) -> Result<(), i32> {
    use nv_rs_core::gpu::gr_golden::inst_block_word_vidmem;
    let pci = aperture.guard.pci_token();
    let userd = channel.userd_offset();
    let page = channel.userd_bar_va + (userd & !(PAGE - 1));
    let status = unsafe { nv_rs_pci_bar1_map(pci, page, PAGE) };
    if status != 0 {
        return Err(status);
    }
    let result = (|| {
        let get_offset = userd % PAGE + 0x88;
        let put_offset = userd % PAGE + 0x8c;
        let read_userd = |offset| {
            let mut value = 0;
            let error = unsafe { nv_rs_pci_bar1_read32(pci, offset, &mut value) };
            if error == 0 {
                Ok(value)
            } else {
                Err(error)
            }
        };
        if read_userd(get_offset)? != 0 || read_userd(put_offset)? != 0 {
            return Err(-5);
        }
        let status = unsafe { nv_rs_pci_bar1_write32(pci, put_offset, 1) };
        if status != 0 {
            return Err(status);
        }
        let mut clock = crate::clock::LinuxClock;
        let start = clock.monotonic_ns();
        loop {
            if aperture.guard.read(0x400100)? != 0
                || aperture.guard.read(0x25a0)? != 0
                || aperture.guard.read(0x259c)? != 0
            {
                return Err(-5);
            }
            if aperture.read(output)? == marker && read_userd(get_offset)? == 1 {
                break;
            }
            if clock.monotonic_ns().wrapping_sub(start) >= 750_000_000 {
                return Err(-110);
            }
            unsafe { nv_rs_os_schedule_tick() };
        }
        if aperture.guard.read(FECS + 0xb00)? != inst_block_word_vidmem(instance) {
            return Err(-5);
        }
        Ok(())
    })();
    unsafe { nv_rs_pci_bar1_unmap(pci) };
    result
}

/// A runtime error with or without verified quiescence of the upstream owner.
pub(crate) enum Gp107RuntimeError {
    Clean(i32),
    Uncertain(i32),
}

// The registry lock protects these stable reservations. Active firmware work
// uses the per-GPU register lock and runs without the registry lock held.
struct FirmwareReservations(UnsafeCell<[FirmwareSlot; crate::gpu_registry::MAX_GPUS]>);
unsafe impl Sync for FirmwareReservations {}

#[derive(Clone, Copy)]
struct FirmwareSlot {
    pci: *mut c_void,
    retained: *mut u8,
}

const EMPTY_SLOT: FirmwareSlot = FirmwareSlot {
    pci: core::ptr::null_mut(),
    retained: core::ptr::null_mut(),
};

static FIRMWARE_RESERVATIONS: FirmwareReservations =
    FirmwareReservations(UnsafeCell::new([EMPTY_SLOT; crate::gpu_registry::MAX_GPUS]));

fn with_reservations<T>(access: impl FnOnce(&mut [FirmwareSlot]) -> T) -> T {
    let flags = unsafe { nv_rs_gpu_registry_lock() };
    let result = access(unsafe { &mut *FIRMWARE_RESERVATIONS.0.get() });
    unsafe { nv_rs_gpu_registry_unlock(flags) };
    result
}

pub(crate) fn is_quarantined(pci: *mut c_void) -> bool {
    !pci.is_null()
        && with_reservations(|slots| {
            slots
                .iter()
                .any(|slot| slot.pci == pci && !slot.retained.is_null())
        })
}

struct FirmwareReservation(usize);

impl FirmwareReservation {
    fn claim(pci: *mut c_void) -> Result<Self, i32> {
        with_reservations(|slots| {
            if pci.is_null() || slots.iter().any(|slot| slot.pci == pci) {
                return Err(-16);
            }
            let index = slots
                .iter()
                .position(|slot| slot.pci.is_null())
                .ok_or(-16)?;
            slots[index].pci = pci;
            Ok(Self(index))
        })
    }

    fn retain(&self, allocation: ImageBuffer) {
        // A normal runtime worker is joined by PCI removal and does not pin
        // the module. Quarantine needs a separate pin while the module is live.
        unsafe extern "C" {
            fn nv_rs_gpu_module_get() -> bool;
        }
        let _ = unsafe { nv_rs_gpu_module_get() };
        with_reservations(|slots| slots[self.0].retained = allocation.ptr.as_ptr());
        // Preserve the exact backing and the rollback state. A caller that
        // observes quarantine must keep the GPU owner from being removed.
        core::mem::forget(allocation);
    }
}

impl Drop for FirmwareReservation {
    fn drop(&mut self) {
        with_reservations(|slots| {
            if slots[self.0].retained.is_null() {
                slots[self.0] = EMPTY_SLOT;
            }
        });
    }
}

/// A failed clock boot can fall back only before the runtime callback and
/// after the prior voltage, FLL registers, and firmware mappings are restored.
#[derive(Clone, Copy)]
pub(crate) enum Gp107ClockRunError {
    Fallback(i32),
    Fatal(i32),
}

impl From<i32> for Gp107ClockRunError {
    fn from(error: i32) -> Self {
        Self::Fatal(error)
    }
}

pub(crate) struct RuntimeClockBoard(pmu::BoardGroups);

/// Load clock inputs in sleepable context. The board image comes from ACPI
/// _ROM, so an unusable PCI ROM BAR does not prevent clock setup.
#[inline(never)]
pub(crate) fn prepare_runtime_clock(
    lease: &GpuLease,
    shadow: u64,
    chip: ChipId,
) -> Result<(PreparedFirmware, RuntimeClockBoard), i32> {
    let mut guard = unsafe { lease.lock_register_io()? };
    let pci = guard.pci_token();
    let gp102 = chip == ChipId::Gp102;
    // Entry/exit markers: W12 saw the runtime-clock -95 without being able to tell whether this
    // function was even called (4c4701b9 = entered, 4c4701ba = returned Ok).
    unsafe {
        nv_rs_bringup_note(
            guard.pci_token(),
            0x4c47_01b9,
            u32::from(u8::from(gp102)) | (guard.read(0x0008_8000).unwrap_or(0) << 8),
        )
    };
    if gp102 {
        unsafe extern "C" {
            fn nv_rs_gp102_runtime_clock_p40() -> bool;
        }
        let pci_id = guard.read(0x0008_8000)?;
        if !nv_rs_core::gpu::gp10x_mclk_p0::runtime_clock_gp102_admitted(pci_id, unsafe {
            nv_rs_gp102_runtime_clock_p40()
        }) {
            // The board, not the error text, decides: this used to be a hard `!= 0x1b06_10de`.
            unsafe { nv_rs_bringup_note(guard.pci_token(), 0x4c47_01b8, pci_id) };
            return Err(-95);
        }
    }
    // Progress markers (4c4701bc = step about to run). W14 proved this function is entered and
    // never returns Ok; the last marker before the 4c4701b5 error names the failing step.
    unsafe { nv_rs_bringup_note(pci, 0x4c47_01bc, 1) };
    let fuses = pmu::read_vin_fuses(&mut guard, gp102)?;
    unsafe { nv_rs_bringup_note(pci, 0x4c47_01bc, 2) };
    let debug = guard.read(PMU + 0xc08)? & (1 << 20) != 0;
    let registers = PmuFirmwareRegisters {
        pmu_hwcfg: guard.read(PMU + 0x108)?,
        sec2_hwcfg: guard.read(SEC2 + 0x108)?,
        dpu_hwcfg: guard.read(0x62_7108)?,
    };
    drop(guard);
    let protected = shadow.checked_add(u64::from(PMU_REGION_BYTES)).ok_or(-22)?;
    unsafe { nv_rs_bringup_note(pci, 0x4c47_01bc, 3) };
    let board = match unsafe { pmu::BoardGroups::from_acpi(pci, &fuses, gp102) } {
        Ok(board) => board,
        Err(_) if gp102 => {
            let mut guard = unsafe { lease.lock_register_io()? };
            pmu::BoardGroups::from_prom(&mut guard, &fuses)?
        }
        Err(error) => return Err(error),
    };
    unsafe { nv_rs_bringup_note(pci, 0x4c47_01bc, 4) };
    let firmware = unsafe { prepare_image(chip, pci, shadow, protected, debug, Some(registers))? };
    unsafe { nv_rs_bringup_note(pci, 0x4c47_01ba, 1) };
    Ok((firmware, RuntimeClockBoard(board)))
}

pub(crate) struct RuntimeClockControl<'lease, 'runtime> {
    lease: &'lease GpuLease,
    session: &'runtime mut pmu::Session,
    clock: &'runtime mut pmu::RuntimeClock,
    aperture_lost: bool,
}

impl RuntimeClockControl<'_, '_> {
    pub(crate) fn is_blocked(&mut self) -> bool {
        self.aperture_lost || self.clock.has_pending_rollback()
    }

    pub(crate) fn service(&mut self, request: Option<[u32; 5]>) -> u32 {
        if let Some([client, handle, _, _, destroy]) = request {
            if destroy != 0 {
                return self
                    .clock
                    .destroy(client, handle, self.lease.pci_token())
                    .err()
                    .map_or(0, |status| status.0);
            }
        }
        if self.aperture_lost || (request.is_some() && self.clock.has_pending_rollback()) {
            return 0x40;
        }
        let pci = self.lease.pci_token();
        let mut guard = match unsafe { self.lease.lock_register_io() } {
            Ok(guard) => guard,
            Err(error) => {
                unsafe { nv_rs_bringup_note(pci, 0x4c47_01c8, error as u32) };
                return 0x40;
            }
        };
        let mut aperture = Aperture::open_shared(&mut guard);
        let result = self
            .session
            .service_runtime_clock(&mut aperture, self.clock, request);
        if let Err(error) = aperture.close() {
            unsafe { nv_rs_bringup_note(pci, 0x4c47_01bc, error as u32) };
            self.aperture_lost = true;
            return 0xffff;
        }
        result.err().map_or(0, |status| status.0)
    }
}

impl PreparedFirmware {
    /// Run with the verified golden context and its globals resident. The
    /// callback owns runtime BAR1 and must return only after unpublishing it.
    #[inline(never)]
    pub(crate) fn run_runtime(
        self,
        lease: &GpuLease,
        shadow: u64,
        fb_bytes: u64,
        graphics: &NonContextInit,
        run: impl FnOnce(&Gp107RuntimeResources, Option<ImageBuffer>) -> Result<(), Gp107RuntimeError>,
    ) -> Result<(), i32> {
        self.run_runtime_inner(
            lease,
            shadow,
            fb_bytes,
            graphics,
            None,
            |resources, golden, _| run(resources, golden),
        )
        .map_err(|err| match err {
            Gp107ClockRunError::Fallback(error) | Gp107ClockRunError::Fatal(error) => error,
        })
    }

    #[inline(never)]
    pub(crate) fn run_runtime_with_clock(
        self,
        lease: &GpuLease,
        shadow: u64,
        fb_bytes: u64,
        graphics: &NonContextInit,
        board: &RuntimeClockBoard,
        run: impl FnOnce(
            &Gp107RuntimeResources,
            Option<ImageBuffer>,
            &mut RuntimeClockControl<'_, '_>,
        ) -> Result<(), Gp107RuntimeError>,
    ) -> Result<(), Gp107ClockRunError> {
        self.run_runtime_inner(
            lease,
            shadow,
            fb_bytes,
            graphics,
            Some(board),
            |resources, golden, control| {
                run(
                    resources,
                    golden,
                    control.ok_or(Gp107RuntimeError::Clean(-5))?,
                )
            },
        )
    }

    #[inline(never)]
    fn run_runtime_inner(
        self,
        lease: &GpuLease,
        shadow: u64,
        fb_bytes: u64,
        graphics: &NonContextInit,
        board: Option<&RuntimeClockBoard>,
        run: impl FnOnce(
            &Gp107RuntimeResources,
            Option<ImageBuffer>,
            Option<&mut RuntimeClockControl<'_, '_>>,
        ) -> Result<(), Gp107RuntimeError>,
    ) -> Result<(), Gp107ClockRunError> {
        use Gp107ClockRunError::{Fallback, Fatal};
        let pci = lease.pci_token();
        let owner_lease = lease.try_clone().map_err(Fatal)?;
        let reservation = FirmwareReservation::claim(pci).map_err(Fatal)?;
        let allocation =
            ImageBuffer::allocate(core::mem::size_of::<ActiveAcrCycle>()).map_err(Fatal)?;
        let owner = allocation.ptr.cast::<ActiveAcrCycle>().as_ptr();
        let mut guard = unsafe { lease.lock_register_io() }.map_err(Fatal)?;
        let pmu_baseline = if board.is_some() {
            Some(pmu::read_clock_state(&mut guard, board.is_some_and(|board| board.0.is_gp102())).map_err(|error| Fallback(pmu::errno(error)))?)
        } else {
            None
        };
        let mut aperture = Aperture::open(&mut guard).map_err(Fatal)?;
        if let Err(error) = unsafe {
            ActiveAcrCycle::prepare_into(
                owner,
                self,
                &mut aperture,
                shadow,
                fb_bytes,
                owner_lease,
                pmu_baseline,
            )
        } {
            return aperture.close().map_err(Fatal).and(Err(error));
        }
        let cycle = unsafe { &mut *owner };

        let started = cycle.start(&mut aperture, graphics, board);
        let early_failure = match started {
            Ok(()) => None,
            Err(pmu::StartError::Init(error)) => Some(
                cycle
                    .restore(&mut aperture)
                    .map_err(Fatal)
                    .and(Err(Fallback(error))),
            ),
            Err(pmu::StartError::Stop(error)) => Some(Err(Fatal(error))),
        };
        if let Err(error) = aperture.close() {
            reservation.retain(allocation);
            return Err(Fatal(error));
        }
        drop(guard);

        if let Some(result) = early_failure {
            if matches!(result, Err(Fatal(_))) {
                reservation.retain(allocation);
            } else {
                unsafe { owner.drop_in_place() };
            }
            return result;
        }

        let mut aperture_lost = false;
        let result = cycle
            .resources()
            .map_err(Gp107RuntimeError::Clean)
            .and_then(|resources| {
                let golden = cycle.state.golden_image.take();
                let mut control = cycle.clock.as_mut().and_then(|clock| {
                    cycle.pmu.as_mut().map(|session| RuntimeClockControl {
                        lease,
                        session: session.get(),
                        clock,
                        aperture_lost: false,
                    })
                });
                let result = run(&resources, golden, control.as_mut());
                aperture_lost = control.is_some_and(|control| control.aperture_lost);
                result
            });
        if let Err(Gp107RuntimeError::Uncertain(error)) = result {
            reservation.retain(allocation);
            return Err(Fatal(error));
        }
        if aperture_lost {
            reservation.retain(allocation);
            return Err(Fatal(-5));
        }
        if let Err(error) = cycle.stop(lease) {
            unsafe { nv_rs_bringup_note(pci, 0x4c47_01bf, error as u32) };
            reservation.retain(allocation);
            return Err(Fatal(error));
        }
        unsafe { owner.drop_in_place() };
        result.map_err(|error| {
            Fatal(match error {
                Gp107RuntimeError::Clean(error) | Gp107RuntimeError::Uncertain(error) => error,
            })
        })
    }
}

struct ActiveAcrCycle {
    firmware: PreparedFirmware,
    shadow: u64,
    code: u64,
    instance: u64,
    scratch: u64,
    unload_image: ImageBuffer,
    page_tables: ImageBuffer,
    original: ImageBuffer,
    before: [(u64, u64); 2],
    sec2_mask: u32,
    sec2_pmc: u32,
    state: AcrState,
    flush: ContextFlushPage,
    pmu: Option<pmu::SessionStorage>,
    pmu_running: bool,
    clock: Option<pmu::RuntimeClock>,
    pmu_baseline: Option<pmu::ClockState>,
    _owner_lease: GpuLease,
}

impl ActiveAcrCycle {
    #[inline(never)]
    unsafe fn prepare_into(
        owner: *mut Self,
        firmware: PreparedFirmware,
        aperture: &mut Aperture<'_>,
        shadow: u64,
        fb_bytes: u64,
        owner_lease: GpuLease,
        pmu_baseline: Option<pmu::ClockState>,
    ) -> Result<(), Gp107ClockRunError> {
        let staged = core::mem::ManuallyDrop::new(Self::prepare(
            firmware,
            aperture,
            shadow,
            fb_bytes,
            owner_lease,
            pmu_baseline,
        ));
        match &*staged {
            Ok(cycle) => unsafe {
                unsafe extern "C" {
                    fn nv_rs_copy_owned(
                        destination: *mut c_void,
                        source: *const c_void,
                        bytes: usize,
                    );
                }
                // Move the owner into the aligned allocation without emitting a
                // Rust memcpy through the GOT. The source is not dropped.
                nv_rs_copy_owned(
                    owner.cast(),
                    (cycle as *const ActiveAcrCycle).cast(),
                    core::mem::size_of::<ActiveAcrCycle>(),
                );
                Ok(())
            },
            Err(error) => Err(*error),
        }
    }

    #[inline(never)]
    fn prepare(
        firmware: PreparedFirmware,
        aperture: &mut Aperture<'_>,
        shadow: u64,
        fb_bytes: u64,
        owner_lease: GpuLease,
        pmu_baseline: Option<pmu::ClockState>,
    ) -> Result<Self, Gp107ClockRunError> {
        let with_pmu = pmu_baseline.is_some();
        let region = if with_pmu {
            PMU_REGION_BYTES
        } else {
            REGION_BYTES
        };
        if firmware.shadow.size != region as usize {
            return Err(Gp107ClockRunError::Fatal(-22));
        }
        let protected = shadow.checked_add(u64::from(region)).ok_or(-22)?;
        let code = protected.checked_add(u64::from(region)).ok_or(-22)?;
        let instance = code.checked_add(ACR_CODE_BYTES as u64).ok_or(-22)?;
        let firmware_end = instance.checked_add(INSTANCE_BYTES as u64).ok_or(-22)?;
        let framebuffer = if with_pmu {
            Some(Framebuffer::place(firmware_end, fb_bytes).map_err(|_| -28)?)
        } else {
            None
        };
        let scratch = framebuffer
            .as_ref()
            .map_or(firmware_end, |allocation| allocation.end);
        let end = scratch.checked_add(SCRATCH_BYTES as u64).ok_or(-22)?;
        if shadow & u64::from(REGION_BYTES - 1) != 0 || end > fb_bytes {
            return Err(Gp107ClockRunError::Fatal(-22));
        }

        let before = wpr_bounds(aperture.guard)?;
        if before
            .iter()
            .any(|&(lo, hi)| hi >= lo && (hi != 0 || lo != 0))
        {
            return Err(Gp107ClockRunError::Fatal(-16));
        }
        avoid_protected(aperture.guard, shadow, end)?;
        let sec2_mask = engine_pmc_mask(aperture.guard, 0x0d)?;
        let sec2_pmc = aperture.guard.read(PMC_ENABLE)?;
        let pmu_debug = aperture.guard.read(PMU + 0xc08)? & (1 << 20) != 0;
        let unload = AcrFirmware::parse(firmware.unload.bytes(), firmware.unload_boot.bytes())
            .map_err(|_| -22)?;
        let mut unload_image = ImageBuffer::allocate(unload.image_size())?;
        unload
            .prepare_unload(pmu_debug, unload_image.bytes_mut())
            .map_err(|_| -22)?;
        let mut page_tables = ImageBuffer::allocate(INSTANCE_BYTES)?;
        let code_bytes = firmware.load.size.max(unload.image_size());
        instance_image(
            instance,
            code,
            CODE_VA,
            code_bytes,
            0,
            page_tables.bytes_mut(),
        )?;
        let mut original = ImageBuffer::allocate((end - shadow) as usize).map_err(|error| {
            if with_pmu {
                Gp107ClockRunError::Fallback(error)
            } else {
                Gp107ClockRunError::Fatal(error)
            }
        })?;
        read_snapshot(aperture, shadow, original.bytes_mut())?;
        let pmu = framebuffer
            .map(pmu::SessionStorage::allocate)
            .transpose()
            .map_err(Gp107ClockRunError::Fallback)?;
        let flush = ContextFlushPage::allocate(aperture.guard)?;
        Ok(Self {
            firmware,
            shadow,
            code,
            instance,
            scratch,
            unload_image,
            page_tables,
            original,
            before,
            sec2_mask,
            sec2_pmc,
            state: AcrState::default(),
            flush,
            pmu,
            pmu_running: false,
            clock: None,
            pmu_baseline,
            _owner_lease: owner_lease,
        })
    }

    #[inline(never)]
    fn start(
        &mut self,
        aperture: &mut Aperture<'_>,
        graphics: &NonContextInit,
        board: Option<&RuntimeClockBoard>,
    ) -> Result<(), pmu::StartError> {
        self.load_acr(aperture).map_err(pmu::StartError::Init)?;
        let session = if let Some(board) = board {
            let session = self.pmu.as_mut().ok_or(pmu::StartError::Init(-22))?.get();
            session.start(aperture)?;
            self.pmu_running = true;
            self.clock = Some(session.start_runtime_clock(aperture, &board.0)?);
            Some(session)
        } else {
            None
        };
        start_graphics(aperture, graphics, self.scratch, &mut self.state, session)
            .map_err(pmu::StartError::Init)?;
        if self.state.context_bytes == 0 || self.state.channel.is_none() {
            return Err(pmu::StartError::Init(-5));
        }
        self.detach_scratch(aperture.guard)
            .map_err(pmu::StartError::Init)
    }

    #[inline(never)]
    fn load_acr(&mut self, aperture: &mut Aperture<'_>) -> Result<(), i32> {
        let acr = self.firmware.load_ucode.parse(&self.firmware.load_boot)?;
        let unload = AcrFirmware::parse(
            self.firmware.unload.bytes(),
            self.firmware.unload_boot.bytes(),
        )
        .map_err(|_| -22)?;
        self.flush.program(aperture.guard)?;
        start_acr_transaction(
            aperture,
            self.shadow,
            self.code,
            self.instance,
            &self.firmware.shadow,
            &self.firmware.load,
            &self.page_tables,
            &acr,
            &unload,
            self.sec2_mask,
            &mut self.state,
        )
    }

    fn detach_scratch(&mut self, guard: &mut LockedGpuRegisters) -> Result<(), i32> {
        if !self.state.scratch_detached {
            if let Some(channel) = self.state.channel.as_ref() {
                // GR keeps the context and global backing. Upstream owns
                // BAR1 only after the scratch queue and both BAR1 registers
                // return to their baseline.
                channel.stop(guard)?;
                self.state.scratch_detached = true;
            }
        }
        Ok(())
    }

    fn resources(&self) -> Result<Gp107RuntimeResources, i32> {
        let channel = self.state.channel.as_ref().ok_or(-5)?;
        if self.state.context_bytes == 0 || !self.state.scratch_detached {
            return Err(-5);
        }
        Ok(Gp107RuntimeResources {
            vram_limit: self.shadow,
            template: channel.data + CONTEXT_PREFIX as u64,
            template_bytes: self.state.context_bytes as u64,
            globals: channel.data + GOLDEN_BUFFER_OFFSET as u64,
            global_bytes: self.state.global_bytes as u64,
            graphics_runlist: channel.runlist,
            floorsweeping: self.state.floorsweeping.ok_or(-5)?,
            pes_masks: self.state.pes_masks.ok_or(-5)?,
        })
    }

    #[inline(never)]
    fn stop(&mut self, lease: &GpuLease) -> Result<(), i32> {
        let mut guard = unsafe { lease.lock_register_io()? };
        let mut aperture = Aperture::open(&mut guard)?;
        let restored = self.restore(&mut aperture);
        aperture.close().and(restored)
    }

    #[inline(never)]
    fn restore(&mut self, aperture: &mut Aperture<'_>) -> Result<(), i32> {
        self.detach_scratch(aperture.guard)?;
        if self.pmu_running {
            let session = self.pmu.as_mut().ok_or(-5)?.get();
            if let Some(clock) = self.clock.as_mut() {
                session.stop_runtime_clock(aperture, clock)?;
            }
            session.stop(aperture)?;
            self.pmu_running = false;
        }

        let unload = AcrFirmware::parse(
            self.firmware.unload.bytes(),
            self.firmware.unload_boot.bytes(),
        )
        .map_err(|_| -22)?;
        restore_acr_transaction(
            aperture,
            self.shadow,
            self.code,
            self.instance,
            &unload,
            &self.unload_image,
            &self.original,
            self.before,
            self.sec2_mask,
            &self.state,
        )?;
        self.flush.restore(aperture.guard)?;
        if self.state.touched_sec2 || self.state.graphics_state.is_some() {
            aperture.guard.write(PMC_ENABLE, self.sec2_pmc)?;
            if aperture.guard.read(PMC_ENABLE)? != self.sec2_pmc {
                return Err(-5);
            }
        }
        if let Some(baseline) = &self.pmu_baseline {
            let status = pmu::verify_clock_state(aperture.guard, baseline);
            unsafe {
                nv_rs_bringup_note(
                    aperture.guard.pci_token(),
                    0x4c47_01b7,
                    status.as_ref().err().map_or(0, |status| status.0),
                );
            }
            status.map_err(pmu::errno)?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct AcrState {
    started: bool,
    touched_sec2: bool,
    touched_pmu: bool,
    scratch_detached: bool,
    touched_vram: bool,
    graphics_state: Option<u32>,
    channel: Option<ScratchChannel>,
    golden_image: Option<ImageBuffer>,
    context_bytes: usize,
    global_bytes: usize,
    floorsweeping: Option<nv_rs_core::rmapi::gpu::GrFloorsweeping>,
    pes_masks: Option<nv_rs_core::gpu::pascal_sm_order::PesMasks>,
}

/// GPU allocations borrowed from the active firmware transaction. The RM
/// engine must be unpublished and drained before the transaction restores VRAM.
#[derive(Clone, Copy)]
pub(crate) struct Gp107RuntimeResources {
    pub(crate) vram_limit: u64,
    pub(crate) template: u64,
    pub(crate) template_bytes: u64,
    globals: u64,
    global_bytes: u64,
    pub(crate) graphics_runlist: u32,
    pub(crate) floorsweeping: nv_rs_core::rmapi::gpu::GrFloorsweeping,
    pub(crate) pes_masks: nv_rs_core::gpu::pascal_sm_order::PesMasks,
}

impl Gp107RuntimeResources {
    pub(crate) fn global_mappings(&self) -> [(u64, u64, u64); 3] {
        let va = GRAPHICS_VA + GOLDEN_BUFFER_OFFSET as u64;
        let bundle = u64::from(BUNDLE_BYTES);
        let pagepool = u64::from(PAGEPOOL_BYTES);
        [
            (va, self.globals, bundle),
            (va + bundle, self.globals + bundle, pagepool),
            (
                va + bundle + pagepool,
                self.globals + bundle + pagepool,
                self.global_bytes - bundle - pagepool,
            ),
        ]
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn start_acr_transaction(
    aperture: &mut Aperture<'_>,
    shadow: u64,
    code: u64,
    instance: u64,
    wpr_image: &ImageBuffer,
    firmware: &ImageBuffer,
    page_tables: &ImageBuffer,
    acr: &AcrFirmware<'_>,
    unload: &AcrFirmware<'_>,
    sec2_mask: u32,
    state: &mut AcrState,
) -> Result<(), i32> {
    let pci = aperture.guard.pci_token();
    state.touched_vram = true;
    for (address, image) in [
        (shadow, wpr_image.bytes()),
        (code, firmware.bytes()),
        (instance, page_tables.bytes()),
    ] {
        write_image(aperture, address, image)?;
        check_image(aperture, address, image)?;
    }

    // Establish that the signed recovery path can bind and stage before
    // allowing SEC2 to change protection state.
    state.touched_pmu = true;
    let pmu = (|| {
        reset_falcon(aperture.guard, PMU)?;
        bind_pmu_instance(aperture.guard, instance)?;
        stage_falcon_bootloader(aperture.guard, PMU, unload)
    })();
    reset_falcon(aperture.guard, PMU).and(pmu)?;
    unsafe { nv_rs_bringup_note(pci, 0x4c47_0031, 1) };

    state.touched_sec2 = true;
    masked_write(aperture.guard, PMC_ENABLE, sec2_mask, sec2_mask)?;
    let _ = aperture.guard.read(PMC_ENABLE)?;
    reset_falcon(aperture.guard, SEC2)?;
    bind_falcon_instance(aperture.guard, instance)?;
    stage_falcon_bootloader(aperture.guard, SEC2, acr)?;
    state.started = true;
    run_falcon_bootloader(aperture.guard, SEC2, acr.boot_address, 0)?;

    let [(lo, hi), _] = wpr_bounds(aperture.guard)?;
    let expected = shadow + wpr_image.size as u64;
    if lo != expected || hi + 0x20000 != code {
        return Err(-5);
    }
    unsafe { nv_rs_bringup_note(pci, 0x4c47_0034, (lo >> 16) as u32) };
    Ok(())
}

#[inline(never)]
fn start_graphics(
    aperture: &mut Aperture<'_>,
    graphics: &NonContextInit,
    scratch: u64,
    state: &mut AcrState,
    pmu: Option<&mut pmu::Session>,
) -> Result<(), i32> {
    let pci = aperture.guard.pci_token();
    let channel = ScratchChannel::locate(aperture.guard, scratch)?;
    let graphics_mask = engine_pmc_mask(aperture.guard, 0)?;
    // The idle check in locate precedes the Pascal GR and FIFO reset.
    let mask = graphics_mask | PMC_ENABLE_FIFO;
    state.graphics_state = Some(mask);
    masked_write(aperture.guard, PMC_ENABLE, mask, 0)?;
    let _ = aperture.guard.read(PMC_ENABLE)?;
    unsafe { nv_rs_os_busy_us(2) };
    masked_write(aperture.guard, PMC_ENABLE, mask, mask)?;
    let _ = aperture.guard.read(PMC_ENABLE)?;
    unsafe { nv_rs_os_busy_us(2) };
    // NVIDIA's Pascal bring-up enables the controllers before publishing runlists.
    aperture.guard.write(PMC_ENABLE, u32::MAX)?;
    let enabled = aperture.guard.read(PMC_ENABLE)?;
    unsafe { nv_rs_bringup_note(pci, 0x4c47_0152, enabled) };
    channel.stage(aperture)?;
    state.channel = Some(channel);
    let channel = state.channel.as_ref().ok_or(-5)?;
    channel.configure_mmu(aperture.guard)?;
    channel.bind_userd_bar(aperture)?;
    if graphics.chip() == ChipId::Gp102 && aperture.guard.read(0x88000)? == 0x1b0610de {
        // On a cold-POSTed card (after firmware skip or PCIe SBR), BIF's BAR1 shadow
        // (0x12d0) is still at its power-on default (0xc0000000) and a latched BAR1/HUB
        // MMU fault (0x259c / 0x2100 bit 28) survives the PFIFO PMC_ENABLE pulse and
        // stalls runlist submission. Mirror stock 580.178.04 init (initialize_bif_fifo_shadow
        // + W1C clear 0x259c and 0x2100) before publishing the scratch runlist.
        let bar1_lo = aperture.guard.read(0x8_8014)?;
        let bar1_hi = aperture.guard.read(0x8_8018)?;
        aperture.guard.write(0x12d0, (bar1_lo >> 26) | ((bar1_hi & 0xff) << 6))?;
        let fault_id = aperture.guard.read(0x259c)?;
        if fault_id != 0 {
            aperture.guard.write(0x259c, fault_id)?;
        }
        aperture.guard.write(0x2100, u32::MAX)?;
    }
    channel.publish(aperture.guard)?;
    let (floorsweeping, pes_masks, global_bytes) = graphics.initialize(aperture.guard)?;
    state.floorsweeping = Some(floorsweeping);
    state.pes_masks = Some(pes_masks);
    state.global_bytes = global_bytes;
    let main_bytes = if let Some(pmu) = pmu {
        pmu.start_graphics(aperture)?;
        start_graphics_falcons(aperture.guard)?
    } else {
        verify_graphics_falcons(aperture.guard)?
    };
    state.golden_image = Some(verify_context_transfer(
        aperture, channel, main_bytes, graphics,
    )?);
    state.context_bytes = main_bytes;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn restore_acr_transaction(
    aperture: &mut Aperture<'_>,
    shadow: u64,
    code: u64,
    instance: u64,
    unload: &AcrFirmware<'_>,
    unload_image: &ImageBuffer,
    original: &ImageBuffer,
    before: [(u64, u64); 2],
    sec2_mask: u32,
    state: &AcrState,
) -> Result<(), i32> {
    if let Some(mask) = state.graphics_state {
        masked_write(aperture.guard, PMC_ENABLE, mask, 0)?;
        if aperture.guard.read(PMC_ENABLE)? & mask != 0 {
            return Err(-5);
        }
    }
    if let Some(channel) = state.channel.as_ref() {
        channel.restore_mmu(aperture.guard)?;
    }
    // Both microcontrollers can reference the staging pages. SEC2 must
    // finish resetting before those pages can hold the PMU recovery image.
    if state.touched_sec2 {
        reset_falcon(aperture.guard, SEC2)?;
        masked_write(aperture.guard, PMC_ENABLE, sec2_mask, 0)?;
        if aperture.guard.read(PMC_ENABLE)? & sec2_mask != 0 {
            return Err(-5);
        }
    }
    if state.touched_pmu {
        reset_falcon(aperture.guard, PMU)?;
    }
    if state.started {
        unload_protection(aperture, code, instance, unload, unload_image.bytes())?;
    }

    let pci = aperture.guard.pci_token();
    if wpr_bounds(aperture.guard)? != before {
        unsafe { nv_rs_bringup_note(pci, 0x4c47_003f, 1) };
        return Err(-5);
    }
    // Keep GR/FIFO in reset until the saved instance and its PTEs are
    // restored and read back.
    if state.touched_vram {
        write_image(aperture, shadow, original.bytes())?;
        check_image(aperture, shadow, original.bytes())?;
        unsafe { nv_rs_bringup_note(pci, 0x4c47_006b, 1) };
    }
    Ok(())
}
