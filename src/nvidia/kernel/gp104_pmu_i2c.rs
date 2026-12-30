//! GP104 (Tesla P4) / GP106 (P106-090) Light-Secure PMU I2C session
//! (`RM_PMU_UNIT_I2C`) for board power (`INA3221`) telemetry.
//!
//! On Pascal GP104 and GP106, PMGR I2C port 2 control/timing/override registers
//! are hardware privilege-protected at Level 2 and silently ignore Level-0 CPU
//! writes (#1760: P106-090 `NV_PMGR_I2C2_PRIV_LEVEL_MASK` `0xd7a8` reads `0xcf`,
//! host bit-bang returns NoAck). Booting the signed LS PMU via the GP10x ACR
//! (`gp104-runtime.fw`, shared bundles on both chips) runs `RM_PMU_UNIT_I2C`
//! (`RX_QUEUE`) at Level 2 on the PMU Falcon and cleanly tears down the WPR
//! region on runtime park exit.
use core::{
    ffi::c_void,
    hint::black_box,
    mem,
    ptr::NonNull,
    sync::atomic::{fence, Ordering},
};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    dma::Backend,
    gpu::{
        acr_unload, acr_wpr_region,
        firmware_pack::Pack,
        firmware_unpack::{self, Limits, Workspace},
        gp106_acr, gp106_acr_verify, gp106_sec2_boot, gp106_sec2_control, gp106_sec2_inputs,
        gp106_sec2_run, gp106_upload, gp106_wpr, gr_level, legacy_hal,
        lsf_entry::AllocationRequest, nvdec_hs_run as flcn, pmu_bar2,
        pmu_events, pmu_fbq,
        pmu_i2c::{self, CarveLayout, PMU_PT_PAGES, WPR_BYTES},
        pmu_irq_service, pmu_level, pmu_ls_start, pmu_reset, pmu_unload,
        registers::RegisterIo,
        wpr_blob,
    },
    mmu::{bar2_setup, gp106_sec2, pramin, ramin, Aperture, Architecture, Protection, Pte, K4},
    rmapi::nvml_ctrl::VbiosIna3221,
};

use crate::{
    devinit_bringup::{gp104_devinit_inputs, DevinitIo, HeapBuf},
    dma::LinuxDma,
    firmware_pack::LoadedPack,
    gpu::{DevinitProgress, GpuLease, LockedGpuRegisters},
};

unsafe extern "C" {
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
    fn nv_rs_os_busy_us(microseconds: u32);
    fn nv_rs_pci_bus_master(pci: *mut c_void, enabled: bool) -> i32;
}

const NV_PMC_BOOT_0: u32 = 0;
const NOTE_PMU_I2C_STAGE: u32 = 0x5049_0001;
const NOTE_PMU_I2C_DETAIL: u32 = 0x5049_0002;
const NOTE_STAGE_GP104_GR_WPR: u32 = 0x02;

const PMU_SURF_BYTES: u32 = 0x20_7a00;
const PMU_SURF_ALLOC_BYTES: u64 = 0x20_8000;

const PMU_BOOT_VECTOR: u32 = 0x5e00;
const PMU_OS_WORD: u32 = 0x0249_8436;
const PMU_VA_START: u64 = pmu_bar2::VA_START;
const PMU_I2C_SPEED_KHZ: u16 = 100;

/// GP104 ACR Unload HS bundle (`0x11413c0`) and its signatures (`0x11410e8`).
const ACR_UNLOAD_BUNDLE: u32 = 0x0114_13c0;
const ACR_UNLOAD_SIG_BUNDLE: u32 = 0x0114_10e8;
const UNLOAD_SCRATCH_MAX: usize = 0x8000;

const MMU_INVALIDATE_PDB: u32 = 0x10_0cb8;
const MMU_INVALIDATE_PDB_HIGH: u32 = 0x10_0cec;
const MMU_INVALIDATE: u32 = 0x10_0cbc;
const POLL_STEP_US: u32 = 10;
const TIMEOUT_POLLS: u32 = 200_000;
const INIT_TIMEOUT_POLLS: u32 = 100_000;

struct Bus<'a>(&'a mut LockedGpuRegisters);

fn refresh_pramin_window(
    guard: &mut LockedGpuRegisters,
    win: &mut pramin::Window,
) -> Result<(), ()> {
    const NV_PBUS_BAR0_WINDOW: u32 = 0x1700;
    let raw_win = guard.read(NV_PBUS_BAR0_WINDOW).map_err(|_| ())?;
    win.observe_window(raw_win).map_err(|_| ())
}

impl pramin::Registers for Bus<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.0.read(offset).map_err(|_| NvStatus(0xffff))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.write(offset, value).map_err(|_| NvStatus(0xffff))
    }
}

fn pramin_zero_range(
    guard: &mut LockedGpuRegisters,
    win: &mut pramin::Window,
    zero_page: &[u8],
    mut addr: u64,
    mut bytes: u64,
) -> Result<(), NvStatus> {
    let mut bus = Bus(guard);
    while bytes > 0 {
        let chunk = (bytes as usize).min(zero_page.len());
        win.write(&mut bus, addr, &zero_page[..chunk])
            .map_err(|_| NvStatus(0xffff))?;
        addr += chunk as u64;
        bytes -= chunk as u64;
    }
    Ok(())
}

fn invalidate_mmu_space(guard: &mut LockedGpuRegisters, root_pdb: u64, trigger: u32) -> Result<(), NvStatus> {
    let pdb_val = ((root_pdb >> 12) as u32) | 0x4;
    let pdb_hi = (root_pdb >> 44) as u32;
    guard
        .write(MMU_INVALIDATE_PDB, pdb_val)
        .map_err(|_| NvStatus(0xffff))?;
    guard
        .write(MMU_INVALIDATE_PDB_HIGH, pdb_hi)
        .map_err(|_| NvStatus(0xffff))?;
    guard
        .write(MMU_INVALIDATE, trigger)
        .map_err(|_| NvStatus(0xffff))?;
    for _ in 0..50_000 {
        if guard.read(MMU_INVALIDATE).map_err(|_| NvStatus(0xffff))? & 0x8000_0000 == 0 {
            return Ok(());
        }
        // SAFETY: thread-safe busy-wait delay helper.
        unsafe { nv_rs_os_busy_us(1) };
    }
    Err(NvStatus(0x65))
}

struct AcrIo<'a> {
    guard: &'a mut LockedGpuRegisters,
    sec2_root: u64,
}

impl RegisterIo for AcrIo<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let value = self.guard.read(offset).map_err(|_| NvStatus(0xffff))?;
        if offset == acr_wpr_region::INDEXED_REGISTER
            && (value == u32::MAX || (value >> 20) == 0xbad)
        {
            return Err(NvStatus(0xffff));
        }
        Ok(value)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.guard
            .write(offset, value)
            .map_err(|_| NvStatus(0xffff))
    }
}

impl gp106_sec2_control::Io for AcrIo<'_> {
    type Timer = u32;
    fn timeout_start(&mut self) -> Result<Self::Timer, NvStatus> {
        Ok(0)
    }
    fn timeout_check(&mut self, timer: &mut Self::Timer, _line: u32) -> Result<NvStatus, NvStatus> {
        *timer = timer.saturating_add(1);
        if *timer > TIMEOUT_POLLS {
            Ok(gp106_sec2_control::TIMEOUT)
        } else {
            // SAFETY: thread-safe busy-wait delay helper.
            unsafe { nv_rs_os_busy_us(POLL_STEP_US) };
            Ok(NvStatus::OK)
        }
    }
    fn delay_us(&mut self, us: u32) -> Result<(), NvStatus> {
        // SAFETY: thread-safe busy-wait delay helper.
        unsafe { nv_rs_os_busy_us(us) };
        Ok(())
    }
}

impl gp106_sec2_control::Retire for AcrIo<'_> {
    fn unmap_image(&mut self) -> Result<(), NvStatus> {
        invalidate_mmu_space(self.guard, self.sec2_root, pmu_bar2::INVALIDATE_SPACE)
    }
    fn unpin_space(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn destroy_space(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn release_instance(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
}

impl gp106_sec2_run::Services for AcrIo<'_> {
    fn create_space(&mut self) -> Result<NvStatus, NvStatus> {
        fence(Ordering::SeqCst);
        let _ = self.guard.read(pmu_level::PRAMIN);
        Ok(NvStatus::OK)
    }
    fn map_image(&mut self) -> Result<NvStatus, NvStatus> {
        fence(Ordering::SeqCst);
        let _ = self.guard.read(pmu_level::PRAMIN);
        invalidate_mmu_space(self.guard, self.sec2_root, pmu_bar2::INVALIDATE_SPACE)?;
        Ok(NvStatus::OK)
    }
}

impl acr_wpr_region::Services for AcrIo<'_> {
    fn nv031156(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn log_region(&mut self, _module: u32, _location: u32, _region: u32) -> Result<(), NvStatus> {
        Ok(())
    }
}

fn encode_pmu_page_tables(pages: &mut [u8], layout: &CarveLayout) -> Result<(), NvStatus> {
    let page_bytes = K4 as usize;
    if pages.len() < PMU_PT_PAGES * page_bytes {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    nv_rs_core::le::idx::zero(pages);
    let inst_root = layout.pmu_page(1);
    let pd2 = layout.pmu_page(2);
    let pd1 = layout.pmu_page(3);
    let pd0 = layout.pmu_page(4);
    let pt0 = layout.pmu_page(5);
    let pt1 = layout.pmu_page(6);

    let put64 = |buf: &mut [u8], page_idx: usize, offset: usize, val: u64| {
        let base = page_idx * page_bytes + offset;
        nv_rs_core::le::idx::put_u64(buf, base, val);
    };

    // Level 0..2 directories covering VA `PMU_VA_START` (`0x400_0000`).
    put64(
        pages,
        1,
        bar2_setup::entry_offset(0, PMU_VA_START) as usize,
        bar2_setup::directory_pointer(pd2),
    );
    put64(
        pages,
        2,
        bar2_setup::entry_offset(1, PMU_VA_START) as usize,
        bar2_setup::directory_pointer(pd1),
    );
    put64(
        pages,
        3,
        bar2_setup::entry_offset(2, PMU_VA_START) as usize,
        bar2_setup::directory_pointer(pd0),
    );
    // PD0 holds dual 8-byte PDEs; small 4K table pointer lives at +8 inside the 16-byte slot.
    let va_pt1 = PMU_VA_START + 512 * K4;
    put64(
        pages,
        4,
        bar2_setup::entry_offset(3, PMU_VA_START) as usize + 8,
        bar2_setup::directory_pointer(pt0),
    );
    put64(
        pages,
        4,
        bar2_setup::entry_offset(3, va_pt1) as usize + 8,
        bar2_setup::directory_pointer(pt1),
    );

    let surf_pages = (u64::from(PMU_SURF_BYTES)).div_ceil(K4);
    for p in 0..surf_pages {
        let va = PMU_VA_START + p * K4;
        let pt_page_idx = if p < 512 { 5 } else { 6 };
        let entry = nv_rs_core::mmu::encode_pte(
            Architecture::Pascal,
            Pte {
                address: layout.pmu_surface() + p * K4,
                aperture: Aperture::Video,
                protection: Protection::ReadWriteAtomic,
                cached: true,
                access_counters_disabled: false,
            },
            K4,
        )
        .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        put64(
            pages,
            pt_page_idx,
            bar2_setup::entry_offset(4, va) as usize,
            entry,
        );
    }

    // Instance block (`pages[0]`) with Pascal GMMU V2 PDB at 0x200..0x208.
    put64(pages, 0, 0x208, pmu_bar2::VA_LIMIT);
    let pdb = ramin::encode_pdb(
        Some(ramin::RootDescriptor {
            dma_address: inst_root,
            aperture: ramin::Aperture::Video,
            volatile: false,
        }),
        ramin::Target::Base,
        false,
        ramin::BaseFeatures {
            version2: true,
            big_page_64k: true,
        },
    )
    .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
    pdb.apply_unpublished(&mut pages[..page_bytes])
        .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
    Ok(())
}

struct PmuIo<'a> {
    guard: &'a mut LockedGpuRegisters,
    win: &'a mut pramin::Window,
    layout: &'a CarveLayout,
    cmd_buf: &'a mut [u8],
}

fn clock_frequency_from_domain(
    domain: pmu_level::ClockDomain13,
) -> Result<u32, NvStatus> {
    match domain {
        pmu_level::ClockDomain13::Khz(val) if val != 0 => Ok(val),
        // An unmatched mux word or a divider with the PLL disabled reports
        // Khz(0); PMU boot must not accept a fabricated 27 MHz source for it.
        pmu_level::ClockDomain13::Khz(_) => Err(pmu_level::INVALID_STATE),
        // Fallback PWRCLK only when the mux selects a genuinely unconfigured input.
        pmu_level::ClockDomain13::AlternateMux => Ok(pmu_level::CLOCK_SOURCE_KHZ),
        // Preserve invalid-PLL failures (e.g. m == 0 or n == 0): PMU boot must
        // not accept a fabricated 27 MHz clock when the selected PLL is invalid.
        pmu_level::ClockDomain13::InvalidPll => Err(pmu_level::INVALID_STATE),
    }
}

impl pmu_ls_start::Io for PmuIo<'_> {
    type Timeout = u32;
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.guard.read(offset).map_err(|_| NvStatus(0xffff))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.guard
            .write(offset, value)
            .map_err(|_| NvStatus(0xffff))
    }
    fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
        Ok(0)
    }
    fn timeout_check(
        &mut self,
        timeout: &mut Self::Timeout,
        _line: u32,
    ) -> Result<NvStatus, NvStatus> {
        *timeout = timeout.saturating_add(1);
        if *timeout > TIMEOUT_POLLS {
            Ok(pmu_ls_start::TIMEOUT)
        } else {
            // SAFETY: thread-safe busy-wait delay helper.
            unsafe { nv_rs_os_busy_us(POLL_STEP_US) };
            Ok(NvStatus::OK)
        }
    }
    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        Ok(())
    }
    fn feature_state(&mut self, _feature: u32, _engine: u32) -> Result<u32, NvStatus> {
        Ok(0)
    }
    fn record_feature(&mut self, _feature: u32, _engine: u32, _on: bool) -> Result<(), NvStatus> {
        Ok(())
    }
    fn vbios_slot_238(&mut self, argument: u32) -> Result<u32, NvStatus> {
        self.guard
            .read(0x1580 + argument * 4)
            .map_err(|_| NvStatus(0xffff))
    }
    fn gcx_slot_30(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn page_size(&mut self, _memory: pmu_ls_start::Memory) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn address_space_map(
        &mut self,
        memory: pmu_ls_start::Memory,
    ) -> Result<Result<u64, NvStatus>, NvStatus> {
        match memory {
            pmu_ls_start::Memory::Surface => Ok(Ok(PMU_VA_START)),
            _ => Ok(Err(NvStatus::NOT_SUPPORTED)),
        }
    }
    fn instance_block_init(&mut self) -> Result<NvStatus, NvStatus> {
        fence(Ordering::SeqCst);
        let _ = self.guard.read(pmu_level::PRAMIN);
        Ok(NvStatus::OK)
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        fence(Ordering::SeqCst);
        let _ = self.guard.read(pmu_level::PRAMIN);
        invalidate_mmu_space(
            self.guard,
            self.layout.pmu_page(1),
            pmu_bar2::INVALIDATE_SPACE,
        )?;
        Ok(())
    }
    fn surface_store_address(&mut self, address: u64) -> Result<bool, NvStatus> {
        let mut bytes = [0u8; 8];
        nv_rs_core::le::idx::put_u64(&mut bytes, 0, address);
        let mut bus = Bus(self.guard);
        self.win
            .write(
                &mut bus,
                self.layout.pmu_surface() + pmu_ls_start::SURFACE_ADDRESS_OFFSET,
                &bytes,
            )
            .map_err(|_| NvStatus(0xffff))?;
        fence(Ordering::SeqCst);
        let _ = self.guard.read(pmu_level::PRAMIN);
        Ok(true)
    }
    fn clock_frequency_khz(&mut self) -> Result<Result<u32, NvStatus>, NvStatus> {
        let mut regs = Bus(self.guard);
        let domain = pmu_level::clock_domain_13_classified(&mut regs, false, false)?;
        Ok(clock_frequency_from_domain(domain))
    }
    /// Bit 2 of the PMU argument flags: the display is not fused off (`_nv051947rm`,
    /// `_nv028946rm`). The PMU stops before `INIT` when the flag and the fuse differ.
    /// Jtag+108 is 1 for chip HAL 0x20 (`_nv006537rm`).
    fn fuse_slot_150(&mut self) -> Result<(NvStatus, bool), NvStatus> {
        pmu_level::fuse_slot_150(self, false, false, true)
    }
    fn state_dump(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
}

impl RegisterIo for Bus<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.0.read(offset).map_err(|_| NvStatus(0xffff))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.write(offset, value).map_err(|_| NvStatus(0xffff))
    }
}

impl pmu_fbq::Io for PmuIo<'_> {
    type Timeout = u32;
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.guard.read(offset).map_err(|_| NvStatus(0xffff))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.guard
            .write(offset, value)
            .map_err(|_| NvStatus(0xffff))
    }
    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        if out.is_empty() {
            return Ok(());
        }
        let end = u64::from(offset)
            .checked_add(out.len() as u64)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        if end > u64::from(PMU_SURF_BYTES) {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let mut bus = Bus(self.guard);
        let addr = self.layout.pmu_surface() + u64::from(offset);
        if addr & 3 == 0 && out.len() & 3 == 0 {
            return self.win.read(&mut bus, addr, out).map_err(|_| NvStatus(0xffff));
        }
        // PRAMIN requires 4-byte aligned addresses and lengths; bounce unaligned spans cleanly.
        let mut pos = 0usize;
        let mut scratch = [0u8; 4];
        while pos < out.len() {
            let cur = addr + pos as u64;
            let aligned = cur & !3;
            let skip = (cur - aligned) as usize;
            self.win
                .read(&mut bus, aligned, &mut scratch)
                .map_err(|_| NvStatus(0xffff))?;
            let take = (4 - skip).min(out.len() - pos);
            nv_rs_core::le::idx::copy(&mut out[pos..pos + take], &scratch[skip..skip + take]);
            pos += take;
        }
        Ok(())
    }
    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        if u64::from(offset).saturating_add(bytes.len() as u64) > u64::from(PMU_SURF_BYTES) {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let mut bus = Bus(self.guard);
        self.win
            .write(&mut bus, self.layout.pmu_surface() + u64::from(offset), bytes)
            .map_err(|_| NvStatus(0xffff))
    }
    fn surface_write_command(
        &mut self,
        offset: u32,
        header: &[u8; pmu_fbq::REQUEST_OFFSET as usize],
        request: &[u8],
    ) -> Result<(), NvStatus> {
        let elem = pmu_fbq::COMMAND_ELEMENT as usize;
        if self.cmd_buf.len() < elem
            || u64::from(offset).saturating_add(elem as u64) > u64::from(PMU_SURF_BYTES)
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let used = header.len() + request.len();
        if used > elem {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        nv_rs_core::le::idx::copy(&mut self.cmd_buf[..header.len()], header);
        nv_rs_core::le::idx::copy(&mut self.cmd_buf[header.len()..used], request);
        nv_rs_core::le::idx::zero(&mut self.cmd_buf[used..elem]);
        let mut bus = Bus(self.guard);
        self.win
            .write(
                &mut bus,
                self.layout.pmu_surface() + u64::from(offset),
                &self.cmd_buf[..elem],
            )
            .map_err(|_| NvStatus(0xffff))
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        fence(Ordering::SeqCst);
        let _ = self.guard.read(pmu_level::PRAMIN);
        Ok(())
    }
    fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
        Ok(0)
    }
    fn timeout_check(
        &mut self,
        timeout: &mut Self::Timeout,
        _line: u32,
    ) -> Result<NvStatus, NvStatus> {
        *timeout = timeout.saturating_add(1);
        if *timeout > TIMEOUT_POLLS {
            Ok(pmu_fbq::TIMEOUT)
        } else {
            // SAFETY: thread-safe busy-wait delay helper.
            unsafe { nv_rs_os_busy_us(POLL_STEP_US) };
            Ok(NvStatus::OK)
        }
    }
    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        let stat = pmu_fbq::Io::read32(self, pmu_irq_service::IRQSTAT)?;
        let mask = pmu_fbq::Io::read32(self, pmu_irq_service::IRQMASK)?;
        let dest = pmu_fbq::Io::read32(self, pmu_irq_service::IRQDEST)?;
        Ok((stat & mask & dest) != 0)
    }
    fn init_done(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        Ok(())
    }
    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
        Ok(match falcon {
            pmu_fbq::FALCON_SEC2 | pmu_fbq::FALCON_FECS | pmu_fbq::FALCON_GPCCS => Some(false),
            _ => None,
        })
    }
    fn event_time(&mut self) -> Result<u32, NvStatus> {
        Ok(0)
    }
    fn event(
        &mut self,
        _handler: Option<&'static pmu_events::Handler>,
        _message: &[u8; pmu_fbq::MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
}

impl RegisterIo for PmuIo<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.guard.read(offset).map_err(|_| NvStatus(0xffff))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.guard
            .write(offset, value)
            .map_err(|_| NvStatus(0xffff))
    }
}

impl gr_level::FuseDiagnostics for PmuIo<'_> {
    /// Stock only logs an assertion here (`_nv029045rm`).
    fn jtag_asserted(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
}

impl pmu_level::MemoryIo for PmuIo<'_> {
    type Timeout = u32;
    fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
        Ok(0)
    }
    fn timeout_check(
        &mut self,
        timeout: &mut Self::Timeout,
        _line: u32,
    ) -> Result<NvStatus, NvStatus> {
        *timeout = timeout.saturating_add(1);
        if *timeout > TIMEOUT_POLLS {
            Ok(pmu_level::TIMEOUT)
        } else {
            // SAFETY: thread-safe busy-wait delay helper.
            unsafe { nv_rs_os_busy_us(POLL_STEP_US) };
            Ok(NvStatus::OK)
        }
    }
    fn yield_now(&mut self) -> Result<(), NvStatus> {
        // SAFETY: thread-safe busy-wait delay helper.
        unsafe { nv_rs_os_busy_us(POLL_STEP_US) };
        Ok(())
    }
    fn lpwr_043006(&mut self, _enable: bool) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
}

