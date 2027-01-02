//! Tests of `pmu_level`: transcript and unit tests, and the comparison with
//! the original instructions (`tools/check_gpu_pmu_level_binary.py`, oracle
//! `target/gpu-stage/original-pmu-level.txt`, variable
//! `NV_RS_PMU_LEVEL_ORACLE`).
extern crate std;
use super::*;
use crate::gpu::{pmu_events, pmu_fbq, pmu_irq_service, pmu_ls_start};
use std::{
    collections::BTreeMap,
    format,
    string::{String, ToString},
    vec::Vec,
};

/// Register values in read order per register (the last one repeats), a
/// value for unlisted registers, and the accesses made.
#[derive(Default)]
struct Model {
    reads: BTreeMap<u32, Vec<u32>>,
    default: Option<u32>,
    trace: Vec<String>,
    checks: Vec<u32>,
    lpwr: Vec<u32>,
}

impl Model {
    fn with(reads: &[(u32, u32)]) -> Self {
        let mut model = Self::default();
        for &(offset, value) in reads {
            model.reads.entry(offset).or_default().push(value);
        }
        model
    }

    fn events(&self) -> String {
        self.trace.join(" ")
    }
}

impl RegisterIo for Model {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let value = match self.reads.get_mut(&offset) {
            Some(values) if values.len() > 1 => values.remove(0),
            Some(values) => values[0],
            None => self.default.ok_or(NvStatus(0xffff))?,
        };
        self.trace.push(format!("r:{offset:x}:{value:x}"));
        Ok(value)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.trace.push(format!("w:{offset:x}:{value:x}"));
        Ok(())
    }
}

impl FuseDiagnostics for Model {
    fn jtag_asserted(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
}

impl MemoryIo for Model {
    type Timeout = ();

    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        self.trace.push("ts".to_string());
        Ok(())
    }

    fn timeout_check(&mut self, _: &mut (), line: u32) -> Result<NvStatus, NvStatus> {
        let status = if self.checks.is_empty() {
            0
        } else {
            self.checks.remove(0)
        };
        self.trace.push(format!("tc:{line:x}:{status:x}"));
        Ok(NvStatus(status))
    }

    fn yield_now(&mut self) -> Result<(), NvStatus> {
        self.trace.push("y".to_string());
        Ok(())
    }

    fn lpwr_043006(&mut self, enable: bool) -> Result<NvStatus, NvStatus> {
        self.trace.push(format!("lp:{:x}", u32::from(enable)));
        Ok(NvStatus(self.lpwr.remove(0)))
    }
}

fn number(text: &str) -> u32 {
    u32::from_str_radix(text, 16).unwrap()
}

/// Lines `first..=last` of the physical transcript as (kind, offset, value).
fn transcript(first: usize, last: usize) -> Vec<(String, u32, u32)> {
    let path = std::env::var("NV_RS_B3_BAR0_TRANSCRIPT").unwrap_or_else(|_| {
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../target/trace/b3-bar0.txt"
        )
        .to_string()
    });
    let text = std::fs::read_to_string(path).unwrap();
    text.lines()
        .skip(first - 1)
        .take(last - first + 1)
        .map(|line| {
            let mut fields = line.split_whitespace();
            let kind = fields.next().unwrap().to_string();
            let offset = number(fields.next().unwrap());
            let value = number(fields.next().unwrap().trim_start_matches("0x"));
            (kind, offset, value)
        })
        .collect()
}

fn transcript_present() -> bool {
    std::env::var_os("NV_RS_B3_BAR0_TRANSCRIPT").is_some()
        || std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../target/trace/b3-bar0.txt"
        ))
        .exists()
}

