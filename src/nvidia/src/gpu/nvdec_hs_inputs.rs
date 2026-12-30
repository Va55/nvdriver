//! Original producers of four inputs of `nvdec_hs_run`, for a caller that has
//! no constructed NVDEC, KernelFifo or GPU-manager objects:
//!
//! - the engine lookup KernelFifo+1b8 (_nv040256rm with _nv040255rm), which
//!   `nvdec_hs_run::Io::fifo_lookup` stands for;
//! - the NVDEC object as its object-create routine _nv006624rm leaves it: the
//!   interface constructor _nv003365rm and the property initializer
//!   _nv005811rm on zeroed storage;
//! - the NVDEC engine constructor _nv046468rm (OBJBSP+1c8);
//! - the section call _nv031478rm with _nv031447rm and _nv031395rm, which
//!   `nvdec_hs_run::Io::gpu_section` stands for.
//!
//! tools/check_gpu_nvdec_hs_inputs_binary.py runs those original instructions;
//! the lookup runs over the engine records the original constructor builds
//! from the device-info table of a physical V100.
use crate::mmu::engine_discovery::{
    translate, translate_gv100_fault, Column, EngineRecord, Selector,
};
use nv_rs_abi::NvStatus;

/// Input types of the lookup that are not record columns.
pub const INPUT_INDEX: u32 = 16;
pub const INPUT_PBDMA: u32 = 17;
/// Input type whose value _nv040256rm folds into the Graphics engine's.
pub const INPUT_MMU_FAULT: u32 = 4;

/// KernelFifo+1b8, _nv040256rm(gpu, fifo, input type, input, output type,
/// out), over the constructed engine records.
///
/// `subcontexts` is the result of the KernelFifo function at +170, which the
/// original asks only for input type 4. The inner error is the executed
/// status. Output types above 14 and input types 15 and above 17 are not
/// implemented and give the outer error.
pub fn kernel_fifo_slot_1b8(
    records: &[EngineRecord],
    subcontexts: u32,
    input_type: u32,
    input: u32,
    output_type: u32,
) -> Result<Result<u32, NvStatus>, NvStatus> {
    let column = |value: u32| Column::new(u8::try_from(value).unwrap_or(u8::MAX));
    let output = column(output_type)?;
    let translation = match input_type {
        INPUT_MMU_FAULT => translate_gv100_fault(records, input, subcontexts, output),
        INPUT_INDEX => translate(records, Selector::Index(input), output),
        INPUT_PBDMA => translate(records, Selector::Pbdma(input), output),
        _ => translate(
            records,
            Selector::Column(column(input_type)?, input),
            output,
        ),
    };
    Ok(translation.map(|translation| translation.value))
}

/// `nvdec_hs_run::Io::vbios_slot_270` on a GV100: the function at +270 of the
/// OBJVBIOS object (class 0x5dc772, GPU+20c8). Its only binder, _nv006018rm,
/// stores _nv059896rm for chip HAL 0x23, a body that returns zero and touches
/// no memory (reports/gv100-engine-hal-bindings.json `other_objects`,
/// reports/gv100-hal-stub-bodies.json; executed in case V of
/// tools/check_gpu_lsfm_mask_binary.py).
pub const GV100_VBIOS_SLOT_270: bool = false;

/// The bytes _nv003365rm stores in the interface object at OBJBSP+e8.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interface {
    /// +10 (OBJBSP+f8), stored as one for every chip: _nv028412rm asks the
    /// engine's configuration function (+3c8) only when it is set.
    pub byte_10: bool,
    /// +11 (OBJBSP+f9). No constructor stores it; _nv006624rm clears the
    /// object, so it is zero. Set, _nv028412rm skips the configuration.
    pub byte_11: bool,
    pub byte_12: bool,
    /// +13 (OBJBSP+fb), which _nv046468rm copies to Falcon+3a2.
    pub byte_13: bool,
    pub byte_14: bool,
}

/// The interface of a GV100 NVDEC object (chip HAL 0x23) after _nv006624rm.
pub const GV100_INTERFACE: Interface = Interface {
    byte_10: true,
    byte_11: false,
    byte_12: false,
    byte_13: true,
    byte_14: false,
};

