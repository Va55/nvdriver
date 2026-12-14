extern crate std;
use super::*;
use crate::gpu::wpr_blob::tests::sha256;
use std::{collections::BTreeMap, format, string::String, string::ToString, vec, vec::Vec};

/// Framebuffer address of the surface on the traced V100.
const SURFACE: u64 = 0x7_fdb9_8000;
const SURFACE_MODEL_BYTES: usize = 0x1_0700;

/// (pass, message position, message number, flags, status, checksum error, class byte).
type Reply = (u32, u32, u16, u8, u8, u16, u8);

struct Model {
    registers: BTreeMap<u32, u32>,
    surface: Vec<u8>,
    trace: Vec<String>,
    checks: Vec<u32>,
    replies: Vec<Reply>,
    passes: u32,
    reply_queue: (Queue, u32),
    fail_head_after_reply: bool,
}

impl Model {
    fn new(tail: u32) -> Self {
        Self {
            registers: [(MSGQ_TAIL, tail), (MSGQ_HEAD, tail), (LPQ_HEAD, 0)].into(),
            surface: vec![0; SURFACE_MODEL_BYTES],
            trace: Vec::new(),
            checks: Vec::new(),
            replies: Vec::new(),
            passes: 0,
            reply_queue: (Queue::Low, LPQ_HEAD),
            fail_head_after_reply: false,
        }
    }

    fn element(&self, index: u32) -> &[u8] {
        let start = (LPQ_OFFSET + index * COMMAND_ELEMENT) as usize;
        &self.surface[start..start + COMMAND_ELEMENT as usize]
    }
}

fn init_message(fields: &BTreeMap<String, u32>) -> [u8; MESSAGE_ELEMENT as usize] {
    let get = |name: &str, default: u32| fields.get(name).copied().unwrap_or(default);
    let mut message = [0u8; MESSAGE_ELEMENT as usize];
    message[0] = get("unit", 0xf) as u8;
    message[1] = 0x3c;
    message[6] = get("kind", 0) as u8;
    message[0x20..0x22].copy_from_slice(&(get("offset", 0x100) as u16).to_le_bytes());
    message[0x22..0x24].copy_from_slice(&(get("size", 0x200) as u16).to_le_bytes());
    message[0x24..0x26].copy_from_slice(&(get("falcon", 0x1234) as u16).to_le_bytes());
    message[0x26] = get("status", 0) as u8;
    message
}

/// The reply element the oracle harness writes (its `fbq_message`).
fn reply_message(sequence: u8, reply: Reply) -> [u8; MESSAGE_ELEMENT as usize] {
    let (_, _, number, flags, _, bad, class) = reply;
    let mut message = [0u8; MESSAGE_ELEMENT as usize];
    message[0] = 0x0f;
    message[1] = 0x18;
    message[3] = sequence;
    message[5] = 0x0f;
    message[6] = class;
    message[0x14] = sequence;
    message[0x15] = flags;
    message[0xa..0xc].copy_from_slice(&0x14u16.to_le_bytes());
    message[0xc..0xe].copy_from_slice(&number.to_le_bytes());
    let total = message[..0x18]
        .as_chunks::<2>()
        .0
        .iter()
        .fold(0u16, |sum, word| {
            sum.wrapping_add(u16::from_le_bytes(*word))
        });
    message[0xe..0x10].copy_from_slice(&bad.wrapping_sub(total).to_le_bytes());
    message
}