#[test]
fn traced_clock_registers_give_540_mhz() {
    // Transcript lines 147426-147429.
    let mut model = Model::with(&[
        (CLOCK_MUX, 3),
        (CLOCK_DIVIDER, 0x8710_0004),
        (CLOCK_PLL_CONFIG, 0x202_0015),
        (CLOCK_PLL_COEFFICIENT, 0x6_3c01),
    ]);
    assert_eq!(
        clock_domain_13_khz(&mut model, false, false),
        Ok(Ok(540_000))
    );
    assert_eq!(
        model.events(),
        "r:137190:3 r:137280:87100004 r:e800:2020015 r:e804:63c01"
    );
    // The first word of the argument block (`pmu_ls_start::Arguments`).
    assert_eq!(540_000u32.wrapping_mul(1000), 0x202f_bf00);
}

#[test]
fn clock_domain_classifies_invalid_pll_and_alternate_mux_separately() {
    // Divider selected; PLL enabled with m == 0 or n == 0 is an invalid PLL,
    // not an unconfigured multiplexer input.
    for coefficient in [0x0000_3c00u32, 0x0000_0001] {
        let mut model = Model::with(&[
            (CLOCK_MUX, 3),
            (CLOCK_DIVIDER, 0x8710_0004),
            (CLOCK_PLL_CONFIG, 0x202_0015),
            (CLOCK_PLL_COEFFICIENT, coefficient),
        ]);
        assert_eq!(
            clock_domain_13_classified(&mut model, false, false),
            Ok(ClockDomain13::InvalidPll)
        );
        assert_eq!(
            clock_domain_13_khz(&mut model, false, false),
            Ok(Err(INVALID_STATE))
        );
    }
    // Divider selected; PLL config bit 1 refused without the GPU gates.
    let mut refused_gate = Model::with(&[
        (CLOCK_MUX, 3),
        (CLOCK_DIVIDER, 0x8710_0004),
        (CLOCK_PLL_CONFIG, 0x202_0017),
        (CLOCK_PLL_COEFFICIENT, 0x6_3c01),
    ]);
    assert_eq!(
        clock_domain_13_classified(&mut refused_gate, false, false),
        Ok(ClockDomain13::InvalidPll)
    );
    // Multiplexer input 0 has no schematic source: fallback candidate.
    let mut alternate = Model::with(&[(CLOCK_MUX, 2)]);
    assert_eq!(
        clock_domain_13_classified(&mut alternate, false, false),
        Ok(ClockDomain13::AlternateMux)
    );
    assert_eq!(
        clock_domain_13_khz(&mut alternate, false, false),
        Ok(Err(INVALID_STATE))
    );
    // A word matching no table pair reports frequency 0 with status OK.
    let mut unmatched = Model::with(&[(CLOCK_MUX, 1)]);
    assert_eq!(
        clock_domain_13_classified(&mut unmatched, false, false),
        Ok(ClockDomain13::Khz(0))
    );
    assert_eq!(clock_domain_13_khz(&mut unmatched, false, false), Ok(Ok(0)));
    // A divider input with the PLL enable bit clear also reports Khz(0);
    // callers must refuse it instead of substituting a fallback clock.
    let mut disabled_pll = Model::with(&[
        (CLOCK_MUX, 3),
        (CLOCK_DIVIDER, 0x8710_0004),
        (CLOCK_PLL_CONFIG, 0x202_0014),
        (CLOCK_PLL_COEFFICIENT, 0x6_3c01),
    ]);
    assert_eq!(
        clock_domain_13_classified(&mut disabled_pll, false, false),
        Ok(ClockDomain13::Khz(0))
    );
    assert_eq!(
        clock_domain_13_khz(&mut disabled_pll, false, false),
        Ok(Ok(0))
    );
    // Input 8 is the fixed 27 MHz source itself.
    let mut source = Model::with(&[(CLOCK_MUX, 8)]);
    assert_eq!(
        clock_domain_13_classified(&mut source, false, false),
        Ok(ClockDomain13::Khz(CLOCK_SOURCE_KHZ))
    );
}

