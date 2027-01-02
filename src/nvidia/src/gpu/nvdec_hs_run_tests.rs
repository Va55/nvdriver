extern crate std;
use super::*;

const DMEM_ARGUMENT: NvStatus = NvStatus(0x1f);
use crate::gpu::clock_gating::Inputs as ClockInputs;
use std::{
    boxed::Box, collections::BTreeMap, format, string::String, string::ToString, vec, vec::Vec,
};

/// GPU+de0 in the oracle harness and on the traced V100 (written to 0x84084).
const BOOT0: u32 = 0x1400_00a1;
const CLOCK: ClockInputs = ClockInputs {
    gpu_22c8: None,
    gpu_6d41: false,
};

/// Write flag, BAR0 offset, value.
type Access = (bool, u32, u32);

/// Register values come from per-offset lists whose last value repeats, or,
/// with `script`, from a transcript every access must follow in order.
#[derive(Default)]
struct Model {
    reads: BTreeMap<u32, Vec<u32>>,
    script: Option<(Vec<Access>, usize)>,
    checks: Vec<u32>,
    inputs: BTreeMap<String, String>,
    trace: Vec<String>,
}

impl Model {
    fn n(&self, key: &str) -> u32 {
        u64::from_str_radix(&self.inputs[key], 16).unwrap() as u32
    }
}

impl RegisterIo for Model {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let value = if let Some((script, position)) = &mut self.script {
            let (write, expected, value) = script[*position];
            assert!(
                !write && expected == offset,
                "access {position}: read {offset:x}, transcript has {expected:x}"
            );
            *position += 1;
            value
        } else {
            let values = self
                .reads
                .get_mut(&offset)
                .unwrap_or_else(|| panic!("unexpected read of {offset:x}"));
            if values.len() > 1 {
                values.remove(0)
            } else {
                values[0]
            }
        };
        self.trace.push(format!("r:{offset:x}:{value:x}"));
        Ok(value)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        if let Some((script, position)) = &mut self.script {
            assert_eq!(
                script[*position],
                (true, offset, value),
                "access {position}"
            );
            *position += 1;
        }
        self.trace.push(format!("w:{offset:x}:{value:x}"));
        Ok(())
    }
}

impl clock_gating::Services for Model {
    fn feature_state(&mut self, feature: u32, descriptor: u32) -> Result<u32, NvStatus> {
        let state = self.n(if feature == 7 { "fs7" } else { "fs13" });
        self.trace
            .push(format!("fs:{feature:x}:{descriptor:x}:{state:x}"));
        Ok(state)
    }
    fn record_feature(
        &mut self,
        feature: u32,
        descriptor: u32,
        flag: bool,
    ) -> Result<(), NvStatus> {
        self.trace.push(format!(
            "rf:{feature:x}:{descriptor:x}:{:x}",
            u32::from(flag)
        ));
        Ok(())
    }
    fn graphics_select(&mut self) -> Result<(), NvStatus> {
        unreachable!()
    }
    fn graphics_write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
        unreachable!()
    }
    fn nv042890(&mut self) -> Result<bool, NvStatus> {
        unreachable!()
    }
    fn nv042924(&mut self) -> Result<(), NvStatus> {
        unreachable!()
    }
    fn nv042925(&mut self) -> Result<(), NvStatus> {
        unreachable!()
    }
    fn child_slot_118(&mut self, _: bool) -> Result<(), NvStatus> {
        unreachable!()
    }
    fn child_slot_178(&mut self, _: u32) -> Result<bool, NvStatus> {
        unreachable!()
    }
    fn graphics_slot_c78(&mut self) -> Result<u32, NvStatus> {
        unreachable!()
    }
    fn graphics_slot_1038(&mut self) -> Result<(), NvStatus> {
        unreachable!()
    }
}

impl Io for Model {
    type Timeout = ();
    fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
        self.trace.push(format!("t:{microseconds:x}"));
        Ok(())
    }
    fn timeout_reset(&mut self) -> Result<(), NvStatus> {
        self.trace.push("tr".to_string());
        Ok(())
    }
    fn timeout_start(&mut self, microseconds: u32, flags: u32) -> Result<(), NvStatus> {
        self.trace.push(format!("ts:{microseconds:x}:{flags:x}"));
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
    fn fifo_lookup(
        &mut self,
        input_type: u32,
        input: u32,
        output_type: u32,
    ) -> Result<Result<u32, NvStatus>, NvStatus> {
        let (status, value) = match (input_type, output_type) {
            (0, 8) => (self.n("ia"), self.n("ix")),
            (8, 6) => (self.n("ba"), self.n("bx")),
            other => panic!("FIFO lookup {other:?}"),
        };
        let out = if status == 0 { value } else { 0 };
        self.trace.push(format!(
            "fi:{input_type:x}:{input:x}:{output_type:x}:{status:x}:{out:x}"
        ));
        Ok(if status == 0 {
            Ok(value)
        } else {
            Err(NvStatus(status))
        })
    }
    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus> {
        self.trace.push(format!("gs:{:x}", u32::from(begin)));
        Ok(())
    }
    fn lsfm_manages_falcon(&mut self) -> Result<bool, NvStatus> {
        Ok(self.n("lsfm") != 0)
    }
    fn vbios_slot_270(&mut self) -> Result<bool, NvStatus> {
        let value = self.n("vb");
        self.trace.push(format!("vb:{value:x}"));
        Ok(value != 0)
    }
    fn fuse_register_67c(&mut self) -> Result<u32, NvStatus> {
        let value = self.n("fu");
        self.trace.push(format!("fu:{value:x}"));
        Ok(value)
    }
    fn gpu_slot_3b8(&mut self) -> Result<bool, NvStatus> {
        let value = self.n("g3");
        self.trace.push(format!("g3:{value:x}"));
        Ok(value != 0)
    }
}

