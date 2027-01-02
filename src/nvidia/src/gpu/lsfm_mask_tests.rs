extern crate std;
use super::*;
use std::{collections::BTreeMap, string::String, vec::Vec};

#[derive(Default)]
struct Model {
    registry: BTreeMap<String, u32>,
    registers: BTreeMap<u32, u32>,
    asked: Vec<&'static str>,
    reads: Vec<u32>,
    diagnostics: u32,
}
impl Registry for Model {
    fn registry_dword(&mut self, key: &'static str) -> Result<Option<u32>, NvStatus> {
        self.asked.push(key);
        Ok(self.registry.get(key).copied())
    }
}
impl RegisterIo for Model {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.reads.push(offset);
        self.registers
            .get(&offset)
            .copied()
            .ok_or(NvStatus::INVALID_ARGUMENT)
    }
    fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
        Err(NvStatus::INVALID_ARGUMENT)
    }
}
impl Diagnostics for Model {
    fn log(&mut self, _module: u32, _location: u32) -> Result<(), NvStatus> {
        self.diagnostics += 1;
        Ok(())
    }
    fn assert_failed(&mut self, _line: u32) -> Result<(), NvStatus> {
        self.diagnostics += 1;
        Ok(())
    }
    fn assert_status(&mut self, _status: NvStatus, _line: u32) -> Result<(), NvStatus> {
        self.diagnostics += 1;
        Ok(())
    }
}

/// The register words of the traced V100.
fn physical() -> Model {
    Model {
        registers: [
            (JTAG_REGISTER, 0xa),
            (FUSE_BLOCK + FUSE_WORD, 1),
            (DEBUG_REGISTER, 0),
        ]
        .into(),
        ..Model::default()
    }
}

const NAMES: [&str; 5] = ["FECS", "GPCCS", "NVDEC", "PMU", "SEC2"];
const ENGINES: [u32; 5] = [
    0x5ee8_dc00,
    0x4781_e800,
    0x8f99_e100,
    ENGINE_PMU,
    ENGINE_SEC2,
];
const IDS: [u32; 5] = [2, 3, 4, 0, 7];
const PMU: usize = 3;

fn gv100_falcon(index: usize) -> Falcon {
    Falcon {
        engine_5ec: ENGINES[index],
        byte_3a5: false,
        byte_3a7: false,
        byte_3a8: false,
        byte_3aa: false,
        word_608: IDS[index],
        word_650: 1,
        instance_first: 2,
        prepared: Prepared::Signature {
            word_608: IDS[index],
            production_zero: false,
            debug_zero: false,
        },
    }
}

fn gv100_falcons() -> [Falcon; 5] {
    core::array::from_fn(gv100_falcon)
}

const GV100_INIT: InitInputs = InitInputs {
    acr: Some(GV100_ACR),
    sec2_513: Some(false),
    gpu_4de4: false,
};

#[test]
fn gv100_chain_leaves_every_client_enabled() {
    // The chain of the oracle's case V: no registry value, the traced words.
    let mut model = physical();
    let fuse = FuseInputs {
        gpu_4de4: false,
        jtag_108: true,
    };
    let mut lsfm = Lsfm::default();
    assert_eq!(
        construct(&mut model, GV100_CHIP, &mut lsfm),
        Ok(NvStatus::OK)
    );
    assert_eq!((lsfm.mask, lsfm.versions), (0, [1; 4]));
    let mut acr = acr_construct_flags(
        &mut model,
        AcrConstruct {
            acr: GV100_ACR,
            chip: GV100_CHIP,
            fuse,
            gpu_4de5: false,
            gpu_914: false,
            gpu_92b: false,
            pmu_d8c: Some(0),
        },
    )
    .unwrap();
    assert_eq!(acr, GV100_ACR);
    model.reads.clear();
    assert_eq!(
        pre_init_locked(&mut model, &mut lsfm, Some(&acr), fuse),
        Ok(NvStatus::OK)
    );
    // Lines 37713 and 37714 of the V100 transcript of the original driver.
    assert_eq!(model.reads, [0x13_73a0, 0x2_1434]);
    assert_eq!(lsfm.mask, 0);
    let pmu = Pmu {
        word_d8c: 0,
        byte_43c: true,
        instance_first: 2,
    };
    assert_eq!(acr_pre_init_locked(&mut acr, Some(&pmu)), Ok(true));
    let mut falcons = gv100_falcons();
    let mut clients = Clients::default();
    assert_eq!(
        init_locked(
            &mut model,
            &mut lsfm,
            InitInputs {
                acr: Some(acr),
                ..GV100_INIT
            },
            &mut falcons,
            &[0, 1, 2, 3, 4],
            PMU,
            &mut clients,
        ),
        Ok(NvStatus::OK)
    );
    assert_eq!((lsfm.mask, lsfm.clients), (0, 5));
    // SEC2, PMU, FECS, GPCCS, NVDEC: the WPR image order reversed.
    assert_eq!(clients.falcons[..clients.count], [4, 3, 0, 1, 2]);
    assert_eq!(clients.ids[..clients.count], [7, 0, 2, 3, 4]);
    for falcon in &falcons {
        assert!(falcon.byte_3a7 && !falcon_disabled(&lsfm, falcon.word_608));
    }
}

