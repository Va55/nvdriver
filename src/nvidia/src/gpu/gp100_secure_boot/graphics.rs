// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! GR and PFIFO around the ACR's run: their reset, the MMU's debug buffers, and at the end the
//! start of GPCCS and FECS.
use super::{
    answer, mask,
    memory::Layout,
    note, read,
    voltage::{self, Voltage},
    Error, Host,
};
use crate::gpu::{
    gr_golden::FECS_MAILBOX0,
    gv11b_gr::{
        FB_MMU_CTRL, FB_MMU_DEBUG_CTRL, FB_MMU_DEBUG_RD as FB_MMU_READ,
        FB_MMU_DEBUG_WR as FB_MMU_WRITE,
    },
    legacy_hal::pre_gsp_boot::{
        push_fecs_method, start_loaded_gpccs_fecs, valid_legacy_fecs_ctx_size, FALCON_CPUCTL,
        FECS_FALCON_BASE, FECS_METHOD_DISCOVER_IMAGE_SIZE, FECS_METHOD_DISCOVER_PM_IMAGE_SIZE,
        FECS_METHOD_DISCOVER_ZCULL_IMAGE_SIZE, FECS_METHOD_WATCHDOG, FECS_WATCHDOG_TIMEOUT,
        GPCCS_FALCON_BASE, NV_PMC_ENABLE as PMC_ENABLE,
    },
};

const CTRL_BITS: u32 = 0x1800;
/// The size of the debug buffers in `FB_MMU_DEBUG_CTRL`.
const SIZE_BITS: u32 = 0x6_0000;

/// The largest context image that is taken: the 12 MiB that `rmapi_engine` has for the golden one,
/// from `GOLDEN_CTX_VA` to `GOLDEN_ATTRIB_CB_VA`, which it compares with this. The main image of a
/// Tesla P100 has 0xb0f00 bytes with the FECS firmware of 580.178.04 and 0x15c600 with that of
/// linux-firmware.
pub const MAX_IMAGE_BYTES: u32 = 0xc0_0000;

/// Gives these `NV_PMC_ENABLE` bits a value, which has to read back.
fn enable<H: Host>(host: &mut H, bits: u32, value: u32) -> Result<(), Error> {
    mask(host, PMC_ENABLE, bits, value)?;
    if read(host, PMC_ENABLE)? & bits != value {
        return Err(Error::Fault);
    }
    Ok(())
}

/// A reset cycle of the engines with these `NV_PMC_ENABLE` bits.
pub fn cycle<H: Host>(host: &mut H, bits: u32) -> Result<(), Error> {
    for value in [0, bits] {
        enable(host, bits, value)?;
        host.delay_us(2);
    }
    Ok(())
}

/// Puts these engines into reset, which stops FECS and GPCCS.
pub fn reset<H: Host>(host: &mut H, bits: u32) -> Result<(), Error> {
    enable(host, bits, 0)
}

/// The hub MMU's debug buffers, which PGRAPH's setup copies into the GPC MMUs.
const HUB: [u32; 4] = [FB_MMU_CTRL, FB_MMU_DEBUG_CTRL, FB_MMU_WRITE, FB_MMU_READ];
/// From each of these registers to its copy at 0x1fac80, 0x1facc4, 0x1facc8 and 0x1faccc.
/// Nouveau's `gp100_fb_init_unkn` writes the copies on this chip, and does not say who reads them.
/// NVIDIA's driver 580.178.04 writes the same words to both sets of a Tesla P100.
const COPY: u32 = 0xf_a000;
/// The bits that this driver sets; `FB_MMU_CTRL` has status bits too.
const HUB_BITS: [u32; 4] = [CTRL_BITS, SIZE_BITS, u32::MAX, u32::MAX];
/// The same without 0x1fac80, which does not keep every bit: NVIDIA's driver writes 0x208001, and
/// it read as 1 on a running card.
const COPY_BITS: [u32; 4] = [0, SIZE_BITS, u32::MAX, u32::MAX];

/// The words of the registers in `HUB`, and those of their copies. `None` stands for the same
/// words.
#[derive(Clone, Copy, Debug)]
pub struct MmuBuffers {
    hub: [u32; 4],
    copies: Option<[u32; 4]>,
}

fn words<H: Host>(host: &mut H, offset: u32) -> Result<[u32; 4], Error> {
    let mut words = [0; 4];
    for (word, register) in words.iter_mut().zip(HUB) {
        *word = read(host, register + offset)?;
    }
    Ok(words)
}

impl MmuBuffers {
    /// What is set now. The addresses belong to the previous driver.
    pub fn read<H: Host>(host: &mut H) -> Result<Self, Error> {
        Ok(Self {
            hub: words(host, 0)?,
            copies: Some(words(host, COPY)?),
        })
    }