fn model(pairs: &[(&str, &str)], reads: &[(u32, &[u32])]) -> Model {
    Model {
        reads: reads
            .iter()
            .map(|(offset, values)| (*offset, values.to_vec()))
            .collect(),
        inputs: pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect(),
        ..Model::default()
    }
}

fn gpu_flags(model: &Model) -> GpuFlags {
    let flag = |key: &str| model.inputs.get(key).is_some_and(|value| value != "0");
    GpuFlags {
        byte_915: flag("g915"),
        byte_917: flag("g917"),
        byte_918: flag("g918"),
        byte_919: flag("g919"),
        byte_926: flag("g926"),
    }
}

fn run_inputs(model: &Model) -> Inputs {
    let flag = |key: &str| model.inputs.get(key).is_some_and(|value| value != "0");
    Inputs {
        nvdec: flag("nvdec").then(|| Nvdec {
            byte_50: flag("n50"),
            byte_423: flag("n423"),
        }),
        gpu: gpu_flags(model),
        clock: CLOCK,
        clock_table: clock_gating::ChipTable::Gv100,
        load_flags: model.inputs.get("flags").map_or(0, |_| model.n("flags")),
        max_imem_words: 0x4000,
        max_vpr_index_writes: 16,
    }
}

fn falcon(model: &Model) -> Falcon {
    let mut falcon = Falcon::gv100_nvdec(BOOT0);
    falcon.byte_3a6 = model.n("f3a6") != 0;
    falcon.byte_3b4 = model.n("f3b4") != 0;
    falcon.engine = model.n("eng");
    falcon
}

