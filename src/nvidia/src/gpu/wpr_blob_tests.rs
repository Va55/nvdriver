extern crate std;
use super::*;
use crate::gpu::gr_images::{Engine, Segment};
use crate::gpu::gr_netlist::Region;
use std::boxed::Box;
use std::collections::BTreeMap;
use std::format;
use std::string::String;
use std::vec;
use std::vec::Vec;

/// The traced Tesla V100 (0000:b3:00.0): register values of
/// target/trace/b3-bar0.txt (0x10ac08 and 0x21644 at lines 140597 and 138786,
/// 0x10a108 at 140607, 0x87108 at 140613) and the region address the WPR
/// registers read back after the HS ACR (0x7fde802 << 8 with the low bits
/// cleared, lines 147253 to 147256).
const TRACED: Gv100Inputs = Gv100Inputs {
    region_base: 0x7_fde8_0000,
    pmu_debug_word: 0,
    nvdec_select_word: Some(1),
    pmu_hwcfg: 0x400e_0100,
    sec2_hwcfg: 0x2042_0100,
};
/// SHA-256 of the 0xc1000 bytes the original instructions compose for it.
const TRACED_BLOB_SHA256: &str = "7f2d488e69f0222156762555478b31f5a9b255b0706d5129479039d3a817d20b";
/// What the BAR2 trace of the original driver shows for the image write
/// (target/trace/b3-bar12-rle.txt, full-trace lines 32454338 to 32649867):
/// per client the header copy, the LSB header copy, the boot descriptor copy
/// if any, and the image stores with the SHA-256 of the stored bytes.
#[allow(clippy::type_complexity)]
const TRACED_CLIENTS: [(u32, u32, u32, Option<u32>, u32, u32, &str); 5] = [
    (
        FALCON_NVDEC,
        0,
        0x300,
        None,
        0x1000,
        230144,
        "6eab4eae540ca59d6cbed0ac78b803a54bbb6ad781767b3d66085fb411d26c19",
    ),
    (
        FALCON_GPCCS,
        0x18,
        0x39300,
        Some(0x3e400),
        0x3a000,
        17408,
        "f7bf1539fed3a010b4376d23a1fabeb49737d669c9a74a28a13eade651ddbc09",
    ),
    (
        FALCON_FECS,
        0x30,
        0x3e500,
        Some(0x47800),
        0x3f000,
        34816,
        "8c06923a3d87924dd3945cd2ec4e4e453a44b90ac2d9f3d28ae1b28bb436ea1d",
    ),
    (
        FALCON_PMU,
        0x48,
        0x47900,
        Some(0x8e700),
        0x48000,
        288512,
        "6c58617a8a38cd431f60aed52317f95950d07fdbe52e919314731ecae6921950",
    ),
    (
        FALCON_SEC2,
        0x60,
        0x8e800,
        Some(0xc0f00),
        0x8f000,
        204544,
        "d90e32e1ae69e8b73746591b1511c612a19c76458e3f6971ed79ca93fdb1f772",
    ),
];
/// The 21 words the original later wrote to SEC2 DMEM 0 when it started SEC2
/// in LS mode (transcript lines 165053 to 165073): the same boot descriptor.
const TRACED_SEC2_DESCRIPTOR: [u32; 21] = [
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    6,
    0xfdf0_f200,
    7,
    0x4000,
    0x2310,
    0,
    0,
    0x4000,
    0xfdf3_0200,
    7,
    0x57f4,
    1,
    0xff88,
];

pub(crate) fn sha256(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in message.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (index, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[index] = u32::from_be_bytes(*word);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ (!e & g);
            let first = h
                .wrapping_add(s1)
                .wrapping_add(choice)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(first);
            d = c;
            c = b;
            b = a;
            a = first.wrapping_add(s0.wrapping_add(majority));
        }
        for (value, add) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *value = value.wrapping_add(add);
        }
    }
    state.iter().map(|word| format!("{word:08x}")).collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn synthetic_signature(falcon_id: u32, version: Option<u32>) -> [u8; 192] {
    let mut bytes = [0u8; 192];
    bytes[..64].fill(0x11);
    bytes[64..68].copy_from_slice(&1u32.to_le_bytes());
    bytes[68..72].copy_from_slice(&1u32.to_le_bytes());
    bytes[72..76].copy_from_slice(&falcon_id.to_le_bytes());
    if let Some(version) = version {
        bytes[76..80].copy_from_slice(&1u32.to_le_bytes());
        bytes[80..84].copy_from_slice(&version.to_le_bytes());
    }
    bytes
}

const POLICY: Policy = Policy {
    bootstrap_owner: BootstrapOwner::Seven,
    falcon_3a2: true,
    owner_513: false,
};