#[test]
fn gp104_chip_features_and_constants_match_hal_0x1f() {
    assert_eq!(
        GP104_CHIP,
        Chip {
            architecture_d00: 0x130,
            implementation_d04: 4,
            selector_9e8: 0x1f,
        }
    );
    for feature_id in [0x2b, 0x3c, 0x3f, 0x4a, 0x4b] {
        assert_eq!(chip_is(GP104_CHIP, feature_id), Some(false));
        assert_eq!(chip_at_least(GP104_CHIP, feature_id), Some(false));
    }
    assert_eq!(chip_is(GP104_CHIP, 0x1f), None);
    assert_eq!(chip_at_least(GP104_CHIP, 0x1f), None);
    const {
        assert!(GP104_JTAG_108);
        assert!(!GP104_PMU_435);
        assert!(GP104_PMU_D8C == 0);
        assert!(!GP104_SEC2_513);
        assert!(GP104_BSP_248_ELIGIBLE);
        assert!(GP104_NVDEC_SIGNATURE == 0x114_75e0);
        assert!(GP104_PMU_SIGNATURE == 0x114_b120);
        assert!(GP104_ACR_108_REGISTER == 0x10_e5f8);
        assert!(GP104_ACR_108_MASK == 0x00f0_0000);
        assert!(GP104_DISPLAY_FUSE_REGISTER == 0x2_1c04);
        assert!(GP104_DPU_BAR0_REGISTER == 0x62_7100);
    }
    assert_eq!(GP104_ACR, Acr::default());
}

#[test]
fn gp104_chain_leaves_every_client_enabled() {
    let mut model = physical();
    model.registers.insert(GP104_ACR_108_REGISTER, 0x0010_0000);
    // Headless board (Tesla P4): the display fuse is off.
    model.registers.insert(GP104_DISPLAY_FUSE_REGISTER, 1);
    let fuse = FuseInputs {
        gpu_4de4: false,
        jtag_108: GP104_JTAG_108,
    };
    let mut lsfm = Lsfm::default();
    assert_eq!(
        construct(&mut model, GP104_CHIP, &mut lsfm),
        Ok(NvStatus::OK)
    );
    assert_eq!((lsfm.mask, lsfm.versions), (0, [1; 4]));
    let mut acr = acr_construct_flags(
        &mut model,
        AcrConstruct {
            acr: GP104_ACR,
            chip: GP104_CHIP,
            fuse,
            gpu_4de5: false,
            gpu_914: false,
            gpu_92b: false,
            pmu_d8c: Some(GP104_PMU_D8C),
        },
    )
    .unwrap();
    assert_eq!(acr, GP104_ACR);
    let pmu_start = pmu_constructor_start(&mut model, GP104_PMU_435).unwrap();
    assert_eq!(pmu_start.failed, None);
    assert!(pmu_start.byte_43c);
    model.reads.clear();
    assert_eq!(
        pre_init_locked(&mut model, &mut lsfm, Some(&acr), fuse),
        Ok(NvStatus::OK)
    );
    assert_eq!(model.reads, [JTAG_REGISTER, FUSE_BLOCK + FUSE_WORD]);
    assert_eq!(lsfm.mask, 0);
    let pmu = Pmu {
        word_d8c: GP104_PMU_D8C,
        byte_43c: pmu_start.byte_43c,
        instance_first: 2,
    };
    model.reads.clear();
    assert_eq!(
        acr_pre_init_locked_gp104(&mut model, &mut acr, Some(&pmu)),
        Ok((true, true))
    );
    // Stock order: +0x108, then the +0x118 display-fuse gate (Jtag read, fuse
    // read; fused off, so no DPU BAR0 read), then +0x100.
    assert_eq!(
        model.reads,
        [
            GP104_ACR_108_REGISTER,
            JTAG_REGISTER,
            GP104_DISPLAY_FUSE_REGISTER
        ]
    );
    let mut falcons = gv100_falcons();
    let mut clients = Clients::default();
    assert_eq!(
        init_locked(
            &mut model,
            &mut lsfm,
            InitInputs {
                acr: Some(acr),
                sec2_513: Some(GP104_SEC2_513),
                gpu_4de4: false,
            },
            &mut falcons,
            &[0, 1, 2, 3, 4],
            PMU,
            &mut clients,
        ),
        Ok(NvStatus::OK)
    );
    assert_eq!((lsfm.mask, lsfm.clients, model.diagnostics), (0, 5, 0));
    assert_eq!(clients.falcons[..clients.count], [4, 3, 0, 1, 2]);
    assert_eq!(clients.ids[..clients.count], [7, 0, 2, 3, 4]);
    for falcon in &falcons {
        assert!(falcon.byte_3a7 && !falcon_disabled(&lsfm, falcon.word_608));
    }
}