fn falcon_state(falcon: &Falcon) -> BTreeMap<String, u64> {
    [
        ("3a0", u64::from(falcon.byte_3a0)),
        ("3a2", u64::from(falcon.byte_3a2)),
        ("3a5", u64::from(falcon.byte_3a5)),
        ("3a7", u64::from(falcon.byte_3a7)),
        ("3ab", u64::from(falcon.byte_3ab)),
        ("583", u64::from(falcon.byte_583)),
        ("5d4", u64::from(falcon.byte_5d4)),
        ("5d5", u64::from(falcon.byte_5d5)),
        ("582", u64::from(falcon.word_582)),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect()
}

const SLOT_220: [(&str, &str); 13] = [
    ("lsfm", "0"),
    ("g917", "0"),
    ("g918", "0"),
    ("g919", "0"),
    ("g926", "0"),
    ("f3a6", "0"),
    ("f3b4", "0"),
    ("eng", "8f99e100"),
    ("fs7", "0"),
    ("fs13", "0"),
    ("ia", "0"),
    ("ix", "41"),
    ("ba", "0"),
];

#[test]
fn reset_reproduces_the_traced_register_sequence() {
    let mut pairs = SLOT_220.to_vec();
    pairs.push(("bx", "f"));
    let mut io = model(
        &pairs,
        &[
            (
                0x200,
                &[
                    0x1fec_dff1,
                    0x1fec_dff1,
                    0x1fec_5ff1,
                    0x1fec_5ff1,
                    0x1fec_5ff1,
                    0x1fec_dff1,
                ],
            ),
            (0x84048, &[4]),
            (0x8412c, &[0x996b_1136]),
            (0x84040, &[0]),
            (0x8410c, &[3, 1]),
        ],
    );
    let mut state = falcon(&io);
    let inputs = run_inputs(&io);
    assert_eq!(
        falcon_slot_220(&mut io, &mut state, &inputs, false),
        Ok(NvStatus::OK)
    );
    let accesses: Vec<&str> = io
        .trace
        .iter()
        .map(String::as_str)
        .filter(|entry| entry.starts_with("r:") || entry.starts_with("w:"))
        .collect();
    // Transcript lines 139279 to 139299 of the traced V100.
    assert_eq!(
        accesses,
        [
            "r:200:1fecdff1",
            "r:84048:4",
            "w:84014:ffffffff",
            "r:200:1fecdff1",
            "w:200:1fec5ff1",
            "r:200:1fec5ff1",
            "r:200:1fec5ff1",
            "r:200:1fec5ff1",
            "w:200:1fecdff1",
            "r:8412c:996b1136",
            "r:8412c:996b1136",
            "r:84040:0",
            "w:84040:0",
            "r:8410c:3",
            "r:8410c:1",
            "r:200:1fecdff1",
            "w:84084:140000a1",
            "w:85320:42",
            "w:84134:20008",
            "w:85324:0",
            "w:85328:3fff",
            "w:8532c:800000",
            "w:85330:ffff000e",
            "w:84674:0",
        ]
    );
    assert!(state.byte_3a5 && !state.byte_3a7 && state.byte_3a0);
    assert_eq!((state.byte_5d5, state.byte_5d4), (3, 0x60));
    assert_eq!(
        falcon_slot_220(&mut io, &mut state, &inputs, true),
        Ok(NvStatus::OK)
    );
    assert!(!state.byte_3a5 && state.byte_3a7);
}

#[test]
fn loader_places_code_data_and_start() {
    let mut pairs = SLOT_220.to_vec();
    pairs.push(("bx", "f"));
    // PMC enable without the engine bit: the reset touches nothing before.
    let mut io = model(
        &pairs,
        &[
            (0x200, &[0x1fec_5ff1]),
            (0x8412c, &[0]),
            (0x84040, &[7]),
            (0x8410c, &[0]),
            (0x84624, &[0x110]),
            (0x84100, &[0x50]),
            (0x841c4, &[0xaabb_ccdd]),
        ],
    );
    let mut state = falcon(&io);
    let inputs = run_inputs(&io);
    let image: Vec<u8> = (0..0x400u32).map(|value| value as u8).collect();
    // 8 bytes of code at image+0x100 with tag 0x100, 0x104 secure bytes from
    // image+0x200 with tag 0x200, 6 data bytes from image+0x10.
    let layout = Layout([0x100, 8, 0x10, 6, 1, 0x200, 0x104, 0, 0]);
    assert_eq!(
        direct_load(&mut io, &mut state, &inputs, layout, &image),
        Ok(NvStatus::OK)
    );
    let tail: Vec<&str> = io
        .trace
        .iter()
        .map(String::as_str)
        .skip_while(|entry| *entry != "r:84624:110")
        .filter(|entry| !entry.starts_with("w:84184:"))
        .collect();
    assert_eq!(
        tail,
        [
            "r:84624:110",
            "w:84624:190",
            "w:8410c:0",
            "w:84180:1000000",
            "w:84188:1",
            "w:84180:11000100",
            "w:84188:2",
            "w:84188:3",
            "w:841c0:1000000",
            "w:841c4:13121110",
            "r:841c4:aabbccdd",
            "w:841c4:aabb1514",
            "w:84104:0",
            "r:84100:50",
            "w:84130:2",
        ]
    );
    assert_eq!(
        io.trace
            .iter()
            .filter(|entry| entry.starts_with("w:84184:"))
            .count(),
        2 + 65
    );
    assert!(io.trace.contains(&"w:84184:3020100".to_string()));
    // An empty data transfer is reported, not written.
    let layout = Layout([0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        direct_load(&mut io, &mut state, &inputs, layout, &image),
        Ok(DMEM_ARGUMENT)
    );
    // A layout that points outside the image is refused before any access.
    let before = io.trace.len();
    let layout = Layout([0x500, 8, 0, 4, 0, 0, 4, 0, 0]);
    assert_eq!(
        direct_load(&mut io, &mut state, &inputs, layout, &image),
        Err(Error::Layout)
    );
    assert_eq!(io.trace.len(), before);
}

#[test]
fn range_write_and_vpr_index() {
    let mut io = model(&[], &[(0x10_0cd0, &[1, 0x1fff_f000, 1, 0x2a])]);
    vpr_range_write(&mut io, None, 0).unwrap();
    assert_eq!(io.trace, ["w:100cd8:2", "w:100cd8:3"]);
    io.trace.clear();
    let gpu = GpuFlags {
        byte_915: true,
        ..GpuFlags::default()
    };
    assert_eq!(
        vpr_info(&mut io, gpu, 4),
        Ok(VprInfo {
            enabled: false,
            start: 0x1f_fff0_0000,
            end: 0xf_ffff,
        })
    );
    assert_eq!(io.trace[..3], ["w:100cd0:0", "r:100cd0:1", "w:100cd0:0"]);
    // The index never reads back: the caller's bound ends the retries.
    let mut io = model(&[], &[(0x10_0cd0, &[3])]);
    assert_eq!(vpr_info(&mut io, gpu, 4), Err(Error::VprIndex));
    assert_eq!(io.trace.len(), 8);
    // Without GPU+915 nothing is accessed.
    let mut io = model(&[], &[]);
    assert_eq!(
        vpr_info(&mut io, GpuFlags::default(), 4),
        Ok(VprInfo {
            enabled: false,
            start: 0,
            end: 0xf_ffff,
        })
    );
    assert!(io.trace.is_empty());
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

/// Descriptor, bundle, tag, decoded size, flags, stored bytes.
type Row = (u32, u32, u32, u32, u32, Vec<u8>);

fn rows(pack: &Pack<'_>) -> Vec<Row> {
    pack.records()
        .map(|record| {
            (
                record.descriptor,
                record.bundle,
                record.tag,
                record.header.decoded_size,
                record.header.flags,
                record.stored.to_vec(),
            )
        })
        .collect()
}

fn container(rows: &[Row]) -> Vec<u8> {
    let table_end = 48 + 64 * rows.len();
    let mut bytes = b"NVRSFW01".to_vec();
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&[0; 32]);
    let mut payload = Vec::new();
    for (descriptor, bundle, tag, decoded, flags, stored) in rows {
        let offset = (table_end + payload.len()) as u32;
        for value in [
            *descriptor,
            *bundle,
            *tag,
            *decoded,
            stored.len() as u32,
            *flags,
            offset,
            0,
        ] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.extend_from_slice(&[0; 32]);
        payload.extend_from_slice(stored);
    }
    bytes.extend_from_slice(&payload);
    bytes
}

/// The synthetic bundles of tools/check_gpu_nvdec_hs_run_binary.py.
fn variant(firmware: &[u8], name: &str) -> Vec<u8> {
    let pack = Pack::parse(firmware).unwrap();
    let mut all = rows(&pack);
    let find = |all: &[Row], tag: u32| {
        all.iter()
            .find(|row| row.1 == BUNDLE_260 && row.2 == tag)
            .cloned()
            .unwrap()
    };
    let stored = |tag: u32, data: Vec<u8>| -> Row {
        (
            0xffff_0000 + tag,
            BUNDLE_260,
            tag,
            data.len() as u32,
            0xa,
            data,
        )
    };
    let alias = |all: &mut Vec<Row>, from: u32, to: u32| {
        let mut row = find(all, from);
        row.0 = 0xffff_0000 + to;
        row.2 = to;
        all.push(row);
    };
    if let Some(tag) = name.strip_prefix("drop") {
        let tag = u32::from_str_radix(tag, 16).unwrap();
        all.retain(|row| !(row.1 == BUNDLE_260 && row.2 == tag));
    } else if name == "prod" {
        alias(&mut all, 0x23, 0x26);
        alias(&mut all, 0x18, 0x1a);
    } else if name == "debug" {
        alias(&mut all, 0x23, 0x24);
        alias(&mut all, 0x18, 0x19);
    } else if name == "multi" {
        all.retain(|row| !(row.1 == BUNDLE_260 && (row.2 == 0xd || row.2 == 0xe)));
        all.push(stored(0xd, (0x10..0x30).collect()));
        all.push(stored(0xe, (0x50..0x70).collect()));
        all.push(stored(0x2e, 2u32.to_le_bytes().to_vec()));
        all.push(stored(0x3c, [3u32, 0, 0].map(u32::to_le_bytes).concat()));
    } else {
        assert_eq!(name, "real");
    }
    container(&all)
}

fn parse_map(text: &str) -> BTreeMap<String, String> {
    text.split_whitespace()
        .map(|item| {
            let (key, value) = item.split_once('=').unwrap();
            (key.to_string(), value.to_string())
        })
        .collect()
}

fn hex_list(text: &str) -> Vec<u32> {
    text.split(',')
        .filter(|item| !item.is_empty())
        .map(|item| u64::from_str_radix(item, 16).unwrap() as u32)
        .collect()
}

#[test]
#[ignore = "requires the original NVDEC HS run oracle and the GV100 firmware container"]
fn compare_original_nvdec_hs_run() {
    let oracle = std::fs::read_to_string(
        std::env::var_os("NV_RS_NVDEC_HS_RUN_ORACLE").expect("run the oracle harness first"),
    )
    .unwrap();
    let firmware =
        std::fs::read(std::env::var_os("NV_RS_GV100_FIRMWARE").expect("extract the container"))
            .unwrap();
    let mut variants: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut workspace = Box::new(Workspace::new());
    let mut scratch = vec![0u8; 0x2000];
    let mut counts = BTreeMap::new();
    for (line, row) in oracle.lines().enumerate() {
        let fields: Vec<&str> = row.split('|').collect();
        let [kind, inputs, reads, checks, status, state, _diagnostics, trace] = fields[..] else {
            panic!("line {line}: malformed");
        };
        let mut io = Model {
            reads: parse_map(reads)
                .into_iter()
                .map(|(offset, values)| {
                    (u32::from_str_radix(&offset, 16).unwrap(), hex_list(&values))
                })
                .collect(),
            checks: hex_list(checks),
            inputs: parse_map(inputs),
            ..Model::default()
        };
        let expected_status = u32::from_str_radix(status, 16).unwrap();
        let expected_state: BTreeMap<String, u64> = parse_map(state)
            .into_iter()
            .map(|(key, value)| (key, u64::from_str_radix(&value, 16).unwrap()))
            .collect();
        let (actual_status, mut actual_state) = match kind {
            "P" => {
                let flag = |key: &str| io.n(key) != 0;
                let inputs = PredicateInputs {
                    nvdec: flag("nvdec").then(|| Nvdec {
                        byte_50: flag("n50"),
                        byte_423: false,
                    }),
                    sec2_byte_50: flag("sec2").then(|| flag("s50")),
                    gpu: gpu_flags(&io),
                    gpu_90e: flag("g90e"),
                    gpu_914: flag("g914"),
                    gpu_91f: flag("g91f"),
                    gpu_4de4: io.n("g4de4") as u16,
                    max_vpr_index_writes: 16,
                };
                let result = scrub_predicate(&mut io, inputs).unwrap();
                let state = [
                    ("valid", u64::from(result.range.valid)),
                    ("start", result.range.start),
                    ("end", result.range.end),
                ]
                .into_iter()
                .map(|(key, value)| (key.to_string(), value))
                .collect();
                (u32::from(result.run), state)
            }
            "S" => {
                let mut state = falcon(&io);
                let inputs = run_inputs(&io);
                let after = io.n("after") != 0;
                let status = falcon_slot_220(&mut io, &mut state, &inputs, after).unwrap();
                (status.0, falcon_state(&state))
            }
            "F" => {
                let name = io.inputs["bundle"].clone();
                let bytes = variants
                    .entry(name.clone())
                    .or_insert_with(|| variant(&firmware, &name));
                let pack = Pack::parse(bytes).unwrap();
                let mut state = falcon(&io);
                let mut memory = MemorySystem {
                    byte_8cc5: io.n("m8cc5") != 0,
                };
                let inputs = run_inputs(&io);
                let status = run(
                    &mut io,
                    &pack,
                    &mut workspace,
                    &mut scratch,
                    &mut state,
                    &mut memory,
                    inputs,
                )
                .unwrap_or_else(|error| panic!("line {line}: {error:?}"));
                let mut map = falcon_state(&state);
                map.insert("8cc5".to_string(), u64::from(memory.byte_8cc5));
                (status.0, map)
            }
            "V" => {
                let wide = |key: &str| u64::from_str_radix(&io.inputs[key], 16).unwrap();
                let allocation = (io.n("alloc") != 0).then(|| VprAllocation {
                    first: wide("first"),
                    bytes: wide("bytes"),
                    last: wide("first").wrapping_add(wide("bytes").wrapping_sub(1)),
                });
                let value = wide("value");
                vpr_range_write(&mut io, allocation, value).unwrap();
                (0, BTreeMap::new())
            }
            other => panic!("line {line}: kind {other}"),
        };
        // NVDEC+444 and +498 are not state of this module; the oracle shows
        // +444 clear after every run.
        let mut expected_state = expected_state;
        if kind == "F" {
            assert_eq!(expected_state.remove("444"), Some(0), "line {line}");
            expected_state.remove("498");
        }
        actual_state.retain(|key, _| expected_state.contains_key(key));
        assert_eq!(actual_status, expected_status, "line {line}: {inputs}");
        assert_eq!(actual_state, expected_state, "line {line}: {inputs}");
        let expected_trace: Vec<&str> = trace.split_whitespace().collect();
        if let Some(index) = (0..expected_trace.len().max(io.trace.len()))
            .find(|&index| expected_trace.get(index).copied() != io.trace.get(index).map(|e| &**e))
        {
            panic!(
                "line {line} ({kind} {inputs}): event {index}: original {:?}, here {:?}",
                expected_trace.get(index),
                io.trace.get(index)
            );
        }
        *counts.entry(kind.to_string()).or_insert(0u32) += 1;
    }
    assert!(counts["P"] > 100 && counts["S"] > 400 && counts["F"] > 80 && counts["V"] > 40);
    std::println!("compared {counts:?}");
}

#[test]
#[ignore = "requires the GV100 firmware container and the V100 BAR0 transcript"]
fn physical_transcript_is_reproduced_from_the_container() {
    let firmware =
        std::fs::read(std::env::var_os("NV_RS_GV100_FIRMWARE").expect("extract the container"))
            .unwrap();
    let transcript = std::fs::read_to_string(
        std::env::var_os("NV_RS_B3_BAR0_TRANSCRIPT").expect("target/trace/b3-bar0.txt"),
    )
    .unwrap();
    // Lines 139267 and 139268 are the first two reads of the predicate; the
    // run and the range writes end at line 140316.
    const FIRST: usize = 139_267;
    const LAST: usize = 140_316;
    let script: Vec<Access> = transcript
        .lines()
        .skip(FIRST - 1)
        .take(LAST - FIRST + 1)
        .map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let value = fields[2].trim_start_matches("0x");
            (
                fields[0] == "W",
                u32::from_str_radix(fields[1], 16).unwrap(),
                u32::from_str_radix(value, 16).unwrap(),
            )
        })
        .collect();
    assert_eq!(script.len(), 1050);
    // Provider answers, not register values: both clock-gating features in
    // their GV100 default state, the FIFO translating the NVDEC descriptor to
    // an engine index _nv043619rm sends back to it, and that to PMC bit 15.
    let mut io = model(
        &[
            ("fs7", "0"),
            ("fs13", "0"),
            ("ia", "0"),
            ("ix", "41"),
            ("ba", "0"),
            ("bx", "f"),
            ("lsfm", "0"),
            ("vb", "0"),
        ],
        &[],
    );
    io.script = Some((script, 0));
    let gpu = GpuFlags {
        byte_915: true,
        ..GpuFlags::default()
    };
    let nvdec = Some(Nvdec {
        byte_50: false,
        byte_423: false,
    });
    let predicate = scrub_predicate(
        &mut io,
        PredicateInputs {
            nvdec,
            sec2_byte_50: Some(false),
            gpu,
            gpu_90e: false,
            gpu_914: false,
            gpu_91f: false,
            gpu_4de4: 0,
            max_vpr_index_writes: 1,
        },
    )
    .unwrap();
    assert_eq!(
        predicate,
        Predicate {
            run: true,
            range: Range8be0::default(),
        }
    );
    assert_eq!(io.script.as_ref().unwrap().1, 8);
    let pack = Pack::parse(&firmware).unwrap();
    let mut workspace = Box::new(Workspace::new());
    // The 3,840-byte image and the record areas after it.
    let mut scratch = vec![0u8; 0xf00 + SCRATCH_TAIL_BYTES];
    let mut state = Falcon::gv100_nvdec(BOOT0);
    let mut memory = MemorySystem::default();
    let status = run(
        &mut io,
        &pack,
        &mut workspace,
        &mut scratch,
        &mut state,
        &mut memory,
        Inputs {
            nvdec,
            gpu,
            clock: CLOCK,
            clock_table: clock_gating::ChipTable::Gv100,
            load_flags: 0,
            max_imem_words: 0x340,
            max_vpr_index_writes: 1,
        },
    )
    .unwrap();
    assert_eq!(status, NvStatus::OK);
    assert!(!memory.byte_8cc5);
    vpr_range_write(&mut io, None, 0).unwrap();
    let (script, position) = io.script.as_ref().unwrap();
    assert_eq!(*position, script.len());
    // The image bytes written are the container record with the tag 0xe
    // signature at data offset 0.
    let record = pack.tagged(BUNDLE_260, 0x23).unwrap();
    assert_eq!(record.header.decoded_size, 3840);
    let signature = pack.tagged(BUNDLE_260, 0xe).unwrap().stored;
    assert_eq!(scratch[0xe00..0xe10], signature[..16]);
    let data: Vec<u32> = script
        .iter()
        .filter(|access| access.0 && access.1 == 0x841c4)
        .map(|access| access.2)
        .collect();
    assert_eq!(data.len(), 64);
    assert_eq!(data[0], word(&scratch, 0xe00));
    let polls = script
        .iter()
        .filter(|access| !access.0 && access.1 == 0x84100)
        .count();
    assert_eq!(polls, 1 + 22);
    assert!(state.byte_3a2 && state.byte_3a7 && !state.byte_3a5);
}

