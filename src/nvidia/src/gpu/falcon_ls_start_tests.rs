extern crate std;
use super::*;
use crate::gpu::{
    acr_load::tests::{composed_image, firmware, TRACED},
    firmware_pack::Pack,
    firmware_unpack::{self, Workspace},
    registers::RegisterIo,
};
use std::{
    boxed::Box,
    collections::{BTreeMap, VecDeque},
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};

/// The boot descriptor of the SEC2 client in the region image of the traced
/// V100 (region at 0x7fde80000), as `wpr_blob::compose_gv100` writes it; the
/// ignored tests take it from the container instead.
const TRACED_DESCRIPTOR_WORDS: [u32; 21] = [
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
const TRACED_OS_WORD: u32 = 0x18e_6cc3;

fn traced_descriptor() -> [u8; BOOT_DESCRIPTOR_BYTES] {
    let mut bytes = [0u8; BOOT_DESCRIPTOR_BYTES];
    for (chunk, word) in bytes.chunks_mut(4).zip(TRACED_DESCRIPTOR_WORDS) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    bytes
}

/// Records every access and service call in the notation of the harness.
#[derive(Default)]
struct Model {
    reads: BTreeMap<u32, VecDeque<u32>>,
    checks: VecDeque<u32>,
    lsfm: u32,
    feature: u32,
    command: u32,
    trace: Vec<String>,
}

impl Model {
    /// A model whose register reads and time checks are those of `events`.
    fn replaying(events: &str) -> Self {
        let mut model = Self::default();
        for token in events.split_whitespace() {
            let parts: Vec<&str> = token.split(':').collect();
            let number = |index: usize| u32::from_str_radix(parts[index], 16).unwrap();
            match parts[0] {
                "r" => model
                    .reads
                    .entry(number(1))
                    .or_default()
                    .push_back(number(2)),
                "tc" => model.checks.push_back(number(2)),
                _ => {}
            }
        }
        model
    }

    fn with_reads(reads: &[(u32, &[u32])]) -> Self {
        let mut model = Self::default();
        for (offset, values) in reads {
            model
                .reads
                .insert(*offset, values.iter().copied().collect());
        }
        model
    }
}

impl RegisterIo for Model {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let values = self
            .reads
            .get_mut(&offset)
            .unwrap_or_else(|| panic!("unexpected read {offset:#x} after {:?}", self.trace));
        let value = if values.len() > 1 {
            values.pop_front().unwrap()
        } else {
            *values
                .front()
                .unwrap_or_else(|| panic!("no value for {offset:#x}"))
        };
        self.trace.push(format!("r:{offset:x}:{value:x}"));
        Ok(value)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.trace.push(format!("w:{offset:x}:{value:x}"));
        Ok(())
    }
}