#[test]
fn gp104_acr_slot_108_masks_bits_23_20_and_orders_errors() {
    let mut model = Model::default();
    let mut acr = GP104_ACR;
    // Register read error in +0x108 aborts before the +0x118 display-fuse
    // gate, before +0x100 mutates acr.byte_37b, and before its +0x391 check.
    assert_eq!(
        gp104_acr_slot_108(&mut model),
        Err(NvStatus::INVALID_ARGUMENT)
    );
    assert_eq!(
        acr_pre_init_locked_gp104(&mut model, &mut acr, None),
        Err(Error::Provider(NvStatus::INVALID_ARGUMENT))
    );
    assert!(!acr.byte_37b);
    let mut riscv_err = Acr {
        byte_391: true,
        ..GP104_ACR
    };
    assert_eq!(
        acr_pre_init_locked_gp104(&mut model, &mut riscv_err, None),
        Err(Error::Provider(NvStatus::INVALID_ARGUMENT))
    );

    // Bits outside 23:20 do not set OBJACR+0x383; missing PMU disables ACR.
    // The headless display fuse lets the +0x118 gate pass without a DPU read.
    model.registers.insert(GP104_ACR_108_REGISTER, 0xff0f_ffff);
    model.registers.insert(JTAG_REGISTER, 0xa);
    model.registers.insert(GP104_DISPLAY_FUSE_REGISTER, 1);
    assert_eq!(gp104_acr_slot_108(&mut model), Ok(false));
    assert_eq!(
        acr_pre_init_locked_gp104(&mut model, &mut acr, None),
        Ok((false, false))
    );
    assert!(acr.byte_37b);

    // Each bit in 23:20 sets OBJACR+0x383.
    for bit in 20..=23u32 {
        model.registers.insert(GP104_ACR_108_REGISTER, 1u32 << bit);
        assert_eq!(gp104_acr_slot_108(&mut model), Ok(true));
    }

    // Pre-disabled ACR with usable PMU still reads +0x108 and the display
    // fuse, and stays disabled.
    let pmu = Pmu {
        word_d8c: GP104_PMU_D8C,
        byte_43c: true,
        instance_first: 2,
    };
    let mut disabled_acr = Acr {
        byte_37b: true,
        ..GP104_ACR
    };
    model.registers.insert(GP104_ACR_108_REGISTER, 0x0040_0000);
    model.reads.clear();
    assert_eq!(
        acr_pre_init_locked_gp104(&mut model, &mut disabled_acr, Some(&pmu)),
        Ok((false, true))
    );
    assert_eq!(
        model.reads,
        [
            GP104_ACR_108_REGISTER,
            JTAG_REGISTER,
            GP104_DISPLAY_FUSE_REGISTER
        ]
    );

    // acr.byte_391 triggers AcrRiscv after reading +0x108 and the gate.
    let mut riscv_acr = Acr {
        byte_391: true,
        ..GP104_ACR
    };
    model.registers.insert(GP104_ACR_108_REGISTER, 0x0080_0000);
    model.reads.clear();
    assert_eq!(
        acr_pre_init_locked_gp104(&mut model, &mut riscv_acr, None),
        Err(Error::Unsupported(Unsupported::AcrRiscv))
    );
    assert_eq!(
        model.reads,
        [
            GP104_ACR_108_REGISTER,
            JTAG_REGISTER,
            GP104_DISPLAY_FUSE_REGISTER
        ]
    );
}