impl pmu_unload::Io for PmuIo<'_> {
    /// `_nv044310rm(gpu, MemorySystem, 0)`: stock `_nv052000rm` (`0x9f49cc..0x9f49d1`)
    /// ignores its wait `NvStatus` and proceeds to `DETACH` (cf. `pmu_bringup.rs`).
    fn memory_system_quiesce(&mut self) -> Result<(), NvStatus> {
        let _ = pmu_level::memory_system_044310(self, 0, true)?;
        Ok(())
    }
    fn reset_after_failure(&mut self) -> Result<(), NvStatus> {
        pmu_reset_hold_release(self)
    }
    fn surface_cpu_unmap(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn surface_unmap(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn buffer_unmap(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
}

fn is_wpr_unlocked(region: acr_wpr_region::Region) -> bool {
    region.start == 0 && (region.end <= 0x1_ffff || region.end < region.start)
}

/// Classification of the WPR1 region observed before a session starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExistingWpr {
    /// No WPR1 loaded: safe to upload our own image.
    Unlocked,
    /// Locked WPR1 that this driver acquired and still owes a release for.
    OwnedLocked,
    /// Locked WPR1 owned by someone else (stock driver, firmware, another
    /// session): this driver must neither modify nor tear it down.
    ForeignLocked,
}

fn classify_existing_wpr(
    region: acr_wpr_region::Region,
    rec: crate::gpu::Gp104PmuI2cRecovery,
) -> ExistingWpr {
    if is_wpr_unlocked(region) {
        ExistingWpr::Unlocked
    } else if rec.wpr_owned() && rec.wpr_unresolved() {
        ExistingWpr::OwnedLocked
    } else {
        ExistingWpr::ForeignLocked
    }
}

pub(crate) fn reconcile_recovery(
    lease: &GpuLease,
    preloaded_fw: Option<&Result<LoadedPack, crate::firmware_pack::Error>>,
) -> Result<(), i32> {
    if !lease.has_gp104_recovery_or_waiting() {
        return Ok(());
    }
    let pci = lease.pci_token();
    let (need_wpr_unload, wpr_has_gr, sec2_root, fuse_word) = {
        // SAFETY: called in sleepable worker/runtime context with a valid `GpuLease` and no recursive lock.
        let mut guard = unsafe { lease.lock_register_io() }?;
        guard.check_or_claim_gp104_recovery()?;
        // If ACR unload failed to halt SEC2 and retained its DMA context (`DmaRetained`), warm
        // reopen must fail closed until PCI removal/cold reset drains `retained_unload_dma`,
        // because SEC2 may still access those pages.
        if guard.devinit_progress().get() == DevinitProgress::DmaRetained {
            return Err(-5);
        }
        if guard.gp104_pmu_i2c_recovery().is_clean() {
            return Ok(());
        }
        reconcile_non_wpr_under_guard(&mut guard)?;
        let mut rec = guard.gp104_pmu_i2c_recovery();
        let owned_obligation = rec.wpr_owned() && rec.wpr_unresolved();
        if !rec.wpr_unresolved() && !rec.wpr_owned() {
            drop(guard);
            lease.release_gp104_recovery_if_clean();
            return Ok(());
        }
        let mut acr_io = AcrIo {
            guard: &mut guard,
            sec2_root: rec.sec2_root,
        };
        match acr_wpr_region::read_region(&mut acr_io, 1) {
            Ok(Ok(r1)) if is_wpr_unlocked(r1) => {
                rec.set_wpr_obligation(false);
                guard.set_gp104_pmu_i2c_recovery(rec);
                drop(guard);
                lease.release_gp104_recovery_if_clean();
                return Ok(());
            }
            Ok(Ok(_)) if owned_obligation => {
                let fuse = guard.read(flcn::REG_10AC08).unwrap_or(0);
                (true, rec.wpr_has_gr_clients(), rec.sec2_root, fuse)
            }
            Ok(Ok(_)) => {
                // Pre-existing/foreign locked WPR1 that this driver did not
                // acquire: never run ACR unload against it. Drop any unowned
                // legacy flag and finish reconciling the remaining state.
                if rec.wpr_unresolved() || rec.wpr_owned() {
                    rec.set_wpr_obligation(false);
                    guard.set_gp104_pmu_i2c_recovery(rec);
                }
                drop(guard);
                lease.release_gp104_recovery_if_clean();
                return Ok(());
            }
            _ => return Err(-5),
        }
    };
    if need_wpr_unload {
        let on_demand_fw;
        let fw_ref = match preloaded_fw {
            Some(fw) => fw,
            None => {
                // SAFETY: called in sleepable first-open context with no register lock held and a valid `pci` token.
                on_demand_fw = unsafe { LoadedPack::request_gp104_runtime(pci) };
                &on_demand_fw
            }
        };
        let loaded = fw_ref.as_ref().map_err(|e| match e {
            crate::firmware_pack::Error::Request(code) => *code,
            crate::firmware_pack::Error::Format(_) => -22,
        })?;
        let pack = loaded.pack().map_err(|_| -22)?;
        let unload_ok = matches!(
            run_acr_unload(lease, pci, sec2_root, &pack, fuse_word, wpr_has_gr),
            Ok((NvStatus::OK, 0, Some(r1))) if is_wpr_unlocked(r1)
        );
        // SAFETY: called in sleepable worker/runtime context with a valid `GpuLease` and no recursive lock.
        if let Ok(guard) = unsafe { lease.lock_register_io() } {
            let mut rec = guard.gp104_pmu_i2c_recovery();
            rec.set_wpr_obligation(!unload_ok);
            if !unload_ok && wpr_has_gr {
                rec.set_wpr_has_gr_clients(true);
            }
            guard.set_gp104_pmu_i2c_recovery(rec);
        } else if !unload_ok {
            let mut rec = crate::gpu::Gp104PmuI2cRecovery::default();
            rec.set_wpr_obligation(true);
            rec.set_wpr_has_gr_clients(wpr_has_gr);
            lease.retain_gp104_pmu_i2c_recovery(rec);
        }
        if !unload_ok {
            return Err(-5);
        }
    }
    lease.release_gp104_recovery_if_clean();
    Ok(())
}

fn reconcile_non_wpr_under_guard(guard: &mut LockedGpuRegisters) -> Result<(), i32> {
    let mut rec = guard.gp104_pmu_i2c_recovery();
    if let Some(base) = rec.pramin_restore() {
        let mut win = pramin::Window::new();
        win.set_pending_restore(Some(base));
        let mut bus = Bus(guard);
        if win.recover(&mut bus).is_err() {
            return Err(-5);
        }
        rec.set_pramin_restore(None);
        guard.set_gp104_pmu_i2c_recovery(rec);
    }
    if let Some(mut sec2_state) = rec.sec2_state() {
        let mut acr_io = AcrIo {
            guard,
            sec2_root: rec.sec2_root,
        };
        let fin = sec2_state.finish(&mut acr_io);
        if fin.is_err() || sec2_recovery_pending(&sec2_state) {
            rec.set_sec2_state(Some(&sec2_state));
            guard.set_gp104_pmu_i2c_recovery(rec);
            return Err(-16);
        }
        rec.set_sec2_state(None);
        if sec2_state.submitted {
            rec.set_wpr_obligation(true);
        } else if !rec.wpr_owned() && !rec.wpr_unresolved() {
            rec.set_wpr_has_gr_clients(false);
        }
        guard.set_gp104_pmu_i2c_recovery(rec);
    }
    if rec.pmu_unresolved() {
        let mut bus = Bus(guard);
        if pmu_reset_hold_release(&mut bus).is_err() || !pmu_is_halted_or_reset(guard) {
            return Err(-16);
        }
        rec.set_pmu_unresolved(false);
        guard.set_gp104_pmu_i2c_recovery(rec);
    }
    if rec.pgraph_restore_gated() {
        if !pmu_is_halted_or_reset(guard) {
            let mut bus = Bus(guard);
            if pmu_reset_hold_release(&mut bus).is_err() || !pmu_is_halted_or_reset(guard) {
                return Err(-16);
            }
        }
        if !restore_pgraph_after_acr_unload(guard, true) {
            return Err(-16);
        }
        rec.set_pgraph_restore_gated(false);
        guard.set_gp104_pmu_i2c_recovery(rec);
    }
    Ok(())
}

fn sec2_has_live_resources(res: &gp106_sec2_control::RunState) -> bool {
    res.running || res.mapped || res.pinned || res.space || res.instance
}

fn sec2_recovery_pending(state: &gp106_sec2_run::State) -> bool {
    sec2_has_live_resources(&state.resources)
        || (state.saved_irq.is_some() && !state.irq_restored)
}

struct UnloadMeta {
    img_len: usize,
    os_code_off: u32,
    os_code_sz: u32,
    os_data_off: u32,
    os_data_sz: u32,
    app_code_off: u32,
    app_code_sz: u32,
}

fn decode_acr_unload_image(
    pack: &Pack<'_>,
    workspace: &mut Workspace,
    image: &mut [u8],
) -> Result<UnloadMeta, i32> {
    let img_rec = pack.tagged(ACR_UNLOAD_BUNDLE, 0x23).ok_or(-2)?;
    let hdr_rec = pack.tagged(ACR_UNLOAD_BUNDLE, 0x18).ok_or(-2)?;
    let img_len = firmware_unpack::unpack(
        img_rec.header,
        img_rec.stored,
        image,
        workspace,
        Limits {
            max_output: UNLOAD_SCRATCH_MAX,
            max_blocks: 512,
            max_symbols: 1_000_000,
        },
    )
    .map_err(|_| -22)?
    .bytes();
    let mut meta = [0u8; 64];
    let hdr_len = firmware_unpack::unpack(
        hdr_rec.header,
        hdr_rec.stored,
        &mut meta,
        workspace,
        Limits {
            max_output: 64,
            max_blocks: 64,
            max_symbols: 4096,
        },
    )
    .map_err(|_| -22)?
    .bytes();
    if hdr_len < 28 {
        return Err(-22);
    }
    let os_code_off = nv_rs_core::le::idx::u32(&meta, 0);
    let os_code_sz = nv_rs_core::le::idx::u32(&meta, 4);
    let os_data_off = nv_rs_core::le::idx::u32(&meta, 8);
    let os_data_sz = nv_rs_core::le::idx::u32(&meta, 12);
    let app_code_off = nv_rs_core::le::idx::u32(&meta, 20);
    let app_code_sz = nv_rs_core::le::idx::u32(&meta, 24);
    let span_fits = |off: u32, sz: u32| -> bool {
        (off as usize)
            .checked_add(sz as usize)
            .is_some_and(|end| end <= img_len)
    };
    if !span_fits(os_code_off, os_code_sz)
        || !span_fits(os_data_off, os_data_sz)
        || !span_fits(app_code_off, app_code_sz)
    {
        return Err(-22);
    }
    Ok(UnloadMeta {
        img_len,
        os_code_off,
        os_code_sz,
        os_data_off,
        os_data_sz,
        app_code_off,
        app_code_sz,
    })
}

/// Validate the GP104 ACR unload signature patch metadata (`0x3b` patch offset,
/// `0x3d` prod / `0x39` dbg 16-byte signature) and return `(patch_loc, sig_bytes)`.
fn acr_unload_sig_patch<'a>(
    pack: &'a Pack<'a>,
    img_len: usize,
    debug_fused: Option<bool>,
) -> Result<(usize, &'a [u8]), i32> {
    let loc_rec = pack.tagged(ACR_UNLOAD_SIG_BUNDLE, 0x3b).ok_or(-22)?;
    if loc_rec.stored.len() < 4 {
        return Err(-22);
    }
    let patch_loc = nv_rs_core::le::idx::u32(loc_rec.stored, 0) as usize;
    if !patch_loc.checked_add(16).is_some_and(|end| end <= img_len) {
        return Err(-22);
    }
    let prod = pack.tagged(ACR_UNLOAD_SIG_BUNDLE, 0x3d);
    let dbg = pack.tagged(ACR_UNLOAD_SIG_BUNDLE, 0x39);
    let sig = match debug_fused {
        Some(true) => dbg.or(prod),
        Some(false) => prod.or(dbg),
        None => {
            if prod.is_some_and(|r| r.stored.len() < 16) || dbg.is_some_and(|r| r.stored.len() < 16)
            {
                return Err(-22);
            }
            prod.or(dbg)
        }
    }
    .ok_or(-22)?;
    if sig.stored.len() < 16 {
        return Err(-22);
    }
    Ok((patch_loc, &sig.stored[..16]))
}

fn preflight_acr_unload(pack: &Pack<'_>) -> Result<(), i32> {
    let bl_scratch_sz = acr_unload::loader_scratch_bytes(pack).map_err(|_| -2)?;
    let mut ws_buf = HeapBuf::alloc(mem::size_of::<Workspace>()).ok_or(-12)?;
    // SAFETY: `HeapBuf::alloc` provides page-aligned zeroed storage of at least `size_of::<Workspace>()` bytes with exclusive access.
    let workspace = unsafe { &mut *(ws_buf.as_mut_slice().as_mut_ptr() as *mut Workspace) };
    let mut image = HeapBuf::alloc(UNLOAD_SCRATCH_MAX).ok_or(-12)?;
    let mut bl_scratch = HeapBuf::alloc(bl_scratch_sz).ok_or(-12)?;
    let meta = decode_acr_unload_image(pack, workspace, image.as_mut_slice())?;
    let _ = acr_unload_sig_patch(pack, meta.img_len, None)?;
    let inputs = gp104_devinit_inputs();
    match acr_unload::validate_loader(
        pack,
        workspace,
        bl_scratch.as_mut_slice(),
        inputs.max_imem_words,
    ) {
        Ok(Ok((_, _, bytes))) if bytes > 0 => Ok(()),
        Ok(Ok(_)) | Ok(Err(_)) | Err(_) => Err(-22),
    }
}

fn pmu_stop_observation(cpuctl: Result<u32, i32>, reset: Result<u32, i32>) -> bool {
    let halted = cpuctl.is_ok_and(flcn::cpuctl_is_halted);
    let held_in_reset =
        reset.is_ok_and(|w| w != u32::MAX && w >> 20 != 0xbad && w & 1 != 0);
    halted || held_in_reset
}

fn pmu_is_halted_or_reset(guard: &mut LockedGpuRegisters) -> bool {
    let cpuctl = guard.read(nv_rs_core::gpu::acr_load::PMU_BASE + flcn::CPUCTL);
    let reset = guard.read(pmu_unload::ENGINE_RESET);
    pmu_stop_observation(cpuctl, reset)
}

fn pmu_reset_hold_release(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
    io.read32(pmu_unload::REG_1221FC)?;
    let allowed = io.read32(pmu_unload::ENGINE_RESET_STATUS)?;
    if allowed == u32::MAX || (allowed >> 4) & 1 == 0 {
        return Err(pmu_unload::NOT_SUPPORTED);
    }
    pmu_reset::set_hold(io, true).map_err(|e| e.status)?;
    pmu_reset::set_hold(io, false).map_err(|e| e.status)?;
    if io.read32(pmu_unload::ENGINE_RESET)? & 1 != 0 {
        return Err(NvStatus(0xffff));
    }
    for _ in 0..10_000 {
        let word = io.read32(pmu_ls_start::DMACTL)?;
        if word & 6 == 0 {
            return Ok(());
        }
        // All ones is a GPU that is gone only if NV_PMC_BOOT_0 is too (_nv031155rm,
        // osHandleGpuLost). Stop polling; stock's wait (_nv059506rm) still ends in 0x65.
        if word == u32::MAX && io.read32(NV_PMC_BOOT_0)? == u32::MAX {
            return Err(NvStatus(0x65));
        }
        // SAFETY: thread-safe busy-wait delay helper.
        unsafe { nv_rs_os_busy_us(1) };
    }
    Err(NvStatus(0x65))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
    /// No hardware state was left owned, or rollback confirmed clean release.
    Clean(i32),
    /// Startup or rollback left unresolved SEC2, PMU, WPR1, or DMA state.
    Unresolved(i32),
}

impl StartError {
    const fn error(self) -> i32 {
        match self {
            Self::Clean(err) | Self::Unresolved(err) => err,
        }
    }
}

#[repr(C)]
struct SessionInner {
    layout: CarveLayout,
    transport: pmu_fbq::Transport,
    pramin: pramin::Window,
    cmd_buf: HeapBuf,
    sec2_state: Option<gp106_sec2_run::State>,
    pmu_started: bool,
    wpr_loaded: bool,
    gr_clients_staged: bool,
}

pub struct Session {
    storage: HeapBuf,
}

fn has_prior_unresolved(lease: &GpuLease) -> bool {
    !lease.gp104_pmu_i2c_recovery().is_clean()
        // SAFETY: called in sleepable worker/runtime context with a valid `GpuLease` and no recursive lock.
        || unsafe { lease.lock_register_io() }
            .map(|g| g.devinit_progress().get() == DevinitProgress::DmaRetained)
            .unwrap_or(false)
}

impl Session {
    fn inner_mut(&mut self) -> &mut SessionInner {
        // SAFETY: `Session::storage` is exclusively owned, aligned via `HeapBuf`, and initialized to a valid `SessionInner`.
        unsafe { &mut *(self.storage.as_mut_slice().as_mut_ptr() as *mut SessionInner) }
    }