#[test]
fn quadro_gv100_vpr_enabled_predicate_reads_fuse_2167c_and_runs_scrubber() {
    // Hardware values observed on Quadro GV100 32GB (10de:1dba):
    // VPR_INDEX (0x100cd0) returns 0x061bf000, 0x07eff001, 0x0000003a (bit 4 set -> VPR enabled),
    // REG_1180FC = 0x2070_61bf (bits 24:20 = 7 > 6 -> BUNDLE_260).
    let mut io = model(
        &[("fu", "2167c"), ("g914", "0")],
        &[
            (REG_1180FC, &[0x2070_61bf, 0x2070_61bf]),
            (REG_1180F4, &[0x0000_1e00]),
            (VPR_INDEX, &[0x061b_f000, 0x07ef_f001, 0x0000_003a]),
            (0x2_167c, &[0x0000_0001]),
        ],
    );
    let predicate = scrub_predicate(
        &mut io,
        PredicateInputs {
            nvdec: Some(Nvdec {
                byte_50: false,
                byte_423: false,
            }),
            sec2_byte_50: Some(false),
            gpu: GpuFlags {
                byte_915: true,
                ..GpuFlags::default()
            },
            gpu_90e: false,
            gpu_914: false,
            gpu_91f: false,
            gpu_4de4: 0,
            max_vpr_index_writes: 16,
        },
    )
    .unwrap();
    assert!(predicate.run);
    assert!(predicate.range.valid);
    assert_eq!(predicate.range.start, 0x6_1bf0_0000);
    assert!(io.trace.iter().any(|entry| entry == "fu:2167c"));
    assert!(io.trace.iter().any(|entry| entry == "r:2167c:1"));
}