impl Io for Model {
    type Timeout = ();

    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if self.fail_head_after_reply
            && offset == MSGQ_HEAD
            && self.passes != 0
            && self.registers[&MSGQ_HEAD] == self.registers[&MSGQ_TAIL]
        {
            self.fail_head_after_reply = false;
            return Err(NvStatus(0x999));
        }
        // The wait also observes the vendor's completion signals (0x10a050/0x10a054/IRQSTAT) without
        // letting them affect control flow; a model that has no opinion about them reports 0 rather
        // than failing the read, so the observation stays inert in tests that predate it.
        const VENDOR_COMPLETION: [u32; 3] = [0x0010_a050, 0x0010_a054, 0x0010_a008];
        let value = match self.registers.get(&offset) {
            Some(value) => *value,
            None if VENDOR_COMPLETION.contains(&offset) => 0,
            None => panic!("unexpected read {offset:#x}"),
        };
        self.trace.push(format!("r:{offset:x}:{value:x}"));
        Ok(value)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.trace.push(format!("w:{offset:x}:{value:x}"));
        self.registers.insert(offset, value);
        Ok(())
    }

    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        self.trace.push(format!(
            "l:{:x}+{:x}",
            SURFACE + u64::from(offset),
            out.len()
        ));
        out.copy_from_slice(&self.surface[offset as usize..offset as usize + out.len()]);
        Ok(())
    }

    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        self.trace.push(format!(
            "c:{:x}+{:x}:{}",
            SURFACE + u64::from(offset),
            bytes.len(),
            &sha256(bytes)[..16]
        ));
        self.surface[offset as usize..offset as usize + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        self.trace.push("kb:3".to_string());
        Ok(())
    }

    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        self.trace.push("ts:0:0".to_string());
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

    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        self.trace.push("irq".to_string());
        self.passes += 1;
        let Some(reply) = self
            .replies
            .iter()
            .copied()
            .find(|reply| reply.0 == self.passes)
        else {
            return Ok(false);
        };
        let (queue, head) = self.reply_queue;
        let index = (self.registers[&head] + ELEMENTS - 1) % ELEMENTS;
        let start = (queue.offset() + index * COMMAND_ELEMENT) as usize;
        let sequence = self.surface[start + 0xb];
        self.surface[start + 0x18] = 0;
        self.surface[start + 0x19] = reply.4;
        self.surface[start + 0x24] = 0x77;
        let message = (MSGQ_OFFSET + reply.1 * MESSAGE_ELEMENT) as usize;
        self.surface[message..message + MESSAGE_ELEMENT as usize]
            .copy_from_slice(&reply_message(sequence, reply));
        self.registers.insert(MSGQ_HEAD, (reply.1 + 1) % ELEMENTS);
        Ok(true)
    }

    fn init_done(&mut self) -> Result<(), NvStatus> {
        self.trace.push("n:2d".to_string());
        Ok(())
    }

    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus> {
        self.trace.push(format!("gs:{}", u32::from(begin)));
        Ok(())
    }

    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
        // The manager reads 0x10ac08 once per registered Falcon it passes:
        // FECS, GPCCS, NVDEC, PMU, SEC2.
        let reads = match falcon {
            FALCON_FECS => 1,
            FALCON_GPCCS => 2,
            FALCON_SEC2 => 5,
            _ => return Ok(None),
        };
        for _ in 0..reads {
            self.trace.push("r:10ac08:0".to_string());
        }
        Ok(Some(false))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len() / 2)
        .map(|index| u8::from_str_radix(&text[2 * index..2 * index + 2], 16).unwrap())
        .collect()
}

#[test]
fn traced_layout_and_request_bytes() {
    // BAR2 extents of the traced run: the surface is mapped at BAR2 0x8000,
    // commands are 2,048-byte copies starting at 0x10200 (LPQ element 0) and
    // messages 64-byte copies starting at 0x18240 (MSGQ element 1; the INIT
    // message is the 60-byte copy at 0x18200).
    const BAR2_BASE: u32 = 0x8000;
    assert_eq!(BAR2_BASE + LPQ_OFFSET, 0x1_0200);
    assert_eq!(BAR2_BASE + MSGQ_OFFSET, 0x1_8200);
    assert_eq!(BAR2_BASE + LPQ_OFFSET + REQUEST_OFFSET, 0x1_0214);
    assert_eq!(BAR2_BASE + BUILD_FIELDS[0], 0x1_8624);
    let request = bootstrap_request(FALCON_SEC2, true);
    let (element, heap) = command_element(1, 0x100, 2, &request).unwrap();
    assert_eq!(heap, 0x2c);
    let expected = [
        "01000000",
        "2c00",
        "0001",
        "0a0c0102",
        "00000000",
        "14010000",
        "000a0200",
        "00000000",
        "0000000000000000",
        "07000000",
        "01000000",
    ]
    .concat();
    assert_eq!(hex(&element[..0x2c]), expected);
    assert!(element[0x2c..].iter().all(|byte| *byte == 0));
    assert_eq!(&hex(&region_request(1, 0))[..8], "000a0000");
    assert!(command_element(0, 0, 1, &[0; 0x7ec]).is_none());
}

