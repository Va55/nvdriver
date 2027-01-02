// SPDX-License-Identifier: MIT
//
// GP107 protected-memory image layout reference: Linux v6.8 Nouveau
// nvkm/subdev/acr/gp102.c, nvkm/subdev/acr/lsfw.c,
// nvkm/engine/gr/gm200.c, and nvkm/engine/sec2/gp102.c.
// Copyright 2015 Red Hat Inc.
// Copyright 2019 Red Hat Inc.
// Copyright (c) 2017, NVIDIA CORPORATION. All rights reserved.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included
// in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL
// THE COPYRIGHT HOLDER(S) OR AUTHOR(S) BE LIABLE FOR ANY CLAIM, DAMAGES OR
// OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE,
// ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR
// OTHER DEALINGS IN THE SOFTWARE.

use super::lsf_entry::{align, BootstrapOwner, Entry, Loader, Placement, Policy, Segments};
use super::lsf_image::Signature;
use super::pmu_ls_start::ARGUMENT_BYTES;
use super::wpr_blob::{
    dmem_bytes, signed, BOOT_DESCRIPTOR_BYTES, FALCON_FECS, FALCON_GPCCS, FALCON_NVDEC, FALCON_PMU,
    FALCON_SEC2, LSB_HEADER_BYTES, WPR_HEADER_BYTES,
};
use crate::le;

const FIRST_LSB: u32 = 0x300;
const FALCON_DPU: u32 = 1;
const WPR_ALIGNMENT: u32 = 0x4_0000;
const SEC2_EMEM_ARGUMENT: u32 = 0x100_0000;
const SEC2_UCODE_DMA: u32 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Firmware,
    Placement,
    Output,
}

#[derive(Clone, Copy)]
pub struct GraphicsFirmware<'a> {
    pub bootloader: &'a [u8],
    pub instructions: &'a [u8],
    pub data: &'a [u8],
    pub signature: &'a [u8],
}

#[derive(Clone, Copy)]
pub struct Sec2Firmware<'a> {
    pub descriptor: &'a [u8],
    pub image: &'a [u8],
    pub signature: &'a [u8],
}

/// The Falcon 0 records selected from the GP107 PMU firmware pack.
#[derive(Clone, Copy)]
pub struct PmuFirmware<'a> {
    pub layout: &'a [u8],
    pub image: &'a [u8],
    pub signature: &'a [u8],
}

/// The version-matched controllers and their Falcon HWCFG register values.
#[derive(Clone, Copy)]
pub struct PmuWprClients<'a> {
    pub pmu: PmuFirmware<'a>,
    pub sec2: Sec2Firmware<'a>,
    pub pmu_hwcfg: u32,
    pub sec2_hwcfg: u32,
}

/// Signed DPU (display microcontroller) client paired with its Falcon HWCFG value.
#[derive(Clone, Copy)]
pub struct DpuWprClient<'a> {
    pub firmware: PmuFirmware<'a>,
    pub hwcfg: u32,
}

/// Additional signed clients used with NVIDIA's GP107/GP102 PMU ACR task.
///
/// Displayless GPUs (such as Tesla P40) retain NVDEC while setting `dpu: None`.
pub struct AuxiliaryWprClients<'a> {
    pub dpu: Option<DpuWprClient<'a>>,
    pub nvdec_segments: &'a [u8],
    pub nvdec_image: &'a [u8],
    pub nvdec_signature: &'a [u8],
}