#[test]
fn scrub_predicate_and_vpr_index_fail_closed_on_pri_faults_and_bus_loss() {
    let inputs = PredicateInputs {
        nvdec: Some(Nvdec {
            byte_50: false,
            byte_423: false,
        }),
        sec2_byte_50: Some(false),
        gpu: GpuFlags {
            byte_915: true,
            ..GpuFlags::default()
        },
        gpu_90e: false,
        gpu_914: false,
        gpu_91f: false,
        gpu_4de4: 0,
        max_vpr_index_writes: 16,
    };
    for bad in [0xbadf_5000, u32::MAX] {
        // Fault on REG_1180FC.
        let mut io_fc = model(&[], &[(REG_1180FC, &[bad])]);
        assert_eq!(
            scrub_predicate(&mut io_fc, inputs),
            Err(Error::Provider(crate::rmapi::status::INVALID_STATE))
        );
        // Fault on REG_1180F4.
        let mut io_f4 = model(&[], &[(REG_1180FC, &[0x2070_61bf]), (REG_1180F4, &[bad])]);
        assert_eq!(
            scrub_predicate(&mut io_f4, inputs),
            Err(Error::Provider(crate::rmapi::status::INVALID_STATE))
        );
        // Fault on VPR_INDEX (u32::MAX would otherwise match index 3!).
        let mut io_vi = model(
            &[],
            &[
                (REG_1180FC, &[0x2070_61bf, 0x2070_61bf]),
                (REG_1180F4, &[0x0000_1e00]),
                (VPR_INDEX, &[bad]),
            ],
        );
        assert_eq!(
            scrub_predicate(&mut io_vi, inputs),
            Err(Error::Provider(crate::rmapi::status::INVALID_STATE))
        );
    }
}