#[test]
fn gp107_requests_use_the_pascal_command_heads() {
    for (queue, register) in [(Queue::High, 0x10_a4a0), (Queue::Low, 0x10_a4a4)] {
        let mut transport = Transport::for_gp107();
        let mut model = Model::new(0);
        model.registers.remove(&LPQ_HEAD);
        model.registers.insert(register, 0);
        model.reply_queue = (queue, register);
        model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
            .copy_from_slice(&init_message(&BTreeMap::new()));
        assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
        model.replies.push((1, 1, 1, 0, 0, 0, 4));

        let mut request = region_request(1, 0);
        assert_eq!(
            transport.execute_on(&mut model, queue, &mut request),
            Ok(NvStatus::OK)
        );
        assert_eq!(request[0x10], 0x77);
        assert_eq!(model.registers[&register], 1);
        assert_eq!(model.registers[&MSGQ_TAIL], 2);
        assert!(!model.registers.contains_key(&HPQ_HEAD));
        assert!(!model.registers.contains_key(&LPQ_HEAD));
        assert_eq!(
            model
                .trace
                .iter()
                .filter(|event| event.starts_with(&format!("r:{register:x}:")))
                .count(),
            4,
        );
    }
}

#[test]
fn message_element_checks() {
    let message = reply_message(3, (1, 1, 7, 2, 0, 0, 4));
    let parsed = MessageElement::parse(&message);
    assert!(parsed.is_reply && parsed.checksum_ok);
    assert_eq!(
        (parsed.sequence, parsed.flags, parsed.number, parsed.length),
        (3, 2, 7, 0x14)
    );
    let parsed = MessageElement::parse(&reply_message(3, (1, 1, 7, 0, 0, 1, 0)));
    assert!(!parsed.is_reply && !parsed.checksum_ok);
}

#[test]
fn refusals_do_not_guess() {
    let mut model = Model::new(0);
    let mut transport = Transport::default();
    model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
        .copy_from_slice(&init_message(&BTreeMap::new()));
    assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
    assert_eq!(transport.receive_init(&mut model), Err(INVALID_STATE));
    // An event message (not a reply) is refused after its element was consumed.
    model.replies = vec![(1, 1, 1, 0, 0, 0, 0)];
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        transport.execute(&mut model, &mut request),
        Err(NOT_SUPPORTED)
    );
    // The callback and no-wait forms.
    let mut request = [0u8; 0x18];
    request[0] = 2;
    assert_eq!(
        Transport::default().execute(&mut model, &mut request),
        Ok(NOT_READY)
    );
}

fn fields(text: &str) -> BTreeMap<String, String> {
    text.split_whitespace()
        .map(|item| {
            let (key, value) = item.split_once('=').unwrap();
            (key.to_string(), value.to_string())
        })
        .collect()
}

fn ready() -> (Model, Transport) {
    let mut model = Model::new(0);
    let mut transport = Transport::default();
    model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
        .copy_from_slice(&init_message(&BTreeMap::new()));
    assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
    model.registers.insert(MSGQ_HEAD, 1);
    model.trace.clear();
    (model, transport)
}

#[test]
fn acr_region_registration_reuses_an_acknowledged_region() {
    let (mut model, mut transport) = ready();
    model.replies.push((1, 1, 1, 0, 0, 0, 4));
    assert_eq!(
        transport.register_region(&mut model, (1, 0)),
        Ok(NvStatus::OK)
    );
    assert!(transport.region_sent());
    model.trace.clear();
    assert_eq!(
        transport.register_region(&mut model, (1, 0)),
        Ok(NvStatus::OK)
    );
    assert!(model.trace.is_empty());

    transport.shut_down();
    assert!(!transport.region_sent());
    assert_eq!(
        transport.register_region(&mut model, (1, 0)),
        Err(NOT_READY)
    );
}