#[test]
fn sha256_known_answers() {
    assert_eq!(
        sha256(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256(&[0x61; 1000]),
        "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"
    );
}

#[test]
fn dmem_size_field() {
    // Traced values: both Falcons have 64 KiB of DMEM.
    assert_eq!(dmem_bytes(0x400e_0100), 0x10000);
    assert_eq!(dmem_bytes(0x2042_0100), 0x10000);
    assert_eq!(dmem_bytes(0xffff_ffff), 0x1ff00);
    assert_eq!(dmem_bytes(0x1ff), 0);
}

/// The placement of the five traced image lengths, with a segment-table
/// client first: every offset of the BAR2 trace, the total and the region.
#[test]
fn placement_reproduces_the_traced_offsets() {
    let loader = Loader {
        bootloader_size: 0x100,
        bootloader_imem_offset: 0,
        app_start: 0x100,
        app_size: 0x200,
        app_entry: 0,
        code_offset: 0,
        code_size: 0x100,
        data_offset: 0x100,
        data_size: 0x100,
    };
    let signatures: Vec<[u8; 192]> = TRACED_CLIENTS
        .iter()
        .map(|client| synthetic_signature(client.0, Some(3)))
        .collect();
    let image = vec![0x5au8; 288512];
    let mut clients: Vec<Client<'_>> = TRACED_CLIENTS
        .iter()
        .zip(&signatures)
        .map(|(traced, signature)| {
            let signature = Signature::parse(signature).unwrap();
            Client {
                entry: if traced.3.is_some() {
                    Entry::from_loader(signature, loader, traced.5, POLICY)
                } else {
                    Entry::from_segments(
                        signature,
                        Segments {
                            ucode_size: 0x29e00,
                            data_size: 0xe500,
                            bootloader_code_size: 0x500,
                            bootloader_data_offset: 0x37e00,
                            bootloader_data_size: 0x500,
                        },
                        traced.5,
                        POLICY,
                    )
                },
                image: Image::Bytes(&image),
                dma_context: 0,
                arguments: None,
                required: false,
            }
        })
        .collect();
    let mut workspace = Box::new(Workspace::new());
    let mut output = vec![0xa5u8; 0xc1000 + 16];
    let composed = compose(
        &mut clients,
        0x7_fde8_0000,
        false,
        &mut workspace,
        &mut output,
    )
    .unwrap();
    assert_eq!(composed.total_bytes, 0xc1000);
    assert_eq!(composed.count, 5);
    assert_eq!(
        composed.request,
        AllocationRequest {
            logical_bytes: 0xc1000,
            allocation_bytes: 0xe0000,
            alignment: 0x20000,
            attributes: [12, 12],
        }
    );
    for (index, traced) in TRACED_CLIENTS.iter().enumerate() {
        let placed = composed.clients[index].unwrap();
        assert_eq!(placed.falcon_id, traced.0);
        assert_eq!(placed.placement.lsb_offset, traced.2);
        assert_eq!(placed.placement.image_offset, traced.4);
        assert_eq!(placed.boot_descriptor, traced.3.is_some());
        if let Some(offset) = traced.3 {
            assert_eq!(placed.placement.bootloader_data_offset, offset);
            assert_eq!(placed.placement.next_offset, offset + 0x100);
        } else {
            // No reservation: the next client starts right after the image.
            assert_eq!(placed.placement.next_offset, traced.4 + traced.5);
            assert_eq!(placed.placement.bootloader_data_offset, traced.4 + 0x37e00);
        }
        let header = index * 24;
        assert_eq!(word(&output, header), traced.0);
        assert_eq!(word(&output, header + 4), traced.2);
        assert_eq!(word(&output, header + 8), 7);
        assert_eq!(word(&output, header + 16), 3);
        assert_eq!(word(&output, traced.2 as usize + 192), traced.4);
    }
    assert_eq!(word(&output, 0x78), u32::MAX);
    // Nothing past the image is touched; gaps inside it are zero.
    assert!(output[0xc1000..].iter().all(|byte| *byte == 0xa5));
    assert!(output[0x7c..0x300].iter().all(|byte| *byte == 0));
    assert!(output[0x1000 + 230144..0x39300]
        .iter()
        .all(|byte| *byte == 0));
}

#[test]
fn unsigned_clients_and_argument_errors() {
    let loader = Loader {
        bootloader_size: 0x100,
        bootloader_imem_offset: 0,
        app_start: 0x100,
        app_size: 0x200,
        app_entry: 0,
        code_offset: 0,
        code_size: 0x100,
        data_offset: 0x100,
        data_size: 0x100,
    };
    let image = [0u8; 0x300];
    let mut optional = synthetic_signature(FALCON_FECS, None);
    optional[..32].fill(0);
    let required = synthetic_signature(FALCON_PMU, None);
    let build = |optional: &'static [u8; 192], required: &'static [u8; 192]| {
        [
            Client {
                entry: Entry::from_loader(
                    Signature::parse(optional).unwrap(),
                    loader,
                    0x300,
                    POLICY,
                ),
                image: Image::Bytes(&[0u8; 0x300]),
                dma_context: 0,
                arguments: None,
                required: false,
            },
            Client {
                entry: Entry::from_loader(
                    Signature::parse(required).unwrap(),
                    loader,
                    0x300,
                    POLICY,
                ),
                image: Image::Bytes(&[0u8; 0x300]),
                dma_context: 0,
                arguments: Some(0xffd0),
                required: true,
            },
        ]
    };
    let optional: &'static [u8; 192] = Box::leak(Box::new(optional));
    let required: &'static [u8; 192] = Box::leak(Box::new(required));
    let mut workspace = Box::new(Workspace::new());
    let mut output = vec![0u8; 0x4000];
    // Production mode: the client without production keys is left out.
    let mut clients = build(optional, required);
    let composed = compose(&mut clients, 0x1000, false, &mut workspace, &mut output).unwrap();
    assert_eq!(composed.count, 1);
    assert_eq!(composed.clients[0].unwrap().falcon_id, FALCON_PMU);
    assert_eq!(word(&output, 0), FALCON_PMU);
    assert_eq!(word(&output, 16), u32::MAX);
    assert_eq!(word(&output, 24), u32::MAX);
    let descriptor = composed.clients[0]
        .unwrap()
        .placement
        .bootloader_data_offset as usize;
    assert_eq!(word(&output, descriptor + 0x4c), 1);
    assert_eq!(word(&output, descriptor + 0x50), 0xffd0);
    // Debug mode: both have debug keys.
    let mut clients = build(optional, required);
    let composed = compose(&mut clients, 0x1000, true, &mut workspace, &mut output).unwrap();
    assert_eq!(composed.count, 2);
    // A required client without keys fails the build.
    let mut clients = build(optional, required);
    clients[0].required = true;
    assert_eq!(
        compose(&mut clients, 0x1000, false, &mut workspace, &mut output),
        Err(Error::Unsigned(FALCON_FECS))
    );
    // Duplicate ids, a short buffer, short image bytes, an unaligned region.
    let mut clients = build(required, required);
    assert_eq!(
        compose(&mut clients, 0x1000, false, &mut workspace, &mut output),
        Err(Error::Clients)
    );
    let mut clients = build(optional, required);
    assert_eq!(
        compose(
            &mut clients,
            0x1000,
            true,
            &mut workspace,
            &mut output[..0x1fff]
        ),
        Err(Error::Output)
    );
    let mut clients = build(optional, required);
    clients[1].image = Image::Bytes(&image[..0x2fc]);
    assert_eq!(
        compose(&mut clients, 0x1000, true, &mut workspace, &mut output),
        Err(Error::ImageBytes(FALCON_PMU))
    );
    let mut clients = build(optional, required);
    assert_eq!(
        compose(&mut clients, 0x1001, true, &mut workspace, &mut output),
        Err(Error::Entry(lsf_entry::Error::Bounds))
    );
    assert_eq!(
        compose(&mut [], 0, false, &mut workspace, &mut output),
        Err(Error::Clients)
    );
}

#[test]
fn descriptor_formats() {
    // Version below 4: the fields sit four bytes lower.
    let mut old = vec![0u8; 0x288];
    old[8..12].copy_from_slice(&1u32.to_le_bytes());
    let mut new = vec![0u8; 0x384];
    new[8..12].copy_from_slice(&4u32.to_le_bytes());
    for (index, offset) in [0x58usize, 0x5c, 0x64, 0x68, 0x70, 0x78, 0x7c, 0x80, 0x84]
        .into_iter()
        .enumerate()
    {
        let value = (0x1000 + index as u32).to_le_bytes();
        old[offset - 4..offset].copy_from_slice(&value);
        new[offset..offset + 4].copy_from_slice(&value);
    }
    let expected = Loader {
        bootloader_size: 0x1000,
        bootloader_imem_offset: 0x1001,
        app_start: 0x1002,
        app_size: 0x1003,
        app_entry: 0x1004,
        code_offset: 0x1005,
        code_size: 0x1006,
        data_offset: 0x1007,
        data_size: 0x1008,
    };
    assert_eq!(Loader::parse(&old), Ok(expected));
    assert_eq!(Loader::parse(&new), Ok(expected));
    assert_eq!(
        Loader::parse(&new[..0x87]),
        Err(lsf_entry::Error::Descriptor)
    );
    assert_eq!(
        Loader::parse(&old[..0x83]),
        Err(lsf_entry::Error::Descriptor)
    );
    new[0x50] = 1;
    assert_eq!(Loader::parse(&new), Err(lsf_entry::Error::Descriptor));
    // Segment table: count 2, pairs from word 6, one trailing word.
    let words: [u32; 15] = [
        0, 0x500, 0x37e00, 0x600, 2, 0, 10, 0, 20, 0, 300, 0, 400, 0, 7000,
    ];
    let table: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    assert_eq!(
        Segments::parse(&table),
        Ok(Segments {
            ucode_size: 0x500 + 10 + 20 + 7000,
            data_size: 0x600 + 300 + 400,
            bootloader_code_size: 0x500,
            bootloader_data_offset: 0x37e00,
            bootloader_data_size: 0x600,
        })
    );
    assert_eq!(
        Segments::parse(&table[..56]),
        Err(lsf_entry::Error::Descriptor)
    );
}

struct Firmware {
    netlist: Vec<u8>,
    bootloader: BTreeMap<&'static str, Vec<u8>>,
    metadata: BTreeMap<&'static str, Vec<u8>>,
    signature: BTreeMap<&'static str, Vec<u8>>,
    descriptor: BTreeMap<&'static str, Vec<u8>>,
    image: BTreeMap<&'static str, Vec<u8>>,
}

fn decoded(pack: &Pack<'_>, descriptor: u32, workspace: &mut Workspace) -> Vec<u8> {
    let record = pack.descriptor(descriptor).unwrap();
    let mut bytes = vec![0u8; record.header.decoded_size as usize];
    decode(&record, &mut bytes, workspace).unwrap();
    bytes
}

fn firmware(pack: &Pack<'_>, workspace: &mut Workspace) -> Firmware {
    let mut get = |descriptor| decoded(pack, descriptor, workspace);
    Firmware {
        netlist: get(gv100::NETLIST),
        bootloader: [
            ("FECS", get(gv100::FECS_BOOTLOADER)),
            ("GPCCS", get(gv100::GPCCS_BOOTLOADER)),
        ]
        .into(),
        metadata: [
            ("FECS", get(gv100::FECS_METADATA)),
            ("GPCCS", get(gv100::GPCCS_METADATA)),
        ]
        .into(),
        signature: [
            ("NVDEC", get(gv100::NVDEC_SIGNATURE)),
            ("GPCCS", get(gv100::GPCCS_SIGNATURE)),
            ("FECS", get(gv100::FECS_SIGNATURE)),
            ("PMU", get(gv100::PMU_SIGNATURE)),
            ("SEC2", get(gv100::SEC2_SIGNATURE)),
        ]
        .into(),
        descriptor: [
            ("NVDEC", get(gv100::NVDEC_SEGMENTS)),
            ("PMU", get(gv100::PMU_LOADER)),
            ("SEC2", get(gv100::SEC2_LOADER)),
        ]
        .into(),
        image: [
            ("NVDEC", get(gv100::NVDEC_IMAGE)),
            ("PMU", get(gv100::PMU_IMAGE)),
            ("SEC2", get(gv100::SEC2_IMAGE)),
        ]
        .into(),
    }
}

fn read_firmware() -> Vec<u8> {
    std::fs::read(std::env::var_os("NV_RS_GV100_FIRMWARE").expect("extract the container")).unwrap()
}

#[test]
fn gp104_release_retries_only_pending_grants() {
    let mut heap = placement::InternalHeap::<1>::new(0, 0x5000).unwrap();
    let page = placement::Request {
        size: 0x1000,
        alignment: 0x1000,
        small_pages: true,
    };
    let primary = heap.allocate(page).unwrap();
    let separator = heap.allocate(page).unwrap();
    let shadow = heap.allocate(page).unwrap();
    let lower = heap.allocate(page).unwrap();
    let mut regions = Gp104Regions::new(&mut heap, primary, shadow);

    // The only free range is below both images, separated by a live page.
    assert_eq!(regions.release(), Err(placement::Error::Capacity));
    regions.heap_mut().release(lower).unwrap();
    // Shadow now joins the free range; primary still needs a second slot.
    assert_eq!(regions.release(), Err(placement::Error::Capacity));
    let reused_shadow = regions.heap_mut().allocate(page).unwrap();
    assert_eq!(reused_shadow, shadow);
    let below = regions
        .heap_mut()
        .allocate(placement::Request {
            size: 0x2000,
            ..page
        })
        .unwrap();
    regions.release().unwrap();
    assert_eq!(regions.heap_mut().allocate(page).unwrap(), primary);
    regions.release().unwrap();
    assert!(heap.free_ranges().is_empty());
    heap.release(reused_shadow).unwrap();
    heap.release(separator).unwrap();
    heap.release(below).unwrap();
}

#[test]
fn nvdec_absence_and_alternate_selection_are_distinct() {
    use super::Firmware::{Gp104, Gv100};
    for chip in [Gp104, Gv100] {
        assert!(chip.records(None).unwrap().nvdec.is_none());
        assert!(chip.records(Some(1)).unwrap().nvdec.is_some());
    }
    assert!(matches!(
        Gv100.records(Some(0xffff_fffe)),
        Err(Error::Unsupported(Unsupported::NvdecAlternateRecords))
    ));
    let video = |word| {
        Gp104
            .records(Some(word))
            .unwrap()
            .nvdec
            .as_ref()
            .unwrap()
            .image
    };
    assert_eq!(video(0xffff_fffe), 0x1147148);
    assert_eq!(video(0xffff_ffff), 0x1147160);
}

#[test]
#[ignore = "set NV_RS_GP104_WPR_FIRMWARE to gp104-runtime.fw from extract_gv100_firmware.py --family gp104-runtime"]
fn gp104_images_match_the_original_with_and_without_nvdec() {
    let bytes = std::fs::read(std::env::var_os("NV_RS_GP104_WPR_FIRMWARE").unwrap()).unwrap();
    let pack = Pack::parse(&bytes).unwrap();
    let firmware = super::Firmware::Gp104;
    let mut workspace = Box::new(Workspace::new());
    // tools/check_gpu_wpr_blob_binary.py --gp104 at the modeled primary address.
    for (select, region_bytes, digest) in [
        (
            None,
            0xa0000,
            "43ef0c285dcf0a7111906240c2ec75d29eadf8c4891ebdd734fa52529dde1c36",
        ),
        (
            Some(0),
            0xe0000,
            "d8ca8a15087a1d4f578e07fb50fcd43553cf9d9152df2cf09a707b28aa6bedac",
        ),
        (
            Some(1),
            0xe0000,
            "1b45fc93d3a68d5dccd9729af0a2cef7b13d626e9a2e2bf3b880c6e72532b327",
        ),
    ] {
        let inputs = Inputs {
            region_base: 0,
            pmu_debug_word: 0,
            nvdec_select_word: select,
            pmu_hwcfg: 0x400e_0100,
            sec2_hwcfg: 0x2042_0100,
        };
        let mut scratch = vec![0; firmware.scratch_bytes(&pack, select).unwrap()];
        let mut image = vec![0xa5; 0xe0000];
        let mut composed = Composed::EMPTY;
        let primary = 0x1_defe_0000;
        let end = primary + region_bytes;
        let mut heap = crate::mmu::placement::InternalHeap::<4>::new(primary, end).unwrap();
        let before = heap;
        assert_eq!(
            super::stage_gp104(
                &mut heap,
                &pack,
                &inputs,
                &mut workspace,
                &mut scratch,
                &mut image,
                &mut composed,
            ),
            Err(Error::Placement(crate::mmu::placement::Error::NoSpace))
        );
        assert_eq!(heap, before);
        heap.initialize(primary - region_bytes, end).unwrap();
        let mut regions = super::stage_gp104(
            &mut heap,
            &pack,
            &inputs,
            &mut workspace,
            &mut scratch,
            &mut image,
            &mut composed,
        )
        .unwrap();
        assert_eq!(regions.primary_address(), primary);
        assert_eq!(regions.shadow_address(), primary - region_bytes);
        assert_eq!(regions.primary.bytes, region_bytes);
        assert_eq!(regions.shadow.bytes, region_bytes);
        assert!(regions.heap_mut().free_ranges().is_empty());
        regions.release().unwrap();
        assert_eq!(heap.free_ranges(), &[(primary - region_bytes, end)]);
        let expected = if select.is_some() {
            &TRACED_CLIENTS[..]
        } else {
            &TRACED_CLIENTS[1..]
        };
        assert_eq!(composed.count, expected.len());
        for (index, client) in expected.iter().enumerate() {
            assert_eq!(word(&image, index * WPR_HEADER_BYTES), client.0);
        }
        assert_eq!(word(&image, composed.count * WPR_HEADER_BYTES), u32::MAX);
        let (used, tail) = image.split_at(composed.total_bytes as usize);
        assert_eq!(sha256(used), digest);
        assert!(tail.iter().all(|&byte| byte == 0xa5));
    }
}

/// The image built from the real container for the traced V100: equal to the
/// image the original instructions compose, and equal to the trace of the
/// original driver in every offset, length and recorded payload.
#[test]
#[ignore = "requires the GV100 firmware container"]
fn gv100_blob_equals_the_original_and_the_trace() {
    let bytes = read_firmware();
    let pack = Pack::parse(&bytes).unwrap();
    let mut workspace = Box::new(Workspace::new());
    let mut scratch = vec![0u8; gv100_scratch_bytes(&pack).unwrap()];
    let mut output = vec![0xa5u8; 0xe0000];
    let composed =
        compose_gv100(&pack, &TRACED, &mut workspace, &mut scratch, &mut output).unwrap();
    assert_eq!(composed.total_bytes, 0xc1000);
    assert_eq!(composed.request.allocation_bytes, 0xe0000);
    assert_eq!(composed.request.alignment, 0x20000);
    assert_eq!(composed.request.attributes, [12, 12]);
    let blob = &output[..0xc1000];
    // (a) The original instructions' image.
    assert_eq!(sha256(blob), TRACED_BLOB_SHA256);
    if let Some(path) = std::env::var_os("NV_RS_WPR_BLOB") {
        assert!(std::fs::read(path).unwrap() == blob);
    }
    // (b) The trace of the original driver.
    assert_eq!(composed.count, 5);
    let mut covered = vec![false; blob.len()];
    for (index, traced) in TRACED_CLIENTS.iter().enumerate() {
        let (falcon_id, header, lsb, descriptor, image, bytes, digest) = *traced;
        let placed = composed.clients[index].unwrap();
        assert_eq!(placed.falcon_id, falcon_id);
        assert_eq!(index as u32 * 24, header);
        assert_eq!(placed.placement.lsb_offset, lsb);
        assert_eq!(placed.placement.image_offset, image);
        assert_eq!(placed.image_bytes, bytes);
        assert_eq!(
            placed
                .boot_descriptor
                .then_some(placed.placement.bootloader_data_offset),
            descriptor
        );
        assert_eq!(
            sha256(&blob[image as usize..(image + bytes) as usize]),
            digest
        );
        for (start, length) in [(header, 24), (lsb, 240), (image, bytes)]
            .into_iter()
            .chain(descriptor.map(|offset| (offset, 84)))
        {
            covered[start as usize..(start + length) as usize].fill(true);
        }
    }
    assert_eq!(word(blob, 0x78), u32::MAX);
    covered[0x78..0x7c].fill(true);
    // Bytes the original never wrote are zero.
    assert!(blob
        .iter()
        .zip(&covered)
        .all(|(byte, covered)| *covered || *byte == 0));
    assert!(output[0xc1000..].iter().all(|byte| *byte == 0xa5));
    // The SEC2 boot descriptor as hardware later received it.
    let sec2: Vec<u32> = (0..21)
        .map(|index| word(blob, 0xc0f00 + 4 * index))
        .collect();
    assert_eq!(sec2, TRACED_SEC2_DESCRIPTOR);
    // The PMU argument block at DMEM 0xffd0 (transcript line 147434).
    assert_eq!(word(blob, 0x8e700 + 0x4c), 1);
    assert_eq!(word(blob, 0x8e700 + 0x50), 0xffd0);

    // Refused selections and resource errors.
    let mut inputs = TRACED;
    inputs.nvdec_select_word = Some(0xffff_fffe);
    assert_eq!(
        compose_gv100(&pack, &inputs, &mut workspace, &mut scratch, &mut output),
        Err(Error::Unsupported(Unsupported::NvdecAlternateRecords))
    );
    let short = scratch.len() - 1;
    assert_eq!(
        compose_gv100(
            &pack,
            &TRACED,
            &mut workspace,
            &mut scratch[..short],
            &mut output
        ),
        Err(Error::Scratch)
    );
    assert_eq!(
        compose_gv100(
            &pack,
            &TRACED,
            &mut workspace,
            &mut scratch,
            &mut output[..0xc0fff]
        ),
        Err(Error::Output)
    );
}

#[test]
#[ignore = "requires the GV100 firmware container"]
fn gv100_without_nvdec_writes_four_signed_clients() {
    let bytes = read_firmware();
    let pack = Pack::parse(&bytes).unwrap();
    let mut workspace = Box::new(Workspace::new());
    let mut scratch = vec![0u8; gv100_scratch_bytes(&pack).unwrap()];
    let mut output = vec![0xa5u8; 0xe0000];
    let inputs = Gv100Inputs {
        nvdec_select_word: None,
        ..TRACED
    };
    let composed =
        compose_gv100(&pack, &inputs, &mut workspace, &mut scratch, &mut output).unwrap();
    assert_eq!(composed.count, 4);
    assert_eq!(composed.total_bytes, 0x8_8000);
    // Original _nv043215rm with NVDEC absent from the registration list.
    assert_eq!(
        sha256(&output[..composed.total_bytes as usize]),
        "35c99c7f53d04097b7c78b52657b74770362f39a04ad3412a1b7d4a10808837c"
    );
    assert_eq!(
        u64::from(composed.request.allocation_bytes),
        crate::mmu::placement::WPR_REQUEST_GV100_WITHOUT_NVDEC.size
    );
    for (index, traced) in TRACED_CLIENTS[1..].iter().enumerate() {
        let placed = composed.clients[index].unwrap();
        let start = placed.placement.image_offset as usize;
        assert_eq!(placed.falcon_id, traced.0);
        assert_eq!(word(&output, index * 24), traced.0);
        assert_eq!(
            sha256(&output[start..start + placed.image_bytes as usize]),
            traced.6
        );
    }
    assert_eq!(word(&output, 4 * 24), u32::MAX);
}

fn parse_inputs(text: &str) -> BTreeMap<String, String> {
    text.split(' ')
        .filter(|item| !item.is_empty())
        .map(|item| {
            let (key, value) = item.split_once('=').unwrap();
            (String::from(key), String::from(value))
        })
        .collect()
}

fn number(inputs: &BTreeMap<String, String>, key: &str) -> u64 {
    u64::from_str_radix(&inputs[key], 16).unwrap()
}

fn engine<'a>(netlist: &Netlist<'a>, code: u32, data: u32, lengths: (usize, usize)) -> Engine<'a> {
    let segment = |id: u32, length: usize| {
        let region = netlist.get(id).unwrap();
        Segment {
            region: Region {
                id,
                offset: region.offset,
                bytes: &region.bytes[..length],
            },
            rounded_bytes: (length as u32 + 3) & !3,
        }
    };
    Engine {
        instructions: segment(code, lengths.0),
        data: segment(data, lengths.1),
    }
}

