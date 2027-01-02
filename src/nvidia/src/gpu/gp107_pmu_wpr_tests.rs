extern crate std;

use super::{
    compose, compose_pmu_clients, compose_with_pmu, write_pmu_entry, AuxiliaryWprClients,
    DpuWprClient, Error, GraphicsFirmware, PmuFirmware, PmuWprClients, Sec2Firmware,
};
use crate::gpu::firmware_pack::{Pack, Record};
use crate::gpu::firmware_unpack::{unpack, Limits, Workspace};
use std::env;
use std::fs;
use std::path::Path;
#[path = "../../tests/support/gp107_firmware_file.rs"]
mod firmware_file;
use std::vec;
use std::vec::Vec;

const PMU_CURSOR: u32 = 0x56e00;
const PMU_INDEX: usize = 4;
const WPR_BASE: u64 = 0x1_2000_0000;
// Captured from the GP107 PMU when NVIDIA's driver acquired boost.
const HWCFG: u32 = 0x400e_0100;

fn word(slice: &[u8], offset: usize) -> u32 {
    crate::le::idx::u32(slice, offset)
}

fn qword(slice: &[u8], offset: usize) -> u64 {
    crate::le::idx::u64(slice, offset)
}

fn words(slice: &[u8], count: usize) -> impl Iterator<Item = u32> + '_ {
    (0..count).map(|index| word(slice, index * 4))
}

fn decode(record: Record<'_>, workspace: &mut Workspace) -> Vec<u8> {
    let mut result = vec![0; record.header.decoded_size as usize];
    let limits = Limits {
        max_output: 0x49500,
        max_blocks: 2048,
        max_symbols: 1_000_000,
    };
    let decoded = unpack(record.header, record.stored, &mut result, workspace, limits)
        .expect("unpack signed firmware");
    assert_eq!(decoded.bytes(), result.len());
    result
}

fn stock_pack_bytes() -> Vec<u8> {
    let path = env::var_os("GP107_PMU_FIRMWARE_PACK").expect("set GP107_PMU_FIRMWARE_PACK");
    fs::read(path).expect("read NVIDIA GP107 firmware pack")
}

#[test]
#[ignore = "requires the GP107 PMU pack from a local NVIDIA installation"]
fn pmu_entry_installed_stock_pack() {
    let bytes = stock_pack_bytes();
    let pack = Pack::parse(&bytes).expect("parse NVIDIA GP107 PMU pack");
    let mut workspace = Workspace::new();
    let mut decode = |record| decode(record, &mut workspace);
    let layout = decode(pack.tagged(0x1143768, 0x12).unwrap());
    let image = decode(pack.tagged(0x1143768, 0x23).unwrap());
    let signature = decode(pack.descriptor(0x114b120).unwrap());
    let input = PmuFirmware {
        layout: &layout,
        image: &image,
        signature: &signature,
    };

    let mut output = vec![0x5a; 0xd8000];
    let actual = write_pmu_entry(input, PMU_CURSOR, PMU_INDEX, WPR_BASE, HWCFG, &mut output)
        .expect("serialize measured GP107 PMU entry placement");
    assert_eq!(actual.lsb_offset, 0x56e00);
    assert_eq!(actual.image_offset, 0x57000);
    assert_eq!(actual.bootloader_data_offset, 0xa0500);
    assert_eq!(actual.next_offset, 0xa0600);
    assert!(words(&output[24 * PMU_INDEX..], 6).eq([0, 0x56e00, 7, 0, 2, 1]));
    assert!(output[..24 * PMU_INDEX].iter().all(|byte| *byte == 0x5a));
    assert!(output[24 * (PMU_INDEX + 1)..0x56e00]
        .iter()
        .all(|byte| *byte == 0x5a));
    assert_eq!(&output[0x56e00..0x56ec0], &signature);
    assert!(words(&output[0x56ec0..], 12).eq([
        0x57000, 0x31300, 0x18200, 0x100, 0x5e00, 0xa0500, 0x100, 0x100, 0x3880, 0x31300, 0x2a10, 4
    ]));
    assert_eq!(&output[0x57000..0xa0500], &image);
    let boot = &output[0xa0500..0xa0554];
    assert_eq!(word(boot, 0x20), 0);
    assert_eq!(qword(boot, 0x24), WPR_BASE + 0x57100);
    assert_eq!(word(boot, 0x2c), 0);
    assert_eq!(word(boot, 0x30), 0x3880);
    assert_eq!(word(boot, 0x3c), 0);
    assert_eq!(qword(boot, 0x40), WPR_BASE + 0x88300);
    assert_eq!(word(boot, 0x48), 0x2a10);
    assert_eq!(word(boot, 0x4c), 1);
    assert_eq!(word(boot, 0x50), 0xffd0);
    assert!(output[0xa0554..].iter().all(|byte| *byte == 0x5a));

    assert_eq!(
        write_pmu_entry(input, PMU_CURSOR, PMU_INDEX, WPR_BASE, 0, &mut output),
        Err(Error::Placement)
    );
    assert_eq!(
        write_pmu_entry(
            input,
            PMU_CURSOR,
            PMU_INDEX,
            WPR_BASE,
            HWCFG,
            &mut output[..0xa05ff]
        ),
        Err(Error::Output)
    );
    assert_eq!(
        write_pmu_entry(
            input,
            PMU_CURSOR,
            PMU_INDEX,
            WPR_BASE + 1,
            HWCFG,
            &mut output
        ),
        Err(Error::Placement)
    );
}

fn graphics_assets(falcon: &str) -> [Vec<u8>; 4] {
    ["bl", "inst", "data", "sig"].map(|part| {
        let firmware = Path::new("nvidia/gp107/gr").join(std::format!("{falcon}_{part}.bin"));
        firmware_file::read(&firmware)
    })
}

fn graphics(assets: &[Vec<u8>; 4]) -> GraphicsFirmware<'_> {
    GraphicsFirmware {
        bootloader: &assets[0],
        instructions: &assets[1],
        data: &assets[2],
        signature: &assets[3],
    }
}