#[test]
#[ignore = "requires the original-instruction oracle (tools/check_gpu_pmu_fbq_binary.py)"]
fn transport_matches_the_original_instruction_oracle() {
    let path = std::env::var_os("NV_RS_PMU_FBQ_ORACLE").expect("run the oracle harness first");
    let oracle = std::fs::read_to_string(path).unwrap();
    let (mut scenario, mut state) = (String::new(), None::<(Model, Transport)>);
    let (mut counts, mut failed, mut timed_out) = (BTreeMap::new(), 0, 0);
    for (number, row) in oracle.lines().enumerate() {
        let columns: Vec<&str> = row.split('|').collect();
        assert_eq!(columns.len(), 5, "row {number}");
        let (kind, label, extra) = (columns[0], fields(columns[1]), fields(columns[3]));
        let expected = u32::from_str_radix(columns[2], 16).unwrap();
        let context = format!("row {number}: {}", columns[1]);
        *counts.entry(kind.to_string()).or_insert(0) += 1;
        failed += usize::from(expected != 0);
        if kind == "I" {
            let numeric: BTreeMap<String, u32> = label
                .iter()
                .map(|(key, value)| (key.clone(), u32::from_str_radix(value, 16).unwrap()))
                .collect();
            let mut model = Model::new(numeric["tail"]);
            let at = (MSGQ_OFFSET + numeric["tail"] * MESSAGE_ELEMENT) as usize;
            model.surface[at..at + MESSAGE_ELEMENT as usize]
                .copy_from_slice(&init_message(&numeric));
            let mut transport = Transport::default();
            let status = transport.receive_init(&mut model).unwrap();
            assert_eq!(status.0, expected, "{context}");
            assert_eq!(model.trace.join(" "), columns[4], "{context}");
            assert_eq!(
                format!("{:x}", u32::from(transport.is_ready())),
                extra["ready"]
            );
            assert_eq!(
                format!("{:x}", transport.falcon_value()),
                extra["value"],
                "{context}"
            );
            continue;
        }
        if label["s"] != scenario {
            scenario = label["s"].clone();
            state = Some(if scenario == "11" {
                (Model::new(0), Transport::default())
            } else {
                ready()
            });
        }
        let (model, transport) = state.as_mut().unwrap();
        model.trace.clear();
        model.passes = 0;
        model.replies = label["replies"]
            .split(',')
            .filter(|item| *item != "-")
            .map(|item| {
                let values: Vec<u32> = item
                    .split(':')
                    .map(|value| u32::from_str_radix(value, 16).unwrap())
                    .collect();
                // The pass and position are printed in decimal by the harness.
                let decimal: Vec<u32> = item
                    .split(':')
                    .take(2)
                    .map(|value| value.parse().unwrap())
                    .collect();
                (
                    decimal[0],
                    decimal[1],
                    values[2] as u16,
                    values[3] as u8,
                    values[4] as u8,
                    values[5] as u16,
                    values[6] as u8,
                )
            })
            .collect();
        model.checks = label["checks"]
            .split(',')
            .filter(|item| *item != "-")
            .map(|value| u32::from_str_radix(value, 16).unwrap())
            .collect();
        timed_out += usize::from(model.checks.contains(&0x65));
        let head = model.registers[&LPQ_HEAD];
        let status = if kind == "R" {
            let falcon = u32::from_str_radix(&label["falcon"], 16).unwrap();
            let flags = u32::from_str_radix(&label["flags"], 16).unwrap();
            let status = transport
                .falcon_request(model, falcon, flags, (1, 0))
                .unwrap();
            assert_eq!(
                format!("{:x}", u32::from(transport.region_sent())),
                extra["a37d"],
                "{context}"
            );
            status
        } else {
            let mut request = unhex(&label["rpc"]);
            let status = transport.execute(model, &mut request).unwrap();
            assert_eq!(hex(&request), extra["after"], "{context}");
            status
        };
        assert_eq!(status.0, expected, "{context}");
        assert_eq!(model.trace.join(" "), columns[4], "{context}");
        let posted = (model.registers[&LPQ_HEAD] + ELEMENTS - head) % ELEMENTS;
        let elements: Vec<&[u8]> = (0..posted)
            .map(|index| model.element((head + index) % ELEMENTS))
            .collect();
        let digests: Vec<String> = elements
            .iter()
            .map(|element| sha256(element)[..16].to_string())
            .collect();
        let digests = if digests.is_empty() {
            "-".to_string()
        } else {
            digests.join(",")
        };
        assert_eq!(digests, extra["sha"], "{context}");
        if let Some(prefixes) = extra.get("elements").filter(|value| *value != "-") {
            let ours: Vec<String> = elements
                .iter()
                .map(|element| hex(&element[..0x40]))
                .collect();
            assert_eq!(&ours.join(","), prefixes, "{context}");
        }
    }
    assert!(
        counts["I"] >= 13 && counts["R"] >= 18 && counts["P"] >= 25,
        "{counts:?}"
    );
    assert!(failed >= 15 && timed_out >= 2, "{failed} {timed_out}");
}