    pub fn of(layout: Layout) -> Self {
        let [write, read] = [layout.mmu_write(), layout.mmu_read()].map(|at| (at >> 8) as u32);
        Self {
            hub: [0x1800, 0x4_0000, write, read],
            copies: None,
        }
    }

    /// Copies that were saved go back also when the first four registers fail. The first error is
    /// returned.
    pub fn write<H: Host>(self, host: &mut H) -> Result<(), Error> {
        let set = write_hub(host, self.hub);
        let copies = match self.copies {
            Some(saved) => saved,
            None => set?,
        };
        let copied = HUB
            .into_iter()
            .zip(copies)
            .try_for_each(|(register, word)| host.write32(register + COPY, word))
            .map_err(Error::from)
            .and_then(|()| kept(host, COPY, copies, COPY_BITS));
        set.and(copied).map(|_| ())
    }
}

/// Returns what the registers read as then.
fn write_hub<H: Host>(host: &mut H, wanted: [u32; 4]) -> Result<[u32; 4], Error> {
    let [control, size, write_at, read_at] = wanted;
    mask(host, FB_MMU_CTRL, CTRL_BITS, control)?;
    host.write32(FB_MMU_WRITE, write_at)?;
    host.write32(FB_MMU_READ, read_at)?;
    mask(host, FB_MMU_DEBUG_CTRL, SIZE_BITS, size)?;
    kept(host, 0, wanted, HUB_BITS)
}

/// Returns what the registers read as when they have these `bits` as wanted.
fn kept<H: Host>(
    host: &mut H,
    offset: u32,
    wanted: [u32; 4],
    bits: [u32; 4],
) -> Result<[u32; 4], Error> {
    let now = words(host, offset)?;
    let mut words = wanted.into_iter().zip(now).zip(bits);
    if words.all(|((wanted, now), bits)| (wanted ^ now) & bits == 0) {
        Ok(now)
    } else {
        Err(Error::Fault)
    }
}

/// Bytes of FECS's context images.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextSizes {
    pub main: u32,
    pub zcull: u32,
    pub pm: u32,
}

/// Starts GPCCS and FECS and asks FECS for the context sizes, like the last part of Nouveau's
/// `gf100_gr_init_ctxctl_ext` (`nvkm/engine/gr/gf100.c`, Linux v6.8, MIT).
///
/// GM107's start in `legacy_hal` ends the same way but keeps the CPU while it waits, and takes a
/// fault word for a dead card. FECS may answer with one while it starts, so the waits are own ones.
/// The PMU's firmware runs meanwhile, so they compare the voltage with the settings `before`.
#[inline(never)]
pub fn start_falcons<H: Host>(host: &mut H, before: &Voltage) -> Result<ContextSizes, Error> {
    host.note(note::FALCONS_STARTED, 1);
    start_loaded_gpccs_fecs(host)?;
    let ready = voltage::wait(host, before, |host| {
        Ok(answer(host, FECS_MAILBOX0)?.filter(|value| value & 1 != 0))
    });
    match ready {
        Ok(value) => host.note(note::FECS_READY, value),
        Err(error) => {
            // A voltage that changed says nothing about the falcons.
            if error == Error::Timeout {
                for (code, register) in (note::FECS_TIMEOUT..).zip([
                    FECS_MAILBOX0,
                    FECS_FALCON_BASE + FALCON_CPUCTL,
                    GPCCS_FALCON_BASE + FALCON_CPUCTL,
                ]) {
                    let value = host.read32(register).unwrap_or(u32::MAX);
                    host.note(code, value);
                }
            }
            return Err(error);
        }
    }
    push_fecs_method(host, FECS_METHOD_WATCHDOG, FECS_WATCHDOG_TIMEOUT)?;
    let mut sizes = [0; 3];
    for ((size, code), method) in sizes.iter_mut().zip(note::CONTEXT_SIZES..).zip([
        FECS_METHOD_DISCOVER_IMAGE_SIZE,
        FECS_METHOD_DISCOVER_ZCULL_IMAGE_SIZE,
        FECS_METHOD_DISCOVER_PM_IMAGE_SIZE,
    ]) {
        push_fecs_method(host, method, 0)?;
        *size = voltage::wait(host, before, |host| {
            Ok(answer(host, FECS_MAILBOX0)?.filter(|value| *value != 0))
        })?;
        host.note(code, *size);
        if !valid_legacy_fecs_ctx_size(*size) || *size > MAX_IMAGE_BYTES {
            return Err(Error::Fault);
        }
    }
    let [main, zcull, pm] = sizes;
    Ok(ContextSizes { main, zcull, pm })
}