struct Client<'a> {
    signature: Signature<'a>,
    loader: Loader,
    parts: [(usize, &'a [u8]); 3],
    image_bytes: u32,
}

#[derive(Clone, Copy)]
struct Bootstrap {
    lazy: bool,
    dma_context: u32,
    arguments: Option<u32>,
}

const GRAPHICS_BOOT: Bootstrap = Bootstrap {
    lazy: true,
    dma_context: 0,
    arguments: None,
};

const AUXILIARY_POLICY: Policy = Policy {
    bootstrap_owner: BootstrapOwner::Seven,
    falcon_3a2: true,
    owner_513: false,
};

fn aligned(value: u32, alignment: u32) -> Result<u32, Error> {
    align(value, alignment).map_err(|_| Error::Placement)
}

fn word(input: &[u8], offset: usize) -> Result<u32, Error> {
    le::get::u32(input, offset).ok_or(Error::Firmware)
}

#[derive(Clone, Copy)]
struct SignatureModes(u8);

impl SignatureModes {
    const PROD: u8 = 1 << 0;
    const DEBUG: u8 = 1 << 1;
    const BOTH: Self = Self(Self::PROD | Self::DEBUG);

    fn from_signature(sig: &Signature<'_>) -> Self {
        let mut bits = 0u8;
        if signed(sig, false) {
            bits |= Self::PROD;
        }
        if signed(sig, true) {
            bits |= Self::DEBUG;
        }
        Self(bits)
    }

    fn intersect(self, other: Self) -> Result<Self, Error> {
        let common = self.0 & other.0;
        if common == 0 {
            return Err(Error::Firmware);
        }
        Ok(Self(common))
    }
}

fn signed_for(signature: &[u8], id: u32) -> Result<Signature<'_>, Error> {
    let parsed = Signature::parse(signature).map_err(|_| Error::Firmware)?;
    // stock divergence SD-3844c: caller-mode-agnostic preflight requires a common production or debug key across all selected clients; ACR enforces the GPU's fuse mode.
    if parsed.falcon_id() != id
        || parsed.supports_versioning() == 0
        || SignatureModes::from_signature(&parsed).0 == 0
    {
        return Err(Error::Firmware);
    }
    Ok(parsed)
}