#[test]
#[ignore = "requires the NVIDIA GP107 PMU/SEC2 pack and installed GPU firmware"]
fn pmu_entry_composes_with_matching_sec2() {
    let bytes = stock_pack_bytes();
    let pack = Pack::parse(&bytes).expect("parse NVIDIA GP107 firmware pack");
    let mut workspace = Workspace::new();
    let mut decode = |record| decode(record, &mut workspace);
    let pmu = [0x114f680, 0x114f698, 0x114b120].map(|id| decode(pack.descriptor(id).unwrap()));
    let sec2 = [0x1153b08, 0x1153af0, 0x1153b20].map(|id| decode(pack.descriptor(id).unwrap()));
    let input = PmuWprClients {
        pmu: PmuFirmware {
            layout: &pmu[0],
            image: &pmu[1],
            signature: &pmu[2],
        },
        sec2: Sec2Firmware {
            descriptor: &sec2[0],
            image: &sec2[1],
            signature: &sec2[2],
        },
        pmu_hwcfg: HWCFG,
        sec2_hwcfg: 0x2042_0100,
    };
    let fecs = graphics_assets("fecs");
    let gpccs = graphics_assets("gpccs");
    let mut shadow = vec![0xcc; 0xc0000];
    assert_eq!(
        compose_with_pmu(
            graphics(&fecs),
            graphics(&gpccs),
            input,
            WPR_BASE,
            &mut shadow
        ),
        Ok(0xc0000)
    );
    assert_eq!(
        [0, 24, 48, 72, 96].map(|off| word(&shadow, off)),
        [3, 2, 0, 7, u32::MAX]
    );
    assert_eq!([36, 60, 84].map(|off| word(&shadow, off)), [1, 0, 1]);
    // NVIDIA's firmware uses different DMA contexts and DMEM argument offsets for the two Falcons.
    for (header, payload, dma, args) in [(48, &pmu[1], 0, 0xffd0), (72, &sec2[1], 6, 0xff88)] {
        let lsb = word(&shadow, header + 4) as usize;
        let image = word(&shadow, lsb + 0xc0) as usize;
        let descriptor = word(&shadow, lsb + 0xd4) as usize;
        assert_eq!(&shadow[image..image + payload.len()], payload);
        assert_eq!(word(&shadow, descriptor + 0x20), dma);
        assert_eq!(word(&shadow, descriptor + 0x4c), 1);
        assert_eq!(word(&shadow, descriptor + 0x50), args);
    }
    let mut mismatched = input;
    mismatched.sec2.signature = &[];
    assert_eq!(
        compose_with_pmu(
            graphics(&fecs),
            graphics(&gpccs),
            mismatched,
            WPR_BASE,
            &mut shadow
        ),
        Err(Error::Firmware)
    );
    assert_eq!(pack.len(), 12);
    {
        let dpu = [0x114c290, 0x114c278, 0x1147a60].map(|id| decode(pack.descriptor(id).unwrap()));
        let nvdec =
            [0x1147190, 0x11471c0, 0x11475f8].map(|id| decode(pack.descriptor(id).unwrap()));
        let auxiliary = AuxiliaryWprClients {
            dpu: Some(DpuWprClient {
                firmware: PmuFirmware {
                    layout: &dpu[0],
                    image: &dpu[1],
                    signature: &dpu[2],
                },
                hwcfg: 0xc000,
            }),
            nvdec_segments: &nvdec[0],
            nvdec_image: &nvdec[1],
            nvdec_signature: &nvdec[2],
        };
        shadow.resize(0x10_0000, 0xcc);
        assert_eq!(
            compose_pmu_clients(
                graphics(&fecs),
                graphics(&gpccs),
                input,
                Some(&auxiliary),
                WPR_BASE,
                &mut shadow,
            ),
            Ok(0x10_0000)
        );
        let assert_layout = |buf: &[u8], expected: &[(u32, u32, u32, u32)]| {
            for (index, &(id, lsb, image, descriptor)) in expected.iter().enumerate() {
                assert_eq!(word(buf, 24 * index), id);
                assert_eq!(word(buf, 24 * index + 4), lsb);
                assert_eq!(word(buf, lsb as usize + 0xc0), image);
                assert_eq!(word(buf, lsb as usize + 0xd4), descriptor);
            }
            assert_eq!(word(buf, expected.len() * 24), u32::MAX);
        };
        // The installed Linux GR images have shorter code sections than the
        // images from NVIDIA's driver. The following Falcon image starts still match.
        assert_layout(
            &shadow,
            &[
                (4, 0x300, 0x1000, 0x38e00),
                (3, 0x39300, 0x3a000, 0x3dc00),
                (2, 0x3dd00, 0x3e000, 0x44600),
                (1, 0x44700, 0x45000, 0x56d00),
                (0, 0x56e00, 0x57000, 0xa0500),
                (7, 0xa0600, 0xa1000, 0xd7100),
            ],
        );
        assert_eq!(&shadow[0x1000..0x39300], &nvdec[1]);
        assert_eq!(&shadow[0x45000..0x56d00], &dpu[1]);
        let boot = &shadow[0x56d00..0x56d54];
        assert_eq!(qword(boot, 0x24), WPR_BASE + 0x45100);
        assert_eq!(qword(boot, 0x40), WPR_BASE + 0x51000);
        assert_eq!(word(boot, 0x50), 0x5fe0);

        // Headless 5-client composition (dpu: None, as on displayless GP102 boards such as
        // Tesla P40 10de:1b38): omits DPU without reserving space, relocating PMU (0) and
        // SEC2 (7) directly after FECS (next = 0x44700).
        let headless_aux = AuxiliaryWprClients {
            dpu: None,
            nvdec_segments: &nvdec[0],
            nvdec_image: &nvdec[1],
            nvdec_signature: &nvdec[2],
        };
        assert_eq!(
            compose_pmu_clients(
                graphics(&fecs),
                graphics(&gpccs),
                input,
                Some(&headless_aux),
                WPR_BASE,
                &mut shadow,
            ),
            Ok(0x10_0000)
        );
        assert_layout(
            &shadow,
            &[
                (4, 0x300, 0x1000, 0x38e00),
                (3, 0x39300, 0x3a000, 0x3dc00),
                (2, 0x3dd00, 0x3e000, 0x44600),
                (0, 0x44700, 0x45000, 0x8e500),
                (7, 0x8e600, 0x8f000, 0xc5100),
            ],
        );
        assert_eq!(&shadow[0x1000..0x39300], &nvdec[1]);
        let pmu_boot = &shadow[0x8e500..0x8e554];
        assert_eq!(word(pmu_boot, 0x20), 0);
        assert_eq!(word(pmu_boot, 0x4c), 1);
        assert_eq!(word(pmu_boot, 0x50), 0xffd0);
        let sec2_boot = &shadow[0xc5100..0xc5154];
        assert_eq!(word(sec2_boot, 0x20), 6);
        assert_eq!(word(sec2_boot, 0x4c), 1);
        assert_eq!(word(sec2_boot, 0x50), 0xff88);
    }
}

#[test]
fn pmu_entry_rejects_truncated_layout() {
    let input = PmuFirmware {
        layout: &[],
        image: &[],
        signature: &[],
    };
    assert_eq!(
        write_pmu_entry(input, PMU_CURSOR, PMU_INDEX, WPR_BASE, HWCFG, &mut []),
        Err(Error::Firmware)
    );
}

fn put_u32(buf: &mut [u8], off: usize, val: u32) {
    crate::le::idx::put_u32(buf, off, val);
}

fn synthetic_signature(falcon_id: u32, version: u32) -> Vec<u8> {
    let mut sig = vec![0u8; 192];
    sig[0] = 1;
    put_u32(&mut sig, 72, falcon_id);
    put_u32(&mut sig, 76, 1);
    put_u32(&mut sig, 80, version);
    sig
}

fn synthetic_graphics(falcon_id: u32, fill: u8) -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut bl = synthetic_bootloader(0x100, 0x100);
    bl[0x40..0x140].fill(fill);
    let inst = vec![fill.wrapping_add(1); 0x100];
    let data = vec![fill.wrapping_add(2); 0x100];
    let sig = synthetic_signature(falcon_id, 1);
    (bl, inst, data, sig)
}

fn synthetic_bootloader(size: u32, extra: usize) -> Vec<u8> {
    let len = 0x40 + size as usize + extra;
    let mut bl = vec![0; len];
    put_u32(&mut bl, 0, 0x10de);
    put_u32(&mut bl, 4, 1);
    put_u32(&mut bl, 8, len as u32);
    put_u32(&mut bl, 12, 0x20);
    put_u32(&mut bl, 16, 0x40);
    put_u32(&mut bl, 20, (len - 0x40) as u32);
    put_u32(&mut bl, 0x20, 1);
    put_u32(&mut bl, 0x2c, size);
    bl
}

fn synthetic_monolithic_layout(total_len: usize, version: u32) -> (Vec<u8>, Vec<u8>) {
    let mut layout = vec![0u8; total_len];
    put_u32(&mut layout, 8, version);
    let shift = if version < 4 { 4 } else { 0 };
    let put = |buf: &mut [u8], off: usize, val: u32| put_u32(buf, off - shift, val);
    put(&mut layout, 0x58, 0x100);
    put(&mut layout, 0x5c, 0x200);
    put(&mut layout, 0x64, 0x100);
    put(&mut layout, 0x68, 0x200);
    put(&mut layout, 0x70, 0);
    put(&mut layout, 0x78, 0);
    put(&mut layout, 0x7c, 0x100);
    put(&mut layout, 0x80, 0x100);
    put(&mut layout, 0x84, 0x100);
    let image = vec![0x5a; 0x300];
    (layout, image)
}