#[test]
fn clock_domain_rejects_pri_fault_and_bus_loss() {
    for (bad, expected) in [(0xbadf_5000, INVALID_STATE), (u32::MAX, GPU_LOST)] {
        for reg in [
            CLOCK_MUX,
            CLOCK_DIVIDER,
            CLOCK_PLL_CONFIG,
            CLOCK_PLL_COEFFICIENT,
        ] {
            let mut model = Model::with(&[
                (CLOCK_MUX, 3),
                (CLOCK_DIVIDER, 0x8710_0004),
                (CLOCK_PLL_CONFIG, 0x202_0015),
                (CLOCK_PLL_COEFFICIENT, 0x6_3c01),
            ]);
            model.reads.insert(reg, std::vec![bad]);
            assert_eq!(
                clock_domain_13_classified(&mut model, false, false),
                Err(expected),
                "classified reg={reg:#x} bad={bad:#x}"
            );
            assert_eq!(
                clock_domain_13_khz(&mut model, false, false),
                Err(expected),
                "khz reg={reg:#x} bad={bad:#x}"
            );
        }
    }
}

#[test]
fn clock_and_fuse_reads_equal_the_transcript() {
    if !transcript_present() {
        return;
    }
    // 147426-147429: the clock manager; 147430-147431: OBJFUSE+150.
    let lines = transcript(147426, 147431);
    let reads: Vec<(u32, u32)> = lines.iter().map(|line| (line.1, line.2)).collect();
    assert!(lines.iter().all(|line| line.0 == "R"));
    let mut model = Model::with(&reads);
    let khz = clock_domain_13_khz(&mut model, false, false)
        .unwrap()
        .unwrap();
    let (status, byte) = fuse_slot_150(&mut model, false, false, true).unwrap();
    let expected: Vec<String> = reads
        .iter()
        .map(|(offset, value)| format!("r:{offset:x}:{value:x}"))
        .collect();
    assert_eq!(model.trace, expected);
    assert_eq!((khz, status, byte), (540_000, NvStatus::OK, false));
    // With these answers `_nv051947rm` builds the traced argument words:
    // frequency 0x202fbf00 (line 147435) and flags 0 (line 147445).
    let block = transcript(147435, 147446);
    assert_eq!(block[0], ("W".to_string(), pmu_ls_start::DMEMD, khz * 1000));
    assert_eq!(block[10], ("W".to_string(), pmu_ls_start::DMEMD, 0));
}

#[test]
fn wait_passes_of_the_transcript_decide_as_the_original_did() {
    if !transcript_present() {
        return;
    }
    // The PMU row of the traced board's interrupt table has PMC bit 24.
    let mask = 1 << 24;
    let gate = PassGate {
        gpu_915: true,
        gpu_917: false,
        gpu_918: 0,
        gpu_926: false,
        gpu_69e4: 0,
    };
    // (first line of the pass, whether the PMU service follows it).
    for (first, serviced) in [
        (147613, true),
        (147629, false),
        (164973, true),
        (165025, true),
    ] {
        let lines = transcript(first, first + 40);
        assert_eq!(
            (lines[0].0.as_str(), lines[0].1),
            ("R", BOOT0),
            "line {first}"
        );
        assert_eq!((lines[1].0.as_str(), lines[1].1), ("R", PMC_INTR_0));
        let mut model = Model::with(&[(BOOT0, lines[0].2), (PMC_INTR_0, lines[1].2)]);
        assert_eq!(interrupt_pass(&mut model, &gate, mask), Ok(serviced));
        assert_eq!(model.trace.len(), 2);
        // The PMU service begins with IRQSTAT (`pmu_irq_service`).
        let follows = lines[2..]
            .iter()
            .take_while(|line| !(line.0 == "R" && line.1 == BOOT0))
            .any(|line| line.0 == "R" && line.1 == pmu_irq_service::IRQSTAT);
        assert_eq!(follows, serviced, "pass at line {first}");
    }
    let mut lost = Model::with(&[(BOOT0, 0xffff_ffff)]);
    let gone = PassGate {
        gpu_915: false,
        ..gate
    };
    assert_eq!(interrupt_pass(&mut lost, &gone, mask), Ok(false));
    assert_eq!(lost.events(), "r:0:ffffffff");
    let mut resuming = Model::with(&[(BOOT0, 0x1400_00a1)]);
    let state = PassGate {
        gpu_69e4: 3,
        ..gate
    };
    assert_eq!(interrupt_pass(&mut resuming, &state, mask), Ok(false));
    assert_eq!(resuming.trace.len(), 1);
}