#[inline(always)]
fn graphics(input: GraphicsFirmware<'_>, id: u32) -> Result<Client<'_>, Error> {
    let (descriptor, bootloader) =
        super::gp100_acr::graphics_bootloader(input.bootloader).map_err(|_| Error::Firmware)?;
    let bootloader_size = aligned(word(descriptor, 12)?, 256)?;
    if input.instructions.is_empty() || input.data.is_empty() {
        return Err(Error::Firmware);
    }
    let bootloader_imem_offset = word(descriptor, 0)?
        .checked_mul(256)
        .ok_or(Error::Firmware)?;
    let code_size = aligned(
        u32::try_from(input.instructions.len()).map_err(|_| Error::Firmware)?,
        256,
    )?;
    let data_size = aligned(
        u32::try_from(input.data.len()).map_err(|_| Error::Firmware)?,
        256,
    )?;
    let app_size = code_size.checked_add(data_size).ok_or(Error::Firmware)?;
    Ok(Client {
        signature: signed_for(input.signature, id)?,
        loader: Loader {
            bootloader_size,
            bootloader_imem_offset,
            app_start: bootloader_size,
            app_size,
            app_entry: 0,
            code_offset: 0,
            code_size,
            data_offset: code_size,
            data_size,
        },
        parts: [
            (0, bootloader),
            (bootloader_size as usize, input.instructions),
            (
                bootloader_size
                    .checked_add(code_size)
                    .ok_or(Error::Firmware)? as usize,
                input.data,
            ),
        ],
        image_bytes: bootloader_size
            .checked_add(app_size)
            .ok_or(Error::Firmware)?,
    })
}

#[inline(always)]
fn sec2(input: Sec2Firmware<'_>) -> Result<Client<'_>, Error> {
    let desc = input.descriptor;
    if desc.len() != word(desc, 0)? as usize || word(desc, 80)? != 0 {
        return Err(Error::Firmware);
    }
    let raw_app_size = word(desc, 100)?;
    let loader = Loader {
        bootloader_size: aligned(word(desc, 84)?, 256)?,
        bootloader_imem_offset: word(desc, 88)?,
        app_start: word(desc, 96)?,
        app_size: aligned(raw_app_size, 256)?,
        app_entry: word(desc, 108)?,
        code_offset: word(desc, 116)?,
        code_size: word(desc, 120)?,
        data_offset: word(desc, 124)?,
        data_size: word(desc, 128)?,
    };
    let image_bytes = validate_loader(loader, raw_app_size, input.image.len(), false)?;
    Ok(Client {
        signature: signed_for(input.signature, FALCON_SEC2)?,
        loader,
        parts: [(0, input.image), (0, &[]), (0, &[])],
        image_bytes,
    })
}

fn next_entry(cursor: u32, bytes: u32) -> Result<u32, Error> {
    Placement::calculate(cursor, bytes, None)
        .map(|placement| placement.next_offset)
        .map_err(|_| Error::Placement)
}

#[inline(never)]
fn write_entry_placement(
    client: &Client<'_>,
    cursor: u32,
    index: usize,
    wpr_address: u64,
    output: &mut [u8],
    boot: Bootstrap,
    standalone_bounds: bool,
) -> Result<Placement, Error> {
    let mut entry = Entry::from_loader(
        client.signature,
        client.loader,
        client.image_bytes,
        Policy {
            bootstrap_owner: BootstrapOwner::Seven,
            falcon_3a2: boot.lazy,
            owner_513: false,
        },
    );
    let placement = entry.place(cursor).map_err(|_| Error::Placement)?;
    if standalone_bounds {
        check_wpr_alignment(wpr_address)?;
        if placement.lsb_offset < FIRST_LSB {
            return Err(Error::Placement);
        }
        check_wpr_address_range(wpr_address, placement.next_offset)?;
    }
    let header_start = index.checked_mul(WPR_HEADER_BYTES).ok_or(Error::Output)?;
    let header_end = header_start
        .checked_add(WPR_HEADER_BYTES)
        .ok_or(Error::Output)?;
    let lsb = placement.lsb_offset as usize;
    // Reserve room after this header for the WPR table terminator entry (u32::MAX at header_end).
    let table_end = header_end
        .checked_add(WPR_HEADER_BYTES)
        .ok_or(Error::Output)?;
    if table_end > FIRST_LSB as usize
        || table_end > lsb
        || placement.next_offset as usize > output.len()
    {
        return Err(Error::Output);
    }
    let boot_start = placement.bootloader_data_offset as usize;
    let image_start = placement.image_offset as usize;
    let image_end = image_start
        .checked_add(client.image_bytes as usize)
        .ok_or(Error::Placement)?;
    // Half-open [image_start, image_end) must end at or before boot_start so image bytes
    // and zero padding stay strictly disjoint from [boot_start, boot_start + BOOT_DESCRIPTOR_BYTES).
    if image_end > boot_start {
        return Err(Error::Placement);
    }
    let mut prev_end = image_start;
    for (rel_offset, part) in client.parts {
        if part.is_empty() {
            continue;
        }
        let start = image_start
            .checked_add(rel_offset)
            .ok_or(Error::Placement)?;
        let end = start.checked_add(part.len()).ok_or(Error::Placement)?;
        if start < prev_end || end > image_end {
            return Err(Error::Placement);
        }
        prev_end = end;
    }
    let (headers, records) = output.split_at_mut(lsb);
    entry
        .write_headers(
            &mut headers[header_start..header_end],
            &mut records[..LSB_HEADER_BYTES],
            true,
        )
        .map_err(|_| Error::Output)?;
    entry
        .write_boot_descriptor(
            wpr_address,
            boot.dma_context,
            boot.arguments,
            &mut output[boot_start..boot_start + BOOT_DESCRIPTOR_BYTES],
        )
        .map_err(|_| Error::Placement)?;
    let mut zero_from = image_start;
    for (rel_offset, part) in client.parts {
        if part.is_empty() {
            continue;
        }
        let start = image_start + rel_offset;
        let end = start + part.len();
        if start > zero_from {
            le::idx::zero(&mut output[zero_from..start]);
        }
        le::idx::copy(&mut output[start..end], part);
        zero_from = end;
    }
    if zero_from < image_end {
        le::idx::zero(&mut output[zero_from..image_end]);
    }
    Ok(placement)
}

#[inline(never)]
fn write_entry(
    client: &Client<'_>,
    cursor: u32,
    index: usize,
    wpr_address: u64,
    output: &mut [u8],
    boot: Bootstrap,
) -> Result<u32, Error> {
    Ok(write_entry_placement(client, cursor, index, wpr_address, output, boot, false)?.next_offset)
}

// Keep the descriptor parser and each serialization in a separate frame:
// the kernel target cannot use aggregate stack copies via memcpy.
impl Client<'_> {
    #[inline(always)]
    fn inspection(&self) -> (u32, SignatureModes) {
        (
            self.image_bytes,
            SignatureModes::from_signature(&self.signature),
        )
    }
}

#[inline(never)]
fn inspect_graphics(input: GraphicsFirmware<'_>, id: u32) -> Result<(u32, SignatureModes), Error> {
    Ok(graphics(input, id)?.inspection())
}
#[inline(always)]
fn validate_dpu(dpu: DpuWprClient<'_>) -> Result<(Client<'_>, u32), Error> {
    validate_monolithic(dpu.firmware, FALCON_DPU, None, 0x294, dpu.hwcfg, 0x20)
}
#[inline(never)]
fn inspect_dpu(dpu: DpuWprClient<'_>) -> Result<(u32, SignatureModes), Error> {
    Ok(validate_dpu(dpu)?.0.inspection())
}
#[inline(always)]
fn validate_pmu(firmware: PmuFirmware<'_>, hwcfg: u32) -> Result<(Client<'_>, u32), Error> {
    validate_monolithic(
        firmware,
        FALCON_PMU,
        Some(2),
        0x3ac,
        hwcfg,
        ARGUMENT_BYTES as u32,
    )
}

#[inline(never)]
fn inspect_pmu(firmware: PmuFirmware<'_>, hwcfg: u32) -> Result<(u32, SignatureModes), Error> {
    Ok(validate_pmu(firmware, hwcfg)?.0.inspection())
}
#[inline(never)]
fn write_graphics(
    input: GraphicsFirmware<'_>,
    id: u32,
    cursor: u32,
    index: usize,
    wpr_address: u64,
    output: &mut [u8],
) -> Result<u32, Error> {
    write_entry(
        &graphics(input, id)?,
        cursor,
        index,
        wpr_address,
        output,
        GRAPHICS_BOOT,
    )
}
fn check_arguments_offset(offset: u32, data_size: u32) -> Result<u32, Error> {
    (offset >= data_size)
        .then_some(offset)
        .ok_or(Error::Placement)
}

fn validate_sec2(input: Sec2Firmware<'_>, arguments: Option<u32>) -> Result<Client<'_>, Error> {
    let client = sec2(input)?;
    if let Some(offset) = arguments {
        check_arguments_offset(offset, client.loader.data_size)?;
    }
    Ok(client)
}

#[inline(never)]
fn write_sec2(
    input: Sec2Firmware<'_>,
    cursor: u32,
    index: usize,
    wpr_address: u64,
    output: &mut [u8],
    boot: Bootstrap,
) -> Result<u32, Error> {
    let client = validate_sec2(input, boot.arguments)?;
    write_entry(&client, cursor, index, wpr_address, output, boot)
}

fn check_wpr_alignment(wpr_address: u64) -> Result<(), Error> {
    if wpr_address & u64::from(WPR_ALIGNMENT - 1) != 0 {
        return Err(Error::Placement);
    }
    Ok(())
}

fn check_wpr_address_range(wpr_address: u64, extent: u32) -> Result<(), Error> {
    wpr_address
        .checked_add(u64::from(extent))
        .ok_or(Error::Placement)?;
    Ok(())
}

fn dmem_arguments(hwcfg: u32, arg_bytes: u32, data_size: u32) -> Result<u32, Error> {
    let offset = dmem_bytes(hwcfg)
        .checked_sub(arg_bytes)
        .ok_or(Error::Placement)?;
    check_arguments_offset(offset, data_size)
}

fn prepare_output(
    next: u32,
    wpr_address: u64,
    output: &mut [u8],
) -> Result<(u32, &mut [u8]), Error> {
    let region = aligned(next, WPR_ALIGNMENT)?;
    check_wpr_address_range(wpr_address, region)?;
    let output = output.get_mut(..region as usize).ok_or(Error::Output)?;
    le::idx::zero(output);
    Ok((region, output))
}

/// Builds the signed 3-client GR-only GP107 shadow image (`[FECS(2), GPCCS(3), SEC2(7)]`)
/// for a caller-provided final WPR address. The returned size is one region; the paired
/// shadow and protected regions each occupy that many bytes. Signature verification belongs
/// to ACR.
///
/// Intentional stock divergence (`docs/STOCK_DIVERGENCES.md`, `SD-3844b`): this minimal
/// pre-PMU bootstrap layout places FECS before GPCCS and boots SEC2 eagerly with the fixed
/// EMEM argument `0x0100_0000` when PMU/NVDEC/DPU are omitted. Full PMU-managed bring-up
/// uses [`compose_with_pmu`] / [`compose_pmu_clients`] (matching stock `_nv043236rm`).
pub fn compose(
    fecs: GraphicsFirmware<'_>,
    gpccs: GraphicsFirmware<'_>,
    controller: Sec2Firmware<'_>,
    wpr_address: u64,
    output: &mut [u8],
) -> Result<u32, Error> {
    check_wpr_alignment(wpr_address)?;
    let (fecs_bytes, fecs_modes) = inspect_graphics(fecs, FALCON_FECS)?;
    let (gpccs_bytes, gpccs_modes) = inspect_graphics(gpccs, FALCON_GPCCS)?;
    let sec2_client = validate_sec2(controller, Some(SEC2_EMEM_ARGUMENT))?;
    let _ = SignatureModes::BOTH
        .intersect(fecs_modes)?
        .intersect(gpccs_modes)?
        .intersect(SignatureModes::from_signature(&sec2_client.signature))?;
    let next = next_entry(FIRST_LSB, fecs_bytes)?;
    let next = next_entry(next, gpccs_bytes)?;
    let next = next_entry(next, sec2_client.image_bytes)?;
    let (region, output) = prepare_output(next, wpr_address, output)?;
    let next = write_graphics(fecs, FALCON_FECS, FIRST_LSB, 0, wpr_address, output)?;
    let next = write_graphics(gpccs, FALCON_GPCCS, next, 1, wpr_address, output)?;
    write_sec2(
        controller,
        next,
        2,
        wpr_address,
        output,
        Bootstrap {
            lazy: false,
            dma_context: SEC2_UCODE_DMA,
            arguments: Some(SEC2_EMEM_ARGUMENT),
        },
    )?;
    le::idx::put_u32(output, 3 * 24, u32::MAX);
    Ok(region)
}

/// Build the GP107 protected layout with graphics and NVIDIA's PMU/SEC2
/// firmware pair, in the order of those clients in NVIDIA's WPR table.
/// Producing this shadow image does not authenticate or start any Falcon.
pub fn compose_with_pmu(
    fecs: GraphicsFirmware<'_>,
    gpccs: GraphicsFirmware<'_>,
    controllers: PmuWprClients<'_>,
    wpr_address: u64,
    output: &mut [u8],
) -> Result<u32, Error> {
    compose_pmu_clients(fecs, gpccs, controllers, None, wpr_address, output)
}

/// Compose the GP107/GP102 WPR client list, including NVDEC and optional DPU.
///
/// Callers select clients for the GPU's production or debug mode. A supplied record
/// with both signature slots empty fails preflight with `Error::Firmware`.
/// Ordering, placement, and header serialization follow stock 580.178.04
/// `OBJLSFM::InitLocked` (`_nv043236rm`, `_nv043182rm`, `_nv003365rm`, implemented in
/// `lsf_entry` and verified by Unicorn execution of `nv-kernel.o_binary` in
/// `tools/check_gpu_wpr_blob_binary.py --gp104` and `src/nvidia/src/gpu/wpr_blob.rs`):
/// - `_nv043236rm` prepends SEC2 (`7`), then PMU (`0`), then every other registered Falcon
///   (`DPU(1)` when a display falcon is registered, `FECS(2)`, `GPCCS(3)`, `NVDEC(4)`).
/// - Every client except PMU carries `lazy_bootstrap = 1` (`interface +0x13` set by
///   `_nv003365rm`, cleared by the PMU constructor) and `bootstrap_owner = 7` (SEC2,
///   `OBJACR+0x37f` set, `+0x388` clear).
/// - With `auxiliary.dpu == Some(_)`, emits the 6-client list
///   `[NVDEC(4), GPCCS(3), FECS(2), DPU(1), PMU(0), SEC2(7)]`.
/// - With `auxiliary.dpu == None` (displayless SKUs without a registered DPU, matching the
///   stock 5-client `[4, 3, 2, 0, 7]` and 4-client `[3, 2, 0, 7]` lists proven by
///   `tools/check_gpu_wpr_blob_binary.py --gp104`), omits DPU without reserving a slot so
///   PMU and SEC2 pack contiguously behind FECS under the same `Entry::place` arithmetic.
pub fn compose_pmu_clients(
    fecs: GraphicsFirmware<'_>,
    gpccs: GraphicsFirmware<'_>,
    controllers: PmuWprClients<'_>,
    auxiliary: Option<&AuxiliaryWprClients<'_>>,
    wpr_address: u64,
    output: &mut [u8],
) -> Result<u32, Error> {
    const SEC2_ARGUMENT_BYTES: u32 = 0x78;
    check_wpr_alignment(wpr_address)?;
    let sec2_client = sec2(controllers.sec2)?;
    if sec2_client.signature.version() != 2 {
        return Err(Error::Firmware);
    }
    let sec2_arguments = dmem_arguments(
        controllers.sec2_hwcfg,
        SEC2_ARGUMENT_BYTES,
        sec2_client.loader.data_size,
    )?;
    let mut common_modes = SignatureModes::from_signature(&sec2_client.signature);
    let (pmu_bytes, pmu_modes) = inspect_pmu(controllers.pmu, controllers.pmu_hwcfg)?;
    common_modes = common_modes.intersect(pmu_modes)?;
    let dpu = auxiliary.and_then(|aux| aux.dpu);
    let (first_graphics, graphics_index, pmu_index) = if let Some(auxiliary) = auxiliary {
        let (_, placement, nvdec_modes) = place_nvdec(auxiliary)?;
        common_modes = common_modes.intersect(nvdec_modes)?;
        (placement.next_offset, 1, if dpu.is_some() { 4 } else { 3 })
    } else {
        (FIRST_LSB, 0, 2)
    };
    let (gpccs_bytes, gpccs_modes) = inspect_graphics(gpccs, FALCON_GPCCS)?;
    common_modes = common_modes.intersect(gpccs_modes)?;
    let (fecs_bytes, fecs_modes) = inspect_graphics(fecs, FALCON_FECS)?;
    common_modes = common_modes.intersect(fecs_modes)?;
    let next = next_entry(first_graphics, gpccs_bytes)?;
    let next = next_entry(next, fecs_bytes)?;
    let next = if let Some(dpu) = dpu {
        let (dpu_bytes, dpu_modes) = inspect_dpu(dpu)?;
        let _ = common_modes.intersect(dpu_modes)?;
        next_entry(next, dpu_bytes)?
    } else {
        next
    };
    let next = next_entry(next, pmu_bytes)?;
    let next = next_entry(next, sec2_client.image_bytes)?;
    let (region, output) = prepare_output(next, wpr_address, output)?;
    if let Some(auxiliary) = auxiliary {
        write_nvdec(auxiliary, output)?;
    }
    let next = write_graphics(
        gpccs,
        FALCON_GPCCS,
        first_graphics,
        graphics_index,
        wpr_address,
        output,
    )?;
    let next = write_graphics(
        fecs,
        FALCON_FECS,
        next,
        graphics_index + 1,
        wpr_address,
        output,
    )?;
    let next = if let Some(dpu) = dpu {
        write_dpu(dpu, next, pmu_index - 1, wpr_address, output)?
    } else {
        next
    };
    let next = write_pmu(
        controllers.pmu,
        next,
        pmu_index,
        wpr_address,
        controllers.pmu_hwcfg,
        output,
    )?;
    write_sec2(
        controllers.sec2,
        next,
        pmu_index + 1,
        wpr_address,
        output,
        Bootstrap {
            lazy: true,
            dma_context: SEC2_UCODE_DMA,
            arguments: Some(sec2_arguments),
        },
    )?;
    let terminator = (pmu_index + 2) * WPR_HEADER_BYTES;
    le::idx::put_u32(output, terminator, u32::MAX);
    Ok(region)
}

#[inline(always)]
fn nvdec_entry<'a>(
    firmware: &AuxiliaryWprClients<'a>,
) -> Result<(Entry<'a>, SignatureModes), Error> {
    let bytes = u32::try_from(firmware.nvdec_image.len()).map_err(|_| Error::Firmware)?;
    // stock divergence SD-3844: reject wrapping segment sums and OOB offsets in WPR preflight.
    let segments =
        Segments::parse_checked(firmware.nvdec_segments, bytes).map_err(|_| Error::Firmware)?;
    let sig = signed_for(firmware.nvdec_signature, FALCON_NVDEC)?;
    let modes = SignatureModes::from_signature(&sig);
    Ok((
        Entry::from_segments(sig, segments, bytes, AUXILIARY_POLICY),
        modes,
    ))
}

fn place_nvdec<'a>(
    firmware: &AuxiliaryWprClients<'a>,
) -> Result<(Entry<'a>, crate::gpu::lsf_entry::Placement, SignatureModes), Error> {
    let (mut entry, modes) = nvdec_entry(firmware)?;
    let placement = entry.place(FIRST_LSB).map_err(|_| Error::Placement)?;
    Ok((entry, placement, modes))
}