fn synthetic_sec2() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut desc = vec![0u8; 0x90];
    put_u32(&mut desc, 0, 0x90);
    put_u32(&mut desc, 80, 0);
    put_u32(&mut desc, 84, 0x100);
    put_u32(&mut desc, 88, 0x400);
    put_u32(&mut desc, 96, 0x100);
    put_u32(&mut desc, 100, 0x200);
    put_u32(&mut desc, 108, 0);
    put_u32(&mut desc, 116, 0);
    put_u32(&mut desc, 120, 0x100);
    put_u32(&mut desc, 124, 0x100);
    put_u32(&mut desc, 128, 0x100);
    let image = vec![0x77; 0x300];
    let sig = synthetic_signature(7, 2);
    (desc, image, sig)
}

fn synthetic_nvdec() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut seg = vec![0u8; 44];
    put_u32(&mut seg, 0, 0x000); // bl_code_offset
    put_u32(&mut seg, 4, 0x100); // bl_code_size
    put_u32(&mut seg, 8, 0x100); // bl_data_offset
    put_u32(&mut seg, 12, 0x100); // bl_data_size
    put_u32(&mut seg, 16, 1); // count = 1
    put_u32(&mut seg, 20, 0x200); // app0 code offset
    put_u32(&mut seg, 24, 0x100); // app0 code size
    put_u32(&mut seg, 28, 0x300); // app0 data offset
    put_u32(&mut seg, 32, 0x100); // app0 data size
    put_u32(&mut seg, 36, 0x400); // trailing overlay offset (size = 0)
    let image = vec![0xa5; 0x400];
    let sig = synthetic_signature(4, 1);
    (seg, image, sig)
}