/// Head and tail register accesses of one traced exchange, in order.
fn queue_accesses(lines: &[&str], first: usize, last: usize) -> Vec<String> {
    lines[first - 1..last]
        .iter()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            let offset = u32::from_str_radix(parts[1], 16).unwrap();
            [LPQ_HEAD, MSGQ_HEAD, MSGQ_TAIL].contains(&offset).then(|| {
                format!(
                    "{}:{offset:x}:{}",
                    parts[0].to_lowercase(),
                    parts[2].trim_start_matches("0x")
                )
            })
        })
        .collect()
}

#[test]
#[ignore = "requires the physical transcript target/trace/b3-bar0.txt"]
fn exchanges_reproduce_the_traced_queue_register_sequences() {
    let path = std::env::var_os("NV_RS_B3_BAR0_TRANSCRIPT").expect("the BAR0 transcript");
    let transcript = std::fs::read_to_string(path).unwrap();
    let lines: Vec<&str> = transcript.lines().collect();
    // INIT (147607-147608), then the first command (147609-147612).  Its
    // reply and the second command: 147657-147665 and 147704-147707.  The
    // PMU's interrupt entry adds a head and tail read after its IRQSCLR
    // write (147667-147668, 147624-147625), which is outside this module.
    let mut model = Model::new(0);
    let mut transport = Transport::default();
    model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
        .copy_from_slice(&init_message(&BTreeMap::new()));
    assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
    model.registers.insert(MSGQ_HEAD, 1);
    model.replies = vec![(2, 1, 1, 0, 0, 0, 4)];
    let mut request = [0u8; 0x14];
    request[1] = 3;
    assert_eq!(
        transport.execute(&mut model, &mut request),
        Ok(NvStatus::OK)
    );
    model.passes = 0;
    model.replies = vec![(1, 2, 2, 0, 0, 0, 4)];
    assert_eq!(
        transport.execute(&mut model, &mut request),
        Ok(NvStatus::OK)
    );
    let ours: Vec<String> = model
        .trace
        .iter()
        .filter(|token| token.starts_with("r:10a") || token.starts_with("w:10a"))
        .cloned()
        .collect();
    let mut expected = queue_accesses(&lines, 147_607, 147_612);
    // First interrupt entry after the command: queue empty (147621-147622).
    expected.extend(queue_accesses(&lines, 147_657, 147_665));
    expected.extend(queue_accesses(&lines, 147_704, 147_707));
    expected.extend(queue_accesses(&lines, 147_780, 147_788));
    assert_eq!(ours, expected);
    // Every later head write of the transcript advances by one modulo 16, as
    // `execute` does, and every tail write likewise.
    for register in [LPQ_HEAD, MSGQ_TAIL] {
        let writes: Vec<u32> = lines[147_456..164_712]
            .iter()
            .filter_map(|line| {
                let parts: Vec<&str> = line.split_whitespace().collect();
                (parts[0] == "W" && u32::from_str_radix(parts[1], 16) == Ok(register))
                    .then(|| u32::from_str_radix(parts[2].trim_start_matches("0x"), 16).unwrap())
            })
            .collect();
        assert!(writes.len() > 100, "{register:#x}: {}", writes.len());
        assert_eq!(writes[0], 1);
        assert!(writes
            .windows(2)
            .all(|pair| pair[1] == (pair[0] + 1) % ELEMENTS));
    }
}

