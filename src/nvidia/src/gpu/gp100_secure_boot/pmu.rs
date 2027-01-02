// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! The PMU falcon: its reset, its instance block, and the runs of the ACR's two images.
use super::{
    answer,
    checks::regions,
    gone, mask,
    memory::{write_code, AcrImage, Layout, CODE_VA, REGION_BYTES},
    note, read, settle, touch, wait, Error, Host, Session,
};
use crate::gpu::{
    gp100_acr::{AcrFirmware, BOOT_DESCRIPTOR_WORDS},
    gp100_cold_devinit_pio::PMU_BASE,
    gsp_hs_falcon::flcn_off::FALCON_RM,
    gv11b_acr::load_imem,
    legacy_hal::pre_gsp_boot::{
        FALCON_DMACTL_SCRUBBING, NV_PMC_ENABLE as PMC_ENABLE, NV_PMC_ENABLE_PMU_BIT,
    },
    pmu_ls_start::{
        BOOT0, BOOTVEC, CPUCTL, CTXACK, DEBUG1, DMACTL, DMEMC, DMEMD, HWCFG, INSTANCE, IRQMCLR,
        IRQSCLR, ITFEN, MAILBOX0, TRANSFER_INDEX,
    },
};

/// Selects what `DEBUG_DATA` shows; 0x30e holds the state of the context in 14:12.
const DEBUG_INDEX: u32 = PMU_BASE + 0x200;
const DEBUG_DATA: u32 = PMU_BASE + 0x20c;
const FUSES: u32 = PMU_BASE + 0xc08;
const START: u32 = 1 << 1;
pub const HALTED: u32 = 1 << 4;
/// `INSTANCE`: the block in 27:0, valid.
pub const INSTANCE_VALID: u32 = 1 << 30;
/// The transfer indices: video memory, virtual, three of system memory. The PMU's firmware expects
/// the same ones.
pub const TRANSFERS: [u32; 5] = [4, 0, 4, 5, 6];
const PORT_WRITE: u32 = 1 << 24;
const PORT_READ: u32 = 1 << 25;
/// ACR mailbox 0: the board accepts none of the signatures.
const SIGNATURE_REFUSED: u32 = 0x10;

/// `gm200_flcn_disable` and `gm200_flcn_enable` for this PMU, which has no engine reset of its own:
/// interrupts off, a cycle of its `NV_PMC_ENABLE` bit, memory scrubbing, the chip id.
///
/// `kernel/gp100_pmu_reset.rs` has the same steps for the cold start, where nothing runs in the
/// PMU. It gives up when the PMU's registers do not read. Here signed code may hide them, and the
/// cycle is what stops that code, so it waits for none of them and checks that the bit went off.
#[inline(never)]
pub fn reset<H: Host>(host: &mut H) -> Result<(), Error> {
    if let Ok(value) = read(host, ITFEN) {
        let _ = host.write32(ITFEN, value & !3);
    }
    let _ = host.write32(IRQMCLR, u32::MAX);
    mask(host, PMC_ENABLE, NV_PMC_ENABLE_PMU_BIT, 0)?;
    if read(host, PMC_ENABLE)? & NV_PMC_ENABLE_PMU_BIT != 0 {
        return Err(Error::Fault);
    }
    mask(
        host,
        PMC_ENABLE,
        NV_PMC_ENABLE_PMU_BIT,
        NV_PMC_ENABLE_PMU_BIT,
    )?;
    host.read32(PMC_ENABLE)?;
    touch(host, MAILBOX0, 0)?;
    settle(host, |host| {
        Ok(answer(host, DMACTL)?.is_some_and(|value| value & FALCON_DMACTL_SCRUBBING == 0))
    })?;
    let boot0 = read(host, BOOT0)?;
    Ok(host.write32(PMU_BASE + FALCON_RM, boot0)?)
}

/// [`reset`] as the end of the PMU's firmware. `Error::Unreadable` when it fails because the card
/// answers nothing at all.
pub fn stop_firmware<H: Host>(host: &mut H) -> Result<(), Error> {
    let stopped = reset(host);
    if stopped.is_err() && gone(host) {
        return Err(Error::Unreadable);
    }
    stopped
}

/// `gm200_pmu_flcn_bind_stat`: this PMU shows its context state in a debug register, not at 0x0dc
/// as the GP102 PMU does.
fn wait_bind<H: Host>(host: &mut H, state: u32) -> Result<(), Error> {
    settle(host, |host| {
        host.write32(DEBUG_INDEX, 0x30e)?;
        Ok(answer(host, DEBUG_DATA)?.is_some_and(|value| value >> 12 & 7 == state))
    })
}

/// The word of `INSTANCE` for an instance block in video memory.
pub fn instance_word(instance: u64) -> u32 {
    INSTANCE_VALID | (instance >> 12) as u32
}

pub fn write_transfers<H: Host>(host: &mut H) -> Result<(), Error> {
    for (register, value) in (TRANSFER_INDEX..).step_by(4).zip(TRANSFERS) {
        host.write32(register, value)?;
    }
    Ok(())
}

/// The bind part of `gm200_flcn_fw_load` with `gm200_pmu_flcn_bind_inst`.
#[inline(never)]
pub fn bind<H: Host>(host: &mut H, instance: u64) -> Result<(), Error> {
    mask(host, ITFEN, 1, 1)?;
    write_transfers(host)?;
    mask(host, DEBUG1, 1 << 16, 1 << 16)?;
    host.write32(INSTANCE, instance_word(instance))?;
    wait_bind(host, 5)?;
    // A write-only register of interrupts to clear.
    touch(host, IRQSCLR, 8)?;
    mask(host, CTXACK, 2, 2)?;
    wait_bind(host, 0)
}