#[test]
fn compose_pmu_clients_headless_retains_nvdec_and_omits_dpu() {
    let (fecs_bl, fecs_i, fecs_d, fecs_s) = synthetic_graphics(2, 0x20);
    let (gpccs_bl, gpccs_i, gpccs_d, gpccs_s) = synthetic_graphics(3, 0x30);
    let (pmu_layout, pmu_image) = synthetic_monolithic_layout(0x3ac, 4);
    let pmu_sig = synthetic_signature(0, 2);
    let (sec2_desc, sec2_image, sec2_sig) = synthetic_sec2();
    let (nvdec_seg, nvdec_image, nvdec_sig) = synthetic_nvdec();
    let (dpu_layout, dpu_image) = synthetic_monolithic_layout(0x294, 4);
    let dpu_sig = synthetic_signature(1, 1);

    let fecs = GraphicsFirmware {
        bootloader: &fecs_bl,
        instructions: &fecs_i,
        data: &fecs_d,
        signature: &fecs_s,
    };
    let gpccs = GraphicsFirmware {
        bootloader: &gpccs_bl,
        instructions: &gpccs_i,
        data: &gpccs_d,
        signature: &gpccs_s,
    };
    let controllers = PmuWprClients {
        pmu: PmuFirmware {
            layout: &pmu_layout,
            image: &pmu_image,
            signature: &pmu_sig,
        },
        sec2: Sec2Firmware {
            descriptor: &sec2_desc,
            image: &sec2_image,
            signature: &sec2_sig,
        },
        pmu_hwcfg: HWCFG,
        sec2_hwcfg: 0x2042_0100,
    };

    // 5-client headless (Tesla P40 / displayless GP102): NVDEC retained, DPU omitted.
    let headless_aux = AuxiliaryWprClients {
        dpu: None,
        nvdec_segments: &nvdec_seg,
        nvdec_image: &nvdec_image,
        nvdec_signature: &nvdec_sig,
    };
    let mut headless = vec![0xcc; 0x80000];
    let headless_len = compose_pmu_clients(
        fecs,
        gpccs,
        controllers,
        Some(&headless_aux),
        WPR_BASE,
        &mut headless,
    )
    .expect("5-client headless WPR composition");
    assert_eq!(headless_len, 0x40000);
    assert_eq!(
        [0, 24, 48, 72, 96, 120].map(|off| word(&headless, off)),
        [4, 3, 2, 0, 7, u32::MAX]
    );
    let mut prev_end = 0x300u32;
    for (index, (expected_img_len, has_boot_desc)) in [
        (nvdec_image.len() as u32, false),
        (0x300u32, true),
        (0x300u32, true),
        (pmu_image.len() as u32, true),
        (sec2_image.len() as u32, true),
    ]
    .into_iter()
    .enumerate()
    {
        let lsb = word(&headless, index * 24 + 4);
        let img = word(&headless, lsb as usize + 0xc0);
        assert_eq!(lsb & 255, 0, "client {index} LSB not 256B aligned");
        assert_eq!(img & 4095, 0, "client {index} image not 4KiB aligned");
        assert!(
            lsb >= prev_end && img >= lsb + 256,
            "client {index} placement overlap"
        );
        let desc_pad = if has_boot_desc { 256 } else { 0 };
        prev_end = img + expected_img_len + desc_pad;
    }
    let nvdec_lsb = word(&headless, 4) as usize;
    let nvdec_img = word(&headless, nvdec_lsb + 0xc0) as usize;
    assert_eq!(
        &headless[nvdec_img..nvdec_img + nvdec_image.len()],
        &nvdec_image[..]
    );
    assert_eq!(word(&headless, nvdec_lsb + 0xc4), 0x200); // ucode_size (bl + app0)
    assert_eq!(word(&headless, nvdec_lsb + 0xc8), 0x200); // data_size (bl + app0)
    assert_eq!(word(&headless, nvdec_lsb + 0xd4), nvdec_img as u32 + 0x100); // bl_data_offset
                                                                             // Verify exact contiguous headless placement (4 KiB image alignment, zero reserved DPU gap):
                                                                             // Client 0 (NVDEC): lsb=0x300,  img=0x1000..0x1400
                                                                             // Client 1 (GPCCS): lsb=0x1400, img=0x2000..0x2300, boot=0x2300
                                                                             // Client 2 (FECS):  lsb=0x2400, img=0x3000..0x3300, boot=0x3300
                                                                             // Client 3 (PMU):   lsb=0x3400, img=0x4000..0x4300, boot=0x4300
                                                                             // Client 4 (SEC2):  lsb=0x4400, img=0x5000..0x5300, boot=0x5300
                                                                             // Verify exact contiguous headless placement AND full WPR header policy words
                                                                             // (falcon_id, lsb_offset, bootstrap_owner=7, lazy_bootstrap) for all 5 clients:
    for (index, exp_id, exp_lsb, exp_owner, exp_lazy, exp_img, exp_boot) in [
        (0usize, 4u32, 0x300u32, 7u32, 1u32, 0x1000u32, None),
        (1, 3, 0x1400, 7, 1, 0x2000, Some(0x2300u32)),
        (2, 2, 0x2400, 7, 1, 0x3000, Some(0x3300)),
        (3, 0, 0x3400, 7, 0, 0x4000, Some(0x4300)),
        (4, 7, 0x4400, 7, 1, 0x5000, Some(0x5300)),
    ] {
        assert_eq!(
            word(&headless, index * 24),
            exp_id,
            "headless client {index} id"
        );
        let lsb = word(&headless, index * 24 + 4);
        assert_eq!(lsb, exp_lsb, "headless client {index} lsb");
        assert_eq!(
            word(&headless, index * 24 + 8),
            exp_owner,
            "headless client {index} bootstrap_owner"
        );
        assert_eq!(
            word(&headless, index * 24 + 12),
            exp_lazy,
            "headless client {index} lazy_bootstrap"
        );
        assert_eq!(
            word(&headless, lsb as usize + 0xc0),
            exp_img,
            "headless client {index} img"
        );
        if let Some(boot) = exp_boot {
            assert_eq!(
                word(&headless, lsb as usize + 0xd4),
                boot,
                "headless client {index} boot"
            );
        }
    }

    let assert_controller_client = |buf: &[u8],
                                    index: usize,
                                    expected_offsets: Option<(u32, u32, u32)>,
                                    payload: &[u8],
                                    dma_ctx: u32,
                                    expected_args: u32| {
        let lsb = word(buf, index * 24 + 4);
        let img = word(buf, lsb as usize + 0xc0);
        let desc = word(buf, lsb as usize + 0xd4);
        if let Some((exp_lsb, exp_img, exp_boot)) = expected_offsets {
            assert_eq!(lsb, exp_lsb, "index {index} lsb");
            assert_eq!(img, exp_img, "index {index} img");
            assert_eq!(desc, exp_boot, "index {index} boot");
        }
        assert_eq!(&buf[img as usize..img as usize + payload.len()], payload);
        assert_eq!(word(buf, desc as usize + 0x20), dma_ctx);
        assert_eq!(
            qword(buf, desc as usize + 0x24),
            WPR_BASE + u64::from(img) + 0x100
        );
        assert_eq!(
            qword(buf, desc as usize + 0x40),
            WPR_BASE + u64::from(img) + 0x200
        );
        assert_eq!(word(buf, desc as usize + 0x4c), 1);
        assert_eq!(word(buf, desc as usize + 0x50), expected_args);
    };

    // Verify relocated PMU (index 3) and SEC2 (index 4) payloads and boot descriptors after DPU omission.
    for (index, payload, dma_ctx, expected_args) in [
        (3usize, &pmu_image[..], 0u32, 0xffd0),
        (4usize, &sec2_image[..], 6u32, 0xff88),
    ] {
        assert_controller_client(&headless, index, None, payload, dma_ctx, expected_args);
    }

    // 6-client display composition: NVDEC + GPCCS + FECS + DPU + PMU + SEC2.
    let display_aux = AuxiliaryWprClients {
        dpu: Some(DpuWprClient {
            firmware: PmuFirmware {
                layout: &dpu_layout,
                image: &dpu_image,
                signature: &dpu_sig,
            },
            hwcfg: 0xc000,
        }),
        nvdec_segments: &nvdec_seg,
        nvdec_image: &nvdec_image,
        nvdec_signature: &nvdec_sig,
    };
    let mut display = vec![0xcc; 0x80000];
    let display_len = compose_pmu_clients(
        fecs,
        gpccs,
        controllers,
        Some(&display_aux),
        WPR_BASE,
        &mut display,
    )
    .expect("6-client display WPR composition");
    assert_eq!(display_len, 0x40000);
    assert_eq!(
        [0, 24, 48, 72, 96, 120, 144].map(|off| word(&display, off)),
        [4, 3, 2, 1, 0, 7, u32::MAX]
    );
    assert_controller_client(&display, 3, None, &dpu_image[..], 0, 0x5fe0);

    // Regression: SEC2 descriptor declaring raw app_size = 0x101 (rounds up to 0x200) while
    // data spans 0x100..0x200 exceeds declared raw app_size -> must fail with Error::Firmware
    // without modifying output buffer.
    {
        let mut bad_desc = sec2_desc.clone();
        bad_desc[100..104].copy_from_slice(&0x101u32.to_le_bytes());
        let bad_sec2 = Sec2Firmware {
            descriptor: &bad_desc,
            image: &sec2_image,
            signature: &sec2_sig,
        };
        let bad_ctrls = PmuWprClients {
            sec2: bad_sec2,
            sec2_hwcfg: controllers.sec2_hwcfg,
            pmu: controllers.pmu,
            pmu_hwcfg: controllers.pmu_hwcfg,
        };
        let mut untouched = vec![0xee; 0x80000];
        assert_eq!(
            compose_with_pmu(fecs, gpccs, bad_ctrls, WPR_BASE, &mut untouched),
            Err(Error::Firmware)
        );
        assert!(untouched.iter().all(|&b| b == 0xee));
    }

    let mut untouched = vec![0xee; 0x40000];
    for (offset, value) in [(0, 0), (4, 0), (8, 0), (12, 0), (16, 0), (16, 0x30)] {
        let mut bl = fecs_bl.clone();
        put_u32(&mut bl, offset, value);
        let invalid = GraphicsFirmware {
            bootloader: &bl,
            ..fecs
        };
        assert_eq!(
            compose_with_pmu(invalid, gpccs, controllers, WPR_BASE, &mut untouched),
            Err(Error::Firmware)
        );
    }
    let mut sig = fecs_s.clone();
    sig[..64].fill(0);
    let unsigned = GraphicsFirmware {
        signature: &sig,
        ..fecs
    };
    assert_eq!(
        compose_with_pmu(unsigned, gpccs, controllers, WPR_BASE, &mut untouched),
        Err(Error::Firmware)
    );
    assert!(untouched.iter().all(|&b| b == 0xee));
    sig[32] = 1;
    let debug = GraphicsFirmware {
        signature: &sig,
        ..fecs
    };
    // Debug-only FECS paired with production-only GPCCS/PMU/SEC2 has no common signing mode.
    assert_eq!(
        compose_with_pmu(debug, gpccs, controllers, WPR_BASE, &mut untouched),
        Err(Error::Firmware)
    );
    assert!(untouched.iter().all(|&b| b == 0xee));
    // When every selected client carries a debug signature, debug-mode composition succeeds.
    let mut gpccs_dbg_sig = gpccs_s.clone();
    gpccs_dbg_sig[..32].fill(0);
    gpccs_dbg_sig[32] = 1;
    let debug_gpccs = GraphicsFirmware {
        signature: &gpccs_dbg_sig,
        ..gpccs
    };
    let mut pmu_dbg_sig = controllers.pmu.signature.to_vec();
    pmu_dbg_sig[..32].fill(0);
    pmu_dbg_sig[32] = 1;
    let mut sec2_dbg_sig = controllers.sec2.signature.to_vec();
    sec2_dbg_sig[..32].fill(0);
    sec2_dbg_sig[32] = 1;
    let debug_controllers = PmuWprClients {
        pmu: PmuFirmware {
            signature: &pmu_dbg_sig,
            ..controllers.pmu
        },
        sec2: Sec2Firmware {
            signature: &sec2_dbg_sig,
            ..controllers.sec2
        },
        ..controllers
    };
    assert!(compose_with_pmu(
        debug,
        debug_gpccs,
        debug_controllers,
        WPR_BASE,
        &mut untouched
    )
    .is_ok());

    // Real linux-firmware gp102/gp107 `{fecs,gpccs}_bl.bin` files use EARLY_RELEASE_MAGIC
    // (`0x3b1d14f0`, version 1, bin_size 0, hdr_off 0x20, img_off 0x40, img_len 0x200).
    let mut early_bl = fecs_bl.clone();
    put_u32(&mut early_bl, 0, 0x3b1d_14f0);
    put_u32(&mut early_bl, 4, 1);
    put_u32(&mut early_bl, 8, 0);
    let early_fecs = GraphicsFirmware {
        bootloader: &early_bl,
        ..fecs
    };
    let mut early_out = vec![0u8; 0x80000];
    assert!(compose(
        early_fecs,
        gpccs,
        controllers.sec2,
        WPR_BASE,
        &mut early_out
    )
    .is_ok());
    assert!(compose_with_pmu(early_fecs, gpccs, controllers, WPR_BASE, &mut early_out).is_ok());

    // 4-client no-auxiliary composition: GPCCS + FECS + PMU + SEC2.
    let mut no_aux = vec![0xcc; 0x80000];
    let no_aux_len =
        compose_with_pmu(fecs, gpccs, controllers, WPR_BASE, &mut no_aux).expect("4-client WPR");
    assert_eq!(no_aux_len, 0x40000);
    assert_eq!(
        [0, 24, 48, 72, 96].map(|off| word(&no_aux, off)),
        [3, 2, 0, 7, u32::MAX]
    );
    for (index, offsets, payload, dma_ctx, expected_args) in [
        (
            2usize,
            (0x2400u32, 0x3000u32, 0x3300u32),
            &pmu_image[..],
            0u32,
            0xffd0u32,
        ),
        (3, (0x3400, 0x4000, 0x4300), &sec2_image[..], 6, 0xff88),
    ] {
        assert_controller_client(
            &no_aux,
            index,
            Some(offsets),
            payload,
            dma_ctx,
            expected_args,
        );
    }

    // 3-client compose(): FECS-first [2, 3, 7, u32::MAX], eager SEC2 boot with EMEM argument.
    let mut three = vec![0xcc; 0x80000];
    let three_len =
        compose(fecs, gpccs, controllers.sec2, WPR_BASE, &mut three).expect("3-client compose()");
    assert_eq!(three_len, 0x40000);
    assert_eq!(
        [0, 24, 48, 72].map(|off| word(&three, off)),
        [2, 3, 7, u32::MAX]
    );
    assert_eq!(word(&three, 48 + 12), 0);
    let sec2_lsb = word(&three, 48 + 4) as usize;
    let sec2_desc_off = word(&three, sec2_lsb + 0xd4) as usize;
    assert_eq!(word(&three, sec2_desc_off + 0x20), 6);
    assert_eq!(word(&three, sec2_desc_off + 0x4c), 1);
    assert_eq!(word(&three, sec2_desc_off + 0x50), 0x0100_0000);

    // Index 30 is the highest valid header slot leaving room for the WPR terminator before FIRST_LSB.
    let mut last_valid = vec![0xccu8; 0x80000];
    assert!(write_pmu_entry(controllers.pmu, 0x300, 30, WPR_BASE, HWCFG, &mut last_valid).is_ok());
    assert_eq!(word(&last_valid, 30 * 24), 0);
    assert_eq!(word(&last_valid, 30 * 24 + 4), 0x300);
    assert!(last_valid[31 * 24..32 * 24].iter().all(|&b| b == 0xcc));

    // write_pmu_entry must reject header indices leaving no room for the WPR terminator (index >= 31).
    let mut out = vec![0xee; 0x80000];
    for (cursor, bad_index) in [(0x300, 31usize), (PMU_CURSOR, 32)] {
        assert_eq!(
            write_pmu_entry(
                controllers.pmu,
                cursor,
                bad_index,
                WPR_BASE,
                HWCFG,
                &mut out
            ),
            Err(Error::Output)
        );
        assert!(out.iter().all(|&b| b == 0xee));
    }

    // write_pmu_entry must reject placements below FIRST_LSB (0x300) without modifying output.
    assert_eq!(
        write_pmu_entry(controllers.pmu, 0x100, 0, WPR_BASE, HWCFG, &mut out),
        Err(Error::Placement)
    );
    assert!(out.iter().all(|&b| b == 0xee));

    // Malformed optional-client negative cases:
    // Shared preflight check for malformed NVDEC segment tables: must return Error::Firmware
    // without modifying the output buffer.
    let mut assert_bad_nvdec = |seg: &[u8], img: &[u8]| {
        let bad_aux = AuxiliaryWprClients {
            dpu: None,
            nvdec_segments: seg,
            nvdec_image: img,
            nvdec_signature: &nvdec_sig,
        };
        assert_eq!(
            compose_pmu_clients(fecs, gpccs, controllers, Some(&bad_aux), WPR_BASE, &mut out),
            Err(Error::Firmware)
        );
        assert!(out.iter().all(|&b| b == 0xee));
    };

    // (a0) NVDEC descriptor whose app code overlaps bootloader code (offset 0).
    let mut overlap_seg = nvdec_seg.clone();
    put_u32(&mut overlap_seg, 20, 0); // app_code_offset = 0 overlaps bl_code
    assert_bad_nvdec(&overlap_seg, &nvdec_image);

    // (a) Out-of-bounds NVDEC segment table.
    let mut bad_nvdec_seg = nvdec_seg.clone();
    put_u32(&mut bad_nvdec_seg, 24, 0x1000); // ucode_size exceeds nvdec_image.len() (0x400)
    assert_bad_nvdec(&bad_nvdec_seg, &nvdec_image);

    // (a1b) Out-of-bounds NVDEC application segment offset.
    let mut oob_seg_off = nvdec_seg.clone();
    put_u32(&mut oob_seg_off, 20, 0x1000); // app 0 code offset outside 0x400-byte image
    assert_bad_nvdec(&oob_seg_off, &nvdec_image);

    // (a1c) Zero-sized bootloader-data range with an out-of-image offset.
    let mut oob_zero_bl_data = nvdec_seg.clone();
    put_u32(&mut oob_zero_bl_data, 8, 0x800); // bootloader_data_offset > 0x400 image
    put_u32(&mut oob_zero_bl_data, 12, 0); // bootloader_data_size = 0
    assert_bad_nvdec(&oob_zero_bl_data, &nvdec_image);

    // (a1d) Nonzero, disjoint, in-bounds bootloader_code_offset cannot be represented by Segments/Entry::from_segments.
    let mut nz_bl_code_off = nvdec_seg.clone();
    put_u32(&mut nz_bl_code_off, 0, 0x080); // bl_code = [0x080..0x100), disjoint from bl_data [0x100..0x180)
    put_u32(&mut nz_bl_code_off, 4, 0x080);
    let mut distinct_img = vec![0u8; 0x400];
    distinct_img[0x000..0x080].fill(0x11);
    distinct_img[0x080..0x100].fill(0x22);
    assert_bad_nvdec(&nz_bl_code_off, &distinct_img);

    // (a1e) Empty 28-byte all-zero NVDEC segment table (zero bootloader code) paired with nonempty image.
    let empty_nvdec_seg = vec![0u8; 28];
    assert_bad_nvdec(&empty_nvdec_seg, &nvdec_image);

    // Direct Segments::parse_checked vs Segments::parse check: a 28-byte all-zero
    // descriptor (bootloader_code_size == 0) is rejected by parse_checked itself (SD-3844),
    // and disjoint ranges [0..0x8000_0000) + [0x8000_0000..0x1_0000_0000) are rejected by
    // checked range arithmetic (valid disjoint ranges within 0..=u32::MAX cannot overflow
    // the aggregate ucode_size), while legacy Segments::parse wraps ucode_size to 0.
    assert_eq!(
        super::super::lsf_entry::Segments::parse_checked(&empty_nvdec_seg, 0x400),
        Err(super::super::lsf_entry::Error::Descriptor)
    );
    let mut wrap_only = vec![0u8; 44];
    put_u32(&mut wrap_only, 4, 0x8000_0000); // bl_code = [0..0x8000_0000)
    put_u32(&mut wrap_only, 16, 1); // count = 1
    put_u32(&mut wrap_only, 20, 0x8000_0000); // app0_code_offset (disjoint from bl_code)
    put_u32(&mut wrap_only, 24, 0x8000_0000); // app0_code_size wraps u32 sum to 0
    assert_eq!(
        super::super::lsf_entry::Segments::parse_checked(&wrap_only, u32::MAX),
        Err(super::super::lsf_entry::Error::Descriptor)
    );
    assert_eq!(
        super::super::lsf_entry::Segments::parse(&wrap_only)
            .unwrap()
            .ucode_size,
        0
    );

    // Multi-application (count = 2) segment table exercises count-dependent code/data/tail indexing:
    // words: 0..4 bl, 4 count=2, 5..9 app code[0..2], 9..13 app data[0..2], 13..15 tail -> 15 words = 60 bytes.
    let mut two_app = vec![0u8; 60];
    put_u32(&mut two_app, 0, 0x000); // bl_code_off
    put_u32(&mut two_app, 4, 0x100); // bl_code_size
    put_u32(&mut two_app, 8, 0x100); // bl_data_off
    put_u32(&mut two_app, 12, 0x080); // bl_data_size
    put_u32(&mut two_app, 16, 2); // count = 2
    put_u32(&mut two_app, 20, 0x180); // app0 code off
    put_u32(&mut two_app, 24, 0x100); // app0 code size
    put_u32(&mut two_app, 28, 0x280); // app1 code off
    put_u32(&mut two_app, 32, 0x100); // app1 code size
    put_u32(&mut two_app, 36, 0x380); // app0 data off
    put_u32(&mut two_app, 40, 0x080); // app0 data size
    put_u32(&mut two_app, 44, 0x400); // app1 data off
    put_u32(&mut two_app, 48, 0x080); // app1 data size
    put_u32(&mut two_app, 52, 0x480); // tail off
    put_u32(&mut two_app, 56, 0x080); // tail size
    let parsed_two = super::super::lsf_entry::Segments::parse_checked(&two_app, 0x500).unwrap();
    assert_eq!(parsed_two.ucode_size, 0x100 + 0x100 + 0x100 + 0x080);
    assert_eq!(parsed_two.data_size, 0x080 + 0x080 + 0x080);
    let mut oob_app1_data = two_app.clone();
    put_u32(&mut oob_app1_data, 44, 0x4c0); // app1 data ends at 0x540 > 0x500
    assert_eq!(
        super::super::lsf_entry::Segments::parse_checked(&oob_app1_data, 0x500),
        Err(super::super::lsf_entry::Error::Descriptor)
    );
    let mut oob_tail = two_app;
    put_u32(&mut oob_tail, 52, 0x4c0); // tail ends at 0x540 > 0x500
    assert_eq!(
        super::super::lsf_entry::Segments::parse_checked(&oob_tail, 0x500),
        Err(super::super::lsf_entry::Error::Descriptor)
    );

    // (a2) Wrapping NVDEC segment sums must fail preflight before clearing output.
    let mut wrapped_nvdec_seg = nvdec_seg.clone();
    put_u32(&mut wrapped_nvdec_seg, 4, 0xffff_ff00);
    assert_bad_nvdec(&wrapped_nvdec_seg, &nvdec_image);

    // (a3) Wrong PMU signature version combined with insufficient DMEM (hwcfg = 0) must
    // report Error::Firmware consistently in both compose_pmu_clients and write_pmu_entry.
    let pmu_v1_sig = synthetic_signature(0, 1);
    let pmu_v1_controllers = PmuWprClients {
        pmu: PmuFirmware {
            layout: &pmu_layout,
            image: &pmu_image,
            signature: &pmu_v1_sig,
        },
        pmu_hwcfg: 0,
        sec2: controllers.sec2,
        sec2_hwcfg: controllers.sec2_hwcfg,
    };
    assert_eq!(
        compose_pmu_clients(fecs, gpccs, pmu_v1_controllers, None, WPR_BASE, &mut out),
        Err(Error::Firmware)
    );
    assert!(out.iter().all(|&b| b == 0xee));

    // (a4) Version-1 SEC2 signature and insufficient SEC2 DMEM must reject without modifying output.
    let sec2_v1_sig = synthetic_signature(7, 1);
    let sec2_v1_controllers = PmuWprClients {
        sec2: Sec2Firmware {
            descriptor: controllers.sec2.descriptor,
            image: controllers.sec2.image,
            signature: &sec2_v1_sig,
        },
        ..controllers
    };
    assert_eq!(
        compose_pmu_clients(fecs, gpccs, sec2_v1_controllers, None, WPR_BASE, &mut out),
        Err(Error::Firmware)
    );
    assert!(out.iter().all(|&b| b == 0xee));
    let sec2_small_dmem = PmuWprClients {
        sec2_hwcfg: 0,
        ..controllers
    };
    assert_eq!(
        compose_pmu_clients(fecs, gpccs, sec2_small_dmem, None, WPR_BASE, &mut out),
        Err(Error::Placement)
    );
    assert!(out.iter().all(|&b| b == 0xee));

    // (b) Malformed present DPU layout (wrong length).
    let bad_dpu_aux = AuxiliaryWprClients {
        dpu: Some(DpuWprClient {
            firmware: PmuFirmware {
                layout: &dpu_layout[..0x100],
                image: &dpu_image,
                signature: &dpu_sig,
            },
            hwcfg: 0xc000,
        }),
        nvdec_segments: &nvdec_seg,
        nvdec_image: &nvdec_image,
        nvdec_signature: &nvdec_sig,
    };
    assert_eq!(
        compose_pmu_clients(
            fecs,
            gpccs,
            controllers,
            Some(&bad_dpu_aux),
            WPR_BASE,
            &mut out
        ),
        Err(Error::Firmware)
    );
    assert!(out.iter().all(|&b| b == 0xee));

    // (c) Insufficient DPU DMEM (hwcfg = 0 -> 0 bytes DMEM < 0x20 + data_size).
    let small_dmem_aux = AuxiliaryWprClients {
        dpu: Some(DpuWprClient {
            firmware: PmuFirmware {
                layout: &dpu_layout,
                image: &dpu_image,
                signature: &dpu_sig,
            },
            hwcfg: 0,
        }),
        nvdec_segments: &nvdec_seg,
        nvdec_image: &nvdec_image,
        nvdec_signature: &nvdec_sig,
    };
    assert_eq!(
        compose_pmu_clients(
            fecs,
            gpccs,
            controllers,
            Some(&small_dmem_aux),
            WPR_BASE,
            &mut out
        ),
        Err(Error::Placement)
    );
    assert!(out.iter().all(|&b| b == 0xee));

    // Boundary checks: 1-byte-short destination and protected-address overflow preserve output.
    let mut short_out = vec![0xee; 0x3ffff];
    assert_eq!(
        compose_pmu_clients(
            fecs,
            gpccs,
            controllers,
            Some(&headless_aux),
            WPR_BASE,
            &mut short_out,
        ),
        Err(Error::Output)
    );
    assert!(short_out.iter().all(|&b| b == 0xee));

    let overflow_base = u64::MAX - 0x40000 + 1; // aligned to 256 KiB; + 0x40000 overflows u64
    assert_eq!(
        compose_pmu_clients(
            fecs,
            gpccs,
            controllers,
            Some(&headless_aux),
            overflow_base,
            &mut out,
        ),
        Err(Error::Placement)
    );
    assert!(out.iter().all(|&b| b == 0xee));
}