#[test]
fn interrupt_pass_and_memory_system_reject_pri_fault_and_bus_loss() {
    let gate = PassGate {
        gpu_915: true,
        gpu_917: false,
        gpu_918: 0,
        gpu_926: false,
        gpu_69e4: 0,
    };
    let mask = 1 << 24;
    for (bad, expected) in [(0xbadf_5000, INVALID_STATE), (u32::MAX, GPU_LOST)] {
        // BOOT0 == 0xffff_ffff is only reported by `_nv013843rm` and ends via gpu_915.
        let gone = PassGate {
            gpu_915: false,
            ..gate
        };
        let mut lost_boot0 = Model::with(&[(BOOT0, bad)]);
        assert_eq!(interrupt_pass(&mut lost_boot0, &gone, mask), Ok(false));

        // PMC_INTR_0 must fail closed on PRI fault and bus loss.
        let mut bad_intr = Model::with(&[(BOOT0, 0x1400_00a1), (PMC_INTR_0, bad)]);
        assert_eq!(interrupt_pass(&mut bad_intr, &gate, mask), Err(expected));

        // LTC_COUNT must fail closed before writing LTC_BROADCAST + LTC_COMMAND.
        let mut bad_count = Model::with(&[(LTC_COUNT, bad)]);
        assert_eq!(
            memory_system_044310(&mut bad_count, 0, false),
            Err(expected)
        );
        assert_eq!(bad_count.trace.len(), 1);

        // LTC_SLICES must fail closed before polling non-existent slices.
        let mut bad_slices = Model::with(&[(LTC_COUNT, 1), (LTC_BASE + LTC_SLICES, bad)]);
        assert_eq!(
            memory_system_044310(&mut bad_slices, 0, false),
            Err(expected)
        );

        // LTC_SLICE_STATUS must fail closed instead of treating 0xbadf_5000 as idle.
        let mut bad_status = Model::with(&[
            (LTC_COUNT, 1),
            (LTC_BASE + LTC_SLICES, 1 << 28),
            (LTC_BASE + LTC_SLICE_STATUS, bad),
        ]);
        assert_eq!(
            memory_system_044310(&mut bad_status, 0, false),
            Err(expected)
        );
    }
}

#[test]
fn flushes_of_the_start_and_of_a_command_post() {
    let bound = BusGates::running(true);
    // PMU Load after the instance block initialisation: the BAR2 read only.
    assert_eq!(
        kernel_bus_flush(1, &bound),
        BusFlush {
            section: true,
            bar2_read: true,
            ..BusFlush::default()
        }
    );
    // The command post: a fence and the BAR2 read (the transcript extract
    // shows one 4-byte BAR2 read after each command element).
    assert_eq!(
        kernel_bus_flush(3, &bound),
        BusFlush {
            section: true,
            fence: true,
            bar2_read: true,
            ..BusFlush::default()
        }
    );
    assert!(kernel_bus_flush(3, &BusGates::running(false)).asserted);
}