#[test]
fn gp104_acr_slot_118_display_fuse_gate_and_dpu_read() {
    let mut model = Model::default();
    // The Jtag register is read first: its failure is returned even though
    // the fuse word (bit 0 set) would otherwise say headless.
    model
        .registers
        .insert(GP104_DISPLAY_FUSE_REGISTER, 0x0000_0001);
    assert_eq!(
        gp104_acr_slot_118(&mut model),
        Err(NvStatus::INVALID_ARGUMENT)
    );
    assert_eq!(model.reads, [JTAG_REGISTER]);

    // A fuse read failure is the non-OK status stock returns before +0x100.
    model.reads.clear();
    model.registers.remove(&GP104_DISPLAY_FUSE_REGISTER);
    model.registers.insert(JTAG_REGISTER, 0x0000_000a);
    assert_eq!(
        gp104_acr_slot_118(&mut model),
        Err(NvStatus::INVALID_ARGUMENT)
    );
    assert_eq!(model.reads, [JTAG_REGISTER, GP104_DISPLAY_FUSE_REGISTER]);

    // Bit 0 set: display fused off (headless board); no DPU BAR0 read.
    model.reads.clear();
    model
        .registers
        .insert(GP104_DISPLAY_FUSE_REGISTER, 0x0000_0001);
    assert_eq!(gp104_acr_slot_118(&mut model), Ok(None));
    assert_eq!(model.reads, [JTAG_REGISTER, GP104_DISPLAY_FUSE_REGISTER]);

    // Only bit 0 gates: with it clear the display is present and the DPU
    // BAR0 word is read; a read failure there propagates too.
    model.reads.clear();
    model
        .registers
        .insert(GP104_DISPLAY_FUSE_REGISTER, 0xffff_fffe);
    assert_eq!(
        gp104_acr_slot_118(&mut model),
        Err(NvStatus::INVALID_ARGUMENT)
    );
    assert_eq!(
        model.reads,
        [
            JTAG_REGISTER,
            GP104_DISPLAY_FUSE_REGISTER,
            GP104_DPU_BAR0_REGISTER
        ]
    );
    model.registers.insert(GP104_DPU_BAR0_REGISTER, 0x0000_0002);
    assert_eq!(gp104_acr_slot_118(&mut model), Ok(Some(0x0000_0002)));
    assert_eq!(
        model.reads,
        [
            JTAG_REGISTER,
            GP104_DISPLAY_FUSE_REGISTER,
            GP104_DPU_BAR0_REGISTER,
            JTAG_REGISTER,
            GP104_DISPLAY_FUSE_REGISTER,
            GP104_DPU_BAR0_REGISTER,
        ]
    );
}

#[test]
fn gp104_acr_pre_init_locked_gp104_orders_display_fuse_gate() {
    let mut model = Model::default();
    model.registers.insert(GP104_ACR_108_REGISTER, 0x0010_0000);
    model.registers.insert(JTAG_REGISTER, 0xa);
    // Headless board: the gate reads the fuse (bit 0 set) and stops there,
    // in stock's order +0x108, +0x118 (Jtag, fuse), +0x100.
    model.registers.insert(GP104_DISPLAY_FUSE_REGISTER, 1);
    let mut acr = GP104_ACR;
    assert_eq!(
        acr_pre_init_locked_gp104(&mut model, &mut acr, None),
        Ok((false, true))
    );
    assert_eq!(
        model.reads,
        [
            GP104_ACR_108_REGISTER,
            JTAG_REGISTER,
            GP104_DISPLAY_FUSE_REGISTER
        ]
    );

    // A fuse read error is returned before +0x100: acr.byte_37b stays clear
    // and the +0x391 RISC-V check does not run.
    let mut no_fuse = Model::default();
    no_fuse
        .registers
        .insert(GP104_ACR_108_REGISTER, 0x0010_0000);
    no_fuse.registers.insert(JTAG_REGISTER, 0xa);
    let mut riscv = Acr {
        byte_391: true,
        ..GP104_ACR
    };
    assert_eq!(
        acr_pre_init_locked_gp104(&mut no_fuse, &mut riscv, None),
        Err(Error::Provider(NvStatus::INVALID_ARGUMENT))
    );
    assert!(!riscv.byte_37b);
    assert!(riscv.byte_391);

    // Display present: the gate reads DPU BAR0 after the fuse, then +0x100.
    let mut display = Model::default();
    display
        .registers
        .insert(GP104_ACR_108_REGISTER, 0x0010_0000);
    display.registers.insert(JTAG_REGISTER, 0xa);
    display.registers.insert(GP104_DISPLAY_FUSE_REGISTER, 0);
    display
        .registers
        .insert(GP104_DPU_BAR0_REGISTER, 0xdead_0000);
    let mut display_acr = GP104_ACR;
    assert_eq!(
        acr_pre_init_locked_gp104(&mut display, &mut display_acr, None),
        Ok((false, true))
    );
    assert_eq!(
        display.reads,
        [
            GP104_ACR_108_REGISTER,
            JTAG_REGISTER,
            GP104_DISPLAY_FUSE_REGISTER,
            GP104_DPU_BAR0_REGISTER,
        ]
    );
}