#[test]
fn compose_pads_unaligned_graphics_sections_to_declared_offsets() {
    let (fecs_bl, _, _, fecs_sig) = synthetic_graphics(2, 0x20);
    let mut fecs_code = std::vec![0x33u8; 0x101];
    fecs_code[0x100] = 0x77;
    let mut fecs_data = std::vec![0x55u8; 0x55];
    fecs_data[0] = 0x99;
    fecs_data[0x54] = 0xaa;
    let fecs = GraphicsFirmware {
        bootloader: &fecs_bl,
        instructions: &fecs_code,
        data: &fecs_data,
        signature: &fecs_sig,
    };
    let (gpccs_bl, gpccs_code, gpccs_data, gpccs_sig) = synthetic_graphics(3, 0x30);
    let gpccs = GraphicsFirmware {
        bootloader: &gpccs_bl,
        instructions: &gpccs_code,
        data: &gpccs_data,
        signature: &gpccs_sig,
    };
    let (sec2_desc, sec2_img, sec2_sig) = synthetic_sec2();
    let sec2 = Sec2Firmware {
        descriptor: &sec2_desc,
        image: &sec2_img,
        signature: &sec2_sig,
    };

    let mut out = std::vec![0xeeu8; 0x4_0000];
    let region = compose(fecs, gpccs, sec2, WPR_BASE, &mut out).unwrap();
    assert_eq!(region, 0x4_0000);

    let lsb = word(&out, 4) as usize;
    let img = word(&out, lsb + 0xc0) as usize;
    let ucode_size = word(&out, lsb + 0xc4) as usize;
    let data_size = word(&out, lsb + 0xc8) as usize;
    // ucode_size = bootloader (0x100) + aligned code (0x200) = 0x300; data_size = aligned data (0x100).
    assert_eq!(ucode_size, 0x300);
    assert_eq!(data_size, 0x100);
    let img_size = ucode_size + data_size;
    assert_eq!(&out[img + 0x100..img + 0x201], &fecs_code[..]);
    assert!(out[img + 0x201..img + 0x300].iter().all(|&b| b == 0));
    assert_eq!(&out[img + 0x300..img + 0x355], &fecs_data[..]);
    assert!(out[img + 0x355..img + 0x400].iter().all(|&b| b == 0));

    let desc = word(&out, lsb + 0xd4) as usize;
    assert_eq!(desc, img + img_size);
    // Code offset = img + 0x100, data offset = img + 0x300 (aligned past 0x101-byte code).
    assert_eq!(qword(&out, desc + 0x24), WPR_BASE + img as u64 + 0x100);
    assert_eq!(qword(&out, desc + 0x40), WPR_BASE + img as u64 + 0x300);
    assert_eq!(word(&out, desc + 0x2c), 0);
    assert_eq!(word(&out, desc + 0x30), 0x200);
    assert_eq!(word(&out, desc + 0x48), 0x100);

    // Unaligned bootloader code size (0x101 bytes):
    // (1) Exact-length bootloader container (no trailing padding bytes in source) must succeed.
    // (2) Container with nonzero trailing bytes (0xff) past 0x101 must NOT copy trailing bytes
    //     into the WPR image; bytes 0x101..0x200 must be zero-padded.
    for (extra_bytes, label) in [(0usize, "exact"), (0xffusize, "trailing_nonzero")] {
        let mut bl = synthetic_bootloader(0x101, extra_bytes);
        bl[0x40..0x40 + 0x101].fill(0x3c);
        if extra_bytes > 0 {
            bl[0x40 + 0x101..].fill(0xff);
        }
        let fecs_unaligned_bl = GraphicsFirmware {
            bootloader: &bl,
            instructions: &fecs_code,
            data: &fecs_data,
            signature: &fecs_sig,
        };
        let mut bl_out = vec![0xeeu8; 0x4_0000];
        assert_eq!(
            compose(fecs_unaligned_bl, gpccs, sec2, WPR_BASE, &mut bl_out),
            Ok(0x4_0000),
            "unaligned bootloader {label}"
        );
        let bl_lsb = word(&bl_out, 4) as usize;
        let bl_img = word(&bl_out, bl_lsb + 0xc0) as usize;
        assert_eq!(word(&bl_out, bl_lsb + 0xc4), 0x400, "{label} ucode_size");
        assert_eq!(&bl_out[bl_img..bl_img + 0x101], &[0x3cu8; 0x101][..]);
        assert!(
            bl_out[bl_img + 0x101..bl_img + 0x200]
                .iter()
                .all(|&b| b == 0),
            "{label} bootloader pad must be zero"
        );
        assert_eq!(&bl_out[bl_img + 0x200..bl_img + 0x301], &fecs_code[..]);
    }
}