/// `nvdec_hs_run::Io::vbios_slot_270` on a GP104 (chip HAL 0x1f): `_nv006018rm`
/// takes the `rax == 0` path (`0x1f >> 5 == 0`, bit 31 clear in `0x1f00_0000`)
/// and binds the same `_nv059896rm` zero-returning stub at `OBJVBIOS+0x270`.
pub const GP104_VBIOS_SLOT_270: bool = false;

/// Bundle returned by GP104 `OBJBSP+0x260` (`_nv005951rm` binds `_nv018229rm`
/// for chip HAL `0x1e..=0x1f`, returning `.rodata+0x298b8` / ELF region offset
/// `0x114_6f18` with the six HS tags `0x23, 0x18, 0x31, 0x32, 0x0d, 0x0e`;
/// `OBJBSP+0x268` and `+0x270` are null stubs).
pub const GP104_BUNDLE_260: u32 = 0x114_6f18;

/// Falcon register bases GP104 `OBJBSP+0x3c8` (`_nv005952rm` binds `_nv046934rm`,
/// identical to GV100) reports for NVDEC0.
pub const GP104_NVDEC_BASE: u32 = super::nvdec_hs_run::NVDEC_BASE;
pub const GP104_NVDEC_BASE2: u32 = super::nvdec_hs_run::NVDEC_BASE2;

/// The interface of a GP104 NVDEC object (chip HAL 0x1f) after `_nv006624rm`:
/// `_nv003365rm` takes the `rax == 0` (`0x1f >> 5 == 0`) path and writes
/// `byte_10 = 1`, `byte_12 = 0`, `byte_13 = 1`, `byte_14 = 0`.
pub const GP104_INTERFACE: Interface = Interface {
    byte_10: true,
    byte_11: false,
    byte_12: false,
    byte_13: true,
    byte_14: false,
};

/// `OBJBSP+0x50`, `+0x423`, and `+0x425` as `_nv005811rm` stores them for GP104
/// (chip HAL `0x1f`, silicon platform `2`): clears `+0x422..=+0x423` and `+0x50`,
/// and sets `+0x425 = 1` (`bt 31, 0xff00_0000`).
pub const GP104_PROPERTY_50: bool = false;
pub const GP104_PROPERTY_423: bool = false;
pub const GP104_PROPERTY_425: bool = true;

/// OBJBSP+50 and +423 as the GV100 property initializer _nv005811rm stores
/// them.
pub const GV100_PROPERTY_50: bool = false;
pub const GV100_PROPERTY_423: bool = false;

/// What _nv046468rm stores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EngineConstructed {
    /// OBJBSP+50: `nvdec_hs_run::Nvdec::byte_50`.
    pub byte_50: bool,
    pub byte_420: bool,
    pub byte_421: bool,
    /// Falcon+5ec.
    pub engine: u32,
    /// Falcon+57c.
    pub word_57c: u32,
    /// Falcon+3a2.
    pub falcon_3a2: bool,
}

/// _nv046468rm(gpu, nvdec) on an object whose bytes +50, +420 and +421 are
/// zero. Each registry argument is the value _nv049786rm stored, or none when
/// it returned an error. `instance` is the dword at OBJBSP+4a0.
pub fn engine_construct(
    rm_disable_bsp: Option<u32>,
    rm_disable_bsp_load: Option<u32>,
    rm_force_nvdec_ucode_encryption: Option<u32>,
    instance: u32,
    interface: Interface,
) -> EngineConstructed {
    EngineConstructed {
        byte_50: rm_disable_bsp == Some(1),
        byte_420: rm_disable_bsp_load == Some(1),
        byte_421: rm_force_nvdec_ucode_encryption.is_some_and(|value| value != 0),
        engine: instance | super::nvdec_hs_run::NVDEC_ENGINE,
        word_57c: instance.wrapping_add(0xe),
        falcon_3a2: interface.byte_13,
    }
}

/// The registry keys _nv046468rm reads, in order.
pub const ENGINE_REGISTRY_KEYS: [&str; 3] = [
    "RmDisableBsp",
    "RmDisableBspLoad",
    "RMForceNvdecUcodeEncryption",
];