    /// Boots GP104 ACR + LS PMU inside the top VRAM carve and waits for `INIT`.
    /// Fails closed when `retired_pages` is `None` (retired-page availability unknown) or when
    /// any retired page or reserved range overlaps the top-VRAM carve.
    #[inline(never)]
    pub fn start(
        lease: &GpuLease,
        fw_pack: &Result<LoadedPack, crate::firmware_pack::Error>,
        probed_vram: Option<u64>,
        vram_bytes: u64,
        retired_pages: Option<&[u64]>,
        reserved_ranges: &[pmu_i2c::ReservedRange],
    ) -> Result<Self, StartError> {
        let pci = lease.pci_token();
        let prior_unresolved = has_prior_unresolved(lease);
        let Ok(loaded) = fw_pack else {
            // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
            unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x10) };
            return Err(if prior_unresolved {
                StartError::Unresolved(-2)
            } else {
                StartError::Clean(-2)
            });
        };
        let pack = loaded.pack().map_err(|_| {
            if prior_unresolved {
                StartError::Unresolved(-22)
            } else {
                StartError::Clean(-22)
            }
        })?;
        Self::start_with_pack(
            lease,
            &pack,
            probed_vram,
            vram_bytes,
            retired_pages,
            reserved_ranges,
        )
    }

    #[inline(never)]
    fn start_with_pack(
        lease: &GpuLease,
        pack: &Pack<'_>,
        probed_vram: Option<u64>,
        vram_bytes: u64,
        retired_pages: Option<&[u64]>,
        reserved_ranges: &[pmu_i2c::ReservedRange],
    ) -> Result<Self, StartError> {
        let pci = lease.pci_token();
        let prior_unresolved = has_prior_unresolved(lease);
        if !gp106_acr::records_present(pack) {
            // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
            unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x11) };
            return Err(if prior_unresolved {
                StartError::Unresolved(-2)
            } else {
                StartError::Clean(-2)
            });
        }
        if let Err(err) = preflight_acr_unload(pack) {
            // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
            unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x13) };
            return Err(if prior_unresolved {
                StartError::Unresolved(err)
            } else {
                StartError::Clean(err)
            });
        }
        if lease.boot().is_ok_and(|b| is_gp104_boot0(b.boot0))
            && wpr_blob::has_any_gp104_gr_record(pack)
            && !gp104_gr_preflight_ok(pack)
        {
            // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
            unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x15) };
            return Err(if prior_unresolved {
                StartError::Unresolved(-22)
            } else {
                StartError::Clean(-22)
            });
        }
        let Some(layout) = retired_pages
            .and_then(|pages| CarveLayout::from_vram(probed_vram, vram_bytes, pages, reserved_ranges))
        else {
            // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
            unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x12) };
            return Err(if prior_unresolved {
                StartError::Unresolved(-28)
            } else {
                StartError::Clean(-28)
            });
        };

        let mut storage = HeapBuf::alloc(mem::size_of::<SessionInner>()).ok_or(
            if prior_unresolved {
                StartError::Unresolved(-12)
            } else {
                StartError::Clean(-12)
            },
        )?;
        let cmd_buf = HeapBuf::alloc(pmu_fbq::COMMAND_ELEMENT as usize).ok_or(
            if prior_unresolved {
                StartError::Unresolved(-12)
            } else {
                StartError::Clean(-12)
            },
        )?;
        let inner_ptr = NonNull::new(storage.as_mut_slice().as_mut_ptr()).ok_or(
            if prior_unresolved {
                StartError::Unresolved(-12)
            } else {
                StartError::Clean(-12)
            },
        )?;
        let inner = inner_ptr.cast::<SessionInner>().as_ptr();
        // SAFETY: `storage` is an exclusively owned `HeapBuf` of `size_of::<SessionInner>()` bytes;
        // writing every field individually initializes `SessionInner` in place without stack-copy `memcpy`.
        unsafe {
            (&raw mut (*inner).layout).write(layout);
            (&raw mut (*inner).transport).write(pmu_fbq::Transport::default());
            (*inner).transport.set_pascal_command_heads();
            (&raw mut (*inner).pramin).write(pramin::Window::new());
            (&raw mut (*inner).cmd_buf).write(cmd_buf);
            (&raw mut (*inner).sec2_state).write(None);
            (&raw mut (*inner).pmu_started).write(false);
            (&raw mut (*inner).wpr_loaded).write(false);
            (&raw mut (*inner).gr_clients_staged).write(false);
        }
        let mut session = Self { storage };
        if let Err(start_err) = session.start_locked(lease, pack, prior_unresolved) {
            let had_session_state = {
                let inner = session.inner_mut();
                inner.sec2_state.is_some()
                    || inner.pmu_started
                    || inner.wpr_loaded
                    || inner.pramin.recovery_required()
            };
            let mut rollback_clean = false;
            if had_session_state {
                let stop_res = session.stop(lease, Some(pack));
                let obligations_clear = !has_prior_unresolved(lease);
                if let Err(stop_err) = stop_res {
                    if !obligations_clear {
                        return Err(StartError::Unresolved(stop_err));
                    }
                } else if !obligations_clear {
                    return Err(StartError::Unresolved(-5));
                }
                rollback_clean = obligations_clear;
            }
            lease.release_gp104_recovery_if_clean();
            return Err(if rollback_clean {
                StartError::Clean(start_err.error())
            } else {
                start_err
            });
        }
        Ok(session)
    }

    #[inline(never)]
    fn start_locked(
        &mut self,
        lease: &GpuLease,
        pack: &Pack<'_>,
        prior_unresolved: bool,
    ) -> Result<(), StartError> {
        let pci = lease.pci_token();
        let (sec2_root, owned_stale_wpr, wpr_has_gr, fuse_word) = {
            // SAFETY: called in sleepable worker/runtime context with a valid `GpuLease` and no recursive lock.
            let mut guard = unsafe { lease.lock_register_io() }.map_err(|e| {
                if prior_unresolved || !lease.gp104_pmu_i2c_recovery().is_clean() {
                    StartError::Unresolved(e)
                } else {
                    StartError::Clean(e)
                }
            })?;
            guard
                .check_or_claim_gp104_recovery()
                .map_err(StartError::Unresolved)?;
            // Fail closed across warm reopen while `retained_unload_dma` keeps SEC2 unload pages
            // pinned until PCI removal/cold reset drains them.
            if guard.devinit_progress().get() == DevinitProgress::DmaRetained {
                return Err(StartError::Unresolved(-5));
            }
            reconcile_non_wpr_under_guard(&mut guard).map_err(StartError::Unresolved)?;
            let sec2_root = self.inner_mut().layout.sec2_page(1);
            let mut rec = guard.gp104_pmu_i2c_recovery();
            let imported = guard.reserve_gp104_recovery_slot().map_err(|e| {
                if e == -5
                    || !rec.is_clean()
                    || (e == -16 && guard.gp104_slot_busy_for_same_die())
                {
                    StartError::Unresolved(e)
                } else {
                    StartError::Clean(e)
                }
            })?;
            if imported {
                reconcile_non_wpr_under_guard(&mut guard).map_err(StartError::Unresolved)?;
                rec = guard.gp104_pmu_i2c_recovery();
            }

            let existing_wpr = {
                let mut acr_io = AcrIo {
                    guard: &mut guard,
                    sec2_root,
                };
                acr_wpr_region::read_region(&mut acr_io, 1)
            };
            let existing = match existing_wpr {
                Ok(Ok(region)) => region,
                _ => {
                    return Err(if rec.wpr_unresolved() {
                        StartError::Unresolved(-5)
                    } else {
                        StartError::Clean(-5)
                    });
                }
            };
            let existing_state = classify_existing_wpr(existing, rec);
            match existing_state {
                ExistingWpr::Unlocked => {
                    if rec.wpr_unresolved() || rec.wpr_owned() {
                        // Region is observed unlocked: any recorded WPR1
                        // obligation is discharged without running unload.
                        rec.set_wpr_obligation(false);
                        guard.set_gp104_pmu_i2c_recovery(rec);
                    }
                    (sec2_root, false, false, 0)
                }
                ExistingWpr::OwnedLocked => {
                    let fuse = guard.read(flcn::REG_10AC08).unwrap_or(0);
                    (sec2_root, true, rec.wpr_has_gr_clients(), fuse)
                }
                ExistingWpr::ForeignLocked => {
                    // Pre-existing/foreign locked WPR1: this session did not
                    // acquire it and must never tear it down. Refuse cleanly
                    // (no obligations created) so the caller can keep using
                    // the legacy path without touching the foreign region.
                    // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
                    unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x14) };
                    return Err(StartError::Clean(-16));
                }
            }
        };
        if owned_stale_wpr {
            let unload_ok = matches!(
                run_acr_unload(lease, pci, sec2_root, pack, fuse_word, wpr_has_gr),
                Ok((NvStatus::OK, 0, Some(r1))) if is_wpr_unlocked(r1)
            );
            // SAFETY: called in sleepable worker/runtime context with a valid `GpuLease` and no recursive lock.
            if let Ok(guard) = unsafe { lease.lock_register_io() } {
                let mut rec = guard.gp104_pmu_i2c_recovery();
                rec.set_wpr_obligation(!unload_ok);
                if !unload_ok && wpr_has_gr {
                    rec.set_wpr_has_gr_clients(true);
                }
                guard.set_gp104_pmu_i2c_recovery(rec);
            } else if !unload_ok {
                let mut rec = crate::gpu::Gp104PmuI2cRecovery::default();
                rec.set_wpr_obligation(true);
                rec.set_wpr_has_gr_clients(wpr_has_gr);
                lease.retain_gp104_pmu_i2c_recovery(rec);
            }
            if !unload_ok {
                return Err(StartError::Unresolved(-5));
            }
        }

        let late_err = |e: i32| {
            if !lease.gp104_pmu_i2c_recovery().is_clean() {
                StartError::Unresolved(e)
            } else {
                StartError::Clean(e)
            }
        };
        let mut ws_buf =
            HeapBuf::alloc(mem::size_of::<Workspace>()).ok_or_else(|| late_err(-12))?;
        // SAFETY: `HeapBuf::alloc` provides page-aligned zeroed storage of at least `size_of::<Workspace>()` bytes with exclusive access.
        let ws = unsafe { &mut *(ws_buf.as_mut_slice().as_mut_ptr() as *mut Workspace) };
        // SAFETY: called in sleepable worker/runtime context with a valid `GpuLease` and no recursive lock.
        let mut guard = unsafe { lease.lock_register_io() }.map_err(late_err)?;

        let inner = self.inner_mut();
        boot_acr(&mut guard, inner, pack, ws).map_err(StartError::Clean)?;
        boot_pmu(&mut guard, inner).map_err(StartError::Clean)
    }

    /// Reads INA3221 board power in milliwatts through the active LS PMU session.
    #[inline(never)]
    pub fn poll_power_mw(&mut self, lease: &GpuLease, cfg: VbiosIna3221) -> Option<u32> {
        // SAFETY: called in sleepable worker/runtime context with a valid `GpuLease` and no recursive lock.
        let mut guard = unsafe { lease.lock_register_io() }.ok()?;
        let pci = lease.pci_token();
        let inner = self.inner_mut();
        if !inner.pmu_started || inner.transport.has_failed() {
            return None;
        }
        if inner.pramin.recovery_required() {
            let mut bus = Bus(&mut guard);
            if inner.pramin.recover(&mut bus).is_err() {
                return None;
            }
        }
        // Refresh cached 0x1700 PRAMIN window from hardware after acquiring the register lock
        // in case another owner moved the window between polls.
        refresh_pramin_window(&mut guard, &mut inner.pramin).ok()?;
        let SessionInner {
            layout,
            transport,
            pramin,
            cmd_buf,
            ..
        } = inner;
        let mut pmu_io = PmuIo {
            guard: &mut guard,
            win: pramin,
            layout,
            cmd_buf: cmd_buf.as_mut_slice(),
        };
        let res = pmu_i2c::ina3221_read_board_power_fxp8_8(
            &mut pmu_io,
            transport,
            u32::from(cfg.port),
            cfg.addr_7bit,
            [
                u32::from(cfg.shunts_fxp8_8[0]),
                u32::from(cfg.shunts_fxp8_8[1]),
                u32::from(cfg.shunts_fxp8_8[2]),
            ],
            PMU_I2C_SPEED_KHZ,
        );
        if inner.pramin.recovery_required() {
            let mut bus = Bus(&mut guard);
            let _ = inner.pramin.recover(&mut bus);
        }
        match res {
            Ok(reading) => {
                if !reading.is_ti_3221() {
                    // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
                    unsafe {
                        nv_rs_bringup_note(
                            pci,
                            NOTE_PMU_I2C_DETAIL,
                            0x6000_0000 | (u32::from(reading.mfg_id) << 16) | u32::from(reading.die_id),
                        );
                    }
                    return None;
                }
                nv_rs_core::gpu::thermal_power::is_valid_power_mw(reading.total_mw)
                    .then_some(reading.total_mw)
            }
            Err(err) => {
                // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
                unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_DETAIL, i2c_err_code(err)) };
                None
            }
        }
    }

    /// Halts the LS PMU and runs GP104 ACR Unload (`0x11413c0`) via the PMU
    /// generic bootloader (`0x11432e0`) so WPR1 is released cleanly.
    #[inline(never)]
    pub fn stop(mut self, lease: &GpuLease, fw_pack: Option<&Pack<'_>>) -> Result<(), i32> {
        let pci = lease.pci_token();
        let mut stop_err: Option<i32> = None;
        // SAFETY: called in sleepable worker/runtime context with a valid `GpuLease` and no recursive lock.
        let mut guard = match unsafe { lease.lock_register_io() } {
            Ok(g) => g,
            Err(err) => {
                let inner = self.inner_mut();
                let mut rec = crate::gpu::Gp104PmuI2cRecovery::default();
                let sec2 = inner.sec2_state.take();
                rec.set_sec2_state(sec2.as_ref());
                rec.sec2_root = inner.layout.sec2_page(1);
                rec.set_wpr_obligation(inner.wpr_loaded);
                if (inner.wpr_loaded || sec2.is_some()) && inner.gr_clients_staged {
                    rec.set_wpr_has_gr_clients(true);
                }
                rec.set_pmu_unresolved(inner.pmu_started);
                rec.set_pramin_restore(inner.pramin.pending_restore());
                lease.retain_gp104_pmu_i2c_recovery(rec);
                return Err(err);
            }
        };
        if self.inner_mut().pramin.recovery_required() {
            let mut bus = Bus(&mut guard);
            if self.inner_mut().pramin.recover(&mut bus).is_err() {
                stop_err = Some(-5);
                let mut rec = guard.gp104_pmu_i2c_recovery();
                if rec.pramin_restore().is_none() {
                    rec.set_pramin_restore(self.inner_mut().pramin.pending_restore());
                    guard.set_gp104_pmu_i2c_recovery(rec);
                }
            }
        }
        // Refresh cached 0x1700 PRAMIN window from hardware after reacquiring the register lock
        // in case another owner moved the window since the last poll (skip when a prior PRAMIN
        // restore is still pending so `stop` proceeds to its final recovery retry).
        if !self.inner_mut().pramin.recovery_required()
            && refresh_pramin_window(&mut guard, &mut self.inner_mut().pramin).is_err()
        {
            let inner = self.inner_mut();
            let mut rec = guard.gp104_pmu_i2c_recovery();
            let sec2 = inner.sec2_state.take();
            if sec2.is_some() {
                rec.set_sec2_state(sec2.as_ref());
                rec.sec2_root = inner.layout.sec2_page(1);
            }
            if inner.wpr_loaded {
                rec.set_wpr_obligation(true);
            }
            if (inner.wpr_loaded || sec2.is_some()) && inner.gr_clients_staged {
                rec.set_wpr_has_gr_clients(true);
            }
            rec.set_pmu_unresolved(rec.pmu_unresolved() || inner.pmu_started);
            if rec.pramin_restore().is_none() {
                rec.set_pramin_restore(inner.pramin.pending_restore());
            }
            guard.set_gp104_pmu_i2c_recovery(rec);
            return Err(-5);
        }
        let (wpr_loaded, gr_clients_staged, pmu_unresolved, sec2_root, fuse_word) = {
            let SessionInner {
                layout,
                transport,
                pramin,
                cmd_buf,
                sec2_state,
                pmu_started,
                wpr_loaded,
                gr_clients_staged,
            } = self.inner_mut();
            if let Some(mut st) = sec2_state.take() {
                let mut acr_io = AcrIo {
                    guard: &mut guard,
                    sec2_root: layout.sec2_page(1),
                };
                let fin = st.finish(&mut acr_io);
                if fin.is_err() || sec2_recovery_pending(&st) {
                    let mut rec = guard.gp104_pmu_i2c_recovery();
                    rec.set_sec2_state(Some(&st));
                    rec.sec2_root = layout.sec2_page(1);
                    if *wpr_loaded {
                        rec.set_wpr_obligation(true);
                    }
                    if *gr_clients_staged {
                        rec.set_wpr_has_gr_clients(true);
                    }
                    rec.set_pmu_unresolved(rec.pmu_unresolved() || *pmu_started);
                    if rec.pramin_restore().is_none() {
                        rec.set_pramin_restore(pramin.pending_restore());
                    }
                    guard.set_gp104_pmu_i2c_recovery(rec);
                    return Err(-5);
                }
                if st.submitted {
                    *wpr_loaded = true;
                }
            }
            let mut pmu_unresolved = false;
            if *pmu_started {
                let was_ready = transport.is_ready();
                let kernel_state = if was_ready {
                    pmu_irq_service::STATE_INIT_DONE
                } else {
                    pmu_irq_service::STATE_STARTED
                };
                let unload_res = {
                    let mut pmu_io = PmuIo {
                        guard: &mut guard,
                        win: pramin,
                        layout,
                        cmd_buf: cmd_buf.as_mut_slice(),
                    };
                    pmu_unload::unload(
                        &mut pmu_io,
                        transport,
                        &pmu_unload::Inputs {
                            kernel_state,
                            pmu_9a2: false,
                            buffer_mapped: false,
                        },
                    )
                };
                if let Err(st) = unload_res {
                    // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
                    unsafe {
                        nv_rs_bringup_note(pci, NOTE_PMU_I2C_DETAIL, 0x8000_0000 | st.0);
                    }
                } else if let Ok(out) = unload_res {
                    if !out.detached && was_ready {
                        // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
                        unsafe {
                            nv_rs_bringup_note(
                                pci,
                                NOTE_PMU_I2C_DETAIL,
                                0x8100_0000 | out.status.0,
                            );
                        }
                    }
                }
                transport.shut_down();
                let _ = guard.write(pmu_ls_start::IRQMCLR, pmu_ls_start::IRQMCLR_ALL);
                *pmu_started = false;

                let confirmed = match unload_res {
                    Ok(out)
                        if out.status == NvStatus::OK
                            && (out.detached || out.reset || !was_ready) =>
                    {
                        let reset_unlocked = guard
                            .read(pmu_unload::ENGINE_RESET_STATUS)
                            .is_ok_and(|w| w != u32::MAX && (w >> 4) & 1 != 0);
                        reset_unlocked || pmu_is_halted_or_reset(&mut guard)
                    }
                    _ => {
                        let mut bus = Bus(&mut guard);
                        pmu_reset_hold_release(&mut bus).is_ok()
                            && pmu_is_halted_or_reset(&mut guard)
                    }
                };
                if !confirmed {
                    pmu_unresolved = true;
                    stop_err = Some(-5);
                    let mut rec = guard.gp104_pmu_i2c_recovery();
                    rec.set_pmu_unresolved(true);
                    if *wpr_loaded {
                        rec.set_wpr_obligation(true);
                        if *gr_clients_staged {
                            rec.set_wpr_has_gr_clients(true);
                        }
                    }
                    guard.set_gp104_pmu_i2c_recovery(rec);
                }
            } else {
                transport.shut_down();
            }
            let fuse = if *wpr_loaded && !pmu_unresolved {
                guard.read(flcn::REG_10AC08).unwrap_or(0)
            } else {
                0
            };
            (*wpr_loaded, *gr_clients_staged, pmu_unresolved, layout.sec2_page(1), fuse)
        };
        drop(guard);

        if wpr_loaded {
            let mut wpr_released = false;
            if !pmu_unresolved {
                if let Some(pack) = fw_pack {
                    match run_acr_unload(lease, pci, sec2_root, pack, fuse_word, gr_clients_staged) {
                        Ok((status, mb, r1_opt)) => {
                            let unlocked = r1_opt.is_some_and(is_wpr_unlocked);
                            // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
                            unsafe {
                                if status == NvStatus::OK && mb == 0 && unlocked {
                                    nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x90);
                                    wpr_released = true;
                                } else {
                                    nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x91);
                                    nv_rs_bringup_note(
                                        pci,
                                        NOTE_PMU_I2C_DETAIL,
                                        (status.0 << 16) | (mb & 0xffff),
                                    );
                                    if let Some(r1) = r1_opt {
                                        nv_rs_bringup_note(
                                            pci,
                                            NOTE_PMU_I2C_DETAIL,
                                            (r1.start >> 12) as u32,
                                        );
                                        nv_rs_bringup_note(
                                            pci,
                                            NOTE_PMU_I2C_DETAIL,
                                            (r1.end >> 12) as u32,
                                        );
                                        nv_rs_bringup_note(
                                            pci,
                                            NOTE_PMU_I2C_DETAIL,
                                            r1.fourth | (r1.third << 4),
                                        );
                                    }
                                }
                            }
                        }
                        // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
                        Err(e) => unsafe {
                            nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x92);
                            nv_rs_bringup_note(pci, NOTE_PMU_I2C_DETAIL, (-e) as u32);
                        },
                    }
                }
            }
            if wpr_released {
                self.inner_mut().wpr_loaded = false;
                self.inner_mut().gr_clients_staged = false;
                // SAFETY: called in sleepable worker/runtime context with a valid `GpuLease` and no recursive lock.
                if let Ok(guard) = unsafe { lease.lock_register_io() } {
                    let mut rec = guard.gp104_pmu_i2c_recovery();
                    rec.set_wpr_obligation(false);
                    guard.set_gp104_pmu_i2c_recovery(rec);
                }
            } else {
                stop_err.get_or_insert(-5);
                // SAFETY: called in sleepable worker/runtime context with a valid `GpuLease` and no recursive lock.
                if let Ok(guard) = unsafe { lease.lock_register_io() } {
                    let mut rec = guard.gp104_pmu_i2c_recovery();
                    rec.set_wpr_obligation(true);
                    if gr_clients_staged {
                        rec.set_wpr_has_gr_clients(true);
                    }
                    guard.set_gp104_pmu_i2c_recovery(rec);
                } else {
                    let mut rec = crate::gpu::Gp104PmuI2cRecovery::default();
                    rec.set_wpr_obligation(true);
                    rec.set_wpr_has_gr_clients(gr_clients_staged);
                    lease.retain_gp104_pmu_i2c_recovery(rec);
                }
            }
        }

        if self.inner_mut().pramin.recovery_required() {
            // SAFETY: called in sleepable worker/runtime context with a valid `GpuLease` and no recursive lock.
            if let Ok(mut guard) = unsafe { lease.lock_register_io() } {
                let target = self.inner_mut().pramin.pending_restore();
                let mut bus = Bus(&mut guard);
                if self.inner_mut().pramin.recover(&mut bus).is_err() {
                    stop_err.get_or_insert(-5);
                    let mut rec = guard.gp104_pmu_i2c_recovery();
                    if rec.pramin_restore().is_none() {
                        rec.set_pramin_restore(target);
                        guard.set_gp104_pmu_i2c_recovery(rec);
                    }
                } else {
                    let mut rec = guard.gp104_pmu_i2c_recovery();
                    if rec.pramin_restore() == target {
                        rec.set_pramin_restore(None);
                        guard.set_gp104_pmu_i2c_recovery(rec);
                    }
                }
            } else {
                stop_err.get_or_insert(-5);
                let mut rec = crate::gpu::Gp104PmuI2cRecovery::default();
                rec.set_pramin_restore(self.inner_mut().pramin.pending_restore());
                lease.retain_gp104_pmu_i2c_recovery(rec);
            }
        }
        lease.release_gp104_recovery_if_clean();
        if lease.gp104_pmu_i2c_recovery().is_clean() {
            Ok(())
        } else {
            Err(stop_err.unwrap_or(-5))
        }
    }
}

#[inline(never)]
fn build_sec2_mapping(layout: &CarveLayout, hs_len: u32) -> Result<gp106_sec2::Mapping, i32> {
    gp106_sec2::Mapping::new(
        [
            layout.sec2_page(0),
            layout.sec2_page(1),
            layout.sec2_page(2),
            layout.sec2_page(3),
            layout.sec2_page(4),
            layout.sec2_page(5),
        ],
        layout.sec2_hs(),
        hs_len,
    )
    .map_err(|_| -22)
}

fn gp104_gr_preflight_ok(pack: &Pack<'_>) -> bool {
    wpr_blob::has_all_gp104_gr_records(pack)
        && wpr_blob::Firmware::Gp104.scratch_bytes(pack, None).is_ok()
}

fn is_gp104_boot0(boot0: u32) -> bool {
    matches!(
        legacy_hal::chip::profile_for_pmc_boot(boot0, 0).map(|p| p.id),
        Some(legacy_hal::chip::ChipId::Gp104)
    )
}

fn composed_gp104_gr_clients(composed: &wpr_blob::Composed) -> Result<bool, i32> {
    let slice = &composed.clients[..composed.count.min(wpr_blob::MAX_CLIENTS)];
    let has = |id: u32| slice.iter().flatten().any(|c| c.falcon_id == id);
    let (has_fecs, has_gpccs) = (has(wpr_blob::FALCON_FECS), has(wpr_blob::FALCON_GPCCS));
    if !has(wpr_blob::FALCON_PMU) || !has(wpr_blob::FALCON_SEC2) || has_fecs != has_gpccs {
        return Err(-22);
    }
    Ok(has_fecs)
}

/// Composes either 4-client GP104 WPR (`wpr_blob::Firmware::Gp104`) or 2-client (`gp106_wpr`).
#[inline(never)]
fn compose_wpr_image(
    pci: *mut c_void,
    use_gp104_4client: bool,
    inputs: &wpr_blob::Inputs,
    pack: &Pack<'_>,
    ws: &mut Workspace,
    composed: &mut wpr_blob::Composed,
) -> Result<(HeapBuf, AllocationRequest, bool), i32> {
    if use_gp104_4client {
        let scratch_sz = wpr_blob::Firmware::Gp104
            .scratch_bytes(pack, None)
            .map_err(|_| -22)?;
        let mut scratch = HeapBuf::alloc(scratch_sz).ok_or(-12)?;
        let mut wpr_buf = HeapBuf::alloc(WPR_BYTES as usize).ok_or(-12)?;
        let ok = wpr_blob::Firmware::Gp104
            .compose_into(
                pack,
                inputs,
                ws,
                scratch.as_mut_slice(),
                wpr_buf.as_mut_slice(),
                composed,
            )
            .is_ok()
            && u64::from(composed.request.allocation_bytes) <= WPR_BYTES
            && composed.total_bytes > 0
            && composed.total_bytes & 3 == 0
            && composed.total_bytes <= composed.request.allocation_bytes;
        let gr_clients = if ok {
            composed_gp104_gr_clients(composed).ok()
        } else {
            None
        };
        let Some(gr_staged) = gr_clients else {
            // SAFETY: `pci` is null or valid for this GPU lease; `nv_rs_bringup_note` handles null and copies immediate diagnostic words.
            unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x20) };
            return Err(-22);
        };
        return Ok((wpr_buf, composed.request, gr_staged));
    }
    let req_scratch_sz = gp106_wpr::scratch_bytes(pack).map_err(|_| -22)?;
    let mut req_scratch = HeapBuf::alloc(req_scratch_sz).ok_or(-12)?;
    let wpr_req = gp106_wpr::request(pack, ws, req_scratch.as_mut_slice()).map_err(|_| -22)?;
    if u64::from(wpr_req.allocation_bytes) > WPR_BYTES {
        return Err(-22);
    }
    let mut wpr_buf = HeapBuf::alloc(wpr_req.allocation_bytes as usize).ok_or(-12)?;
    let g_in = gp106_wpr::Inputs {
        region_base: inputs.region_base,
        debug_word: inputs.pmu_debug_word,
        pmu_hwcfg: inputs.pmu_hwcfg,
        sec2_hwcfg: inputs.sec2_hwcfg,
    };
    let Some(dst) = wpr_buf.as_mut_slice().get_mut(..wpr_req.logical_bytes as usize) else {
        // SAFETY: `pci` is null or valid for this GPU lease; `nv_rs_bringup_note` handles null and copies immediate diagnostic words.
        unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x20) };
        return Err(-22);
    };
    if gp106_wpr::compose_into(pack, &g_in, ws, req_scratch.as_mut_slice(), dst, composed).is_err()
    {
        // SAFETY: `pci` is null or valid for this GPU lease; `nv_rs_bringup_note` handles null and copies immediate diagnostic words.
        unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x20) };
        return Err(-22);
    }
    Ok((wpr_buf, wpr_req, false))
}