/// Every case of the original-instruction oracle: the same clients, policy,
/// addresses, lengths and descriptor words give the same image.
#[test]
#[ignore = "requires the original WPR image oracle and the GV100 firmware container"]
fn compare_original_wpr_blob() {
    let oracle = std::fs::read_to_string(
        std::env::var_os("NV_RS_WPR_BLOB_ORACLE").expect("run the oracle harness first"),
    )
    .unwrap();
    let bytes = read_firmware();
    let pack = Pack::parse(&bytes).unwrap();
    let mut workspace = Box::new(Workspace::new());
    let firmware = firmware(&pack, &mut workspace);
    let netlist = Netlist::parse(
        &firmware.netlist,
        gr_netlist::Limits {
            max_bytes: firmware.netlist.len(),
            max_regions: 4096,
        },
    )
    .unwrap();
    let mut output = vec![0u8; 0x200000];
    let mut scratch = vec![0u8; gv100_scratch_bytes(&pack).unwrap()];
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let (mut composed_rows, mut service_rows, mut refused_rows) = (0, 0, 0);
    for (line, row) in oracle.lines().enumerate() {
        let fields: Vec<&str> = row.split('|').collect();
        let [kind, inputs, status, count, total, request, written, digest, clients, diagnostics, _services] =
            fields[..]
        else {
            panic!("line {line}: malformed");
        };
        let inputs = parse_inputs(inputs);
        let flag = |key: &str| number(&inputs, key) != 0;
        let list = |key: &str| -> Vec<&str> {
            inputs[key]
                .split(',')
                .filter(|item| !item.is_empty())
                .collect()
        };
        *counts.entry(String::from(kind)).or_default() += 1;
        let status: Vec<u32> = status
            .split(':')
            .map(|value| u32::from_str_radix(value, 16).unwrap())
            .collect();
        // Services outside the composition: a multi-GPU group makes the
        // image copy fail, and the PMU object's function can fail the write.
        if flag("sli") || flag("pmu_child") {
            assert_ne!(status, [0, 0, 0], "line {line}");
            service_rows += 1;
            continue;
        }
        let gv100_inputs = Gv100Inputs {
            region_base: number(&inputs, "base"),
            pmu_debug_word: number(&inputs, "r10ac08") as u32,
            nvdec_select_word: Some(number(&inputs, "r21644") as u32),
            pmu_hwcfg: number(&inputs, "r10a108") as u32,
            sec2_hwcfg: number(&inputs, "r87108") as u32,
        };
        if gv100_inputs
            .nvdec_select_word
            .is_some_and(|word| word & 1 == 0)
        {
            // Other NVDEC records, which the container does not carry.
            assert_eq!(
                compose_gv100(
                    &pack,
                    &gv100_inputs,
                    &mut workspace,
                    &mut scratch,
                    &mut output
                ),
                Err(Error::Unsupported(Unsupported::NvdecAlternateRecords)),
                "line {line}"
            );
            assert!(!clients.contains("NVDEC:") || digest != TRACED_BLOB_SHA256);
            refused_rows += 1;
            continue;
        }
        let skip = list("skip");
        let lazy = list("lazy");
        let patches: Vec<(&str, &str, u32)> = list("patch")
            .into_iter()
            .map(|item| {
                let (target, value) = item.split_once('=').unwrap();
                let (name, field) = target.split_once('.').unwrap();
                (name, field, u32::from_str_radix(value, 16).unwrap())
            })
            .collect();
        let policy = |name: &str, default: bool| Policy {
            bootstrap_owner: BootstrapOwner::from_acr_fields(flag("a388"), flag("a37f")),
            falcon_3a2: if lazy.contains(&name) {
                true
            } else if lazy.iter().any(|item| item.strip_prefix('-') == Some(name)) {
                false
            } else {
                default
            },
            owner_513: flag("s513"),
        };
        let signature_bytes = |name: &str| {
            let mut bytes = firmware.signature[name].clone();
            for (_, field, _) in patches.iter().filter(|patch| patch.0 == name) {
                match *field {
                    "sig0" => bytes[..32].fill(0),
                    "sig1" => bytes[32..64].fill(0),
                    _ => {}
                }
            }
            bytes
        };
        let signatures: BTreeMap<&str, Vec<u8>> = ["NVDEC", "GPCCS", "FECS", "PMU", "SEC2"]
            .into_iter()
            .map(|name| (name, signature_bytes(name)))
            .collect();
        let length = |name: &str| {
            patches
                .iter()
                .find(|patch| patch.0 == name && patch.1 == "len")
                .map_or(firmware.image[name].len() as u32, |patch| patch.2)
        };
        let loader = |name: &str| {
            let mut loader = Loader::parse(&firmware.descriptor[name]).unwrap();
            for (_, field, value) in patches.iter().filter(|patch| patch.0 == name) {
                let target = match *field {
                    "d58" => &mut loader.bootloader_size,
                    "d5c" => &mut loader.bootloader_imem_offset,
                    "d64" => &mut loader.app_start,
                    "d68" => &mut loader.app_size,
                    "d70" => &mut loader.app_entry,
                    "d78" => &mut loader.code_offset,
                    "d7c" => &mut loader.code_size,
                    "d80" => &mut loader.data_offset,
                    "d84" => &mut loader.data_size,
                    "len" | "sig0" | "sig1" => continue,
                    other => panic!("line {line}: field {other}"),
                };
                *target = *value;
            }
            loader
        };
        let mut segments = firmware.descriptor["NVDEC"].clone();
        for (_, field, value) in patches.iter().filter(|patch| patch.0 == "NVDEC") {
            if let Some(offset) = field.strip_prefix('d') {
                let offset = usize::from_str_radix(offset, 16).unwrap();
                segments[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
        }
        let images = Images {
            fecs: engine(
                &netlist,
                1,
                0,
                (
                    number(&inputs, "fc") as usize,
                    number(&inputs, "fd") as usize,
                ),
            ),
            gpccs: engine(
                &netlist,
                3,
                2,
                (
                    number(&inputs, "gc") as usize,
                    number(&inputs, "gd") as usize,
                ),
            ),
            netlist_slot: gv100::NETLIST_SLOT,
        };
        let plan = |kind, name: &'static str| {
            Plan::selected_gv100(
                &images,
                kind,
                Assets {
                    bootloader: &firmware.bootloader[name],
                    metadata: &firmware.metadata[name],
                    signature: &signatures[name],
                },
                1,
                false,
            )
        };
        let (fecs, gpccs) = (plan(Kind::Fecs, "FECS"), plan(Kind::Gpccs, "GPCCS"));
        let mut list: Vec<Client<'_>> = Vec::new();
        let present = |name: &str| !skip.contains(&name);
        let parsed = |name: &str| Signature::parse(&signatures[name]).unwrap();
        if present("NVDEC") {
            list.push(Client {
                entry: Entry::from_segments(
                    parsed("NVDEC"),
                    Segments::parse(&segments).unwrap(),
                    length("NVDEC"),
                    policy("NVDEC", true),
                ),
                image: Image::Bytes(&firmware.image["NVDEC"]),
                dma_context: 0,
                arguments: None,
                required: false,
            });
        }
        for (name, plan) in [("GPCCS", &gpccs), ("FECS", &fecs)] {
            if present(name) {
                let plan = plan
                    .as_ref()
                    .unwrap_or_else(|error| panic!("line {line}: {error:?}"));
                list.push(Client {
                    entry: Entry::from_plan(plan, policy(name, true)),
                    image: Image::Assembled(plan),
                    dma_context: 0,
                    arguments: None,
                    required: false,
                });
            }
        }
        list.push(Client {
            entry: Entry::from_loader(
                parsed("PMU"),
                loader("PMU"),
                length("PMU"),
                policy("PMU", false),
            ),
            image: Image::Bytes(&firmware.image["PMU"]),
            dma_context: 0,
            arguments: Some(
                dmem_bytes(gv100_inputs.pmu_hwcfg).wrapping_sub(gv100::PMU_ARGUMENT_BYTES),
            ),
            required: true,
        });
        if present("SEC2") {
            list.push(Client {
                entry: Entry::from_loader(
                    parsed("SEC2"),
                    loader("SEC2"),
                    length("SEC2"),
                    policy("SEC2", true),
                ),
                image: Image::Bytes(&firmware.image["SEC2"]),
                dma_context: gv100::SEC2_DMA_CONTEXT,
                arguments: Some(
                    dmem_bytes(gv100_inputs.sec2_hwcfg).wrapping_sub(gv100::SEC2_ARGUMENT_BYTES),
                ),
                required: true,
            });
        }
        let debug_mode = gv100_inputs.pmu_debug_word & 0x10_0000 != 0;
        let result = compose(
            &mut list,
            gv100_inputs.region_base,
            debug_mode,
            &mut workspace,
            &mut output,
        );
        if status != [0, 0, 0] {
            // The original fails in InitLocked when a required client has no
            // signature for the mode: its lookup finds no Falcon (0x57).
            assert_eq!(status, [0x57, 0, 0], "line {line}");
            assert!(
                matches!(result, Err(Error::Unsigned(FALCON_PMU | FALCON_SEC2))),
                "line {line}: {result:?}"
            );
            refused_rows += 1;
            continue;
        }
        let composed = result.unwrap_or_else(|error| panic!("line {line}: {error:?}"));
        // The original logs one message per Falcon it leaves out for want of
        // a signature, and nothing else in a successful build.
        assert_eq!(
            usize::from_str_radix(diagnostics, 16).unwrap(),
            list.len() - composed.count,
            "line {line}"
        );
        let total = usize::from_str_radix(total, 16).unwrap();
        assert_eq!(composed.total_bytes as usize, total, "line {line}");
        assert_eq!(
            composed.count,
            usize::from_str_radix(count, 16).unwrap(),
            "line {line}"
        );
        let blob = &output[..total];
        // Headers and descriptors first, for a readable failure.
        let names = [
            (0, "PMU"),
            (2, "FECS"),
            (3, "GPCCS"),
            (4, "NVDEC"),
            (7, "SEC2"),
        ];
        let expected: Vec<&str> = clients.split(' ').collect();
        assert_eq!(expected.len(), composed.count, "line {line}");
        let mut order = Vec::new();
        for (index, item) in expected.iter().enumerate() {
            let part: Vec<&str> = item.split(':').collect();
            let placed = composed.clients[index].unwrap();
            let name = names
                .iter()
                .find(|(id, _)| *id == placed.falcon_id)
                .unwrap()
                .1;
            assert_eq!(name, part[0], "line {line}");
            assert_eq!(
                hex(&blob[index * 24..index * 24 + 24]),
                part[1],
                "line {line} {name} WPR"
            );
            let lsb = placed.placement.lsb_offset as usize;
            assert_eq!(
                hex(&blob[lsb..lsb + 240]),
                part[2],
                "line {line} {name} LSB"
            );
            let descriptor = placed.placement.bootloader_data_offset as usize;
            if placed.boot_descriptor {
                assert_eq!(
                    hex(&blob[descriptor..descriptor + 84]),
                    part[3],
                    "line {line} {name} descriptor"
                );
            } else {
                assert_eq!(part[3], "", "line {line}");
            }
            assert_eq!(
                placed.placement.image_offset,
                u32::from_str_radix(part[4], 16).unwrap(),
                "line {line}"
            );
            assert_eq!(
                placed.image_bytes,
                u32::from_str_radix(part[5], 16).unwrap()
            );
            // The original's writes, in its order.
            order.push(format!("c{:x}+18", index * 24));
            order.push(format!("c{lsb:x}+f0"));
            if placed.boot_descriptor {
                order.push(format!("c{descriptor:x}+54"));
            }
            if placed.image_bytes >= 4 {
                order.push(format!(
                    "s{:x}+{:x}",
                    placed.placement.image_offset,
                    placed.image_bytes & !3
                ));
            }
        }
        order.push(format!("s{:x}+4", composed.count * 24));
        assert_eq!(order.join(","), written, "line {line}");
        let request: Vec<u32> = request
            .split(',')
            .map(|value| u32::from_str_radix(value, 16).unwrap())
            .collect();
        assert_eq!(
            request,
            [
                1,
                composed.request.allocation_bytes,
                composed.request.alignment,
                composed.request.attributes[0],
                composed.request.attributes[1]
            ],
            "line {line}"
        );
        assert_eq!(sha256(blob), digest, "line {line}");
        // The front end gives the same image where it applies.
        if skip.is_empty()
            && lazy.is_empty()
            && patches.is_empty()
            && !flag("a388")
            && flag("a37f")
            && !flag("s513")
            && inputs["fc"] == format!("{:x}", netlist.get(1).unwrap().bytes.len())
            && inputs["fd"] == format!("{:x}", netlist.get(0).unwrap().bytes.len())
            && inputs["gc"] == format!("{:x}", netlist.get(3).unwrap().bytes.len())
            && inputs["gd"] == format!("{:x}", netlist.get(2).unwrap().bytes.len())
        {
            let mut second = vec![0xa5u8; total];
            let again = compose_gv100(
                &pack,
                &gv100_inputs,
                &mut workspace,
                &mut scratch,
                &mut second,
            )
            .unwrap_or_else(|error| panic!("line {line}: {error:?}"));
            assert_eq!(again, composed, "line {line}");
            assert!(second == blob, "line {line}");
        }
        composed_rows += 1;
    }
    std::println!(
        "{} oracle rows {counts:?}: {composed_rows} images equal, {refused_rows} refusals \
         equal, {service_rows} service failures outside the composition",
        oracle.lines().count()
    );
    assert!(composed_rows > 100);
}

/// A made-up GP100 record: descriptor address and stored bytes, none of them NVIDIA's.
type Gp100Row = (u32, Vec<u8>);

/// The PMU configuration word of a Tesla P100: 48 KiB of IMEM, 40 KiB of DMEM.
const GP100_HWCFG: u32 = 0x400d_40c0;
/// `Loader` words at 0x58, 0x5c, 0x64, 0x68, 0x70, 0x78, 0x7c, 0x80 and 0x84 of a layout.
const GP100_PMU_WORDS: [u32; 9] = [0x180, 0xb000, 0x200, 0x600, 0x10, 0, 0x400, 0x400, 0x200];

fn gp100_pmu_layout(words: [u32; 9]) -> Vec<u8> {
    let mut layout = vec![0u8; 0x88];
    layout[8..12].copy_from_slice(&4u32.to_le_bytes());
    for (offset, word) in [0x58, 0x5c, 0x64, 0x68, 0x70, 0x78, 0x7c, 0x80, 0x84]
        .into_iter()
        .zip(words)
    {
        layout[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
    }
    layout
}

fn gp100_rows() -> Vec<Gp100Row> {
    // Region ids 0..=3: FECS data and code, GPCCS data and code.
    let regions: [&[u8]; 4] = [
        &[0xf0; 0x120],
        &[0xf1; 0x1f0],
        &[0xc0; 0x80],
        &[0xc1; 0x100],
    ];
    let mut netlist = Vec::from([0u8; 4]);
    netlist.extend_from_slice(&4u32.to_le_bytes());
    let mut offset = 8 + 12 * regions.len();
    for (id, region) in regions.iter().enumerate() {
        for value in [id, region.len(), offset] {
            netlist.extend_from_slice(&(value as u32).to_le_bytes());
        }
        offset += region.len();
    }
    netlist.extend(regions.concat());
    let metadata = |start: u32| {
        let mut bytes = vec![0u8; 24];
        bytes[..4].copy_from_slice(&start.to_le_bytes());
        bytes[12..16].copy_from_slice(&0x1c0u32.to_le_bytes());
        bytes
    };
    let signature = |falcon_id| synthetic_signature(falcon_id, Some(2)).to_vec();
    let Records {
        netlist: graphics,
        fecs,
        gpccs,
        pmu,
        ..
    } = &GP100_RECORDS;
    vec![
        (pmu.layout, gp100_pmu_layout(GP100_PMU_WORDS)),
        (pmu.image, (0..0x800u32).map(|n| n as u8 | 1).collect()),
        (pmu.signature, signature(FALCON_PMU)),
        (*graphics, netlist),
        (fecs.image, vec![0xfb; 0x200]),
        (fecs.layout, metadata(0x5e)),
        (fecs.signature, signature(FALCON_FECS)),
        (gpccs.image, vec![0xcb; 0x200]),
        (gpccs.layout, metadata(0x34)),
        (gpccs.signature, signature(FALCON_GPCCS)),
    ]
}

fn gp100_pack(rows: &[Gp100Row]) -> Vec<u8> {
    let rows: Vec<_> = rows
        .iter()
        .map(|(descriptor, bytes)| (*descriptor, 0, 0, bytes.len() as u32, 2, &bytes[..]))
        .collect();
    crate::gpu::firmware_pack::tests::build(&rows)
}

/// The rows with one record replaced.
fn gp100_with(descriptor: u32, bytes: Vec<u8>) -> Vec<Gp100Row> {
    let mut rows = gp100_rows();
    rows.iter_mut().find(|row| row.0 == descriptor).unwrap().1 = bytes;
    rows
}

const GP100_INPUTS: Gp100Inputs = Gp100Inputs {
    region_base: 0x3_fff0_0000,
    pmu_debug_word: 0,
    pmu_hwcfg: GP100_HWCFG,
};

fn gp100_compose(pack: &[u8], inputs: &Gp100Inputs, output: &mut [u8]) -> Result<Composed, Error> {
    let pack = Pack::parse(pack).unwrap();
    let mut scratch = vec![0xa5; gp100_scratch_bytes(&pack)?];
    let mut composed = Composed::EMPTY;
    let mut workspace = Box::new(Workspace::new());
    compose_gp100_into(
        &pack,
        inputs,
        &mut workspace,
        &mut scratch,
        output,
        &mut composed,
    )?;
    Ok(composed)
}

#[test]
fn gp100_image_holds_lazy_graphics_and_the_pmu_that_owns_them() {
    let rows = gp100_rows();
    let mut output = vec![0xa5u8; 0x8000];
    let composed = gp100_compose(&gp100_pack(&rows), &GP100_INPUTS, &mut output).unwrap();
    assert_eq!(composed.count, 3);
    assert_eq!(composed.total_bytes, 0x4000);
    assert!(output[0x4000..].iter().all(|byte| *byte == 0xa5));

    // Falcon id, LSB header offset, bootstrap owner (0 is the PMU), lazy, version, status.
    let headers = [
        [FALCON_GPCCS, 0x300, 0, 1, 2, 1],
        [FALCON_FECS, 0x1500, 0, 1, 2, 1],
        [FALCON_PMU, 0x2700, 0, 0, 2, 1],
    ];
    for (index, header) in headers.iter().enumerate() {
        for (field, expected) in header.iter().enumerate() {
            assert_eq!(word(&output, index * 24 + field * 4), *expected);
        }
        assert_eq!(composed.clients[index].unwrap().falcon_id, header[0]);
    }
    assert_eq!(word(&output, 72), u32::MAX);

    // GPCCS: boot loader, code and data, each on a 256-byte boundary.
    assert_eq!(output[0x1000..0x1200], [0xcb; 0x200]);
    assert_eq!(output[0x1200..0x1300], [0xc1; 0x100]);
    assert_eq!(output[0x1300..0x1380], [0xc0; 0x80]);
    assert_eq!(output[0x1380..0x1400], [0; 0x80]);
    // FECS.
    assert_eq!(output[0x2000..0x2200], [0xfb; 0x200]);
    assert_eq!(output[0x2200..0x23f0], [0xf1; 0x1f0]);
    assert_eq!(output[0x2400..0x2520], [0xf0; 0x120]);
    // The PMU image and the IMEM offset a loader reads its boot vector from.
    assert_eq!(output[0x3000..0x3800], rows[1].1);
    assert_eq!(word(&output, 0x2700 + 192 + 16), 0xb000);
    // Its boot descriptor: the address of the code, and one argument block at the end of DMEM.
    let pmu = composed.clients[2].unwrap().placement;
    let descriptor = pmu.bootloader_data_offset as usize;
    assert_eq!(descriptor, 0x3800);
    assert_eq!(word(&output, descriptor + 9 * 4), 0xfff0_3200);
    assert_eq!(word(&output, descriptor + 10 * 4), 3);
    assert_eq!(word(&output, descriptor + 19 * 4), 1);
    assert_eq!(word(&output, descriptor + 20 * 4), 0xa000 - 0x30);
}

#[test]
fn gp100_pack_of_an_older_extractor_is_named() {
    let old = Err(Error::Unsupported(Unsupported::Gp100GraphicsRecords));
    let compose = |rows: &[Gp100Row]| {
        let mut output = vec![0; 0x4000];
        gp100_compose(&gp100_pack(rows), &GP100_INPUTS, &mut output)
    };
    let rows = gp100_rows();
    compose(&rows).unwrap();
    // The older file has the PMU layout and image and none of the others.
    assert_eq!(compose(&rows[..2]), old);
    for missing in 0..rows.len() {
        let mut rows = rows.clone();
        rows.remove(missing);
        assert_eq!(compose(&rows), old, "without record {missing}");
    }
    let text = std::str::from_utf8(GP100_OLD_PACK_LOG).unwrap();
    assert_eq!(text.find('\0'), Some(text.len() - 1));
    for part in ["gp100.fw", "--family gp100", "docs/INSTALL.md"] {
        assert!(text.contains(part), "{part}");
    }
}

#[test]
fn gp100_stored_records_can_be_checked_without_making_the_image() {
    let check = |rows: &[Gp100Row]| {
        let bytes = gp100_pack(rows);
        check_gp100_stored_records(&Pack::parse(&bytes).unwrap())
    };
    assert_eq!(check(&gp100_rows()), Ok(()));
    let Records {
        fecs, gpccs, pmu, ..
    } = &GP100_RECORDS;
    for descriptor in [
        fecs.layout,
        gpccs.layout,
        fecs.signature,
        gpccs.signature,
        pmu.signature,
    ] {
        let refused = Err(Error::RecordSize(descriptor));
        assert_eq!(check(&gp100_with(descriptor, vec![0; 28])), refused);
    }
    // Every record has the right size here, but two Falcons have each other's signature.
    let swapped = synthetic_signature(FALCON_GPCCS, Some(2)).to_vec();
    let refused = Err(Error::RecordSize(fecs.signature));
    assert_eq!(check(&gp100_with(fecs.signature, swapped)), refused);
}

#[test]
fn gp100_pmu_layout_must_fit_the_image_and_the_falcon() {
    const IMAGE: u32 = 0x800;
    let imem = imem_bytes(GP100_HWCFG);
    assert_eq!(imem, 0xc000);
    let parse = |words, image| gp100_pmu_loader(&gp100_pmu_layout(words), image, GP100_HWCFG);
    assert!(parse(GP100_PMU_WORDS, IMAGE).is_ok());
    let refused = Err(Error::Layout(GP100_RECORDS.pmu.layout));
    for (index, value) in [
        // Boot loader: none, longer than the image, a size that does not round up.
        (0, 0),
        (0, IMAGE + 1),
        (0, u32::MAX),
        // Its IMEM offset past the IMEM, or so high that its last block ends past it.
        (1, imem),
        (1, imem - 0x1ff),
        (1, u32::MAX),
        // Application: past the image at either end, none, an overflowing range.
        (2, 0x201),
        (2, u32::MAX),
        (3, 0x601),
        (3, 0),
        // Code and data past the application.
        (5, 0x201),
        (6, 0x601),
        (7, 0x401),
        (8, 0x201),
        (8, u32::MAX),
    ] {
        let mut words = GP100_PMU_WORDS;
        words[index] = value;
        assert_eq!(parse(words, IMAGE), refused, "word {index} = {value:#x}");
    }
    // A boot loader whose last block ends with the IMEM.
    let mut words = GP100_PMU_WORDS;
    words[1] = imem - 0x200;
    assert!(parse(words, IMAGE).is_ok());
    // A boot loader that fits its image but not the IMEM once its size is rounded up.
    let mut words = GP100_PMU_WORDS;
    (words[0], words[1]) = (imem, 0);
    assert!(parse(words, 0x1_0000).is_ok());
    words[0] = imem + 1;
    assert_eq!(parse(words, 0x1_0000), refused);
    // Data that ends at the argument block, and data that reaches into it. The application and the
    // image have room for both.
    let room = dmem_bytes(GP100_HWCFG) - gv100::PMU_ARGUMENT_BYTES;
    assert_eq!(room, 0xa000 - 0x30);
    let mut words = GP100_PMU_WORDS;
    (words[3], words[8]) = (0xf000, room);
    assert!(parse(words, 0x1_0000).is_ok());
    words[8] = room + 1;
    assert_eq!(parse(words, 0x1_0000), refused);

    // The composer applies the check, and wants room for the argument block in DMEM.
    let mut output = vec![0; 0x4000];
    let mut words = GP100_PMU_WORDS;
    words[3] = 0x601;
    let rows = gp100_with(GP100_RECORDS.pmu.layout, gp100_pmu_layout(words));
    let composed = gp100_compose(&gp100_pack(&rows), &GP100_INPUTS, &mut output);
    assert_eq!(composed.map(|_| ()), refused.map(|_: Loader| ()));
    for pmu_hwcfg in [0, GP100_HWCFG & 0x1ff] {
        let inputs = Gp100Inputs {
            pmu_hwcfg,
            ..GP100_INPUTS
        };
        let composed = gp100_compose(&gp100_pack(&gp100_rows()), &inputs, &mut output);
        assert_eq!(composed.map(|_| ()), refused.map(|_: Loader| ()));
    }
}

#[test]
fn gp100_refuses_swapped_unsigned_and_oversized_clients() {
    let mut output = vec![0; 0x4000];
    let mut compose = |rows: &[Gp100Row], inputs: &Gp100Inputs| {
        gp100_compose(&gp100_pack(rows), inputs, &mut output).map(|composed| composed.count)
    };
    let pmu = &GP100_RECORDS.pmu;
    let fecs = &GP100_RECORDS.fecs;
    let swapped = synthetic_signature(FALCON_GPCCS, Some(2)).to_vec();
    assert_eq!(
        compose(&gp100_with(pmu.signature, swapped.clone()), &GP100_INPUTS),
        Err(Error::RecordSize(pmu.signature))
    );
    assert_eq!(
        compose(&gp100_with(fecs.signature, swapped), &GP100_INPUTS),
        Err(Error::Image(lsf_image::Error::Signature))
    );
    // Production keys only: fine on a production board, refused on a debug board.
    for (falcon_id, client) in [
        (FALCON_PMU, pmu),
        (FALCON_FECS, fecs),
        (FALCON_GPCCS, &GP100_RECORDS.gpccs),
    ] {
        let mut signature = synthetic_signature(falcon_id, Some(2)).to_vec();
        signature[32..64].fill(0);
        let rows = gp100_with(client.signature, signature);
        assert_eq!(compose(&rows, &GP100_INPUTS), Ok(3));
        let debug = Gp100Inputs {
            pmu_debug_word: 0x10_0000,
            ..GP100_INPUTS
        };
        assert_eq!(compose(&rows, &debug), Err(Error::Unsigned(falcon_id)));
    }

    let bytes = gp100_pack(&gp100_rows());
    let short = gp100_compose(&bytes, &GP100_INPUTS, &mut vec![0; 0x3fff]);
    assert_eq!(short, Err(Error::Output));
    let pack = Pack::parse(&bytes).unwrap();
    let mut scratch = vec![0; gp100_scratch_bytes(&pack).unwrap() - 1];
    let mut composed = Composed::EMPTY;
    assert_eq!(
        compose_gp100_into(
            &pack,
            &GP100_INPUTS,
            &mut Box::new(Workspace::new()),
            &mut scratch,
            &mut vec![0; 0x4000],
            &mut composed,
        ),
        Err(Error::Scratch)
    );
}

/// The image from the real container. It prints the digest and compares nothing with stock.
#[test]
#[ignore = "set NV_RS_GP100_FIRMWARE to gp100.fw from extract_gv100_firmware.py --family gp100"]
fn gp100_image_from_the_extracted_records() {
    let bytes = std::fs::read(std::env::var_os("NV_RS_GP100_FIRMWARE").unwrap()).unwrap();
    let pack = Pack::parse(&bytes).unwrap();
    assert_eq!(pack.len(), 24);
    let mut output = vec![0xa5; 0x10_0000];
    let composed = gp100_compose(&bytes, &GP100_INPUTS, &mut output).unwrap();
    let mut workspace = Box::new(Workspace::new());
    let pmu = decoded(&pack, GP100_RECORDS.pmu.image, &mut workspace);
    let placed: Vec<Placed> = composed.clients.into_iter().flatten().collect();
    let ids: Vec<u32> = placed.iter().map(|client| client.falcon_id).collect();
    assert_eq!(ids, [FALCON_GPCCS, FALCON_FECS, FALCON_PMU]);
    let start = placed[2].placement.image_offset as usize;
    assert_eq!(sha256(&output[start..start + pmu.len()]), sha256(&pmu));
    for client in &placed {
        std::println!("{client:x?}");
    }
    let used = &output[..composed.total_bytes as usize];
    std::println!("{:#x} bytes, sha256 {}", used.len(), sha256(used));
}

#[test]
fn gp104_gr_record_predicates_distinguish_none_partial_and_complete() {
    let check = |descs: &[u32], any: bool, all: bool| {
        let rows: Vec<_> = descs
            .iter()
            .map(|&d| (d, 0, 0, 4u32, 0u32, &[0u8; 4][..]))
            .collect();
        let bytes = crate::gpu::firmware_pack::tests::build(&rows);
        let p = Pack::parse(&bytes).unwrap();
        assert_eq!(
            (has_any_gp104_gr_record(&p), has_all_gp104_gr_records(&p)),
            (any, all)
        );
    };
    check(&[crate::gpu::gp106_wpr::PMU_IMAGE], false, false);
    for &desc in &GP104_GR_RECORDS {
        check(&[desc], true, false);
    }
    for skip in 0..GP104_GR_RECORDS.len() {
        let sub: Vec<u32> = GP104_GR_RECORDS
            .iter()
            .enumerate()
            .filter_map(|(i, &d)| (i != skip).then_some(d))
            .collect();
        check(&sub, true, false);
    }
    check(&GP104_GR_RECORDS, true, true);
}