#[test]
fn mc_reset_fails_closed_on_pri_fault_and_bus_loss_in_pmc_enable() {
    for bad in [0xbad0_0100, u32::MAX] {
        let mut io = model(&[], &[(PMC_ENABLE, &[bad])]);
        // Engine index 1 maps to the non-zero PMC mask 0x1_0000.
        assert_eq!(
            mc_reset(&mut io, Some(1), true),
            Err(Error::Provider(crate::rmapi::status::INVALID_STATE))
        );
        // The RMW write is never issued after a faulty read.
        assert!(!io.trace.iter().any(|entry| entry.starts_with("w:")));
    }
}

#[test]
fn direct_load_fails_closed_on_pri_fault_in_base2_readback() {
    let mut pairs = SLOT_220.to_vec();
    pairs.push(("bx", "f"));
    let mut io = model(
        &pairs,
        &[
            (0x200, &[0x1fec_5ff1]),
            (0x8412c, &[0]),
            (0x84040, &[7]),
            (0x8410c, &[0]),
            (0x84624, &[0xbadf_5000]),
            (0x84100, &[0x50]),
            (0x841c4, &[0xaabb_ccdd]),
        ],
    );
    let mut state = falcon(&io);
    let inputs = run_inputs(&io);
    let image: Vec<u8> = (0..0x400u32).map(|value| value as u8).collect();
    let layout = Layout([0x100, 8, 0x10, 6, 1, 0x200, 0x104, 0, 0]);
    assert_eq!(
        direct_load(&mut io, &mut state, &inputs, layout, &image),
        Err(Error::Provider(crate::rmapi::status::INVALID_STATE))
    );
    // The BASE2_24 OR-write is never issued after a faulty read.
    assert!(!io.trace.iter().any(|entry| entry.starts_with("w:84624:")));
}