#[test]
fn write_pmu_entry_checks_alignment_before_short_output_and_preserves_adjacent_descriptor() {
    let (pmu_layout, pmu_image) = synthetic_monolithic_layout(0x3ac, 4);
    let pmu_sig = synthetic_signature(0, 2);
    let pmu = PmuFirmware {
        layout: &pmu_layout,
        image: &pmu_image,
        signature: &pmu_sig,
    };

    // Standalone write_pmu_entry must enforce signature version == 2 (matching compose_pmu_clients)
    // and leave the output buffer untouched on rejection.
    let pmu_v1_sig = synthetic_signature(0, 1);
    let pmu_v1 = PmuFirmware {
        layout: &pmu_layout,
        image: &pmu_image,
        signature: &pmu_v1_sig,
    };
    let mut untouched = std::vec![0x99u8; 0x4000];
    assert_eq!(
        write_pmu_entry(pmu_v1, 0x300, 0, WPR_BASE, HWCFG, &mut untouched),
        Err(Error::Firmware)
    );
    assert!(untouched.iter().all(|&b| b == 0x99));
    assert_eq!(
        write_pmu_entry(pmu_v1, 0x300, 0, WPR_BASE, 0, &mut untouched),
        Err(Error::Firmware)
    );
    assert!(untouched.iter().all(|&b| b == 0x99));

    // Unaligned WPR base on an undersized buffer must report Placement (matching prepare_output),
    // not Output.
    let mut short = [0xabu8; 64];
    assert_eq!(
        write_pmu_entry(pmu, 0x300, 0, WPR_BASE + 1, HWCFG, &mut short),
        Err(Error::Placement)
    );
    assert!(short.iter().all(|&b| b == 0xab));

    // A 256-byte-aligned base that is not 256 KiB WPR-aligned must also be rejected
    // with Placement even on a full-sized buffer, leaving the buffer untouched.
    let mut full = std::vec![0xef; 0x4000];
    assert_eq!(
        write_pmu_entry(pmu, 0x300, 0, WPR_BASE + 0x100, HWCFG, &mut full),
        Err(Error::Placement)
    );
    assert!(full.iter().all(|&b| b == 0xef));

    // When the aligned image ends right at bootloader_data_offset (image_end == boot_start),
    // the boot descriptor immediately following the image remains intact.
    let mut buf = std::vec![0xcd; 0x4000];
    let placement = write_pmu_entry(pmu, 0x300, 0, WPR_BASE, HWCFG, &mut buf).unwrap();
    let img = placement.image_offset as usize;
    let boot = placement.bootloader_data_offset as usize;
    assert_eq!(img + pmu_image.len(), boot);
    assert_eq!(&buf[img..boot], &pmu_image[..]);
    assert_eq!(qword(&buf, boot + 0x24), WPR_BASE + img as u64 + 0x100);
    assert_eq!(qword(&buf, boot + 0x40), WPR_BASE + img as u64 + 0x200);
}