#[inline(never)]
fn write_nvdec(firmware: &AuxiliaryWprClients<'_>, output: &mut [u8]) -> Result<(), Error> {
    let (entry, placement, _) = place_nvdec(firmware)?;
    let (table, records) = output.split_at_mut(placement.lsb_offset as usize);
    entry
        .write_headers(
            &mut table[..WPR_HEADER_BYTES],
            &mut records[..LSB_HEADER_BYTES],
            true,
        )
        .map_err(|_| Error::Placement)?;
    let image_start = placement.image_offset as usize;
    let image_end = image_start
        .checked_add(firmware.nvdec_image.len())
        .ok_or(Error::Placement)?;
    let image = output
        .get_mut(image_start..image_end)
        .ok_or(Error::Output)?;
    le::idx::copy(image, firmware.nvdec_image);
    Ok(())
}

#[inline(always)]
fn validate_monolithic(
    firmware: PmuFirmware<'_>,
    falcon_id: u32,
    required_sig_version: Option<u32>,
    layout_len: usize,
    hwcfg: u32,
    arg_bytes: u32,
) -> Result<(Client<'_>, u32), Error> {
    if firmware.layout.len() != layout_len || word(firmware.layout, 8)? != 4 {
        return Err(Error::Firmware);
    }
    let client = monolithic(firmware, falcon_id)?;
    if let Some(version) = required_sig_version {
        if client.signature.version() != version {
            return Err(Error::Firmware);
        }
    }
    let arguments = dmem_arguments(hwcfg, arg_bytes, client.loader.data_size)?;
    Ok((client, arguments))
}

