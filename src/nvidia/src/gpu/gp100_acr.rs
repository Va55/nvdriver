// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! GP100's high-secure ACR firmware for the PMU: the load records of driver 580.178.04 in
//! `gp100.fw`, and linux-firmware's `nvidia/gp100/acr/{bl,ucode_unload}`. Parses both and prepares
//! the images the falcon bootloader loads. `gp100_secure_boot` runs them.
//!
//! Formats: Linux v6.8 Nouveau `include/nvfw/{acr,flcn,fw,hs}.h`, `nvkm/falcon/fw.c`; the load
//! descriptor is `gm200_acr_load_setup`'s (`nvkm/subdev/acr/gm200.c`). `gp106_acr` and `gv11b_fw`
//! read later chips' files: other descriptor versions, and only the `0x10de` container.

use crate::le::{get, idx};
use core::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// A file is malformed, or its parts overlap.
    Firmware,
    /// A video memory or virtual address does not fit the descriptor.
    Placement,
    /// The output is not [`AcrFirmware::image_size`] long.
    Output,
}

/// `nvfw_bin_hdr.bin_magic` of the first firmware NVIDIA released for Nouveau, which GP100's files
/// are part of. Its high-secure header holds the patch location and signature index themselves
/// instead of their file offsets (`nvkm_falcon_fw_ctor_hs`), and nothing checks its version or size.
const EARLY_RELEASE_MAGIC: u32 = 0x3b1d_14f0;
const MAGIC: u32 = 0x10de;
const SIGNATURE_BYTES: usize = 16;
/// The ACR wants the start and the size of the region on this boundary, as Nouveau reserves it
/// (`ALIGN(size, 0x40000)`).
pub const REGION_ALIGN: u32 = 0x4_0000;

/// Words of `struct flcn_bl_dmem_desc_v1`, the bootloader's data.
pub const BOOT_DESCRIPTOR_WORDS: usize = 19;
/// `argc` and `argv` of `struct flcn_bl_dmem_desc_v2`, both 0, which follow for the 580 load image.
pub const BOOT_ARGUMENT_WORDS: usize = 2;
/// Bytes of the version-1 `struct flcn_acr_desc_v1` at the start of the 580 ACR's data.
const DESCRIPTOR_V1_BYTES: usize = 0x278;
/// `FALCON_DMAIDX_VIRT`: the bootloader reads through the bound instance block.
const DMAIDX_VIRT: u32 = 1;

struct Container<'a> {
    header: &'a [u8],
    image: &'a [u8],
    early_release: bool,
}

fn word(data: &[u8], offset: usize) -> Result<u32, Error> {
    get::u32(data, offset).ok_or(Error::Firmware)
}

fn slice(data: &[u8], at: u32, size: u32) -> Result<&[u8], Error> {
    let end = at.checked_add(size).ok_or(Error::Firmware)?;
    data.get(at as usize..end as usize).ok_or(Error::Firmware)
}

fn overlap(a: &Range<u32>, b: &Range<u32>) -> bool {
    a.start < b.end && b.start < a.end
}

fn container(data: &[u8], header_len: u32) -> Result<Container<'_>, Error> {
    let early_release = match word(data, 0)? {
        EARLY_RELEASE_MAGIC => true,
        MAGIC if word(data, 4)? == 1 && word(data, 8)? as usize == data.len() => false,
        _ => return Err(Error::Firmware),
    };
    let (header_at, image_at, image_len) = (word(data, 12)?, word(data, 16)?, word(data, 20)?);
    let header = slice(data, header_at, header_len)?;
    let image = slice(data, image_at, image_len)?;
    // Both ends are inside `data`, so neither sum wraps.
    let header_span = header_at..header_at + header_len;
    if overlap(&header_span, &(image_at..image_at + image_len)) {
        return Err(Error::Firmware);
    }
    Ok(Container {
        header,
        image,
        early_release,
    })
}

/// Pascal graphics bootloaders carry a 24-byte `nvfw_bin_hdr` and a 24-byte `nvfw_bl_desc`.
/// Real `linux-firmware` `gp102`/`gp107` `fecs_bl.bin` and `gpccs_bl.bin` use the early-release
/// (`0x3b1d14f0`) container with word 2 (`bin_size`) = 0; versioned (`0x10de`) containers are
/// also accepted by `container`.
pub(super) fn graphics_bootloader(data: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    let boot = container(data, 24)?;
    if word(data, 12)? < 24 || word(data, 16)? < 24 {
        return Err(Error::Firmware);
    }
    let code = segment(boot.header, 8, boot.image)?;
    Ok((
        boot.header,
        slice(boot.image, code.start, code.end - code.start)?,
    ))
}