#[test]
fn gp104_disable_mask_and_fuse_clear_gate_clients() {
    let mut model = physical();
    // Unlike feature 0x3f chips, GP104 does not clear bit 26 of RMLSFMDisableMask.
    let raw_mask = 0x0400_0010;
    model
        .registry
        .insert(String::from(KEY_DISABLE_MASK), raw_mask);
    let mut lsfm = Lsfm::default();
    assert_eq!(
        construct(&mut model, GP104_CHIP, &mut lsfm),
        Ok(NvStatus::OK)
    );
    assert_eq!(lsfm.mask, raw_mask);
    assert!(falcon_disabled(&lsfm, 4));

    model.registers.insert(FUSE_BLOCK + FUSE_WORD, 0);
    let fuse = FuseInputs {
        gpu_4de4: false,
        jtag_108: GP104_JTAG_108,
    };
    assert_eq!(
        pre_init_locked(&mut model, &mut lsfm, Some(&GP104_ACR), fuse),
        Ok(NvStatus::OK)
    );
    assert_eq!(lsfm.mask, u32::MAX);
}

#[test]
fn fuse_word_clear_disables_every_falcon() {
    let mut model = physical();
    model.registers.insert(FUSE_BLOCK + FUSE_WORD, 0);
    let mut lsfm = Lsfm::default();
    let fuse = FuseInputs {
        gpu_4de4: false,
        jtag_108: true,
    };
    pre_init_locked(&mut model, &mut lsfm, Some(&GV100_ACR), fuse).unwrap();
    assert_eq!(lsfm.mask, 0xffff_ffff);
    assert!(falcon_disabled(&lsfm, 4));
}