/// A PMU that always has one more acceptable event: head never equals tail.
struct Flood {
    tail: u32,
    events: u32,
    accesses: u32,
}

impl Io for Flood {
    type Timeout = ();
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.accesses += 1;
        Ok(match offset {
            MSGQ_HEAD => (self.tail + 1) % ELEMENTS,
            MSGQ_TAIL => self.tail,
            other => panic!("unexpected read {other:#x}"),
        })
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        assert_eq!(offset, MSGQ_TAIL);
        self.tail = value;
        Ok(())
    }
    fn surface_read(&mut self, _offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        // Unit 1, 8 bytes, length 4: an event no table entry handles.
        out.fill(0);
        out[0] = 1;
        out[1] = 8;
        out[0xa] = 4;
        Ok(())
    }
    fn surface_write(&mut self, _: u32, _: &[u8]) -> Result<(), NvStatus> {
        panic!("nothing is posted")
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        panic!("nothing is posted")
    }
    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn timeout_check(&mut self, _: &mut (), _: u32) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        Ok(true)
    }
    fn init_done(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn gpu_section(&mut self, _: bool) -> Result<(), NvStatus> {
        Ok(())
    }
    fn falcon_lookup(&mut self, _: u32) -> Result<Option<bool>, NvStatus> {
        Ok(None)
    }
    fn event_time(&mut self) -> Result<u32, NvStatus> {
        Ok(0)
    }
    fn event(
        &mut self,
        _: Option<&'static pmu_events::Handler>,
        _: &[u8; MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        self.events += 1;
        Ok(NvStatus::OK)
    }
}

#[test]
fn a_queue_that_never_empties_ends_the_call() {
    let mut flood = Flood {
        tail: 3,
        events: 0,
        accesses: 0,
    };
    let mut transport = Transport::default();
    let mut reply = [0u8; 0x18];
    assert_eq!(
        transport.receive(&mut flood, &mut reply),
        Err(INVALID_STATE)
    );
    // Twice the queue, each taken as the original takes it, then the refusal
    // after the two reads that showed one more.
    assert_eq!(flood.events, RECEIVE_LIMIT);
    assert_eq!(flood.tail, (3 + RECEIVE_LIMIT) % ELEMENTS);
    assert_eq!(flood.accesses, RECEIVE_LIMIT * 5 + 2);
    // The next call starts a new count.
    assert_eq!(
        transport.receive(&mut flood, &mut reply),
        Err(INVALID_STATE)
    );
    assert_eq!(flood.events, 2 * RECEIVE_LIMIT);
}

#[test]
fn a_reply_for_a_longer_request_is_refused_not_indexed() {
    // A request of 0x18 bytes is pending and its reply arrives while a
    // caller receives with a shorter buffer.
    let (mut model, mut transport) = ready();
    transport.pending = Some(Pending {
        queue: Queue::Low,
        sequence: 5,
        index: 0,
        heap_offset: 0,
        bytes: 0x18,
        done: false,
    });
    let tail = model.registers[&MSGQ_TAIL];
    let message = (MSGQ_OFFSET + tail * MESSAGE_ELEMENT) as usize;
    model.surface[message..message + MESSAGE_ELEMENT as usize]
        .copy_from_slice(&reply_message(5, (1, tail, 2, 0, 0, 0, 4)));
    model.registers.insert(MSGQ_HEAD, (tail + 1) % ELEMENTS);
    let mut short = [0u8; 0x14];
    assert_eq!(
        transport.receive(&mut model, &mut short),
        Err(INVALID_STATE)
    );
}

/// Fails staging or the interrupt query of the published request.
struct Broken(Model, bool);
impl Io for Broken {
    type Timeout = ();
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.0.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.write32(offset, value)
    }
    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        self.0.surface_read(offset, out)
    }
    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        self.0.surface_write(offset, bytes)
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        if self.1 {
            Err(NvStatus(0x999))
        } else {
            self.0.bus_flush()
        }
    }
    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        self.0.timeout_start()
    }
    fn timeout_check(&mut self, timeout: &mut (), line: u32) -> Result<NvStatus, NvStatus> {
        self.0.timeout_check(timeout, line)
    }
    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        Err(NvStatus(0x999))
    }
    fn init_done(&mut self) -> Result<(), NvStatus> {
        self.0.init_done()
    }
    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus> {
        self.0.gpu_section(begin)
    }
    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
        self.0.falcon_lookup(falcon)
    }
}