#[inline(never)]
fn prepare_wpr_and_upload(
    guard: &mut LockedGpuRegisters,
    layout: &CarveLayout,
    boot0: u32,
    pack: &Pack<'_>,
    ws: &mut Workspace,
    win: &mut pramin::Window,
    descriptor: &mut [u8; 0x54],
) -> Result<(u32, u32, u32, bool), i32> {
    let pci = guard.pci_token();
    let use_gp104_4client = is_gp104_boot0(boot0) && wpr_blob::has_any_gp104_gr_record(pack);
    if use_gp104_4client {
        if !gp104_gr_preflight_ok(pack) {
            return Err(-22);
        }
    } else {
        let _ = gp106_wpr::scratch_bytes(pack).map_err(|_| -22)?;
    }
    let acr_scratch_sz = gp106_acr::scratch_bytes(pack).map_err(|_| -22)?;
    let mut acr_scratch = HeapBuf::alloc(acr_scratch_sz).ok_or(-12)?;
    let mut sec2_pages = HeapBuf::alloc(gp106_sec2::STORAGE_BYTES).ok_or(-12)?;
    let mut pmu_pages = HeapBuf::alloc(PMU_PT_PAGES * K4 as usize).ok_or(-12)?;
    let zero_page = HeapBuf::alloc(K4 as usize).ok_or(-12)?;

    let debug_word = guard.read(flcn::REG_10AC08)?;
    let pmu_hwcfg = guard.read(pmu_ls_start::HWCFG)?;
    let sec2_hwcfg = guard.read(gp106_sec2_boot::BASE + 0x108)?;
    if !legacy_hal::readable_u32(debug_word)
        || !legacy_hal::readable_u32(pmu_hwcfg)
        || !legacy_hal::readable_u32(sec2_hwcfg)
    {
        return Err(-5);
    }

    let mut composed_buf = HeapBuf::alloc(mem::size_of::<wpr_blob::Composed>()).ok_or(-12)?;
    // SAFETY: `composed_buf` is exclusively owned `HeapBuf` of `size_of::<wpr_blob::Composed>()` bytes; every field is initialized before forming `&mut *ptr`.
    let composed = unsafe {
        let ptr = composed_buf.as_mut_slice().as_mut_ptr() as *mut wpr_blob::Composed;
        (&raw mut (*ptr).total_bytes).write(0);
        (&raw mut (*ptr).count).write(0);
        (&raw mut (*ptr).request.logical_bytes).write(0);
        (&raw mut (*ptr).request.allocation_bytes).write(0);
        (&raw mut (*ptr).request.alignment).write(0);
        (&raw mut (*ptr).request.attributes).write([0, 0]);
        for i in 0..wpr_blob::MAX_CLIENTS {
            (&raw mut (*ptr).clients[i]).write(black_box(None));
        }
        &mut *ptr
    };
    let (mut wpr_buf, wpr_req, gr_clients_staged) = compose_wpr_image(
        pci,
        use_gp104_4client,
        &wpr_blob::Inputs {
            region_base: layout.wpr_primary(),
            pmu_debug_word: debug_word,
            nvdec_select_word: None,
            pmu_hwcfg,
            sec2_hwcfg,
        },
        pack,
        ws,
        composed,
    )?;

    let hs = {
        let mut acr_io = AcrIo {
            guard,
            sec2_root: layout.sec2_page(1),
        };
        match gp106_acr::prepare(&mut acr_io, pack, ws, acr_scratch.as_mut_slice()) {
            Ok(Ok(img)) => img,
            Ok(Err(st)) => {
                // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
                unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_DETAIL, st.0) };
                return Err(-5);
            }
            Err(_) => return Err(-22),
        }
    };
    let wpr_region = gp106_acr::WprRegion {
        primary: layout.wpr_primary(),
        shadow: layout.wpr_shadow(),
        bytes: wpr_req.allocation_bytes,
        attributes: wpr_req.attributes,
    };
    gp106_acr::patch_wpr(hs.bytes, hs.layout, wpr_region).map_err(|_| -22)?;

    let hs_len = hs.bytes.len() as u32;
    let mapping = build_sec2_mapping(layout, hs_len)?;
    mapping
        .prepare(sec2_pages.as_mut_slice())
        .map_err(|_| -22)?;
    mapping
        .write_dma_descriptor(hs.layout, descriptor)
        .map_err(|_| -22)?;

    encode_pmu_page_tables(pmu_pages.as_mut_slice(), layout).map_err(|_| -22)?;
    pramin_zero_range(
        guard,
        win,
        zero_page.as_slice(),
        layout.pmu_surface(),
        PMU_SURF_ALLOC_BYTES,
    )
    .map_err(|_| -5)?;
    {
        let mut bus = Bus(guard);
        win.write(&mut bus, layout.pmu_page(0), pmu_pages.as_slice())
            .map_err(|_| -5)?;
    }

    let wpr_slice = wpr_buf
        .as_mut_slice()
        .get_mut(..wpr_region.bytes as usize)
        .ok_or(-22)?;
    let upload_res = gp106_upload::upload(
        guard,
        win,
        &mapping,
        wpr_region,
        gp106_upload::Images {
            hs: hs.bytes,
            wpr: wpr_slice,
            logical_bytes: composed.total_bytes,
            pages: sec2_pages.as_slice(),
        },
    );
    if upload_res.is_err() {
        let _ = gp106_upload::recover(guard, win);
        // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
        unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x25) };
        return Err(-5);
    }
    Ok((
        hs_len,
        wpr_region.bytes,
        wpr_region.attributes[1],
        gr_clients_staged,
    ))
}

#[inline(never)]
fn boot_acr(
    guard: &mut LockedGpuRegisters,
    inner: &mut SessionInner,
    pack: &Pack<'_>,
    ws: &mut Workspace,
) -> Result<(), i32> {
    let pci = guard.pci_token();
    let layout = &inner.layout;
    let win = &mut inner.pramin;

    let sec2 = {
        let mut acr_io = AcrIo {
            guard,
            sec2_root: layout.sec2_page(1),
        };
        gp106_sec2_inputs::read(&mut acr_io).map_err(|e| {
            // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
            unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_DETAIL, e_code(&e)) };
            -5
        })?
    };
    let boot0 = guard.read(0)?;
    if !legacy_hal::readable_u32(boot0) {
        return Err(-5);
    }

    let mut desc_buf = HeapBuf::alloc(0x54).ok_or(-12)?;
    let descriptor: &mut [u8; 0x54] = desc_buf
        .as_mut_slice()
        .try_into()
        .map_err(|_| -22)?;
    let (hs_len, wpr_bytes, wpr_attr1, gr_clients_staged) =
        prepare_wpr_and_upload(guard, layout, boot0, pack, ws, win, descriptor)?;
    let mapping = build_sec2_mapping(layout, hs_len)?;

    let loader_scratch_sz = gp106_acr::loader_scratch_bytes(pack).map_err(|_| -22)?;
    let mut loader_scratch = HeapBuf::alloc(loader_scratch_sz).ok_or(-12)?;
    let sec2_loader = match gp106_acr::prepare_loader(
        pack,
        ws,
        loader_scratch.as_mut_slice(),
        0x4000,
    ) {
        Ok(Ok(loader)) => loader,
        _ => return Err(-22),
    };
    let loader = gp106_sec2_boot::Loader::new(sec2_loader.code, sec2_loader.entry, 0x4000)
        .map_err(|_| -22)?;

    let mut acr_io = AcrIo {
        guard,
        sec2_root: layout.sec2_page(1),
    };
    let mut run_state = gp106_sec2_run::State::new();
    let mut reset_fields = gp106_sec2_control::ResetFields::default();
    let reset_inputs = gp106_sec2_control::ResetInputs {
        enable_mask: sec2.enable_mask,
        boot0,
        interrupt_managed: false,
    };
    let run_res = gp106_sec2_run::run(
        &mut acr_io,
        &mut run_state,
        &mut reset_fields,
        reset_inputs,
        &mapping,
        descriptor,
        &loader,
    );
    match run_res {
        Ok(NvStatus::OK) => {
            inner.wpr_loaded = true;
            inner.gr_clients_staged = gr_clients_staged;
            if sec2_recovery_pending(&run_state) {
                let _ = run_state.finish(&mut acr_io);
                if sec2_recovery_pending(&run_state) {
                    inner.sec2_state = Some(run_state);
                    return Err(-5);
                }
            }
        }
        Ok(st) => {
            // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
            unsafe {
                nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x30);
                nv_rs_bringup_note(pci, NOTE_PMU_I2C_DETAIL, st.0);
            }
            if sec2_recovery_pending(&run_state) {
                let _ = run_state.finish(&mut acr_io);
                if sec2_recovery_pending(&run_state) {
                    if run_state.submitted {
                        inner.gr_clients_staged = gr_clients_staged;
                    }
                    inner.sec2_state = Some(run_state);
                }
            }
            if run_state.submitted
                && !matches!(
                    acr_wpr_region::read_region(&mut acr_io, 1),
                    Ok(Ok(r1)) if is_wpr_unlocked(r1)
                )
            {
                inner.wpr_loaded = true;
                inner.gr_clients_staged = gr_clients_staged;
            }
            return Err(-5);
        }
        Err(err) => {
            // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
            unsafe {
                nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x31);
                nv_rs_bringup_note(pci, NOTE_PMU_I2C_DETAIL, sec2_err_code(err));
            }
            if sec2_recovery_pending(&run_state) {
                let _ = run_state.finish(&mut acr_io);
                if sec2_recovery_pending(&run_state) {
                    if run_state.submitted {
                        inner.gr_clients_staged = gr_clients_staged;
                    }
                    inner.sec2_state = Some(run_state);
                }
            }
            if run_state.submitted
                && !matches!(
                    acr_wpr_region::read_region(&mut acr_io, 1),
                    Ok(Ok(r1)) if is_wpr_unlocked(r1)
                )
            {
                inner.wpr_loaded = true;
                inner.gr_clients_staged = gr_clients_staged;
            }
            return Err(-5);
        }
    }

    let Ok((mb_status, mb)) = gp106_acr_verify::check_mailbox(&mut acr_io) else {
        return Err(-5);
    };
    if mb_status != NvStatus::OK {
        // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
        unsafe {
            nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x32);
            nv_rs_bringup_note(pci, NOTE_PMU_I2C_DETAIL, mb.first);
        }
        return Err(-5);
    }
    let expect = gp106_acr_verify::WprExpectation {
        primary: layout.wpr_primary(),
        allocation_bytes: wpr_bytes,
        write_mask: wpr_attr1,
    };
    if let Ok(st) = gp106_acr_verify::check_regions(&mut acr_io, expect) {
        if st != NvStatus::OK {
            let r1 = acr_wpr_region::read_region(&mut acr_io, 1)
                .map_err(|_| -5)?
                .map_err(|_| -5)?;
            let r1_ok = r1.start == layout.wpr_primary()
                && r1.end == layout.wpr_primary() + u64::from(wpr_bytes) - 1
                && r1.fourth == wpr_attr1;
            if !r1_ok {
                // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
                unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x33) };
                return Err(-5);
            }
        }
    } else {
        // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
        unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x34) };
        return Err(-5);
    }
    if inner.gr_clients_staged {
        // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
        unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, NOTE_STAGE_GP104_GR_WPR) };
    }
    Ok(())
}

#[inline(never)]
fn boot_pmu(guard: &mut LockedGpuRegisters, inner: &mut SessionInner) -> Result<(), i32> {
    let pci = guard.pci_token();
    let SessionInner {
        layout,
        transport,
        pramin,
        cmd_buf,
        pmu_started,
        ..
    } = inner;

    let load_outcome = match {
        let mut pmu_io = PmuIo {
            guard,
            win: pramin,
            layout,
            cmd_buf: cmd_buf.as_mut_slice(),
        };
        pmu_ls_start::load(
            &mut pmu_io,
            &pmu_ls_start::Inputs {
                instance_address: layout.pmu_page(0),
                surface_address: layout.pmu_surface(),
                surface_bytes: PMU_SURF_BYTES,
                buffer: false,
                boot_vector: PMU_BOOT_VECTOR,
                os_version: PMU_OS_WORD,
                gpu_90c: false,
                gpu_916: false,
                gpu_6d59: false,
                argument_cb0: 0,
                gcx: false,
                lpwr_gating: false,
                second_surface: false,
            },
        )
    } {
        Ok(outcome) => outcome,
        Err(st) => {
            if !pmu_is_halted_or_reset(guard) {
                *pmu_started = true;
            }
            // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
            unsafe {
                nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x40);
                nv_rs_bringup_note(pci, NOTE_PMU_I2C_DETAIL, st.0);
            }
            return Err(-5);
        }
    };
    if load_outcome.status != NvStatus::OK || load_outcome.state != pmu_irq_service::STATE_STARTED
    {
        // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
        unsafe {
            nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x41);
            nv_rs_bringup_note(pci, NOTE_PMU_I2C_DETAIL, load_outcome.status.0);
        }
        *pmu_started =
            load_outcome.state != pmu_irq_service::STATE_NONE || !pmu_is_halted_or_reset(guard);
        return Err(-5);
    }
    *pmu_started = true;

    let mut pmu_io = PmuIo {
        guard,
        win: pramin,
        layout,
        cmd_buf: cmd_buf.as_mut_slice(),
    };
    let gate = pmu_irq_service::Gate::running(pmu_irq_service::STATE_STARTED);
    let mut scratch = [0u8; 0x18];
    let mut init_ok = false;
    for _ in 0..INIT_TIMEOUT_POLLS {
        if pmu_fbq::Io::interrupt_pass(&mut pmu_io).map_err(|_| -5)? {
            match pmu_irq_service::service(&mut pmu_io, transport, &gate, &mut scratch) {
                Ok(pass) => {
                    if let Some(st) = pass.init {
                        init_ok = st == NvStatus::OK;
                        if !init_ok {
                            // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
                            unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_DETAIL, st.0) };
                        }
                        break;
                    }
                }
                Err(st) => {
                    // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
                    unsafe {
                        nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x43);
                        nv_rs_bringup_note(pci, NOTE_PMU_I2C_DETAIL, st.0);
                    }
                    return Err(-5);
                }
            }
        }
        // SAFETY: thread-safe busy-wait delay helper.
        unsafe { nv_rs_os_busy_us(POLL_STEP_US) };
    }
    if !init_ok {
        // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
        unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x42) };
        return Err(-110);
    }
    transport.interrupt_entry = Some(pmu_irq_service::Gate::running(
        pmu_irq_service::STATE_INIT_DONE,
    ));
    // SAFETY: `pci` is valid for this GPU lease; `nv_rs_bringup_note` copies immediate diagnostic words.
    unsafe { nv_rs_bringup_note(pci, NOTE_PMU_I2C_STAGE, 0x01) };
    Ok(())
}

impl Drop for Session {
    fn drop(&mut self) {
        // Drop inner HeapBuf (`cmd_buf`) before freeing `storage`.
        // SAFETY: `Session::storage` is exclusively owned, aligned via `HeapBuf`, and initialized to a valid `SessionInner`.
        unsafe {
            core::ptr::drop_in_place(self.storage.as_mut_slice().as_mut_ptr() as *mut SessionInner);
        }
    }
}

#[inline(never)]
fn run_acr_unload(
    lease: &GpuLease,
    pci: *mut c_void,
    sec2_root: u64,
    pack: &Pack<'_>,
    fuse_word: u32,
    need_pgraph: bool,
) -> Result<(NvStatus, u32, Option<acr_wpr_region::Region>), i32> {
    // SAFETY: called in sleepable worker/runtime context with a valid `GpuLease` and no recursive lock.
    let mut guard = unsafe { lease.lock_register_io() }?;
    // Match OBJACR Unload (_nv016972rm -> _nv016925rm / acr_unload::unlock): never
    // launch the HS unload image when WPR1 is already unlocked or unreadable.
    let initial_wpr = {
        let mut acr_io = AcrIo {
            guard: &mut guard,
            sec2_root,
        };
        acr_wpr_region::read_region(&mut acr_io, 1)
    };
    match initial_wpr {
        Ok(Ok(r1)) if is_wpr_unlocked(r1) => return Ok((NvStatus::OK, 0, Some(r1))),
        Ok(Ok(_)) => {}
        _ => return Err(-5),
    }

    let mut ws_buf = HeapBuf::alloc(mem::size_of::<Workspace>()).ok_or(-12)?;
    // SAFETY: `HeapBuf::alloc` provides page-aligned zeroed storage of at least `size_of::<Workspace>()` bytes with exclusive access.
    let workspace = unsafe { &mut *(ws_buf.as_mut_slice().as_mut_ptr() as *mut Workspace) };
    let mut image = HeapBuf::alloc(UNLOAD_SCRATCH_MAX).ok_or(-12)?;
    let meta = decode_acr_unload_image(pack, workspace, image.as_mut_slice())?;

    let img = image.as_mut_slice();
    let (patch_loc, sig_bytes) =
        acr_unload_sig_patch(pack, meta.img_len, Some((fuse_word >> 20) & 1 != 0))?;
    for (i, b) in sig_bytes.iter().enumerate() {
        img[patch_loc + i] = *b;
    }

    let bl_scratch_sz = acr_unload::loader_scratch_bytes(pack).map_err(|_| -22)?;
    let mut bl_scratch = HeapBuf::alloc(bl_scratch_sz).ok_or(-12)?;

    let dma_bytes = meta.img_len.next_multiple_of(4096) as u64;
    // SAFETY: `pci` is a live bus-master-capable PCI device token owned by `lease` for the duration of `guard`.
    let mut dma = unsafe { LinuxDma::from_owned_pci(pci, 32) }.map_err(|e| e.0)?;
    let backing = match dma.allocate(dma_bytes, 0x1000) {
        Ok(b) => b,
        Err(e) => {
            let _ = dma.close();
            return Err(e.0);
        }
    };
    let mapping = match dma.map(&backing) {
        Ok(m) => m,
        Err(e) => {
            let _ = dma.release(&backing);
            let _ = dma.close();
            return Err(e.0);
        }
    };
    // SAFETY: `backing` is a newly allocated coherent DMA buffer of at least `meta.img_len` bytes.
    let staged = unsafe { dma.write_backing(&backing, 0, &img[..meta.img_len]) }.is_ok()
        && dma.sync_for_device(&backing, &mapping, 0, dma_bytes).is_ok();
    if !staged {
        let _ = dma.unmap(&backing, &mapping);
        let _ = dma.release(&backing);
        let _ = dma.close();
        return Err(-5);
    }

    let mut desc = [0u8; 0x54];
    let data_dma = mapping.address.saturating_add(u64::from(meta.os_data_off));
    nv_rs_core::le::idx::put_u32(&mut desc, 0x20, 4);
    nv_rs_core::le::idx::put_u64(&mut desc, 0x24, mapping.address);
    nv_rs_core::le::idx::put_u32(&mut desc, 0x2c, meta.os_code_off);
    nv_rs_core::le::idx::put_u32(&mut desc, 0x30, meta.os_code_sz);
    nv_rs_core::le::idx::put_u32(&mut desc, 0x34, meta.app_code_off);
    nv_rs_core::le::idx::put_u32(&mut desc, 0x38, meta.app_code_sz);
    nv_rs_core::le::idx::put_u64(&mut desc, 0x40, data_dma);
    nv_rs_core::le::idx::put_u32(&mut desc, 0x48, meta.os_data_sz);

    let mut pmu_state = acr_unload::PmuState {
        word_f60: acr_unload::NO_IMAGE,
        ..acr_unload::PmuState::default()
    };
    let exec_res = (|| {
        const PCI_COMMAND: u32 = 0x8_8004;
        const PCI_BUS_MASTER: u32 = 0x4;
        let pci_cmd = guard.read(PCI_COMMAND).unwrap_or(u32::MAX);
        if pci_cmd == u32::MAX {
            return Err(-5);
        }
        let pgraph_enabled = if need_pgraph {
            enable_pgraph_for_acr_unload(&mut guard)?
        } else {
            false
        };
        let master_was_on = pci_cmd & PCI_BUS_MASTER != 0;
        // SAFETY: `pci` is valid and `guard` serializes config/register modifications on this GPU.
        if !master_was_on && unsafe { nv_rs_pci_bus_master(pci, true) } != 0 {
            restore_or_record_pgraph(&mut guard, pgraph_enabled);
            return Err(-5);
        }

        let mut io = DevinitIo {
            guard: &mut guard,
        };
        let mut flcn_state = acr_unload::PmuFalcon {
            byte_3aa: true,
            byte_3bb: true,
            ..acr_unload::PmuFalcon::default()
        };
        let inputs = gp104_devinit_inputs();
        let launch_res = acr_unload::launch_hs(
            &mut io,
            pack,
            workspace,
            bl_scratch.as_mut_slice(),
            &mut flcn_state,
            &mut pmu_state,
            &inputs,
            &desc,
        );
        let pgraph_restored = if !pgraph_enabled {
            true
        } else {
            let pmu_stopped = pmu_state.stop_confirmed || pmu_is_halted_or_reset(&mut guard);
            let restored = pmu_stopped && restore_pgraph_after_acr_unload(&mut guard, true);
            if !restored {
                record_pgraph_restore_gated(&mut guard, !pmu_stopped);
            }
            restored
        };
        let master_restored = if !master_was_on {
            // SAFETY: `pci` is valid and `guard` serializes config/register modifications on this GPU.
            unsafe { nv_rs_pci_bus_master(pci, false) == 0 }
        } else {
            true
        };
        let status = launch_res.map_err(|_| -5)?;
        if !pgraph_restored || !master_restored {
            return Err(-5);
        }
        let mb = guard.read(pmu_ls_start::PMU_BASE + 0x040).unwrap_or(u32::MAX);
        let mut acr_io = AcrIo {
            guard: &mut guard,
            sec2_root,
        };
        let r1_opt = acr_wpr_region::read_region(&mut acr_io, 1)
            .ok()
            .and_then(Result::ok);
        Ok((status, mb, r1_opt))
    })();

    let halted_or_reset = pmu_is_halted_or_reset(&mut guard);
    if acr_unload_dma_can_release(&pmu_state, halted_or_reset, exec_res.is_ok()) {
        if dma.unmap(&backing, &mapping).is_ok() {
            let _ = dma.release(&backing);
        }
        if dma.close_in_place().is_ok() {
            return exec_res;
        }
    }
    guard.retain_devinit_dma(dma);
    Err(-5)
}

/// Ungates `NV_PMC_ENABLE_PGRAPH` before stock `0x11413c0` ACR unload resets FECS/GPCCS.
/// Returns `Ok(true)` when this call enabled PGRAPH (caller must restore), `Ok(false)` if already on.
fn enable_pgraph_for_acr_unload(guard: &mut LockedGpuRegisters) -> Result<bool, i32> {
    use legacy_hal::pre_gsp_boot::{
        FALCON_DMACTL, FALCON_DMACTL_SCRUBBING, FECS_FALCON_BASE, GPCCS_FALCON_BASE, NV_PMC_ENABLE,
        NV_PMC_ENABLE_PGRAPH,
    };
    let pmc = guard.read(NV_PMC_ENABLE).unwrap_or(u32::MAX);
    if !legacy_hal::readable_u32(pmc) {
        return Err(-5);
    }
    if pmc & NV_PMC_ENABLE_PGRAPH != 0 {
        return Ok(false);
    }
    let ok = guard.write(NV_PMC_ENABLE, pmc | NV_PMC_ENABLE_PGRAPH).is_ok()
        && guard
            .read(NV_PMC_ENABLE)
            .is_ok_and(|v| legacy_hal::readable_u32(v) && v & NV_PMC_ENABLE_PGRAPH != 0);
    if !ok {
        restore_or_record_pgraph(guard, true);
        return Err(-5);
    }
    for _ in 0..1000 {
        let (fecs, gpccs) = (
            guard.read(FECS_FALCON_BASE + FALCON_DMACTL).unwrap_or(u32::MAX),
            guard.read(GPCCS_FALCON_BASE + FALCON_DMACTL).unwrap_or(u32::MAX),
        );
        if !legacy_hal::readable_u32(fecs) || !legacy_hal::readable_u32(gpccs) {
            break;
        }
        if ((fecs | gpccs) & FALCON_DMACTL_SCRUBBING) == 0 {
            return Ok(true);
        }
        // SAFETY: thread-safe busy-wait delay helper.
        unsafe { nv_rs_os_busy_us(POLL_STEP_US) };
    }
    restore_or_record_pgraph(guard, true);
    Err(-5)
}