#[test]
fn run_fails_closed_on_pri_fault_in_slot_3d8_selection() {
    // A 48-byte prefix and one empty 64-byte record: the smallest pack that
    // `Pack::parse` accepts.
    let mut firmware = [0u8; 112];
    firmware[..8].copy_from_slice(b"NVRSFW01");
    firmware[8] = 1;
    firmware[12] = 1;
    firmware[72] = 112;
    let pack = Pack::parse(&firmware).unwrap();
    for bad in [0xbad0_0000, u32::MAX] {
        let mut pairs = SLOT_220.to_vec();
        pairs.push(("nvdec", "1"));
        pairs.push(("n50", "0"));
        pairs.push(("n423", "0"));
        // REG_1180FC reads 0, so the bundle selection needs no VBIOS input.
        let mut io = model(&pairs, &[(REG_1180FC, &[0]), (REG_21644, &[bad])]);
        let mut state = falcon(&io);
        let inputs = run_inputs(&io);
        let mut workspace = Box::new(Workspace::new());
        let mut scratch = vec![0u8; 0xf00 + SCRATCH_TAIL_BYTES];
        let mut memory = MemorySystem::default();
        assert_eq!(
            run(
                &mut io,
                &pack,
                &mut workspace,
                &mut scratch,
                &mut state,
                &mut memory,
                inputs,
            ),
            Err(Error::Provider(crate::rmapi::status::INVALID_STATE))
        );
        // Nothing is written once the slot selection has failed.
        assert!(!io.trace.iter().any(|entry| entry.starts_with("w:")));
    }
}

