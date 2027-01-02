// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! What a start looks at before it changes the card: no region may be protected, and nobody may use
//! PFIFO. The bounds of the regions are behind a selector, which is written for that and put back.
use super::{note, read, Error, Host, RegisterIo};
use crate::{
    fifo::load::BAR1_USERD_BASE,
    gpu::{
        acr_wpr_region::INDEXED_REGISTER as WPR_INFO, gv100_ce_scrub::REG_PFIFO_ENG_RUNLIST_BASE,
        legacy_hal::mmu_v1::NV_PTOP_DEVICE_INFO_BASE,
    },
    mmu::{
        bar1_setup::{BAR1_BLOCK, BAR1_BLOCK_ENABLE},
        engine_discovery::Chains,
    },
};

/// One register for each runlist, 8 bytes apart: entries in 15:0, update pending in bit 20.
const RUNLIST_STATUS: u32 = REG_PFIFO_ENG_RUNLIST_BASE as u32;
const RUNLIST_BUSY: u32 = 0x0010_ffff;
const BAR1_USERD_ENABLE: u32 = 1 << 28;

/// Start and limit of one region. Its last 128 KiB follow the limit.
pub type Bounds = (u64, u64);

/// The bounds of regions 1 and 2 as the MMU has them, also of a released region, which
/// `acr_wpr_region::read_region` hides.
#[inline(never)]
pub fn regions<R: RegisterIo>(io: &mut R) -> Result<[Bounds; 2], Error> {
    let index = read(io, WPR_INFO)? & 0xf;
    let mut bound = |select| -> Result<u64, Error> {
        io.write32(WPR_INFO, select)?;
        Ok(u64::from(read(io, WPR_INFO)? & 0xffff_ff00) << 8)
    };
    let bounds: Result<_, Error> = (|| Ok([(bound(2)?, bound(3)?), (bound(4)?, bound(5)?)]))();
    let restored = io.write32(WPR_INFO, index);
    let bounds = bounds?;
    restored?;
    Ok(bounds)
}

pub fn protects((start, limit): Bounds) -> bool {
    limit >= start && (start, limit) != (0, 0)
}

/// What the device table says of the engines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Devices {
    /// The `NV_PMC_ENABLE` bit of graphics.
    pub graphics: u32,
    /// A bit for each runlist of an engine.
    pub runlists: u32,
}

/// Reads the device table, as Nouveau's `nvkm/subdev/top/gk104.c` decodes it. `Error::Absent` when
/// it names no graphics engine (type 0) with a reset bit, or is cut off.
/// `mmu::kepler_engine_table` refuses the engine types that Kepler does not have.
#[inline(never)]
pub fn devices<R: RegisterIo>(io: &mut R) -> Result<Devices, Error> {
    // `[0; 64]` would be a call of `memset`, which the kernel object must not have.
    let mut words = [core::hint::black_box(0); 64];
    for (register, word) in (NV_PTOP_DEVICE_INFO_BASE..).step_by(4).zip(&mut words) {
        *word = read(io, register)?;
    }
    let (mut graphics, mut runlists) = (None, 0);
    for chain in Chains::new(&words) {
        let chain = chain.map_err(|_| Error::Absent)?;
        let word = chain.enumeration.unwrap_or(0);
        if word & 0x10 != 0 {
            runlists |= 1 << (word >> 21 & 15);
        }
        if chain.device_type == Some(0) && word & 4 != 0 {
            graphics.get_or_insert(1 << (word >> 9 & 31));
        }
    }
    let graphics = graphics.ok_or(Error::Absent)?;
    Ok(Devices { graphics, runlists })
}

/// Refuses a card whose PFIFO is in use; a start resets it, which would cut off whoever uses it.
#[inline(never)]
pub fn check_idle<H: Host>(host: &mut H) -> Result<(), Error> {
    if read(host, BAR1_BLOCK)? & BAR1_BLOCK_ENABLE != 0
        || read(host, BAR1_USERD_BASE)? & BAR1_USERD_ENABLE != 0
    {
        return Err(Error::Busy);
    }
    let Devices { runlists, .. } = devices(host)?;
    for id in (0..16).filter(|id| runlists >> id & 1 != 0) {
        let status = read(host, RUNLIST_STATUS + id * 8)?;
        if status & RUNLIST_BUSY != 0 {
            host.note(note::BUSY_RUNLIST, status);
            return Err(Error::Busy);
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "checks_tests.rs"]
mod tests;