/// _nv031447rm with _nv031395rm: the number of GPUs of the device GPU+cac
/// names. `device_mask` is the mask (_nv031338rm) of the manager's device in
/// that slot, or none for an empty slot; it is not asked for a slot above 31.
pub fn section_gpu_count(gpu_cac: u32, device_mask: Option<u32>) -> u32 {
    if gpu_cac > 0x1f {
        0
    } else {
        device_mask.map_or(0, u32::count_ones)
    }
}

/// Whether _nv031478rm reaches the thread state: only for more than one GPU.
pub const fn section_uses_thread_state(gpu_count: u32) -> bool {
    gpu_count > 1
}

/// _nv031478rm(gpu, first, second, begin, name) once the thread state is
/// found: the counter at +3c of the thread state afterwards.
pub const fn section_depth(depth: u32, begin: bool) -> u32 {
    if begin {
        depth.wrapping_add(1)
    } else {
        depth.wrapping_sub(1)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{string::String, vec::Vec};

    fn hex(word: &str) -> u32 {
        u32::from_str_radix(word, 16).unwrap()
    }

    fn words(text: &str) -> Vec<u32> {
        text.split_whitespace().map(hex).collect()
    }

    #[test]
    fn gp104_nvdec_inputs_and_engine_construct_match_580_hal_0x1f() {
        const {
            assert!(!GP104_VBIOS_SLOT_270);
            assert!(!GP104_PROPERTY_50);
            assert!(!GP104_PROPERTY_423);
            assert!(GP104_PROPERTY_425);
            assert!(GP104_NVDEC_BASE == 0x8_4000 && GP104_NVDEC_BASE2 == 0x8_4600);
            assert!(GP104_BUNDLE_260 == 0x114_6f18);
            assert!(GP104_BUNDLE_260 != super::super::nvdec_hs_run::BUNDLE_260);
        }
        assert_eq!(GP104_INTERFACE, GV100_INTERFACE);
        let built = engine_construct(None, Some(1), Some(2), 0, GP104_INTERFACE);
        assert_eq!(
            built,
            EngineConstructed {
                byte_50: false,
                byte_420: true,
                byte_421: true,
                engine: 0x8f99_e100,
                word_57c: 0x0e,
                falcon_3a2: true,
            }
        );
    }

    #[test]
    fn a_disabled_engine_needs_the_key_to_read_one() {
        let made = |value| engine_construct(value, None, None, 0, GV100_INTERFACE);
        assert!(!made(None).byte_50);
        assert!(!made(Some(0)).byte_50);
        assert!(!made(Some(2)).byte_50);
        assert!(made(Some(1)).byte_50);
        assert_eq!(made(None).engine, 0x8f99_e100);
        assert!(made(None).falcon_3a2);
    }

    #[test]
    fn a_device_slot_above_31_has_no_gpus() {
        assert_eq!(section_gpu_count(0x20, Some(0xff)), 0);
        assert_eq!(section_gpu_count(0, None), 0);
        assert_eq!(section_gpu_count(3, Some(0x81)), 2);
        assert!(!section_uses_thread_state(1));
        assert!(section_uses_thread_state(2));
    }

    #[test]
    #[ignore = "requires the original NVDEC HS inputs oracle"]
    fn compare_original_nvdec_hs_inputs() {
        let oracle = std::fs::read_to_string(
            std::env::var_os("NV_RS_NVDEC_HS_INPUTS_ORACLE").expect("run the oracle harness first"),
        )
        .unwrap();
        let mut records: Vec<EngineRecord> = Vec::new();
        let mut counts = [0usize; 4];
        for (line, row) in oracle.lines().enumerate() {
            let (kind, rest) = row.split_at(1);
            let fields: Vec<&str> = rest.split(';').collect();
            match kind {
                "T" => {
                    let text = rest.trim();
                    let bytes: Vec<u8> = (0..text.len() / 2)
                        .map(|index| u8::from_str_radix(&text[2 * index..2 * index + 2], 16))
                        .collect::<Result<_, _>>()
                        .unwrap();
                    records = bytes
                        .as_chunks::<100>()
                        .0
                        .iter()
                        .map(|record| EngineRecord::from_bytes(record).unwrap())
                        .collect();
                    assert_eq!(records.len(), 16);
                }
                "X" => {
                    let [input_type, input, output_type, subcontexts] = words(fields[0])[..] else {
                        panic!("line {line}: malformed");
                    };
                    let [status, value] = words(fields[1])[..] else {
                        panic!("line {line}: malformed");
                    };
                    let actual =
                        kernel_fifo_slot_1b8(&records, subcontexts, input_type, input, output_type)
                            .unwrap();
                    let expected = if status == 0 {
                        Ok(value)
                    } else {
                        // The output is left as it was.
                        assert_eq!(value, 0xaabb_ccdd, "line {line}");
                        Err(NvStatus(status))
                    };
                    assert_eq!(actual, expected, "line {line}: {row}");
                    counts[0] += 1;
                }
                "B" => {
                    let fill = hex(fields[0].trim());
                    assert_eq!(hex(fields[1]), 0, "line {line}");
                    let bytes = words(fields[2]);
                    let expected = [
                        u32::from(GV100_INTERFACE.byte_10),
                        // Not stored: the allocation's contents, zero in the original.
                        fill,
                        u32::from(GV100_INTERFACE.byte_12),
                        u32::from(GV100_INTERFACE.byte_13),
                        u32::from(GV100_INTERFACE.byte_14),
                        fill,
                        fill,
                        fill,
                    ];
                    assert_eq!(bytes, expected, "line {line}");
                    assert_eq!(
                        words(fields[3]),
                        [u32::from(GV100_PROPERTY_50), u32::from(GV100_PROPERTY_423)],
                        "line {line}"
                    );
                    // The Falcon object is created for the interface at +e8.
                    assert!(fields[4].split(' ').any(|call| call == "flcn:e8"));
                    counts[1] += 1;
                }
                "C" => {
                    let inputs = words(fields[0]);
                    let answer = |index: usize| (inputs[index] == 0).then_some(inputs[index + 1]);
                    let interface = Interface {
                        byte_13: inputs[7] != 0,
                        ..GV100_INTERFACE
                    };
                    let made =
                        engine_construct(answer(0), answer(2), answer(4), inputs[6], interface);
                    assert_eq!(hex(fields[1]), 0, "line {line}");
                    let expected = [
                        u32::from(made.byte_50),
                        u32::from(made.byte_420),
                        u32::from(made.byte_421),
                        0,
                        made.engine,
                        made.word_57c,
                        u32::from(made.falcon_3a2),
                    ];
                    assert_eq!(words(fields[2]), expected, "line {line}: {row}");
                    counts[2] += 1;
                }
                "S" => {
                    let inputs: Vec<&str> = fields[0].split_whitespace().collect();
                    let mask = (inputs[1] != "-").then(|| hex(inputs[1]));
                    let (cac, begin, depth, thread_status) = (
                        hex(inputs[0]),
                        hex(inputs[2]) != 0,
                        hex(inputs[5]),
                        hex(inputs[6]),
                    );
                    let count = section_gpu_count(cac, mask);
                    let used = section_uses_thread_state(count);
                    let after = if used && thread_status == 0 {
                        section_depth(depth, begin)
                    } else {
                        depth
                    };
                    let expected = [
                        after,
                        u32::from(used),
                        u32::from(cac <= 0x1f && mask.is_some()),
                    ];
                    assert_eq!(words(fields[1]), expected, "line {line}: {row}");
                    counts[3] += 1;
                }
                _ => panic!("line {line}: unknown kind {kind}"),
            }
        }
        assert!(counts.iter().all(|&count| count > 0), "{counts:?}");
        // The two questions the NVDEC HS run asks, answered from the physical
        // V100 table.
        let index = kernel_fifo_slot_1b8(&records, 0, 0, 0x8f99_e100, 8).unwrap();
        assert_eq!(index, Ok(0x41));
        assert_eq!(kernel_fifo_slot_1b8(&records, 0, 8, 0x41, 6), Ok(Ok(15)));
        let summary: String = std::format!("{counts:?}");
        std::println!("compared {summary} original cases (X, B, C, S)");
    }
}
