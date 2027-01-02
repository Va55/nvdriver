// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! The video memory of one start: where everything lies, the PMU's page tables, and the writes.
use super::{read, Error, RegisterIo};
use crate::{
    gpu::{
        gp100_acr::{AcrFirmware, REGION_ALIGN},
        gp106_upload::Bus,
        legacy_hal::chip::ChipId,
        pmu_level::PRAMIN,
        pmu_ls_start::SURFACE_ADDRESS_OFFSET,
        pmu_surface_size::GV100_SUPER_SURFACE_BYTES,
    },
    le::idx,
    mmu::{
        bar2_setup::{directory_pointer, entry_offset},
        pramin::{Window, WINDOW as PRAMIN_WINDOW},
        ramin,
        v2_map::{encode_v2_pte, VA_LIMIT},
        vram::legacy_vram_window,
    },
};

const PAGE: u64 = 0x1000;
/// Size of the region: FECS, GPCCS and the PMU's firmware.
pub const REGION_BYTES: u32 = 0x10_0000;
/// Room for the larger ACR image, and where the PMU sees it.
pub const CODE_BYTES: usize = 0x1_0000;
pub const CODE_VA: u64 = 0x1_0000;
/// The memory the PMU's firmware shares with the driver, as large as on GV100, and where the PMU
/// sees it.
pub const SURFACE_BYTES: u64 = GV100_SUPER_SURFACE_BYTES.next_multiple_of(PAGE);
pub const SURFACE_VA: u64 = 0x400_0000;
/// The instance block, one page for each of the four directory levels, the page table of the code,
/// and the two of the surface.
pub const TABLE_BYTES: usize = 8 * PAGE as usize;
const CODE_TABLE: u64 = 5;
const SURFACE_TABLE: u64 = 6;
/// What one page table maps.
const TABLE_SPAN: u64 = 512 * PAGE;
pub const MMU_BUFFER_BYTES: u64 = 0x2_0000;
/// Distance of the copy of the region from the end of video memory.
const BELOW_TOP: u64 = 32 << 20;

/// Where the parts of one start lie, one behind the other: an unprotected copy of the region, the
/// region, the ACR's code, its instance block and page tables, the MMU's two debug buffers and the
/// surface of the PMU's firmware. All of it is in the top guard of [`legacy_vram_window`], which
/// the legacy runtime leaves out of its allocator. Only [`Layout::new`] makes one, so nothing is
/// written where clients have their memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    shadow: u64,
}

impl Layout {
    /// `vram_bytes` is the size the allocator was set up with, `retired_pages` the addresses of the
    /// pages the InfoROM lists. `None` when the guard of that size is too small, so that the
    /// allocator would hand out pages of the region: below 640 MiB, and at the 6 GiB that a memory
    /// limit can leave. Also `None` when a retired page is in the layout, which has no other place.
    pub fn new(vram_bytes: u64, retired_pages: &[u64]) -> Option<Self> {
        let below = vram_bytes.checked_sub(BELOW_TOP)?;
        let shadow = below - below % u64::from(REGION_ALIGN);
        let (allocator_end, ..) = legacy_vram_window(ChipId::Gp100, vram_bytes);
        let layout = Self { shadow };
        let pages = shadow / PAGE..(layout.surface() + SURFACE_BYTES) / PAGE;
        let used = |page: &u64| pages.contains(&(page / PAGE));
        let fits = shadow >= allocator_end && !retired_pages.iter().any(used);
        fits.then_some(layout)
    }

    /// The unprotected copy, which the ACR wants directly below the region.
    pub fn shadow(self) -> u64 {
        self.shadow
    }

    pub fn wpr(self) -> u64 {
        self.shadow + u64::from(REGION_BYTES)
    }

    pub fn code(self) -> u64 {
        self.wpr() + u64::from(REGION_BYTES)
    }

    pub fn instance(self) -> u64 {
        self.code() + CODE_BYTES as u64
    }

    pub fn mmu_write(self) -> u64 {
        self.instance() + 0x1_0000
    }

    pub fn mmu_read(self) -> u64 {
        self.mmu_write() + MMU_BUFFER_BYTES
    }

    pub fn surface(self) -> u64 {
        self.mmu_read() + MMU_BUFFER_BYTES
    }

    /// The instance block and the tables that map the code at `CODE_VA` and the surface at
    /// `SURFACE_VA`.
    pub fn page_tables(self, output: &mut [u8]) -> Result<(), Error> {
        if output.len() != TABLE_BYTES {
            return Err(Error::Firmware);
        }
        idx::zero(output);
        let page = |index: u64| self.instance() + index * PAGE;
        let root = ramin::RootDescriptor {
            dma_address: page(1),
            aperture: ramin::Aperture::Video,
            volatile: false,
        };
        let format = ramin::BaseFeatures {
            version2: true,
            big_page_64k: true,
        };
        ramin::encode_pdb(Some(root), ramin::Target::Base, false, format)
            .and_then(|words| words.apply_unpublished(output))
            .map_err(|_| Error::Firmware)?;
        idx::put_u64(output, 0x208, VA_LIMIT - 1);
        // Both addresses are low: only the last directory uses more than its first entry. It has
        // pairs, and the second half of a pair names the 4 KiB table.
        for level in 1..4 {
            let entry = level as usize * PAGE as usize;
            idx::put_u64(output, entry, directory_pointer(page(level + 1)));
        }
        for (va, first, address, bytes) in [
            (CODE_VA, CODE_TABLE, self.code(), CODE_BYTES as u64),
            (SURFACE_VA, SURFACE_TABLE, self.surface(), SURFACE_BYTES),
        ] {
            for table in 0..bytes.div_ceil(TABLE_SPAN) {
                let pair = entry_offset(3, va + table * TABLE_SPAN) as usize;
                let entry = 4 * PAGE as usize + pair + 8;
                idx::put_u64(output, entry, directory_pointer(page(first + table)));
            }
            for index in 0..bytes / PAGE {
                let entry = first * PAGE + (va % TABLE_SPAN / PAGE + index) * 8;
                let pte = encode_v2_pte(address + index * PAGE, 0, 0, false, false);
                idx::put_u64(output, entry as usize, pte);
            }
        }
        Ok(())
    }
}