/// A non-empty part of `image`, from its offset and length at `field` of `header`.
fn segment(header: &[u8], field: usize, image: &[u8]) -> Result<Range<u32>, Error> {
    let start = word(header, field)?;
    let length = word(header, field + 4)?;
    if slice(image, start, length)?.is_empty() {
        return Err(Error::Firmware);
    }
    Ok(start..start + length)
}

/// The ACR's load image as `gp100.fw` holds it: the decoded records, whose layout record is a
/// `struct nvfw_hs_load_header`.
pub struct LoadRecords<'a> {
    pub image: &'a [u8],
    pub layout: &'a [u8],
    pub production: &'a [u8],
    pub debug: &'a [u8],
    pub patch_location: &'a [u8],
    pub signature_index: &'a [u8],
}

/// One high-secure image with the bootloader that loads it.
pub struct AcrFirmware<'a> {
    pub bootloader: &'a [u8],
    /// Where the bootloader starts in instruction memory.
    pub boot_address: u32,
    /// Zero words that follow the bootloader's data.
    pub boot_arguments: usize,
    non_secure_code: Range<u32>,
    secure_start: u32,
    secure_bytes: u32,
    dmem: Range<u32>,
    image: &'a [u8],
    signature_offset: usize,
    production: &'a [u8],
    debug: &'a [u8],
}

impl<'a> AcrFirmware<'a> {
    #[inline(never)]
    pub fn parse(ucode: &'a [u8], bootloader: &'a [u8]) -> Result<Self, Error> {
        // `struct nvfw_hs_header`: sig_dbg_offset, sig_dbg_size, sig_prod_offset, sig_prod_size,
        // patch_loc, patch_sig, hdr_offset, hdr_size.
        let Container {
            header,
            image,
            early_release,
        } = container(ucode, 32)?;
        // `struct nvfw_hs_load_header`: non_sec_code_off and _size, data_dma_base, data_size,
        // num_apps, then the offset and size of each app.
        let load = slice(ucode, word(header, 24)?, word(header, 28)?)?;
        if word(header, 4)? as usize != SIGNATURE_BYTES
            || word(header, 12)? as usize != SIGNATURE_BYTES
        {
            return Err(Error::Firmware);
        }
        let patch = |field| {
            let value = word(header, field)?;
            if early_release {
                Ok(value)
            } else {
                word(ucode, value as usize)
            }
        };
        let signature_index = patch(20)?;
        let signature = |field| {
            let base = word(header, field)?.checked_add(signature_index);
            slice(ucode, base.ok_or(Error::Firmware)?, SIGNATURE_BYTES as u32)
        };
        Self::assemble(
            bootloader,
            image,
            load,
            patch(16)?,
            signature(8)?,
            signature(0)?,
        )
    }

    /// The load image of driver 580.178.04, with the bootloader of linux-firmware.
    #[inline(never)]
    pub fn from_records(records: &LoadRecords<'a>, bootloader: &'a [u8]) -> Result<Self, Error> {
        if records.production.len() != SIGNATURE_BYTES
            || records.debug.len() != SIGNATURE_BYTES
            || word(records.signature_index, 0)? != 0
        {
            return Err(Error::Firmware);
        }
        let firmware = Self::assemble(
            bootloader,
            records.image,
            records.layout,
            word(records.patch_location, 0)?,
            records.production,
            records.debug,
        )?;
        Ok(Self {
            boot_arguments: BOOT_ARGUMENT_WORDS,
            ..firmware
        })
    }

    fn assemble(
        bootloader: &'a [u8],
        image: &'a [u8],
        load: &[u8],
        signature_offset: u32,
        production: &'a [u8],
        debug: &'a [u8],
    ) -> Result<Self, Error> {
        // `struct nvfw_bl_desc`: start_tag, dmem_load_off, code_off, code_size.
        let boot = container(bootloader, 24)?;
        let code = segment(boot.header, 8, boot.image)?;
        let bootloader = slice(boot.image, code.start, code.end - code.start)?;
        let boot_address = word(boot.header, 0)?.checked_mul(256);
        if word(load, 16)? != 1 {
            return Err(Error::Firmware);
        }
        let non_secure_code = segment(load, 0, image)?;
        // `data_dma_base` counts in 256-byte units.
        let dmem = segment(load, 8, image)?;
        if !dmem.start.is_multiple_of(256) {
            return Err(Error::Firmware);
        }
        let signature_end = signature_offset.checked_add(SIGNATURE_BYTES as u32);
        if signature_offset < dmem.start || signature_end.is_none_or(|end| end > dmem.end) {
            return Err(Error::Firmware);
        }
        // The bootloader loads the secure code from the next 256-byte boundary.
        let secure_code = segment(load, 20, image)?;
        let secure_start = secure_code.start.checked_next_multiple_of(256);
        let secure_start = secure_start.ok_or(Error::Firmware)?;
        let secure_bytes = secure_code.end - secure_code.start;
        slice(image, secure_start, secure_bytes)?;
        let secure = secure_start..secure_start + secure_bytes;
        if overlap(&non_secure_code, &dmem)
            || overlap(&non_secure_code, &secure)
            || overlap(&dmem, &secure)
        {
            return Err(Error::Firmware);
        }
        Ok(Self {
            bootloader,
            boot_address: boot_address.ok_or(Error::Firmware)?,
            boot_arguments: 0,
            non_secure_code,
            secure_start,
            secure_bytes,
            dmem,
            image,
            signature_offset: signature_offset as usize,
            production,
            debug,
        })
    }