#[test]
fn gv100_values() {
    assert_eq!(gcx_child_slot_30(false), Ok(NvStatus::OK));
    assert_eq!(gcx_child_slot_30(true), Err(NvStatus::NOT_SUPPORTED));
    // The Lpwr control mask of a GV100 is zero (`gr_level::pg_controls`).
    let controls = gr_level::pg_controls(true, false);
    assert!(!lpwr_043006_acts(
        true,
        false,
        controls,
        gr_level::PG_CONTROL_0_FEATURES
    ));
    // The traced Load ends with the four gating writes (lines 147453-147456).
    let lpwr = crate::gpu::clock_gating_providers::GV100_OBJECT_22C8;
    assert!(lpwr_gating(GV100_PMU_AF8, Some(&lpwr)));
    assert!(!lpwr_gating(GV100_PMU_AF8, None));
    assert_eq!(
        lpwr_gating(GV100_PMU_AF8, Some(&lpwr)),
        pmu_ls_start::Inputs::traced_v100().lpwr_gating
    );
    // The detached event the unload waits for is the PMU class's own.
    assert!(pmu_events::handler(pmu_events::DETACHED.0, pmu_events::DETACHED.1).is_some());
    let gate = RequestGate {
        gpu_917: false,
        gpu_918: 0,
        gpu_926: false,
        gpu_c98: false,
        gpu_d78: false,
        kernel_48: false,
    };
    assert_eq!(request_gate(&gate), Ok(None));
}

#[test]
fn boot_words_of_both_descriptor_layouts() {
    let mut record = [0u8; 0x90];
    record[8] = 4;
    record[0xc..0x10].copy_from_slice(&0x249_8436u32.to_le_bytes());
    record[0x60..0x64].copy_from_slice(&0x5e00u32.to_le_bytes());
    let words = BootWords {
        boot_vector: 0x5e00,
        os_version: 0x249_8436,
    };
    assert_eq!(boot_words(&record), Some(words));
    record[0x50] = 1;
    assert_eq!(boot_words(&record), None);
    // An older record: no word at +50, later fields four bytes lower.
    let mut old = [0u8; 0x90];
    old[8] = 3;
    old[0xc..0x10].copy_from_slice(&0x249_8436u32.to_le_bytes());
    old[0x5c..0x60].copy_from_slice(&0x5e00u32.to_le_bytes());
    assert_eq!(boot_words(&old), Some(words));
    assert_eq!(boot_words(&old[..0x5e]), None);
}

#[test]
#[ignore = "needs NV_RS_GV100_FIRMWARE"]
fn boot_words_of_the_real_container() {
    let bytes = std::fs::read(std::env::var_os("NV_RS_GV100_FIRMWARE").unwrap()).unwrap();
    let pack = Pack::parse(&bytes).unwrap();
    let mut workspace = Workspace::default();
    let mut scratch = std::vec![0u8; 0x1000];
    let words = pmu_boot_words(&pack, &mut scratch, &mut workspace).unwrap();
    // Transcript lines 147447 (`W 10a104`) and 147452 (`W 10a080`).
    assert_eq!(
        words,
        BootWords {
            boot_vector: 0x5e00,
            os_version: 0x249_8436,
        }
    );
    let traced = pmu_ls_start::Inputs::traced_v100();
    assert_eq!(
        (words.boot_vector, words.os_version),
        (traced.boot_vector, traced.os_version)
    );
    if transcript_present() {
        let lines = transcript(147447, 147452);
        assert_eq!(
            lines[0],
            ("W".to_string(), pmu_ls_start::BOOTVEC, words.boot_vector)
        );
        assert_eq!(
            lines[5],
            ("W".to_string(), pmu_ls_start::OS, words.os_version)
        );
    }
}

fn oracle(kind: &str) -> Vec<Vec<String>> {
    let path = std::env::var("NV_RS_PMU_LEVEL_ORACLE").unwrap();
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| line.split('|').map(str::to_string).collect::<Vec<_>>())
        .filter(|row| row[0] == kind)
        .collect()
}

fn listed(text: &str) -> Vec<u32> {
    text.split(',')
        .filter(|item| !item.is_empty())
        .map(number)
        .collect()
}

/// `key=value` fields of a label.
fn fields(text: &str) -> BTreeMap<String, u32> {
    text.split_whitespace()
        .map(|item| {
            let (key, value) = item.split_once('=').unwrap();
            (key.to_string(), number(value))
        })
        .collect()
}