#[test]
fn lsf_entry_place_overflow_boundaries_preserve_prior_placement() {
    use crate::gpu::lsf_entry::{
        BootstrapOwner, Entry, Error as LsfError, Loader, Policy, Segments,
    };
    use crate::gpu::lsf_image::Signature;

    let policy = Policy {
        bootstrap_owner: BootstrapOwner::Seven,
        falcon_3a2: true,
        owner_513: false,
    };
    let sig_bytes = synthetic_signature(0, 1);
    let sig = Signature::parse(&sig_bytes).expect("valid signature");
    let loader = Loader {
        code_offset: 0,
        code_size: 0x100,
        data_offset: 0x100,
        data_size: 0x100,
        bootloader_size: 0x100,
        bootloader_imem_offset: 0,
        app_start: 0x100,
        app_size: 0,
        app_entry: 0,
    };
    let mut entry = Entry::from_loader(sig, loader, 0x200, policy);
    let initial = entry.place(0x100).expect("initial placement succeeds");
    // LSB alignment overflow (cursor > u32::MAX - 0xff)
    assert_eq!(entry.place(u32::MAX - 0x10), Err(LsfError::Overflow));
    // Image alignment overflow (lsb_offset + 0x100 + 0xfff overflows u32)
    assert_eq!(entry.place(u32::MAX - 0x500), Err(LsfError::Overflow));
    // Image end overflow (image_offset + image_size overflows u32)
    let mut huge = Entry::from_loader(sig, loader, u32::MAX - 0x2000, policy);
    assert_eq!(huge.place(0x3000), Err(LsfError::Overflow));
    // Loader boot-descriptor reservation overflow (aligned image_end + 0x100 overflows u32)
    let mut near_end = Entry::from_loader(sig, loader, 0x1f00, policy);
    assert_eq!(near_end.place(0xffff_df00), Err(LsfError::Overflow));
    // Embedded segment boot-data offset overflow
    let segs = Segments {
        ucode_size: 0x200,
        data_size: 0x100,
        bootloader_code_size: 0x100,
        bootloader_data_offset: 0x8000_0000,
        bootloader_data_size: 0x100,
    };
    let mut seg_entry = Entry::from_segments(sig, segs, 0x200, policy);
    assert_eq!(seg_entry.place(0x8000_0000), Err(LsfError::Overflow));
    // Existing entry placement is preserved intact when a subsequent place() fails.
    let mut buf = vec![0u8; 0x3000];
    let (table, records) = buf.split_at_mut(initial.lsb_offset as usize);
    entry
        .write_headers(table, records, true)
        .expect("prior placement preserved after failed place()");
    assert_eq!(word(&buf, 4), initial.lsb_offset);
    assert_eq!(
        word(&buf, initial.lsb_offset as usize + 0xc0),
        initial.image_offset
    );
}