#[test]
fn a_read_failure_after_reply_retirement_preserves_the_transport() {
    let (mut model, mut transport) = ready();
    let tail = model.registers[&MSGQ_TAIL];
    model.fail_head_after_reply = true;
    model.replies.push((1, tail, 1, 0, 0, 0, 4));
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        transport.execute(&mut model, &mut request),
        Err(NvStatus(0x999))
    );
    assert_eq!(transport.pending, None);
    assert!(!transport.has_failed());
}

#[test]
fn a_failed_wait_leaves_no_pending_request() {
    let (model, mut transport) = ready();
    let mut broken = Broken(model, false);
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        transport.execute(&mut broken, &mut request),
        Err(NvStatus(0x999))
    );
    assert_eq!(transport.pending, None);
    assert!(transport.has_failed());
    assert_eq!(
        transport.execute(&mut broken, &mut request),
        Err(INVALID_STATE)
    );
}

#[test]
fn a_failed_stage_preserves_the_sequence_and_command_heap() {
    let (model, mut transport) = ready();
    let mut broken = Broken(model, true);
    let sequence = transport.last_sequence;
    let head = transport.command_head(Queue::Low);
    let index = broken.0.registers[&head];
    for _ in 0..128 {
        let mut request = bootstrap_request(FALCON_FECS, true);
        assert_eq!(
            transport.execute(&mut broken, &mut request),
            Err(NvStatus(0x999))
        );
        assert_eq!(transport.pending, None);
        assert!(!transport.has_failed());
        assert_eq!(transport.last_sequence, sequence);
        assert_eq!(broken.0.registers[&head], index);
    }
}

/// WC fix: a transport whose session init completed while the gate was never promoted to INIT_DONE
/// (the per-board Pascal path) must read the message queue rather than run the interrupt service,
/// which refuses that exact disagreement with INVALID_STATE (0x40). This is the condition that ate
/// every run-script reply in W30-W42; service() and its own invariant test are untouched.
#[test]
fn unpromoted_gate_takes_the_queue_not_the_interrupt_service() {
    let mut model = Model::new(0);
    let mut transport = Transport::default();
    transport.ready = true;
    transport.interrupt_entry =
        Some(pmu_irq_service::Gate::running(pmu_irq_service::STATE_STARTED));
    // An empty queue: head == tail, so receive() completes without any message.
    assert_eq!(transport.pass(&mut model, &mut []), Ok(()));
    // The service path is what used to run here, and it refuses this state by design.
    assert_eq!(
        pmu_irq_service::service(
            &mut model,
            &mut transport,
            &pmu_irq_service::Gate::running(pmu_irq_service::STATE_STARTED),
            &mut [],
        ),
        Err(pmu_irq_service::INVALID_STATE)
    );
}

/// A111: the Pascal doorbells are `0x10a4a0`/`0x10a4a4`. The P40 stock trace writes the first 26 times as a
/// 4-bit counter wrapping at 16 and never writes `0x10a800`, so a diagnostic that samples the GP100 default
/// is sampling a register this board's firmware does not use.
#[test]
fn pascal_doorbells_are_the_ones_stock_writes() {
    assert_eq!(PASCAL_HPQ_HEAD, 0x10_a4a0);
    assert_eq!(PASCAL_LPQ_HEAD, 0x10_a4a4);
    assert_ne!(PASCAL_HPQ_HEAD, HPQ_HEAD);
    let transport = Transport::for_gp107();
    assert_eq!(transport.command_heads, [PASCAL_HPQ_HEAD, PASCAL_LPQ_HEAD]);
    // The push index wraps at the queue depth, which is what the trace's 1..f,0,1..a sequence shows.
    assert_eq!(ELEMENTS, 16);
}