#[test]
#[ignore = "needs NV_RS_PMU_LEVEL_ORACLE"]
fn compare_original_clock_domain() {
    let schematic = oracle("CS");
    assert_eq!(schematic.len(), 1);
    let row = &schematic[0];
    // Inputs, register, table and node parameters of the original schematic.
    assert_eq!(number(&row[1]) as usize, CLOCK_MUX_TABLE.len());
    assert_eq!((number(&row[2]), number(&row[3])), (0, CLOCK_MUX));
    let table: Vec<(u32, u32)> = row[4]
        .split(',')
        .map(|pair| {
            let (mask, value) = pair.split_once(':').unwrap();
            (number(mask), number(value))
        })
        .collect();
    assert_eq!(table, CLOCK_MUX_TABLE);
    assert_eq!(row[5], "00010000100111");
    assert_eq!(number(&row[6]), CLOCK_DIVIDER);
    // Field index 0, limits 0x3f and 0x22 of the divider.
    assert_eq!(row[7], "003f22");
    assert_eq!(
        (number(&row[8]), number(&row[9])),
        (CLOCK_PLL_CONFIG, CLOCK_PLL_COEFFICIENT)
    );
    assert_eq!(number(&row[10]) & 0x80, 0);
    assert_eq!(number(&row[11]), CLOCK_SOURCE_KHZ);

    let mut compared = 0;
    let mut refused = 0;
    for kind in ["CT", "C"] {
        for row in oracle(kind) {
            let values: Vec<u32> = row[1].split(' ').map(number).collect();
            let flags = row[2].as_bytes();
            let mut model = Model::with(&[
                (CLOCK_MUX, values[0]),
                (CLOCK_DIVIDER, values[1]),
                (CLOCK_PLL_CONFIG, values[2]),
                (CLOCK_PLL_COEFFICIENT, values[3]),
            ]);
            let result = clock_domain_13_khz(&mut model, flags[0] == b'1', flags[1] == b'1');
            let (status, khz) = (number(&row[3]), number(&row[4]));
            match result {
                Ok(Ok(value)) => assert_eq!((0, value), (status, khz), "{row:?}"),
                Ok(Err(found)) => assert_eq!((found.0, 0), (status, khz), "{row:?}"),
                Err(refusal) => {
                    assert_eq!(refusal, NvStatus::NOT_SUPPORTED);
                    assert!(row[5].starts_with(&model.events()), "{row:?}");
                    refused += 1;
                    continue;
                }
            }
            assert_eq!(model.events(), row[5], "{row:?}");
            compared += 1;
        }
    }
    assert!(compared > 200 && refused > 0, "{compared} {refused}");
    std::println!("clock domain 0x13: {compared} rows equal, {refused} refused selections");
}

#[test]
#[ignore = "needs NV_RS_PMU_LEVEL_ORACLE"]
fn compare_original_fuse_slot_150() {
    let mut compared = 0;
    for kind in ["FT", "F"] {
        for row in oracle(kind) {
            let mut model = Model::with(&[(gr_level::JTAG_REGISTER, number(&row[1]))]);
            model.default = Some(number(&row[2]));
            let (status, byte) =
                fuse_slot_150(&mut model, false, false, number(&row[3]) != 0).unwrap();
            assert_eq!(
                (status.0, u32::from(byte)),
                (number(&row[4]), number(&row[5])),
                "{row:?}"
            );
            assert_eq!(model.events(), row[6], "{row:?}");
            compared += 1;
        }
    }
    assert_eq!(compared, 41);
}