fn restore_or_record_pgraph(guard: &mut LockedGpuRegisters, we_enabled: bool) {
    if !restore_pgraph_after_acr_unload(guard, we_enabled) {
        record_pgraph_restore_gated(guard, false);
    }
}

fn restore_pgraph_after_acr_unload(guard: &mut LockedGpuRegisters, we_enabled: bool) -> bool {
    use legacy_hal::pre_gsp_boot::{NV_PMC_ENABLE, NV_PMC_ENABLE_PGRAPH};
    if !we_enabled {
        return true;
    }
    let cur = guard.read(NV_PMC_ENABLE).unwrap_or(u32::MAX);
    if !legacy_hal::readable_u32(cur) {
        return false;
    }
    if cur & NV_PMC_ENABLE_PGRAPH == 0 {
        return true;
    }
    guard
        .write(NV_PMC_ENABLE, cur & !NV_PMC_ENABLE_PGRAPH)
        .is_ok()
        && guard
            .read(NV_PMC_ENABLE)
            .is_ok_and(|v| legacy_hal::readable_u32(v) && v & NV_PMC_ENABLE_PGRAPH == 0)
}

fn record_pgraph_restore_gated(guard: &mut LockedGpuRegisters, pmu_unresolved: bool) {
    let mut rec = guard.gp104_pmu_i2c_recovery();
    rec.set_pgraph_restore_gated(true);
    if pmu_unresolved {
        rec.set_pmu_unresolved(true);
    }
    guard.set_gp104_pmu_i2c_recovery(rec);
}

/// Decides whether the ACR unload launch may release its DMA context.
///
/// `stop_confirmed` is recorded completion evidence from the unload launch itself
/// (both reset steps and the Falcon halt were observed). The `word_f60 == NO_IMAGE`
/// fallback never matches the HS launch path because `launch` leaves `IMAGE_TYPE`
/// in `word_f60`. Retain DMA unless recorded evidence or a valid current halt/reset
/// observation confirms the stop.
fn acr_unload_dma_can_release(
    pmu_state: &acr_unload::PmuState,
    halted_or_reset: bool,
    exec_ok: bool,
) -> bool {
    !pmu_state.descriptor_written
        || halted_or_reset
        || pmu_state.stop_confirmed
        || (exec_ok && !pmu_state.byte_42f && pmu_state.word_f60 == acr_unload::NO_IMAGE)
}

fn e_code(e: &gp106_sec2_inputs::Error) -> u32 {
    match e {
        gp106_sec2_inputs::Error::Register(s) => 0x1000 | s.0,
        gp106_sec2_inputs::Error::Pbdma => 0x2001,
        gp106_sec2_inputs::Error::Format => 0x2002,
        gp106_sec2_inputs::Error::Absent => 0x2003,
        gp106_sec2_inputs::Error::Changed => 0x2004,
    }
}

fn sec2_err_code(e: gp106_sec2_run::Error) -> u32 {
    match e {
        gp106_sec2_run::Error::State => 0x3001,
        gp106_sec2_run::Error::EnableMask => 0x3002,
        gp106_sec2_run::Error::Service(s) => 0x3100 | s.0,
        gp106_sec2_run::Error::Executed(s) => 0x3200 | s.0,
        gp106_sec2_run::Error::Loader(_) => 0x3003,
    }
}