#[test]
fn nvdec_segment_table_rejects_excessive_application_count_in_preflight() {
    use crate::gpu::lsf_entry::{Error as LsfError, Segments};

    // 33 non-overlapping applications (exceeds MAX_CHECKED_APPLICATIONS = 32):
    // Segments::parse keeps stock behavior, while Segments::parse_checked and
    // compose_pmu_clients reject it in preflight without touching output.
    let count: u32 = 33;
    let total_words = (4 * count + 7) as usize;
    let mut desc = vec![0u8; total_words * 4];
    let mut put = |idx: usize, val: u32| {
        desc[idx * 4..idx * 4 + 4].copy_from_slice(&val.to_le_bytes());
    };
    let mut off = 0u32;
    put(0, off);
    put(1, 0x10);
    off += 0x10;
    put(2, off);
    put(3, 0x10);
    off += 0x10;
    put(4, count);
    for i in 0..count as usize {
        put(5 + 2 * i, off);
        put(6 + 2 * i, 0x10);
        off += 0x10;
    }
    for i in 0..count as usize {
        put(2 * count as usize + 5 + 2 * i, off);
        put(2 * count as usize + 6 + 2 * i, 0x10);
        off += 0x10;
    }
    put(4 * count as usize + 5, off);
    put(4 * count as usize + 6, 0x10);
    off += 0x10;

    let image = vec![0u8; off as usize];
    assert!(Segments::parse(&desc).is_ok());
    assert_eq!(
        Segments::parse_checked(&desc, off),
        Err(LsfError::Descriptor)
    );

    let (fecs_bl, fecs_code, fecs_data, fecs_sig) = synthetic_graphics(2, 0x20);
    let fecs = GraphicsFirmware {
        bootloader: &fecs_bl,
        instructions: &fecs_code,
        data: &fecs_data,
        signature: &fecs_sig,
    };
    let (gpccs_bl, gpccs_code, gpccs_data, gpccs_sig) = synthetic_graphics(3, 0x30);
    let gpccs = GraphicsFirmware {
        bootloader: &gpccs_bl,
        instructions: &gpccs_code,
        data: &gpccs_data,
        signature: &gpccs_sig,
    };
    let (pmu_layout, pmu_image) = synthetic_monolithic_layout(0x3ac, 4);
    let pmu_sig = synthetic_signature(0, 2);
    let (sec2_desc, sec2_img, sec2_sig) = synthetic_sec2();
    let (_, _, nvdec_sig) = synthetic_nvdec();
    let controllers = PmuWprClients {
        pmu: PmuFirmware {
            layout: &pmu_layout,
            image: &pmu_image,
            signature: &pmu_sig,
        },
        pmu_hwcfg: HWCFG,
        sec2: Sec2Firmware {
            descriptor: &sec2_desc,
            image: &sec2_img,
            signature: &sec2_sig,
        },
        sec2_hwcfg: HWCFG,
    };
    let aux = AuxiliaryWprClients {
        dpu: None,
        nvdec_segments: &desc,
        nvdec_image: &image,
        nvdec_signature: &nvdec_sig,
    };
    let mut out = vec![0xa5u8; 0x10_0000];
    assert_eq!(
        compose_pmu_clients(fecs, gpccs, controllers, Some(&aux), WPR_BASE, &mut out),
        Err(Error::Firmware)
    );
    assert!(out.iter().all(|&b| b == 0xa5));
}

#[test]
fn compose_rejects_mixed_production_and_debug_signing_modes_before_writing() {
    let (fecs_bl, fecs_code, fecs_data, mut fecs_sig) = synthetic_graphics(2, 0x20);
    let (gpccs_bl, gpccs_code, gpccs_data, mut gpccs_sig) = synthetic_graphics(3, 0x30);
    // FECS production-only (+0..+32 non-zero, +32..+64 zero);
    // GPCCS debug-only (+0..+32 zero, +32..+64 non-zero).
    fecs_sig[0..32].fill(0x11);
    fecs_sig[32..64].fill(0x00);
    gpccs_sig[0..32].fill(0x00);
    gpccs_sig[32..64].fill(0x22);

    let fecs = GraphicsFirmware {
        bootloader: &fecs_bl,
        instructions: &fecs_code,
        data: &fecs_data,
        signature: &fecs_sig,
    };
    let gpccs = GraphicsFirmware {
        bootloader: &gpccs_bl,
        instructions: &gpccs_code,
        data: &gpccs_data,
        signature: &gpccs_sig,
    };
    let (sec2_desc, sec2_img, mut sec2_sig) = synthetic_sec2();
    sec2_sig[0..64].fill(0x33); // both modes valid on SEC2
    let sec2 = Sec2Firmware {
        descriptor: &sec2_desc,
        image: &sec2_img,
        signature: &sec2_sig,
    };

    let mut out = vec![0x5au8; 0x10_0000];
    assert_eq!(
        compose(fecs, gpccs, sec2, WPR_BASE, &mut out),
        Err(Error::Firmware)
    );
    assert!(out.iter().all(|&b| b == 0x5a));

    let (pmu_layout, pmu_image) = synthetic_monolithic_layout(0x3ac, 4);
    let mut pmu_sig = synthetic_signature(0, 2);
    pmu_sig[0..64].fill(0x44);
    let controllers = PmuWprClients {
        pmu: PmuFirmware {
            layout: &pmu_layout,
            image: &pmu_image,
            signature: &pmu_sig,
        },
        pmu_hwcfg: HWCFG,
        sec2,
        sec2_hwcfg: HWCFG,
    };
    assert_eq!(
        compose_pmu_clients(fecs, gpccs, controllers, None, WPR_BASE, &mut out),
        Err(Error::Firmware)
    );
    assert!(out.iter().all(|&b| b == 0x5a));
}