#[test]
#[ignore = "needs NV_RS_PMU_LEVEL_ORACLE"]
fn compare_original_gcx_child_and_bus_flush() {
    for row in oracle("G") {
        let result = gcx_child_slot_30(number(&row[1]) != 0);
        match result {
            Ok(status) => assert_eq!((status.0, ""), (number(&row[3]), row[4].as_str())),
            // The surfaces the original maps there.
            Err(_) => assert!(row[4].starts_with("sm:"), "{row:?}"),
        }
    }
    let rows = oracle("K");
    for row in &rows {
        let gpu = fields(&row[2]);
        let bus = fields(&row[3]);
        let byte = |map: &BTreeMap<String, u32>, key: &str, default: u32| {
            map.get(key).copied().unwrap_or(default) != 0
        };
        let gates = BusGates {
            gpu_e00: byte(&gpu, "ge00", 0),
            gpu_4de7: byte(&gpu, "g4de7", 0),
            gpu_52f9: byte(&gpu, "g52f9", 0),
            gpu_91c: byte(&gpu, "g91c", 0),
            gpu_915: byte(&gpu, "g915", 1),
            gpu_917: byte(&gpu, "g917", 0),
            gpu_918: u16::from(byte(&gpu, "g918", 0)) | u16::from(byte(&gpu, "g919", 0)) << 8,
            gpu_91e: byte(&gpu, "g91e", 0),
            gpu_926: byte(&gpu, "g926", 0),
            bus_acbc: byte(&bus, "bacbc", 0),
            bus_acd8: byte(&bus, "bacd8", 0),
            flush_pointer: byte(&bus, "bacd0", 0) || byte(&bus, "b7c48", 0),
        };
        let flush = kernel_bus_flush(number(&row[1]), &gates);
        let mut expected = Vec::new();
        if flush.section {
            expected.push("gs:0:1:1".to_string());
            if flush.pramin_read {
                expected.push("r:700000:1234".to_string());
            }
            expected.push("gs:0:1:0".to_string());
        } else {
            assert_eq!(flush, BusFlush::default());
        }
        assert_eq!(expected.join(" "), row[5], "{row:?}");
        assert_eq!(number(&row[4]), 0);
    }
    assert_eq!(rows.len(), 119);
}

#[test]
#[ignore = "needs NV_RS_PMU_LEVEL_ORACLE"]
fn compare_original_request_gates() {
    let rows = oracle("Q");
    for row in &rows {
        let gpu = fields(&row[1]);
        let byte = |key: &str| gpu.get(key).copied().unwrap_or(0) != 0;
        let gate = RequestGate {
            gpu_917: byte("g917"),
            gpu_918: u16::from(byte("g918")) | u16::from(byte("g919")) << 8,
            gpu_926: byte("g926"),
            gpu_c98: byte("gc98"),
            gpu_d78: byte("gd78"),
            kernel_48: row[2].as_bytes()[1] == b'1',
        };
        let status = number(&row[5]);
        // Nothing was posted in any of these rows.
        assert_eq!(row[6], "0");
        match request_gate(&gate) {
            Ok(Some(found)) => assert_eq!(found.0, status, "{row:?}"),
            // The size test of `pmu_fbq::Transport::execute_on`.
            Ok(None) => {
                assert!(number(&row[3]) as usize > pmu_fbq::REQUEST_BYTES_LIMIT);
                assert_eq!(status, pmu_fbq::TOO_LARGE.0);
            }
            // The PCI presence test answered "absent" in the oracle.
            Err(_) => assert_eq!(status, GPU_LOST.0, "{row:?}"),
        }
    }
    assert_eq!(rows.len(), 8);
}

#[test]
#[ignore = "needs NV_RS_PMU_LEVEL_ORACLE"]
fn compare_original_lpwr_043006() {
    let rows = oracle("L");
    for row in &rows {
        let flags = row[4].as_bytes();
        let controls = (flags[2] == b'1').then(|| number(&row[1]));
        let acts = lpwr_043006_acts(
            flags[0] == b'1',
            flags[1] == b'1',
            controls,
            number(&row[2]),
        );
        assert_eq!(acts, !row[7].is_empty(), "{row:?}");
        assert_eq!(number(&row[5]), 0);
    }
    assert_eq!(rows.len(), 20);
}