/// An ACR image as it goes to video memory, and the firmware it was made from.
#[derive(Clone, Copy)]
pub struct AcrImage<'a> {
    pub bytes: &'a [u8],
    pub firmware: &'a AcrFirmware<'a>,
}

impl AcrImage<'_> {
    fn check(&self) -> Result<(), Error> {
        let size = self.bytes.len();
        if size == self.firmware.image_size() && size <= CODE_BYTES && size.is_multiple_of(4) {
            Ok(())
        } else {
            Err(Error::Firmware)
        }
    }
}

/// What a start writes and runs. `unload` is there from the start on, so that a teardown allocates
/// nothing.
pub struct Images<'a> {
    /// The region's content, [`REGION_BYTES`] long.
    pub region: &'a [u8],
    /// From [`Layout::page_tables`].
    pub tables: &'a [u8],
    pub load: AcrImage<'a>,
    pub unload: AcrImage<'a>,
}

/// Lends the PRAMIN window out and puts it back, also when a write of it fails. What it was is not
/// kept when that fails: the card is gone then, see [`Host`](super::Host).
fn windowed<R: RegisterIo>(
    io: &mut R,
    run: impl FnOnce(&mut R, &mut Window) -> Result<(), Error>,
) -> Result<(), Error> {
    let previous = read(io, PRAMIN_WINDOW)?;
    // A zero window is the state `Window::new` stands for.
    let result = match io.write32(PRAMIN_WINDOW, 0) {
        Ok(()) => run(io, &mut Window::new()),
        Err(status) => Err(status.into()),
    };
    let restored = io.write32(PRAMIN_WINDOW, previous);
    result.and(restored.map_err(Error::from))
}

/// Writes `words` at `address` of video memory and compares what the memory holds then.
/// `Window::write` does not read back, and takes one slice where this also writes zeros.
#[inline(never)]
fn store<R: RegisterIo>(
    io: &mut R,
    address: u64,
    words: impl Iterator<Item = u32> + Clone,
) -> Result<(), Error> {
    windowed(io, |io, window| {
        for check in [false, true] {
            let mut at = address;
            for word in words.clone() {
                window.set_base(&mut Bus(&mut *io), at & !0xffff)?;
                let register = PRAMIN + (at & 0xffff) as u32;
                if !check {
                    io.write32(register, word)?;
                // Not `read`: memory may hold what a fault word looks like.
                } else if io.read32(register)? != word {
                    return Err(Error::Memory);
                }
                at += 4;
            }
        }
        Ok(())
    })
}

/// Reads `output.len()` bytes of video memory, whole words. Every word is data here, also one that
/// looks like a fault word.
#[inline(never)]
pub fn fetch<R: RegisterIo>(io: &mut R, address: u64, output: &mut [u8]) -> Result<(), Error> {
    windowed(io, |io, window| {
        let mut at = address;
        for word in output.as_chunks_mut::<4>().0 {
            let register = PRAMIN + (at & 0xffff) as u32;
            window.set_base(&mut Bus(&mut *io), at & !0xffff)?;
            idx::put_u32(word, 0, io.read32(register)?);
            at += 4;
        }
        Ok(())
    })
}

pub fn store_zeros<R: RegisterIo>(io: &mut R, address: u64, bytes: u64) -> Result<(), Error> {
    store(io, address, (0..bytes / 4).map(|_| 0))
}

pub fn store_image<R: RegisterIo>(io: &mut R, address: u64, image: &[u8]) -> Result<(), Error> {
    let (words, rest) = image.as_chunks::<4>();
    if words.is_empty() || !rest.is_empty() {
        return Err(Error::Firmware);
    }
    store(io, address, words.iter().map(|word| idx::u32(word, 0)))
}

/// Writes one ACR image where the PMU sees it at `CODE_VA`.
pub fn write_code<R: RegisterIo>(
    io: &mut R,
    layout: Layout,
    image: &AcrImage<'_>,
) -> Result<(), Error> {
    image.check()?;
    store_image(io, layout.code(), image.bytes)
}

/// An empty surface that names itself.
fn write_surface<R: RegisterIo>(io: &mut R, surface: u64) -> Result<(), Error> {
    store_zeros(io, surface, SURFACE_BYTES)?;
    let halves = (0..2).map(|half| (surface >> (32 * half)) as u32);
    store(io, surface + SURFACE_ADDRESS_OFFSET, halves)
}

/// Writes everything a start needs. All sizes are checked before the first write.
#[inline(never)]
pub fn write<R: RegisterIo>(io: &mut R, layout: Layout, images: &Images<'_>) -> Result<(), Error> {
    if images.region.len() != REGION_BYTES as usize || images.tables.len() != TABLE_BYTES {
        return Err(Error::Firmware);
    }
    images.unload.check()?;
    images.load.check()?;
    store_image(io, layout.shadow(), images.region)?;
    write_surface(io, layout.surface())?;
    store_image(io, layout.wpr(), images.region)?;
    write_code(io, layout, &images.load)?;
    store_image(io, layout.instance(), images.tables)?;
    for buffer in [layout.mmu_write(), layout.mmu_read()] {
        store_zeros(io, buffer, MMU_BUFFER_BYTES)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "memory_tests.rs"]
mod tests;