#[inline(never)]
fn write_dpu(
    dpu: DpuWprClient<'_>,
    cursor: u32,
    index: usize,
    wpr: u64,
    output: &mut [u8],
) -> Result<u32, Error> {
    let (client, arguments) = validate_dpu(dpu)?;
    write_entry(
        &client,
        cursor,
        index,
        wpr,
        output,
        Bootstrap {
            lazy: true,
            dma_context: 0,
            arguments: Some(arguments),
        },
    )
}

#[inline(never)]
fn write_pmu_inner(
    firmware: PmuFirmware<'_>,
    cursor: u32,
    index: usize,
    protected_base: u64,
    hwcfg: u32,
    output: &mut [u8],
    standalone_bounds: bool,
) -> Result<Placement, Error> {
    let (client, arguments) = validate_pmu(firmware, hwcfg)?;
    write_entry_placement(
        &client,
        cursor,
        index,
        protected_base,
        output,
        Bootstrap {
            lazy: false,
            dma_context: 0,
            arguments: Some(arguments),
        },
        standalone_bounds,
    )
}

#[inline(never)]
fn write_pmu(
    firmware: PmuFirmware<'_>,
    cursor: u32,
    index: usize,
    wpr: u64,
    hwcfg: u32,
    output: &mut [u8],
) -> Result<u32, Error> {
    write_pmu_inner(firmware, cursor, index, wpr, hwcfg, output, false).map(|p| p.next_offset)
}