#[test]
#[ignore = "needs NV_RS_PMU_LEVEL_ORACLE"]
fn compare_original_memory_system_044310() {
    let objects = oracle("MB");
    let bases = listed(&objects[0][2]);
    assert_eq!(number(&objects[0][1]), LTC_OBJECTS + 1);
    for (index, base) in bases.iter().enumerate() {
        if index < LTC_OBJECTS as usize {
            assert_eq!(*base, LTC_BASE + LTC_STRIDE * index as u32);
        } else {
            assert_eq!(*base, LTC_BROADCAST);
        }
    }
    let rows = oracle("M");
    for row in &rows {
        let mut model = Model {
            default: Some(number(&row[2])),
            checks: listed(&row[4]),
            lpwr: listed(&row[5]),
            ..Model::default()
        };
        for item in row[3].split_whitespace() {
            let (offset, values) = item.split_once('=').unwrap();
            model.reads.insert(number(offset), listed(values));
        }
        let status =
            memory_system_044310(&mut model, number(&row[1]), number(&row[6]) != 0).unwrap();
        assert_eq!(status.0, number(&row[7]), "{row:?}");
        assert_eq!(model.events(), row[8], "{row:?}");
    }
    assert_eq!(rows.len(), 29);
    // The traced V100 (LTC words of transcript lines 167043-167059): one
    // command write and 16 x 4 slices that read idle.
    let traced = &rows[0];
    assert_eq!(traced[8].matches("w:17e26c:1").count(), 1);
    assert_eq!(traced[8].matches("ts").count(), 64);
}

#[test]
#[ignore = "needs NV_RS_PMU_LEVEL_ORACLE"]
fn compare_original_object_bytes_and_boot_words() {
    let rows = oracle("B");
    let pmu = fields(&rows[0][2]);
    for (key, value) in [
        ("42b", GV100_PMU_42B),
        ("5c7", GV100_PMU_5C7),
        ("563", GV100_PMU_563),
        ("43b", GV100_PMU_43B),
        ("9a2", GV100_PMU_9A2),
        ("56c", GV100_PMU_56C),
        ("570", GV100_PMU_570),
        ("af8", GV100_PMU_AF8),
        // `gr_level::pg_controls`: Pmu+5de stays clear on a GV100.
        ("5de", false),
    ] {
        assert_eq!(pmu[key] != 0, value, "PMU+{key}");
    }
    assert_eq!(fields(&rows[0][3])["cb0"], GV100_PMU_CB0);
    for (row, falcon) in rows[1..4].iter().zip([
        pmu_fbq::FALCON_SEC2,
        pmu_fbq::FALCON_FECS,
        pmu_fbq::FALCON_GPCCS,
    ]) {
        assert_eq!(row[1], format!("falcon{falcon:x}"));
        assert_eq!(number(&row[2]), 0);
        let bytes = fields(&row[3]);
        assert_eq!(bytes["3ac"] != 0, GV100_FALCON_3AC);
        assert_eq!((bytes["3a7"], bytes["3a2"]), (1, 1));
        assert_eq!(fields(&row[4])["608"], falcon);
    }
    let descriptor = &oracle("D")[0];
    let mut record = [0u8; 0x90];
    record[8..12].copy_from_slice(&number(&descriptor[1]).to_le_bytes());
    record[0x50..0x54].copy_from_slice(&number(&descriptor[2]).to_le_bytes());
    record[0x60..0x64].copy_from_slice(&number(&descriptor[3]).to_le_bytes());
    record[0xc..0x10].copy_from_slice(&number(&descriptor[4]).to_le_bytes());
    let traced = pmu_ls_start::Inputs::traced_v100();
    assert_eq!(
        boot_words(&record),
        Some(BootWords {
            boot_vector: traced.boot_vector,
            os_version: traced.os_version,
        })
    );
}