/// `gm200_flcn_fw_load`: the bootloader to the end of the PMU's instruction memory, its descriptor
/// to the start of the data memory.
///
/// `pmu_dmem::write_dmem` is not used: it chooses the port's protected mode from a boundary
/// register that Nouveau does not read here, and does not read the words back.
#[inline(never)]
fn load_bootloader<H: Host>(host: &mut H, firmware: &AcrFirmware<'_>) -> Result<(), Error> {
    let bootloader = firmware.bootloader;
    let capacity = (read(host, HWCFG)? & 0x1ff) << 8;
    let offset = capacity.checked_sub(bootloader.len() as u32);
    let whole = !bootloader.is_empty() && bootloader.len().is_multiple_of(256);
    let Some(offset) = offset.filter(|_| whole) else {
        return Err(Error::Firmware);
    };
    load_imem(host, offset, firmware.boot_address >> 8, false, bootloader)?;
    let mut descriptor = [0; BOOT_DESCRIPTOR_WORDS];
    firmware
        .boot_descriptor(CODE_VA, &mut descriptor)
        .map_err(|_| Error::Firmware)?;
    let words = || {
        let arguments = (0..firmware.boot_arguments).map(|_| 0);
        descriptor.iter().copied().chain(arguments)
    };
    host.write32(DMEMC, PORT_WRITE)?;
    for word in words() {
        host.write32(DMEMD, word)?;
    }
    host.write32(DMEMC, PORT_READ)?;
    for word in words() {
        if host.read32(DMEMD)? != word {
            return Err(Error::Fault);
        }
    }
    Ok(())
}

/// Runs the staged ACR until it halts. A mailbox that does not read then is an error like any other
/// word that is not 0.
#[inline(never)]
fn run_acr<H: Host>(host: &mut H, boot_address: u32) -> Result<(), Error> {
    host.write32(MAILBOX0, 0xcafe_beef)?;
    host.write32(BOOTVEC, boot_address)?;
    host.write32(CPUCTL, START)?;
    let mailbox = wait(host, |host| {
        let halted = answer(host, CPUCTL)?.is_some_and(|value| value & HALTED != 0);
        Ok(if halted {
            Some(host.read32(MAILBOX0)?)
        } else {
            None
        })
    })?;
    host.note(note::ACR_MAILBOX, mailbox);
    let cleared = host.write32(IRQSCLR, HALTED);
    match mailbox {
        0 => Ok(cleared?),
        SIGNATURE_REFUSED => Err(Error::Refused),
        other => Err(Error::Acr(other)),
    }
}

/// The PMU binds the instance block and takes the unload bootloader. Until this has worked nothing
/// is protected.
pub fn prove<H: Host>(host: &mut H, layout: Layout, unload: &AcrImage<'_>) -> Result<(), Error> {
    let staged = reset(host)
        .and_then(|()| bind(host, layout.instance()))
        .and_then(|()| load_bootloader(host, unload.firmware));
    // The reset runs in any case, and the first error is returned.
    staged.and(reset(host))?;
    host.note(note::PMU_PROOF, 1);
    Ok(())
}

/// `nvkm_acr_load` with `gm200_acr_wpr_check`: the ACR protects the region.
#[inline(never)]
pub fn load_acr<H: Host>(
    host: &mut H,
    session: &mut Session,
    layout: Layout,
    load: &AcrImage<'_>,
) -> Result<(), Error> {
    let start = layout.wpr();
    let end = start + u64::from(REGION_BYTES);
    host.note(note::WPR_REQUESTED, (start >> 16) as u32);
    host.note(note::WPR_REQUESTED + 1, (end >> 16) as u32);
    reset(host)?;
    host.note(note::LOAD_STAGE, 1);
    bind(host, layout.instance())?;
    host.note(note::LOAD_STAGE, 2);
    load_bootloader(host, load.firmware)?;
    host.note(note::LOAD_STAGE, 3);
    session.acr_ran = true;
    run_acr(host, load.firmware.boot_address)?;
    host.note(note::LOAD_STAGE, 4);
    let [(read_start, limit), _] = regions(host)?;
    host.note(note::WPR_READ, (read_start >> 16) as u32);
    host.note(note::WPR_READ + 1, (limit >> 16) as u32);
    if read_start != start || limit + 0x2_0000 != end {
        return Err(Error::Fault);
    }
    host.note(note::LOAD_STAGE, 5);
    Ok(())
}

/// Runs the ACR's unload image, which releases the region. The first reset stops an ACR that did
/// not halt, before the image takes its code page. The caller resets the PMU afterwards.
pub fn unload_acr<H: Host>(
    host: &mut H,
    session: &mut Session,
    layout: Layout,
    unload: &AcrImage<'_>,
) -> Result<(), Error> {
    reset(host)?;
    session.pmu_runs = false;
    write_code(host, layout, unload)?;
    reset(host)?;
    bind(host, layout.instance())?;
    load_bootloader(host, unload.firmware)?;
    run_acr(host, unload.firmware.boot_address)
}

/// Whether the PMU wants debug signatures. It must be out of reset.
///
/// `firmware_signature::read_debug_fuse` reads the same bit, but takes a fault word, in which it is
/// set, for a debug board.
pub fn debug_mode<H: Host>(host: &mut H) -> Result<bool, Error> {
    if read(host, PMC_ENABLE)? & NV_PMC_ENABLE_PMU_BIT == 0 {
        return Err(Error::Absent);
    }
    let debug = read(host, FUSES)? >> 20 & 1;
    host.note(note::PMU_DEBUG, debug);
    Ok(debug != 0)
}