/// Serialize a GP107 Falcon 0 record at the caller's WPR table index and
/// placement cursor. The caller provides the protected GPU base and the
/// Falcon configuration word read from PMU register 0x10a108. Other records,
/// the terminator, region allocation and authentication belong to the caller.
pub fn write_pmu_entry(
    firmware: PmuFirmware<'_>,
    cursor: u32,
    index: usize,
    protected_base: u64,
    hwcfg: u32,
    output: &mut [u8],
) -> Result<Placement, Error> {
    write_pmu_inner(firmware, cursor, index, protected_base, hwcfg, output, true)
}

fn validate_loader(
    loader: Loader,
    raw_app_size: u32,
    image_len: usize,
    require_monolithic: bool,
) -> Result<u32, Error> {
    let image_bytes = u32::try_from(image_len).map_err(|_| Error::Firmware)?;
    let app_end = loader
        .app_start
        .checked_add(loader.app_size)
        .ok_or(Error::Firmware)?;
    let code_end = loader
        .code_offset
        .checked_add(loader.code_size)
        .ok_or(Error::Firmware)?;
    let data_end = loader
        .data_offset
        .checked_add(loader.data_size)
        .ok_or(Error::Firmware)?;
    let aligned_mask = if require_monolithic {
        loader.app_start | loader.code_offset | loader.data_offset | image_bytes
    } else {
        loader.app_start | loader.code_offset | loader.data_offset
    };
    if app_end != image_bytes
        || aligned_mask & 255 != 0
        || loader.bootloader_size == 0
        || loader.bootloader_size > loader.app_start
        || loader.code_size == 0
        || (require_monolithic && loader.data_size == 0)
        || code_end > loader.data_offset
        || data_end > raw_app_size
    {
        return Err(Error::Firmware);
    }
    Ok(image_bytes)
}

#[inline(always)]
fn monolithic(firmware: PmuFirmware<'_>, id: u32) -> Result<Client<'_>, Error> {
    let signature = signed_for(firmware.signature, id)?;
    let loader = Loader::parse(firmware.layout).map_err(|_| Error::Firmware)?;
    let image_bytes = validate_loader(loader, loader.app_size, firmware.image.len(), true)?;
    Ok(Client {
        signature,
        loader,
        image_bytes,
        parts: [(0, firmware.image), (0, &[]), (0, &[])],
    })
}

#[cfg(test)]
#[path = "gp107_pmu_wpr_tests.rs"]
mod pmu_tests;