/// A Falcon's bit does not depend on which other Falcons are listed beside
/// it and the PMU, nor on their order: what lets the kernel compute the NVDEC
/// bit from the NVDEC and PMU facts alone.
#[test]
fn a_bit_depends_only_on_its_falcon_and_the_pmu() {
    let variants: [fn(&mut Falcon); 6] = [
        |_| {},
        |falcon| falcon.byte_3a8 = true,
        |falcon| falcon.word_650 = 2,
        |falcon| falcon.instance_first = 1,
        |falcon| falcon.prepared = Prepared::NoSignature,
        |falcon| falcon.prepared = Prepared::Failed(NvStatus(0x40)),
    ];
    let run = |falcons: &mut [Falcon; 5], list: &[usize], mask: u32| {
        let mut lsfm = Lsfm {
            mask,
            ..Lsfm::default()
        };
        let mut clients = Clients::default();
        init_locked(
            &mut physical(),
            &mut lsfm,
            GV100_INIT,
            falcons,
            list,
            PMU,
            &mut clients,
        )
        .unwrap();
        lsfm.mask
    };
    let mut checked = 0;
    for (nvdec, pmu, mask) in itertools(&variants) {
        let mut pair = gv100_falcons();
        nvdec(&mut pair[2]);
        pmu(&mut pair[PMU]);
        let expected = run(&mut pair.clone(), &[2, 3], mask) & 0x10;
        for other in &variants {
            for list in [
                &[0, 1, 2, 3, 4][..],
                &[4, 3, 2, 1, 0],
                &[2, 4, 0],
                &[1, 2],
                &[3, 2, 4],
            ] {
                let mut all = pair;
                for index in [0, 1, 4] {
                    other(&mut all[index]);
                }
                assert_eq!(run(&mut all, list, mask) & 0x10, expected);
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 6 * 6 * 3 * 6 * 5);
}

type Variant = fn(&mut Falcon);
fn itertools(variants: &[Variant; 6]) -> Vec<(Variant, Variant, u32)> {
    let mut all = Vec::new();
    for nvdec in variants {
        for pmu in variants {
            for mask in [0, 1, 0x10] {
                all.push((*nvdec, *pmu, mask));
            }
        }
    }
    all
}

fn hex(word: &str) -> u32 {
    u32::from_str_radix(word, 16).unwrap()
}
fn words(text: &str) -> Vec<u32> {
    text.split_whitespace().map(hex).collect()
}
fn answers(text: &str) -> BTreeMap<String, u32> {
    text.split(',')
        .filter(|item| !item.is_empty())
        .map(|item| {
            let (key, value) = item.split_once('=').unwrap();
            (key.into(), hex(value))
        })
        .collect()
}
fn flag(value: u32) -> bool {
    value != 0
}

#[test]
#[ignore = "requires the hash-pinned original OBJLSFM mask oracle"]
fn compare_original_lsfm_mask() {
    let path = std::env::var_os("NV_RS_LSFM_MASK_ORACLE").expect("generate the oracle first");
    let fixture = std::fs::read_to_string(path).unwrap();
    let mut counts: BTreeMap<char, u32> = BTreeMap::new();
    for line in fixture.lines() {
        let kind = line.chars().next().unwrap();
        *counts.entry(kind).or_default() += 1;
        let fields: Vec<&str> = line[1..].split(';').collect();
        // The first field keeps its leading space; an empty registry answer
        // list is an empty first word.
        let head: Vec<&str> = fields[0]
            .strip_prefix(' ')
            .unwrap_or("")
            .split(' ')
            .collect();
        match kind {
            'K' => {
                let input = words(&head[1..].join(" "));
                let expected = words(fields[1]);
                if head[0] == "t" {
                    assert_eq!(
                        feature(input[0]),
                        Some((expected[0], expected[1])),
                        "{line}"
                    );
                } else {
                    let chip = Chip {
                        architecture_d00: input[1],
                        implementation_d04: input[2],
                        selector_9e8: input[3],
                    };
                    let actual = if input[0] == 0x2b {
                        chip_at_least(chip, input[0])
                    } else {
                        chip_is(chip, input[0])
                    };
                    assert_eq!(actual, Some(flag(expected[0])), "{line}");
                }
            }
            'Q' => {
                let lsfm = Lsfm {
                    mask: hex(head[0]),
                    ..Lsfm::default()
                };
                assert_eq!(
                    falcon_disabled(&lsfm, hex(head[1])),
                    flag(hex(fields[1])),
                    "{line}"
                );
            }
            'F' => {
                let input = words(fields[0]);
                let mut model = Model {
                    registers: [
                        (JTAG_REGISTER, input[0]),
                        (FUSE_BLOCK + FUSE_WORD, input[1]),
                    ]
                    .into(),
                    ..Model::default()
                };
                let actual = fuse_predicate(
                    &mut model,
                    FuseInputs {
                        gpu_4de4: flag(input[2]),
                        jtag_108: flag(input[3]),
                    },
                )
                .unwrap();
                assert_eq!(actual, flag(hex(fields[1])), "{line}");
                assert_eq!(model.reads, words(fields[2]), "{line}");
                assert_eq!(model.diagnostics, hex(fields[3]), "{line}");
            }
            'L' => {
                let expected = words(fields[1]);
                assert_eq!(instance_first(hex(head[0]) << 22), expected[0], "{line}");
            }
            'U' => {
                let mut model = Model {
                    registry: answers(head[0]),
                    ..Model::default()
                };
                let actual = pmu_constructor_start(&mut model, false).unwrap();
                let expected = words(fields[2]);
                assert_eq!(model.asked, PMU_KEYS, "{line}");
                assert_eq!(actual.failed.is_none(), flag(expected[2]), "{line}");
                if let Some(status) = actual.failed {
                    assert_eq!(status.0, hex(fields[1]), "{line}");
                }
                assert_eq!(
                    (actual.falcon_650, actual.byte_43c),
                    (expected[0], flag(expected[1])),
                    "{line}"
                );
            }
            'C' => {
                let input = words(&head[1..].join(" "));
                let mut model = Model {
                    registry: answers(head[0]),
                    ..Model::default()
                };
                let mut lsfm = Lsfm {
                    mask: input[2],
                    byte_190: flag(input[3]),
                    ..Lsfm::default()
                };
                let chip = Chip {
                    architecture_d00: input[0],
                    implementation_d04: input[1],
                    selector_9e8: 0x23,
                };
                let status = construct(&mut model, chip, &mut lsfm).unwrap();
                let expected = words(fields[2]);
                assert_eq!(model.asked, [KEY_DISABLE_MASK, KEY_FEATURE], "{line}");
                assert_eq!(status.0, hex(fields[1]), "{line}");
                assert_eq!(
                    (lsfm.mask, u32::from(lsfm.byte_190)),
                    (expected[0], expected[1])
                );
                // +1c0, +1c2, +1c4, +1c6.
                assert_eq!(
                    lsfm.versions.map(u32::from).as_slice(),
                    &expected[2..],
                    "{line}"
                );
            }
            'P' => {
                let input = words(fields[0]);
                let mut model = Model {
                    registers: [(JTAG_REGISTER, 0xa), (FUSE_BLOCK + FUSE_WORD, input[3])].into(),
                    ..Model::default()
                };
                let mut lsfm = Lsfm {
                    mask: input[4],
                    ..Lsfm::default()
                };
                let acr = Acr {
                    byte_37b: flag(input[1]),
                    ..GV100_ACR
                };
                let status = pre_init_locked(
                    &mut model,
                    &mut lsfm,
                    flag(input[0]).then_some(&acr),
                    FuseInputs {
                        gpu_4de4: flag(input[2]),
                        jtag_108: true,
                    },
                )
                .unwrap();
                assert_eq!(status.0, hex(fields[1]), "{line}");
                assert_eq!(lsfm.mask, hex(fields[2]), "{line}");
                assert_eq!(model.reads, words(fields[3]), "{line}");
                assert_eq!(model.diagnostics, hex(fields[4]), "{line}");
            }
            'A' => {
                let input = words(&head[1..].join(" "));
                let [architecture, implementation, selector, fuse, pmu, d8c, _sec2, _g90e, _g4de2, g4de4, g4de5, g914, g92b, a391] =
                    input.as_slice()
                else {
                    panic!("malformed OBJACR constructor row: {line}");
                };
                let mut model = Model {
                    registry: answers(head[0]),
                    registers: [(JTAG_REGISTER, 0xa), (FUSE_BLOCK + FUSE_WORD, *fuse)].into(),
                    ..Model::default()
                };
                let actual = acr_construct_flags(
                    &mut model,
                    AcrConstruct {
                        acr: Acr {
                            byte_391: flag(*a391),
                            ..GV100_ACR
                        },
                        chip: Chip {
                            architecture_d00: *architecture,
                            implementation_d04: *implementation,
                            selector_9e8: *selector,
                        },
                        fuse: FuseInputs {
                            gpu_4de4: flag(*g4de4),
                            jtag_108: true,
                        },
                        gpu_4de5: flag(*g4de5),
                        gpu_914: flag(*g914),
                        gpu_92b: flag(*g92b),
                        pmu_d8c: flag(*pmu).then_some(*d8c),
                    },
                )
                .unwrap();
                assert_eq!(model.asked, ACR_KEYS, "{line}");
                assert_eq!(hex(fields[1]), 0, "{line}");
                assert_eq!(
                    [
                        actual.byte_37b,
                        actual.byte_37c,
                        actual.byte_381,
                        actual.byte_391
                    ]
                    .map(u32::from)
                    .as_slice(),
                    words(fields[2]),
                    "{line}"
                );
            }
            'B' => {
                let input = words(fields[0]);
                let mut acr = Acr {
                    byte_37b: flag(input[0]),
                    byte_391: flag(input[1]),
                    byte_388: flag(input[2]),
                    ..GV100_ACR
                };
                let pmu = Pmu {
                    word_d8c: input[4],
                    byte_43c: flag(input[5]),
                    instance_first: input[6],
                };
                let next = acr_pre_init_locked(&mut acr, flag(input[3]).then_some(&pmu)).unwrap();
                let expected = words(fields[2]);
                assert_eq!(u32::from(acr.byte_37b), expected[0], "{line}");
                assert_eq!(next, flag(expected[2]), "{line}");
                // The status is that of the function at +130 when it runs.
                assert_eq!(hex(fields[1]), if next { input[7] } else { 0 }, "{line}");
            }
            'I' => compare_init(line, &fields),
            'V' => {
                assert_eq!(fields[1], "0 0 0 0 0", "{line}");
                assert_eq!(fields[2], "0 0 0", "{line}");
                assert_eq!(fields[5], "NVDEC,GPCCS,FECS,PMU,SEC2", "{line}");
                assert_eq!(fields[8], "0", "{line}");
                assert_eq!(
                    flag(hex(fields[8])),
                    crate::gpu::nvdec_hs_inputs::GV100_VBIOS_SLOT_270,
                    "{line}"
                );
                // The stored signature records of the five GV100 clients.
                let mut seen = 0;
                for item in fields[9].split_whitespace() {
                    let (name, record) = item.split_once('=').unwrap();
                    let index = NAMES.iter().position(|known| *known == name).unwrap();
                    let bytes: Vec<u8> = (0..record.len() / 2)
                        .map(|at| u8::from_str_radix(&record[2 * at..2 * at + 2], 16).unwrap())
                        .collect();
                    assert_eq!(
                        signature_prepared(&bytes),
                        Some(gv100_falcon(index).prepared),
                        "{name}"
                    );
                    seen += 1;
                }
                assert_eq!(seen, 5);
            }
            _ => panic!("unknown oracle row: {line}"),
        }
    }
    let total: u32 = counts.values().sum();
    assert_eq!(total, 4517, "{counts:?}");
    assert_eq!(counts[&'I'], 3147);
}

fn compare_init(line: &str, fields: &[&str]) {
    let (described, settings) = fields[0][1..].trim_start().split_once('|').unwrap();
    let settings = words(settings);
    let [mask, acr, a37b, a381, a392, sec2, s513, g4de4, debug] = settings.as_slice() else {
        panic!("malformed InitLocked row: {line}");
    };
    let mut falcons = gv100_falcons();
    let mut list = Vec::new();
    for item in described.split_whitespace() {
        let part: Vec<&str> = item.split(':').collect();
        let index = NAMES.iter().position(|name| *name == part[0]).unwrap();
        list.push(index);
        let falcon = &mut falcons[index];
        assert_eq!(falcon.engine_5ec, hex(part[6]), "{line}");
        falcon.byte_3a8 = flag(hex(part[1]));
        falcon.word_650 = hex(part[2]);
        falcon.instance_first = hex(part[3]);
        falcon.byte_3a7 = &part[5][..1] == "1";
        falcon.byte_3a5 = &part[5][1..] == "1";
        falcon.prepared = match part[4] {
            "real" => falcon.prepared,
            "none" => Prepared::NoSignature,
            "fail" => Prepared::Failed(NvStatus(0x40)),
            "zero" => Prepared::Signature {
                word_608: IDS[index],
                production_zero: *debug == 0,
                debug_zero: *debug == 1,
            },
            other => panic!("unknown state {other}"),
        };
    }
    let mut model = Model {
        registers: [(DEBUG_REGISTER, debug << 20)].into(),
        ..Model::default()
    };
    let mut lsfm = Lsfm {
        mask: *mask,
        ..Lsfm::default()
    };
    let mut clients = Clients::default();
    let status = init_locked(
        &mut model,
        &mut lsfm,
        InitInputs {
            acr: flag(*acr).then_some(Acr {
                byte_37b: flag(*a37b),
                byte_381: flag(*a381),
                byte_392: flag(*a392),
                ..GV100_ACR
            }),
            sec2_513: flag(*sec2).then_some(flag(*s513)),
            gpu_4de4: flag(*g4de4),
        },
        &mut falcons,
        &list,
        PMU,
        &mut clients,
    )
    .unwrap_or_else(|error| panic!("{error:?}: {line}"));
    assert_eq!(status.0, hex(fields[1]), "{line}");
    let expected = words(fields[2]);
    assert_eq!(
        (lsfm.mask, u32::from(lsfm.clients)),
        (expected[0], expected[1]),
        "{line}"
    );
    let order: Vec<&str> = clients.falcons[..clients.count]
        .iter()
        .rev()
        .map(|falcon| NAMES[usize::from(*falcon)])
        .collect();
    assert_eq!(order.join(","), fields[3], "{line}");
    let states: Vec<String> = list
        .iter()
        .map(|&index| {
            let falcon = &falcons[index];
            std::format!(
                "{}={}{}{}{}.{:x}",
                NAMES[index],
                u8::from(falcon.byte_3a5),
                u8::from(falcon.byte_3a7),
                u8::from(falcon.byte_3a8),
                u8::from(falcon.byte_3aa),
                falcon.word_608
            )
        })
        .collect();
    assert_eq!(states.join(" "), fields[4], "{line}");
    assert_eq!(model.reads.len() as u32, hex(fields[5]), "{line}");
}