    pub fn image_size(&self) -> usize {
        self.image.len()
    }

    /// The 580 ACR's *load* image, which protects `wpr..wpr + bytes` and leaves the falcons in it to
    /// the PMU's firmware. Its version-1 `struct flcn_acr_desc_v1` also names the unprotected copy
    /// at `shadow`, which lies directly below the region.
    #[inline(never)]
    pub fn load_image_with_shadow(
        &self,
        shadow: u64,
        wpr: u64,
        bytes: u32,
        debug_device: bool,
        output: &mut [u8],
    ) -> Result<(), Error> {
        let end = wpr.checked_add(u64::from(bytes));
        let end = end.and_then(|end| u32::try_from(end >> 8).ok());
        let aligned = (shadow | wpr | u64::from(bytes)).is_multiple_of(u64::from(REGION_ALIGN));
        let adjacent = shadow.checked_add(u64::from(bytes)) == Some(wpr);
        let Some(end) = end.filter(|_| bytes != 0 && aligned && adjacent) else {
            return Err(Error::Placement);
        };
        let descriptor = self.dmem.start as usize;
        // The signature lies in the data as well, behind the descriptor.
        if descriptor + DESCRIPTOR_V1_BYTES > self.signature_offset {
            return Err(Error::Firmware);
        }
        self.unload_image(debug_device, output)?;
        // Behind `reserved_dmem` and the four `signatures`.
        for (field, value) in [
            (0x210, 1),                    // wpr_region_id
            (0x21c, 2),                    // regions.no_regions
            (0x220, (wpr >> 8) as u32),    // region_props[0]: start_addr
            (0x224, end),                  // end_addr
            (0x228, 1),                    // region_id
            (0x22c, 0xc),                  // read_mask
            (0x230, 0xc),                  // write_mask
            (0x234, 0x2),                  // client_mask
            (0x238, (shadow >> 8) as u32), // shadow_mem_start_addr
        ] {
            idx::put_u32(output, descriptor + field, value);
        }
        Ok(())
    }

    /// The payload with its signature and nothing else: the *unload* image, which releases the
    /// region.
    #[inline(never)]
    pub fn unload_image(&self, debug_device: bool, output: &mut [u8]) -> Result<(), Error> {
        if output.len() != self.image.len() {
            return Err(Error::Output);
        }
        idx::copy(output, self.image);
        let signature = if debug_device {
            self.debug
        } else {
            self.production
        };
        idx::copy(&mut output[self.signature_offset..], signature);
        Ok(())
    }

    /// The bootloader's data for an image at `address` of the PMU's bound address space.
    pub fn boot_descriptor(
        &self,
        address: u64,
        descriptor: &mut [u32; BOOT_DESCRIPTOR_WORDS],
    ) -> Result<(), Error> {
        let end = address.checked_add(self.image.len() as u64);
        if end.is_none() || !address.is_multiple_of(256) {
            return Err(Error::Placement);
        }
        let data = address + u64::from(self.dmem.start);
        // `struct flcn_bl_dmem_desc_v1`: two unused 16-byte fields, ctx_dma, code_dma_base,
        // non_sec_code_off and _size, sec_code_off and _size, code_entry_point, data_dma_base,
        // data_size.
        *descriptor = [
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            DMAIDX_VIRT,
            address as u32,
            (address >> 32) as u32,
            self.non_secure_code.start,
            self.non_secure_code.end - self.non_secure_code.start,
            self.secure_start,
            self.secure_bytes,
            0,
            data as u32,
            (data >> 32) as u32,
            self.dmem.end - self.dmem.start,
        ];
        Ok(())
    }
}

#[cfg(test)]
#[path = "gp100_acr_tests.rs"]
pub(super) mod tests;