#[test]
fn debug_fuse_read_fails_closed_on_pri_fault_and_bus_loss() {
    for bad in [0xbad0_0000, u32::MAX] {
        let mut io = model(&[], &[(REG_10AC08, &[bad])]);
        // `run` propagates this before `firmware_signature::apply`.
        assert_eq!(
            read_debug_fuse(&mut io),
            Err(Error::Provider(crate::rmapi::status::INVALID_STATE))
        );
    }
    let mut io = model(&[], &[(REG_10AC08, &[1 << 20])]);
    assert_eq!(read_debug_fuse(&mut io), Ok(true));
}

#[test]
fn reset_phase_fails_closed_on_pri_fault_in_pmc_enable() {
    // A failed engine lookup leaves no mask, so the PMC_ENABLE read is the
    // first BAR0 access after the lookup.
    let mut pairs = SLOT_220.to_vec();
    pairs.push(("ia", "1"));
    for bad in [0xbad0_0100, u32::MAX] {
        let mut io = model(&pairs, &[(PMC_ENABLE, &[bad])]);
        let mut state = falcon(&io);
        let inputs = run_inputs(&io);
        assert_eq!(
            reset_phase_with(&mut io, &mut state, &inputs, false, &mut NvdecEngine),
            Err(Error::Provider(crate::rmapi::status::INVALID_STATE))
        );
        assert!(!io.trace.iter().any(|entry| entry.starts_with("w:")));
    }
}

#[test]
fn nvdec_engine_slot_68_dispatches_selected_chip_table() {
    use crate::gpu::{clock_gating::ChipTable, nvdec_gp104};

    for chip in [ChipTable::Gv100, ChipTable::Gp104] {
        let mut io = model(&[("fs7", "0"), ("fs13", "0")], &[]);
        let mut inputs = run_inputs(&io);
        inputs.clock_table = chip;
        NvdecEngine.slot_68(&mut io, &inputs).unwrap();

        let mut direct = model(&[("fs7", "0"), ("fs13", "0")], &[]);
        if chip == ChipTable::Gp104 {
            nvdec_gp104::load_clock_gating(&mut direct, inputs.clock).unwrap();
        } else {
            clock_gating::load_blcg_for(&mut direct, chip, inputs.clock, NVDEC_TABLE).unwrap();
            clock_gating::load_slcg_for(&mut direct, chip, inputs.clock, NVDEC_TABLE).unwrap();
        }
        assert_eq!(io.trace, direct.trace);

        let descriptor = clock_gating::engine_descriptor_for(chip, NVDEC_TABLE);
        let blcg = clock_gating::blcg_table_for(chip, NVDEC_TABLE);
        let slcg = clock_gating::slcg_table_for(chip, NVDEC_TABLE);
        let mut expected = vec![
            format!("fs:7:{descriptor:x}:0"),
            format!("rf:7:{descriptor:x}:1"),
        ];
        expected.extend(blcg.iter().map(|&(off, val)| format!("w:{off:x}:{val:x}")));
        expected.push(format!("fs:13:{descriptor:x}:0"));
        expected.push(format!("rf:13:{descriptor:x}:1"));
        expected.extend(
            slcg.iter()
                .map(|&(off, prod, _)| format!("w:{off:x}:{prod:x}")),
        );
        assert_eq!(io.trace, expected);
    }

    // Disabled feature state (1) selects zero for BLCG and the disable column for SLCG.
    for chip in [ChipTable::Gv100, ChipTable::Gp104] {
        let mut io = model(&[("fs7", "1"), ("fs13", "1")], &[]);
        let mut inputs = run_inputs(&io);
        inputs.clock_table = chip;
        NvdecEngine.slot_68(&mut io, &inputs).unwrap();

        let mut direct = model(&[("fs7", "1"), ("fs13", "1")], &[]);
        if chip == ChipTable::Gp104 {
            nvdec_gp104::load_clock_gating(&mut direct, inputs.clock).unwrap();
        } else {
            clock_gating::load_blcg_for(&mut direct, chip, inputs.clock, NVDEC_TABLE).unwrap();
            clock_gating::load_slcg_for(&mut direct, chip, inputs.clock, NVDEC_TABLE).unwrap();
        }
        assert_eq!(io.trace, direct.trace);

        let descriptor = clock_gating::engine_descriptor_for(chip, NVDEC_TABLE);
        let blcg = clock_gating::blcg_table_for(chip, NVDEC_TABLE);
        let slcg = clock_gating::slcg_table_for(chip, NVDEC_TABLE);
        let mut expected = vec![
            format!("fs:7:{descriptor:x}:1"),
            format!("rf:7:{descriptor:x}:0"),
        ];
        expected.extend(blcg.iter().map(|&(off, _)| format!("w:{off:x}:0")));
        expected.push(format!("fs:13:{descriptor:x}:1"));
        expected.extend(
            slcg.iter()
                .map(|&(off, _, dis)| format!("w:{off:x}:{dis:x}")),
        );
        assert_eq!(io.trace, expected);
    }
}