fn i2c_err_code(e: nv_rs_core::gpu::pmgr_i2c::I2cError) -> u32 {
    use nv_rs_core::gpu::pmgr_i2c::I2cError;
    match e {
        I2cError::InvalidPort => 0x4001,
        I2cError::BusError => 0x4002,
        I2cError::NoAck => 0x4003,
        I2cError::Timeout => 0x4004,
        I2cError::BusBusy => 0x4005,
        I2cError::InvalidSample => 0x4006,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carve_layout_is_aligned_and_disjoint_inside_top_band() {
        let layout = CarveLayout::from_vram(Some(8u64 << 30), 8u64 << 30, &[], &[]).unwrap();
        assert_eq!(layout.base, 0x1_ffc0_0000);
        assert_eq!(layout.wpr_shadow() & 0x1_ffff, 0);
        assert_eq!(layout.wpr_primary() & 0x1_ffff, 0);
        assert_eq!(layout.wpr_primary() - layout.wpr_shadow(), WPR_BYTES);
        assert!(layout.pmu_page(PMU_PT_PAGES - 1) + K4 <= layout.base + pmu_i2c::CARVE_BYTES);
        assert!(CarveLayout::from_vram(None, 8u64 << 30, &[], &[]).is_none());
        assert!(CarveLayout::from_vram(Some(256 << 20), 256 << 20, &[], &[]).is_none());
    }

    #[test]
    fn pmu_reset_ends_the_scrub_wait_early_only_for_a_lost_gpu() {
        extern crate std;
        struct Io {
            dmactl: std::vec::Vec<u32>,
            boot0: u32,
            polls: usize,
            boot0_reads: usize,
            writes: std::vec::Vec<(u32, u32)>,
        }
        impl RegisterIo for Io {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(match offset {
                    pmu_unload::ENGINE_RESET_STATUS => 0x10,
                    pmu_ls_start::DMACTL => {
                        let last = self.dmactl.len() - 1;
                        self.polls += 1;
                        self.dmactl[last.min(self.polls - 1)]
                    }
                    NV_PMC_BOOT_0 => {
                        self.boot0_reads += 1;
                        self.boot0
                    }
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.writes.push((offset, value));
                Ok(())
            }
        }
        let timeout = Err(NvStatus(0x65));
        for (dmactl, boot0, expected, polls, boot0_reads) in [
            (std::vec![6, 4, 0], 0x1340_00a1, Ok(()), 3, 0),
            // The GPU still answers: all ones alone does not end the wait.
            (std::vec![u32::MAX, 0], 0x1340_00a1, Ok(()), 2, 1),
            (std::vec![u32::MAX], u32::MAX, timeout, 1, 1),
            (std::vec![6], u32::MAX, timeout, 10_000, 0),
        ] {
            let mut io = Io { dmactl, boot0, polls: 0, boot0_reads: 0, writes: std::vec![] };
            assert_eq!(pmu_reset_hold_release(&mut io), expected);
            assert_eq!((io.polls, io.boot0_reads), (polls, boot0_reads));
            assert_eq!(
                io.writes,
                [(pmu_unload::ENGINE_RESET, 1), (pmu_unload::ENGINE_RESET, 0)]
            );
        }
    }

    #[test]
    fn encode_pmu_page_tables_populates_pascal_pdb_and_ptes() {
        extern crate std;
        let layout = CarveLayout::from_vram(Some(8u64 << 30), 8u64 << 30, &[], &[]).unwrap();
        let mut buf = std::vec![0u8; PMU_PT_PAGES * K4 as usize];
        encode_pmu_page_tables(&mut buf, &layout).unwrap();
        let slice = buf.as_slice();
        let va_lim = u64::from_le_bytes(slice[0x208..0x210].try_into().unwrap());
        assert_eq!(va_lim, pmu_bar2::VA_LIMIT);
        let pde0 = u64::from_le_bytes(slice[4 * K4 as usize + 512 + 8..4 * K4 as usize + 512 + 16].try_into().unwrap());
        assert_eq!(pde0 & 3, 2);
        assert_eq!((pde0 >> 8) << 12, layout.pmu_page(5));
        let pte0 = u64::from_le_bytes(slice[5 * K4 as usize..5 * K4 as usize + 8].try_into().unwrap());
        assert_eq!(pte0 & 1, 1);
        assert_eq!((pte0 >> 8) << 12, layout.pmu_surface());
    }

    #[test]
    fn wpr_unlocked_predicate_accepts_zero_raw_fields_and_rejects_live_region() {
        assert!(is_wpr_unlocked(acr_wpr_region::Region {
            start: 0,
            end: 0,
            third: 0,
            fourth: 0,
        }));
        assert!(is_wpr_unlocked(acr_wpr_region::Region {
            start: 0,
            end: 0x1_ffff,
            third: 0,
            fourth: 0,
        }));
        assert!(!is_wpr_unlocked(acr_wpr_region::Region {
            start: 0x1_ffd0_0000,
            end: 0x1_ffd9_ffff,
            third: 0,
            fourth: 0x5,
        }));
    }

    #[test]
    fn wpr_classification_distinguishes_owned_from_foreign_and_unlocked() {
        let locked = acr_wpr_region::Region {
            start: 0x1000_0000,
            end: 0x1001_ffff,
            third: 0,
            fourth: 0x5,
        };
        let unlocked = acr_wpr_region::Region {
            start: 0,
            end: 0x1_ffff,
            third: 0,
            fourth: 0,
        };
        let mut rec = crate::gpu::Gp104PmuI2cRecovery::default();
        assert_eq!(
            classify_existing_wpr(locked, rec),
            ExistingWpr::ForeignLocked
        );
        assert_eq!(
            classify_existing_wpr(unlocked, rec),
            ExistingWpr::Unlocked
        );

        // An owned, unresolved WPR1 obligation may be torn down by this driver.
        rec.set_wpr_obligation(true);
        assert!(rec.wpr_owned() && rec.wpr_unresolved());
        assert_eq!(
            classify_existing_wpr(locked, rec),
            ExistingWpr::OwnedLocked
        );
        // Once the region is observed unlocked, ownership is irrelevant.
        assert_eq!(
            classify_existing_wpr(unlocked, rec),
            ExistingWpr::Unlocked
        );

        // A legacy/foreign unresolved flag without ownership is never owned.
        let mut unowned = crate::gpu::Gp104PmuI2cRecovery::default();
        unowned.set_wpr_unresolved(true);
        assert!(!unowned.wpr_owned());
        assert_eq!(
            classify_existing_wpr(locked, unowned),
            ExistingWpr::ForeignLocked
        );

        // Clearing the obligation clears both flags.
        rec.set_wpr_obligation(false);
        assert!(!rec.wpr_owned() && !rec.wpr_unresolved());
        assert!(rec.is_clean());
    }

    #[test]
    fn sec2_recovery_pending_tracks_unrestored_irq_and_pre_launch_resources() {
        let mut st = gp106_sec2_run::State::new();
        assert!(!sec2_recovery_pending(&st));

        // All resources retired, but saved IRQ mask still needs restore.
        st.saved_irq = Some(0x200);
        st.irq_restored = false;
        st.completion = Some(NvStatus::OK);
        assert!(sec2_recovery_pending(&st));

        st.irq_restored = true;
        assert!(!sec2_recovery_pending(&st));

        // Pre-launch failure after create_space leaves pinned/space/instance without running.
        st.resources.instance = true;
        st.resources.space = true;
        st.resources.pinned = true;
        assert!(sec2_recovery_pending(&st));
    }

    #[test]
    fn clock_frequency_preserves_invalid_pll_and_falls_back_only_when_unconfigured() {
        use pmu_level::ClockDomain13;
        assert_eq!(
            clock_frequency_from_domain(ClockDomain13::Khz(540_000)),
            Ok(540_000)
        );
        // Zero from an unmatched mux word or a disabled PLL is refused, not
        // substituted with the fixed 27 MHz source.
        assert_eq!(
            clock_frequency_from_domain(ClockDomain13::Khz(0)),
            Err(pmu_level::INVALID_STATE)
        );
        assert_eq!(
            clock_frequency_from_domain(ClockDomain13::AlternateMux),
            Ok(pmu_level::CLOCK_SOURCE_KHZ)
        );
        // An invalid PLL (m == 0, n == 0, or refused config) must reach PMU
        // boot as a failure instead of a fabricated 27 MHz clock.
        assert_eq!(
            clock_frequency_from_domain(ClockDomain13::InvalidPll),
            Err(pmu_level::INVALID_STATE)
        );
    }

    #[cfg(all(not(nv_rs_edu_guest), feature = "host"))]
    mod host_fault_tests {
        use super::*;
        use crate::gpu::{
            ProbeInfo, nv_rs_gpu_prepare_owned, nv_rs_gpu_release_driver,
            nv_rs_gpu_set_probe_identity,
        };
        use core::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        extern crate std;
        use std::vec::Vec;

        unsafe extern "C" {
            fn fixture_pci_create() -> *mut c_void;
            fn fixture_pci_remove(pci: *mut c_void);
            fn fixture_pci_close(pci: *mut c_void) -> i32;
            fn fixture_module_pins() -> u32;
            fn fixture_gp104_enable(boot0: u32, devinit_word: u32, fuse_seed: u32, sec2_halted: bool);
            fn fixture_gp104_disable();
            fn fixture_gp104_set_fail_uuid(fail: bool);
            fn fixture_gp104_set_fail_devinit(fail: bool);
            fn fixture_gp104_set_devinit(word: u32);
            fn fixture_gp104_set_sec2_halted(halted: bool);
            fn fixture_gp104_set_pramin_window(win: u32, fail_write: bool, fail_at: u32);
            fn fixture_gp104_pramin_window() -> u32;
            fn fixture_gp104_set_wpr_words(i0: u32, i1: u32, i2: u32, i3: u32);
            fn fixture_gp104_reset_counters();
            fn fixture_gp104_carve_writes_count() -> u32;
            fn fixture_gp104_pramin_writes_count() -> u32;
            fn fixture_gp104_unmaps_count() -> u32;
            fn fixture_gp104_mmu_pdb_lo_value() -> u32;
            fn fixture_gp104_mmu_pdb_hi_value() -> u32;
            fn fixture_gp104_sec2_irq_value() -> u32;
            fn fixture_gp104_set_display_fuse(word: u32);
            fn fixture_gp104_set_pmc_enable(word: u32);
            fn fixture_gp104_pmc_enable_value() -> u32;
            fn fixture_gp104_set_gr_dmactl(fecs: u32, gpccs: u32);
            fn fixture_gp104_set_pmu_halted(halted: bool);
        }

        static LOCK_HELD: AtomicBool = AtomicBool::new(false);
        static FAIL_NEXT_LOCK: AtomicBool = AtomicBool::new(false);
        static FAIL_SECOND_LOCK: AtomicBool = AtomicBool::new(false);
        static LOCK_CALLS: core::sync::atomic::AtomicU32 =
            core::sync::atomic::AtomicU32::new(0);

        unsafe extern "C" fn test_lock(_: *mut c_void) -> i32 {
            let call = LOCK_CALLS.fetch_add(1, AtomicOrdering::AcqRel) + 1;
            if FAIL_NEXT_LOCK.load(AtomicOrdering::Acquire) {
                return -16;
            }
            if FAIL_SECOND_LOCK.load(AtomicOrdering::Acquire) && call >= 2 {
                return -16;
            }
            if LOCK_HELD.swap(true, AtomicOrdering::AcqRel) {
                -16
            } else {
                0
            }
        }

        unsafe extern "C" fn test_unlock(_: *mut c_void) {
            LOCK_HELD.store(false, AtomicOrdering::Release);
        }

        unsafe extern "C" fn test_destroy(_: *mut c_void) {}
        unsafe extern "C" fn test_retry(_: *mut c_void) {
            std::process::abort();
        }

        fn make_test_gp104_pack_with_sig(
            loader_transfer_bytes: u32,
            patch_loc: Option<&[u8]>,
            prod_sig: Option<&[u8]>,
            dbg_sig: Option<&[u8]>,
        ) -> Vec<u8> {
            let mut rows: Vec<(u32, u32, u32, Vec<u8>)> = Vec::new();
            let mut desc = 0x9000_0000u32;
            for tag in [0x23u32, 0x18, 0x3d, 0x39, 0x3b, 0x3a] {
                rows.push((desc, gp106_acr::BUNDLE, tag, std::vec![0u8; 32]));
                desc += 1;
            }
            rows.push((desc, ACR_UNLOAD_BUNDLE, 0x23, std::vec![0u8; 256]));
            desc += 1;
            rows.push((desc, ACR_UNLOAD_BUNDLE, 0x18, std::vec![0u8; 28]));
            desc += 1;
            if let Some(bytes) = patch_loc {
                rows.push((desc, ACR_UNLOAD_SIG_BUNDLE, 0x3b, bytes.to_vec()));
                desc += 1;
            }
            if let Some(bytes) = prod_sig {
                rows.push((desc, ACR_UNLOAD_SIG_BUNDLE, 0x3d, bytes.to_vec()));
                desc += 1;
            }
            if let Some(bytes) = dbg_sig {
                rows.push((desc, ACR_UNLOAD_SIG_BUNDLE, 0x39, bytes.to_vec()));
            }
            let mut hdr = std::vec![0u8; 16];
            hdr[12..16].copy_from_slice(&loader_transfer_bytes.to_le_bytes());
            rows.push((acr_unload::LOADER_HEADER, 0, 0, hdr));
            rows.push((acr_unload::LOADER_CODE, 0, 0, std::vec![0u8; 256]));

            let table_end = 48 + 64 * rows.len();
            let mut out = b"NVRSFW01".to_vec();
            out.extend_from_slice(&1u32.to_le_bytes());
            out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
            out.extend_from_slice(&[0u8; 32]);
            let mut payload = Vec::new();
            for (d, b, t, data) in &rows {
                let off = (table_end + payload.len()) as u32;
                for w in [*d, *b, *t, data.len() as u32, data.len() as u32, 0u32, off, 0u32] {
                    out.extend_from_slice(&w.to_le_bytes());
                }
                out.extend_from_slice(&[0u8; 32]);
                payload.extend_from_slice(data);
            }
            out.extend_from_slice(&payload);
            out
        }

        fn make_test_gp104_pack(loader_transfer_bytes: u32) -> Vec<u8> {
            make_test_gp104_pack_with_sig(
                loader_transfer_bytes,
                Some(&0u32.to_le_bytes()),
                Some(&[0xaa; 16]),
                Some(&[0x55; 16]),
            )
        }

        fn gp104_probe_info() -> ProbeInfo {
            ProbeInfo {
                vendor: 0x10de,
                device: 0x1bb3,
                subvendor: 0x10de,
                subdevice: 0x11d8,
                boot0: 0x1340_00a1,
                boot1: 0,
                boot42: 0x1340_0000,
            }
        }

        /// P106-090 (GP106, `10de:1c09`): chip HAL 0x20, PMC_BOOT_0 `0x1360_00a1`.
        fn gp106_probe_info() -> ProbeInfo {
            ProbeInfo {
                vendor: 0x10de,
                device: 0x1c09,
                subvendor: 0x0000,
                subdevice: 0x0000,
                boot0: 0x1360_00a1,
                boot1: 0,
                boot42: 0x1360_0000,
            }
        }

        fn make_session_for_test(
            layout: CarveLayout,
            sec2_state: Option<gp106_sec2_run::State>,
            wpr_loaded: bool,
            pramin_pending: Option<u64>,
        ) -> Session {
            let mut storage = HeapBuf::alloc(mem::size_of::<SessionInner>()).unwrap();
            let cmd_buf = HeapBuf::alloc(pmu_fbq::COMMAND_ELEMENT as usize).unwrap();
            let mut pramin = pramin::Window::new();
            pramin.set_pending_restore(pramin_pending);
            let inner_ptr = NonNull::new(storage.as_mut_slice().as_mut_ptr()).unwrap();
            // SAFETY: `storage` is an exclusively owned `HeapBuf` of `size_of::<SessionInner>()` bytes; writing `SessionInner` initializes it in place.
            unsafe {
                inner_ptr.cast::<SessionInner>().write(SessionInner {
                    layout,
                    transport: pmu_fbq::Transport::for_pascal(),
                    pramin,
                    cmd_buf,
                    sec2_state,
                    pmu_started: false,
                    wpr_loaded,
                    gr_clients_staged: false,
                });
            }
            Session { storage }
        }

        #[test]
        fn preflight_rejects_zero_byte_unload_loader() {
            let zero_bytes = make_test_gp104_pack(0);
            let zero_pack = Pack::parse(&zero_bytes).unwrap();
            assert_eq!(preflight_acr_unload(&zero_pack), Err(-22));

            let nonzero_bytes = make_test_gp104_pack(0x100);
            let nonzero_pack = Pack::parse(&nonzero_bytes).unwrap();
            assert_eq!(preflight_acr_unload(&nonzero_pack), Ok(()));

            for bad in [
                make_test_gp104_pack_with_sig(0x100, None, Some(&[0xaa; 16]), Some(&[0x55; 16])),
                make_test_gp104_pack_with_sig(0x100, Some(&[0, 1]), Some(&[0xaa; 16]), None),
                make_test_gp104_pack_with_sig(
                    0x100,
                    Some(&241u32.to_le_bytes()),
                    Some(&[0xaa; 16]),
                    None,
                ),
                make_test_gp104_pack_with_sig(0x100, Some(&0u32.to_le_bytes()), None, None),
                make_test_gp104_pack_with_sig(
                    0x100,
                    Some(&0u32.to_le_bytes()),
                    Some(&[0xaa; 15]),
                    Some(&[0x55; 16]),
                ),
            ] {
                let p = Pack::parse(&bad).unwrap();
                assert_eq!(preflight_acr_unload(&p), Err(-22));
                assert_eq!(acr_unload_sig_patch(&p, 256, Some(false)), Err(-22));
            }
        }

        #[test]
        fn wpr1_indexed_register_rejects_all_ones_fault_word() {
            let pack_bytes = make_test_gp104_pack(0x100);
            let pack = Pack::parse(&pack_bytes).unwrap();
            let mut storage = core::mem::MaybeUninit::uninit();
            let info = gp104_probe_info();
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x2, 0x100, true);
                fixture_gp104_set_wpr_words(u32::MAX, u32::MAX, u32::MAX, u32::MAX);
                let pci = fixture_pci_create();
                let gpu = storage.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        gpu,
                        pci,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(
                    nv_rs_gpu_set_probe_identity(gpu, 0, 1, 0, 0, 0),
                    0
                );
                let lease = GpuLease::acquire_pinned(gpu).unwrap();
                let mut guard = lease.lock_register_io().unwrap();
                let mut acr_io = AcrIo {
                    guard: &mut guard,
                    sec2_root: 0x1_ffe0_0000,
                };
                assert!(acr_wpr_region::read_region(&mut acr_io, 1).is_err());
                fixture_gp104_set_wpr_words(0xbadf_5040, 0xbadf_5040, 0xbadf_5040, 0xbadf_5040);
                assert!(acr_wpr_region::read_region(&mut acr_io, 1).is_err());
                drop(acr_io);
                drop(guard);
                assert!(matches!(
                    Session::start_with_pack(&lease, &pack, Some(8u64 << 30), 8u64 << 30, Some(&[]), &[]),
                    Err(StartError::Clean(-5))
                ));
                // Startup-level carve constraint checks: reject a retired page inside the carve
                // (0x1_ffc0_0000), a reserved range overlapping the carve, or unknown (`None`)
                // retired-page availability with `-ENOSPC` (`-28`) before touching VRAM or WPR.
                fixture_gp104_reset_counters();
                assert!(matches!(
                    Session::start_with_pack(
                        &lease,
                        &pack,
                        Some(8u64 << 30),
                        8u64 << 30,
                        Some(&[0x1_ffc0_0000]),
                        &[],
                    ),
                    Err(StartError::Clean(-28))
                ));
                assert!(matches!(
                    Session::start_with_pack(
                        &lease,
                        &pack,
                        Some(8u64 << 30),
                        8u64 << 30,
                        Some(&[]),
                        &[pmu_i2c::ReservedRange {
                            base: 0x1_ffc0_0000,
                            bytes: 0x1000,
                        }],
                    ),
                    Err(StartError::Clean(-28))
                ));
                assert!(matches!(
                    Session::start_with_pack(&lease, &pack, Some(8u64 << 30), 8u64 << 30, None, &[]),
                    Err(StartError::Clean(-28))
                ));
                assert_eq!(fixture_gp104_carve_writes_count(), 0);
                assert_eq!(fixture_gp104_unmaps_count(), 0);
                drop(lease);
                nv_rs_gpu_release_driver(gpu);
                fixture_pci_remove(pci);
                assert_eq!(fixture_pci_close(pci), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn gp106_start_rejects_unreadable_wpr_the_same_way_as_gp104() {
            let pack_bytes = make_test_gp104_pack(0x100);
            let pack = Pack::parse(&pack_bytes).unwrap();
            let mut storage = core::mem::MaybeUninit::uninit();
            let info = gp106_probe_info();
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x2, 0x100, true);
                fixture_gp104_set_wpr_words(u32::MAX, u32::MAX, u32::MAX, u32::MAX);
                let pci = fixture_pci_create();
                let gpu = storage.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        gpu,
                        pci,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu, 0, 1, 0, 0, 0), 0);
                let lease = GpuLease::acquire_pinned(gpu).unwrap();
                {
                    let mut guard = lease.lock_register_io().unwrap();
                    let mut acr_io = AcrIo {
                        guard: &mut guard,
                        sec2_root: 0x1_ffe0_0000,
                    };
                    assert!(acr_wpr_region::read_region(&mut acr_io, 1).is_err());
                }
                assert_eq!(
                    Session::start_with_pack(&lease, &pack, Some(6u64 << 30), 6u64 << 30, Some(&[]), &[]).err(),
                    Some(StartError::Clean(-5))
                );
                drop(lease);
                nv_rs_gpu_release_driver(gpu);
                fixture_pci_remove(pci);
                assert_eq!(fixture_pci_close(pci), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn foreign_locked_wpr1_is_never_torn_down() {
            let pack_bytes = make_test_gp104_pack(0x100);
            let pack = Pack::parse(&pack_bytes).unwrap();
            for info in [gp104_probe_info(), gp106_probe_info()] {
                let vram = if info.device == 0x1c09 {
                    6u64 << 30
                } else {
                    8u64 << 30
                };
                // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
                unsafe {
                    LOCK_HELD.store(false, AtomicOrdering::Release);
                    FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                    FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                    fixture_gp104_enable(info.boot0, 0x2, 0x201, true);
                    // Region 1: index 2 = 0x100000 -> start 0x1000_0000,
                    // index 3 = 0x100100 -> end 0x1001_ffff (locked).
                    fixture_gp104_set_wpr_words(0, 0, 0x10_0000, 0x10_0100);
                    let pci = fixture_pci_create();
                    let mut storage = core::mem::MaybeUninit::uninit();
                    let gpu = storage.as_mut_ptr();
                    assert_eq!(
                        nv_rs_gpu_prepare_owned(
                            pci,
                            &info,
                            gpu,
                            pci,
                            Some(test_destroy),
                            Some(test_retry),
                            Some(test_lock),
                            Some(test_unlock),
                        ),
                        0
                    );
                    assert_eq!(nv_rs_gpu_set_probe_identity(gpu, 0, 1, 0, 0, 0), 0);
                    let lease = GpuLease::acquire_pinned(gpu).unwrap();
                    // A clean record and a locked, readable WPR1 mean the region
                    // is pre-existing/foreign: refuse cleanly without unload.
                    assert_eq!(
                        Session::start_with_pack(&lease, &pack, Some(vram), vram, Some(&[]), &[]).err(),
                        Some(StartError::Clean(-16))
                    );
                    {
                        let mut guard = lease.lock_register_io().unwrap();
                        let mut acr_io = AcrIo {
                            guard: &mut guard,
                            sec2_root: 0x1_ffe0_0000,
                        };
                        let r1 = acr_wpr_region::read_region(&mut acr_io, 1)
                            .unwrap()
                            .unwrap();
                        assert_eq!(r1.start, 0x1000_0000);
                        assert!(!is_wpr_unlocked(r1));
                    }
                    // No unload writes reached the card and no obligation was left.
                    assert_eq!(fixture_gp104_carve_writes_count(), 0);
                    let rec = lease.gp104_pmu_i2c_recovery();
                    assert!(rec.is_clean());
                    assert!(!rec.wpr_owned());
                    assert!(!rec.wpr_unresolved());
                    drop(lease);
                    assert_eq!(fixture_module_pins(), 0);
                    nv_rs_gpu_release_driver(gpu);
                    fixture_pci_remove(pci);
                    assert_eq!(fixture_pci_close(pci), 0);
                    fixture_gp104_disable();
                }
            }
        }

        #[test]
        fn owned_locked_wpr1_runs_unload_and_retains_obligation_on_failure() {
            let pack_bytes = make_test_gp104_pack(0x100);
            let pack = Pack::parse(&pack_bytes).unwrap();
            let info = gp104_probe_info();
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x2, 0x202, true);
                fixture_gp104_set_wpr_words(0, 0, 0x10_0000, 0x10_0100);
                let pci = fixture_pci_create();
                let mut storage = core::mem::MaybeUninit::uninit();
                let gpu = storage.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        gpu,
                        pci,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu, 0, 1, 0, 0, 0), 0);
                let lease = GpuLease::acquire_pinned(gpu).unwrap();
                {
                    let mut guard = lease.lock_register_io().unwrap();
                    assert!(!guard.reserve_gp104_recovery_slot().unwrap());
                    let mut rec = guard.gp104_pmu_i2c_recovery();
                    rec.set_wpr_obligation(true);
                    guard.set_gp104_pmu_i2c_recovery(rec);
                }
                // This driver owns the locked WPR1: startup must attempt ACR
                // unload. The mock unload launch fails, so the obligation must
                // stay retained as Unresolved instead of being dropped.
                assert_eq!(
                    Session::start_with_pack(&lease, &pack, Some(8u64 << 30), 8u64 << 30, Some(&[]), &[]).err(),
                    Some(StartError::Unresolved(-5))
                );
                let rec = lease.gp104_pmu_i2c_recovery();
                assert!(rec.wpr_owned());
                assert!(rec.wpr_unresolved());
                {
                    let guard = lease.lock_register_io().unwrap();
                    guard.set_gp104_pmu_i2c_recovery(crate::gpu::Gp104PmuI2cRecovery::default());
                }
                lease.release_gp104_recovery_if_clean();
                drop(lease);
                assert_eq!(fixture_module_pins(), 0);
                nv_rs_gpu_release_driver(gpu);
                fixture_pci_remove(pci);
                assert_eq!(fixture_pci_close(pci), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn reconcile_never_unloads_a_foreign_locked_wpr1() {
            let info = gp104_probe_info();
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x2, 0x203, true);
                fixture_gp104_set_wpr_words(0, 0, 0x10_0000, 0x10_0100);
                let pci = fixture_pci_create();
                let mut storage = core::mem::MaybeUninit::uninit();
                let gpu = storage.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        gpu,
                        pci,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu, 0, 1, 0, 0, 0), 0);
                let lease = GpuLease::acquire_pinned(gpu).unwrap();
                {
                    let mut guard = lease.lock_register_io().unwrap();
                    assert!(!guard.reserve_gp104_recovery_slot().unwrap());
                    // Unowned legacy unresolved flag on a foreign locked WPR1.
                    let mut rec = guard.gp104_pmu_i2c_recovery();
                    rec.set_wpr_unresolved(true);
                    guard.set_gp104_pmu_i2c_recovery(rec);
                }
                assert_eq!(reconcile_recovery(&lease, None), Ok(()));
                {
                    let mut guard = lease.lock_register_io().unwrap();
                    let mut acr_io = AcrIo {
                        guard: &mut guard,
                        sec2_root: 0x1_ffe0_0000,
                    };
                    let r1 = acr_wpr_region::read_region(&mut acr_io, 1)
                        .unwrap()
                        .unwrap();
                    assert_eq!(r1.start, 0x1000_0000);
                    assert!(!is_wpr_unlocked(r1));
                }
                assert_eq!(fixture_gp104_carve_writes_count(), 0);
                let rec = lease.gp104_pmu_i2c_recovery();
                assert!(rec.is_clean());
                assert!(!rec.wpr_owned());
                drop(lease);
                assert_eq!(fixture_module_pins(), 0);
                nv_rs_gpu_release_driver(gpu);
                fixture_pci_remove(pci);
                assert_eq!(fixture_pci_close(pci), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn start_returns_unresolved_on_lock_failure_when_recovery_pending() {
            let pack_bytes = make_test_gp104_pack(0x100);
            let pack = Pack::parse(&pack_bytes).unwrap();
            let mut storage = core::mem::MaybeUninit::uninit();
            let info = gp104_probe_info();
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x2, 0x200, true);
                let pci = fixture_pci_create();
                let gpu = storage.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        gpu,
                        pci,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                let lease = GpuLease::acquire_pinned(gpu).unwrap();

                let mut rec = crate::gpu::Gp104PmuI2cRecovery::default();
                rec.set_pramin_restore(Some(0x0010_0000));
                lease.retain_gp104_pmu_i2c_recovery(rec);

                LOCK_CALLS.store(0, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(true, AtomicOrdering::Release);
                assert_eq!(
                    Session::start_with_pack(&lease, &pack, Some(8u64 << 30), 8u64 << 30, Some(&[]), &[]).err(),
                    Some(StartError::Unresolved(-16))
                );
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);

                // Clean up retained PRAMIN target before release.
                {
                    let guard = lease.lock_register_io().unwrap();
                    guard.set_gp104_pmu_i2c_recovery(crate::gpu::Gp104PmuI2cRecovery::default());
                }
                lease.release_gp104_recovery_if_clean();
                drop(lease);
                assert_eq!(fixture_module_pins(), 0);
                nv_rs_gpu_release_driver(gpu);
                fixture_pci_remove(pci);
                assert_eq!(fixture_pci_close(pci), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn stop_final_pramin_retry_clears_retained_pramin_target_only() {
            let mut storage = core::mem::MaybeUninit::uninit();
            let info = gp104_probe_info();
            let layout = CarveLayout::from_vram(Some(8u64 << 30), 8u64 << 30, &[], &[]).unwrap();
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x2, 0x300, true);
                // First PRAMIN restore write in stop fails; second (final retry) succeeds.
                fixture_gp104_set_pramin_window(0x0000_0070, true, 1);
                let pci = fixture_pci_create();
                let gpu = storage.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        gpu,
                        pci,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                let lease = GpuLease::acquire_pinned(gpu).unwrap();
                {
                    let mut guard = lease.lock_register_io().unwrap();
                    let _ = guard.reserve_gp104_recovery_slot().unwrap();
                    let mut rec = guard.gp104_pmu_i2c_recovery();
                    rec.set_wpr_obligation(true);
                    guard.set_gp104_pmu_i2c_recovery(rec);
                }

                let session = make_session_for_test(layout, None, false, Some(0x0010_0000));
                // First write fails (-5), then final retry recovers PRAMIN and clears pramin_restore
                // while preserving unrelated wpr_unresolved and returning Err(-5).
                assert_eq!(session.stop(&lease, None), Err(-5));
                assert_eq!(fixture_gp104_pramin_window(), 0x10);
                let rec = lease.gp104_pmu_i2c_recovery();
                assert_eq!(rec.pramin_restore(), None);
                assert!(rec.wpr_unresolved());

                {
                    let guard = lease.lock_register_io().unwrap();
                    guard.set_gp104_pmu_i2c_recovery(crate::gpu::Gp104PmuI2cRecovery::default());
                }
                lease.release_gp104_recovery_if_clean();
                drop(lease);
                assert_eq!(fixture_module_pins(), 0);
                nv_rs_gpu_release_driver(gpu);
                fixture_pci_remove(pci);
                assert_eq!(fixture_pci_close(pci), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn stop_final_pramin_retry_releases_clean_slot_and_reports_success() {
            let mut storage = core::mem::MaybeUninit::uninit();
            let info = gp104_probe_info();
            let layout = CarveLayout::from_vram(Some(8u64 << 30), 8u64 << 30, &[], &[]).unwrap();
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x2, 0x350, true);
                fixture_gp104_set_pramin_window(0x0000_0070, true, 1);
                let pci = fixture_pci_create();
                let gpu = storage.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        gpu,
                        pci,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                let lease = GpuLease::acquire_pinned(gpu).unwrap();
                assert_eq!(fixture_module_pins(), 1);
                {
                    let mut guard = lease.lock_register_io().unwrap();
                    let _ = guard.reserve_gp104_recovery_slot().unwrap();
                }
                assert_eq!(fixture_module_pins(), 2);

                let session = make_session_for_test(layout, None, false, Some(0x0010_0000));
                assert_eq!(session.stop(&lease, None), Ok(()));
                assert_eq!(fixture_gp104_pramin_window(), 0x10);
                assert!(lease.gp104_pmu_i2c_recovery().is_clean());
                assert_eq!(fixture_module_pins(), 1);
                drop(lease);
                assert_eq!(fixture_module_pins(), 0);

                nv_rs_gpu_release_driver(gpu);
                fixture_pci_remove(pci);
                assert_eq!(fixture_pci_close(pci), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn stop_submitted_sec2_finish_retains_wpr_cleanup_obligation() {
            let mut storage = core::mem::MaybeUninit::uninit();
            let info = gp104_probe_info();
            let layout = CarveLayout::from_vram(Some(8u64 << 30), 8u64 << 30, &[], &[]).unwrap();
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x2, 0x350, true);
                let pci = fixture_pci_create();
                let gpu = storage.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        gpu,
                        pci,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                let lease = GpuLease::acquire_pinned(gpu).unwrap();
                {
                    let mut guard = lease.lock_register_io().unwrap();
                    let _ = guard.reserve_gp104_recovery_slot().unwrap();
                }
                assert_eq!(fixture_module_pins(), 2);

                let mut sec2_state = gp106_sec2_run::State::new();
                sec2_state.submitted = true;
                sec2_state.resources.running = true;
                let session = make_session_for_test(layout, Some(sec2_state), false, None);
                assert_eq!(session.stop(&lease, None), Err(-5));
                assert!(lease.gp104_pmu_i2c_recovery().wpr_unresolved());
                assert!(!lease.gp104_pmu_i2c_recovery().has_sec2_state());
                assert_eq!(fixture_module_pins(), 2);

                let guard = lease.lock_register_io().unwrap();
                let mut clean = guard.gp104_pmu_i2c_recovery();
                clean.set_wpr_obligation(false);
                guard.set_gp104_pmu_i2c_recovery(clean);
                drop(guard);
                lease.release_gp104_recovery_if_clean();
                drop(lease);

                nv_rs_gpu_release_driver(gpu);
                assert_eq!(fixture_module_pins(), 0);
                fixture_pci_remove(pci);
                assert_eq!(fixture_pci_close(pci), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn gp104_halt_timeout_stop_close_rebind_blocks_carve_reuse() {
            let pack_bytes = make_test_gp104_pack(0x100);
            let pack = Pack::parse(&pack_bytes).unwrap();
            let info = gp104_probe_info();
            let layout = CarveLayout::from_vram(Some(8u64 << 30), 8u64 << 30, &[], &[]).unwrap();

            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x2, 0x400, false);

                // 1) Active session hits SEC2 halt timeout in Session::stop, then GPU is removed
                //    (close_resources hands off unresolved SEC2 + WPR state, keeping module pinned).
                let mut storage_a = core::mem::MaybeUninit::uninit();
                let pci_a = fixture_pci_create();
                let gpu_a = storage_a.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci_a,
                        &info,
                        gpu_a,
                        pci_a,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu_a, 0, 1, 0, 0, 0), 0);
                let lease_a = GpuLease::acquire_pinned(gpu_a).unwrap();
                {
                    let mut guard = lease_a.lock_register_io().unwrap();
                    assert!(!guard.reserve_gp104_recovery_slot().unwrap());
                }
                assert_eq!(fixture_module_pins(), 2);

                let mut timed_out_sec2 = gp106_sec2_run::State::new();
                timed_out_sec2.submitted = true;
                timed_out_sec2.resources.running = true;
                timed_out_sec2.resources.mapped = true;
                timed_out_sec2.resources.pinned = true;
                timed_out_sec2.resources.space = true;
                timed_out_sec2.resources.instance = true;
                timed_out_sec2.saved_irq = Some(0x200);

                let session = make_session_for_test(layout, Some(timed_out_sec2), true, None);
                assert_eq!(session.stop(&lease_a, Some(&pack)), Err(-5));
                assert!(lease_a.gp104_pmu_i2c_recovery().has_sec2_state());
                drop(lease_a);
                nv_rs_gpu_release_driver(gpu_a);
                fixture_pci_remove(pci_a);
                assert_eq!(fixture_pci_close(pci_a), 0);
                assert_eq!(fixture_module_pins(), 1);

                // 2) An unrelated GP104 die (different fuse seed) with an unreadable UUID fails
                //    closed before legacy setup instead of falsely matching non-match.
                fixture_gp104_enable(info.boot0, 0x2, 0x999, false);
                fixture_gp104_set_fail_uuid(true);
                let mut storage_other = core::mem::MaybeUninit::uninit();
                let pci_other = fixture_pci_create();
                let gpu_other = storage_other.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci_other,
                        &info,
                        gpu_other,
                        pci_other,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu_other, 0, 2, 0, 0, 0), 0);
                let lease_other = GpuLease::acquire_pinned(gpu_other).unwrap();
                assert_eq!(reconcile_recovery(&lease_other, None), Err(-5));
                // Once UUID is readable, the different die is a confirmed non-match and proceeds.
                fixture_gp104_set_fail_uuid(false);
                assert_eq!(reconcile_recovery(&lease_other, None), Ok(()));
                drop(lease_other);
                nv_rs_gpu_release_driver(gpu_other);
                fixture_pci_remove(pci_other);
                assert_eq!(fixture_pci_close(pci_other), 0);
                assert_eq!(fixture_module_pins(), 1);

                // 3) Warm rebind of the original die claims retained recovery, blocks carve reuse
                //    while SEC2 remains unhalted, and retires cleanly once SEC2 halts.
                fixture_gp104_enable(info.boot0, 0x2, 0x400, false);
                let mut storage_b = core::mem::MaybeUninit::uninit();
                let pci_b = fixture_pci_create();
                let gpu_b = storage_b.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci_b,
                        &info,
                        gpu_b,
                        pci_b,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu_b, 0, 1, 0, 0, 0), 0);
                let lease_b = GpuLease::acquire_pinned(gpu_b).unwrap();
                assert!(lease_b.gp104_pmu_i2c_recovery().has_sec2_state());

                fixture_gp104_reset_counters();
                assert_eq!(reconcile_recovery(&lease_b, None), Err(-16));
                assert_eq!(
                    Session::start_with_pack(&lease_b, &pack, Some(8u64 << 30), 8u64 << 30, Some(&[]), &[]).err(),
                    Some(StartError::Unresolved(-16))
                );
                assert_eq!(fixture_gp104_carve_writes_count(), 0);

                // Once SEC2 halts and WPR1 reads unlocked, reconciliation retires SEC2, restores
                // the saved IRQ mask, unmaps the SEC2 image, and clears the module pin.
                fixture_gp104_set_sec2_halted(true);
                assert_eq!(reconcile_recovery(&lease_b, None), Ok(()));
                assert_eq!(fixture_gp104_unmaps_count(), 1);
                assert_eq!(
                    fixture_gp104_mmu_pdb_lo_value(),
                    ((layout.sec2_page(1) >> 12) as u32) | 0x4
                );
                assert_eq!(
                    fixture_gp104_mmu_pdb_hi_value(),
                    (layout.sec2_page(1) >> 44) as u32
                );
                assert_eq!(fixture_gp104_sec2_irq_value(), 0x200);
                assert!(lease_b.gp104_pmu_i2c_recovery().is_clean());

                // 4) Second halt timeout + removal where probe Devinit read fails, followed by a
                //    verified cold reset (0x2240c == 0) observed at first open: retires waiting
                //    recovery without replaying stale state and releases the module pin.
                let mut guard_b = lease_b.lock_register_io().unwrap();
                assert!(!guard_b.reserve_gp104_recovery_slot().unwrap());
                drop(guard_b);
                fixture_gp104_set_sec2_halted(false);
                let session2 = make_session_for_test(layout, Some(timed_out_sec2), true, Some(0x10_0000));
                assert_eq!(session2.stop(&lease_b, Some(&pack)), Err(-5));
                drop(lease_b);
                nv_rs_gpu_release_driver(gpu_b);
                fixture_pci_remove(pci_b);
                assert_eq!(fixture_pci_close(pci_b), 0);
                assert_eq!(fixture_module_pins(), 1);

                fixture_gp104_enable(info.boot0, 0x0, 0x400, false);
                fixture_gp104_set_fail_devinit(true);
                let mut storage_c = core::mem::MaybeUninit::uninit();
                let pci_c = fixture_pci_create();
                let gpu_c = storage_c.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci_c,
                        &info,
                        gpu_c,
                        pci_c,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu_c, 0, 1, 0, 0, 0), 0);
                let lease_c = GpuLease::acquire_pinned(gpu_c).unwrap();
                // Unreadable Devinit fails closed instead of replaying or assuming reset.
                assert_eq!(reconcile_recovery(&lease_c, None), Err(-5));
                // Once Devinit reads 0 (cold reset), waiting recovery is retired cleanly.
                fixture_gp104_set_fail_devinit(false);
                fixture_gp104_set_devinit(0x0);
                assert_eq!(reconcile_recovery(&lease_c, None), Ok(()));
                assert_eq!(fixture_gp104_pramin_window(), 0);

                drop(lease_c);
                assert_eq!(fixture_module_pins(), 0);
                nv_rs_gpu_release_driver(gpu_c);
                fixture_pci_remove(pci_c);
                assert_eq!(fixture_pci_close(pci_c), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn gp104_cold_reset_retires_after_probe_and_open_uuid_read_failures() {
            let info = gp104_probe_info();

            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);

                for (seed, fail_open_once) in [(0x450u32, false), (0x460u32, true)] {
                    fixture_gp104_enable(info.boot0, 0x2, seed, true);
                    let mut storage_a = core::mem::MaybeUninit::uninit();
                    let pci_a = fixture_pci_create();
                    let gpu_a = storage_a.as_mut_ptr();
                    assert_eq!(
                        nv_rs_gpu_prepare_owned(
                            pci_a,
                            &info,
                            gpu_a,
                            pci_a,
                            Some(test_destroy),
                            Some(test_retry),
                            Some(test_lock),
                            Some(test_unlock),
                        ),
                        0
                    );
                    assert_eq!(nv_rs_gpu_set_probe_identity(gpu_a, 0, 1, 0, 0, 0), 0);
                    let lease_a = GpuLease::acquire_pinned(gpu_a).unwrap();
                    {
                        let mut guard = lease_a.lock_register_io().unwrap();
                        assert!(!guard.reserve_gp104_recovery_slot().unwrap());
                        let mut rec = guard.gp104_pmu_i2c_recovery();
                        rec.set_pramin_restore(Some(0x0010_0000));
                        guard.set_gp104_pmu_i2c_recovery(rec);
                    }
                    drop(lease_a);
                    nv_rs_gpu_release_driver(gpu_a);
                    fixture_pci_remove(pci_a);
                    assert_eq!(fixture_pci_close(pci_a), 0);
                    assert_eq!(fixture_module_pins(), 1);

                    // Cold-reset probe with unreadable UUID must keep reset retirement retryable.
                    fixture_gp104_enable(info.boot0, 0x0, seed, true);
                    fixture_gp104_set_fail_uuid(true);
                    let mut storage_b = core::mem::MaybeUninit::uninit();
                    let pci_b = fixture_pci_create();
                    let gpu_b = storage_b.as_mut_ptr();
                    assert_eq!(
                        nv_rs_gpu_prepare_owned(
                            pci_b,
                            &info,
                            gpu_b,
                            pci_b,
                            Some(test_destroy),
                            Some(test_retry),
                            Some(test_lock),
                            Some(test_unlock),
                        ),
                        0
                    );
                    assert_eq!(nv_rs_gpu_set_probe_identity(gpu_b, 0, 1, 0, 0, 0), 0);
                    let lease_b = GpuLease::acquire_pinned(gpu_b).unwrap();
                    if fail_open_once {
                        assert_eq!(reconcile_recovery(&lease_b, None), Err(-5));
                    }
                    fixture_gp104_set_fail_uuid(false);
                    assert_eq!(reconcile_recovery(&lease_b, None), Ok(()));
                    assert_eq!(fixture_gp104_pramin_window(), 0);
                    assert!(lease_b.gp104_pmu_i2c_recovery().is_clean());

                    drop(lease_b);
                    assert_eq!(fixture_module_pins(), 0);
                    nv_rs_gpu_release_driver(gpu_b);
                    fixture_pci_remove(pci_b);
                    assert_eq!(fixture_pci_close(pci_b), 0);
                    fixture_gp104_disable();
                }
            }
        }

        #[test]
        fn gp104_successor_blocked_until_removed_owner_releases_dirty_slot() {
            let pack_bytes = make_test_gp104_pack(0x100);
            let pack = Pack::parse(&pack_bytes).unwrap();
            let info = gp104_probe_info();
            let layout = CarveLayout::from_vram(Some(8u64 << 30), 8u64 << 30, &[], &[]).unwrap();

            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x2, 0x470, false);

                // Owner A leaves dirty recovery and is PCI-removed while an open lease/fd still
                // defers `nv_rs_gpu_release_driver` (slot remains `reserved` under Owner A).
                let mut storage_a = core::mem::MaybeUninit::uninit();
                let pci_a = fixture_pci_create();
                let gpu_a = storage_a.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci_a,
                        &info,
                        gpu_a,
                        pci_a,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu_a, 0, 1, 0, 0, 0), 0);
                let lease_a = GpuLease::acquire_pinned(gpu_a).unwrap();
                {
                    let mut guard = lease_a.lock_register_io().unwrap();
                    assert!(!guard.reserve_gp104_recovery_slot().unwrap());
                }
                assert_eq!(fixture_module_pins(), 2);
                let mut timed_out_sec2 = gp106_sec2_run::State::new();
                timed_out_sec2.submitted = true;
                timed_out_sec2.resources.running = true;
                timed_out_sec2.resources.mapped = true;
                timed_out_sec2.resources.pinned = true;
                timed_out_sec2.resources.space = true;
                timed_out_sec2.resources.instance = true;
                timed_out_sec2.saved_irq = Some(0x200);
                let session = make_session_for_test(layout, Some(timed_out_sec2), true, None);
                assert_eq!(session.stop(&lease_a, Some(&pack)), Err(-5));
                drop(lease_a);
                fixture_pci_remove(pci_a);
                assert_eq!(fixture_module_pins(), 1);

                // Successor Owner B on the same die (even across a cold reset) must be gated
                // before legacy programming and never fall back cleanly while Owner A owns it.
                fixture_gp104_enable(info.boot0, 0x0, 0x470, false);
                let mut storage_b = core::mem::MaybeUninit::uninit();
                let pci_b = fixture_pci_create();
                let gpu_b = storage_b.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci_b,
                        &info,
                        gpu_b,
                        pci_b,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu_b, 0, 1, 0, 0, 0), 0);
                let lease_b = GpuLease::acquire_pinned(gpu_b).unwrap();
                assert_eq!(reconcile_recovery(&lease_b, None), Err(-16));
                assert_eq!(
                    Session::start_with_pack(&lease_b, &pack, Some(8u64 << 30), 8u64 << 30, Some(&[]), &[]).err(),
                    Some(StartError::Unresolved(-16))
                );

                // Once Owner A's final close runs and hands off the waiting slot, Owner B
                // observes the cold reset (`gp104_reset_checked` stayed false) and retires it.
                nv_rs_gpu_release_driver(gpu_a);
                assert_eq!(fixture_pci_close(pci_a), 0);
                assert_eq!(reconcile_recovery(&lease_b, None), Ok(()));
                assert!(lease_b.gp104_pmu_i2c_recovery().is_clean());

                drop(lease_b);
                assert_eq!(fixture_module_pins(), 0);
                nv_rs_gpu_release_driver(gpu_b);
                fixture_pci_remove(pci_b);
                assert_eq!(fixture_pci_close(pci_b), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn gp104_cold_reset_probe_keeps_retirement_pending_while_same_die_slot_reserved() {
            let info = gp104_probe_info();
            let boot0 = info.boot0;
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);

                // Owner A on the tested die leaves dirty recovery reserved while its
                // final close is pending.
                fixture_gp104_enable(boot0, 0x2, 0x600, true);
                let mut storage_a = core::mem::MaybeUninit::uninit();
                let pci_a = fixture_pci_create();
                let gpu_a = storage_a.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci_a,
                        &info,
                        gpu_a,
                        pci_a,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu_a, 0, 1, 0, 0, 0), 0);
                let lease_a = GpuLease::acquire_pinned(gpu_a).unwrap();
                {
                    let mut guard = lease_a.lock_register_io().unwrap();
                    assert_eq!(guard.check_or_claim_gp104_recovery(), Ok(()));
                    assert!(!guard.reserve_gp104_recovery_slot().unwrap());
                    let mut rec = guard.gp104_pmu_i2c_recovery();
                    rec.set_pramin_restore(Some(0x0010_0000));
                    guard.set_gp104_pmu_i2c_recovery(rec);
                }
                drop(lease_a);
                fixture_pci_remove(pci_a);
                assert_eq!(fixture_module_pins(), 1);

                // Another die leaves a waiting record, so the next probe enters the
                // global waiting-recovery branch even though A still reserves the die.
                fixture_gp104_enable(boot0, 0x2, 0x700, true);
                let mut storage_c = core::mem::MaybeUninit::uninit();
                let pci_c = fixture_pci_create();
                let gpu_c = storage_c.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci_c,
                        &info,
                        gpu_c,
                        pci_c,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu_c, 0, 2, 0, 0, 0), 0);
                let lease_c = GpuLease::acquire_pinned(gpu_c).unwrap();
                {
                    let mut guard = lease_c.lock_register_io().unwrap();
                    assert_eq!(guard.check_or_claim_gp104_recovery(), Ok(()));
                    assert!(!guard.reserve_gp104_recovery_slot().unwrap());
                    let mut rec = guard.gp104_pmu_i2c_recovery();
                    rec.set_pramin_restore(Some(0x0020_0000));
                    guard.set_gp104_pmu_i2c_recovery(rec);
                }
                drop(lease_c);
                nv_rs_gpu_release_driver(gpu_c);
                fixture_pci_remove(pci_c);
                assert_eq!(fixture_pci_close(pci_c), 0);
                assert_eq!(fixture_module_pins(), 2);

                // Successor B on A's die observes a verified cold-reset word while A's
                // slot is still reserved. Retirement cannot settle A's slot, so the
                // reset check must remain pending.
                fixture_gp104_enable(boot0, 0x0, 0x600, true);
                let mut storage_b = core::mem::MaybeUninit::uninit();
                let pci_b = fixture_pci_create();
                let gpu_b = storage_b.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci_b,
                        &info,
                        gpu_b,
                        pci_b,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu_b, 0, 1, 0, 0, 0), 0);
                let lease_b = GpuLease::acquire_pinned(gpu_b).unwrap();
                assert_eq!(reconcile_recovery(&lease_b, None), Err(-16));

                // A's final close hands off the superseded record. B must retire it
                // using the cold-reset observation instead of replaying its PRAMIN
                // restore (which would write the window register).
                nv_rs_gpu_release_driver(gpu_a);
                fixture_pci_remove(pci_a);
                assert_eq!(fixture_pci_close(pci_a), 0);
                assert_eq!(reconcile_recovery(&lease_b, None), Ok(()));
                assert_eq!(fixture_gp104_pramin_window(), 0);
                assert!(lease_b.gp104_pmu_i2c_recovery().is_clean());

                drop(lease_b);
                nv_rs_gpu_release_driver(gpu_b);
                fixture_pci_remove(pci_b);
                assert_eq!(fixture_pci_close(pci_b), 0);
                assert_eq!(fixture_module_pins(), 1);

                // A cold-reset successor on C's die retires C's unrelated waiting record.
                fixture_gp104_enable(boot0, 0x0, 0x700, true);
                let mut storage_c2 = core::mem::MaybeUninit::uninit();
                let pci_c2 = fixture_pci_create();
                let gpu_c2 = storage_c2.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci_c2,
                        &info,
                        gpu_c2,
                        pci_c2,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu_c2, 0, 3, 0, 0, 0), 0);
                assert_eq!(fixture_module_pins(), 0);
                nv_rs_gpu_release_driver(gpu_c2);
                fixture_pci_remove(pci_c2);
                assert_eq!(fixture_pci_close(pci_c2), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn gp104_unposted_baseline_record_is_not_retired_by_same_clear_devinit() {
            let info = gp104_probe_info();
            let boot0 = info.boot0;
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);

                // Prior binding starts with a valid clear Devinit bit and records
                // unfinished PRAMIN cleanup; the bit never becomes posted.
                fixture_gp104_enable(boot0, 0x0, 0x650, true);
                let mut storage_a = core::mem::MaybeUninit::uninit();
                let pci_a = fixture_pci_create();
                let gpu_a = storage_a.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci_a,
                        &info,
                        gpu_a,
                        pci_a,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu_a, 0, 1, 0, 0, 0), 0);
                let lease_a = GpuLease::acquire_pinned(gpu_a).unwrap();
                {
                    let mut guard = lease_a.lock_register_io().unwrap();
                    assert_eq!(guard.check_or_claim_gp104_recovery(), Ok(()));
                    assert!(!guard.reserve_gp104_recovery_slot().unwrap());
                    let mut rec = guard.gp104_pmu_i2c_recovery();
                    rec.set_pramin_restore(Some(0x0010_0000));
                    guard.set_gp104_pmu_i2c_recovery(rec);
                }
                drop(lease_a);
                nv_rs_gpu_release_driver(gpu_a);
                fixture_pci_remove(pci_a);
                assert_eq!(fixture_pci_close(pci_a), 0);
                assert_eq!(fixture_module_pins(), 1);

                // The successor reads the same clear level, which is not evidence
                // that a reset occurred after the recorded work.
                fixture_gp104_enable(boot0, 0x0, 0x650, true);
                let mut storage_b = core::mem::MaybeUninit::uninit();
                let pci_b = fixture_pci_create();
                let gpu_b = storage_b.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci_b,
                        &info,
                        gpu_b,
                        pci_b,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu_b, 0, 1, 0, 0, 0), 0);
                assert_eq!(fixture_module_pins(), 1);
                let lease_b = GpuLease::acquire_pinned(gpu_b).unwrap();
                assert_eq!(reconcile_recovery(&lease_b, None), Ok(()));
                // The waiting PRAMIN cleanup ran instead of being discarded.
                assert_eq!(fixture_gp104_pramin_window(), 0x10);
                assert!(lease_b.gp104_pmu_i2c_recovery().is_clean());
                assert_eq!(fixture_module_pins(), 1);

                drop(lease_b);
                assert_eq!(fixture_module_pins(), 0);
                nv_rs_gpu_release_driver(gpu_b);
                fixture_pci_remove(pci_b);
                assert_eq!(fixture_pci_close(pci_b), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn gp104_clean_unrelated_reservation_does_not_block_preopen_uuid_failure() {
            let info = gp104_probe_info();
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x2, 0x510, true);
                let mut storage_a = core::mem::MaybeUninit::uninit();
                let pci_a = fixture_pci_create();
                let gpu_a = storage_a.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci_a,
                        &info,
                        gpu_a,
                        pci_a,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu_a, 0, 1, 0, 0, 0), 0);
                let lease_a = GpuLease::acquire_pinned(gpu_a).unwrap();
                {
                    let mut guard = lease_a.lock_register_io().unwrap();
                    assert!(!guard.reserve_gp104_recovery_slot().unwrap());
                }

                // Unrelated die B with an unreadable fuse UUID must still be able to
                // complete pre-open reconciliation while A holds a clean live reservation.
                fixture_gp104_enable(info.boot0, 0x2, 0x520, false);
                fixture_gp104_set_fail_uuid(true);
                let mut storage_b = core::mem::MaybeUninit::uninit();
                let pci_b = fixture_pci_create();
                let gpu_b = storage_b.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci_b,
                        &info,
                        gpu_b,
                        pci_b,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu_b, 0, 2, 0, 0, 0), 0);
                let lease_b = GpuLease::acquire_pinned(gpu_b).unwrap();
                assert_eq!(reconcile_recovery(&lease_b, None), Ok(()));

                fixture_gp104_set_fail_uuid(false);
                drop(lease_b);
                nv_rs_gpu_release_driver(gpu_b);
                fixture_pci_remove(pci_b);
                assert_eq!(fixture_pci_close(pci_b), 0);

                lease_a.release_gp104_recovery_if_clean();
                drop(lease_a);
                nv_rs_gpu_release_driver(gpu_a);
                fixture_pci_remove(pci_a);
                assert_eq!(fixture_pci_close(pci_a), 0);
                assert_eq!(fixture_module_pins(), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn start_clean_reservation_uuid_failure_fails_closed_unresolved() {
            let pack_bytes = make_test_gp104_pack(0x100);
            let pack = Pack::parse(&pack_bytes).unwrap();
            let info = gp104_probe_info();
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x2, 0x530, true);
                fixture_gp104_set_fail_uuid(true);
                let mut storage = core::mem::MaybeUninit::uninit();
                let pci = fixture_pci_create();
                let gpu = storage.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        gpu,
                        pci,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu, 0, 1, 0, 0, 0), 0);
                let lease = GpuLease::acquire_pinned(gpu).unwrap();
                assert_eq!(
                    Session::start_with_pack(&lease, &pack, Some(8u64 << 30), 8u64 << 30, Some(&[]), &[]).err(),
                    Some(StartError::Unresolved(-5))
                );
                fixture_gp104_set_fail_uuid(false);
                drop(lease);
                nv_rs_gpu_release_driver(gpu);
                fixture_pci_remove(pci);
                assert_eq!(fixture_pci_close(pci), 0);
                assert_eq!(fixture_module_pins(), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn gp104_no_recovery_open_latches_devinit_before_recovery_creation() {
            let info = gp104_probe_info();
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                // Cold-reset Devinit word (completion bit clear), with no recovery present.
                fixture_gp104_enable(info.boot0, 0x0, 0x540, true);
                let mut storage = core::mem::MaybeUninit::uninit();
                let pci = fixture_pci_create();
                let gpu = storage.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        gpu,
                        pci,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu, 0, 1, 0, 0, 0), 0);
                let lease = GpuLease::acquire_pinned(gpu).unwrap();
                {
                    let mut guard = lease.lock_register_io().unwrap();
                    assert_eq!(guard.check_or_claim_gp104_recovery(), Ok(()));
                    assert!(!guard.reserve_gp104_recovery_slot().unwrap());
                    let mut rec = guard.gp104_pmu_i2c_recovery();
                    rec.set_pramin_restore(Some(0x0010_0000));
                    guard.set_gp104_pmu_i2c_recovery(rec);

                    // The same uncompleted Devinit word is not a new reset; obligations
                    // created after the first observation must remain retained.
                    assert_eq!(guard.check_or_claim_gp104_recovery(), Ok(()));
                    let rec = guard.gp104_pmu_i2c_recovery();
                    assert_eq!(rec.pramin_restore(), Some(0x0010_0000));
                    assert!(!rec.is_clean());
                    guard.set_gp104_pmu_i2c_recovery(crate::gpu::Gp104PmuI2cRecovery::default());
                }
                lease.release_gp104_recovery_if_clean();
                drop(lease);
                nv_rs_gpu_release_driver(gpu);
                fixture_pci_remove(pci);
                assert_eq!(fixture_pci_close(pci), 0);
                assert_eq!(fixture_module_pins(), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn unload_dma_releases_on_recorded_stop_confirmed_after_cpuctl_read_failure() {
            // CPUCTL read failed and ENGINE_RESET is clear, so the current observation
            // (`halted_or_reset`) is false. launch_hs leaves IMAGE_TYPE in word_f60, but
            // stop_confirmed records the completed unload stop and permits DMA release.
            let state = acr_unload::PmuState {
                byte_42f: false,
                word_f60: acr_unload::IMAGE_TYPE,
                dma_addresses_published: true,
                stop_confirmed: true,
                descriptor_written: true,
                ..acr_unload::PmuState::default()
            };
            let current_observation = pmu_stop_observation(Err(-5), Ok(0));
            assert!(!current_observation);
            assert!(acr_unload_dma_can_release(&state, current_observation, true));
        }

        #[test]
        fn unload_dma_retains_without_recorded_confirmation_or_live_observation() {
            let state = acr_unload::PmuState {
                byte_42f: false,
                word_f60: acr_unload::IMAGE_TYPE,
                dma_addresses_published: true,
                stop_confirmed: false,
                descriptor_written: true,
                ..acr_unload::PmuState::default()
            };
            // No recorded stop and no valid current halt/reset observation: fail closed.
            let no_observation = pmu_stop_observation(Err(-5), Ok(0));
            assert!(!no_observation);
            assert!(!acr_unload_dma_can_release(&state, no_observation, true));
            assert!(!acr_unload_dma_can_release(&state, no_observation, false));
            // A live halt/reset observation still permits release.
            assert!(pmu_stop_observation(Ok(flcn::CPUCTL_HALTED), Ok(0)));
            assert!(acr_unload_dma_can_release(&state, true, true));
        }

        #[test]
        fn unload_dma_releases_clean_no_image_completion() {
            let state = acr_unload::PmuState {
                byte_42f: false,
                word_f60: acr_unload::NO_IMAGE,
                dma_addresses_published: true,
                stop_confirmed: false,
                descriptor_written: true,
                ..acr_unload::PmuState::default()
            };
            assert!(acr_unload_dma_can_release(&state, false, true));
            assert!(!acr_unload_dma_can_release(&state, false, false));
        }

        #[test]
        fn gp104_cold_post_success_refreshes_new_record_posted_baseline() {
            let info = gp104_probe_info();
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x0, 0x560, true);
                let mut storage = core::mem::MaybeUninit::uninit();
                let pci = fixture_pci_create();
                let gpu = storage.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        gpu,
                        pci,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu, 0, 1, 0, 0, 0), 0);
                let lease = GpuLease::acquire_pinned(gpu).unwrap();
                {
                    let mut guard = lease.lock_register_io().unwrap();
                    assert_eq!(guard.check_or_claim_gp104_recovery(), Ok(()));
                    assert!(!guard.reserve_gp104_recovery_slot().unwrap());
                    let mut old = guard.gp104_pmu_i2c_recovery();
                    old.set_pramin_restore(Some(0x0010_0000));
                    guard.set_gp104_pmu_i2c_recovery(old);
                    assert!(guard.gp104_pmu_i2c_recovery().requires_reset_evidence());
                    // A successful cold POST refreshes the observation but does not
                    // clear the evidence requirement of a record already recorded.
                    guard.record_gp104_devinit_posted(true);
                    assert!(guard.gp104_pmu_i2c_recovery().requires_reset_evidence());
                    let mut fresh = crate::gpu::Gp104PmuI2cRecovery::default();
                    fresh.set_pramin_restore(Some(0x0020_0000));
                    guard.set_gp104_pmu_i2c_recovery(fresh);
                    assert!(!guard.gp104_pmu_i2c_recovery().requires_reset_evidence());
                    guard.set_gp104_pmu_i2c_recovery(crate::gpu::Gp104PmuI2cRecovery::default());
                }
                lease.release_gp104_recovery_if_clean();
                drop(lease);
                nv_rs_gpu_release_driver(gpu);
                fixture_pci_remove(pci);
                assert_eq!(fixture_pci_close(pci), 0);
                assert_eq!(fixture_module_pins(), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn gp104_no_recovery_open_fails_closed_on_unreadable_devinit() {
            let info = gp104_probe_info();
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x0, 0x550, true);
                fixture_gp104_set_fail_devinit(true);
                let mut storage = core::mem::MaybeUninit::uninit();
                let pci = fixture_pci_create();
                let gpu = storage.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        gpu,
                        pci,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu, 0, 1, 0, 0, 0), 0);
                let lease = GpuLease::acquire_pinned(gpu).unwrap();
                {
                    let mut guard = lease.lock_register_io().unwrap();
                    // An unreadable initial Devinit word fails closed without latching,
                    // so a session cannot create obligations before the observation.
                    assert_eq!(guard.check_or_claim_gp104_recovery(), Err(-5));
                    fixture_gp104_set_fail_devinit(false);
                    assert_eq!(guard.check_or_claim_gp104_recovery(), Ok(()));
                }
                lease.release_gp104_recovery_if_clean();
                drop(lease);
                nv_rs_gpu_release_driver(gpu);
                fixture_pci_remove(pci);
                assert_eq!(fixture_pci_close(pci), 0);
                assert_eq!(fixture_module_pins(), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn poll_and_stop_refresh_pramin_window_from_live_hardware() {
            struct InitMockIo;
            impl pmu_fbq::Io for InitMockIo {
                type Timeout = u64;
                fn read32(&mut self, _register: u32) -> Result<u32, NvStatus> {
                    Ok(0)
                }
                fn write32(&mut self, _register: u32, _value: u32) -> Result<(), NvStatus> {
                    Ok(())
                }
                fn surface_read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), NvStatus> {
                    nv_rs_core::le::idx::zero(bytes);
                    if offset == pmu_fbq::MSGQ_OFFSET && bytes.len() >= pmu_fbq::INIT_MESSAGE_BYTES
                    {
                        bytes[0] = pmu_fbq::UNIT_INIT;
                        nv_rs_core::le::idx::put_u16(bytes, 0x20, 0x0100);
                        nv_rs_core::le::idx::put_u16(bytes, 0x22, 0x0400);
                    }
                    Ok(())
                }
                fn surface_write(&mut self, _offset: u32, _bytes: &[u8]) -> Result<(), NvStatus> {
                    Ok(())
                }
                fn bus_flush(&mut self) -> Result<(), NvStatus> {
                    Ok(())
                }
                fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
                    Ok(0)
                }
                fn timeout_check(
                    &mut self,
                    _timeout: &mut Self::Timeout,
                    _line: u32,
                ) -> Result<NvStatus, NvStatus> {
                    Ok(NvStatus::OK)
                }
                fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
                    Ok(false)
                }
                fn init_done(&mut self) -> Result<(), NvStatus> {
                    Ok(())
                }
                fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
                    Ok(())
                }
                fn falcon_lookup(&mut self, _falcon: u32) -> Result<Option<bool>, NvStatus> {
                    Ok(Some(false))
                }
            }
            let make_ready_transport = || {
                let mut t = pmu_fbq::Transport::for_pascal();
                let mut mock_io = InitMockIo;
                assert_eq!(t.receive_init(&mut mock_io), Ok(NvStatus::OK));
                assert!(t.is_ready());
                t
            };

            let info = gp104_probe_info();
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x0, 0x570, true);
                let mut storage = core::mem::MaybeUninit::uninit();
                let pci = fixture_pci_create();
                let gpu = storage.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        gpu,
                        pci,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu, 0, 1, 0, 0, 0), 0);
                let lease = GpuLease::acquire_pinned(gpu).unwrap();

                let layout =
                    CarveLayout::from_vram(Some(8u64 << 30), 8u64 << 30, &[], &[]).unwrap();
                let mut session = make_session_for_test(layout, None, false, None);
                session.inner_mut().transport = make_ready_transport();
                session.inner_mut().pmu_started = true;
                // Cache old PRAMIN base `0x0001_0000`, then simulate another owner moving
                // `0x1700` to `0x0002_0000`: `poll_power_mw` must refresh and restore `0x0002_0000`.
                assert_eq!(
                    session.inner_mut().pramin.observe_window(0x0001_0000),
                    Ok(())
                );
                fixture_gp104_set_pramin_window(0x0002_0000, false, 0);
                fixture_gp104_reset_counters();
                let cfg = VbiosIna3221 {
                    port: 1,
                    addr_7bit: 0x40,
                    shunts_fxp8_8: [0x0500, 0, 0],
                };
                let _ = session.poll_power_mw(&lease, cfg);
                assert!(fixture_gp104_pramin_writes_count() >= 2);
                assert!(fixture_gp104_carve_writes_count() > 0);
                assert_eq!(fixture_gp104_pramin_window() & 0x00ff_ffff, 0x0002_0000);

                // Non-VID window (`bits 25:24 != 0`) must fail closed without touching `0x1700`.
                session.inner_mut().transport = make_ready_transport();
                fixture_gp104_set_pramin_window(0x0100_0005, false, 0);
                fixture_gp104_reset_counters();
                assert_eq!(session.poll_power_mw(&lease, cfg), None);
                assert_eq!(fixture_gp104_pramin_writes_count(), 0);
                assert_eq!(fixture_gp104_carve_writes_count(), 0);
                assert_eq!(fixture_gp104_pramin_window(), 0x0100_0005);

                // Valid VID window on `stop`: refreshes `0x1700`, touches FBQ, restores `0x0003_0000`.
                session.inner_mut().transport = make_ready_transport();
                fixture_gp104_set_pramin_window(0x0003_0000, false, 0);
                fixture_gp104_reset_counters();
                assert_eq!(session.stop(&lease, None), Err(-5));
                assert!(fixture_gp104_pramin_writes_count() >= 2);
                assert!(fixture_gp104_carve_writes_count() > 0);
                assert_eq!(fixture_gp104_pramin_window() & 0x00ff_ffff, 0x0003_0000);
                let rec = lease.gp104_pmu_i2c_recovery();
                assert!(rec.pmu_unresolved() && !rec.wpr_unresolved() && !rec.has_sec2_state());
                {
                    let guard = lease.lock_register_io().unwrap();
                    guard.set_gp104_pmu_i2c_recovery(crate::gpu::Gp104PmuI2cRecovery::default());
                }

                // Non-VID window on `stop`: fails closed (`Err(-5)`), zero writes, preserves obligations.
                let mut sec2_state = gp106_sec2_run::State::new();
                sec2_state.submitted = true;
                sec2_state.resources.running = true;
                let mut session_non_vid =
                    make_session_for_test(layout, Some(sec2_state), true, None);
                session_non_vid.inner_mut().pmu_started = true;
                fixture_gp104_set_pramin_window(0x0100_0005, false, 0);
                fixture_gp104_reset_counters();
                assert_eq!(session_non_vid.stop(&lease, None), Err(-5));
                assert_eq!(fixture_gp104_pramin_writes_count(), 0);
                assert_eq!(fixture_gp104_carve_writes_count(), 0);
                assert_eq!(fixture_gp104_pramin_window(), 0x0100_0005);
                let rec = lease.gp104_pmu_i2c_recovery();
                assert!(rec.has_sec2_state() && rec.sec2_root == layout.sec2_page(1));
                assert!(
                    rec.wpr_unresolved() && rec.pmu_unresolved() && rec.pramin_restore().is_none()
                );
                {
                    let guard = lease.lock_register_io().unwrap();
                    guard.set_gp104_pmu_i2c_recovery(crate::gpu::Gp104PmuI2cRecovery::default());
                }

                lease.release_gp104_recovery_if_clean();
                drop(lease);
                nv_rs_gpu_release_driver(gpu);
                fixture_pci_remove(pci);
                assert_eq!(fixture_pci_close(pci), 0);
                assert_eq!(fixture_module_pins(), 0);
                fixture_gp104_disable();
            }
        }

        /// Stock `_nv028946rm` answers true when bit 0 of 0x21c04 is clear.
        #[test]
        fn pmu_argument_flag_follows_the_display_fuse() {
            let mut storage = core::mem::MaybeUninit::uninit();
            let info = gp104_probe_info();
            let layout = CarveLayout::from_vram(Some(8u64 << 30), 8u64 << 30, &[], &[]).unwrap();
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and heap-allocated mock `KernelGpu` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x2, 0x100, true);
                let pci = fixture_pci_create();
                let gpu = storage.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        gpu,
                        pci,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                let lease = GpuLease::acquire_pinned(gpu).unwrap();
                {
                    let mut guard = lease.lock_register_io().unwrap();
                    let mut win = pramin::Window::new();
                    let mut cmd_buf = [0u8; 4];
                    let mut io = PmuIo {
                        guard: &mut guard,
                        win: &mut win,
                        layout: &layout,
                        cmd_buf: &mut cmd_buf,
                    };
                    for (word, display) in [(0, true), (1, false)] {
                        fixture_gp104_set_display_fuse(word);
                        assert_eq!(
                            pmu_ls_start::Io::fuse_slot_150(&mut io),
                            Ok((NvStatus::OK, display))
                        );
                    }
                }
                drop(lease);
                nv_rs_gpu_release_driver(gpu);
                fixture_pci_remove(pci);
                assert_eq!(fixture_pci_close(pci), 0);
                fixture_gp104_disable();
            }
        }

        #[test]
        fn pgraph_acr_unload_rmw_gate_restore_and_recovery() {
            use legacy_hal::pre_gsp_boot::NV_PMC_ENABLE_PGRAPH;
            let mut storage = core::mem::MaybeUninit::uninit();
            let info = gp104_probe_info();
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and stack `MaybeUninit<KernelGpu>` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x2, 0x9900, true);
                let pci = fixture_pci_create();
                let gpu = storage.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        gpu,
                        pci,
                        Some(test_destroy),
                        Some(test_retry),
                        Some(test_lock),
                        Some(test_unlock),
                    ),
                    0
                );
                assert_eq!(nv_rs_gpu_set_probe_identity(gpu, 0, 1, 0, 0, 0), 0);
                let lease = GpuLease::acquire_pinned(gpu).unwrap();
                {
                    let mut guard = lease.lock_register_io().unwrap();
                    fixture_gp104_set_pmc_enable(0xbadf_5040);
                    assert_eq!(enable_pgraph_for_acr_unload(&mut guard), Err(-5));
                    fixture_gp104_set_pmc_enable(0x0010_0001 | NV_PMC_ENABLE_PGRAPH);
                    assert_eq!(enable_pgraph_for_acr_unload(&mut guard), Ok(false));
                    fixture_gp104_set_pmc_enable(0x0010_0001);
                    fixture_gp104_set_gr_dmactl(0, 0);
                    assert_eq!(enable_pgraph_for_acr_unload(&mut guard), Ok(true));
                    assert_eq!(
                        fixture_gp104_pmc_enable_value(),
                        0x0010_0001 | NV_PMC_ENABLE_PGRAPH
                    );
                    // Another bit toggled while PGRAPH was ungated must survive RMW restore.
                    fixture_gp104_set_pmc_enable(0x0010_0101 | NV_PMC_ENABLE_PGRAPH);
                    assert!(restore_pgraph_after_acr_unload(&mut guard, true));
                    assert_eq!(fixture_gp104_pmc_enable_value(), 0x0010_0101);
                    // Already-gated restore short-circuits cleanly; unreadable DMACTL rolls back.
                    assert!(restore_pgraph_after_acr_unload(&mut guard, true));
                    fixture_gp104_set_gr_dmactl(0xbadf_5040, 0);
                    assert_eq!(enable_pgraph_for_acr_unload(&mut guard), Err(-5));
                    assert_eq!(fixture_gp104_pmc_enable_value(), 0x0010_0101);
                    // Deferred PGRAPH restore refuses gating until PMU halt is confirmed, then clears cleanly.
                    record_pgraph_restore_gated(&mut guard, true);
                    let mut merged = crate::gpu::Gp104PmuI2cRecovery::default();
                    merged.merge_from(guard.gp104_pmu_i2c_recovery());
                    assert!(
                        merged.pgraph_restore_gated()
                            && merged.pmu_unresolved()
                            && !merged.is_clean()
                    );
                    fixture_gp104_set_pmc_enable(0x0010_0101 | NV_PMC_ENABLE_PGRAPH);
                    assert_eq!(reconcile_non_wpr_under_guard(&mut guard), Err(-16));
                    assert!(
                        guard.gp104_pmu_i2c_recovery().pgraph_restore_gated()
                            && fixture_gp104_pmc_enable_value()
                                == 0x0010_0101 | NV_PMC_ENABLE_PGRAPH
                    );
                    fixture_gp104_set_pmu_halted(true);
                    fixture_gp104_set_pmc_enable(0xbadf_5040);
                    assert_eq!(reconcile_non_wpr_under_guard(&mut guard), Err(-16));
                    assert!(
                        !guard.gp104_pmu_i2c_recovery().pmu_unresolved()
                            && guard.gp104_pmu_i2c_recovery().pgraph_restore_gated()
                    );
                    fixture_gp104_set_pmu_halted(false);
                    fixture_gp104_set_pmc_enable(0x0010_0101 | NV_PMC_ENABLE_PGRAPH);
                    assert_eq!(reconcile_non_wpr_under_guard(&mut guard), Err(-16));
                    assert!(
                        guard.gp104_pmu_i2c_recovery().pgraph_restore_gated()
                            && fixture_gp104_pmc_enable_value()
                                == 0x0010_0101 | NV_PMC_ENABLE_PGRAPH
                    );
                    fixture_gp104_set_pmu_halted(true);
                    assert_eq!(reconcile_non_wpr_under_guard(&mut guard), Ok(()));
                    assert!(
                        guard.gp104_pmu_i2c_recovery().is_clean()
                            && fixture_gp104_pmc_enable_value() == 0x0010_0101
                    );
                }
                drop(lease);
                nv_rs_gpu_release_driver(gpu);
                fixture_pci_remove(pci);
                assert_eq!(fixture_pci_close(pci), 0);
                fixture_gp104_disable();
            }
        }

        fn make_pack_from_rows(rows: &[(u32, u32, u32, &[u8])]) -> Vec<u8> {
            use nv_rs_core::le::idx;
            let table_end = 48 + 64 * rows.len();
            let payload_len: usize = rows.iter().map(|r| r.3.len()).sum();
            let mut out = std::vec![0u8; table_end + payload_len];
            idx::copy(&mut out[..8], b"NVRSFW01");
            idx::put_u32(&mut out, 8, 1);
            idx::put_u32(&mut out, 12, rows.len() as u32);
            let mut pay_off = table_end;
            for (i, (d, b, t, data)) in rows.iter().enumerate() {
                let base = 48 + 64 * i;
                for (j, w) in [*d, *b, *t, data.len() as u32, data.len() as u32, 0, pay_off as u32, 0]
                    .iter()
                    .enumerate()
                {
                    idx::put_u32(&mut out, base + j * 4, *w);
                }
                idx::copy(&mut out[pay_off..pay_off + data.len()], data);
                pay_off += data.len();
            }
            out
        }

        #[test]
        fn gp104_wpr_4client_composition_and_partial_gr_preflight() {
            use nv_rs_core::le::idx;
            assert!(is_gp104_boot0(gp104_probe_info().boot0));
            assert!(!is_gp104_boot0(gp106_probe_info().boot0) && !is_gp104_boot0(u32::MAX));

            let make_sig = |id: u32, with_dbg: bool| {
                let mut b = [0u8; 192];
                b[0] = 0xa5;
                idx::put_u32(&mut b, 64, 1);
                if with_dbg {
                    b[32] = 0x5a;
                    idx::put_u32(&mut b, 68, 1);
                }
                idx::put_u32(&mut b, 72, id);
                b
            };
            let mut ldr = std::vec![0u8; 0x88];
            for (o, w) in [
                (8, 4), (0x58, 256), (0x64, 256), (0x68, 256), (0x70, 256), (0x78, 256), (0x7c, 256), (0x80, 512),
            ] {
                idx::put_u32(&mut ldr, o, w);
            }
            let mut nl = std::vec![0x33u8; 56 + 1024];
            idx::put_u32(&mut nl, 0, 1);
            idx::put_u32(&mut nl, 4, 4);
            for id in 0u32..4 {
                let e = 8 + (id as usize) * 12;
                idx::put_u32(&mut nl, e, id);
                idx::put_u32(&mut nl, e + 4, 256);
                idx::put_u32(&mut nl, e + 8, (56 + (id as usize) * 256) as u32);
            }
            let mut meta = [0u8; 24];
            idx::put_u32(&mut meta, 0, 2);
            idx::put_u32(&mut meta, 12, 256);
            let (img, bl) = ([0x44u8; 512], [0x66u8; 512]);
            let (pmu_sig, sec2_sig) = (make_sig(wpr_blob::FALCON_PMU, true), make_sig(wpr_blob::FALCON_SEC2, true));
            let (fecs_sig, gpccs_sig) = (make_sig(wpr_blob::FALCON_FECS, false), make_sig(wpr_blob::FALCON_GPCCS, false));
            let rows: [(u32, u32, u32, &[u8]); 13] = [
                (gp106_wpr::PMU_IMAGE, 0, 0, &img), (gp106_wpr::PMU_LOADER, 0, 0, &ldr), (gp106_wpr::PMU_SIGNATURE, 0, 0, &pmu_sig),
                (gp106_wpr::SEC2_IMAGE, 0, 0, &img), (gp106_wpr::SEC2_LOADER, 0, 0, &ldr), (gp106_wpr::SEC2_SIGNATURE, 0, 0, &sec2_sig),
                (wpr_blob::GP104_GR_RECORDS[0], 0, 0, &nl), (wpr_blob::GP104_GR_RECORDS[1], 0, 0, &bl), (wpr_blob::GP104_GR_RECORDS[2], 0, 0, &meta),
                (wpr_blob::GP104_GR_RECORDS[3], 0, 0, &fecs_sig), (wpr_blob::GP104_GR_RECORDS[4], 0, 0, &bl),
                (wpr_blob::GP104_GR_RECORDS[5], 0, 0, &meta), (wpr_blob::GP104_GR_RECORDS[6], 0, 0, &gpccs_sig),
            ];
            let mut ws = std::boxed::Box::new(Workspace::new());
            let run = |use_4c: bool, dbg: u32, bytes: &[u8], ws: &mut Workspace| {
                let pack = Pack::parse(bytes).unwrap();
                let mut c = wpr_blob::Composed::EMPTY;
                let inp = wpr_blob::Inputs {
                    region_base: 0x1_defe_0000,
                    pmu_debug_word: dbg,
                    nvdec_select_word: None,
                    pmu_hwcfg: 0x400e_0100,
                    sec2_hwcfg: 0x2042_0100,
                };
                (compose_wpr_image(core::ptr::null_mut(), use_4c, &inp, &pack, ws, &mut c), c)
            };

            let full = make_pack_from_rows(&rows);
            let (res, c4) = run(true, 0, &full, &mut ws);
            let (buf, req, gr) = res.unwrap();
            assert!(gr && c4.count == 4 && u64::from(req.allocation_bytes) <= WPR_BYTES && buf.as_slice().len() >= req.allocation_bytes as usize);
            let ids: Vec<u32> = c4.clients[..4].iter().map(|p| p.unwrap().falcon_id).collect();
            assert_eq!(ids, [wpr_blob::FALCON_GPCCS, wpr_blob::FALCON_FECS, wpr_blob::FALCON_PMU, wpr_blob::FALCON_SEC2]);
            let (r106, c106) = run(false, 0, &full, &mut ws);
            assert!(!r106.unwrap().2 && c106.count == 2);
            let (rdbg, cdbg) = run(true, 1 << 20, &full, &mut ws);
            assert!(!rdbg.unwrap().2 && cdbg.count == 2);
            let two = make_pack_from_rows(&rows[..6]);
            assert!(!wpr_blob::has_any_gp104_gr_record(&Pack::parse(&two).unwrap()));
            assert!(!run(false, 0, &two, &mut ws).0.unwrap().2);
            let trunc = make_pack_from_rows(&rows[..12]);
            let tpack = Pack::parse(&trunc).unwrap();
            assert!(wpr_blob::has_any_gp104_gr_record(&tpack) && !gp104_gr_preflight_ok(&tpack));
            assert_eq!(run(true, 0, &trunc, &mut ws).0.err(), Some(-22));
            // Half-GR (only FECS signed for prod, GPCCS unsigned) is rejected before upload.
            let mut half_rows = rows;
            let unsigned_gpccs = [0u8; 192];
            half_rows[12].3 = &unsigned_gpccs;
            let half = make_pack_from_rows(&half_rows);
            assert_eq!(run(true, 0, &half, &mut ws).0.err(), Some(-22));

            // Recovery flag symmetry & 32-byte layout invariant.
            assert_eq!(core::mem::size_of::<crate::gpu::Gp104PmuI2cRecovery>(), 32);
            let mut rec = crate::gpu::Gp104PmuI2cRecovery::default();
            rec.set_wpr_obligation(true);
            rec.set_wpr_has_gr_clients(true);
            let mut merged = crate::gpu::Gp104PmuI2cRecovery::default();
            merged.merge_from(rec);
            assert!(merged.wpr_owned() && merged.wpr_has_gr_clients());
            merged.set_wpr_obligation(false);
            assert!(merged.is_clean() && !merged.wpr_has_gr_clients());

            // Session::start_with_pack fails closed (-22) on partial GP104 GR records before touching hardware.
            let mut storage = core::mem::MaybeUninit::uninit();
            let info = gp104_probe_info();
            let mut partial_rows: Vec<(u32, u32, u32, &[u8])> = Vec::new();
            let acr_dummy = [0u8; 32];
            let unload_img = [0u8; 256];
            let unload_hdr = [0u8; 28];
            let patch_loc = [0u8; 4];
            let sig16 = [0xaau8; 16];
            let mut bl_hdr = [0u8; 16];
            idx::put_u32(&mut bl_hdr, 12, 0x100);
            for (i, tag) in [0x23u32, 0x18, 0x3d, 0x39, 0x3b, 0x3a].iter().enumerate() {
                partial_rows.push((0x9000_0000 + i as u32, gp106_acr::BUNDLE, *tag, &acr_dummy));
            }
            partial_rows.push((0x9000_0010, ACR_UNLOAD_BUNDLE, 0x23, &unload_img));
            partial_rows.push((0x9000_0011, ACR_UNLOAD_BUNDLE, 0x18, &unload_hdr));
            partial_rows.push((0x9000_0012, ACR_UNLOAD_SIG_BUNDLE, 0x3b, &patch_loc));
            partial_rows.push((0x9000_0013, ACR_UNLOAD_SIG_BUNDLE, 0x3d, &sig16));
            partial_rows.push((0x9000_0014, ACR_UNLOAD_SIG_BUNDLE, 0x39, &sig16));
            partial_rows.push((acr_unload::LOADER_HEADER, 0, 0, &bl_hdr));
            partial_rows.push((acr_unload::LOADER_CODE, 0, 0, &unload_img));
            partial_rows.push((wpr_blob::GP104_GR_RECORDS[0], 0, 0, &nl));
            let partial_pack_bytes = make_pack_from_rows(&partial_rows);
            let partial_pack = Pack::parse(&partial_pack_bytes).unwrap();
            assert!(gp106_acr::records_present(&partial_pack) && preflight_acr_unload(&partial_pack).is_ok());
            // SAFETY: serialized host test fixture manipulating thread-safe C mock globals and stack `MaybeUninit<KernelGpu>` storage.
            unsafe {
                LOCK_HELD.store(false, AtomicOrdering::Release);
                FAIL_NEXT_LOCK.store(false, AtomicOrdering::Release);
                FAIL_SECOND_LOCK.store(false, AtomicOrdering::Release);
                fixture_gp104_enable(info.boot0, 0x2, 0x9901, true);
                let pci = fixture_pci_create();
                let gpu = storage.as_mut_ptr();
                assert_eq!(
                    nv_rs_gpu_prepare_owned(
                        pci, &info, gpu, pci,
                        Some(test_destroy), Some(test_retry), Some(test_lock), Some(test_unlock),
                    ),
                    0
                );
                let lease = GpuLease::acquire_pinned(gpu).unwrap();
                fixture_gp104_reset_counters();
                let res = Session::start_with_pack(&lease, &partial_pack, Some(8u64 << 30), 8u64 << 30, Some(&[]), &[]);
                assert!(matches!(res, Err(StartError::Clean(-22))));
                assert_eq!(fixture_gp104_carve_writes_count(), 0);
                // Scrubbing WPR_HAS_GR_CLIENTS on clean records + Unresolved(-22) with prior obligation.
                {
                    let guard = lease.lock_register_io().unwrap();
                    let mut stray = crate::gpu::Gp104PmuI2cRecovery::default();
                    stray.set_wpr_has_gr_clients(true);
                    guard.set_gp104_pmu_i2c_recovery(stray);
                    assert!(!guard.gp104_pmu_i2c_recovery().wpr_has_gr_clients());
                    guard.set_gp104_pmu_i2c_recovery(rec);
                }
                let res_unres = Session::start_with_pack(&lease, &partial_pack, Some(8u64 << 30), 8u64 << 30, Some(&[]), &[]);
                assert!(matches!(res_unres, Err(StartError::Unresolved(-22))));
                {
                    let guard = lease.lock_register_io().unwrap();
                    guard.set_gp104_pmu_i2c_recovery(crate::gpu::Gp104PmuI2cRecovery::default());
                }
                drop(lease);
                nv_rs_gpu_release_driver(gpu);
                fixture_pci_remove(pci);
                assert_eq!(fixture_pci_close(pci), 0);
                fixture_gp104_disable();
            }
        }
    }
}