impl clock_gating::Services for Model {
    fn feature_state(&mut self, feature: u32, descriptor: u32) -> Result<u32, NvStatus> {
        self.trace
            .push(format!("fs:{feature:x}:{descriptor:x}:{:x}", self.feature));
        Ok(self.feature)
    }
    fn record_feature(
        &mut self,
        feature: u32,
        descriptor: u32,
        flag: bool,
    ) -> Result<(), NvStatus> {
        self.trace.push(format!(
            "rf:{feature:x}:{descriptor:x}:{:x}",
            u8::from(flag)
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

impl flcn::Io for Model {
    type Timeout = ();
    fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
        self.trace.push(format!("t:{microseconds:x}"));
        Ok(())
    }
    fn timeout_reset(&mut self) -> Result<(), NvStatus> {
        unreachable!()
    }
    fn timeout_start(&mut self, microseconds: u32, flags: u32) -> Result<(), NvStatus> {
        self.trace.push(format!("ts:{microseconds:x}:{flags:x}"));
        Ok(())
    }
    fn timeout_check(&mut self, _: &mut (), line: u32) -> Result<NvStatus, NvStatus> {
        let status = self.checks.pop_front().unwrap_or(0);
        self.trace.push(format!("tc:{line:x}:{status:x}"));
        Ok(NvStatus(status))
    }
    fn fifo_lookup(
        &mut self,
        input_type: u32,
        input: u32,
        output_type: u32,
    ) -> Result<Result<u32, NvStatus>, NvStatus> {
        // The engine table of the harness: SEC2 is engine 0x2f, PMC bit 14.
        let value = match (input_type, output_type) {
            (0, 8) => 0x2f,
            (8, 6) => 0xe,
            other => panic!("{other:?}"),
        };
        self.trace.push(format!(
            "fi:{input_type:x}:{input:x}:{output_type:x}:0:{value:x}"
        ));
        Ok(Ok(value))
    }
    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus> {
        self.trace.push(format!("gs:{:x}", u8::from(begin)));
        Ok(())
    }
    fn lsfm_manages_falcon(&mut self) -> Result<bool, NvStatus> {
        unreachable!()
    }
    fn vbios_slot_270(&mut self) -> Result<bool, NvStatus> {
        unreachable!()
    }
    fn fuse_register_67c(&mut self) -> Result<u32, NvStatus> {
        unreachable!()
    }
    fn gpu_slot_3b8(&mut self) -> Result<bool, NvStatus> {
        unreachable!()
    }
}

impl Io for Model {
    fn lsfm_request(&mut self, falcon: u32, flags: u32, word: u32) -> Result<NvStatus, NvStatus> {
        self.trace.push(format!(
            "lsfm:{falcon:x}:{flags:x}:{word:x}:{:x}",
            self.lsfm
        ));
        Ok(NvStatus(self.lsfm))
    }
    fn sec2_command(&mut self, unit: u8, size: u8) -> Result<NvStatus, NvStatus> {
        self.trace.push(format!(
            "cmd:{unit:02x}{size:02x}000000000000:{:x}",
            self.command
        ));
        Ok(NvStatus(self.command))
    }
    fn yield_now(&mut self) -> Result<(), NvStatus> {
        self.trace.push("y".to_string());
        Ok(())
    }
}

/// The environment of the harness: an attached, running single GPU with
/// OBJACR, OBJLSFM (mask 0) and OBJMC, no GPU+22c8 child and no GPU+23c0.
fn environment() -> Environment {
    Environment {
        gpu: GpuFlags {
            byte_915: true,
            ..GpuFlags::default()
        },
        gpu_908: 0,
        gpu_91d: false,
        gpu_934: false,
        gpu_4de5: false,
        resume: false,
        multi_gpu: false,
        acr: Some(Acr {
            byte_37b: false,
            byte_391: false,
        }),
        lsfm_198: Some(0),
        mc_present: true,
        gpu_23c0: false,
        graphics_15a3: false,
        lpwr_23d: false,
        lpwr_controls: 0,
        clock: clock_gating::Inputs {
            gpu_22c8: None,
            gpu_6d41: false,
        },
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Sec2,
    Fecs,
    Gpccs,
}

impl Kind {
    fn of(name: &str) -> Self {
        match name {
            "SEC2" => Self::Sec2,
            "FECS" => Self::Fecs,
            "GPCCS" => Self::Gpccs,
            other => panic!("{other}"),
        }
    }
    fn falcon(self) -> LsFalcon {
        match self {
            Self::Sec2 => LsFalcon::gv100_sec2(),
            Self::Fecs => LsFalcon::gv100_fecs(),
            Self::Gpccs => LsFalcon::gv100_gpccs(),
        }
    }
    fn default_reads(self) -> Model {
        match self {
            Self::Sec2 => Model::with_reads(&[
                (0x8_7048, &[5, 4]),
                (0x8_7108, &[0x2042_0100]),
                (0x8_7268, &[0x100]),
                (0x8_7100, &[0x50]),
                (0x8_7294, &[0xff]),
            ]),
            Self::Fecs => Model::with_reads(&[
                (0x40_9048, &[4, 4]),
                (0x40_9100, &[0x50]),
                (0x40_9294, &[0xff]),
            ]),
            Self::Gpccs => Model::with_reads(&[
                (0x41_a048, &[2]),
                (0x41_a100, &[0x50]),
                (0x41_a294, &[0xff]),
            ]),
        }
    }
}

struct Case {
    falcon: LsFalcon,
    sec2: Sec2Object,
    environment: Environment,
}

fn start(
    kind: Kind,
    model: &mut Model,
    case: &mut Case,
    boot: &Sec2Boot<'_>,
) -> Result<NvStatus, Error> {
    match kind {
        Kind::Sec2 => sec2_load(model, &mut case.falcon, &case.sec2, &case.environment, boot),
        Kind::Fecs => fecs_start(
            model,
            &mut case.falcon,
            &case.environment,
            FecsInputs::GV100,
        ),
        Kind::Gpccs => gpccs_start(model, &mut case.falcon, &case.environment),
    }
}

fn unload(kind: Kind, model: &mut Model, case: &mut Case) -> Result<NvStatus, Error> {
    match kind {
        Kind::Sec2 => sec2_unload(model, &mut case.falcon, &case.sec2, &case.environment),
        _ => falcon_unload(model, &mut case.falcon, &case.environment),
    }
}

fn state_text(falcon: &LsFalcon) -> String {
    format!(
        "3a2={:x} 3a3={:x} 3a5={:x} 3a7={:x} 582={:x} 583={:x} 584={:x}",
        u8::from(falcon.byte_3a2),
        u8::from(falcon.byte_3a3),
        u8::from(falcon.falcon.byte_3a5),
        u8::from(falcon.falcon.byte_3a7),
        falcon.falcon.word_582 & 0xff,
        falcon.falcon.word_582 >> 8,
        u8::from(falcon.byte_584)
    )
}

fn apply(case: &mut Case, patches: &str) {
    for item in patches.split(',').filter(|item| !item.is_empty()) {
        let (target, value) = item.split_once('=').unwrap();
        let (kind, offset) = target.split_once('.').unwrap();
        let offset = u32::from_str_radix(offset, 16).unwrap();
        let value = u32::from_str_radix(value, 16).unwrap();
        let flag = value != 0;
        let (falcon, sec2, environment) = (&mut case.falcon, &mut case.sec2, &mut case.environment);
        match (kind, offset) {
            ("f", 0x3a2) => falcon.byte_3a2 = flag,
            ("f", 0x3a3) => falcon.byte_3a3 = flag,
            ("f", 0x3a5) => falcon.falcon.byte_3a5 = flag,
            ("f", 0x3a6) => falcon.falcon.byte_3a6 = flag,
            ("f", 0x3a7) => falcon.falcon.byte_3a7 = flag,
            ("f", 0x3aa) => falcon.byte_3aa = flag,
            ("f", 0x3b4) => falcon.falcon.byte_3b4 = flag,
            ("f", 0x580) => falcon.byte_580 = flag,
            ("f", 0x582) => falcon.falcon.word_582 = falcon.falcon.word_582 & 0xff00 | value as u16,
            ("f", 0x583) => {
                falcon.falcon.word_582 = falcon.falcon.word_582 & 0xff | (value as u16) << 8
            }
            ("f", 0x584) => falcon.byte_584 = flag,
            ("w", 0x564) => falcon.irq_mask = value,
            ("w", 0x568) => falcon.irq_dest = value,
            ("s", 0x50) => sec2.byte_50 = flag,
            ("s", 0x508) => sec2.byte_508 = flag,
            ("s", 0x509) => sec2.byte_509 = flag,
            ("s", 0x50a) => sec2.byte_50a = flag,
            ("s", 0x50e) => sec2.byte_50e = flag,
            ("s", 0x513) => sec2.byte_513 = flag,
            ("s", 0x514) => sec2.byte_514 = flag,
            ("s", 0x516) => sec2.byte_516 = flag,
            ("s", 0x520) => sec2.byte_520 = flag,
            // The constructor stores -1; anything else is a registration.
            ("v", 0x38) => sec2.service_registered = true,
            ("g", 0x915) => environment.gpu.byte_915 = flag,
            ("g", 0x917) => environment.gpu.byte_917 = flag,
            ("g", 0x918) => environment.gpu.byte_918 = flag,
            ("g", 0x919) => environment.gpu.byte_919 = flag,
            ("g", 0x926) => environment.gpu.byte_926 = flag,
            ("g", 0x91d) => environment.gpu_91d = flag,
            ("g", 0x934) => environment.gpu_934 = flag,
            ("g", 0x4de5) => environment.gpu_4de5 = flag,
            ("x", 0x908) => environment.gpu_908 = value,
            ("a", 0x37b) => environment.acr.as_mut().unwrap().byte_37b = flag,
            ("a", 0x391) => environment.acr.as_mut().unwrap().byte_391 = flag,
            other => panic!("{other:?}"),
        }
    }
}

fn status_text(result: &Result<NvStatus, Error>) -> String {
    match result {
        Ok(status) => format!("{:x}", status.0),
        Err(error) => format!("{error:?}"),
    }
}

fn expected_events(events: &str) -> String {
    // Descriptor releases are bookkeeping of the original's memory objects.
    // The yield inside the scrub wait of Falcon+1a0 (before its time check,
    // line 0x56) is not a service of `nvdec_hs_run::scrub_wait`.
    let tokens: Vec<&str> = events
        .split_whitespace()
        .filter(|token| !token.starts_with("df:"))
        .collect();
    let mut kept = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let scrub_yield = *token == "y"
            && tokens
                .get(index + 1)
                .is_some_and(|next| next.starts_with("tc:56:"));
        if !scrub_yield {
            kept.push(*token);
        }
    }
    kept.join(" ")
}

/// Patches whose original path this module refuses although the harness
/// executed it: per Falcon.
fn refusal_expected(kind: Kind, started_unload: bool, patches: &str) -> bool {
    let has = |key: &str| patches.split(',').any(|item| item == key);
    if started_unload {
        return false;
    }
    match kind {
        Kind::Sec2 => has("a.37b=1") || has("s.508=1") || has("s.509=0") || has("s.516=1"),
        Kind::Fecs | Kind::Gpccs => has("g.4de5=1"),
    }
}

/// Returns the expected event prefix through the first `read32_checked` read
/// that replays a PRI-fault or bus-loss word (`SD-5356`, `SD-5326`, and
/// `falcon_cpu::start`), or `None` when the row has no checked fault read.
///
/// When `objmc_reset` is true (SEC2 unload entering `reset_phase_with`), the
/// `ITFEN` read runs through `nvdec_hs_run::irq_mask`'s unchecked `rd` rather
/// than `falcon_ls_start::interface_enable`'s `read32_checked`, so it must not
/// be classified as a checked read.
fn checked_read_fault_prefix(kind: Kind, objmc_reset: bool, events: &str) -> Option<String> {
    let base = kind.falcon().falcon.base;
    let expected = expected_events(events);
    let tokens: Vec<&str> = expected.split_whitespace().collect();
    let mut pmc_seen = false;
    let mut reset_before: Option<u32> = None;
    for (index, token) in tokens.iter().enumerate() {
        let mut parts = token.split(':');
        if parts.next() != Some("r") {
            continue;
        }
        let Some(offset) = parts.next().and_then(|s| u32::from_str_radix(s, 16).ok()) else {
            continue;
        };
        let Some(value) = parts.next().and_then(|s| u32::from_str_radix(s, 16).ok()) else {
            continue;
        };
        let is_reset = offset == base.wrapping_add(ENGINE_RESET);
        let checked = if offset == flcn::PMC_ENABLE {
            let first = !pmc_seen;
            pmc_seen = true;
            first
        } else if offset == base.wrapping_add(flcn::ITFEN) {
            !objmc_reset
        } else {
            offset == base.wrapping_add(flcn::CPUCTL)
                || offset == base.wrapping_add(HWCFG)
                || offset == base.wrapping_add(READY_STATE)
                || is_reset
        };
        if checked && crate::gpu::bar0_poll::is_pri_fault_word(value) {
            let mut prefix = tokens[..=index].join(" ");
            if is_reset {
                if let Some(before) = reset_before {
                    // SD-5356: second ENGINE_RESET read fault writes back `before`.
                    prefix.push_str(&format!(" w:{offset:x}:{before:x}"));
                }
            }
            return Some(prefix);
        }
        if is_reset {
            reset_before = Some(value);
        }
    }
    None
}

fn compare(oracle: &str, descriptor: &[u8; BOOT_DESCRIPTOR_BYTES], os_word: u32) {
    let boot = Sec2Boot {
        descriptor,
        os_word,
    };
    let mut counts: BTreeMap<String, u32> = BTreeMap::new();
    let mut refused = 0;
    for (number, line) in oracle.lines().enumerate() {
        let fields: Vec<&str> = line.split('|').collect();
        let context = format!("row {} {line}", number + 1);
        let kind = Kind::of(fields[1]);
        let mut inputs: BTreeMap<&str, u32> = BTreeMap::new();
        for item in fields[3].split(',').filter(|item| !item.is_empty()) {
            let (key, value) = item.split_once('=').unwrap();
            inputs.insert(key, u32::from_str_radix(value, 16).unwrap());
        }
        let mut case = Case {
            falcon: kind.falcon(),
            sec2: Sec2Object::GV100,
            environment: environment(),
        };
        let unloading = fields[0] == "U";
        if unloading && inputs["started"] != 0 {
            let mut model = kind.default_reads();
            assert_eq!(
                start(kind, &mut model, &mut case, &boot),
                Ok(NvStatus::OK),
                "{context}"
            );
        }
        apply(&mut case, fields[2]);
        let objmc_reset = unloading
            && (case.falcon.falcon.byte_3a7 || case.falcon.falcon.byte_3a5)
            && case.falcon.byte_544
            && case.environment.mc_present;
        let mut model = Model::replaying(fields[7]);
        model.lsfm = inputs.get("lsfm").copied().unwrap_or(0);
        model.feature = inputs.get("fs").copied().unwrap_or(0);
        model.command = inputs.get("cmd").copied().unwrap_or(0);
        let result = if unloading {
            unload(kind, &mut model, &mut case)
        } else {
            start(kind, &mut model, &mut case, &boot)
        };
        *counts.entry(fields[0].to_string()).or_default() += 1;
        if fields[4] == "left" || refusal_expected(kind, unloading, fields[2]) {
            assert!(
                matches!(result, Err(Error::Unsupported(_))),
                "{context}: {result:?}"
            );
            refused += 1;
            continue;
        }
        if let Some(prefix) = checked_read_fault_prefix(kind, objmc_reset, fields[7]) {
            assert_eq!(
                result,
                Err(Error::Provider(crate::rmapi::status::INVALID_STATE)),
                "{context}"
            );
            assert_eq!(model.trace.join(" "), prefix, "{context}");
            continue;
        }
        assert_eq!(status_text(&result), fields[4], "{context}");
        assert_eq!(
            model.trace.join(" "),
            expected_events(fields[7]),
            "{context}"
        );
        assert!(
            fields[5].starts_with(&state_text(&case.falcon)),
            "{context}: {}",
            state_text(&case.falcon)
        );
    }
    std::println!("compared {counts:?}, refused {refused}");
    assert!(counts["S"] > 150 && counts["F"] > 150 && counts["G"] > 150 && counts["U"] > 150);
    assert_eq!(counts["T"], 3);
}

/// The SEC2 boot descriptor and OS word from the container, for the traced
/// register values.
fn container_boot() -> ([u8; BOOT_DESCRIPTOR_BYTES], u32) {
    let firmware = firmware();
    let pack = Pack::parse(&firmware.bytes).unwrap();
    let mut workspace = Box::new(Workspace::new());
    let (image, composed) = composed_image(&pack, &mut workspace, &TRACED);
    let descriptor = *sec2_boot_descriptor(&image, &composed).unwrap();
    let record = pack.descriptor(wpr_blob::gv100::SEC2_LOADER).unwrap();
    let bytes = record.header.decoded_size as usize;
    let mut loader = vec![0u8; bytes];
    firmware_unpack::unpack(
        record.header,
        record.stored,
        &mut loader,
        &mut workspace,
        firmware_unpack::Limits {
            max_output: bytes,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .unwrap();
    (descriptor, loader_os_word(&loader).unwrap())
}

#[test]
#[ignore = "requires the oracle (tools/check_gpu_falcon_ls_start_binary.py) and the GV100 firmware container"]
fn compare_original_falcon_ls_start() {
    let oracle = std::fs::read_to_string(
        std::env::var_os("NV_RS_FALCON_LS_START_ORACLE").expect("run the oracle harness first"),
    )
    .unwrap();
    let (descriptor, os_word) = container_boot();
    assert_eq!(descriptor, traced_descriptor());
    assert_eq!(os_word, TRACED_OS_WORD);
    compare(&oracle, &descriptor, os_word);
}

fn transcript(first: usize, last: usize, base: u32) -> String {
    let path = std::env::var_os("NV_RS_B3_BAR0_TRANSCRIPT").expect("the BAR0 transcript");
    let text = std::fs::read_to_string(path).unwrap();
    let mut tokens = Vec::new();
    for line in text.lines().skip(first - 1).take(last + 1 - first) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        let offset = u32::from_str_radix(parts[1], 16).unwrap();
        let value = u32::from_str_radix(parts[2].trim_start_matches("0x"), 16).unwrap();
        if (base..base + 0x1000).contains(&offset) {
            tokens.push(format!("{}:{offset:x}:{value:x}", parts[0].to_lowercase()));
        }
    }
    tokens.join(" ")
}

fn register_accesses(trace: &[String]) -> String {
    trace
        .iter()
        .filter(|token| token.starts_with("r:") || token.starts_with("w:"))
        .cloned()
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
#[ignore = "requires the GV100 firmware container and the physical transcript target/trace/b3-bar0.txt"]
fn physical_transcript_is_reproduced_from_the_container() {
    let (descriptor, os_word) = container_boot();
    let boot = Sec2Boot {
        descriptor: &descriptor,
        os_word,
    };
    for (kind, first, last, base) in [
        (Kind::Sec2, 164_966, 165_083, SEC2_BASE),
        (Kind::Fecs, 166_382, 166_428, FECS_BASE),
        (Kind::Gpccs, 167_022, 167_028, GPCCS_BASE),
    ] {
        let expected = transcript(first, last, base);
        let mut model = Model::replaying(&expected);
        let mut case = Case {
            falcon: kind.falcon(),
            sec2: Sec2Object::GV100,
            environment: environment(),
        };
        assert_eq!(start(kind, &mut model, &mut case, &boot), Ok(NvStatus::OK));
        assert_eq!(register_accesses(&model.trace), expected);
        assert!(case.falcon.started() && !case.falcon.ready());
    }
}

/// Transcript lines 164966-165083 on the SEC2 register block.
const SEC2_LINES: &str = "r:87048:5 w:87048:4 w:87014:ffffffff w:87010:fff2 w:8701c:fff2 \
    r:87108:20420100 r:87268:100 w:871c0:1000000 w:871c4:0 w:871c4:0 w:871c4:0 w:871c4:0 \
    w:871c4:0 w:871c4:0 w:871c4:0 w:871c4:0 w:871c4:6 w:871c4:fdf0f200 w:871c4:7 w:871c4:4000 \
    w:871c4:2310 w:871c4:0 w:871c4:0 w:871c4:4000 w:871c4:fdf30200 w:871c4:7 w:871c4:57f4 \
    w:871c4:1 w:871c4:ff88 w:87040:1 r:87100:50 w:87130:2 w:87080:18e6cc3 r:87294:ff r:87048:4 \
    w:87048:7 w:87134:20008 w:87674:0 w:8783c:fe";
/// Lines 166382-166428 on the FECS block and 167022-167028 on the GPCCS block.
const FECS_LINES: &str = "r:409048:4 w:409014:ffffffff w:409840:ffffffff w:40910c:0 \
    w:409a20:80000002 w:409010:ffd2 w:40901c:fff2 r:409100:50 w:409130:2 r:409294:ff r:409048:4 \
    w:409048:7";
const GPCCS_LINES: &str = "w:41a010:ffd2 w:41a01c:fff2 r:41a100:50 w:41a130:2 r:41a294:ff \
    r:41a048:2 w:41a048:3";

fn squeezed(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn traced_v100_starts_reproduce_the_transcript_lines() {
    let descriptor = traced_descriptor();
    let boot = Sec2Boot {
        descriptor: &descriptor,
        os_word: TRACED_OS_WORD,
    };
    for (kind, lines, request) in [
        (Kind::Sec2, SEC2_LINES, "lsfm:7:0:0:0"),
        (Kind::Fecs, FECS_LINES, "lsfm:2:0:0:0"),
        (Kind::Gpccs, GPCCS_LINES, "lsfm:3:0:0:0"),
    ] {
        let mut model = Model::replaying(lines);
        let mut case = Case {
            falcon: kind.falcon(),
            sec2: Sec2Object::GV100,
            environment: environment(),
        };
        assert_eq!(start(kind, &mut model, &mut case, &boot), Ok(NvStatus::OK));
        assert_eq!(register_accesses(&model.trace), squeezed(lines));
        // One request to the PMU, before the interrupt words are written.
        let position = |token: &str| model.trace.iter().position(|item| item == token).unwrap();
        let mask = format!(
            "w:{:x}:{:x}",
            case.falcon.falcon.base + IRQMSET,
            case.falcon.irq_mask
        );
        assert!(position(request) < position(&mask));
        assert_eq!(
            model
                .trace
                .iter()
                .filter(|item| item.starts_with("lsfm:"))
                .count(),
            1
        );
        assert!(case.falcon.started() && !case.falcon.ready() && !case.falcon.byte_3a3);
        assert_eq!(case.falcon.byte_584, kind == Kind::Sec2);
    }
}

#[test]
fn unload_after_a_start() {
    let descriptor = traced_descriptor();
    let boot = Sec2Boot {
        descriptor: &descriptor,
        os_word: TRACED_OS_WORD,
    };
    for (kind, reads, expected) in [
        (
            Kind::Fecs,
            Model::with_reads(&[(0x40_9048, &[7])]),
            "r:409048:7 w:409048:4 t:1 w:409014:ffffffff gs:1 gs:0",
        ),
        (
            Kind::Gpccs,
            Model::with_reads(&[(0x41_a048, &[3])]),
            "r:41a048:3 w:41a048:0 t:1 w:41a014:ffffffff gs:1 gs:0",
        ),
        (
            Kind::Sec2,
            Model::with_reads(&[
                (0x8_7048, &[7]),
                (0x200, &[0x1fec_dff1, 0x1fec_dff1, 0x1fec_9ff1]),
                (0x8_73c0, &[0, 1]),
                (0x8_7040, &[0]),
                (0x8_710c, &[1]),
            ]),
            // The command, the interface enables and interrupt mask, SEC2
            // disabled in PMC (bit 14), the reset register pulse.
            "ts:0:0 cmd:0504000000000000:0 fi:0:28c40800:8:0:2f fi:8:2f:6:0:e r:200:1fecdff1 \
             r:87048:7 w:87048:4 t:1 w:87014:ffffffff fi:8:2f:6:0:e r:200:1fecdff1 \
             w:200:1fec9ff1 t:2 r:873c0:0 w:873c0:1 r:873c0:1 w:873c0:0 gs:1 r:87040:0 \
             w:87040:0 ts:0:0 r:8710c:1 gs:0 r:200:1fec9ff1 gs:1 gs:0",
        ),
    ] {
        let mut case = Case {
            falcon: kind.falcon(),
            sec2: Sec2Object::GV100,
            environment: environment(),
        };
        let mut model = kind.default_reads();
        assert_eq!(start(kind, &mut model, &mut case, &boot), Ok(NvStatus::OK));
        let mut model = reads;
        assert_eq!(unload(kind, &mut model, &mut case), Ok(NvStatus::OK));
        assert_eq!(model.trace.join(" "), squeezed(expected));
        assert!(!case.falcon.started() && !case.falcon.byte_584 && case.falcon.falcon.byte_3a5);
    }
}

#[test]
fn unsupported_configurations_are_refused_before_any_access() {
    let descriptor = traced_descriptor();
    let boot = Sec2Boot {
        descriptor: &descriptor,
        os_word: TRACED_OS_WORD,
    };
    let refused = |kind: Kind, change: &dyn Fn(&mut Case)| {
        let mut case = Case {
            falcon: kind.falcon(),
            sec2: Sec2Object::GV100,
            environment: environment(),
        };
        change(&mut case);
        let mut model = Model::default();
        let result = start(kind, &mut model, &mut case, &boot);
        assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");
        assert!(model.trace.is_empty());
    };
    for kind in [Kind::Sec2, Kind::Fecs, Kind::Gpccs] {
        refused(kind, &|case| case.environment.multi_gpu = true);
        refused(kind, &|case| case.falcon.mode = 2);
        refused(kind, &|case| case.falcon.falcon.byte_3a7 = false);
        refused(kind, &|case| case.falcon.byte_3a4 = true);
    }
    refused(Kind::Sec2, &|case| case.environment.acr = None);
    refused(Kind::Sec2, &|case| case.sec2.byte_50c = true);
    refused(Kind::Sec2, &|case| case.environment.resume = true);
    refused(Kind::Sec2, &|case| case.environment.gpu_23c0 = true);
    refused(Kind::Fecs, &|case| case.falcon.falcon.engine |= 1);
    refused(Kind::Gpccs, &|case| case.falcon.falcon.engine |= 1);
    refused(Kind::Gpccs, &|case| case.environment.lsfm_198 = Some(8));
    refused(Kind::Gpccs, &|case| case.environment.acr = None);
}

#[test]
fn descriptor_and_os_word_helpers() {
    let mut image = vec![0u8; 0x400];
    image[0x200..0x200 + BOOT_DESCRIPTOR_BYTES].copy_from_slice(&traced_descriptor());
    let mut composed = wpr_blob::Composed::EMPTY;
    assert!(sec2_boot_descriptor(&image, &composed).is_none());
    composed.count = 1;
    composed.clients[0] = Some(wpr_blob::Placed {
        falcon_id: ID_SEC2,
        image_bytes: 0,
        boot_descriptor: true,
        placement: crate::gpu::lsf_entry::Placement {
            lsb_offset: 0,
            image_offset: 0,
            bootloader_data_offset: 0x200,
            next_offset: 0,
            span_bytes: 0,
        },
    });
    assert_eq!(
        sec2_boot_descriptor(&image, &composed),
        Some(&traced_descriptor())
    );
    assert!(sec2_boot_descriptor(&image[..0x250], &composed).is_none());
    let mut record = [0u8; 0x10];
    record[0xc..].copy_from_slice(&TRACED_OS_WORD.to_le_bytes());
    assert_eq!(loader_os_word(&record), Some(TRACED_OS_WORD));
    assert_eq!(loader_os_word(&record[..0xf]), None);
}

#[test]
fn control_reads_fail_closed_on_pri_fault_and_bus_loss() {
    use crate::rmapi::status::INVALID_STATE;
    const FAULTS: [u32; 5] = [0xbad0_0000, 0xbad0_0011, 0xbadf_5040, 0xbadf_5051, u32::MAX];
    let descriptor = traced_descriptor();
    let boot = Sec2Boot {
        descriptor: &descriptor,
        os_word: TRACED_OS_WORD,
    };
    let expected_err = Err(Error::Provider(INVALID_STATE));
    let has_reg_write = |trace: &[String], reg: &str| {
        let prefix = format!("w:{reg}:");
        trace.iter().any(|tok| tok.starts_with(&prefix))
    };

    for bad in FAULTS {
        // 1. interface_enable via disable (FECS unload).
        let mut case = Case {
            falcon: Kind::Fecs.falcon(),
            sec2: Sec2Object::GV100,
            environment: environment(),
        };
        let mut model = Kind::Fecs.default_reads();
        assert_eq!(
            start(Kind::Fecs, &mut model, &mut case, &boot),
            Ok(NvStatus::OK)
        );
        let mut model = Model::with_reads(&[(0x40_9048, &[bad])]);
        assert_eq!(unload(Kind::Fecs, &mut model, &mut case), expected_err);
        assert_eq!(model.trace, vec![format!("r:409048:{bad:x}")]);
        assert!(case.falcon.started());

        // 2. interface_enable via bootstrap_os (GPCCS start after READY_STATE).
        let mut case = Case {
            falcon: Kind::Gpccs.falcon(),
            sec2: Sec2Object::GV100,
            environment: environment(),
        };
        let mut model = Model::with_reads(&[
            (0x41_a100, &[0x50]),
            (0x41_a294, &[0xff]),
            (0x41_a048, &[bad]),
        ]);
        assert_eq!(
            start(Kind::Gpccs, &mut model, &mut case, &boot),
            expected_err
        );
        assert!(model
            .trace
            .iter()
            .any(|tok| tok == &format!("r:41a048:{bad:x}")));
        assert!(!has_reg_write(&model.trace, "41a048"));
        assert!(!case.falcon.started());

        // 3. READY_STATE in bootstrap_os (GPCCS start).
        let mut case = Case {
            falcon: Kind::Gpccs.falcon(),
            sec2: Sec2Object::GV100,
            environment: environment(),
        };
        let mut model = Model::with_reads(&[(0x41_a100, &[0x50]), (0x41_a294, &[bad])]);
        assert_eq!(
            start(Kind::Gpccs, &mut model, &mut case, &boot),
            expected_err
        );
        assert!(!has_reg_write(&model.trace, "41a048"));
        assert!(!case.falcon.started());

        // 4. HWCFG in start_with_descriptor (SEC2 load): no DMEM/MAILBOX0/CPU start/OS writes.
        let mut case = Case {
            falcon: Kind::Sec2.falcon(),
            sec2: Sec2Object::GV100,
            environment: environment(),
        };
        let mut model = Model::with_reads(&[(0x8_7048, &[5, 4]), (0x8_7108, &[bad])]);
        assert_eq!(
            start(Kind::Sec2, &mut model, &mut case, &boot),
            expected_err
        );
        for reg in ["871c0", "871c4", "87040", "87100", "87130", "87080"] {
            assert!(
                !has_reg_write(&model.trace, reg),
                "unexpected write to {reg} for {bad:#x}"
            );
        }
        assert!(!case.falcon.started() && !case.falcon.byte_584);

        // 5. ENGINE_RESET first and second reads in Sec2Reset::slot_c8 (SEC2 unload).
        for (reset_reads, expected_writes) in [
            (&[bad][..], vec![]),
            (&[0, bad][..], vec!["w:873c0:1", "w:873c0:0"]),
        ] {
            let mut case = Case {
                falcon: Kind::Sec2.falcon(),
                sec2: Sec2Object::GV100,
                environment: environment(),
            };
            let mut model = Kind::Sec2.default_reads();
            assert_eq!(
                start(Kind::Sec2, &mut model, &mut case, &boot),
                Ok(NvStatus::OK)
            );
            let mut model = Model::with_reads(&[
                (0x8_7048, &[7]),
                (0x200, &[0x1fec_dff1]),
                (0x8_73c0, reset_reads),
            ]);
            assert_eq!(unload(Kind::Sec2, &mut model, &mut case), expected_err);
            let reset_writes: Vec<&str> = model
                .trace
                .iter()
                .map(String::as_str)
                .filter(|tok| tok.starts_with("w:873c0:"))
                .collect();
            assert_eq!(reset_writes, expected_writes, "bad={bad:#x}");
            assert_eq!(
                model
                    .trace
                    .iter()
                    .filter(|tok| tok.starts_with("r:200:"))
                    .count(),
                2,
                "unexpected post-slot_c8 PMC_ENABLE read for {bad:#x}: {:?}",
                model.trace
            );
            assert!(
                !model
                    .trace
                    .iter()
                    .any(|tok| tok.starts_with("r:87040:") || tok.starts_with("r:8710c:")),
                "unexpected scrub_wait after ENGINE_RESET fault {bad:#x}: {:?}",
                model.trace
            );
            assert!(case.falcon.started());
        }

        // 6. CPUCTL halt-wait loop in sec2_unload (byte_520 = false), first and second polls.
        for (cpuctl_reads, expected_yields) in [(&[bad][..], 0usize), (&[0, bad][..], 1usize)] {
            let mut case = Case {
                falcon: Kind::Sec2.falcon(),
                sec2: Sec2Object {
                    byte_520: false,
                    ..Sec2Object::GV100
                },
                environment: environment(),
            };
            let mut model = Kind::Sec2.default_reads();
            assert_eq!(
                start(Kind::Sec2, &mut model, &mut case, &boot),
                Ok(NvStatus::OK)
            );
            let mut model = Model::with_reads(&[(0x8_7100, cpuctl_reads)]);
            assert_eq!(unload(Kind::Sec2, &mut model, &mut case), expected_err);
            assert_eq!(
                model.trace.iter().filter(|tok| tok.as_str() == "y").count(),
                expected_yields,
                "bad={bad:#x}"
            );
            assert_eq!(
                model
                    .trace
                    .iter()
                    .filter(|tok| tok.starts_with("tc:"))
                    .count(),
                expected_yields,
                "bad={bad:#x}"
            );
            assert!(
                !model
                    .trace
                    .iter()
                    .any(|tok| tok.starts_with("r:200:") || tok.starts_with("r:87048:")),
                "unexpected falcon_unload after CPUCTL fault {bad:#x}: {:?}",
                model.trace
            );
            assert!(case.falcon.started() && !case.falcon.falcon.byte_3a5);
        }
    }
}
